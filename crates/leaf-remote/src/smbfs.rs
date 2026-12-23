//! `SmbFs`: `smb://[user@]host[:port]/share/dir` through `leaf-vfs`, spoken by leaf itself (the `smb2` crate: SMB 2 and 3,
//! NTLM). Nothing has to be installed or mounted. Windows opens `smb://` as a `\\host\share` folder and never comes here.
//!
//! Writes and deletes, for a reviewer:
//! - `open_write` to a real name writes a hidden temporary file beside it (created exclusively) and renames it over the real
//!   name in `finish`, after flush and close succeeded: a cut connection leaves the old file as it was. A part file of the
//!   generic copy (`.name.<n>.leaf-part`) is written in place, created exclusively. `WriteMode::At` writes into the existing
//!   file, only when the server can prove it is still the same one.
//! - `rename` without `replace` is the protocol's own no-replace rename (no check before it that another writer could slip
//!   past). With `replace` only a file is replaced.
//! - `remove` never goes through a link: a recursive remove asks the server about every folder before it enters it, unlinks
//!   what the server calls a link, and does not enter a folder that is one of its own parents. A server that shows a symbolic
//!   link as the folder it points to (Samba before 4.23 with "follow symlinks") cannot be told apart by any SMB client.
//! - The server's list of shares and a share itself are not items: nothing creates, renames, writes or removes them.
//! - A call that changes something is never sent a second time after a lost connection; only reading is repeated once.
//!
//! One session per user and server, shared by every pane (requests overlap on it); closed after a while unused.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use leaf_vfs::{Caps, Entry, EntryKind, Fs, FsError, Kind, Meta, MetaChange, Space, VPath, WatchCallback, WatchEvent, WatchGuard, WriteMode, WriteOpts, WriteSink};
use smb2::client::Connection;
use smb2::client::stream::{FileReader, FileWriter, WriteCheckpoint};
use smb2::types::status::NtStatus;
use smb2::{ClientConfig, ErrorKind, FileIdentity, SmbClient, Tree};

use crate::conn::{self, Config};
use crate::prompt::{Prompter, Secret};
use crate::smb::{Login, Tried};

const PORT: u16 = 445;
/// Bytes of one read or write request, and how many reads are on their way at once.
const CHUNK: usize = 512 * 1024;
const AHEAD: usize = 4;

const UNSERVABLE: &str = "leaf could not talk to this server: it hung up, or offers only what leaf cannot speak itself (SMB 1, or a domain sign-in without passwords). Install the desktop's SMB support (gvfs-smb) and open it again";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn words(s: &str) -> FsError {
    FsError::Other(s.into())
}

/// The server and user an address stands for.
struct Target {
    /// `user@host:port` (the user as the address names it, empty when it names none): the pool's key.
    key: String,
    host: String,
    port: u16,
    user: Option<String>,
}

fn target(v: &VPath) -> Result<Target, FsError> {
    let host = v.host().to_ascii_lowercase();
    if host.is_empty() {
        return Err(words("The address has no server name"));
    }
    let port = v.port().unwrap_or(PORT);
    let user = v.user().filter(|u| !u.is_empty()).map(str::to_string);
    Ok(Target { key: format!("{}@{host}:{port}", user.as_deref().unwrap_or("")), host, port, user })
}

/// The share of an address and the path inside it (`/` separated, empty for the share itself).
fn split(v: &VPath) -> Result<(Option<String>, String), FsError> {
    let mut parts = v.segments();
    let share = parts.next().map(str::to_string);
    let rest: Vec<&str> = parts.collect();
    if share.iter().map(String::as_str).chain(rest.iter().copied()).any(|s| s == "." || s == ".." || s.contains('\0')) {
        return Err(words("This name cannot be used"));
    }
    Ok((share, rest.join("/")))
}

/// Whether `v` lies inside a share (the server's list and a share itself do not).
fn is_item(v: &VPath) -> bool {
    v.segments().nth(1).is_some()
}

/// `DOMAIN\name` (or `DOMAIN;name`) as name and domain; `name@domain` goes as it is (the server reads it).
fn split_user(user: &str) -> (&str, &str) {
    match user.split_once(['\\', ';']) {
        Some((domain, name)) => (name, domain),
        None => (user, ""),
    }
}

fn server_name(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

struct Session {
    /// Locked only to connect a share and to list the shares; everything else runs on clones of `conn`.
    client: tokio::sync::Mutex<SmbClient>,
    conn: Connection,
    trees: Mutex<HashMap<String, (Arc<Tree>, Connection)>>,
    guest: bool,
    /// Open readers, writers, watches and running calls: an idle close waits for them.
    busy: AtomicUsize,
    born: Instant,
    last_used: AtomicU64,
}

impl Session {
    fn new(client: SmbClient, guest: bool) -> Session {
        let conn = client.connection().clone();
        Session { client: tokio::sync::Mutex::new(client), conn, trees: Mutex::default(), guest, busy: AtomicUsize::new(0), born: Instant::now(), last_used: AtomicU64::new(0) }
    }
    fn touch(&self) {
        self.last_used.store(self.born.elapsed().as_secs(), Ordering::Relaxed);
    }
    fn idle_for(&self) -> Duration {
        Duration::from_secs(self.born.elapsed().as_secs().saturating_sub(self.last_used.load(Ordering::Relaxed)))
    }
}

/// Keeps a session from being closed as idle.
struct Busy(Arc<Session>);

impl Busy {
    fn new(s: &Arc<Session>) -> Busy {
        s.busy.fetch_add(1, Ordering::Relaxed);
        s.touch();
        Busy(s.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.touch();
        self.0.busy.fetch_sub(1, Ordering::Relaxed);
    }
}

type Slot = Arc<Mutex<Option<Arc<Session>>>>;

/// A share ready for requests.
struct Ready {
    session: Arc<Session>,
    tree: Arc<Tree>,
    conn: Connection,
}

/// Why no session could be made: a plain failure, or a server leaf's client cannot serve at all.
enum NoSession {
    Failed(FsError),
    Unservable(FsError),
}

impl From<NoSession> for FsError {
    fn from(e: NoSession) -> FsError {
        match e {
            NoSession::Failed(e) | NoSession::Unservable(e) => e,
        }
    }
}

#[derive(Default)]
struct Shared {
    pool: Mutex<HashMap<String, Slot>>,
}

pub struct SmbFs {
    cfg: Config,
    prompter: Arc<dyn Prompter>,
    shared: Arc<Shared>,
    /// What worked this run (memory only), so a session that was closed opens again without a question.
    memory: Mutex<HashMap<String, (String, Secret)>>,
    /// Servers where a guest session was refused something: they are asked for a login.
    no_guest: Mutex<HashSet<String>>,
    /// The desktop's own mount (`gvfs`), for a server leaf's client cannot serve.
    other: Option<Arc<dyn Fs>>,
    elsewhere: Mutex<HashSet<String>>,
    idle_watch: OnceLock<()>,
}

impl SmbFs {
    pub fn new(cfg: Config, prompter: Arc<dyn Prompter>) -> SmbFs {
        SmbFs { cfg, prompter, shared: Arc::default(), memory: Mutex::default(), no_guest: Mutex::default(), other: None, elsewhere: Mutex::default(), idle_watch: OnceLock::new() }
    }

    pub fn with_fallback(mut self, other: Arc<dyn Fs>) -> SmbFs {
        self.other = Some(other);
        self
    }

    /// Closes the sessions of `host` and forgets the passwords kept in memory for it. `true`: one was open.
    pub fn disconnect(&self, host: &str) -> bool {
        let suffix = format!("@{}:", host.to_ascii_lowercase());
        lock(&self.memory).retain(|k, _| !k.contains(&suffix));
        lock(&self.no_guest).retain(|k| !k.contains(&suffix));
        let slots: Vec<Slot> = lock(&self.shared.pool).iter().filter(|(k, _)| k.contains(&suffix)).map(|(_, s)| s.clone()).collect();
        let mut had = false;
        for slot in slots {
            if let Ok(mut g) = slot.try_lock()
                && let Some(s) = g.take()
            {
                had = true;
                let _in_runtime = conn::rt().enter();
                drop(s);
            }
        }
        had
    }

    /// Whether a session to the server of `v` is open now; never connects.
    pub fn is_connected(&self, v: &VPath) -> bool {
        let Ok(t) = target(v) else { return false };
        let Some(slot) = lock(&self.shared.pool).get(&t.key).cloned() else { return false };
        slot.try_lock().is_ok_and(|g| g.as_ref().is_some_and(|s| !s.conn.is_disconnected()))
    }

    fn slot(&self, key: &str) -> Slot {
        lock(&self.shared.pool).entry(key.to_string()).or_default().clone()
    }

    /// Forgets a session that broke (never a newer one that took its place).
    fn forget(&self, key: &str, broken: &Arc<Session>) {
        let slot = self.slot(key);
        if let Ok(mut g) = slot.try_lock()
            && g.as_ref().is_some_and(|s| Arc::ptr_eq(s, broken))
        {
            *g = None;
        }
    }

    // -------------------------------------------------------------------------------------------- connecting

    async fn client(&self, t: &Target, user: &str, password: &str) -> Result<SmbClient, smb2::Error> {
        let (name, domain) = split_user(user);
        SmbClient::connect(ClientConfig {
            addr: server_name(&t.host, t.port),
            username: name.to_string(),
            password: password.to_string(),
            domain: domain.to_string(),
            timeout: self.cfg.connect_timeout,
            response_timeout: Some(self.cfg.op_timeout),
            // (a session that died is replaced here, so that nothing is ever sent twice behind the caller's back)
            auto_reconnect: false,
            ..ClientConfig::default()
        })
        .await
    }

    /// The session of the address's server, logging in when there is none. `share`: the one that is wanted, so a saved
    /// password of that share is preferred and a guest is only taken when it may enter it.
    fn session(&self, t: &Target, share: Option<&str>, cancelled: &dyn Fn() -> bool) -> Result<Arc<Session>, NoSession> {
        let slot = self.slot(&t.key);
        // one sign-in per server at a time: a second pane waits for the first one's answer
        let mut g = lock(&slot);
        if let Some(s) = g.as_ref()
            && !s.conn.is_disconnected()
        {
            s.touch();
            return Ok(s.clone());
        }
        *g = None;
        let s = Arc::new(self.sign_in(t, share, cancelled)?);
        s.touch();
        *g = Some(s.clone());
        drop(g);
        self.start_idle_watch();
        Ok(s)
    }

    fn sign_in(&self, t: &Target, share: Option<&str>, cancelled: &dyn Fn() -> bool) -> Result<Session, NoSession> {
        let attempt = |user: &str, password: &str| -> Result<Result<SmbClient, smb2::Error>, NoSession> {
            conn::block_on(cancelled, async { Ok(self.client(t, user, password).await) }).map_err(NoSession::Failed)
        };
        let remembered = lock(&self.memory).get(&t.key).cloned();
        if let Some((user, secret)) = remembered {
            match attempt(&user, secret.as_str())? {
                Ok(c) => return Ok(Session::new(c, false)),
                Err(e) if refused(&e).is_some() => {
                    lock(&self.memory).remove(&t.key);
                }
                Err(e) => return Err(no_session(&e)),
            }
        }
        let (vault, prompter) = (self.cfg.vault.clone(), self.prompter.clone());
        let mut login = Login::server(&t.host, share.unwrap_or("IPC$"), t.user.as_deref(), vault, prompter);
        if t.user.is_none() && !lock(&self.no_guest).contains(&t.key) && !login.has_saved() {
            for user in ["", "Guest"] {
                match attempt(user, "")? {
                    Ok(mut c) => {
                        // a guest is only good when it may see what was asked for
                        let may = conn::block_on(cancelled, async {
                            Ok(match share {
                                Some(name) => c.connect_share(name).await.map(|_| ()),
                                None => c.list_shares().await.map(|_| ()),
                            })
                        })
                        .map_err(NoSession::Failed)?;
                        match may {
                            Ok(()) => return Ok(Session::new(c, true)),
                            Err(e) if lost(&e) => return Err(no_session(&e)),
                            Err(e) if e.kind() == ErrorKind::NotFound => return Err(NoSession::Failed(map_err(&e))),
                            Err(e) => log::debug!("remote: smb guest may not: {e}"),
                        }
                    }
                    Err(e) if refused(&e).is_some() || e.kind() == ErrorKind::AccessDenied => {}
                    Err(e) => return Err(no_session(&e)),
                }
            }
        }
        let mut done: Option<(SmbClient, String, Secret)> = None;
        let mut why: Option<NoSession> = None;
        let r = login.log_in(&mut |user, secret| match attempt(user, secret.as_str()) {
            Ok(Ok(c)) => {
                done = Some((c, user.to_string(), secret.clone()));
                Tried::Worked
            }
            Ok(Err(e)) => match refused(&e) {
                Some(Refused::Password) => Tried::Wrong,
                Some(Refused::Account) => Tried::Denied,
                None => {
                    why = Some(no_session(&e));
                    Tried::Failed(FsError::Cancelled)
                }
            },
            Err(n) => {
                why = Some(n);
                Tried::Failed(FsError::Cancelled)
            }
        });
        if let Err(e) = r {
            return Err(why.unwrap_or(NoSession::Failed(e)));
        }
        let Some((client, user, secret)) = done else { return Err(NoSession::Failed(FsError::Cancelled)) };
        lock(&self.memory).insert(t.key.clone(), (user, secret));
        Ok(Session::new(client, false))
    }

    /// The tree of `share` on the session (connected once).
    fn tree(&self, s: &Arc<Session>, share: &str, cancelled: &dyn Fn() -> bool) -> Result<Result<(Arc<Tree>, Connection), smb2::Error>, FsError> {
        let name = share.to_lowercase();
        if let Some(t) = lock(&s.trees).get(&name) {
            return Ok(Ok(t.clone()));
        }
        let r = conn::block_on(cancelled, async {
            let mut c = s.client.lock().await;
            Ok(match c.connect_share(share).await {
                Ok(tree) => c.connection_for(&tree).map(|conn| (Arc::new(tree), conn)),
                Err(e) => Err(e),
            })
        })?;
        if let Ok(t) = &r {
            lock(&s.trees).insert(name, t.clone());
        }
        Ok(r)
    }

    /// A share with a live session. A lost connection is tried once more here: nothing has been changed yet.
    fn ready(&self, v: &VPath, share: &str, cancelled: &dyn Fn() -> bool) -> Result<Ready, FsError> {
        let t = target(v)?;
        let mut tries = 0;
        loop {
            tries += 1;
            let session = self.session(&t, Some(share), cancelled)?;
            match self.tree(&session, share, cancelled)? {
                Ok((tree, conn)) => return Ok(Ready { session, tree, conn }),
                Err(e) if lost(&e) => {
                    self.forget(&t.key, &session);
                    if tries >= 2 {
                        return Err(map_err(&e));
                    }
                }
                // a guest that may not enter: ask for a login instead
                Err(e) if session.guest && e.kind() == ErrorKind::AccessDenied && tries < 2 => {
                    lock(&self.no_guest).insert(t.key.clone());
                    self.forget(&t.key, &session);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => return Err(words("This server has no share of that name")),
                Err(e) => return Err(map_err(&e)),
            }
        }
    }

    /// Runs `op` on a share. `again`: the call only reads, so a lost connection repeats it once. A call that changes
    /// something is never repeated and never cancelled half way.
    fn run<T>(&self, v: &VPath, again: bool, cancelled: &dyn Fn() -> bool, op: impl AsyncFn(&Arc<Tree>, &mut Connection) -> Result<T, smb2::Error>) -> Result<T, FsError> {
        self.run_on(v, again, cancelled, op).map(|(x, _)| x)
    }

    /// `run`, also handing out the session: for what stays open on it (a reader, a listing, a watch).
    fn run_on<T>(&self, v: &VPath, again: bool, cancelled: &dyn Fn() -> bool, op: impl AsyncFn(&Arc<Tree>, &mut Connection) -> Result<T, smb2::Error>) -> Result<(T, Busy), FsError> {
        let (share, _) = split(v)?;
        let share = share.ok_or(FsError::Denied)?;
        let mut tries = 0;
        loop {
            tries += 1;
            let mut r = self.ready(v, &share, cancelled)?;
            let busy = Busy::new(&r.session);
            match conn::block_on(cancelled, async { Ok(op(&r.tree, &mut r.conn).await) })? {
                Ok(x) => return Ok((x, busy)),
                Err(e) => {
                    if lost(&e) {
                        self.forget(&target(v)?.key, &r.session);
                        if again && tries < 2 && !cancelled() {
                            log::info!("remote: the SMB connection broke ({e}); connecting again");
                            continue;
                        }
                    }
                    return Err(map_err(&e));
                }
            }
        }
    }

    /// The desktop's mount, when this server has to go through it. Connects (and finds out) when nothing is known yet.
    fn route(&self, v: &VPath, cancelled: &dyn Fn() -> bool) -> Result<Option<Arc<dyn Fs>>, FsError> {
        let Some(other) = &self.other else { return Ok(None) };
        let t = target(v)?;
        if lock(&self.elsewhere).contains(&t.key) {
            return Ok(Some(other.clone()));
        }
        let (share, _) = split(v)?;
        match self.session(&t, share.as_deref(), cancelled) {
            Ok(_) => Ok(None),
            // (the share is tried, not `v`: that may be a name that is only about to be made)
            Err(NoSession::Unservable(ours)) => match other.stat(&v.with_path(share.as_deref().unwrap_or_default())) {
                Ok(_) => {
                    lock(&self.elsewhere).insert(t.key);
                    Ok(Some(other.clone()))
                }
                Err(e) => Err(FsError::Other(format!("{ours}. ({e})"))),
            },
            Err(NoSession::Failed(e)) => Err(e),
        }
    }

    fn start_idle_watch(&self) {
        if self.idle_watch.set(()).is_err() {
            return;
        }
        let me = Arc::downgrade(&self.shared);
        let idle_after = self.cfg.idle_after;
        conn::rt().spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30).min(idle_after)).await;
                let Some(me) = me.upgrade() else { return };
                let slots: Vec<Slot> = lock(&me.pool).values().cloned().collect();
                for slot in slots {
                    let Ok(mut g) = slot.try_lock() else { continue };
                    if g.as_ref().is_some_and(|s| s.conn.is_disconnected() || (s.busy.load(Ordering::Relaxed) == 0 && s.idle_for() >= idle_after)) {
                        log::info!("remote: closing an idle SMB connection");
                        *g = None;
                    }
                }
            }
        });
    }

    // -------------------------------------------------------------------------------------------- reading

    fn shares(&self, v: &VPath, cancelled: &dyn Fn() -> bool) -> Result<Vec<Entry>, FsError> {
        let t = target(v)?;
        let mut tries = 0;
        loop {
            tries += 1;
            let s = self.session(&t, None, cancelled)?;
            let r = conn::block_on(cancelled, async { Ok(s.client.lock().await.list_shares().await) })?;
            match r {
                Ok(list) => {
                    return Ok(list
                        .iter()
                        .filter(|sh| leaf_vfs::names::address_problem(&sh.name).is_none())
                        .map(|sh| Entry::new(&sh.name, EntryKind::Dir, 0, 0, 0, rf_core::attrs::DIRECTORY))
                        .collect());
                }
                Err(e) if lost(&e) && tries < 2 => self.forget(&t.key, &s),
                Err(e) if s.guest && e.kind() == ErrorKind::AccessDenied && tries < 2 => {
                    lock(&self.no_guest).insert(t.key.clone());
                    self.forget(&t.key, &s);
                }
                Err(e) => return Err(map_err(&e)),
            }
        }
    }

    fn lstat(&self, p: &VPath, cancelled: &dyn Fn() -> bool) -> Result<(Meta, Option<FileIdentity>), FsError> {
        let (_, rel) = split(p)?;
        let rel = rel.as_str();
        self.run(p, true, cancelled, async |tree, conn| {
            let (i, id) = tree.stat_with_identity(conn, rel).await?;
            let kind = if i.is_link() {
                Kind::Link
            } else if i.is_directory {
                Kind::Dir
            } else {
                Kind::File
            };
            let size = if kind == Kind::File { i.size } else { 0 };
            Ok((Meta { kind, size, modified_ms: unix_ms(i.modified.to_system_time()), created_ms: unix_ms(i.created.to_system_time()), mode: None }, id))
        })
    }

    /// What is at `p`, `None` when nothing is.
    fn existing(&self, p: &VPath) -> Result<Option<(Meta, Option<FileIdentity>)>, FsError> {
        match self.lstat(p, &|| false) {
            Ok(m) => Ok(Some(m)),
            Err(FsError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    // -------------------------------------------------------------------------------------------- removing

    fn delete_one(&self, p: &VPath, kind: Kind) -> Result<(), FsError> {
        let (_, rel) = split(p)?;
        let rel = rel.as_str();
        self.run(p, false, &|| false, async |tree, conn| match kind {
            Kind::File => tree.delete_file(conn, rel).await,
            Kind::Link => tree.delete_link(conn, rel).await,
            Kind::Dir => tree.delete_directory(conn, rel).await,
        })
    }

    /// A folder and everything in it. Each folder inside is asked about again before it is entered: what the server calls a
    /// link is unlinked, and a folder that is one of its own parents (`above`) is a link the server does not name.
    fn remove_tree(&self, dir: &VPath, above: &mut Vec<(FileIdentity, VPath)>, depth: usize) -> Result<(), FsError> {
        if depth >= leaf_vfs::copy::MAX_DEPTH {
            return Err(leaf_vfs::copy::too_deep());
        }
        let mut children = Vec::new();
        self.list(dir, 1024, &|| false, &mut |b| children.extend(b))?;
        for e in children {
            let child = leaf_vfs::names::address_child(dir, &e.name).map_err(|why| FsError::Other(format!("A name in the folder cannot be used ({why})")))?;
            if e.link {
                self.delete_one(&child, Kind::Link)?;
                continue;
            }
            if !e.is_dir() {
                self.delete_one(&child, Kind::File)?;
                continue;
            }
            let Some((m, id)) = self.existing(&child)? else { continue };
            match m.kind {
                Kind::Dir => {
                    if let Some(id) = id
                        && self.is_parent(&child, id, above)?
                    {
                        return Err(FsError::Other(format!("{} leads back to a folder above it (a link on the server); leaf stopped there", child.path())));
                    }
                    let pushed = id.map(|id| above.push((id, child.clone()))).is_some();
                    let r = self.remove_tree(&child, above, depth + 1);
                    if pushed {
                        above.pop();
                    }
                    r?;
                }
                k => self.delete_one(&child, k)?,
            }
        }
        // (fails with `NotEmpty` when anything is left, never takes it along)
        self.delete_one(dir, Kind::Dir)
    }

    /// Whether `child` is one of the folders above it. The same file number alone is not enough (a NAS gives the top of
    /// every volume inside a share the same one): both are asked again and their times compared too.
    fn is_parent(&self, child: &VPath, id: FileIdentity, above: &[(FileIdentity, VPath)]) -> Result<bool, FsError> {
        for (_, parent) in above.iter().filter(|(i, _)| *i == id) {
            let (c, p) = (self.lstat(child, &|| false)?.0, self.lstat(parent, &|| false)?.0);
            if (c.created_ms, c.modified_ms) == (p.created_ms, p.modified_ms) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // -------------------------------------------------------------------------------------------- writing

    fn writer(&self, p: &VPath, mode: WriteMode) -> Result<Box<dyn WriteSink>, FsError> {
        if !is_item(p) {
            return Err(FsError::Denied);
        }
        let (share, rel) = split(p)?;
        let share = share.ok_or(FsError::Denied)?;
        let existing = self.existing(p)?;
        if existing.as_ref().is_some_and(|(m, _)| m.kind == Kind::Dir) {
            return Err(FsError::Exists);
        }
        let part = crate::sftp::is_part_name(p.name());
        let mut temp = None;
        let at = match mode {
            WriteMode::At(off) => {
                let Some((m, identity)) = existing else { return Err(FsError::NotFound) };
                if m.kind == Kind::Link {
                    return Err(words("This is a link on the server; leaf does not write through it"));
                }
                if off > m.size {
                    return Err(words("the offset is past the end of the file"));
                }
                if identity.is_none() {
                    return Err(words("This server cannot continue a file that was cut off; copy it again"));
                }
                Some(WriteCheckpoint::new(off, identity))
            }
            WriteMode::CreateNew | WriteMode::Replace => {
                // (a part file of the copy is never truncated: one that is there belongs to another job)
                if existing.is_some() && (mode == WriteMode::CreateNew || part) {
                    return Err(FsError::Exists);
                }
                if !part {
                    let side = crate::sftp::side_name(p.name(), "leaf-up");
                    temp = Some(match rel.rsplit_once('/') {
                        Some((folder, _)) => format!("{folder}/{side}"),
                        None => side,
                    });
                }
                None
            }
        };
        // (ready and the file opened without a repeat: a create sent twice is not the same as once)
        let r = self.ready(p, &share, &|| false)?;
        let name = temp.as_deref().unwrap_or(&rel).to_string();
        let opened = conn::rt().block_on(async {
            match &at {
                Some(checkpoint) => r.tree.resume_file_writer(r.conn.clone(), &name, checkpoint).await,
                None => r.tree.create_file_writer_exclusive(r.conn.clone(), &name).await,
            }
        });
        let w = match opened {
            Ok(w) => w,
            Err(e) => {
                if lost(&e) {
                    self.forget(&target(p)?.key, &r.session);
                }
                return Err(map_err(&e));
            }
        };
        let place = temp.map(|temp| Place { temp, target: rel.clone(), replace: mode == WriteMode::Replace });
        Ok(Box::new(Writer { w: Some(w), busy: Busy::new(&r.session), tree: r.tree, conn: r.conn, buf: Vec::new(), accepted: 0, place, done: false, failed: false }))
    }
}

/// The server's refusal of a sign-in.
enum Refused {
    /// The name or the password is wrong.
    Password,
    /// The account may not sign in like this (disabled, hours, ...); the password may be right.
    Account,
}

fn refused(e: &smb2::Error) -> Option<Refused> {
    match e.kind() {
        ErrorKind::GuestSessionRefused => Some(Refused::Password),
        ErrorKind::AuthRequired if e.status() == Some(NtStatus::LOGON_FAILURE) => Some(Refused::Password),
        ErrorKind::AuthRequired if e.status().is_some() => Some(Refused::Account),
        ErrorKind::AccessDenied => Some(Refused::Account),
        _ => None,
    }
}

/// A failed connect in leaf's words.
fn no_session(e: &smb2::Error) -> NoSession {
    match e.kind() {
        ErrorKind::HostLookupFailed => NoSession::Failed(FsError::Offline("no server of that name was found".into())),
        ErrorKind::Unsupported | ErrorKind::InvalidData => NoSession::Unservable(words(UNSERVABLE)),
        // (a server that only knows SMB 1 hangs up on the first SMB 2 message)
        _ if matches!(e, smb2::Error::Disconnected) => NoSession::Unservable(words(UNSERVABLE)),
        _ => NoSession::Failed(match map_err(e) {
            FsError::Other(m) => FsError::Offline(m),
            e => e,
        }),
    }
}

/// The connection (or the session, or the share's tree) is gone.
fn lost(e: &smb2::Error) -> bool {
    matches!(e.kind(), ErrorKind::ConnectionLost | ErrorKind::TimedOut | ErrorKind::SessionExpired) || matches!(e, smb2::Error::Io(_))
}

const QUOTA_EXCEEDED: u32 = 0xC000_0044;
const DISK_QUOTA_EXCEEDED: u32 = 0xC000_0802;
const MEDIA_WRITE_PROTECTED: u32 = 0xC000_00A2;

fn map_err(e: &smb2::Error) -> FsError {
    if let Some(status) = e.status() {
        match status {
            NtStatus::NETWORK_NAME_DELETED => return FsError::Offline("the share is no longer there on the server".into()),
            NtStatus::DIRECTORY_NOT_EMPTY => return FsError::NotEmpty,
            NtStatus::DELETE_PENDING => return words("This is being deleted while someone else still has it open"),
            NtStatus::CANNOT_DELETE => return words("The server does not let this be deleted (it is marked read-only, or in use)"),
            NtStatus::PATH_NOT_COVERED => return words("This folder is a link to another server (DFS); open that server directly"),
            NtStatus(QUOTA_EXCEEDED | DISK_QUOTA_EXCEEDED) => return words("Your storage quota on the server is used up"),
            NtStatus(MEDIA_WRITE_PROTECTED) => return words("The share is read-only"),
            _ => {}
        }
    }
    match e.kind() {
        ErrorKind::NotFound => FsError::NotFound,
        ErrorKind::AccessDenied => FsError::Denied,
        ErrorKind::AlreadyExists => FsError::Exists,
        ErrorKind::SharingViolation => words("The file is in use by someone else"),
        ErrorKind::DiskFull => words("The server's disk is full"),
        ErrorKind::InvalidName => words("The server does not allow this name"),
        ErrorKind::IsADirectory => words("This is a folder"),
        ErrorKind::NotADirectory => words("This is not a folder"),
        ErrorKind::AuthRequired => FsError::Auth("check the user name and password".into()),
        ErrorKind::Cancelled => FsError::Cancelled,
        _ if lost(e) => FsError::Offline("the connection to the server was lost".into()),
        _ => FsError::Other(e.to_string()),
    }
}

fn unix_ms(t: Option<SystemTime>) -> i64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64)
}

fn entry_of(e: &smb2::DirectoryEntry) -> Entry {
    let (modified, created) = (unix_ms(e.modified.to_system_time()), unix_ms(e.created.to_system_time()));
    let mut attrs = 0;
    if e.attributes.0 & rf_core::attrs::HIDDEN != 0 {
        attrs |= rf_core::attrs::HIDDEN;
    }
    if e.attributes.0 & rf_core::attrs::READONLY != 0 {
        attrs |= rf_core::attrs::READONLY;
    }
    if e.is_link() {
        let mut out = Entry::new(&e.name, EntryKind::File, 0, modified, created, attrs | rf_core::attrs::REPARSE_POINT);
        out.link = true;
        out
    } else if e.is_directory {
        Entry::new(&e.name, EntryKind::Dir, 0, modified, created, attrs | rf_core::attrs::DIRECTORY)
    } else {
        Entry::new(&e.name, EntryKind::File, e.size, modified, created, attrs)
    }
}

impl Fs for SmbFs {
    fn caps(&self) -> Caps {
        Caps { write: true, set_times: true, links: true, free_space: true, watch: true, ..Caps::default() }
    }

    fn list(&self, dir: &VPath, batch: usize, cancelled: &dyn Fn() -> bool, on_batch: &mut dyn FnMut(Vec<Entry>)) -> Result<usize, FsError> {
        if let Some(o) = self.route(dir, cancelled)? {
            return o.list(dir, batch, cancelled, on_batch);
        }
        let batch = batch.max(1);
        let (share, rel) = split(dir)?;
        if share.is_none() {
            let mut all = self.shares(dir, cancelled)?;
            let n = all.len();
            while !all.is_empty() {
                let rest = all.split_off(batch.min(all.len()));
                on_batch(std::mem::replace(&mut all, rest));
            }
            return Ok(n);
        }
        let rel = rel.as_str();
        let (mut reader, _busy) = self.run_on(dir, true, cancelled, async |tree, conn| tree.open_directory_reader(conn.clone(), rel).await)?;
        let mut pending: Vec<Entry> = Vec::new();
        let mut sent = 0;
        loop {
            if cancelled() {
                return Err(FsError::Cancelled);
            }
            let part = conn::block_on(cancelled, async { Ok(reader.next_batch().await) })?.map_err(|e| map_err(&e))?;
            let Some(part) = part else { break };
            // (a name that cannot be one part of an address would name another place when joined to the folder's)
            for e in &part {
                match leaf_vfs::names::address_problem(&e.name) {
                    None => pending.push(entry_of(e)),
                    Some(_) if e.name == "." || e.name == ".." => {}
                    Some(why) => log::warn!("remote: a name in an SMB listing is left out: {why}"),
                }
            }
            while pending.len() >= batch {
                let rest = pending.split_off(batch);
                sent += pending.len();
                on_batch(std::mem::replace(&mut pending, rest));
            }
        }
        if !pending.is_empty() {
            sent += pending.len();
            on_batch(pending);
        }
        Ok(sent)
    }

    fn stat(&self, p: &VPath) -> Result<Meta, FsError> {
        if let Some(o) = self.route(p, &|| false)? {
            return o.stat(p);
        }
        let dir = Meta { kind: Kind::Dir, size: 0, modified_ms: 0, created_ms: 0, mode: None };
        let (share, rel) = split(p)?;
        match share {
            None => self.session(&target(p)?, None, &|| false).map(|_| dir).map_err(FsError::from),
            Some(share) if rel.is_empty() => self.ready(p, &share, &|| false).map(|_| dir),
            Some(_) => self.lstat(p, &|| false).map(|(m, _)| m),
        }
    }

    fn open_read(&self, p: &VPath, offset: u64) -> Result<Box<dyn Read + Send>, FsError> {
        if let Some(o) = self.route(p, &|| false)? {
            return o.open_read(p, offset);
        }
        let (share, rel) = split(p)?;
        if share.is_none() || rel.is_empty() {
            return Err(FsError::Denied);
        }
        let rel = rel.as_str();
        let (reader, busy) = self.run_on(p, true, &|| false, async |tree, conn| tree.open_file_reader(conn.clone(), rel).await)?;
        if reader.info().is_directory {
            return Err(words("This is a folder"));
        }
        Ok(Box::new(Reader { size: reader.size(), file: Some(Arc::new(reader)), next: offset, queue: VecDeque::new(), buf: Vec::new(), pos: 0, limit: self.cfg.op_timeout, _busy: busy }))
    }

    fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn WriteSink>, FsError> {
        if !is_item(p) {
            return Err(FsError::Denied);
        }
        if let Some(other) = self.route(p, &|| false)? {
            return other.open_write(p, o);
        }
        self.writer(p, o.mode)
    }

    fn mkdir(&self, p: &VPath) -> Result<(), FsError> {
        if !is_item(p) {
            return Err(FsError::Denied);
        }
        if let Some(o) = self.route(p, &|| false)? {
            return o.mkdir(p);
        }
        let (_, rel) = split(p)?;
        let rel = rel.as_str();
        self.run(p, false, &|| false, async |tree, conn| tree.create_directory(conn, rel).await)
    }

    fn rename(&self, from: &VPath, to: &VPath, replace: bool) -> Result<(), FsError> {
        if from.scheme() != to.scheme() || from.authority() != to.authority() {
            return Err(FsError::Unsupported);
        }
        if from == to {
            return Ok(());
        }
        // (a whole share, or from one share to another: the server cannot, the caller copies)
        let (a_share, a) = split(from)?;
        let (b_share, b) = split(to)?;
        if a_share.is_some() && a.is_empty() {
            return Err(FsError::Unsupported);
        }
        if !is_item(from) || !is_item(to) {
            return Err(FsError::Denied);
        }
        if a_share.map(|s| s.to_lowercase()) != b_share.map(|s| s.to_lowercase()) {
            return Err(FsError::Unsupported);
        }
        if to.starts_with(from) {
            return Err(words("a folder cannot be moved into itself"));
        }
        if let Some(o) = self.route(from, &|| false)? {
            return o.rename(from, to, replace);
        }
        // only a file replaces, and only a file is replaced
        let mut replace = replace && self.lstat(from, &|| false)?.0.kind != Kind::Dir;
        if replace {
            match self.existing(to)? {
                Some((m, _)) if m.kind == Kind::Dir => return Err(FsError::Exists),
                Some(_) => {}
                // (nothing to replace: a name that appears meanwhile is not overwritten)
                None => replace = false,
            }
        }
        let (a, b) = (a.as_str(), b.as_str());
        self.run(from, false, &|| false, async |tree, conn| tree.rename_with(conn, a, b, smb2::RenameOptions::new().replace_if_exists(replace)).await)
    }

    fn remove(&self, p: &VPath, recursive: bool) -> Result<(), FsError> {
        if !is_item(p) {
            return Err(FsError::Denied);
        }
        if let Some(o) = self.route(p, &|| false)? {
            return o.remove(p, recursive);
        }
        let (m, id) = self.lstat(p, &|| false)?;
        if m.kind != Kind::Dir || !recursive {
            return self.delete_one(p, m.kind);
        }
        // which folders are above this one, to know a link back to one of them
        let mut above = Vec::new();
        let mut up = p.parent();
        while let Some(d) = up.filter(|d| !d.is_root()) {
            let (_, rel) = split(&d)?;
            let rel = rel.as_str();
            let id = self.run(&d, true, &|| false, async |tree, conn| tree.stat_with_identity(conn, rel).await)?.1;
            above.extend(id.map(|id| (id, d.clone())));
            up = d.parent();
        }
        above.extend(id.map(|id| (id, p.clone())));
        self.remove_tree(p, &mut above, 0)
    }

    fn set_meta(&self, p: &VPath, m: &MetaChange) -> Result<(), FsError> {
        if !is_item(p) {
            return Err(FsError::Denied);
        }
        if let Some(o) = self.route(p, &|| false)? {
            return o.set_meta(p, m);
        }
        let Some(ms) = m.modified_ms else {
            return if m.mode.is_some() { Err(FsError::Unsupported) } else { Ok(()) };
        };
        let (_, rel) = split(p)?;
        let rel = rel.as_str();
        let time = smb2::pack::FileTime::from_system_time(UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64));
        self.run(p, false, &|| false, async |tree, conn| tree.set_times(conn, rel, smb2::FileTimes::new().set_modified(time)).await)
    }

    fn watch(&self, dir: &VPath, on: WatchCallback) -> Result<WatchGuard, FsError> {
        if let Some(o) = self.route(dir, &|| false)? {
            return o.watch(dir, on);
        }
        let (share, rel) = split(dir)?;
        if share.is_none() {
            return Err(FsError::Unsupported);
        }
        let rel = rel.as_str();
        let (mut watcher, busy) = self.run_on(dir, true, &|| false, async |tree, conn| tree.watch(conn, rel, false).await)?;
        let task = conn::rt().spawn(async move {
            let _busy = busy;
            loop {
                match watcher.next_events().await {
                    Ok(events) => on(WatchEvent { names: events.into_iter().map(|e| e.filename).collect(), rescan: false }),
                    Err(e) => {
                        on(WatchEvent { names: Vec::new(), rescan: true });
                        // (too many changes to name: keep watching)
                        if e.status() != Some(NtStatus::NOTIFY_ENUM_DIR) {
                            return;
                        }
                    }
                }
            }
        });
        Ok(Box::new(Watch(task.abort_handle())))
    }

    fn free_space(&self, p: &VPath) -> Result<Option<Space>, FsError> {
        if let Some(o) = self.route(p, &|| false)? {
            return o.free_space(p);
        }
        if split(p)?.0.is_none() {
            return Ok(None);
        }
        let i = self.run(p, true, &|| false, async |tree, conn| tree.fs_info(conn).await)?;
        Ok(Some(Space { free: i.free_bytes, total: Some(i.total_bytes) }))
    }
}

struct Watch(tokio::task::AbortHandle);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

type PendingRead = tokio::task::JoinHandle<Result<Vec<u8>, smb2::Error>>;

/// A file being read, with reads ahead of the caller.
struct Reader {
    file: Option<Arc<FileReader>>,
    /// The size when the file was opened: an answer shorter than it promises means the file changed, not its end.
    size: u64,
    next: u64,
    queue: VecDeque<(u64, PendingRead)>,
    buf: Vec<u8>,
    pos: usize,
    limit: Duration,
    _busy: Busy,
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.buf.len() {
            let Some(file) = &self.file else { return Ok(0) };
            while self.queue.len() < AHEAD && self.next < self.size {
                let (file, off) = (file.clone(), self.next);
                self.queue.push_back((off, conn::rt().spawn(async move { file.read_at(off, CHUNK as u64).await })));
                self.next += CHUNK as u64;
            }
            let Some((off, task)) = self.queue.pop_front() else { return Ok(0) };
            let limit = self.limit;
            let data = conn::rt()
                .block_on(async { tokio::time::timeout(limit, task).await })
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "the server did not answer in time"))?
                .map_err(std::io::Error::other)?
                .map_err(|e| io_of(map_err(&e)))?;
            if data.len() as u64 != (self.size - off).min(CHUNK as u64) {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the file changed on the server while it was read"));
            }
            self.buf = data;
            self.pos = 0;
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        for (_, t) in self.queue.drain(..) {
            t.abort();
        }
        // (the close is queued on the runtime)
        let _in_runtime = conn::rt().enter();
        self.file = None;
    }
}

fn io_of(e: FsError) -> std::io::Error {
    match e {
        FsError::NotFound => std::io::Error::from(std::io::ErrorKind::NotFound),
        FsError::Denied => std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        e => std::io::Error::other(e.to_string()),
    }
}

/// Where a written temporary file goes in `finish` (paths in the share).
struct Place {
    temp: String,
    target: String,
    replace: bool,
}

struct Writer {
    w: Option<FileWriter>,
    tree: Arc<Tree>,
    conn: Connection,
    buf: Vec<u8>,
    /// Bytes taken from the caller.
    accepted: u64,
    /// `None`: written in place.
    place: Option<Place>,
    done: bool,
    failed: bool,
    busy: Busy,
}

impl Writer {
    fn send(&mut self) -> Result<(), FsError> {
        if self.failed {
            return Err(words("the upload broke off"));
        }
        if self.buf.is_empty() {
            return Ok(());
        }
        let Some(w) = self.w.as_mut() else { return Err(words("the upload broke off")) };
        let r = conn::rt().block_on(w.write_chunk(&self.buf));
        self.busy.0.touch();
        match r {
            Ok(()) => {
                self.buf.clear();
                Ok(())
            }
            Err(e) => {
                self.failed = true;
                Err(map_err(&e))
            }
        }
    }
}

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.failed {
            return Err(std::io::Error::other("the upload broke off"));
        }
        self.buf.extend_from_slice(data);
        self.accepted += data.len() as u64;
        if self.buf.len() >= CHUNK {
            self.send().map_err(io_of)?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send().map_err(io_of)
    }
}

impl WriteSink for Writer {
    fn finish(mut self: Box<Self>) -> Result<(), FsError> {
        self.send()?;
        let w = self.w.take().ok_or_else(|| words("the upload broke off"))?;
        // every write answered, flushed and closed: only then is the file there
        let written = conn::rt().block_on(w.finish()).map_err(|e| map_err(&e))?;
        if written != self.accepted {
            return Err(words("The server did not keep every byte; the file is not complete"));
        }
        if let Some(p) = &self.place {
            let mut conn = self.conn.clone();
            let options = smb2::RenameOptions::new().replace_if_exists(p.replace);
            if let Err(e) = conn::rt().block_on(self.tree.rename_with(&mut conn, &p.temp, &p.target, options)) {
                return Err(map_err(&e));
            }
        }
        self.done = true;
        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // not finished: close the handle, then remove the temporary file (on a cut line it stays beside the real file,
        // which is as it was)
        let limit = Duration::from_secs(10);
        if let Some(w) = self.w.take() {
            let _ = conn::rt().block_on(async { tokio::time::timeout(limit, w.abort()).await });
        }
        if let Some(p) = self.place.take()
            && !self.conn.is_disconnected()
        {
            let mut conn = self.conn.clone();
            let _ = conn::rt().block_on(async { tokio::time::timeout(limit, self.tree.delete_file(&mut conn, &p.temp)).await });
        }
    }
}
