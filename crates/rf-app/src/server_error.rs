//! What a pane shows when a server's folder would not open: what happened in one sentence, the technical text below it, and
//! the buttons that solve it. What the machine does offer is looked up after the page is up, and the page fills in.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use leaf_remote::detect::{self, Fix, Offer};
use leaf_vfs::FsError;
use rf_core::Location;
use rf_core::hosts::Host;
use rf_core::vpath::VPath;

use crate::t;
use crate::theme::{self, Palette};

/// The server a place is on, for the places this page is shown for: a folder behind `leaf-remote`, or `\\host\share`.
pub fn server_of(loc: &Location) -> Option<VPath> {
    match loc {
        Location::Remote(v) if matches!(v.scheme(), "sftp" | "smb" | "ftp" | "ftps" | "dav" | "davs" | "nfs") && !v.host().is_empty() => Some(v.clone()),
        Location::Path(p) => {
            let rest = p.to_str()?.strip_prefix(r"\\")?;
            if rest.starts_with(['?', '.']) {
                return None;
            }
            let rest = rest.replace('\\', "/");
            let host = rest.split('/').next()?;
            if host.is_empty() || host.eq_ignore_ascii_case("wsl$") || host.eq_ignore_ascii_case("wsl.localhost") {
                return None;
            }
            VPath::parse(&format!("smb://{rest}")).ok()
        }
        _ => None,
    }
}

/// The error a pane's text stands for (the listing hands the view words only).
fn error_of(text: &str) -> FsError {
    let text = crate::remote::retry_message(text).unwrap_or(text);
    let after = |start: &str| text.strip_prefix(start).map(str::to_string);
    if let Some(m) = after("The server cannot be reached: ") {
        FsError::Offline(m)
    } else if let Some(m) = after("The server refused the login: ") {
        FsError::Auth(m)
    } else {
        match text {
            "Connecting was cancelled" => FsError::Cancelled,
            "Folder not found" => FsError::NotFound,
            "Access denied" => FsError::Denied,
            "Network path not found" => FsError::Offline(text.into()),
            "This share asks for a user name and password" => FsError::Auth(text.into()),
            _ => FsError::Other(text.into()),
        }
    }
}

pub enum ErrorEvent {
    Retry,
    Go(Location),
}

pub struct ServerError {
    /// The place and the pane's text this page was made for.
    pub of: (Location, String),
    server: VPath,
    saved: Option<Host>,
    /// `None` while the machine is being asked.
    offers: Option<Vec<Offer>>,
    cancel: Arc<AtomicBool>,
}

impl EventEmitter<ErrorEvent> for ServerError {}

impl Drop for ServerError {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl ServerError {
    pub fn new(of: (Location, String), server: VPath, cx: &mut Context<Self>) -> Self {
        let saved = crate::hosts_ui::host_of(&of.0, cx);
        let way = crate::hosts_ui::way_to(server.host(), saved.as_ref().is_some_and(|h| h.vpn), cx);
        let cancel = Arc::new(AtomicBool::new(false));
        let (host, flag) = (server.host().to_string(), cancel.clone());
        let (scheme, port) = (server.scheme().to_string(), server.port());
        let work = cx.background_spawn(async move {
            let mut found = way.offers(&host, &|| flag.load(Ordering::Relaxed));
            // the look goes to the usual ports and addresses: a server on a port of its own, or a WebDAV folder below the top,
            // is there all the same when its port answers, and must not be told it does not offer what was asked
            let port = port.unwrap_or_else(|| detect::default_port(&scheme));
            if way == crate::hosts_ui::Way::Direct
                && !found.iter().any(|o| o.scheme == scheme)
                && detect::answers(&host, port, detect::LIMIT)
                && let Some(scheme) = ["sftp", "smb", "ftp", "ftps", "dav", "davs", "nfs"].into_iter().find(|s| *s == scheme)
            {
                found.push(Offer { scheme, port });
            }
            found
        });
        cx.spawn(async move |this, cx| {
            let found = work.await;
            let _ = this.update(cx, |v, cx| {
                v.offers = Some(found);
                cx.notify();
            });
        })
        .detach();
        Self { of, server, saved, offers: None, cancel }
    }

    fn needs_vpn(&self) -> bool {
        self.saved.as_ref().is_some_and(|h| h.vpn && !leaf_vpn::route::is_lan_host(&h.host)) && leaf_vpn::tunnel().is_none()
    }

    /// The same machine another way it offers.
    fn open_with(&self, o: Offer, cx: &mut Context<Self>) {
        let mut h = Host::new("", self.server.host());
        h.scheme = o.scheme.into();
        h.port = (o.port != detect::default_port(o.scheme)).then_some(o.port);
        h.user = self.server.user().map(str::to_string);
        if let Some(loc) = crate::hosts_ui::location(&h) {
            cx.emit(ErrorEvent::Go(loc));
        }
    }

    /// "Other user or password": the saved one is forgotten, then asked for again.
    fn other_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let v = self.server.clone();
        // a Windows share: the system holds a session with the server, which is ended too, and leaf's login dialog asks
        let unc = match &self.of.0 {
            Location::Path(p) => Some(p.clone()),
            _ => None,
        };
        let windows_share = unc.is_some();
        let work = cx.background_spawn(async move {
            let ids = leaf_remote::saved_secrets().unwrap_or_default();
            for id in ids.iter().filter(|id| id.is_for(v.scheme(), v.host(), v.port(), v.user())) {
                if let Err(e) = leaf_remote::forget_saved(id) {
                    log::warn!("servers: a saved password could not be deleted: {e}");
                }
            }
            if let Some(path) = unc {
                // (not connected is fine: there is nothing to end then)
                let _ = leaf_sys::network::disconnect(&format!("{}://{}{}", v.scheme(), v.authority(), v.path()));
                if let Err(e) = leaf_remote::smb::log_in_unc(&path) {
                    log::info!("servers: the share's login did not go through: {e}");
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if windows_share {
                    cx.emit(ErrorEvent::Retry);
                    return;
                }
                match this.saved.clone() {
                    // (the box has the user name field)
                    Some(h) => crate::connect_box::edit(h, true, window, cx),
                    None => crate::connect_box::open(&format!("{}://{}{}", this.server.scheme(), this.server.authority(), this.server.path()), window, cx),
                }
            });
        })
        .detach();
    }
}

impl Render for ServerError {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let host = self.server.host().to_string();
        let err = error_of(&self.of.1);
        let technical = crate::i18n::td(crate::remote::retry_message(&self.of.1).unwrap_or(&self.of.1));
        let vpn = self.needs_vpn();
        let mut told = detect::explain(self.server.scheme(), &host, &err, self.offers.as_deref());
        if vpn {
            told.text = format!("{host} is reached through leaf's VPN, which is off.");
            told.fixes = vec![Fix::Retry];
        }
        let button = |id: ElementId, icon: L, label: String, main: bool| {
            h_flex()
                .id(id)
                .h(px(30.))
                .px_3()
                .gap_2()
                .items_center()
                .flex_shrink_0()
                .rounded(theme::RADIUS_SM)
                .border_1()
                .border_color(if main { p.accent } else { p.divider })
                .when(main, |d| d.bg(p.accent).text_color(p.accent_text))
                .when(!main, |d| d.text_color(p.text_secondary).hover(|s| s.bg(p.hover)))
                .text_sm()
                .cursor_pointer()
                .child(Icon::new(icon).size(px(14.)))
                .child(label)
        };
        let mut buttons = h_flex().flex_wrap().justify_center().gap_2().pt_2().max_w_full();
        if vpn {
            buttons = buttons.child(button("server-vpn".into(), L::ShieldCheck, t!("Turn on the VPN").into(), true).on_click(cx.listener(|_, _, _, cx| crate::vpn::connect(cx))));
        }
        for (i, fix) in told.fixes.iter().copied().enumerate() {
            let main = i == 0 && !vpn;
            let id: ElementId = ("server-fix", i).into();
            buttons = buttons.child(match fix {
                Fix::Retry => button(id, L::RotateCw, t!("Retry").into(), main).on_click(cx.listener(|_, _, _, cx| cx.emit(ErrorEvent::Retry))),
                Fix::OpenWith(o) => button(id, crate::connect_box::way_icon(o.scheme), format!("{} {}", t!("Open with"), detect::words(o.scheme).1), main)
                    .on_click(cx.listener(move |this, _, _, cx| this.open_with(o, cx))),
                Fix::ShellAccess => button(id, L::SquareTerminal, t!("Use shell access").into(), main).on_click(cx.listener(|this, _, _, cx| {
                    let page = cx.entity().downgrade();
                    crate::hosts_ui::use_shell_access(&this.server.clone(), cx, move |cx| {
                        let _ = page.update(cx, |_, cx| cx.emit(ErrorEvent::Retry));
                    });
                })),
                Fix::OtherLogin => button(id, L::KeyRound, t!("Other user or password").into(), main).on_click(cx.listener(|this, _, window, cx| this.other_login(window, cx))),
            });
        }
        if let Some(h) = self.saved.clone().filter(|h| h.scheme != "rclone") {
            buttons = buttons.child(button("server-edit".into(), L::Pencil, t!("Edit this server").into(), false).on_click(move |_, window, cx| crate::connect_box::edit(h.clone(), true, window, cx)));
        }
        v_flex()
            .id("server-error")
            .flex_1()
            .size_full()
            .min_w_0()
            .overflow_y_scroll()
            .p_4()
            .items_center()
            .justify_center()
            .gap_2()
            .child(Icon::new(L::CloudOff).size(px(40.)).text_color(p.text_tertiary))
            .child(div().max_w(px(460.)).w_full().text_center().child(told.text))
            .child(div().max_w(px(460.)).w_full().text_center().text_xs().text_color(p.text_tertiary).child(technical))
            .when(self.offers.is_none() && !vpn, |d| d.child(div().text_xs().text_color(p.text_tertiary).child(format!("{} {host}\u{2026}", t!("Checking what else is offered by")))))
            .child(buttons)
    }
}
