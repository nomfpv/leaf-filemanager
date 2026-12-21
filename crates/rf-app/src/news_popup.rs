//! The small "what changed" card: shown once after an update, over the first main window. Not a system window and not a dialog of
//! `prompt`: it waits for those, and lies under them when one comes later. While it is up every key is swallowed, so that nothing
//! happens in the list behind; Enter, Escape, "Got it" and a click beside it put it away.

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::settings::Settings;
use crate::t;
use crate::theme::{self, Palette};
use crate::workspace::Workspace;

/// What this release says, at most 4 lines a group and 7 words a line. The next release changes only this table; a group with no
/// lines is left out.
const NEWS: [Group; 3] = [
    Group {
        title: "Fixed",
        icon: L::Wrench,
        lines: &["Undo, Replace and Resume keep your files", "Enter opens what is selected", "Settings are never lost", "About 150 more bugs"],
    },
    Group {
        title: "New",
        icon: L::Sparkles,
        lines: &["All windows come back after a restart", "Shift+Home, End and Page keys select", "Right-click on Home tiles", "Big folders no longer freeze"],
    },
    Group { title: "Removed", icon: L::Minus, lines: &["Windows-only commands on Linux"] },
];

struct Group {
    title: &'static str,
    icon: L,
    lines: &'static [&'static str],
}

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
    match decide(!s.setup_done, &s.news_seen, VERSION, NEWS.iter().any(|g| !g.lines.is_empty())) {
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
        || crate::prop_chooser::is_open(window, cx)
        || crate::organizer::is_open(window, cx)
}

fn close(window: &mut Window, cx: &mut App) {
    cx.default_global::<News>().up = None;
    window.refresh();
}

/// The card and the veil under it, when this window has it.
pub(crate) fn render(p: &Palette, window: &Window, cx: &mut Context<Workspace>) -> Option<AnyElement> {
    if cx.try_global::<News>()?.up != Some(window.window_handle()) {
        return None;
    }
    let mut body = v_flex().p_4().gap_3().child(
        v_flex()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(format!("leaf {VERSION}")))
            .child(div().text_xs().text_color(p.text_secondary).child(t!("What changed"))),
    );
    for (i, g) in NEWS.iter().filter(|g| !g.lines.is_empty()).enumerate() {
        let tint = match i {
            0 => p.accent,
            1 => p.success,
            _ => p.text_secondary,
        };
        body = body.child(
            v_flex()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Icon::new(g.icon.clone()).size(px(14.)).text_color(tint))
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(crate::i18n::t(g.title))),
                )
                .children(g.lines.iter().map(|l| div().pl(px(22.)).text_sm().text_color(p.text_secondary).child(crate::i18n::t(l)))),
        );
    }
    let button = |id: &'static str, label: &'static str| {
        div().id(id).h(px(32.)).px_3().flex().items_center().justify_center().rounded(theme::RADIUS_SM).text_sm().child(label)
    };
    let footer = h_flex()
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
                    crate::settings_view::open_page(crate::settings_view::Page::WhatsNew, cx);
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
        .rounded(theme::RADIUS)
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
        .shadow_lg()
        .overflow_hidden()
        .text_color(p.text)
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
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
    use super::{Decision, NEWS, decide};

    #[test]
    fn the_card_comes_once_after_an_update() {
        assert_eq!(decide(true, "", "0.10.0", true), Decision::Remember, "first start: the setup guide is there instead");
        assert_eq!(decide(false, "", "0.10.0", true), Decision::Show, "an update from a version without the card");
        assert_eq!(decide(false, "0.9.4", "0.10.0", true), Decision::Show, "a new version");
        assert_eq!(decide(false, "0.10.0", "0.10.0", true), Decision::Nothing, "the same version");
        assert_eq!(decide(false, "0.10.0", "0.9.4", true), Decision::Nothing, "an older version after a downgrade");
        assert_eq!(decide(false, "0.9.4", "0.10.0", false), Decision::Remember, "a release with nothing to say");
    }

    #[test]
    fn the_texts_stay_short() {
        for g in &NEWS {
            assert!(g.lines.len() <= 4, "{}", g.title);
            assert!(g.lines.iter().all(|l| l.split_whitespace().count() <= 7), "{}", g.title);
        }
    }
}
