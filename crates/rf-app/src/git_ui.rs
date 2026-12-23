//! Built-in Git (like Files): the status bar shows the branch and ahead/behind; the sync
//! button offers Pull / Push / Sync / Fetch, the branch button switches or creates branches.
//! Network operations run in the Status Center with git's progress lines.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as L;
use gpui_kit::*;
use leaf_sys::git::{self, CheckoutMode, FileState};

use crate::fluent_menu::{self, Item, Menu, MenuIcon};
use crate::folder_view::FolderView;
use crate::prompt::{self, Button, Kind};
use crate::t;

type View = WeakEntity<FolderView>;

fn refresh(view: &View, cx: &mut App) {
    let _ = view.update(cx, |v, cx| v.refresh(cx));
}

/// Runs `then` when the repository's own filters may run for what follows. A repository whose own config names programs for
/// its files (git-crypt, a merge driver) is asked about once; Cancel: nothing happens. (The git call itself refuses without the answer.)
pub(crate) fn with_filters(root: PathBuf, cx: &mut App, then: impl FnOnce(&mut App) + 'static) {
    let window = cx.active_window();
    let asked = root.clone();
    let task = cx.background_executor().spawn(async move {
        let shown = leaf_proc::git::filter_question(&asked);
        let every_time = !shown.is_empty() && leaf_proc::git::asks_every_time(&asked);
        (shown, every_time)
    });
    cx.spawn(async move |cx| {
        let (shown, every_time) = task.await;
        cx.update(|cx| match window {
            Some(handle) if !shown.is_empty() => {
                let then = std::rc::Rc::new(std::cell::Cell::new(Some(then)));
                let _ = handle.update(cx, |_, window, cx| {
                    let mut text = format!(
                        "\"{}\" {}\n\n{}\n\n{}",
                        repo_name(&root),
                        t!("names these programs in its own settings. git runs them on your files when you commit, switch or merge."),
                        shown.join("\n"),
                        t!("Allow them only if you set up this repository yourself or trust where it came from.")
                    );
                    if every_time {
                        text.push_str("\n\n");
                        text.push_str(&t!("leaf will ask this again each time: a command here runs files of this folder, and those can change."));
                    }
                    let allow = Button::new(t!("Allow"), Kind::Primary, move |_, window, cx| {
                        leaf_proc::git::allow_filters(&root, &shown).map_err(|e| format!("{} {e}", t!("The answer could not be saved:")))?;
                        if let Some(then) = then.take() {
                            window.defer(cx, move |_, cx| then(cx));
                        }
                        Ok(())
                    });
                    prompt::show(t!("Run this repository's programs?"), Some(text), None, vec![allow, Button::cancel()], window, cx);
                });
            }
            _ => then(cx),
        });
    })
    .detach();
}

/// Pull / Push / Sync / Fetch menu. The remote is asked off the window's thread first.
pub fn sync_menu(view: View, root: PathBuf, ahead: u32, behind: u32, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    let task = cx.background_executor().spawn({
        let root = root.clone();
        async move { git::remote_url(&root) }
    });
    cx.spawn(async move |cx| {
        let remote = task.await;
        let _ = cx.update_window(handle, |_, window, cx| show_sync_menu(view, root, remote, ahead, behind, pos, window, cx));
    })
    .detach();
}

#[allow(clippy::too_many_arguments)]
fn show_sync_menu(view: View, root: PathBuf, remote: Option<String>, ahead: u32, behind: u32, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    type Op = fn(&Path, &mut dyn FnMut(&str)) -> anyhow::Result<()>;
    let item = |label: &str, icon: L, hint: Option<String>, title: &'static str, op: Op| {
        let (view, root) = (view.clone(), root.clone());
        let mut it = Item::action(label.to_string(), MenuIcon::Lucide(icon), move |_, cx| {
            let title_text = format!("{}: {}", crate::i18n::t(title), repo_name(&root));
            // (pull and sync write the files: the repository's filters are asked about first)
            if matches!(title, "Pulling" | "Syncing") {
                let (root, view) = (root.clone(), view.clone());
                with_filters(root.clone(), cx, move |cx| run_op(cx, title_text, root, op, view));
            } else {
                run_op(cx, title_text, root.clone(), op, view.clone());
            }
        });
        if let Some(h) = hint {
            it = it.hint(h);
        }
        it
    };
    let mut items = Vec::new();
    if remote.is_some() {
        items.extend([
            item(t!("Pull"), L::ArrowDown, (behind > 0).then(|| format!("↓{behind}")), "Pulling", git::pull),
            item(t!("Push"), L::ArrowUp, (ahead > 0).then(|| format!("↑{ahead}")), "Pushing", git::push),
            item(t!("Sync"), L::RefreshCw, None, "Syncing", git::sync),
            Item::Separator,
            item(t!("Fetch"), L::CloudDownload, None, "Fetching", git::fetch),
            Item::Separator,
        ]);
    }
    {
        let (view, root) = (view.clone(), root.clone());
        items.push(Item::action(t!("Commit changes…"), MenuIcon::Lucide(L::GitCommitHorizontal), move |window, cx| commit_dialog(view.clone(), root.clone(), window, cx)));
    }
    {
        let (view, root, current) = (view.clone(), root.clone(), remote.clone());
        let label = if remote.is_some() { t!("Change remote address…") } else { t!("Connect to a remote…") };
        items.push(Item::action(label, MenuIcon::Lucide(L::Link), move |window, cx| connect_dialog(view.clone(), root.clone(), current.clone(), window, cx)));
    }
    fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
}

fn repo_name(root: &Path) -> String {
    rf_core::history::display_name(root)
}

fn run_op(cx: &mut App, title: String, root: PathBuf, op: fn(&Path, &mut dyn FnMut(&str)) -> anyhow::Result<()>, view: View) {
    crate::status_center::start_with(
        cx,
        title,
        move |t| {
            stopped(git::cancellable(t.cancel.clone(), || op(&root, &mut |line: &str| (t.on_progress)(0, 0, Some(line.to_string())))))
        },
        Some(Box::new(move |_, cx| refresh(&view, cx))),
    );
}

/// A path as git writes it (`/`), with this system's separator.
pub(crate) fn shown_path(path: &str) -> String {
    path.replace('/', std::path::MAIN_SEPARATOR_STR)
}

/// The number of changed files the Changes page lists, from git's folder marks: ignored entries are not changes. The marks
/// hold an untracked folder as one entry, so with one there the page's own list (`listed`) is counted.
pub(crate) fn change_count(files: &HashMap<PathBuf, FileState>, is_folder: impl Fn(&Path) -> bool, listed: impl FnOnce() -> Option<usize>) -> usize {
    let changed = || files.iter().filter(|(_, s)| **s != FileState::Ignored);
    if changed().any(|(p, s)| *s == FileState::Untracked && is_folder(p))
        && let Some(n) = listed()
    {
        return n;
    }
    changed().count()
}

/// "1 change", "3 changes".
pub(crate) fn changes_label(n: usize) -> String {
    format!("{n} {}", if n == 1 { t!("change") } else { t!("changes") })
}

/// The end of a job that can be cancelled: stopped is not failed.
fn stopped(r: anyhow::Result<()>) -> anyhow::Result<bool> {
    match r {
        Ok(()) => Ok(true),
        Err(e) if e.to_string() == git::CANCELLED => Ok(false),
        Err(e) => Err(e),
    }
}

/// "Commit changes…": a message, then everything is staged and committed.
fn commit_dialog(view: View, root: PathBuf, window: &mut Window, cx: &mut App) {
    let go = Button::new(t!("Save"), Kind::Primary, move |msg, _, cx| {
        let msg = msg.unwrap_or_default().trim().to_string();
        if msg.is_empty() {
            return Err(t!("Describe the change in a few words").into());
        }
        let (root, view) = (root.clone(), view.clone());
        let title = format!("{} {}", t!("Committing:"), repo_name(&root));
        with_filters(root.clone(), cx, move |cx| {
            // (a refusal over merge conflicts names the files: shown as a dialog, a Status Center line cannot hold the list)
            let refused = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
            let said = refused.clone();
            // (no Cancel: a commit is not cut in the middle)
            crate::status_center::start_uncancellable(
                cx,
                title,
                move |_| {
                    git::commit_all(&root, &msg).inspect_err(|e| {
                        let e = e.to_string();
                        if e.starts_with("Nothing was committed:") {
                            *said.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                        }
                    })?;
                    Ok(true)
                },
                Some(Box::new(move |_, cx| {
                    refresh(&view, cx);
                    if let Some(e) = refused.lock().ok().and_then(|mut g| g.take()) {
                        crate::ask_window::front(cx, move |window, cx| error_dialog(t!("Couldn't commit"), e, window, cx));
                    }
                })),
            );
        });
        Ok(())
    });
    prompt::show(
        t!("Commit changes"),
        Some(t!("Every change in this repository (new files included) is saved as one commit.").to_string()),
        Some((String::new(), t!("For example: Updated the cover image").to_string())),
        vec![go, Button::cancel()],
        window,
        cx,
    );
}

/// "Connect to a remote…" / "Change remote address…": sets `origin`; "Connect and push" also
/// sends the current branch (with upstream) right away.
fn connect_dialog(view: View, root: PathBuf, current: Option<String>, window: &mut Window, cx: &mut App) {
    let start = |push: bool, view: View, root: PathBuf| {
        move |url: Option<String>, _: &mut Window, cx: &mut App| -> Result<(), String> {
            let url = url.unwrap_or_default().trim().to_string();
            if url.is_empty() {
                return Err(t!("Enter the repository address").into());
            }
            let (root, view) = (root.clone(), view.clone());
            let title = format!("{} {}", t!("Connecting to remote:"), repo_name(&root));
            let work = move |t: std::sync::Arc<leaf_sys::fileops::Tracker>| {
                git::connect_remote(&root, &url)?;
                if push {
                    return stopped(git::cancellable(t.cancel.clone(), || git::push(&root, &mut |line: &str| (t.on_progress)(0, 0, Some(line.to_string())))));
                }
                Ok(true)
            };
            let done: crate::status_center::OnDone = Box::new(move |_, cx| refresh(&view, cx));
            // (only a push can be cancelled: setting the address is done at once)
            if push {
                crate::status_center::start_with(cx, title, work, Some(done));
            } else {
                crate::status_center::start_uncancellable(cx, title, work, Some(done));
            }
            Ok(())
        }
    };
    let mut buttons = Vec::new();
    if current.is_none() {
        buttons.push(Button::new(t!("Connect and push"), Kind::Primary, start(true, view.clone(), root.clone())));
        buttons.push(Button::new(t!("Connect only"), Kind::Normal, start(false, view.clone(), root.clone())));
    } else {
        buttons.push(Button::new(t!("Replace"), Kind::Primary, start(false, view.clone(), root.clone())));
    }
    buttons.push(Button::cancel());
    prompt::show(
        if current.is_none() { t!("Connect to a remote") } else { t!("Remote address") },
        Some(t!("The address of an empty repository on GitHub, GitLab or another server. Create the repository there first.").to_string()),
        Some((current.unwrap_or_default(), "https://github.com/kullanici/depo.git".to_string())),
        buttons,
        window,
        cx,
    );
}

/// "Initialize Git repository" for a folder that is not in one.
pub fn init_repo(view: View, dir: PathBuf, cx: &mut App) {
    let title = format!("{} {}", t!("Initializing Git repository:"), repo_name(&dir));
    crate::status_center::start_uncancellable(
        cx,
        title,
        move |_| {
            git::init(&dir)?;
            Ok(true)
        },
        Some(Box::new(move |_, cx| refresh(&view, cx))),
    );
}

/// "Clone repository…": asks for the address, clones into a new folder inside `dir`.
pub fn clone_dialog(view: View, dir: PathBuf, window: &mut Window, cx: &mut App) {
    let go = Button::new(t!("Clone"), Kind::Primary, move |url, _, cx| {
        // (a repository on this PC may be typed as `~/x`)
        let url = rf_core::tilde::expand(url.unwrap_or_default().trim()).into_owned();
        if url.is_empty() {
            return Err(t!("Enter the repository address").into());
        }
        let (dir, view) = (dir.clone(), view.clone());
        let title = format!("{} {}", t!("Cloning:"), url.rsplit('/').next().unwrap_or(&url).trim_end_matches(".git"));
        crate::status_center::start_with(
            cx,
            title,
            move |t| {
                stopped(git::cancellable(t.cancel.clone(), || git::clone(&url, &dir, &mut |line: &str| (t.on_progress)(0, 0, Some(line.to_string()))).map(|_| ())))
            },
            Some(Box::new(move |_, cx| {
                if let Some(v) = view.upgrade() {
                    v.update(cx, |v, cx| v.refresh(cx));
                }
            })),
        );
        Ok(())
    });
    prompt::show(
        t!("Clone repository"),
        Some(t!("The repository is cloned into a new folder inside this one.").to_string()),
        Some((String::new(), "https://github.com/kullanici/depo.git".to_string())),
        vec![go, Button::cancel()],
        window,
        cx,
    );
}

/// Branch list (local, then remote) with "New branch…"; picking one switches to it.
pub fn branch_menu(view: View, root: PathBuf, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    let task = cx.background_executor().spawn({
        let root = root.clone();
        async move { git::branches(&root) }
    });
    cx.spawn(async move |cx| {
        let branches = match task.await {
            Ok(b) => b,
            Err(e) => {
                log::warn!("git branches: {e:#}");
                return;
            }
        };
        let _ = cx.update_window(handle, |_, window, cx| {
            let mut items = Vec::new();
            {
                let (view, root) = (view.clone(), root.clone());
                items.push(Item::action(t!("Create branch…"), MenuIcon::Lucide(L::GitBranchPlus), move |window, cx| {
                    new_branch_dialog(view.clone(), root.clone(), window, cx)
                }));
            }
            items.push(Item::Separator);
            let mut remote = Vec::new();
            let mut deletable = Vec::new();
            for b in branches {
                let hint = match (b.ahead, b.behind) {
                    (0, 0) => None,
                    (a, 0) => Some(format!("↑{a}")),
                    (0, d) => Some(format!("↓{d}")),
                    (a, d) => Some(format!("↑{a} ↓{d}")),
                };
                let (dview, droot) = (view.clone(), root.clone());
                let (view, root, name) = (view.clone(), root.clone(), b.name.clone());
                let is_head = b.is_head;
                let mut it = Item::action(b.name.clone(), MenuIcon::Lucide(L::GitBranch), move |window, cx| {
                    if !is_head {
                        checkout(view.clone(), root.clone(), name.clone(), CheckoutMode::Normal, window, cx)
                    }
                })
                .checked(b.is_head);
                if let Some(h) = hint {
                    it = it.hint(h);
                }
                if b.is_remote {
                    remote.push(it);
                } else {
                    items.push(it);
                    // (git refuses to delete the branch you are on)
                    if !b.is_head {
                        let (view, root, name) = (dview, droot, b.name.clone());
                        deletable.push(Item::action(b.name.clone(), MenuIcon::Lucide(L::GitBranch), move |window, cx| {
                            delete_branch_dialog(view.clone(), root.clone(), name.clone(), false, window, cx)
                        }));
                    }
                }
            }
            if !deletable.is_empty() {
                items.push(Item::Separator);
                items.push(Item::sub(t!("Delete branch"), MenuIcon::Lucide(L::Trash), deletable));
            }
            if !remote.is_empty() {
                items.push(Item::Separator);
                items.push(Item::sub(t!("Remote branches"), MenuIcon::Lucide(L::Cloud), remote));
            }
            fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
        });
    })
    .detach();
}

fn checkout(view: View, root: PathBuf, branch: String, mode: CheckoutMode, window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    with_filters(root.clone(), cx, move |cx| checkout_allowed(view, root, branch, mode, handle, cx));
}

/// [`checkout`], once the repository's filters may run.
fn checkout_allowed(view: View, root: PathBuf, branch: String, mode: CheckoutMode, handle: AnyWindowHandle, cx: &mut App) {
    let task = cx.background_executor().spawn({
        let (root, branch) = (root.clone(), branch.clone());
        async move {
            let r = git::checkout(&root, &branch, mode).map_err(|e| format!("{e:#}"));
            // what the question names, read here (off the UI thread); when it cannot be read, nothing is offered
            match r {
                Err(e) if e.starts_with("Couldn't switch the branch: local changes") && matches!(mode, CheckoutMode::Normal) => {
                    match git::pending_changes(&root) {
                        Ok(p) => (Err(e), Some(p)),
                        Err(read) => (Err(format!("{e}\n{read:#}")), None),
                    }
                }
                r => (r, None),
            }
        }
    });
    cx.spawn(async move |cx| {
        let (r, pending) = task.await;
        let _ = cx.update_window(handle, |_, window, cx| match r {
            Ok(kept) => {
                refresh(&view, cx);
                // (only when there is a stash; the command names exactly that one)
                if let Some(k) = kept {
                    prompt::notice(
                        t!("The changes are set aside"),
                        format!("{}\n\n{}", t!("To get them back, switch to the branch you came from and run the command below."), k.how_back()),
                        window,
                        cx,
                    );
                }
            }
            Err(e) => {
                let Some(pending) = pending else {
                    error_dialog(t!("Couldn't switch branch"), e, window, cx);
                    return;
                };
                // Files asks what to do with uncommitted changes
                let (v1, r1, b1) = (view.clone(), root.clone(), branch.clone());
                let (v2, r2, b2) = (view.clone(), root.clone(), branch.clone());
                prompt::show(
                    t!("You have uncommitted changes"),
                    Some(format!(
                        "{} \"{branch}\"{}{}\n\n{}",
                        t!("What should happen to your changes? Switching to"),
                        named(t!("Changed files"), &pending.changed),
                        named(t!("New files, never committed"), &pending.new),
                        t!("Discard changes takes all of these out of the folder. They are kept in a git stash, so they can be brought back.")
                    )),
                    None,
                    vec![
                        Button::new(t!("Bring them along"), Kind::Primary, move |_, window, cx| {
                            checkout(v1.clone(), r1.clone(), b1.clone(), CheckoutMode::Stash, window, cx);
                            Ok(())
                        }),
                        Button::new(t!("Discard changes"), Kind::Danger, move |_, window, cx| {
                            checkout(v2.clone(), r2.clone(), b2.clone(), CheckoutMode::Discard, window, cx);
                            Ok(())
                        }),
                        Button::cancel(),
                    ],
                    window,
                    cx,
                );
            }
        });
    })
    .detach();
}

/// A heading with the count and the first of the paths, for a question.
fn named(what: &str, paths: &[String]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let mut s = format!("\n\n{what} ({}):", paths.len());
    for p in paths.iter().take(10) {
        s.push_str("\n  ");
        s.push_str(p);
    }
    if paths.len() > 10 {
        s.push_str(&format!("\n  {} {}", paths.len() - 10, t!("more")));
    }
    s
}

/// Asks, then deletes a local branch. A branch with commits that are in no other branch is
/// refused by git: the question is asked again (`force`), saying so.
fn delete_branch_dialog(view: View, root: PathBuf, branch: String, force: bool, window: &mut Window, cx: &mut App) {
    let msg = if force {
        format!("\"{branch}\" {}", t!("is not merged into another branch: if it is deleted, its commits can no longer be reached from a branch."))
    } else {
        format!("\"{branch}\" {}", t!("will be deleted as a local branch. The branch on the remote stays as it is."))
    };
    let label = if force { t!("Delete anyway") } else { t!("Delete") };
    prompt::show(
        t!("Delete the branch?"),
        Some(msg),
        None,
        vec![
            Button::new(label, Kind::Danger, move |_, window, cx| {
                let handle = window.window_handle();
                let task = cx.background_executor().spawn({
                    let (root, branch) = (root.clone(), branch.clone());
                    async move { git::delete_branch(&root, &branch, force).map_err(|e| format!("{e:#}")) }
                });
                let (view, root, branch) = (view.clone(), root.clone(), branch.clone());
                cx.spawn(async move |cx| {
                    let r = task.await;
                    let _ = cx.update_window(handle, |_, window, cx| match r {
                        Ok(()) => refresh(&view, cx),
                        Err(e) if !force && e.contains("not fully merged") => delete_branch_dialog(view.clone(), root.clone(), branch.clone(), true, window, cx),
                        Err(e) => error_dialog(t!("Couldn't delete the branch"), e, window, cx),
                    });
                })
                .detach();
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

fn error_dialog(title: &str, message: String, window: &mut Window, cx: &mut App) {
    prompt::show(title.to_string(), Some(crate::i18n::td(&message)), None, vec![Button::new(t!("OK"), Kind::Primary, |_, _, _| Ok(()))], window, cx);
}

fn new_branch_dialog(view: View, root: PathBuf, window: &mut Window, cx: &mut App) {
    prompt::show(
        t!("New branch"),
        Some(t!("The new branch starts from the current one and is checked out.").to_string()),
        Some((String::new(), t!("Branch name").to_string())),
        vec![
            Button::new(t!("Create"), Kind::Primary, move |value, window, cx| {
                let name = value.unwrap_or_default().trim().to_string();
                if !git::is_valid_branch_name(&name) {
                    return Err(t!("Invalid branch name (no spaces, .., ~ ^ : ? * [ \\)").to_string());
                }
                let (view, root) = (view.clone(), root.clone());
                let handle = window.window_handle();
                with_filters(root.clone(), cx, move |cx| {
                    let task = cx.background_executor().spawn(async move { git::create_branch(&root, &name, None, true).map_err(|e| format!("{e:#}")) });
                    cx.spawn(async move |cx| {
                        let r = task.await;
                        let _ = cx.update_window(handle, |_, window, cx| match r {
                            Ok(()) => refresh(&view, cx),
                            Err(e) => error_dialog(t!("Couldn't create branch"), e, window, cx),
                        });
                    })
                    .detach();
                });
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

#[cfg(test)]
mod tests {
    // (not `use super::*`: the toolkit's glob brings an attribute named `test` that shadows the real one)
    use super::{FileState, HashMap, PathBuf, change_count};

    #[test]
    fn ignored_entries_are_no_changes_and_an_untracked_folder_counts_its_files() {
        let files = |list: &[(&str, FileState)]| list.iter().map(|(p, s)| (PathBuf::from(p), *s)).collect::<HashMap<_, _>>();
        let one = files(&[("src/main.rs", FileState::Modified), ("target", FileState::Ignored), ("a.log", FileState::Ignored)]);
        assert_eq!(change_count(&one, |_| false, || None), 1);
        let folder = files(&[("src/main.rs", FileState::Modified), ("new", FileState::Untracked)]);
        assert_eq!(change_count(&folder, |p| p.ends_with("new"), || Some(4)), 4);
        // (no list: what the marks say)
        assert_eq!(change_count(&folder, |p| p.ends_with("new"), || None), 2);
    }
}
