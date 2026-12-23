//! Free-space check before a copy or move to another drive: the size of the selection against what the target has left.
//! Asks before starting when it will not fit; a target whose free space is unknown (0) is let through.

use gpui_kit::App;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::t;
use leaf_sys::fileops::Transfer;

/// Only where it can matter: a move inside one drive is a rename, archives and servers have no local free space.
pub fn needed(kind: Transfer, sources: &[PathBuf], dest: &Path) -> bool {
    if sources.is_empty() || crate::archive_view::split(dest).is_some() || crate::remote::is_address_path(dest) {
        return false;
    }
    !(cfg!(windows) && kind == Transfer::Move && sources.iter().all(|s| same_drive(s, dest)))
}

fn same_drive(a: &Path, b: &Path) -> bool {
    use std::path::Component;
    let root = |p: &Path| match p.components().next() {
        Some(Component::Prefix(x)) => Some(x.as_os_str().to_string_lossy().to_lowercase()),
        _ => None,
    };
    root(a).is_some() && root(a) == root(b)
}

/// `Some((needed, free))` when the selection is bigger than the room at `dest`; on a worker (it walks the folders).
pub fn shortfall(kind: Transfer, sources: &[PathBuf], dest: &Path, cancel: &AtomicBool) -> Option<(u64, u64)> {
    // on one file system a move is a rename: nothing to measure, nothing to warn about (Windows tells by the drive letter, in
    // [`needed`]; here it takes a look at the disk, so it is done on this worker)
    #[cfg(not(windows))]
    if kind == Transfer::Move && sources.iter().all(|s| leaf_sys::fileops::same_device(s, dest)) {
        return None;
    }
    // (Windows tells a move within a drive in [`needed`])
    #[cfg(windows)]
    let _ = kind;
    let free = leaf_sys::fileattr::free_space(dest);
    if free == 0 {
        return None;
    }
    let mut total = 0u64;
    for s in sources {
        total = total.saturating_add(tree_size(s, cancel));
        if total > free {
            return Some((total, free));
        }
    }
    None
}

fn tree_size(p: &Path, cancel: &AtomicBool) -> u64 {
    let Ok(m) = std::fs::symlink_metadata(p) else { return 0 };
    if m.is_file() {
        return m.len();
    }
    if !m.is_dir() {
        return 0;
    }
    let mut sum = 0u64;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                sum = sum.saturating_add(e.metadata().map_or(0, |m| m.len()));
            }
        }
    }
    sum
}

/// The question; `go` gets the answer (`true`: start the transfer).
pub fn ask(cx: &mut App, need: u64, free: u64, go: impl FnOnce(bool, &mut App) + 'static) {
    let Some(w) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
        return go(true, cx);
    };
    let msg = format!(
        "{} {}, {} {}.\n\n{}",
        t!("The selection is"),
        rf_core::organize::summary::size_text(need),
        t!("the target has only"),
        rf_core::organize::summary::size_text(free),
        t!("Start anyway?")
    );
    let mut go = Some(go);
    let mut rx = None;
    let _ = w.update(cx, |_, window, cx| rx = Some(crate::prompt::ask(t!("Not enough free space"), msg, window, cx)));
    match (rx, go.take()) {
        (Some(rx), Some(go)) => cx
            .spawn(async move |cx| {
                let yes = rx.await.unwrap_or(false);
                cx.update(|cx| go(yes, cx));
            })
            .detach(),
        (None, Some(go)) => go(true, cx),
        _ => {}
    }
}
