//! One SSH connection per server (user@host:port), shared by every pane: connecting, the host-key check, the login, and
//! the SFTP channel on top. The async runtime lives here and starts with the first connection.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use leaf_vfs::{FsError, VPath};
use russh::client;
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{MethodKind, MethodSet};
use russh_sftp::client::RawSftpSession;
use zeroize::Zeroizing;

use crate::known_hosts::{self, Verdict};
use crate::prompt::{self, HostKeyAnswer, HostKeyQuestion, Prompter, Secret, SecretQuestion};
use crate::secrets::SecretId;

/// Where leaf looks for keys and hosts, and how long it waits.
#[derive(Debug, Clone)]
pub struct Config {
    /// The user's known_hosts (read, and written by "Trust and remember").
    pub known_hosts: Option<PathBuf>,
    /// More files that are only read (the system-wide one).
    pub extra_known_hosts: Vec<PathBuf>,
    /// The folder of `hosts.toml` (a saved host's key file and user).
    pub config_dir: Option<PathBuf>,
    /// The folder of the default key files (`id_ed25519`, `id_ecdsa`, `id_rsa`); `~/.ssh`.
    pub ssh_dir: Option<PathBuf>,
    /// Ask the running SSH agent first.
    pub agent: bool,
    /// One request to the server (a listing batch, a read) may take this long, then the server counts as offline.
    pub op_timeout: Duration,
    pub connect_timeout: Duration,
    /// A connection nothing used for this long is closed.
    pub idle_after: Duration,
    /// Where passwords and passphrases the user asked to remember are kept (none: nothing is saved).
    pub vault: crate::secrets::Vault,
}

impl Config {
    /// The user's own files: `~/.ssh/known_hosts` (plus the system one), `~/.ssh/id_*`, the agent, hosts.toml in `config_dir`.
    pub fn for_user(config_dir: Option<PathBuf>) -> Config {
        let kh = known_hosts::user_file();
        Config {
            ssh_dir: kh.as_ref().and_then(|p| p.parent().map(Path::to_path_buf)),
            known_hosts: kh,
            extra_known_hosts: known_hosts::global_file().into_iter().collect(),
            config_dir,
            agent: true,
            op_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(15),
            idle_after: Duration::from_secs(10 * 60),
            vault: crate::secrets::Vault::none(),
        }
    }
}

/// The runtime: one worker thread and at most one blocking thread (the name lookups run there, with a timeout). Started on
/// the first connection, never at app start.
pub(crate) fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        log::info!("remote: starting the SSH runtime");
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .thread_name("leaf-ssh")
            .enable_io()
            .enable_time()
            .build()
            .expect("the SSH runtime")
    })
}

/// Runs `fut` on the runtime from a blocking (worker) thread, polling `cancelled` every 50 ms.
pub(crate) fn block_on<T>(cancelled: &dyn Fn() -> bool, fut: impl std::future::Future<Output = Result<T, FsError>>) -> Result<T, FsError> {
    rt().block_on(async {
        let watch = async {
            loop {
                if cancelled() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            r = fut => r,
            _ = watch => Err(FsError::Cancelled),
        }
    })
}

/// Who to log in as and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    /// `user@host:port`: the pool's key.
    pub key: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// The saved host's key file (`~` expanded), tried before the default ones.
    pub key_file: Option<PathBuf>,
    pub jump: Option<String>,
    /// The saved host says "Through VPN": the connection goes through leaf's VPN (see `leaf_vpn::dial`).
    pub vpn: bool,
    /// The saved host's "File access" (SFTP, shell commands, or SFTP with the shell as the fallback).
    pub access: rf_core::hosts::FileAccess,
}

fn local_user() -> String {
    std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "root".into())
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\"))
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(p)
}

/// The address with what `hosts.toml` says about that server (user, key file, jump host).
pub(crate) fn target(cfg: &Config, v: &VPath) -> Result<Target, FsError> {
    target_for(cfg, v.host(), v.port().unwrap_or(22), v.user())
}

fn target_for(cfg: &Config, host: &str, port: u16, want_user: Option<&str>) -> Result<Target, FsError> {
    let host = host.to_string();
    if host.is_empty() {
        return Err(FsError::Other("The address has no server name".into()));
    }
    // the name is written into known_hosts later, where `,` `*` `!` or a space would make it a pattern for other hosts
    if !known_hosts::valid_host(&host) {
        return Err(FsError::Other("The server's name has characters a server name cannot have".into()));
    }
    let saved = cfg.config_dir.as_deref().map(rf_core::hosts::Hosts::load).unwrap_or_default();
    let h = saved.hosts.into_iter().find(|h| {
        h.scheme.eq_ignore_ascii_case("sftp")
            && h.host.eq_ignore_ascii_case(&host)
            && h.port.unwrap_or(22) == port
            && match (want_user, h.user.as_deref()) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    });
    let user = want_user.map(str::to_string).or_else(|| h.as_ref().and_then(|h| h.user.clone())).unwrap_or_else(local_user);
    Ok(Target {
        key: format!("{user}@{}", known_hosts::host_name(&host, port)),
        key_file: h.as_ref().and_then(|h| h.key_file.as_deref()).map(expand_home),
        vpn: h.as_ref().is_some_and(|h| h.vpn),
        access: h.as_ref().map(|h| h.access).unwrap_or_default(),
        jump: h.and_then(|h| h.jump),
        host,
        port,
        user,
    })
}

/// What lives as long as leaf runs: the connections, keys trusted once, unlocked keys and passwords (memory only).
#[derive(Default)]
pub(crate) struct Shared {
    pool: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<Arc<Conn>>>>>>,
    /// `(name, fingerprint)` of host keys the user trusted for this run (that key only).
    trusted_once: Mutex<HashSet<(String, String)>>,
    /// The fingerprint of the key each host name showed and was accepted with in this run: a later connection that shows
    /// another key that known_hosts does not have is refused as changed.
    seen: Mutex<HashMap<String, String>>,
    /// Key files unlocked with their passphrase (the decrypted key, not the passphrase).
    keys: Mutex<HashMap<PathBuf, Arc<PrivateKey>>>,
    /// `user@host:port` -> (the fingerprint of the host key the password was typed for, the password): used again only on a
    /// connection that shows that same key.
    passwords: Mutex<HashMap<String, (String, Secret)>>,
    /// `user@host:port` -> how its first connection of this run reached the files with "File access: Automatic" (`true`:
    /// shell commands): every later connection to it does the same, so a host never changes between SFTP and the shell
    /// from one connection to the next.
    modes: Mutex<HashMap<String, bool>>,
    idle_watch: OnceLock<()>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) struct Conn {
    pub sftp: Arc<RawSftpSession>,
    pub statvfs: bool,
    /// The server has `posix-rename@openssh.com` (a rename that replaces the target in one step).
    pub posix_rename: bool,
    /// The folder the server logs the user into (`/~` in an address stands for it).
    pub home: String,
    handle: client::Handle<Client>,
    /// The sessions of the jump hosts this connection runs through (the connection lives only as long as they do).
    _jumps: Vec<client::Handle<Client>>,
    last_used: AtomicU64,
    /// Open readers (an idle close waits for them).
    pub busy: AtomicUsize,
    born: Instant,
    /// The route it was made on (see `leaf_vpn::RouteMark`).
    route: leaf_vpn::RouteMark,
    /// What kind of machine this is (`uname -s`), asked the first time it is needed and kept as long as the connection lives.
    family: tokio::sync::OnceCell<crate::hostkind::HostFamily>,
    /// Set when this connection reaches the files through shell commands (`crate::shell`, H1) instead of SFTP: the server
    /// refused the SFTP subsystem, or the saved host says "Shell". `sftp` is then a session that was never opened (nothing
    /// sends on it: every file operation of `SftpFs` goes to `crate::shell` first).
    pub shell: Option<Arc<crate::shell::ShellState>>,
}

impl Conn {
    pub fn alive(&self) -> bool {
        !self.handle.is_closed()
    }
    pub fn touch(&self) {
        self.last_used.store(self.born.elapsed().as_secs(), Ordering::Relaxed);
    }
    fn idle_for(&self) -> Duration {
        Duration::from_secs(self.born.elapsed().as_secs().saturating_sub(self.last_used.load(Ordering::Relaxed)))
    }
}

impl Shared {
    /// The live connection to the target, connecting (and asking the user) when there is none.
    pub async fn conn(self: &Arc<Self>, cfg: &Config, prompter: &Arc<dyn Prompter>, t: &Target) -> Result<Arc<Conn>, FsError> {
        let slot = lock(&self.pool).entry(t.key.clone()).or_default().clone();
        // one connect per server at a time: a second pane waits for the first one's answer
        let mut g = slot.lock().await;
        if let Some(c) = g.as_ref()
            && c.alive()
        {
            // (made on another route than leaf would take now: a new one; work still running on the old one finishes there)
            if c.route.reusable(&leaf_vpn::RouteMark::now(&t.host, t.vpn)) {
                c.touch();
                return Ok(c.clone());
            }
            log::info!("remote: the route to {} changed (leaf's VPN); a new connection is made", known_hosts::host_name(&t.host, t.port));
        }
        *g = None;
        let c = Arc::new(connect(cfg, prompter, self, t).await?);
        c.touch();
        *g = Some(c.clone());
        drop(g);
        self.start_idle_watch(cfg.idle_after);
        Ok(c)
    }

    /// Whether a live connection to the target is open now; never connects.
    pub fn is_connected(&self, t: &Target) -> bool {
        let Some(slot) = lock(&self.pool).get(&t.key).cloned() else { return false };
        slot.try_lock().is_ok_and(|g| g.as_ref().is_some_and(|c| c.alive()))
    }

    /// The live connection to the target, if one is open now; never connects (and never waits for one being made).
    pub fn live(&self, t: &Target) -> Option<Arc<Conn>> {
        let slot = lock(&self.pool).get(&t.key).cloned()?;
        let g = slot.try_lock().ok()?;
        g.as_ref().filter(|c| c.alive()).cloned()
    }

    /// Forgets every secret kept for the host `name` (`host` or `[host]:port`): its passwords, and the unlocked key files
    /// (asked again next time). Called when the host shows a key that is not the one accepted before.
    fn forget_secrets(&self, name: &str) {
        let suffix = format!("@{name}");
        lock(&self.passwords).retain(|k, _| !k.ends_with(&suffix));
        lock(&self.keys).clear();
    }

    /// Forgets the unlocked key file whose path has this SHA-256 (as [`SecretId::passphrase`] has it): "Forget" of a saved
    /// passphrase, so the next login with that key asks for it again.
    pub fn forget_key(&self, fingerprint: &str) {
        lock(&self.keys).retain(|p, _| !matches!(SecretId::passphrase(p), SecretId::Passphrase { fingerprint: f, .. } if f == fingerprint));
    }

    /// Forgets the passwords kept in memory for the server `host:port` (any user): "Forget saved password".
    pub fn forget_passwords_of(&self, host: &str, port: u16) {
        let suffix = format!("@{}", known_hosts::host_name(host, port)).to_ascii_lowercase();
        lock(&self.passwords).retain(|k, _| !k.to_ascii_lowercase().ends_with(&suffix));
    }

    /// "Disconnect": the connections to `host:port` (any user) are let go and the passwords kept for them forgotten. Work
    /// still running on one finishes on it. True: one was open.
    pub fn disconnect(&self, host: &str, port: u16) -> bool {
        self.forget_passwords_of(host, port);
        let suffix = format!("@{}", known_hosts::host_name(host, port)).to_ascii_lowercase();
        let mut slots = Vec::new();
        lock(&self.pool).retain(|k, slot| {
            let theirs = k.to_ascii_lowercase().ends_with(&suffix);
            if theirs {
                slots.push(slot.clone());
            }
            !theirs
        });
        let mut had = false;
        for slot in slots {
            if let Ok(mut g) = slot.try_lock()
                && let Some(c) = g.take()
            {
                had = true;
                if c.busy.load(Ordering::Relaxed) == 0 {
                    close(c);
                }
            }
        }
        had
    }

    /// Closes every connection (the tests' "the line dropped").
    #[cfg(test)]
    pub fn drop_all(&self) {
        let slots: Vec<_> = lock(&self.pool).drain().map(|(_, s)| s).collect();
        for slot in slots {
            if let Ok(mut g) = slot.try_lock()
                && let Some(c) = g.take()
            {
                close(c);
            }
        }
    }

    /// Forgets a connection that failed (the next call connects again).
    pub fn drop_conn(&self, t: &Target) {
        if let Some(slot) = lock(&self.pool).get(&t.key).cloned()
            && let Ok(mut g) = slot.try_lock()
            && let Some(c) = g.take()
        {
            close(c);
        }
    }

    fn start_idle_watch(self: &Arc<Self>, idle_after: Duration) {
        if self.idle_watch.set(()).is_err() {
            return;
        }
        let me = Arc::downgrade(self);
        rt().spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30).min(idle_after)).await;
                let Some(me) = me.upgrade() else { return };
                let slots: Vec<_> = lock(&me.pool).values().cloned().collect();
                for slot in slots {
                    let Ok(mut g) = slot.try_lock() else { continue };
                    let stale = g.as_ref().is_some_and(|c| !c.alive() || (c.busy.load(Ordering::Relaxed) == 0 && c.idle_for() >= idle_after));
                    if stale && let Some(c) = g.take() {
                        log::info!("remote: closing an idle connection");
                        close(c);
                    }
                }
            }
        });
    }
}

fn close(c: Arc<Conn>) {
    rt().spawn(async move {
        let _ = c.sftp.close_session();
        let _ = c.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    });
}

/// The answer of the host-key check, kept for the error text (russh only says "unknown key").
type Refusal = Arc<Mutex<Option<FsError>>>;

pub(crate) struct Client {
    host: String,
    port: u16,
    files: Vec<PathBuf>,
    remember_to: Option<PathBuf>,
    prompter: Arc<dyn Prompter>,
    shared: Arc<Shared>,
    refusal: Refusal,
    /// The key this connection was accepted with: its fingerprint (the login binds a password kept in memory to it), and
    /// whether known_hosts has it (only then is a password saved in the keyring sent without asking).
    accepted: Arc<Mutex<Option<(String, bool)>>>,
    /// Set while the host-key dialog is open (the handshake's time limit waits).
    asking: Arc<AtomicBool>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, k: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        // a host certificate is checked by its plain key (no @cert-authority support yet)
        let key = k.public_key();
        let name = known_hosts::host_name(&self.host, self.port);
        let fp = known_hosts::fingerprint(&key);
        // a refused key also drops what was remembered for this host: nothing typed for it is sent again without asking
        let refuse = |e: FsError| {
            self.shared.forget_secrets(&name);
            *lock(&self.refusal) = Some(e);
            Ok(false)
        };
        let accept = |known: bool| {
            lock(&self.shared.seen).insert(name.clone(), fp.clone());
            *lock(&self.accepted) = Some((fp.clone(), known));
            Ok(true)
        };
        match known_hosts::check(&self.files, &self.host, self.port, &key) {
            // the file has this very key (it wins over what this run saw: the user may have fixed the file)
            Verdict::Known => accept(true),
            Verdict::Changed { file, line } => {
                log::warn!("remote: the host key of {name} CHANGED (now {fp}); refused");
                refuse(FsError::Other(format!(
                    "WARNING: the key of {name} has changed. Someone may be intercepting the connection, or the server was \
                     set up again. leaf does not connect. The server now shows {} {fp}. If you know why it changed, remove \
                     line {line} from {} yourself and connect again.",
                    known_hosts::key_type(&key),
                    file.display()
                )))
            }
            Verdict::Revoked { file, line } => {
                log::warn!("remote: the host key of {name} is revoked; refused");
                refuse(FsError::Other(format!(
                    "WARNING: the key of {name} ({fp}) is marked as revoked (line {line} of {}). leaf does not connect.",
                    file.display()
                )))
            }
            Verdict::OtherType { known, file, line } => {
                log::warn!("remote: {name} showed a {} key, known_hosts has only {}; refused", known_hosts::key_type(&key), known.join(", "));
                refuse(FsError::Other(format!(
                    "WARNING: {name} showed a key of another type ({} {fp}) than the one known_hosts has for it ({}). Someone \
                     may be intercepting the connection. leaf does not connect. If the server's keys really changed, remove \
                     line {line} from {} yourself and connect again.",
                    known_hosts::key_type(&key),
                    known.join(", "),
                    file.display()
                )))
            }
            Verdict::Unknown => {
                // this run accepted another key for this name (trusted once, or remembered but not written): changed
                let before = lock(&self.shared.seen).get(&name).cloned();
                if let Some(before) = before.filter(|b| *b != fp) {
                    log::warn!("remote: {name} showed another key than earlier in this run (now {fp}); refused");
                    return refuse(FsError::Other(format!(
                        "WARNING: the key of {name} has changed since leaf connected to it earlier (then {before}, now {} {fp}). \
                         Someone may be intercepting the connection. leaf does not connect, and forgot the password it kept \
                         for this server. Restart leaf to be asked about the key again.",
                        known_hosts::key_type(&key)
                    )));
                }
                if lock(&self.shared.trusted_once).contains(&(name.clone(), fp.clone())) {
                    return accept(false);
                }
                let q = HostKeyQuestion { host: name.clone(), key_type: known_hosts::key_type(&key), fingerprint: fp.clone() };
                self.asking.store(true, Ordering::Relaxed);
                let answer = prompt::ask_host_key(&*self.prompter, q).await;
                self.asking.store(false, Ordering::Relaxed);
                match answer {
                    HostKeyAnswer::TrustAndRemember => {
                        match &self.remember_to {
                            Some(p) => {
                                if let Err(e) = known_hosts::remember(p, &self.host, self.port, &key) {
                                    log::warn!("remote: could not add the key to {}: {e} (trusted for this run only)", p.display());
                                }
                            }
                            None => log::warn!("remote: no known_hosts file to write to (trusted for this run only)"),
                        }
                        lock(&self.shared.trusted_once).insert((name.clone(), fp.clone()));
                        accept(false)
                    }
                    HostKeyAnswer::TrustOnce => {
                        lock(&self.shared.trusted_once).insert((name.clone(), fp.clone()));
                        accept(false)
                    }
                    HostKeyAnswer::Cancel => refuse(FsError::Cancelled),
                }
            }
        }
    }
}

fn offline(e: impl std::fmt::Display) -> FsError {
    FsError::Offline(e.to_string())
}

async fn connect(cfg: &Config, prompter: &Arc<dyn Prompter>, shared: &Arc<Shared>, t: &Target) -> Result<Conn, FsError> {
    let hops = match &t.jump {
        Some(j) => jump_targets(cfg, j)?,
        None => Vec::new(),
    };
    log::info!("remote: connecting to {}{}", known_hosts::host_name(&t.host, t.port), if hops.is_empty() { String::new() } else { format!(" through {} jump host(s)", hops.len()) });
    // the first machine is reached over TCP, every next one through a direct-tcpip channel of the one before (the name of the
    // next one is looked up by the jump host, as OpenSSH does); each has its own host-key check and login
    let mut jumps: Vec<client::Handle<Client>> = Vec::new();
    // (taken before dialling: a route change while connecting makes the next use connect again)
    let route = leaf_vpn::RouteMark::now(&t.host, t.vpn);
    let handle = match hops.first() {
        None => session(cfg, prompter, shared, t, dial(cfg, t).await?).await?,
        Some(first) => {
            // (the route starts at the first jump host: through the VPN when either end says so)
            let mut first_hop = first.clone();
            first_hop.vpn |= t.vpn;
            let mut h = session(cfg, prompter, shared, first, dial(cfg, &first_hop).await?).await?;
            for next in hops.iter().skip(1).chain(std::iter::once(t)) {
                let ch = tokio::time::timeout(cfg.op_timeout, h.channel_open_direct_tcpip(next.host.clone(), u32::from(next.port), "127.0.0.1", 0))
                    .await
                    .map_err(|_| offline("the jump host did not answer in time"))?
                    .map_err(|e| offline(format!("the jump host could not reach {}: {e}", known_hosts::host_name(&next.host, next.port))))?;
                let nh = session(cfg, prompter, shared, next, ch.into_stream()).await?;
                jumps.push(h);
                h = nh;
            }
            h
        }
    };
    use rf_core::hosts::FileAccess;
    // (Automatic: what the host's first connection of this run found holds for the run)
    let decided = if t.access == FileAccess::Auto { lock(&shared.modes).get(&t.key).copied() } else { None };
    let opened = match (t.access, decided) {
        (FileAccess::Shell, _) => Err(SftpOpen::Refused("the host is set to Shell".into())),
        (_, Some(true)) => Err(SftpOpen::Refused("this host has no SFTP (found earlier in this run)".into())),
        _ => match open_sftp(cfg, &handle).await {
            // (accepted, then nothing: what Dropbear does on a router without an sftp-server. Whether that is it, the server can say)
            Err(SftpOpen::Silent(why)) => {
                if has_no_sftp_program(cfg, &handle).await {
                    Err(SftpOpen::Refused(format!("{why}, and it has no sftp-server program")))
                } else {
                    Err(SftpOpen::Failed(FsError::Other(format!(
                        "SFTP did not start on this server ({why}). If the server has no SFTP, set the host's File access to Shell (Hosts, \
                         Edit) and leaf reaches its files through shell commands."
                    ))))
                }
            }
            r => r,
        },
    };
    let (sftp, statvfs, posix_rename, home) = match opened {
        Ok(x) => x,
        Err(SftpOpen::Failed(e)) => return Err(e),
        Err(SftpOpen::Silent(why)) => return Err(FsError::Other(why)),
        Err(SftpOpen::Refused(why)) if t.access == FileAccess::Sftp => return Err(FsError::Other(format!("The server has no SFTP: {why}"))),
        Err(SftpOpen::Refused(why)) if decided == Some(false) => {
            return Err(FsError::Other(format!(
                "The server refused SFTP, which it gave earlier in this run ({why}). leaf does not switch to shell commands in the \
                 middle of a run; if the server has no SFTP now, set the host's File access to Shell (Hosts, Edit)."
            )));
        }
        Err(SftpOpen::Refused(why)) => {
            // H1: the files through shell commands on exec channels, after one check of what the server has
            log::info!("remote: no SFTP on {} ({why}); using shell commands", known_hosts::host_name(&t.host, t.port));
            let mut c = Conn { sftp: Arc::new(unopened_sftp()), statvfs: false, posix_rename: false, home: "/".into(), handle, _jumps: jumps, last_used: AtomicU64::new(0), busy: AtomicUsize::new(0), born: Instant::now(), route, family: tokio::sync::OnceCell::new(), shell: None };
            let state = crate::shell::start(&c).await?;
            c.home = state.home.clone();
            let _ = c.family.set(state.family);
            c.shell = Some(Arc::new(state));
            // the first time a host set to Automatic falls back: said once in the UI, not only on its tile
            if t.access == FileAccess::Auto && lock(&shared.modes).insert(t.key.clone(), true).is_none() {
                prompter.shell_access(&known_hosts::host_name(&t.host, t.port));
            }
            return Ok(c);
        }
    };
    if t.access == FileAccess::Auto {
        lock(&shared.modes).entry(t.key.clone()).or_insert(false);
    }
    log::info!("remote: connected (SFTP, statvfs {statvfs}, posix-rename {posix_rename})");
    Ok(Conn { sftp: Arc::new(sftp), statvfs, posix_rename, home, handle, _jumps: jumps, last_used: AtomicU64::new(0), busy: AtomicUsize::new(0), born: Instant::now(), route, family: tokio::sync::OnceCell::new(), shell: None })
}

/// Why no SFTP session was opened.
#[derive(Debug)]
enum SftpOpen {
    /// The server has no SFTP for this login (it refused the subsystem, on a connection that is still up): the shell may
    /// stand in.
    Refused(String),
    /// The subsystem was accepted or its channel closed, and nothing spoke SFTP, on a connection that is still up: either the
    /// server has no SFTP after all, or its SFTP is broken for a moment (see [`has_no_sftp_program`]).
    Silent(String),
    /// Anything else (the line broke, a time limit): an error as before.
    Failed(FsError),
}

/// How the start of SFTP went wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SftpStart {
    /// The server answered the subsystem request with Failure (OpenSSH without a `Subsystem sftp` line, Dropbear without
    /// sftp-server on some builds): it has no SFTP for this login.
    Refused,
    /// The channel closed before SFTP began.
    Closed,
    /// The SFTP program ended at once (this exit code).
    Ended(u32),
    /// The subsystem was accepted, but nothing that speaks SFTP answered (a `.bashrc` that prints, a forced command, an
    /// sftp-server that crashed).
    NoAnswer(String),
}

/// What a failed SFTP start means. An explicit refusal of the subsystem, on a connection that is still up, lets the shell stand in
/// (`Refused`). Every other cause may be a server whose SFTP is only broken for a moment, and a silent switch to commands that run
/// `rm` and `mv` there is not leaf's to make: that is `Silent`, and the shell stands in only when the server itself shows that it
/// has no SFTP program. Else it is an error naming the host's "File access: Shell".
fn sftp_failure(start: SftpStart, alive: bool) -> SftpOpen {
    let why = match &start {
        SftpStart::Refused => "the server refused the SFTP subsystem".to_string(),
        SftpStart::Closed => "the server closed the SFTP channel".to_string(),
        SftpStart::Ended(code) => format!("the SFTP program ended at once, exit code {code}"),
        SftpStart::NoAnswer(e) => format!("no SFTP answered: {e}"),
    };
    match start {
        _ if !alive => SftpOpen::Failed(offline(why)),
        SftpStart::Refused => SftpOpen::Refused(why),
        _ => SftpOpen::Silent(why),
    }
}

/// Looks for the program every SSH server without a built-in SFTP starts for it, at the places the systems put it. Prints
/// `leaf-sftp-none` only when the whole look ran and found none; a server with `internal-sftp` (OpenSSH) says so in its settings.
const SFTP_PROGRAM: &str = "n=; for p in /usr/libexec/sftp-server /usr/libexec/openssh/sftp-server /usr/lib/openssh/sftp-server \
/usr/lib/ssh/sftp-server /usr/lib/sftp-server /usr/lib/misc/sftp-server /usr/local/libexec/sftp-server /usr/sbin/sftp-server \
/usr/bin/sftp-server /opt/libexec/sftp-server /opt/lib/openssh/sftp-server /opt/bin/sftp-server; do if [ -e \"$p\" ]; then n=1; fi; done; \
if command -v sftp-server >/dev/null 2>&1; then n=1; fi; \
if grep -rqs '^[[:space:]]*Subsystem[[:space:]]' /etc/ssh/sshd_config /etc/ssh/sshd_config.d; then n=1; fi; \
if [ -e /etc/ssh/sshd_config ] && [ ! -r /etc/ssh/sshd_config ]; then n=1; fi; \
if [ -z \"$n\" ]; then echo leaf-sftp-none; else echo leaf-sftp-there; fi";

/// Whether the server shows that it has no SFTP at all (see [`SFTP_PROGRAM`]). No answer, a menu or anything unclear is `false`.
async fn has_no_sftp_program(cfg: &Config, handle: &client::Handle<Client>) -> bool {
    let ask = async {
        let mut ch = handle.channel_open_session().await.ok()?;
        ch.exec(true, crate::hostkind::posix(SFTP_PROGRAM).as_bytes()).await.ok()?;
        let mut out: Vec<u8> = Vec::new();
        while let Some(m) = ch.wait().await {
            match m {
                russh::ChannelMsg::Data { data } => out.extend_from_slice(&data),
                russh::ChannelMsg::Close => break,
                _ => {}
            }
            if out.len() > 64 * 1024 {
                return None;
            }
        }
        Some(String::from_utf8_lossy(&out).into_owned())
    };
    matches!(tokio::time::timeout(cfg.op_timeout, ask).await, Ok(Some(t)) if says_no_sftp(&t))
}

fn says_no_sftp(out: &str) -> bool {
    let l: Vec<&str> = out.lines().map(str::trim).filter(|l| l.starts_with("leaf-sftp-")).collect();
    l == ["leaf-sftp-none"]
}

/// The SFTP channel: the subsystem request and its answer, then SFTP's version exchange and the home folder.
async fn open_sftp(cfg: &Config, handle: &client::Handle<Client>) -> Result<(RawSftpSession, bool, bool, String), SftpOpen> {
    let mut ch = step(cfg.op_timeout, handle.channel_open_session()).await.map_err(SftpOpen::Failed)?;
    step(cfg.op_timeout, ch.request_subsystem(true, "sftp")).await.map_err(SftpOpen::Failed)?;
    // the answer to the request: Success, or Failure (OpenSSH without a `Subsystem sftp` line); a server that runs a missing
    // sftp-server answers Success and then closes the channel (Dropbear), which the version exchange below meets
    let answer = tokio::time::timeout(cfg.op_timeout, async {
        loop {
            match ch.wait().await {
                Some(russh::ChannelMsg::Success) => return Ok(()),
                Some(russh::ChannelMsg::Failure) => return Err(SftpStart::Refused),
                Some(russh::ChannelMsg::Close | russh::ChannelMsg::Eof) | None => return Err(SftpStart::Closed),
                Some(russh::ChannelMsg::ExitStatus { exit_status }) => return Err(SftpStart::Ended(exit_status)),
                Some(_) => {}
            }
        }
    })
    .await;
    match answer {
        Err(_) => return Err(SftpOpen::Failed(offline("the server did not answer the SFTP request in time"))),
        Ok(Err(start)) => return Err(sftp_failure(start, !handle.is_closed())),
        Ok(Ok(())) => {}
    }
    let sftp = RawSftpSession::new(ch.into_stream());
    sftp.set_timeout(cfg.op_timeout.as_secs().max(1));
    let version = match tokio::time::timeout(cfg.op_timeout, sftp.init()).await {
        Err(_) => return Err(SftpOpen::Failed(offline("the server did not start SFTP in time"))),
        // (the subsystem was accepted but nothing that speaks SFTP answered: a missing sftp-server, or a login shell that
        // printed a menu into the channel)
        Ok(Err(e)) => return Err(sftp_failure(SftpStart::NoAnswer(e.to_string()), !handle.is_closed())),
        Ok(Ok(v)) => v,
    };
    let statvfs = version.extensions.get(russh_sftp::extensions::STATVFS).is_some_and(|v| v == "2");
    let posix_rename = version.extensions.get(POSIX_RENAME).is_some_and(|v| v == "1");
    let home = match tokio::time::timeout(cfg.op_timeout, sftp.realpath(".")).await {
        Ok(Ok(n)) => n.files.into_iter().next().map(|f| f.filename).filter(|h| h.starts_with('/')).unwrap_or_else(|| "/".into()),
        _ => "/".into(),
    };
    log::info!("remote: SFTP version {}", version.version);
    Ok((sftp, statvfs, posix_rename, home))
}

/// The `sftp` of a shell connection: a session on a stream whose other end is gone (it is never sent on).
fn unopened_sftp() -> RawSftpSession {
    let (near, _far) = tokio::io::duplex(64);
    RawSftpSession::new(near)
}

/// What a host set to use leaf's VPN reads while the VPN is down and its kill switch is on.
pub(crate) const VPN_HELD: &str = "This host is set to go through leaf's VPN, which is not connected, and the kill switch is on: leaf does not connect to it directly. Connect the VPN (title bar or Settings > VPN).";

/// The TCP connection to a machine, its name looked up on the runtime's blocking thread with the connect timeout (a stalled
/// lookup does not hold this worker). A host set to use leaf's VPN is reached through it (its name looked up through it too).
async fn dial(cfg: &Config, t: &Target) -> Result<leaf_vpn::Stream, FsError> {
    if t.vpn {
        return match leaf_vpn::dial(&t.host, t.port, cfg.connect_timeout).await {
            Ok(s) => {
                log::info!("remote: {} {}", known_hosts::host_name(&t.host, t.port), if s.through_tunnel() { "through leaf's VPN" } else { "directly (local network, or the VPN is off)" });
                Ok(s)
            }
            Err(e) if leaf_vpn::is_blocked(&e) => Err(FsError::Offline(VPN_HELD.into())),
            Err(e) => Err(offline(e)),
        };
    }
    Ok(leaf_vpn::Stream::Direct(dial_direct(cfg, t).await?))
}

/// A small router computes its key exchange in a few seconds.
const HANDSHAKE: Duration = Duration::from_secs(20);

async fn dial_direct(cfg: &Config, t: &Target) -> Result<tokio::net::TcpStream, FsError> {
    let addrs: Vec<SocketAddr> = step(cfg.connect_timeout, tokio::net::lookup_host((t.host.as_str(), t.port))).await?.collect();
    if addrs.is_empty() {
        return Err(offline("the server's name has no address"));
    }
    let tcp = tokio::time::timeout(cfg.connect_timeout, tokio::net::TcpStream::connect(&addrs[..]))
        .await
        .map_err(|_| offline("no answer"))?
        .map_err(offline)?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

/// The SSH session with one machine over `stream`: the key exchange with the host-key check (known_hosts, the same dialogs),
/// then the login (agent, keys, saved or typed password).
async fn session<S>(cfg: &Config, prompter: &Arc<dyn Prompter>, shared: &Arc<Shared>, t: &Target, stream: S) -> Result<client::Handle<Client>, FsError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let refusal: Refusal = Arc::default();
    let accepted: Arc<Mutex<Option<(String, bool)>>> = Arc::default();
    let asking: Arc<AtomicBool> = Arc::default();
    let mut files: Vec<PathBuf> = cfg.known_hosts.iter().cloned().collect();
    files.extend(cfg.extra_known_hosts.iter().cloned());
    let ssh_cfg = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        nodelay: true,
        preferred: preferred_for(&known_hosts::known_types(&files, &t.host, t.port)),
        ..Default::default()
    });
    let handler = Client {
        host: t.host.clone(),
        port: t.port,
        files,
        remember_to: cfg.known_hosts.clone(),
        prompter: prompter.clone(),
        shared: shared.clone(),
        refusal: refusal.clone(),
        accepted: accepted.clone(),
        asking: asking.clone(),
    };
    let why = |e: russh::Error| lock(&refusal).take().unwrap_or_else(|| offline(e));
    // the version exchange and the key exchange get their own limit, not counting the time the user looks at the host-key
    // dialog (something that takes the connection and never speaks SSH is told apart from a slow machine by it)
    let handshake = paused_timeout(cfg.op_timeout.min(HANDSHAKE), &asking, client::connect_stream(ssh_cfg, stream, handler));
    let mut handle = handshake.await.ok_or_else(|| offline("the server did not finish the handshake in time"))?.map_err(why)?;
    // (connect_stream returns only after the key exchange, which called check_server_key)
    let (host_fp, host_known) = lock(&accepted).clone().ok_or_else(|| offline("the server's key was not checked"))?;
    login(&mut handle, cfg, prompter, shared, t, &host_fp, host_known).await.map_err(|e| lock(&refusal).take().unwrap_or(e))?;
    Ok(handle)
}

/// The machines of a `ProxyJump` value (`a,b`), in the order they are crossed. Each is `[user@]host[:port]`, an `ssh://` address, or
/// the name of a saved host. A jump host's own `ProxyJump` is not followed: the list says the whole route.
pub(crate) fn jump_targets(cfg: &Config, spec: &str) -> Result<Vec<Target>, FsError> {
    let mut out = Vec::new();
    for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let entry = entry.strip_prefix("ssh://").unwrap_or(entry).trim_end_matches('/');
        let saved = cfg.config_dir.as_deref().map(rf_core::hosts::Hosts::load).unwrap_or_default();
        let mut t = match saved.hosts.iter().find(|h| h.scheme.eq_ignore_ascii_case("sftp") && h.name.eq_ignore_ascii_case(entry)) {
            Some(h) => target_for(cfg, &h.host, h.port.unwrap_or(22), h.user.as_deref())?,
            None => {
                let (user, rest) = match entry.rsplit_once('@') {
                    Some((u, r)) => (Some(u), r),
                    None => (None, entry),
                };
                let bad = || FsError::Other(format!("The jump host \"{entry}\" is not written as [user@]host[:port]"));
                let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
                    let (h, after) = v6.split_once(']').ok_or_else(bad)?;
                    match after.strip_prefix(':') {
                        Some(p) => (h, p.parse::<u16>().map_err(|_| bad())?),
                        None if after.is_empty() => (h, 22),
                        None => return Err(bad()),
                    }
                } else {
                    match rest.rsplit_once(':') {
                        Some((h, p)) if !h.contains(':') => (h, p.parse::<u16>().map_err(|_| bad())?),
                        _ => (rest, 22),
                    }
                };
                target_for(cfg, host, port, user)?
            }
        };
        t.jump = None;
        out.push(t);
    }
    Ok(out)
}

/// The OpenSSH extension of a rename that replaces the target atomically.
pub(crate) const POSIX_RENAME: &str = "posix-rename@openssh.com";

/// One step of the conversation with the server, with a time limit: a stalled server becomes "offline", never a hang.
async fn step<T, E: std::fmt::Display>(limit: Duration, fut: impl std::future::Future<Output = Result<T, E>>) -> Result<T, FsError> {
    match tokio::time::timeout(limit, fut).await {
        Ok(r) => r.map_err(offline),
        Err(_) => Err(offline("the server did not answer in time")),
    }
}

/// `fut` with a time limit that does not run while `paused` is set (while the user is asked something). `None`: too late.
async fn paused_timeout<T>(limit: Duration, paused: &AtomicBool, fut: impl std::future::Future<Output = T>) -> Option<T> {
    let tick = Duration::from_millis(250);
    let mut waited = Duration::ZERO;
    let mut fut = std::pin::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return Some(r),
            _ = tokio::time::sleep(tick) => {
                if !paused.load(Ordering::Relaxed) {
                    waited += tick;
                    if waited >= limit {
                        return None;
                    }
                }
            }
        }
    }
}

/// russh's algorithms with the host key types known_hosts has for this server first (as OpenSSH orders them): an honest
/// server that has the known key shows it, so a key of another type can be refused.
fn preferred_for(known: &[String]) -> russh::Preferred {
    let all = russh::Preferred::DEFAULT.key.to_vec();
    let (mut first, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|a| known.contains(&known_hosts::family(a)));
    first.extend(rest);
    russh::Preferred { key: std::borrow::Cow::Owned(first), ..russh::Preferred::DEFAULT }
}

fn allows(methods: &Option<MethodSet>, m: MethodKind) -> bool {
    methods.as_ref().is_none_or(|ms| ms.contains(&m))
}

/// Logs in: the agent, the key files, then a password (or the server's own questions). Errors are `Auth` (refused),
/// `Cancelled` (the user said no), `Offline` (the line broke).
/// `host_known`: known_hosts has the key the server showed (a key trusted in this run only gets no saved password).
async fn login(h: &mut client::Handle<Client>, cfg: &Config, prompter: &Arc<dyn Prompter>, shared: &Arc<Shared>, t: &Target, host_fp: &str, host_known: bool) -> Result<(), FsError> {
    let user = t.user.as_str();
    let account = format!("{user}@{}", t.host);
    // "none" tells which methods the server takes
    // every request to the server (and to the agent) has the request timeout; the user's dialogs are outside it
    let limit = cfg.op_timeout;
    let mut methods = match step(limit, h.authenticate_none(user)).await? {
        russh::client::AuthResult::Success => return Ok(()),
        russh::client::AuthResult::Failure { remaining_methods, .. } => Some(remaining_methods),
    };
    let rsa_hash = tokio::time::timeout(limit, h.best_supported_rsa_hash()).await.ok().and_then(|r| r.ok()).flatten().flatten();

    // 1. the running agent
    if cfg.agent && allows(&methods, MethodKind::PublicKey) {
        if let Ok(Some(mut agent)) = tokio::time::timeout(limit, agent()).await {
            let ids = tokio::time::timeout(limit, agent.request_identities()).await.ok().and_then(|r| r.ok()).unwrap_or_default();
            for id in ids {
                let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = id else { continue };
                match tokio::time::timeout(limit, h.authenticate_publickey_with(user, key, rsa_hash, &mut agent)).await {
                    Ok(Ok(russh::client::AuthResult::Success)) => {
                        log::info!("remote: logged in with a key of the agent");
                        return Ok(());
                    }
                    Ok(Ok(russh::client::AuthResult::Failure { remaining_methods, .. })) => methods = Some(remaining_methods),
                    Ok(Err(e)) => log::debug!("remote: the agent did not sign: {e}"),
                    Err(_) => return Err(offline("the server or the agent did not answer in time")),
                }
            }
        }
    }

    // 2. the saved host's key file, then the default ones
    if allows(&methods, MethodKind::PublicKey) {
        let mut files: Vec<PathBuf> = t.key_file.iter().cloned().collect();
        if let Some(d) = &cfg.ssh_dir {
            files.extend(["id_ed25519", "id_ecdsa", "id_rsa"].iter().map(|n| d.join(n)));
        }
        let mut seen = HashSet::new();
        for f in files {
            if !seen.insert(f.clone()) || !f.is_file() {
                continue;
            }
            let Some(key) = load_key(&f, cfg, prompter, shared).await? else { continue };
            let k = PrivateKeyWithHashAlg::new(key, rsa_hash);
            match step(limit, h.authenticate_publickey(user, k)).await? {
                russh::client::AuthResult::Success => {
                    log::info!("remote: logged in with a key file");
                    return Ok(());
                }
                russh::client::AuthResult::Failure { remaining_methods, .. } => methods = Some(remaining_methods),
            }
        }
    }

    // 3. a password (kept in memory for this run; saved in the keyring when asked; else asked), or the server's questions
    // the password was right and the server wants a second step (`password,keyboard-interactive`)
    let mut second = false;
    if allows(&methods, MethodKind::Password) {
        // (the keyring calls run off the runtime's worker: a locked Secret Service waits for the user's unlock answer)
        let id = SecretId::password("sftp", user, &t.host, t.port);
        let mut retry = false;
        for _ in 0..3 {
            // a password in memory only goes to the host key it was typed for
            let cached = lock(&shared.passwords).get(&t.key).filter(|(fp, _)| fp == host_fp).map(|(_, p)| p.clone());
            // a saved one only to a host key known_hosts has (not to one trusted once, whatever key that was)
            let known = match cached {
                _ if retry => None,
                Some(p) => Some(p),
                None if host_known => cfg.vault.get_async(&id).await,
                None => None,
            };
            let pw = match known {
                Some(p) => p,
                None => {
                    let keyring = cfg.vault.state_async().await;
                    prompt::ask_secret(&**prompter, SecretQuestion::Password { account: account.clone(), retry, unencrypted: false, keyring }).await.ok_or(FsError::Cancelled)?
                }
            };
            match step(limit, h.authenticate_password(user, pw.as_str())).await? {
                russh::client::AuthResult::Success => {
                    cfg.vault.keep_if_asked_async(&id, &pw).await;
                    lock(&shared.passwords).insert(t.key.clone(), (host_fp.to_string(), pw.remembered(false)));
                    log::info!("remote: logged in with a password");
                    return Ok(());
                }
                russh::client::AuthResult::Failure { remaining_methods, partial_success: true } => {
                    cfg.vault.keep_if_asked_async(&id, &pw).await;
                    lock(&shared.passwords).insert(t.key.clone(), (host_fp.to_string(), pw.remembered(false)));
                    log::info!("remote: the password was taken; the server asks for more");
                    methods = Some(remaining_methods);
                    second = true;
                    break;
                }
                russh::client::AuthResult::Failure { .. } => {
                    lock(&shared.passwords).remove(&t.key);
                    // a saved password the server refuses is deleted from the keyring (then asked)
                    cfg.vault.refused_async(&id, &pw).await;
                    retry = true;
                }
            }
        }
    }
    if (second || !allows(&methods, MethodKind::Password)) && allows(&methods, MethodKind::KeyboardInteractive) {
        use russh::client::KeyboardInteractiveAuthResponse as R;
        let mut r = step(limit, h.authenticate_keyboard_interactive_start(user, None)).await?;
        // a server that asks without end (empty questions too) is given up on after a few rounds
        let mut rounds = 0;
        loop {
            rounds += 1;
            if rounds > 10 {
                return Err(FsError::Auth(format!("{account} kept asking questions; leaf stopped")));
            }
            match r {
                R::Success => {
                    log::info!("remote: logged in (keyboard-interactive)");
                    return Ok(());
                }
                R::Failure { .. } => break,
                R::InfoRequest { prompts, .. } => {
                    if prompts.len() > 16 {
                        return Err(FsError::Auth(format!("{account} asked too many questions at once")));
                    }
                    // (russh takes the answers as plain Strings: that copy is not wiped, a limit of its API)
                    let mut answers = Vec::with_capacity(prompts.len());
                    for p in prompts {
                        let q = SecretQuestion::Server { account: account.clone(), prompt: p.prompt, echo: p.echo };
                        let a = prompt::ask_secret(&**prompter, q).await.ok_or(FsError::Cancelled)?;
                        answers.push(a.as_str().to_string());
                    }
                    r = step(limit, h.authenticate_keyboard_interactive_respond(answers)).await?;
                }
            }
        }
    }
    Err(FsError::Auth(format!("{account} did not accept any key or password")))
}

/// A key file, unlocked with its passphrase when it has one (asked; the unlocked key is kept for this run).
/// `None`: not readable, or the user cancelled the passphrase.
async fn load_key(f: &Path, cfg: &Config, prompter: &Arc<dyn Prompter>, shared: &Arc<Shared>) -> Result<Option<Arc<PrivateKey>>, FsError> {
    if let Some(k) = lock(&shared.keys).get(f) {
        return Ok(Some(k.clone()));
    }
    let text = match std::fs::read_to_string(f) {
        Ok(t) => Zeroizing::new(t),
        Err(e) => {
            log::warn!("remote: {} is not readable: {e}", f.display());
            return Ok(None);
        }
    };
    match russh::keys::decode_secret_key(&text, None) {
        Ok(k) => return Ok(Some(Arc::new(k))),
        Err(russh::keys::Error::KeyIsEncrypted) => {}
        Err(e) => {
            log::warn!("remote: {} is not a key leaf can read: {e}", f.display());
            return Ok(None);
        }
    }
    // a passphrase saved in the keyring first; a wrong one is deleted there and asked
    let id = SecretId::passphrase(f);
    if let Some(pass) = cfg.vault.get_async(&id).await {
        if let Ok(k) = russh::keys::decode_secret_key(&text, Some(pass.as_str())) {
            let k = Arc::new(k);
            lock(&shared.keys).insert(f.to_path_buf(), k.clone());
            return Ok(Some(k));
        }
        cfg.vault.refused_async(&id, &pass).await;
    }
    let mut retry = false;
    for _ in 0..3 {
        let keyring = cfg.vault.state_async().await;
        let q = SecretQuestion::Passphrase { key_file: f.display().to_string(), retry, keyring };
        let Some(pass) = prompt::ask_secret(&**prompter, q).await else { return Ok(None) };
        match russh::keys::decode_secret_key(&text, Some(pass.as_str())) {
            Ok(k) => {
                cfg.vault.keep_if_asked_async(&id, &pass).await;
                let k = Arc::new(k);
                lock(&shared.keys).insert(f.to_path_buf(), k.clone());
                return Ok(Some(k));
            }
            Err(_) => retry = true,
        }
    }
    Ok(None)
}

type Agent = russh::keys::agent::client::AgentClient<Box<dyn russh::keys::agent::client::AgentStream + Send + Unpin + 'static>>;

/// The running agent: the Windows OpenSSH agent's pipe (or `SSH_AUTH_SOCK` when it names a pipe), `SSH_AUTH_SOCK` on Unix.
async fn agent() -> Option<Agent> {
    #[cfg(windows)]
    {
        let pipe = std::env::var("SSH_AUTH_SOCK").ok().filter(|s| s.starts_with(r"\\.\pipe\")).unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".into());
        match russh::keys::agent::client::AgentClient::connect_named_pipe(&pipe).await {
            Ok(a) => Some(a.dynamic()),
            Err(e) => {
                log::debug!("remote: no agent at {pipe}: {e}");
                None
            }
        }
    }
    #[cfg(unix)]
    {
        match russh::keys::agent::client::AgentClient::connect_env().await {
            Ok(a) => Some(a.dynamic()),
            Err(e) => {
                log::debug!("remote: no agent: {e}");
                None
            }
        }
    }
}

/// What a command run on the server printed (standard output only, capped) and how it ended.
#[derive(Debug, Clone, Default)]
pub struct ExecOut {
    pub stdout: String,
    /// The command's exit code; none when the server did not tell.
    pub code: Option<u32>,
    /// More output came than `EXEC_CAP` and was dropped.
    pub truncated: bool,
}

/// What a command printed, as bytes.
#[derive(Debug, Clone, Default)]
pub(crate) struct RawOut {
    pub stdout: Vec<u8>,
    /// The start of its standard error (64 KiB at most).
    pub stderr: Vec<u8>,
    pub code: Option<u32>,
    pub truncated: bool,
}

/// How long a Cancel waits for a copy command's pid line before it gives up stopping it.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// The most output of a command that is kept.
const EXEC_CAP: usize = 4 * 1024 * 1024;

impl Conn {
    /// What kind of machine the server is: asked once (`uname -s`, 5 seconds at most), then kept with this connection. A server
    /// that runs no commands, answers with something else (a menu shell) or does not answer in time is `Unknown`; this never fails.
    pub async fn family(&self) -> crate::hostkind::HostFamily {
        *self
            .family
            .get_or_init(|| async {
                // (all of it within a few seconds: a menu shell that never answers the exec request is no reason to wait)
                let asked = tokio::time::timeout(crate::hostkind::ASK_LIMIT + Duration::from_secs(2), self.exec(crate::hostkind::PROBE, crate::hostkind::ASK_LIMIT)).await;
                match asked {
                    Ok(Ok(o)) => crate::hostkind::parse_probe(&o.stdout),
                    Ok(Err(e)) => {
                        log::info!("remote: the server's kind is unknown ({e})");
                        crate::hostkind::HostFamily::Unknown
                    }
                    Err(_) => {
                        log::info!("remote: the server did not answer about its kind");
                        crate::hostkind::HostFamily::Unknown
                    }
                }
            })
            .await
    }

    /// Runs `command` (the server's shell parses it) on a new channel of this connection and collects what it prints, waiting
    /// at most `limit` in all.
    pub async fn exec(&self, command: &str, limit: Duration) -> Result<ExecOut, FsError> {
        let raw = self.exec_raw(command, limit).await?;
        Ok(ExecOut { stdout: String::from_utf8_lossy(&raw.stdout).into_owned(), code: raw.code, truncated: raw.truncated })
    }

    /// `exec` with the bytes as they came (standard output and, apart, standard error), for output that is not text (`cat`
    /// of a file, NUL-separated names). No PTY is asked for: the bytes are not translated on the way.
    pub(crate) async fn exec_raw(&self, command: &str, limit: Duration) -> Result<RawOut, FsError> {
        let mut ch = self.open_exec(command).await?;
        let mut out = RawOut::default();
        let read = async {
            while let Some(msg) = ch.wait().await {
                match msg {
                    russh::ChannelMsg::Data { data } => {
                        let room = EXEC_CAP.saturating_sub(out.stdout.len());
                        if data.len() > room {
                            out.truncated = true;
                        }
                        out.stdout.extend_from_slice(&data[..data.len().min(room)]);
                    }
                    russh::ChannelMsg::ExtendedData { data, ext: 1 } => {
                        let room = (64 * 1024usize).saturating_sub(out.stderr.len());
                        out.stderr.extend_from_slice(&data[..data.len().min(room)]);
                    }
                    russh::ChannelMsg::ExitStatus { exit_status } => out.code = Some(exit_status),
                    russh::ChannelMsg::Close => break,
                    _ => {}
                }
            }
        };
        if tokio::time::timeout(limit, read).await.is_err() {
            let _ = ch.close().await;
            return Err(offline("the server did not finish the command in time"));
        }
        self.touch();
        Ok(out)
    }

    /// A new exec channel running `command` (in `sh -c`; no PTY), for a caller that streams its input or output.
    pub(crate) async fn open_exec(&self, command: &str) -> Result<russh::Channel<client::Msg>, FsError> {
        let ch = step(self.limit_open(), self.handle.channel_open_session()).await?;
        // (`sh -c`: the account's own shell may be csh, which does not read POSIX syntax)
        step(self.limit_open(), ch.exec(true, crate::hostkind::posix(command).into_bytes())).await?;
        Ok(ch)
    }

    /// Runs a copy command (`crate::server_copy::copy_command`) on a new channel and follows it until it ends, with no time
    /// limit: every piece of output goes to `on_text`; with `poll`, that command runs once a second beside it and its output
    /// goes to `on_poll`. While `paused` the command's process group is stopped (SIGSTOP / SIGCONT). When `cancelled` turns true the process group the command named (`leaf-pid`) is signalled, the end
    /// awaited a few seconds, and `Cancelled` returned. A Cancel before the pid line came waits for it up to `STOP_WAIT`; when
    /// none comes the copy may still run there: `Ended::unstopped` is set (never a clean `Cancelled`).
    pub async fn exec_watch(
        &self,
        command: &str,
        poll: Option<&str>,
        cancelled: &dyn Fn() -> bool,
        paused: &dyn Fn() -> bool,
        on_text: &mut dyn FnMut(&str),
        on_poll: &mut dyn FnMut(&ExecOut),
    ) -> Result<crate::server_copy::Ended, FsError> {
        use crate::server_copy::{Ended, kill_command, parse_pid, pause_command};
        enum Ev {
            Msg(Option<russh::ChannelMsg>),
            Tick,
        }
        let mut ch = step(self.limit_open(), self.handle.channel_open_session()).await?;
        step(self.limit_open(), ch.exec(true, crate::hostkind::posix(command).into_bytes())).await?;
        let mut end = Ended::default();
        let mut pid = None;
        let mut head = String::new();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let mut polled = Instant::now();
        // since when a Cancel waits for the pid line
        let mut stopping: Option<Instant> = None;
        // the process group is stopped (SIGSTOP) for the job's Pause
        let mut held = false;
        loop {
            let ev = tokio::select! {
                m = ch.wait() => Ev::Msg(m),
                _ = tick.tick() => Ev::Tick,
            };
            match ev {
                Ev::Msg(Some(russh::ChannelMsg::Data { data })) => {
                    let text = String::from_utf8_lossy(&data);
                    if pid.is_none() {
                        // (whole lines only; what comes before the pid line, a login banner, is dropped as it passes)
                        head.push_str(&text);
                        pid = parse_pid(&head);
                        end.started = pid.is_some();
                        if let Some(i) = head.rfind('\n') {
                            head.drain(..=i);
                        }
                        if head.len() > 64 * 1024 {
                            head.clear();
                        }
                    }
                    if let Some(l) = text.split(['\r', '\n']).map(str::trim).rfind(|l| !l.is_empty() && !l.starts_with("leaf-pid ") && crate::server_copy::parse_rsync_progress(l).is_none()) {
                        end.last_line = l.chars().take(300).collect();
                    }
                    on_text(&text);
                }
                Ev::Msg(Some(russh::ChannelMsg::ExitStatus { exit_status })) => end.code = Some(exit_status),
                Ev::Msg(Some(russh::ChannelMsg::Close) | None) => break,
                Ev::Msg(Some(_)) => {}
                Ev::Tick => {
                    self.touch();
                    if stopping.is_none() && cancelled() {
                        stopping = Some(Instant::now());
                    }
                    if let Some(since) = stopping {
                        match pid {
                            Some(p) => {
                                let _ = self.exec(&kill_command(p), Duration::from_secs(15)).await;
                            }
                            // (the pid line may be on its way: output is still read meanwhile)
                            None if since.elapsed() < STOP_WAIT => continue,
                            None => {
                                let _ = ch.close().await;
                                end.unstopped = true;
                                return Ok(end);
                            }
                        }
                        let _ = ch.close().await;
                        // (the copy may still write for a moment: the part is removed after it ended)
                        let _ = tokio::time::timeout(Duration::from_secs(5), async {
                            while let Some(m) = ch.wait().await {
                                if matches!(m, russh::ChannelMsg::Close) {
                                    break;
                                }
                            }
                        })
                        .await;
                        return Err(FsError::Cancelled);
                    }
                    // Pause: the copy's process group is stopped there, and continued on Resume
                    if let Some(p) = pid
                        && paused() != held
                        && self.exec(&pause_command(p, !held), Duration::from_secs(15)).await.is_ok_and(|o| o.code == Some(0))
                    {
                        held = !held;
                    }
                    if held {
                        continue;
                    }
                    if let Some(p) = poll
                        && end.started
                        && polled.elapsed() >= Duration::from_secs(1)
                    {
                        polled = Instant::now();
                        if let Ok(o) = self.exec(p, Duration::from_secs(10)).await {
                            on_poll(&o);
                        }
                    }
                }
            }
        }
        self.touch();
        // (cancelled while waiting for the pid, and the copy ended by itself meanwhile: nothing runs there any more)
        if stopping.is_some() {
            return Err(FsError::Cancelled);
        }
        Ok(end)
    }

    fn limit_open(&self) -> Duration {
        Duration::from_secs(30)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only an explicit refusal of the subsystem lets the shell stand in; a channel that closes or a program that ends while
    /// SFTP starts is an error that names the host's File access setting.
    #[test]
    fn shell_fallback_only_on_refusal() {
        assert!(matches!(sftp_failure(SftpStart::Refused, true), SftpOpen::Refused(_)));
        for start in [SftpStart::Closed, SftpStart::Ended(127), SftpStart::NoAnswer("unexpected bytes".into())] {
            match sftp_failure(start.clone(), true) {
                SftpOpen::Silent(m) => assert!(!m.is_empty(), "{start:?}"),
                other => panic!("{start:?} must be an error, not {other:?}"),
            }
        }
        // the connection itself broke: offline, never the shell
        assert!(matches!(sftp_failure(SftpStart::Refused, false), SftpOpen::Failed(FsError::Offline(_))));
        // the shell stands in only on the server's own clear word
        assert!(says_no_sftp("Welcome\r\nleaf-sftp-none\r\n"));
        for unclear in ["", "leaf-sftp-there", "leaf-sftp-none\nleaf-sftp-there", "sh: leaf-sftp-none: not found", "1) Logout\n2) Shell"] {
            assert!(!says_no_sftp(unclear), "{unclear}");
        }
    }
}
