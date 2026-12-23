//! The right-click menu: the rows and their order come from `menu_model`, asked with a made-up folder.

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{View, card, desk, line, on, ring, title};
use crate::menu_model::{self, Entry, MenuContext, Slot, Target};
use crate::settings::{IdePref, QuickCompress, Settings};
use crate::t;

/// The situation shown: one selected folder of an ordinary folder on disk.
fn context(s: &Settings) -> MenuContext {
    MenuContext {
        target: Target::Folder,
        count: 1,
        single_dir: true,
        send_to_fits: true,
        prefs: s.menu.clone(),
        modules_off: crate::modules::off_mask(s),
        show_flatten: s.show_flatten,
        name_index: s.name_index,
        own_actions: true,
        tags_defined: true,
        ..Default::default()
    }
}

/// The icon buttons at the top of the menu.
const QUICK: [(L, &str, &str); 7] = [
    (L::Scissors, "Cut", "Ctrl+X"),
    (L::Copy, "Copy", "Ctrl+C"),
    (L::ClipboardPaste, "Paste", "Ctrl+V"),
    (L::TextCursorInput, "Rename", "F2"),
    (L::Share2, "Share", ""),
    (L::Trash, "Delete", "Del"),
    (L::Wrench, "Properties", "Alt+Enter"),
];

/// Which part of the menu a setting is about.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    Whole,
    Quick,
    Row(Slot),
    /// The editor button of the toolbar.
    Editor,
    /// The terminal "Open in terminal" starts.
    Terminal,
}

fn part(v: &View<'_>) -> Part {
    let t = title(v);
    if on(v, "show_flatten") {
        Part::Row(Slot::Flatten)
    } else if on(v, "quick_compress") {
        Part::Row(Slot::Compress)
    } else if on(v, "ide_button") || on(v, "ide_path") {
        Part::Editor
    } else if on(v, "terminal") || on(v, "terminal_custom") {
        Part::Terminal
    } else if t.contains("Quick actions") {
        Part::Quick
    } else if t.contains("shell extensions") {
        Part::Row(Slot::More)
    } else if t.contains("ctions") {
        Part::Row(Slot::YourActions)
    } else {
        Part::Whole
    }
}

struct Line {
    /// `None`: a separator.
    row: Option<(L, String, String, bool)>,
    hit: bool,
}

fn lines(v: View<'_>, part: Part) -> Vec<Line> {
    let ctx = context(v.s);
    let entry = |icon: L, label: &str, hint: &str, sub: bool, hit: bool| Line { row: Some((icon, label.to_string(), hint.to_string(), sub)), hit };
    let separator = || Line { row: None, hit: false };
    let mut out = Vec::new();
    if !v.s.menu.quick_row {
        out.extend(QUICK.iter().map(|(icon, label, hint)| entry(*icon, crate::i18n::t(label), hint, false, part == Part::Quick)));
        out.push(separator());
    }
    for e in menu_model::plan(&ctx) {
        match e {
            Entry::Separator => out.push(separator()),
            // (shell extensions listed in the menu itself)
            Entry::Row(r) if r.slot == Slot::More && !v.s.menu.shell_submenu => {
                out.push(entry(L::ShieldCheck, t!("Scan for viruses"), "", false, part == Part::Row(Slot::More)));
                out.push(entry(L::Image, t!("Open in photo app"), "", false, part == Part::Row(Slot::More)));
            }
            Entry::Row(r) => {
                let hit = part == Part::Row(r.slot) || (part == Part::Terminal && r.slot == Slot::Terminal);
                out.push(entry(r.icon, &r.label(&ctx), r.hint, r.sub, hit));
            }
            Entry::Group(g, rows) => {
                let hit = rows.iter().any(|r| part == Part::Row(r.slot));
                out.push(entry(g.icon, crate::i18n::t(g.label), "", true, hit));
            }
        }
    }
    out
}

/// The menu itself. Its rows share the height there is, so the whole menu is always seen.
fn menu(v: View<'_>, part: Part) -> Div {
    let p = v.p;
    let quick = v.s.menu.quick_row.then(|| {
        let row = h_flex().flex_shrink_0().px_1().gap_0p5().justify_between().children(QUICK.iter().map(|(icon, ..)| {
            div().w(px(30.)).h(px(26.)).flex().items_center().justify_center().child(Icon::new(*icon).size(px(14.)))
        }));
        v_flex().flex_shrink_0().child(ring(v, part == Part::Quick, row)).child(div().h(px(1.)).bg(p.divider))
    });
    card(v).w(px(248.)).max_h_full().p_1().children(quick).children(lines(v, part).into_iter().map(|l| match l.row {
        None => div().h(px(5.)).flex_shrink_0().flex().items_center().child(div().h(px(1.)).w_full().bg(p.divider)).into_any_element(),
        Some((icon, label, hint, sub)) => h_flex()
            .h(px(26.))
            .min_h(px(12.))
            .flex_shrink(1.)
            .px_2()
            .gap_2()
            .items_center()
            .overflow_hidden()
            .rounded(px(4.))
            .border_2()
            .border_color(if l.hit { p.accent.opacity(0.75) } else { gpui_kit::transparent_black() })
            .when(l.hit, |d| d.bg(p.hover))
            .child(Icon::new(icon).size(px(13.)).flex_shrink_0())
            .child(line(label).flex_1())
            .when(!hint.is_empty(), |d| d.child(div().flex_shrink_0().text_color(p.text_tertiary).child(hint)))
            .when(sub, |d| d.child(Icon::new(L::ChevronRight).size(px(11.)).flex_shrink_0().text_color(p.text_tertiary)))
            .into_any_element(),
    }))
}

fn flyout(v: View<'_>, items: &[(&str, bool)]) -> Div {
    card(v).p_1().children(items.iter().map(|(label, lit)| {
        line(label.to_string()).px_2().py_1().rounded(px(4.)).when(*lit, |d| d.bg(v.p.selection))
    }))
}

fn compress_format(q: QuickCompress) -> Option<&'static str> {
    match q {
        QuickCompress::Menu => None,
        QuickCompress::Zip => Some("ZIP"),
        QuickCompress::SevenZ => Some("7z"),
        QuickCompress::TarZst => Some("tar.zst"),
        QuickCompress::TarGz => Some("tar.gz"),
        QuickCompress::Tar => Some("tar"),
        QuickCompress::Rar => Some("RAR"),
    }
}

/// What stands beside the menu: the submenu, the terminal or the editor button the setting is about.
fn aside(v: View<'_>, part: Part) -> Option<AnyElement> {
    let p = v.p;
    let s = v.s;
    let note = |text: String| div().w_full().text_color(p.text_secondary).child(text);
    Some(match part {
        Part::Row(Slot::Compress) => {
            let format = compress_format(s.quick_compress);
            let zip = format!("{} ZIP", t!("Compress to"));
            let seven = format!("{} 7z", t!("Compress to"));
            let fly = flyout(v, &[(t!("Create archive…"), false), (&zip, format == Some("ZIP")), (&seven, format == Some("7z"))]);
            let says = match format {
                Some(f) => format!("{} {f}", t!("A click on Compress makes at once:")),
                None => t!("A click on Compress only opens this menu").to_string(),
            };
            v_flex().gap_2().child(ring(v, true, fly)).child(note(says)).into_any_element()
        }
        Part::Row(Slot::More) if s.menu.shell_submenu => {
            ring(v, true, flyout(v, &[(t!("Scan for viruses"), false), (t!("Open in photo app"), false)])).into_any_element()
        }
        // the submenu the flatten command is in
        Part::Row(Slot::Flatten) => {
            let ctx = context(s);
            let rows: Vec<(String, bool)> = menu_model::plan(&ctx)
                .into_iter()
                .filter_map(|e| match e {
                    Entry::Group(_, rows) => Some(rows),
                    _ => None,
                })
                .flatten()
                .map(|r| (r.label(&ctx), r.slot == Slot::Flatten))
                .collect();
            let items: Vec<(&str, bool)> = rows.iter().map(|(label, lit)| (label.as_str(), *lit)).collect();
            ring(v, true, flyout(v, &items)).into_any_element()
        }
        Part::Row(Slot::YourActions) => flyout(v, &[(t!("Resize pictures"), false), (t!("Upload to nas.example.com"), false)]).into_any_element(),
        Part::Terminal => {
            let custom = s.terminal == rf_core::terminal::Terminal::Custom;
            let command = if s.terminal_custom.trim().is_empty() { t!("no command written yet").to_string() } else { s.terminal_custom.replace("{path}", "holiday-photos") };
            let win = card(v)
                .w_full()
                .child(h_flex().h(px(24.)).px_2().gap_2().items_center().bg(p.titlebar_bg).child(Icon::new(L::SquareTerminal).size(px(13.))).child(line(crate::i18n::t(s.terminal.label()))))
                .child(div().p_2().font_family(crate::platform::fonts::mono()).child(line("holiday-photos> _")));
            v_flex().gap_2().child(ring(v, true, win)).when(custom, |d| d.child(note(command))).into_any_element()
        }
        Part::Editor => {
            let bar = |name: &str, git: bool| {
                let button = match s.ide_button {
                    IdePref::Always => true,
                    IdePref::GitRepos => git,
                    IdePref::Never => false,
                };
                h_flex()
                    .w_full()
                    .h(px(28.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .bg(p.toolbar_bg)
                    .rounded(px(p.control_radius))
                    .border_1()
                    .border_color(p.border)
                    .child(Icon::new(if git { L::GitBranch } else { L::Folder }).size(px(13.)))
                    .child(line(name.to_string()).flex_1())
                    .when(button, |d| d.child(h_flex().gap_1().items_center().child(Icon::new(L::Code).size(px(12.))).child(t!("Open"))))
            };
            let bars = v_flex().gap_1().child(bar("site", true)).child(bar("holiday-photos", false));
            v_flex().gap_2().child(ring(v, true, bars)).child(note(t!("Toolbar of a git folder and of a plain one").to_string())).into_any_element()
        }
        _ => return None,
    })
}

pub fn render(v: View<'_>) -> AnyElement {
    let part = part(&v);
    let list = v_flex()
        .w(relative(0.3))
        .min_w_0()
        .flex_1()
        .gap_2()
        .child(super::file_row(v, "holiday-photos", true, ""))
        .children(aside(v, part));
    desk(v)
        .bg(v.p.content_bg)
        .child(
            h_flex()
                .size_full()
                .p_2()
                .gap_2()
                .items_start()
                .child(list)
                .child(ring(v, part == Part::Whole && on(&v, "menu"), menu(v, part)).h_full().flex_shrink_0()),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::context;
    use crate::menu_model::{self, Entry};
    use crate::settings::Settings;

    #[test]
    fn the_switches_of_the_menu_take_rows_away() {
        let rows = |s: &Settings| {
            menu_model::plan(&context(s))
                .iter()
                .map(|e| match e {
                    Entry::Separator => 0,
                    Entry::Row(_) => 1,
                    Entry::Group(_, rows) => rows.len(),
                })
                .sum::<usize>()
        };
        let mut s = Settings::default();
        let all = rows(&s);
        s.menu.pin = false;
        assert_eq!(rows(&s), all - 1);
        s.show_flatten = true;
        assert_eq!(rows(&s), all);
    }
}
