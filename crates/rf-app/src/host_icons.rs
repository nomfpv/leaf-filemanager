//! Device icons for saved hosts (a host's `kind`): a clean line set drawn in the theme's colours. The SVGs are in
//! `assets/host-icons`; a picture is made on the first ask and kept per (kind, size, colours).
//!
//! Hosts and bookmarked folders whose name says which program or system they belong to (`jellyfin`, `unraid`) wear its own mark
//! (`assets/host-icons/brands`, from Simple Icons, CC0) in its own colour; other well-known folder names get a fitting line icon.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::Icon;
use gpui_kit::*;
use rf_core::hosts::{Host, HostKind};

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

/// A program's or system's own mark: the words that name it (whole, digits at the end left off) and its colour.
struct Brand {
    /// As its makers write it.
    name: &'static str,
    words: &'static [&'static str],
    color: u32,
    svg: &'static str,
}

const BRANDS: &[Brand] = &[
    Brand { name: "AdGuard", words: &["adguard", "adguardhome"], color: 0x68bc71, svg: include_str!("../assets/host-icons/brands/adguard.svg") },
    Brand { name: "Apple", words: &["mac", "macbook", "imac", "macmini"], color: 0x000000, svg: include_str!("../assets/host-icons/brands/apple.svg") },
    Brand { name: "Arch Linux", words: &["arch", "archlinux"], color: 0x1793d1, svg: include_str!("../assets/host-icons/brands/archlinux.svg") },
    Brand { name: "CachyOS", words: &["cachyos"], color: 0x00aa88, svg: include_str!("../assets/host-icons/brands/cachyos.svg") },
    Brand { name: "Discord", words: &["discord"], color: 0x5865f2, svg: include_str!("../assets/host-icons/brands/discord.svg") },
    Brand { name: "Docker", words: &["docker", "appdata", "compose", "stacks"], color: 0x2496ed, svg: include_str!("../assets/host-icons/brands/docker.svg") },
    Brand { name: "GitHub", words: &["github"], color: 0x181717, svg: include_str!("../assets/host-icons/brands/github.svg") },
    Brand { name: "Grafana", words: &["grafana"], color: 0xf46800, svg: include_str!("../assets/host-icons/brands/grafana.svg") },
    Brand { name: "Home Assistant", words: &["homeassistant", "hass", "hassio"], color: 0x18bcf2, svg: include_str!("../assets/host-icons/brands/homeassistant.svg") },
    Brand { name: "Immich", words: &["immich"], color: 0x4250af, svg: include_str!("../assets/host-icons/brands/immich.svg") },
    Brand { name: "Jellyfin", words: &["jellyfin", "jelly"], color: 0x00a4dc, svg: include_str!("../assets/host-icons/brands/jellyfin.svg") },
    Brand { name: "Linux", words: &["linux"], color: 0xfcc624, svg: include_str!("../assets/host-icons/brands/linux.svg") },
    Brand { name: "MikroTik", words: &["mikrotik", "routeros"], color: 0x293239, svg: include_str!("../assets/host-icons/brands/mikrotik.svg") },
    Brand { name: "Nextcloud", words: &["nextcloud"], color: 0x0082c9, svg: include_str!("../assets/host-icons/brands/nextcloud.svg") },
    Brand { name: "Nginx Proxy Manager", words: &["npm", "nginxproxymanager"], color: 0xf15833, svg: include_str!("../assets/host-icons/brands/nginxproxymanager.svg") },
    Brand { name: "OpenWrt", words: &["openwrt", "glinet", "flint"], color: 0x00b5e2, svg: include_str!("../assets/host-icons/brands/openwrt.svg") },
    Brand { name: "OPNsense", words: &["opnsense"], color: 0xe44a20, svg: include_str!("../assets/host-icons/brands/opnsense.svg") },
    Brand { name: "pfSense", words: &["pfsense"], color: 0x212121, svg: include_str!("../assets/host-icons/brands/pfsense.svg") },
    Brand { name: "Plex", words: &["plex", "plexmediaserver"], color: 0xebaf00, svg: include_str!("../assets/host-icons/brands/plex.svg") },
    Brand { name: "Portainer", words: &["portainer"], color: 0x13bef9, svg: include_str!("../assets/host-icons/brands/portainer.svg") },
    Brand { name: "PostgreSQL", words: &["postgres", "postgresql"], color: 0x4169e1, svg: include_str!("../assets/host-icons/brands/postgresql.svg") },
    Brand { name: "Proxmox", words: &["proxmox", "pve"], color: 0xe57000, svg: include_str!("../assets/host-icons/brands/proxmox.svg") },
    Brand { name: "qBittorrent", words: &["qbittorrent", "qbit"], color: 0x2f67ba, svg: include_str!("../assets/host-icons/brands/qbittorrent.svg") },
    Brand { name: "Radarr", words: &["radarr"], color: 0xffcb3d, svg: include_str!("../assets/host-icons/brands/radarr.svg") },
    Brand { name: "Raspberry Pi", words: &["raspberry", "raspberrypi", "raspi", "rpi", "pihole"], color: 0xa22846, svg: include_str!("../assets/host-icons/brands/raspberrypi.svg") },
    Brand { name: "Sonarr", words: &["sonarr"], color: 0x2596be, svg: include_str!("../assets/host-icons/brands/sonarr.svg") },
    Brand { name: "Tailscale", words: &["tailscale"], color: 0x242424, svg: include_str!("../assets/host-icons/brands/tailscale.svg") },
    Brand { name: "TrueNAS", words: &["truenas", "freenas"], color: 0x0095d5, svg: include_str!("../assets/host-icons/brands/truenas.svg") },
    Brand { name: "Ubiquiti", words: &["ubiquiti", "unifi", "edgerouter"], color: 0x0559c9, svg: include_str!("../assets/host-icons/brands/ubiquiti.svg") },
    Brand { name: "Ubuntu", words: &["ubuntu"], color: 0xe95420, svg: include_str!("../assets/host-icons/brands/ubuntu.svg") },
    Brand { name: "Unraid", words: &["unraid"], color: 0xf15a2c, svg: include_str!("../assets/host-icons/brands/unraid.svg") },
    Brand { name: "Vaultwarden", words: &["vaultwarden", "bitwarden"], color: 0x000000, svg: include_str!("../assets/host-icons/brands/vaultwarden.svg") },
    Brand { name: "WireGuard", words: &["wireguard"], color: 0x88171a, svg: include_str!("../assets/host-icons/brands/wireguard.svg") },
];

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
    line.or_else(|| BRANDS.iter().position(|b| b.words[0] == id).map(Mark::Brand)).or_else(|| HostKind::ALL.into_iter().find(|k| k.id() == id).map(Mark::Kind))
}

/// The "Icon" submenu of a host's or a bookmark's menu; `set` gets the id picked (`None`: automatic).
pub fn pick_menu(now: Option<&str>, p: &crate::theme::Palette, set: std::rc::Rc<dyn Fn(Option<String>, &mut App)>) -> crate::fluent_menu::Item {
    use crate::fluent_menu::{Item, MenuIcon};
    let row = |id: &'static str, label: String, icon: MenuIcon| {
        let set = set.clone();
        Item::action(label, icon, move |_, cx| set(Some(id.to_string()), cx)).checked(now == Some(id))
    };
    let picture = |im: Option<Arc<RenderImage>>| im.map_or(MenuIcon::Lucide(L::Server), MenuIcon::Image);
    let folders = PICKS.iter().map(|(id, label, i)| row(id, crate::i18n::td(label), MenuIcon::Lucide(*i))).collect();
    let programs = BRANDS.iter().enumerate().map(|(ix, b)| row(b.words[0], b.name.to_string(), picture(brand_image(ix, 16., p.text_secondary)))).collect();
    let devices = HostKind::ALL.iter().map(|k| row(k.id(), crate::i18n::td(k.label()), picture(image(*k, 16., p.text_secondary, p.accent)))).collect();
    let auto = set.clone();
    Item::sub(
        crate::t!("Icon"),
        MenuIcon::Lucide(L::Shapes),
        vec![
            Item::action(crate::t!("Automatic"), MenuIcon::Lucide(L::Sparkles), move |_, cx| auto(None, cx)).checked(now.is_none()),
            Item::Separator,
            Item::sub(crate::t!("Folders"), MenuIcon::Lucide(L::Folder), folders),
            Item::sub(crate::t!("Programs and systems"), MenuIcon::Lucide(L::Package), programs),
            Item::sub(crate::t!("Devices"), MenuIcon::Lucide(L::Server), devices),
        ],
    )
}

/// What a row of the Hosts list wears.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    Kind(HostKind),
    /// One of [`BRANDS`].
    Brand(usize),
    Line(L),
}

/// The words of a name, lower case, digits at the end left off.
fn words_of(name: &str) -> Vec<String> {
    name.to_lowercase().split(|c: char| !c.is_alphanumeric()).map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()).to_string()).filter(|w| !w.is_empty()).collect()
}

fn brand_in(words: &[String]) -> Option<Mark> {
    BRANDS.iter().position(|b| words.iter().any(|w| b.words.contains(&w.as_str()))).map(Mark::Brand)
}

fn line_in(words: &[String], table: &[(&[&str], L)]) -> Option<Mark> {
    table.iter().find(|(list, _)| words.iter().any(|w| list.contains(&w.as_str()))).map(|(_, i)| Mark::Line(*i))
}

/// A saved host's mark: the one picked for it, else the system its name says, else its kind's device.
pub fn of_host(h: &Host) -> Mark {
    if let Some(m) = h.icon.as_deref().and_then(by_id) {
        return m;
    }
    brand_in(&words_of(&h.name)).or_else(|| brand_in(&words_of(&h.host))).unwrap_or(Mark::Kind(h.kind))
}

/// A bookmark's mark: the one picked for it, else [`of_folder`].
pub fn of_bookmark(h: &Host, path: &str) -> Mark {
    h.looks.get(path).and_then(|l| l.icon.as_deref()).and_then(by_id).unwrap_or_else(|| of_folder(path))
}

/// A bookmarked folder's mark, from its own name; one whose name says little takes the program its parent is named after
/// (`/opt/npm/data`).
pub fn of_folder(path: &str) -> Mark {
    let mut names = path.rsplit('/').filter(|n| !n.is_empty()).map(words_of);
    let (own, up) = (names.next().unwrap_or_default(), names.next().unwrap_or_default());
    let program = || if ["data", "config", "conf", "files", "app"].iter().any(|v| own.len() == 1 && own[0] == *v) { brand_in(&up) } else { None };
    brand_in(&own).or_else(program).or_else(|| line_in(&own, DISKS)).or_else(|| line_in(&own, FOLDERS)).unwrap_or(Mark::Line(L::Folder))
}

/// The mark as an element. `color`, `accent`: for the line icons; a brand keeps its own colour, unless that is too close to black,
/// white or grey to be seen on every theme (then `color`).
pub fn mark_element(mark: Mark, size: f32, color: Hsla, accent: Hsla) -> AnyElement {
    let line = |i: L| Icon::new(i).size(px(size)).flex_shrink_0().text_color(color).into_any_element();
    match mark {
        Mark::Kind(k) => element(k, size, color, accent).unwrap_or_else(|| line(L::Server)),
        Mark::Line(i) => line(i),
        Mark::Brand(ix) => brand_image(ix, size, color).map_or_else(|| line(L::Server), |im| img(im).size(px(size)).flex_shrink_0().into_any_element()),
    }
}

/// (brand, pixels, colour) -> its picture.
type BrandCache = HashMap<(usize, u32, u32), Option<Arc<RenderImage>>>;
static BRAND_CACHE: Mutex<Option<BrandCache>> = Mutex::new(None);

fn brand_image(ix: usize, size: f32, color: Hsla) -> Option<Arc<RenderImage>> {
    let b = BRANDS.get(ix)?;
    let rgb = |n: u32| [(n >> 16) as u8, (n >> 8) as u8, n as u8];
    let own = rgb(b.color);
    let (lo, hi) = (own.iter().min().copied().unwrap_or(0), own.iter().max().copied().unwrap_or(0));
    let n = if hi - lo < 40 { hex(color).1 } else { b.color };
    let px = (size * 2.).round() as u32;
    let mut g = BRAND_CACHE.lock().ok()?;
    g.get_or_insert_with(HashMap::new)
        .entry((ix, px, n))
        .or_insert_with(|| crate::icon_pack::render(b.svg.as_bytes(), "x.svg", px, Some(rgb(n))).and_then(|b| crate::image_cache::to_render_image(&b)))
        .clone()
}

#[cfg(test)]
mod mark_tests {
    use super::{BRANDS, L, Mark, PICKS, by_id, of_folder, of_host};
    use rf_core::hosts::{Host, HostKind};

    fn brand(m: Mark) -> &'static str {
        if let Mark::Brand(i) = m { BRANDS[i].words[0] } else { "" }
    }

    #[test]
    fn names_find_their_marks() {
        assert_eq!(brand(of_folder("/data/jelly")), "jellyfin");
        assert_eq!(brand(of_folder("/opt/npm/data")), "npm");
        assert_eq!(brand(of_folder("/mnt/disk/appdata")), "docker");
        assert_eq!(of_folder("/mnt/hdd_media"), Mark::Line(L::HardDrive));
        assert_eq!(of_folder("/mnt/disk/jelly/filme/"), Mark::Line(L::Film));
        assert_eq!(of_folder("/boot/config"), Mark::Line(L::Settings2));
        assert_eq!(of_folder("/srv/canvas"), Mark::Line(L::Folder));
        assert_eq!(of_folder("/"), Mark::Line(L::Folder));
        let mut h = Host::new("Unraid", "192.0.2.4");
        assert_eq!(brand(of_host(&h)), "unraid");
        (h.name, h.kind) = ("Box".into(), HostKind::Nas);
        assert_eq!(of_host(&h), Mark::Kind(HostKind::Nas));
    }

    #[test]
    fn a_picked_icon_wins_and_every_id_is_one_mark() {
        let mut h = Host::new("Unraid", "192.0.2.4");
        h.icon = Some("nas".into());
        assert_eq!(of_host(&h), Mark::Kind(HostKind::Nas));
        h.icon = Some("from a newer leaf".into());
        assert_eq!(brand(of_host(&h)), "unraid");
        let ids: Vec<&str> = PICKS.iter().map(|p| p.0).chain(BRANDS.iter().map(|b| b.words[0])).chain(HostKind::ALL.iter().map(|k| k.id())).collect();
        assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), ids.len());
        assert!(ids.iter().all(|i| by_id(i).is_some()));
    }

    /// (`LEAF_MARK_SHEET=<file.pam>` also writes them side by side as one picture, to be looked at)
    #[test]
    fn every_brand_can_be_drawn() {
        let mut sheet = vec![0u8; 32 * 32 * 4 * BRANDS.len()];
        for (n, b) in BRANDS.iter().enumerate() {
            let im = crate::icon_pack::render(b.svg.as_bytes(), "x.svg", 32, Some([255, 255, 255])).unwrap_or_else(|| panic!("{}", b.name));
            let inked = im.data.chunks(4).filter(|p| p[3] > 100).count();
            assert!(inked > 100, "{} has only {inked} of 1024 pixels: too thin for the sidebar", b.name);
            for y in 0..32 {
                let at = (y * BRANDS.len() + n) * 128;
                sheet[at..at + 128].copy_from_slice(&im.data[y * 128..(y + 1) * 128]);
            }
        }
        if let Some(f) = std::env::var_os("LEAF_MARK_SHEET") {
            let mut out = format!("P7\nWIDTH {}\nHEIGHT 32\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n", 32 * BRANDS.len()).into_bytes();
            out.extend(sheet);
            std::fs::write(f, out).unwrap();
        }
    }
}
