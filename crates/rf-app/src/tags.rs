//! Tags as a GPUI global, persisted to %APPDATA%\leaf\tags.json.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::*;
use rf_core::tags::TagStore;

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
    static MADE: AtomicU64 = AtomicU64::new(0);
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
    store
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
        .collect()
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
