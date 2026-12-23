//! The Servers page (`Location::Servers`): everything remote in one place. A field to connect, the saved servers as cards with
//! their state and bookmarks, what the local network announces, and the transfers to servers that are running.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::Location;
use rf_core::hosts::Host;

use crate::t;
use crate::theme::{self, Palette};

/// Space left and right of the page.
const PAD: f32 = 16.;
/// The network is asked again after this long (the look takes seconds).
const DISCOVER_EVERY: Duration = Duration::from_secs(60);

/// (name, address) of the machines the network announced last, and when.
static FOUND: Mutex<(Vec<(String, String)>, Option<Instant>)> = Mutex::new((Vec::new(), None));
static DISCOVERING: AtomicBool = AtomicBool::new(false);

pub fn found_now() -> Vec<(String, String)> {
    FOUND.lock().unwrap_or_else(|e| e.into_inner()).0.clone()
}

/// Looks the network up on a worker when the last look is old; `cx` is redrawn when the answer is there. Where the system
/// announces nothing to leaf (Windows), nothing is asked.
pub fn discover<T: 'static>(cx: &mut Context<T>) {
    if !leaf_sys::network::DISCOVERS || crate::mockup_demo::on() {
        return;
    }
    let fresh = FOUND.lock().unwrap_or_else(|e| e.into_inner()).1.is_some_and(|at| at.elapsed() < DISCOVER_EVERY);
    if fresh || DISCOVERING.swap(true, Ordering::AcqRel) {
        return;
    }
    let work = cx.background_spawn(async move {
        let found: Vec<(String, String)> = leaf_sys::network::servers().into_iter().map(|s| (s.name, s.uri)).collect();
        *FOUND.lock().unwrap_or_else(|e| e.into_inner()) = (found, Some(Instant::now()));
        DISCOVERING.store(false, Ordering::Release);
    });
    cx.spawn(async move |this, cx| {
        work.await;
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

/// What the page asks of the tab it is in.
pub enum ServersEvent {
    Go(Location),
    NewTab(Location),
    /// Right-click on a server's card: the sidebar's menu for it.
    HostMenu(String),
    /// Right-click on a bookmark's chip.
    BookmarkMenu(String, String),
}

pub struct ServersView {
    field: Entity<InputState>,
    width: f32,
    /// Saved servers at the last draw.
    count: usize,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ServersEvent> for ServersView {}

impl ServersView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let field = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Connect: a name, an IP address or \\\\server\\share")));
        let mut subs = vec![cx.subscribe_in(&field, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.connect(window, cx);
            }
        })];
        if let Some(ops) = cx.try_global::<crate::status_center::OpsGlobal>().map(|g| g.0.clone()) {
            subs.push(cx.observe(&ops, |_, _, cx| cx.notify()));
        }
        Self { field, width: 800., count: 0, _subs: subs }
    }

    /// The status line's words.
    pub fn status_text(&self) -> String {
        match self.count {
            0 => String::new(),
            1 => t!("1 server").to_string(),
            n => format!("{n} {}", t!("servers")),
        }
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.field.read(cx).value().trim().to_string();
        self.field.update(cx, |s, cx| s.set_value("", window, cx));
        crate::connect_box::open(&text, window, cx);
    }

    fn section(p: &Palette, title: String) -> Div {
        div().pt_2().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.text_tertiary).child(title)
    }

    fn card(&self, i: usize, h: Host, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let state = crate::hosts_ui::state_of(&h, p, cx);
        let loc = crate::hosts_ui::location(&h);
        let (l1, l2) = (loc.clone(), loc);
        let (menu, menu2) = (h.name.clone(), h.name.clone());
        let group = SharedString::from(format!("server-card-{i}"));
        let kind = format!("{} \u{b7} {}", crate::i18n::td(h.kind.label()), crate::hosts_ui::subtitle(&h));
        let line = |text: String| div().min_w_0().truncate().text_xs().text_color(p.text_secondary).child(text);
        let mut chips = h_flex().flex_wrap().gap_1();
        for (k, path) in h.bookmarks.iter().enumerate() {
            let Some(to) = crate::hosts_ui::bookmark_location(&h, path) else { continue };
            let label = h.looks.get(path).and_then(|l| l.label.clone()).unwrap_or_else(|| path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path).to_string());
            let mark = crate::host_icons::mark_element(crate::host_icons::of_bookmark(&h, path), 12., p.text_secondary, p.accent, crate::logos::on(cx));
            let (host, path) = (h.name.clone(), path.clone());
            let to2 = to.clone();
            chips = chips.child(
                h_flex()
                    .id(("server-bm", i * 1000 + k))
                    .max_w_full()
                    .h(px(22.))
                    .px_2()
                    .gap_1()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .border_1()
                    .border_color(p.border)
                    .text_xs()
                    .hover(|s| s.bg(p.hover))
                    .child(mark)
                    .child(div().min_w_0().truncate().child(label))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(ServersEvent::Go(to.clone()));
                    }))
                    .on_mouse_down(MouseButton::Middle, cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(ServersEvent::NewTab(to2.clone()));
                    }))
                    .on_mouse_down(MouseButton::Right, cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(ServersEvent::BookmarkMenu(host.clone(), path.clone()));
                    })),
            );
        }
        v_flex()
            .id(("server-card", i))
            .group(group.clone())
            .p_3()
            .gap_2()
            .min_w_0()
            .rounded(px(p.tile_radius))
            .bg(p.tile_bg)
            .border_1()
            .border_color(p.border)
            .cursor_pointer()
            .hover(|s| s.bg(p.tile_hover))
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(crate::hosts_ui::host_icon(&h, 28., p, crate::logos::on(cx)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_sm().child(h.name.clone()))
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(div().size(px(7.)).flex_shrink_0().rounded_full().bg(state.dot))
                                    .child(line(state.text)),
                            )
                            .child(line(kind)),
                    )
                    .child(
                        div()
                            .id(("server-more", i))
                            .size(px(24.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme::RADIUS_SM)
                            .invisible()
                            .group_hover(group, |s| s.visible())
                            .hover(|s| s.bg(p.hover))
                            .child(Icon::new(L::Ellipsis).size(px(16.)).text_color(p.text_secondary))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.stop_propagation();
                                cx.emit(ServersEvent::HostMenu(menu.clone()));
                            })),
                    ),
            )
            .when_some(state.shell_note, |d, note| d.child(div().text_xs().text_color(p.text_tertiary).child(note)))
            .when(!h.bookmarks.is_empty(), |d| d.child(chips))
            .on_click(cx.listener(move |_, _, _, cx| {
                if let Some(l) = l1.clone() {
                    cx.emit(ServersEvent::Go(l));
                }
            }))
            .on_mouse_down(MouseButton::Middle, cx.listener(move |_, _, _, cx| {
                if let Some(l) = l2.clone() {
                    cx.emit(ServersEvent::NewTab(l));
                }
            }))
            .on_mouse_down(MouseButton::Right, cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(ServersEvent::HostMenu(menu2.clone()));
            }))
            .into_any_element()
    }
}

impl Render for ServersView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let hosts = crate::hosts_ui::all(cx);
        self.count = hosts.len();
        crate::hosts_ui::refresh_probes(&hosts, cx);
        discover(cx);
        let width = (self.width - 2. * PAD).max(200.);
        let grid = || div().grid().grid_cols(crate::folder_view::tile_cols(width, 280., 420., 12.)).gap_3();

        let connect = h_flex()
            .gap_2()
            .flex_wrap()
            .items_center()
            .child(
                h_flex()
                    .flex_1()
                    .min_w(px(220.))
                    .h(px(34.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .bg(p.content_bg)
                    .border_1()
                    .border_color(p.border)
                    .child(Icon::new(L::Server).size(px(14.)).flex_shrink_0().text_color(p.text_tertiary))
                    .child(div().flex_1().min_w_0().child(Input::new(&self.field).appearance(false))),
            )
            .child(
                div()
                    .id("servers-connect")
                    .h(px(34.))
                    .px_4()
                    .flex()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .bg(p.accent)
                    .text_color(p.accent_text)
                    .text_sm()
                    .cursor_pointer()
                    .child(t!("Connect"))
                    .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
            );

        let mut body = v_flex().w_full().p(px(PAD)).gap_3().child(connect);

        if hosts.is_empty() {
            body = body.child(
                v_flex()
                    .py_6()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(L::Server).size(px(40.)).text_color(p.text_tertiary))
                    .child(div().text_sm().text_color(p.text_secondary).child(t!("Type the name or address of a computer, NAS or server above, and leaf finds out how to reach its files."))),
            );
        }
        // those without a group first, then group by group
        let groups = crate::hosts_ui::groups(&hosts);
        for group in std::iter::once(None).chain(groups.into_iter().map(Some)) {
            let inside: Vec<(usize, Host)> = hosts.iter().cloned().enumerate().filter(|(_, h)| h.group == group).collect();
            if inside.is_empty() {
                continue;
            }
            if let Some(g) = group {
                body = body.child(Self::section(&p, g));
            }
            let mut g = grid();
            for (i, h) in inside {
                g = g.child(self.card(i, h, &p, cx));
            }
            body = body.child(g);
        }

        // what the network announces and is not saved yet
        let found: Vec<(String, String)> = found_now()
            .into_iter()
            .filter(|(_, uri)| {
                let at = rf_core::vpath::VPath::parse(uri).ok();
                !hosts.iter().any(|h| at.as_ref().is_some_and(|v| v.host().eq_ignore_ascii_case(&h.host) && v.scheme() == h.scheme))
            })
            .collect();
        if !found.is_empty() {
            let mut g = grid();
            for (i, (name, uri)) in found.into_iter().enumerate() {
                let place = crate::remote::parse_typed(&uri);
                let save = uri.clone();
                g = g.child(
                    h_flex()
                        .id(("server-found", i))
                        .p_2()
                        .gap_2()
                        .items_center()
                        .min_w_0()
                        .rounded(px(p.tile_radius))
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.tile_hover))
                        .child(Icon::new(L::Network).size(px(18.)).flex_shrink_0().text_color(p.text_secondary))
                        .child(v_flex().flex_1().min_w_0().child(div().truncate().text_sm().child(name)).child(div().truncate().text_xs().text_color(p.text_tertiary).child(uri)))
                        .child(
                            div()
                                .id(("server-found-save", i))
                                .px_2()
                                .h(px(24.))
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .rounded(theme::RADIUS_SM)
                                .border_1()
                                .border_color(p.border)
                                .text_xs()
                                .hover(|s| s.bg(p.hover))
                                .child(t!("Save"))
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    cx.stop_propagation();
                                    crate::connect_box::open(&save, window, cx);
                                })),
                        )
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if let Some(l) = place.clone() {
                                cx.emit(ServersEvent::Go(l));
                            }
                        })),
                );
            }
            body = body.child(Self::section(&p, t!("Found on your network").to_string())).child(g);
        } else if DISCOVERING.load(Ordering::Acquire) {
            body = body
                .child(Self::section(&p, t!("Found on your network").to_string()))
                .child(div().text_sm().text_color(p.text_tertiary).child(t!("Looking for computers on your network…")));
        }

        let running = cx.try_global::<crate::status_center::OpsGlobal>().map(|g| g.0.read(cx).server_transfers()).unwrap_or_default();
        if !running.is_empty() {
            body = body.child(Self::section(&p, t!("Transfers").to_string()));
            for (title, frac) in running {
                body = body.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .text_sm()
                        .child(Icon::new(L::ArrowUpDown).size(px(14.)).flex_shrink_0().text_color(p.text_tertiary))
                        .child(div().flex_1().min_w_0().truncate().child(title))
                        .when_some(frac, |d, f| d.child(div().flex_shrink_0().text_xs().text_color(p.text_secondary).child(crate::i18n::pct(f * 100.)))),
                );
            }
        }

        // the page measures its own width: it can be in either pane
        let this = cx.entity();
        let width_probe = canvas(
            move |bounds, window, cx| {
                let w = f32::from(bounds.size.width);
                if this.update(cx, |v, cx| {
                    let changed = (v.width - w).abs() > 1.;
                    if changed {
                        v.width = w;
                        cx.notify();
                    }
                    changed
                }) {
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        div().size_full().relative().child(width_probe).child(div().id("servers-page").size_full().overflow_y_scroll().child(body))
    }
}
