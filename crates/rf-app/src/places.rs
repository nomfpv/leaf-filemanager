//! Shared sidebar/home data: drives and pinned folders, loaded off the UI thread.

use std::path::PathBuf;

use gpui_kit::assets::IconName as L;
use gpui_kit::*;
use leaf_sys::drives::{Release, ReleaseError, Unmounted};
use leaf_sys::{Drive, DriveKind, KnownFolder};

/// The drives to list, less those the user hides by the folder they are mounted at (Linux; on Windows the backend drops the
/// hidden letters itself).
pub(crate) fn without_hidden(drives: Vec<Drive>, hidden: &[String]) -> Vec<Drive> {
    if cfg!(windows) {
        return drives;
    }
    drives.into_iter().filter(|d| !hidden.iter().any(|h| std::path::Path::new(h) == d.root)).collect()
}

/// The name of a volume that is not mounted: its label, else its size.
pub fn volume_name(v: &Unmounted) -> String {
    if v.label.is_empty() { format!("{} {}", rf_core::format::size(v.size), crate::t!("volume")) } else { v.label.clone() }
}

pub fn volume_icon(v: &Unmounted) -> L {
    if v.removable { L::Usb } else { L::HardDrive }
}

/// Mounts a volume off the UI thread; `then` gets the folder it shows in (to open it).
pub fn mount_volume(v: Unmounted, then: impl FnOnce(PathBuf, &mut Window, &mut App) + 'static, window: &mut Window, cx: &mut App) {
    let work = cx.background_spawn(async move { leaf_sys::drives::mount_volume(&v.device) });
    window
        .spawn(cx, async move |cx| {
            let got = work.await;
            let _ = cx.update(|window, cx| match got {
                Ok(root) => then(root, window, cx),
                Err(e) => crate::prompt::notice(crate::t!("The drive could not be mounted"), e, window, cx),
            });
        })
        .detach();
}

/// "Eject" / "Unmount" of a drive's menu.
pub fn release_drive(root: PathBuf, how: Release, window: &mut Window, cx: &mut App) {
    let work = cx.background_spawn(async move { leaf_sys::drives::release(&root) });
    window
        .spawn(cx, async move |cx| {
            let Err(e) = work.await else { return };
            let title = match how {
                Release::Eject => crate::t!("The drive could not be ejected"),
                Release::Unmount => crate::t!("The drive could not be unmounted"),
            };
            let why = match e {
                ReleaseError::Busy => crate::t!("The drive is in use. Close the files and programs that use it, then try again.").to_string(),
                ReleaseError::Failed(words) => words,
            };
            let _ = cx.update(|window, cx| crate::prompt::notice(title, why, window, cx));
        })
        .detach();
}

/// Drive display name with the generic fallback labels translated ("Yerel Disk (C:)").
pub fn drive_name(d: &Drive) -> String {
    if d.label.is_empty() {
        let kind = match d.kind {
            DriveKind::Removable => crate::t!("USB Drive"),
            DriveKind::Network => crate::t!("Network Drive"),
            DriveKind::Optical => crate::t!("DVD Drive"),
            _ => crate::t!("Local Disk"),
        };
        match d.letter {
            Some(l) => format!("{kind} ({l}:)"),
            None => format!("{kind} ({})", d.root.display()),
        }
    } else {
        d.display_name()
    }
}

#[derive(Clone)]
pub struct Pinned {
    pub title: String,
    pub path: PathBuf,
    pub icon: L,
}

#[derive(Clone)]
pub struct Recent {
    pub name: String,
    pub target: PathBuf,
    pub used_ms: i64,
    pub is_dir: bool,
}

/// Windows' own "recent items" (%APPDATA%\Microsoft\Windows\Recent\*.lnk), newest first.
fn load_recent(limit: usize) -> Vec<Recent> {
    let Some(dir) = dirs::data_dir().map(|d| d.join("Microsoft").join("Windows").join("Recent")) else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut links: Vec<(std::time::SystemTime, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    links.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<Recent> = Vec::new();
    for (t, link) in links.into_iter().take(limit * 3) {
        let Ok(info) = leaf_sys::shortcut::resolve(&link) else { continue };
        if info.target.as_os_str().is_empty() || out.iter().any(|r| r.target == info.target) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&info.target) else { continue };
        out.push(Recent {
            name: info.target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            target: info.target,
            used_ms: t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0),
            is_dir: meta.is_dir(),
        });
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Cloud folders (OneDrive, Dropbox, iCloud, Google Drive) and WSL distributions.
fn load_cloud_and_wsl() -> Vec<Pinned> {
    let mut out = Vec::new();
    let mut add = |title: String, path: PathBuf, icon: L| {
        let same = |p: &Pinned| rf_core::pathkey::name_eq(&p.path.to_string_lossy(), &path.to_string_lossy());
        if path.is_dir() && !out.iter().any(same) {
            out.push(Pinned { title, path, icon });
        }
    };
    for (var, title) in [("OneDriveConsumer", "OneDrive"), ("OneDriveCommercial", "OneDrive (Work)"), ("OneDrive", "OneDrive")] {
        if let Some(v) = std::env::var_os(var) {
            add(title.into(), PathBuf::from(v), L::Cloud);
        }
    }
    if let Some(home) = dirs::home_dir() {
        add("iCloud Drive".into(), home.join("iCloudDrive"), L::Cloud);
        add("Dropbox".into(), home.join("Dropbox"), L::Cloud);
    }
    if let Some(local) = dirs::data_local_dir() {
        // Dropbox records its real location in info.json
        if let Ok(t) = std::fs::read_to_string(local.join("Dropbox").join("info.json")) {
            if let Some(i) = t.find("\"path\": \"") {
                let rest = &t[i + 9..];
                if let Some(j) = rest.find('"') {
                    add("Dropbox".into(), PathBuf::from(rest[..j].replace("\\\\", "\\")), L::Cloud);
                }
            }
        }
    }
    for letter in ['G', 'H'] {
        add("Google Drive".into(), PathBuf::from(format!("{letter}:\\My Drive")), L::Cloud);
    }
    // every other sync root Windows knows (issue 141: Proton Drive, pCloud, Nextcloud, Box, MEGA ...), as Explorer lists them; one
    // that is already in the list above (OneDrive) stays as it is
    for r in leaf_sys::syncroots::list() {
        add(r.name, r.path, L::Cloud);
    }
    // WSL distributions registered for this user
    for name in leaf_sys::registry::wsl_distributions() {
        let path = PathBuf::from(format!(r"\\wsl.localhost\{name}"));
        out.push(Pinned { title: format!("WSL: {name}"), path, icon: L::SquareTerminal });
    }
    out
}

pub struct Places {
    pub drives: Vec<Drive>,
    /// Volumes that are not mounted (Linux; Windows mounts them itself).
    pub volumes: Vec<Unmounted>,
    pub cloud: Vec<Pinned>,
    pub pinned: Vec<Pinned>,
    pub recent: Vec<Recent>,
    pub libraries: Vec<leaf_sys::libraries::Library>,
    /// Network locations ("Add a network location" shortcuts): (name, target).
    pub network: Vec<(String, std::path::PathBuf)>,
    /// Servers the local network announces (`None` until the look-up is done; it takes seconds, so it runs once, apart from `refresh`).
    pub servers: Option<Vec<(String, std::path::PathBuf)>>,
    /// Devices under This PC that are not drives (MTP phones, cameras): browsed as shell
    /// folders.
    pub devices: Vec<leaf_sys::shellfolder::ShellChild>,
    pub loaded: bool,
    /// The recent items and the cloud / WSL entries are in too (they come a little after `loaded`: see `refresh`).
    pub extras_loaded: bool,
    _task: Option<Task<()>>,
    _disco: Option<Task<()>>,
}

impl Places {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut this =
            Self { drives: Vec::new(), volumes: Vec::new(), cloud: Vec::new(), pinned: Vec::new(), recent: Vec::new(), libraries: Vec::new(), network: Vec::new(), servers: None, devices: Vec::new(), loaded: false, extras_loaded: false, _task: None, _disco: None };
        this.refresh(cx);
        this.discover_servers(cx);
        // the drives the user hides (Settings > Files and folders, a drive's own menu) leave and come back at once
        let mut hidden = leaf_sys::drives::hidden();
        // and the pins, when they change anywhere (a pinned folder deleted or renamed: `pins_follow`)
        let mut pins = cx.global::<crate::settings::Settings>().pinned.clone();
        let mut hidden_roots = cx.global::<crate::settings::Settings>().hidden_drives.clone();
        cx.observe_global::<crate::settings::Settings>(move |p, cx| {
            let now = leaf_sys::drives::hidden();
            let now_pins = cx.global::<crate::settings::Settings>().pinned.clone();
            let now_roots = cx.global::<crate::settings::Settings>().hidden_drives.clone();
            if now != hidden || now_pins != pins || now_roots != hidden_roots {
                hidden = now;
                hidden_roots = now_roots;
                pins = now_pins;
                p.refresh(cx);
            }
        })
        .detach();
        // Notice drives appearing/disappearing (USB, network mappings) without any shell hooks.
        cx.spawn(async move |this, cx| {
            let mut mask = leaf_sys::drives::drive_mask();
            let mut beat = 0u32;
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                let now = leaf_sys::drives::drive_mask();
                beat += 1;
                // (a list the backend keeps: reading it waits for nothing)
                let volumes = leaf_sys::drives::unmounted();
                if this
                    .update(cx, |p, cx| {
                        if p.volumes != volumes {
                            p.volumes = volumes;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                // (with an extension registered the drives are also read every half minute, so it hears of free space changing)
                if now != mask || (beat % 10 == 0 && crate::ext::active()) {
                    mask = now;
                    if this.update(cx, |p, cx| p.refresh(cx)).is_err() {
                        break;
                    }
                    continue;
                }
                // The free space of the local drives, live as in Explorer (the owner, 2026-12-18: the drives' free space did not
                // update). Only the local kinds are asked (a network or optical drive can stall), and only while leaf is in front;
                // the list is drawn again only when a number changed.
                if !leaf_sys::window::app_in_front() {
                    continue;
                }
                let Ok(roots) = this.update(cx, |p, _| {
                    p.drives
                        .iter()
                        .filter(|d| d.total > 0 && matches!(d.kind, DriveKind::Fixed | DriveKind::Removable | DriveKind::RamDisk))
                        .map(|d| d.root.clone())
                        .collect::<Vec<_>>()
                }) else {
                    break;
                };
                if roots.is_empty() {
                    continue;
                }
                let free = cx
                    .background_spawn(async move { roots.into_iter().map(|r| (leaf_sys::fileattr::free_space(&r), r)).collect::<Vec<_>>() })
                    .await;
                let alive = this.update(cx, |p, cx| {
                    let mut changed = false;
                    for (f, root) in free {
                        if f == 0 {
                            continue;
                        }
                        if let Some(d) = p.drives.iter_mut().find(|d| d.root == root)
                            && d.free != f
                        {
                            d.free = f;
                            changed = true;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        // Phones come and go without a drive letter: ask the shell when the system says a device came or went (and a few times
        // after that, as the shell is a moment behind), else once a minute for what says nothing (Phone Link's). Off the UI
        // thread, and the list is only replaced when it changed. Not while no window is in front
        // of the user (minimised, or another app active): enumerating This PC loads shell
        // extensions and can touch the drives; the look happens again when one comes back.
        cx.spawn(async move |this, cx| {
            let (mut seen, mut looked, mut again) = (None, std::time::Instant::now(), 0u8);
            loop {
                let changes = leaf_sys::removal::device_changes();
                let changed = seen != Some(changes);
                if !leaf_sys::window::app_in_front() || !devices_due(changed, again, looked.elapsed()) {
                    cx.background_executor().timer(std::time::Duration::from_secs(5)).await;
                    if this.upgrade().is_none() {
                        break;
                    }
                    continue;
                }
                again = if changed { 3 } else { again.saturating_sub(1) };
                (seen, looked) = (Some(changes), std::time::Instant::now());
                let found = cx.background_spawn(async move { leaf_sys::shellfolder::devices() }).await;
                let alive = this
                    .update(cx, |p, cx| {
                        if p.devices != found {
                            p.devices = found;
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_secs(5)).await;
            }
        })
        .detach();
        this
    }

    /// Asks the network for its servers (avahi, smbtree: seconds) on a worker, once; the sidebar's Network section lists them.
    fn discover_servers(&mut self, cx: &mut Context<Self>) {
        if !leaf_sys::network::DISCOVERS || crate::mockup_demo::on() {
            return;
        }
        let work = cx.background_spawn(async move {
            leaf_sys::network::servers().into_iter().map(|s| (s.name, std::path::PathBuf::from(s.uri))).collect::<Vec<_>>()
        });
        self._disco = Some(cx.spawn(async move |this, cx| {
            let found = work.await;
            let _ = this.update(cx, |p, cx| {
                p.servers = Some(found);
                cx.notify();
            });
        }));
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        // LEAF_MOCKUP_DEMO: the mockup's places only (no drive, no cloud folder, nothing of this PC)
        if crate::mockup_demo::on() {
            self.pinned = crate::mockup_demo::pinned();
            self.loaded = true;
            self.extras_loaded = true;
            cx.notify();
            return;
        }
        let user_pins = cx.try_global::<crate::settings::Settings>().and_then(|s| s.pinned.clone());
        // Two pieces of work, so that the sidebar does not wait for the slow one. The recent items ask the disk about the place each
        // one names (a stat each), and so do the cloud entries (OneDrive, Dropbox, Google Drive...); a place that has to wake up first
        // (an offline share, a sleeping disk, a WSL folder opened lately) answers after seconds. The WSL distributions are read from
        // the registry and cost nothing. The pinned folders and the drives need none of that.
        // The lists are not complete until the second piece is in, so the jump list waits for it again after a refresh.
        self.extras_loaded = false;
        let work = cx.background_spawn(async move {
            let known = leaf_sys::known_folders();
            let pinned = match user_pins {
                None => known
                    .into_iter()
                    .map(|(k, path)| Pinned { title: k.title().to_string(), path, icon: known_icon(k) })
                    .collect::<Vec<_>>(),
                Some(paths) => paths
                    .into_iter()
                    .map(|path| match known.iter().find(|(_, p)| *p == path) {
                        Some((k, _)) => Pinned { title: k.title().to_string(), path, icon: known_icon(*k) },
                        None => Pinned {
                            title: rf_core::history::display_name(&path),
                            path,
                            icon: L::Folder,
                        },
                    })
                    .collect(),
            };
            // (less the drives the user hides and the ones Explorer hides; those hidden by folder go below)
            let drives = leaf_sys::drives::visible_drives();
            let libraries = leaf_sys::libraries::list();
            let network = leaf_sys::network::network_shortcuts();
            (pinned, drives, libraries, network)
        });
        let extras = cx.background_spawn(async move {
            let recent = load_recent(14);
            // the localized names the jump list and the Home view show for these folders are read here, on this thread: the
            // drawing only looks in the cache (see leaf_sys::localized::label_if_known)
            leaf_sys::localized::warm(recent.iter().filter(|r| r.is_dir).flat_map(|r| crate::nav_touch::label_paths(&r.target)));
            (recent, load_cloud_and_wsl())
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let (pinned, drives, libraries, network) = work.await;
            // the names of the pinned folders and of the folders above them (the breadcrumb of a click on a pin), read off the UI
            // thread and not in the piece the sidebar waits for
            let pin_paths: Vec<PathBuf> = pinned.iter().flat_map(|p| crate::nav_touch::label_paths(&p.path)).collect();
            let pin_names = cx.background_spawn(async move { leaf_sys::localized::warm(pin_paths) });
            let _ = this.update(cx, |p, cx| {
                p.pinned = pinned;
                // (Linux) a mount that was listed and is gone (ejected, pulled out): the tabs on it go Home, as on Windows
                // (an empty list is a mount table that could not be read, not every drive ejected: "/" is always one)
                if cfg!(not(windows)) && !drives.is_empty() {
                    for gone in p.drives.iter().filter(|old| !drives.iter().any(|d| d.root == old.root)) {
                        let root = gone.root.clone();
                        cx.defer(move |cx| crate::workspace::release_mount(&root, cx));
                    }
                }
                let drives = without_hidden(drives, &cx.global::<crate::settings::Settings>().hidden_drives);
                if crate::ext::active() {
                    let space: Vec<(PathBuf, u64, u64)> = drives.iter().map(|d| (d.root.clone(), d.free, d.total)).collect();
                    crate::ext::note_drives(&space, cx);
                }
                p.drives = drives;
                p.volumes = leaf_sys::drives::unmounted();
                p.libraries = libraries;
                p.network = network;
                p.loaded = true;
                cx.notify();
            });
            let (recent, cloud) = extras.await;
            let _ = this.update(cx, |p, cx| {
                p.recent = recent;
                p.cloud = cloud;
                p.extras_loaded = true;
                cx.notify();
            });
            if pin_names.await > 0 {
                // a pinned folder has a localized name: the views that show it are drawn again
                let _ = this.update(cx, |_, cx| cx.notify());
            }
            // a drive that did not answer in time (a mapped share whose server is gone takes 20 s to fail) was listed without its
            // label and size; once its answer is in, the drives are listed once more (that list waits for nobody)
            if leaf_sys::drives::pending() {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while leaf_sys::drives::pending() && std::time::Instant::now() < until {
                    cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
                }
                let drives = cx.background_spawn(async move { leaf_sys::drives::visible_drives() }).await;
                let _ = this.update(cx, |p, cx| {
                    p.drives = without_hidden(drives, &cx.global::<crate::settings::Settings>().hidden_drives);
                    cx.notify();
                });
            }
        }));
    }
}

pub fn known_icon(k: KnownFolder) -> L {
    match k {
        KnownFolder::Desktop => L::Monitor,
        KnownFolder::Downloads => L::Download,
        KnownFolder::Documents => L::FileText,
        KnownFolder::Pictures => L::Image,
        KnownFolder::Music => L::Music,
        KnownFolder::Videos => L::Video,
        KnownFolder::Profile => L::House,
    }
}

pub fn drive_icon(d: &Drive) -> L {
    match d.kind {
        DriveKind::Removable => L::Usb,
        DriveKind::Network => L::Network,
        DriveKind::Optical => L::Disc3,
        _ => L::HardDrive,
    }
}

/// The user's pins after `from` was deleted (`to` None) or moved or renamed to `to`: a pin on `from` or inside it goes, or follows it.
/// `None` when no pin is touched.
///
/// WHY (the owner, trying 0.8.8's sidebar menu on 2026-11-17: "sidebarda siliyorum. dosya siliniyor ama sidebarda görünmeye devam
/// ediyor"): the pins are a list in the settings, and deleting or renaming the folder did not touch it.
pub fn pins_after(pins: &[std::path::PathBuf], from: &std::path::Path, to: Option<&std::path::Path>) -> Option<Vec<std::path::PathBuf>> {
    let touched = |p: &std::path::PathBuf| p.starts_with(from);
    if !pins.iter().any(touched) {
        return None;
    }
    Some(
        pins.iter()
            .filter_map(|p| match (p.strip_prefix(from), to) {
                (Ok(_), None) => None,
                (Ok(rest), Some(to)) => Some(if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) }),
                (Err(_), _) => Some(p.clone()),
            })
            .collect(),
    )
}

/// Applies [`pins_after`] to the user's own pin list (the default pins, when the user never changed them, are the known folders and
/// stay as they are).
pub fn pins_follow(cx: &mut App, from: &std::path::Path, to: Option<&std::path::Path>) {
    let Some(list) = cx.global::<crate::settings::Settings>().pinned.clone() else { return };
    if let Some(next) = pins_after(&list, from, to) {
        crate::settings::update(cx, move |s| s.pinned = Some(next));
    }
}

/// The user's pins after `moves` (renames and moves, old and new path, a whole batch at once). `None` when no pin is touched.
pub fn pins_moved(pins: &[std::path::PathBuf], moves: &[(std::path::PathBuf, std::path::PathBuf)]) -> Option<Vec<std::path::PathBuf>> {
    let now: Vec<_> = pins.iter().map(|p| rf_core::pathkey::after_moves(p, moves).unwrap_or_else(|| p.clone())).collect();
    (now != pins).then_some(now)
}

/// Applies [`pins_moved`] to the user's own pin list; called for every rename and move (`tags::follow`).
pub fn pins_follow_moves(cx: &mut App, moves: &[(std::path::PathBuf, std::path::PathBuf)]) {
    let Some(list) = cx.global::<crate::settings::Settings>().pinned.clone() else { return };
    if let Some(next) = pins_moved(&list, moves) {
        crate::settings::update(cx, move |s| s.pinned = Some(next));
    }
}

/// Which of `pins` went with a delete of `deleted`: those on or inside a deleted item that are `gone` now.
fn pins_gone(pins: &[std::path::PathBuf], deleted: &[std::path::PathBuf], gone: impl Fn(&std::path::Path) -> bool) -> Vec<std::path::PathBuf> {
    pins.iter().filter(|p| deleted.iter().any(|d| p.starts_with(d)) && gone(p)).cloned().collect()
}

/// After a delete of `deleted`, however it ended: the pins of what is really gone leave the sidebar. A folder that is still there
/// (in use, cancelled) keeps its pin.
pub fn pins_follow_deleted(cx: &mut App, deleted: &[std::path::PathBuf]) {
    let Some(list) = cx.global::<crate::settings::Settings>().pinned.clone() else { return };
    for p in pins_gone(&list, deleted, |p| std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)) {
        pins_follow(cx, &p, None);
    }
}

#[cfg(test)]
mod pins_follow_tests {
    use super::{pins_after, pins_gone, pins_moved};
    use crate::test_paths::osp;
    use std::path::Path;

    /// A delete takes the pins of what is gone, not of what stayed (in use, cancelled) nor of what was not deleted.
    #[test]
    fn a_delete_takes_only_the_pins_of_what_is_gone() {
        let pins = [osp(r"C:\a\Work"), osp(r"C:\a\Work\kept"), osp(r"D:\Photos")];
        let gone = |p: &Path| p != pins[1];
        assert_eq!(pins_gone(&pins, &[osp(r"C:\a\Work")], gone), [pins[0].clone()]);
    }

    /// A bulk rename that swaps two names must not send a pin there and back.
    #[test]
    fn pins_follow_a_whole_batch_at_once() {
        let pins = vec![osp(r"C:\a\one"), osp(r"C:\a\two\inner"), osp(r"D:\Photos")];
        let moves = [(osp(r"C:\a\one"), osp(r"C:\a\two")), (osp(r"C:\a\two"), osp(r"C:\a\one"))];
        assert_eq!(pins_moved(&pins, &moves), Some(vec![osp(r"C:\a\two"), osp(r"C:\a\one\inner"), osp(r"D:\Photos")]));
        assert_eq!(pins_moved(&pins, &[(osp(r"E:\x"), osp(r"E:\y"))]), None);
    }

    #[test]
    fn a_pin_goes_with_its_folder_or_follows_it() {
        let pins = vec![osp(r"C:\a\Work"), osp(r"C:\a\Work\inner"), osp(r"D:\Photos")];
        assert_eq!(pins_after(&pins, &osp(r"C:\a\Work"), None), Some(vec![osp(r"D:\Photos")]), "deleted: it and what was inside go");
        assert_eq!(
            pins_after(&pins, &osp(r"C:\a\Work"), Some(&osp(r"C:\a\Job"))),
            Some(vec![osp(r"C:\a\Job"), osp(r"C:\a\Job\inner"), osp(r"D:\Photos")])
        );
        assert_eq!(pins_after(&pins, &osp(r"C:\a\Wor"), None), None, "a name that only starts the same is another folder");
        assert_eq!(pins_after(&pins, &osp(r"E:\x"), None), None);
    }
}

/// Whether This PC is to be listed again for its phones and cameras.
fn devices_due(changed: bool, again: u8, since: std::time::Duration) -> bool {
    changed || again > 0 || since >= std::time::Duration::from_secs(60)
}

#[cfg(test)]
mod device_tick_tests {
    #[test]
    fn this_pc_is_listed_after_a_device_change_and_else_once_a_minute() {
        use std::time::Duration;
        assert!(super::devices_due(true, 0, Duration::ZERO));
        assert!(super::devices_due(false, 1, Duration::from_secs(5)));
        assert!(!super::devices_due(false, 0, Duration::from_secs(55)));
        assert!(super::devices_due(false, 0, Duration::from_secs(60)));
    }
}
