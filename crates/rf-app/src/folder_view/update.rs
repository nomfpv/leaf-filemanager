//! What stays true when the list under the view changes: the pieces that decide which item a row, the cursor or the
//! selection means after a sort, a filter, a reload or a watcher patch. Pure, so that they can be tested.

use std::collections::{HashMap, HashSet};

use rf_core::vpath::VPath;
use rf_core::{Entry, SortSpec};

use super::Row;

/// No such entry in the new listing.
pub(super) const GONE: u32 = u32::MAX;

/// Which request is the newest, which listing the entry indices mean, and which rows are painted.
#[derive(Clone, Copy, Default)]
pub(super) struct Stamp {
    pub view: u64,
    pub list: u64,
    pub rows: u64,
}

impl Stamp {
    /// Whether a view asked for at `self` may still be put in place at `now`.
    pub fn current(self, now: Stamp) -> bool {
        self.view == now.view && self.list == now.list
    }
}

/// Old entry index to the index of the same name in `new` (`GONE`).
pub(super) fn remap_by_name(old: &[Entry], new: &[Entry]) -> Vec<u32> {
    let at: HashMap<&str, u32> = new.iter().enumerate().map(|(i, e)| (&*e.name, i as u32)).collect();
    old.iter().map(|e| at.get(&*e.name).copied().unwrap_or(GONE)).collect()
}

pub(super) struct Patched {
    pub entries: Vec<Entry>,
    /// Old index to new (`GONE`). A changed entry maps to where it came in again, at or after `kept`.
    pub remap: Vec<u32>,
    /// How many of `entries`, at the front, were left as they were.
    pub kept: usize,
}

/// The name as the system tells files apart. Windows ignores case (a rename that only changes case reports the old
/// spelling); elsewhere `Makefile` and `makefile` are two files.
fn name_key(s: &str, ignore_case: bool) -> std::borrow::Cow<'_, str> {
    if !ignore_case || s.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) { s.into() } else { s.to_lowercase().into() }
}

/// The listing `old` with the watcher's changes: each changed name with what is there now (None: gone).
pub(super) fn patch_entries(old: &[Entry], found: Vec<(String, Option<Entry>)>) -> Patched {
    patch_entries_as(old, found, cfg!(windows))
}

fn patch_entries_as(old: &[Entry], found: Vec<(String, Option<Entry>)>, ignore_case: bool) -> Patched {
    let mut gone: HashSet<String> = found.iter().map(|(n, _)| name_key(n, ignore_case).into_owned()).collect();
    gone.extend(found.iter().filter_map(|(_, e)| e.as_ref()).map(|e| name_key(&e.name, ignore_case).into_owned()));
    let mut remap = vec![GONE; old.len()];
    let mut entries = Vec::with_capacity(old.len() + found.len());
    let mut replaced = Vec::new();
    for (i, e) in old.iter().enumerate() {
        if gone.contains(name_key(&e.name, ignore_case).as_ref()) {
            replaced.push(i);
            continue;
        }
        remap[i] = entries.len() as u32;
        entries.push(e.clone());
    }
    let kept = entries.len();
    let mut added: HashMap<std::sync::Arc<str>, u32> = HashMap::new();
    for e in found.into_iter().filter_map(|(_, e)| e) {
        if !added.contains_key(&e.name) {
            added.insert(e.name.clone(), entries.len() as u32);
            entries.push(e);
        }
    }
    for i in replaced {
        remap[i] = added.get(&old[i].name).copied().unwrap_or(GONE);
    }
    Patched { entries, remap, kept }
}

/// The sort order of a patched listing: the kept entries keep theirs, the new ones are put in.
pub(super) fn patch_order(sort: &SortSpec, entries: &[Entry], kept: usize, sorted_old: &[u32], remap: &[u32]) -> Vec<u32> {
    let cmp = |a: u32, b: u32| sort.compare(&entries[a as usize], &entries[b as usize]);
    let old: Vec<u32> = sorted_old.iter().map(|&i| remap[i as usize]).filter(|&j| (j as usize) < kept).collect();
    let mut new: Vec<u32> = (kept as u32..entries.len() as u32).collect();
    new.sort_by(|&a, &b| cmp(a, b));
    let mut out = Vec::with_capacity(entries.len());
    let mut from = 0;
    for j in new {
        let at = from + old[from..].partition_point(|&x| cmp(x, j) == std::cmp::Ordering::Less);
        out.extend_from_slice(&old[from..at]);
        out.push(j);
        from = at;
    }
    out.extend_from_slice(&old[from..]);
    out
}

/// [`patch_order`] for a sort by rank (tag, path): a changed entry keeps the rank its name had.
pub(super) fn patch_ranks(sort: &SortSpec, old: &[Entry], entries: &[Entry], kept: usize, sorted_old: &[u32], remap: &[u32], ranks: &[u32]) -> Vec<u32> {
    let lost: HashMap<String, u32> = old.iter().zip(remap).zip(ranks).filter(|((_, j), _)| **j as usize >= kept).map(|((e, _), &r)| (name_key(&e.name, cfg!(windows)).into_owned(), r)).collect();
    let stayed: Vec<u32> = remap.iter().map(|&j| if (j as usize) < kept { j } else { GONE }).collect();
    rf_core::sortkeys::patch_ranked(sort, entries, kept, sorted_old, &stayed, ranks, |e| lost.get(name_key(&e.name, cfg!(windows)).as_ref()).copied().unwrap_or(rf_core::sortkeys::NO_RANK))
}

/// The rows of a view with the entries moved to their new indices and the gone ones left out (a header left without items
/// goes too).
pub(super) fn keep_rows(visible: &[u32], rows: &[Row], remap: &[u32]) -> (Vec<u32>, Vec<Row>) {
    let to_new = |i: u32| remap.get(i as usize).copied().filter(|&j| j != GONE);
    if rows.is_empty() {
        return (visible.iter().copied().filter_map(to_new).collect(), Vec::new());
    }
    let (mut out, mut kept) = (Vec::with_capacity(visible.len()), Vec::with_capacity(rows.len()));
    let mut header: Option<(usize, usize)> = None;
    let close = |kept: &mut Vec<Row>, header: Option<(usize, usize)>| {
        if let Some((at, n)) = header {
            match &mut kept[at] {
                // (a folded group has no item rows: its count stays)
                Row::Header(..) if n == 0 => {}
                Row::Header(_, count) => *count = n,
                Row::Item(_) => {}
            }
        }
    };
    for r in rows {
        match r {
            Row::Header(..) => {
                close(&mut kept, header);
                header = Some((kept.len(), 0));
                kept.push(r.clone());
            }
            Row::Item(vi) => {
                if let Some(j) = visible.get(*vi).copied().and_then(to_new) {
                    kept.push(Row::Item(out.len()));
                    out.push(j);
                    if let Some((_, n)) = header.as_mut() {
                        *n += 1;
                    }
                }
            }
        }
    }
    close(&mut kept, header);
    (out, kept)
}

/// The view without the items of the folded groups; their headers stay.
pub(super) fn fold(visible: &[u32], rows: &[Row], collapsed: &HashSet<String>) -> (Vec<u32>, Vec<Row>) {
    let (mut out, mut kept) = (Vec::with_capacity(visible.len()), Vec::with_capacity(rows.len()));
    let mut hide = false;
    for r in rows {
        match r {
            Row::Header(label, _) => {
                hide = collapsed.contains(label.as_ref());
                kept.push(r.clone());
            }
            Row::Item(vi) if !hide => {
                kept.push(Row::Item(out.len()));
                out.push(visible[*vi]);
            }
            Row::Item(_) => {}
        }
    }
    (out, kept)
}

/// For each item of the view, the row it is drawn in.
pub(super) fn row_of_vi(rows: &[Row]) -> Vec<usize> {
    rows.iter().enumerate().filter(|(_, r)| matches!(r, Row::Item(_))).map(|(i, _)| i).collect()
}

/// Up to this many selected items every selected row carries them all.
const ALWAYS_CARRIED: usize = 100;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Carried {
    One,
    Selection,
    Nothing,
}

/// See `FolderView::carried`. `held`: the button is down on this row; `dragging`: a drag already has its value.
pub(super) fn carried(selected: bool, count: usize, held: bool, dragging: bool) -> Carried {
    if !selected || count <= 1 {
        Carried::One
    } else if count <= ALWAYS_CARRIED || (held && !dragging) {
        Carried::Selection
    } else {
        Carried::Nothing
    }
}

/// Whether items of a server can be dropped into its folder `to`: not a folder into itself or below itself.
pub(super) fn drops_into(items: &[(VPath, bool)], to: &VPath) -> bool {
    !items.is_empty() && !items.iter().any(|(v, _)| to.starts_with(v))
}

/// Whether a drag of items on a server moves them into `to`: within that server as on one drive, else as over the network.
pub(super) fn drag_moves(items: &[(VPath, bool)], to: &VPath, keys: gpui_kit::Modifiers, s: &crate::settings::Settings) -> bool {
    use crate::ops::{Way, drop_moves};
    let same = items.iter().all(|(v, _)| v.scheme() == to.scheme() && v.authority() == to.authority());
    drop_moves(if same { Way::SameDrive } else { Way::Network }, keys.control, keys.shift, s)
}

/// Files dropped on the server's folder they are in: nothing to do, unless Ctrl asks for copies.
pub(super) fn already_there(items: &[(VPath, bool)], to: &VPath, keys: gpui_kit::Modifiers) -> bool {
    !keys.control && items.iter().all(|(v, _)| v.parent().as_ref() == Some(to))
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

/// `rf_core::entry::fold_case(name).starts_with(folded)`, without a string made for every name of the folder on every key.
pub(super) fn starts_with_folded(name: &str, folded: &str) -> bool {
    let mut have = name.chars().flat_map(char::to_lowercase).filter(|&c| c != '\u{307}').map(|c| if c == 'ı' { 'i' } else { c });
    folded.chars().all(|c| have.next() == Some(c))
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

/// Whether a name asked to be selected may mean entry `ei`. A list of several folders (search results, a library) holds the
/// same name many times: there `only_in` is the folder it was meant in (where leaf made or put it).
pub(super) fn meant(parents: &[std::sync::Arc<std::path::Path>], ei: u32, only_in: Option<Option<&std::path::Path>>) -> bool {
    only_in.is_none_or(|folder| parents.get(ei as usize).map(|p| &**p) == folder)
}

/// The rows of items asked about before (folder and name), wherever they stand in the listing now.
pub(super) fn same_items(entries: &[Entry], parents: &[std::sync::Arc<std::path::Path>], asked: &[(Option<std::sync::Arc<std::path::Path>>, std::sync::Arc<str>)]) -> Vec<u32> {
    let at: HashMap<(Option<&std::path::Path>, &str), u32> = entries.iter().enumerate().map(|(i, e)| ((parents.get(i).map(|p| &**p), &*e.name), i as u32)).collect();
    asked.iter().filter_map(|(dir, name)| at.get(&(dir.as_deref(), &**name)).copied()).collect()
}

/// Opening more items at once than this asks first.
pub(super) const ASK_ABOVE: usize = 15;

/// What Enter or "Open" on several selected items opens (files and folders alike, in list order), and whether to ask first.
pub(super) fn open_several(visible: &[u32], selected: &HashSet<u32>) -> (Vec<u32>, bool) {
    let all: Vec<u32> = visible.iter().copied().filter(|i| selected.contains(i)).collect();
    let ask = all.len() > ASK_ABOVE;
    (all, ask)
}

#[cfg(test)]
mod tests {
    // (not `use super::super::*`: that brings gpui's `test` attribute macro into scope and #[test] then loops)
    use super::super::{GroupBy, compute_view};
    use super::{Carried, GONE, Patched, already_there, Stamp, carried, drag_moves, drops_into, enter_targets, open_several, patch_entries, patch_entries_as, patch_order, pick, remap_by_name, row_of, starts_with_folded};
    use rf_core::entry::Filter;
    use rf_core::{Entry, EntryKind, SortKey, SortSpec};
    use std::collections::HashSet;

    #[test]
    fn two_rows_of_one_name_are_told_apart_by_their_folder() {
        use std::path::Path;
        use std::sync::Arc;
        let file = |n: &str| Entry::new(n, EntryKind::File, 1, 1, 1, 0);
        let parents: Vec<Arc<Path>> = vec![Path::new("/s/old").into(), Path::new("/s").into()];
        let entries = [file("New folder"), file("New folder")];
        // in a search the new item is the one in the folder searched; in a plain list any of that name
        let root = Some(Path::new("/s"));
        assert!(!super::meant(&parents, 0, Some(root)) && super::meant(&parents, 1, Some(root)));
        assert!(super::meant(&parents, 0, None));
        // asked about before the list was read again in another order: the same items
        let asked = [(Some(parents[1].clone()), entries[1].name.clone()), (Some(parents[0].clone()), Arc::from("gone"))];
        let now: Vec<Arc<Path>> = vec![parents[1].clone(), parents[0].clone()];
        assert_eq!(super::same_items(&entries, &now, &asked), [0]);
    }

    #[test]
    fn several_selected_items_are_all_opened_folders_among_them() {
        // entry 0 is a folder, 1 and 2 files; the list shows them as 2, 0, 1
        let visible = [2, 0, 1];
        let selected: HashSet<u32> = [0, 1, 2].into();
        assert_eq!(open_several(&visible, &selected), (vec![2, 0, 1], false));
        let many: Vec<u32> = (0..16).collect();
        let fifteen: HashSet<u32> = (0..15).collect();
        assert!(!open_several(&many, &fifteen).1);
        assert!(open_several(&many, &many.iter().copied().collect()).1);
    }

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
        let (old, new) = (list(&["a", "b", "c", "d"]), list(&["d", "b"]));
        // c is gone, d moved from 3 to 0
        assert_eq!(remap_by_name(&old, &new), [GONE, 1, GONE, 0]);
        assert!(remap_by_name(&old, &[]).iter().all(|&j| j == GONE));
    }

    #[test]
    fn a_late_view_does_not_replace_a_newer_one() {
        let asked = Stamp { view: 3, list: 1, rows: 7 };
        assert!(asked.current(asked));
        // (the rows changing under it, a group folded, does not make it old)
        assert!(asked.current(Stamp { rows: 8, ..asked }));
        assert!(!asked.current(Stamp { view: 4, ..asked }), "a newer request");
        assert!(!asked.current(Stamp { list: 2, ..asked }), "other entries: its indices mean other items");
    }

    #[test]
    fn a_patch_by_names_gives_the_order_of_a_full_sort_and_keeps_the_selection() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut rand = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let name = |r: &mut dyn FnMut(u64) -> u64| -> String { (0..1 + r(8)).map(|_| b"abXY019 _.-"[r(11) as usize] as char).collect() };
        let entry = |n: &str, r: &mut dyn FnMut(u64) -> u64| Entry::new(n, if r(10) == 0 { EntryKind::Dir } else { EntryKind::File }, r(1000), r(1000) as i64, 0, 0);
        let mut names = HashSet::new();
        while names.len() < 5000 {
            let n = name(&mut rand);
            names.insert(n.to_lowercase() + &rand(1000).to_string());
        }
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        let old: Vec<Entry> = names.iter().map(|n| entry(n, &mut rand)).collect();
        // gone, changed in place, and new
        let mut found: Vec<(String, Option<Entry>)> = Vec::new();
        for (i, n) in names.iter().enumerate().step_by(37) {
            found.push((n.clone(), (i % 2 == 0).then(|| entry(n, &mut rand))));
        }
        for i in 0..100 {
            let n = format!("new {} {i}", name(&mut rand));
            found.push((n.clone(), Some(entry(&n, &mut rand))));
        }
        for key in [SortKey::Name, SortKey::Size, SortKey::Modified] {
            let sort = SortSpec { key, ..SortSpec::default() };
            let full = |es: &[Entry]| compute_view(es, &Filter::default(), sort, GroupBy::None, None).visible;
            let sorted_old = full(&old);
            let Patched { entries, remap, kept } = patch_entries(&old, found.clone());
            let patched = patch_order(&sort, &entries, kept, &sorted_old, &remap);
            let names_of = |v: &[u32]| v.iter().map(|&i| entries[i as usize].name.clone()).collect::<Vec<_>>();
            assert_eq!(names_of(&patched), names_of(&full(&entries)), "{key:?}");
            // every selected item that is still there is selected by the same name
            for (i, e) in old.iter().enumerate() {
                let deleted = found.iter().any(|(n, now)| **n == *e.name && now.is_none());
                match remap[i] {
                    GONE => assert!(deleted, "{}", e.name),
                    j => assert_eq!(entries[j as usize].name, e.name),
                }
            }
            // and the same through a whole re-read
            let mut again = entries.clone();
            again.reverse();
            for (i, j) in remap_by_name(&entries, &again).into_iter().enumerate() {
                assert_eq!(again[j as usize].name, entries[i].name);
            }
        }
    }

    #[test]
    fn a_drag_takes_the_whole_selection_however_big_or_nothing() {
        assert_eq!(carried(true, 100_000, true, false), Carried::Selection);
        assert_eq!(carried(true, 100_000, false, false), Carried::Nothing);
        assert_eq!(carried(false, 100_000, false, false), Carried::One);
        assert_eq!(carried(true, 3, false, false), Carried::Selection);
    }

    #[test]
    fn a_drag_on_a_server_moves_only_within_it_and_never_into_itself() {
        let at = |s: &str| rf_core::vpath::VPath::parse(s).unwrap();
        let items = [(at("sftp://me@one/home/a"), true)];
        let (plain, ctrl) = (gpui_kit::Modifiers::default(), gpui_kit::Modifiers { control: true, ..Default::default() });
        let mut s = crate::settings::Settings::default();
        assert!(drag_moves(&items, &at("sftp://me@one/srv"), plain, &s));
        assert!(!drag_moves(&items, &at("sftp://me@one/srv"), ctrl, &s), "Ctrl copies");
        assert!(!drag_moves(&items, &at("sftp://me@two/srv"), plain, &s), "another server");
        s.drop_network = crate::settings::DropPref::Move;
        assert!(drag_moves(&items, &at("sftp://me@two/srv"), plain, &s), "another server, set to move");
        let home = items[0].0.parent().unwrap();
        assert!(already_there(&items[..1], &home, plain) && !already_there(&items[..1], &home, ctrl));
        assert!(drops_into(&items, &at("sftp://me@one/home/b")));
        assert!(!drops_into(&items, &at("sftp://me@one/home/a")));
        assert!(!drops_into(&items, &at("sftp://me@one/home/a/sub")));
        assert!(!drops_into(&[], &at("sftp://me@one/srv")));
    }

    #[test]
    fn a_change_of_one_file_keeps_its_namesake_in_another_case() {
        let e = |n: &str| Entry::new(n, EntryKind::File, 1, 0, 0, 0);
        let names = |p: Patched| p.entries.iter().map(|e| e.name.to_string()).collect::<Vec<_>>();
        let old = [e("Makefile"), e("makefile")];
        let changed = || vec![("makefile".to_string(), Some(e("makefile")))];
        assert_eq!(names(patch_entries_as(&old, changed(), false)), ["Makefile", "makefile"]);
        // (ignoring case they are one name: a rename that only changes case leaves no twin behind)
        assert_eq!(names(patch_entries_as(&old[..1], changed(), true)), ["makefile"]);
    }

    #[test]
    fn enter_opens_the_selected_file_after_a_sort() {
        let es: Vec<Entry> = [("report.txt", 1), ("setup.exe", 3), ("zz.txt", 2)].iter().map(|&(n, t)| Entry::new(n, EntryKind::File, 1, t, 0, 0)).collect();
        let by = |key| compute_view(&es, &Filter::default(), SortSpec { key, ..SortSpec::default() }, GroupBy::None, None).visible;
        let (names, dates) = (by(SortKey::Name), by(SortKey::Modified));
        let selected: HashSet<u32> = [1].into();
        let cursor = row_of(&names, Some(1));
        let moved = row_of(&dates, cursor.and_then(|c| names.get(c).copied()));
        assert_ne!(cursor, moved, "the sort moves the file");
        assert_eq!(enter_targets(moved, &dates, &selected), [1]);
        // (a cursor left on the old row must not open what stands there now)
        assert_eq!(enter_targets(cursor, &dates, &selected), [1]);
        // nothing selected: nothing opens
        assert!(enter_targets(moved, &dates, &HashSet::new()).is_empty());
    }
}
