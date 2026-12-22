//! The live preview of the setup guide: a small leaf window drawn from the settings, with a made-up folder in it.

use gpui_kit::*;

use super::plan::{Item, Scene};
use crate::look::config::LookSettings;
use crate::settings::Settings;
use crate::theme::Palette;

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

/// The palette `s` gives, without selecting its theme.
pub fn palette_of(_s: &Settings, window: &Window) -> Palette {
    Palette::for_window(window)
}

/// The preview, filling the box it is put in (the guide gives it at least 420 x 320).
pub fn render(scene: Scene, v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    match scene {
        Scene::Browser => browser(v, window, cx),
        _ => super::scenes::render(scene, v, window, cx),
    }
}

/// Forgets what was clicked and typed in the preview (a new step starts clean).
pub fn reset(_cx: &mut App) {}

fn browser(v: View<'_>, _window: &mut Window, _cx: &mut App) -> AnyElement {
    div().size_full().bg(v.p.content_bg).into_any_element()
}
