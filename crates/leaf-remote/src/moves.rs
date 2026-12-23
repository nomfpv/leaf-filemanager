//! A move that cannot be one rename (between this PC and a server, between two servers, between two shares): copy, check,
//! and only then remove the source, file by file. The rules, for a reviewer:
//!
//! - a source file goes only after the file at its own target is there with the same size, and the source is still the file
//!   that was copied (size and time);
//! - a source folder goes only when everything in it did, and never with a recursive remove: whatever was not copied (a
//!   link, a refused name, a file that appeared meanwhile, one the listing left out) keeps its folder;
//! - nothing is replaced before it is sure that source and target are not the same folder under two addresses (the "copy"
//!   would be the source, and removing the source would remove both);
//! - a whole share is never an item;
//! - anything that fails, is skipped or is cancelled keeps its source, and is named.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use leaf_vfs::copy::{Conflict, Copy, MAX_DEPTH};
use leaf_vfs::{Fs, FsError, Kind, Meta, VPath, names};

/// Whether `v` is a share or export as a whole (`smb://host/share`), or above one. Never moved, renamed or deleted as an
/// item: that would be everything in it. (`file://server/share` is the same share by its Windows path.)
pub fn whole_share(v: &VPath) -> bool {
    let share = matches!(v.scheme(), "smb" | "nfs") || (v.scheme() == "file" && !v.authority().is_empty());
    share && v.path().split('/').filter(|s| !s.is_empty()).count() <= 1
}

/// The sentence for a change that was asked of a whole share.
pub const WHOLE_SHARE: &str = "This is a whole share. leaf does not move, rename or delete a share; open it and choose what is inside.";

/// One thing to move: `from` to the address `to` (not into it). `replace`: the answer to "there is one already".
#[derive(Debug, Clone)]
pub struct Item {
    pub from: VPath,
    pub to: VPath,
    pub replace: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Moved {
    /// Sources that arrived whole: files and folders, a folder standing for everything in it. Removed already when the
    /// move was asked to remove them; otherwise these, and only these, may be removed.
    pub done: Vec<VPath>,
    /// Sources that stay, each with why.
    pub kept: Vec<(VPath, String)>,
    pub cancelled: bool,
}

pub struct Move<'a> {
    pub from_fs: &'a dyn Fs,
    pub to_fs: &'a dyn Fs,
    /// Remove each source once it is checked. Off for this PC's files: the caller puts `Moved::done` in the Trash.
    pub remove: bool,
    pub cancelled: &'a dyn Fn() -> bool,
    /// The file being copied and the bytes copied so far in all.
    pub progress: &'a mut dyn FnMut(&VPath, u64),
    /// Called with each part file before it gets its name (downloads are marked there).
    pub on_written: &'a mut dyn FnMut(&VPath),
}

struct Run {
    out: Moved,
    bytes: u64,
    /// Targets written by this move (a target that takes `a` and `A` for one name must not replace one with the other).
    written: HashSet<String>,
    /// Whether two folders are one and the same, once asked.
    same: HashMap<(VPath, VPath), bool>,
}

impl Move<'_> {
    pub fn run(mut self, items: &[Item]) -> Moved {
        let mut run = Run { out: Moved::default(), bytes: 0, written: HashSet::new(), same: HashMap::new() };
        for item in items {
            if (self.cancelled)() {
                run.out.cancelled = true;
            }
            if run.out.cancelled {
                break;
            }
            let why = if whole_share(&item.from) {
                Some(WHOLE_SHARE)
            } else if item.from.scheme() == item.to.scheme() && item.from.authority() == item.to.authority() && item.to.starts_with(&item.from) {
                Some("a folder cannot go into itself")
            } else {
                None
            };
            match why {
                Some(why) => run.out.kept.push((item.from.clone(), why.into())),
                None => {
                    self.node(&mut run, &item.from, &item.to, item.replace, 0);
                }
            }
        }
        run.out
    }

    /// Moves one file or folder; `true` when all of it arrived (and, with `remove`, is gone from the source).
    fn node(&mut self, run: &mut Run, from: &VPath, to: &VPath, replace: bool, depth: usize) -> bool {
        if (self.cancelled)() {
            run.out.cancelled = true;
        }
        if run.out.cancelled {
            return false;
        }
        let r = match self.from_fs.stat(from) {
            Ok(m) => match m.kind {
                Kind::Link => Err("it is a link, which is not copied".to_string()),
                Kind::File => self.file(run, from, &m, to, replace),
                Kind::Dir => return self.dir(run, from, to, replace, depth),
            },
            Err(e) => Err(e.to_string()),
        };
        match r {
            Ok(()) => {
                run.out.done.push(from.clone());
                true
            }
            Err(why) => {
                if !run.out.cancelled {
                    run.out.kept.push((from.clone(), why));
                }
                false
            }
        }
    }

    fn file(&mut self, run: &mut Run, from: &VPath, before: &Meta, to: &VPath, replace: bool) -> Result<(), String> {
        let text = |e: FsError| e.to_string();
        let (target, replaces) = match self.to_fs.stat(to) {
            Err(FsError::NotFound) => (to.clone(), false),
            Err(e) => return Err(text(e)),
            Ok(_) if !replace || run.written.contains(&to.path().to_lowercase()) => (self.free_name(to).map_err(text)?, false),
            Ok(t) if t.kind != Kind::File => return Err("a folder or a link has this name there".into()),
            Ok(_) => {
                self.not_the_same_folder(run, from, to)?;
                (to.clone(), true)
            }
        };
        let (base, cancelled) = (run.bytes, self.cancelled);
        let progress = &mut *self.progress;
        let mut on_progress = |p: &leaf_vfs::copy::Progress| progress(p.file, base + p.bytes_done);
        // (a file that appeared at the target meanwhile: not overwritten, not renamed around; the source stays)
        let mut on_conflict = |_: &VPath, _: &Meta| if replaces { Conflict::Replace } else { Conflict::Cancel };
        let mut copy = Copy::new(self.from_fs, self.to_fs, cancelled, &mut on_progress, &mut on_conflict);
        copy.on_written = Some(&mut *self.on_written);
        let report = match copy.run(from, &target) {
            Ok(r) => r,
            Err(FsError::Cancelled) if cancelled() => {
                run.out.cancelled = true;
                return Err("cancelled".into());
            }
            Err(FsError::Cancelled) => return Err("a file with this name appeared there meanwhile".into()),
            Err(e) => return Err(text(e)),
        };
        if report.files != 1 || !report.skipped.is_empty() || !report.refused.is_empty() {
            return Err("it was not copied".into());
        }
        run.bytes += report.bytes;
        run.written.insert(target.path().to_lowercase());
        // the check: the copy is there in full, and the source is still what was copied
        let there = self.to_fs.stat(&target).map_err(|e| format!("the copy could not be checked: {e}"))?;
        if there.kind != Kind::File || there.size != before.size || report.bytes != before.size {
            return Err(format!("the copy has {} of {} bytes", there.size, before.size));
        }
        let now = self.from_fs.stat(from).map_err(text)?;
        if now.kind != Kind::File || now.size != before.size || now.modified_ms != before.modified_ms {
            return Err("it changed while it was copied".into());
        }
        if self.remove {
            self.from_fs.remove(from, false).map_err(|e| format!("copied, but not removed here: {e}"))?;
        }
        Ok(())
    }

    fn dir(&mut self, run: &mut Run, from: &VPath, to: &VPath, replace: bool, depth: usize) -> bool {
        let keep = |run: &mut Run, why: String| {
            run.out.kept.push((from.clone(), why));
            false
        };
        if depth >= MAX_DEPTH {
            return keep(run, "the folders go too deep".into());
        }
        let to = match self.to_fs.stat(to) {
            Ok(t) if t.is_dir() => to.clone(),
            Ok(_) if replace => return keep(run, "a file has this name there".into()),
            Ok(_) => match self.free_name(to) {
                Ok(free) => match self.to_fs.mkdir(&free) {
                    Ok(()) => free,
                    Err(e) => return keep(run, e.to_string()),
                },
                Err(e) => return keep(run, e.to_string()),
            },
            Err(FsError::NotFound) => match self.to_fs.mkdir(to) {
                Ok(()) => to.clone(),
                Err(e) => return keep(run, e.to_string()),
            },
            Err(e) => return keep(run, e.to_string()),
        };
        let listed = match self.list(from) {
            Ok(l) => l,
            Err(e) => return keep(run, e.to_string()),
        };
        let start = run.out.done.len();
        let mut all = true;
        for name in &listed {
            match (names::address_child(from, name), names::target_child(&to, name)) {
                (Ok(s), Ok(d)) => all &= self.node(run, &s, &d, replace, depth + 1),
                (Err(why), _) | (_, Err(why)) => {
                    run.out.kept.push((from.clone(), format!("{name}: {why}")));
                    all = false;
                }
            }
        }
        if !all || run.out.cancelled {
            return false;
        }
        // nothing came into it since it was listed; with `remove` the folder is removed only while empty
        let r = if self.remove {
            self.from_fs.remove(from, false)
        } else {
            self.list(from).and_then(|now| if now.iter().all(|n| listed.contains(n)) { Ok(()) } else { Err(FsError::NotEmpty) })
        };
        if let Err(e) = r {
            return keep(run, format!("the folder stays: {e}"));
        }
        run.out.done.truncate(start);
        run.out.done.push(from.clone());
        true
    }

    fn list(&self, dir: &VPath) -> Result<Vec<String>, FsError> {
        let mut names = Vec::new();
        self.from_fs.list(dir, 1024, self.cancelled, &mut |b| names.extend(b.into_iter().map(|e| e.name.to_string())))?;
        Ok(names)
    }

    /// Before the file at `to` is replaced by the one at `from`: makes a folder in `to`'s folder and looks for it in
    /// `from`'s. Found (or it cannot be told): the two are one folder, and nothing is done.
    fn not_the_same_folder(&self, run: &mut Run, from: &VPath, to: &VPath) -> Result<(), String> {
        static N: AtomicU64 = AtomicU64::new(0);
        let (Some(a), Some(b)) = (from.parent(), to.parent()) else { return Err("it has no folder".into()) };
        let same = match run.same.get(&(a.clone(), b.clone())) {
            Some(&s) => s,
            None => {
                let probe = format!(".leaf-probe-{:x}-{:x}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
                self.to_fs.mkdir(&b.join(&probe)).map_err(|e| e.to_string())?;
                let seen = self.from_fs.stat(&a.join(&probe));
                let _ = self.to_fs.remove(&b.join(&probe), false);
                let s = !matches!(seen, Err(FsError::NotFound));
                run.same.insert((a, b), s);
                s
            }
        };
        if same { Err("source and target are the same folder".into()) } else { Ok(()) }
    }

    fn free_name(&self, to: &VPath) -> Result<VPath, FsError> {
        let parent = to.parent().ok_or(FsError::Denied)?;
        let name = to.name();
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name, ""),
        };
        for n in 2..10_000 {
            let cand = parent.join(&format!("{stem} ({n}){ext}"));
            match self.to_fs.stat(&cand) {
                Err(FsError::NotFound) => return Ok(cand),
                Err(e) => return Err(e),
                Ok(_) => {}
            }
        }
        Err(FsError::Exists)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::Arc;

    use leaf_vfs::{Caps, Entry, LocalFs, MemFs, MetaChange, WriteOpts, WriteSink};

    use super::*;

    /// A server that fails the write of `bad*` files, or takes only two bytes of `short*` files and says nothing.
    struct Flaky(Arc<MemFs>);

    struct Short(Box<dyn WriteSink>, usize);

    impl Write for Short {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let n = b.len().min(self.1);
            self.0.write_all(&b[..n])?;
            self.1 -= n;
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    impl WriteSink for Short {
        fn finish(self: Box<Self>) -> Result<(), FsError> {
            self.0.finish()
        }
    }

    impl Fs for Flaky {
        fn caps(&self) -> Caps {
            self.0.caps()
        }
        fn list(&self, d: &VPath, n: usize, c: &dyn Fn() -> bool, f: &mut dyn FnMut(Vec<Entry>)) -> Result<usize, FsError> {
            self.0.list(d, n, c, f)
        }
        fn stat(&self, p: &VPath) -> Result<Meta, FsError> {
            self.0.stat(p)
        }
        fn open_read(&self, p: &VPath, o: u64) -> Result<Box<dyn Read + Send>, FsError> {
            self.0.open_read(p, o)
        }
        fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn WriteSink>, FsError> {
            if p.name().contains("bad") {
                return Err(FsError::Denied);
            }
            let w = self.0.open_write(p, o)?;
            Ok(if p.name().contains("short") { Box::new(Short(w, 2)) } else { w })
        }
        fn mkdir(&self, p: &VPath) -> Result<(), FsError> {
            self.0.mkdir(p)
        }
        fn rename(&self, a: &VPath, b: &VPath, r: bool) -> Result<(), FsError> {
            self.0.rename(a, b, r)
        }
        fn remove(&self, p: &VPath, r: bool) -> Result<(), FsError> {
            self.0.remove(p, r)
        }
        fn set_meta(&self, p: &VPath, m: &MetaChange) -> Result<(), FsError> {
            self.0.set_meta(p, m)
        }
    }

    fn at(p: &str) -> VPath {
        VPath::parse(&format!("mem://move/{p}")).unwrap()
    }

    fn tree() -> Arc<MemFs> {
        let fs = Arc::new(MemFs::new());
        for d in ["src", "src/d", "src/d/sub", "dst"] {
            fs.put_dir(&at(d), 1);
        }
        for f in ["src/d/a", "src/d/sub/b", "src/d/sub/bad", "src/d/short"] {
            fs.put_file(&at(f), b"1234".to_vec(), 1);
        }
        fs
    }

    fn go(from: &dyn Fs, to: &dyn Fs, items: &[Item], remove: bool, cancelled: &dyn Fn() -> bool) -> Moved {
        Move { from_fs: from, to_fs: to, remove, cancelled, progress: &mut |_, _| {}, on_written: &mut |_| {} }.run(items)
    }

    fn there(fs: &dyn Fs, p: &VPath) -> bool {
        fs.stat(p).is_ok()
    }

    #[test]
    fn move_keeps_what_did_not_arrive_and_its_folders() {
        let fs = tree();
        let to = Flaky(fs.clone());
        let item = Item { from: at("src/d"), to: at("dst/d"), replace: false };
        let r = go(&*fs, &to, &[item], true, &|| false);
        // the failing and the short file stay, with their folders; the others are gone
        for kept in ["src/d", "src/d/sub", "src/d/sub/bad", "src/d/short"] {
            assert!(there(&*fs, &at(kept)), "{kept}");
        }
        assert!(!there(&*fs, &at("src/d/a")) && !there(&*fs, &at("src/d/sub/b")));
        assert!(there(&*fs, &at("dst/d/a")) && there(&*fs, &at("dst/d/sub/b")));
        assert_eq!(r.done.len(), 2);
        assert_eq!(r.kept.len(), 2);
        assert!(r.kept.iter().any(|(v, why)| v.name() == "short" && why.contains("2 of 4")));
    }

    #[test]
    fn move_cancelled_keeps_the_source() {
        let fs = tree();
        let r = go(&*fs, &*fs, &[Item { from: at("src/d"), to: at("dst/d"), replace: false }], true, &|| true);
        assert!(r.cancelled && r.done.is_empty());
        assert!(there(&*fs, &at("src/d/a")) && !there(&*fs, &at("dst/d")));
    }

    #[test]
    fn move_merged_into_a_folder_checks_each_file() {
        let fs = tree();
        // the target holds other files already, and one of the same name
        for f in ["dst/d/other", "dst/d/a"] {
            fs.put_dir(&at("dst/d"), 1);
            fs.put_file(&at(f), b"old!!!!!!!!!".to_vec(), 1);
        }
        let to = Flaky(fs.clone());
        let r = go(&*fs, &to, &[Item { from: at("src/d"), to: at("dst/d"), replace: false }], true, &|| false);
        // (kept both: the old file is untouched, the new one beside it)
        assert_eq!(fs.stat(&at("dst/d/a")).unwrap().size, 12);
        assert_eq!(fs.stat(&at("dst/d/a (2)")).unwrap().size, 4);
        assert!(there(&*fs, &at("src/d/short")) && !r.done.contains(&at("src/d")));
    }

    #[test]
    fn move_onto_itself_under_another_address_removes_nothing() {
        let fs = tree();
        // `two` is the same tree as `move`, as a second address of one server would be
        let other = VPath::parse("mem://two/src/d/a").unwrap();
        let same = MemTwo(fs.clone());
        let r = go(&*fs, &same, &[Item { from: at("src/d/a"), to: other, replace: true }], true, &|| false);
        assert!(r.done.is_empty() && r.kept[0].1.contains("same folder"));
        assert_eq!(fs.stat(&at("src/d/a")).unwrap().size, 4);
    }

    /// The same tree reached under another authority.
    struct MemTwo(Arc<MemFs>);

    impl MemTwo {
        fn p(&self, v: &VPath) -> VPath {
            at(v.path().trim_start_matches('/'))
        }
    }

    impl Fs for MemTwo {
        fn caps(&self) -> Caps {
            self.0.caps()
        }
        fn list(&self, d: &VPath, n: usize, c: &dyn Fn() -> bool, f: &mut dyn FnMut(Vec<Entry>)) -> Result<usize, FsError> {
            self.0.list(&self.p(d), n, c, f)
        }
        fn stat(&self, p: &VPath) -> Result<Meta, FsError> {
            self.0.stat(&self.p(p))
        }
        fn open_read(&self, p: &VPath, o: u64) -> Result<Box<dyn Read + Send>, FsError> {
            self.0.open_read(&self.p(p), o)
        }
        fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn WriteSink>, FsError> {
            self.0.open_write(&self.p(p), o)
        }
        fn mkdir(&self, p: &VPath) -> Result<(), FsError> {
            self.0.mkdir(&self.p(p))
        }
        fn rename(&self, a: &VPath, b: &VPath, r: bool) -> Result<(), FsError> {
            self.0.rename(&self.p(a), &self.p(b), r)
        }
        fn remove(&self, p: &VPath, r: bool) -> Result<(), FsError> {
            self.0.remove(&self.p(p), r)
        }
        fn set_meta(&self, p: &VPath, m: &MetaChange) -> Result<(), FsError> {
            self.0.set_meta(&self.p(p), m)
        }
    }

    #[test]
    fn move_from_this_pc_leaves_removing_to_the_caller() {
        let dir = std::env::temp_dir().join(format!("leaf-move-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d").join("a"), b"1234").unwrap();
        std::fs::write(dir.join("d").join("bad"), b"1234").unwrap();
        std::fs::write(dir.join("ok"), b"1234").unwrap();
        let fs = tree();
        let to = Flaky(fs.clone());
        let from = |n: &str| LocalFs::address(&dir.join(n));
        let r = go(&LocalFs, &to, &[Item { from: from("d"), to: at("dst/d"), replace: false }, Item { from: from("ok"), to: at("dst/ok"), replace: false }], false, &|| false);
        // the folder with a failed file is not offered for removal, its good file is; nothing was removed here
        assert_eq!(r.done, [from("d").join("a"), from("ok")]);
        assert!(dir.join("d").join("a").exists() && dir.join("ok").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn move_never_takes_a_whole_share() {
        for (a, whole) in [("smb://h/share", true), ("smb://h/", true), ("nfs://h/export", true), ("smb://h/share/x", false), ("file://h/share", true), ("file:///C:", false), ("sftp://h/x", false)] {
            assert_eq!(whole_share(&VPath::parse(a).unwrap()), whole, "{a}");
        }
        let fs = tree();
        let share = VPath::parse("smb://h/share").unwrap();
        let r = go(&*fs, &*fs, &[Item { from: share, to: at("dst/share"), replace: false }], true, &|| false);
        assert_eq!(r.kept[0].1, WHOLE_SHARE);
    }
}
