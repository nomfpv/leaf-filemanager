//! "Real icons" (`Settings::real_icons`): programs' and systems' own logos and coloured pictures instead of the one-colour line icons:
//! for folders and files by their name, for the places of the sidebar, the hosts, the tabs. The pictures and which name wears which are
//! in `logos/table.rs`, written by `tools/logos.py`. An icon pack or "Windows' icons" chosen in Settings goes before them.

mod table;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use gpui_kit::component::Icon;
use gpui_kit::*;
use leaf_sys::DriveKind;
use rf_core::{Entry, EntryKind};
pub use table::LOGOS;

use crate::image_cache::ImageCache;
use crate::theme::Palette;

/// Where the icon menu lists it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    Server,
    System,
    App,
    Game,
    Dev,
    Symbol,
    /// A file type's picture: not offered by hand.
    Hidden,
}

pub struct Logo {
    pub id: &'static str,
    pub name: &'static str,
    pub group: Group,
    /// Black or white only: painted in the theme's text colour, to be seen on a dark and a light theme.
    one_colour: bool,
    /// Folder names, lower case without signs; `=` in front: only as the whole name.
    folders: &'static [&'static str],
    exts: &'static [&'static str],
    files: &'static [&'static str],
    file: &'static str,
    bytes: &'static [u8],
}

struct Names {
    ids: HashMap<&'static str, usize>,
    /// name -> (logo, counts at the start of a longer name)
    folders: HashMap<&'static str, (usize, bool)>,
    exts: HashMap<&'static str, usize>,
    files: HashMap<&'static str, usize>,
}

static NAMES: LazyLock<Names> = LazyLock::new(|| {
    let mut n = Names { ids: HashMap::new(), folders: HashMap::new(), exts: HashMap::new(), files: HashMap::new() };
    for (ix, l) in LOGOS.iter().enumerate() {
        n.ids.insert(l.id, ix);
        for w in l.folders {
            match w.strip_prefix('=') {
                Some(w) => n.folders.insert(w, (ix, false)),
                None => n.folders.insert(w, (ix, true)),
            };
        }
        n.exts.extend(l.exts.iter().map(|e| (*e, ix)));
        n.files.extend(l.files.iter().map(|e| (*e, ix)));
    }
    n
});

pub fn by_id(id: &str) -> Option<usize> {
    NAMES.ids.get(id).copied()
}

/// The words of a name in lower case, split at signs and where a capital starts a word (`DiscordCanary`); a dot in front stays
/// (`.git` is not `git`).
fn words(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut fresh = true;
    let mut small = false;
    for (i, c) in name.chars().enumerate() {
        if !c.is_alphanumeric() && !(i == 0 && c == '.') {
            // (`__pycache__` is one word with its signs)
            fresh = true;
            continue;
        }
        if fresh || (c.is_uppercase() && small) {
            out.push(String::new());
        }
        fresh = false;
        small = c.is_lowercase();
        if let Some(w) = out.last_mut() {
            w.extend(c.to_lowercase());
        }
    }
    out
}

/// The logo of a folder with this name: the whole name, or how it starts (`Adobe Photoshop 2027`, `Discord Canary`).
pub fn for_folder(name: &str) -> Option<usize> {
    let t = &NAMES.folders;
    let small = name.to_lowercase();
    // (a program's settings folder is its name with a dot: `.android`)
    if let Some((ix, _)) = t.get(small.as_str()).or_else(|| t.get(small.strip_prefix('.')?)) {
        return Some(*ix);
    }
    let w = words(name);
    (1..=w.len().min(5)).rev().find_map(|n| {
        let joined = w[..n].concat();
        t.get(joined.as_str()).filter(|(_, starts)| n == w.len() || *starts).map(|(ix, _)| *ix)
    })
}

/// A program's or a system's logo, not a picture for a common word.
pub fn is_program(ix: usize) -> bool {
    !matches!(LOGOS[ix].group, Group::Symbol | Group::Hidden)
}

/// The logo a machine or a server's folder is named after, wherever the word stands in its name (`Media Unraid 2`, `jellyfin-backup`).
pub fn named_in(name: &str) -> Option<usize> {
    let t = &NAMES.folders;
    let w: Vec<String> = words(name).into_iter().map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()).to_string()).filter(|w| !w.is_empty()).collect();
    // (on a server `npm` is the proxy manager, not node's package manager, and `appdata` holds the containers' files)
    if w.iter().any(|w| w == "npm") {
        return by_id("npm");
    }
    if w.iter().any(|w| w == "appdata") {
        return by_id("docker");
    }
    let find = |a: usize, b: usize| {
        let (ix, starts) = *t.get(w[a..b].concat().as_str())?;
        // (an everyday word that is also a program - Office PC, unity box - counts only alone; servers' and systems' names always)
        let sure = starts || b - a == w.len() || matches!(LOGOS[ix].group, Group::Server | Group::System);
        (is_program(ix) && sure).then_some(ix)
    };
    (0..w.len()).find_map(|a| (a + 1..=w.len().min(a + 3)).rev().find_map(|b| find(a, b)))
}

pub fn for_file(name: &str, ext: &str) -> Option<usize> {
    let n = &*NAMES;
    n.files.get(name.to_lowercase().as_str()).or_else(|| n.exts.get(ext.to_lowercase().as_str())).copied()
}

thread_local! {
    /// Rows ask for the same names on every frame. (is a folder, name)
    static ASKED: RefCell<HashMap<(bool, String), Option<usize>>> = RefCell::new(HashMap::new());
}

/// The logo of an item in a list.
pub fn for_item(name: &str, dir: bool) -> Option<usize> {
    ASKED.with_borrow_mut(|m| {
        let key = (dir, name.to_string());
        if let Some(r) = m.get(&key) {
            return *r;
        }
        if m.len() > 8192 {
            m.clear();
        }
        let r = if dir { for_folder(name) } else { for_file(name, name.rsplit_once('.').map_or("", |(_, e)| e)) };
        m.insert(key, r);
        r
    })
}

/// (logo, pixels, colour of a one-colour logo) -> its picture.
type Made = HashMap<(usize, u32, u32), Option<Arc<RenderImage>>>;
static MADE: Mutex<Option<Made>> = Mutex::new(None);

/// The picture at `size` logical pixels; `text`: the colour a one-colour logo is painted in.
pub fn image(ix: usize, size: f32, text: Hsla) -> Option<Arc<RenderImage>> {
    let l = LOGOS.get(ix)?;
    let c: Rgba = text.into();
    let rgb = [(c.r * 255.).round() as u8, (c.g * 255.).round() as u8, (c.b * 255.).round() as u8];
    let tint = l.one_colour.then_some(rgb);
    let key = (ix, (size * 2.).round() as u32, tint.map_or(0, |t| u32::from_be_bytes([1, t[0], t[1], t[2]])));
    let mut g = MADE.lock().ok()?;
    g.get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| crate::icon_pack::render(l.bytes, l.file, key.1, tint).and_then(|b| crate::image_cache::to_render_image(&b)))
        .clone()
}

/// The setting, while no icon pack or Windows' icons are chosen instead.
pub fn on(cx: &App) -> bool {
    let s = cx.global::<crate::settings::Settings>();
    s.real_icons && !s.system_icons && s.icon_pack.is_empty()
}

/// A program, a shortcut or an icon file: Windows has its own picture.
pub fn has_own_picture(ext: &str) -> bool {
    ["exe", "lnk", "url", "ico", "msi", "scr", "cpl", "appref-ms"].iter().any(|e| ext.eq_ignore_ascii_case(e))
}

pub fn element(im: Arc<RenderImage>, size: f32) -> AnyElement {
    img(im).size(px(size)).flex_shrink_0().into_any_element()
}

/// The coloured picture with this id, while real icons are on.
pub fn symbol(id: &str, size: f32, text: Hsla, cx: &App) -> Option<Arc<RenderImage>> {
    on(cx).then(|| by_id(id)).flatten().and_then(|ix| image(ix, size, text))
}

/// Folders outside the places wear the plain folder (Settings, Appearance).
fn plain_folders(cx: &App) -> bool {
    cx.global::<crate::settings::Settings>().plain_folders
}

/// An item's icon where no picture of its own is at hand: its logo, else the line icon of its kind.
pub fn item(name: &str, dir: bool, cat: crate::icons::Category, size: f32, p: &Palette, cx: &App) -> AnyElement {
    let named = if dir && plain_folders(cx) { None } else { for_item(name, dir) };
    let logo = on(cx).then(|| named.or_else(|| if dir { by_id("folder") } else { None })).flatten();
    logo.and_then(|ix| image(ix, size, p.text)).map_or_else(
        || Icon::new(crate::icons::icon_for(cat)).size(px(size)).flex_shrink_0().text_color(crate::theme::kind_color(cat, p.dark)).into_any_element(),
        |im| element(im, size),
    )
}

/// The picture of an item in the folder `dir`: a program's own icon and that of a folder Windows gives one to come from the system,
/// the others wear their logo; a kind of file without one gets the system's. `None`: real icons are off, or it is still being made.
pub fn picture(dir: Option<&Path>, e: &Entry, size: f32, text: Hsla, images: &Entity<ImageCache>, cx: &mut App) -> Option<Arc<RenderImage>> {
    if e.is_dir() && plain_folders(cx) {
        return symbol("folder", size, text, cx);
    }
    own_picture(dir, e, size, text, images, cx)
}

/// [`picture`], whatever the setting for folders says.
fn own_picture(dir: Option<&Path>, e: &Entry, size: f32, text: Hsla, images: &Entity<ImageCache>, cx: &mut App) -> Option<Arc<RenderImage>> {
    if !on(cx) {
        return None;
    }
    let logo = for_item(&e.name, e.is_dir());
    let draw = |ix: Option<usize>| ix.and_then(|ix| image(ix, size, text));
    // (a server's files are not on this PC: the system is not asked for them)
    let dir = dir.filter(|d| !crate::remote::is_address_path(d));
    let mut system = || images.update(cx, |c, cx| c.icon(dir?, e, cx));
    if e.is_dir() {
        if logo.is_some_and(is_program) {
            return draw(logo);
        }
        let own = if crate::image_cache::own_picture(e) { system() } else { None };
        return own.or_else(|| draw(logo.or_else(|| by_id("folder"))));
    }
    if has_own_picture(&e.ext) {
        return system();
    }
    draw(logo).or_else(system)
}

/// A place of the sidebar or a tab: `known`: one of the user's own folders (Downloads, Documents...), which the system has a picture for.
pub fn place(path: &Path, title: &str, known: bool, size: f32, text: Hsla, images: &Entity<ImageCache>, cx: &mut App) -> Option<Arc<RenderImage>> {
    if let Some(ix) = on(cx).then(|| for_item(title, true)).flatten().filter(|ix| is_program(*ix)) {
        return image(ix, size, text);
    }
    let Some(name) = path.file_name() else { return symbol("hard-drive", size, text, cx) };
    let e = Entry::new(&name.to_string_lossy(), EntryKind::Dir, 0, 0, 0, if known { 0x10 | 0x1 } else { 0x10 });
    own_picture(path.parent(), &e, size, text, images, cx)
}

/// A drive's picture: Windows' logo on the drive it starts from, a hard disk or an SSD, a stick, a disc, a server's.
/// (Drawn for leaf: Windows' own drive pictures with their lock and warning marks are mud at 16 pixels.)
pub fn drive(kind: DriveKind, root: &Path, size: f32, text: Hsla, cx: &mut App) -> Option<Arc<RenderImage>> {
    if !on(cx) {
        return None;
    }
    let system = cfg!(windows) && std::env::var("SystemDrive").is_ok_and(|d| root.to_string_lossy().trim_end_matches('\\').eq_ignore_ascii_case(&d));
    let id = match kind {
        _ if system => "windows",
        DriveKind::Removable => "usb",
        DriveKind::Network => "hw-nas",
        DriveKind::Optical => "diskimage",
        DriveKind::Fixed if crate::home::spins(root, cx) == Some(false) => "ssd",
        _ => "hard-drive",
    };
    symbol(id, size, text, cx)
}

#[cfg(test)]
mod tests {
    use super::{LOGOS, for_file, for_folder, named_in};

    fn id(ix: Option<usize>) -> &'static str {
        ix.map_or("", |i| LOGOS[i].id)
    }

    #[test]
    fn folders_find_their_logo() {
        for (name, want) in [
            ("Discord", "discord"), ("DiscordCanary", "discord"), ("Adobe Photoshop 2027", "photoshop"), ("Adobe", "adobe"), ("Jellyfin Media Player", "jellyfin"),
            ("SteamLibrary", "steam"), ("MySQL", "mysql"), (".git", "git"), (".minecraft", "minecraft"), (".android", "android"), (".local", ""), ("node_modules", "nodejs"), ("__pycache__", "python"),
            ("Battle.net", "battlenet"), ("GitHub CLI", "github"), ("Microsoft Visual Studio", "visualstudio"), ("Epic Games", "epicgames"), ("Filme", "film"),
            // everyday words in a longer name are no program
            ("brave new world", ""), ("go home", ""), ("signal-wave", ""), ("git stuff", ""), ("New folder", ""), ("", ""), ("...", ""), ("canvas", ""),
        ] {
            assert_eq!(id(for_folder(name)), want, "{name}");
        }
    }

    #[test]
    fn hosts_and_files_find_theirs() {
        assert_eq!(id(named_in("Router Flint 2")), "openwrt");
        assert_eq!(id(named_in("jellyfin-backup-20261104")), "jellyfin");
        assert_eq!(id(named_in("npm")), "npm");
        assert_eq!(id(named_in("Media share")), "");
        assert_eq!(id(named_in("Office PC")), "");
        assert_eq!(id(named_in("appdata")), "docker");
        assert_eq!(id(for_folder("AppData")), "");
        assert_eq!(id(for_file("Cargo.toml", "toml")), "rust");
        assert_eq!(id(for_file("a.PSD", "PSD")), "photoshop");
        assert_eq!(id(for_file("Dockerfile", "")), "docker");
        assert_eq!(id(for_file("x.unknown", "unknown")), "");
    }

    /// (`LEAF_LOGO_SHEET=<file.pam>` also writes them as one picture, 20 in a row, to be looked at)
    #[test]
    fn every_logo_can_be_drawn() {
        let rows = LOGOS.len().div_ceil(20);
        let mut sheet = vec![0u8; 20 * 32 * 4 * rows * 32];
        for (n, l) in LOGOS.iter().enumerate() {
            let im = crate::icon_pack::render(l.bytes, l.file, 32, l.one_colour.then_some([255; 3])).unwrap_or_else(|| panic!("{}", l.id));
            let inked = im.data.chunks(4).filter(|p| p[3] > 100).count();
            assert!(inked > 90, "{} has only {inked} of 1024 pixels: too thin for a row", l.id);
            for y in 0..32 {
                let at = ((n / 20 * 32 + y) * 20 + n % 20) * 128;
                for (d, s) in sheet[at..at + 128].chunks_mut(4).zip(im.data[y * 128..(y + 1) * 128].chunks(4)) {
                    d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
                }
            }
        }
        if let Some(f) = std::env::var_os("LEAF_LOGO_SHEET") {
            let mut out = format!("P7\nWIDTH 640\nHEIGHT {}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n", rows * 32).into_bytes();
            out.extend(sheet);
            std::fs::write(f, out).unwrap();
        }
    }
}
