//! The bodies of the Home widgets (the six sections the page had before it was a dashboard, unchanged inside). Each reads its data
//! when it is drawn, and only then.

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::{Location, format};

use super::{Size, WidgetCx};
use crate::folder_view::{FolderEvent, FolderView, open_in_background, tile_cols};
use crate::icons;
use crate::places;
use crate::t;
use crate::theme::{self, Palette};

fn card(id: ElementId, p: &Palette) -> Stateful<Div> {
    v_flex()
        .id(id)
        .p_3()
        .gap_2()
        .min_w_0()
        .rounded(px(p.tile_radius))
        .bg(p.tile_bg)
        .border_1()
        .border_color(p.border)
        .cursor_pointer()
        .hover(|s| s.bg(p.tile_hover))
}

/// The right press on a tile: asks the window for the menu of what it shows.
fn menu_of(path: std::path::PathBuf, is_dir: bool, cx: &mut Context<FolderView>) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static + use<> {
    let view = cx.entity();
    move |_, _, cx| {
        cx.stop_propagation();
        view.update(cx, |_, cx| cx.emit(FolderEvent::HomeMenu(path.clone(), is_dir)));
    }
}

/// The middle press on a tile: the place it stands for in a new tab, as in the sidebar and the list.
fn tab_of(loc: Location, cx: &mut Context<FolderView>) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static + use<> {
    let view = cx.entity();
    move |_, _, cx| {
        cx.stop_propagation();
        view.update(cx, |_, cx| cx.emit(FolderEvent::OpenInNewTab(loc.clone())));
    }
}

/// A tile standing for the folder `dir` takes dropped files by the sidebar's rules, with its highlight.
fn takes_files(card: Stateful<Div>, dir: std::path::PathBuf, p: &Palette) -> Stateful<Div> {
    let (bg, border) = (p.selection, p.accent);
    card.drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(bg).border_1().border_color(border))
        .on_drag_move::<ExternalPaths>(crate::folder_view::drop_effect_over(dir.clone()))
        .on_drop(move |paths: &ExternalPaths, _, cx| crate::workspace::drop_files(paths, dir.clone(), cx))
}

pub fn pinned(v: &mut FolderView, w: &WidgetCx, cx: &mut Context<FolderView>) -> Option<AnyElement> {
    let pinned = v.places.read(cx).pinned.clone();
    if pinned.is_empty() {
        return None;
    }
    let p = &w.p;
    let mut grid = div().grid().grid_cols(tile_cols(w.width, 140., 220., 12.)).gap_3();
    for (i, f) in pinned.into_iter().enumerate() {
        let path = f.path.clone();
        grid = grid.child(
            takes_files(card(("pin", i).into(), p), f.path.clone(), p)
                .child(match crate::logos::place(&f.path, &f.title, f.icon != L::Folder, 28., p.text, &v.images, cx) {
                    Some(im) => crate::logos::element(im, 28.),
                    None => Icon::new(f.icon).size(px(28.)).text_color(p.accent).into_any_element(),
                })
                .child(div().text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(crate::i18n::td(&f.title)))
                .on_mouse_down(MouseButton::Right, menu_of(f.path.clone(), true, cx))
                .on_mouse_down(MouseButton::Middle, tab_of(Location::Path(f.path.clone()), cx))
                .on_click(cx.listener(move |this, _, _, cx| this.navigate(Location::Path(path.clone()), cx))),
        );
    }
    Some(grid.into_any_element())
}

/// Spinning or not, per drive root, asked once off the UI thread (`None` = not asked yet or the system does not say).
static MEDIA: std::sync::Mutex<Option<std::collections::HashMap<std::path::PathBuf, Option<bool>>>> = std::sync::Mutex::new(None);

/// What the drive tiles know about each fixed drive's health: the last unelevated reading (`None` inside = the drive is not a plain
/// disk and has no health line), and when it was taken. Read off the UI thread, and only while a tile asks for it (so only while the
/// tiles are on screen), at most once a minute.
struct HealthSlot {
    /// `None`: never read.
    at: Option<std::time::Instant>,
    reading: Option<leaf_sys::drives::DriveHealth>,
    busy: bool,
}
static HEALTH: std::sync::Mutex<Option<std::collections::HashMap<std::path::PathBuf, HealthSlot>>> = std::sync::Mutex::new(None);

/// What the administrator helper read, per disk number, and when. Used on the tiles for [`ADMIN_FRESH`] after it was read: a
/// temperature from long ago is not shown as the current one.
static ADMIN_READ: std::sync::Mutex<Vec<(std::time::Instant, leaf_sys::drives::DriveHealth)>> = std::sync::Mutex::new(Vec::new());
const HEALTH_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
const ADMIN_FRESH: std::time::Duration = std::time::Duration::from_secs(150);

/// The health of the drive at `root` to show (with when it was read), asking for a new reading when the last is a minute old.
/// `None`: nothing to show (not asked yet, or not a plain disk).
fn health_of(root: &std::path::Path, cx: &mut Context<FolderView>) -> Option<(leaf_sys::drives::DriveHealth, std::time::Instant)> {
    let (shown, ask) = {
        let mut g = HEALTH.lock().ok()?;
        let m = g.get_or_insert_with(Default::default);
        let slot = m.entry(root.to_path_buf()).or_insert(HealthSlot { at: None, reading: None, busy: false });
        let ask = !slot.busy && slot.at.is_none_or(|t| t.elapsed() >= HEALTH_EVERY);
        if ask {
            slot.busy = true;
        }
        (slot.reading.clone().zip(slot.at), ask)
    };
    if ask {
        let root = root.to_path_buf();
        cx.spawn(async move |this, cx| {
            let r2 = root.clone();
            let reading = cx
                .background_executor()
                .spawn(async move {
                    let h = leaf_sys::drives::disk_health(&r2)?;
                    // a helper that already runs gives more (wear, power-on hours); none is started for this
                    if let (Some(disk), true) = (h.disk, crate::admin::active()) {
                        if let Ok(list) = crate::admin::drive_health(Some(disk), false) {
                            remember_admin(list);
                        }
                    }
                    Some(h)
                })
                .await;
            if let Ok(mut g) = HEALTH.lock() {
                g.get_or_insert_with(Default::default).insert(root, HealthSlot { at: Some(std::time::Instant::now()), reading, busy: false });
            }
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }
    let (mut h, at) = shown?;
    if let Some(disk) = h.disk {
        if let Ok(g) = ADMIN_READ.lock() {
            if let Some((_, a)) = g.iter().find(|(t, a)| a.disk == Some(disk) && t.elapsed() < ADMIN_FRESH) {
                h.fill_from(a);
            }
        }
    }
    Some((h, at))
}

fn remember_admin(list: Vec<leaf_sys::drives::DriveHealth>) {
    if let Ok(mut g) = ADMIN_READ.lock() {
        let now = std::time::Instant::now();
        for a in list {
            g.retain(|(_, o)| o.disk != a.disk);
            g.push((now, a));
        }
    }
}

fn health_word(h: leaf_sys::drives::Health) -> &'static str {
    use leaf_sys::drives::Health;
    match h {
        Health::Good => t!("Good"),
        Health::Warning => t!("Warning"),
        Health::Failing => t!("Failing"),
        Health::Unknown => t!("Unknown"),
    }
}

fn health_color(h: leaf_sys::drives::Health, p: &Palette) -> Hsla {
    use leaf_sys::drives::Health;
    match h {
        Health::Good => p.success,
        Health::Warning => p.warning,
        Health::Failing => p.danger,
        // (not known is not good: the colour of "nothing said")
        Health::Unknown => p.text_tertiary,
    }
}

fn ago(at: std::time::Instant) -> String {
    let s = at.elapsed().as_secs();
    if s < 5 {
        t!("just now").to_string()
    } else if s < 90 {
        format!("{s} {}", t!("seconds ago"))
    } else {
        format!("{} {}", s / 60, t!("minutes ago"))
    }
}

fn source_word(s: leaf_sys::drives::HealthSource) -> &'static str {
    use leaf_sys::drives::HealthSource as S;
    match s {
        S::StorageManagement => t!("Windows storage health status"),
        S::DeviceQuery => t!("the drive's own sensor"),
        S::Hwmon => t!("the kernel's hardware monitor"),
        S::Udisks => t!("SMART data from udisks2"),
        S::Administrator => t!("administrator helper"),
    }
}

/// The detail of a drive's health: what was read, when and from where; and, where wear and hours need administrator rights, the
/// button that reads them (the permission prompt comes from that click only).
fn show_health(h: leaf_sys::drives::DriveHealth, at: std::time::Instant, p: &Palette, window: &mut Window, cx: &mut Context<FolderView>) {
    use crate::fluent_menu::{Item, Menu, MenuIcon};
    let row = |label: &'static str, value: String| Item::action(label, MenuIcon::None, |_, _| {}).hint(value);
    let unknown = || t!("Not known").to_string();
    let mut items = vec![
        Item::action(t!("Health"), MenuIcon::Dot(health_color(h.health, p)), |_, _| {}).hint(health_word(h.health)),
        row(t!("Temperature"), h.temperature_c.map(|c| format!("{c} °C")).unwrap_or_else(unknown)),
        row(t!("Wear"), h.wear_percent.map(|w| format!("{w} % {}", t!("used"))).unwrap_or_else(unknown)),
        row(t!("Powered on"), h.power_on_hours.map(|n| format!("{n} {}", t!("hours"))).unwrap_or_else(unknown)),
        row(t!("Read"), ago(at)),
    ];
    // (where it was read from: one row per source, so a long name keeps its own line and the label stays in view)
    if h.sources.is_empty() {
        items.push(row(t!("From"), unknown()));
    }
    for (i, s) in h.sources.iter().enumerate() {
        items.push(row(if i == 0 { t!("From") } else { "" }, source_word(*s).to_string()));
    }
    if leaf_sys::drives::HEALTH_NEEDS_ADMIN && h.wear_percent.is_none() && h.power_on_hours.is_none() {
        let this = cx.entity();
        items.push(Item::Separator);
        items.push(
            Item::action(t!("Read health as administrator"), MenuIcon::Lucide(L::ShieldCheck), move |_, cx| {
                let this = this.clone();
                cx.spawn(async move |cx| {
                    // (the one place that may start the helper: the click)
                    let got = cx.background_executor().spawn(async move { crate::admin::drive_health(None, true) }).await;
                    match got {
                        Ok(list) => remember_admin(list),
                        Err(e) => log::info!("drive health as administrator: {e:#}"),
                    }
                    let _ = this.update(cx, |_, cx| cx.notify());
                })
                .detach();
            })
            .enabled(crate::admin::available() && crate::admin::blocked().is_none()),
        );
    }
    crate::fluent_menu::show(Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
}

fn media_of(root: &std::path::Path, local: bool, cx: &mut Context<FolderView>) -> Option<&'static str> {
    if !local {
        return None;
    }
    spins(root, cx).map(|hdd| if hdd { "HDD" } else { "SSD" })
}

/// Whether the drive at `root` is a hard disk (`false`: an SSD). `None`: not asked yet (it is now, off the UI thread, and the windows
/// are drawn again with the answer), or the system does not say.
pub fn spins(root: &std::path::Path, cx: &mut App) -> Option<bool> {
    {
        let mut g = MEDIA.lock().ok()?;
        let m = g.get_or_insert_with(Default::default);
        if let Some(r) = m.get(root) {
            return *r;
        }
        m.insert(root.to_path_buf(), None);
    }
    let root = root.to_path_buf();
    cx.spawn(async move |cx| {
        let r2 = root.clone();
        let r = cx.background_executor().spawn(async move { leaf_sys::drives::seek_penalty(&r2) }).await;
        if let Ok(mut g) = MEDIA.lock() {
            g.get_or_insert_with(Default::default).insert(root, r);
        }
        cx.update(|cx| cx.refresh_windows());
    })
    .detach();
    None
}

/// Read and write throughput per local drive root, from two readings of the disk counters (`leaf_sys::drives::disk_counters`).
#[derive(Default)]
struct Io {
    roots: Vec<std::path::PathBuf>,
    last: std::collections::HashMap<std::path::PathBuf, (std::time::Instant, u64, u64)>,
    rate: std::collections::HashMap<std::path::PathBuf, (u64, u64)>,
    running: bool,
    /// When the drive tiles were last drawn: the sampling stops a few seconds after the Home page is no longer on screen.
    seen: Option<std::time::Instant>,
}
static IO: std::sync::Mutex<Option<Io>> = std::sync::Mutex::new(None);

fn io_with<R>(f: impl FnOnce(&mut Io) -> R) -> Option<R> {
    IO.lock().ok().map(|mut g| f(g.get_or_insert_with(Default::default)))
}

/// Called while the drive tiles are drawn: keeps the sampler running (one reading every 2 seconds, off the UI thread) and lets it
/// stop by itself when the tiles have not been drawn for 5 seconds.
fn io_touch(roots: Vec<std::path::PathBuf>, cx: &mut Context<FolderView>) {
    let start = io_with(|io| {
        io.seen = Some(std::time::Instant::now());
        io.roots = roots;
        !std::mem::replace(&mut io.running, true)
    });
    if start != Some(true) {
        return;
    }
    cx.spawn(async move |this, cx| {
        loop {
            let roots = io_with(|io| {
                if io.seen.is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(5)) {
                    io.running = false;
                    // (a reading taken long ago is no base for the next one)
                    io.last.clear();
                    io.rate.clear();
                    return None;
                }
                Some(io.roots.clone())
            })
            .flatten();
            let Some(roots) = roots else { break };
            let got = cx
                .background_executor()
                .spawn(async move { roots.into_iter().filter_map(|r| leaf_sys::drives::disk_counters(&r).map(|(rd, wr)| (r, rd, wr))).collect::<Vec<_>>() })
                .await;
            let now = std::time::Instant::now();
            io_with(|io| {
                for (root, rd, wr) in got {
                    if let Some((t0, r0, w0)) = io.last.get(&root) {
                        let secs = now.duration_since(*t0).as_secs_f64().max(0.001);
                        io.rate.insert(root.clone(), ((rd.saturating_sub(*r0) as f64 / secs) as u64, (wr.saturating_sub(*w0) as f64 / secs) as u64));
                    }
                    io.last.insert(root, (now, rd, wr));
                }
            });
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                io_with(|io| io.running = false);
                break;
            }
            cx.background_executor().timer(std::time::Duration::from_secs(2)).await;
        }
    })
    .detach();
}

pub fn drives(v: &mut FolderView, w: &WidgetCx, cx: &mut Context<FolderView>) -> Option<AnyElement> {
    let drives = v.places.read(cx).drives.clone();
    io_touch(drives.iter().filter(|d| matches!(d.kind, leaf_sys::DriveKind::Fixed | leaf_sys::DriveKind::Removable)).map(|d| d.root.clone()).collect(), cx);
    let p = &w.p;
    let mut grid = div().grid().grid_cols(tile_cols(w.width, 240., 340., 12.)).gap_3();
    for (i, d) in drives.into_iter().enumerate() {
        let root = d.root.clone();
        let usage_root = d.root.clone();
        let frac = d.used_fraction();
        let bar_color = if frac > 0.9 { p.danger } else { p.accent };
        let local = matches!(d.kind, leaf_sys::DriveKind::Fixed | leaf_sys::DriveKind::Removable);
        // (fixed drives only: removable and network drives have no health line)
        let health = if d.kind == leaf_sys::DriveKind::Fixed { health_of(&d.root, cx) } else { None };
        let kind_line = [Some(d.fs.clone()).filter(|f| !f.is_empty()), media_of(&d.root, local, cx).map(str::to_string)].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        grid = grid.child(
            takes_files(card(("drive", i).into(), p), d.root.clone(), p)
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(match crate::logos::drive(d.kind, &d.root, 28., p.text, cx) {
                            Some(im) => crate::logos::element(im, 28.),
                            None => Icon::new(places::drive_icon(&d)).size(px(28.)).text_color(p.text_secondary).into_any_element(),
                        })
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(div().text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(crate::places::drive_name(&d)))
                                .child(
                                    div()
                                        .h(px(6.))
                                        .w_full()
                                        .rounded_full()
                                        .bg(p.pressed)
                                        .child(div().h_full().rounded_full().bg(bar_color).w(relative(frac))),
                                )
                                .child(div().text_xs().text_color(p.text_secondary).overflow_hidden().text_ellipsis().whitespace_nowrap().child(if d.total > 0 {
                                    format!("{} {} / {}", format::size(d.free), t!("free"), format::size(d.total))
                                } else {
                                    String::new()
                                }))
                                .when(!kind_line.is_empty() || health.is_some(), |c| {
                                    c.child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .text_xs()
                                            .text_color(p.text_tertiary)
                                            .child(div().child(kind_line))
                                            .children(health.map(|(h, at)| {
                                                let detail = h.clone();
                                                let pal = p.clone();
                                                div()
                                                    .id(("drive-health", i))
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .px_1()
                                                    .rounded(theme::RADIUS_SM)
                                                    .hover(|s| s.bg(p.hover))
                                                    .tooltip(move |w, cx| {
                                                        gpui_kit::component::tooltip::Tooltip::new(format!("{}: {}", t!("Health"), health_word(h.health))).build(w, cx)
                                                    })
                                                    .child(div().size(px(7.)).flex_shrink_0().rounded_full().bg(health_color(detail.health, p)))
                                                    .children(detail.temperature_c.map(|c| format!("{c} °C")))
                                                    .on_click(cx.listener(move |_, _, window, cx| {
                                                        cx.stop_propagation();
                                                        show_health(detail.clone(), at, &pal, window, cx);
                                                    }))
                                            })),
                                    )
                                })
                                .children(io_with(|io| io.rate.get(&d.root).copied()).flatten().map(|(rd, wr)| {
                                    div().text_xs().text_color(p.text_tertiary).child(format!("{} {}/s · {} {}/s", t!("Read"), format::size(rd), t!("Write"), format::size(wr)))
                                })),
                        )
                        // where the space goes, as its own tab (the card itself opens the drive)
                        .child(
                            div()
                                .id(("drive-usage", i))
                                .size(px(28.))
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .rounded(theme::RADIUS_SM)
                                .hover(|s| s.bg(p.hover))
                                .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Show disk usage")).build(w, cx))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(FolderEvent::OpenInNewTab(Location::DiskUsage(usage_root.clone())))
                                }))
                                .child(Icon::new(L::ChartPie).size(px(16.)).text_color(p.text_secondary)),
                        ),
                )
                .on_mouse_down(MouseButton::Right, menu_of(d.root.clone(), true, cx))
                .on_mouse_down(MouseButton::Middle, tab_of(Location::Path(d.root.clone()), cx))
                .on_click(cx.listener(move |this, _, _, cx| this.navigate(Location::Path(root.clone()), cx))),
        );
    }
    // volumes that are not mounted: greyed, and a click mounts and opens them
    for (i, vol) in v.places.read(cx).volumes.clone().into_iter().enumerate() {
        grid = grid.child(
            card(("volume", i).into(), p)
                .opacity(0.55)
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(Icon::new(places::volume_icon(&vol)).size(px(28.)).text_color(p.text_secondary))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(div().text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(places::volume_name(&vol)))
                                .child(div().text_xs().text_color(p.text_secondary).child(t!("Not mounted"))),
                        ),
                )
                .on_click(cx.listener(move |_, _, window, cx| {
                    let me = cx.entity().downgrade();
                    let open = move |root: std::path::PathBuf, _: &mut Window, cx: &mut App| {
                        let _ = me.update(cx, |this, cx| this.navigate(Location::Path(root), cx));
                    };
                    places::mount_volume(vol.clone(), open, window, cx);
                })),
        );
    }
    Some(grid.into_any_element())
}

/// Phones and cameras (not drives): none connected = nothing to show.
pub fn devices(v: &mut FolderView, w: &WidgetCx, cx: &mut Context<FolderView>) -> Option<AnyElement> {
    let devices = v.places.read(cx).devices.clone();
    if devices.is_empty() {
        return None;
    }
    let p = &w.p;
    let mut grid = div().grid().grid_cols(tile_cols(w.width, 240., 340., 12.)).gap_3();
    for (i, d) in devices.into_iter().enumerate() {
        let loc = Location::Shell { parsing: d.parsing.clone(), name: d.name.clone() };
        let (for_tab, for_menu) = (loc.clone(), loc.clone());
        grid = grid.child(
            card(("device", i).into(), p)
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(Icon::new(L::Usb).size(px(28.)).text_color(p.text_secondary))
                        .child(div().flex_1().min_w_0().text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(d.name)),
                )
                .on_mouse_down(MouseButton::Right, cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.emit(FolderEvent::PlaceMenu(for_menu.clone()));
                }))
                .on_mouse_down(MouseButton::Middle, tab_of(for_tab, cx))
                .on_click(cx.listener(move |this, _, _, cx| this.navigate(loc.clone(), cx))),
        );
    }
    Some(grid.into_any_element())
}

pub fn network(v: &mut FolderView, w: &WidgetCx, cx: &mut Context<FolderView>) -> Option<AnyElement> {
    let network = v.places.read(cx).network.clone();
    if network.is_empty() {
        return None;
    }
    let p = &w.p;
    let mut grid = div().grid().grid_cols(tile_cols(w.width, 240., 340., 12.)).gap_3();
    for (i, (name, target)) in network.into_iter().enumerate() {
        let shown_target = target.to_string_lossy().into_owned();
        let (for_tab, for_menu) = (target.clone(), target.clone());
        grid = grid.child(
            card(("home-net", i).into(), p)
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(Icon::new(L::Network).size(px(28.)).text_color(p.text_secondary))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(crate::rtl::display_text(&name)))
                                .child(div().text_xs().text_color(p.text_secondary).overflow_hidden().text_ellipsis().whitespace_nowrap().child(shown_target)),
                        ),
                )
                .on_mouse_down(MouseButton::Right, cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.emit(FolderEvent::PlaceMenu(crate::remote::network_place(for_menu.clone())));
                }))
                .on_mouse_down(MouseButton::Middle, cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.emit(FolderEvent::OpenInNewTab(crate::remote::network_place(for_tab.clone())));
                }))
                .on_click(cx.listener(move |this, _, _, cx| this.navigate(crate::remote::network_place(target.clone()), cx))),
        );
    }
    Some(grid.into_any_element())
}

/// Every tag with how many items carry it.
pub fn tags(_: &mut FolderView, w: &WidgetCx, cx: &mut Context<FolderView>) -> Option<AnyElement> {
    let defs = cx.global::<crate::tags::Tags>().0.defs.clone();
    let tags: Vec<(u32, String, u32, usize)> = defs.into_iter().map(|d| (d.id, d.name, d.color, crate::tags::shown_count(cx, d.id))).collect();
    if tags.is_empty() {
        return None;
    }
    let p = &w.p;
    let mut grid = div().grid().grid_cols(tile_cols(w.width, 140., 220., 12.)).gap_3();
    for (id, name, color, count) in tags {
        grid = grid.child(
            card(("home-tag", id as usize).into(), p)
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().size(px(10.)).flex_shrink_0().when(!p.square_marks, |d| d.rounded_full()).bg(crate::tags::color(color)))
                        .child(div().flex_1().min_w_0().text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(crate::i18n::td(&name))),
                )
                .child(div().text_xs().text_color(p.text_secondary).child(crate::i18n::items(count)))
                // files dropped on a tag get it; they stay where they are, so the pointer says "copy", never "move"
                .drag_over::<ExternalPaths>({
                    let (bg, border) = (p.selection, p.accent);
                    move |s, _, _, _| s.bg(bg).border_1().border_color(border)
                })
                .on_drag_move::<ExternalPaths>(|ev, _, _| {
                    if ev.bounds.contains(&ev.event.position) {
                        crate::platform::gpui::dnd_hint::set(crate::platform::gpui::dnd_hint::COPY);
                    }
                })
                .on_drop(move |paths: &ExternalPaths, _, cx| crate::tags::add_to(cx, id, paths.paths()))
                .on_mouse_down(MouseButton::Middle, tab_of(Location::Tag(id), cx))
                .on_click(cx.listener(move |this, _, _, cx| this.navigate(Location::Tag(id), cx))),
        );
    }
    Some(grid.into_any_element())
}

pub fn recent(v: &mut FolderView, w: &WidgetCx, cx: &mut Context<FolderView>) -> Option<AnyElement> {
    let cleared = cx.global::<crate::settings::Settings>().recent_cleared_ms;
    let recent: Vec<places::Recent> = v.places.read(cx).recent.iter().filter(|r| r.used_ms > cleared).cloned().collect();
    if recent.is_empty() {
        return None;
    }
    let p = &w.p;
    // narrow: the name takes the room and the folder it is in is left out
    let roomy = matches!(w.size, Size::Wide | Size::Large) && w.width >= 560.;
    let mut list = v_flex().gap_0p5();
    for (i, r) in recent.into_iter().enumerate() {
        let e = rf_core::Entry::new(&r.name, if r.is_dir { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File }, 0, 0, 0, 0);
        let cat = icons::category(&e);
        let parent = r.target.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let target = r.target.clone();
        let is_dir = r.is_dir;
        // folders under their Explorer name (Downloads → İndirilenler)
        let shown: String = if is_dir { leaf_sys::localized::label_if_known(&target).map_or_else(|| r.name.clone(), |l| l.to_string()) } else { r.name.clone() };
        let name = div().overflow_hidden().text_ellipsis().whitespace_nowrap().child(shown);
        list = list.child(
            h_flex()
                .id(("recent", i))
                .h(theme::ROW_H)
                .px_2()
                .gap_3()
                .items_center()
                .rounded(theme::RADIUS_SM)
                .text_sm()
                .hover(|s| s.bg(p.hover))
                .cursor_pointer()
                .child(crate::logos::item(&r.name, r.is_dir, cat, 16., p, cx))
                .map(|d| {
                    if roomy {
                        d.child(name.w(px(260.)).flex_shrink_0())
                            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().text_color(p.text_tertiary).child(parent))
                    } else {
                        d.child(name.flex_1().min_w_0())
                    }
                })
                .child(div().w(px(130.)).flex_shrink_0().text_color(p.text_secondary).child(format::datetime(r.used_ms)))
                .on_mouse_down(MouseButton::Right, menu_of(target.clone(), is_dir, cx))
                .when(is_dir, |d| d.on_mouse_down(MouseButton::Middle, tab_of(Location::Path(target.clone()), cx)))
                // dragged out like a row of the list (the owner: "son kullanılanlarda ... drag drop ta olmuyor")
                .on_mouse_down(MouseButton::Left, {
                    let target = target.clone();
                    cx.listener(move |this, ev: &MouseDownEvent, _, _| this.home_press = Some((target.clone(), ev.position)))
                })
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, _| {
                    let Some((path, at)) = this.home_press.as_ref() else { return };
                    if ev.pressed_button != Some(MouseButton::Left) {
                        this.home_press = None;
                        return;
                    }
                    let (dx, dy) = (f32::from(ev.position.x - at.x), f32::from(ev.position.y - at.y));
                    if dx * dx + dy * dy > 36.0 {
                        let path = path.clone();
                        this.home_press = None;
                        crate::ops::drag_paths_out(vec![path]);
                    }
                }))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.home_press = None;
                    if is_dir {
                        this.navigate(Location::Path(target.clone()), cx);
                    } else {
                        open_in_background(target.clone(), cx);
                    }
                })),
        );
    }
    Some(list.into_any_element())
}

/// Recent's "Clear".
pub fn recent_clear(p: &Palette, cx: &mut Context<FolderView>) -> AnyElement {
    div()
        .id("recent-clear")
        .px_2()
        .py_0p5()
        .rounded(theme::RADIUS_SM)
        .text_xs()
        .text_color(p.text_secondary)
        .cursor_pointer()
        .hover(|s| s.bg(p.hover).text_color(p.text))
        .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Empties this list; the system's own list of recent items is left alone")).build(w, cx))
        .child(t!("Clear"))
        .on_click(cx.listener(|_, _, _, cx| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
            crate::settings::update(cx, |s| s.recent_cleared_ms = now);
            cx.notify();
        }))
        .into_any_element()
}
