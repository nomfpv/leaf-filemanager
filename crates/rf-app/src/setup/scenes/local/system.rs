//! Deleting and renaming, what opens at the next start, the tray corner, the default file manager, and what leaf keeps and reads.

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{View, caption, card, desk, file_row, line, on, pill, ring, size, step, tab_strip, title};
use crate::settings::{ArchiveOpen, DeletePref, NewTabOpens, RendererPref, StartupPref};
use crate::t;

const MB: u64 = 1 << 20;

/// Whether deleting asks first.
pub(super) fn asks(pref: DeletePref, permanent: bool) -> bool {
    match pref {
        DeletePref::Always => true,
        DeletePref::PermanentOnly => permanent,
        DeletePref::Never => false,
    }
}

/// A small leaf window: a tab strip and what is below it.
fn win(v: View<'_>, tabs: &[(&str, bool)], body: impl IntoElement) -> Div {
    card(v).w_full().bg(v.p.content_bg.opacity(1.0)).child(tab_strip(v, tabs)).child(v_flex().p_1().gap_0p5().child(body))
}

fn files(v: View<'_>, rows: &[(&str, bool)]) -> Div {
    v_flex().gap_0p5().children(rows.iter().map(|(name, selected)| file_row(v, name, *selected, "")))
}

/// The scene's page: things from the top down and one sentence under them.
fn column(v: View<'_>, things: Vec<AnyElement>, note: impl Into<SharedString>) -> AnyElement {
    desk(v)
        .child(
            v_flex()
                .size_full()
                .p_3()
                .gap_2()
                .child(v_flex().flex_1().min_h_0().gap_2().overflow_hidden().items_center().justify_center().children(things))
                .child(caption(v, note)),
        )
        .into_any_element()
}

fn wide(child: impl IntoElement) -> AnyElement {
    div().w_full().max_w(px(460.)).child(child).into_any_element()
}

pub fn delete(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let dialog = |head: &str, message: String, yes: &str, no: &str, danger: bool| {
        card(v)
            .p_3()
            .gap_2()
            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(head.to_string()))
            .child(div().text_color(p.text_secondary).child(message))
            .child(h_flex().gap_2().justify_end().child(pill(v, yes.to_string(), !danger).when(danger, |d| d.bg(p.danger).border_color(p.danger).text_color(white()))).child(pill(v, no.to_string(), false)))
    };
    if on(&v, "warn_extension_change") {
        let warn = v.s.warn_extension_change;
        let done = step(v, window, cx, 1400, 2) == 1;
        let name = if done && !warn { "holiday.txt" } else { "holiday.jpg" };
        let mut things = vec![wide(win(v, &[("holiday-photos", true)], files(v, &[(name, true), ("trail.jpg", false)])))];
        if done && warn {
            let text = t!("If you change a file name extension, the file might become unusable. Are you sure you want to change it?").to_string();
            things.push(wide(ring(v, true, dialog(t!("File name extension"), text, t!("Yes"), t!("No"), false))));
        }
        let note = if warn { t!("Renaming holiday.jpg to holiday.txt asks first") } else { t!("Renaming holiday.jpg to holiday.txt happens at once") };
        return column(v, things, note);
    }
    let permanent = step(v, window, cx, 2200, 2) == 0 && super::animated(v);
    let ask = asks(v.s.confirm_delete, permanent);
    let rows: &[(&str, bool)] = if !ask { &[("trail.jpg", false), ("notes.md", false)] } else { &[("budget-2026.xlsx", true), ("trail.jpg", false), ("notes.md", false)] };
    let mut things = vec![wide(win(v, &[("Documents", true)], files(v, rows)))];
    if ask {
        let (head, what) = if permanent {
            (t!("Delete permanently?"), t!("will be deleted and can't be recovered."))
        } else {
            (t!("Move to the Trash?"), t!("will be moved to the Trash."))
        };
        things.push(wide(ring(v, true, dialog(head, format!("\"budget-2026.xlsx\" {what}"), t!("Delete"), t!("Cancel"), permanent))));
    } else {
        let text = if permanent { t!("Deleted for good") } else { t!("Moved to the Trash") };
        let notice = card(v).p_2().child(h_flex().gap_2().items_center().child(Icon::new(L::Trash).size(px(14.))).child(line(text).flex_1()).when(!permanent, |d| d.child(pill(v, t!("Undo"), false))));
        things.push(wide(ring(v, true, notice)));
    }
    column(v, things, if permanent { t!("Shift+Del: delete permanently") } else { t!("Del: delete") })
}

pub fn startup(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let s = v.s;
    if on(&v, "launch_in_new_window") || on(&v, "sessions_in_this_window") {
        let sessions = on(&v, "sessions_in_this_window");
        let new_window = if sessions { !s.sessions_in_this_window } else { s.launch_in_new_window };
        let came = step(v, window, cx, 1400, 2) == 1;
        let name = if sessions { "work" } else { "Downloads" };
        let mut tabs = vec![("holiday-photos", !came || new_window)];
        if came && !new_window {
            tabs.push((name, true));
        }
        let mut things = vec![wide(win(v, &tabs, files(v, &[("trail.jpg", false), ("notes.md", false)])))];
        if came && new_window {
            things.push(wide(div().pl_8().child(ring(v, true, win(v, &[(name, true)], files(v, &[("budget-2026.xlsx", false)]))))));
        }
        let note = match (sessions, new_window) {
            (false, true) => t!("Another program opens a folder: a new window"),
            (false, false) => t!("Another program opens a folder: a new tab here"),
            (true, true) => t!("A saved session is opened: in a window of its own"),
            (true, false) => t!("A saved session is opened: in this window"),
        };
        return column(v, things, note);
    }
    if on(&v, "new_tab_opens") || on(&v, "focus_new_tab") {
        let opened = if s.new_tab_opens == NewTabOpens::Home { t!("Home") } else { "holiday-photos" };
        let tabs = if on(&v, "focus_new_tab") { [("holiday-photos", !s.focus_new_tab), ("Downloads", s.focus_new_tab)] } else { [("holiday-photos", false), (opened, true)] };
        return column(v, vec![wide(ring(v, true, win(v, &tabs, files(v, &[("trail.jpg", false)]))))], t!("A new tab"));
    }
    let restored = s.startup == StartupPref::Continue;
    let pages: Vec<&str> = match s.startup {
        StartupPref::Continue => vec!["holiday-photos", "Downloads", "house-plans"],
        // (made-up names, as many as the pages chosen)
        StartupPref::Pages if !s.startup_pages.is_empty() => ["Documents", "Downloads", "Pictures", "Music"].into_iter().take(s.startup_pages.len()).collect(),
        _ => vec![],
    };
    let home = pages.is_empty();
    let tabs: Vec<(&str, bool)> = if home { vec![(t!("Home"), true)] } else { pages.iter().enumerate().map(|(i, n)| (*n, i == if restored { 1 } else { 0 })).collect() };
    let body: AnyElement = if home {
        h_flex().gap_2().p_2().children(["Documents", "Downloads", "Pictures"].map(|n| file_row(v, n, false, ""))).into_any_element()
    } else {
        files(v, &[("trail.jpg", false), ("notes.md", false), ("budget-2026.xlsx", false)]).into_any_element()
    };
    let note = match s.startup {
        StartupPref::Continue => t!("The next start: your tabs are back as you left them"),
        StartupPref::NewTab => t!("The next start: one tab on Home"),
        StartupPref::Pages if s.startup_pages.is_empty() => t!("No pages chosen yet: one tab on Home"),
        StartupPref::Pages => t!("The next start: the pages you chose"),
    };
    let hit = on(&v, "startup") || on(&v, "startup_pages") || on(&v, "restore_session");
    column(v, vec![wide(ring(v, hit, win(v, &tabs, body)))], note)
}

pub fn tray(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let background = s.run_in_background;
    // (the sign-in switch is the system's, not a setting of leaf's: both ways are shown)
    if title(&v).contains("sign in") {
        let desktop = |on: bool, name: &str| {
            card(v)
                .flex_1()
                .min_w_0()
                .bg(p.solid_window)
                .child(line(name.to_string()).p_2().text_color(p.text_secondary))
                .child(div().h(px(70.)))
                .child(h_flex().h(px(26.)).px_2().justify_end().gap_2().items_center().bg(p.card_bg).when(on, |d| d.child(Icon::new(L::Leaf).size(px(13.)).text_color(p.accent))).child("08:00"))
        };
        let both = h_flex().w_full().gap_2().child(desktop(false, t!("Off, after sign-in"))).child(desktop(true, t!("On, after sign-in")));
        return column(v, vec![wide(ring(v, true, both))], t!("With it on, leaf starts when you sign in"));
    }
    let notify = on(&v, "notify_long_ops");
    let at = step(v, window, cx, 1300, 3);
    // the window is closed in the loop; a long copy finishes while another program is in front
    let closed = !notify && at >= 1;
    let done = notify && at >= 1;
    let body: AnyElement = if notify {
        v_flex().p_2().gap_1().child(line(t!("Another program is in front"))).into_any_element()
    } else {
        files(v, &[("trail.jpg", false), ("notes.md", false)]).into_any_element()
    };
    let top = div().flex_1().min_h_0().w_full().p_4().when(!closed, |d| d.child(div().max_w(px(360.)).child(win(v, &[("holiday-photos", true)], body))));
    let toast = (done && s.notify_long_ops).then(|| {
        let note = card(v).p_2().w(px(220.)).child(h_flex().gap_2().items_center().child(Icon::new(L::Leaf).size(px(14.)).text_color(p.accent)).child(line("leaf"))).child(line(t!("Copy finished"))).child(line("holiday-photos").text_color(p.text_secondary));
        div().absolute().right_2().bottom(px(34.)).child(ring(v, true, note))
    });
    let icon = div().w(px(20.)).h(px(18.)).flex().items_center().justify_center().when(background, |d| d.child(Icon::new(L::Leaf).size(px(13.)).text_color(p.accent)));
    let bar = h_flex()
        .h(px(30.))
        .flex_shrink_0()
        .px_2()
        .gap_2()
        .items_center()
        .bg(p.card_bg)
        .border_t_1()
        .border_color(p.border)
        .child(Icon::new(L::LayoutGrid).size(px(14.)))
        .child(div().w(px(18.)).h(px(20.)).when(!closed, |d| d.border_b_2().border_color(p.accent).child(Icon::new(L::Folder).size(px(14.)))))
        .child(div().flex_1())
        .child(ring(v, on(&v, "run_in_background"), icon))
        .child("10:05");
    let note = if notify {
        if s.notify_long_ops { t!("A long copy ends while leaf is not in front: a notification") } else { t!("A long copy ends: no notification") }
    } else if background {
        t!("The window is closed, leaf waits in the tray")
    } else {
        t!("The window is closed and leaf ends")
    };
    desk(v).child(v_flex().size_full().child(top).child(div().py_1().child(caption(v, note))).child(bar)).children(toast).into_any_element()
}

pub fn default_manager(v: View<'_>) -> AnyElement {
    let p = v.p;
    // (the process's own flag, the one the switch of Settings shows)
    let now = crate::DEFAULT_FM.load(std::sync::atomic::Ordering::Relaxed);
    let archives = title(&v).contains("archives with leaf");
    let thing = if archives { "photos.zip" } else { "holiday-photos" };
    let side = |leaf: bool| {
        let program = if leaf { "leaf" } else { t!("The system's file manager") };
        let opened = card(v)
            .w_full()
            .child(h_flex().h(px(24.)).px_2().gap_2().items_center().bg(p.titlebar_bg).child(Icon::new(if leaf { L::Leaf } else { L::AppWindow }).size(px(13.)).when(leaf, |i| i.text_color(p.accent))).child(line(program)))
            .child(div().p_1().child(files(v, &[("trail.jpg", true), ("notes.md", false)])));
        let state = if leaf { t!("On") } else { t!("Off") };
        v_flex()
            .flex_1()
            .min_w_0()
            .p_2()
            .gap_2()
            .rounded(px(p.radius))
            .border_1()
            .border_color(if leaf == now { p.accent } else { p.border })
            .child(line(if leaf == now { format!("{state} · {}", t!("now")) } else { state.to_string() }).font_weight(FontWeight::SEMIBOLD))
            .child(file_row(v, thing, true, ""))
            .child(line(t!("Show in folder, in a browser")).text_color(p.text_secondary))
            .child(opened)
    };
    let both = h_flex().w_full().max_w(px(620.)).gap_2().items_start().child(side(false)).child(side(true));
    column(v, vec![ring(v, v.focus.is_some(), both).w_full().max_w(px(626.)).into_any_element()], t!("Where folders from other programs open"))
}

fn bar(v: View<'_>, frac: f32) -> Div {
    div().h(px(6.)).w_full().rounded_full().bg(v.p.pressed).child(div().h_full().rounded_full().bg(v.p.accent).w(relative(frac)))
}

fn panel(v: View<'_>, icon: L, head: &str, body: Div) -> Div {
    card(v).p_3().gap_2().child(h_flex().gap_2().items_center().child(Icon::new(icon).size(px(15.)).text_color(v.p.accent)).child(line(head.to_string()).text_sm().font_weight(FontWeight::SEMIBOLD))).child(body)
}

pub fn storage(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let one = |element: Div, note: &str| column(v, vec![wide(ring(v, true, element))], note.to_string());

    if on(&v, "thumb_cache_mb") {
        let mb = rf_core::thumbcache::limit_mb(s.thumb_cache_mb);
        let frac = (f32::from(u16::try_from(mb).unwrap_or(u16::MAX)) / 512.).clamp(0.04, 1.0);
        let tiles = h_flex().flex_wrap().gap_1().children((0..(mb / 8).clamp(4, 48)).map(|i| div().size(px(26.)).rounded(px(3.)).bg(p.kinds[1].opacity(0.3 + 0.1 * (i % 5) as f32))));
        let body = v_flex().gap_2().child(bar(v, frac)).child(format!("{} {}", t!("Up to"), size(v, u64::from(mb) * MB))).child(tiles);
        return one(panel(v, L::Image, t!("Thumbnails kept in memory"), body), t!("A larger limit keeps more pictures ready, and uses more memory"));
    }
    if on(&v, "count_usage") {
        let body = if s.count_usage {
            h_flex().gap_6().children([("1 284", t!("files copied")), ("312", t!("folders opened")), ("57", t!("searches"))].map(|(n, what)| {
                v_flex().child(div().text_lg().child(n)).child(div().text_color(p.text_secondary).child(what))
            }))
        } else {
            div().text_color(p.text_tertiary).child(t!("Nothing is counted"))
        };
        return one(panel(v, L::ChartPie, t!("Your numbers"), body), t!("The numbers stay on this PC"));
    }
    if on(&v, "record_transfers") {
        let body = if s.record_transfers {
            files(v, &[("holiday-photos", false), ("budget-2026.xlsx", false), ("trail.jpg", false)])
        } else {
            div().text_color(p.text_tertiary).child(t!("No history is kept"))
        };
        return one(panel(v, L::Activity, t!("Finished transfers"), body), t!("Paths and numbers, on this PC only"));
    }
    if on(&v, "name_index") || on(&v, "search_index") || on(&v, "index_excluded") {
        let names = !on(&v, "search_index");
        let fast = if names { s.name_index } else { s.search_index };
        let at = step(v, window, cx, 450, 6);
        let found = fast || at >= 4;
        let status = if fast {
            format!("3 {} · 8 ms", t!("results"))
        } else if found {
            format!("3 {} · 4.2 s", t!("results"))
        } else {
            t!("Reading folder after folder…").to_string()
        };
        let mut body = v_flex()
            .gap_1()
            .child(h_flex().h(px(28.)).px_2().gap_2().items_center().rounded(px(p.control_radius)).bg(p.field_bg).border_1().border_color(p.field_border).child(Icon::new(L::Search).size(px(13.))).child(if names { "trail" } else { "ridge" }))
            .child(line(status).text_color(p.text_secondary));
        if !fast {
            body = body.child(bar(v, (at.min(4) as f32) / 4.));
        }
        if found {
            body = body.child(files(v, &[("trail.jpg", false), ("trail-map.pdf", false), (if names { "trail-notes.md" } else { "notes.md" }, false)]));
        }
        if on(&v, "index_excluded") {
            body = body.child(line(format!("{} {}", t!("Folders left out of the index:"), s.index_excluded.len())).text_color(p.text_tertiary));
        }
        let note = if names { t!("Names in subfolders: from the index at once, else by walking the disk") } else { t!("Words inside files: from the system's search index where the folder is in it") };
        return one(panel(v, L::Search, t!("Search in subfolders"), body), note);
    }
    if on(&v, "browse_archives") || on(&v, "archives_open_in") || on(&v, "open_after_extract") {
        let opened = step(v, window, cx, 1400, 2) == 1;
        let extract = on(&v, "open_after_extract");
        let inside = files(v, &[("trail.jpg", false), ("notes.md", false)]);
        let mut tabs = vec![("Downloads", true)];
        let mut body = files(v, &[("photos.zip", true), ("budget-2026.xlsx", false)]);
        let mut other = None;
        let note = if extract {
            if opened {
                body = files(v, &[("photos", false), ("photos.zip", true), ("budget-2026.xlsx", false)]);
                if s.open_after_extract {
                    tabs = vec![("Downloads", false), ("photos", true)];
                    body = files(v, &[("trail.jpg", false), ("notes.md", false)]);
                }
            }
            if s.open_after_extract { t!("After extracting, the new folder opens in a tab") } else { t!("After extracting, you stay where you are") }
        } else if !s.browse_archives {
            if opened {
                other = Some(win(v, &[(t!("Archive program"), true)], inside));
            }
            t!("A double-click hands the archive to its program")
        } else {
            if opened {
                match s.archives_open_in {
                    ArchiveOpen::Here => {
                        tabs = vec![("photos.zip", true)];
                        body = inside;
                    }
                    ArchiveOpen::NewTab => {
                        tabs = vec![("Downloads", false), ("photos.zip", true)];
                        body = inside;
                    }
                    ArchiveOpen::NewWindow => other = Some(win(v, &[("photos.zip", true)], inside)),
                }
            }
            t!("A double-click opens the archive like a folder")
        };
        let mut things = vec![wide(ring(v, true, win(v, &tabs, body)))];
        things.extend(other.map(|o| wide(div().pl_8().child(o))));
        return column(v, things, note);
    }
    if on(&v, "renderer") {
        let chip = |name: &str, lit: bool| pill(v, name.to_string(), lit);
        let busy = step(v, window, cx, 1600, 2) == 0 && super::animated(v);
        let gpu = match s.renderer {
            RendererPref::Gpu => true,
            RendererPref::Cpu => false,
            RendererPref::Auto => !busy,
        };
        let body = v_flex()
            .gap_2()
            .child(h_flex().gap_2().child(chip("GPU", gpu)).child(chip("CPU", !gpu)))
            .child(line(if busy { t!("A game is using the graphics card") } else { t!("The graphics card is free") }).text_color(p.text_secondary));
        return one(panel(v, L::Activity, t!("Who draws the window"), body), if s.renderer == RendererPref::Auto { t!("Automatic moves to the CPU while the GPU is busy") } else { t!("Always the one chosen") });
    }
    if on(&v, "update_check") || on(&v, "update_feed") {
        let body = v_flex().gap_1().child(line(if s.update_check { t!("Asks your release feed for a newer version") } else { t!("No server is contacted for updates") }));
        return one(panel(v, if s.update_check { L::RefreshCw } else { L::CircleSlash }, t!("Updates"), body), t!("Off by default"));
    }
    if on(&v, "speed_hud") || on(&v, "show_perf_info") {
        let shown = if on(&v, "speed_hud") { s.speed_hud } else { s.show_perf_info };
        let readout = "12 ms · 6 ms · 84 MB";
        let hud = on(&v, "speed_hud");
        let body = v_flex()
            .gap_1()
            .child(files(v, &[("holiday-photos", false), ("trail.jpg", false)]))
            .child(h_flex().h(px(22.)).px_2().gap_2().items_center().bg(p.status_bg).border_t_1().border_color(p.border).child(line(format!("2 {}", t!("items"))).flex_1()).when(shown && !hud, |d| d.child(readout)))
            .when(shown && hud, |d| d.child(h_flex().justify_end().child(card(v).px_2().py_0p5().child(readout))));
        return one(panel(v, L::Gauge, t!("Speed readout"), body), if shown { t!("Folder time, frame time and memory are shown") } else { t!("No readout") });
    }
    // nothing pointed at: what leaf keeps, at a glance
    let state = |b: bool| if b { t!("On") } else { t!("Off") };
    let rows = [
        (L::Image, t!("Thumbnails in memory"), size(v, u64::from(rf_core::thumbcache::limit_mb(s.thumb_cache_mb)) * MB)),
        (L::Search, t!("Fast search index"), state(s.name_index).to_string()),
        (L::ChartPie, t!("Your numbers"), state(s.count_usage).to_string()),
        (L::Activity, t!("Transfer history"), state(s.record_transfers).to_string()),
        (L::FileArchive, t!("Archives as folders"), state(s.browse_archives).to_string()),
        (L::RefreshCw, t!("Update check"), state(s.update_check).to_string()),
    ];
    let body = v_flex().gap_1().children(rows.map(|(icon, name, value)| {
        h_flex().gap_2().items_center().child(Icon::new(icon).size(px(14.)).text_color(p.text_secondary)).child(line(name).flex_1()).child(div().text_color(p.text_secondary).child(value))
    }));
    column(v, vec![wide(panel(v, L::HardDrive, t!("What leaf keeps"), body))], "")
}

#[cfg(test)]
mod tests {
    use super::{DeletePref, asks};

    #[test]
    fn delete_asks_as_the_setting_says() {
        assert!(asks(DeletePref::Always, false));
        assert!(!asks(DeletePref::PermanentOnly, false) && asks(DeletePref::PermanentOnly, true));
        assert!(!asks(DeletePref::Never, true));
    }
}
