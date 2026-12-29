//! One tab's content: a location, its listing, selection, and the details view.
//!
//! Listing runs on a dedicated thread and streams batches back; the UI thread only
//! merges batches and paints. Navigating away cancels the in-flight listing.

use crate::t;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::copy_path::CopyPathKind;
use rf_core::entry::Filter;
use rf_core::{Entry, History, Location, SortDir, SortKey, SortSpec, format};

use crate::actions::*;
use crate::icons::{self, Category};
use crate::image_cache::ImageCache;
use crate::menu_model::{MenuContext, MenuPlace, Slot};
use crate::places::{self, Places};
use crate::theme::{self, Palette};

/// Details columns that are as wide as what they show.
pub(crate) mod after_delete;
mod auto_cols;
/// Columns for any Windows property (the "Diğer sütunlar…" columns).
pub(crate) mod prop_cols;
/// Sorting by tag, by path and by sync state.
pub(crate) mod sort_ext;
/// Ghost rows: files an agent session deleted since the last commit, shown faint under the list (display only).
mod ghosts;

mod update;
mod virtual_rows;
use update::*;
/// Views and new listings made off the UI thread, and putting them in place.
mod view_job;
use view_job::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Details,
    Grid,
    /// Finder-style Miller columns.
    Columns,
}

/// Look of the grid view (Files: Grid, Cards, List).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GridStyle {
    #[default]
    Tiles,
    /// Wide tiles with type and size next to the picture.
    Cards,
    /// Small icon + name, many per row.
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    None,
    Type,
    Modified,
    Size,
    Name,
    Created,
    /// The modified date by calendar year / month / day (newest first).
    Year,
    Month,
    Day,
    /// The item's first tag (needs the tag store: computed on the UI thread only).
    Tag,
    /// The folder the item is in (search results).
    Folder,
    /// The value of a Windows property column (not in `ALL`: it is not remembered with a folder's layout, the
    /// property is not part of it). Needs the values read first, so the groups come from the property state.
    Property,
}

impl GroupBy {
    /// Stored in folder layouts and (by name) in the settings.
    pub const ALL: [(GroupBy, &'static str); 11] = [
        (GroupBy::None, "none"),
        (GroupBy::Name, "name"),
        (GroupBy::Type, "type"),
        (GroupBy::Modified, "modified"),
        (GroupBy::Size, "size"),
        (GroupBy::Created, "created"),
        (GroupBy::Year, "year"),
        (GroupBy::Month, "month"),
        (GroupBy::Day, "day"),
        (GroupBy::Tag, "tag"),
        (GroupBy::Folder, "folder"),
    ];

    pub fn index(self) -> u8 {
        Self::ALL.iter().position(|(g, _)| *g == self).unwrap_or(0) as u8
    }

    pub fn from_index(i: u8) -> GroupBy {
        Self::ALL.get(i as usize).map_or(GroupBy::None, |(g, _)| *g)
    }

    /// Keys that need more than the entry itself (see [`view_from_sorted`]'s `extra`).
    fn needs_extra(self) -> bool {
        matches!(self, GroupBy::Tag | GroupBy::Folder | GroupBy::Property)
    }
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// "Today / yesterday / this week ..." of a time.
fn relative_day(ms: i64, now: chrono::DateTime<chrono::Local>) -> (u32, String) {
    use chrono::{Datelike, TimeZone};
    let Some(t) = chrono::Local.timestamp_millis_opt(ms).single().filter(|_| ms > 0) else {
        return (6, "Unknown".into());
    };
    let days = (now.date_naive() - t.date_naive()).num_days();
    match days {
        d if d <= 0 => (0, "Today".into()),
        1 => (1, "Yesterday".into()),
        d if d < 7 && t.iso_week() == now.iso_week() => (2, "This week".into()),
        _ if t.year() == now.year() && t.month() == now.month() => (3, "This month".into()),
        _ if t.year() == now.year() => (4, "This year".into()),
        _ => (5, "Older".into()),
    }
}

/// The calendar year, month or day of a time; the order puts the newest first.
fn calendar_key(g: GroupBy, ms: i64) -> (u32, String) {
    use chrono::{Datelike, TimeZone};
    let Some(t) = chrono::Local.timestamp_millis_opt(ms).single().filter(|_| ms > 0) else {
        return (u32::MAX, "Unknown".into());
    };
    let (y, m, d) = (t.year().clamp(0, 9999) as u32, t.month(), t.day());
    match g {
        GroupBy::Year => (10_000 - y, y.to_string()),
        GroupBy::Month => ((10_000 - y) * 12 + (12 - m), format!("{} {y}", crate::i18n::t(MONTHS[(m as usize - 1).min(11)]))),
        _ => ((10_000 - y) * 372 + (12 - m) * 31 + (31 - d), format::datetime_full(ms).split(' ').next().unwrap_or_default().to_string()),
    }
}

/// One line of the GROUPED Grid (issue 130: "grouping is only drawn in the Details view"). The list draws lines of one height,
/// so the grouped Grid is made of slices one group header high: a header is one slice, a row of tiles spans `grid_slices().0`
/// of them, each slice showing its part of the row.
#[derive(Clone, Debug, PartialEq)]
enum GridUnit {
    Header(SharedString, usize),
    /// Part `part` of the row of tiles `start..start + len` (visible indices).
    Tiles { start: usize, len: usize, part: usize },
}

/// The grouped Grid's lines from the grouped rows: each group's items in rows of `cols` tiles of `slices` slices each. Also, for
/// every visible index, the line its row of tiles starts at.
/// [`FolderView::cell_hover`]'s count: the tile `vi` and over how many of its slices the pointer is told to be.
fn grid_hover_step(now: Option<(usize, u32)>, vi: usize, on: bool) -> Option<(usize, u32)> {
    match (on, now) {
        (true, Some((h, n))) if h == vi => Some((vi, n + 1)),
        (true, _) => Some((vi, 1)),
        (false, Some((h, n))) if h == vi => (n > 1).then(|| (vi, n - 1)),
        (false, other) => other,
    }
}

fn grid_units(rows: &[Row], cols: usize, slices: usize) -> (Vec<GridUnit>, Vec<usize>) {
    let (cols, slices) = (cols.max(1), slices.max(1));
    let (mut units, mut first_of_vi) = (Vec::new(), Vec::new());
    let flush = |units: &mut Vec<GridUnit>, first_of_vi: &mut Vec<usize>, start: usize, end: usize| {
        let mut s = start;
        while s < end {
            let len = cols.min(end - s);
            let first = units.len();
            first_of_vi.extend(std::iter::repeat_n(first, len));
            units.extend((0..slices).map(|part| GridUnit::Tiles { start: s, len, part }));
            s += len;
        }
    };
    let mut run: Option<(usize, usize)> = None;
    for r in rows {
        match r {
            Row::Header(label, n) => {
                if let Some((a, b)) = run.take() {
                    flush(&mut units, &mut first_of_vi, a, b);
                }
                units.push(GridUnit::Header(label.clone(), *n));
            }
            Row::Item(vi) => {
                run = Some(match run {
                    Some((a, _)) => (a, vi + 1),
                    None => (*vi, vi + 1),
                });
            }
        }
    }
    if let Some((a, b)) = run {
        flush(&mut units, &mut first_of_vi, a, b);
    }
    (units, first_of_vi)
}

/// A line of the details list when grouping is on.
#[derive(Clone)]
enum Row {
    Header(SharedString, usize),
    Item(usize),
}

fn group_key(g: GroupBy, e: &Entry, now: chrono::DateTime<chrono::Local>) -> (u32, String) {
    match g {
        GroupBy::None | GroupBy::Tag | GroupBy::Folder | GroupBy::Property => (0, String::new()),
        GroupBy::Created => relative_day(e.created_ms, now),
        GroupBy::Year | GroupBy::Month | GroupBy::Day => calendar_key(g, e.modified_ms),
        GroupBy::Type => {
            if e.is_dir() { (0, "Folders".into()) } else { (1, icons::type_label(e)) }
        }
        GroupBy::Modified => relative_day(e.modified_ms, now),
        GroupBy::Size => {
            if e.is_dir() {
                return (0, "Folders".into());
            }
            match e.size {
                0 => (1, "Empty".into()),
                s if s < 16 * 1024 => (2, "Tiny (< 16 KB)".into()),
                s if s < 1024 * 1024 => (3, "Small (< 1 MB)".into()),
                s if s < 128 * 1024 * 1024 => (4, "Medium (< 128 MB)".into()),
                s if s < 1024 * 1024 * 1024 => (5, "Large (< 1 GB)".into()),
                _ => (6, "Huge (≥ 1 GB)".into()),
            }
        }
        GroupBy::Name => {
            let c = e.name.chars().next().unwrap_or('#');
            if c.is_alphabetic() {
                let up: String = c.to_uppercase().collect();
                (1, up)
            } else {
                (0, "#".into())
            }
        }
    }
}

struct Marquee {
    start: Point<Pixels>,
    cur: Point<Pixels>,
    base: HashSet<u32>,
}

/// The lists of items a name filter narrows: folders, search results, servers, libraries, tags and shell folders.
fn typing_can_filter(loc: &Location) -> bool {
    loc.path().is_some() || matches!(loc, Location::Remote(_) | Location::RemoteSearch { .. } | Location::Library { .. } | Location::Tag(_) | Location::Shell { .. })
}

/// What F5 keeps of a list that is loaded from the start (a search, a tag, a library, a phone folder): the selected items and the
/// cursor, each by its folder and name, and how far the list was scrolled.
struct KeptPlace {
    selected: HashSet<(String, String)>,
    cursor: Option<(String, String)>,
    offset: Point<Pixels>,
}

pub enum FolderEvent {
    OpenInNewTab(Location),
    BulkRename(Vec<PathBuf>),
    /// Right-click on a tile or row of the Home page (`true`: a folder or drive).
    HomeMenu(PathBuf, bool),
    /// Right-click on a device or network tile of the Home page.
    PlaceMenu(Location),
    /// Right-click on a saved server on the Servers page (by its name), or on one of its bookmarks (name, path).
    ServerMenu(String),
    ServerBookmarkMenu(String, String),
    AddToShelf(Vec<PathBuf>),
    /// Dual pane: copy/move the items into the other pane's folder.
    ToOtherPane(leaf_sys::fileops::Transfer, Vec<PathBuf>),
    /// Dual pane: items of a server into the other pane's folder (downloaded to a local one; copied, or with `true` moved,
    /// to a folder on a server).
    DownloadToOtherPane(Vec<(rf_core::vpath::VPath, bool)>, bool),
    /// "Copy to..." in a folder on a server (the workspace knows the other pane's folder to offer).
    CopyRemoteTo(Vec<(rf_core::vpath::VPath, bool)>),
    /// Dual pane: show a folder in the other pane.
    OpenInOtherPane(Location),
    OpenInNewWindow(Location),
    /// Space / Esc: open or close Quick Look for the focused item.
    QuickLook,
    /// Browsing into a protected archive: (archive, the given password was wrong).
    NeedPassword(PathBuf, bool),
    /// Settings → "Typing filters this folder": a letter typed in the list opens the filter bar with it (issue 106).
    StartFilter(String),
    /// In the Open / Save window ([`FolderView::picking`]): these files were double-clicked, or Enter was pressed (none: whatever is selected).
    Pick(#[cfg_attr(windows, allow(dead_code))] Vec<PathBuf>),
    /// As `Pick`, for a file on a server.
    PickRemote(#[cfg_attr(windows, allow(dead_code))] rf_core::vpath::VPath),
    /// The same window: Escape in the list.
    PickCancel,
}

/// Details columns shown right now (see `FolderView::visible_cols`).
#[derive(Clone, Copy)]
struct Cols {
    modified: bool,
    created: bool,
    kind: bool,
    size: bool,
    tags: bool,
    git: bool,
    sync: bool,
    /// commit message, author, date, hash
    commit: [bool; 4],
    /// Unix permissions and owner (a fixed width, `PERMS_COL_W`).
    perms: bool,
}

/// The names have this much (or the width they were dragged to, when that is less) before the other columns get room they do not need.
const NAME_EASY: f32 = 300.;
/// The width of the permissions column.
const PERMS_COL_W: f32 = 170.;
/// How long the status bar says what was just done.
const NOTE_FOR: std::time::Duration = std::time::Duration::from_secs(8);

/// Whether the name filter or the type bar, and nothing else, keeps `e` out of the list.
fn hidden_by_filter(filter: &rf_core::entry::Filter, e: &Entry) -> bool {
    if filter.accepts(e) {
        return false;
    }
    let mut without = filter.clone();
    without.query.clear();
    without.kind = None;
    without.accepts(e)
}

/// The Name column's index for the column drag (the other columns are 0..11, see `col_widths`).
const NAME_COL: usize = 11;

/// Drag payload of a details-header column edge.
#[derive(Clone)]
struct ColumnResize;
struct ColumnGhost;
impl Render for ColumnGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Quick Look is showing (Esc closes it instead of clearing the selection).
pub static QUICK_LOOK_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Filter + sort + grouping result, computable on any thread.
struct View {
    visible: Vec<u32>,
    /// Every entry in sort order (filter applied after): a filter change reuses it, no sort.
    sorted: Arc<Vec<u32>>,
    rows: Vec<Row>,
    row_of_vi: Vec<usize>,
    /// What it was computed with (discarded if the user changed any of these meanwhile).
    spec: (Filter, SortSpec, GroupBy),
    len: usize,
}

fn compute_view(entries: &[Entry], filter: &Filter, sort: SortSpec, group: GroupBy, extra: Extra) -> View {
    compute_view_ranked(entries, filter, sort, group, extra, None)
}

/// [`compute_view`] for the sort keys that sort by a rank made beforehand (tag, path: see
/// `sort_ext`). Without the ranks the view is sorted by name and says so in its `spec` (it is
/// then not taken for the view of the wanted sort).
fn compute_view_ranked(entries: &[Entry], filter: &Filter, sort: SortSpec, group: GroupBy, extra: Extra, ranks: Option<&[u32]>) -> View {
    let mut all: Vec<u32> = (0..entries.len() as u32).collect();
    let sort = if sort.key.needs_ranks() && ranks.is_none() { SortSpec { key: SortKey::Name, ..sort } } else { sort };
    match ranks {
        Some(r) => sort.sort_indices_ranked(entries, r, &mut all),
        None => sort.sort_indices(entries, &mut all),
    }
    view_from_sorted(entries, Arc::new(all), filter, sort, group, extra)
}

/// The group of an entry (by its index) for the keys the entry alone can't give: its tag, its
/// folder. Without it such a grouping puts everything in one nameless group.
type Extra<'a> = Option<&'a dyn Fn(u32) -> (u32, String)>;

/// [`compute_view`] from entries already in sort order: filtering only (typing in the filter
/// box of a 100,000-file folder costs a pass over the names, not a sort per keystroke).
fn view_from_sorted(entries: &[Entry], sorted: Arc<Vec<u32>>, filter: &Filter, sort: SortSpec, group: GroupBy, extra: Extra) -> View {
    let mut v: Vec<u32> = sorted.iter().copied().filter(|&i| filter.accepts(&entries[i as usize])).collect();
    let mut rows = Vec::new();
    let mut row_of_vi = Vec::new();
    if group != GroupBy::None {
        let now = chrono::Local::now();
        let keys: std::collections::HashMap<u32, (u32, String)> = v
            .iter()
            .map(|&i| match extra {
                Some(f) if group.needs_extra() => (i, f(i)),
                _ => (i, group_key(group, &entries[i as usize], now)),
            })
            .collect();
        // stable: keeps the sort order inside each group
        v.sort_by(|a, b| keys[a].cmp(&keys[b]));
        let mut current: Option<&(u32, String)> = None;
        let mut header_ix = 0;
        row_of_vi = Vec::with_capacity(v.len());
        for (vi, i) in v.iter().enumerate() {
            let k = &keys[i];
            if current != Some(k) {
                current = Some(k);
                header_ix = rows.len();
                rows.push(Row::Header(k.1.clone().into(), 0));
            }
            if let Row::Header(_, n) = &mut rows[header_ix] {
                *n += 1;
            }
            row_of_vi.push(rows.len());
            rows.push(Row::Item(vi));
        }
    }
    View { visible: v, sorted, rows, row_of_vi, spec: (filter.clone(), sort, group), len: entries.len() }
}

enum Msg {
    Batch(Vec<Entry>),
    /// Final sorted view computed on the listing thread (keeps big sorts off the UI thread).
    View(View),
    /// Hits of a search on a server: entries plus the folder on the server of each.
    RemoteHits(Vec<Entry>, Vec<rf_core::vpath::VPath>),
    /// Search hits: entries plus their parent folders.
    Hits(Vec<Entry>, Vec<Arc<std::path::Path>>),
    /// Search in file contents: the first matching line of each hit (path, line number, text).
    Lines(Vec<(PathBuf, usize, String)>),
    /// Shell folder items (a phone, Network…): entries plus what the shell knows about each.
    Shell(Vec<Entry>, Vec<leaf_sys::shellfolder::ShellChild>),
    /// The shell's own name for the folder being listed.
    ShellName(String),
    /// What a search is doing now, shown while it runs (the owner, issue 67: "bu adımları ui'da gösterelim de kullanıcıya. sonra
    /// yavaş demesinler").
    Stage(SearchStage),
    /// The search stopped at this many hits.
    Cut(usize),
    Done(Result<usize, String>),
}

/// The step a search is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchStage {
    /// leaf's own name index.
    Index,
    /// Windows Search (names and contents) is asked.
    Windows,
    /// Windows Search did not answer: the disk is walked instead.
    WindowsSilent,
    /// The disk is walked (no index covers the folder).
    Walk,
    /// Files are read for the text (search in file contents).
    Contents,
    /// A search below a folder on a server.
    Server,
}

impl SearchStage {
    pub(crate) fn text(self) -> &'static str {
        match self {
            SearchStage::Index => crate::t!("Searching the index…"),
            SearchStage::Windows => crate::t!("Asking Windows Search…"),
            SearchStage::WindowsSilent => crate::t!("Windows Search did not answer, scanning the disk…"),
            SearchStage::Walk => crate::t!("Scanning the disk…"),
            SearchStage::Contents => crate::t!("Reading files…"),
            SearchStage::Server => crate::t!("Searching on the server…"),
        }
    }
}

/// A folder's size in the Size column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirSize {
    /// Being measured: bytes counted so far.
    Partial(u64),
    Done(leaf_sys::foldersize::FolderSize),
}

impl From<leaf_sys::foldersize::SizeState> for DirSize {
    fn from(s: leaf_sys::foldersize::SizeState) -> Self {
        match s {
            leaf_sys::foldersize::SizeState::Partial(b) => DirSize::Partial(b),
            // a size remembered from the last run stands in until the new measurement ends; the
            // fresh value then replaces it without any marking
            leaf_sys::foldersize::SizeState::Provisional(s) | leaf_sys::foldersize::SizeState::Done(s) => DirSize::Done(s),
        }
    }
}

impl DirSize {
    /// "…" until something is counted, then the running total with "…", then the size.
    pub(crate) fn text(self, on_disk: bool) -> String {
        match self {
            DirSize::Partial(0) => "…".into(),
            DirSize::Partial(b) => format!("{}…", format::size(b)),
            DirSize::Done(s) => format::size(Self::bytes(s, on_disk)),
        }
    }

    /// The size to show and sort by; without a known cluster size the logical size stands in.
    fn bytes(s: leaf_sys::foldersize::FolderSize, on_disk: bool) -> u64 {
        if on_disk { s.allocated.unwrap_or(s.bytes) } else { s.bytes }
    }
}

pub struct FolderView {
    pub history: History,
    /// Set by the workspace while this view is one of two panes.
    pub(crate) dual: bool,
    /// The list of the Open / Save window (`file_chooser.rs`): it stays among this PC's folders, and a file is picked, not opened.
    pub(crate) picking: bool,
    /// Set by the workspace: this is the pane that owns the settings page's glass lens (the focused pane, when it shows Settings). The
    /// other pane of a split tab that shows Settings too keeps the flat selection fill, so two panes never fight over one lens slot.
    pub(crate) lens_owner: bool,
    /// (library file, default save folder) of the library being shown (paste/new item target).
    pub(crate) library_save: Option<(PathBuf, PathBuf)>,
    pub(crate) places: Entity<Places>,
    pub(crate) images: Entity<ImageCache>,
    pub view_mode: ViewMode,
    grid_cols: usize,
    /// Index into GRID_SIZES.
    grid_size: u8,
    /// Index into ROW_SIZES (Details row height), the "Size" slider in Details.
    row_size: u8,
    /// Column resize in progress: (column, mouse x at start, width at start), live widths.
    col_drag: Option<(usize, f32, f32)>,
    col_live: Option<[f32; 11]>,
    /// The grouped Grid's lines and, per visible index, the line its row of tiles starts at; with what they were made for (rows,
    /// visible items, columns, slices per row).
    grid_units: std::rc::Rc<(Vec<GridUnit>, Vec<usize>)>,
    grid_units_for: (usize, usize, usize, usize),
    /// The Name column's width while a divider is dragged (`NAME_COL`), before it is saved.
    name_live: Option<f32>,
    /// At the start of a column drag: the Name column's width and the room left over at the right end.
    drag_room: (f32, f32),
    /// The columns dragged since the last save, one bit each: only these get a stored width (the others stay automatic).
    col_dragged: u16,
    col_save_gen: u64,
    /// What the automatic columns measure in this listing, and what that measurement was made for (`auto_cols.rs`).
    auto_cols: auto_cols::AutoCols,
    auto_key: Option<auto_cols::Key>,
    pub(crate) grid_style: GridStyle,
    pub(crate) content_width: Pixels,
    /// Shared with the background jobs that make views from it; changed in place through `Arc::make_mut`.
    pub(crate) entries: Arc<Vec<Entry>>,
    /// Search mode only: parent folder of each entry (aligned with `entries`).
    parents: Vec<Arc<std::path::Path>>,
    /// A search on a server only: the folder of each entry (aligned with `entries`; `parents` stays empty, so no entry has a
    /// path of this PC).
    pub(crate) remote_parents: Vec<rf_core::vpath::VPath>,
    /// Items on a server leaf just changed, and where each is now (`None`: gone): the rows of a search there follow.
    pub(crate) remote_touched: Vec<(rf_core::vpath::VPath, Option<rf_core::vpath::VPath>)>,
    /// Search in file contents: the matching line shown for each hit, by full path.
    hit_lines: std::collections::HashMap<PathBuf, (usize, String)>,
    /// Shell folders only: what the shell knows about each entry (aligned with `entries`).
    pub(crate) shell_items: Vec<leaf_sys::shellfolder::ShellChild>,
    /// Shell folders only: the shell's name for the folder (when the location carries none).
    shell_title: Option<String>,
    /// The step of the search under way (`Msg::Stage`), cleared when it is done.
    pub(crate) search_stage: Option<SearchStage>,
    /// The search stopped at this many hits: there are more than are listed.
    pub(crate) search_cut: Option<usize>,
    visible: Vec<u32>,
    /// The entries in sort order, for the sort and the entries generation it was made with.
    sorted_cache: Option<(SortSpec, u64, Arc<Vec<u32>>)>,
    /// Changes whenever `entries` do (cache key of `sorted_cache`).
    entries_gen: u64,
    jobs: Jobs,
    /// Folder compare: what each name of this pane is against the other pane (see `compare_mode`); None: not comparing.
    pub(crate) compare: Option<Arc<std::collections::HashMap<String, crate::compare_mode::Look>>>,
    /// Whether any entry is a cloud file, for the entries generation it was worked out for (the
    /// Sync column; asked several times per frame).
    cloud_cache: std::cell::Cell<Option<(u64, bool)>>,
    pub sort: SortSpec,
    pub group: GroupBy,
    /// Labels of the groups folded away (their header stays; a click on it toggles).
    collapsed: HashSet<String>,
    /// Tagged paths → (order, name) of their first tag, as of the last grouping by tag.
    tag_snap: Arc<std::collections::HashMap<PathBuf, (u32, String)>>,
    /// Details rows (headers + items) when grouping; empty = identity with `visible`.
    rows: Vec<Row>,
    /// visible index → row index (grouping only).
    row_of_vi: Vec<usize>,
    /// The view as it was before folded groups were taken out of it (`None`: nothing is folded).
    unfolded: Option<(Vec<u32>, Vec<Row>)>,
    /// `Stamp::rows` of the rows the last frame painted.
    painted_rows: u64,
    pub filter: Filter,
    pub(crate) selected: HashSet<u32>,
    /// Columns for Windows properties: nothing is allocated or started until one is chosen.
    props: prop_cols::PropState,
    /// Ranks for a sort by tag or path (see `sort_ext`); empty and idle for every other key.
    sortx: sort_ext::SortxState,
    /// The place this view showed before the load in progress (for an extension's "a folder opens" hook).
    ext_prev: Option<PathBuf>,
    /// Names of rows an extension asked to keep painted after the file went (greyed, not clickable, see `ext::keep_for`).
    ghosts: HashSet<Arc<str>>,
    cursor: Option<usize>,
    /// Where the next right-click menu opens when a key asked for it (not at the pointer).
    pub(crate) menu_at: Option<Point<Pixels>>,
    virtual_rows: virtual_rows::Virtual,
    /// A right-click on a row of a side column (Columns view): the folder gone to, the item, where the menu opens and until when
    /// it is worth opening. Shown once that folder is listed with the item selected.
    column_menu: Option<(PathBuf, String, Point<Pixels>, Instant)>,
    anchor: Option<usize>,
    /// The other pane of a split tab has the focus: the selection here is drawn in the neutral colour (set by the workspace).
    pub pane_inactive: bool,
    /// The folder the type bar's filter was chosen in (another folder drops it).
    kind_at: Option<Location>,
    /// `child_count`'s results for this listing (None while one is read).
    child_counts: std::collections::HashMap<PathBuf, Option<u32>>,
    /// Sub-folders whose own content changed since their count or size was read (see `folders_moved`), and whether the task that
    /// reads them again is under way.
    stale_dirs: HashSet<PathBuf>,
    stale_running: bool,
    /// `type_summary`'s last result: (listing generation, item count), the filter it was made under, the counts.
    type_cache: std::cell::RefCell<Option<((u64, usize), Filter, [(u32, u64); FolderView::TYPE_BUCKETS])>>,
    pub loading: bool,
    pub error: Option<String>,
    pub load_ms: Option<u128>,
    cancel: Arc<AtomicBool>,
    generation: u64,
    /// Bumped on every navigation; a late watcher for an old folder is discarded.
    watch_gen: u64,
    load_started: Instant,
    _load_task: Option<Task<()>>,
    scroll: UniformListScrollHandle,
    // Inactive tabs leave the element tree, but their settings scroll position lives with the pane.
    settings_scroll: ScrollHandle,
    /// What `settings_scroll` is the position in: another page starts at its top.
    settings_shown: crate::settings_view::Shown,
    pub focus: FocusHandle,
    /// Re-select this name after the next load (e.g. after going up a level).
    reselect: Option<String>,
    /// Put back once the list F5 is reading is complete (`refresh`).
    kept_place: Option<KeptPlace>,
    /// A rename that is under way: the item's name on disk until now, and the name it is getting. Its row shows the NEW name from
    /// the moment the rename box closes. WHY (the user: "isim değiştikten sonra çok kısa eski ismi gösterip sonra yeni isim oluyor
    /// ya, o olmasın"): the rename itself is done off this thread and the list learns of it from the folder's watcher, so for a
    /// moment the row had nothing but the entry's old name to show. Taken away when the listing no longer holds the old name
    /// (the rename landed) or the rename did not happen.
    renamed: Option<(Arc<str>, Arc<str>)>,
    /// Start inline rename on `reselect` once it appears (new folder flow).
    rename_after_load: bool,
    /// Items that just arrived (a paste): selected as they show up in the list, until all are
    /// there or the deadline passes (the watcher can lag behind the copy).
    /// (names to select, until when, what was selected when last looked: a selection made since is the user's and ends it)
    reselect_many: Option<(Vec<String>, Instant, Vec<Arc<str>>)>,
    /// The names waited for in `reselect_many` are of new items: a filter that hides one goes.
    reveal_many: bool,
    /// Begin inline rename on the next render (needs a Window).
    pending_rename: bool,
    /// A delete under way, for the row to select once its items are out of the list (see `after_delete`).
    after_delete: Option<after_delete::Pending>,
    /// A recent item of the Home page pressed with the left button, and where: moved far enough, it is dragged out (`drag_paths_out`).
    pub(crate) home_press: Option<(PathBuf, Point<Pixels>)>,
    /// The Home page is in Customize mode (its widgets show size, move and remove buttons).
    pub(crate) home_edit: bool,
    /// What the optional Home widgets computed (kept in memory until their refresh button).
    pub(crate) home_data: crate::home::Data,
    /// Ctrl and the wheel turned so far toward the next size step (a touchpad turns in small pixel steps).
    zoom_acc: f32,
    /// The mouse went down on an item's name (set by the name label, read by the row).
    name_hit: bool,
    /// Explorer's "click the name of the selected item again": (entry, serial) armed until the
    /// double-click time passes without a second click or a drag.
    slow_click: Option<(u32, u64)>,
    slow_click_serial: u64,
    /// Settings → "Select on hover": the entry under the pointer and its serial, selected once the pointer has rested on it.
    hover_pick: Option<(u32, u64)>,
    /// The grouped Grid's tile under the pointer, and over how many of its slices (`grid_slices`: a row is drawn as several slices, each
    /// a clipped copy of the whole row, so the pointer is over one copy of a tile at a time and a hover style lit only that slice's
    /// strip of it, issue 157). The tile's fill follows this instead.
    grid_hover: Option<(usize, u32)>,
    /// Serial of the last click on a file in a column right of the list's (`pick_in_column`); a later click cancels a pending one.
    static_pick: u64,
    /// What the first click of a possible double click was made on (`completes_double`).
    first_click: Option<FirstClick>,
    /// Counts the listings shown (every `load`): a click belongs to the listing it was made in.
    load_serial: u64,
    /// Entries of an in-flight background refresh (swapped in atomically when complete).
    soft_pending: Option<Vec<Entry>>,
    /// Changes reported while a listing was running.
    held: HeldChanges,
    /// Why the last re-read of the folder failed; the list shown is the one from before it.
    reread_error: Option<String>,
    /// A line for the status bar about what was just done ("20 items renamed"), and since when.
    done_note: Option<(String, Instant)>,
    /// When Space opened Quick Look (a long press closes it again on release).
    space_hold: Option<Instant>,
    /// When the current soft reload (watcher) started (for the live trace).
    soft_started: Instant,
    _watch: Option<leaf_sys::watch::DirWatch>,
    _watch_task: Option<Task<()>>,
    pub renaming: Option<(u32, Entity<gpui_kit::component::input::InputState>)>,
    recycle: Option<Entity<crate::recycle_view::RecycleView>>,
    downloads: Option<Entity<crate::download_view::DownloadView>>,
    servers: Option<Entity<crate::servers_page::ServersView>>,
    /// The page shown for a server's folder that would not open (made again when the place or the text changes).
    server_error: Option<Entity<crate::server_error::ServerError>>,
    /// The disk usage page of this tab (kept while the tab stays on that folder).
    disk_usage: Option<Entity<crate::disk_usage::DiskUsageView>>,
    /// The duplicate finder page and the file it has selected (for the preview pane).
    dups: Option<Entity<crate::duplicates_view::DuplicatesView>>,
    dup_selected: Option<(PathBuf, Entry)>,
    /// The build-junk finder's page of this tab.
    junk: Option<Entity<crate::junk_view::JunkView>>,
    /// The project brain page of this tab.
    brain: Option<Entity<crate::brain_view::BrainView>>,
    /// The Agents page of this tab.
    agents: Option<Entity<crate::agents_view::AgentsView>>,
    /// The Sync jobs page of this tab.
    sync: Option<Entity<crate::sync_ui::SyncView>>,
    /// Follow mode (Alt+F) on a file of a server: its tail is read again every 2 seconds while this tab lives.
    remote_tail: Option<crate::remote::Tail>,
    /// The change feed's page of this tab.
    changes: Option<Entity<crate::changes_view::ChangesView>>,
    /// How many git-ignored items the list leaves out now ("Hide git-ignored files"), and the matching in flight.
    ignored_n: usize,
    ignore_on: bool,
    ignore_serial: u64,
    _ignore_task: Option<Task<()>>,
    /// Git status of the repository containing this folder (if any).
    pub git: Option<Arc<leaf_sys::git::GitStatus>>,
    /// How many files that repository has changed, as the Changes page counts them (read with `git`).
    pub git_count: usize,
    /// Ghost rows (files deleted since the last commit) the user dismissed in this tab, by full path; and the last restore's answer.
    ghost_dismissed: HashSet<PathBuf>,
    ghost_note: Option<String>,
    /// Last commit per child of the current folder (commit columns), keyed by name.
    git_commits: Option<Arc<std::collections::HashMap<String, leaf_sys::git::Commit>>>,
    /// Columns view: listings of ancestor / next folders (sorted, filtered).
    column_cache: std::collections::HashMap<PathBuf, Arc<Vec<Entry>>>,
    /// The sorting the cached columns were made with.
    column_sort: SortSpec,
    column_pending: HashSet<PathBuf>,
    /// Folder sizes for the Size column: clicked ("Boyutu hesapla") or all visible ones
    /// (Settings → "Calculate folder sizes").
    folder_sizes: std::collections::HashMap<PathBuf, DirSize>,
    /// Sizes asked for of folders on a server.
    remote_sizes: std::collections::HashMap<rf_core::vpath::VPath, crate::remote_sizes::Sizing>,
    /// Settings > "Selection details": what was read for the selection with this key (None while it is being read).
    sel_stats: Option<(u64, Option<Arc<crate::selection_stats::Stats>>)>,
    _fresh_tick: Option<Task<()>>,
    _sel_stats_task: Option<Task<()>>,
    /// The selected folders whose size the status line still waits for.
    sel_measuring: Vec<PathBuf>,
    /// Video lengths for the Grid's badge ("1:08"), asked of Windows' property system for the tiles shown; None while asking or
    /// when it has none.
    video_lengths: std::collections::HashMap<PathBuf, Option<SharedString>>,
    /// Settings → Layout → "Adaptive": decide details/grid once this folder's listing is in.
    adaptive_pending: bool,
    /// The view's first folder has been given its layout (with "sync layout" on, only that first one takes the shared layout).
    layout_seeded: bool,
    /// The sort and grouping defaults of Settings as last seen: a change there reaches the folders already open.
    sort_defaults: SortDefaults,
    /// While a Downloads folder is shown newest first (`Settings::downloads_newest`): the sort and grouping it stands in for. They are
    /// back in the next folder, and only they are ever remembered.
    newest_kept: Option<(SortSpec, GroupBy)>,
    /// Requested this frame; started together as one batch.
    size_queue: Vec<PathBuf>,
    size_batches: Vec<(Arc<leaf_sys::foldersize::SizeBatch>, Vec<PathBuf>)>,
    size_polling: bool,
    col_scroll: ScrollHandle,
    col_key: Option<(PathBuf, Option<PathBuf>)>,
    /// Per-ancestor-column scroll handles, and which (dir, highlighted child) we already scrolled to.
    col_scrolls: std::collections::HashMap<PathBuf, UniformListScrollHandle>,
    col_scrolled: HashSet<(PathBuf, String)>,
    _git_task: Option<Task<()>>,
    /// The overlays other programs put on the current folder's icons (Google Drive, TortoiseGit, ...; `leaf_sys::overlays`): item name →
    /// picture index. Settings > "show_overlays".
    overlays: Option<Arc<std::collections::HashMap<Arc<str>, i32>>>,
    /// Set to stop the questions of a folder left (a slow handler's folder must not hold up the next one).
    overlay_cancel: Arc<AtomicBool>,
    _overlay_task: Option<Task<()>>,
    overlay_soon: Option<Task<()>>,
    /// The names that changed since the marks were last asked for, when all of them were last asked for, and the pass over all
    /// of them that is still owed.
    overlay_names: HashSet<Arc<str>>,
    overlay_full_at: Instant,
    overlay_later: Option<Task<()>>,
    _overlay_part: Option<Task<()>>,
    /// When git status was last asked for, and a later ask waiting (changes coming in fast).
    git_last: Option<Instant>,
    git_soon: Option<Task<()>>,
    /// This view is on screen (the active tab's panes; set by the workspace). A hidden one does not run git: it is marked stale and
    /// asks once when it is shown.
    shown: bool,
    git_stale: bool,
    /// Re-renders once a load has been running for a while (shows the "loading" placeholder).
    _slow_task: Option<Task<()>>,
    /// Where a left-button press started on a row (for drag-out detection).
    drag_origin: Option<RowPress>,
    /// Rubber-band selection in list-content coordinates.
    marquee: Option<Marquee>,
    /// Type-to-select buffer and when it was last extended.
    typeahead: (String, Instant),
    _rename_sub: Option<Subscription>,
}

impl EventEmitter<FolderEvent> for FolderView {}

impl Focusable for FolderView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// See [`FolderView::shown_mode`]; `walkable`: the place is a folder the columns can walk.
fn shown(mode: ViewMode, walkable: bool) -> ViewMode {
    if mode == ViewMode::Columns && !walkable { ViewMode::Details } else { mode }
}

impl FolderView {
    pub fn new(location: Location, places: Entity<Places>, images: Entity<ImageCache>, cx: &mut Context<Self>) -> Self {
        cx.observe(&places, |_, _, cx| cx.notify()).detach();
        cx.observe(&images, |_, _, cx| cx.notify()).detach();
        cx.observe_global::<crate::remote::Touched>(|this, cx| {
            let here = matches!(this.location(), Location::Remote(v) if v.root() == cx.global::<crate::remote::Touched>().0);
            if here {
                this.refresh(cx);
            }
        })
        .detach();
        // a tag given or taken: the groups by tag follow
        cx.observe_global::<crate::tags::Tags>(|this, cx| {
            // (a sort by tag makes its ranks again; any other key: one comparison)
            this.sortx_tags_changed(cx);
            // (a tag's page, or the hits of a `tag:` search: an item whose tag was taken off leaves, a newly tagged one comes)
            let listed = match this.location() {
                Location::Tag(id) => {
                    let now: HashSet<PathBuf> = cx.global::<crate::tags::Tags>().0.paths_with(*id).into_iter().collect();
                    let was: HashSet<PathBuf> = (0..this.entries.len() as u32).filter_map(|i| this.path_of(i)).collect();
                    now == was
                }
                Location::Search { query, .. } => !query.trim_start().get(..4).is_some_and(|k| k.eq_ignore_ascii_case("tag:")),
                _ => true,
            };
            if !listed && !this.loading {
                this.load(cx);
            }
            if this.group == GroupBy::Tag {
                this.refresh_tag_snap(cx);
                this.rebuild_visible(cx);
            }
            // (the side columns sorted by tag were made from the old tags)
            if this.column_sort.key == SortKey::Tag {
                this.column_cache.clear();
            }
            cx.notify();
        })
        .detach();
        cx.observe_global::<crate::settings::Settings>(|this, cx| {
            let s = cx.global::<crate::settings::Settings>();
            let (hidden, system, dot) = (s.show_hidden, s.show_system_files, !s.show_dot_files);
            if (this.filter.show_hidden, this.filter.show_system, this.filter.dot_hidden) != (hidden, system, dot) {
                this.filter.show_hidden = hidden;
                this.filter.show_system = system;
                this.filter.dot_hidden = dot;
                // (the side columns were listed with the old rules)
                this.column_cache.clear();
                // (a search leaves hidden items out from the start: it is made again)
                if this.is_search() && !matches!(this.location(), Location::Tag(_)) {
                    this.load(cx);
                }
                this.rebuild_visible(cx);
            }
            // other programs' marks on icons: asked for again when switched on, dropped when off
            if !cx.global::<crate::settings::Settings>().show_overlays || (this.overlays.is_none() && !this.loading) {
                this.refresh_overlays(cx);
            }
            // folders show (and sort by) size on disk or the sum of their files, as set
            this.resort_for_sizes(cx);
            this.follow_sort_defaults(cx);
            let want = cx.global::<crate::settings::Settings>().hide_ignored;
            if want != this.ignore_on {
                this.refresh_ignored(cx);
            }
            // turning a commit column on loads the commits
            if this.git.is_some() && this.git_commits.is_none() && Self::commit_cols_on(cx) {
                this.refresh_git(false, cx);
            }
            cx.notify();
        })
        .detach();
        let prefs = cx.global::<crate::settings::Settings>().clone();
        let mut this = Self {
            history: History::new(location),
            dual: false,
            picking: false,
            lens_owner: false,
            library_save: None,
            places,
            images,
            view_mode: match prefs.default_view {
                // Adaptive starts in details and switches once the listing shows a media folder
                crate::settings::DefaultView::Details | crate::settings::DefaultView::Adaptive => ViewMode::Details,
                crate::settings::DefaultView::Grid => ViewMode::Grid,
                crate::settings::DefaultView::Columns => ViewMode::Columns,
            },
            grid_cols: 1,
            grid_size: prefs.default_grid_size.min(GRID_SIZES.len() as u8 - 1),
            row_size: prefs.default_row_size.min(ROW_SIZES.len() as u8 - 1),
            col_drag: None,
            grid_units: Default::default(),
            grid_units_for: (0, 0, 0, 0),
            name_live: None,
            drag_room: (0., 0.),
            col_live: None,
            col_dragged: 0,
            col_save_gen: 0,
            auto_cols: Default::default(),
            auto_key: None,
            grid_style: match prefs.default_grid_style {
                crate::settings::DefaultGrid::Tiles => GridStyle::Tiles,
                crate::settings::DefaultGrid::Cards => GridStyle::Cards,
                crate::settings::DefaultGrid::List => GridStyle::List,
            },
            content_width: px(900.),
            entries: Default::default(),
            sorted_cache: None,
            entries_gen: 0,
            jobs: Jobs::default(),
            compare: None,
            cloud_cache: Default::default(),
            parents: Vec::new(),
            remote_parents: Vec::new(),
            remote_touched: Vec::new(),
            hit_lines: Default::default(),
            shell_items: Vec::new(),
            shell_title: None,
            search_stage: None,
            search_cut: None,
            visible: Vec::new(),
            sort: SortSpec {
                key: prefs.default_sort,
                dir: if prefs.default_sort_desc { SortDir::Desc } else { SortDir::Asc },
                dirs_first: prefs.folders_first,
                files_first: !prefs.folders_first && prefs.files_first,
            },
            group: GroupBy::None,
            collapsed: HashSet::new(),
            tag_snap: Default::default(),
            rows: Vec::new(),
            row_of_vi: Vec::new(),
            unfolded: None,
            painted_rows: 0,
            filter: Filter {
                show_hidden: prefs.show_hidden,
                show_system: prefs.show_system_files,
                dot_hidden: !prefs.show_dot_files,
                ..Filter::default()
            },
            selected: HashSet::new(),
            props: prop_cols::PropState::default(),
            sortx: Default::default(),
            ext_prev: None,
            ghosts: HashSet::new(),
            cursor: None,
            menu_at: None,
            virtual_rows: Default::default(),
            column_menu: None,
            anchor: None,
            pane_inactive: false,
            kind_at: None,
            child_counts: Default::default(),
            stale_dirs: Default::default(),
            stale_running: false,
            type_cache: Default::default(),
            loading: false,
            error: None,
            load_ms: None,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: 0,
            watch_gen: 0,
            load_started: Instant::now(),
            _load_task: None,
            scroll: UniformListScrollHandle::new(),
            settings_scroll: ScrollHandle::new(),
            settings_shown: None,
            focus: cx.focus_handle(),
            reselect: None,
            kept_place: None,
            renamed: None,
            rename_after_load: false,
            reselect_many: check_select(),
            reveal_many: false,
            pending_rename: false,
            home_press: None,
            home_edit: false,
            home_data: Default::default(),
            zoom_acc: 0.0,
            name_hit: false,
            slow_click: None,
            slow_click_serial: 0,
            hover_pick: None,
            grid_hover: None,
            static_pick: 0,
            first_click: None,
            load_serial: 0,
            soft_pending: None,
            held: HeldChanges::default(),
            reread_error: None,
            after_delete: None,
            done_note: None,
            space_hold: None,
            soft_started: Instant::now(),
            _watch: None,
            _watch_task: None,
            renaming: None,
            _rename_sub: None,
            drag_origin: None,
            marquee: None,
            typeahead: (String::new(), Instant::now()),
            recycle: None,
            downloads: None,
            servers: None,
            server_error: None,
            disk_usage: None,
            dups: None,
            junk: None,
            brain: None,
            agents: None,
            sync: None,
            remote_tail: None,
            ignored_n: 0,
            ignore_on: false,
            ignore_serial: 0,
            _ignore_task: None,
            dup_selected: None,
            changes: None,
            git: None,
            git_count: 0,
            ghost_dismissed: HashSet::new(),
            ghost_note: None,
            git_commits: None,
            column_cache: Default::default(),
            column_sort: SortSpec::default(),
            column_pending: HashSet::new(),
            folder_sizes: Default::default(),
            remote_sizes: Default::default(),
            sel_stats: None,
            _fresh_tick: None,
            _sel_stats_task: None,
            sel_measuring: Vec::new(),
            video_lengths: Default::default(),
            adaptive_pending: false,
            layout_seeded: false,
            sort_defaults: sort_defaults(&prefs),
            newest_kept: None,
            size_queue: Default::default(),
            size_batches: Default::default(),
            size_polling: false,
            col_scroll: ScrollHandle::new(),
            col_key: None,
            col_scrolls: Default::default(),
            col_scrolled: HashSet::new(),
            _git_task: None,
            overlays: None,
            overlay_cancel: Arc::new(AtomicBool::new(false)),
            _overlay_task: None,
            overlay_soon: None,
            overlay_names: HashSet::new(),
            overlay_full_at: Instant::now(),
            overlay_later: None,
            _overlay_part: None,
            git_last: None,
            git_soon: None,
            shown: false,
            git_stale: false,
            _slow_task: None,
        };
        this.load(cx);
        this
    }

    pub fn location(&self) -> &Location {
        self.history.current()
    }

    pub fn title(&self, cx: &App) -> String {
        if let Location::Tag(id) = self.location() {
            if let Some(d) = cx.global::<crate::tags::Tags>().0.def(*id) {
                return format!("{} {}", crate::t!("Tag:"), crate::i18n::td(&d.name));
            }
        }
        if let Location::Shell { name, .. } = self.location() {
            if name.is_empty() {
                if let Some(t) = &self.shell_title {
                    return t.clone();
                }
            }
        }
        if let Location::Path(p) = self.location() {
            // (the cache only: reading the folder's attributes here would hold the window on a place that has to wake up first;
            // `warm_labels` fills the cache from a worker)
            if let Some(l) = leaf_sys::localized::label_if_known(p) {
                return l.to_string();
            }
        }
        if let Location::DiskUsage(p) = self.location() {
            return crate::disk_usage::title(p);
        }
        if let Location::Duplicates(r) = self.location() {
            return crate::duplicates_view::title(r);
        }
        if let Location::BuildJunk(p) = self.location() {
            return crate::junk_view::title(p);
        }
        if let Location::Changes(p) = self.location() {
            return crate::changes_view::title(p);
        }
        if let Location::Brain(p) = self.location() {
            return crate::brain_view::title(p);
        }
        crate::i18n::td(&self.location().title())
    }

    pub fn tab_icon(&self) -> L {
        match self.location() {
            Location::Home => L::House,
            Location::Settings => L::Settings,
            Location::RecycleBin => L::Trash,
            Location::Search { .. } | Location::RemoteSearch { .. } => L::Search,
            Location::Tag(_) => L::Tag,
            Location::Library { .. } => L::Library,
            Location::Shell { .. } => L::Usb,
            Location::DiskUsage(_) => L::ChartPie,
            Location::Duplicates(_) => L::Copy,
            Location::BuildJunk(_) => L::Eraser,
            Location::Changes(_) => L::GitCompare,
            Location::Brain(_) => L::Brain,
            Location::Downloads => L::ArrowDownToLine,
            Location::SyncJobs => L::FolderSync,
            Location::Agents => L::Brain,
            Location::Servers => L::Server,
            Location::Ext { ext, page, .. } => crate::ext::page_icon(ext, page),
            Location::Remote(_) => L::Server,
            Location::Path(p) if leaf_sys::network::server_root(p).is_some() => L::Server,
            // the archive itself or a folder inside it (name check only: no disk access here, not even for a `.001` name)
            Location::Path(p) if crate::archive_view::is_browsable_path_by_name(p) => L::FileArchive,
            Location::Path(p) => {
                if p.parent().is_none() {
                    L::HardDrive
                } else {
                    L::Folder
                }
            }
        }
    }

    // ---------- navigation ----------

    pub fn navigate(&mut self, to: Location, cx: &mut Context<Self>) {
        // `ftp://...` that an older leaf kept as a path opens as the remote place now
        let to = crate::remote::upgrade_address_path(to);
        if self.picking && !matches!(&to, Location::Path(_) | Location::Remote(_)) {
            return;
        }
        if to == Location::RecycleBin {
            self.recycle = None; // fresh listing each visit
        }
        self.home_edit = false;
        // the folder already open: it stays as it is, with its selection, scroll place and filter, as in Explorer (F5 reads it again)
        if self.stays_on(&to) {
            self.apply_reselect(cx);
            cx.notify();
            return;
        }
        match &to {
            Location::Search { .. } | Location::RemoteSearch { .. } => crate::usage::bump(crate::usage::Counter::Searches, 1),
            l if l.path().is_some() => crate::usage::bump(crate::usage::Counter::FoldersOpened, 1),
            _ => {}
        }
        self.history.navigate(to);
        self.forget_pending_selection();
        self.filter.query.clear();
        self.load(cx);
    }

    /// Whether going to `to` leaves the view as it is: a folder that is open and listed. (A search run again, a fresh Trash and
    /// a folder that would not open are loaded.)
    pub(crate) fn stays_on(&self, to: &Location) -> bool {
        matches!(to, Location::Home | Location::Path(_) | Location::Remote(_) | Location::Shell { .. } | Location::Settings)
            && self.error.is_none()
            && self.reread_error.is_none()
            && to.clone().cleaned() == *self.location()
    }

    /// leaf renamed or moved the folder shown (or one above it): the same place under its new name, no new step in the history.
    pub(crate) fn follow_rename(&mut self, to: Location, cx: &mut Context<Self>) {
        self.history.replace(to);
        self.forget_pending_selection();
        self.load(cx);
    }

    /// Leaving a folder: a rename box that waits for its new item, and pasted files still to be selected, stay behind.
    fn forget_pending_selection(&mut self) {
        self.rename_after_load = false;
        self.pending_rename = false;
        self.reselect_many = None;
        self.kept_place = None;
    }

    pub fn back(&mut self, cx: &mut Context<Self>) {
        let from = self.location().clone();
        if self.history.back().is_some() {
            self.forget_pending_selection();
            self.select_where_i_came_from(&from, cx);
            self.filter.query.clear();
            self.load(cx);
        }
    }

    /// After going back: the folder one came out of is selected in the folder it is in and scrolled into view, as it is after
    /// going up, and under the same setting ("Select the previous folder when going up"). Issue 40: without it one's place in a
    /// long folder was lost at every Back.
    fn select_where_i_came_from(&mut self, from: &Location, cx: &mut Context<Self>) {
        if cx.global::<crate::settings::Settings>().select_previous_on_up
            && let Some(name) = rf_core::history::came_from(from, self.location())
        {
            self.reselect = Some(name);
        }
    }

    pub fn forward(&mut self, cx: &mut Context<Self>) {
        if self.history.forward().is_some() {
            self.forget_pending_selection();
            self.filter.query.clear();
            self.load(cx);
        }
    }

    /// Jumps `n` steps through history (from the back/forward button menus).
    pub fn jump(&mut self, back: bool, n: usize, cx: &mut Context<Self>) {
        let from = self.location().clone();
        let moved = if back { self.history.back_n(n) } else { self.history.forward_n(n) };
        if moved {
            self.forget_pending_selection();
            if back {
                self.select_where_i_came_from(&from, cx);
            }
            self.filter.query.clear();
            self.load(cx);
        }
    }

    pub fn up(&mut self, cx: &mut Context<Self>) {
        let cur = self.location().clone();
        if let Some(parent) = cur.parent() {
            // Settings → "Select the previous folder when going up"; in the columns layout always, as Left there walks back the way
            // one came (issue 73: "Back (left arrow) always takes you to top of parent folder")
            if self.view_mode == ViewMode::Columns || cx.global::<crate::settings::Settings>().select_previous_on_up {
                self.reselect = match &cur {
                    Location::Remote(v) => Some(v.name().to_string()).filter(|n| !n.is_empty()),
                    _ => cur.path().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()),
                };
            }
            self.navigate(parent, cx);
        }
    }

    fn ensure_column(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        // every column follows the chosen sorting (not the one a Downloads folder shown newest first is listed with)
        let spec = self.newest_kept.map_or(self.sort, |kept| kept.0);
        if self.column_sort != spec {
            self.column_sort = spec;
            self.column_cache.clear();
        }
        if self.column_cache.contains_key(&dir) || !self.column_pending.insert(dir.clone()) {
            return;
        }
        if self.column_cache.len() > 48 {
            self.column_cache.clear();
        }
        // the list's own visibility rules: hidden, system and dot files (issue 51: "Hidden files and dotfiles can't be hidden as
        // they can in other layouts"; the side columns only looked at the hidden attribute)
        let shown = Filter {
            show_hidden: self.filter.show_hidden,
            show_system: self.filter.show_system,
            dot_hidden: self.filter.dot_hidden,
            // (the Open / Save window's file types)
            patterns: self.filter.patterns.clone(),
            folders_only: self.filter.folders_only,
            ..Default::default()
        };
        let d2 = dir.clone();
        let tags = if spec.key == SortKey::Tag { sort_ext::tag_table_in(&cx.global::<crate::tags::Tags>().0, &dir) } else { Default::default() };
        let work = cx.background_spawn(async move {
            let mut v = Vec::new();
            let _ = leaf_sys::list_dir(&d2, 4096, &|| false, &mut |b| v.extend(b));
            v.retain(|e| shown.accepts(e));
            sorted_column(v, spec, d2, &tags)
        });
        cx.spawn(async move |this, cx| {
            let v = work.await;
            let _ = this.update(cx, |t, cx| {
                t.column_pending.remove(&dir);
                // (the sorting changed meanwhile: the next frame asks again)
                if t.column_sort == spec {
                    t.column_cache.insert(dir, Arc::new(v));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_col_rows(&mut self, range: std::ops::Range<usize>, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let hover_select = cx.global::<crate::settings::Settings>().select_on_hover;
        let p = Palette::for_window(window).list_text();
        let mut out = Vec::with_capacity(range.len());
        let secret_marks = cx.global::<crate::settings::Settings>().secret_marks;
        let git_marks = cx.global::<crate::settings::Settings>().git_marks;
        let pack = chosen_pack(cx.global::<crate::settings::Settings>());
        for vi in range {
            let Some(&ei) = self.visible.get(vi) else { break };
            let e = &self.entries[ei as usize];
            let selected = self.selected.contains(&ei);
            let cat = icons::category(e);
            let packed = pack.as_ref().and_then(|pk| self.images.update(cx, |c, cx| c.pack_icon(pk, e, 32, tint_bytes(theme::kind_color(cat, p.dark)), cx)));
            let shell_icon = packed.or_else(|| {
                let dir = self.parent_of(ei).map(|d| d.to_path_buf());
                if crate::logos::on(cx) {
                    return crate::logos::picture(dir.as_deref(), e, 16., p.text, &self.images, cx);
                }
                dir.and_then(|d| self.images.update(cx, |c, cx| c.icon(&d, e, cx)))
            });
            let overlay = self.overlay_of(ei, px(16.), cx);
            let e = &self.entries[ei as usize];
            let is_dir = e.is_dir();
            let lock = secret_marks.then(|| secret_lock(e, &p)).flatten();
            let git = self.git_mark(ei, git_marks).map(|(l, c)| git_letter(l, c, &p));
            let cmp = self.compare_look(ei);
            let cmp_color = cmp.and_then(|l| l.color_ix()).map(|i| p.compare[i]);
            let cmp_word = cmp.and_then(|l| l.glyph()).zip(cmp_color);
            out.push(
                h_flex()
                    .id(("crow", vi))
                    .w_full()
                    .h(theme::list_px(28.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .text_sm()
                    .relative()
                    .when(selected, |d| d.bg(p.selection).child(theme::selection_pill(&p)))
                    .when(!selected && cmp_color.is_some(), |d| d.bg(cmp_color.unwrap_or(p.stripe).opacity(0.14)))
                    .when(cmp.is_some_and(|l| l.is_same()), |d| d.opacity(0.55))
                    .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
                    .child(link_marked(
                        match &shell_icon {
                            Some(im) => img(im.clone()).size(px(16.)).flex_shrink_0().into_any_element(),
                            None => Icon::new(icons::icon_for(cat)).size(px(16.)).text_color(theme::kind_color(cat, p.dark)).into_any_element(),
                        },
                        px(16.),
                        e.link,
                        overlay,
                    ))
                    .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, _, _| this.name_hit = true)).child(crate::rtl::display_text(&e.name)))
                    .children(lock)
                    .children(git)
                    .children(self.agent_dot(ei, &p, cx))
                    .children(cmp_word.map(|(g, c)| div().flex_shrink_0().px_1().text_size(px(p.fs_xs)).font_weight(FontWeight::SEMIBOLD).text_color(c).child(g)))
                    .when(is_dir, |d| d.child(Icon::new(L::ChevronRight).size(px(12.)).text_color(p.text_tertiary)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| this.on_row_mouse_down(vi, ev, window, cx)),
                    )
                    .on_mouse_up(MouseButton::Left, cx.listener(move |this, ev: &MouseUpEvent, _, cx| this.on_row_mouse_up(vi, ev, cx)))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| this.on_row_right_down(vi, window, cx)),
                    )
                    .when_some(self.path_of(ei), |d, path| file_drop_target(d, path, is_dir, &p))
                    .when_some(self.remote_drop_target(ei), |d, to| remote_drop_row(d, to, cx.entity().downgrade(), &p))
                    .when_some(self.drag_out_value(ei, cx), drag_out_row)
                    .when_some(self.remote_drag_value(ei, cx), |d, val| d.on_drag(val, |d: &crate::remote::RemoteDrag, _, _, cx| cx.new(|_| RemoteChip(d.clone()))))
                    // Settings → "Select files and folders on hover"
                    .when(hover_select, |d| d.on_hover(cx.listener(move |this, on: &bool, _, cx| this.hover_row(vi, *on, cx))))
                    .into_any_element(),
            );
        }
        out
    }

    fn render_columns(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let Some(cur) = self.current_dir() else { return div().into_any_element() };
        // Up to two ancestor columns, each highlighting the child on the current path.
        let mut ancestors: Vec<(PathBuf, String)> = Vec::new();
        let mut child = cur.clone();
        for _ in 0..2 {
            let Some(parent) = child.parent().filter(|p| !p.as_os_str().is_empty()).map(|p| p.to_path_buf()) else { break };
            ancestors.push((parent.clone(), rf_core::history::display_name(&child)));
            child = parent;
        }
        ancestors.reverse();
        let next_dir = self.cursor_entry().filter(|&ei| self.entries[ei as usize].is_dir()).and_then(|ei| self.path_of(ei));
        for (d, _) in &ancestors {
            self.ensure_column(d.clone(), cx);
        }
        if let Some(n) = &next_dir {
            self.ensure_column(n.clone(), cx);
        }
        let key = (cur.clone(), next_dir.clone());
        if self.col_key.as_ref() != Some(&key) {
            self.col_key = Some(key);
            let n_cols = ancestors.len() + 1 + usize::from(next_dir.is_some());
            self.col_scroll.scroll_to_item(n_cols.saturating_sub(1));
        }

        let entity = cx.entity();
        let mut strip = h_flex().id("columns").size_full().overflow_x_scroll().track_scroll(&self.col_scroll);
        for (k, (dir, on_path)) in ancestors.into_iter().enumerate() {
            let list = self.column_cache.get(&dir).cloned();
            let handle = self.col_scrolls.entry(dir.clone()).or_insert_with(UniformListScrollHandle::new).clone();
            // Bring the highlighted child into view once its listing is loaded.
            if let Some(l) = &list {
                if self.col_scrolled.insert((dir.clone(), on_path.clone())) {
                    if let Some(i) = l.iter().position(|e| *e.name == *on_path) {
                        handle.scroll_to_item(i, ScrollStrategy::Center);
                    }
                }
            }
            strip = strip.child(static_column(("col-anc", k).into(), dir, list, Some(on_path), Some(handle), p, entity.clone()));
        }
        let count = self.visible.len();
        strip = strip.child(
            div()
                .w(COL_W)
                .flex_shrink_0()
                .h_full()
                .border_r_1()
                .border_color(p.divider)
                .child(
                    uniform_list("col-cur", count, cx.processor(|this, range, window, cx| this.render_col_rows(range, window, cx)))
                        .track_scroll(&self.scroll)
                        .size_full()
                        .p_1(),
                ),
        );
        if let Some(nd) = next_dir {
            let list = self.column_cache.get(&nd).cloned();
            strip = strip.child(static_column("col-next".into(), nd, list, None, None, p, entity));
        }
        strip.into_any_element()
    }

    /// Delete / Shift+Delete while the Recycle Bin page is shown (the folder list has the keyboard, e.g. after the address bar):
    /// the bin page deletes its own selection for good, after its own confirmation. `false` anywhere else.
    fn bin_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match (self.location(), self.recycle.clone()) {
            (Location::RecycleBin, Some(rv)) => {
                rv.update(cx, |r, cx| r.delete_selected(window, cx));
                true
            }
            _ => false,
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        // (a customised folder's icon may have changed without its time or attributes: ask for those again)
        crate::image_cache::refresh_folder_icons();
        self.column_cache.clear();
        // (a size measured on a server is of before the change; it is asked for again, never measured by itself)
        self.remote_sizes.retain(|_, s| s.running());
        // F5 measures folder sizes afresh (deep changes don't move a folder's own date)
        if let Some(p) = self.location().path() {
            leaf_sys::foldersize::shared_cache().invalidate(p);
        }
        if matches!(self.location(), Location::Home) {
            self.places.update(cx, |p, cx| p.refresh(cx));
        }
        // the storage page measures again (it kept its first numbers for as long as the tab was open)
        if matches!(self.location(), Location::DiskUsage(_)) {
            self.disk_usage = None;
            cx.notify();
        }
        if let (Location::RecycleBin, Some(rv)) = (self.location(), self.recycle.clone()) {
            rv.update(cx, |r, cx| r.reload(cx));
        }
        if matches!(self.location(), Location::Tag(_)) {
            crate::tags::refresh_now(cx);
        }
        // folders whose size was asked for are measured again, not forgotten
        let measured: Vec<PathBuf> = self.folder_sizes.keys().cloned().collect();
        // a folder that is listed is read again behind the list, which keeps the selection and the scroll; anything else (a
        // server, a search, a folder that would not open) is loaded from the start
        // (a folder on a server too: only the changed rows change)
        if (self.location().path().is_some() || matches!(self.location(), Location::Remote(_))) && !self.is_search() && !self.loading && self.error.is_none() {
            self.git = None;
            self.refresh_git(false, cx);
            self.child_counts.clear();
            for p in &measured {
                self.folder_sizes.remove(p);
            }
            self.load_inner(true, cx);
            self.start_watch(cx);
        } else {
            // (a second F5 while the first still reads: what was to be put back stays)
            let listed = matches!(self.location(), Location::Search { .. } | Location::RemoteSearch { .. } | Location::Tag(_) | Location::Library { .. } | Location::Shell { .. });
            let kept = listed.then(|| if self.loading { self.kept_place.take() } else { Some(self.place_now()) }).flatten();
            self.load(cx);
            self.kept_place = kept;
        }
        for p in measured {
            self.folder_size(p, cx);
        }
    }

    /// The workspace says whether this view is on screen. Becoming visible with git news waiting refreshes once (a moment later: tabs
    /// opened one after the other at start-up are each shown for an instant, and must not each run git).
    pub(crate) fn is_shown(&self) -> bool {
        self.shown
    }

    pub(crate) fn set_shown(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.shown == on {
            return;
        }
        self.shown = on;
        if on && self.git_stale && self.git_soon.is_none() {
            self.git_soon = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(120)).await;
                let _ = this.update(cx, |v, cx| {
                    v.git_soon = None;
                    v.refresh_git(false, cx);
                });
            }));
        }
    }

    /// Re-reads git status for the current folder in the background (no-op outside a repo).
    /// [`Self::refresh_git`] for changes on the disk: at most every `gap` (each one runs `git status`, a process; a folder being
    /// written to would start one per change), the last change always followed by one. A view that is not on screen only notes it.
    fn refresh_git_soon(&mut self, gap: std::time::Duration, cx: &mut Context<Self>) {
        if !self.shown {
            self.git_stale = true;
            return;
        }
        if self.git_soon.is_some() {
            return; // one is already waiting
        }
        let wait = self.git_last.map_or(std::time::Duration::ZERO, |t| gap.saturating_sub(t.elapsed()));
        if wait.is_zero() {
            self.refresh_git(true, cx);
            return;
        }
        self.git_soon = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |v, cx| {
                v.git_soon = None;
                if v.git.is_some() {
                    v.refresh_git(true, cx);
                }
            });
        }));
    }

    /// `fresh`: files changed on the disk just now (the answer must not be an older shared one).
    fn refresh_git(&mut self, fresh: bool, cx: &mut Context<Self>) {
        if !self.shown {
            self.git_stale = true;
            return;
        }
        if leaf_sys::window::app_hidden() {
            // minimised or hidden to the tray: nobody sees the marks, so no git; look again shortly (one waiting at a time)
            self.git_stale = true;
            if self.git_soon.is_none() {
                self.git_soon = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
                    let _ = this.update(cx, |v, cx| {
                        v.git_soon = None;
                        v.refresh_git(fresh, cx);
                    });
                }));
            }
            return;
        }
        self.git_stale = false;
        self.git_last = Some(Instant::now());
        // (the developer-tools module off: no git process is started for this folder)
        if !crate::modules::enabled(cx, crate::modules::Module::Dev) {
            self.git = None;
            return;
        }
        let Some(dir) = self.location().path().map(|p| p.to_path_buf()).filter(|_| !self.is_search()) else {
            self.git = None;
            return;
        };
        let commits = Self::commit_cols_on(cx);
        let d = dir.clone();
        let work = cx.background_spawn(async move {
            let root = leaf_sys::git::repo_root(&d)?;
            let st = crate::git_share::status(&root, fresh)?;
            let count = crate::git_ui::change_count(&st.files, |p| st.root.join(p).is_dir(), || crate::git_share::changes(&root, fresh).map(|c| c.len()));
            Some((st, root, count))
        });
        self._git_task = Some(cx.spawn(async move |this, cx| {
            let got = work.await;
            let Ok(Some(log)) = this.update(cx, |v, cx| {
                let (st, root) = got.map_or((None, None), |(s, r, n)| {
                    v.git_count = n;
                    (Some(s), Some(r))
                });
                v.git = st.clone();
                cx.notify();
                // the status shows first; the commit columns follow from a slower `git log`
                let (st, root) = (st?, root?);
                commits.then(|| {
                    cx.background_spawn(async move {
                        // untracked / ignored children have no commit: don't scan history for them
                        let names: Vec<String> = std::fs::read_dir(&dir)
                            .map(|rd| {
                                rd.flatten()
                                    .map(|e| e.file_name().to_string_lossy().into_owned())
                                    .filter(|n| n != ".git")
                                    .filter(|n| {
                                        !matches!(
                                            leaf_sys::git::state_for_child(&st, &dir, n),
                                            Some(leaf_sys::git::FileState::Untracked | leaf_sys::git::FileState::Ignored)
                                        )
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        Arc::new(leaf_sys::git::last_commits_of_children(&root, &dir, &names, 5_000))
                    })
                })
            }) else {
                return;
            };
            let log = log.await;
            let _ = this.update(cx, |v, cx| {
                v.git_commits = Some(log);
                cx.notify();
            });
        }));
    }

    /// Asks for the overlays of the current folder's items in the background (`leaf_sys::overlays`), after a listing. Only plain folders
    /// on a disk or a share; links are left out (leaf draws their arrow itself), and a huge folder's first items only.
    fn refresh_overlays(&mut self, cx: &mut Context<Self>) {
        const MOST: usize = 5_000;
        self.overlay_cancel.store(true, Ordering::Relaxed);
        self.overlay_cancel = Arc::new(AtomicBool::new(false));
        self.overlay_full_at = Instant::now();
        self.overlay_names.clear();
        self.overlay_later = None;
        self._overlay_part = None;
        let dir = self.location().path().map(|p| p.to_path_buf()).filter(|d| {
            #[cfg(windows)]
            let plain = {
                let s = d.to_string_lossy();
                (s.len() >= 2 && s.as_bytes()[1] == b':') || (s.starts_with(r"\\") && !s.starts_with(r"\\?\"))
            };
            // (elsewhere every absolute path is a local folder; archives and remote places have their own locations)
            #[cfg(not(windows))]
            let plain = d.is_absolute();
            plain && !self.is_search() && !crate::nav_touch::may_hold_archive(d)
        });
        let Some(dir) = dir.filter(|_| cx.global::<crate::settings::Settings>().show_overlays) else {
            self.overlays = None;
            // (an answer still on its way would put the marks back)
            self._overlay_task = None;
            return;
        };
        let names: Vec<String> = self.entries.iter().filter(|e| !e.link).take(MOST).map(|e| e.name.to_string()).collect();
        let cancel = self.overlay_cancel.clone();
        let work = cx.background_spawn(async move { leaf_sys::overlays::indexes(&dir, names, cancel) });
        self._overlay_task = Some(cx.spawn(async move |this, cx| {
            let got = work.await;
            let _ = this.update(cx, |v, cx| {
                let map: std::collections::HashMap<Arc<str>, i32> = got.into_iter().map(|(n, i)| (Arc::from(n), i)).collect();
                if v.overlays.as_ref().is_none_or(|o| **o != map) {
                    v.overlays = Some(Arc::new(map));
                    cx.notify();
                }
            });
        }));
    }

    /// [`Self::refresh_overlays`] for changes on the disk: once things calm down for a moment (a sync program changes a file's mark
    /// after writing it).
    fn refresh_overlays_soon(&mut self, cx: &mut Context<Self>) {
        if self.overlay_soon.is_some() {
            return;
        }
        self.overlay_soon = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
            let _ = this.update(cx, |v, cx| {
                v.overlay_soon = None;
                v.refresh_changed_overlays(cx);
            });
        }));
    }

    /// After changes on the disk: the marks of the changed names alone, and of everything at most every [`OVERLAY_FULL_EVERY`]
    /// (a large folder that is being written to asked for thousands of names a second and a half after every change).
    fn refresh_changed_overlays(&mut self, cx: &mut Context<Self>) {
        let names = std::mem::take(&mut self.overlay_names);
        let since = self.overlay_full_at.elapsed();
        let (Some(dir), Some(_)) = (self.location().path().map(|p| p.to_path_buf()), &self.overlays) else {
            self.refresh_overlays(cx);
            return;
        };
        if overlay_full_due(self.entries.len(), &names, since) || !cx.global::<crate::settings::Settings>().show_overlays {
            self.refresh_overlays(cx);
            return;
        }
        let ask: Vec<String> = self.entries.iter().filter(|e| !e.link && names.contains(&e.name)).map(|e| e.name.to_string()).collect();
        let cancel = self.overlay_cancel.clone();
        let stop = cancel.clone();
        let work = cx.background_spawn(async move { leaf_sys::overlays::indexes(&dir, ask, stop) });
        self._overlay_part = Some(cx.spawn(async move |this, cx| {
            let got = work.await;
            let _ = this.update(cx, |v, cx| {
                // (another folder, or a pass over everything, has taken over)
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let Some(old) = v.overlays.as_ref() else { return };
                let mut map = (**old).clone();
                map.retain(|n, _| !names.contains(n));
                map.extend(got.into_iter().map(|(n, i)| (Arc::from(n), i)));
                if **old != map {
                    v.overlays = Some(Arc::new(map));
                    cx.notify();
                }
            });
        }));
        if self.overlay_later.is_none() {
            self.overlay_later = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(OVERLAY_FULL_EVERY.saturating_sub(since)).await;
                let _ = this.update(cx, |v, cx| v.refresh_overlays(cx));
            }));
        }
    }

    /// The overlay picture over item `ei`'s icon drawn `size` wide, when another program marks it.
    fn overlay_of(&mut self, ei: u32, size: Pixels, cx: &mut Context<Self>) -> Option<Arc<gpui::RenderImage>> {
        if !cx.global::<crate::settings::Settings>().show_overlays {
            return None;
        }
        let index = {
            let ov = self.overlays.as_ref()?;
            // (the columns view also shows other folders' items)
            if self.parent_of(ei)? != self.location().path()? {
                return None;
            }
            *ov.get(&*self.entries.get(ei as usize)?.name)?
        };
        let device = ((f32::from(overlay_box(size)) * 2.0) as u32).max(32);
        self.images.update(cx, |c, cx| c.overlay(index, device, cx))
    }

    fn commit_cols_on(cx: &App) -> bool {
        let c = &cx.global::<crate::settings::Settings>().columns;
        c.git_message || c.git_author || c.git_date || c.git_hash
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        // (another listing: a click made before it is not the first click of a double click in it)
        self.load_serial += 1;
        // the folder shown may change while it is shown: what a side column once read of it is read again afterwards
        if let Some(p) = self.history.current().path() {
            self.column_cache.remove(p);
        }
        // every folder landed on (navigating, Back/Forward, a refresh) is remembered for the palette's folder search
        crate::folder_history::record(self.location());
        if crate::ext::active() {
            let to = self.location().path().map(std::path::Path::to_path_buf);
            if to != self.ext_prev {
                crate::ext::folder_opening(self.ext_prev.take(), to.clone(), cx);
                self.ext_prev = to;
            }
        }
        self.apply_folder_layout(cx);
        self.images.update(cx, |c, _| c.cancel_pending());
        self.git = None;
        self.git_commits = None;
        self.refresh_git(false, cx);
        // (the ignored names of the folder left do not apply to this one; they are matched again when the listing is in)
        self.ignore_serial += 1;
        self.ignored_n = 0;
        self.filter.hide = None;
        self.overlay_cancel.store(true, Ordering::Relaxed);
        self.overlays = None;
        self._overlay_task = None;
        self.overlay_soon = None;
        self.overlay_later = None;
        self._overlay_part = None;
        self.overlay_names.clear();
        self.renaming = None;
        self._rename_sub = None;
        self.renamed = None;
        self.child_counts.clear();
        self.stale_dirs.clear();
        // (the type bar's filter is the folder's: another folder starts with every type)
        if self.filter.kind.is_some() && self.kind_at.as_ref() != Some(self.location()) {
            self.filter.kind = None;
            self.kind_at = None;
        }
        self.load_inner(false, cx);
        self.start_watch(cx);
        self.warm_labels(cx);
    }

    /// The type bar's buckets, in its order: folders, images, video, audio, documents, code, text, archives, apps.
    pub const TYPE_BUCKETS: usize = 9;

    pub fn type_bucket(e: &Entry) -> usize {
        use icons::Category::*;
        match icons::category(e) {
            Folder => 0,
            Image => 1,
            Video => 2,
            Audio => 3,
            Document | Pdf | Spreadsheet => 4,
            Code => 5,
            Text | Other => 6,
            Archive => 7,
            Executable => 8,
        }
    }

    /// Items and bytes per type bucket among the items the other filters let through (cached until the listing or a filter changes).
    pub fn type_summary(&self) -> [(u32, u64); Self::TYPE_BUCKETS] {
        let mut f = self.filter.clone();
        f.kind = None;
        let key = (self.entries_gen, self.entries.len());
        if let Some((k, kf, s)) = self.type_cache.borrow().as_ref()
            && *k == key
            && *kf == f
        {
            return *s;
        }
        let mut s = [(0u32, 0u64); Self::TYPE_BUCKETS];
        for e in self.entries.iter().filter(|e| f.accepts(e)) {
            let b = &mut s[Self::type_bucket(e)];
            b.0 += 1;
            b.1 += if e.is_dir() { 0 } else { e.size };
        }
        *self.type_cache.borrow_mut() = Some((key, f, s));
        s
    }

    /// The bucket the type bar shows alone, if any.
    pub fn type_filter(&self) -> Option<usize> {
        let k = self.filter.kind.as_ref()?;
        if k.folders {
            return Some(0);
        }
        let ext = k.exts.first()?;
        self.entries.iter().find(|e| !e.is_dir() && *e.ext == **ext).map(Self::type_bucket)
    }

    /// A chip of the type bar: only that type of item is listed; the same chip again (or None) lists every type.
    pub fn set_type_filter(&mut self, bucket: Option<usize>, cx: &mut Context<Self>) {
        let bucket = bucket.filter(|b| self.type_filter() != Some(*b));
        self.filter.kind = bucket.map(|b| {
            let mut exts: Vec<Arc<str>> = Vec::new();
            if b != 0 {
                for e in self.entries.iter().filter(|e| !e.is_dir() && Self::type_bucket(e) == b) {
                    if !exts.iter().any(|x| **x == *e.ext) {
                        exts.push(e.ext.clone());
                    }
                }
            }
            rf_core::entry::KindFilter { folders: b == 0, exts }
        });
        self.kind_at = bucket.map(|_| self.location().clone());
        self.rebuild_visible(cx);
        cx.notify();
    }

    /// The localized names of the folders in the path (the breadcrumb and the tab title show them) are read from the disk on a
    /// worker, and the view is drawn again when one of them is found. The drawing itself only looks in the cache, so a place that is
    /// slow to answer cannot hold the window: until the answer comes the folders show under their real names.
    fn warm_labels(&self, cx: &mut Context<Self>) {
        let (Location::Path(path) | Location::Search { root: path, .. }) = self.location() else { return };
        let paths = crate::nav_touch::label_paths(path);
        if paths.iter().all(|p| leaf_sys::localized::is_known(p)) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let found = cx.background_spawn(async move { leaf_sys::localized::warm(paths) }).await;
            if found > 0 {
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
    }

    /// Re-lists the current folder in the background and swaps the result in, keeping
    /// selection and scroll position (used by the folder watcher and after file operations).
    pub fn soft_reload(&mut self, cx: &mut Context<Self>) {
        if (self.location().path().is_none() && !matches!(self.location(), Location::Remote(_))) || self.is_search() {
            return;
        }
        // (asked for while the first listing runs: once more when it is in)
        if self.loading {
            self.held.add(None);
            return;
        }
        if self.git.is_some() {
            self.refresh_git_soon(std::time::Duration::from_secs(2), cx);
        }
        self.load_inner(true, cx);
    }

    fn start_watch(&mut self, cx: &mut Context<Self>) {
        self._watch = None;
        self._watch_task = None;
        self.watch_library(cx);
        if self.is_search() {
            return;
        }
        let Some(path) = self.location().path().map(|p| p.to_path_buf()) else { return };
        if crate::remote::is_address_path(&path) {
            return; // no change notifications over FTP; F5 refreshes
        }
        let (tx, mut rx) = mpsc::unbounded::<Option<Vec<(String, Option<Entry>)>>>();
        // a plain folder is patched with what changed; inside an archive it is listed again
        // (read from the names alone: asking the disk here, on the UI thread, held the window for the seconds a WSL distribution
        // needs to start; a folder that is merely named like an archive is just listed again on a change)
        let patchable = !crate::nav_touch::may_hold_archive(&path);
        // Opening the directory handle can block (offline network share): do it off the UI thread.
        let setup = cx.background_spawn(async move {
            let dir = path.clone();
            leaf_sys::watch::watch_dir_changes(&path, std::time::Duration::from_millis(150), move |ch| {
                // the changed names read from the disk here, on the watcher's own thread (in
                // order, off the UI thread); None: list the whole folder again
                let patch = (patchable && !ch.rescan && !ch.names.is_empty())
                    .then(|| ch.names.into_iter().map(|n| leaf_sys::stat_entry(&dir, &n).map(|e| (n, e))).collect::<Result<Vec<_>, _>>().ok())
                    .flatten();
                let _ = tx.unbounded_send(patch);
            })
            .map_err(|e| watch_failed(&path, &e))
            .ok()
        });
        self.watch_gen += 1;
        let generation = self.watch_gen;
        self._watch_task = Some(cx.spawn(async move |this, cx| {
            let Some(w) = setup.await else { return };
            let keep = this
                .update(cx, |v, _| {
                    if v.watch_gen == generation {
                        v._watch = Some(w);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if !keep {
                return;
            }
            while let Some(patch) = rx.next().await {
                let r = this.update(cx, |v, cx| v.folder_changed(patch, cx));
                if r.is_err() {
                    break;
                }
            }
        }));
    }

    /// The watcher's report: the changed names, or `None` for "list it again". While the folder is being listed it is kept and
    /// applied once the listing is in: a listing started over at every change never finished in a large folder that was written
    /// to, and a change that came during the first listing was lost.
    fn folder_changed(&mut self, patch: Option<Vec<(String, Option<Entry>)>>, cx: &mut Context<Self>) {
        if let Some(dir) = self.location().path().map(std::path::Path::to_path_buf) {
            crate::tags::watch_changed(cx, &dir, patch.as_deref());
        }
        if !self.is_search() && (self.loading || self.soft_pending.is_some()) {
            self.held.add(patch);
            return;
        }
        match patch {
            Some(p) if !self.is_search() => self.apply_patch(p, cx),
            _ => self.soft_reload(cx),
        }
    }

    /// The changes that came while the folder was being listed, now that the listing is in.
    fn apply_held(&mut self, cx: &mut Context<Self>) {
        let held = std::mem::take(&mut self.held);
        if held.relist {
            self.soft_reload(cx);
        } else if !held.patches.is_empty() {
            self.apply_patch(held.patches, cx);
        }
    }

    pub(crate) fn selected_is_single_dir(&self) -> bool {
        self.selected.len() == 1 && self.selected.iter().all(|&i| self.entries[i as usize].is_dir())
    }

    fn load_inner(&mut self, soft: bool, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.generation += 1;
        self._load_task = None;
        // (what was held for the listing that is being started over is in the new one)
        self.held = HeldChanges::default();
        // a soft reload (watcher) keeps sizes and running walks; a real load starts over
        if !soft {
            self.props_reset();
            self.sortx_reset();
            self.folder_sizes.clear();
            self.remote_sizes.clear();
            self.video_lengths.clear();
            self.size_queue.clear();
            for (b, _) in self.size_batches.drain(..) {
                b.cancel();
            }
        }
        if soft {
            self.soft_pending = Some(Vec::new());
            self.soft_started = Instant::now();
        } else {
            self.soft_pending = None;
            self.entries = Default::default();
            self.entries_gen += 1;
            self.jobs.new_listing();
            self.parents.clear();
            self.remote_parents.clear();
            self.remote_touched.clear();
            self.hit_lines.clear();
            self.shell_items.clear();
            self.shell_title = None;
            self.search_stage = None;
            self.search_cut = None;
            self.visible.clear();
            self.unfolded = None;
            self.selected.clear();
            self.cursor = None;
            self.anchor = None;
            self.after_delete = None;
            // (a rubber band or a press under way holds indices and places of the listing that is going)
            self.marquee = None;
            self.drag_origin = None;
            self.error = None;
            self.server_error = None;
            self.reread_error = None;
            self.load_ms = None;
            // The list is drawn with no rows for the first frames of a listing, and a list with no rows throws a pending "scroll to the
            // top" away without applying it (gpui takes it before it looks at the row count): the old page's offset then stayed and
            // clamped into the new rows, opening the folder scrolled. The offset itself is set to the top here, as well.
            {
                let state = self.scroll.0.borrow_mut();
                state.base_handle.set_offset(point(px(0.), px(0.)));
            }
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            // slow sources (offline share, FTP, big network folder): show a placeholder after a
            // moment instead of a blank pane; fast folders never see it
            self._slow_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SLOW_LOAD).await;
                let _ = this.update(cx, |v, cx| {
                    if v.loading {
                        cx.notify();
                    }
                });
            }));
        }

        if let Location::Library { file, .. } = self.location().clone() {
            self.library_save = self
                .places
                .read(cx)
                .libraries
                .iter()
                .find(|l| l.file == file)
                .and_then(|l| l.default_save.clone().or_else(|| l.folders.first().cloned()))
                .map(|d| (file.clone(), d));
            self.loading = true;
            self.load_started = Instant::now();
            let generation = self.generation;
            let cancel = self.cancel.clone();
            let (tx, mut rx) = mpsc::unbounded::<Msg>();
            std::thread::Builder::new()
                .name("rf-library".into())
                .spawn(move || {
                    let Some(lib) = leaf_sys::libraries::load(&file) else {
                        let _ = tx.unbounded_send(Msg::Done(Err("Couldn't open the library".into())));
                        return;
                    };
                    let mut total = 0usize;
                    let mut last_err = None;
                    for dir in &lib.folders {
                        let parent: Arc<std::path::Path> = dir.as_path().into();
                        let r = leaf_sys::list_dir(dir, 512, &|| cancel.load(Ordering::Relaxed), &mut |b| {
                            let ps = vec![parent.clone(); b.len()];
                            let _ = tx.unbounded_send(Msg::Hits(b, ps));
                        });
                        match r {
                            Ok(n) => total += n,
                            Err(e) => last_err = Some(e.to_string()),
                        }
                    }
                    let res = if total == 0 { last_err.map_or(Ok(0), Err) } else { Ok(total) };
                    let _ = tx.unbounded_send(Msg::Done(res));
                })
                .ok();
            self._load_task = Some(cx.spawn(async move |this, cx| {
                let mut msgs = Vec::new();
                while let Some(m) = rx.next().await {
                    msgs.push(m);
                }
                let _ = this.update(cx, |v, cx| v.apply(generation, msgs, cx));
            }));
            cx.notify();
            return;
        }
        if let Location::Shell { parsing, .. } = self.location().clone() {
            self.loading = true;
            self.load_started = Instant::now();
            let generation = self.generation;
            let cancel = self.cancel.clone();
            let (tx, mut rx) = mpsc::unbounded::<Msg>();
            std::thread::Builder::new()
                .name("rf-shell-list".into())
                .spawn(move || {
                    use leaf_sys::shellfolder as sf;
                    if let Some(n) = sf::display_name(&parsing) {
                        let _ = tx.unbounded_send(Msg::ShellName(n));
                    }
                    let r = sf::list(&parsing, &|| cancel.load(Ordering::Relaxed), &mut |batch| {
                        let es = batch
                            .iter()
                            .map(|c| {
                                let kind = if c.is_folder { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File };
                                Entry::new(&c.name, kind, c.size.unwrap_or(0), c.modified_ms.unwrap_or(0), 0, 0)
                            })
                            .collect();
                        let _ = tx.unbounded_send(Msg::Shell(es, batch));
                    });
                    let _ = tx.unbounded_send(Msg::Done(r.map_err(|e| format!("{e:#}"))));
                })
                .ok();
            self._load_task = Some(cx.spawn(async move |this, cx| {
                while let Some(first) = rx.next().await {
                    let mut msgs = vec![first];
                    while let Ok(m) = rx.try_recv() {
                        msgs.push(m);
                    }
                    if this.update(cx, |v, cx| v.apply(generation, msgs, cx)).is_err() {
                        break;
                    }
                }
            }));
            // a share or a phone that gives no first answer: said so (the shell's call cannot be interrupted; it is told to stop at its
            // next step, and what it gives later is dropped)
            let stop = self.cancel.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(15)).await;
                let _ = this.update(cx, |v, cx| {
                    if v.generation == generation && v.loading && v.entries.is_empty() {
                        stop.store(true, Ordering::Relaxed);
                        v.generation += 1;
                        v.loading = false;
                        v.error = Some(t!("Not answering. If this is a phone, unlock it and set USB to file transfer; a computer on the network may be off. Then refresh.").to_string());
                        cx.notify();
                    }
                });
            })
            .detach();
            cx.notify();
            return;
        }
        if let Location::Tag(id) = self.location().clone() {
            let paths = cx.global::<crate::tags::Tags>().0.paths_with(id);
            self.loading = true;
            self.load_started = Instant::now();
            let generation = self.generation;
            let (tx, mut rx) = mpsc::unbounded::<Msg>();
            let looked_out = Arc::new(std::sync::Mutex::new(Vec::new()));
            let looked_in = looked_out.clone();
            std::thread::spawn(move || {
                use leaf_sys::fileattr::MetadataExt;
                let mut es = Vec::new();
                let mut ps: Vec<Arc<std::path::Path>> = Vec::new();
                let mut looked = Vec::with_capacity(paths.len());
                for p in paths {
                    match std::fs::symlink_metadata(&p) {
                        Ok(m) => {
                            looked.push((p.clone(), Some((m.file_attributes(), m.is_dir()))));
                            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            let kind = if m.is_dir() { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File };
                            es.push(Entry::new(
                                &name,
                                kind,
                                m.file_size(),
                                format::filetime_to_unix_ms(m.last_write_time()),
                                format::filetime_to_unix_ms(m.creation_time()),
                                m.file_attributes(),
                            ));
                            ps.push(p.parent().unwrap_or(&p).into());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if crate::tags::drive_is_present(&p) {
                                looked.push((p, None));
                            }
                        }
                        Err(_) => {}
                    }
                }
                *looked_in.lock().unwrap_or_else(|e| e.into_inner()) = looked;
                let n = es.len();
                let _ = tx.unbounded_send(Msg::Hits(es, ps));
                let _ = tx.unbounded_send(Msg::Done(Ok(n)));
            });
            self._load_task = Some(cx.spawn(async move |this, cx| {
                let mut msgs = Vec::new();
                while let Some(m) = rx.next().await {
                    msgs.push(m);
                }
                let looked = std::mem::take(&mut *looked_out.lock().unwrap_or_else(|e| e.into_inner()));
                let _ = this.update(cx, |v, cx| {
                    crate::tags::record_looked(cx, looked);
                    v.apply(generation, msgs, cx);
                });
            }));
            cx.notify();
            return;
        }
        if let Location::Remote(dir) = self.location().clone() {
            // not a local folder: listed through the virtual filesystem on a worker (local folders never come here)
            if !soft {
                self.loading = true;
                self.load_started = Instant::now();
            }
            let generation = self.generation;
            let cancel = self.cancel.clone();
            let (tx, mut rx) = mpsc::unbounded::<Msg>();
            std::thread::Builder::new()
                .name("rf-remote-list".into())
                .spawn(move || {
                    let r = crate::remote::list(&dir, &|| cancel.load(Ordering::Relaxed), &mut |b| {
                        let _ = tx.unbounded_send(Msg::Batch(b));
                    });
                    let _ = tx.unbounded_send(Msg::Done(r));
                })
                .ok();
            self._load_task = Some(cx.spawn(async move |this, cx| {
                while let Some(first) = rx.next().await {
                    let mut msgs = vec![first];
                    while let Ok(m) = rx.try_recv() {
                        msgs.push(m);
                    }
                    if this.update(cx, |v, cx| v.apply(generation, msgs, cx)).is_err() {
                        break;
                    }
                }
            }));
            cx.notify();
            return;
        }
        if let Location::RemoteSearch { root, query } = self.location().clone() {
            self.loading = true;
            self.load_started = Instant::now();
            self.search_stage = Some(SearchStage::Server);
            let generation = self.generation;
            let cancel = self.cancel.clone();
            let include_hidden = self.filter.show_hidden;
            let (tx, mut rx) = mpsc::unbounded::<Msg>();
            std::thread::Builder::new()
                .name("rf-remote-search".into())
                .spawn(move || {
                    let r = crate::remote_search::run(&root, &query, include_hidden, &cancel, &mut |es, dirs| {
                        let _ = tx.unbounded_send(Msg::RemoteHits(es, dirs));
                    });
                    let r = r.map(|(n, cut)| {
                        if cut {
                            let _ = tx.unbounded_send(Msg::Cut(n));
                        }
                        n
                    });
                    let _ = tx.unbounded_send(Msg::Done(r));
                })
                .ok();
            self._load_task = Some(cx.spawn(async move |this, cx| {
                while let Some(first) = rx.next().await {
                    let mut msgs = vec![first];
                    while let Ok(m) = rx.try_recv() {
                        msgs.push(m);
                    }
                    if this.update(cx, |v, cx| v.apply(generation, msgs, cx)).is_err() {
                        break;
                    }
                }
            }));
            cx.notify();
            return;
        }
        let Some(path) = self.location().path().map(|p| p.to_path_buf()) else {
            self.loading = false;
            cx.notify();
            return;
        };
        if !soft {
            self.loading = true;
            self.load_started = Instant::now();
        }
        let generation = self.generation;
        let cancel = self.cancel.clone();
        let (tx, mut rx) = mpsc::unbounded::<Msg>();
        if crate::remote::is_address_path(&path) {
            // an address kept as a path by an older leaf (history, a saved tab): it opens as a remote place from the address
            // bar or the Hosts list; as a path there is nothing to list
            let _ = tx.unbounded_send(Msg::Done(Err(t!("Open this address again from the address bar").to_string())));
        } else if let Some(server) = leaf_sys::network::server_root(&path) {
            std::thread::Builder::new()
                .name("rf-shares".into())
                .spawn(move || {
                    // a server that wants a login before it lists its shares (Windows): `\\host\IPC$`, then once more
                    let r = match leaf_sys::network::shares(&server) {
                        Err(e) => match crate::remote::unc_login(&path, &e) {
                            Some(Ok(())) => leaf_sys::network::shares(&server),
                            Some(Err(msg)) => Err(std::io::Error::other(msg)),
                            None => Err(e),
                        },
                        ok => ok,
                    };
                    let r = r.map(|list| {
                        let es: Vec<Entry> = list
                            .iter()
                            .map(|s| Entry::new(&s.name, rf_core::EntryKind::Dir, 0, 0, 0, 0x10))
                            .collect();
                        let n = es.len();
                        let _ = tx.unbounded_send(Msg::Batch(es));
                        n
                    });
                    let _ = tx.unbounded_send(Msg::Done(r.map_err(|e| e.to_string())));
                })
                .ok();
        } else if let Location::Search { root, query } = self.location().clone() {
            let include_hidden = self.filter.show_hidden;
            let hide_ignored = cx.global::<crate::settings::Settings>().hide_ignored;
            let use_index = cx.global::<crate::settings::Settings>().search_index;
            // "modified:today" is no part of the name looked for: the hits are cut by day as they arrive (see `Msg::Hits`)
            let query = rf_core::search_date::split(&query, chrono::Local::now().date_naive()).text;
            // (only a date asked: nothing to look up in an index, the folder is walked)
            let named = !query.is_empty();
            // "tag:Kırmızı" / "etiket:kırmızı": tagged items under this folder (Files' tag: query)
            let tag_paths: Option<Vec<PathBuf>> = {
                let lower = rf_core::entry::fold_case(&query);
                lower.strip_prefix("tag:").map(|expr| {
                    // "tag:kırmızı AND iş", "tag:kırmızı OR mavi NOT bitti" (left to right)
                    let store = &cx.global::<crate::tags::Tags>().0;
                    let with = |name: &str| -> Vec<PathBuf> {
                        store
                            .defs
                            .iter()
                            .filter(|d| rf_core::entry::fold_case(&d.name) == name || rf_core::entry::fold_case(&crate::i18n::td(&d.name)) == name)
                            .flat_map(|d| store.paths_with(d.id))
                            .filter(|p| p.starts_with(&root))
                            .collect()
                    };
                    let all = || -> Vec<PathBuf> { store.defs.iter().flat_map(|d| store.paths_with(d.id)).filter(|p| p.starts_with(&root)).collect() };
                    crate::tags::eval_query(&crate::tags::parse_query(expr), &with, &all)
                })
            };
            // "content:text" / "regex:pattern": the files are read for it (see rf_core::content_search)
            let content = rf_core::content_search::matcher(&query);
            std::thread::Builder::new()
                .name("rf-search".into())
                .spawn(move || {
                    if let Some(re) = content {
                        let _ = tx.unbounded_send(Msg::Stage(SearchStage::Contents));
                        let re = match re {
                            Ok(re) => re,
                            Err(e) => {
                                let _ = tx.unbounded_send(Msg::Done(Err(format!("{}: {e}", crate::t!("Not a valid pattern")))));
                                return;
                            }
                        };
                        let (mut es, mut ps, mut ls) = (Vec::new(), Vec::new(), Vec::new());
                        let mut last = std::time::Instant::now();
                        let flush = |es: &mut Vec<Entry>, ps: &mut Vec<Arc<std::path::Path>>, ls: &mut Vec<(PathBuf, usize, String)>| {
                            if !es.is_empty() {
                                let _ = tx.unbounded_send(Msg::Lines(std::mem::take(ls)));
                                let _ = tx.unbounded_send(Msg::Hits(std::mem::take(es), std::mem::take(ps)));
                            }
                        };
                        const MOST: usize = 5_000;
                        let n = rf_core::content_search::search(&root, &re, include_hidden, hide_ignored, MOST, &|| cancel.load(Ordering::Relaxed), &mut |p, size, line, text| {
                            use leaf_sys::fileattr::MetadataExt;
                            let ms = |t: std::io::Result<std::time::SystemTime>| t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64);
                            let (mod_ms, cre_ms, attrs) = std::fs::metadata(p).map_or((0, 0, 0), |m| (ms(m.modified()), ms(m.created()), m.file_attributes()));
                            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            es.push(Entry::new(&name, rf_core::EntryKind::File, size, mod_ms, cre_ms, attrs));
                            ps.push(p.parent().unwrap_or(p).into());
                            ls.push((p.to_path_buf(), line, text.to_string()));
                            if es.len() >= 32 || last.elapsed() > std::time::Duration::from_millis(120) {
                                flush(&mut es, &mut ps, &mut ls);
                                last = std::time::Instant::now();
                            }
                        });
                        flush(&mut es, &mut ps, &mut ls);
                        if n >= MOST {
                            let _ = tx.unbounded_send(Msg::Cut(n));
                        }
                        let _ = tx.unbounded_send(Msg::Done(Ok(n)));
                        return;
                    }
                    if let Some(paths) = tag_paths {
                        let mut es = Vec::new();
                        let mut ps: Vec<Arc<std::path::Path>> = Vec::new();
                        for p in paths {
                            use leaf_sys::fileattr::MetadataExt;
                            let Ok(m) = std::fs::metadata(&p) else { continue };
                            let ms = |t: std::io::Result<std::time::SystemTime>| {
                                t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64)
                            };
                            let kind = if m.is_dir() { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File };
                            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            es.push(Entry::new(&name, kind, if m.is_dir() { 0 } else { m.len() }, ms(m.modified()), ms(m.created()), m.file_attributes()));
                            ps.push(p.parent().unwrap_or(&p).into());
                        }
                        let n = es.len();
                        let _ = tx.unbounded_send(Msg::Hits(es, ps));
                        let _ = tx.unbounded_send(Msg::Done(Ok(n)));
                        return;
                    }
                    // 1. our name index (milliseconds) when it covers this folder
                    const MOST: usize = 50_000;
                    let glob = query.contains(['*', '?']);
                    let mut seen: Option<std::collections::HashSet<String>> = None;
                    let mut found = 0usize;
                    let t_index = std::time::Instant::now();
                    let _ = tx.unbounded_send(Msg::Stage(SearchStage::Index));
                    // (Windows Search gave up on: the walk keeps saying so)
                    let mut windows_silent = false;
                    // (an older index that is still being brought up to date: the disk is walked as well for what it does not know)
                    let behind = leaf_sys::indexer::behind(&root);
                    if named && let Some(paths) = leaf_sys::indexer::search(&query, &root, include_hidden, MOST) {
                        if paths.len() >= MOST {
                            let _ = tx.unbounded_send(Msg::Cut(paths.len()));
                        }
                        let looked_up = t_index.elapsed();
                        found = send_index_hits(&paths, &tx, &cancel);
                        log::info!("search: the index answered \"{query}\" in {} with {} hits ({looked_up:?} to find, {:?} with details)", root.display(), found, t_index.elapsed());
                        seen = Some(paths.iter().map(|p| rf_core::pathkey::path_key(p)).collect());
                    }
                    // 2. Windows Search (names + contents + AQS) where the folder is indexed: with
                    //    our index, only what it adds (matches inside files)
                    // (both asked of Windows' search service, which can hang where it is broken or switched off: issue 67, "it just
                    // says loading": each answer is waited for only so long, then the disk is walked as where nothing is indexed)
                    let indexed = use_index && !glob && named && {
                        let r = root.clone();
                        within(Duration::from_secs(3), move || leaf_sys::wsearch::is_indexed(&r)).unwrap_or_else(|| {
                            log::warn!("search: Windows Search did not say in 3 s whether {} is indexed; walking instead", root.display());
                            false
                        })
                    };
                    if indexed {
                        let _ = tx.unbounded_send(Msg::Stage(SearchStage::Windows));
                        let tx2 = tx.clone();
                        let seen2 = seen.clone();
                        let (root2, query2, cancel2) = (root.clone(), query.clone(), cancel.clone());
                        // its own stop, so that a search that gives nothing for long can be left
                        let given_up = Arc::new(AtomicBool::new(false));
                        let given_up2 = given_up.clone();
                        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                        let delivered2 = delivered.clone();
                        let (done_tx, done_rx) = std::sync::mpsc::channel();
                        let _ = std::thread::Builder::new().name("rf-wsearch".into()).spawn(move || {
                            let stop = || cancel2.load(Ordering::Relaxed) || given_up2.load(Ordering::Relaxed);
                            let r = leaf_sys::wsearch::search(&root2, &query2, MOST, &stop, &mut |hits| {
                                delivered2.fetch_add(hits.len().max(1), Ordering::Relaxed);
                                let mut es = Vec::with_capacity(hits.len());
                                let mut ps = Vec::with_capacity(hits.len());
                                for h in hits {
                                    if !include_hidden && h.entry.is_hidden() {
                                        continue;
                                    }
                                    if seen2.as_ref().is_some_and(|s| s.contains(&rf_core::pathkey::path_key(&h.path))) {
                                        continue;
                                    }
                                    let parent: Arc<std::path::Path> = h.path.parent().unwrap_or(&h.path).into();
                                    ps.push(parent);
                                    es.push(h.entry);
                                }
                                let _ = tx2.unbounded_send(Msg::Hits(es, ps));
                            });
                            let _ = done_tx.send(r.map(|n| n as usize).map_err(|e| format!("{e:#}")));
                        });
                        let started = std::time::Instant::now();
                        let r = loop {
                            match done_rx.recv_timeout(Duration::from_millis(250)) {
                                Ok(r) => break Some(r),
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break Some(Err("the Windows Search thread ended".into())),
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            }
                            if cancel.load(Ordering::Relaxed) {
                                return;
                            }
                            if delivered.load(Ordering::Relaxed) == 0 && started.elapsed() >= WSEARCH_SILENCE {
                                given_up.store(true, Ordering::Relaxed);
                                let _ = tx.unbounded_send(Msg::Stage(SearchStage::WindowsSilent));
                                windows_silent = true;
                                log::warn!("search: Windows Search gave nothing for \"{query}\" in {} s; walking instead", WSEARCH_SILENCE.as_secs());
                                break None;
                            }
                        };
                        match r {
                            Some(Ok(n)) => {
                                if n >= MOST {
                                    let _ = tx.unbounded_send(Msg::Cut(n));
                                }
                                let _ = tx.unbounded_send(Msg::Done(Ok(n + found)));
                                return;
                            }
                            Some(Err(e)) if seen.is_none() => log::warn!("index search failed, walking instead: {e}"),
                            Some(Err(e)) => log::warn!("Windows Search failed: {e}"),
                            None => {}
                        }
                    }
                    if seen.is_some() && !behind {
                        let _ = tx.unbounded_send(Msg::Done(Ok(found)));
                        return;
                    }
                    // 3. walking the disk
                    if !windows_silent {
                        let _ = tx.unbounded_send(Msg::Stage(SearchStage::Walk));
                    }
                    let q = leaf_sys::search::SearchQuery { root, pattern: query, include_hidden, max_results: MOST };
                    let tx2 = tx.clone();
                    let r = leaf_sys::search::search(&q, &|| cancel.load(Ordering::Relaxed), &mut |hits| {
                        let mut es = Vec::with_capacity(hits.len());
                        let mut ps = Vec::with_capacity(hits.len());
                        for h in hits {
                            if seen.as_ref().is_some_and(|s| s.contains(&rf_core::pathkey::path_key(&h.path))) {
                                continue;
                            }
                            let parent: Arc<std::path::Path> = h.path.parent().unwrap_or(&h.path).into();
                            ps.push(parent);
                            es.push(h.entry);
                        }
                        let _ = tx2.unbounded_send(Msg::Hits(es, ps));
                    });
                    if let Ok(s) = &r && s.truncated {
                        let _ = tx.unbounded_send(Msg::Cut(s.hits as usize));
                    }
                    let _ = tx.unbounded_send(Msg::Done(r.map(|s| s.hits as usize).map_err(|e| e.to_string())));
                })
                .ok();
        } else {
        let spec = (self.filter.clone(), self.sort, self.effective_group());
        std::thread::Builder::new()
            .name("rf-list".into())
            .spawn(move || {
                let tx2 = tx.clone();
                let mut all: Vec<Entry> = Vec::new();
                let mut as_admin = if crate::archive_view::split(&path).is_none() { crate::admin::list(&path) } else { None };
                let r = match crate::archive_view::split(&path) {
                    // inside an archive: list its entries like a folder
                    // a protected archive asks for its password first (zip lists without one,
                    // but every open/copy would fail later)
                    Some((archive, inner)) => match crate::archive_view::password_gate(&archive) {
                        Some(wrong) => Err(format!("{}{}{}", crate::archive_view::PASSWORD_MARK, wrong as u8, archive.display())),
                        None => crate::archive_view::list_inside(&archive, &inner)
                            .map(|es| {
                                let n = es.len();
                                all.extend(es.iter().cloned());
                                let _ = tx2.unbounded_send(Msg::Batch(es));
                                n
                            })
                            .map_err(|e| match crate::archive_view::password_problem(&e) {
                                Some(wrong) => format!("{}{}{}", crate::archive_view::PASSWORD_MARK, wrong as u8, archive.display()),
                                None => format!("{e:#}"),
                            }),
                    },
                    // (LEAF_MOCKUP_DEMO: the mockup's made-up folders, from memory)
                    None if crate::mockup_demo::list(&path).is_some() => match crate::mockup_demo::list(&path) {
                        Some(crate::mockup_demo::Listing::Entries(es)) => {
                            let n = es.len();
                            all.extend(es.iter().cloned());
                            let _ = tx2.unbounded_send(Msg::Batch(es));
                            Ok(n)
                        }
                        _ => {
                            while !cancel.load(Ordering::Relaxed) {
                                std::thread::sleep(std::time::Duration::from_millis(200));
                            }
                            Ok(0)
                        }
                    },
                    // a folder the user chose to see as administrator ("Retry as administrator" on its "access denied")
                    None if as_admin.is_some() => as_admin.take().unwrap_or_else(|| Ok(Vec::new())).map(|mut es| {
                        rf_core::tssource::mark_ts_sources(&path, &mut es);
                        let n = es.len();
                        all.extend(es.iter().cloned());
                        let _ = tx2.unbounded_send(Msg::Batch(es));
                        n
                    }),
                    None => {
                        let mut list = || {
                            leaf_sys::list_dir(&path, 512, &|| cancel.load(Ordering::Relaxed), &mut |mut b| {
                                rf_core::tssource::mark_ts_sources(&path, &mut b);
                                all.extend(b.iter().cloned());
                                let _ = tx2.unbounded_send(Msg::Batch(b));
                            })
                        };
                        let r = list();
                        // a `\\host\share` that wants a login (Windows): leaf's dialog or the saved password, then once more
                        match r.as_ref().err().and_then(crate::remote::list_error_io).and_then(|io| crate::remote::unc_login(&path, &io)) {
                            Some(Ok(())) => list().map_err(|e| e.to_string()),
                            Some(Err(msg)) => Err(msg),
                            None => r.map_err(|e| e.to_string()),
                        }
                    }
                };
                // (a sort by tag or path is made from ranks the view makes after the listing: a by-name view
                // made here would be thrown away)
                if r.is_ok() && !cancel.load(Ordering::Relaxed) && !spec.1.key.needs_ranks() {
                    let _ = tx.unbounded_send(Msg::View(compute_view(&all, &spec.0, spec.1, spec.2, None)));
                }
                let _ = tx.unbounded_send(Msg::Done(r.map_err(|e| e.to_string())));
            })
            .ok();
        }

        self._load_task = Some(cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut msgs = vec![first];
                while let Ok(m) = rx.try_recv() {
                    msgs.push(m);
                }
                let alive = this.update(cx, |v, cx| v.apply(generation, msgs, cx)).is_ok();
                if !alive {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn apply(&mut self, generation: u64, msgs: Vec<Msg>, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        if self.soft_pending.is_some() {
            self.apply_soft(msgs, cx);
            return;
        }
        let mut done = false;
        let mut view = self.jobs.listing_view.take();
        let had = self.entries.len();
        for m in msgs {
            match m {
                Msg::View(v) => view = Some(v),
                Msg::Batch(b) => {
                    Arc::make_mut(&mut self.entries).extend(b);
                    self.entries_gen += 1;
                }
                Msg::Hits(mut es, mut ps) => {
                    // a search with "modified:..." keeps the hits of those days; "kind:pictures" keeps pictures only
                    if let Location::Search { query, .. } = self.location() {
                        let split = rf_core::search_date::split(query, chrono::Local::now().date_naive());
                        if split.modified.is_some() || split.pictures {
                            let keep: Vec<bool> = es.iter().map(|e| split.modified.is_none_or(|d| d.contains_ms(e.modified_ms)) && (!split.pictures || rf_core::search_date::is_picture(&e.name))).collect();
                            let mut k = keep.iter();
                            es.retain(|_| *k.next().unwrap_or(&true));
                            let mut k = keep.iter();
                            ps.retain(|_| *k.next().unwrap_or(&true));
                        }
                    }
                    Arc::make_mut(&mut self.entries).extend(es);
                    self.entries_gen += 1;
                    self.parents.extend(ps);
                }
                Msg::RemoteHits(es, dirs) => {
                    Arc::make_mut(&mut self.entries).extend(es);
                    self.entries_gen += 1;
                    self.remote_parents.extend(dirs);
                }
                Msg::Lines(ls) => {
                    for (p, n, text) in ls {
                        self.hit_lines.insert(p, (n, text));
                    }
                }
                Msg::Shell(es, items) => {
                    Arc::make_mut(&mut self.entries).extend(es);
                    self.entries_gen += 1;
                    self.shell_items.extend(items);
                }
                Msg::ShellName(n) => self.shell_title = Some(n),
                Msg::Stage(s) => self.search_stage = Some(s),
                Msg::Cut(n) => self.search_cut = Some(n),
                Msg::Done(r) => {
                    done = true;
                    self.loading = false;
                    self.search_stage = None;
                    self.apply_adaptive();
                    self.load_ms = Some(self.load_started.elapsed().as_millis());
                    crate::this_pc::note_open(self.load_started.elapsed().as_millis() as u64, self.entries.len());
                    crate::ext::emit(cx, || crate::ext::Event::FolderOpened {
                        path: self.location().path().map(std::path::Path::to_path_buf),
                        kind: match self.location() {
                            Location::Path(_) => crate::ext::PlaceKind::Folder,
                            Location::Remote(_) => crate::ext::PlaceKind::Remote,
                            Location::Search { .. } | Location::RemoteSearch { .. } | Location::Tag(_) | Location::Library { .. } | Location::Shell { .. } => crate::ext::PlaceKind::List,
                            _ => crate::ext::PlaceKind::Page,
                        },
                        items: self.entries.len(),
                        load_ms: self.load_started.elapsed().as_millis(),
                    });
                    if trace_live() {
                        log::info!("live: listed {} entries in {} ms", self.entries.len(), self.load_started.elapsed().as_millis());
                    }
                    if let Err(e) = r {
                        if let Some(rest) = e.strip_prefix(crate::archive_view::PASSWORD_MARK) {
                            // "<0|1><archive path>": ask the workspace to prompt for it
                            let wrong = rest.starts_with('1');
                            let archive = PathBuf::from(&rest[1..]);
                            self.error = Some(t!("This archive is password protected").to_string());
                            cx.emit(FolderEvent::NeedPassword(archive, wrong));
                        } else if e != "Cancelled" {
                            self.error = Some(e);
                        }
                    }
                }
            }
        }
        // Small folders: keep fully sorted while streaming. Big ones: show what is there, sort once, off this thread, at the end.
        let big = self.entries.len() > SYNC_MAX;
        if done && self.try_install_view(view.take(), cx) {
            // sorted on the listing thread
        } else if !big {
            self.rebuild_visible(cx);
        } else {
            self.jobs.listing_view = view.filter(|_| !done);
            // (appended as they came: a grouped list keeps the rows it has until the end)
            if self.effective_group() == GroupBy::None {
                let from = had.min(self.entries.len());
                let (entries, filter) = (&self.entries, &self.filter);
                self.visible.extend((from as u32..entries.len() as u32).filter(|&i| filter.accepts(&entries[i as usize])));
            }
            if done {
                self.rebuild_visible(cx);
            }
        }
        if done {
            self.resort_for_sizes(cx);
            self.refresh_overlays(cx);
            self.refresh_ignored(cx);
            self.apply_reselect(cx);
            // a sort by tag or path makes its ranks now that the listing is complete
            self.sortx_ensure(cx);
            if self.error.is_none() {
                self.apply_held(cx);
            }
        }
        cx.notify();
    }

    /// What tells item `i` from the others of a list gathered from many folders.
    fn item_key(&self, i: usize) -> (String, String) {
        let folder = self.parents.get(i).map(|p| p.to_string_lossy().into_owned()).or_else(|| self.remote_parents.get(i).map(|p| p.to_string()));
        (folder.unwrap_or_default(), self.entries.get(i).map(|e| e.name.to_string()).unwrap_or_default())
    }

    fn place_now(&self) -> KeptPlace {
        KeptPlace {
            selected: self.selected.iter().map(|&i| self.item_key(i as usize)).collect(),
            cursor: self.cursor.and_then(|vi| self.visible.get(vi)).map(|&i| self.item_key(i as usize)),
            offset: self.scroll.0.borrow().base_handle.offset(),
        }
    }

    /// The selection, the cursor and the scroll of before F5, on the list that was read again. What the user has selected or
    /// scrolled in the meantime stays.
    fn put_back_place(&mut self) {
        if self.loading {
            return;
        }
        let Some(kept) = self.kept_place.take() else { return };
        if self.selected.is_empty() {
            for (vi, &i) in self.visible.iter().enumerate() {
                let key = self.item_key(i as usize);
                if kept.cursor.as_ref() == Some(&key) {
                    self.cursor = Some(vi);
                    self.anchor = Some(vi);
                }
                if kept.selected.contains(&key) {
                    self.selected.insert(i);
                }
            }
        }
        let mut state = self.scroll.0.borrow_mut();
        if state.base_handle.offset().y == px(0.) {
            // (the new listing's own "scroll to the top" may still be waiting)
            state.deferred_scroll_to_item = None;
            state.base_handle.set_offset(kept.offset);
        }
    }

    /// The selected names, sorted: what stays the same when the listing is read again.
    fn selected_names(&self) -> Vec<Arc<str>> {
        let mut names: Vec<Arc<str>> = self.selected.iter().filter_map(|&i| self.entries.get(i as usize)).map(|e| e.name.clone()).collect();
        names.sort_unstable();
        names
    }

    /// Takes the items called one of `names` out of the selection: they are leaving the folder under that name.
    pub(crate) fn deselect_names(&mut self, names: &[String]) {
        let entries = &self.entries;
        self.selected.retain(|&i| !entries.get(i as usize).is_some_and(|e| names.iter().any(|n| *n.as_str() == *e.name)));
    }

    /// Where a name asked for by `reselect` has to be: see `meant`.
    fn reselect_folder(&self) -> Option<Option<PathBuf>> {
        self.is_search().then(|| self.current_dir())
    }

    fn apply_reselect(&mut self, cx: &mut Context<Self>) {
        // (the list is about to change: asked again when it has)
        if self.jobs.busy() {
            return;
        }
        self.put_back_place();
        if let Some((names, until, seen)) = self.reselect_many.take()
            && seen == self.selected_names()
        {
            let want: HashSet<&str> = names.iter().map(String::as_str).collect();
            // as for one new item (below): the name filter and the type bar go when they leave one of them out
            if self.reveal_many && self.entries.iter().any(|e| want.contains(&*e.name) && hidden_by_filter(&self.filter, e)) {
                self.filter.query.clear();
                self.filter.kind = None;
                self.kind_at = None;
                self.rebuild_visible(cx);
                cx.notify();
                self.reselect_many = Some((names, until, self.selected_names()));
                // (a long list is filtered off this thread, which asks again when it has)
                if !self.jobs.busy() {
                    self.apply_reselect(cx);
                }
                return;
            }
            let folder = self.reselect_folder();
            let only_in = folder.as_ref().map(Option::as_deref);
            let found: Vec<usize> = self.visible.iter().enumerate().filter(|&(_, &i)| want.contains(&*self.entries[i as usize].name) && meant(&self.parents, i, only_in)).map(|(vi, _)| vi).collect();
            if !found.is_empty() {
                self.selected.clear();
                for &vi in &found {
                    self.selected.insert(self.visible[vi]);
                }
                self.cursor = found.first().copied();
                self.anchor = found.first().copied();
                self.scroll.scroll_to_item(self.list_row(found[0]), ScrollStrategy::Center);
                cx.notify();
            }
            // keep waiting for the rest while the watcher catches up
            if found.len() < want.len() && Instant::now() < until {
                self.reselect_many = Some((names, until, self.selected_names()));
            }
        }
        // (the listing no longer holds the old name of a rename that was under way: it landed, and the rows show their own names)
        if let Some((old, _)) = &self.renamed
            && !self.entries.iter().any(|e| *e.name == **old)
        {
            self.renamed = None;
        }
        if let Some(name) = self.reselect.take() {
            let folder = self.reselect_folder();
            let only_in = folder.as_ref().map(Option::as_deref);
            if let Some(vi) = self.visible.iter().position(|&i| &*self.entries[i as usize].name == name && meant(&self.parents, i, only_in)) {
                self.select_only(vi);
                self.scroll.scroll_to_item(self.list_row(vi), ScrollStrategy::Nearest);
                if std::mem::take(&mut self.rename_after_load) {
                    self.pending_rename = true;
                }
            } else if self.rename_after_load {
                // not there yet (watcher lag) — keep waiting for the next refresh
                let hidden = self.entries.iter().any(|e| *e.name == *name && hidden_by_filter(&self.filter, e));
                self.reselect = Some(name);
                // a new item that the name filter or the type bar leaves out: they go, so that it is seen and can be named
                if hidden {
                    self.filter.query.clear();
                    self.filter.kind = None;
                    self.kind_at = None;
                    self.rebuild_visible(cx);
                    cx.notify();
                    // (a long list is filtered off this thread, which asks again when it has)
                    if !self.jobs.busy() {
                        self.apply_reselect(cx);
                    }
                    return;
                }
            }
        }
        self.after_delete_apply(cx);
        // in the columns layout a folder is entered on its first item, as in yazi (issue 51: "When entering a folder, you first have
        // to press down on the arrow keys to focus on the top entry"): Right goes on into it at once
        if self.shown_mode() == ViewMode::Columns && self.cursor.is_none() && self.reselect.is_none() && !self.loading && !self.visible.is_empty() {
            self.select_only(0);
        }
        let _ = cx;
    }

    fn apply_soft(&mut self, msgs: Vec<Msg>, cx: &mut Context<Self>) {
        let mut done = false;
        let mut view = None;
        for m in msgs {
            match m {
                Msg::View(v) => view = Some(v),
                Msg::Batch(b) => {
                    if let Some(p) = self.soft_pending.as_mut() {
                        p.extend(b)
                    }
                }
                Msg::Hits(..) | Msg::RemoteHits(..) | Msg::Lines(_) | Msg::Shell(..) | Msg::ShellName(_) | Msg::Stage(_) | Msg::Cut(_) => {}
                // (not "Network path not found": a share that hiccups is not a folder that is gone)
                Msg::Done(Err(e)) if e == leaf_sys::ListError::NotFound.to_string() => {
                    // The folder we are showing was deleted/renamed away: step up.
                    self.soft_pending = None;
                    if let Some(parent) = self.location().parent() {
                        self.navigate(parent, cx);
                    }
                    return;
                }
                // what was read so far is not the folder: the list stays as it was, and says why it is not newer
                Msg::Done(Err(e)) => {
                    self.soft_pending = None;
                    self.reread_error = Some(e);
                    cx.notify();
                    return;
                }
                Msg::Done(Ok(_)) => done = true,
            }
        }
        if !done {
            return;
        }
        let Some(new_entries) = self.soft_pending.take() else { return };
        self.error = None;
        self.reread_error = None;
        self.folders_moved(new_entries.iter(), cx);
        self.swap_in(Change::Relist(new_entries, view), cx);
        self.apply_held(cx);
    }

    /// Changed entries read from the disk (the folder watcher): `found` is each changed name
    /// with what is there now (None: gone). The rest of the listing is kept; the sort order is
    /// patched too (no relisting, no sort).
    fn apply_patch(&mut self, found: Vec<(String, Option<Entry>)>, cx: &mut Context<Self>) {
        if self.git.is_some() {
            // only `.git` itself changed (another tool at work in the repository, a commit from a terminal): the status follows, but not at once
            let only_git = !found.is_empty() && found.iter().all(|(n, _)| n == ".git");
            self.refresh_git_soon(std::time::Duration::from_secs(if only_git { 5 } else { 2 }), cx);
        }
        self.folders_moved(found.iter().filter_map(|(_, e)| e.as_ref()), cx);
        self.soft_started = Instant::now();
        self.overlay_names.extend(found.iter().map(|(n, _)| Arc::<str>::from(n.as_str())));
        self.swap_in(Change::Patch(found), cx);
    }

    /// The entries of the old listing that are missing from `new` and that an extension asked to keep painted (see
    /// `ext::Registrar::on_rows_leave`); `self.ghosts` is made to match, and a timer ends their time on screen.
    fn ghosts_to_keep(&mut self, new: &[Entry], cx: &mut Context<Self>) -> Vec<Entry> {
        let mut out = Vec::new();
        let (Some(dir), true) = (self.location().path().map(std::path::Path::to_path_buf), self.view_mode == ViewMode::Details) else {
            self.ghosts.clear();
            return out;
        };
        let present: HashSet<&Arc<str>> = new.iter().map(|e| &e.name).collect();
        let mut names = HashSet::new();
        let mut soonest: Option<Duration> = None;
        for e in self.entries.iter() {
            let there = present.contains(&e.name);
            // (a name that is still in the new listing and is no ghost is a file like any other)
            if there && !self.ghosts.contains(&e.name) {
                continue;
            }
            if let Some(left) = crate::ext::keep_for(&dir.join(&*e.name)) {
                names.insert(e.name.clone());
                soonest = Some(soonest.map_or(left, |s| s.min(left)));
                // (an old ghost is in the new listing already: the watcher's patch keeps what it did not hear of)
                if !there {
                    out.push(e.clone());
                }
            }
        }
        self.ghosts = names;
        if let Some(after) = soonest {
            // (when it is over the gap closes: the listing is swapped again, without them)
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(after + Duration::from_millis(20)).await;
                let _ = this.update(cx, |v, cx| {
                    let fresh: Vec<Entry> = v.entries.iter().filter(|e| !v.ghosts.contains(&e.name) || v.path_gone_keep(&e.name)).cloned().collect();
                    if fresh.len() != v.entries.len() {
                        v.swap_in(Change::Relist(fresh, None), cx);
                    }
                });
            })
            .detach();
        }
        out
    }

    /// Whether the ghost called `name` is still to be kept painted (its time has not run out).
    fn path_gone_keep(&self, name: &Arc<str>) -> bool {
        self.location().path().is_some_and(|d| crate::ext::keep_for(&d.join(&**name)).is_some())
    }

    /// Path → (order, name) of the first tag of every tagged item (for grouping by tag).
    fn refresh_tag_snap(&mut self, cx: &App) {
        let store = &cx.global::<crate::tags::Tags>().0;
        let mut map = std::collections::HashMap::new();
        for (order, d) in store.defs.iter().enumerate() {
            for p in store.paths_with(d.id) {
                map.entry(p).or_insert((order as u32, d.name.clone()));
            }
        }
        self.tag_snap = Arc::new(map);
    }

    /// A click on a group's header: the group folds away, or comes back.
    fn toggle_group(&mut self, label: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(label) {
            self.collapsed.insert(label.to_string());
        }
        self.refold();
        cx.notify();
    }

    pub fn set_group(&mut self, g: GroupBy, cx: &mut Context<Self>) {
        self.props_drop_group();
        self.group = g;
        self.collapsed.clear();
        if g == GroupBy::Tag {
            self.refresh_tag_snap(cx);
        }
        self.rebuild_visible(cx);
        self.remember_layout(cx);
        cx.notify();
    }

    fn layout_now(&self) -> crate::layouts::FolderLayout {
        crate::layouts::FolderLayout {
            view: match self.view_mode {
                ViewMode::Details => 0,
                ViewMode::Grid => match self.grid_style {
                    GridStyle::Tiles => 1,
                    GridStyle::Cards => 3,
                    GridStyle::List => 4,
                },
                ViewMode::Columns => 2,
            },
            sort: self.sort.key,
            desc: self.sort.dir == SortDir::Desc,
            dirs_first: self.sort.dirs_first,
            files_first: self.sort.files_first,
            row_size: self.row_size,
            grid_size: self.grid_size,
            group: self.group.index(),
        }
    }

    /// The layout as the user set it: in a Downloads folder that is listed newest first, with the sort and grouping kept for the others.
    fn layout_own(&self) -> crate::layouts::FolderLayout {
        let mut l = self.layout_now();
        if let Some((sort, group)) = self.newest_kept {
            (l.sort, l.desc, l.dirs_first, l.files_first, l.group) = (sort.key, sort.dir == SortDir::Desc, sort.dirs_first, sort.files_first, group.index());
        }
        l
    }

    /// "Make this the default for all folders": the folder's view, sort and grouping become the
    /// Settings defaults (folders with their own remembered layout keep it).
    pub fn make_layout_default(&mut self, cx: &mut Context<Self>) {
        let l = self.layout_own();
        crate::settings::update(cx, move |s| keep_as_default(s, l));
    }

    /// "Use the default view here": the folder forgets the layout it remembered, so the Settings defaults (and changes to them)
    /// reach it again.
    pub fn use_default_view(&mut self, cx: &mut Context<Self>) {
        let Some(p) = layout_key(self.location()) else { return };
        crate::layouts::forget(&p, cx);
        self.newest_end();
        self.props_drop_sort();
        self.props_drop_group();
        self.apply_folder_layout_inner(cx);
        if !self.loading {
            self.apply_adaptive();
        }
        self.newest_begin(cx);
        self.sortx_ensure(cx);
        if !self.sortx_must_wait() {
            self.rebuild_visible(cx);
        }
        cx.notify();
    }

    /// Per-folder memory: the user changed the view, sort or grouping of this folder.
    fn remember_layout(&mut self, cx: &mut Context<Self>) {
        self.adaptive_pending = false;
        // "the same layout in all folders": one layout, kept for every new tab and the next start (Threads report: the size went back
        // to the second step after a restart; nothing was saved at all)
        let l = self.layout_own();
        if cx.global::<crate::settings::Settings>().sync_layout {
            crate::layouts::set(std::path::Path::new(SHARED_LAYOUT), l, cx);
            return;
        }
        if let Some(p) = layout_key(self.location()) {
            crate::layouts::set(&p, l, cx);
        }
    }

    /// On entering a folder: its remembered layout, else the defaults from Settings (and the
    /// adaptive choice once the listing is in). With "sync layout" on the tab keeps its own.
    fn apply_folder_layout(&mut self, cx: &mut Context<Self>) {
        let was_columns = self.view_mode == ViewMode::Columns;
        self.newest_end();
        self.apply_folder_layout_inner(cx);
        self.newest_begin(cx);
        // Columns is a way of walking the tree, not a look of one folder: it stays on from folder to folder (issue 51: going up to
        // a shallow folder switched back to the details layout, the folder's own remembered one, and the arrow keys stopped walking).
        // Another layout chosen from the menu leaves it, and the remembered layouts are used again from there.
        if was_columns {
            self.view_mode = ViewMode::Columns;
        }
    }

    /// Whether the folder shown is a Downloads folder that is always listed newest first.
    fn newest_rule(&self, cx: &App) -> bool {
        let s = cx.global::<crate::settings::Settings>();
        s.downloads_newest
            && match self.location() {
                Location::Path(p) => named_downloads(&p.to_string_lossy()) || known_kind(p) == Some(KnownKind::Downloads),
                Location::Remote(v) => named_downloads(v.path()),
                _ => false,
            }
    }

    fn newest_begin(&mut self, cx: &mut Context<Self>) {
        if !self.newest_rule(cx) {
            return;
        }
        self.newest_kept = Some((self.sort, self.group));
        self.props_drop_sort();
        self.props_drop_group();
        // (here the creation date is the day a file arrived, whatever date it carries itself; a server tells none, or one it made up)
        let server = match self.location() {
            Location::Path(p) => leaf_remote::smb::unc_share(p).is_some(),
            l => matches!(l, Location::Remote(_)),
        };
        let (key, dates) = if server { (SortKey::Modified, GroupBy::Modified) } else { (SortKey::Created, GroupBy::Created) };
        self.sort = SortSpec { key, dir: SortDir::Desc, dirs_first: false, files_first: false };
        // (groups by date keep the newest on top; any other would not)
        self.group = if matches!(self.group, GroupBy::Modified | GroupBy::Created) { dates } else { GroupBy::None };
    }

    fn newest_end(&mut self) {
        if let Some((sort, group)) = self.newest_kept.take() {
            (self.sort, self.group) = (sort, group);
        }
    }

    fn apply_folder_layout_inner(&mut self, cx: &mut Context<Self>) {
        let s = cx.global::<crate::settings::Settings>().clone();
        let first = !std::mem::replace(&mut self.layout_seeded, true);
        if s.sync_layout {
            // the tab keeps its own from folder to folder; a new tab (and every tab at a start) begins with the shared one
            if first && let Some(l) = crate::layouts::get(std::path::Path::new(SHARED_LAYOUT), cx) {
                self.apply_layout_values(l, false, cx);
            }
            return;
        }
        let Some(p) = layout_key(self.location()) else { return };
        // (a tag's or a library's page has no folder to guess a type from)
        let folder = matches!(self.location(), Location::Path(_));
        let (l, adaptive) = match crate::layouts::get(&p, cx) {
            Some(l) => (l, false),
            // Adaptive, like Explorer's folder types: Pictures and Videos as a grid, Downloads
            // newest first in date groups (the rest is decided once the folder is listed)
            None if s.default_view == crate::settings::DefaultView::Adaptive && folder && known_kind(&p).is_some() => {
                let grid = known_kind(&p) != Some(KnownKind::Downloads);
                (
                    crate::layouts::FolderLayout {
                        view: if grid { 1 } else { 0 },
                        sort: if grid { s.default_sort } else { rf_core::SortKey::Modified },
                        desc: if grid { s.default_sort_desc } else { true },
                        dirs_first: s.folders_first,
                        files_first: !s.folders_first && s.files_first,
                        row_size: s.default_row_size,
                        grid_size: s.default_grid_size,
                        group: if grid { crate::settings_view::group_ix(&s.default_group) as u8 } else { 3 },
                    },
                    false,
                )
            }
            None => (default_layout(&s), folder && s.default_view == crate::settings::DefaultView::Adaptive),
        };
        self.apply_layout_values(l, adaptive, cx);
    }

    /// "Folders first", the default sort or grouping changed in Settings: the open folder takes what changed, unless it has a
    /// layout of its own (which going there again would bring back anyway).
    fn follow_sort_defaults(&mut self, cx: &mut Context<Self>) {
        let now = sort_defaults(cx.global::<crate::settings::Settings>());
        if now == self.sort_defaults {
            // "Newest first in Downloads" was switched while such a folder is open
            if self.newest_kept.is_some() != self.newest_rule(cx) {
                self.newest_end();
                self.newest_begin(cx);
                self.collapsed.clear();
                self.rebuild_visible(cx);
            }
            return;
        }
        // (a Downloads folder shown newest first takes the change for the folder after it)
        self.newest_end();
        self.follow_sort_defaults_inner(now, cx);
        self.newest_begin(cx);
        if self.newest_kept.is_some() {
            self.rebuild_visible(cx);
        }
    }

    fn follow_sort_defaults_inner(&mut self, now: SortDefaults, cx: &mut Context<Self>) {
        let was = std::mem::replace(&mut self.sort_defaults, now.clone());
        let synced = cx.global::<crate::settings::Settings>().sync_layout;
        if !synced && layout_key(self.location()).is_some_and(|p| crate::layouts::get(&p, cx).is_some()) {
            return;
        }
        if now.0 != was.0 {
            (self.sort.dirs_first, self.sort.files_first) = now.0;
        }
        if now.1 != was.1 {
            self.sort.key = now.1.0;
            self.sort.dir = if now.1.1 { SortDir::Desc } else { SortDir::Asc };
            self.props_drop_sort();
        }
        if now.2 != was.2 {
            self.props_drop_group();
            self.group = GroupBy::from_index(crate::settings_view::group_ix(&now.2) as u8);
            self.collapsed.clear();
            if self.group == GroupBy::Tag {
                self.refresh_tag_snap(cx);
            }
        }
        self.sortx_ensure(cx);
        if !self.sortx_must_wait() {
            self.rebuild_visible(cx);
        }
    }

    fn apply_layout_values(&mut self, l: crate::layouts::FolderLayout, adaptive: bool, cx: &mut Context<Self>) {
        self.view_mode = match l.view {
            1 | 3 | 4 => ViewMode::Grid,
            2 => ViewMode::Columns,
            _ => ViewMode::Details,
        };
        self.grid_style = match l.view {
            3 => GridStyle::Cards,
            4 => GridStyle::List,
            _ => GridStyle::Tiles,
        };
        self.sort = SortSpec { key: l.sort, dir: if l.desc { SortDir::Desc } else { SortDir::Asc }, dirs_first: l.dirs_first, files_first: l.files_first };
        self.row_size = l.row_size.min(ROW_SIZES.len() as u8 - 1);
        self.grid_size = l.grid_size.min(GRID_SIZES.len() as u8 - 1);
        self.group = GroupBy::from_index(l.group);
        self.collapsed.clear();
        if self.group == GroupBy::Tag {
            self.refresh_tag_snap(cx);
        }
        self.adaptive_pending = adaptive;
    }

}

/// The entries of one side column of the Columns view, in the order `spec` gives them. `tags`: the tag ranks of the folder's own
/// items (`sort_ext::tag_table_in`), for a sort by tag.
fn sorted_column(mut v: Vec<Entry>, spec: SortSpec, dir: PathBuf, tags: &std::collections::HashMap<String, u32>) -> Vec<Entry> {
    if !spec.key.needs_ranks() {
        v.sort_by(|a, b| spec.compare(a, b));
        return v;
    }
    let ranks = sort_ext::make_ranks(spec.key, &v, &sort_ext::Folders::Same(dir), tags);
    let mut order: Vec<u32> = (0..v.len() as u32).collect();
    spec.sort_indices_ranked(&v, &ranks, &mut order);
    order.into_iter().map(|i| v[i as usize].clone()).collect()
}

#[cfg(test)]
mod column_sort_tests {
    use rf_core::{Entry, EntryKind, SortDir, SortKey, SortSpec};

    use super::sorted_column;

    #[test]
    fn a_side_column_follows_the_chosen_sorting() {
        let list = || {
            vec![
                Entry::new("b.txt", EntryKind::File, 30, 1, 1, 0),
                Entry::new("c", EntryKind::Dir, 0, 1, 1, 0),
                Entry::new("a.txt", EntryKind::File, 10, 1, 1, 0),
            ]
        };
        let names = |spec| sorted_column(list(), spec, "x".into(), &Default::default()).iter().map(|e| e.name.to_string()).collect::<Vec<_>>();
        let by_size = SortSpec { key: SortKey::Size, dir: SortDir::Desc, dirs_first: false, files_first: false };
        assert_eq!(names(by_size), ["b.txt", "a.txt", "c"]);
        assert_eq!(names(SortSpec { files_first: true, ..SortSpec { dirs_first: false, ..SortSpec::default() } }), ["a.txt", "b.txt", "c"]);
        assert_eq!(names(SortSpec::default()), ["c", "a.txt", "b.txt"]);
    }
}

/// `group` as it is applied: grouping by folder only where the items come from several folders (a saved layout or the default can
/// ask for it in a plain folder). Pure.
fn grouping(group: GroupBy, several_folders: bool) -> GroupBy {
    if group == GroupBy::Folder && !several_folders { GroupBy::None } else { group }
}

#[cfg(test)]
mod grouping_tests {
    use super::{GroupBy, grouping};

    #[test]
    fn grouping_by_folder_needs_several_folders() {
        assert_eq!(grouping(GroupBy::Folder, false), GroupBy::None);
        assert_eq!(grouping(GroupBy::Folder, true), GroupBy::Folder);
        assert_eq!(grouping(GroupBy::Type, false), GroupBy::Type);
    }
}

/// The layout the Settings defaults give a folder that has none of its own.
fn default_layout(s: &crate::settings::Settings) -> crate::layouts::FolderLayout {
    use crate::settings::{DefaultGrid, DefaultView};
    crate::layouts::FolderLayout {
        view: match (s.default_view, s.default_grid_style) {
            (DefaultView::Grid, DefaultGrid::Tiles) => 1,
            (DefaultView::Grid, DefaultGrid::Cards) => 3,
            (DefaultView::Grid, DefaultGrid::List) => 4,
            (DefaultView::Columns, _) => 2,
            (DefaultView::Details | DefaultView::Adaptive, _) => 0,
        },
        sort: s.default_sort,
        desc: s.default_sort_desc,
        dirs_first: s.folders_first,
        files_first: !s.folders_first && s.files_first,
        row_size: s.default_row_size,
        grid_size: s.default_grid_size,
        group: crate::settings_view::group_ix(&s.default_group) as u8,
    }
}

/// "Make default for all folders": the Settings defaults take `l`.
fn keep_as_default(s: &mut crate::settings::Settings, l: crate::layouts::FolderLayout) {
    use crate::settings::{DefaultGrid, DefaultView};
    let grid = match l.view {
        1 => Some(DefaultGrid::Tiles),
        3 => Some(DefaultGrid::Cards),
        4 => Some(DefaultGrid::List),
        _ => None,
    };
    s.default_view = match (grid, l.view) {
        (Some(_), _) => DefaultView::Grid,
        (None, 2) => DefaultView::Columns,
        _ => DefaultView::Details,
    };
    if let Some(grid) = grid {
        s.default_grid_style = grid;
    }
    (s.default_row_size, s.default_grid_size) = (l.row_size, l.grid_size);
    // (the keys added later - tag, path, sync - belong to one folder's layout; the settings file
    // keeps only the keys every build reads, so the default stays as it was)
    if !l.sort.is_extra() {
        s.default_sort = l.sort;
        s.default_sort_desc = l.desc;
    }
    s.folders_first = l.dirs_first;
    s.files_first = l.files_first;
    s.default_group = GroupBy::ALL[GroupBy::from_index(l.group).index() as usize].1.to_string();
}

#[cfg(test)]
mod default_layout_tests {
    use super::{default_layout, keep_as_default};
    use crate::layouts::FolderLayout;
    use crate::settings::{DefaultView, Settings};

    #[test]
    fn the_default_keeps_the_style_and_the_size() {
        // tiles, cards and list, each with sizes of its own
        for view in [0, 1, 2, 3, 4] {
            let l = FolderLayout { view, sort: rf_core::SortKey::Size, desc: true, dirs_first: false, files_first: true, row_size: 3, grid_size: 4, group: 2 };
            let mut s = Settings::default();
            keep_as_default(&mut s, l);
            assert_eq!(default_layout(&s), l, "view {view}");
        }
    }

    #[test]
    fn an_older_settings_file_gets_plain_tiles_at_the_usual_size() {
        let s = Settings::parse_lenient_pub("default_view = \"grid\"\n").unwrap();
        assert_eq!(s.default_view, DefaultView::Grid);
        let l = default_layout(&s);
        assert_eq!((l.view, l.row_size, l.grid_size), (1, super::DEFAULT_ROW_SIZE, super::DEFAULT_GRID_SIZE));
    }
}

/// (folders first, files first), (default sort, descending), default grouping.
type SortDefaults = ((bool, bool), (SortKey, bool), String);

fn sort_defaults(s: &crate::settings::Settings) -> SortDefaults {
    ((s.folders_first, !s.folders_first && s.files_first), (s.default_sort, s.default_sort_desc), s.default_group.clone())
}

/// A folder called Downloads, on this PC or a server.
fn named_downloads(path: &str) -> bool {
    path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().is_some_and(|n| n.eq_ignore_ascii_case("downloads"))
}

/// Known folders with a layout of their own in adaptive mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnownKind {
    Pictures,
    Downloads,
}

/// Pictures and Videos (and folders inside them), or Downloads itself.
fn known_kind(p: &std::path::Path) -> Option<KnownKind> {
    use leaf_sys::known::KnownFolder;
    static PATHS: std::sync::OnceLock<Vec<(std::path::PathBuf, KnownKind)>> = std::sync::OnceLock::new();
    let paths = PATHS.get_or_init(|| {
        [(KnownFolder::Pictures, KnownKind::Pictures), (KnownFolder::Videos, KnownKind::Pictures), (KnownFolder::Downloads, KnownKind::Downloads)]
            .into_iter()
            .filter_map(|(k, kind)| k.path().map(|p| (p, kind)))
            .collect()
    });
    let lower = |q: &std::path::Path| rf_core::pathkey::path_key(q);
    let here = lower(p);
    paths.iter().find_map(|(root, kind)| {
        let r = lower(root);
        match kind {
            KnownKind::Downloads => (here == r).then_some(*kind),
            KnownKind::Pictures => (here == r || here.starts_with(&format!("{r}\\"))).then_some(*kind),
        }
    })
}

impl FolderView {
    /// Adaptive layout: a folder of mostly pictures and videos opens as a grid.
    fn apply_adaptive(&mut self) {
        if !self.adaptive_pending {
            return;
        }
        self.adaptive_pending = false;
        let files: Vec<&Entry> = self.entries.iter().filter(|e| !e.is_dir()).collect();
        let media = files
            .iter()
            .filter(|e| matches!(icons::category(e), icons::Category::Image | icons::Category::Video))
            .count();
        if files.len() >= 4 && media * 2 >= files.len() {
            self.view_mode = ViewMode::Grid;
            self.grid_style = GridStyle::Tiles;
        }
    }

    fn grouped(&self) -> bool {
        self.shown_mode() == ViewMode::Details && !self.rows.is_empty()
    }

    /// The Grid with group headers (`GridUnit`).
    fn grid_grouped(&self) -> bool {
        self.view_mode == ViewMode::Grid && !self.rows.is_empty()
    }

    /// Slices per row of tiles in the grouped Grid, and a slice's height (a group header's).
    fn grid_slices(&self) -> (usize, Pixels) {
        let rh = f32::from(self.grid_row_h());
        let m = (rh / 30.).round().max(2.) as usize;
        (m, px(rh / m as f32))
    }

    /// The grouped Grid's lines, made again when what they come from changed.
    fn grid_units_now(&mut self) -> std::rc::Rc<(Vec<GridUnit>, Vec<usize>)> {
        let key = (self.rows.len(), self.visible.len(), self.grid_cols.max(1), self.grid_slices().0);
        if key != self.grid_units_for || self.grid_units.0.is_empty() {
            self.grid_units = std::rc::Rc::new(grid_units(&self.rows, key.2, key.3));
            self.grid_units_for = key;
        }
        self.grid_units.clone()
    }

    /// The list line to scroll to for visible index `vi`: in the grouped Grid the first or the last slice of its row of tiles,
    /// whichever brings the whole row into view from where the list stands.
    fn grid_line_of(&mut self, vi: usize) -> usize {
        if !self.grid_grouped() {
            return vi / self.grid_cols.max(1);
        }
        let units = self.grid_units_now();
        let first = units.1.get(vi).copied().unwrap_or(0);
        let (m, unit) = self.grid_slices();
        let top = (-f32::from(self.scroll.0.borrow().base_handle.offset().y) / f32::from(unit)).max(0.) as usize;
        if first < top { first } else { first + m - 1 }
    }

    /// Up or down one row of tiles in the grouped Grid: the same column of the next (previous) row, across a group header, or that
    /// row's last tile when it is shorter.
    fn grid_vertical(&mut self, vi: usize, down: bool) -> usize {
        let units = self.grid_units_now();
        let m = self.grid_slices().0;
        let Some(&first) = units.1.get(vi) else { return vi };
        let GridUnit::Tiles { start, .. } = units.0[first] else { return vi };
        let col = vi - start;
        let mut u = first as isize;
        loop {
            u += if down { m as isize } else { -1 };
            match usize::try_from(u).ok().and_then(|u| units.0.get(u)) {
                None => return vi,
                Some(GridUnit::Header(..)) => {
                    if down {
                        u -= m as isize - 1;
                    }
                }
                Some(GridUnit::Tiles { start, len, .. }) => return start + col.min(len - 1),
            }
        }
    }

    /// Details-list row for a visible index (accounts for group headers).
    fn list_row(&self, vi: usize) -> usize {
        if self.grouped() { self.row_of_vi.get(vi).copied().unwrap_or(vi) } else { vi }
    }

    pub fn set_query(&mut self, q: String, cx: &mut Context<Self>) {
        let q = rf_core::search_date::while_typing(&q);
        if self.filter.query != q {
            self.filter.query = q;
            self.rebuild_visible(cx);
            cx.notify();
        }
    }

    /// How many items "Hide git-ignored files" leaves out of this folder's list.
    pub fn ignored_hidden(&self) -> usize {
        self.ignored_n
    }

    /// "Hide git-ignored files": which names of this folder git ignores, matched off the UI thread (`leaf_dev::gitignore`, cached per
    /// folder until an ignore file changes). Outside a repository nothing is left out.
    fn refresh_ignored(&mut self, cx: &mut Context<Self>) {
        let on = cx.global::<crate::settings::Settings>().hide_ignored;
        let dir = self.location().path().map(|p| p.to_path_buf()).filter(|_| !self.is_search() && self.error.is_none());
        self.ignore_serial += 1;
        let serial = self.ignore_serial;
        self.ignore_on = on;
        let (true, Some(dir)) = (on, dir) else {
            self._ignore_task = None;
            self.set_ignored(None, 0, cx);
            return;
        };
        // (the names are copied, matched and folded off the UI thread; back come the folded set and the ignored entries alone)
        let entries = self.entries.clone();
        let work = cx.background_spawn(async move {
            let items: Vec<(String, bool)> = entries.iter().map(|e| (e.name.to_string(), e.is_dir())).collect();
            let set: HashSet<String> = leaf_dev::gitignore::ignored_among(&dir, &items)?.iter().map(|n| rf_core::pathkey::fold(n)).collect();
            let hit: Vec<Entry> = entries.iter().filter(|e| set.contains(&rf_core::pathkey::fold(&e.name))).cloned().collect();
            Some((set, hit))
        });
        self._ignore_task = Some(cx.spawn(async move |this, cx| {
            let got = work.await;
            let _ = this.update(cx, |v, cx| {
                if v.ignore_serial != serial {
                    return;
                }
                match got {
                    Some((set, hit)) if !set.is_empty() => {
                        let plain = Filter { hide: None, ..v.filter.clone() };
                        let n = hit.iter().filter(|e| plain.accepts(e)).count();
                        v.set_ignored(Some(Arc::new(set)), n, cx);
                    }
                    _ => v.set_ignored(None, 0, cx),
                }
                cx.notify();
            });
        }));
    }

    fn set_ignored(&mut self, set: Option<Arc<HashSet<String>>>, n: usize, cx: &mut Context<Self>) {
        self.ignored_n = n;
        if self.filter.hide != set {
            self.filter.hide = set;
            self.column_cache.clear();
            self.rebuild_visible(cx);
        }
    }

    #[cfg_attr(windows, allow(dead_code))]
    /// Makes this the list of the Open / Save window: folders only, or the files of the chosen type (`patterns` as in [`Filter`]).
    pub(crate) fn set_picking(&mut self, folders_only: bool, patterns: String, cx: &mut Context<Self>) {
        self.picking = true;
        self.filter.folders_only = folders_only;
        self.filter.patterns = patterns;
        self.column_cache.clear();
        self.rebuild_visible(cx);
        cx.notify();
    }

    #[cfg_attr(windows, allow(dead_code))]
    /// One item at a time can be chosen: of several selected ones the one last touched stays.
    pub(crate) fn keep_one_selected(&mut self, cx: &mut Context<Self>) {
        if self.selected.len() > 1
            && let Some(vi) = self.cursor
        {
            self.select_only(vi);
            cx.notify();
        }
    }

    pub fn toggle_hidden(&mut self, cx: &mut Context<Self>) {
        let v = !self.filter.show_hidden;
        crate::settings::update(cx, |s| s.show_hidden = v);
    }

    pub fn set_sort_spec(&mut self, spec: SortSpec, cx: &mut Context<Self>) {
        // a list sorted by a property column follows a change of direction or folder order
        if self.props_sort_spec_changed(spec, cx) {
            // (the list keeps its order until the property sort has been made again)
            cx.notify();
            return;
        }
        self.props_drop_sort();
        self.sort = spec;
        // (a sort by tag or path keeps the list as it is until its ranks are made: sorted by name now
        // and by the ranks a moment later would be two sorts and a flicker)
        self.sortx_ensure(cx);
        if !self.sortx_must_wait() {
            self.rebuild_visible(cx);
        }
        self.remember_layout(cx);
        cx.notify();
    }

    pub fn set_sort(&mut self, key: SortKey, cx: &mut Context<Self>) {
        // from a sort by a property column, a fixed column starts as a new sort (not a flip of the one under it)
        self.sort = if self.props.sort_active() { self.props_fixed_sort(key) } else { self.sort.toggled(key) };
        self.props_drop_sort();
        self.sortx_ensure(cx);
        if !self.sortx_must_wait() {
            self.rebuild_visible(cx);
        }
        self.remember_layout(cx);
        cx.notify();
    }

    // ---------- selection ----------

    fn select_only(&mut self, vi: usize) {
        self.selected.clear();
        if let Some(&ei) = self.visible.get(vi) {
            self.selected.insert(ei);
            self.cursor = Some(vi);
            self.anchor = Some(vi);
        }
    }

    fn select_range(&mut self, from: usize, to: usize) {
        self.selected.clear();
        let (a, b) = if from <= to { (from, to) } else { (to, from) };
        for vi in a..=b.min(self.visible.len().saturating_sub(1)) {
            self.selected.insert(self.visible[vi]);
        }
        self.cursor = Some(to);
    }

    /// The keyboard came to the list with Tab (issue 38): the item it is on (else the first selected) is brought into view; with
    /// nothing selected the first item is selected, so the move of the keyboard can be seen.
    pub(crate) fn keyboard_entered(&mut self, cx: &mut Context<Self>) {
        if self.visible.is_empty() || self.shown_mode() == ViewMode::Columns {
            return;
        }
        let vi = self.cursor.filter(|&c| c < self.visible.len()).or_else(|| self.visible.iter().position(|ei| self.selected.contains(ei)));
        let vi = match vi {
            Some(vi) => vi,
            None => {
                self.select_only(0);
                0
            }
        };
        self.cursor = Some(vi);
        let row = if self.view_mode == ViewMode::Grid { self.grid_line_of(vi) } else { self.list_row(vi) };
        self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// The selection moves to the next or the previous item (leaf-look's arrow keys, see `workspace::step_quick_look`).
    pub(crate) fn step_selection(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.move_cursor(if forward { 1 } else { -1 }, false, cx);
    }

    fn move_cursor(&mut self, delta: isize, extend: bool, cx: &mut Context<Self>) {
        if self.visible.is_empty() {
            return;
        }
        let last = self.visible.len() as isize - 1;
        let next = match self.cursor {
            None => {
                if delta >= 0 {
                    0
                } else {
                    last
                }
            }
            // (in the grouped Grid a step of a row's width is a step to the row below or above, across group headers)
            Some(c) if self.grid_grouped() && self.grid_cols > 1 && delta.unsigned_abs() == self.grid_cols => self.grid_vertical(c, delta > 0) as isize,
            Some(c) => (c as isize + delta).clamp(0, last),
        } as usize;
        if extend {
            let anchor = self.anchor.unwrap_or(next);
            self.anchor = Some(anchor);
            self.select_range(anchor, next);
        } else {
            self.select_only(next);
        }
        let row = if self.view_mode == ViewMode::Grid { self.grid_line_of(next) } else { self.list_row(next) };
        self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Page Up and Page Down: by what the list shows at once, rows in the lists and rows of tiles in the Grid.
    fn move_page(&mut self, down: bool, extend: bool, cx: &mut Context<Self>) {
        // (the list's own padding above and below)
        let (pad, row_h) = match self.shown_mode() {
            ViewMode::Grid => (8., self.grid_row_h()),
            ViewMode::Columns => (4., px(28.)),
            ViewMode::Details => (4., self.row_h()),
        };
        let view_h = self.scroll.0.borrow().base_handle.bounds().size.height;
        let rows = page_rows(f32::from(view_h), pad, f32::from(row_h)) as isize;
        let sign = if down { 1 } else { -1 };
        if self.view_mode != ViewMode::Grid {
            self.move_cursor(sign * rows, extend, cx);
            return;
        }
        // (a row of tiles at a time: the grouped Grid's rows are not all full; with no cursor yet the first step is the whole move)
        let rows = if self.cursor.is_some() { rows } else { 1 };
        for _ in 0..rows {
            self.move_cursor(sign * self.row_step(), extend, cx);
        }
    }

    fn grid_tile_w(&self) -> Pixels {
        match self.grid_style {
            GridStyle::Tiles => px(self.grid_base_w()),
            GridStyle::Cards => px(300.),
            GridStyle::List => px(240.),
        }
    }
    /// The size's card width; at the default size the theme's (Index's cards are narrower).
    fn grid_base_w(&self) -> f32 {
        match theme::tile_width() {
            w if w > 0. && self.grid_size == DEFAULT_GRID_SIZE => w,
            _ => GRID_SIZES[self.grid_size as usize].0,
        }
    }
    /// A card's width in Tiles: the size's width, stretched so that the cards of a row fill the list (the mockups' grid).
    fn grid_card_w(&self) -> Pixels {
        let base = self.grid_base_w();
        let gap = f32::from(GRID_GAP);
        let avail = f32::from(self.content_width) - 2. * GRID_PAD_X;
        if avail <= base {
            return px(base);
        }
        let cols = ((avail + gap) / (base + gap)).floor().max(1.);
        px(((avail - gap * (cols - 1.)) / cols).floor().clamp(base, base * 1.5))
    }

    fn grid_row_h(&self) -> Pixels {
        match self.grid_style {
            // the picture (4:3 inside the 8 px frame) and 64 px for the frame, the name and the size line and the air to the next row
            GridStyle::Tiles => ((self.grid_card_w() - px(16.)) * 0.75).round() + theme::list_px(56.) + GRID_GAP,
            GridStyle::Cards => theme::list_px(84.),
            GridStyle::List => theme::list_px(32.),
        }
    }
    fn grid_thumb_px(&self) -> u32 {
        match self.grid_style {
            GridStyle::Tiles => GRID_SIZES[self.grid_size as usize].2,
            GridStyle::Cards => 96,
            GridStyle::List => 32,
        }
    }

    /// The details list's empty strip on its right, for this list's width (see [`details_gutter`]).
    pub(crate) fn gutter(&self) -> f32 {
        details_gutter(f32::from(self.content_width))
    }

    pub fn row_h(&self) -> Pixels {
        // the default size is the theme's (Index is denser, Canopy and Stem roomier); the others are the slider's fixed steps
        if self.row_size == DEFAULT_ROW_SIZE {
            return theme::list_px(theme::default_row_h());
        }
        theme::list_px(ROW_SIZES[(self.row_size as usize).min(ROW_SIZES.len() - 1)])
    }

    /// The "Size" slider's position for the current layout (`None`: it has no sizes).
    pub fn layout_size(&self) -> Option<u8> {
        match (self.shown_mode(), self.grid_style) {
            (ViewMode::Details, _) => Some(self.row_size),
            (ViewMode::Grid, GridStyle::Tiles) => Some(self.grid_size),
            _ => None,
        }
    }

    pub fn set_layout_size(&mut self, n: u8, cx: &mut Context<Self>) {
        match (self.shown_mode(), self.grid_style) {
            (ViewMode::Details, _) => self.row_size = n.min(ROW_SIZES.len() as u8 - 1),
            (ViewMode::Grid, GridStyle::Tiles) => self.grid_size = n.min(GRID_SIZES.len() as u8 - 1),
            _ => return,
        }
        self.remember_layout(cx);
        cx.notify();
    }

    /// One size step bigger (`delta` > 0) or smaller (Ctrl+wheel, Ctrl+=, Ctrl+-). Only the size: the kind of view stays, and
    /// layouts without sizes (Cards, List, Columns) stay as they are.
    pub fn zoom(&mut self, delta: i32, cx: &mut Context<Self>) {
        if let Some(n) = zoomed(self.layout_size(), delta) {
            self.set_layout_size(n, cx);
        }
    }

    fn row_step(&self) -> isize {
        if self.view_mode == ViewMode::Grid { self.grid_cols.max(1) as isize } else { 1 }
    }

    /// The view on the screen. The columns walk the folders of this computer: a server, a tag page or a phone has none, and the
    /// list is shown there (the choice stays, and the columns come back in the next folder).
    pub(crate) fn shown_mode(&self) -> ViewMode {
        shown(self.view_mode, self.current_dir().is_some())
    }

    pub fn set_view_mode(&mut self, m: ViewMode, cx: &mut Context<Self>) {
        self.set_layout(m, GridStyle::Tiles, cx)
    }

    /// View + grid look (Cards and List are grid styles).
    pub fn set_layout(&mut self, m: ViewMode, style: GridStyle, cx: &mut Context<Self>) {
        let style = if m == ViewMode::Grid { style } else { self.grid_style };
        if self.view_mode != m || self.grid_style != style {
            self.view_mode = m;
            self.grid_style = style;
            // (folding is the details list's: every item is back in the other views)
            if !self.collapsed.is_empty() {
                self.collapsed.clear();
                self.rebuild_visible(cx);
            }
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.remember_layout(cx);
            cx.notify();
        }
    }

    fn render_grid_rows(&mut self, range: std::ops::Range<usize>, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let hover_select = cx.global::<crate::settings::Settings>().select_on_hover;
        let p = Palette::for_window(window).list_text();
        let cols = self.grid_cols.max(1);
        let style = self.grid_style;
        let tile_w = if style == GridStyle::Tiles { self.grid_card_w() } else { self.grid_tile_w() };
        let (row_h, thumb_px) = (self.grid_row_h(), self.grid_thumb_px());
        // Tiles: the picture is the card's width inside its 8 px frame, at 4:3
        let tile_pic_w = tile_w - px(16.);
        let tile_pic_h = (tile_pic_w * 0.75).round();
        // (the picture's corners follow the card's: 12 / 8 in Canopy, square in Index)
        let pic_radius = px((p.tile_radius * 2. / 3.).round());
        let visual_px = match style {
            GridStyle::Tiles => tile_pic_h,
            GridStyle::Cards => px(60.),
            GridStyle::List => px(20.),
        };
        let show_ext = cx.global::<crate::settings::Settings>().show_extensions;
        let secret_marks = cx.global::<crate::settings::Settings>().secret_marks;
        let git_marks = cx.global::<crate::settings::Settings>().git_marks;
        let system_icons = cx.global::<crate::settings::Settings>().system_icons;
        let real = crate::logos::on(cx);
        let pack = chosen_pack(cx.global::<crate::settings::Settings>());
        let any_cut = crate::cut_marks::any();
        let renamed = self.renamed.clone();
        let mut out = Vec::with_capacity(range.len());
        let units = self.grid_grouped().then(|| self.grid_units_now());
        let (_, slice_h) = self.grid_slices();
        for row in range {
            // (start, how many, the slice of the row) in the grouped Grid; a whole row of `cols` otherwise
            let (start, len, part) = match units.as_ref().map(|u| u.0.get(row).cloned()) {
                None => (row * cols, cols, None),
                Some(Some(GridUnit::Tiles { start, len, part })) => (start, len, Some(part)),
                Some(Some(GridUnit::Header(label, n))) => {
                    let folded = self.collapsed.contains(label.as_ref());
                    let key = label.to_string();
                    out.push(
                        h_flex()
                            .id(("ggrp", row))
                            .w_full()
                            .h(slice_h)
                            .px_2()
                            .gap_2()
                            .items_end()
                            .pb_1()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .hover(|s| s.text_color(p.text))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&key, cx)))
                            .child(Icon::new(if folded { L::ChevronRight } else { L::ChevronDown }).size(px(12.)))
                            .child(crate::i18n::td(&label))
                            .child(div().text_color(p.text_tertiary).child(format!("{n}")))
                            .child(div().flex_1().mb(px(6.)).h(px(1.)).bg(p.divider))
                            .into_any_element(),
                    );
                    continue;
                }
                Some(None) => break,
            };
            let mut r = h_flex().w_full().h(self.grid_row_h()).gap(GRID_GAP).items_start();
            for c in 0..len {
                let vi = start + c;
                let Some(&ei) = self.visible.get(vi) else { break };
                let e = &self.entries[ei as usize];
                let selected = self.selected.contains(&ei);
                // (a selected tile's text wears the selection's colour: Index's solid accent)
                let inactive = self.pane_inactive;
                let p = if selected && !inactive { p.on_row_selection() } else { p };
                let sel_on = selected && !inactive;
                let cat = icons::category(e);
                let dim = e.is_hidden() || e.is_cloud_placeholder();
                // Settings → "Show thumbnails" off: the file type's icon instead of a preview
                let thumbs_on = cx.global::<crate::settings::Settings>().show_thumbnails;
                let is_thumb = icons::has_thumbnail(e);
                // (without Windows' icons only real pictures are asked for: the rest wear the line icon)
                // (with real icons a program's own picture is asked for in the tile's size)
                let ask = system_icons || (thumbs_on && is_thumb) || (real && !e.is_dir() && crate::logos::has_own_picture(&e.ext));
                let thumb = ask.then(|| self.parent_of(ei).map(|d| d.to_path_buf())).flatten().and_then(|d| {
                    self.images.update(cx, |c, cx| if thumbs_on { c.thumbnail(&d, e, thumb_px, cx) } else { c.icon(&d, e, cx) })
                });
                // an icon pack's picture for what has no thumbnail (a pack never replaces a photo's own preview)
                let packed = pack.as_ref().filter(|_| thumb.is_none()).and_then(|pk| {
                    let px = ((f32::from(visual_px) * if style == GridStyle::Tiles { 0.45 } else { 0.6 }) * 2.).round().clamp(16., 256.) as u32;
                    self.images.update(cx, |c, cx| c.pack_icon(pk, e, px, tint_bytes(theme::kind_color(cat, p.dark)), cx))
                });
                let packed = packed.or_else(|| {
                    if !real || thumb.is_some() {
                        return None;
                    }
                    let side = f32::from(visual_px) * if style == GridStyle::Tiles { 0.45 } else { 0.6 };
                    crate::logos::picture(self.parent_of(ei).map(|d| d.to_path_buf()).as_deref(), e, side.round(), p.text, &self.images, cx)
                });
                let is_cut = any_cut && self.is_cut(ei);
                let tiles = style == GridStyle::Tiles;
                // a photo or a video fills its card's picture (the mockups'); a document's page and an icon sit inside it
                let fills = tiles && is_thumb && matches!(cat, icons::Category::Image | icons::Category::Video);
                let is_video = cat == icons::Category::Video && !e.is_dir();
                let has_picture = fills && thumb.is_some();
                let visual: AnyElement = match thumb {
                    Some(im) if fills => img(im).w(tile_pic_w).h(tile_pic_h).rounded(pic_radius).object_fit(ObjectFit::Cover).into_any_element(),
                    Some(im) => img(im)
                        .size(visual_px)
                        .object_fit(ObjectFit::Contain)
                        .when(is_thumb, |i| i.rounded(px(4.)))
                        .into_any_element(),
                    None if packed.is_some() => {
                        let side = if tiles { visual_px * 0.45 } else { visual_px * 0.6 };
                        img(packed.clone().unwrap()).size(side).object_fit(ObjectFit::Contain).into_any_element()
                    }
                    None => Icon::new(icons::icon_for(cat))
                        .size(if tiles { visual_px * 0.45 } else { visual_px * 0.6 })
                        .text_color(theme::kind_color(cat, p.dark))
                        .into_any_element(),
                };
                let overlay = self.overlay_of(ei, visual_px, cx);
                // the secret-file lock and the compare mode's word and tint (what the details list shows after the name)
                let lock = secret_marks.then(|| secret_lock(&self.entries[ei as usize], &p)).flatten();
                let git = self.git_mark(ei, git_marks);
                let cmp = self.compare_look(ei);
                let cmp_color = cmp.and_then(|l| l.color_ix()).map(|i| p.compare[i]);
                let cmp_word = cmp.and_then(|l| l.glyph()).zip(cmp_color);
                // the badge with the video's length, at the picture's lower right
                let length = (tiles && is_video).then(|| self.path_of(ei)).flatten().and_then(|p| self.video_length(p, cx));
                // the line under a card's name: the file's size, or how many items a folder holds
                let meta: Option<String> = tiles.then(|| {
                    let e = &self.entries[ei as usize];
                    if e.is_dir() {
                        self.path_of(ei).and_then(|d| self.child_count(d, cx)).flatten().map(|n| crate::i18n::items(n as usize)).unwrap_or_default()
                    } else {
                        format::size(e.size)
                    }
                });
                let e = &self.entries[ei as usize];
                let visual = link_marked(visual, visual_px, e.link, overlay);
                let rename_input = self.renaming.as_ref().filter(|(i, _)| *i == ei).map(|(_, inp)| inp.clone());
                let label: AnyElement = match rename_input {
                    // the text stays where the label was: centered, the label's size
                    Some(inp) => div()
                        .capture_key_down({
                            let input = inp.clone();
                            cx.listener(move |_, ev: &KeyDownEvent, _, cx| crate::rtl::handle_key_down(&input, ev, cx))
                        })
                        .w_full()
                        .h(px(24.))
                        // the label's line is shorter than the box: center the box on it
                        .mt(px(-4.))
                        .rounded(px(4.))
                        .bg(p.card_bg)
                        .border_1()
                        .border_color(p.accent)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(gpui_kit::component::input::Input::new(&inp).appearance(false).small().px_1().text_xs().text_center())
                        .into_any_element(),
                    // a right-to-left name is split into its two lines here (issue 115: wrapped by GPUI, a long Persian name came out one
                    // letter per line)
                    None if crate::rtl::has_rtl(&e.name) => div()
                        .w_full()
                        .text_xs()
                        .text_center()
                        .when(dim, |d| d.opacity(0.6))
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, _, _| this.name_hit = true))
                        .children(rtl_grid_lines(&row_name(e, show_ext, renamed.as_ref()), tile_w - px(12.), window).into_iter().map(|line| {
                            div().w_full().whitespace_nowrap().overflow_hidden().text_ellipsis().child(crate::rtl::display_text(&line))
                        }))
                        .into_any_element(),
                    None => div()
                        .w_full()
                        .text_size(px(p.fs_small))
                        .when(tiles, |d| d.line_height(px((p.fs_small * 1.4).round())))
                        .text_center()
                        // (a card's name is one line, its size under it: the mockups')
                        .when(tiles, |d| d.whitespace_nowrap().overflow_hidden())
                        .when(!tiles, |d| d.line_clamp(2))
                        // a name longer than two lines ends in "…": without this the second line holds everything that is left and is
                        // cut at both ends by the tile ("ding Page HTML Tem"), which reads as a broken name (a user's report)
                        .text_ellipsis()
                        .when(p.name_weight != 400., |d| d.font_weight(FontWeight(p.name_weight)))
                        .when(dim || is_cut, |d| d.opacity(if is_cut { 0.5 } else { 0.6 }))
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, _, _| this.name_hit = true))
                        .child(crate::rtl::display_text(&row_name(e, show_ext, renamed.as_ref())))
                        .into_any_element(),
                };
                let facts = (style == GridStyle::Cards).then(|| {
                    let mut f = vec![icons::type_label(e).to_string()];
                    if !e.is_dir() {
                        f.push(format::size(e.size));
                    }
                    f.push(format::datetime(e.modified_ms));
                    f
                });
                let name_text = crate::rtl::display_text(&row_name(e, show_ext, renamed.as_ref()));
                // a card's tags: dots in the picture's top left corner (the mockups')
                let tag_colors: Vec<Hsla> = if style == GridStyle::Tiles {
                    let store = &cx.global::<crate::tags::Tags>().0;
                    self.path_of(ei)
                        .map(|path| store.tags_of(&path).iter().filter_map(|id| store.def(*id)).map(|d| crate::tags::color(d.color)).collect())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let base = match style {
                    // a card: the picture in a rounded box (a quiet fill behind icons, a soft shadow under photos), the name, the size
                    GridStyle::Tiles => v_flex()
                        .p(px(8.))
                        .gap(px(6.))
                        .items_center()
                        .child(
                            div()
                                .relative()
                                .w(tile_pic_w)
                                .h(tile_pic_h)
                                .flex_shrink_0()
                                .rounded(pic_radius)
                                .overflow_hidden()
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(!has_picture, |d| d.bg(p.field_bg))
                                .when(has_picture, |d| {
                                    d.shadow(vec![BoxShadow { color: gpui_kit::hsla(0., 0., 0., 0.22), offset: point(px(0.), px(4.)), blur_radius: px(12.), spread_radius: px(0.), inset: false }])
                                })
                                .when(is_cut, |d| d.opacity(0.5))
                                .child(visual)
                                .children(cmp_word.map(|(g, c)| {
                                    div()
                                        .absolute()
                                        .left(px(4.))
                                        .top(px(4.))
                                        .px(px(4.))
                                        .rounded(px(3.))
                                        .bg(gpui_kit::hsla(0., 0., 0., 0.62))
                                        .text_size(px(10.))
                                        .line_height(px(16.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c)
                                        .child(g)
                                }))
                                .children(lock.map(|l| {
                                    div().absolute().right(px(4.)).top(px(4.)).p(px(2.)).rounded(px(3.)).bg(gpui_kit::hsla(0., 0., 0., 0.62)).child(l)
                                }))
                                .when(!tag_colors.is_empty() && cmp_word.is_none(), |d| {
                                    // (the dark ring outside the dot, as the mockups' shadow ring: the box is the dot and 1.5 px round it)
                                    d.child(h_flex().absolute().left(px(3.5)).top(px(3.5)).children(tag_colors.iter().map(|c| {
                                        div()
                                            .size(px(p.tag_dot + 3.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded_full()
                                            .bg(gpui_kit::hsla(0., 0., 0., 0.35))
                                            .child(div().size(px(p.tag_dot)).rounded_full().bg(*c))
                                    })))
                                })
                                .children(git.map(|(g, c)| {
                                    div()
                                        .absolute()
                                        .left(px(4.))
                                        .bottom(px(4.))
                                        .px(px(4.))
                                        .rounded(px(3.))
                                        .bg(gpui_kit::hsla(0., 0., 0., 0.62))
                                        .text_size(px(10.))
                                        .line_height(px(16.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c)
                                        .child(g)
                                }))
                                .children(length.map(|len| {
                                    div()
                                        .absolute()
                                        .right(px(4.))
                                        .bottom(px(4.))
                                        .px(px(4.))
                                        .rounded(px(3.))
                                        .bg(gpui_kit::hsla(0., 0., 0., 0.62))
                                        .text_size(px(10.))
                                        .line_height(px(16.))
                                        .text_color(gpui_kit::hsla(0., 0., 1., 1.))
                                        .child(len)
                                })),
                        )
                        .child(label)
                        .children(meta.map(|m| div().mt(px(-4.)).w_full().text_center().text_size(px(p.fs_xs)).line_height(px((p.fs_xs * 1.4).round())).text_color(if selected { p.text_secondary } else { p.text_tertiary }).whitespace_nowrap().overflow_hidden().text_ellipsis().child(m))),
                    GridStyle::Cards => h_flex()
                        .px_2()
                        .gap_3()
                        .items_center()
                        .child(div().size(visual_px + px(4.)).flex_shrink_0().flex().items_center().justify_center().child(visual))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .child(div().min_w_0().flex_shrink(1.).text_sm().font_weight(FontWeight::MEDIUM).whitespace_nowrap().overflow_hidden().text_ellipsis().when(dim, |d| d.opacity(0.6)).on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, _, _| this.name_hit = true)).child(name_text.clone()))
                                        .children(lock)
                                        .children(git.map(|(g, c)| git_letter(g, p.mark_on_row(sel_on, c), &p)))
                                        .children(cmp_word.map(|(g, c)| div().flex_shrink_0().px_1().text_size(px(p.fs_xs)).font_weight(FontWeight::SEMIBOLD).text_color(c).child(g))),
                                )
                                .children(facts.unwrap_or_default().into_iter().map(|t| div().text_xs().text_color(p.text_secondary).whitespace_nowrap().overflow_hidden().text_ellipsis().child(t))),
                        ),
                    GridStyle::List => h_flex()
                        .px_2()
                        .gap_2()
                        .items_center()
                        .child(div().size(visual_px).flex_shrink_0().flex().items_center().justify_center().child(visual))
                        .child(div().flex_1().min_w_0().text_sm().whitespace_nowrap().overflow_hidden().text_ellipsis().when(dim, |d| d.opacity(0.6)).on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, _, _| this.name_hit = true)).child(name_text.clone()))
                        .children(lock)
                        .children(git.map(|(g, c)| git_letter(g, p.mark_on_row(sel_on, c), &p)))
                        .children(cmp_word.map(|(g, c)| div().flex_shrink_0().px_1().text_size(px(p.fs_xs)).font_weight(FontWeight::SEMIBOLD).text_color(c).child(g))),
                };
                let renaming_here = self.renaming.as_ref().is_some_and(|(i, _)| *i == ei);
                let base = if style != GridStyle::Tiles && renaming_here {
                    // the rename box replaces the name line
                    let inp = self.renaming.as_ref().map(|(_, i)| i.clone()).unwrap();
                    h_flex().px_2().gap_2().items_center().child(div().size(visual_px).flex_shrink_0()).child(
                        // the box grows to the left (border + padding) so the text keeps its place
                        div()
                            .flex_1()
                            .h(px(24.))
                            .ml(px(-RENAME_INSET))
                            .px(px(RENAME_INSET - 1.))
                            .rounded(px(4.))
                            .bg(p.card_bg)
                            .border_1()
                            .border_color(p.accent)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(gpui_kit::component::input::Input::new(&inp).appearance(false).small().px_0()),
                    )
                } else {
                    base
                };
                let cell = base
                    .id(("cell", vi))
                    .w(tile_w)
                    .h(row_h - px(4.))
                    .rounded(if tiles { px(p.tile_radius) } else { theme::RADIUS })
                    // tiles: quiet fill + a thin accent outline (a pill would read as a crop)
                    .when(selected && !inactive, |d| d.bg(p.row_selection).text_color(p.text).border_1().border_color(if p.selection_border.a > 0. { p.selection_border } else { p.row_selection }))
                    // (no outline where the theme has none for a pane in the back: the fill alone, the mockups'; the border stays for the layout)
                    .when(selected && inactive, |d| d.bg(p.selection_inactive).border_1().border_color(if p.selection_inactive_border.a > 0. { p.selection_inactive_border } else { transparent_black() }))
                    .when(!selected, |d| d.border_1().border_color(transparent_black()))
                    .when(!selected && cmp_color.is_some(), |d| d.bg(cmp_color.unwrap_or(p.stripe).opacity(0.14)))
                    .when(cmp.is_some_and(|l| l.is_same()), |d| d.opacity(0.55))
                    .when(!selected && part.is_none(), |d| d.hover(|s| s.bg(p.hover)))
                    .when(!selected && part.is_some() && self.grid_hover.is_some_and(|(h, _)| h == vi), |d| d.bg(p.hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| this.on_row_mouse_down(vi, ev, window, cx)),
                    )
                    .on_mouse_up(MouseButton::Left, cx.listener(move |this, ev: &MouseUpEvent, _, cx| this.on_row_mouse_up(vi, ev, cx)))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| this.on_row_right_down(vi, window, cx)),
                    )
                    .when_some(self.path_of(ei), |d, path| file_drop_target(d, path, e.is_dir(), &p))
                .when_some(self.remote_drop_target(ei), |d, to| remote_drop_row(d, to, cx.entity().downgrade(), &p))
                    .when_some(self.drag_out_value(ei, cx), drag_out_row)
                    .when_some(self.remote_drag_value(ei, cx), |d, val| d.on_drag(val, |d: &crate::remote::RemoteDrag, _, _, cx| cx.new(|_| RemoteChip(d.clone()))))
                    // Settings → "Select files and folders on hover"; in a sliced row also the tile's fill (`grid_hover`)
                    .when(hover_select || part.is_some(), |d| {
                        let sliced = part.is_some();
                        d.on_hover(cx.listener(move |this, on: &bool, _, cx| this.cell_hover(vi, *on, sliced, hover_select, cx)))
                    });
                r = r.child(cell);
            }
            match part {
                None => out.push(r.into_any_element()),
                // one slice of the row: the row drawn whole, moved up by the slices above this one and cut to this slice
                Some(part) => out.push(
                    div()
                        .id(("gslice", row))
                        .w_full()
                        .h(slice_h)
                        .overflow_hidden()
                        .child(div().relative().top(-(slice_h * part as f32)).w_full().child(r))
                        .into_any_element(),
                ),
            }
        }
        out
    }

    fn on_row_mouse_down(&mut self, vi: usize, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        // a row painted before the list changed under it: what it was aimed at is not there any more
        if self.painted_rows != self.rows_stamp() {
            return;
        }
        // before anything changes: was this the only selected item, in a focused, active list?
        let on_name = std::mem::take(&mut self.name_hit);
        let was_renaming = self.renaming.is_some();
        let had_focus = window.is_window_active() && self.focus.is_focused(window);
        let was_only = self.visible.get(vi).is_some_and(|ei| self.selected.len() == 1 && self.selected.contains(ei));
        self.slow_click = None;
        // (before the name is applied: a question about it opens with the focus, which must stay there)
        window.focus(&self.focus, cx);
        // a click on another item applies the typed name, as a click anywhere else does
        if let Some(renamed_ei) = self.renaming.as_ref().map(|r| r.0) {
            self.commit_rename(false, window, cx);
            // (the clicked item stays selected, not the renamed one once it arrives)
            if self.visible.get(vi) != Some(&renamed_ei) {
                self.reselect = None;
            }
        }
        let Some(&ei) = self.visible.get(vi) else { return };
        let plain = !ev.modifiers.control && !ev.modifiers.shift;
        // Settings → "Open items with a single click"
        let single = self.opens_on_single_click(ei, cx);
        // A second click opens only what the first click of the pair was made on (`completes_double`). Otherwise it is a click like
        // any other: it selects.
        let name = self.entries[ei as usize].name.clone();
        let double = ev.click_count >= 2 && completes_double(self.first_click.as_ref(), self.load_serial, Some(&name));
        self.first_click = (ev.click_count == 1).then(|| FirstClick { load: self.load_serial, name: Some(name) });
        if ev.click_count >= 2 && !double {
            // (it landed on this row because the listing changed under the pointer: the user did not aim at it, so it does not even
            // select it)
            return;
        }
        if plain && double {
            // with "open with a single click" the first release has opened it already: a double click out of habit must not start
            // a program twice
            if !single {
                self.select_only(vi);
                self.open_entry(ei, cx);
            }
            return;
        }
        // Ctrl or Shift on a selected item may begin a drag of the selection (Ctrl copies, Shift moves): the pick or the range
        // is made on release, and only when no drag started, as in Explorer
        let waits = !plain && self.selected.contains(&ei);
        if waits {
            self.cursor = Some(vi);
        } else if !plain {
            self.pick_row(vi, ev.modifiers.control, ev.modifiers.shift);
        } else if !self.selected.contains(&ei) {
            self.select_only(vi);
        } else {
            // Clicking inside an existing multi-selection keeps it (so it can be dragged).
            self.cursor = Some(vi);
        }
        let pick_on_release = waits.then_some((ei, ev.modifiers.control, ev.modifiers.shift));
        let only_on_release = press_collapses(plain, self.selected.contains(&ei), self.selected.len(), ev.click_count, single);
        self.drag_origin = Some(RowPress { ei, origin: ev.position, open_on_release: plain && single && ev.click_count == 1, pick_on_release, only_on_release });
        // Explorer: a click on the name of the item that was already the only one selected
        // renames it, once the double-click time passes without a second click or a drag
        if plain && !single && !self.picking && ev.click_count == 1 && on_name && was_only && had_focus && !was_renaming {
            self.arm_slow_click(ei, cx);
        }
        cx.notify();
    }

    /// A Ctrl or Shift click on the row `vi`.
    fn pick_row(&mut self, vi: usize, ctrl: bool, shift: bool) {
        let anchor = if shift { self.anchor.unwrap_or(vi) } else { vi };
        pick(&mut self.selected, &self.visible, anchor, vi, ctrl, shift);
        self.cursor = Some(vi);
        self.anchor = Some(anchor);
    }

    fn opens_on_single_click(&self, ei: u32, cx: &App) -> bool {
        match cx.global::<crate::settings::Settings>().single_click {
            // (one click selects a file for the name row or the button; only a folder may open with it)
            _ if self.picking && !self.entries[ei as usize].is_dir() => false,
            crate::settings::ClickPref::Never => false,
            crate::settings::ClickPref::Folders => self.entries[ei as usize].is_dir(),
            crate::settings::ClickPref::Always => true,
        }
    }

    fn on_row_mouse_up(&mut self, vi: usize, ev: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.painted_rows != self.rows_stamp() {
            return;
        }
        let Some(&ei) = self.visible.get(vi) else { return };
        if let Some((_, ctrl, shift)) = self.drag_origin.as_ref().and_then(|p| p.pick_on_release).filter(|p| p.0 == ei) {
            self.drag_origin = None;
            self.pick_row(vi, ctrl, shift);
            cx.notify();
            return;
        }
        // a plain click on one of several selected items: only it stays (a drag has taken `drag_origin` by now)
        if self.drag_origin.as_ref().is_some_and(|press| press.only_on_release && press.ei == ei) && !ev.modifiers.control && !ev.modifiers.shift {
            self.drag_origin = None;
            self.select_only(vi);
            cx.notify();
            return;
        }
        // Open on release so a single-click setting still allows the item to start a drag.
        if self.drag_origin.as_ref().is_some_and(|press| press.open_on_release)
            && !ev.modifiers.control && !ev.modifiers.shift
            && completes_double(self.first_click.as_ref(), self.load_serial, Some(&self.entries[ei as usize].name))
        {
            self.drag_origin = None;
            self.select_only(vi);
            self.open_entry(ei, cx);
        }
    }

    /// Settings → "Select on hover": the pointer came onto (or left) the item at `vi`. Like Explorer's "point to select" the item is
    /// selected once the pointer has rested on it for the system's hover time, so passing over items on the way to another one
    /// leaves the selection alone (issue 101: it was in the Details layout only, and at once).
    /// The pointer came onto (or left) a tile of the Grid. In a sliced row (the grouped Grid) it comes onto one slice's copy of the tile
    /// after another: the tile counts as hovered while the pointer is over any of them (`grid_hover`), whatever order the copies are told
    /// in, and "select on hover" hears only the tile's own coming and going.
    fn cell_hover(&mut self, vi: usize, on: bool, sliced: bool, hover_select: bool, cx: &mut Context<Self>) {
        if !sliced {
            if hover_select {
                self.hover_row(vi, on, cx);
            }
            return;
        }
        let before = self.grid_hover.map(|h| h.0);
        self.grid_hover = grid_hover_step(self.grid_hover, vi, on);
        let after = self.grid_hover.map(|h| h.0);
        if before != after {
            if hover_select {
                if let Some(b) = before {
                    self.hover_row(b, false, cx);
                }
                if let Some(a) = after {
                    self.hover_row(a, true, cx);
                }
            }
            cx.notify();
        }
    }

    fn hover_row(&mut self, vi: usize, on: bool, cx: &mut Context<Self>) {
        let Some(&ei) = self.visible.get(vi) else { return };
        if !on {
            if self.hover_pick.is_some_and(|(e, _)| e == ei) {
                self.hover_pick = None;
            }
            return;
        }
        self.slow_click_serial += 1;
        let serial = self.slow_click_serial;
        self.hover_pick = Some((ei, serial));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(hover_time()).await;
            let _ = this.update(cx, |v, cx| {
                if v.hover_pick != Some((ei, serial)) {
                    return;
                }
                v.hover_pick = None;
                // not while a press, a drag, a rubber band or a rename is going on, and not over a multi-selection made by hand
                let busy = v.drag_origin.is_some() || v.marquee.is_some() || v.renaming.is_some();
                let Some(now) = v.visible.iter().position(|&e| e == ei) else { return };
                if busy {
                    return;
                }
                // with Ctrl held the item joins the selection, with Shift the selection runs from the anchor to it, as in Explorer's
                // "point to select" (issue 101: each hover replaced the selection)
                let (ctrl, shift) = (leaf_sys::input::ctrl_down(), leaf_sys::input::shift_down());
                if shift {
                    let anchor = v.anchor.unwrap_or(now);
                    v.select_range(anchor, now);
                    v.anchor = Some(anchor);
                    cx.notify();
                } else if ctrl {
                    if v.selected.insert(ei) {
                        v.cursor = Some(now);
                        v.anchor = Some(now);
                        cx.notify();
                    }
                } else if !(v.selected.len() == 1 && v.selected.contains(&ei)) {
                    v.select_only(now);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// A click on a file in a column to the right of the list's: once the double-click time passes without a second click, that
    /// column's folder becomes the list's and the file is selected in it. Not at once: the columns move over by one then, and the
    /// second click of a double click (which opens the file) has to land on the same row first.
    fn pick_in_column(&mut self, dir: PathBuf, name: String, cx: &mut Context<Self>) {
        self.static_pick += 1;
        let serial = self.static_pick;
        let wait = std::time::Duration::from_millis(leaf_sys::input::double_click_ms() as u64);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |v, cx| {
                if v.static_pick == serial {
                    v.set_reselect(name);
                    v.navigate(Location::Path(dir), cx);
                }
            });
        })
        .detach();
    }

    /// Right-click on a row of a side column: its folder becomes the list, the item is selected and gets its own menu.
    fn menu_in_column(&mut self, dir: PathBuf, name: String, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.static_pick += 1;
        self.set_reselect(name.clone());
        self.column_menu = Some((dir.clone(), name, at, Instant::now() + std::time::Duration::from_secs(3)));
        self.navigate(Location::Path(dir), cx);
        cx.notify();
    }

    fn show_column_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((dir, name, at, until)) = self.column_menu.clone() else { return };
        if Instant::now() > until || self.current_dir().as_deref() != Some(dir.as_path()) {
            self.column_menu = None;
            return;
        }
        if self.loading || !self.selected_names().iter().any(|n| **n == *name) {
            return;
        }
        self.column_menu = None;
        cx.defer_in(window, move |v, window, cx| {
            v.menu_at = Some(at);
            v.show_context_menu(false, window, cx);
            v.menu_at = None;
        });
    }

    fn arm_slow_click(&mut self, ei: u32, cx: &mut Context<Self>) {
        self.slow_click_serial += 1;
        let serial = self.slow_click_serial;
        self.slow_click = Some((ei, serial));
        let wait = std::time::Duration::from_millis(leaf_sys::input::double_click_ms() as u64);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |v, cx| {
                if v.slow_click != Some((ei, serial)) {
                    return;
                }
                v.slow_click = None;
                // the selection must still be just this item, under the cursor
                let still = v.selected.len() == 1 && v.selected.contains(&ei) && v.cursor_entry() == Some(ei);
                if still && v.renaming.is_none() {
                    v.request_rename();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn on_drag_motion(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(press) = &self.drag_origin else { return };
        if !left_still_held(ev) {
            self.drag_origin = None;
            return;
        }
        let d = ev.position - press.origin;
        if d.x.abs() + d.y.abs() > px(8.) {
            crate::platform::drag_log(format_args!("row drag passes 8 px at {:?} (toolkit drag {})", ev.position, cx.has_active_drag()));
            self.drag_origin = None;
            self.slow_click = None;
            self.start_drag_out(window, cx);
        }
    }

    /// Window position → coordinates inside the scrolled list content.
    fn content_point(&self, pos: Point<Pixels>) -> Point<Pixels> {
        let st = self.scroll.0.borrow();
        let b = st.base_handle.bounds();
        let off = st.base_handle.offset();
        point(pos.x - b.origin.x - off.x, pos.y - b.origin.y - off.y)
    }

    fn begin_marquee(&mut self, ev: &MouseDownEvent) {
        let p = self.content_point(ev.position);
        let base = if ev.modifiers.control || ev.modifiers.shift { self.selected.clone() } else { HashSet::new() };
        crate::platform::drag_log(format_args!("band starts at {:?}", ev.position));
        self.marquee = Some(Marquee { start: p, cur: p, base });
    }

    fn update_marquee(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let cur = self.content_point(pos);
        let Some(m) = self.marquee.as_mut() else { return };
        m.cur = cur;
        let (x0, x1) = (f32::from(m.start.x.min(cur.x)), f32::from(m.start.x.max(cur.x)));
        let (y0, y1) = (f32::from(m.start.y.min(cur.y)), f32::from(m.start.y.max(cur.y)));
        let mut sel = m.base.clone();
        // the rows the box is on, top to bottom; and whether it was pulled towards the first of them
        let mut hit: Vec<usize> = Vec::new();
        let (up, left) = (cur.y < m.start.y, cur.x < m.start.x);
        let n = self.visible.len();
        if n > 0 && (y1 - y0 > 2.0 || x1 - x0 > 2.0) {
            match self.shown_mode() {
                ViewMode::Details => {
                    let pad = 4.0;
                    let h = f32::from(self.row_h());
                    if y1 >= pad {
                        let rows = if self.grouped() { self.rows.len() } else { n };
                        let first = ((y0 - pad).max(0.0) / h) as usize;
                        let last = (((y1 - pad) / h) as usize).min(rows - 1);
                        for r in first..=last.max(first).min(rows - 1) {
                            let vi = if self.grouped() {
                                match self.rows[r] {
                                    Row::Item(vi) => vi,
                                    Row::Header(..) => continue,
                                }
                            } else {
                                r
                            };
                            hit.push(vi);
                        }
                    }
                }
                ViewMode::Columns => {}
                ViewMode::Grid => {
                    let (pt, pl) = (8.0, GRID_PAD_X);
                    let cw = f32::from(if self.grid_style == GridStyle::Tiles { self.grid_card_w() } else { self.grid_tile_w() } + GRID_GAP);
                    let rh = f32::from(self.grid_row_h());
                    let cols = self.grid_cols.max(1);
                    if self.grid_grouped() && y1 >= pt && x1 >= pl {
                        // lines one slice high: every row of tiles a slice of the band touches
                        let units = self.grid_units_now();
                        let unit = f32::from(self.grid_slices().1);
                        let u0 = ((y0 - pt).max(0.0) / unit) as usize;
                        let u1 = (((y1 - pt) / unit) as usize).min(units.0.len().saturating_sub(1));
                        let c0 = ((x0 - pl).max(0.0) / cw) as usize;
                        let c1 = (((x1 - pl) / cw) as usize).min(cols - 1);
                        for u in u0..=u1 {
                            if let Some(GridUnit::Tiles { start, len, .. }) = units.0.get(u) {
                                for c in c0..=c1.min(len - 1) {
                                    hit.push(start + c);
                                }
                            }
                        }
                    } else if y1 >= pt && x1 >= pl {
                        let r0 = ((y0 - pt).max(0.0) / rh) as usize;
                        let r1 = ((y1 - pt) / rh) as usize;
                        let c0 = ((x0 - pl).max(0.0) / cw) as usize;
                        let c1 = (((x1 - pl) / cw) as usize).min(cols - 1);
                        for r in r0..=r1 {
                            for c in c0..=c1 {
                                let vi = r * cols + c;
                                if vi < n {
                                    hit.push(vi);
                                }
                            }
                        }
                    }
                }
            }
        }
        hit.retain(|&vi| vi < n);
        sel.extend(hit.iter().map(|&vi| self.visible[vi]));
        self.selected = sel;
        // the arrows and Shift+click go on from the box, as in Explorer: the anchor on the item where it began, the cursor on
        // the one it was pulled to (a slice of a grouped Grid's row names its tiles again, hence min and max)
        if let (Some(&first), Some(&last)) = (hit.iter().min(), hit.iter().max()) {
            let cols = if self.view_mode == ViewMode::Grid { self.grid_cols.max(1) } else { 1 };
            let backwards = if self.view_mode == ViewMode::Grid && first / cols == last / cols { left } else { up };
            (self.anchor, self.cursor) = if backwards { (Some(last), Some(first)) } else { (Some(first), Some(last)) };
        }
        cx.notify();
    }

    fn render_marquee(&self, p: &Palette) -> Option<AnyElement> {
        let m = self.marquee.as_ref()?;
        let off = self.scroll.0.borrow().base_handle.offset();
        let x0 = m.start.x.min(m.cur.x) + off.x;
        let y0 = m.start.y.min(m.cur.y) + off.y;
        let w = (m.start.x - m.cur.x).abs();
        let h = (m.start.y - m.cur.y).abs();
        if w < px(3.) && h < px(3.) {
            return None;
        }
        Some(
            div()
                .absolute()
                .left(x0)
                .top(y0)
                .w(w)
                .h(h)
                .bg(p.selection)
                .border_1()
                .border_color(p.selection_border)
                .into_any_element(),
        )
    }

    /// Space held to peek (QuickLook's "hold to preview"): released after a long press, the
    /// preview it opened closes. A short press keeps toggling as before.
    fn on_key_up(&mut self, ev: &KeyUpEvent, cx: &mut Context<Self>) {
        if ev.keystroke.key != "space" {
            return;
        }
        let Some(pressed) = self.space_hold.take() else { return };
        if pressed.elapsed() >= std::time::Duration::from_millis(400)
            && QUICK_LOOK_OPEN.load(Ordering::Relaxed)
            && crate::look::config::LookSettings::load().look_hold_to_close
        {
            cx.emit(FolderEvent::QuickLook);
        }
    }

    /// Explorer-style type-ahead: typing selects the next item whose name starts with the typed text.
    fn on_typeahead(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let m = &ev.keystroke.modifiers;
        // Ctrl+Alt together is AltGr on Windows (Turkish Q: AltGr+ı = i, AltGr+Q = @): that is text
        let altgr = m.control && m.alt;
        if ((m.control || m.alt) && !altgr) || m.platform || self.renaming.is_some() {
            return;
        }
        let now = Instant::now();
        // Space: Quick Look — unless a type-ahead name is being typed ("my file")
        if ev.keystroke.key == "space" && !m.shift {
            let typing = !self.typeahead.0.is_empty() && now.duration_since(self.typeahead.1) <= std::time::Duration::from_millis(900);
            if !typing {
                // holding Space repeats the key: one toggle per press
                if ev.is_held {
                    cx.stop_propagation();
                    return;
                }
                if self.cursor_entry().is_some() || QUICK_LOOK_OPEN.load(Ordering::Relaxed) {
                    self.space_hold = (!QUICK_LOOK_OPEN.load(Ordering::Relaxed)).then_some(now);
                    cx.emit(FolderEvent::QuickLook);
                    cx.stop_propagation();
                }
                return;
            }
        }
        let Some(ch) = ev.keystroke.key_char.as_ref().filter(|c| !c.chars().any(|c| c.is_control())) else { return };
        // Settings → "Typing filters this folder" (OneCommander's way, issue 106): the letters go to the filter bar instead
        if !ch.is_empty() && cx.global::<crate::settings::Settings>().type_to_filter && typing_can_filter(self.location()) {
            cx.emit(FolderEvent::StartFilter(ch.clone()));
            cx.stop_propagation();
            return;
        }
        if ch.is_empty() || self.visible.is_empty() {
            return;
        }
        let fresh = now.duration_since(self.typeahead.1) > std::time::Duration::from_millis(900);
        if fresh {
            self.typeahead.0.clear();
        }
        self.typeahead.0.push_str(&rf_core::entry::fold_case(ch));
        self.typeahead.1 = now;
        let needle = self.typeahead.0.clone();
        // Repeating one letter cycles through matches; otherwise search from the cursor.
        let single_repeat = needle.chars().count() > 1 && needle.chars().all(|c| Some(c) == needle.chars().next());
        let needle = if single_repeat { needle.chars().next().unwrap().to_string() } else { needle };
        let n = self.visible.len();
        let start = match self.cursor {
            Some(c) if fresh || single_repeat => c + 1,
            Some(c) => c,
            None => 0,
        };
        for k in 0..n {
            let vi = (start + k) % n;
            if starts_with_folded(self.entries[self.visible[vi] as usize].shown(), &needle) {
                self.select_only(vi);
                let row = if self.view_mode == ViewMode::Grid { self.grid_line_of(vi) } else { self.list_row(vi) };
                self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                cx.notify();
                cx.stop_propagation();
                return;
            }
        }
    }

    /// The selection in a folder on a server: each address with whether it is a folder (links are left out: not followed).
    pub(crate) fn selection_remote(&self) -> Vec<(rf_core::vpath::VPath, bool)> {
        let mut v: Vec<u32> = self.selected.iter().copied().collect();
        v.sort_unstable();
        v.into_iter()
            .filter_map(|i| Some((self.remote_of(i)?, self.entries.get(i as usize)?)))
            .filter(|(_, e)| !e.link)
            .map(|(v, e)| (v, e.is_dir()))
            .collect()
    }

    /// The selection in a folder on a server with links too (they are moved, renamed or unlinked, never followed).
    pub(crate) fn selection_remote_all(&self) -> Vec<(rf_core::vpath::VPath, bool)> {
        let mut v: Vec<u32> = self.selected.iter().copied().collect();
        v.sort_unstable();
        v.into_iter().filter_map(|i| Some((self.remote_of(i)?, self.entries.get(i as usize)?))).map(|(v, e)| (v, !e.link && e.is_dir())).collect()
    }

    /// The address of entry `ei` when this view shows items on a server: of a folder there, or of a search below one.
    pub(crate) fn remote_of(&self, ei: u32) -> Option<rf_core::vpath::VPath> {
        let e = self.entries.get(ei as usize)?;
        match self.location() {
            Location::Remote(dir) => Some(dir.join(&e.name)),
            Location::RemoteSearch { .. } => Some(self.remote_parents.get(ei as usize)?.join(&e.name)),
            _ => None,
        }
    }

    /// Whether this view shows items on a server.
    pub(crate) fn on_server(&self) -> bool {
        matches!(self.location(), Location::Remote(_) | Location::RemoteSearch { .. })
    }

    /// Whether the items shown are on a server that can be written to (rename, delete, move), in a search there too.
    pub(crate) fn remote_items_writable(&self) -> bool {
        match self.location() {
            Location::Remote(v) | Location::RemoteSearch { root: v, .. } => crate::remote::writable(v),
            _ => false,
        }
    }

    /// leaf changed items on a server that a search here may list: `to` is where each is now (`None`: deleted or moved away).
    pub(crate) fn remote_changed(&mut self, changes: Vec<(rf_core::vpath::VPath, Option<rf_core::vpath::VPath>)>, cx: &mut Context<Self>) {
        if !matches!(self.location(), Location::RemoteSearch { .. }) || changes.is_empty() {
            return;
        }
        let (entries, dirs, remap) = crate::remote_search::patch_rows(&self.entries, &self.remote_parents, &changes);
        self.remote_parents = dirs;
        self.install_rows(virtual_rows::Rows { entries, parents: Vec::new(), remap }, cx);
    }

    /// The folder on a server this view shows, when it can be written to.
    pub(crate) fn remote_writable_dir(&self) -> Option<rf_core::vpath::VPath> {
        match self.location() {
            Location::Remote(v) if crate::remote::writable(v) => Some(v.clone()),
            _ => None,
        }
    }

    /// A local folder that downloads may go into (not an archive, FTP, a server's share list or any other special place).
    pub(crate) fn download_dir(&self) -> Option<PathBuf> {
        match self.location() {
            Location::Path(p) if !crate::remote::is_address_path(p) && leaf_sys::network::server_root(p).is_none() && crate::archive_view::split(p).is_none() => Some(p.clone()),
            _ => None,
        }
    }

    /// The file under the cursor in a folder on a server (for leaf-look: fetched first), with its size.
    pub(crate) fn remote_look_target(&self) -> Option<(rf_core::vpath::VPath, u64)> {
        let ei = self.cursor_entry()?;
        let e = self.entries.get(ei as usize).filter(|e| !e.is_dir() && !e.link)?;
        Some((self.remote_of(ei)?, e.size))
    }

    /// Alt+F in a folder on a server: follows the file under the cursor (a log), or stops following. Returns false when there is
    /// no such file here.
    pub(crate) fn toggle_remote_follow(&mut self) -> bool {
        // (one that "Disconnect" ended is started anew)
        if self.remote_tail.take().is_some_and(|t| !t.is_over()) {
            return true;
        }
        let Some((v, _)) = self.remote_look_target() else { return false };
        self.remote_tail = Some(crate::remote::follow(v));
        true
    }

    /// Selects what a download brought into `dir`, if this view still shows that folder then.
    pub(crate) fn select_arrived(&self, dir: PathBuf, cx: &mut Context<Self>) -> Box<dyn FnOnce(Vec<PathBuf>, &mut App)> {
        let this = cx.entity().downgrade();
        Box::new(move |arrived, cx| {
            let names: Vec<String> = arrived.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
            let _ = this.update(cx, |v, cx| {
                if v.current_dir().as_deref() == Some(dir.as_path()) {
                    v.rows_added(&arrived, cx);
                    v.select_when_listed(names, cx);
                }
            });
        })
    }

    /// What a drag started on row `ei` of a folder on a server carries: the selection when the row is in it, else the row.
    /// What a drag that starts on the row of `ei` takes along. The value is made for every painted row in every frame, so a
    /// big selection is only listed for the row the button is held on. The other selected rows carry nothing rather than one
    /// item: a drag too quick for a frame in between then does nothing instead of part of the job.
    fn carried(&self, ei: u32, cx: &App) -> Carried {
        carried(self.selected.contains(&ei), self.selected.len(), self.drag_origin.as_ref().is_some_and(|p| p.ei == ei), cx.has_active_drag())
    }

    /// The folder on a server that a drop on the row of `ei` goes into.
    fn remote_drop_target(&self, ei: u32) -> Option<rf_core::vpath::VPath> {
        let dir = self.remote_writable_dir()?;
        let e = self.entries.get(ei as usize).filter(|e| e.is_dir() && !e.link)?;
        Some(dir.join(&e.name))
    }

    fn remote_drag_value(&self, ei: u32, cx: &App) -> Option<crate::remote::RemoteDrag> {
        if !self.on_server() {
            return None;
        }
        match self.carried(ei, cx) {
            Carried::Selection => {
                let items = self.selection_remote();
                return (!items.is_empty()).then_some(crate::remote::RemoteDrag(items));
            }
            Carried::Nothing => return Some(crate::remote::RemoteDrag(Vec::new())),
            Carried::One => {}
        }
        let e = self.entries.get(ei as usize).filter(|e| !e.link)?;
        Some(crate::remote::RemoteDrag(vec![(self.remote_of(ei)?, e.is_dir())]))
    }

    pub fn selection_paths(&self) -> Vec<PathBuf> {
        let mut v: Vec<u32> = self.selected.iter().copied().collect();
        v.sort_unstable();
        v.into_iter().filter_map(|i| self.path_of(i)).collect()
    }

    /// The selection, each with whether it is a folder (no disk access).
    pub fn selection_with_kind(&self) -> Vec<(PathBuf, bool)> {
        let mut v: Vec<u32> = self.selected.iter().copied().collect();
        v.sort_unstable();
        v.into_iter().filter_map(|i| self.path_of(i).map(|p| (p, self.entries[i as usize].is_dir()))).collect()
    }

    pub fn item_count(&self) -> usize {
        self.visible.len()
    }

    pub fn selection_summary(&self) -> (usize, u64, bool) {
        let mut size = 0;
        let mut has_dir = false;
        for &i in &self.selected {
            let e = &self.entries[i as usize];
            size += e.size;
            has_dir |= e.is_dir();
        }
        (self.selected.len(), size, has_dir)
    }

    /// Selection details for the status line: what was read for the selected files (None while it is being read) and whether a
    /// selected folder is still being measured (its size is not in the total yet). Starts the reading when the selection changed.
    pub(crate) fn selection_details(&mut self, cx: &mut Context<Self>) -> (Option<Arc<crate::selection_stats::Stats>>, bool) {
        // (asked at every redraw: the key is made from the selection alone, without sorting it or building a path)
        let key = selection_key(self.selected.iter().copied(), (self.load_serial, self.entries_gen, self.entries.len()));
        if self.sel_stats.as_ref().is_none_or(|(k, _)| *k != key) {
            let mut ids: Vec<u32> = self.selected.iter().copied().collect();
            ids.sort_unstable();
            let mut files = Vec::new();
            let mut dirs = Vec::new();
            for &i in &ids {
                let Some(e) = self.entries.get(i as usize) else { continue };
                let (is_dir, size, cat) = (e.is_dir(), e.size, crate::icons::category(e));
                let Some(path) = self.path_of(i) else { continue };
                if is_dir {
                    dirs.push(path.clone());
                }
                files.push(crate::selection_stats::Picked { path, cat, size: if is_dir { 0 } else { size } });
            }
            self.sel_measuring = dirs;
            self.sel_stats = Some((key, None));
            self._sel_stats_task = Some(cx.spawn(async move |this, cx| {
                let st = cx.background_spawn(async move { crate::selection_stats::compute(files) }).await;
                let _ = this.update(cx, |v, cx| {
                    if v.sel_stats.as_ref().is_some_and(|(k, _)| *k == key) {
                        v.sel_stats = Some((key, Some(Arc::new(st))));
                        cx.notify();
                    }
                });
            }));
        }
        // (only the selected folders whose size is still being measured are looked at again)
        let mut measuring = std::mem::take(&mut self.sel_measuring);
        measuring.retain(|p| !matches!(self.folder_size(p.clone(), cx), DirSize::Done(_)));
        let pending = !measuring.is_empty();
        self.sel_measuring = measuring;
        (self.sel_stats.as_ref().and_then(|(_, s)| s.clone()), pending)
    }

    /// Folders whose size was measured carry it in their entry, so sorting by Size puts them
    /// among the files by their real size. Returns whether anything changed.
    fn apply_dir_sizes(&mut self, on_disk: bool) -> bool {
        if self.folder_sizes.is_empty() {
            return false;
        }
        let mut changed = false;
        for i in 0..self.entries.len() {
            if !self.entries[i].is_dir() {
                continue;
            }
            let Some(p) = self.path_of(i as u32) else { continue };
            if let Some(DirSize::Done(s)) = self.folder_sizes.get(&p) {
                let b = DirSize::bytes(*s, on_disk);
                if self.entries[i].size != b {
                    Arc::make_mut(&mut self.entries)[i].size = b;
                    self.entries_gen += 1;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Re-sorts when measured folder sizes changed what a Size sort shows.
    fn resort_for_sizes(&mut self, cx: &mut Context<Self>) {
        let on_disk = cx.global::<crate::settings::Settings>().folder_size_on_disk;
        if self.apply_dir_sizes(on_disk) && self.sort.key == SortKey::Size {
            // (a sort under way is left to finish: started over at every size that arrives it would never land)
            if self.jobs.sorting() {
                self.jobs.resort_again = true;
            } else {
                self.rebuild_visible(cx);
            }
        }
    }

    /// Narrow panes (dual pane, small windows) drop columns: Type first, then Date.
    /// Size of folder `p` as far as known; asks for it when it was never requested. Requests of
    /// one frame start together as one batch (all folders walk in parallel, each shows up as soon
    /// as it is done; running totals in between).
    /// How many items a sub-folder holds (one level, read on a worker; the list is drawn again when it is known). None for folders
    /// that are not on a local disk (a network share would be asked once per row); Some(None) while it is being read.
    fn child_count(&mut self, p: PathBuf, cx: &mut Context<Self>) -> Option<Option<u32>> {
        if p.to_string_lossy().starts_with(r"\\") {
            return None;
        }
        if let Some(n) = crate::mockup_demo::child_count(&p) {
            return Some(Some(n));
        }
        if let Some(n) = self.child_counts.get(&p) {
            // (u32::MAX: the folder could not be read)
            return (*n != Some(u32::MAX)).then_some(*n);
        }
        self.child_counts.insert(p.clone(), None);
        let serial = self.load_serial;
        let work = cx.background_spawn({
            let p = p.clone();
            async move { std::fs::read_dir(&p).map(|r| r.count() as u32).ok() }
        });
        cx.spawn(async move |this, cx| {
            let n = work.await;
            let _ = this.update(cx, |v, cx| {
                if v.load_serial == serial {
                    v.child_counts.insert(p, Some(n.unwrap_or(u32::MAX)));
                    cx.notify();
                }
            });
        })
        .detach();
        Some(None)
    }

    /// `now`: rows as they are on the disk now, before they replace the listed ones. A sub-folder whose date moved had something added
    /// or taken away: its item count and its measured size are read again, the old ones stay until then (a folder copied into kept
    /// saying "0 items"). A folder written to all the time is read every few seconds, not at every change.
    fn folders_moved<'a>(&mut self, now: impl Iterator<Item = &'a Entry>, cx: &mut Context<Self>) {
        if self.child_counts.is_empty() && self.folder_sizes.is_empty() {
            return;
        }
        let Some(dir) = self.location().path().map(std::path::Path::to_path_buf) else { return };
        let asked: HashSet<&str> =
            self.child_counts.keys().chain(self.folder_sizes.keys()).filter(|p| p.parent() == Some(dir.as_path())).filter_map(|p| p.file_name()?.to_str()).collect();
        let moved = moved_folders(&self.entries, now, &asked);
        if moved.is_empty() {
            return;
        }
        self.stale_dirs.extend(moved.into_iter().map(|n| dir.join(&*n)));
        if std::mem::replace(&mut self.stale_running, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                let Ok(Some(dirs)) = this.update(cx, |v, _| {
                    let dirs: Vec<(PathBuf, bool)> = std::mem::take(&mut v.stale_dirs).into_iter().map(|p| (v.child_counts.contains_key(&p), p)).map(|(c, p)| (p, c)).collect();
                    v.stale_running = !dirs.is_empty();
                    v.stale_running.then_some(dirs)
                }) else {
                    return;
                };
                let read = cx
                    .background_spawn(async move {
                        dirs.into_iter()
                            .map(|(p, counted)| {
                                let n = counted.then(|| std::fs::read_dir(&p).map_or(u32::MAX, |r| r.count() as u32));
                                (p, n)
                            })
                            .collect::<Vec<_>>()
                    })
                    .await;
                let there = this.update(cx, |v, cx| {
                    for (p, n) in read {
                        // (gone from the maps: another folder is shown by now)
                        if let (Some(n), Some(slot)) = (n, v.child_counts.get_mut(&p)) {
                            *slot = Some(n);
                        }
                        match v.folder_sizes.get(&p) {
                            Some(DirSize::Done(_)) => v.queue_size(p, cx),
                            // (still being measured: once more when that is done)
                            Some(DirSize::Partial(_)) => {
                                v.stale_dirs.insert(p);
                            }
                            None => {}
                        }
                    }
                    cx.notify();
                });
                if there.is_err() {
                    return;
                }
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        })
        .detach();
    }

    /// The video's length for its tile's badge, once Windows has told it (asked in the background the first time).
    fn video_length(&mut self, p: PathBuf, cx: &mut Context<Self>) -> Option<SharedString> {
        if let Some(v) = self.video_lengths.get(&p) {
            return v.clone();
        }
        if let Some(len) = crate::mockup_demo::video_length(&p) {
            return Some(len.into());
        }
        self.video_lengths.insert(p.clone(), None);
        cx.spawn(async move |this, cx| {
            let q = p.clone();
            let got = cx
                .background_spawn(async move {
                    leaf_sys::props::media_props(&q).into_iter().find(|(k, _)| *k == "Duration").map(|(_, v)| short_length(&v))
                })
                .await;
            if let Some(len) = got.filter(|s| !s.is_empty()) {
                let _ = this.update(cx, |v, cx| {
                    v.video_lengths.insert(p, Some(len.into()));
                    cx.notify();
                });
            }
        })
        .detach();
        None
    }

    /// A click on the size of a folder on a server: measures it; while it runs, stops it.
    fn click_remote_size(&mut self, dir: rf_core::vpath::VPath, cx: &mut Context<Self>) {
        if self.remote_sizes.get(&dir).is_some_and(|s| s.running()) {
            self.remote_sizes.remove(&dir);
        } else {
            let key = dir.clone();
            let s = crate::remote_sizes::Sizing::start(dir.clone(), cx, move |v: &mut Self| v.remote_sizes.get_mut(&key));
            self.remote_sizes.insert(dir, s);
        }
        cx.notify();
    }

    /// The folders shown here, on a server, whose size is neither known nor being measured (links are not followed).
    pub(crate) fn unmeasured_remote_dirs(&self) -> Vec<rf_core::vpath::VPath> {
        if !self.on_server() {
            return Vec::new();
        }
        let dirs = self.visible.iter().filter(|&&ei| self.entries.get(ei as usize).is_some_and(|e| e.is_dir() && !e.is_symlink()));
        let known = |d: &rf_core::vpath::VPath| self.remote_sizes.get(d).is_some_and(|s| !matches!(s.state, crate::remote_sizes::State::Failed(_)));
        dirs.filter_map(|&ei| self.remote_of(ei)).filter(|d| !known(d)).collect()
    }

    /// "Measure all": the sizes of all folders shown here, a few at a time.
    pub(crate) fn measure_all_remote(&mut self, cx: &mut Context<Self>) {
        let dirs = self.unmeasured_remote_dirs();
        let started = crate::remote_sizes::Sizing::start_all(dirs, cx, |d| {
            let key = d.clone();
            move |v: &mut Self| v.remote_sizes.get_mut(&key)
        });
        self.remote_sizes.extend(started);
        cx.notify();
    }

    fn folder_size(&mut self, p: PathBuf, cx: &mut Context<Self>) -> DirSize {
        if let Some(v) = self.folder_sizes.get(&p) {
            return *v;
        }
        self.folder_sizes.insert(p.clone(), DirSize::Partial(0));
        self.queue_size(p, cx);
        DirSize::Partial(0)
    }

    fn queue_size(&mut self, p: PathBuf, cx: &mut Context<Self>) {
        if self.size_queue.is_empty() {
            let this = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = this.update(cx, |v, cx| v.start_size_batch(cx));
            });
        }
        self.size_queue.push(p);
    }

    fn start_size_batch(&mut self, cx: &mut Context<Self>) {
        let dirs = std::mem::take(&mut self.size_queue);
        if dirs.is_empty() {
            return;
        }
        self.size_batches.push((leaf_sys::foldersize::SizeBatch::start(dirs.clone()), dirs));
        if self.size_polling {
            return;
        }
        self.size_polling = true;
        cx.spawn(async move |this, cx| {
            // quick first look (small folders and cache hits are done within milliseconds),
            // then running totals ten times a second
            let mut wait = std::time::Duration::from_millis(15);
            loop {
                cx.background_executor().timer(wait).await;
                wait = std::time::Duration::from_millis(100);
                let more = this
                    .update(cx, |v, cx| {
                        let (mut changed, mut finished) = (false, false);
                        for (b, dirs) in &v.size_batches {
                            for (i, d) in dirs.iter().enumerate() {
                                let now = DirSize::from(b.state(i));
                                let was = v.folder_sizes.get(d);
                                // (measured again: the size known so far stays until the new one is there)
                                if matches!((was, now), (Some(DirSize::Done(_)), DirSize::Partial(_))) {
                                    continue;
                                }
                                if was != Some(&now) {
                                    finished |= matches!(now, DirSize::Done(_));
                                    v.folder_sizes.insert(d.clone(), now);
                                    changed = true;
                                }
                            }
                        }
                        v.size_batches.retain(|(b, _)| !b.finished());
                        if changed {
                            // running totals only redraw; a finished size goes into the entries
                            // (a pass over every folder of the listing), not ten times a second
                            if finished {
                                v.resort_for_sizes(cx);
                            }
                            cx.notify();
                        }
                        let more = !v.size_batches.is_empty();
                        v.size_polling = more;
                        more
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        })
        .detach();
    }

    fn type_col_w(&self, cx: &App) -> Pixels {
        if self.is_search() {
            // location shares the free width with the name instead of squeezing it
            let free = f32::from(self.content_width) - 150. - 100. - 40. - self.gutter();
            px((free * 0.45).clamp(160., 460.))
        } else {
            px(self.col_widths(cx)[2])
        }
    }

    /// Results from many folders (search, tag): entries carry their own parent folder.
    pub fn is_search(&self) -> bool {
        matches!(self.location(), Location::Search { .. } | Location::RemoteSearch { .. } | Location::Tag(_) | Location::Library { .. })
    }

    /// Whether the items shown come from more than one folder (a search, a tag's page, a library, rows of several folders).
    pub(crate) fn several_folders(&self) -> bool {
        self.is_search() || !self.parents.is_empty()
    }

    /// The grouping the list is made with: the chosen one, unless it means nothing here.
    pub(crate) fn effective_group(&self) -> GroupBy {
        grouping(self.group, self.several_folders())
    }

    /// Folder containing entry `ei` (differs per entry in search results).
    /// The letter and colour of the git mark after an item's name (what changed in it, or below it for a folder), when marks are on.
    fn git_mark(&self, ei: u32, on: bool) -> Option<(&'static str, Hsla)> {
        if !on {
            return None;
        }
        let g = self.git.as_ref()?;
        let st = leaf_sys::git::state_for_child(g, self.parent_of(ei)?, &self.entries.get(ei as usize)?.name)?;
        (st != leaf_sys::git::FileState::Ignored).then(|| git_style(st))
    }

    pub(crate) fn parent_of(&self, ei: u32) -> Option<&std::path::Path> {
        if matches!(self.location(), Location::Shell { .. }) {
            return self.shell_items.get(ei as usize)?.fs_path.as_deref()?.parent();
        }
        match self.parents.get(ei as usize) {
            Some(p) => Some(p),
            None => self.location().path(),
        }
    }

    /// The calm dot after a folder's name when a coding agent session works in it (D2): the success colour while it works, the warning
    /// colour while it waits for the user. Nothing while the agent layer is off or no session is active.
    fn agent_dot(&self, ei: u32, p: &Palette, cx: &App) -> Option<Div> {
        if !crate::agents::any_active(cx) || !self.entries.get(ei as usize)?.is_dir() {
            return None;
        }
        let state = crate::agents::folder_state(cx, &self.path_of(ei)?)?;
        Some(div().size(px(7.)).flex_shrink_0().rounded_full().bg(crate::agents::state_color(state, p)))
    }

    /// Cut and waiting for a paste (asked only while something is, `cut_marks::any`).
    fn is_cut(&self, ei: u32) -> bool {
        if self.on_server() {
            // (an item there has no path: its address is what was marked)
            self.remote_of(ei).is_some_and(|v| crate::cut_marks::contains_server(&v))
        } else {
            self.path_of(ei).is_some_and(|p| crate::cut_marks::contains(&p))
        }
    }

    pub(crate) fn path_of(&self, ei: u32) -> Option<PathBuf> {
        if matches!(self.location(), Location::Shell { .. }) {
            // only items that are real files have a path; a phone's items have none
            return self.shell_items.get(ei as usize)?.fs_path.clone();
        }
        let name = &self.entries.get(ei as usize)?.name;
        // (a row kept painted for an extension is not a file any more: nothing acts on it)
        if !self.ghosts.is_empty() && self.ghosts.contains(name) {
            return None;
        }
        Some(self.parent_of(ei)?.join(&**name))
    }

    pub(crate) fn places_pinned_paths(&self, cx: &App) -> Vec<PathBuf> {
        self.places.read(cx).pinned.iter().map(|p| p.path.clone()).collect()
    }

    /// The drives "Send to" lists after the SendTo folder's entries, as Explorer's does: the removable and the network ones (root,
    /// name, icon).
    pub(crate) fn send_to_drives(&self, cx: &App) -> Vec<(PathBuf, String, gpui_kit::assets::IconName)> {
        use leaf_sys::drives::DriveKind;
        self.places
            .read(cx)
            .drives
            .iter()
            .filter(|d| matches!(d.kind, DriveKind::Removable | DriveKind::Network))
            .map(|d| (d.root.clone(), places::drive_name(d), places::drive_icon(d)))
            .collect()
    }

    pub(crate) fn refresh_places(&self, cx: &mut Context<Self>) {
        self.places.update(cx, |p, cx| p.refresh(cx));
    }

    /// Item shown in the preview pane.
    pub fn preview_target(&self) -> Option<(PathBuf, Entry)> {
        if matches!(self.location(), Location::Duplicates(_) | Location::Changes(_) | Location::Brain(_)) {
            return self.dup_selected.clone();
        }
        let ei = self.cursor_entry()?;
        let e = self.entries.get(ei as usize)?;
        Some((self.path_of(ei)?, e.clone()))
    }

    pub(crate) fn entry(&self, ei: u32) -> &Entry {
        &self.entries[ei as usize]
    }

    /// Entry under the keyboard cursor, or the single selected entry.
    pub(crate) fn cursor_entry(&self) -> Option<u32> {
        self.cursor
            .and_then(|c| self.visible.get(c).copied())
            .filter(|ei| self.selected.contains(ei))
            .or_else(|| (self.selected.len() == 1).then(|| *self.selected.iter().next().unwrap()))
    }

    pub(crate) fn set_renaming(
        &mut self,
        r: Option<(u32, Entity<gpui_kit::component::input::InputState>)>,
        sub: Option<Subscription>,
    ) {
        self.renaming = r;
        self._rename_sub = sub;
    }

    /// Still listing after a moment (the tab shows a spinner in place of its icon).
    pub(crate) fn busy(&self) -> bool {
        self.loading && self.load_started.elapsed() >= std::time::Duration::from_millis(400)
    }

    /// LEAF_MOCKUP_DEMO: the mockup's selection, cursor and rename box (a box that renames nothing), once the folder is listed.
    /// False while it is not listed yet.
    pub(crate) fn demo_dress(&mut self, select: &[&str], cursor: Option<&str>, rename: Option<(&str, &str)>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.loading || self.entries.is_empty() {
            return false;
        }
        let vi_of = |v: &Self, n: &str| v.visible.iter().position(|&i| &*v.entries[i as usize].name == n);
        self.selected.clear();
        for n in select {
            if let Some(vi) = vi_of(self, n) {
                let ei = self.visible[vi];
                self.selected.insert(ei);
            }
        }
        if let Some(c) = cursor.and_then(|n| vi_of(self, n)) {
            self.cursor = Some(c);
            self.anchor = Some(c);
        }
        if let Some((name, value)) = rename
            && let Some(vi) = vi_of(self, name)
        {
            let ei = self.visible[vi];
            let input = cx.new(|cx| gpui_kit::component::input::InputState::new(window, cx).default_value(value.to_string()));
            self.set_renaming(Some((ei, input)), None);
        }
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
        true
    }

    /// Select these names (in the current folder) as soon as they're listed: a paste or a copy
    /// into this folder shows what arrived, like Explorer does.
    pub(crate) fn select_when_listed(&mut self, names: Vec<String>, cx: &mut Context<Self>) {
        if names.is_empty() {
            return;
        }
        self.reveal_many = false;
        self.reselect_many = Some((names, Instant::now() + std::time::Duration::from_secs(6), self.selected_names()));
        self.soft_reload(cx);
    }

    /// [`Self::select_when_listed`] for items just made: they are shown even where the filter would hide them.
    pub(crate) fn select_new_when_listed(&mut self, names: Vec<String>, cx: &mut Context<Self>) {
        self.select_when_listed(names, cx);
        self.reveal_many = true;
    }

    /// The Recycle Bin page of this view while it shows one (the scripted test driver restores through it).
    pub(crate) fn recycle_view(&self) -> Option<Entity<crate::recycle_view::RecycleView>> {
        self.recycle.clone()
    }

    /// The folder a checkpoint of this tab is of: the change feed's folder, else the folder shown when it is a real folder on this
    /// computer (not a search, an archive, a server or a library).
    pub(crate) fn checkpoint_dir(&self) -> Option<PathBuf> {
        match self.location() {
            Location::Changes(p) | Location::Path(p) => Some(p.clone()).filter(|p| p.is_dir()),
            _ => None,
        }
    }

    /// The change feed page of this view while it shows one (the scripted test driver picks a row through it).
    pub(crate) fn changes_view(&self) -> Option<Entity<crate::changes_view::ChangesView>> {
        self.changes.clone()
    }

    /// The duplicate finder page of this view while it shows one (the scripted test driver ticks and deletes through it).
    pub(crate) fn dups_view(&self) -> Option<Entity<crate::duplicates_view::DuplicatesView>> {
        self.dups.clone()
    }

    /// What the status line says on the build junk page (the duplicate finder's is `DuplicatesView::status_text`) (empty: nothing yet).
    pub(crate) fn page_status(&self, cx: &App) -> Option<String> {
        let text = match self.location() {
            Location::BuildJunk(_) => self.junk.as_ref()?.read(cx).status_text(),
            Location::Changes(_) => self.changes.as_ref()?.read(cx).status_text(),
            Location::Brain(_) => self.brain.as_ref()?.read(cx).status_text(),
            Location::SyncJobs => self.sync.as_ref()?.read(cx).status_text(cx),
            Location::Downloads => self.downloads.as_ref()?.read(cx).status_text(),
            Location::Agents => self.agents.as_ref()?.read(cx).status_text(cx),
            Location::Servers => self.servers.as_ref()?.read(cx).status_text(),
            Location::DiskUsage(_) => self.disk_usage.as_ref()?.read(cx).status_text(),
            _ => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    /// The line of what was just done, while it is shown.
    pub(crate) fn done_note(&self) -> Option<&str> {
        self.done_note.as_ref().filter(|(_, at)| at.elapsed() < NOTE_FOR).map(|(text, _)| text.as_str())
    }

    /// A bulk rename is over: the renamed items (`names`: their new names) are selected and counted.
    pub(crate) fn select_renamed(&mut self, names: Vec<String>, cx: &mut Context<Self>) {
        if names.is_empty() {
            self.soft_reload(cx);
            return;
        }
        self.done_note = Some((format!("{} {}", crate::i18n::items(names.len()), crate::t!("renamed")), Instant::now()));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTE_FOR).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
        cx.notify();
        // (search results and libraries patch their rows, which stay selected by themselves)
        if self.is_search() {
            return;
        }
        // the old names leave the list: the new ones are waited for with nothing selected
        self.selected.clear();
        self.select_when_listed(names, cx);
    }

    pub(crate) fn set_reselect(&mut self, name: String) {
        self.reselect = Some(name);
    }

    /// Selects `name` and scrolls to it: now when the folder is listed, or once it is.
    pub(crate) fn select_now(&mut self, name: String, cx: &mut Context<Self>) {
        self.reselect = Some(name);
        if !self.loading {
            self.apply_reselect(cx);
        }
        cx.notify();
    }

    pub(crate) fn clear_reselect(&mut self) {
        self.reselect = None;
        self.rename_after_load = false;
    }

    /// A rename is being carried out: the row of `old` shows `new` until the listing has the new name (see `renamed`).
    pub(crate) fn show_renamed(&mut self, old: &str, new: &str) {
        self.renamed = Some((old.into(), new.into()));
    }

    /// A rename did not happen (the answer was no, the name was taken, the system refused): the row shows its own name again.
    pub(crate) fn rename_failed(&mut self, cx: &mut Context<Self>) {
        self.clear_reselect();
        if self.renamed.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn request_rename(&mut self) {
        self.pending_rename = true;
    }

    /// A new item was created; select it and start rename as soon as the watcher lists it.
    pub(crate) fn expect_new_item(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        if let Some(n) = name {
            self.reselect = Some(n);
            self.rename_after_load = true;
            self.soft_reload(cx);
        }
    }

    /// Where a menu opens: where a key put it, else at the pointer.
    pub(crate) fn menu_point(&mut self, window: &Window) -> Point<Pixels> {
        self.menu_at.take().unwrap_or_else(|| window.mouse_position())
    }

    /// The spot just under the cursor's row (without a selection: the list's top left), for the Menu key and Shift+F10, as in
    /// Explorer. `None` where the list's place is not known (columns view, nothing drawn): then at the pointer.
    fn keyboard_menu_point(&mut self) -> Option<Point<Pixels>> {
        if self.shown_mode() == ViewMode::Columns {
            return None;
        }
        let (bounds, offset) = {
            let state = self.scroll.0.borrow();
            (state.base_handle.bounds(), state.base_handle.offset())
        };
        if bounds.size.height <= px(0.) {
            return None;
        }
        let Some(vi) = self.cursor.filter(|&c| !self.selected.is_empty() && c < self.visible.len()) else {
            return Some(bounds.origin + point(px(40.), px(20.)));
        };
        let (line, height, x) = if self.view_mode == ViewMode::Grid {
            let cols = self.grid_cols.max(1);
            let height = if self.grid_grouped() { self.grid_slices().1 } else { self.grid_row_h() };
            let tile = bounds.size.width / cols as f32;
            (self.grid_line_of(vi), height, tile * (vi % cols) as f32 + px(20.))
        } else {
            (self.list_row(vi), self.row_h(), px(40.))
        };
        let y = (offset.y + height * (line + 1) as f32).clamp(px(0.), bounds.size.height);
        Some(bounds.origin + point(x, y))
    }

    fn on_row_right_down(&mut self, vi: usize, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        window.focus(&self.focus, cx);
        if self.painted_rows != self.rows_stamp() {
            return;
        }
        if let Some(&ei) = self.visible.get(vi) {
            if !self.selected.contains(&ei) {
                self.select_only(vi);
            }
        }
        cx.notify();
        self.show_context_menu(false, window, cx);
    }

    // ---------- opening ----------

    /// Shell folders (phones…): opens what only the shell can open. Returns false for items
    /// that are real files or folders (they go the ordinary way through `path_of`).
    fn open_shell_entry(&mut self, ei: u32, in_tab: bool, cx: &mut Context<Self>) -> bool {
        let Some(child) = self.shell_items.get(ei as usize).cloned() else { return true };
        let loc = if child.is_folder {
            match &child.fs_path {
                Some(p) if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("library-ms")) => {
                    Location::Library { file: p.clone(), name: child.name.clone() }
                }
                Some(_) => return false,
                // a network computer (`\nas`) is a path to us, the shell lists its shares
                None if child.parsing.starts_with(r"\\") => Location::Path(PathBuf::from(&child.parsing)),
                None => Location::Shell { parsing: child.parsing.clone(), name: child.name.clone() },
            }
        } else {
            if child.fs_path.is_some() {
                return false;
            }
            // an item on a phone: the shell fetches it and opens it with its default app
            let parsing = child.parsing;
            std::thread::spawn(move || {
                if let Err(e) = leaf_sys::shellfolder::open(&parsing) {
                    log::warn!("open {parsing}: {e:#}");
                }
            });
            return true;
        };
        if in_tab || cx.global::<crate::settings::Settings>().open_folders_in_new_tab {
            cx.emit(FolderEvent::OpenInNewTab(loc));
        } else {
            self.navigate(loc, cx);
        }
        true
    }

    /// The selected items of a shell folder, in list order.
    pub(crate) fn selection_shell(&self) -> Vec<leaf_sys::shellfolder::ShellChild> {
        let mut v: Vec<u32> = self.selected.iter().copied().collect();
        v.sort_unstable();
        v.into_iter().filter_map(|i| self.shell_items.get(i as usize).cloned()).collect()
    }

    /// Follows a link on a server to the folder or file at its end, or says why that can't be done.
    fn open_remote_link(&mut self, link: rf_core::vpath::VPath, in_tab: bool, cx: &mut Context<Self>) {
        let (name, serial) = (link.name().to_string(), self.load_serial);
        let work = cx.background_spawn(async move { follow_link(&link) });
        cx.spawn(async move |this, cx| {
            let found = work.await;
            let _ = this.update(cx, |v, cx| {
                // (the pane has gone elsewhere meanwhile: nothing opens over it)
                if v.load_serial != serial {
                    return;
                }
                match found {
                    Ok((to, true, _)) => {
                        let loc = Location::Remote(to);
                        if !v.picking && (in_tab || cx.global::<crate::settings::Settings>().open_folders_in_new_tab) {
                            cx.emit(FolderEvent::OpenInNewTab(loc));
                        } else {
                            v.navigate(loc, cx);
                        }
                    }
                    Ok((to, false, _)) if v.picking => cx.emit(FolderEvent::PickRemote(to)),
                    Ok((to, false, size)) => crate::remote::open_file(cx, to, size),
                    Err(why) => say(cx, format!("{} {name}", t!("Open")), why),
                }
            });
        })
        .detach();
    }

    /// For a command that works on this PC's files only: in a folder on a server it says so (and returns true).
    fn not_on_a_server(&self, cx: &mut Context<Self>) -> bool {
        let server = self.on_server();
        if server {
            say(cx, t!("Not on a server").to_string(), t!("This works on files on this PC. Copy them here first.").to_string());
        }
        server
    }

    /// What a command made for a row of the right-click menu acts on; `None` after a notice that says why not. The condition is
    /// the row's own `when` (the menu's switches in Settings hide rows, not commands).
    fn menu_row(&mut self, slot: Slot, title: &'static str, cx: &mut Context<Self>) -> Option<MenuRow> {
        // (a shortcut pressed while a name is typed is the rename box's)
        if self.renaming.is_some() {
            cx.propagate();
            return None;
        }
        if self.shell_read_only(cx) || self.not_on_a_server(cx) {
            return None;
        }
        let items = self.selection_paths();
        // (as the menu: a list that is not one folder, a tag's files, goes by the first item's folder)
        let Some(list_dir) = self.current_dir().or_else(|| items.first().and_then(|f| f.parent()).map(PathBuf::from)) else {
            say(cx, title.to_string(), t!("Open a folder first.").to_string());
            return None;
        };
        let single_dir = items.len() == 1 && self.selected_is_single_dir();
        let dir = if single_dir { items[0].clone() } else { list_dir.clone() };
        let in_archive = if items.is_empty() {
            crate::archive_view::split(&dir).is_some() && !dir.exists()
        } else {
            crate::nav_touch::any_inside_archive(&crate::nav_touch::RealDisk, &items)
        };
        let image = items.len() == 1 && leaf_sys::fileactions::is_image(&items[0]);
        let settings = cx.global::<crate::settings::Settings>();
        let ctx = MenuContext {
            target: MenuContext::target_of(items.len(), single_dir),
            count: items.len(),
            single_dir,
            in_archive,
            in_search: self.is_search(),
            show_flatten: settings.show_flatten,
            name_index: settings.name_index,
            archive_path: if items.is_empty() { crate::archive_view::is_browsable_path(&dir) } else { crate::archive_view::split(&dir).is_some() },
            ftp: crate::remote::is_address_path(&dir),
            image,
            runnable: items.len() == 1 && !image && leaf_sys::fileactions::is_runnable(&items[0]),
            fonts: !items.is_empty() && items.iter().all(|p| leaf_sys::fileactions::is_font(p)),
            extractable: !in_archive && !items.is_empty() && items.iter().all(|p| rf_archive::is_supported(p)),
            pinned: (items.is_empty() || single_dir) && self.places_pinned_paths(cx).contains(&dir),
            alias: if single_dir && crate::archive_view::split(&dir).is_none() { crate::aliases::name_of(&dir) } else { None },
            ..Default::default()
        };
        // (the menu has "Unpin" in the place of "Pin" for a pinned folder)
        let slot = if slot == Slot::Pin && ctx.pinned { Slot::Unpin } else { slot };
        let row = crate::menu_model::places().find(|p| p.slot == slot && p.targets.contains(ctx.target) && p.when.is_none_or(|w| w(&ctx)));
        let Some(row) = row else {
            say(cx, title.to_string(), why_not(slot, &ctx).to_string());
            return None;
        };
        Some(MenuRow { row, ctx, items, dir, list_dir })
    }

    /// "Tags…": the menu's Tags entries in a small menu at the selected row.
    fn choose_tags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.menu_row(Slot::Tags, t!("Tags"), cx) else { return };
        let me = cx.entity().downgrade();
        let items = crate::ctx_menu::tag_items(&me, &at.items, cx);
        let pos = self.keyboard_menu_point().unwrap_or_else(|| window.mouse_position());
        crate::fluent_menu::show(crate::fluent_menu::Menu { quick: Vec::new(), items }, pos, window, cx);
    }

    /// For a row whose action is made only inside the menu: builds the menu of the selection, unshown, and runs that entry.
    fn run_menu_row(&mut self, slot: Slot, title: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.menu_row(slot, title, cx) else { return };
        let me = cx.entity().downgrade();
        let menu = self.items_menu(&me, &at.list_dir, &at.items, cx);
        match entry_run(&menu.items, &at.row.label(&at.ctx)) {
            Some(run) => run(window, cx),
            None => say(cx, title.to_string(), t!("The right-click menu does not offer this for the selection.").to_string()),
        }
    }

    /// Copying leaves the links of a server out of the selection: said, not done in silence.
    pub(crate) fn note_links_left_out(&self, cx: &mut Context<Self>) {
        if self.on_server() && self.selected.iter().any(|&i| self.entries.get(i as usize).is_some_and(|e| e.link)) {
            say(cx, t!("Copy").to_string(), t!("Links are left out: a link on a server can't be copied. Open it and copy what it points to.").to_string());
        }
    }

    pub(crate) fn open_entry(&mut self, ei: u32, cx: &mut Context<Self>) {
        self.open_entry_in(ei, false, cx)
    }

    /// [`Self::open_entry`]; `in_tab`: one of several things opened together, so a folder gets a tab of its own instead of
    /// taking this view away from the others.
    fn open_entry_in(&mut self, ei: u32, in_tab: bool, cx: &mut Context<Self>) {
        if matches!(self.location(), Location::Shell { .. }) && self.open_shell_entry(ei, in_tab, cx) {
            return;
        }
        if self.on_server() {
            // a remote folder opens here (or in a new tab); a file is fetched to a cache copy and that is opened; a link is
            // asked where it leads first
            let e = &self.entries[ei as usize];
            let Some(at) = self.remote_of(ei) else { return };
            if e.is_dir() && !e.link {
                let loc = Location::Remote(at);
                if self.picking {
                    self.navigate(loc, cx);
                } else if in_tab || cx.global::<crate::settings::Settings>().open_folders_in_new_tab {
                    cx.emit(FolderEvent::OpenInNewTab(loc));
                } else {
                    self.navigate(loc, cx);
                }
            } else if !e.link && self.picking {
                cx.emit(FolderEvent::PickRemote(at));
            } else if !e.link {
                crate::remote::open_file(cx, at, e.size);
            } else {
                self.open_remote_link(at, in_tab, cx);
            }
            return;
        }
        let Some(path) = self.path_of(ei) else { return };
        let e = &self.entries[ei as usize];
        if self.picking {
            if e.is_dir() { self.navigate(Location::Path(path), cx) } else { cx.emit(FolderEvent::Pick(vec![path])) }
            return;
        }
        let browse = !e.is_dir()
            && cx.global::<crate::settings::Settings>().browse_archives
            && crate::archive_view::is_browsable(&path);
        // an archive goes where the setting says (its own tab or window, or here as a folder)
        let archive_to = if e.is_dir() { crate::settings::ArchiveOpen::Here } else { cx.global::<crate::settings::Settings>().archives_open_in };
        if browse && crate::archive_view::split_inside(&path).is_some() {
            self.open_nested_archive(path, archive_to, in_tab, cx);
            return;
        }
        if browse && archive_to == crate::settings::ArchiveOpen::NewWindow {
            cx.emit(FolderEvent::OpenInNewWindow(Location::Path(path)));
        } else if browse && archive_to == crate::settings::ArchiveOpen::NewTab {
            cx.emit(FolderEvent::OpenInNewTab(Location::Path(path)));
        } else if e.is_dir() || browse {
            if in_tab || cx.global::<crate::settings::Settings>().open_folders_in_new_tab {
                cx.emit(FolderEvent::OpenInNewTab(Location::Path(path)));
            } else {
                self.navigate(Location::Path(path), cx);
            }
        } else if crate::usenet::is_nzb(&path) {
            crate::usenet::open_nzb(path, cx);
        } else if crate::torrent::is_torrent(&path) && crate::modules::enabled(cx, crate::modules::Module::Torrent) {
            crate::torrent::open_torrent(path, cx);
        } else if is_lnk(&path) {
            self.open_shortcut(path, in_tab, cx);
        } else {
            open_in_background(path, cx);
        }
    }

    /// An archive inside an archive has no file to browse: a copy is taken out, and that opens where the setting says.
    fn open_nested_archive(&mut self, path: PathBuf, to: crate::settings::ArchiveOpen, in_tab: bool, cx: &mut Context<Self>) {
        let view = cx.weak_entity();
        let from = self.location().clone();
        let in_tab = in_tab || cx.global::<crate::settings::Settings>().open_folders_in_new_tab;
        crate::archive_view::open_nested(cx, path, move |copy, cx| {
            let _ = view.update(cx, |v, cx| {
                let loc = Location::Path(copy);
                match to {
                    crate::settings::ArchiveOpen::NewWindow => cx.emit(FolderEvent::OpenInNewWindow(loc)),
                    crate::settings::ArchiveOpen::NewTab => cx.emit(FolderEvent::OpenInNewTab(loc)),
                    // (the user went elsewhere while it was taken out: not pulled away from there)
                    _ if in_tab || v.location() != &from => cx.emit(FolderEvent::OpenInNewTab(loc)),
                    _ => v.navigate(loc, cx),
                }
            });
        });
    }

    /// A `.lnk` file: one that points at a folder opens that folder here, as a folder would (a user on Discord, 2026-11-20: it opened
    /// in Explorer); any other goes to the shell as before. The link is read off the UI thread (COM, and a target that has to wake up).
    fn open_shortcut(&mut self, path: PathBuf, in_tab: bool, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let link = path.clone();
            let folder = cx
                .background_executor()
                .spawn(async move { leaf_sys::shortcut::resolve(&link).ok().map(|i| i.target).filter(|t| !t.as_os_str().is_empty() && t.is_dir()) })
                .await;
            let _ = this.update(cx, |this, cx| match folder {
                Some(dir) if in_tab || cx.global::<crate::settings::Settings>().open_folders_in_new_tab => cx.emit(FolderEvent::OpenInNewTab(Location::Path(dir))),
                Some(dir) => this.navigate(Location::Path(dir), cx),
                None => open_in_background(path, cx),
            });
        })
        .detach();
    }

    /// Enter and "Open": one item as a double click would, several all of them (more than [`ASK_ABOVE`] only after asking).
    pub fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sel = enter_targets(self.cursor, &self.visible, &self.selected);
        if self.picking && sel.len() != 1 {
            cx.emit(FolderEvent::Pick(Vec::new()));
            return;
        }
        if sel.len() == 1 {
            self.open_entry(sel[0], cx);
            return;
        }
        let (all, ask) = open_several(&self.visible, &self.selected);
        if !ask {
            self.open_all(all, cx);
            return;
        }
        let me = cx.entity().downgrade();
        // by folder and name: the list may be read again, and the selection change, while the question stands
        let asked: Vec<_> = all.iter().map(|&i| (self.parents.get(i as usize).cloned(), self.entries[i as usize].name.clone())).collect();
        let there = self.location().clone();
        crate::prompt::show(
            t!("Open"),
            Some(format!("{} {}", t!("Open all of these?"), crate::i18n::items(all.len()))),
            None,
            vec![
                crate::prompt::Button::new(t!("Open all"), crate::prompt::Kind::Primary, move |_, _, cx| {
                    let _ = me.update(cx, |v, cx| {
                        if *v.location() == there {
                            v.open_all(same_items(&v.entries, &v.parents, &asked), cx);
                        }
                    });
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
    }

    fn open_all(&mut self, items: Vec<u32>, cx: &mut Context<Self>) {
        let mut in_archive = Vec::new();
        for i in items {
            if !self.entries[i as usize].is_dir()
                && let Some(p) = self.path_of(i)
                && crate::nav_touch::may_hold_archive(&p)
                && !p.exists()
                && crate::archive_view::split(&p).is_some()
            {
                // extracted together, one Status Center entry
                in_archive.push(p);
            } else {
                self.open_entry_in(i, true, cx);
            }
        }
        crate::archive_view::open_items(cx, in_archive);
    }

    // ---------- rendering ----------

    /// Column widths (modified, created, type, size, tags, git, sync): the live drag, else Settings, with every column nobody has
    /// dragged at the width its content measures (`auto_cols.rs`).
    /// …then the commit columns (message, author, date, hash) at 7..11.
    fn col_widths(&self, cx: &App) -> [f32; 11] {
        self.col_live.unwrap_or_else(|| {
            let c = &cx.global::<crate::settings::Settings>().columns;
            let (a, b, g) = (c.widths, c.extra_widths, c.git_widths);
            let mut w = self.auto_cols.apply([a[0], a[1], a[2], a[3], b[0], b[1], b[2], g[0], g[1], g[2], g[3]].map(f32::from));
            self.give_slack(&mut w, cx);
            w
        })
    }

    /// In a pane too narrow for all of it, a column dragged wider than its content gives that empty room up before the names are
    /// squeezed or a column is hidden. The stored widths stay: they are back once there is room.
    fn give_slack(&self, w: &mut [f32; 11], cx: &App) {
        let pane = f32::from(self.content_width);
        if pane <= 0. {
            return;
        }
        let c = self.wanted_cols(cx);
        // (in a search the type column is the location, with a width of its own)
        let search = self.is_search();
        let shown = [c.modified, c.created, c.kind && !search, c.size, c.tags, c.git, c.sync, c.commit[0], c.commit[1], c.commit[2], c.commit[3]];
        let mut need = 24. + self.gutter() + self.props_used_width(cx) + self.name_wanted(cx).map_or(NAME_EASY, |n| n.min(NAME_EASY));
        need += w.iter().zip(shown).filter(|(_, on)| *on).map(|(w, _)| w).sum::<f32>();
        if c.perms {
            need += PERMS_COL_W;
        }
        if c.kind && search {
            need += f32::from(self.type_col_w(cx));
        }
        self.auto_cols.give_slack(w, shown, need - pane);
    }

    /// The Name column's width when it has one (a divider was dragged: the columns stand from the left, the room left over is at the
    /// right end, as in Explorer); `None` while it takes what the other columns leave. In a pane too narrow for it the names give way
    /// before a column is hidden; the width that was set comes back with the room.
    fn name_fixed(&self, cx: &App) -> Option<f32> {
        self.name_wanted(cx).map(|w| auto_cols::name_given(w, self.name_room(cx)))
    }

    /// The width the Name column was given by a drag, whatever the pane has room for.
    fn name_wanted(&self, cx: &App) -> Option<f32> {
        self.name_live.or_else(|| {
            let w = cx.global::<crate::settings::Settings>().columns.name_width;
            (w > 0).then_some(f32::from(w))
        })
    }

    /// The room the Name column can have beside the columns that show (0 before the first layout).
    fn name_room(&self, cx: &App) -> f32 {
        let pane = f32::from(self.content_width);
        if pane <= 0. { 0. } else { (pane - 24. - self.gutter() - self.cols_used(cx)).max(1.) }
    }

    /// The width the Name column has now (what it is given, or what the other columns leave it).
    fn name_now(&self, cx: &App) -> f32 {
        self.name_fixed(cx).unwrap_or_else(|| 180. + self.spare_width(cx))
    }

    /// The Details columns that are turned on and make sense here (git inside a repository, sync with cloud files, location in
    /// search), whether or not they fit the pane.
    fn wanted_cols(&self, cx: &App) -> Cols {
        let c = &cx.global::<crate::settings::Settings>().columns;
        const PINNED: u32 = 0x80000;
        let cloud = c.sync && self.location().path().is_some() && {
            match self.cloud_cache.get() {
                Some((g, any)) if g == self.entries_gen => any,
                _ => {
                    let any = self.entries.iter().any(|e| e.is_cloud_placeholder() || e.attrs & PINNED != 0);
                    self.cloud_cache.set(Some((self.entries_gen, any)));
                    any
                }
            }
        };
        // the mockups' rule for a narrow pane: Type goes at 560 px and less, Modified at 400 px and less (a half-width pane of a
        // 1280 px window shows Name, Size and Modified; Type comes back from about 1400 px)
        let pane = f32::from(self.content_width);
        let repo = self.git.is_some() && !self.is_search();
        Cols {
            modified: c.modified && (pane > 400. || pane <= 0.),
            created: c.created && !self.is_search(),
            kind: c.kind && (pane > 560. || pane <= 0.),
            size: c.size,
            // (the tag column only where an item has a tag, as the Git column only inside a repository)
            tags: c.tags && !self.is_search() && self.auto_cols.tags_any,
            git: c.git && self.git.is_some(),
            sync: cloud,
            commit: [c.git_message && repo, c.git_author && repo, c.git_date && repo, c.git_hash && repo],
            // (only where the entries carry Unix permissions: Linux paths and SFTP hosts)
            perms: c.permissions && self.entries.first().is_some_and(|e| e.mode != 0),
        }
    }

    /// Which Details columns show: of the wanted ones as many as fit the pane in priority order. The name column gives way down to
    /// 150 px first, also when it was dragged to a width.
    fn visible_cols(&self, cx: &App) -> Cols {
        let c = self.wanted_cols(cx);
        let w = self.col_widths(cx);
        // the property columns the user added are placed first: the fixed columns share what is left
        // (the Name column keeps at least 150 px: with the mockups' tight widths Name, Size, Modified and Type share a half-width pane)
        let mut free =
            f32::from(self.content_width) - self.name_wanted(cx).map_or(150., |w| w.min(150.)) - 24. - self.gutter() - self.props_used_width(cx);
        let mut take = |want: bool, width: f32| -> bool {
            if want && width <= free {
                free -= width;
                true
            } else {
                false
            }
        };
        let size = take(c.size, w[3]);
        let modified = take(c.modified, w[0]);
        let kind = take(c.kind, f32::from(self.type_col_w(cx)));
        let git = take(c.git, w[5]);
        let tags = take(c.tags, w[4]);
        let sync = take(c.sync, w[6]);
        let created = take(c.created, w[1]);
        let message = take(c.commit[0], w[7]);
        let date = take(c.commit[2], w[9]);
        let author = take(c.commit[1], w[8]);
        let hash = take(c.commit[3], w[10]);
        let perms = take(c.perms, PERMS_COL_W);
        Cols { modified, created, kind, size, tags, git, sync, commit: [message, author, date, hash], perms }
    }

    /// Width the visible Details columns take, without the Name column.
    fn cols_used(&self, cx: &App) -> f32 {
        let vis = self.visible_cols(cx);
        let w = self.col_widths(cx);
        let mut used = 0.;
        for (on, width) in [(vis.modified, w[0]), (vis.created, w[1]), (vis.size, w[3]), (vis.tags, w[4]), (vis.git, w[5]), (vis.sync, w[6])] {
            if on {
                used += width;
            }
        }
        if vis.kind {
            used += f32::from(self.type_col_w(cx));
        }
        used += self.props_used_width(cx);
        if vis.perms {
            used += PERMS_COL_W;
        }
        for (i, on) in vis.commit.iter().enumerate() {
            if *on {
                used += w[7 + i];
            }
        }
        used
    }

    /// Width the visible Details columns leave unused.
    fn spare_width(&self, cx: &App) -> f32 {
        (f32::from(self.content_width) - self.name_fixed(cx).unwrap_or(180.) - 24. - self.gutter() - self.cols_used(cx)).max(0.)
    }

    fn render_header(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let w = self.col_widths(cx);
        let search = self.is_search();
        // The drag handle on a column's RIGHT edge sizes that column and moves the ones after it, as in Explorer (issue 135: "Dragging
        // will adjust the width of the left column, while moving the ones to the right together. Double-clicking will auto adjust the
        // left column width"). The Name column has one too (`NAME_COL`).
        // (inside the column, with the line at its edge: the part of a handle that reached into the next column lay under that
        // column's header, which takes the press)
        let handle = |ix: usize, cx: &mut Context<Self>| {
            div()
                .id(("col-resize", ix))
                .absolute()
                .right_0()
                .top_0()
                .h_full()
                .w(px(8.))
                .flex()
                .justify_end()
                .cursor_col_resize()
                .child(div().w(px(1.)).h_full().when(p.header_rules, |d| d.bg(p.divider)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if ev.click_count >= 2 {
                            // a double click on the edge fits the column to its content (as Explorer does)
                            if ix == NAME_COL {
                                this.name_edge_double_click(window, cx);
                            } else {
                                this.reset_col_width(ix, cx);
                            }
                            return;
                        }
                        // from the first drag on, the Name column keeps its width and the columns stand from the left: a column that
                        // grows then pushes the ones after it instead of eating into the names
                        let name = this.name_now(cx).round();
                        if this.name_fixed(cx).is_none() {
                            this.name_live = Some(name);
                        }
                        let cur = if ix == NAME_COL { name } else { this.col_widths(cx)[ix] };
                        this.drag_room = (name, this.spare_width(cx));
                        this.col_drag = Some((ix, f32::from(ev.position.x), cur));
                    }),
                )
                .on_drag(ColumnResize, |_, _, _, cx| cx.new(|_| ColumnGhost))
        };
        let vis = self.visible_cols(cx);
        let (show_tags, show_git, show_sync) = (vis.tags, vis.git, vis.sync);
        // columns that don't sort: plain label + resize handle
        let plain = |id: &'static str, label: &'static str, width: f32| {
            h_flex()
                .id(id)
                .h_full()
                .px_2()
                .items_center()
                .w(px(width))
                .flex_shrink_0()
                .overflow_hidden()
                .text_color(p.text_secondary)
                .child(div().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().child(label))
                .relative()
        };
        let col = |id: &'static str, label: &'static str, key: SortKey, w: Option<Pixels>, right: bool, cx: &mut Context<Self>| {
            let active = self.sort.key == key && !self.props.sort_active();
            let arrow = if self.sort.dir == SortDir::Asc { L::ChevronUp } else { L::ChevronDown };
            let mut d = h_flex()
                .id(id)
                .h_full()
                .px_2()
                .gap_1()
                .items_center()
                .rounded(theme::RADIUS_SM)
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .text_color(if active { p.text_secondary } else { p.text_tertiary })
                .when(active, |d| d.font_weight(FontWeight::SEMIBOLD))
                .when(right, |d| d.justify_end())
                .overflow_hidden()
                .child(div().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().child(label))
                .when(active, |d| d.child(Icon::new(arrow).size(px(12.)).flex_shrink_0().text_color(p.text_tertiary)))
                .on_click(cx.listener(move |this, _, _, cx| this.set_sort(key, cx)));
            d = match w {
                Some(w) => d.w(w).flex_shrink_0(),
                None => d.flex_1().min_w(px(120.)),
            };
            d
        };
        // the theme's header: a filled, rounded strip (Canopy), a plain row ruled off under it (Stem) or, with `header_rules`, a ruled
        // bar the pane's full width (Index: filled, a line between the headings)
        let rules = p.header_rules;
        let filled = p.header_fill.a > 0. && !rules;
        h_flex()
            .h(px(p.header_h))
            .pl(px(if filled { 4. } else { 10. }))
            // (the filled strip runs the pane's full width, the mockups'; its columns keep clear of the scrollbar's gutter like the rows')
            .pr(px(if filled { 2. + self.gutter() } else { 10. + self.gutter() }))
            // (the mockups' strip: 10 px in from the pane's sides; its columns stay over the rows')
            .when(filled, |d| d.mx(px(10.)).mb(px(2.)).rounded(px(p.control_radius)).bg(p.header_fill))
            .overflow_hidden()
            .text_size(px(p.fs_xs))
            .when(!filled, |d| d.border_b_1().border_color(p.border))
            .when(rules && p.header_fill.a > 0., |d| d.bg(p.header_fill).font_weight(FontWeight::SEMIBOLD))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ColumnResize>, _, cx| {
                let Some((ix, sx, sw)) = this.col_drag else { return };
                let dx = f32::from(e.event.position.x) - sx;
                // no wider than the room left at the right end: a column that no longer fits is hidden, so widening one past it would
                // make the last one vanish under the pointer
                let (name0, spare0) = this.drag_room;
                if ix == NAME_COL {
                    // up to the room the other columns leave: past it they would be pushed out (Explorer scrolls sideways instead;
                    // this list has no sideways scrolling)
                    let most = this.name_room(cx);
                    this.name_live = Some((sw + dx).clamp(120., most.max(120.)).round());
                } else {
                    let mut w = this.col_widths(cx);
                    // into the room at the right end first, then the Name column gives way, down to 180 px
                    let most = (sw + spare0 + (name0 - 180.).max(0.)).clamp(sw.min(600.), 600.);
                    w[ix] = (sw + dx).clamp(70., most.max(70.)).round();
                    let past = (w[ix] - sw - spare0).max(0.);
                    this.name_live = Some((name0 - past).max(180.).min(name0).round());
                    this.col_live = Some(w);
                    this.col_dragged |= 1 << ix;
                }
                this.schedule_col_save(cx);
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<prop_cols::PropResize>, _, cx| this.props_drag_move(e, cx)))
            .on_mouse_down(MouseButton::Right, cx.listener(|this, ev: &MouseDownEvent, window, cx| this.show_header_menu(ev.position, window, cx)))
            // (the heading over the names, not over their icons: the mockups')
            .child(col("h-name", t!("Name"), SortKey::Name, self.name_fixed(cx).map(px), false, cx).pl(px(NAME_HEAD_PAD)).relative().child(handle(NAME_COL, cx)))
            .children(show_tags.then(|| self.sortx_header("h-tags", t!("File tag"), w[4], SortKey::Tag, p, cx).child(handle(4, cx))))
            .children(show_git.then(|| plain("h-git", t!("Git status"), w[5]).child(handle(5, cx))))
            .children(show_sync.then(|| self.sortx_header("h-sync", t!("Sync status"), w[6], SortKey::Sync, p, cx).child(handle(6, cx))))
            .children(vis.commit[0].then(|| plain("h-gmsg", t!("Last commit message"), w[7]).child(handle(7, cx))))
            .children(vis.commit[1].then(|| plain("h-gauth", t!("Commit author"), w[8]).child(handle(8, cx))))
            .children(vis.commit[2].then(|| plain("h-gdate", t!("Commit date"), w[9]).child(handle(9, cx))))
            .children(vis.commit[3].then(|| plain("h-ghash", t!("Commit hash"), w[10]).child(handle(10, cx))))
            .children(vis.perms.then(|| plain("h-perms", t!("Permissions"), PERMS_COL_W)))
            .children(vis.size.then(|| col("h-size", t!("Size"), SortKey::Size, Some(px(w[3])), true, cx).relative().child(handle(3, cx))))
            .children(vis.modified.then(|| {
                col("h-mod", t!("Modified"), SortKey::Modified, Some(px(w[0])), false, cx).when(vis.size, |d| d.pl(px(0.))).relative().child(handle(0, cx))
            }))
            .children(vis.created.then(|| {
                col("h-created", t!("Date created"), SortKey::Created, Some(px(w[1])), false, cx).relative().child(handle(1, cx))
            }))
            .children(vis.kind.then(|| {
                // (in results from several folders this column is the folder, and it sorts by it)
                let c = col("h-type", if search { t!("Location") } else { t!("Type") }, if search { SortKey::Path } else { SortKey::Type }, Some(self.type_col_w(cx)), false, cx).relative();
                if search { c } else { c.child(handle(2, cx)) }
            }))
            .children(self.props_header_cells(p, cx))
            // (the room left over, once the Name column has a width of its own)
            .when(self.name_fixed(cx).is_some(), |d| d.child(div().flex_1()))
    }

    fn store_col_width(c: &mut crate::settings::ColumnPrefs, ix: usize, width: u16) {
        match ix {
            0..=3 => c.widths[ix] = width,
            4..=6 => c.extra_widths[ix - 4] = width,
            _ => c.git_widths[(ix - 7).min(3)] = width,
        }
    }

    /// A double click on the Name column's right edge: a column that was given a width goes back to the automatic one (what the other
    /// columns leave it), as the others do; an automatic one is fitted to its names.
    fn name_edge_double_click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // (the settings, not `name_fixed`: the first press of the double click already holds the column still in `name_live`)
        if cx.global::<crate::settings::Settings>().columns.name_width == 0 {
            self.fit_name_col(window, cx);
            return;
        }
        self.col_drag = None;
        self.name_live = None;
        crate::settings::update(cx, |s| s.columns.name_width = 0);
        cx.notify();
    }

    /// As wide as the longest name shown (its icon and padding included), within the room there is; the other columns keep their
    /// widths.
    fn fit_name_col(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.col_drag = None;
        let style = window.text_style();
        let size = style.font_size.to_pixels(window.rem_size());
        // (the longest names by their letters: measuring every one of 100 000 would hold the frame)
        let mut names: Vec<&str> = self.visible.iter().filter_map(|&i| self.entries.get(i as usize)).map(|e| e.name.as_ref()).collect();
        names.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
        let widest = names
            .iter()
            .take(400)
            .map(|n| f32::from(window.text_system().layout_line(n, size, &[style.to_run(n.len())], None).width))
            .fold(0., f32::max);
        let checkbox = if cx.global::<crate::settings::Settings>().show_checkboxes { 24. } else { 0. };
        // icon 16 + gap 8 + the cell's padding 16, and a little air
        let want = (widest + 16. + 8. + 16. + checkbox + 12.).round();
        let most = self.name_now(cx) + self.spare_width(cx);
        let w = want.clamp(120., most.max(120.));
        self.name_live = None;
        crate::settings::update(cx, |s| s.columns.name_width = w as u16);
        cx.notify();
    }

    /// The column at `ix` gets its stock width again, which for most columns means "as wide as its content" (`auto_cols.rs`).
    fn reset_col_width(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.col_drag = None;
        self.col_live = None;
        self.col_dragged = 0;
        self.col_save_gen += 1;
        let d = crate::settings::ColumnPrefs::default();
        let stock = match ix {
            0..=3 => d.widths[ix],
            4..=6 => d.extra_widths[ix - 4],
            _ => d.git_widths[(ix - 7).min(3)],
        };
        crate::settings::update(cx, |s| Self::store_col_width(&mut s.columns, ix, stock));
        cx.notify();
    }

    /// Writes dragged column widths to Settings once the drag pauses (a save per move would
    /// rewrite settings.toml dozens of times a second).
    fn schedule_col_save(&mut self, cx: &mut Context<Self>) {
        self.col_save_gen += 1;
        let generation = self.col_save_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(400)).await;
            let _ = this.update(cx, |v, cx| {
                if v.col_save_gen != generation {
                    return;
                }
                if let Some(n) = v.name_live.take() {
                    v.col_drag = None;
                    crate::settings::update(cx, |s| s.columns.name_width = n.round().clamp(120., 4000.) as u16);
                }
                if let Some(w) = v.col_live.take() {
                    v.col_drag = None;
                    // only the columns that were dragged: the live widths of the others are measured ones, and storing them would
                    // end their being automatic
                    let dragged = std::mem::take(&mut v.col_dragged);
                    crate::settings::update(cx, |s| {
                        for ix in (0..w.len()).filter(|ix| dragged & (1 << ix) != 0) {
                            Self::store_col_width(&mut s.columns, ix, auto_cols::kept(ix, w[ix]));
                        }
                    });
                }
            });
        })
        .detach();
    }

    fn render_rows(&mut self, range: std::ops::Range<usize>, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = Palette::for_window(window).list_text();
        let search_mode = self.is_search();
        let prefs = cx.global::<crate::settings::Settings>();
        let show_ext = prefs.show_extensions;
        let secret_marks = prefs.secret_marks;
        let git_marks = prefs.git_marks;
        let system_icons = prefs.system_icons;
        let pack = chosen_pack(prefs);
        let any_cut = crate::cut_marks::any();
        let renamed = self.renamed.clone();
        let checkboxes = prefs.show_checkboxes;
        let hover_select = prefs.select_on_hover;
        // Settings > "Tint fresh changes": rows of what changed in the last ten minutes
        let fresh_on = prefs.fresh_tint;
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let mut any_fresh = false;
        // folders inside an archive have no size of their own to measure
        let measurable = !self.location().path().is_some_and(crate::archive_view::is_browsable_path);
        let folder_sizes = prefs.calculate_folder_sizes;
        let on_disk = prefs.folder_size_on_disk;
        let vis = self.visible_cols(cx);
        let show_date = vis.modified;
        let show_created = vis.created;
        let show_type = vis.kind;
        let show_size = vis.size;
        let type_w = self.type_col_w(cx);
        let cw = self.col_widths(cx);
        let name_w = self.name_fixed(cx);
        let grouped = self.grouped();
        let row_h = self.row_h();
        // Index: sizes and dates in the theme's monospace face
        let mono = p.mono_numbers && !p.font_mono.is_empty();
        let (col_tags, col_git, col_sync) = (vis.tags, vis.git, vis.sync);
        // columns for Windows properties: None (and nothing else below runs) when the user has added none
        let prop_ctx = self.props_row_ctx(cx);
        let mut shown: Option<(usize, usize)> = None;
        let mut out = Vec::with_capacity(range.len());
        for r in range {
            let vi = if grouped {
                match self.rows.get(r).cloned() {
                    Some(Row::Item(vi)) => vi,
                    Some(Row::Header(label, n)) => {
                        let folded = self.collapsed.contains(label.as_ref());
                        let key = label.to_string();
                        out.push(
                            h_flex()
                                .id(("grp", r))
                                .w_full()
                                .h(row_h)
                                .px_2()
                                .pt_2()
                                .gap_2()
                                .items_center()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_secondary)
                                .cursor_pointer()
                                .hover(|s| s.text_color(p.text))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&key, cx)))
                                .child(Icon::new(if folded { L::ChevronRight } else { L::ChevronDown }).size(px(12.)))
                                .child(crate::i18n::td(&label))
                                .child(div().text_color(p.text_tertiary).child(format!("{n}")))
                                .child(div().flex_1().h(px(1.)).bg(p.divider))
                                .into_any_element(),
                        );
                        continue;
                    }
                    None => break,
                }
            } else {
                r
            };
            let Some(&ei) = self.visible.get(vi) else { break };
            // a row an extension asked to keep painted: greyed, not clickable
            if !self.ghosts.is_empty() && self.ghosts.contains(&self.entries[ei as usize].name) {
                let g = &self.entries[ei as usize];
                let cat = icons::category(g);
                out.push(
                    h_flex()
                        .id(("ghost", vi))
                        .h(row_h)
                        .w_full()
                        .pl(px(9.))
                        .gap_2()
                        .items_center()
                        .opacity(0.4)
                        .text_size(px(p.fs))
                        .text_color(p.text_secondary)
                        .child(crate::logos::item(&g.name, g.is_dir(), cat, 16., &p, cx))
                        .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(g.name.to_string()))
                        .into_any_element(),
                );
                continue;
            }
            let prop_cells = match &prop_ctx {
                Some(c) => {
                    shown = Some(shown.map_or((vi, vi), |(a, b)| (a.min(vi), b.max(vi))));
                    self.props_cells(c, ei, &p)
                }
                None => Vec::new(),
            };
            // Folder sizes: every visible one with Settings → "Calculate folder sizes", otherwise
            // only those clicked ("Boyutu hesapla"); measured in the background.
            let dir_path = (show_size && measurable && self.entries[ei as usize].is_dir()).then(|| self.path_of(ei)).flatten();
            let dir_size: Option<String> = dir_path.clone().and_then(|p| {
                if folder_sizes {
                    Some(self.folder_size(p, cx).text(on_disk))
                } else {
                    self.folder_sizes.get(&p).map(|s| s.text(on_disk))
                }
            });
            let calc_link = dir_path.filter(|_| dir_size.is_none());
            // (a folder on a server: its size only when asked for, whatever the setting says)
            let server_dir = (show_size && self.on_server() && self.entries[ei as usize].is_dir() && !self.entries[ei as usize].is_symlink()).then(|| self.remote_of(ei)).flatten();
            let server_size = server_dir.map(|d| {
                let s = self.remote_sizes.get(&d);
                let text = s.map_or_else(|| t!("Measure").to_string(), |s| s.text());
                let tip: Option<String> = match s.map(|s| &s.state) {
                    Some(crate::remote_sizes::State::Running(_)) => Some(t!("Stop measuring").to_string()),
                    Some(crate::remote_sizes::State::Failed(e)) => Some(e.clone()),
                    Some(crate::remote_sizes::State::Done(_)) => None,
                    None => Some(t!("Calculate size").to_string()),
                };
                (d, text, tip)
            });
            // a folder whose size is not measured shows how many items it holds ("24 items", the mockups'); a click still measures it
            let child_count = calc_link.clone().and_then(|d| self.child_count(d, cx));
            let e = &self.entries[ei as usize];
            let selected = self.selected.contains(&ei);
            // (the rows next to it that are selected too: the pill joins them)
            let sel_above = selected && vi > 0 && self.visible.get(vi - 1).is_some_and(|e| self.selected.contains(e));
            let sel_below = selected && self.visible.get(vi + 1).is_some_and(|e| self.selected.contains(e));
            let is_cursor = self.cursor == Some(vi);
            // (a selected row's text wears the selection's colour: Index's solid accent; the stripe is every second row's)
            let striped = !selected && p.stripe.a > 0. && vi % 2 == 1;
            // (in the pane without the focus the selection is neutral and keeps the body text)
            let inactive = self.pane_inactive;
            let p = if selected && !inactive { p.on_row_selection() } else { p };
            let cat = icons::category(e);
            // (on a solid selection the icon wears the text's colour, as the mockup's Index: a kind colour on the accent is mud)
            let sel_on = selected && !inactive;
            let kind_c = p.mark_on_row(sel_on, theme::kind_color(cat, p.dark));
            let dim = e.is_hidden() || e.is_cloud_placeholder();
            let name: SharedString = crate::rtl::display_text(&row_name(e, show_ext, renamed.as_ref())).into();
            // (display only: an extension may show another text; everything that acts on the file reads the entry itself)
            let name = if crate::ext::has_name_hook() { self.path_of(ei).map_or(name.clone(), |p| crate::ext::display_name(&p, name)) } else { name };
            // (Windows' icons only when asked for: the line icons are the default look)
            let packed = pack.as_ref().and_then(|pk| self.images.update(cx, |c, cx| c.pack_icon(pk, e, 32, tint_bytes(kind_c), cx)));
            let shell_icon = packed.or_else(|| {
                system_icons
                    .then(|| self.parent_of(ei).map(|d| d.to_path_buf()))
                    .flatten()
                    .and_then(|d| self.images.update(cx, |c, cx| c.icon(&d, e, cx)))
            });
            let shell_icon = shell_icon.or_else(|| crate::logos::picture(self.parent_of(ei).map(|d| d.to_path_buf()).as_deref(), e, 16., p.text, &self.images, cx));
            // (display only: an extension's picture instead of the icon)
            let shell_icon = if crate::ext::has_icon_hook() { self.path_of(ei).and_then(|p| crate::ext::icon_override(&p)).or(shell_icon) } else { shell_icon };
            // (display only: an extension may tint, overlay or replace the line icon; one flag per row while none is registered)
            let icon_style = if crate::ext::has_icon_style() {
                self.path_of(ei).and_then(|path| {
                    let is_dir = self.entries[ei as usize].is_dir();
                    let info = crate::ext::IconInfo { is_dir, kind: crate::ext::FileKind::of_name(&self.entries[ei as usize].name, is_dir), color: kind_c, picture: shell_icon.is_some() };
                    crate::ext::icon_style(&path, &info)
                })
            } else {
                None
            };
            let shell_icon = match icon_style.as_ref().and_then(|s| s.replace.clone()) {
                Some(im) => Some(im),
                None => shell_icon,
            };
            let icon_c = icon_style.as_ref().and_then(|s| s.tint).unwrap_or(kind_c);
            let icon_overlay = icon_style.as_ref().and_then(|s| s.overlay.clone());
            let with_overlay = move |el: AnyElement| -> AnyElement {
                match &icon_overlay {
                    Some(path) => div().relative().size(px(16.)).flex_shrink_0().child(el).child(svg().absolute().top_0().left_0().size(px(16.)).path(path.clone()).text_color(icon_c)).into_any_element(),
                    None => el,
                }
            };
            // an extension's mark after the name (one flag per row while none is registered)
            let row_ext: Vec<AnyElement> = if crate::ext::has_row_hook() {
                self.path_of(ei).map(|path| crate::ext::row_decoration(&crate::ext::RowInfo { path, is_dir: self.entries[ei as usize].is_dir(), selected })).unwrap_or_default()
            } else {
                Vec::new()
            };
            // where the row is drawn, for an extension that places an effect on it (nothing while none is registered)
            let row_probe = if crate::ext::active() {
                self.path_of(ei).map(|path| {
                    let nm = self.entries[ei as usize].name.to_string();
                    crate::ext::probe(crate::ext::Spot::Row(path, crate::ext::FileKind::of_name(&nm, self.entries[ei as usize].is_dir()), nm))
                })
            } else {
                None
            };
            // cut and waiting for a paste: greyed, with a small "cut" mark after the name
            let is_cut = any_cut && self.is_cut(ei);
            let overlay = self.overlay_of(ei, px(16.), cx);
            let e = &self.entries[ei as usize];
            let git_state = self.git.as_ref().and_then(|g| leaf_sys::git::state_for_child(g, self.parent_of(ei)?, &e.name));
            let git_cell = col_git.then(|| {
                let (label, color) = match git_state {
                    Some(st) => (git_label(st), p.mark_on_row(sel_on, git_style(st).1)),
                    None => ("", p.text_secondary),
                };
                div().w(px(cw[5])).flex_shrink_0().px_2().text_color(color).whitespace_nowrap().overflow_hidden().text_ellipsis().child(label)
            });
            let git_badge = (!col_git && git_marks).then_some(()).and(self.git.as_ref()).and_then(|g| {
                let dir = self.parent_of(ei)?;
                let st = leaf_sys::git::state_for_child(g, dir, &e.name)?;
                let (letter, color) = git_style(st);
                let color = p.mark_on_row(sel_on, color);
                Some(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .rounded(px(3.))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(letter),
                )
            });
            // commit columns: only for the current folder's own children
            let commit = vis
                .commit
                .iter()
                .any(|&b| b)
                .then_some(self.git_commits.as_ref())
                .flatten()
                .filter(|_| self.parent_of(ei) == self.location().path())
                .and_then(|m| m.get(&*e.name));
            let commit_cells: Vec<AnyElement> = (0..4)
                .filter(|&i| vis.commit[i])
                .map(|i| {
                    let text: String = match (i, commit) {
                        (_, None) => String::new(),
                        (0, Some(c)) => c.message.clone(),
                        (1, Some(c)) => c.author.clone(),
                        (2, Some(c)) => format::datetime(c.time_ms),
                        (_, Some(c)) => c.sha.clone(),
                    };
                    div()
                        .w(px(cw[7 + i]))
                        .flex_shrink_0()
                        .px_2()
                        .text_color(p.text_secondary)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(text)
                        .into_any_element()
                })
                .collect();
            let perms_cell = vis.perms.then(|| {
                let text = if e.mode == 0 {
                    String::new()
                } else {
                    // (a server's user ids mean nothing in this PC's user list: its number is shown, not a local name)
                    let owner = if e.uid == u32::MAX {
                        String::new()
                    } else if matches!(self.location(), Location::Remote(_)) {
                        format!("  {}", e.uid)
                    } else {
                        format!("  {}", leaf_sys::fileinfo::user_label(e.uid))
                    };
                    format!("{}{owner}", leaf_sys::perms::Mode::new(u32::from(e.mode)).symbolic())
                };
                div().w(px(PERMS_COL_W)).flex_shrink_0().px_2().text_color(p.text_secondary).whitespace_nowrap().overflow_hidden().text_ellipsis().child(text)
            });
            let tag_cell = col_tags.then(|| {
                let store = &cx.global::<crate::tags::Tags>().0;
                let ids: Vec<u32> = self.path_of(ei).map(|path| store.tags_of(&path).to_vec()).unwrap_or_default();
                let mut cell = h_flex().w(px(cw[4])).flex_shrink_0().px_2().gap_1().items_center().overflow_hidden().text_color(p.text_secondary);
                for (i, id) in ids.iter().enumerate() {
                    if let Some(d) = store.def(*id) {
                        cell = cell.child(div().size(px(p.tag_dot)).flex_shrink_0().rounded_full().bg(crate::tags::color(d.color)));
                        if i == 0 {
                            cell = cell.child(div().whitespace_nowrap().overflow_hidden().text_ellipsis().child(crate::i18n::td(&d.name)));
                        }
                    }
                }
                cell
            });
            let tag_dots = (!col_tags).then_some(()).and(self.path_of(ei)).and_then(|path| {
                let store = &cx.global::<crate::tags::Tags>().0;
                let ids = store.tags_of(&path);
                (!ids.is_empty()).then(|| {
                    let mut row = h_flex().gap_0p5().flex_shrink_0();
                    for id in ids {
                        if let Some(d) = store.def(*id) {
                            row = row.child(div().size(px(p.tag_dot)).rounded_full().bg(crate::tags::color(d.color)));
                        }
                    }
                    row
                })
            });
            // OneDrive & co. (Files' sync status): online-only = cloud, always kept here = check
            let sync_cell = col_sync.then(|| {
                const PINNED: u32 = 0x80000;
                let (icon, color, label) = if e.is_cloud_placeholder() {
                    (Some(L::Cloud), p.accent, t!("Online-only"))
                } else if e.attrs & PINNED != 0 {
                    (Some(L::CircleCheck), gpui_kit::rgb(0x2EA043).into(), t!("Always keep on this device"))
                } else {
                    (Some(L::CircleCheck), p.text_tertiary, t!("Available on this device"))
                };
                h_flex()
                    .w(px(cw[6]))
                    .flex_shrink_0()
                    .px_2()
                    .gap_1()
                    .items_center()
                    .overflow_hidden()
                    .text_color(p.text_secondary)
                    .children(icon.map(|ic| Icon::new(ic).size(px(14.)).text_color(color)))
                    .child(div().whitespace_nowrap().overflow_hidden().text_ellipsis().child(label))
            });
            let cloud_badge = if col_sync { None } else {
                const PINNED: u32 = 0x80000;
                let (icon, color, tip) = if e.is_cloud_placeholder() {
                    (Some(L::Cloud), p.accent, t!("Online-only"))
                } else if e.attrs & PINNED != 0 {
                    (Some(L::CircleCheck), gpui_kit::rgb(0x2EA043).into(), t!("Always keep on this device"))
                } else {
                    (None, p.text, "")
                };
                icon.map(|ic| {
                    div()
                        .id(("cloud", vi))
                        .flex_shrink_0()
                        .px_1()
                        .child(Icon::new(ic).size(px(14.)).text_color(color))
                        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip).build(w, cx))
                })
            };
            // a folder shared with a friend's leaf
            let share_badge = e.is_dir().then(|| self.path_of(ei)).flatten().filter(|d| crate::share_ui::is_shared(d, cx)).map(|_| {
                div()
                    .id(("shared", vi))
                    .flex_shrink_0()
                    .px_1()
                    .child(Icon::new(L::Users).size(px(14.)).text_color(p.accent))
                    .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Shared with a friend")).build(w, cx))
            });
            let rename_input = self.renaming.as_ref().filter(|(i, _)| *i == ei).map(|(_, inp)| inp.clone());
            let name_el: AnyElement = match rename_input {
                // the mockups' box: the name column's width, 6 px shorter than the row, the field's colour, an accent edge and a soft
                // accent ring
                Some(inp) => div()
                    .capture_key_down({
                        let input = inp.clone();
                        cx.listener(move |_, ev: &KeyDownEvent, _, cx| crate::rtl::handle_key_down(&input, ev, cx))
                    })
                    .flex_grow(1.)
                    .flex_shrink(1.)
                    .w_full()
                    .min_w_0()
                    // (the ring is a 3 px border round the box, not a shadow: a shadow lies under the whole box and showed through the
                    // translucent field as a lighter fill with square corners)
                    .h(row_h)
                    .mx(px(-3.))
                    .rounded(px(p.control_radius + 1.))
                    .border(px(3.))
                    .border_color(p.accent.opacity(0.2))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .size_full()
                            .px(px(6.))
                            .flex()
                            .items_center()
                            .rounded(px(p.control_radius - 2.))
                            .bg(p.field_bg)
                            .border_1()
                            .border_color(p.accent)
                            .child(gpui_kit::component::input::Input::new(&inp).appearance(false).small().px_0()),
                    )
                    .into_any_element(),
                None => div()
                    .min_w_0()
                    .flex_shrink(1.)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .when(p.name_weight != 400., |d| d.font_weight(FontWeight(p.name_weight)))
                    .when(dim && !is_cut, |d| d.opacity(0.6))
                    // (a cut row: half strength, the mockups'; at High the text stays whole and turns tertiary and italic)
                    .when(is_cut, |d| if p.name_weight > 400. { d.italic().text_color(p.text_tertiary) } else { d.opacity(0.5) })
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, _, _| this.name_hit = true))
                    .child(name)
                    .into_any_element(),
            };
            let cut_mark = is_cut.then(|| {
                h_flex()
                    .flex_shrink_0()
                    .gap(px(3.))
                    .items_center()
                    .text_size(px(p.fs_xs))
                    .text_color(p.text_tertiary)
                    .child(Icon::new(L::Scissors).size(px(12.)))
                    .child(t!("cut"))
            });
            let size_cell = show_size.then(|| {
                let cell = div().w(px(cw[3])).flex_shrink_0().px_2().flex().justify_end().whitespace_nowrap().overflow_hidden();
                if let Some((dir, text, tip)) = server_size {
                    let link = div().id(("server-size", vi)).text_size(px(p.fs_small)).text_color(p.text_secondary).overflow_hidden().text_ellipsis().child(text);
                    return cell.child(match tip {
                        // (measured: nothing more to click)
                        None => link,
                        Some(tip) => link
                            .cursor_pointer()
                            .hover(|s| s.text_color(p.accent).underline())
                            .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.click_remote_size(dir.clone(), cx);
                                }),
                            ),
                    });
                }
                match calc_link {
                    // "Boyutu hesapla": measures just this folder (doesn't select the row)
                    Some(dir) => cell.child(
                        div()
                            .id(("calc-size", vi))
                            .text_size(px(p.fs_small))
                            .text_color(if child_count.is_some() { p.text_secondary } else { p.text_tertiary })
                            .cursor_pointer()
                            .hover(|s| s.text_color(p.accent).underline())
                            .overflow_hidden()
                            .text_ellipsis()
                            .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Calculate size")).build(w, cx))
                            .child(match child_count {
                                Some(Some(n)) => crate::i18n::items(n as usize),
                                Some(None) => String::new(),
                                None => t!("Measure").to_string(),
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.folder_size(dir.clone(), cx);
                                    cx.notify();
                                }),
                            ),
                    ),
                    None => {
                        let text = if !e.is_dir() { format::size(e.size) } else { dir_size.clone().unwrap_or_default() };
                        cell.text_size(px(p.fs_small)).text_color(p.text_secondary).when(mono, |d| d.font_family(p.font_mono)).child(text)
                    }
                }
            });
            let cmp = self.compare_look(ei);
            let cmp_color = cmp.and_then(|l| l.color_ix()).map(|i| p.compare[i]);
            let cmp_mark = cmp.and_then(|l| l.glyph()).zip(cmp_color).map(|(g, c)| div().flex_shrink_0().px_1().text_size(px(p.fs_xs)).font_weight(FontWeight::SEMIBOLD).text_color(c).child(g));
            let marks = crate::agent_marks::row(cx, vi, self.parent_of(ei), &self.entries[ei as usize], git_state, &p);
            let fresh = fresh_on.then(|| fresh_step(now_ms - self.entries[ei as usize].modified_ms)).flatten();
            any_fresh |= fresh.is_some();
            let row = h_flex()
                .id(("row", vi))
                .group("rowgrp")
                .h(row_h)
                .w_full()
                // (the icon 9 px in from the row's left end, the mockups')
                .pl(px(1.))
                .pr(px(4.))
                .rounded(px(p.row_radius))
                .items_center()
                .text_size(px(p.fs))
                .relative()
                .when(striped, |d| d.bg(p.stripe))
                .when(!selected && cmp_color.is_none() && fresh.is_some(), |d| d.bg(p.fresh_tint.opacity(fresh.unwrap_or(0.))))
                .when(!selected && cmp_color.is_some(), |d| d.bg(cmp_color.unwrap_or(p.stripe).opacity(0.14)))
                .when(cmp.is_some_and(|l| l.is_same()), |d| d.opacity(0.55))
                .when(selected && !inactive, |d| d.bg(p.row_selection).text_color(p.text).child(theme::selection_pill_joined(&p, sel_above, sel_below)))
                .when(selected && inactive, |d| d.bg(p.selection_inactive))
                .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
                // LEAF_MOCKUP_DEMO: the row the mockup shows under the pointer
                .when(!selected && crate::mockup_demo::on() && &*e.name == crate::mockup_demo::HOVERED, |d| d.bg(p.hover))
                // the focused item of a multiple selection, else the theme's outline of a selected row (Canopy's), else none
                .map(|d| match (selected, is_cursor && self.selected.len() > 1) {
                    (true, _) if inactive => if p.selection_inactive_border.a > 0. { d.border_1().border_color(p.selection_inactive_border) } else { d },
                    (true, true) => d.border_1().border_color(p.cursor),
                    (true, false) if p.selection_border.a > 0. => d.border_1().border_color(p.selection_border),
                    _ => d,
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| this.on_row_mouse_down(vi, ev, window, cx)),
                )
                .on_mouse_up(MouseButton::Left, cx.listener(move |this, ev: &MouseUpEvent, _, cx| this.on_row_mouse_up(vi, ev, cx)))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| this.on_row_right_down(vi, window, cx)),
                )
                .when_some(self.path_of(ei), |d, path| file_drop_target(d, path, e.is_dir(), &p))
                .when_some(self.remote_drop_target(ei), |d, to| remote_drop_row(d, to, cx.entity().downgrade(), &p))
                .when_some(self.drag_out_value(ei, cx), drag_out_row)
                .when_some(self.remote_drag_value(ei, cx), |d, val| d.on_drag(val, |d: &crate::remote::RemoteDrag, _, _, cx| cx.new(|_| RemoteChip(d.clone()))))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        if this.painted_rows != this.rows_stamp() {
                            return;
                        }
                        let Some(&ei) = this.visible.get(vi) else { return };
                        if this.entries[ei as usize].is_dir() {
                            if let Some(p) = this.path_of(ei) {
                                cx.emit(FolderEvent::OpenInNewTab(Location::Path(p)));
                            } else if let Some(v) = this.remote_of(ei) {
                                cx.emit(FolderEvent::OpenInNewTab(Location::Remote(v)));
                            }
                        }
                    }),
                )
                .children(marks.stripe)
                .child(
                    h_flex()
                        .map(|d| match name_w {
                            Some(w) => d.w(px(w)).flex_shrink_0(),
                            None => d.flex_1().min_w(px(120.)),
                        })
                        .px_2()
                        // (the mockups' icon column is 20 px and 8 px of air: the name starts 28 px after the icon)
                        .gap(px(10.))
                        .items_center()
                        .overflow_hidden()
                        // Settings → "Show checkboxes when selecting items"
                        .when(checkboxes, |d| {
                            d.child(
                                div()
                                    .id(("chk", vi))
                                    .size(px(16.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .border_1()
                                    .when(selected, |d| d.bg(p.accent).border_color(p.accent))
                                    .when(!selected, |d| d.border_color(p.text_tertiary).invisible().group_hover("rowgrp", |s| s.visible()))
                                    .when(selected, |d| d.child(Icon::new(L::Check).size(px(11.)).text_color(p.accent_text)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            if this.painted_rows != this.rows_stamp() {
                                                return;
                                            }
                                            let Some(&ei) = this.visible.get(vi) else { return };
                                            if !this.selected.remove(&ei) {
                                                this.selected.insert(ei);
                                            }
                                            this.cursor = Some(vi);
                                            this.anchor = Some(vi);
                                            cx.notify();
                                        }),
                                    ),
                            )
                        })
                        .child(link_marked(
                            with_overlay(match &shell_icon {
                                Some(im) => img(im.clone()).size(px(16.)).flex_shrink_0().when(is_cut, |d| d.opacity(0.5)).into_any_element(),
                                // a folder's outline gets a light fill of its colour (the mockups': 26 %), laid under the line
                                None if cat == Category::Folder => {
                                    let c = icon_c;
                                    div()
                                        .relative()
                                        .size(px(16.))
                                        .flex_shrink_0()
                                        .when(is_cut, |d| d.opacity(0.5))
                                        .child(div().absolute().left(px(1.5)).top(px(3.)).w(px(13.)).h(px(10.)).rounded(px(2.)).bg(c.opacity(0.26)))
                                        .child(Icon::new(icons::icon_for(cat)).size(px(16.)).text_color(c))
                                        .into_any_element()
                                }
                                None => Icon::new(icons::icon_for(cat))
                                    .size(px(16.))
                                    .flex_shrink_0()
                                    .text_color(icon_c)
                                    .when(is_cut, |d| d.opacity(0.5))
                                    .into_any_element(),
                            }),
                            px(16.),
                            e.link,
                            overlay,
                        ))
                        .child(name_el)
                        // encrypted: an archive member that needs a password, or an EFS file
                        .children((e.attrs & rf_core::attrs::ENCRYPTED != 0).then(|| Icon::new(L::Lock).size(px(12.)).flex_shrink_0().text_color(p.text_secondary)))
                        .children(secret_marks.then(|| secret_lock(e, &p)).flatten())
                        .children(tag_dots)
                        .children(cut_mark)
                        .children(cmp_mark)
                        .children(self.agent_dot(ei, &p, cx))
                        .children(marks.weight)
                        .children(marks.tokens)
                        .children(git_badge)
                        .children(row_ext)
                        .child(div().flex_1())
                        .children(share_badge)
                        .children(cloud_badge),
                )
                .children(row_probe)
                .children(tag_cell)
                .children(git_cell)
                .children(sync_cell)
                .children(commit_cells)
                .children(perms_cell)
                // (Size comes right after the name, then the dates and the type: the mockups' order)
                .children(size_cell)
                .children(show_date.then(|| {
                    div()
                        .w(px(cw[0]))
                        .flex_shrink_0()
                        .px_2()
                        // (after the right-aligned sizes the mockups' 8 px of air, not the two cells' padding)
                        .when(show_size, |d| d.pl(px(0.)))
                        .text_size(px(p.fs_small))
                        .text_color(p.text_secondary)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .when(mono, |d| d.font_family(p.font_mono))
                        .child(format::datetime(e.modified_ms))
                }))
                .children(show_created.then(|| {
                    div()
                        .w(px(cw[1]))
                        .flex_shrink_0()
                        .px_2()
                        .text_size(px(p.fs_small))
                        .text_color(p.text_secondary)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .when(mono, |d| d.font_family(p.font_mono))
                        .child(format::datetime(e.created_ms))
                }))
                .when(show_type, |row| row.child(
                    div()
                        .w(type_w)
                        .flex_shrink_0()
                        .px_2()
                        .text_size(px(p.fs_small))
                        .text_color(p.text_tertiary)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(if search_mode {
                            match (self.location(), self.remote_parents.get(ei as usize)) {
                                (Location::RemoteSearch { root, .. }, Some(dir)) => crate::remote_search::shown_folder(root, dir),
                                _ => match self.path_of(ei).and_then(|p| self.hit_lines.get(&p)) {
                                    Some((n, text)) => format!("{n}: {text}"),
                                    None => self.parent_of(ei).map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(),
                                },
                            }
                        } else {
                            icons::type_label(e)
                        }),
                ))
                .children(prop_cells)
                .when(name_w.is_some(), |row| row.child(div().flex_1()))
                // Settings → "Select files and folders on hover"
                .when(hover_select, |row| row.on_hover(cx.listener(move |this, on: &bool, _, cx| this.hover_row(vi, *on, cx))));
            out.push(row.into_any_element());
        }
        // one repaint a minute while a tinted row is on screen, so the tint fades on its own (no timer per row)
        if any_fresh && self._fresh_tick.is_none() {
            self._fresh_tick = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(60)).await;
                let _ = this.update(cx, |v, cx| {
                    v._fresh_tick = None;
                    cx.notify();
                });
            }));
        }
        self.props_after_rows(shown, prop_ctx.is_some(), cx);
        out
    }

    /// A server's folder that would not open has its own page, with what can be done about it (`server_error`).
    fn server_error_page(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // (an archive on a share that asks for its password is not the server's fault; a name check, no disk access here)
        let in_archive = self.location().path().is_some_and(crate::archive_view::is_browsable_path_by_name);
        let found = self.error.clone().filter(|_| !in_archive).and_then(|e| crate::server_error::server_of(self.location()).map(|s| (e, s)));
        let Some((error, server)) = found else {
            self.server_error = None;
            return None;
        };
        let of = (self.location().clone(), error);
        if self.server_error.as_ref().is_none_or(|v| v.read(cx).of != of) {
            let v = cx.new(|cx| crate::server_error::ServerError::new(of, server, cx));
            cx.subscribe(&v, |this, _, ev: &crate::server_error::ErrorEvent, cx| match ev {
                crate::server_error::ErrorEvent::Retry => this.refresh(cx),
                crate::server_error::ErrorEvent::Go(loc) => this.navigate(loc.clone(), cx),
            })
            .detach();
            self.server_error = Some(v);
        }
        self.server_error.clone().map(|v| div().flex_1().size_full().min_h_0().child(v).into_any_element())
    }

    fn render_details(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let count = self.visible.len();
        // Details and Grid get a scrollbar over the list (Columns has one list per column).
        let mut list_body = false;
        let body: AnyElement = if let Some(page) = self.server_error_page(cx) {
            page
        } else if let Some(msg) = self.error.as_deref().and_then(crate::remote::retry_message) {
            // a server that cannot be reached or refused the login: said quietly, with a way to try again
            let msg = msg.to_string();
            empty_state(p, L::CloudOff, msg, "")
                .child(
                    div()
                        .id("remote-retry")
                        .mt_2()
                        .px_3()
                        .py_1()
                        .rounded(theme::RADIUS_SM)
                        .border_1()
                        .border_color(p.divider)
                        .text_sm()
                        .text_color(p.text_secondary)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .child(t!("Retry"))
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .into_any_element()
        } else if let Some(err) = &self.error {
            let state = empty_state(p, L::TriangleAlert, crate::i18n::td(err), t!("Couldn't open folder"));
            // "access denied" on a local folder: it can be listed as administrator (after the click, and the prompt)
            let denied_here = *err == leaf_sys::ListError::AccessDenied.to_string() && crate::admin::available();
            match self.location().path().map(|d| d.to_path_buf()).filter(|_| denied_here) {
                Some(dir) => state
                    .child(
                        div()
                            .id("admin-list")
                            .mt_2()
                            .px_3()
                            .py_1()
                            .rounded(theme::RADIUS_SM)
                            .border_1()
                            .border_color(p.divider)
                            .text_sm()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .child(t!("Retry as administrator"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                crate::admin::list_here(&dir);
                                this.refresh(cx);
                            })),
                    )
                    .into_any_element(),
                None => state.into_any_element(),
            }
        } else if count == 0 && self.loading && self.load_started.elapsed() >= SLOW_LOAD {
            match self.location() {
                // (a server that does not answer takes its time to give up: say who is waited for, and let the user stop it)
                Location::Remote(v) if !v.host().is_empty() => {
                    let text = format!("{} {}\u{2026}", t!("Waiting for"), v.host());
                    let cancel = self.cancel.clone();
                    empty_state(p, L::LoaderCircle, text, "")
                        .child(
                            div()
                                .id("server-load-cancel")
                                .mt_2()
                                .px_3()
                                .py_1()
                                .rounded(theme::RADIUS_SM)
                                .border_1()
                                .border_color(p.divider)
                                .text_sm()
                                .text_color(p.text_secondary)
                                .cursor_pointer()
                                .hover(|s| s.bg(p.hover))
                                .child(t!("Cancel"))
                                // (the listing ends with "Connecting was cancelled" by itself)
                                .on_click(move |_, _, _| cancel.store(true, Ordering::Relaxed)),
                        )
                        .into_any_element()
                }
                _ => {
                    let text = self.search_stage.map_or_else(|| t!("Loading…").to_string(), |s| s.text().to_string());
                    empty_state(p, L::LoaderCircle, text, "").into_any_element()
                }
            }
        } else if count == 0 && !self.loading {
            // (a search that found nothing is no empty folder)
            let msg = if self.filter.query.is_empty() && !matches!(self.location(), Location::Search { .. } | Location::RemoteSearch { .. }) { t!("This folder is empty") } else { t!("No matching items") };
            empty_state(p, L::FolderOpen, msg.to_string(), "").into_any_element()
        } else if self.shown_mode() == ViewMode::Columns {
            self.render_columns(p, cx)
        } else if self.view_mode == ViewMode::Grid {
            let avail = self.content_width - px(2. * GRID_PAD_X);
            let cols = (((avail + GRID_GAP) / (self.grid_tile_w() + GRID_GAP)).floor() as usize).max(1);
            self.grid_cols = cols;
            let rows = if self.grid_grouped() { self.grid_units_now().0.len() } else { count.div_ceil(cols) };
            list_body = true;
            uniform_list("grid", rows, cx.processor(|this, range, window, cx| this.render_grid_rows(range, window, cx)))
                .track_scroll(&self.scroll)
                .flex_1()
                .py_2()
                .px(px(GRID_PAD_X))
                .into_any_element()
        } else {
            let n_rows = if self.grouped() { self.rows.len() } else { count };
            list_body = true;
            uniform_list("rows", n_rows, cx.processor(|this, range, window, cx| this.render_rows(range, window, cx)))
                .track_scroll(&self.scroll)
                .flex_1()
                .py_1()
                // (the mockups' rows: 8 px in from the pane's edge)
                .pl(px(9.))
                .pr(px(6. + self.gutter()))
                .into_any_element()
        };
        let this = cx.entity();
        let width_probe = canvas(
            move |bounds, window, cx| {
                let changed = this.update(cx, |v, cx| {
                    let changed = v.content_width != bounds.size.width;
                    if changed {
                        v.content_width = bounds.size.width;
                        cx.notify();
                    }
                    changed
                });
                // Width-dependent layout (columns, grid) was built with the old width: redraw.
                if changed {
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let header = (self.shown_mode() == ViewMode::Details).then(|| self.render_header(p, cx));
        v_flex()
            .size_full()
            .relative()
            .child(width_probe)
            .children(header)
            .child(
                div()
                    .id("rows-bg")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            // Settings → "Double-click an empty area to go up": when both clicks were made on the empty area of
                            // this listing (a double click that opened this folder does not also leave it)
                            let double = ev.click_count == 2 && completes_double(this.first_click.as_ref(), this.load_serial, None);
                            this.first_click = (ev.click_count == 1).then(|| FirstClick { load: this.load_serial, name: None });
                            if double && cx.global::<crate::settings::Settings>().double_click_up {
                                this.up(cx);
                                return;
                            }
                            if !(ev.modifiers.control || ev.modifiers.shift) && !this.selected.is_empty() {
                                this.selected.clear();
                                cx.notify();
                            }
                            this.begin_marquee(ev);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            this.selected.clear();
                            cx.notify();
                            this.show_context_menu(true, window, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                        if ev.pressed_button.is_some() || this.marquee.is_some() || this.drag_origin.is_some() {
                            crate::platform::drag_log(format_args!(
                                "list move {:?} pressed {:?} band {} row press {}",
                                ev.position,
                                ev.pressed_button,
                                this.marquee.is_some(),
                                this.drag_origin.is_some()
                            ));
                        }
                        if this.marquee.is_some() {
                            if left_still_held(ev) {
                                this.update_marquee(ev.position, cx);
                            } else {
                                this.marquee = None;
                                cx.notify();
                            }
                            return;
                        }
                        this.on_drag_motion(ev, window, cx)
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseUpEvent, _, cx| {
                            this.drag_origin = None;
                            if this.marquee.take().is_some() {
                                cx.notify();
                            }
                        }),
                    )
                    // let go outside the list (over the sidebar, the other pane, outside the window): the band and the press end
                    // there too, now that a move without the button no longer ends them off Windows (`left_still_held`)
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseUpEvent, _, cx| {
                            this.drag_origin = None;
                            if this.marquee.take().is_some() {
                                cx.notify();
                            }
                        }),
                    )
                    .relative()
                    .children(self.render_marquee(p))
                    // Ctrl and the wheel change the size of the items, as in Explorer (issue 62: "make sure that the mouse wheel can
                    // adjust the size as it is done in windows explorer"); heard before the list, which would scroll instead
                    .child({
                        let me = cx.entity().downgrade();
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, _| {
                                let me = me.clone();
                                window.on_mouse_event(move |ev: &ScrollEvent, phase, _, cx| {
                                    if phase != DispatchPhase::Capture || !ev.modifiers.control || !bounds.contains(&ev.position) {
                                        return;
                                    }
                                    let dy = match ev.delta {
                                        ScrollDelta::Lines(p) => p.y * ZOOM_STEP,
                                        ScrollDelta::Pixels(p) => f32::from(p.y),
                                    };
                                    let _ = me.update(cx, |v, cx| {
                                        v.zoom_acc += dy;
                                        while v.zoom_acc >= ZOOM_STEP {
                                            v.zoom_acc -= ZOOM_STEP;
                                            v.zoom(1, cx);
                                        }
                                        while v.zoom_acc <= -ZOOM_STEP {
                                            v.zoom_acc += ZOOM_STEP;
                                            v.zoom(-1, cx);
                                        }
                                    });
                                    cx.stop_propagation();
                                });
                            },
                        )
                        .absolute()
                        .size_full()
                    })
                    // (the tiles move under a still pointer: the hovered tile is found again by the next move, `grid_hover`)
                    .on_scroll(cx.listener(|this, _: &ScrollEvent, _, cx| {
                        if this.grid_hover.take().is_some() {
                            cx.notify();
                        }
                    }))
                    .on_hover(cx.listener(|this, on: &bool, _, cx| {
                        if !*on && this.grid_hover.take().is_some() {
                            cx.notify();
                        }
                    }))
                    .on_drag_move::<ExternalPaths>(cx.listener(|this, ev: &DragMoveEvent<ExternalPaths>, _, cx| {
                        // (only while the pointer is over the list: every listener hears every move, and the tree's or a tab's
                        // own effect must not be overwritten by the list's)
                        if ev.bounds.contains(&ev.event.position)
                            && let Some(dir) = this.current_dir()
                        {
                            show_drop_effect(ev.drag(cx).paths(), &dir, cx);
                        }
                    }))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        if let Some(dir) = this.current_dir() {
                            // a web address dragged from a browser: downloaded into this folder, the file selected when it is there
                            if let Some(url) = crate::downloads::dropped_link(paths.paths()) {
                                let after = this.select_arrived(dir.clone(), cx);
                                crate::downloads::start(cx, url, dir, Some(after));
                                return;
                            }
                            crate::workspace::drop_files(paths, dir, cx);
                        } else if let Some(dir) = this.remote_writable_dir() {
                            // files of this PC dropped on a folder on a server: uploaded
                            let after = crate::remote::refresh_when_done(cx.entity().downgrade());
                            upload_dropped(paths.paths().to_vec(), dir, after, cx);
                        }
                    }))
                    // items dragged from a folder on a server: downloaded into this local folder; onto a folder on a server,
                    // moved within the same server, copied from another one
                    .on_drag_move::<crate::remote::RemoteDrag>(cx.listener(|this, ev: &DragMoveEvent<crate::remote::RemoteDrag>, window, cx| {
                        if ev.bounds.contains(&ev.event.position) {
                            let to = this.download_dir().map(|d| leaf_vfs::LocalFs::address(&d)).or_else(|| this.remote_writable_dir());
                            let moves = to.is_some_and(|dir| drag_moves(&ev.drag(cx).0, &dir, window.modifiers(), cx.global::<crate::settings::Settings>()));
                            say_drag(ev.event.position, moves);
                        }
                    }))
                    .on_drop(cx.listener(|this, d: &crate::remote::RemoteDrag, window, cx| {
                        if let Some(dir) = this.download_dir() {
                            if download_dropped_moves(d, &dir, window.modifiers(), cx) {
                                return;
                            }
                            let after = this.select_arrived(dir.clone(), cx);
                            crate::remote::download(cx, d.0.clone(), dir, Some(after));
                        } else if let Some(dir) = this.remote_writable_dir() {
                            if already_there(&d.0, &dir, window.modifiers()) {
                                return;
                            }
                            let mv = drag_moves(&d.0, &dir, window.modifiers(), cx.global::<crate::settings::Settings>());
                            let after = crate::remote::refresh_when_done(cx.entity().downgrade());
                            crate::remote::transfer(cx, d.0.clone(), dir, mv, Some(after));
                        }
                    }))
                    .child(body)
                    .children(self.ghost_strip(p, cx))
                    .children(self.reread_error.as_deref().map(|e| {
                        div().w_full().flex_shrink_0().px(px(16.)).py_1().border_t_1().border_color(p.divider).text_size(px(p.fs_small)).text_color(p.warning).child(format!("{} {}", t!("Couldn't open folder"), crate::i18n::td(e)))
                    }))
                    // last child: painted over the list, so its clicks and drags come first. Shown
                    // while scrolling and fading out after, like File Explorer's on Windows 11,
                    // so it doesn't sit over the right-aligned Size column; always, when Windows is
                    // told to keep scrollbars shown (issue 86)
                    .when(list_body && cx.global::<crate::settings::Settings>().show_scrollbar, |d| {
                        d.child(Scrollbar::vertical(&self.scroll).id("list-scrollbar").mode(scrollbar_mode()))
                    }),
            )
            .into_any_element()
    }
}

/// Columns for a row of equal cards: as many as fit at `min` width, but enough that none is
/// wider than `max` (all columns share the width evenly).
pub(crate) fn tile_cols(avail: f32, min: f32, max: f32, gap: f32) -> u16 {
    let fit = ((avail + gap) / (min + gap)).floor().max(1.);
    let need = ((avail + gap) / (max + gap)).ceil().max(1.);
    need.min(fit) as u16
}

#[cfg(test)]
mod tile_tests {
    use super::{grid_hover_step, tile_cols};

    #[test]
    fn a_sliced_tile_stays_lit_whichever_order_its_slices_are_told_in() {
        // the pointer moves from the tile's first slice to its second: told "on" before "off", or "off" before "on"
        let one = grid_hover_step(None, 3, true);
        assert_eq!(grid_hover_step(grid_hover_step(one, 3, true), 3, false), Some((3, 1)));
        assert_eq!(grid_hover_step(grid_hover_step(one, 3, false), 3, true), Some((3, 1)));
        // onto another tile: the old one's late "off" does not put the new one out
        assert_eq!(grid_hover_step(grid_hover_step(one, 4, true), 3, false), Some((4, 1)));
        // off its last slice: nothing lit
        assert_eq!(grid_hover_step(one, 3, false), None);
    }

    #[test]
    fn cards_stay_between_min_and_max_and_equal() {
        for avail in [300f32, 600., 893., 1000., 1400., 2000.] {
            for (min, max) in [(140f32, 220f32), (240., 340.)] {
                let n = tile_cols(avail, min, max, 12.) as f32;
                let w = (avail - 12. * (n - 1.)) / n;
                assert!(w <= max + 0.01 || n == 1., "{avail}: {n} cols of {w}");
                assert!(w >= min - 0.01 || n == 1., "{avail}: {n} cols of {w}");
            }
        }
        assert_eq!(tile_cols(100., 140., 220., 12.), 1); // narrow: one column
    }

    /// Grouping by year / month puts the newest first; a key the entry can't give (tag, folder)
    /// comes from the caller, and without it everything is one group.
    #[test]
    fn calendar_and_extra_groups() {
        use super::{GroupBy, Row, compute_view};
        use chrono::TimeZone;
        use rf_core::{Entry, EntryKind, entry::Filter, sort::SortSpec};
        let at = |y: i32, m: u32, d: u32| chrono::Local.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap().timestamp_millis();
        let entries = vec![
            Entry::new("eski.txt", EntryKind::File, 1, at(2024, 3, 5), 0, 0),
            Entry::new("yeni.txt", EntryKind::File, 1, at(2026, 11, 11), 0, 0),
            Entry::new("ekim.txt", EntryKind::File, 1, at(2026, 10, 2), 0, 0),
        ];
        let headers = |g: GroupBy, extra: super::Extra| -> Vec<(String, usize)> {
            compute_view(&entries, &Filter::default(), SortSpec::default(), g, extra)
                .rows
                .iter()
                .filter_map(|r| match r {
                    Row::Header(l, n) => Some((l.to_string(), *n)),
                    Row::Item(_) => None,
                })
                .collect()
        };
        assert_eq!(headers(GroupBy::Year, None), vec![("2026".to_string(), 2), ("2024".to_string(), 1)]);
        let months = headers(GroupBy::Month, None);
        assert_eq!(months.len(), 3);
        assert!(months[0].0.ends_with("2026") && months[1].0.ends_with("2026") && months[2].0.ends_with("2024"), "{months:?}");
        assert_ne!(months[0].0, months[1].0);
        assert_eq!(headers(GroupBy::Day, None).len(), 3);
        // the first entry has a tag, the others none
        let tag = |i: u32| if i == 0 { (0, "Red".to_string()) } else { (u32::MAX, "No tag".to_string()) };
        assert_eq!(headers(GroupBy::Tag, Some(&tag)), vec![("Red".to_string(), 1), ("No tag".to_string(), 2)]);
        assert_eq!(headers(GroupBy::Tag, None).len(), 1);
        // every group has an index of its own, kept in folder layouts
        for (i, (g, _)) in GroupBy::ALL.iter().enumerate() {
            assert_eq!((g.index() as usize, GroupBy::from_index(i as u8)), (i, *g));
        }
        assert_eq!(GroupBy::from_index(200), GroupBy::None);
    }

    /// Filtering the cached sort order gives exactly what sorting the filtered entries gives.
    #[test]
    fn filtering_the_sorted_order_matches_a_full_sort() {
        use super::{GroupBy, compute_view, view_from_sorted};
        use rf_core::{Entry, EntryKind, entry::Filter, sort::{SortKey, SortSpec}};
        let names = ["Rapor 10.pdf", "rapor 2.pdf", "Çizim.png", "notlar.txt", ".gizli", "Proje", "ışık.svg", "RAPOR eski.docx", "a", "b10", "b9"];
        let entries: Vec<Entry> = names
            .iter()
            .enumerate()
            .map(|(i, n)| Entry::new(n, if *n == "Proje" { EntryKind::Dir } else { EntryKind::File }, (i as u64 * 37) % 11, i as i64, 0, 0))
            .collect();
        for key in [SortKey::Name, SortKey::Size, SortKey::Modified] {
            let sort = SortSpec { key, ..Default::default() };
            let base = compute_view(&entries, &Filter::default(), sort, GroupBy::None, None);
            for q in ["", "rapor", "R", "ı", "zzz"] {
                for dot_hidden in [false, true] {
                    let f = Filter { query: q.into(), dot_hidden, ..Default::default() };
                    let full = compute_view(&entries, &f, sort, GroupBy::None, None);
                    let fast = view_from_sorted(&entries, base.sorted.clone(), &f, sort, GroupBy::None, None);
                    assert_eq!(full.visible, fast.visible, "{key:?} {q:?}");
                }
            }
        }
    }
}

/// Files' "Git status" column text.
fn git_label(s: leaf_sys::git::FileState) -> &'static str {
    use leaf_sys::git::FileState::*;
    match s {
        Modified => t!("Modified"),
        Added => t!("Added"),
        Deleted => t!("Deleted"),
        Renamed => t!("Renamed"),
        Untracked => t!("Untracked"),
        Ignored => t!("Ignored"),
        Conflicted => t!("Conflict"),
    }
}

/// The small letter itself: after a name in the lists, in a corner of a tile.
fn git_letter(letter: &'static str, color: Hsla, p: &Palette) -> Div {
    div().flex_shrink_0().px_1().text_size(px(p.fs_xs)).font_weight(FontWeight::SEMIBOLD).text_color(color).child(letter)
}

fn git_style(s: leaf_sys::git::FileState) -> (&'static str, Hsla) {
    use leaf_sys::git::FileState::*;
    let c = |x: u32| -> Hsla { rgb(x).into() };
    match s {
        Modified => ("M", c(0xFF9F0A)),
        Added => ("A", c(0x30D158)),
        Deleted => ("D", c(0xFF453A)),
        Renamed => ("R", c(0x0A84FF)),
        Untracked => ("?", c(0x8E8E93)),
        Ignored => ("I", c(0x636366)),
        Conflicted => ("U", c(0xFF453A)),
    }
}

/// File name as displayed (extension hidden when the setting says so).
fn shown_name(e: &Entry, show_ext: bool) -> String {
    if show_ext || e.is_dir() || e.ext.is_empty() {
        e.shown().to_string()
    } else {
        e.name[..e.stem_len()].to_string()
    }
}

/// A folder's watcher could not be started: said in the log, on the thread that tried (never the interface's: this asks the disk).
/// A place that is no folder has nothing to watch and nothing to warn about, it is shown with its error. One way to get there is
/// an argument another program started us with that is no path at all (in a user's log: "Exportación rápida: C:\Users\User\"),
/// which is shown here once Explorer has handed it back (see `run`).
fn watch_failed(path: &std::path::Path, e: &impl std::fmt::Display) {
    if path.is_dir() {
        log::warn!("watch {path:?}: {e}");
    } else {
        log::debug!("watch {path:?}: not a folder ({e})");
    }
}

/// A name as a row shows it, for a name that is not an entry's yet (the new name of a rename under way): the whole name, or
/// without its extension when extensions are hidden and it is a file with one.
fn shown_new_name(name: &str, is_dir: bool, show_ext: bool) -> String {
    if show_ext || is_dir {
        return name.to_string();
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => name[..dot].to_string(),
        _ => name.to_string(),
    }
}

/// The name a row shows: the entry's own, or the name it is getting while its rename is under way (`FolderView::renamed`).
/// The lock after the name of a file the secret guard flags by its name (leaf_dev::secrets).
/// The icon pack the user chose (none while "Icons from the system" is on or when the pack cannot be loaded).
fn chosen_pack(prefs: &crate::settings::Settings) -> Option<Arc<crate::icon_pack::Loaded>> {
    (!prefs.system_icons && !prefs.icon_pack.is_empty()).then(|| crate::icon_pack::get(&prefs.icon_pack)).flatten()
}

/// A kind colour as the bytes a tinted pack icon is painted with.
fn tint_bytes(c: Hsla) -> [u8; 3] {
    let c: gpui_kit::Rgba = c.into();
    [(c.r * 255.).round() as u8, (c.g * 255.).round() as u8, (c.b * 255.).round() as u8]
}

fn secret_lock(e: &Entry, p: &Palette) -> Option<Icon> {
    (e.kind == rf_core::EntryKind::File && leaf_dev::secrets::looks_secret(&e.name).is_some()).then(|| Icon::new(L::Lock).size(px(12.)).flex_shrink_0().text_color(p.secret_mark))
}

fn row_name(e: &Entry, show_ext: bool, renamed: Option<&(Arc<str>, Arc<str>)>) -> String {
    match renamed {
        Some((old, new)) if *e.name == **old => shown_new_name(new, e.is_dir(), show_ext),
        _ => shown_name(e, show_ext),
    }
}

const COL_W: Pixels = px(250.);

/// A read-only column (ancestor or next folder) in the columns view.
fn static_column(
    id: ElementId,
    dir: PathBuf,
    list: Option<Arc<Vec<Entry>>>,
    highlight: Option<String>,
    scroll: Option<UniformListScrollHandle>,
    p: &Palette,
    view: Entity<FolderView>,
) -> impl IntoElement {
    let body: AnyElement = match list {
        None => div().p_3().text_xs().text_color(p.text_tertiary).child(t!("Loading…")).into_any_element(),
        Some(list) if list.is_empty() => div().p_3().text_xs().text_color(p.text_tertiary).child(t!("Empty")).into_any_element(),
        Some(list) => {
            let n = list.len();
            let pal = *p;
            uniform_list(id.clone(), n, move |range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|i| {
                        let e = &list[i];
                        let on = highlight.as_deref() == Some(&*e.name);
                        let cat = icons::category(e);
                        let target = dir.join(&*e.name);
                        let drop_path = target.clone();
                        let is_dir = e.is_dir();
                        let view = view.clone();
                        let menu = {
                            let (view, dir, name) = (view.clone(), dir.clone(), e.name.to_string());
                            move |ev: &MouseDownEvent, window: &mut Window, cx: &mut App| {
                                cx.stop_propagation();
                                view.update(cx, |v, cx| v.menu_in_column(dir.clone(), name.clone(), ev.position, window, cx));
                            }
                        };
                        let row = h_flex()
                            .id(("scol", i))
                            .w_full()
                            .h(theme::list_px(28.))
                            .px_2()
                            .gap_2()
                            .items_center()
                            .rounded(theme::RADIUS_SM)
                            .text_sm()
                            .when(on, |d| d.bg(pal.hover).font_weight(FontWeight::MEDIUM))
                            .when(!on, |d| d.hover(|s| s.bg(pal.hover)).text_color(pal.text_secondary))
                            .child(crate::logos::item(&e.name, is_dir, cat, 16., &pal, cx))
                            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(crate::rtl::display_text(&e.name)))
                            .when(is_dir, |d| d.child(Icon::new(L::ChevronRight).size(px(12.)).text_color(pal.text_tertiary)))
                            // the press is the row's: the list's background under the columns took it as a click on nothing and
                            // cleared the selection, which took this column away before the button came up, and the click was lost
                            // (issue 57: "If I click on one of the folders in the second column, it disappears")
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, menu)
                            .on_click({
                                let (dir, name) = (dir.clone(), e.name.to_string());
                                move |ev: &ClickEvent, _, cx| {
                                    if is_dir {
                                        view.update(cx, |v, cx| v.navigate(Location::Path(target.clone()), cx));
                                    } else if ev.click_count() >= 2 {
                                        let picking = view.update(cx, |v, cx| {
                                            v.static_pick += 1;
                                            if v.picking {
                                                cx.emit(FolderEvent::Pick(vec![target.clone()]));
                                            }
                                            v.picking
                                        });
                                        if !picking {
                                            open_in_background(target.clone(), cx);
                                        }
                                    } else {
                                        // one click selects the file, as in the list's own column (issue 118: it opened it)
                                        view.update(cx, |v, cx| v.pick_in_column(dir.clone(), name.clone(), cx));
                                    }
                                }
                            });
                        file_drop_target(row, drop_path, is_dir, &pal).into_any_element()
                    })
                    .collect::<Vec<_>>()
            })
            .when_some(scroll, |l, h| l.track_scroll(&h))
            .size_full()
            .p_1()
            .into_any_element()
        }
    };
    div()
        .w(COL_W)
        .flex_shrink_0()
        .h_full()
        .border_r_1()
        .border_color(p.divider)
        // a press on the column's empty space is not the list's: the list's background took it as a click on nothing, cleared the
        // selection, and the column of the selected folder went away under the pointer (issue 140)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(body)
}

/// The air between two cards, across and down (the mockups' 8 px).
const GRID_GAP: Pixels = px(8.);
/// The Name heading's left padding: it stands over the names (the row's icon, 16 px, and its 10 px of air in), not over the icons.
const NAME_HEAD_PAD: f32 = 32.;
/// Grid sizes (Ctrl+= / Ctrl+-): tile width, row height, thumbnail pixels.
/// (Tiles are the mockups' cards: an 8 px frame round a 4:3 picture, the name and a size line under it: the row is the picture's height
/// and 56 px.)
const GRID_SIZES: [(f32, f32, u32); 5] = [(84., 107., 96), (104., 122., 128), (136., 146., 160), (180., 179., 224), (240., 224., 320)];
const DEFAULT_GRID_SIZE: u8 = 2;
/// The grid's padding left and right of the cards (the mockups' 12 px).
const GRID_PAD_X: f32 = 12.;
/// Details row heights for the "Size" slider (30 = the classic one; 22 = as tight as File Explorer's compact rows, asked for on Threads).
const ROW_SIZES: [f32; 5] = [22., 30., 36., 44., 52.];
const DEFAULT_ROW_SIZE: u8 = 1;

/// The size a zoom of `delta` steps gives from `size` (`None`: the layout has no sizes); `None` when nothing changes. Pure.
fn zoomed(size: Option<u8>, delta: i32) -> Option<u8> {
    let cur = size?;
    // (the grid and the details list have the same number of steps)
    let n = (i32::from(cur) + delta).clamp(0, GRID_SIZES.len() as i32 - 1) as u8;
    (n != cur).then_some(n)
}

#[cfg(test)]
mod zoom_tests {
    use super::{GRID_SIZES, ROW_SIZES, zoomed};

    #[test]
    fn zooming_steps_the_size_and_stops_at_both_ends() {
        assert_eq!(GRID_SIZES.len(), ROW_SIZES.len());
        assert_eq!(zoomed(Some(1), 1), Some(2));
        assert_eq!(zoomed(Some(1), -1), Some(0));
        assert_eq!(zoomed(Some(0), -1), None, "the smallest stays: no other view");
        assert_eq!(zoomed(Some(4), 1), None);
        assert_eq!(zoomed(None, 1), None, "Cards, List and Columns have no sizes");
    }
}

const SLOW_LOAD: std::time::Duration = std::time::Duration::from_millis(400);

fn empty_state(p: &Palette, icon: L, title: String, sub: &'static str) -> Div {
    v_flex()
        .flex_1()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .child(Icon::new(icon).size(px(40.)).text_color(p.text_tertiary))
        .child(div().text_color(p.text_secondary).child(title))
        .when(!sub.is_empty(), |d| d.child(div().text_xs().text_color(p.text_tertiary).child(sub)))
}

/// Inline rename: how far the edit box reaches left of the name (its border plus padding), so
/// the text inside starts exactly where the name was drawn.
const RENAME_INSET: f32 = 5.;

/// The empty strip between the rows of the details list and the list's right edge (the preview pane, the other pane, the window).
///
/// WHY (issue 25, with a picture of a selection box squeezed into the last pixels of the Size column): a drag that starts on a row
/// moves the row, so a rubber band can start only where there is no row, and the rows reached the edge: 6 px of the list's own
/// padding were all the room there was. Explorer has such a strip by accident (its columns do not fill the width); here the name
/// column takes what is free, so the strip is made on purpose. The rows, their hover and selection fill and the column headings all
/// end before it; the scrollbar, when shown, lies over its outer part.
///
/// HOW WIDE (the user, of a fixed 24 px: "bu 24px olayı büyük monitörlerde nasıl olacak peki?"): 3 % of the list's width, never
/// under 24 px and never over 56. A fixed strip is the same few millimetres on every screen, since these are the pixels Windows'
/// display scaling multiplies, but beside a list 1600 px wide it is a sliver, and that is where the name column has width to
/// spare. So a narrow list (a small window, two panes, the preview pane open) keeps the 24 px it can afford and a wide one gets
/// up to 56. Pure.
pub(crate) fn details_gutter(list_width: f32) -> f32 {
    (list_width * 0.03).clamp(24., 56.)
}

#[cfg(test)]
mod gutter_tests {
    use super::details_gutter;

    #[test]
    fn the_strip_grows_with_the_list_between_its_two_ends() {
        assert_eq!(details_gutter(0.), 24.);
        assert_eq!(details_gutter(740.), 24., "a 1300 px window with the sidebar and the preview pane");
        assert_eq!(details_gutter(800.), 24.);
        assert_eq!(details_gutter(1200.), 36.);
        assert_eq!(details_gutter(1600.), 48., "the list of the picture in issue 25 (a 2560 px window)");
        assert_eq!(details_gutter(1900.), 56.);
        assert_eq!(details_gutter(4000.), 56.);
    }

    #[test]
    fn it_never_shrinks_while_the_list_widens() {
        let mut last = 0.;
        for w in (0..4000).step_by(10) {
            let g = details_gutter(w as f32);
            assert!(g >= last, "{w}");
            last = g;
        }
    }
}

/// Whether `path` names a `.lnk` shortcut (by its name only).
fn is_lnk(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
}

pub(crate) fn open_in_background(path: PathBuf, cx: &mut App) {
    // (the name test first: it costs nothing, and `exists` on a place that has to wake up holds the UI thread)
    if !crate::remote::is_address_path(&path) && crate::nav_touch::may_hold_archive(&path) && !path.exists() && crate::archive_view::split(&path).is_some() {
        // an item inside an archive: extract just it (Status Center), open the real file
        crate::archive_view::open_items(cx, vec![path]);
        return;
    }
    // (a server's files are opened through `remote::open_file`; an address kept as a path is no file here)
    if crate::remote::is_address_path(&path) {
        return;
    }
    // (with the user's own program for the file's type when there is one: Settings > File types)
    crate::launch::run(path.display().to_string(), cx, move || leaf_sys::openrules::open(&path).map(|_| ()));
}

impl Render for FolderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.painted_rows = self.rows_stamp();
        if std::mem::take(&mut self.pending_rename) {
            // Create the editor now, but focus it on the next frame: a focus target that is not
            // part of the frame being drawn gets dropped by GPUI.
            self.begin_rename(window, cx);
            cx.on_next_frame(window, |this, window, cx| {
                if let Some((_, inp)) = this.renaming.clone() {
                    inp.update(cx, |s, cx| s.focus(window, cx));
                }
            });
        }
        let p = Palette::for_window(window);
        if self.shown_mode() == ViewMode::Details {
            self.refresh_auto_cols(window, cx);
        }
        self.show_column_menu(window, cx);
        // the Trash page is made anew on each visit (back and forward too): its listing is not to be an old one
        if !matches!(self.location(), Location::RecycleBin) {
            self.recycle = None;
        }
        let content = match self.location() {
            Location::Home => crate::home::render(self, &p, cx),
            Location::Settings => crate::settings_view::render(&p, window, cx, self.lens_owner, &self.settings_scroll, &mut self.settings_shown),
            Location::DiskUsage(root) => {
                let root = root.clone();
                let dv = match &self.disk_usage {
                    Some(dv) if dv.read(cx).root() == root => dv.clone(),
                    _ => {
                        let dv = cx.new(|cx| crate::disk_usage::DiskUsageView::new(root, cx));
                        cx.subscribe(&dv, |this, _, ev: &crate::disk_usage::DiskEvent, cx| match ev {
                            crate::disk_usage::DiskEvent::ShowInFolder(path) => {
                                if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                                    this.set_reselect(name.to_string_lossy().into_owned());
                                    this.navigate(Location::Path(parent.to_path_buf()), cx);
                                }
                            }
                            // (this tab stays on the analysis: the workspace opens the folder in a tab of its own)
                            crate::disk_usage::DiskEvent::OpenInNewTab(path) => cx.emit(FolderEvent::OpenInNewTab(Location::Path(path.clone()))),
                        })
                        .detach();
                        self.disk_usage = Some(dv.clone());
                        dv
                    }
                };
                div().size_full().child(dv).into_any_element()
            }
            Location::Duplicates(roots) => {
                let roots = roots.clone();
                let dv = match &self.dups {
                    Some(dv) if dv.read(cx).roots() == roots.as_slice() => dv.clone(),
                    _ => {
                        let dv = cx.new(|cx| crate::duplicates_view::DuplicatesView::new(roots, cx));
                        cx.subscribe(&dv, |this, _, ev: &crate::duplicates_view::DupEvent, cx| match ev {
                            crate::duplicates_view::DupEvent::Selected(path, size, ms) => {
                                this.dup_selected = path.as_ref().map(|p| {
                                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                    (p.clone(), Entry::new(&name, rf_core::EntryKind::File, *size, *ms, 0, 0))
                                });
                                cx.notify();
                            }
                            crate::duplicates_view::DupEvent::ShowInFolder(path) => {
                                if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                                    this.set_reselect(name.to_string_lossy().into_owned());
                                    this.navigate(Location::Path(parent.to_path_buf()), cx);
                                }
                            }
                        })
                        .detach();
                        // (its ticks are in the status line)
                        cx.observe(&dv, |_, _, cx| cx.notify()).detach();
                        self.dups = Some(dv.clone());
                        dv
                    }
                };
                div().size_full().child(dv).into_any_element()
            }
            Location::BuildJunk(root) => {
                let root = root.clone();
                let jv = match &self.junk {
                    Some(jv) if jv.read(cx).root() == root.as_path() => jv.clone(),
                    _ => {
                        let jv = cx.new(|cx| crate::junk_view::JunkView::new(root, cx));
                        cx.subscribe(&jv, |this, _, ev: &crate::junk_view::JunkEvent, cx| match ev {
                            crate::junk_view::JunkEvent::ShowInFolder(path) => {
                                if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                                    this.set_reselect(name.to_string_lossy().into_owned());
                                    this.navigate(Location::Path(parent.to_path_buf()), cx);
                                }
                            }
                        })
                        .detach();
                        cx.observe(&jv, |_, _, cx| cx.notify()).detach();
                        self.junk = Some(jv.clone());
                        jv
                    }
                };
                div().size_full().child(jv).into_any_element()
            }
            Location::Brain(dir) => {
                let dir = dir.clone();
                let bv = match &self.brain {
                    Some(bv) if bv.read(cx).dir() == dir.as_path() => bv.clone(),
                    _ => {
                        let bv = cx.new(|cx| crate::brain_view::BrainView::new(dir, window, cx));
                        cx.subscribe(&bv, |this, _, ev: &crate::brain_view::BrainEvent, cx| match ev {
                            crate::brain_view::BrainEvent::Selected(sel) => {
                                this.dup_selected = sel.as_ref().map(|(p, size, ms)| {
                                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                    (p.clone(), Entry::new(&name, rf_core::EntryKind::File, *size, *ms, 0, 0))
                                });
                                cx.notify();
                            }
                            crate::brain_view::BrainEvent::ShowInFolder(path) => {
                                if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                                    this.set_reselect(name.to_string_lossy().into_owned());
                                    this.navigate(Location::Path(parent.to_path_buf()), cx);
                                }
                            }
                        })
                        .detach();
                        cx.observe(&bv, |_, _, cx| cx.notify()).detach();
                        self.brain = Some(bv.clone());
                        bv
                    }
                };
                div().size_full().child(bv).into_any_element()
            }
            Location::Changes(dir) => {
                let dir = dir.clone();
                let cv = match &self.changes {
                    Some(cv) if cv.read(cx).dir() == dir.as_path() => cv.clone(),
                    _ => {
                        let tab = cx.entity().downgrade();
                        let cv = cx.new(|cx| crate::changes_view::ChangesView::new(dir, tab, cx));
                        cx.subscribe(&cv, |this, _, ev: &crate::changes_view::ChangesEvent, cx| match ev {
                            crate::changes_view::ChangesEvent::Selected(sel) => {
                                this.dup_selected = sel.as_ref().map(|(p, size, ms)| {
                                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                    (p.clone(), Entry::new(&name, rf_core::EntryKind::File, *size, *ms, 0, 0))
                                });
                                cx.notify();
                            }
                            crate::changes_view::ChangesEvent::ShowInFolder(path) => {
                                if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                                    this.set_reselect(name.to_string_lossy().into_owned());
                                    this.navigate(Location::Path(parent.to_path_buf()), cx);
                                }
                            }
                        })
                        .detach();
                        cx.observe(&cv, |_, _, cx| cx.notify()).detach();
                        self.changes = Some(cv.clone());
                        cv
                    }
                };
                div().size_full().child(cv).into_any_element()
            }
            Location::Downloads => {
                let dv = match &self.downloads {
                    Some(dv) => dv.clone(),
                    None => {
                        let tab = cx.entity().downgrade();
                        let dv = cx.new(|cx| crate::download_view::DownloadView::new(tab, cx));
                        cx.subscribe(&dv, |this, _, ev: &crate::download_view::DlEvent, cx| match ev {
                            crate::download_view::DlEvent::ShowInFolder(path) => {
                                if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                                    this.set_reselect(name.to_string_lossy().into_owned());
                                    this.navigate(Location::Path(parent.to_path_buf()), cx);
                                }
                            }
                            crate::download_view::DlEvent::OpenFolder(dir) => this.navigate(Location::Path(dir.clone()), cx),
                        })
                        .detach();
                        cx.observe(&dv, |_, _, cx| cx.notify()).detach();
                        self.downloads = Some(dv.clone());
                        dv
                    }
                };
                div().size_full().child(dv).into_any_element()
            }
            Location::Agents => {
                let av = match &self.agents {
                    Some(av) => av.clone(),
                    None => {
                        let av = cx.new(crate::agents_view::AgentsView::new);
                        cx.subscribe(&av, |this, _, ev: &crate::agents_view::AgentsEvent, cx| match ev {
                            crate::agents_view::AgentsEvent::OpenFolder(dir) => this.navigate(Location::Path(dir.clone()), cx),
                            crate::agents_view::AgentsEvent::Review(dir) => {
                                let (dir, tab) = (dir.clone(), cx.entity().downgrade());
                                cx.defer(move |cx| crate::review_view::show(dir, tab, cx));
                            }
                        })
                        .detach();
                        cx.observe(&av, |_, _, cx| cx.notify()).detach();
                        self.agents = Some(av.clone());
                        av
                    }
                };
                div().size_full().child(av).into_any_element()
            }
            Location::Servers => {
                let sv = match &self.servers {
                    Some(sv) => sv.clone(),
                    None => {
                        let sv = cx.new(|cx| crate::servers_page::ServersView::new(window, cx));
                        cx.subscribe(&sv, |this, _, ev: &crate::servers_page::ServersEvent, cx| match ev {
                            crate::servers_page::ServersEvent::Go(loc) => this.navigate(loc.clone(), cx),
                            crate::servers_page::ServersEvent::NewTab(loc) => cx.emit(FolderEvent::OpenInNewTab(loc.clone())),
                            crate::servers_page::ServersEvent::HostMenu(name) => cx.emit(FolderEvent::ServerMenu(name.clone())),
                            crate::servers_page::ServersEvent::BookmarkMenu(name, path) => cx.emit(FolderEvent::ServerBookmarkMenu(name.clone(), path.clone())),
                        })
                        .detach();
                        cx.observe(&sv, |_, _, cx| cx.notify()).detach();
                        self.servers = Some(sv.clone());
                        sv
                    }
                };
                div().size_full().child(sv).into_any_element()
            }
            Location::SyncJobs => {
                let sv = match &self.sync {
                    Some(sv) => sv.clone(),
                    None => {
                        let sv = cx.new(crate::sync_ui::SyncView::new);
                        cx.observe(&sv, |_, _, cx| cx.notify()).detach();
                        self.sync = Some(sv.clone());
                        sv
                    }
                };
                div().size_full().child(sv).into_any_element()
            }
            Location::Ext { ext, page, .. } => div().size_full().overflow_hidden().child(crate::ext::page_element(ext, page, window, cx)).into_any_element(),
            Location::RecycleBin => {
                let rv = match &self.recycle {
                    Some(rv) => rv.clone(),
                    None => {
                        let images = self.images.clone();
                        let rv = cx.new(|cx| crate::recycle_view::RecycleView::new(images, cx));
                        self.recycle = Some(rv.clone());
                        rv
                    }
                };
                // the list behind the page has no rows of its own: the keyboard goes on to the page
                if self.focus.is_focused(window) {
                    let page = rv.read(cx).keyboard();
                    window.focus(&page, cx);
                }
                div().size_full().child(rv).into_any_element()
            }
            _ => self.render_details(&p.list_text(), cx),
        };
        // the first-use tip of a page that belongs to a module (once per module, until dismissed)
        let content = crate::setup::with_tip(content, self.location(), &p, cx);
        div()
            .id("folder-view")
            .key_context(FOLDER_CTX)
            .track_focus(&self.focus)
            .size_full()
            // on the Settings page Tab walks its controls; elsewhere the window moves on to its next part
            .on_action(cx.listener(|this, _: &FocusNextPane, window, cx| if matches!(this.location(), Location::Settings) { window.focus_next(cx) } else { cx.propagate() }))
            .on_action(cx.listener(|this, _: &FocusPrevPane, window, cx| if matches!(this.location(), Location::Settings) { window.focus_prev(cx) } else { cx.propagate() }))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_cursor(this.row_step(), false, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_cursor(-this.row_step(), false, cx)))
            .on_action(cx.listener(|this, _: &ExtendNext, _, cx| this.move_cursor(this.row_step(), true, cx)))
            .on_action(cx.listener(|this, _: &ExtendPrev, _, cx| this.move_cursor(-this.row_step(), true, cx)))
            .on_action(cx.listener(|this, _: &SelectLeft, _, cx| match this.shown_mode() {
                ViewMode::Grid => this.move_cursor(-1, false, cx),
                ViewMode::Columns => this.up(cx),
                ViewMode::Details => {}
            }))
            .on_action(cx.listener(|this, _: &SelectRight, _, cx| match this.shown_mode() {
                ViewMode::Grid => this.move_cursor(1, false, cx),
                ViewMode::Columns => {
                    if let Some(ei) = this.cursor_entry().filter(|&ei| this.entries[ei as usize].is_dir()) {
                        this.open_entry(ei, cx);
                    }
                }
                ViewMode::Details => {}
            }))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.move_page(true, false, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.move_page(false, false, cx)))
            .on_action(cx.listener(|this, _: &SelectFirst, _, cx| this.move_cursor(isize::MIN / 2, false, cx)))
            .on_action(cx.listener(|this, _: &SelectLast, _, cx| this.move_cursor(isize::MAX / 2, false, cx)))
            .on_action(cx.listener(|this, _: &ExtendPageDown, _, cx| this.move_page(true, true, cx)))
            .on_action(cx.listener(|this, _: &ExtendPageUp, _, cx| this.move_page(false, true, cx)))
            .on_action(cx.listener(|this, _: &ExtendFirst, _, cx| this.move_cursor(isize::MIN / 2, true, cx)))
            .on_action(cx.listener(|this, _: &ExtendLast, _, cx| this.move_cursor(isize::MAX / 2, true, cx)))
            .on_action(cx.listener(|this, _: &ExtendLeft, _, cx| {
                if this.view_mode == ViewMode::Grid {
                    this.move_cursor(-1, true, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &ExtendRight, _, cx| {
                if this.view_mode == ViewMode::Grid {
                    this.move_cursor(1, true, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| {
                this.selected = this.visible.iter().copied().collect();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &InvertSelection, _, cx| {
                let next: HashSet<u32> = this.visible.iter().copied().filter(|i| !this.selected.contains(i)).collect();
                this.selected = next;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleSelection, _, cx| {
                if let Some(ei) = this.cursor.and_then(|c| this.visible.get(c)).copied() {
                    if !this.selected.remove(&ei) {
                        this.selected.insert(ei);
                    }
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &ClearSelection, window, cx| {
                if QUICK_LOOK_OPEN.load(Ordering::Relaxed) {
                    cx.emit(FolderEvent::QuickLook);
                    return;
                }
                if this.renaming.is_some() {
                    this.cancel_rename(window, cx);
                    return;
                }
                if this.picking {
                    cx.emit(FolderEvent::PickCancel);
                    return;
                }
                this.selected.clear();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
                if this.renaming.is_some() {
                    this.commit_rename(true, window, cx)
                } else {
                    this.open_selected(window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &OpenInNewWindow, _, cx| {
                // the selected folders (a handful at most), or this folder with none selected
                let dirs: Vec<PathBuf> = this.selection_with_kind().into_iter().filter(|(_, d)| *d).map(|(p, _)| p).take(8).collect();
                if dirs.is_empty() && this.selected.is_empty() {
                    cx.emit(FolderEvent::OpenInNewWindow(this.location().clone()));
                }
                for d in dirs {
                    cx.emit(FolderEvent::OpenInNewWindow(Location::Path(d)));
                }
            }))
            .on_action(cx.listener(|this, _: &Properties, _, cx| this.properties(cx)))
            .on_action(cx.listener(|this, _: &OpenWith, _, _| this.open_with()))
            .on_action(cx.listener(|this, _: &CopyItems, window, cx| {
                this.note_links_left_out(cx);
                this.copy_to_clipboard(leaf_sys::fileops::Transfer::Copy, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CutItems, window, cx| {
                this.note_links_left_out(cx);
                this.copy_to_clipboard(leaf_sys::fileops::Transfer::Move, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PasteItems, window, cx| this.paste(window, cx)))
            .on_action(cx.listener(|this, _: &PasteIntoSelected, window, cx| this.paste_into_selected(window, cx)))
            .on_action(cx.listener(|this, _: &PasteShortcut, window, cx| this.paste_shortcuts(window, cx)))
            .on_action(cx.listener(|this, _: &DuplicateItems, _, cx| {
                // (in the rename box the chord is AltGr+D on some keyboards, a letter: the box has it)
                if this.renaming.is_some() {
                    cx.propagate();
                } else {
                    this.duplicate_selected(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CopyToOtherPane, _, cx| this.to_other_pane(leaf_sys::fileops::Transfer::Copy, cx)))
            .on_action(cx.listener(|this, _: &MoveToOtherPane, _, cx| this.to_other_pane(leaf_sys::fileops::Transfer::Move, cx)))
            .on_action(cx.listener(|this, _: &DeleteItems, w, cx| {
                // (Ctrl+D or the like typed into the rename box must not delete the file being renamed)
                if this.renaming.is_some() {
                    cx.propagate();
                } else if !this.bin_delete(w, cx) {
                    this.delete_selected(false, w, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &DeletePermanently, w, cx| {
                // (Ctrl+D or the like typed into the rename box must not delete the file being renamed)
                if this.renaming.is_some() {
                    cx.propagate();
                } else if !this.bin_delete(w, cx) {
                    this.delete_selected(true, w, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &RenameItem, window, cx| this.rename_selection(window, cx)))
            .on_action(cx.listener(|this, _: &NewFolder, _, cx| this.create_new(true, cx)))
            .on_action(cx.listener(|this, _: &NewTextFile, _, cx| this.create_new(false, cx)))
            .on_action(cx.listener(|this, _: &CopyPath, _, cx| this.copy_path(cx)))
            .on_action(cx.listener(|this, _: &CopyAsContext, window, cx| this.copy_as_context(window, cx)))
            .on_action(cx.listener(|this, _: &crate::actions::ProtectFromAgents, window, cx| crate::agent_rules::change(this.selection_paths(), false, window, cx)))
            .on_action(cx.listener(|this, _: &crate::actions::AllowAgentsHere, window, cx| crate::agent_rules::change(this.selection_paths(), true, window, cx)))
            .on_action(cx.listener(|this, _: &crate::actions::ShowAgentRules, window, cx| {
                if let Some(d) = this.selection_paths().into_iter().next().or_else(|| this.current_dir()) {
                    crate::agent_rules::show_rules(d, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::actions::SendToDevice, _, cx| {
                if !this.not_on_a_server(cx) {
                    crate::nearby::send_selection(this.selection_paths(), cx)
                }
            }))
            .on_action(cx.listener(|this, _: &crate::actions::AddToBasket, window, cx| {
                if !this.not_on_a_server(cx) {
                    crate::basket::add(&this.selection_paths(), window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &crate::actions::RemoveFromBasket, window, cx| crate::basket::remove(&this.selection_paths(), window, cx)))
            .on_action(cx.listener(|this, _: &crate::actions::NewBasket, window, cx| {
                let items = this.selection_paths();
                if let Some(at) = items.first().cloned().or_else(|| this.current_dir()) {
                    crate::basket::new_named(rf_core::basket::project_of(&at), items, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::actions::CopyBasketAsContext, window, cx| {
                if let Some(at) = this.selection_paths().first().cloned().or_else(|| this.current_dir()) {
                    crate::basket::copy_as_context(&at, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::actions::CopyBasketAsMentions, _, cx| {
                if let Some(at) = this.selection_paths().first().cloned().or_else(|| this.current_dir()) {
                    crate::basket::copy_mentions(&at, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CopyPathQuoted, _, cx| this.copy_path_with(true, cx)))
            .on_action(cx.listener(|this, _: &CopyPathName, _, cx| this.copy_path_as(CopyPathKind::Name, cx)))
            .on_action(cx.listener(|this, _: &CopyPathFolder, _, cx| this.copy_path_as(CopyPathKind::Folder, cx)))
            .on_action(cx.listener(|this, _: &CopyPathSlashes, _, cx| this.copy_path_as(CopyPathKind::Slashes, cx)))
            .on_action(cx.listener(|this, _: &CopyPathRelative, _, cx| this.copy_path_as(CopyPathKind::Relative, cx)))
            .on_action(cx.listener(|this, _: &CopyPathAt, _, cx| this.copy_path_as(CopyPathKind::At, cx)))
            .on_action(cx.listener(|this, _: &CopyPathWsl, _, cx| this.copy_path_as(CopyPathKind::Wsl, cx)))
            .on_action(cx.listener(|this, _: &CopyPathUrl, _, cx| this.copy_path_as(CopyPathKind::Url, cx)))
            .on_action(cx.listener(|this, a: &crate::actions::RunCustomAction, window, cx| {
                crate::custom_actions::run_named(&a.name, &a.keys, this.selection_paths(), this.current_dir(), window, cx)
            }))
            .on_action(cx.listener(|this, _: &RotateRight, window, cx| this.rotate_selection(true, window, cx)))
            .on_action(cx.listener(|this, _: &RotateLeft, window, cx| this.rotate_selection(false, window, cx)))
            .on_action(cx.listener(|this, _: &ConvertToVideo, window, cx| {
                let mut sel = this.selection_paths();
                if sel.is_empty() {
                    sel.extend(this.current_dir());
                }
                crate::bluray_ui::convert(sel, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MountImage, window, cx| {
                if let [one] = this.selection_paths().as_slice()
                    && crate::bluray_ui::is_image(std::slice::from_ref(one))
                {
                    let me = cx.entity().downgrade();
                    crate::bluray_ui::mount(one.clone(), move |root, _, cx| {
                        let _ = me.update(cx, |v, cx| v.navigate(Location::Path(root), cx));
                    }, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &EjectImage, window, cx| {
                if let [one] = this.selection_paths().as_slice() {
                    crate::bluray_ui::eject(one.clone(), window, cx);
                }
            }))
            .on_action(cx.listener(|_, _: &MountDiscs, window, cx| crate::bluray_ui::mount_discs(window, cx)))
            .on_action(cx.listener(|this, _: &Redo, _, cx| {
                if this.renaming.is_none() {
                    crate::undo::redo(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.zoom(1, cx)))
            .on_action(cx.listener(|this, _: &AddToShelf, _, cx| {
                if this.not_on_a_server(cx) {
                    return;
                }
                let paths = this.selection_paths();
                if !paths.is_empty() {
                    cx.emit(FolderEvent::AddToShelf(paths));
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.zoom(-1, cx)))
            .on_action(cx.listener(|this, _: &Undo, _, cx| {
                if this.renaming.is_none() {
                    crate::undo::undo(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CreateArchive, window, cx| {
                if let Some(at) = this.menu_row(Slot::Compress, t!("Create archive"), cx) {
                    crate::ctx_menu::create_archive_dialog(at.items, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ExtractHere, _, cx| {
                if let Some(at) = this.menu_row(Slot::Extract, t!("Extract here"), cx) {
                    crate::status_center::extract_to(cx, at.items, crate::status_center::ExtractTo::Here);
                }
            }))
            .on_action(cx.listener(|this, _: &ExtractToFolder, _, cx| {
                if let Some(at) = this.menu_row(Slot::Extract, t!("Extract to a new folder"), cx) {
                    crate::status_center::extract_to(cx, at.items, crate::status_center::ExtractTo::Named);
                }
            }))
            .on_action(cx.listener(|this, _: &ChooseTags, window, cx| this.choose_tags(window, cx)))
            .on_action(cx.listener(|this, _: &CreateShortcut, _, cx| {
                if let Some(at) = this.menu_row(Slot::Shortcut, t!("Create shortcut"), cx) {
                    crate::ctx_menu::create_shortcuts(at.items, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewFolderWithSelection, _, cx| {
                if let Some(at) = this.menu_row(Slot::FolderWithSelection, t!("New folder with selection"), cx) {
                    this.folder_with_selection(at.items, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ShowDiskUsage, _, cx| {
                if let Some(at) = this.menu_row(Slot::DiskUsage, t!("Show disk usage"), cx) {
                    cx.emit(FolderEvent::OpenInNewTab(Location::DiskUsage(at.dir)));
                }
            }))
            .on_action(cx.listener(|this, _: &FlattenFolder, window, cx| {
                if let Some(at) = this.menu_row(Slot::Flatten, t!("Flatten folder"), cx) {
                    this.flatten_folder(at.dir, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PinOrUnpin, _, cx| {
                if let Some(at) = this.menu_row(Slot::Pin, t!("Pin or unpin folder"), cx) {
                    if at.ctx.pinned { this.unpin(at.dir, cx) } else { this.pin(at.dir, cx) }
                }
            }))
            .on_action(cx.listener(|this, _: &EditFolderAlias, window, cx| this.run_menu_row(Slot::Alias, t!("Add or edit alias"), window, cx)))
            .on_action(cx.listener(|this, _: &LeaveOutOfIndex, window, cx| this.run_menu_row(Slot::IndexOut, t!("Leave out of the search index"), window, cx)))
            .on_action(cx.listener(|this, _: &SetAsBackground, window, cx| this.run_menu_row(Slot::Wallpaper, t!("Set as desktop background"), window, cx)))
            .on_action(cx.listener(|this, _: &RunAsAdministrator, window, cx| this.run_menu_row(Slot::RunAdmin, t!("Run as administrator"), window, cx)))
            .on_action(cx.listener(|this, _: &InstallFont, window, cx| this.run_menu_row(Slot::InstallFont, t!("Install font"), window, cx)))
            .on_action(cx.listener(|this, _: &ShowContextMenu, window, cx| {
                let bg = this.selected.is_empty();
                this.menu_at = this.keyboard_menu_point();
                this.show_context_menu(bg, window, cx);
                this.menu_at = None;
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| this.on_typeahead(ev, cx)))
            .on_key_up(cx.listener(|this, ev: &KeyUpEvent, _, cx| this.on_key_up(ev, cx)))
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _: &MouseDownEvent, _, cx| this.back(cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _: &MouseDownEvent, _, cx| this.forward(cx)),
            )
            .child(content)
    }
}

#[allow(dead_code)]
fn _assert_category_used(_: Category) {}

/// `LEAF_TRACE_LIVE=1`: log listing and live-update timings (benchmarks).
fn trace_live() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LEAF_TRACE_LIVE").is_some())
}

/// What the first click of a possible double click was made on: the listing it was made in (`FolderView::load_serial`) and the
/// entry's name, `None` for the empty area.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FirstClick {
    load: u64,
    name: Option<Arc<str>>,
}

struct RowPress {
    /// The entry pressed on.
    ei: u32,
    origin: Point<Pixels>,
    open_on_release: bool,
    /// A Ctrl or Shift press on a selected item (entry, ctrl, shift): applied on release, unless it became a drag.
    pick_on_release: Option<(u32, bool, bool)>,
    /// A plain press on one of several selected items: the press keeps them all (they can be dragged), the release selects this one.
    only_on_release: bool,
}

/// How many whole rows of height `row_h` a list `view_h` high (with `pad` above and below) shows; at least one.
fn page_rows(view_h: f32, pad: f32, row_h: f32) -> usize {
    (((view_h - 2. * pad) / row_h.max(1.)).floor() as usize).max(1)
}

/// Whether a press on a row selects just that row once the button comes up without a drag, as in Explorer. Not for the second
/// press of a double click, nor where one click opens the item (the release opens it then).
fn press_collapses(plain: bool, in_selection: bool, selected: usize, click_count: usize, single_click_opens: bool) -> bool {
    plain && in_selection && selected > 1 && click_count == 1 && !single_click_opens
}

#[cfg(test)]
mod click_tests {
    use super::press_collapses;

    #[test]
    fn a_plain_click_on_one_of_several_selected_items_keeps_only_it() {
        assert!(press_collapses(true, true, 20, 1, false));
        assert!(!press_collapses(false, true, 20, 1, false), "Ctrl and Shift pick or take a range");
        assert!(!press_collapses(true, false, 20, 1, false), "outside the selection the press selects at once");
        assert!(!press_collapses(true, true, 1, 1, false), "the only selected item stays (the slow click renames it)");
        assert!(!press_collapses(true, true, 20, 2, false), "the second press of a double click");
        assert!(!press_collapses(true, true, 20, 1, true), "one click opens it");
    }
}

/// Whether a click that Windows counts as the second of a double click is one HERE: its first click was made in this same listing
/// and on the same thing (the entry `name`, or the empty area for `None`).
///
/// WHY (a user on Discord, 2026-11-14: "when you click on one of the drive really fast like usual explorer thing the folders doesn't
/// load"). A drive or a folder tile of the Home page, a place in the sidebar, a part of the address opens on ONE click. A user who
/// double-clicks it, as in Explorer, sent a second click, and that click landed on whatever the new listing had under the pointer by
/// then: Windows still called it a double click, so the folder there was opened too (a double click on drive C: ended inside
/// `C:\MSI`), or, on the empty area with "double-click an empty area to go up" on, the drive was left again. Windows counts clicks by
/// time and place alone; what was under them is ours to know.
/// The list's and the Settings page's scrollbars: shown while scrolling, or all the time when Windows is set to always show
/// scrollbars (Windows 10's "Automatically hide scroll bars" off).
pub(crate) fn scrollbar_mode() -> ScrollbarMode {
    if leaf_sys::scrollbars::always_shown() { ScrollbarMode::Always } else { ScrollbarMode::Scrolling }
}

/// The grid's name of a right-to-left name in at most two lines (issue 115): GPUI wraps such a run after every letter, so the name is
/// split here, at a space, by measured width; each line is then drawn unwrapped (the last one ends in "…" when it is still too long).
/// One line when it fits or has no space to split at. A last line that is still too long is cut here too, with the "…" at the END
/// of its text: drawn right to left, that is its LEFT side, where a right-to-left reader expects it (issue 115: the text renderer's own
/// cut put it on the right).
fn rtl_grid_lines(name: &str, avail: Pixels, window: &Window) -> Vec<String> {
    let style = window.text_style();
    let size = rems(0.75).to_pixels(window.rem_size());
    let width = |s: &str| {
        let text: SharedString = s.to_string().into();
        let run = style.to_run(text.len());
        window.text_system().shape_line(text, size, &[run], None).width
    };
    if width(name) <= avail {
        return vec![name.to_string()];
    }
    let words: Vec<&str> = name.split(' ').collect();
    let mut take = 0;
    for i in 1..words.len() {
        if width(&words[..i].join(" ")) > avail {
            break;
        }
        take = i;
    }
    if take == 0 {
        return vec![cut_to_width(name, avail, &width)];
    }
    vec![words[..take].join(" "), cut_to_width(&words[take..].join(" "), avail, &width)]
}

/// `text` as it is when it fits in `avail`, else shortened at its end (in reading order) to what fits with "…" after it.
/// For off-screen checks (tools/TESTING.md): `LEAF_CHECK_SELECT="a|b|c"` selects these names in the first list the process makes,
/// so a capture shows a selection without a click. Read once; every later list starts with nothing selected.
fn check_select() -> Option<(Vec<String>, Instant, Vec<Arc<str>>)> {
    static TAKEN: AtomicBool = AtomicBool::new(false);
    if TAKEN.swap(true, Ordering::Relaxed) {
        return None;
    }
    let names: Vec<String> = std::env::var("LEAF_CHECK_SELECT").ok()?.split('|').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
    (!names.is_empty()).then(|| (names, Instant::now() + Duration::from_secs(20), Vec::new()))
}

/// Windows' "00:01:08" as the badge's "1:08" (hours only when there are any: "1:02:03").
fn short_length(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix("00:").unwrap_or(s);
    match s.strip_prefix('0') {
        Some(rest) if rest.contains(':') => rest.to_string(),
        _ => s.to_string(),
    }
}

fn cut_to_width(text: &str, avail: Pixels, width: &dyn Fn(&str) -> Pixels) -> String {
    if width(text) <= avail {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        // (a right-to-left mark after the "…": the text renderer lays the line out left to right, and a "…" with nothing strong
        // after it took that direction and stood on the right; between two right-to-left letters it goes with them, to the left)
        let cut: String = chars.iter().collect::<String>().trim_end().to_string() + "…\u{200F}";
        if width(&cut) <= avail {
            return cut;
        }
    }
    "…".to_string()
}

/// The key in the layouts file under which "the same layout in all folders" keeps its one layout (`<` cannot start a real path).
const SHARED_LAYOUT: &str = "<all folders>";

/// The key in the layouts file of what `at` shows: a folder's path, a library's file, a name of its own for a tag's page.
/// `None`: the page remembers no layout.
pub(crate) fn layout_key(at: &Location) -> Option<PathBuf> {
    match at {
        Location::Path(p) => Some(p.clone()),
        Location::Library { file, .. } => Some(file.clone()),
        // (`<` cannot start a real path; a tag's number is never given out again)
        Location::Tag(id) => Some(format!("<tag {id}>").into()),
        _ => None,
    }
}

#[cfg(test)]
mod layout_key_tests {
    use std::path::PathBuf;

    use rf_core::Location;

    use super::layout_key;

    #[test]
    fn tag_and_library_pages_have_a_layout_of_their_own() {
        let file = PathBuf::from("Documents.library-ms");
        assert_eq!(layout_key(&Location::Library { file: file.clone(), name: "Documents".into() }), Some(file));
        assert_ne!(layout_key(&Location::Tag(1)), layout_key(&Location::Tag(2)));
        assert!(layout_key(&Location::Tag(1)).is_some());
        assert_eq!(layout_key(&Location::Home), None);
    }
}

/// How long the pointer rests on an item before "Select on hover" selects it: the system's hover time (Control Panel › Mouse;
/// 400 ms out of the box), as Explorer's "point to select" waits.
fn hover_time() -> std::time::Duration {
    leaf_sys::input::hover_time()
}

fn completes_double(first: Option<&FirstClick>, load: u64, name: Option<&str>) -> bool {
    first.is_some_and(|f| f.load == load && f.name.as_deref() == name)
}

#[cfg(test)]
mod double_click_tests {
    use super::{FirstClick, completes_double};

    fn first(load: u64, name: Option<&str>) -> FirstClick {
        FirstClick { load, name: name.map(Into::into) }
    }

    #[test]
    fn a_double_click_is_two_clicks_on_the_same_thing_in_the_same_listing() {
        let on_msi = first(7, Some("MSI"));
        assert!(completes_double(Some(&on_msi), 7, Some("MSI")));
        // the first click was made before this listing was shown (it opened the drive from the Home page)
        assert!(!completes_double(Some(&on_msi), 8, Some("MSI")));
        assert!(!completes_double(None, 8, Some("MSI")), "no first click here at all");
        // the same listing, another entry (the list moved under the pointer between the clicks)
        assert!(!completes_double(Some(&on_msi), 7, Some("Program Files")));
        // the empty area: both clicks on it, in this listing
        let on_empty = first(7, None);
        assert!(completes_double(Some(&on_empty), 7, None));
        assert!(!completes_double(Some(&on_empty), 8, None), "the folder was just opened: it is not left again");
        assert!(!completes_double(Some(&on_msi), 7, None) && !completes_double(Some(&on_empty), 7, Some("MSI")), "a row and the empty area are not the same thing");
    }
}

#[cfg(test)]
mod known_kind_tests {
    use super::{KnownKind, known_kind};
    use leaf_sys::known::KnownFolder;

    #[test]
    fn pictures_and_downloads_are_recognised() {
        let (Some(pics), Some(dl)) = (KnownFolder::Pictures.path(), KnownFolder::Downloads.path()) else { return };
        assert_eq!(known_kind(&pics), Some(KnownKind::Pictures));
        assert_eq!(known_kind(&pics.join("Screenshots")), Some(KnownKind::Pictures));
        assert_eq!(known_kind(&dl), Some(KnownKind::Downloads));
        // only Downloads itself gets date groups, not the folders inside it
        assert_eq!(known_kind(&dl.join("project")), None);
        // a sibling whose name starts the same is not inside Pictures
        let sibling = std::path::PathBuf::from(format!("{} old", pics.display()));
        assert_eq!(known_kind(&sibling), None);
    }
}

/// Name-index hits to rows: each path is looked up (size, dates, attributes) on 8 threads, 2 000
/// at a time, and sent in order; paths gone since they were indexed are left out. Returns how
/// many were sent.
fn send_index_hits(paths: &[PathBuf], tx: &mpsc::UnboundedSender<Msg>, cancel: &AtomicBool) -> usize {
    use leaf_sys::fileattr::MetadataExt;
    let ms = |t: std::io::Result<std::time::SystemTime>| t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64);
    let row = |p: &PathBuf| -> Option<(Entry, Arc<std::path::Path>)> {
        let m = std::fs::symlink_metadata(p).ok()?;
        let kind = if m.is_dir() { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File };
        let name = p.file_name()?.to_string_lossy().into_owned();
        let parent: Arc<std::path::Path> = p.parent().unwrap_or(p).into();
        Some((Entry::new(&name, kind, if m.is_dir() { 0 } else { m.len() }, ms(m.modified()), ms(m.created()), m.file_attributes()), parent))
    };
    let mut sent = 0usize;
    for batch in paths.chunks(2000) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let per = batch.len().div_ceil(8).max(1);
        let parts: Vec<Vec<(Entry, Arc<std::path::Path>)>> = std::thread::scope(|s| {
            let handles: Vec<_> = batch.chunks(per).map(|c| s.spawn(move || c.iter().filter_map(row).collect::<Vec<_>>())).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        let (es, ps): (Vec<Entry>, Vec<Arc<std::path::Path>>) = parts.into_iter().flatten().unzip();
        sent += es.len();
        let _ = tx.unbounded_send(Msg::Hits(es, ps));
    }
    sent
}

#[cfg(test)]
mod rename_name_tests {
    use super::shown_new_name;

    /// The name a row shows while its rename is under way is what an entry of that name would show: whole, or without its
    /// extension when extensions are hidden (a folder and a name that is all extension keep theirs).
    #[test]
    fn the_new_name_of_a_rename_is_shown_as_an_entry_of_that_name_would_be() {
        assert_eq!(shown_new_name("report.pdf", false, true), "report.pdf");
        assert_eq!(shown_new_name("report.pdf", false, false), "report");
        assert_eq!(shown_new_name("archive.tar.gz", false, false), "archive.tar");
        assert_eq!(shown_new_name(".gitignore", false, false), ".gitignore");
        assert_eq!(shown_new_name("folder.v2", true, false), "folder.v2");
        assert_eq!(shown_new_name("noext", false, false), "noext");
        assert_eq!(shown_new_name("ends.", false, false), "ends.");
    }
}

/// An item's icon with Explorer's link arrow at its lower left when the item is a symbolic link or a junction (issue 50): a small
/// light square with a blue arrow, as Explorer draws it, so it reads the same in a light and a dark list. The icon keeps its place
/// and size; a plain item's icon is returned as it is.
/// The square another program's overlay picture is drawn in, at the bottom left of an icon drawn `size` wide.
fn overlay_box(size: Pixels) -> Pixels {
    size.min(px(48.))
}

/// `icon` with the marks drawn over it: another program's overlay (`overlay`, icon-sized with its mark in a corner, as Explorer draws
/// it) and the arrow of a symbolic link or junction (`link`).
fn link_marked(icon: AnyElement, size: Pixels, link: bool, overlay: Option<Arc<gpui::RenderImage>>) -> AnyElement {
    if !link && overlay.is_none() {
        return icon;
    }
    let s = (size * 0.3).max(px(8.)).min(px(22.));
    div()
        .relative()
        .flex_shrink_0()
        .size(size)
        .flex()
        .items_center()
        .justify_center()
        .child(icon)
        // (in the corner of a big tile at most a 48 px icon's overlay: drawn the tile's size, a mark meant for a small corner covered
        // half the folder)
        .when_some(overlay, |d, im| d.child(img(im).absolute().left_0().bottom_0().size(overlay_box(size))))
        .when(link, |d| d.child(
            div()
                .absolute()
                .left(px(-1.))
                .bottom(px(-1.))
                .size(s)
                .rounded(px(2.))
                .bg(gpui::rgb(0xFFFFFF))
                .border_1()
                .border_color(gpui::rgba(0x0000_0040))
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(L::ArrowUpRight).size(s * 0.85).text_color(gpui::rgb(0x1A73E8))),
        ))
        .into_any_element()
}

impl FolderView {
    /// The listing's generation: changes whenever the entries do.
    pub(crate) fn entries_generation(&self) -> u64 {
        self.entries_gen
    }

    /// Folder compare on or off for this pane: the looks of its names and the names it lists (None: all).
    pub(crate) fn set_compare(&mut self, looks: Option<Arc<std::collections::HashMap<String, crate::compare_mode::Look>>>, only: Option<Arc<HashSet<String>>>, cx: &mut Context<Self>) {
        let changed = self.filter.only != only;
        self.compare = looks;
        self.filter.only = only;
        if changed {
            self.rebuild_visible(cx);
        }
        cx.notify();
    }

    /// The look of the item at entry index `ei` while comparing.
    fn compare_look(&self, ei: u32) -> Option<crate::compare_mode::Look> {
        let c = self.compare.as_ref()?;
        c.get(&rf_core::pathkey::fold(&self.entries[ei as usize].name)).copied()
    }

    /// Folder compare: the shown items that differ from the other pane are the selection.
    pub(crate) fn select_differing(&mut self, cx: &mut Context<Self>) {
        let sel: HashSet<u32> = self.visible.iter().copied().filter(|&i| self.compare_look(i).is_some_and(|l| !l.is_same())).collect();
        self.selected = sel;
        cx.notify();
    }

    /// Every shown item selected (the toolbar's "…" menu; Ctrl+A does the same through its action).
    pub(crate) fn select_all_items(&mut self, cx: &mut Context<Self>) {
        self.selected = self.visible.iter().copied().collect();
        cx.notify();
    }

    /// Nothing selected; the cursor stays where it is.
    pub(crate) fn select_no_items(&mut self, cx: &mut Context<Self>) {
        self.selected.clear();
        cx.notify();
    }

    /// The shown items that were not selected become the selection.
    pub(crate) fn invert_selected_items(&mut self, cx: &mut Context<Self>) {
        let next: HashSet<u32> = self.visible.iter().copied().filter(|i| !self.selected.contains(i)).collect();
        self.selected = next;
        cx.notify();
    }
}

/// What a drag started on row `ei` carries off Windows: the whole selection when the row is part of it (a large selection is not
/// copied per row: that row drags alone), else the row itself. `None` on Windows, where the OLE drag (`ops::drag_paths_out`) does it.
impl FolderView {
    #[cfg(not(windows))]
    fn drag_out_value(&self, ei: u32, cx: &App) -> Option<ExternalPaths> {
        // (a server's rows carry addresses, `remote_drag_value`; a row takes one drag only: debug builds panic at a second)
        if self.on_server() {
            return None;
        }
        let paths = match self.carried(ei, cx) {
            Carried::One => vec![self.path_of(ei)?],
            Carried::Selection => self.selection_paths(),
            Carried::Nothing => Vec::new(),
        };
        Some(ExternalPaths(paths.into_iter().collect()))
    }

    #[cfg(windows)]
    fn drag_out_value(&self, _ei: u32, _cx: &App) -> Option<ExternalPaths> {
        None
    }
}

/// A row that can be dragged inside the window (drops accept `ExternalPaths`) and, when the drag leaves the window, becomes a native
/// file drag of the same paths (GPUI's Linux backend does that on Wayland). Not tried on a real desktop yet.
#[cfg(not(windows))]
fn drag_out_row(row: Stateful<Div>, paths: ExternalPaths) -> Stateful<Div> {
    // (the toolkit draws nothing for `ExternalPaths` itself, leaving that to the system, which only draws for a drag between
    // programs: inside the window the drag was invisible; the chip shows what is carried, as the tab and pin drags do)
    let mut row = row.on_drag(paths, |d: &ExternalPaths, _, _, cx| cx.new(|_| DragChip::of(d.paths())));
    row = row.external_drag_payload::<ExternalPaths>(|d, _, _| {
        Some(ExternalDragPayload::Files(FileDragPaths::new(d.paths().iter().map(|p| (p.clone(), p.is_dir())))))
    });
    row
}

#[cfg(windows)]
fn drag_out_row(row: Stateful<Div>, _paths: ExternalPaths) -> Stateful<Div> {
    row
}

/// What follows the pointer while rows are dragged inside the window off Windows: the item's name, or how many items.
#[cfg(not(windows))]
struct DragChip(SharedString);

#[cfg(not(windows))]
impl DragChip {
    fn of(paths: &[PathBuf]) -> Self {
        Self(match paths {
            [one] => one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| one.to_string_lossy().into_owned()).into(),
            many => crate::i18n::items(many.len()).into(),
        })
    }
}

#[cfg(not(windows))]
impl Render for DragChip {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        div().px_3().py_1p5().rounded(theme::RADIUS).bg(p.card_bg).border_1().border_color(p.accent).text_sm().text_color(p.text).shadow_md().child(self.0.clone())
    }
}

/// Whether a move during a press of the left button still belongs to it. Windows names the held button with every move. GPUI's
/// Wayland backend forgets it when the pointer is entered again (`button_pressed` is cleared on `wl_pointer.enter`, and a move
/// with no button is sent along), and from then on reports every move of that press without one: the rubber band and the press
/// ended at the first such move (Linux tester: "no drag at all"). Off Windows only the left release ends them (`on_mouse_up`,
/// `on_mouse_up_out` on the list); another button held still does.
fn left_still_held(ev: &MouseMoveEvent) -> bool {
    match ev.pressed_button {
        Some(b) => b == MouseButton::Left,
        None => !cfg!(windows),
    }
}

thread_local! {
    /// What the drop target under the pointer will do with dragged server items: where the pointer was, and whether it moves.
    static DRAG_SAYS: std::cell::Cell<Option<(Point<Pixels>, bool)>> = const { std::cell::Cell::new(None) };
}

fn say_drag(at: Point<Pixels>, moves: bool) {
    DRAG_SAYS.set(Some((at, moves)));
}

/// What follows the pointer while server items are dragged: their chip, and "Move" or "Copy" over a list that will take them.
/// (Said in the chip, not by the pointer: the toolkit has no copy pointer on Windows.)
struct RemoteChip(crate::remote::RemoteDrag);

impl Render for RemoteChip {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let label = match self.0.0.as_slice() {
            [(v, _)] => v.name().to_string(),
            items => crate::i18n::items(items.len()),
        };
        // (only what was said for where the pointer is now: over anything else nothing is claimed)
        let what = DRAG_SAYS.get().filter(|(at, _)| *at == window.mouse_position()).map(|(_, moves)| if moves { t!("Move") } else { t!("Copy") });
        let label = match what {
            Some(what) => format!("{what}: {label}"),
            None => label,
        };
        div().px_3().py_1p5().rounded(theme::RADIUS).bg(p.card_bg).border_1().border_color(p.accent).text_sm().text_color(p.text).child(label)
    }
}

/// Whether files of this PC dropped on a server's folder are moved there (a copy-only drag never is).
fn upload_moves(paths: &[PathBuf], cx: &App) -> bool {
    use crate::platform::gpui::dnd_hint;
    let (ctrl, shift) = (leaf_sys::input::ctrl_down_now(), leaf_sys::input::shift_down_now());
    !leaf_sys::dnd::marked_copy_only(paths)
        && dnd_hint::allowed() & dnd_hint::MOVE != 0
        && crate::ops::drop_moves(crate::ops::Way::Network, ctrl, shift, cx.global::<crate::settings::Settings>())
}

/// Files of this PC dropped on the folder `to` on a server.
fn upload_dropped(paths: Vec<PathBuf>, to: rf_core::vpath::VPath, after: crate::status_center::OnDone, cx: &mut App) {
    if upload_moves(&paths, cx) {
        crate::remote::upload_move(cx, paths, to, Some(after));
    } else {
        crate::remote::upload(cx, paths, to, Some(after));
    }
}

/// Items of a server dropped on the local folder `dir`: moved here if that is set for the network (or Shift is held); `false`: they are
/// to be downloaded.
fn download_dropped_moves(d: &crate::remote::RemoteDrag, dir: &std::path::Path, keys: Modifiers, cx: &mut App) -> bool {
    let to = leaf_vfs::LocalFs::address(dir);
    // (an archive takes no moved files: they are copied into it as before)
    if crate::archive_view::split(dir).is_some() || !drag_moves(&d.0, &to, keys, cx.global::<crate::settings::Settings>()) {
        return false;
    }
    crate::remote::transfer(cx, d.0.clone(), to, true, None);
    true
}

/// A folder row in a folder on a server: files of this PC are uploaded into it, items of a server are moved or copied into
/// it. Highlighted like a local folder row.
fn remote_drop_row(row: Stateful<Div>, to: rf_core::vpath::VPath, view: WeakEntity<FolderView>, p: &Palette) -> Stateful<Div> {
    let (color, border) = (p.selection, p.accent);
    let (hover, over, dest, to_move) = (to.clone(), view.clone(), to.clone(), to.clone());
    row.drag_over::<ExternalPaths>(move |s, paths, _, _| if paths.paths().is_empty() { s } else { s.bg(color).border_1().border_color(border) })
        .on_drag_move::<ExternalPaths>(|ev, _, cx| {
            if ev.bounds.contains(&ev.event.position) {
                use crate::platform::gpui::dnd_hint;
                dnd_hint::set(if upload_moves(ev.drag(cx).paths(), cx) { dnd_hint::MOVE } else { dnd_hint::COPY });
            }
        })
        .on_drop(move |paths: &ExternalPaths, _, cx| {
            if !paths.paths().is_empty() {
                let after = crate::remote::refresh_when_done(over.clone());
                upload_dropped(paths.paths().to_vec(), to.clone(), after, cx);
            }
        })
        .on_drag_move::<crate::remote::RemoteDrag>({
            let to = to_move;
            move |ev, window, cx| {
                if ev.bounds.contains(&ev.event.position) && drops_into(&ev.drag(cx).0, &to) {
                    say_drag(ev.event.position, drag_moves(&ev.drag(cx).0, &to, window.modifiers(), cx.global::<crate::settings::Settings>()));
                }
            }
        })
        .drag_over::<crate::remote::RemoteDrag>(move |s, d, _, _| if drops_into(&d.0, &hover) { s.bg(color).border_1().border_color(border) } else { s })
        .on_drop(move |d: &crate::remote::RemoteDrag, window, cx| {
            if drops_into(&d.0, &dest) && !already_there(&d.0, &dest, window.modifiers()) {
                let mv = drag_moves(&d.0, &dest, window.modifiers(), cx.global::<crate::settings::Settings>());
                let after = crate::remote::refresh_when_done(view.clone());
                crate::remote::transfer(cx, d.0.clone(), dest.clone(), mv, Some(after));
            }
        })
}

/// The row of the right-click menu a command stands for, and what it acts on (`FolderView::menu_row`).
struct MenuRow {
    row: &'static MenuPlace,
    ctx: MenuContext,
    items: Vec<PathBuf>,
    /// The folder acted on: the selected one, else the list's.
    dir: PathBuf,
    list_dir: PathBuf,
}

/// Why the menu has no such row here.
fn why_not(slot: Slot, ctx: &MenuContext) -> &'static str {
    if slot == Slot::Flatten && !ctx.show_flatten {
        return t!("Turn on \"Show the flatten option\" in Settings > Advanced first.");
    }
    if slot == Slot::IndexOut && !ctx.name_index {
        return t!("The search index is off. Turn it on in Settings > Files first.");
    }
    if (ctx.in_archive || ctx.archive_path) && !matches!(slot, Slot::Extract | Slot::InstallFont | Slot::Wallpaper) {
        return t!("This does not work inside an archive. Extract the items first.");
    }
    match slot {
        Slot::Extract => t!("Select one or more archives."),
        Slot::FolderWithSelection if ctx.in_search && ctx.count > 0 => t!("This does not work in search results. Open the folder first."),
        Slot::DiskUsage if ctx.in_search && ctx.count == 0 => t!("This does not work in search results. Open the folder first."),
        Slot::DiskUsage | Slot::Pin | Slot::Unpin => t!("Select one folder, or nothing for the folder shown."),
        Slot::Flatten | Slot::Alias | Slot::IndexOut => t!("Select one folder."),
        Slot::Wallpaper => t!("Select one picture."),
        Slot::RunAdmin => t!("Select one program."),
        Slot::InstallFont => t!("Select only font files."),
        _ => t!("Select one or more items first."),
    }
}

/// What the menu's entry with this text does; the top level first, then the submenus.
fn entry_run(items: &[crate::fluent_menu::Item], label: &str) -> Option<crate::fluent_menu::Run> {
    use crate::fluent_menu::{Item, Sub};
    let here = items.iter().find_map(|i| match i {
        Item::Action { label: l, run, .. } if l.as_ref() == label => Some(run.clone()),
        _ => None,
    });
    here.or_else(|| {
        items.iter().find_map(|i| match i {
            Item::Sub { items: Sub::Items(sub), .. } => entry_run(sub, label),
            _ => None,
        })
    })
}

/// A short message in the Status Center.
fn say(cx: &mut App, title: String, why: String) {
    crate::status_center::start(cx, title, move |_| Err(anyhow::anyhow!(why)));
}

/// What is at the end of a link on a server: (where, is a folder, the file's size), or why that can't be told.
pub(crate) fn follow_link(link: &rf_core::vpath::VPath) -> Result<(rf_core::vpath::VPath, bool, u64), String> {
    let fs = leaf_vfs::fs_for(link.scheme()).map_err(|e| e.to_string())?;
    let mut at = link.clone();
    for _ in 0..16 {
        let m = fs.stat(&at).map_err(|e| e.to_string())?;
        match m.kind {
            leaf_vfs::Kind::Dir => return Ok((at, true, 0)),
            leaf_vfs::Kind::File => return Ok((at, false, m.size)),
            leaf_vfs::Kind::Link => {
                let to = fs.details(&at).ok().and_then(|d| d.link_target).ok_or_else(|| t!("This server does not say where the link points.").to_string())?;
                // (a relative target counts from the folder the link is in)
                at = if to.starts_with('/') { at.with_path(&to) } else { at.parent().unwrap_or_else(|| at.root()).join(&to) };
            }
        }
    }
    Err(t!("The link leads in a circle, or through too many links.").to_string())
}

/// Use the rendered path, so a refresh during a drag cannot retarget it by shifting row indices.
fn file_drop_target(row: Stateful<Div>, target: PathBuf, is_dir: bool, p: &Palette) -> Stateful<Div> {
    if !is_dir && !crate::program_launch::accepts_program(&target) {
        return row;
    }
    let (color, border) = (p.selection, p.accent);
    let hover_target = target.clone();
    let row = if is_dir { server_drop_folder(row, target.clone(), p) } else { row };
    row.drag_over::<ExternalPaths>(move |s, paths, _, _| {
        if valid_item_drop(paths.paths(), &hover_target, is_dir) { s.bg(color).border_1().border_color(border) } else { s }
    })
    .on_drag_move::<ExternalPaths>({
        let target = target.clone();
        move |ev, _, cx| {
            if !ev.bounds.contains(&ev.event.position) {
                return;
            }
            if is_dir {
                show_drop_effect(ev.drag(cx).paths(), &target, cx);
            } else {
                crate::platform::gpui::dnd_hint::set(crate::platform::gpui::dnd_hint::COPY);
            }
        }
    })
    .on_drop(move |paths: &ExternalPaths, window, cx| {
        if !valid_item_drop(paths.paths(), &target, is_dir) {
            return;
        }
        if is_dir {
            crate::workspace::drop_files(paths, target.clone(), cx);
        } else {
            crate::ops::drop_on_program(target.clone(), paths.paths().to_vec(), window, cx);
        }
    })
}

/// A local folder row takes items dragged from a server too: downloaded into that folder (without this the drop went through
/// to the list and landed in the folder shown).
fn server_drop_folder(row: Stateful<Div>, target: PathBuf, p: &Palette) -> Stateful<Div> {
    let (color, border) = (p.selection, p.accent);
    row.drag_over::<crate::remote::RemoteDrag>(move |s, _, _, _| s.bg(color).border_1().border_color(border))
        .on_drop(move |d: &crate::remote::RemoteDrag, window, cx| {
            if !download_dropped_moves(d, &target, window.modifiers(), cx) {
                crate::remote::download(cx, d.0.clone(), target.clone(), None)
            }
        })
}

fn valid_item_drop(sources: &[PathBuf], target: &std::path::Path, is_dir: bool) -> bool {
    !sources.is_empty() && if is_dir {
        !leaf_sys::dnd::is_invalid_drop(sources, target)
    } else {
        !sources.iter().any(|p| rf_core::pathkey::name_eq(&p.to_string_lossy(), &target.to_string_lossy()))
    }
}

/// What tells one selection of one listing from another: the items in any order, mixed so that two different sets do not add up
/// to the same number.
fn selection_key(ids: impl Iterator<Item = u32>, listing: impl std::hash::Hash) -> u64 {
    use std::hash::{Hash, Hasher};
    let (mut n, mut sum, mut xor) = (0u64, 0u64, 0u64);
    for i in ids {
        let mut m = (u64::from(i) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        m = (m ^ (m >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        m ^= m >> 27;
        (n, sum, xor) = (n + 1, sum.wrapping_add(m), xor ^ m.rotate_left(29));
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (n, sum, xor, listing).hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod selection_key_tests {
    use super::selection_key;

    #[test]
    fn a_selection_is_the_same_in_any_order_and_another_one_is_not() {
        let k = |ids: &[u32], gen_: u64| selection_key(ids.iter().copied(), gen_);
        assert_eq!(k(&[1, 2, 3], 7), k(&[3, 1, 2], 7));
        assert_ne!(k(&[1, 4], 7), k(&[2, 3], 7));
        assert_ne!(k(&[0], 7), k(&[], 7));
        assert_ne!(k(&[1, 2], 7), k(&[1, 2], 8));
    }
}

/// More held names than this and listing the folder once more is cheaper.
const MAX_HELD: usize = 1_000;

/// The names in `asked` that are a folder in `now` with another date than in `old`, or that `old` does not list.
fn moved_folders<'a>(old: &[Entry], now: impl Iterator<Item = &'a Entry>, asked: &HashSet<&str>) -> Vec<Arc<str>> {
    let mut fresh: std::collections::HashMap<&str, &Entry> = now.filter(|e| e.is_dir() && asked.contains(&*e.name)).map(|e| (&*e.name, e)).collect();
    if !fresh.is_empty() {
        for e in old.iter().filter(|e| e.is_dir()) {
            if fresh.get(&*e.name).is_some_and(|n| n.modified_ms == e.modified_ms) {
                fresh.remove(&*e.name);
            }
        }
    }
    fresh.into_values().map(|e| e.name.clone()).collect()
}

#[cfg(test)]
mod moved_folder_tests {
    use super::{Entry, HashSet, moved_folders};
    use rf_core::entry::EntryKind;

    #[test]
    fn a_folder_is_read_again_only_when_its_date_moved_and_it_was_asked_for() {
        let dir = |n: &str, t: i64| Entry::new(n, EntryKind::Dir, 0, t, 0, 0);
        let old = [dir("same", 1), dir("moved", 1), dir("never asked", 1), Entry::new("file", EntryKind::File, 1, 1, 0, 0)];
        let now = [dir("same", 1), dir("moved", 2), dir("never asked", 2), dir("made anew", 5), Entry::new("file", EntryKind::File, 1, 2, 0, 0)];
        let asked: HashSet<&str> = ["same", "moved", "made anew", "file"].into_iter().collect();
        let mut got: Vec<String> = moved_folders(&old, now.iter(), &asked).iter().map(|n| n.to_string()).collect();
        got.sort();
        assert_eq!(got, ["made anew", "moved"]);
        assert!(moved_folders(&old, old.iter(), &asked).is_empty());
    }
}

/// What the watcher reported while a listing was running.
#[derive(Default)]
struct HeldChanges {
    patches: Vec<(String, Option<Entry>)>,
    relist: bool,
}

impl HeldChanges {
    /// Takes one report in: of a name reported twice the newer word counts; `None` (or too many names) means "list it again".
    fn add(&mut self, patch: Option<Vec<(String, Option<Entry>)>>) {
        match patch {
            Some(new) if !self.relist => {
                self.patches.retain(|(n, _)| !new.iter().any(|(m, _)| m == n));
                self.patches.extend(new);
                self.relist = self.patches.len() > MAX_HELD;
            }
            _ => self.relist = true,
        }
        if self.relist {
            self.patches.clear();
        }
    }
}

#[cfg(test)]
mod held_changes_tests {
    use super::{HeldChanges, MAX_HELD};
    use rf_core::{Entry, EntryKind};

    #[test]
    fn changes_during_a_listing_are_kept_with_the_newest_word_for_a_name() {
        let there = |n: &str| (n.to_string(), Some(Entry::new(n, EntryKind::File, 1, 0, 0, 0)));
        let mut h = HeldChanges::default();
        h.add(Some(vec![there("a"), there("b")]));
        h.add(Some(vec![("a".into(), None)]));
        assert!(!h.relist);
        assert_eq!(h.patches.iter().map(|(n, e)| (n.as_str(), e.is_some())).collect::<Vec<_>>(), [("b", true), ("a", false)]);
        h.add(None);
        assert!(h.relist && h.patches.is_empty());
        h.add(Some(vec![there("c")]));
        assert!(h.relist && h.patches.is_empty());
        let mut many = HeldChanges::default();
        many.add(Some((0..=MAX_HELD).map(|i| there(&i.to_string())).collect()));
        assert!(many.relist && many.patches.is_empty());
    }
}

/// How often the marks of everything in a folder under changes are asked for at most.
const OVERLAY_FULL_EVERY: Duration = Duration::from_secs(10);

/// Whether a change asks for every item's mark again: a small folder, a list read anew (no names), a repository that moved
/// (`.git`: any file's mark may follow), or the last full pass long enough ago.
fn overlay_full_due(items: usize, changed: &HashSet<Arc<str>>, since_full: Duration) -> bool {
    items <= 200 || changed.is_empty() || changed.contains(".git") || since_full >= OVERLAY_FULL_EVERY
}

#[cfg(test)]
mod overlay_tests {
    use super::{OVERLAY_FULL_EVERY, overlay_full_due};
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn a_large_folder_under_writes_asks_only_about_what_changed() {
        let names = |n: &[&str]| n.iter().map(|s| Arc::<str>::from(*s)).collect::<HashSet<_>>();
        let second = Duration::from_secs(1);
        assert!(!overlay_full_due(5_000, &names(&["a.log"]), second));
        assert!(overlay_full_due(50, &names(&["a.log"]), second));
        assert!(overlay_full_due(5_000, &names(&[".git"]), second));
        assert!(overlay_full_due(5_000, &names(&[]), second));
        assert!(overlay_full_due(5_000, &names(&["a.log"]), OVERLAY_FULL_EVERY));
    }
}

#[cfg(test)]
mod file_drop_tests {
    use super::valid_item_drop;
    use crate::test_paths::osp;
    use std::path::PathBuf;

    #[test]
    fn a_child_folder_or_program_accepts_a_file_but_never_itself() {
        let file = osp(r"C:\files\report.txt");
        let folder = &osp(r"C:\files\sub");
        let program = &osp(r"C:\files\sign.EXE");
        assert!(valid_item_drop(std::slice::from_ref(&file), folder, true));
        assert!(valid_item_drop(&[file], program, false));
        assert!(!valid_item_drop(&[folder.to_path_buf()], folder, true));
        // itself, on Windows also when the case differs
        let same = if cfg!(windows) { PathBuf::from(r"c:\files\SIGN.exe") } else { program.clone() };
        assert!(!valid_item_drop(&[same], program, false));
    }
}

/// Tells Windows which effect to show under the pointer ("Move to", "Copy to") for files dragged over a drop target whose folder is
/// `dir`: what the drop will do there (`ops::drop_kind`: as it is set for the same drive, another drive and the network). Every drop target
/// says it for its own folder (issue 54: dragging from W: onto the tree's D: row said "Move" and copied: the tree said nothing, and
/// the list's last word, W: onto W:, stayed).
pub(crate) fn show_drop_effect(paths: &[PathBuf], dir: &std::path::Path, cx: &App) {
    let t = crate::ops::drop_kind(paths, dir, false, false, cx);
    log::debug!("drag over {}: {t:?} ({} item(s), the first {:?})", dir.display(), paths.len(), paths.first());
    crate::platform::gpui::dnd_hint::set(match t {
        leaf_sys::fileops::Transfer::Move => crate::platform::gpui::dnd_hint::MOVE,
        leaf_sys::fileops::Transfer::Copy => crate::platform::gpui::dnd_hint::COPY,
    });
}

/// [`show_drop_effect`] as a drag-move listener of a drop target, for the moves over it.
pub(crate) fn drop_effect_over(dir: PathBuf) -> impl Fn(&DragMoveEvent<ExternalPaths>, &mut Window, &mut App) + 'static {
    move |ev, _, cx| {
        if ev.bounds.contains(&ev.event.position) {
            show_drop_effect(ev.drag(cx).paths(), &dir, cx);
        }
    }
}

/// The wheel's travel (in pixels; one notch counts as this much) that makes one size step with Ctrl held.
const ZOOM_STEP: f32 = 40.0;

/// How long a Windows Search query may give nothing before the disk is walked instead (issue 67). A query that answers at all is
/// waited for to its end.
const WSEARCH_SILENCE: Duration = Duration::from_secs(8);

/// Runs `f` on a thread of its own and waits for its answer at most `limit`; `None` when it did not come in time (the thread is
/// left to end by itself).
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("rf-within".into()).spawn(move || {
        let _ = tx.send(f());
    }).ok()?;
    rx.recv_timeout(limit).ok()
}

#[cfg(test)]
mod grid_units_tests {
    use super::{GridUnit, Row, grid_units};

    fn rows(groups: &[(&str, usize)]) -> Vec<Row> {
        let mut out = Vec::new();
        let mut vi = 0;
        for (label, n) in groups {
            out.push(Row::Header((*label).to_string().into(), *n));
            for _ in 0..*n {
                out.push(Row::Item(vi));
                vi += 1;
            }
        }
        out
    }

    #[test]
    fn each_group_starts_a_row_and_a_row_spans_its_slices() {
        // 5 items then 2, three tiles a row, two slices a row
        let (units, first) = grid_units(&rows(&[("Today", 5), ("Earlier", 2)]), 3, 2);
        let tiles = |start, len, part| GridUnit::Tiles { start, len, part };
        assert_eq!(
            units,
            vec![
                GridUnit::Header("Today".into(), 5),
                tiles(0, 3, 0),
                tiles(0, 3, 1),
                tiles(3, 2, 0),
                tiles(3, 2, 1),
                GridUnit::Header("Earlier".into(), 2),
                tiles(5, 2, 0),
                tiles(5, 2, 1),
            ]
        );
        assert_eq!(first, [1, 1, 1, 3, 3, 6, 6], "each item's row starts at its first slice");
    }

    #[test]
    fn a_folded_group_keeps_its_header_alone() {
        let mut r = rows(&[("A", 2)]);
        r.push(Row::Header("Folded".to_string().into(), 4));
        let (units, first) = grid_units(&r, 4, 3);
        assert_eq!(units.len(), 1 + 3 + 1);
        assert_eq!(units[4], GridUnit::Header("Folded".into(), 4));
        assert_eq!(first, [1, 1]);
    }
}

/// How strong the tint of a row is for a file changed `age_ms` ago: full for the first minutes, then fading in steps over ten
/// minutes; None when it is older (or its time is unknown or in the future).
fn fresh_step(age_ms: i64) -> Option<f32> {
    const MIN: i64 = 60_000;
    match age_ms {
        a if !(0..10 * MIN).contains(&a) => None,
        a if a < 5 * MIN / 2 => Some(1.0),
        a if a < 5 * MIN => Some(0.7),
        a if a < 15 * MIN / 2 => Some(0.45),
        _ => Some(0.22),
    }
}

#[cfg(test)]
mod shown_tests {
    use super::{ViewMode, shown};

    #[test]
    fn columns_give_way_to_the_list_where_there_is_no_folder_to_walk() {
        assert!(shown(ViewMode::Columns, false) == ViewMode::Details);
        assert!(shown(ViewMode::Columns, true) == ViewMode::Columns);
        assert!(shown(ViewMode::Grid, false) == ViewMode::Grid);
    }
}

#[cfg(test)]
mod hidden_by_filter_tests {
    use super::hidden_by_filter;
    use rf_core::{Entry, EntryKind};

    #[test]
    fn only_what_the_filter_hides() {
        let new = Entry::new("New folder", EntryKind::Dir, 0, 0, 0, 0x10);
        let mut f = rf_core::entry::Filter::default();
        assert!(!hidden_by_filter(&f, &new));
        f.query = "report".into();
        assert!(hidden_by_filter(&f, &new));
        f.query = "new".into();
        assert!(!hidden_by_filter(&f, &new), "it matches");
        // (hidden for another reason too: clearing the filter would not show it)
        f.query = "report".into();
        assert!(!hidden_by_filter(&f, &Entry::new("New folder", EntryKind::Dir, 0, 0, 0, 0x12)));
    }
}
