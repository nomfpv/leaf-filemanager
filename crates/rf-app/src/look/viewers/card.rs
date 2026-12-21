//! Cards for files the viewer doesn't open by itself: a member too large to be extracted just because the selection passed over
//! it, and a cloud file that is not on this PC (reading it would download it).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::v_flex;
use gpui_kit::*;

use crate::look::viewer::{Prepared, Probe, Viewer};
use crate::t;

/// Online-only files the user asked for.
static WANTED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// Whether `path` is a cloud file the viewer must not read (and so download) by itself.
pub(crate) fn held_back(path: &std::path::Path) -> bool {
    leaf_sys::drives::is_cloud_placeholder(path) && !WANTED.lock().unwrap().as_ref().is_some_and(|w| w.contains(path))
}

#[derive(Default)]
pub struct CardViewer {
    path: PathBuf,
    cloud: bool,
}

impl Viewer for CardViewer {
    fn name(&self) -> &'static str {
        "card"
    }
    fn priority(&self) -> i32 {
        i32::MAX
    }
    fn can_handle(&self, f: &Probe) -> bool {
        // (leaf sends a path inside an archive, not an extracted copy, only for a member it did not extract)
        let in_archive = !f.exists && crate::archive_view::split_inside(&f.path).is_some();
        in_archive || (f.exists && !f.is_dir && held_back(&f.path))
    }
    fn prepare(&mut self, f: &Probe, _cx: &mut App) -> Prepared {
        self.path = f.path.clone();
        self.cloud = f.exists;
        Prepared::new((520.0, 220.0), super::file_name(&f.path))
    }
    fn render(&mut self, window: &mut Window, _cx: &mut App) -> AnyElement {
        let p = crate::theme::Palette::for_window(window);
        let text = if self.cloud {
            t!("This file is online only and not on this PC. Previewing it downloads it.")
        } else {
            t!("Too large to preview from inside the archive. Extract it to see it.")
        };
        let mut col = v_flex().size_full().items_center().justify_center().gap_4().p_6().bg(p.content_bg).child(div().text_color(p.text_secondary).child(text));
        if self.cloud {
            let path = self.path.clone();
            col = col.child(Button::new("card-download").primary().label(t!("Download and preview")).on_click(move |_, _, cx| {
                WANTED.lock().unwrap().get_or_insert_with(HashSet::new).insert(path.clone());
                // (after this click is handled: the window is busy with it now)
                cx.defer(crate::look::LookManager::reload);
            }));
        }
        col.into_any_element()
    }
}
