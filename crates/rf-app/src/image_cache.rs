//! Shared cache of shell icons and thumbnails. Misses are queued to rf-win's low-priority
//! worker pool; rows render a symbol fallback until the real image arrives.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::*;
use rf_core::Entry;
use leaf_sys::thumbs::{Bgra, Kind, Request, Response, ThumbPool, folder_has_own_icon, has_unique_icon};

enum Slot {
    Pending,
    Ready(Arc<RenderImage>),
    Failed,
}

pub struct ImageCache {
    pool: ThumbPool,
    map: HashMap<u64, Slot>,
    /// Thumbnails (and per-file icons): key → (last use, pixel bytes). Evicted least recently
    /// used first once over `THUMB_BUDGET`; generic icons are few and stay.
    thumb_use: HashMap<u64, (u64, usize)>,
    /// Running sum of `cost()` over `thumb_use`.
    thumb_cost: usize,
    /// How many of the `thumb_use` pictures are made (`Slot::Ready`): pending and failed slots are
    /// tracked and charged, but they are not pictures. What the settings page counts.
    thumb_ready: usize,
    tick: u64,
    /// Evicted images whose GPU atlas tiles must be released (see `release_evicted`).
    evicted: Vec<Arc<RenderImage>>,
    /// Pixel budget for thumbnails: Settings → Advanced → thumbnail cache (64 MB unless the user
    /// chose another). By bytes, not count: a 4K screen of small tiles shows hundreds at once (a
    /// count cap would evict on-screen images every frame), large tiles cost ~300 KB each.
    budget: usize,
    /// What the settings page shows about this cache (see `thumb_cache`).
    stats: Arc<crate::thumb_cache::CacheStats>,
    _task: Task<()>,
    _settings_sub: Subscription,
}

fn cost(bytes: usize) -> usize {
    rf_core::thumbcache::charge(bytes)
}
pub const ICON_PX: u32 = 32;

/// Takes back what `lookup` charged for a picture that was asked for and then dropped before it was made.
fn forget_pending(thumb_use: &mut HashMap<u64, (u64, usize)>, thumb_cost: &mut usize, key: u64) {
    if let Some((_, bytes)) = thumb_use.remove(&key) {
        *thumb_cost -= cost(bytes).min(*thumb_cost);
    }
}

/// The smallest picture size at which a folder shows what is in it (Explorer: from its medium icons up; the Grid's smallest tiles are
/// 64 px and the Cards' 96 px, the lists' rows far less).
const FOLDER_PREVIEW_MIN: u32 = 64;

/// The key of a file's picture. The preview pane's picture (made by the pool's urgent lane) has a key space of its own:
/// were it the list's key, a tile the list had already queued at the same size would answer the pane's request
/// "pending" and the pane would wait behind the list again (no size is shared today; this keeps it so).
fn file_picture_key(pane: bool, dir: &Path, name: &str, modified_ms: &impl Hash, size: u32) -> u64 {
    key_of(&[&(if pane { "pane" } else { "thumb" }), &dir, &name, modified_ms, &size])
}

/// Pictures turned in this run, and how often each. A turn keeps the file's time on Linux, and often its size, so without this
/// the key of its picture stays what it was and the unturned one is shown until leaf is started again.
static TURNED: std::sync::LazyLock<std::sync::Mutex<HashMap<std::path::PathBuf, u32>>> = std::sync::LazyLock::new(Default::default);
static TURNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The picture at `path` changed without a new time: its pictures are made anew.
pub fn picture_turned(path: &Path) {
    *TURNED.lock().unwrap_or_else(|e| e.into_inner()).entry(path.to_path_buf()).or_default() += 1;
    TURNS.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// How many turns there were in all.
pub fn turns() -> u32 {
    TURNS.load(std::sync::atomic::Ordering::Acquire)
}

fn turned(dir: &Path, name: &str) -> u32 {
    // (asked for every tile drawn: no lock and no joined path while nothing was turned)
    if turns() == 0 {
        return 0;
    }
    TURNED.lock().unwrap_or_else(|e| e.into_inner()).get(&dir.join(name)).copied().unwrap_or(0)
}

/// Changes when the icons of customised folders are to be asked for again (`refresh_folder_icons`).
static FOLDER_ICON_GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The icons of customised folders are asked for again: a folder's icon was changed in our Properties, or the user refreshed (F5).
///
/// WHY (issue 65: "anything changed does not get reflected in the treeview or fileview"): such an icon is kept under the folder's
/// time and attributes, and changing the icon of a folder that already has one changes neither (the folder is read-only already,
/// and rewriting its desktop.ini does not touch the folder's time), so the old picture stayed.
pub fn refresh_folder_icons() {
    FOLDER_ICON_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn key_of(parts: &[&dyn HashPart]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in parts {
        p.hash_part(&mut h);
    }
    h.finish()
}

trait HashPart {
    fn hash_part(&self, h: &mut std::collections::hash_map::DefaultHasher);
}
impl<T: Hash> HashPart for T {
    fn hash_part(&self, h: &mut std::collections::hash_map::DefaultHasher) {
        self.hash(h)
    }
}

pub(crate) fn to_render_image(b: &Bgra) -> Option<Arc<RenderImage>> {
    let buf = image::RgbaImage::from_raw(b.width, b.height, b.data.clone())?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

impl ImageCache {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let (tx, mut rx) = mpsc::unbounded::<Response>();
        let workers = std::thread::available_parallelism().map(|n| (n.get() / 4).clamp(2, 4)).unwrap_or(2);
        let pool = ThumbPool::new(workers, move |r| {
            let _ = tx.unbounded_send(r);
        });
        let task = cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut batch = vec![first];
                while let Ok(r) = rx.try_recv() {
                    batch.push(r);
                }
                let ok = this
                    .update(cx, |c, cx| {
                        for r in batch {
                            crate::preview_trace::pool_answer(r.urgent, r.dropped, r.image.is_some(), r.waited, r.took);
                            if r.dropped {
                                c.map.remove(&r.key);
                                // (and what was charged for it: a dropped pane picture is not asked for again once the
                                // user has moved on, so nothing else would ever take its entry away)
                                forget_pending(&mut c.thumb_use, &mut c.thumb_cost, r.key);
                                continue;
                            }
                            // evicted while it was being made: nobody wants it any more
                            if !matches!(c.map.get(&r.key), Some(Slot::Pending)) {
                                continue;
                            }
                            let slot = match r.image.as_deref().and_then(to_render_image) {
                                Some(img) => {
                                    if let Some(u) = c.thumb_use.get_mut(&r.key) {
                                        let bytes = r.image.as_ref().map_or(0, |b| b.data.len());
                                        c.thumb_cost = c.thumb_cost - cost(u.1) + cost(bytes);
                                        u.1 = bytes;
                                        c.thumb_ready += 1;
                                    }
                                    Slot::Ready(img)
                                }
                                None => Slot::Failed,
                            };
                            c.map.insert(r.key, slot);
                        }
                        c.evict_over_budget();
                        c.release_evicted(cx);
                        cx.notify();
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        });
        let stats = Arc::new(crate::thumb_cache::CacheStats::default());
        let weak = cx.weak_entity();
        crate::thumb_cache::register(weak, stats.clone(), cx);
        // a changed limit applies at once (a lower one frees pictures now, not at the next miss)
        let sub = cx.observe_global::<crate::settings::Settings>(|this, cx| {
            let budget = crate::thumb_cache::budget(cx);
            if budget != this.budget {
                this.budget = budget;
                this.evict_over_budget();
                this.release_evicted(cx);
                cx.notify();
            }
        });
        Self {
            pool,
            map: HashMap::new(),
            thumb_use: HashMap::new(),
            thumb_cost: 0,
            thumb_ready: 0,
            tick: 0,
            evicted: Vec::new(),
            budget: crate::thumb_cache::budget(cx),
            stats,
            _task: task,
            _settings_sub: sub,
        }
    }

    /// Tells the settings page how much this cache holds (two relaxed stores).
    fn publish(&self) {
        self.stats.set(self.thumb_cost, self.thumb_ready);
    }

    /// "Önbelleği temizle": drops every picture held (thumbnails, per-file and generic icons), so the
    /// next draw asks for them again. Pictures still being made stay pending. Returns (pictures
    /// dropped, pixel bytes of the tracked ones). Memory only: no file is touched, and Windows' own
    /// thumbnail cache is not asked about.
    pub fn clear_all(&mut self, cx: &mut Context<Self>) -> (usize, usize) {
        let mut images = 0usize;
        let mut dropped_keys = Vec::new();
        let evicted = &mut self.evicted;
        self.map.retain(|k, slot| match slot {
            Slot::Pending => true,
            Slot::Ready(img) => {
                images += 1;
                evicted.push(img.clone());
                dropped_keys.push(*k);
                false
            }
            Slot::Failed => {
                dropped_keys.push(*k);
                false
            }
        });
        let mut bytes = 0usize;
        for k in dropped_keys {
            if let Some((_, b)) = self.thumb_use.remove(&k) {
                bytes += b;
                self.thumb_cost -= cost(b).min(self.thumb_cost);
            }
        }
        // (every made picture is gone; what is still tracked is pending)
        self.thumb_ready = 0;
        self.publish();
        self.release_evicted(cx);
        cx.notify();
        (images, bytes)
    }

    fn lookup(&mut self, key: u64, make: impl FnOnce() -> Request, is_thumb: bool) -> Option<Arc<RenderImage>> {
        if is_thumb {
            // every use refreshes recency, so on-screen images are the last to go
            self.tick += 1;
            let tick = self.tick;
            match self.thumb_use.get_mut(&key) {
                Some(u) => u.0 = tick,
                None => {
                    self.thumb_use.insert(key, (tick, 0));
                    self.thumb_cost += cost(0);
                }
            }
        }
        match self.map.get(&key) {
            Some(Slot::Ready(img)) => Some(img.clone()),
            Some(Slot::Pending) | Some(Slot::Failed) => None,
            None => {
                self.map.insert(key, Slot::Pending);
                self.pool.request(make());
                None
            }
        }
    }

    /// Drops least recently used thumbnails until under budget (cheap check; the sort only
    /// runs when over budget, and then frees a batch down to 90 % to avoid doing it per frame).
    fn evict_over_budget(&mut self) {
        if self.thumb_cost > self.budget {
            // (which ones go is `rf_core::thumbcache::eviction_victims`, tested on its own)
            let items: Vec<(u64, u64, usize)> = self.thumb_use.iter().map(|(k, (t, b))| (*k, *t, *b)).collect();
            for key in rf_core::thumbcache::eviction_victims(&items, self.thumb_cost, self.budget) {
                if let Some((_, bytes)) = self.thumb_use.remove(&key) {
                    self.thumb_cost -= cost(bytes).min(self.thumb_cost);
                }
                if let Some(Slot::Ready(img)) = self.map.remove(&key) {
                    self.evicted.push(img);
                    self.thumb_ready = self.thumb_ready.saturating_sub(1);
                }
            }
        }
        self.publish();
    }

    /// Dropping the `Arc` is not enough: GPUI keeps an uploaded image in each window's sprite
    /// atlas until `drop_image`. Do it after the current window update (a window being updated
    /// is temporarily out of the app's window list, so an immediate call would miss it).
    fn release_evicted(&mut self, cx: &mut Context<Self>) {
        if self.evicted.is_empty() {
            return;
        }
        let imgs = std::mem::take(&mut self.evicted);
        cx.defer(move |cx| {
            for img in imgs {
                cx.drop_image(img, None);
            }
        });
    }

    /// Small shell icon for a row. Generic types are cached per extension, plain folders once; a folder that can have an icon of its
    /// own (`folder_has_own_icon`) is asked for it, like a program or a shortcut.
    pub fn icon(&mut self, dir: &Path, e: &Entry, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        let unique = own_picture(e);
        let key = if unique && e.is_dir() {
            // (with the folder's time and attributes: an icon chosen later changes one of them, and the old picture is not kept)
            let generation = FOLDER_ICON_GEN.load(std::sync::atomic::Ordering::Relaxed);
            key_of(&[&"dirpath", &dir, &&*e.name, &e.modified_ms, &e.attrs, &ICON_PX, &generation])
        } else if e.is_dir() {
            key_of(&[&"dir", &ICON_PX])
        } else if unique {
            key_of(&[&"path", &dir, &&*e.name, &ICON_PX])
        } else {
            key_of(&[&"ext", &&*e.ext, &ICON_PX])
        };
        let path = dir.join(&*e.name);
        // Per-file icons (exe/lnk/…) are unbounded in number: keep them in the LRU too.
        let r = self.lookup(key, || Request::new(key, path, ICON_PX, Kind::Icon), unique);
        self.evict_over_budget();
        self.release_evicted(cx);
        r
    }

    /// The icon an installed icon pack has for `e`, drawn at `px` (made on the first ask, then kept per picture, size and colour; the
    /// pictures are small, so they are made on the spot). `None`: the pack has nothing for this item, or its picture is broken, and the
    /// row draws the built-in line icon. `tint` is the theme's icon colour, used only when the pack says `tint = true`.
    pub fn pack_icon(&mut self, pack: &crate::icon_pack::Loaded, e: &Entry, px: u32, tint: [u8; 3], cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        let file = pack.file_for(e)?;
        let tint = pack.pack.tint.then_some(tint);
        let key = key_of(&[&"pack", &&*pack.id, &file, &px, &tint]);
        self.tick += 1;
        let tick = self.tick;
        match self.map.get(&key) {
            Some(Slot::Ready(im)) => {
                if let Some(u) = self.thumb_use.get_mut(&key) {
                    u.0 = tick;
                }
                return Some(im.clone());
            }
            Some(_) => return None,
            None => {}
        }
        let made = pack
            .read(file)
            .and_then(|b| crate::icon_pack::render(&b, file, px, tint))
            .and_then(|b| to_render_image(&b).map(|im| (im, b.data.len())));
        let slot = match made {
            Some((im, bytes)) => {
                self.thumb_use.insert(key, (tick, bytes));
                self.thumb_cost += cost(bytes);
                self.thumb_ready += 1;
                Slot::Ready(im)
            }
            None => {
                log::warn!("icon pack {}: cannot draw {file}", pack.id);
                Slot::Failed
            }
        };
        let r = if let Slot::Ready(im) = &slot { Some(im.clone()) } else { None };
        self.map.insert(key, slot);
        self.evict_over_budget();
        self.release_evicted(cx);
        r
    }

    /// Another program's overlay picture `index` (`leaf_sys::overlays`) at `px`. Few and small (one per kind of mark): kept for good.
    pub fn overlay(&mut self, index: i32, px: u32, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        let key = key_of(&[&"overlay", &index, &px]);
        match self.map.get(&key) {
            Some(Slot::Ready(im)) => return Some(im.clone()),
            Some(_) => return None,
            None => {}
        }
        self.map.insert(key, Slot::Pending);
        let work = cx.background_spawn(async move { leaf_sys::overlays::picture(index, px) });
        cx.spawn(async move |this, cx| {
            let b = work.await;
            let _ = this.update(cx, |c, cx| {
                c.map.insert(key, b.as_ref().and_then(to_render_image).map_or(Slot::Failed, Slot::Ready));
                cx.notify();
            });
        })
        .detach();
        None
    }

    /// Large thumbnail (falls back to the large icon when the file has no thumbnail).
    /// The shell's picture for a parsing name (an app of "All apps": `shell:AppsFolder\<id>`).
    /// Asked as a thumbnail: inside leaf the icon of a Store app comes back as the shell's
    /// blank app placeholder, its thumbnail is the app's own logo.
    pub fn shell_icon(&mut self, parsing: &str, px: u32, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        let key = key_of(&[&"shell", &parsing, &px]);
        let path = std::path::PathBuf::from(parsing);
        let r = self.lookup(key, || Request::new(key, path, px, Kind::Thumbnail), true);
        self.evict_over_budget();
        self.release_evicted(cx);
        r
    }

    /// [`shell_icon`](Self::shell_icon) for a place whose picture depends on a state the shell keeps (the Recycle Bin: full or empty).
    /// The state is part of the key, so a picture made for one state is never shown for the other and a change of state asks the
    /// shell again; `shell_icon` itself keeps one picture for ever.
    pub fn shell_icon_state(&mut self, parsing: &str, px: u32, state: u8, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        let key = key_of(&[&"shell-state", &parsing, &px, &state]);
        let path = std::path::PathBuf::from(parsing);
        let r = self.lookup(key, || Request::new(key, path, px, Kind::Thumbnail), true);
        self.evict_over_budget();
        self.release_evicted(cx);
        r
    }

    pub fn thumbnail(&mut self, dir: &Path, e: &Entry, size: u32, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        self.thumbnail_as(dir, e, size, false, cx)
    }

    /// The picture the user is looking at right now (the preview pane's, Quick Look's): made by the pool's urgent lane,
    /// at normal priority and not behind the list's own tiles. The list's tiles use `thumbnail`.
    pub fn pane_picture(&mut self, dir: &Path, e: &Entry, size: u32, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        self.thumbnail_as(dir, e, size, true, cx)
    }

    fn thumbnail_as(&mut self, dir: &Path, e: &Entry, size: u32, urgent: bool, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        // (LEAF_MOCKUP_DEMO: the mockup's painted photos)
        if let Some(img) = crate::mockup_demo::thumbnail(&dir.join(&*e.name), size) {
            return Some(img);
        }
        // a folder at a large size shows what is in it, as Explorer's do (issue 158): the shell draws that picture (the folder with its
        // first pictures in it); a folder it has none for gets the folder icon back (`leaf_sys::thumbs`)
        // (not a folder with an icon of its own, nor one inside an archive or on FTP, which the shell cannot open)
        let folder_preview = e.is_dir()
            && size >= FOLDER_PREVIEW_MIN
            && !own_picture(e)
            && !crate::remote::is_address_path(dir)
            && !crate::nav_touch::may_hold_archive(dir);
        let wants_thumb = crate::icons::has_thumbnail(e) || folder_preview;
        let per_file = wants_thumb || own_picture(e);
        let key = if per_file && e.is_dir() && !wants_thumb {
            key_of(&[&"dirpathL", &dir, &&*e.name, &e.modified_ms, &e.attrs, &size])
        } else if per_file {
            file_picture_key(urgent && wants_thumb, dir, &e.name, &(e.modified_ms, turned(dir, &e.name)), size)
        } else if e.is_dir() {
            key_of(&[&"dirL", &size])
        } else {
            key_of(&[&"extL", &&*e.ext, &size])
        };
        let path = dir.join(&*e.name);
        // a video's frame or nothing while the list draws its own line icons: a video Windows has no frame for got its player's icon
        // (VLC's cone), where the line icon belongs
        let frame_only = !e.is_dir()
            && crate::icons::category(e) == crate::icons::Category::Video
            && !cx.global::<crate::settings::Settings>().system_icons;
        let kind = match (wants_thumb, frame_only) {
            (true, true) => Kind::ThumbnailOnly,
            (true, false) => Kind::Thumbnail,
            _ => Kind::Icon,
        };
        // every per-file picture (an exe's or a shortcut's icon too) is in the LRU, or browsing
        // folders of programs would keep them all until the app closes
        let r = self.lookup(
            key,
            || {
                let mut req = Request::new(key, path, size, kind);
                req.urgent = urgent && wants_thumb;
                req
            },
            per_file,
        );
        self.evict_over_budget();
        self.release_evicted(cx);
        r
    }

    pub fn cancel_pending(&mut self) {
        self.pool.clear();
        let map = &mut self.map;
        map.retain(|_, s| !matches!(s, Slot::Pending));
        let mut freed = 0;
        self.thumb_use.retain(|k, (_, b)| {
            let keep = map.contains_key(k);
            if !keep {
                freed += cost(*b);
            }
            keep
        });
        self.thumb_cost -= freed;
        self.publish();
    }
}

/// Whether an entry's icon is its own and not its kind's: a program, a shortcut and the like, and a folder that Windows marks as
/// customised (its own icon from `desktop.ini`, or the picture of Downloads, Documents ...).
pub(crate) fn own_picture(e: &Entry) -> bool {
    if e.is_dir() { folder_has_own_icon(e.attrs) } else { has_unique_icon(&e.ext) }
}

#[cfg(test)]
mod tests {
    // (not `super::*`: the toolkit's glob import brings a `test` attribute of its own that shadows the standard one)
    use super::{cost, file_picture_key, forget_pending, own_picture};

    /// A plain folder shares the folders' one picture; a folder Windows marks as customised (read-only or system) is asked for its
    /// own, as a program is; a document is not.
    #[test]
    fn a_customised_folder_and_a_program_have_pictures_of_their_own() {
        use rf_core::{Entry, EntryKind};
        let dir = |attrs: u32| Entry::new("folders", EntryKind::Dir, 0, 0, 0, 0x10 | attrs);
        assert!(!own_picture(&dir(0)), "a plain folder");
        assert!(!own_picture(&dir(0x2)), "a hidden folder is not a customised one");
        assert!(own_picture(&dir(0x1)), "read-only: how Explorer marks a folder with an icon of its own");
        assert!(own_picture(&dir(0x4)), "a system folder (Downloads, Documents)");
        // a program carries an icon of its own on Windows only
        assert_eq!(own_picture(&Entry::new("a.exe", EntryKind::File, 1, 0, 0, 0x20)), cfg!(windows));
        assert!(!own_picture(&Entry::new("a.txt", EntryKind::File, 1, 0, 0, 0x21)), "a read-only document is still its kind's picture");
    }
    use std::collections::HashMap;
    use std::path::Path;

    /// A picture asked for and dropped leaves nothing charged behind; one that holds pixels gives back what it cost.
    #[test]
    fn a_dropped_picture_takes_back_its_charge() {
        let mut thumb_use: HashMap<u64, (u64, usize)> = HashMap::new();
        let mut thumb_cost = 0usize;
        // what `lookup` does for a new picture: an entry with no pixels yet, charged the nominal cost
        thumb_use.insert(7, (1, 0));
        thumb_cost += cost(0);
        thumb_use.insert(8, (2, 4096));
        thumb_cost += cost(4096);
        assert!(thumb_cost > 0);
        forget_pending(&mut thumb_use, &mut thumb_cost, 7);
        assert!(!thumb_use.contains_key(&7));
        assert_eq!(thumb_cost, cost(4096), "only the other picture is still charged");
        // a key that is not tracked changes nothing
        forget_pending(&mut thumb_use, &mut thumb_cost, 99);
        assert_eq!(thumb_cost, cost(4096));
        forget_pending(&mut thumb_use, &mut thumb_cost, 8);
        assert_eq!((thumb_use.len(), thumb_cost), (0, 0));
    }

    /// The pane's picture of a file never has the key of the list's picture of it, whatever the size; the same
    /// question always gets the same key.
    #[test]
    fn the_pane_has_keys_of_its_own() {
        let dir = Path::new(r"C:\pics");
        let list = file_picture_key(false, dir, "a.jpg", &5u64, 384);
        let pane = file_picture_key(true, dir, "a.jpg", &5u64, 384);
        assert_ne!(list, pane);
        assert_eq!(pane, file_picture_key(true, dir, "a.jpg", &5u64, 384));
        assert_ne!(pane, file_picture_key(true, dir, "a.jpg", &6u64, 384), "a changed file is a new picture");
        assert_ne!(pane, file_picture_key(true, dir, "a.jpg", &5u64, 1280), "another size is another picture");
    }
}
