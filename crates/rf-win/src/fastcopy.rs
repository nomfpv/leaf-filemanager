//! Our own copy / move engine: many files at once with `CopyFile2` (attributes, times and
//! alternate data streams come along), instead of the shell engine's one-file-at-a-time
//! pipeline. Names that already exist at the destination are ours to handle too (like Files):
//! folders merge, and every clashing file is put to the user once, in one list (replace, skip
//! or keep both).
//!
//! * Moves on one volume are renames (instant); onto another volume a copy, after which each
//!   source file is deleted only once its copy checks out.
//! * Every file is copied to a temporary name first and renamed at the end, so a name only ever
//!   holds a whole file, and a failed or cancelled "Replace" never costs the file that was there.
//! * Small files are spread over folders: threads writing into the same folder wait on its
//!   lock (20 000 files: ~3 400/s in folder order, ~6 500/s spread).
//! * Pause, a speed limit and byte-accurate progress run in CopyFile2's progress callback.
//! * Crash-safe: the planned job list goes to a journal (synced to disk) before the first byte
//!   is copied, and finished files are recorded as they complete. If the app dies mid-copy,
//!   [`interrupted`] finds the job on the next start and [`resume`] carries it on with the same
//!   decisions (conflicts aren't asked again); every file the journal or the destination says
//!   is done is re-checked against its source before it's skipped. A file at a destination that
//!   is not known as the job's own is never replaced: both are kept.
//!
//! Left to the shell engine, so behavior stays Explorer's where it matters: items containing
//! links / junctions, a folder into itself, paths that aren't plain file system paths, and
//! files that fail here (access denied, in use, …) — retried through the shell at the end,
//! which can ask for elevation.
//!
//! Blocking: call from a worker thread.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Storage::FileSystem::{
    COPY_FILE_FAIL_IF_EXISTS, COPY_FILE_RESTARTABLE, COPYFILE2_CALLBACK_CHUNK_FINISHED, COPYFILE2_EXTENDED_PARAMETERS, COPYFILE2_MESSAGE,
    COPYFILE2_MESSAGE_ACTION, COPYFILE2_PROGRESS_CANCEL, COPYFILE2_PROGRESS_CONTINUE, CopyFile2, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAGS_AND_ATTRIBUTES, GetFileAttributesW, MOVE_FILE_FLAGS, MOVEFILE_REPLACE_EXISTING, MoveFileExW, SetFileAttributesW,
};
use windows::core::PCWSTR;

use crate::fileops::{Tracker, Transfer};
use crate::wide::{long_path, verbatim};

/// Files above this size are copied unbuffered (no point filling the cache with them).
/// Files above this size are started first (they set the pace; small ones fill the gaps).
const BIG: u64 = 8 << 20;
/// With a journal, files above this size are copied restartably (Windows keeps the progress in
/// the target), so a copy cut off by a crash carries on mid-file instead of starting over. The
/// bookkeeping costs about 30 % (1 GB: 364 ms against 285 ms), and a file under 2 GB copies
/// again in about a second, so only the files where carrying on saves real time use it.
const RESTARTABLE_MIN: u64 = 2 << 30;
/// A rename counts like this many bytes of progress.
const RENAME_WEIGHT: u64 = 64 << 10;

// (the data types are defined once for every system in leaf-common)
pub use leaf_common::fastcopy::{Conflict, Interrupted, Resolve, Stayed, Verify};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Copy,
    Rename,
}

/// One file to copy, or one item to rename into place.
#[derive(Clone, Debug)]
struct Job {
    src: PathBuf,
    dst: PathBuf,
    size: u64,
    op: Op,
    /// The destination exists and is to be replaced.
    replace: bool,
    /// A restartable copy cut off earlier: carry it on where it stopped.
    resume: bool,
    /// The source's size and time when planned ([`stamp`]): after a cut, what tells that the file
    /// at the destination is the one this job took away.
    meta: Option<(u64, i64)>,
    /// The file the user chose to replace, as it was when they answered: after a cut only that
    /// very file may still be replaced.
    old: Option<(u64, i64)>,
}

fn stamp(len: u64, time: Option<SystemTime>) -> (u64, i64) {
    (len, time.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as i64))
}

/// [`stamp`] of what lies on the disk (a folder's size counts as 0).
fn stamp_of(m: &std::fs::Metadata) -> (u64, i64) {
    stamp(if m.is_dir() { 0 } else { m.len() }, m.modified().ok())
}

/// What a transfer will do, worked out before anything is written.
#[derive(Default)]
struct Plan {
    /// Folders to create (copies), parents first.
    dirs: Vec<PathBuf>,
    jobs: Vec<Job>,
    conflicts: Vec<(Conflict, Job)>,
    /// (source, destination) of every whole new folder tree: undone as one, if the job made it.
    roots: Vec<(PathBuf, PathBuf)>,
    /// (source folder, its new copy): attributes are copied once the contents are in.
    new_dirs: Vec<(PathBuf, PathBuf)>,
    /// Source folders whose contents are taken file by file (moves remove them when empty).
    src_dirs: Vec<PathBuf>,
    /// Top-level sources for the shell engine.
    whole: Vec<PathBuf>,
    /// Destination paths this plan writes (lowercase), so "keep both" picks a free name.
    taken: HashSet<String>,
}

/// What tells a file or folder apart from every other one.
struct Identity {
    serial: u32,
    index: u64,
    /// `\\?\Volume{...}`: known for local volumes only, a share has none.
    volume: Option<String>,
    /// The path the system itself gives it, lowercase.
    name: Option<String>,
    size: u64,
    written: (u32, u32),
}

/// Volume serial and file index alone are not proof: a cloned disk or a copied virtual disk carries both, and its files were then
/// neither asked about nor copied while the job said it was done.
fn one_and_the_same(a: &Identity, b: &Identity) -> bool {
    if (a.serial, a.index) != (b.serial, b.index) {
        return false;
    }
    // (a server that gives no file ids: every file of it would be every other; reached by two names, only size and time are left)
    if a.index == 0 {
        return a.name.is_some() && a.name == b.name || a.volume.is_none() && b.volume.is_none() && (a.size, a.written) == (b.size, b.written);
    }
    match (&a.volume, &b.volume) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        // two shares (or two names of one): the same file has the same size and time whichever way it is reached
        (None, None) => a.name == b.name || (a.size, a.written) == (b.size, b.written),
        // a local path and the same place through its share
        _ => true,
    }
}

fn identity(p: &Path) -> Option<Identity> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GETFINALPATHNAMEBYHANDLE_FLAGS, GetFileInformationByHandle, GetFinalPathNameByHandleW, VOLUME_NAME_DOS, VOLUME_NAME_GUID,
    };
    // (std opens long paths and resolves `..`; no access rights needed, folders too)
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(verbatim(p))
        .ok()?;
    let h = HANDLE(f.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(h, &mut info) }.ok()?;
    let path = |flags: GETFINALPATHNAMEBYHANDLE_FLAGS| {
        let mut buf = vec![0u16; 32 * 1024];
        let n = unsafe { GetFinalPathNameByHandleW(h, &mut buf, flags) } as usize;
        (n > 0 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n]).to_lowercase())
    };
    Some(Identity {
        serial: info.dwVolumeSerialNumber,
        index: u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
        volume: path(VOLUME_NAME_GUID).and_then(|s| s.find('}').map(|end| s[..=end].to_string())),
        name: path(VOLUME_NAME_DOS),
        size: u64::from(info.nFileSizeHigh) << 32 | u64::from(info.nFileSizeLow),
        written: (info.ftLastWriteTime.dwHighDateTime, info.ftLastWriteTime.dwLowDateTime),
    })
}

/// The volume's and the item's number, where the file system gives one: the same after a rename (not on FAT).
pub fn file_id(p: &Path) -> Option<(u64, u64)> {
    identity(p).filter(|i| i.index != 0).map(|i| (u64::from(i.serial), i.index))
}

/// Whether two paths are the same file or folder.
fn same_file(a: &Path, b: &Path) -> bool {
    matches!((identity(a), identity(b)), (Some(x), Some(y)) if one_and_the_same(&x, &y))
}

fn key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

fn is_reparse(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

/// A link or junction somewhere in the tree: the shell copes with those.
struct HasLink;

impl Plan {
    /// Plans one top-level source; on a link inside it, nothing of it is kept and it goes to
    /// the shell whole.
    fn top(&mut self, src: &Path, dest_dir: &Path, rename: bool) {
        let Some(name) = src.file_name() else {
            self.whole.push(src.to_path_buf());
            return;
        };
        let dst = dest_dir.join(name);
        let meta = match std::fs::symlink_metadata(verbatim(src)) {
            Ok(m) if !is_reparse(&m) => m,
            _ => {
                self.whole.push(src.to_path_buf());
                return;
            }
        };
        // a folder into itself or below itself: the shell refuses it with its own message
        if meta.is_dir() && inside(dest_dir, src) {
            self.whole.push(src.to_path_buf());
            return;
        }
        let mut sub = Plan { taken: std::mem::take(&mut self.taken), ..Default::default() };
        match sub.visit(src, &dst, &meta, rename) {
            Ok(()) => {
                self.taken = std::mem::take(&mut sub.taken);
                self.dirs.extend(sub.dirs);
                self.jobs.extend(sub.jobs);
                self.conflicts.extend(sub.conflicts);
                self.roots.extend(sub.roots);
                self.new_dirs.extend(sub.new_dirs);
                self.src_dirs.extend(sub.src_dirs);
            }
            Err(HasLink) => {
                // drop what it reserved
                let mut taken = std::mem::take(&mut sub.taken);
                for j in sub.jobs.iter().chain(sub.conflicts.iter().map(|c| &c.1)) {
                    taken.remove(&key(&j.dst));
                }
                for d in &sub.dirs {
                    taken.remove(&key(d));
                }
                self.taken = taken;
                self.whole.push(src.to_path_buf());
            }
        }
    }

    fn visit(&mut self, src: &Path, dst: &Path, meta: &std::fs::Metadata, rename: bool) -> Result<(), HasLink> {
        // already planned by another source of this transfer (same name from two folders)
        if self.taken.contains(&key(dst)) {
            let free = self.free_name(dst, meta.is_dir());
            return self.visit(src, &free, meta, rename);
        }
        let there = std::fs::symlink_metadata(verbatim(dst)).ok();
        // the destination IS the source, reached by another path (Z: and \\nas\share, a
        // junction, subst): nothing to do. As a conflict, "Replace" wrote the file over itself
        // and a move then deleted the "source", the only copy.
        if there.is_some() && same_file(src, dst) {
            return Ok(());
        }
        match there {
            None if rename => {
                self.taken.insert(key(dst));
                self.jobs.push(Job { src: src.into(), dst: dst.into(), size: RENAME_WEIGHT, op: Op::Rename, replace: false, resume: false, meta: Some(stamp_of(meta)), old: None });
            }
            None if meta.is_dir() => self.new_tree(src, dst)?,
            None => {
                self.taken.insert(key(dst));
                self.jobs.push(Job { src: src.into(), dst: dst.into(), size: meta.len(), op: Op::Copy, replace: false, resume: false, meta: Some(stamp_of(meta)), old: None });
            }
            // folder onto folder: merge, item by item. (`is_dir` is false for a link or junction, never merged into; a OneDrive
            // folder is a reparse point too but a real folder, and was put to the user as a clash whose "Keep both" doubled it.)
            Some(d) if meta.is_dir() && d.is_dir() => {
                self.src_dirs.push(src.into());
                let rd = std::fs::read_dir(verbatim(src)).map_err(|_| HasLink)?;
                for e in rd.flatten() {
                    let child = src.join(e.file_name());
                    let m = std::fs::symlink_metadata(verbatim(&child)).map_err(|_| HasLink)?;
                    if is_reparse(&m) {
                        return Err(HasLink);
                    }
                    self.visit(&child, &dst.join(e.file_name()), &m, rename)?;
                }
            }
            Some(d) => {
                use std::os::windows::fs::MetadataExt;
                let c = Conflict {
                    src: src.into(),
                    dst: dst.into(),
                    src_dir: meta.is_dir(),
                    dst_dir: d.is_dir(),
                    src_size: if meta.is_dir() { 0 } else { meta.len() },
                    dst_size: if d.is_dir() { 0 } else { d.file_size() },
                    src_time: meta.modified().ok(),
                    dst_time: d.modified().ok(),
                };
                if meta.is_dir() {
                    // walked now, so a link inside is found before anything is asked
                    check_tree(src)?;
                }
                let size = if rename { RENAME_WEIGHT } else { meta.len() };
                self.conflicts.push((c, Job { src: src.into(), dst: dst.into(), size, op: if rename { Op::Rename } else { Op::Copy }, replace: false, resume: false, meta: Some(stamp_of(meta)), old: None }));
            }
        }
        Ok(())
    }

    /// A whole new folder: its folders and files (copies).
    fn new_tree(&mut self, src: &Path, dst: &Path) -> Result<(), HasLink> {
        self.taken.insert(key(dst));
        self.roots.push((src.into(), dst.into()));
        self.dirs.push(dst.into());
        self.new_dirs.push((src.into(), dst.into()));
        let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
        while let Some((from, to)) = stack.pop() {
            let rd = std::fs::read_dir(verbatim(&from)).map_err(|_| HasLink)?;
            for e in rd.flatten() {
                let m = e.metadata().map_err(|_| HasLink)?;
                if is_reparse(&m) {
                    return Err(HasLink);
                }
                let (a, b) = (from.join(e.file_name()), to.join(e.file_name()));
                if m.is_dir() {
                    self.dirs.push(b.clone());
                    self.new_dirs.push((a.clone(), b.clone()));
                    stack.push((a, b));
                } else {
                    self.jobs.push(Job { src: a, dst: b, size: m.len(), op: Op::Copy, replace: false, resume: false, meta: Some(stamp_of(&m)), old: None });
                }
            }
        }
        Ok(())
    }

    /// Applies the user's answers to the conflicts.
    fn resolve(&mut self, answers: &[Resolve]) {
        let conflicts = std::mem::take(&mut self.conflicts);
        for ((c, mut job), r) in conflicts.into_iter().zip(answers.iter().copied()) {
            let r = if r == Resolve::Replace && c.mismatched() { Resolve::KeepBoth } else { r };
            match r {
                Resolve::Skip => {}
                Resolve::Replace => {
                    job.replace = true;
                    job.old = Some(stamp(c.dst_size, c.dst_time));
                    self.jobs.push(job);
                }
                Resolve::KeepBoth => {
                    let dst = self.free_name(&c.dst, c.src_dir);
                    if job.op == Op::Rename || !c.src_dir {
                        self.taken.insert(key(&dst));
                        self.jobs.push(Job { dst, ..job });
                    } else {
                        // (checked for links while planning; one that appeared since leaves the folder out)
                        let _ = self.new_tree(&c.src, &dst);
                    }
                }
            }
        }
    }

    /// "name (2).ext", "name (3).ext", … : the first that neither exists nor is planned.
    fn free_name(&self, dst: &Path, is_dir: bool) -> PathBuf {
        let dir = dst.parent().unwrap_or(Path::new(""));
        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 && !is_dir => (name[..i].to_string(), name[i..].to_string()),
            _ => (name.clone(), String::new()),
        };
        (2..)
            .map(|n| dir.join(format!("{stem} ({n}){ext}")))
            .find(|p| !self.taken.contains(&key(p)) && std::fs::symlink_metadata(verbatim(p)).is_err())
            .expect("a free name")
    }
}

/// Errors if there is a link or junction anywhere under `dir`.
fn check_tree(dir: &Path) -> Result<(), HasLink> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(verbatim(&d)).map_err(|_| HasLink)?.flatten() {
            let m = e.metadata().map_err(|_| HasLink)?;
            if is_reparse(&m) {
                return Err(HasLink);
            }
            if m.is_dir() {
                stack.push(d.join(e.file_name()));
            }
        }
    }
    Ok(())
}

/// Plans `sources` into `dest_dir`: what goes where, and what clashes.
fn plan(sources: &[PathBuf], dest_dir: &Path, rename: bool) -> Plan {
    let mut p = Plan::default();
    for s in sources {
        p.top(s, dest_dir, rename);
    }
    p
}

/// Big files first, then the rest taken from each folder in turn.
fn order(jobs: Vec<Job>) -> Vec<Job> {
    let (mut big, small): (Vec<Job>, Vec<Job>) = jobs.into_iter().partition(|j| j.size >= BIG);
    big.sort_by_key(|j| std::cmp::Reverse(j.size));
    let mut folders: Vec<std::collections::VecDeque<Job>> = Vec::new();
    let mut at: std::collections::HashMap<PathBuf, usize> = Default::default();
    for j in small {
        let parent = j.dst.parent().map(Path::to_path_buf).unwrap_or_default();
        let ix = *at.entry(parent).or_insert_with(|| {
            folders.push(Default::default());
            folders.len() - 1
        });
        folders[ix].push_back(j);
    }
    let mut out = big;
    loop {
        let before = out.len();
        for q in folders.iter_mut() {
            if let Some(j) = q.pop_front() {
                out.push(j);
            }
        }
        if out.len() == before {
            break;
        }
    }
    out
}

/// Progress, pause, speed limit and cancel, shared by the copy threads.
struct Run<'a> {
    tracker: &'a Tracker,
    /// In temporary names (".name.<tag>.rfpart"): the journal's id (the same when the job is
    /// resumed, so a restartable copy finds its partial file again), else the process id.
    tag: String,
    /// Journaled: big files are copied restartably.
    restartable: bool,
    total: u64,
    done: AtomicU64,
    /// Turned non-zero to stop CopyFile2 (it removes the partial file).
    cancel: AtomicI32,
    /// Speed limit clock: (since, bytes counted since then).
    clock: Mutex<(Instant, u64)>,
    last_report: Mutex<Instant>,
}

impl Run<'_> {
    fn cancelled(&self) -> bool {
        if self.tracker.cancel.load(Ordering::Relaxed) {
            self.cancel.store(1, Ordering::Relaxed);
        }
        self.cancel.load(Ordering::Relaxed) != 0
    }

    /// Blocks while paused; the paused time doesn't count against the speed limit.
    fn wait_if_paused(&self) {
        if !self.tracker.paused.load(Ordering::Relaxed) {
            return;
        }
        let from = Instant::now();
        while self.tracker.paused.load(Ordering::Relaxed) && !self.cancelled() {
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut c = self.clock.lock().unwrap();
        c.0 += from.elapsed();
    }

    fn add(&self, bytes: u64, name: Option<&Path>) {
        self.done.fetch_add(bytes, Ordering::Relaxed);
        let limit = self.tracker.limit.load(Ordering::Relaxed);
        if limit > 0 {
            let wait = {
                let mut c = self.clock.lock().unwrap();
                c.1 += bytes;
                let due = Duration::from_secs_f64(c.1 as f64 / limit as f64);
                due.saturating_sub(c.0.elapsed())
            };
            if !wait.is_zero() {
                std::thread::sleep(wait.min(Duration::from_millis(500)));
            }
        }
        let mut last = self.last_report.lock().unwrap();
        if last.elapsed() >= Duration::from_millis(50) {
            *last = Instant::now();
            drop(last);
            self.report(name);
        }
    }

    fn report(&self, name: Option<&Path>) {
        let d = self.done.load(Ordering::Relaxed).min(self.total);
        let permille = (d as u128 * 1000 / self.total.max(1) as u128) as u32;
        // the bytes first: the interface reads them when the report below reaches it
        self.tracker.bytes.set(d, self.total);
        (self.tracker.on_progress)(1000, permille, name.and_then(|n| n.file_name()).map(|n| n.to_string_lossy().into_owned()));
    }
}

/// CopyFile2's per-file callback context.
struct FileCtx<'a> {
    run: &'a Run<'a>,
    name: &'a Path,
    sent: Cell<u64>,
}

unsafe extern "system" fn on_chunk(msg: *const COPYFILE2_MESSAGE, ctx: *const core::ffi::c_void) -> COPYFILE2_MESSAGE_ACTION {
    // SAFETY: CopyFile2 calls back on the copying thread while `ctx` (a FileCtx on that
    // thread's stack) is alive.
    let (msg, ctx) = unsafe { (&*msg, &*(ctx as *const FileCtx)) };
    if msg.Type == COPYFILE2_CALLBACK_CHUNK_FINISHED {
        let total = unsafe { msg.Info.ChunkFinished.uliTotalBytesTransferred };
        let delta = total.saturating_sub(ctx.sent.replace(total));
        ctx.run.add(delta, Some(ctx.name));
    }
    ctx.run.wait_if_paused();
    if ctx.run.cancelled() { COPYFILE2_PROGRESS_CANCEL } else { COPYFILE2_PROGRESS_CONTINUE }
}

/// `restart`: carry on a restartable copy into an existing partial `dst`.
fn copy_file(src: &Path, dst: &Path, size: u64, run: &Run, restart: bool) -> windows::core::Result<()> {
    let (s, d) = (long_path(src), long_path(dst));
    // Buffered, like Explorer: unbuffered writes of big files measured twice as slow
    // (1 GB: 755 ms against Windows' 348 ms; buffered 285 against 265).
    let mut flags = if restart { 0 } else { COPY_FILE_FAIL_IF_EXISTS.0 };
    if run.restartable && size >= RESTARTABLE_MIN {
        flags |= COPY_FILE_RESTARTABLE.0;
    }
    let ctx = FileCtx { run, name: src, sent: Cell::new(0) };
    let params = COPYFILE2_EXTENDED_PARAMETERS {
        dwSize: std::mem::size_of::<COPYFILE2_EXTENDED_PARAMETERS>() as u32,
        dwCopyFlags: windows::Win32::Storage::FileSystem::COPYFILE_FLAGS(flags),
        pfCancel: run.cancel.as_ptr() as *mut windows_core::BOOL,
        pProgressRoutine: Some(on_chunk),
        pvCallbackContext: &ctx as *const FileCtx as *mut core::ffi::c_void,
    };
    let r = unsafe { CopyFile2(PCWSTR(s.as_ptr()), PCWSTR(d.as_ptr()), Some(&params)) };
    // whatever the callback didn't count (an empty file reports no chunk)
    run.add(size.max(1).saturating_sub(ctx.sent.get()), None);
    r
}

/// Moves `from` over `to` (replacing it when asked), clearing a read-only flag in the way.
fn move_into_place(from: &Path, to: &Path, replace: bool) -> windows::core::Result<()> {
    let (f, t) = (long_path(from), long_path(to));
    let flags = if replace { MOVEFILE_REPLACE_EXISTING } else { MOVE_FILE_FLAGS(0) };
    let r = unsafe { MoveFileExW(PCWSTR(f.as_ptr()), PCWSTR(t.as_ptr()), flags) };
    if r.is_err() && replace {
        unsafe {
            let a = GetFileAttributesW(PCWSTR(t.as_ptr()));
            if a != u32::MAX && a & FILE_ATTRIBUTE_READONLY.0 != 0 {
                let _ = SetFileAttributesW(PCWSTR(t.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(a & !FILE_ATTRIBUTE_READONLY.0));
                return MoveFileExW(PCWSTR(f.as_ptr()), PCWSTR(t.as_ptr()), flags);
            }
        }
    }
    r
}

/// The temporary name next to `dst` that its copy is written to. A name too long for that is
/// replaced by a hash of it (FNV-1a: fixed, so a part from before an app update is found again).
fn part_name(dst: &Path, tag: &str) -> PathBuf {
    let mut name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // (bytes: a share or WSL limits a name to 255 of them)
    if name.len() + tag.len() + 9 > 255 {
        let h = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3));
        name = format!("{h:016x}");
    }
    dst.with_file_name(format!(".{name}.{tag}.rfpart"))
}

/// A copy into `to`; a resumed one carries on, and starts over if Windows can't (the partial
/// file is removed first).
fn copy_or_resume(j: &Job, to: &Path, run: &Run) -> windows::core::Result<()> {
    if j.resume && std::fs::symlink_metadata(verbatim(to)).is_ok() {
        match copy_file(&j.src, to, j.size, run, true) {
            Ok(()) => {
                log::info!("fastcopy: carried on {} where it stopped", j.dst.display());
                return Ok(());
            }
            Err(e) if run.cancelled() => return Err(e),
            Err(e) => {
                log::info!("fastcopy: resume of {} failed ({e}), copying it again", j.dst.display());
                let _ = crate::fastdelete::remove_file(to);
            }
        }
    }
    copy_file(&j.src, to, j.size, run, false)
}

/// Whether a copy into a WSL distribution drops the download mark Windows writes beside it (Settings > Files & folders). Set by
/// the app before each transfer.
pub static DROP_WSL_ZONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether `p` is inside a WSL distribution (`\\wsl.localhost\<distro>` or `\\wsl$\<distro>`, also in the `\\?\UNC\` spelling).
pub fn on_wsl(p: &Path) -> bool {
    let s = p.to_string_lossy().to_lowercase();
    let s = s.strip_prefix(r"\\?\unc\").or_else(|| s.strip_prefix(r"\\")).unwrap_or("");
    s.starts_with(r"wsl.localhost\") || s.starts_with(r"wsl$\")
}

/// The files the download mark becomes beside `file` on a WSL drive, in both spellings.
///
/// WHY (a user on Discord, 2026-11-20: "Automatically delete Zone.Identifier files that Windows creates after every new file is
/// copied into a WSL drive"): CopyFile2 brings a downloaded file's `Zone.Identifier` stream along. A WSL distribution's file system
/// has no streams, so its file server stores the stream as a file of its own named "file:Zone.Identifier", which Windows lists with
/// the colon as U+F03A (the private-use stand-in WSL gives characters Windows names can't have). Both spellings are tried: the
/// stream's own (the file server maps it to that file) and the listed one.
fn wsl_zone_files(file: &Path) -> [PathBuf; 2] {
    let mut a = file.as_os_str().to_owned();
    a.push(":Zone.Identifier");
    let mut b = file.as_os_str().to_owned();
    b.push("\u{F03A}Zone.Identifier");
    [PathBuf::from(a), PathBuf::from(b)]
}

/// Removes the download mark's file beside a copy that landed on a WSL drive, when the setting asks for it.
fn drop_wsl_zone(dst: &Path) {
    if !DROP_WSL_ZONE.load(Ordering::Relaxed) || !on_wsl(dst) {
        return;
    }
    for f in wsl_zone_files(dst) {
        if std::fs::remove_file(&f).is_ok() {
            log::info!("fastcopy: dropped the download mark beside {}", dst.display());
            break;
        }
    }
}

/// One job; `Err` = leave it to the shell.
fn run_job(j: &Job, run: &Run) -> windows::core::Result<()> {
    let r = run_job_inner(j, run);
    if r.is_ok() && j.op == Op::Copy {
        drop_wsl_zone(&j.dst);
    }
    r
}

fn run_job_inner(j: &Job, run: &Run) -> windows::core::Result<()> {
    match j.op {
        Op::Rename => {
            let r = move_into_place(&j.src, &j.dst, j.replace);
            run.add(j.size, Some(&j.src));
            r
        }
        Op::Copy => {
            let tmp = part_name(&j.dst, &run.tag);
            if !j.resume {
                let _ = crate::fastdelete::remove_file(&tmp);
            }
            // without "replace" the rename fails on a name that appeared meanwhile
            copy_or_resume(j, &tmp, run)
                .and_then(|_| move_into_place(&tmp, &j.dst, j.replace))
                .inspect(|_| {
                    // a WSL drive keeps the download mark as a file of its own: it follows its file
                    if on_wsl(&j.dst) {
                        let _ = std::fs::rename(&wsl_zone_files(&tmp)[1], &wsl_zone_files(&j.dst)[1]);
                    }
                })
                .inspect_err(|_| {
                    let _ = crate::fastdelete::remove_file(&tmp);
                })
        }
    }
}

/// What a transfer did here: undo pairs, files copied (source, copy), and what is left for
/// the shell.
#[derive(Default)]
pub struct Outcome {
    /// Only what really was done, never the plan.
    pub undo: Vec<(PathBuf, PathBuf)>,
    /// Single files that failed here, and folders that could not be made: (source, planned destination).
    pub failed: Vec<(PathBuf, PathBuf)>,
    /// Top-level sources the shell should transfer whole.
    pub whole: Vec<PathBuf>,
    copied: Vec<(PathBuf, PathBuf)>,
    src_dirs: Vec<PathBuf>,
    cancelled: bool,
    /// A folder that could not be made under another name than its source's (the shell would
    /// not keep that name): the job's error.
    broken: Option<(PathBuf, std::io::Error)>,
}

/// Plans, asks about conflicts, journals the plan and runs a transfer with our engine (`rename`
/// = a move on one volume). Everything it can't do is in the returned leftovers. The journal is
/// returned open: the caller closes it once `finish` is done (a crash before that leaves it).
fn execute(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: &Tracker, threads: usize, rename: bool) -> (Outcome, Option<Jr>) {
    let mut p = plan(sources, dest_dir, rename);
    if !p.conflicts.is_empty() {
        let list: Vec<Conflict> = p.conflicts.iter().map(|c| c.0.clone()).collect();
        let answers = match &tracker.ask {
            Some(ask) => ask(&list),
            None => Some(vec![Resolve::KeepBoth; list.len()]),
        };
        match answers {
            Some(a) => p.resolve(&a),
            None => return (Outcome { cancelled: true, ..Default::default() }, None),
        }
    }
    p.jobs = order(std::mem::take(&mut p.jobs));
    let jr = journal_start(kind, rename, tracker.verify_mode(), sources, dest_dir, &p);
    let n = p.jobs.len();
    let out = run_jobs(p, tracker, threads, jr.as_ref().map(|j| (j, (0..n).collect::<Vec<_>>())), Vec::new());
    (out, jr)
}

/// Creates the plan's folders and runs its jobs (already ordered) on `threads` threads.
/// `journal`: where finished jobs are recorded, with each job's index in the journal.
/// `already`: (source, copy) pairs done before (a resumed job), checked and finished like the
/// rest.
fn run_jobs(mut p: Plan, tracker: &Tracker, threads: usize, mut journal: Option<(&Jr, Vec<usize>)>, already: Vec<(PathBuf, PathBuf)>) -> Outcome {
    // the folders this run made, and the top ones it could not make (parents come first)
    let mut made: HashSet<&Path> = HashSet::new();
    let mut bad: Vec<(&Path, std::io::Error)> = Vec::new();
    let under = |bad: &[(&Path, std::io::Error)], p: &Path| bad.iter().any(|(b, _)| p.starts_with(b));
    for d in &p.dirs {
        if under(&bad, d) {
            continue;
        }
        match std::fs::create_dir(verbatim(d)) {
            Ok(()) => {
                made.insert(d);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && std::fs::metadata(verbatim(d)).is_ok_and(|m| m.is_dir()) => {}
            Err(e) => {
                log::warn!("fastcopy: mkdir {}: {e}", d.display());
                bad.push((d, e));
            }
        }
    }
    // nothing under a missing folder is run: the folder fails as a whole, and its sources stay
    let mut jobs = std::mem::take(&mut p.jobs);
    if !bad.is_empty() {
        if let Some((_, ix)) = &mut journal {
            let mut keep = jobs.iter().map(|j| !under(&bad, &j.dst));
            ix.retain(|_| keep.next().unwrap_or(true));
        }
        jobs.retain(|j| !under(&bad, &j.dst));
    }
    let tag = journal.as_ref().and_then(|(jr, _)| jr.path.file_stem()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| {
        // (a number per run as well: two jobs writing one name must not share a part)
        static N: AtomicUsize = AtomicUsize::new(0);
        format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
    });
    let run = Run {
        tracker,
        tag,
        restartable: journal.is_some(),
        total: jobs.iter().map(|j| j.size.max(1)).sum::<u64>().max(1),
        done: AtomicU64::new(0),
        cancel: AtomicI32::new(0),
        clock: Mutex::new((Instant::now(), 0)),
        last_report: Mutex::new(Instant::now() - Duration::from_secs(1)),
    };
    let next = AtomicUsize::new(0);
    let failed = Mutex::new(Vec::new());
    let done = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..threads.clamp(1, jobs.len().max(1)) {
            s.spawn(|| {
                loop {
                    run.wait_if_paused();
                    if run.cancelled() {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(j) = jobs.get(i) else { return };
                    match run_job(j, &run) {
                        Ok(()) => {
                            done.lock().unwrap().push(i);
                            if let Some((jr, ix)) = &journal {
                                jr.done(ix[i]);
                            }
                        }
                        Err(e) => {
                            if !run.cancelled() {
                                log::info!("fastcopy: {} → shell ({e})", j.src.display());
                                failed.lock().unwrap().push(i);
                            }
                        }
                    }
                }
            });
        }
    });
    run.report(None);
    if let Some((jr, _)) = &journal {
        jr.sync();
    }
    let cancelled = run.cancelled();
    // folder attributes (hidden, read-only, …) once their contents are in
    for (src, dst) in &p.new_dirs {
        if under(&bad, dst) {
            continue;
        }
        // (a source folder that goes after a move: listed here, never found by walking later)
        p.src_dirs.push(src.clone());
        if let Ok(m) = std::fs::metadata(verbatim(src)) {
            use std::os::windows::fs::MetadataExt;
            let w = long_path(dst);
            unsafe {
                let _ = SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(m.file_attributes()));
            }
        }
    }
    let mut failed: Vec<(PathBuf, PathBuf)> = failed
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|i| (jobs[i].src.clone(), jobs[i].dst.clone()))
        .collect();
    let mut broken = None;
    for (d, e) in bad {
        let src = p.new_dirs.iter().find(|(_, x)| x == d).map(|(s, _)| s);
        match (src, d.parent()) {
            (Some(s), Some(_)) if s.file_name() == d.file_name() => failed.push((s.clone(), d.to_path_buf())),
            _ => {
                broken.get_or_insert((d.to_path_buf(), e));
            }
        }
    }
    let mut done = done.into_inner().unwrap();
    done.sort_unstable();
    // undo: the whole folders this run made (all that is in them came from it), and every finished
    // file or rename outside those
    let mut undo: Vec<(PathBuf, PathBuf)> = p.roots.iter().filter(|(_, d)| made.contains(d.as_path())).cloned().collect();
    let roots: HashSet<PathBuf> = undo.iter().map(|(_, d)| d.clone()).collect();
    let finished = already.iter().map(|(s, d)| (s, d)).chain(done.iter().map(|&i| (&jobs[i].src, &jobs[i].dst)));
    undo.extend(finished.filter(|(_, d)| !d.ancestors().skip(1).any(|a| roots.contains(a))).map(|(s, d)| (s.clone(), d.clone())));
    let mut copied = already;
    copied.extend(done.into_iter().filter(|&i| jobs[i].op == Op::Copy).map(|i| (jobs[i].src.clone(), jobs[i].dst.clone())));
    Outcome { undo, failed, whole: p.whole, copied, src_dirs: p.src_dirs, cancelled, broken }
}

/// The refusal of a transfer only the system's engine could do, for a tracker that is limited to ours.
const OWN_ONLY: &str = "Only the system's copy engine could do this (another drive kind, a network path, or a copy into the same folder), and it is not used here";

/// Copies `sources` into `dest_dir` in parallel (conflicts as `tracker.ask` says; without it
/// both are kept). Returns the undo pairs and the leftovers for the shell.
pub fn copy(sources: &[PathBuf], dest_dir: &Path, tracker: &Tracker, threads: usize) -> Outcome {
    let (out, jr) = execute(Transfer::Copy, sources, dest_dir, tracker, threads, false);
    if let Some(j) = jr {
        j.close();
    }
    out
}

/// Whether [`transfer`] does this with our engine, which waits while paused (the shell's does not).
pub fn own_engine(sources: &[PathBuf], dest_dir: &Path) -> bool {
    // pasting where the items already are ("x - Copy"), and anything not on a plain file system
    // path: the shell's way
    !sources.iter().all(|s| s.parent() == Some(dest_dir)) && local_fs(dest_dir) && sources.iter().all(|s| local_fs(s))
}

/// Copy or move with our engine where it can, the shell engine for the rest. Returns like
/// `fileops::transfer_tracked`; undo pairs land in `tracker.results`. A verification failure
/// is an `Err` (the copies stay).
pub fn transfer(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    if !own_engine(sources, dest_dir) {
        if tracker.own_engine_only {
            anyhow::bail!("{}", OWN_ONLY);
        }
        return crate::fileops::transfer_tracked(kind, sources, dest_dir, tracker);
    }
    let (here, there): (Vec<PathBuf>, Vec<PathBuf>) = sources.iter().cloned().partition(|s| kind == Transfer::Move && same_volume(s, dest_dir));
    let mut ok = true;
    if !here.is_empty() {
        let (out, jr) = execute(Transfer::Move, &here, dest_dir, &tracker, 4, true);
        let r = finish(Transfer::Move, dest_dir, &tracker, out);
        if let Some(j) = jr {
            j.close();
        }
        ok &= r?;
    }
    if !there.is_empty() && !tracker.cancel.load(Ordering::Relaxed) {
        let threads = threads_for(&there, dest_dir);
        let (out, jr) = execute(kind, &there, dest_dir, &tracker, threads, false);
        let r = finish(kind, dest_dir, &tracker, out);
        if let Some(j) = jr {
            j.close();
        }
        ok &= r?;
    }
    for s in sources {
        if let Some(p) = s.parent() {
            crate::shell::notify_updated(p);
        }
    }
    crate::shell::notify_updated(dest_dir);
    Ok(ok && !tracker.cancel.load(Ordering::Relaxed))
}

/// After our engine: the shell for the leftovers, verification, and for moves the removal of
/// what was moved. A move's undo pairs are settled however this ends.
fn finish(kind: Transfer, dest_dir: &Path, tracker: &Arc<Tracker>, out: Outcome) -> anyhow::Result<bool> {
    let before = tracker.results.lock().unwrap().len();
    let mut files = if kind == Transfer::Move { out.copied.clone() } else { Vec::new() };
    let r = finish_pairs(kind, dest_dir, tracker, out, &mut files);
    if kind == Transfer::Move {
        settle_moved(&mut tracker.results.lock().unwrap(), before, &files);
    }
    r
}

/// Of a move's pairs from `from` on, keeps those whose source is really gone (a cancel, a copy that did not check out or a source
/// that could not be removed leaves it: moving the copy "back" would go onto the original). A folder whose source is still there is
/// replaced by those of its `files` that left.
fn settle_moved(pairs: &mut Vec<(PathBuf, PathBuf)>, from: usize, files: &[(PathBuf, PathBuf)]) {
    let gone = |p: &Path| std::fs::symlink_metadata(verbatim(p)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    for (src, dst) in pairs.split_off(from.min(pairs.len())) {
        if gone(&src) {
            pairs.push((src, dst));
        } else if std::fs::symlink_metadata(verbatim(&src)).is_ok_and(|m| m.is_dir()) {
            pairs.extend(files.iter().filter(|(s, _)| s.starts_with(&src) && gone(s)).cloned());
        }
    }
}

/// [`finish`]'s work; `files` also gets what the shell did inside a folder that has a pair of its own.
fn finish_pairs(kind: Transfer, dest_dir: &Path, tracker: &Arc<Tracker>, out: Outcome, files: &mut Vec<(PathBuf, PathBuf)>) -> anyhow::Result<bool> {
    tracker.results.lock().unwrap().extend(out.undo.iter().cloned());
    if out.cancelled || tracker.cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    // our byte counting is over: what follows (the shell's leftovers, the check, the removal of
    // a move's sources) reports other units on this tracker, and a byte count left standing at
    // its last value would read as a speed of 0 with no time left while the percentage moves
    tracker.bytes.set(0, 0);
    let mut ok = true;
    // Leftovers go to the shell's engine. With no shell it refuses them, and our engine has ALREADY copied the rest: the refusal is
    // counted and the verification and (for a move) the removal of the verified sources still happen, then the user is told how many
    // items are left (`PartlyDone`), instead of being told nothing changed while the copies sit at the destination.
    let mut left = 0usize;
    if tracker.own_engine_only {
        // (an agent's job: nothing goes to the shell; what is left is counted, and no shell can follow a link or ask to replace)
        left += out.whole.len() + out.failed.len();
        ok &= out.whole.is_empty() && out.failed.is_empty();
    } else if !out.whole.is_empty() {
        ok &= absorb_no_shell(crate::fileops::transfer_tracked(kind, &out.whole, dest_dir, tracker.clone()), out.whole.len(), &mut left)?;
    }
    // failed single files: one shell call per destination folder, and a call apart for those planned under another name than
    // their own ("keep both"): the shell gets that name, under the source's it could replace the very file that was to be kept
    let mut by_dir: Vec<(PathBuf, bool, Vec<(PathBuf, String)>)> = Vec::new();
    for (f, to) in &out.failed {
        let (Some(d), Some(name)) = (to.parent(), to.file_name()) else { continue };
        let renamed = f.file_name() != Some(name);
        let name = name.to_string_lossy().into_owned();
        // (a name the shell would cut short is not handed over)
        if renamed && !tracker.own_engine_only && name.ends_with(['.', ' ']) {
            left += 1;
            ok = false;
            continue;
        }
        match by_dir.iter_mut().find(|(x, r, _)| x == d && *r == renamed) {
            Some((_, _, v)) => v.push((f.clone(), name)),
            None => by_dir.push((d.to_path_buf(), renamed, vec![(f.clone(), name)])),
        }
    }
    if tracker.own_engine_only {
        by_dir.clear();
    }
    for (d, renamed, items) in by_dir {
        let (fs, names): (Vec<PathBuf>, Vec<String>) = items.into_iter().unzip();
        // (a tracker of its own: its progress is not the job's; what it did is undone like the rest)
        let mut t = Tracker::new(Box::new(|_, _, _| {}), tracker.cancel.clone());
        // ("Pause" holds these too)
        t.paused = tracker.paused.clone();
        let t = Arc::new(t);
        let r = if renamed { crate::fileops::transfer_named(kind, &fs, &names, &d, t.clone()) } else { crate::fileops::transfer_tracked(kind, &fs, &d, t.clone()) };
        let pairs = std::mem::take(&mut *t.results.lock().unwrap());
        // (inside a whole new folder the folder's own pair covers it)
        let covered = |to: &Path| out.undo.iter().any(|(_, d)| to.starts_with(d));
        let (inside, outside): (Vec<_>, Vec<_>) = pairs.into_iter().partition(|(_, to)| covered(to));
        files.extend(inside);
        tracker.results.lock().unwrap().extend(outside);
        ok &= absorb_no_shell(r, fs.len(), &mut left)?;
    }
    // checks: asked for, or a move about to delete its sources
    let mode = match (tracker.verify_mode(), kind) {
        (Verify::Off, Transfer::Move) => Verify::Quick,
        (m, _) => m,
    };
    // (as each source was before it was compared: what is written to from here on keeps it)
    let seen: std::collections::HashMap<&Path, (u64, i64)> =
        if kind == Transfer::Move { out.copied.iter().filter_map(|(s, _)| Some((s.as_path(), stamp_at(s)?))).collect() } else { Default::default() };
    let bad = check(&out.copied, mode, tracker);
    wait_while_paused(tracker);
    if tracker.cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let mut left_behind = None;
    if kind == Transfer::Move {
        // only sources whose copy checked out go; skipped and failed ones stay
        let bad_set: HashSet<&PathBuf> = bad.iter().collect();
        let pairs: Vec<(PathBuf, PathBuf)> = out.copied.iter().filter(|(s, _)| !bad_set.contains(s)).cloned().collect();
        let verified: Vec<PathBuf> = pairs.iter().map(|(s, _)| s.clone()).collect();
        // folders emptied by the move: merged ones, and whole ones copied across volumes
        let mut dirs: Vec<PathBuf> = out.src_dirs.clone();
        dirs.sort_by_key(|d| d.components().count());
        dirs.dedup();
        if !crate::fastdelete::remove_verified(&verified, &dirs, &|s| seen.get(s).is_some_and(|was| stamp_at(s) == Some(*was))) {
            left_behind = stayed(&pairs, &dirs);
        }
    }
    if !bad.is_empty() {
        let names: Vec<String> = bad.iter().take(5).filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
        anyhow::bail!("{}: {} ({})", NOT_VERIFIED, bad.len(), names.join(", "));
    }
    if let Some((dir, e)) = out.broken {
        let what = format!("{}: {e}", dir.display());
        return Err(anyhow::Error::new(e).context(what));
    }
    if left > 0 {
        let op = if kind == Transfer::Copy { crate::engine_guard::Op::Copy } else { crate::engine_guard::Op::Move };
        return Err(crate::engine_guard::PartlyDone { op, left: Some(left) }.into());
    }
    if let Some(left_behind) = left_behind {
        return Err(left_behind.into());
    }
    Ok(ok)
}

/// What of a move's originals is still there: files, or folders left empty (a folder with something in it stays by design, for
/// what was skipped or failed).
fn stayed(files: &[(PathBuf, PathBuf)], dirs: &[PathBuf]) -> Option<Stayed> {
    let there = |p: &Path| std::fs::symlink_metadata(verbatim(p)).is_ok();
    let files: Vec<(PathBuf, PathBuf)> = files.iter().filter(|(s, _)| there(s)).cloned().collect();
    let dirs: Vec<PathBuf> = dirs.iter().filter(|d| there(d)).cloned().collect();
    let empty = dirs.iter().any(|d| std::fs::read_dir(verbatim(d)).is_ok_and(|mut r| r.next().is_none()));
    (!files.is_empty() || empty).then_some(Stayed { files, dirs, journal: None })
}

/// Size and time of the item itself, for "still the one that was compared".
fn stamp_at(p: &Path) -> Option<(u64, i64)> {
    std::fs::symlink_metadata(verbatim(p)).ok().map(|m| stamp_of(&m))
}

/// The second try for a move's originals: each is removed only while it is still, byte for byte, what its copy holds. Answers
/// the pairs that are moved now and what still stays.
pub fn remove_left(left: &Stayed) -> (Vec<(PathBuf, PathBuf)>, Option<Stayed>) {
    let mut removed = Vec::new();
    // one at a time, compared and gone at once: comparing all of them first left time to edit one that then went anyway
    for (src, dst) in &left.files {
        let was = stamp_at(src);
        let same = was.is_some() && !same_file(src, dst) && same_meta(src, dst) && same_bytes(&verbatim(src), &verbatim(dst)).unwrap_or(false);
        if same && stamp_at(src) == was && crate::fastdelete::remove_file(src).is_ok() {
            removed.push((src.clone(), dst.clone()));
        }
    }
    crate::fastdelete::remove_verified(&[], &left.dirs, &|_| true);
    (removed, stayed(&left.files, &left.dirs).map(|s| Stayed { journal: left.journal.clone(), ..s }))
}

/// The answer of a leftover hand-over to the shell's engine, with "no shell is running" turned into a count of items left (`false`: not
/// everything is done) and every other error passed on as it was.
fn absorb_no_shell(r: anyhow::Result<bool>, items: usize, left: &mut usize) -> anyhow::Result<bool> {
    match r {
        Err(e) if e.downcast_ref::<crate::engine_guard::NoShellEngine>().is_some() => {
            *left += items;
            Ok(false)
        }
        other => other,
    }
}

// ---------------------------------------------------------------- crash-safe job journal
//
// One file per running plan in the journal folder, records (see `journal`):
//   B kind(c|m) rename(0|1) verify(0|1|2) dest sources…   the job
//   D dir · N src dst · S src_dir · W whole                 the plan's folders and shell items
//   J op(c|r) replace(0|1) size src dst                    one per job, in run order
//   P                                                       the plan is complete (synced)
//   M index size mtime_ns                                   job's source when planned
//   A index size mtime_ns                                   the file job's "replace" was answered for
//   R index dst                                             a resume kept both: the job's new name (synced)
//   F index                                                 job `index` finished (batched)
// A journal without P never started copying. Closing a journal deletes it, so what's left in the
// folder is exactly the jobs that were cut off.

static JOURNAL_DIR: OnceLock<PathBuf> = OnceLock::new();
/// Finished-file records are flushed to disk at most this often (a lost one only means that
/// file is checked again on resume).
const JOURNAL_SYNC: Duration = Duration::from_millis(250);

/// Where journals live; set once at startup. Without it nothing is journaled.
pub fn set_journal_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = JOURNAL_DIR.set(dir);
}

struct Jr {
    w: Mutex<(crate::journal::Writer, Instant)>,
    path: PathBuf,
}

impl Jr {
    fn done(&self, index: usize) {
        let mut g = self.w.lock().unwrap();
        let _ = g.0.record(&["F", &index.to_string()]);
        if g.1.elapsed() >= JOURNAL_SYNC {
            let _ = g.0.sync();
            g.1 = Instant::now();
        }
    }
    fn sync(&self) {
        let _ = self.w.lock().unwrap().0.sync();
    }
    fn kept(&self, index: usize, dst: &Path) {
        let mut g = self.w.lock().unwrap();
        let _ = g.0.record(&["R", &index.to_string(), &ps(dst)]);
        let _ = g.0.sync();
    }
    /// The job ended (done, failed or cancelled by the user): nothing to resume.
    fn close(self) {
        let Jr { w, path } = self;
        drop(w);
        let _ = std::fs::remove_file(&path);
    }
}

fn ps(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn journal_start(kind: Transfer, rename: bool, verify: Verify, sources: &[PathBuf], dest: &Path, p: &Plan) -> Option<Jr> {
    let dir = JOURNAL_DIR.get()?;
    static N: AtomicUsize = AtomicUsize::new(0);
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let path = dir.join(format!("{}-{stamp}-{}.jrn", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let mut w = crate::journal::Writer::create(&path).map_err(|e| log::warn!("journal: {}: {e}", path.display())).ok()?;
    let b = |x: bool| if x { "1" } else { "0" };
    let written = (|| -> std::io::Result<()> {
        let mut head = vec!["B".to_string(), (if kind == Transfer::Move { "m" } else { "c" }).into(), b(rename).into(), (verify as u8).to_string(), ps(dest)];
        head.extend(sources.iter().map(|x| ps(x)));
        w.record(&head.iter().map(String::as_str).collect::<Vec<_>>())?;
        for d in &p.dirs {
            w.record(&["D", &ps(d)])?;
        }
        for (a, c) in &p.new_dirs {
            w.record(&["N", &ps(a), &ps(c)])?;
        }
        for d in &p.src_dirs {
            w.record(&["S", &ps(d)])?;
        }
        for x in &p.whole {
            w.record(&["W", &ps(x)])?;
        }
        for (i, j) in p.jobs.iter().enumerate() {
            w.record(&["J", if j.op == Op::Copy { "c" } else { "r" }, b(j.replace), &j.size.to_string(), &ps(&j.src), &ps(&j.dst)])?;
            for (tag, v) in [("M", j.meta), ("A", j.old)] {
                if let Some((len, time)) = v {
                    w.record(&[tag, &i.to_string(), &len.to_string(), &time.to_string()])?;
                }
            }
        }
        w.record(&["P"])?;
        w.sync()
    })();
    if let Err(e) = written {
        log::warn!("journal: {}: {e}", path.display());
        drop(w);
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(Jr { w: Mutex::new((w, Instant::now())), path })
}

struct Loaded {
    info: Interrupted,
    rename: bool,
    records: Vec<Vec<String>>,
}

fn load(path: &Path) -> Option<Loaded> {
    let records = crate::journal::read(path).ok()?;
    let head = records.first().filter(|r| r.len() >= 5 && r[0] == "B")?;
    if !records.iter().any(|r| r[0] == "P") {
        return None;
    }
    let kind = if head[1] == "m" { Transfer::Move } else { Transfer::Copy };
    let verify = match head[3].as_str() {
        "1" => Verify::Quick,
        "2" => Verify::Full,
        _ => Verify::Off,
    };
    let files = records.iter().filter(|r| r[0] == "J").count();
    let done = records.iter().filter(|r| r[0] == "F").filter_map(|r| r.get(1)?.parse::<usize>().ok()).collect::<HashSet<_>>().len();
    Some(Loaded {
        rename: head[2] == "1",
        info: Interrupted { journal: path.to_path_buf(), kind, verify, sources: head[5..].iter().map(PathBuf::from).collect(), dest: PathBuf::from(&head[4]), files, done },
        records,
    })
}

/// Jobs left unfinished by an earlier run. Journals that never got past planning (nothing was
/// copied) are removed; journals still open (a running job, maybe in another window's process)
/// are left alone.
pub fn interrupted() -> Vec<Interrupted> {
    let Some(dir) = JOURNAL_DIR.get() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("jrn") || crate::journal::in_use(&path) {
            continue;
        }
        match load(&path) {
            Some(l) => out.push(l.info),
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    out.sort_by(|a, b| a.journal.cmp(&b.journal));
    out
}

/// The jobs a journal lists, with what a resume changed and what had finished.
fn jobs_of(records: &[Vec<String>]) -> (Vec<Job>, HashSet<usize>) {
    let mut jobs: Vec<Job> = Vec::new();
    let mut finished: HashSet<usize> = HashSet::new();
    for r in records {
        let at = |r: &[String]| r.get(1).and_then(|i| i.parse::<usize>().ok());
        match (r[0].as_str(), r.len()) {
            ("J", 6) => jobs.push(Job {
                op: if r[1] == "r" { Op::Rename } else { Op::Copy },
                replace: r[2] == "1",
                size: r[3].parse().unwrap_or(0),
                src: PathBuf::from(&r[4]),
                dst: PathBuf::from(&r[5]),
                resume: false,
                meta: None,
                old: None,
            }),
            (tag @ ("M" | "A"), 4) => {
                if let (Some(j), Ok(len), Ok(time)) = (at(r).and_then(|i| jobs.get_mut(i)), r[2].parse(), r[3].parse()) {
                    *(if tag == "M" { &mut j.meta } else { &mut j.old }) = Some((len, time));
                }
            }
            ("R", 3) => {
                if let Some(j) = at(r).and_then(|i| jobs.get_mut(i)) {
                    j.dst = PathBuf::from(&r[2]);
                    j.replace = false;
                }
            }
            ("F", 2) => finished.extend(at(r)),
            _ => {}
        }
    }
    (jobs, finished)
}

/// Forget an interrupted job: what it finished stays, its unfinished temporary files go.
pub fn discard(journal: &Path) {
    let jobs = load(journal).map(|l| jobs_of(&l.records).0).unwrap_or_default();
    let tag = journal.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let _ = std::fs::remove_file(journal);
    // (off the caller's thread, the interface's: a long list on a slow share takes a while; the names carry the job's own tag)
    std::thread::spawn(move || {
        for j in jobs.iter().filter(|j| j.op == Op::Copy) {
            let _ = crate::fastdelete::remove_file(&part_name(&j.dst, &tag));
        }
    });
}

/// Error text for a resume whose sources are away.
const SOURCE_MISSING: &str = "The source is not there";

/// Error text for a resume of an older version's job (which wrote straight to the final name).
const MAYBE_HALF: &str = "These files may be incomplete, the whole copy is beside each under a new name";

/// Carries an interrupted job on with its original plan: no conflict is asked again. A file is
/// skipped only when the journal says it finished, or its copy matches the source (size and
/// time; byte for byte when the job verifies fully: that happens in `finish` for every file,
/// skipped or not). Anything else at a destination is not the job's (a name only ever gets a
/// finished file) and is never replaced, both are kept, except the very file the user had
/// answered "replace" for. A source that is away is a failure and the job stays resumable.
/// Moves delete sources only after the check.
pub fn resume(journal: &Path, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    let Some(l) = load(journal) else {
        discard(journal);
        return Ok(true);
    };
    // held from here on (a clean journal, no torn tail, to go on recording into), so it is not
    // offered again while the files are checked
    let w = crate::journal::rewrite(journal, &l.records)?;
    let jr = Jr { w: Mutex::new((w, Instant::now())), path: journal.to_path_buf() };
    let tag = journal.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let kind = if l.rename { Transfer::Move } else { l.info.kind };
    let mut p = Plan::default();
    for r in &l.records {
        match (r[0].as_str(), r.len()) {
            ("D", 2) => p.dirs.push(PathBuf::from(&r[1])),
            ("N", 3) => p.new_dirs.push((PathBuf::from(&r[1]), PathBuf::from(&r[2]))),
            ("S", 2) => p.src_dirs.push(PathBuf::from(&r[1])),
            ("W", 2) => p.whole.push(PathBuf::from(&r[1])),
            _ => {}
        }
    }
    let (jobs, finished) = jobs_of(&l.records);
    // a journal without "M" records is an older version's, which wrote plain copies straight to their names: a file there that
    // does not match may be the half the cut left. Both are kept, and the user is told which (earlier resumes' included).
    let old = !l.records.iter().any(|r| r[0] == "M");
    let listed: Vec<&Vec<String>> = l.records.iter().filter(|r| r[0] == "J" && r.len() == 6).collect();
    let mut half: Vec<PathBuf> = l
        .records
        .iter()
        .filter(|r| old && r[0] == "R" && r.len() == 3)
        .filter_map(|r| listed.get(r[1].parse::<usize>().ok()?))
        .filter(|j| j[1] == "c" && j[2] == "0")
        .map(|j| PathBuf::from(&j[5]))
        .collect();
    p.taken = jobs.iter().map(|j| key(&j.dst)).chain(p.dirs.iter().map(|d| key(d))).collect();
    let lstat = |p: &Path| std::fs::symlink_metadata(verbatim(p)).ok();
    // a move took it there itself: the only way a source may be gone
    let arrived = |src: &Path| kind == Transfer::Move && src.file_name().is_some_and(|n| lstat(&l.info.dest.join(n)).is_some());
    let mut missing: Vec<PathBuf> = l.info.sources.iter().filter(|s| lstat(s).is_none() && !arrived(s)).cloned().collect();
    p.whole.retain(|s| lstat(s).is_some());
    let mut already = Vec::new();
    let mut index = Vec::new();
    for (i, mut j) in jobs.into_iter().enumerate() {
        let there = lstat(&j.dst);
        let done = finished.contains(&i);
        // a finished rename is over: whatever is at the source now was never selected
        if done && j.op == Op::Rename {
            // (part of what the job did: an undo takes it back too)
            if lstat(&j.src).is_none() && there.is_some() {
                tracker.results.lock().unwrap().push((j.src, j.dst));
            }
            continue;
        }
        let tmp = part_name(&j.dst, &tag);
        if lstat(&j.src).is_none() {
            let matches = |d: &std::fs::Metadata| match j.meta {
                Some((len, time)) => {
                    let (l2, t2) = stamp_of(d);
                    len == l2 && time.abs_diff(t2) <= 2_000_000_000
                }
                // (an older journal: a rename leaves the item at its new name)
                None => j.op == Op::Rename,
            };
            if kind == Transfer::Move && there.as_ref().is_some_and(|d| done || matches(d)) {
                tracker.results.lock().unwrap().push((j.src, j.dst));
                continue;
            }
            // (its temporary file stays: the next resume may carry it on)
            missing.push(j.src);
            continue;
        }
        if let Some(d) = &there {
            // the very file the user chose to replace, still there: not the copy, whatever its size and time
            let answered = j.replace && !d.is_dir() && j.old == Some(stamp_of(d));
            // an unrecorded match is taken for the copy; before an original goes, byte for byte
            if j.op == Op::Copy && (done || (!answered && same_meta(&j.src, &j.dst) && (kind != Transfer::Move || same_bytes(&verbatim(&j.src), &verbatim(&j.dst)).unwrap_or(false)))) {
                let _ = crate::fastdelete::remove_file(&tmp);
                if !done {
                    jr.done(i);
                }
                already.push((j.src.clone(), j.dst.clone()));
                continue;
            }
            if !answered {
                let _ = crate::fastdelete::remove_file(&tmp);
                if old && j.op == Op::Copy && !j.replace && !d.is_dir() {
                    half.push(j.dst.clone());
                }
                j.dst = p.free_name(&j.dst, lstat(&j.src).is_some_and(|m| m.is_dir()));
                p.taken.insert(key(&j.dst));
                j.replace = false;
                jr.kept(i, &j.dst);
            }
        } else {
            // nothing to replace any more: never over what appears meanwhile
            j.replace = false;
        }
        if j.op == Op::Copy {
            let tmp = part_name(&j.dst, &tag);
            if j.size >= RESTARTABLE_MIN && lstat(&tmp).is_some() {
                // a big copy cut off mid-way: it carries on where it stopped
                j.resume = true;
            } else {
                let _ = crate::fastdelete::remove_file(&tmp);
            }
        }
        index.push(i);
        p.jobs.push(j);
    }
    let new_dirs = p.new_dirs.clone();
    tracker.set_verify(l.info.verify);
    let threads = if l.rename { 4 } else { threads_for(&l.info.sources, &l.info.dest) };
    let out = run_jobs(p, &tracker, threads, Some((&jr, index)), already);
    let r = finish(kind, &l.info.dest, &tracker, out).and_then(|ok| match missing.first() {
        Some(m) if !tracker.cancel.load(Ordering::Relaxed) => Err(anyhow::anyhow!("{}: {}. Connect the drive and resume again", SOURCE_MISSING, m.display())),
        _ => Ok(ok),
    });
    if matches!(r, Ok(true)) {
        whole_folders(&mut tracker.results.lock().unwrap(), &new_dirs, kind);
    }
    // only originals are left of it: they carry the journal, which the second try closes once they are gone
    let r = r.map_err(|e| match e.downcast::<Stayed>() {
        Ok(mut s) => {
            if missing.is_empty() {
                s.journal = Some(journal.to_path_buf());
            }
            s.into()
        }
        Err(e) => e,
    });
    // the journal goes only when the job finished or the user cancelled it; anything else can be resumed again
    if tracker.cancel.load(Ordering::Relaxed) {
        drop(jr);
        discard(journal);
    } else if r.is_ok() {
        jr.close();
    }
    // (the job is done then, this is what is left to look at)
    let r = r.and_then(|ok| {
        if half.is_empty() || tracker.cancel.load(Ordering::Relaxed) {
            return Ok(ok);
        }
        let names: Vec<String> = half.iter().take(5).map(|p| p.display().to_string()).collect();
        Err(anyhow::anyhow!("{}: {} ({})", MAYBE_HALF, half.len(), names.join(", ")))
    });
    for s in &l.info.sources {
        if let Some(p) = s.parent() {
            crate::shell::notify_updated(p);
        }
    }
    crate::shell::notify_updated(&l.info.dest);
    r
}

/// A resumed job reports file by file. A folder the job made that holds nothing but what it reports becomes one pair again, as
/// in a run that was never cut: an undo then takes the folder itself, not only the files out of it.
fn whole_folders(pairs: &mut Vec<(PathBuf, PathBuf)>, new_dirs: &[(PathBuf, PathBuf)], kind: Transfer) {
    let made: HashSet<&PathBuf> = new_dirs.iter().map(|(_, d)| d).collect();
    for (src, dst) in new_dirs {
        if dst.parent().is_some_and(|p| made.iter().any(|d| d.as_path() == p)) {
            continue;
        }
        // (a move whose source folder is still there has something left in it)
        if kind == Transfer::Move && std::fs::symlink_metadata(verbatim(src)).is_ok() {
            continue;
        }
        let files: HashSet<&PathBuf> = pairs.iter().map(|(_, d)| d).collect();
        let mut stack = vec![dst.clone()];
        let mut only_ours = true;
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(verbatim(&dir)) else {
                only_ours = false;
                break;
            };
            for e in rd.flatten() {
                let p = dir.join(e.file_name());
                if e.file_type().is_ok_and(|t| t.is_dir()) && made.contains(&p) {
                    stack.push(p);
                } else {
                    only_ours &= files.contains(&p);
                }
            }
        }
        if only_ours {
            pairs.retain(|(_, d)| !d.starts_with(dst));
            pairs.push((src.clone(), dst.clone()));
        }
    }
}

/// Error text for copies that didn't verify (translated by the app).
pub const NOT_VERIFIED: &str = "Files that failed verification";
/// Shown while copies are read back.
pub const VERIFYING: &str = "Verifying…";

/// Holds while the job is paused; a cancel ends the wait.
fn wait_while_paused(tracker: &Tracker) {
    while tracker.paused.load(Ordering::Relaxed) && !tracker.cancel.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Sources whose copy doesn't match.
fn check(pairs: &[(PathBuf, PathBuf)], mode: Verify, tracker: &Tracker) -> Vec<PathBuf> {
    if mode == Verify::Off || pairs.is_empty() {
        return Vec::new();
    }
    if mode == Verify::Full {
        (tracker.on_progress)(1000, 0, Some(VERIFYING.to_string()));
    }
    let next = AtomicUsize::new(0);
    let bad = Mutex::new(Vec::new());
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    wait_while_paused(tracker);
                    if tracker.cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((a, b)) = pairs.get(i) else { return };
                    let same = match mode {
                        Verify::Quick => same_meta(a, b),
                        _ => same_meta(a, b) && same_bytes(&verbatim(a), &verbatim(b)).unwrap_or(false),
                    };
                    if !same {
                        log::warn!("fastcopy: {} does not match {}", b.display(), a.display());
                        bad.lock().unwrap().push(a.clone());
                    }
                    if mode == Verify::Full && i % 16 == 0 {
                        (tracker.on_progress)(1000, (i * 1000 / pairs.len()) as u32, None);
                    }
                }
            });
        }
    });
    bad.into_inner().unwrap()
}

/// Same size and modification time (CopyFile2 keeps it; 2 s of slack for FAT/exFAT sticks).
fn same_meta(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(verbatim(a)), std::fs::metadata(verbatim(b))) else { return false };
    if ma.len() != mb.len() {
        return false;
    }
    match (ma.modified(), mb.modified()) {
        (Ok(x), Ok(y)) => x.duration_since(y).or_else(|_| y.duration_since(x)).is_ok_and(|d| d <= Duration::from_secs(2)),
        _ => false,
    }
}

/// Same bytes; the copy is read past the cache (what the disk holds, not what was just
/// written to memory).
fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    const CHUNK: usize = 1 << 20;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    struct Aligned(*mut u8, std::alloc::Layout);
    impl Drop for Aligned {
        fn drop(&mut self) {
            unsafe { std::alloc::dealloc(self.0, self.1) }
        }
    }
    let mut fa = std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_SEQUENTIAL_SCAN).open(a)?;
    let mut fb = std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(b)?;
    // unbuffered reads need a sector-aligned buffer
    let layout = std::alloc::Layout::from_size_align(CHUNK, 4096).expect("layout");
    let buf = Aligned(unsafe { std::alloc::alloc(layout) }, layout);
    if buf.0.is_null() {
        return Ok(false);
    }
    let bb = unsafe { std::slice::from_raw_parts_mut(buf.0, CHUNK) };
    let mut ba = vec![0u8; CHUNK];
    loop {
        let n = fb.read(bb)?;
        let mut m = 0;
        while m < n {
            let k = fa.read(&mut ba[m..n])?;
            if k == 0 {
                return Ok(false);
            }
            m += k;
        }
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
        if n < CHUNK {
            // the copy ended: the source must too
            return Ok(fa.read(&mut ba[..1])? == 0);
        }
    }
}

/// `inner` is `outer` or inside it, comparing like Windows does (case-insensitive, either
/// separator).
fn inside(inner: &Path, outer: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let (i, o) = (norm(inner), norm(outer));
    i == o || i.strip_prefix(&o).is_some_and(|rest| rest.starts_with('\\'))
}

/// Same drive letter or same `\\server\share`: a move there is a rename.
fn same_volume(a: &Path, b: &Path) -> bool {
    use std::path::Component;
    let root = |p: &Path| match p.components().next() {
        Some(Component::Prefix(x)) => Some(x.as_os_str().to_string_lossy().to_lowercase()),
        _ => None,
    };
    root(a).is_some() && root(a) == root(b)
}

/// Parallel copies pay off on SSDs; a spinning disk on either side only seeks more with
/// many at once, and network shares and USB sticks like a moderate number.
fn threads_for(sources: &[PathBuf], dest: &Path) -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let paths = sources.iter().map(PathBuf::as_path).chain(std::iter::once(dest));
    let mut slow = false;
    // once per drive or share (5,000 files selected in one folder asked the same disk 5,000
    // times, each a volume open and a query, before the first byte)
    let mut seen = std::collections::HashSet::new();
    for p in paths {
        if !seen.insert(volume_key(p)) {
            continue;
        }
        match crate::drives::seek_penalty(p) {
            Some(true) => return 2,
            Some(false) => {}
            None => slow = true,
        }
        slow |= crate::drives::is_removable(p);
    }
    if slow { 4 } else { cores.clamp(4, 16) }
}

/// The drive (`C:`) or share (`\\server\share`) a path is on, to ask about each once.
fn volume_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    let s = s.strip_prefix(r"\\?\UNC\").map(|r| format!(r"\\{r}")).unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    if s.len() >= 2 && s.as_bytes()[1] == b':' {
        return s[..2].to_ascii_uppercase();
    }
    if let Some(rest) = s.strip_prefix(r"\\") {
        let mut parts = rest.split('\\');
        return format!(r"\\{}\{}", parts.next().unwrap_or(""), parts.next().unwrap_or("")).to_lowercase();
    }
    s
}

/// Whether `p` is on a local or network file system path we can copy into directly (not a
/// shell namespace, library, phone, …).
fn local_fs(p: &Path) -> bool {
    let s = p.to_string_lossy();
    (s.len() >= 3 && s.as_bytes()[1] == b':') || s.starts_with(r"\\") && !s.starts_with(r"\\?\")
}

#[cfg(test)]
mod tests {
    #[test]
    fn volume_keys_group_by_drive_and_share() {
        use super::volume_key;
        use std::path::Path;
        assert_eq!(volume_key(Path::new(r"c:\a\b.txt")), "C:");
        assert_eq!(volume_key(Path::new(r"\\?\C:\uzun\yol")), "C:");
        assert_eq!(volume_key(Path::new(r"\\NAS\Paylaşım\x")), r"\\nas\paylaşım");
        assert_eq!(volume_key(Path::new(r"\\?\UNC\nas\paylaşım\y")), r"\\nas\paylaşım");
    }

    use super::*;

    #[test]
    fn a_move_whose_original_stays_is_not_done_and_can_be_finished() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("rf-stayed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("to")).unwrap();
        let (src, dst) = (dir.join("a"), dir.join("to").join("a"));
        std::fs::write(&src, b"content").unwrap();
        std::fs::copy(&src, &dst).unwrap();
        // others may read it, nobody may delete it
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&src).unwrap();
        let tracker = Arc::new(Tracker::new(Box::new(|_, _, _| {}), Arc::new(std::sync::atomic::AtomicBool::new(false))));
        let out = Outcome { copied: vec![(src.clone(), dst.clone())], ..Default::default() };
        let e = finish(Transfer::Move, &dir.join("to"), &tracker, out).unwrap_err();
        let left = e.downcast_ref::<Stayed>().expect("says what stayed");
        assert_eq!(left.files, [(src.clone(), dst.clone())]);
        assert!(remove_left(left).1.is_some() && src.exists());
        drop(held);
        let (removed, still) = remove_left(left);
        assert_eq!(removed, [(src.clone(), dst.clone())]);
        assert!(still.is_none() && !src.exists() && dst.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_the_job_made_is_one_pair_again_unless_it_holds_more() {
        let dir = std::env::temp_dir().join(format!("rf-whole-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        std::fs::create_dir_all(dst.join("sub")).unwrap();
        std::fs::write(dst.join("sub").join("a"), b"a").unwrap();
        let new_dirs = [(src.clone(), dst.clone()), (src.join("sub"), dst.join("sub"))];
        let one = (src.join("sub").join("a"), dst.join("sub").join("a"));
        let mut pairs = vec![one.clone()];
        whole_folders(&mut pairs, &new_dirs, Transfer::Copy);
        assert_eq!(pairs, [(src.clone(), dst.clone())]);
        std::fs::write(dst.join("not the job's"), b"x").unwrap();
        let mut pairs = vec![one.clone()];
        whole_folders(&mut pairs, &new_dirs, Transfer::Copy);
        assert_eq!(pairs, [one]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wsl_paths_and_their_download_mark_files() {
        assert!(on_wsl(Path::new(r"\\wsl.localhost\Ubuntu\home\me\a.jpg")));
        assert!(on_wsl(Path::new(r"\\WSL$\Ubuntu\tmp")));
        assert!(on_wsl(Path::new(r"\\?\UNC\wsl.localhost\Debian\x")));
        assert!(!on_wsl(Path::new(r"C:\wsl.localhost\x")));
        assert!(!on_wsl(Path::new(r"\\nas\wsl.localhost")));
        let [a, b] = wsl_zone_files(Path::new(r"\\wsl.localhost\Ubuntu\a.jpg"));
        assert_eq!(a, Path::new(r"\\wsl.localhost\Ubuntu\a.jpg:Zone.Identifier"));
        assert_eq!(b.to_string_lossy(), "\\\\wsl.localhost\\Ubuntu\\a.jpg\u{F03A}Zone.Identifier");
    }

    /// A cloned disk has the serial and the file index of the one it was cloned from: its files are still other files.
    #[test]
    fn a_clone_of_a_disk_is_not_the_disk() {
        let file = |volume: Option<&str>, name: &str, size: u64, index: u64| Identity {
            serial: 7,
            index,
            volume: volume.map(str::to_string),
            name: Some(name.to_string()),
            size,
            written: (1, 2),
        };
        let c = file(Some(r"\\?\volume{aaaa}"), r"\\?\c:\a.txt", 3, 5);
        assert!(one_and_the_same(&c, &file(Some(r"\\?\volume{aaaa}"), r"\\?\c:\a.txt", 3, 5)));
        assert!(!one_and_the_same(&c, &file(Some(r"\\?\volume{bbbb}"), r"\\?\d:\a.txt", 3, 5)));
        // the same file through its share, which has no volume name
        assert!(one_and_the_same(&c, &file(None, r"\\?\unc\pc\c$\a.txt", 3, 5)));
        let nas = file(None, r"\\?\unc\nas\s\a.txt", 3, 5);
        assert!(one_and_the_same(&nas, &file(None, r"\\?\unc\192.0.2.1\s\a.txt", 3, 5)));
        assert!(!one_and_the_same(&nas, &file(None, r"\\?\unc\nas2\s\a.txt", 4, 5)));
        // no file ids: the same name, or on a share the same size and time (one server by two names)
        let none = file(None, r"\\?\unc\nas\s\a.txt", 3, 0);
        assert!(!one_and_the_same(&none, &file(None, r"\\?\unc\nas\s\b.txt", 4, 0)));
        assert!(one_and_the_same(&none, &file(None, r"\\?\unc\192.0.2.1\s\a.txt", 3, 0)));
        assert!(one_and_the_same(&none, &file(None, r"\\?\unc\nas\s\a.txt", 3, 0)));
    }

    /// The same file by two spellings is one file; two files are two.
    #[test]
    fn same_file_through_another_path() {
        let dir = std::env::temp_dir().join(format!("rf-samefile-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "x").unwrap();
        assert!(same_file(&a, &dir.join("sub").join("..").join("A.TXT")));
        assert!(same_file(&dir, &dir.join("sub").join("..")));
        assert!(!same_file(&a, &b));
        assert!(!same_file(&a, &dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }
    use std::sync::atomic::AtomicBool;

    fn tracker() -> Tracker {
        Tracker::new(Box::new(|_, _, _| {}), Arc::new(AtomicBool::new(false)))
    }

    /// A copy cut off half-way (some files finished and recorded, one partial at its real name,
    /// a replace whose temporary copy was left behind), then resumed: the result is the same as
    /// an uncut copy, nothing is asked again, the user's "replace" answer still holds, and the
    /// journal is gone.
    #[test]
    fn resume_after_a_crash() {
        let b = base("resume");
        let src = b.join("kaynak");
        tree(&src);
        let dst = b.join("hedef");
        std::fs::create_dir_all(dst.join("kaynak")).unwrap();
        // an older file the user chose to replace
        std::fs::write(dst.join("kaynak/kök.txt"), b"eski").unwrap();
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));
        let t = answering(Resolve::Replace);
        let mut p = plan(std::slice::from_ref(&src), &dst, false);
        let list: Vec<Conflict> = p.conflicts.iter().map(|c| c.0.clone()).collect();
        p.resolve(&vec![Resolve::Replace; list.len()]);
        p.jobs = order(std::mem::take(&mut p.jobs));
        let jr = journal_start(Transfer::Copy, false, Verify::Full, std::slice::from_ref(&src), &dst, &p).expect("journal");
        for d in &p.dirs {
            let _ = std::fs::create_dir(d);
        }
        // the "crash": a third of the files done (most recorded), one partial, one torn temp
        let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
        let run = Run { tracker: &t, tag: tag.clone(), restartable: true, total: 1, done: AtomicU64::new(0), cancel: AtomicI32::new(0), clock: Mutex::new((Instant::now(), 0)), last_report: Mutex::new(Instant::now()) };
        let n = p.jobs.len();
        for (i, j) in p.jobs.iter().enumerate().take(n / 3) {
            run_job(j, &run).unwrap();
            if i % 4 != 0 {
                jr.done(i); // every 4th finished file's record is lost
            }
        }
        let partial = p.jobs[n / 3].clone();
        std::fs::write(part_name(&partial.dst, &tag), b"yarim").unwrap();
        let rep = p.jobs.iter().find(|j| j.replace).expect("the replace job").dst.clone();
        let name = rep.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::write(rep.with_file_name(format!(".{name}.{tag}.rfpart")), b"yarim").unwrap();
        jr.sync();
        let journal = jr.path.clone();
        drop(jr); // the process dies: the journal stays
        let found = interrupted().into_iter().find(|i| i.journal == journal).expect("the cut job is found");
        assert_eq!(found.dest, dst);
        assert!(found.done > 0 && found.done < found.files);
        // resume: nothing is asked (an `ask` that panics proves it)
        let mut t2 = tracker();
        t2.ask = Some(Box::new(|_| panic!("resume must not ask")));
        assert!(resume(&journal, Arc::new(t2)).unwrap());
        same(&src, &dst.join("kaynak"));
        assert!(!journal.exists(), "the journal is removed once the job is done");
        let leftovers = std::fs::read_dir(dst.join("kaynak")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".rfpart")).count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&b);
    }

    fn answering(r: Resolve) -> Tracker {
        let mut t = tracker();
        t.ask = Some(Box::new(move |c| Some(vec![r; c.len()])));
        t
    }

    fn base(name: &str) -> PathBuf {
        let b = std::env::temp_dir().join(format!("rf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&b);
        std::fs::create_dir_all(&b).unwrap();
        b
    }

    /// `docs` holds a file and `cfg`, a junction to a folder outside. Returns (base, docs, dest, outside).
    fn junction_case(name: &str) -> Option<(PathBuf, PathBuf, PathBuf, PathBuf)> {
        let b = base(name);
        let (docs, dest, outside) = (b.join("proj").join("docs"), b.join("proj").join("backup"), b.join("outside"));
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(docs.join("a.txt"), b"a").unwrap();
        std::fs::write(outside.join("secret.txt"), b"outside").unwrap();
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(docs.join("cfg")).arg(&outside).output().is_ok_and(|o| o.status.success());
        if !made {
            let _ = std::fs::remove_dir_all(&b);
            return None;
        }
        Some((b, docs, dest, outside))
    }

    /// An agent's job (our engine only): a source with a junction inside is not handed to the shell; nothing is written.
    #[test]
    fn own_engine_only_never_hands_a_source_with_a_junction_to_the_shell() {
        let Some((b, docs, dest, outside)) = junction_case("own-only-junction") else { return };
        let own = || {
            let mut t = tracker();
            t.own_engine_only = true;
            Arc::new(t)
        };
        let r = transfer(Transfer::Copy, std::slice::from_ref(&docs), &dest, own());
        assert!(r.is_err() || matches!(r, Ok(false)), "the copy is not done: {r:?}");
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0, "nothing was written");
        assert!(docs.join("a.txt").exists() && outside.join("secret.txt").exists(), "nothing was taken away");
        // a copy into the items' own folder (the shell's "x - Copy") is refused, not done by the shell
        assert!(transfer(Transfer::Copy, &[docs.join("a.txt")], &docs, own()).is_err());
        // a move on the same drive is one rename of the folder: the junction goes along as a junction, nothing outside is copied in
        let r = transfer(Transfer::Move, std::slice::from_ref(&docs), &dest, own());
        if dest.join("docs").exists() {
            let m = std::fs::symlink_metadata(dest.join("docs").join("cfg")).unwrap();
            assert!(is_reparse(&m), "still a junction, not a copied folder: {r:?}");
        } else {
            assert!(r.is_err() || matches!(r, Ok(false)));
        }
        assert!(outside.join("secret.txt").exists());
        let _ = std::fs::remove_dir_all(&b);
    }

    /// The fact behind it (manual, it runs the shell's engine): `cargo test -p rf-win user_copy_of_a_source_with_a_junction --
    /// --ignored --nocapture` prints what the user's own copy does with a junction inside a source.
    #[test]
    #[ignore]
    fn user_copy_of_a_source_with_a_junction() {
        let Some((b, docs, dest, _)) = junction_case("user-junction") else { return };
        crate::shell::ensure_com();
        let r = transfer(Transfer::Copy, std::slice::from_ref(&docs), &dest, Arc::new(tracker()));
        let cfg = dest.join("docs").join("cfg");
        let link = std::fs::symlink_metadata(&cfg).ok().map(|m| is_reparse(&m));
        let secret = std::fs::read(cfg.join("secret.txt")).ok();
        println!("JUNCTION FACT: result {r:?}; copy of cfg exists: {}, is a junction: {link:?}, outside file readable there: {}; in it: {:?}", link.is_some(), secret.is_some(), std::fs::read_dir(&cfg).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>()).ok());
        let _ = std::fs::remove_dir_all(&b);
    }

    fn tree(root: &Path) {
        let _ = std::fs::remove_dir_all(root);
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::create_dir_all(root.join("boş klasör")).unwrap();
        std::fs::write(root.join("kök.txt"), b"merhaba").unwrap();
        std::fs::write(root.join("a/boş.dat"), b"").unwrap();
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
        std::fs::write(root.join("a/b/büyük.bin"), &big).unwrap();
        for i in 0..300 {
            std::fs::write(root.join(format!("a/b/c/f{i}.txt")), format!("dosya {i}").repeat(i + 1)).unwrap();
        }
    }

    fn same(a: &Path, b: &Path) {
        let ma = std::fs::metadata(a).unwrap();
        let mb = std::fs::metadata(b).unwrap();
        assert_eq!(ma.is_dir(), mb.is_dir(), "{}", b.display());
        if ma.is_dir() {
            let mut na: Vec<_> = std::fs::read_dir(a).unwrap().map(|e| e.unwrap().file_name()).collect();
            let mut nb: Vec<_> = std::fs::read_dir(b).unwrap().map(|e| e.unwrap().file_name()).collect();
            na.sort();
            nb.sort();
            assert_eq!(na, nb, "{}", b.display());
            for n in na {
                same(&a.join(&n), &b.join(&n));
            }
        } else {
            assert_eq!(std::fs::read(a).unwrap(), std::fs::read(b).unwrap(), "{}", b.display());
            assert_eq!(ma.modified().unwrap(), mb.modified().unwrap(), "{}", b.display());
        }
    }

    fn same_bytes_tree(a: &Path, b: &Path) {
        let mut stack = vec![(a.to_path_buf(), b.to_path_buf())];
        while let Some((x, y)) = stack.pop() {
            for e in std::fs::read_dir(&x).unwrap() {
                let e = e.unwrap();
                let (p, q) = (e.path(), y.join(e.file_name()));
                if p.is_dir() {
                    stack.push((p, q));
                } else {
                    assert_eq!(std::fs::read(&p).unwrap(), std::fs::read(&q).unwrap(), "{}", q.display());
                }
            }
        }
    }

    #[test]
    fn copies_a_tree_exactly() {
        let base = base("fastcopy");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        tree(&src);
        std::fs::create_dir_all(&dst).unwrap();
        let t = tracker();
        let out = copy(&[src.clone(), src.join("kök.txt")], &dst, &t, 8);
        assert!(out.whole.is_empty() && out.failed.is_empty());
        assert_eq!(out.undo.len(), 2);
        same(&src, &dst.join("kaynak"));
        same(&src.join("kök.txt"), &dst.join("kök.txt"));
        // again into the same place, nobody asked: the folder merges, every file gets a twin
        let out = copy(&[src.clone()], &dst, &t, 8);
        assert!(out.whole.is_empty());
        assert!(dst.join("kaynak/kök (2).txt").exists());
        assert!(dst.join("kaynak/a/b/c/f7 (2).txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The byte counts the interface turns into a speed: all of them by the end, never more than the total.
    #[test]
    fn the_tracker_ends_with_every_byte_counted() {
        let base = base("fastcopy-bytes");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 300_000]).unwrap();
        std::fs::write(src.join("b.bin"), vec![9u8; 120_000]).unwrap();
        let t = tracker();
        assert_eq!(t.bytes.get(), (0, 0), "nothing is counted before a report");
        let out = copy(&[src.join("a.bin"), src.join("b.bin")], &dst, &t, 2);
        assert!(out.whole.is_empty() && out.failed.is_empty());
        assert_eq!(t.bytes.get(), (420_000, 420_000));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The whole transfer, not only the copy stage: when our byte counting is over the counter
    /// is cleared so the interface goes on with the units of what follows.
    #[test]
    fn the_byte_count_is_cleared_when_the_copy_stage_is_over() {
        let base = base("fastcopy-bytes-end");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 200_000]).unwrap();
        let t = Arc::new(tracker());
        let ok = transfer(Transfer::Copy, &[src.join("a.bin")], &dst, t.clone()).unwrap();
        assert!(ok);
        assert!(dst.join("a.bin").exists());
        assert_eq!(t.bytes.get(), (0, 0));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn conflicts_replace_skip_keep_both() {
        let base = base("conflicts");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(src.join("alt")).unwrap();
        std::fs::create_dir_all(dst.join("kaynak/alt")).unwrap();
        std::fs::write(src.join("alt/aynı.txt"), b"yeni").unwrap();
        std::fs::write(src.join("alt/yeni.txt"), b"sadece kaynakta").unwrap();
        std::fs::write(dst.join("kaynak/alt/aynı.txt"), b"eski").unwrap();
        std::fs::write(dst.join("kaynak/alt/sadece hedefte.txt"), "kalır".as_bytes()).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        // skip: the old file stays, the new one arrives, the merge keeps the rest
        let mut t = tracker();
        let a2 = asked.clone();
        t.ask = Some(Box::new(move |c| {
            a2.lock().unwrap().extend(c.iter().map(|c| c.dst.clone()));
            Some(vec![Resolve::Skip; c.len()])
        }));
        transfer(Transfer::Copy, &[src.clone()], &dst, Arc::new(t)).unwrap();
        assert_eq!(*asked.lock().unwrap(), vec![dst.join("kaynak/alt/aynı.txt")], "only the clashing file is asked");
        assert_eq!(std::fs::read(dst.join("kaynak/alt/aynı.txt")).unwrap(), b"eski");
        assert_eq!(std::fs::read(dst.join("kaynak/alt/yeni.txt")).unwrap(), b"sadece kaynakta");
        assert!(dst.join("kaynak/alt/sadece hedefte.txt").exists());
        // keep both
        transfer(Transfer::Copy, &[src.clone()], &dst, Arc::new(answering(Resolve::KeepBoth))).unwrap();
        assert_eq!(std::fs::read(dst.join("kaynak/alt/aynı (2).txt")).unwrap(), b"yeni");
        assert_eq!(std::fs::read(dst.join("kaynak/alt/aynı.txt")).unwrap(), b"eski");
        // replace (a read-only target included), no temporary file left behind
        let target = dst.join("kaynak/alt/aynı.txt");
        let mut perm = std::fs::metadata(&target).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&target, perm).unwrap();
        transfer(Transfer::Copy, &[src.clone()], &dst, Arc::new(answering(Resolve::Replace))).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"yeni");
        let leftovers = std::fs::read_dir(dst.join("kaynak/alt")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".rfpart")).count();
        assert_eq!(leftovers, 0);
        // cancel at the question: nothing written
        let mut t = tracker();
        t.ask = Some(Box::new(|_| None));
        std::fs::write(src.join("alt/başka.txt"), b"x").unwrap();
        assert!(!transfer(Transfer::Copy, &[src.clone()], &dst, Arc::new(t)).unwrap());
        assert!(!dst.join("kaynak/alt/başka.txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn keep_both_never_takes_a_planned_name() {
        let base = base("freename");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        // "a (2).txt" is copied in this same run; the clashing "a.txt" must become "a (3).txt"
        std::fs::write(src.join("a.txt"), b"yeni a").unwrap();
        std::fs::write(src.join("a (2).txt"), b"kaynaktaki a (2)").unwrap();
        std::fs::write(dst.join("a.txt"), b"eski a").unwrap();
        transfer(Transfer::Copy, &[src.join("a.txt"), src.join("a (2).txt")], &dst, Arc::new(answering(Resolve::KeepBoth))).unwrap();
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"eski a");
        assert_eq!(std::fs::read(dst.join("a (2).txt")).unwrap(), b"kaynaktaki a (2)");
        assert_eq!(std::fs::read(dst.join("a (3).txt")).unwrap(), b"yeni a");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn moves_on_one_volume_rename_and_merge() {
        let base = base("rename");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        tree(&src);
        std::fs::create_dir_all(dst.join("kaynak/a")).unwrap();
        std::fs::write(dst.join("kaynak/kök.txt"), b"eski").unwrap();
        std::fs::write(dst.join("kaynak/a/hedefte.txt"), "kalır".as_bytes()).unwrap();
        let t = Arc::new(answering(Resolve::Skip));
        assert!(transfer(Transfer::Move, &[src.clone()], &dst, t.clone()).unwrap());
        // merged: the clash skipped (stays in the source), the rest moved
        assert_eq!(std::fs::read(dst.join("kaynak/kök.txt")).unwrap(), b"eski");
        assert_eq!(std::fs::read(src.join("kök.txt")).unwrap(), b"merhaba");
        assert!(dst.join("kaynak/a/b/c/f299.txt").exists());
        assert!(dst.join("kaynak/a/hedefte.txt").exists());
        assert!(!src.join("a").exists(), "emptied folders go");
        assert!(src.exists(), "the source keeps the skipped file");
        // undo pairs name what was moved, never the merged folder itself
        let res = t.results.lock().unwrap().clone();
        assert!(!res.iter().any(|(_, d)| *d == dst.join("kaynak")), "{res:?}");
        // a plain rename of a whole folder
        let lone = base.join("tek");
        std::fs::create_dir_all(lone.join("iç")).unwrap();
        assert!(transfer(Transfer::Move, &[lone.clone()], &dst, Arc::new(tracker())).unwrap());
        assert!(!lone.exists() && dst.join("tek/iç").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn move_deletes_sources_only_after_everything_arrived() {
        let base = base("fastmove");
        let (src, keep, dst) = (base.join("kaynak"), base.join("kopya-referans"), base.join("hedef"));
        tree(&src);
        tree(&keep);
        std::fs::create_dir_all(&dst).unwrap();
        let lone = base.join("tek dosya.txt");
        std::fs::write(&lone, b"tek").unwrap();
        // the cross-volume path, exercised on one volume
        let t = Arc::new(tracker());
        let (out, jr) = execute(Transfer::Move, &[src.clone(), lone.clone()], &dst, &t, 8, false);
        assert!(finish(Transfer::Move, &dst, &t, out).unwrap());
        if let Some(j) = jr {
            j.close();
        }
        assert!(!src.exists() && !lone.exists(), "sources removed");
        same_bytes_tree(&keep, &dst.join("kaynak"));
        assert_eq!(std::fs::read(dst.join("tek dosya.txt")).unwrap(), b"tek");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A move to another drive (run here on one) that is cancelled, or has a copy that does not check out inside a new folder:
    /// the undo pairs name only what left its place.
    #[test]
    fn a_move_is_undone_only_for_what_left() {
        let b = base("move-undo");
        let (src, dst) = (b.join("s"), b.join("d"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("good"), b"good").unwrap();
        std::fs::write(src.join("bad"), b"bad").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let t = Arc::new(Tracker::new(Box::new(|_, _, _| {}), cancel.clone()));
        let (out, _) = execute(Transfer::Move, std::slice::from_ref(&src), &dst, &t, 2, false);
        cancel.store(true, Ordering::Relaxed);
        assert!(!finish(Transfer::Move, &dst, &t, out).unwrap());
        assert!(t.results.lock().unwrap().is_empty(), "no source went");
        std::fs::remove_dir_all(dst.join("s")).unwrap();
        let t = Arc::new(tracker());
        let (out, _) = execute(Transfer::Move, std::slice::from_ref(&src), &dst, &t, 2, false);
        std::fs::write(dst.join("s").join("bad"), b"torn copy").unwrap();
        assert!(finish(Transfer::Move, &dst, &t, out).is_err());
        assert!(src.join("bad").exists() && !src.join("good").exists());
        assert_eq!(*t.results.lock().unwrap(), vec![(src.join("good"), dst.join("s").join("good"))]);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn verify_catches_a_changed_copy() {
        let base = base("verify");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        tree(&src);
        std::fs::create_dir_all(&dst).unwrap();
        let t = tracker();
        t.set_verify(Verify::Full);
        assert!(transfer(Transfer::Copy, &[src.clone()], &dst, Arc::new(t)).unwrap(), "a clean copy verifies");
        let pairs = vec![(src.join("a/b/büyük.bin"), dst.join("kaynak/a/b/büyük.bin"))];
        assert!(check(&pairs, Verify::Full, &tracker()).is_empty());
        // flip one byte in the middle, keep size and time
        let f = dst.join("kaynak/a/b/büyük.bin");
        let time = std::fs::metadata(&f).unwrap().modified().unwrap();
        let mut bytes = std::fs::read(&f).unwrap();
        bytes[1_500_000] ^= 0xFF;
        std::fs::write(&f, &bytes).unwrap();
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(time).unwrap();
        assert!(check(&pairs, Verify::Quick, &tracker()).is_empty(), "size and time still match");
        assert_eq!(check(&pairs, Verify::Full, &tracker()), vec![src.join("a/b/büyük.bin")]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pause_holds_and_speed_limit_slows() {
        let base = base("pause");
        let src = base.join("kaynak");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(base.join("hedef")).unwrap();
        std::fs::write(src.join("2mb.bin"), vec![1u8; 2 << 20]).unwrap();
        // 4 MB/s limit: 2 MB take ~0.5 s
        let t = tracker();
        t.limit.store(4 << 20, Ordering::Relaxed);
        let start = Instant::now();
        copy(&[src.join("2mb.bin")], &base.join("hedef"), &t, 2);
        assert!(start.elapsed() >= Duration::from_millis(350), "{:?}", start.elapsed());
        // paused: nothing happens until resumed
        let t = Arc::new(tracker());
        t.paused.store(true, Ordering::Relaxed);
        let t2 = t.clone();
        let (s2, d2) = (src.clone(), base.join("hedef2"));
        std::fs::create_dir_all(&d2).unwrap();
        let h = std::thread::spawn(move || copy(&[s2.join("2mb.bin")], &d2, &t2, 2).undo.len());
        std::thread::sleep(Duration::from_millis(400));
        assert!(!base.join("hedef2/2mb.bin").exists(), "nothing copied while paused");
        t.paused.store(false, Ordering::Relaxed);
        assert_eq!(h.join().unwrap(), 1);
        assert!(base.join("hedef2/2mb.bin").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cancel after some of many "replace" files: undo lists exactly those, never the plan.
    #[test]
    fn a_cancelled_replace_is_undone_only_as_far_as_it_got() {
        let b = base("undo-partial");
        let (src, dst) = (b.join("s"), b.join("d"));
        std::fs::create_dir_all(src.join("new")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(dst.join("s")).unwrap();
        for i in 0..100 {
            std::fs::write(src.join(format!("f{i}")), b"new contents").unwrap();
            std::fs::write(dst.join("s").join(format!("f{i}")), b"old").unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let mut t = Tracker::new(Box::new(|_, _, _| {}), cancel.clone());
        t.ask = Some(Box::new(|c| Some(vec![Resolve::Replace; c.len()])));
        // slow enough that the cancel lands among the files
        t.limit.store(400, Ordering::Relaxed);
        let t = Arc::new(t);
        let (t2, s2, d2) = (t.clone(), src.clone(), dst.clone());
        let h = std::thread::spawn(move || transfer(Transfer::Copy, &[s2], &d2, t2).unwrap());
        std::thread::sleep(Duration::from_millis(500));
        cancel.store(true, Ordering::Relaxed);
        assert!(!h.join().unwrap());
        let replaced: HashSet<PathBuf> = (0..100).map(|i| dst.join("s").join(format!("f{i}"))).filter(|p| std::fs::read(p).unwrap() != b"old").collect();
        assert!(!replaced.is_empty() && replaced.len() < 100, "{}", replaced.len());
        // (the empty new folder is the job's own)
        let listed: HashSet<PathBuf> = t.results.lock().unwrap().iter().map(|(_, d)| d.clone()).filter(|d| *d != dst.join("s").join("new")).collect();
        assert_eq!(listed, replaced);
        let _ = std::fs::remove_dir_all(&b);
    }

    /// A resume never writes over a file it does not know as its own, nor over a "replace" target that changed since the answer;
    /// with the sources away it fails and stays resumable.
    #[test]
    fn a_resume_keeps_foreign_files_and_waits_for_missing_sources() {
        let b = base("resume-foreign");
        let (src, dst) = (b.join("s"), b.join("d"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("plain"), b"source plain").unwrap();
        std::fs::write(src.join("answered"), b"source answered").unwrap();
        std::fs::write(dst.join("answered"), b"old").unwrap();
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));
        let sources = [src.join("plain"), src.join("answered")];
        let mut p = plan(&sources, &dst, false);
        p.resolve(&[Resolve::Replace]);
        let jr = journal_start(Transfer::Copy, false, Verify::Off, &sources, &dst, &p).expect("journal");
        let journal = jr.path.clone();
        drop(jr);
        // after the cut the user saves a file under a name not copied yet, and edits the one to be replaced
        std::fs::write(dst.join("plain"), b"the user's own").unwrap();
        std::fs::write(dst.join("answered"), b"edited since").unwrap();
        std::fs::rename(&src, b.join("away")).unwrap();
        let e = resume(&journal, Arc::new(tracker())).unwrap_err().to_string();
        assert!(e.starts_with(SOURCE_MISSING), "{e}");
        assert!(journal.exists(), "still offered");
        std::fs::rename(b.join("away"), &src).unwrap();
        assert!(resume(&journal, Arc::new(tracker())).unwrap());
        assert_eq!(std::fs::read(dst.join("plain")).unwrap(), b"the user's own");
        assert_eq!(std::fs::read(dst.join("answered")).unwrap(), b"edited since");
        assert_eq!(std::fs::read(dst.join("plain (2)")).unwrap(), b"source plain");
        assert_eq!(std::fs::read(dst.join("answered (2)")).unwrap(), b"source answered");
        assert!(!journal.exists());
        let _ = std::fs::remove_dir_all(&b);
    }

    /// A folder that cannot be made fails everything under it: the move keeps its sources and does not report success.
    #[test]
    fn a_folder_that_cannot_be_made_keeps_the_sources() {
        let b = base("nodir");
        let (src, dst) = (b.join("s"), b.join("d"));
        std::fs::create_dir_all(src.join("empty/deeper")).unwrap();
        std::fs::write(src.join("f"), b"x").unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let mut t = tracker();
        t.own_engine_only = true;
        let t = Arc::new(t);
        let mut p = plan(std::slice::from_ref(&src), &dst, false);
        p.jobs = order(std::mem::take(&mut p.jobs));
        // something takes the folder's name between planning and writing
        std::fs::write(dst.join("s"), b"in the way").unwrap();
        let out = run_jobs(p, &t, 2, None, Vec::new());
        assert!(finish(Transfer::Move, &dst, &t, out).is_err());
        assert!(src.join("empty/deeper").is_dir() && src.join("f").exists());
        assert!(t.results.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn a_copy_of_a_name_ending_in_a_dot_takes_that_file() {
        let b = base("dotcopy");
        std::fs::create_dir_all(b.join("d")).unwrap();
        std::fs::write(b.join("a"), b"plain").unwrap();
        std::fs::write(verbatim(&b.join("a.")), b"dotted").unwrap();
        let out = copy(&[b.join("a.")], &b.join("d"), &tracker(), 2);
        assert!(out.failed.is_empty() && out.whole.is_empty());
        assert_eq!(std::fs::read(verbatim(&b.join("d").join("a."))).unwrap(), b"dotted");
        let _ = std::fs::remove_dir_all(verbatim(&b));
    }

    #[test]
    fn a_resume_leaves_what_appeared_where_a_finished_rename_was() {
        let b = base("resume-renamed");
        let (src, dst) = (b.join("s"), b.join("d"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("f"), b"moved").unwrap();
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));
        let sources = [src.join("f")];
        let p = plan(&sources, &dst, true);
        let jr = journal_start(Transfer::Move, true, Verify::Off, &sources, &dst, &p).expect("journal");
        let journal = jr.path.clone();
        std::fs::rename(src.join("f"), dst.join("f")).unwrap();
        jr.done(0);
        jr.sync();
        drop(jr);
        std::fs::write(src.join("f"), b"new, never selected").unwrap();
        assert!(resume(&journal, Arc::new(tracker())).unwrap());
        assert_eq!(std::fs::read(src.join("f")).unwrap(), b"new, never selected");
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&b);
    }

    /// "Replace" on a file with the source's size and time but other bytes: the resume still copies it.
    #[test]
    fn a_resumed_replace_of_a_look_alike_is_still_copied() {
        let b = base("resume-lookalike");
        let (src, dst) = (b.join("s"), b.join("d"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("f"), b"new").unwrap();
        std::fs::write(dst.join("f"), b"old").unwrap();
        let time = std::fs::metadata(src.join("f")).unwrap().modified().unwrap();
        std::fs::File::options().write(true).open(dst.join("f")).unwrap().set_modified(time).unwrap();
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));
        let sources = [src.join("f")];
        let mut p = plan(&sources, &dst, false);
        p.resolve(&[Resolve::Replace]);
        let jr = journal_start(Transfer::Copy, false, Verify::Off, &sources, &dst, &p).expect("journal");
        let journal = jr.path.clone();
        drop(jr);
        assert!(resume(&journal, Arc::new(tracker())).unwrap());
        assert_eq!(std::fs::read(dst.join("f")).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&b);
    }

    /// A journal of the version before (no "M" records), its copy cut half-way at the real name: both are kept and the half
    /// one is named.
    #[test]
    fn an_older_journals_half_file_is_named() {
        let b = base("resume-old");
        let (src, dst) = (b.join("s"), b.join("d"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("video.mp4"), b"the whole video").unwrap();
        std::fs::write(dst.join("video.mp4"), b"the wh").unwrap();
        let journal = b.join("old.jrn");
        let mut w = crate::journal::Writer::create(&journal).unwrap();
        w.record(&["B", "c", "0", "0", &ps(&dst), &ps(&src.join("video.mp4"))]).unwrap();
        w.record(&["J", "c", "0", "15", &ps(&src.join("video.mp4")), &ps(&dst.join("video.mp4"))]).unwrap();
        w.record(&["P"]).unwrap();
        w.sync().unwrap();
        drop(w);
        let e = resume(&journal, Arc::new(tracker())).unwrap_err().to_string();
        assert!(e.starts_with(MAYBE_HALF) && e.contains("video.mp4"), "{e}");
        assert_eq!(std::fs::read(dst.join("video.mp4")).unwrap(), b"the wh");
        assert_eq!(std::fs::read(dst.join("video (2).mp4")).unwrap(), b"the whole video");
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn a_part_name_fits_255_bytes() {
        let long = "ü".repeat(130);
        let part = part_name(&Path::new(r"C:\x").join(&long), "123-456-7");
        assert!(part.file_name().unwrap().len() <= 255, "{part:?}");
    }

    /// Paused after the copy: a move removes nothing; a cancel ends it there.
    #[test]
    fn a_paused_move_keeps_its_sources() {
        let b = base("move-paused");
        let (src, dst) = (b.join("f"), b.join("d"));
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(&src, b"x").unwrap();
        let t = Arc::new(tracker());
        let (out, _) = execute(Transfer::Move, std::slice::from_ref(&src), &dst, &t, 2, false);
        t.paused.store(true, Ordering::Relaxed);
        let (t2, d2) = (t.clone(), dst.clone());
        let h = std::thread::spawn(move || finish(Transfer::Move, &d2, &t2, out).unwrap());
        std::thread::sleep(Duration::from_millis(300));
        assert!(src.exists(), "nothing goes while paused");
        t.cancel.store(true, Ordering::Relaxed);
        assert!(!h.join().unwrap());
        assert!(src.exists());
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn order_spreads_small_files_over_folders() {
        let j = |d: &str, f: &str, size: u64| Job { src: PathBuf::from(format!("s/{d}/{f}")), dst: PathBuf::from(format!("d/{d}/{f}")), size, op: Op::Copy, replace: false, resume: false, meta: None, old: None };
        let jobs = vec![j("a", "1", 10), j("a", "2", 10), j("a", "3", 10), j("b", "1", 10), j("b", "2", 10), j("c", "big", 100 << 20)];
        let order: Vec<String> = order(jobs).iter().map(|j| j.dst.to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(order, ["d/c/big", "d/a/1", "d/b/1", "d/a/2", "d/b/2", "d/a/3"]);
    }

    #[test]
    fn inside_is_case_insensitive() {
        assert!(inside(Path::new(r"c:\a\alt"), Path::new(r"C:\A")));
        assert!(inside(Path::new(r"C:\A"), Path::new(r"c:/a/")));
        assert!(!inside(Path::new(r"C:\ab"), Path::new(r"C:\a")));
    }

    #[test]
    fn volumes_and_self_nesting() {
        assert!(same_volume(Path::new(r"C:\a"), Path::new(r"c:\b\c")));
        assert!(!same_volume(Path::new(r"C:\a"), Path::new(r"D:\a")));
        assert!(same_volume(Path::new(r"\\nas\paylaşım\a"), Path::new(r"\\NAS\paylaşım\b")));
        assert!(!same_volume(Path::new(r"\\nas\a\x"), Path::new(r"\\nas\b\x")));
        // a folder into its own subfolder is left to the shell (which refuses it)
        let base = base("fastnest");
        std::fs::create_dir_all(base.join("a/alt")).unwrap();
        let t = tracker();
        let out = copy(&[base.join("a")], &base.join("a/alt"), &t, 2);
        assert!(out.undo.is_empty() && out.whole == vec![base.join("a")]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_stops_without_partial_files() {
        let base = base("fastcopy-c");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        tree(&src);
        std::fs::create_dir_all(&dst).unwrap();
        let t = tracker();
        t.cancel.store(true, Ordering::Relaxed);
        let _ = copy(&[src.clone()], &dst, &t, 4);
        // whatever exists is complete: no file differs from its source
        let mut stack = vec![dst.join("kaynak")];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(dst.join("kaynak")).unwrap();
                    assert_eq!(std::fs::read(&p).unwrap(), std::fs::read(src.join(rel)).unwrap());
                }
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Our engine has done its part; what it could not do goes to the shell's engine, and with no shell that is refused. The user must
    /// then be told what is true: the rest WAS done.
    fn done_by_us(base: &Path) -> (PathBuf, PathBuf, Outcome) {
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(src.join("tree")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("done.txt"), b"copied by our engine").unwrap();
        std::fs::write(src.join("locked.txt"), b"our engine could not copy this one").unwrap();
        std::fs::copy(src.join("done.txt"), dst.join("done.txt")).unwrap();
        let pair = (src.join("done.txt"), dst.join("done.txt"));
        let out = Outcome {
            undo: vec![pair.clone()],
            failed: vec![(src.join("locked.txt"), dst.join("locked.txt"))],
            whole: vec![src.join("tree")],
            copied: vec![pair],
            src_dirs: Vec::new(),
            cancelled: false,
            broken: None,
        };
        (src, dst, out)
    }

    #[test]
    fn a_copy_whose_leftovers_need_a_missing_shell_says_how_many_are_left_and_not_that_nothing_changed() {
        let base = base("fastcopy-noshell-copy");
        let (_, dst, out) = done_by_us(&base);
        let t = Arc::new(tracker());
        let r = crate::engine_guard::with_no_shell(|| finish(Transfer::Copy, &dst, &t, out));
        let e = r.expect_err("two items could not be copied");
        let partly = e.downcast_ref::<crate::engine_guard::PartlyDone>().expect("the typed error, not the shell's refusal");
        assert_eq!((partly.op, partly.left), (crate::engine_guard::Op::Copy, Some(2)));
        assert!(!e.to_string().contains("Nothing was changed"), "{e}");
        assert!(dst.join("done.txt").exists(), "what our engine copied stays");
        assert_eq!(t.results.lock().unwrap().len(), 1, "and its undo pair was recorded");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_move_with_leftovers_the_shell_must_do_still_removes_the_sources_that_were_copied_and_checked() {
        let base = base("fastcopy-noshell-move");
        let (src, dst, out) = done_by_us(&base);
        let t = Arc::new(tracker());
        let r = crate::engine_guard::with_no_shell(|| finish(Transfer::Move, &dst, &t, out));
        let e = r.expect_err("two items could not be moved");
        assert_eq!(e.downcast_ref::<crate::engine_guard::PartlyDone>().map(|p| (p.op, p.left)), Some((crate::engine_guard::Op::Move, Some(2))));
        assert!(!src.join("done.txt").exists(), "the move is not left half done: the checked copy's source is gone");
        assert!(dst.join("done.txt").exists());
        assert!(src.join("locked.txt").exists() && src.join("tree").exists(), "what was not moved stays where it was");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn other_errors_from_the_shell_engine_still_end_the_finish_as_before() {
        let mut left = 0;
        assert!(absorb_no_shell(Err(anyhow::anyhow!("disk full")), 3, &mut left).is_err());
        assert_eq!(left, 0);
        assert!(absorb_no_shell(Ok(true), 3, &mut left).unwrap());
        assert!(!absorb_no_shell(Err(crate::engine_guard::NoShellEngine { op: crate::engine_guard::Op::Copy }.into()), 3, &mut left).unwrap());
        assert_eq!(left, 3);
    }
}
