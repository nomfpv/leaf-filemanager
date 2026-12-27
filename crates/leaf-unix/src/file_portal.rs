//! leaf as the desktop's file dialog: a backend of xdg-desktop-portal (`org.freedesktop.impl.portal.FileChooser`).
//!
//! Three parts:
//! - [`serve`], the small service `leaf file-portal`. D-Bus starts it when the portal wants a dialog. It turns the portal's request into
//!   a [`Request`], hands it to the running leaf over the hand-over socket (leaf is started without a window when none runs) and gives
//!   the [`Answer`] back. When leaf cannot show the dialog, the desktop's own backend (KDE's, GTK's) is asked instead: a program that
//!   wants a file always gets a dialog.
//! - [`set`] / [`is_on`], the switch. All of it is per user: the D-Bus service, the portal's description, the choice in
//!   `xdg-desktop-portal/<desktop>-portals.conf`, and an `environment.d` file that tells GTK and KDE programs to ask the portal
//!   instead of opening the dialog of their toolkit (it holds from the next sign-in on). Off takes exactly these away again.
//! - [`refresh`] at every start: the files follow a leaf that moved, and a portal configuration the desktop's packages changed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::clipboard::encode;
use crate::default_fm::write_atomic;
use crate::openwith::{config_dirs, data_dirs};

/// A request to the running leaf: this and a [`Request`] as JSON. The answer is one line, an [`Answer`] as JSON.
pub const PREFIX: &str = "\u{1}choose:";
/// The program that asked gave up (or ended): this and the request's id. The dialog closes.
pub const CLOSE_PREFIX: &str = "\u{1}choose-close:";
/// `leaf --file-chooser`: leaf starts without a window and waits for the request.
pub const LAUNCH_ARG: &str = "--file-chooser";

const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.leaf";
const OBJECT: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.impl.portal.FileChooser";
const MARK: &str = "# leaf-file-dialog";

/// What the dialog is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    #[default]
    Open,
    /// One file to write (`name` is the proposed name).
    Save,
    /// A folder to write several files into (`names`).
    SaveFiles,
}

/// One entry of the filter list: its name and the name patterns it lets through (none: every file).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    pub name: String,
    pub patterns: Vec<String>,
}

/// An extra control the program asked for: a check box (no options) or a list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    /// (id, label)
    pub options: Vec<(String, String)>,
    /// The option's id; "true" or "false" for a check box.
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    /// The program's id, when the portal knows it (the last folder is remembered per program).
    pub app: String,
    pub kind: Kind,
    pub title: String,
    /// The text of the accept button (empty: leaf's own).
    pub accept: String,
    pub multiple: bool,
    /// Folders are chosen, not files.
    pub directory: bool,
    pub filters: Vec<Filter>,
    pub filter: usize,
    pub choices: Vec<Choice>,
    pub folder: Option<PathBuf>,
    pub name: String,
    pub names: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// `file://` addresses; none: cancelled.
    pub uris: Vec<String>,
    pub filter: Option<usize>,
    pub choices: Vec<(String, String)>,
}

/// The `file://` address of a path, any bytes in it kept.
pub fn uri(p: &Path) -> String {
    format!("file://{}", encode(p))
}

// ---------------------------------------------------------------- the portal's values

type RawFilter = (String, Vec<(u32, String)>);
type RawChoice = (String, String, Vec<(String, String)>, String);
type Options = HashMap<String, OwnedValue>;

fn get<T: TryFrom<OwnedValue>>(o: &Options, key: &str) -> Option<T> {
    T::try_from(o.get(key)?.try_clone().ok()?).ok()
}

/// A path sent as bytes with a closing NUL.
fn path_of(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let b: Vec<u8> = bytes.into_iter().take_while(|b| *b != 0).collect();
    (!b.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(b)))
}

/// GTK's label mnemonics ("_Open", "__" for a real underscore) taken out.
fn plain_label(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '_' {
            out.push(c);
        } else if it.peek() == Some(&'_') {
            out.push('_');
            it.next();
        }
    }
    out
}

/// GTK writes a glob without regard to case as `*.[pP][nN][gG]`; leaf's patterns never look at case, so a set of one letter is that letter.
fn plain_glob(g: &str) -> String {
    let mut out = String::new();
    let mut rest = g;
    while let Some(i) = rest.find('[') {
        let (head, tail) = rest.split_at(i);
        out.push_str(head);
        let Some(end) = tail.find(']') else {
            rest = tail;
            break;
        };
        let set = &tail[1..end];
        let first = set.chars().next();
        match first {
            Some(f) if set.chars().all(|c| c.to_lowercase().eq(f.to_lowercase())) => out.extend(f.to_lowercase()),
            // (a real set: leaf's patterns have none, any character is the nearest)
            _ => out.push('?'),
        }
        rest = &tail[end + 1..];
    }
    out + rest
}

/// The system's media types: which patterns belong to a type, and which types are a kind of another.
#[derive(Default)]
struct Mimes {
    globs: Vec<(String, String)>,
    /// (type, the type it is a kind of)
    parents: Vec<(String, String)>,
    aliases: HashMap<String, String>,
}

impl Mimes {
    fn load() -> Mimes {
        let mut m = Mimes::default();
        for d in data_dirs() {
            let read = |n: &str| std::fs::read_to_string(d.join("mime").join(n)).unwrap_or_default();
            m.add(&read("globs2"), &read("subclasses"), &read("aliases"));
        }
        m
    }

    fn add(&mut self, globs2: &str, subclasses: &str, aliases: &str) {
        for l in globs2.lines().filter(|l| !l.starts_with('#')) {
            let mut p = l.splitn(4, ':');
            if let (Some(_), Some(mime), Some(glob)) = (p.next(), p.next(), p.next())
                && glob != "__NOGLOBS__"
            {
                self.globs.push((mime.into(), plain_glob(glob)));
            }
        }
        let pairs = |t: &str| t.lines().filter_map(|l| l.split_once(' ')).map(|(a, b)| (a.to_string(), b.trim().to_string())).collect::<Vec<_>>();
        self.parents.extend(pairs(subclasses));
        self.aliases.extend(pairs(aliases));
    }

    /// The patterns of `mime` (`image/*` too) and of every type that is a kind of it.
    fn patterns(&self, mime: &str) -> Vec<String> {
        let mime = self.aliases.get(mime).map_or(mime, String::as_str);
        if matches!(mime, "*/*" | "application/octet-stream" | "all/allfiles" | "all/all") {
            return vec!["*".into()];
        }
        let group = mime.strip_suffix("/*").map(|g| format!("{g}/"));
        let mut want: HashSet<&str> = HashSet::from([mime]);
        loop {
            let before = want.len();
            for (child, parent) in &self.parents {
                if want.contains(parent.as_str()) || group.as_ref().is_some_and(|g| parent.starts_with(g.as_str())) {
                    want.insert(child);
                }
            }
            if want.len() == before {
                break;
            }
        }
        // (every text/ type is plain text by the standard's rule)
        let text = mime == "text/plain";
        let mut out = Vec::new();
        for (m, g) in &self.globs {
            let fits = want.contains(m.as_str()) || group.as_ref().is_some_and(|p| m.starts_with(p.as_str())) || (text && m.starts_with("text/"));
            if fits && !out.contains(g) {
                out.push(g.clone());
            }
        }
        out
    }
}

fn filter_of(raw: &RawFilter, mimes: &dyn Fn(&str) -> Vec<String>) -> Filter {
    let mut patterns = Vec::new();
    for (kind, text) in &raw.1 {
        if *kind == 1 {
            let p = mimes(text);
            if p.is_empty() {
                // (a type nobody knows a name for: hiding every file would leave nothing to choose)
                return Filter { name: raw.0.clone(), patterns: Vec::new() };
            }
            patterns.extend(p);
        } else {
            patterns.push(plain_glob(text));
        }
    }
    if patterns.iter().any(|p| p == "*" || p == "*.*") {
        patterns.clear();
    }
    let mut seen = HashSet::new();
    patterns.retain(|p| seen.insert(p.clone()));
    Filter { name: raw.0.clone(), patterns }
}

/// The request as leaf takes it, and the filters as the program gave them (the answer names one of them).
fn read_request(id: String, app: String, title: String, kind: Kind, o: &Options, mimes: &dyn Fn(&str) -> Vec<String>) -> (Request, Vec<RawFilter>) {
    let mut raw: Vec<RawFilter> = get(o, "filters").unwrap_or_default();
    let current: Option<RawFilter> = get(o, "current_filter");
    let mut at = 0;
    if let Some(c) = current {
        at = raw.iter().position(|f| *f == c).unwrap_or_else(|| {
            // (by the rule a filter that is not in the list stands alone)
            raw.insert(0, c);
            0
        });
    }
    let choices: Vec<RawChoice> = get(o, "choices").unwrap_or_default();
    let file = get::<Vec<u8>>(o, "current_file").and_then(path_of);
    let mut name: String = get(o, "current_name").unwrap_or_default();
    if name.is_empty()
        && let Some(n) = file.as_ref().and_then(|f| f.file_name())
    {
        name = n.to_string_lossy().into_owned();
    }
    let folder = file.as_ref().and_then(|f| f.parent().map(Path::to_path_buf)).or_else(|| get::<Vec<u8>>(o, "current_folder").and_then(path_of));
    let names: Vec<Vec<u8>> = get(o, "files").unwrap_or_default();
    let r = Request {
        id,
        app,
        kind,
        title,
        accept: plain_label(&get::<String>(o, "accept_label").unwrap_or_default()),
        multiple: kind == Kind::Open && get(o, "multiple").unwrap_or(false),
        directory: kind == Kind::SaveFiles || (kind == Kind::Open && get(o, "directory").unwrap_or(false)),
        filters: raw.iter().map(|f| filter_of(f, mimes)).collect(),
        filter: at,
        choices: choices.into_iter().map(|(id, label, options, value)| Choice { id, label: plain_label(&label), options, value }).collect(),
        // (JSON holds text: a folder whose name is none is left out, the dialog then opens in its usual one)
        folder: folder.filter(|f| f.to_str().is_some()),
        name,
        names: names.into_iter().filter_map(path_of).filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect(),
    };
    (r, raw)
}

fn results_of(a: Answer, raw: &[RawFilter], kind: Kind) -> (u32, Options) {
    if a.uris.is_empty() {
        return (1, Options::new());
    }
    let mut out = Options::new();
    let mut put = |k: &str, v: Value<'_>| {
        if let Ok(v) = OwnedValue::try_from(v) {
            out.insert(k.into(), v);
        }
    };
    put("uris", Value::from(a.uris));
    put("choices", Value::from(a.choices));
    if let Some(f) = a.filter.and_then(|i| raw.get(i)) {
        put("current_filter", Value::from(f.clone()));
    }
    if kind == Kind::Open {
        put("writable", Value::from(true));
    }
    (0, out)
}

// ---------------------------------------------------------------- the service

/// A value another thread hands over once, awaited here (the service's calls must not hold up the bus).
struct Slot<T>(Mutex<(Option<T>, Option<std::task::Waker>)>);

struct Wait<T>(Arc<Slot<T>>);

impl<T> std::future::Future for Wait<T> {
    type Output = T;
    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<T> {
        let mut s = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        match s.0.take() {
            Some(v) => std::task::Poll::Ready(v),
            None => {
                s.1 = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }
    }
}

fn on_a_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Wait<T> {
    let slot = Arc::new(Slot(Mutex::new((None, None))));
    let to = slot.clone();
    std::thread::spawn(move || {
        let v = work();
        let mut s = to.0.lock().unwrap_or_else(|e| e.into_inner());
        s.0 = Some(v);
        if let Some(w) = s.1.take() {
            w.wake();
        }
    });
    Wait(slot)
}

/// A dialog may stay open as long as the user likes.
const PATIENCE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Starts leaf without a window. Outside the service's own systemd unit where that is possible: leaf then does not end with it.
fn start_leaf() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let ran = std::process::Command::new("systemd-run")
        .args(["--user", "--quiet", "--collect", "--"])
        .arg(&exe)
        .arg(LAUNCH_ARG)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if ran.is_ok_and(|s| s.success()) {
        return Ok(());
    }
    let mut child = std::process::Command::new(exe).arg(LAUNCH_ARG).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Asks leaf and waits for the user. `Err`: leaf could not show the dialog.
fn ask_leaf(r: &Request) -> Result<Answer, String> {
    let app = crate::single_instance::instance_name();
    if crate::single_instance::connect(&app).is_none() {
        start_leaf().map_err(|e| format!("leaf did not start: {e}"))?;
        let begun = std::time::Instant::now();
        while crate::single_instance::connect(&app).is_none() {
            if begun.elapsed() > Duration::from_secs(8) {
                return Err("leaf did not come up".into());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    let json = serde_json::to_string(r).map_err(|e| e.to_string())?;
    let lines = crate::handover::ask(&format!("{PREFIX}{json}"), PATIENCE)?;
    serde_json::from_str(lines.first().ok_or("leaf gave no answer")?).map_err(|e| e.to_string())
}

struct Handle {
    id: String,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl Handle {
    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        let id = self.id.clone();
        std::thread::spawn(move || {
            let _ = crate::handover::ask(&format!("{CLOSE_PREFIX}{id}"), Duration::from_secs(5));
        });
    }
}

struct Chooser;

/// One call of the portal, as it came.
struct Call {
    method: &'static str,
    kind: Kind,
    handle: OwnedObjectPath,
    app: String,
    parent: String,
    title: String,
    options: Options,
}

impl Chooser {
    async fn run(conn: &zbus::Connection, c: Call) -> (u32, Options) {
        static N: AtomicU64 = AtomicU64::new(1);
        let id = format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let path = c.handle.clone();
        let _ = conn.object_server().at(&path, Handle { id: id.clone(), closed: closed.clone() }).await;
        let needs_mimes = c.options.contains_key("filters") || c.options.contains_key("current_filter");
        let mimes = if needs_mimes { on_a_thread(Mimes::load).await } else { Mimes::default() };
        let (req, raw) = read_request(id, c.app.clone(), c.title.clone(), c.kind, &c.options, &|m| mimes.patterns(m));
        let got = on_a_thread(move || ask_leaf(&req)).await;
        let _ = conn.object_server().remove::<Handle, _>(&path).await;
        match got {
            Ok(a) => results_of(a, &raw, c.kind),
            Err(_) if closed.load(Ordering::Relaxed) => (1, Options::new()),
            Err(e) => {
                eprintln!("leaf file-portal: {e}; the desktop's own dialog opens");
                Self::elsewhere(conn, &c).await
            }
        }
    }

    /// The desktop's own dialog.
    async fn elsewhere(conn: &zbus::Connection, c: &Call) -> (u32, Options) {
        for name in ["org.freedesktop.impl.portal.desktop.kde", "org.freedesktop.impl.portal.desktop.gtk", "org.freedesktop.impl.portal.desktop.gnome"] {
            match conn.call_method(Some(name), OBJECT, Some(IFACE), c.method, &(&c.handle, &c.app, &c.parent, &c.title, &c.options)).await {
                Ok(m) => match m.body().deserialize::<(u32, Options)>() {
                    Ok(r) => return r,
                    Err(e) => eprintln!("leaf file-portal: {name}: {e}"),
                },
                Err(e) => eprintln!("leaf file-portal: {name}: {e}"),
            }
        }
        (2, Options::new())
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl Chooser {
    async fn open_file(&self, #[zbus(connection)] conn: &zbus::Connection, handle: OwnedObjectPath, app: String, parent: String, title: String, options: Options) -> (u32, Options) {
        Self::run(conn, Call { method: "OpenFile", kind: Kind::Open, handle, app, parent, title, options }).await
    }

    async fn save_file(&self, #[zbus(connection)] conn: &zbus::Connection, handle: OwnedObjectPath, app: String, parent: String, title: String, options: Options) -> (u32, Options) {
        Self::run(conn, Call { method: "SaveFile", kind: Kind::Save, handle, app, parent, title, options }).await
    }

    async fn save_files(&self, #[zbus(connection)] conn: &zbus::Connection, handle: OwnedObjectPath, app: String, parent: String, title: String, options: Options) -> (u32, Options) {
        Self::run(conn, Call { method: "SaveFiles", kind: Kind::SaveFiles, handle, app, parent, title, options }).await
    }
}

/// `leaf file-portal`: serves until the session bus goes away. The exit code.
pub fn serve() -> i32 {
    let made = zbus::blocking::connection::Builder::session()
        .and_then(|b| b.serve_at(OBJECT, Chooser))
        .and_then(|b| b.name(BUS_NAME))
        .and_then(|b| b.build());
    let conn = match made {
        Ok(c) => c,
        Err(e) => {
            eprintln!("leaf file-portal: {e}");
            return 1;
        }
    };
    // (the stream of messages ends with the connection: the session is over)
    for m in zbus::blocking::MessageIterator::from(&conn) {
        if m.is_err() {
            break;
        }
    }
    0
}

// ---------------------------------------------------------------- the switch

fn config_home() -> PathBuf {
    config_dirs().into_iter().next().unwrap_or_else(|| PathBuf::from(".config"))
}

fn data_home() -> PathBuf {
    data_dirs().into_iter().next().unwrap_or_else(|| PathBuf::from(".local/share"))
}

fn service_file() -> PathBuf {
    data_home().join("dbus-1/services").join(format!("{BUS_NAME}.service"))
}

fn portal_file() -> PathBuf {
    data_home().join("xdg-desktop-portal/portals/leaf.portal")
}

fn env_file() -> PathBuf {
    config_home().join("environment.d/60-leaf-file-dialog.conf")
}

/// GTK 3 (Firefox and Thunderbird look at it too), GTK 4, and KDE's Qt programs.
const ENV: [(&str, &str); 3] = [("GTK_USE_PORTAL", "1"), ("GDK_DEBUG", "portals"), ("PLASMA_INTEGRATION_USE_PORTAL", "1")];

fn service_text(exe: &str) -> anyhow::Result<String> {
    if exe.contains(['\n', '"', '\\', '$', '`']) {
        anyhow::bail!("the program's path has a character a D-Bus service cannot hold: {exe}");
    }
    Ok(format!("{MARK}\n[D-BUS Service]\nName={BUS_NAME}\nExec=\"{exe}\" file-portal\n"))
}

fn env_text() -> String {
    let mut s = format!("{MARK}: programs ask the portal for a file, not the dialog of their toolkit\n");
    for (k, v) in ENV {
        s.push_str(&format!("{k}={v}\n"));
    }
    s
}

const MADE_FROM: &str = "# leaf-file-dialog: made from ";
const OLD_LINE: &str = "# leaf-file-dialog, before: ";

/// `text` with leaf first for the file dialog; a line that was there is kept as a comment.
fn with_leaf(text: &str) -> String {
    let text = without_leaf(text);
    let mut out = Vec::new();
    let mut default = "kde;gtk".to_string();
    let (mut section, mut at) = (false, None);
    for l in text.lines() {
        let t = l.trim();
        if t.starts_with('[') {
            section = t == "[preferred]";
            out.push(l.to_string());
            if section {
                at = Some(out.len());
            }
            continue;
        }
        if section && let Some((k, v)) = t.split_once('=') {
            let v = v.trim().trim_end_matches(';');
            if k.trim() == IFACE {
                default = v.to_string();
                out.push(format!("{OLD_LINE}{l}"));
                continue;
            }
            if k.trim() == "default" && !text.contains(&format!("{IFACE}=")) && !matches!(v, "*" | "none" | "") {
                default = v.to_string();
            }
        }
        out.push(l.to_string());
    }
    let line = format!("{IFACE}=leaf;{default}");
    match at {
        Some(i) => out.insert(i, line),
        None => out.extend(["[preferred]".to_string(), line]),
    }
    out.join("\n") + "\n"
}

/// The text as it was before [`with_leaf`].
fn without_leaf(text: &str) -> String {
    let ours = format!("{IFACE}=leaf;");
    text.lines().filter(|l| !l.starts_with(&ours)).map(|l| format!("{}\n", l.strip_prefix(OLD_LINE).unwrap_or(l))).collect()
}

/// The portal's configuration in use and leaf's own file, by the search order of portals.conf(5): (the user's file to write, the
/// system's file it stands in for).
fn portal_conf() -> (PathBuf, Option<PathBuf>) {
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let mut names: Vec<String> = desktops.split(':').filter(|d| !d.is_empty() && !d.contains('/')).map(|d| format!("{}-portals.conf", d.to_lowercase())).collect();
    names.push("portals.conf".into());
    let user = config_home().join("xdg-desktop-portal");
    let own = names.iter().map(|n| user.join(n)).find(|p| p.is_file());
    let dirs = config_dirs().into_iter().skip(1).chain([PathBuf::from("/etc")]).chain(data_dirs()).chain([PathBuf::from("/usr/share")]);
    let system = dirs.map(|d| d.join("xdg-desktop-portal")).find_map(|d| names.iter().map(|n| d.join(n)).find(|p| p.is_file()));
    (own.unwrap_or_else(|| user.join(&names[0])), system)
}

fn conf_on() -> anyhow::Result<()> {
    let (user, system) = portal_conf();
    let old = std::fs::read_to_string(&user).ok();
    let new = match &old {
        // the user's own file: only the one line
        Some(t) if !t.starts_with(MADE_FROM) => with_leaf(t),
        // the user's file stands in for the system's whole: made from it, so the other portals stay as they are
        _ => {
            let from = system.as_ref().and_then(|s| std::fs::read_to_string(s).ok()).unwrap_or_else(|| "[preferred]\ndefault=*\n".into());
            format!("{MADE_FROM}{}\n{}", system.as_deref().unwrap_or(Path::new("nothing")).display(), with_leaf(&from))
        }
    };
    if old.as_deref() != Some(&new) {
        write_atomic(&user, &new)?;
    }
    Ok(())
}

/// Every file in the user's folder that names leaf (the desktop may have been another one when it was turned on).
fn conf_off() -> anyhow::Result<()> {
    let Ok(rd) = std::fs::read_dir(config_home().join("xdg-desktop-portal")) else { return Ok(()) };
    for p in rd.flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().ends_with("portals.conf")) {
        let Ok(t) = std::fs::read_to_string(&p) else { continue };
        if t.starts_with(MADE_FROM) {
            std::fs::remove_file(&p)?;
        } else if without_leaf(&t) != t {
            write_atomic(&p, &without_leaf(&t))?;
        }
    }
    Ok(())
}

fn remove_ours(p: &Path) -> anyhow::Result<()> {
    match std::fs::read_to_string(p) {
        Ok(t) if t.starts_with(MARK) => Ok(std::fs::remove_file(p)?),
        _ => Ok(()),
    }
}

/// Whether leaf is the file dialog of this user's programs.
pub fn is_on() -> bool {
    let conf = std::fs::read_to_string(portal_conf().0).unwrap_or_default();
    service_file().is_file() && portal_file().is_file() && conf.lines().any(|l| l.starts_with(&format!("{IFACE}=leaf;")))
}

fn write_files(exe: &Path) -> anyhow::Result<bool> {
    let mut changed = false;
    let service = service_text(&exe.to_string_lossy())?;
    let portal = format!("{MARK}\n[portal]\nDBusName={BUS_NAME}\nInterfaces={IFACE};\n");
    for (p, t) in [(service_file(), service), (portal_file(), portal), (env_file(), env_text())] {
        if std::fs::read_to_string(&p).ok().as_deref() != Some(&t) {
            write_atomic(&p, &t)?;
            changed = true;
        }
    }
    let before = std::fs::read_to_string(portal_conf().0).ok();
    conf_on()?;
    Ok(changed || std::fs::read_to_string(portal_conf().0).ok() != before)
}

/// Turns it on (for the leaf at `exe`) or off. The portal takes it up at once; GTK and KDE programs do from the next sign-in on, since
/// what they are started with comes from the session.
pub fn set(on: bool, exe: &Path) -> anyhow::Result<()> {
    if on {
        if let Err(e) = write_files(exe) {
            // (half of it would leave the portal with a backend that is not there)
            let _ = remove_files();
            return Err(e);
        }
    } else {
        remove_files()?;
    }
    tell_session(on);
    Ok(())
}

fn remove_files() -> anyhow::Result<()> {
    // (the choice first: the portal must not look for a service that is gone)
    conf_off()?;
    for p in [portal_file(), service_file(), env_file()] {
        remove_ours(&p)?;
    }
    Ok(())
}

fn run_quiet(cmd: &str, args: &[&str]) {
    let done = std::process::Command::new(cmd).args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    if !done.as_ref().is_ok_and(|s| s.success()) {
        log::info!("file dialog: {cmd} {args:?}: {done:?}");
    }
}

fn reload_bus() {
    if let Some(bus) = crate::bus::session() {
        let _ = bus.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ReloadConfig", &());
    }
}

/// Whether the session bus can start the service (`true` as well when it cannot be asked).
fn known_to_bus() -> bool {
    crate::bus::session()
        .and_then(|bus| bus.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListActivatableNames", &()).ok())
        .and_then(|m| m.body().deserialize::<Vec<String>>().ok())
        .is_none_or(|names| names.iter().any(|n| n == BUS_NAME))
}

fn tell_session(on: bool) {
    // (the bus reads its folder of services again, the portal its configuration)
    reload_bus();
    if on {
        let vars: Vec<String> = ENV.iter().filter(|(k, _)| std::env::var_os(k).is_none()).map(|(k, v)| format!("{k}={v}")).collect();
        let mut args = vec!["--user", "set-environment"];
        args.extend(vars.iter().map(String::as_str));
        if !vars.is_empty() {
            run_quiet("systemctl", &args);
        }
    } else {
        run_quiet("systemctl", &["--user", "unset-environment", ENV[0].0, ENV[1].0, ENV[2].0]);
    }
    run_quiet("systemctl", &["--user", "try-restart", "xdg-desktop-portal.service"]);
}

/// At leaf's start, while it is on: the files name this leaf and follow the system's portal configuration.
pub fn refresh(exe: &Path) {
    if !is_on() {
        return;
    }
    match write_files(exe) {
        Ok(true) => tell_session(true),
        // (a bus that outlived the last sign-out, as it does with lingering, may never have seen the service: every program that
        // asked for a file would get nothing at all)
        Ok(false) if !known_to_bus() => reload_bus(),
        Ok(false) => {}
        Err(e) => log::warn!("file dialog: {e:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(v: Value<'_>) -> OwnedValue {
        OwnedValue::try_from(v).unwrap()
    }

    fn mimes() -> Mimes {
        let mut m = Mimes::default();
        m.add(
            "# x\n50:image/png:*.png\n50:image/jpeg:*.jpg\n50:image/jpeg:*.jpeg\n50:text/plain:*.txt\n50:text/x-csrc:*.c:cs\n50:application/json:*.json\n50:application/x-ipynb+json:*.ipynb\n",
            "application/x-ipynb+json application/json\napplication/json text/plain\n",
            "image/jpg image/jpeg\n",
        );
        m
    }

    #[test]
    fn media_types_become_patterns_with_the_types_below_them() {
        let m = mimes();
        assert_eq!(m.patterns("image/*"), ["*.png", "*.jpg", "*.jpeg"]);
        assert_eq!(m.patterns("image/jpg"), ["*.jpg", "*.jpeg"]);
        assert_eq!(m.patterns("application/json"), ["*.json", "*.ipynb"]);
        assert_eq!(m.patterns("text/plain"), ["*.txt", "*.c", "*.json", "*.ipynb"]);
        assert_eq!(m.patterns("*/*"), ["*"]);
        assert!(m.patterns("x/unknown").is_empty());
    }

    #[test]
    fn globs_and_labels_are_read_as_gtk_writes_them() {
        assert_eq!(plain_glob("*.[pP][nN][gG]"), "*.png");
        assert_eq!(plain_glob("*.tar.gz"), "*.tar.gz");
        assert_eq!(plain_glob("a[0-9].x"), "a?.x");
        assert_eq!(plain_glob("odd[x"), "odd[x");
        assert_eq!(plain_label("_Open my__file"), "Open my_file");
    }

    #[test]
    fn an_open_request_is_read_and_answered() {
        let m = mimes();
        let png: RawFilter = ("PNG".into(), vec![(0, "*.[pP][nN][gG]".into())]);
        let all: RawFilter = ("All".into(), vec![(0, "*".into())]);
        let pics: RawFilter = ("Pictures".into(), vec![(1, "image/*".into())]);
        let o: Options = HashMap::from([
            ("multiple".to_string(), own(Value::from(true))),
            ("accept_label".to_string(), own(Value::from("_Send"))),
            ("filters".to_string(), own(Value::from(vec![png.clone(), all.clone(), pics.clone()]))),
            ("current_filter".to_string(), own(Value::from(pics.clone()))),
            ("choices".to_string(), own(Value::from(vec![("ro".to_string(), "Read _only".to_string(), Vec::<(String, String)>::new(), "false".to_string())]))),
            ("current_folder".to_string(), own(Value::from(b"/tmp/a b\0".to_vec()))),
        ]);
        let (r, raw) = read_request("1".into(), "app".into(), "T".into(), Kind::Open, &o, &|t| m.patterns(t));
        assert!(r.multiple && !r.directory);
        assert_eq!((r.accept.as_str(), r.filter, r.folder.as_deref()), ("Send", 2, Some(Path::new("/tmp/a b"))));
        assert_eq!(r.filters[0].patterns, ["*.png"]);
        assert!(r.filters[1].patterns.is_empty(), "every file");
        assert_eq!(r.filters[2].patterns, ["*.png", "*.jpg", "*.jpeg"]);
        assert_eq!(r.choices[0].label, "Read only");
        // it goes over the socket as one line
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains('\n'));
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), r);

        let (code, out) = results_of(Answer { uris: vec![uri(Path::new("/tmp/a b/ü.png"))], filter: Some(0), choices: vec![("ro".into(), "true".into())] }, &raw, Kind::Open);
        assert_eq!(code, 0);
        assert_eq!(get::<Vec<String>>(&out, "uris").unwrap(), ["file:///tmp/a%20b/%C3%BC.png"]);
        assert_eq!(get::<RawFilter>(&out, "current_filter").unwrap(), png);
        assert_eq!(get::<Vec<(String, String)>>(&out, "choices").unwrap(), [("ro".to_string(), "true".to_string())]);
        assert_eq!(results_of(Answer::default(), &raw, Kind::Open).0, 1, "nothing chosen: cancelled");
    }

    #[test]
    fn a_save_request_takes_folder_and_name_from_the_file_there_is() {
        let o: Options = HashMap::from([("current_file".to_string(), own(Value::from(b"/x/y/doc.odt\0".to_vec())))]);
        let (r, _) = read_request("1".into(), String::new(), String::new(), Kind::Save, &o, &|_| Vec::new());
        assert_eq!((r.name.as_str(), r.folder.as_deref()), ("doc.odt", Some(Path::new("/x/y"))));
        let o: Options = HashMap::from([("files".to_string(), own(Value::from(vec![b"a.png\0".to_vec(), b"../b.png\0".to_vec()])))]);
        let (r, _) = read_request("1".into(), String::new(), String::new(), Kind::SaveFiles, &o, &|_| Vec::new());
        assert!(r.directory);
        assert_eq!(r.names, ["a.png", "b.png"], "names only, no way out of the folder");
    }

    #[test]
    fn the_portal_configuration_gets_leaf_and_comes_back_as_it_was() {
        let kde = "[preferred]\ndefault=kde\norg.freedesktop.impl.portal.Settings=kde;gtk;\n";
        let on = with_leaf(kde);
        assert_eq!(on, format!("[preferred]\n{IFACE}=leaf;kde\ndefault=kde\norg.freedesktop.impl.portal.Settings=kde;gtk;\n"));
        assert_eq!(with_leaf(&on), on, "twice is once");
        assert_eq!(without_leaf(&on), kde);
        let own = format!("# mine\n[preferred]\n{IFACE}=gtk\ndefault=kde\n");
        let on = with_leaf(&own);
        assert!(on.contains(&format!("\n{IFACE}=leaf;gtk\n")), "{on}");
        assert_eq!(without_leaf(&on), own);
    }

    #[test]
    fn a_service_file_never_holds_a_path_that_breaks_out_of_its_quotes() {
        assert!(service_text("/opt/my leaf/leaf").unwrap().contains("Exec=\"/opt/my leaf/leaf\" file-portal\n"));
        assert!(service_text("/x\"y").is_err() && service_text("/x\ny").is_err());
    }
}
