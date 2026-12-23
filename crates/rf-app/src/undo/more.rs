//! The newer records of [`super`]: actions that cannot be undone, "New folder with selection" as one step, what leaf made
//! itself (an extraction, an archive, a shortcut) and items renamed or made on a server.

use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gpui_kit::*;
use leaf_sys::fileops::{self, Tracker, Transfer};
use leaf_vfs::{Fs, FsError};
use rf_core::vpath::VPath;

use super::{Held, RUNNING, STACK, UndoOp, keep, named, push};
use crate::t;

/// Records an action Ctrl+Z cannot take back: the next Ctrl+Z says so instead of undoing something older.
pub fn push_final(what: &'static str) {
    push(UndoOp::Final { what });
}

/// [`push_final`], unless the newest record says the same already (a delete and its retry as administrator are one step).
pub fn push_final_once(what: &'static str) {
    if !matches!(STACK.lock().last(), Some(UndoOp::Final { what: top }) if *top == what) {
        push_final(what);
    }
}

/// The most recent record, taken off; for one that cannot be undone also the name of the record now on top.
pub(super) fn pop_next(stack: &mut Vec<UndoOp>) -> Option<(UndoOp, Option<String>)> {
    let op = stack.pop()?;
    let older = matches!(op, UndoOp::Final { .. }).then(|| stack.last().map(named)).flatten();
    Some((op, older))
}

/// Ctrl+Z met a record that cannot be undone: said, and nothing else happens.
pub(super) fn refuse(what: &'static str, older: Option<String>, cx: &mut App) {
    let mut msg = t!("{what} can't be undone.").replace("{what}", what);
    if let Some(older) = older {
        msg.push_str("\n\n");
        msg.push_str(&t!("Press Ctrl+Z again to undo the action before it: {older}.").replace("{older}", &older));
    }
    // (deferred: Ctrl+Z comes from inside the window the question is asked in)
    cx.defer(move |cx| {
        if let Some(w) = cx.active_window().or_else(|| cx.windows().first().copied()) {
            let _ = w.update(cx, |_, window, cx| crate::prompt::notice(t!("Undo"), msg, window, cx));
        }
    });
}

/// Whether a delete that left no way back did delete: one of `paths` is gone, or `unfinished` (a permanent delete that did not
/// run to its end may have removed things inside a folder that is still there).
pub(crate) fn gone_for_good(unfinished: bool, paths: &[PathBuf]) -> bool {
    unfinished || paths.iter().any(|p| std::fs::symlink_metadata(fileops::verbatim(p)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound))
}

/// After "New folder with selection": the creation of `folder` and the move into it become one record.
pub fn gather(folder: &Path) {
    let mut s = STACK.lock();
    let before = s.len();
    gather_in(&mut s, folder);
    // (two records became one)
    if s.len() < before
        && let Some(newer) = RUNNING.lock().as_mut()
    {
        *newer = newer.saturating_sub(1);
    }
}

fn gather_in(stack: &mut Vec<UndoOp>, folder: &Path) {
    let [.., UndoOp::Created { path }, UndoOp::Transferred { kind: Transfer::Move, pairs, .. }] = stack.as_slice() else { return };
    if path != folder || !pairs.iter().all(|(_, made)| made.starts_with(folder)) {
        return;
    }
    let Some(UndoOp::Transferred { pairs, .. }) = stack.pop() else { return };
    stack.pop();
    stack.push(UndoOp::Gathered { folder: folder.to_path_buf(), pairs });
}

/// Renames within a drive; to another drive through the system's move (the item may then keep its name from the folder).
fn move_back(from: &Path, to: &Path, t: &Arc<Tracker>) -> anyhow::Result<()> {
    // (verbatim for the std calls: "a." must not be taken for "a" beside it)
    let (real_from, real_to) = (fileops::verbatim(from), fileops::verbatim(to));
    anyhow::ensure!(real_to.symlink_metadata().is_err(), "{}: {}", to.display(), t!("something else has this name now"));
    let parent = to.parent().ok_or_else(|| anyhow::anyhow!("{}", to.display()))?;
    std::fs::create_dir_all(fileops::verbatim(parent))?;
    if std::fs::rename(&real_from, &real_to).is_err() {
        anyhow::ensure!(fileops::transfer_tracked(Transfer::Move, &[from.to_path_buf()], parent, t.clone())?, "{}", from.display());
        if let Some(name) = from.file_name().filter(|n| Some(*n) != to.file_name()) {
            std::fs::rename(fileops::verbatim(&parent.join(name)), &real_to)?;
        }
    }
    Ok(())
}

/// The pairs of a half done step: those that went through and those that did not.
#[derive(Default)]
struct Moved {
    done: Vec<(PathBuf, PathBuf)>,
    stayed: Vec<(PathBuf, PathBuf)>,
    errors: Vec<String>,
}

/// Undo of "New folder with selection": the items go back, then the folder goes if it is empty. What could not go back stays in it.
fn ungather(folder: &Path, pairs: &[(PathBuf, PathBuf)], t: &Arc<Tracker>) -> Moved {
    let mut out = Moved::default();
    for (src, dst) in pairs.iter().rev() {
        match move_back(dst, src, t) {
            Ok(()) => out.done.push((src.clone(), dst.clone())),
            Err(e) => {
                out.errors.push(format!("{}: {e}", rf_core::history::display_name(dst)));
                out.stayed.push((src.clone(), dst.clone()));
            }
        }
    }
    // only the folder leaf made, and only while nothing is in it (`remove_dir` removes nothing else): what was put into it
    // since, empty folders too, is the user's
    if out.stayed.is_empty() && std::fs::remove_dir(fileops::verbatim(folder)).is_err() && fileops::verbatim(folder).is_dir() {
        out.errors.push(format!("{}: {}", rf_core::history::display_name(folder), t!("it is no longer empty, so it is left where it is")));
    }
    out
}

fn regather(folder: &Path, pairs: &[(PathBuf, PathBuf)], t: &Arc<Tracker>) -> anyhow::Result<Moved> {
    // (there already after an undo that left something in it)
    if !fileops::verbatim(folder).is_dir() {
        std::fs::create_dir(fileops::verbatim(folder))?;
    }
    let mut out = Moved::default();
    for (src, dst) in pairs {
        match move_back(src, dst, t) {
            Ok(()) => out.done.push((src.clone(), dst.clone())),
            Err(e) => {
                out.errors.push(format!("{}: {e}", rf_core::history::display_name(src)));
                out.stayed.push((src.clone(), dst.clone()));
            }
        }
    }
    Ok(out)
}

/// The job's end for a step that may be half done: an error names what did not move.
fn ended(out: &Moved, what: &'static str) -> anyhow::Result<bool> {
    anyhow::ensure!(out.errors.is_empty(), "{what} {}", out.errors.join("; "));
    Ok(true)
}

/// What tells that an item is still as it was made: for a file its size and time, for a folder those of everything in it.
/// `None`: it is not there, or cannot be read.
pub(crate) fn stamp(path: &Path) -> Option<u64> {
    let mut entries = Vec::new();
    let mut stack = vec![(path.to_path_buf(), path.symlink_metadata().ok()?)];
    while let Some((p, m)) = stack.pop() {
        let rel = p.strip_prefix(path).ok()?.to_path_buf();
        if m.is_dir() {
            for e in std::fs::read_dir(&p).ok()? {
                let e = e.ok()?;
                stack.push((e.path(), e.metadata().ok()?));
            }
            entries.push((rel, true, 0, None));
        } else {
            entries.push((rel, false, m.len(), m.modified().ok()));
        }
    }
    entries.sort();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    entries.hash(&mut h);
    Some(h.finish())
}

/// Records what leaf made, so Ctrl+Z moves it to the Trash. Reads the items (call it off the UI thread). With nothing that can be
/// stamped the record says it cannot be undone.
pub fn push_made(what: &'static str, items: Vec<PathBuf>) {
    let items: Vec<(PathBuf, u64)> = items.into_iter().filter_map(|p| stamp(&p).map(|s| (p, s))).collect();
    if items.is_empty() {
        push_final(what);
    } else {
        push(UndoOp::Made { what, items });
    }
}

/// The made items still as they were, and the names of those changed since (gone ones are neither).
fn split_made(items: &[(PathBuf, u64)]) -> (Vec<PathBuf>, Vec<String>) {
    let (mut same, mut changed) = (Vec::new(), Vec::new());
    for (p, was) in items {
        if p.symlink_metadata().is_err() {
            continue;
        }
        if stamp(p) == Some(*was) {
            same.push(p.clone());
        } else {
            changed.push(rf_core::history::display_name(p));
        }
    }
    (same, changed)
}

fn unmake(what: &'static str, items: Vec<(PathBuf, u64)>, turn: Held, cx: &mut App) {
    let unchanged = Arc::new(Mutex::new(Vec::new()));
    let out = unchanged.clone();
    crate::status_center::start_with(
        cx,
        format!("{}: {what}", t!("Undo")),
        move |_| {
            let (same, changed) = split_made(&items);
            *out.lock().unwrap() = items.into_iter().filter(|(p, _)| same.contains(p)).collect();
            anyhow::ensure!(changed.is_empty(), "{} {}", t!("Changed since, so left where it is:"), changed.join(", "));
            Ok(true)
        },
        Some(Box::new(move |_, cx| {
            let items: Vec<(PathBuf, u64)> = std::mem::take(&mut *unchanged.lock().unwrap());
            if !items.is_empty() {
                let paths = items.iter().map(|(p, _)| p.clone()).collect();
                // (what the bin did not take stays undoable)
                let stays = move |left: Vec<PathBuf>| UndoOp::Made { what, items: items.into_iter().filter(|(p, _)| left.contains(p)).collect() };
                super::replay::remove_again(paths, |_| true, stays, None, turn, cx);
            }
        })),
    );
}

fn server(v: &VPath) -> anyhow::Result<std::sync::Arc<dyn Fs>> {
    leaf_vfs::fs_for(v.scheme()).map_err(|e| anyhow::anyhow!("{}", crate::i18n::td(&e.to_string())))
}

fn fs_error(e: FsError) -> anyhow::Error {
    match e {
        FsError::Exists => anyhow::anyhow!(t!("An item with this name already exists. Try another name.")),
        e => anyhow::anyhow!("{}", crate::i18n::td(&e.to_string())),
    }
}

/// Undo (`undo`) or redo of a rename on a server, never over something that is there. `from` and `to` are the record's.
pub(super) fn rename_remote(undo: bool, from: VPath, to: VPath, turn: Held, cx: &mut App) {
    let (at, back) = if undo { (to.clone(), from.clone()) } else { (from.clone(), to.clone()) };
    let title = format!("{} {} → {}", t!("Renaming"), at.name(), back.name());
    let done = crate::remote::touch_when_done(&at);
    crate::status_center::start_with(
        cx,
        title,
        move |_| {
            let _turn = turn;
            let r = match server(&at) {
                Ok(fs) => fs.rename(&at, &back, false),
                Err(e) => Err(FsError::Other(e.to_string())),
            };
            match r {
                Ok(()) => keep(!undo, UndoOp::RemoteRenamed { from, to }),
                // (the item is gone: nothing left to try again)
                Err(FsError::NotFound) => return Err(fs_error(FsError::NotFound)),
                Err(e) => {
                    keep(undo, UndoOp::RemoteRenamed { from, to });
                    return Err(fs_error(e));
                }
            }
            Ok(true)
        },
        done,
    );
}

fn is_empty(fs: &dyn Fs, path: &VPath, folder: bool) -> Result<bool, FsError> {
    Ok(if folder { fs.list(path, 1, &|| false, &mut |_| {})? == 0 } else { fs.stat(path)?.size == 0 })
}

/// Removes an item leaf made on a server, only while it is still empty.
fn remove_new(fs: &dyn Fs, path: &VPath, folder: bool) -> anyhow::Result<()> {
    let empty = is_empty(fs, path, folder).map_err(fs_error)?;
    anyhow::ensure!(empty, "{}: {}", path.name(), t!("it is no longer empty, so it is left where it is"));
    fs.remove(path, false).map_err(fs_error)
}

/// Undoes the records of this file; any other record comes back for [`super::undo_op`].
pub(super) fn undo(op: UndoOp, turn: &Held, cx: &mut App) -> Option<UndoOp> {
    match op {
        // (asked about before it gets here)
        UndoOp::Final { .. } => {}
        UndoOp::Gathered { folder, pairs } => {
            let title = format!("{}: {}", t!("Undo"), t!("New folder with selection"));
            let record = pairs.clone();
            step(title, t!("files could not be moved back"), folder, cx, move |folder, t| Ok(ungather(folder, &pairs, t)), true, record, turn.clone());
        }
        UndoOp::Made { what, items } => unmake(what, items, turn.clone(), cx),
        UndoOp::RemoteRenamed { from, to } => rename_remote(true, from, to, turn.clone(), cx),
        UndoOp::RemoteCreated { path, folder } => {
            let title = format!("{}: {} {}", t!("Undo"), t!("Create"), path.name());
            let done = crate::remote::touch_when_done(&path);
            let held = turn.clone();
            let work = move |_| {
                let _held = held;
                let fs = server(&path)?;
                let r = remove_new(&*fs, &path, folder);
                // still empty, or the server could not be asked: it stays undoable (filled or gone: it is let go)
                if r.is_err() && !matches!(is_empty(&*fs, &path, folder), Ok(false) | Err(FsError::NotFound)) {
                    keep(true, UndoOp::RemoteCreated { path, folder });
                }
                r?;
                Ok(true)
            };
            crate::status_center::start_with(cx, title, work, done);
        }
        other => return Some(other),
    }
    None
}

pub(super) fn redo_gathered(folder: PathBuf, pairs: Vec<(PathBuf, PathBuf)>, turn: Held, cx: &mut App) {
    let title = format!("{}: {}", t!("Redo"), t!("New folder with selection"));
    let record = pairs.clone();
    step(title, t!("files could not be moved"), folder, cx, move |folder, t| regather(folder, &pairs, t), false, record, turn);
}

/// Runs an undo (`undo`) or redo of "New folder with selection" as a job. What moved goes onto the other stack, what stayed
/// back onto this one, so a half done step can be tried again.
#[allow(clippy::too_many_arguments)]
fn step(
    title: String,
    failed: &'static str,
    folder: PathBuf,
    cx: &mut App,
    work: impl FnOnce(&Path, &Arc<Tracker>) -> anyhow::Result<Moved> + Send + 'static,
    undo: bool,
    pairs: Vec<(PathBuf, PathBuf)>,
    turn: Held,
) {
    // (`None` after the job: it failed before it moved anything)
    let out = Arc::new(Mutex::new(None::<Moved>));
    let filled = out.clone();
    let dir = folder.clone();
    crate::status_center::start_with(
        cx,
        title,
        move |t| {
            let moved = work(&dir, &t)?;
            let r = ended(&moved, failed);
            *filled.lock().unwrap() = Some(moved);
            r
        },
        Some(Box::new(move |_, cx| {
            let _turn = turn;
            let Some(Moved { done, stayed, .. }) = out.lock().unwrap().take() else {
                keep(undo, UndoOp::Gathered { folder, pairs });
                return;
            };
            if !stayed.is_empty() {
                keep(undo, UndoOp::Gathered { folder: folder.clone(), pairs: stayed });
            }
            if done.is_empty() {
                return;
            }
            let follow: Vec<(PathBuf, PathBuf)> = if undo { done.iter().map(|(a, b)| (b.clone(), a.clone())).collect() } else { done.clone() };
            keep(!undo, UndoOp::Gathered { folder, pairs: done });
            crate::tags::follow(cx, &follow);
        })),
    );
}

#[cfg(test)]
mod tests {
    // (not `use super::*`: the toolkit's glob brings an attribute named `test` that shadows the real one)
    use super::{Arc, PathBuf, Tracker, Transfer, UndoOp, gather_in, pop_next, regather, remove_new, split_made, stamp, ungather};
    use leaf_vfs::LocalFs;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rf-undo-more-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tracker() -> Arc<Tracker> {
        Arc::new(Tracker::new(Box::new(|_, _, _| {}), Arc::new(std::sync::atomic::AtomicBool::new(false))))
    }

    #[test]
    fn a_record_that_cannot_be_undone_leaves_the_older_one_for_the_next_time() {
        let rename = UndoOp::Renamed { from: "a".into(), to: "b".into() };
        let mut stack = vec![rename, UndoOp::Final { what: "Extract" }];
        let (top, older) = pop_next(&mut stack).unwrap();
        assert!(matches!(top, UndoOp::Final { what: "Extract" }));
        assert_eq!(older.as_deref(), Some("Rename"));
        assert!(matches!(pop_next(&mut stack), Some((UndoOp::Renamed { .. }, None))));
        assert!(pop_next(&mut stack).is_none());
    }

    #[test]
    fn new_folder_with_selection_is_one_step_and_goes_away_again() {
        let dir = temp("gather");
        let folder = dir.join("New folder");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("b.txt"), b"b").unwrap();
        std::fs::create_dir(&folder).unwrap();
        let pairs = vec![(dir.join("a.txt"), folder.join("a.txt")), (dir.join("sub"), folder.join("sub"))];
        for (from, to) in &pairs {
            std::fs::rename(from, to).unwrap();
        }
        let mut stack = vec![UndoOp::Created { path: folder.clone() }, UndoOp::Transferred { kind: Transfer::Move, pairs, marks: Default::default(), job: 0 }];
        gather_in(&mut stack, &folder);
        let [UndoOp::Gathered { folder: made, pairs }] = stack.as_slice() else { panic!("{stack:?}") };
        let undone = ungather(made, pairs, &tracker());
        assert!(undone.errors.is_empty() && undone.stayed.is_empty() && undone.done.len() == 2);
        assert!(dir.join("a.txt").is_file() && dir.join("sub").join("b.txt").is_file());
        assert!(!folder.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_half_undone_new_folder_keeps_what_stayed_and_what_the_user_put_in_it() {
        let dir = temp("half");
        let folder = dir.join("New folder");
        std::fs::create_dir(&folder).unwrap();
        let pairs = vec![(dir.join("a"), folder.join("a")), (dir.join("b"), folder.join("b"))];
        std::fs::write(folder.join("a"), b"a").unwrap();
        std::fs::write(folder.join("b"), b"b").unwrap();
        // something else has this name by now
        std::fs::write(dir.join("b"), b"new").unwrap();
        let undone = ungather(&folder, &pairs, &tracker());
        assert_eq!((undone.done.len(), undone.stayed.len()), (1, 1));
        assert!(folder.join("b").is_file() && dir.join("a").is_file());
        assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"new");
        // an empty folder the user made in it since is not removed, and neither is the folder around it
        std::fs::remove_file(dir.join("b")).unwrap();
        std::fs::create_dir(folder.join("mine")).unwrap();
        let undone = ungather(&folder, &undone.stayed, &tracker());
        assert_eq!((undone.done.len(), undone.errors.len()), (1, 1));
        assert!(folder.join("mine").is_dir() && dir.join("b").is_file());
        // redo puts the items back into the folder that was left
        let redone = regather(&folder, &pairs, &tracker()).unwrap();
        assert_eq!(redone.done.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_delete_that_left_nothing_behind_counts_as_done() {
        let dir = temp("gone");
        std::fs::write(dir.join("there"), b"x").unwrap();
        assert!(super::gone_for_good(false, &[dir.join("deleted")]));
        assert!(!super::gone_for_good(false, &[dir.join("there")]));
        assert!(super::gone_for_good(true, &[dir.join("there")]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_changed_since_it_was_made_is_not_taken_back() {
        let dir = temp("made");
        let (kept, touched) = (dir.join("kept"), dir.join("touched"));
        for d in [&kept, &touched] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("x"), b"x").unwrap();
        }
        let items = vec![(kept.clone(), stamp(&kept).unwrap()), (touched.clone(), stamp(&touched).unwrap()), (dir.join("gone"), 0)];
        std::fs::write(touched.join("new"), b"n").unwrap();
        assert_eq!(split_made(&items), (vec![kept], vec!["touched".to_string()]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_item_on_a_server_is_removed_only_while_empty() {
        let dir = temp("remote");
        std::fs::create_dir(dir.join("empty")).unwrap();
        std::fs::create_dir(dir.join("full")).unwrap();
        std::fs::write(dir.join("full").join("x"), b"x").unwrap();
        std::fs::write(dir.join("written"), b"x").unwrap();
        let at = |name: &str| LocalFs::address(&dir.join(name));
        remove_new(&LocalFs, &at("empty"), true).unwrap();
        assert!(remove_new(&LocalFs, &at("full"), true).is_err());
        assert!(remove_new(&LocalFs, &at("written"), false).is_err());
        assert!(!dir.join("empty").exists() && dir.join("full").join("x").exists() && dir.join("written").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
