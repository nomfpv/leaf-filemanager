//! The previews of the setup guide that are not the window's file list. `scenes/local.rs`: Home, the Space viewer, search, menus,
//! dialogs, the system. `scenes/net.rs`: transfers, downloads, servers, sharing, developer tools.

mod local;
mod net;

use gpui_kit::*;

use super::plan::Scene;
use super::stage::View;

pub fn render(scene: Scene, v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    match scene {
        Scene::Browser => div().into_any_element(),
        Scene::Home
        | Scene::Viewer
        | Scene::HyperSearch
        | Scene::Palette
        | Scene::ContextMenu
        | Scene::DeleteDialog
        | Scene::Startup
        | Scene::Tray
        | Scene::DefaultManager
        | Scene::Storage => local::render(scene, v, window, cx),
        Scene::Transfer
        | Scene::Downloads
        | Scene::Usenet
        | Scene::Torrent
        | Scene::Video
        | Scene::BrowserCapture
        | Scene::Hosts
        | Scene::Vpn
        | Scene::Nearby
        | Scene::Terminal
        | Scene::Agents
        | Scene::Checkpoints => net::render(scene, v, window, cx),
    }
}
