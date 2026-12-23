//! Tags as a GPUI global, persisted to %APPDATA%\leaf\tags.json.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::*;
use rf_core::tags::TagStore;
use rf_core::entry::Filter;
use rf_core::{Entry, EntryKind};

pub struct Tags(pub TagStore);
impl Global for Tags {}

fn path() -> Option<PathBuf> {
    // (the mockup demo's tags are never written)
    if crate::mockup_demo::on() {
        return None;
    }
    crate::settings::app_dir().map(|d| d.join("tags.json"))
}

pub fn load() -> Tags {
    if crate::mockup_demo::on() {
        return Tags(crate::mockup_demo::tags());
    }
    Tags(path().map(|p| TagStore::load(&p)).unwrap_or_default())
}

pub fn update(cx: &mut App, f: impl FnOnce(&mut TagStore)) {
    cx.update_global::<Tags, _>(|t, _| f(&mut t.0));
    let snapshot = cx.global::<Tags>().0.clone();
    // (two changes in a row: whichever thread comes last, the newest state is what stays in the file)
    static SAVED: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
    let nth = MADE.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::spawn(move || {
        let mut saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
        if *saved > nth {
            return;
        }
        *saved = nth;
        if let Some(p) = path() {
            if let Err(e) = snapshot.save(&p) {
                log::warn!("tags save: {e}");
            }
        }
    });
    cx.refresh_windows();
}

/// Changes made to the tags so far.
static MADE: AtomicU64 = AtomicU64::new(0);

/// How long local tagged paths are taken for true without a change event. Network paths are never re-checked by time alone.
const LOCAL_LOOK_EVERY: Duration = Duration::from_secs(30 * 60);

/// Attributes and "is a folder" of what is at a path; `None`: nothing there.
pub(crate) type Found = Option<(u32, bool)>;

/// Filter settings that affect `shown_count`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FilterKey {
    show_hidden: bool,
    show_system: bool,
    dot_hidden: bool,
}

/// What is at the tagged paths, looked up on worker threads: the number beside a tag is counted from this, so a sleeping or
/// network drive never holds up the window.
#[derive(Default)]
struct Seen {
    of: HashMap<PathBuf, Found>,
    /// Bumped whenever `of` changes, so cached per-tag counts recompute.
    data_rev: u64,
    /// For the local drives (0) and for the network ones (1): being looked at,
    /// the last completed look (when, and at which `(made, dirty)` revision),
    /// and a per-side dirty counter bumped by file events / F5.
    busy: [bool; 2],
    last: [Option<(Instant, u64, u64)>; 2],
    dirty: [u64; 2],
    /// Cached `shown_count` per tag id for `(data_rev, made, filter)`.
    counts_for: Option<(u64, u64, FilterKey)>,
    counts: HashMap<u32, usize>,
}
impl Global for Seen {}

/// The number beside a tag: what its page shows (there, and not hidden from view). A path not looked at yet counts.
pub fn shown_count(cx: &mut App, id: u32) -> usize {
    // (the demo's items are not on any disk)
    if crate::mockup_demo::on() {
        return cx.global::<Tags>().0.count_with(id);
    }
    look(cx, false);
    look(cx, true);
    let key = {
        let s = cx.global::<crate::settings::Settings>();
        let f = FilterKey { show_hidden: s.show_hidden, show_system: s.show_system_files, dot_hidden: !s.show_dot_files };
        let data_rev = cx.default_global::<Seen>().data_rev;
        (data_rev, MADE.load(Ordering::Relaxed), f)
    };
    {
        let seen = cx.default_global::<Seen>();
        if seen.counts_for == Some(key)
            && let Some(&n) = seen.counts.get(&id)
        {
            return n;
        }
    }
    let filter = Filter { show_hidden: key.2.show_hidden, show_system: key.2.show_system, dot_hidden: key.2.dot_hidden, ..Default::default() };
    let paths = cx.global::<Tags>().0.paths_with(id);
    let n = count_shown(&paths, &cx.default_global::<Seen>().of, &filter);
    let seen = cx.default_global::<Seen>();
    if seen.counts_for != Some(key) {
        seen.counts.clear();
        seen.counts_for = Some(key);
    }
    seen.counts.insert(id, n);
    n
}

/// Whether `look` should ask the disk again for the local (`network = false`) or network (`network = true`) tagged paths. Pure.
fn should_look(busy: bool, last: Option<(Duration, u64, u64)>, made: u64, dirty: u64, network: bool) -> bool {
    if busy {
        return false;
    }
    let Some((elapsed, then_made, then_dirty)) = last else {
        return true;
    };
    if then_made != made || then_dirty != dirty {
        return true;
    }
    !network && elapsed >= LOCAL_LOOK_EVERY
}

/// Drive letter of a Windows path (`C:\...` or `\\?\C:\...`), if any.
fn drive_letter(p: &Path) -> Option<char> {
    let b = p.to_str()?.as_bytes();
    let l = match b {
        [l, b':', ..] => *l,
        [b'\\', b'\\', b'?', b'\\', l, b':', ..] => *l,
        _ => return None,
    };
    Some(l as char)
}

/// Volume or UNC share root of `p`, if `p` has a prefix (`C:\`, `\\nas\share\`).
fn drive_root(p: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut comps = p.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Prefix(pre)), Some(Component::RootDir)) => {
            let mut root = PathBuf::from(pre.as_os_str());
            root.push(Component::RootDir.as_os_str());
            Some(root)
        }
        (Some(Component::Prefix(pre)), _) => Some(PathBuf::from(pre.as_os_str())),
        _ => None,
    }
}

/// Whether the drive or share holding `p` is present (false when an unplugged drive letter or unreachable share root is missing).
pub(crate) fn drive_is_present(p: &Path) -> bool {
    let mask = leaf_sys::drives::drive_mask();
    if mask != 0
        && let Some(bit) = drive_letter(p).and_then(leaf_sys::drives::letter_bit)
        && mask & bit == 0
    {
        return false;
    }
    drive_root(p).is_none_or(|root| std::fs::symlink_metadata(&root).is_ok())
}

/// Stats each path on a worker thread. Paths on a drive that is not there (or that fail with an error other than NotFound)
/// are omitted so `Seen` keeps whatever answer it had before.
fn probe_paths(paths: Vec<PathBuf>) -> Vec<(PathBuf, Found)> {
    use leaf_sys::fileattr::MetadataExt;
    let mask = leaf_sys::drives::drive_mask();
    let mut root_present: HashMap<PathBuf, bool> = HashMap::new();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        if mask != 0
            && let Some(bit) = drive_letter(&p).and_then(leaf_sys::drives::letter_bit)
            && mask & bit == 0
        {
            continue;
        }
        match std::fs::symlink_metadata(&p) {
            Ok(m) => out.push((p, Some((m.file_attributes(), m.is_dir())))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let missing_drive = drive_root(&p).is_some_and(|root| !*root_present.entry(root.clone()).or_insert_with(|| std::fs::symlink_metadata(&root).is_ok()));
                if !missing_drive {
                    out.push((p, None));
                }
            }
            Err(_) => {}
        }
    }
    out
}

/// Looks at the tagged paths of the local or of the network drives again, when the tags changed, a change was reported,
/// or (for local drives only) `LOCAL_LOOK_EVERY` has passed.
fn look(cx: &mut App, network: bool) {
    let i = network as usize;
    let made = MADE.load(Ordering::Relaxed);
    let (busy, last, dirty) = {
        let seen = cx.default_global::<Seen>();
        (seen.busy[i], seen.last[i].map(|(at, m, d)| (at.elapsed(), m, d)), seen.dirty[i])
    };
    if !should_look(busy, last, made, dirty, network) {
        return;
    }
    let paths: Vec<PathBuf> = cx.global::<Tags>().0.items.values().map(|v| v.path.clone()).filter(|p| leaf_sys::localized::is_network(p) == network).collect();
    if paths.is_empty() {
        cx.default_global::<Seen>().last[i] = Some((Instant::now(), made, dirty));
        return;
    }
    cx.default_global::<Seen>().busy[i] = true;
    cx.spawn(async move |cx| {
        let found = cx.background_spawn(async move { probe_paths(paths) }).await;
        let _ = cx.update(|cx| {
            let seen = cx.default_global::<Seen>();
            let mut changed = false;
            for (p, at) in found {
                if seen.of.get(&p) != Some(&at) {
                    seen.of.insert(p, at);
                    changed = true;
                }
            }
            if changed {
                seen.data_rev += 1;
                seen.counts.clear();
            }
            seen.busy[i] = false;
            seen.last[i] = Some((Instant::now(), made, dirty));
            if changed {
                cx.refresh_windows();
            }
        });
    })
    .detach();
}

/// Feeds results already stat'd by a tag's own page into the cache without walking the disk a second time.
pub(crate) fn record_looked(cx: &mut App, found: Vec<(PathBuf, Found)>) {
    let seen = cx.default_global::<Seen>();
    let mut changed = false;
    for (p, at) in found {
        if seen.of.get(&p) != Some(&at) {
            seen.of.insert(p, at);
            changed = true;
        }
    }
    if changed {
        seen.data_rev += 1;
        seen.counts.clear();
        cx.refresh_windows();
    }
}

/// F5 on a tag's page (or its rows changed on refresh): re-check both local and network tagged paths.
pub(crate) fn refresh_now(cx: &mut App) {
    let seen = cx.default_global::<Seen>();
    seen.dirty[0] += 1;
    seen.dirty[1] += 1;
    cx.refresh_windows();
}

/// A folder watcher reported changes in `dir` (`None`: full rescan): if any tagged path lies at or below what changed,
/// mark that side dirty so the next draw re-checks it.
pub(crate) fn watch_changed(cx: &mut App, dir: &Path, changed: Option<&[(String, Option<Entry>)]>) {
    let affected = {
        let store = &cx.global::<Tags>().0;
        if !store.follows(&[(dir.to_path_buf(), PathBuf::new())]) {
            false
        } else {
            match changed {
                None => true,
                Some(list) => list.iter().any(|(name, _)| store.follows(&[(dir.join(name), PathBuf::new())])),
            }
        }
    };
    if affected {
        let i = leaf_sys::localized::is_network(dir) as usize;
        cx.default_global::<Seen>().dirty[i] += 1;
        cx.refresh_windows();
    }
}

/// How many of `paths` a tag's page lists: the same test as its rows. Pure.
fn count_shown(paths: &[PathBuf], seen: &HashMap<PathBuf, Found>, filter: &Filter) -> usize {
    let listed = |p: &Path, (attrs, dir): (u32, bool)| {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        filter.accepts(&Entry::new(&name, if dir { EntryKind::Dir } else { EntryKind::File }, 0, 0, 0, attrs))
    };
    paths.iter().filter(|p| seen.get(*p).is_none_or(|at| at.is_some_and(|at| listed(p, at)))).count()
}

#[cfg(test)]
mod count_tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use super::{Filter, LOCAL_LOOK_EVERY, count_shown, should_look};

    #[test]
    fn the_number_is_what_the_page_lists() {
        let paths: Vec<PathBuf> = ["there", "gone", ".dotted", "not-looked-at"].map(PathBuf::from).into();
        let seen = HashMap::from([("there".into(), Some((0, false))), ("gone".into(), None), (".dotted".into(), Some((0, false)))]);
        assert_eq!(count_shown(&paths, &seen, &Filter::default()), 3, "what is gone is not counted");
        assert_eq!(count_shown(&paths, &seen, &Filter { dot_hidden: true, ..Default::default() }), 2, "nor what is hidden from view");
    }

    #[test]
    fn when_to_look_again() {
        let min = |m: u64| Duration::from_secs(m * 60);
        // Never looked yet: both local and network look once, unless already busy.
        assert!(should_look(false, None, 0, 0, false));
        assert!(should_look(false, None, 0, 0, true));
        assert!(!should_look(true, None, 0, 0, false));
        assert!(!should_look(true, None, 0, 0, true));

        // Tags changed or a file event / F5 bumped dirty: look again at once on both sides.
        assert!(should_look(false, Some((Duration::ZERO, 1, 0)), 2, 0, false));
        assert!(should_look(false, Some((Duration::ZERO, 1, 0)), 2, 0, true));
        assert!(should_look(false, Some((Duration::ZERO, 1, 0)), 1, 1, false));
        assert!(should_look(false, Some((Duration::ZERO, 1, 0)), 1, 1, true));
        assert!(!should_look(true, Some((Duration::ZERO, 1, 0)), 2, 1, false));

        // Nothing changed: local waits 30 minutes, network never re-checks by time alone.
        assert!(!should_look(false, Some((Duration::from_secs(20), 1, 0)), 1, 0, false));
        assert!(!should_look(false, Some((LOCAL_LOOK_EVERY - Duration::from_secs(1), 1, 0)), 1, 0, false));
        assert!(should_look(false, Some((LOCAL_LOOK_EVERY, 1, 0)), 1, 0, false));
        assert!(!should_look(false, Some((min(24 * 60), 1, 0)), 1, 0, true));
    }
}

/// These items were deleted for good: their tags go too (the count beside the tag kept them, and a new file of that name had the tag at
/// once). Items in the Trash keep theirs, for the restore.
pub fn forget(cx: &mut App, paths: &[PathBuf]) {
    let pairs: Vec<(PathBuf, PathBuf)> = paths.iter().map(|p| (p.clone(), PathBuf::new())).collect();
    if cx.global::<Tags>().0.follows(&pairs) {
        update(cx, |t| {
            t.forget(paths);
        });
    }
}

/// Files dropped on a tag: they get it. None of them loses it, and nothing is moved.
pub fn add_to(cx: &mut App, id: u32, paths: &[PathBuf]) {
    // (a web address dragged out of a browser is no file)
    if crate::downloads::dropped_link(paths).is_some() {
        return;
    }
    // (`toggle` takes a tag off when all have it, so only those without it are handed over)
    let new: Vec<PathBuf> = paths.iter().filter(|p| !cx.global::<Tags>().0.has(p, id)).cloned().collect();
    if !new.is_empty() {
        update(cx, |t| t.toggle(&new, id));
    }
}

/// "This path is now that path", from (old path, new path) pairs, a folder's children with it: tags, saved layouts, baskets,
/// pins, the shelf, open tabs and lists all follow. Every place that moves or renames paths calls this once with what it did (a
/// copy does not: it leaves the copy untagged). Nothing is written when nothing is affected.
pub fn follow(cx: &mut App, pairs: &[(PathBuf, PathBuf)]) {
    crate::layouts::follow(cx, pairs); // a folder's saved sort/view moves with it
    crate::basket::follow(pairs); // so do the files of the context baskets
    crate::places::pins_follow_moves(cx, pairs); // a pinned folder's pin
    crate::workspace::files_changed(cx, pairs); // open tabs, the shelf, and the rows of search results, tag views and libraries
    if pairs.is_empty() {
        return;
    }
    if cx.global::<Tags>().0.follows(pairs) {
        update(cx, |t| {
            t.moved_all(pairs);
        });
        return;
    }
    // A file moved or restored into a path that already has a tag: re-check that side.
    let mut dirty = [false; 2];
    {
        let store = &cx.global::<Tags>().0;
        for (_, to) in pairs {
            if !to.as_os_str().is_empty() && store.follows(&[(to.clone(), PathBuf::new())]) {
                dirty[leaf_sys::localized::is_network(to) as usize] = true;
            }
        }
    }
    if dirty[0] || dirty[1] {
        let seen = cx.default_global::<Seen>();
        if dirty[0] {
            seen.dirty[0] += 1;
        }
        if dirty[1] {
            seen.dirty[1] += 1;
        }
        cx.refresh_windows();
    }
}

/// Of (old, new) pairs the ones that really happened: the old path is gone and the new one is there (a letter-case-only rename keeps
/// the old path). Touches the disk, so for a worker thread; for runs that can end half done.
pub fn settled(pairs: Vec<(PathBuf, PathBuf)>) -> Vec<(PathBuf, PathBuf)> {
    pairs
        .into_iter()
        .filter(|(old, new)| {
            let there = std::fs::symlink_metadata(new).is_ok();
            let same = rf_core::pathkey::name_eq(&old.as_os_str().to_string_lossy(), &new.as_os_str().to_string_lossy());
            there && (same || std::fs::symlink_metadata(old).is_err())
        })
        .collect()
}

pub fn color(c: u32) -> Hsla {
    rgb(c).into()
}

/// Color of the first defined tag assigned to `path`, if any.
pub fn first_color(path: &std::path::Path, cx: &App) -> Option<Hsla> {
    cx.global::<Tags>().0.first_color(path).map(color)
}

/// Colored badge dot placed at the top-right corner of a `relative()` folder icon container.
pub fn corner_dot(tag_color: Hsla, ring: Hsla) -> Div {
    div()
        .absolute()
        .top(px(-2.))
        .right(px(-2.))
        .size(px(7.))
        .rounded_full()
        .bg(tag_color)
        .border_1()
        .border_color(ring)
}

/// Submenu items listing all defined tags with their colors to attribute/toggle on `paths`.
pub fn menu_items(paths: &[PathBuf], cx: &App) -> Vec<crate::fluent_menu::Item> {
    use crate::fluent_menu::{Item, MenuIcon};
    let store = &cx.global::<Tags>().0;
    let mut items: Vec<Item> = store
        .defs
        .iter()
        .map(|d| {
            let all = !paths.is_empty() && paths.iter().all(|p| store.has(p, d.id));
            let (paths, id) = (paths.to_vec(), d.id);
            Item::action(crate::i18n::td(&d.name), MenuIcon::Dot(color(d.color)), move |_, cx| {
                update(cx, |t| t.toggle(&paths, id));
            })
            .checked(all)
        })
        .collect();
    add_new_item(&mut items, paths);
    items
}

/// "New tag…" under the tags of a Tags menu (the only entry while there is none): the tag is made and `paths` get it.
pub fn add_new_item(items: &mut Vec<crate::fluent_menu::Item>, paths: &[PathBuf]) {
    use crate::fluent_menu::{Item, MenuIcon};
    if !items.is_empty() {
        items.push(Item::Separator);
    }
    let paths = paths.to_vec();
    items.push(Item::action(crate::t!("New tag…"), MenuIcon::Lucide(gpui_kit::assets::IconName::Plus), move |w, cx| {
        crate::settings_view::tag_name_dialog(None, paths.clone(), w, cx)
    }));
}

/// How a tag joins the result of a tag query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Join {
    /// Items that have this tag too.
    And,
    /// Also the items that have this tag.
    Or,
    /// Without the items that have this tag.
    Not,
}

/// The tags of a query like `kırmızı AND iş`, `kırmızı OR mavi NOT bitti` (after `tag:`), in
/// order. Operators are AND / OR / NOT, VE / VEYA / DEĞİL (any case) or `&`, `|`, `!`; a tag
/// name may have spaces. The first tag joins with OR unless the query starts with NOT.
/// `text` is case-folded already.
pub fn parse_query(text: &str) -> Vec<(Join, String)> {
    let mut out: Vec<(Join, String)> = Vec::new();
    let mut join = Join::Or;
    let mut name = String::new();
    let flush = |join: Join, name: &mut String, out: &mut Vec<(Join, String)>| {
        if !name.is_empty() {
            out.push((join, std::mem::take(name)));
        }
    };
    for word in text.split_whitespace() {
        let op = match word {
            "and" | "&" | "&&" => Some(Join::And),
            "or" | "|" | "||" => Some(Join::Or),
            "not" | "!" => Some(Join::Not),
            _ => None,
        };
        match op {
            Some(op) => {
                flush(join, &mut name, &mut out);
                join = op;
            }
            None => {
                if !name.is_empty() {
                    name.push(' ');
                }
                name.push_str(word);
            }
        }
    }
    flush(join, &mut name, &mut out);
    out
}

/// The paths a tag query gives: the terms are applied left to right (no brackets). `with`
/// gives the paths of a tag by its (case-folded) name, empty for a name no tag has; `all` is
/// every tagged path (what a query starting with NOT takes from).
pub fn eval_query(terms: &[(Join, String)], with: &dyn Fn(&str) -> Vec<PathBuf>, all: &dyn Fn() -> Vec<PathBuf>) -> Vec<PathBuf> {
    use std::collections::BTreeSet;
    let mut set: BTreeSet<PathBuf> = BTreeSet::new();
    for (i, (join, name)) in terms.iter().enumerate() {
        let tagged: BTreeSet<PathBuf> = with(name).into_iter().collect();
        match join {
            Join::Or => set.extend(tagged),
            Join::And => set.retain(|p| tagged.contains(p)),
            Join::Not => {
                if i == 0 {
                    set = all().into_iter().collect();
                }
                set.retain(|p| !tagged.contains(p));
            }
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::{Join, eval_query, parse_query};
    use std::path::PathBuf;

    #[test]
    fn tag_queries_with_and_or_not() {
        assert_eq!(parse_query("kırmızı"), vec![(Join::Or, "kırmızı".into())]);
        assert_eq!(parse_query("kırmızı and iş dosyası"), vec![(Join::Or, "kırmızı".into()), (Join::And, "iş dosyası".into())]);
        assert_eq!(parse_query("kırmızı or mavi not bitti"), vec![(Join::Or, "kırmızı".into()), (Join::Or, "mavi".into()), (Join::Not, "bitti".into())]);
        assert_eq!(parse_query("not bitti"), vec![(Join::Not, "bitti".into())]);
        assert_eq!(parse_query("  "), vec![]);

        let p = |s: &str| PathBuf::from(s);
        let with = |name: &str| -> Vec<PathBuf> {
            match name {
                "kırmızı" => vec![p("a"), p("b")],
                "mavi" => vec![p("b"), p("c")],
                "bitti" => vec![p("c")],
                _ => Vec::new(),
            }
        };
        let all = || vec![p("a"), p("b"), p("c")];
        let run = |q: &str| eval_query(&parse_query(q), &with, &all);
        assert_eq!(run("kırmızı"), vec![p("a"), p("b")]);
        assert_eq!(run("kırmızı and mavi"), vec![p("b")]);
        assert_eq!(run("kırmızı or mavi"), vec![p("a"), p("b"), p("c")]);
        assert_eq!(run("kırmızı or mavi not bitti"), vec![p("a"), p("b")]);
        assert_eq!(run("not kırmızı"), vec![p("c")]);
        // a name no tag has: nothing with AND, no change with OR / NOT
        assert!(run("kırmızı and yok").is_empty());
        assert_eq!(run("kırmızı or yok"), vec![p("a"), p("b")]);
    }
}
