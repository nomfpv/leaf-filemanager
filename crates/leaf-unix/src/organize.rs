//! Linux backend of rf_win::organize. Status: REAL (facts, run, undo/redo of moves, the trash as the only bin).
//!
//! Facts (read only, nothing is ever written): one `lstat` per item, links are never followed nor entered, names that are not
//! UTF-8 are left out (a step for a lossy name could never find its file), only regular files become facts (FIFOs, sockets and
//! device nodes are not files to organize). Hidden means a leading dot, for files and for the folders a scan goes into. The EXIF
//! date (`taken_ms`) is not read here, as in rf-win: the caller fills it through the portable code when a step asks for it.
//!
//! Safety of the runner, as in rf-win (the plan itself is made by `rf_core::organize`):
//! * nothing is ever deleted for good: a file leaves only through the trash ([`Recycler`]), or as the source of a move once its
//!   copy is in place, durable and checked, and only while it is still the file that was copied;
//! * nothing is ever replaced: every name is taken with a no-replace rename or `O_EXCL`; a taken name gets a number in a run and
//!   is listed in an undo or redo;
//! * links, folders and special files are never moved, and a link is never followed (sources are `lstat`ed, a link between the
//!   watched folder and the file puts it out of bounds); hidden files, partial downloads, files open for writing elsewhere and
//!   (automatic runs) files changed in the last [`SETTLE_MS`] are left alone, checked again when the step runs;
//! * every step ends in the record, `skipped` or `failed`; one failure never stops the rest; cancel is looked at between steps.
//!
//! Blocking: call from a worker thread. `ORGANIZE-NOTES.md` (leaf-notes/linux) lists each place where data could be lost.

use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rf_core::organize::safety::{ProtectedPaths, is_inside, is_partial_download, norm};
use rf_core::organize::{Dest, FileFact, FileKind, Step};
use rf_core::{Entry, EntryKind, attrs};

/// Marks a user-facing text (the app translates it), as in rf-win.
fn tx(s: &'static str) -> &'static str {
    s
}

/// A file that changed more recently than this is not touched by an automatic run (rf-win organize.rs:38).
pub const SETTLE_MS: i64 = 10_000;
/// At most this many steps in a run the watcher starts (rf-win organize.rs:40).
pub const AUTO_CAP: usize = 500;

// TYPE-COPY(rf-win organize.rs:44)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Gone,
    NotAFile,
    Hidden,
    Partial,
    OutsideRoot,
    Link,
    InUse,
    TooYoung,
    NoRecycleBin,
    BinRefuses,
    Changed,
    NotPutBack,
    Unverified,
}

impl Why {
    // (rf-win's texts, word for word: the app's translation table has them)
    pub fn text(self) -> &'static str {
        match self {
            Why::Gone => tx("The file is gone"),
            Why::NotAFile => tx("Not a file"),
            Why::Hidden => tx("Hidden or system file"),
            Why::Partial => tx("Still being written (partial download)"),
            Why::OutsideRoot => tx("Outside the watched folder"),
            Why::Link => tx("A link (symbolic) file"),
            Why::InUse => tx("Another app is using it"),
            Why::TooYoung => tx("Changed a moment ago: waiting a little"),
            Why::NoRecycleBin => tx("This drive has no Recycle Bin"),
            Why::BinRefuses => tx("The Recycle Bin is off or too small for this file"),
            Why::Changed => tx("Changed since it was planned"),
            Why::NotPutBack => tx("Not the file the undo put back: left alone"),
            Why::Unverified => tx("Cannot tell whether it is the file the undo put back: left alone"),
        }
    }

    // PORTABLE? (copied: pure)
    pub fn retry_later(self) -> bool {
        matches!(self, Why::InUse | Why::TooYoung | Why::Changed)
    }
}

// TYPE-COPY(rf-win organize.rs:86)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub path: PathBuf,
    pub why: Why,
}

// TYPE-COPY(rf-win organize.rs:92)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub path: PathBuf,
    pub message: String,
}

// TYPE-COPY(rf-win organize.rs:99)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record {
    pub token: u64,
    pub moves: Vec<(PathBuf, PathBuf)>,
    pub recycled: Vec<(PathBuf, PathBuf)>,
    pub created_dirs: Vec<PathBuf>,
    /// (path, stamp) of every file the last undo put back at its old path; redo touches only a file that still has its stamp.
    pub put_back: Vec<(PathBuf, Stamp)>,
}

impl Record {
    // PORTABLE? (copied: pure)
    pub fn count(&self) -> usize {
        self.moves.len() + self.recycled.len()
    }
}

// TYPE-COPY(rf-win organize.rs, Stamp)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub modified_ms: i64,
}

/// The stamp of the regular file at `p` (`lstat`: a link is not followed); `None` for anything else, or nothing.
pub fn stamp(p: &Path) -> Option<Stamp> {
    let m = std::fs::symlink_metadata(p).ok().filter(|m| m.file_type().is_file())?;
    Some(Stamp { size: m.len(), modified_ms: m.mtime() * 1000 + m.mtime_nsec() / 1_000_000 })
}

/// Is the item at `p` the file the last undo put back there? `Err`: why redo leaves it alone.
pub fn check_put_back(rec: &Record, p: &Path) -> Result<(), Why> {
    if !exists(p) {
        return Err(Why::Gone);
    }
    let Some((_, want)) = rec.put_back.iter().find(|(q, _)| q == p) else { return Err(Why::Unverified) };
    if stamp(p) == Some(*want) { Ok(()) } else { Err(Why::NotPutBack) }
}

// TYPE-COPY(rf-win organize.rs:117)
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub record: Record,
    pub failed: Vec<Failure>,
    pub skipped: Vec<Skip>,
    pub deferred_by_cap: usize,
    pub cancelled: bool,
}

impl Report {
    // PORTABLE? (copied: pure)
    pub fn retry_later(&self) -> Vec<PathBuf> {
        self.skipped.iter().filter(|s| s.why.retry_later()).map(|s| s.path.clone()).collect()
    }
}

// TYPE-COPY(rf-win organize.rs:134)
#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    pub automatic: bool,
    pub cap: usize,
    pub now_ms: i64,
}

impl RunOptions {
    // PORTABLE? (copied: plain data)
    pub fn manual(now_ms: i64) -> Self {
        Self { automatic: false, cap: usize::MAX, now_ms }
    }

    // PORTABLE? (copied: plain data)
    pub fn automatic(now_ms: i64) -> Self {
        Self { automatic: true, cap: AUTO_CAP, now_ms }
    }
}

/// Sends files to the Recycle Bin, and only there.
pub trait Recycler {
    fn can_recycle(&self, path: &Path) -> bool;
    fn bin_takes(&self, _path: &Path) -> bool {
        true
    }
    fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>>;
}

/// The freedesktop trash ([`crate::recycle`]), with the progress of a Status Center job. Only ever the trash: a file whose device has
/// no usable trash is skipped by the run (`NoRecycleBin`); a rule never deletes for good and never copies into the home trash.
// TYPE-COPY(rf-win organize.rs:168)
pub struct ShellRecycler {
    pub tracker: Arc<crate::fileops::Tracker>,
}

impl Recycler for ShellRecycler {
    /// A trash on the file's own device (the home trash, or the device's `.Trash-$uid` / `.Trash/$uid`): the item is renamed into it,
    /// never copied.
    fn can_recycle(&self, path: &Path) -> bool {
        crate::recycle::can_trash(path)
    }

    /// The trash has no size limit or off switch here: whatever it can hold by a rename it takes.
    fn bin_takes(&self, _path: &Path) -> bool {
        true
    }

    /// Sends the files with [`crate::recycle::trash_tracked`]. When any of them turned out to have no trash after all, nothing was
    /// moved and its [`crate::recycle::NoTrash`] answer is passed up as the error (the run lists every file as not sent). When some
    /// went and others failed, the ones that went are answered (they are in the trash and belong in the undo record); the run lists
    /// the rest as not sent.
    fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
        let before = self.tracker.results.lock().unwrap().len();
        let r = crate::recycle::trash_tracked(paths, self.tracker.clone());
        let sent = {
            let results = self.tracker.results.lock().unwrap();
            results[before.min(results.len())..].to_vec()
        };
        match r {
            // (one that showed only at the move comes after others have gone: those are answered, below)
            Err(e) if e.is::<crate::recycle::NoTrash>() && sent.is_empty() => Err(e),
            Err(e) => {
                log::warn!("organizer: trash: {e:#}");
                Ok(sent)
            }
            Ok(_) => Ok(sent),
        }
    }
}

// ---------------------------------------------------------------- the moves (the only code here that changes files)

/// Why one move did not happen. Whatever the reason, the file is whole at its old path (a copy that could not be taken back again stays as a second copy, never instead of it).
#[derive(Debug)]
enum MoveErr {
    /// The name (and, when numbered, every numbered name) is taken: nothing was replaced.
    Taken,
    /// The source is not the file that was copied any more (saved or replaced meanwhile): it stays, the copy was taken back.
    Changed,
    /// Another program opened the source for writing while it was copied: it stays (unlinking it would lose what that program
    /// writes from then on), the copy was taken back.
    InUse,
    Io(std::io::Error),
}

impl std::fmt::Display for MoveErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MoveErr::Taken => f.write_str(tx("The name is already taken at the destination")),
            MoveErr::Changed => f.write_str(tx("Changed during the move: the original was kept")),
            MoveErr::InUse => f.write_str(Why::InUse.text()),
            MoveErr::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<std::io::Error> for MoveErr {
    fn from(e: std::io::Error) -> Self {
        MoveErr::Io(e)
    }
}

/// The names a move may use: `target` itself, then (when `numbered`) `name (2).ext` … `name (60).ext` beside it, as rf-win.
fn candidates(target: &Path, numbered: bool) -> Vec<PathBuf> {
    let mut out = vec![target.to_path_buf()];
    if numbered {
        let dir = target.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        out.extend((2..=60u32).map(|n| dir.join(rf_core::organize::numbered_name(&name, n))));
    }
    out
}

static COPY_TOKENS: AtomicU64 = AtomicU64::new(1);

/// Moves the regular file `src` to `target` (or, `numbered`, to the first free numbered name beside it) and answers where it went.
/// Never replaces anything: on the same device each name is tried with a no-replace rename (`renameat2(RENAME_NOREPLACE)`, or
/// link-then-unlink where the file system lacks the flag); across devices see [`move_by_copy`].
fn move_file(src: &Path, target: &Path, numbered: bool) -> Result<PathBuf, MoveErr> {
    for cand in candidates(target, numbered) {
        match crate::fileops::rename_no_replace(src, &cand) {
            Ok(()) => return Ok(cand),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => return move_by_copy(src, target, numbered),
            Err(e) => return Err(e.into()),
        }
    }
    Err(MoveErr::Taken)
}

/// A move to another device, for one regular file:
/// 1. copied to a name of its own in the destination folder (`.leaf-moving-<pid>-<n>.part`: hidden, a partial-download name every
///    organizer pass ignores), with `O_EXCL`, fsynced and checked, its name made durable;
/// 2. the source compared with what was copied (device, inode, size, mtime, ctime): a source saved meanwhile keeps its place and the
///    copy goes;
/// 3. the copy renamed to the first free name without replacing (same folder, so the same device);
/// 4. the folder fsynced, the source compared once more and checked for a writer (`free_to_take`), and only then unlinked. If it
///    changed or a program has it open for writing, the copy is taken back (only the very
///    inode this function made) and the file stays where it was. If the unlink reports an error, the copy is taken back only while
///    the source is still there unchanged; a source that is gone means the unlink took effect and the move is done.
///
/// A crash at any point leaves the source whole; at worst a hidden `.part` copy or a second copy beside it, never no copy at all.
fn move_by_copy(src: &Path, target: &Path, numbered: bool) -> Result<PathBuf, MoveErr> {
    move_by_copy_with(src, target, numbered, &remove_source)
}

/// [`move_by_copy`] with the source's unlink given (the tests stand in an unlink that errors after it took effect).
fn move_by_copy_with(src: &Path, target: &Path, numbered: bool, unlink: &dyn Fn(&Path) -> std::io::Result<()>) -> Result<PathBuf, MoveErr> {
    let dir = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    // 1. the copy, under a name of its own
    let mut made = None;
    for _ in 0..8 {
        let tmp = dir.join(format!(".leaf-moving-{}-{}.part", std::process::id(), COPY_TOKENS.fetch_add(1, Ordering::Relaxed)));
        match crate::fastcopy::copy_one_file(src, &tmp) {
            Ok(was) => {
                made = Some((tmp, was));
                break;
            }
            // (somebody holds that name: another one, never theirs touched)
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let Some((tmp, was)) = made else { return Err(MoveErr::Taken) };
    let copy_id = match std::fs::symlink_metadata(&tmp) {
        Ok(m) => (m.dev(), m.ino()),
        Err(e) => return Err(e.into()),
    };
    // 2. still the file that was copied?
    if !still(src, &was) {
        remove_own_file(&tmp, copy_id);
        return Err(MoveErr::Changed);
    }
    // 3. into place, never replacing
    let mut placed = None;
    for cand in candidates(target, numbered) {
        match crate::fileops::rename_no_replace(&tmp, &cand) {
            Ok(()) => {
                placed = Some(cand);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                remove_own_file(&tmp, copy_id);
                return Err(e.into());
            }
        }
    }
    let Some(at) = placed else {
        remove_own_file(&tmp, copy_id);
        return Err(MoveErr::Taken);
    };
    // 4. durable first, then the source (only while it is still what was copied)
    if let Err(e) = sync_dir(dir) {
        remove_own_file(&at, copy_id);
        return Err(e.into());
    }
    if !still(src, &was) {
        remove_own_file(&at, copy_id);
        return Err(MoveErr::Changed);
    }
    // (opened for writing during the copy, not written yet: Linux would let the unlink through under the writer, Windows would not)
    if !free_to_take(src) {
        remove_own_file(&at, copy_id);
        return Err(MoveErr::InUse);
    }
    if let Err(e) = unlink(src) {
        // An error does not prove the unlink did not happen (NFS: the reply was lost and the retry says ENOENT; FUSE: EIO after
        // the fact). The copy is taken back only while the source is provably still there, unchanged.
        if still(src, &was) {
            remove_own_file(&at, copy_id);
            return Err(e.into());
        }
        if !exists(src) {
            // (the unlink did happen: the copy is the file now)
            log::info!("organizer: {}: the unlink reported {e} but the source is gone: moved", src.display());
            return Ok(at);
        }
        // something else holds the source name now: both stay, reported
        return Err(e.into());
    }
    if let Some(p) = src.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = sync_dir(p);
    }
    Ok(at)
}

/// Is `p` (not followed) still the very file `was` describes?
fn still(p: &Path, was: &crate::fastcopy::Ident) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| crate::fastcopy::Ident::of(&m) == *was)
}

fn sync_dir(p: &Path) -> std::io::Result<()> {
    std::fs::File::open(p)?.sync_all()
}

/// Removes the source of a move once its copy is in place and durable. The one call that takes a user's file away: only ever after
/// the same bytes are at their new name, and only after [`still`] said it is the file that was copied.
fn remove_source(from: &Path) -> std::io::Result<()> {
    std::fs::remove_file(from)
}

/// Removes a copy this module made itself a moment ago, and only while `p` is still that copy (`(dev, ino)`).
fn remove_own_file(p: &Path, id: (u64, u64)) {
    if std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && (m.dev(), m.ino()) == id) {
        let _ = std::fs::remove_file(p);
    }
}

/// Removes a folder, but only while it is empty (`rmdir` fails otherwise, and on a link): the folders a run made itself.
fn remove_empty_dir(p: &Path) {
    let _ = std::fs::remove_dir(p);
}

/// `..` or `.` inside a path: never followed by a step (the lexical "inside the root" check could be fooled by it).
fn has_dots(p: &Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

/// Can the file be taken now, or does another program have it open for writing (a download, a save in progress)? A read lease
/// (`F_SETLEASE`, `F_RDLCK`) is refused with `EAGAIN` exactly while some process has the file open for writing; it is taken and given
/// back at once. Where a lease cannot be had at all (not the owner, a network or FUSE file system) nobody can tell: free.
fn free_to_take(path: &Path) -> bool {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let f = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(path) {
        Ok(f) => f,
        // (a lease another program holds, Samba's say)
        Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => return false,
        Err(_) => return true,
    };
    // SAFETY: fcntl on a descriptor we hold, with an integer argument.
    let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) };
    if r == 0 {
        // SAFETY: as above.
        unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN)
}

/// The checks every step passes just before it runs (the plan may be minutes old). Not followed: a link is refused as a link.
fn inspect(step: &Step, opts: &RunOptions) -> Result<(), Why> {
    let src = &step.source;
    if has_dots(src) || has_dots(&step.root) {
        return Err(Why::OutsideRoot);
    }
    let meta = std::fs::symlink_metadata(src).map_err(|_| Why::Gone)?;
    if meta.file_type().is_symlink() {
        return Err(Why::Link);
    }
    if !meta.file_type().is_file() {
        return Err(Why::NotAFile);
    }
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if is_hidden_name(&name) {
        return Err(Why::Hidden);
    }
    if is_partial_download(&name) {
        return Err(Why::Partial);
    }
    let parent = src.parent().map(norm).unwrap_or_default();
    let root = norm(&step.root);
    if !(parent == root || (step.subfolders && is_inside(&parent, &root))) {
        return Err(Why::OutsideRoot);
    }
    // a hidden or linked folder between the watched folder and the file (.git, .stversions ...) puts the file out of bounds, as it
    // does in a scan
    if let Some(why) = bad_ancestor(src, &root) {
        return Err(why);
    }
    // not the file that was planned any more
    let modified = meta.mtime() * 1000 + meta.mtime_nsec() / 1_000_000;
    if step.modified_ms > 0 && (meta.len() != step.size || (modified - step.modified_ms).abs() > 1000) {
        return Err(Why::Changed);
    }
    if !free_to_take(src) {
        return Err(Why::InUse);
    }
    if opts.automatic {
        // (ctime too: a download renamed to its final name a moment ago has an old mtime but a new ctime)
        let changed = meta.ctime() * 1000 + meta.ctime_nsec() / 1_000_000;
        let newest = modified.max(changed).max(time_ms(meta.created()));
        if opts.now_ms - newest < SETTLE_MS {
            return Err(Why::TooYoung);
        }
    }
    Ok(())
}

/// The folders from the file's own up to (not including) the watched folder: any that is hidden or a link makes the file off
/// limits.
fn bad_ancestor(src: &Path, root_norm: &str) -> Option<Why> {
    let mut cur = src.parent();
    while let Some(dir) = cur {
        let n = norm(dir);
        if n == root_norm || !is_inside(&n, root_norm) {
            break;
        }
        match std::fs::symlink_metadata(dir) {
            Ok(m) => {
                if m.file_type().is_symlink() {
                    return Some(Why::Link);
                }
                if dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                    return Some(Why::Hidden);
                }
            }
            Err(_) => return Some(Why::Gone),
        }
        cur = dir.parent();
    }
    None
}

/// Makes `dir` and its missing parents, one `mkdir` each (it never follows a link at the name it makes; a name that appeared
/// meanwhile is accepted only when it is a real folder, and is not counted as made). The existing part of the path is the folder the
/// user chose and is taken as it resolves. Each folder made has its parent fsynced at once, so every new level is durable before any
/// source is removed. The ones made go into `created`, outermost first.
fn ensure_dir(dir: &Path, created: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut cur = dir;
    loop {
        match std::fs::metadata(cur) {
            Ok(m) => {
                if !m.is_dir() {
                    return Err(std::io::Error::other(tx("The destination is not a folder: a file has the same name")));
                }
                break;
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            Err(_) => {
                // (a dangling link is "not found" when followed, but holds the name: it is not made over)
                if std::fs::symlink_metadata(cur).is_ok() {
                    return Err(std::io::Error::other(tx("The destination is not a folder: a file has the same name")));
                }
                missing.push(cur.to_path_buf());
                match cur.parent() {
                    Some(p) if !p.as_os_str().is_empty() => cur = p,
                    _ => break,
                }
            }
        }
    }
    for d in missing.into_iter().rev() {
        match std::fs::create_dir(&d) {
            Ok(()) => {
                created.push(d.clone());
                // the new folder's entry made durable in its parent: with nested new folders on a file system without a journal
                // (vfat) only the innermost would be written by the file's own folder fsync, and a source removed after that could
                // end up as a lost cluster chain
                if let Some(p) = d.parent().filter(|p| !p.as_os_str().is_empty()) {
                    sync_dir(p)?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

static TOKENS: AtomicU64 = AtomicU64::new(1);

/// Runs the steps. `progress(done, total, name)` is called before each one; `cancel` is looked at between steps. Every step ends in
/// exactly one of: the record (moved or recycled), `skipped` (with the reason), `failed` (with the message), or not reached
/// (`cancelled`, `deferred_by_cap`).
pub fn run(steps: &[Step], opts: &RunOptions, recycler: &dyn Recycler, progress: &dyn Fn(usize, usize, &str), cancel: &AtomicBool) -> Report {
    let mut rep = Report { record: Record { token: TOKENS.fetch_add(1, Ordering::Relaxed), ..Record::default() }, ..Report::default() };
    let take = steps.len().min(opts.cap);
    rep.deferred_by_cap = steps.len() - take;
    let mut bin: Vec<&Step> = Vec::new();
    for (i, st) in steps[..take].iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            rep.cancelled = true;
            break;
        }
        let name = st.source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        progress(i, take, &name);
        if let Err(why) = inspect(st, opts) {
            rep.skipped.push(Skip { path: st.source.clone(), why });
            continue;
        }
        match &st.dest {
            Dest::Recycle => {
                if !recycler.can_recycle(&st.source) {
                    rep.skipped.push(Skip { path: st.source.clone(), why: Why::NoRecycleBin });
                } else if !recycler.bin_takes(&st.source) {
                    rep.skipped.push(Skip { path: st.source.clone(), why: Why::BinRefuses });
                } else {
                    bin.push(st);
                }
            }
            Dest::Move(dest) => match do_move(&st.source, dest, &mut rep.record.created_dirs) {
                Ok(done) => rep.record.moves.push((st.source.clone(), done)),
                Err(MoveErr::Changed) => rep.skipped.push(Skip { path: st.source.clone(), why: Why::Changed }),
                Err(MoveErr::InUse) => rep.skipped.push(Skip { path: st.source.clone(), why: Why::InUse }),
                Err(e) => rep.failed.push(Failure { path: st.source.clone(), message: e.to_string() }),
            },
        }
    }
    // The bin goes last, in one go, which can be long after the first check (copies to other devices in between): every file is
    // looked at once more right before it is sent.
    let mut checked: Vec<&Step> = Vec::new();
    if !rep.cancelled {
        for st in bin {
            match inspect(st, opts) {
                Ok(()) => checked.push(st),
                Err(why) => rep.skipped.push(Skip { path: st.source.clone(), why }),
            }
        }
    }
    if !checked.is_empty() && !rep.cancelled {
        let paths: Vec<PathBuf> = checked.iter().map(|s| s.source.clone()).collect();
        progress(take, take, "");
        match recycler.recycle(&paths) {
            Ok(pairs) => {
                for p in &paths {
                    if !pairs.iter().any(|(orig, _)| norm(orig) == norm(p)) {
                        rep.failed.push(Failure { path: p.clone(), message: tx("Could not be sent to the Recycle Bin").to_string() });
                    }
                }
                rep.record.recycled = pairs;
            }
            Err(e) => {
                for p in paths {
                    rep.failed.push(Failure { path: p, message: format!("{e:#}") });
                }
            }
        }
    }
    progress(take, take, "");
    rep
}

/// Moves one file; a name that turns out to be taken (someone else was faster than the plan) gets a number. Returns the path it
/// ended up at. Folders made for a move that did not happen are taken away again (innermost first, only while empty).
fn do_move(src: &Path, dest: &Path, created: &mut Vec<PathBuf>) -> Result<PathBuf, MoveErr> {
    let made_before = created.len();
    let r = move_into(src, dest, created);
    if r.is_err() {
        for d in created.drain(made_before..).rev() {
            remove_empty_dir(&d);
        }
    }
    r
}

fn move_into(src: &Path, dest: &Path, created: &mut Vec<PathBuf>) -> Result<PathBuf, MoveErr> {
    if has_dots(dest) || dest.file_name().is_none() {
        return Err(MoveErr::Io(std::io::Error::other(tx("The destination is not a folder: a file has the same name"))));
    }
    if let Some(dir) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_dir(dir, created).map_err(|e| MoveErr::Io(std::io::Error::other(format!("{}: {e}", tx("Could not create the destination folder")))))?;
    }
    move_file(src, dest, true)
}

// TYPE-COPY(rf-win organize.rs:570)
#[derive(Debug, Clone, Default)]
pub struct UndoReport {
    pub restored: usize,
    pub failed: Vec<Failure>,
    /// (old path, stamp) of each file put back: for [`Record::put_back`].
    pub put_back: Vec<(PathBuf, Stamp)>,
}

/// Puts the moved files back to their exact old paths (newest first) and removes the folders the run made, innermost first and only
/// while they are empty. A file that is gone, that is no longer a regular file, or whose old place has been taken in the meantime is
/// left where it is and listed; nothing is ever replaced and nothing gets a number. The Recycle Bin part of the record is for the
/// caller (it restores through the trash).
pub fn undo_moves(rec: &Record) -> UndoReport {
    let mut out = UndoReport::default();
    for (from, to) in rec.moves.iter().rev() {
        let fail = |out: &mut UndoReport, m: &str| out.failed.push(Failure { path: to.clone(), message: m.to_string() });
        match std::fs::symlink_metadata(to) {
            Err(_) => {
                fail(&mut out, tx("The file is gone"));
                continue;
            }
            // (a folder or a link holds the name now: not what was moved, never moved back)
            Ok(m) if !m.file_type().is_file() => {
                fail(&mut out, tx("Not a file"));
                continue;
            }
            Ok(_) => {}
        }
        if exists(from) {
            fail(&mut out, tx("Another file is in its old place"));
            continue;
        }
        if let Some(dir) = from.parent().filter(|p| !p.as_os_str().is_empty()) {
            // (the run's source folder may have gone meanwhile; these are not the run's folders and stay)
            let _ = ensure_dir(dir, &mut Vec::new());
        }
        match move_file(to, from, false) {
            Ok(_) => {
                out.restored += 1;
                if let Some(s) = stamp(from) {
                    out.put_back.push((from.clone(), s));
                }
            }
            Err(MoveErr::Taken) => fail(&mut out, tx("Another file is in its old place")),
            Err(e) => fail(&mut out, &e.to_string()),
        }
    }
    for d in rec.created_dirs.iter().rev() {
        // (fails while anything is inside, and on a link: that is wanted)
        remove_empty_dir(d);
    }
    out
}

// TYPE-COPY(rf-win organize.rs, RedoReport)
#[derive(Debug, Clone, Default)]
pub struct RedoReport {
    pub record: Record,
    pub skipped: Vec<Skip>,
    pub failed: Vec<Failure>,
}

/// Does the record again (after an undo), as rf-win's `redo`: the same moves to the same paths (a target name that is taken is
/// listed and left alone, never replaced, never numbered), the same files to the trash. Only a file that is still the one the undo
/// put back ([`check_put_back`]) is moved or trashed; anything else is skipped with the reason. Only ever the trash: a file whose
/// device has none is skipped, never deleted. `record` holds only what was done again, with the files' new places in the trash.
pub fn redo(rec: &Record, recycler: &dyn Recycler) -> RedoReport {
    let mut out = RedoReport { record: Record { token: rec.token, created_dirs: rec.created_dirs.clone(), ..Record::default() }, ..RedoReport::default() };
    let mut created = Vec::new();
    for (from, to) in &rec.moves {
        let fail = |out: &mut RedoReport, m: &str| out.failed.push(Failure { path: from.clone(), message: m.to_string() });
        if let Err(why) = check_put_back(rec, from) {
            out.skipped.push(Skip { path: from.clone(), why });
            continue;
        }
        if exists(to) {
            fail(&mut out, tx("The file could not be moved"));
            continue;
        }
        if let Some(dir) = to.parent().filter(|p| !p.as_os_str().is_empty())
            && let Err(e) = ensure_dir(dir, &mut created)
        {
            fail(&mut out, &format!("{}: {e}", tx("Could not create the destination folder")));
            continue;
        }
        match move_file(from, to, false) {
            Ok(_) => out.record.moves.push((from.clone(), to.clone())),
            Err(MoveErr::Changed) => out.skipped.push(Skip { path: from.clone(), why: Why::NotPutBack }),
            Err(MoveErr::InUse) => out.skipped.push(Skip { path: from.clone(), why: Why::InUse }),
            Err(e) => fail(&mut out, &e.to_string()),
        }
    }
    for d in created {
        if !out.record.created_dirs.contains(&d) {
            out.record.created_dirs.push(d);
        }
    }
    let mut send = Vec::new();
    for (orig, _) in &rec.recycled {
        let why = match check_put_back(rec, orig) {
            Err(why) => Some(why),
            Ok(()) if !recycler.can_recycle(orig) => Some(Why::NoRecycleBin),
            Ok(()) if !recycler.bin_takes(orig) => Some(Why::BinRefuses),
            Ok(()) => None,
        };
        match why {
            Some(why) => out.skipped.push(Skip { path: orig.clone(), why }),
            None => send.push(orig.clone()),
        }
    }
    if !send.is_empty() {
        match recycler.recycle(&send) {
            Ok(pairs) => {
                for p in &send {
                    if !pairs.iter().any(|(orig, _)| norm(orig) == norm(p)) {
                        out.failed.push(Failure { path: p.clone(), message: tx("Could not be sent to the Recycle Bin").to_string() });
                    }
                }
                out.record.recycled = pairs;
            }
            Err(e) => {
                for p in send {
                    out.failed.push(Failure { path: p, message: format!("{e:#}") });
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------- facts (read only)

fn time_ms(t: std::io::Result<std::time::SystemTime>) -> i64 {
    t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64)
}

/// Hidden on Linux: a leading dot (there is no system attribute).
fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

/// The fact of a regular file `dir/name` whose own metadata (`lstat`) is `m`. `None` for anything that is not a regular file
/// (a folder, a link, a FIFO, a socket, a device node).
fn fact_of(dir: &Path, name: &str, m: &std::fs::Metadata, classify: fn(&str) -> FileKind) -> Option<FileFact> {
    if !m.file_type().is_file() {
        return None;
    }
    let modified = m.mtime() * 1000 + m.mtime_nsec() / 1_000_000;
    let created = time_ms(m.created());
    let a = if is_hidden_name(name) { attrs::HIDDEN } else { 0 };
    // (Entry gives the extension exactly as a listing has it: lower case)
    let e = Entry::new(name, EntryKind::File, m.len(), modified, created, a);
    let path = dir.join(name);
    let mut f = FileFact::new(path.clone(), m.len(), modified, created, classify(&e.ext));
    f.hidden = e.is_hidden() || e.is_system();
    // a `.desktop` link file is the shortcut here: a link to a rule's own destination stays where it is
    if &*e.ext == "desktop" {
        f.link_target = crate::shortcut::resolve(&path).ok().map(|i| i.target).filter(|t| !t.as_os_str().is_empty());
    }
    Some(f)
}

/// Every file of `root` (and of the folders below it, with `subfolders`) as facts. Links are neither listed nor entered; hidden
/// folders and the app's own folders are skipped; at most 24 levels down. `cancelled` is polled between folders and every 4096
/// entries.
pub fn scan(root: &Path, subfolders: bool, classify: fn(&str) -> FileKind, protected: &ProtectedPaths, cancelled: &dyn Fn() -> bool) -> Vec<FileFact> {
    let mut facts = Vec::new();
    let mut stack: Vec<(PathBuf, u32)> = vec![(root.to_path_buf(), 0)];
    'dirs: while let Some((dir, depth)) = stack.pop() {
        if cancelled() {
            break;
        }
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                log::debug!("organize scan {}: {e}", dir.display());
                continue;
            }
        };
        let mut subdirs = Vec::new();
        for (i, item) in rd.enumerate() {
            if i % 4096 == 4095 && cancelled() {
                break 'dirs;
            }
            let Ok(item) = item else { break };
            let raw = item.file_name();
            // (a name that is not UTF-8 cannot be named again exactly by a step: left alone)
            let Some(name) = raw.to_str() else { continue };
            // (DirEntry::metadata is an lstat: a link is seen as a link)
            let Ok(m) = item.metadata() else { continue };
            let t = m.file_type();
            if t.is_dir() {
                if subfolders && depth < 24 && !is_hidden_name(name) {
                    subdirs.push(dir.join(name));
                }
            } else if let Some(f) = fact_of(&dir, name, &m, classify) {
                facts.push(f);
            }
        }
        for d in subdirs {
            if !protected.is_app_file(&d) {
                stack.push((d, depth + 1));
            }
        }
    }
    facts
}

/// Facts for some names of one folder (what a folder watcher reported): one `lstat` each; names that are gone, folders, links and
/// special files drop out. The cost does not depend on the folder's size.
pub fn facts_for_names(dir: &Path, names: &[String], classify: fn(&str) -> FileKind) -> Vec<FileFact> {
    let mut out = Vec::new();
    for n in names {
        if n.is_empty() || n == "." || n == ".." || n.contains(['/', '\0']) {
            continue;
        }
        if let Ok(m) = std::fs::symlink_metadata(dir.join(n))
            && let Some(f) = fact_of(dir, n, &m, classify)
        {
            out.push(f);
        }
    }
    out
}

/// The same for full paths (the watcher of a folder with its subfolders).
pub fn facts_for_paths(paths: &[PathBuf], classify: fn(&str) -> FileKind) -> Vec<FileFact> {
    let mut out = Vec::new();
    for p in paths {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name().and_then(|n| n.to_str())) else { continue };
        out.extend(facts_for_names(dir, &[name.to_string()], classify));
    }
    out
}

/// Can the folder be opened to list its files? `None`: yes. Otherwise the reason, from the system (a folder that was renamed, a
/// drive that is not mounted, no access): a run over such a folder must not pass for "nothing matches".
pub fn folder_problem(root: &Path) -> Option<String> {
    std::fs::read_dir(root).err().map(|e| e.to_string())
}

/// Does something exist at `p` (a file, a folder, a broken link)? Not followed.
pub fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway folder under the test's own temp dir (the run sets `TMPDIR` to a fresh one).
    pub(super) struct Dir(pub PathBuf);
    impl Dir {
        pub fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("leaf-organize-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        pub fn p(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
        pub fn write(&self, rel: &str, body: &str) -> PathBuf {
            let p = self.p(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
            p
        }
        pub fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(self.p(rel)).unwrap()
        }
        pub fn names(&self, rel: &str) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(self.p(rel)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn step(d: &Dir, src: &Path, dest: Dest) -> Step {
        Step { source: src.to_path_buf(), dest, rule_id: 1, rule_name: "r".into(), root: d.0.clone(), subfolders: false, size: 0, modified_ms: 0 }
    }

    pub(super) struct NoBin;
    impl Recycler for NoBin {
        fn can_recycle(&self, _: &Path) -> bool {
            false
        }
        fn recycle(&self, _: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
            panic!("must not be asked")
        }
    }

    pub(super) fn go(steps: &[Step]) -> Report {
        run(steps, &RunOptions::manual(0), &NoBin, &|_, _, _| {}, &AtomicBool::new(false))
    }

    #[test]
    fn a_taken_target_name_is_never_replaced() {
        let d = Dir::new("taken");
        let a = d.write("a.txt", "new");
        d.write("hedef/a.txt", "old");
        d.write("hedef/a (2).txt", "old2");
        let link = d.p("l.txt");
        std::os::unix::fs::symlink(d.p("hedef/a.txt"), &link).unwrap();
        let rep = go(&[step(&d, &a, Dest::Move(d.p("hedef/a.txt"))), step(&d, &link, Dest::Move(d.p("hedef/l.txt")))]);
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert_eq!(rep.record.moves, [(a.clone(), d.p("hedef/a (3).txt"))]);
        assert_eq!(rep.skipped, [Skip { path: link.clone(), why: Why::Link }]);
        assert_eq!((d.read("hedef/a.txt"), d.read("hedef/a (2).txt"), d.read("hedef/a (3).txt")), ("old".into(), "old2".into(), "new".into()));
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "a link is never moved");
        // the move to another device (copy, check, place without replacing, then remove the source), run on one device here
        let b = d.write("b.txt", "bee");
        assert_eq!(move_by_copy(&b, &d.p("hedef/a.txt"), true).unwrap(), d.p("hedef/a (4).txt"));
        assert_eq!(d.read("hedef/a (4).txt"), "bee");
        assert!(!exists(&b));
        // not numbered (an undo): the taken name stays theirs, the source stays whole, no copy is left behind
        let c = d.write("c.txt", "sea");
        assert!(matches!(move_by_copy(&c, &d.p("hedef/a.txt"), false), Err(MoveErr::Taken)));
        assert!(matches!(move_file(&c, &d.p("hedef/a.txt"), false), Err(MoveErr::Taken)));
        assert_eq!((d.read("c.txt"), d.read("hedef/a.txt")), ("sea".into(), "old".into()));
        assert_eq!(d.names("hedef"), ["a (2).txt", "a (3).txt", "a (4).txt", "a.txt"]);
        // a file where a destination folder would have to be: a failure, nothing made, the file stays
        let rep = go(&[step(&d, &c, Dest::Move(d.p("hedef/a.txt/c.txt")))]);
        assert_eq!(rep.failed.len(), 1);
        assert!(rep.record.created_dirs.is_empty() && exists(&c));
    }

    #[test]
    fn an_unlink_that_errors_after_it_took_effect_keeps_the_copy() {
        let d = Dir::new("lost-reply");
        std::fs::create_dir_all(d.p("hedef")).unwrap();
        // the source is really gone, but the unlink says EIO (an NFS reply lost, a FUSE connection dropped)
        let a = d.write("a.txt", "only");
        let liar = |p: &Path| -> std::io::Result<()> {
            std::fs::remove_file(p)?;
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        };
        assert_eq!(move_by_copy_with(&a, &d.p("hedef/a.txt"), true, &liar).unwrap(), d.p("hedef/a.txt"));
        assert_eq!(d.read("hedef/a.txt"), "only", "the copy is the file now: it stays");
        assert!(!exists(&a));
        // an unlink that really failed: the copy is taken back, the source is whole
        let b = d.write("b.txt", "bee");
        let refuse = |_: &Path| -> std::io::Result<()> { Err(std::io::Error::from_raw_os_error(libc::EACCES)) };
        assert!(move_by_copy_with(&b, &d.p("hedef/b.txt"), true, &refuse).is_err());
        assert_eq!(d.read("b.txt"), "bee");
        assert_eq!(d.names("hedef"), ["a.txt"]);
    }

    #[test]
    fn a_source_opened_for_writing_during_the_copy_is_kept_and_the_copy_goes() {
        let d = Dir::new("writer");
        std::fs::create_dir_all(d.p("hedef")).unwrap();
        let a = d.write("db.sqlite", "pages");
        // a program has it open for writing but has not written yet (the size and times still match the copy); move_by_copy runs
        // no `inspect`, so this is the writer that turned up after the step's first check
        let writer = std::fs::OpenOptions::new().write(true).open(&a).unwrap();
        assert!(matches!(move_by_copy(&a, &d.p("hedef/db.sqlite"), true), Err(MoveErr::InUse)));
        assert_eq!(d.read("db.sqlite"), "pages");
        assert!(d.names("hedef").is_empty(), "the copy is taken back, no .part left");
        // the run reports it as skipped, in use (retried later)
        let rep = go(&[step(&d, &a, Dest::Move(d.p("hedef/db.sqlite")))]);
        assert_eq!(rep.skipped, [Skip { path: a.clone(), why: Why::InUse }]);
        drop(writer);
        assert_eq!(move_by_copy(&a, &d.p("hedef/db.sqlite"), true).unwrap(), d.p("hedef/db.sqlite"));
        assert!(!exists(&a));
    }

    #[test]
    fn undo_restores_exactly_and_leaves_a_taken_path_alone() {
        let d = Dir::new("undo");
        let a = d.write("a.txt", "A");
        let b = d.write("b.txt", "B");
        let rep = go(&[step(&d, &a, Dest::Move(d.p("hedef/sub/a.txt"))), step(&d, &b, Dest::Move(d.p("hedef/sub/b.txt")))]);
        assert_eq!(rep.record.moves.len(), 2, "{rep:?}");
        assert_eq!(rep.record.created_dirs, [d.p("hedef"), d.p("hedef/sub")]);
        // somebody puts a new b.txt where the old one was
        d.write("b.txt", "intruder");
        let u = undo_moves(&rep.record);
        assert_eq!(u.restored, 1);
        assert_eq!(u.failed.len(), 1);
        assert_eq!(u.failed[0].path, d.p("hedef/sub/b.txt"));
        assert_eq!((d.read("a.txt"), d.read("b.txt"), d.read("hedef/sub/b.txt")), ("A".into(), "intruder".into(), "B".into()));
        assert!(exists(&d.p("hedef/sub")), "a folder that is not empty stays");
        // the intruder goes; a second undo puts b back and the emptied folders the run made go
        std::fs::remove_file(&b).unwrap();
        let u2 = undo_moves(&rep.record);
        assert_eq!((u2.restored, u2.failed.len()), (1, 1), "a is gone from the destination now: listed, nothing else");
        assert_eq!(d.read("b.txt"), "B");
        assert!(!exists(&d.p("hedef")));
        // redo: the same moves to the same paths; a taken target is listed and left alone
        d.write("hedef/sub/b.txt", "theirs");
        let rec = Record { put_back: [u.put_back, u2.put_back].concat(), ..rep.record.clone() };
        let r = redo(&rec, &NoBin);
        assert_eq!((r.record.moves.len(), r.failed.len()), (1, 1), "{r:?}");
        assert_eq!((d.read("hedef/sub/a.txt"), d.read("hedef/sub/b.txt"), d.read("b.txt")), ("A".into(), "theirs".into(), "B".into()));
    }

    /// A bin that is a folder inside the test's own folder: no real trash is touched.
    struct FakeBin(PathBuf);
    impl Recycler for FakeBin {
        fn can_recycle(&self, _: &Path) -> bool {
            true
        }
        fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
            std::fs::create_dir_all(&self.0)?;
            let mut out = Vec::new();
            for p in paths {
                let to = self.0.join(p.file_name().unwrap());
                std::fs::rename(p, &to)?;
                out.push((p.clone(), to));
            }
            Ok(out)
        }
    }

    /// What the app's undo does with the fake bin: moves back, files out of the bin, the record learns what was put back.
    fn undo_all(rec: &Record) -> Record {
        let u = undo_moves(rec);
        assert!(u.failed.is_empty(), "{u:?}");
        let mut put_back = u.put_back;
        for (orig, bin) in &rec.recycled {
            std::fs::rename(bin, orig).unwrap();
            put_back.push((orig.clone(), stamp(orig).unwrap()));
        }
        Record { put_back, ..rec.clone() }
    }

    /// A run that moves a.txt and recycles b.tmpx, then its undo.
    fn run_and_undo(d: &Dir) -> Record {
        let a = d.write("a.txt", "A");
        let b = d.write("b.tmpx", "B");
        let bin = FakeBin(d.p("bin"));
        let rep = run(&[step(d, &a, Dest::Move(d.p("hedef/a.txt"))), step(d, &b, Dest::Recycle)], &RunOptions::manual(0), &bin, &|_, _, _| {}, &AtomicBool::new(false));
        assert_eq!((rep.record.moves.len(), rep.record.recycled.len()), (1, 1), "{rep:?}");
        let rec = undo_all(&rep.record);
        assert_eq!(rec.put_back.len(), 2);
        rec
    }

    #[test]
    fn redo_acts_only_on_the_files_the_undo_put_back() {
        let d = Dir::new("redo-same");
        let rec = run_and_undo(&d);
        let r = redo(&rec, &FakeBin(d.p("bin")));
        assert!(r.skipped.is_empty() && r.failed.is_empty(), "{r:?}");
        assert_eq!(d.read("hedef/a.txt"), "A");
        assert!(!exists(&d.p("b.tmpx")));
        // a record that does not say what the undo put back: nothing is touched
        let d = Dir::new("redo-unverified");
        let rec = Record { put_back: Vec::new(), ..run_and_undo(&d) };
        let r = redo(&rec, &FakeBin(d.p("bin")));
        assert_eq!(r.skipped, [Skip { path: d.p("a.txt"), why: Why::Unverified }, Skip { path: d.p("b.tmpx"), why: Why::Unverified }]);
        assert_eq!(r.record.count(), 0);
        assert!(exists(&d.p("a.txt")) && exists(&d.p("b.tmpx")) && !exists(&d.p("hedef/a.txt")));
    }

    #[test]
    fn redo_leaves_a_file_that_appeared_at_the_path_alone() {
        let d = Dir::new("redo-newcomer");
        let rec = run_and_undo(&d);
        std::fs::remove_file(d.p("a.txt")).unwrap();
        std::fs::remove_file(d.p("b.tmpx")).unwrap();
        d.write("a.txt", "mine, longer");
        d.write("b.tmpx", "mine too");
        let r = redo(&rec, &FakeBin(d.p("bin")));
        assert_eq!(r.skipped, [Skip { path: d.p("a.txt"), why: Why::NotPutBack }, Skip { path: d.p("b.tmpx"), why: Why::NotPutBack }]);
        assert!(r.failed.is_empty() && r.record.count() == 0, "{r:?}");
        assert_eq!((d.read("a.txt"), d.read("b.tmpx")), ("mine, longer".into(), "mine too".into()));
    }

    #[test]
    fn redo_on_a_device_without_a_trash_skips_and_never_deletes() {
        let d = Dir::new("redo-nobin");
        let rec = run_and_undo(&d);
        let r = redo(&rec, &NoBin);
        assert_eq!(r.skipped, [Skip { path: d.p("b.tmpx"), why: Why::NoRecycleBin }]);
        assert!(r.record.recycled.is_empty() && r.record.moves.len() == 1, "{r:?}");
        assert_eq!(d.read("b.tmpx"), "B");
    }

    #[test]
    fn redo_records_the_new_places_in_the_trash_for_the_next_undo() {
        let d = Dir::new("redo-newbin");
        let rec = run_and_undo(&d);
        let r = redo(&rec, &FakeBin(d.p("bin2")));
        assert!(r.skipped.is_empty() && r.failed.is_empty(), "{r:?}");
        assert_eq!(r.record.token, rec.token);
        assert_eq!(r.record.recycled, [(d.p("b.tmpx"), d.p("bin2/b.tmpx"))]);
        assert!(r.record.put_back.is_empty());
        let again = undo_all(&r.record);
        assert_eq!((d.read("a.txt"), d.read("b.tmpx")), ("A".into(), "B".into()));
        assert_eq!(again.put_back.len(), 2);
    }

    #[test]
    fn recycle_round_trip_through_the_trash() {
        // only ever a private trash: the run sets XDG_DATA_HOME to a fresh folder under TMPDIR; anything else and the test does nothing
        let tmp = std::env::temp_dir();
        let Some(data) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.starts_with(&tmp) && tmp != Path::new("/tmp")) else {
            eprintln!("skipped: XDG_DATA_HOME is not a private folder under a private TMPDIR");
            return;
        };
        let d = Dir::new("bin");
        let x = d.write("x.tmpx", "X");
        let keep = d.write("keep.txt", "K");
        let t = Arc::new(crate::fileops::Tracker::new(Box::new(|_, _, _| {}), Default::default()));
        let bin = ShellRecycler { tracker: t };
        assert!(bin.can_recycle(&x));
        let rep = run(&[step(&d, &x, Dest::Recycle)], &RunOptions::manual(0), &bin, &|_, _, _| {}, &AtomicBool::new(false));
        assert!(rep.failed.is_empty() && rep.skipped.is_empty(), "{rep:?}");
        assert_eq!(rep.record.recycled, [(x.clone(), data.join("Trash/files/x.tmpx"))]);
        assert!(!exists(&x) && exists(&keep));
        // what the app's undo does: the record's trash path is a listed item, and it comes back to its old place
        let key = rep.record.recycled[0].1.to_string_lossy().into_owned();
        let items: Vec<_> = crate::recycle::list().unwrap().into_iter().filter(|i| i.parsing_path == key).collect();
        assert_eq!(items.len(), 1);
        crate::recycle::restore(&items).unwrap();
        assert_eq!(d.read("x.tmpx"), "X");
        assert!(crate::recycle::list().unwrap().iter().all(|i| i.parsing_path != key));
    }
}
