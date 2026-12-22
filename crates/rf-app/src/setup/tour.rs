//! The steps of the setup guide.

use super::plan::{Chapter, Item, Scene, Spot, Step};
use crate::settings_view::Page;

pub static STEPS: &[Step] = &[Step {
    id: "theme",
    chapter: Chapter::Look,
    title: "Theme",
    lead: "The three looks of leaf, in light, dark or black.",
    module: None,
    essential: true,
    scene: Scene::Browser,
    items: &[
        Item { title: "Theme", page: Page::Appearance, keys: &["theme_name"], look_keys: &[], system: false, spot: Spot::Whole, shows: "The whole window changes its surfaces, lines and row height." },
        Item { title: "Mode", page: Page::Appearance, keys: &["theme"], look_keys: &[], system: false, spot: Spot::Whole, shows: "Light, dark, or pure black for OLED screens." },
    ],
}];
