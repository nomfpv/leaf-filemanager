//! The live preview of the setup guide: a small leaf window drawn from the settings, with a made-up folder in it, on a made-up
//! desktop. It answers hovering, clicking and typing, and it acts out the settings about clicks and keys with a drawn pointer.
//! It reads none of the user's files, writes nothing and starts nothing.

mod chrome;
mod list;
mod model;
mod paint;

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use self::model::{Anchor, Dir, Scenario};
use super::plan::{Item, Scene, Spot};
use crate::look::config::LookSettings;
use crate::settings::{AnimPref, BackdropPref, ClickPref, Settings, ThemePref};
use crate::t;
use crate::theme::{self, Palette};

/// What a preview is drawn from. Everything comes from here and nothing from the global settings, so the guide can draw "before" and
/// "now" side by side, and a theme that is not chosen yet.
#[derive(Clone, Copy)]
pub struct View<'a> {
    /// The palette of `s` ([`palette_of`]).
    pub p: &'a Palette,
    pub s: &'a Settings,
    pub look: &'a LookSettings,
    /// The setting pointed at (or changed last): its `spot` gets the ring.
    pub focus: Option<&'static Item>,
    /// Takes clicks and typing. Off for the small pictures and for "before".
    pub live: bool,
}

/// The material `s` gives a window with the theme of `p`.
fn material(s: &Settings, p: &Palette) -> BackdropPref {
    if s.theme == ThemePref::Black {
        return BackdropPref::Solid;
    }
    let m = match s.backdrop {
        BackdropPref::Theme if !crate::settings::materials_available() => BackdropPref::Solid,
        BackdropPref::Theme => match p.material {
            "acrylic" => BackdropPref::Acrylic,
            "mica_alt" => BackdropPref::MicaAlt,
            "solid" => BackdropPref::Solid,
            "glass" => BackdropPref::Glass,
            _ => BackdropPref::Mica,
        },
        m => m,
    };
    match m {
        BackdropPref::Glass if !crate::settings::glass_available() => BackdropPref::Solid,
        m if !crate::settings::materials_available() && !crate::settings::main_window_only(m) => BackdropPref::Solid,
        m => m,
    }
}

/// The palette `s` gives, without selecting its theme (the same steps as `Palette::for_window`).
pub fn palette_of(s: &Settings, window: &Window) -> Palette {
    let dark = match s.theme {
        ThemePref::Light => false,
        ThemePref::Dark | ThemePref::Black => true,
        ThemePref::System => matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark),
    };
    let mut p = theme::palette_for(s, dark);
    if s.theme == ThemePref::Black {
        return p;
    }
    match material(s, &p) {
        BackdropPref::Solid => p.apply_solid(),
        BackdropPref::Glass => {
            (p.window_bg.a, p.content_bg.a) = theme::glass_washes(p.dark, s.hg_surface);
            p.sidebar_bg.a = p.sidebar_bg.a.min(p.window_bg.a);
            p.toolbar_bg.a = p.toolbar_bg.a.min(p.window_bg.a);
            p.bar_bg = Hsla { a: theme::glass_bar_wash(s.hg_surface), ..p.card_bg };
        }
        _ => {}
    }
    p
}

/// The preview, filling the box it is put in (the guide gives it at least 420 x 320).
pub fn render(scene: Scene, v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    match scene {
        Scene::Browser => browser(v, window, cx),
        _ => super::scenes::render(scene, v, window, cx),
    }
}

/// What the user did in the live preview.
#[derive(Default)]
struct Live {
    /// The setting this belongs to: another one starts clean.
    key: Option<&'static str>,
    /// Empty until the first frame put the scenario's tabs here.
    tabs: Vec<Dir>,
    active: usize,
    selected: Option<Vec<String>>,
    hover: Option<String>,
    hover_serial: u64,
    query: String,
    typed: String,
    typed_at: Option<Instant>,
    scroll: i32,
    /// The real pointer has been here: the drawn one stops.
    touched: bool,
    since: Option<Instant>,
    ticking: bool,
    /// The listed names, for typing and the arrow keys.
    names: Vec<(String, Option<Dir>)>,
}

impl Live {
    /// The tab in front goes to `dir`.
    fn go(&mut self, dir: Dir) {
        if let Some(t) = self.tabs.get_mut(self.active) {
            *t = dir;
        }
        self.query.clear();
        self.typed.clear();
        self.scroll = 0;
        self.hover = None;
        self.selected = Some(Vec::new());
    }

    fn new_tab(&mut self, dir: Dir, switch: bool) {
        if self.tabs.len() >= 5 {
            self.tabs.pop();
        }
        self.tabs.push(dir);
        if switch {
            self.active = self.tabs.len() - 1;
            self.query.clear();
            self.scroll = 0;
            self.hover = None;
            self.selected = Some(Vec::new());
        }
    }

    fn close_tab(&mut self, at: usize) {
        if self.tabs.len() > 1 && at < self.tabs.len() {
            self.tabs.remove(at);
            if self.active > at || self.active >= self.tabs.len() {
                self.active = self.active.saturating_sub(1);
            }
            self.selected = Some(Vec::new());
        }
    }

    fn open(&mut self, dir: Dir, b: Behave) {
        if b.folders_new_tab {
            self.new_tab(dir, true);
        } else {
            self.go(dir);
        }
    }

    fn up(&mut self, b: Behave) {
        let here = self.tabs.get(self.active).copied().unwrap_or_default();
        if let Some(parent) = here.parent() {
            self.go(parent);
            if b.select_previous {
                self.selected = Some(vec![here.title().to_string()]);
            }
        }
    }
}

#[derive(Default)]
struct State {
    live: Live,
    focus: Option<FocusHandle>,
}
impl Global for State {}

/// Forgets what was clicked and typed in the preview (a new step starts clean).
pub fn reset(cx: &mut App) {
    cx.default_global::<State>().live = Live::default();
}

fn edit(window: &mut Window, cx: &mut App, f: impl FnOnce(&mut Live)) {
    let st = cx.default_global::<State>();
    st.live.touched = true;
    f(&mut st.live);
    window.refresh();
}

/// The settings about clicks and keys.
#[derive(Clone, Copy)]
struct Behave {
    single: ClickPref,
    folders_new_tab: bool,
    focus_new: bool,
    select_on_hover: bool,
    double_up: bool,
    select_previous: bool,
    filter: bool,
}

impl Behave {
    fn of(s: &Settings) -> Self {
        Self {
            single: s.single_click,
            folders_new_tab: s.open_folders_in_new_tab,
            focus_new: s.focus_new_tab,
            select_on_hover: s.select_on_hover,
            double_up: s.double_click_up,
            select_previous: s.select_previous_on_up,
            filter: s.type_to_filter,
        }
    }
}

fn click_item(window: &mut Window, cx: &mut App, name: &str, opens: Option<Dir>, b: Behave, clicks: usize, ctrl: bool) {
    edit(window, cx, |l| {
        if ctrl && let Some(dir) = opens {
            l.new_tab(dir, b.focus_new);
            return;
        }
        let single = match b.single {
            ClickPref::Never => false,
            ClickPref::Folders => opens.is_some(),
            ClickPref::Always => true,
        };
        if clicks <= 1 {
            l.selected = Some(vec![name.to_string()]);
        }
        if let Some(dir) = opens
            && clicks == if single { 1 } else { 2 }
        {
            l.open(dir, b);
        }
    });
}

fn click_blank(window: &mut Window, cx: &mut App, b: Behave, clicks: usize) {
    edit(window, cx, |l| {
        if clicks <= 1 {
            l.selected = Some(Vec::new());
        } else if clicks == 2 && b.double_up {
            l.up(b);
        }
    });
}

fn hover_item(window: &mut Window, cx: &mut App, name: &str, on: bool, b: Behave) {
    let live = &mut cx.default_global::<State>().live;
    if !on {
        if live.hover.as_deref() == Some(name) {
            live.hover = None;
            window.refresh();
        }
        return;
    }
    live.hover = Some(name.to_string());
    live.hover_serial += 1;
    let serial = live.hover_serial;
    window.refresh();
    if b.select_on_hover {
        window
            .spawn(cx, async move |cx| {
                cx.background_executor().timer(Duration::from_millis(400)).await;
                let _ = cx.update(|window, cx| {
                    let live = &mut cx.default_global::<State>().live;
                    if live.hover_serial == serial
                        && let Some(n) = live.hover.clone()
                    {
                        live.selected = Some(vec![n]);
                        window.refresh();
                    }
                });
            })
            .detach();
    }
}

/// A key typed into the preview. True: it was taken.
fn key(l: &mut Live, ev: &KeyDownEvent, b: Behave) -> bool {
    let k = &ev.keystroke;
    if k.modifiers.control || k.modifiers.alt || k.modifiers.platform {
        return false;
    }
    match k.key.as_str() {
        "escape" if !l.query.is_empty() => l.query.clear(),
        "escape" | "tab" => return false,
        "backspace" if !l.query.is_empty() => {
            l.query.pop();
        }
        "backspace" => l.up(b),
        "up" | "down" => {
            let at = l.selected.as_ref().and_then(|s| s.last()).and_then(|n| l.names.iter().position(|(x, _)| x == n));
            let last = l.names.len().saturating_sub(1);
            let next = match at {
                None => 0,
                Some(i) if k.key == "up" => i.saturating_sub(1),
                Some(i) => (i + 1).min(last),
            };
            l.selected = l.names.get(next).map(|(n, _)| vec![n.clone()]);
        }
        "enter" => {
            let dir = l.selected.as_ref().and_then(|s| s.last()).and_then(|n| l.names.iter().find(|(x, _)| x == n)).and_then(|(_, d)| *d);
            if let Some(dir) = dir {
                l.open(dir, b);
            }
        }
        _ => {
            let Some(ch) = k.key_char.as_ref().filter(|c| !c.is_empty() && !c.chars().any(char::is_control)) else { return false };
            if b.filter {
                l.query.push_str(ch);
                l.scroll = 0;
            } else {
                if l.typed_at.is_none_or(|t| t.elapsed() > Duration::from_millis(900)) {
                    l.typed.clear();
                }
                l.typed_at = Some(Instant::now());
                l.typed.push_str(&ch.to_lowercase());
                if let Some((n, _)) = l.names.iter().find(|(n, _)| n.to_lowercase().starts_with(&l.typed)) {
                    l.selected = Some(vec![n.clone()]);
                }
            }
        }
    }
    true
}

/// The state one frame shows.
struct Shot {
    tabs: Vec<Dir>,
    active: usize,
    selected: Vec<String>,
    hover: Option<String>,
    query: String,
    scroll: i32,
}

impl Shot {
    fn dir(&self) -> Dir {
        self.tabs.get(self.active).copied().unwrap_or_default()
    }

    fn is_selected(&self, name: &str) -> bool {
        self.selected.iter().any(|s| s == name)
    }
}

/// What the parts of the window are drawn with.
struct Draw<'a> {
    p: Palette,
    s: &'a Settings,
    sc: Scenario,
    shot: Shot,
    spot: Option<Spot>,
    keys: &'static [&'static str],
    live: bool,
    behave: Behave,
    /// The size of the window's parts, and of its text.
    k: f32,
    t: f32,
    now: i64,
}

impl Draw<'_> {
    fn fs(&self, size: f32) -> f32 {
        (size * self.t).max(8.)
    }

    fn spot_is(&self, spot: Spot) -> bool {
        self.spot == Some(spot)
    }

    fn points_at(&self, key: &str) -> bool {
        self.keys.contains(&key)
    }
}

/// The ring round the part a setting changes (its parent is `relative`).
fn ring(p: &Palette) -> Div {
    div().absolute().top_0().bottom_0().left_0().right_0().border_2().border_color(p.accent.opacity(0.85)).rounded(px(p.control_radius + 2.))
}

/// An element that is built once the size of its box is known.
struct Fit {
    build: Option<Box<dyn FnOnce(Size<Pixels>, &mut Window, &mut App) -> AnyElement>>,
}

impl IntoElement for Fit {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Fit {
    type RequestLayoutState = ();
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        let mut el = (self.build.take()?)(bounds.size, window, cx);
        el.layout_as_root(bounds.size.map(AvailableSpace::Definite), window, cx);
        el.prepaint_at(bounds.origin, window, cx);
        Some(el)
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), el: &mut Option<AnyElement>, window: &mut Window, cx: &mut App) {
        if let Some(el) = el {
            el.paint(window, cx);
        }
    }
}

fn browser(v: View<'_>, _window: &mut Window, _cx: &mut App) -> AnyElement {
    let (p, s, focus, live) = (*v.p, v.s.clone(), v.focus, v.live);
    Fit { build: Some(Box::new(move |size, window, cx| stage(p, &s, focus, live, f32::from(size.width), f32::from(size.height), window, cx))) }.into_any_element()
}

fn animated(s: &Settings) -> bool {
    match s.animations {
        AnimPref::On => true,
        AnimPref::Off => false,
        AnimPref::System => leaf_sys::sysparams::client_area_animation(),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// The second pane of a split tab, and the tab beside the first one.
fn other(dir: Dir) -> Dir {
    if dir == Dir::Photos { Dir::Trip } else { Dir::Photos }
}

#[allow(clippy::too_many_arguments)]
fn stage(p: Palette, s: &Settings, focus: Option<&'static Item>, live: bool, bw: f32, bh: f32, window: &mut Window, cx: &mut App) -> AnyElement {
    let keys: &'static [&'static str] = focus.map_or(&[], |i| i.keys);
    let sc = model::scenario(keys);
    let behave = Behave::of(s);
    let now = now_ms();
    // (a small picture shrinks further than a preview one works in)
    let least = if bw < 420. || bh < 320. { 0.55 } else { 0.8 };
    let k = (bw / 760.).min(bh / 540.).clamp(least, 1.0);
    let t = k * f32::from(s.text_percent.clamp(50, 200)) / 100.;

    // ---- what is shown: the scenario, then the user's clicks, or the drawn pointer's
    let mut shot = Shot {
        tabs: vec![sc.dir, other(sc.dir)],
        active: 0,
        selected: sc.selected.iter().map(|n| n.to_string()).collect(),
        hover: None,
        query: String::new(),
        scroll: 0,
    };
    let acted = model::behaviour(keys);
    let mut act = None;
    let mut handle = None;
    let mut focused = false;
    if live {
        let st = cx.default_global::<State>();
        let key = focus.map(|i| i.title);
        if st.live.key != key {
            st.live = Live { key, ..Default::default() };
        }
        if st.focus.is_none() {
            let h = cx.focus_handle();
            cx.default_global::<State>().focus = Some(h);
        }
        let st = cx.default_global::<State>();
        handle = st.focus.clone();
        let l = &mut st.live;
        if l.tabs.is_empty() {
            l.tabs = shot.tabs.clone();
        }
        if l.touched {
            l.active = l.active.min(l.tabs.len() - 1);
            shot.tabs = l.tabs.clone();
            shot.active = l.active;
            if let Some(sel) = &l.selected {
                shot.selected = sel.clone();
            }
            shot.hover = l.hover.clone();
            shot.query = l.query.clone();
            shot.scroll = l.scroll;
        } else if let Some(b) = acted {
            let time = if animated(s) { l.since.get_or_insert_with(Instant::now).elapsed().as_millis() as u64 } else { model::END };
            act = Some(model::act(b, s, time));
        }
        focused = handle.as_ref().is_some_and(|h| h.is_focused(window));
    } else if let Some(b) = acted {
        // a picture that does not move shows where it ends
        act = Some(model::act(b, s, model::END));
    }
    if let Some(a) = &act {
        if let Some(dir) = a.dir {
            shot.tabs[0] = dir;
        }
        if let Some(dir) = a.new_tab {
            shot.tabs.push(dir);
            if a.switch_tab {
                shot.active = shot.tabs.len() - 1;
            }
        }
        if let Some(sel) = &a.selected {
            shot.selected = sel.iter().map(|n| n.to_string()).collect();
        }
        shot.hover = a.hover.map(String::from);
        if s.type_to_filter {
            shot.query = a.typed.to_string();
        }
    }

    let dir = shot.dir();
    if live {
        let hidden = s.show_hidden || sc.show_hidden;
        let names = model::visible(dir, s, &shot.query, hidden, now).into_iter().map(|i| (i.name().to_string(), i.opens)).collect();
        cx.default_global::<State>().live.names = names;
    }

    // ---- the sizes
    let preview_focus = keys.iter().any(|k| k.starts_with("preview"));
    let title_focus = keys.contains(&"title_full_path");
    let margin = (14. * k).round();
    let chip_h = if title_focus { 24. * k } else { 0. };
    let (w, h) = ((bw - 2. * margin).max(120.), (bh - 2. * margin - chip_h).max(100.));
    let gap = (p.gap * k * 0.8).round();
    let title_h = (p.titlebar_h * k * 0.9).max(28.);
    let addr_h = (p.toolbar_h * k * 0.8).max(28.);
    let cmd_h = if s.show_toolbar && dir != Dir::Home { addr_h } else { 0. };
    let status_h = if s.show_statusbar { (p.status_h * k * 0.8).max(20.) } else { 0. };
    let gaps = if status_h > 0. { 4. } else { 3. };
    let body_h = (h - 2. - title_h - addr_h - status_h - gaps * gap).max(60.);
    // (where the pane stands and what it lists is only seen while it is there)
    let preview_on = (s.preview_open || keys.contains(&"preview_position") || keys.contains(&"preview_details")) && !sc.roomy;
    let bottom = preview_on && s.preview_position == rf_core::previewpane::PreviewPos::Bottom;
    let mut side_w = if (w >= 400. || sc.sidebar_first) && !sc.roomy { (156. * k).min(w * 0.32).round() } else { 0. };
    let mut pv_w = if preview_on && !bottom { (196. * k).min(w * 0.34).round() } else { 0. };
    if pv_w > 0. && w - side_w - pv_w < 250. {
        if preview_focus { side_w = 0. } else { pv_w = 0. }
    }
    let side_room = if side_w > 0. { side_w + gap } else { 0. };
    let main_w = w - 2. - 2. * gap - side_room;
    let main_h = body_h - if cmd_h > 0. { cmd_h + gap } else { 0. };
    let pv_h = if bottom { (main_h * 0.36).clamp(78., 170. * k).round() } else { 0. };
    let list_w = main_w - if pv_w > 0. { pv_w + gap } else { 0. };
    let list_h = main_h - if pv_h > 0. { pv_h + gap } else { 0. };
    let dual = (sc.dual || s.dual_pane_new_tabs) && dir != Dir::Home;
    let beside = s.dual_pane_vertical;
    let line = if p.gap <= 0. { 1. } else { gap };
    let (pane_w, pane_h) = match (dual, beside) {
        (false, _) => (list_w, list_h),
        (true, true) => ((list_w - line) / 2., list_h),
        (true, false) => (list_w, (list_h - line) / 2.),
    };
    let head_h = if p.pane_header_h > 0. && (dual || list_h > 220.) { (p.pane_header_h * k * 0.75).max(t * 20.) } else { 0. };
    let filter_h = if !shot.query.is_empty() { 22. * k } else { 0. };

    let d = Draw { p, s, sc, shot, spot: focus.map(|i| i.spot), keys, live, behave, k, t, now };

    // ---- the parts
    let (titlebar, newtab_x) = chrome::titlebar(&d, w - 2., title_h);
    let (address, up_x) = chrome::address(&d, w - 2. - 2. * gap, addr_h);
    let first = list::list(&d, dir, pane_w, pane_h - head_h - filter_h, false);
    let second = dual.then(|| list::list(&d, other(dir), pane_w, pane_h - head_h, true));
    let header = |dir: Dir, marked: bool, count: usize| {
        (head_h > 0.).then(|| {
            h_flex()
                .relative()
                .h(px(head_h))
                .flex_shrink_0()
                .px(px(10.))
                .gap(px(6.))
                .items_center()
                .overflow_hidden()
                .text_size(px(d.fs(p.fs_small - 1.)))
                .text_color(p.text_secondary)
                .child(Icon::new(L::Folder).size(px(13. * k)).flex_shrink_0().text_color(p.text_tertiary))
                .child(div().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().text_size(px(d.fs(p.fs))).font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(dir.title()))
                .child(div().flex_shrink_0().whitespace_nowrap().child(crate::i18n::items(count)))
                .when(marked && p.pane_marker == "stem", |el| el.child(div().absolute().left(px(10.)).bottom_0().h(px(p.focus_width)).w(px(34.)).bg(p.accent)))
                .when(marked && p.pane_marker == "band", |el| el.child(div().absolute().top_0().left_0().right_0().h(px(p.focus_width)).bg(p.accent)))
        })
    };
    let columned = d.sc.layout.unwrap_or_else(|| model::layout_of(s, dir)) == model::Layout::Details;
    let count = |dir: Dir| model::visible(dir, s, "", s.show_hidden || d.sc.show_hidden, now).len();
    let pane = |dir: Dir, marked: bool, filter: bool, body: AnyElement| {
        theme::sheet(&p, p.content_bg)
            .relative()
            .w(px(pane_w))
            .h(px(pane_h))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .when(marked && p.pane_marker == "rim", |el| el.shadow(p.focus_rim()))
            .children(header(dir, marked, count(dir)))
            .children((filter && filter_h > 0.).then(|| list::filter_strip(&d, filter_h)))
            .child(div().flex_1().min_h_0().overflow_hidden().child(body))
            .children((filter && (d.spot_is(Spot::List) || !columned && matches!(d.spot, Some(Spot::Columns | Spot::Names | Spot::Icons | Spot::Dates | Spot::Sizes)))).then(|| ring(&p)))
    };
    let places = first.places;
    let mut panes: Vec<AnyElement> = vec![pane(dir, dual, true, first.body).into_any_element()];
    if let Some(second) = second {
        if p.gap <= 0. {
            panes.push(div().flex_shrink_0().bg(p.sheet_border).map(|el| if beside { el.w(px(1.)).h_full() } else { el.h(px(1.)).w_full() }).into_any_element());
        }
        panes.push(pane(other(dir), false, false, second.body).into_any_element());
    }
    let lists = div()
        .flex()
        .map(|el| if beside { el.flex_row() } else { el.flex_col() })
        .when(p.gap > 0., |el| el.gap(px(gap)))
        .w(px(list_w))
        .h(px(list_h))
        .flex_shrink_0()
        .children(panes);
    let preview = |w: f32, h: f32, bottom: bool| theme::sheet(&p, p.content_bg).w(px(w)).h(px(h)).flex_shrink_0().overflow_hidden().child(list::preview(&d, w, h, bottom));
    let content = if bottom {
        v_flex().gap(px(gap)).child(lists).child(preview(main_w, pv_h, true).when(p.gap <= 0., |el| el.border_t_1().border_color(p.divider))).into_any_element()
    } else {
        div()
            .flex()
            .flex_row()
            .gap(px(gap))
            .child(lists)
            .when(pv_w > 0., |el| el.child(preview(pv_w, list_h, false).when(p.gap <= 0., |el| el.border_l_1().border_color(p.sheet_border))))
            .into_any_element()
    };
    let ignored = model::ignored_hidden(dir, s, now);
    let shown_items = model::visible(dir, s, &d.shot.query, s.show_hidden || d.sc.show_hidden, now);
    let body = v_flex()
        .flex_1()
        .min_h_0()
        .p(px(gap))
        .gap(px(gap))
        .child(theme::sheet(&p, p.toolbar_bg).h(px(addr_h)).flex_shrink_0().when(p.gap <= 0., |el| el.border_b_1().border_color(p.sheet_border)).child(address))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .gap(px(gap))
                .when(side_w > 0., |el| {
                    el.child(
                        theme::sheet(&p, p.sidebar_bg)
                            .w(px(side_w))
                            .h(px(body_h))
                            .flex_shrink_0()
                            .overflow_hidden()
                            .when(p.gap <= 0., |el| el.border_r_1().border_color(p.sheet_border))
                            .child(chrome::sidebar(&d, side_w, body_h)),
                    )
                })
                .child(
                    v_flex()
                        .w(px(main_w))
                        .flex_shrink_0()
                        .gap(px(gap))
                        .when(cmd_h > 0., |el| {
                            el.child(theme::sheet(&p, p.toolbar_bg).h(px(cmd_h)).flex_shrink_0().when(p.gap <= 0., |el| el.border_b_1().border_color(p.sheet_border)).child(chrome::commands(&d, main_w, cmd_h)))
                        })
                        .child(content),
                ),
        );

    // ---- the window on its desktop
    let material = material(s, &p);
    let title = {
        let name = dir.title().to_string();
        format!("{} - leaf", if s.title_full_path && dir != Dir::Home { dir.path_text() } else { name })
    };
    let font: SharedString = s
        .font
        .clone()
        .filter(|f| crate::platform::fonts::installed(f))
        .unwrap_or_else(|| if p.font_ui.is_empty() { crate::platform::fonts::ui().to_string() } else { p.font_ui.to_string() })
        .into();
    let small = div()
        .absolute()
        .left(px(margin))
        .top(px(margin))
        .w(px(w))
        .h(px(h))
        .overflow_hidden()
        .rounded(px(p.radius))
        .shadow(vec![BoxShadow::new(px(0.), px(6.), black().opacity(0.35)).blur_radius(px(18.))])
        .font_family(font)
        .text_color(p.text)
        .line_height(relative(1.3))
        .children(paint::through(material, s, &p, bw, bh, margin, margin))
        .child(div().absolute().top_0().left_0().size_full().bg(p.window_bg))
        .children((material != BackdropPref::Glass).then(|| theme::wash_layers(&p, w, h)).into_iter().flatten())
        .children(s.tint.map(|c| {
            let mut c: Hsla = rgb(c).into();
            c.a = if p.dark { 0.22 } else { 0.16 };
            div().absolute().top_0().left_0().size_full().bg(c)
        }))
        .children(s.background_image.clone().map(|path| {
            img(crate::md_images::file(path)).absolute().top_0().left_0().size_full().object_fit(ObjectFit::Cover).opacity(s.background_opacity.clamp(0.05, 0.6))
        }))
        .child(v_flex().relative().size_full().child(titlebar).child(body).when(status_h > 0., |el| {
            let bar = chrome::status(&d, w - 2. - 2. * gap, status_h, &shown_items, ignored);
            el.child(div().px(px(gap)).pb(px(gap)).flex_shrink_0().child(theme::sheet(&p, p.status_bg).when(p.gap <= 0., |el| el.border_t_1().border_color(p.sheet_border)).child(bar)))
        }))
        .child(div().absolute().top_0().left_0().size_full().rounded(px(p.radius)).border_1().border_color(p.border))
        .children(d.spot_is(Spot::Corner).then(|| ring(&p).left_auto().top_auto().w(px(180.)).h(px(30.)).right(px(8.)).bottom(px(status_h + 6.))))
        .children(s.speed_hud.then(|| {
            div()
                .absolute()
                .right(px(12.))
                .bottom(px(status_h + 10.))
                .px(px(6.))
                .py(px(1.))
                .rounded(theme::RADIUS_SM)
                .bg(p.card_bg.opacity(0.92))
                .border_1()
                .border_color(p.border)
                .text_size(px(d.fs(10.5)))
                .text_color(p.text_secondary)
                .whitespace_nowrap()
                .child(format!("{} 12 ms  \u{b7}  {} {}", t!("open"), t!("memory"), model::size_text(96_000_000, s.decimal_sizes)))
        }));

    // ---- the drawn pointer
    let origin_x = margin + 1. + gap + side_room;
    let origin_y = margin + title_h + gap + addr_h + gap + if cmd_h > 0. { cmd_h + gap } else { 0. } + head_h + filter_h;
    let pointer = act.as_ref().filter(|_| live).map(|a| {
        let rest = (origin_x + pane_w * 0.72, origin_y + (pane_h - head_h) * 0.78);
        let to = match a.to {
            Anchor::Rest => rest,
            Anchor::Item(name) => places.iter().find(|(n, ..)| n == name).map_or(rest, |(_, x, y)| (origin_x + x, origin_y + y)),
            Anchor::Blank => (origin_x + pane_w * 0.5, origin_y + pane_h - head_h - 12.),
            Anchor::NewTab => (margin + 1. + newtab_x, margin + title_h / 2.),
            Anchor::Up => (margin + 1. + gap + up_x, margin + title_h + gap + addr_h / 2.),
        };
        let (x, y) = (rest.0 + (to.0 - rest.0) * a.way, rest.1 + (to.1 - rest.1) * a.way);
        div()
            .absolute()
            .left(px(x - 4.))
            .top(px(y - 3.))
            .size(px(20.))
            .when(a.click, |el| el.child(div().absolute().left(px(-7.)).top(px(-8.)).size(px(22.)).rounded_full().bg(p.accent.opacity(0.35)).border_1().border_color(p.accent)))
            // (a dark edge under a light arrow, to be seen on any surface)
            .child(Icon::new(L::MousePointer2).absolute().left(px(1.)).top(px(1.)).size(px(18.)).text_color(black().opacity(0.7)))
            .child(Icon::new(L::MousePointer2).absolute().left_0().top_0().size(px(18.)).text_color(white()))
            .when(!a.typed.is_empty(), |el| {
                el.child(div().absolute().left(px(16.)).top(px(14.)).px(px(6.)).rounded(px(4.)).bg(p.card_bg).border_1().border_color(p.border_strong).text_size(px(d.fs(p.fs_small))).text_color(p.text).whitespace_nowrap().child(a.typed))
            })
    });
    if let Some(a) = act.as_ref().filter(|_| live && animated(s)) {
        let st = cx.default_global::<State>();
        if !st.live.ticking {
            st.live.ticking = true;
            let delay = Duration::from_millis(a.next_ms.max(33));
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = cx.update(|window, cx| {
                        cx.default_global::<State>().live.ticking = false;
                        window.refresh();
                    });
                })
                .detach();
        }
    }

    let chip = title_focus.then(|| {
        h_flex()
            .absolute()
            .left(px(margin))
            .bottom(px(margin * 0.3))
            .max_w(px(w))
            .h(px(chip_h))
            .px(px(8.))
            .gap(px(6.))
            .items_center()
            .overflow_hidden()
            .rounded(px(6.))
            .bg(p.solid_window.opacity(0.95))
            .text_color(p.text)
            .text_size(px(d.fs(p.fs_small)))
            .child(Icon::new(L::Leaf).size(px(12.)).flex_shrink_0().text_color(p.accent))
            .child(div().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().child(title))
            .child(ring(&p))
    });
    let hint = (live && acted.is_some() && !focused).then(|| {
        div()
            .absolute()
            .left(px(origin_x))
            .w(px(pane_w))
            .top(px(origin_y + pane_h - head_h - 30.))
            .flex()
            .justify_center()
            .child(div().px(px(8.)).py(px(2.)).rounded_full().bg(p.card_bg).border_1().border_color(p.border).text_size(px(d.fs(p.fs_xs))).text_color(p.text_secondary).child(t!("Click here and try it")))
    });

    div()
        .id(("setup-stage", usize::from(live)))
        .relative()
        .w(px(bw))
        .h(px(bh))
        .overflow_hidden()
        .rounded(theme::RADIUS)
        .child(paint::desktop(bw, bh, p.dark))
        .child(small)
        .children(chip)
        .children(hint)
        .children(pointer)
        .when_some(handle, |el, handle| {
            let focus_on_click = handle.clone();
            el.track_focus(&handle)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| window.focus(&focus_on_click, cx))
                .on_mouse_move(move |_, window, cx| {
                    let l = &mut cx.default_global::<State>().live;
                    if !l.touched {
                        l.touched = true;
                        window.refresh();
                    }
                })
                .on_key_down(move |ev, window, cx| {
                    let l = &mut cx.default_global::<State>().live;
                    l.touched = true;
                    if key(l, ev, behave) {
                        cx.stop_propagation();
                        window.refresh();
                    }
                })
                .on_scroll(move |ev, window, cx| {
                    let y = f32::from(ev.delta.pixel_delta(px(20.)).y);
                    if y != 0. {
                        edit(window, cx, |l| l.scroll = (l.scroll + if y > 0. { -1 } else { 1 }).clamp(-30, 30));
                        cx.stop_propagation();
                    }
                })
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    // (not `super::*`: gpui's own `test` attribute would shadow the built-in one)
    use super::{Behave, Live, material, key};
    use super::model::Dir;
    use crate::settings::{BackdropPref, Settings, ThemePref};
    use crate::theme;
    use gpui_kit::{KeyDownEvent, Keystroke, rgb};

    #[test]
    fn a_palette_is_built_for_a_theme_that_is_not_in_use() {
        let s = |theme: &str, mode| Settings { theme_name: theme.into(), theme: mode, ..Default::default() };
        let canopy = theme::palette_for(&s("canopy", ThemePref::Dark), true);
        let index = theme::palette_for(&s("index", ThemePref::Dark), true);
        assert!(canopy.row_height != index.row_height);
        assert_eq!(theme::palette_for(&s("stem", ThemePref::Black), true).content_bg, rgb(0x000000).into());
        assert_eq!(material(&s("canopy", ThemePref::Black), &canopy), BackdropPref::Solid);
    }

    #[test]
    fn typing_filters_or_jumps_as_the_setting_says() {
        let typed = |ch: &str| KeyDownEvent { keystroke: Keystroke { key: ch.into(), key_char: Some(ch.into()), ..Default::default() }, is_held: false, prefer_character_input: false };
        let mut l = Live { tabs: vec![Dir::Trip], names: vec![("notes".into(), Some(Dir::Notes)), ("packing-list.txt".into(), None)], ..Default::default() };
        let mut b = Behave::of(&Settings { type_to_filter: true, ..Default::default() });
        assert!(key(&mut l, &typed("p"), b));
        assert_eq!(l.query, "p");
        b.filter = false;
        l.query.clear();
        key(&mut l, &typed("p"), b);
        assert_eq!(l.selected, Some(vec!["packing-list.txt".to_string()]));
    }
}
