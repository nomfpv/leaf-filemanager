//! Saved servers, leaf's VPN and the devices nearby.

use super::*;
use crate::settings::{DatePref, NearbyVisibility};
use crate::t;

pub(super) fn hosts(v: View<'_>) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let listed = !s.sidebar_hidden.iter().any(|x| x == "hosts");
    let side_row = |mark: L, name: &str, on: bool, indent: f32| {
        h_flex()
            .w_full()
            .h(px(p.sidebar_row.clamp(20., 28.)))
            .flex_shrink_0()
            .gap_2()
            .pl(px(6. + indent))
            .pr_1()
            .items_center()
            .rounded(px(p.row_radius))
            .when(on, |d| d.bg(p.selection))
            .child(icon(mark, 14., p.text_secondary))
            .child(line(name.to_string()))
    };
    let side = part(v, &["sidebar_hidden"]).w(px(132.)).h_full().flex_shrink_0().child(
        panel(p)
            .size_full()
            .bg(p.sidebar_bg)
            .p_1()
            .flex()
            .flex_col()
            .child(side_row(L::House, t!("Home"), false, 0.))
            .child(side_row(L::Folder, "projects", false, 0.))
            .when(listed, |d| {
                d.child(dim(p, t!("Hosts")).px_1().pt_2().flex_shrink_0())
                    .child(side_row(L::Server, "nas", true, 0.))
                    .child(side_row(L::Bookmark, "photos", false, 12.))
                    .child(side_row(L::Server, "web", false, 0.))
            }),
    );
    let date = |day: u32, month: &str, num: u32| match s.date_format {
        DatePref::Universal => format!("2026-{num:02}-{day:02}"),
        DatePref::System => format!("{day:02}.{num:02}.2026"),
        DatePref::Application => format!("{day} {month} 2026"),
    };
    let rows: [(&str, L, u64, String); 5] = [
        ("holiday-photos", L::Folder, 0, date(14, "Aug", 8)),
        ("backups", L::Folder, 0, date(2, "Nov", 11)),
        ("budget-2026.xlsx", L::FileText, 84_000, date(9, "Dec", 12)),
        ("notes.md", L::FileText, 12_000, date(18, "Nov", 11)),
        ("trail.jpg", L::Image, 6_300_000, date(3, "Sep", 9)),
    ];
    let folder = panel(p)
        .flex_1()
        .h_full()
        .p_1()
        .flex()
        .flex_col()
        .child(h_flex().w_full().h(px(26.)).flex_shrink_0().gap_2().px_2().items_center().rounded(px(p.control_radius)).bg(p.field_bg).border_1().border_color(p.field_border).child(icon(L::Server, 12., p.accent)).child(line("sftp://user@nas.example.com/home/user")))
        .children(rows.into_iter().map(|(name, mark, bytes, when)| {
            let right = if bytes == 0 { when } else { format!("{}   {when}", size(v, bytes)) };
            row(p, mark, if bytes == 0 { p.kinds[0] } else { p.text_secondary }, name, right)
        }));
    ground(v).child(h_flex().size_full().gap_2().child(side).child(folder)).into_any_element()
}

pub(super) fn vpn(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    // the tunnel drops for the last third of the loop: that is when the kill switch counts
    let still = if hot(v, &["vpn_kill_switch"]) { 0.8 } else { 0.3 };
    let t = clock(v, 8., still, window, cx);
    let up = t < 0.65;

    let country = if s.vpn_country.is_empty() { t!("Any country").to_string() } else { s.vpn_country.to_uppercase() };
    let place = if s.vpn_city.is_empty() { country } else { format!("{country}, {}", s.vpn_city.to_uppercase()) };
    let head = h_flex()
        .w_full()
        .flex_shrink_0()
        .gap_1()
        .items_center()
        .child(part(v, &["vpn_country", "vpn_city"]).flex_1().min_w_0().child(h_flex().gap_1().items_center().overflow_hidden().child(icon(if up { L::ShieldCheck } else { L::ShieldOff }, 16., if up { p.success } else { p.warning })).child(line(format!("{} · {place}", if up { t!("Connected") } else { t!("Dropped") })))))
        .child(part(v, &["vpn_fastest"]).flex_shrink_0().child(chip(p, t!("Fastest server"), s.vpn_fastest)))
        .child(part(v, &["vpn_connect_on_start"]).flex_shrink_0().child(chip(p, t!("Connect on start"), s.vpn_connect_on_start)));

    // one line per kind of traffic: through the tunnel, around it, or waiting
    let lane = |keys: &[&str], mark: L, name: String, tunnel: bool, guarded: bool| {
        let waits = tunnel && !up && guarded && s.vpn_kill_switch;
        let through = tunnel && up;
        let color = if through { p.accent } else if waits { p.warning } else { p.border_strong };
        let word = if through { t!("Tunnel") } else if waits { t!("Waits") } else { t!("Direct") };
        part(v, keys).flex_shrink_0().child(
            h_flex()
                .h(px(22.))
                .gap_2()
                .px_1()
                .items_center()
                .child(icon(mark, 14., p.text_secondary))
                .child(line(name).w(px(170.)).flex_shrink_1())
                .child(div().flex_1().min_w(px(20.)).h(px(if through { 6. } else { 2. })).rounded_full().bg(color.opacity(if through { 0.8 } else { 1. })))
                .child(div().w(px(46.)).flex_shrink_0().text_color(if waits { p.warning } else { p.text_secondary }).child(word))
                .child(icon(L::Globe, 14., p.text_tertiary)),
        )
    };
    let port = s.vpn_socks_port;
    let socks = if s.vpn_socks {
        let sign = if s.vpn_socks_password { t!("with password") } else { t!("no password") };
        format!("{} 127.0.0.1:{port}, {sign}", t!("Programs on"))
    } else {
        t!("Other programs").to_string()
    };
    let lanes = panel(p)
        .w_full()
        .flex_1()
        .min_h_0()
        .p_1()
        .flex()
        .flex_col()
        .child(lane(&["vpn_downloads", "vpn_kill_switch"], L::Download, t!("Downloads").to_string(), s.vpn_downloads, true))
        .child(lane(&["vpn_kill_switch"], L::Server, "nas.example.com".to_string(), true, true))
        .child(lane(&["vpn_socks", "vpn_socks_port", "vpn_socks_password"], L::AppWindow, socks, s.vpn_socks, true))
        .child(lane(&[], L::Monitor, t!("Everything else").to_string(), false, false))
        .child(part(v, &["vpn_kill_switch"]).flex_shrink_0().px_1().child(dim(p, if s.vpn_kill_switch { t!("Kill switch: what uses the VPN waits when it drops") } else { t!("No kill switch: it goes out directly when the VPN drops") })));

    let lists: [(&str, &str, &str, bool); 6] = [
        ("vpn_block_ads", t!("Ads"), "ads.example.com", s.vpn_block_ads),
        ("vpn_block_trackers", t!("Trackers"), "stats.example.com", s.vpn_block_trackers),
        ("vpn_block_malware", t!("Malware"), "bad.example.com", s.vpn_block_malware),
        ("vpn_block_adult", t!("Adult content"), "adult.example.com", s.vpn_block_adult),
        ("vpn_block_gambling", t!("Gambling"), "bets.example.com", s.vpn_block_gambling),
        ("vpn_block_social", t!("Social media"), "social.example.com", s.vpn_block_social),
    ];
    let blocks = v_flex().w_full().flex_shrink_0().child(dim(p, t!("Names blocked while connected"))).child(h_flex().w_full().flex_wrap().children(lists.into_iter().map(|(key, name, host, on)| {
        // the name looked up shows while its own setting is pointed at
        let text = if hot(v, &[key]) { if on { format!("{host}: {}", t!("no such name")) } else { format!("{host}: {}", t!("loads")) } } else { name.to_string() };
        part(v, &[key]).child(chip(p, text, on))
    })));

    ground(v).child(head).child(lanes).child(blocks).into_any_element()
}

pub(super) fn nearby(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 5., 0.55, window, cx);
    let on = s.nearby_enabled;
    let vis = s.nearby_visibility;
    let name = if s.nearby_name.trim().is_empty() { "desk-pc".to_string() } else { s.nearby_name.trim().to_string() };
    let inbox = if s.nearby_inbox.trim().is_empty() { if cfg!(windows) { "C:\\Users\\user\\Downloads\\leaf".to_string() } else { "/home/user/Downloads/leaf".to_string() } } else { s.nearby_inbox.trim().to_string() };
    let seen = match vis {
        NearbyVisibility::Off => t!("Visible to no one"),
        NearbyVisibility::Trusted => t!("Visible to trusted devices"),
        NearbyVisibility::Everyone => t!("Visible to everyone, 10 minutes"),
    };

    // this PC
    let me = part(v, &["nearby_enabled"]).flex_shrink_0().child(
        panel(p)
            .w_full()
            .p_2()
            .flex()
            .gap_2()
            .items_center()
            .child(icon(L::Monitor, 22., if on { p.accent } else { p.text_disabled }))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(part(v, &["nearby_name"]).child(line(name).font_weight(FontWeight::SEMIBOLD)))
                    .child(part(v, &["nearby_visibility"]).child(dim(p, if on { seen } else { t!("Nearby is off") }))),
            )
            .child(chip(p, if on { t!("On") } else { t!("Off") }, on)),
    );

    let device = |keys: &[&str], mark: L, name: &str, what: String, reach: bool, sending: bool| {
        part(v, keys).flex_shrink_0().child(
            h_flex()
                .h(px(34.))
                .gap_2()
                .px_2()
                .items_center()
                .rounded(theme::RADIUS)
                .bg(p.tile_bg)
                .child(icon(mark, 18., if reach { p.text } else { p.text_disabled }))
                .child(v_flex().w(px(150.)).flex_shrink_1().min_w_0().child(line(name.to_string()).when(!reach, |d| d.text_color(p.text_tertiary))).child(dim(p, what)))
                // the file on its way here
                .child(div().relative().flex_1().min_w(px(20.)).h(px(12.)).when(reach, |d| d.child(div().absolute().left_0().right_0().top(px(5.)).h(px(2.)).bg(p.border))).when(reach && sending, |d| {
                    d.child(div().absolute().left(relative((1. - t) * 0.9)).top(px(0.)).child(icon(L::File, 12., p.accent)))
                })),
        )
    };
    let laptop_sees = on && vis != NearbyVisibility::Off;
    let other_sees = on && vis == NearbyVisibility::Everyone;
    let auto = s.nearby_auto_accept_trusted;
    let laptop = if !laptop_sees {
        t!("Does not see this PC").to_string()
    } else if auto {
        t!("Trusted: taken without asking").to_string()
    } else {
        t!("Trusted: you are asked").to_string()
    };
    let local = on && s.nearby_localsend_receive;
    let phone = if !local {
        t!("LocalSend: cannot send here").to_string()
    } else if s.nearby_localsend_pin.is_empty() {
        t!("LocalSend: you are asked").to_string()
    } else {
        t!("LocalSend: needs the PIN").to_string()
    };
    let other = if other_sees { t!("Not paired: you are asked").to_string() } else { t!("Does not see this PC").to_string() };

    let inbox_row = part(v, &["nearby_inbox"]).flex_shrink_0().child(h_flex().gap_2().px_1().items_center().overflow_hidden().child(icon(L::FolderDown, 14., p.kinds[0])).child(dim(p, inbox)));
    let port = part(v, &["share_port"]).flex_shrink_0().px_1().child(dim(p, format!("{} {}", t!("Shared folders: UDP port"), s.share_port)));

    ground(v)
        .child(me)
        .child(
            v_flex()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .gap_1()
                .child(device(&["nearby_auto_accept_trusted"], L::Laptop, "laptop", laptop, laptop_sees, auto))
                .child(device(&["nearby_localsend_receive", "nearby_localsend_pin"], L::Smartphone, "phone", phone, local, false))
                .child(device(&["nearby_visibility"], L::Monitor, "living-room-pc", other, other_sees, false)),
        )
        .child(inbox_row)
        .child(port)
        .into_any_element()
}
