//! The running side of shares: the listener (only while a share exists), the connections, the friend's dialing with a growing
//! wait, the folder watches, and the syncs on the sharing PC.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rf_nearby::kit::{self, Identity};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{Notify, oneshot};

use crate::folder::{Folder, err_kind};
use crate::store::{INVITE_LIFE_MS, Invite, InviteRec, PeerRec, Role, ShareRec, Store, random_hex, sha256_hex};
use crate::transport::{Link, Quic, RecvHalf, SendHalf, Transport};
use crate::ext_msg;
use crate::wire::{self, HostState, Notice, Op, Open, OpenReply, PROTO, PairConfirm, Reply, Request};

/// How long a user has to confirm the code.
const PAIR_TIME: Duration = Duration::from_secs(180);
/// The first frame of a connection must come this soon.
const HELLO_TIME: Duration = Duration::from_secs(10);
/// The friend's dialing waits this long after a failure at first, doubling up to the second.
const BACKOFF_FIRST: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(300);
/// A sync also runs this often by itself (a change the watch missed).
const SAFETY_SYNC: Duration = Duration::from_secs(15 * 60);

type TrashFn = dyn Fn(&[PathBuf]) -> Result<(), String> + Send + Sync;
type BinFn = dyn Fn(&Path) -> bool + Send + Sync;

/// What the app gives the service once.
#[derive(Clone)]
pub struct Config {
    /// This PC's name as the friend sees it.
    pub name: String,
    /// Where the shares and the sync states are kept.
    pub state_dir: PathBuf,
    /// Nearby's state folder: the identity (made there when missing) and Nearby's paired devices.
    pub identity_dir: PathBuf,
    /// The UDP port to listen on (0: the system picks one, for tests).
    pub port: u16,
    /// Listen on 127.0.0.1 only (tests).
    pub local_only: bool,
    /// How long a folder must be quiet after a change before the sync (5 s).
    pub debounce: Duration,
    /// Moves local files to the Trash (never a permanent delete); and whether the Trash takes a file by a move. When it does not,
    /// the file goes to the share's own `.leaf-sync-trash`.
    pub trash_local: Arc<TrashFn>,
    pub bin_takes: Arc<BinFn>,
    /// The runtime to run on (the app passes the one its remote connections use); `None`: the service makes its own.
    pub runtime: Option<tokio::runtime::Handle>,
}

impl Config {
    pub fn new(name: &str, state_dir: PathBuf, identity_dir: PathBuf, port: u16) -> Config {
        Config {
            name: name.to_string(),
            state_dir,
            identity_dir,
            port,
            local_only: false,
            debounce: Duration::from_secs(5),
            trash_local: Arc::new(|_| Err("no Trash here".into())),
            bin_takes: Arc::new(|_| false),
            runtime: None,
        }
    }
}

/// Everything the service tells the app; called from the service's own threads.
pub trait ShareListener: Send + Sync {
    /// Something in [`ShareService::list`] changed (a state, a sync's end).
    fn changed(&self);
    /// The two PCs meet for the first time: show `code` and answer with [`ShareService::confirm_pairing`].
    fn pairing_code(&self, share: &str, peer: &str, code: &str);
    /// A join ended: in, or why not (leaf's words).
    fn joined(&self, share: &str, result: Result<(), String>);
    /// A share stopped by itself (a refusal of the sync, the friend left): for a notice.
    fn paused(&self, share: &str, name: &str, reason: &str);
    /// Files of share `name` were changed on both PCs; each line says where the older version went.
    fn kept_apart(&self, _share: &str, _name: &str, _files: &[String]) {}
    /// A message for the app's extensions from the friend with device id `friend_id`, already checked (allowed, small, not too often).
    fn ext_message(&self, _friend_id: &str, _friend_name: &str, _kind: u16, _payload: Vec<u8>) {}
    /// The link to a friend came up (`up`) or went down; `friend_id` is the friend's device id.
    fn friend_link(&self, _friend_id: &str, _friend_name: &str, _up: bool) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    InSync,
    /// Connected, and nothing has said yet that both folders are the same.
    Connected,
    /// The last sync did not get everything across.
    Failed,
    Syncing { files: u64 },
    /// On a joined share: the sharing PC is syncing, or has paused the share.
    PeerSyncing,
    PeerPaused,
    /// Not connected; the address being dialed, or where the friend was last seen (may be empty).
    Waiting { address: String },
    /// A shared folder nobody joined yet.
    NoFriend,
    Joining,
    Paused { reason: String },
}

#[derive(Debug, Clone)]
pub struct ShareInfo {
    pub id: String,
    pub name: String,
    pub folder: PathBuf,
    pub role: Role,
    pub peer_name: String,
    /// The friend's device id (the same for every folder shared with that friend).
    pub peer_id: String,
    /// The link to the friend is up now.
    pub connected: bool,
    /// The friend's leaf said it understands extension messages (known while the link is up).
    pub peer_ext: bool,
    pub address: String,
    pub friend_can_write: bool,
    /// On a joined share: the sharing PC keeps what is changed here while changes are not sent.
    pub keeps_own: bool,
    pub state: State,
    pub last_sync_ms: i64,
    pub last_result: String,
    /// What the last sync held back and waits to be confirmed ([`ShareService::allow_held`]).
    pub held: Option<leaf_sync::Held>,
    /// Files changed on both PCs and kept apart, not yet dismissed ([`ShareService::dismiss_kept`]).
    pub kept_apart: Vec<String>,
    /// Extension messages from this friend are passed on to the app.
    pub allow_ext: bool,
}

pub(crate) struct Session {
    pub(crate) link: Arc<dyn Link>,
    ctl: tokio::sync::Mutex<SendHalf>,
    /// The rate of extension messages in each direction on this link.
    ext_rx: Mutex<ext_msg::Limiter>,
    ext_tx: Mutex<ext_msg::Limiter>,
    /// The other leaf said in its hello that it understands extension messages.
    peer_ext: AtomicBool,
    /// The other leaf takes [`Notice::Status`].
    wants_status: bool,
}

impl Session {
    pub(crate) async fn tell(&self, state: HostState) {
        if self.wants_status {
            self.notice(&Notice::Status { state }).await;
        }
    }

    pub(crate) async fn tell_kept(&self, files: Vec<String>) {
        if self.wants_status {
            self.notice(&Notice::Kept { files }).await;
        }
    }

    async fn notice(&self, n: &Notice) {
        let mut s = self.ctl.lock().await;
        if let Err(e) = wire::write_frame(&mut *s, n).await {
            log::debug!("share: a notice did not go out: {e:#}");
        }
    }
}

/// The running bits of one share.
pub(crate) struct Live {
    pub(crate) wake: Arc<Notify>,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) syncing: Option<u64>,
    joining: bool,
    /// On a joined share: what the sharing PC last said over this link (an older leaf says nothing).
    peer: Option<HostState>,
    _watch: Option<leaf_sys::tree_watch::TreeWatch>,
}

pub(crate) struct Inner {
    pub(crate) cfg: Config,
    pub(crate) listener: Arc<dyn ShareListener>,
    me: Identity,
    pub(crate) store: Mutex<Store>,
    pub(crate) rt: tokio::runtime::Handle,
    transport: Mutex<Option<Arc<dyn Transport>>>,
    problem: Mutex<Option<String>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    pairings: Mutex<HashMap<String, oneshot::Sender<bool>>>,
    pub(crate) live: Mutex<HashMap<String, Live>>,
    /// The service was stopped (a retry of the listener ends).
    stopped: AtomicBool,
    /// A retry of the listener runs (the port was taken: by the service stopping before a restart, or another program).
    retrying: AtomicBool,
    /// "Allow extension messages", the global switch (off at start; the app sets it from its settings).
    allow_ext: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A folder as the system resolves it (the part that exists; the rest added as it is), lower-cased on Windows, whose names are
/// not case-sensitive: two spellings of one folder give the same key.
fn path_key(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = p;
    let found = loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            break Some(c);
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => break None,
        }
    };
    let mut k = match found {
        Some(c) => c,
        None => {
            rest.clear();
            p.to_path_buf()
        }
    };
    for r in rest.iter().rev() {
        k.push(r);
    }
    if cfg!(windows) { PathBuf::from(k.to_string_lossy().to_lowercase()) } else { k }
}

/// One folder lies in the other (or they are the same).
fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

pub struct ShareService {
    inner: Arc<Inner>,
    rt: Mutex<Option<tokio::runtime::Runtime>>,
}

impl ShareService {
    /// Reads the shares and starts what they need (the listener only when there is one).
    pub fn start(cfg: Config, listener: Arc<dyn ShareListener>) -> Result<Arc<ShareService>, String> {
        let me = Identity::load_or_create(&cfg.identity_dir).map_err(|e| format!("This PC's identity could not be made: {e:#}"))?;
        let own = match &cfg.runtime {
            Some(_) => None,
            None => Some(tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("leaf-share").enable_all().build().map_err(|e| e.to_string())?),
        };
        let handle = cfg.runtime.clone().or_else(|| own.as_ref().map(|r| r.handle().clone())).ok_or("no runtime")?;
        let store = Store::load(&cfg.state_dir);
        let ids: Vec<String> = store.shares.iter().map(|s| s.id.clone()).collect();
        let inner = Arc::new(Inner {
            cfg,
            listener,
            me,
            store: Mutex::new(store),
            rt: handle,
            transport: Mutex::new(None),
            problem: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            pairings: Mutex::new(HashMap::new()),
            live: Mutex::new(HashMap::new()),
            stopped: AtomicBool::new(false),
            retrying: AtomicBool::new(false),
            allow_ext: AtomicBool::new(false),
        });
        if !ids.is_empty() {
            let _ = inner.ensure_transport();
        }
        for id in ids {
            inner.activate(&id);
        }
        Ok(Arc::new(ShareService { inner, rt: Mutex::new(own) }))
    }

    /// This PC's device id.
    pub fn device_id(&self) -> String {
        self.inner.me.id.clone()
    }

    /// The port shares listen on now (0: not listening).
    pub fn port(&self) -> u16 {
        lock(&self.inner.transport).as_ref().map_or(0, |t| t.local_port())
    }

    /// Why the listener could not start (the port taken...).
    pub fn problem(&self) -> Option<String> {
        lock(&self.inner.problem).clone()
    }

    pub fn list(&self) -> Vec<ShareInfo> {
        let store = lock(&self.inner.store);
        store.shares.iter().map(|s| self.inner.info(s)).collect()
    }

    /// The local folders that are shared (for the badge).
    pub fn shared_folders(&self) -> Vec<PathBuf> {
        lock(&self.inner.store).shares.iter().map(|s| s.folder.clone()).collect()
    }

    /// Shares `folder` (or finds its share when it is shared already). Returns the share's id.
    pub fn create(&self, folder: &Path) -> Result<String, String> {
        let meta = std::fs::symlink_metadata(folder).map_err(|e| format!("The folder cannot be read ({e})"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("Only a folder can be shared (not a file or a link)".into());
        }
        let id = {
            let mut store = lock(&self.inner.store);
            let key = path_key(folder);
            if let Some(s) = store.shares.iter().find(|s| s.role == Role::Host && path_key(&s.folder) == key) {
                crate::folder::write_mark(folder, &s.id);
                return Ok(s.id.clone());
            }
            if let Some(s) = store.shares.iter().find(|s| overlap(&key, &path_key(&s.folder))) {
                return Err(format!("This folder is inside a shared folder, or holds one ({})", s.folder.display()));
            }
            let name = folder.file_name().map_or_else(|| folder.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
            let id = random_hex(8);
            store.shares.push(ShareRec {
                id: id.clone(),
                name,
                folder: folder.to_path_buf(),
                role: Role::Host,
                peer: None,
                friend_can_write: true,
                keeps_own: false,
                paused: None,
                held: None,
                allowed: None,
                last_sync_ms: 0,
                last_result: String::new(),
                last_failed: false,
                kept_apart: Vec::new(),
                relocated: false,
                exclude: Vec::new(),
                invites: Vec::new(),
                allow_ext: false,
            });
            store.save();
            id
        };
        crate::folder::write_mark(folder, &id);
        self.inner.ensure_transport()?;
        self.inner.activate(&id);
        self.inner.listener.changed();
        Ok(id)
    }

    /// A new invite for a share of this PC, with `address` as the friend reaches this PC (the port is added when missing).
    pub fn invite(&self, share: &str, address: &str) -> Result<String, String> {
        self.invite_until(share, address, crate::now_ms() + INVITE_LIFE_MS)
    }

    #[doc(hidden)]
    pub fn invite_until(&self, share: &str, address: &str, expires_ms: i64) -> Result<String, String> {
        let port = self.inner.ensure_transport()?.local_port();
        let address = address.trim();
        if address.is_empty() || address.contains(char::is_whitespace) {
            return Err("Type the address your friend reaches this PC at".into());
        }
        let has_port = address.rsplit_once(':').is_some_and(|(h, p)| !h.ends_with(':') && p.parse::<u16>().is_ok()) && !address.ends_with(']');
        let address = if has_port { address.to_string() } else { format!("{address}:{port}") };
        let secret = random_hex(16);
        let mut store = lock(&self.inner.store);
        let s = store.get_mut(share).ok_or("The shared folder is not there any more")?;
        if s.role != Role::Host {
            return Err("Only the PC that shared the folder can invite".into());
        }
        if let Some(p) = &s.peer {
            return Err(format!("This folder is shared with {} already", p.name));
        }
        let now = crate::now_ms();
        s.invites.retain(|i| !i.used && i.expires_ms > now);
        s.invites.push(InviteRec { secret_sha256: sha256_hex(&secret), expires_ms, used: false });
        let name = s.name.clone();
        store.save();
        Ok(Invite { device: self.inner.me.id.clone(), share: share.to_string(), secret, expires_ms, address, name }.to_text())
    }

    /// Joins a friend's shared folder into `folder` (made when missing). The end comes to [`ShareListener::joined`]. A folder with
    /// something in it is refused: the first sync would send it all to the other PC (see [`ShareService::join_existing`]).
    pub fn join(&self, invite: &str, folder: &Path) -> Result<String, String> {
        if has_content(folder) {
            return Err(format!("{} already has files in it; they would be sent to the other PC", folder.display()));
        }
        self.join_existing(invite, folder)
    }

    /// [`ShareService::join`] into a folder that may have files: only after the user chose that, knowing they are sent.
    pub fn join_existing(&self, invite: &str, folder: &Path) -> Result<String, String> {
        let inv = Invite::parse(invite)?;
        if inv.expires_ms <= crate::now_ms() {
            return Err("The invite ran out (an invite is good for 24 hours). Ask your friend for a new one".into());
        }
        if inv.device == self.inner.me.id {
            return Err("This invite is from this PC".into());
        }
        {
            let store = lock(&self.inner.store);
            if store.get(&inv.share).is_some() {
                return Err("This PC takes part in that shared folder already".into());
            }
            let key = path_key(folder);
            if let Some(s) = store.shares.iter().find(|s| overlap(&key, &path_key(&s.folder))) {
                return Err(format!("That place is inside a shared folder, or holds one ({})", s.folder.display()));
            }
        }
        std::fs::create_dir_all(folder).map_err(|e| format!("The folder could not be made ({e})"))?;
        let t = self.inner.ensure_transport()?;
        let share = inv.share.clone();
        lock(&self.inner.live).insert(share.clone(), Live { wake: Arc::new(Notify::new()), stop: Arc::new(AtomicBool::new(false)), syncing: None, joining: true, peer: None, _watch: None });
        self.inner.listener.changed();
        let inner = self.inner.clone();
        let folder = folder.to_path_buf();
        let id = share.clone();
        self.inner.rt.spawn(async move {
            let r = inner.join_inner(t, inv, folder).await;
            if r.is_err() {
                lock(&inner.live).remove(&share);
                inner.maybe_close_transport();
            }
            inner.listener.joined(&share, r);
            inner.listener.changed();
        });
        Ok(id)
    }

    /// This side's answer to the code shown for a share's first meeting.
    pub fn confirm_pairing(&self, share: &str, ok: bool) {
        if let Some(tx) = lock(&self.inner.pairings).remove(share) {
            let _ = tx.send(ok);
        }
    }

    pub fn set_paused(&self, share: &str, paused: bool) {
        {
            let mut store = lock(&self.inner.store);
            let Some(s) = store.get_mut(share) else { return };
            s.paused = paused.then(String::new);
            // (Pause and Resume never confirm anything: what was held back is looked at again)
            s.held = None;
            s.allowed = None;
            store.save();
        }
        if paused {
            if let Some(sess) = lock(&self.inner.sessions).remove(share) {
                sess.link.close();
            }
        } else {
            self.inner.wake(share);
        }
        self.inner.listener.changed();
    }

    /// The user looked at what a paused share held back ([`ShareInfo::held`]) and it is meant: the next sync may do that, once.
    pub fn allow_held(&self, share: &str) {
        {
            let mut store = lock(&self.inner.store);
            let Some(s) = store.get_mut(share) else { return };
            let Some(held) = s.held.take() else { return };
            s.allowed = Some(held);
            s.paused = None;
            store.save();
        }
        self.inner.wake(share);
        self.inner.listener.changed();
    }

    /// Points a share whose folder was moved or renamed at its new place. Only the folder that carries this share's mark is taken,
    /// and only when the old place no longer does: any other folder would be merged with the friend's without a word.
    pub fn relocate(&self, share: &str, folder: &Path) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(folder).map_err(|e| format!("The folder cannot be read ({e})"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("Only a folder can be shared (not a file or a link)".into());
        }
        if lock(&self.inner.live).get(share).is_some_and(|l| l.syncing.is_some()) {
            return Err("A sync is running; try again when it has ended".into());
        }
        {
            let mut store = lock(&self.inner.store);
            let old = store.get(share).ok_or("The shared folder is not there any more")?.folder.clone();
            let key = path_key(folder);
            if key == path_key(&old) {
                return Ok(());
            }
            if crate::folder::mark_of(folder).as_deref() != Some(share) {
                return Err("This is not that shared folder. Choose the folder itself where it was moved or renamed to (for another folder, leave and share or join again)".into());
            }
            if crate::folder::mark_of(&old).as_deref() == Some(share) {
                return Err(format!("The shared folder is still at {}", old.display()));
            }
            if let Some(s) = store.shares.iter().find(|s| s.id != share && overlap(&key, &path_key(&s.folder))) {
                return Err(format!("That place is inside a shared folder, or holds one ({})", s.folder.display()));
            }
            let Some(s) = store.get_mut(share) else { return Ok(()) };
            s.folder = folder.to_path_buf();
            s.relocated = true;
            s.held = None;
            s.allowed = None;
            // (a pause for the missing folder ends with it; the user's own pause stays)
            if s.role == Role::Host && s.paused.as_ref().is_some_and(|r| !r.is_empty()) {
                s.paused = None;
            }
            store.save();
        }
        // the watch and the connection were for the old place
        if let Some(l) = lock(&self.inner.live).remove(share) {
            l.stop.store(true, Ordering::Relaxed);
            l.wake.notify_one();
        }
        if let Some(sess) = lock(&self.inner.sessions).remove(share) {
            sess.link.close();
        }
        self.inner.ensure_transport()?;
        self.inner.activate(share);
        self.inner.listener.changed();
        Ok(())
    }

    /// The user has read which files were kept apart.
    pub fn dismiss_kept(&self, share: &str) {
        {
            let mut store = lock(&self.inner.store);
            let Some(s) = store.get_mut(share) else { return };
            s.kept_apart.clear();
            store.save();
        }
        self.inner.listener.changed();
    }

    /// Where the other PC is reached (`host:port`).
    pub fn set_address(&self, share: &str, address: &str) {
        {
            let mut store = lock(&self.inner.store);
            let Some(s) = store.get_mut(share) else { return };
            if let Some(p) = s.peer.as_mut() {
                p.address = address.trim().to_string();
            }
            store.save();
        }
        self.inner.wake(share);
        self.inner.listener.changed();
    }

    /// On a share of this PC: whether the friend's changes come back.
    pub fn set_friend_can_write(&self, share: &str, can: bool) {
        {
            let mut store = lock(&self.inner.store);
            let Some(s) = store.get_mut(share) else { return };
            if s.role != Role::Host || s.friend_can_write == can {
                return;
            }
            s.friend_can_write = can;
            store.save();
        }
        if let Some(sess) = self.inner.session(share) {
            self.inner.rt.spawn(async move { sess.notice(&Notice::CanWrite { can_write: can }).await });
        }
        self.inner.wake(share);
        self.inner.listener.changed();
    }

    /// The global switch for extension messages from every friend (off at start).
    pub fn set_allow_ext_global(&self, on: bool) {
        self.inner.allow_ext.store(on, Ordering::Relaxed);
    }

    /// The switch for one friend (the share's other PC): whether its extension messages are passed on. Off by default.
    pub fn set_allow_ext(&self, share: &str, on: bool) {
        {
            let mut store = lock(&self.inner.store);
            let Some(s) = store.get_mut(share) else { return };
            if s.allow_ext == on {
                return;
            }
            s.allow_ext = on;
            store.save();
        }
        self.inner.listener.changed();
    }

    /// Sends one message to the friend of `share` over the existing link (see [`crate::ext_msg`] for the limits). Fails when the
    /// friend is not connected, the payload is too long or messages are sent too often; nothing is queued.
    pub fn send_ext(&self, share: &str, kind: u16, payload: &[u8]) -> Result<(), String> {
        let notice = ext_msg::encode(kind, payload)?;
        let sess = self.inner.session(share).ok_or("The friend is not connected")?;
        if !lock(&sess.ext_tx).allow(std::time::Instant::now()) {
            return Err("Messages are sent too often".into());
        }
        self.inner.rt.spawn(async move { sess.notice(&notice).await });
        Ok(())
    }

    /// A sync soon (after the quiet time).
    pub fn sync_now(&self, share: &str) {
        self.inner.wake(share);
    }

    /// Stops sharing: the files stay, the other PC is told, this PC forgets the share.
    pub fn leave(&self, share: &str) {
        let rec = {
            let mut store = lock(&self.inner.store);
            let rec = store.get(share).cloned();
            store.shares.retain(|s| s.id != share);
            store.save();
            rec
        };
        if let Some(l) = lock(&self.inner.live).remove(share) {
            l.stop.store(true, Ordering::Relaxed);
            l.wake.notify_waiters();
            l.wake.notify_one();
        }
        let telling = lock(&self.inner.sessions).remove(share);
        if let Some(sess) = telling.clone() {
            let inner = self.inner.clone();
            self.inner.rt.spawn(async move {
                sess.notice(&Notice::Left).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                sess.link.close();
                // (only now: closing the transport ends the link, and the other PC would never hear of the leaving)
                inner.maybe_close_transport();
            });
        }
        if let Some(rec) = &rec
            && crate::folder::mark_of(&rec.folder).as_deref() == Some(share)
        {
            let _ = std::fs::remove_file(rec.folder.join(crate::folder::MARK));
        }
        if rec.is_some() {
            let _ = std::fs::remove_file(self.inner.cfg.state_dir.join("state").join(format!("{share}.state")));
        }
        if telling.is_none() {
            self.inner.maybe_close_transport();
        }
        self.inner.listener.changed();
    }

    /// Stops everything (the shares stay saved).
    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::Relaxed);
        for (_, l) in lock(&self.inner.live).drain() {
            l.stop.store(true, Ordering::Relaxed);
            l.wake.notify_one();
        }
        for (_, s) in lock(&self.inner.sessions).drain() {
            s.link.close();
        }
        if let Some(t) = lock(&self.inner.transport).take() {
            t.close();
        }
        if let Some(rt) = lock(&self.rt).take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

/// Whether `folder` is there and holds something (or cannot be looked into, so nobody knows that it does not).
pub fn has_content(folder: &Path) -> bool {
    match std::fs::read_dir(folder) {
        // (a mark left behind alone is an empty folder)
        Ok(mut entries) => entries.any(|e| e.map_or(true, |e| e.file_name() != crate::folder::MARK)),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// `parent/name`, or the first of `name (2)`, `name (3)`... that is not there or is an empty folder.
pub fn free_folder(parent: &Path, name: &str) -> PathBuf {
    let mut p = parent.join(name);
    for n in 2..1000 {
        if !has_content(&p) {
            break;
        }
        p = parent.join(format!("{name} ({n})"));
    }
    p
}

impl Drop for ShareService {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Inner {
    fn info(&self, s: &ShareRec) -> ShareInfo {
        let live = lock(&self.live);
        let l = live.get(&s.id);
        let connected = self.session(&s.id).is_some();
        let address = s.peer.as_ref().map(|p| p.address.clone()).unwrap_or_default();
        let state = if let Some(r) = &s.paused {
            State::Paused { reason: r.clone() }
        } else if let Some(n) = l.and_then(|l| l.syncing) {
            State::Syncing { files: n }
        } else if l.is_some_and(|l| l.joining) {
            State::Joining
        } else if s.peer.is_none() {
            State::NoFriend
        } else if !connected {
            State::Waiting { address: address.clone() }
        } else if s.role == Role::Guest {
            match l.and_then(|l| l.peer) {
                Some(HostState::Syncing) => State::PeerSyncing,
                Some(HostState::Synced) => State::InSync,
                Some(HostState::Failed) => State::Failed,
                Some(HostState::Paused) => State::PeerPaused,
                None => State::Connected,
            }
        } else if s.last_failed {
            State::Failed
        } else if s.last_sync_ms > 0 {
            State::InSync
        } else {
            State::Connected
        };
        ShareInfo {
            id: s.id.clone(),
            name: s.name.clone(),
            folder: s.folder.clone(),
            role: s.role,
            peer_name: s.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
            peer_id: s.peer.as_ref().map(|p| p.id.clone()).unwrap_or_default(),
            connected,
            peer_ext: connected && self.session(&s.id).is_some_and(|x| x.peer_ext.load(Ordering::Relaxed)),
            address,
            friend_can_write: s.friend_can_write,
            keeps_own: s.keeps_own,
            state,
            last_sync_ms: s.last_sync_ms,
            last_result: s.last_result.clone(),
            held: s.held.clone(),
            kept_apart: s.kept_apart.clone(),
            allow_ext: s.allow_ext,
        }
    }

    /// On a joined share: the sharing PC said how its sync stands.
    fn host_says(&self, share: &str, state: HostState) {
        if let Some(l) = lock(&self.live).get_mut(share) {
            l.peer = Some(state);
        }
        if matches!(state, HostState::Synced | HostState::Failed) {
            let mut store = lock(&self.store);
            if let Some(s) = store.get_mut(share) {
                s.last_failed = state == HostState::Failed;
                if state == HostState::Synced {
                    s.last_sync_ms = crate::now_ms();
                    s.last_result = String::new();
                }
                store.save();
            }
        }
        self.listener.changed();
    }

    /// Notes files changed on both sides for the row and the notice (the newest few).
    pub(crate) fn kept_apart(&self, share: &str, files: &[String]) {
        const SHOWN: usize = 10;
        let name = {
            let mut store = lock(&self.store);
            let Some(s) = store.get_mut(share) else { return };
            s.kept_apart.extend(files.iter().take(SHOWN).cloned());
            let extra = s.kept_apart.len().saturating_sub(SHOWN);
            s.kept_apart.drain(..extra);
            let name = s.name.clone();
            store.save();
            name
        };
        self.listener.kept_apart(share, &name, files);
        self.listener.changed();
    }

    /// An extension message arrived on `share`'s link: passed on only when both switches allow it, it is small and not too frequent.
    fn ext_in(&self, share: &str, sess: &Session, kind: u16, hex: &str) {
        let (friend, friend_id) = {
            let store = lock(&self.store);
            match store.get(share) {
                Some(s) if s.allow_ext => s.peer.as_ref().map(|p| (p.name.clone(), p.id.clone())).unwrap_or_default(),
                _ => return,
            }
        };
        if !self.allow_ext.load(Ordering::Relaxed) || !lock(&sess.ext_rx).allow(std::time::Instant::now()) {
            return;
        }
        if let Some(payload) = ext_msg::decode(hex) {
            self.listener.ext_message(&friend_id, &friend, kind, payload);
        }
    }

    pub(crate) fn session(&self, share: &str) -> Option<Arc<Session>> {
        lock(&self.sessions).get(share).filter(|s| !s.link.is_closed()).cloned()
    }

    fn wake(&self, share: &str) {
        if let Some(l) = lock(&self.live).get(share) {
            l.wake.notify_one();
        }
    }

    pub(crate) fn pause(&self, share: &str, reason: &str) {
        let name = {
            let mut store = lock(&self.store);
            let Some(s) = store.get_mut(share) else { return };
            s.paused = Some(reason.to_string());
            s.last_result = reason.to_string();
            let name = s.name.clone();
            store.save();
            name
        };
        self.listener.paused(share, &name, reason);
        self.listener.changed();
    }

    /// The friend left this PC's share: they are forgotten, so that they do not come back by themselves and another can be
    /// invited.
    fn friend_left(&self, share: &str, fingerprint: &str) {
        let who = {
            let mut store = lock(&self.store);
            let Some(s) = store.get_mut(share) else { return };
            // (someone else's by now: nothing of theirs is touched)
            if s.peer.as_ref().is_none_or(|p| p.fingerprint != fingerprint) {
                return;
            }
            let who = s.peer.take().map(|p| p.name).unwrap_or_default();
            s.invites.clear();
            s.held = None;
            s.allowed = None;
            who
        };
        self.pause(share, &format!("{who} left this shared folder; the files here stay"));
    }

    /// [`Inner::pause`] for something the user can confirm.
    pub(crate) fn hold(&self, share: &str, reason: &str, held: leaf_sync::Held) {
        if let Some(s) = lock(&self.store).get_mut(share) {
            s.held = Some(held);
        }
        self.pause(share, reason);
    }

    fn ensure_transport(self: &Arc<Self>) -> Result<Arc<dyn Transport>, String> {
        let mut t = lock(&self.transport);
        if let Some(t) = t.as_ref() {
            return Ok(t.clone());
        }
        let bound = {
            let _g = self.rt.enter();
            Quic::bind(&self.me, self.cfg.port, self.cfg.local_only)
        };
        match bound {
            Ok(q) => {
                let q: Arc<dyn Transport> = Arc::new(q);
                *t = Some(q.clone());
                *lock(&self.problem) = None;
                let inner = self.clone();
                let acc = q.clone();
                self.rt.spawn(async move {
                    while let Some(link) = acc.accept().await {
                        match link {
                            Ok(link) => {
                                let inner = inner.clone();
                                tokio::spawn(async move { inner.incoming(link).await });
                            }
                            Err(e) => log::debug!("share: an incoming connection failed: {e:#}"),
                        }
                    }
                });
                log::info!("share: listening on port {}", q.local_port());
                Ok(q)
            }
            Err(e) => {
                let msg = format!("Shared folders cannot listen on port {} ({e:#}). Pick another port in Settings", self.cfg.port);
                *lock(&self.problem) = Some(msg.clone());
                drop(t);
                self.retry_listening();
                Err(msg)
            }
        }
    }

    /// Tries the port again now and then while shares need it (after a restart for a new port or device name, the old service may
    /// hold it for a moment; another program may let it go).
    fn retry_listening(self: &Arc<Self>) {
        if self.retrying.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.clone();
        self.rt.spawn(async move {
            let mut wait = BACKOFF_FIRST;
            loop {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(30));
                let needed = !lock(&inner.store).shares.is_empty() || !lock(&inner.live).is_empty();
                if inner.stopped.load(Ordering::Relaxed) || !needed || lock(&inner.transport).is_some() {
                    break;
                }
                if inner.ensure_transport().is_ok() {
                    for l in lock(&inner.live).values() {
                        l.wake.notify_one();
                    }
                    inner.listener.changed();
                    break;
                }
            }
            inner.retrying.store(false, Ordering::SeqCst);
        });
    }

    /// Stops listening once no share and no join is left.
    fn maybe_close_transport(&self) {
        if !lock(&self.store).shares.is_empty() || !lock(&self.live).is_empty() {
            return;
        }
        if let Some(t) = lock(&self.transport).take() {
            log::info!("share: no shared folder left; not listening any more");
            t.close();
        }
    }

    /// Starts what a share needs: its folder watch, and its sync loop (the sharing PC) or its dialing (the friend's).
    fn activate(self: &Arc<Self>, id: &str) {
        let Some(rec) = lock(&self.store).get(id).cloned() else { return };
        crate::folder::mark_if_unmarked(&rec.folder, id);
        let wake = Arc::new(Notify::new());
        let stop = Arc::new(AtomicBool::new(false));
        lock(&self.live).insert(id.to_string(), Live { wake: wake.clone(), stop: stop.clone(), syncing: None, joining: false, peer: None, _watch: None });
        self.watch(id, rec.folder.clone(), wake.clone(), stop.clone());
        let inner = self.clone();
        let id = id.to_string();
        match rec.role {
            Role::Host => {
                self.rt.spawn(async move { inner.host_loop(id, wake, stop).await });
            }
            Role::Guest => {
                let (inner2, id2, stop2) = (inner.clone(), id.clone(), stop.clone());
                let dial_wake = Arc::new(Notify::new());
                let dw = dial_wake.clone();
                self.rt.spawn(async move { inner2.dial_loop(id2, dw, stop2).await });
                self.rt.spawn(async move { inner.guest_notify_loop(id, wake, dial_wake, stop).await });
            }
        }
    }

    /// Sets up the folder watch on a thread of its own: Linux takes one watch per subfolder, too long for the caller (the UI
    /// thread, when a folder is shared).
    fn watch(self: &Arc<Self>, id: &str, folder: PathBuf, wake: Arc<Notify>, stop: Arc<AtomicBool>) {
        let (inner, id) = (self.clone(), id.to_string());
        let run = move || {
            let w = wake.clone();
            let watch = match leaf_sys::tree_watch::watch_tree(&folder, Duration::from_millis(500), move |_| w.notify_one()) {
                Ok(w) => w,
                Err(e) => {
                    log::warn!("share: {} cannot be watched ({e:#}); it syncs on connect and every 15 minutes", folder.display());
                    return;
                }
            };
            // (left, stopped or pointed elsewhere meanwhile: the watch is for nobody)
            if let Some(l) = lock(&inner.live).get_mut(&id).filter(|l| Arc::ptr_eq(&l.stop, &stop)) {
                l._watch = Some(watch);
                // what changed while the watch was being set up
                wake.notify_one();
            }
        };
        if let Err(e) = std::thread::Builder::new().name("leaf-share-watch".into()).spawn(run) {
            log::warn!("share: no thread for a folder watch: {e}");
        }
    }

    /// Waits for a wake and then for `debounce` of quiet (every further wake starts the quiet again); false when stopped.
    async fn quiet(&self, wake: &Notify, stop: &AtomicBool, first: Duration) -> bool {
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(first) => {}
        }
        loop {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            tokio::select! {
                _ = wake.notified() => continue,
                _ = tokio::time::sleep(self.cfg.debounce) => return !stop.load(Ordering::Relaxed),
            }
        }
    }

    /// The sharing PC: a sync after every quiet change (and on connect, and every 15 minutes).
    async fn host_loop(self: Arc<Self>, id: String, wake: Arc<Notify>, stop: Arc<AtomicBool>) {
        loop {
            if !self.quiet(&wake, &stop, SAFETY_SYNC).await {
                return;
            }
            let paused = lock(&self.store).get(&id).is_none_or(|s| s.paused.is_some());
            let Some(sess) = (!paused).then(|| self.session(&id)).flatten() else { continue };
            let (inner, share) = (self.clone(), id.clone());
            let (tx, rx) = oneshot::channel();
            // (the sync blocks: its own thread, which waits on the runtime for the friend's answers)
            std::thread::Builder::new()
                .name("leaf-share-sync".into())
                .spawn(move || {
                    crate::sync::sync_share(&inner, &share, sess.link.clone());
                    let _ = tx.send(());
                })
                .ok();
            let _ = rx.await;
        }
    }

    /// The friend's PC: tells the sharing PC about quiet changes here.
    async fn guest_notify_loop(self: Arc<Self>, id: String, wake: Arc<Notify>, dial_wake: Arc<Notify>, stop: Arc<AtomicBool>) {
        loop {
            if !self.quiet(&wake, &stop, SAFETY_SYNC).await {
                // (the dialing sees the stop)
                dial_wake.notify_one();
                return;
            }
            // (a resume, a new address: dial now)
            dial_wake.notify_one();
            // something changed here: "in sync" is not known until the sharing PC says so again
            let was_synced = lock(&self.live).get_mut(&id).is_some_and(|l| l.peer == Some(HostState::Synced) && l.peer.take().is_some());
            if was_synced {
                self.listener.changed();
            }
            if let Some(sess) = self.session(&id) {
                sess.notice(&Notice::Changed).await;
            }
        }
    }

    /// The friend's PC: keeps a connection to the sharing PC, dialing again with a growing wait.
    async fn dial_loop(self: Arc<Self>, id: String, wake: Arc<Notify>, stop: Arc<AtomicBool>) {
        let mut backoff = BACKOFF_FIRST;
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if let Some(sess) = self.session(&id) {
                tokio::select! {
                    _ = sess.link.closed() => {}
                    _ = wake.notified() => continue,
                }
                self.drop_session(&id, &sess);
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            let Some(rec) = lock(&self.store).get(&id).cloned() else { return };
            if rec.paused.is_some() {
                wake.notified().await;
                continue;
            }
            let Some(t) = lock(&self.transport).clone() else {
                tokio::time::sleep(backoff).await;
                continue;
            };
            match self.resume(t, &rec).await {
                Ok(()) => backoff = BACKOFF_FIRST,
                Err(e) => {
                    log::info!("share: {} is not reachable at {}: {e:#}", rec.name, rec.peer.as_ref().map_or("", |p| p.address.as_str()));
                    self.listener.changed();
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        _ = wake.notified() => {}
                    }
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }
    }

    fn drop_session(&self, id: &str, sess: &Arc<Session>) {
        let mut s = lock(&self.sessions);
        if s.get(id).is_some_and(|x| Arc::ptr_eq(x, sess)) {
            s.remove(id);
        }
        drop(s);
        self.link_event(id, false);
        self.listener.changed();
    }

    /// Tells the listener a friend's link went up or down.
    fn link_event(&self, share: &str, up: bool) {
        let peer = lock(&self.store).get(share).and_then(|s| s.peer.clone());
        if let Some(p) = peer {
            self.listener.friend_link(&p.id, &p.name, up);
        }
    }

    fn put_session(&self, id: &str, sess: Arc<Session>) {
        if let Some(old) = lock(&self.sessions).insert(id.to_string(), sess) {
            old.link.close();
        }
        if let Some(l) = lock(&self.live).get_mut(id) {
            l.peer = None;
        }
        self.link_event(id, true);
        self.listener.changed();
    }

    /// The friend's PC: one connection to the sharing PC, for a share it is in.
    async fn resume(self: &Arc<Self>, t: Arc<dyn Transport>, rec: &ShareRec) -> anyhow::Result<()> {
        let peer = rec.peer.clone().ok_or_else(|| anyhow::anyhow!("no peer"))?;
        let link = t.connect(&peer.address).await?;
        if link.peer_fingerprint() != peer.fingerprint {
            link.close();
            anyhow::bail!("another device answered at {}", peer.address);
        }
        let (mut s, mut r) = link.open().await?;
        wire::write_frame(&mut s, &Open::Resume { proto: PROTO, share: rec.id.clone(), name: self.cfg.name.clone(), ext: true, status: true, moved: rec.relocated }).await?;
        let reply: OpenReply = match tokio::time::timeout(HELLO_TIME, wire::read_frame(&mut r)).await {
            Ok(Ok(r)) => r,
            _ => {
                link.close();
                anyhow::bail!("the other PC did not take the connection (it may have paused or stopped sharing the folder)");
            }
        };
        let OpenReply::Welcome { name, can_write, ext: host_ext, keeps_own, takes_moved, .. } = reply else {
            link.close();
            anyhow::bail!("an unexpected answer");
        };
        // an older leaf there would read what is not at the new place as removed here: nothing is served to it
        if rec.relocated && !takes_moved {
            link.close();
            self.pause(&rec.id, "This folder was moved: the other PC needs a newer leaf before it can sync from the new place");
            return Ok(());
        }
        {
            let mut store = lock(&self.store);
            // (the folder was pointed elsewhere while this connected: that one dials for itself)
            if store.get(&rec.id).is_none_or(|s| s.folder != rec.folder) {
                drop(store);
                link.close();
                anyhow::bail!("the shared folder changed while connecting");
            }
            if let Some(s) = store.get_mut(&rec.id) {
                s.relocated = false;
                s.friend_can_write = can_write;
                s.keeps_own = keeps_own;
                if let Some(p) = s.peer.as_mut() {
                    p.name = name;
                }
                store.save();
            }
        }
        self.start_guest_session(&rec.id, rec.folder.clone(), link, s, r, host_ext);
        Ok(())
    }

    /// The friend's side of a connection: answers the sharing PC's file requests and hears its notices.
    fn start_guest_session(self: &Arc<Self>, id: &str, folder: PathBuf, link: Arc<dyn Link>, ctl: SendHalf, mut ctl_recv: RecvHalf, peer_ext: bool) {
        let sess = Arc::new(Session { link: link.clone(), ctl: tokio::sync::Mutex::new(ctl), ext_rx: Mutex::default(), ext_tx: Mutex::default(), peer_ext: AtomicBool::new(peer_ext), wants_status: false });
        self.put_session(id, sess.clone());
        let (inner, share) = (self.clone(), id.to_string());
        self.rt.spawn(async move {
            while let Ok(n) = wire::read_notice(&mut ctl_recv, ext_msg::MAX_NOTICE_FRAME).await {
                match n {
                    Notice::Left => {
                        let who = lock(&inner.store).get(&share).and_then(|s| s.peer.as_ref().map(|p| p.name.clone())).unwrap_or_default();
                        inner.pause(&share, &format!("{who} stopped sharing this folder; the files here stay"));
                        sess.link.close();
                        break;
                    }
                    Notice::CanWrite { can_write } => {
                        let mut store = lock(&inner.store);
                        if let Some(s) = store.get_mut(&share) {
                            s.friend_can_write = can_write;
                            store.save();
                        }
                        drop(store);
                        inner.listener.changed();
                    }
                    Notice::Changed | Notice::Unknown => {}
                    Notice::Status { state } => inner.host_says(&share, state),
                    Notice::Kept { files } => inner.kept_apart(&share, &files),
                    Notice::Ext { kind, hex } => inner.ext_in(&share, &sess, kind, &hex),
                }
            }
        });
        let share = id.to_string();
        self.rt.spawn(async move {
            let id = share.clone();
            let marked = move || {
                crate::folder::mark_if_unmarked(&folder, &id);
                Folder::new(&folder)
            };
            let folder = match tokio::task::spawn_blocking(marked).await {
                Ok(Ok(f)) => Some(Arc::new(f)),
                Ok(Err(e)) => {
                    log::warn!("share: the shared folder cannot be used: {e}");
                    None
                }
                Err(_) => None,
            };
            while let Ok((s, r)) = link.accept().await {
                let (folder, share) = (folder.clone(), share.clone());
                tokio::spawn(async move {
                    if let Err(e) = serve(folder, &share, s, r).await {
                        log::debug!("share: a request ended: {e:#}");
                    }
                });
            }
        });
    }

    /// The friend's PC: the first connection, with the invite.
    async fn join_inner(self: &Arc<Self>, t: Arc<dyn Transport>, inv: Invite, folder: PathBuf) -> Result<(), String> {
        let link = t.connect(&inv.address).await.map_err(|e| format!("The other PC could not be reached at {} ({e:#})", inv.address))?;
        let fp = link.peer_fingerprint();
        if kit::id_of(&fp) != inv.device {
            link.close();
            return Err(format!("Another device answered at {}; the invite is for a different PC", inv.address));
        }
        let refused = || "The other PC did not take the invite: it may have run out or been used already. Ask your friend for a new one".to_string();
        let broken = |e: anyhow::Error| format!("The connection broke off ({e:#})");
        let (mut s, mut r) = link.open().await.map_err(broken)?;
        wire::write_frame(&mut s, &Open::Join { proto: PROTO, share: inv.share.clone(), secret: inv.secret.clone(), name: self.cfg.name.clone(), ext: true, status: true }).await.map_err(broken)?;
        let mut reply: OpenReply = match tokio::time::timeout(HELLO_TIME, wire::read_frame(&mut r)).await {
            Ok(Ok(x)) => x,
            _ => {
                link.close();
                return Err(refused());
            }
        };
        if reply == OpenReply::Pair {
            if !self.pair(&inv.share, "the other PC", &link, &mut s, &mut r).await {
                link.close();
                return Err("The code was not confirmed on both PCs; nothing was shared".into());
            }
            reply = match tokio::time::timeout(HELLO_TIME, wire::read_frame(&mut r)).await {
                Ok(Ok(x)) => x,
                _ => {
                    link.close();
                    return Err(refused());
                }
            };
        }
        let OpenReply::Welcome { name, folder: shared_name, can_write, ext: host_ext, keeps_own, .. } = reply else {
            link.close();
            return Err(refused());
        };
        {
            let mut store = lock(&self.store);
            store.shares.push(ShareRec {
                id: inv.share.clone(),
                name: shared_name,
                folder: folder.clone(),
                role: Role::Guest,
                peer: Some(PeerRec { id: inv.device.clone(), fingerprint: fp, name, address: inv.address.clone() }),
                friend_can_write: can_write,
                keeps_own,
                paused: None,
                held: None,
                allowed: None,
                last_sync_ms: 0,
                last_result: String::new(),
                last_failed: false,
                kept_apart: Vec::new(),
                relocated: false,
                exclude: Vec::new(),
                invites: Vec::new(),
                allow_ext: false,
            });
            store.save();
        }
        crate::folder::write_mark(&folder, &inv.share);
        lock(&self.live).remove(&inv.share);
        self.activate(&inv.share);
        self.start_guest_session(&inv.share, folder, link, s, r, host_ext);
        Ok(())
    }

    /// Both sides of a first meeting: show the code, wait for this side's user, tell the other side, hear its answer.
    async fn pair(&self, share: &str, peer: &str, link: &Arc<dyn Link>, s: &mut SendHalf, r: &mut RecvHalf) -> bool {
        let Some(code) = link.pairing_code() else { return false };
        let (tx, rx) = oneshot::channel();
        lock(&self.pairings).insert(share.to_string(), tx);
        self.listener.pairing_code(share, peer, &code);
        let mine = tokio::time::timeout(PAIR_TIME, rx).await.ok().and_then(|r| r.ok()).unwrap_or(false);
        lock(&self.pairings).remove(share);
        if wire::write_frame(s, &PairConfirm { ok: mine }).await.is_err() {
            return false;
        }
        let theirs: Option<PairConfirm> = tokio::time::timeout(PAIR_TIME, wire::read_frame(r)).await.ok().and_then(|r| r.ok());
        mine && theirs.is_some_and(|t| t.ok)
    }

    /// An incoming connection: only a device stored for a share, or one with a good invite, gets any answer.
    async fn incoming(self: Arc<Self>, link: Arc<dyn Link>) {
        let fp = link.peer_fingerprint();
        let now = crate::now_ms();
        let (known, invites) = {
            let s = lock(&self.store);
            (s.knows(&fp), s.open_invites(now))
        };
        if fp.is_empty() || (!known && !invites) {
            link.close();
            return;
        }
        let first = async {
            let (s, mut r) = link.accept().await?;
            let open: Open = wire::read_frame(&mut r).await?;
            anyhow::Ok((s, r, open))
        };
        let Ok(Ok((mut s, mut r, open))) = tokio::time::timeout(HELLO_TIME, first).await else {
            link.close();
            return;
        };
        match open {
            Open::Resume { proto, share, name, ext: guest_ext, status, moved } if proto == PROTO => {
                let ok = {
                    let mut store = lock(&self.store);
                    match store.get_mut(&share) {
                        Some(rec) if rec.role == Role::Host && rec.paused.is_none() && rec.peer.as_ref().is_some_and(|p| p.fingerprint == fp) => {
                            if let Some(p) = rec.peer.as_mut() {
                                p.address = link.remote_address();
                                p.name = name;
                            }
                            rec.relocated |= moved;
                            let w = OpenReply::Welcome { name: self.cfg.name.clone(), folder: rec.name.clone(), can_write: rec.friend_can_write, ext: true, keeps_own: true, takes_moved: true };
                            store.save();
                            Some(w)
                        }
                        _ => None,
                    }
                };
                let Some(welcome) = ok else {
                    log::info!("share: a connection for a share it is not stored for was dropped");
                    link.close();
                    return;
                };
                if wire::write_frame(&mut s, &welcome).await.is_err() {
                    link.close();
                    return;
                }
                self.start_host_session(&share, link, s, r, guest_ext, status);
            }
            Open::Join { proto, share, secret, name, ext: guest_ext, status } if proto == PROTO => {
                let good = {
                    let mut store = lock(&self.store);
                    let hash = sha256_hex(&secret);
                    let rec = store.get_mut(&share).filter(|r| r.role == Role::Host && r.peer.is_none());
                    match rec.and_then(|r| r.invites.iter_mut().find(|i| i.secret_sha256 == hash)) {
                        Some(i) if !i.used && i.expires_ms > now => {
                            // single use: taken now, whatever comes of it
                            i.used = true;
                            store.save();
                            true
                        }
                        _ => false,
                    }
                };
                if !good {
                    log::info!("share: an invite that ran out, was used or is unknown was refused");
                    link.close();
                    return;
                }
                let paired = kit::is_paired(&self.cfg.identity_dir, &fp) || lock(&self.store).knows(&fp);
                if !paired {
                    if wire::write_frame(&mut s, &OpenReply::Pair).await.is_err() || !self.pair(&share, &name, &link, &mut s, &mut r).await {
                        link.close();
                        self.listener.changed();
                        return;
                    }
                }
                let welcome = {
                    let mut store = lock(&self.store);
                    // (another invite of the same share may have been taken during the pairing: the first one in keeps it)
                    let Some(rec) = store.get_mut(&share).filter(|r| r.peer.is_none()) else {
                        log::info!("share: a second friend for a share that has one was refused");
                        link.close();
                        return;
                    };
                    rec.peer = Some(PeerRec { id: kit::id_of(&fp), fingerprint: fp.clone(), name, address: link.remote_address() });
                    // a new friend starts from nothing: what an earlier one's folder held says nothing about this one's, and
                    // nothing may be removed on its account. The pause for "left" ends; the user's own pause stays.
                    rec.paused = rec.paused.take().filter(String::is_empty);
                    rec.held = None;
                    rec.allowed = None;
                    rec.last_sync_ms = 0;
                    rec.last_result = String::new();
                    rec.last_failed = false;
                    rec.relocated = false;
                    leaf_sync::forget_state(&self.cfg.state_dir.join("state"), &share);
                    let w = OpenReply::Welcome { name: self.cfg.name.clone(), folder: rec.name.clone(), can_write: rec.friend_can_write, ext: true, keeps_own: true, takes_moved: true };
                    store.save();
                    w
                };
                if wire::write_frame(&mut s, &welcome).await.is_err() {
                    link.close();
                    return;
                }
                self.start_host_session(&share, link, s, r, guest_ext, status);
            }
            _ => link.close(),
        }
    }

    /// The sharing PC's side of a connection: hears the friend's notices; syncs on connect.
    fn start_host_session(self: &Arc<Self>, id: &str, link: Arc<dyn Link>, ctl: SendHalf, mut ctl_recv: RecvHalf, peer_ext: bool, wants_status: bool) {
        let sess = Arc::new(Session { link, ctl: tokio::sync::Mutex::new(ctl), ext_rx: Mutex::default(), ext_tx: Mutex::default(), peer_ext: AtomicBool::new(peer_ext), wants_status });
        self.put_session(id, sess.clone());
        self.wake(id);
        let (inner, share) = (self.clone(), id.to_string());
        self.rt.spawn(async move {
            while let Ok(n) = wire::read_notice(&mut ctl_recv, ext_msg::MAX_NOTICE_FRAME).await {
                match n {
                    Notice::Changed => inner.wake(&share),
                    Notice::Left => {
                        let fingerprint = sess.link.peer_fingerprint();
                        sess.link.close();
                        // (first: the word that the link is down still needs to know whose it was)
                        inner.drop_session(&share, &sess);
                        inner.friend_left(&share, &fingerprint);
                        break;
                    }
                    Notice::CanWrite { .. } | Notice::Status { .. } | Notice::Kept { .. } | Notice::Unknown => {}
                    Notice::Ext { kind, hex } => inner.ext_in(&share, &sess, kind, &hex),
                }
            }
            inner.drop_session(&share, &sess);
        });
    }
}

/// One request from the sharing PC, answered inside the shared folder (see [`crate::folder`]).
async fn serve(folder: Option<Arc<Folder>>, share: &str, mut s: SendHalf, mut r: RecvHalf) -> anyhow::Result<()> {
    let req: Request = tokio::time::timeout(HELLO_TIME, wire::read_frame(&mut r)).await??;
    let fail = |e: leaf_vfs::FsError| {
        let (kind, text) = err_kind(&e);
        Reply::Err { kind, text }
    };
    let Some(folder) = folder.filter(|_| req.share == share) else {
        wire::write_frame(&mut s, &fail(leaf_vfs::FsError::Denied)).await?;
        return Ok(());
    };
    let blocking = |f: Box<dyn FnOnce(&Folder) -> Reply + Send>| {
        let folder = folder.clone();
        async move { tokio::task::spawn_blocking(move || f(&folder)).await.unwrap_or_else(|_| Reply::Err { kind: wire::ErrKind::Other, text: "failed".into() }) }
    };
    let reply = match req.op {
        Op::Read { path, offset } => {
            let f = folder.clone();
            match tokio::task::spawn_blocking(move || f.open_read(&path, offset)).await? {
                Ok((file, len)) => {
                    wire::write_frame(&mut s, &Reply::Data { len }).await?;
                    let mut file = tokio::io::AsyncReadExt::take(tokio::fs::File::from_std(file), len);
                    tokio::io::copy(&mut file, &mut s).await?;
                    s.shutdown().await?;
                    return Ok(());
                }
                Err(e) => fail(e),
            }
        }
        Op::Write { path } => {
            let f = folder.clone();
            match tokio::task::spawn_blocking(move || f.create_part(&path)).await? {
                Ok((file, at)) => {
                    let mut file = tokio::fs::File::from_std(file);
                    let r = async {
                        tokio::io::copy(&mut r, &mut file).await?;
                        file.flush().await?;
                        file.sync_all().await?;
                        anyhow::Ok(())
                    }
                    .await;
                    drop(file);
                    match r {
                        Ok(()) => Reply::Ok,
                        Err(e) => {
                            folder.discard_part(&at);
                            Reply::Err { kind: wire::ErrKind::Other, text: format!("the copy could not be written ({e:#})") }
                        }
                    }
                }
                Err(e) => fail(e),
            }
        }
        Op::List { path } => blocking(Box::new(move |f| f.list(&path).map_or_else(fail, |entries| Reply::List { entries }))).await,
        Op::Stat { path } => blocking(Box::new(move |f| f.stat(&path).map_or_else(fail, |entry| Reply::Stat { entry }))).await,
        Op::Mkdir { path } => blocking(Box::new(move |f| f.mkdir(&path).map_or_else(fail, |_| Reply::Ok))).await,
        Op::Rename { from, to } => blocking(Box::new(move |f| f.rename(&from, &to).map_or_else(fail, |_| Reply::Ok))).await,
        Op::Remove { path, recursive } => blocking(Box::new(move |f| f.remove(&path, recursive).map_or_else(fail, |_| Reply::Ok))).await,
        Op::SetTime { path, mtime_ms } => blocking(Box::new(move |f| f.set_time(&path, mtime_ms).map_or_else(fail, |_| Reply::Ok))).await,
        Op::Hash { path } => blocking(Box::new(move |f| f.hash(&path).map_or_else(fail, |hex| Reply::Hash { hex }))).await,
    };
    wire::write_frame(&mut s, &reply).await?;
    s.shutdown().await?;
    Ok(())
}
