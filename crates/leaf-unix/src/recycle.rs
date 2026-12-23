//! Linux backend of rf_win::recycle. Status: REAL (freedesktop Trash spec 1.0: home trash, `$topdir/.Trash/$uid`,
//! `$topdir/.Trash-$uid`; delete, list, restore, delete for good, empty).
//!
//! Data safety:
//! - The `.trashinfo` file is created first with `O_EXCL` (this reserves the name), then the item is renamed into `files/` with
//!   `RENAME_NOREPLACE`. When the rename fails, the info file is removed again and the item stays where it was.
//! - Only a trash on the item's own device is used. When there is none (a USB stick without a writable top folder, a network share),
//!   [`trash_tracked`] changes nothing and answers [`NoTrash`]: the app must ask (owner's decision D1: "Delete permanently" or "Move
//!   to home trash"). Nothing is ever copied into the home trash, nor deleted, without that answer.
//! - `$topdir/.Trash` is only used when it is a real folder (not a link) with the sticky bit; `$uid` folders must be real folders that
//!   belong to us.
//! - Restore never replaces: an item that holds the original name stops that restore with an error; the item stays in the trash.
//! - Deleting for good (empty, delete by key) only touches items inside a known trash's `files/` folder.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

pub use leaf_common::recycle::RecycleItem;

use crate::fileops::Tracker;

/// The answer of a move to the trash when some items lie on a device without a usable trash. Nothing was changed; the app asks the
/// user (decision D1): delete them permanently, or move them into the home trash ([`to_home_trash`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoTrash {
    pub paths: Vec<PathBuf>,
}

impl std::fmt::Display for NoTrash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This drive has no trash that can be used")
    }
}

impl std::error::Error for NoTrash {}

/// One trash folder: `dir` holds `files/` and `info/`; `top` is the top folder of its device for a `$topdir` trash (the `Path=` of
/// its info files is relative to it), `None` for the home trash (absolute `Path=`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Trash {
    pub dir: PathBuf,
    pub top: Option<PathBuf>,
}

impl Trash {
    fn files(&self) -> PathBuf {
        self.dir.join("files")
    }
    fn info(&self) -> PathBuf {
        self.dir.join("info")
    }
    fn info_of(&self, name: &std::ffi::OsStr) -> PathBuf {
        let mut n = name.to_os_string();
        n.push(".trashinfo");
        self.info().join(n)
    }
}

fn uid() -> u32 {
    // SAFETY: getuid cannot fail and takes no arguments.
    unsafe { libc::getuid() }
}

/// `$XDG_DATA_HOME/Trash` (`~/.local/share/Trash`).
fn home_trash_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("Trash"))
}

/// Makes `files/` and `info/` (mode 0700) and checks that the trash is a real folder on device `dev`.
fn ready(t: &Trash, dev: u64) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true).mode(0o700);
    b.create(t.files())?;
    b.create(t.info())?;
    for d in [&t.dir, &t.files(), &t.info()] {
        let m = std::fs::symlink_metadata(d)?;
        if !m.is_dir() || m.dev() != dev {
            return Err(io::Error::other(format!("{}: not a usable trash folder", d.display())));
        }
    }
    Ok(())
}

/// The top folder of the device `p` (a folder that exists) is on: the highest ancestor still on the same device.
fn mount_top(p: &Path) -> Option<PathBuf> {
    let p = std::fs::canonicalize(p).ok()?;
    let dev = std::fs::metadata(&p).ok()?.dev();
    let mut top = p.clone();
    for a in p.ancestors().skip(1) {
        match std::fs::metadata(a) {
            Ok(m) if m.dev() == dev => top = a.to_path_buf(),
            _ => break,
        }
    }
    Some(top)
}

/// The trash of a `$topdir`: `.Trash/$uid` when `.Trash` is a real sticky folder, else `.Trash-$uid` (made when missing). Each must
/// be a real folder that is ours.
fn top_trash(top: &Path, dev: u64, create: bool) -> Option<Trash> {
    let ours = |d: &Path| matches!(std::fs::symlink_metadata(d), Ok(m) if m.is_dir() && m.uid() == uid() && m.dev() == dev);
    let shared = top.join(".Trash");
    if let Ok(m) = std::fs::symlink_metadata(&shared) {
        if m.is_dir() && !m.file_type().is_symlink() && m.mode() & libc::S_ISVTX as u32 != 0 && m.dev() == dev {
            let d = shared.join(uid().to_string());
            if create && std::fs::symlink_metadata(&d).is_err() {
                let _ = std::fs::DirBuilder::new().mode(0o700).create(&d);
            }
            if ours(&d) {
                let t = Trash { dir: d, top: Some(top.to_path_buf()) };
                if !create || ready(&t, dev).is_ok() {
                    return Some(t);
                }
            }
        }
    }
    let d = top.join(format!(".Trash-{}", uid()));
    if create && std::fs::symlink_metadata(&d).is_err() {
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&d);
    }
    if ours(&d) {
        let t = Trash { dir: d, top: Some(top.to_path_buf()) };
        if !create || ready(&t, dev).is_ok() {
            return Some(t);
        }
    }
    None
}

/// The trash an item at `path` goes to (made ready): the home trash when it is on the same device, else its device's own trash.
/// `None`: no trash on that device can be used.
fn trash_for(path: &Path) -> Option<Trash> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let item = std::fs::symlink_metadata(path).ok()?;
    let dev = std::fs::metadata(parent).ok()?.dev();
    if item.dev() != dev {
        // a mount point itself: it cannot be moved anywhere
        return None;
    }
    if let Some(home) = home_trash_dir() {
        // (the trash may not exist yet: its nearest existing ancestor tells the device)
        let home_dev = home.ancestors().find_map(|a| std::fs::metadata(a).ok()).map(|m| m.dev());
        if home_dev == Some(dev) {
            let t = Trash { dir: home, top: None };
            if ready(&t, dev).is_ok() {
                return Some(t);
            }
        }
    }
    top_trash(&mount_top(parent)?, dev, true)
}

/// Whether the item at `path` has a trash on its own device that can take it (the one [`trash_tracked`] would use; it is made ready
/// as that would). False for a mount point itself and for a device without a usable trash.
pub(crate) fn can_trash(path: &Path) -> bool {
    trash_for(path).is_some()
}

/// `t` when it is a trash that may be read, restored from and emptied: its folder, `files/` and `info/` are real folders (not links)
/// on one device, the folder is ours, and for `$topdir/.Trash/$uid` the shared `.Trash` is a real sticky folder on that device (the
/// rules of `top_trash`). A crafted stick whose `files` is a link to the home folder is refused here.
pub(crate) fn checked(t: &Trash) -> Option<Trash> {
    let m = std::fs::symlink_metadata(&t.dir).ok()?;
    if !m.is_dir() || m.uid() != uid() {
        return None;
    }
    let dev = m.dev();
    if let Some(top) = &t.top {
        if std::fs::metadata(top).ok()?.dev() != dev {
            return None;
        }
        let shared = top.join(".Trash");
        if t.dir.parent() == Some(shared.as_path()) {
            let s = std::fs::symlink_metadata(&shared).ok()?;
            if !s.is_dir() || s.mode() & libc::S_ISVTX as u32 == 0 || s.dev() != dev {
                return None;
            }
        }
    }
    for d in [t.files(), t.info()] {
        let x = std::fs::symlink_metadata(&d).ok()?;
        if !x.is_dir() || x.dev() != dev {
            return None;
        }
    }
    Some(t.clone())
}

/// File systems that never hold anyone's files: not looked at for a trash. (`autofs`: a look would mount what waits there.)
const NO_TRASH_FS: &[&str] = &[
    "proc", "sysfs", "devtmpfs", "devpts", "cgroup", "cgroup2", "securityfs", "debugfs", "tracefs", "configfs", "fusectl", "pstore",
    "bpf", "mqueue", "hugetlbfs", "autofs", "binfmt_misc", "rpc_pipefs", "nsfs", "efivarfs", "selinuxfs", "squashfs", "fuse.portal",
];

/// File systems on this machine's own disks and memory. Every other one (shares, FUSE) may never answer.
const LOCAL_FS: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "zfs", "bcachefs", "jfs", "reiserfs", "nilfs2", "tmpfs", "ramfs", "vfat",
    "exfat", "ntfs", "ntfs3", "hfsplus", "iso9660", "udf", "overlay",
];

/// How long the list waits for the trash of a mount that may be gone.
const MOUNT_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

/// (mount point, file system) of a mountinfo text, one per mount point: the last one is what a path there reaches. Every mount
/// is here, not only those listed as drives: /tmp, a second mount of one btrfs file system, ... all can have a trash.
fn mounts(mountinfo: &str) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for line in mountinfo.lines() {
        let Some((mount, fs, _)) = crate::drives::parse_mount_line(line) else { continue };
        let mount = PathBuf::from(mount);
        out.retain(|(m, _)| *m != mount);
        out.push((mount, fs));
    }
    out
}

/// Whether a look at `top` could hang: it, or a folder above it, is mounted from something that may be gone, or is an automount
/// point (a look there mounts what waits, which can be a share that no longer answers).
fn may_hang(top: &Path, mounts: &[(PathBuf, String)]) -> bool {
    mounts.iter().any(|(m, fs)| top.starts_with(m) && !LOCAL_FS.contains(&fs.as_str()) && (fs == "autofs" || !NO_TRASH_FS.contains(&fs.as_str())))
}

/// The list of top folders leaf has put something into the trash of: a nested btrfs subvolume has a trash of its own and is in no
/// mount table. NUL between the paths (a name may hold a line break).
fn remembered_file() -> Option<PathBuf> {
    std::env::var_os("LEAF_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(leaf_common::portable::data_dir)
        .or_else(|| dirs::data_local_dir().map(|d| d.join("leaf")))
        .map(|d| d.join("trash-folders"))
}

fn remembered_in(file: &Path) -> Vec<PathBuf> {
    let bytes = std::fs::read(file).unwrap_or_default();
    bytes.split(|&b| b == 0).filter(|p| !p.is_empty()).map(|p| PathBuf::from(std::ffi::OsStr::from_bytes(p))).collect()
}

fn remember_in(file: &Path, top: &Path) -> io::Result<()> {
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut tops = remembered_in(file);
    if tops.iter().any(|t| t == top) {
        return Ok(());
    }
    tops.push(top.to_path_buf());
    // (bounded: the oldest go first)
    let skip = tops.len().saturating_sub(200);
    let bytes: Vec<u8> = tops[skip..].iter().flat_map(|t| t.as_os_str().as_bytes().iter().copied().chain([0])).collect();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `t` when it passes [`checked`], with the number that tells two ways to one folder apart.
fn usable(t: &Trash) -> Option<(Trash, (u64, u64))> {
    let t = checked(t)?;
    let m = std::fs::symlink_metadata(&t.dir).ok()?;
    Some((t, (m.dev(), m.ino())))
}

/// [`usable`] of each candidate, in their order. Those of a mount that may be gone are asked on a thread of their own, and the list
/// waits [`MOUNT_LIMIT`] for them at most; while such a thread is stuck no second one is started for that folder. The second
/// answer names the folders that did not say in time: their trashes are not known to be empty.
fn usable_all(cands: Vec<Trash>, mounts: &[(PathBuf, String)]) -> (Vec<Trash>, Vec<PathBuf>) {
    use std::collections::HashMap;
    use std::time::Instant;
    static ASKING: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, Instant>>> = std::sync::LazyLock::new(Default::default);
    let mut found: Vec<Option<(Trash, (u64, u64))>> = cands.iter().map(|_| None).collect();
    let mut slow: HashMap<PathBuf, Vec<(usize, Trash)>> = HashMap::new();
    // which of the slow ones have not answered yet
    let mut waiting: HashMap<usize, PathBuf> = HashMap::new();
    for (i, c) in cands.into_iter().enumerate() {
        match c.top.clone() {
            Some(top) if may_hang(&top, mounts) => {
                waiting.insert(i, top.clone());
                slow.entry(top).or_default().push((i, c));
            }
            _ => found[i] = usable(&c),
        }
    }
    let (tx, rx) = std::sync::mpsc::channel();
    for (top, list) in slow {
        let mut asking = ASKING.lock().unwrap_or_else(|e| e.into_inner());
        if asking.get(&top).is_some_and(|since| since.elapsed() >= MOUNT_LIMIT) {
            continue;
        }
        asking.entry(top.clone()).or_insert_with(Instant::now);
        let (tx, key) = (tx.clone(), top.clone());
        let spawned = std::thread::Builder::new().name("leaf-trash".into()).spawn(move || {
            for (i, c) in list {
                let _ = tx.send((i, usable(&c)));
            }
            ASKING.lock().unwrap_or_else(|e| e.into_inner()).remove(&top);
        });
        if let Err(e) = spawned {
            asking.remove(&key);
            log::warn!("trash: a mount is not looked at ({e})");
        }
    }
    drop(tx);
    let until = Instant::now() + MOUNT_LIMIT;
    while let Ok((i, t)) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
        found[i] = t;
        waiting.remove(&i);
    }
    let mut silent: Vec<PathBuf> = waiting.into_values().collect();
    silent.sort();
    silent.dedup();
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for (t, id) in found.into_iter().flatten() {
        if !seen.contains(&id) {
            seen.push(id);
            out.push(t);
        }
    }
    (out, silent)
}

/// Every trash folder that exists and passes [`checked`] (none are made): the home trash, those leaf has used, then each mount's.
pub(crate) fn all_trashes() -> Vec<Trash> {
    all_trashes_asked().0
}

/// The drives whose trash was not looked at because they did not answer in time (see [`usable_all`]).
pub fn unanswered() -> Vec<PathBuf> {
    all_trashes_asked().1
}

fn named(drives: &[PathBuf]) -> String {
    drives.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", ")
}

/// "Not in a trash", which is not the whole truth while a drive is silent.
fn no_trash_holds_it(silent: &[PathBuf]) -> anyhow::Error {
    if silent.is_empty() {
        anyhow::anyhow!("not in a trash")
    } else {
        anyhow::anyhow!("not in a trash that could be read; no answer from {}", named(silent))
    }
}

fn all_trashes_asked() -> (Vec<Trash>, Vec<PathBuf>) {
    let mut cands = Vec::new();
    if let Some(home) = home_trash_dir() {
        cands.push(Trash { dir: home, top: None });
    }
    let mounts = mounts(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
    // (tests look at no list of the user's)
    let mut tops = if cfg!(test) { Vec::new() } else { remembered_file().map(|f| remembered_in(&f)).unwrap_or_default() };
    tops.extend(mounts.iter().filter(|(_, fs)| !NO_TRASH_FS.contains(&fs.as_str())).map(|(m, _)| m.clone()));
    for top in tops {
        for t in [top.join(".Trash").join(uid().to_string()), top.join(format!(".Trash-{}", uid()))] {
            cands.push(Trash { dir: t, top: Some(top.clone()) });
        }
    }
    usable_all(cands, &mounts)
}

/// Opens `files/` or `info/` of a checked trash through descriptors that follow no link (the trash folder, then the sub-folder),
/// and checks it is on the trash's own device.
fn open_part(t: &Trash, part: &str) -> anyhow::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsRawFd;
    let t = checked(t).ok_or_else(|| anyhow::anyhow!("{}: not a usable trash folder", t.dir.display()))?;
    let dev = std::fs::symlink_metadata(&t.dir)?.dev();
    let parent = t.dir.parent().ok_or_else(|| anyhow::anyhow!("no trash folder"))?;
    let name = t.dir.file_name().ok_or_else(|| anyhow::anyhow!("no trash folder"))?;
    let up = crate::fastdelete::open_dir(parent)?;
    let dir = crate::fastdelete::open_dir_at(up.as_raw_fd(), &crate::fileops::cpath(Path::new(name))?)?;
    let sub = crate::fastdelete::open_dir_at(dir.as_raw_fd(), &crate::fileops::cpath(Path::new(part))?)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a valid out-pointer on a descriptor we hold.
    anyhow::ensure!(unsafe { libc::fstat(sub.as_raw_fd(), &mut st) } == 0 && st.st_dev == dev, "{}: not on the trash's device", t.dir.display());
    Ok(sub)
}

/// URI-escapes a path for `Path=` (RFC 2396: everything but unreserved characters and `/`).
fn escape(p: &Path) -> String {
    let mut s = String::new();
    for &b in p.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()/".contains(&b) {
            s.push(b as char);
        } else {
            let _ = write!(s, "%{b:02X}");
        }
    }
    s
}

fn unescape(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&out))
}

/// `(original path, deletion time in Unix ms)` from a `.trashinfo` text; relative paths are joined to `top`.
fn parse_info(text: &str, top: Option<&Path>) -> Option<(PathBuf, i64)> {
    let mut in_group = false;
    let (mut path, mut ms) = (None, 0);
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with('[') {
            in_group = line == "[Trash Info]";
            continue;
        }
        if !in_group {
            continue;
        }
        if let Some(v) = line.strip_prefix("Path=") {
            let p = unescape(v);
            path = Some(if p.is_absolute() { p } else { top?.join(p) });
        } else if let Some(v) = line.strip_prefix("DeletionDate=") {
            use chrono::TimeZone;
            if let Ok(t) = chrono::NaiveDateTime::parse_from_str(v.trim(), "%Y-%m-%dT%H:%M:%S") {
                ms = chrono::Local.from_local_datetime(&t).earliest().map(|d| d.timestamp_millis()).unwrap_or(0);
            }
        }
    }
    Some((path?, ms))
}

/// The absolute path of `path` with its folder resolved (the item itself is not followed: a link is trashed as a link).
fn absolute(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    Ok(std::fs::canonicalize(parent)?.join(name))
}

/// Candidate names in the trash: `name`, `name.2`, `name.3`, … (before the extension of a file: `photo.2.jpg`).
fn candidate(name: &std::ffi::OsStr, i: u32) -> std::ffi::OsString {
    if i == 1 {
        return name.to_os_string();
    }
    let p = Path::new(name);
    match (p.file_stem(), p.extension()) {
        (Some(stem), Some(ext)) => {
            let mut s = stem.to_os_string();
            s.push(format!(".{i}."));
            s.push(ext);
            s
        }
        _ => {
            let mut s = name.to_os_string();
            s.push(format!(".{i}"));
            s
        }
    }
}

/// Moves one item into `t`: info file first (`O_EXCL`), then the no-replace rename. The item's place in `files/`.
pub(crate) fn put(t: &Trash, path: &Path) -> io::Result<PathBuf> {
    put_with(t, path, &crate::fileops::rename_no_replace).map(|(dst, _)| dst)
}

/// [`put`] with another way of moving the item into `files/` (`mover` must never replace, and answers `AlreadyExists` for a taken
/// name). When the mover fails but the item arrived in `files/` all the same (copied whole, but some originals could not be
/// removed), the record is kept, so the item stays visible and restorable: the answer is its place plus what went wrong.
fn put_with(t: &Trash, path: &Path, mover: &dyn Fn(&Path, &Path) -> io::Result<()>) -> io::Result<(PathBuf, Option<io::Error>)> {
    let orig = absolute(path)?;
    let name = orig.file_name().ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?.to_os_string();
    let shown = match &t.top {
        Some(top) => orig.strip_prefix(top).map(Path::to_path_buf).unwrap_or_else(|_| orig.clone()),
        None => orig.clone(),
    };
    let text = format!("[Trash Info]\nPath={}\nDeletionDate={}\n", escape(&shown), chrono::Local::now().format("%Y-%m-%dT%H:%M:%S"));
    for i in 1..10_000 {
        let cand = candidate(&name, i);
        let info = t.info_of(&cand);
        let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = f.write_all(text.as_bytes()).and_then(|_| f.sync_all()) {
            drop(f);
            let _ = std::fs::remove_file(&info);
            return Err(e);
        }
        drop(f);
        let dst = t.files().join(&cand);
        match mover(path, &dst) {
            Ok(()) => return Ok((dst, None)),
            // (a taken name in files/ is another item's: our record goes, the next name is tried)
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(&info);
            }
            // (only a whole copy is a trashed item: a partial one that could not be removed gets no record)
            // (nor a rename that failed, which the system answers with its own error number: what is at `dst` then is not this item)
            Err(e) if e.raw_os_error().is_none() && std::fs::symlink_metadata(&dst).is_ok() && !e.get_ref().is_some_and(|i| i.is::<crate::fastcopy::Partial>()) => return Ok((dst, Some(e))),
            Err(e) => {
                let _ = std::fs::remove_file(&info);
                return Err(e);
            }
        }
    }
    Err(io::Error::other("no free name in the trash"))
}

/// Whether the move into `t` failed because this file system cannot do it at all (a bind mount or a subvolume between the item and
/// its trash: EXDEV; a mount that refuses the rename): the user is then asked, as on a drive with no trash.
fn cannot_trash(e: &io::Error, t: &Trash, path: &Path) -> bool {
    matches!(e.raw_os_error(), Some(libc::EXDEV | libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP))
        // (EINVAL also answers a folder that holds the trash itself: that is no reason to offer its deletion)
        && absolute(path).is_ok_and(|p| !std::fs::canonicalize(&t.dir).unwrap_or_else(|_| t.dir.clone()).starts_with(&p))
}

/// Moves `paths` to the trash with in-app progress. Each item goes to the trash of its own device. When any of them has no usable
/// trash, nothing at all is moved and the answer is [`NoTrash`] (the app asks). One that shows only at the move itself answers
/// [`NoTrash`] too, after the others have gone (they are in `Tracker.results`). `Tracker.results` gets (source, `Trash/files/<name>`)
/// for every item moved. `Ok(false)` after a cancel.
pub fn trash_tracked(paths: &[PathBuf], tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    // (before the "already gone" skip below, which would call such a delete done)
    crate::fileops::require_text_names(paths)?;
    let mut plan = Vec::new();
    let mut none = Vec::new();
    for p in paths {
        // already gone (a stale selection, an undo after a rename): nothing to move, and no question about a trash
        if std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            continue;
        }
        match trash_for(p) {
            Some(t) => plan.push((p, t)),
            None => none.push(p.clone()),
        }
    }
    if !none.is_empty() {
        return Err(NoTrash { paths: none }.into());
    }
    let total = plan.len() as u32;
    let mut failed = Vec::new();
    let mut unable = Vec::new();
    for (i, (p, t)) in plan.iter().enumerate() {
        while tracker.paused.load(Ordering::Relaxed) && !tracker.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if tracker.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        (tracker.on_progress)(total, i as u32, p.file_name().map(|n| n.to_string_lossy().into_owned()));
        match put(t, p) {
            Ok(dst) => {
                tracker.results.lock().unwrap().push(((*p).clone(), dst));
                // (tests write no list of the user's)
                if let (false, Some(top), Some(file)) = (cfg!(test), &t.top, remembered_file()) {
                    if let Err(e) = remember_in(&file, top) {
                        log::warn!("trash: {} not remembered ({e})", top.display());
                    }
                }
            }
            Err(e) if cannot_trash(&e, t, p) => unable.push((*p).clone()),
            Err(e) => failed.push(format!("{}: {e}", p.display())),
        }
    }
    (tracker.on_progress)(total, total, None);
    // (with another failure the job reports that one, and names these with it)
    if failed.is_empty() && !unable.is_empty() {
        return Err(NoTrash { paths: unable }.into());
    }
    failed.extend(unable.iter().map(|p| format!("{}: this drive cannot move it to the trash", p.display())));
    anyhow::ensure!(failed.is_empty(), "{} item(s) could not be moved to the trash: {}", failed.len(), failed.join("; "));
    Ok(true)
}

/// Moves `paths` (items on a device without a usable trash, see [`NoTrash`]) into the home trash: the user's second choice of D1,
/// only after the app asked. Each item is copied across, fsynced and checked, and only then removed from its device; an item that
/// cannot be copied whole stays where it is (its partial copy is removed). `Tracker.results` as for [`trash_tracked`].
pub fn to_home_trash(paths: &[PathBuf], tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    let home = home_trash_dir().ok_or_else(|| anyhow::anyhow!("no home folder"))?;
    let dev = home.ancestors().find_map(|a| std::fs::metadata(a).ok()).map(|m| m.dev()).ok_or_else(|| anyhow::anyhow!("no home folder"))?;
    let t = Trash { dir: home, top: None };
    ready(&t, dev)?;
    let total = paths.len() as u32;
    let mut failed = Vec::new();
    // the bytes of everything, for one bar over the whole job
    let never = std::sync::atomic::AtomicBool::new(false);
    let sizes: Vec<u64> = paths.iter().map(|p| crate::fastcopy::tree_bytes(p, &never)).collect();
    let all: u64 = sizes.iter().sum();
    let mut done = 0;
    for (i, p) in paths.iter().enumerate() {
        while tracker.paused.load(Ordering::Relaxed) && !tracker.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if tracker.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let mover = |from: &Path, to: &Path| copy_into_trash(from, to, &tracker, done, all);
        let moved = put_with(&t, p, &mover);
        done += sizes[i];
        match moved {
            Ok((dst, warn)) => {
                tracker.results.lock().unwrap().push((p.clone(), dst));
                if let Some(e) = warn {
                    failed.push(format!("{}: moved to the trash, but some originals could not be removed: {e}", p.display()));
                }
            }
            // (cancelled in the middle of a copy: it was taken back, and nothing has failed)
            Err(_) if tracker.cancel.load(Ordering::Relaxed) => return Ok(false),
            Err(e) => failed.push(format!("{}: {e}", p.display())),
        }
    }
    (tracker.on_progress)(total, total, None);
    anyhow::ensure!(failed.is_empty(), "{} item(s) could not be moved to the trash: {}", failed.len(), failed.join("; "));
    Ok(true)
}

/// The `mover` of [`put_with`] for an item of another device.
fn copy_into_trash(from: &Path, to: &Path, tracker: &Tracker, done: u64, total: u64) -> io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    crate::fastcopy::move_across(from, to, tracker, done, total).map_err(|e| match e.downcast::<crate::fastcopy::Partial>() {
        Ok(partial) => io::Error::other(partial),
        Err(e) => io::Error::other(e),
    })
}

/// The items of one trash.
fn list_one(t: &Trash) -> Vec<RecycleItem> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(t.info()) else { return out };
    for e in rd.flatten() {
        let file = e.file_name();
        let Some(name) = file.as_bytes().strip_suffix(b".trashinfo") else { continue };
        let name = std::ffi::OsStr::from_bytes(name);
        let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
        let Some((orig, ms)) = parse_info(&text, t.top.as_deref()) else { continue };
        let at = t.files().join(name);
        // (an info file whose item is gone is left alone: it is not shown)
        let Ok(m) = std::fs::symlink_metadata(&at) else { continue };
        out.push(RecycleItem {
            name: orig.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            original_location: orig.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            deleted_ms: ms,
            size: if m.is_dir() { 0 } else { m.len() },
            parsing_path: at.to_string_lossy().into_owned(),
            is_dir: m.is_dir(),
        });
    }
    out
}

/// Lists everything in every trash.
pub fn list() -> anyhow::Result<Vec<RecycleItem>> {
    Ok(all_trashes().iter().flat_map(list_one).collect())
}

/// `(item_count, total_bytes)` across every trash (folders count 0 bytes: no `directorysizes` cache is read).
pub fn info() -> anyhow::Result<(u64, u64)> {
    let items = list()?;
    Ok((items.len() as u64, items.iter().map(|i| i.size).sum()))
}

/// Whether two keys (`parsing_path`) name the same trashed item: exactly equal here (Linux tells `a.txt` and `A.txt` apart).
pub fn same_key(a: &str, b: &str) -> bool {
    a == b
}

/// [`same_key`] for a key kept from earlier (undo): with one file system mounted twice the list shows each trash once, maybe
/// under the other mount point. Then the `files/` folders must be one (device and inode) and the names equal. Looks at the disk:
/// not on the window thread.
pub fn same_item(a: &str, b: &str) -> bool {
    if same_key(a, b) {
        return true;
    }
    let (a, b) = (Path::new(a), Path::new(b));
    let folder = |p: &Path| p.parent().and_then(|d| std::fs::metadata(d).ok()).map(|m| (m.dev(), m.ino()));
    a.file_name() == b.file_name() && folder(a).is_some_and(|f| folder(b) == Some(f))
}

/// The trash a key (`Trash/files/<name>`) belongs to, when it is directly inside a known trash's `files/` folder.
fn owner_of(key: &Path, trashes: &[Trash]) -> Option<Trash> {
    let parent = key.parent()?;
    key.file_name()?;
    trashes.iter().find(|t| t.files() == parent).cloned()
}

/// Puts one trashed item back where its info file says it came from. Never replaces.
fn restore_one(t: &Trash, at: &Path) -> anyhow::Result<PathBuf> {
    let name = at.file_name().ok_or_else(|| anyhow::anyhow!("not a trashed item"))?;
    let info = t.info_of(name);
    let (orig, _) = parse_info(&std::fs::read_to_string(&info)?, t.top.as_deref()).ok_or_else(|| anyhow::anyhow!("unreadable trash record"))?;
    anyhow::ensure!(std::fs::symlink_metadata(&orig).is_err(), "{}: an item with this name already exists", orig.display());
    if let Some(parent) = orig.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match crate::fileops::rename_no_replace(at, &orig) {
        Ok(()) => {}
        // an item that came into the home trash from another device: copied back whole, then removed from the trash
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            crate::fastcopy::move_across(at, &orig, &Tracker::new(Box::new(|_, _, _| {}), Default::default()), 0, 0)?
        }
        Err(e) => anyhow::bail!("{}: {e}", orig.display()),
    }
    // (the item is back; a record that cannot be removed only leaves a hidden orphan)
    if let Err(e) = std::fs::remove_file(&info) {
        log::warn!("trash: {} not removed ({e})", info.display());
    }
    Ok(orig)
}

/// Restores `items` to their original locations. Each that cannot be restored (its name is taken, its record is gone) stays in the
/// trash and is named in the error; the others are restored.
pub fn restore(items: &[RecycleItem]) -> anyhow::Result<()> {
    restore_reporting(items).1
}

/// [`restore`], answering also which original paths this call put back (an undo must touch no others).
pub fn restore_reporting(items: &[RecycleItem]) -> (Vec<PathBuf>, anyhow::Result<()>) {
    let mut back = Vec::new();
    let r = restore_into(items, &mut back);
    (back, r)
}

fn restore_into(items: &[RecycleItem], back: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    let (trashes, silent) = all_trashes_asked();
    let mut failed = Vec::new();
    for it in items {
        let at = PathBuf::from(&it.parsing_path);
        let r = match owner_of(&at, &trashes) {
            Some(t) => restore_one(&t, &at),
            None => Err(no_trash_holds_it(&silent)),
        };
        match r {
            Ok(orig) => back.push(orig),
            Err(e) => failed.push(format!("{}: {e}", it.name)),
        }
    }
    anyhow::ensure!(failed.is_empty(), "{} item(s) could not be restored: {}", failed.len(), failed.join("; "));
    Ok(())
}

/// Deletes one trashed item for good, with its record. The item is removed relative to `files/` opened without following links.
fn delete_one(t: &Trash, at: &Path) -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    anyhow::ensure!(at.parent() == Some(t.files().as_path()), "{}: not in the trash", at.display());
    let name = at.file_name().ok_or_else(|| anyhow::anyhow!("not a trashed item"))?;
    let files = open_part(t, "files")?;
    crate::fastdelete::remove_entry_at(files.as_raw_fd(), &crate::fileops::cpath(Path::new(name))?, at)?;
    if let Ok(info) = open_part(t, "info") {
        let mut n = name.to_os_string();
        n.push(".trashinfo");
        let c = crate::fileops::cpath(Path::new(&n))?;
        // SAFETY: `c` is NUL-terminated; unlinkat on a descriptor we hold.
        unsafe { libc::unlinkat(info.as_raw_fd(), c.as_ptr(), 0) };
    }
    Ok(())
}

/// Empties one trash: every item in `files/` and every record in `info/`, through descriptors that follow no link. A trash that
/// fails [`checked`] is refused and nothing in it is touched. The number of items that could not be deleted.
pub(crate) fn empty_trash(t: &Trash) -> anyhow::Result<usize> {
    use std::os::fd::AsRawFd;
    let files = open_part(t, "files")?;
    let info = open_part(t, "info")?;
    let mut failed = 0;
    for n in crate::fastdelete::names(files.as_raw_fd())? {
        let at = t.files().join(std::ffi::OsStr::from_bytes(n.to_bytes()));
        if crate::fastdelete::remove_entry_at(files.as_raw_fd(), &n, &at).is_err() {
            failed += 1;
        }
    }
    // records whose item is gone
    let left: Vec<Vec<u8>> = crate::fastdelete::names(files.as_raw_fd())?.into_iter().map(|n| n.into_bytes()).collect();
    for n in crate::fastdelete::names(info.as_raw_fd())? {
        if let Some(stem) = n.to_bytes().strip_suffix(b".trashinfo") {
            if !left.iter().any(|l| l.as_slice() == stem) {
                // SAFETY: `n` is NUL-terminated; unlinkat on a descriptor we hold.
                unsafe { libc::unlinkat(info.as_raw_fd(), n.as_ptr(), 0) };
            }
        }
    }
    Ok(failed)
}

/// Deletes exactly the trashed items whose keys are given, for good. A key that is not directly inside a known trash's `files/` folder
/// is refused (nothing outside a trash is ever touched).
pub fn delete_by_keys(keys: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(!keys.is_empty(), "no items to delete");
    let (trashes, silent) = all_trashes_asked();
    let mut failed = Vec::new();
    for k in keys {
        let at = PathBuf::from(k);
        let r = match owner_of(&at, &trashes) {
            Some(t) => delete_one(&t, &at),
            None => Err(no_trash_holds_it(&silent)),
        };
        if let Err(e) = r {
            failed.push(format!("{k}: {e}"));
        }
    }
    anyhow::ensure!(failed.is_empty(), "{} item(s) could not be deleted: {}", failed.len(), failed.join("; "));
    Ok(())
}

/// The real trash behind [`rf_core::recycle_bin::BinBackend`].
// TYPE-COPY(rf-win recycle.rs:284)
pub struct ShellBin;

/// Empties every trash. `confirm == true` asks for the system's own confirmation dialog, which does not exist here: that is refused
/// (nothing is deleted); the app asks itself and passes `false`.
pub fn empty(confirm: bool) -> anyhow::Result<()> {
    if confirm {
        return leaf_common::stub_err!("recycle::empty (system confirmation)");
    }
    let mut failed = 0;
    let (trashes, silent) = all_trashes_asked();
    for t in trashes {
        match empty_trash(&t) {
            Ok(n) => failed += n,
            Err(e) => {
                log::warn!("trash: {} not emptied ({e})", t.dir.display());
                failed += 1;
            }
        }
    }
    let mut wrong = Vec::new();
    if failed > 0 {
        wrong.push(format!("{failed} item(s) could not be deleted from the trash"));
    }
    if !silent.is_empty() {
        wrong.push(format!("the trash was not emptied on drives that did not answer: {}", named(&silent)));
    }
    anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("; "));
    Ok(())
}

impl rf_core::recycle_bin::BinBackend for ShellBin {
    fn list_keys(&self) -> anyhow::Result<Vec<String>> {
        Ok(list()?.into_iter().map(|i| i.parsing_path).collect())
    }

    fn delete_keys(&self, keys: &[String]) -> anyhow::Result<()> {
        delete_by_keys(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trash_and_restore_round_trip_never_replacing() {
        // a trash of our own in a throwaway folder (the user's real trash is never touched by the test)
        let root = std::env::temp_dir().join(format!("leaf-unix-trash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work dir");
        std::fs::create_dir_all(work.join("folder/inner")).unwrap();
        let dev = std::fs::metadata(&root).unwrap().dev();
        let t = Trash { dir: root.join("Trash"), top: None };
        ready(&t, dev).unwrap();
        let file = work.join("a b%.txt");
        std::fs::write(&file, b"one").unwrap();
        std::fs::write(work.join("folder/inner/x"), b"x").unwrap();

        let in_trash = put(&t, &file).unwrap();
        assert_eq!(in_trash, t.files().join("a b%.txt"));
        assert!(std::fs::symlink_metadata(&file).is_err());
        let info = std::fs::read_to_string(t.info_of(in_trash.file_name().unwrap())).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath=/"), "{info}");
        assert!(info.contains("work%20dir/a%20b%25.txt"), "{info}");
        // a second item of the same name gets another name; nothing in the trash is replaced
        std::fs::write(&file, b"two").unwrap();
        let second = put(&t, &file).unwrap();
        assert_eq!(second, t.files().join("a b%.2.txt"));
        assert_eq!(std::fs::read(&in_trash).unwrap(), b"one");
        let dir_in_trash = put(&t, &work.join("folder")).unwrap();

        let items = list_one(&t);
        assert_eq!(items.len(), 3);
        let first = items.iter().find(|i| i.parsing_path == in_trash.to_string_lossy()).unwrap();
        assert_eq!(first.name, "a b%.txt");
        assert_eq!(Path::new(&first.original_location), std::fs::canonicalize(&work).unwrap());
        assert!(first.deleted_ms > 0);
        assert_eq!(first.size, 3);

        // restore: back where it was; a taken name is refused and the item stays in the trash
        restore_one(&t, &in_trash).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"one");
        assert!(restore_one(&t, &second).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"one", "not replaced");
        assert_eq!(std::fs::read(&second).unwrap(), b"two", "still in the trash");
        restore_one(&t, &dir_in_trash).unwrap();
        assert_eq!(std::fs::read(work.join("folder/inner/x")).unwrap(), b"x");
        assert_eq!(list_one(&t).len(), 1);
        // deleting for good stays inside the trash
        assert!(owner_of(&file, std::slice::from_ref(&t)).is_none());
        delete_one(&t, &second).unwrap();
        assert!(list_one(&t).is_empty());
        assert_eq!(std::fs::read_dir(t.info()).unwrap().count(), 0);
        assert_eq!(parse_info("[Trash Info]\nPath=sub/f%C3%BC.txt\nDeletionDate=2026-11-21T07:00:00\n", Some(Path::new("/media/usb"))).unwrap().0, PathBuf::from("/media/usb/sub/fü.txt"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn trash_and_restore_work_where_renames_take_no_flags() {
        let root = std::env::temp_dir().join(format!("leaf-unix-trash-noflags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work/folder")).unwrap();
        std::fs::write(root.join("work/folder/x"), b"x").unwrap();
        std::fs::write(root.join("work/f"), b"f").unwrap();
        let t = Trash { dir: root.join("Trash"), top: None };
        ready(&t, std::fs::metadata(&root).unwrap().dev()).unwrap();
        crate::fileops::NO_RENAME2.with(|f| f.set(true));
        let d = put(&t, &root.join("work/folder"));
        let f = put(&t, &root.join("work/f"));
        let back = (restore_one(&t, &t.files().join("folder")), restore_one(&t, &t.files().join("f")));
        crate::fileops::NO_RENAME2.with(|f| f.set(false));
        assert!(d.is_ok() && f.is_ok());
        assert!(back.0.is_ok() && back.1.is_ok());
        assert_eq!(std::fs::read(root.join("work/folder/x")).unwrap(), b"x");
        assert_eq!(std::fs::read(root.join("work/f")).unwrap(), b"f");
        assert_eq!(std::fs::read_dir(t.info()).unwrap().count(), 0);
        // what only the move itself can find out is asked about; a folder holding the trash is not
        let other = io::Error::from_raw_os_error(libc::EXDEV);
        assert!(cannot_trash(&other, &t, &root.join("work/f")));
        assert!(!cannot_trash(&io::Error::from_raw_os_error(libc::EINVAL), &t, &root));
        assert!(!cannot_trash(&io::Error::from_raw_os_error(libc::EACCES), &t, &root.join("work/f")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn every_mount_and_every_used_trash_is_looked_at() {
        let text = "22 1 0:20 / / rw - ext4 /dev/a rw\n\
            23 22 0:21 / /tmp rw - tmpfs tmpfs rw\n\
            24 22 0:22 / /net rw - autofs systemd-1 rw\n\
            25 22 0:23 / /net rw - nfs4 server:/x rw\n";
        let m = mounts(text);
        assert_eq!(m.len(), 3);
        assert!(!may_hang(Path::new("/tmp"), &m));
        assert!(may_hang(Path::new("/net"), &m), "the share over its automount point");
        assert!(may_hang(Path::new("/net/sub"), &m));
        let auto = mounts("22 1 0:20 / / rw - ext4 /dev/a rw\n24 22 0:22 / /net rw - autofs systemd-1 rw\n");
        assert!(may_hang(Path::new("/net/host"), &auto), "nothing mounted there yet: the look would do it");
        let root = std::env::temp_dir().join(format!("leaf-unix-trash-remember-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file = root.join("trash-folders");
        for top in ["/a", "/b\nc", "/a"] {
            remember_in(&file, Path::new(top)).unwrap();
        }
        assert_eq!(remembered_in(&file), vec![PathBuf::from("/a"), PathBuf::from("/b\nc")]);
        // two ways to one folder are one trash
        let t = Trash { dir: root.join("Trash"), top: None };
        ready(&t, std::fs::metadata(&root).unwrap().dev()).unwrap();
        assert_eq!(usable_all(vec![t.clone(), t.clone()], &m).0.len(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_kept_key_finds_its_item_under_another_way_to_the_trash() {
        // (a symbolic link stands in for a second mount point: both lead to one folder)
        let root = std::env::temp_dir().join(format!("leaf-unix-trash-twice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("one/files")).unwrap();
        std::fs::create_dir_all(root.join("two/files")).unwrap();
        std::os::unix::fs::symlink(root.join("one"), root.join("again")).unwrap();
        let key = |p: &str| root.join(p).to_string_lossy().into_owned();
        assert!(same_item(&key("one/files/x"), &key("again/files/x")));
        assert!(!same_item(&key("one/files/x"), &key("again/files/y")));
        assert!(!same_item(&key("one/files/x"), &key("two/files/x")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_item_that_is_gone_asks_no_question_about_a_trash() {
        let gone = std::env::temp_dir().join(format!("leaf-unix-trash-gone-{}", std::process::id())).join("nothing");
        let t = Arc::new(Tracker::new(Box::new(|_, _, _| {}), Default::default()));
        assert!(trash_tracked(std::slice::from_ref(&gone), t.clone()).unwrap());
        assert!(t.results.lock().unwrap().is_empty());
    }

    #[test]
    fn a_trash_whose_files_folder_is_a_link_is_never_emptied() {
        let root = std::env::temp_dir().join(format!("leaf-unix-trash-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let victim = root.join("victim");
        std::fs::create_dir_all(victim.join("Documents")).unwrap();
        std::fs::write(victim.join("Documents/thesis.txt"), b"years of work").unwrap();
        // a crafted stick: `.Trash-$uid` of ours, `info/` real, `files` a link to someone's home folder
        let t = Trash { dir: root.join(format!(".Trash-{}", uid())), top: Some(root.clone()) };
        std::fs::create_dir_all(t.info()).unwrap();
        std::os::unix::fs::symlink(&victim, t.files()).unwrap();
        std::fs::write(t.info_of(std::ffi::OsStr::new("Documents")), "[Trash Info]\nPath=Documents\nDeletionDate=2026-11-21T07:00:00\n").unwrap();
        assert!(checked(&t).is_none());
        assert!(empty_trash(&t).is_err());
        assert!(delete_one(&t, &t.files().join("Documents")).is_err());
        assert_eq!(std::fs::read(victim.join("Documents/thesis.txt")).unwrap(), b"years of work");
        std::fs::remove_file(t.files()).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn emptying_a_trash_removes_a_link_inside_it_but_never_what_it_points_at() {
        let root = std::env::temp_dir().join(format!("leaf-unix-trash-inner-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let outside = root.join("outside");
        std::fs::create_dir_all(outside.join("keep")).unwrap();
        std::fs::write(outside.join("keep/a.txt"), b"mine").unwrap();
        let dev = std::fs::metadata(&root).unwrap().dev();
        let t = Trash { dir: root.join("Trash"), top: None };
        ready(&t, dev).unwrap();
        // a trashed link to a folder elsewhere, a trashed folder holding such a link, and a plain file
        std::os::unix::fs::symlink(&outside, t.files().join("l")).unwrap();
        std::fs::create_dir(t.files().join("d")).unwrap();
        std::os::unix::fs::symlink(&outside, t.files().join("d/inner")).unwrap();
        std::fs::write(t.files().join("f.txt"), b"x").unwrap();
        for n in ["l", "d", "f.txt"] {
            std::fs::write(t.info_of(std::ffi::OsStr::new(n)), format!("[Trash Info]
Path=/x/{n}
DeletionDate=2026-11-21T07:00:00
")).unwrap();
        }
        assert_eq!(empty_trash(&t).unwrap(), 0);
        assert_eq!(std::fs::read_dir(t.files()).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(t.info()).unwrap().count(), 0);
        assert_eq!(std::fs::read(outside.join("keep/a.txt")).unwrap(), b"mine", "the link's target survives");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_move_into_the_home_trash_leaves_no_partial_copy_and_no_record() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("leaf-unix-trash-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let d = root.join("stick/D");
        std::fs::create_dir_all(d.join("ro")).unwrap();
        std::fs::write(d.join("ro/a.txt"), b"a").unwrap();
        // (a socket is not copied: the move fails, with the read-only folder already copied or still to come)
        let _socket = std::os::unix::net::UnixListener::bind(d.join("s")).unwrap();
        std::fs::set_permissions(d.join("ro"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let t = Trash { dir: root.join("Trash"), top: None };
        ready(&t, std::fs::metadata(&root).unwrap().dev()).unwrap();
        let tracker = Tracker::new(Box::new(|_, _, _| {}), Default::default());
        let mover = |from: &Path, to: &Path| copy_into_trash(from, to, &tracker, 0, 1);
        let r = put_with(&t, &d, &mover);
        std::fs::set_permissions(d.join("ro"), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(r.is_err(), "nothing was trashed");
        assert_eq!(std::fs::read_dir(t.files()).unwrap().count(), 0, "no partial copy");
        assert_eq!(std::fs::read_dir(t.info()).unwrap().count(), 0, "no record");
        assert_eq!(std::fs::read(d.join("ro/a.txt")).unwrap(), b"a");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_home_trash_record_stays_when_some_originals_could_not_be_removed() {
        let root = std::env::temp_dir().join(format!("leaf-unix-trash-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let d = root.join("stick/D");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.txt"), b"a").unwrap();
        let dev = std::fs::metadata(&root).unwrap().dev();
        let t = Trash { dir: root.join("Trash"), top: None };
        ready(&t, dev).unwrap();
        // what move_across answers when the copy is whole but an original could not be removed (made up here: as root on the test
        // machine nothing refuses an unlink)
        let mover = |from: &Path, to: &Path| -> io::Result<()> {
            std::fs::create_dir(to)?;
            std::fs::copy(from.join("a.txt"), to.join("a.txt"))?;
            Err(io::Error::other("copied, but the original could not be removed"))
        };
        let (dst, warn) = put_with(&t, &d, &mover).unwrap();
        assert!(warn.is_some(), "the job says what went wrong");
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"a");
        assert!(t.info_of(std::ffi::OsStr::new("D")).exists(), "the record is kept");
        assert_eq!(list_one(&t).len(), 1, "the item is visible in the trash");
        // a mover that fails before anything arrived: the record goes
        let none = |_: &Path, _: &Path| -> io::Result<()> { Err(io::Error::other("nothing copied")) };
        assert!(put_with(&t, &d, &none).is_err());
        assert_eq!(std::fs::read_dir(t.info()).unwrap().count(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }}
