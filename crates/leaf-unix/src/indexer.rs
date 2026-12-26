//! Linux backend of rf_win::indexer. Status: REAL (a name index per root, kept fresh by inotify)
//!
//! [`start`] loads each root's saved index (searchable at once), walks the root again on its own thread (cancellable) and swaps the
//! fresh index in. The walk watches every folder it enters ([`crate::namewatch`]); every second the changed ones are listed again
//! ([`Index::refresh`]). Indexes are saved after a build and at most every ten minutes while they change, and when [`stop`]
//! runs. The files live in `dir` (the app passes `XDG_CACHE_HOME/leaf/index`). Folders in the exclusion list
//! ([`crate::nameindex`]) are not walked. Without an index, [`search`] answers `None` and the caller walks the disk.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};

use crate::nameindex::Index;
use crate::namewatch::{Changes, Watch};
use crate::search::Matcher;

// TYPE-COPY(rf-win src/indexer.rs:23)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Nothing usable yet: the first walk is running.
    Building,
    /// Searchable (a saved index may be refreshing behind it).
    Ready,
    /// The root couldn't be indexed.
    Failed,
}

struct Slot {
    root: PathBuf,
    file: PathBuf,
    index: RwLock<Option<Index>>,
    state: AtomicU8,
    changed_since_save: AtomicBool,
    /// The saved index is in use while the disk is walked again.
    behind: AtomicBool,
}

struct Service {
    slots: Vec<Arc<Slot>>,
    cancel: Arc<AtomicBool>,
}

static SERVICE: OnceLock<Mutex<Option<Service>>> = OnceLock::new();

fn service() -> &'static Mutex<Option<Service>> {
    SERVICE.get_or_init(|| Mutex::new(None))
}

fn file_for(dir: &Path, root: &Path) -> PathBuf {
    let tag: String = root.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
    dir.join(format!("{}.leafidx", tag.trim_matches('_')))
}

/// Indexes `roots`, saving the indexes in `dir`. Replaces a running set.
pub fn start(roots: Vec<PathBuf>, dir: PathBuf) {
    stop();
    let _ = std::fs::create_dir_all(&dir);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut slots = Vec::new();
    for root in roots {
        let slot = Arc::new(Slot {
            file: file_for(&dir, &root),
            root,
            index: RwLock::new(None),
            state: AtomicU8::new(State::Building as u8),
            changed_since_save: AtomicBool::new(false),
            behind: AtomicBool::new(false),
        });
        slots.push(slot);
    }
    for slot in &slots {
        let (slot, cancel) = (slot.clone(), cancel.clone());
        let _ = std::thread::Builder::new().name("leaf-indexer".into()).spawn(move || run(slot, cancel));
    }
    *service().lock() = Some(Service { slots, cancel });
}

/// Stops indexing (the indexes are dropped; saved files stay).
pub fn stop() {
    if let Some(s) = service().lock().take() {
        s.cancel.store(true, Ordering::Relaxed);
        for slot in &s.slots {
            save(slot);
        }
    }
}

fn save(slot: &Slot) {
    if !slot.changed_since_save.swap(false, Ordering::Relaxed) {
        return;
    }
    if let Some(ix) = slot.index.read().as_ref()
        && let Err(e) = ix.save(&slot.file)
    {
        log::info!("indexer: saving {}: {e}", slot.file.display());
    }
}

/// Gives memory freed in many small pieces back to the system: glibc keeps it otherwise, whoever in the program used it.
fn give_back_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: takes no pointers and may be called from any thread
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Brings `ix` up to date with what the watch saw.
fn apply(ix: &mut Index, ch: &Changes, watch: &mut Option<Watch>, cancel: &AtomicBool) {
    if let Some(w) = watch {
        w.new_walk();
    }
    ix.refresh(&ch.listed, &ch.replaced, cancel, &mut |p| {
        if let Some(w) = watch {
            w.add(p);
        }
    });
}

/// Walks the root and swaps the fresh index in; false when cancelled or the root cannot be read.
fn walk(slot: &Slot, watch: &mut Option<Watch>, cancel: &AtomicBool) -> bool {
    // what changes while walking (read as it goes: the system keeps only so many events)
    let mut ch = Changes::default();
    let mut n = 0u32;
    if let Some(w) = watch {
        w.new_walk();
    }
    let fresh = Index::build(&slot.root, cancel, &mut |p| {
        if let Some(w) = watch {
            w.add(p);
            n = n.wrapping_add(1);
            if n % 256 == 0 {
                w.read(&mut ch);
            }
        }
    });
    let Some(mut fresh) = fresh else { return false };
    if let Some(w) = watch {
        w.read(&mut ch);
    }
    apply(&mut fresh, &ch, watch, cancel);
    *slot.index.write() = Some(fresh);
    slot.behind.store(false, Ordering::Relaxed);
    slot.state.store(State::Ready as u8, Ordering::Relaxed);
    slot.changed_since_save.store(true, Ordering::Relaxed);
    save(slot);
    give_back_memory();
    true
}

/// At most this often an index is saved, and walked again after lost events.
const PAUSE: Duration = Duration::from_secs(600);

fn run(slot: Arc<Slot>, cancel: Arc<AtomicBool>) {
    if let Some(ix) = Index::load(&slot.file, &slot.root) {
        *slot.index.write() = Some(ix);
        slot.behind.store(true, Ordering::Relaxed);
        slot.state.store(State::Ready as u8, Ordering::Relaxed);
    }
    let mut watch = Watch::new().map_err(|e| log::warn!("indexer: no watch on {}: {e}", slot.root.display())).ok();
    if !walk(&slot, &mut watch, &cancel) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        slot.behind.store(false, Ordering::Relaxed);
        if slot.index.read().is_none() {
            slot.state.store(State::Failed as u8, Ordering::Relaxed);
            return;
        }
    }
    let (mut last_save, mut last_walk) = (Instant::now(), Instant::now());
    let mut lost = false;
    let mut last_tidy = Instant::now();
    while !cancel.load(Ordering::Relaxed) {
        let mut ch = Changes::default();
        for _ in 0..5 {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
            if let Some(w) = &mut watch {
                w.read(&mut ch);
            }
        }
        // (the index's own files, where they lie below the root)
        if let Some(own) = slot.file.parent() {
            ch.listed.remove(own);
        }
        lost |= ch.lost;
        if !ch.listed.is_empty() {
            if let Some(ix) = slot.index.write().as_mut() {
                apply(ix, &ch, &mut watch, &cancel);
            }
            slot.changed_since_save.store(true, Ordering::Relaxed);
        }
        if lost && last_walk.elapsed() > PAUSE {
            slot.behind.store(true, Ordering::Relaxed);
            lost = false;
            walk(&slot, &mut watch, &cancel);
            slot.behind.store(false, Ordering::Relaxed);
            last_walk = Instant::now();
        }
        if last_tidy.elapsed() > Duration::from_secs(60) {
            give_back_memory();
            last_tidy = Instant::now();
        }
        if last_save.elapsed() > PAUSE {
            save(&slot);
            last_save = Instant::now();
        }
    }
}

/// How long a search waits for an index that is being changed.
const SEARCH_WAIT: Duration = Duration::from_secs(2);

fn slot_for(under: &Path) -> Option<Arc<Slot>> {
    let g = service().lock();
    let s = g.as_ref()?;
    let slot = s.slots.iter().filter(|s| under.starts_with(&s.root)).max_by_key(|s| s.root.as_os_str().len())?.clone();
    (slot.state.load(Ordering::Relaxed) == State::Ready as u8).then_some(slot)
}

/// Whether the index that covers `under` is an older one still being brought up to date: what is newer is not in it yet.
pub fn behind(under: &Path) -> bool {
    let g = service().lock();
    let Some(s) = g.as_ref() else { return false };
    s.slots.iter().any(|s| s.behind.load(Ordering::Relaxed) && under.starts_with(&s.root))
}

/// Searches the index whose root holds `under`: `None` when no ready index covers it (search the disk then).
pub fn search(pattern: &str, under: &Path, include_hidden: bool, max: usize) -> Option<Vec<PathBuf>> {
    let slot = slot_for(under)?;
    let g = slot.index.try_read_for(SEARCH_WAIT)?;
    let ix = g.as_ref()?;
    if !ix.covers(under) {
        return None;
    }
    let m = Matcher::new(pattern);
    let mut found = Vec::new();
    ix.matches(Some(under), include_hidden, &mut |n| m.is_match(n), &mut |p, _| {
        found.push(p);
        found.len() < max
    });
    Some(found)
}

/// [`search`] with the best matches first: `rank` scores a matching name (None: not wanted); shallower paths first among equals.
pub fn search_ranked(pattern: &str, under: &Path, include_hidden: bool, max: usize, rank: &(dyn Fn(&str) -> Option<i32> + Sync)) -> Option<Vec<(i32, PathBuf)>> {
    let slot = slot_for(under)?;
    let g = slot.index.try_read_for(SEARCH_WAIT)?;
    let ix = g.as_ref()?;
    if !ix.covers(under) {
        return None;
    }
    let m = Matcher::new(pattern);
    let mut scored: Vec<(i32, PathBuf)> = Vec::new();
    let score = std::cell::Cell::new(0);
    ix.matches(
        Some(under),
        include_hidden,
        &mut |n| {
            if !m.is_match(n) {
                return false;
            }
            match rank(n) {
                Some(s) => {
                    score.set(s);
                    true
                }
                None => false,
            }
        },
        &mut |p, _| {
            scored.push((score.get(), p));
            true
        },
    );
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.components().count().cmp(&b.1.components().count())));
    scored.truncate(max);
    Some(scored)
}

/// (root, state, live entries, bytes in memory) per root.
pub fn status() -> Vec<(PathBuf, State, usize, usize)> {
    let g = service().lock();
    let Some(s) = g.as_ref() else { return Vec::new() };
    s.slots
        .iter()
        .map(|slot| {
            let state = match slot.state.load(Ordering::Relaxed) {
                x if x == State::Ready as u8 => State::Ready,
                x if x == State::Failed as u8 => State::Failed,
                _ => State::Building,
            };
            let (live, mem) = slot.index.try_read().and_then(|i| i.as_ref().map(|i| (i.live(), i.memory()))).unwrap_or((0, 0));
            (slot.root.clone(), state, live, mem)
        })
        .collect()
}

/// What is worth indexing: the home folder and the other fixed local disks (not the system folders, not network or removable
/// mounts: walking them would wake disks or hit the network).
pub fn local_roots() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    let home = dirs::home_dir();
    if let Some(h) = &home {
        v.push(h.clone());
    }
    for d in crate::drives::list_drives() {
        if d.kind != crate::drives::DriveKind::Fixed || d.root == Path::new("/") {
            continue;
        }
        if ["/usr", "/var", "/opt", "/srv", "/tmp", "/etc"].iter().any(|s| d.root.starts_with(s)) {
            continue;
        }
        if v.iter().any(|r| d.root.starts_with(r) || r.starts_with(&d.root)) {
            continue;
        }
        v.push(d.root);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All names of an index, in order.
    fn all(ix: &Index) -> Vec<PathBuf> {
        let mut v = Vec::new();
        ix.matches(None, true, &mut |_| true, &mut |p, _| {
            v.push(p);
            true
        });
        v.sort();
        v
    }

    #[test]
    fn the_watch_keeps_the_index_like_a_fresh_walk() {
        let root = std::env::temp_dir().join(format!("leaf-namewatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["a/b/c", "gone/x", "node_modules/m", "swap/old"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut w = Watch::new().unwrap();
        let mut entered = Vec::new();
        let mut ix = Index::build(&root, &cancel, &mut |p| {
            w.add(p);
            entered.push(p.to_path_buf());
        })
        .unwrap();
        assert!(entered.contains(&root.join("a/b/c")) && !entered.iter().any(|p| p.ends_with("m") || p.ends_with("node_modules")), "left-out folders are not watched");
        let mut watch = Some(w);
        let mut step = |ix: &mut Index, what: &str| {
            let mut ch = Changes::default();
            watch.as_mut().unwrap().read(&mut ch);
            assert!(!ch.lost && !ch.listed.is_empty(), "{what}: seen");
            apply(ix, &ch, &mut watch, &cancel);
            assert_eq!(all(ix), all(&Index::build(&root, &cancel, &mut |_| {}).unwrap()), "{what}");
        };
        std::fs::create_dir_all(root.join("new/deep/er")).unwrap();
        std::fs::write(root.join("new/deep/er/f.txt"), b"x").unwrap();
        std::fs::remove_dir_all(root.join("gone")).unwrap();
        step(&mut ix, "made and removed");
        std::fs::write(root.join("new/deep/er/later.txt"), b"x").unwrap();
        step(&mut ix, "a file in a folder made later");
        std::fs::rename(root.join("a/b"), root.join("new/moved")).unwrap();
        step(&mut ix, "a folder moved");
        std::fs::write(root.join("new/moved/c/in-moved.txt"), b"x").unwrap();
        step(&mut ix, "a file in a moved folder");
        std::fs::remove_dir_all(root.join("swap")).unwrap();
        std::fs::create_dir_all(root.join("swap/other")).unwrap();
        step(&mut ix, "another folder under the same name");
        std::fs::write(root.join("swap/other/f"), b"x").unwrap();
        step(&mut ix, "a file in it");
        let _ = std::fs::remove_dir_all(&root);
    }
}
