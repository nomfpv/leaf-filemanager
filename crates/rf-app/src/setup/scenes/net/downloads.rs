//! The download queue, the browser handing a download over, videos from websites, Usenet and torrents.

use super::*;
use crate::settings::{DownloadProxy, ProxyType, WhenDone};
use crate::t;

const QUEUE: [(&str, &str); 8] = [
    ("trail-ride.mp4", "files.example.com"),
    ("holiday-photos.zip", "files.example.com"),
    ("disk-image.iso", "files.example.com"),
    ("album.flac", "nas.example.com"),
    ("budget-2026.xlsx", "nas.example.com"),
    ("trail.jpg", "files.example.com"),
    ("manual.pdf", "nas.example.com"),
    ("tool-setup.zip", "files.example.com"),
];

fn home(rest: &str) -> String {
    if cfg!(windows) { format!("C:\\Users\\user\\{rest}") } else { format!("/home/user/{}", rest.replace('\\', "/")) }
}

fn per_second(v: View<'_>, mb: f32) -> String {
    format!("{}/{}", size(v, (mb * 1_048_576.) as u64), t!("s"))
}

/// A bar made of `n` pieces, one per connection, each filled on its own.
fn pieces(p: &Palette, n: u32, frac: f32) -> Div {
    let n = n.clamp(1, 32);
    h_flex().w_full().h(px(5.)).gap(px(1.)).children((0..n).map(|i| {
        // the pieces do not run at the same pace
        let own = (frac * (1. + 0.5 * ((i * 7 % 5) as f32 / 5.))).min(1.);
        div().flex_1().h_full().rounded(px(1.)).bg(p.pressed).child(div().h_full().rounded(px(1.)).bg(p.accent).w(relative(own)))
    }))
}

pub(super) fn queue(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 10., 0.5, window, cx);
    let running = (s.download_parallel.max(1) as usize).min(QUEUE.len());
    let shown = (running + 2).clamp(5, QUEUE.len());
    let limit = s.download_speed_limit;
    // the connections to one server are shared by the downloads from it
    let on_host = |host: &str| QUEUE[..running].iter().filter(|q| q.1 == host).count().max(1) as u32;
    let connections = |host: &str| {
        let cap = if s.download_per_host == 0 { u32::MAX } else { (s.download_per_host / on_host(host)).max(1) };
        s.download_segments.max(1).min(cap)
    };

    let folder = if s.download_folder.trim().is_empty() { home("Downloads") } else { s.download_folder.trim().to_string() };
    let proxy = match s.download_proxy {
        DownloadProxy::System => t!("System proxy").to_string(),
        DownloadProxy::None => t!("No proxy").to_string(),
        DownloadProxy::Manual => {
            let kind = if s.download_proxy_type == ProxyType::Socks5 { "SOCKS5" } else { "HTTP" };
            let host = s.download_proxy_host.trim();
            if host.is_empty() { format!("{kind} {}", t!("proxy")) } else { format!("{kind} {host}:{}", s.download_proxy_port) }
        }
    };
    let top = h_flex()
        .w_full()
        .flex_shrink_0()
        .gap_2()
        .items_center()
        .child(part(v, &["download_folder"]).flex_1().min_w_0().child(h_flex().gap_1().items_center().overflow_hidden().child(icon(L::FolderDown, 14., p.kinds[0])).child(line(folder))))
        .child(part(v, &["download_proxy", "download_proxy_type", "download_proxy_host", "download_proxy_port", "download_proxy_user"]).flex_shrink_0().max_w(px(180.)).child(h_flex().gap_1().items_center().overflow_hidden().child(icon(L::Globe, 12., p.text_tertiary)).child(dim(p, proxy))));

    let list = part(v, &["download_parallel", "download_segments", "download_speed_limit"]).flex_1().min_h_0().overflow_hidden().child(panel(p).size_full().p_1().flex().flex_col().children(
        QUEUE[..shown].iter().enumerate().map(|(i, (name, host))| {
            let runs = i < running;
            let frac = (t * (1. - 0.07 * i as f32) + 0.12 * ((i * 3 % 4) as f32)).fract();
            let full = 18. - 1.7 * i as f32;
            let mb = if limit == 0 { full.max(3.) } else { full.max(3.).min(limit as f32) };
            h_flex()
                .w_full()
                .h(px(17.))
                .flex_shrink_0()
                .gap_2()
                .px_1()
                .items_center()
                .child(line(*name).w(px(116.)).flex_shrink_0().when(!runs, |d| d.text_color(p.text_tertiary)))
                .child(div().flex_1().min_w_0().map(|d| if runs { d.child(pieces(p, connections(host), frac)) } else { d.child(dim(p, t!("Waiting in line")).text_color(p.text_tertiary)) }))
                .child(div().w(px(70.)).flex_shrink_0().text_right().whitespace_nowrap().text_color(p.text_secondary).when(runs, |d| d.child(per_second(v, mb))))
        }),
    ));

    let conns = connections("files.example.com") * on_host("files.example.com");
    let cap = if s.download_per_host == 0 { t!("No limit").to_string() } else { s.download_per_host.to_string() };
    let rules = if s.download_servers.is_empty() {
        t!("No settings for single servers").to_string()
    } else {
        s.download_servers.iter().take(2).map(|r| if r.limit_mb == 0 { r.host.clone() } else { format!("{} ({} MB/s)", r.host, r.limit_mb) }).collect::<Vec<_>>().join(" · ")
    };
    let server = h_flex()
        .w_full()
        .flex_shrink_0()
        .gap_2()
        .child(part(v, &["download_per_host"]).flex_1().min_w_0().child(dim(p, format!("files.example.com: {conns} {} ({} {cap})", t!("connections"), t!("most")))))
        .child(part(v, &["download_servers"]).flex_1().min_w_0().child(dim(p, rules)));

    // where finished files land
    let finished = ["trail-ride.mp4", "album.flac", "trail.jpg", "budget-2026.xlsx"];
    let lit = (t * finished.len() as f32) as usize % finished.len();
    let place = |name: &str| {
        let ext = name.rsplit('.').next().unwrap_or("");
        s.download_categories.iter().find(|c| c.exts.iter().any(|e| e.eq_ignore_ascii_case(ext))).filter(|_| s.download_sort).map(|c| c.folder.clone())
    };
    let sorted = part(v, &["download_sort", "download_categories"]).flex_shrink_0().child(panel(p).w_full().px_2().py_1().flex().gap_1().children(finished.iter().enumerate().map(|(i, name)| {
        let dir = place(name);
        v_flex()
            .flex_1()
            .min_w_0()
            .rounded(px(p.row_radius))
            .px_1()
            .when(i == lit, |d| d.bg(p.selection))
            .child(h_flex().gap_1().items_center().child(icon(L::Folder, 12., if dir.is_some() { p.kinds[0] } else { p.text_tertiary })).child(line(dir.unwrap_or_else(|| "Downloads".to_string()))))
            .child(dim(p, *name))
    })));

    // the week, with the hours in which the queue runs
    let (start, stop, days) = (s.download_schedule_start as f32 / 1440., s.download_schedule_stop as f32 / 1440., s.download_schedule_days);
    let names = [t!("Mon"), t!("Tue"), t!("Wed"), t!("Thu"), t!("Fri"), t!("Sat"), t!("Sun")];
    let span = |from: f32, to: f32| div().absolute().top_0().bottom_0().left(relative(from)).w(relative((to - from).max(0.))).bg(p.accent);
    let week = part(v, &["download_schedule", "download_schedule_start", "download_schedule_stop", "download_schedule_days"]).flex_shrink_0().px_1().child(h_flex().w_full().gap_1().children(names.into_iter().enumerate().map(|(d, name)| {
        let on = days >> d & 1 == 1;
        let before = days >> ((d + 6) % 7) & 1 == 1;
        let strip = div().relative().w_full().h(px(7.)).rounded(px(2.)).overflow_hidden().bg(p.pressed);
        let strip = if !s.download_schedule {
            strip.child(span(0., 1.))
        } else if start < stop {
            strip.when(on, |x| x.child(span(start, stop)))
        } else {
            // a window over midnight ends on the next day
            strip.when(before, |x| x.child(span(0., stop))).when(on, |x| x.child(span(start, 1.)))
        };
        v_flex().flex_1().min_w_0().items_center().child(strip).child(dim(p, name))
    })));

    let hours = if s.download_schedule {
        let clock = |m: u16| format!("{:02}:{:02}", m / 60, m % 60);
        format!("{} {} - {}", t!("Runs"), clock(s.download_schedule_start), clock(s.download_schedule_stop))
    } else {
        t!("Runs at any time").to_string()
    };
    let then = match s.download_when_done {
        WhenDone::Nothing => t!("Then: nothing"),
        WhenDone::Close => t!("Then: close leaf"),
        WhenDone::Sleep => t!("Then: put this PC to sleep"),
        WhenDone::Shutdown => t!("Then: shut this PC down"),
    };
    let foot = h_flex()
        .w_full()
        .flex_shrink_0()
        .gap_2()
        .justify_between()
        .child(dim(p, hours))
        .child(part(v, &["download_when_done"]).flex_shrink_0().px_1().child(dim(p, then)));

    ground(v).child(top).child(list).child(server).child(sorted).child(week).child(foot).into_any_element()
}

pub(super) fn capture(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 6., 0.9, window, cx);
    let links: [(&str, u64); 3] = [("receipt.pdf", 420_000), ("holiday-photos.zip", 7_400_000), ("trail-ride.mp4", 230_000_000)];
    let now = (t * 3.) as usize % 3;
    let taken = |bytes: u64| s.capture_browser && bytes >= u64::from(s.capture_min_mb) * 1_048_576;

    let page = panel(p)
        .w_full()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .child(h_flex().w_full().h(px(28.)).gap_2().px_2().items_center().bg(p.header_fill).child(icon(L::ChevronLeft, 14., p.text_tertiary)).child(
            h_flex().flex_1().min_w_0().h(px(20.)).px_2().items_center().rounded_full().bg(p.field_bg).border_1().border_color(p.field_border).child(dim(p, "https://files.example.com/downloads")),
        ))
        .child(part(v, &["capture_min_mb"]).m_1().flex().flex_col().children(links.iter().enumerate().map(|(i, (name, bytes))| {
            row(p, L::Download, if i == now { p.accent } else { p.text_tertiary }, *name, size(v, *bytes)).rounded(px(p.row_radius)).when(i == now, |d| d.bg(p.selection))
        })));

    let target = |title: &str, mark: L, to_leaf: bool| {
        let here = taken(links[now].1) == to_leaf;
        panel(p)
            .flex_1()
            .h_full()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .child(h_flex().gap_2().items_center().child(icon(mark, 16., if here { p.accent } else { p.text_tertiary })).child(line(title.to_string()).font_weight(FontWeight::SEMIBOLD)))
            .children(links.iter().enumerate().filter(|(_, l)| taken(l.1) == to_leaf).map(|(i, (name, _))| {
                v_flex().w_full().child(line(*name)).when(i == now, |d| d.child(bar(p, (t * 3.).fract(), p.accent)))
            }))
    };
    let targets = part(v, &["capture_browser"]).flex_1().min_h_0().child(
        h_flex().size_full().gap_2().items_start().child(target(t!("The browser keeps it"), L::Globe, false)).child(target(t!("leaf downloads it"), L::FolderDown, true)),
    );

    let least = if s.capture_min_mb == 0 { t!("Every size goes to leaf").to_string() } else { t!("Files under {n} MB stay with the browser").replace("{n}", &s.capture_min_mb.to_string()) };
    let note = if s.capture_browser { least } else { t!("Capturing is off: the browser downloads everything itself").to_string() };
    ground(v).child(page).child(targets).child(dim(p, note).flex_shrink_0()).into_any_element()
}

pub(super) fn video(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 7., 0.6, window, cx);
    let quality = s.ytdlp_quality;
    let (height, bytes) = match quality {
        0 => ("2160p".to_string(), 940_000_000u64),
        n => (format!("{n}p"), u64::from(n) * 260_000),
    };
    let choice = |label: String, value: u32| chip(p, label, value == quality);
    let path = if s.ytdlp_path.trim().is_empty() { t!("yt-dlp: found on the PATH").to_string() } else { format!("yt-dlp: {}", s.ytdlp_path.trim()) };
    let dialog = v_flex()
        .w_full()
        .max_w(px(460.))
        .p_3()
        .gap_2()
        .rounded(theme::RADIUS)
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
        .shadow_lg()
        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Download here")))
        .child(h_flex().w_full().h(px(26.)).px_2().items_center().rounded(px(p.control_radius)).bg(p.field_bg).border_1().border_color(p.field_border).child(line("https://video.example.com/watch/trail-ride")))
        .child(part(v, &["ytdlp_quality"]).child(h_flex().gap_1().items_center().flex_wrap().child(choice(t!("Best").to_string(), 0)).child(choice("1080p".to_string(), 1080)).child(choice("720p".to_string(), 720))))
        .child(row(p, L::Film, p.kinds[2], format!("trail-ride ({height}).mp4"), size(v, bytes)))
        .child(bar(p, t, p.accent))
        .child(part(v, &["ytdlp_path"]).child(dim(p, path)));
    ground(v).justify_center().items_center().child(dialog).into_any_element()
}

/// How the connections of a kind of download go: through leaf's VPN only, or straight.
fn route(v: View<'_>, key: &str, vpn_only: bool, server: &str) -> Div {
    let p = v.p;
    part(v, &[key]).flex_shrink_0().child(
        panel(p)
            .w_full()
            .px_2()
            .py_1()
            .flex()
            .gap_2()
            .items_center()
            .child(icon(L::Monitor, 14., p.text_secondary))
            .child(div().flex_1().h(px(2.)).bg(if vpn_only { p.accent } else { p.border_strong }))
            .child(icon(if vpn_only { L::ShieldCheck } else { L::ArrowRight }, 14., if vpn_only { p.accent } else { p.text_tertiary }))
            .child(line(if vpn_only { t!("Only through the VPN, else it waits") } else { t!("Direct connection") }))
            .child(div().flex_1().h(px(2.)).bg(if vpn_only { p.accent } else { p.border_strong }))
            .child(dim(p, server.to_string())),
    )
}

pub(super) fn usenet(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 9., 0.95, window, cx);

    let servers: Vec<(String, String)> = if s.usenet_servers.is_empty() {
        vec![("news.example.com:563".to_string(), format!("20 {} · TLS", t!("connections")))]
    } else {
        s.usenet_servers.iter().take(2).map(|u| (format!("{}:{}", u.host, u.port), format!("{} {} · {}", u.connections, t!("connections"), if u.tls { "TLS" } else { t!("not encrypted") }))).collect()
    };
    let server_name = servers[0].0.clone();
    let list = part(v, &["usenet_servers"]).flex_shrink_0().child(panel(p).w_full().p_1().flex().flex_col().children(servers.into_iter().map(|(name, what)| row(p, L::Server, p.text_secondary, name, what))));

    // what a job goes through
    let mut steps = vec![t!("Download"), t!("Repair")];
    if s.usenet_unpack {
        steps.push(t!("Unpack"));
    }
    if s.usenet_cleanup {
        steps.push(t!("Clean up"));
    }
    let at = ((t * (steps.len() as f32 + 1.)) as usize).min(steps.len());
    let done = at == steps.len();
    let stages = part(v, &["usenet_unpack", "usenet_cleanup"]).flex_shrink_0().px_1().child(h_flex().gap_1().overflow_hidden().children(steps.iter().enumerate().map(|(i, name)| chip(p, *name, i == at || done))));

    // what the folder holds in the end
    let mut files: Vec<(&str, L)> = Vec::new();
    if s.usenet_unpack {
        files.push(("holiday-photos", L::Folder));
    }
    if !s.usenet_unpack || !s.usenet_cleanup {
        files.push(("holiday-photos.part1.rar", L::FileArchive));
        files.push(("holiday-photos.part2.rar", L::FileArchive));
    }
    if !s.usenet_cleanup {
        files.push(("holiday-photos.par2", L::File));
        files.push(("sample.mp4", L::Film));
    }
    let result = part(v, &["usenet_unpack", "usenet_cleanup", "usenet_incomplete_folder"]).flex_1().min_h_0().overflow_hidden().child(
        panel(p)
            .size_full()
            .p_1()
            .flex()
            .flex_col()
            .child(dim(p, t!("In the download folder afterwards")).px_1().flex_shrink_0())
            .children(files.into_iter().map(|(n, mark)| row(p, mark, if done { p.accent } else { p.text_tertiary }, n, ""))),
    );

    let watch = s.usenet_watch_folder.trim();
    let watching = part(v, &["usenet_watch_folder"]).flex_shrink_0().child(
        h_flex()
            .gap_2()
            .px_1()
            .items_center()
            .overflow_hidden()
            .child(icon(L::FolderSearch, 14., if watch.is_empty() { p.text_tertiary } else { p.accent }))
            .child(dim(p, if watch.is_empty() { t!("No watch folder").to_string() } else { format!("{} {watch}", t!("Watching")) })),
    );

    ground(v).child(list).child(route(v, "usenet_vpn_only", s.usenet_vpn_only, &server_name)).child(stages).child(result).child(watching).into_any_element()
}

pub(super) fn torrent(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 8., 0.62, window, cx);
    let silent = s.torrent_no_upload;
    let job = panel(p)
        .w_full()
        .p_2()
        .flex()
        .flex_col()
        .gap_1()
        .flex_shrink_0()
        .child(h_flex().gap_2().items_center().child(icon(L::Download, 14., p.accent)).child(line("trail-maps-collection").flex_1().font_weight(FontWeight::SEMIBOLD)).child(dim(p, size(v, 2_400_000_000))))
        .child(bar(p, t, p.accent))
        .child(
            h_flex()
                .gap_3()
                .items_center()
                .child(dim(p, format!("{} {}/{}", t!("Down"), size(v, 9_800_000), t!("s"))))
                .child(part(v, &["torrent_no_upload"]).child(dim(p, if silent { t!("Never uploads").to_string() } else { format!("{} {}/{}", t!("Up"), size(v, 1_300_000), t!("s")) }))),
        );
    let peers = part(v, &["torrent_no_upload"]).flex_1().min_h_0().overflow_hidden().child(panel(p).size_full().p_1().flex().flex_col().children(
        ["192.0.2.14", "192.0.2.37", "192.0.2.81", "192.0.2.102"].into_iter().map(|peer| {
            h_flex()
                .h(px(20.))
                .flex_shrink_0()
                .px_1()
                .gap_2()
                .items_center()
                .child(line(peer).flex_1())
                .child(icon(L::ArrowDown, 12., p.accent))
                .child(icon(if silent { L::Ban } else { L::ArrowUp }, 12., if silent { p.text_tertiary } else { p.warning }))
        }),
    ));
    ground(v).child(job).child(route(v, "torrent_vpn_only", s.torrent_vpn_only, "peers")).child(peers).into_any_element()
}
