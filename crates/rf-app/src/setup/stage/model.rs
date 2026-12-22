//! What the preview shows, worked out from the settings alone: the made-up folders, which items are listed and in what order, the
//! group headings, the texts of dates and sizes, the situation a pointed-at setting needs and the little loop that acts it out.
//! Nothing here draws or reads anything of the user's.

use std::sync::Arc;

use chrono::{Datelike, Local, TimeZone};
use rf_core::entry::{Entry, EntryKind, Filter, attrs};
use rf_core::sort::{SortDir, SortKey, SortSpec};

use crate::settings::{ClickPref, DatePref, DefaultView, NewTabOpens, Settings};

/// A folder of the made-up disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Dir {
    #[default]
    Trip,
    Photos,
    Notes,
    Receipts,
    /// A folder with nothing in it that the preview shows (`.git`, `target`, a drive).
    Empty,
    Home,
}

impl Dir {
    pub fn title(self) -> &'static str {
        match self {
            Dir::Trip => "trip",
            Dir::Photos => "holiday-photos",
            Dir::Notes => "notes",
            Dir::Receipts => "receipts",
            Dir::Empty => "empty",
            Dir::Home => "Home",
        }
    }

    pub fn parent(self) -> Option<Dir> {
        match self {
            Dir::Photos | Dir::Notes | Dir::Receipts | Dir::Empty => Some(Dir::Trip),
            Dir::Trip | Dir::Home => None,
        }
    }

    /// The folder's path as parts, the drive first.
    pub fn crumbs(self) -> Vec<&'static str> {
        let mut v: Vec<&'static str> = if cfg!(windows) { vec!["C:", "Users", "user", "Documents", "trip"] } else { vec!["home", "user", "Documents", "trip"] };
        match self {
            Dir::Home => return vec!["Home"],
            Dir::Trip => {}
            d => v.push(d.title()),
        }
        v
    }

    pub fn path_text(self) -> String {
        if self == Dir::Home {
            return "Home".into();
        }
        if cfg!(windows) { self.crumbs().join("\\") } else { format!("/{}", self.crumbs().join("/")) }
    }
}

/// One item of a made-up folder.
#[derive(Debug, Clone)]
pub struct Item {
    pub entry: Entry,
    pub tagged: bool,
    /// The letter git would give it.
    pub git: Option<&'static str>,
    pub ignored: bool,
    /// A sync program's mark on its icon.
    pub synced: bool,
    /// A folder: how many items it holds, their sizes and the room they take on the disk.
    pub children: u32,
    pub dir_bytes: u64,
    pub disk_bytes: u64,
    /// Where opening it leads.
    pub opens: Option<Dir>,
}

impl Item {
    pub fn name(&self) -> &str {
        &self.entry.name
    }
}

const MIN: i64 = 60_000;
const DAY: i64 = 24 * 60 * MIN;

fn file(now: i64, name: &str, size: u64, age: i64) -> Item {
    let entry = Entry::new(name, EntryKind::File, size, now - age, now - age - 9 * DAY, 0);
    Item { entry, tagged: false, git: None, ignored: false, synced: false, children: 0, dir_bytes: 0, disk_bytes: 0, opens: None }
}

fn folder(now: i64, name: &str, age: i64, children: u32, bytes: u64, opens: Dir) -> Item {
    let entry = Entry::new(name, EntryKind::Dir, 0, now - age, now - age - 30 * DAY, attrs::DIRECTORY);
    // (rounded up to whole clusters, one for each file)
    let disk_bytes = bytes + u64::from(children) * 2_700;
    Item { entry, tagged: false, git: None, ignored: false, synced: false, children, dir_bytes: bytes, disk_bytes, opens: Some(opens) }
}

fn with_attrs(mut i: Item, a: u32) -> Item {
    i.entry.attrs |= a;
    i
}

/// Everything in `dir`, shown or not.
pub fn contents(dir: Dir, now: i64) -> Vec<Item> {
    let hidden = attrs::HIDDEN;
    match dir {
        Dir::Trip => {
            let mut v = vec![
                folder(now, "holiday-photos", 2 * DAY, 48, 186_400_000, Dir::Photos),
                folder(now, "notes", 26 * 60 * MIN, 6, 84_300, Dir::Notes),
                folder(now, "receipts", 12 * DAY, 23, 7_900_000, Dir::Receipts),
                folder(now, "target", 3 * DAY, 112, 1_240_000_000, Dir::Empty),
                with_attrs(folder(now, ".git", 40 * MIN, 9, 2_300_000, Dir::Empty), hidden),
                file(now, ".env", 214, 20 * DAY),
                with_attrs(file(now, "desktop.ini", 282, 90 * DAY), hidden | attrs::SYSTEM),
                with_attrs(file(now, "old-draft.tmp", 18_432, 45 * DAY), hidden),
                file(now, "notes.md", 3_120, 2 * MIN),
                file(now, "packing-list.txt", 1_460, 5 * 60 * MIN),
                file(now, "budget-2026.xlsx", 48_200, DAY + 3 * 60 * MIN),
                file(now, "trail.jpg", 4_830_000, 6 * DAY),
                file(now, "sunset.png", 7_412_000, 8 * DAY),
                file(now, "drone-clip.mp4", 312_600_000, 9 * DAY),
                file(now, "maps-backup.zip", 1_520_000_000, 34 * DAY),
                file(now, "server.pem", 1_704, 61 * DAY),
            ];
            for i in &mut v {
                match i.name() {
                    "notes.md" => i.git = Some("M"),
                    "packing-list.txt" => i.git = Some("?"),
                    "budget-2026.xlsx" => {
                        i.tagged = true;
                        i.synced = true;
                    }
                    "holiday-photos" => i.synced = true,
                    "target" => i.ignored = true,
                    _ => {}
                }
            }
            v
        }
        Dir::Photos => {
            let mut v: Vec<Item> = [("beach.jpg", 3_900_000u64), ("harbour.jpg", 4_100_000), ("lighthouse.jpg", 5_600_000), ("market.jpg", 2_800_000), ("old-town.png", 8_200_000), ("ridge.jpg", 6_300_000), ("lake.jpg", 3_300_000)]
                .iter()
                .enumerate()
                .map(|(n, (name, size))| file(now, name, *size, (n as i64 + 2) * DAY))
                .collect();
            v.push(file(now, "boat.mp4", 88_000_000, 3 * DAY));
            v
        }
        Dir::Notes => vec![file(now, "day-one.md", 2_100, 3 * DAY), file(now, "day-two.md", 1_800, 2 * DAY), file(now, "ideas.txt", 640, 9 * DAY), file(now, "route.gpx", 58_000, 11 * DAY)],
        Dir::Receipts => vec![file(now, "ferry.pdf", 182_000, 12 * DAY), file(now, "hotel.pdf", 244_000, 13 * DAY), file(now, "train.pdf", 96_000, 15 * DAY)],
        Dir::Empty | Dir::Home => Vec::new(),
    }
}

/// How the settings order a list.
pub fn sort_of(s: &Settings) -> SortSpec {
    SortSpec {
        key: s.default_sort,
        dir: if s.default_sort_desc { SortDir::Desc } else { SortDir::Asc },
        dirs_first: s.folders_first,
        files_first: !s.folders_first && s.files_first,
    }
}

/// The listed items of `dir`, in order: the same filter and the same comparison the real list uses.
pub fn visible(dir: Dir, s: &Settings, query: &str, show_hidden: bool, now: i64) -> Vec<Item> {
    let filter = Filter { show_hidden, show_system: s.show_system_files, dot_hidden: !s.show_dot_files, query: query.to_string(), ..Default::default() };
    let sort = sort_of(s);
    let mut v: Vec<Item> = contents(dir, now).into_iter().filter(|i| filter.accepts(&i.entry) && !(s.hide_ignored && i.ignored)).collect();
    let rank = |i: &Item| if i.tagged { 0 } else { u32::MAX };
    v.sort_by(|a, b| sort.compare_ranked(&a.entry, rank(a), &b.entry, rank(b)));
    v
}

/// How many git-ignored items the list leaves out (the status line says so).
pub fn ignored_hidden(dir: Dir, s: &Settings, now: i64) -> usize {
    if s.hide_ignored { contents(dir, now).iter().filter(|i| i.ignored).count() } else { 0 }
}

/// The group an item stands in: (order, heading). `None`: the setting groups nothing.
pub fn group_of(group: &str, i: &Item, now: i64) -> Option<(u32, String)> {
    let e = &i.entry;
    let day = |ms: i64| {
        let days = local(now).zip(local(ms)).map_or(99, |(n, d)| (n.date_naive() - d.date_naive()).num_days());
        match days {
            i64::MIN..=0 => (0, "Today"),
            1 => (1, "Yesterday"),
            2..=7 => (2, "Last week"),
            8..=31 => (3, "Last month"),
            _ => (4, "Older"),
        }
    };
    Some(match group {
        "name" => {
            let c = e.name.chars().next().unwrap_or('#');
            if c.is_alphabetic() { (1 + c.to_ascii_lowercase() as u32, c.to_uppercase().to_string()) } else { (0, "#".into()) }
        }
        "type" => {
            if e.is_dir() {
                (0, "Folders".into())
            } else {
                let label = crate::icons::type_label(e);
                (1 + label.bytes().next().map_or(0, u32::from), label)
            }
        }
        "modified" | "created" => {
            let (n, t) = day(if group == "created" { e.created_ms } else { e.modified_ms });
            (n, t.into())
        }
        "size" => match e.size {
            _ if e.is_dir() => (0, "Folders".into()),
            0 => (1, "Empty".into()),
            n if n < 16 * 1024 => (2, "Tiny (< 16 KB)".into()),
            n if n < 1024 * 1024 => (3, "Small (< 1 MB)".into()),
            n if n < 128 * 1024 * 1024 => (4, "Medium (< 128 MB)".into()),
            n if n < 1024 * 1024 * 1024 => (5, "Large (< 1 GB)".into()),
            _ => (6, "Huge (\u{2265} 1 GB)".into()),
        },
        "year" | "month" | "day" => {
            let d = local(e.modified_ms)?;
            let (key, text) = match group {
                "year" => (d.year() as u32, d.format("%Y").to_string()),
                "month" => (d.year() as u32 * 12 + d.month(), d.format("%B %Y").to_string()),
                _ => (d.num_days_from_ce() as u32, d.format("%-d %B %Y").to_string()),
            };
            // (newest first)
            (u32::MAX - key, text)
        }
        "tag" => {
            if i.tagged { (0, "Travel".into()) } else { (1, "Untagged".into()) }
        }
        _ => return None,
    })
}

/// A line of a list.
#[derive(Debug, Clone)]
pub enum Line {
    Heading(String),
    Item(Item),
}

/// The items with their group headings between them; the order inside a group is the list's.
pub fn lines(items: Vec<Item>, group: &str, now: i64) -> Vec<Line> {
    let mut keyed: Vec<(Option<(u32, String)>, Item)> = items.into_iter().map(|i| (group_of(group, &i, now), i)).collect();
    keyed.sort_by_key(|(k, _)| k.as_ref().map_or(0, |k| k.0));
    let mut out = Vec::new();
    let mut last: Option<String> = None;
    for (k, i) in keyed {
        if let Some((_, text)) = k
            && last.as_ref() != Some(&text)
        {
            out.push(Line::Heading(text.clone()));
            last = Some(text);
        }
        out.push(Line::Item(i));
    }
    out
}

fn local(ms: i64) -> Option<chrono::DateTime<Local>> {
    Local.timestamp_millis_opt(ms).single()
}

/// A file time as `date_format` writes it. `iso`: the theme writes ISO dates where the application's own style applies.
pub fn date_text(ms: i64, pref: DatePref, iso: bool, now: i64) -> String {
    let Some(d) = local(ms) else { return String::new() };
    match pref {
        DatePref::System => rf_core::format::datetime_full(ms),
        DatePref::Application if !iso => match local(now).map(|n| (n.date_naive() - d.date_naive()).num_days()) {
            Some(0) => format!("Today, {}", d.format("%H:%M")),
            Some(1) => format!("Yesterday, {}", d.format("%H:%M")),
            _ => d.format("%-d %b %Y").to_string(),
        },
        _ => d.format("%Y-%m-%d %H:%M").to_string(),
    }
}

/// A size in powers of 1024, or of 1000.
pub fn size_text(bytes: u64, decimal: bool) -> String {
    let base: f64 = if decimal { 1000.0 } else { 1024.0 };
    if (bytes as f64) < base {
        return format!("{bytes} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let (mut v, mut u) = (bytes as f64 / base, 0);
    while v >= base && u < units.len() - 1 {
        v /= base;
        u += 1;
    }
    if v >= 100.0 { format!("{v:.0} {}", units[u]) } else { format!("{v:.1} {}", units[u]) }
}

pub fn shown_name(e: &Entry, show_ext: bool) -> Arc<str> {
    if show_ext || e.is_dir() || e.ext.is_empty() {
        return e.name.clone();
    }
    match e.name.rfind('.') {
        Some(i) if i > 0 => e.name[..i].into(),
        _ => e.name.clone(),
    }
}

/// The list's layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Details,
    Grid,
    Columns,
}

/// The layout `default_view` gives a folder: Adaptive shows a folder of pictures as a grid.
pub fn layout_of(s: &Settings, dir: Dir) -> Layout {
    match s.default_view {
        DefaultView::Details => Layout::Details,
        DefaultView::Grid => Layout::Grid,
        DefaultView::Columns => Layout::Columns,
        DefaultView::Adaptive if dir == Dir::Photos => Layout::Grid,
        DefaultView::Adaptive => Layout::Details,
    }
}

/// The situation a pointed-at setting needs so that its effect can be seen.
#[derive(Debug, Clone, Default)]
pub struct Scenario {
    pub dir: Dir,
    pub selected: Vec<&'static str>,
    /// The layout this setting is only seen in.
    pub layout: Option<Layout>,
    /// Hidden items are listed although `show_hidden` is off (the system files' switch needs them).
    pub show_hidden: bool,
    pub dual: bool,
    /// Sidebar and preview step aside: every column is to fit.
    pub roomy: bool,
    /// The sidebar gives up its usual places so that its lower sections fit.
    pub sidebar_first: bool,
    /// Items the list scrolls to.
    pub want: Vec<&'static str>,
    /// Folder sizes as if they were measured (the size on disk is only seen then).
    pub folder_sizes: bool,
    /// The folder tree although `sidebar_tree` is off (following is only seen in it).
    pub tree: bool,
    pub checkboxes: Vec<&'static str>,
}

/// `keys`: the fields of the setting pointed at (empty: none).
pub fn scenario(keys: &[&str]) -> Scenario {
    let mut sc = Scenario { selected: vec!["notes.md"], ..Default::default() };
    for k in keys {
        match *k {
            "columns" => {
                sc.layout = Some(Layout::Details);
                sc.roomy = true;
            }
            "default_view" => {
                sc.dir = Dir::Photos;
                sc.selected = vec!["beach.jpg"];
            }
            "show_thumbnails" => {
                sc.dir = Dir::Photos;
                sc.layout = Some(Layout::Grid);
                sc.selected = vec!["beach.jpg"];
            }
            "date_format" => {
                sc.layout = Some(Layout::Details);
                sc.roomy = true;
            }
            "decimal_sizes" | "calculate_folder_sizes" | "default_sort" | "default_sort_desc" => sc.layout = Some(Layout::Details),
            "folder_size_on_disk" => {
                sc.layout = Some(Layout::Details);
                sc.folder_sizes = true;
            }
            "show_system_files" => {
                sc.show_hidden = true;
                sc.want = vec!["desktop.ini"];
            }
            "show_hidden" => sc.want = vec!["old-draft.tmp"],
            "show_dot_files" => sc.want = vec![".env"],
            "hide_ignored" => sc.want = vec!["target"],
            "git_marks" => sc.want = vec!["packing-list.txt", "notes.md"],
            "secret_marks" => sc.want = vec!["server.pem"],
            "fresh_tint" => {
                sc.selected = Vec::new();
                sc.want = vec!["notes.md"];
            }
            "show_overlays" => sc.want = vec!["budget-2026.xlsx"],
            "show_extensions" => sc.want = vec!["trail.jpg"],
            "show_checkboxes" => {
                sc.selected = vec!["notes.md", "packing-list.txt"];
                sc.checkboxes = sc.selected.clone();
                sc.want = vec!["notes.md"];
            }
            "selection_details" | "show_token_estimate" => sc.selected = vec!["notes.md", "packing-list.txt", "trail.jpg"],
            "preview_open" | "preview_position" | "preview_details" => sc.selected = vec!["trail.jpg"],
            "dual_pane_vertical" => sc.dual = true,
            "sidebar_hidden" | "show_libraries" | "hidden_drives" | "sidebar_tree" => sc.sidebar_first = true,
            "sidebar_tree_follow" => {
                sc.sidebar_first = true;
                sc.tree = true;
            }
            "double_click_up" | "select_previous_on_up" => {
                sc.dir = Dir::Notes;
                sc.selected = Vec::new();
            }
            "single_click" | "open_folders_in_new_tab" | "focus_new_tab" | "select_on_hover" | "type_to_filter" | "new_tab_opens" => sc.selected = Vec::new(),
            _ => {}
        }
    }
    sc
}

/// Where the drawn pointer goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    Rest,
    Item(&'static str),
    /// The empty room under the list.
    Blank,
    NewTab,
    Up,
}

/// One moment of the loop that acts a setting out.
#[derive(Debug, Clone, PartialEq)]
pub struct Act {
    pub to: Anchor,
    /// The way from the rest place to `to`, 0..=1.
    pub way: f32,
    pub click: bool,
    pub dir: Option<Dir>,
    pub selected: Option<Vec<&'static str>>,
    pub hover: Option<&'static str>,
    pub new_tab: Option<Dir>,
    pub switch_tab: bool,
    pub typed: &'static str,
    /// Milliseconds until the picture changes again.
    pub next_ms: u64,
}

const LOOP: u64 = 4600;
const MOVE: u64 = 900;
const CLICK: u64 = 220;
/// Where the loop stands when nothing may move: the result.
pub const END: u64 = 2600;

/// The setting among `keys` that the pointer can show.
pub fn behaviour(keys: &[&str]) -> Option<&'static str> {
    ["single_click", "open_folders_in_new_tab", "select_on_hover", "double_click_up", "select_previous_on_up", "type_to_filter", "focus_new_tab", "new_tab_opens"].into_iter().find(|b| keys.contains(b))
}

/// The moment `t` (milliseconds) of the loop that shows what `key` does under `s`.
pub fn act(key: &str, s: &Settings, t: u64) -> Act {
    let t = t % LOOP;
    let to = match key {
        "double_click_up" => Anchor::Blank,
        "select_previous_on_up" => Anchor::Up,
        "new_tab_opens" => Anchor::NewTab,
        "type_to_filter" => Anchor::Rest,
        "select_on_hover" => Anchor::Item("receipts"),
        _ => Anchor::Item("holiday-photos"),
    };
    let raw = (t as f32 / MOVE as f32).min(1.0);
    let mut a = Act { to, way: raw * raw * (3.0 - 2.0 * raw), click: false, dir: None, selected: None, hover: None, new_tab: None, switch_tab: false, typed: "", next_ms: 33 };
    // the next moment something changes, once the pointer has arrived
    let next = |marks: &[u64]| marks.iter().copied().find(|m| *m > t).unwrap_or(LOOP) - t;
    if t < MOVE {
        return a;
    }
    let (first, second, done) = (MOVE, MOVE + 2 * CLICK, MOVE + 3 * CLICK);
    let clicking = |at: u64| (at..at + CLICK).contains(&t);
    a.next_ms = next(&[first + CLICK, second, done, END + 1000]);
    a.hover = match to {
        Anchor::Item(n) => Some(n),
        _ => None,
    };
    match key {
        "single_click" => {
            let single = s.single_click != ClickPref::Never;
            a.click = clicking(first) || (!single && clicking(second));
            a.selected = Some(vec!["holiday-photos"]);
            if single || t >= second {
                a.dir = Some(Dir::Photos);
                a.selected = Some(Vec::new());
                a.hover = None;
            }
        }
        "open_folders_in_new_tab" | "focus_new_tab" => {
            let ctrl = key == "focus_new_tab";
            a.click = clicking(first) || (!ctrl && clicking(second));
            a.selected = Some(vec!["holiday-photos"]);
            if t >= if ctrl { first + CLICK } else { done } {
                if ctrl || s.open_folders_in_new_tab {
                    a.new_tab = Some(Dir::Photos);
                    a.switch_tab = !ctrl || s.focus_new_tab;
                    if a.switch_tab {
                        a.selected = Some(Vec::new());
                        a.hover = None;
                    }
                } else {
                    a.dir = Some(Dir::Photos);
                    a.selected = Some(Vec::new());
                    a.hover = None;
                }
            }
        }
        "new_tab_opens" => {
            a.click = clicking(first);
            if t >= first + CLICK {
                a.new_tab = Some(if s.new_tab_opens == NewTabOpens::Home { Dir::Home } else { Dir::Trip });
                a.switch_tab = true;
            }
        }
        "double_click_up" => {
            a.click = clicking(first) || clicking(second);
            if t >= done && s.double_click_up {
                a.dir = Some(Dir::Trip);
            }
        }
        "select_previous_on_up" => {
            a.click = clicking(first);
            if t >= first + CLICK {
                a.dir = Some(Dir::Trip);
                a.selected = Some(if s.select_previous_on_up { vec!["notes"] } else { Vec::new() });
            }
        }
        "select_on_hover" => {
            a.next_ms = next(&[MOVE + 500, END + 1000]);
            a.selected = Some(if s.select_on_hover && t >= MOVE + 500 { vec!["receipts"] } else { Vec::new() });
        }
        "type_to_filter" => {
            let (one, two) = (MOVE, MOVE + 450);
            a.next_ms = next(&[two, END + 1000]);
            a.typed = if t >= two { "pa" } else if t >= one { "p" } else { "" };
            a.selected = Some(if s.type_to_filter { Vec::new() } else { vec!["packing-list.txt"] });
        }
        _ => {}
    }
    a
}

/// Is `key` the sort key of this column.
pub fn sorts(s: &Settings, key: SortKey) -> bool {
    s.default_sort == key
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_790_000_000_000;

    fn names(s: &Settings, hidden: bool) -> Vec<String> {
        visible(Dir::Trip, s, "", hidden, NOW).iter().map(|i| i.name().to_string()).collect()
    }

    #[test]
    fn hidden_system_dot_and_ignored_items_follow_their_switches() {
        let mut s = Settings { show_hidden: false, show_system_files: false, show_dot_files: false, hide_ignored: false, ..Default::default() };
        let off = names(&s, s.show_hidden);
        assert!(!off.iter().any(|n| n == ".env" || n == ".git" || n == "desktop.ini" || n == "old-draft.tmp"));
        assert!(off.iter().any(|n| n == "target"));
        s.hide_ignored = true;
        assert!(!names(&s, false).iter().any(|n| n == "target"));
        assert_eq!(ignored_hidden(Dir::Trip, &s, NOW), 1);
        let hidden = names(&s, true);
        assert!(hidden.iter().any(|n| n == "old-draft.tmp") && !hidden.iter().any(|n| n == "desktop.ini"));
        s.show_system_files = true;
        assert!(names(&s, true).iter().any(|n| n == "desktop.ini"));
    }

    #[test]
    fn folders_and_files_first_and_the_direction() {
        let mut s = Settings { folders_first: true, default_sort: SortKey::Size, default_sort_desc: true, ..Default::default() };
        let v = visible(Dir::Trip, &s, "", false, NOW);
        assert!(v[0].entry.is_dir());
        assert_eq!(v.iter().find(|i| !i.entry.is_dir()).map(Item::name), Some("maps-backup.zip"));
        s.folders_first = false;
        s.files_first = true;
        assert!(!visible(Dir::Trip, &s, "", false, NOW)[0].entry.is_dir());
    }

    #[test]
    fn groups_put_a_heading_before_each_run() {
        let v = visible(Dir::Trip, &Settings::default(), "", false, NOW);
        let n = v.len();
        assert_eq!(lines(v.clone(), "none", NOW).len(), n);
        let grouped = lines(v, "size", NOW);
        assert!(matches!(&grouped[0], Line::Heading(h) if h == "Folders"));
        assert!(grouped.len() > n);
    }

    #[test]
    fn date_and_size_texts() {
        assert_eq!(size_text(1_520_000_000, false), "1.4 GB");
        assert_eq!(size_text(1_520_000_000, true), "1.5 GB");
        assert_eq!(size_text(512, false), "512 B");
        assert!(date_text(NOW, DatePref::Application, false, NOW).starts_with("Today, "));
        assert_eq!(date_text(NOW, DatePref::Application, true, NOW).len(), "2026-01-01 00:00".len());
        assert_eq!(date_text(NOW, DatePref::Universal, false, NOW).len(), 16);
        let e = contents(Dir::Trip, NOW);
        assert_eq!(&*shown_name(&e.iter().find(|i| i.name() == "trail.jpg").unwrap().entry, false), "trail");
    }

    #[test]
    fn the_acted_result_follows_the_setting() {
        let mut s = Settings { double_click_up: true, select_previous_on_up: false, new_tab_opens: NewTabOpens::Current, ..Default::default() };
        assert_eq!(act("double_click_up", &s, END).dir, Some(Dir::Trip));
        s.double_click_up = false;
        assert_eq!(act("double_click_up", &s, END).dir, None);
        assert_eq!(act("select_previous_on_up", &s, END).selected, Some(Vec::new()));
        assert_eq!(act("new_tab_opens", &s, END).new_tab, Some(Dir::Trip));
        assert_eq!(act("open_folders_in_new_tab", &s, 0).new_tab, None);
        assert_eq!(behaviour(&["show_hidden"]), None);
        assert_eq!(behaviour(&["single_click"]), Some("single_click"));
    }
}
