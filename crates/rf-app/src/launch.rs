//! Starting programs, files, links and settings pages through the system: always on a thread of its own, never on the window's.
//!
//! WHY: while Windows starts something it handles the calling thread's messages. On the window's thread that ran leaf's own waiting
//! work in the middle of a click, which ends the app ("RefCell already borrowed", crash of 2026-12-22 from the "Default apps" button).
//! What could not be started is said to the user; it used to be a line in the log, and a double click that did nothing.

use std::path::PathBuf;

use gpui_kit::App;

use crate::t;

/// Runs `start` on its own thread; `what` names the thing in the message when it fails.
pub fn run(what: String, cx: &mut App, start: impl FnOnce() -> anyhow::Result<()> + Send + 'static) {
    let (tx, rx) = futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(start());
    });
    cx.spawn(async move |cx| {
        if let Ok(Err(e)) = rx.await {
            log::warn!("open {what}: {e:#}");
            if !declined(&e) {
                cx.update(|cx| crate::hosts_ui::notice_anywhere(t!("Could not be opened"), format!("{what}\n\n{e:#}"), cx));
            }
        }
    })
    .detach();
}

/// Opens a file, a folder, a link or a `ms-settings:` page with what the system has for it.
pub fn open(target: impl Into<PathBuf>, cx: &mut App) {
    let target = target.into();
    run(target.display().to_string(), cx, move || leaf_sys::shell::open(&target));
}

/// The user said no themselves (the permission prompt, the "Open with" choice): nothing to tell them.
pub fn declined(e: &anyhow::Error) -> bool {
    #[cfg(windows)]
    {
        leaf_sys::shell::declined(e)
    }
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

#[cfg(test)]
mod tests {
    /// The calls that start something are made on a thread (`spawn`, `sta::run`, `launch`), nowhere straight from a click.
    #[test]
    fn nothing_is_started_on_the_windows_thread() {
        fn walk(d: &std::path::Path, bad: &mut Vec<String>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, bad);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    let lines: Vec<&str> = text.lines().collect();
                    for (i, l) in lines.iter().enumerate() {
                        let calls = ["shell::open(", "shell::open_with(", "shell::open_all_with(", "openrules::open(", "default_fm::open_in_explorer("];
                        if l.trim_start().starts_with("//") || !calls.iter().any(|c| l.contains(&format!("leaf_sys::{c}"))) {
                            continue;
                        }
                        let near = lines[i.saturating_sub(12)..=i].join("\n");
                        if !["spawn(", "sta::run(", "launch::run(", "launch(", "run(target"].iter().any(|w| near.contains(w)) {
                            bad.push(format!("{}:{}", p.file_name().unwrap().to_string_lossy(), i + 1));
                        }
                    }
                }
            }
        }
        let mut bad = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut bad);
        // (before any window exists; jobs of the Status Center, which have their own thread)
        bad.retain(|b| !["lib.rs", "remote.rs", "archive_view.rs"].iter().any(|f| b.starts_with(f)));
        assert!(bad.is_empty(), "{bad:?}");
    }
}
