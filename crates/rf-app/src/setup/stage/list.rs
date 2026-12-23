//! The file list of the small window (details, grid, columns, the Home page) and the preview pane.

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::model::{self, Dir, Item, Layout, Line};
use super::{Draw, click_blank, click_item, edit, hover_item, paint, ring};
use crate::setup::plan::Spot;
use crate::t;
use crate::theme;

/// The list as drawn and where its items are (their middle, from the list's top left corner), for the drawn pointer.
pub struct Listed {
    pub body: AnyElement,
    pub places: Vec<(String, f32, f32)>,
}

/// The first line shown: far enough that the wanted items are in view, then moved by the wheel.
fn first_line(wanted: &[usize], fit: usize, len: usize, scroll: i32) -> usize {
    let most = len.saturating_sub(fit.max(1));
    let base = match (wanted.iter().min(), wanted.iter().max()) {
        (Some(&lo), Some(&hi)) if hi + 1 >= fit => (hi + 2).saturating_sub(fit).min(lo),
        _ => 0,
    };
    (base as i64 + i64::from(scroll)).clamp(0, most as i64) as usize
}

fn wanted(d: &Draw, i: &Item) -> bool {
    d.sc.want.iter().any(|w| *w == i.name())
}

/// A hidden item's name is faint.
fn dim(i: &Item) -> f32 {
    if i.entry.is_hidden() { 0.6 } else { 1.0 }
}

/// The marks after a name: the secret lock, the tag's dot and git's letter.
fn marks(d: &Draw, i: &Item, git_column: bool, tag_column: bool, on_selection: bool) -> Vec<AnyElement> {
    let (p, s) = (&d.p, d.s);
    let mut v = Vec::new();
    if s.secret_marks && !i.entry.is_dir() && leaf_dev::secrets::looks_secret(i.name()).is_some() {
        v.push(Icon::new(L::Lock).size(px(10. * d.k)).flex_shrink_0().text_color(p.secret_mark).into_any_element());
    }
    if i.tagged && !tag_column {
        v.push(div().size(px(p.tag_dot * d.k)).flex_shrink_0().rounded_full().bg(crate::tags::color(0x2e9be0)).into_any_element());
    }
    if let Some(letter) = i.git.filter(|_| s.git_marks && !git_column) {
        let color: Hsla = rgb(if letter == "M" { 0xFF9F0A } else { 0x8E8E93 }).into();
        v.push(div().flex_shrink_0().px(px(2.)).text_size(px(d.fs(p.fs_xs))).font_weight(FontWeight::SEMIBOLD).text_color(p.mark_on_row(on_selection, color)).child(letter).into_any_element());
    }
    v
}

#[derive(Clone, PartialEq)]
enum Col {
    Tags,
    Git,
    Sync,
    Message,
    Author,
    CommitDate,
    Hash,
    Perms,
    Size,
    Modified,
    Created,
    Kind,
    Prop(String),
}

impl Col {
    fn head(&self) -> String {
        match self {
            Col::Tags => t!("File tag").into(),
            Col::Git => t!("Git status").into(),
            Col::Sync => t!("Sync status").into(),
            Col::Message => t!("Last commit message").into(),
            Col::Author => t!("Commit author").into(),
            Col::CommitDate => t!("Commit date").into(),
            Col::Hash => t!("Commit hash").into(),
            Col::Perms => t!("Permissions").into(),
            Col::Size => t!("Size").into(),
            Col::Modified => t!("Modified").into(),
            Col::Created => t!("Date created").into(),
            Col::Kind => t!("Type").into(),
            Col::Prop(n) => n.clone(),
        }
    }
}

/// The columns the settings ask for, in the header's order, with their widths as the real list stores them.
fn columns(d: &Draw) -> Vec<(Col, f32)> {
    let c = &d.s.columns;
    let [tags, git, sync] = c.extra_widths.map(f32::from);
    let [msg, author, date, hash] = c.git_widths.map(f32::from);
    let [modified, created, kind, size] = c.widths.map(f32::from);
    let mut v: Vec<(bool, Col, f32)> = vec![
        (c.tags, Col::Tags, tags),
        (c.git, Col::Git, git),
        (c.sync, Col::Sync, sync),
        (c.git_message, Col::Message, msg),
        (c.git_author, Col::Author, author),
        (c.git_date, Col::CommitDate, date),
        (c.git_hash, Col::Hash, hash),
        (c.permissions && (cfg!(unix) || d.points_at("columns")), Col::Perms, 150.),
        (c.size, Col::Size, size),
        (c.modified, Col::Modified, modified),
        (c.created, Col::Created, created),
        (c.kind, Col::Kind, kind),
    ];
    for p in &c.properties {
        let (name, width) = p.split_once(':').unwrap_or((p, "120"));
        v.push((true, Col::Prop(name.rsplit('.').next().unwrap_or(name).to_string()), width.parse().unwrap_or(120.)));
    }
    v.into_iter().filter(|(on, ..)| *on).map(|(_, c, w)| (c, w)).collect()
}

pub fn list(d: &Draw, dir: Dir, w: f32, h: f32, second: bool) -> Listed {
    let p = &d.p;
    let hidden = d.s.show_hidden || d.sc.show_hidden;
    let query = if second { "" } else { d.shot.query.as_str() };
    if dir == Dir::Home {
        return home(d, w);
    }
    let items = model::visible(dir, d.s, query, hidden, d.now);
    let layout = if second { model::layout_of(d.s, dir) } else { d.sc.layout.unwrap_or_else(|| model::layout_of(d.s, dir)) };
    if items.is_empty() {
        let body = div().size_full().flex().items_center().justify_center().text_size(px(d.fs(p.fs))).text_color(p.text_tertiary).child(t!("This folder is empty"));
        return Listed { body: body.into_any_element(), places: Vec::new() };
    }
    match layout {
        Layout::Details => details(d, items, w, h, second),
        Layout::Grid => grid(d, items, w, h, second),
        Layout::Columns => miller(d, dir, items, w, h),
    }
}

/// A row or a tile that answers the pointer.
fn alive(d: &Draw, el: Stateful<Div>, i: &Item) -> Stateful<Div> {
    if !d.live {
        return el;
    }
    let (name, opens, b) = (i.name().to_string(), i.opens, d.behave);
    let hovered = name.clone();
    el.on_hover(move |on, window, cx| hover_item(window, cx, &hovered, *on, b))
        .on_click(move |ev, window, cx| click_item(window, cx, &name, opens, b, ev.click_count(), ev.modifiers().control || ev.modifiers().platform))
}

/// The empty room under a list: a double click there may go up.
fn blank(d: &Draw, second: bool) -> AnyElement {
    let b = d.behave;
    div()
        .id(("st-blank", usize::from(second)))
        .flex_1()
        .min_h(px(8.))
        .w_full()
        .when(d.live, |el| el.on_click(move |ev, window, cx| click_blank(window, cx, b, ev.click_count())))
        .into_any_element()
}

fn details(d: &Draw, items: Vec<Item>, w: f32, h: f32, second: bool) -> Listed {
    let (p, s, k) = (&d.p, d.s, d.k);
    let roomy = d.sc.roomy;
    let mut cols = columns(d);
    let scale = 0.72 * k * d.t / d.k;
    let name_min = if roomy { 96. } else { 116. * k };
    let gutter = if s.show_scrollbar { 9. } else { 2. };
    let room = (w - name_min - 12. - gutter).max(40.);
    for c in &mut cols {
        c.1 *= scale;
    }
    let mut sum: f32 = cols.iter().map(|c| c.1).sum();
    // every column is to be seen while the columns are being chosen; otherwise the last ones give way, as in a narrow window
    let mut squeeze = 1.0;
    if sum > room && roomy {
        squeeze = room / sum;
        for c in &mut cols {
            c.1 *= squeeze;
        }
        sum = room;
    }
    while sum > room && !cols.is_empty() {
        // (the column the setting is about stays)
        let kept = if d.spot_is(Spot::Dates) { Col::Modified } else { Col::Size };
        let at = cols.iter().rposition(|c| c.0 != kept).unwrap_or(0);
        sum -= cols.remove(at).1;
    }
    let name_w = match s.columns.name_width {
        0 => w - sum - 8. - gutter,
        n => (f32::from(n) * scale).clamp(name_min, (w - sum - 8. - gutter).max(name_min)),
    };
    let small = if squeeze < 0.85 { 0.88 } else { 1.0 };
    let fs = d.fs(p.fs) * small;
    let fs_cell = d.fs(p.fs_small - 0.5) * small;
    let hh = (p.header_h * k * 0.9).max(d.fs(p.fs_xs) + 6.);
    let rh = (p.row_height * k * 0.9 * d.t / d.k).max(fs + 5.);
    let iso = p.date_style == "iso";
    let mono = p.mono_numbers && !p.font_mono.is_empty();

    // the heading
    let arrow = if s.default_sort_desc { L::ChevronDown } else { L::ChevronUp };
    let head = |label: String, width: f32, key: Option<rf_core::SortKey>, right: bool| {
        let active = key.is_some_and(|k| model::sorts(s, k));
        h_flex()
            .w(px(width))
            .flex_shrink_0()
            .h_full()
            .px(px(5.))
            .gap(px(3.))
            .items_center()
            .overflow_hidden()
            .when(right, |el| el.justify_end())
            .text_color(if active { p.text_secondary } else { p.text_tertiary })
            .when(active, |el| el.font_weight(FontWeight::SEMIBOLD))
            .child(div().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().child(label))
            .when(active, |el| el.child(Icon::new(arrow).size(px(10. * k)).flex_shrink_0()))
    };
    let filled = p.header_fill.a > 0. && !p.header_rules;
    let header = h_flex()
        .relative()
        .h(px(hh))
        .flex_shrink_0()
        .w_full()
        .pl(px(4.))
        .overflow_hidden()
        .text_size(px(d.fs(p.fs_xs) * small))
        .when(filled, |el| el.bg(p.header_fill).rounded(px(p.control_radius)))
        .when(!filled, |el| el.border_b_1().border_color(p.border))
        .when(p.header_rules && p.header_fill.a > 0., |el| el.bg(p.header_fill))
        .child(head(t!("Name").into(), name_w, Some(rf_core::SortKey::Name), false).pl(px(26. * k)))
        .children(cols.iter().map(|(c, width)| {
            let key = match c {
                Col::Size => Some(rf_core::SortKey::Size),
                Col::Modified => Some(rf_core::SortKey::Modified),
                Col::Created => Some(rf_core::SortKey::Created),
                Col::Kind => Some(rf_core::SortKey::Type),
                Col::Tags => Some(rf_core::SortKey::Tag),
                _ => None,
            };
            head(c.head(), *width, key, *c == Col::Size)
        }))
        .children(d.spot_is(Spot::Columns).then(|| ring(p)));

    let lines = model::lines(items, &s.default_group, d.now);
    let fit = ((h - hh - 2.) / rh).floor().max(1.0) as usize;
    let marked: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| matches!(l, Line::Item(i) if wanted(d, i))).map(|(n, _)| n).collect();
    let first = first_line(&marked, fit, lines.len(), if second { 0 } else { d.shot.scroll });
    let total = lines.len();
    let mut places = Vec::new();
    let mut rows: Vec<AnyElement> = Vec::new();
    for (row, line) in lines.into_iter().skip(first).take(fit).enumerate() {
        let i = match line {
            Line::Heading(text) => {
                rows.push(
                    h_flex()
                        .h(px(rh))
                        .flex_shrink_0()
                        .px(px(6.))
                        .gap(px(6.))
                        .items_end()
                        .pb(px(2.))
                        .text_size(px(d.fs(p.fs_xs)))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_secondary)
                        .child(Icon::new(L::ChevronDown).size(px(10. * k)))
                        .child(text)
                        .child(div().flex_1().mb(px(5.)).h(px(1.)).bg(p.divider))
                        .into_any_element(),
                );
                continue;
            }
            Line::Item(i) => i,
        };
        let selected = !second && d.shot.is_selected(i.name());
        let rp = if selected { p.on_row_selection() } else { *p };
        let cat = crate::icons::category(&i.entry);
        let color = rp.mark_on_row(selected, paint::kind_tint(cat, p));
        places.push((i.name().to_string(), (name_w * 0.45).min(130.), hh + 2. + row as f32 * rh + rh / 2.));
        let boxed = !second && s.show_checkboxes;
        let checked = selected && s.show_checkboxes;
        // fresh changes are tinted in steps as they age
        let fresh = s.fresh_tint && d.now - i.entry.modified_ms < 10 * 60_000;
        let pointed = !second && d.shot.hover.as_deref() == Some(i.name());
        let name_cell = h_flex()
            .w(px(name_w))
            .flex_shrink_0()
            .px(px(5.))
            .gap(px(6. * k))
            .items_center()
            .overflow_hidden()
            .when(boxed, |el| {
                let shown = checked || pointed || !d.sc.checkboxes.is_empty();
                el.child(
                    div()
                        .size(px(12. * k))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(3.))
                        .border_1()
                        .when(checked, |el| el.bg(p.accent).border_color(p.accent).child(Icon::new(L::Check).size(px(9. * k)).text_color(p.accent_text)))
                        .when(!checked, |el| el.border_color(p.text_tertiary))
                        .when(!shown, |el| el.invisible()),
                )
            })
            .child(paint::marked_icon(&i, s, (15. * k * d.t / d.k).min(rh - 2.), color))
            .child(
                div()
                    .min_w_0()
                    .flex_shrink(1.)
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .when(p.name_weight != 400., |el| el.font_weight(FontWeight(p.name_weight)))
                    .opacity(dim(&i))
                    .child(model::shown_name(&i.entry, s.show_extensions).to_string()),
            )
            .children(marks(d, &i, cols.iter().any(|c| c.0 == Col::Git), cols.iter().any(|c| c.0 == Col::Tags), selected));
        let cells = cols.iter().map(|(c, width)| {
            let cell = div().w(px(*width)).flex_shrink_0().px(px(5.)).text_size(px(fs_cell)).text_color(rp.text_secondary).whitespace_nowrap().overflow_hidden().text_ellipsis();
            let date = |ms: i64| model::date_text(ms, s.date_format, iso, d.now);
            let committed = i.git != Some("?") && !i.ignored;
            match c {
                Col::Tags => cell.child(if i.tagged { "Travel".into() } else { String::new() }),
                Col::Git => cell.child(match i.git {
                    Some("M") => t!("Modified"),
                    Some(_) => t!("Untracked"),
                    None if i.ignored => t!("Ignored"),
                    None => "",
                }),
                Col::Sync => cell.child(if i.synced { t!("Always keep on this device") } else { t!("Available on this device") }),
                Col::Message => cell.child(if committed { "Plan the route" } else { "" }),
                Col::Author => cell.child(if committed { "user" } else { "" }),
                Col::CommitDate => cell.child(if committed { date(d.now - 3 * 86_400_000) } else { String::new() }),
                Col::Hash => cell.child(if committed { "3f2a9c1" } else { "" }),
                Col::Perms => cell.child(if i.entry.is_dir() { "rwxr-xr-x  user" } else { "rw-r--r--  user" }),
                Col::Size => {
                    let text = if !i.entry.is_dir() {
                        model::size_text(i.entry.size, s.decimal_sizes)
                    } else if s.calculate_folder_sizes || d.sc.folder_sizes {
                        model::size_text(if s.folder_size_on_disk { i.disk_bytes } else { i.dir_bytes }, s.decimal_sizes)
                    } else {
                        crate::i18n::items(i.children as usize)
                    };
                    cell.flex().justify_end().when(mono, |el| el.font_family(p.font_mono)).child(text)
                }
                Col::Modified => cell.when(mono, |el| el.font_family(p.font_mono)).child(date(i.entry.modified_ms)),
                Col::Created => cell.when(mono, |el| el.font_family(p.font_mono)).child(date(i.entry.created_ms)),
                Col::Kind => cell.child(crate::icons::type_label(&i.entry)),
                Col::Prop(_) => cell.child("\u{2013}"),
            }
        });
        let striped = !selected && p.stripe.a > 0. && row % 2 == 1;
        let el = h_flex()
            .id((if second { "st-row2" } else { "st-row" }, row))
            .relative()
            .h(px(rh))
            .flex_shrink_0()
            .w_full()
            .pl(px(4.))
            .rounded(px(p.row_radius))
            .items_center()
            .text_size(px(fs))
            .text_color(rp.text)
            .when(striped, |el| el.bg(p.stripe))
            .when(!selected && fresh, |el| el.bg(p.fresh_tint))
            .when(pointed && !selected, |el| el.bg(p.hover))
            .when(d.live && !selected, |el| el.hover(|s| s.bg(p.hover)))
            .when(selected, |el| el.bg(p.row_selection).child(theme::selection_pill(p)))
            .when(selected && p.selection_border.a > 0., |el| el.border_1().border_color(p.selection_border))
            .child(name_cell)
            .children(cells);
        rows.push(alive(d, el, &i).into_any_element());
    }

    // rings round one column of the list
    let col_x = |wanted: &Col| {
        let mut x = 4. + name_w;
        for (c, width) in &cols {
            if c == wanted {
                return Some((x, *width));
            }
            x += width;
        }
        None
    };
    let band = |x: f32, width: f32| ring(p).left(px(x)).w(px(width)).right_auto();
    let ring_at = match d.spot {
        Some(Spot::Names) => Some(band(1., name_w + 4.)),
        Some(Spot::Icons) => Some(band(if s.show_checkboxes { 4. + 18. * k } else { 4. }, 24. * k)),
        Some(Spot::Dates) => col_x(&Col::Modified).or_else(|| col_x(&Col::Created)).map(|(x, width)| band(x, width)),
        Some(Spot::Sizes) => col_x(&Col::Size).map(|(x, width)| band(x, width)),
        _ => None,
    };
    let bar = s.show_scrollbar.then(|| {
        let track = h - hh - 6.;
        let part = (fit as f32 / total.max(1) as f32).min(1.0);
        let len = (track * part).max(18.);
        let at = if total > fit { first as f32 / (total - fit) as f32 } else { 0. };
        div()
            .absolute()
            .right(px(2.))
            .top(px(hh + 3. + at * (track - len)))
            .w(px(5.))
            .h(px(len))
            .rounded_full()
            .bg(p.text_tertiary.opacity(0.55))
            .children(d.spot_is(Spot::Scrollbar).then(|| ring(p).left(px(-3.)).right(px(-2.)).top(px(-2.)).bottom(px(-2.))))
    });
    let body = v_flex()
        .relative()
        .size_full()
        .overflow_hidden()
        .child(header)
        .child(v_flex().flex_1().min_h_0().pt(px(2.)).pr(px(gutter)).children(rows).child(blank(d, second)))
        .children(bar)
        .children(ring_at);
    Listed { body: body.into_any_element(), places }
}

fn grid(d: &Draw, items: Vec<Item>, w: f32, h: f32, second: bool) -> Listed {
    let (p, s, k) = (&d.p, d.s, d.k);
    let tw = (96. * k).min(w - 16.);
    let cols = (((w - 12.) / (tw + 6.)).floor() as usize).max(1);
    let fs = d.fs(p.fs_small - 0.5);
    let (pw, ph) = (tw - 10., ((tw - 10.) * 0.72).round());
    let th = ph + fs * 2.9 + 14.;
    let gh = fs + 10.;
    // rows of tiles, a heading line between the groups
    let mut rows: Vec<(Option<String>, Vec<Item>)> = Vec::new();
    for line in model::lines(items, &s.default_group, d.now) {
        match line {
            Line::Heading(text) => rows.push((Some(text), Vec::new())),
            Line::Item(i) => match rows.last_mut() {
                Some((None, row)) if row.len() < cols => row.push(i),
                _ => rows.push((None, vec![i])),
            },
        }
    }
    let fit = (((h - 8.) / (th + 4.)).floor() as usize).max(1);
    let marked: Vec<usize> = rows.iter().enumerate().filter(|(_, (_, r))| r.iter().any(|i| wanted(d, i))).map(|(n, _)| n).collect();
    let first = first_line(&marked, fit, rows.len(), if second { 0 } else { d.shot.scroll });
    let mut places = Vec::new();
    let mut y = 4.;
    let mut out: Vec<AnyElement> = Vec::new();
    let mut n = 0usize;
    for (heading, row) in rows.into_iter().skip(first) {
        if y > h {
            break;
        }
        if let Some(text) = heading {
            out.push(div().h(px(gh)).flex_shrink_0().px(px(4.)).text_size(px(d.fs(p.fs_xs))).font_weight(FontWeight::SEMIBOLD).text_color(p.text_secondary).child(text).into_any_element());
            y += gh;
            continue;
        }
        let mut line = h_flex().h(px(th)).flex_shrink_0().gap(px(6.)).items_start();
        for (at, i) in row.into_iter().enumerate() {
            n += 1;
            let selected = !second && d.shot.is_selected(i.name());
            let rp = if selected { p.on_row_selection() } else { *p };
            let cat = crate::icons::category(&i.entry);
            let thumb = s.show_thumbnails && matches!(cat, crate::icons::Category::Image | crate::icons::Category::Video);
            places.push((i.name().to_string(), 6. + at as f32 * (tw + 6.) + tw / 2., y + ph / 2.));
            let picture = if thumb {
                paint::photo(i.name(), pw, ph, (p.tile_radius * 0.66).round())
                    .when(cat == crate::icons::Category::Video, |el| {
                        el.child(div().absolute().right(px(3.)).bottom(px(3.)).px(px(3.)).rounded(px(3.)).bg(black().opacity(0.6)).text_color(white()).text_size(px(d.fs(p.fs_xs - 2.))).child("0:42"))
                    })
                    .into_any_element()
            } else {
                div()
                    .w(px(pw))
                    .h(px(ph))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(p.tile_radius * 0.66))
                    .bg(p.tile_bg)
                    .child(paint::marked_icon(&i, s, ph * 0.55, paint::kind_tint(cat, p)))
                    .into_any_element()
            };
            let under = if i.entry.is_dir() { crate::i18n::items(i.children as usize) } else { model::size_text(i.entry.size, s.decimal_sizes) };
            let pointed = !second && d.shot.hover.as_deref() == Some(i.name());
            let el = v_flex()
                .id((if second { "st-tile2" } else { "st-tile" }, n))
                .relative()
                .w(px(tw))
                .h(px(th))
                .p(px(5.))
                .gap(px(2.))
                .items_center()
                .overflow_hidden()
                .rounded(px(p.tile_radius))
                .text_size(px(fs))
                .text_color(rp.text)
                .when(pointed && !selected, |el| el.bg(p.hover))
                .when(d.live && !selected, |el| el.hover(|s| s.bg(p.hover)))
                .when(selected, |el| el.bg(p.row_selection))
                .when(selected && p.selection_border.a > 0., |el| el.border_1().border_color(p.selection_border))
                .child(div().relative().child(picture))
                .child(
                    h_flex()
                        .max_w_full()
                        .gap(px(2.))
                        .opacity(dim(&i))
                        .child(div().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().child(model::shown_name(&i.entry, s.show_extensions).to_string()))
                        .children(marks(d, &i, false, false, selected)),
                )
                .child(div().text_size(px(d.fs(p.fs_xs - 1.))).text_color(rp.text_secondary).child(under));
            line = line.child(alive(d, el, &i));
        }
        out.push(line.into_any_element());
        y += th + 4.;
    }
    let body = v_flex()
        .relative()
        .size_full()
        .overflow_hidden()
        .child(v_flex().flex_1().min_h_0().overflow_hidden().px(px(6.)).pt(px(4.)).gap(px(4.)).children(out).child(blank(d, second)))
        .when(s.show_scrollbar, |el| {
            el.child(
                div()
                    .absolute()
                    .right(px(2.))
                    .top(px(4.))
                    .w(px(5.))
                    .h(px((h * 0.6).max(18.)))
                    .rounded_full()
                    .bg(p.text_tertiary.opacity(0.55))
                    .children(d.spot_is(Spot::Scrollbar).then(|| ring(p).left(px(-3.)).right(px(-2.)))),
            )
        });
    Listed { body: body.into_any_element(), places }
}

fn miller(d: &Draw, dir: Dir, items: Vec<Item>, w: f32, h: f32) -> Listed {
    let (p, s, k) = (&d.p, d.s, d.k);
    let fs = d.fs(p.fs - 0.5);
    let rh = (24. * k * d.t / d.k).max(fs + 5.);
    let fit = (((h - 8.) / rh).floor() as usize).max(1);
    let hidden = s.show_hidden || d.sc.show_hidden;
    let parent = dir.parent().filter(|_| w > 340.);
    let next = items.iter().find(|i| d.shot.is_selected(i.name())).and_then(|i| i.opens);
    let count = 1 + usize::from(parent.is_some()) + usize::from(next.is_some() || w > 340.);
    let cw = w / count as f32;
    let mut places = Vec::new();
    let mut column = |items: Vec<Item>, at: usize, current: bool, open: Option<Dir>| {
        let marked: Vec<usize> = items.iter().enumerate().filter(|(_, i)| current && wanted(d, i)).map(|(n, _)| n).collect();
        let first = first_line(&marked, fit, items.len(), if current { d.shot.scroll } else { 0 });
        let rows: Vec<AnyElement> = items
            .into_iter()
            .skip(first)
            .take(fit)
            .enumerate()
            .map(|(row, i)| {
                let selected = if current { d.shot.is_selected(i.name()) } else { open.is_some() && i.opens == open };
                let cat = crate::icons::category(&i.entry);
                if current {
                    places.push((i.name().to_string(), at as f32 * cw + cw / 2., 4. + row as f32 * rh + rh / 2.));
                }
                let pointed = current && d.shot.hover.as_deref() == Some(i.name());
                let el = h_flex()
                    .id(("st-col", at * 100 + row))
                    .relative()
                    .h(px(rh))
                    .flex_shrink_0()
                    .w_full()
                    .px(px(6.))
                    .gap(px(6.))
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .text_size(px(fs))
                    .when(pointed && !selected, |el| el.bg(p.hover))
                    .when(selected, |el| el.bg(p.selection).child(theme::selection_pill(p)))
                    .child(paint::marked_icon(&i, s, 14. * k, paint::kind_tint(cat, p)))
                    .child(div().flex_1().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().opacity(dim(&i)).child(model::shown_name(&i.entry, s.show_extensions).to_string()))
                    .children(marks(d, &i, false, false, false))
                    .when(i.entry.is_dir(), |el| el.child(Icon::new(L::ChevronRight).size(px(10. * k)).flex_shrink_0().text_color(p.text_tertiary)));
                if current { alive(d, el, &i).into_any_element() } else { el.into_any_element() }
            })
            .collect();
        v_flex().w(px(cw)).flex_shrink_0().h_full().overflow_hidden().p(px(4.)).border_r_1().border_color(p.divider).children(rows).when(current, |el| el.child(blank(d, false))).into_any_element()
    };
    let mut strip: Vec<AnyElement> = Vec::new();
    let mut at = 0;
    if let Some(up) = parent {
        strip.push(column(model::visible(up, s, "", hidden, d.now), at, false, Some(dir)));
        at += 1;
    }
    strip.push(column(items, at, true, None));
    if let Some(n) = next {
        strip.push(column(model::visible(n, s, "", hidden, d.now), at + 1, false, None));
    }
    let body = h_flex().size_full().items_start().overflow_hidden().children(strip);
    Listed { body: body.into_any_element(), places }
}

/// The Home page a new tab may open.
fn home(d: &Draw, w: f32) -> Listed {
    let (p, s, k) = (&d.p, d.s, d.k);
    let fs = d.fs(p.fs);
    let names = if cfg!(windows) { ["System (C:)", "Games (D:)", "USB Drive (E:)"] } else { ["System", "Games", "USB Drive"] };
    let tiles = names
        .iter()
        .zip(["C", "D", "E"])
        .filter(|(_, l)| !s.hidden_drives.iter().any(|h| h.eq_ignore_ascii_case(l)))
        .map(|(name, _)| {
            h_flex()
                .w(px((150. * k).min(w - 24.)))
                .p(px(8.))
                .gap(px(8.))
                .items_center()
                .rounded(px(p.tile_radius))
                .bg(p.tile_bg)
                .border_1()
                .border_color(p.border)
                .child(Icon::new(L::HardDrive).size(px(18. * k)).text_color(p.accent))
                .child(div().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().child(*name))
        });
    let body = v_flex()
        .size_full()
        .overflow_hidden()
        .p(px(12.))
        .gap(px(8.))
        .text_size(px(fs))
        .child(div().font_weight(FontWeight::SEMIBOLD).child(t!("Drives")))
        .child(h_flex().flex_wrap().gap(px(8.)).children(tiles));
    Listed { body: body.into_any_element(), places: Vec::new() }
}

/// The preview pane of the item in focus; `bottom`: across under the list.
pub fn preview(d: &Draw, w: f32, h: f32, bottom: bool) -> AnyElement {
    let (p, s, k) = (&d.p, d.s, d.k);
    let dir = d.shot.dir();
    let items = model::visible(dir, s, "", s.show_hidden || d.sc.show_hidden, d.now);
    let item = d.shot.selected.last().and_then(|n| items.iter().find(|i| i.name() == n));
    let fs = d.fs(p.fs_small - 0.5);
    let frame = |el: Div| el.relative().size_full().overflow_hidden().children(d.spot_is(Spot::PreviewPane).then(|| ring(p))).into_any_element();
    let Some(i) = item else {
        return frame(div().flex().items_center().justify_center().child(Icon::new(if bottom { L::PanelBottom } else { L::PanelRight }).size(px(28. * k)).text_color(p.text_tertiary)));
    };
    let cat = crate::icons::category(&i.entry);
    let details = s.preview_details;
    let (vw, vh) = if bottom {
        (((h - 16.) * 1.4).min(w * 0.45), h - 16.)
    } else {
        (w - 16., if details { ((w - 16.) * 0.75).min(h * 0.45) } else { h - fs * 2. - 26. })
    };
    let (vw, vh) = (vw.max(24.), vh.max(24.));
    let visual = if matches!(cat, crate::icons::Category::Image | crate::icons::Category::Video) && s.show_thumbnails {
        paint::photo(i.name(), vw, vh, 5.).into_any_element()
    } else if matches!(cat, crate::icons::Category::Text) {
        v_flex()
            .w(px(vw))
            .h(px(vh))
            .p(px(7.))
            .gap(px(2.))
            .overflow_hidden()
            .rounded(px(5.))
            .bg(p.tile_bg)
            .text_size(px(d.fs(p.fs_xs - 1.)))
            .when(!p.font_mono.is_empty(), |el| el.font_family(p.font_mono))
            .children(["# Trip notes", "", "Ferry at 08:40", "- hike the ridge", "- old town market", "- pack the charger"].map(|l| div().h(px(fs + 1.)).whitespace_nowrap().child(l)))
            .into_any_element()
    } else {
        div().w(px(vw)).h(px(vh)).flex().items_center().justify_center().child(paint::icon(i, s, vh.min(vw) * 0.55, paint::kind_tint(cat, p))).into_any_element()
    };
    let title = div().w_full().flex_shrink_0().whitespace_nowrap().overflow_hidden().text_ellipsis().text_size(px(d.fs(p.fs))).font_weight(FontWeight::SEMIBOLD).child(model::shown_name(&i.entry, s.show_extensions).to_string());
    let rows = details.then(|| {
        let size = if i.entry.is_dir() { crate::i18n::items(i.children as usize) } else { model::size_text(i.entry.size, s.decimal_sizes) };
        let when = model::date_text(i.entry.modified_ms, s.date_format, p.date_style == "iso", d.now);
        v_flex()
            .min_w_0()
            .flex_1()
            .overflow_hidden()
            .gap(px(3.))
            .pt(px(5.))
            .when(!bottom, |el| el.border_t_1().border_color(p.divider))
            .text_size(px(fs))
            .children([(t!("Type"), crate::icons::type_label(&i.entry)), (t!("Size"), size), (t!("Modified"), when), (t!("Location"), dir.path_text())].map(|(label, value)| {
                h_flex()
                    .gap(px(6.))
                    .child(div().w(px(52. * k)).flex_shrink_0().text_color(p.text_tertiary).child(label))
                    .child(div().flex_1().min_w_0().whitespace_nowrap().overflow_hidden().text_ellipsis().child(value))
            }))
    });
    frame(if bottom {
        h_flex()
            .p(px(8.))
            .gap(px(10.))
            .items_start()
            .child(div().flex_shrink_0().child(visual))
            .child(v_flex().flex_1().min_w_0().h_full().overflow_hidden().child(title).children(rows))
    } else {
        v_flex().p(px(8.)).gap(px(6.)).child(title).child(visual).children(rows)
    })
}

/// The strip that stands over the list while typing filters it.
pub fn filter_strip(d: &Draw, h: f32) -> AnyElement {
    let p = &d.p;
    h_flex()
        .id("st-filter")
        .h(px(h))
        .flex_shrink_0()
        .px(px(8.))
        .gap(px(6.))
        .items_center()
        .border_b_1()
        .border_color(p.divider)
        .text_size(px(d.fs(p.fs_small)))
        .child(Icon::new(L::ListFilter).size(px(12. * d.k)).text_color(p.accent))
        .child(div().flex_1().min_w_0().whitespace_nowrap().overflow_hidden().child(d.shot.query.clone()))
        .child(
            div()
                .id("st-filter-x")
                .px(px(3.))
                .child(Icon::new(L::X).size(px(11. * d.k)).text_color(p.text_secondary))
                .when(d.live, |el| el.on_click(|_, window, cx| edit(window, cx, |l| l.query.clear()))),
        )
        .into_any_element()
}
