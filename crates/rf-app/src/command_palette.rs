//! Command palette (Ctrl+Shift+P / F1): fuzzy-filter every command and the folders visited before (`folder_history`, unless
//! `palette_folder_history` is off), or type a path to jump. Opened by Ctrl+P (`SearchFolderHistory`) it lists past folders only;
//! opened by Ctrl+Shift+A (`SearchTabs`) the window's open tabs and the ones closed recently (issue 79, as FilePilot's tab search).

use std::path::PathBuf;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::theme::{self, Palette};

use crate::registry::CommandSpec;

type Cmd = &'static CommandSpec;

/// What there is to act on, read when the palette opens: a command that would do nothing now is drawn grey.
#[derive(Clone, Copy, Default, Debug)]
pub struct Now {
    pub undo: bool,
    pub redo: bool,
    /// A file list (or Home) is shown: the fields below say something about it. Other pages have selections of their own.
    pub list: bool,
    /// The list has items.
    pub items: bool,
    pub selected: bool,
    /// There is one item Rename would open, or several for the bulk rename.
    pub renamable: bool,
    pub dual: bool,
    /// Something to paste; files, for "Paste as shortcut".
    pub paste: bool,
    pub paste_files: bool,
}

/// Whether the command `id` has nothing to do.
fn idle(id: &str, now: &Now) -> bool {
    match id {
        "Undo" => !now.undo,
        "Redo" => !now.redo,
        _ if !now.list => false,
        "CopyItems" | "CutItems" | "DeleteItems" | "DeletePermanently" | "DuplicateItems" | "AddToShelf" | "AddToBasket" | "RemoveFromBasket" | "SendToDevice"
        | "OpenWith" | "RotateLeft" | "RotateRight" | "MountImage" | "EjectImage" | "ProtectFromAgents" | "AllowAgentsHere" => !now.selected,
        "CopyToOtherPane" | "MoveToOtherPane" => !(now.dual && now.selected),
        "RenameItem" => !now.renamable,
        "SelectAll" | "InvertSelection" | "ToggleSelection" => !now.items,
        "PasteItems" | "PasteIntoSelected" => !now.paste,
        "PasteShortcut" => !now.paste_files,
        _ => false,
    }
}

/// The palette's commands, from the registry (its order).
fn commands() -> Vec<Cmd> {
    crate::registry::palette().collect()
}
pub enum PaletteEvent {
    Dismiss,
    Run(Box<dyn Action>),
    Navigate(PathBuf),
    /// A tab of the tab search: an open one to switch to, or a closed one to open again (`TabEntry::id`).
    Tab { closed: bool, id: usize },
}

/// One tab the tab search lists.
#[derive(Clone, Debug, PartialEq)]
pub struct TabEntry {
    pub label: String,
    /// The tab's place, written out (its path), matched as well.
    pub detail: String,
    pub closed: bool,
    /// The open tab's index in the window, or the closed one's in the window's list of closed tabs.
    pub id: usize,
}

impl EventEmitter<PaletteEvent> for CommandPalette {}

/// What the palette lists.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PaletteMode {
    /// Commands, and past folders once something is typed (when the setting allows).
    Commands { with_folders: bool },
    /// Past folders only (Ctrl+P).
    Folders,
    /// The window's tabs, open and recently closed (Ctrl+Shift+A).
    Tabs,
    /// The git worktrees of the open repository (the rows are `TabEntry`s: the branch and the folder).
    Worktrees,
}

/// One row under the typed path's row.
#[derive(Clone, Debug, PartialEq)]
enum Row {
    /// An index into `cmds`.
    Cmd(usize),
    Folder(PathBuf),
    /// An index into `tabs`.
    Tab(usize),
    /// An index into the guide's topics (`guide_topics::TOPICS`): "How do I: ...".
    Guide(usize),
    /// An index into `ext` (a command an extension registered).
    Ext(usize),
}

/// How many rows are listed under the typed path's row.
const VISIBLE: usize = 12;
/// At most this many guide topics under the commands.
const GUIDE_ROWS: usize = 3;
/// At most this many past folders among the commands (the folder-only mode lists [`VISIBLE`]).
const FOLDERS_AMONG_COMMANDS: usize = 5;

pub struct CommandPalette {
    input: Entity<InputState>,
    mode: PaletteMode,
    cmds: Vec<Cmd>,
    folders: Vec<crate::folder_history::Visit>,
    tabs: Vec<TabEntry>,
    /// The extensions' commands (empty in a normal build): id, title, icon, keys.
    ext: Vec<(String, String, L, String)>,
    /// What matches the query, best first (plus an optional path row at the top).
    filtered: Vec<Row>,
    path: Option<PathBuf>,
    selected: usize,
    now: Now,
    _sub: Subscription,
}

/// How well `label` matches the lowercase query `q`: a substring (earlier is better), else its letters in order (fewer gaps is
/// better); `None` when it does not match.
pub(crate) fn score(label: &str, q: &str) -> Option<i32> {
    if q.is_empty() {
        return Some(0);
    }
    let l = label.to_lowercase();
    if let Some(i) = l.find(q) {
        return Some(100 - i as i32);
    }
    // subsequence match ("ykl" → "yeni klasör")
    let mut it = l.chars();
    let mut gaps = 0;
    for qc in q.chars() {
        let mut found = false;
        for c in it.by_ref() {
            if c == qc {
                found = true;
                break;
            }
            gaps += 1;
        }
        if !found {
            return None;
        }
    }
    Some(50 - gaps)
}

/// How well a command fits `q`, to sort by: its title holding the words beats a keyword holding them, which beats a title that
/// only has the letters in order.
fn command_score(title: &str, keywords: &[&str], q: &str) -> Option<(u8, i32)> {
    let in_title = score(title, q);
    if q.is_empty() || title.to_lowercase().contains(q) {
        return in_title.map(|s| (2, s));
    }
    let in_keyword = keywords.iter().filter_map(|k| k.to_lowercase().find(q).map(|i| 100 - i as i32)).max();
    in_keyword.map(|s| (1, s)).or_else(|| in_title.map(|s| (0, s)))
}

fn as_path(q: &str) -> Option<PathBuf> {
    let t = q.trim().trim_matches('"');
    if rf_core::tilde::is_home(t) {
        return Some(PathBuf::from(rf_core::tilde::expand(t).into_owned()));
    }
    let looks = t.len() >= 2 && (t.as_bytes()[1] == b':' || t.starts_with("\\\\") || t.starts_with('%') || (!cfg!(windows) && t.starts_with('/')));
    looks.then(|| PathBuf::from(t))
}

/// The rows matching `query`, best first. Commands: every one while nothing is typed; past folders join them once something is
/// typed (at most [`FOLDERS_AMONG_COMMANDS`], a command first when both match as well). Folder mode: past folders only.
/// The tabs matching `q` (lower case), best first; every tab, open ones first, while nothing is typed.
fn filter_tabs(tabs: &[TabEntry], q: &str) -> Vec<Row> {
    let mut by: Vec<(i32, usize)> = tabs
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let s = score(&t.label, q).map(|s| s + 10).into_iter().chain(score(&t.detail, q)).max()?;
            Some((s - if t.closed { 1 } else { 0 }, i))
        })
        .collect();
    by.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    by.into_iter().map(|(_, i)| Row::Tab(i)).collect()
}

fn filter(mode: PaletteMode, cmds: &[Cmd], folders: &[crate::folder_history::Visit], query: &str) -> Vec<Row> {
    let q = query.trim().to_lowercase();
    let cmds = if matches!(mode, PaletteMode::Folders | PaletteMode::Tabs) { &[][..] } else { cmds };
    let mut ranked: Vec<((u8, i32), usize)> = cmds.iter().enumerate().filter_map(|(i, c)| command_score(crate::i18n::t(c.title), c.keywords, &q).map(|s| (s, i))).collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let by_cmd: Vec<(i32, usize)> = ranked.into_iter().map(|((_, s), i)| (s, i)).collect();
    let by_folder: Vec<(i32, PathBuf)> = match mode {
        PaletteMode::Commands { with_folders: true } if !q.is_empty() => {
            crate::folder_history::rank(folders, &q).into_iter().take(FOLDERS_AMONG_COMMANDS).map(|(s, v)| (s, v.path.clone())).collect()
        }
        PaletteMode::Commands { .. } => Vec::new(),
        PaletteMode::Folders => crate::folder_history::rank(folders, &q).into_iter().map(|(s, v)| (s, v.path.clone())).collect(),
        PaletteMode::Tabs | PaletteMode::Worktrees => Vec::new(),
    };
    // both lists are best first: merge them by how well they match
    let mut out = Vec::with_capacity(by_cmd.len() + by_folder.len());
    let (mut c, mut f) = (by_cmd.into_iter().peekable(), by_folder.into_iter().peekable());
    loop {
        let take_cmd = match (c.peek(), f.peek()) {
            (Some(a), Some(b)) => a.0 >= b.0,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_cmd {
            out.extend(c.next().map(|(_, i)| Row::Cmd(i)));
        } else {
            out.extend(f.next().map(|(_, p)| Row::Folder(p)));
        }
    }
    // the guide's topics that fit what is typed, after the commands and folders ("How do I: ...")
    if matches!(mode, PaletteMode::Commands { .. }) && !q.is_empty() {
        out.extend(crate::guide_page::matching(&q, GUIDE_ROWS).into_iter().filter_map(|t| crate::guide_topics::TOPICS.iter().position(|x| x.id == t.id)).map(Row::Guide));
    }
    out
}

impl CommandPalette {
    /// `folders`: the remembered folders, most recent first (`folder_history::snapshot`); unused when the mode lists none.
    pub fn new(mode: PaletteMode, folders: Vec<crate::folder_history::Visit>, tabs: Vec<TabEntry>, now: Now, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hint = match mode {
            PaletteMode::Commands { .. } => crate::t!("Search commands or type a path…"),
            PaletteMode::Folders => crate::t!("Search past folders…"),
            PaletteMode::Tabs => crate::t!("Search tabs…"),
            PaletteMode::Worktrees => crate::t!("Search worktrees…"),
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::Change => this.refilter(cx),
            InputEvent::PressEnter { .. } => this.run_selected(cx),
            _ => {}
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        let cmds = if matches!(mode, PaletteMode::Folders | PaletteMode::Tabs | PaletteMode::Worktrees) { Vec::new() } else { commands().into_iter().filter(|c| c.available(cx)).collect() };
        let ext = if matches!(mode, PaletteMode::Commands { .. }) { crate::ext::palette_commands() } else { Vec::new() };
        let mut this = Self { input, mode, cmds, folders, tabs, ext, filtered: Vec::new(), path: None, selected: 0, now, _sub: sub };
        this.refilter(cx);
        this
    }

    fn refilter(&mut self, cx: &mut Context<Self>) {
        let raw = self.input.read(cx).value().to_string();
        // (the tab search takes no typed path)
        self.path = as_path(&raw).filter(|_| !matches!(self.mode, PaletteMode::Tabs | PaletteMode::Worktrees));
        self.filtered = if matches!(self.mode, PaletteMode::Tabs | PaletteMode::Worktrees) { filter_tabs(&self.tabs, &raw.trim().to_lowercase()) } else { filter(self.mode, &self.cmds, &self.folders, &raw) };
        // the extensions' commands that fit what is typed, after leaf's own
        if !self.ext.is_empty() && matches!(self.mode, PaletteMode::Commands { .. }) {
            let q = raw.trim().to_lowercase();
            let mut hits: Vec<(i32, usize)> = self.ext.iter().enumerate().filter_map(|(i, e)| score(&e.1, &q).map(|s| (s, i))).collect();
            hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            self.filtered.extend(hits.into_iter().map(|(_, i)| Row::Ext(i)));
        }
        // (the first row that can do something)
        let skip = usize::from(self.path.is_some());
        self.selected = if skip == 1 { 0 } else { self.filtered.iter().take(VISIBLE).position(|r| !self.is_idle(r)).unwrap_or(0) };
        cx.notify();
    }

    fn is_idle(&self, row: &Row) -> bool {
        matches!(row, Row::Cmd(i) if idle(self.cmds[*i].id, &self.now))
    }

    /// The rows drawn (and walked by Up/Down): the path row and at most [`VISIBLE`] others.
    fn rows(&self) -> usize {
        self.filtered.len().min(VISIBLE) + usize::from(self.path.is_some())
    }

    fn run_selected(&mut self, cx: &mut Context<Self>) {
        let mut ix = self.selected;
        if let Some(p) = &self.path {
            if ix == 0 {
                cx.emit(PaletteEvent::Navigate(p.clone()));
                return;
            }
            ix -= 1;
        }
        // (a grey row: the palette stays, nothing is run)
        if self.filtered.get(ix).is_some_and(|r| self.is_idle(r)) {
            return;
        }
        match self.filtered.get(ix) {
            Some(Row::Cmd(ci)) => cx.emit(PaletteEvent::Run(self.cmds[*ci].make_action())),
            Some(Row::Folder(p)) => cx.emit(PaletteEvent::Navigate(p.clone())),
            Some(Row::Ext(ei)) => cx.emit(PaletteEvent::Run(Box::new(crate::ext::RunExtCommand { id: self.ext[*ei].0.clone() }))),
            Some(Row::Guide(ti)) => {
                crate::guide_page::set_focus(crate::guide_topics::TOPICS[*ti].id, cx);
                cx.emit(PaletteEvent::Run(Box::new(crate::actions::ShowGuide)));
            }
            Some(Row::Tab(ti)) => {
                let t = &self.tabs[*ti];
                if self.mode == PaletteMode::Worktrees {
                    cx.emit(PaletteEvent::Navigate(PathBuf::from(&t.detail)))
                } else {
                    cx.emit(PaletteEvent::Tab { closed: t.closed, id: t.id })
                }
            }
            None => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn row(&self, ix: usize, icon: L, label: String, keys: SharedString, grey: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let sel = ix == self.selected;
        h_flex()
            .id(("pal", ix))
            .h(px(34.))
            .px_3()
            .gap_3()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .text_sm()
            .when(sel, |d| d.bg(p.selection))
            .when(!sel && !grey, |d| d.hover(|s| s.bg(p.hover)))
            .when(grey, |d| d.text_color(p.text_tertiary))
            .child(Icon::new(icon).size(px(16.)).text_color(if grey { p.text_tertiary } else if sel { p.accent } else { p.text_secondary }))
            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(label))
            // (a folder's full path here can be long: it gives way first)
            .when(!keys.is_empty(), |d| {
                d.child(
                    div()
                        .max_w(px(320.))
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(p.text_tertiary)
                        .child(keys),
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = ix;
                this.run_selected(cx);
            }))
            .into_any_element()
    }
}

impl Render for CommandPalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let mut list = v_flex().gap_0p5();
        let mut ix = 0;
        if let Some(path) = self.path.clone() {
            list = list.child(self.row(ix, L::FolderOpen, format!("{} {}", crate::t!("Go to:"), path.display()), "Enter".into(), false, &p, cx));
            ix += 1;
        }
        let visible: Vec<Row> = self.filtered.iter().take(VISIBLE).cloned().collect();
        for r in visible {
            let grey = self.is_idle(&r);
            let (icon, label, keys): (L, String, SharedString) = match r {
                Row::Cmd(ci) => {
                    let c = &self.cmds[ci];
                    (c.icon, crate::i18n::t(c.title).to_string(), c.shown_keys().into())
                }
                Row::Ext(ei) => {
                    let e = &self.ext[ei];
                    (e.2, e.1.clone(), e.3.clone().into())
                }
                Row::Guide(ti) => (L::BookOpen, format!("{} {}", crate::t!("How do I:"), crate::i18n::t(crate::guide_topics::TOPICS[ti].title)), crate::t!("Guide").into()),
                Row::Folder(path) => (
                    L::Folder,
                    rf_core::history::display_name(&path),
                    path.to_string_lossy().into_owned().into(),
                ),
                // (a closed tab says so before its place)
                Row::Tab(ti) => {
                    let t = &self.tabs[ti];
                    let detail = if t.closed { format!("{} · {}", crate::t!("Closed"), t.detail) } else { t.detail.clone() };
                    (if t.closed { L::RotateCcw } else if self.mode == PaletteMode::Worktrees { L::GitBranch } else { L::PanelTop }, t.label.clone(), detail.into())
                }
            };
            list = list.child(self.row(ix, icon, label, keys, grey, &p, cx));
            ix += 1;
        }
        // scrim + card
        div()
            .id("palette-scrim")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(hsla(0., 0., 0., 0.25))
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.emit(PaletteEvent::Dismiss)))
            .child(
                v_flex()
                    .id("palette")
                    .absolute()
                    .top(px(72.))
                    .left(relative(0.5))
                    .ml(px(-290.))
                    .w(px(580.))
                    .p_2()
                    .gap_2()
                    .rounded(theme::RADIUS)
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                        let n = this.rows();
                        match ev.keystroke.key.as_str() {
                            "down" if n > 0 => {
                                this.selected = (this.selected + 1) % n;
                                cx.stop_propagation();
                                cx.notify();
                            }
                            "up" if n > 0 => {
                                this.selected = (this.selected + n - 1) % n;
                                cx.stop_propagation();
                                cx.notify();
                            }
                            "escape" => {
                                cx.stop_propagation();
                                cx.emit(PaletteEvent::Dismiss);
                            }
                            _ => {}
                        }
                    }))
                    .child(
                        div()
                            .h(px(38.))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(theme::RADIUS_SM)
                            .bg(p.hover)
                            .child(
                                Input::new(&self.input)
                                    .appearance(false)
                                    .prefix(
                                        Icon::new(if self.mode == PaletteMode::Folders { L::Clock } else { L::Command })
                                            .size(px(14.))
                                            .text_color(p.text_secondary),
                                    ),
                            ),
                    )
                    .child(list)
                    .when(self.rows() == 0, |d| {
                        let none = match self.mode {
                            PaletteMode::Commands { .. } => crate::t!("No matching commands"),
                            PaletteMode::Folders if self.folders.is_empty() => crate::t!("No folders visited yet"),
                            PaletteMode::Folders => crate::t!("No matching folders"),
                            PaletteMode::Tabs => crate::t!("No matching tab"),
                            PaletteMode::Worktrees => crate::t!("No matching worktree"),
                        };
                        d.child(div().p_3().text_sm().text_color(p.text_secondary).child(none))
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{PaletteMode, Row, as_path, commands, filter, score};

    #[test]
    fn the_tab_search_finds_a_tab_by_its_name_or_place_open_ones_first() {
        use super::{TabEntry, filter_tabs};
        let t = |label: &str, detail: &str, closed: bool, id: usize| TabEntry { label: label.into(), detail: detail.into(), closed, id };
        let tabs = vec![t("Downloads", "C:/Users/user/Downloads", false, 0), t("Projects", "D:/Work/Projects", false, 1), t("Downloads", "E:/Old/Downloads", true, 0)];
        assert_eq!(filter_tabs(&tabs, ""), vec![Row::Tab(0), Row::Tab(1), Row::Tab(2)], "all, open ones first");
        assert_eq!(filter_tabs(&tabs, "down"), vec![Row::Tab(0), Row::Tab(2)], "the open one before the closed one of the same name");
        assert_eq!(filter_tabs(&tabs, "work"), vec![Row::Tab(1)], "by its place too");
        assert!(filter_tabs(&tabs, "zzz").is_empty());
    }
    use crate::folder_history::Visit;
    use std::path::PathBuf;

    fn visits() -> Vec<Visit> {
        [r"D:\Projects\leaf", r"C:\Users\user\Downloads", r"C:\Windows"]
            .iter()
            .enumerate()
            .map(|(i, p)| Visit { path: PathBuf::from(p), last_ms: 10 - i as i64, count: 1 })
            .collect()
    }

    fn folders(rows: &[Row]) -> Vec<String> {
        rows.iter().filter_map(|r| if let Row::Folder(p) = r { Some(p.to_string_lossy().into_owned()) } else { None }).collect()
    }

    #[test]
    fn folders_join_the_commands_only_once_typed_and_only_when_allowed() {
        let (cmds, v) = (commands(), visits());
        let on = PaletteMode::Commands { with_folders: true };
        assert!(folders(&filter(on, &cmds, &v, "")).is_empty(), "nothing typed: the commands as before");
        assert_eq!(folders(&filter(on, &cmds, &v, "downl")), [r"C:\Users\user\Downloads"]);
        assert!(folders(&filter(PaletteMode::Commands { with_folders: false }, &cmds, &v, "downl")).is_empty());
    }

    #[test]
    fn folder_mode_lists_past_folders_only_most_recent_first() {
        let (cmds, v) = (commands(), visits());
        let all = filter(PaletteMode::Folders, &cmds, &v, "");
        assert_eq!(folders(&all), [r"D:\Projects\leaf", r"C:\Users\user\Downloads", r"C:\Windows"]);
        assert_eq!(all.len(), 3, "no commands");
        assert_eq!(folders(&filter(PaletteMode::Folders, &cmds, &v, "leaf")), [r"D:\Projects\leaf"]);
    }

    #[test]
    fn a_keyword_finds_a_command_and_a_title_comes_first() {
        use super::command_score;
        let refresh = command_score("Refresh", &["reload"], "reload");
        assert!(refresh.is_some(), "by its keyword");
        assert!(command_score("Reload the list", &[], "reload") > refresh, "a title before a keyword");
        assert!(refresh > command_score("Remove the old address", &[], "reload"), "a keyword before scattered letters");
        assert!(command_score("Refresh", &["reload"], "zzz").is_none());
        let cmds = commands();
        let found = filter(PaletteMode::Commands { with_folders: false }, &cmds, &[], "reload");
        assert!(found.iter().any(|r| matches!(r, Row::Cmd(i) if cmds[*i].id == "Refresh")));
    }

    #[test]
    fn a_command_with_nothing_to_act_on_is_grey() {
        use super::{Now, idle};
        let empty = Now { list: true, ..Default::default() };
        for id in ["Undo", "Redo", "RenameItem", "CopyItems", "PasteItems", "SelectAll"] {
            assert!(idle(id, &empty), "{id}");
        }
        assert!(!idle("NewTab", &empty) && !idle("CopyPath", &empty));
        // (the Recycle Bin and other pages have selections of their own)
        assert!(!idle("DeleteItems", &Now::default()));
        let full = Now { undo: true, list: true, items: true, selected: true, renamable: true, paste: true, ..Default::default() };
        assert!(!idle("Undo", &full) && !idle("RenameItem", &full) && idle("Redo", &full));
        assert!(idle("CopyToOtherPane", &full) && !idle("CopyToOtherPane", &Now { dual: true, ..full }));
    }

    #[test]
    fn fuzzy() {
        assert!(score("New folder", "fold").unwrap() > score("New folder", "nfl").unwrap());
        assert!(score("New folder", "xyz").is_none());
        assert_eq!(as_path(r"C:\Windows"), Some(PathBuf::from(r"C:\Windows")));
        assert!(as_path("new").is_none());
    }
}
