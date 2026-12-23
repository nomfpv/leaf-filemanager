//! Undo (Ctrl+Z) and redo (Ctrl+Y) for operations done in leaf. The shell's own undo
//! stack is not scriptable, so we record what each operation did and run the inverse.

use crate::t;
use std::path::PathBuf;

use gpui_kit::*;
use parking_lot::Mutex;
use leaf_sys::fileops::Transfer;

#[derive(Debug, Clone)]
pub enum UndoOp {
    Renamed { from: PathBuf, to: PathBuf },
    /// One bulk rename: (original path, new path) of every item that got its new name. Undone
    /// and redone as one batch through the same safe order (swaps included).
    BulkRenamed { pairs: Vec<(PathBuf, PathBuf)> },
    Created { path: PathBuf },
    /// (source, result) pairs reported by the shell.
    Transferred { kind: Transfer, pairs: Vec<(PathBuf, PathBuf)> },
    /// (original path, path inside the Recycle Bin)
    Recycled { pairs: Vec<(PathBuf, PathBuf)> },
    /// Items restored from the Recycle Bin page, at their original paths. Undo deletes them to the bin again: the same bin, but as a
    /// new deletion (its date is the undo's; Windows gives it a new `$R` name), which its undo label says. Redo restores the
    /// newest bin item of each path.
    Restored { paths: Vec<PathBuf> },
    /// "Flatten folder" on `dir`.
    Flattened { dir: PathBuf, rec: crate::ops::Flattened },
    /// One run of the folder organizer (all its moves, renames and recycled files).
    Organized { rec: crate::organizer::Record },
    /// Items deleted on a server into leaf's trash there (B7): `home` is the login folder the trash is in.
    RemoteTrashed { home: rf_core::vpath::VPath, items: Vec<leaf_remote::trash::Trashed> },
    /// A revert of the Review page: `path`'s previous version is in the Trash at `bin`, and `wrote` is what the revert left at
    /// `path` (`None`: nothing, the file was only removed). Undo puts the previous version back only while the file is still
    /// that, moving it to the Trash first. Not redone (revert again instead).
    Reverted { path: PathBuf, bin: PathBuf, wrote: Option<leaf_dev::review::Stamp> },
    /// "Remove metadata" with "Replace the originals": each item is a cleaned file at `path` (what `wrote` stamps) whose original
    /// is in the Trash at `bin`. One undo puts every original back, moving each cleaned file to the Trash first, only while it is
    /// still the file the run wrote; the ones that changed since stay as they are and are said.
    Scrubbed { items: Vec<(PathBuf, PathBuf, Option<leaf_dev::review::Stamp>)> },
    /// An operation an agent asked for through leaf-mcp (plan F9): undoable like any other, named with the agent in the undo
    /// list, and Ctrl+Z asks before undoing it.
    ByAgent { agent: String, op: Box<UndoOp> },
    /// Something done that cannot be taken back (a change inside an archive, a paste from another PC, a move on a server):
    /// Ctrl+Z says so and leaves what is older alone.
    Final { what: &'static str },
    /// "New folder with selection": the items moved into the folder made for them, as (old, new).
    Gathered { folder: PathBuf, pairs: Vec<(PathBuf, PathBuf)> },
    /// What an extraction, a compression or a shortcut command made, each with its [`more::stamp`]. Undo moves to the Trash what is
    /// still as it was made. Not redone.
    Made { what: &'static str, items: Vec<(PathBuf, u64)> },
    /// A rename on a server.
    RemoteRenamed { from: rf_core::vpath::VPath, to: rf_core::vpath::VPath },
    /// A new, empty folder or file on a server: undo removes it while it is still empty.
    RemoteCreated { path: rf_core::vpath::VPath, folder: bool },
}

/// The records of what cannot be undone, of leaf's own creations and of server items.
pub(crate) mod more;

static STACK: Mutex<Vec<UndoOp>> = Mutex::new(Vec::new());
static REDO: Mutex<Vec<UndoOp>> = Mutex::new(Vec::new());
const MAX: usize = 50;

/// Records a new user operation (a new operation drops whatever could be redone).
pub fn push(op: UndoOp) {
    REDO.lock().clear();
    let mut s = STACK.lock();
    s.push(op);
    if s.len() > MAX {
        s.remove(0);
    }
}

/// Records an operation an agent asked for (see [`UndoOp::ByAgent`]).
pub fn push_by_agent(agent: &str, op: UndoOp) {
    push(UndoOp::ByAgent { agent: agent.to_string(), op: Box::new(op) });
}

/// A short name for what an operation did, for a menu entry that says what it would undo ("Geri al: Silme").
fn label(op: &UndoOp) -> &'static str {
    match op {
        UndoOp::Renamed { .. } => t!("Rename"),
        UndoOp::BulkRenamed { .. } => t!("Bulk rename"),
        UndoOp::Created { .. } => t!("Create"),
        UndoOp::Transferred { kind: Transfer::Copy, .. } => t!("Copy"),
        UndoOp::Transferred { kind: Transfer::Move, .. } => t!("Move"),
        UndoOp::Recycled { .. } => t!("Delete"),
        // (undoing it is a new deletion, not the old bin entry back: the label says so)
        UndoOp::Restored { .. } => t!("Restore (back to the bin as a new deletion)"),
        UndoOp::Flattened { .. } => t!("Flatten folder"),
        UndoOp::Organized { .. } => t!("Organize"),
        UndoOp::RemoteTrashed { .. } => t!("Delete"),
        UndoOp::Reverted { .. } => t!("Revert"),
        UndoOp::Scrubbed { .. } => t!("Remove metadata"),
        UndoOp::ByAgent { op, .. } => label(op),
        UndoOp::Final { what } | UndoOp::Made { what, .. } => what,
        UndoOp::Gathered { .. } => t!("New folder with selection"),
        UndoOp::RemoteRenamed { .. } => t!("Rename"),
        UndoOp::RemoteCreated { .. } => t!("Create"),
    }
}

/// [`label`], with the agent's name for an agent's operation.
fn named(op: &UndoOp) -> String {
    match op {
        UndoOp::ByAgent { agent, op } => format!("{} ({})", label(op), t!("by {agent}").replace("{agent}", agent)),
        // (on a server: which item and where, as it cannot be seen from the folder at hand)
        UndoOp::RemoteRenamed { from, to } => on_server(format!("{} {} → {}", label(op), from.name(), to.name()), from.host()),
        UndoOp::RemoteCreated { path, .. } => on_server(format!("{} {}", label(op), path.name()), path.host()),
        UndoOp::RemoteTrashed { home, .. } => on_server(label(op).to_string(), home.host()),
        other => label(other).to_string(),
    }
}

fn on_server(what: String, host: &str) -> String {
    t!("{what} on {host}").replace("{what}", &what).replace("{host}", host)
}

/// What Ctrl+Z would undo now and what Ctrl+Y would redo (`None`: nothing).
pub fn next_labels() -> (Option<String>, Option<String>) {
    (STACK.lock().last().map(named), REDO.lock().last().map(named))
}

/// Reverses the most recent operation (in the background, through the Status Center).
pub fn undo(cx: &mut App) {
    let Some((op, older)) = more::pop_next(&mut STACK.lock()) else { return };
    match op {
        UndoOp::Final { what } => more::refuse(what, older, cx),
        // an agent's operation is never undone without a word: asked once, and put back on the stack when the answer is no
        // (deferred: Ctrl+Z comes from inside the window the question is asked in)
        UndoOp::ByAgent { agent, op } => cx.defer(move |cx| {
            let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
                STACK.lock().push(UndoOp::ByAgent { agent, op });
                return;
            };
            let question = t!("Undo what {agent} did: {what}?").replace("{agent}", &agent).replace("{what}", label(&op));
            let asked = window.update(cx, |_, window, cx| crate::prompt::ask(t!("Undo an agent's change"), question, window, cx));
            let Ok(rx) = asked else {
                STACK.lock().push(UndoOp::ByAgent { agent, op });
                return;
            };
            cx.spawn(async move |cx| {
                if rx.await.unwrap_or(false) {
                    cx.update(|cx| undo_op(*op, cx));
                } else {
                    STACK.lock().push(UndoOp::ByAgent { agent, op });
                }
            })
            .detach();
        }),
        op => undo_op(op, cx),
    }
}

/// Whether the most recent operation is a copy, move or recycle that made `path` (a copy or
/// move's new item, or the item's place in the Recycle Bin). The cards that offer "Geri al" ask
/// this: the button undoes the top of the stack, so it must be their own operation's record.
pub fn last_made(path: &std::path::Path) -> bool {
    top_made(&STACK.lock(), path)
}

fn top_made(stack: &[UndoOp], path: &std::path::Path) -> bool {
    let top = match stack.last() {
        Some(UndoOp::ByAgent { op, .. }) => Some(&**op),
        other => other,
    };
    match top {
        Some(UndoOp::Transferred { pairs, .. } | UndoOp::Recycled { pairs }) => pairs.iter().any(|(_, made)| made == path),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    // (not `use super::*`: the toolkit's glob brings an attribute named `test` that shadows the real one)
    use super::{PathBuf, Transfer, UndoOp, top_made};

    #[test]
    fn the_undo_button_of_a_card_needs_its_own_record_on_top_of_the_stack() {
        let made = PathBuf::from(r"C:\rf-test-card\made.bin");
        let copy = UndoOp::Transferred { kind: Transfer::Copy, pairs: vec![(PathBuf::from(r"C:\rf-test-card\src.bin"), made.clone())] };
        let bin = UndoOp::Recycled { pairs: vec![(PathBuf::from(r"C:\rf-test-card\gone.bin"), PathBuf::from(r"C:\$Recycle.Bin\S-1\$R123.bin"))] };
        assert!(!top_made(&[], &made), "an empty stack");
        assert!(top_made(&[copy.clone()], &made));
        assert!(!top_made(&[copy.clone()], std::path::Path::new(r"C:\rf-test-card\src.bin")), "the source is not what the copy made");
        assert!(top_made(std::slice::from_ref(&bin), std::path::Path::new(r"C:\$Recycle.Bin\S-1\$R123.bin")));
        // a newer operation on top: the button would undo that one instead
        assert!(!top_made(&[copy.clone(), UndoOp::Created { path: PathBuf::from(r"C:\rf-test-card\other") }], &made));
        assert!(top_made(&[bin, copy], &made));
    }

    /// Undo of a move: a removed source folder is made again, and only what left the destination counts as taken back.
    #[test]
    fn undo_of_a_move_recreates_folders_and_keeps_what_stayed() {
        let dir = std::env::temp_dir().join(format!("rf-undo-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        super::recreate_dirs(&[dir.join("gone").join("deeper")].into_iter().collect()).unwrap();
        assert!(dir.join("gone").join("deeper").is_dir());
        std::fs::write(dir.join("still"), b"x").unwrap();
        assert!(super::recreate_dirs(&[dir.join("still").join("x")].into_iter().collect()).is_err());
        let (stayed, back) = super::split_undone(vec![(dir.join("a"), dir.join("still")), (dir.join("b"), dir.join("left"))]);
        assert_eq!((stayed.len(), back.len()), (1, 1));
        assert_eq!(stayed[0].1, dir.join("still"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_of_a_move_keeps_names_ending_in_a_dot() {
        let dir = std::env::temp_dir().join(format!("rf-undo-dot-{}", std::process::id()));
        let real = |p: &std::path::Path| leaf_sys::fileops::verbatim(p);
        std::fs::create_dir_all(&dir).unwrap();
        super::recreate_dirs(&[dir.join("proj.")].into_iter().collect()).unwrap();
        assert!(real(&dir.join("proj.")).is_dir() && !dir.join("proj").exists());
        std::fs::write(dir.join("a"), b"sibling").unwrap();
        let (stayed, back) = super::split_undone(vec![(dir.join("x"), dir.join("a."))]);
        assert_eq!((stayed.len(), back.len()), (0, 1));
        let _ = std::fs::remove_dir_all(real(&dir));
    }

    /// Redo of a restore takes, for each path, the newest bin item that came from exactly there (the undo deleted it again: that is
    /// the newest), and nothing for a path the bin does not hold.
    #[test]
    fn redo_of_a_restore_takes_the_newest_bin_item_of_each_path() {
        let item = |loc: &str, name: &str, ms: i64, key: &str| leaf_sys::recycle::RecycleItem {
            name: name.into(),
            original_location: loc.into(),
            deleted_ms: ms,
            size: 1,
            parsing_path: key.into(),
            is_dir: false,
        };
        let dir = std::env::temp_dir().join("rf-undo-restore");
        let loc = dir.to_string_lossy().into_owned();
        let bin = vec![item(&loc, "a.txt", 10, "old"), item(&loc, "a.txt", 20, "new"), item(&loc, "b.txt", 5, "b"), item("elsewhere", "a.txt", 99, "other")];
        let got = super::newest_in_bin(bin, &[dir.join("a.txt"), dir.join("missing.txt")]);
        assert_eq!(got.iter().map(|i| i.parsing_path.as_str()).collect::<Vec<_>>(), ["new"]);
    }
}

/// Takes one folder organizer run off the undo stack (the "Geri al" button of its Status Center row
/// undoes it itself) and keeps it for Ctrl+Y. False when it is not on the stack: it ran by itself, or
/// 50 newer operations have pushed it off, or it was undone already.
pub fn forget_organized(token: u64) -> bool {
    // (one lock for the search and the removal: a push from another thread cannot slip in between)
    let op = {
        let mut s = STACK.lock();
        let at = s.iter().rposition(|op| matches!(op, UndoOp::Organized { rec } if rec.token == token));
        at.map(|i| s.remove(i))
    };
    match op {
        Some(op) => {
            REDO.lock().push(op);
            true
        }
        None => false,
    }
}

/// Changes the record of one folder organizer run where it waits now, on the Ctrl+Z or the Ctrl+Y
/// stack (an undo learns what it put back, a redo where the files went this time), so the next
/// undo or redo works on what really happened. Nothing when the run is on neither.
pub fn update_organized(token: u64, change: impl FnOnce(&mut crate::organizer::Record)) {
    for stack in [&STACK, &REDO] {
        let mut s = stack.lock();
        if let Some(UndoOp::Organized { rec }) = s.iter_mut().rev().find(|op| matches!(op, UndoOp::Organized { rec } if rec.token == token)) {
            change(rec);
            return;
        }
    }
}

fn undo_op(op: UndoOp, cx: &mut App) {
    let op = match op {
        UndoOp::ByAgent { op, .. } => *op,
        op => op,
    };
    let Some(op) = more::undo(op, cx) else { return };
    // creating an item can't be replayed (its contents may have changed), everything else can
    // (a move and a restore from the bin record for Redo what they really took back, when they are done)
    let later = matches!(op, UndoOp::Recycled { .. } | UndoOp::Transferred { kind: Transfer::Move, .. });
    if !later && !matches!(op, UndoOp::Created { .. } | UndoOp::Reverted { .. } | UndoOp::Scrubbed { .. }) {
        REDO.lock().push(op.clone());
    }
    match op {
        // (unwrapped before: an agent's record holds the operation itself; the redo stack gets the bare operation)
        UndoOp::ByAgent { .. } => {}
        UndoOp::Renamed { from, to } => {
            let name = from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            crate::status_center::start_with(cx, format!("{} {name}", t!("Undoing rename →")), {
                let to = to.clone();
                move |_| leaf_sys::fileops::rename(&to, &name)
            }, Some(Box::new(move |ok, cx| {
                if ok {
                    crate::tags::follow(cx, &[(to, from)]);
                }
            })));
        }
        UndoOp::BulkRenamed { pairs } => {
            let back: Vec<(PathBuf, PathBuf)> = pairs.iter().map(|(a, b)| (b.clone(), a.clone())).collect();
            run_bulk(cx, format!("{} {}", t!("Undoing bulk rename:"), crate::i18n::items(back.len())), back);
        }
        UndoOp::Created { path } => crate::status_center::delete_ex(cx, vec![path], false, false),
        UndoOp::Transferred { kind: Transfer::Copy, pairs } => {
            crate::status_center::delete_ex(cx, pairs.into_iter().map(|(_, dst)| dst).collect(), false, false)
        }
        UndoOp::Transferred { kind: Transfer::Move, pairs } => undo_move(pairs, cx),
        UndoOp::Recycled { pairs } => {
            let n = pairs.len();
            crate::status_center::start(cx, format!("{} {}", t!("Restoring from Trash:"), crate::i18n::items(n)), move |_| {
                let wanted: Vec<String> = pairs.iter().map(|(_, bin)| bin.to_string_lossy().into_owned()).collect();
                let items: Vec<_> = leaf_sys::recycle::list()?
                    .into_iter()
                    .filter(|it| wanted.iter().any(|w| leaf_sys::recycle::same_key(w, &it.parsing_path)))
                    .collect();
                anyhow::ensure!(!items.is_empty(), t!("items were not found in the Trash"));
                let (back, r) = leaf_sys::recycle::restore_reporting(&items);
                // Redo deletes only what came back (never the item that held a restored one's name)
                let done: Vec<(PathBuf, PathBuf)> = pairs
                    .into_iter()
                    .filter(|(_, bin)| {
                        let key = bin.to_string_lossy();
                        items.iter().any(|it| leaf_sys::recycle::same_key(&key, &it.parsing_path) && back.contains(&std::path::Path::new(&it.original_location).join(&it.name)))
                    })
                    .collect();
                if !done.is_empty() {
                    REDO.lock().push(UndoOp::Recycled { pairs: done });
                }
                r?;
                Ok(true)
            });
        }
        // (the delete job of the list: the same bin, the same question when a drive has none; not recorded again)
        UndoOp::Restored { paths } => crate::status_center::delete_ex(cx, paths, false, false),
        UndoOp::Flattened { dir, rec } => {
            let name = rf_core::history::display_name(&dir);
            let back: Vec<(PathBuf, PathBuf)> = rec.moves.iter().rev().map(|(old, new)| (new.clone(), old.clone())).collect();
            let done = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let done_out = done.clone();
            crate::status_center::start_with(cx, format!("{} {name}", t!("Undoing: flatten →")), move |_| {
                let r = crate::ops::unflatten(&rec);
                *done_out.lock().unwrap() = crate::tags::settled(back);
                r
            }, Some(Box::new(move |_, cx| crate::tags::follow(cx, &std::mem::take(&mut *done.lock().unwrap())))));
        }
        UndoOp::Organized { rec } => crate::organizer::undo_run(rec, None, cx),
        UndoOp::RemoteTrashed { home, items } => crate::remote::undo_trashed(home, items, cx),
        UndoOp::Reverted { path, bin, wrote } => {
            let name = rf_core::history::display_name(&path);
            crate::status_center::start(cx, format!("{} {name}", t!("Undoing revert:")), move |t| {
                undo_replaced(&path, &bin, wrote, t)?;
                Ok(true)
            });
        }
        UndoOp::Scrubbed { items } => {
            crate::status_center::start(cx, format!("{} {}", t!("Undoing: remove metadata"), crate::i18n::items(items.len())), move |t| {
                let mut failed = Vec::new();
                for (path, bin, wrote) in &items {
                    if t.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        return Ok(false);
                    }
                    if let Err(e) = undo_replaced(path, bin, *wrote, t.clone()) {
                        failed.push(format!("{}: {e}", rf_core::history::display_name(path)));
                    }
                }
                anyhow::ensure!(failed.is_empty(), "{}", failed.join("; "));
                Ok(true)
            });
        }
        // (taken by `more::undo` above)
        UndoOp::Final { .. } | UndoOp::Gathered { .. } | UndoOp::Made { .. } | UndoOp::RemoteRenamed { .. } | UndoOp::RemoteCreated { .. } => {}
    }
}

/// Moves everything of a move back, grouped by original folder; folders the move emptied and removed are made again first. What
/// could not go back stays on the undo stack for another try, what did can be redone.
fn undo_move(pairs: Vec<(PathBuf, PathBuf)>, cx: &mut App) {
    let dirs: std::collections::BTreeSet<PathBuf> = pairs.iter().filter_map(|(src, _)| src.parent().map(Into::into)).collect();
    let title = format!("{} {}", t!("Undoing move:"), crate::i18n::items(pairs.len()));
    crate::status_center::start_with(cx, title, move |_| {
        recreate_dirs(&dirs)?;
        Ok(true)
    }, Some(Box::new(move |ok, cx| {
        if !ok {
            STACK.lock().push(UndoOp::Transferred { kind: Transfer::Move, pairs });
            return;
        }
        let mut groups: std::collections::BTreeMap<PathBuf, Vec<(PathBuf, PathBuf)>> = Default::default();
        for (src, dst) in pairs {
            if let Some(parent) = src.parent() {
                groups.entry(parent.to_path_buf()).or_default().push((src, dst));
            }
        }
        // (groups still running, what stayed, what went back)
        let state = std::sync::Arc::new(Mutex::new((groups.len(), Vec::new(), Vec::new())));
        for (dir, group) in groups {
            let items = group.iter().map(|(_, dst)| dst.clone()).collect();
            let state = state.clone();
            crate::status_center::transfer_replay(cx, Transfer::Move, items, dir, move |_| {
                let mut s = state.lock();
                let (stayed, back) = split_undone(group);
                s.1.extend(stayed);
                s.2.extend(back);
                s.0 -= 1;
                if s.0 > 0 {
                    return;
                }
                let (stayed, back) = (std::mem::take(&mut s.1), std::mem::take(&mut s.2));
                if !stayed.is_empty() {
                    STACK.lock().push(UndoOp::Transferred { kind: Transfer::Move, pairs: stayed });
                }
                if !back.is_empty() {
                    REDO.lock().push(UndoOp::Transferred { kind: Transfer::Move, pairs: back });
                }
            });
        }
    })));
}

fn recreate_dirs(dirs: &std::collections::BTreeSet<PathBuf>) -> anyhow::Result<()> {
    for d in dirs {
        std::fs::create_dir_all(leaf_sys::fileops::verbatim(d)).map_err(|e| anyhow::anyhow!("{}: {}: {e}", t!("The original folder could not be made again"), d.display()))?;
    }
    Ok(())
}

/// The pairs of an undone move whose item is still at the destination, and those whose item left it.
#[allow(clippy::type_complexity)]
fn split_undone(pairs: Vec<(PathBuf, PathBuf)>) -> (Vec<(PathBuf, PathBuf)>, Vec<(PathBuf, PathBuf)>) {
    // (verbatim: "a." must not be judged by "a" beside it)
    pairs.into_iter().partition(|(_, dst)| std::fs::symlink_metadata(leaf_sys::fileops::verbatim(dst)).is_ok())
}

/// Puts the previous version of `path` (in the Trash at `bin`) back: only while `path` is still what was written (`wrote`), that
/// file going to the Trash first, never overwritten.
fn undo_replaced(path: &std::path::Path, bin: &std::path::Path, wrote: Option<leaf_dev::review::Stamp>, t: std::sync::Arc<leaf_sys::fileops::Tracker>) -> anyhow::Result<()> {
    let now = leaf_dev::review::Stamp::of_file(path);
    let there = path.symlink_metadata().is_ok();
    anyhow::ensure!(now == wrote && (there == wrote.is_some()), t!("The file changed after the revert; nothing was undone. Its previous version is still in the Trash."));
    if there {
        // what the revert wrote goes to the Trash too, never overwritten
        let moved = leaf_sys::fileops::delete_tracked(std::slice::from_ref(&path.to_path_buf()), false, t)?;
        anyhow::ensure!(moved && path.symlink_metadata().is_err(), t!("The file could not be moved to the Trash; nothing was undone"));
    }
    let key = bin.to_string_lossy().into_owned();
    let items: Vec<_> = leaf_sys::recycle::list()?.into_iter().filter(|it| leaf_sys::recycle::same_key(&key, &it.parsing_path)).collect();
    anyhow::ensure!(!items.is_empty(), t!("items were not found in the Trash"));
    leaf_sys::recycle::restore(&items)?;
    Ok(())
}

/// The bin item of each of `paths` (original folder + name), the newest when the bin holds several from the same place.
fn newest_in_bin(bin: Vec<leaf_sys::recycle::RecycleItem>, paths: &[PathBuf]) -> Vec<leaf_sys::recycle::RecycleItem> {
    let mut out: Vec<leaf_sys::recycle::RecycleItem> = Vec::new();
    for p in paths {
        let best = bin
            .iter()
            .filter(|it| std::path::Path::new(&it.original_location).join(&it.name) == *p)
            .max_by_key(|it| it.deleted_ms);
        if let Some(it) = best {
            out.push(it.clone());
        }
    }
    out
}

/// Renames (old, new) pairs as one batch in the Status Center (undo / redo of a bulk rename);
/// the tags follow what was done, what could not be done is the job's error.
fn run_bulk(cx: &mut App, title: String, pairs: Vec<(PathBuf, PathBuf)>) {
    let done = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let done_out = done.clone();
    crate::status_center::start_with(cx, title, move |_| {
        let out = crate::rename_exec::run_pairs(&pairs, crate::rename_exec::journal_dir().as_deref(), &mut crate::rename_exec::native_rename);
        *done_out.lock().unwrap() = out.done;
        if out.failed.is_empty() {
            Ok(true)
        } else {
            let lines: Vec<String> = out.failed.iter().take(8).map(|f| f.line()).collect();
            anyhow::bail!("{} {}: {}", crate::i18n::items(out.failed.len()), t!("could not be renamed"), lines.join("; "))
        }
    }, Some(Box::new(move |_, cx| crate::tags::follow(cx, &std::mem::take(&mut *done.lock().unwrap())))));
}

/// Repeats the last undone operation.
pub fn redo(cx: &mut App) {
    let Some(op) = REDO.lock().pop() else { return };
    // it becomes undoable again (a restore from the bin: with what it really puts back, when it is done)
    if !matches!(op, UndoOp::Restored { .. }) {
        STACK.lock().push(op.clone());
    }
    match op {
        // (unwrapped before: an agent's record holds the operation itself; the redo stack gets the bare operation)
        UndoOp::ByAgent { .. } => {}
        UndoOp::Renamed { from, to } => {
            let name = to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            crate::status_center::start_with(cx, format!("{} {name}", t!("Redoing: rename →")), {
                let from = from.clone();
                move |_| leaf_sys::fileops::rename(&from, &name)
            }, Some(Box::new(move |ok, cx| {
                if ok {
                    crate::tags::follow(cx, &[(from, to)]);
                }
            })));
        }
        UndoOp::BulkRenamed { pairs } => run_bulk(cx, format!("{} {}", t!("Redoing bulk rename:"), crate::i18n::items(pairs.len())), pairs),
        UndoOp::Created { .. } => {}
        UndoOp::Transferred { kind, pairs } => {
            let mut groups: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
            for (src, dst) in pairs {
                if let Some(parent) = dst.parent() {
                    groups.entry(parent.to_path_buf()).or_default().push(src);
                }
            }
            for (dir, items) in groups {
                crate::status_center::transfer_ex(cx, kind, items, dir, false);
            }
        }
        UndoOp::Recycled { pairs } => {
            crate::status_center::delete_ex(cx, pairs.into_iter().map(|(orig, _)| orig).collect(), false, false)
        }
        UndoOp::Restored { paths } => {
            let n = paths.len();
            crate::status_center::start(cx, format!("{} {}", t!("Restoring from Trash:"), crate::i18n::items(n)), move |_| {
                let items = newest_in_bin(leaf_sys::recycle::list()?, &paths);
                anyhow::ensure!(!items.is_empty(), t!("items were not found in the Trash"));
                let (back, r) = leaf_sys::recycle::restore_reporting(&items);
                if !back.is_empty() {
                    STACK.lock().push(UndoOp::Restored { paths: back });
                }
                r?;
                Ok(true)
            });
        }
        UndoOp::Flattened { dir, rec } => {
            let name = rf_core::history::display_name(&dir);
            let again: Vec<(PathBuf, PathBuf)> = rec.moves.clone();
            let done = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let done_out = done.clone();
            crate::status_center::start_with(cx, format!("{} {name}", t!("Redoing: flatten →")), move |_| {
                let r = crate::ops::reflatten(&rec);
                *done_out.lock().unwrap() = crate::tags::settled(again);
                r
            }, Some(Box::new(move |_, cx| crate::tags::follow(cx, &std::mem::take(&mut *done.lock().unwrap())))));
        }
        UndoOp::Organized { rec } => crate::organizer::redo_run(rec, cx),
        UndoOp::RemoteTrashed { home, items } => crate::remote::redo_trashed(home, items, cx),
        UndoOp::Reverted { .. } | UndoOp::Scrubbed { .. } => {}
        UndoOp::Gathered { folder, pairs } => more::redo_gathered(folder, pairs, cx),
        UndoOp::RemoteRenamed { from, to } => more::rename_remote(from, to, cx),
        // (never on the redo stack)
        UndoOp::Final { .. } | UndoOp::Made { .. } | UndoOp::RemoteCreated { .. } => {}
    }
}
