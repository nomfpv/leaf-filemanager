//! Home: the widgets of the user's layout in their order and their share of the grid, with made-up content.

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{View, date, desk, file_icon, line, on, ring, size};
use crate::home::{self, Size};
use crate::modules;
use crate::t;

/// A preview is a small window: four columns, as a wide Home has.
const COLS: u16 = 4;
/// The height of one row of the grid here.
const ROW: f32 = 74.;
const GB: u64 = 1 << 30;

pub fn render(v: View<'_>) -> AnyElement {
    let p = v.p;
    let ruled = p.section_rule;
    let gap = if ruled { 0. } else { 8. };
    let radius = if ruled { 0. } else if p.gap > 0. { p.radius } else { p.tile_radius.max(4.) };
    let mut grid = div().grid().grid_cols(COLS).gap(px(gap)).w_full();
    let mut shown = 0;
    for (i, z) in home::layout(v.s) {
        let w = home::widget(i);
        if modules::of_widget(w.id).is_some_and(|m| !modules::enabled_in(v.s, m)) {
            continue;
        }
        shown += 1;
        let rows = z.rows(w.rows);
        let height = f32::from(rows) * ROW + f32::from(rows - 1) * gap;
        let head = h_flex()
            .gap_1()
            .items_center()
            .flex_shrink_0()
            .child(Icon::new(w.icon).size(px(12.)).text_color(p.text_tertiary))
            .child(line(crate::i18n::t(w.title)).flex_1().font_weight(FontWeight::SEMIBOLD));
        let tile = v_flex()
            .col_span(z.span(COLS))
            .row_span(rows)
            .h(px(height))
            .min_w_0()
            .overflow_hidden()
            .p(px(8.))
            .gap_1()
            .child(head)
            .child(div().flex_1().min_h_0().overflow_hidden().child(body(v, w.id, z)));
        let tile = if ruled {
            tile.border_1().border_color(p.border).bg(p.content_bg)
        } else if p.gap > 0. {
            tile.rounded(px(radius)).bg(p.tile_bg).shadow(p.sheet_shadows())
        } else {
            tile.rounded(px(radius)).border_1().border_color(p.border)
        };
        grid = grid.child(tile);
    }
    let hit = on(&v, "home_layout") || on(&v, "home_hidden");
    desk(v)
        .bg(p.content_bg)
        .p_2()
        .child(
            ring(v, hit, v_flex().size_full().overflow_hidden().child(grid).when(shown == 0, |d| {
                d.child(div().text_color(p.text_tertiary).child(t!("Home is empty. Customize adds widgets to it.")))
            }))
            .size_full(),
        )
        .into_any_element()
}

/// A tile inside a widget: an icon over or beside a name.
fn tile(v: View<'_>, icon: L, name: &str) -> Div {
    h_flex()
        .min_w_0()
        .gap_1()
        .p_1()
        .items_center()
        .rounded(px(v.p.tile_radius))
        .border_1()
        .border_color(v.p.border)
        .bg(v.p.tile_bg)
        .child(Icon::new(icon).size(px(14.)).flex_shrink_0().text_color(v.p.accent))
        .child(line(name.to_string()))
}

fn tiles(v: View<'_>, z: Size, items: &[(L, &str)]) -> AnyElement {
    let cols = match z {
        Size::Small => 1,
        Size::Medium | Size::Large => 2,
        Size::Wide => 4,
    };
    div().grid().grid_cols(cols).gap_1().children(items.iter().map(|(icon, name)| tile(v, *icon, name))).into_any_element()
}

fn bar(v: View<'_>, frac: f32) -> Div {
    div().h(px(5.)).w_full().rounded_full().bg(v.p.pressed).child(div().h_full().rounded_full().bg(v.p.accent).w(relative(frac)))
}

fn body(v: View<'_>, id: &str, z: Size) -> AnyElement {
    let p = v.p;
    match id {
        "pinned" => tiles(v, z, &[(L::Folder, "Documents"), (L::Download, "Downloads"), (L::Image, "Pictures"), (L::Folder, "holiday-photos")]),
        "drives" => div()
            .grid()
            .grid_cols(if z == Size::Small { 1 } else { 2 })
            .gap_2()
            .children([(if cfg!(windows) { "System (C:)" } else { "System" }, 0.64, 182, 512), (if cfg!(windows) { "Data (D:)" } else { "Data" }, 0.31, 690, 1000)].map(|(name, frac, free, total)| {
                v_flex()
                    .min_w_0()
                    .gap_1()
                    .child(h_flex().gap_1().items_center().child(Icon::new(L::HardDrive).size(px(14.)).text_color(p.text_secondary)).child(line(name)))
                    .child(bar(v, frac))
                    .child(line(format!("{} {} / {}", size(v, free * GB), t!("free"), size(v, total * GB))).text_color(p.text_secondary))
            }))
            .into_any_element(),
        "devices" => tiles(v, z, &[(L::Usb, "USB stick")]),
        "network" => tiles(v, z, &[(L::Network, "\\\\nas.example.com\\media")]),
        "hosts" => tiles(v, z, &[(L::Server, "nas.example.com"), (L::Server, "192.0.2.10")]),
        "recent" => v_flex()
            .children([("budget-2026.xlsx", "10:05"), ("trail.jpg", "09:41"), ("notes.md", "09:12"), ("holiday-photos", "08:30")].map(|(name, at)| {
                h_flex()
                    .h(px(18.))
                    .gap_2()
                    .items_center()
                    .child(file_icon(v, name, 12.))
                    .child(line(name).flex_1())
                    .child(div().flex_shrink_0().text_color(p.text_secondary).child(date(v, at)))
            }))
            .into_any_element(),
        "tags" => h_flex()
            .flex_wrap()
            .gap_2()
            .children([("Work", p.accent), ("Holiday", p.success), ("To sort", p.warning)].map(|(name, color)| {
                h_flex().gap_1().items_center().child(div().size(px(8.)).rounded_full().bg(color)).child(name)
            }))
            .into_any_element(),
        "activity" => h_flex()
            .flex_wrap()
            .gap(px(3.))
            .children((0..84).map(|i| {
                let level = [0.12, 0.3, 0.55, 0.85][(i * 7 + i / 5) % 4];
                div().size(px(8.)).rounded(px(2.)).bg(p.accent.opacity(level))
            }))
            .into_any_element(),
        "photos" => h_flex()
            .gap_1()
            .children((0..6).map(|i| div().flex_1().h(px(44.)).rounded(px(4.)).bg(p.kinds[1].opacity(0.25 + 0.1 * i as f32))))
            .into_any_element(),
        "growth" | "codestats" => h_flex()
            .h(px(44.))
            .items_end()
            .gap_1()
            .children([0.2, 0.28, 0.25, 0.4, 0.46, 0.58, 0.55, 0.7, 0.82, 0.9].map(|h: f32| div().flex_1().h(relative(h)).rounded(px(2.)).bg(p.accent.opacity(0.7))))
            .into_any_element(),
        "numbers" => h_flex()
            .gap_4()
            .children([("1 284", t!("files copied")), ("312", t!("folders opened"))].map(|(n, what)| {
                v_flex().child(div().text_base().font_weight(FontWeight::SEMIBOLD).child(n)).child(div().text_color(p.text_secondary).child(what))
            }))
            .into_any_element(),
        "transfers" => v_flex()
            .gap_1()
            .child(line(format!("{} holiday-photos", t!("Copying"))))
            .child(bar(v, 0.45))
            .child(line(format!("{} / {}", size(v, 2 * GB), size(v, 4 * GB))).text_color(p.text_secondary))
            .into_any_element(),
        "reclaim" => v_flex()
            .gap_1()
            .child(line(format!("node_modules · {}", size(v, 3 * GB))))
            .child(bar(v, 0.7))
            .child(line(format!("target · {}", size(v, GB))))
            .child(bar(v, 0.25))
            .into_any_element(),
        "pulse" => v_flex()
            .gap_1()
            .children([("main", "Add the trail page"), ("main", "Fix the date column"), ("notes", "Draft")].map(|(branch, text)| {
                h_flex().gap_2().child(div().flex_shrink_0().text_color(p.accent).child(branch)).child(line(text))
            }))
            .into_any_element(),
        // (age rings and the widgets of extensions: two calm lines)
        _ => v_flex().gap_1().child(bar(v, 0.6)).child(bar(v, 0.35)).into_any_element(),
    }
}
