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
    /// (source, result) pairs reported by the shell. `marks`: what the items were like when this was recorded, the results on
    /// the Ctrl+Z stack, the sources on the Ctrl+Y one (see [`replay`]). Made with [`transferred`]. `job`: the running job
    /// that may still add to this record (see [`push_moved`]), 0 for none.
    Transferred { kind: Transfer, pairs: Vec<(PathBuf, PathBuf)>, marks: replay::Marks, job: u64 },
    /// (original path, path inside the Recycle Bin), with `marks` of the items in the bin (on the Ctrl+Y stack: of the restored
    /// ones). Made with [`recycled`].
    Recycled { pairs: Vec<(PathBuf, PathBuf)>, marks: replay::Marks },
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
/// What undo and redo do to files.
mod replay;
pub use replay::{recycled, transferred};

static STACK: Mutex<Vec<UndoOp>> = Mutex::new(Vec::new());
static REDO: Mutex<Vec<UndoOp>> = Mutex::new(Vec::new());
const MAX: usize = 50;

/// The undo or redo that is running: how many newer operations were recorded since it began.
/// (Locked after `STACK`, never before it.)
static RUNNING: Mutex<Option<usize>> = Mutex::new(None);

/// Held by everything an undo or redo still has to do; the next one can start when the last holder drops it.
pub(crate) struct Turn(());
pub(crate) type Held = std::sync::Arc<Turn>;

impl Drop for Turn {
    fn drop(&mut self) {
        *RUNNING.lock() = None;
    }
}

/// One undo or redo at a time: two side by side lose what the first has not brought back yet. `None` while one runs.
fn take_turn() -> Option<Held> {
    let mut running = RUNNING.lock();
    if running.is_some() {
        return None;
    }
    *running = Some(0);
    Some(std::sync::Arc::new(Turn(())))
}

fn busy(cx: &mut App) {
    let why = t!("The last undo or redo is still running. Try again when it is done.");
    crate::status_center::start(cx, t!("Undo").to_string(), move |_| Err(anyhow::anyhow!(why)));
}

/// Records a new user operation (a new operation drops whatever could be redone).
pub fn push(op: UndoOp) {
    replay::note(&op);
    REDO.lock().clear();
    let mut s = STACK.lock();
    if let Some(newer) = RUNNING.lock().as_mut() {
        *newer += 1;
    }
    s.push(op);
    if s.len() > MAX {
        s.remove(0);
    }
}

/// Puts a record on the Ctrl+Z stack (`undo`) or the Ctrl+Y one without touching the other: a step that is being undone or
/// redone, not a new operation.
fn keep(undo: bool, op: UndoOp) {
    let mut s = STACK.lock();
    let newer = RUNNING.lock().unwrap_or(0);
    put_back(&mut s, &mut REDO.lock(), newer, undo, op);
}

/// A step that ends after `newer` operations were recorded is older than them: it goes below them, and nothing of it onto
/// Redo, which the newer operation emptied.
fn put_back(undo_list: &mut Vec<UndoOp>, redo_list: &mut Vec<UndoOp>, newer: usize, undo: bool, op: UndoOp) {
    if undo {
        let at = undo_list.len() - newer.min(undo_list.len());
        undo_list.insert(at, op);
    } else if newer == 0 {
        redo_list.push(op);
    }
}

/// [`keep`] for the steps that run outside this module (the server's trash).
pub(crate) fn keep_step(undo: bool, op: UndoOp) {
    keep(undo, op);
}

/// Records what a resumed job did. A second resume reports the first one's items again: that older record goes.
pub fn push_resumed(op: UndoOp) {
    REDO.lock().clear();
    let mut s = STACK.lock();
    if let Some(newer) = RUNNING.lock().as_mut() {
        *newer += 1;
    }
    add_resumed(&mut s, op);
}

fn add_resumed(stack: &mut Vec<UndoOp>, op: UndoOp) {
    if let UndoOp::Transferred { kind, pairs, .. } = &op {
        stack.retain(|o| !matches!(o, UndoOp::Transferred { kind: k, pairs: old, .. } if k == kind && old.iter().all(|p| pairs.contains(p))));
    }
    stack.push(op);
}

/// A number for a job whose record may grow later.
pub fn next_job() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// `op` as the record of job `number`.
pub fn of_job(mut op: UndoOp, number: u64) -> UndoOp {
    if let UndoOp::Transferred { job, .. } = &mut op {
        *job = number;
    }
    op
}

/// Records originals a second try removed from the finished move `job`: part of that move's own step when it is still the
/// newest one, else a step of its own.
pub fn push_moved(job: u64, more: Vec<(PathBuf, PathBuf)>) {
    let op = of_job(transferred(Transfer::Move, more), job);
    let merged = merge_moved(&mut STACK.lock(), &op);
    if !merged {
        push(op);
    }
}

fn merge_moved(stack: &mut [UndoOp], more: &UndoOp) -> bool {
    let UndoOp::Transferred { pairs: new, marks: new_marks, job: of, .. } = more else { return false };
    match stack.last_mut() {
        Some(UndoOp::Transferred { kind: Transfer::Move, pairs, marks, job }) if job == of => {
            pairs.extend_from_slice(new);
            marks.extend(new_marks.clone());
            true
        }
        _ => false,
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
    let Some(turn) = take_turn() else { return busy(cx) };
    let Some((op, older)) = more::pop_next(&mut STACK.lock()) else { return };
    match op {
        UndoOp::Final { what } => more::refuse(what, older, cx),
        // an agent's operation is never undone without a word: asked once, and put back on the stack when the answer is no
        // (deferred: Ctrl+Z comes from inside the window the question is asked in)
        UndoOp::ByAgent { agent, op } => cx.defer(move |cx| {
            let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
                keep(true, UndoOp::ByAgent { agent, op });
                return;
            };
            let question = t!("Undo what {agent} did: {what}?").replace("{agent}", &agent).replace("{what}", label(&op));
            let asked = window.update(cx, |_, window, cx| crate::prompt::ask(t!("Undo an agent's change"), question, window, cx));
            let Ok(rx) = asked else {
                keep(true, UndoOp::ByAgent { agent, op });
                return;
            };
            cx.spawn(async move |cx| {
                if rx.await.unwrap_or(false) {
                    cx.update(|cx| undo_op(*op, turn, cx));
                } else {
                    keep(true, UndoOp::ByAgent { agent, op });
                    drop(turn);
                }
            })
            .detach();
        }),
        op => undo_op(op, turn, cx),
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
        Some(UndoOp::Transferred { pairs, .. } | UndoOp::Recycled { pairs, .. }) => pairs.iter().any(|(_, made)| made == path),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    // (not `use super::*`: the toolkit's glob brings an attribute named `test` that shadows the real one)
    use super::{PathBuf, Transfer, UndoOp, add_resumed, merge_moved, of_job, put_back, take_turn, top_made};

    /// What a step that ends late records is older than what was done meanwhile.
    #[test]
    fn a_late_record_goes_below_the_newer_step_and_not_onto_redo() {
        let made = |n: &str| UndoOp::Created { path: PathBuf::from(n) };
        let (mut undo_list, mut redo_list) = (vec![made("old"), made("newer")], Vec::new());
        put_back(&mut undo_list, &mut redo_list, 1, true, made("late"));
        put_back(&mut undo_list, &mut redo_list, 1, false, made("done"));
        assert!(redo_list.is_empty());
        let names: Vec<_> = undo_list.iter().map(|o| if let UndoOp::Created { path } = o { path.clone() } else { PathBuf::new() }).collect();
        assert_eq!(names, ["old", "late", "newer"].map(PathBuf::from));
        put_back(&mut undo_list, &mut redo_list, 0, false, made("done"));
        assert_eq!(redo_list.len(), 1);
        // and only one step runs at a time
        let first = take_turn().unwrap();
        let held = first.clone();
        drop(first);
        assert!(take_turn().is_none());
        drop(held);
        assert!(take_turn().is_some());
    }

    /// A resumed job is a step of its own; resumed twice, the longer record replaces the first.
    #[test]
    fn a_resumed_job_is_the_newest_step_and_is_recorded_once() {
        let pair = |n: &str| (PathBuf::from("from").join(n), PathBuf::from("to").join(n));
        let moved = |pairs| UndoOp::Transferred { kind: Transfer::Move, pairs, marks: Default::default(), job: 0 };
        let mut stack = vec![UndoOp::Created { path: PathBuf::from("older") }];
        add_resumed(&mut stack, moved(vec![pair("a")]));
        add_resumed(&mut stack, moved(vec![pair("a"), pair("b")]));
        let [UndoOp::Created { .. }, UndoOp::Transferred { pairs, .. }] = stack.as_slice() else { panic!("{stack:?}") };
        assert_eq!(pairs.len(), 2);
    }

    #[test]
    fn the_undo_button_of_a_card_needs_its_own_record_on_top_of_the_stack() {
        let made = PathBuf::from(r"C:\rf-test-card\made.bin");
        let pairs = vec![(PathBuf::from(r"C:\rf-test-card\src.bin"), made.clone())];
        let copy = UndoOp::Transferred { kind: Transfer::Copy, pairs, marks: Default::default(), job: 0 };
        let pairs = vec![(PathBuf::from(r"C:\rf-test-card\gone.bin"), PathBuf::from(r"C:\$Recycle.Bin\S-1\$R123.bin"))];
        let bin = UndoOp::Recycled { pairs, marks: Default::default() };
        assert!(!top_made(&[], &made), "an empty stack");
        assert!(top_made(&[copy.clone()], &made));
        assert!(!top_made(&[copy.clone()], std::path::Path::new(r"C:\rf-test-card\src.bin")), "the source is not what the copy made");
        assert!(top_made(std::slice::from_ref(&bin), std::path::Path::new(r"C:\$Recycle.Bin\S-1\$R123.bin")));
        // a newer operation on top: the button would undo that one instead
        assert!(!top_made(&[copy.clone(), UndoOp::Created { path: PathBuf::from(r"C:\rf-test-card\other") }], &made));
        assert!(top_made(&[bin, copy], &made));
    }

    /// "Try again" adds to its own move's step, never to another move into the same folder.
    #[test]
    fn originals_removed_later_join_their_own_moves_step_only() {
        let pair = |n: &str| (PathBuf::from("from").join(n), PathBuf::from("to").join(n));
        let moved = |n: &str, job| of_job(UndoOp::Transferred { kind: Transfer::Move, pairs: vec![pair(n)], marks: Default::default(), job: 0 }, job);
        let mut stack = vec![moved("a", 1)];
        assert!(!merge_moved(&mut stack, &moved("b", 2)));
        assert!(merge_moved(&mut stack, &moved("c", 1)));
        let [UndoOp::Transferred { pairs, .. }] = stack.as_slice() else { panic!("{stack:?}") };
        assert_eq!(pairs, &[pair("a"), pair("c")]);
    }

    /// Another file at an old place is not one the step put back: a redo must not move it.
    #[test]
    fn a_half_undone_flatten_records_only_what_was_renamed() {
        let dir = std::env::temp_dir().join(format!("rf-undo-flatten-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let pair = |n: &str| (dir.join("sub").join(n), dir.join(n));
        let rec = crate::ops::Flattened { moves: vec![pair("a"), pair("b")], removed: Vec::new() };
        std::fs::write(dir.join("a"), b"a").unwrap();
        // "b" is gone from where the flatten put it, and an unrelated one has its old name
        std::fs::write(dir.join("sub").join("b"), b"other").unwrap();
        let mut did = Vec::new();
        assert!(crate::ops::unflatten(&rec, &mut did).is_err());
        let (went, left) = super::split_flatten(rec, &did, true);
        assert_eq!(went.moves, [pair("a")]);
        assert!(left.moves.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Undo of a move: a removed source folder is made again.
    #[test]
    fn undo_of_a_move_recreates_the_folders_it_removed() {
        let dir = std::env::temp_dir().join(format!("rf-undo-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        super::recreate_dirs(&[dir.join("gone").join("deeper")].into_iter().collect()).unwrap();
        assert!(dir.join("gone").join("deeper").is_dir());
        std::fs::write(dir.join("still"), b"x").unwrap();
        assert!(super::recreate_dirs(&[dir.join("still").join("x")].into_iter().collect()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_of_a_move_keeps_names_ending_in_a_dot() {
        let dir = std::env::temp_dir().join(format!("rf-undo-dot-{}", std::process::id()));
        let real = |p: &std::path::Path| leaf_sys::fileops::verbatim(p);
        std::fs::create_dir_all(&dir).unwrap();
        super::recreate_dirs(&[dir.join("proj.")].into_iter().collect()).unwrap();
        assert!(real(&dir.join("proj.")).is_dir() && !dir.join("proj").exists());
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

fn undo_op(op: UndoOp, turn: Held, cx: &mut App) {
    let op = match op {
        UndoOp::ByAgent { op, .. } => *op,
        op => op,
    };
    let Some(op) = more::undo(op, &turn, cx) else { return };
    // every step records for Redo what it really undid, when it is done; what failed stays here
    match op {
        // (unwrapped before: an agent's record holds the operation itself; the redo stack gets the bare operation)
        UndoOp::ByAgent { .. } => {}
        UndoOp::Renamed { from, to } => rename_step(true, from, to, turn, cx),
        UndoOp::BulkRenamed { pairs } => {
            let title = format!("{} {}", t!("Undoing bulk rename:"), crate::i18n::items(pairs.len()));
            run_bulk(cx, title, pairs, true, turn);
        }
        UndoOp::Created { path } => replay::remove_again(vec![path.clone()], replay::still_new, move |_| UndoOp::Created { path }, None, turn, cx),
        UndoOp::Transferred { kind: Transfer::Copy, pairs, marks, .. } => replay::uncopy(pairs, marks, turn, cx),
        UndoOp::Transferred { kind: Transfer::Move, pairs, marks, .. } => replay::move_step(true, pairs, marks, turn, cx),
        UndoOp::Recycled { pairs, marks } => replay::unrecycle(pairs, marks, turn, cx),
        // (the delete job of the list: the same bin, the same question when a drive has none)
        UndoOp::Restored { paths } => {
            replay::remove_again(paths, |_| true, |paths| UndoOp::Restored { paths }, Some(|paths| UndoOp::Restored { paths }), turn, cx)
        }
        UndoOp::Flattened { dir, rec } => flatten_step(true, dir, rec, turn, cx),
        UndoOp::Organized { rec } => {
            // (the run keeps its record up to date itself: what a redo touches is only what this undo put back)
            REDO.lock().push(UndoOp::Organized { rec: rec.clone() });
            crate::organizer::undo_run(rec, Some(Box::new(move |_, _| drop(turn))), cx);
        }
        UndoOp::RemoteTrashed { home, items } => crate::remote::undo_trashed(home, items, turn, cx),
        UndoOp::Reverted { path, bin, wrote } => {
            let name = rf_core::history::display_name(&path);
            crate::status_center::start(cx, format!("{} {name}", t!("Undoing revert:")), move |t| {
                let _turn = turn;
                let changed = !still_reverted(&path, wrote);
                let r = undo_replaced(&path, &bin, wrote, t);
                if r.is_err() && !changed {
                    if let Some(wrote) = retry_stamp(&path, wrote) {
                        keep(true, UndoOp::Reverted { path, bin, wrote });
                    }
                }
                r?;
                Ok(true)
            });
        }
        UndoOp::Scrubbed { items } => {
            crate::status_center::start(cx, format!("{} {}", t!("Undoing: remove metadata"), crate::i18n::items(items.len())), move |t| {
                let _turn = turn;
                let mut failed = Vec::new();
                let mut again = Vec::new();
                let mut cancelled = false;
                for (path, bin, wrote) in items {
                    cancelled |= t.cancel.load(std::sync::atomic::Ordering::Relaxed);
                    if cancelled {
                        again.push((path, bin, wrote));
                        continue;
                    }
                    let changed = !still_reverted(&path, wrote);
                    if let Err(e) = undo_replaced(&path, &bin, wrote, t.clone()) {
                        failed.push(format!("{}: {e}", rf_core::history::display_name(&path)));
                        if !changed {
                            if let Some(wrote) = retry_stamp(&path, wrote) {
                                again.push((path, bin, wrote));
                            }
                        }
                    }
                }
                if !again.is_empty() {
                    keep(true, UndoOp::Scrubbed { items: again });
                }
                anyhow::ensure!(failed.is_empty(), "{}", failed.join("; "));
                Ok(!cancelled)
            });
        }
        // (taken by `more::undo` above)
        UndoOp::Final { .. } | UndoOp::Gathered { .. } | UndoOp::Made { .. } | UndoOp::RemoteRenamed { .. } | UndoOp::RemoteCreated { .. } => {}
    }
}

/// Whether `path` is still what a revert (or a clean-up) left there.
fn still_reverted(path: &std::path::Path, wrote: Option<leaf_dev::review::Stamp>) -> bool {
    leaf_dev::review::Stamp::of_file(path) == wrote && path.symlink_metadata().is_ok() == wrote.is_some()
}

/// After a failed try: what the next one has to find at `path`. Nothing when what was there has gone to the bin already (only
/// the restore is left), `None` when something else is there now.
fn retry_stamp(path: &std::path::Path, wrote: Option<leaf_dev::review::Stamp>) -> Option<Option<leaf_dev::review::Stamp>> {
    if path.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        Some(None)
    } else {
        still_reverted(path, wrote).then_some(wrote)
    }
}

/// Undo (`undo`) or redo of a rename: recorded for the other direction only when it happened.
fn rename_step(undo: bool, from: PathBuf, to: PathBuf, turn: Held, cx: &mut App) {
    let (at, back) = if undo { (to.clone(), from.clone()) } else { (from.clone(), to.clone()) };
    let name = back.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let title = format!("{} {name}", if undo { t!("Undoing rename →") } else { t!("Redoing: rename →") });
    let held = at.clone();
    crate::status_center::start_with(cx, title, move |_| {
        // (something else has the name by now: it is left alone, and this step is over)
        if replay::there(&held) && !replay::still_renamed(&from, &to, &held) {
            anyhow::bail!("{} {}", t!("Changed since, so left where it is:"), rf_core::history::display_name(&held));
        }
        let r = leaf_sys::fileops::rename(&held, &name);
        if matches!(r, Ok(true)) {
            keep(!undo, UndoOp::Renamed { from, to });
        } else if leaf_sys::fileops::verbatim(&held).symlink_metadata().is_ok() {
            keep(undo, UndoOp::Renamed { from, to });
        }
        r
    }, Some(Box::new(move |ok, cx| {
        let _turn = turn;
        if ok {
            crate::tags::follow(cx, &[(at, back)]);
        }
    })));
}

/// Undo or redo of a flatten. What could not be moved stays for another try.
fn flatten_step(undo: bool, dir: PathBuf, rec: crate::ops::Flattened, turn: Held, cx: &mut App) {
    let name = rf_core::history::display_name(&dir);
    let title = format!("{} {name}", if undo { t!("Undoing: flatten →") } else { t!("Redoing: flatten →") });
    let moves: Vec<(PathBuf, PathBuf)> = if undo {
        rec.moves.iter().rev().map(|(old, new)| (new.clone(), old.clone())).collect()
    } else {
        rec.moves.clone()
    };
    let done = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let done_out = done.clone();
    crate::status_center::start_with(cx, title, move |_| {
        let mut did = Vec::new();
        let r = if undo { crate::ops::unflatten(&rec, &mut did) } else { crate::ops::reflatten(&rec, &mut did) };
        *done_out.lock().unwrap() = crate::tags::settled(moves);
        if r.is_ok() {
            keep(!undo, UndoOp::Flattened { dir, rec });
        } else {
            let (went, left) = split_flatten(rec, &did, undo);
            if !went.moves.is_empty() {
                keep(!undo, UndoOp::Flattened { dir: dir.clone(), rec: went });
            }
            if !left.moves.is_empty() {
                keep(undo, UndoOp::Flattened { dir, rec: left });
            }
        }
        r
    }, Some(Box::new(move |_, cx| {
        let _turn = turn;
        crate::tags::follow(cx, &std::mem::take(&mut *done.lock().unwrap()));
    })));
}

/// A flatten step that failed in part: what it really renamed (`did`), and what still waits where the step found it.
fn split_flatten(rec: crate::ops::Flattened, did: &[(PathBuf, PathBuf)], undo: bool) -> (crate::ops::Flattened, crate::ops::Flattened) {
    let (mut went, mut left) = (rec.clone(), rec);
    went.moves.retain(|m| did.contains(m));
    left.moves.retain(|m @ (old, new)| !did.contains(m) && if undo { new.exists() } else { old.exists() });
    (went, left)
}

fn recreate_dirs(dirs: &std::collections::BTreeSet<PathBuf>) -> anyhow::Result<()> {
    for d in dirs {
        std::fs::create_dir_all(leaf_sys::fileops::verbatim(d)).map_err(|e| anyhow::anyhow!("{}: {}: {e}", t!("The original folder could not be made again"), d.display()))?;
    }
    Ok(())
}

/// What is said of items the Trash does not show: with drives that did not answer, they may well be in it.
fn not_found(silent: &[PathBuf]) -> String {
    if silent.is_empty() {
        return t!("items were not found in the Trash").to_string();
    }
    let names: Vec<String> = silent.iter().map(|d| d.display().to_string()).collect();
    format!("{} {}", t!("Not found in the Trash, and these drives did not answer:"), names.join(", "))
}

/// Puts the previous version of `path` (in the Trash at `bin`) back: only while `path` is still what was written (`wrote`), that
/// file going to the Trash first, never overwritten.
fn undo_replaced(path: &std::path::Path, bin: &std::path::Path, wrote: Option<leaf_dev::review::Stamp>, t: std::sync::Arc<leaf_sys::fileops::Tracker>) -> anyhow::Result<()> {
    let there = path.symlink_metadata().is_ok();
    anyhow::ensure!(still_reverted(path, wrote), t!("The file changed after the revert; nothing was undone. Its previous version is still in the Trash."));
    if there {
        // what the revert wrote goes to the Trash too, never overwritten
        let moved = leaf_sys::fileops::delete_tracked(std::slice::from_ref(&path.to_path_buf()), false, t)?;
        anyhow::ensure!(moved && path.symlink_metadata().is_err(), t!("The file could not be moved to the Trash; nothing was undone"));
    }
    let key = bin.to_string_lossy().into_owned();
    let items: Vec<_> = leaf_sys::recycle::list()?.into_iter().filter(|it| leaf_sys::recycle::same_item(&key, &it.parsing_path)).collect();
    anyhow::ensure!(!items.is_empty(), not_found(&leaf_sys::recycle::unanswered()));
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

/// Renames a bulk rename back (`undo`) or again as one batch in the Status Center; the tags follow what was done, what could not
/// be done is the job's error and stays for another try.
fn run_bulk(cx: &mut App, title: String, record: Vec<(PathBuf, PathBuf)>, undo: bool, turn: Held) {
    let flip = move |list: Vec<(PathBuf, PathBuf)>| -> Vec<(PathBuf, PathBuf)> {
        if undo { list.into_iter().map(|(a, b)| (b, a)).collect() } else { list }
    };
    let done = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let done_out = done.clone();
    crate::status_center::start_with(cx, title, move |_| {
        // (another item under one of these names by now is left alone)
        let (record, changed): (Vec<_>, Vec<_>) = record.into_iter().partition(|(old, new)| {
            let at = if undo { new } else { old };
            !replay::there(at) || replay::still_renamed(old, new, at)
        });
        let pairs = flip(record);
        let out = crate::rename_exec::run_pairs(&pairs, crate::rename_exec::journal_dir().as_deref(), &mut crate::rename_exec::native_rename);
        *done_out.lock().unwrap() = out.done.clone();
        let stayed: Vec<(PathBuf, PathBuf)> = pairs.into_iter().filter(|(a, _)| out.failed.iter().any(|f| f.path == *a) && a.symlink_metadata().is_ok()).collect();
        if !out.done.is_empty() {
            keep(!undo, UndoOp::BulkRenamed { pairs: flip(out.done) });
        }
        if !stayed.is_empty() {
            keep(undo, UndoOp::BulkRenamed { pairs: flip(stayed) });
        }
        if out.failed.is_empty() && changed.is_empty() {
            Ok(true)
        } else {
            let mut lines: Vec<String> = out.failed.iter().take(8).map(|f| f.line()).collect();
            if !changed.is_empty() {
                let names: Vec<String> = changed.iter().take(8).map(|(old, new)| rf_core::history::display_name(if undo { new } else { old })).collect();
                lines.push(format!("{} {}", t!("Changed since, so left where it is:"), names.join(", ")));
            }
            anyhow::bail!("{} {}: {}", crate::i18n::items(out.failed.len() + changed.len()), t!("could not be renamed"), lines.join("; "))
        }
    }, Some(Box::new(move |_, cx| {
        let _turn = turn;
        crate::tags::follow(cx, &std::mem::take(&mut *done.lock().unwrap()));
    })));
}

/// Repeats the last undone operation.
pub fn redo(cx: &mut App) {
    let Some(turn) = take_turn() else { return busy(cx) };
    let Some(op) = REDO.lock().pop() else { return };
    // every step records for Ctrl+Z what it really did, when it is done (the organizer keeps its own record up to date)
    if matches!(op, UndoOp::Organized { .. }) {
        STACK.lock().push(op.clone());
    }
    match op {
        // (unwrapped before: an agent's record holds the operation itself; the redo stack gets the bare operation)
        UndoOp::ByAgent { .. } => {}
        UndoOp::Renamed { from, to } => rename_step(false, from, to, turn, cx),
        UndoOp::BulkRenamed { pairs } => {
            let title = format!("{} {}", t!("Redoing bulk rename:"), crate::i18n::items(pairs.len()));
            run_bulk(cx, title, pairs, false, turn);
        }
        UndoOp::Created { .. } => {}
        UndoOp::Transferred { kind: Transfer::Copy, pairs, .. } => replay::recopy(pairs, turn, cx),
        UndoOp::Transferred { kind: Transfer::Move, pairs, marks, .. } => replay::move_step(false, pairs, marks, turn, cx),
        UndoOp::Recycled { pairs, marks } => replay::redelete(pairs, marks, turn, cx),
        UndoOp::Restored { paths } => {
            let n = paths.len();
            crate::status_center::start(cx, format!("{} {}", t!("Restoring from Trash:"), crate::i18n::items(n)), move |_| {
                let _turn = turn;
                let listed = match leaf_sys::recycle::list() {
                    Ok(l) => l,
                    Err(e) => {
                        keep(false, UndoOp::Restored { paths });
                        return Err(e);
                    }
                };
                let items = newest_in_bin(listed, &paths);
                if items.is_empty() {
                    let silent = leaf_sys::recycle::unanswered();
                    let why = not_found(&silent);
                    // (a drive that is silent now may answer the next time: the step stays)
                    if !silent.is_empty() {
                        keep(false, UndoOp::Restored { paths });
                    }
                    anyhow::bail!(why);
                }
                let (back, r) = leaf_sys::recycle::restore_reporting(&items);
                // (what the bin still holds can be tried again)
                let stayed: Vec<PathBuf> = items
                    .iter()
                    .map(|i| std::path::Path::new(&i.original_location).join(&i.name))
                    .filter(|p| !back.contains(p))
                    .collect();
                if !stayed.is_empty() {
                    keep(false, UndoOp::Restored { paths: stayed });
                }
                if !back.is_empty() {
                    keep(true, UndoOp::Restored { paths: back });
                }
                r?;
                Ok(true)
            });
        }
        UndoOp::Flattened { dir, rec } => flatten_step(false, dir, rec, turn, cx),
        UndoOp::Organized { rec } => crate::organizer::redo_run(rec, turn, cx),
        UndoOp::RemoteTrashed { home, items } => crate::remote::redo_trashed(home, items, turn, cx),
        UndoOp::Reverted { .. } | UndoOp::Scrubbed { .. } => {}
        UndoOp::Gathered { folder, pairs } => more::redo_gathered(folder, pairs, turn, cx),
        UndoOp::RemoteRenamed { from, to } => more::rename_remote(false, from, to, turn, cx),
        // (never on the redo stack)
        UndoOp::Final { .. } | UndoOp::Made { .. } | UndoOp::RemoteCreated { .. } => {}
    }
}
