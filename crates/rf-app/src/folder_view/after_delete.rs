//! After a Delete the item that moves into the deleted row's place is selected (else the last one), so Delete can be pressed
//! again, as in Explorer. The rows go when the listing hears of it, so what is waited for is kept here until then.

use std::sync::atomic::{AtomicU64, Ordering};

use rf_core::vpath::VPath;

use super::*;

/// An item being deleted: on this computer or on a server.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Gone {
    Local(PathBuf),
    Server(VPath),
}

pub(super) struct Pending {
    serial: u64,
    items: HashSet<Gone>,
    names: HashSet<String>,
    /// The first deleted row.
    at: usize,
    /// Set when the job is over: how long the listing still has to drop the items.
    until: Option<Instant>,
}

/// One row of the list, as far as this cares.
#[derive(Clone, Copy)]
struct State {
    /// One of the items being deleted.
    ours: bool,
    /// Gone from the disk, painted a little longer for an extension.
    ghost: bool,
    selected: bool,
}

#[derive(Debug, PartialEq)]
enum Step {
    Wait,
    /// The user selected something else: nothing is picked for them.
    Drop,
    Select(usize),
}

fn step(rows: &[State], at: usize) -> Step {
    if rows.iter().any(|r| r.selected && !r.ours) {
        return Step::Drop;
    }
    let mut left = rows.iter().filter(|r| r.ours && !r.ghost).peekable();
    if left.peek().is_some() {
        // (still listed: they are selected as they were, or the user has let go of them)
        return if left.all(|r| r.selected) { Step::Wait } else { Step::Drop };
    }
    let at = at.min(rows.len());
    let next = (at..rows.len()).find(|&i| !rows[i].ghost).or_else(|| (0..at).rev().find(|&i| !rows[i].ghost));
    next.map_or(Step::Drop, Step::Select)
}

/// A number for one delete, so that the end of an older job does not speak for a newer one.
pub(crate) fn next_serial() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl FolderView {
    /// Deletes files of this computer as a Status Center job and remembers where they stood.
    pub(crate) fn start_delete(&mut self, paths: Vec<PathBuf>, permanent: bool, cx: &mut Context<Self>) {
        let serial = next_serial();
        self.expect_deleted(serial, paths.iter().cloned().map(Gone::Local).collect());
        let view = cx.entity().downgrade();
        crate::status_center::delete_then(cx, paths, permanent, Box::new(move |ok, cx| {
            let _ = view.update(cx, |v, _| v.delete_ended(serial, ok));
        }));
    }

    /// `items` are being deleted. Only the selection counts: a folder deleted from the side bar leaves the list's alone.
    pub(crate) fn expect_deleted(&mut self, serial: u64, items: HashSet<Gone>) {
        let names = items
            .iter()
            .filter_map(|g| match g {
                Gone::Local(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()),
                Gone::Server(v) => Some(v.name().to_string()),
            })
            .collect();
        let mut pending = Pending { serial, items, names, at: 0, until: None };
        let rows = self.delete_states(&pending);
        let Some(at) = rows.iter().position(|r| r.ours) else { return };
        if rows.iter().any(|r| r.ours != r.selected) {
            return;
        }
        pending.at = at;
        self.after_delete = Some(pending);
    }

    /// The job is over. A delete that failed or was cancelled moves no selection.
    pub(crate) fn delete_ended(&mut self, serial: u64, ok: bool) {
        let Some(p) = self.after_delete.as_mut().filter(|p| p.serial == serial) else { return };
        if ok {
            p.until = Some(Instant::now() + std::time::Duration::from_secs(30));
        } else {
            self.after_delete = None;
        }
    }

    fn delete_states(&self, p: &Pending) -> Vec<State> {
        let server = self.on_server();
        self.visible
            .iter()
            .map(|&ei| {
                let name = self.entries.get(ei as usize).map(|e| &e.name);
                // (the name first: a path is only put together for a row that may be one of them)
                let ours = name.is_some_and(|n| p.names.contains(&**n))
                    && if server {
                        self.remote_of(ei).is_some_and(|v| p.items.contains(&Gone::Server(v)))
                    } else {
                        self.parent_of(ei).zip(name).is_some_and(|(d, n)| p.items.contains(&Gone::Local(d.join(&**n))))
                    };
                State { ours, ghost: name.is_some_and(|n| self.ghosts.contains(n)), selected: self.selected.contains(&ei) }
            })
            .collect()
    }

    /// Before the listing is changed: a selection the user has made since ends the wait (afterwards it could not be told apart
    /// from the deleted rows having gone).
    pub(super) fn after_delete_check(&mut self) {
        if let Some(p) = &self.after_delete
            && step(&self.delete_states(p), p.at) == Step::Drop
        {
            self.after_delete = None;
        }
    }

    /// The listing changed: once the deleted rows are out, the row in their place is selected.
    pub(super) fn after_delete_apply(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &self.after_delete else { return };
        if p.until.is_some_and(|t| Instant::now() > t) {
            self.after_delete = None;
            return;
        }
        match step(&self.delete_states(p), p.at) {
            Step::Wait => {}
            Step::Drop => self.after_delete = None,
            Step::Select(vi) => {
                self.after_delete = None;
                self.select_only(vi);
                let row = if self.view_mode == ViewMode::Grid { self.grid_line_of(vi) } else { self.list_row(vi) };
                self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                cx.notify();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{State, Step, step};

    /// `-` a row, `x` one being deleted, `g` a ghost of one; upper case: selected.
    fn rows(s: &str) -> Vec<State> {
        s.chars().map(|c| State { ours: matches!(c.to_ascii_lowercase(), 'x' | 'g'), ghost: c.to_ascii_lowercase() == 'g', selected: c.is_ascii_uppercase() || c == '+' }).collect()
    }

    #[test]
    fn the_row_in_the_deleted_ones_place_is_selected() {
        assert_eq!(step(&rows("-X--"), 1), Step::Wait, "not out of the listing yet");
        assert_eq!(step(&rows("---"), 1), Step::Select(1));
        assert_eq!(step(&rows("---"), 3), Step::Select(2), "the last one went: the new last");
        assert_eq!(step(&rows("--X-"), 1), Step::Wait, "one of several is out");
        assert_eq!(step(&rows(""), 0), Step::Drop, "the folder is empty");
        assert_eq!(step(&rows("-G-"), 1), Step::Select(2), "a ghost is not a place to stand");
    }

    #[test]
    fn a_selection_the_user_made_meanwhile_stays() {
        assert_eq!(step(&rows("-x+"), 1), Step::Drop, "something else was selected");
        assert_eq!(step(&rows("--+"), 1), Step::Drop, "also once the deleted row is gone");
        assert_eq!(step(&rows("-x-"), 1), Step::Drop, "the selection was cleared");
    }
}
