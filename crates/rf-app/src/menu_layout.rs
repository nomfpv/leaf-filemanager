//! What the user made of the right-click menu (Settings > Right-click menu): rows taken out, commands and other programs' entries put
//! in, and the order. `menu_model` says what the menu has by itself; this file changes the finished menu just before it opens, so what
//! an entry does stays where it was. There is one layout for a selection and one for the empty part of a folder ([`Kind`]).
//!
//! Every row has a name that stays the same in every language and version: a row of the model its [`Slot`], a quick action
//! `quick.<icon>`, a command the user added `cmd.<registry id>`, another program's entry `app.<its title>`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use gpui_kit::assets::IconName as L;
use gpui_kit::*;

use crate::fluent_menu::{self, Item, Menu, MenuIcon, Pending, Sub};
use crate::menu_model::{MORE_TOOLS, MenuPlace, Slot, Targets, places};
use crate::registry::{Category, CommandSpec, Places};
use crate::settings::{MenuLayout, MenuPrefs, Settings};
use crate::t;

/// A dividing line in [`MenuLayout::order`].
pub const SEP: &str = "-";
/// The submenu "More tools".
pub const TOOLS: &str = "group.tools";
/// The row "Show more options": always the last one.
pub const MORE: &str = "More";
const CMD: &str = "cmd.";
const APP: &str = "app.";
/// How many of the other programs' entries are remembered for the settings page.
const MOST_APPS: usize = 300;

/// Which menu: the one of selected files and folders, or the one of the folder's empty part.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Kind {
    #[default]
    Items,
    Background,
}

impl Kind {
    pub fn layout(self, m: &MenuPrefs) -> &MenuLayout {
        match self {
            Kind::Items => &m.items,
            Kind::Background => &m.background,
        }
    }
    fn layout_mut(self, m: &mut MenuPrefs) -> &mut MenuLayout {
        match self {
            Kind::Items => &mut m.items,
            Kind::Background => &mut m.background,
        }
    }
    fn targets(self) -> Targets {
        match self {
            Kind::Items => Targets::ITEMS,
            Kind::Background => Targets::BACKGROUND,
        }
    }
}

impl MenuLayout {
    pub fn hides(&self, id: &str) -> bool {
        self.hidden.iter().any(|h| h == id)
    }
    pub fn has_added(&self, id: &str) -> bool {
        self.added.iter().any(|a| a == id)
    }
    /// Takes `id` out of the menu. (A command the user added is simply not added any more.)
    fn remove(&mut self, id: &str) {
        self.added.retain(|a| a != id);
        if id.starts_with(CMD) {
            self.order.retain(|o| o != id);
        } else if !self.hides(id) {
            self.hidden.push(id.to_string());
        }
    }
    /// Puts a row that was taken out back where it was.
    fn restore(&mut self, id: &str) {
        self.hidden.retain(|h| h != id);
    }
    /// Puts `id` in the menu itself: a command, or a row that stands in a submenu otherwise.
    fn add(&mut self, id: &str) {
        self.restore(id);
        if !self.has_added(id) {
            self.added.push(id.to_string());
        }
    }
}

// ---------------------------------------------------------------- names

pub fn slot_id(slot: Slot) -> String {
    match slot {
        // (one row with two faces)
        Slot::Unpin => "Pin".into(),
        s => format!("{s:?}"),
    }
}

pub fn quick_id(icon: L) -> String {
    format!("quick.{icon:?}")
}

/// The title of another program's entry without what it quotes: `Add to "photos.rar"` names the selection, not the entry.
fn plain(label: &str) -> String {
    let (mut out, mut inside) = (String::new(), false);
    for c in label.chars() {
        match c {
            '"' | '“' | '”' | '„' | '«' | '»' => {
                if !inside {
                    out.push_str("\"…\"");
                }
                inside = !inside;
            }
            _ if inside => {}
            c => out.push(c),
        }
    }
    out
}

fn app_id(label: &str) -> String {
    format!("{APP}{}", crate::ctx_menu::same_title(&plain(label)))
}

// ---------------------------------------------------------------- the menu that opens

enum Key {
    Sep,
    Id(String),
    Other,
}

/// `items` in the user's `order`. A row the order does not name (new in this version, or without a name) stays behind the row it
/// stood behind; the lines between the named rows are the order's.
fn arrange<T>(items: Vec<T>, order: &[String], key: impl Fn(&T) -> Key, sep: impl Fn() -> T) -> Vec<T> {
    if order.is_empty() {
        return items;
    }
    let mut lead: Vec<T> = Vec::new();
    let mut runs: Vec<(String, Vec<T>)> = Vec::new();
    // a line of the menu's own is kept only beside a row the order does not name
    let (mut line, mut after_other) = (false, false);
    for it in items {
        match key(&it) {
            Key::Sep => line = true,
            Key::Id(id) if order.contains(&id) => {
                if line && after_other {
                    runs.last_mut().map_or(&mut lead, |r| &mut r.1).push(sep());
                }
                runs.push((id, vec![it]));
                (line, after_other) = (false, false);
            }
            _ => {
                let to = runs.last_mut().map_or(&mut lead, |r| &mut r.1);
                if line {
                    to.push(sep());
                }
                to.push(it);
                (line, after_other) = (false, true);
            }
        }
    }
    let mut out = lead;
    for o in order {
        if o == SEP {
            out.push(sep());
        }
        for (_, rows) in runs.iter_mut().filter(|(id, _)| id == o) {
            out.append(rows);
        }
    }
    out
}

/// Makes `menu` (as leaf has it) the user's.
pub fn apply(menu: &mut Menu, kind: Kind, cx: &App) {
    let prefs = &cx.global::<Settings>().menu;
    let layout = kind.layout(prefs);
    let added = layout.added.iter().filter_map(|id| command(id)).filter(|c| c.available(cx)).map(command_item).collect();
    shape(menu, layout, prefs.quick_row, added);
}

fn shape(menu: &mut Menu, l: &MenuLayout, quick_row: bool, added: Vec<Item>) {
    if *l == MenuLayout::default() {
        return;
    }
    if quick_row {
        menu.quick.retain(|q| !l.hides(&quick_id(q.icon)));
        menu.quick.sort_by_key(|q| l.order.iter().position(|o| *o == quick_id(q.icon)).unwrap_or(usize::MAX));
    } else {
        let mut rows = fluent_menu::quick_rows(std::mem::take(&mut menu.quick), !menu.items.is_empty());
        rows.append(&mut menu.items);
        menu.items = rows;
    }
    let off = |i: &Item| i.id().is_some_and(|id| l.hides(id));
    let mut out = Vec::with_capacity(menu.items.len() + added.len() + 1);
    for it in std::mem::take(&mut menu.items) {
        if it.id() == Some(TOOLS)
            && let Item::Sub { label, icon, items: Sub::Items(kids), .. } = &it
        {
            let (up, stay): (Vec<Item>, Vec<Item>) = kids.iter().filter(|k| !off(k)).cloned().partition(|k| k.id().is_some_and(|id| l.has_added(id)));
            out.extend(up);
            if !off(&it) {
                match stay.len() {
                    0 => {}
                    1 => out.extend(stay),
                    _ => out.push(Item::sub(label.clone(), icon.clone(), stay).with_id(TOOLS)),
                }
            }
        } else if !off(&it) {
            out.push(it);
        }
    }
    if !added.is_empty() {
        out.push(Item::Separator);
        out.extend(added);
    }
    let key = |i: &Item| match (i, i.id()) {
        (Item::Separator, _) => Key::Sep,
        (_, Some(id)) => Key::Id(id.to_string()),
        _ => Key::Other,
    };
    menu.items = arrange(out, &l.order, key, || Item::Separator);
}

fn command(id: &str) -> Option<&'static CommandSpec> {
    let id = id.strip_prefix(CMD)?;
    crate::registry::all().find(|c| c.id == id)
}

/// A title as a row of the menu has it.
fn command_label(c: &CommandSpec) -> String {
    // (the user's own action has the name they gave it)
    if c.custom.is_empty() { crate::i18n::t(c.title).to_string() } else { c.custom.to_string() }
}

fn command_item(c: &'static CommandSpec) -> Item {
    let item = Item::action(command_label(c), MenuIcon::Lucide(c.icon), move |w: &mut Window, cx: &mut App| w.dispatch_action(c.make_action(), cx));
    let keys = c.shown_keys();
    let item = if keys.is_empty() { item } else { item.hint_exact(keys) };
    item.with_id(format!("{CMD}{}", c.id))
}

/// The other programs' entries, which arrive after the menu is open.
pub struct Late {
    /// The ones that stand in the menu itself, in the order they were put there.
    pub pinned: Vec<Item>,
    /// The others.
    pub rest: Pending,
}

/// Names the other programs' entries, remembers them for the settings page and leaves out the ones that were removed.
pub fn split_apps(all: Pending, kind: Kind, cx: &mut App) -> Late {
    let Pending::Ready(all) = all else { return Late { pinned: Vec::new(), rest: all } };
    let all: Vec<Item> = all.iter().map(|i| match i.label() { Some(l) if i.id().is_none() => i.clone().with_id(app_id(&l)), _ => i.clone() }).collect();
    note(&all, kind, cx);
    let (pinned, rest) = sort_apps(all, kind.layout(&cx.global::<Settings>().menu));
    Late { pinned, rest: Pending::Ready(std::rc::Rc::new(rest)) }
}

fn sort_apps(all: Vec<Item>, l: &MenuLayout) -> (Vec<Item>, Vec<Item>) {
    let shown = all.into_iter().filter(|i| !i.id().is_some_and(|id| l.hides(id)));
    let (mut pinned, rest): (Vec<Item>, Vec<Item>) = shown.partition(|i| i.id().is_some_and(|id| l.has_added(id)));
    pinned.sort_by_key(|i| l.added.iter().position(|a| Some(a.as_str()) == i.id()));
    (pinned, fluent_menu::tidy(rest))
}

/// Whether "Show more options" was taken out.
pub fn without_more(kind: Kind, cx: &App) -> bool {
    kind.layout(&cx.global::<Settings>().menu).hides(MORE)
}

// ---------------------------------------------------------------- the other programs' entries seen so far

#[derive(Clone, Default, PartialEq, Debug)]
struct Seen {
    label: String,
    items: bool,
    background: bool,
}

impl Seen {
    fn at(&self, kind: Kind) -> bool {
        match kind {
            Kind::Items => self.items,
            Kind::Background => self.background,
        }
    }
}

type SeenMap = BTreeMap<String, Seen>;
static SEEN: Mutex<Option<SeenMap>> = Mutex::new(None);

/// Their icons, as far as this run has seen them.
#[derive(Default)]
struct AppIcons(HashMap<String, Arc<RenderImage>>);
impl Global for AppIcons {}

fn seen_file() -> Option<std::path::PathBuf> {
    crate::settings::app_dir().map(|d| d.join("menu-programs.txt"))
}

/// One line for each entry: `i`, `b` or `ib` (which menus have it), a tab, the title.
fn read_seen(text: &str) -> SeenMap {
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(_, label)| !label.is_empty())
        .take(MOST_APPS)
        .map(|(at, label)| (app_id(label), Seen { label: label.to_string(), items: at.contains('i'), background: at.contains('b') }))
        .collect()
}

fn write_seen(map: &SeenMap) -> String {
    map.values().map(|s| format!("{}{}\t{}\n", if s.items { "i" } else { "" }, if s.background { "b" } else { "" }, s.label)).collect()
}

fn seen() -> MutexGuard<'static, Option<SeenMap>> {
    let mut g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(seen_file().and_then(|f| std::fs::read_to_string(f).ok()).map(|t| read_seen(&t)).unwrap_or_default());
    }
    g
}

/// Whether something new was in `items`.
fn note_in(map: &mut SeenMap, items: &[Item], kind: Kind) -> bool {
    let mut new = false;
    for (id, label) in items.iter().filter_map(|i| Some((i.id()?, i.label()?))) {
        if !id.starts_with(APP) || (!map.contains_key(id) && map.len() >= MOST_APPS) {
            continue;
        }
        let s = map.entry(id.to_string()).or_insert_with(|| Seen { label: plain(&label).replace(['\t', '\n', '\r'], " "), ..Default::default() });
        let at = match kind {
            Kind::Items => &mut s.items,
            Kind::Background => &mut s.background,
        };
        new |= !std::mem::replace(at, true);
    }
    new
}

fn note(items: &[Item], kind: Kind, cx: &mut App) {
    for i in items {
        if let (Some(id), Some(MenuIcon::Image(img))) = (i.id(), i.icon()) {
            cx.default_global::<AppIcons>().0.insert(id.to_string(), img);
        }
    }
    let text = {
        let mut g = seen();
        let map = g.get_or_insert_default();
        if !note_in(map, items, kind) {
            return;
        }
        write_seen(map)
    };
    if let Some(f) = seen_file() {
        std::thread::spawn(move || {
            if let Err(e) = std::fs::write(&f, text) {
                log::warn!("menu: {}: {e}", f.display());
            }
        });
    }
}

// ---------------------------------------------------------------- the settings page

/// A row of the menu as the settings page shows it.
#[derive(Clone)]
pub struct Line {
    pub id: String,
    pub label: String,
    pub icon: MenuIcon,
    /// When it is there, if not always ("pictures"); else its shortcut.
    pub note: String,
    /// It was taken out.
    pub off: bool,
    /// The user put it in the menu itself.
    pub added: bool,
    pub kids: Vec<Line>,
}

impl Line {
    fn new(id: impl Into<String>, label: impl Into<String>, icon: MenuIcon, l: &MenuLayout) -> Self {
        let id = id.into();
        Line { off: l.hides(&id), added: l.has_added(&id), id, label: label.into(), icon, note: String::new(), kids: Vec::new() }
    }
    fn sep() -> Self {
        Line { id: SEP.into(), label: String::new(), icon: MenuIcon::None, note: String::new(), off: false, added: false, kids: Vec::new() }
    }
    pub fn is_sep(&self) -> bool {
        self.id == SEP
    }
}

/// When a row that is not always there is there.
fn only_for(slot: Slot) -> &'static str {
    match slot {
        Slot::RotateRight | Slot::RotateLeft | Slot::Wallpaper => t!("pictures"),
        Slot::RunAdmin => t!("programs"),
        Slot::InstallFont => t!("fonts"),
        Slot::Extract => t!("archives"),
        Slot::ConvertVideo => t!("Blu-ray, .m2ts"),
        Slot::RemoveMetadata => t!("pictures, documents, media"),
        Slot::MountImage | Slot::EjectImage => t!("disc images"),
        Slot::OpenOtherPane | Slot::CopyToPane | Slot::MoveToPane => t!("two panes"),
        Slot::OpenLocation => t!("search results"),
        Slot::BulkRename => t!("several items"),
        Slot::OpenNewTab | Slot::OpenNewWindow => t!("folders"),
        Slot::OpenWith => t!("files"),
        Slot::Undo | Slot::Redo => t!("when there is something"),
        Slot::OrganizeFolder => t!("folders with rules"),
        Slot::YourActions => t!("when you have some"),
        _ => "",
    }
}

/// The rows leaf makes outside the model.
fn extras(kind: Kind, cx: &App) -> Vec<(String, &'static str, L)> {
    let mut v: Vec<(String, &'static str, L)> = Vec::new();
    match kind {
        Kind::Items => {
            if crate::review_view::enabled(cx) {
                v.push(("who".into(), t!("Which session changed this?"), L::Brain));
            }
            v.push(("cloud.keep".into(), t!("Always keep on this device"), L::CircleCheck));
            v.push(("cloud.free".into(), t!("Free up space"), L::Cloud));
        }
        Kind::Background => {}
    }
    v
}

fn quicks(kind: Kind) -> Vec<(L, &'static str)> {
    match kind {
        Kind::Items => vec![
            (L::Scissors, t!("Cut")),
            (L::Copy, t!("Copy")),
            (L::ClipboardPaste, t!("Paste")),
            (L::TextCursorInput, t!("Rename")),
            (L::Share2, t!("Share")),
            (L::Trash, t!("Delete")),
            (L::Wrench, t!("Properties")),
        ],
        Kind::Background => vec![(L::ClipboardPaste, t!("Paste")), (L::Wrench, t!("Properties"))],
    }
}

/// Every row this menu can have, in the user's order, the removed ones marked. Without the other programs' entries and without "Show
/// more options", which always stand at the end.
pub fn lines(kind: Kind, cx: &App) -> Vec<Line> {
    let s = cx.global::<Settings>();
    let mut m = s.menu.clone();
    unswitch(&mut m);
    let l = kind.layout(&m);
    let off_modules = crate::modules::off_mask(s);
    let mut out: Vec<Line> = quicks(kind).into_iter().map(|(icon, label)| Line::new(quick_id(icon), label, MenuIcon::Lucide(icon), l)).collect();
    let mut rows: Vec<&'static MenuPlace> = places()
        .filter(|p| p.targets.meets(kind.targets()) && !matches!(p.slot, Slot::Unpin | Slot::More))
        .filter(|p| crate::modules::of_slot(p.slot).is_none_or(|m| !crate::modules::is_off(off_modules, m)))
        .collect();
    rows.sort_by_key(|p| (p.section.block(), p.order));
    let line = |p: &MenuPlace| {
        let note = match only_for(p.slot) {
            "" => crate::registry::menu_keys(p.hint).unwrap_or_default(),
            when => when.to_string(),
        };
        Line { note, ..Line::new(slot_id(p.slot), crate::i18n::t(p.label), MenuIcon::Lucide(p.icon), l) }
    };
    let (grouped, plain): (Vec<&MenuPlace>, Vec<&MenuPlace>) = rows.into_iter().partition(|p| p.group.is_some());
    let (up, kids): (Vec<Line>, Vec<Line>) = grouped.into_iter().map(line).partition(|k| k.added);
    let mut tools = Some((up, kids));
    for block in 0..=5u8 {
        let mut mine: Vec<Line> = plain.iter().filter(|p| p.section.block() == block).map(|p| line(p)).collect();
        if block == crate::menu_model::TOOLS_BLOCK
            && let Some((up, kids)) = tools.take()
        {
            mine.extend(up);
            if !kids.is_empty() {
                mine.push(Line { kids, ..Line::new(TOOLS, crate::i18n::t(MORE_TOOLS.label), MenuIcon::Lucide(MORE_TOOLS.icon), l) });
            }
        }
        if !mine.is_empty() {
            out.push(Line::sep());
            out.extend(mine);
        }
    }
    let more: Vec<Line> = extras(kind, cx).into_iter().map(|(id, label, icon)| Line::new(id, label, MenuIcon::Lucide(icon), l)).collect();
    if !more.is_empty() {
        out.push(Line::sep());
        out.extend(more.into_iter().map(|x| if x.id.starts_with("cloud.") { Line { note: t!("cloud folders").into(), ..x } } else { x }));
    }
    let commands: Vec<Line> = l
        .added
        .iter()
        .filter_map(|id| command(id))
        .map(|c| Line { note: c.shown_keys(), ..Line::new(format!("{CMD}{}", c.id), command_label(c), MenuIcon::Lucide(c.icon), l) })
        .collect();
    if !commands.is_empty() {
        out.push(Line::sep());
        out.extend(commands);
    }
    arrange(out, &l.order, |x| if x.is_sep() { Key::Sep } else { Key::Id(x.id.clone()) }, Line::sep)
}

/// The other programs' entries that were seen in this menu: the pinned ones first, then by title.
pub fn apps(kind: Kind, cx: &App) -> Vec<Line> {
    let l = kind.layout(&cx.global::<Settings>().menu);
    let icons = cx.try_global::<AppIcons>();
    let mut out: Vec<Line> = seen()
        .iter()
        .flatten()
        .filter(|(_, s)| s.at(kind))
        .map(|(id, s)| {
            let icon = icons.and_then(|i| i.0.get(id)).cloned().map_or(MenuIcon::Lucide(L::AppWindow), MenuIcon::Image);
            Line::new(id.clone(), s.label.clone(), icon, l)
        })
        .collect();
    out.sort_by_key(|x| (l.added.iter().position(|a| *a == x.id).unwrap_or(usize::MAX), x.label.to_lowercase()));
    out
}

/// Commands the user can put in this menu: every one of the palette that it does not have already.
pub fn addable(kind: Kind, words: &[String], cx: &App) -> Vec<&'static CommandSpec> {
    // (what the quick actions do)
    let quick: &[&str] = match kind {
        Kind::Items => &["CutItems", "CopyItems", "PasteItems", "RenameItem", "DeleteItems", "Properties"],
        Kind::Background => &["PasteItems", "Properties"],
    };
    let l = kind.layout(&cx.global::<Settings>().menu);
    let mut out: Vec<&'static CommandSpec> = crate::registry::all()
        .filter(|c| c.places.contains(Places::PALETTE) || !c.custom.is_empty())
        .filter(|c| c.available(cx) && !quick.contains(&c.id) && !c.menu.iter().any(|p| p.targets.meets(kind.targets())))
        .filter(|c| !l.has_added(&format!("{CMD}{}", c.id)) && crate::features_page::matches(c, words))
        .collect();
    out.sort_by_key(|c| match c.category {
        Category::Custom => 0,
        Category::Files => 1,
        Category::CopyPath => 2,
        Category::Tools => 3,
        _ => 4,
    });
    out
}

/// The switches the menu had before this page: what they took out is taken out of both layouts, and they are on again.
fn unswitch(m: &mut MenuPrefs) {
    for sw in crate::menu_model::switches().into_iter().filter(|sw| !m.get(sw.key)).collect::<Vec<_>>() {
        for id in places().filter(|p| p.switch == Some(sw)).map(|p| slot_id(p.slot)) {
            for l in [&mut m.items, &mut m.background] {
                if !l.hides(&id) {
                    l.hidden.push(id.clone());
                }
            }
        }
        m.set(sw.key, true);
    }
}

fn change(cx: &mut App, kind: Kind, f: impl FnOnce(&mut MenuLayout)) {
    crate::settings::update(cx, |s| {
        unswitch(&mut s.menu);
        f(kind.layout_mut(&mut s.menu));
    });
}

pub fn remove(cx: &mut App, kind: Kind, id: &str) {
    change(cx, kind, |l| l.remove(id));
}

pub fn restore(cx: &mut App, kind: Kind, id: &str) {
    change(cx, kind, |l| l.restore(id));
}

pub fn add(cx: &mut App, kind: Kind, id: &str) {
    change(cx, kind, |l| l.add(id));
}

pub fn add_command(cx: &mut App, kind: Kind, c: &CommandSpec) {
    add(cx, kind, &format!("{CMD}{}", c.id));
}

/// Back into the submenu it came from.
pub fn put_back(cx: &mut App, kind: Kind, id: &str) {
    change(cx, kind, |l| {
        l.added.retain(|a| a != id);
        l.order.retain(|o| o != id);
    });
}

pub fn reset(cx: &mut App, kind: Kind) {
    change(cx, kind, |l| *l = MenuLayout::default());
}

fn moved(mut order: Vec<String>, from: usize, to: usize) -> Vec<String> {
    if from < order.len() && to < order.len() {
        let x = order.remove(from);
        order.insert(to, x);
    }
    order
}

/// Moves line `from` of [`lines`] to where line `to` stands.
pub fn move_line(cx: &mut App, kind: Kind, from: usize, to: usize) {
    let order = moved(lines(kind, cx).into_iter().map(|x| x.id).collect(), from, to);
    change(cx, kind, |l| l.order = order);
}

pub fn remove_divider(cx: &mut App, kind: Kind, at: usize) {
    let mut order: Vec<String> = lines(kind, cx).into_iter().map(|x| x.id).collect();
    if order.get(at).is_some_and(|x| x == SEP) {
        order.remove(at);
        change(cx, kind, |l| l.order = order);
    }
}

/// A new dividing line, above the last row (a line at the very end would not be drawn).
pub fn add_divider(cx: &mut App, kind: Kind) {
    let all = lines(kind, cx);
    let at = all.iter().rposition(|x| !x.off && !x.is_sep()).unwrap_or(all.len());
    let mut order: Vec<String> = all.into_iter().map(|x| x.id).collect();
    order.insert(at, SEP.into());
    change(cx, kind, |l| l.order = order);
}

// ---------------------------------------------------------------- a right click on a row of the open menu

/// The small menu for the row `id` of the open menu; `inside`: the row stands in a submenu.
pub fn row_menu(kind: Kind, id: SharedString, label: SharedString, inside: bool, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let pinned = kind.layout(&cx.global::<Settings>().menu).has_added(&id);
    let icon = MenuIcon::Lucide;
    let mut items = vec![Item::action(label, MenuIcon::None, |_, _| {}).enabled(false), Item::Separator];
    let i = id.clone();
    items.push(Item::action(t!("Remove from this menu"), icon(L::X), move |_, cx| remove(cx, kind, &i)));
    if inside {
        let i = id.clone();
        items.push(Item::action(t!("Show in the menu itself"), icon(L::Pin), move |_, cx| add(cx, kind, &i)));
    } else if pinned && !id.starts_with(CMD) {
        let i = id.clone();
        items.push(Item::action(t!("Back into its submenu"), icon(L::PinOff), move |_, cx| put_back(cx, kind, &i)));
    }
    items.push(Item::Separator);
    items.push(Item::action(t!("Edit this menu…"), icon(L::Settings), move |_, cx| crate::menu_page::open(kind, cx)));
    fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
}

#[cfg(test)]
mod tests {
    // (by name: `super::*` would bring GPUI's own `test` along)
    use super::{Kind, L, SeenMap, TOOLS, app_id, moved, note_in, quick_id, read_seen, shape, sort_apps, unswitch, write_seen};
    use crate::fluent_menu::{self, Item, Menu, MenuIcon, Quick, Sub};
    use crate::settings::{MenuLayout, MenuPrefs};

    fn row(id: &str) -> Item {
        Item::action(id.to_string(), MenuIcon::None, |_, _| {}).with_id(id.to_string())
    }

    fn text(items: &[Item]) -> String {
        let one = |i: &Item| match i {
            Item::Separator => "-".to_string(),
            Item::Sub { items: Sub::Items(k), label, .. } => format!("{label}({})", k.iter().filter_map(|i| i.label()).map(|l| l.to_string()).collect::<Vec<_>>().join(",")),
            i => i.label().unwrap().to_string(),
        };
        fluent_menu::tidy(items.to_vec()).iter().map(one).collect::<Vec<_>>().join(" ")
    }

    fn strings(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn menu() -> Menu {
        let tools = Item::sub("Tools", MenuIcon::None, vec![row("disk"), row("sync"), row("alias")]).with_id(TOOLS);
        Menu { quick: vec![], items: vec![row("open"), row("tab"), Item::Separator, row("copy"), row("pin"), Item::Separator, tools] }
    }

    fn shaped(l: MenuLayout, added: Vec<Item>) -> String {
        let mut m = menu();
        shape(&mut m, &l, true, added);
        text(&m.items)
    }

    #[test]
    fn rows_go_and_come() {
        assert_eq!(shaped(MenuLayout::default(), vec![]), "open tab - copy pin - Tools(disk,sync,alias)");
        // the line above and below a removed block becomes one
        assert_eq!(shaped(MenuLayout { hidden: strings("copy pin"), ..Default::default() }, vec![]), "open tab - Tools(disk,sync,alias)");
        // out of the submenu into the menu; a submenu of one row is that row
        assert_eq!(shaped(MenuLayout { added: strings("sync"), ..Default::default() }, vec![]), "open tab - copy pin - sync Tools(disk,alias)");
        assert_eq!(shaped(MenuLayout { added: strings("sync"), hidden: strings("disk"), ..Default::default() }, vec![]), "open tab - copy pin - sync alias");
        assert_eq!(shaped(MenuLayout { added: strings("cmd.x"), hidden: vec![TOOLS.into()], ..Default::default() }, vec![row("cmd.x")]), "open tab - copy pin - cmd.x");
    }

    #[test]
    fn the_order_is_the_users_and_a_new_row_stays_beside_its_neighbour() {
        let l = |o: &str| MenuLayout { order: strings(o), ..Default::default() };
        assert_eq!(shaped(l("group.tools copy - pin open tab"), vec![]), "Tools(disk,sync,alias) copy - pin open tab");
        // "pin" is not in the order (a row a later version brought): it follows "copy" as it did
        assert_eq!(shaped(l("copy - open tab group.tools"), vec![]), "copy pin - open tab Tools(disk,sync,alias)");
        // rows of the order that this menu does not have leave nothing behind, not even a second line
        assert_eq!(shaped(l("open - gone - copy tab pin - group.tools"), vec![]), "open - copy tab pin - Tools(disk,sync,alias)");
    }

    #[test]
    fn quick_actions_can_go_too_as_icons_and_as_rows() {
        let quick = || vec![Quick::new(L::Scissors, "Cut  (Ctrl+X)", true, |_, _| {}), Quick::new(L::Copy, "Copy  (Ctrl+C)", true, |_, _| {})];
        let l = MenuLayout { hidden: vec![quick_id(L::Scissors)], ..Default::default() };
        let mut m = Menu { quick: quick(), items: vec![row("open")] };
        shape(&mut m, &l, true, vec![]);
        assert_eq!((m.quick.len(), text(&m.items).as_str()), (1, "open"));
        let mut m = Menu { quick: quick(), items: vec![row("open")] };
        shape(&mut m, &l, false, vec![]);
        assert_eq!((m.quick.len(), text(&m.items).as_str()), (0, "Copy - open"));
    }

    #[test]
    fn another_programs_entry_keeps_its_name_whatever_is_selected() {
        assert_eq!(app_id("Add to \"photos.rar\""), app_id("Add to \"x.rar\""));
        assert_eq!(app_id("Zu „a.zip“ hinzufügen"), app_id("Zu „b.zip“ hinzufügen"));
        assert_ne!(app_id("Open with Zed"), app_id("WinRAR"));
        let l = MenuLayout { hidden: vec![app_id("WinRAR")], added: vec![app_id("VLC"), app_id("Open with Zed")], ..Default::default() };
        let all: Vec<Item> = ["WinRAR", "Open with Zed", "TreeSize", "VLC"].iter().map(|n| row(n).with_id(app_id(n))).collect();
        let (pinned, rest) = sort_apps(all, &l);
        assert_eq!((text(&pinned).as_str(), text(&rest).as_str()), ("VLC Open with Zed", "TreeSize"));
    }

    #[test]
    fn what_was_seen_is_read_back() {
        let mut map = SeenMap::new();
        let zed = [row("Open with Zed").with_id(app_id("Open with Zed"))];
        assert!(note_in(&mut map, &zed, Kind::Items));
        assert!(!note_in(&mut map, &zed, Kind::Items), "nothing new the second time");
        assert!(note_in(&mut map, &zed, Kind::Background));
        // (leaf's own rows are not another program's)
        assert!(!note_in(&mut map, &[row("open")], Kind::Items));
        assert_eq!(read_seen(&write_seen(&map)), map);
    }

    #[test]
    fn the_old_switches_become_removed_rows() {
        let mut m = MenuPrefs { tags: false, pin: false, ..Default::default() };
        unswitch(&mut m);
        assert!(m.tags && m.pin);
        assert!(m.items.hides("Tags") && m.items.hides("Pin") && m.background.hides("Pin"));
        let before = m.clone();
        unswitch(&mut m);
        assert_eq!(m, before);
    }

    #[test]
    fn a_row_dropped_on_another_takes_its_place() {
        assert_eq!(moved(strings("a b c d"), 0, 2), strings("b c a d"));
        assert_eq!(moved(strings("a b c d"), 3, 1), strings("a d b c"));
        assert_eq!(moved(strings("a b"), 5, 1), strings("a b"));
    }

    #[test]
    fn the_layout_survives_the_settings_file() {
        let mut m = MenuPrefs::default();
        assert!(!toml::to_string(&m).unwrap().contains("[items]"), "an untouched layout is not written");
        m.items = MenuLayout { hidden: strings("Shelf"), added: strings("cmd.NewTab"), order: strings("Open - Shelf") };
        assert_eq!(toml::from_str::<MenuPrefs>(&toml::to_string(&m).unwrap()).unwrap(), m);
    }
}
