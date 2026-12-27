//! leaf as the desktop's Open / Save window (`leaf_sys::file_portal`): the window itself. A request comes in over the socket of the
//! running instance ([`handle`]), stays open as long as the user likes, and is answered with the chosen files or, however the window
//! goes away, with "cancelled".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use leaf_sys::file_portal::{Answer, Kind, Request, uri};
use leaf_sys::handover::Ack;
use rf_core::Location;
use rf_core::vpath::VPath;

use crate::actions::{FocusAddress, FocusSearch, GoBack, GoForward, GoUp, NewFolder, Refresh, ToggleHidden};
use crate::folder_view::{FolderEvent, FolderView};
use crate::image_cache::ImageCache;
use crate::places::Places;
use crate::remote::Stands;
use crate::settings::BackdropPref;
use crate::select_box::{Choice as Row, select_box_h};
use crate::t;
use crate::theme::{self, Palette};

/// A window that is open, and who waits for its answer.
struct Open {
    id: String,
    window: AnyWindowHandle,
    ack: Option<Ack>,
}

#[derive(Default)]
struct Host {
    open: Vec<Open>,
    /// Requests that are looked at (their folder is asked for) and have no window yet.
    coming: Vec<String>,
    /// Kept between the windows: the second one opens with its places and pictures there.
    shared: Option<(Entity<Places>, Entity<ImageCache>)>,
}
impl Global for Host {}

/// Whether a window of this kind is open or about to be: leaf stays, also with no main window.
pub(crate) fn is_open(cx: &App) -> bool {
    cx.try_global::<Host>().is_some_and(|h| !h.open.is_empty() || !h.coming.is_empty())
}

/// The windows of this kind that are open.
pub(crate) fn windows(cx: &App) -> Vec<AnyWindowHandle> {
    let open = cx.windows();
    cx.try_global::<Host>().map(|h| h.open.iter().map(|o| o.window).filter(|w| open.contains(w)).collect()).unwrap_or_default()
}

/// leaf was started for a request that never came (the program that asked is gone): it ends again.
pub(crate) fn leave_if_unused(cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(std::time::Duration::from_secs(15)).await;
        cx.update(|cx| {
            if !is_open(cx) {
                crate::last_window::settle(cx);
            }
        });
    })
    .detach();
}

/// A request from `leaf file-portal`: the window opens, `ack` waits for what is chosen.
pub(crate) fn handle(json: &str, ack: Ack, cx: &mut App) {
    match serde_json::from_str::<Request>(json) {
        Ok(r) => open(r, Some(ack), cx),
        Err(e) => {
            log::warn!("file dialog: {e}");
            if ack.refuse() {
                crate::last_window::settle(cx);
            }
        }
    }
}

/// The program took its question back.
pub(crate) fn close(id: &str, ack: Ack, cx: &mut App) {
    let host = cx.default_global::<Host>();
    host.coming.retain(|c| c != id);
    let window = host.open.iter().find(|o| o.id == id).map(|o| o.window);
    if let Some(w) = window {
        let _ = w.update(cx, |_, window, _| window.remove_window());
    }
    if ack.done() {
        crate::last_window::settle(cx);
    }
}

/// A window closed, whichever way: whoever still waits for this one hears "cancelled".
pub(crate) fn window_closed(id: WindowId, cx: &mut App) {
    let Some(host) = cx.try_global::<Host>() else { return };
    if host.open.iter().any(|o| o.window.window_id() == id) {
        answer(id, &Answer::default(), cx);
    }
}

fn answer(window: WindowId, a: &Answer, cx: &mut App) {
    let host = cx.default_global::<Host>();
    let Some(i) = host.open.iter().position(|o| o.window.window_id() == window) else { return };
    // (a quit held back by the request is looked at when the window has closed)
    say(host.open.remove(i).ack, a);
}

fn say(ack: Option<Ack>, a: &Answer) {
    let Some(mut ack) = ack else {
        log::info!("file dialog: {a:?}");
        return;
    };
    match serde_json::to_string(a) {
        Ok(json) => {
            ack.reply(&json);
            ack.done();
        }
        Err(e) => {
            log::error!("file dialog: {e}");
            ack.refuse();
        }
    }
}

// ---------------------------------------------------------------- what is kept

/// The last folder of each program, and the window's size.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Kept {
    folders: BTreeMap<String, PathBuf>,
    size: Option<(f32, f32)>,
}

fn kept_file() -> Option<PathBuf> {
    Some(crate::settings::local_data_dir()?.join("file-dialog.json"))
}

fn kept() -> Kept {
    kept_file().and_then(|f| std::fs::read(f).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn keep(app: String, folder: Option<PathBuf>, size: (f32, f32)) {
    std::thread::spawn(move || {
        let mut k = kept();
        if let Some(folder) = folder {
            k.folders.insert(app, folder);
        }
        k.size = Some(size);
        if let (Some(f), Ok(json)) = (kept_file(), serde_json::to_vec_pretty(&k))
            && let Err(e) = std::fs::write(&f, json)
        {
            log::warn!("file dialog: {}: {e}", f.display());
        }
    });
}

/// The folder the window starts in: the one asked for, else the program's last one, else the home folder. The nearest one that is
/// there of each.
fn start_folder(r: &Request, k: &Kept) -> PathBuf {
    r.folder
        .iter()
        .chain(k.folders.get(&r.app))
        .find(|p| p.is_dir())
        .cloned()
        .or_else(|| r.folder.as_ref().map(|f| crate::workspace::nearest_folder(f)).filter(|f| f.parent().is_some()))
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"))
}

// ---------------------------------------------------------------- opening

pub(crate) fn open(r: Request, ack: Option<Ack>, cx: &mut App) {
    cx.default_global::<Host>().coming.push(r.id.clone());
    cx.spawn(async move |cx| {
        // (off the UI thread: a folder on a sleeping disk or a dead share)
        let r2 = r.clone();
        let (dir, size) = cx
            .background_spawn(async move {
                let k = kept();
                (start_folder(&r2, &k), k.size)
            })
            .await;
        cx.update(|cx| show(r, dir, size, ack, cx));
    })
    .detach();
}

fn show(r: Request, dir: PathBuf, size: Option<(f32, f32)>, ack: Option<Ack>, cx: &mut App) {
    let host = cx.default_global::<Host>();
    let Some(i) = host.coming.iter().position(|c| *c == r.id) else {
        // (taken back meanwhile)
        say(ack, &Answer::default());
        crate::last_window::settle(cx);
        return;
    };
    host.coming.remove(i);
    let (places, images) = match host.shared.clone() {
        Some((places, images)) => {
            places.update(cx, |p, cx| p.refresh(cx));
            (places, images)
        }
        None => {
            let made = (cx.new(Places::new), cx.new(ImageCache::new));
            cx.default_global::<Host>().shared = Some(made.clone());
            made
        }
    };
    let (w, h) = size.unwrap_or((960., 640.));
    let display = cx.active_window().and_then(|w| w.update(cx, |_, w, cx| w.display(cx).map(|d| d.id())).ok().flatten());
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(display, gpui_kit::size(px(w.clamp(MIN.0, 4000.)), px(h.clamp(MIN.1, 3000.))), cx))),
        display_id: display,
        window_min_size: Some(gpui_kit::size(px(MIN.0), px(MIN.1))),
        window_background: material(backdrop(cx)),
        window_decorations: Some(crate::settings::decorations(cx)),
        app_id: Some("leaf".to_string()),
        ..TitleBar::window_options()
    };
    let id = r.id.clone();
    let mut handle = None;
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        handle = Some(window.window_handle());
        cx.new(|cx| Chooser::new(r, dir, places, images, window, cx))
    });
    match (opened, handle) {
        (Ok(_), Some(window)) => cx.default_global::<Host>().open.push(Open { id, window, ack }),
        (e, _) => {
            log::error!("file dialog window: {:?}", e.err());
            // (refused: the desktop's own dialog opens instead)
            if let Some(ack) = ack {
                ack.refuse();
            }
            crate::last_window::settle(cx);
        }
    }
}

const MIN: (f32, f32) = (620., 400.);

/// The main window's backdrop, for this window too.
fn backdrop(cx: &App) -> BackdropPref {
    if crate::settings::theme_override() == crate::settings::ThemePref::Black { BackdropPref::Solid } else { cx.global::<crate::settings::Settings>().backdrop_in_use() }
}

fn material(b: BackdropPref) -> WindowBackgroundAppearance {
    theme::main_window_material(match b {
        BackdropPref::Acrylic => WindowBackgroundAppearance::Blurred,
        BackdropPref::MicaAlt => WindowBackgroundAppearance::MicaAltBackdrop,
        _ => WindowBackgroundAppearance::MicaBackdrop,
    })
}

// ---------------------------------------------------------------- the window

struct Chooser {
    req: Request,
    view: Entity<FolderView>,
    places: Entity<Places>,
    images: Entity<ImageCache>,
    address: Entity<InputState>,
    search: Entity<InputState>,
    name: Entity<InputState>,
    /// The folder the address box shows.
    shown: Location,
    /// The file whose name went into the name box last: clicking about does not write over what was typed.
    named: Option<Location>,
    error: Option<SharedString>,
    /// A check of the target runs: a second Enter does not start another.
    busy: bool,
    /// Files on a server are being fetched for the program.
    fetching: Option<Fetching>,
    /// The backdrop this window has, and whether the theme is dark.
    applied: Option<(BackdropPref, bool)>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

/// A fetch that runs; it ends with the window.
struct Fetching {
    cancel: Arc<AtomicBool>,
    /// Of the file that arrives now: the bytes that are there, and all of them.
    bytes: Arc<(AtomicU64, AtomicU64)>,
}

impl Drop for Fetching {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// What stands where a file is to be written.
enum Target {
    Folder,
    Taken,
    Free,
    NoFolder,
}

fn look_at(p: &Path) -> Target {
    if p.is_dir() {
        Target::Folder
    } else if p.symlink_metadata().is_ok() {
        Target::Taken
    } else if p.parent().is_some_and(Path::is_dir) {
        Target::Free
    } else {
        Target::NoFolder
    }
}

/// What was typed, as a path: `~`, a full path, or a name (or `sub/name`) in `dir`.
fn typed_path(text: &str, dir: &Path) -> PathBuf {
    let text = text.strip_prefix("file://").unwrap_or(text);
    match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => dirs::home_dir().unwrap_or_else(|| dir.to_path_buf()).join(rest.trim_start_matches('/')),
        _ => dir.join(text),
    }
}

/// Whether what was typed is a place on this PC, whatever folder is open.
fn typed_here(text: &str) -> bool {
    text.starts_with('/') || text.starts_with("file://") || text == "~" || text.starts_with("~/")
}

/// How much of a proposed name is selected: all but the ending, which one rarely wants to type again.
fn stem_len(name: &str) -> usize {
    match name.rfind('.') {
        Some(i) if i > 0 => {
            let stem = &name[..i];
            // archive.tar.gz
            stem.strip_suffix(".tar").map_or(i, str::len)
        }
        _ => name.len(),
    }
}

impl Chooser {
    fn new(req: Request, dir: PathBuf, places: Entity<Places>, images: Entity<ImageCache>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let folders = req.directory || req.kind == Kind::SaveFiles;
        let patterns = patterns(&req);
        let view = cx.new(|cx| {
            let mut v = FolderView::new(Location::Path(dir.clone()), places.clone(), images.clone(), cx);
            v.set_picking(folders, patterns, cx);
            v
        });
        let address = cx.new(|cx| InputState::new(window, cx).default_value(dir.to_string_lossy().into_owned()));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Search")));
        let name = cx.new(|cx| InputState::new(window, cx).default_value(req.name.clone()));
        let mut subs = vec![
            cx.observe_in(&view, window, Self::follow),
            cx.observe(&places, |_, _, cx| cx.notify()),
            cx.subscribe_in(&view, window, |this, _, ev: &FolderEvent, window, cx| match ev {
                FolderEvent::Pick(files) if files.is_empty() => this.accept(window, cx),
                FolderEvent::Pick(files) => this.picked(files.clone(), window, cx),
                FolderEvent::PickRemote(file) => this.picked_remote(file.clone(), window, cx),
                FolderEvent::PickCancel => window.remove_window(),
                FolderEvent::StartFilter(text) => {
                    let text = text.clone();
                    this.search.update(cx, |s, cx| {
                        s.set_value(text, window, cx);
                        s.focus(window, cx);
                        let end = s.value().len();
                        s.set_selected_range(end..end, cx);
                    });
                    this.query(cx);
                }
                _ => {}
            }),
            cx.subscribe_in(&address, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.go_typed(window, cx);
                }
            }),
            cx.subscribe_in(&search, window, |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => this.query(cx),
                InputEvent::PressEnter { .. } => this.focus_list(window, cx),
                _ => {}
            }),
            cx.subscribe_in(&name, window, |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    this.error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.accept(window, cx),
                _ => {}
            }),
        ];
        subs.shrink_to_fit();
        let this = Self {
            view,
            places,
            images,
            address,
            search,
            name,
            shown: Location::Path(dir),
            named: None,
            error: None,
            busy: false,
            fetching: None,
            applied: None,
            focus: cx.focus_handle(),
            _subs: subs,
            req,
        };
        if this.req.kind == Kind::Save {
            let end = stem_len(&this.req.name);
            this.name.update(cx, |s, cx| {
                s.focus(window, cx);
                s.set_selected_range(0..end, cx);
            });
        } else {
            this.focus_list(window, cx);
        }
        crate::workspace::check_script::start_in_chooser(window, cx);
        this
    }

    fn focus_list(&self, window: &mut Window, cx: &mut App) {
        let f = self.view.read(cx).focus.clone();
        window.focus(&f, cx);
    }

    /// The folder that is open; on a server, the home folder (nothing is taken from it then, see `server`).
    fn dir(&self, cx: &App) -> PathBuf {
        self.view.read(cx).location().path().map(Path::to_path_buf).or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("/"))
    }

    /// The folder that is open, when it is on a server.
    fn server(&self, cx: &App) -> Option<VPath> {
        match self.view.read(cx).location() {
            Location::Remote(v) => Some(v.clone()),
            _ => None,
        }
    }

    /// The selected items, wherever they are, and whether each is a folder.
    fn selection(&self, cx: &App) -> Vec<(Location, bool)> {
        let v = self.view.read(cx);
        if v.on_server() {
            v.selection_remote_all().into_iter().map(|(p, d)| (Location::Remote(p), d)).collect()
        } else {
            v.selection_with_kind().into_iter().map(|(p, d)| (Location::Path(p), d)).collect()
        }
    }

    /// Whether only folders are chosen here: then a server is of no use, as a program needs a folder it can write to itself.
    fn folders_only(&self) -> bool {
        self.req.directory || self.req.kind == Kind::SaveFiles
    }

    /// The list moved or its selection changed.
    fn follow(&mut self, view: Entity<FolderView>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.req.multiple {
            // (Ctrl, Shift, Ctrl+A and the lasso select several everywhere else)
            view.update(cx, |v, cx| v.keep_one_selected(cx));
        }
        let at = view.read(cx).location().clone();
        if at != self.shown {
            let text = match &at {
                Location::Remote(v) => v.to_string(),
                _ => self.dir(cx).to_string_lossy().into_owned(),
            };
            self.shown = at;
            self.error = None;
            self.address.update(cx, |s, cx| s.set_value(text, window, cx));
            self.search.update(cx, |s, cx| s.set_value("", window, cx));
        }
        if self.req.kind == Kind::Save {
            let file = match self.selection(cx).as_slice() {
                [(p, false)] => Some(p.clone()),
                _ => None,
            };
            if file != self.named {
                let name = match &file {
                    Some(Location::Path(p)) => p.file_name().map(|n| n.to_string_lossy().into_owned()),
                    Some(Location::Remote(v)) => Some(v.name().to_string()),
                    _ => None,
                };
                if let Some(n) = name {
                    self.name.update(cx, |s, cx| s.set_value(n, window, cx));
                }
                self.named = file;
            }
        }
        cx.notify();
    }

    fn query(&mut self, cx: &mut Context<Self>) {
        let q = self.search.read(cx).value().to_string();
        self.view.update(cx, |v, cx| v.set_query(q, cx));
    }

    fn go(&mut self, to: PathBuf, cx: &mut Context<Self>) {
        self.go_to(Location::Path(to), cx);
    }

    fn go_to(&mut self, to: Location, cx: &mut Context<Self>) {
        if self.folders_only() && matches!(to, Location::Remote(_)) {
            self.fail(t!("A program cannot use a folder on a server. Choose one on this PC."), cx);
            return;
        }
        self.error = None;
        self.view.update(cx, |v, cx| v.navigate(to, cx));
        cx.notify();
    }

    /// Enter in the address box: a folder opens; a file is taken as if picked in its folder.
    fn go_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.address.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let on_server = match crate::remote::parse_typed(&text) {
            Some(Location::Remote(v)) => Some(v),
            _ => self.server(cx).filter(|_| !typed_here(&text)).map(|d| d.join(&text)),
        };
        if let Some(v) = on_server {
            if self.folders_only() {
                self.go_to(Location::Remote(v), cx);
                return;
            }
            self.check_server(v, window, cx, |this, v, found, window, cx| match found {
                Stands::Folder(to) => {
                    this.go_to(Location::Remote(to), cx);
                    this.focus_list(window, cx);
                }
                Stands::File(to, _) if this.req.kind == Kind::Open => this.fetch(vec![to], window, cx),
                found @ (Stands::File(..) | Stands::Free) if this.req.kind == Kind::Save => this.save_found(v, found, window, cx),
                _ => this.fail(t!("There is no such folder."), cx),
            });
            return;
        }
        let path = typed_path(&text, &self.dir(cx));
        self.check(path, window, cx, |this, path, found, window, cx| match found {
            Target::Folder => {
                this.go(path, cx);
                this.focus_list(window, cx);
            }
            Target::Taken if this.req.kind == Kind::Open && !this.req.directory => this.finish(vec![path], window, cx),
            Target::Taken | Target::Free if this.req.kind == Kind::Save => this.save_as(path, window, cx),
            _ => this.fail(t!("There is no such folder."), cx),
        });
    }

    fn fail(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.error = Some(text.into());
        cx.notify();
    }

    /// Looks at `path` off the UI thread, then goes on with `then`.
    fn check(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, PathBuf, Target, &mut Window, &mut Context<Self>) + 'static) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        let p = path.clone();
        let work = cx.background_spawn(async move { look_at(&p) });
        cx.spawn_in(window, async move |this, cx| {
            let found = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                then(this, path, found, window, cx);
            });
        })
        .detach();
    }

    /// [`Self::check`] for a place on a server.
    fn check_server(&mut self, v: VPath, window: &mut Window, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, VPath, Stands, &mut Window, &mut Context<Self>) + 'static) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        let at = v.clone();
        let work = cx.background_spawn(async move { crate::remote::look_at(&at) });
        cx.spawn_in(window, async move |this, cx| {
            let found = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match found {
                    Ok(found) => then(this, v, found, window, cx),
                    Err(e) => this.fail(crate::i18n::td(&e), cx),
                }
            });
        })
        .detach();
    }

    fn picked_remote(&mut self, file: VPath, window: &mut Window, cx: &mut Context<Self>) {
        match self.req.kind {
            Kind::Open => self.fetch(vec![file], window, cx),
            Kind::Save => self.save_on_server(file, window, cx),
            Kind::SaveFiles => {}
        }
    }

    /// Files on a server: a program gets copies of them on this PC.
    fn fetch(&mut self, files: Vec<VPath>, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.fetching.is_some() {
            return;
        }
        self.error = None;
        let job = Fetching { cancel: Arc::default(), bytes: Arc::default() };
        let (cancel, bytes) = (job.cancel.clone(), job.bytes.clone());
        self.fetching = Some(job);
        let work = cx.background_spawn(async move {
            crate::remote::copies(&files, &|| cancel.load(Ordering::Relaxed), &|d, all| {
                bytes.0.store(d, Ordering::Relaxed);
                bytes.1.store(all, Ordering::Relaxed);
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let got = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.fetching = None;
                match got {
                    Ok(files) => this.finish(files, window, cx),
                    Err(e) => this.fail(crate::i18n::td(&e), cx),
                }
            });
        })
        .detach();
        // (the line that says how far it is)
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
                let runs = this.update(cx, |this, cx| {
                    cx.notify();
                    this.fetching.is_some()
                });
                if !runs.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn save_on_server(&mut self, to: VPath, window: &mut Window, cx: &mut Context<Self>) {
        self.check_server(to, window, cx, Self::save_found);
    }

    fn save_found(&mut self, to: VPath, found: Stands, window: &mut Window, cx: &mut Context<Self>) {
        match found {
            Stands::Folder(dir) => {
                self.name.update(cx, |s, cx| s.set_value("", window, cx));
                self.go_to(Location::Remote(dir), cx);
            }
            Stands::NoFolder => self.fail(t!("The folder of this name does not exist."), cx),
            _ if !crate::remote::writable(&to) => self.fail(t!("leaf cannot save to this server."), cx),
            Stands::Free => self.finish_on_server(to, None, window, cx),
            Stands::File(at, had) => {
                let what = format!("{}\n\n{}", to.name(), t!("A file with this name is already there. Its contents will be replaced."));
                self.ask_replace(what, window, cx, move |this, window, cx| this.finish_on_server(at.clone(), Some(had), window, cx));
            }
        }
    }

    /// The program writes to a place of its own on this PC, and leaf sends that file to the server.
    fn finish_on_server(&mut self, to: VPath, had: Option<leaf_remote::edit::Fetched>, window: &mut Window, cx: &mut Context<Self>) {
        match crate::remote::save_slot(&to) {
            Ok(local) => {
                crate::remote::send_when_written(local.clone(), to, had, cx);
                self.finish(vec![local], window, cx);
            }
            Err(e) => self.fail(e.to_string(), cx),
        }
    }

    /// A double click on a file, or Enter on it.
    fn picked(&mut self, files: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        match self.req.kind {
            Kind::Open if !self.req.directory => self.finish(files, window, cx),
            Kind::Save => {
                if let Some(f) = files.into_iter().next() {
                    self.save_as(f, window, cx);
                }
            }
            _ => {}
        }
    }

    /// The folders that would be given back now: the selected ones, else the one that is open.
    fn chosen_folders(&self, cx: &App) -> Vec<PathBuf> {
        let v: Vec<PathBuf> = self.view.read(cx).selection_with_kind().into_iter().filter(|(_, d)| *d).map(|(p, _)| p).collect();
        if v.is_empty() { vec![self.dir(cx)] } else { v }
    }

    /// The button, and Enter where it means the button.
    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.req.kind {
            Kind::Open if self.req.directory => {
                let v = self.chosen_folders(cx);
                self.finish(v, window, cx);
            }
            Kind::Open => {
                let sel = self.selection(cx);
                if let [(dir, true)] = sel.as_slice() {
                    self.go_to(dir.clone(), cx);
                    return;
                }
                let (mut files, mut on_server) = (Vec::new(), Vec::new());
                for (at, _) in sel.into_iter().filter(|(_, d)| !d) {
                    match at {
                        Location::Remote(v) => on_server.push(v),
                        Location::Path(p) => files.push(p),
                        _ => {}
                    }
                }
                match on_server.as_slice() {
                    [] if files.is_empty() => {}
                    [] => self.finish(files, window, cx),
                    // (it may be a link to a folder: then that opens)
                    [one] => self.check_server(one.clone(), window, cx, |this, _, found, window, cx| match found {
                        Stands::Folder(to) => this.go_to(Location::Remote(to), cx),
                        Stands::File(to, _) => this.fetch(vec![to], window, cx),
                        _ => this.fail(t!("This file is not there any more."), cx),
                    }),
                    _ => self.fetch(on_server, window, cx),
                }
            }
            Kind::Save => {
                let name = self.name.read(cx).value().trim().to_string();
                if name.is_empty() {
                    if let [(dir, true)] = self.selection(cx).as_slice() {
                        self.go_to(dir.clone(), cx);
                    }
                    return;
                }
                let on_server = match crate::remote::parse_typed(&name) {
                    Some(Location::Remote(v)) => Some(Ok(v)),
                    _ => self.server(cx).filter(|_| !typed_here(&name)).map(|d| leaf_vfs::names::address_child(&d, &name)),
                };
                match on_server {
                    Some(Ok(v)) => return self.save_on_server(v, window, cx),
                    Some(Err(why)) => return self.fail(crate::i18n::td(why), cx),
                    None => {}
                }
                let path = typed_path(&name, &self.dir(cx));
                self.save_as(path, window, cx);
            }
            Kind::SaveFiles => {
                let Some(dir) = self.chosen_folders(cx).into_iter().next() else { return };
                let files: Vec<PathBuf> = self.req.names.iter().map(|n| dir.join(n)).collect();
                let f2 = files.clone();
                let work = cx.background_spawn(async move { f2.iter().filter(|f| f.symlink_metadata().is_ok()).count() });
                cx.spawn_in(window, async move |this, cx| {
                    let taken = work.await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        if taken == 0 {
                            this.finish(files, window, cx);
                        } else {
                            let what = format!("{} {}", crate::i18n::items(taken), t!("of these names are already in this folder and will be replaced."));
                            this.ask_replace(what, window, cx, move |this, window, cx| this.finish(files.clone(), window, cx));
                        }
                    });
                })
                .detach();
            }
        }
    }

    fn save_as(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.check(path, window, cx, |this, path, found, window, cx| match found {
            Target::Folder => {
                this.name.update(cx, |s, cx| s.set_value("", window, cx));
                this.go(path, cx);
            }
            Target::Free => this.finish(vec![path], window, cx),
            Target::NoFolder => this.fail(t!("The folder of this name does not exist."), cx),
            Target::Taken => {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let what = format!("{name}\n\n{}", t!("A file with this name is already there. Its contents will be replaced."));
                this.ask_replace(what, window, cx, move |this, window, cx| this.finish(vec![path.clone()], window, cx));
            }
        });
    }

    fn ask_replace(&mut self, what: String, window: &mut Window, cx: &mut Context<Self>, yes: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static) {
        let me = cx.entity().downgrade();
        crate::prompt::show(
            t!("Replace?"),
            Some(what),
            None,
            vec![
                crate::prompt::Button::new(t!("Replace"), crate::prompt::Kind::Danger, move |_, window, cx| {
                    let _ = me.update(cx, |this, cx| yes(this, window, cx));
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
        cx.notify();
    }

    fn finish(&mut self, files: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let a = Answer {
            uris: files.iter().map(|f| uri(f)).collect(),
            filter: (!self.req.filters.is_empty()).then_some(self.req.filter),
            choices: self.req.choices.iter().map(|c| (c.id.clone(), c.value.clone())).collect(),
        };
        // (a folder that was chosen: next time the window opens beside it, as after a file)
        // (from a server: the copies' folder is no place to start in)
        let folder = self.server(cx).is_none().then(|| files.first().and_then(|f| f.parent()).map(Path::to_path_buf).unwrap_or_else(|| self.dir(cx)));
        let size = window.viewport_size();
        keep(self.req.app.clone(), folder, (size.width.into(), size.height.into()));
        answer(window.window_handle().window_id(), &a, cx);
        window.remove_window();
    }

    fn set_filter(&mut self, i: usize, cx: &mut Context<Self>) {
        self.req.filter = i;
        let (folders, patterns) = (self.req.directory || self.req.kind == Kind::SaveFiles, patterns(&self.req));
        self.view.update(cx, |v, cx| v.set_picking(folders, patterns, cx));
        cx.notify();
    }

    // ------------------------------------------------------------ drawing

    fn title(&self) -> SharedString {
        if !self.req.title.trim().is_empty() {
            return self.req.title.clone().into();
        }
        match self.req.kind {
            Kind::Open if self.req.directory => t!("Choose a folder"),
            Kind::Open => t!("Open"),
            Kind::Save => t!("Save as"),
            Kind::SaveFiles => t!("Save to a folder"),
        }
        .into()
    }

    fn accept_label(&self) -> SharedString {
        if !self.req.accept.trim().is_empty() {
            return self.req.accept.clone().into();
        }
        match self.req.kind {
            Kind::Open if self.req.directory => t!("Choose"),
            Kind::Open => t!("Open"),
            Kind::Save | Kind::SaveFiles => t!("Save"),
        }
        .into()
    }

    /// Whether the button would do something.
    fn ready(&self, cx: &App) -> bool {
        match self.req.kind {
            _ if self.fetching.is_some() => false,
            Kind::Open if !self.req.directory => !self.selection(cx).is_empty(),
            Kind::Save => !self.name.read(cx).value().trim().is_empty(),
            _ => true,
        }
    }

    fn tool(&self, id: &'static str, icon: L, on: bool, p: &Palette) -> Stateful<Div> {
        div()
            .id(id)
            .size(px(32.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .text_color(p.text_secondary)
            .when(on, |d| d.bg(p.pressed).text_color(p.text))
            .hover(|s| s.bg(p.hover))
            .child(Icon::new(icon).size(px(16.)))
    }

    fn field(&self, input: Input, p: &Palette) -> Div {
        div()
            .h(px(32.))
            .min_w_0()
            .flex()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .bg(p.field_bg)
            .border_1()
            .border_color(p.field_border)
            .child(input.appearance(false))
    }

    fn sidebar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        // (on a server no place of this PC is lit)
        let here = if self.server(cx).is_some() { PathBuf::new() } else { self.dir(cx) };
        let places = self.places.read(cx);
        // (a folder on a server is none a program could write to)
        let no_servers = self.folders_only();
        let mut pinned: Vec<_> = places.pinned.iter().filter(|x| !no_servers || !crate::remote::is_address_path(&x.path)).cloned().collect();
        if let Some(home) = dirs::home_dir().filter(|h| !pinned.iter().any(|x| x.path == *h)) {
            pinned.insert(0, crate::places::Pinned { title: t!("Home").into(), path: home, icon: L::House });
        }
        let (drives, volumes) = (places.drives.clone(), places.volumes.clone());
        let mut col = v_flex().id("chooser-places").w(px(190.)).flex_shrink_0().h_full().p(px(8.)).overflow_y_scroll();
        let row = |id: ElementId, icon: L, picture: Option<AnyElement>, label: String, on: bool| {
            h_flex()
                .id(id)
                .flex_shrink_0()
                .min_h(px(p.sidebar_row))
                .px_2()
                .gap(px(10.))
                .items_center()
                .rounded(px(p.control_radius))
                .text_size(px(p.fs))
                .text_color(if on { p.text } else { p.text_secondary })
                .when(on, |d| d.bg(p.selection).font_weight(FontWeight::MEDIUM))
                .when(!on, |d| d.hover(|s| s.bg(p.hover)))
                .child(match picture {
                    Some(im) => im,
                    None => Icon::new(icon).size(px(16.)).flex_shrink_0().text_color(if on { p.accent } else { p.text_tertiary }).into_any_element(),
                })
                .child(div().flex_1().min_w_0().truncate().child(label))
        };
        let head = |text: &'static str| {
            div().h(px(28.)).flex_shrink_0().mt(px(8.)).px_2().flex().items_center().text_size(px(p.fs_xs)).font_weight(FontWeight::SEMIBOLD).text_color(p.text_tertiary).child(text)
        };
        for (i, x) in pinned.into_iter().enumerate() {
            let picture = crate::logos::place(&x.path, &x.title, x.icon != L::Folder, 18., p.text, &self.images, cx).map(|im| crate::logos::element(im, 16.));
            let on = x.path == here;
            col = col.child(row(("chooser-pin", i).into(), x.icon, picture, x.title.clone(), on).on_click(cx.listener(move |this, _, window, cx| {
                this.go_to(crate::remote::upgrade_address_path(Location::Path(x.path.clone())), cx);
                this.focus_after_place(window, cx);
            })));
        }
        if !drives.is_empty() || !volumes.is_empty() {
            col = col.child(head(t!("Drives")));
        }
        for (i, d) in drives.into_iter().enumerate() {
            let picture = crate::logos::drive(d.kind, &d.root, 18., p.text, cx).map(|im| crate::logos::element(im, 16.));
            let on = d.root == here;
            col = col.child(row(("chooser-drive", i).into(), crate::places::drive_icon(&d), picture, crate::places::drive_name(&d), on).on_click(cx.listener(move |this, _, window, cx| {
                this.go(d.root.clone(), cx);
                this.focus_after_place(window, cx);
            })));
        }
        // the saved hosts, as in the main window's sidebar: those without a group first
        let hidden = cx.global::<crate::settings::Settings>().sidebar_hidden.iter().any(|h| h == "hosts");
        let mut hosts = if hidden || !crate::modules::enabled(cx, crate::modules::Module::Servers) { Vec::new() } else { crate::hosts_ui::all(cx) };
        let groups = crate::hosts_ui::groups(&hosts);
        hosts.sort_by_key(|h| h.group.as_ref().and_then(|g| groups.iter().position(|x| x == g)).map_or(0, |i| i + 1));
        let cur = self.view.read(cx).location().clone();
        let real = cx.global::<crate::settings::Settings>().real_icons;
        for (i, v) in volumes.into_iter().enumerate() {
            let me = cx.entity().downgrade();
            col = col.child(row(("chooser-volume", i).into(), crate::places::volume_icon(&v), None, crate::places::volume_name(&v), false).on_click(move |_, window, cx| {
                let me = me.clone();
                crate::places::mount_volume(v.clone(), move |root, _, cx| { let _ = me.update(cx, |this, cx| this.go(root, cx)); }, window, cx);
            }));
        }
        if !hosts.is_empty() {
            col = col.child(head(t!("Hosts")));
        }
        let holds = |l: &Location| matches!((&cur, l), (Location::Remote(a), Location::Remote(b)) if a.starts_with(b));
        for (i, h) in hosts.into_iter().enumerate() {
            let Some(loc) = crate::hosts_ui::location(&h) else { continue };
            // the folders bookmarked on it, while they are unfolded in the main window
            let rows: Vec<_> = rf_core::hosts::bookmark_rows(&h.bookmarks)
                .into_iter()
                .filter(|_| h.unfolded)
                .filter_map(|r| crate::hosts_ui::bookmark_location(&h, &h.bookmarks[r.ix]).map(|l| (r, l)))
                .collect();
            // (one row is lit: the closest folder that holds the open one, else the host)
            let lit = rows.iter().enumerate().filter(|(_, (_, l))| holds(l)).max_by_key(|(_, (r, _))| r.depth).map(|(k, _)| k);
            let on = lit.is_none() && match (&cur, &loc) { (Location::Remote(a), Location::Remote(b)) => a.scheme() == b.scheme() && a.authority() == b.authority(), _ => false };
            let picture = Some(crate::hosts_ui::host_icon(&h, 16., p, real));
            col = col.child(row(("chooser-host", i).into(), L::Server, picture, h.name.clone(), on).on_click(cx.listener(move |this, _, window, cx| {
                this.go_to(loc.clone(), cx);
                this.focus_after_place(window, cx);
            })));
            for (k, (r, loc)) in rows.into_iter().enumerate() {
                let path = &h.bookmarks[r.ix];
                let label = h.looks.get(path).and_then(|l| l.label.clone()).unwrap_or(r.label);
                let picture = Some(crate::host_icons::mark_element(crate::host_icons::of_bookmark(&h, path), 16., p.text_secondary, p.accent, real));
                let item = row(("chooser-host-folder", i * 1000 + r.ix).into(), L::Folder, picture, label, lit == Some(k)).on_click(cx.listener(move |this, _, window, cx| {
                    this.go_to(loc.clone(), cx);
                    this.focus_after_place(window, cx);
                }));
                col = col.child(div().flex_shrink_0().pl(px(16. + 14. * r.depth.min(4) as f32)).child(item));
            }
        }
        col
    }

    /// After a click on a place the list has the keyboard, but a name being typed keeps it.
    fn focus_after_place(&self, window: &mut Window, cx: &mut App) {
        if self.req.kind != Kind::Save {
            self.focus_list(window, cx);
        }
    }

    /// The controls the program asked for.
    fn choices(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let me = cx.entity().downgrade();
        let set = move |i: usize, v: String, cx: &mut App| {
            let _ = me.update(cx, |this, cx| {
                this.req.choices[i].value = v;
                cx.notify();
            });
        };
        let mut out = Vec::new();
        for (i, c) in self.req.choices.iter().enumerate() {
            let set = set.clone();
            let label = div().text_sm().text_color(p.text_secondary).child(c.label.clone());
            out.push(if c.options.is_empty() {
                let on = c.value == "true";
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(crate::settings_view::switch(("chooser-choice", i), p, on, move |_, cx| set(i, (!on).to_string(), cx)))
                    .child(label)
                    .into_any_element()
            } else {
                let now = c.options.iter().find(|(id, _)| *id == c.value).map(|(_, l)| l.clone()).unwrap_or_default();
                let (options, value) = (c.options.clone(), c.value.clone());
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(label)
                    .child(select_box_h(format!("chooser-choice-{i}"), p, now, 32., move |_| {
                        options.iter().map(|(id, l)| { let (set, id2) = (set.clone(), id.clone()); Row::new(l.clone(), *id == value, move |_, cx| set(i, id2.clone(), cx)) }).collect()
                    }))
                    .into_any_element()
            });
        }
        out
    }
}

/// The chosen file type as the list's filter takes it ("*.png;*.jpg"; empty: every file).
fn patterns(r: &Request) -> String {
    r.filters.get(r.filter).map(|f| f.patterns.join(";")).unwrap_or_default()
}

impl Render for Chooser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let title = self.title();
        window.set_window_title(&title);
        let hidden = cx.global::<crate::settings::Settings>().show_hidden;
        let (ready, accept) = (self.ready(cx), self.accept_label());
        let choices = self.choices(&p, cx);
        // what the button gives back, where the list does not say it
        let sel = self.selection(cx);
        let backdrop = (backdrop(cx), p.dark);
        if self.applied != Some(backdrop) {
            self.applied = Some(backdrop);
            window.set_background_appearance(material(backdrop.0));
        }
        let under = crate::workspace::backdrop_layers(&p, true, window, cx);
        let note: String = match self.req.kind {
            _ if let Some(f) = &self.fetching => {
                let (d, all) = (f.bytes.0.load(Ordering::Relaxed), f.bytes.1.load(Ordering::Relaxed));
                let far = if all > 0 { format!(" {}", crate::i18n::pct(d as f32 * 100. / all as f32)) } else { String::new() };
                format!("{}{far}", t!("Fetching from the server..."))
            }
            Kind::Save if self.server(cx).is_some() => t!("leaf uploads the file once the program has written it.").to_string(),
            Kind::Open if self.req.directory => match self.chosen_folders(cx).as_slice() {
                [one] => one.to_string_lossy().into_owned(),
                many => format!("{} {}", crate::i18n::items(many.len()), t!("selected")),
            },
            Kind::SaveFiles => format!("{} → {}", crate::i18n::items(self.req.names.len()), self.chosen_folders(cx).first().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()),
            Kind::Open if sel.len() > 1 => format!("{} {}", crate::i18n::items(sel.len()), t!("selected")),
            _ => String::new(),
        };
        let me = cx.entity().downgrade();
        let filters = (self.req.filters.len() > 1 || self.req.filters.first().is_some_and(|f| !f.patterns.is_empty())).then(|| {
            let rows: Vec<(String, bool)> = self.req.filters.iter().enumerate().map(|(i, f)| (f.name.clone(), i == self.req.filter)).collect();
            let now = self.req.filters.get(self.req.filter).map(|f| f.name.clone()).unwrap_or_default();
            select_box_h("chooser-filter", &p, now, 32., move |_| {
                rows.iter().enumerate().map(|(i, (l, on))| {
                    let me = me.clone();
                    Row::new(l.clone(), *on, move |_, cx| { let _ = me.update(cx, |this, cx| this.set_filter(i, cx)); })
                }).collect()
            })
        });
        let button = |id: &'static str, label: SharedString, primary: bool| {
            div()
                .id(id)
                .min_w(px(88.))
                .h(px(32.))
                .px_4()
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .rounded(theme::RADIUS_SM)
                .text_sm()
                .whitespace_nowrap()
                .tab_index(0)
                .when(primary, |d| d.bg(p.accent).text_color(p.accent_text))
                .when(!primary, |d| d.bg(p.hover).border_1().border_color(p.border))
                .child(label)
        };
        let bar_w = (f32::from(window.viewport_size().width) - 160.).max(80.);

        v_flex()
            .size_full()
            .relative()
            .bg(p.window_bg)
            .text_color(p.text)
            .children(under)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &GoBack, _, cx| this.view.update(cx, |v, cx| v.back(cx))))
            .on_action(cx.listener(|this, _: &GoForward, _, cx| this.view.update(cx, |v, cx| v.forward(cx))))
            .on_action(cx.listener(|this, _: &GoUp, _, cx| this.view.update(cx, |v, cx| v.up(cx))))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.view.update(cx, |v, cx| v.refresh(cx))))
            .on_action(cx.listener(|this, _: &ToggleHidden, _, cx| this.view.update(cx, |v, cx| v.toggle_hidden(cx))))
            .on_action(cx.listener(|this, _: &NewFolder, _, cx| this.view.update(cx, |v, cx| v.create_new(true, cx))))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| this.search.update(cx, |s, cx| s.focus(window, cx))))
            .on_action(cx.listener(|this, _: &FocusAddress, window, cx| {
                this.address.update(cx, |s, cx| {
                    s.focus(window, cx);
                    let end = s.value().len();
                    s.set_selected_range(0..end, cx);
                })
            }))
            .on_key_down(cx.listener(|_, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" && crate::prompt::current(window, cx).is_none() && crate::fluent_menu::current(window, cx).is_none() {
                    window.remove_window();
                }
            }))
            .when(!crate::settings::has_system_titlebar(window), |d| {
                d.child(
                    TitleBar::new().h(theme::TITLEBAR_H).bg(p.titlebar_bg).border_color(gpui_kit::transparent_black()).child(
                        h_flex()
                            .w(px(bar_w))
                            .min_w_0()
                            .overflow_hidden()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .child(Icon::new(L::FolderOpen).size(px(14.)).flex_shrink_0())
                            .child(div().flex_1().min_w_0().truncate().child(title)),
                    ),
                )
            })
            .child(
                h_flex()
                    .flex_shrink_0()
                    .px_2()
                    .py_1p5()
                    .gap_1()
                    .items_center()
                    .child(self.tool("chooser-back", L::ArrowLeft, false, &p).on_click(cx.listener(|this, _, _, cx| this.view.update(cx, |v, cx| v.back(cx)))))
                    .child(self.tool("chooser-forward", L::ArrowRight, false, &p).on_click(cx.listener(|this, _, _, cx| this.view.update(cx, |v, cx| v.forward(cx)))))
                    .child(self.tool("chooser-up", L::ArrowUp, false, &p).on_click(cx.listener(|this, _, _, cx| this.view.update(cx, |v, cx| v.up(cx)))))
                    .child(self.field(Input::new(&self.address), &p).flex_1())
                    .child(self.field(Input::new(&self.search).cleanable(true).prefix(Icon::new(L::Search).size(px(14.)).text_color(p.text_tertiary)), &p).w(px(180.)).flex_shrink_0())
                    .child(self.tool("chooser-new", L::FolderPlus, false, &p).on_click(cx.listener(|this, _, window, cx| {
                        this.focus_list(window, cx);
                        this.view.update(cx, |v, cx| v.create_new(true, cx));
                    })))
                    .child(self.tool("chooser-hidden", if hidden { L::Eye } else { L::EyeOff }, hidden, &p).on_click(cx.listener(|this, _, _, cx| this.view.update(cx, |v, cx| v.toggle_hidden(cx))))),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(self.sidebar(&p, cx))
                    .child(div().flex_1().min_w_0().h_full().bg(p.content_bg).border_1().border_color(p.border).rounded(theme::RADIUS_SM).overflow_hidden().mr_2().child(self.view.clone())),
            )
            .child(
                v_flex()
                    .flex_shrink_0()
                    .px_3()
                    .py_2p5()
                    .gap_2()
                    .when(self.req.kind == Kind::Save, |d| {
                        d.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(div().flex_shrink_0().text_sm().text_color(p.text_secondary).child(t!("Name")))
                                .child(self.field(Input::new(&self.name), &p).flex_1()),
                        )
                    })
                    .when(!choices.is_empty(), |d| d.child(h_flex().flex_wrap().gap_4().items_center().children(choices)))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(match &self.error {
                                Some(e) => div().flex_1().min_w_0().truncate().text_sm().text_color(p.danger).child(e.clone()),
                                None => div().flex_1().min_w_0().truncate().text_sm().text_color(p.text_secondary).child(note),
                            })
                            .children(filters)
                            .child(button("chooser-cancel", t!("Cancel").into(), false).hover(|s| s.opacity(0.9)).on_click(|_, window, _| window.remove_window()))
                            .child(
                                button("chooser-accept", accept, true)
                                    .when(!ready, |d| d.opacity(0.45))
                                    .when(ready, |d| d.hover(|s| s.opacity(0.9)).on_click(cx.listener(|this, _, window, cx| this.accept(window, cx)))),
                            ),
                    ),
            )
            .children(crate::fluent_menu::current(window, cx))
            .children(crate::prompt::current(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{Kept, Path, PathBuf, Request, Target, look_at, start_folder, stem_len, typed_here, typed_path};

    #[test]
    fn a_typed_name_is_a_place_in_the_folder_unless_it_is_a_full_path() {
        let dir = Path::new("/data/pictures");
        assert_eq!(typed_path("a.png", dir), PathBuf::from("/data/pictures/a.png"));
        assert_eq!(typed_path("sub/a.png", dir), PathBuf::from("/data/pictures/sub/a.png"));
        assert_eq!(typed_path("/tmp/a.png", dir), PathBuf::from("/tmp/a.png"));
        assert_eq!(typed_path("file:///tmp/a.png", dir), PathBuf::from("/tmp/a.png"));
        for (text, here) in [("/a", true), ("~", true), ("~/a", true), ("file:///a", true), ("~a", false), ("a/b", false)] {
            assert_eq!(typed_here(text), here, "{text}");
        }
        assert_eq!(typed_path("~x.png", dir), PathBuf::from("/data/pictures/~x.png"));
        if let Some(home) = dirs::home_dir() {
            assert_eq!(typed_path("~", dir), home);
            assert_eq!(typed_path("~/a.png", dir), home.join("a.png"));
        }
    }

    #[test]
    fn the_ending_of_a_proposed_name_is_not_selected() {
        assert_eq!(stem_len("photo.png"), 5);
        assert_eq!(stem_len("archive.tar.gz"), 7);
        assert_eq!(stem_len("README"), 6);
        assert_eq!(stem_len(".bashrc"), 7);
        assert_eq!(stem_len(""), 0);
    }

    #[test]
    fn the_window_starts_in_a_folder_that_is_there() {
        let root = std::env::temp_dir().join(format!("leaf-chooser-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a")).unwrap();
        let mut k = Kept::default();
        k.folders.insert("app".into(), root.join("a"));
        let ask = |folder: Option<PathBuf>| Request { app: "app".into(), folder, ..Default::default() };
        assert_eq!(start_folder(&ask(Some(root.clone())), &k), root);
        assert_eq!(start_folder(&ask(None), &k), root.join("a"));
        assert_eq!(start_folder(&ask(Some(root.join("gone"))), &k), root.join("a"));
        assert_eq!(start_folder(&ask(Some(root.join("gone/deeper"))), &Kept::default()), root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn what_stands_at_the_target_is_told_apart() {
        let root = std::env::temp_dir().join(format!("leaf-chooser-t-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("f"), b"").unwrap();
        assert!(matches!(look_at(&root), Target::Folder));
        assert!(matches!(look_at(&root.join("f")), Target::Taken));
        assert!(matches!(look_at(&root.join("new")), Target::Free));
        assert!(matches!(look_at(&root.join("no/new")), Target::NoFolder));
        let _ = std::fs::remove_dir_all(&root);
    }
}
