//! Editing a file on a server (H10): the app fetches it into its cache, opens it in the local editor and watches the copy;
//! every save comes back here.
//!
//! - Before anything is sent, the server's file is looked at: if its size or time differ from what was fetched (someone else
//!   changed it meanwhile), nothing is uploaded and the caller gets `SaveError::Changed` (the app offers "Save as copy on
//!   server" instead, a new name next to it; nothing is ever written over the other person's version).
//! - Otherwise the new version is written to a temporary name beside the file; at the end the version on the server becomes
//!   `name.leaf-bak` (one backup, replaced each time) and the new one takes the name (`SftpFs::open_write_keeping_backup`).
//!   A cut connection leaves the server's file as it was.
//! - A backend without such a write (FTP, WebDAV, a mounted share) does it in steps: the upload beside the file, then the
//!   file to `name.leaf-bak`, then the upload to the name. At every point the old version is on the server under one of the
//!   two names (`save_in_steps`).
//! - The check and the final rename are separate requests: a change in that short moment is not seen (SFTP has no lock).

use std::io::Read;
use std::path::Path;

use leaf_vfs::{Fs, FsError, Kind, Meta, MetaChange, VPath, WriteOpts};

use crate::SftpFs;

/// What the server said about the file when it was fetched (or last saved).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fetched {
    pub size: u64,
    pub modified_ms: i64,
}

/// `Fetched::modified_ms` when the server's time of the new version could not be read after an upload: the next save then
/// compares the size only (rather than calling the file changed when it is not).
pub const UNKNOWN_TIME: i64 = i64::MIN;

impl Fetched {
    pub fn of(m: &Meta) -> Fetched {
        Fetched { size: m.size, modified_ms: m.modified_ms }
    }

    /// Whether the server's file `now` is still this version.
    pub fn same_as(&self, now: &Fetched) -> bool {
        self.size == now.size && (self.modified_ms == UNKNOWN_TIME || self.modified_ms == now.modified_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    /// The file on the server is not the one that was fetched any more (what it is now); nothing was sent.
    Changed(Fetched),
    /// The edited copy is empty and the server's file is not: nothing was sent (the caller asks first, then saves again
    /// with `allow_empty`).
    WouldEmpty,
    Fs(FsError),
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SaveError::Changed(_) => f.write_str("The file on the server changed since it was opened; your version was not uploaded"),
            SaveError::WouldEmpty => f.write_str("The edited copy is empty; it was not uploaded over the file on the server"),
            SaveError::Fs(e) => e.fmt(f),
        }
    }
}

impl From<FsError> for SaveError {
    fn from(e: FsError) -> SaveError {
        SaveError::Fs(e)
    }
}

/// What to do with an editing copy that is there before a fetch (left from an earlier run of leaf).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leftover {
    /// No copy there: fetch.
    None,
    /// The copy has the server file's size and time: it IS the server's version, used as it is (no fetch).
    Same,
    /// The copy differs (an edit that was never sent): moved aside to this path in the same folder; then fetch.
    SetAside(std::path::PathBuf),
}

/// Before an editing copy is fetched to `local`: a copy that is there already and differs from the server's file (`server`)
/// is renamed to `name (unsent <time>).ext` beside it, so an edit not sent before leaf closed is never overwritten. Nothing
/// is truncated or removed here.
pub fn set_aside_unsent(local: &Path, server: &Meta) -> std::io::Result<Leftover> {
    let m = match std::fs::symlink_metadata(local) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Leftover::None),
        Err(e) => return Err(e),
    };
    let secs = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let same = m.is_file() && m.len() == server.size && m.modified().is_ok_and(|t| secs(t) == server.modified_ms / 1000);
    if same {
        return Ok(Leftover::Same);
    }
    let dir = local.parent().ok_or_else(|| std::io::Error::other("no folder"))?;
    let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name.as_str(), ""),
    };
    let when = chrono::Local::now().format("%Y-%m-%d %H%M%S");
    for n in 1..1000 {
        let cand = if n == 1 { format!("{stem} (unsent {when}){ext}") } else { format!("{stem} (unsent {when} {n}){ext}") };
        let to = dir.join(cand);
        if std::fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        std::fs::rename(local, &to)?;
        return Ok(Leftover::SetAside(to));
    }
    Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
}

/// What [`refresh`] did.
#[derive(Debug, Default)]
pub struct Refreshed {
    /// The server's version that is in the copy now (`None`: the copy was left as it is).
    pub fetched: Option<Fetched>,
    /// Where a copy with an unsent change was moved to.
    pub aside: Option<std::path::PathBuf>,
}

/// "Edit" again on a file that is open for editing, `local` being its copy of `fetched`: when the server's file is another
/// one now (or the copy is gone) it is fetched again, beside the copy. Only once it is all there is the copy looked at
/// (`unsent`: it has a change the server never got, a save made during the download too), moved aside if so, and the new
/// file put in its place. A download that fails or is cancelled moves nothing.
#[allow(clippy::too_many_arguments)]
pub fn refresh(
    fs: &dyn Fs,
    v: &VPath,
    local: &Path,
    fetched: &Fetched,
    unsent: &dyn Fn() -> bool,
    max: u64,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Refreshed, FsError> {
    let server = fs.stat(v)?;
    let mut out = Refreshed::default();
    if fetched.same_as(&Fetched::of(&server)) && local.exists() {
        return Ok(out);
    }
    let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let new = local.with_file_name(leaf_vfs::copy::part_name(&name));
    let m = leaf_vfs::copy::fetch_file(fs, v, &new, max, None, cancelled, progress)?;
    out.fetched = Some(Fetched::of(&m));
    let placed = (|| -> std::io::Result<()> {
        if unsent() {
            match set_aside_unsent(local, &m)? {
                // (the copy is the server's version already)
                Leftover::Same => return std::fs::remove_file(&new),
                Leftover::SetAside(p) => out.aside = Some(p),
                Leftover::None => {}
            }
        }
        std::fs::rename(&new, local)
    })();
    if let Err(e) = placed {
        let _ = std::fs::remove_file(&new);
        return Err(match &out.aside {
            // the user must learn where their change went
            Some(p) => FsError::Other(format!("The new version could not be put in place ({e}). Your unsent change is kept at {}", p.display())),
            None => e.into(),
        });
    }
    Ok(out)
}

/// The name of the one backup kept beside an edited file.
pub fn backup_name(name: &str) -> String {
    format!("{name}.leaf-bak")
}

/// The backend of `v`, for the schemes edits go back to (rclone's writes have not been reviewed).
fn backend(v: &VPath) -> Result<std::sync::Arc<dyn Fs>, FsError> {
    match v.scheme() {
        "ftp" | "ftps" | "dav" | "davs" | "smb" | "nfs" => leaf_vfs::fs_for(v.scheme()),
        _ => Err(FsError::Unsupported),
    }
}

/// Uploads the edited `local` over `v`, unless the server's file changed since `fetched`, or `local` is empty and the
/// server's file is not (`WouldEmpty`, unless `allow_empty`: an editor that cut the file while saving must not empty the
/// server's). Returns what the server says about the new version (the next save compares with it). Blocks: a worker thread.
pub fn save_back(v: &VPath, local: &Path, fetched: &Fetched, allow_empty: bool, cancelled: &dyn Fn() -> bool) -> Result<Fetched, SaveError> {
    if v.scheme() == "sftp" {
        save_back_with(&crate::sftp_backend(), v, local, fetched, allow_empty, cancelled)
    } else {
        save_in_steps(&*backend(v)?, v, local, fetched, allow_empty, cancelled)
    }
}

/// Uploads `local` next to `v` under a new name (`name (edited).ext`, `name (edited 2).ext`...), never over anything.
pub fn save_as_copy(v: &VPath, local: &Path, cancelled: &dyn Fn() -> bool) -> Result<VPath, FsError> {
    if v.scheme() == "sftp" {
        save_as_copy_with(&*crate::sftp_backend(), v, local, cancelled)
    } else {
        save_as_copy_with(&*backend(v)?, v, local, cancelled)
    }
}

/// Uploads `local` as the new file `v`: under a part name first, and never over anything (`Exists`).
pub fn save_new(v: &VPath, local: &Path, cancelled: &dyn Fn() -> bool) -> Result<Fetched, FsError> {
    if v.scheme() == "sftp" {
        save_new_with(&*crate::sftp_backend(), v, local, cancelled)
    } else {
        save_new_with(&*backend(v)?, v, local, cancelled)
    }
}

fn save_new_with(fs: &dyn Fs, v: &VPath, local: &Path, cancelled: &dyn Fn() -> bool) -> Result<Fetched, FsError> {
    let part = v.parent().ok_or(FsError::Denied)?.join(&leaf_vfs::copy::part_name(v.name()));
    let sent = match fs.open_write(&part, WriteOpts::CREATE_NEW).and_then(|w| send(local, w, cancelled)).and_then(|n| fs.rename(&part, v, false).map(|()| n)) {
        Ok(n) => n,
        Err(e) => {
            // (a part file someone else put there is not ours to remove)
            if e != FsError::Exists || fs.stat(v).is_ok() {
                let _ = fs.remove(&part, false);
            }
            return Err(e);
        }
    };
    Ok(state_after(fs, v, sent))
}

pub(crate) fn save_back_with(fs: &SftpFs, v: &VPath, local: &Path, fetched: &Fetched, allow_empty: bool, cancelled: &dyn Fn() -> bool) -> Result<Fetched, SaveError> {
    unchanged(fs, v, local, fetched, allow_empty)?;
    let w = fs.open_write_keeping_backup(v, &backup_name(v.name()))?;
    let sent = send(local, w, cancelled)?;
    Ok(state_after(fs, v, sent))
}

/// [`save_back_with`] for a backend that can only write and rename.
fn save_in_steps(fs: &dyn Fs, v: &VPath, local: &Path, fetched: &Fetched, allow_empty: bool, cancelled: &dyn Fn() -> bool) -> Result<Fetched, SaveError> {
    unchanged(fs, v, local, fetched, allow_empty)?;
    let parent = v.parent().ok_or(FsError::Denied)?;
    let part = parent.join(&leaf_vfs::copy::part_name(v.name()));
    let backup = leaf_vfs::names::address_child(&parent, &backup_name(v.name())).map_err(|why| FsError::Other(why.into()))?;
    let w = fs.open_write(&part, WriteOpts::CREATE_NEW)?;
    let uploaded = send(local, w, cancelled).and_then(|sent| match fs.stat(&part) {
        Ok(m) if m.size != sent => Err(FsError::Other("The server did not keep the whole upload".into())),
        // (a server may not show a part file; the write itself ended well)
        Ok(_) | Err(FsError::NotFound) => Ok(sent),
        Err(e) => Err(e),
    });
    let sent = match uploaded.and_then(|sent| fs.rename(v, &backup, true).map(|()| sent)) {
        Ok(sent) => sent,
        Err(e) => {
            let _ = fs.remove(&part, false);
            return Err(e.into());
        }
    };
    if let Err(e) = fs.rename(&part, v, false) {
        // the old version takes its name back; only then is the upload not needed (it is still on this PC)
        return Err(SaveError::Fs(match fs.rename(&backup, v, false) {
            Ok(()) => {
                let _ = fs.remove(&part, false);
                e
            }
            Err(_) => FsError::Other(format!("The new version could not be put in place ({e}). On the server the old one is {} and yours {}", backup.name(), part.name())),
        }));
    }
    Ok(state_after(fs, v, sent))
}

/// Refuses a save over a file that is not the fetched one any more, or an empty one over a file that is not.
fn unchanged(fs: &dyn Fs, v: &VPath, local: &Path, fetched: &Fetched, allow_empty: bool) -> Result<(), SaveError> {
    let now = fs.stat(v)?;
    if now.kind != Kind::File {
        return Err(SaveError::Fs(FsError::Other("This is not a regular file on the server any more".into())));
    }
    if !fetched.same_as(&Fetched::of(&now)) {
        log::info!("remote: {} changed on the server since it was fetched; not uploaded", v.name());
        return Err(SaveError::Changed(Fetched::of(&now)));
    }
    if !allow_empty && now.size > 0 && std::fs::metadata(local).map_err(FsError::from)?.len() == 0 {
        return Err(SaveError::WouldEmpty);
    }
    Ok(())
}

/// The upload is done: a failed look at the new version (tried twice) must not make the next save look like someone else's
/// change; then its size is what was sent and its time unknown.
fn state_after(fs: &dyn Fs, v: &VPath, sent: u64) -> Fetched {
    match fs.stat(v).or_else(|_| fs.stat(v)) {
        Ok(m) => Fetched::of(&m),
        Err(e) => {
            log::info!("remote: uploaded {}, but its new state could not be read ({e})", v.name());
            Fetched { size: sent, modified_ms: UNKNOWN_TIME }
        }
    }
}

pub(crate) fn save_as_copy_with(fs: &dyn Fs, v: &VPath, local: &Path, cancelled: &dyn Fn() -> bool) -> Result<VPath, FsError> {
    // the copy is no more open than the file it is a version of (that one gone: only the user's)
    let mode = match fs.stat(v) {
        Ok(m) => m.mode.map(|m| m & 0o777),
        Err(FsError::NotFound) => Some(0o600),
        Err(e) => return Err(e),
    };
    let parent = v.parent().ok_or(FsError::Denied)?;
    let name = v.name();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 1..1000 {
        let cand = if n == 1 { format!("{stem} (edited){ext}") } else { format!("{stem} (edited {n}){ext}") };
        let to = leaf_vfs::names::address_child(&parent, &cand).map_err(|why| FsError::Other(why.into()))?;
        match fs.stat(&to) {
            Ok(_) => continue,
            Err(FsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        // written under a part name, so that the mode is set (and seen to be) before a byte is sent
        let part = parent.join(&leaf_vfs::copy::part_name(&cand));
        match write_copy(fs, local, &part, mode, cancelled).and_then(|()| fs.rename(&part, &to, false)) {
            Ok(()) => return Ok(to),
            Err(e) => {
                let _ = fs.remove(&part, false);
                if e != FsError::Exists {
                    return Err(e);
                }
            }
        }
    }
    Err(FsError::Exists)
}

/// `local` into the new file `part`, which has `mode` from before the first byte; a mode that cannot be set on a file
/// that not everyone may read ends it there.
fn write_copy(fs: &dyn Fs, local: &Path, part: &VPath, mode: Option<u32>, cancelled: &dyn Fn() -> bool) -> Result<(), FsError> {
    let Some(mode) = mode else { return send(local, fs.open_write(part, WriteOpts::CREATE_NEW)?, cancelled).map(|_| ()) };
    let exact = || match fs.set_meta(part, &MetaChange { modified_ms: None, mode: Some(mode) }) {
        Err(e) if mode & 0o044 != 0o044 => Err(e),
        r => {
            if let Err(e) = r {
                log::warn!("remote: the permissions of a copy could not be set ({e})");
            }
            Ok(())
        }
    };
    // (writable by the owner while it is written)
    let w = fs.open_write_with_mode(part, WriteOpts::CREATE_NEW, mode | 0o600)?;
    exact()?;
    send(local, w, cancelled)?;
    // (a shell host sets the mode it was opened with when the write ends)
    if mode != mode | 0o600 {
        exact()?;
    }
    Ok(())
}

/// The local file's bytes into `w`; only a finished upload takes the name (dropped on error or cancel).
fn send(local: &Path, mut w: Box<dyn leaf_vfs::WriteSink>, cancelled: &dyn Fn() -> bool) -> Result<u64, FsError> {
    let mut f = std::fs::File::open(local)?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut sent = 0u64;
    loop {
        if cancelled() {
            return Err(FsError::Cancelled);
        }
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        w.write_all(&buf[..n])?;
        sent += n as u64;
    }
    w.finish()?;
    Ok(sent)
}

#[cfg(test)]
mod steps_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use leaf_vfs::{Caps, Entry, MemFs, WriteSink};

    use super::*;

    /// A server that refuses every rename from the `fail_from`-th on (the first one only, when `once`).
    struct NoRename(Arc<MemFs>, AtomicUsize, usize, bool);

    impl Fs for NoRename {
        fn caps(&self) -> Caps {
            self.0.caps()
        }
        fn list(&self, d: &VPath, n: usize, c: &dyn Fn() -> bool, f: &mut dyn FnMut(Vec<Entry>)) -> Result<usize, FsError> {
            self.0.list(d, n, c, f)
        }
        fn stat(&self, p: &VPath) -> Result<Meta, FsError> {
            self.0.stat(p)
        }
        fn open_read(&self, p: &VPath, o: u64) -> Result<Box<dyn Read + Send>, FsError> {
            self.0.open_read(p, o)
        }
        fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn WriteSink>, FsError> {
            self.0.open_write(p, o)
        }
        fn mkdir(&self, p: &VPath) -> Result<(), FsError> {
            self.0.mkdir(p)
        }
        fn rename(&self, a: &VPath, b: &VPath, r: bool) -> Result<(), FsError> {
            let n = self.1.fetch_add(1, Ordering::Relaxed) + 1;
            if n == self.2 || (n > self.2 && !self.3) {
                return Err(FsError::Denied);
            }
            self.0.rename(a, b, r)
        }
        fn remove(&self, p: &VPath, r: bool) -> Result<(), FsError> {
            self.0.remove(p, r)
        }
        fn set_meta(&self, p: &VPath, m: &MetaChange) -> Result<(), FsError> {
            self.0.set_meta(p, m)
        }
    }

    #[test]
    fn a_new_file_is_never_written_over_another() {
        let dir = std::env::temp_dir().join(format!("leaf-new-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("a.txt");
        std::fs::write(&local, b"mine").unwrap();
        let mem = MemFs::new();
        let at = |p: &str| VPath::parse(&format!("mem://new/{p}")).unwrap();
        mem.put_dir(&at("d"), 1);
        assert_eq!(save_new_with(&mem, &at("d/a.txt"), &local, &|| false).unwrap().size, 4);
        assert_eq!(save_new_with(&mem, &at("d/a.txt"), &local, &|| false), Err(FsError::Exists));
        assert_eq!(save_new_with(&mem, &at("d/b.txt"), &local, &|| true), Err(FsError::Cancelled));
        let mut names = Vec::new();
        mem.list(&at("d"), 10, &|| false, &mut |v| names.extend(v.into_iter().map(|e| e.name.to_string()))).unwrap();
        assert_eq!(names, ["a.txt"], "no part file stays behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_in_steps_never_loses_the_old_version() {
        let dir = std::env::temp_dir().join(format!("leaf-steps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("a.txt");
        std::fs::write(&local, b"new text").unwrap();
        let at = |p: &str| VPath::parse(&format!("mem://steps/{p}")).unwrap();
        let read = |fs: &dyn Fs, p: &VPath| {
            let mut s = String::new();
            fs.open_read(p, 0).ok()?.read_to_string(&mut s).ok()?;
            Some(s)
        };
        // (the rename that fails, whether only it, where the old version is afterwards)
        for (fail, once, old_at) in [(1, true, "d/a.txt"), (2, true, "d/a.txt"), (2, false, "d/a.txt.leaf-bak"), (9, true, "d/a.txt.leaf-bak")] {
            let mem = Arc::new(MemFs::new());
            mem.put_dir(&at("d"), 1);
            mem.put_file(&at("d/a.txt"), b"old".to_vec(), 1);
            let fs = NoRename(mem, AtomicUsize::new(0), fail, once);
            let fetched = Fetched::of(&fs.stat(&at("d/a.txt")).unwrap());
            let r = save_in_steps(&fs, &at("d/a.txt"), &local, &fetched, false, &|| false);
            assert_eq!(r.is_ok(), fail == 9, "{fail} {once}");
            assert_eq!(read(&fs, &at(old_at)).as_deref(), Some("old"), "{fail} {once}");
            if fail == 9 {
                assert_eq!(read(&fs, &at("d/a.txt")).as_deref(), Some("new text"));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
