//! What undo and redo do to files. Two rules: only an item that is still the one the job left there is touched, and the record
//! for the step after says what really happened (what stayed is kept for another try, what changed since is said and let go).

use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use gpui_kit::*;
use leaf_sys::fileops::{self, Transfer};

use super::{Held, UndoOp, keep};
use crate::t;

/// What each item of a record was like when the record was made, keyed by the path the next step acts on.
pub type Marks = HashMap<PathBuf, u64>;

type Pairs = Vec<(PathBuf, PathBuf)>;

/// For an item that would be removed: size and time, for a folder those of everything in it.
fn mark_whole(p: &Path) -> Option<u64> {
    super::more::stamp(&fileops::verbatim(p))
}

/// For an item that would only be moved: size and time, for a folder which folder it is (what was put into it moves along).
fn mark_same(p: &Path) -> Option<u64> {
    let m = fileops::verbatim(p).symlink_metadata().ok()?;
    if !m.is_dir() {
        return mark_whole(p);
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino()).hash(&mut h);
    }
    #[cfg(not(unix))]
    m.created().ok().hash(&mut h);
    Some(h.finish())
}

fn marks_of<'a>(paths: impl Iterator<Item = &'a PathBuf>, mark: fn(&Path) -> Option<u64>) -> Marks {
    paths.filter_map(|p| mark(p).map(|m| (p.clone(), m))).collect()
}

/// The mark of a copy, only while everything in it still is what the source has. The job's record is made when the whole job is
/// done: a file written to or put into a copied folder meanwhile is not the job's, so there is no mark and undo leaves it all.
fn mark_copy(src: &Path, made: &Path) -> Option<u64> {
    // (first: what is written while the two are compared then shows at undo)
    let mark = mark_whole(made)?;
    let top = fileops::verbatim(made).symlink_metadata().ok()?;
    if !alike(&of_source(src, &top)?, &top) {
        return None;
    }
    // folder by folder, each listed once: on Windows a listing carries every entry's size and time, so no file is asked singly
    let mut inside = if top.is_dir() { vec![(src.to_path_buf(), made.to_path_buf())] } else { Vec::new() };
    while let Some((src, made)) = inside.pop() {
        let listed: HashMap<_, _> = std::fs::read_dir(fileops::verbatim(&src)).ok()?.map(|e| e.map(|e| (e.file_name(), e))).collect::<Result<_, _>>().ok()?;
        for e in std::fs::read_dir(fileops::verbatim(&made)).ok()? {
            let e = e.ok()?;
            let name = e.file_name();
            let b = e.metadata().ok()?;
            let a = match listed.get(&name).and_then(|s| s.metadata().ok()) {
                Some(a) if b.is_symlink() || !a.is_symlink() => a,
                // (a link in the source, or a name the file system matches in another case)
                _ => of_source(&src.join(&name), &b)?,
            };
            if !alike(&a, &b) {
                return None;
            }
            if b.is_dir() {
                inside.push((src.join(&name), made.join(&name)));
            }
        }
    }
    Some(mark)
}

/// The source of a copied item, asked singly. (A link copied as what it points at is compared with that.)
fn of_source(src: &Path, made: &std::fs::Metadata) -> Option<std::fs::Metadata> {
    let src = fileops::verbatim(src);
    if made.is_symlink() { src.symlink_metadata() } else { src.metadata() }.ok()
}

/// Whether a copy's item still is what its source is: the same kind, and for a file the same size and time.
fn alike(src: &std::fs::Metadata, made: &std::fs::Metadata) -> bool {
    if src.is_dir() || made.is_dir() {
        return src.is_dir() && made.is_dir();
    }
    // (the copy keeps the source's time; FAT and exFAT keep it to 2 s)
    let (Ok(x), Ok(y)) = (src.modified(), made.modified()) else { return false };
    let apart = x.duration_since(y).unwrap_or_else(|e| e.duration());
    src.len() == made.len() && apart <= std::time::Duration::from_secs(2)
}

fn copy_marks(pairs: &[(PathBuf, PathBuf)]) -> Marks {
    pairs.iter().filter_map(|(src, made)| mark_copy(src, made).map(|m| (made.clone(), m))).collect()
}

/// The record of a finished copy or move. Reads the items: not on the UI thread.
pub fn transferred(kind: Transfer, pairs: Pairs) -> UndoOp {
    let marks = if kind == Transfer::Copy { copy_marks(&pairs) } else { marks_of(pairs.iter().map(|(_, made)| made), mark_same) };
    UndoOp::Transferred { kind, pairs, marks, job: 0 }
}

// ---------------------------------------------------------------- what a rename or a new item was like when recorded

/// Which item a path holds: the system's number for it where it gives one, and what else a rename leaves alone.
#[derive(Clone, Debug)]
struct Item {
    id: Option<(u64, u64)>,
    born: Option<SystemTime>,
    dir: bool,
    /// Of a file (0 and `None` for a folder: what is put into one is still that folder).
    len: u64,
    time: Option<SystemTime>,
}

impl Item {
    fn at(p: &Path) -> Option<Item> {
        let real = fileops::verbatim(p);
        let m = real.symlink_metadata().ok()?;
        let dir = m.is_dir();
        Some(Item {
            id: leaf_sys::fastcopy::file_id(&real),
            born: m.created().ok(),
            dir,
            len: if dir { 0 } else { m.len() },
            time: if dir { None } else { m.modified().ok() },
        })
    }

    fn is(&self, now: &Item) -> bool {
        let same_id = self.id.is_some() && self.id == now.id;
        self.dir == now.dir
            && if cfg!(windows) {
                // A program that saves by swapping in a new file (Word, many editors) leaves a new number, size and time, but
                // Windows hands the creation time on. FAT and some shares give no number that survives a rename: size and time
                same_id || self.born.is_some() && self.born == now.born || !self.dir && (self.len, self.time) == (now.len, now.time)
            } else {
                // (a number is handed out again after a delete: the creation time tells the two apart, where there is one)
                same_id && self.born == now.born
            }
    }
}

/// By the record's (old, new): the item that was renamed.
static RENAMED: Mutex<BTreeMap<(PathBuf, PathBuf), Item>> = Mutex::new(BTreeMap::new());
/// The new files, as they were made.
static CREATED: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

/// Called for every new record: keeps what its undo has to find. Reads the items.
pub(super) fn note(op: &UndoOp) {
    let renamed = |old: &PathBuf, new: &PathBuf| {
        let key = (old.clone(), new.clone());
        match Item::at(new) {
            Some(item) => RENAMED.lock().unwrap().insert(key, item),
            None => RENAMED.lock().unwrap().remove(&key),
        };
    };
    match op {
        UndoOp::ByAgent { op, .. } => note(op),
        UndoOp::Renamed { from, to } => renamed(from, to),
        UndoOp::BulkRenamed { pairs } => pairs.iter().for_each(|(old, new)| renamed(old, new)),
        UndoOp::Created { path } => {
            let file = fileops::verbatim(path).symlink_metadata().is_ok_and(|m| !m.is_dir());
            match mark_whole(path).filter(|_| file) {
                Some(mark) => CREATED.lock().unwrap().insert(path.clone(), mark),
                None => CREATED.lock().unwrap().remove(path),
            };
        }
        _ => {}
    }
}

/// Whether `at` still holds the item the rename (`old`, `new`) was about.
pub(super) fn still_renamed(old: &Path, new: &Path, at: &Path) -> bool {
    let was = RENAMED.lock().unwrap().get(&(old.to_path_buf(), new.to_path_buf())).cloned();
    was.zip(Item::at(at)).is_some_and(|(was, now)| was.is(&now))
}

/// Whether a new item is still as it was made: an empty folder, an unchanged (or empty) file.
pub(super) fn still_new(p: &Path) -> bool {
    let real = fileops::verbatim(p);
    match real.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::read_dir(real).is_ok_and(|mut inside| inside.next().is_none()),
        Ok(m) => match CREATED.lock().unwrap().get(p) {
            Some(was) => mark_whole(p) == Some(*was),
            None => m.len() == 0,
        },
        Err(_) => false,
    }
}

/// The record of a delete to the bin, (original, in the bin). Reads the items: not on the UI thread.
pub fn recycled(pairs: Pairs) -> UndoOp {
    let marks = marks_of(pairs.iter().map(|(_, bin)| bin), mark_same);
    UndoOp::Recycled { pairs, marks }
}

/// The record Redo gets after a restore: the items as they came back, everything in them. Redo removes them, so what is put
/// into one from here on keeps it.
fn restored(pairs: Pairs) -> UndoOp {
    let marks = marks_of(pairs.iter().map(|(orig, _)| orig), mark_whole);
    UndoOp::Recycled { pairs, marks }
}

fn gone(p: &Path) -> bool {
    fileops::verbatim(p).symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

pub(super) fn there(p: &Path) -> bool {
    fileops::verbatim(p).symlink_metadata().is_ok()
}

/// An item of a record, now.
#[derive(Debug, PartialEq)]
enum Now {
    Same,
    Gone,
    /// Not the item the job left there.
    Changed,
    Unreachable(String),
}

fn now(p: &Path, marks: &Marks, mark: fn(&Path) -> Option<u64>) -> Now {
    match fileops::verbatim(p).symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Now::Gone,
        Err(e) => Now::Unreachable(e.to_string()),
        Ok(_) => match mark(p) {
            Some(m) if marks.get(p) == Some(&m) => Now::Same,
            _ => Now::Changed,
        },
    }
}

/// What an undo or redo could not do, item by item: the job's error.
#[derive(Default)]
struct Said {
    changed: Vec<String>,
    gone: Vec<String>,
    other: Vec<String>,
}

impl Said {
    fn other(&mut self, p: &Path, why: impl std::fmt::Display) {
        self.other.push(format!("{}: {why}", rf_core::history::display_name(p)));
    }

    fn text(&self) -> Option<String> {
        let few = |list: &[String]| {
            let more = if list.len() > 8 { ", …" } else { "" };
            format!("{}{more}", list[..list.len().min(8)].join(", "))
        };
        let mut parts = Vec::new();
        if !self.changed.is_empty() {
            parts.push(format!("{} {}", t!("Changed since, so left where it is:"), few(&self.changed)));
        }
        if !self.gone.is_empty() {
            parts.push(format!("{} {}", t!("No longer there:"), few(&self.gone)));
        }
        if !self.other.is_empty() {
            parts.push(few(&self.other));
        }
        (!parts.is_empty()).then(|| parts.join(". "))
    }

    fn end(&self) -> anyhow::Result<bool> {
        match self.text() {
            Some(text) => Err(anyhow::anyhow!(text)),
            None => Ok(true),
        }
    }
}

// ---------------------------------------------------------------- taking things away (to the bin)

/// The paths a step may remove, those to try again later, and what is said about the others.
fn pick_unchanged(paths: &[PathBuf], marks: &Marks, mark: fn(&Path) -> Option<u64>, say_gone: bool) -> (Vec<PathBuf>, Vec<PathBuf>, Said) {
    let (mut go, mut retry, mut said) = (Vec::new(), Vec::new(), Said::default());
    for p in paths {
        match now(p, marks, mark) {
            Now::Same => go.push(p.clone()),
            Now::Gone if say_gone => said.gone.push(rf_core::history::display_name(p)),
            Now::Gone => {}
            Now::Changed => said.changed.push(rf_core::history::display_name(p)),
            Now::Unreachable(e) => {
                said.other(p, e);
                retry.push(p.clone());
            }
        }
    }
    (go, retry, said)
}

/// Undo of a copy: the copies that are still as they were made go to the bin.
pub(super) fn uncopy(pairs: Pairs, marks: Marks, turn: Held, cx: &mut App) {
    let paths = pairs.iter().map(|(_, made)| made.clone()).collect();
    let retry = Arc::new(Mutex::new(Vec::new()));
    let retry_done = retry.clone();
    let seen = marks.clone();
    let replay = crate::status_center::DeleteReplay {
        pick: Box::new(move |paths| {
            let (go, again, said) = pick_unchanged(paths, &seen, mark_whole, false);
            *retry.lock().unwrap() = again;
            (go, said.text())
        }),
        done: Box::new(move |went, _| {
            let _turn = turn;
            let retry = retry_done.lock().unwrap().clone();
            let (mut removed, mut stayed) = (Vec::new(), Vec::new());
            for (src, made) in pairs {
                if went.contains(&made) && gone(&made) {
                    removed.push((src, made));
                } else if went.contains(&made) || retry.contains(&made) {
                    stayed.push((src, made));
                }
            }
            if !stayed.is_empty() {
                keep(true, UndoOp::Transferred { kind: Transfer::Copy, pairs: stayed, marks, job: 0 });
            }
            if !removed.is_empty() {
                keep(false, UndoOp::Transferred { kind: Transfer::Copy, pairs: removed, marks: Marks::new(), job: 0 });
            }
        }),
    };
    crate::status_center::delete_replay(cx, paths, replay);
}

/// Undo of a new item or a restore from the bin: to the bin what `still` allows (the rest is left and said), and what could not
/// go stays on the Ctrl+Z stack. `redo`: the record of what went, when it can be done again.
pub(super) fn remove_again(
    paths: Vec<PathBuf>,
    still: fn(&Path) -> bool,
    stays: impl FnOnce(Vec<PathBuf>) -> UndoOp + Send + 'static,
    redo: Option<fn(Vec<PathBuf>) -> UndoOp>,
    turn: Held,
    cx: &mut App,
) {
    let replay = crate::status_center::DeleteReplay {
        pick: Box::new(move |paths| {
            let (mut go, mut said) = (Vec::new(), Said::default());
            for p in paths.iter().filter(|p| !gone(p)) {
                if still(p) { go.push(p.clone()) } else { said.changed.push(rf_core::history::display_name(p)) }
            }
            (go, said.text())
        }),
        done: Box::new(move |went, _| {
            let _turn = turn;
            let (removed, stayed): (Vec<PathBuf>, Vec<PathBuf>) = went.iter().cloned().partition(|p| gone(p));
            if !stayed.is_empty() {
                keep(true, stays(stayed));
            }
            if let Some(redo) = redo.filter(|_| !removed.is_empty()) {
                keep(false, redo(removed));
            }
        }),
    };
    crate::status_center::delete_replay(cx, paths, replay);
}

/// Redo of a delete: the items the undo put back go again, and the record holds where the bin has them now (new names there).
pub(super) fn redelete(pairs: Pairs, marks: Marks, turn: Held, cx: &mut App) {
    let paths = pairs.iter().map(|(orig, _)| orig.clone()).collect();
    let retry = Arc::new(Mutex::new(Vec::new()));
    let retry_done = retry.clone();
    let seen = marks.clone();
    let replay = crate::status_center::DeleteReplay {
        pick: Box::new(move |paths| {
            let (go, again, said) = pick_unchanged(paths, &seen, mark_whole, true);
            *retry.lock().unwrap() = again;
            (go, said.text())
        }),
        done: Box::new(move |went, results| {
            let _turn = turn;
            let retry = retry_done.lock().unwrap().clone();
            let binned: Pairs = results.iter().filter(|(orig, _)| went.contains(orig)).cloned().collect();
            if !binned.is_empty() {
                keep(true, recycled(binned));
            } else if went.iter().any(|p| gone(p)) {
                // (no trash on that drive and "permanently" chosen: nothing to bring back)
                keep(true, UndoOp::Final { what: t!("Delete") });
            }
            let stayed: Pairs = pairs.into_iter().filter(|(o, _)| (went.contains(o) && !gone(o)) || retry.contains(o)).collect();
            if !stayed.is_empty() {
                keep(false, UndoOp::Recycled { pairs: stayed, marks });
            }
        }),
    };
    crate::status_center::delete_replay(cx, paths, replay);
}

/// Whether the drive whose bin held `bin` is connected: an item that is only away with its drive is tried again later.
fn drive_there(bin: &Path) -> bool {
    // (Windows: the drive or share itself. Linux keeps no such name: the folder of the bin the item was in)
    let at = if cfg!(windows) { bin.ancestors().last() } else { bin.parent() };
    at.is_some_and(Path::is_dir)
}

/// Undo of a delete: the very items come back from the bin.
pub(super) fn unrecycle(pairs: Pairs, marks: Marks, turn: Held, cx: &mut App) {
    let title = format!("{} {}", t!("Restoring from Trash:"), crate::i18n::items(pairs.len()));
    crate::status_center::start(cx, title, move |_| {
        let _turn = turn;
        let listed = match leaf_sys::recycle::list() {
            Ok(l) => l,
            Err(e) => {
                keep(true, UndoOp::Recycled { pairs, marks });
                return Err(e);
            }
        };
        let mut said = Said::default();
        let (mut items, mut found, mut stayed) = (Vec::new(), Vec::new(), Vec::new());
        for (orig, bin) in pairs {
            let key = bin.to_string_lossy().into_owned();
            let Some(item) = listed.iter().find(|it| leaf_sys::recycle::same_item(&key, &it.parsing_path)) else {
                let silent = leaf_sys::recycle::unanswered();
                if !silent.is_empty() {
                    said.other(&orig, super::not_found(&silent));
                    stayed.push((orig, bin));
                } else if drive_there(&bin) {
                    said.other(&orig, t!("items were not found in the Trash"));
                } else {
                    said.other(&orig, t!("its drive is not connected; connect it and undo again"));
                    stayed.push((orig, bin));
                }
                continue;
            };
            // (a trash that gives a name out again must not hand back another item)
            if marks.get(&bin).is_some_and(|was| mark_same(&bin).is_some_and(|m| m != *was)) {
                said.changed.push(rf_core::history::display_name(&orig));
                continue;
            }
            items.push(item.clone());
            found.push((orig, bin));
        }
        if items.is_empty() {
            if !stayed.is_empty() {
                keep(true, UndoOp::Recycled { pairs: stayed, marks });
            }
            return said.end();
        }
        let (back, r) = leaf_sys::recycle::restore_reporting(&items);
        // Redo deletes only what came back (never the item that held a restored one's name)
        let mut done = Vec::new();
        for ((orig, bin), item) in found.into_iter().zip(&items) {
            if back.contains(&Path::new(&item.original_location).join(&item.name)) {
                done.push((orig, bin));
            } else {
                said.other(&orig, t!("still in the Trash"));
                stayed.push((orig, bin));
            }
        }
        if !done.is_empty() {
            keep(false, restored(done));
        }
        if !stayed.is_empty() {
            keep(true, UndoOp::Recycled { pairs: stayed, marks });
        }
        r?;
        said.end()
    });
}

// ---------------------------------------------------------------- moving back and forth

/// One undo or redo of a move while it runs. `from` is where an item is, `to` the exact path it gets back.
#[derive(Default)]
struct Step {
    done: Pairs,
    /// Of `to`, for the items of `done`.
    marks: Marks,
    stayed: Pairs,
    /// Of `from`, for the items of `stayed`.
    stay_marks: Marks,
    /// For the engine: another drive, or a folder only the administrator may change.
    across: Pairs,
    /// (folder of our own, from, to): for the engine too, where the name the item has now is taken at the destination.
    aside: Vec<(PathBuf, PathBuf, PathBuf)>,
    /// Items renamed here: their tags follow (the engine's own moves carry theirs).
    follow: Pairs,
    said: Said,
}

impl Step {
    fn finished(&mut self, from: PathBuf, to: PathBuf) {
        if let Some(m) = mark_same(&to) {
            self.marks.insert(to.clone(), m);
        }
        self.done.push((from, to));
    }
}

/// Renames every item that can be straight to its exact old name, never over anything.
fn rename_exact(items: Pairs, marks: &Marks) -> Step {
    let mut s = Step { stay_marks: marks.clone(), ..Default::default() };
    for (from, to) in items {
        match now(&from, marks, mark_same) {
            Now::Same => {}
            Now::Gone => {
                s.said.gone.push(rf_core::history::display_name(&from));
                continue;
            }
            Now::Changed => {
                s.said.changed.push(rf_core::history::display_name(&from));
                continue;
            }
            Now::Unreachable(e) => {
                s.said.other(&from, e);
                s.stayed.push((from, to));
                continue;
            }
        }
        if there(&to) {
            s.said.other(&to, t!("something else has this name now"));
            s.stayed.push((from, to));
            continue;
        }
        match fileops::rename_no_replace(&fileops::verbatim(&from), &fileops::verbatim(&to)) {
            Ok(()) => {
                s.follow.push((from.clone(), to.clone()));
                s.finished(from, to);
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::CrossesDevices | std::io::ErrorKind::PermissionDenied) => {
                // the engine moves it under the name it has now: that one must be free over there, or it would be a clash with
                // a file that has nothing to do with this
                let odd = from.file_name() != to.file_name();
                let taken = to.parent().zip(from.file_name()).map(|(dir, name)| dir.join(name)).filter(|p| odd && there(p));
                // ("keep both": into an empty folder of our own over there, and from there to the exact name)
                match taken.zip(to.parent()) {
                    Some((p, dir)) => match aside_dir(dir) {
                        Ok(own) => s.aside.push((own, from, to)),
                        Err(e) => {
                            s.said.other(&p, format!("{} ({e})", t!("another file has this name, and no temporary folder could be made beside it")));
                            s.stayed.push((from, to));
                        }
                    },
                    None => s.across.push((from, to)),
                }
            }
            Err(e) => {
                s.said.other(&from, e);
                s.stayed.push((from, to));
            }
        }
    }
    s
}

/// A new, empty folder of our own in `parent`.
fn aside_dir(parent: &Path) -> std::io::Result<PathBuf> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    loop {
        let dir = parent.join(format!(".leaf-move-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        match std::fs::create_dir(fileops::verbatim(&dir)) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// `to`, or the first `name (n).ext` beside it that is free.
fn free_beside(to: &Path) -> PathBuf {
    let (stem, ext) = (to.file_stem().unwrap_or_default().to_string_lossy(), to.extension().map(|e| format!(".{}", e.to_string_lossy())));
    let mut at = to.to_path_buf();
    let mut n = 2;
    while there(&at) {
        at = to.with_file_name(format!("{stem} ({n}){}", ext.as_deref().unwrap_or_default()));
        n += 1;
    }
    at
}

/// Takes what the engine put into our folder `own` out again, to the exact name (a free one if that was taken meanwhile), and
/// removes the folder, which goes only when empty. Answers the engine's results with the paths the items have now.
fn leave_aside(own: &Path, from: &Path, to: &Path, results: &[(PathBuf, PathBuf)], s: &mut Step) -> Pairs {
    let Some(name) = from.file_name() else { return results.to_vec() };
    let inside = own.join(name);
    let mut at = inside.clone();
    if there(&inside) {
        let free = free_beside(to);
        match fileops::rename_no_replace(&fileops::verbatim(&inside), &fileops::verbatim(&free)) {
            Ok(()) => {
                s.follow.push((inside.clone(), free.clone()));
                at = free;
            }
            Err(e) => s.said.other(&inside, format!("{} {} ({e})", t!("left in"), own.display())),
        }
    }
    let _ = std::fs::remove_dir(fileops::verbatim(own));
    let moved = |made: &PathBuf| match made.strip_prefix(&inside) {
        Ok(rest) if rest.as_os_str().is_empty() => at.clone(),
        Ok(rest) => at.join(rest),
        Err(_) => made.clone(),
    };
    results.iter().map(|(a, made)| (a.clone(), moved(made))).collect()
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let (mut out, mut stack) = (Vec::new(), vec![dir.to_path_buf()]);
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(fileops::verbatim(&d)).into_iter().flatten().flatten() {
            let p = d.join(e.file_name());
            if e.file_type().is_ok_and(|t| t.is_dir()) { stack.push(p) } else { out.push(p) }
        }
    }
    out
}

/// After the engine moved `group`: each item gets its exact old name (only what the engine itself says it made is renamed).
fn land(group: Pairs, results: &[(PathBuf, PathBuf)], s: &mut Step) {
    for (from, to) in group {
        if !gone(&from) {
            s.said.other(&from, t!("not moved back"));
            let left: Vec<PathBuf> = results.iter().filter(|(a, _)| a != &from && a.starts_with(&from)).map(|(a, _)| a.clone()).collect();
            if left.is_empty() {
                s.stayed.push((from, to));
                continue;
            }
            // part of a folder went: those are done, the files still there are the ones to try again
            for (a, b) in results.iter().filter(|(a, _)| left.contains(a)) {
                s.finished(a.clone(), b.clone());
            }
            for f in files_under(&from) {
                let Ok(rel) = f.strip_prefix(&from) else { continue };
                if let Some(m) = mark_same(&f) {
                    s.stay_marks.insert(f.clone(), m);
                }
                let back = to.join(rel);
                s.stayed.push((f, back));
            }
            continue;
        }
        let exact = results.iter().find(|(a, _)| *a == from);
        let key = rf_core::pathkey::path_key(&from);
        let Some((_, landed)) = exact.or_else(|| results.iter().find(|(a, _)| rf_core::pathkey::path_key(a) == key)) else {
            s.said.other(&from, t!("moved, but where to is not known"));
            continue;
        };
        let mut at = landed.clone();
        if at != to {
            if !there(&to) && fileops::rename_no_replace(&fileops::verbatim(&at), &fileops::verbatim(&to)).is_ok() {
                s.follow.push((at, to.clone()));
                at = to;
            } else {
                s.said.other(&at, t!("came back under this name"));
            }
        }
        s.finished(from, at);
    }
}

fn swapped(pairs: Pairs) -> Pairs {
    pairs.into_iter().map(|(a, b)| (b, a)).collect()
}

/// The records after a step: what went through onto the other stack, what stayed back onto this one.
fn record(undo: bool, s: &mut Step) {
    let (mut done, mut stayed) = (std::mem::take(&mut s.done), std::mem::take(&mut s.stayed));
    if undo {
        (done, stayed) = (swapped(done), swapped(stayed));
    }
    if !stayed.is_empty() {
        keep(undo, UndoOp::Transferred { kind: Transfer::Move, pairs: stayed, marks: std::mem::take(&mut s.stay_marks), job: 0 });
    }
    if !done.is_empty() {
        keep(!undo, UndoOp::Transferred { kind: Transfer::Move, pairs: done, marks: std::mem::take(&mut s.marks), job: 0 });
    }
}

/// Undo (`undo`) or redo of a move: `pairs` are (source, result) as the record has them.
pub(super) fn move_step(undo: bool, pairs: Pairs, marks: Marks, turn: Held, cx: &mut App) {
    let items = if undo { swapped(pairs) } else { pairs };
    let title = format!("{} {}", if undo { t!("Undoing move:") } else { t!("Redoing move:") }, crate::i18n::items(items.len()));
    let state = Arc::new(Mutex::new(Step::default()));
    let filled = state.clone();
    crate::status_center::start_with(
        cx,
        title,
        move |_| {
            // folders the move emptied and removed are made again first
            let dirs = items.iter().filter_map(|(_, to)| to.parent().map(Into::into)).collect();
            if let Err(e) = super::recreate_dirs(&dirs) {
                *filled.lock().unwrap() = Step { stayed: items, stay_marks: marks, ..Default::default() };
                return Err(e);
            }
            let step = rename_exact(items, &marks);
            let end = step.said.end();
            *filled.lock().unwrap() = step;
            end
        },
        Some(Box::new(move |_, cx| move_rest(undo, state, turn, cx))),
    );
}

/// The items the engine has to move, one job per folder they go to; then the records.
fn move_rest(undo: bool, state: Arc<Mutex<Step>>, turn: Held, cx: &mut App) {
    let (across, aside) = {
        let mut s = state.lock().unwrap();
        (std::mem::take(&mut s.across), std::mem::take(&mut s.aside))
    };
    // (the engine's destination, and whether it is a folder of our own)
    let mut groups: BTreeMap<(PathBuf, bool), Pairs> = Default::default();
    for (from, to) in across {
        if let Some(dir) = to.parent() {
            groups.entry((dir.to_path_buf(), false)).or_default().push((from, to));
        }
    }
    for (own, from, to) in aside {
        groups.entry((own, true)).or_default().push((from, to));
    }
    let finish = move |state: &Mutex<Step>, cx: &mut App| {
        let mut s = state.lock().unwrap();
        record(undo, &mut s);
        let follow = std::mem::take(&mut s.follow);
        crate::tags::follow(cx, &follow);
    };
    if groups.is_empty() {
        return finish(&state, cx);
    }
    let running = std::rc::Rc::new(std::cell::Cell::new(groups.len()));
    for ((dir, own), group) in groups {
        let sources = group.iter().map(|(from, _)| from.clone()).collect();
        let slot = Arc::new(Mutex::new(Some(group)));
        let (in_job, filled, state, running) = (slot.clone(), state.clone(), state.clone(), running.clone());
        let held = turn.clone();
        let own = own.then(|| dir.clone());
        let made = own.clone();
        crate::status_center::transfer_replay(
            cx,
            Transfer::Move,
            sources,
            dir,
            move |results| {
                let group = in_job.lock().unwrap().take()?;
                let mut s = filled.lock().unwrap();
                s.said = Said::default();
                let results = match (&made, group.first()) {
                    (Some(dir), Some((from, to))) => leave_aside(dir, from, to, results, &mut s),
                    _ => results.to_vec(),
                };
                land(group, &results, &mut s);
                s.said.text()
            },
            move |_, cx| {
                let _held = held;
                // (empty by now, or never used)
                if let Some(dir) = &own {
                    let _ = std::fs::remove_dir(fileops::verbatim(dir));
                }
                // (never run: refused for lack of room, or cancelled before it began)
                if let Some(group) = slot.lock().unwrap().take() {
                    state.lock().unwrap().stayed.extend(group);
                }
                running.set(running.get() - 1);
                if running.get() == 0 {
                    finish(&state, cx);
                }
            },
        );
    }
}

/// Redo of a copy: copied again, and the record holds what this run made (a clash may be answered differently).
pub(super) fn recopy(pairs: Pairs, turn: Held, cx: &mut App) {
    let mut groups: BTreeMap<PathBuf, Pairs> = Default::default();
    for (src, dst) in pairs {
        if let Some(dir) = dst.parent() {
            groups.entry(dir.to_path_buf()).or_default().push((src, dst));
        }
    }
    #[derive(Default)]
    struct Copied {
        made: Pairs,
        marks: Marks,
        stayed: Pairs,
    }
    let state = Arc::new(Mutex::new(Copied::default()));
    let running = std::rc::Rc::new(std::cell::Cell::new(groups.len()));
    for (dir, group) in groups {
        let sources = group.iter().map(|(src, _)| src.clone()).collect();
        let (filled, state, running) = (state.clone(), state.clone(), running.clone());
        let held = turn.clone();
        crate::status_center::transfer_replay(
            cx,
            Transfer::Copy,
            sources,
            dir,
            move |results| {
                let marks = copy_marks(results);
                let mut s = filled.lock().unwrap();
                s.marks.extend(marks);
                s.made.extend_from_slice(results);
                None
            },
            move |ok, _| {
                let _held = held;
                let mut s = state.lock().unwrap();
                if !ok {
                    let left: Pairs = group.into_iter().filter(|(src, _)| !s.made.iter().any(|(a, _)| a.starts_with(src))).collect();
                    s.stayed.extend(left);
                }
                running.set(running.get() - 1);
                if running.get() > 0 {
                    return;
                }
                let Copied { made, marks, stayed } = std::mem::take(&mut *s);
                if !stayed.is_empty() {
                    keep(false, UndoOp::Transferred { kind: Transfer::Copy, pairs: stayed, marks: Marks::new(), job: 0 });
                }
                if !made.is_empty() {
                    keep(true, UndoOp::Transferred { kind: Transfer::Copy, pairs: made, marks, job: 0 });
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    // (not `use super::*`: the toolkit's glob brings an attribute named `test` that shadows the real one)
    use super::{Item, Marks, Now, PathBuf, Step, Transfer, UndoOp, aside_dir, note, still_new, still_renamed, drive_there, land, leave_aside, mark_whole, now, pick_unchanged, rename_exact, restored, swapped, transferred};

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rf-undo-replay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("x")).unwrap();
        std::fs::create_dir_all(dir.join("y")).unwrap();
        dir
    }

    fn marks(op: UndoOp) -> Marks {
        match op {
            UndoOp::Transferred { marks, .. } => marks,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn undo_of_a_copy_leaves_what_is_not_the_copy_any_more() {
        let dir = temp("copy");
        let (file, tree, deleted) = (dir.join("y").join("a"), dir.join("y").join("tree"), dir.join("y").join("deleted"));
        std::fs::write(&file, b"a").unwrap();
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(&deleted, b"d").unwrap();
        let src = |name: &str| dir.join("x").join(name);
        std::fs::write(src("a"), b"a").unwrap();
        std::fs::create_dir(src("tree")).unwrap();
        std::fs::write(src("deleted"), b"d").unwrap();
        let pairs = [("a", &file), ("tree", &tree), ("deleted", &deleted)].map(|(n, p)| (src(n), p.clone())).to_vec();
        let seen = marks(transferred(Transfer::Copy, pairs));
        let all = [file.clone(), tree.clone(), deleted.clone()];
        assert_eq!(pick_unchanged(&all, &seen, mark_whole, false).0, all);
        std::fs::write(&file, b"saved again").unwrap();
        std::fs::write(tree.join("mine"), b"m").unwrap();
        std::fs::remove_file(&deleted).unwrap();
        let (go, retry, said) = pick_unchanged(&all, &seen, mark_whole, false);
        assert!(go.is_empty() && retry.is_empty(), "{go:?}");
        assert_eq!(said.changed, ["a", "tree"]);
        assert_eq!(now(&deleted, &seen, mark_whole), Now::Gone);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redo_of_a_delete_leaves_a_folder_that_was_filled_since_it_came_back() {
        let dir = temp("redo-delete");
        let tree = dir.join("y").join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("a"), b"a").unwrap();
        let UndoOp::Recycled { marks, .. } = restored(vec![(tree.clone(), dir.join("x").join("in-the-bin"))]) else { panic!() };
        let all = [tree.clone()];
        assert_eq!(pick_unchanged(&all, &marks, mark_whole, true).0, all);
        std::fs::write(tree.join("new"), b"n").unwrap();
        let (go, _, said) = pick_unchanged(&all, &marks, mark_whole, true);
        assert!(go.is_empty());
        assert_eq!(said.changed, ["tree"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_was_written_or_added_while_the_copy_ran_is_not_the_copy() {
        let dir = temp("meanwhile");
        let (src, made) = (dir.join("x").join("t"), dir.join("y").join("t"));
        for d in [&src, &made] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join("a"), b"a").unwrap();
        }
        let pair = [(src.clone(), made.clone())];
        assert!(marks(transferred(Transfer::Copy, pair.to_vec())).contains_key(&made));
        std::fs::write(made.join("a"), b"edited").unwrap();
        assert!(marks(transferred(Transfer::Copy, pair.to_vec())).is_empty());
        std::fs::write(made.join("a"), b"a").unwrap();
        std::fs::write(made.join("mine"), b"m").unwrap();
        assert!(marks(transferred(Transfer::Copy, pair.to_vec())).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_came_through_our_own_folder_gets_the_exact_name_and_the_folder_goes() {
        let dir = temp("aside");
        let own = aside_dir(&dir.join("y")).unwrap();
        let (from, to) = (dir.join("x").join("a.txt"), dir.join("y").join("a (2).txt"));
        std::fs::write(dir.join("y").join("a.txt"), b"other").unwrap();
        std::fs::write(own.join("a.txt"), b"mine").unwrap();
        let mut s = Step::default();
        let results = leave_aside(&own, &from, &to, &[(from.clone(), own.join("a.txt"))], &mut s);
        land(vec![(from.clone(), to.clone())], &results, &mut s);
        assert_eq!(s.done, [(from, to.clone())]);
        assert_eq!(std::fs::read(&to).unwrap(), b"mine");
        assert_eq!(std::fs::read(dir.join("y").join("a.txt")).unwrap(), b"other");
        assert!(!own.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_item_is_taken_back_only_while_it_is_as_made() {
        let dir = temp("new");
        let (folder, file) = (dir.join("y").join("folder"), dir.join("y").join("file.txt"));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&file, b"").unwrap();
        for p in [&folder, &file] {
            note(&UndoOp::Created { path: p.clone() });
            assert!(still_new(p));
        }
        std::fs::write(folder.join("in"), b"x").unwrap();
        std::fs::write(&file, b"written").unwrap();
        assert!(!still_new(&folder) && !still_new(&file));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_of_a_rename_knows_another_item_under_the_new_name() {
        let dir = temp("renamed");
        let (old, new) = (dir.join("y").join("old"), dir.join("y").join("new"));
        std::fs::write(&new, b"mine").unwrap();
        note(&UndoOp::Renamed { from: old.clone(), to: new.clone() });
        assert!(still_renamed(&old, &new, &new));
        // the item keeps being itself under another name
        std::fs::rename(&new, &old).unwrap();
        assert!(still_renamed(&old, &new, &old));
        assert!(Item::at(&dir.join("y")).is_some_and(|d| d.len == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// By hand: on a real disk Windows may hand a creation time on to the next file of a name.
    #[test]
    fn a_file_saved_by_swapping_in_a_new_one_is_still_the_renamed_item_on_windows() {
        let at = |secs| Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
        let was = Item { id: Some((1, 1)), born: at(10), dir: false, len: 4, time: at(10) };
        let saved = Item { id: Some((1, 2)), len: 9, time: at(20), ..was.clone() };
        assert_eq!(was.is(&saved), cfg!(windows));
        // another file, made at another time
        assert!(!was.is(&Item { born: at(20), ..saved.clone() }));
        assert!(!was.is(&Item { dir: true, ..was.clone() }));
    }

    #[test]
    fn a_drive_that_is_not_there_is_told_from_an_emptied_bin() {
        let dir = temp("drive");
        assert!(drive_there(&dir.join("x").join("emptied")));
        #[cfg(windows)]
        assert!(!drive_there(std::path::Path::new(r"\\leaf-test.invalid\share\$Recycle.Bin\S-1\$R1")));
        #[cfg(not(windows))]
        assert!(!drive_there(&dir.join("unplugged").join("files").join("a")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_move_kept_as_both_comes_back_under_its_own_name_and_goes_again() {
        let dir = temp("both");
        let (src, dst) = (dir.join("x").join("a.txt"), dir.join("y").join("a (2).txt"));
        std::fs::write(&dst, b"mine").unwrap();
        std::fs::write(dir.join("y").join("a.txt"), b"other").unwrap();
        let record = marks(transferred(Transfer::Move, vec![(src.clone(), dst.clone())]));
        let undone = rename_exact(swapped(vec![(src.clone(), dst.clone())]), &record);
        assert!(undone.stayed.is_empty() && undone.done == [(dst.clone(), src.clone())]);
        assert_eq!(std::fs::read(&src).unwrap(), b"mine");
        let redone = rename_exact(vec![(src.clone(), dst.clone())], &undone.marks);
        assert!(redone.stayed.is_empty() && dst.is_file() && !src.exists());
        // the name taken meanwhile: nothing is replaced, and the item waits for another try
        std::fs::write(&src, b"new").unwrap();
        let blocked = rename_exact(swapped(vec![(src.clone(), dst.clone())]), &redone.marks);
        assert!(blocked.done.is_empty() && blocked.stayed.len() == 1);
        assert_eq!(std::fs::read(&src).unwrap(), b"new");
        // another file under the moved one's name is not touched
        std::fs::remove_file(&src).unwrap();
        std::fs::write(&dst, b"somebody else's file").unwrap();
        let other = rename_exact(swapped(vec![(src.clone(), dst.clone())]), &redone.marks);
        assert!(other.done.is_empty() && other.stayed.is_empty() && dst.is_file() && !src.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_the_engine_moved_under_another_name_gets_the_exact_one() {
        let dir = temp("land");
        let (from, to) = (dir.join("y").join("a (2).txt"), dir.join("x").join("a.txt"));
        let landed = dir.join("x").join("a (2).txt");
        std::fs::write(&landed, b"a").unwrap();
        let mut s = Step::default();
        land(vec![(from.clone(), to.clone())], &[(from.clone(), landed.clone())], &mut s);
        assert!(to.is_file() && !landed.exists());
        assert_eq!(s.done, [(from, to)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
