//! File operations through the Windows shell copy engine (IFileOperation): same behavior as
//! Explorer (recycle bin, undo record, conflict dialogs, elevation prompts when needed).
//! Blocking — call from a worker thread.
//!
//! The engine is the shell's: with no shell window running it never finishes (seen without Explorer: the engine's own progress window
//! sat on the screen for ever). So every operation first asks `engine_guard::plan`: the engine when a shell window exists (run on a
//! thread of its own with a time limit for its start), a plain file call where one does the same thing (rename, permanent delete), and
//! a true refusal ([`NoShellEngine`]) for what only the shell can do (the Recycle Bin, names the shell makes). See `engine_guard.rs`.

use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::UI::Shell::{
    FILEOPERATION_FLAGS, FOF_ALLOWUNDO, FOF_NOCONFIRMMKDIR, FOF_RENAMEONCOLLISION, FOFX_ADDUNDORECORD,
    FOF_WANTNUKEWARNING, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName,
};
use windows::core::PCWSTR;

use crate::engine_guard::{self as guard, Life, NoShellEngine, Op, Plan};
use crate::shell::ensure_com;
use crate::wide::wide;
pub use crate::wide::verbatim;

// (the data types are defined once for every system in leaf-common)
pub use leaf_common::fileops::{ByteProgress, Tracker, Transfer};

fn item(p: &Path) -> anyhow::Result<IShellItem> {
    let w = wide(p);
    Ok(unsafe { SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None)? })
}

pub(crate) fn new_op(flags: u32) -> anyhow::Result<IFileOperation> {
    ensure_com();
    let op: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL)? };
    unsafe { op.SetOperationFlags(FILEOPERATION_FLAGS(flags))? };
    Ok(op)
}

/// A tracker nobody listens to and nobody cancels (the untracked operations still attach the progress sink: it is how the supervisor
/// learns that the engine started).
fn quiet_tracker() -> Arc<Tracker> {
    Arc::new(Tracker::new(Box::new(|_, _, _| {}), Arc::new(AtomicBool::new(false))))
}

/// Runs an engine job under supervision (a thread of its own, a limit for its start); the job is given the flag the sink raises.
pub(crate) fn engine<T: Send + 'static>(op: Op, job: impl FnOnce(Arc<Life>) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
    let life = Life::new();
    let seen = life.clone();
    guard::supervise(op, life, move || job(seen))
}

/// The answer for an operation that only the shell can do: the engine, or a refusal that says why.
pub(crate) fn needs_shell(op: Op) -> anyhow::Result<()> {
    match guard::plan(op, guard::shell_present()) {
        Plan::Refuse => Err(NoShellEngine { op }.into()),
        _ => Ok(()),
    }
}

/// Copies `sources` into `dest_dir` with the shell's engine and the given FOF_* flags (no undo
/// record unless the flags ask for one).
pub fn shell_copy(sources: &[PathBuf], dest_dir: &Path, flags: u32) -> anyhow::Result<()> {
    needs_shell(Op::Copy)?;
    let (sources, dest_dir) = (sources.to_vec(), dest_dir.to_path_buf());
    engine(Op::Copy, move |life| {
        let op = new_op(flags)?;
        let dest = item(&dest_dir)?;
        for s in &sources {
            let it = item(s)?;
            unsafe { op.CopyItem(&it, &dest, PCWSTR::null(), None)? };
        }
        anyhow::ensure!(perform_tracked(&op, quiet_tracker(), life)?, "the copy was aborted");
        Ok(())
    })
}

/// Copy or move into `dest_dir`. Pasting into the same folder makes "x - Kopya" names.
pub fn transfer(kind: Transfer, sources: &[PathBuf], dest_dir: &Path) -> anyhow::Result<bool> {
    let same_dir = sources.iter().all(|s| s.parent() == Some(dest_dir));
    if kind == Transfer::Move && same_dir {
        return Ok(true); // moving onto itself: no-op
    }
    let mut flags = FOF_ALLOWUNDO.0 as u32 | FOF_NOCONFIRMMKDIR.0 as u32 | FOFX_ADDUNDORECORD.0;
    if same_dir {
        flags |= FOF_RENAMEONCOLLISION.0 as u32;
    }
    transfer_through_engine(kind, sources, &[], dest_dir, flags, quiet_tracker())
}

/// The engine part of every transfer: `flags` as the caller wants them, `tracker` the one the sink reports to. `names`: the name
/// each source gets at the destination (empty: its own).
fn transfer_through_engine(kind: Transfer, sources: &[PathBuf], names: &[String], dest_dir: &Path, flags: u32, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    let op_kind = if kind == Transfer::Copy { Op::Copy } else { Op::Move };
    needs_shell(op_kind)?;
    refuse_shadowed(sources.iter().map(PathBuf::as_path).chain([dest_dir]))?;
    // folders that are there already are merged into, not made: an undo must never take one of them (copying into the items' own
    // folder makes new names, nothing to note)
    let merged = if sources.iter().all(|s| s.parent() == Some(dest_dir)) { Default::default() } else { existing_folders(sources, names, dest_dir) };
    let names = names.to_vec();
    let (results, before) = (tracker.clone(), tracker.results.lock().unwrap().len());
    let (sources, dest_dir) = (sources.to_vec(), dest_dir.to_path_buf());
    let r = engine(op_kind, move |life| {
        let op = new_op(flags)?;
        let dest = item(&dest_dir)?;
        for (i, s) in sources.iter().enumerate() {
            let it = item(s)?;
            let name = names.get(i).map(wide);
            let name = name.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
            unsafe {
                match kind {
                    Transfer::Copy => op.CopyItem(&it, &dest, name, None)?,
                    Transfer::Move => op.MoveItem(&it, &dest, name, None)?,
                }
            }
        }
        perform_tracked(&op, tracker, life)
    });
    let mut pairs = results.results.lock().unwrap();
    let at = before.min(pairs.len());
    let made = pairs.split_off(at);
    pairs.extend(made.into_iter().filter(|(_, to)| !merged.contains(&to.to_string_lossy().to_lowercase())));
    r
}

/// The destination folders (lowercase) that already exist where `sources` will be merged into `dest_dir`.
fn existing_folders(sources: &[PathBuf], names: &[String], dest_dir: &Path) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let mut stack: Vec<(PathBuf, PathBuf)> = sources
        .iter()
        .enumerate()
        .filter_map(|(i, s)| Some((s.clone(), dest_dir.join(names.get(i).map(std::ffi::OsStr::new).or_else(|| s.file_name())?))))
        .collect();
    while let Some((src, dst)) = stack.pop() {
        if !std::fs::metadata(verbatim(&dst)).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        out.insert(dst.to_string_lossy().to_lowercase());
        let Ok(rd) = std::fs::read_dir(verbatim(&src)) else { continue };
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push((src.join(e.file_name()), dst.join(e.file_name())));
            }
        }
    }
    out
}

/// Whether the shell would take `p` for another item: it drops the trailing dots and spaces of a name, and an item of that shorter
/// name exists.
fn shadowed(p: &Path) -> bool {
    let mut short = PathBuf::new();
    let mut cut = false;
    for c in p.components() {
        match c {
            std::path::Component::Normal(n) => {
                let n = n.to_string_lossy();
                let t = n.trim_end_matches(['.', ' ']);
                cut |= t.len() != n.len();
                short.push(if t.is_empty() { &*n } else { t });
            }
            other => short.push(other),
        }
    }
    cut && std::fs::symlink_metadata(&short).is_ok()
}

fn refuse_shadowed<'a>(paths: impl IntoIterator<Item = &'a Path>) -> anyhow::Result<()> {
    if let Some(p) = paths.into_iter().find(|p| shadowed(p)) {
        anyhow::bail!("Windows would act on another item instead of \"{}\" (its name ends in a dot or space). Rename it first, or delete it permanently.", p.display());
    }
    Ok(())
}

/// The shell's flags for a delete. To the bin: the shell asks before anything is destroyed instead (`FOF_WANTNUKEWARNING`: a drive
/// without a bin, an item too big for it).
fn delete_flags(permanent: bool) -> u32 {
    if permanent { 0 } else { FOF_ALLOWUNDO.0 as u32 | FOFX_RECYCLEONDELETE.0 | FOFX_ADDUNDORECORD.0 | FOF_WANTNUKEWARNING.0 as u32 }
}

/// Delete to the recycle bin (`permanent = false`) or permanently (Windows asks for confirmation).
pub fn delete(paths: &[PathBuf], permanent: bool) -> anyhow::Result<bool> {
    delete_through_engine(paths, permanent, delete_flags(permanent), quiet_tracker())
}

/// The engine part of every delete. With no shell: a permanent delete is our own parallel delete alone (what it cannot remove is an
/// error that says so), the Recycle Bin is refused.
fn delete_through_engine(paths: &[PathBuf], permanent: bool, flags: u32, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    let op_kind = if permanent { Op::PermanentDelete } else { Op::RecycleDelete };
    // (a name the shell would mistake for its neighbour is deleted by us alone)
    if guard::plan(op_kind, guard::shell_present()) == Plan::Own || (permanent && paths.iter().any(|p| shadowed(p))) {
        let threads = crate::fastdelete::threads_for(paths);
        let done = crate::fastdelete::delete_without_shell(paths, tracker.clone(), threads)?;
        if !done && !tracker.cancel.load(Ordering::Relaxed) {
            // (something may well have been deleted already: this is not the "nothing was changed" refusal)
            return Err(guard::PartlyDone { op: Op::PermanentDelete, left: None }.into());
        }
        return Ok(done);
    }
    needs_shell(op_kind)?;
    refuse_shadowed(paths.iter().map(PathBuf::as_path))?;
    let paths = paths.to_vec();
    engine(op_kind, move |life| {
        let op = new_op(flags)?;
        for p in &paths {
            unsafe { op.DeleteItem(&item(p)?, None)? };
        }
        perform_tracked(&op, tracker, life)
    })
}

pub fn rename(path: &Path, new_name: &str) -> anyhow::Result<bool> {
    if guard::plan(Op::Rename, guard::shell_present()) == Plan::Own {
        // no shell: the same rename as a plain file call, failing instead of replacing; the app's own undo list records it as before
        let to = path.with_file_name(new_name);
        log::info!("rename: no shell window, renaming directly");
        rename_no_replace(path, &to)?;
        return Ok(true);
    }
    let (path, new_name) = (path.to_path_buf(), new_name.to_string());
    engine(Op::Rename, move |life| {
        let op = new_op(FOF_ALLOWUNDO.0 as u32 | FOFX_ADDUNDORECORD.0)?;
        let w = wide(&new_name);
        unsafe { op.RenameItem(&item(&path)?, PCWSTR(w.as_ptr()), None)? };
        perform_tracked(&op, quiet_tracker(), life)
    })
}

/// Plain rename that fails instead of silently replacing an existing target
/// (`std::fs::rename` replaces on Windows).
pub fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
    let (a, b) = (crate::wide::long_path(from), crate::wide::long_path(to));
    unsafe { MoveFileExW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr()), MOVE_FILE_FLAGS(0)) }.map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

/// Puts `bytes` in place of the file at `path` with no moment where the file is half written (the text editor's save): they go to
/// a temp file beside it, which is flushed to the disk and then swapped in by `ReplaceFileW`, which keeps the original's
/// attributes, ACL, alternate data streams and creation time. Any failure removes the temp file and leaves the original as it was.
/// A link is written through to its target, and stays a link.
pub fn replace_contents(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    replace_with(path, |f| f.write_all(bytes))
}

fn replace_with(path: &Path, write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>) -> std::io::Result<()> {
    let real = if std::fs::symlink_metadata(path)?.file_type().is_symlink() { std::fs::canonicalize(path)? } else { path.to_path_buf() };
    let name = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut n = 0;
    let (tmp, mut f) = loop {
        let tmp = real.with_file_name(format!(".{name}.leaf-save-{}-{n}.tmp", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 50 => n += 1,
            Err(e) => return Err(e),
        }
    };
    let r = (|| {
        write(&mut f)?;
        f.sync_all()?;
        drop(f);
        swap_in(&real, &tmp)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// `tmp` takes the place of `real`. Without a backup name ReplaceFileW either does the whole swap or leaves `real` untouched. A
/// file system that does not know ReplaceFileW gets a plain replacing rename, which is atomic there too but keeps nothing of the
/// original's own (the new file's ACL is the folder's).
fn swap_in(real: &Path, tmp: &Path) -> std::io::Result<()> {
    use windows::Win32::Foundation::{ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
    use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW};
    let (r, t) = (crate::wide::long_path(real), crate::wide::long_path(tmp));
    let os_err = |e: windows::core::Error| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF);
    match unsafe { ReplaceFileW(PCWSTR(r.as_ptr()), PCWSTR(t.as_ptr()), PCWSTR::null(), REPLACEFILE_IGNORE_MERGE_ERRORS, None, None) } {
        Ok(()) => Ok(()),
        Err(e) if [ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER].iter().any(|c| e.code() == c.to_hresult()) => {
            unsafe { MoveFileExW(PCWSTR(t.as_ptr()), PCWSTR(r.as_ptr()), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) }.map_err(os_err)
        }
        Err(e) => Err(os_err(e)),
    }
}

/// `name`, `name (2)`, … (the caller passes the name in the UI language) — returns the created path.
pub fn new_folder(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let p = unique_name(dir, name, "");
    std::fs::create_dir(&p)?;
    Ok(p)
}

pub fn new_text_file(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let p = unique_name(dir, name, ".txt");
    std::fs::OpenOptions::new().write(true).create_new(true).open(&p)?;
    Ok(p)
}

pub fn unique_name(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}{ext}"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}


// ---------------------------------------------------------------------------------------------
// Tracked operations (in-app Status Center): progress callback + cancellation, no shell
// progress window (conflict / elevation dialogs still come from Windows).
// ---------------------------------------------------------------------------------------------

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::E_ABORT;
const COPYENGINE_E_USER_CANCELLED: HRESULT = HRESULT(0x8027_0000_u32 as i32);
use windows::Win32::UI::Shell::{FOF_NOERRORUI, FOF_SILENT, IFileOperationProgressSink, IFileOperationProgressSink_Impl, SIGDN_NORMALDISPLAY};
use windows_core::{HRESULT, Ref, implement};

fn fs_path(item: Ref<IShellItem>) -> Option<PathBuf> {
    let it = item.as_ref()?;
    unsafe {
        let p = it.GetDisplayName(windows::Win32::UI::Shell::SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

fn wait_while_paused(tracker: &Tracker) {
    while tracker.paused.load(Ordering::Relaxed) && !tracker.cancel.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[implement(IFileOperationProgressSink)]
struct Sink {
    tracker: Arc<Tracker>,
    last: std::sync::Mutex<(u32, u32)>,
    /// Raised at the engine's first sign of life (see `engine_guard::supervise`).
    life: Arc<Life>,
    /// The first delete the engine could not do (with no error box it only says so here): a file in use, access denied.
    failed: Arc<std::sync::Mutex<Option<HRESULT>>>,
}

impl Sink {
    fn check(&self) -> windows_core::Result<()> {
        self.life.signal();
        // "Pause": the engine calls here on the thread it works on, so it stands while this waits (a cancel ends the wait)
        wait_while_paused(&self.tracker);
        if self.tracker.cancel.load(Ordering::Relaxed) { Err(E_ABORT.into()) } else { Ok(()) }
    }
    fn record(&self, hr: HRESULT, src: Ref<IShellItem>, created: Ref<IShellItem>) {
        if hr.is_ok() {
            if let (Some(a), Some(b)) = (fs_path(src), fs_path(created)) {
                self.tracker.results.lock().unwrap().push((a, b));
            }
        }
    }
    fn item(&self, item: Ref<IShellItem>) {
        if let Some(it) = item.as_ref() {
            if let Ok(name) = unsafe { it.GetDisplayName(SIGDN_NORMALDISPLAY) } {
                let s = unsafe { name.to_string().unwrap_or_default() };
                unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(name.0 as *const _)) };
                let (t, d) = *self.last.lock().unwrap();
                (self.tracker.on_progress)(t, d, Some(s));
            }
        }
    }
}

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn StartOperations(&self) -> windows_core::Result<()> { self.life.signal(); Ok(()) }
    fn FinishOperations(&self, _hr: HRESULT) -> windows_core::Result<()> { Ok(()) }
    fn PreRenameItem(&self, _f: u32, item: Ref<IShellItem>, _n: &PCWSTR) -> windows_core::Result<()> { self.item(item); self.check() }
    fn PostRenameItem(&self, _f: u32, _i: Ref<IShellItem>, _n: &PCWSTR, _hr: HRESULT, _c: Ref<IShellItem>) -> windows_core::Result<()> { self.check() }
    fn PreMoveItem(&self, _f: u32, item: Ref<IShellItem>, _d: Ref<IShellItem>, _n: &PCWSTR) -> windows_core::Result<()> { self.item(item); self.check() }
    fn PostMoveItem(&self, _f: u32, i: Ref<IShellItem>, _d: Ref<IShellItem>, _n: &PCWSTR, hr: HRESULT, c: Ref<IShellItem>) -> windows_core::Result<()> { self.record(hr, i, c); self.check() }
    fn PreCopyItem(&self, _f: u32, item: Ref<IShellItem>, _d: Ref<IShellItem>, _n: &PCWSTR) -> windows_core::Result<()> { self.item(item); self.check() }
    fn PostCopyItem(&self, _f: u32, i: Ref<IShellItem>, _d: Ref<IShellItem>, _n: &PCWSTR, hr: HRESULT, c: Ref<IShellItem>) -> windows_core::Result<()> { self.record(hr, i, c); self.check() }
    fn PreDeleteItem(&self, _f: u32, item: Ref<IShellItem>) -> windows_core::Result<()> { self.item(item); self.check() }
    fn PostDeleteItem(&self, _f: u32, i: Ref<IShellItem>, hr: HRESULT, c: Ref<IShellItem>) -> windows_core::Result<()> {
        // (answering "no" to the permanent-delete question is a cancel, not a failure)
        if hr.is_err() && hr != E_ABORT && hr != COPYENGINE_E_USER_CANCELLED {
            self.failed.lock().unwrap().get_or_insert(hr);
        }
        self.record(hr, i, c);
        self.check()
    }
    fn PreNewItem(&self, _f: u32, _d: Ref<IShellItem>, _n: &PCWSTR) -> windows_core::Result<()> { self.check() }
    fn PostNewItem(&self, _f: u32, _d: Ref<IShellItem>, _n: &PCWSTR, _t: &PCWSTR, _a: u32, _hr: HRESULT, _c: Ref<IShellItem>) -> windows_core::Result<()> { self.check() }
    fn UpdateProgress(&self, total: u32, done: u32) -> windows_core::Result<()> {
        *self.last.lock().unwrap() = (total, done);
        (self.tracker.on_progress)(total, done, None);
        self.check()
    }
    fn ResetTimer(&self) -> windows_core::Result<()> { Ok(()) }
    fn PauseTimer(&self) -> windows_core::Result<()> { Ok(()) }
    fn ResumeTimer(&self) -> windows_core::Result<()> { Ok(()) }
}

/// Performs the operation with the progress sink attached. Ok(true) when everything completed, Ok(false) when the user cancelled part of it.
pub(crate) fn perform_tracked(op: &IFileOperation, tracker: Arc<Tracker>, life: Arc<Life>) -> anyhow::Result<bool> {
    let failed = Arc::new(std::sync::Mutex::new(None));
    let sink: IFileOperationProgressSink = Sink { tracker: tracker.clone(), last: std::sync::Mutex::new((0, 0)), life, failed: failed.clone() }.into();
    let cookie = unsafe { op.Advise(&sink)? };
    let r = (|| -> anyhow::Result<bool> {
        unsafe {
            op.PerformOperations()?;
            Ok(!op.GetAnyOperationsAborted()?.as_bool())
        }
    })();
    unsafe {
        let _ = op.Unadvise(cookie);
    }
    if tracker.cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    // a delete the engine refused (no error box: FOF_NOERRORUI) is an error with the system's words, not a quiet "aborted"
    if let Some(hr) = *failed.lock().unwrap() {
        return Err(anyhow::anyhow!("{}", windows_core::Error::from(hr).message().trim()));
    }
    r
}

/// `transfer` with in-app progress (no shell progress window).
pub fn transfer_tracked(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    let same_dir = sources.iter().all(|s| s.parent() == Some(dest_dir));
    if kind == Transfer::Move && same_dir {
        return Ok(true);
    }
    let mut flags = FOF_ALLOWUNDO.0 as u32 | FOF_NOCONFIRMMKDIR.0 as u32 | FOFX_ADDUNDORECORD.0 | FOF_SILENT.0 as u32;
    if same_dir {
        flags |= FOF_RENAMEONCOLLISION.0 as u32;
    }
    transfer_through_engine(kind, sources, &[], dest_dir, flags, tracker)
}

/// [`transfer_tracked`] with a name of its own for each source. A name that turns out to be taken gets another one: nothing is
/// ever replaced.
pub(crate) fn transfer_named(kind: Transfer, sources: &[PathBuf], names: &[String], dest_dir: &Path, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    let flags = FOF_ALLOWUNDO.0 as u32 | FOF_NOCONFIRMMKDIR.0 as u32 | FOFX_ADDUNDORECORD.0 | FOF_SILENT.0 as u32 | FOF_RENAMEONCOLLISION.0 as u32;
    transfer_through_engine(kind, sources, names, dest_dir, flags, tracker)
}

/// `delete` with in-app progress.
pub fn delete_tracked(paths: &[PathBuf], permanent: bool, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    let mut flags = delete_flags(permanent);
    // FOF_NOERRORUI: a file another program holds open is a failure we report ("In use by: ..."), not the shell's modal
    // "file is open in ..." box, which nobody answers and which stops the job for good
    flags |= FOF_SILENT.0 as u32 | FOF_NOERRORUI.0 as u32;
    delete_through_engine(paths, permanent, flags, tracker)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A save that fails half way leaves the original and no temp file; one that works replaces the content and keeps the
    /// original's attributes (the hidden one here).
    #[test]
    fn replace_contents_is_all_or_nothing() {
        use std::os::windows::fs::MetadataExt;
        let d = std::env::temp_dir().join(format!("rf-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("notes.txt");
        std::fs::write(&f, b"original\r\n").unwrap();
        let _ = std::process::Command::new("attrib").arg("+h").arg(&f).status();
        let failed = replace_with(&f, |w| {
            use std::io::Write;
            w.write_all(b"half")?;
            Err(std::io::Error::other("disk full"))
        });
        assert!(failed.is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"original\r\n");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "no temp file is left");
        replace_contents(&f, b"new text\n").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"new text\n");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "no temp file is left");
        assert!(std::fs::metadata(&f).unwrap().file_attributes() & 0x2 != 0, "still hidden");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Only folders that were there before are noted (their new children stay undoable), and a name the shell would cut short is
    /// caught only when the shorter name exists.
    #[test]
    fn merged_folders_and_shadowed_names() {
        let d = scratch("merged");
        std::fs::create_dir_all(d.join("src/A/old")).unwrap();
        std::fs::create_dir_all(d.join("src/A/new")).unwrap();
        std::fs::create_dir_all(d.join("dst/A/old")).unwrap();
        let got = existing_folders(&[d.join("src/A")], &[], &d.join("dst"));
        let want = |p: &str| d.join("dst").join(p).to_string_lossy().to_lowercase();
        assert_eq!(got, [want("A"), d.join("dst").join("A").join("old").to_string_lossy().to_lowercase()].into_iter().collect());
        std::fs::write(d.join("r"), b"x").unwrap();
        assert!(shadowed(&d.join("r.")) && shadowed(&d.join("r ")));
        assert!(!shadowed(&d.join("r")) && !shadowed(&d.join("lonely.")));
        assert!(delete_flags(false) & FOF_WANTNUKEWARNING.0 as u32 != 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The shell gets the planned name, and a name taken after all is never replaced.
    #[test]
    fn a_named_copy_keeps_its_name_and_replaces_nothing() {
        if guard::not_run_without_shell("fileops::tests::a_named_copy_keeps_its_name_and_replaces_nothing") {
            return;
        }
        let d = scratch("named");
        std::fs::create_dir_all(d.join("dst")).unwrap();
        std::fs::write(d.join("f.txt"), b"new").unwrap();
        std::fs::write(d.join("dst").join("f.txt"), b"keep").unwrap();
        let t = quiet_tracker();
        assert!(transfer_named(Transfer::Copy, &[d.join("f.txt")], &["f (2).txt".into()], &d.join("dst"), t.clone()).unwrap());
        assert_eq!(std::fs::read(d.join("dst").join("f.txt")).unwrap(), b"keep");
        assert_eq!(std::fs::read(d.join("dst").join("f (2).txt")).unwrap(), b"new");
        std::fs::write(d.join("f.txt"), b"newer").unwrap();
        assert!(transfer_named(Transfer::Copy, &[d.join("f.txt")], &["f (2).txt".into()], &d.join("dst"), t).unwrap());
        assert_eq!(std::fs::read(d.join("dst").join("f (2).txt")).unwrap(), b"new");
        assert_eq!(std::fs::read(d.join("dst").join("f.txt")).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(d.join("dst")).unwrap().count(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unique() {
        // the shell's engine never finishes without a shell window (seen without Explorer): say so and return, so the suite ends
        if guard::not_run_without_shell("fileops::tests::unique") {
            return;
        }
        let d = std::env::temp_dir().join(format!("rf-uniq-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let a = new_folder(&d, "New folder").unwrap();
        let b = new_folder(&d, "New folder").unwrap();
        assert!(a.ends_with("New folder"));
        assert!(b.ends_with("New folder (2)"));
        let f = new_text_file(&d, "Yeni Metin Belgesi").unwrap();
        assert!(rename(&f, "x.txt").unwrap());
        assert!(d.join("x.txt").exists());
        assert!(transfer(Transfer::Copy, &[d.join("x.txt")], &d).unwrap());
        let n = std::fs::read_dir(&d).unwrap().count();
        assert_eq!(n, 4); // 2 folders, x.txt, x - Kopya.txt
        // tracked copy reports progress
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let c2 = calls.clone();
        let t = Arc::new(Tracker::new(
            Box::new(move |_, _, _| {
                c2.fetch_add(1, Ordering::Relaxed);
            }),
            Arc::new(AtomicBool::new(false)),
        ));
        std::fs::create_dir_all(d.join("dst")).unwrap();
        assert!(transfer_tracked(Transfer::Copy, &[d.join("x.txt")], &d.join("dst"), t.clone()).unwrap());
        assert!(d.join("dst").join("x.txt").exists());
        assert!(calls.load(Ordering::Relaxed) > 0);
        let res = t.results.lock().unwrap().clone();
        assert_eq!(res.len(), 1);
        assert!(res[0].1.ends_with("dst\\x.txt"), "{res:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-noshell-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn without_a_shell_a_rename_is_a_plain_rename_that_does_not_replace() {
        let d = scratch("rename");
        std::fs::write(d.join("a.txt"), b"a").unwrap();
        std::fs::write(d.join("b.txt"), b"b").unwrap();
        guard::with_no_shell(|| {
            assert!(rename(&d.join("a.txt"), "c.txt").unwrap());
            assert!(!d.join("a.txt").exists() && d.join("c.txt").exists());
            // an existing target is an error and nothing is replaced
            assert!(rename(&d.join("c.txt"), "b.txt").is_err());
            assert_eq!(std::fs::read(d.join("b.txt")).unwrap(), b"b");
            assert!(d.join("c.txt").exists());
        });
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn without_a_shell_the_recycle_bin_and_the_shells_copy_are_refused_and_nothing_is_touched() {
        let d = scratch("refuse");
        let f = d.join("keep.txt");
        std::fs::write(&f, b"x").unwrap();
        std::fs::create_dir_all(d.join("dst")).unwrap();
        guard::with_no_shell(|| {
            let t = Arc::new(Tracker::new(Box::new(|_, _, _| {}), Arc::new(AtomicBool::new(false))));
            let e = delete_tracked(std::slice::from_ref(&f), false, t.clone()).expect_err("the bin needs the shell");
            assert_eq!(e.downcast_ref::<NoShellEngine>().map(|n| n.op), Some(Op::RecycleDelete), "{e:#}");
            let e = delete(std::slice::from_ref(&f), false).expect_err("same, untracked");
            assert!(e.downcast_ref::<NoShellEngine>().is_some());
            let e = transfer_tracked(Transfer::Copy, std::slice::from_ref(&f), &d.join("dst"), t.clone()).expect_err("the engine copy needs the shell");
            assert_eq!(e.downcast_ref::<NoShellEngine>().map(|n| n.op), Some(Op::Copy));
            let e = transfer(Transfer::Move, std::slice::from_ref(&f), &d.join("dst")).expect_err("and so does a move");
            assert_eq!(e.downcast_ref::<NoShellEngine>().map(|n| n.op), Some(Op::Move));
            let e = shell_copy(std::slice::from_ref(&f), &d.join("dst"), 0).expect_err("and the plain shell copy");
            assert!(e.downcast_ref::<NoShellEngine>().is_some());
        });
        assert!(f.exists(), "a refused operation leaves the file where it is");
        assert!(std::fs::read_dir(d.join("dst")).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn without_a_shell_a_permanent_delete_is_our_own_and_a_missing_item_is_done() {
        let d = scratch("permanent");
        std::fs::create_dir_all(d.join("tree/sub")).unwrap();
        std::fs::write(d.join("tree/sub/f.txt"), b"1").unwrap();
        std::fs::write(d.join("lone.txt"), b"2").unwrap();
        let t = Arc::new(Tracker::new(Box::new(|_, _, _| {}), Arc::new(AtomicBool::new(false))));
        guard::with_no_shell(|| {
            let gone = d.join("never-existed.txt");
            assert!(delete_tracked(&[d.join("tree"), d.join("lone.txt"), gone], true, t.clone()).unwrap());
        });
        assert!(!d.join("tree").exists() && !d.join("lone.txt").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
