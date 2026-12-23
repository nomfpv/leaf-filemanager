//! Device icons for saved hosts (a host's `kind`): a clean line set drawn in the theme's colours. The SVGs are in
//! `assets/host-icons`; a picture is made on the first ask and kept per (kind, size, colours).
//!
//! Hosts and bookmarked folders whose name says which program or system they belong to (`jellyfin`, `unraid`) wear its logo
//! (`logos.rs`); other well-known folder names get a fitting icon. With real icons on (`logos::on`) devices and folders are coloured too.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::Icon;
use gpui_kit::*;
use rf_core::hosts::{Host, HostKind};

use crate::logos::{self, Group};

const C16: &[(&str, &str)] = &[
    ("server", include_str!("../assets/host-icons/c16/server.svg")),
    ("nas", include_str!("../assets/host-icons/c16/nas.svg")),
    ("router", include_str!("../assets/host-icons/c16/router.svg")),
    ("switch", include_str!("../assets/host-icons/c16/switch.svg")),
    ("ap", include_str!("../assets/host-icons/c16/ap.svg")),
    ("firewall", include_str!("../assets/host-icons/c16/firewall.svg")),
    ("pc", include_str!("../assets/host-icons/c16/pc.svg")),
    ("laptop", include_str!("../assets/host-icons/c16/laptop.svg")),
    ("phone", include_str!("../assets/host-icons/c16/phone.svg")),
    ("printer", include_str!("../assets/host-icons/c16/printer.svg")),
    ("vm", include_str!("../assets/host-icons/c16/vm.svg")),
    ("container", include_str!("../assets/host-icons/c16/container.svg")),
    ("cloud", include_str!("../assets/host-icons/c16/cloud.svg")),
];
const C20: &[(&str, &str)] = &[
    ("server", include_str!("../assets/host-icons/c20/server.svg")),
    ("nas", include_str!("../assets/host-icons/c20/nas.svg")),
    ("router", include_str!("../assets/host-icons/c20/router.svg")),
    ("switch", include_str!("../assets/host-icons/c20/switch.svg")),
    ("ap", include_str!("../assets/host-icons/c20/ap.svg")),
    ("firewall", include_str!("../assets/host-icons/c20/firewall.svg")),
    ("pc", include_str!("../assets/host-icons/c20/pc.svg")),
    ("laptop", include_str!("../assets/host-icons/c20/laptop.svg")),
    ("phone", include_str!("../assets/host-icons/c20/phone.svg")),
    ("printer", include_str!("../assets/host-icons/c20/printer.svg")),
    ("vm", include_str!("../assets/host-icons/c20/vm.svg")),
    ("container", include_str!("../assets/host-icons/c20/container.svg")),
    ("cloud", include_str!("../assets/host-icons/c20/cloud.svg")),
];

/// The accent hex the clean set's one detail is drawn in (the dark theme's); replaced by the theme's own.
const SET_ACCENT: &str = "#86e3b8";

static CACHE: Mutex<Option<HashMap<(u8, u32, u32, u32), Option<Arc<RenderImage>>>>> = Mutex::new(None);

fn hex(c: Hsla) -> (String, u32) {
    let c: Rgba = c.into();
    let v = ((c.r * 255.).round() as u32, (c.g * 255.).round() as u32, (c.b * 255.).round() as u32);
    let n = (v.0 << 16) | (v.1 << 8) | v.2;
    (format!("#{n:06x}"), n)
}

/// The picture of a host kind at `size` logical pixels, in `color`, its one detail in `accent`.
pub fn image(kind: HostKind, size: f32, color: Hsla, accent: Hsla) -> Option<Arc<RenderImage>> {
    let (color_hex, color_n) = hex(color);
    let (accent_hex, accent_n) = hex(accent);
    let key = (kind as u8, size as u32, color_n, accent_n);
    let mut g = CACHE.lock().ok()?;
    if let Some(r) = g.get_or_insert_with(HashMap::new).get(&key) {
        return r.clone();
    }
    let table = if size >= 18. { C20 } else { C16 };
    let made = table.iter().find(|(k, _)| *k == kind.id()).and_then(|(_, svg)| {
        let svg = svg.replace("currentColor", &color_hex).replace(SET_ACCENT, &accent_hex);
        // (twice the size: the screen may be scaled)
        let px = (size * 2.).round() as u32;
        crate::icon_pack::render(svg.as_bytes(), "x.svg", px, None).and_then(|b| crate::image_cache::to_render_image(&b))
    });
    g.get_or_insert_with(HashMap::new).insert(key, made.clone());
    made
}

/// A host kind's icon as an element (`None` if the picture cannot be made: the caller draws the line server icon).
pub fn element(kind: HostKind, size: f32, color: Hsla, accent: Hsla) -> Option<AnyElement> {
    image(kind, size, color, accent).map(|im| gpui_kit::img(im).size(px(size)).flex_shrink_0().into_any_element())
}

/// Well-known folder names and their line icons.
const FOLDERS: &[(&[&str], L)] = &[
    (&["film", "films", "filme", "movie", "movies", "kino"], L::Film),
    (&["serie", "series", "serien", "show", "shows", "tv", "tvshows", "anime"], L::Tv),
    (&["video", "videos", "media", "medien"], L::Clapperboard),
    (&["music", "musik", "audio", "songs"], L::Music),
    (&["photo", "photos", "foto", "fotos", "picture", "pictures", "bilder", "images"], L::Image),
    (&["download", "downloads", "torrent", "torrents", "usenet"], L::Download),
    (&["backup", "backups", "archive", "archiv", "snapshots"], L::Archive),
    (&["document", "documents", "dokumente", "docs", "paperless"], L::FileText),
    (&["game", "games", "spiele", "steam", "mod", "mods"], L::Gamepad2),
    (&["book", "books", "ebooks", "comics", "manga"], L::BookOpen),
    (&["sideload", "ipa", "apk", "phone", "mobile"], L::Smartphone),
    (&["dashboard", "dash", "panel"], L::LayoutDashboard),
    (&["ai", "bot", "bots", "claude", "ollama", "models"], L::Bot),
    (&["keys", "ssl", "tls", "cert", "certs", "secrets", "ssh"], L::KeyRound),
    (&["mail", "mails"], L::Mail),
    (&["user", "users", "family", "familie"], L::Users),
    (&["app", "apps", "opt", "packages", "plugins"], L::Package),
    (&["vm", "vms", "domains"], L::Monitor),
    (&["project", "projects", "projekte", "git", "repos", "src", "code", "dev"], L::Code),
    (&["www", "web", "html", "site", "sites", "website"], L::Globe),
    (&["log", "logs"], L::ScrollText),
    (&["db", "database", "databases", "mysql", "mariadb", "sqlite"], L::Database),
    (&["iso", "isos"], L::Disc3),
    (&["home", "root"], L::House),
    (&["config", "conf", "etc", "boot", "settings"], L::Settings2),
];

/// Disk names (`nvme_media` is a disk before it is a media folder).
const DISKS: &[(&[&str], L)] = &[
    (&["usb", "stick", "sdcard", "lexar", "sandisk"], L::Usb),
    (&["nvme", "ssd", "cache"], L::MemoryStick),
    (&["hdd", "disk", "disks", "array", "drive", "raid", "zfs"], L::HardDrive),
];

/// The line icons that can be picked by hand: the id kept in `hosts.toml`, its name in the menu.
const PICKS: &[(&str, &str, L)] = &[
    ("folder", "Folder", L::Folder),
    ("film", "Movies", L::Film),
    ("tv", "Series", L::Tv),
    ("clapperboard", "Videos", L::Clapperboard),
    ("music", "Music", L::Music),
    ("image", "Pictures", L::Image),
    ("book", "Books", L::BookOpen),
    ("file-text", "Documents", L::FileText),
    ("download", "Downloads", L::Download),
    ("archive", "Backup", L::Archive),
    ("hard-drive", "Hard drive", L::HardDrive),
    ("ssd", "SSD", L::MemoryStick),
    ("usb", "USB drive", L::Usb),
    ("database", "Database", L::Database),
    ("settings", "Configuration", L::Settings2),
    ("code", "Projects", L::Code),
    ("globe", "Website", L::Globe),
    ("dashboard", "Dashboard", L::LayoutDashboard),
    ("gamepad", "Games", L::Gamepad2),
    ("crosshair", "Crosshair", L::Crosshair),
    ("smartphone", "Phone", L::Smartphone),
    ("bot", "Bot", L::Bot),
    ("package", "Apps", L::Package),
    ("key", "Keys", L::KeyRound),
    ("users", "People", L::Users),
    ("house", "Home", L::House),
    ("star", "Favorite", L::Star),
];

/// The mark with this id (`None`: an id this build does not know, the automatic one is drawn).
fn by_id(id: &str) -> Option<Mark> {
    let line = PICKS.iter().find(|(i, _, _)| *i == id).map(|(_, _, l)| Mark::Line(*l));
    line.or_else(|| HostKind::ALL.into_iter().find(|k| k.id() == id).map(Mark::Kind)).or_else(|| logos::by_id(id).map(Mark::Logo))
}

/// The coloured picture that stands for a line icon.
pub fn coloured(l: L) -> Option<usize> {
    let id = PICKS.iter().find(|(_, _, i)| *i == l).map(|(id, _, _)| *id).or(match l {
        L::Disc3 => Some("diskimage"),
        L::Mail => Some("mailfile"),
        L::ScrollText => Some("logs"),
        L::Monitor => Some("hw-vm"),
        L::Trash => Some("trash"),
        L::ListChecks | L::ArrowDownToLine => Some("todo"),
        L::Settings => Some("settings"),
        L::Network => Some("network"),
        L::Server => Some("hw-server"),
        L::Library => Some("book"),
        L::Brain => Some("bot"),
        L::GitBranch | L::GitCompare => Some("git"),
        L::FileArchive => Some("zipfile"),
        L::FolderOpen => Some("folder"),
        L::Search => Some("research"),
        _ => None,
    });
    id.and_then(logos::by_id)
}

/// The "Icon" submenu of a host's or a bookmark's menu; `set` gets the id picked (`None`: automatic).
pub fn pick_menu(now: Option<&str>, p: &crate::theme::Palette, set: std::rc::Rc<dyn Fn(Option<String>, &mut App)>, cx: &App) -> crate::fluent_menu::Item {
    use crate::fluent_menu::{Item, MenuIcon};
    let real = logos::on(cx);
    let row = |id: &'static str, label: String, icon: MenuIcon| {
        let set = set.clone();
        Item::action(label, icon, move |_, cx| set(Some(id.to_string()), cx)).checked(now == Some(id))
    };
    let logo = |ix: usize| logos::image(ix, 16., p.text_secondary);
    let picture = |im: Option<Arc<RenderImage>>, l: L| im.map_or(MenuIcon::Lucide(l), MenuIcon::Image);
    let programs = |g: Group| {
        let mut v: Vec<(usize, &logos::Logo)> = logos::LOGOS.iter().enumerate().filter(|(_, l)| l.group == g && !matches!(by_id(l.id), Some(Mark::Line(_) | Mark::Kind(_)))).collect();
        v.sort_by_key(|(_, l)| l.name.to_lowercase());
        v.into_iter().map(|(ix, l)| row(l.id, if g == Group::Symbol { crate::i18n::td(l.name) } else { l.name.to_string() }, picture(logo(ix), L::Package))).collect::<Vec<_>>()
    };
    let mut folders: Vec<Item> = PICKS.iter().map(|(id, label, i)| row(id, crate::i18n::td(label), picture(coloured(*i).filter(|_| real).and_then(logo), *i))).collect();
    folders.extend(programs(Group::Symbol));
    let devices = HostKind::ALL
        .iter()
        .map(|k| {
            let im = if real { logos::by_id(&format!("hw-{}", k.id())).and_then(logo) } else { image(*k, 16., p.text_secondary, p.accent) };
            row(k.id(), crate::i18n::td(k.label()), picture(im, L::Server))
        })
        .collect();
    let auto = set.clone();
    Item::sub(
        crate::t!("Icon"),
        MenuIcon::Lucide(L::Shapes),
        vec![
            Item::action(crate::t!("Automatic"), MenuIcon::Lucide(L::Sparkles), move |_, cx| auto(None, cx)).checked(now.is_none()),
            Item::Separator,
            Item::sub(crate::t!("Folders"), MenuIcon::Lucide(L::Folder), folders),
            Item::sub(crate::t!("Devices"), MenuIcon::Lucide(L::Router), devices),
            Item::sub(crate::t!("Servers"), MenuIcon::Lucide(L::Server), programs(Group::Server)),
            Item::sub(crate::t!("Systems"), MenuIcon::Lucide(L::Monitor), programs(Group::System)),
            Item::sub(crate::t!("Programs"), MenuIcon::Lucide(L::Package), programs(Group::App)),
            Item::sub(crate::t!("Games"), MenuIcon::Lucide(L::Gamepad2), programs(Group::Game)),
            Item::sub(crate::t!("Development"), MenuIcon::Lucide(L::Code), programs(Group::Dev)),
        ],
    )
}

/// What a row of the Hosts list wears.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    Kind(HostKind),
    /// One of [`logos::LOGOS`].
    Logo(usize),
    Line(L),
}

/// The words of a name, lower case, digits at the end left off.
fn words_of(name: &str) -> Vec<String> {
    name.to_lowercase().split(|c: char| !c.is_alphanumeric()).map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()).to_string()).filter(|w| !w.is_empty()).collect()
}

fn line_in(words: &[String], table: &[(&[&str], L)]) -> Option<Mark> {
    table.iter().find(|(list, _)| words.iter().any(|w| list.contains(&w.as_str()))).map(|(_, i)| Mark::Line(*i))
}

/// A saved host's mark: the one picked for it, else the system its name says, else its kind's device.
pub fn of_host(h: &Host) -> Mark {
    if let Some(m) = h.icon.as_deref().and_then(by_id) {
        return m;
    }
    logos::named_in(&h.name).or_else(|| logos::named_in(&h.host)).map_or(Mark::Kind(h.kind), Mark::Logo)
}

/// A bookmark's mark: the one picked for it, else [`of_folder`].
pub fn of_bookmark(h: &Host, path: &str) -> Mark {
    h.looks.get(path).and_then(|l| l.icon.as_deref()).and_then(by_id).unwrap_or_else(|| of_folder(path))
}

/// A bookmarked folder's mark, from its own name; one whose name says little takes the program its parent is named after
/// (`/opt/npm/data`).
pub fn of_folder(path: &str) -> Mark {
    let mut names = path.rsplit('/').filter(|n| !n.is_empty());
    let (own, up) = (names.next().unwrap_or_default(), names.next().unwrap_or_default());
    let words = words_of(own);
    let vague = words.len() == 1 && ["data", "config", "conf", "files", "app"].contains(&words[0].as_str());
    let logo = logos::named_in(own).or_else(|| if vague { logos::named_in(up) } else { None }).map(Mark::Logo);
    logo.or_else(|| line_in(&words, DISKS)).or_else(|| line_in(&words, FOLDERS)).unwrap_or(Mark::Line(L::Folder))
}

/// The mark as an element. `color`, `accent`: for the line icons. `real`: coloured pictures for devices and folders too (`logos::on`).
pub fn mark_element(mark: Mark, size: f32, color: Hsla, accent: Hsla, real: bool) -> AnyElement {
    let line = |i: L| Icon::new(i).size(px(size)).flex_shrink_0().text_color(color).into_any_element();
    let logo = |ix: Option<usize>| ix.and_then(|ix| logos::image(ix, size, color)).map(|im| logos::element(im, size));
    match mark {
        Mark::Logo(ix) => logo(Some(ix)).unwrap_or_else(|| line(L::Server)),
        Mark::Kind(k) => {
            let picture = if real { logo(logos::by_id(&format!("hw-{}", k.id()))) } else { None };
            picture.or_else(|| element(k, size, color, accent)).unwrap_or_else(|| line(L::Server))
        }
        Mark::Line(i) => (if real { logo(coloured(i)) } else { None }).unwrap_or_else(|| line(i)),
    }
}

#[cfg(test)]
mod mark_tests {
    use super::{DISKS, FOLDERS, L, Mark, PICKS, by_id, coloured, of_folder, of_host};
    use crate::logos::{LOGOS, by_id as logo_id};
    use rf_core::hosts::{Host, HostKind};

    fn logo(m: Mark) -> &'static str {
        if let Mark::Logo(i) = m { LOGOS[i].id } else { "" }
    }

    #[test]
    fn names_find_their_marks() {
        assert_eq!(logo(of_folder("/data/jelly")), "jellyfin");
        assert_eq!(logo(of_folder("/opt/npm/data")), "npm");
        assert_eq!(logo(of_folder("/mnt/disk/appdata")), "docker");
        assert_eq!(of_folder("/mnt/hdd_media"), Mark::Line(L::HardDrive));
        assert_eq!(of_folder("/mnt/disk/jelly/filme/"), Mark::Line(L::Film));
        assert_eq!(of_folder("/boot/config"), Mark::Line(L::Settings2));
        assert_eq!(of_folder("/srv/canvas"), Mark::Line(L::Folder));
        assert_eq!(of_folder("/"), Mark::Line(L::Folder));
        let mut h = Host::new("Unraid", "192.0.2.4");
        assert_eq!(logo(of_host(&h)), "unraid");
        (h.name, h.kind) = ("Box".into(), HostKind::Nas);
        assert_eq!(of_host(&h), Mark::Kind(HostKind::Nas));
    }

    #[test]
    fn a_picked_icon_wins_and_every_mark_has_a_coloured_picture() {
        let mut h = Host::new("Unraid", "192.0.2.4");
        h.icon = Some("nas".into());
        assert_eq!(of_host(&h), Mark::Kind(HostKind::Nas));
        h.icon = Some("from a newer leaf".into());
        assert_eq!(logo(of_host(&h)), "unraid");
        for (id, _, l) in PICKS {
            assert_eq!(by_id(id), Some(Mark::Line(*l)), "{id}");
        }
        for l in PICKS.iter().map(|p| p.2).chain(FOLDERS.iter().chain(DISKS).map(|f| f.1)) {
            assert!(coloured(l).is_some(), "{l:?}");
        }
        for k in HostKind::ALL {
            assert_eq!(by_id(k.id()), Some(Mark::Kind(k)));
            assert!(logo_id(&format!("hw-{}", k.id())).is_some(), "{}", k.id());
        }
    }
}
