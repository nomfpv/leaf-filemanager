//! Saved hosts in the app (W1b): the list from `hosts.toml` in the config folder, shared by the Settings page "Hosts", the
//! sidebar section, the Servers page and the Home widget (only while there are hosts). Opening a host goes to its address as a remote place
//! (SFTP, FTP and FTPS through `leaf-remote`); a scheme with no backend yet says that connecting is not built yet.
//!
//! The file never holds a password or another secret (see `rf_core::hosts`).

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::Location;
use rf_core::hosts::{FileAccess, Host, HostKind, Hosts};
use rf_core::vpath::VPath;

use crate::settings_view::{button, card, card_body_with, section, shell};
use crate::t;
use crate::theme::Palette;

struct Store(Hosts);
impl Global for Store {}

/// Reads the saved hosts, once.
pub fn ensure(cx: &mut App) {
    if !cx.has_global::<Store>() {
        let hosts = crate::settings::app_dir().map(|d| Hosts::open(&d)).unwrap_or_default();
        cx.set_global(Store(hosts));
    }
}

/// The saved hosts (read from the config folder at the first use).
pub fn all(cx: &mut App) -> Vec<Host> {
    ensure(cx);
    let mut hosts = cx.global::<Store>().0.hosts.clone();
    // the remotes rclone knows (when it is installed): listed beside the saved hosts, never written to hosts.toml
    for r in leaf_remote::rclone::remotes_cached() {
        if !hosts.iter().any(|h| h.scheme == "rclone" && h.host == r) {
            let mut h = Host::new(&format!("rclone: {r}"), &r);
            h.scheme = "rclone".into();
            hosts.push(h);
        }
    }
    hosts
}

/// Whether the row `h` is a remote of rclone's own configuration (see `all`): there is nothing of leaf's to remove.
fn from_rclone(saved: &[Host], h: &Host) -> bool {
    h.scheme == "rclone" && !saved.iter().any(|s| s.scheme == "rclone" && s.host == h.host)
}

fn change(cx: &mut App, f: impl FnOnce(&mut Hosts)) {
    all(cx);
    let store = cx.global_mut::<Store>();
    f(&mut store.0);
    let hosts = store.0.clone();
    if let Some(dir) = crate::settings::app_dir() {
        // (a few hundred bytes; written on a worker all the same)
        std::thread::spawn(move || {
            if let Err(e) = hosts.save(&dir) {
                log::warn!("hosts: could not save {}: {e}", dir.join(rf_core::hosts::FILE_NAME).display());
            }
        });
    }
    cx.refresh_windows();
}

/// What goes with a saved server when it is removed from the list.
fn removal_note(h: &Host) -> String {
    let list = t!("The server is taken out of the list. Nothing on the server itself is deleted.");
    match h.bookmarks.len() {
        0 => list.to_string(),
        1 => format!("{list}\n\n{}", t!("Its bookmark is removed with it.")),
        n => format!("{list}\n\n{} {n}", t!("Bookmarks removed with it:")),
    }
}

/// "Remove" on a saved server: asks first, there is no way back.
fn ask_remove(h: Host, window: &mut Window, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let title = format!("{} {}?", t!("Remove the server"), h.name);
    let message = removal_note(&h);
    let remove = Button::new(t!("Remove"), Kind::Danger, move |_, _, cx| {
        let name = h.name.clone();
        change(cx, move |hs| hs.hosts.retain(|o| o.name != name));
        Ok(())
    });
    // (Enter presses the primary button: Cancel)
    let cancel = Button::new(t!("Cancel"), Kind::Primary, |_, _, _| Ok(()));
    crate::prompt::show(title, Some(message), None, vec![remove, cancel], window, cx);
}

/// Where opening the host goes: its start folder as a remote place; an SFTP or FTP host without one opens in the folder the
/// server logs the user into (`/~`).
pub fn location(h: &Host) -> Option<Location> {
    // an SMB host on Windows: `\\host\share` (or `\\host`, its list of shares) through the system's own SMB
    if cfg!(windows)
        && h.scheme.eq_ignore_ascii_case("smb")
        && let Some(unc) = leaf_remote::smb::unc_of(&h.address())
    {
        leaf_remote::smb::mark_opened_here(&unc);
        return Some(Location::Path(unc));
    }
    let v = VPath::parse(&h.address()).ok()?;
    let login_folder = ["sftp", "ftp", "ftps"].iter().any(|s| h.scheme.eq_ignore_ascii_case(s));
    let v = if h.start_path.is_none() && login_folder { v.with_path("/~") } else { v };
    Some(Location::Remote(v))
}

/// A bookmark of the host as a place.
pub fn bookmark_location(h: &Host, path: &str) -> Option<Location> {
    let v = VPath::parse(&h.address()).ok()?;
    // (an SMB host's bookmark on Windows is a folder of the share, `\\host\share\dir`)
    Some(crate::remote::place_of(v.with_path(path)))
}

/// "Bookmark this folder" in a folder of a Windows share (`\\host\share\dir`): the bookmark of its saved `smb://` host. `None`: no
/// saved host is this server (or the path is no share folder).
pub fn toggle_unc_bookmark(p: &std::path::Path, cx: &mut App) -> Option<bool> {
    let rest = p.to_str()?.strip_prefix(r"\\")?;
    let (host, share_path) = rest.split_once('\\')?;
    if host.is_empty() || host.starts_with(['?', '.']) || share_path.trim_matches('\\').is_empty() {
        return None;
    }
    let path = format!("/{}", share_path.trim_matches('\\').replace('\\', "/"));
    all(cx);
    let mut done = None;
    change(cx, |hs| done = hs.toggle_smb_bookmark(host, &path));
    done
}

/// "Bookmark this folder": adds the remote folder to its saved host, or removes the bookmark. Returns what was done (`None`: no
/// saved host is this server).
pub fn toggle_bookmark(v: &VPath, cx: &mut App) -> Option<bool> {
    all(cx);
    let mut done = None;
    change(cx, |hs| done = hs.toggle_bookmark(v));
    done
}

/// The entry "Bookmark" saves for a server that has none: what its address says, named after the machine.
fn entry_for(hosts: &[Host], v: &VPath) -> Host {
    let mut name = v.host().to_string();
    let mut n = 1;
    while hosts.iter().any(|h| h.name.eq_ignore_ascii_case(&name)) {
        n += 1;
        name = format!("{} ({n})", v.host());
    }
    let mut h = Host::new(&name, v.host());
    h.scheme = v.scheme().to_string();
    h.port = v.port();
    h.user = v.user().map(str::to_string);
    h.kind = HostKind::guess(&h);
    h
}

/// "Bookmark this folder" where the server of `v` is not saved: offers to save it; `bookmark` then adds the folder to it.
pub fn offer_to_save(v: VPath, bookmark: impl Fn(&mut Hosts) + 'static, window: &mut Window, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let message = format!("{}\n\n{}", v.host(), t!("This server is not in the saved hosts. Save it and bookmark this folder? No password is kept in the list."));
    let save = Button::new(t!("Save and bookmark"), Kind::Primary, move |_, _, cx| {
        let h = entry_for(&all(cx), &v);
        // (one change, so one write of the file)
        change(cx, |hs| {
            hs.hosts.push(h);
            bookmark(hs);
        });
        Ok(())
    });
    crate::prompt::show(t!("Bookmark this folder"), Some(message), None, vec![save, Button::cancel()], window, cx);
}

/// The host's bookmarked folders in the sidebar: shown, or folded away.
pub fn toggle_unfolded(name: &str, cx: &mut App) {
    let name = name.to_string();
    change(cx, move |hs| {
        if let Some(h) = hs.hosts.iter_mut().find(|h| h.name == name) {
            h.unfolded = !h.unfolded;
        }
    });
}

/// Takes a bookmark off the host (its folder on the server stays).
pub fn remove_bookmark(name: &str, path: &str, cx: &mut App) {
    let (name, path) = (name.to_string(), path.to_string());
    change(cx, move |hs| {
        if let Some(h) = hs.hosts.iter_mut().find(|h| h.name == name) {
            h.bookmarks.retain(|b| *b != path);
            h.looks.remove(&path);
        }
    });
}

/// The icon picked for a host, or (`path`) for one of its bookmarks; `None`: automatic again.
pub fn set_icon(name: &str, path: Option<&str>, icon: Option<String>, cx: &mut App) {
    let name = name.to_string();
    match path.map(str::to_string) {
        None => change(cx, move |hs| {
            if let Some(h) = hs.hosts.iter_mut().find(|h| h.name == name) {
                h.icon = icon;
            }
        }),
        Some(path) => set_look(name, path, move |l| l.icon = icon, cx),
    }
}

/// The hosts' groups, in the order they first come in the list.
pub fn groups(hosts: &[Host]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for g in hosts.iter().filter_map(|h| h.group.as_ref()) {
        if !out.contains(g) {
            out.push(g.clone());
        }
    }
    out
}

pub fn set_group(name: &str, group: Option<String>, cx: &mut App) {
    let name = name.to_string();
    change(cx, move |hs| {
        if let Some(h) = hs.hosts.iter_mut().find(|h| h.name == name) {
            h.group = group;
        }
    });
}

/// "New group": asks for its name and puts the host in it.
pub fn new_group(name: String, window: &mut Window, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let save = Button::new(t!("Save"), Kind::Primary, move |text, _, cx| {
        let text = text.unwrap_or_default().trim().to_string();
        if !text.is_empty() {
            set_group(&name, Some(text), cx);
        }
        Ok(())
    });
    crate::prompt::show(t!("New group"), None, Some((String::new(), t!("Home, work, friends").to_string())), vec![save, Button::cancel()], window, cx);
}

/// The saved host a place is on.
pub fn host_of(place: &Location, cx: &mut App) -> Option<Host> {
    if !matches!(place, Location::Remote(_) | Location::Path(_)) {
        return None;
    }
    let unc = place.path().is_some_and(|p| p.to_string_lossy().starts_with(r"\\"));
    if !unc && !matches!(place, Location::Remote(_)) {
        return None;
    }
    let hosts = all(cx);
    match place {
        Location::Remote(v) => rf_core::hosts::nearest(&hosts, v).map(|i| hosts[i].clone()),
        // (two saved shares of one server: the one the folder is in, the deeper one first)
        Location::Path(p) => hosts
            .into_iter()
            .filter_map(|h| match location(&h) {
                Some(Location::Path(root)) if p.starts_with(&root) => Some((root.components().count(), root.as_os_str().len(), h)),
                _ => None,
            })
            .max_by_key(|(n, len, _)| (*n, *len))
            .map(|(_, _, h)| h),
        _ => None,
    }
}

fn set_look(name: String, path: String, f: impl FnOnce(&mut rf_core::hosts::Look), cx: &mut App) {
    change(cx, move |hs| {
        if let Some(h) = hs.hosts.iter_mut().find(|h| h.name == name) {
            let mut l = h.looks.remove(&path).unwrap_or_default();
            f(&mut l);
            if l != Default::default() {
                h.looks.insert(path, l);
            }
        }
    });
}

/// "Rename in the sidebar": the bookmark's own name; the folder on the server keeps its name. Left empty: the folder's name again.
pub fn rename_bookmark(name: String, path: String, now: String, window: &mut Window, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let message = format!("{path}\n{}", t!("Only the name in the sidebar changes, not the folder on the server. Leave it empty for the folder's own name."));
    let save = Button::new(t!("Save"), Kind::Primary, move |text, _, cx| {
        let text = text.unwrap_or_default().trim().to_string();
        set_look(name.clone(), path.clone(), |l| l.label = (!text.is_empty()).then_some(text), cx);
        Ok(())
    });
    crate::prompt::show(t!("Rename in the sidebar"), Some(message), Some((now, String::new())), vec![save, Button::cancel()], window, cx);
}

/// The second line of a host's row: `user@host:port` and its start folder.
pub fn subtitle(h: &Host) -> String {
    let mut s = h.address();
    if let Some(j) = &h.jump {
        s.push_str(&format!("  ({} {j})", t!("via")));
    }
    if h.vpn {
        s.push_str(&format!("  ·  {}", t!("through VPN")));
    }
    s
}

/// "Add a server" (`None`) and "Edit server": the connect box.
pub fn edit_dialog(old: Option<Host>, window: &mut Window, cx: &mut App) {
    match old {
        Some(h) => crate::connect_box::edit(h, false, window, cx),
        None => crate::connect_box::open("", window, cx),
    }
}

/// Saves the list on a worker and runs `then` once it is on disk: a connection reads the key file, jump host, file access and
/// VPN of its server from the file.
fn change_then(cx: &mut App, f: impl FnOnce(&mut Hosts), then: impl FnOnce(&mut App) + 'static) {
    all(cx);
    let store = cx.global_mut::<Store>();
    f(&mut store.0);
    let hosts = store.0.clone();
    cx.refresh_windows();
    let save = cx.background_executor().spawn(async move {
        let Some(dir) = crate::settings::app_dir() else { return };
        if let Err(e) = hosts.save(&dir) {
            log::warn!("hosts: could not save {}: {e}", dir.join(rf_core::hosts::FILE_NAME).display());
        }
    });
    cx.spawn(async move |cx| {
        save.await;
        cx.update(then);
    })
    .detach();
}

/// Adds the host, or replaces the one named `old` (keeping what the connect box has no field for).
pub fn save_host(old: Option<String>, h: Host, cx: &mut App, then: impl FnOnce(&mut App) + 'static) -> Result<(), String> {
    let taken = all(cx).iter().any(|o| o.name.eq_ignore_ascii_case(&h.name) && old.as_deref().is_none_or(|n| !n.eq_ignore_ascii_case(&o.name)));
    if taken {
        return Err(t!("Another server has this name").to_string());
    }
    change_then(
        cx,
        move |hs| match old.and_then(|n| hs.hosts.iter().position(|o| o.name == n)) {
            Some(i) => {
                let mut h = h;
                h.bookmarks = std::mem::take(&mut hs.hosts[i].bookmarks);
                h.unfolded = hs.hosts[i].unfolded;
                h.icon = hs.hosts[i].icon.take();
                h.group = hs.hosts[i].group.take();
                h.looks = std::mem::take(&mut hs.hosts[i].looks);
                hs.hosts[i] = h;
            }
            None => hs.hosts.push(h),
        },
        then,
    );
    Ok(())
}

/// "Use shell access": the SFTP server of `v` is reached through shell commands from now on. A server that is not in the list
/// is added to it, for the setting to be kept.
pub fn use_shell_access(v: &VPath, cx: &mut App, then: impl FnOnce(&mut App) + 'static) {
    let hosts = all(cx);
    let at = rf_core::hosts::nearest(&hosts, v).map(|i| hosts[i].name.clone());
    let new = at.is_none().then(|| {
        let mut name = v.host().to_string();
        while hosts.iter().any(|h| h.name.eq_ignore_ascii_case(&name)) {
            name.push_str(" (shell)");
        }
        let mut h = Host::new(&name, v.host());
        h.port = v.port();
        h.user = v.user().map(str::to_string);
        h.kind = HostKind::guess(&h);
        h.access = FileAccess::Shell;
        h
    });
    change_then(
        cx,
        move |hs| match new {
            Some(h) => hs.hosts.push(h),
            None => {
                if let Some(h) = hs.hosts.iter_mut().find(|h| Some(&h.name) == at.as_ref()) {
                    h.access = FileAccess::Shell;
                }
            }
        },
        then,
    );
}

/// How a machine may be asked what it speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Direct,
    Tunnel,
    /// Set to go through leaf's VPN, which is off: not asked at all.
    Wait,
}

impl Way {
    pub fn offers(self, host: &str, cancelled: &dyn Fn() -> bool) -> Vec<leaf_remote::detect::Offer> {
        match self {
            Way::Direct => leaf_remote::detect::offers(host, cancelled),
            Way::Tunnel => leaf_remote::detect::offers_through_vpn(host, cancelled),
            Way::Wait => Vec::new(),
        }
    }
}

/// The way to `host`: through the VPN when a saved server of this name is set to it, or `vpn`.
pub fn way_to(host: &str, vpn: bool, cx: &mut App) -> Way {
    let mut h = Host::new("", host);
    h.vpn = vpn || all(cx).iter().any(|o| o.vpn && o.host.eq_ignore_ascii_case(host));
    match probe_way(&h, leaf_vpn::tunnel().is_some()) {
        ProbeWay::Direct => Way::Direct,
        ProbeWay::Tunnel => Way::Tunnel,
        ProbeWay::None => Way::Wait,
    }
}

/// "Import from OpenSSH config": the hosts of `~/.ssh/config` that are not in the list yet; says what was added and left out.
fn import(window: &mut Window, cx: &mut App) {
    let Some(path) = rf_core::hosts::ssh_config_path() else { return };
    // (with the files its Include lines name)
    let r = match rf_core::hosts::parse_ssh_config_file(&path) {
        Ok(r) => r,
        Err(e) => {
            crate::prompt::notice(t!("Import from OpenSSH config"), format!("{}: {e}", path.display()), window, cx);
            return;
        }
    };
    let mut added = 0;
    change(cx, |hs| added = hs.merge(r.hosts));
    let mut msg = format!("{} {added}", t!("Hosts added:"));
    if !r.skipped.is_empty() {
        msg.push_str(&format!("\n\n{}\n{}", t!("Left out:"), r.skipped.join("\n")));
    }
    crate::prompt::notice(t!("Import from OpenSSH config"), msg, window, cx);
}

/// Settings > Hosts.
pub fn page(p: &Palette, cx: &mut App) -> Vec<AnyElement> {
    let hosts = all(cx);
    let mut v = vec![
        card(p, L::Server, t!("Servers page"), Some(t!("All your servers, those found on the network, and their bookmarks.")), button("hosts-page", p, t!("Open"), |w, cx| w.dispatch_action(Box::new(crate::actions::ShowServers), cx))),
        card(p, L::Plus, t!("Connect to a server"), Some(t!("Type a name or an IP address: leaf finds out how the machine can be reached. No passwords are kept in the list.")), h_flex().gap_2().items_center().child(crate::guide_page::help_button(p, "hosts-help", "server")).child(button("hosts-add", p, t!("Connect"), |w, cx| edit_dialog(None, w, cx))).into_any_element()),
        card(
            p,
            L::Download,
            t!("Import from OpenSSH config"),
            Some(t!("Adds the hosts of your ~/.ssh/config and the files its Include lines name (Host, HostName, User, Port, IdentityFile, ProxyJump). Wildcard hosts and Match blocks are left out.")),
            button("hosts-import", p, t!("Import"), import),
        ),
        section(p, t!("Saved hosts")),
    ];
    if hosts.is_empty() {
        v.push(div().text_sm().text_color(p.text_secondary).child(t!("No hosts saved yet.")).into_any_element());
    }
    for (i, h) in hosts.into_iter().enumerate() {
        let (edit, remove) = (h.clone(), h.clone());
        let rclones = from_rclone(&cx.global::<Store>().0.hosts, &h);
        let controls = h_flex()
            .gap_2()
            .child(button(("host-edit", i), p, t!("Edit"), move |w, cx| edit_dialog(Some(edit.clone()), w, cx)))
            .when(!rclones, |d| d.child(button(("host-remove", i), p, t!("Remove"), move |w, cx| ask_remove(remove.clone(), w, cx))))
            // B7: deletes into leaf's trash on the server, or permanent (per host)
            .when(crate::remote::has_server_trash(&h.scheme), |d| {
                let name = h.name.clone();
                let label = if h.no_trash { t!("Server trash: off") } else { t!("Server trash: on") };
                d.child(button(("host-trash", i), p, label, move |_, cx| {
                    let name = name.clone();
                    change(cx, move |hs| {
                        if let Some(o) = hs.hosts.iter_mut().find(|o| o.name == name) {
                            o.no_trash = !o.no_trash;
                        }
                    });
                }))
            })
            // ends leaf's session with the server; an SMB or NFS host: the system's (Windows) or the mount (Linux), never forced
            .when(matches!(h.scheme.to_ascii_lowercase().as_str(), "smb" | "nfs" | "sftp" | "ftp" | "ftps" | "dav" | "davs"), |d| {
                let address = h.address();
                d.child(button(("host-disconnect", i), p, t!("Disconnect"), move |_, cx| {
                    if let Ok(v) = VPath::parse(&address) {
                        crate::remote::disconnect(&v, cx);
                    }
                }))
            })
            .into_any_element();
        let mut desc = subtitle(&h);
        match h.access {
            FileAccess::Auto => {}
            FileAccess::Sftp => desc.push_str(&format!("  ·  {}", t!("File access: SFTP"))),
            FileAccess::Shell => desc.push_str(&format!("  ·  {}", t!("File access: Shell"))),
        }
        if let Some(k) = &h.key_file {
            desc.push_str(&format!("  ·  {} {k}", t!("key")));
        }
        if rclones {
            desc.push_str(&format!("  ·  {}", t!("from rclone's configuration (\"rclone config\" changes or removes it)")));
        }
        let icon = host_icon(&h, 20., p, crate::logos::on(cx));
        v.push(shell(p).child(card_body_with(p, icon, h.name.clone().into(), Some(desc.into()), Some(controls))).into_any_element());
    }
    v.extend(saved_section(p, cx));
    v.push(
        v_flex()
            .pt_3()
            .child(div().text_xs().text_color(p.text_tertiary).child(t!(
                "SFTP servers are checked against ~/.ssh/known_hosts: a new one is asked about, one whose key changed is refused. Logging in tries your SSH agent, the key file, then asks for a password; passphrases and passwords stay in memory until leaf closes, or in the system's keyring when you tick Remember. An FTPS certificate this PC does not trust is asked about; one you trust is kept by its fingerprint. Plain FTP is not encrypted."
            )))
            .into_any_element(),
    );
    v
}

// ------------------------------------------------------------------------------------------------ saved passwords (keyring)

/// What the keyring holds for leaf (ids only, never a secret), read on a worker; `None` until the first read is back.
static SAVED: std::sync::Mutex<Option<(u64, Result<Vec<leaf_remote::SecretId>, String>)>> = std::sync::Mutex::new(None);
static READING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The list as last read, while nothing was saved or deleted since.
fn saved_now() -> Option<Result<Vec<leaf_remote::SecretId>, String>> {
    let g = SAVED.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().filter(|(at, _)| *at == leaf_remote::secrets::changes()).map(|(_, r)| r.clone())
}

/// Reads the list again from the keyring (off the UI thread), then redraws.
fn reload_saved(cx: &mut App) {
    if READING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let work = cx.background_executor().spawn(async { (leaf_remote::secrets::changes(), leaf_remote::saved_secrets()) });
    cx.spawn(async move |cx| {
        let r = work.await;
        *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        READING.store(false, std::sync::atomic::Ordering::Release);
        cx.update(|cx| cx.refresh_windows());
    })
    .detach();
}

/// Deletes these saved secrets from the keyring (and the passwords from this run's memory); a failure is told in a dialog.
fn forget(ids: Vec<leaf_remote::SecretId>, cx: &mut App) {
    let work = cx.background_executor().spawn(async move { ids.iter().filter_map(|id| leaf_remote::forget_saved(id).err()).collect::<Vec<String>>() });
    cx.spawn(async move |cx| {
        let errors = work.await;
        cx.update(|cx| {
            reload_saved(cx);
            if let Some(e) = errors.first() {
                notice_anywhere(t!("Saved passwords"), format!("{}\n\n{}", t!("A saved password could not be deleted."), crate::i18n::td(e)), cx);
            }
        });
    })
    .detach();
}

pub(crate) fn notice_anywhere(title: &'static str, text: String, cx: &mut App) {
    crate::ask_window::front(cx, move |window, cx| crate::prompt::notice(title, text, window, cx));
}

/// "Forget saved password" on a host's menu: every password saved for that server (its scheme, server, port and user), read
/// from the keyring on a worker; says what was done.
pub fn forget_for(v: &VPath, cx: &mut App) {
    let (scheme, host, port, user) = (v.scheme().to_string(), v.host().to_string(), v.port(), v.user().map(str::to_string));
    let work = cx.background_executor().spawn(async move {
        let ids: Vec<_> = leaf_remote::saved_secrets()?.into_iter().filter(|id| id.is_for(&scheme, &host, port, user.as_deref())).collect();
        let n = ids.len();
        for id in &ids {
            leaf_remote::forget_saved(id)?;
        }
        Ok::<usize, String>(n)
    });
    cx.spawn(async move |cx| {
        let r = work.await;
        cx.update(|cx| {
            reload_saved(cx);
            let text = match r {
                Ok(0) => t!("No password is saved for this host.").to_string(),
                Ok(_) => t!("The saved password was deleted from the keyring. leaf asks for it at the next connection.").to_string(),
                Err(e) => format!("{}\n\n{}", t!("A saved password could not be deleted."), crate::i18n::td(&e)),
            };
            notice_anywhere(t!("Forget saved password"), text, cx);
        });
    })
    .detach();
}

/// Settings > Hosts > "Saved passwords": the servers (and key files) whose secret is in the keyring, by name only, with
/// Forget and Forget all.
fn saved_section(p: &Palette, cx: &mut App) -> Vec<AnyElement> {
    let mut v = vec![section(p, t!("Saved passwords"))];
    let quiet = |text: String| div().text_sm().text_color(p.text_secondary).child(text).into_any_element();
    match saved_now() {
        None => {
            reload_saved(cx);
            v.push(quiet(t!("Reading the keyring…").to_string()));
        }
        Some(Err(why)) => v.push(quiet(crate::i18n::td(&why))),
        Some(Ok(ids)) if ids.is_empty() => v.push(quiet(t!("No passwords saved. Tick Remember in the password dialog to save one in the system's keyring.").to_string())),
        Some(Ok(ids)) => {
            let all = ids.clone();
            v.push(card(
                p,
                L::Lock,
                t!("Forget all"),
                Some(t!("Deletes every password and passphrase leaf saved in the system's keyring.")),
                button("saved-forget-all", p, t!("Forget all"), move |_, cx| forget(all.clone(), cx)),
            ));
            for (i, id) in ids.into_iter().enumerate() {
                let label = id.label();
                v.push(card(p, L::Lock, &label, None, button(("saved-forget", i), p, t!("Forget"), move |_, cx| forget(vec![id.clone()], cx))));
            }
        }
    }
    v
}

/// What the tile of a host shows about it: found by a short TCP connect to its port (no login, no session), and the free space
/// only while a connection to the host is open already.
#[derive(Clone, Default)]
struct Probe {
    online: Option<bool>,
    ping_ms: Option<u32>,
    free: Option<u64>,
    at: Option<std::time::Instant>,
    running: bool,
    /// Set to use leaf's VPN, which is down: not probed.
    waits_vpn: bool,
    /// The open connection reaches the files through shell commands (no SFTP there); `Some(false)`: names only from `ls`.
    shell: Option<bool>,
    /// A connection of leaf's is open now.
    connected: bool,
    /// When the host last answered (unix ms) in this run of leaf: shown on a tile that is offline now.
    seen_ms: Option<i64>,
}

#[derive(Default)]
struct Probes(std::collections::HashMap<String, Probe>);
impl Global for Probes {}

/// The probe is looked at again after this long, and only while a tile is drawn.
const PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// How a host's tile is probed: a host set to use leaf's VPN (not on the local network) only through the tunnel, and not at
/// all while it is down (a direct probe would show the server this PC's own address, and the PC's resolver its name).
#[derive(Debug, PartialEq, Eq)]
enum ProbeWay {
    Direct,
    Tunnel,
    /// It waits for the VPN.
    None,
}

fn probe_way(h: &Host, tunnel_up: bool) -> ProbeWay {
    if !h.vpn || leaf_vpn::route::is_lan_host(&h.host) {
        ProbeWay::Direct
    } else if tunnel_up {
        ProbeWay::Tunnel
    } else {
        ProbeWay::None
    }
}

/// Whether there is a server's port to knock on: an rclone remote's name is no host name, and Docker is asked, not dialled.
fn probed(h: &Host) -> bool {
    !h.scheme.eq_ignore_ascii_case("rclone") && !h.scheme.eq_ignore_ascii_case("docker")
}

fn probe_host(h: &Host, seen_before: Option<i64>) -> Probe {
    use std::net::ToSocketAddrs;
    let scheme = h.scheme.to_ascii_lowercase();
    let port = h.port.unwrap_or(match scheme.as_str() {
        "ftp" | "ftps" => 21,
        "smb" => 445,
        "dav" => 80,
        "davs" => 443,
        "nfs" => 2049,
        _ => 22,
    });
    let started = std::time::Instant::now();
    let limit = std::time::Duration::from_secs(2);
    let online = match probe_way(h, leaf_vpn::tunnel().is_some()) {
        ProbeWay::None => return Probe { waits_vpn: true, at: Some(std::time::Instant::now()), seen_ms: seen_before, ..Probe::default() },
        ProbeWay::Tunnel => leaf_vpn::dial_blocking(&h.host, port, limit).is_ok_and(|s| s.through_tunnel()),
        ProbeWay::Direct => (h.host.as_str(), port).to_socket_addrs().ok().and_then(|mut a| a.find_map(|a| std::net::TcpStream::connect_timeout(&a, limit).ok())).is_some(),
    };
    let ping_ms = online.then(|| started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32);
    let free = if online { VPath::parse(&h.address()).ok().and_then(|v| leaf_remote::free_if_connected(&v)) } else { None };
    // (never connects and runs nothing on the host: it looks at the connection that is open)
    let shell = VPath::parse(&h.address()).ok().and_then(|v| leaf_remote::shell_access(&v));
    let seen_ms = if online { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_millis() as i64) } else { seen_before };
    let connected = VPath::parse(&h.address()).ok().is_some_and(|v| leaf_remote::is_connected(&v));
    Probe { online: Some(online), ping_ms, free, at: Some(std::time::Instant::now()), running: false, waits_vpn: false, shell, connected, seen_ms }
}

/// Starts the probes of the hosts whose answer is old (the page is redrawn when one comes back).
pub(crate) fn refresh_probes<T: 'static>(hosts: &[Host], cx: &mut Context<T>) {
    if !cx.has_global::<Probes>() {
        cx.set_global(Probes::default());
    }
    for h in hosts {
        if !probed(h) {
            continue;
        }
        let (stale, seen_before) = {
            let p = cx.global_mut::<Probes>().0.entry(h.name.clone()).or_default();
            let stale = !p.running && p.at.is_none_or(|t| t.elapsed() > PROBE_EVERY);
            if stale {
                p.running = true;
            }
            (stale, p.seen_ms)
        };
        if !stale {
            continue;
        }
        let h = h.clone();
        cx.spawn(async move |this, cx| {
            let name = h.name.clone();
            let got = cx.background_spawn(async move { probe_host(&h, seen_before) }).await;
            let _ = cx.update(|cx| {
                if cx.has_global::<Probes>() {
                    cx.global_mut::<Probes>().0.insert(name, got);
                }
            });
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }
}

/// What a card says about a server: its dot, one line, and a note for a server reached without SFTP.
pub(crate) struct State {
    pub dot: Hsla,
    pub text: String,
    pub shell_note: Option<&'static str>,
}

pub(crate) fn state_of(h: &Host, p: &Palette, cx: &mut App) -> State {
    let probe = cx.default_global::<Probes>().0.get(&h.name).cloned().unwrap_or_default();
    let (dot, state) = match (probe.online, probe.ping_ms) {
        _ if !probed(h) => (p.text_tertiary, t!("Opens when used").to_string()),
        _ if probe.waits_vpn => (p.text_tertiary, t!("Waits for the VPN").to_string()),
        (Some(true), _) if probe.connected => (p.success, t!("Connected").to_string()),
        (Some(true), Some(ms)) => (p.success, format!("{} \u{b7} {ms} ms", t!("Online"))),
        (Some(true), None) => (p.success, t!("Online").to_string()),
        (Some(false), _) => match probe.seen_ms {
            Some(ms) => (p.danger, format!("{} \u{b7} {} {}", t!("Not reachable"), t!("last seen"), crate::agents::ago(ms))),
            None => (p.danger, t!("Not reachable").to_string()),
        },
        (None, _) => (p.text_tertiary, t!("Checking...").to_string()),
    };
    let text = match probe.free {
        Some(f) => format!("{state} \u{b7} {} {}", rf_core::format::size(f), t!("free")),
        None => state,
    };
    // H1: a host without SFTP, reached through shell commands
    let shell_note = match probe.shell {
        Some(true) => Some(t!("Shell access: no SFTP on this host; names with unusual characters may be limited")),
        Some(false) => Some(t!("Shell access (ls only): no SFTP on this host; items with unusual names may be shown wrong and are not deleted, moved or changed")),
        None => None,
    };
    State { dot, text, shell_note }
}

/// The Home widget: one card per host (none: the widget is left out).
pub fn widget(_: &mut crate::folder_view::FolderView, w: &crate::home::WidgetCx, cx: &mut Context<crate::folder_view::FolderView>) -> Option<AnyElement> {
    let hosts = all(cx);
    if hosts.is_empty() {
        return None;
    }
    let p = &w.p;
    refresh_probes(&hosts, cx);
    let mut grid = div().grid().grid_cols(crate::folder_view::tile_cols(w.width, 240., 340., 12.)).gap_3();
    for (i, h) in hosts.into_iter().enumerate() {
        let loc = location(&h);
        let (for_tab, for_menu) = (loc.clone(), h.name.clone());
        let State { dot, text: state, shell_note } = state_of(&h, p, cx);
        grid = grid.child(
            v_flex()
                .id(("home-host", i))
                .p_3()
                .gap_2()
                .min_w_0()
                .rounded(px(p.tile_radius))
                .bg(p.tile_bg)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .hover(|s| s.bg(p.tile_hover))
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(host_icon(&h, 28., p, crate::logos::on(cx)))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(h.name.clone()))
                                .child(div().text_xs().text_color(p.text_secondary).overflow_hidden().text_ellipsis().whitespace_nowrap().child(subtitle(&h)))
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .text_xs()
                                        .text_color(p.text_secondary)
                                        .child(div().size(px(7.)).flex_shrink_0().rounded_full().bg(dot))
                                        .child(div().overflow_hidden().text_ellipsis().whitespace_nowrap().child(state)),
                                )
                                .when_some(shell_note, |d, note| d.child(div().text_xs().text_color(p.text_tertiary).child(note))),
                        ),
                )
                .on_mouse_down(MouseButton::Right, cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.emit(crate::folder_view::FolderEvent::ServerMenu(for_menu.clone()));
                }))
                .on_mouse_down(MouseButton::Middle, cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    if let Some(l) = for_tab.clone() {
                        cx.emit(crate::folder_view::FolderEvent::OpenInNewTab(l));
                    }
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(l) = loc.clone() {
                        this.navigate(l, cx);
                    }
                })),
        );
    }
    Some(grid.into_any_element())
}

#[cfg(test)]
mod vpn_probe_tests {
    // (not `super::*`: that brings gpui's own `test` attribute in with the toolkit's prelude)
    use super::{ProbeWay, probe_way};
    use rf_core::hosts::Host;

    #[test]
    fn a_vpn_host_with_the_tunnel_down_is_never_probed() {
        let mut h = Host::new("box", "files.example.com");
        h.vpn = true;
        assert_eq!(probe_way(&h, false), ProbeWay::None, "no direct probe while the VPN is down");
        assert_eq!(probe_way(&h, true), ProbeWay::Tunnel);
        // the same host without the tick, and a ticked host on the local network: probed as before
        h.vpn = false;
        assert_eq!(probe_way(&h, false), ProbeWay::Direct);
        let mut nas = Host::new("nas", "nas.local");
        nas.vpn = true;
        assert_eq!(probe_way(&nas, false), ProbeWay::Direct);
    }
}

/// A host's icon: its system's own mark, else its kind's device.
pub(crate) fn host_icon(h: &Host, size: f32, p: &Palette, real: bool) -> AnyElement {
    crate::host_icons::mark_element(crate::host_icons::of_host(h), size, p.text_secondary, p.accent, real)
}

/// Check scripts (`demo home`): two made-up hosts in the list (in memory only, never saved) with their tiles' answers already in, so
/// nothing is dialled.
pub fn demo_hosts(cx: &mut App) {
    let _ = all(cx);
    let mut nas = Host::new("Unraid", "nas.example.com");
    nas.unfolded = true;
    nas.bookmarks = ["/mnt/hdd_media", "/mnt/nvme_media", "/mnt/usb_data", "/mnt/hdd_media/jelly", "/mnt/hdd_media/jelly/filme", "/mnt/hdd_media/jelly/serien", "/mnt/hdd_media/downloads", "/mnt/usb_data/appdata", "/mnt/nvme_media/backup", "/opt/npm/data", "/boot/config"]
        .map(String::from)
        .to_vec();
    nas.kind = HostKind::Nas;
    nas.user = Some("user".into());
    let mut box_ = Host::new("Test box", "192.0.2.10");
    box_.user = Some("user".into());
    box_.bookmarks = vec!["/srv/web".into(), "/var/log".into()];
    let hosts = vec![nas, box_];
    let now = Some(std::time::Instant::now());
    let mut probes = Probes::default();
    probes.0.insert("Unraid".into(), Probe { online: Some(true), ping_ms: Some(4), free: Some(1_800_000_000_000), at: now, ..Probe::default() });
    probes.0.insert("Test box".into(), Probe { online: Some(false), at: now, ..Probe::default() });
    cx.set_global(probes);
    cx.global_mut::<Store>().0.hosts = hosts;
}

#[cfg(test)]
mod tests {
    use super::{Host, entry_for, from_rclone, removal_note};
    use rf_core::hosts::Hosts;
    use rf_core::vpath::VPath;

    #[test]
    fn a_remote_of_rclones_configuration_offers_no_remove() {
        let mut listed = Host::new("rclone: drive", "drive");
        listed.scheme = "rclone".into();
        assert!(from_rclone(&[], &listed));
        assert!(!from_rclone(std::slice::from_ref(&listed), &listed), "one saved in leaf can be removed");
        assert!(!from_rclone(&[], &Host::new("nas", "nas.local")));
    }

    #[test]
    fn a_server_saved_from_its_folder_takes_the_bookmark() {
        let v = VPath::parse("sftp://me@nas.local:2222/srv/logs").unwrap();
        let taken = Host::new("nas.local", "nas.local");
        let h = entry_for(std::slice::from_ref(&taken), &v);
        assert_eq!(h.name, "nas.local (2)");
        let mut hosts = Hosts { hosts: vec![taken, h] };
        assert_eq!(hosts.toggle_bookmark(&v), Some(true));
        assert_eq!(hosts.hosts[1].bookmarks, ["/srv/logs"]);
    }

    #[test]
    fn removing_a_server_names_the_bookmarks_that_go() {
        let mut h = Host::new("nas", "nas.local");
        assert!(!removal_note(&h).contains("bookmark"));
        h.bookmarks = vec!["/a".into(), "/b".into()];
        assert!(removal_note(&h).ends_with("Bookmarks removed with it: 2"));
    }
}
