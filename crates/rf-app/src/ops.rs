//! File operations, clipboard, inline rename and the native context menu for a FolderView.
//! Everything that can block runs on worker threads or the shell STA thread.

use crate::t;
use std::path::PathBuf;

use futures::channel::oneshot;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::*;
use leaf_sys::ctxmenu::MenuOutcome;
use leaf_sys::fileops::{self, Transfer};

use crate::folder_view::FolderView;
use rf_core::copy_path::CopyPathKind;
use leaf_sys::ctxmenu::ExtraItem;

const MENU_NEW_TAB: u32 = 1;
const MENU_PIN: u32 = 2;
const MENU_COPY_PATH: u32 = 3;
const MENU_TERMINAL: u32 = 4;
const MENU_NEW_FOLDER: u32 = 5;
const MENU_NEW_TEXT: u32 = 6;
const MENU_PASTE: u32 = 7;
const MENU_TAG_BASE: u32 = 100;
const MENU_EXTRACT_HERE: u32 = 10;
const MENU_EXTRACT_TO: u32 = 11;
const MENU_ZIP: u32 = 12;
const MENU_7Z: u32 = 13;
const MENU_TAGS: u32 = 14;
const MENU_OPEN_LOCATION: u32 = 15;
const MENU_BULK_RENAME: u32 = 16;
const MENU_SHELF: u32 = 17;
const MENU_OTHER_OPEN: u32 = 18;
const MENU_OTHER_COPY: u32 = 19;
const MENU_OTHER_MOVE: u32 = 20;
const MENU_EXTRACT_SMART: u32 = 21;
const MENU_EXTRACT_PICK: u32 = 22;

/// "photos.tar.gz" → "photos" (pure string work; the unique folder is chosen at extract time).
pub(crate) fn archive_stem(p: &std::path::Path) -> String {
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lower = name.to_lowercase();
    for suf in [".tar.gz", ".tar.zst", ".tar.xz", ".tar.bz2", ".tgz", ".tzst", ".txz", ".tbz2", ".tbz", ".zip", ".7z", ".rar", ".iso", ".tar", ".gz", ".xz", ".zst", ".bz2"] {
        if lower.ends_with(suf) && name.len() > suf.len() && name.is_char_boundary(name.len() - suf.len()) {
            return name[..name.len() - suf.len()].to_string();
        }
    }
    name
}

/// What "Flatten folder" did, for undo / redo: every file's (old, new) path and the folders it
/// removed.
#[derive(Debug, Clone, Default)]
pub struct Flattened {
    pub moves: Vec<(PathBuf, PathBuf)>,
    pub removed: Vec<PathBuf>,
}

/// Worker of "Flatten folder". `rec` gets every step that happened, also when it fails or is
/// cancelled half way, so even that can be undone.
fn flatten(dir: &std::path::Path, t: &fileops::Tracker, rec: &mut Flattened) -> anyhow::Result<bool> {
    use std::sync::atomic::Ordering;
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)?.flatten() {
            let p = e.path();
            let ft = e.file_type()?;
            if ft.is_dir() && !ft.is_symlink() {
                stack.push(p.clone());
                dirs.push(p);
            } else if d != dir {
                files.push(p);
            }
        }
    }
    let total = files.len() as u32;
    for (i, f) in files.iter().enumerate() {
        if t.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let name = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
        (t.on_progress)(total, i as u32, Some(name.clone()));
        let mut dest = dir.join(&name);
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (name[..i].to_string(), name[i..].to_string()),
            _ => (name.clone(), String::new()),
        };
        let mut n = 2;
        // (a link to nothing holds its name too)
        while dest.symlink_metadata().is_ok() {
            dest = dir.join(format!("{stem} ({n}){ext}"));
            n += 1;
        }
        leaf_sys::fileops::rename_no_replace(f, &dest)?;
        rec.moves.push((f.clone(), dest));
    }
    // deepest first: a folder is empty once its children are gone
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        if std::fs::remove_dir(&d).is_ok() {
            rec.removed.push(d);
        }
    }
    (t.on_progress)(total, total, None);
    Ok(true)
}

/// Undo of a flatten: the folders come back, every file goes back to where it was. A file
/// that is gone, or whose old place is taken by a new one, is left alone (and reported). `done` gets the (old, new) pairs that
/// were really renamed.
pub(crate) fn unflatten(rec: &Flattened, done: &mut Vec<(PathBuf, PathBuf)>) -> anyhow::Result<bool> {
    // shallowest first (create_dir_all would manage anyway; this keeps it obvious)
    let mut dirs = rec.removed.clone();
    dirs.sort_by_key(|d| d.components().count());
    for d in &dirs {
        std::fs::create_dir_all(d)?;
    }
    let mut failed = 0usize;
    for (old, new) in rec.moves.iter().rev() {
        if old.exists() || !new.exists() {
            failed += 1;
            continue;
        }
        if let Some(parent) = old.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if leaf_sys::fileops::rename_no_replace(new, old).is_err() {
            failed += 1;
        } else {
            done.push((old.clone(), new.clone()));
        }
    }
    anyhow::ensure!(failed == 0, "{failed} {}", t!("files could not be moved back"));
    Ok(true)
}

/// Redo of a flatten: the same moves again, then the same folders removed (if still empty).
pub(crate) fn reflatten(rec: &Flattened, done: &mut Vec<(PathBuf, PathBuf)>) -> anyhow::Result<bool> {
    let mut failed = 0usize;
    for (old, new) in &rec.moves {
        if new.exists() || !old.exists() || leaf_sys::fileops::rename_no_replace(old, new).is_err() {
            failed += 1;
        } else {
            done.push((old.clone(), new.clone()));
        }
    }
    let mut dirs = rec.removed.clone();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = std::fs::remove_dir(&d);
    }
    anyhow::ensure!(failed == 0, "{failed} {}", t!("files could not be moved"));
    Ok(true)
}

/// What "Copy path" puts on the clipboard: the selected items' paths, one per line, or the folder's when nothing is selected.
/// `None` when there is neither (Home, the Trash): the clipboard is then left alone.
fn path_text(mut selected: Vec<String>, folder: Option<String>, quoted: bool) -> Option<String> {
    if selected.is_empty() {
        selected.extend(folder);
    }
    if quoted {
        selected.iter_mut().for_each(|s| *s = format!("\"{s}\""));
    }
    (!selected.is_empty()).then(|| selected.join("\r\n"))
}

/// What a rename that failed says, in the list and in the sidebar.
pub(crate) fn rename_failure_text(from: &std::path::Path, to: &str, why: &str) -> String {
    format!(
        "\"{}\" {} \"{to}\".\n\n{why}",
        rf_core::history::display_name(from),
        crate::t!("could not be renamed to")
    )
}

/// The paths grouped by the folder each lies in (a drive's root has none and is left out).
fn by_parent(paths: Vec<PathBuf>) -> std::collections::BTreeMap<PathBuf, Vec<PathBuf>> {
    let mut groups: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
    for p in paths {
        if let Some(dir) = p.parent().map(std::path::Path::to_path_buf) {
            groups.entry(dir).or_default().push(p);
        }
    }
    groups
}

/// The clipboard's files into `dest`. After a cut that moved them all the clipboard is emptied, as Explorer does: its paths lead
/// nowhere now, and pasting them again failed with "not found". `seq` is the clipboard's number when the files were read.
fn paste_files(cx: &mut App, kind: Transfer, paths: Vec<PathBuf>, dest: PathBuf, seq: u32, after: impl FnOnce(Vec<PathBuf>, &mut App) + 'static) {
    let cut = (kind == Transfer::Move).then(|| paths.clone());
    crate::status_center::transfer_ended(cx, kind, paths, dest, move |ok, arrived, cx| {
        // only after a paste that succeeded: after a failed one the cut is still wanted
        if let Some(cut) = cut.filter(|_| ok) {
            leaf_sys::sta::run(move |owner| {
                let left = !all_gone(&cut);
                let held = leaf_sys::clipboard::get_files(owner).ok().flatten();
                if cut_is_spent(&cut, left, seq, leaf_sys::clipboard::sequence(), held.as_ref()) {
                    if let Err(e) = leaf_sys::clipboard::clear(owner) {
                        log::warn!("clipboard: {e:#}");
                    }
                }
            });
        }
        after(arrived, cx);
    });
}

/// Whether every one of `paths` is known to be gone: an error other than "not found" (a share that does not answer) does not
/// say so.
fn all_gone(paths: &[PathBuf]) -> bool {
    // (verbatim: "a." must not be judged by "a" beside it)
    paths.iter().all(|p| std::fs::symlink_metadata(fileops::verbatim(p)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound))
}

/// Whether the clipboard is to be emptied after pasting the cut files `cut`: none is left where it was, and the clipboard still
/// holds that very cut (on Linux another program's copy shows in what it holds, not in the number).
fn cut_is_spent(cut: &[PathBuf], any_left: bool, then: u32, now: u32, held: Option<&(Vec<PathBuf>, Transfer)>) -> bool {
    !any_left && then == now && matches!(held, Some((paths, Transfer::Move)) if paths == cut)
}

fn bg(name: &'static str, f: impl FnOnce() -> anyhow::Result<bool> + Send + 'static) {
    std::thread::Builder::new()
        .name(format!("rf-op-{name}"))
        .spawn(move || {
            if let Err(e) = f() {
                log::warn!("{name}: {e:#}");
            }
        })
        .ok();
}

/// Whether renaming a file from `old` to `new` changes its extension: what "Warn when the extension changes" asks about.
pub(crate) fn extension_changes(old: &str, new: &str) -> bool {
    let ext = |n: &str| std::path::Path::new(n).extension().map(|e| e.to_string_lossy().to_lowercase());
    ext(old).is_some() && ext(old) != ext(new)
}

/// The question itself. (A dialog of our own, in the window: it was a Windows message box, which opened behind the window,
/// issue 30.)
pub(crate) fn ask_extension(window: &mut Window, cx: &mut App) -> oneshot::Receiver<bool> {
    let msg = crate::t!("If you change a file name extension, the file might become unusable. Are you sure you want to change it?").to_string();
    crate::prompt::ask(crate::t!("File name extension"), msg, window, cx)
}

impl FolderView {
    pub fn current_dir(&self) -> Option<PathBuf> {
        if let rf_core::Location::Library { file, .. } = self.location() {
            // new items / paste go to the library's default save folder
            return self.library_save_dir(file);
        }
        self.location().path().map(|p| p.to_path_buf())
    }

    /// Default save folder of a library (resolved in the background by `Places`).
    fn library_save_dir(&self, file: &std::path::Path) -> Option<PathBuf> {
        self.library_save.as_ref().filter(|(f, _)| f == file).map(|(_, d)| d.clone())
    }

    /// A shell folder (a phone…) is read-only here: says so and returns true.
    pub(crate) fn shell_read_only(&self, cx: &mut Context<Self>) -> bool {
        let shell = matches!(self.location(), rf_core::Location::Shell { .. });
        if shell {
            crate::shell_view::read_only_notice(cx);
        }
        shell
    }

    pub fn copy_to_clipboard(&mut self, kind: Transfer, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.location(), rf_core::Location::Shell { .. }) {
            // items of a phone: copied out with the shell's engine; cut becomes copy
            crate::cut_marks::clear();
            cx.refresh_windows();
            crate::shell_view::copy_items(cx, self.selection_shell());
            return;
        }
        if self.on_server() {
            // items on a server: Paste in a local folder downloads them (a cut becomes a copy there); Paste in a folder on the
            // same server moves what was cut
            let cut = kind == Transfer::Move && self.remote_items_writable();
            let items = if cut { self.selection_remote_all() } else { self.selection_remote() };
            if cut && items.iter().any(|(v, _)| leaf_remote::moves::whole_share(v)) {
                crate::remote::refuse_share(cx);
                return;
            }
            crate::remote::copy_to_clipboard(items, cut, cx);
            return;
        }
        let paths = self.selection_paths();
        if paths.is_empty() {
            return;
        }
        let in_archive = self.current_dir().is_some_and(|d| crate::archive_view::is_browsable_path(&d));
        if in_archive {
            // items inside an archive: extract them (Status Center), then the copies go on
            // the clipboard; cut becomes copy
            if kind == Transfer::Move {
                crate::prompt::notice(t!("Cut"), t!("Items cannot be cut out of an archive. They are copied: the originals stay in the archive.").to_string(), window, cx);
            }
            crate::cut_marks::clear();
            cx.refresh_windows();
            crate::archive_view::copy_items(cx, paths);
            return;
        }
        // the lists grey what is cut until it is pasted (a copy ends a cut, as in Explorer)
        crate::cut_marks::set(if kind == Transfer::Move { &paths } else { &[] });
        cx.refresh_windows();
        // Linux: GPUI's clipboard offers text only, so the paths go there as text, one per line; `leaf_sys::clipboard::set_files`
        // then offers the files as `text/uri-list` through wl-copy / xclip when installed (that offer replaces the text one)
        #[cfg(not(windows))]
        cx.write_to_clipboard(ClipboardItem::new_string(paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("
")));
        // OpenClipboard can wait on other apps: never on the UI thread.
        let (tx, rx) = oneshot::channel();
        leaf_sys::sta::run(move |owner| {
            let _ = tx.send(leaf_sys::clipboard::set_files(owner, &paths, kind));
        });
        cx.spawn(async move |_, cx| {
            if let Ok(Err(e)) = rx.await {
                log::warn!("clipboard: {e:#}");
                // (a paste would now bring what was copied before: that is said, and nothing stays grey)
                cx.update(|cx| {
                    crate::cut_marks::clear();
                    cx.refresh_windows();
                    let text = t!("Another program is using the clipboard. Nothing was copied or cut; please try again.");
                    crate::hosts_ui::notice_anywhere(t!("Clipboard"), text.to_string(), cx);
                });
            }
        })
        .detach();
    }

    /// Ctrl+Shift+C: plain paths, one per line (Ctrl+Alt+C: with quotes, see `copy_path_with`).
    pub fn copy_path(&mut self, cx: &mut Context<Self>) {
        self.copy_path_with(false, cx)
    }

    pub fn copy_path_with(&mut self, quoted: bool, cx: &mut Context<Self>) {
        // a server's items have an address, not a path
        let (selected, folder) = match self.location() {
            rf_core::Location::Remote(dir) | rf_core::Location::RemoteSearch { root: dir, .. } => (self.selection_remote_all().iter().map(|(v, _)| v.to_string()).collect(), Some(dir.to_string())),
            _ => (self.selection_paths().iter().map(|p| p.display().to_string()).collect(), self.current_dir().map(|d| d.to_string_lossy().into_owned())),
        };
        // (nothing to copy: the clipboard keeps what it holds)
        if let Some(text) = path_text(selected, folder, quoted) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// "Copy as context": the selected files and folders (this folder when nothing is selected) as one text block, after a dialog.
    pub fn copy_as_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut roots = self.selection_paths();
        if roots.is_empty() {
            roots.extend(self.current_dir());
        }
        let Some(base) = roots.first().and_then(|p| p.parent().map(std::path::Path::to_path_buf).or_else(|| Some(p.clone()))) else { return };
        crate::context_copy::start(base, roots, window, cx);
    }

    /// "Copy path as": one variant of the selected items' paths (the folder's when nothing is selected), one per line.
    pub fn copy_path_as(&mut self, kind: CopyPathKind, cx: &mut Context<Self>) {
        let mut paths = self.selection_paths();
        if paths.is_empty() {
            paths.extend(self.current_dir());
        }
        if paths.is_empty() {
            return;
        }
        let items: Vec<(String, Option<String>)> = paths
            .iter()
            .map(|p| {
                let root = if matches!(kind, CopyPathKind::Relative | CopyPathKind::At) { rf_core::copy_path::repo_root(p) } else { None };
                (p.display().to_string(), root.map(|r| r.display().to_string()))
            })
            .collect();
        if let Some(text) = rf_core::copy_path::format_all(kind, &items, "
") {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// Files' "Rotate left / right" on the selected images (JPEG: orientation tag only, others
    /// rotated losslessly through WIC). The list reloads; new thumbnails follow the new mtime.
    pub fn rotate_selection(&mut self, clockwise: bool, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .selection_paths()
            .into_iter()
            .filter(|p| leaf_sys::rotate::can_rotate(p) && crate::archive_view::split(p).is_none())
            .collect();
        if paths.is_empty() {
            return;
        }
        let task = cx.background_spawn(async move {
            let mut errors = Vec::new();
            for p in &paths {
                match leaf_sys::rotate::rotate(p, clockwise) {
                    Ok(_) => crate::image_cache::picture_turned(p),
                    Err(e) => errors.push(format!("{}: {e:#}", p.file_name().unwrap_or_default().to_string_lossy())),
                }
            }
            // (no undo record of its own: Ctrl+Z must not reach past it to something older)
            if errors.len() < paths.len() {
                crate::undo::more::push_final(t!("Rotate"));
            }
            errors
        });
        cx.spawn_in(window, async move |this, cx| {
            let errors = task.await;
            let _ = this.update_in(cx, |v, window, cx| {
                v.soft_reload(cx);
                // (a listing that looks the same draws nothing by itself: the list and the preview watch the pictures)
                v.images.update(cx, |_, cx| cx.notify());
                cx.notify();
                if !errors.is_empty() {
                    log::warn!("rotate: {}", errors.join("; "));
                    crate::prompt::show(
                        t!("Couldn't rotate"),
                        Some(errors.join("
")),
                        None,
                        vec![crate::prompt::Button::new(t!("OK"), crate::prompt::Kind::Primary, |_, _, _| Ok(()))],
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.location(), rf_core::Location::Shell { parsing, .. } if crate::shell_view::on_device(parsing)) {
            self.paste_to_device(cx);
            return;
        }
        if self.shell_read_only(cx) {
            return;
        }
        if let Some(dir) = self.remote_writable_dir() {
            self.paste_remote(dir, cx);
            return;
        }
        let Some(dir) = self.current_dir() else { return };
        self.paste_to(dir, window, cx);
    }

    /// Ctrl+Shift+V: paste into the selected folder (falls back to the current one).
    pub fn paste_into_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shell_read_only(cx) {
            return;
        }
        if let Some(dir) = self.remote_writable_dir() {
            let into = if self.selected_is_single_dir() { self.selection_remote().into_iter().next().map(|(v, _)| v) } else { None };
            self.paste_remote(into.unwrap_or(dir), cx);
            return;
        }
        let target = if self.selected_is_single_dir() { self.selection_paths().into_iter().next() } else { None };
        match target.or_else(|| self.current_dir()) {
            Some(dir) => self.paste_to(dir, window, cx),
            None => {}
        }
    }

    /// Creates shortcuts (.lnk) to the clipboard items in the current folder.
    pub fn paste_shortcuts(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.shell_read_only(cx) {
            return;
        }
        let Some(dir) = self.current_dir() else { return };
        if crate::remote::is_address_path(&dir) {
            return;
        }
        let (tx, rx) = oneshot::channel();
        leaf_sys::sta::run(move |owner| {
            let _ = tx.send(leaf_sys::clipboard::get_files(owner).map_err(|e| log::warn!("paste: {e:#}")).ok().flatten());
        });
        cx.spawn(async move |this, cx| {
            let Ok(Some((paths, _))) = rx.await else { return };
            let work = cx.background_spawn(async move {
                let mut made = Vec::new();
                let mut failed = Vec::new();
                for p in paths {
                    let link = shortcut_path(&dir, &p);
                    match leaf_sys::shortcut::create(&link, &p) {
                        Ok(()) => made.push(link),
                        Err(e) => failed.push(format!("{}: {e:#}", link.display())),
                    }
                }
                if !made.is_empty() {
                    crate::undo::more::push_made(t!("Paste shortcut"), made.clone());
                }
                (dir, made, failed)
            });
            let (dir, made, failed) = work.await;
            cx.update(|cx| shortcuts_failed(&failed, cx));
            // the new shortcuts are selected, as pasted files are; the list keeps its place
            if let Ok(after) = this.update(cx, |v, cx| v.select_arrived(dir, cx)) {
                cx.update(|cx| after(made, cx));
            }
        })
        .detach();
    }

    /// Paste in a folder on a server: items copied on a server are copied there (what was cut on the same server is moved);
    /// files of this PC on the clipboard are uploaded.
    fn paste_remote(&mut self, dir: rf_core::vpath::VPath, cx: &mut Context<Self>) {
        let after = crate::remote::refresh_when_done(cx.entity().downgrade());
        if let Some((items, cut)) = crate::remote::clipboard_items_cut(cx) {
            // a cut is pasted once: after a move that failed or was cancelled, nothing is left that would move again
            if cut {
                crate::remote::clear_clipboard(cx);
            }
            crate::remote::transfer(cx, items, dir, cut, Some(after));
            return;
        }
        let (tx, rx) = oneshot::channel();
        leaf_sys::sta::run(move |owner| {
            let _ = tx.send(leaf_sys::clipboard::get_files(owner).map_err(|e| log::warn!("paste: {e:#}")).ok().flatten());
        });
        cx.spawn(async move |_, cx| {
            let Some((paths, kind)) = rx.await.ok().flatten() else {
                // text, a picture or nothing: say why nothing arrives
                let why = t!("The clipboard holds no files. Copy files or folders first; text or a picture can be pasted on this computer and uploaded.").to_string();
                cx.update(|cx| crate::status_center::start(cx, t!("Nothing to paste").to_string(), move |_| Err(anyhow::anyhow!(why))));
                return;
            };
            if kind != Transfer::Move {
                cx.update(|cx| crate::remote::upload(cx, paths, dir, Some(after)));
                return;
            }
            // a cut is pasted once: the clipboard holds a copy from here on, whatever comes of the move
            let held = paths.clone();
            leaf_sys::sta::run(move |owner| {
                if let Err(e) = leaf_sys::clipboard::set_files(owner, &held, Transfer::Copy) {
                    log::warn!("clipboard: {e:#}");
                }
            });
            cx.update(|cx| {
                crate::cut_marks::clear();
                cx.refresh_windows();
                crate::remote::upload_move(cx, paths, dir, Some(after));
            });
        })
        .detach();
    }

    pub(crate) fn paste_to(&mut self, dir: PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        // items copied in a folder on a server (and nothing copied since): downloaded here
        if let Some((items, cut)) = crate::remote::clipboard_items_cut(cx) {
            if !crate::remote::is_address_path(&dir) && crate::archive_view::split(&dir).is_none() {
                if cut {
                    crate::remote::clear_clipboard(cx);
                    crate::remote::transfer(cx, items, leaf_vfs::LocalFs::address(&dir), true, None);
                } else {
                    let after = self.select_arrived(dir.clone(), cx);
                    crate::remote::download(cx, items, dir, Some(after));
                }
            }
            return;
        }
        // what was cut is on its way: no longer greyed
        if crate::cut_marks::any() {
            crate::cut_marks::clear();
            cx.refresh_windows();
        }
        // GetClipboardData can block on a slow source app (delayed rendering).
        let (tx, rx) = oneshot::channel();
        leaf_sys::sta::run(move |owner| {
            // (which clipboard this was, to tell later whether it still is the one that was pasted)
            let seq = leaf_sys::clipboard::sequence();
            let _ = tx.send((leaf_sys::clipboard::get_files(owner).map_err(|e| log::warn!("paste: {e:#}")).ok().flatten(), seq));
        });
        // (paste onto a server goes through `paste_remote`; an address kept as a path is no folder to paste in)
        if crate::remote::is_address_path(&dir) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let (clip, seq) = rx.await.unwrap_or_default();
            // No files with paths: files that live only in the program that copied them (a remote desktop session, a tool that
            // carries the clipboard between PCs) are pasted from that program's own data (`leaf_sys::vfiles`).
            if clip.is_none() && !leaf_sys::vfiles::clipboard_has() {
                let _ = cx.update(|cx| {
                    let item = cx.read_from_clipboard();
                    let text = item.as_ref().and_then(|c| c.text());
                    // text or a picture: a file of it here, with the rename box on it (issue 151)
                    let image = item.as_ref().and_then(|c| {
                        c.entries().iter().find_map(|e| match e {
                            ClipboardEntry::Image(i) => Some(i.clone()),
                            _ => None,
                        })
                    });
                    let made = match (text.filter(|t| !t.trim().is_empty()), image) {
                        (Some(t), _) => Some(Pasted::Text(t)),
                        (None, Some(i)) => Some(Pasted::Image(i)),
                        _ => None,
                    };
                    if let Some(made) = made {
                        paste_as_file(made, dir.clone(), this.clone(), cx);
                    }
                });
                return;
            }
            let _ = cx.update(|cx| {
                let here = dir.clone();
                let select = move |arrived: Vec<PathBuf>, cx: &mut App| {
                    // select what arrived, if this view still shows that folder
                    let names: Vec<String> = arrived.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
                    let _ = this.update(cx, |v, cx| {
                        if v.current_dir().as_deref() == Some(here.as_path()) {
                            v.select_when_listed(names, cx);
                        }
                    });
                };
                match clip {
                    Some((paths, kind)) => paste_files(cx, kind, paths, dir, seq, select),
                    None => crate::status_center::paste_virtual(cx, dir, select),
                }
            });
        })
        .detach();
    }

    /// Copies of the selected items beside them ("x - Kopya", as a paste into the same folder names them); the copy of a single item
    /// gets the rename box at once (issue 161).
    pub fn duplicate_selected(&mut self, cx: &mut Context<Self>) {
        if self.shell_read_only(cx) {
            return;
        }
        if self.on_server() {
            if self.remote_items_writable() {
                let (items, view) = (self.selection_remote(), cx.entity().downgrade());
                crate::remote::duplicate(cx, items, view);
            }
            return;
        }
        let paths = self.selection_paths();
        let single = paths.len() == 1;
        // beside each original: in search results, a tag or a library the selected items lie in many folders, and the folder
        // the view stands for (the search's root, the library's save folder) is not theirs
        for (dir, paths) in by_parent(paths) {
            if crate::remote::is_address_path(&dir) || crate::archive_view::split(&dir).is_some() {
                continue;
            }
            let this = cx.entity().downgrade();
            let here = dir.clone();
            crate::status_center::transfer_then(cx, Transfer::Copy, paths, dir, move |arrived, cx| {
                let mut names: Vec<String> = arrived.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
                let _ = this.update(cx, |v, cx| {
                    // (search results, tags and libraries are not read again: the copies get their rows)
                    v.rows_added(&arrived, cx);
                    if !matches!(v.location(), rf_core::Location::Path(p) if *p == here) {
                        return;
                    }
                    if single && names.len() == 1 {
                        v.expect_new_item(names.pop(), cx);
                    } else {
                        v.select_when_listed(names, cx);
                    }
                });
            });
        }
    }

    /// The folder on disk that "Copy / Move to other pane" puts files in when this view is the other pane: the folder shown, or a
    /// library's save folder, as paste uses. A folder on a server is `remote_writable_dir`.
    pub(crate) fn pane_target(&self) -> Option<PathBuf> {
        match self.location() {
            rf_core::Location::Path(p) if !crate::remote::is_address_path(p) && leaf_sys::network::server_root(p).is_none() => Some(p.clone()),
            rf_core::Location::Library { .. } => self.current_dir(),
            _ => None,
        }
    }

    /// The selection into the other pane of a split tab (issue 152); nothing in a tab that is not split. What cannot be sent is said
    /// by the workspace.
    pub fn to_other_pane(&mut self, kind: Transfer, cx: &mut Context<Self>) {
        if !self.dual || self.renaming.is_some() {
            return;
        }
        if self.on_server() {
            // from a server: copied down or across; moved only within the same server (the workspace checks)
            let mv = kind == Transfer::Move && self.remote_items_writable();
            let items = if mv { self.selection_remote_all() } else { self.selection_remote() };
            if !items.is_empty() && (kind == Transfer::Copy || mv) {
                cx.emit(crate::folder_view::FolderEvent::DownloadToOtherPane(items, mv));
            }
            return;
        }
        let paths = self.selection_paths();
        if !paths.is_empty() {
            cx.emit(crate::folder_view::FolderEvent::ToOtherPane(kind, paths));
        }
    }

    /// Deletes the selection, asking first per Settings → "Confirm before deleting".
    pub fn delete_selected(&mut self, permanent: bool, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.location(), rf_core::Location::Shell { parsing, .. } if crate::shell_view::on_device(parsing)) {
            self.delete_on_device(window, cx);
            return;
        }
        if self.shell_read_only(cx) {
            return;
        }
        if self.remote_items_writable() {
            // on a server: into leaf's trash there (Shift+Delete: permanent), asked first as leaf asks
            crate::remote::delete(self.selection_remote_all(), permanent, cx.entity().downgrade(), window, cx);
            return;
        }
        let paths = self.selection_paths();
        self.delete_paths(paths, permanent, window, cx);
    }

    /// Deletes `paths` the way the selection is deleted (the same question first, the same Status Center work). The sidebar's
    /// folder menu uses it for the folder it was opened on (issue 53).
    pub fn delete_paths(&mut self, paths: Vec<PathBuf>, permanent: bool, window: &mut Window, cx: &mut Context<Self>) {
        use crate::settings::DeletePref;
        if paths.is_empty() {
            return;
        }
        // inside an archive: remove the entries from it (always asks: there is no recycle bin).
        // An archive file itself splits as its own root (an empty inner path): that is a plain
        // file to delete (#11: deleting a .zip asked to delete "" from inside it and failed)
        let inside = |p: &PathBuf| crate::archive_view::split_inside(p);
        if let Some((archive, _)) = inside(&paths[0]) {
            if crate::archive_view::refuse_read_only(cx, &archive) {
                return;
            }
            let inners: Vec<String> = paths
                .iter()
                .filter_map(|p| inside(p).filter(|(a, _)| *a == archive))
                .map(|(_, i)| i.to_string_lossy().replace('\\', "/"))
                .collect();
            let what = if inners.len() == 1 { format!("\"{}\"", inners[0].rsplit('/').next().unwrap_or_default()) } else { crate::i18n::items(inners.len()) };
            crate::prompt::show(
                t!("Delete from the archive?"),
                Some(format!("{what} {}", t!("will be permanently deleted from the archive."))),
                None,
                vec![
                    crate::prompt::Button::new(t!("Delete"), crate::prompt::Kind::Danger, move |_, _, cx| {
                        crate::archive_view::delete_inside(cx, archive.clone(), inners.clone());
                        Ok(())
                    }),
                    crate::prompt::Button::cancel(),
                ],
                window,
                cx,
            );
            return;
        }
        let ask = match cx.global::<crate::settings::Settings>().confirm_delete {
            DeletePref::Always => true,
            DeletePref::PermanentOnly => permanent,
            DeletePref::Never => false,
        };
        if !ask {
            self.start_delete(paths, permanent, cx);
            return;
        }
        let view = cx.entity().downgrade();
        let what = if paths.len() == 1 {
            format!("\"{}\"", rf_core::history::display_name(&paths[0]))
        } else {
            crate::i18n::items(paths.len())
        };
        let (title, msg) = if permanent {
            (t!("Delete permanently?"), format!("{what} {}", t!("will be deleted and can't be recovered.")))
        } else {
            (t!("Move to the Trash?"), format!("{what} {}", t!("will be moved to the Trash.")))
        };
        crate::prompt::show(
            title,
            Some(msg),
            None,
            vec![
                crate::prompt::Button::new(t!("Delete"), if permanent { crate::prompt::Kind::Danger } else { crate::prompt::Kind::Primary }, move |_, _, cx| {
                    // (the tab may be gone by now: the delete still happens)
                    if view.update(cx, |v, cx| v.start_delete(paths.clone(), permanent, cx)).is_err() {
                        crate::status_center::delete(cx, paths.clone(), permanent);
                    }
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
    }

    pub fn create_new(&mut self, folder: bool, cx: &mut Context<Self>) {
        if folder && matches!(self.location(), rf_core::Location::Shell { parsing, .. } if crate::shell_view::on_device(parsing)) {
            self.new_folder_on_device(cx);
            return;
        }
        if self.shell_read_only(cx) {
            return;
        }
        if let Some(dir) = self.remote_writable_dir() {
            // made at once under a free name, then named in the list, as locally
            let work = cx.background_spawn(async move { crate::remote::make_new(&dir, folder) });
            cx.spawn(async move |this, cx| match work.await {
                Ok(name) => {
                    let _ = this.update(cx, |v, cx| v.expect_new_item(Some(name), cx));
                }
                Err(e) => {
                    let title = if folder { t!("New folder") } else { t!("New text document") };
                    let _ = cx.update(|cx| crate::status_center::start(cx, title.to_string(), move |_| Err(anyhow::anyhow!(e))));
                }
            })
            .detach();
            return;
        }
        let Some(dir) = self.current_dir() else { return };
        // inside an archive: a folder entry, or an empty text file added to it
        if let Some((archive, inner)) = crate::archive_view::split(&dir) {
            if crate::archive_view::refuse_read_only(cx, &archive) {
                return;
            }
            let taken: Vec<String> = self.entries.iter().map(|e| e.name.to_string()).collect();
            let inner = inner.to_string_lossy().replace('\\', "/").trim_matches('/').to_string();
            if folder {
                let name = crate::archive_view::unique_name(t!("New folder"), "", &taken);
                crate::archive_view::mkdir_inside(cx, archive, inner, name);
            } else {
                let name = crate::archive_view::unique_name(t!("New text document"), ".txt", &taken);
                if let Ok(scratch) = crate::archive_view::Scratch::new() {
                    let file = scratch.0.join(&name);
                    if std::fs::write(&file, b"").is_ok() {
                        crate::archive_view::add_made(cx, archive, std::path::PathBuf::from(inner), file, scratch);
                    }
                }
            }
            return;
        }
        let name = if folder { t!("New folder") } else { t!("New text document") }.to_string();
        let (retry_dir, retry_name) = (dir.clone(), name.clone());
        let task = cx.background_spawn(async move {
            if folder { fileops::new_folder(&dir, &name) } else { fileops::new_text_file(&dir, &name) }
        });
        let window = cx.active_window();
        cx.spawn(async move |this, cx| {
            match task.await {
                Ok(path) => {
                    crate::undo::push(crate::undo::UndoOp::Created { path: path.clone() });
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                    let _ = this.update(cx, |v, cx| {
                        // (search results and libraries are not read again: the new item gets its row)
                        v.rows_added(std::slice::from_ref(&path), cx);
                        v.expect_new_item(name, cx);
                    });
                }
                // a new folder refused with "access denied": offered again as administrator
                Err(e) if folder && crate::admin::denied(&e) => {
                    let what = format!("{}
{}", retry_dir.display(), t!("Access was denied."));
                    let view = this.clone();
                    if let Some(w) = window {
                        let _ = w.update(cx, |_, window, cx| {
                            crate::admin::offer(
                                t!("New folder").to_string(),
                                what,
                                move |cx| {
                                    let view = view.clone();
                                    crate::admin::retry_new_folder(cx, retry_dir.clone(), retry_name.clone(), move |p, cx| {
                                        let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
                                        let _ = view.update(cx, |v, cx| v.expect_new_item(name, cx));
                                    })
                                },
                                window,
                                cx,
                            )
                        });
                    }
                }
                Err(e) => {
                    log::warn!("new item: {e:#}");
                    let title = if folder { t!("New folder") } else { t!("New text document") };
                    let lead = if folder { t!("A new folder could not be made here.") } else { t!("A new text document could not be made here.") };
                    let what = format!("{lead}\n{}\n\n{}", retry_dir.display(), crate::shellless::op_failure_text(&e));
                    let _ = cx.update(|cx| crate::ask_window::front(cx, move |window, cx| crate::prompt::notice(title, what, window, cx)));
                }
            }
        })
        .detach();
    }

    /// "Create folder with selection": a new folder here, the selected items moved into it,
    /// then rename the folder inline.
    pub fn folder_with_selection(&mut self, items: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some(dir) = self.current_dir() else { return };
        if items.is_empty() {
            return;
        }
        let name = t!("New folder").to_string();
        let task = cx.background_spawn(async move { fileops::new_folder(&dir, &name) });
        cx.spawn(async move |this, cx| {
            match task.await {
                Ok(folder) => {
                    let name = folder.file_name().map(|n| n.to_string_lossy().into_owned());
                    let _ = this.update(cx, |v, cx| {
                        // one undo step with the move (and the folder alone if nothing gets into it)
                        crate::undo::push(crate::undo::UndoOp::Created { path: folder.clone() });
                        let made = folder.clone();
                        crate::status_center::transfer_then(cx, Transfer::Move, items, folder, move |_, _| crate::undo::more::gather(&made));
                        v.expect_new_item(name, cx);
                    });
                }
                Err(e) => {
                    log::warn!("new folder: {e:#}");
                    let _ = cx.update(|cx| crate::status_center::start(cx, t!("New folder").to_string(), move |_| Err(e)));
                }
            }
        })
        .detach();
    }

    /// "Flatten folder": every file in the subfolders of `dir` moves up into `dir` (unique
    /// names on collisions), then the emptied subfolders are removed. Asks first.
    pub fn flatten_folder(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let name = rf_core::history::display_name(&dir);
        crate::prompt::show(
            t!("Flatten folder?"),
            Some(format!("{} \"{name}\" {}", t!("All files in subfolders"), t!("will be moved into it, and the empty subfolders will be deleted."))),
            None,
            vec![
                crate::prompt::Button::new(t!("Flatten"), crate::prompt::Kind::Primary, move |_, _, cx| {
                    let dir = dir.clone();
                    let moved = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                    let moved_out = moved.clone();
                    crate::status_center::start_with(cx, format!("{} {name}", t!("Flattening:")), move |t| {
                        let mut rec = Flattened::default();
                        let r = flatten(&dir, &t, &mut rec);
                        *moved_out.lock().unwrap() = rec.moves.clone();
                        if !rec.moves.is_empty() || !rec.removed.is_empty() {
                            crate::undo::push(crate::undo::UndoOp::Flattened { dir: dir.clone(), rec });
                        }
                        r
                    }, Some(Box::new(move |_, cx| {
                        // (the files the flatten moved up take their tags along)
                        let pairs = std::mem::take(&mut *moved.lock().unwrap());
                        crate::tags::follow(cx, &pairs);
                    })));
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
    }

    pub fn begin_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shell_read_only(cx) {
            return;
        }
        let Some(ei) = self.cursor_entry() else { return };
        if self.remote_of(ei).is_some_and(|v| leaf_remote::moves::whole_share(&v)) {
            crate::remote::refuse_share(cx);
            return;
        }
        // (inside an archive that can only be read: said now, not after the new name was typed)
        let at = self.parent_of(ei).map(|d| d.join(&*self.entry(ei).name));
        if let Some((archive, _)) = at.as_deref().and_then(crate::archive_view::split_inside)
            && crate::archive_view::refuse_read_only(cx, &archive)
        {
            return;
        }
        let e = self.entry(ei);
        // Extensions hidden: edit only the name and keep the extension (as Explorer does)
        let name = match self.hidden_extension(ei, cx) {
            Some(_) => e.name[..e.stem_len()].to_string(),
            None => e.name.to_string(),
        };
        let sel_end = if e.is_dir() { name.len() } else { e.stem_len().min(name.len()) };
        self.open_name_box(ei, name, sel_end, window, cx);
    }

    /// The name box on the row of `ei`, holding `name` with its first `sel_end` bytes selected.
    fn open_name_box(&mut self, ei: u32, name: String, sel_end: usize, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::PressEnter { .. } => this.commit_rename(true, window, cx),
            InputEvent::Blur => this.commit_rename(false, window, cx),
            _ => {}
        });
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.set_selected_range(0..sel_end, cx);
        });
        self.set_renaming(Some((ei, input)), Some(sub));
        cx.notify();
    }

    /// The name asked for is taken: the box of `old` in `dir` comes back with what was typed, for one character to be changed
    /// instead of all of it again. Nothing when the list no longer shows that item or another box is open.
    fn reopen_name_box(&mut self, dir: &std::path::Path, old: &str, typed: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.renaming.is_some() {
            return;
        }
        let Some(ei) = (0..self.entries.len() as u32).find(|&i| *self.entry(i).name == *old && self.parent_of(i) == Some(dir)) else { return };
        // (the extension stays outside the selection)
        let end = std::path::Path::new(&typed).file_stem().map(|s| s.len()).filter(|_| !self.entry(ei).is_dir()).unwrap_or(typed.len());
        let end = if typed.is_char_boundary(end.min(typed.len())) { end.min(typed.len()) } else { typed.len() };
        self.open_name_box(ei, typed, end, window, cx);
    }

    pub fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_renaming(None, None);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn rename_on_server(&mut self, from: rf_core::vpath::VPath, new_name: String, cx: &mut Context<Self>) {
        // (never over something that has the name)
        if !self.is_search() {
            self.set_reselect(new_name.clone());
        }
        let view = cx.entity().downgrade();
        crate::remote::rename(cx, from, new_name, view);
        cx.notify();
    }

    /// The extension (with its dot) that the list hides for this entry, if any.
    fn hidden_extension(&self, ei: u32, cx: &App) -> Option<String> {
        let e = self.entry(ei);
        let hidden = !cx.global::<crate::settings::Settings>().show_extensions && !e.is_dir() && !e.ext.is_empty();
        hidden.then(|| e.name[e.stem_len()..].to_string())
    }

    /// `by_enter`: confirmed with the key, not by clicking elsewhere (only then does the box come back for a taken name).
    pub fn commit_rename(&mut self, by_enter: bool, window: &mut Window, cx: &mut Context<Self>) {
        // (the box lost the keyboard to a dialog, which gives it back: it stays as it is)
        if self.renaming.is_some() && crate::prompt::current(window, cx).is_some() {
            return;
        }
        let Some((ei, input)) = self.renaming.take() else { return };
        let typed = typed_name(&input.read(cx).value()).to_string();
        let as_typed = typed.clone();
        let new_name = match self.hidden_extension(ei, cx) {
            Some(ext) if !typed.is_empty() => format!("{typed}{ext}"),
            _ => typed,
        };
        let old = self.entry(ei).name.to_string();
        self.set_renaming(None, None);
        // the list has the keyboard again from here on: a dialog opened below gives it back to the list when it closes
        window.focus(&self.focus, cx);
        // (the mockup demo's folders are made up: nothing is renamed)
        if crate::mockup_demo::on() {
            return;
        }
        // said up front instead of an error after the fact
        let server = self.remote_of(ei);
        if let Some(why) = name_refused(&new_name, server.as_ref().map(|v| v.scheme()), cfg!(windows)) {
            let title = crate::t!("Rename").to_string();
            let msg = format!("{}\n\n{}", new_name, why);
            crate::prompt::notice(title, msg, window, cx);
            cx.notify();
            return;
        }
        // Inside an archive: rewrite the archive with the new name. An archive file ITSELF splits as its own root, with an empty
        // inner path, and is a plain file to rename (issue 36: "after zip something, I couldn't rename the .zip", with "not found"
        // in the Status Center: the .zip was asked to rename "" inside itself. The same mistake as issue 11's delete).
        if !new_name.is_empty() && new_name != old {
            let from_path = self.parent_of(ei).map(|d| d.join(&old));
            if let Some((archive, inner)) = from_path.as_deref().and_then(crate::archive_view::split_inside) {
                let inner = inner.to_string_lossy().replace('\\', "/");
                crate::archive_view::rename_inside(cx, archive, inner, new_name);
                cx.notify();
                return;
            }
        }
        if !new_name.is_empty() && new_name != old {
            if let Some(from) = self.remote_of(ei) {
                // on a server: renamed there, after the same question about the extension as here
                let warn = cx.global::<crate::settings::Settings>().warn_extension_change;
                if warn && !self.entry(ei).is_dir() && extension_changes(&old, &new_name) {
                    let answer = ask_extension(window, cx);
                    cx.spawn(async move |this, cx| {
                        if answer.await.unwrap_or(false) {
                            let _ = this.update(cx, |v, cx| v.rename_on_server(from, new_name, cx));
                        }
                    })
                    .detach();
                } else {
                    self.rename_on_server(from, new_name, cx);
                }
                return;
            }
            if let Some(dir) = self.parent_of(ei).map(|d| d.to_path_buf()) {
                let from = dir.join(&old);
                let to = dir.join(&new_name);
                // (not in search results, a tag or a library: other rows there have these names, and the renamed row is
                // patched and stays selected by itself)
                if !self.is_search() {
                    self.set_reselect(new_name.clone());
                    // (the row shows the new name at once, not the old one until the watcher has seen the rename)
                    self.show_renamed(&old, &new_name);
                }
                // Explorer-style warning when a file's extension changes.
                let warn = cx.global::<crate::settings::Settings>().warn_extension_change;
                let asks = warn && !self.entry(ei).is_dir() && extension_changes(&old, &new_name);
                let confirm_rx = asks.then(|| ask_extension(window, cx));
                let handle = window.window_handle();
                let (f2, n2) = (from.clone(), new_name.clone());
                cx.spawn(async move |this, cx| {
                    if let Some(r) = confirm_rx {
                        if !r.await.unwrap_or(false) {
                            let _ = this.update(cx, |v, cx| v.rename_failed(cx));
                            return;
                        }
                    }
                    // Another item already has that name (a case-only change is fine): say so
                    // plainly instead of the shell's "parameter is incorrect".
                    let (src, dst) = (f2.clone(), f2.with_file_name(&n2));
                    let clash = cx
                        .background_spawn(async move {
                            let case_only = rf_core::pathkey::path_key(&src) == rf_core::pathkey::path_key(&dst);
                            !case_only && std::fs::symlink_metadata(&dst).is_ok()
                        })
                        .await;
                    if clash {
                        let msg = format!("{}\n\n{}", n2, crate::t!("An item with this name already exists. Try another name."));
                        let _ = handle.update(cx, |_, window, cx| {
                            // the box first: the notice gives the keyboard back to where it found it
                            let _ = this.update(cx, |v, cx| {
                                v.rename_failed(cx);
                                if by_enter {
                                    v.reopen_name_box(&dir, &old, as_typed, window, cx);
                                }
                            });
                            crate::prompt::notice(crate::t!("Rename"), msg, window, cx)
                        });
                        return;
                    }
                    let (tx, rx) = oneshot::channel::<anyhow::Result<bool>>();
                    let n2_for_notice = n2.clone();
                    bg("rename", move || {
                        let _ = tx.send(fileops::rename(&f2, &n2));
                        Ok(true)
                    });
                    match rx.await {
                        Ok(Ok(true)) => {
                            crate::usage::bump(crate::usage::Counter::FilesRenamed, 1);
                            crate::undo::push(crate::undo::UndoOp::Renamed { from: from.clone(), to: to.clone() });
                            let _ = cx.update(|cx| {
                                crate::tags::follow(cx, &[(from.clone(), to.clone())]);
                                crate::ext::emit(cx, || crate::ext::Event::ItemRenamed { from: from.clone(), to: to.clone() });
                            });
                        }
                        other => {
                            let n2c = n2_for_notice;
                            let denied = matches!(&other, Ok(Err(e)) if crate::admin::denied(e));
                            let why = match other {
                                Ok(Err(e)) => {
                                    log::warn!("rename: {e:#}");
                                    Some(crate::shellless::op_failure_text(&e))
                                }
                                _ => None,
                            };
                            // nothing to wait for
                            let _ = this.update(cx, |v, cx| v.rename_failed(cx));
                            // refused with "access denied": offered again as administrator (only on that click)
                            if denied {
                                let (from, name) = (from.clone(), n2c.clone());
                                let what = format!("\"{}\" → \"{name}\"
{}", rf_core::history::display_name(&from), crate::t!("Access was denied."));
                                let _ = handle.update(cx, |_, window, cx| {
                                    crate::admin::offer(crate::t!("Rename").to_string(), what, move |cx| crate::admin::retry_rename(cx, from.clone(), name.clone()), window, cx)
                                });
                                return;
                            }
                            // the system refused: why, and which program has the file open (looked up here, off the UI thread)
                            if let Some(why) = why {
                                let held = from.clone();
                                let found = cx.background_spawn(async move { leaf_sys::locks::who_locks(&[held]) }).await;
                                let mut msg = rename_failure_text(&from, &n2c, &why);
                                if !found.is_empty() {
                                    msg.push('\n');
                                    msg.push_str(&crate::status_center::in_use_line(&found));
                                }
                                let _ = handle.update(cx, |_, window, cx| crate::prompt::notice(crate::t!("Rename"), msg, window, cx));
                            }
                        }
                    }
                })
                .detach();
            }
        }
        cx.notify();
    }

    /// The classic Explorer context menu (Shift+right-click) for the selection or background.
    pub fn show_native_menu(&mut self, background: bool, window: &mut Window, cx: &mut Context<Self>) {
        let items = if background { Vec::new() } else { self.selection_paths() };
        let background = background || items.is_empty();
        // (a tag's files have no folder of their own: the items' folder stands in; with no items there is nothing to show)
        let Some(dir) = self.current_dir().or_else(|| items.first().and_then(|f| f.parent()).map(|d| d.to_path_buf())) else { return };
        #[cfg(windows)]
        if !background && !leaf_sys::ctxmenu::one_folder(&items) {
            let text = t!("Windows makes this menu for the items of one folder, and the selected ones are in several. Use leaf's own menu (right-click without Shift), or select items of one folder.");
            crate::hosts_ui::notice_anywhere(t!("Windows' menu"), text.to_string(), cx);
            return;
        }
        // From the listing, not the disk: a stat here could hang on an offline network path.
        let single_dir = items.len() == 1 && self.selected_is_single_dir();
        let item = |id: u32, label: &str| ExtraItem { id, label: label.to_string(), enabled: true };
        let extra: Vec<ExtraItem> = if background {
            vec![
                item(MENU_NEW_FOLDER, t!("New folder\tCtrl+Shift+N")),
                item(MENU_NEW_TEXT, t!("New text document")),
                ExtraItem { id: MENU_PASTE, label: t!("Paste\tCtrl+V").into(), enabled: leaf_sys::clipboard::can_paste_into_folder() },
                item(MENU_TERMINAL, t!("Open in terminal")),
                item(MENU_COPY_PATH, t!("Copy path")),
            ]
        } else {
            let mut v = Vec::new();
            if self.is_search() && items.len() == 1 {
                v.push(item(MENU_OPEN_LOCATION, t!("Open file location")));
            }
            if single_dir {
                v.push(item(MENU_NEW_TAB, t!("Open in new tab")));
                v.push(item(MENU_PIN, t!("Pin to sidebar")));
                v.push(item(MENU_TERMINAL, t!("Open in terminal")));
            }
            v.push(item(MENU_COPY_PATH, t!("Copy path\tCtrl+Shift+C")));
            if items.len() > 1 && !self.is_search() {
                v.push(item(MENU_BULK_RENAME, t!("Bulk rename…\tF2")));
            }
            if !items.is_empty() && items.iter().all(|p| rf_archive::is_supported(p)) {
                v.push(item(MENU_EXTRACT_HERE, t!("Extract here")));
                v.push(item(MENU_EXTRACT_SMART, t!("Extract smartly")));
                if items.len() == 1 {
                    v.push(item(MENU_EXTRACT_TO, &format!("{} {}\\", t!("Extract to folder:"), archive_stem(&items[0]))));
                } else {
                    v.push(item(MENU_EXTRACT_TO, t!("Extract each to its own folder")));
                }
                v.push(item(MENU_EXTRACT_PICK, t!("Extract to…")));
            }
            v.push(item(MENU_ZIP, t!("Compress to ZIP")));
            v.push(item(MENU_7Z, t!("Compress to 7z")));
            v.push(item(MENU_TAGS, t!("Tag…")));
            v.push(item(MENU_SHELF, t!("Add to shelf\tCtrl+Shift+S")));
            if self.dual {
                if single_dir {
                    v.push(item(MENU_OTHER_OPEN, t!("Open in other pane")));
                }
                v.push(item(MENU_OTHER_COPY, t!("Copy to other pane")));
                v.push(item(MENU_OTHER_MOVE, t!("Move to other pane")));
            }
            v
        };
        let target_dir = if single_dir { items[0].clone() } else { dir.clone() };
        let tag_items = items.clone();
        let paste_dir_ui = dir.clone();
        let (tx, rx) = oneshot::channel::<MenuOutcome>();
        // Read Shift here: the shell thread has its own input state.
        let extended = leaf_sys::input::shift_down();
        leaf_sys::sta::run(move |owner| {
            let pt = leaf_sys::input::cursor_pos();
            let r = if background {
                leaf_sys::ctxmenu::show_for_background(owner, &dir, (pt.x, pt.y), extended, &extra)
            } else {
                leaf_sys::ctxmenu::show_for_items(owner, &items, (pt.x, pt.y), extended, &extra)
            };
            let r = r.unwrap_or_else(|e| {
                log::warn!("context menu: {e:#}");
                MenuOutcome::Dismissed
            });
            let _ = tx.send(r);
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.await.unwrap_or(MenuOutcome::Dismissed);
            let _ = this.update_in(cx, |v, window, cx| match outcome {
                // (the same paste as Ctrl+V: what arrives is selected and the cut marks go)
                MenuOutcome::Custom(MENU_PASTE) => v.paste_to(paste_dir_ui.clone(), window, cx),
                MenuOutcome::Rename => {
                    v.request_rename();
                    cx.notify();
                }
                MenuOutcome::Custom(MENU_NEW_FOLDER) => v.create_new(true, cx),
                MenuOutcome::Custom(MENU_NEW_TEXT) => v.create_new(false, cx),
                MenuOutcome::Custom(MENU_COPY_PATH) => v.copy_path(cx),
                MenuOutcome::Custom(MENU_TERMINAL) => {
                    crate::terminal::open(target_dir.clone(), cx);
                }
                MenuOutcome::Custom(MENU_NEW_TAB) => {
                    cx.emit(crate::folder_view::FolderEvent::OpenInNewTab(rf_core::Location::Path(target_dir.clone())))
                }
                MenuOutcome::Custom(MENU_PIN) => v.pin(target_dir.clone(), cx),
                MenuOutcome::Custom(id @ (MENU_EXTRACT_HERE | MENU_EXTRACT_TO | MENU_EXTRACT_SMART)) => {
                    use crate::status_center::ExtractTo;
                    let to = match id {
                        MENU_EXTRACT_HERE => ExtractTo::Here,
                        MENU_EXTRACT_TO => ExtractTo::Named,
                        _ => ExtractTo::Smart,
                    };
                    crate::status_center::extract_to(cx, tag_items.clone(), to);
                }
                MenuOutcome::Custom(MENU_EXTRACT_PICK) => crate::status_center::extract_pick(cx, tag_items.clone()),
                MenuOutcome::Custom(id @ (MENU_ZIP | MENU_7Z)) => {
                    let format = if id == MENU_ZIP { rf_archive::Format::Zip } else { rf_archive::Format::SevenZ };
                    if let Some(first) = tag_items.first() {
                        let dir = first.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                        let stem = if tag_items.len() == 1 {
                            first.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Archive".into())
                        } else {
                            rf_core::history::display_name(&dir)
                        };
                        let dest = dir.join(format!("{stem}.{}", format.extension()));
                        crate::status_center::compress(cx, tag_items.clone(), dest, format);
                    }
                }
                MenuOutcome::Custom(MENU_TAGS) => v.tag_menu(tag_items.clone(), cx),
                MenuOutcome::Custom(MENU_SHELF) => cx.emit(crate::folder_view::FolderEvent::AddToShelf(tag_items.clone())),
                MenuOutcome::Custom(MENU_OTHER_OPEN) => {
                    cx.emit(crate::folder_view::FolderEvent::OpenInOtherPane(rf_core::Location::Path(target_dir.clone())))
                }
                MenuOutcome::Custom(id @ (MENU_OTHER_COPY | MENU_OTHER_MOVE)) => {
                    let kind = if id == MENU_OTHER_COPY { Transfer::Copy } else { Transfer::Move };
                    cx.emit(crate::folder_view::FolderEvent::ToOtherPane(kind, tag_items.clone()))
                }
                MenuOutcome::Custom(MENU_BULK_RENAME) => cx.emit(crate::folder_view::FolderEvent::BulkRename(tag_items.clone())),
                MenuOutcome::Custom(MENU_OPEN_LOCATION) => {
                    if let Some(p) = tag_items.first() {
                        if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
                            v.set_reselect(name.to_string_lossy().into_owned());
                            v.navigate(rf_core::Location::Path(parent.to_path_buf()), cx);
                        }
                    }
                }
                _ => {}
            });
        })
        .detach();
    }

    /// Starts an OLE drag of the selection (to Explorer, the desktop, another tab…).
    pub fn start_drag_out(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let items = self.selection_paths();
        // Members of an archive: Windows' own ZIP folder would hand them over as virtual files, which our windows (and many programs)
        // cannot take, so a drop on the sidebar did nothing. Up to a size they are extracted first and dragged as real files, as WinRAR
        // and 7-Zip do; dropping them anywhere then copies them there.
        if crate::nav_touch::any_inside_archive(&crate::nav_touch::RealDisk, &items) {
            let bytes: u64 = self.selected.iter().filter_map(|&i| self.entries.get(i as usize)).map(|e| e.size).sum();
            if bytes <= DRAG_EXTRACT_MAX {
                drag_archive_items_out(items, cx);
                return;
            }
        }
        drag_paths_out(items);
    }
}

/// The most a drag out of an archive extracts before it starts (the button is held meanwhile); a larger selection is dragged the old
/// way, through Windows' own ZIP folder.
const DRAG_EXTRACT_MAX: u64 = 256 << 20;

/// [`drag_paths_out`] for members of an archive: extracted on a thread of their own first (the window does not wait), then dragged
/// as real files that may only be copied. A button let go before the extraction ended starts no drag (see `leaf_sys::dnd::drag_out`).
/// What the clipboard held when it had no files: text, or a picture.
enum Pasted {
    Text(String),
    Image(Image),
}

/// Writes the clipboard's text or picture into `dir` as a new file ("Yapıştırılan metin.txt", "Yapıştırılan resim.png"; a picture that
/// came as a bitmap is saved as PNG), then selects it with its rename box open, as a new file is.
fn paste_as_file(what: Pasted, dir: PathBuf, view: WeakEntity<FolderView>, cx: &mut App) {
    // inside an archive: written to a scratch folder and added from there, as "New text document" is
    let inside = crate::archive_view::split(&dir);
    if let Some((archive, _)) = &inside
        && crate::archive_view::refuse_read_only(cx, archive)
    {
        return;
    }
    let taken: Vec<String> = match view.upgrade() {
        Some(v) if inside.is_some() => v.read(cx).entries.iter().map(|e| e.name.to_string()).collect(),
        _ => Vec::new(),
    };
    let in_archive = inside.is_some();
    let task = cx.background_spawn(async move {
        let (stem, ext, bytes) = match what {
            Pasted::Text(t) => (t!("Pasted text"), ".txt".to_string(), t.into_bytes()),
            Pasted::Image(i) => {
                let (ext, bytes) = match i.format {
                    ImageFormat::Png => ("png", i.bytes.clone()),
                    ImageFormat::Jpeg => ("jpg", i.bytes.clone()),
                    ImageFormat::Gif => ("gif", i.bytes.clone()),
                    ImageFormat::Svg => ("svg", i.bytes.clone()),
                    ImageFormat::Webp => ("webp", i.bytes.clone()),
                    // (a bitmap: PNG keeps it whole at a fraction of the size)
                    _ => {
                        let mut png = Vec::new();
                        image::load_from_memory(&i.bytes)?.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
                        ("png", png)
                    }
                };
                (t!("Pasted picture"), format!(".{ext}"), bytes)
            }
        };
        let scratch = if in_archive { Some(crate::archive_view::Scratch::new()?) } else { None };
        let path = match &scratch {
            Some(folder) => folder.0.join(crate::archive_view::unique_name(stem, &ext, &taken)),
            None => fileops::unique_name(&dir, stem, &ext),
        };
        std::fs::OpenOptions::new().write(true).create_new(true).open(&path).and_then(|mut f| std::io::Write::write_all(&mut f, &bytes))?;
        anyhow::Ok((path, scratch))
    });
    cx.spawn(async move |cx| match task.await {
        Ok((path, scratch)) => match inside.zip(scratch) {
            Some(((archive, inner), scratch)) => {
                let _ = cx.update(|cx| crate::archive_view::add_made(cx, archive, inner, path, scratch));
            }
            None => {
                crate::undo::push(crate::undo::UndoOp::Created { path: path.clone() });
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                let _ = view.update(cx, |v, cx| v.expect_new_item(name, cx));
            }
        },
        // (said on the status card: a log line alone looked like a dead key)
        Err(e) => {
            log::warn!("paste as a file: {e:#}");
            let _ = cx.update(|cx| crate::status_center::start(cx, t!("Paste").to_string(), move |_| Err(e)));
        }
    })
    .detach();
}

pub(crate) fn drag_archive_items_out(items: Vec<PathBuf>, cx: &mut App) {
    let ui_thread = leaf_sys::input::current_thread_id();
    leaf_sys::input::release_capture();
    let work = cx.background_spawn(async move {
        let (real, left) = crate::archive_view::extract_items(&items, &|| false, &mut |_| {})?;
        leaf_sys::sta::run(move |owner| {
            if let Err(e) = leaf_sys::dnd::drag_out_copy_only(owner, ui_thread, &real) {
                log::warn!("drag: {e:#}");
            }
        });
        anyhow::Ok(left)
    });
    cx.spawn(async move |cx| {
        // a damaged member, a wrong password, a full disk: said in the Status Center, as "Open" does
        match work.await {
            Ok(left) => {
                let _ = cx.update(|cx| crate::status_center::say_left_out(cx, &left));
            }
            Err(e) => {
                let _ = cx.update(|cx| crate::status_center::start(cx, t!("Dragging from the archive").to_string(), move |_| Err(e)));
            }
        }
    })
    .detach();
}

/// An OLE drag of `items` out of the window (the selection, or a recent item of the Home page).
pub(crate) fn drag_paths_out(items: Vec<PathBuf>) {
    // elsewhere the rows themselves start the native drag (`folder_view::drag_out_row`), the toolkit does the rest
    #[cfg(not(windows))]
    {
        let _ = items;
    }
    #[cfg(windows)]
    {
        if items.is_empty() {
            return;
        }
        let ui_thread = leaf_sys::input::current_thread_id();
        leaf_sys::input::release_capture();
        leaf_sys::sta::run(move |owner| {
            if let Err(e) = leaf_sys::dnd::drag_out(owner, ui_thread, &items) {
                log::warn!("drag: {e:#}");
            }
        });
    }
}

impl FolderView {
    /// Second popup listing tags (● = every selected item has it); picking toggles the tag.
    pub fn tag_menu(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let store = &cx.global::<crate::tags::Tags>().0;
        let mut items: Vec<ExtraItem> = store
            .defs
            .iter()
            .map(|d| {
                let all = paths.iter().all(|p| store.has(p, d.id));
                ExtraItem { id: MENU_TAG_BASE + d.id, label: format!("{}  {}", if all { "●" } else { "○" }, crate::i18n::td(&d.name)), enabled: true }
            })
            .collect();
        // (no tag has the number 0: the base itself stands for a new one)
        items.push(ExtraItem { id: MENU_TAG_BASE, label: t!("New tag…").into(), enabled: true });
        let (tx, rx) = oneshot::channel::<Option<u32>>();
        leaf_sys::sta::run(move |owner| {
            let pt = leaf_sys::input::cursor_pos();
            let _ = tx.send(leaf_sys::ctxmenu::show_simple(owner, (pt.x, pt.y), &items));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Some(id)) = rx.await {
                let _ = this.update(cx, |_, cx| {
                    if id == MENU_TAG_BASE {
                        crate::ask_window::front(cx, move |w, cx| crate::settings_view::tag_name_dialog(None, paths, w, cx));
                        return;
                    }
                    crate::tags::update(cx, |t| t.toggle(&paths, id - MENU_TAG_BASE));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn pin(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let current: Vec<PathBuf> = self.places_pinned_paths(cx);
        crate::settings::update(cx, |s| {
            let mut v = s.pinned.clone().unwrap_or(current);
            if !v.contains(&dir) {
                v.push(dir);
            }
            s.pinned = Some(v);
        });
        self.refresh_places(cx);
    }

    pub fn unpin(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let mut list = self.places_pinned_paths(cx);
        list.retain(|p| *p != dir);
        crate::settings::update(cx, |s| s.pinned = Some(list));
        self.refresh_places(cx);
    }

    /// Our Properties window for the selection (or the current folder when nothing is selected).
    pub fn properties(&self, cx: &mut App) {
        // a folder on a server: its own small window (what the server says; the permission grid where it can be changed)
        if let rf_core::history::Location::Remote(dir) | rf_core::history::Location::RemoteSearch { root: dir, .. } = self.location() {
            let all = self.selection_remote_all();
            let selected = all.len();
            let item = all.into_iter().next().map_or_else(|| dir.clone(), |(v, _)| v);
            crate::properties_view::open_remote(item, selected, cx);
            return;
        }
        let mut paths = self.selection_paths();
        if paths.is_empty() {
            paths.extend(self.current_dir());
        }
        crate::properties_view::open(paths, self.images.clone(), cx);
    }

    /// Opens the selected files with one of the user's own programs for their type (a row of "Open with"; Settings > File types).
    /// A program that cannot be started is told to the user: this was asked for by name.
    pub fn open_selection_in(&mut self, program: String, window: &mut Window, cx: &mut Context<Self>) {
        let files = self.selection_paths();
        if files.is_empty() {
            return;
        }
        let (tx, rx) = oneshot::channel::<Option<String>>();
        let started = program.clone();
        std::thread::spawn(move || {
            let mut failed = None;
            for f in &files {
                if let Err(e) = leaf_sys::openrules::open_in(&started, f) {
                    log::warn!("open with {started:?}: {e:#}");
                    failed = Some(format!("{e:#}"));
                    break;
                }
            }
            let _ = tx.send(failed);
        });
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Some(why)) = rx.await {
                let _ = cx.update(|window, cx| {
                    crate::prompt::show(
                        format!("{}: {}", t!("The program could not be started"), rf_core::openrules::program_label(&program)),
                        Some(format!("{program}\n{why}")),
                        None,
                        vec![crate::prompt::Button::new(t!("OK"), crate::prompt::Kind::Primary, |_, _, _| Ok(()))],
                        window,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    pub fn open_with(&self) {
        let paths = self.selection_paths();
        if !paths.is_empty() {
            leaf_sys::sta::run(move |_| {
                let _ = leaf_sys::shell::open_all_with(&paths);
            });
        }
    }
}

/// A typed file name as it is given: Windows cuts the blanks around it, elsewhere the trailing spaces are part of the name.
pub(crate) fn typed_name(text: &str) -> &str {
    if cfg!(windows) { text.trim() } else { text.trim_start().trim_end_matches(['\t', '\r', '\n']) }
}

/// Says which shortcuts could not be made (a folder that cannot be written to), with the reason of the first.
pub(crate) fn shortcuts_failed(failed: &[String], cx: &mut App) {
    let Some(first) = failed.first() else { return };
    log::warn!("shortcuts not made: {}", failed.join("; "));
    let more = if failed.len() > 1 { format!("\n\n+{}", failed.len() - 1) } else { String::new() };
    crate::hosts_ui::notice_anywhere(t!("The shortcut could not be created"), format!("{first}{more}"), cx);
}

/// Where a shortcut to `target` goes in `dir`: "name - Shortcut.lnk", as Explorer names it, and elsewhere "Link to name" (the
/// ending stays last, so the link is shown as what it points at); numbered when that is taken.
pub(crate) fn shortcut_path(dir: &std::path::Path, target: &std::path::Path) -> PathBuf {
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let is_dir = target.is_dir();
    let named = |n: u32| {
        if cfg!(windows) {
            let base = format!("{name} - {}", t!("Shortcut"));
            if n == 1 { format!("{base}.lnk") } else { format!("{base} ({n}).lnk") }
        } else {
            link_to_name(&name, is_dir, n)
        }
    };
    let mut n = 1;
    let mut link = dir.join(named(n));
    while link.symlink_metadata().is_ok() {
        n += 1;
        link = dir.join(named(n));
    }
    link
}

/// The `n`th name of a link to `name`: "Link to photo.jpg", "Link to photo (2).jpg"; a folder has no ending to keep apart.
fn link_to_name(name: &str, is_dir: bool, n: u32) -> String {
    let full = format!("{} {name}", t!("Link to"));
    if n == 1 {
        return full;
    }
    let p = std::path::Path::new(&full);
    match (p.file_stem(), p.extension()) {
        (Some(stem), Some(ext)) if !is_dir && !name.starts_with('.') => format!("{} ({n}).{}", stem.to_string_lossy(), ext.to_string_lossy()),
        _ => format!("{full} ({n})"),
    }
}

/// Why a typed name cannot be given, `None` when it can. Windows has Explorer's rule; Linux refuses only what no file name may be.
/// `server` is the scheme of an item on a server: only what that server cannot take (SMB servers have Windows' rule).
pub(crate) fn name_refused(name: &str, server: Option<&str>, windows: bool) -> Option<&'static str> {
    let strict = match server {
        Some(scheme) => scheme == "smb",
        None => windows,
    };
    if strict {
        const INVALID: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];
        (name.contains(INVALID) || name.ends_with('.'))
            .then(|| crate::t!("A file name can't contain any of these characters: \\ / : * ? \" < > | and can't end with a period."))
    } else {
        (name == "." || name == ".." || name.contains(['/', '\0'])).then(|| crate::t!("A file name can't contain a / and can't be . or .."))
    }
}

#[cfg(test)]
mod name_tests {
    use super::name_refused;

    #[test]
    fn each_system_and_server_refuses_only_what_it_cannot_take() {
        for name in ["a:b", "what?", "x.", "a\\b", "<*|\">", "..."] {
            assert_eq!(name_refused(name, None, false), None, "{name}");
            assert!(name_refused(name, None, true).is_some(), "{name}");
        }
        for name in [".", "..", "a/b", "a\0b"] {
            assert!(name_refused(name, None, false).is_some(), "{name:?}");
        }
        assert_eq!(name_refused("12:00.log", Some("sftp"), true), None);
        assert!(name_refused("12:00.log", Some("smb"), false).is_some());
        assert_eq!(name_refused("plain.txt", None, true), None);
    }
}

#[cfg(test)]
mod tests {
    // not `super::*`: gpui's `test` macro would shadow the built-in one
    use super::{Flattened, PathBuf, Transfer, by_parent, cut_is_spent, fileops, flatten, link_to_name, path_text, reflatten, unflatten};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_typed_name_keeps_trailing_spaces_except_on_windows() {
        assert_eq!(super::typed_name("  a b  "), if cfg!(windows) { "a b" } else { "a b  " });
        assert_eq!(super::typed_name("   "), "");
    }

    #[test]
    fn a_link_keeps_the_ending_of_what_it_points_at() {
        assert_eq!(link_to_name("photo.jpg", false, 1), "Link to photo.jpg");
        assert_eq!(link_to_name("photo.jpg", false, 2), "Link to photo (2).jpg");
        assert_eq!(link_to_name("v1.0", true, 2), "Link to v1.0 (2)");
        assert_eq!(link_to_name(".bashrc", false, 2), "Link to .bashrc (2)");
    }

    fn tree(root: &std::path::Path) {
        std::fs::create_dir_all(root.join("Gün1/derin")).unwrap();
        std::fs::create_dir_all(root.join("Gün2")).unwrap();
        std::fs::create_dir_all(root.join("bos")).unwrap();
        std::fs::write(root.join("kok.txt"), b"kok").unwrap();
        std::fs::write(root.join("Gün1/a.mp4"), b"a1").unwrap();
        std::fs::write(root.join("Gün1/derin/a.mp4"), b"a2").unwrap();
        std::fs::write(root.join("Gün2/b.mp4"), b"b").unwrap();
    }

    fn listing(root: &std::path::Path) -> Vec<(String, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let rel = e.path().strip_prefix(root).unwrap().to_string_lossy().into_owned();
                if e.path().is_dir() {
                    stack.push(e.path());
                    out.push((rel, None));
                } else {
                    out.push((rel, Some(std::fs::read(e.path()).unwrap())));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn copy_path_never_writes_an_empty_text() {
        assert_eq!(path_text(Vec::new(), None, false), None);
        assert_eq!(path_text(Vec::new(), None, true), None);
        assert_eq!(path_text(Vec::new(), Some("sftp://host/a".into()), false), Some("sftp://host/a".into()));
        assert_eq!(path_text(vec!["a".into(), "b".into()], Some("d".into()), true), Some("\"a\"\r\n\"b\"".into()));
    }

    #[test]
    fn duplicate_goes_beside_each_original() {
        let root = std::path::Path::new("root");
        let hits = vec![root.join("a").join("x.txt"), root.join("b").join("deep").join("y.txt"), root.join("a").join("z.txt")];
        let groups = by_parent(hits.clone());
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[&root.join("a")], [hits[0].clone(), hits[2].clone()]);
        assert_eq!(groups[&root.join("b").join("deep")], [hits[1].clone()]);
    }

    #[test]
    fn only_a_path_that_is_not_found_counts_as_moved() {
        let dir = std::env::temp_dir().join(format!("rf-cut-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("there"), b"x").unwrap();
        assert!(super::all_gone(&[dir.join("moved")]));
        assert!(!super::all_gone(&[dir.join("moved"), dir.join("there")]));
        // a name the system cannot even look up answers with another error
        assert!(!super::all_gone(&[dir.join("bad\0name")]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pasted_cut_empties_the_clipboard_only_when_it_is_still_that_cut() {
        let cut = vec![PathBuf::from("a"), PathBuf::from("b")];
        let held = (cut.clone(), Transfer::Move);
        assert!(cut_is_spent(&cut, false, 7, 7, Some(&held)));
        // something stayed behind (skipped, failed, cancelled), or someone copied since
        assert!(!cut_is_spent(&cut, true, 7, 7, Some(&held)));
        assert!(!cut_is_spent(&cut, false, 7, 8, Some(&held)));
        assert!(!cut_is_spent(&cut, false, 7, 7, Some(&(vec![PathBuf::from("c")], Transfer::Move))));
        assert!(!cut_is_spent(&cut, false, 7, 7, Some(&(cut.clone(), Transfer::Copy))));
        assert!(!cut_is_spent(&cut, false, 7, 7, None));
    }

    #[cfg(unix)]
    #[test]
    fn flatten_redo_replaces_nothing_not_even_a_link_to_nothing() {
        let root = std::env::temp_dir().join(format!("rf-flatten-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a"), b"a").unwrap();
        std::os::unix::fs::symlink(root.join("nowhere"), root.join("a")).unwrap();
        let rec = Flattened { moves: vec![(root.join("sub/a"), root.join("a"))], removed: Vec::new() };
        assert!(reflatten(&rec, &mut Vec::new()).is_err());
        assert!(root.join("a").symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(root.join("sub/a")).unwrap(), b"a");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn flatten_undo_redo() {
        let root = std::env::temp_dir().join(format!("rf-flatten-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tree(&root);
        let before = listing(&root);
        let t = fileops::Tracker::new(Box::new(|_, _, _| {}), Arc::new(AtomicBool::new(false)));

        let mut rec = Flattened::default();
        assert!(flatten(&root, &t, &mut rec).unwrap());
        let flat = listing(&root);
        // same-named files don't overwrite each other; every folder is gone
        assert_eq!(flat.iter().filter(|(_, c)| c.is_none()).count(), 0, "{flat:?}");
        assert_eq!(flat.len(), 4, "{flat:?}");
        assert!(root.join("a (2).mp4").exists());
        assert_eq!(rec.moves.len(), 3);
        assert_eq!(rec.removed.len(), 4); // Gün1, Gün1/derin, Gün2, bos

        assert!(unflatten(&rec, &mut Vec::new()).unwrap());
        assert_eq!(listing(&root), before); // folders (also the empty one) and files back

        assert!(reflatten(&rec, &mut Vec::new()).unwrap());
        assert_eq!(listing(&root), flat);

        // a file deleted after flattening: the rest still goes back, the miss is reported
        std::fs::remove_file(root.join("b.mp4")).unwrap();
        assert!(unflatten(&rec, &mut Vec::new()).is_err());
        assert!(root.join("Gün1/derin/a.mp4").exists() && root.join("Gün1/a.mp4").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Where a drop goes, as the settings tell it apart ("Drag and drop").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Way {
    SameDrive,
    OtherDrive,
    Network,
}

/// Whether a drop moves: the key held, else what is set for this way.
pub(crate) fn drop_moves(way: Way, ctrl: bool, shift: bool, s: &crate::settings::Settings) -> bool {
    let set = match way {
        Way::SameDrive => s.drop_same_drive,
        Way::OtherDrive => s.drop_other_drive,
        Way::Network => s.drop_network,
    };
    !ctrl && (shift || set == crate::settings::DropPref::Move)
}

/// Copy or move for local files dropped on the local folder `dest`, by the settings and the keys. Files of a copy-only drag are copied.
pub(crate) fn drop_kind(sources: &[std::path::PathBuf], dest: &std::path::Path, ctrl: bool, shift: bool, cx: &App) -> leaf_sys::fileops::Transfer {
    use leaf_sys::fileops::Transfer;
    if leaf_sys::dnd::marked_copy_only(sources) {
        return Transfer::Copy;
    }
    // (without keys: a move is what it says of one drive)
    let way = if leaf_sys::dnd::default_transfer(sources, dest, false, false) == Transfer::Move {
        Way::SameDrive
    } else if leaf_sys::localized::is_network(dest) || sources.iter().any(|s| leaf_sys::localized::is_network(s)) {
        Way::Network
    } else {
        Way::OtherDrive
    };
    if drop_moves(way, ctrl, shift, cx.global::<crate::settings::Settings>()) { Transfer::Move } else { Transfer::Copy }
}

#[cfg(test)]
mod drop_tests {
    use super::{Way, drop_moves};
    use crate::settings::{DropPref, Settings};

    #[test]
    fn each_way_follows_its_setting_and_the_keys_decide_first() {
        let mut s = Settings::default();
        // as it always was
        assert!(drop_moves(Way::SameDrive, false, false, &s));
        assert!(!drop_moves(Way::OtherDrive, false, false, &s));
        assert!(!drop_moves(Way::Network, false, false, &s));
        s.drop_same_drive = DropPref::Copy;
        s.drop_network = DropPref::Move;
        assert!(!drop_moves(Way::SameDrive, false, false, &s));
        assert!(!drop_moves(Way::OtherDrive, false, false, &s));
        assert!(drop_moves(Way::Network, false, false, &s));
        for way in [Way::SameDrive, Way::OtherDrive, Way::Network] {
            assert!(!drop_moves(way, true, false, &s), "Ctrl copies");
            assert!(drop_moves(way, false, true, &s), "Shift moves");
        }
    }
}

/// Copy or move for files dropped from another program (or another of our processes): [`drop_kind`], but a
/// copy when the drag's source does not allow moving (an archive's files extracted for the drag, a phone, a mail's attachment).
/// Moving them anyway took the source's own files away, and Windows refused the drop outright before the GPUI fork chose an effect
/// the source allows: a file dragged from an archive onto the desktop did nothing (2026-11-18).
pub(crate) fn drop_transfer(sources: &[std::path::PathBuf], dest: &std::path::Path, ctrl: bool, shift: bool, cx: &App) -> leaf_sys::fileops::Transfer {
    use crate::platform::gpui::dnd_hint;
    let kind = drop_kind(sources, dest, ctrl, shift, cx);
    if kind == leaf_sys::fileops::Transfer::Move && dnd_hint::allowed() & dnd_hint::MOVE == 0 { leaf_sys::fileops::Transfer::Copy } else { kind }
}

pub(crate) fn drop_on_program(program: PathBuf, files: Vec<PathBuf>, window: &mut Window, cx: &mut App) {
    let ctrl = leaf_sys::input::ctrl_down_now() || crate::platform::gpui::dnd_hint::allowed() & crate::platform::gpui::dnd_hint::MOVE == 0;
    let shift = leaf_sys::input::shift_down_now();
    let window = window.window_handle();
    let (tx, rx) = futures::channel::oneshot::channel();
    // COM work must not queue behind the shell STA's own modal drag.
    std::thread::spawn(move || {
        let args = files.iter().map(|p| p.as_os_str().to_owned()).collect();
        let result = crate::program_launch::launch(program, args, true, None);
        let _ = tx.send((files, result));
    });
    cx.spawn(async move |cx| {
        let Ok((files, result)) = rx.await else { return };
        match result {
            Ok(Some(dest)) if !leaf_sys::dnd::is_invalid_drop(&files, &dest) => {
                cx.update(|cx| {
                    let kind = drop_kind(&files, &dest, ctrl, shift, cx);
                    crate::status_center::transfer(cx, kind, files, dest)
                });
            }
            Err(err) => {
                let _ = window.update(cx, |_, window, cx| crate::program_launch::launch_error(err, window, cx));
            }
            _ => {}
        }
    }).detach();
}
