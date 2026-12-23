//! "Connect to a server": the one dialog that adds, opens and edits a server. The user gives a name or an address; leaf looks
//! what the machine speaks (`leaf_remote::detect`) and offers that in plain words. Nobody has to know a protocol.
//!
//! The box never takes a password: the connection asks for it when the server wants one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use leaf_remote::detect::{self, Offer, Typed, good_name, read_typed, still_typing};
use rf_core::Location;
use rf_core::hosts::{FileAccess, Host, HostKind};
use rf_core::vpath::VPath;

use crate::t;
use crate::theme::{self, Palette};

/// The ways offered when the user picks by hand.
const ALL_WAYS: [&str; 6] = ["smb", "sftp", "davs", "dav", "ftps", "ftp"];
/// Typing has paused for this long before the machine is looked at (half an address is another machine's).
const TYPING_PAUSE: Duration = Duration::from_millis(700);

// ------------------------------------------------------------------------------------------------ showing it

struct Holder(Option<(AnyWindowHandle, Entity<ConnectBox>, Option<FocusHandle>)>);
impl Global for Holder {}

/// The place a window is to go to now that its server is set up.
pub struct Pending(Option<(AnyWindowHandle, Location)>);
impl Global for Pending {}

/// The place waiting for this window, taken once.
pub fn take_pending(window: &Window, cx: &mut App) -> Option<Location> {
    let (w, _) = cx.try_global::<Pending>()?.0.as_ref()?;
    if *w != window.window_handle() {
        return None;
    }
    cx.global_mut::<Pending>().0.take().map(|(_, l)| l)
}

/// Opens the box; `text` fills the address field.
pub fn open(text: &str, window: &mut Window, cx: &mut App) {
    show(text.to_string(), None, true, window, cx);
}

/// The box filled with a saved server. `open_after`: its button connects too.
pub fn edit(host: Host, open_after: bool, window: &mut Window, cx: &mut App) {
    show(host.host.clone(), Some(host), open_after, window, cx);
}

fn show(text: String, old: Option<Host>, open_after: bool, window: &mut Window, cx: &mut App) {
    let restore = current(window, cx).is_none().then(|| window.focused(cx)).flatten();
    let view = cx.new(|cx| ConnectBox::new(text, old, open_after, window, cx));
    view.read(cx).address.clone().update(cx, |s, cx| s.focus(window, cx));
    cx.set_global(Holder(Some((window.window_handle(), view, restore))));
    window.refresh();
}

pub fn current(window: &Window, cx: &App) -> Option<Entity<ConnectBox>> {
    let (handle, view, _) = cx.try_global::<Holder>()?.0.as_ref()?;
    (*handle == window.window_handle()).then(|| view.clone())
}

fn close(window: &mut Window, cx: &mut App) {
    let Some(Some((_, _, restore))) = cx.try_global::<Holder>().map(|h| h.0.clone()) else { return };
    cx.set_global(Holder(None));
    if let Some(f) = restore {
        window.focus(&f, cx);
    }
    window.refresh();
}

pub struct ConnectBox {
    address: Entity<InputState>,
    user: Entity<InputState>,
    name: Entity<InputState>,
    port: Entity<InputState>,
    start: Entity<InputState>,
    key: Entity<InputState>,
    jump: Entity<InputState>,
    old: Option<Host>,
    open_after: bool,
    /// 0: found from the name; else `HostKind::ALL[kind - 1]`.
    kind: usize,
    access: FileAccess,
    vpn: bool,
    remember: bool,
    advanced: bool,
    all_ways: bool,
    /// The way the user picked by hand (or the saved server's).
    picked: Option<&'static str>,
    /// The machine being looked at or looked at last, and what it offers (`None`: still looking).
    looked: Option<(String, Option<Vec<Offer>>)>,
    look_gen: u64,
    cancel: Arc<AtomicBool>,
    /// Enter was pressed before the answer was there.
    then_connect: bool,
    error: Option<SharedString>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl ConnectBox {
    fn new(text: String, old: Option<Host>, open_after: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let field = |value: String, hint: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder(hint);
                s.set_value(value, window, cx);
                s
            })
        };
        let o = old.as_ref();
        let text_of = |f: fn(&Host) -> Option<String>| o.and_then(f).unwrap_or_default();
        let address = field(text, t!("Name, IP address or \\\\server\\share"), window, cx);
        let user = field(text_of(|h| h.user.clone()), t!("User name (optional)"), window, cx);
        let name = field(o.map(|h| h.name.clone()).unwrap_or_default(), t!("Name (chosen for you)"), window, cx);
        let port = field(text_of(|h| h.port.map(|p| p.to_string())), t!("Usual port"), window, cx);
        let start = field(text_of(|h| h.start_path.clone()), t!("Start folder, such as /srv/files"), window, cx);
        let key = field(text_of(|h| h.key_file.clone()), t!("Key file, such as ~/.ssh/id_ed25519"), window, cx);
        let jump = field(text_of(|h| h.jump.clone()), t!("Jump host, such as user@gateway"), window, cx);
        let mut subs = Vec::new();
        for i in [&address, &user, &name, &port, &start, &key, &jump] {
            let is_address = i == &address;
            subs.push(cx.subscribe_in(i, window, move |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.go(window, cx),
                InputEvent::Change => {
                    this.error = None;
                    if is_address {
                        this.then_connect = false;
                        if this.old.is_none() {
                            this.picked = None;
                        }
                        this.look(TYPING_PAUSE, window, cx);
                    }
                    cx.notify();
                }
                _ => {}
            }));
        }
        let picked = o.and_then(|h| ALL_WAYS.into_iter().chain(["nfs", "docker", "rclone"]).find(|s| h.scheme.eq_ignore_ascii_case(s)));
        let mut this = Self {
            address,
            user,
            name,
            port,
            start,
            key,
            jump,
            kind: o.map_or(0, |h| 1 + HostKind::ALL.iter().position(|k| *k == h.kind).unwrap_or(0)),
            access: o.map(|h| h.access).unwrap_or_default(),
            vpn: o.is_some_and(|h| h.vpn),
            remember: true,
            advanced: o.is_some_and(|h| h.port.is_some() || h.start_path.is_some() || h.key_file.is_some() || h.jump.is_some() || h.vpn || h.access != FileAccess::Auto),
            all_ways: false,
            picked,
            looked: None,
            look_gen: 0,
            cancel: Arc::default(),
            then_connect: false,
            error: None,
            focus: cx.focus_handle(),
            old,
            open_after,
            _subs: subs,
        };
        crate::servers_page::discover(cx);
        this.look(Duration::ZERO, window, cx);
        this
    }

    fn value(input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_string()
    }

    fn typed(&self, cx: &App) -> Result<Typed, &'static str> {
        read_typed(&Self::value(&self.address, cx))
    }

    /// Asks the machine in the address field what it speaks, after `wait`.
    fn look(&mut self, wait: Duration, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.typed(cx).ok().filter(|t| t.scheme.as_deref().is_none_or(|s| s == "smb")).map(|t| t.host).filter(|h| !still_typing(h));
        if host.is_some() && self.looked.as_ref().map(|(h, _)| h) == host.as_ref() {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::default();
        self.look_gen += 1;
        self.looked = None;
        let Some(host) = host else { return };
        let (generation, cancel) = (self.look_gen, self.cancel.clone());
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let Ok(Some(way)) = this.update(cx, |b, cx| {
                if b.look_gen != generation {
                    return None;
                }
                b.looked = Some((host.clone(), None));
                cx.notify();
                Some(crate::hosts_ui::way_to(&host, b.vpn, cx))
            }) else {
                return;
            };
            let asked = host.clone();
            let found = cx.background_spawn(async move { way.offers(&asked, &|| cancel.load(Ordering::Relaxed)) }).await;
            let _ = this.update_in(cx, |b, window, cx| {
                if b.look_gen != generation {
                    return;
                }
                b.looked = Some((host, Some(found)));
                if std::mem::take(&mut b.then_connect) {
                    b.go(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn offers(&self) -> Option<&[Offer]> {
        self.looked.as_ref().and_then(|(_, o)| o.as_deref())
    }

    /// The ways shown, and the one that Connect takes.
    fn ways(&self, typed: &Typed) -> (Vec<&'static str>, Option<&'static str>) {
        let named = typed.scheme.as_deref().and_then(|s| ALL_WAYS.into_iter().chain(["nfs", "docker", "rclone"]).find(|w| *w == s));
        let offers = self.offers().unwrap_or_default();
        // (`\\host` where only something else answers: what answers is offered)
        let named = named.filter(|n| !(*n == "smb" && !offers.is_empty() && !offers.iter().any(|o| o.scheme == "smb")));
        let mut shown: Vec<&'static str> = match named {
            Some(n) => vec![n],
            None => offers.iter().map(|o| o.scheme).collect(),
        };
        let nothing = named.is_none() && self.looked.as_ref().is_some_and(|(_, o)| o.as_ref().is_some_and(Vec::is_empty));
        if self.all_ways || nothing {
            shown.extend(ALL_WAYS.into_iter().filter(|w| !shown.contains(w)).collect::<Vec<_>>());
        }
        if let Some(p) = self.picked.filter(|p| !shown.contains(p)) {
            shown.insert(0, p);
        }
        let selected = self.picked.or(named).or_else(|| offers.first().map(|o| o.scheme)).or_else(|| typed.port.map(|_| "sftp"));
        (shown, selected)
    }

    /// The server as the fields describe it, and whether a setting is in it that only a saved server keeps.
    fn host(&self, typed: &Typed, scheme: &str, cx: &mut App) -> Result<(Host, bool), String> {
        let saved = crate::hosts_ui::all(cx);
        let others: Vec<Host> = saved.into_iter().filter(|h| self.old.as_ref().is_none_or(|o| o.name != h.name)).collect();
        let port = Self::value(&self.port, cx);
        let port = if port.is_empty() {
            typed.port.or_else(|| self.offers().and_then(|o| o.iter().find(|o| o.scheme == scheme)).map(|o| o.port))
        } else {
            Some(port.parse::<u16>().map_err(|_| t!("The port is a number from 1 to 65535.").to_string())?)
        };
        let start = Some(Self::value(&self.start, cx)).filter(|s| !s.is_empty()).or_else(|| typed.path.clone());
        let start = start.map(|s| format!("/{}", s.replace('\\', "/").trim_matches('/'))).filter(|s| s != "/");
        let name = Self::value(&self.name, cx);
        let name = if name.is_empty() { good_name(scheme, &typed.host, start.as_deref(), &others) } else { name };
        let mut h = Host::new(&name, &typed.host);
        h.scheme = scheme.to_string();
        h.port = port.filter(|p| *p != detect::default_port(scheme));
        h.user = Some(Self::value(&self.user, cx)).filter(|s| !s.is_empty()).or_else(|| typed.user.clone());
        h.start_path = start;
        let ssh = scheme == "sftp";
        h.key_file = Some(Self::value(&self.key, cx)).filter(|s| ssh && !s.is_empty());
        h.jump = Some(Self::value(&self.jump, cx)).filter(|s| ssh && !s.is_empty());
        h.access = if ssh { self.access } else { FileAccess::Auto };
        h.vpn = self.vpn && matches!(scheme, "sftp" | "ftp" | "ftps");
        h.no_trash = self.old.as_ref().is_some_and(|o| o.no_trash);
        h.kind = match self.kind {
            0 => HostKind::guess(&h),
            i => HostKind::ALL.get(i - 1).copied().unwrap_or_default(),
        };
        VPath::parse(&h.address()).map_err(|e| crate::i18n::td(&e.to_string()))?;
        let kept = h.key_file.is_some() || h.jump.is_some() || h.vpn || h.access != FileAccess::Auto;
        Ok((h, kept))
    }

    fn fail(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.error = Some(text.into());
        cx.notify();
    }

    /// Connect (or Save): Enter and the button.
    fn go(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // the name of a saved server opens it
        if self.old.is_none() {
            let text = Self::value(&self.address, cx);
            if let Some(h) = crate::hosts_ui::all(cx).into_iter().find(|h| h.name.eq_ignore_ascii_case(&text)) {
                let handle = window.window_handle();
                close(window, cx);
                if let Some(loc) = crate::hosts_ui::location(&h) {
                    cx.set_global(Pending(Some((handle, loc))));
                }
                return;
            }
        }
        let typed = match self.typed(cx) {
            Ok(t) => t,
            Err(e) => return self.fail(crate::i18n::td(e), cx),
        };
        let Some(scheme) = self.ways(&typed).1 else {
            if still_typing(&typed.host) {
                return self.fail(t!("This is not a whole IP address."), cx);
            }
            // still looking (or about to): connect when the answer is there
            if self.offers().is_none() {
                self.then_connect = true;
                self.look(Duration::ZERO, window, cx);
                cx.notify();
                return;
            }
            return self.fail(t!("Nothing answered there. Check the name, or pick a way below."), cx);
        };
        let (mut h, kept) = match self.host(&typed, scheme, cx) {
            Ok(x) => x,
            Err(e) => return self.fail(e, cx),
        };
        let handle = window.window_handle();
        let open_after = self.open_after;
        let open = move |h: &Host, cx: &mut App| {
            if !open_after {
                return;
            }
            if let Some(loc) = crate::hosts_ui::location(h) {
                cx.set_global(Pending(Some((handle, loc))));
            }
        };
        if !self.remember && self.old.is_none() {
            if kept {
                return self.fail(t!("Key file, jump host, file access and VPN are kept with the server: tick Remember this server."), cx);
            }
            close(window, cx);
            open(&h, cx);
            return;
        }
        // a server that is in the list already is opened, not listed twice
        if self.old.is_none() {
            let same = crate::hosts_ui::all(cx).into_iter().find(|o| o.address().eq_ignore_ascii_case(&h.address()));
            if let Some(o) = same.filter(|_| !kept && Self::value(&self.name, cx).is_empty()) {
                close(window, cx);
                open(&o, cx);
                return;
            }
        }
        let old_name = self.old.as_ref().map(|o| o.name.clone());
        h.name = h.name.trim().to_string();
        let saved = h.clone();
        match crate::hosts_ui::save_host(old_name, h, cx, move |cx| open(&saved, cx)) {
            Ok(()) => close(window, cx),
            Err(e) => self.fail(e, cx),
        }
    }

    fn step_way(&mut self, step: isize, cx: &mut Context<Self>) {
        let Ok(typed) = self.typed(cx) else { return };
        let (ways, selected) = self.ways(&typed);
        if ways.is_empty() {
            return;
        }
        let at = selected.and_then(|s| ways.iter().position(|w| *w == s)).unwrap_or(0) as isize;
        self.picked = Some(ways[(at + step).rem_euclid(ways.len() as isize) as usize]);
        cx.notify();
    }

    /// Tab: the next field that is shown.
    fn next_field(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let mut fields = vec![&self.address, &self.user];
        if self.remember {
            fields.push(&self.name);
        }
        if self.advanced {
            fields.extend([&self.port, &self.start, &self.key, &self.jump]);
        }
        let at = fields.iter().position(|i| i.read(cx).focus_handle(cx).is_focused(window));
        let next = at.map_or(0, |i| (i as isize + step).rem_euclid(fields.len() as isize) as usize);
        fields[next].clone().update(cx, |s, cx| s.focus(window, cx));
    }

    fn set_address(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.address.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            s.focus(window, cx);
        });
        self.look(Duration::ZERO, window, cx);
        cx.notify();
    }
}

fn field(p: &Palette, input: &Entity<InputState>) -> Div {
    div()
        .h(px(32.))
        .flex_shrink_0()
        .min_w_0()
        .px_2()
        .flex()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .bg(p.content_bg)
        .border_1()
        .border_color(p.border)
        .child(Input::new(input).appearance(false))
}

fn chip(p: &Palette, id: impl Into<ElementId>, label: SharedString, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .h(px(24.))
        .flex()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .border_1()
        .border_color(if on { p.accent } else { p.border })
        .when(on, |d| d.bg(p.selection))
        .text_xs()
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .child(label)
}

fn tick(p: &Palette, on: bool) -> Div {
    div()
        .size(px(16.))
        .flex_shrink_0()
        .rounded(px(4.))
        .border_1()
        .border_color(if on { p.accent } else { p.border })
        .when(on, |d| d.bg(p.accent).flex().items_center().justify_center().child(Icon::new(L::Check).size(px(12.)).text_color(p.accent_text)))
}

pub fn way_icon(scheme: &str) -> L {
    match scheme {
        "smb" => L::FolderOpen,
        "sftp" => L::SquareTerminal,
        "ftp" | "ftps" => L::ArrowUpDown,
        "dav" | "davs" => L::Globe,
        "nfs" => L::HardDrive,
        _ => L::Server,
    }
}

fn row(p: &Palette, id: impl Into<ElementId>, icon: L, title: String, note: String) -> Stateful<Div> {
    h_flex()
        .id(id)
        .h(px(30.))
        .flex_shrink_0()
        .px_2()
        .gap_2()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .text_sm()
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .child(Icon::new(icon).size(px(16.)).flex_shrink_0().text_color(p.text_secondary))
        .child(div().flex_1().min_w_0().truncate().child(title))
        .child(div().flex_shrink_0().max_w(relative(0.45)).truncate().text_xs().text_color(p.text_tertiary).child(note))
}

impl Render for ConnectBox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let text = Self::value(&self.address, cx);
        let typed = read_typed(&text).ok();
        let (ways, selected) = typed.as_ref().map_or((Vec::new(), None), |t| self.ways(t));
        let looking = self.looked.as_ref().is_some_and(|(_, o)| o.is_none());
        let nothing = self.offers().is_some_and(<[Offer]>::is_empty);
        let quiet = |s: String| div().text_xs().text_color(p.text_tertiary).child(s);
        let label = |s: &'static str| div().text_xs().text_color(p.text_secondary).child(s);

        let mut body = v_flex().id("connect-body").max_h(window.viewport_size().height - px(170.)).overflow_y_scroll().p_5().gap_2().child(field(&p, &self.address));

        // saved and nearby servers that fit what is typed, until the machine has answered
        if self.old.is_none() && self.offers().is_none() {
            let want = text.to_lowercase();
            let fits = |a: &str, b: &str| want.is_empty() || a.to_lowercase().contains(&want) || b.to_lowercase().contains(&want);
            let saved: Vec<Host> = crate::hosts_ui::all(cx).into_iter().filter(|h| fits(&h.name, &h.host)).take(4).collect();
            for (i, h) in saved.iter().enumerate() {
                let (h2, address) = (h.clone(), h.address());
                body = body.child(row(&p, ("connect-saved", i), L::Server, h.name.clone(), address).on_click(cx.listener(move |_, _, window, cx| {
                    let handle = window.window_handle();
                    close(window, cx);
                    if let Some(loc) = crate::hosts_ui::location(&h2) {
                        cx.set_global(Pending(Some((handle, loc))));
                    }
                })));
            }
            let near = crate::servers_page::found_now();
            for (i, (name, uri)) in near.into_iter().filter(|(n, u)| fits(n, u) && !saved.iter().any(|h| u.to_lowercase().contains(&h.host.to_lowercase()))).take(4).enumerate() {
                let address = uri.clone();
                body = body.child(row(&p, ("connect-near", i), L::Network, name, uri).on_click(cx.listener(move |this, _, window, cx| this.set_address(address.clone(), window, cx))));
            }
        }

        if text.is_empty() {
            body = body.child(quiet(t!("A name, an IP address, user@host, \\\\server\\share or a full address.").to_string()));
        }
        if looking && let Some((host, _)) = &self.looked {
            body = body.child(quiet(format!("{} {host}\u{2026}", t!("Looking at"))));
        }
        if nothing && let Some((host, _)) = &self.looked {
            body = body.child(div().text_xs().text_color(p.danger).child(format!("{} {host}. {}", t!("Nothing answered at"), t!("It may be off or the name wrong. You can still pick a way:"))));
        }
        for (i, way) in ways.iter().copied().enumerate() {
            let (plain, name) = detect::words(way);
            let on = selected == Some(way);
            body = body.child(
                row(&p, ("connect-way", i), way_icon(way), crate::i18n::td(plain), name.to_string())
                    .border_1()
                    .border_color(if on { p.accent } else { p.border })
                    .when(on, |d| d.bg(p.selection))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.picked = Some(way);
                        this.error = None;
                        cx.notify();
                    })),
            );
        }
        if matches!(selected, Some("ftp" | "dav")) {
            body = body.child(quiet(t!("Not encrypted: the password crosses the network as it is.").to_string()));
        }
        // where what is deleted goes on this server: a hidden folder nobody sees must be told about
        if let Some(way) = selected.filter(|w| crate::remote::has_server_trash(w)) {
            let note = if self.old.as_ref().is_some_and(|o| o.no_trash) {
                t!("Deleting on this server is final: its server trash is off (Settings > Hosts).")
            } else {
                match way {
                    "smb" => t!("Deleted items go into the hidden folder .leaf-trash at the top of each share. \"Empty server trash\" on the server's menu deletes them for good."),
                    "dav" | "davs" => t!("Deleted items go into the hidden folder .leaf-trash at the top of the server's folder. \"Empty server trash\" on the server's menu deletes them for good."),
                    _ => t!("Deleted items go into the hidden folder .leaf-trash in the folder you log in to. \"Empty server trash\" on the server's menu deletes them for good."),
                }
            };
            body = body.child(quiet(note.to_string()));
        }
        if typed.is_some() && !self.all_ways && !nothing {
            body = body.child(
                div().id("connect-all").text_xs().text_color(p.accent).cursor_pointer().child(t!("Other ways to connect")).on_click(cx.listener(|this, _, _, cx| {
                    this.all_ways = true;
                    cx.notify();
                })),
            );
        }
        if selected != Some("nfs") {
            body = body.child(field(&p, &self.user));
        }
        if self.old.is_none() {
            let on = self.remember;
            body = body.child(
                h_flex().id("connect-remember").gap_2().items_center().text_sm().cursor_pointer().child(tick(&p, on)).child(t!("Remember this server")).on_click(cx.listener(|this, _, _, cx| {
                    this.remember = !this.remember;
                    cx.notify();
                })),
            );
        }
        if self.remember {
            body = body.child(field(&p, &self.name));
        }
        let open = self.advanced;
        body = body.child(
            h_flex()
                .id("connect-advanced")
                .gap_1()
                .items_center()
                .text_sm()
                .text_color(p.text_secondary)
                .cursor_pointer()
                .child(Icon::new(if open { L::ChevronDown } else { L::ChevronRight }).size(px(14.)))
                .child(t!("Advanced"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.advanced = !this.advanced;
                    cx.notify();
                })),
        );
        if open {
            let ssh = selected.is_none_or(|s| s == "sftp");
            body = body.child(label(t!("Port"))).child(field(&p, &self.port)).child(label(t!("Start folder"))).child(field(&p, &self.start));
            if ssh {
                body = body.child(label(t!("Key file"))).child(field(&p, &self.key)).child(label(t!("Jump host"))).child(field(&p, &self.jump)).child(label(t!("File access")));
                body = body.child(h_flex().flex_wrap().gap_1().children(FileAccess::ALL.iter().enumerate().map(|(i, a)| {
                    let a = *a;
                    chip(&p, ("connect-access", i), crate::i18n::td(a.label()).into(), self.access == a).on_click(cx.listener(move |this, _, _, cx| {
                        this.access = a;
                        cx.notify();
                    }))
                })));
            }
            if selected.is_none_or(|s| matches!(s, "sftp" | "ftp" | "ftps")) {
                body = body.child(
                    h_flex().id("connect-vpn").gap_2().items_center().text_sm().cursor_pointer().child(tick(&p, self.vpn)).child(t!("Through VPN")).on_click(cx.listener(|this, _, _, cx| {
                        this.vpn = !this.vpn;
                        cx.notify();
                    })),
                );
            }
            let kinds = std::iter::once(t!("Automatic").to_string()).chain(HostKind::ALL.iter().map(|k| crate::i18n::td(k.label())));
            body = body.child(label(t!("Kind"))).child(h_flex().flex_wrap().gap_1().children(kinds.enumerate().map(|(i, k)| {
                chip(&p, ("connect-kind", i), k.into(), self.kind == i).on_click(cx.listener(move |this, _, _, cx| {
                    this.kind = i;
                    cx.notify();
                }))
            })));
        }
        body = body.children(self.error.clone().map(|e| div().text_xs().text_color(p.danger).child(e)));

        let button = |id: &'static str, text: &'static str, bg: Hsla, fg: Hsla| {
            div().id(id).min_w(px(96.)).h(px(32.)).px_4().flex().items_center().justify_center().rounded(theme::RADIUS_SM).bg(bg).text_color(fg).text_sm().cursor_pointer().child(text)
        };
        let main = if !self.open_after { t!("Save") } else if self.then_connect { t!("Looking\u{2026}") } else { t!("Connect") };
        let title = if self.old.is_some() { t!("Edit server") } else { t!("Connect to a server") };

        div()
            .id("connect-layer")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0., 0., 0., 0.35))
            .occlude()
            .track_focus(&self.focus)
            .key_context(crate::actions::DIALOG_CTX)
            .on_action(cx.listener(|this, _: &crate::actions::DialogNext, window, cx| this.next_field(1, window, cx)))
            .on_action(cx.listener(|this, _: &crate::actions::DialogPrev, window, cx| this.next_field(-1, window, cx)))
            // (after a click on a row the keyboard is on the box, not in a field)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "enter" && !ev.is_held && this.focus.is_focused(window) {
                    this.go(window, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
                "escape" => {
                    close(window, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    this.step_way(-1, cx);
                    cx.stop_propagation();
                }
                "down" => {
                    this.step_way(1, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                v_flex()
                    .w(px(440.))
                    .max_w(window.viewport_size().width - px(24.))
                    .rounded(theme::RADIUS)
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .overflow_hidden()
                    .text_color(p.text)
                    .child(div().px_5().pt_5().text_lg().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(body)
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .px_5()
                            .py_3()
                            .bg(p.hover)
                            .border_t_1()
                            .border_color(p.divider)
                            .child(button("connect-go", main, p.accent, p.accent_text).on_click(cx.listener(|this, _, window, cx| this.go(window, cx))))
                            .child(button("connect-cancel", t!("Cancel"), p.hover, p.text).on_click(cx.listener(|_, _, window, cx| close(window, cx)))),
                    ),
            )
    }
}
