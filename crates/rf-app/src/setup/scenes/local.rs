//! The previews of Home, the Space viewer, search, menus, dialogs and the system: one function for each scene, in `local/`, and here
//! what they share. A setting is found by the fields it changes (`Item::keys`, `Item::look_keys`), so the ring and the acted-out
//! behaviour do not depend on the wording of a card.
//!
//! Where a setting only changes behaviour the scene plays a slow loop ([`step`]); it repaints only when the next step is due, and a
//! preview that is not live (or with animations off) shows the last step.

mod home;
mod menu;
mod search;
mod system;
mod viewer;

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::icons::{self, Category};
use crate::setup::plan::Scene;
use crate::setup::stage::View;
use crate::settings::{AnimPref, DatePref};
use crate::theme;

pub fn render(scene: Scene, v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    match scene {
        Scene::Home => home::render(v),
        Scene::Viewer => viewer::render(v, window, cx),
        Scene::HyperSearch => search::hyper(v),
        Scene::Palette => search::palette(v),
        Scene::ContextMenu => menu::render(v),
        Scene::DeleteDialog => system::delete(v, window, cx),
        Scene::Startup => system::startup(v, window, cx),
        Scene::Tray => system::tray(v, window, cx),
        Scene::DefaultManager => system::default_manager(v),
        Scene::Storage => system::storage(v, window, cx),
        _ => desk(v).into_any_element(),
    }
}

/// Whether the setting pointed at changes this field.
fn on(v: &View<'_>, key: &str) -> bool {
    v.focus.is_some_and(|i| i.keys.contains(&key) || i.look_keys.contains(&key))
}

/// The title of the card pointed at ("" when none).
fn title(v: &View<'_>) -> &'static str {
    v.focus.map_or("", |i| i.title)
}

/// The ground every scene stands on: the whole box, clipped.
fn desk(v: View<'_>) -> Div {
    div().size_full().relative().overflow_hidden().bg(v.p.solid_window).text_color(v.p.text).text_xs()
}

/// A floating window or card.
fn card(v: View<'_>) -> Div {
    v_flex().overflow_hidden().rounded(px(v.p.radius)).bg(v.p.card_bg).border_1().border_color(v.p.border).shadow_lg().text_color(v.p.text)
}

/// The ring around the part the setting changes. The border is always there (clear when not pointed at), so nothing moves.
fn ring(v: View<'_>, hit: bool, child: impl IntoElement) -> Div {
    v_flex()
        .min_w_0()
        .min_h_0()
        .p(px(1.))
        .border_2()
        .rounded(px(v.p.radius + 3.))
        .border_color(if hit { v.p.accent.opacity(0.75) } else { gpui_kit::transparent_black() })
        .child(child)
}

/// One line of text, cut with "…".
fn line(text: impl Into<SharedString>) -> Div {
    div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(text.into())
}

/// The sentence under a picture: what is being shown.
fn caption(v: View<'_>, text: impl Into<SharedString>) -> Div {
    div().w_full().px_2().text_center().text_color(v.p.text_secondary).child(line(text))
}

fn keycap(v: View<'_>, text: impl Into<SharedString>, held: bool) -> Div {
    div()
        .flex_shrink_0()
        .px_2()
        .py_0p5()
        .rounded(px(v.p.control_radius.min(6.)))
        .border_1()
        .border_color(if held { v.p.accent } else { v.p.border_strong })
        .bg(if held { v.p.selection } else { v.p.field_bg })
        .child(text.into())
}

fn category(name: &str) -> Category {
    match name.rsplit_once('.') {
        Some((_, ext)) => icons::category_for_ext(ext),
        None => Category::Folder,
    }
}

fn file_icon(v: View<'_>, name: &str, size: f32) -> Icon {
    let cat = category(name);
    Icon::new(icons::icon_for(cat)).size(px(size)).flex_shrink_0().text_color(theme::kind_color(cat, v.p.dark))
}

/// A row of a file list.
fn file_row(v: View<'_>, name: &str, selected: bool, right: impl Into<SharedString>) -> Div {
    let right: SharedString = right.into();
    h_flex()
        .w_full()
        .flex_shrink_0()
        .h(px(v.p.row_height.clamp(20., 28.)))
        .px_2()
        .gap_2()
        .items_center()
        .rounded(px(v.p.row_radius))
        .when(selected, |d| d.bg(v.p.selection))
        .child(file_icon(v, name, 14.))
        .child(line(name.to_string()).flex_1())
        .when(!right.is_empty(), |d| d.child(div().flex_shrink_0().text_color(v.p.text_tertiary).child(right)))
}

/// A tab strip on top of a small window.
fn tab_strip(v: View<'_>, tabs: &[(&str, bool)]) -> Div {
    h_flex().w_full().flex_shrink_0().gap_1().px_1().pt_1().overflow_hidden().bg(v.p.titlebar_bg).children(tabs.iter().map(|(name, active)| {
        h_flex()
            .min_w_0()
            .max_w(px(130.))
            .h(px(24.))
            .px_2()
            .gap_1()
            .items_center()
            .rounded_t(px(v.p.control_radius.min(8.)))
            .when(*active, |d| d.bg(v.p.tab_active))
            .text_color(if *active { v.p.text } else { v.p.text_secondary })
            .child(Icon::new(L::Folder).size(px(12.)).flex_shrink_0())
            .child(line(name.to_string()))
    }))
}

/// A small dialog button.
fn pill(v: View<'_>, text: impl Into<SharedString>, primary: bool) -> Div {
    div()
        .flex_shrink_0()
        .px_3()
        .py_1()
        .rounded(px(v.p.control_radius))
        .border_1()
        .border_color(if primary { v.p.accent } else { v.p.border })
        .when(primary, |d| d.bg(v.p.accent).text_color(v.p.accent_text))
        .child(text.into())
}

/// A size as the list writes it, in the unit the settings choose.
fn size(v: View<'_>, bytes: u64) -> String {
    let base: f64 = if v.s.decimal_sizes { 1000. } else { 1024. };
    let mut n = bytes as f64;
    let mut unit = 0;
    let units = ["B", "KB", "MB", "GB", "TB"];
    while n >= base && unit < units.len() - 1 {
        n /= base;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if n >= 100. {
        format!("{n:.0} {}", units[unit])
    } else {
        format!("{n:.1} {}", units[unit])
    }
}

/// A made-up time of today, written as the date format says.
fn date(v: View<'_>, time: &str) -> String {
    match v.s.date_format {
        DatePref::Application => format!("{}, {time}", crate::i18n::t("Today")),
        DatePref::System => format!("22.12.2026 {time}"),
        DatePref::Universal => format!("2026-12-22 {time}"),
    }
}

fn animated(v: View<'_>) -> bool {
    v.live
        && match v.s.animations {
            AnimPref::On => true,
            AnimPref::Off => false,
            AnimPref::System => leaf_sys::sysparams::client_area_animation(),
        }
}

struct Clock {
    start: Instant,
    /// When the repaint already asked for is due.
    due: Instant,
}
impl Global for Clock {}

/// Which of `count` steps of `ms` each the loop is in, and asks for a repaint when the next one is due. When it does not run: the
/// last step.
fn step(v: View<'_>, window: &mut Window, cx: &mut App, ms: u64, count: u32) -> u32 {
    if !animated(v) {
        return count - 1;
    }
    let now = Instant::now();
    if !cx.has_global::<Clock>() {
        cx.set_global(Clock { start: now, due: now });
    }
    let clock = cx.global_mut::<Clock>();
    let elapsed = now.duration_since(clock.start).as_millis() as u64;
    if now >= clock.due {
        let wait = Duration::from_millis((ms - elapsed % ms).max(33));
        clock.due = now + wait;
        window
            .spawn(cx, async move |cx| {
                cx.background_executor().timer(wait).await;
                let _ = cx.update(|window, _| window.refresh());
            })
            .detach();
    }
    ((elapsed / ms) % u64::from(count)) as u32
}
