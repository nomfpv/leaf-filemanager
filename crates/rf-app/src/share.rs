//! The Share buttons (the file list's menu and toolbar, leaf-look): Windows' share sheet over the window they were pressed in
//! (`leaf_sys::share`, issue 48). The items are looked up on a worker; the sheet is shown from a task of the window's thread, which
//! runs outside the app's own work (Windows pumps messages while it shows the sheet).

use std::path::PathBuf;

use gpui_kit::App;

use crate::t;

/// Opens the share sheet for `paths` over the window `hwnd`.
pub fn open(hwnd: isize, paths: Vec<PathBuf>, cx: &mut App) {
    // (only Windows' sheet needs a window to stand over; elsewhere a window may have no handle at all)
    if paths.is_empty() || (cfg!(windows) && hwnd == 0) {
        return;
    }
    let title = match paths.as_slice() {
        [one] => one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        many => format!("{} {}", many.len(), t!("items")),
    };
    let ready = cx.background_executor().spawn(async move { leaf_sys::share::prepare(&paths) });
    cx.spawn(async move |_cx| match ready.await {
        Ok(items) => {
            #[cfg(windows)]
            let shown = leaf_sys::share::show(hwnd, items, &title);
            // (there the device list is a program of its own that is waited for: not on the window's thread)
            #[cfg(not(windows))]
            let shown = _cx.background_executor().spawn(async move { leaf_sys::share::show(hwnd, items, &title) }).await;
            if let Err(e) = shown {
                log::warn!("share: {e:#}");
            }
        }
        Err(e) => log::warn!("share: {e:#}"),
    })
    .detach();
}
