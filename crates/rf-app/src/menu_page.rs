//! Settings > Right-click menu: the menu itself, as a list to edit. A row goes with its x, comes back from the column beside it, and is
//! dragged to another place; commands, the user's own actions and other programs' entries are put in with a click. What it changes is
//! in `menu_layout.rs`.

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::fluent_menu::{MenuIcon, icon_el};
use crate::menu_layout::{self as layout, Kind, Line};
use crate::settings::Settings;
use crate::settings_view::{button, note_setting, shell};
use crate::t;
use crate::theme::{self, Palette};

/// How many commands are listed before something is typed.
const FEW: usize = 12;

#[derive(Default)]
struct MenuUi {
    kind: Kind,
    /// The box above the commands (made at the first draw of Settings: it needs a window).
    search: Option<Entity<InputState>>,
}
impl Global for MenuUi {}

/// Makes the search box once; Settings calls it on every draw.
pub fn ensure_search(window: &mut Window, cx: &mut App) {
    if cx.default_global::<MenuUi>().search.is_some() {
        return;
    }
    let e = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Search something to add")));
    cx.observe(&e, |_, cx| cx.refresh_windows()).detach();
    cx.default_global::<MenuUi>().search = Some(e);
}

/// Opens Settings on this page with the menu `kind`.
pub fn open(kind: Kind, cx: &mut App) {
    cx.default_global::<MenuUi>().kind = kind;
    crate::settings_view::open_page(crate::settings_view::Page::Menu, cx);
    crate::workspace::show_settings_inside(cx);
}

/// A row on its way to another place: its number in `menu_layout::lines`, and its name for the pointer.
#[derive(Clone)]
struct RowDrag {
    kind: Kind,
    at: usize,
    label: SharedString,
}

struct Ghost(SharedString);
impl Render for Ghost {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        div().px_3().py_1().rounded(theme::RADIUS_SM).bg(p.card_bg).border_1().border_color(p.border).text_sm().text_color(p.text).child(self.0.clone())
    }
}

/// A small round button at the end of a row.
fn mini(id: impl Into<ElementId>, p: &Palette, icon: L, tip: &'static str, run: impl Fn(&mut App) + 'static) -> AnyElement {
    div()
        .id(id)
        .size(px(24.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .text_color(p.text_secondary)
        .tab_index(0)
        .hover(|s| s.bg(p.pressed).text_color(p.text))
        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip).build(w, cx))
        .child(Icon::new(icon).size(px(14.)))
        .on_click(move |_, _, cx| run(cx))
        .into_any_element()
}

fn words(p: &Palette, label: &str, note: &str) -> Div {
    h_flex()
        .flex_1()
        .min_w_0()
        .gap_2()
        .child(div().flex_1().min_w_0().truncate().text_sm().child(label.to_string()))
        .when(!note.is_empty(), |d| d.child(div().flex_shrink_0().text_xs().text_color(p.text_secondary).child(note.to_string())))
}

fn picture(icon: &MenuIcon) -> Div {
    div().w(px(16.)).flex_shrink_0().flex().items_center().justify_center().child(icon_el(icon.clone()))
}

fn heading(p: &Palette, text: &str) -> Div {
    div().px_2().pt_3().pb_1().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.text_secondary).child(text.to_string())
}

/// A row or line of the menu that can be dragged; `at` is its number in all the lines.
fn draggable(p: &Palette, kind: Kind, at: usize, label: &str) -> Stateful<Div> {
    let accent = p.accent;
    h_flex()
        .id(("menu-row", at))
        .px_2()
        .gap_2()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .cursor_grab()
        .hover(|s| s.bg(p.hover))
        .on_drag(RowDrag { kind, at, label: label.to_string().into() }, |d, _, _, cx| {
            let label = d.label.clone();
            cx.new(|_| Ghost(label))
        })
        // (the accent line is on the side the row will land on)
        .drag_over::<RowDrag>(move |s, d, _, _| match d.at.cmp(&at) {
            _ if d.kind != kind => s,
            std::cmp::Ordering::Greater => s.border_t_2().border_color(accent),
            std::cmp::Ordering::Less => s.border_b_2().border_color(accent),
            std::cmp::Ordering::Equal => s,
        })
        .on_drop(move |d: &RowDrag, _, cx| {
            if d.kind == kind && d.at != at {
                layout::move_line(cx, kind, d.at, at);
            }
        })
}

/// The menu as it is now.
fn menu_card(p: &Palette, kind: Kind, lines: &[Line], apps: &[Line], more_off: bool) -> AnyElement {
    let mut list = v_flex().p_1();
    // no line at the start or the end, and never two in a row: as the menu draws it
    let mut line_due: Option<usize> = None;
    let mut any = false;
    for (at, x) in lines.iter().enumerate() {
        if x.is_sep() {
            line_due = line_due.or(any.then_some(at));
            continue;
        }
        if x.off || (!x.kids.is_empty() && x.kids.iter().all(|k| k.off)) {
            continue;
        }
        if let Some(sep) = line_due.take() {
            list = list.child(
                draggable(p, kind, sep, t!("Dividing line"))
                    .h(px(18.))
                    .child(div().h(px(1.)).flex_1().bg(p.divider))
                    .child(mini(("menu-sep-x", sep), p, L::X, t!("Remove this line"), move |cx| layout::remove_divider(cx, kind, sep))),
            );
        }
        any = true;
        let id = x.id.clone();
        let from_submenu = x.added && !x.id.starts_with("cmd.");
        list = list.child(
            draggable(p, kind, at, &x.label)
                .h(px(34.))
                .child(Icon::new(L::GripVertical).size(px(12.)).flex_shrink_0().text_color(p.text_tertiary))
                .child(picture(&x.icon))
                .child(words(p, &x.label, &x.note))
                .when(from_submenu, |d| {
                    let id = x.id.clone();
                    d.child(mini(("menu-back", at), p, L::CornerLeftUp, t!("Back into More tools"), move |cx| layout::put_back(cx, kind, &id)))
                })
                .child(mini(("menu-x", at), p, L::X, t!("Remove from the menu"), move |cx| layout::remove(cx, kind, &id))),
        );
        for (k, kid) in x.kids.iter().enumerate().filter(|(_, k)| !k.off) {
            let (up, off) = (kid.id.clone(), kid.id.clone());
            list = list.child(
                h_flex()
                    .h(px(30.))
                    .pl(px(48.))
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .child(picture(&kid.icon))
                    .child(words(p, &kid.label, &kid.note))
                    .child(mini(("menu-kid-up", at * 100 + k), p, L::Pin, t!("Show in the menu itself"), move |cx| layout::add(cx, kind, &up)))
                    .child(mini(("menu-kid-x", at * 100 + k), p, L::X, t!("Remove from the menu"), move |cx| layout::remove(cx, kind, &off))),
            );
        }
    }
    if !any {
        list = list.child(div().px_2().py_3().text_sm().text_color(p.text_secondary).child(t!("Empty. Add something from the list beside it.")));
    }
    let shown: Vec<&Line> = apps.iter().filter(|a| !a.off).collect();
    list = list.child(div().h(px(1.)).my_1().bg(p.divider)).child(heading(p, t!("Other programs")));
    if shown.is_empty() {
        list = list.child(div().px_2().pb_2().text_xs().text_color(p.text_secondary).child(t!("Entries of other programs are listed here once you have right-clicked something they are for.")));
    }
    for (i, a) in shown.into_iter().enumerate() {
        let (pin, off, pinned) = (a.id.clone(), a.id.clone(), a.added);
        list = list.child(
            h_flex()
                .h(px(34.))
                .px_2()
                .gap_2()
                .items_center()
                .child(div().w(px(12.)))
                .child(picture(&a.icon))
                .child(words(p, &a.label, if pinned { t!("always in the menu") } else { "" }))
                .child(if pinned {
                    mini(("menu-app-pin", i), p, L::PinOff, t!("Not always in the menu itself"), move |cx| layout::put_back(cx, kind, &pin))
                } else {
                    mini(("menu-app-pin", i), p, L::Pin, t!("Always in the menu itself, first of the programs"), move |cx| layout::add(cx, kind, &pin))
                })
                .child(mini(("menu-app-x", i), p, L::X, t!("Remove from the menu"), move |cx| layout::remove(cx, kind, &off))),
        );
    }
    if !more_off {
        list = list.child(
            h_flex()
                .h(px(34.))
                .px_2()
                .gap_2()
                .items_center()
                .child(div().w(px(12.)))
                .child(picture(&MenuIcon::Lucide(L::Ellipsis)))
                .child(words(p, t!("Show more options"), t!("always last")))
                .child(mini("menu-more-x", p, L::X, t!("Remove from the menu"), move |cx| layout::remove(cx, kind, layout::MORE))),
        );
    }
    shell(p).child(list).into_any_element()
}

/// One thing that can be put in: the whole row is the button.
fn add_row(id: impl Into<ElementId>, p: &Palette, icon: &MenuIcon, label: &str, note: &str, run: impl Fn(&mut App) + 'static) -> AnyElement {
    h_flex()
        .id(id)
        .h(px(34.))
        .px_2()
        .gap_2()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .tab_index(0)
        .hover(|s| s.bg(p.hover))
        .child(picture(icon))
        .child(words(p, label, note))
        .child(Icon::new(L::Plus).size(px(14.)).flex_shrink_0().text_color(p.accent))
        .on_click(move |_, _, cx| run(cx))
        .into_any_element()
}

/// What can be put in the menu: what was taken out, then commands.
fn add_card(p: &Palette, kind: Kind, lines: &[Line], apps: &[Line], more_off: bool, cx: &mut App) -> AnyElement {
    let search = cx.try_global::<MenuUi>().and_then(|u| u.search.clone());
    let query = search.as_ref().map(|s| rf_core::entry::fold_case(s.read(cx).value().trim())).unwrap_or_default();
    let find: Vec<String> = query.split_whitespace().map(String::from).collect();
    let fits = |label: &str| {
        let label = rf_core::entry::fold_case(label);
        find.iter().all(|w| label.contains(w.as_str()))
    };
    let mut col = v_flex().p_2().gap_0p5().children(search.map(|s| Input::new(&s)));

    let mut gone: Vec<Line> = lines.iter().flat_map(|x| std::iter::once(x).chain(&x.kids)).chain(apps).filter(|x| x.off).cloned().collect();
    if more_off {
        gone.push(Line { id: layout::MORE.into(), label: t!("Show more options").into(), icon: MenuIcon::Lucide(L::Ellipsis), note: String::new(), off: true, added: false, kids: Vec::new() });
    }
    gone.retain(|x| fits(&x.label));
    if !gone.is_empty() {
        col = col.child(heading(p, t!("Removed")));
        for (i, x) in gone.into_iter().enumerate() {
            let id = x.id.clone();
            col = col.child(add_row(("menu-gone", i), p, &x.icon, &x.label, &x.note, move |cx| layout::restore(cx, kind, &id)));
        }
    }

    let commands = layout::addable(kind, &find, cx);
    let all = commands.len();
    let few = if find.is_empty() { FEW } else { usize::MAX };
    if all > 0 {
        col = col.child(heading(p, t!("Commands")));
    }
    for (i, c) in commands.into_iter().take(few).enumerate() {
        let label = if c.custom.is_empty() { crate::i18n::t(c.title) } else { c.custom };
        col = col.child(add_row(("menu-cmd", i), p, &MenuIcon::Lucide(c.icon), label, &c.shown_keys(), move |cx| layout::add_command(cx, kind, c)));
    }
    if all > few {
        col = col.child(div().px_2().py_1().text_xs().text_color(p.text_secondary).child(format!("{} {}", all - few, t!("more: type to find them"))));
    }
    if all == 0 && !find.is_empty() {
        col = col.child(div().px_2().py_2().text_sm().text_color(p.text_secondary).child(t!("Nothing with that name.")));
    }
    shell(p).child(col).into_any_element()
}

/// The two menus to choose from.
fn tabs(p: &Palette, now: Kind) -> AnyElement {
    let one = |kind: Kind, label: &'static str| {
        let on = kind == now;
        div()
            .id(label)
            .px_3()
            .h(px(28.))
            .flex()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .text_sm()
            .cursor_pointer()
            .tab_index(0)
            .when(on, |d| d.bg(p.pressed).font_weight(FontWeight::SEMIBOLD))
            .when(!on, |d| d.text_color(p.text_secondary).hover(|s| s.bg(p.hover)))
            .child(label)
            .on_click(move |_, _, cx| {
                cx.default_global::<MenuUi>().kind = kind;
                cx.refresh_windows();
            })
    };
    h_flex().gap_1().child(one(Kind::Items, t!("Files and folders"))).child(one(Kind::Background, t!("Empty space in a folder"))).into_any_element()
}

/// The editor.
pub fn page(p: &Palette, s: &Settings, cx: &mut App) -> Vec<AnyElement> {
    note_setting(t!("Right-click menu"), Some(t!("Remove, add and move the entries of the right-click menu, those of other programs too")));
    let kind = cx.default_global::<MenuUi>().kind;
    let (lines, apps) = (layout::lines(kind, cx), layout::apps(kind, cx));
    let more_off = kind.layout(&s.menu).hides(layout::MORE);
    vec![
        div()
            .text_sm()
            .text_color(p.text_secondary)
            .child(t!("This is your menu. Click x to remove an entry, drag it to move it, and click one beside it to add it. In the open menu, right-click an entry to remove it on the spot."))
            .into_any_element(),
        h_flex()
            .flex_wrap()
            .gap_2()
            .items_center()
            .child(tabs(p, kind))
            .child(
                h_flex()
                    .ml_auto()
                    .gap_2()
                    .child(button("menu-new", p, t!("New entry…"), |window, cx| crate::custom_actions_page::edit(None, window, cx)))
                    .child(button("menu-line", p, t!("Add a line"), move |_, cx| layout::add_divider(cx, kind)))
                    .child(button("menu-reset", p, t!("Reset"), move |_, cx| layout::reset(cx, kind))),
            )
            .into_any_element(),
        // (side by side; one under the other in a narrow window)
        h_flex()
            .flex_wrap()
            .items_start()
            .gap_3()
            .child(div().flex_1().min_w(px(300.)).child(menu_card(p, kind, &lines, &apps, more_off)))
            .child(div().flex_1().min_w(px(260.)).child(add_card(p, kind, &lines, &apps, more_off, cx)))
            .into_any_element(),
    ]
}
