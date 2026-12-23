//! Shortcut editor (Settings → Keyboard shortcuts): click a command, press the new keys.
//!
//! Capturing uses a keystroke interceptor, so the pressed keys never reach their current action
//! (pressing Ctrl+N while recording does not open a window). Escape cancels. The new binding is
//! stored in `settings.toml` → `[keybindings]`, and the user's bindings are made anew at once
//! (`actions::rebind_user`). Recording ends when the page, the window or the focus is left.

use gpui_kit::*;

/// The command (short action name, e.g. "NewFolder") waiting for keys and when recording started (a forgotten capture expires).
#[derive(Default)]
pub struct KeyCapture(pub Option<(String, std::time::Instant)>, Option<Place>, bool);
impl Global for KeyCapture {}

/// Where recording was started: the window and the settings page.
#[derive(Clone, Copy, PartialEq)]
struct Place {
    window: AnyWindowHandle,
    page: crate::settings_view::Page,
}

/// Whether the recording goes on: only where it was started, with that window in front.
fn goes_on<P: PartialEq>(started_at: &P, now: Option<P>, age: std::time::Duration) -> bool {
    age <= std::time::Duration::from_secs(15) && now.as_ref() == Some(started_at)
}

/// Where the user is now, as far as recording cares; `None`: not on a settings page of an active window. The setup guide's window
/// shows the same cards: there the step stands for the page (`setup::go` ends a recording when the step is left).
fn place_now(window: AnyWindowHandle, active: bool, cx: &App) -> Option<Place> {
    if crate::setup::is_window(window, cx) {
        return active.then_some(Place { window, page: crate::settings_view::Page::General });
    }
    let shown = active && crate::workspace::shows_settings(window, cx);
    shown.then(|| Place { window, page: crate::settings_view::current_page(window, cx) })
}

/// Whether the last key pressed while recording was refused (a key that needs a modifier).
pub fn refused(cx: &App) -> bool {
    cx.try_global::<KeyCapture>().is_some_and(|c| c.0.is_some() && c.2)
}

/// Why a key was refused.
pub fn refusal() -> &'static str {
    crate::t!("That key alone would be taken away from typing. Hold Ctrl, Alt or Win with it, or use a function key (F1 to F24).")
}

/// Ends a recording without a new shortcut; the quick search's own shortcut comes back.
pub fn cancel(cx: &mut App) {
    let Some((action, _)) = cx.try_global::<KeyCapture>().and_then(|c| c.0.clone()) else { return };
    cx.set_global(KeyCapture::default());
    if action == crate::quick_search::CAPTURE_ACTION {
        crate::quick_search::resync(cx);
    }
    cx.refresh_windows();
}

const MODIFIER_KEYS: [&str; 6] = ["control", "shift", "alt", "platform", "function", ""];

/// A global shortcut needs a modifier (Shift alone only makes a capital) or a function key: a bare letter would be taken from
/// text boxes and from type-to-find.
fn may_be_global(k: &Keystroke) -> bool {
    let m = &k.modifiers;
    m.control || m.alt || m.platform || k.key.strip_prefix('f').is_some_and(|n| n.parse::<u8>().is_ok())
}

/// GPUI keystroke string (`ctrl-shift-k`) from a keystroke, or `None` for a modifier-only press.
fn keys_of(k: &Keystroke) -> Option<String> {
    if MODIFIER_KEYS.contains(&k.key.as_str()) {
        return None;
    }
    let m = &k.modifiers;
    let mut s = String::new();
    if m.control {
        s.push_str("ctrl-");
    }
    if m.alt {
        s.push_str("alt-");
    }
    if m.shift {
        s.push_str("shift-");
    }
    if m.platform {
        s.push_str("win-");
    }
    s.push_str(&k.key);
    Some(s)
}

/// "ctrl-shift-k" → "Ctrl+Shift+K" (as shown in the UI).
pub fn pretty(keys: &str) -> String {
    // "ctrl--" means Ctrl + minus: keep the trailing '-' as the key
    if let Some(mods) = keys.strip_suffix("--") {
        let head = pretty(mods);
        return if head.is_empty() { "-".into() } else { format!("{head}+-") };
    }
    keys.split('-')
        .map(|p| match p {
            "ctrl" => "Ctrl".to_string(),
            "alt" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            "win" => "Win".to_string(),
            k if k.chars().count() == 1 => k.to_uppercase(),
            k => {
                let mut c = k.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Installs the interceptor once at startup.
pub fn init(cx: &mut App) {
    cx.set_global(KeyCapture::default());
    cx.intercept_keystrokes(|ev, window, cx| {
        let c = cx.global::<KeyCapture>();
        let (Some((action, started)), Some(at)) = (c.0.clone(), c.1) else { return };
        // left the page or the window since: the key is for what is on screen now
        if !goes_on(&at, place_now(window.window_handle(), window.is_window_active(), cx), started.elapsed()) {
            cancel(cx);
            return;
        }
        cx.stop_propagation();
        if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() {
            cancel(cx);
            return;
        }
        let Some(keys) = keys_of(&ev.keystroke) else { return };
        if !may_be_global(&ev.keystroke) {
            cx.global_mut::<KeyCapture>().2 = true;
            window.refresh();
            return;
        }
        cx.set_global(KeyCapture::default());
        if action == crate::quick_search::CAPTURE_ACTION {
            // the quick search's global shortcut: a setting, not an action binding
            crate::settings::update(cx, |s| s.quick_search_keys = keys.clone());
            crate::quick_search::resync(cx);
            window.refresh();
            return;
        }
        crate::settings::update(cx, |s| {
            // one custom shortcut per command: replace an earlier one
            s.keybindings.retain(|_, a| *a != action);
            s.keybindings.insert(keys.clone(), action.clone());
        });
        crate::actions::rebind_user(cx);
        window.refresh();
    })
    .detach();
}

pub fn start(action: String, window: &Window, cx: &mut App) {
    // recording the quick search's shortcut was given up for another command: it comes back
    cancel(cx);
    let quick_search = action == crate::quick_search::CAPTURE_ACTION;
    let started = std::time::Instant::now();
    if quick_search {
        // the current global shortcut would swallow the keys being recorded
        crate::quick_search::release_for_capture();
    }
    let at = Place { window: window.window_handle(), page: crate::settings_view::current_page(window.window_handle(), cx) };
    cx.set_global(KeyCapture(Some((action, started)), Some(at), false));
    // while it records, look whether the user is still there: leaving ends it even when no key follows
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
            let ours = cx.update(|cx| {
                if cx.global::<KeyCapture>().0.as_ref().is_none_or(|(_, t)| *t != started) {
                    return false;
                }
                let active = at.window.update(cx, |_, window, _| window.is_window_active()).unwrap_or(false);
                let on = goes_on(&at, place_now(at.window, active, cx), started.elapsed());
                if !on {
                    cancel(cx);
                }
                on
            });
            if !ours {
                break;
            }
        }
    })
    .detach();
}

pub fn capturing(cx: &App) -> Option<String> {
    cx.try_global::<KeyCapture>().and_then(|c| c.0.as_ref().map(|(a, _)| a.clone()))
}

/// User override for a command, if any (keys in GPUI syntax).
pub fn custom_keys(action: &str, cx: &App) -> Option<String> {
    cx.global::<crate::settings::Settings>()
        .keybindings
        .iter()
        .find(|(_, a)| a.as_str() == action || a.strip_prefix("leaf::") == Some(action))
        .map(|(k, _)| k.clone())
}

/// A shortcut as compared between commands: "Ctrl+Shift+K" and "ctrl-shift-k" are the same,
/// as are the arrows and Del of the built-in list and the names GPUI gives those keys.
pub fn canon(shown: &str) -> String {
    shown
        .to_lowercase()
        .split('+')
        .map(|k| match k.trim() {
            "←" => "left",
            "→" => "right",
            "↑" => "up",
            "↓" => "down",
            "del" => "delete",
            k => k,
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Commands whose keys another command has too: action name → the other command's label.
/// `entries` is (label, built-in keys as shown, action name); a custom shortcut replaces the
/// built-in one in the comparison.
pub fn conflicts(entries: &[(&'static str, String, String)], custom: &dyn Fn(&str) -> Option<String>) -> std::collections::HashMap<String, &'static str> {
    let keys: Vec<Option<String>> = entries
        .iter()
        .map(|(_, built_in, action)| match custom(action) {
            Some(k) => Some(canon(&pretty(&k))),
            None if built_in.is_empty() => None,
            None => Some(canon(built_in)),
        })
        .collect();
    let mut out = std::collections::HashMap::new();
    for (i, k) in keys.iter().enumerate() {
        let Some(k) = k else { continue };
        // only shortcuts the user set are reported: the built-in list may share a key between
        // commands that apply in different places
        if let Some(j) = (0..keys.len()).find(|&j| j != i && keys[j].as_ref() == Some(k) && (custom(&entries[i].2).is_some() || custom(&entries[j].2).is_some())) {
            out.insert(entries[i].2.clone(), entries[j].0);
        }
    }
    out
}

pub fn reset(action: &str, cx: &mut App) {
    let action = action.to_string();
    crate::settings::update(cx, |s| {
        s.keybindings.retain(|_, a| *a != action && a.strip_prefix("leaf::") != Some(action.as_str()))
    });
    crate::actions::rebind_user(cx);
}

/// The user's shortcuts as the menus and the palette read them, where there is no `App` at hand (kept by
/// `Settings::apply_side_effects`).
static USER_KEYS: std::sync::RwLock<std::collections::BTreeMap<String, String>> = std::sync::RwLock::new(std::collections::BTreeMap::new());

pub fn set_user_keys(map: &std::collections::BTreeMap<String, String>) {
    *USER_KEYS.write().unwrap_or_else(|e| e.into_inner()) = map.clone();
}

pub fn user_keys() -> std::sync::RwLockReadGuard<'static, std::collections::BTreeMap<String, String>> {
    USER_KEYS.read().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::pretty;

    #[test]
    fn a_custom_shortcut_on_another_commands_keys_is_reported() {
        let entries = [("New tab", "Ctrl+T".to_string(), "NewTab".to_string()), ("Back", "Alt+←".to_string(), "GoBack".to_string()), ("Show/hide shelf", String::new(), "ToggleShelf".to_string())];
        let none = |_: &str| None;
        assert!(super::conflicts(&entries, &none).is_empty());
        // the shelf gets Ctrl+T: both commands are marked, each naming the other
        let shelf = |a: &str| (a == "ToggleShelf").then(|| "ctrl-t".to_string());
        let c = super::conflicts(&entries, &shelf);
        assert_eq!(c.get("ToggleShelf"), Some(&"New tab"));
        assert_eq!(c.get("NewTab"), Some(&"Show/hide shelf"));
        assert_eq!(c.len(), 2);
        // an arrow key, written the way GPUI names it
        let back = |a: &str| (a == "ToggleShelf").then(|| "alt-left".to_string());
        assert_eq!(super::conflicts(&entries, &back).get("GoBack"), Some(&"Show/hide shelf"));
        // moving a command away from its built-in keys frees them
        let moved = |a: &str| match a {
            "NewTab" => Some("ctrl-alt-n".to_string()),
            "ToggleShelf" => Some("ctrl-t".to_string()),
            _ => None,
        };
        assert!(super::conflicts(&entries, &moved).is_empty());
    }

    #[test]
    fn recording_ends_when_the_user_leaves_and_a_bare_letter_is_no_shortcut() {
        use std::time::Duration;
        let a = Duration::from_secs(1);
        assert!(super::goes_on(&(1, "shortcuts"), Some((1, "shortcuts")), a));
        for now in [None, Some((2, "shortcuts")), Some((1, "look"))] {
            assert!(!super::goes_on(&(1, "shortcuts"), now, a), "{now:?}");
        }
        assert!(!super::goes_on(&1, Some(1), Duration::from_secs(16)));
        let k = |s: &'static str| super::may_be_global(&gpui_kit::Keystroke::parse(s).unwrap());
        for ok in ["ctrl-j", "alt-a", "win-e", "f2", "shift-f6"] {
            assert!(k(ok), "{ok}");
        }
        for no in ["a", "f", "shift-a", "space", "delete", "enter"] {
            assert!(!k(no), "{no}");
        }
    }

    #[test]
    fn pretty_keys() {
        assert_eq!(pretty("ctrl-shift-k"), "Ctrl+Shift+K");
        assert_eq!(pretty("alt-f4"), "Alt+F4");
        assert_eq!(pretty("ctrl-pageup"), "Ctrl+Pageup");
        assert_eq!(pretty("ctrl--"), "Ctrl+-");
    }
}
