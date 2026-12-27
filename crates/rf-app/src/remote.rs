//! Places that are not local folders (`Location::Remote`), listed through `leaf-vfs` on a worker thread. Local folders never
//! come here: they keep `Location::Path` and the direct listing.
//!
//! - `sftp://` (W1a), `ftp://` and `ftps://` (W1c): `leaf-remote` serves them. Connecting asks through dialogs here (an unknown
//!   host key, a key's passphrase, a password, an FTPS certificate the system does not trust); a changed host key is refused
//!   with a warning in the pane and no way past it. A password for plain `ftp://` is asked with a line saying it crosses the
//!   network unencrypted.
//! - Opening or looking at a file fetches a size-capped copy into a cache folder first (as archives do), then opens that.
//! - Copy, Copy to other pane, Copy to..., a drag onto a local pane and Paste in a local folder download through
//!   `leaf_vfs::copy` as a Status Center job (progress, pause, cancel, names that exist asked; a cut-off file is removed).
//! - Changes on a server (W1a part 2): paste, a drop, Copy to other pane and "Copy to..." upload (or, within one server, move);
//!   new folder, rename, delete (asked first) as Status Center jobs. A big upload offers "Verify on server" (the server's
//!   SHA-256 against this PC's).
//! - Deletes on an SFTP or FTP host (B7) go into leaf's trash on that server (`leaf_remote::trash`: `.leaf-trash/<time>/...`
//!   in the login folder, by a rename), undone with Ctrl+Z; Shift+Delete, "Delete permanently" in the question, or a host
//!   with `trash=off` delete for good. "Empty server trash" on the host's menu.
//! - "Edit" on a file on a server (H10): a writable copy in the cache, opened in the local editor and watched; each save is
//!   uploaded (the old version kept as `name.leaf-bak`), refused when the server's file changed since the fetch, with "Save as
//!   copy on server" offered instead.
//! - `mem://demo/` (the in-memory demo tree; `mem://offline/` and `mem://locked/` show the error banner) in debug builds, or in
//!   any build with `LEAF_VFS_DEMO=1`. Schemes without a backend stay paths as before.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::*;
use leaf_remote::{CertQuestion, HostKeyAnswer, HostKeyQuestion, Prompter, Secret, SecretQuestion};
use leaf_vfs::{Fs, FsError, LocalFs};
use rf_core::Location;
use rf_core::vpath::VPath;

use crate::t;

/// Marks a listing error that is the server's (offline, login refused): the pane shows it quietly with a Retry button.
const RETRY_MARK: &str = "\u{1}retry\u{1}";

/// Why moving, pasting onto, renaming and deleting are off in a place that cannot be written to (the menus show it).
pub const NOT_WIRED: &str = "This place is read-only in leaf";

/// Files bigger than this are not opened straight from a server (copy them to this PC first).
const OPEN_MAX: u64 = 512 << 20;
/// Files bigger than this are not fetched for leaf-look (the same limit as for members of an archive).
const LOOK_MAX: u64 = 64 << 20;

/// The `mem://` demo is on: debug builds, or `LEAF_VFS_DEMO` set to anything but `0`.
pub fn demo_enabled() -> bool {
    cfg!(debug_assertions) || std::env::var_os("LEAF_VFS_DEMO").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether addresses of this scheme open as a remote place.
pub fn usable(scheme: &str) -> bool {
    match scheme {
        // local paths stay local (the fast path)
        "file" => false,
        "mem" => demo_enabled(),
        s => leaf_vfs::has_backend(s),
    }
}

/// A path that is an address (`ftp://host/x` kept as a `Location::Path` by an older leaf, in its history or a saved tab):
/// never a folder of this PC. Reads the name only.
pub fn is_address_path(p: &Path) -> bool {
    p.to_str().is_some_and(|s| VPath::looks_like(&s.replace(std::path::MAIN_SEPARATOR, "/")))
}

/// The remote place an address kept as a path stands for (`ftp://host/pub` from an older leaf's history), when leaf serves
/// it now. A password in it (`ftp://user:pw@host`, which an older leaf took) is dropped, so the place is written back to the
/// history without it. Reads the name only.
pub fn upgrade_address_path(loc: Location) -> Location {
    match &loc {
        Location::Path(p) if is_address_path(p) => match parse_typed(&rf_core::history::redact_credentials(&p.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"))) {
            Some(remote) => remote,
            None => loc,
        },
        _ => loc,
    }
}

/// Text typed into the address bar (or handed over at start) that names a remote place.
pub fn parse_typed(text: &str) -> Option<Location> {
    let t = text.trim().trim_matches('"');
    if !VPath::looks_like(t) {
        return None;
    }
    // Windows: `smb://host/share/dir` is the folder `\\host\share\dir` (the system's own SMB; a login is asked when the share
    // wants one). Linux keeps the address: gio mounts it.
    if cfg!(windows)
        && let Some(unc) = leaf_remote::smb::unc_of(t)
    {
        return Some(Location::Path(unc));
    }
    let v = VPath::parse(t).ok()?;
    usable(v.scheme()).then_some(Location::Remote(v))
}

/// The place of a Network entry: a mounted `smb://` or `nfs://` share keeps its address, any other target is a folder.
pub fn network_place(target: PathBuf) -> Location {
    // (a network place clicked in leaf: its server's login needs no caution line)
    leaf_remote::smb::mark_opened_here(&target);
    target.to_str().and_then(parse_typed).unwrap_or(Location::Path(target))
}

/// Where a remote address opens: `smb://host/share` is the folder `\\host\share` on Windows; any other stays a remote place.
pub fn place_of(v: VPath) -> Location {
    if cfg!(windows)
        && v.scheme() == "smb"
        && let Some(unc) = leaf_remote::smb::unc_of(&v.to_string())
    {
        return Location::Path(unc);
    }
    Location::Remote(v)
}

/// The system error of a failed folder listing, for [`unc_login`].
pub fn list_error_io(e: &leaf_sys::listing::ListError) -> Option<std::io::Error> {
    use leaf_sys::listing::ListError as E;
    match e {
        E::AccessDenied => Some(std::io::Error::from_raw_os_error(5)),
        E::Os(n) => Some(std::io::Error::from_raw_os_error(*n as i32)),
        _ => None,
    }
}

/// Windows: the listing of a `\\host\share` folder (or of `\\host`'s shares) failed because the share wants a login. Logs in
/// (the password saved for it, else leaf's dialog; blocks, so a worker thread only) and says whether to list again: `Ok`,
/// list again; `Err(text)`, the pane's message. `None`: not a login error, the listing's own error stands.
pub fn unc_login(path: &Path, err: &std::io::Error) -> Option<Result<(), String>> {
    if !leaf_remote::smb::wants_login(path, err) {
        return None;
    }
    Some(match leaf_remote::smb::log_in_unc(path) {
        Ok(()) => Ok(()),
        Err(FsError::Cancelled) => Err(t!("This share asks for a user name and password").to_string()),
        Err(e) => Err(crate::i18n::td(&e.to_string())),
    })
}

/// "Disconnect" of a network place, off the UI thread: leaf's own session is closed (SFTP, FTP, WebDAV; SMB on Linux), and
/// what the system mounted is let go (`gio mount -u`); a refusal or a missing `gio` is told in a dialog.
pub fn disconnect(v: &VPath, cx: &mut App) {
    let uri = format!("{}://{}{}", v.scheme(), v.authority(), v.path());
    let v = v.clone();
    // a file of this server being followed would sign in again two seconds later
    let follows = cut_follows(&v);
    let work = cx.background_executor().spawn(async move {
        // (a look at the file that is under way ends first: it could open the session again right after)
        for f in &follows {
            drop(f.step.lock().unwrap_or_else(|e| e.into_inner()));
        }
        // (leaf's own connection alone: the system has nothing mounted for these)
        if matches!(v.scheme(), "sftp" | "ftp" | "ftps" | "dav" | "davs") {
            leaf_remote::disconnect(&v);
            return Ok(());
        }
        let own = cfg!(unix) && v.scheme() == "smb";
        let closed = own && leaf_remote::disconnect_smb(&v);
        match leaf_sys::network::disconnect(&uri) {
            // (nothing of the system's was there to let go of)
            Err(e) if closed || (own && e.kind() == std::io::ErrorKind::Unsupported) => {
                log::debug!("disconnect: {e}");
                Ok(())
            }
            r => r,
        }
    });
    cx.spawn(async move |cx| {
        let Err(e) = work.await else { return };
        let (title, text) = if e.kind() == std::io::ErrorKind::Unsupported && cfg!(windows) {
            (t!("Not available"), e.to_string())
        } else if e.kind() == std::io::ErrorKind::Unsupported {
            (t!("Not available"), t!("Network places need gio (gvfs), which is not installed on this system.").to_string())
        } else if e.kind() == std::io::ErrorKind::NotConnected {
            (
                t!("Not connected"),
                t!("Nothing of leaf's was connected to this server. A drive letter mapped to it, or a session Windows opened for Explorer, is ended in Explorer (Disconnect network drive), or by signing out.").to_string(),
            )
        } else {
            (t!("Could not disconnect"), format!("{}\n\n{e}", t!("The place is still in use or the system refused.")))
        };
        let _ = cx.update(|cx| {
            if let Some(w) = cx.active_window().or_else(|| cx.windows().first().copied()) {
                let _ = w.update(cx, |_, window, cx| crate::prompt::notice(title, text, window, cx));
            }
        });
    })
    .detach();
}

/// Why typed text that is an address of a place leaf serves is not opened: a password in it (`ftp://user:pw@host`), or
/// another fault of the address. `None` for text that is no such address (or an address of a scheme leaf does not serve).
pub fn refused_address(text: &str) -> Option<String> {
    let t = text.trim().trim_matches('"');
    if !VPath::looks_like(t) {
        return None;
    }
    let scheme = t.split_once("://").map_or("", |(s, _)| s).to_ascii_lowercase();
    // (other schemes, `https://` and the like, go on as before: an address command may hand them on)
    // (Windows opens `smb://` as a `\\host\share` folder: its faults are told too)
    if !usable(&scheme) && !(cfg!(windows) && scheme == "smb") {
        return None;
    }
    match VPath::parse(t) {
        Ok(_) => None,
        Err(rf_core::vpath::VPathError::Password) => Some(t!("Passwords are not written in addresses: leaf asks for the password when it connects, and keeps it in memory only. Type the address without it (ftp://user@host).").to_string()),
        Err(e) => Some(crate::i18n::td(&e.to_string())),
    }
}

/// Lists `dir` (on a worker thread). The error is the text the pane shows.
pub fn list(dir: &VPath, cancelled: &dyn Fn() -> bool, on_batch: &mut dyn FnMut(Vec<rf_core::Entry>)) -> Result<usize, String> {
    let fs = leaf_vfs::fs_for(dir.scheme()).map_err(message)?;
    fs.list(dir, 512, cancelled, on_batch).map_err(message)
}

fn message(e: FsError) -> String {
    use leaf_vfs::FsError as E;
    match e {
        E::Offline(_) | E::Auth(_) => format!("{RETRY_MARK}{e}"),
        E::NotFound => "Folder not found".into(),
        E::Denied => "Access denied".into(),
        // the user said no to a question of the connection (or navigated away, which nobody sees)
        E::Cancelled => format!("{RETRY_MARK}{}", t!("Connecting was cancelled")),
        E::Unsupported => "Connecting is not built yet".into(),
        e => e.to_string(),
    }
}

/// The text of a server error that gets the Retry banner, or `None` for any other error.
pub fn retry_message(err: &str) -> Option<&str> {
    err.strip_prefix(RETRY_MARK)
}

// ------------------------------------------------------------------------------------------------ connecting: the dialogs

/// A question of a connection, on its way to the UI thread.
enum Ask {
    HostKey(HostKeyQuestion, Box<dyn FnOnce(HostKeyAnswer) + Send>),
    Secret(SecretQuestion, Box<dyn FnOnce(Option<Secret>) + Send>),
    Cert(CertQuestion, Box<dyn FnOnce(HostKeyAnswer) + Send>),
    /// A host set to File access: Automatic has no SFTP: leaf uses shell commands there (said once per host and run).
    ShellAccess(String),
}

impl Ask {
    fn cancel(self) {
        match self {
            Ask::HostKey(_, r) | Ask::Cert(_, r) => r(HostKeyAnswer::Cancel),
            Ask::Secret(_, r) => r(None),
            Ask::ShellAccess(_) => {}
        }
    }
}

static ASKS: Mutex<Option<mpsc::UnboundedReceiver<Ask>>> = Mutex::new(None);

struct UiPrompter(mpsc::UnboundedSender<Ask>);

impl Prompter for UiPrompter {
    fn host_key(&self, q: HostKeyQuestion, reply: Box<dyn FnOnce(HostKeyAnswer) + Send>) {
        if let Err(e) = self.0.unbounded_send(Ask::HostKey(q, reply)) {
            e.into_inner().cancel();
        }
    }
    fn secret(&self, q: SecretQuestion, reply: Box<dyn FnOnce(Option<Secret>) + Send>) {
        if let Err(e) = self.0.unbounded_send(Ask::Secret(q, reply)) {
            e.into_inner().cancel();
        }
    }
    fn certificate(&self, q: CertQuestion, reply: Box<dyn FnOnce(HostKeyAnswer) + Send>) {
        if let Err(e) = self.0.unbounded_send(Ask::Cert(q, reply)) {
            e.into_inner().cancel();
        }
    }
    fn shell_access(&self, host: &str) {
        let _ = self.0.unbounded_send(Ask::ShellAccess(host.to_string()));
    }
}

/// Serves `sftp://`, `ftp://` and `ftps://` (cheap: nothing connects and no thread starts until the first remote place is opened). Before the
/// command line is read, so `leaf sftp://...` opens the server.
pub fn register() {
    let (tx, rx) = mpsc::unbounded();
    *ASKS.lock().unwrap_or_else(|e| e.into_inner()) = Some(rx);
    let mut cfg = leaf_remote::Config::for_user(crate::settings::app_dir());
    // passwords and passphrases the user ticks "Remember" for: the system's keyring (opened on first use)
    cfg.vault = leaf_remote::Vault::system();
    leaf_remote::register(cfg, Arc::new(UiPrompter(tx)));
}

/// Shows the connections' questions as dialogs, one at a time, in the main window in front.
pub fn init_ui(cx: &mut App) {
    let Some(mut rx) = ASKS.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    cx.spawn(async move |cx| {
        while let Some(a) = rx.next().await {
            let mut pending = Some(a);
            loop {
                cx.update(|cx| try_show(&mut pending, cx));
                if pending.is_none() {
                    break;
                }
                // another dialog is open there: this one waits its turn
                cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
            }
        }
    })
    .detach();
}

fn try_show(pending: &mut Option<Ask>, cx: &mut App) {
    let mut windows = crate::workspace::main_windows(cx);
    // (an Open / Save window goes first: it is what the user has in front of them)
    #[cfg(unix)]
    windows.splice(0..0, crate::file_chooser::windows(cx));
    let w = cx.active_window().filter(|a| windows.contains(a)).or_else(|| windows.first().copied());
    let Some(w) = w else {
        // no window to ask in: no
        if let Some(a) = pending.take() {
            a.cancel();
        }
        return;
    };
    let busy = w.update(cx, |_, window, cx| crate::prompt::current(window, cx).is_some()).unwrap_or(false);
    if busy {
        return;
    }
    let mut a = pending.take();
    let _ = w.update(cx, |_, window, cx| {
        if let Some(a) = a.take() {
            window.activate_window();
            show(a, window, cx);
        }
    });
    if let Some(a) = a {
        a.cancel();
    }
}

/// The reply of a dialog, taken by whichever button is pressed first. A dialog put away without a button (Escape) drops it,
/// which the connection reads as "Cancel".
type Once<T> = std::rc::Rc<std::cell::Cell<Option<Box<dyn FnOnce(T) + Send>>>>;

fn show(a: Ask, window: &mut Window, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    match a {
        Ask::ShellAccess(host) => crate::prompt::notice(
            t!("Shell access"),
            format!(
                "{host}: {}",
                t!("this server has no SFTP, so leaf reaches its files through shell commands (ls, cat, mv, rm). It stays that way for this host until leaf is restarted. To choose for good, set File access in the host's settings (Hosts, Edit).")
            ),
            window,
            cx,
        ),
        Ask::HostKey(q, reply) => {
            let reply: Once<HostKeyAnswer> = std::rc::Rc::new(std::cell::Cell::new(Some(reply)));
            let answer = |a: HostKeyAnswer| {
                let reply = reply.clone();
                move |_: Option<String>, _: &mut Window, _: &mut App| {
                    if let Some(r) = reply.take() {
                        r(a);
                    }
                    Ok(())
                }
            };
            let msg = format!(
                "{}\n\n{} {}\n{} {}",
                t!("leaf has not seen this server's key before. Check that it is the key the server's owner gave you before you trust it."),
                t!("Key type:"),
                q.key_type,
                t!("Fingerprint:"),
                q.fingerprint
            );
            // (a key of another type than the known one never comes here: it is refused like a changed key)
            crate::prompt::show(
                format!("{} {}", t!("Unknown server:"), q.host),
                Some(msg),
                None,
                // Cancel is the default button: Enter (and the keyboard's first stop) never trusts a key
                vec![
                    Button::new(t!("Trust and remember"), Kind::Normal, answer(HostKeyAnswer::TrustAndRemember)),
                    Button::new(t!("Trust once"), Kind::Normal, answer(HostKeyAnswer::TrustOnce)),
                    Button::new(t!("Cancel"), Kind::Primary, answer(HostKeyAnswer::Cancel)),
                ],
                window,
                cx,
            );
        }
        Ask::Cert(q, reply) => {
            let reply: Once<HostKeyAnswer> = std::rc::Rc::new(std::cell::Cell::new(Some(reply)));
            let answer = |a: HostKeyAnswer| {
                let reply = reply.clone();
                move |_: Option<String>, _: &mut Window, _: &mut App| {
                    if let Some(r) = reply.take() {
                        r(a);
                    }
                    Ok(())
                }
            };
            if q.trusted_before.is_empty() {
                let first = t!("This PC does not trust the server's certificate. Trust it only if you know it is the server's own (a home server or NAS often has a self-signed one).");
                let msg = format!("{first}\n\n{} {}\n{} {}", t!("Reason:"), crate::i18n::td(&q.reason), t!("Fingerprint:"), q.fingerprint);
                crate::prompt::show(
                    format!("{} {}", t!("Certificate not trusted:"), q.host),
                    Some(msg),
                    None,
                    // Cancel is the default button: Enter never trusts a certificate
                    vec![
                        Button::new(t!("Trust this certificate"), Kind::Normal, answer(HostKeyAnswer::TrustAndRemember)),
                        Button::new(t!("Trust once"), Kind::Normal, answer(HostKeyAnswer::TrustOnce)),
                        Button::new(t!("Cancel"), Kind::Primary, answer(HostKeyAnswer::Cancel)),
                    ],
                    window,
                    cx,
                );
            } else {
                // a certificate other than the one trusted before: a warning of its own, no "Trust once"
                let first = t!("WARNING: this server shows another certificate than the one you trusted, and this PC does not trust the new one either. Someone may be intercepting the connection. Replace the trusted certificate only if you know the server got a new one (ask its owner).");
                let msg = format!(
                    "{first}\n\n{} {}\n{} {}\n{} {}",
                    t!("Trusted before:"),
                    q.trusted_before.join(", "),
                    t!("Shown now:"),
                    q.fingerprint,
                    t!("Reason:"),
                    crate::i18n::td(&q.reason)
                );
                crate::prompt::show(
                    format!("{} {}", t!("Certificate changed:"), q.host),
                    Some(msg),
                    None,
                    // Cancel is the default button: Enter never replaces a trusted certificate
                    vec![
                        Button::new(t!("Replace trusted certificate"), Kind::Normal, answer(HostKeyAnswer::TrustAndRemember)),
                        Button::new(t!("Cancel"), Kind::Primary, answer(HostKeyAnswer::Cancel)),
                    ],
                    window,
                    cx,
                );
            }
        }
        Ask::Secret(q, reply) => {
            let reply: Once<Option<Secret>> = std::rc::Rc::new(std::cell::Cell::new(Some(reply)));
            // "Remember" (off by default): the secret goes to the system's keyring once the server took it
            let remember = std::rc::Rc::new(std::cell::Cell::new(false));
            // a share's login: the user name box's text (filled with the name known, if any)
            let user = std::rc::Rc::new(std::cell::RefCell::new(match &q {
                SecretQuestion::Login { user, .. } => user.clone(),
                _ => String::new(),
            }));
            let is_login = matches!(q, SecretQuestion::Login { .. });
            let ok = {
                let reply = reply.clone();
                let remember = remember.clone();
                let user = user.clone();
                move |text: Option<String>, _: &mut Window, _: &mut App| {
                    if let Some(r) = reply.take() {
                        let s = Secret::new(text.unwrap_or_default()).remembered(remember.get());
                        r(Some(if is_login { s.with_user(user.borrow().trim().to_string()) } else { s }));
                    }
                    Ok(())
                }
            };
            let cancel = move |_: Option<String>, _: &mut Window, _: &mut App| {
                if let Some(r) = reply.take() {
                    r(None);
                }
                Ok(())
            };
            let buttons = vec![Button::new(t!("OK"), Kind::Primary, ok), Button::new(t!("Cancel"), Kind::Normal, cancel)];
            let kept = t!("Kept in memory until leaf closes; never saved.");
            // the tick, and the line under the message: where a remembered secret goes, or why it cannot be remembered here
            let tick = |keyring: &leaf_remote::Keyring| {
                let (enabled, line) = match keyring {
                    leaf_remote::Keyring::Ready => (true, t!("Kept in memory until leaf closes. Tick Remember to keep it in the system's keyring; leaf deletes it there when the server refuses it.").to_string()),
                    leaf_remote::Keyring::Missing(why) => (false, format!("{kept}\n{}", crate::i18n::td(why))),
                };
                (vec![crate::prompt::Check { label: t!("Remember").into(), note: "".into(), on: remember.clone(), enabled }], line)
            };
            match q {
                SecretQuestion::Passphrase { key_file, retry, keyring } => {
                    let first = if retry { t!("Wrong passphrase. Try again.") } else { t!("This key file is locked with a passphrase.") };
                    let (checks, line) = tick(&keyring);
                    crate::prompt::show_secret_with(t!("Key passphrase"), Some(format!("{first}\n{key_file}\n\n{line}")), t!("Passphrase").to_string(), checks, buttons, window, cx);
                }
                SecretQuestion::Password { account, retry, unencrypted, keyring } => {
                    let first = if retry { t!("Wrong password. Try again.") } else { t!("The server asks for a password.") };
                    let plain = if unencrypted { format!("\n{}", t!("Not encrypted: the password and the files cross the network as they are. Use ftps:// or davs:// where the server has it.")) } else { String::new() };
                    let (checks, line) = tick(&keyring);
                    crate::prompt::show_secret_with(format!("{} {account}", t!("Password for")), Some(format!("{first}{plain}\n\n{line}")), t!("Password").to_string(), checks, buttons, window, cx);
                }
                SecretQuestion::Server { account, prompt, echo } => {
                    let title = format!("{account} {}", t!("asks"));
                    if echo {
                        crate::prompt::show(title, Some(prompt), Some((String::new(), String::new())), buttons, window, cx);
                    } else {
                        crate::prompt::show_secret(title, Some(format!("{prompt}\n\n{kept}")), String::new(), buttons, window, cx);
                    }
                }
                SecretQuestion::Login { place, retry, keyring, .. } => {
                    let share = place.starts_with('\\');
                    let first = if retry { t!("Wrong user name or password. Try again.") } else if share { t!("The share asks for a user name and password.") } else { t!("The server asks for a user name and password.") };
                    let (checks, line) = tick(&keyring);
                    // the server named in the title; a server neither in the Hosts list nor opened in leaf itself (a link, a
                    // shortcut, the command line, a saved tab) gets a caution line first
                    let host = place.trim_start_matches('\\').split('\\').next().unwrap_or_default().to_string();
                    let known = if share {
                        leaf_remote::smb::was_opened_here(&host) || crate::hosts_ui::all(cx).iter().any(|h| h.scheme.eq_ignore_ascii_case("smb") && h.host.eq_ignore_ascii_case(&host))
                    } else {
                        // (a WebDAV server: `host` or `host:port`)
                        let name = host.rsplit_once('@').map_or(host.as_str(), |(_, h)| h);
                        let name = name.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(name, |(h, _)| h);
                        crate::hosts_ui::all(cx).iter().any(|h| h.host.eq_ignore_ascii_case(name))
                    };
                    let caution = if known { String::new() } else { format!("{}\n\n", t!("This server asked for a login. Only continue if you know it.")) };
                    let message = format!("{caution}{} {place}\n{first}\n\n{line}", t!("Share:"));
                    crate::prompt::show_login(format!("{} {host}", t!("Log in to")), Some(message), user, t!("Password").to_string(), checks, buttons, window, cx);
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------ copies of files

/// The cache file of a server's file: `<temp>/leaf-remote/<hash of the whole address>/<the name, made safe>`. The hash keeps
/// two addresses apart however alike their safe names are; the server's names never become folders here, so nothing can
/// lead out of the cache. On Unix the cache folder is the user's own (mode 0700).
fn cache_path(v: &VPath) -> PathBuf {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(v.to_string().as_bytes());
    let hash: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    let root = cache_root();
    root.join(hash).join(leaf_vfs::names::safe_local_name(v.name()))
}

fn cache_root() -> PathBuf {
    #[cfg(unix)]
    {
        let user = std::env::var("USER").unwrap_or_default();
        std::env::temp_dir().join(format!("leaf-remote-{}", leaf_vfs::names::safe_local_name(&user)))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("leaf-remote")
    }
}

/// Makes the cache folder of `local` (on Unix the top one only for this user: another user cannot plant files there).
fn make_cache_dir(local: &Path) -> Result<(), FsError> {
    let root = cache_root();
    std::fs::create_dir_all(&root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // a link is refused; only the folder's owner can change its mode, so a folder another user made fails here
        if !std::fs::symlink_metadata(&root)?.is_dir() {
            return Err(FsError::Denied);
        }
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    }
    if let Some(dir) = local.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// A copy of the server's file in the cache folder, fetched unless a copy of the same size and time is there. Only a regular
/// file is fetched (`fetch_file` refuses a folder or a link at fetch time), at most `max` bytes as they arrive, marked as
/// downloaded. Read-only on purpose: changes to it would not go back to the server (editing on a server comes later).
fn fetch(v: &VPath, max: u64, cancelled: &dyn Fn() -> bool, progress: &mut dyn FnMut(u64, u64)) -> Result<PathBuf, FsError> {
    let fs = leaf_vfs::fs_for(v.scheme())?;
    let m = fs.stat(v)?;
    if m.kind != leaf_vfs::Kind::File {
        return Err(FsError::Other("This is not a regular file on the server".into()));
    }
    let local = cache_path(v);
    if let Ok(lm) = std::fs::symlink_metadata(&local)
        && lm.is_file()
    {
        let same_time = lm.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).is_some_and(|d| d.as_millis() as i64 / 1000 == m.modified_ms / 1000);
        if lm.len() == m.size && same_time {
            return Ok(local);
        }
    }
    make_cache_dir(&local)?;
    let from = format!("{}://{}/", v.scheme(), leaf_remote::known_hosts::host_name(v.host(), v.port().unwrap_or(default_port(v.scheme()))));
    leaf_vfs::copy::fetch_file(&*fs, v, &local, max, Some(&from), cancelled, progress)?;
    if let Ok(lm) = std::fs::metadata(&local) {
        let mut perm = lm.permissions();
        perm.set_readonly(true);
        let _ = std::fs::set_permissions(&local, perm);
    }
    Ok(local)
}

/// The port an address without one uses.
fn default_port(scheme: &str) -> u16 {
    match scheme {
        "ftp" | "ftps" => 21,
        "dav" => 80,
        "davs" => 443,
        _ => 22,
    }
}

fn anyhow_of(e: FsError) -> anyhow::Error {
    anyhow::anyhow!(crate::i18n::td(&e.to_string()))
}

/// Opens a file on a server: a copy is fetched (Status Center, with cancel), then opened as a local file would be.
pub fn open_file(cx: &mut App, v: VPath, size: u64) {
    let name = v.name().to_string();
    if size > OPEN_MAX {
        crate::status_center::start(cx, format!("{} {name}", t!("Opening from the server:")), move |_| {
            Err(anyhow::anyhow!(t!("This file is too big to open straight from the server (over 512 MB): copy it to this PC first.")))
        });
        return;
    }
    let said = v.clone();
    let opened = Arc::new(AtomicBool::new(false));
    let opened_w = opened.clone();
    let id = Arc::new(AtomicU64::new(0));
    let id_done = id.clone();
    // what opens is a copy, and a change to it goes nowhere: said once per server and run, on the job's own line once the
    // copy has opened (no dialog in the way of the server's questions)
    let done: crate::status_center::OnDone = Box::new(move |_, cx| {
        static TOLD: Mutex<Vec<String>> = Mutex::new(Vec::new());
        if !tell_read_only(&mut TOLD.lock().unwrap_or_else(|e| e.into_inner()), &said, opened.load(Ordering::Relaxed)) {
            return;
        }
        let how = if writable(&said) { t!("Edit changes it on the server") } else { t!("to change it, save it on this PC and upload it") };
        let line = format!("{} {} · {how}", t!("Opened as a read-only copy:"), said.name());
        crate::status_center::set_result(cx, id_done.load(Ordering::Relaxed), Some(line), None);
    });
    let started = crate::status_center::start_with_id(cx, format!("{} {name}", t!("Opening from the server:")), move |tr| {
        let cancel = tr.cancel.clone();
        let mut progress = |d: u64, total: u64| {
            tr.bytes.set(d, total);
            (tr.on_progress)(total.max(1) as u32, d.min(u32::MAX as u64) as u32, None);
        };
        let local = match fetch(&v, OPEN_MAX, &|| cancel.load(Ordering::Relaxed), &mut progress) {
            Ok(l) => l,
            Err(FsError::Cancelled) => return Ok(false),
            Err(e) => return Err(anyhow_of(e)),
        };
        leaf_sys::openrules::open(&local)?;
        opened_w.store(true, Ordering::Relaxed);
        Ok(true)
    }, Some(done));
    id.store(started, Ordering::Relaxed);
}

/// Whether to say now that `v` opened as a read-only copy: its server has not been told about, and the copy did open.
fn tell_read_only(told: &mut Vec<String>, v: &VPath, opened: bool) -> bool {
    let server = format!("{}://{}", v.scheme(), v.authority());
    if !opened || told.contains(&server) {
        return false;
    }
    told.push(server);
    true
}

/// leaf-look for a file on a server: a copy (up to 64 MB) is fetched first, in the background. What keeps it from showing is
/// told in the Status Center. False: nothing was started, so no viewer counts as open.
pub fn look(v: VPath, size: u64, cx: &mut App) -> bool {
    static LOOKS: AtomicU64 = AtomicU64::new(0);
    let title = format!("{} {}", t!("Previewing from the server:"), v.name());
    let fail = |cx: &mut App, title: String, why: String| crate::status_center::start(cx, title, move |_| Err(anyhow::anyhow!(why)));
    if size > LOOK_MAX {
        fail(cx, title, t!("This file is too big to preview from the server (over 64 MB): copy it to this PC first.").to_string());
        return false;
    }
    let mine = LOOKS.fetch_add(1, Ordering::Relaxed) + 1;
    let (tx, rx) = futures::channel::oneshot::channel();
    // (no cancel here: the fetch stops at LOOK_MAX bytes received, whatever size the server claimed)
    std::thread::spawn(move || {
        let r = fetch(&v, LOOK_MAX, &|| false, &mut |_, _| {}).map(|local| crate::look::ipc::send(crate::look::ipc::Msg::Toggle(local), true));
        let _ = tx.send(r);
    });
    cx.spawn(async move |cx| {
        let Ok(Err(e)) = rx.await else { return };
        cx.update(|cx| {
            // nothing came up: the next Space asks again (unless a later look is under way)
            if LOOKS.load(Ordering::Relaxed) == mine {
                crate::folder_view::QUICK_LOOK_OPEN.store(false, Ordering::Relaxed);
            }
            if !matches!(e, FsError::Cancelled) {
                fail(cx, title, crate::i18n::td(&e.to_string()));
            }
        });
    })
    .detach();
    true
}

// ------------------------------------------------------------------------------------------------ following a file (H7)

/// A file of a server being followed: its newest bytes are read again every [`TAIL_EVERY`] from the last offset (the same
/// `open_read` with an offset a resumed download uses; nothing runs on the server) into a copy in the cache folder, which
/// leaf-look shows. Dropping it (the tab closed, Alt+F again) ends the reading, as "Disconnect" on its server does.
pub struct Tail(Arc<Followed>);

#[derive(Default)]
struct Followed {
    /// The `Tail` was dropped.
    stop: AtomicBool,
    /// "Disconnect" ended it: the preview says so.
    cut: AtomicBool,
    /// Held while the server is read, so a disconnect can wait for that to end.
    step: Mutex<()>,
}

/// The files being followed, for "Disconnect".
static FOLLOWS: Mutex<Vec<(VPath, std::sync::Weak<Followed>)>> = Mutex::new(Vec::new());

impl Tail {
    /// Whether "Disconnect" ended it: following again starts anew.
    pub fn is_over(&self) -> bool {
        self.0.cut.load(Ordering::Relaxed)
    }
}

impl Drop for Tail {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Relaxed);
    }
}

/// Whether "Disconnect" of the server of `a` closes the session `b` is read over (as `leaf_remote::disconnect` picks them:
/// host and port, any user; SMB by the host alone).
fn same_session(a: &VPath, b: &VPath) -> bool {
    fn family(v: &VPath) -> &str {
        match v.scheme() {
            "ftps" => "ftp",
            s => s,
        }
    }
    let port = |v: &VPath| if v.scheme() == "smb" { 0 } else { v.port().unwrap_or(default_port(v.scheme())) };
    family(a) == family(b) && a.host().eq_ignore_ascii_case(b.host()) && port(a) == port(b)
}

/// Ends every follow read over the server of `v`; they are returned so that a read under way can be waited for.
fn cut_follows(v: &VPath) -> Vec<Arc<Followed>> {
    let all = FOLLOWS.lock().unwrap_or_else(|e| e.into_inner());
    let cut: Vec<_> = all.iter().filter(|(p, _)| same_session(v, p)).filter_map(|(_, f)| f.upgrade()).collect();
    cut.iter().for_each(|f| f.cut.store(true, Ordering::Relaxed));
    cut
}

const TAIL_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
/// How much of the end of a file is taken when following starts, and the most one look adds.
const TAIL_START: u64 = 1 << 20;
const TAIL_STEP: u64 = 8 << 20;

/// Starts following `v` and shows its tail in leaf-look.
pub fn follow(v: VPath) -> Tail {
    let this = Arc::new(Followed::default());
    {
        let mut all = FOLLOWS.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|(_, f)| f.strong_count() > 0);
        all.push((v.clone(), Arc::downgrade(&this)));
    }
    let f = this.clone();
    std::thread::Builder::new()
        .name("rf-remote-tail".into())
        .spawn(move || {
            use crate::look::ipc::{Msg, TailStep as Say, send};
            let mut shown = false;
            let mut seen = None;
            let local = tail_path(&v);
            let over = || f.stop.load(Ordering::Relaxed) || f.cut.load(Ordering::Relaxed);
            while !over() {
                let looked = {
                    let _reading = f.step.lock().unwrap_or_else(|e| e.into_inner());
                    if over() {
                        break;
                    }
                    leaf_vfs::fs_for(v.scheme()).and_then(|fs| tail_step(&*fs, &v, &local, &mut seen))
                };
                match looked {
                    Ok(step) => {
                        // the viewer is opened once; after that it is only told (closed by the user, it stays closed)
                        let say = match step {
                            _ if !shown => Some(Say::Open),
                            TailStep::Same => None,
                            TailStep::Appended => Some(Say::Grew),
                            TailStep::Restarted => Some(Say::Restarted),
                        };
                        if let Some(say) = say {
                            send(Msg::Tail(local.clone(), say), say == Say::Open);
                        }
                        shown = true;
                    }
                    Err(e) => log::warn!("remote: following {v}: {e}"),
                }
                let mut waited = std::time::Duration::ZERO;
                while waited < TAIL_EVERY && !over() {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    waited += std::time::Duration::from_millis(100);
                }
            }
            if shown && f.cut.load(Ordering::Relaxed) && !f.stop.load(Ordering::Relaxed) {
                send(Msg::Tail(local.clone(), Say::Ended), false);
            }
        })
        .ok();
    Tail(this)
}

/// The tail copy of a server's file (its own folder: the whole-file copy of `fetch` is not touched).
fn tail_path(v: &VPath) -> PathBuf {
    let p = cache_path(v);
    let dir = p.parent().map(|d| d.with_file_name(format!("{}-tail", d.file_name().map(|n| n.to_string_lossy()).unwrap_or_default())));
    dir.map_or(p.clone(), |d| d.join(p.file_name().unwrap_or_default()))
}

/// What one look at a followed file did to its copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailStep {
    Same,
    Appended,
    /// The copy was written anew: the first look, or the server's file was emptied or replaced.
    Restarted,
}

/// How many bytes before the offset are read again: other bytes there now mean another file under the same name.
const TAIL_CHECK: u64 = 256;

/// One look: the first one writes the end of the file, later ones add what grew past the offset in `seen` (with the time the
/// file had then). A file that got smaller, or no longer has at the offset what the copy ends with, is started over.
fn tail_step(fs: &dyn Fs, v: &VPath, local: &Path, seen: &mut Option<(u64, i64)>) -> Result<TailStep, FsError> {
    use std::io::{Read as _, Seek as _, Write as _};
    let now = fs.stat(v)?;
    if now.kind != leaf_vfs::Kind::File {
        return Err(FsError::Other("This is not a regular file on the server".into()));
    }
    // the offset to go on from, and the last bytes of the copy that must still stand before it on the server
    let mut go_on = None;
    if let Some((o, modified)) = *seen
        && now.size >= o
    {
        if now.size == o && now.modified_ms == modified {
            return Ok(TailStep::Same);
        }
        if let Ok(mut copy) = std::fs::File::open(local) {
            let k = TAIL_CHECK.min(o).min(copy.metadata()?.len());
            let mut end = vec![0; k as usize];
            copy.seek(std::io::SeekFrom::End(-(k as i64)))?;
            copy.read_exact(&mut end)?;
            go_on = Some((o, end));
        }
    }
    make_cache_dir(local)?;
    let mut src = None;
    if let Some((o, end)) = &go_on {
        let mut r = fs.open_read(v, o - end.len() as u64)?;
        let mut again = vec![0; end.len()];
        if r.read_exact(&mut again).is_ok() && again == *end {
            src = Some((r, *o));
        }
    }
    let fresh = src.is_none();
    let (src, from) = match src {
        Some(s) => s,
        None => {
            let from = now.size.saturating_sub(TAIL_START);
            (fs.open_read(v, from)?, from)
        }
    };
    let mut out = if fresh {
        std::fs::File::create(local)?
    } else {
        std::fs::OpenOptions::new().append(true).open(local)?
    };
    let mut part = src.take(now.size.saturating_sub(from).min(TAIL_STEP));
    let n = std::io::copy(&mut part, &mut out)?;
    // read on to the end when it is near: a reader dropped before it cuts an FTP connection, and every look would log in again
    let _ = std::io::copy(&mut part.into_inner().take(TAIL_STEP), &mut std::io::sink());
    out.flush()?;
    *seen = Some((from + n, now.modified_ms));
    Ok(match (fresh, n) {
        (true, _) => TailStep::Restarted,
        (false, 0) => TailStep::Same,
        (false, _) => TailStep::Appended,
    })
}

// ------------------------------------------------------------------------------------------------ downloads

/// What Copy put on the clipboard from a server: the addresses (also on the clipboard as text, so a later copy of anything
/// else replaces it as the clipboard's content).
/// The flag: the items were cut (Paste in a folder on the same server moves them).
static CLIP: Mutex<Option<(String, Vec<(VPath, bool)>, bool)>> = Mutex::new(None);

fn clip_text(items: &[(VPath, bool)]) -> String {
    items.iter().map(|(v, _)| v.to_string()).collect::<Vec<_>>().join("\n")
}

/// Copy (or Cut) in a folder on a server: remembered for Paste in a local folder or in a folder on a server.
pub fn copy_to_clipboard(items: Vec<(VPath, bool)>, cut: bool, cx: &mut App) {
    if items.is_empty() {
        return;
    }
    let text = clip_text(&items);
    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
    // the lists grey what is cut here too; a copy ends a cut, a server's or this PC's
    crate::cut_marks::set_server(items.iter().filter(|_| cut).map(|(v, _)| v));
    *CLIP.lock().unwrap_or_else(|e| e.into_inner()) = Some((text, items, cut));
    cx.refresh_windows();
}

/// The server items the clipboard holds (Copy in a remote folder, and nothing copied since).
pub fn clipboard_items(cx: &App) -> Option<Vec<(VPath, bool)>> {
    clipboard_items_cut(cx).map(|(items, _)| items)
}

/// The server items the clipboard holds, and whether they were cut.
pub fn clipboard_items_cut(cx: &App) -> Option<(Vec<(VPath, bool)>, bool)> {
    let (text, items, cut) = CLIP.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    // (the clipboard is read only after a Copy on a server: a normal paste does not wait on it here)
    let now = cx.read_from_clipboard().and_then(|c| c.text())?;
    (now == text).then_some((items, cut))
}

/// Forgets what was cut (it was moved: a second Paste must not try again).
pub fn clear_clipboard(cx: &mut App) {
    *CLIP.lock().unwrap_or_else(|e| e.into_inner()) = None;
    // (as with this PC's: greyed no longer once on its way, whatever comes of the move)
    crate::cut_marks::clear();
    cx.refresh_windows();
}

/// What a drag of items on a server carries (dropped on a local pane: downloaded there).
#[derive(Clone)]
pub struct RemoteDrag(pub Vec<(VPath, bool)>);

impl Render for RemoteDrag {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let p = crate::theme::Palette::for_window(window);
        let label = match self.0.as_slice() {
            [(v, _)] => v.name().to_string(),
            items => crate::i18n::items(items.len()),
        };
        div().px_3().py_1p5().rounded(crate::theme::RADIUS).bg(p.card_bg).border_1().border_color(p.accent).text_sm().text_color(p.text).child(label)
    }
}

/// Copies the server's items into the local folder `dest` (a Status Center job): files and whole folders through
/// `leaf_vfs::copy`, names that exist asked once for the items themselves (a folder merged into takes the same answer for
/// what is in it); `after` gets what arrived.
pub fn download(cx: &mut App, items: Vec<(VPath, bool)>, dest: PathBuf, after: Option<Box<dyn FnOnce(Vec<PathBuf>, &mut App)>>) {
    if items.is_empty() {
        return;
    }
    let what = match items.as_slice() {
        [(v, _)] => v.name().to_string(),
        _ => crate::i18n::items(items.len()),
    };
    let title = format!("{} {what} → {}", t!("Downloading"), rf_core::history::display_name(&dest));
    let arrived: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let got = arrived.clone();
    let done: Option<crate::status_center::OnDone> = after.map(|after| -> crate::status_center::OnDone {
        Box::new(move |_, cx| {
            let v = std::mem::take(&mut *got.lock().unwrap_or_else(|e| e.into_inner()));
            after(v, cx)
        })
    });
    let note = crate::xfer_history::Note::new(crate::xfer_history::Kind::Download, what.clone(), items.first().map(|(v, _)| v.to_string()).unwrap_or_default(), dest.to_string_lossy().into_owned());
    let work = move |tr: Arc<leaf_sys::fileops::Tracker>| {
        let began = AtomicBool::new(false);
        let r = download_work(&tr, &items, &dest, &arrived, &began);
        // (not undone by Ctrl+Z, which must not reach past it to something older; a cancelled one may have done some)
        if began.load(Ordering::Relaxed) {
            crate::undo::more::push_final(t!("Download"));
        }
        r
    };
    let id = crate::status_center::start_with_id(cx, title, work, done);
    crate::status_center::set_pausable(cx, id);
    crate::status_center::set_transfer(cx, id, note);
}

fn download_work(tr: &leaf_sys::fileops::Tracker, items: &[(VPath, bool)], dest: &Path, arrived: &Mutex<Vec<PathBuf>>, began: &AtomicBool) -> anyhow::Result<bool> {
    use leaf_sys::fastcopy::{Conflict as Asked, Resolve};
    use leaf_vfs::copy::{Conflict, Copy, Progress};
    let cancelled = || tr.cancel.load(Ordering::Relaxed);
    let fs = leaf_vfs::fs_for(items[0].0.scheme()).map_err(anyhow_of)?;
    // the server's names of the items themselves are checked before any path is made from them: `D:evil.exe` or `C:` joined
    // to `dest` would replace it (Windows' join), `..` would leave it; a refused item is left out and named at the end
    let mut failed = Vec::new();
    let mut checked = Vec::new();
    let mut targets = Vec::new();
    for (v, is_dir) in items {
        match top_target(dest, v.name()) {
            Ok(t) => {
                checked.push((v.clone(), *is_dir));
                targets.push(t);
            }
            Err(why) => {
                log::warn!("download: an item's name is refused ({why})");
                failed.push(format!("{} ({})", v.name(), crate::i18n::td(why)));
            }
        }
    }
    let items = checked.as_slice();
    // the sizes first (folders walked), for the progress bar
    (tr.on_progress)(0, 0, Some(t!("Counting what is on the server").to_string()));
    let (mut total_files, mut total_bytes) = (0u64, 0u64);
    for (v, is_dir) in items {
        count(&*fs, v, *is_dir, &cancelled, &mut total_files, &mut total_bytes).map_err(anyhow_of)?;
        if cancelled() {
            return Ok(false);
        }
    }
    tr.bytes.set(0, total_bytes.max(1));
    // the disk must hold what the server says it sends, and the copy stops when what really arrives would not fit
    let free = leaf_sys::fileattr::free_space(dest);
    let room = if free == 0 { u64::MAX } else { free.saturating_sub(leaf_vfs::copy::KEEP_FREE) };
    let no_room = || anyhow::anyhow!(t!("There is not enough free space on this PC for this download"));
    if total_bytes > room {
        return Err(no_room());
    }
    let full = std::sync::atomic::AtomicBool::new(false);
    let stop = || cancelled() || full.load(Ordering::Relaxed);

    // names that are here already: asked once, for the items themselves
    let mut asked = Vec::new();
    let mut at = Vec::new();
    for ((v, is_dir), target) in items.iter().zip(&targets) {
        if let Ok(m) = std::fs::symlink_metadata(target) {
            let src = fs.stat(v).map_err(anyhow_of)?;
            at.push(asked.len());
            asked.push(Asked {
                src: PathBuf::from(v.to_string()),
                dst: target.clone(),
                src_dir: *is_dir,
                dst_dir: m.is_dir(),
                src_size: src.size,
                dst_size: m.len(),
                src_time: (src.modified_ms > 0).then(|| std::time::UNIX_EPOCH + std::time::Duration::from_millis(src.modified_ms as u64)),
                dst_time: m.modified().ok(),
            });
        } else {
            at.push(usize::MAX);
        }
    }
    let answers: Vec<Resolve> = if asked.is_empty() {
        Vec::new()
    } else {
        match tr.ask.as_ref() {
            Some(ask) => match ask(&asked) {
                Some(a) => a,
                None => return Ok(false),
            },
            None => vec![Resolve::KeepBoth; asked.len()],
        }
    };

    let (mut base_bytes, mut base_files) = (0u64, 0u64);
    let mut taken = std::collections::HashSet::new();
    let mut left_out = 0usize;
    for (i, (v, is_dir)) in items.iter().enumerate() {
        let answer = answers.get(at[i]).copied();
        if answer == Some(Resolve::Skip) {
            continue;
        }
        let mut target = targets[i].clone();
        if answer == Some(Resolve::KeepBoth) {
            let name = v.name();
            let (stem, ext) = match name.rfind('.') {
                Some(i) if i > 0 && !is_dir => (&name[..i], &name[i..]),
                _ => (name, ""),
            };
            target = leaf_sys::fileops::unique_name(dest, stem, ext);
            if target.parent() != Some(dest) {
                failed.push(format!("{} ({})", v.name(), t!("the name leads out of the folder")));
                continue;
            }
        }
        let inner = if answer == Some(Resolve::Replace) { Conflict::Replace } else { Conflict::KeepBoth };
        let mut on_conflict = |_: &VPath, _: &leaf_vfs::Meta| inner;
        let mut on_progress = |p: &Progress| {
            while tr.paused.load(Ordering::Relaxed) && !cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let got = base_bytes.saturating_add(p.bytes_done);
            if got > room {
                full.store(true, Ordering::Relaxed);
            }
            tr.bytes.set(got, total_bytes.max(1));
            let done = (base_files + p.files_done).min(u32::MAX as u64) as u32;
            let cur = (p.file_done == p.file_size || p.file_done <= 256 * 1024).then(|| p.file.name().to_string());
            (tr.on_progress)(total_files.max(1) as u32, done, cur);
        };
        // every file that arrives carries the download mark (SmartScreen, Office's Protected View)
        let from = format!("{}://{}/", v.scheme(), leaf_remote::known_hosts::host_name(v.host(), v.port().unwrap_or(default_port(v.scheme()))));
        let mut mark = |part: &VPath| {
            if let Err(e) = leaf_sys::fileinfo::mark_downloaded(&LocalFs::native(part), &from) {
                log::debug!("download: no download mark: {e}");
            }
        };
        let mut c = Copy::new(&*fs, &LocalFs, &stop, &mut on_progress, &mut on_conflict);
        // (Windows takes `a.txt` and `A.txt` for one file)
        c.taken = cfg!(windows).then_some(&mut taken);
        c.on_written = Some(&mut mark);
        began.store(true, Ordering::Relaxed);
        let r = c.run(v, &LocalFs::address(&target));
        match r {
            Err(FsError::Cancelled) if full.load(Ordering::Relaxed) => return Err(no_room()),
            Ok(rep) => {
                base_bytes = base_bytes.saturating_add(rep.bytes);
                base_files += rep.files;
                arrived.lock().unwrap_or_else(|e| e.into_inner()).push(target);
                left_out += rep.skipped.len();
                failed.extend(rep.refused.iter().map(|(_, name, why)| format!("{name} ({})", crate::i18n::td(why))));
            }
            Err(FsError::Cancelled) => return Ok(false),
            Err(e) if stops_the_job(&e) => return Err(anyhow::anyhow!("{}: {}", v.name(), crate::i18n::td(&e.to_string()))),
            Err(e) => failed.push(format!("{} ({})", v.name(), crate::i18n::td(&e.to_string()))),
        }
    }
    if !failed.is_empty() {
        return Err(anyhow::anyhow!(not_copied(&failed, !arrived.lock().unwrap_or_else(|e| e.into_inner()).is_empty())));
    }
    if left_out > 0 {
        return Err(anyhow::anyhow!("{} {left_out}", t!("Everything else arrived. Left out (links, or a file where a folder has the name):")));
    }
    Ok(true)
}

/// Where a downloaded item named `name` goes in `dest`: refused unless the name is a usable local name and the folder the
/// result lies in is `dest` itself (also compared after resolving both on the disk).
fn top_target(dest: &Path, name: &str) -> Result<PathBuf, &'static str> {
    let t = leaf_vfs::names::local_child(dest, name)?;
    let parent = t.parent().ok_or("no folder")?;
    match (std::fs::canonicalize(dest), std::fs::canonicalize(parent)) {
        (Ok(a), Ok(b)) if a == b => Ok(t),
        _ => Err("the name leads out of the folder"),
    }
}

/// Files and bytes under `v` (links are not followed, as the copy does not follow them).
/// Walks with its own stack (no recursion) and stops with an error below `copy::MAX_DEPTH` levels, as the copy does; names the
/// copy would refuse are not followed; the sums saturate (the sizes are the server's word).
fn count(fs: &dyn Fs, v: &VPath, is_dir: bool, cancelled: &dyn Fn() -> bool, files: &mut u64, bytes: &mut u64) -> Result<(), FsError> {
    if !is_dir {
        *files = files.saturating_add(1);
        *bytes = bytes.saturating_add(fs.stat(v)?.size);
        return Ok(());
    }
    let mut todo = vec![(v.clone(), 0usize)];
    while let Some((dir, depth)) = todo.pop() {
        if cancelled() {
            return Err(FsError::Cancelled);
        }
        if depth >= leaf_vfs::copy::MAX_DEPTH {
            return Err(leaf_vfs::copy::too_deep());
        }
        let mut children = Vec::new();
        fs.list(&dir, 1024, cancelled, &mut |b| children.extend(b))?;
        for e in children {
            if e.link {
                continue;
            }
            let Ok(child) = leaf_vfs::names::address_child(&dir, &e.name) else { continue };
            if e.is_dir() {
                todo.push((child, depth + 1));
            } else {
                *files = files.saturating_add(1);
                *bytes = bytes.saturating_add(e.size);
            }
        }
    }
    Ok(())
}

/// "Copy to...": asks for the local folder (the other pane's or Downloads to begin with), then downloads there.
pub fn copy_to_dialog(items: Vec<(VPath, bool)>, initial: Option<PathBuf>, window: &mut Window, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let start = initial.or_else(dirs::download_dir).map(|p| p.display().to_string()).unwrap_or_default();
    crate::prompt::show(
        t!("Copy to"),
        Some(t!("The folder the items are copied into: on this PC, or on a server as sftp://user@host/path.").to_string()),
        Some((start, t!("A folder on this PC").to_string())),
        vec![
            Button::new(t!("Copy"), Kind::Primary, move |text, _, cx| {
                let text = text.unwrap_or_default();
                // a folder on a server (typed as its address): copied there
                if let Some(Location::Remote(v)) = parse_typed(&text) {
                    if !writable(&v) {
                        return Err(t!("leaf cannot write to that place").to_string());
                    }
                    transfer(cx, items.clone(), v, false, None);
                    return Ok(());
                }
                let dir = PathBuf::from(rf_core::tilde::expand(text.trim().trim_matches('"')).into_owned());
                if !dir.is_absolute() || !dir.is_dir() {
                    return Err(t!("That is not a folder on this PC").to_string());
                }
                download(cx, items.clone(), dir, None);
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

// ------------------------------------------------------------------------------------------------ changes on a server

/// Uploads of one file at least this big offer "Verify on server" when they are done.
const VERIFY_MIN: u64 = 64 << 20;

/// Whether the place of `v` can be written to (uploads, new folders, renames, deletes). SFTP, FTP(S), WebDAV, SMB and NFS
/// only: the writes of other backends (rclone) have not been reviewed, so leaf does not offer them. An SMB server's list
/// of shares is no folder to write into.
pub fn writable(v: &VPath) -> bool {
    matches!(v.scheme(), "sftp" | "ftp" | "ftps" | "dav" | "davs" | "smb" | "nfs")
        && !(v.scheme() == "smb" && v.is_root())
        && leaf_vfs::fs_for(v.scheme()).is_ok_and(|f| f.caps().write)
}

/// A server's address as people read it in a title (`host:/path`, no user, never a secret: addresses carry none).
fn place_name(v: &VPath) -> String {
    format!("{}:{}", v.host(), v.path())
}

/// What the conflict dialog shows for an address (a local path as a path).
fn shown_path(v: &VPath) -> PathBuf {
    if v.scheme() == "file" { LocalFs::native(v) } else { PathBuf::from(v.to_string()) }
}

/// Something on this server (its root address) was changed by leaf: every open folder of it is read again, in all tabs and windows.
pub struct Touched(pub VPath);

impl gpui_kit::Global for Touched {}

pub fn touched(at: &VPath, cx: &mut App) {
    cx.set_global(Touched(at.root()));
}

/// [`touched`] when the work is over, whatever came of it.
pub fn touch_when_done(at: &VPath) -> Option<crate::status_center::OnDone> {
    let at = at.root();
    Some(Box::new(move |_, cx| touched(&at, cx)))
}

/// Refreshes `view` when the work is done (whatever came of it: a part may have arrived).
pub fn refresh_when_done(view: WeakEntity<crate::folder_view::FolderView>) -> crate::status_center::OnDone {
    Box::new(move |_, cx| {
        let here = view.read_with(cx, |v, _| if let Location::Remote(at) = v.location() { Some(at.clone()) } else { None });
        match here {
            Ok(Some(at)) => touched(&at, cx),
            _ => drop(view.update(cx, |v, cx| v.refresh(cx))),
        }
    })
}

/// After items on a server were renamed or removed: a search there patches their rows (it is not run again), a folder is read
/// again behind the list.
pub(crate) fn settled(view: &WeakEntity<crate::folder_view::FolderView>, changes: Vec<(VPath, Option<VPath>)>, cx: &mut App) {
    let at = view.update(cx, |v, cx| match v.location().clone() {
        Location::RemoteSearch { root, .. } => {
            v.remote_changed(changes, cx);
            Some(root)
        }
        Location::Remote(at) => Some(at),
        _ => None,
    });
    if let Ok(Some(at)) = at {
        touched(&at, cx);
    }
}

/// Local files and folders into the folder `dest` on a server (paste, a drop, Copy to other pane): a Status Center job.
pub fn upload(cx: &mut App, paths: Vec<PathBuf>, dest: VPath, after: Option<crate::status_center::OnDone>) {
    send(cx, paths, dest, false, after)
}

/// Local files and folders moved into `dest` on a server: what arrived whole goes to the Trash here afterwards.
pub fn upload_move(cx: &mut App, paths: Vec<PathBuf>, dest: VPath, after: Option<crate::status_center::OnDone>) {
    send(cx, paths, dest, true, after)
}

fn send(cx: &mut App, paths: Vec<PathBuf>, dest: VPath, mv: bool, after: Option<crate::status_center::OnDone>) {
    // a name that is not valid text (or, on Linux, has a `\` in it) has no address: said, not "not found"
    let (paths, unsent): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| p.to_str().is_some_and(|s| cfg!(windows) || !s.contains('\\')));
    if !unsent.is_empty() {
        let names: Vec<String> = unsent.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned()).collect();
        crate::status_center::start(cx, t!("Uploading").to_string(), move |_| {
            Err(anyhow::anyhow!("{} {}", t!("Not sent, because a server cannot take these names; rename them first:"), names.join(", ")))
        });
    }
    let items: Vec<(VPath, bool)> = paths.iter().map(|p| (LocalFs::address(p), std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))).collect();
    transfer(cx, items, dest, mv, after);
}

/// What a move leaves to the window once its job ended.
#[derive(Default)]
struct MoveOutcome {
    /// What changed on servers (`None`: gone from there), for the panes that show it.
    changes: Vec<(VPath, Option<VPath>)>,
    /// The names the items have in the target folder, to be selected there.
    arrived: Vec<String>,
    /// This PC's files and folders that arrived whole: to the Trash.
    trash: Vec<PathBuf>,
}

/// Copies or moves `items` into the folder `dest` through `leaf_vfs::copy` as a Status Center job: sizes counted first, pause
/// and cancel, names that are there asked once in the conflict dialog. A move within one server is a rename there where the
/// server can; any other move is copied, checked file by file, and only then removed (`leaf_remote::moves`); this PC's files
/// go to the Trash, as a delete here does. A copy within one SFTP server is done by the server (`leaf_remote::copy_on_server`) when
/// it can. An upload of one big file offers "Verify on server" when it is done.
pub fn transfer(cx: &mut App, items: Vec<(VPath, bool)>, dest: VPath, mv: bool, after: Option<crate::status_center::OnDone>) {
    if items.is_empty() {
        return;
    }
    let what = match items.as_slice() {
        [(v, _)] => v.name().to_string(),
        _ => crate::i18n::items(items.len()),
    };
    let verb = if mv {
        t!("Moving")
    } else if items[0].0.scheme() == "file" {
        t!("Uploading")
    } else {
        t!("Copying")
    };
    let title = format!("{verb} {what} → {}", place_name(&dest));
    let offer: Arc<Mutex<Option<(PathBuf, VPath)>>> = Arc::default();
    let check = offer.clone();
    let outcome: Arc<Mutex<MoveOutcome>> = Arc::default();
    let moved = outcome.clone();
    let into = dest.clone();
    let done: crate::status_center::OnDone = Box::new(move |ok, cx| {
        let outcome = std::mem::take(&mut *moved.lock().unwrap_or_else(|e| e.into_inner()));
        if !outcome.changes.is_empty() {
            crate::workspace::server_changed(cx, outcome.changes);
        }
        if !outcome.trash.is_empty() {
            // (leaf's own delete: a drive without a trash asks first)
            crate::status_center::delete(cx, outcome.trash, false);
        }
        if let Some(after) = after {
            after(ok, cx);
        }
        crate::workspace::select_on_server(cx, into, outcome.arrived);
        let verify = check.lock().unwrap_or_else(|e| e.into_inner()).take();
        if ok && let Some((local, remote)) = verify {
            offer_verify(local, remote, cx);
        }
    });
    let note = crate::xfer_history::Note::new(
        if mv { crate::xfer_history::Kind::Move } else if items[0].0.scheme() == "file" { crate::xfer_history::Kind::Upload } else { crate::xfer_history::Kind::Copy },
        what.clone(),
        items[0].0.to_string(),
        dest.to_string(),
    );
    let what_done = if mv { t!("Move to or from a server") } else if items[0].0.scheme() == "file" { t!("Upload to a server") } else { t!("Copy from or on a server") };
    let work = move |tr: Arc<leaf_sys::fileops::Tracker>| {
        let began = AtomicBool::new(false);
        let r = transfer_work(&tr, &items, &dest, mv, &offer, &outcome, &began);
        // nothing on a server is undone by Ctrl+Z, and it must not reach past this to something older; a cancelled one may
        // have done some
        if began.load(Ordering::Relaxed) {
            crate::undo::more::push_final(what_done);
        }
        r
    };
    let id = crate::status_center::start_with_id(cx, title, work, Some(done));
    crate::status_center::set_pausable(cx, id);
    crate::status_center::set_transfer(cx, id, note);
}

fn transfer_work(tr: &leaf_sys::fileops::Tracker, items: &[(VPath, bool)], dest: &VPath, mv: bool, offer: &Mutex<Option<(PathBuf, VPath)>>, outcome: &Mutex<MoveOutcome>, began: &AtomicBool) -> anyhow::Result<bool> {
    use leaf_sys::fastcopy::{Conflict as Asked, Resolve};
    use leaf_vfs::copy::{Conflict, Copy, Progress};
    let cancelled = || tr.cancel.load(Ordering::Relaxed);
    let from_fs = leaf_vfs::fs_for(items[0].0.scheme()).map_err(anyhow_of)?;
    let to_fs = leaf_vfs::fs_for(dest.scheme()).map_err(anyhow_of)?;
    let same_server = |v: &VPath| v.scheme() == dest.scheme() && v.authority() == dest.authority();
    if mv && items.iter().any(|(v, _)| leaf_remote::moves::whole_share(v)) {
        return Err(anyhow::anyhow!(t!("This is a whole share. leaf does not move, rename or delete a share; open it and choose what is inside.")));
    }
    // the items' own names, checked by the target's rules before they become part of it (the copy checks the names inside
    // folders); one it cannot take is left out and named at the end, the others go on
    let mut failed = Vec::new();
    let mut checked = Vec::new();
    let mut targets = Vec::new();
    for (v, is_dir) in items {
        let t = match leaf_vfs::names::target_child(dest, v.name()) {
            Ok(t) => t,
            Err(why) => {
                failed.push(format!("{} ({})", v.name(), crate::i18n::td(why)));
                continue;
            }
        };
        if same_server(v) && dest.starts_with(v) && *is_dir {
            return Err(anyhow::anyhow!("{}: {}", v.name(), t!("a folder cannot go into itself")));
        }
        checked.push((v.clone(), *is_dir));
        targets.push(t);
    }
    let items = checked.as_slice();
    let (mut total_files, mut total_bytes) = (0u64, 0u64);
    // each item's own count (a copy done by the server reports its bytes only)
    let mut each = Vec::new();
    if !mv {
        (tr.on_progress)(0, 0, Some(t!("Counting").to_string()));
        for (v, is_dir) in items {
            let before = (total_files, total_bytes);
            count(&*from_fs, v, *is_dir, &cancelled, &mut total_files, &mut total_bytes).map_err(anyhow_of)?;
            each.push((total_files - before.0, total_bytes - before.1));
            if cancelled() {
                return Ok(false);
            }
        }
        tr.bytes.set(0, total_bytes.max(1));
    }

    // names that are there already: asked once, for the items themselves (moving an item onto itself is no conflict)
    let mut asked = Vec::new();
    let mut at = Vec::new();
    for ((v, is_dir), target) in items.iter().zip(&targets) {
        match to_fs.stat(target) {
            Ok(m) if !(mv && target == v) => {
                let src = from_fs.stat(v).map_err(anyhow_of)?;
                at.push(asked.len());
                let time = |ms: i64| (ms > 0).then(|| std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms as u64));
                asked.push(Asked {
                    src: shown_path(v),
                    dst: shown_path(target),
                    src_dir: *is_dir,
                    dst_dir: m.is_dir(),
                    src_size: src.size,
                    dst_size: m.size,
                    src_time: time(src.modified_ms),
                    dst_time: time(m.modified_ms),
                });
            }
            Ok(_) | Err(FsError::NotFound) => at.push(usize::MAX),
            Err(e) if stops_the_job(&e) => return Err(anyhow_of(e)),
            // (a name the server does not even look up: the copy of this item meets the same error and it is named)
            Err(_) => at.push(usize::MAX),
        }
    }
    let answers: Vec<Resolve> = if asked.is_empty() {
        Vec::new()
    } else {
        match tr.ask.as_ref() {
            Some(ask) => match ask(&asked) {
                Some(a) => a,
                None => return Ok(false),
            },
            None => vec![Resolve::KeepBoth; asked.len()],
        }
    };

    let (mut base_bytes, mut base_files) = (0u64, 0u64);
    let mut left_out = 0usize;
    // what a move has to copy, check and remove (not one rename on one server)
    let mut by_copy = Vec::new();
    for (i, (v, is_dir)) in items.iter().enumerate() {
        if cancelled() {
            return Ok(false);
        }
        let answer = answers.get(at[i]).copied();
        if answer == Some(Resolve::Skip) || (mv && targets[i] == *v) {
            continue;
        }
        let target = if answer == Some(Resolve::KeepBoth) { free_name(&*to_fs, &targets[i], *is_dir).map_err(anyhow_of)? } else { targets[i].clone() };
        if mv {
            if same_server(v) {
                (tr.on_progress)(items.len() as u32, i as u32, Some(v.name().to_string()));
                match to_fs.rename(v, &target, answer == Some(Resolve::Replace)) {
                    Ok(()) => {
                        began.store(true, Ordering::Relaxed);
                        let mut out = outcome.lock().unwrap_or_else(|e| e.into_inner());
                        out.arrived.push(target.name().to_string());
                        out.changes.push((v.clone(), Some(target)));
                        continue;
                    }
                    // two shares of one server: copied, checked, removed. Never for a change of letter case, which a
                    // share that ignores case would take for the file itself.
                    Err(FsError::Unsupported) if !(v.parent() == target.parent() && v.name().to_lowercase() == target.name().to_lowercase()) => {}
                    Err(FsError::Exists) => return Err(anyhow::anyhow!("{}: {}", v.name(), t!("a folder of that name is there; it is not replaced"))),
                    Err(e) if stops_the_job(&e) => return Err(anyhow::anyhow!("{}: {}", v.name(), crate::i18n::td(&e.to_string()))),
                    Err(e) => {
                        failed.push(format!("{} ({})", v.name(), crate::i18n::td(&e.to_string())));
                        continue;
                    }
                }
            }
            by_copy.push(leaf_remote::moves::Item { from: v.clone(), to: target, replace: answer == Some(Resolve::Replace) });
            continue;
        }
        // within one SFTP server the server copies (H6); `Unsupported`: it cannot, so the bytes go through this PC as before
        if same_server(v) && matches!(v.scheme(), "sftp" | "dav" | "davs") {
            let (files, bytes) = each.get(i).copied().unwrap_or_default();
            let here = Some(format!("{} {}", t!("Copied on the server:"), v.name()));
            (tr.on_progress)(total_files.max(1) as u32, base_files.min(u32::MAX as u64) as u32, here);
            let mut on_progress = |n: u64| tr.bytes.set(base_bytes.saturating_add(n.min(bytes)), total_bytes.max(1));
            let paused = || tr.paused.load(Ordering::Relaxed);
            began.store(true, Ordering::Relaxed);
            match leaf_remote::copy_on_server(v, &target, answer == Some(Resolve::Replace), &cancelled, &paused, &mut on_progress) {
                Ok(()) => {
                    outcome.lock().unwrap_or_else(|e| e.into_inner()).arrived.push(target.name().to_string());
                    base_bytes = base_bytes.saturating_add(bytes);
                    base_files += files;
                    tr.bytes.set(base_bytes, total_bytes.max(1));
                    continue;
                }
                Err(FsError::Unsupported) => {}
                Err(FsError::Cancelled) => return Ok(false),
                Err(e) if stops_the_job(&e) => return Err(anyhow::anyhow!("{}: {}", v.name(), crate::i18n::td(&e.to_string()))),
                Err(e) => {
                    failed.push(format!("{} ({})", v.name(), crate::i18n::td(&e.to_string())));
                    continue;
                }
            }
        }
        let inner = if answer == Some(Resolve::Replace) { Conflict::Replace } else { Conflict::KeepBoth };
        let mut on_conflict = |_: &VPath, _: &leaf_vfs::Meta| inner;
        let mut on_progress = |p: &Progress| {
            while tr.paused.load(Ordering::Relaxed) && !cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            tr.bytes.set(base_bytes.saturating_add(p.bytes_done), total_bytes.max(1));
            let done = (base_files + p.files_done).min(u32::MAX as u64) as u32;
            let cur = (p.file_done == p.file_size || p.file_done <= 256 * 1024).then(|| p.file.name().to_string());
            (tr.on_progress)(total_files.max(1) as u32, done, cur);
        };
        began.store(true, Ordering::Relaxed);
        let r = Copy::new(&*from_fs, &*to_fs, &cancelled, &mut on_progress, &mut on_conflict).run(v, &target);
        match r {
            Ok(rep) => {
                base_bytes = base_bytes.saturating_add(rep.bytes);
                base_files += rep.files;
                left_out += rep.skipped.len();
                failed.extend(rep.refused.iter().map(|(_, name, why)| format!("{name} ({})", crate::i18n::td(why))));
                outcome.lock().unwrap_or_else(|e| e.into_inner()).arrived.push(target.name().to_string());
                if items.len() == 1 && !is_dir && v.scheme() == "file" && dest.scheme() == "sftp" && rep.bytes >= VERIFY_MIN {
                    *offer.lock().unwrap_or_else(|e| e.into_inner()) = Some((LocalFs::native(v), target.clone()));
                }
            }
            Err(FsError::Cancelled) => return Ok(false),
            Err(e) if stops_the_job(&e) => return Err(anyhow::anyhow!("{}: {}", v.name(), crate::i18n::td(&e.to_string()))),
            Err(e) => failed.push(format!("{} ({})", v.name(), crate::i18n::td(&e.to_string()))),
        }
    }
    if !by_copy.is_empty() {
        began.store(true, Ordering::Relaxed);
        outcome.lock().unwrap_or_else(|e| e.into_inner()).arrived.extend(by_copy.iter().map(|m| m.to.name().to_string()));
        let moved = move_by_copy(tr, &*from_fs, &*to_fs, &by_copy, items, outcome);
        if failed.is_empty() {
            return moved;
        }
        match moved {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) => return Err(anyhow::anyhow!("{e}\n{}", not_copied(&failed, true))),
        }
    }
    if !failed.is_empty() {
        let arrived = !outcome.lock().unwrap_or_else(|e| e.into_inner()).arrived.is_empty();
        return Err(anyhow::anyhow!(not_copied(&failed, arrived)));
    }
    if left_out > 0 {
        return Err(anyhow::anyhow!("{} {left_out}", t!("Everything else arrived. Left out (links, or a file where a folder has the name):")));
    }
    Ok(true)
}

/// An error that ends the whole job: every further item would meet it too.
fn stops_the_job(e: &FsError) -> bool {
    matches!(e, FsError::Cancelled | FsError::Offline(_) | FsError::Auth(_))
}

/// The line of a job that left items behind: the first five, each with why.
fn not_copied(failed: &[String], others_arrived: bool) -> String {
    let lead = if others_arrived { t!("Everything else arrived. Not copied:") } else { t!("Not copied:") };
    let more = if failed.len() > 5 { ", ..." } else { "" };
    format!("{lead} {}{more}", failed[..failed.len().min(5)].join(", "))
}

/// The part of a move that is a copy, a check and a removal. `items`: the job's own items, for the count and the kinds.
fn move_by_copy(
    tr: &leaf_sys::fileops::Tracker,
    from_fs: &dyn Fs,
    to_fs: &dyn Fs,
    moves: &[leaf_remote::moves::Item],
    items: &[(VPath, bool)],
    outcome: &Mutex<MoveOutcome>,
) -> anyhow::Result<bool> {
    let cancelled = || tr.cancel.load(Ordering::Relaxed);
    let (mut files, mut bytes) = (0u64, 0u64);
    (tr.on_progress)(0, 0, Some(t!("Counting").to_string()));
    for m in moves {
        let is_dir = items.iter().any(|(v, d)| *d && *v == m.from);
        // (only for the bar: what cannot be counted is found again, and named, by the move itself)
        let _ = count(from_fs, &m.from, is_dir, &cancelled, &mut files, &mut bytes);
    }
    let local = moves[0].from.scheme() == "file";
    let down = moves[0].to.scheme() == "file";
    let mut last = String::new();
    let mut done_files = 0u32;
    let mut progress = |file: &VPath, done: u64| {
        while tr.paused.load(Ordering::Relaxed) && !cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        tr.bytes.set(done, bytes.max(1));
        if file.path() != last {
            done_files += u32::from(!last.is_empty());
            last = file.path().to_string();
            (tr.on_progress)(files.max(1).min(u32::MAX as u64) as u32, done_files, Some(file.name().to_string()));
        }
    };
    let from = &moves[0].from;
    let mark = format!("{}://{}/", from.scheme(), leaf_remote::known_hosts::host_name(from.host(), from.port().unwrap_or(default_port(from.scheme()))));
    let mut on_written = |part: &VPath| {
        if down && let Err(e) = leaf_sys::fileinfo::mark_downloaded(&LocalFs::native(part), &mark) {
            log::debug!("move: no download mark: {e}");
        }
    };
    let moved = leaf_remote::moves::Move { from_fs, to_fs, remove: !local, cancelled: &cancelled, progress: &mut progress, on_written: &mut on_written }.run(moves);
    {
        let mut out = outcome.lock().unwrap_or_else(|e| e.into_inner());
        if local {
            out.trash = moved.done.iter().map(LocalFs::native).collect();
        } else {
            out.changes.extend(moved.done.iter().map(|v| (v.clone(), None)));
        }
        // the panes of a target on a server read it again
        out.changes.extend(moves.iter().filter(|_| !down).map(|m| (m.to.clone(), Some(m.to.clone()))));
    }
    if !moved.kept.is_empty() {
        let named: Vec<String> = moved.kept.iter().take(5).map(|(v, why)| format!("{} ({})", v.name(), crate::i18n::td(why))).collect();
        let more = if moved.kept.len() > named.len() { ", ..." } else { "" };
        return Err(anyhow::anyhow!("{} {}: {}{more}", t!("Not everything was moved. These stay where they were:"), moved.kept.len(), named.join(", ")));
    }
    Ok(!moved.cancelled)
}

/// `name (2).ext`, `name (3).ext`... the first name not taken in the folder of `to` (a folder's name keeps its dots).
fn free_name(fs: &dyn Fs, to: &VPath, is_dir: bool) -> Result<VPath, FsError> {
    let parent = to.parent().ok_or(FsError::Denied)?;
    let name = to.name();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && !is_dir => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2..10_000 {
        let cand = parent.join(&format!("{stem} ({n}){ext}"));
        match fs.stat(&cand) {
            Err(FsError::NotFound) => return Ok(cand),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
    }
    Err(FsError::Exists)
}

/// After a big upload: the user may have the server compute the file's SHA-256 (`remote_sum`) and compare it with this PC's.
fn offer_verify(local: PathBuf, remote: VPath, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let Some(w) = crate::workspace::main_windows(cx).first().copied() else { return };
    let _ = w.update(cx, |_, window, cx| {
        let msg = format!("{}\n\n{}", remote.name(), t!("The upload is done. The server can compute the file's SHA-256 and leaf compares it with the file on this PC; nothing is sent again."));
        crate::prompt::show(
            t!("Verify on server?"),
            Some(msg),
            None,
            vec![
                Button::new(t!("Verify on server"), Kind::Primary, move |_, _, cx| {
                    verify(local.clone(), remote.clone(), cx);
                    Ok(())
                }),
                Button::new(t!("Not now"), Kind::Normal, |_, _, _| Ok(())),
            ],
            window,
            cx,
        );
    });
}

fn verify(local: PathBuf, remote: VPath, cx: &mut App) {
    let title = format!("{} {}", t!("Verifying on the server:"), remote.name());
    crate::status_center::start(cx, title, move |tr| {
        use sha2::Digest as _;
        use std::io::Read as _;
        let cancelled = || tr.cancel.load(Ordering::Relaxed);
        (tr.on_progress)(0, 0, Some(t!("The server computes its sum").to_string()));
        let theirs = leaf_remote::remote_sum(&remote, leaf_remote::checksum::Algo::Sha256, &cancelled);
        let mut f = std::fs::File::open(&local)?;
        let total = f.metadata()?.len();
        let mut h = sha2::Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut done = 0u64;
        loop {
            if cancelled() {
                return Ok(false);
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            done += n as u64;
            tr.bytes.set(done, total.max(1));
        }
        let ours: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let theirs = match theirs {
            Ok(t) => t,
            Err(FsError::Cancelled) => return Ok(false),
            Err(e) => return Err(anyhow_of(e)),
        };
        if theirs.eq_ignore_ascii_case(&ours) {
            log::info!("remote: {} verified on the server", remote.name());
            Ok(true)
        } else {
            Err(anyhow::anyhow!(t!("The copy on the server is NOT the same as the file on this PC (SHA-256 differs). Upload it again.")))
        }
    });
}

/// Makes a new folder (or an empty text file) in `dir` on a server under the first free name and returns that name; the list
/// then has the rename box on it, as locally. Nothing that is there is replaced. Blocks: a worker thread.
pub(crate) fn make_new(dir: &VPath, folder: bool) -> Result<String, String> {
    let fs = leaf_vfs::fs_for(dir.scheme()).map_err(|e| crate::i18n::td(&e.to_string()))?;
    let (stem, ext) = if folder { (t!("New folder"), "") } else { (t!("New text document"), ".txt") };
    for n in 1..1000 {
        let name = if n == 1 { format!("{stem}{ext}") } else { format!("{stem} ({n}){ext}") };
        let to = leaf_vfs::names::address_child(dir, &name).map_err(|why| why.to_string())?;
        // (asked first: not every server says "exists" when a folder is made over one)
        match fs.stat(&to) {
            Ok(_) => continue,
            Err(FsError::NotFound) => {}
            Err(FsError::Denied) => return Err(format!("{} ({})", t!("the server does not let you create anything in this folder"), dir.host())),
            Err(e) => return Err(crate::i18n::td(&e.to_string())),
        }
        let made = if folder { fs.mkdir(&to) } else { fs.open_write(&to, leaf_vfs::WriteOpts::CREATE_NEW).and_then(|w| w.finish()) };
        match made {
            Ok(()) => {
                crate::undo::push(crate::undo::UndoOp::RemoteCreated { path: to, folder });
                return Ok(name);
            }
            Err(FsError::Exists) => continue,
            Err(FsError::Denied) => return Err(format!("{} ({})", t!("the server does not let you create anything in this folder"), dir.host())),
            Err(e) => return Err(crate::i18n::td(&e.to_string())),
        }
    }
    Err(t!("An item with this name already exists. Try another name.").to_string())
}

/// "Duplicate" on a server: a copy of each item beside it (by the server itself where it can), then the copies selected.
pub fn duplicate(cx: &mut App, items: Vec<(VPath, bool)>, view: WeakEntity<crate::folder_view::FolderView>) {
    let items: Vec<(VPath, bool)> = items.into_iter().filter(|(v, _)| !leaf_remote::moves::whole_share(v)).collect();
    let what = match items.as_slice() {
        [] => return,
        [(v, _)] => v.name().to_string(),
        _ => crate::i18n::items(items.len()),
    };
    let made: Arc<Mutex<Vec<String>>> = Arc::default();
    let names = made.clone();
    let done: crate::status_center::OnDone = Box::new(move |_, cx| {
        let names = std::mem::take(&mut *names.lock().unwrap_or_else(|e| e.into_inner()));
        let _ = view.update(cx, |v, cx| {
            if matches!(v.location(), Location::Remote(_)) {
                v.select_when_listed(names, cx);
            }
        });
    });
    crate::status_center::start_with(
        cx,
        format!("{} {what}", t!("Copying")),
        move |tr| {
            let cancelled = || tr.cancel.load(Ordering::Relaxed);
            let paused = || tr.paused.load(Ordering::Relaxed);
            for (v, is_dir) in &items {
                let fs = leaf_vfs::fs_for(v.scheme()).map_err(anyhow_of)?;
                let to = free_name(&*fs, v, *is_dir).map_err(anyhow_of)?;
                (tr.on_progress)(0, 0, Some(v.name().to_string()));
                let mut r = leaf_remote::copy_on_server(v, &to, false, &cancelled, &paused, &mut |_| {});
                if r == Err(FsError::Unsupported) {
                    let mut progress = |p: &leaf_vfs::copy::Progress| tr.bytes.set(p.bytes_done, p.bytes_done.max(1));
                    let mut conflict = |_: &VPath, _: &leaf_vfs::Meta| leaf_vfs::copy::Conflict::Cancel;
                    r = leaf_vfs::copy::Copy::new(&*fs, &*fs, &cancelled, &mut progress, &mut conflict).run(v, &to).map(|_| ());
                }
                match r {
                    Ok(()) => made.lock().unwrap_or_else(|e| e.into_inner()).push(to.name().to_string()),
                    Err(FsError::Cancelled) => return Ok(false),
                    Err(e) => return Err(anyhow::anyhow!("{}: {}", v.name(), crate::i18n::td(&e.to_string()))),
                }
            }
            crate::undo::more::push_final(t!("Duplicate on a server"));
            Ok(true)
        },
        Some(done),
    );
}

/// Renames `from` to `name` in the same folder on a server (never over something that is there).
pub fn rename(cx: &mut App, from: VPath, name: String, view: WeakEntity<crate::folder_view::FolderView>) {
    if leaf_remote::moves::whole_share(&from) {
        refuse_share(cx);
        return;
    }
    let Ok(to) = leaf_vfs::names::address_child(&from.parent().unwrap_or_else(|| from.root()), &name) else {
        crate::status_center::start(cx, format!("{} {}", t!("Rename"), from.name()), |_| Err(anyhow::anyhow!(t!("This name cannot be used"))));
        return;
    };
    let title = format!("{} {} → {name}", t!("Renaming"), from.name());
    let change = vec![(from.clone(), Some(to.clone()))];
    let done: crate::status_center::OnDone = Box::new(move |ok, cx| settled(&view, if ok { change } else { Vec::new() }, cx));
    crate::status_center::start_with(
        cx,
        title,
        move |_| {
            let fs = leaf_vfs::fs_for(from.scheme()).map_err(anyhow_of)?;
            match fs.rename(&from, &to, false) {
                Ok(()) => {
                    crate::undo::push(crate::undo::UndoOp::RemoteRenamed { from: from.clone(), to: to.clone() });
                    Ok(true)
                }
                Err(FsError::Exists) => Err(anyhow::anyhow!(t!("An item with this name already exists. Try another name."))),
                Err(e) => Err(anyhow_of(e)),
            }
        },
        Some(done),
    );
}

/// Says that a whole share is never moved, renamed or deleted.
pub(crate) fn refuse_share(cx: &mut App) {
    in_some_window(cx, |window, cx| {
        crate::prompt::notice(t!("A whole share"), t!("This is a whole share. leaf does not move, rename or delete a share; open it and choose what is inside.").to_string(), window, cx)
    });
}

/// Whether deletes on servers of this scheme can go into leaf's trash there (SMB: leaf's own client, Linux; on Windows a
/// share is an ordinary folder of the system's).
pub fn has_server_trash(scheme: &str) -> bool {
    matches!(scheme, "sftp" | "ftp" | "ftps" | "dav" | "davs") || (cfg!(unix) && scheme == "smb")
}

/// Whether deletes on the server of `v` go into leaf's trash there (B7): SFTP, FTP, WebDAV and SMB hosts, unless the saved host has it
/// turned off (`trash=off`).
fn trash_on(v: &VPath, cx: &mut App) -> bool {
    has_server_trash(v.scheme()) && !crate::hosts_ui::all(cx).iter().any(|h| h.no_trash && h.is_server_of(v))
}

/// Deletes items on a server. Into leaf's trash on that server (`.leaf-trash` in the login folder; Ctrl+Z puts them back)
/// unless `permanent` (Shift+Delete) or the host has it turned off; asked first as leaf asks (Settings → "Confirm before
/// deleting"), with "Delete permanently" offered in the question. A permanent delete is always asked when confirming is on:
/// it cannot be undone. Folders go with everything in them; a link is unlinked, what it points to is left alone.
pub fn delete(items: Vec<(VPath, bool)>, permanent: bool, view: WeakEntity<crate::folder_view::FolderView>, window: &mut Window, cx: &mut App) {
    if items.is_empty() {
        return;
    }
    if items.iter().any(|(v, _)| leaf_remote::moves::whole_share(v)) {
        crate::prompt::notice(t!("A whole share"), t!("This is a whole share. leaf does not move, rename or delete a share; open it and choose what is inside.").to_string(), window, cx);
        return;
    }
    let to_trash = !permanent && trash_on(&items[0].0, cx);
    let ask = asks_first(cx.global::<crate::settings::Settings>().confirm_delete, to_trash);
    if to_trash {
        if !ask {
            trash_now(items, view, cx);
            return;
        }
        let what = match items.as_slice() {
            [(v, _)] => format!("\"{}\"", v.name()),
            _ => crate::i18n::items(items.len()),
        };
        let kept = if items[0].0.scheme() == "smb" {
            t!("Moves to leaf's trash on this server (.leaf-trash at the top of the share). Ctrl+Z puts it back; \"Empty server trash\" on the host's menu deletes it for good.")
        } else {
            t!("Moves to leaf's trash on this server (.leaf-trash in the folder you log in to). Ctrl+Z puts it back; \"Empty server trash\" on the host's menu deletes it for good.")
        };
        let msg = format!("{what} ({})\n\n{kept}", items[0].0.host());
        let (a, b) = ((items.clone(), view.clone()), (items, view));
        crate::prompt::show(
            t!("Move to the server's trash?"),
            Some(msg),
            None,
            vec![
                crate::prompt::Button::new(t!("Move to trash"), crate::prompt::Kind::Primary, move |_, _, cx| {
                    trash_now(a.0.clone(), a.1.clone(), cx);
                    Ok(())
                }),
                crate::prompt::Button::new(t!("Delete permanently"), crate::prompt::Kind::Danger, move |_, _, cx| {
                    delete_now(b.0.clone(), b.1.clone(), cx);
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
        return;
    }
    if !ask {
        delete_now(items, view, cx);
        return;
    }
    ask_permanent(items, None, view, window, cx);
}

/// Whether a delete on a server asks first. A final one (Shift+Delete, or the server's trash is off) always does, whatever the
/// setting says: nothing brings it back. A move into the server's trash asks only when every delete does.
fn asks_first(pref: crate::settings::DeletePref, to_trash: bool) -> bool {
    !to_trash || pref == crate::settings::DeletePref::Always
}

/// "Delete permanently?" for `items` on a server; `why`: the reason they did not go into leaf's trash.
fn ask_permanent(items: Vec<(VPath, bool)>, why: Option<String>, view: WeakEntity<crate::folder_view::FolderView>, window: &mut Window, cx: &mut App) {
    let what = match items.as_slice() {
        [(v, _)] => format!("\"{}\"", v.name()),
        _ => crate::i18n::items(items.len()),
    };
    if let Some(why) = why {
        let msg = format!(
            "{what} {}\n{}\n\n{}",
            t!("could not be moved into leaf's trash on this server:"),
            crate::i18n::td(&why),
            t!("Delete it permanently instead? This cannot be undone. Folders are deleted with everything in them.")
        );
        crate::prompt::show(
            t!("Delete permanently?"),
            Some(msg),
            None,
            vec![
                crate::prompt::Button::new(t!("Delete permanently"), crate::prompt::Kind::Danger, move |_, _, cx| {
                    delete_now(items.clone(), view.clone(), cx);
                    Ok(())
                }),
                // Cancel is the default: Enter never deletes for good what was meant for the trash
                crate::prompt::Button::new(t!("Cancel"), crate::prompt::Kind::Primary, |_, _, _| Ok(())),
            ],
            window,
            cx,
        );
        return;
    }
    let msg = format!(
        "{what} {} {}\n\n{}",
        t!("will be deleted on"),
        items[0].0.host(),
        t!("This cannot be undone. Folders are deleted with everything in them.")
    );
    crate::prompt::show(
        t!("Delete permanently?"),
        Some(msg),
        None,
        vec![
            crate::prompt::Button::new(t!("Delete"), crate::prompt::Kind::Danger, move |_, _, cx| {
                delete_now(items.clone(), view.clone(), cx);
                Ok(())
            }),
            crate::prompt::Button::cancel(),
        ],
        window,
        cx,
    );
}

fn delete_now(items: Vec<(VPath, bool)>, view: WeakEntity<crate::folder_view::FolderView>, cx: &mut App) {
    let what = match items.as_slice() {
        [(v, _)] => v.name().to_string(),
        _ => crate::i18n::items(items.len()),
    };
    let title = format!("{} {what} ({})", t!("Deleting"), items[0].0.host());
    let gone: Arc<Mutex<Vec<(VPath, Option<VPath>)>>> = Arc::default();
    let went = gone.clone();
    let serial = expect_gone(&view, &items, cx);
    let done: crate::status_center::OnDone = Box::new(move |ok, cx| {
        let changes = std::mem::take(&mut *gone.lock().unwrap_or_else(|e| e.into_inner()));
        let _ = view.update(cx, |v, _| v.delete_ended(serial, ok));
        settled(&view, changes, cx);
    });
    crate::status_center::start_with(
        cx,
        title,
        move |tr| {
            let fs = leaf_vfs::fs_for(items[0].0.scheme()).map_err(anyhow_of)?;
            // (whether anything was started: a folder that fails part way has lost some of what was in it)
            let mut began = false;
            let mut all = || {
                for (i, (v, _)) in items.iter().enumerate() {
                    if tr.cancel.load(Ordering::Relaxed) {
                        return Ok(false);
                    }
                    (tr.on_progress)(items.len() as u32, i as u32, Some(v.name().to_string()));
                    began = true;
                    match leaf_remote::trash::delete_for_good(&*fs, v) {
                        Ok(()) => went.lock().unwrap_or_else(|e| e.into_inner()).push((v.clone(), None)),
                        Err(e) => return Err(anyhow::anyhow!("{}: {}", v.name(), crate::i18n::td(&e.to_string()))),
                    }
                }
                Ok(true)
            };
            let r = all();
            // (nothing brings it back: Ctrl+Z must not reach past this to something older)
            if began {
                crate::undo::more::push_final(t!("Delete on a server"));
            }
            r
        },
        Some(done),
    );
}

// ------------------------------------------------------------------------------------------------ leaf's trash on a server (B7)

/// In a window of the app (the active one, else the first).
fn in_some_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
    crate::ask_window::front(cx, f);
}

/// Tells the list which items are being deleted, so that it selects the next row. Deferred: the list itself may be asking.
fn expect_gone(view: &WeakEntity<crate::folder_view::FolderView>, items: &[(VPath, bool)], cx: &mut App) -> u64 {
    use crate::folder_view::after_delete::{Gone, next_serial};
    let serial = next_serial();
    let (view, gone) = (view.clone(), items.iter().map(|(v, _)| Gone::Server(v.clone())).collect());
    cx.defer(move |cx| {
        let _ = view.update(cx, |v, _| v.expect_deleted(serial, gone));
    });
    serial
}

/// Moves `items` into leaf's trash on their server as a Status Center job; what went is one undo step (Ctrl+Z). Items the
/// server would not move there are asked about afterwards ("Delete permanently?"), never deleted without that answer.
fn trash_now(items: Vec<(VPath, bool)>, view: WeakEntity<crate::folder_view::FolderView>, cx: &mut App) {
    use leaf_remote::trash::{self, TrashError, Trashed};
    let what = match items.as_slice() {
        [(v, _)] => v.name().to_string(),
        _ => crate::i18n::items(items.len()),
    };
    let title = format!("{} {what} ({})", t!("Moving to the server's trash:"), items[0].0.host());
    // (what went, under which login folder; what stayed, with the server's reason)
    type Outcome = (Option<VPath>, Vec<Trashed>, Vec<(VPath, bool)>, Option<String>);
    let out: Arc<Mutex<Outcome>> = Arc::new(Mutex::new((None, Vec::new(), Vec::new(), None)));
    let work_out = out.clone();
    let serial = expect_gone(&view, &items, cx);
    let done: crate::status_center::OnDone = Box::new(move |ok, cx| {
        let (home, moved, left, why) = std::mem::take(&mut *out.lock().unwrap_or_else(|e| e.into_inner()));
        let gone: Vec<(VPath, Option<VPath>)> = moved.iter().map(|t| (t.original.clone(), None)).collect();
        if let Some(home) = home
            && !moved.is_empty()
        {
            crate::undo::push(crate::undo::UndoOp::RemoteTrashed { home, items: moved });
        }
        // (items left behind are asked about next, and `delete_now` waits for them anew)
        let _ = view.update(cx, |v, _| v.delete_ended(serial, ok && left.is_empty()));
        settled(&view, gone, cx);
        if !left.is_empty() {
            in_some_window(cx, |window, cx| ask_permanent(left, why, view, window, cx));
        }
    });
    crate::status_center::start_with(
        cx,
        title,
        move |tr| {
            let fs = leaf_vfs::fs_for(items[0].0.scheme()).map_err(anyhow_of)?;
            let home = leaf_remote::home(&items[0].0).map_err(anyhow_of)?;
            let stamp = trash::stamp_now();
            let mut o = work_out.lock().unwrap_or_else(|e| e.into_inner());
            o.0 = Some(home.clone());
            for (i, (v, is_dir)) in items.iter().enumerate() {
                if tr.cancel.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                (tr.on_progress)(items.len() as u32, i as u32, Some(v.name().to_string()));
                match trash::move_to_trash(&*fs, &home, v, &stamp) {
                    Ok(in_trash) => o.1.push(Trashed { original: v.clone(), in_trash }),
                    Err(TrashError::Fs(FsError::NotFound)) => {}
                    Err(TrashError::CannotMove(why)) => {
                        o.2.push((v.clone(), *is_dir));
                        o.3.get_or_insert(why);
                    }
                    Err(TrashError::Fs(e)) => return Err(anyhow::anyhow!("{}: {}", v.name(), crate::i18n::td(&e.to_string()))),
                }
            }
            Ok(true)
        },
        Some(done),
    );
}

/// Ctrl+Z of a delete into a server's trash: every item back where it was (never over something that took its place).
pub(crate) fn undo_trashed(home: VPath, items: Vec<leaf_remote::trash::Trashed>, turn: crate::undo::Held, cx: &mut App) {
    let title = format!("{} {}", t!("Restoring from the server's trash:"), crate::i18n::items(items.len()));
    let done = touch_when_done(&home);
    let work = move |_| {
        use crate::undo::UndoOp::RemoteTrashed;
        let _turn = turn;
        let fs = match leaf_vfs::fs_for(home.scheme()) {
            Ok(fs) => fs,
            Err(e) => {
                crate::undo::keep_step(true, RemoteTrashed { home, items });
                return Err(anyhow_of(e));
            }
        };
        let (mut failed, mut back, mut stayed) = (Vec::new(), Vec::new(), Vec::new());
        for t in items.iter().rev() {
            match leaf_remote::trash::restore(&*fs, &home, t) {
                Ok(()) => back.push(t.clone()),
                Err(e) => {
                    failed.push(format!("{}: {}", t.original.name(), crate::i18n::td(&e.to_string())));
                    if e != FsError::NotFound {
                        stayed.push(t.clone());
                    }
                }
            }
        }
        back.reverse();
        stayed.reverse();
        // Redo takes back only what came out; what did not is still undoable
        if !back.is_empty() {
            crate::undo::keep_step(false, RemoteTrashed { home: home.clone(), items: back });
        }
        if !stayed.is_empty() {
            crate::undo::keep_step(true, RemoteTrashed { home, items: stayed });
        }
        anyhow::ensure!(failed.is_empty(), "{}", failed.join("; "));
        Ok(true)
    };
    crate::status_center::start_with(cx, title, work, done);
}

/// Ctrl+Y of it: the same items into the same places of the trash again.
pub(crate) fn redo_trashed(home: VPath, items: Vec<leaf_remote::trash::Trashed>, turn: crate::undo::Held, cx: &mut App) {
    let title = format!("{} {}", t!("Moving to the server's trash:"), crate::i18n::items(items.len()));
    let done = touch_when_done(&home);
    let work = move |_| {
        use crate::undo::UndoOp::RemoteTrashed;
        let _turn = turn;
        let fs = match leaf_vfs::fs_for(home.scheme()) {
            Ok(fs) => fs,
            Err(e) => {
                crate::undo::keep_step(false, RemoteTrashed { home, items });
                return Err(anyhow_of(e));
            }
        };
        let root = leaf_remote::trash::root(&home);
        let mut moved = Vec::new();
        let mut r = Ok(true);
        for t in &items {
            // the delete's folder in the trash: the first name below `.leaf-trash`
            let stamp = t.in_trash.path().strip_prefix(root.path()).and_then(|r| r.trim_start_matches('/').split('/').next()).unwrap_or_default().to_string();
            match leaf_remote::trash::move_to_trash(&*fs, &home, &t.original, &stamp) {
                Ok(in_trash) => moved.push(leaf_remote::trash::Trashed { original: t.original.clone(), in_trash }),
                Err(e) => {
                    r = Err(match e {
                        leaf_remote::trash::TrashError::CannotMove(why) => anyhow::anyhow!("{}: {}", t.original.name(), crate::i18n::td(&why)),
                        leaf_remote::trash::TrashError::Fs(e) => anyhow::anyhow!("{}: {}", t.original.name(), crate::i18n::td(&e.to_string())),
                    });
                    break;
                }
            }
        }
        let stayed: Vec<_> = items.into_iter().skip(moved.len()).collect();
        if !stayed.is_empty() {
            crate::undo::keep_step(false, RemoteTrashed { home: home.clone(), items: stayed });
        }
        if !moved.is_empty() {
            crate::undo::keep_step(true, RemoteTrashed { home, items: moved });
        }
        r
    };
    crate::status_center::start_with(cx, title, work, done);
}

/// "Empty server trash" on a host's menu: counts what is in leaf's trash on that server (connecting when needed), asks with
/// the count and size, then deletes it for good. Nothing outside the trash folder is touched.
pub fn empty_trash(v: VPath, cx: &mut App) {
    let host = v.host().to_string();
    let probe = v.clone();
    let work = cx.background_executor().spawn(async move {
        let fs = leaf_vfs::fs_for(probe.scheme())?;
        // (SMB keeps a trash in every share: all of them are looked at)
        let homes = if probe.scheme() == "smb" { leaf_remote::trash::share_homes(&*fs, &probe, &|| false)? } else { vec![leaf_remote::home(&probe)?] };
        leaf_remote::trash::held(&*fs, &homes, &|| false)
    });
    cx.spawn(async move |cx| {
        let r = work.await;
        cx.update(|cx| {
            in_some_window(cx, move |window, cx| match r {
                Err(e) => crate::prompt::notice(t!("Empty server trash"), format!("{host}: {}", crate::i18n::td(&e.to_string())), window, cx),
                Ok(held) if held.is_empty() => crate::prompt::notice(t!("Empty server trash"), format!("{} {host}.", t!("leaf's trash is empty on")), window, cx),
                Ok(held) => {
                    let n = held.iter().fold(0u64, |a, (_, n, _)| a.saturating_add(*n));
                    let bytes = held.iter().fold(0u64, |a, (_, _, b)| a.saturating_add(*b));
                    let shares = if held[0].0.scheme() == "smb" {
                        format!("\n{} {}", t!("In the shares:"), held.iter().map(|(h, _, _)| h.name()).collect::<Vec<_>>().join(", "))
                    } else {
                        String::new()
                    };
                    let msg = format!(
                        "{} {host}: {} ({}){shares}\n\n{}",
                        t!("leaf's trash on"),
                        crate::i18n::items(n as usize),
                        rf_core::format::size(bytes),
                        t!("Everything in it is deleted for good. This cannot be undone.")
                    );
                    crate::prompt::show(
                        t!("Empty server trash?"),
                        Some(msg),
                        None,
                        vec![
                            crate::prompt::Button::new(t!("Empty"), crate::prompt::Kind::Danger, move |_, _, cx| {
                                let held = held.clone();
                                let title = format!("{} ({})", t!("Emptying the server's trash"), held[0].0.host());
                                crate::status_center::start(cx, title, move |tr| {
                                    for (home, _, _) in &held {
                                        let fs = leaf_vfs::fs_for(home.scheme()).map_err(anyhow_of)?;
                                        leaf_remote::trash::empty(&*fs, home, &|| tr.cancel.load(Ordering::Relaxed)).map_err(anyhow_of)?;
                                    }
                                    Ok(true)
                                });
                                Ok(())
                            }),
                            crate::prompt::Button::new(t!("Cancel"), crate::prompt::Kind::Primary, |_, _, _| Ok(())),
                        ],
                        window,
                        cx,
                    );
                }
            });
        });
    })
    .detach();
}

// ------------------------------------------------------------------------------------------------ editing a file on a server

/// A file on a server open for editing: its cache copy is watched, every save goes back (H10).
struct Editing {
    remote: VPath,
    /// What the server had when it was fetched or last saved (shared with the save that runs).
    fetched: Arc<Mutex<leaf_remote::edit::Fetched>>,
    /// The local copy's (size, time) last sent or fetched: the watcher sends nothing for a change that is not one.
    stamp: Arc<Mutex<Option<(u64, std::time::SystemTime)>>>,
    /// One save at a time per file.
    saving: Arc<Mutex<()>>,
    _watch: leaf_sys::watch::DirWatch,
}

static EDITS: Mutex<Vec<(PathBuf, Editing)>> = Mutex::new(Vec::new());
static EDIT_TX: Mutex<Option<mpsc::UnboundedSender<PathBuf>>> = Mutex::new(None);

/// The editing copy of a server's file: `<cache>/edit/<hash>/<name>`, writable (the open-only copies are read-only).
fn edit_path(v: &VPath) -> PathBuf {
    let open = cache_path(v);
    let hash = open.parent().and_then(|p| p.file_name()).map(|n| n.to_os_string()).unwrap_or_default();
    cache_root().join("edit").join(hash).join(leaf_vfs::names::safe_local_name(v.name()))
}

fn local_stamp(p: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// Starts the loop that turns the watchers' news into saves (on the UI thread), once.
fn edit_channel(cx: &mut App) -> mpsc::UnboundedSender<PathBuf> {
    let mut g = EDIT_TX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tx) = g.as_ref() {
        return tx.clone();
    }
    let (tx, mut rx) = mpsc::unbounded::<PathBuf>();
    cx.spawn(async move |cx| {
        while let Some(local) = rx.next().await {
            cx.update(|cx| save_edit(local, false, cx));
        }
    })
    .detach();
    *g = Some(tx.clone());
    tx
}

/// "Edit" on a file on a server: fetched into the cache (as a writable copy), opened in the program files of its type open
/// with, and watched: each save there is uploaded, unless the server's file changed meanwhile.
pub fn edit_file(cx: &mut App, v: VPath, size: u64) {
    let name = v.name().to_string();
    if size > OPEN_MAX {
        crate::status_center::start(cx, format!("{} {name}", t!("Editing from the server:")), |_| {
            Err(anyhow::anyhow!(t!("This file is too big to edit straight from the server (over 512 MB).")))
        });
        return;
    }
    let local = edit_path(&v);
    // already open for editing: the same copy again, fetched anew when the server's file is no longer the one it was
    let open_already = EDITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(l, e)| *l == local && e.remote == v)
        .map(|(_, e)| (e.fetched.clone(), e.stamp.clone(), e.saving.clone()));
    if let Some((fetched, stamp, saving)) = open_already {
        reopen_edit(cx, v, local, fetched, stamp, saving);
        return;
    }
    let tx = edit_channel(cx);
    let aside: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let done = tell_set_aside(aside.clone());
    crate::status_center::start_with(cx, format!("{} {name}", t!("Editing from the server:")), move |tr| {
        let cancel = tr.cancel.clone();
        let mut progress = |d: u64, total: u64| {
            tr.bytes.set(d, total);
            (tr.on_progress)(total.max(1) as u32, d.min(u32::MAX as u64) as u32, None);
        };
        let fs = leaf_vfs::fs_for(v.scheme()).map_err(anyhow_of)?;
        make_cache_dir(&local).map_err(anyhow_of)?;
        // a copy left from an earlier run: the server's version as it is, or an unsent edit that is moved aside first (never
        // overwritten)
        let server = fs.stat(&v).map_err(anyhow_of)?;
        let leftover = leaf_remote::edit::set_aside_unsent(&local, &server)?;
        let meta = if leftover == leaf_remote::edit::Leftover::Same {
            server
        } else {
            if let leaf_remote::edit::Leftover::SetAside(p) = leftover {
                log::info!("remote: an unsent editing copy was moved aside");
                *aside.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
            }
            match leaf_vfs::copy::fetch_file(&*fs, &v, &local, OPEN_MAX, None, &|| cancel.load(Ordering::Relaxed), &mut progress) {
                Ok(m) => m,
                Err(FsError::Cancelled) => return Ok(false),
                Err(e) => return Err(anyhow_of(e)),
            }
        };
        let stamp = Arc::new(Mutex::new(local_stamp(&local)));
        let watch = watch_edit(&local, stamp.clone(), tx.clone())?;
        let e = Editing { remote: v.clone(), fetched: Arc::new(Mutex::new(leaf_remote::edit::Fetched::of(&meta))), stamp, saving: Arc::default(), _watch: watch };
        {
            let mut edits = EDITS.lock().unwrap_or_else(|e| e.into_inner());
            edits.retain(|(l, _)| *l != local);
            edits.push((local.clone(), e));
        }
        leaf_sys::openrules::open(&local)?;
        Ok(true)
    }, Some(done));
}

// ------------------------------------------------------------------------------------------------ the Open / Save window

/// What stands where the Open / Save window is to go or to save.
#[cfg(unix)]
pub(crate) enum Stands {
    Folder(VPath),
    File(VPath, leaf_remote::edit::Fetched),
    Free,
    NoFolder,
}

/// Looks at a place on a server, through links. Blocks: a worker thread.
#[cfg(unix)]
pub(crate) fn look_at(v: &VPath) -> Result<Stands, String> {
    let fs = leaf_vfs::fs_for(v.scheme()).map_err(message)?;
    match fs.stat(v) {
        Ok(_) => {
            let (to, dir, _) = crate::folder_view::follow_link(v)?;
            if dir {
                return Ok(Stands::Folder(to));
            }
            let m = fs.stat(&to).map_err(message)?;
            Ok(Stands::File(to, leaf_remote::edit::Fetched::of(&m)))
        }
        Err(FsError::NotFound) => match v.parent().map(|p| crate::folder_view::follow_link(&p)) {
            Some(Ok((_, true, _))) => Ok(Stands::Free),
            _ => Ok(Stands::NoFolder),
        },
        Err(e) => Err(message(e)),
    }
}

/// Read-only copies on this PC of files on a server, for a program that opens them. `progress`: bytes so far of this file, of how
/// many. Blocks: a worker thread.
#[cfg(unix)]
pub(crate) fn copies(files: &[VPath], cancelled: &dyn Fn() -> bool, progress: &dyn Fn(u64, u64)) -> Result<Vec<PathBuf>, String> {
    files
        .iter()
        .map(|v| {
            let (at, dir, size) = crate::folder_view::follow_link(v)?;
            if dir {
                return Err(t!("This is a folder on the server.").to_string());
            }
            if size > OPEN_MAX {
                return Err(t!("This file is too big to open straight from the server (over 512 MB): copy it to this PC first.").to_string());
            }
            fetch(&at, OPEN_MAX, cancelled, &mut |d, all| progress(d, all)).map_err(message)
        })
        .collect()
}

/// A new, empty folder of its own for a file a program is to write and leaf then uploads as `to`. On the disk, not in the temp
/// folder: a file that could not be sent is still there after a restart.
#[cfg(unix)]
pub(crate) fn save_slot(to: &VPath) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    static N: AtomicU64 = AtomicU64::new(0);
    let root = crate::settings::local_data_dir().ok_or_else(|| std::io::Error::other("no data folder"))?.join("server-saves");
    drop_sent(&root, std::time::Duration::from_secs(7 * 24 * 3600));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let dir = root.join(format!("{now}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    Ok(dir.join(leaf_vfs::names::safe_local_name(to.name())))
}

/// Beside a slot's folder: its file is on the server.
#[cfg(unix)]
fn sent_mark(dir: &Path) -> PathBuf {
    dir.with_extension("sent")
}

/// Removes the slots whose file went to the server at least `age` ago and was not written since. Any other one is kept.
#[cfg(unix)]
fn drop_sent(root: &Path, age: std::time::Duration) {
    for dir in std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let mark = sent_mark(&dir);
        let Ok(sent) = std::fs::metadata(&mark).and_then(|m| m.modified()) else { continue };
        let untouched = slot_state(&dir.join("x")).0.iter().all(|(_, _, t)| *t <= sent);
        if untouched && sent.elapsed().is_ok_and(|e| e >= age) && std::fs::remove_dir_all(&dir).is_ok() {
            let _ = std::fs::remove_file(&mark);
        }
    }
}

/// The files in the folder of `local`, with size and time; and whether one of them is a download that still runs.
#[cfg(unix)]
fn slot_state(local: &Path) -> (Vec<(std::ffi::OsString, u64, std::time::SystemTime)>, bool) {
    let mut v: Vec<_> = local
        .parent()
        .and_then(|d| std::fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let e = e.ok()?;
            let m = e.metadata().ok()?;
            Some((e.file_name(), m.len(), m.modified().ok()?))
        })
        .collect();
    v.sort();
    let part = v.iter().any(|(n, ..)| {
        let n = n.to_string_lossy().to_ascii_lowercase();
        [".part", ".crdownload", ".download", ".opdownload"].iter().any(|e| n.ends_with(e))
    });
    (v, part)
}

/// Whether a program has `p` open for writing (as far as this user may look).
#[cfg(unix)]
fn being_written(p: &Path) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else { return false };
    procs.flatten().filter(|e| e.file_name().as_encoded_bytes().iter().all(u8::is_ascii_digit)).any(|e| {
        std::fs::read_dir(e.path().join("fd")).into_iter().flatten().flatten().any(|fd| {
            std::fs::read_link(fd.path()).is_ok_and(|to| to == p)
                && std::fs::read_to_string(e.path().join("fdinfo").join(fd.file_name()))
                    .ok()
                    .and_then(|s| s.lines().find_map(|l| u32::from_str_radix(l.strip_prefix("flags:")?.trim(), 8).ok()))
                    // (O_WRONLY or O_RDWR)
                    .is_some_and(|f| f & 3 != 0)
        })
    })
}

/// How long the wait goes on while the program has written nothing at all.
#[cfg(unix)]
const NOTHING_CAME: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Waits until the program is done writing `local`: it is there, nobody has it open for writing, no download runs beside it, and the
/// folder has held still for a moment (longer for an empty file: that is often only a place held). `false`: nothing ever came.
#[cfg(unix)]
fn wait_written(local: &Path, nothing_came: std::time::Duration, cancelled: &dyn Fn() -> bool) -> Result<bool, FsError> {
    use std::time::{Duration, Instant};
    let began = Instant::now();
    let (mut last, mut since) = (slot_state(local), Instant::now());
    loop {
        if cancelled() {
            return Err(FsError::Cancelled);
        }
        std::thread::sleep(Duration::from_millis(250));
        let now = slot_state(local);
        if now != last {
            (last, since) = (now, Instant::now());
            continue;
        }
        if last.0.is_empty() && began.elapsed() > nothing_came {
            return Ok(false);
        }
        let Some(size) = local.file_name().and_then(|n| last.0.iter().find(|f| f.0 == n)).map(|f| f.1) else { continue };
        let still = if size == 0 { Duration::from_secs(60) } else { Duration::from_millis(900) };
        if !last.1 && since.elapsed() >= still && !being_written(local) {
            return Ok(true);
        }
    }
}

/// A program was told to save as `local` (a [`save_slot`]): once it has written the file, it goes to the server as `to`, over the
/// version `had` the user agreed to replace, or as a new file. As long as leaf runs, further saves of `local` go there too.
#[cfg(unix)]
pub(crate) fn send_when_written(local: PathBuf, to: VPath, had: Option<leaf_remote::edit::Fetched>, cx: &mut App) {
    let tx = edit_channel(cx);
    let title = format!("{} {}", t!("Saving to the server:"), to.name());
    let why: Arc<Mutex<Option<String>>> = Arc::default();
    let (why_w, kept, name, place) = (why.clone(), local.clone(), to.name().to_string(), to.parent());
    let done: crate::status_center::OnDone = Box::new(move |ok, cx| {
        if ok && let Some(dir) = &place {
            touched(dir, cx);
        }
        // the program believes the file is saved: a failure must be seen, with no leaf window open too
        let Some(why) = why.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        let text = format!("{name}: {why}\n{} {}", t!("The file is kept here:"), kept.display());
        std::thread::spawn(move || leaf_sys::tray::notify(t!("Not saved to the server"), &text));
    });
    crate::status_center::start_with(
        cx,
        title,
        move |tr| {
            let cancelled = || tr.cancel.load(Ordering::Relaxed);
            let forget = || {
                if let Some(d) = local.parent() {
                    let _ = std::fs::remove_dir_all(d);
                }
            };
            let sent = (|| {
                if !wait_written(&local, NOTHING_CAME, &cancelled)? {
                    return Ok(false);
                }
                let stamp = Arc::new(Mutex::new(local_stamp(&local)));
                let after = match &had {
                    Some(had) => leaf_remote::edit::save_back(&to, &local, had, true, &cancelled).map_err(|e| match e {
                        leaf_remote::edit::SaveError::Fs(e) => e,
                        e => FsError::Other(e.to_string()),
                    })?,
                    None => leaf_remote::edit::save_new(&to, &local, &cancelled)?,
                };
                // (only the version that was sent makes the slot one to clear away)
                if local_stamp(&local) == *stamp.lock().unwrap_or_else(|e| e.into_inner())
                    && let Some(d) = local.parent()
                {
                    let _ = std::fs::write(sent_mark(d), b"");
                }
                match watch_edit(&local, stamp.clone(), tx.clone()) {
                    Ok(watch) => {
                        let e = Editing { remote: to.clone(), fetched: Arc::new(Mutex::new(after)), stamp: stamp.clone(), saving: Arc::default(), _watch: watch };
                        EDITS.lock().unwrap_or_else(|e| e.into_inner()).push((local.clone(), e));
                        // (saved again while the first version was on its way)
                        if local_stamp(&local) != *stamp.lock().unwrap_or_else(|e| e.into_inner()) {
                            let _ = tx.unbounded_send(local.clone());
                        }
                    }
                    Err(e) => log::warn!("remote: later saves of {} are not seen: {e:#}", local.display()),
                }
                Ok(true)
            })();
            match sent {
                Ok(true) => Ok(true),
                Ok(false) => {
                    forget();
                    Ok(false)
                }
                Err(FsError::Cancelled) => Ok(false),
                Err(e) => {
                    let e = anyhow_of(e);
                    *why_w.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{e:#}"));
                    Err(anyhow::anyhow!("{e:#}\n{} {}", t!("The file is kept here:"), local.display()))
                }
            }
        },
        Some(done),
    );
}

/// Watches the editing copy `local`: a save that differs from `stamp` is sent to `tx`.
fn watch_edit(local: &Path, stamp: Arc<Mutex<Option<(u64, std::time::SystemTime)>>>, tx: mpsc::UnboundedSender<PathBuf>) -> anyhow::Result<leaf_sys::watch::DirWatch> {
    let dir = local.parent().ok_or_else(|| anyhow::anyhow!("no folder"))?;
    let local = local.to_path_buf();
    let file = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    leaf_sys::watch::watch_dir_changes(dir, std::time::Duration::from_millis(500), move |c| {
        if !c.rescan && !c.names.iter().any(|n| *n == file) {
            return;
        }
        // (editors save in steps; only a copy that is there and differs from the last one counts)
        let now = local_stamp(&local);
        if now.is_some() && now != *stamp.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = tx.unbounded_send(local.clone());
        }
    })
}

/// Says where an unsent editing copy went, when the job moved one aside.
fn tell_set_aside(aside: Arc<Mutex<Option<PathBuf>>>) -> crate::status_center::OnDone {
    Box::new(move |_, cx| {
        let Some(p) = aside.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        if let Some(w) = crate::workspace::main_windows(cx).first().copied() {
            let msg = format!("{}\n\n{}", t!("An editing copy from before was never sent to the server. It is kept here:"), p.display());
            let _ = w.update(cx, |_, window, cx| crate::prompt::notice(t!("Unsent edit kept"), msg, window, cx));
        }
    })
}

/// "Edit" again on a file that is open for editing (see `leaf_remote::edit::refresh`). No save runs meanwhile.
fn reopen_edit(
    cx: &mut App,
    v: VPath,
    local: PathBuf,
    fetched: Arc<Mutex<leaf_remote::edit::Fetched>>,
    stamp: Arc<Mutex<Option<(u64, std::time::SystemTime)>>>,
    saving: Arc<Mutex<()>>,
) {
    let aside: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let done = tell_set_aside(aside.clone());
    let title = format!("{} {}", t!("Editing from the server:"), v.name());
    crate::status_center::start_with(
        cx,
        title,
        move |tr| {
            let _one = saving.lock().unwrap_or_else(|e| e.into_inner());
            let cancelled = || tr.cancel.load(Ordering::Relaxed);
            let mut progress = |d: u64, total: u64| {
                tr.bytes.set(d, total);
                (tr.on_progress)(total.max(1) as u32, d.min(u32::MAX as u64) as u32, None);
            };
            let before = *fetched.lock().unwrap_or_else(|e| e.into_inner());
            // (asked once the new version is there: the editor is still open and may save while it downloads)
            let unsent = || local_stamp(&local) != *stamp.lock().unwrap_or_else(|e| e.into_inner());
            let r = leaf_vfs::fs_for(v.scheme()).and_then(|fs| leaf_remote::edit::refresh(&*fs, &v, &local, &before, &unsent, OPEN_MAX, &cancelled, &mut progress));
            let r = match r {
                Ok(r) => r,
                Err(FsError::Cancelled) => return Ok(false),
                Err(e) => {
                    // (the server cannot be asked: the copy as it is, and why it may be old)
                    if local.exists()
                        && let Err(e) = leaf_sys::openrules::open(&local)
                    {
                        log::warn!("edit {}: {e}", local.display());
                    }
                    return Err(anyhow_of(e));
                }
            };
            *aside.lock().unwrap_or_else(|e| e.into_inner()) = r.aside;
            if let Some(now) = r.fetched {
                *fetched.lock().unwrap_or_else(|e| e.into_inner()) = now;
                *stamp.lock().unwrap_or_else(|e| e.into_inner()) = local_stamp(&local);
            }
            leaf_sys::openrules::open(&local)?;
            Ok(true)
        },
        Some(done),
    );
}

/// From now on the editing copy `local` is the server's file `to` (the user saved theirs as that copy): further saves go
/// there, so none is refused for ever against the file someone else changed.
fn follow_copy(local: &Path, to: VPath, meta: &leaf_vfs::Meta, sent: Option<(u64, std::time::SystemTime)>) -> bool {
    let mut edits = EDITS.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, e)) = edits.iter_mut().find(|(l, _)| l == local) else { return false };
    e.remote = to;
    *e.fetched.lock().unwrap_or_else(|e| e.into_inner()) = leaf_remote::edit::Fetched::of(meta);
    *e.stamp.lock().unwrap_or_else(|e| e.into_inner()) = sent;
    true
}

/// The editing copy `local` was saved: uploaded over the server's file (the old version kept as `name.leaf-bak`), or, when
/// the server's file changed since it was fetched, refused with the choice of saving it as a copy on the server. Sent only
/// once the copy has stopped changing (an editor saves in steps); an empty copy over a non-empty file is asked about first.
fn save_edit(local: PathBuf, allow_empty: bool, cx: &mut App) {
    #[derive(Clone, Copy, PartialEq)]
    enum Then {
        Nothing,
        OfferCopy,
        AskEmpty,
    }
    let found = EDITS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(l, _)| *l == local).map(|(_, e)| (e.remote.clone(), e.fetched.clone(), e.stamp.clone(), e.saving.clone()));
    let Some((remote, fetched, stamp, saving)) = found else { return };
    let then: Arc<Mutex<Then>> = Arc::new(Mutex::new(Then::Nothing));
    let next = then.clone();
    let (r2, l2) = (remote.clone(), local.clone());
    let done: crate::status_center::OnDone = Box::new(move |_, cx| match *next.lock().unwrap_or_else(|e| e.into_inner()) {
        Then::OfferCopy => offer_copy(r2, l2, cx),
        Then::AskEmpty => ask_empty(r2, l2, cx),
        Then::Nothing => {}
    });
    let again = EDIT_TX.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let title = format!("{} {}", t!("Saving to the server:"), remote.name());
    crate::status_center::start_with(
        cx,
        title,
        move |tr| {
            let _one = saving.lock().unwrap_or_else(|e| e.into_inner());
            let cancelled = || tr.cancel.load(Ordering::Relaxed);
            // the copy must hold still for 300 ms (at most ~10 s of waiting; a later change comes as its own save)
            let mut now = local_stamp(&local);
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_millis(300));
                if cancelled() {
                    return Ok(false);
                }
                let later = local_stamp(&local);
                if later == now {
                    break;
                }
                now = later;
            }
            if now.is_none() || now == *stamp.lock().unwrap_or_else(|e| e.into_inner()) {
                // (gone for now, or a save that came in while the one before ran: already sent)
                return Ok(true);
            }
            let before = *fetched.lock().unwrap_or_else(|e| e.into_inner());
            match leaf_remote::edit::save_back(&remote, &local, &before, allow_empty, &cancelled) {
                Ok(after) => {
                    *fetched.lock().unwrap_or_else(|e| e.into_inner()) = after;
                    *stamp.lock().unwrap_or_else(|e| e.into_inner()) = now;
                    // changed while it was being sent: the newer version goes too
                    if local_stamp(&local) != now
                        && let Some(tx) = again.as_ref()
                    {
                        let _ = tx.unbounded_send(local.clone());
                    }
                    Ok(true)
                }
                Err(leaf_remote::edit::SaveError::Changed(_)) => {
                    *then.lock().unwrap_or_else(|e| e.into_inner()) = Then::OfferCopy;
                    Err(anyhow::anyhow!(t!("The file on the server changed since you opened it. Your version was not uploaded; nothing there was overwritten.")))
                }
                Err(leaf_remote::edit::SaveError::WouldEmpty) => {
                    *then.lock().unwrap_or_else(|e| e.into_inner()) = Then::AskEmpty;
                    Err(anyhow::anyhow!(t!("The edited copy is empty; it was not uploaded over the file on the server.")))
                }
                Err(leaf_remote::edit::SaveError::Fs(FsError::Cancelled)) => Ok(false),
                Err(leaf_remote::edit::SaveError::Fs(e)) => Err(anyhow_of(e)),
            }
        },
        Some(done),
    );
}

/// The edited copy is empty and the server's file is not: uploaded only when the user says so.
fn ask_empty(remote: VPath, local: PathBuf, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let Some(w) = crate::workspace::main_windows(cx).first().copied() else { return };
    let _ = w.update(cx, |_, window, cx| {
        let msg = format!("{}\n\n{}", remote.name(), t!("The edited copy is now empty. Upload it, emptying the file on the server? (The server's version is kept as the .leaf-bak backup.)"));
        crate::prompt::show(
            t!("Upload an empty file?"),
            Some(msg),
            None,
            vec![
                Button::new(t!("Upload empty file"), Kind::Danger, move |_, _, cx| {
                    save_edit(local.clone(), true, cx);
                    Ok(())
                }),
                Button::cancel(),
            ],
            window,
            cx,
        );
    });
}

/// The server's file changed under an edit: say so, and offer to put this version beside it under a new name.
fn offer_copy(remote: VPath, local: PathBuf, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let Some(w) = crate::workspace::main_windows(cx).first().copied() else { return };
    let current = remote.clone();
    let _ = w.update(cx, |_, window, cx| {
        let msg = format!(
            "{}\n\n{}",
            remote.name(),
            t!("Someone or something changed this file on the server after you opened it. leaf did not upload your version, so their change is kept. You can save yours next to it under a new name (your next saves go there), or open the current version (yours is kept on this PC).")
        );
        crate::prompt::show(
            t!("The file changed on the server"),
            Some(msg),
            None,
            vec![
                Button::new(t!("Save as copy on server"), Kind::Primary, move |_, _, cx| {
                    let (remote, local) = (remote.clone(), local.clone());
                    // the copy's name, and whether the edit goes on with it
                    let said: Arc<Mutex<Option<(String, bool)>>> = Arc::default();
                    // no save of this edit runs until it is switched
                    let saving = EDITS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(l, _)| *l == local).map(|(_, e)| e.saving.clone()).unwrap_or_default();
                    let again = EDIT_TX.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let say = said.clone();
                    let done: crate::status_center::OnDone = Box::new(move |_, cx| {
                        let Some((name, switched)) = say.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
                        if let Some(w) = crate::workspace::main_windows(cx).first().copied() {
                            let what = if switched {
                                t!("Your version is on the server under this name. Further saves of the file you are editing go there.")
                            } else {
                                t!("Your version is on the server under this name. The new file could not be read, so your next save is checked against the old one again.")
                            };
                            let msg = format!("{name}\n\n{what}");
                            let _ = w.update(cx, |_, window, cx| crate::prompt::notice(t!("Saved as a copy"), msg, window, cx));
                        }
                    });
                    let title = format!("{} {}", t!("Saving a copy on the server:"), remote.name());
                    crate::status_center::start_with(
                        cx,
                        title,
                        move |tr| {
                            let _one = saving.lock().unwrap_or_else(|e| e.into_inner());
                            let sent = local_stamp(&local);
                            match leaf_remote::edit::save_as_copy(&remote, &local, &|| tr.cancel.load(Ordering::Relaxed)) {
                                Ok(to) => {
                                    log::info!("remote: the edit was saved as {}", to.name());
                                    let name = to.name().to_string();
                                    // (unread: the edit stays on the old file, and the next save offers a copy again)
                                    let switched = leaf_vfs::fs_for(to.scheme()).and_then(|fs| fs.stat(&to)).is_ok_and(|m| follow_copy(&local, to, &m, sent));
                                    *said.lock().unwrap_or_else(|e| e.into_inner()) = Some((name, switched));
                                    // saved in the editor while the copy went up: that goes to the copy now
                                    if switched
                                        && local_stamp(&local) != sent
                                        && let Some(tx) = again.as_ref()
                                    {
                                        let _ = tx.unbounded_send(local.clone());
                                    }
                                    Ok(true)
                                }
                                Err(FsError::Cancelled) => Ok(false),
                                Err(e) => Err(anyhow_of(e)),
                            }
                        },
                        Some(done),
                    );
                    Ok(())
                }),
                Button::new(t!("Open the current version"), Kind::Normal, move |_, _, cx| {
                    edit_file(cx, current.clone(), 0);
                    Ok(())
                }),
                Button::cancel(),
            ],
            window,
            cx,
        );
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use rf_core::Location;

    use super::{TailStep, asks_first, not_copied, same_session, tail_step, tell_read_only, upgrade_address_path};

    /// "Disconnect" ends the follows read over the session it closes, and no others.
    #[test]
    fn disconnect_picks_the_follows_of_its_server() {
        let p = |s: &str| super::VPath::parse(s).unwrap();
        let same = |a: &str, b: &str| same_session(&p(a), &p(b));
        assert!(same("sftp://Box/", "sftp://me@box:22/var/log/a.log"));
        assert!(same("ftp://box/", "ftps://box/a.log"));
        assert!(same("smb://nas/", "smb://me@NAS/share/a.log"));
        assert!(!same("sftp://box/", "sftp://box:2022/a.log"));
        assert!(!same("sftp://box/", "sftp://other/a.log"));
        assert!(!same("sftp://box/", "ftp://box/a.log"));
        assert!(!same("dav://box/", "davs://box/a.log"));
    }

    #[test]
    fn what_a_job_left_behind_is_named_with_the_reason() {
        let failed: Vec<String> = (1..=7).map(|n| format!("f{n} (why)")).collect();
        assert_eq!(not_copied(&failed[..1], true), "Everything else arrived. Not copied: f1 (why)");
        assert_eq!(not_copied(&failed, false), "Not copied: f1 (why), f2 (why), f3 (why), f4 (why), f5 (why), ...");
    }

    #[test]
    fn a_delete_into_the_servers_trash_asks_only_when_every_delete_asks() {
        use crate::settings::DeletePref::{Always, Never, PermanentOnly};
        assert!(asks_first(Always, true) && !asks_first(PermanentOnly, true) && !asks_first(Never, true));
        // a final delete on a server always asks
        assert!([Always, PermanentOnly, Never].into_iter().all(|p| asks_first(p, false)));
    }

    #[test]
    fn the_read_only_copy_is_said_once_for_a_server_and_only_when_it_opened() {
        let v = |a: &str| leaf_vfs::VPath::parse(a).unwrap();
        let mut told = Vec::new();
        assert!(!tell_read_only(&mut told, &v("sftp://nas.local/a.txt"), false));
        assert!(tell_read_only(&mut told, &v("sftp://nas.local/a.txt"), true));
        assert!(!tell_read_only(&mut told, &v("sftp://nas.local/dir/b.txt"), true));
        assert!(tell_read_only(&mut told, &v("ftp://nas.local/a.txt"), true));
    }

    #[test]
    fn a_followed_file_that_was_emptied_or_replaced_starts_over() {
        let fs = leaf_vfs::MemFs::new();
        let v = leaf_vfs::VPath::parse("mem://tail/app.log").unwrap();
        let dir = std::env::temp_dir().join(format!("leaf-test-tail-{}", std::process::id()));
        let local = dir.join("app.log");
        let mut seen = None;
        let mut look = |data: &str, time: i64| {
            fs.put_file(&v, data.as_bytes().to_vec(), time);
            let step = tail_step(&fs, &v, &local, &mut seen).unwrap();
            (step, std::fs::read_to_string(&local).unwrap())
        };
        assert_eq!(look("one\n", 1), (TailStep::Restarted, "one\n".into()));
        assert_eq!(look("one\n", 1), (TailStep::Same, "one\n".into()));
        assert_eq!(look("one\ntwo\n", 2), (TailStep::Appended, "one\ntwo\n".into()));
        assert_eq!(look("", 3), (TailStep::Restarted, "".into()));
        assert_eq!(look("three\n", 4), (TailStep::Appended, "three\n".into()));
        // another file under the name, longer than what was read
        assert_eq!(look("a new log, longer\n", 5), (TailStep::Restarted, "a new log, longer\n".into()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_file_is_sent_only_when_it_is_whole() {
        use std::time::{Duration, Instant};
        let root = std::env::temp_dir().join(format!("leaf-slot-{}", std::process::id()));
        let dir = root.join("1");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.bin");
        // a browser: a place held, the download beside it, then the name
        let (f2, d2) = (file.clone(), dir.clone());
        let t = std::thread::spawn(move || {
            std::fs::write(&f2, b"").unwrap();
            std::fs::write(d2.join("a.bin.part"), b"half").unwrap();
            std::thread::sleep(Duration::from_millis(1800));
            std::fs::rename(d2.join("a.bin.part"), &f2).unwrap();
            // and a program that keeps the file open while it thinks
            let open = std::fs::OpenOptions::new().append(true).open(&f2).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            drop(open);
            Instant::now()
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(super::wait_written(&file, Duration::from_secs(60), &|| false), Ok(true));
        assert!(t.is_finished(), "not before the program closed it");
        assert_eq!(std::fs::read(&file).unwrap(), b"half");
        assert!(super::wait_written(&file, Duration::from_secs(60), &|| true).is_err(), "cancelled");
        // sent: cleared away later, unless it was written again
        super::drop_sent(&root, Duration::ZERO);
        assert!(file.exists(), "never sent");
        std::fs::write(super::sent_mark(&dir), b"").unwrap();
        super::drop_sent(&root, Duration::from_secs(60));
        assert!(file.exists(), "too soon");
        super::drop_sent(&root, Duration::ZERO);
        assert!(!dir.exists() && !super::sent_mark(&dir).exists());
        // nothing was ever written
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(super::wait_written(&file, Duration::from_millis(300), &|| false), Ok(false));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn old_ftp_path_with_a_password_upgrades_without_it() {
        leaf_remote::register(leaf_remote::Config::for_user(None), Arc::new(leaf_remote::NoPrompter));
        let old = Location::Path(PathBuf::from("ftp://alice:s3cret@example.com/pub/x"));
        let Location::Remote(v) = upgrade_address_path(old) else { panic!("not upgraded") };
        assert_eq!(v.to_string(), "ftp://alice@example.com/pub/x");
        assert!(!format!("{v:?}").contains("s3cret"));
        // a path of this PC stays as it is
        let local = Location::Path(PathBuf::from(r"C:\Users"));
        assert_eq!(upgrade_address_path(local.clone()), local);
    }
}
