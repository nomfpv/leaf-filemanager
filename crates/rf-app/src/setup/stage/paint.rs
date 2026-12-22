//! The painted things of the preview: the made-up desktop behind the small window as the chosen material lets it through, small
//! made-up photos, and the icon of an item as `system_icons` and `icon_pack` draw it. All of it is shapes; no file is read but an
//! installed icon pack's own, once.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::model::Item;
use crate::icons::{self, Category};
use crate::settings::{BackdropPref, Settings};
use crate::theme::Palette;

fn col(c: u32) -> Hsla {
    rgb(c).into()
}

/// The soft shapes of the desktop picture: centre and size as fractions of the whole box, and the colour.
const BLOBS: [(f32, f32, f32, u32); 6] =
    [(0.10, 0.18, 0.42, 0x3f8f6b), (0.62, 0.04, 0.30, 0xd98a3d), (0.93, 0.36, 0.44, 0x2f6fb3), (0.34, 0.70, 0.36, 0x8a4fb0), (0.74, 0.86, 0.40, 0x2b9a9a), (0.02, 0.95, 0.34, 0xc0495c)];

/// How the desktop is seen: the softness of its edges in px and how much of its colour is left.
fn blobs(w: f32, h: f32, ox: f32, oy: f32, blur: f32, sat: f32, alpha: f32) -> impl Iterator<Item = Div> {
    BLOBS.iter().map(move |&(x, y, d, c)| {
        let mut color = col(c);
        color.s = (color.s * sat).min(1.0);
        color.a = alpha;
        // (a wide blur spreads a shape: it is drawn smaller and the shadow fills the rest)
        let size = (d * w.max(h) - blur).max(8.0);
        div()
            .absolute()
            .left(px(x * w - size / 2.0 - ox))
            .top(px(y * h - size / 2.0 - oy))
            .size(px(size))
            .rounded_full()
            .map(|el| if blur > 1.0 { el.shadow(vec![BoxShadow::new(px(0.), px(0.), color).blur_radius(px(blur))]) } else { el.bg(color) })
    })
}

/// The sharp desktop, filling the box of `w` x `h`.
pub fn desktop(w: f32, h: f32, dark: bool) -> Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .overflow_hidden()
        .bg(col(if dark { 0x10202c } else { 0xbcd3df }))
        .children(blobs(w, h, 0., 0., 0., 1.0, 0.92))
}

/// What of the desktop comes through under a window at (`ox`, `oy`): the material's own picture, under the palette's veil.
/// `None`: nothing does.
pub fn through(material: BackdropPref, s: &Settings, p: &Palette, w: f32, h: f32, ox: f32, oy: f32) -> Option<Div> {
    let base = || div().absolute().top_0().left_0().size_full().overflow_hidden().bg(p.solid_window.opacity(1.0));
    let tone = if p.dark { col(0x000000) } else { col(0xffffff) };
    Some(match material {
        BackdropPref::Acrylic => base().children(blobs(w, h, ox, oy, 70., 1.0, 0.75)),
        // Mica takes only the desktop's tone; Mica Alt more of its colour
        BackdropPref::Mica => base().children(blobs(w, h, ox, oy, 160., 0.6, 0.16)),
        BackdropPref::MicaAlt => base().children(blobs(w, h, ox, oy, 130., 1.0, 0.36)),
        BackdropPref::Glass => {
            let (frost, tint, sat) = (f32::from(s.hg_frost.min(100)), f32::from(s.hg_tint.min(100)), f32::from(s.hg_saturation.min(100)));
            base()
                .bg(col(if p.dark { 0x10202c } else { 0xbcd3df }))
                .children(blobs(w, h, ox, oy, frost * 0.9, sat / 50.0, 0.92))
                .child(div().absolute().top_0().left_0().size_full().bg(tone.opacity(tint / 100.0 * 0.7)))
        }
        BackdropPref::Solid | BackdropPref::Theme => return None,
    })
}

/// A made-up photo of `w` x `h`, the same for the same name.
pub fn photo(name: &str, w: f32, h: f32, radius: f32) -> Div {
    let n = name.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b)));
    const SKIES: [(u32, u32); 5] = [(0x3b4a8c, 0xf0a060), (0x5aa7d8, 0xd7eef5), (0x233a5e, 0x7fa8c9), (0xe98a6b, 0xf6d59a), (0x6fb7c9, 0xeef3d8)];
    const LAND: [(u32, u32); 5] = [(0x2a2142, 0x17122b), (0x4f8a4a, 0x2f6238), (0x39596b, 0x1d3442), (0x9a6a45, 0x5e3d2c), (0x2f7f86, 0x1b4f58)];
    let (top, low) = SKIES[(n % 5) as usize];
    let (far, near) = LAND[(n % 5) as usize];
    let at = |v: u32| (v % 100) as f32 / 100.0;
    let sun = w.min(h) * 0.24;
    let hill = |x: f32, y: f32, d: f32, c: u32| div().absolute().left(px(x * w - d / 2.0)).top(px(y * h)).size(px(d)).rounded_full().bg(col(c));
    div()
        .relative()
        .flex_shrink_0()
        .w(px(w))
        .h(px(h))
        .overflow_hidden()
        .rounded(px(radius))
        .bg(linear_gradient(180., linear_color_stop(col(top), 0.), linear_color_stop(col(low), 0.8)))
        .child(div().absolute().left(px(at(n >> 3) * (w - sun))).top(px(h * 0.14)).size(px(sun)).rounded_full().bg(col(0xfff1c4)))
        .child(hill(0.2 + at(n >> 7) * 0.2, 0.62, w * 0.9, far))
        .child(hill(0.75, 0.70, w * 0.8, far))
        .child(hill(0.4 + at(n >> 11) * 0.3, 0.80, w * 1.3, near))
}

/// A file or a folder as the system draws it: the colourful kind.
fn system_icon(cat: Category, size: f32) -> Div {
    let s = size / 16.0;
    let box_ = div().relative().flex_shrink_0().size(px(size));
    let part = |x: f32, y: f32, w: f32, h: f32, c: u32| div().absolute().left(px(x * s)).top(px(y * s)).w(px(w * s)).h(px(h * s)).bg(col(c)).rounded(px(s));
    if cat == Category::Folder {
        return box_.child(part(1., 2.5, 7., 4., 0xd99a1e)).child(part(1., 4., 14., 9.5, 0xe9ab2c)).child(part(1., 6., 14., 7.5, 0xffd45a));
    }
    let band = match cat {
        Category::Image => 0x2e9be0,
        Category::Video => 0x7b4fd0,
        Category::Audio => 0xd0508a,
        Category::Archive => 0xc58a22,
        Category::Spreadsheet => 0x1f8a4c,
        Category::Pdf => 0xd0392b,
        Category::Document => 0x2b64c0,
        Category::Code => 0x4a5568,
        Category::Executable => 0x2b88c9,
        Category::Text | Category::Other | Category::Folder => 0x9aa3ad,
    };
    box_.child(part(3., 1., 10., 14., 0xf7f8fa).border_1().border_color(col(0xb9c0c9))).child(part(4.5, 8.5, 7., 4.5, band)).child(part(4.5, 4., 6., 1., 0xa7b0ba)).child(part(4.5, 6., 4.5, 1., 0xa7b0ba))
}

/// An icon pack's picture for an item, drawn once per picture, size and colour.
fn pack_picture(id: &str, i: &Item, size: u32, tint: Hsla) -> Option<Arc<RenderImage>> {
    type Key = (String, String, u32, [u8; 3]);
    static CACHE: parking_lot::Mutex<Option<HashMap<Key, Option<Arc<RenderImage>>>>> = parking_lot::Mutex::new(None);
    let pack = crate::icon_pack::get(id)?;
    let file = pack.file_for(&i.entry)?;
    let c = Rgba::from(tint);
    let rgb = [(c.r * 255.) as u8, (c.g * 255.) as u8, (c.b * 255.) as u8];
    let tint = if pack.pack.tint { rgb } else { [0; 3] };
    let key = (id.to_string(), file.to_string(), size, tint);
    let mut cache = CACHE.lock();
    let map = cache.get_or_insert_with(HashMap::new);
    if map.len() > 200 {
        map.clear();
    }
    map.entry(key)
        .or_insert_with(|| {
            let b = crate::icon_pack::render(&pack.read(file)?, file, size, pack.pack.tint.then_some(rgb))?;
            crate::image_cache::to_render_image(&b)
        })
        .clone()
}

/// The tint of a kind of file in this palette (the same order as `theme::kind_color`, but of `p` and not of the theme in use).
pub fn kind_tint(cat: Category, p: &Palette) -> Hsla {
    use Category::*;
    p.kinds[match cat {
        Folder => 0,
        Image => 1,
        Video | Audio => 2,
        Document | Pdf => 3,
        Code => 4,
        Text | Other => 5,
        Archive => 6,
        Spreadsheet | Executable => 7,
    }]
}

/// The icon of an item at `size`. `color`: the line icon's tint.
pub fn icon(i: &Item, s: &Settings, size: f32, color: Hsla) -> AnyElement {
    let cat = icons::category(&i.entry);
    if s.system_icons {
        return system_icon(cat, size).into_any_element();
    }
    if !s.icon_pack.is_empty()
        && let Some(im) = pack_picture(&s.icon_pack, i, ((size * 2.0) as u32).clamp(16, 256), color)
    {
        return img(im).size(px(size)).flex_shrink_0().into_any_element();
    }
    if cat == Category::Folder {
        let u = size / 16.0;
        return div()
            .relative()
            .flex_shrink_0()
            .size(px(size))
            .child(div().absolute().left(px(1.5 * u)).top(px(3. * u)).w(px(13. * u)).h(px(10. * u)).rounded(px(2. * u)).bg(color.opacity(0.26)))
            .child(Icon::new(L::Folder).size(px(size)).text_color(color))
            .into_any_element();
    }
    Icon::new(icons::icon_for(cat)).size(px(size)).flex_shrink_0().text_color(color).into_any_element()
}

/// [`icon`] with a sync program's mark in its corner.
pub fn marked_icon(i: &Item, s: &Settings, size: f32, color: Hsla) -> AnyElement {
    let plain = icon(i, s, size, color);
    let mark = (size * 0.5).clamp(8., 18.);
    div()
        .relative()
        .flex_shrink_0()
        .size(px(size))
        .child(plain)
        .when(s.show_overlays && i.synced, |d| {
            d.child(
                div()
                    .absolute()
                    .left(px(-2.))
                    .bottom(px(-2.))
                    .size(px(mark))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(col(0x2ea043))
                    .child(Icon::new(L::Check).size(px(mark - 2.)).text_color(col(0xffffff))),
            )
        })
        .into_any_element()
}
