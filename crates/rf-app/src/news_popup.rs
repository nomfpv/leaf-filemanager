//! The small "what changed" card: shown once after an update, over the first main window. Not a system window and not a dialog of
//! `prompt`: it waits for those, and lies under them when one comes later. While it is up every key is swallowed, so that nothing
//! happens in the list behind; Enter, Escape, "Got it" and a click beside it put it away.

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::news_list::{self, FIXED, IMPROVED, NEW, REMOVED};
use crate::settings::Settings;
use crate::t;
use crate::theme::{self, Palette};
use crate::workspace::Workspace;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, PartialEq)]
enum Decision {
    Show,
    /// Nothing to say to this user: only note the version, so that the card does not come at the next start.
    Remember,
    Nothing,
}

/// `seen` is `Settings::news_seen`; `first_start`: the setup guide has not been through yet.
fn decide(first_start: bool, seen: &str, current: &str, has_news: bool) -> Decision {
    let key = |v: &str| {
        let mut n = v.split('.').map(|p| p.trim().parse::<u32>().unwrap_or(0));
        (n.next().unwrap_or(0), n.next().unwrap_or(0), n.next().unwrap_or(0))
    };
    if seen == current || key(seen) > key(current) {
        // (a downgrade keeps the newer number: going up again shows nothing twice)
        Decision::Nothing
    } else if first_start || !has_news {
        Decision::Remember
    } else {
        Decision::Show
    }
}

#[derive(Default)]
struct News {
    /// The window the card is over.
    up: Option<AnyWindowHandle>,
    last_key: Option<Instant>,
}
impl Global for News {}

/// How long no key was pressed, and how long nothing else was in the way, before the card comes. The second one is longer than the
/// look for a cut-off copy takes (`status_center::offer_resume`), whose question goes first.
const QUIET: Duration = Duration::from_millis(1500);

/// Called whenever a main window has opened; only the first call of a run does something.
pub(crate) fn offer(cx: &mut App) {
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if ASKED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    // (off-screen test runs compare pictures: no card there unless asked for)
    if leaf_sys::window::offscreen() && std::env::var_os("LEAF_SHOW_NEWS").is_none_or(|v| v != "1") {
        return;
    }
    let s = cx.global::<Settings>();
    // (a table left over from the release before has nothing to say)
    match decide(!s.setup_done, &s.news_seen, VERSION, news_list::VERSION == VERSION) {
        Decision::Nothing => {}
        // (in memory only: the setup's own save takes it along; a file written now would hold an unfinished first start)
        Decision::Remember => cx.global_mut::<Settings>().news_seen = VERSION.to_string(),
        Decision::Show => wait_for_room(cx),
    }
}

fn wait_for_room(cx: &mut App) {
    cx.intercept_keystrokes(|ev, window, cx| {
        let news = cx.default_global::<News>();
        news.last_key = Some(Instant::now());
        if news.up != Some(window.window_handle()) || question_open(window, cx) {
            return;
        }
        let k = &ev.keystroke;
        if k.modifiers.alt && k.key == "f4" {
            return;
        }
        if matches!(k.key.as_str(), "enter" | "escape") && !k.modifiers.modified() {
            close(window, cx);
        }
        cx.stop_propagation();
    })
    .detach();
    cx.spawn(async move |cx| {
        let mut free_since: Option<Instant> = None;
        loop {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            let shown = cx.update(|cx| {
                let Some((handle, ws)) = crate::workspace::first_main_window(cx) else { return false };
                // (the setup guide's window goes first)
                if crate::setup::is_open(cx) {
                    free_since = None;
                    return false;
                }
                let typed = cx.default_global::<News>().last_key.is_some_and(|at| at.elapsed() < QUIET);
                let free = !typed
                    && handle
                        .update(cx, |_, window, cx| !question_open(window, cx) && !window.has_focused_input(cx) && !ws.read(cx).overlay_up())
                        .unwrap_or(false);
                if !free {
                    free_since = None;
                    return false;
                }
                if free_since.get_or_insert_with(Instant::now).elapsed() < QUIET {
                    return false;
                }
                cx.default_global::<News>().up = Some(handle);
                crate::settings::update(cx, |s| s.news_seen = VERSION.to_string());
                true
            });
            if shown {
                break;
            }
        }
    })
    .detach();
}

/// A question or a chooser of leaf's own is over the window.
fn question_open(window: &Window, cx: &App) -> bool {
    crate::prompt::current(window, cx).is_some()
        || crate::conflict_dialog::current(window, cx).is_some()
        || crate::connect_box::current(window, cx).is_some()
        || crate::prop_chooser::is_open(window, cx)
        || crate::organizer::is_open(window, cx)
}

fn close(window: &mut Window, cx: &mut App) {
    cx.default_global::<News>().up = None;
    window.refresh();
}

/// The heading of a group on the card: a small icon, its name and, for the fixes, how many there are.
fn heading(p: &Palette, icon: L, tint: Hsla, title: &'static str, count: Option<usize>) -> Div {
    h_flex()
        .gap_2()
        .items_center()
        .child(Icon::new(icon).size(px(14.)).text_color(tint))
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
        .children(count.map(|n| div().text_color(p.text_secondary).child(n.to_string())))
}

/// The card and the veil under it, when this window has it.
pub(crate) fn render(p: &Palette, window: &Window, cx: &mut Context<Workspace>) -> Option<AnyElement> {
    if cx.try_global::<News>()?.up != Some(window.window_handle()) {
        return None;
    }
    let row = || div().pl(px(22.)).text_color(p.text_secondary);
    // one line per area with fixes on this system; the whole list is behind "All changes"
    let areas: Vec<_> = FIXED.iter().map(|a| (a, news_list::here(a.lines).count())).filter(|(_, n)| *n > 0).collect();
    let mut body = v_flex().id("news-body").min_h_0().overflow_y_scroll().px_4().py_2().gap_2().text_sm().line_height(px(19.));
    if !areas.is_empty() {
        let total = areas.iter().map(|(_, n)| n).sum();
        body = body.child(v_flex().flex_shrink_0().child(heading(p, L::Wrench, p.accent, t!("Fixed"), Some(total))).children(areas.iter().map(|(a, _)| {
            h_flex()
                .pl(px(22.))
                .gap_2()
                .child(div().flex_shrink_0().child(crate::i18n::t(a.name)))
                .child(div().flex_1().min_w_0().truncate().text_color(p.text_secondary).child(crate::i18n::t(a.summary)))
        })));
    }
    for (title, icon, tint, list) in [(t!("Improved"), L::ArrowUp, p.accent, IMPROVED), (t!("New"), L::Sparkles, p.success, NEW), (t!("Removed"), L::Minus, p.text_secondary, REMOVED)] {
        let lines: Vec<_> = news_list::here(list).take(3).collect();
        if !lines.is_empty() {
            body = body.child(v_flex().flex_shrink_0().child(heading(p, icon, tint, title, None)).children(lines.into_iter().map(|l| row().child(crate::i18n::t(l)))));
        }
    }
    let header = h_flex()
        .flex_shrink_0()
        .px_4()
        .pt_3()
        .pb_1()
        .gap_2()
        .items_baseline()
        .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(format!("leaf {VERSION}")))
        .child(div().text_xs().text_color(p.text_secondary).child(t!("What changed")));
    let button = |id: &'static str, label: &'static str| {
        div().id(id).h(px(32.)).px_3().flex().items_center().justify_center().rounded(theme::RADIUS_SM).text_sm().child(label)
    };
    let footer = h_flex()
        .flex_shrink_0()
        .px_4()
        .py_3()
        .justify_between()
        .items_center()
        .bg(p.hover)
        .border_t_1()
        .border_color(p.divider)
        .child(
            button("news-all", t!("All changes"))
                .text_color(p.text_secondary)
                .hover(|s| s.bg(p.hover).text_color(p.text))
                .on_click(cx.listener(|ws, _, window, cx| {
                    close(window, cx);
                    crate::settings_view::open_page_in(window, crate::settings_view::Page::WhatsNew, cx);
                    ws.show_settings_here(window, cx);
                })),
        )
        .child(
            button("news-ok", t!("Got it"))
                .min_w(px(96.))
                .bg(p.accent)
                .text_color(p.accent_text)
                .hover(|s| s.opacity(0.9))
                .active(|s| s.opacity(0.8))
                .on_click(cx.listener(|_, _, window, cx| close(window, cx))),
        );
    let card = v_flex()
        .id("news-card")
        .w(px(340.))
        // (a low window: the middle scrolls, the title and the buttons stay)
        .max_h(window.viewport_size().height - px(24.))
        .rounded(theme::RADIUS)
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
        .shadow_lg()
        .overflow_hidden()
        .text_color(p.text)
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .child(header)
        .child(body)
        .child(footer)
        .map(|card| {
            if crate::settings::animations() {
                card.with_animation("news-in", Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()), |el, t| el.opacity(t).mt(px(10. * (1. - t))))
                    .into_any_element()
            } else {
                card.into_any_element()
            }
        });
    Some(
        div()
            .id("news-layer")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0., 0., 0., 0.25))
            .occlude()
            .on_any_mouse_down(cx.listener(|_, _, window, cx| {
                cx.stop_propagation();
                close(window, cx);
            }))
            .child(card)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::{Decision, decide};

    #[test]
    fn the_card_comes_once_after_an_update() {
        assert_eq!(decide(true, "", "0.10.0", true), Decision::Remember, "first start: the setup guide is there instead");
        assert_eq!(decide(false, "", "0.10.0", true), Decision::Show, "an update from a version without the card");
        assert_eq!(decide(false, "0.9.4", "0.10.0", true), Decision::Show, "a new version");
        assert_eq!(decide(false, "0.10.0", "0.10.0", true), Decision::Nothing, "the same version");
        assert_eq!(decide(false, "0.10.0", "0.9.4", true), Decision::Nothing, "an older version after a downgrade");
        assert_eq!(decide(false, "0.9.4", "0.10.0", false), Decision::Remember, "a release with nothing to say");
    }
}
