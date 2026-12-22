use gpui_kit::*;

use crate::setup::plan::Scene;
use crate::setup::stage::View;

pub fn render(_scene: Scene, v: View<'_>, _window: &mut Window, _cx: &mut App) -> AnyElement {
    div().size_full().bg(v.p.content_bg).into_any_element()
}
