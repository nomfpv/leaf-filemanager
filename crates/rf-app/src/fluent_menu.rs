//! The app's own context menu, drawn like Files / Windows 11 (Fluent): an optional row of
//! quick icon buttons on top (cut, copy, paste…), then icon + label + shortcut rows with
//! cascading submenus. The shell's own items arrive later into a lazy submenu ("Show more
//! options"), so the menu itself appears instantly.
//!
//! One menu is open at a time (a global); each window's workspace paints it when it is
//! for that window.
//!
//! Opened from a window that shows glass, the menu is the liquid look (`liquid`): every level is a popup on real glass
//! (`glass_watch::PopupGlass`, a plain fill until it runs), rows are 34 high, a ticked row has its tick at the leading edge and the
//! highlight is one capsule that glides from row to row.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::glass_watch::{self, PopupGlass};
use crate::liquid::{self, Glide, Metrics};
use crate::theme::{self, Palette};

pub type Run = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Clone)]
pub enum MenuIcon {
    None,
    Lucide(L),
    Tinted(L, Hsla),
    Image(Arc<RenderImage>),
    /// A colored dot (tags).
    Dot(Hsla),
}

#[derive(Clone)]
pub enum Sub {
    Items(Rc<Vec<Item>>),
    /// Filled in later through [`MenuView::set_pending`] under `key` (shell items); until
    /// then `fallback` is shown, or a "Loading…" row.
    Pending { key: &'static str, fallback: Option<Rc<Vec<Item>>> },
}

#[derive(Clone)]
pub enum Item {
    Action {
        label: SharedString,
        icon: MenuIcon,
        hint: Option<SharedString>,
        enabled: bool,
        checked: bool,
        run: Run,
        /// The name the user's own menu layout knows the row by (`menu_layout.rs`); most menus' rows have none.
        id: Option<SharedString>,
    },
    Sub {
        label: SharedString,
        icon: MenuIcon,
        items: Sub,
        /// What a click on the row itself does (the submenu still opens on hover and with the right arrow). "Sıkıştır" compresses
        /// in the default format with a click (Discord: "be able to just click compress from the get-go").
        click: Option<Run>,
        /// As in [`Item::Action`].
        id: Option<SharedString>,
    },
    Separator,
}

impl Item {
    pub fn action(label: impl Into<SharedString>, icon: MenuIcon, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Item::Action { label: label.into(), icon, hint: None, enabled: true, checked: false, run: Rc::new(run), id: None }
    }
    pub fn sub(label: impl Into<SharedString>, icon: MenuIcon, items: Vec<Item>) -> Self {
        Item::Sub { label: label.into(), icon, items: Sub::Items(Rc::new(items)), click: None, id: None }
    }
    /// A submenu whose row does `run` when it is clicked.
    pub fn sub_click(label: impl Into<SharedString>, icon: MenuIcon, items: Vec<Item>, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Item::Sub { label: label.into(), icon, items: Sub::Items(Rc::new(items)), click: Some(Rc::new(run)), id: None }
    }
    /// Names the row for the user's own menu layout.
    pub fn with_id(mut self, name: impl Into<SharedString>) -> Self {
        if let Item::Action { id, .. } | Item::Sub { id, .. } = &mut self {
            *id = Some(name.into());
        }
        self
    }
    pub fn id(&self) -> Option<&str> {
        match self {
            Item::Action { id, .. } | Item::Sub { id, .. } => id.as_deref(),
            Item::Separator => None,
        }
    }
    pub fn label(&self) -> Option<SharedString> {
        match self {
            Item::Action { label, .. } | Item::Sub { label, .. } => Some(label.clone()),
            Item::Separator => None,
        }
    }
    pub fn icon(&self) -> Option<MenuIcon> {
        match self {
            Item::Action { icon, .. } | Item::Sub { icon, .. } => Some(icon.clone()),
            Item::Separator => None,
        }
    }
    /// The quieter text at the right of a row. A shortcut given as the built-in one is shown as the user has it now.
    pub fn hint(self, h: impl Into<SharedString>) -> Self {
        let h: SharedString = h.into();
        match crate::registry::menu_keys(&h) {
            Some(now) if now == h.as_ref() => self.hint_exact(h),
            Some(now) if !now.is_empty() => self.hint_exact(now),
            _ => self,
        }
    }
    /// The shortcut `registry.rs` has for the command `id`, as the user has it now.
    pub fn keys_of(self, id: &str) -> Self {
        match crate::registry::by_id(id).map(|c| c.shown_keys()) {
            Some(keys) if !keys.is_empty() => self.hint_exact(keys),
            _ => self,
        }
    }
    /// [`Item::hint`] for a text that is already current (the user's own shortcut, another program's).
    pub fn hint_exact(mut self, h: impl Into<SharedString>) -> Self {
        if let Item::Action { hint, .. } = &mut self {
            *hint = Some(h.into());
        }
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        if let Item::Action { enabled, .. } = &mut self {
            *enabled = on;
        }
        self
    }
    pub fn checked(mut self, on: bool) -> Self {
        if let Item::Action { checked, .. } = &mut self {
            *checked = on;
        }
        self
    }
    fn height(&self, m: &Metrics) -> f32 {
        match self {
            Item::Separator => m.sep_h,
            _ => m.row_h,
        }
    }
    fn selectable(&self) -> bool {
        match self {
            Item::Separator => false,
            Item::Action { enabled, .. } => *enabled,
            Item::Sub { .. } => true,
        }
    }
}

pub struct Quick {
    pub icon: L,
    pub tip: SharedString,
    pub enabled: bool,
    pub run: Run,
}

impl Quick {
    pub fn new(icon: L, tip: impl Into<SharedString>, enabled: bool, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Self { icon, tip: tip.into(), enabled, run: Rc::new(run) }
    }
}

/// The quick actions as ordinary rows (Settings: "As normal entries"): the same order, each with its icon, label and shortcut
/// (the tip reads "Cut  (Ctrl+X)"), then a separator before the rest.
pub(crate) fn quick_rows(quick: Vec<Quick>, rest: bool) -> Vec<Item> {
    let mut out: Vec<Item> = quick
        .into_iter()
        .map(|q| {
            let (label, hint) = match q.tip.split_once("  (") {
                Some((l, h)) => (l.to_string(), Some(h.trim_end_matches(')').to_string())),
                None => (q.tip.to_string(), None),
            };
            let run = q.run.clone();
            let it = Item::action(label, MenuIcon::Lucide(q.icon), move |w, cx| run(w, cx)).enabled(q.enabled).with_id(crate::menu_layout::quick_id(q.icon));
            match hint {
                Some(h) => it.hint(h),
                None => it,
            }
        })
        .collect();
    if rest && !out.is_empty() {
        out.push(Item::Separator);
    }
    out
}

#[derive(Default)]
pub struct Menu {
    pub quick: Vec<Quick>,
    pub items: Vec<Item>,
}

/// State of the lazy submenu.
pub enum Pending {
    Ready(Rc<Vec<Item>>),
    Failed,
}

const W: f32 = 300.;
const QUICK_H: f32 = 45.;
const EDGE: f32 = 8.;
const HOVER_DELAY: Duration = Duration::from_millis(220);

pub struct MenuView {
    quick: Vec<Quick>,
    root: Rc<Vec<Item>>,
    pos: Point<Pixels>,
    /// `open[d]` = index of the open submenu row in level `d`.
    open: Vec<usize>,
    /// Keyboard highlight: (level, index).
    hl: Option<(usize, usize)>,
    pending: std::collections::HashMap<&'static str, Pending>,
    hover_gen: u64,
    focus: FocusHandle,
    /// Set when the levels live in their own Acrylic popup windows.
    popup: Option<PopupState>,
    /// The menu was opened from a window that shows glass (or from a popup that does): the liquid look, whose rows have other
    /// measures, so the layout reads it too.
    liquid: bool,
    /// The highlight capsule of each level (keyed by the path of open submenus that leads to it), drawn at every paint of that level.
    glides: RefCell<BTreeMap<Vec<usize>, Glide>>,
    /// Where each shown level was put (keyed like `glides`): it stays there, however much arrives in it later.
    placed: RefCell<Placed>,
    /// The scroll position of each level's list.
    scrolls: RefCell<BTreeMap<Vec<usize>, ScrollHandle>>,
    /// Which of the user's menus this is: a right click on a named row offers to remove it. `None`: a menu that is as it is.
    kind: Option<crate::menu_layout::Kind>,
}

/// The top-left corner of each level on screen, keyed by the path of open submenus that leads to it.
type Placed = BTreeMap<Vec<usize>, Point<Pixels>>;

/// Popup mode: each level is a borderless Acrylic window (the material of Windows 11 menus),
/// positioned in screen space so menus are not clipped by the app window.
struct PopupState {
    /// Where the menu was opened, in screen (logical) coordinates.
    anchor: Point<Pixels>,
    /// The display the menu must stay on.
    area: Bounds<Pixels>,
    /// That display, named to every level window (`theme::popup_display`, issue 47).
    display: Option<DisplayId>,
    /// Open level windows with the layout key they were built for (shared with `Host`, so
    /// closing never has to read the view, which may be the one being updated).
    wins: Wins,
}

/// Identifies what a level window shows and where. Another path or place means another window; another size is set on the same
/// one (no flicker when entries arrive).
#[derive(Clone)]
struct LevelKey {
    path: Vec<usize>,
    bounds: Bounds<Pixels>,
}

type Wins = Rc<std::cell::RefCell<Vec<(AnyWindowHandle, LevelKey)>>>;

/// How often an open pop-up menu is looked at from outside (`watch_orphan`).
const ORPHAN_LOOK: Duration = Duration::from_millis(120);

#[derive(Clone)]
struct HostState {
    main: AnyWindowHandle,
    view: Entity<MenuView>,
    /// Focus to give back on close — kept here, not in the view, so closing from inside the
    /// menu's own handlers never has to read the view being updated.
    restore: Option<FocusHandle>,
    popup: bool,
    wins: Wins,
}

struct Host(Option<HostState>);
impl Global for Host {}

fn host(cx: &App) -> Option<HostState> {
    cx.try_global::<Host>().and_then(|h| h.0.clone())
}

/// Opens `menu` at `pos` (window coordinates), replacing any open menu.
pub fn show(menu: Menu, pos: Point<Pixels>, window: &mut Window, cx: &mut App) -> Entity<MenuView> {
    show_ex(menu, pos, None, window, cx)
}

fn show_ex(menu: Menu, pos: Point<Pixels>, liquid: Option<bool>, window: &mut Window, cx: &mut App) -> Entity<MenuView> {
    if host(cx).is_some() {
        close(window, cx);
    }
    let restore = window.focused(cx);
    let main = window.window_handle();
    let mut menu = menu;
    if !menu.quick.is_empty() && !cx.global::<crate::settings::Settings>().menu.quick_row {
        let mut rows = quick_rows(std::mem::take(&mut menu.quick), !menu.items.is_empty());
        rows.append(&mut menu.items);
        menu.items = rows;
    }
    let view = cx.new(|cx| MenuView {
        quick: menu.quick,
        root: Rc::new(tidy(menu.items)),
        pos,
        open: Vec::new(),
        hl: None,
        pending: Default::default(),
        hover_gen: 0,
        focus: cx.focus_handle(),
        popup: None,
        liquid: liquid.unwrap_or_else(|| crate::glass::liquid(crate::look::window::hwnd_of(window))),
        glides: RefCell::new(BTreeMap::new()),
        placed: RefCell::new(BTreeMap::new()),
        scrolls: RefCell::new(BTreeMap::new()),
        kind: None,
    });

    // Acrylic popups (Windows 11); elsewhere, with RF_INWINDOW_MENU=1 or after a failure the menu is drawn inside the window
    // (`platform::popup_windows`).
    if crate::platform::popup_windows() {
        let anchor = window.bounds().origin + pos;
        let area = window.display(cx).map(|d| d.bounds()).unwrap_or_else(|| window.bounds());
        let display = crate::theme::popup_display(window, cx);
        let wins: Wins = Default::default();
        view.update(cx, |m, _| m.popup = Some(PopupState { anchor, area, display, wins: wins.clone() }));
        cx.set_global(Host(Some(HostState { main, view: view.clone(), restore: restore.clone(), popup: true, wins })));
        crate::platform::gpui::KEEP_ACTIVE_LOOK.store(true, std::sync::atomic::Ordering::Relaxed);
        if sync_popups(&view, cx) {
            // follow level changes (submenus opening, shell items arriving)
            cx.observe(&view, |view, cx| {
                if host(cx).is_some_and(|h| h.view == view) {
                    sync_popups(&view, cx);
                }
            })
            .detach();
            watch_orphan(view.clone(), cx);
            return view;
        }
        log::warn!("menu: popup window failed, drawing in-window");
        crate::platform::gpui::KEEP_ACTIVE_LOOK.store(false, std::sync::atomic::Ordering::Relaxed);
        view.update(cx, |m, _| m.popup = None);
    }
    window.focus(&view.read(cx).focus.clone(), cx);
    cx.set_global(Host(Some(HostState { main, view: view.clone(), restore, popup: false, wins: Default::default() })));
    window.refresh();
    view
}

/// Whether any menu is open (toolbar buttons hide their tooltips meanwhile).
pub fn is_open(cx: &App) -> bool {
    host(cx).is_some()
}

/// The open in-window menu, if it belongs to `window` (the workspace paints it as its top layer).
pub fn current(window: &Window, cx: &App) -> Option<Entity<MenuView>> {
    let h = host(cx)?;
    (!h.popup && h.main == window.window_handle()).then_some(h.view)
}

/// The screen rectangle of a window of ours (device px); `None` when it is gone.
fn screen_rect(w: AnyWindowHandle, cx: &mut App) -> Option<leaf_sys::kit::Rect> {
    let hwnd = w.update(cx, |_, window, _| crate::look::window::hwnd_of(window)).ok()?;
    let (left, top, right, bottom) = leaf_sys::geom::window_rect(hwnd)?;
    Some(leaf_sys::kit::Rect { left, top, right, bottom })
}

/// Whether the window in front belongs to this process.
fn front_is_ours() -> bool {
    leaf_sys::process::front_is_ours()
}

/// Watches an open pop-up menu from outside and puts it away when the usual way cannot (`geo::menu_orphaned`: a menu whose window
/// never got the foreground is never told that it lost it). A look every [`ORPHAN_LOOK`] while this menu is the open one; nothing
/// runs once it is closed.
fn watch_orphan(view: Entity<MenuView>, cx: &mut App) {
    use leaf_sys::kit as geo;
    let opened = Instant::now();
    cx.spawn(async move |cx| {
        let mut was_down = geo::any_button_down();
        loop {
            cx.background_executor().timer(ORPHAN_LOOK).await;
            let go_on = cx.update(|cx| {
                let Some(h) = host(cx).filter(|h| h.view == view && h.popup) else { return false };
                let down = geo::any_button_down();
                let pressed = down && !std::mem::replace(&mut was_down, down);
                was_down = down;
                let wins: Vec<AnyWindowHandle> = h.wins.borrow().iter().map(|w| w.0).collect();
                // (a press counts as outside only when every window of the menu could be asked and none holds the pointer)
                let outside = pressed
                    && geo::cursor().is_some_and(|c| {
                        let rects: Vec<_> = wins.iter().filter_map(|w| screen_rect(*w, cx)).collect();
                        rects.len() == wins.len() && !rects.iter().any(|r| r.contains(c.0, c.1))
                    });
                if geo::menu_orphaned(outside, front_is_ours(), opened.elapsed().as_millis() as u64) {
                    log::info!("menu: put away by its watch (it was not the window in front)");
                    let _ = h.main.update(cx, |_, window, cx| close(window, cx));
                    return false;
                }
                true
            });
            if !go_on {
                break;
            }
        }
    })
    .detach();
}

/// Closes the open menu (if any) and gives focus back. `window` is the window whose handler
/// asks (the app window, or one of the menu's own popups).
pub fn close(window: &mut Window, cx: &mut App) {
    let Some(h) = host(cx) else { return };
    cx.set_global(Host(None));
    if !h.popup {
        if let Some(f) = h.restore {
            window.focus(&f, cx);
        }
        window.refresh();
        return;
    }
    crate::platform::gpui::KEEP_ACTIVE_LOOK.store(false, std::sync::atomic::Ordering::Relaxed);
    let wins: Vec<AnyWindowHandle> = h.wins.borrow().iter().map(|w| w.0).collect();
    // after the current update: a window can't be removed while it is the one being updated
    cx.defer(move |cx| {
        for w in wins {
            let _ = w.update(cx, |_, window, _| window.remove_window());
        }
        let _ = h.main.update(cx, |_, window, cx| {
            window.activate_window();
            if let Some(f) = &h.restore {
                window.focus(f, cx);
            }
            window.refresh();
        });
    });
}

/// Runs a menu command in the app window (never in a popup), after the menu is gone.
fn run_in_main(run: Run, window: &mut Window, cx: &mut App) {
    let main = host(cx).filter(|h| h.popup).map(|h| h.main);
    close(window, cx);
    match main {
        Some(main) => cx.defer(move |cx| {
            let _ = main.update(cx, |_, window, cx| run(window, cx));
        }),
        None => run(window, cx),
    }
}

/// Opens / rebuilds / closes level windows to match the menu state. False if the root popup
/// could not be created.
fn sync_popups(view: &Entity<MenuView>, cx: &mut App) -> bool {
    let (wanted, have, dark, liquid, display) = {
        let m = view.read(cx);
        let Some(pp) = &m.popup else { return false };
        let display = pp.display;
        let rects = m.layout(pp.area, pp.anchor);
        let wanted: Vec<LevelKey> = rects
            .iter()
            .enumerate()
            .map(|(lv, r)| LevelKey { path: m.open[..lv].to_vec(), bounds: *r })
            .collect();
        let have: Vec<(AnyWindowHandle, LevelKey)> = pp.wins.borrow().clone();
        (wanted, have, matches!(cx.window_appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark), m.liquid, display)
    };
    let dark = match crate::settings::theme_override() {
        crate::settings::ThemePref::Light => false,
        crate::settings::ThemePref::Dark | crate::settings::ThemePref::Black => true,
        crate::settings::ThemePref::System => dark,
    };
    let keep = have.iter().zip(&wanted).take_while(|(h, w)| h.1.path == w.path && h.1.bounds.origin == w.bounds.origin).count();
    let mut wins: Vec<(AnyWindowHandle, LevelKey)> = Vec::new();
    for ((handle, had), want) in have.iter().zip(&wanted).take(keep) {
        if had.bounds.size != want.bounds.size {
            let (handle, size) = (*handle, want.bounds.size);
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.resize(size));
            });
        }
        wins.push((*handle, want.clone()));
    }
    // open the new ones first (so focus moves to a menu window, never to nothing), then drop
    // the stale ones
    for (lv, key) in wanted.iter().enumerate().skip(keep) {
        match open_level(view.clone(), lv, key.bounds, lv == 0, dark, liquid, display, cx) {
            Some(h) => wins.push((h, key.clone())),
            None if lv == 0 => return false,
            None => break,
        }
    }
    let stale: Vec<AnyWindowHandle> = have[keep..].iter().map(|h| h.0).collect();
    if let Some(pp) = &view.read(cx).popup {
        *pp.wins.borrow_mut() = wins;
    }
    if !stale.is_empty() {
        cx.defer(move |cx| {
            for w in stale {
                let _ = w.update(cx, |_, window, _| window.remove_window());
            }
        });
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn open_level(
    view: Entity<MenuView>,
    level: usize,
    bounds: Bounds<Pixels>,
    focus: bool,
    dark: bool,
    liquid: bool,
    display: Option<DisplayId>,
    cx: &mut App,
) -> Option<AnyWindowHandle> {
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display,
        titlebar: None,
        focus,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        // over glass the window is see-through and the glass engine draws behind it (the view paints its own fill until it does)
        window_background: theme::popup_material(liquid),
        ..Default::default()
    };
    let r = cx.open_window(opts, move |w, cx| {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(h) = w.window_handle() {
            if let RawWindowHandle::Win32(h) = h.as_raw() {
                leaf_sys::window::set_dark_mode(h.hwnd.get(), dark);
                crate::glass::keep_out_of_capture(h.hwnd.get());
            }
        }
        cx.new(|cx| LevelView::new(view, level, liquid.then_some(dark), w, cx))
    });
    match r {
        Ok(h) => Some(h.into()),
        Err(e) => {
            log::warn!("menu popup: {e:#}");
            None
        }
    }
}

/// One level of a popup menu, filling its own Acrylic window.
struct LevelView {
    menu: Entity<MenuView>,
    level: usize,
    focus: FocusHandle,
    /// The glass behind this level's window, in the liquid look.
    glass: Option<PopupGlass>,
    _watch: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl LevelView {
    /// `liquid`: `Some(dark)` to sit on glass, `None` for the Acrylic window.
    fn new(menu: Entity<MenuView>, level: usize, liquid: Option<bool>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe(&menu, |_, _, cx| cx.notify()),
            // clicking anywhere outside the menu's windows closes it
            cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                if window.is_window_active() {
                    return;
                }
                let menu = this.menu.clone();
                cx.defer(move |cx| {
                    let Some(h) = host(cx).filter(|h| h.view == menu) else { return };
                    let ours: Vec<AnyWindowHandle> = h.wins.borrow().iter().map(|w| w.0).collect();
                    let active = cx.active_window();
                    if active.is_none_or(|a| !ours.contains(&a)) {
                        let _ = h.main.update(cx, |_, window, cx| close(window, cx));
                    }
                });
            }),
        ];
        let focus = cx.focus_handle();
        if level == 0 {
            window.focus(&focus, cx);
        }
        let glass = liquid.map(|dark| PopupGlass::start(crate::look::window::hwnd_of(window), dark));
        let watch = glass.is_some().then(|| glass_watch::watch(cx, |this: &mut Self| this.glass.as_mut()));
        Self { menu, level, focus, glass, _watch: watch, _subs: subs }
    }
}

impl Render for LevelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let level = self.level;
        let vh = f32::from(window.viewport_size().height);
        let panel = self.menu.update(cx, |m, cx| {
            let levels = m.levels();
            levels.get(level).cloned().map(|items| m.render_level(level, &items, &p, Some(vh), cx))
        });
        // the highlight capsule is still gliding: draw again next frame (and only then)
        if self.menu.read(cx).glide_busy(level) {
            window.request_animation_frame();
        }
        // over glass a wash, or the plain fill until the glass runs (never a see-through panel with nothing behind it)
        let fill = self.glass.as_ref().map(|g| glass_watch::panel_fill(p.dark, g.fallback())).or_else(|| theme::popup_fill(&p));
        div()
            .size_full()
            .when_some(fill, |d, f| d.bg(f))
            .track_focus(&self.focus)
            .text_color(p.text)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.menu.update(cx, |m, cx| m.on_key(ev, window, cx));
            }))
            .children(panel)
    }
}

// ---------- shell icons: one RenderImage per distinct bitmap, reused across menus ----------

#[derive(Default)]
struct IconCache(std::collections::HashMap<u64, Arc<RenderImage>>);
impl Global for IconCache {}

pub fn shell_icon(icon: &leaf_sys::ctxmenu::ShellIcon, cx: &mut App) -> Option<Arc<RenderImage>> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (icon.width, icon.height).hash(&mut h);
    icon.bgra.hash(&mut h);
    let key = h.finish();
    if !cx.has_global::<IconCache>() {
        cx.set_global(IconCache::default());
    }
    if let Some(img) = cx.global::<IconCache>().0.get(&key) {
        return Some(img.clone());
    }
    let buf = image::RgbaImage::from_raw(icon.width, icon.height, icon.bgra.clone())?;
    let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
    let cache = &mut cx.global_mut::<IconCache>().0;
    if cache.len() >= 256 {
        // rare (hundreds of distinct extension icons): start over, free the atlas tiles
        let old: Vec<Arc<RenderImage>> = cache.drain().map(|(_, v)| v).collect();
        cx.defer(move |cx| {
            for img in old {
                cx.drop_image(img, None);
            }
        });
    }
    cx.global_mut::<IconCache>().0.insert(key, img.clone());
    Some(img)
}

/// What the highlight capsule of one level does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Capsule {
    /// Sits behind this row.
    Row(usize),
    /// The pointer is on a row that cannot be chosen: no capsule is drawn, but its place is kept.
    Hidden,
    /// No row has it (and it forgets its place).
    Gone,
}

/// The row the highlight capsule sits behind in level `lv`: the keyboard's or the pointer's row (`hl` is (level, row)), else the row
/// whose submenu is open (`open[lv]`).
fn capsule_target(hl: Option<(usize, usize)>, open: &[usize], lv: usize, items: &[Item]) -> Capsule {
    let on_level = hl.filter(|&(l, ix)| l == lv && ix < items.len());
    if let Some((_, ix)) = on_level.filter(|&(_, ix)| items[ix].selectable()) {
        return Capsule::Row(ix);
    }
    if let Some(ix) = open.get(lv).copied().filter(|&ix| ix < items.len()) {
        return Capsule::Row(ix);
    }
    if on_level.is_some() { Capsule::Hidden } else { Capsule::Gone }
}

fn level_height(items: &[Item], quick: bool, m: &Metrics) -> f32 {
    m.pad_y * 2. + if quick { QUICK_H } else { 0. } + items.iter().map(|i| i.height(m)).sum::<f32>()
}

/// The scroll offset (zero or negative) that has row `ix` inside a list `view` high; `offset` itself when it already is.
fn revealed(items: &[Item], ix: usize, offset: f32, view: f32, m: &Metrics) -> f32 {
    let top: f32 = items.iter().take(ix).map(|i| i.height(m)).sum();
    let bottom = top + items.get(ix).map_or(0., |i| i.height(m));
    if top + offset < 0. {
        -top
    } else if bottom + offset > view {
        view - bottom
    } else {
        offset
    }
}

/// No separator at the start or the end, never two in a row.
pub(crate) fn tidy(items: Vec<Item>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    for it in items {
        if matches!(it, Item::Separator) && matches!(out.last(), None | Some(Item::Separator)) {
            continue;
        }
        out.push(it);
    }
    if matches!(out.last(), Some(Item::Separator)) {
        out.pop();
    }
    out
}

fn is_pending_row(item: &Item, key: &str) -> bool {
    matches!(item, Item::Sub { items: Sub::Pending { key: k, .. }, .. } if *k == key)
}

/// Takes the row of the lazy submenu `key` out of `items`.
pub fn take_pending_row(items: &mut Vec<Item>, key: &str) -> Option<Item> {
    let at = items.iter().position(|i| is_pending_row(i, key))?;
    Some(items.remove(at))
}

/// Whether the lazy submenu `key` has its row in `items`.
pub fn has_pending_row(items: &[Item], key: &str) -> bool {
    items.iter().any(|i| is_pending_row(i, key))
}

/// The "Show more options" row, filled in later.
pub fn more_row() -> Item {
    Item::Sub { label: crate::t!("Show more options").into(), icon: MenuIcon::Lucide(L::Ellipsis), items: Sub::Pending { key: "more", fallback: None }, click: None, id: Some(crate::menu_layout::MORE.into()) }
}

/// At most `max` of `items` as they are, the others in "Show more options" under them.
pub fn capped(items: &[Item], max: usize) -> Vec<Item> {
    let entries: Vec<usize> = items.iter().enumerate().filter(|(_, i)| !matches!(i, Item::Separator)).map(|(ix, _)| ix).collect();
    let Some(&cut) = entries.get(max) else { return items.to_vec() };
    let mut out = tidy(items[..cut].to_vec());
    out.push(Item::sub(crate::t!("Show more options"), MenuIcon::Lucide(L::Ellipsis), tidy(items[cut..].to_vec())).with_id(crate::menu_layout::MORE));
    out
}

/// `root` with the late items of the lazy submenu `key` in it, and the first row that may differ from before. They stand in the
/// place of its row; without one they go to the end after a separator. A submenu that could not be loaded keeps (or gets) its row,
/// which says so.
fn inlined(root: &[Item], key: &'static str, late: Option<&Pending>) -> (Vec<Item>, usize) {
    let row = root.iter().position(|i| is_pending_row(i, key));
    let at = row.unwrap_or(root.len());
    let mut out = root[..at].to_vec();
    match late {
        Some(Pending::Ready(items)) => {
            if row.is_none() {
                out.push(Item::Separator);
            }
            out.extend(items.iter().cloned());
        }
        Some(Pending::Failed) if row.is_none() => {
            out.push(Item::Separator);
            out.push(more_row());
        }
        _ => return (root.to_vec(), root.len()),
    }
    out.extend(root.iter().skip(at + 1).cloned());
    (tidy(out), at)
}

/// What `place_levels` needs to know of the menu beside the rows.
struct Shape<'a> {
    open: &'a [usize],
    /// The top level has the row of icon buttons.
    quick: bool,
    m: Metrics,
    /// How far each level's list is scrolled (zero or negative).
    scrolled: &'a [f32],
    /// How many levels (from the top one) keep the place they get now.
    stay: usize,
}

/// Rects of the levels inside `area`. Fixed width + known row heights mean positions are computed, not measured, so cascading
/// submenus flip left / move up before the first frame. A level that is in `placed` keeps its top-left corner: what arrives later
/// makes it grow downwards into the free room, then scroll, so no row on screen moves.
fn place_levels(levels: &[Rc<Vec<Item>>], shape: &Shape, area: Bounds<Pixels>, anchor: Point<Pixels>, placed: &mut Placed) -> Vec<Bounds<Pixels>> {
    let m = &shape.m;
    let (ax, ay) = (f32::from(area.origin.x), f32::from(area.origin.y));
    let (right, bottom) = (ax + f32::from(area.size.width), ay + f32::from(area.size.height));
    let max_h = (bottom - ay - 2. * EDGE).max(m.row_h);
    let mut out: Vec<Bounds<Pixels>> = Vec::new();
    for (lv, items) in levels.iter().enumerate() {
        let quick = lv == 0 && shape.quick;
        let h = level_height(items, quick, m).min(max_h);
        let path = shape.open.get(..lv).unwrap_or(shape.open).to_vec();
        let (x, y) = match (placed.get(&path), out.last()) {
            (Some(at), _) => (f32::from(at.x), f32::from(at.y)),
            (None, None) => {
                let (px_, py_) = (f32::from(anchor.x), f32::from(anchor.y));
                let mut x = if px_ + W > right - EDGE { px_ - W } else { px_ };
                x = x.clamp(ax + EDGE, (right - EDGE - W).max(ax + EDGE));
                let mut y = if py_ + h > bottom - EDGE { py_ - h } else { py_ };
                if y < ay + EDGE {
                    y = (bottom - EDGE - h).max(ay + EDGE);
                }
                (x, y)
            }
            (None, Some(prev)) => {
                let (px0, py0) = (f32::from(prev.origin.x), f32::from(prev.origin.y));
                let parent = &levels[lv - 1];
                let ix = shape.open[lv - 1];
                let parent_quick = lv == 1 && shape.quick;
                let above: f32 = parent[..ix].iter().map(|i| i.height(m)).sum();
                let row_y = py0 + m.pad_y + if parent_quick { QUICK_H } else { 0. } + above + shape.scrolled.get(lv - 1).copied().unwrap_or(0.);
                let mut x = px0 + W - 2.;
                if x + W > right - EDGE {
                    x = px0 - W + 2.;
                }
                x = x.max(ax + EDGE);
                let mut y = row_y - m.pad_y;
                if y + h > bottom - EDGE {
                    y = (bottom - EDGE - h).max(ay + EDGE);
                }
                (x, y)
            }
        };
        if lv < shape.stay {
            placed.insert(path, point(px(x), px(y)));
        }
        let h = h.min(bottom - EDGE - y).max(m.row_h);
        out.push(Bounds::new(point(px(x), px(y)), size(px(W), px(h))));
    }
    out
}

/// The mark at an edge of a list where more rows are: a small chevron on a pill, over the rows.
fn scroll_cue(up: bool, p: &Palette) -> Div {
    div()
        .absolute()
        .left_0()
        .right_0()
        .when(up, |d| d.top_0())
        .when(!up, |d| d.bottom_0())
        .flex()
        .justify_center()
        .child(
            div()
                .w(px(44.))
                .h(px(14.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(p.card_bg)
                .border_1()
                .border_color(p.border)
                .child(Icon::new(if up { L::ChevronUp } else { L::ChevronDown }).size(px(12.)).text_color(p.text_secondary)),
        )
}

impl MenuView {
    /// Replaces the top-level items (a drop-down whose content arrives late).
    pub fn set_root(&mut self, items: Vec<Item>, cx: &mut Context<Self>) {
        self.root = Rc::new(items);
        self.open.clear();
        self.hl = None;
        self.glides.borrow_mut().clear();
        cx.notify();
    }

    /// Puts the (loaded) items of the lazy submenu `key` into the top level: in the place of its row, or at the end when the menu
    /// has no such row. The open submenu and the highlight stay when the rows before them are unchanged.
    pub fn inline_pending(&mut self, key: &'static str, cx: &mut Context<Self>) {
        let (root, at) = inlined(&self.root, key, self.pending.get(key));
        self.root = Rc::new(root);
        if self.open.first().is_some_and(|&ix| ix >= at) {
            self.open.clear();
            self.glides.borrow_mut().clear();
        }
        // (a highlight in a submenu goes with its submenu)
        if self.hl.is_some_and(|(lv, ix)| if lv == 0 { ix >= at } else { self.open.is_empty() }) {
            self.hl = None;
        }
        cx.notify();
    }

    /// This is one of the menus the user can change.
    pub fn set_kind(&mut self, kind: crate::menu_layout::Kind) {
        self.kind = Some(kind);
    }

    /// More rows at the end of the top level, under a line: no row on screen moves.
    pub fn append(&mut self, items: Vec<Item>, cx: &mut Context<Self>) {
        if items.is_empty() {
            return;
        }
        let mut root = self.root.to_vec();
        root.push(Item::Separator);
        root.extend(items);
        self.root = Rc::new(tidy(root));
        cx.notify();
    }

    /// A right click on row `ix` of `level`: the small menu that removes it (`menu_layout::row_menu`), in this one's place.
    fn change_row(&mut self, level: usize, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = self.kind else { return };
        let levels = self.levels();
        let Some(item) = levels.get(level).and_then(|l| l.get(ix)) else { return };
        let (Some(id), Some(label)) = (item.id().map(SharedString::new), item.label()) else { return };
        let pos = self.pos;
        run_in_main(Rc::new(move |w, cx| crate::menu_layout::row_menu(kind, id.clone(), label.clone(), level > 0, pos, w, cx)), window, cx);
    }

    pub fn set_pending(&mut self, key: &'static str, p: Pending, cx: &mut Context<Self>) {
        self.pending.insert(key, p);
        cx.notify();
    }

    fn sub_items(&self, item: &Item) -> Option<Rc<Vec<Item>>> {
        match item {
            Item::Sub { items: Sub::Items(v), .. } => Some(v.clone()),
            Item::Sub { items: Sub::Pending { key, fallback }, .. } => Some(match (self.pending.get(key), fallback) {
                (Some(Pending::Ready(v)), _) if !v.is_empty() => v.clone(),
                (Some(Pending::Ready(_) | Pending::Failed), Some(f)) | (None, Some(f)) => f.clone(),
                (Some(Pending::Ready(_)), None) => Rc::new(vec![placeholder(crate::t!("No more options"))]),
                (None, None) => Rc::new(vec![placeholder(crate::t!("Loading…"))]),
                (Some(Pending::Failed), None) => Rc::new(vec![placeholder(crate::t!("Couldn't load options"))]),
            }),
            _ => None,
        }
    }

    /// Items of every visible level: root, then each open submenu.
    fn levels(&self) -> Vec<Rc<Vec<Item>>> {
        let mut out = vec![self.root.clone()];
        for &ix in &self.open {
            let Some(item) = out.last().and_then(|l| l.get(ix)).cloned() else { break };
            match self.sub_items(&item) {
                Some(v) => out.push(v),
                None => break,
            }
        }
        out
    }

    fn activate(&mut self, level: usize, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_as(level, ix, false, window, cx)
    }

    /// `open_sub`: a submenu row opens its submenu even when a click on it does something (the right arrow).
    fn activate_as(&mut self, level: usize, ix: usize, open_sub: bool, window: &mut Window, cx: &mut Context<Self>) {
        let levels = self.levels();
        let Some(item) = levels.get(level).and_then(|l| l.get(ix)).cloned() else { return };
        match item {
            Item::Action { enabled: true, run, .. } => run_in_main(run, window, cx),
            Item::Sub { click: Some(run), .. } if !open_sub => run_in_main(run, window, cx),
            Item::Sub { .. } => {
                self.open.truncate(level);
                self.open.push(ix);
                self.hl = Some((level + 1, usize::MAX));
                self.skip_to_selectable(1, cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn hover_row(&mut self, level: usize, ix: usize, is_sub: bool, cx: &mut Context<Self>) {
        self.hl = Some((level, ix));
        self.hover_gen += 1;
        let gen_ = self.hover_gen;
        // already showing exactly this: nothing to schedule
        if is_sub && self.open.len() == level + 1 && self.open[level] == ix {
            cx.notify();
            return;
        }
        if !is_sub && self.open.len() <= level {
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_DELAY).await;
            let _ = this.update(cx, |m, cx| {
                if m.hover_gen != gen_ {
                    return;
                }
                m.open.truncate(level);
                if is_sub {
                    m.open.push(ix);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Moves the keyboard highlight within its level by `dir`, skipping separators.
    fn skip_to_selectable(&mut self, dir: isize, _cx: &mut Context<Self>) {
        let levels = self.levels();
        let (lv, start) = self.hl.unwrap_or((0, usize::MAX));
        let Some(items) = levels.get(lv) else { return };
        let n = items.len() as isize;
        if n == 0 {
            return;
        }
        // usize::MAX = "before the first / after the last"
        let mut i = if start == usize::MAX { if dir > 0 { -1 } else { n } } else { start as isize };
        for _ in 0..n {
            i = (i + dir).rem_euclid(n);
            if items[i as usize].selectable() {
                self.hl = Some((lv, i as usize));
                self.reveal_highlight();
                return;
            }
        }
    }

    /// Scrolls the highlighted row's level so that the keys never walk the highlight out of sight.
    fn reveal_highlight(&self) {
        let Some((lv, ix)) = self.hl else { return };
        let levels = self.levels();
        let (Some(items), Some(path)) = (levels.get(lv), self.open.get(..lv)) else { return };
        // (no handle, or one that was never drawn scrolling: the level is at its top)
        let Some(handle) = self.scrolls.borrow().get(path).cloned() else { return };
        let view = f32::from(handle.bounds().size.height);
        if view > 0. {
            let at = handle.offset();
            handle.set_offset(point(at.x, px(revealed(items, ix, f32::from(at.y), view, &liquid::metrics(self.liquid)))));
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        match key {
            "escape" => close(window, cx),
            "down" | "up" => {
                if self.hl.is_none() {
                    self.hl = Some((self.open.len(), usize::MAX));
                }
                self.skip_to_selectable(if key == "down" { 1 } else { -1 }, cx);
                cx.notify();
            }
            "right" => {
                if let Some((lv, ix)) = self.hl {
                    let is_sub = self.levels().get(lv).and_then(|l| l.get(ix)).is_some_and(|i| matches!(i, Item::Sub { .. }));
                    if is_sub {
                        self.activate_as(lv, ix, true, window, cx);
                    }
                }
            }
            "left" => {
                if let Some((lv, _)) = self.hl.filter(|(lv, _)| *lv > 0) {
                    let parent = self.open[lv - 1];
                    self.open.truncate(lv - 1);
                    self.hl = Some((lv - 1, parent));
                    self.reveal_highlight();
                    cx.notify();
                }
            }
            "enter" | "space" => {
                if let Some((lv, ix)) = self.hl {
                    self.activate(lv, ix, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn render_quick(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut row = h_flex().h(px(QUICK_H - 1.)).px_1().gap_1().items_center();
        for (i, q) in self.quick.iter().enumerate() {
            let run = q.run.clone();
            // (with the key the user has now, not the built-in one the text names)
            let tip: SharedString = crate::registry::keyed_tip(&q.tip).into();
            row = row.child(
                div()
                    .id(("mq", i))
                    .w(px(36.))
                    .h(px(32.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
                    .text_color(if q.enabled { p.text } else { p.text_tertiary })
                    .when(q.enabled, |d| {
                        d.hover(|s| s.bg(p.hover))
                            .active(|s| s.bg(p.pressed))
                            .on_click(cx.listener(move |_, _, window, cx| run_in_main(run.clone(), window, cx)))
                    })
                    .child(Icon::new(q.icon).size(px(16.))),
            );
        }
        // a right press on the icons does nothing (it used to switch the icon row off for good)
        let row = row.on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
        v_flex().child(row).child(div().h(px(1.)).mx(px(-liquid::metrics(self.liquid).pad_x)).bg(p.divider)).into_any_element()
    }

    fn capsule_row(&self, lv: usize, items: &[Item]) -> Capsule {
        capsule_target(self.hl, &self.open, lv, items)
    }

    /// Where the capsule of level `lv` is drawn now (top, in the list's own coordinates), or `None` when no row has it. The capsule
    /// glides: a new row aims it there and it moves over about 120 ms.
    fn capsule_top(&self, lv: usize, items: &[Item], m: &Metrics) -> Option<f32> {
        let key = self.open.get(..lv).unwrap_or(&self.open).to_vec();
        let ix = match self.capsule_row(lv, items) {
            Capsule::Row(ix) => ix,
            // over a row that cannot be chosen: not drawn, but it keeps its place, so the next row it goes to is a glide from there
            Capsule::Hidden => return None,
            Capsule::Gone => {
                self.glides.borrow_mut().remove(&key);
                return None;
            }
        };
        let row_top: f32 = items[..ix].iter().map(|i| i.height(m)).sum();
        let to = liquid::highlight_top(row_top, m);
        let mut all = self.glides.borrow_mut();
        let g = all.entry(key).or_insert_with(|| Glide::at(to));
        Some(g.aim(to, Instant::now(), crate::settings::animations()))
    }

    /// Whether the capsule of level `lv` is still on its way.
    fn glide_busy(&self, lv: usize) -> bool {
        if !self.liquid {
            return false;
        }
        let key = self.open.get(..lv).unwrap_or(&self.open).to_vec();
        self.glides.borrow().get(&key).is_some_and(|g| g.running(Instant::now(), crate::settings::animations()))
    }

    /// Whether any level has a capsule on its way (the in-window menu draws all its levels in one view).
    fn any_glide_busy(&self) -> bool {
        (0..=self.open.len()).any(|lv| self.glide_busy(lv))
    }

    /// `column`: the level reserves the leading tick column (liquid look, some row ticked).
    fn render_row(&self, level: usize, ix: usize, item: &Item, column: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let highlighted = self.hl == Some((level, ix)) || self.open.get(level) == Some(&ix);
        let m = liquid::metrics(self.liquid);
        match item {
            Item::Separator => div()
                .h(px(m.sep_h))
                .flex()
                .items_center()
                .child(div().h(px(1.)).flex_1().mx(px(m.sep_inset)).bg(p.divider))
                .into_any_element(),
            Item::Action { label, icon, hint, enabled, checked, .. } => {
                let enabled = *enabled;
                let content = if self.liquid {
                    // the tick is in the leading column and the icon keeps its place after it
                    row_content(label.clone(), icon.clone(), hint.clone(), false, enabled, liquid::tick_slot(column, *checked), p)
                } else {
                    row_content(label.clone(), if *checked { MenuIcon::Lucide(L::Check) } else { icon.clone() }, hint.clone(), false, enabled, liquid::TickSlot::None, p)
                };
                div()
                    .id(("mr", level * 1000 + ix))
                    .h(px(m.row_h))
                    // (the liquid highlight is the capsule behind the rows, not a fill of the row)
                    .when(!self.liquid, |d| d.rounded(px(4.)).when(highlighted && enabled, |d| d.bg(p.hover)).when(enabled, |d| d.active(|s| s.bg(p.pressed))))
                    .on_hover(cx.listener(move |m, on: &bool, _, cx| {
                        if *on {
                            m.hover_row(level, ix, false, cx)
                        }
                    }))
                    .when(enabled, |d| d.on_click(cx.listener(move |m, _, window, cx| m.activate(level, ix, window, cx))))
                    .on_mouse_down(MouseButton::Right, cx.listener(move |m, _, window, cx| m.change_row(level, ix, window, cx)))
                    .child(content)
                    .into_any_element()
            }
            Item::Sub { label, icon, .. } => div()
                .id(("mr", level * 1000 + ix))
                .h(px(m.row_h))
                .when(!self.liquid, |d| d.rounded(px(4.)).when(highlighted, |d| d.bg(p.hover)))
                .on_hover(cx.listener(move |m, on: &bool, _, cx| {
                    if *on {
                        m.hover_row(level, ix, true, cx)
                    }
                }))
                .on_click(cx.listener(move |m, _, window, cx| m.activate(level, ix, window, cx)))
                .on_mouse_down(MouseButton::Right, cx.listener(move |m, _, window, cx| m.change_row(level, ix, window, cx)))
                .child(row_content(label.clone(), icon.clone(), None, true, true, liquid::tick_slot(column, false), p))
                .into_any_element(),
        }
    }
}

fn placeholder(text: &str) -> Item {
    Item::Action { label: text.to_string().into(), icon: MenuIcon::None, hint: None, enabled: false, checked: false, run: Rc::new(|_, _| {}), id: None }
}

pub(crate) fn icon_el(icon: MenuIcon) -> AnyElement {
    match icon {
        MenuIcon::None => div().into_any_element(),
        MenuIcon::Lucide(l) => Icon::new(l).size(px(16.)).into_any_element(),
        MenuIcon::Tinted(l, c) => Icon::new(l).size(px(16.)).text_color(c).into_any_element(),
        MenuIcon::Image(img) => gpui_kit::img(img).size(px(16.)).into_any_element(),
        MenuIcon::Dot(c) => div().size(px(10.)).rounded_full().bg(c).into_any_element(),
    }
}

fn row_content(label: SharedString, icon: MenuIcon, hint: Option<SharedString>, sub: bool, enabled: bool, tick: liquid::TickSlot, p: &Palette) -> AnyElement {
    h_flex()
        .h_full()
        .px_3()
        .gap_3()
        .items_center()
        .text_sm()
        .text_color(if enabled { p.text } else { p.text_tertiary })
        .children(liquid::tick_cell(tick, if enabled { p.text } else { p.text_tertiary }))
        .child(div().w(px(16.)).flex_shrink_0().flex().items_center().justify_center().child(icon_el(icon)))
        .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(label))
        .children(hint.map(|h| div().flex_shrink_0().text_xs().text_color(p.text_secondary).child(h)))
        .when(sub, |d| d.child(Icon::new(L::ChevronRight).size(px(12.)).text_color(p.text_secondary)))
        .into_any_element()
}

impl MenuView {
    /// Rects of every visible level inside `area`, for a menu opened at `anchor` (same space:
    /// window-local for the in-window menu, screen for popups).
    fn layout(&self, area: Bounds<Pixels>, anchor: Point<Pixels>) -> Vec<Bounds<Pixels>> {
        let levels = self.levels();
        // a level that was closed is placed (and scrolled) anew the next time
        self.placed.borrow_mut().retain(|path, _| self.open.starts_with(path));
        self.scrolls.borrow_mut().retain(|path, _| self.open.starts_with(path));
        let scrolled: Vec<f32> = (0..levels.len())
            .map(|lv| self.open.get(..lv).and_then(|p| self.scrolls.borrow().get(p).map(|s| f32::from(s.offset().y))).unwrap_or(0.))
            .collect();
        // a submenu that only says "Loading…" is not where its items have to stay
        let loading = self.open.len().checked_sub(1).is_some_and(|d| {
            matches!(levels.get(d).and_then(|l| l.get(self.open[d])), Some(Item::Sub { items: Sub::Pending { key, fallback: None }, .. }) if !self.pending.contains_key(key))
        });
        let stay = levels.len() - usize::from(loading && levels.len() == self.open.len() + 1);
        let shape = Shape { open: &self.open, quick: !self.quick.is_empty(), m: liquid::metrics(self.liquid), scrolled: &scrolled, stay };
        place_levels(&levels, &shape, area, anchor, &mut self.placed.borrow_mut())
    }

    /// Content of one level (quick row + rows), scrolling when taller than `max_h`.
    fn render_level(&self, lv: usize, items: &Rc<Vec<Item>>, p: &Palette, max_h: Option<f32>, cx: &mut Context<Self>) -> AnyElement {
        let m = liquid::metrics(self.liquid);
        let quick = lv == 0 && !self.quick.is_empty();
        let full = level_height(items, quick, &m);
        let scroll = max_h.is_some_and(|mh| full > mh + 0.5);
        let list_max = max_h.unwrap_or(full) - 2. * m.pad_y - if quick { QUICK_H } else { 0. };
        let handle = self.scrolls.borrow_mut().entry(self.open.get(..lv).unwrap_or(&self.open).to_vec()).or_default().clone();
        // (the offset is zero or negative)
        let offset = f32::from(handle.offset().y);
        let more_above = scroll && offset < -0.5;
        let more_below = scroll && full - 2. * m.pad_y - if quick { QUICK_H } else { 0. } + offset > list_max + 0.5;
        let mut list = v_flex().id(("menu-list", lv)).relative().when(scroll, |d| d.max_h(px(list_max)).overflow_y_scroll().track_scroll(&handle));
        // the leading tick column: only in the liquid look, only when some row of this level is ticked
        let column = liquid::has_tick_column(self.liquid, items.iter().any(|i| matches!(i, Item::Action { checked: true, .. })));
        if self.liquid {
            // one capsule behind the rows (the list's first child), gliding from row to row
            if let Some(top) = self.capsule_top(lv, items, &m) {
                list = list.child(liquid::highlight_capsule(top, &m, p.dark));
            }
        }
        for (ix, item) in items.iter().enumerate() {
            list = list.child(self.render_row(lv, ix, item, column, p, cx));
        }
        v_flex()
            .w_full()
            .px(px(m.pad_x))
            .py(px(m.pad_y))
            .when(quick, |d| d.child(self.render_quick(p, cx)))
            .child(div().relative().child(list).when(more_above, |d| d.child(scroll_cue(true, p))).when(more_below, |d| d.child(scroll_cue(false, p))))
            .into_any_element()
    }
}

impl Render for MenuView {
    /// The in-window fallback (popup mode renders through `LevelView`s instead).
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        // (Linux: the surface has a shadow border around the window, which `viewport_size` and pointer positions count and this
        // layer, inside it, does not; zero elsewhere and when maximized)
        let (vp, pad) = (window.viewport_size(), gpui_kit::component::window_paddings(window));
        let area = Bounds::new(point(px(0.), px(0.)), size(vp.width - pad.left - pad.right, vp.height - pad.top - pad.bottom));
        let levels = self.levels();
        let rects = self.layout(area, self.pos - point(pad.left, pad.top));
        let mut panels: Vec<AnyElement> = Vec::new();
        for (lv, (items, r)) in levels.iter().zip(&rects).enumerate() {
            let (x, y) = (f32::from(r.origin.x), f32::from(r.origin.y));
            let content = self.render_level(lv, items, &p, Some(f32::from(r.size.height)), cx);
            panels.push(
                div()
                    .id(("menu", lv))
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(W))
                    .rounded(theme::RADIUS)
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .text_color(p.text)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .child(content)
                    // Fluent flyout entrance: a short fade with a few pixels of drop
                    .with_animation(("menu-in", lv), Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint()), move |el, t| {
                        el.opacity(t).top(px(y - 6. * (1. - t)))
                    })
                    .into_any_element(),
            );
        }

        // a highlight capsule still on its way: draw again next frame (and only then)
        if self.any_glide_busy() {
            window.request_animation_frame();
        }
        div()
            .id("menu-layer")
            .absolute()
            .inset_0()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|m, ev: &KeyDownEvent, window, cx| m.on_key(ev, window, cx)))
            // click-away
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _, window, cx| close(window, cx)))
            // right-click elsewhere: the click also reaches the list below, which may open a
            // new menu (in either order) — only close if this menu is still the open one
            .on_mouse_down(MouseButton::Right, cx.listener(|_, _, window, cx| {
                let me = cx.entity_id();
                if host(cx).is_some_and(|h| h.view.entity_id() == me) {
                    close(window, cx)
                }
            }))
            .on_scroll(cx.listener(|_, _, window, cx| close(window, cx)))
            .children(panels)
    }
}

#[cfg(test)]
mod tests {
    use super::{Capsule, EDGE, Item, MenuIcon, Pending, Placed, QUICK_H, Shape, capped, capsule_target, inlined, level_height, more_row, place_levels, revealed};
    use gpui_kit::{Bounds, point, px, size};
    use std::rc::Rc;
    use crate::liquid::metrics;

    fn rows(n: usize, seps: usize) -> Vec<Item> {
        let mut v: Vec<Item> = (0..n).map(|i| Item::action(format!("row {i}"), MenuIcon::None, |_, _| {})).collect();
        v.extend((0..seps).map(|_| Item::Separator));
        v
    }

    fn label(i: &Item) -> String {
        match i {
            Item::Separator => "-".into(),
            Item::Action { label, .. } | Item::Sub { label, .. } => label.to_string(),
        }
    }

    #[test]
    fn the_highlighted_row_is_scrolled_into_view() {
        let m = metrics(false);
        let items = rows(20, 0);
        let view = 5. * m.row_h;
        assert_eq!(revealed(&items, 3, 0., view, &m), 0., "in view: nothing moves");
        assert_eq!(revealed(&items, 9, 0., view, &m), -5. * m.row_h, "below: it becomes the last one");
        assert_eq!(revealed(&items, 2, -5. * m.row_h, view, &m), -2. * m.row_h, "above: it becomes the first one");
    }

    #[test]
    fn late_entries_move_no_row_that_is_on_screen() {
        let m = metrics(false);
        let area = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let late = Pending::Ready(Rc::new(rows(20, 0)));
        for y in [20., 500., 1070.] {
            // with the placeholder row in the menu (a phone's folder) and without one (the file list)
            for placeholder in [true, false] {
                let mut before = rows(10, 0);
                before.push(Item::Separator);
                before.push(if placeholder { more_row() } else { Item::action("last", MenuIcon::None, |_, _| {}) });
                let shape = Shape { open: &[], quick: true, m, scrolled: &[0.], stay: 1 };
                let mut placed = Placed::new();
                let at = point(px(400.), px(y));
                let first = place_levels(&[Rc::new(before.clone())], &shape, area, at, &mut placed)[0];
                let (after, changed) = inlined(&before, "more", Some(&late));
                assert_eq!(changed, if placeholder { 11 } else { 12 });
                let then = place_levels(&[Rc::new(after.clone())], &shape, area, at, &mut placed)[0];
                assert_eq!(then.origin, first.origin, "opened at {y}");
                // the rows before what arrived are the same ones, so they are where they were
                let kept = changed.min(before.len());
                assert_eq!(after[..kept].iter().map(label).collect::<Vec<_>>(), before[..kept].iter().map(label).collect::<Vec<_>>());
                assert!(then.size.height >= first.size.height, "it grows downwards");
                assert!(f32::from(then.origin.y + then.size.height) <= 1080. - EDGE, "and stays on the screen (then it scrolls)");
                assert!(f32::from(first.size.height) > 10. * m.row_h + QUICK_H);
            }
        }
    }

    #[test]
    fn a_submenu_of_a_scrolled_list_opens_beside_its_row() {
        let m = metrics(false);
        let area = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let root = Rc::new(rows(20, 0));
        let sub = Rc::new(rows(2, 0));
        let shape = Shape { open: &[10], quick: false, m, scrolled: &[-64., 0.], stay: 2 };
        let r = place_levels(&[root, sub], &shape, area, point(px(100.), px(100.)), &mut Placed::new());
        assert_eq!(f32::from(r[1].origin.y), 100. + 10. * m.row_h - 64.);
    }

    #[test]
    fn eight_entries_stand_in_the_menu_the_rest_under_show_more_options() {
        let names = |v: &[Item]| v.iter().map(label).collect::<Vec<_>>();
        // eight and a separator: all of them, no submenu row
        let mut eight = rows(8, 0);
        eight.insert(3, Item::Separator);
        assert_eq!(names(&capped(&eight, 8)), names(&eight));
        let mut many = rows(11, 0);
        many.insert(8, Item::Separator);
        let got = capped(&many, 8);
        assert_eq!(got.len(), 9);
        assert_eq!(names(&got[..8]), names(&many[..8]));
        let Item::Sub { label, items: super::Sub::Items(rest), .. } = &got[8] else { panic!("the ninth row is the submenu") };
        assert_eq!(label.to_string(), "Show more options");
        assert_eq!(names(rest), ["row 8", "row 9", "row 10"]);
    }

    #[test]
    fn the_classic_menu_keeps_its_measures() {
        let m = metrics(false);
        // 4 px above and below, 32 px rows, 9 px separators: what the menu always was
        assert_eq!(level_height(&rows(5, 2), false, &m), 8.0 + 5.0 * 32.0 + 2.0 * 9.0);
        // the quick row of icon buttons sits on top
        assert_eq!(level_height(&rows(1, 0), true, &m), 8.0 + 45.0 + 32.0);
    }

    #[test]
    fn the_capsule_follows_the_pointer_and_keeps_its_place_over_a_disabled_row() {
        let items = vec![
            Item::action("a", MenuIcon::None, |_, _| {}),
            Item::action("b (disabled)", MenuIcon::None, |_, _| {}).enabled(false),
            Item::Separator,
            Item::action("c", MenuIcon::None, |_, _| {}),
            Item::sub("d", MenuIcon::None, vec![]),
        ];
        // a chosen row, a sub
        assert_eq!(capsule_target(Some((0, 0)), &[], 0, &items), Capsule::Row(0));
        assert_eq!(capsule_target(Some((0, 4)), &[], 0, &items), Capsule::Row(4));
        // on a disabled row (or a separator) there is no capsule but it is not forgotten: a -> b -> c glides from a to c
        assert_eq!(capsule_target(Some((0, 1)), &[], 0, &items), Capsule::Hidden);
        assert_eq!(capsule_target(Some((0, 2)), &[], 0, &items), Capsule::Hidden);
        // nothing highlighted in this level (the highlight is in another one): it is gone
        assert_eq!(capsule_target(None, &[], 0, &items), Capsule::Gone);
        assert_eq!(capsule_target(Some((1, 0)), &[], 0, &items), Capsule::Gone);
        // a row beyond the level (the items changed under the highlight) is not a row
        assert_eq!(capsule_target(Some((0, 9)), &[], 0, &items), Capsule::Gone);
        // the row whose submenu is open keeps the capsule while the pointer is in the submenu, and over a disabled row of this level
        assert_eq!(capsule_target(Some((1, 0)), &[4], 0, &items), Capsule::Row(4));
        assert_eq!(capsule_target(Some((0, 1)), &[4], 0, &items), Capsule::Row(4));
        // ... but a chosen row under the pointer wins
        assert_eq!(capsule_target(Some((0, 0)), &[4], 0, &items), Capsule::Row(0));
    }

    #[test]
    fn the_liquid_menu_has_34_px_rows_and_6_px_above_and_below() {
        let m = metrics(true);
        assert_eq!(level_height(&rows(5, 2), false, &m), 12.0 + 5.0 * 34.0 + 2.0 * 9.0);
        assert_eq!(Item::Separator.height(&m), 9.0);
        assert_eq!(rows(1, 0)[0].height(&m), 34.0);
    }
}
