//! The setup guide's previews of transfers, downloads, servers, sharing and developer tools: one picture per scene, drawn only from
//! the [`View`] (nothing is read, started or sent). Here the dispatch and the small parts every picture shares.

mod dev;
mod downloads;
mod servers;
mod transfer;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::settings::AnimPref;
use crate::setup::plan::Scene;
use crate::setup::stage::View;
use crate::theme::{self, Palette};

pub fn render(scene: Scene, v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    match scene {
        Scene::Transfer => transfer::transfer(v, window, cx),
        Scene::Downloads => downloads::queue(v, window, cx),
        Scene::BrowserCapture => downloads::capture(v, window, cx),
        Scene::Video => downloads::video(v, window, cx),
        Scene::Usenet => downloads::usenet(v, window, cx),
        Scene::Torrent => downloads::torrent(v, window, cx),
        Scene::Hosts => servers::hosts(v),
        Scene::Vpn => servers::vpn(v, window, cx),
        Scene::Nearby => servers::nearby(v, window, cx),
        Scene::Terminal => dev::terminal(v, window, cx),
        Scene::Agents => dev::agents(v, window, cx),
        Scene::Checkpoints => dev::checkpoints(v, window, cx),
        _ => div().size_full().bg(v.p.content_bg).into_any_element(),
    }
}

/// Whether the setting pointed at changes one of these fields of `Settings`.
fn hot(v: View<'_>, keys: &[&str]) -> bool {
    v.focus.is_some_and(|i| i.keys.iter().any(|k| keys.contains(k)))
}

/// A part of a picture that some settings change: it carries the ring while one of them is pointed at. The border is always there
/// (clear otherwise), so nothing moves when the ring comes.
fn part(v: View<'_>, keys: &[&str]) -> Div {
    let ring = if hot(v, keys) { v.p.accent.opacity(0.75) } else { v.p.accent.opacity(0.) };
    div().border_2().border_color(ring).rounded(theme::RADIUS)
}

/// The ground of a picture.
fn ground(v: View<'_>) -> Div {
    let font = v.s.font.clone().unwrap_or_else(|| v.p.font_ui.to_string());
    v_flex().size_full().min_w_0().overflow_hidden().p_2().gap_1().bg(v.p.solid_window).text_color(v.p.text).text_xs().when(!font.is_empty(), |d| d.font_family(font))
}

/// A surface on the ground, as the theme draws its sheets (soft with shadows, or flat with a line).
fn panel(p: &Palette) -> Div {
    let d = theme::sheet(p, p.content_bg).min_w_0().overflow_hidden();
    if p.gap > 0. { d } else { d.border_1().border_color(p.border).rounded(px(p.radius)) }
}

/// Text on one line, cut with an ellipsis.
fn line(text: impl Into<SharedString>) -> Div {
    div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(text.into())
}

fn dim(p: &Palette, text: impl Into<SharedString>) -> Div {
    line(text).text_color(p.text_secondary)
}

fn icon(icon: L, size: f32, color: Hsla) -> Icon {
    Icon::new(icon).size(px(size)).flex_shrink_0().text_color(color)
}

/// A small rounded label; filled with the accent when `on`.
fn chip(p: &Palette, text: impl Into<SharedString>, on: bool) -> Div {
    div()
        .flex_shrink_0()
        .h(px(18.))
        .px_2()
        .flex()
        .items_center()
        .whitespace_nowrap()
        .rounded_full()
        .when(on, |d| d.bg(p.accent).text_color(p.accent_text))
        .when(!on, |d| d.bg(p.hover).text_color(p.text_secondary))
        .child(text.into())
}

/// A progress bar, as the transfer strip draws it.
fn bar(p: &Palette, frac: f32, color: Hsla) -> Div {
    div().w_full().h(px(4.)).flex_shrink_0().rounded_full().bg(p.pressed).child(div().h_full().rounded_full().bg(color).w(relative(frac.clamp(0., 1.))))
}

/// A row of a list: an icon, a name that takes the room, and what stands at the right.
fn row(p: &Palette, mark: L, color: Hsla, name: impl Into<SharedString>, right: impl Into<SharedString>) -> Div {
    let right: SharedString = right.into();
    h_flex()
        .w_full()
        .h(px(p.row_height.clamp(18., 24.)))
        .flex_shrink_0()
        .gap_2()
        .px_1()
        .items_center()
        .child(icon(mark, 14., color))
        .child(line(name).flex_1())
        .child(div().flex_shrink_0().whitespace_nowrap().text_color(p.text_tertiary).child(right))
}

/// A size in the units the settings ask for.
fn size(v: View<'_>, bytes: u64) -> String {
    let base: f64 = if v.s.decimal_sizes { 1000. } else { 1024. };
    let mut n = bytes as f64;
    let mut unit = 0;
    while n >= base && unit < 4 {
        n /= base;
        unit += 1;
    }
    let name = ["B", "KB", "MB", "GB", "TB"][unit];
    if unit == 0 || n >= 100. { format!("{n:.0} {name}") } else { format!("{n:.1} {name}") }
}

/// Whether the pictures move.
fn moving(v: View<'_>) -> bool {
    v.live
        && match v.s.animations {
            AnimPref::On => true,
            AnimPref::Off => false,
            AnimPref::System => leaf_sys::sysparams::client_area_animation(),
        }
}

/// Where a loop of `secs` seconds stands (0 to 1). While it runs the window is drawn again about 30 times a second; a picture that
/// does not move gets `still`.
fn clock(v: View<'_>, secs: f32, still: f32, window: &mut Window, cx: &mut App) -> f32 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    static PENDING: AtomicBool = AtomicBool::new(false);
    if !moving(v) {
        return still;
    }
    let t = START.get_or_init(Instant::now).elapsed().as_secs_f32();
    // one timer at a time, however many pictures ask
    if !PENDING.swap(true, Ordering::Relaxed) {
        window
            .spawn(cx, async move |cx| {
                cx.background_executor().timer(Duration::from_millis(33)).await;
                PENDING.store(false, Ordering::Relaxed);
                let _ = cx.update(|window, _| window.refresh());
            })
            .detach();
    }
    (t % secs) / secs
}

#[cfg(test)]
mod tests {
    // (not `super::*`: the toolkit's own `test` attribute would come with it)
    use super::{Palette, View, hot, moving, size};
    use crate::look::config::LookSettings;
    use crate::settings::{AnimPref, Settings};
    use crate::setup::plan::{Item, Spot};
    use crate::settings_view::Page;

    static ITEM: Item = Item { title: "Verify copies", page: Page::Advanced, keys: &["copy_verify"], look_keys: &[], system: false, spot: Spot::Whole, shows: "" };

    #[test]
    fn sizes_follow_the_setting() {
        let (p, mut s, look) = (Palette::dark(), Settings::default(), LookSettings::default());
        s.decimal_sizes = false;
        assert_eq!(size(View { p: &p, s: &s, look: &look, focus: None, live: false }, 1_048_576), "1.0 MB");
        s.decimal_sizes = true;
        assert_eq!(size(View { p: &p, s: &s, look: &look, focus: None, live: false }, 250_000_000), "250 MB");
    }

    #[test]
    fn a_still_picture_does_not_move() {
        let (p, mut s, look) = (Palette::dark(), Settings::default(), LookSettings::default());
        s.animations = AnimPref::On;
        assert!(!moving(View { p: &p, s: &s, look: &look, focus: None, live: false }));
        assert!(moving(View { p: &p, s: &s, look: &look, focus: None, live: true }));
        s.animations = AnimPref::Off;
        assert!(!moving(View { p: &p, s: &s, look: &look, focus: None, live: true }));
    }

    #[test]
    fn the_ring_goes_by_the_changed_field() {
        let (p, s, look) = (Palette::dark(), Settings::default(), LookSettings::default());
        let v = View { p: &p, s: &s, look: &look, focus: Some(&ITEM), live: false };
        assert!(hot(v, &["copy_verify"]));
        assert!(!hot(v, &["copy_speed_limit"]));
    }
}
