//! HyperSearch (the search window from anywhere) and the command palette.

use std::collections::BTreeMap;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{View, caption, card, desk, keycap, line, on, ring, title};
use crate::registry::{self, CommandSpec};
use crate::settings::WebSearch;
use crate::t;
use crate::theme;

/// The top of a search window: icon, what is typed (or the placeholder), a caret.
fn field(v: View<'_>, icon: L, typed: &str, placeholder: &str) -> Div {
    let p = v.p;
    let text: SharedString = if typed.is_empty() { placeholder.to_string() } else { typed.to_string() }.into();
    h_flex()
        .h(px(34.))
        .flex_shrink_0()
        .px_3()
        .gap_2()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .bg(p.hover)
        .child(Icon::new(icon).size(px(14.)).flex_shrink_0().text_color(p.text_secondary))
        .when(!typed.is_empty(), |d| d.child(div().text_sm().child(text.clone())))
        .child(div().w(px(1.)).h(px(16.)).bg(p.accent))
        .when(typed.is_empty(), |d| d.child(line(text).text_sm().text_color(p.text_tertiary)))
}

fn row(v: View<'_>, icon: L, label: &str, detail: &str, hint: &str, selected: bool) -> Div {
    let p = v.p;
    h_flex()
        .relative()
        .flex_shrink_0()
        .h(px(if detail.is_empty() { 28. } else { 36. }))
        .px_2()
        .gap_2()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .when(selected, |d| d.bg(p.selection).child(theme::selection_pill(p)))
        .child(Icon::new(icon).size(px(16.)).flex_shrink_0().text_color(if selected { p.accent } else { p.text_secondary }))
        .child(v_flex().flex_1().min_w_0().child(line(label.to_string())).when(!detail.is_empty(), |d| d.child(line(detail.to_string()).text_color(p.text_tertiary))))
        .when(!hint.is_empty(), |d| d.child(div().flex_shrink_0().max_w(relative(0.45)).child(line(hint.to_string()).text_color(p.text_tertiary))))
}

fn section(v: View<'_>, name: &'static str) -> Div {
    div().flex_shrink_0().px_2().pt_1().text_color(v.p.text_tertiary).child(crate::i18n::t(name))
}

fn engine(e: WebSearch) -> &'static str {
    match e {
        WebSearch::Google => "Google",
        WebSearch::Bing => "Bing",
        WebSearch::DuckDuckGo => "DuckDuckGo",
        WebSearch::Yandex => "Yandex",
    }
}

pub fn hyper(v: View<'_>) -> AnyElement {
    let p = v.p;
    let s = v.s;
    // with the recent-items setting pointed at, nothing is typed yet
    let empty = on(&v, "quick_search_recent");
    let typed = if empty { "" } else { "bud" };
    let mut list = v_flex().flex_1().min_h_0().overflow_hidden().gap_0p5();
    if empty {
        if s.quick_search_recent {
            let recent = v_flex()
                .child(section(v, "Recent"))
                .child(row(v, L::FileSpreadsheet, "budget-2026.xlsx", "Documents", "Enter", true))
                .child(row(v, L::Folder, "holiday-photos", "Pictures", "", false))
                .child(row(v, L::FileText, "notes.md", "Documents", "", false));
            list = list.child(ring(v, true, recent));
        } else {
            list = list.child(ring(v, true, div().p_3().text_color(p.text_tertiary).child(t!("Nothing is listed until something is typed"))));
        }
    } else {
        let best = v_flex()
            .child(section(v, "Best match"))
            .child(row(v, L::FileSpreadsheet, "budget-2026.xlsx", "Documents", "Enter", true))
            .child(section(v, "Apps"))
            .child(row(v, L::AppWindow, "Budget planner", "", "", false))
            .child(section(v, "Files and folders"))
            .child(row(v, L::Folder, "budget-receipts", "Documents", "", false));
        list = list.child(best);
        let web = row(v, L::Globe, &format!("\u{201c}{typed}\u{201d} {}", t!("search the web")), "", engine(s.web_search), false);
        let marks = s.quick_search_bookmarks.then(|| v_flex().child(section(v, "Bookmarks")).child(row(v, L::Bookmark, "Budget tips", "example.com", "", false)));
        // (what is pointed at comes first, so that it is never cut off at the bottom)
        let marks = marks.map(|m| ring(v, on(&v, "quick_search_bookmarks"), m));
        let web = ring(v, on(&v, "web_search"), v_flex().child(section(v, "Web")).child(web));
        if on(&v, "web_search") || on(&v, "quick_search_bookmarks") {
            list = v_flex().flex_1().min_h_0().overflow_hidden().gap_0p5().children(marks).child(web).child(row(v, L::FileSpreadsheet, "budget-2026.xlsx", "Documents", "Enter", true));
        } else {
            list = list.children(marks).child(web);
        }
    }
    let window = card(v)
        .w(relative(0.84))
        .max_w(px(560.))
        .h(relative(0.92))
        .p_2()
        .gap_1()
        .when(!s.quick_search, |d| d.opacity(0.4))
        .child(field(v, L::Search, typed, t!("Search apps, files or the web")))
        .child(list)
        .when(!s.name_index, |d| d.child(line(t!("The fast search index is off: files are not listed as you type")).px_2().text_color(p.text_tertiary)));
    let keys = crate::keymap_editor::pretty(&s.quick_search_keys);
    let note = if s.quick_search { t!("opens HyperSearch from any program") } else { t!("HyperSearch is off") };
    let shortcut = h_flex().gap_2().items_center().child(keycap(v, keys, false)).child(note);
    desk(v)
        .child(
            v_flex()
                .size_full()
                .p_2()
                .gap_2()
                .items_center()
                .child(ring(v, on(&v, "quick_search") || on(&v, "quick_search_keys"), shortcut).flex_shrink_0())
                .child(div().flex_1().min_h_0().w_full().flex().justify_center().child(window)),
        )
        .into_any_element()
}

/// The shortcut a command has with the user's own `[keybindings]` (keys to action), else its built-in one unless those keys were
/// given to another command.
fn keys_of(user: &BTreeMap<String, String>, c: &CommandSpec) -> String {
    let id = |a: &str| a.strip_prefix("leaf::").unwrap_or(a) == c.id;
    if let Some((keys, _)) = user.iter().find(|(_, a)| id(a)) {
        return registry::shown(keys);
    }
    let built_in = c.default_keys.first().map(|k| registry::shown(k.keys)).unwrap_or_else(|| c.hint.to_string());
    if user.keys().any(|k| registry::shown(k) == built_in) { String::new() } else { built_in }
}

pub fn palette(v: View<'_>) -> AnyElement {
    let s = v.s;
    let keys = on(&v, "keybindings") || title(&v).contains("hortcut");
    let folders = on(&v, "palette_folder_history");
    // the user's own shortcuts first, then a few everyday commands
    let own = s.keybindings.values().filter_map(|a| registry::by_id(a.strip_prefix("leaf::").unwrap_or(a)));
    let usual = ["NewTab", "ToggleHidden", "CopyPath", "OpenTerminal", "DuplicateItems", "FindDuplicates"].iter().filter_map(|id| registry::by_id(id));
    let mut commands: Vec<&CommandSpec> = Vec::new();
    for c in own.take(3).chain(usual) {
        if !commands.iter().any(|o| o.id == c.id) {
            commands.push(c);
        }
    }
    commands.truncate(if folders { 3 } else { 7 });
    let typed = if folders { "ho" } else { "" };
    let rows = v_flex().gap_0p5().children(commands.iter().enumerate().map(|(i, c)| {
        row(v, c.icon, crate::i18n::t(c.title), "", &keys_of(&s.keybindings, c), i == 0)
    }));
    let past = (folders && s.palette_folder_history).then(|| {
        v_flex()
            .gap_0p5()
            .child(row(v, L::Folder, "holiday-photos", "", if cfg!(windows) { "C:\\Users\\user\\Pictures\\holiday-photos" } else { "/home/user/Pictures/holiday-photos" }, false))
            .child(row(v, L::Folder, "house-plans", "", if cfg!(windows) { "C:\\Users\\user\\Documents\\house-plans" } else { "/home/user/Documents/house-plans" }, false))
    });
    let window = card(v)
        .w(relative(0.88))
        .max_w(px(580.))
        .max_h_full()
        .p_2()
        .gap_2()
        .child(field(v, L::Command, typed, t!("Type a command")))
        .child(ring(v, keys, rows))
        .when(folders, |d| {
            d.child(ring(v, true, match past {
                Some(list) => list,
                None => div().px_2().text_color(v.p.text_tertiary).child(t!("Past folders are not listed here (Ctrl+P still searches them)")),
            }))
        });
    let open = registry::by_id("CommandPalette").map(|c| keys_of(&s.keybindings, c)).filter(|k| !k.is_empty()).unwrap_or_else(|| "Ctrl+Shift+P".into());
    desk(v)
        .bg(v.p.content_bg)
        .child(
            v_flex()
                .size_full()
                .p_3()
                .gap_2()
                .items_center()
                .child(div().flex_1().min_h_0().w_full().flex().flex_col().items_center().overflow_hidden().child(window))
                .child(caption(v, format!("{open} {}", t!("opens the command palette")))),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{BTreeMap, keys_of, registry};

    #[test]
    fn a_shortcut_of_the_users_replaces_the_built_in_one() {
        let c = registry::by_id("NewTab").unwrap();
        assert_eq!(keys_of(&BTreeMap::new(), c), "Ctrl+T");
        assert_eq!(keys_of(&[("ctrl-alt-j".to_string(), "NewTab".to_string())].into(), c), "Ctrl+Alt+J");
        assert_eq!(keys_of(&[("ctrl-t".to_string(), "NewWindow".to_string())].into(), c), "");
    }
}
