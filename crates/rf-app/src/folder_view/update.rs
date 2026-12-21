//! What stays true when the list under the view changes: the pieces that decide which item a row, the cursor or the
//! selection means after a sort, a filter, a reload or a watcher patch. Pure, so that they can be tested.

use std::collections::HashSet;

/// The row entry `ei` has in `visible`.
pub(super) fn row_of(visible: &[u32], ei: Option<u32>) -> Option<usize> {
    let ei = ei?;
    visible.iter().position(|&i| i == ei)
}

/// What Enter opens: the item under the cursor while it is selected (or the only selected one), else the whole selection.
/// Never an item that is not selected: after a click on empty space the cursor is not drawn.
pub(super) fn enter_targets(cursor: Option<usize>, visible: &[u32], selected: &HashSet<u32>) -> Vec<u32> {
    if selected.len() > 1 {
        return selected.iter().copied().collect();
    }
    cursor.and_then(|c| visible.get(c).copied()).filter(|ei| selected.contains(ei)).or_else(|| selected.iter().next().copied()).into_iter().collect()
}

#[cfg(test)]
mod tests {
    // (not `use super::super::*`: that brings gpui's `test` attribute macro into scope and #[test] then loops)
    use super::super::{GroupBy, compute_view};
    use super::{enter_targets, row_of};
    use rf_core::entry::Filter;
    use rf_core::{Entry, EntryKind, SortKey, SortSpec};
    use std::collections::HashSet;

    #[test]
    fn enter_opens_the_selected_file_after_a_sort() {
        let es: Vec<Entry> = [("report.txt", 1), ("setup.exe", 3), ("zz.txt", 2)].iter().map(|&(n, t)| Entry::new(n, EntryKind::File, 1, t, 0, 0)).collect();
        let by = |key| compute_view(&es, &Filter::default(), SortSpec { key, ..SortSpec::default() }, GroupBy::None, None).visible;
        let (names, dates) = (by(SortKey::Name), by(SortKey::Modified));
        let selected: HashSet<u32> = [0].into();
        let cursor = row_of(&names, Some(0));
        let moved = row_of(&dates, cursor.and_then(|c| names.get(c).copied()));
        assert_ne!(cursor, moved, "the sort moves the file");
        assert_eq!(enter_targets(moved, &dates, &selected), [0]);
        // (a cursor left on the old row must not open what stands there now)
        assert_eq!(enter_targets(cursor, &dates, &selected), [0]);
        // nothing selected: nothing opens
        assert!(enter_targets(moved, &dates, &HashSet::new()).is_empty());
    }
}
