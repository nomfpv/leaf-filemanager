//! Linux backend of rf_win::nameindex. Status: REAL (a simple name index: per folder, its children's names)
//!
//! An [`Index`] holds, for a root, every folder it walked and the names inside it (name + is-folder). The walk is cancellable,
//! stays on the root's device, does not follow links, leaves out the folders in [`default_excluded_names`], the user's
//! exclusion list and any folder holding a `CACHEDIR.TAG` (the folder itself is listed, its inside is not). The index saves to a
//! plain file and loads back; [`Index::refresh_dir`] lists one folder again (what inotify reported).
//!
//! A home folder easily holds millions of names, so they lie compressed in memory: blocks of the saved file's own text, in the order of
//! the paths ([`Block`]). A search unpacks one block after the other; a change rewrites the blocks it touches.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::io::{BufRead, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Folders left out of the index (their names lowercase): caches, version-control internals, build and package stores. They hold
/// most of a home folder's entries and are rarely searched; a search started inside one walks the disk.
const SKIP_NAMES: &[&str] = &[".cache", "node_modules", ".git", "__pycache__", ".cargo", ".rustup", ".gradle", ".npm", "lost+found", "proc", "sys"];

/// Folders the user left out (Settings, Search), as given.
static USER_SKIP: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

/// Sets the folders the user leaves out of the index.
pub fn set_excluded(dirs: &[PathBuf]) {
    let v = dirs.iter().map(|d| PathBuf::from(d.to_string_lossy().trim_end_matches('/'))).collect();
    if let Ok(mut g) = USER_SKIP.write() {
        *g = v;
    }
}

/// The built-in exclusions, for showing them.
pub fn default_excluded_names() -> &'static [&'static str] {
    SKIP_NAMES
}

/// Whether a folder's inside stays out of the index.
pub fn skipped(dir: &Path) -> bool {
    if let Some(name) = dir.file_name().map(|n| n.to_string_lossy().to_lowercase())
        && SKIP_NAMES.contains(&name.as_str())
    {
        return true;
    }
    if USER_SKIP.read().map(|u| u.iter().any(|x| x == dir)).unwrap_or(false) {
        return true;
    }
    // a cache folder says so: https://bford.info/cachedir/
    dir.join("CACHEDIR.TAG").exists()
}

/// The children of one folder, as they stand in the saved file: per child `d` (folder) or `f`, its name and a line end.
#[derive(Debug, Default, Clone)]
struct Kids(Box<[u8]>);

/// Name and whether it is a folder, of every child in `lines`.
fn children(lines: &[u8]) -> impl Iterator<Item = (&OsStr, bool)> {
    lines.split(|&c| c == b'\n').filter_map(|l| l.split_first()).map(|(&tag, name)| (OsStr::from_bytes(name), tag == b'd'))
}

impl Kids {
    fn folders(&self) -> impl Iterator<Item = &OsStr> {
        children(&self.0).filter(|(_, dir)| *dir).map(|(n, _)| n)
    }
}

/// The folders in a block's text, each with its children's lines.
fn folders_in(mut text: &[u8]) -> impl Iterator<Item = (&Path, &[u8])> {
    std::iter::from_fn(move || {
        let head = text.iter().position(|&c| c == b'\n')?;
        let path = Path::new(OsStr::from_bytes(text.get(1..head)?));
        let body = &text[head + 1..];
        let mut end = 0;
        while end < body.len() && body[end] != b'D' {
            end += body[end..].iter().position(|&c| c == b'\n').map_or(body.len() - end, |n| n + 1);
        }
        text = &body[end..];
        Some((path, &body[..end]))
    })
}

/// Text in one block before a new one starts (a folder is never split).
const BLOCK: usize = 256 * 1024;

/// Some folders after each other: the saved file's text, compressed.
#[derive(Debug)]
struct Block {
    first: Box<Path>,
    packed: Box<[u8]>,
    text: usize,
    entries: usize,
}

impl Block {
    fn unpack(&self) -> Vec<u8> {
        // (made by this process: it unpacks)
        zstd::bulk::decompress(&self.packed, self.text).unwrap_or_default()
    }
}

/// Makes blocks of folders that come in order.
#[derive(Default)]
struct Packer {
    blocks: Vec<Block>,
    first: Option<Box<Path>>,
    text: Vec<u8>,
    entries: usize,
}

impl Packer {
    fn add(&mut self, dir: &Path, kids: &[u8]) {
        if self.first.is_none() {
            self.first = Some(dir.into());
        }
        self.text.push(b'D');
        self.text.extend_from_slice(dir.as_os_str().as_bytes());
        self.text.push(b'\n');
        self.text.extend_from_slice(kids);
        self.entries += kids.iter().filter(|&&c| c == b'\n').count();
        if self.text.len() >= BLOCK {
            self.close();
        }
    }

    fn close(&mut self) {
        let Some(first) = self.first.take() else { return };
        // (packing into memory fails only without memory)
        let packed = zstd::bulk::compress(&self.text, 3).unwrap_or_default().into_boxed_slice();
        self.blocks.push(Block { first, packed, text: self.text.len(), entries: std::mem::take(&mut self.entries) });
        self.text.clear();
    }

    fn done(mut self) -> Vec<Block> {
        self.close();
        self.blocks
    }
}

#[derive(Debug, Default)]
pub struct Index {
    pub root: PathBuf,
    /// In the order of the paths, which is also the order of a walk that takes the names in order.
    blocks: Vec<Block>,
}

/// Changes on their way into the blocks: a folder's new children, or `None` when it is gone.
type Edits = BTreeMap<PathBuf, Option<Kids>>;

fn list(dir: &Path) -> Option<Kids> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut names: Vec<(std::ffi::OsString, bool)> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name();
        if name.as_bytes().contains(&b'\n') {
            continue;
        }
        // file_type does not follow links: a link to a folder is a plain entry
        names.push((name, e.file_type().map(|t| t.is_dir()).unwrap_or(false)));
    }
    names.sort_unstable();
    let mut v = Vec::with_capacity(names.iter().map(|(n, _)| n.len() + 2).sum());
    for (name, is_dir) in names {
        v.push(if is_dir { b'd' } else { b'f' });
        v.extend_from_slice(name.as_bytes());
        v.push(b'\n');
    }
    Some(Kids(v.into_boxed_slice()))
}

/// Walks `root` in the order of the paths; false when cancelled or the root cannot be read.
fn walk(root: &Path, dev: u64, cancel: &AtomicBool, enter: &mut dyn FnMut(&Path), found: &mut dyn FnMut(PathBuf, Kids)) -> bool {
    let mut todo = vec![root.to_path_buf()];
    let mut n = 0u32;
    while let Some(d) = todo.pop() {
        n = n.wrapping_add(1);
        if n % 64 == 0 && cancel.load(Ordering::Relaxed) {
            return false;
        }
        enter(&d);
        let Some(kids) = list(&d) else {
            if d == root {
                return false;
            }
            continue;
        };
        let at = todo.len();
        for name in kids.folders() {
            let p = d.join(name);
            if enterable(&p, dev) {
                todo.push(p);
            }
        }
        // (the first name is taken first)
        todo[at..].reverse();
        found(d, kids);
    }
    true
}

/// Whether the walk goes into a folder: not left out, and on the root's device.
fn enterable(p: &Path, dev: u64) -> bool {
    !skipped(p) && std::fs::symlink_metadata(p).map(|m| m.dev() == dev).unwrap_or(false)
}

impl Index {
    /// Walks `root`; `None` when cancelled or the root cannot be read. `enter` hears of every folder before it is listed.
    pub fn build(root: &Path, cancel: &AtomicBool, enter: &mut dyn FnMut(&Path)) -> Option<Index> {
        let dev = std::fs::metadata(root).ok()?.dev();
        let mut out = Packer::default();
        walk(root, dev, cancel, enter, &mut |d, kids| out.add(&d, &kids.0)).then(|| Index { root: root.to_path_buf(), blocks: out.done() })
    }

    /// Which block holds `dir`, if any does.
    fn block_of(&self, dir: &Path) -> Option<usize> {
        self.blocks.partition_point(|b| *b.first <= *dir).checked_sub(1)
    }

    /// The known children of `dir`.
    fn known(&self, dir: &Path) -> Option<Kids> {
        let text = self.blocks[self.block_of(dir)?].unpack();
        folders_in(&text).find(|(d, _)| *d == dir).map(|(_, k)| Kids(k.into()))
    }

    /// Marks `dir` and what is below it as gone.
    fn drop_tree(&self, dir: &Path, edits: &mut Edits) {
        for (_, e) in edits.range_mut(dir.to_path_buf()..).take_while(|(d, _)| d.starts_with(dir)) {
            *e = None;
        }
        for b in &self.blocks[self.block_of(dir).unwrap_or(0)..] {
            if *b.first > *dir && !b.first.starts_with(dir) {
                break;
            }
            for (d, _) in folders_in(&b.unpack()).filter(|(d, _)| d.starts_with(dir)) {
                edits.insert(d.to_path_buf(), None);
            }
        }
    }

    /// Takes changes in: `listed` folders are listed again, and what is known below the `replaced` ones is of another folder of that
    /// name. New sub-folders are walked, gone ones dropped.
    pub fn refresh(&mut self, listed: &HashSet<PathBuf>, replaced: &HashSet<PathBuf>, cancel: &AtomicBool, enter: &mut dyn FnMut(&Path)) {
        let dev = std::fs::metadata(&self.root).map(|m| m.dev()).unwrap_or(0);
        let mut edits = Edits::new();
        for d in replaced {
            self.drop_tree(d, &mut edits);
        }
        for dir in listed {
            // (a folder that is not known is new: its parent's turn walks it)
            let Some(old) = edits.get(dir).cloned().unwrap_or_else(|| self.known(dir)) else { continue };
            let Some(kids) = list(dir) else {
                self.drop_tree(dir, &mut edits);
                continue;
            };
            let (was, now): (HashSet<&OsStr>, HashSet<&OsStr>) = (old.folders().collect(), kids.folders().collect());
            for g in was.difference(&now) {
                self.drop_tree(&dir.join(g), &mut edits);
            }
            let fresh: Vec<PathBuf> = kids.folders().map(|k| (k, dir.join(k))).filter(|(k, p)| !was.contains(k) || replaced.contains(p)).map(|(_, p)| p).collect();
            edits.insert(dir.clone(), Some(kids));
            for p in fresh.iter().filter(|p| enterable(p, dev)) {
                walk(p, dev, cancel, enter, &mut |d, kids| {
                    edits.insert(d, Some(kids));
                });
            }
        }
        self.settle(edits);
    }

    /// Writes changes into the blocks they belong to.
    fn settle(&mut self, edits: Edits) {
        let mut edits = edits.into_iter().peekable();
        if edits.peek().is_none() {
            return;
        }
        let old = std::mem::take(&mut self.blocks);
        let mut blocks: Vec<Block> = Vec::with_capacity(old.len() + 1);
        let mut old = old.into_iter().peekable();
        while let Some(b) = old.next() {
            let next = old.peek().map(|n| n.first.clone());
            let mine = |d: &PathBuf| next.as_ref().is_none_or(|n| **d < **n);
            if !edits.peek().is_some_and(|(d, _)| mine(d)) {
                blocks.push(b);
                continue;
            }
            let text = b.unpack();
            let mut out = Packer::default();
            for (d, kids) in folders_in(&text) {
                while let Some((e, k)) = edits.next_if(|(e, _)| **e < *d) {
                    if let Some(k) = k {
                        out.add(&e, &k.0);
                    }
                }
                match edits.next_if(|(e, _)| **e == *d) {
                    Some((_, Some(k))) => out.add(d, &k.0),
                    Some((_, None)) => {}
                    None => out.add(d, kids),
                }
            }
            while let Some((e, k)) = edits.next_if(|(e, _)| mine(e)) {
                if let Some(k) = k {
                    out.add(&e, &k.0);
                }
            }
            blocks.extend(out.done());
        }
        self.blocks = blocks;
    }

    /// Entries (files and folders) held.
    pub fn live(&self) -> usize {
        self.blocks.iter().map(|b| b.entries).sum()
    }

    /// Rough bytes in memory.
    pub fn memory(&self) -> usize {
        self.blocks.iter().map(|b| b.packed.len() + b.first.as_os_str().len() + std::mem::size_of::<Block>()).sum()
    }

    /// Whether the index can answer for `under`: not inside a folder that is left out, a link or another disk mounted below the root
    /// (those are listed but never entered).
    pub fn covers(&self, under: &Path) -> bool {
        if !under.starts_with(&self.root) {
            return false;
        }
        under == self.root || (!under.ancestors().take_while(|a| a.starts_with(&self.root) && *a != self.root.as_path()).any(skipped) && self.known(under).is_some())
    }

    /// Every entry under `under` (the root when `None`) whose name `ok` accepts; hidden (dot) names and what is inside hidden
    /// folders only with `include_hidden` (judged below `under`).
    pub fn matches(&self, under: Option<&Path>, include_hidden: bool, ok: &mut dyn FnMut(&str) -> bool, out: &mut dyn FnMut(PathBuf, &str) -> bool) {
        let under = under.unwrap_or(&self.root);
        for b in &self.blocks[self.block_of(under).unwrap_or(0)..] {
            if *b.first > *under && !b.first.starts_with(under) {
                break;
            }
            for (dir, kids) in folders_in(&b.unpack()) {
                let Ok(below) = dir.strip_prefix(under) else { continue };
                if !include_hidden && below.components().any(|c| c.as_os_str().as_bytes().first() == Some(&b'.')) {
                    continue;
                }
                for (k, _) in children(kids) {
                    if !include_hidden && k.as_bytes().first() == Some(&b'.') {
                        continue;
                    }
                    let name = k.to_string_lossy();
                    if ok(&name) && !out(dir.join(k), &name) {
                        return;
                    }
                }
            }
        }
    }

    /// Saves to `file` (written beside it, then renamed).
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        let tmp = file.with_extension("tmp");
        let mut w = std::fs::File::create(&tmp)?;
        w.write_all(b"leafidx 1\n")?;
        w.write_all(self.root.as_os_str().as_bytes())?;
        w.write_all(b"\n")?;
        for b in &self.blocks {
            w.write_all(&b.unpack())?;
        }
        drop(w);
        std::fs::rename(&tmp, file)
    }

    /// Loads a saved index of `root`; `None` when the file is missing, damaged, of another version or of another root.
    pub fn load(file: &Path, root: &Path) -> Option<Index> {
        let mut r = std::io::BufReader::with_capacity(1 << 18, std::fs::File::open(file).ok()?);
        let mut l: Vec<u8> = Vec::new();
        // the next line without its end; false at the end of the file
        let mut next = |l: &mut Vec<u8>| -> Option<bool> {
            l.clear();
            let n = r.read_until(b'\n', l).ok()?;
            if l.last() == Some(&b'\n') {
                l.pop();
            }
            Some(n > 0)
        };
        if !next(&mut l)? || l != b"leafidx 1" || !next(&mut l)? || l != root.as_os_str().as_bytes() {
            return None;
        }
        let mut out = Packer::default();
        let mut cur: Option<PathBuf> = None;
        let mut kids: Vec<u8> = Vec::new();
        while next(&mut l)? {
            match l.first() {
                None => {}
                Some(b'D') => {
                    let dir = Path::new(OsStr::from_bytes(&l[1..]));
                    if let Some(c) = cur.take() {
                        // (every lookup counts on the order)
                        if *c >= *dir {
                            return None;
                        }
                        out.add(&c, &kids);
                    }
                    kids.clear();
                    cur = Some(dir.to_path_buf());
                }
                Some(b'd' | b'f') => {
                    kids.extend_from_slice(&l);
                    kids.push(b'\n');
                }
                Some(_) => return None,
            }
        }
        if let Some(c) = cur {
            out.add(&c, &kids);
        }
        Some(Index { root: root.to_path_buf(), blocks: out.done() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_saves_loads_and_refreshes() {
        let root = std::env::temp_dir().join(format!("leaf-nameindex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(root.join(".hid")).unwrap();
        for f in ["one.txt", "a/two.txt", "a/b/three.md", "node_modules/x/skip.txt", ".hid/h.txt"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut ix = Index::build(&root, &cancel, &mut |_| {}).unwrap();
        let find = |ix: &Index, hidden: bool, want: &str| {
            let mut got = Vec::new();
            ix.matches(None, hidden, &mut |n| n.contains(want), &mut |p, _| {
                got.push(p);
                true
            });
            got
        };
        assert_eq!(find(&ix, false, ".txt").len(), 2);
        assert_eq!(find(&ix, true, ".txt").len(), 3);
        // the excluded folder is listed itself, its inside is not
        assert_eq!(find(&ix, false, "node_modules").len(), 1);
        assert!(find(&ix, false, "skip").is_empty());
        let file = root.join("idx.leafidx");
        ix.save(&file).unwrap();
        let back = Index::load(&file, &root).unwrap();
        assert_eq!(back.live(), ix.live());
        assert_eq!(find(&back, true, ""), find(&ix, true, ""));
        assert!(Index::load(&file, Path::new("/elsewhere")).is_none());
        std::fs::write(root.join("a/new.txt"), b"x").unwrap();
        std::fs::remove_dir_all(root.join("a/b")).unwrap();
        ix.refresh(&HashSet::from([root.join("a")]), &HashSet::new(), &cancel, &mut |_| {});
        assert_eq!(find(&ix, false, ".txt").len(), 3);
        assert!(find(&ix, false, "three").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Many blocks: the order, lookups at their edges, changes and searches below one folder.
    #[test]
    fn blocks_answer_like_plain_lists() {
        let root = PathBuf::from("/r");
        let mut out = Packer::default();
        let mut want: Vec<PathBuf> = Vec::new();
        let dirs: Vec<String> = (0..3000).map(|i| format!("d{i:05}")).collect();
        let top: Vec<u8> = dirs.iter().flat_map(|d| format!("d{d}\n").into_bytes()).collect();
        out.add(&root, &top);
        for d in &dirs {
            let kids: Vec<u8> = (0..20).flat_map(|k| format!("ffile-{k:02}-of-{d}.txt\n").into_bytes()).collect();
            out.add(&root.join(d), &kids);
            want.extend((0..20).map(|k| root.join(d).join(format!("file-{k:02}-of-{d}.txt"))));
        }
        let mut ix = Index { root: root.clone(), blocks: out.done() };
        assert!(ix.blocks.len() > 3, "{} blocks", ix.blocks.len());
        assert_eq!(ix.live(), 3000 * 21);
        let files = |ix: &Index, under: Option<&Path>| {
            let mut v = Vec::new();
            ix.matches(under, false, &mut |n| n.starts_with("file"), &mut |p, _| {
                v.push(p);
                true
            });
            v
        };
        assert_eq!(files(&ix, None), want);
        for d in &dirs {
            assert!(ix.known(&root.join(d)).is_some(), "{d}");
        }
        assert!(ix.known(&root.join("d00000x")).is_none());
        let edge = ix.blocks[1].first.to_path_buf();
        assert_eq!(files(&ix, Some(&edge)).len(), 20);
        // the first folder of a block goes, one with much in it comes before it, one after the last
        let big: Vec<u8> = (0..30000).flat_map(|k| format!("ffile-{k}\n").into_bytes()).collect();
        let before = PathBuf::from(format!("{}0", ix.blocks[2].first.display()));
        ix.settle(Edits::from([(edge.clone(), None), (before.clone(), Some(Kids(big.into()))), (root.join("z"), Some(Kids(b"flast\n".as_slice().into())))]));
        assert!(ix.known(&edge).is_none() && ix.known(&root.join("z")).is_some());
        assert_eq!(files(&ix, Some(&before)).len(), 30000);
        assert_eq!(ix.live(), 3000 * 21 - 20 + 30000 + 1);
        assert!(ix.blocks.windows(2).all(|w| w[0].first < w[1].first));
    }
}
