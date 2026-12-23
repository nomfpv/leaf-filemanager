//! The frame of the small window: the tab strip, the address row, the command bar, the sidebar and the status line, drawn the way
//! the real ones are (`workspace.rs`), a little tighter.

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::model::{self, Dir, Item};
use super::{Draw, edit, ring};
use crate::settings::Settings;
use crate::setup::plan::Spot;
use crate::t;
use crate::theme::{self, Palette};

/// A small square button with one icon.
fn button(p: &Palette, icon: L, size: f32, color: Hsla) -> Div {
    div().size(px(size + 10.)).flex_shrink_0().flex().items_center().justify_center().rounded(px(p.control_radius)).text_color(color).child(Icon::new(icon).size(px(size)))
}

/// The tab strip. `newtab_at`: where the "+" button stands (its centre, in the strip), for the drawn pointer.
pub fn titlebar(d: &Draw, w: f32, h: f32) -> (AnyElement, f32) {
    let (p, s, k) = (&d.p, d.s, d.k);
    let pill = p.tab_shape == "pill";
    let lead = if pill { 40. } else { 30. } * k;
    let buttons = 3. * 28. * k;
    let prefs = if w > 520. { 2. * 26. * k } else { 0. };
    let plus = 26. * k;
    let strip = (w - lead - 28. * k - plus - prefs - buttons - 12.).max(80.);
    let n = d.shot.tabs.len().max(1) as f32;
    let tab_max = (p.tab_w * k * 0.9).max(70.);
    let even = ((strip - 4.) / n - 4.).clamp(64. * k, tab_max);
    let fs = d.fs(p.fs);
    let mut used = lead + 28. * k;
    let mut tabs: Vec<AnyElement> = Vec::new();
    for (i, dir) in d.shot.tabs.iter().copied().enumerate() {
        let active = i == d.shot.active;
        let terminal = s.tab_terminal_button && dir != Dir::Home;
        let chrome = (12. + 14. + 8. + 8. + 20. + 6.) * k + if terminal { 26. * k } else { 0. };
        let room = if s.tabs_fit_names { tab_max } else { even };
        let title: String = if s.tab_full_path && dir != Dir::Home {
            crate::full_path::elide_middle(&dir.path_text(), (((room - chrome) / (fs * 0.55)).max(6.)) as usize)
        } else {
            dir.title().to_string()
        };
        let tw = if s.tabs_fit_names { (title.chars().count() as f32 * fs * 0.55 + chrome).clamp(64. * k, tab_max) } else { even };
        // (many tabs: they share what is left, as the strip scrolls in the real window)
        let tw = tw.min(((strip - 4.) / n - 4.).max(56.));
        used += tw + 4.;
        // the real button shows under the pointer; while the switch is pointed at it shows on the tab in front
        let show_terminal = terminal && active && d.points_at("tab_terminal_button");
        let live = d.live;
        let el = h_flex()
            .id(("st-tab", i))
            .group("st-tab")
            .flex_shrink_0()
            .h(px(p.tab_h * k * 0.95))
            .w(px(tw))
            .pl(px(10. * k))
            .pr(px(3. * k))
            .gap(px(7. * k))
            .items_center()
            .overflow_hidden()
            .text_size(px(fs))
            .map(|el| match p.tab_shape {
                "pill" => el.rounded(px(p.control_radius)).when(active, |el| el.shadow(p.lifted_shadows())),
                "card" => el.when(active, |el| el.border_1().border_b_0().border_color(p.sheet_border)),
                _ => el.rounded_t(px(p.control_radius + 2.)),
            })
            .when(active && p.tab_marker > 0., |el| el.relative().child(div().absolute().top_0().left(px(10.)).right(px(10.)).h(px(p.tab_marker)).rounded_b(px(2.)).bg(p.accent)))
            .when(active, |el| el.bg(p.tab_active))
            .when(!active, |el| el.text_color(p.text_secondary))
            .when(live && !active, |el| el.hover(|s| s.bg(p.hover)))
            .when(!(p.numbered_tabs && i < 9), |el| {
                let icon = if dir == Dir::Home { L::House } else { L::Folder };
                el.child(Icon::new(icon).size(px(14. * k)).flex_shrink_0().text_color(if active { p.accent } else { p.text_secondary }))
            })
            .when(p.numbered_tabs && i < 9, |el| {
                el.child(
                    div()
                        .size(px(15. * k))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(if active { p.accent } else { p.border_strong })
                        .when(active, |el| el.bg(p.accent).text_color(p.accent_text))
                        .text_size(px(9. * k))
                        .child(format!("{}", i + 1)),
                )
            })
            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(title))
            .when(terminal, |el| {
                el.child(
                    button(p, L::SquareTerminal, 11. * k, p.text_secondary)
                        .size(px(18. * k))
                        .when(!show_terminal, |el| el.invisible())
                        .when(live, |el| el.group_hover("st-tab", |s| s.visible())),
                )
            })
            .child(
                button(p, L::X, 11. * k, p.text_secondary)
                    .id(("st-close", i))
                    .size(px(18. * k))
                    .when(live, |el| {
                        el.hover(|s| s.bg(p.pressed)).on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            edit(window, cx, move |l| l.close_tab(i))
                        })
                    }),
            )
            .when(live, |el| el.on_click(move |_, window, cx| edit(window, cx, |l| l.active = i)));
        tabs.push(el.into_any_element());
    }
    let newtab_at = used + plus / 2.;
    let opens = s.new_tab_opens;
    let live = d.live;
    let row = h_flex()
        .relative()
        .w_full()
        .h(px(h))
        .flex_shrink_0()
        .bg(p.titlebar_bg)
        .overflow_hidden()
        .child(div().w(px(lead)).flex_shrink_0().flex().justify_center().child(Icon::new(L::Leaf).size(px(15. * k)).text_color(p.accent)))
        .child(div().w(px(28. * k)).flex_shrink_0().flex().justify_center().child(button(p, L::House, 14. * k, p.text_secondary)))
        .child(h_flex().h_full().min_w_0().gap(px(4.)).when(pill, |el| el.items_center()).when(!pill, |el| el.items_end()).children(tabs))
        .child(
            button(p, L::Plus, 13. * k, p.text_secondary)
                .id("st-newtab")
                .size(px(22. * k))
                .ml(px(4.))
                .when(live, |el| {
                    el.hover(|s| s.bg(p.hover)).on_click(move |_, window, cx| {
                        edit(window, cx, move |l| {
                            let here = l.tabs.get(l.active).copied().unwrap_or_default();
                            l.tabs.push(if opens == crate::settings::NewTabOpens::Home { Dir::Home } else { here });
                            l.tabs.truncate(5);
                            l.active = l.tabs.len() - 1;
                            l.selected = Some(Vec::new());
                        })
                    })
                }),
        )
        .child(div().flex_1().min_w(px(4.)))
        .when(prefs > 0., |el| el.child(button(p, L::Palette, 13. * k, p.text_secondary)).child(button(p, L::Settings, 13. * k, p.text_secondary)))
        .children([L::Minus, L::Square, L::X].map(|i| div().w(px(28. * k)).flex_shrink_0().flex().justify_center().text_color(p.text_secondary).child(Icon::new(i).size(px(11. * k)))))
        .children(d.spot_is(Spot::TitleBar).then(|| ring(p)))
        .children(d.spot_is(Spot::Tabs).then(|| ring(p).left(px(lead + 28. * k - 2.)).right(px(w - used - plus - 6.))));
    (row.into_any_element(), newtab_at)
}

/// The address row. Returns where the "up" button stands (its centre, in the row).
pub fn address(d: &Draw, w: f32, h: f32) -> (AnyElement, f32) {
    let (p, s, k) = (&d.p, d.s, d.k);
    let dir = d.shot.dir();
    let live = d.live;
    let prev = s.select_previous_on_up;
    let nav = 24. * k;
    let go_up = move |l: &mut super::Live| {
        let here = l.tabs.get(l.active).copied().unwrap_or_default();
        if let Some(parent) = here.parent() {
            l.go(parent);
            l.selected = Some(if prev { vec![here.title().to_string()] } else { Vec::new() });
        }
    };
    let arrows = h_flex()
        .flex_shrink_0()
        .children([L::ArrowLeft, L::ArrowRight].map(|i| button(p, i, 13. * k, p.text_disabled).size(px(nav))))
        .child(
            button(p, L::ArrowUp, 13. * k, if dir.parent().is_some() { p.text_secondary } else { p.text_disabled })
                .id("st-up")
                .size(px(nav))
                .when(live, |el| el.hover(|s| s.bg(p.hover)).on_click(move |_, window, cx| edit(window, cx, go_up))),
        )
        .child(button(p, L::RotateCw, 12. * k, p.text_secondary).size(px(nav)));
    let fs = d.fs(p.fs - 0.5);
    let field = if s.address_full_path {
        div().flex_1().min_w_0().px_1().whitespace_nowrap().overflow_hidden().text_ellipsis().child(dir.path_text()).into_any_element()
    } else {
        let mut parts: Vec<&str> = dir.crumbs();
        // too long: the parts after the drive go behind "…"
        let room = w - 4. * nav - 30.;
        let width = |v: &[&str]| v.iter().map(|l| l.chars().count() as f32 * fs * 0.56 + 18.).sum::<f32>();
        let mut cut = false;
        while parts.len() > 2 && width(&parts) > room {
            parts.remove(1);
            cut = true;
        }
        let n = parts.len();
        let drive = dir != Dir::Home && cfg!(windows);
        let mut row = h_flex().flex_1().min_w_0().overflow_hidden().items_center();
        for (at, label) in parts.into_iter().enumerate() {
            if at > 0 {
                row = row.child(div().flex_shrink_0().child(Icon::new(L::ChevronRight).size(px(10. * k)).text_color(p.text_tertiary)));
                if at == 1 && cut {
                    row = row.child(div().px_1().text_color(p.text_secondary).child("\u{2026}")).child(Icon::new(L::ChevronRight).size(px(10. * k)).text_color(p.text_tertiary));
                }
            }
            let last = at + 1 == n;
            row = row.child(
                h_flex()
                    .flex_shrink_0()
                    .gap(px(5.))
                    .px(px(4.))
                    .whitespace_nowrap()
                    .when(at == 0 && drive, |el| el.child(Icon::new(L::HardDrive).size(px(13. * k)).text_color(p.text_secondary)))
                    .when(last, |el| el.font_weight(FontWeight::SEMIBOLD))
                    .when(!last, |el| el.text_color(p.text_secondary))
                    .child(label.to_string()),
            );
        }
        row.into_any_element()
    };
    let up_at = 8. + nav * 2.5;
    let row = h_flex()
        .relative()
        .w_full()
        .h(px(h))
        .px(px(8.))
        .gap(px(8.))
        .child(arrows)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .h(px((h - 8.).max(18.)))
                .px(px(6.))
                .overflow_hidden()
                .rounded(px(p.control_radius + 2.))
                .bg(p.field_bg)
                .border_1()
                .border_color(p.field_border)
                .text_size(px(fs))
                .when(p.mono_chrome && !p.font_mono.is_empty(), |el| el.font_family(p.font_mono))
                .child(field),
        )
        .children(d.spot_is(Spot::AddressBar).then(|| ring(p)));
    (row.into_any_element(), up_at)
}

/// The command bar: the buttons `toolbar_hidden` and `toolbar_extra` leave.
pub fn commands(d: &Draw, w: f32, h: f32) -> AnyElement {
    let (p, s, k) = (&d.p, d.s, d.k);
    let on = |key: &str| !s.toolbar_hidden.iter().any(|h| h == key);
    let extra = |key: &str| s.toolbar_extra.iter().any(|h| h == key);
    let has_sel = !d.shot.selected.is_empty();
    // (key, off unless asked for, icon, name, needs a selection)
    let all: [(&str, bool, L, &str, bool); 16] = [
        ("new", false, L::FolderPlus, t!("New folder"), false),
        ("newfolder", true, L::FolderPlus, "", false),
        ("copy", false, L::Copy, t!("Copy"), true),
        ("cut", false, L::Scissors, t!("Cut"), true),
        ("paste", false, L::ClipboardPaste, "", false),
        ("rename", false, L::TextCursorInput, t!("Rename"), true),
        ("delete", false, L::Trash, t!("Delete"), true),
        ("share", false, L::Share2, "", true),
        ("props", false, L::Wrench, "", false),
        ("terminal", true, L::SquareTerminal, "", false),
        ("hidden", true, L::Eye, "", false),
        ("refresh", true, L::RotateCw, "", false),
        ("filter", false, L::ListFilter, "", false),
        ("sort", false, L::ArrowDownUp, "", false),
        ("view", false, L::LayoutGrid, "", false),
        ("preview", false, L::LayoutPanelLeft, "", false),
    ];
    let shown: Vec<_> = all.into_iter().filter(|(key, optional, ..)| if *optional { extra(key) } else { on(key) }).collect();
    // names only where there is room for every button with them, as in a narrow real window
    let names = !d.points_at("toolbar_hidden") && !d.points_at("toolbar_extra") && w > 640.;
    let search = w > 430.;
    let room = w - if search { 120. * k } else { 0. } - 12.;
    let step = if names { 74. * k } else { (room / shown.len().max(1) as f32).min(28. * k) };
    let fs = d.fs(p.fs - 0.5);
    h_flex()
        .relative()
        .w_full()
        .h(px(h))
        .px(px(6.))
        .gap(px(1.))
        .items_center()
        .overflow_hidden()
        .text_size(px(fs))
        .children(shown.into_iter().map(|(key, _, icon, name, needs)| {
            let label = (names && !name.is_empty()).then_some(name);
            h_flex()
                .h(px(22. * k))
                .when(label.is_none(), |el| el.w(px(step.min(26. * k))).justify_center())
                .when(label.is_some(), |el| el.px(px(6.)))
                .gap(px(5.))
                .flex_shrink_0()
                .items_center()
                .whitespace_nowrap()
                .text_color(if !needs || has_sel { p.text_secondary } else { p.text_disabled })
                .child(Icon::new(icon).size(px((13. * k).min(step))))
                .children(label)
                .when(key == "view" || key == "sort", |el| if step > 22. { el.child(Icon::new(L::ChevronDown).size(px(8. * k)).text_color(p.text_tertiary)) } else { el })
        }))
        .child(div().flex_1())
        .when(search, |el| {
            el.child(
                h_flex()
                    .flex_shrink_0()
                    .w(px(114. * k))
                    .h(px(22. * k))
                    .px(px(6.))
                    .gap(px(5.))
                    .overflow_hidden()
                    .rounded(px(p.control_radius + 2.))
                    .bg(p.field_bg)
                    .border_1()
                    .border_color(p.field_border)
                    .text_color(p.text_tertiary)
                    .child(Icon::new(L::Search).size(px(12. * k)).flex_shrink_0())
                    .child(div().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().child(format!("{} {}", t!("Search in"), d.shot.dir().title()))),
            )
        })
        .children(d.spot_is(Spot::Toolbar).then(|| ring(p)))
        .into_any_element()
}

struct Side {
    icon: L,
    label: String,
    here: bool,
    indent: f32,
    /// A drive: the share of it that is used, and the words under the bar.
    used: Option<(f32, String)>,
    dot: Option<u32>,
    open: Option<bool>,
}

fn side(icon: L, label: impl Into<String>) -> Side {
    Side { icon, label: label.into(), here: false, indent: 0., used: None, dot: None, open: None }
}

/// The made-up drives: letter, label, size and free space.
const DRIVES: [(&str, &str, u64, u64); 3] = [("C", "System", 1_000_000_000_000, 214_000_000_000), ("D", "Games", 2_000_000_000_000, 1_120_000_000_000), ("E", "USB Drive", 64_000_000_000, 41_000_000_000)];

fn drive_rows(s: &Settings, words: bool) -> Vec<Side> {
    DRIVES
        .iter()
        .filter(|(l, ..)| !s.hidden_drives.iter().any(|h| h.eq_ignore_ascii_case(l)))
        .map(|(l, name, total, free)| {
            let text = if words { format!("{} {} {}", model::size_text(*free, s.decimal_sizes), t!("free of"), model::size_text(*total, s.decimal_sizes)) } else { String::new() };
            let mut r = side(if *l == "E" { L::Usb } else { L::HardDrive }, if cfg!(windows) { format!("{name} ({l}:)") } else { name.to_string() });
            r.used = Some((1.0 - *free as f32 / *total as f32, text));
            r
        })
        .collect()
}

/// The sections of the sidebar: (heading, rows).
fn sections(d: &Draw, w: f32) -> Vec<(&'static str, Vec<Side>)> {
    let s = d.s;
    let dir = d.shot.dir();
    let shown = |key: &str| !s.sidebar_hidden.iter().any(|h| h == key);
    let mut places = vec![side(L::House, t!("Home"))];
    places[0].here = dir == Dir::Home;
    if !d.sc.sidebar_first {
        places.extend([side(L::FileText, t!("Documents")), side(L::FileImage, t!("Pictures")), side(L::Download, t!("Downloads"))]);
        places[1].here = !s.sidebar_tree && dir != Dir::Home;
    }
    places.push(side(L::Trash, t!("Trash")));
    let mut out = vec![(t!("Places"), places)];
    if s.sidebar_tree || d.sc.tree {
        // followed: the branch to the open folder is open and the folder is marked
        let follow = s.sidebar_tree_follow && dir != Dir::Home;
        let node = |label: &str, indent: f32, open: bool, here: bool| {
            let mut r = side(if indent == 0. && label.ends_with(':') { L::HardDrive } else { L::Folder }, label);
            (r.indent, r.open, r.here) = (indent, Some(open), here);
            r
        };
        let mut rows = vec![node("user", 0., follow, false)];
        if follow {
            rows.push(node("Documents", 1., true, false));
            rows.push(node("trip", 2., true, dir == Dir::Trip));
            for child in [Dir::Photos, Dir::Notes, Dir::Receipts] {
                rows.push(node(child.title(), 3., false, dir == child));
            }
        }
        for (l, ..) in DRIVES.iter().filter(|(l, ..)| !s.hidden_drives.iter().any(|h| h.eq_ignore_ascii_case(l))) {
            rows.push(node(&format!("{l}:"), 0., false, false));
        }
        out.push((t!("Folders"), rows));
    } else if shown("drives") {
        out.push((t!("Drives"), drive_rows(s, w >= 150. && !d.sc.sidebar_first)));
    }
    if shown("cloud") {
        out.push((t!("Cloud and Linux"), vec![side(L::Cloud, "Cloud Drive")]));
    }
    if s.show_libraries {
        out.push((t!("Libraries"), vec![side(L::Library, t!("Documents")), side(L::Library, t!("Pictures"))]));
    }
    if shown("network") {
        out.push((t!("Network"), vec![side(L::Network, "nas.example.com")]));
    }
    if shown("hosts") {
        out.push((t!("Hosts"), vec![side(L::Server, "files.example.com")]));
    }
    if shown("tags") {
        let mut tags = vec![side(L::Tag, "Travel"), side(L::Tag, "Work")];
        (tags[0].dot, tags[1].dot) = (Some(0x2e9be0), Some(0xf0a030));
        out.push((t!("Tags"), tags));
    }
    out.retain(|(_, rows)| !rows.is_empty());
    out
}

pub fn sidebar(d: &Draw, w: f32, h: f32) -> AnyElement {
    let (p, k) = (&d.p, d.k);
    let all = sections(d, w);
    let rows: usize = all.iter().map(|(_, r)| r.len()).sum();
    // rows shrink so that every section fits, as far as their text allows
    let fs = d.fs(p.fs - 0.5);
    let want = p.sidebar_row * k * 0.9;
    let fit = ((h - 8. - all.len() as f32 * 18. * k) / rows.max(1) as f32).max(fs + 3.);
    let row_h = want.min(fit).max(fs + 3.);
    let mut col = v_flex().w_full().h_full().px(px(5.)).py(px(3.)).overflow_hidden().text_size(px(fs));
    for (i, (head, rows)) in all.into_iter().enumerate() {
        col = col.child(
            h_flex()
                .h(px(if i == 0 { 16. } else { 19. } * k))
                .flex_shrink_0()
                .items_end()
                .px(px(5.))
                .gap_2()
                .text_size(px(d.fs(p.fs_xs - 1.)))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_tertiary)
                .whitespace_nowrap()
                .child(head)
                .when(p.section_rule, |el| el.child(div().flex_1().h(px(1.)).mb(px(5.)).bg(p.border))),
        );
        for r in rows {
            let here = r.here;
            let icon = match r.dot {
                Some(c) => div().size(px(13. * k)).flex_shrink_0().flex().items_center().justify_center().child(div().size(px(7. * k)).rounded_full().bg(crate::tags::color(c))).into_any_element(),
                None => Icon::new(r.icon).size(px(13. * k)).flex_shrink_0().text_color(if here { p.accent } else { p.text_tertiary }).into_any_element(),
            };
            let tall = r.used.as_ref().is_some_and(|(_, words)| !words.is_empty());
            let label = v_flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(div().whitespace_nowrap().overflow_hidden().text_ellipsis().child(r.label))
                .children(r.used.map(|(frac, words)| {
                    v_flex()
                        .w_full()
                        .child(div().mt(px(2.)).h(px(2.)).w_full().rounded_full().bg(p.pressed).child(div().h_full().rounded_full().bg(if frac > 0.9 { p.danger } else { p.accent }).w(relative(frac))))
                        .when(!words.is_empty(), |el| el.child(div().text_size(px(d.fs(p.fs_xs - 1.))).text_color(p.text_tertiary).whitespace_nowrap().overflow_hidden().text_ellipsis().child(words)))
                }));
            col = col.child(
                h_flex()
                    .relative()
                    .flex_shrink_0()
                    .h(px(if tall { row_h + fs + 2. } else { row_h }))
                    .pl(px(5. + r.indent * 9. * k))
                    .pr(px(4.))
                    .gap(px(6. * k))
                    .items_center()
                    .rounded(px(p.control_radius))
                    .text_color(if here { p.place_text } else { p.text_secondary })
                    .when(here, |el| el.bg(p.place).child(theme::selection_pill_joined(p, true, true)))
                    .when(here && p.place_border.a > 0., |el| el.border_1().border_color(p.place_border))
                    .children(r.open.map(|o| Icon::new(if o { L::ChevronDown } else { L::ChevronRight }).size(px(9. * k)).flex_shrink_0().text_color(p.text_tertiary)))
                    .child(icon)
                    .child(label),
            );
        }
    }
    col.relative().children(d.spot_is(Spot::Sidebar).then(|| ring(p))).into_any_element()
}

/// The status line.
pub fn status(d: &Draw, w: f32, h: f32, items: &[Item], ignored: usize) -> AnyElement {
    let (p, s, k) = (d.p.for_status(), d.s, d.k);
    let chosen: Vec<&Item> = items.iter().filter(|i| d.shot.is_selected(i.name())).collect();
    let dot = || div().size(px(3.)).rounded_full().bg(p.text_tertiary).flex_shrink_0();
    let mut left = h_flex().min_w_0().flex_shrink(1.).overflow_hidden().gap(px(7.)).items_center().whitespace_nowrap();
    if d.shot.dir() != Dir::Home {
        if chosen.is_empty() {
            left = left.child(crate::i18n::items(items.len()));
        } else {
            left = left.child(format!("{} {} {} {}", chosen.len(), t!("of"), items.len(), t!("selected")));
            let bytes: u64 = chosen.iter().map(|i| i.entry.size).sum();
            if bytes > 0 {
                left = left.child(dot()).child(model::size_text(bytes, s.decimal_sizes));
                if s.selection_details {
                    if chosen.iter().any(|i| matches!(&*i.entry.ext, "md" | "txt")) {
                        left = left.child(dot()).child(format!("96 {}", t!("lines")));
                    }
                    if chosen.iter().any(|i| matches!(&*i.entry.ext, "jpg" | "png")) {
                        left = left.child(dot()).child("12.2 MP");
                    }
                }
                if s.show_token_estimate {
                    left = left.child(dot()).child(leaf_dev::context::tokens_phrase(leaf_dev::context::estimate_tokens(bytes)));
                }
            }
        }
        if ignored > 0 {
            left = left.child(dot()).child(format!("{ignored} {}", t!("ignored items hidden")));
        }
        left = left.child(dot()).child(div().text_color(p.text_tertiary).child(format!("{} {} {}", model::size_text(214_000_000_000, s.decimal_sizes), t!("free on"), if cfg!(windows) { "C:" } else { "/" })));
    }
    h_flex()
        .relative()
        .w_full()
        .h(px(h))
        .pl(px(10.))
        .pr(px(8.))
        .gap_2()
        .items_center()
        .overflow_hidden()
        .text_size(px(d.fs(p.fs_small - 0.5)))
        .text_color(p.text_secondary)
        .when(p.mono_chrome && !p.font_mono.is_empty(), |el| el.font_family(p.font_mono))
        .child(left)
        .child(div().flex_1())
        .when(s.show_perf_info && w > 260., |el| {
            el.child(div().flex_shrink_0().child("12 ms")).child(
                h_flex().flex_shrink_0().px(px(6.)).gap(px(4.)).rounded_full().bg(p.hover).child(Icon::new(L::Gauge).size(px(11. * k)).text_color(p.accent)).child("GPU"),
            )
        })
        .children(d.spot_is(Spot::StatusBar).then(|| ring(&p)))
        .into_any_element()
}
