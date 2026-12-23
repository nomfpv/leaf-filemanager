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

/// How long what was found at the tagged paths is taken for true.
const LOOK_EVERY: Duration = Duration::from_secs(20);

/// Attributes and "is a folder" of what is at a path; `None`: nothing there.
type Found = Option<(u32, bool)>;

/// What is at the tagged paths, looked up on worker threads: the number beside a tag is counted from this, so a sleeping or
/// network drive never holds up the window.
#[derive(Default)]
struct Seen {
    of: HashMap<PathBuf, Found>,
    /// For the local drives and for the network ones (those may take long, and do not hold up the others): being looked at,
    /// and the last look (when, and after how many changes of the tags).
    busy: [bool; 2],
    last: [Option<(Instant, u64)>; 2],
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
    let s = cx.global::<crate::settings::Settings>();
    let filter = Filter { show_hidden: s.show_hidden, show_system: s.show_system_files, dot_hidden: !s.show_dot_files, ..Default::default() };
    let paths = cx.global::<Tags>().0.paths_with(id);
    count_shown(&paths, &cx.default_global::<Seen>().of, &filter)
}

/// Looks at the tagged paths of the local or of the network drives again, when the tags changed or the last look is old.
fn look(cx: &mut App, network: bool) {
    let i = network as usize;
    let made = MADE.load(Ordering::Relaxed);
    let seen = cx.default_global::<Seen>();
    if seen.busy[i] || seen.last[i].is_some_and(|(at, then)| then == made && at.elapsed() < LOOK_EVERY) {
        return;
    }
    seen.busy[i] = true;
    let paths: Vec<PathBuf> = cx.global::<Tags>().0.items.values().map(|v| v.path.clone()).filter(|p| leaf_sys::localized::is_network(p) == network).collect();
    cx.spawn(async move |cx| {
        let found = cx
            .background_spawn(async move {
                use leaf_sys::fileattr::MetadataExt;
                paths
                    .into_iter()
                    .map(|p| {
                        let at = std::fs::symlink_metadata(&p).ok().map(|m| (m.file_attributes(), m.is_dir()));
                        (p, at)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
        let _ = cx.update(|cx| {
            let seen = cx.default_global::<Seen>();
            let changed = found.iter().any(|(p, at)| seen.of.get(p) != Some(at));
            seen.of.extend(found);
            seen.busy[i] = false;
            seen.last[i] = Some((Instant::now(), made));
            if changed {
                cx.refresh_windows();
            }
        });
    })
    .detach();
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

    use super::{Filter, count_shown};

    #[test]
    fn the_number_is_what_the_page_lists() {
        let paths: Vec<PathBuf> = ["there", "gone", ".dotted", "not-looked-at"].map(PathBuf::from).into();
        let seen = HashMap::from([("there".into(), Some((0, false))), ("gone".into(), None), (".dotted".into(), Some((0, false)))]);
        assert_eq!(count_shown(&paths, &seen, &Filter::default()), 3, "what is gone is not counted");
        assert_eq!(count_shown(&paths, &seen, &Filter { dot_hidden: true, ..Default::default() }), 2, "nor what is hidden from view");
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

/// Tags follow their files: re-keys them from (old path, new path) pairs, a folder's children with it. Every place that moves or
/// renames paths calls this once with what it did (a copy does not: it leaves the copy untagged). Nothing is written when no tag
/// is affected.
pub fn follow(cx: &mut App, pairs: &[(PathBuf, PathBuf)]) {
    crate::layouts::follow(cx, pairs); // a folder's saved sort/view moves with it
    crate::basket::follow(pairs); // so do the files of the context baskets
    crate::workspace::files_changed(cx, pairs); // and the rows of search results, tag views and libraries
    if pairs.is_empty() || !cx.global::<Tags>().0.follows(pairs) {
        return;
    }
    update(cx, |t| {
        t.moved_all(pairs);
    });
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
