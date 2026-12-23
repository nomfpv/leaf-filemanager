//! Browsing inside archives like folders (Files' "browsable archives"): a path such as
//! `C:\x\photos.zip\2024\summer` lists the archive's `2024/summer` entries. Listings are cached
//! per archive version; opening or copying an item extracts just that item into a new temp
//! folder and uses the real file from there.
//!
//! Every function here touches the disk: call them off the UI thread.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rf_core::{Entry, EntryKind};

use crate::t;

/// Archive types that open like folders (single-stream .gz/.xz/.zst files open normally).
pub fn is_browsable(p: &Path) -> bool {
    let n = lower_name(p);
    ends_with_archive_suffix(&n)
        // first part of a split archive (name.7z.001, name.zip.001…); a bare `name.001` is told by its first bytes (disk access)
        || (n.ends_with(".001") && rf_archive::is_supported(p))
}

// (no .jar, .apk, .nupkg, .vsix: they are zips inside, but double-click runs or installs them and rf-archive doesn't list them)
const ARCHIVE_SUFFIXES: [&str; 14] =
    [".zip", ".7z", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.zst", ".tzst", ".tar.bz2", ".tbz2", ".tbz", ".rar", ".iso"];

fn lower_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn ends_with_archive_suffix(n: &str) -> bool {
    ARCHIVE_SUFFIXES.iter().any(|s| n.ends_with(s))
}

/// [`is_browsable`] from the name alone, for the UI thread: it never opens the file. A bare `name.001` (a split set whose format only
/// the first bytes tell) counts as not browsable here; `name.7z.001` is told by its name.
pub fn is_browsable_by_name(p: &Path) -> bool {
    let n = lower_name(p);
    ends_with_archive_suffix(&n) || n.strip_suffix(".001").is_some_and(ends_with_archive_suffix)
}

/// Whether the name of `p` MAY be that of an archive: [`is_browsable_by_name`] and any `.001`, which only the first bytes can tell.
/// Never opens the file.
pub fn may_be_archive_name(p: &Path) -> bool {
    is_browsable_by_name(p) || lower_name(p).ends_with(".001")
}

/// WinRAR's Rar.exe (looked up once; RAR creation needs it).
pub fn winrar() -> Option<PathBuf> {
    static EXE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    EXE.get_or_init(rf_archive::rar_exe).clone()
}

// ---------- passwords (remembered for this session only, never written to disk) ----------

static PASSWORDS: Mutex<Option<HashMap<PathBuf, String>>> = Mutex::new(None);

pub fn set_password(archive: &Path, pw: Option<String>) {
    {
        let mut g = PASSWORDS.lock().unwrap();
        let m = g.get_or_insert_with(HashMap::new);
        match pw {
            Some(p) => {
                m.insert(archive.to_path_buf(), p);
            }
            None => {
                m.remove(archive);
            }
        }
    }
    // a listing made without the password may be incomplete (7z hides even names)
    if let Some(c) = LISTINGS.lock().unwrap().as_mut() {
        c.remove(archive);
    }
}

pub fn options(archive: &Path) -> rf_archive::Options {
    rf_archive::Options { password: PASSWORDS.lock().unwrap().as_ref().and_then(|m| m.get(archive).cloned()), ..Default::default() }
}

/// Prefix of a listing error that asks for the archive's password.
pub const PASSWORD_MARK: &str = "\u{1}pw:";

/// `Some(true)` = a password was given but is wrong, `Some(false)` = one is needed.
pub fn password_problem(e: &anyhow::Error) -> Option<bool> {
    e.chain().find_map(|c| c.downcast_ref::<rf_archive::PasswordError>()).map(|p| matches!(p, rf_archive::PasswordError::Wrong))
}

/// Before browsing a protected archive: `Some(false)` = a password is needed, `Some(true)` =
/// the remembered one is wrong (and is forgotten), `None` = go ahead. Disk access.
pub fn password_gate(archive: &Path) -> Option<bool> {
    if !rf_archive::needs_password(archive).unwrap_or(false) {
        return None;
    }
    let opts = options(archive);
    if opts.password.is_none() {
        return Some(false);
    }
    match rf_archive::check_password(archive, &opts) {
        Err(e) if password_problem(&e).is_some() => {
            set_password(archive, None);
            Some(true)
        }
        _ => None,
    }
}

/// Needs a password that we don't have yet? (cheap probe; disk access)
pub fn needs_password_now(archive: &Path) -> bool {
    options(archive).password.is_none() && rf_archive::needs_password(archive).unwrap_or(false)
}

/// What an edit took away or renamed: the item's full path (archive and path inside it), and its new one (`None`: deleted).
pub(crate) type Gone = Vec<(PathBuf, Option<PathBuf>)>;

/// The full path of `inner` (`/` separated) in `archive`.
fn full_path(archive: &Path, inner: &str) -> PathBuf {
    inner.split('/').filter(|c| !c.is_empty()).fold(archive.to_path_buf(), |p, c| p.join(c))
}

/// The names in the folder `dir` of `archive`; `None` when it cannot be listed.
fn names_in(archive: &Path, dir: &str) -> Option<Vec<String>> {
    list_inside(archive, Path::new(dir)).ok().map(|es| es.iter().map(|e| e.name.to_string()).collect())
}

/// One edit of `archive` in the Status Center. No watcher sees inside an archive: when it is over, every list showing it reads it
/// again, and what is new in the folder `dir` of it is selected. `gone`: see [`Gone`].
fn edit_job(
    cx: &mut gpui_kit::App,
    title: String,
    archive: PathBuf,
    dir: String,
    gone: Gone,
    renamed: Arc<std::sync::atomic::AtomicU64>,
    work: impl FnOnce(Arc<leaf_sys::fileops::Tracker>) -> anyhow::Result<bool> + Send + 'static,
) {
    let added = Arc::new(Mutex::new(Vec::<String>::new()));
    let added_out = added.clone();
    let (a, d) = (archive.clone(), dir.clone());
    crate::status_center::start_with(
        cx,
        title,
        move |t| {
            let before = names_in(&a, &d);
            let r = work(t);
            if let (Ok(true), Some(before)) = (&r, before) {
                let mut now = names_in(&a, &d).unwrap_or_default();
                now.retain(|n| !before.contains(n));
                *added_out.lock().unwrap() = now;
            }
            r
        },
        Some(Box::new(move |ok, cx| {
            let added = std::mem::take(&mut *added.lock().unwrap());
            let gone = if ok { gone } else { Vec::new() };
            crate::workspace::archive_changed(cx, archive, dir, added, gone);
            // (an add never writes over an entry: what found its name taken went in as "name (2)")
            let n = renamed.load(std::sync::atomic::Ordering::Relaxed);
            if ok && n > 0 {
                let text = format!("{}: {n}", t!("Items that got another name, such as \"name (2)\", because theirs was taken"));
                notice_later(cx, t!("Added under new names").to_string(), text);
            }
        })),
    );
}

/// RAR, ISO and split volumes can only be read. Told by the name, so the UI thread may ask.
fn read_only_by_name(archive: &Path) -> bool {
    let n = lower_name(archive);
    let volume = n.rsplit_once('.').is_some_and(|(_, e)| e.len() >= 3 && e.bytes().all(|b| b.is_ascii_digit()));
    volume || n.ends_with(".rar") || n.ends_with(".iso")
}

/// A copy leaf took out of another archive (it lies in [`temp_root`]).
pub(crate) fn is_temp_copy(archive: &Path) -> bool {
    archive.starts_with(temp_root())
}

/// Says that `archive` can't be changed, when it can't: asked before an edit is offered a question or a name box.
pub(crate) fn refuse_read_only(cx: &mut gpui_kit::App, archive: &Path) -> bool {
    if is_temp_copy(archive) {
        notice_later(cx, t!("Read-only archive").to_string(), t!("This is a copy of an archive that lies inside another one, so changes would be lost. Extract it to change its files.").to_string());
        return true;
    }
    if !read_only_by_name(archive) {
        return false;
    }
    notice_later(cx, t!("Read-only archive").to_string(), t!("This archive can only be read. Extract it to change its files.").to_string());
    true
}

/// A notice in the window in front (or the first, when none is); `false`: there is no window to show it in.
fn notice_later(cx: &mut gpui_kit::App, title: String, text: String) -> bool {
    let Some(w) = cx.active_window().or_else(|| cx.windows().first().copied()) else { return false };
    // (deferred: this may run inside that window's own update)
    cx.defer(move |cx| {
        let _ = w.update(cx, |_, window, cx| crate::prompt::notice(title, text, window, cx));
    });
    true
}

/// A folder of one's own under [`temp_root`] (private to the user) for a file that is made only to be added to an archive;
/// removed with all in it when dropped.
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new() -> std::io::Result<Self> {
        static SERIAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = temp_root().join(format!("made-{}-{stamp:x}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            log::warn!("scratch {:?}: {e}", self.0);
        }
    }
}

/// Paste / drop into an archive's folder view: adds `sources` under `inner`.
pub fn add_into(cx: &mut gpui_kit::App, archive: PathBuf, inner: PathBuf, sources: Vec<PathBuf>) {
    add_with(cx, archive, inner, sources, None);
}

/// [`add_into`] for a file made in `scratch`: the folder goes when the job is over, however it ended.
pub(crate) fn add_made(cx: &mut gpui_kit::App, archive: PathBuf, inner: PathBuf, file: PathBuf, scratch: Scratch) {
    add_with(cx, archive, inner, vec![file], Some(scratch));
}

fn add_with(cx: &mut gpui_kit::App, archive: PathBuf, inner: PathBuf, sources: Vec<PathBuf>, scratch: Option<Scratch>) {
    let title = format!("{} {} → {}", t!("Adding to archive:"), crate::i18n::items(sources.len()), rf_core::history::display_name(&archive));
    let inner_dir = inner.to_string_lossy().replace('\\', "/").trim_matches('/').to_string();
    let renamed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let renamed_out = renamed.clone();
    edit_job(cx, title, archive.clone(), inner_dir.clone(), Vec::new(), renamed, move |t| {
        // (held until the work ends, and dropped with it also when it never starts)
        let _scratch = scratch;
        let cancel = t.cancel.clone();
        let opts = options(&archive);
        let mut prog = crate::status_center::archive_progress_pub(&t);
        match rf_archive::add(&archive, &sources, &inner_dir, &opts, &mut prog, &|| cancel.load(std::sync::atomic::Ordering::Relaxed)) {
            Ok(stats) => {
                renamed_out.store(stats.renamed, std::sync::atomic::Ordering::Relaxed);
                crate::undo::more::push_final(t!("Add to archive"));
                Ok(true)
            }
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(false),
            Err(e) => Err(e),
        }
    });
}

/// A move into an archive only adds to it: said, so that nobody deletes the "moved" files' only other copy by mistake.
pub(crate) fn say_originals_stay(cx: &mut gpui_kit::App) {
    notice_later(cx, t!("Added to the archive").to_string(), t!("Moving into an archive copies: the originals stay where they are.").to_string());
}

/// F2 inside an archive: renames the entry (a folder renames everything below it).
pub fn rename_inside(cx: &mut gpui_kit::App, archive: PathBuf, inner: String, new_name: String) {
    let title = format!("{} {} → {new_name}", t!("Renaming in archive:"), inner.rsplit('/').next().unwrap_or_default());
    let dir = inner.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
    let gone = vec![(full_path(&archive, &inner), Some(full_path(&archive, &dir).join(&new_name)))];
    edit_job(cx, title, archive.clone(), dir, gone, Default::default(), move |t| {
        let cancel = t.cancel.clone();
        let opts = options(&archive);
        let mut prog = crate::status_center::archive_progress_pub(&t);
        match rf_archive::rename(&archive, &inner, &new_name, &opts, &mut prog, &|| cancel.load(std::sync::atomic::Ordering::Relaxed)) {
            Ok(_) => {
                crate::undo::more::push_final(t!("Rename in archive"));
                Ok(true)
            }
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(false),
            Err(e) => Err(e),
        }
    });
}

/// "New folder" inside an archive.
pub fn mkdir_inside(cx: &mut gpui_kit::App, archive: PathBuf, inner_dir: String, name: String) {
    let title = format!("{} {name}", t!("Creating folder in archive:"));
    edit_job(cx, title, archive.clone(), inner_dir.clone(), Vec::new(), Default::default(), move |t| {
        let cancel = t.cancel.clone();
        let opts = options(&archive);
        let mut prog = crate::status_center::archive_progress_pub(&t);
        match rf_archive::create_dir(&archive, &inner_dir, &name, &opts, &mut prog, &|| cancel.load(std::sync::atomic::Ordering::Relaxed)) {
            Ok(_) => {
                crate::undo::more::push_final(t!("New folder in archive"));
                Ok(true)
            }
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(false),
            Err(e) => Err(e),
        }
    });
}

/// `name`, `name (2)`, … — the first one not among `taken` (case-insensitive).
pub fn unique_name(base: &str, ext: &str, taken: &[String]) -> String {
    let lower: Vec<String> = taken.iter().map(|t| t.to_lowercase()).collect();
    let mut n = 1;
    loop {
        let cand = if n == 1 { format!("{base}{ext}") } else { format!("{base} ({n}){ext}") };
        if !lower.contains(&cand.to_lowercase()) {
            return cand;
        }
        n += 1;
    }
}

/// Delete inside an archive (selection of an archive's folder view).
pub fn delete_inside(cx: &mut gpui_kit::App, archive: PathBuf, inners: Vec<String>) {
    let title = format!("{} {} ← {}", t!("Deleting from archive:"), crate::i18n::items(inners.len()), rf_core::history::display_name(&archive));
    let dir = inners.first().and_then(|i| i.rsplit_once('/')).map(|(d, _)| d.to_string()).unwrap_or_default();
    let gone = inners.iter().map(|i| (full_path(&archive, i), None)).collect();
    edit_job(cx, title, archive.clone(), dir, gone, Default::default(), move |t| {
        let cancel = t.cancel.clone();
        let opts = options(&archive);
        let mut prog = crate::status_center::archive_progress_pub(&t);
        match rf_archive::delete(&archive, &inners, &opts, &mut prog, &|| cancel.load(std::sync::atomic::Ordering::Relaxed)) {
            Ok(_) => {
                crate::undo::more::push_final(t!("Delete from archive"));
                Ok(true)
            }
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(false),
            Err(e) => Err(e),
        }
    });
}

/// Asks for an archive's password; `then` runs once one was entered.
pub fn ask_password(archive: PathBuf, wrong: bool, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App, then: impl Fn(&mut gpui_kit::App) + 'static) {
    use crate::prompt::{Button, Kind};
    let msg = if wrong { t!("Wrong password. Try again.") } else { t!("This archive is password protected.") };
    let name = rf_core::history::display_name(&archive);
    crate::prompt::show_secret(
        format!("{} — {name}", t!("Password")),
        Some(msg.to_string()),
        t!("Password").to_string(),
        vec![
            Button::new(t!("OK"), Kind::Primary, move |text, _, cx| {
                let pw = text.unwrap_or_default();
                if pw.is_empty() {
                    return Err(t!("The password can't be empty").to_string());
                }
                set_password(&archive, Some(pw));
                then(cx);
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

/// Whether some component of `p` is named like an archive (no disk access, except the first bytes of a `.001` file: use
/// [`is_browsable_path_by_name`] on the UI thread).
pub fn is_browsable_path(p: &Path) -> bool {
    p.ancestors().any(is_browsable)
}

/// [`is_browsable_path`] from the names alone: it never opens a file.
pub fn is_browsable_path_by_name(p: &Path) -> bool {
    p.ancestors().any(is_browsable_by_name)
}

/// Splits a path into (archive file, path inside it) when some ancestor is an archive file.
/// A plain folder (or a non-existent path outside any archive) gives `None`.
pub fn split(path: &Path) -> Option<(PathBuf, PathBuf)> {
    // (the disk is asked only when a name in the path looks like an archive: see nav_touch)
    crate::nav_touch::archive_split(&crate::nav_touch::RealDisk, path)
}

/// [`split`] for an item somewhere inside an archive: None for the archive file itself (which
/// splits as its own root, with an empty inner path).
pub fn split_inside(path: &Path) -> Option<(PathBuf, PathBuf)> {
    split(path).filter(|(_, inner)| !inner.as_os_str().is_empty())
}

type Listing = Arc<Vec<rf_archive::ArchiveEntry>>;

static LISTINGS: Mutex<Option<HashMap<PathBuf, (i64, Listing)>>> = Mutex::new(None);

fn mtime_ms(p: &Path) -> i64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn listing(archive: &Path, stop: &std::sync::atomic::AtomicBool) -> anyhow::Result<Listing> {
    let m = mtime_ms(archive);
    {
        let g = LISTINGS.lock().unwrap();
        if let Some((t, l)) = g.as_ref().and_then(|c| c.get(archive)) {
            if *t == m {
                return Ok(l.clone());
            }
        }
    }
    let l: Listing = Arc::new(crate::guarded_result(|| rf_archive::list_while(archive, &options(archive), stop))?);
    let mut g = LISTINGS.lock().unwrap();
    let c = g.get_or_insert_with(HashMap::new);
    if c.len() > 32 {
        c.clear();
    }
    c.insert(archive.to_path_buf(), (m, l.clone()));
    Ok(l)
}

/// The entries directly inside `inner` (folders implied by deeper paths included).
pub fn list_inside(archive: &Path, inner: &Path) -> anyhow::Result<Vec<Entry>> {
    list_inside_while(archive, inner, &std::sync::atomic::AtomicBool::new(false))
}

/// `prefix` names a file of the archive (an archive inside it, typed or opened in a new tab), not a folder.
fn is_a_file_inside(l: &[rf_archive::ArchiveEntry], prefix: &str) -> bool {
    l.iter().any(|e| !e.is_dir && e.path.trim_matches('/') == prefix)
}

/// [`list_inside`] that gives up once `stop` is set.
pub fn list_inside_while(archive: &Path, inner: &Path, stop: &std::sync::atomic::AtomicBool) -> anyhow::Result<Vec<Entry>> {
    let l = listing(archive, stop)?;
    let prefix: String = inner.to_string_lossy().replace('\\', "/").trim_matches('/').to_string();
    if !prefix.is_empty() && is_a_file_inside(&l, &prefix) {
        anyhow::bail!(t!("This is a file inside an archive, so it can't be browsed from here. Open it with a double-click, or extract it first.").to_string());
    }
    let mut out: BTreeMap<String, Entry> = BTreeMap::new();
    for e in l.iter() {
        // (rf-archive hands out `/`; a backslash left in a tar's name is part of the name, except on Windows)
        let p = if cfg!(windows) { e.path.replace('\\', "/") } else { e.path.clone() };
        let p = p.trim_matches('/');
        let rest = if prefix.is_empty() {
            p
        } else if let Some(r) = p.strip_prefix(&prefix).and_then(|r| r.strip_prefix('/')) {
            r
        } else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        match rest.split_once('/') {
            // a deeper entry: its first component is a folder here
            Some((dir, _)) => {
                out.entry(dir.to_string()).or_insert_with(|| Entry::new(dir, EntryKind::Dir, 0, e.modified_ms, 0, 0x10));
            }
            None => {
                let kind = if e.is_dir { EntryKind::Dir } else { EntryKind::File };
                // read-only; encrypted members carry the Windows "encrypted" bit (a lock in the list)
                let attrs = if e.is_dir { 0x10 } else { 0x01 | if e.encrypted { rf_core::attrs::ENCRYPTED } else { 0 } };
                out.insert(rest.to_string(), Entry::new(rest, kind, e.size, e.modified_ms, 0, attrs));
            }
        }
    }
    Ok(out.into_values().collect())
}

/// Where items opened or copied out of archives are extracted.
pub(crate) fn temp_root() -> PathBuf {
    // /tmp is everyone's: what comes out of a password-protected archive goes into the user's own cache, closed to others
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let root = dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("leaf").join("archive");
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&root);
        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        root
    }
    #[cfg(not(unix))]
    std::env::temp_dir().join("leaf-archive")
}

/// Extracts the given items (paths inside archives) into a new temp folder per archive and
/// returns where each one landed, in order, and what was left out of the folders among them
/// (to be said: the folder that arrives looks complete). Only the selected members are
/// decoded; paths that exist on disk pass through unchanged.
pub fn extract_items(paths: &[PathBuf], cancelled: &dyn Fn() -> bool, progress: &mut dyn FnMut(rf_archive::Progress)) -> anyhow::Result<(Vec<PathBuf>, rf_archive::ExtractStats)> {
    let mut left = rf_archive::ExtractStats::default();
    let mut out: Vec<PathBuf> = paths.to_vec();
    // archive → (indexes into `paths`, inner paths)
    let mut groups: Vec<(PathBuf, Vec<usize>, Vec<PathBuf>)> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if p.exists() {
            continue;
        }
        let Some((a, inner)) = split(p) else { continue };
        // (`Makefile` and `makefile` would land on each other where the case doesn't count: one folder each)
        let low = inner.to_string_lossy().to_lowercase();
        match groups.iter_mut().find(|g| g.0 == a && g.2.iter().all(|x| x.to_string_lossy().to_lowercase() != low)) {
            Some(g) => {
                g.1.push(i);
                g.2.push(inner);
            }
            None => groups.push((a, vec![i], vec![inner])),
        }
    }
    static SERIAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    for (archive, idx, inners) in groups {
        let stem = archive.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let n = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = temp_root().join(format!("{stem}-{stamp:x}{n}"));
        let mut opts = options(&archive);
        opts.only = inners.iter().map(|p| p.to_string_lossy().replace('\\', "/")).collect();
        let stats = match crate::guarded_result(|| rf_archive::extract_with(&archive, &dir, &opts, &mut *progress, cancelled)) {
            Ok(s) => s,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(e);
            }
        };
        for (i, inner) in idx.into_iter().zip(inners) {
            // the name it was written under (a device name gets a `_` on Windows)
            let Some(p) = rf_archive::safe_rel(&inner.to_string_lossy()).map(|r| dir.join(r)).filter(|p| p.exists()) else {
                let _ = std::fs::remove_dir_all(&dir);
                let why = if stats.rejected.is_empty() { t!("Not found in the archive") } else { t!("This name can't be used on this system") };
                anyhow::bail!("{why}: {}", inner.display());
            };
            out[i] = p;
        }
        left.skipped += stats.skipped;
        left.rejected.extend(stats.rejected);
    }
    Ok((out, left))
}

/// Deletes extraction folders older than two days (an app may still have a newer one open).
pub fn clean_temp() {
    let Ok(rd) = std::fs::read_dir(temp_root()) else { return };
    let old = std::time::Duration::from_secs(2 * 24 * 3600);
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        let age = m.created().or_else(|_| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if m.is_dir() && age.is_some_and(|a| a > old) {
            #[cfg(windows)]
            set_read_only(&e.path(), false);
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Opens items inside archives: extracts just them (Status Center shows progress and errors),
/// then opens each with its default app.
pub fn open_items(cx: &mut gpui_kit::App, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let title = format!("{} {}", t!("Opening from archive:"), names(&paths));
    let first = paths[0].clone();
    let told = move |cx: &mut gpui_kit::App| say_copy_is_read_only(cx, &first);
    crate::status_center::start_extracting_then(cx, title, move |t, left| {
        let cancel = t.cancel.clone();
        let mut prog = crate::status_center::archive_progress_pub(&t);
        let real = match extract_items(&paths, &|| cancel.load(std::sync::atomic::Ordering::Relaxed), &mut prog) {
            Ok((r, out)) => {
                *left.lock() = Some(out);
                r
            }
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => return Ok(false),
            Err(e) => return Err(e),
        };
        for p in real {
            // a save must not end in a throwaway copy while the archive stays as it was
            set_read_only(&p, true);
            leaf_sys::openrules::open(&p)?;
        }
        Ok(true)
    }, told);
}

/// An archive inside an archive: a copy of it is taken out (the Status Center shows that) and handed to `show`. Browsing
/// the copy is read-only ([`refuse_read_only`]): a change would end in the copy and be lost.
pub fn open_nested(cx: &mut gpui_kit::App, path: PathBuf, show: impl FnOnce(PathBuf, &mut gpui_kit::App) + 'static) {
    let title = format!("{} {}", t!("Opening from archive:"), names(std::slice::from_ref(&path)));
    let out = Arc::new(Mutex::new(None::<PathBuf>));
    let out_work = out.clone();
    let then = move |cx: &mut gpui_kit::App| {
        let copy = out.lock().unwrap().take();
        if let Some(copy) = copy {
            show(copy, cx);
        }
    };
    crate::status_center::start_extracting_then(cx, title, move |t, left| {
        let cancel = t.cancel.clone();
        let mut prog = crate::status_center::archive_progress_pub(&t);
        let real = match extract_items(std::slice::from_ref(&path), &|| cancel.load(std::sync::atomic::Ordering::Relaxed), &mut prog) {
            Ok((r, stats)) => {
                *left.lock() = Some(stats);
                r
            }
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => return Ok(false),
            Err(e) => return Err(e),
        };
        if let Some(copy) = real.into_iter().next().filter(|p| p.is_file()) {
            set_read_only(&copy, true);
            *out_work.lock().unwrap() = Some(copy);
        }
        Ok(true)
    }, then);
}

/// Says once per archive that what was opened from it is a read-only copy: without this an editor just refuses to save.
fn say_copy_is_read_only(cx: &mut gpui_kit::App, path: &Path) {
    static TOLD: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let Some((archive, _)) = split(path) else { return };
    let mut told = TOLD.lock().unwrap_or_else(|e| e.into_inner());
    if told.contains(&archive) {
        return;
    }
    let text = t!("This opens a read-only copy of the file: what you change in it is not saved into the archive. To edit it, copy it to a folder first (Ctrl+C here, Ctrl+V there) and open that file.");
    if notice_later(cx, t!("Read-only copy").to_string(), text.to_string()) {
        told.push(archive);
    }
}

/// Ctrl+C on items inside an archive: the clipboard is emptied at once (a quick paste must not
/// paste what was there before), the items are extracted, then the copies go on the clipboard
/// unless something else was copied meanwhile. Cut copies: the archive is left as it is.
pub fn copy_items(cx: &mut gpui_kit::App, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    leaf_sys::sta::run(move |owner| {
        if let Err(e) = leaf_sys::clipboard::clear(owner) {
            log::warn!("clipboard: {e:#}");
        }
        let _ = tx.send(leaf_sys::clipboard::sequence());
    });
    let title = format!("{} {}", t!("Copying from archive:"), names(&paths));
    crate::status_center::start_extracting(cx, title, move |t, left| {
        let seq = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or(0);
        let cancel = t.cancel.clone();
        let mut prog = crate::status_center::archive_progress_pub(&t);
        let real = match extract_items(&paths, &|| cancel.load(std::sync::atomic::Ordering::Relaxed), &mut prog) {
            Ok((r, out)) => {
                *left.lock() = Some(out);
                r
            }
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => return Ok(false),
            Err(e) => return Err(e),
        };
        if leaf_sys::clipboard::sequence() != seq {
            // the user copied something else in the meantime: keep that
            return Ok(true);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        leaf_sys::sta::run(move |owner| {
            let _ = tx.send(leaf_sys::clipboard::set_files(owner, &real, leaf_sys::fileops::Transfer::Copy));
        });
        rx.recv().map_err(|_| anyhow::anyhow!("clipboard"))??;
        Ok(true)
    });
}

/// Copies extracted for leaf-look: (archive, mtime, inner) → file. Moving through an archive
/// with the arrow keys must not extract the same member again and again.
static LOOK_COPIES: Copies = Mutex::new(None);
type Copies = Mutex<Option<HashMap<(PathBuf, i64, PathBuf), PathBuf>>>;

/// Members bigger than this are not extracted just because the selection passed over them.
const LOOK_FOLLOW_MAX: u64 = 64 << 20;

/// The newest request wins: a slow extraction that ends after the selection moved on is dropped.
static LOOK_LATEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Space asked for the viewer and nothing has been sent to it yet: it has no window a Follow could change.
static LOOK_OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The viewer was closed: what is still being extracted for it opens nothing.
pub fn look_cancel() {
    LOOK_LATEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    LOOK_OPENING.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// Sends a leaf-look message for `path`. An item inside an archive is extracted first (in the
/// background) and leaf-look gets the real file; `follow` (selection moved) skips big members.
pub fn look_send(path: PathBuf, size: u64, follow: bool) {
    use std::sync::atomic::Ordering;
    use crate::look::ipc::{Msg, send};
    if !follow {
        LOOK_OPENING.store(true, Ordering::SeqCst);
    }
    // (until the Toggle has gone out, the newest path goes as one)
    let deliver = |p: PathBuf| {
        let open = LOOK_OPENING.swap(false, Ordering::SeqCst);
        send(if open { Msg::Toggle(p) } else { Msg::Follow(p) }, open);
    };
    let mine = LOOK_LATEST.fetch_add(1, Ordering::SeqCst) + 1;
    // (a member too big to extract in passing is sent as it is: the viewer says so)
    if path.exists() || split(&path).is_none() || (follow && size > LOOK_FOLLOW_MAX) {
        deliver(path);
        return;
    }
    std::thread::spawn(move || {
        let real = view_copy(&path);
        if LOOK_LATEST.load(Ordering::SeqCst) != mine {
            return;
        }
        match real {
            Some(real) => deliver(real),
            // nothing was shown: the next Space opens again
            None if LOOK_OPENING.swap(false, Ordering::SeqCst) => crate::folder_view::QUICK_LOOK_OPEN.store(false, Ordering::SeqCst),
            None => {}
        }
    });
}

/// A real file for an item inside an archive: extracted once (blocking), then reused while the
/// archive is unchanged. `None` when it isn't in an archive or can't be extracted.
pub fn real_copy(path: &Path) -> Option<PathBuf> {
    cached_copy(&LOOK_COPIES, path)
}

/// The copy the Space viewer is given: read-only, so its editor says so instead of saving into a throwaway file. (Its own
/// cache: what installs or copies a `real_copy` must not get a read-only file.)
fn view_copy(path: &Path) -> Option<PathBuf> {
    static VIEW_COPIES: Copies = std::sync::Mutex::new(None);
    let copy = cached_copy(&VIEW_COPIES, path)?;
    set_read_only(&copy, true);
    Some(copy)
}

/// Sets or clears the read-only mark of a file, or of every file under a folder.
fn set_read_only(path: &Path, on: bool) {
    let Ok(m) = std::fs::symlink_metadata(path) else { return };
    if m.is_dir() {
        for e in std::fs::read_dir(path).into_iter().flatten().flatten() {
            set_read_only(&e.path(), on);
        }
    } else if m.is_file() {
        let mut p = m.permissions();
        // (clearing is for Windows, where a read-only file may stop the clean-up)
        p.set_readonly(on);
        if let Err(e) = std::fs::set_permissions(path, p) {
            log::warn!("read-only {path:?}: {e}");
        }
    }
}

fn cached_copy(copies: &Copies, path: &Path) -> Option<PathBuf> {
    let (archive, inner) = split(path)?;
    let key = (archive.clone(), mtime_ms(&archive), inner);
    if let Some(p) = copies.lock().unwrap().as_ref().and_then(|m| m.get(&key).cloned()).filter(|p| p.exists()) {
        return Some(p);
    }
    match extract_items(&[path.to_path_buf()], &|| false, &mut |_| {}) {
        Ok((mut v, _)) => {
            let p = v.pop()?;
            let mut g = copies.lock().unwrap();
            let m = g.get_or_insert_with(HashMap::new);
            if m.len() > 256 {
                m.clear();
            }
            m.insert(key, p.clone());
            Some(p)
        }
        Err(e) => {
            log::warn!("archive item {path:?}: {e:#}");
            None
        }
    }
}

/// Members up to this size are extracted for the preview pane as the selection moves.
pub const PREVIEW_EXTRACT_MAX: u64 = LOOK_FOLLOW_MAX;

/// "a.txt" or "3 öğe" for a title.
fn names(paths: &[PathBuf]) -> String {
    match paths {
        [one] => one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        _ => crate::i18n::items(paths.len()),
    }
}

#[cfg(test)]
mod nested_tests {
    use super::{Scratch, is_a_file_inside};

    #[test]
    fn a_scratch_folder_goes_with_what_is_in_it() {
        let scratch = Scratch::new().unwrap();
        let dir = scratch.0.clone();
        std::fs::write(dir.join("Pasted text.txt"), b"x").unwrap();
        drop(scratch);
        assert!(!dir.exists());
    }

    #[test]
    fn a_file_inside_an_archive_is_no_folder() {
        let entry = |path: &str, is_dir: bool| rf_archive::ArchiveEntry { path: path.to_string(), size: 0, packed: 0, is_dir, modified_ms: 0, encrypted: false };
        let l = [entry("docs/", true), entry("docs/setup.zip", false)];
        assert!(is_a_file_inside(&l, "docs/setup.zip"));
        assert!(!is_a_file_inside(&l, "docs"));
        assert!(!is_a_file_inside(&l, "other"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_can_only_be_read_is_told_by_the_name() {
        for name in ["a.rar", "a.ISO", "a.7z.001", "a.001"] {
            assert!(read_only_by_name(Path::new(name)), "{name}");
        }
        for name in ["a.zip", "a.7z", "a.tar.gz", "a.tbz2"] {
            assert!(!read_only_by_name(Path::new(name)), "{name}");
        }
    }

    /// #11: a .zip file itself is not an item inside an archive (deleting it asked to delete ""
    /// from inside it); its entries are.
    #[test]
    fn an_archive_is_not_inside_itself() {
        let dir = std::env::temp_dir().join(format!("rf-av-inside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("paket.zip");
        // an empty ZIP (its end record): the path rules look at the name and that it is a file
        let mut eocd = b"PK\x05\x06".to_vec();
        eocd.resize(22, 0);
        std::fs::write(&zip, eocd).unwrap();
        assert!(split(&zip).is_some_and(|(_, inner)| inner.as_os_str().is_empty()), "the root still splits");
        assert_eq!(split_inside(&zip), None);
        assert_eq!(split_inside(&zip.join("a.txt")), Some((zip.clone(), PathBuf::from("a.txt"))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_copied_out_of_an_archive_says_what_is_missing_from_it() {
        let base = std::env::temp_dir().join(format!("rf-av-left-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("proje");
        std::fs::create_dir_all(src.join("zz")).unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        std::fs::write(src.join("zz").join("x"), b"x").unwrap();
        let zip = base.join("arsiv.zip");
        rf_archive::compress(&[src], &zip, rf_archive::Format::Zip, 0, &mut |_| {}, &|| false).unwrap();
        // one member gets a name that is written nowhere (the same length, so the zip stays whole)
        let mut bytes = std::fs::read(&zip).unwrap();
        let (from, to) = (b"proje/zz/x", b"proje/../x");
        while let Some(at) = bytes.windows(from.len()).position(|w| w == from) {
            bytes[at..at + to.len()].copy_from_slice(to);
        }
        std::fs::write(&zip, bytes).unwrap();

        let (got, left) = extract_items(&[zip.join("proje")], &|| false, &mut |_| {}).unwrap();
        assert!(got[0].join("a.txt").is_file());
        assert_eq!(left.rejected, ["proje/../x"]);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(got[0].parent().unwrap());
    }

    #[test]
    fn extracts_just_the_items_asked_for() {
        let base = std::env::temp_dir().join(format!("rf-av-items-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("proje");
        std::fs::create_dir_all(src.join("alt")).unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        std::fs::write(src.join("alt").join("b.txt"), b"bbb").unwrap();
        std::fs::write(src.join("buyuk.bin"), vec![7u8; 300_000]).unwrap();
        let zip = base.join("arsiv.zip");
        rf_archive::compress(&[src.clone()], &zip, rf_archive::Format::Zip, 5, &mut |_| {}, &|| false).unwrap();

        let outside = base.join("dis.txt");
        std::fs::write(&outside, b"x").unwrap();
        let asked = vec![zip.join("proje").join("alt").join("b.txt"), outside.clone(), zip.join("proje").join("a.txt")];
        let got = extract_items(&asked, &|| false, &mut |_| {}).unwrap().0;
        assert_eq!(std::fs::read(&got[0]).unwrap(), b"bbb");
        assert_eq!(got[1], outside); // real files pass through
        assert_eq!(std::fs::read(&got[2]).unwrap(), b"a");
        // one folder for the archive, without the member nobody asked for
        let root = got[0].parent().unwrap().parent().unwrap().parent().unwrap();
        assert_eq!(got[2].parent().unwrap().parent().unwrap(), root);
        assert!(!root.join("proje").join("buyuk.bin").exists());

        // asking again gives a fresh copy (the first may be open in an app)
        let again = extract_items(&asked[..1], &|| false, &mut |_| {}).unwrap().0;
        assert_ne!(again[0], got[0]);
        assert!(extract_items(&[zip.join("yok.txt")], &|| false, &mut |_| {}).is_err());

        for p in [root.to_path_buf(), again[0].parent().unwrap().parent().unwrap().parent().unwrap().to_path_buf()] {
            let _ = std::fs::remove_dir_all(p);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_copy_opened_from_an_archive_cannot_be_saved_over() {
        let dir = std::env::temp_dir().join(format!("rf-av-ro-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let f = dir.join("sub/brief.txt");
        std::fs::write(&f, b"old").unwrap();
        set_read_only(&dir, true);
        assert!(std::fs::write(&f, b"edit").is_err() || !cfg!(windows));
        assert!(std::fs::metadata(&f).unwrap().permissions().readonly());
        set_read_only(&dir, false);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
