//! Search results, tag views and libraries are not one folder, so no watcher patches them and `soft_reload` passes them by. Here
//! their rows follow what leaf does to the files: gone ones leave, renamed ones show the new name, new ones come in. The selection
//! and the scroll stay.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::{AppContext as _, Context, Task};
use rf_core::{Entry, Location};

use super::FolderView;
use super::update::GONE;

/// What waits to be taken into the rows.
#[derive(Default)]
pub(super) struct Virtual {
    moves: Vec<(PathBuf, PathBuf)>,
    added: Vec<PathBuf>,
    task: Option<Task<()>>,
    /// A library's folders are watched.
    watch: Option<Task<()>>,
}

/// The new listing: entries, the folder of each, and old index to new (`GONE`).
pub(super) struct Rows {
    pub entries: Vec<Entry>,
    pub parents: Vec<Arc<Path>>,
    pub remap: Vec<u32>,
}

/// Where `path` is after `moves` (itself, or inside a moved folder).
fn moved(path: &Path, moves: &[(PathBuf, PathBuf)]) -> Option<PathBuf> {
    moves.iter().find_map(|(from, to)| if path == from { Some(to.clone()) } else { path.strip_prefix(from).ok().map(|rest| to.join(rest)) })
}

/// The rows of a search or a tag brought up to date. `scope`: what a row moved out of leaves the list. `stat`: what is at a path
/// now (`Some(None)`: nothing; `None`: it could not be told, the row stays).
pub(super) fn refresh_rows(
    entries: &[Entry],
    parents: &[Arc<Path>],
    moves: &[(PathBuf, PathBuf)],
    added: &[PathBuf],
    scope: Option<&Path>,
    stat: impl Fn(&Path, &str) -> Option<Option<Entry>>,
) -> Rows {
    let mut out = Rows { entries: Vec::with_capacity(entries.len()), parents: Vec::with_capacity(entries.len()), remap: vec![GONE; entries.len()] };
    let mut have = std::collections::HashSet::new();
    let mut put = |out: &mut Rows, path: PathBuf, old: Option<&Entry>| -> Option<u32> {
        let (dir, name) = (path.parent()?, path.file_name()?.to_string_lossy().into_owned());
        let entry = match stat(dir, &name) {
            Some(found) => found?,
            None => old.filter(|e| *e.name == *name)?.clone(),
        };
        if !have.insert(path.clone()) {
            return None;
        }
        out.entries.push(entry);
        out.parents.push(dir.into());
        Some(out.entries.len() as u32 - 1)
    };
    for (i, (e, dir)) in entries.iter().zip(parents).enumerate() {
        let was = dir.join(&*e.name);
        let now = match moved(&was, moves) {
            Some(to) if scope.is_some_and(|s| !to.starts_with(s)) => continue,
            Some(to) => to,
            None => was,
        };
        if let Some(j) = put(&mut out, now, Some(e)) {
            out.remap[i] = j;
        }
    }
    for path in added {
        put(&mut out, path.clone(), None);
    }
    out
}

/// A library read again from its folders; old rows are found in it by where they are now.
fn relist(folders: &[PathBuf], entries: &[Entry], parents: &[Arc<Path>], moves: &[(PathBuf, PathBuf)]) -> Option<Rows> {
    let mut out = Rows { entries: Vec::new(), parents: Vec::new(), remap: vec![GONE; entries.len()] };
    for dir in folders {
        let parent: Arc<Path> = dir.as_path().into();
        // (a folder that does not answer now: the list stays as it is rather than losing its rows)
        leaf_sys::list_dir(dir, 512, &|| false, &mut |batch| {
            out.parents.extend(std::iter::repeat_n(parent.clone(), batch.len()));
            out.entries.extend(batch);
        })
        .ok()?;
    }
    let at: HashMap<PathBuf, u32> = out.entries.iter().zip(&out.parents).enumerate().map(|(i, (e, d))| (d.join(&*e.name), i as u32)).collect();
    for (i, (e, dir)) in entries.iter().zip(parents).enumerate() {
        let was = dir.join(&*e.name);
        let now = moved(&was, moves).unwrap_or(was);
        out.remap[i] = at.get(&now).copied().unwrap_or(GONE);
    }
    Some(out)
}

impl FolderView {
    /// leaf changed files somewhere (renamed or moved: `moves`): a list of this kind looks at its rows again, a moment later.
    pub(crate) fn files_changed(&mut self, moves: &[(PathBuf, PathBuf)], cx: &mut Context<Self>) {
        if !self.is_search() {
            return;
        }
        self.virtual_rows.moves.extend_from_slice(moves);
        self.refresh_rows_soon(cx);
    }

    /// leaf made or brought `paths` into the folder this list stands for (a search's root): they get rows.
    pub(crate) fn rows_added(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if !self.is_search() {
            return;
        }
        self.virtual_rows.added.extend_from_slice(paths);
        self.refresh_rows_soon(cx);
    }

    fn refresh_rows_soon(&mut self, cx: &mut Context<Self>) {
        // (the moment lets a whole operation end, and its rename be told before the old name is found gone)
        self.virtual_rows.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let _ = this.update(cx, |v, cx| v.refresh_rows_now(cx));
        }));
    }

    fn library_folders(&self, cx: &Context<Self>) -> Option<Vec<PathBuf>> {
        let Location::Library { file, .. } = self.location() else { return None };
        self.places.read(cx).libraries.iter().find(|l| l.file == *file).map(|l| l.folders.clone())
    }

    fn refresh_rows_now(&mut self, cx: &mut Context<Self>) {
        if !self.is_search() {
            self.virtual_rows.moves.clear();
            self.virtual_rows.added.clear();
            return;
        }
        // (still streaming in: afterwards)
        if self.loading {
            self.refresh_rows_soon(cx);
            return;
        }
        let library = self.library_folders(cx);
        let scope = match self.location() {
            Location::Search { root, .. } => Some(root.clone()),
            _ => None,
        };
        let (entries, parents) = (self.entries.clone(), self.parents.clone());
        let (moves, added) = (self.virtual_rows.moves.clone(), self.virtual_rows.added.clone());
        let (generation, list) = (self.generation, self.entries_gen);
        let work = cx.background_spawn(async move {
            match library {
                Some(folders) => relist(&folders, &entries, &parents, &moves),
                None => Some(refresh_rows(&entries, &parents, &moves, &added, scope.as_deref(), |dir, name| match leaf_sys::stat_entry(dir, name) {
                    Ok(found) => Some(found),
                    // (the folder it was in is gone, and the item with it)
                    Err(leaf_sys::ListError::NotFound) => Some(None),
                    Err(_) => None,
                })),
            }
        });
        self.virtual_rows.task = Some(cx.spawn(async move |this, cx| {
            let rows = work.await;
            let _ = this.update(cx, |v, cx| {
                if v.generation != generation || v.entries_gen != list {
                    v.refresh_rows_soon(cx);
                    return;
                }
                v.virtual_rows.moves.clear();
                v.virtual_rows.added.clear();
                let Some(rows) = rows else { return };
                let same = rows.entries.len() == v.entries.len()
                    && rows.entries.iter().zip(v.entries.iter()).all(|(a, b)| a.name == b.name && a.size == b.size && a.modified_ms == b.modified_ms)
                    && rows.parents == v.parents;
                if !same {
                    v.install_rows(rows, cx);
                    if matches!(v.location(), Location::Tag(_)) {
                        crate::tags::refresh_now(cx);
                    }
                }
            });
        }));
    }

    /// A library's folders are watched: what arrives in them or leaves them shows without F5.
    pub(super) fn watch_library(&mut self, cx: &mut Context<Self>) {
        self.virtual_rows.watch = None;
        let Some(folders) = self.library_folders(cx) else { return };
        let (tx, mut rx) = mpsc::unbounded::<()>();
        // (opening the handles can block: off the UI thread)
        let setup = cx.background_spawn(async move {
            folders
                .iter()
                .filter_map(|dir| {
                    let tx = tx.clone();
                    leaf_sys::watch::watch_dir_changes(dir, Duration::from_millis(300), move |_| {
                        let _ = tx.unbounded_send(());
                    })
                    .map_err(|e| log::warn!("library watch {}: {e:#}", dir.display()))
                    .ok()
                })
                .collect::<Vec<_>>()
        });
        self.virtual_rows.watch = Some(cx.spawn(async move |this, cx| {
            let _watches = setup.await;
            while rx.next().await.is_some() {
                if this.update(cx, |v, cx| v.files_changed(&[], cx)).is_err() {
                    break;
                }
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::{GONE, refresh_rows};
    use rf_core::{Entry, EntryKind};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    fn file(name: &str) -> Entry {
        Entry::new(name, EntryKind::File, 1, 1, 1, 0)
    }

    #[test]
    fn rows_of_a_search_follow_a_rename_and_a_delete() {
        let root = Path::new("/s");
        let parents: Vec<Arc<Path>> = vec![root.into(), root.join("sub").into(), root.into()];
        let entries = [file("a.txt"), file("b.txt"), file("c.txt")];
        // a.txt is renamed, sub/b.txt deleted, c.txt untouched
        let now = [root.join("z.txt"), root.join("c.txt"), root.join("new.txt")];
        let stat = |dir: &Path, name: &str| Some(now.contains(&dir.join(name)).then(|| file(name)));
        let moves = [(root.join("a.txt"), root.join("z.txt"))];
        let rows = refresh_rows(&entries, &parents, &moves, &[root.join("new.txt")], Some(root), stat);
        let names: Vec<&str> = rows.entries.iter().map(|e| &*e.name).collect();
        assert_eq!(names, ["z.txt", "c.txt", "new.txt"]);
        assert_eq!(rows.remap, [0, GONE, 1]);
        assert_eq!(rows.parents.len(), 3);
        // a hit moved out of the folder searched leaves; what cannot be read stays
        let out = [(root.join("c.txt"), PathBuf::from("/elsewhere/c.txt"))];
        let rows = refresh_rows(&entries, &parents, &out, &[], Some(root), |_, _| None);
        assert_eq!(rows.remap, [0, 1, GONE]);
    }
}
