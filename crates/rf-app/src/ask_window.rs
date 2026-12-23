//! A window to ask in, from code that has none at hand.
//!
//! WHY: a click, a key or a menu command runs inside its window's own update, and a second `update` of that window from in there
//! fails. The result was thrown away in many places, so a dialog never came up and the button looked dead. What goes through here
//! runs once the window is free, and says so in the log when there is none.

use gpui_kit::*;

/// Runs `f` in the window in front (else the first one), once it is free.
pub(crate) fn front(cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
    // (which window is in front is asked now: a menu that closes first may change it)
    match cx.active_window().or_else(|| cx.windows().first().copied()) {
        Some(w) => later(cx, w, f),
        None => log::warn!("no window is open to ask in"),
    }
}

/// Runs `f` in the window `w`, once it is free.
pub(crate) fn later(cx: &mut App, w: AnyWindowHandle, f: impl FnOnce(&mut Window, &mut App) + 'static) {
    cx.defer(move |cx| {
        if let Err(e) = w.update(cx, |_, window, cx| f(window, cx)) {
            log::warn!("a dialog could not be shown: {e:#}");
        }
    });
}
