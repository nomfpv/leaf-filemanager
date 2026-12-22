//! The Space viewer: a file selected in a list behind it, the viewer's window over it, the desktop's taskbar below.

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{View, caption, card, desk, file_row, keycap, line, on, ring, step};
use crate::settings::{LookBackdrop, LookImageTheme};
use crate::t;

const FILES: [&str; 4] = ["trail.jpg", "notes.md", "clip.mp4", "disc.iso"];

/// What the viewer shows.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Photo,
    /// A picture with a see-through ground.
    Cutout,
    Text,
    Video,
}

impl Kind {
    fn file(self) -> &'static str {
        match self {
            Kind::Photo => "trail.jpg",
            Kind::Cutout => "logo.png",
            Kind::Text => "notes.md",
            Kind::Video => "clip.mp4",
        }
    }
}

/// The kind of file the setting pointed at is about.
fn kind_of(v: &View<'_>) -> Kind {
    if on(v, "look_image_theme") || on(v, "look_svg_web") {
        Kind::Cutout
    } else if on(v, "look_loop") || on(v, "look_volume") {
        Kind::Video
    } else if ["look_text_line_numbers", "look_text_wrap", "look_text_font", "look_text_font_size", "look_text_detect_format"].iter().any(|k| on(v, k)) {
        Kind::Text
    } else {
        Kind::Photo
    }
}

/// Whether the viewer previews a file with this name, by the extension list (`;`, `,` or a space between, with or without the dot).
pub(super) fn opens(allow_mode: bool, allow: &str, block: &str, name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else { return !allow_mode };
    let listed = |list: &str| list.split([';', ',', ' ']).any(|p| p.trim().trim_start_matches(['*', '.']).eq_ignore_ascii_case(ext));
    if allow_mode { listed(allow) } else { !listed(block) }
}

pub fn render(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let (look, s) = (v.look, v.s);
    let kind = kind_of(&v);
    let lists = on(&v, "look_ext_allow_mode") || on(&v, "look_ext_allowlist") || on(&v, "look_ext_blocklist");

    if !s.look_enabled {
        return page(v, list(v, "trail.jpg", false), Some(off(v)), t!("Preview is off: Space does nothing"));
    }

    // the behaviour being acted out: whether the viewer is there, its size on the way in, and what happens
    let mut open = true;
    let mut grow = 1.0_f32;
    let mut held = false;
    let mut selected = kind.file();
    let mut away = false;
    let mut note: SharedString = t!("Space previews the selected file").into();
    if on(&v, "look_close_on_lost_focus") {
        let at = step(v, window, cx, 1100, 3);
        away = at >= 1;
        open = !(at == 2 && look.look_close_on_lost_focus);
        note = if look.look_close_on_lost_focus { t!("Another window is activated: the preview closes") } else { t!("Another window is activated: the preview stays") }.into();
    } else if on(&v, "look_hold_to_close") {
        let at = step(v, window, cx, 900, 4);
        held = at == 1 || at == 2;
        open = !(at == 3 && look.look_hold_to_close);
        note = if look.look_hold_to_close { t!("Hold Space to look, let go to close") } else { t!("Space opens it, Space again closes it") }.into();
    } else if on(&v, "look_transition") {
        let at = step(v, window, cx, 250, 10);
        // (without the animation there is nothing between "not there" and "there")
        open = at >= 2;
        if look.look_transition {
            grow = [0.7, 0.85, 0.95].get(at.saturating_sub(2) as usize).copied().unwrap_or(1.0);
        }
        note = if look.look_transition { t!("The window grows into place") } else { t!("The window is there at once") }.into();
    } else if on(&v, "look_focus_on_open") {
        if look.look_focus_on_open {
            note = t!("The keyboard is in the preview: arrow keys act on what it shows").into();
        } else {
            selected = ["trail.jpg", "notes.md", "clip.mp4"][step(v, window, cx, 1000, 3) as usize];
            note = t!("The keyboard stays in the list: arrow keys move between files").into();
        }
    } else if on(&v, "look_auto_reload") {
        let changed = step(v, window, cx, 1200, 2) == 1;
        note = match (look.look_auto_reload, changed) {
            (true, true) => t!("The file changed on disk: shown again at once"),
            (false, true) => t!("The file changed on disk: the old picture stays"),
            _ => t!("Another program saves the file"),
        }
        .into();
    } else if on(&v, "space_quicklook") {
        note = if s.space_quicklook { t!("Space hands the file to QuickLook") } else { t!("Space opens the preview of leaf") }.into();
    } else if on(&v, "look_system_wide") || on(&v, "look_ignore_quicklook") {
        note = if look.look_system_wide { t!("Space also works on the desktop and in other file managers") } else { t!("Space works inside leaf only") }.into();
    } else if lists {
        note = t!("Files with an eye open in the preview").into();
    } else if on(&v, "look_software_render") {
        note = if look.look_software_render { t!("Drawn by the processor") } else { t!("Drawn by the graphics card") }.into();
    }

    let shown = if kind == Kind::Cutout { "logo.png" } else { selected };
    let shown_kind = match shown {
        "notes.md" => Kind::Text,
        "clip.mp4" => Kind::Video,
        _ => kind,
    };
    let behind = list(v, selected, lists);
    let front = (open && !lists).then(|| {
        let inner = if s.space_quicklook && !on(&v, "look_system_wide") {
            quicklook(v, shown)
        } else {
            viewer(v, shown_kind, shown, away, held)
        };
        div().w(relative(0.72 * grow)).h(relative(0.8 * grow)).child(inner).into_any_element()
    });
    page(v, behind, front, note)
}

/// The list behind, the window over it, the note and the taskbar below.
fn page(v: View<'_>, behind: Div, front: Option<AnyElement>, note: impl Into<SharedString>) -> AnyElement {
    desk(v)
        .child(
            v_flex()
                .size_full()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .overflow_hidden()
                        .child(behind)
                        .children(front.map(|f| div().absolute().top_0().left(relative(0.24)).right_0().bottom_0().flex().items_center().justify_center().child(f))),
                )
                .child(div().py_1().flex_shrink_0().child(caption(v, note)))
                .child(taskbar(v)),
        )
        .into_any_element()
}

fn list(v: View<'_>, selected: &str, lists: bool) -> Div {
    let elsewhere = v.look.look_system_wide && on(&v, "look_system_wide");
    let head = if elsewhere { t!("Desktop") } else { "holiday-photos" };
    let rows = v_flex()
        .w(relative(if lists { 0.7 } else { 0.4 }))
        .p_2()
        .gap_0p5()
        .child(line(head).px_2().pb_1().text_color(v.p.text_tertiary))
        .children(FILES.map(|name| {
            let row = file_row(v, name, name == selected, "");
            if lists {
                let yes = opens(v.look.look_ext_allow_mode, &v.look.look_ext_allowlist, &v.look.look_ext_blocklist, name);
                row.child(Icon::new(if yes { L::Eye } else { L::EyeOff }).size(px(14.)).flex_shrink_0().text_color(if yes { v.p.accent } else { v.p.text_disabled }))
            } else {
                row
            }
        }));
    div().size_full().bg(v.p.content_bg).child(ring(v, lists, rows))
}

fn off(v: View<'_>) -> AnyElement {
    ring(v, on(&v, "look_enabled"), card(v).p_3().gap_2().items_center().child(keycap(v, "Space", true)).child(t!("Nothing happens"))).into_any_element()
}

/// QuickLook is another program's window: only its frame and the file.
fn quicklook(v: View<'_>, name: &str) -> Div {
    let win = card(v)
        .size_full()
        .child(h_flex().h(px(26.)).flex_shrink_0().px_2().gap_2().items_center().child(line(format!("{name} - QuickLook")).flex_1()).child(Icon::new(L::X).size(px(12.))))
        .child(photo(v).flex_1());
    ring(v, on(&v, "space_quicklook"), win).size_full()
}

fn tool(v: View<'_>, icon: L, lit: bool, hit: bool) -> Div {
    div()
        .size(px(22.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(v.p.control_radius.min(6.)))
        .when(lit, |d| d.bg(v.p.selection))
        .when(hit, |d| d.border_2().border_color(v.p.accent.opacity(0.75)))
        .child(Icon::new(icon).size(px(13.)).text_color(v.p.text_secondary))
}

fn viewer(v: View<'_>, kind: Kind, name: &str, away: bool, held: bool) -> Div {
    let p = v.p;
    let look = v.look;
    let bar = h_flex()
        .h(px(32.))
        .flex_shrink_0()
        .px_1()
        .gap_0p5()
        .items_center()
        .overflow_hidden()
        .bg(p.titlebar_bg)
        .child(line(name.to_string()).flex_1().px_1().text_color(if away { p.text_tertiary } else { p.text }))
        .child(tool(v, L::Pin, false, false))
        .child(tool(v, L::Layers, look.look_topmost, on(&v, "look_topmost")))
        .child(tool(v, L::Share, false, false))
        .child(tool(v, L::ExternalLink, false, false))
        .when(look.look_show_reload, |d| d.child(tool(v, L::RefreshCw, false, on(&v, "look_show_reload"))))
        .child(tool(v, L::Ellipsis, false, false))
        .child(tool(v, L::X, false, false));
    let content = match kind {
        Kind::Photo => photo(v),
        Kind::Cutout => cutout(v),
        Kind::Text => text(v),
        Kind::Video => video(v),
    };
    // the material behind the content, and the colour laid over it
    let fill = match look.look_backdrop {
        LookBackdrop::None => p.card_bg.opacity(1.0),
        LookBackdrop::Mica => p.card_bg.opacity(0.94),
        LookBackdrop::Tabbed => p.card_bg.opacity(0.88),
        LookBackdrop::Acrylic => p.card_bg.opacity(0.76),
    };
    let tint = look.look_backdrop_color.map(|c| Hsla::from(rgb(c)).opacity(0.35));
    let backdrop = on(&v, "look_backdrop") || on(&v, "look_backdrop_color");
    let win = card(v)
        .size_full()
        .bg(fill)
        .when(look.look_topmost, |d| d.shadow_xl())
        .when(look.look_focus_on_open, |d| d.border_color(p.focus))
        .child(bar)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .overflow_hidden()
                .when_some(tint, |d, c| d.bg(c))
                .p(px(if backdrop { 18. } else { 6. }))
                .child(content.size_full()),
        )
        .child(h_flex().h(px(20.)).flex_shrink_0().px_2().gap_2().items_center().text_color(p.text_tertiary).child(keycap(v, "Space", held)).child(line(t!("closes"))));
    let whole = backdrop
        || ["look_close_on_lost_focus", "look_hold_to_close", "look_transition", "look_focus_on_open", "look_auto_reload", "look_software_render"]
            .iter()
            .any(|k| on(&v, k));
    ring(v, whole, win).size_full()
}

fn photo(v: View<'_>) -> Div {
    let p = v.p;
    let sky = p.kinds[1].opacity(0.25);
    div().relative().overflow_hidden().rounded(px(4.)).bg(sky).child(div().absolute().top(relative(0.14)).right(relative(0.16)).size(px(26.)).rounded_full().bg(p.warning.opacity(0.8))).child(
        h_flex().absolute().bottom_0().left_0().right_0().h(relative(0.6)).items_end().children(
            [0.45, 0.7, 0.55, 0.95, 0.65, 0.8, 0.4].map(|h: f32| div().flex_1().h(relative(h)).rounded_t(px(10.)).bg(p.success.opacity(0.35 + h * 0.3))),
        ),
    )
}

/// The ground a see-through picture stands on: squares, in the dark or light pair.
fn cutout(v: View<'_>) -> Div {
    let dark = v.look.look_image_theme == LookImageTheme::Dark;
    let (a, b): (Hsla, Hsla) = if dark { (rgb(0x202020).into(), rgb(0x2c2c2c).into()) } else { (rgb(0xf4f4f4).into(), rgb(0xdedede).into()) };
    let squares = v_flex().absolute().top_0().left_0().children((0..24).map(|y| {
        h_flex().flex_shrink_0().children((0..48).map(move |x| div().size(px(14.)).flex_shrink_0().bg(if (x + y) % 2 == 0 { a } else { b })))
    }));
    let ground = div().relative().overflow_hidden().rounded(px(4.)).bg(a).child(squares).child(
        div().absolute().size_full().flex().items_center().justify_center().child(Icon::new(L::Leaf).size(px(84.)).text_color(v.p.accent)),
    );
    div().child(ring(v, on(&v, "look_image_theme"), ground.size_full()).size_full())
}

fn video(v: View<'_>) -> Div {
    let p = v.p;
    let repeats = v.look.look_loop;
    let frame = photo(v).flex_1().min_h_0().w_full().child(
        div().absolute().size_full().flex().items_center().justify_center().child(Icon::new(L::Play).size(px(30.)).text_color(white())),
    );
    let controls = h_flex()
        .h(px(24.))
        .flex_shrink_0()
        .px_2()
        .gap_2()
        .items_center()
        .child(Icon::new(L::Pause).size(px(13.)))
        .child(div().flex_1().h(px(4.)).rounded_full().bg(p.pressed).child(div().h_full().rounded_full().bg(p.accent).w(relative(if repeats { 0.18 } else { 1.0 }))))
        .child(ring(v, on(&v, "look_loop"), Icon::new(L::Repeat).size(px(13.)).text_color(if repeats { p.accent } else { p.text_disabled })))
        .child(ring(v, on(&v, "look_volume"), h_flex().gap_1().items_center().child(Icon::new(L::Volume2).size(px(13.))).child(format!("{:.0} %", v.look.look_volume * 100.))));
    v_flex().child(frame).child(controls)
}

fn text(v: View<'_>) -> Div {
    const LINES: [&str; 7] = [
        "# Holiday plan",
        "",
        "Take the early train and walk the ridge trail from the station to the lake, then back through the village before dark.",
        "- tickets",
        "- camera, spare battery",
        "- map of the trail",
        "Budget: see budget-2026.xlsx",
    ];
    let p = v.p;
    let look = v.look;
    let size = look.look_text_font_size.clamp(9., 28.);
    let font: SharedString = if look.look_text_font.is_empty() { crate::platform::fonts::mono().into() } else { look.look_text_font.clone().into() };
    let numbers = look.look_text_line_numbers;
    let wrap = look.look_text_wrap;
    let rows = v_flex().font_family(font).text_size(px(size)).line_height(px(size * 1.5)).children(LINES.iter().enumerate().map(|(i, l)| {
        h_flex()
            .w_full()
            .items_start()
            .gap_2()
            .when(numbers, |d| d.child(div().w(px(size * 1.4)).flex_shrink_0().text_color(p.text_tertiary).child((i + 1).to_string())))
            .child(div().flex_1().min_w_0().min_h(px(size * 1.5)).overflow_hidden().when(!wrap, |d| d.whitespace_nowrap()).child(*l))
    }));
    let hit = ["look_text_line_numbers", "look_text_wrap", "look_text_font", "look_text_font_size", "look_text_detect_format"].iter().any(|k| on(&v, k));
    div().child(ring(v, hit, div().size_full().overflow_hidden().child(rows)).size_full())
}

fn taskbar(v: View<'_>) -> Div {
    let p = v.p;
    let entry = v.look.look_show_in_taskbar && v.s.look_enabled;
    let background = v.s.run_in_background;
    let tray = v.s.look_enabled && (background || v.look.look_tray_icon);
    h_flex()
        .h(px(28.))
        .flex_shrink_0()
        .px_2()
        .gap_2()
        .items_center()
        .bg(p.card_bg)
        .border_t_1()
        .border_color(p.border)
        .child(Icon::new(L::LayoutGrid).size(px(14.)).text_color(p.text_secondary))
        .child(Icon::new(L::Folder).size(px(14.)).text_color(p.accent))
        .child(ring(v, on(&v, "look_show_in_taskbar"), div().w(px(22.)).h(px(16.)).flex().items_center().justify_center().when(entry, |d| d.border_b_2().border_color(p.accent).child(Icon::new(L::Eye).size(px(14.))))))
        .child(div().flex_1())
        .child(ring(v, on(&v, "look_tray_icon"), div().w(px(22.)).h(px(16.)).flex().items_center().justify_center().when(tray, |d| {
            d.child(Icon::new(if background { L::Leaf } else { L::Eye }).size(px(13.)))
        })))
        .child(div().text_color(p.text_secondary).child("10:05"))
}

#[cfg(test)]
mod tests {
    use super::opens;

    #[test]
    fn extension_lists_decide_what_opens() {
        assert!(opens(false, "", ".insv", "trail.jpg"));
        assert!(!opens(false, "", ".iso; .insv", "disc.iso"));
        assert!(opens(true, "md, *.JPG", "", "trail.jpg"));
        assert!(!opens(true, ".md", "", "clip.mp4"));
    }
}
