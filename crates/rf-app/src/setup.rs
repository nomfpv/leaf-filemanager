//! Settings > Features (one switch per part of leaf, `modules.rs`), the setup guide and the first-use tip strips.
//!
//! The guide is a window of its own ("Set up leaf") that goes through every setting with a live preview: Start, what you use leaf
//! for, the steps of `tour.rs` (the real cards of the Settings pages on the left, the preview on the right) and what differs from
//! leaf's defaults at the end. Every change is written at once by the card's own code. "Undo everything" puts back only the settings
//! the guide shows, from a copy taken when it opened: everything else (sessions, hosts, pins, sign-ins) changes meanwhile and stays.

pub mod plan;
mod scenes;
pub mod stage;
pub mod tour;

use std::collections::HashSet;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use serde::Serialize;
use serde::de::DeserializeOwned;

use self::plan::{Chapter, Item, Scene, Step};
use self::stage::View;
use self::tour::STEPS;
use crate::look::config::LookSettings;
use crate::modules::{self, Module, PROFILES, Spec};
use crate::settings::{self, Settings};
use crate::settings_view::{self, Page, button, card_body, section, shell, switch};
use crate::t;
use crate::theme::{self, Palette};

// ---------------------------------------------------------------- the module cards (Settings > Features, and the setup)

/// One module: icon, name, one line, the helper programs' state, and its switch. `toggle` flips it (the setup stages the change,
/// Settings makes it).
pub fn module_card(p: &Palette, spec: &'static Spec, on: bool, s: &Settings, toggle: impl Fn(&mut Window, &mut App) + 'static) -> AnyElement {
    let mut lines: Vec<String> = vec![crate::i18n::t(spec.desc).to_string()];
    lines.push(format!("{} {}", crate::i18n::t("Off hides:"), crate::i18n::t(spec.hides)));
    if let Some(n) = spec.needs {
        lines.push(format!("{} {}.", crate::i18n::t("Needs"), crate::i18n::t(modules::spec(n).name)));
    }
    if !spec.restart_note.is_empty() {
        lines.push(crate::i18n::t(spec.restart_note).to_string());
    }
    for h in spec.helpers {
        let (found, version) = h.found(s);
        lines.push(match (found, version) {
            (true, Some(v)) => format!("{} {}, {} {v}", h.name(), crate::i18n::t("found"), crate::i18n::t("version")),
            (true, None) => format!("{} {}", h.name(), crate::i18n::t("found")),
            (false, _) => format!("{} {}: {} `{}`", h.name(), crate::i18n::t("not found"), crate::i18n::t("install with"), h.install()),
        });
    }
    shell(p)
        .child(card_body(p, spec.icon, crate::i18n::t(spec.name).into(), Some(lines.join("\n").into()), Some(switch(("module", spec.module as usize), p, on, toggle))))
        .into_any_element()
}

/// A Settings page of a module that is off: one line and a "Turn on" button.
pub fn off_card(p: &Palette, m: Module) -> AnyElement {
    let spec = modules::spec(m);
    shell(p)
        .child(card_body(
            p,
            spec.icon,
            format!("{}: {}", crate::i18n::t(spec.name), crate::i18n::t("off")).into(),
            Some(crate::i18n::t(spec.desc).to_string().into()),
            Some(button(("module-on", m as usize), p, t!("Turn on"), move |_, cx| settings::update(cx, |s| modules::set(s, m, true)))),
        ))
        .into_any_element()
}

/// The page of Settings > Features.
pub fn features_page(p: &Palette, s: &Settings, _cx: &mut App) -> Vec<AnyElement> {
    let mut v: Vec<AnyElement> = vec![div()
        .pb_2()
        .text_sm()
        .text_color(p.text_secondary)
        .child(t!("Switch whole parts of leaf off when you do not use them: their commands, menu rows, sidebar sections and Home widgets go away and nothing of them runs. What they saved stays, and turning one on brings everything back."))
        .into_any_element()];
    for spec in modules::MODULES {
        let (m, on) = (spec.module, modules::own_on(s, spec.module));
        v.push(module_card(p, spec, on, s, move |_, cx| settings::update(cx, |s| modules::set(s, m, !on))));
    }
    v.push(section(p, t!("Tips and setup")));
    v.push(
        shell(p)
            .child(card_body(
                p,
                L::Info,
                t!("Show first-use tips").into(),
                Some(t!("A small strip the first time you open a part of leaf, with two or three pointers.").into()),
                Some(settings_view::sw("tips", p, !s.tips_off, |s, v| s.tips_off = !v)),
            ))
            .into_any_element(),
    );
    v.push(
        shell(p)
            .child(card_body(
                p,
                L::Sparkles,
                t!("Run setup again").into(),
                Some(t!("Every setting with a live preview of what it changes, in a window of its own.").into()),
                Some(button("setup-again", p, t!("Run setup"), |_, cx| begin(cx))),
            ))
            .into_any_element(),
    );
    v
}

// ---------------------------------------------------------------- first-use tips

/// The tip strip of a module's page: what it is, where to start, where the settings are. Dismissed once for good.
pub fn tip_strip(p: &Palette, m: Module) -> AnyElement {
    let spec = modules::spec(m);
    let id = spec.id;
    h_flex()
        .id(("tip", m as usize))
        .w_full()
        .gap_3()
        .px_4()
        .py_3()
        .mb_2()
        .items_start()
        .rounded(theme::RADIUS)
        .bg(p.selection)
        .border_1()
        .border_color(p.border)
        .child(Icon::new(L::Info).size(px(16.)).flex_shrink_0().text_color(p.accent))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(crate::i18n::t(spec.name)))
                .children(spec.tips.iter().map(|t| div().text_xs().text_color(p.text_secondary).child(crate::i18n::t(*t)))),
        )
        .child(
            v_flex()
                .gap_1()
                .flex_shrink_0()
                .child(button(("tip-ok", m as usize), p, t!("Got it"), move |_, cx| settings::update(cx, |s| s.tips_seen.push(id.to_string()))))
                .child(button(("tip-off", m as usize), p, t!("No tips"), |_, cx| settings::update(cx, |s| s.tips_off = true))),
        )
        .into_any_element()
}

/// `content` with the module's tip strip above it, when one is due (the pages of leaf's own that belong to a module).
pub fn with_tip(content: AnyElement, loc: &rf_core::history::Location, p: &Palette, cx: &App) -> AnyElement {
    let Some(m) = modules::of_location(loc).filter(|m| modules::tip_due(cx.global::<Settings>(), *m)) else { return content };
    v_flex().size_full().child(div().px_3().pt_2().child(tip_strip(p, m))).child(div().flex_1().min_h_0().child(content)).into_any_element()
}

// ---------------------------------------------------------------- the guide: its state

/// The version of the guide: a user whose `setup_seen` is lower gets it at the next start.
pub const VERSION: u32 = 1;

const WINDOW: (f32, f32) = (1180., 780.);
const WINDOW_MIN: (f32, f32) = (760., 560.);
/// Narrower than this, the preview goes above the cards.
const NARROW: f32 = 900.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    Start,
    Parts,
    /// An index into [`STEPS`].
    Step(usize),
    End,
}

struct Setup {
    window: Option<AnyWindowHandle>,
    at: At,
    /// The short tour: only the essential steps.
    essentials: bool,
    /// The last move went back: a step without cards is passed over in the same direction.
    backwards: bool,
    /// Steps found to have no card on this system (indices into [`STEPS`]).
    empty: HashSet<usize>,
    /// The item of the step that is pointed at.
    focus: usize,
    /// The preview shows the settings as they were when the guide opened.
    before: bool,
    profile: Option<usize>,
    /// The settings when the guide opened: "Before", and what "Undo everything" puts back.
    from: Settings,
    from_look: LookSettings,
    /// The settings as drawn last, to notice which one was changed (by the keyboard, or from a popup).
    last: Option<(toml::Table, toml::Table)>,
    scroll: ScrollHandle,
}
impl Global for Setup {}

/// What `setup_step` holds for a place (`~` in front: the short tour). `None`: the start page leaves it as it is.
fn saved_step(at: At, essentials: bool) -> Option<String> {
    let id = match at {
        At::Start => return None,
        At::Parts => "parts",
        At::Step(i) => STEPS.get(i)?.id,
        At::End => return Some(String::new()),
    };
    Some(format!("{}{id}", if essentials { "~" } else { "" }))
}

/// The place a saved (or a script's) word names, and whether it is in the short tour. An unknown word is the start page.
fn parse_step(word: &str) -> (At, bool) {
    let word = word.trim();
    let (id, essentials) = match word.strip_prefix('~') {
        Some(id) => (id, true),
        None => (word, false),
    };
    let at = match id {
        "parts" => At::Parts,
        "end" => At::End,
        id => STEPS.iter().position(|s| s.id == id).map_or(At::Start, At::Step),
    };
    (at, essentials)
}

fn part_on(s: &Settings, step: &Step) -> bool {
    step.module.is_none_or(|m| modules::enabled_in(s, m))
}

/// The steps the guide walks through, as indices into [`STEPS`].
fn visible(s: &Settings, essentials: bool, empty: &HashSet<usize>) -> Vec<usize> {
    STEPS.iter().enumerate().filter(|(i, step)| (!essentials || step.essential) && part_on(s, step) && !empty.contains(i)).map(|(i, _)| i).collect()
}

/// The place after (or before) `at` in a walk over `steps`.
fn neighbour(at: At, steps: &[usize], back: bool) -> At {
    match (at, back) {
        (At::Start, _) => if back { At::Start } else { At::Parts },
        (At::Parts, false) => steps.first().map_or(At::End, |i| At::Step(*i)),
        (At::Parts, true) => At::Start,
        (At::Step(i), false) => steps.iter().find(|j| **j > i).map_or(At::End, |j| At::Step(*j)),
        (At::Step(i), true) => steps.iter().rev().find(|j| **j < i).map_or(At::Parts, |j| At::Step(*j)),
        (At::End, false) => At::End,
        (At::End, true) => steps.last().map_or(At::Parts, |i| At::Step(*i)),
    }
}

// ---------------------------------------------------------------- undo: single keys, never the whole struct

/// `now` with the fields `keys` taken from `from`. A field that `from` does not write (it equals its default) is removed, which reads
/// back as the default. `now` unchanged when either cannot be written as a table.
fn restore_fields<T: Serialize + DeserializeOwned + Clone>(now: &T, from: &T, keys: &[&str]) -> T {
    let (Ok(mut table), Ok(old)) = (toml::Table::try_from(now), toml::Table::try_from(from)) else { return now.clone() };
    for key in keys {
        match old.get(*key) {
            Some(v) => {
                table.insert(key.to_string(), v.clone());
            }
            None => {
                table.remove(*key);
            }
        }
    }
    T::deserialize(toml::Value::Table(table)).unwrap_or_else(|_| now.clone())
}

fn tables_differ(a: &toml::Table, b: &toml::Table, keys: &[&str]) -> bool {
    keys.iter().any(|k| a.get(*k) != b.get(*k))
}

fn fields_differ<T: Serialize>(a: &T, b: &T, keys: &[&str]) -> bool {
    match (toml::Table::try_from(a), toml::Table::try_from(b)) {
        (Ok(a), Ok(b)) => tables_differ(&a, &b, keys),
        _ => false,
    }
}

pub fn restore(now: &Settings, from: &Settings, keys: &[&str]) -> Settings {
    restore_fields(now, from, keys)
}

pub fn differs(a: &Settings, b: &Settings, keys: &[&str]) -> bool {
    fields_differ(a, b, keys)
}

pub fn restore_look(now: &LookSettings, from: &LookSettings, keys: &[&str]) -> LookSettings {
    restore_fields(now, from, keys)
}

pub fn differs_look(a: &LookSettings, b: &LookSettings, keys: &[&str]) -> bool {
    fields_differ(a, b, keys)
}

/// The fields behind the part switches (the agent layer's switch is a field of its own).
const PART_KEYS: [&str; 2] = ["modules", "ai_layer"];

/// The keys (of `Settings` and of `LookSettings`) of these items. A setting that changes the PC is left out: nothing here undoes it.
fn keys_of<'a>(items: impl Iterator<Item = &'a Item>) -> (Vec<&'static str>, Vec<&'static str>) {
    let (mut keys, mut look) = (Vec::new(), Vec::new());
    for item in items.filter(|i| !i.system) {
        keys.extend_from_slice(item.keys);
        look.extend_from_slice(item.look_keys);
    }
    (keys, look)
}

/// Everything "Undo everything" covers.
fn all_keys() -> (Vec<&'static str>, Vec<&'static str>) {
    let (mut keys, look) = keys_of(STEPS.iter().flat_map(|s| s.items));
    keys.extend_from_slice(&PART_KEYS);
    (keys, look)
}

fn look_now(cx: &mut App) -> LookSettings {
    crate::look::config::get(cx).clone()
}

/// Takes `keys` and `look_keys` from the given settings, through the same paths as the cards (side effects run).
fn put_back(from: &Settings, keys: &[&str], from_look: &LookSettings, look_keys: &[&str], cx: &mut App) {
    if differs(cx.global::<Settings>(), from, keys) {
        settings::update(cx, |s| *s = restore(s, from, keys));
        crate::actions::rebind_user(cx);
    }
    if differs_look(&look_now(cx), from_look, look_keys) {
        crate::look::config::update(cx, |l| *l = restore_look(l, from_look, look_keys));
        crate::look::ipc::send(crate::look::ipc::Msg::Reload, false);
    }
}

/// Whether one of `keys` holds a list the user filled (folder names, shortcuts, rules): a reset throws those entries away.
fn holds_lists(s: &toml::Table, def: &toml::Table, keys: &[&str]) -> bool {
    keys.iter().filter(|k| s.get(**k) != def.get(**k)).any(|k| match s.get(*k) {
        Some(toml::Value::Array(a)) => !a.is_empty(),
        Some(toml::Value::Table(t)) => t.values().any(|v| matches!(v, toml::Value::Array(a) if !a.is_empty()) || matches!(v, toml::Value::Table(_))),
        _ => false,
    })
}

/// These settings as leaf comes. Asks first when that empties a list the user made.
fn to_defaults(keys: Vec<&'static str>, look_keys: Vec<&'static str>, window: &mut Window, cx: &mut App) {
    let now = toml::Table::try_from(cx.global::<Settings>()).unwrap_or_default();
    let def = toml::Table::try_from(Settings::default()).unwrap_or_default();
    if !holds_lists(&now, &def, &keys) {
        put_back(&Settings::default(), &keys, &LookSettings::default(), &look_keys, cx);
        return;
    }
    crate::prompt::show(
        t!("Back to the defaults?"),
        Some(t!("This also empties lists you filled yourself, such as shortcuts, folder names or rules.").to_string()),
        None,
        vec![
            crate::prompt::Button::new(t!("Reset"), crate::prompt::Kind::Danger, move |_, _, cx| {
                put_back(&Settings::default(), &keys, &LookSettings::default(), &look_keys, cx);
                cx.refresh_windows();
                Ok(())
            }),
            crate::prompt::Button::cancel(),
        ],
        window,
        cx,
    );
}

// ---------------------------------------------------------------- the guide: its window

fn window_of(cx: &App) -> Option<AnyWindowHandle> {
    let w = cx.try_global::<Setup>()?.window?;
    cx.windows().iter().any(|o| o.window_id() == w.window_id()).then_some(w)
}

/// The guide's window is open (the "what changed" card waits for it).
pub fn is_open(cx: &App) -> bool {
    window_of(cx).is_some()
}

/// `window` is the guide's.
pub fn is_window(window: AnyWindowHandle, cx: &App) -> bool {
    window_of(cx).is_some_and(|w| w.window_id() == window.window_id())
}

/// Opens the guide on its start page ("Run setup" in Settings, the "Setup guide" command); an open one comes to the front.
pub fn begin(cx: &mut App) {
    cx.defer(|cx| open(None, cx));
}

/// At the start of leaf: the guide, where it was left.
pub fn resume(cx: &mut App) {
    // (a task, not `defer`: what is deferred during the launch runs with the first event, and on Wayland that can be the desktop's
    // button layout, which the toolkit hands to the windows while it still holds its client; `open` asks that client for the
    // displays, and leaf ended with "RefCell already mutably borrowed")
    cx.spawn(async move |cx| {
        cx.update(|cx| {
            let word = cx.global::<Settings>().setup_step.clone();
            open(Some(parse_step(&word)), cx);
        })
    })
    .detach();
}

/// The script driver's `setup <step id|start|parts|end>`.
pub fn begin_at(word: &str, cx: &mut App) {
    let place = parse_step(word);
    cx.defer(move |cx| open(Some(place), cx));
}

/// The "Setup guide" command.
pub fn init(cx: &mut App) {
    cx.on_action(|_: &crate::actions::SetupGuide, cx| begin(cx));
}

fn open(place: Option<(At, bool)>, cx: &mut App) {
    if let Some(w) = window_of(cx) {
        if let Some((at, essentials)) = place {
            cx.global_mut::<Setup>().essentials = essentials;
            go(at, cx);
        }
        let _ = w.update(cx, |_, window, _| window.activate_window());
        return;
    }
    let (at, essentials) = place.unwrap_or((At::Start, false));
    let from = cx.global::<Settings>().clone();
    let from_look = look_now(cx);
    cx.set_global(Setup {
        window: None,
        at,
        essentials,
        backwards: false,
        empty: HashSet::new(),
        focus: 0,
        before: false,
        profile: None,
        from,
        from_look,
        last: None,
        scroll: ScrollHandle::new(),
    });
    stage::reset(cx);

    // on the display of the main window, no larger than it
    let display = crate::workspace::first_main_window(cx).and_then(|(w, _)| w.update(cx, |_, window, cx| window.display(cx).map(|d| d.id())).ok().flatten());
    let room = display.and_then(|id| cx.displays().into_iter().find(|d| d.id() == id)).or_else(|| cx.primary_display()).map(|d| d.visible_bounds().size);
    let mut want = size(px(WINDOW.0), px(WINDOW.1));
    if let Some(room) = room {
        want = size(want.width.min(room.width - px(32.)), want.height.min(room.height - px(48.)));
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(display, want, cx))),
        display_id: display,
        window_min_size: Some(size(px(WINDOW_MIN.0), px(WINDOW_MIN.1))),
        focus: !leaf_sys::window::offscreen(),
        window_background: theme::window_material(WindowBackgroundAppearance::MicaBackdrop),
        app_id: (!cfg!(windows)).then(|| "leaf".to_string()),
        // Linux: the window draws its own caption buttons, edges and shadow, or the desktop does (Windows ignores this)
        window_decorations: Some(crate::settings::decorations(cx)),
        ..TitleBar::window_options()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        window.set_window_title(t!("Set up leaf"));
        // it lies over a main window: with glass behind it, the glass must not bend its picture
        crate::glass::keep_out_of_capture(crate::look::window::hwnd_of(window));
        cx.new(|cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            SetupView { focus, dark: None }
        })
    });
    match opened {
        Ok((window, _)) => {
            leaf_sys::window::park_offscreen();
            cx.global_mut::<Setup>().window = Some(window);
        }
        Err(e) => log::error!("setup window: {e:#}"),
    }
}

/// A window closed. Closing the guide is "Finish later": it comes again at the next start unless it was finished or skipped.
pub fn window_closed(id: WindowId, cx: &mut App) {
    if !cx.try_global::<Setup>().is_some_and(|st| st.window.is_some_and(|w| w.window_id() == id)) {
        return;
    }
    cx.global_mut::<Setup>().window = None;
    if !cx.global::<Settings>().setup_done {
        settings::update(cx, |s| s.setup_done = true);
    }
}

/// The guide was finished or skipped: it does not come by itself again.
fn mark_seen(s: &mut Settings) {
    s.setup_done = true;
    s.setup_seen = VERSION;
    s.setup_step.clear();
}

/// Goes to a place: the step starts clean and is remembered.
fn go(at: At, cx: &mut App) {
    crate::keymap_editor::cancel(cx);
    let st = cx.global_mut::<Setup>();
    st.at = at;
    // (a part switched since may have given a step its cards back)
    if matches!(at, At::Start | At::Parts) {
        st.empty.clear();
    }
    st.focus = 0;
    st.before = false;
    st.last = None;
    st.scroll.set_offset(point(px(0.), px(0.)));
    let word = saved_step(at, st.essentials);
    stage::reset(cx);
    let s = cx.global::<Settings>();
    if at == At::End {
        if s.setup_seen < VERSION || !s.setup_done || !s.setup_step.is_empty() {
            settings::update(cx, mark_seen);
        }
    } else if let Some(word) = word.filter(|w| *w != s.setup_step) {
        settings::update(cx, |s| s.setup_step = word);
    }
    cx.refresh_windows();
}

/// Next or Back.
fn step_by(back: bool, cx: &mut App) {
    let st = cx.global::<Setup>();
    let steps = visible(cx.global::<Settings>(), st.essentials, &st.empty);
    let to = neighbour(st.at, &steps, back);
    cx.global_mut::<Setup>().backwards = back;
    go(to, cx);
}

fn skip_chapter(cx: &mut App) {
    let st = cx.global::<Setup>();
    let At::Step(cur) = st.at else { return };
    let steps = visible(cx.global::<Settings>(), st.essentials, &st.empty);
    let chapter = STEPS[cur].chapter;
    let to = steps.iter().find(|i| **i > cur && STEPS[**i].chapter != chapter).map_or(At::End, |i| At::Step(*i));
    cx.global_mut::<Setup>().backwards = false;
    go(to, cx);
}

/// To a step from anywhere (the rail, "Change" on the last page); a step outside the short tour opens the full one.
fn jump(i: usize, cx: &mut App) {
    let st = cx.global_mut::<Setup>();
    st.essentials &= STEPS[i].essential;
    st.backwards = false;
    go(At::Step(i), cx);
}

fn set_focus(i: usize, cx: &mut App) {
    if cx.global::<Setup>().focus != i {
        cx.global_mut::<Setup>().focus = i;
        cx.refresh_windows();
    }
}

fn finish_later(window: &mut Window, cx: &mut App) {
    settings::update(cx, |s| s.setup_done = true);
    window.remove_window();
}

fn skip(window: &mut Window, cx: &mut App) {
    settings::update(cx, mark_seen);
    window.remove_window();
}

fn ask_undo(window: &mut Window, cx: &mut App) {
    crate::prompt::show(
        t!("Undo everything?"),
        Some(t!("The settings of the guide go back to how they were when it opened. Not undone: your tags, your own actions, hosts, the VPN account, and the switches that change your PC (marked in the guide).").to_string()),
        None,
        vec![
            crate::prompt::Button::new(t!("Undo everything"), crate::prompt::Kind::Danger, |_, _, cx| {
                let st = cx.global::<Setup>();
                let (from, from_look) = (st.from.clone(), st.from_look.clone());
                let (keys, look_keys) = all_keys();
                put_back(&from, &keys, &from_look, &look_keys, cx);
                let st = cx.global_mut::<Setup>();
                st.profile = None;
                st.last = None;
                stage::reset(cx);
                cx.refresh_windows();
                Ok(())
            }),
            crate::prompt::Button::cancel(),
        ],
        window,
        cx,
    );
}

/// Sends `action` to a main window (one is made when none is open).
fn to_main(action: Box<dyn Action>, cx: &mut App) {
    cx.defer(move |cx| match crate::workspace::first_main_window(cx) {
        Some((handle, _)) => {
            let _ = handle.update(cx, |_, window, cx| {
                window.activate_window();
                window.dispatch_action(action, cx);
            });
        }
        None => crate::open_main_window(Some(rf_core::Location::Home), None, None, cx),
    });
}

/// Shows a Settings page in a main window.
fn to_settings(page: Page, cx: &mut App) {
    settings_view::open_page(page, cx);
    crate::workspace::show_settings_inside(cx);
}

// ---------------------------------------------------------------- the guide: its pages

fn choice(p: &Palette, id: impl Into<ElementId>, icon: L, title: &'static str, desc: &'static str, on: bool, run: impl Fn(&mut Window, &mut App) + 'static) -> AnyElement {
    div()
        .id(id)
        .w(px(210.))
        .p_4()
        .rounded(theme::RADIUS)
        .border_1()
        .border_color(if on { p.accent } else { p.border })
        .bg(if on { p.selection } else { p.hover })
        .cursor_pointer()
        .tab_index(0)
        .hover(|s| s.bg(p.pressed))
        .on_click(move |_, window, cx| run(window, cx))
        .child(
            v_flex()
                .gap_2()
                .child(Icon::new(icon).size(px(20.)).text_color(if on { p.accent } else { p.text }))
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(crate::i18n::t(title)))
                .child(div().text_xs().text_color(p.text_secondary).child(crate::i18n::t(desc))),
        )
        .into_any_element()
}

fn heading(p: &Palette, title: &'static str, sub: &'static str) -> AnyElement {
    v_flex()
        .gap_1()
        .pb_2()
        .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(crate::i18n::t(title)))
        .child(div().text_sm().text_color(p.text_secondary).child(crate::i18n::t(sub)))
        .into_any_element()
}

struct SetupView {
    focus: FocusHandle,
    /// What the window frame was last told.
    dark: Option<bool>,
}

impl Render for SetupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        if self.dark != Some(p.dark) {
            self.dark = Some(p.dark);
            let hwnd = crate::look::window::hwnd_of(window);
            if hwnd != 0 {
                leaf_sys::window::set_dark_mode(hwnd, p.dark);
            }
        }
        let vw = window.viewport_size();
        let at = cx.global::<Setup>().at;
        let body = match at {
            At::Start => start_page(&p, window, cx),
            At::Parts => parts_page(&p, cx),
            At::Step(i) => step_page(&p, i, window, cx),
            At::End => end_page(&p, window, cx),
        };
        let bar_w = (f32::from(vw.width) - 150.).max(200.);
        v_flex()
            .size_full()
            .relative()
            .bg(p.window_bg)
            .text_color(p.text)
            .track_focus(&self.focus)
            // a click anywhere ends the recording of a shortcut, as in Settings
            .capture_any_mouse_down(|_, _, cx| crate::keymap_editor::cancel(cx))
            // Alt with the arrows: the plain ones belong to the controls of the cards. Escape does nothing here.
            .capture_key_down(|ev: &KeyDownEvent, window, cx| {
                let m = &ev.keystroke.modifiers;
                let back = match ev.keystroke.key.as_str() {
                    "left" => true,
                    "right" => false,
                    _ => return,
                };
                if m.alt && !m.control && !m.shift && crate::prompt::current(window, cx).is_none() && cx.global::<Setup>().at != At::Start {
                    cx.stop_propagation();
                    step_by(back, cx);
                }
            })
            .when(!crate::settings::has_system_titlebar(window), |d| {
                d.child(TitleBar::new().h(theme::TITLEBAR_H).bg(p.titlebar_bg).border_color(gpui_kit::transparent_black()).child(
                    h_flex()
                        .w(px(bar_w))
                        .min_w_0()
                        .overflow_hidden()
                        .gap_2()
                        .items_center()
                        .text_xs()
                        .child(Icon::new(L::Sparkles).size(px(14.)).flex_shrink_0())
                        .child(div().flex_1().min_w_0().truncate().child(t!("Set up leaf"))),
                ))
            })
            .when(at != At::Start, |d| d.child(rail(&p, f32::from(vw.width), cx)))
            .child(div().flex_1().min_h_0().w_full().child(body))
            .when(at != At::Start, |d| d.child(footer(&p, cx)))
            .children(crate::fluent_menu::current(window, cx))
            .children(crate::prompt::current(window, cx))
    }
}

/// The chapters with a step in them, and a thin line for how far the walk is.
fn rail(p: &Palette, width: f32, cx: &mut App) -> AnyElement {
    let st = cx.global::<Setup>();
    let at = st.at;
    let steps = visible(cx.global::<Settings>(), st.essentials, &st.empty);
    let current = match at {
        At::Step(i) => Some(STEPS[i].chapter),
        _ => None,
    };
    let chapters: Vec<(Chapter, usize, usize)> = Chapter::ALL
        .into_iter()
        .filter_map(|c| {
            let mut of = steps.iter().copied().filter(|i| STEPS[*i].chapter == c);
            let first = of.next()?;
            Some((c, first, of.last().unwrap_or(first)))
        })
        .collect();
    // names when they all fit, else icons and only the current one's name
    let named = chapters.iter().map(|(c, ..)| crate::i18n::t(c.label().1).len() as f32 * 6.5 + 50.).sum::<f32>() <= width - 32.;
    let done_of = match at {
        At::Step(i) => i,
        At::End => STEPS.len(),
        _ => 0,
    };
    let row = h_flex().w_full().px_3().py_1p5().gap_0p5().justify_center().overflow_hidden().children(chapters.iter().enumerate().map(|(n, (chapter, first, last))| {
        let (icon, name) = chapter.label();
        let on = current == Some(*chapter);
        let done = *last < done_of;
        let first = *first;
        let name = crate::i18n::t(name);
        h_flex()
            .id(("tour-chapter", n))
            .h(px(30.))
            .px_2()
            .gap_1p5()
            .items_center()
            .flex_shrink_0()
            .rounded(theme::RADIUS_SM)
            .text_xs()
            .cursor_pointer()
            .when(on, |d| d.bg(p.selection).font_weight(FontWeight::SEMIBOLD))
            .when(!on, |d| d.text_color(p.text_secondary).hover(|s| s.bg(p.hover)))
            .child(Icon::new(icon).size(px(14.)).text_color(if on { p.accent } else { p.text_secondary }))
            .when(named || on, |d| d.child(name))
            .when(done, |d| d.child(Icon::new(L::Check).size(px(10.)).text_color(p.success)))
            .when(!named, |d| d.tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(name).build(w, cx)))
            .on_click(move |_, _, cx| jump(first, cx))
    }));
    let part = match at {
        At::Step(i) => (steps.iter().filter(|j| **j <= i).count() as f32 / steps.len().max(1) as f32).min(1.),
        At::End => 1.,
        _ => 0.,
    };
    v_flex()
        .w_full()
        .flex_shrink_0()
        .child(row)
        .child(div().w_full().h(px(2.)).bg(p.divider).child(div().h_full().w(relative(part)).bg(p.accent)))
        .into_any_element()
}

/// A button that may be off.
fn dim_button(id: &'static str, p: &Palette, label: &'static str, on: bool, run: impl Fn(&mut Window, &mut App) + 'static) -> AnyElement {
    if on {
        button(id, p, label, run)
    } else {
        div().id(id).h(px(32.)).px_4().flex().items_center().rounded(theme::RADIUS_SM).border_1().border_color(p.border).text_sm().opacity(0.4).child(label).into_any_element()
    }
}

/// The one button that goes on.
fn primary_button(p: &Palette, label: &'static str, run: impl Fn(&mut Window, &mut App) + 'static) -> AnyElement {
    div()
        .id("tour-next")
        .h(px(32.))
        .min_w(px(96.))
        .px_4()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_SM)
        .bg(p.accent)
        .text_color(p.accent_text)
        .text_sm()
        .cursor_pointer()
        .tab_index(0)
        .hover(|s| s.opacity(0.9))
        .active(|s| s.opacity(0.8))
        .child(label)
        .on_click(move |_, window, cx| run(window, cx))
        .into_any_element()
}

/// Whether anything "Undo everything" covers differs from the start.
fn changed_since_start(cx: &mut App) -> bool {
    let look = look_now(cx);
    let (keys, look_keys) = all_keys();
    let st = cx.global::<Setup>();
    differs(cx.global::<Settings>(), &st.from, &keys) || differs_look(&look, &st.from_look, &look_keys)
}

fn footer(p: &Palette, cx: &mut App) -> AnyElement {
    let changed = changed_since_start(cx);
    let st = cx.global::<Setup>();
    let at = st.at;
    let steps = visible(cx.global::<Settings>(), st.essentials, &st.empty);
    let count = match at {
        At::Step(i) => Some(t!("{n} of {total}").replace("{n}", &(steps.iter().filter(|j| **j <= i).count()).to_string()).replace("{total}", &steps.len().to_string())),
        _ => None,
    };
    h_flex()
        .w_full()
        .flex_shrink_0()
        .px_4()
        .py_2p5()
        .gap_2()
        .items_center()
        .border_t_1()
        .border_color(p.divider)
        .child(div().min_w(px(56.)).text_xs().text_color(p.text_tertiary).children(count))
        .when(at != At::End, |d| d.child(button("tour-later", p, t!("Finish later"), finish_later)))
        .child(dim_button("tour-undo", p, t!("Undo everything"), changed, ask_undo))
        .child(div().flex_1())
        .child(button("tour-back", p, t!("Back"), |_, cx| step_by(true, cx)))
        .when(matches!(at, At::Step(_)), |d| d.child(button("tour-skip-chapter", p, t!("Skip this chapter"), |_, cx| skip_chapter(cx))))
        .child(if at == At::End {
            primary_button(p, t!("Finish"), |window, _| window.remove_window())
        } else {
            primary_button(p, t!("Next"), |_, cx| step_by(false, cx))
        })
        .into_any_element()
}

/// The preview in its frame.
fn frame(p: &Palette, content: AnyElement) -> Div {
    div().w_full().overflow_hidden().rounded(theme::RADIUS).border_1().border_color(p.border).child(content)
}

/// The leaf window drawn from the settings as they are.
fn live_window(p: &Palette, window: &mut Window, cx: &mut App) -> Div {
    let s = cx.global::<Settings>().clone();
    let look = look_now(cx);
    let shown = stage::palette_of(&s, window);
    let content = stage::render(Scene::Browser, View { p: &shown, s: &s, look: &look, focus: None, live: true }, window, cx);
    frame(p, content)
}

/// Whether every setting of the guide is still as leaf comes.
fn all_default(cx: &mut App) -> bool {
    let look = look_now(cx);
    let (keys, look_keys) = all_keys();
    !differs(cx.global::<Settings>(), &Settings::default(), &keys) && !differs_look(&look, &LookSettings::default(), &look_keys)
}

fn start_page(p: &Palette, window: &mut Window, cx: &mut App) -> AnyElement {
    let preview = live_window(p, window, cx);
    let changed = changed_since_start(cx);
    let untouched = all_default(cx);
    let st = cx.global::<Setup>();
    let s = cx.global::<Settings>();
    let (all, short) = (visible(s, false, &st.empty).len(), visible(s, true, &st.empty).len());
    let (saved, saved_essentials) = parse_step(&s.setup_step);
    // (someone who has leaf set up already loses nothing by skipping; "use the defaults" only while that is what skipping leaves)
    let skip_label = if st.from.setup_done || !untouched { t!("Skip") } else { t!("Skip, use the defaults") };
    let count = |n: usize| t!("{n} steps").replace("{n}", &n.to_string());
    let way = |id: &'static str, icon: L, title: &'static str, desc: String, essentials: bool| {
        div()
            .id(id)
            .w(px(240.))
            .p_3()
            .rounded(theme::RADIUS)
            .border_1()
            .border_color(p.border)
            .bg(p.hover)
            .cursor_pointer()
            .tab_index(0)
            .hover(|s| s.bg(p.pressed))
            .on_click(move |_, _, cx| {
                let st = cx.global_mut::<Setup>();
                st.essentials = essentials;
                st.backwards = false;
                go(At::Parts, cx);
            })
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(Icon::new(icon).size(px(20.)).flex_shrink_0().text_color(p.accent))
                    .child(v_flex().min_w_0().child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title)).child(div().text_xs().text_color(p.text_secondary).child(desc))),
            )
    };
    v_flex()
        .size_full()
        .max_w(px(960.))
        .mx_auto()
        .px_6()
        .pt_4()
        .pb_4()
        .gap_3()
        .items_center()
        .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child(t!("Make leaf yours")))
        .child(div().text_sm().text_color(p.text_secondary).child(t!("Go through the settings with a live preview. Every change applies at once and can be undone.")))
        .child(preview.flex_1().min_h_0())
        .child(
            h_flex()
                .flex_wrap()
                .justify_center()
                .gap_3()
                .when(saved != At::Start, |d| {
                    d.child(primary_button(p, t!("Go on where you left off"), move |_, cx| {
                        cx.global_mut::<Setup>().essentials = saved_essentials;
                        go(saved, cx);
                    }))
                })
                .child(way("tour-all", L::ListChecks, t!("Everything"), format!("{}, {}", t!("Every setting"), count(all)), false))
                .child(way("tour-short", L::Zap, t!("The essentials"), count(short), true)),
        )
        .child(
            h_flex()
                .gap_2()
                .child(button("tour-skip", p, skip_label, skip))
                .when(changed, |d| d.child(button("tour-undo-start", p, t!("Undo everything"), ask_undo))),
        )
        .into_any_element()
}

fn parts_page(p: &Palette, cx: &mut App) -> AnyElement {
    let s = cx.global::<Settings>().clone();
    let st = cx.global::<Setup>();
    let (profile, essentials, scroll) = (st.profile, st.essentials, st.scroll.clone());
    let left_out = STEPS.iter().filter(|step| (!essentials || step.essential) && !part_on(&s, step)).count();
    let mut body: Vec<AnyElement> = vec![
        heading(p, "What do you use leaf for?", "A profile sets the parts below. A part that is off stays out of your way: no commands, no menu rows, nothing running."),
        h_flex()
            .flex_wrap()
            .items_stretch()
            .gap_3()
            .children(PROFILES.iter().enumerate().map(|(i, pr)| {
                choice(p, ("setup-profile", i), pr.icon, pr.name, pr.desc, profile == Some(i), move |_, cx| {
                    cx.global_mut::<Setup>().profile = Some(i);
                    settings::update(cx, |s| {
                        for (m, on) in modules::profile_switches(&PROFILES[i]) {
                            modules::set(s, m, on);
                        }
                    });
                })
            }))
            .into_any_element(),
        section(p, t!("Parts of leaf")),
    ];
    if left_out > 0 {
        let line = if left_out == 1 { t!("1 step is left out because its part is off.").to_string() } else { t!("{n} steps are left out because their parts are off.").replace("{n}", &left_out.to_string()) };
        body.push(div().text_xs().text_color(p.text_secondary).child(line).into_any_element());
    }
    for spec in modules::MODULES {
        let (m, on) = (spec.module, modules::own_on(&s, spec.module));
        body.push(module_card(p, spec, on, &s, move |_, cx| {
            cx.global_mut::<Setup>().profile = None;
            settings::update(cx, |s| modules::set(s, m, !on));
        }));
    }
    div()
        .id("tour-parts")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(&scroll)
        .child(v_flex().w_full().max_w(px(760.)).mx_auto().px_6().py_4().gap_2().children(body))
        .into_any_element()
}

/// The real cards of a step's items, in the step's order: one `pick` for each page they are on.
fn cards_of(step: &'static Step, p: &Palette, s: &Settings, cx: &mut App) -> Vec<Option<AnyElement>> {
    let mut cards: Vec<Option<AnyElement>> = step.items.iter().map(|_| None).collect();
    let mut pages: Vec<Page> = Vec::new();
    for item in step.items {
        if !pages.contains(&item.page) {
            pages.push(item.page);
        }
    }
    for page in pages {
        let at: Vec<usize> = (0..step.items.len()).filter(|i| step.items[*i].page == page).collect();
        let titles: Vec<&'static str> = at.iter().map(|i| step.items[*i].title).collect();
        for (i, card) in at.into_iter().zip(settings_view::pick(page, &titles, p, s, cx)) {
            cards[i] = card;
        }
    }
    cards
}

fn step_page(p: &Palette, ix: usize, window: &mut Window, cx: &mut App) -> AnyElement {
    let step: &'static Step = &STEPS[ix];
    let s = cx.global::<Settings>().clone();
    let look = look_now(cx);
    let cards = cards_of(step, p, &s, cx);
    let Some(first) = cards.iter().position(Option::is_some) else {
        // nothing of this step exists here: on to the next one, the way the user was going
        cx.defer(move |cx| {
            let st = cx.global_mut::<Setup>();
            if st.at == At::Step(ix) {
                st.empty.insert(ix);
                let back = st.backwards;
                step_by(back, cx);
            }
        });
        return div().into_any_element();
    };

    // a setting that just changed gets the focus, however it was changed
    let now = (toml::Table::try_from(&s).unwrap_or_default(), toml::Table::try_from(&look).unwrap_or_default());
    let st = cx.global_mut::<Setup>();
    // (a changed setting may have given a skipped step its cards back)
    if st.last.as_ref().is_some_and(|was| *was != now) {
        st.empty.clear();
    }
    if let Some((was, was_look)) = &st.last
        && let Some(i) = step.items.iter().position(|item| tables_differ(was, &now.0, item.keys) || tables_differ(was_look, &now.1, item.look_keys))
        && cards[i].is_some()
    {
        st.focus = i;
    }
    st.last = Some(now);
    if cards.get(st.focus).is_none_or(Option::is_none) {
        st.focus = first;
    }
    let (focus, scroll) = (st.focus, st.scroll.clone());

    let (keys, look_keys) = keys_of(step.items.iter());
    let defaults = (Settings::default(), LookSettings::default());
    let reset = differs(&s, &defaults.0, &keys) || differs_look(&look, &defaults.1, &look_keys);
    // (before and now are compared over the whole step, the settings that change the PC included)
    let step_keys: Vec<&str> = step.items.iter().flat_map(|i| i.keys.iter().copied()).collect();
    let can_compare = differs(&s, &st.from, &step_keys) || differs_look(&look, &st.from_look, &look_keys);
    let before = st.before && can_compare;
    let (shown_s, shown_look) = if before { (st.from.clone(), st.from_look.clone()) } else { (s.clone(), look.clone()) };
    let shown_p = stage::palette_of(&shown_s, window);
    let item = &step.items[focus];
    let content = stage::render(step.scene, View { p: &shown_p, s: &shown_s, look: &shown_look, focus: Some(item), live: !before }, window, cx);

    let segment = |id: &'static str, label: &'static str, on: bool, to: bool| {
        div()
            .id(id)
            .h(px(24.))
            .px_3()
            .flex()
            .items_center()
            .rounded(px(4.))
            .text_xs()
            .when(on, |d| d.bg(p.card_bg).shadow_sm().font_weight(FontWeight::MEDIUM))
            .when(!on, |d| d.text_color(p.text_secondary))
            .when(can_compare, |d| {
                d.cursor_pointer().on_click(move |_, _, cx| {
                    cx.global_mut::<Setup>().before = to;
                    stage::reset(cx);
                    cx.refresh_windows();
                })
            })
            .child(label)
    };
    let switcher = h_flex()
        .p(px(2.))
        .gap(px(2.))
        .rounded(theme::RADIUS_SM)
        .bg(p.hover)
        .border_1()
        .border_color(p.border)
        .when(!can_compare, |d| d.opacity(0.4))
        .child(segment("tour-before", t!("Before"), before, true))
        .child(segment("tour-now", t!("Now"), !before, false));
    let preview = v_flex()
        .size_full()
        .gap_2()
        .child(h_flex().flex_shrink_0().justify_end().child(switcher))
        .child(frame(p, content).flex_1().min_h_0())
        // two lines high whatever it says, so nothing jumps
        .child(div().h(px(36.)).flex_shrink_0().overflow_hidden().text_xs().line_height(px(18.)).text_color(p.text_secondary).child(crate::i18n::t(item.shows)));

    let rows = step.items.iter().zip(cards).enumerate().filter_map(|(i, (item, card))| {
        let card = card?;
        Some(
            v_flex()
                .id(("tour-card", i))
                .w_full()
                .flex_shrink_0()
                .gap_1()
                .on_hover(move |over, _, cx| {
                    if *over {
                        set_focus(i, cx);
                    }
                })
                .capture_any_mouse_down(move |_, _, cx| set_focus(i, cx))
                .when(item.system, |d| {
                    d.child(h_flex().justify_end().child(div().px_2().rounded_full().border_1().border_color(p.border).bg(p.selection).text_xs().child(t!("Changes your PC"))))
                })
                .child(div().p(px(1.)).rounded(px(10.)).border_1().border_color(if i == focus { p.accent.opacity(0.7) } else { gpui_kit::transparent_black() }).child(card)),
        )
    });
    let cards = v_flex()
        .id("tour-cards")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(&scroll)
        .pr_1()
        .pb_2()
        .gap_1()
        .child(div().flex_shrink_0().text_xl().font_weight(FontWeight::SEMIBOLD).child(crate::i18n::t(step.title)))
        .child(div().flex_shrink_0().pb_2().text_sm().text_color(p.text_secondary).child(crate::i18n::t(step.lead)))
        .children(rows)
        .when(reset, |d| {
            d.child(h_flex().flex_shrink_0().pt_2().child(button("tour-reset", p, t!("Reset this page"), move |window, cx| {
                let (keys, look_keys) = keys_of(STEPS[ix].items.iter());
                to_defaults(keys, look_keys, window, cx);
            })))
        });

    let size = window.viewport_size();
    let (w, h) = (f32::from(size.width), f32::from(size.height));
    if w < NARROW {
        v_flex()
            .size_full()
            .px_4()
            .pt_3()
            .gap_2()
            .child(div().w_full().h(px((h * 0.45).max(230.))).flex_shrink_0().child(preview))
            .child(div().flex_1().min_h_0().child(cards))
            .into_any_element()
    } else {
        h_flex()
            .size_full()
            .items_stretch()
            .px_4()
            .py_3()
            .gap_4()
            .child(div().w(px((w * 0.4).min(460.))).h_full().flex_shrink_0().child(cards))
            .child(div().flex_1().min_w_0().h_full().child(preview))
            .into_any_element()
    }
}

/// One line of "what differs from leaf's defaults".
fn difference(p: &Palette, n: usize, title: SharedString, change: impl Fn(&mut App) + 'static, default: Option<Box<dyn Fn(&mut Window, &mut App)>>) -> AnyElement {
    h_flex()
        .w_full()
        .min_h(px(40.))
        .px_3()
        .gap_2()
        .items_center()
        .border_t_1()
        .border_color(p.divider)
        .child(div().flex_1().min_w_0().truncate().text_sm().child(title))
        .child(button(("tour-change", n), p, t!("Change"), move |_, cx| change(cx)))
        // (the place stays when there is no button, so the "Change" buttons line up)
        .child(div().w(px(88.)).flex_shrink_0().children(default.map(|d| button(("tour-default", n), p, t!("Default"), move |window, cx| d(window, cx)))))
        .into_any_element()
}

fn end_page(p: &Palette, window: &mut Window, cx: &mut App) -> AnyElement {
    let preview = live_window(p, window, cx);
    let s = cx.global::<Settings>().clone();
    let look = look_now(cx);
    let scroll = cx.global::<Setup>().scroll.clone();
    let defaults = (Settings::default(), LookSettings::default());
    let mut body: Vec<AnyElement> = vec![heading(p, "Your leaf", "What you set differently from how leaf comes.")];
    let mut n = 0usize;

    if modules::MODULES.iter().any(|m| modules::own_on(&s, m.module) != modules::own_on(&defaults.0, m.module)) {
        body.push(
            shell(p)
                .overflow_hidden()
                .child(difference(
                    p,
                    n,
                    t!("Parts of leaf").into(),
                    |cx| go(At::Parts, cx),
                    Some(Box::new(|_, cx| put_back(&Settings::default(), &PART_KEYS, &LookSettings::default(), &[], cx))),
                ))
                .into_any_element(),
        );
        n += 1;
    }
    let (now, now_look) = (toml::Table::try_from(&s).unwrap_or_default(), toml::Table::try_from(&look).unwrap_or_default());
    let (def, def_look) = (toml::Table::try_from(&defaults.0).unwrap_or_default(), toml::Table::try_from(&defaults.1).unwrap_or_default());
    let mut listed: HashSet<&str> = HashSet::new();
    for chapter in Chapter::ALL {
        let mut rows: Vec<AnyElement> = Vec::new();
        for (ix, step) in STEPS.iter().enumerate().filter(|(_, st)| st.chapter == chapter && part_on(&s, st)) {
            for item in step.items {
                if !(tables_differ(&now, &def, item.keys) || tables_differ(&now_look, &def_look, item.look_keys)) || !listed.insert(item.title) {
                    continue;
                }
                let default: Option<Box<dyn Fn(&mut Window, &mut App)>> = if item.system {
                    None
                } else {
                    Some(Box::new(move |window: &mut Window, cx: &mut App| to_defaults(item.keys.to_vec(), item.look_keys.to_vec(), window, cx)))
                };
                rows.push(difference(p, n, crate::i18n::t(item.title).into(), move |cx| jump(ix, cx), default));
                n += 1;
            }
        }
        if !rows.is_empty() {
            let (icon, name) = chapter.label();
            body.push(
                shell(p)
                    .overflow_hidden()
                    .child(h_flex().px_3().py_2().gap_2().items_center().text_sm().font_weight(FontWeight::SEMIBOLD).child(Icon::new(icon).size(px(14.)).text_color(p.accent)).child(crate::i18n::t(name)))
                    .children(rows)
                    .into_any_element(),
            );
        }
    }
    if n == 0 {
        body.push(div().text_sm().text_color(p.text_secondary).child(t!("Everything is as leaf comes.")).into_any_element());
    }

    body.push(section(p, t!("Helper programs")));
    body.push(div().text_xs().text_color(p.text_secondary).child(t!("leaf can use these when they are installed. It installs nothing itself.")).into_any_element());
    for h in [modules::Helper::Git, modules::Helper::YtDlp, modules::Helper::Ffmpeg, modules::Helper::Rclone] {
        let (found, version) = h.found(&s);
        let state = match (found, version) {
            (true, Some(v)) => format!("{} {}, {} {v}", h.name(), crate::i18n::t("found"), crate::i18n::t("version")),
            (true, None) => format!("{} {}", h.name(), crate::i18n::t("found")),
            (false, _) => format!("{} {}: {} `{}`", h.name(), crate::i18n::t("not found"), crate::i18n::t("install with"), h.install()),
        };
        body.push(shell(p).child(card_body(p, if found { L::Check } else { L::Info }, state.into(), Some(crate::i18n::t(h.unlocks()).to_string().into()), None)).into_any_element());
    }

    body.push(section(p, t!("Next")));
    let link = |id: &'static str, icon: L, title: &'static str, desc: &'static str, run: fn(&mut App)| {
        shell(p)
            .id(id)
            .cursor_pointer()
            .hover(|s| s.bg(p.pressed))
            .on_click(move |_, window, cx| {
                run(cx);
                window.remove_window();
            })
            .child(card_body(p, icon, crate::i18n::t(title).into(), Some(crate::i18n::t(desc).into()), Some(Icon::new(L::ChevronRight).size(px(14.)).text_color(p.text_secondary).into_any_element())))
            .into_any_element()
    };
    body.push(link("setup-home", L::House, "Open Home", "Your drives, pinned folders and recent places on one page.", |cx| to_main(Box::new(crate::actions::GoHome), cx)));
    body.push(link("setup-features", L::Sparkles, "Settings > Features", "Turn parts of leaf on or off any time.", |cx| to_settings(Page::Modules, cx)));
    body.push(link("setup-palette", L::Command, "The command palette", "Ctrl+Shift+P finds every command by name.", |cx| to_main(Box::new(crate::actions::ToggleCommandPalette), cx)));
    body.push(link("setup-guide", L::BookOpen, "The guide", "Short steps for things you may want to do. F1 opens it any time.", |cx| to_settings(Page::Guide, cx)));
    body.push(link("setup-can-do", L::Search, "What leaf can do", "Every command with its shortcut.", |cx| to_settings(Page::Features, cx)));
    // (the real cards of Settings > Advanced, with their own file dialogs)
    body.extend(settings_view::pick(Page::Advanced, &[t!("Export settings"), t!("Import settings")], p, &s, cx).into_iter().flatten());

    let list = div().id("tour-end").size_full().overflow_y_scroll().track_scroll(&scroll).pr_1().child(v_flex().w_full().gap_2().pb_3().children(body));
    let size = window.viewport_size();
    let (w, h) = (f32::from(size.width), f32::from(size.height));
    if w < NARROW {
        v_flex()
            .size_full()
            .px_4()
            .pt_3()
            .gap_2()
            .child(preview.h(px((h * 0.45).max(230.))).flex_shrink_0())
            .child(div().flex_1().min_h_0().child(list))
            .into_any_element()
    } else {
        h_flex()
            .size_full()
            .items_stretch()
            .px_4()
            .py_3()
            .gap_4()
            .child(div().w(px((w * 0.4).min(460.))).h_full().flex_shrink_0().child(list))
            .child(preview.flex_1().min_w_0().h_full())
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{At, LookSettings, Settings, differs, differs_look, neighbour, parse_step, restore, restore_look, saved_step};

    #[test]
    fn a_key_the_old_settings_did_not_write_is_removed() {
        let from = Settings::default();
        let mut now = from.clone();
        now.background_image = Some("trail.jpg".into());
        now.modules.insert("sync".into(), false);
        let back = restore(&now, &from, &["background_image", "modules"]);
        assert!(back.background_image.is_none() && back.modules.is_empty());
        assert!(differs(&now, &from, &["background_image"]));
        assert!(!differs(&back, &from, &["background_image", "modules"]));
    }

    #[test]
    fn a_key_that_is_not_named_keeps_its_value() {
        let from = Settings::default();
        let mut now = from.clone();
        now.theme_name = "index".into();
        now.tips_seen.push("sync".into());
        let back = restore(&now, &from, &["theme_name"]);
        assert_eq!(back.theme_name, from.theme_name);
        assert_eq!(back.tips_seen, vec!["sync".to_string()]);
    }

    #[test]
    fn a_table_key_moves_whole() {
        let from = Settings::default();
        let mut now = from.clone();
        let mut table = toml::Table::try_from(&now.columns).unwrap();
        let flags: Vec<(String, bool)> = table.iter().filter_map(|(k, v)| Some((k.clone(), v.as_bool()?))).collect();
        for (k, on) in flags {
            table.insert(k, toml::Value::Boolean(!on));
        }
        now.columns = toml::Value::Table(table).try_into().unwrap();
        assert!(differs(&now, &from, &["columns"]));
        assert!(!differs(&restore(&now, &from, &["columns"]), &from, &["columns"]));
    }

    #[test]
    fn the_look_settings_move_by_key_too() {
        let from = LookSettings::default();
        let now = LookSettings { look_loop: true, look_text_wrap: false, ..from.clone() };
        let back = restore_look(&now, &from, &["look_loop"]);
        assert!(!back.look_loop && !back.look_text_wrap);
        assert!(differs_look(&back, &from, &["look_text_wrap"]));
    }

    #[test]
    fn the_saved_place_is_read_back() {
        assert_eq!(saved_step(At::Start, false), None);
        for essentials in [false, true] {
            for at in [At::Parts, At::Step(0)] {
                assert_eq!(parse_step(&saved_step(at, essentials).unwrap()), (at, essentials));
            }
        }
        assert_eq!(saved_step(At::End, true), Some(String::new()));
        assert_eq!(parse_step("end"), (At::End, false));
        assert_eq!(parse_step("no such step"), (At::Start, false));
    }

    #[test]
    fn the_walk_goes_over_the_steps_there_are() {
        let steps = [1, 4];
        assert_eq!(neighbour(At::Parts, &steps, false), At::Step(1));
        assert_eq!(neighbour(At::Step(1), &steps, false), At::Step(4));
        assert_eq!(neighbour(At::Step(3), &steps, true), At::Step(1));
        assert_eq!(neighbour(At::Step(4), &steps, false), At::End);
        assert_eq!(neighbour(At::Step(1), &steps, true), At::Parts);
        assert_eq!(neighbour(At::End, &steps, true), At::Step(4));
    }
}
