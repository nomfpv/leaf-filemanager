//! Hızlı Bakış penceresi: dinamik başlık çubuğu (görsel içerikte içeriğin üstünde durur, fare
//! durunca gizlenir), eylem düğmeleri, tam ekran, sabitleme.

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::geometry::{self, Rect};
use super::viewer::{Prepared, Probe, Viewer, pick};
use crate::look::config::LookSettings;
use crate::t;
use crate::theme::{self, Palette};

/// The bar that lies over the content (a picture, a video) is shown only while the pointer is in the window's top strip, where the
/// bar is (the user: "sadece üst bar hoverda görünsün"). While it is shown, the pointer's place is looked at this often ...
const BAR_WATCH: Duration = Duration::from_millis(120);
/// ... and the bar goes when this many looks in a row found the pointer away: about a third of a second, so a pointer that slips
/// under the bar and comes back does not make it blink.
const BAR_AWAY_LOOKS: u8 = 3;

/// How many looks in a row found the pointer away from the bar's strip.
#[derive(Default)]
struct BarAway(u8);

impl BarAway {
    /// One look. True when the bar is to go now. The bar's own menu keeps it: the pointer is in the menu then, under the strip.
    fn hide_now(&mut self, over: bool, menu_open: bool) -> bool {
        if over || menu_open {
            self.0 = 0;
            return false;
        }
        self.0 = self.0.saturating_add(1);
        self.0 >= BAR_AWAY_LOOKS
    }
}

pub(crate) use crate::platform::hwnd_of;

pub struct LookWindow {
    pub(crate) path: PathBuf,
    pub(crate) title: SharedString,
    pub(crate) pinned: bool,
    pub(crate) topmost: bool,
    /// Başlık çubuğu içeriğin üstünde durur ve kendiliğinden gizlenir (resim, video).
    pub(crate) overlay_titlebar: bool,
    /// The bar over the content is on the screen (only for `overlay_titlebar`; the other bar is always there).
    chrome_shown: bool,
    more_open: bool,
    /// The line of keys at the bottom is shown (the first three windows of all: `LookSettings::look_hint_seen`).
    hint: bool,
    pub(crate) busy: bool,
    /// Gövdeden sürükleme dosyayı dışarı sürükler (kendi sürüklemesi olmayan içerikte).
    pub(crate) drag_by_body: bool,
    drag_from: Option<Point<Pixels>>,
    pub(crate) hwnd: isize,
    /// Her yüklemede artar: içerik geçiş animasyonu yeniden başlar.
    load_gen: u64,
    /// The file leaf follows on a server: its changes come as messages, so the folder watch leaves it alone (a reload would
    /// lose the place in it).
    tailed: Option<PathBuf>,
    /// The title without the note that following ended (see `tail`).
    followed_title: Option<SharedString>,
    /// Otomatik yeniden yükleme: dosyanın klasörü izlenir.
    _watch: Option<leaf_sys::watch::DirWatch>,
    _watch_task: Option<Task<()>>,
    focus: FocusHandle,
    _hide: Option<Task<()>>,
    /// One more look after the fade-in is over (see `load`).
    _settle: Option<Task<()>>,
    /// The file being opened off the UI thread (a slow place, see `load_in_background`).
    _loading: Option<Task<()>>,
    _subs: Vec<Subscription>,
    viewer: Box<dyn Viewer>,
    /// Pencerenin bizim verdiğimiz son boyutu (pencerenin bildirdiği haliyle).
    programmatic: (f32, f32),
    /// Kullanıcı pencereyi elle boyutladıysa o boyut (bu pencere açık kaldıkça korunur).
    user_size: Option<(f32, f32)>,
    /// The same for the compact cards (a folder, a track: `Prepared::resizable` false), kept apart so that neither takes the
    /// other's place.
    user_card_size: Option<(f32, f32)>,
    /// What is shown is no compact card.
    resizable: bool,
    /// Az önce biz boyutladık: bu süre içindeki boyut değişikliği bizimdir, kullanıcının değil.
    resizing_until: Option<std::time::Instant>,
}

/// The size the window takes for new content, and the share of the work area it may fill. `user`: the size the user gave it for
/// content of this sort, which wins over the content's own; `None`: the window stays exactly as it is, because it has that size
/// already or is maximized.
fn next_size(current: (f32, f32), preferred: (f32, f32), ratio: f32, user: Option<(f32, f32)>, maximized: bool) -> Option<((f32, f32), f32)> {
    match user {
        _ if maximized => None,
        Some(u) if (u.0 - current.0).abs() <= 2.0 && (u.1 - current.1).abs() <= 2.0 => None,
        Some(u) => Some((u, 1.0)),
        None => Some((preferred, ratio)),
    }
}

/// Dosyanın klasöründe değişiklik oldu: yeniden yüklensin mi? Silinme ya da geri gelme her zaman
/// (Bilgi kartına "dosya yok" ile geçilir); içerik değişikliği yalnız otomatik yeniden yükleme açıksa.
fn should_reload(auto_reload: bool, existed: bool, exists: bool, changed: bool) -> bool {
    existed != exists || (auto_reload && exists && changed)
}

/// The same off the UI thread, for a file on a network drive or another slow place: the file is
/// looked at and opened by the background executor (seconds there for a big video's index or a
/// PDF), the viewer picked here and prepared by the caller.
pub(crate) async fn load_viewer(path: PathBuf, cx: &mut AsyncApp) -> (Box<dyn Viewer>, Probe) {
    let probe = cx.background_executor().spawn(async move { Probe::read(&path) }).await;
    let mut viewer = pick(&probe);
    log::debug!("look: {} → {} (opened off the UI thread)", probe.path.display(), viewer.name());
    if let Some(load) = viewer.loader() {
        let p = probe.clone();
        // (a loader that panics hands nothing back: the viewer's `prepare` says it couldn't read the file)
        let loaded = cx.background_executor().spawn(async move { crate::guarded(|| load(&p), || Box::new(())) }).await;
        viewer.take_loaded(loaded);
    }
    (viewer, probe)
}

/// What the window shows while a file in a slow place opens.
pub(crate) struct Opening;

impl Opening {
    pub(crate) fn prepared(path: &std::path::Path) -> Prepared {
        let mut p = Prepared::new((520.0, 220.0), file_title(path).to_string());
        p.drag_by_body = false;
        p
    }
}

impl Viewer for Opening {
    fn name(&self) -> &'static str {
        "opening"
    }
    fn priority(&self) -> i32 {
        i32::MIN
    }
    fn can_handle(&self, _f: &Probe) -> bool {
        false
    }
    fn prepare(&mut self, f: &Probe, _cx: &mut App) -> Prepared {
        Opening::prepared(&f.path)
    }
    fn render(&mut self, window: &mut Window, _cx: &mut App) -> AnyElement {
        let p = Palette::for_window(window);
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(Icon::new(L::LoaderCircle).size(px(20.)).text_color(p.text_secondary))
            .child(div().text_sm().text_color(p.text_secondary).child(t!("Opening…")))
            .into_any_element()
    }
}

/// Dosyaya bakar, görüntüleyiciyi seçer ve hazırlar.
pub(crate) fn prepare_viewer(path: &std::path::Path, cx: &mut App) -> (Box<dyn Viewer>, Prepared) {
    let probe = Probe::read(path);
    let mut viewer = pick(&probe);
    log::debug!("look: {} → {}", path.display(), viewer.name());
    let prepared = viewer.prepare(&probe, cx);
    (viewer, prepared)
}

impl LookWindow {
    pub(crate) fn new(
        path: PathBuf,
        topmost: bool,
        viewer: Box<dyn Viewer>,
        prepared: Prepared,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subs = vec![cx.observe_window_activation(window, |this: &mut Self, window, cx| {
            if window.is_window_active() {
                // tıklanınca ya da öne gelince tuşlar (Esc, Boşluk, F11…) bu pencereye gelsin; a question on the screen keeps the
                // keyboard, a file being edited gets it back in its editor
                if crate::prompt::current(window, cx).is_none() && !this.viewer.take_focus(window, cx) {
                    window.focus(&this.focus, cx);
                }
                return;
            }
            // (a file being edited keeps the window: the user went to another program for a moment)
            if this.pinned || this.viewer.editing(cx) {
                return;
            }
            if cx.global::<LookSettings>().look_close_on_lost_focus {
                window.remove_window();
            }
        })];
        // Who changed the size? Right after our own resize it is us (the window may settle on a
        // size a pixel or a frame off the one asked for); any other change is the user's, and
        // that size is then kept for the next files.
        subs.push(cx.observe_window_bounds(window, |this: &mut Self, window, _| {
            let b = window.bounds();
            let now = (f32::from(b.size.width), f32::from(b.size.height));
            let ours = this.resizing_until.is_some_and(|t| std::time::Instant::now() < t);
            if ours {
                this.programmatic = now;
            } else if !window.is_fullscreen()
                && !window.is_maximized()
                && ((now.0 - this.programmatic.0).abs() > 2.0 || (now.1 - this.programmatic.1).abs() > 2.0)
            {
                if this.resizable {
                    this.user_size = Some(now);
                } else {
                    this.user_card_size = Some(now);
                }
                this.programmatic = now;
            }
        }));
        // the window's close button (and Alt+F4): unsaved edits are asked about first
        let me = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            me.update(cx, |v, cx| {
                if !v.viewer.has_unsaved(cx) {
                    return true;
                }
                v.close(window, cx);
                false
            })
            .unwrap_or(true)
        });
        let focus = cx.focus_handle();
        if cx.global::<LookSettings>().look_focus_on_open {
            window.focus(&focus, cx);
        }
        let hwnd = hwnd_of(window);
        let title = file_title(&path);
        let mut v = Self {
            path,
            title,
            pinned: false,
            topmost,
            overlay_titlebar: false,
            chrome_shown: false,
            more_open: false,
            hint: false,
            busy: false,
            drag_by_body: true,
            drag_from: None,
            hwnd,
            load_gen: 0,
            _watch: None,
            _watch_task: None,
            focus,
            _hide: None,
            _settle: None,
            _loading: None,
            tailed: None,
            followed_title: None,
            _subs: subs,
            viewer,
            programmatic: (0.0, 0.0),
            user_size: None,
            user_card_size: None,
            resizable: true,
            resizing_until: None,
        };
        let b = window.bounds();
        v.programmatic = (f32::from(b.size.width), f32::from(b.size.height));
        v.apply(prepared, false, window, cx);
        // the first three windows say the keys once, at the bottom; after that the line is gone
        if cx.global::<LookSettings>().look_hint_seen < 3 {
            v.hint = true;
            crate::look::config::update(cx, |s| s.look_hint_seen += 1);
        }
        v
    }

    /// Dosyayı yeniden okur ve gösterir. `resize`: yeni dosya, pencere içeriğe göre boyutlanır.
    fn reload_viewer(&mut self, resize: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.viewer.cleanup();
        self._loading = None;
        self.busy = false;
        if leaf_sys::drives::slow_to_read(&self.path) {
            self.load_in_background(resize, window, cx);
            return;
        }
        let (viewer, prepared) = prepare_viewer(&self.path, cx);
        self.viewer = viewer;
        self.apply(prepared, resize, window, cx);
    }

    /// A file on a network drive (or a USB disk, a cloud file not on this PC) is opened off the UI
    /// thread: reading a video's index or a PDF there can take seconds, and the window has to
    /// keep answering meanwhile. It says it is opening until the viewer is ready.
    pub(crate) fn load_in_background(&mut self, resize: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.viewer.cleanup();
        self.viewer = Box::new(Opening);
        self.busy = true;
        self.title = file_title(&self.path);
        window.set_window_title(&self.title);
        cx.notify();
        let path = self.path.clone();
        self._loading = Some(cx.spawn_in(window, async move |this, cx| {
            let (mut viewer, probe) = load_viewer(path, cx).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.path != probe.path {
                    return;
                }
                this.busy = false;
                let prepared = viewer.prepare(&probe, cx);
                this.viewer = viewer;
                this.apply(prepared, resize, window, cx);
            });
        }));
    }

    fn apply(&mut self, mut prepared: Prepared, resize: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay_titlebar = prepared.overlay_titlebar;
        self.drag_by_body = prepared.drag_by_body;
        // a size the user chose comes back after a card, and while the window has it, stays exactly as it is (re-applying it would
        // lose the few pixels between the window's reported size and its frame)
        self.resizable = prepared.resizable;
        let user = if prepared.resizable { self.user_size } else { self.user_card_size };
        let shown = window.bounds().size;
        let keep_user_size = match next_size((f32::from(shown.width), f32::from(shown.height)), prepared.preferred, prepared.fit_ratio, user, window.is_maximized()) {
            Some((size, ratio)) => {
                (prepared.preferred, prepared.fit_ratio) = (size, ratio);
                false
            }
            None => true,
        };
        if resize && !window.is_fullscreen() && !keep_user_size {
            let b = window.bounds();
            let cur = (f32::from(b.size.width), f32::from(b.size.height));
            // (a size the user dragged to is recorded by the bounds observer, see `new`)
            let w = leaf_sys::look::win::work_area_of(self.hwnd);
            let screen = super::screen_rect(window.display(cx).or_else(|| cx.primary_display()));
            let work = geometry::work_area(Rect { x: w[0], y: w[1], w: w[2], h: w[3] }, screen);
            let size = geometry::fit(prepared.preferred, work, prepared.fit_ratio);
            let old = Rect { x: f32::from(b.origin.x), y: f32::from(b.origin.y), w: cur.0, h: cur.1 };
            let r = geometry::relocate(old, size, work);
            self.resizing_until = Some(std::time::Instant::now() + Duration::from_millis(400));
            // Not from inside this update: SetWindowPos delivers the new size at once, while the
            // app is still borrowed, and GPUI drops it ("handling resize: RefCell already
            // borrowed"); the window then grows but the content stays at the old size. A task runs
            // after the update, when the size change reaches GPUI normally.
            let (hwnd, rect, scale) = (self.hwnd, [r.x, r.y, r.w, r.h], window.scale_factor());
            cx.spawn(async move |_, _| leaf_sys::look::win::set_rect(hwnd, rect, scale)).detach();
            self.programmatic = size;
        }
        self.title = prepared.title.into();
        self.followed_title = None;
        self.load(window, cx);
    }

    /// Yeni dosyayı gösterir (aynı pencerede).
    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.set_window_title(&self.title);
        self.more_open = false;
        self.load_gen += 1;
        self.watch(window, cx);
        // The fade-in starts at opacity 0 and needs frames to finish. A viewer that has nothing more to say (the hex dump) asks for
        // none, and the follow-up frame the animation asks for can be lost when the window opens inside an update: the window then
        // stayed empty (opacity 0) until the pointer moved. One more look after the fade does it.
        self._settle = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
        // Checks (tools/TESTING.md): `LEAF_CHECK_KEYS=e` (or `r`, `s`) presses that key once, 1.5 s after the first file opened.
        if let Some(keys) = std::env::var("LEAF_CHECK_KEYS").ok().filter(|k| !k.is_empty() && self.load_gen == 1) {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(1500)).await;
                for k in keys.split(',') {
                    let _ = this.update_in(cx, |v, window, cx| {
                        if v.viewer.on_key(k.trim(), &Modifiers::default(), window, cx) {
                            cx.notify();
                        }
                    });
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// Ayar açıksa dosya değişince yeniden yükler (klasör izlenir, dosyanın zamanı ve boyutu karşılaştırılır).
    fn watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._watch = None;
        self._watch_task = None;
        let Some(dir) = self.path.parent().map(|d| d.to_path_buf()) else { return };
        let stamp = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| (m.modified().ok(), m.len()));
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        let Ok(w) = leaf_sys::watch::watch_dir(&dir, Duration::from_millis(300), move || {
            let _ = tx.unbounded_send(());
        }) else {
            return;
        };
        self._watch = Some(w);
        let path = self.path.clone();
        let mut last = stamp(&path);
        self._watch_task = Some(cx.spawn_in(window, async move |this, cx| {
            use futures::StreamExt;
            while rx.next().await.is_some() {
                let now = stamp(&path);
                let auto = this.update(cx, |_, cx| cx.global::<LookSettings>().look_auto_reload).unwrap_or(false);
                let reload = should_reload(auto, last.is_some(), now.is_some(), now != last);
                last = now;
                if reload {
                    let _ = this.update_in(cx, |v, window, cx| {
                        // (not under the editor: a change on disk is asked about when the edits are saved)
                        if v.path == path && v.tailed.as_ref() != Some(&path) && !v.viewer.editing(cx) {
                            v.reload_viewer(false, window, cx);
                        }
                    });
                }
            }
        }));
    }

    /// Runs `go` now, or, while there are unsaved edits, once the user saved them or gave them up; Cancel runs nothing. Every way
    /// out of a file (another file, a reload, closing) goes through here, so none drops edits without asking.
    fn leave_then(&mut self, window: &mut Window, cx: &mut Context<Self>, go: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static) {
        if !self.viewer.has_unsaved(cx) {
            return go(self, window, cx);
        }
        let me = cx.weak_entity();
        self.viewer.ask_to_leave(
            Box::new(move |window, cx| {
                let _ = me.update(cx, |v, cx| go(v, window, cx));
            }),
            window,
            cx,
        );
    }

    /// Closes the window, asking first about unsaved edits. True: closed now.
    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let now = !self.viewer.has_unsaved(cx);
        self.leave_then(window, cx, |_, window, _| window.remove_window());
        now
    }

    /// leaf-look is to quit: true when this window asked about unsaved edits first (`then` runs once they are saved or given up).
    pub(crate) fn ask_before_quit(&mut self, then: fn(&mut App), window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.viewer.has_unsaved(cx) {
            return false;
        }
        self.leave_then(window, cx, move |_, _, cx| cx.defer(then));
        true
    }

    pub(crate) fn set_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_then(window, cx, move |v, window, cx| {
            v.path = path;
            v.reload_viewer(true, window, cx);
        });
    }

    /// The followed file shown here changed (or following just started). A viewer that cannot take that in reads it again,
    /// whatever "Reload when the file changes" says.
    pub(crate) fn tail(&mut self, step: super::ipc::TailStep, window: &mut Window, cx: &mut Context<Self>) {
        self.tailed = Some(self.path.clone());
        // "Disconnect" on the server: what was read stays, and the title says it no longer grows
        if step == super::ipc::TailStep::Ended {
            if self.followed_title.is_none() {
                self.followed_title = Some(self.title.clone());
                self.title = format!("{} ({})", self.title, t!("disconnected, no longer followed")).into();
                window.set_window_title(&self.title);
                cx.notify();
            }
            return;
        }
        if let Some(title) = self.followed_title.take() {
            self.title = title;
            window.set_window_title(&self.title);
            cx.notify();
        }
        if !self.viewer.editing(cx) && !self.viewer.tail(step, cx) && step != super::ipc::TailStep::Open {
            self.reload_viewer(false, window, cx);
        }
    }

    /// F5 / Yeniden yükle: aynı dosya, aynı boyut.
    pub(crate) fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_then(window, cx, |v, window, cx| v.reload_viewer(false, window, cx));
    }

    pub(crate) fn set_topmost(&mut self, on: bool, cx: &mut Context<Self>) {
        self.topmost = on;
        leaf_sys::look::win::set_topmost(self.hwnd, on);
        cx.notify();
    }

    /// The pointer moved over the content. The bar that lies over a picture or a video comes when the pointer enters the window's top
    /// strip, where the bar is; it used to come with every movement anywhere in the window and stay for a second and a half.
    fn pointer_moved(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.overlay_titlebar || self.chrome_shown || at.y < px(0.) || at.y >= theme::TITLEBAR_H {
            return;
        }
        self.chrome_shown = true;
        cx.notify();
        self.watch_bar(window, cx);
    }

    /// While the bar is shown: looks where the pointer is a few times a second and takes the bar away when it has left the strip.
    /// The pointer itself is asked, not the toolkit's events: over the bar the window gets no ordinary mouse messages (it is a
    /// caption to Windows), and a pointer that leaves the window sends none at all.
    fn watch_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hwnd = self.hwnd;
        let strip = (f32::from(theme::TITLEBAR_H) * window.scale_factor()).round() as i32;
        self._hide = Some(cx.spawn_in(window, async move |this, cx| {
            let mut away = BarAway::default();
            loop {
                cx.background_executor().timer(BAR_WATCH).await;
                let over = leaf_sys::look::win::pointer_in_top_strip(hwnd, strip);
                let go_on = this.update(cx, |v, cx| {
                    if !v.chrome_shown {
                        return false;
                    }
                    if away.hide_now(over, v.more_open) {
                        v.chrome_shown = false;
                        cx.notify();
                        return false;
                    }
                    true
                });
                if !matches!(go_on, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn open_file(&self) {
        let p = self.path.clone();
        leaf_sys::sta::run(move |_| {
            crate::open_rules_page::follow_file();
            if let Err(e) = leaf_sys::openrules::open(&p) {
                log::warn!("look open: {e:#}");
            }
        });
    }

    /// Windows' share sheet for the shown file, over leaf-look's window (`leaf_sys::share`, issue 48).
    fn share(&self, window: &Window, cx: &mut App) {
        crate::share::open(hwnd_of(window), vec![self.path.clone()], cx);
    }

    fn open_with(&self) {
        let p = self.path.clone();
        leaf_sys::sta::run(move |_| {
            if let Err(e) = leaf_sys::shell::open_with(&p) {
                log::warn!("look open with: {e:#}");
            }
        });
    }

    fn drag_out(&self) {
        let items = vec![self.path.clone()];
        let ui_thread = leaf_sys::input::current_thread_id();
        leaf_sys::input::release_capture();
        leaf_sys::sta::run(move |owner| {
            if let Err(e) = leaf_sys::dnd::drag_out(owner, ui_thread, &items) {
                log::warn!("look drag: {e:#}");
            }
        });
    }

    fn is_executable(&self) -> bool {
        let ext = self.path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        matches!(ext.as_str(), "exe" | "bat" | "cmd" | "msi" | "lnk" | "ps1" | "com")
    }

    fn button(&self, id: &'static str, icon: L, tip: SharedString, active: bool, p: &Palette) -> Stateful<Div> {
        div()
            .id(id)
            .size(px(32.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .when(active, |d| d.bg(p.selection))
            .hover(|s| s.bg(p.hover))
            .active(|s| s.bg(p.pressed))
            // The button lies on the bar's drag area, which is a caption to Windows. A press there that nobody stops goes to Windows'
            // own caption handling, which waits to see whether the window is being dragged and swallows the release: the click never
            // came (the user: "üstte tut seçeneği kapatılmıyor"). Stopped here, the press is the button's alone and the release
            // arrives; the rest of the bar still drags the window.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(Icon::new(icon).size(px(16.)))
            .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
    }

    /// `width`: the window's width (logical px), which the bar's own content must stay within.
    fn render_bar(&mut self, p: &Palette, width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let show_reload = cx.global::<LookSettings>().look_show_reload;
        let run_tip: SharedString = if self.is_executable() { t!("Run").into() } else { t!("Open").into() };
        let overlay = self.overlay_titlebar;
        let buttons = h_flex()
            .gap_0p5()
            .items_center()
            .child(self.button("look-pin", if self.pinned { L::PinOff } else { L::Pin }, t!("Pin").into(), self.pinned, p).on_click(
                cx.listener(|_, _, _, cx| {
                    cx.defer(super::LookManager::pin_current);
                }),
            ))
            // (not on Linux: a window cannot ask to stay on top there)
            .when(cfg!(windows), |d| {
                d.child(self.button("look-top", L::Layers, t!("Keep on top").into(), self.topmost, p).on_click(cx.listener(|v, _, _, cx| {
                    let on = !v.topmost;
                    v.set_topmost(on, cx);
                })))
            })
            .child(self.button("look-share", L::Share, t!("Share").into(), false, p).on_click(cx.listener(|v, _, window, cx| v.share(window, cx))))
            .child(
                self.button("look-openwith", L::AppWindow, t!("Open with").into(), false, p)
                    .on_click(cx.listener(|v, _, _, _| v.open_with())),
            )
            .child(self.button("look-open", L::ExternalLink, run_tip, false, p).on_click(cx.listener(|v, _, window, cx| {
                v.leave_then(window, cx, |v, window, _| {
                    v.open_file();
                    window.remove_window();
                });
            })))
            .when(show_reload, |d| {
                d.child(self.button("look-reload", L::RefreshCw, t!("Reload").into(), false, p).on_click(cx.listener(|v, _, window, cx| {
                    v.reload(window, cx);
                })))
            })
            .child(self.button("look-more", L::Ellipsis, t!("More").into(), self.more_open, p).on_click(cx.listener(|v, _, _, cx| {
                v.more_open = !v.more_open;
                cx.notify();
            })));
        TitleBar::new()
            .h(theme::TITLEBAR_H)
            .bg(if overlay { hsla(0., 0., 0., 0.55) } else { p.titlebar_bg })
            .border_color(gpui_kit::transparent_black())
            .when(overlay, |b| b.text_color(white()))
            .child(
                h_flex()
                    .id("look-bar")
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    // a long name gives way: it is cut with "…", and the buttons and the window's own controls keep their place. The
                    // toolkit's bar row does not shrink below what is in it, so this row is held to the room left of the controls (the
                    // bar's 12 px of padding and three 34 px controls)
                    .max_w(px((width - 12.0 - 3.0 * 34.0 - 4.0).max(120.0)))
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .when(self.busy, |d| d.child(Icon::new(L::LoaderCircle).size(px(14.)).flex_shrink_0()))
                            // unsaved edits: a dot before the name
                            .when(self.viewer.has_unsaved(cx), |d| d.child(div().size(px(7.)).flex_shrink_0().rounded_full().bg(p.accent)))
                            .child(div().flex_1().min_w_0().truncate().child(self.title.clone())),
                    )
                    .child(buttons.flex_shrink_0()),
            )
    }

    fn render_more(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let show_reload = cx.global::<LookSettings>().look_show_reload;
        let item = |id: &'static str, label: &'static str| {
            div().id(id).px_3().py_1p5().rounded(theme::RADIUS_SM).text_sm().hover(|s| s.bg(p.hover)).child(label)
        };
        v_flex()
            .absolute()
            .top(theme::TITLEBAR_H)
            .right(px(150.))
            .w(px(220.))
            .p_1()
            // a press on the menu is not also a press on the content under it (a video would pause)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .bg(p.card_bg)
            .border_1()
            .border_color(p.border)
            .rounded(theme::RADIUS_SM)
            .shadow_lg()
            .text_color(p.text)
            .when(!show_reload, |d| {
                d.child(item("more-reload", t!("Reload")).on_click(cx.listener(|v, _, window, cx| {
                    v.more_open = false;
                    v.reload(window, cx);
                })))
            })
            .child(item("more-copy", t!("Copy path")).on_click(cx.listener(|v, _, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(v.path.to_string_lossy().into_owned()));
                v.more_open = false;
                cx.notify();
            })))
            // görüntüleyicinin kendi eylemleri
            .children(self.viewer.more_menu().into_iter().enumerate().map(|(i, m)| {
                let action = m.action.clone();
                div()
                    .id(("more-viewer", i))
                    .px_3()
                    .py_1p5()
                    .rounded(theme::RADIUS_SM)
                    .text_sm()
                    .hover(|s| s.bg(p.hover))
                    .child(m.label.clone())
                    .on_click(cx.listener(move |v, _, window, cx| {
                        v.more_open = false;
                        action(window, cx);
                        cx.notify();
                    }))
            }))
            // the keys of this kind of file (while editing, the editor's own are the items above)
            .when(!self.viewer.editing(cx), |d| {
                d.child(div().mx_2().my_1().h(px(1.)).bg(p.divider))
                    .child(div().px_3().pt_1().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.text_secondary).child(t!("Keys")))
                    .children(keys_for(self.viewer.name()).iter().map(|(k, what)| {
                        h_flex()
                            .px_3()
                            .py_0p5()
                            .gap_2()
                            .text_xs()
                            .text_color(p.text_secondary)
                            .child(div().w(px(76.)).flex_shrink_0().text_color(p.text).child(*k))
                            .child(div().flex_1().min_w_0().child(crate::i18n::t(what)))
                    }))
            })
            .child(div().mx_2().my_1().h(px(1.)).bg(p.divider))
            .child(item("more-guide", t!("How to use the viewer")).on_click(cx.listener(|v, _, _, cx| {
                v.more_open = false;
                super::app::open_guide();
                cx.notify();
            })))
    }

    /// Görüntüleyicinin içeriği; gövdeden sürükleme dosyayı dışarı sürükler.
    fn render_content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let inner = self.viewer.render(window, cx);
        v_flex()
            .id("look-content")
            .size_full()
            // dosyayı pencereden sürükleyip bırakma (Explorer'a, masaüstüne…)
            // (not while editing: a drag there selects text)
            .on_mouse_down(MouseButton::Left, cx.listener(|v, ev: &MouseDownEvent, _, cx| {
                v.drag_from = (v.drag_by_body && ev.click_count == 1 && !v.viewer.editing(cx)).then_some(ev.position);
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|v, _: &MouseUpEvent, _, _| v.drag_from = None))
            .on_mouse_move(cx.listener(|v, ev: &MouseMoveEvent, _, _| {
                if let Some(from) = v.drag_from {
                    if ev.pressed_button == Some(MouseButton::Left) && (ev.position - from).magnitude() > 6.0 {
                        v.drag_from = None;
                        v.drag_out();
                    }
                }
            }))
            .child(inner)
            .into_any_element()
    }
}

/// The keys of the viewer for this kind of file (`Viewer::name`): the ones every file has, then the file type's own. The same keys the
/// window and the viewers handle (`on_key` here and in `viewers/`).
fn keys_for(name: &str) -> Vec<(&'static str, &'static str)> {
    let mut k: Vec<(&'static str, &'static str)> = vec![
        ("Space, Esc", "Closes the viewer"),
        ("Arrows", "The next and the previous item"),
        ("Enter", "Opens it with its own program"),
        ("F5", "Reads the file again"),
        ("F11", "Full screen"),
    ];
    match name {
        "text" => k.extend([
            ("E", "Edits the file"),
            ("Alt+L", "Line numbers on or off"),
            ("Alt+Z", "Word wrap on or off"),
            ("Alt+F", "Follows the end of a growing file"),
        ]),
        "markdown" | "csv" => k.push(("E", "Edits the file")),
        "image" => k.extend([("R", "Turns it to the right"), ("Shift+R", "Turns it to the left"), ("S", "Slideshow of the folder")]),
        _ => {}
    }
    k
}

fn file_title(p: &std::path::Path) -> SharedString {
    let title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string_lossy().into_owned());
    crate::rtl::display_text(&title).into()
}

impl Render for LookWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        super::trace::mark("window drawn");
        let p = Palette::for_window(window);
        let overlay = self.overlay_titlebar;
        let show_bar = !overlay || self.chrome_shown || self.more_open;
        let content = self.render_content(window, cx);
        // geçiş: yeni içerik kısa bir solmayla gelir
        let content = if cx.global::<LookSettings>().look_transition {
            div()
                .size_full()
                .child(content)
                .with_animation(("look-fade", self.load_gen), Animation::new(Duration::from_millis(140)), |d, t| d.opacity(t))
                .into_any_element()
        } else {
            content
        };
        let width = f32::from(window.viewport_size().width);
        let bar = show_bar.then(|| self.render_bar(&p, width, cx).into_any_element());
        let more = self.more_open.then(|| self.render_more(&p, cx).into_any_element());
        div()
            .id("look-root")
            .relative()
            .size_full()
            .track_focus(&self.focus)
            .text_color(p.text)
            .when(!overlay, |d| d.bg(p.window_bg))
            .when_some(cx.global::<LookSettings>().look_backdrop_color, |d, c| d.bg(rgb(c)))
            .on_mouse_move(cx.listener(|v, ev: &MouseMoveEvent, window, cx| v.pointer_moved(ev.position, window, cx)))
            .on_key_down(cx.listener(|v, ev: &KeyDownEvent, window, cx| {
                // (a question on the screen has the keys)
                if crate::prompt::current(window, cx).is_some() {
                    return;
                }
                let k = ev.keystroke.key.as_str();
                let m = &ev.keystroke.modifiers;
                // (the open menu goes first, the window only with the next Esc)
                if v.more_open && k == "escape" {
                    v.more_open = false;
                    cx.notify();
                    return;
                }
                // While a file is being edited its keys are the editor's (Space and the arrows must not close or step): only Esc,
                // which the editor passes on when it has nothing to close, and the modified keys (Ctrl+S) reach the viewer.
                if v.viewer.editing(cx) {
                    if m.control || m.alt || m.platform || (k == "escape" && !m.shift) {
                        if v.viewer.on_key(k, m, window, cx) {
                            cx.notify();
                        }
                    }
                    return;
                }
                if m.control || m.alt || m.shift || m.platform {
                    if v.viewer.on_key(k, m, window, cx) {
                        cx.notify();
                    }
                    return;
                }
                match k {
                    "escape" | "space" => {
                        v.close(window, cx);
                    }
                    "enter" => v.leave_then(window, cx, |v, window, _| {
                        v.open_file();
                        window.remove_window();
                    }),
                    // E: the text viewer's editor; R and S: the picture viewer's turn and slideshow
                    "e" | "r" | "s" => {
                        if v.viewer.on_key(k, m, window, cx) {
                            cx.notify();
                        }
                    }
                    "f11" => window.toggle_fullscreen(),
                    "f5" => v.reload(window, cx),
                    // The previous and the next item of the list the preview was opened from (issue 42: "the left and right arrow keys
                    // do not work for navigating to the previous or next image"). Up and down too, as in the list itself. A viewer
                    // that uses a key of these itself (text scrolls with up and down) has it first.
                    "left" | "right" | "up" | "down" => {
                        if v.viewer.on_key(k, m, window, cx) {
                            cx.notify();
                        } else {
                            crate::look::app::step(matches!(k, "right" | "down"));
                        }
                    }
                    _ => {}
                }
            }))
            .map(|d| {
                if overlay {
                    // içerik tüm pencereyi kaplar, çubuk üstünde
                    // A press on the bar is not also a press on the content under it (the pin button paused the video). The bar takes
                    // the mouse by OCCLUDING the content, not by stopping the press: a press on the bar's drag area reaches Windows as
                    // a press on a caption only when nobody stopped it (the toolkit answers the message itself otherwise), and with
                    // the press stopped the window of a picture or a video could not be moved by its bar (the user's report).
                    // (When the bar comes and goes is `pointer_moved` and `watch_bar`.)
                    d.child(div().absolute().inset_0().child(content)).when_some(bar, |d, bar| d.child(div().absolute().top_0().left_0().right_0().occlude().child(bar)))
                } else {
                    d.child(
                        v_flex()
                            .size_full()
                            .when_some(bar, |d, bar| d.child(bar))
                            .child(div().flex_1().min_h_0().child(content)),
                    )
                }
            })
            .when_some(more, |d, m| {
                // click-away layer under the menu: a press outside closes it and does nothing else (also on "⋯", which would
                // otherwise open it again)
                let away = cx.listener(|v: &mut Self, _: &MouseDownEvent, _, cx| {
                    v.more_open = false;
                    cx.stop_propagation();
                    cx.notify();
                });
                let away = std::rc::Rc::new(away);
                let right = away.clone();
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(MouseButton::Left, move |ev, window, cx| away(ev, window, cx))
                        .on_mouse_down(MouseButton::Right, move |ev, window, cx| right(ev, window, cx)),
                )
                .child(m)
            })
            .when(self.hint && !self.viewer.editing(cx), |d| {
                // (a video has its controls at the bottom: the line stands above them)
                let lift = if self.viewer.name() == "video" { 64. } else { 10. };
                let text = match self.viewer.name() {
                    "text" | "markdown" | "csv" => t!("Space closes, E edits, arrows step"),
                    "image" => t!("Space closes, R turns, arrows step"),
                    _ => t!("Space closes, arrows step"),
                };
                d.child(
                    div().absolute().bottom(px(lift)).left_0().right_0().flex().justify_center().child(
                        div()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .bg(p.card_bg)
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.text_secondary)
                            .child(text),
                    ),
                )
            })
            // questions (unsaved edits, a file changed on disk) are drawn over the window
            .children(crate::prompt::current(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{BAR_AWAY_LOOKS, BarAway, next_size, should_reload};

    #[test]
    fn the_users_size_comes_back_after_a_folder_card() {
        let user = Some((900.0, 700.0));
        // on a folder card's size, a picture follows: back to the user's size, not the picture's
        assert_eq!(next_size((520.0, 210.0), (400.0, 300.0), 0.8, user, false), Some(((900.0, 700.0), 1.0)));
        // maximized: left alone, with and without a size of the user's
        assert_eq!(next_size((1920.0, 1040.0), (400.0, 300.0), 0.8, user, true), None);
        assert_eq!(next_size((1920.0, 1040.0), (400.0, 300.0), 0.8, None, true), None);
        // at the user's size already: left as it is
        assert_eq!(next_size((900.0, 701.0), (400.0, 300.0), 0.8, user, false), None);
        assert_eq!(next_size((520.0, 210.0), (400.0, 300.0), 0.8, None, false), Some(((400.0, 300.0), 0.8)));
    }

    #[test]
    fn the_bar_goes_after_the_pointer_was_away_a_few_looks_in_a_row() {
        let mut a = BarAway::default();
        assert!(!a.hide_now(true, false), "over the bar: it stays");
        for _ in 1..BAR_AWAY_LOOKS {
            assert!(!a.hide_now(false, false), "away for a moment: not yet");
        }
        assert!(a.hide_now(false, false), "away long enough");
        // a pointer that slips under the bar and comes back starts the count again
        let mut b = BarAway::default();
        assert!(!b.hide_now(false, false));
        assert!(!b.hide_now(true, false));
        for _ in 1..BAR_AWAY_LOOKS {
            assert!(!b.hide_now(false, false));
        }
        assert!(b.hide_now(false, false));
        // the bar's menu is open: the pointer is in the menu, and the bar stays however long
        let mut c = BarAway::default();
        for _ in 0..20 {
            assert!(!c.hide_now(false, true));
        }
        assert!(!c.hide_now(false, false), "the menu closed just now: the count starts here");
    }

    #[test]
    fn deleted_or_restored_file_always_reloads() {
        // dosya silindi: ayar kapalı olsa da Bilgi kartına geçilir
        assert!(should_reload(false, true, false, true));
        // geri geldi
        assert!(should_reload(false, false, true, true));
        // içerik değişti: yalnız otomatik yeniden yükleme açıksa
        assert!(!should_reload(false, true, true, true));
        assert!(should_reload(true, true, true, true));
        // klasörde başka bir dosya değişti
        assert!(!should_reload(true, true, true, false));
    }
}
