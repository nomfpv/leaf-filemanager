//! What the setup guide is made of: chapters, steps and the settings of each step. The table itself is in `tour.rs`, the pages that
//! show it in `setup.rs`, the live previews in `stage.rs` (the window) and `scenes.rs` (everything that is not the window's list).

use gpui_kit::assets::IconName as L;

use crate::modules::Module;
use crate::settings_view::Page;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Chapter {
    Look,
    Window,
    Files,
    Behavior,
    Home,
    Preview,
    Search,
    Commands,
    Transfers,
    Network,
    Developer,
    System,
}

impl Chapter {
    pub const ALL: [Chapter; 12] = [
        Chapter::Look,
        Chapter::Window,
        Chapter::Files,
        Chapter::Behavior,
        Chapter::Home,
        Chapter::Preview,
        Chapter::Search,
        Chapter::Commands,
        Chapter::Transfers,
        Chapter::Network,
        Chapter::Developer,
        Chapter::System,
    ];

    pub fn label(self) -> (L, &'static str) {
        match self {
            Chapter::Look => (L::Palette, "Look"),
            Chapter::Window => (L::AppWindow, "Window"),
            Chapter::Files => (L::Folder, "Files"),
            Chapter::Behavior => (L::MousePointerClick, "Clicks and keys"),
            Chapter::Home => (L::House, "Home and sidebar"),
            Chapter::Preview => (L::Eye, "Preview"),
            Chapter::Search => (L::Search, "Search"),
            Chapter::Commands => (L::Zap, "Menus and shortcuts"),
            Chapter::Transfers => (L::Download, "Copies and downloads"),
            Chapter::Network => (L::Network, "Servers and sharing"),
            Chapter::Developer => (L::SquareTerminal, "Developer"),
            Chapter::System => (L::Power, "leaf and your PC"),
        }
    }
}

/// The picture a step's settings are shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scene {
    /// A small leaf window with a made-up folder; it takes clicks, hovering and typing (`stage.rs`).
    Browser,
    // ---- the rest is drawn by `scenes.rs`
    Home,
    /// The Space viewer.
    Viewer,
    HyperSearch,
    Palette,
    ContextMenu,
    DeleteDialog,
    Startup,
    Transfer,
    Downloads,
    Usenet,
    Torrent,
    Video,
    BrowserCapture,
    Hosts,
    Vpn,
    Nearby,
    Terminal,
    Agents,
    Checkpoints,
    Tray,
    DefaultManager,
    Storage,
}

/// The part of the scene a setting changes: it gets the ring while the setting is pointed at. `None` when it is the whole scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Spot {
    Whole,
    TitleBar,
    Tabs,
    Toolbar,
    AddressBar,
    Sidebar,
    List,
    Columns,
    Names,
    Icons,
    Dates,
    Sizes,
    PreviewPane,
    StatusBar,
    Scrollbar,
    Corner,
}

/// One setting: the card of a Settings page with this title (`settings_view::pick` takes the real card, so there is one control and
/// one text for each setting in the whole program).
#[derive(Debug)]
pub struct Item {
    /// The title of the card on its Settings page, exactly.
    pub title: &'static str,
    pub page: Page,
    /// The fields of `Settings` it changes; what "undo" puts back and the last page lists. `columns` stands for all of `ColumnPrefs`.
    pub keys: &'static [&'static str],
    /// The fields of `LookSettings` it changes.
    pub look_keys: &'static [&'static str],
    /// It changes something outside leaf's own settings (the registry, autostart): marked, and never undone by the guide's undo.
    pub system: bool,
    pub spot: Spot,
    /// One plain sentence: what to look at in the preview.
    pub shows: &'static str,
}

#[derive(Debug)]
pub struct Step {
    /// Never changes: the guide goes on at this step after a restart.
    pub id: &'static str,
    pub chapter: Chapter,
    pub title: &'static str,
    pub lead: &'static str,
    /// Left out while this part of leaf is off.
    pub module: Option<Module>,
    /// Part of the short tour.
    pub essential: bool,
    pub scene: Scene,
    pub items: &'static [Item],
}
