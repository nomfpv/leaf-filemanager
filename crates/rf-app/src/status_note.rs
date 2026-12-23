//! A passing one-line note in one window's status bar (stays for a few seconds, replaced by the next one).

use std::time::{Duration, Instant};

use gpui_kit::*;

/// How long a note stays before clearing itself.
const LIFE: Duration = Duration::from_secs(4);

#[derive(Default)]
struct Note {
    text: String,
    window: Option<WindowId>,
    until: Option<Instant>,
    /// One timer at a time: replacing this drops and cancels the previous timer.
    _clear: Option<Task<()>>,
}
impl Global for Note {}

/// Shows `text` in `window`'s status bar for a few seconds, replacing any previous note.
/// Returns `false` when the status bar is hidden in Settings or `window` has none.
pub fn show(text: impl Into<String>, window: &mut Window, cx: &mut App) -> bool {
    let shown = cx.try_global::<crate::settings::Settings>().is_some_and(|s| s.show_statusbar);
    if !shown || !crate::workspace::is_main_window(window.window_handle(), cx) {
        return false;
    }
    let id = window.window_handle().window_id();
    let until = Instant::now() + LIFE;
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(LIFE).await;
        let _ = cx.update(|cx| {
            if cx.has_global::<Note>() {
                let n = cx.global_mut::<Note>();
                if n.until.is_some_and(|u| u <= Instant::now()) {
                    n.text.clear();
                    n.window = None;
                    n.until = None;
                    cx.refresh_windows();
                }
            }
        });
    });
    let n = cx.default_global::<Note>();
    n.text = text.into();
    n.window = Some(id);
    n.until = Some(until);
    n._clear = Some(task);
    cx.refresh_windows();
    true
}

/// The active note for `window`, if any.
pub fn current(window: &Window, cx: &App) -> Option<String> {
    let n = cx.try_global::<Note>()?;
    if n.window == Some(window.window_handle().window_id()) && n.until.is_some_and(|u| u > Instant::now()) {
        Some(n.text.clone())
    } else {
        None
    }
}

/// Clears the note if it belonged to the closed window.
pub fn window_closed(id: WindowId, cx: &mut App) {
    if !cx.has_global::<Note>() {
        return;
    }
    let n = cx.global_mut::<Note>();
    if n.window == Some(id) {
        n.text.clear();
        n.window = None;
        n.until = None;
        n._clear = None;
    }
}
