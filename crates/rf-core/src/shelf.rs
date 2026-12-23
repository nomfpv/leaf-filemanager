//! The shelf: a staging list of items collected from different folders, to copy/move/delete
//! them together later (Files' "Shelf pane"). Ordered, unique (case-insensitive on Windows).

use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone)]
pub struct Shelf {
    items: Vec<PathBuf>,
}

fn key(p: &Path) -> String {
    crate::pathkey::path_key(p)
}

impl Shelf {
    pub fn items(&self) -> &[PathBuf] {
        &self.items
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn contains(&self, p: &Path) -> bool {
        let k = key(p);
        self.items.iter().any(|i| key(i) == k)
    }
    /// Adds paths not already on the shelf; returns how many were added.
    pub fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> usize {
        let before = self.items.len();
        for p in paths {
            if !self.contains(&p) {
                self.items.push(p);
            }
        }
        self.items.len() - before
    }
    pub fn remove(&mut self, p: &Path) {
        let k = key(p);
        self.items.retain(|i| key(i) != k);
    }
    /// Drops items that no longer exist (moved/deleted elsewhere). Blocking (stats each item).
    pub fn prune_missing(&mut self) {
        self.items.retain(|p| p.exists());
    }
    pub fn clear(&mut self) {
        self.items.clear();
    }
    /// After renames and moves (old and new path): the items stay on the shelf under their new place, those inside a moved folder
    /// too. `moved_off`: the items a "Move here" from the shelf is taking and its folder; what arrived there goes off the shelf.
    /// Returns whether anything changed.
    pub fn follow(&mut self, moves: &[(PathBuf, PathBuf)], moved_off: Option<(&[PathBuf], &Path)>) -> bool {
        let mut changed = false;
        let mut now: Vec<PathBuf> = Vec::with_capacity(self.items.len());
        for item in std::mem::take(&mut self.items) {
            let item = match crate::pathkey::after_moves(&item, moves) {
                Some(to) => {
                    changed = true;
                    if moved_off.is_some_and(|(taken, dest)| to.parent().is_some_and(|d| key(d) == key(dest)) && taken.iter().any(|t| key(t) == key(&item))) {
                        continue;
                    }
                    to
                }
                None => item,
            };
            if !now.iter().any(|i| key(i) == key(&item)) {
                now.push(item);
            }
        }
        self.items = now;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(not(windows), ignore = "Windows paths: case and drive letters count; the Linux twin is case_counts_on_linux")]
    fn unique_ordered() {
        let mut s = Shelf::default();
        assert_eq!(s.add([PathBuf::from(r"C:\a.txt"), PathBuf::from(r"C:\B")]), 2);
        assert_eq!(s.add([PathBuf::from(r"c:\A.TXT"), PathBuf::from(r"C:\c")]), 1);
        assert_eq!(s.items(), &[PathBuf::from(r"C:\a.txt"), PathBuf::from(r"C:\B"), PathBuf::from(r"C:\c")]);
        s.remove(Path::new(r"c:\b"));
        assert_eq!(s.len(), 2);
        assert!(s.follow(&[(PathBuf::from(r"C:\c"), PathBuf::from(r"D:\c"))], None));
        assert!(s.contains(Path::new(r"d:\C")));
    }

    #[cfg(not(windows))]
    #[test]
    fn case_counts_on_linux() {
        let mut s = Shelf::default();
        assert_eq!(s.add([PathBuf::from("/w/a.txt"), PathBuf::from("/w/A.TXT")]), 2);
        assert_eq!(s.add([PathBuf::from("/w/a.txt")]), 0);
        s.follow(&[(PathBuf::from("/w/a.txt"), PathBuf::from("/v/a.txt"))], None);
        assert!(s.contains(Path::new("/v/a.txt")) && !s.contains(Path::new("/v/A.txt")));
    }

    #[test]
    fn follows_renames_and_drops_what_was_moved_off() {
        let at = |p: &[&str]| p.iter().collect::<PathBuf>();
        let mut s = Shelf::default();
        s.add([at(&["w", "dir", "a"]), at(&["w", "b"]), at(&["w", "c"])]);
        assert!(s.follow(&[(at(&["w", "dir"]), at(&["w", "dir2"]))], None));
        assert_eq!(s.items(), &[at(&["w", "dir2", "a"]), at(&["w", "b"]), at(&["w", "c"])]);
        let taken = [at(&["w", "b"])];
        assert!(s.follow(&[(at(&["w", "b"]), at(&["v", "b"]))], Some((&taken, &at(&["v"])))));
        assert_eq!(s.items(), &[at(&["w", "dir2", "a"]), at(&["w", "c"])]);
        assert!(!s.follow(&[(at(&["x"]), at(&["y"]))], None));
    }
}
