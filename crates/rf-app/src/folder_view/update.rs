//! What stays true when the list under the view changes: the pieces that decide which item a row, the cursor or the
//! selection means after a sort, a filter, a reload or a watcher patch. Pure, so that they can be tested.

use std::collections::{HashMap, HashSet};

use rf_core::Entry;

/// The entry indices `held` of the listing `old` as indices of `new`, by name; what is gone is left out.
pub(super) fn carry_by_name(held: &HashSet<u32>, old: &[Entry], new: &[Entry]) -> HashSet<u32> {
    if held.is_empty() {
        return HashSet::new();
    }
    let names: HashMap<&str, ()> = held.iter().filter_map(|&i| old.get(i as usize)).map(|e| (&*e.name, ())).collect();
    new.iter().enumerate().filter(|(_, e)| names.contains_key(&*e.name)).map(|(i, _)| i as u32).collect()
}

/// `rf_core::entry::fold_case(name).starts_with(folded)`, without a string made for every name of the folder on every key.
pub(super) fn starts_with_folded(name: &str, folded: &str) -> bool {
    let mut have = name.chars().flat_map(char::to_lowercase).filter(|&c| c != '\u{307}').map(|c| if c == 'ı' { 'i' } else { c });
    folded.chars().all(|c| have.next() == Some(c))
}

/// Ctrl or Shift click on row `vi`. Ctrl toggles it; Shift selects from `anchor` to it, and with Ctrl as well keeps what
/// was picked before.
pub(super) fn pick(selected: &mut HashSet<u32>, visible: &[u32], anchor: usize, vi: usize, ctrl: bool, shift: bool) {
    let Some(&ei) = visible.get(vi) else { return };
    if shift {
        if !ctrl {
            selected.clear();
        }
        let (a, b) = if anchor <= vi { (anchor, vi) } else { (vi, anchor) };
        selected.extend(visible.iter().take(b + 1).skip(a));
    } else if ctrl && !selected.remove(&ei) {
        selected.insert(ei);
    }
}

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
    use super::{carry_by_name, enter_targets, pick, row_of, starts_with_folded};
    use rf_core::entry::Filter;
    use rf_core::{Entry, EntryKind, SortKey, SortSpec};
    use std::collections::HashSet;

    #[test]
    fn typing_finds_names_as_folding_them_did() {
        for name in ["İşlem.txt", "ılık", "IMG_1.jpg", "Şeker", "a"] {
            for typed in ["i", "iş", "ilik", "img", "ş", "se", "a", "ab", ""] {
                let want = rf_core::entry::fold_case(typed);
                assert_eq!(starts_with_folded(name, &want), rf_core::entry::fold_case(name).starts_with(&want), "{name} {typed}");
            }
        }
    }

    #[test]
    fn ctrl_and_shift_clicks() {
        let visible = [10, 11, 12, 13, 14];
        let mut s: HashSet<u32> = [10].into();
        pick(&mut s, &visible, 2, 2, true, false);
        assert_eq!(s, HashSet::from([10, 12]));
        // Ctrl+Shift adds the range to the earlier picks, Shift alone replaces them
        pick(&mut s, &visible, 2, 4, true, true);
        assert_eq!(s, HashSet::from([10, 12, 13, 14]));
        pick(&mut s, &visible, 3, 1, false, true);
        assert_eq!(s, HashSet::from([11, 12, 13]));
        pick(&mut s, &visible, 3, 3, true, false);
        assert_eq!(s, HashSet::from([11, 12]));
    }

    #[test]
    fn a_rubber_band_across_a_reload_holds_no_index_of_the_old_listing() {
        let list = |names: &[&str]| -> Vec<Entry> { names.iter().map(|n| Entry::new(n, EntryKind::File, 1, 0, 0, 0)).collect() };
        let old = list(&["a", "b", "c", "d"]);
        let new = list(&["d", "b"]);
        let base: HashSet<u32> = [2, 3].into();
        // c is gone, d moved from 3 to 0
        assert_eq!(carry_by_name(&base, &old, &new), HashSet::from([0]));
        assert!(carry_by_name(&base, &old, &[]).is_empty());
    }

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
