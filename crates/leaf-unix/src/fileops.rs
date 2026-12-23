//! Linux backend of rf_win::fileops. Status: REAL (rename, new items, routing of copy/move to `fastcopy` and of delete to `recycle`
//! or `fastdelete`).
//!
//! Data safety: a rename never replaces an existing item (`renameat2(RENAME_NOREPLACE)`; there is no "exists, then rename" check
//! anywhere). There is no shell engine on Linux: transfers always go through our own engine, deletes through our own trash or our own
//! permanent delete.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use leaf_common::fileops::{ByteProgress, Tracker, Transfer};

/// The form of `p` for std calls (rf-win: keeps trailing dots and spaces); here a path already means what it says.
pub fn verbatim(p: &Path) -> PathBuf {
    p.to_path_buf()
}

/// A path as a C string (an inner NUL byte cannot be in a real Linux path: it is an error).
pub(crate) fn cpath(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

/// The last OS error after a failed libc call.
pub(crate) fn last_err() -> io::Error {
    io::Error::last_os_error()
}

/// `renameat2(AT_FDCWD, from, AT_FDCWD, to, flags)` through the system call (glibc before 2.28 has no wrapper).
pub(crate) fn renameat2(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
    let (a, b) = (cpath(from)?, cpath(to)?);
    // SAFETY: both pointers are NUL-terminated strings that live until the call returns; the other arguments are plain integers.
    let r = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), flags) };
    if r == 0 { Ok(()) } else { Err(last_err()) }
}

/// Renames `path` to `new_name` in the same folder. `Ok(true)` when it was renamed; an error when an item of that name exists (never
/// replaced), when the name is not a plain name, or when the system refuses.
pub fn rename(path: &Path, new_name: &str) -> anyhow::Result<bool> {
    require_text_names(&[path])?;
    anyhow::ensure!(
        !new_name.is_empty() && new_name != "." && new_name != ".." && !new_name.contains('/') && !new_name.contains('\0'),
        "Invalid file name"
    );
    let to = path.with_file_name(new_name);
    if to == path {
        return Ok(true);
    }
    // a case-only change on a file system that does not tell case apart (vfat, exfat): the "other" name is the same item, so a
    // no-replace rename refuses; go through a temporary name in the same folder instead
    if let (Ok(a), Ok(b)) = (std::fs::symlink_metadata(path), std::fs::symlink_metadata(&to)) {
        if a.dev() == b.dev() && a.ino() == b.ino() {
            let tmp = unique_name(path.parent().unwrap_or(Path::new(".")), &format!(".leaf-rename-{}", std::process::id()), "");
            rename_no_replace(path, &tmp)?;
            if let Err(e) = rename_no_replace(&tmp, &to) {
                // put it back under its old name; if even that fails, say where it is
                if rename_no_replace(&tmp, path).is_err() {
                    anyhow::bail!("{e} (the item is now at {})", tmp.display());
                }
                return Err(e.into());
            }
            return Ok(true);
        }
    }
    rename_no_replace(path, &to)?;
    Ok(true)
}

/// Listings show a name that is not UTF-8 with replacement characters, and a path built from that names nothing (or another file,
/// one really called that). An operation on such a path is refused and says why: "not found", or a delete that finds nothing to
/// do and reports success, would not.
pub(crate) fn require_text_names<P: AsRef<Path>>(paths: &[P]) -> anyhow::Result<()> {
    for p in paths {
        let p = p.as_ref();
        // every part: a folder above can be the one that is listed under such a name
        for part in p.ancestors() {
            // (a part that carries the name's own bytes is not UTF-8 itself and passes)
            let (Some(dir), Some(name)) = (part.parent(), part.file_name().and_then(|n| n.to_str())) else { continue };
            // (only now is a folder read)
            if !name.contains(char::REPLACEMENT_CHARACTER) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(if dir.as_os_str().is_empty() { Path::new(".") } else { dir }) else { continue };
            let stands_in = entries.filter_map(Result::ok).map(|e| e.file_name()).any(|n| n.to_str().is_none() && n.to_string_lossy() == name);
            anyhow::ensure!(!stands_in, "{}: a name here is not valid text (UTF-8), and leaf cannot handle it. Nothing was done; rename it in a terminal first.", p.display());
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Tests: act as a file system without `renameat2` flags (NFS, FUSE without rename2).
    pub(crate) static NO_RENAME2: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: with [`NO_RENAME2`], a server that renames over nothing, not even our own placeholder (SFTP without posix-rename).
    static NO_OVERWRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Plain rename that fails (`AlreadyExists`) instead of silently replacing an existing target. Where the file system does not know
/// `RENAME_NOREPLACE` (NFS rejects any rename flag; FUSE file systems without rename2, such as ntfs-3g, sshfs and gvfs mounts,
/// answer EINVAL), the name is claimed with an empty item of its kind, which the rename then replaces. Not link + unlink: a
/// program that saves over `from` between the two would have its new file removed, while a rename carries whatever is there.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    let forced = NO_RENAME2.with(|f| f.get());
    #[cfg(not(test))]
    let forced = false;
    let e = if forced { io::Error::from_raw_os_error(libc::EINVAL) } else {
        match renameat2(from, to, libc::RENAME_NOREPLACE) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        }
    };
    if !matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)) {
        return Err(e);
    }
    let m = std::fs::symlink_metadata(from)?;
    // (EINVAL is also the answer for moving a folder into itself: nothing is made in there)
    if m.is_dir() && to.starts_with(from) {
        return Err(e);
    }
    rename_over_claim(from, to, &m)
}

/// Claims `to` with an empty folder (`mkdir`) or an empty file (`O_EXCL`), either of which fails when the name is taken, and renames
/// `from` (what `m` says it is) over that. When the rename fails, only the empty placeholder goes again.
fn rename_over_claim(from: &Path, to: &Path, m: &std::fs::Metadata) -> io::Result<()> {
    let is_dir = m.is_dir();
    if is_dir {
        std::fs::DirBuilder::new().mode(0o700).create(to)?;
    } else {
        drop(std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(to)?);
    }
    let claim = std::fs::symlink_metadata(to)?.ino();
    #[cfg(test)]
    let refused = NO_OVERWRITE.with(|f| f.get());
    #[cfg(not(test))]
    let refused = false;
    let moved = if refused { Err(io::Error::from_raw_os_error(libc::EEXIST)) } else { std::fs::rename(from, to) };
    let Err(e) = moved else { return Ok(()) };
    let gone = std::fs::symlink_metadata(from).is_err_and(|g| g.kind() == io::ErrorKind::NotFound);
    match std::fs::symlink_metadata(to) {
        // (the reply was lost: it did move)
        Ok(t) if gone && t.dev() == m.dev() && t.ino() == m.ino() => Ok(()),
        // (only our placeholder: a name someone put there meanwhile is theirs; a folder goes only while empty)
        Ok(t) if t.ino() == claim && (if is_dir { t.is_dir() } else { t.len() == 0 }) => {
            let cleared = if is_dir { std::fs::remove_dir(to) } else { std::fs::remove_file(to) };
            if !matches!(e.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY)) {
                return Err(e);
            }
            // "It exists" was said of our own placeholder: the name is free. Handed on as it is, a caller would take the name
            // for taken and try the next one, for ever.
            let cannot = io::Error::from_raw_os_error(libc::EOPNOTSUPP);
            if is_dir || cleared.is_err() {
                return Err(cannot);
            }
            link_over(from, to, m, cannot)
        }
        _ => Err(e),
    }
}

/// The second way for a file on a server that renames over nothing: a second name, then the old one goes. Only while `from`
/// still is the item `m` describes; a newer one saved there stays where it is.
fn link_over(from: &Path, to: &Path, m: &std::fs::Metadata, cannot: io::Error) -> io::Result<()> {
    // link() does not follow a symlink (linkat without AT_SYMLINK_FOLLOW): the link itself gets the second name
    match std::fs::hard_link(from, to) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => return Err(cannot),
    }
    let now = std::fs::symlink_metadata(from);
    let same = now.as_ref().is_ok_and(|n| (n.dev(), n.ino(), n.size(), n.mtime(), n.mtime_nsec()) == (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec()));
    match now {
        // (the old name is gone already: the new one may be the only one left, it stays)
        Err(g) if g.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ if !same => {
            let _ = std::fs::remove_file(to);
            return Err(io::Error::other("the file changed while it was being renamed"));
        }
        _ => {}
    }
    if let Err(e) = std::fs::remove_file(from) {
        // An error does not prove the old name is still there (NFS: the reply was lost and the retry says ENOENT). The new
        // name is taken away again only while the old one still names the same item; with the old name gone the rename is
        // done; with another item there now, both stay and the error is reported.
        return match (std::fs::symlink_metadata(from), std::fs::symlink_metadata(to)) {
            (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino() => {
                let _ = std::fs::remove_file(to);
                Err(e)
            }
            (Err(g), _) if g.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(e),
        };
    }
    Ok(())
}

/// Puts `bytes` in place of the file at `path` with no moment where the file is half written (the text editor's save): they go to
/// a temp file beside it with the original's mode (and owner where allowed), which is synced and then renamed over the original.
/// Any failure removes the temp file and leaves the original as it was. A link is written through to its target, and stays a link.
pub fn replace_contents(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let real = std::fs::canonicalize(path)?;
    let meta = std::fs::metadata(&real)?;
    let mut name = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // (the temp name adds about 40 bytes: a name near the 255 limit would not fit)
    while name.len() > 100 {
        name.pop();
    }
    let mut n = 0;
    let (tmp, mut f) = loop {
        let tmp = real.with_file_name(format!(".{name}.leaf-save-{}-{n}.tmp", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 50 => n += 1,
            Err(e) => return Err(e),
        }
    };
    let r = (|| {
        f.write_all(bytes)?;
        // (another user's file in a shared folder: the owner stays only for root; the mode is what matters). The owner goes first: a
        // chown clears the setuid and setgid bits, which the mode then puts back.
        let _ = std::os::unix::fs::fchown(&f, Some(meta.uid()), Some(meta.gid()));
        f.set_permissions(std::fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &real)?;
        if let Some(dir) = real.parent().and_then(|d| std::fs::File::open(d).ok()) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// `name`, `name (2)`, … (the caller passes the name in the UI language): the created path.
pub fn new_folder(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let p = unique_name(dir, name, "");
    std::fs::create_dir(&p)?;
    Ok(p)
}

/// The created path of a new empty text file (`create_new`: an item that appeared meanwhile is an error, never truncated).
pub fn new_text_file(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let p = unique_name(dir, name, ".txt");
    std::fs::OpenOptions::new().write(true).create_new(true).open(&p)?;
    Ok(p)
}

/// A name under `dir` that nothing holds yet (not even a dangling link): `stem.ext`, `stem (2).ext`, …
pub fn unique_name(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let free = |p: &Path| std::fs::symlink_metadata(p).is_err();
    let first = dir.join(format!("{stem}{ext}"));
    if free(&first) {
        return first;
    }
    (2..).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|p| free(p)).unwrap()
}

/// Whether `a` and `b` are on the same device (file system), by `st_dev`. `a` is taken as it lies (a link is moved as a link), `b`
/// is followed (it is the destination folder). `false` when either cannot be read.
pub fn same_device(a: &Path, b: &Path) -> bool {
    match (std::fs::symlink_metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev(),
        _ => false,
    }
}

/// Copy or move with in-app progress: always our own engine ([`crate::fastcopy::transfer`]); there is no shell engine here.
pub fn transfer_tracked(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    crate::fastcopy::transfer(kind, sources, dest_dir, tracker)
}

/// Delete with in-app progress: to the trash ([`crate::recycle::trash_tracked`]; a mount without a usable trash answers
/// [`crate::recycle::NoTrash`] and nothing is changed), or permanently ([`crate::fastdelete::delete_permanent`]).
pub fn delete_tracked(paths: &[PathBuf], permanent: bool, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    if permanent {
        crate::fastdelete::delete_permanent(paths, tracker, crate::fastdelete::threads_for(paths))
    } else {
        crate::recycle::trash_tracked(paths, tracker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_renamed_without_rename_flags_and_nothing_is_replaced() {
        let root = std::env::temp_dir().join(format!("leaf-unix-rename-noflags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/in")).unwrap();
        std::fs::create_dir_all(root.join("taken")).unwrap();
        std::fs::write(root.join("a/in/x"), b"x").unwrap();
        NO_RENAME2.with(|f| f.set(true));
        // an empty folder of that name is somebody's too
        let taken = rename(&root.join("a"), "taken");
        let inside = rename_no_replace(&root.join("a"), &root.join("a/b"));
        let done = rename(&root.join("a"), "b");
        NO_RENAME2.with(|f| f.set(false));
        assert!(taken.is_err());
        assert!(inside.is_err());
        assert!(done.unwrap());
        assert!(root.join("taken").is_dir());
        assert!(!root.join("a").exists());
        assert!(!root.join("b/b").exists(), "nothing made inside the folder");
        assert_eq!(std::fs::read(root.join("b/in/x")).unwrap(), b"x");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_name_that_is_not_text_is_refused_and_the_file_stays() {
        use std::os::unix::ffi::OsStrExt;
        let root = std::env::temp_dir().join(format!("leaf-unix-nottext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("to")).unwrap();
        let raw = root.join(std::ffi::OsStr::from_bytes(b"a\xff.txt"));
        std::fs::write(&raw, b"x").unwrap();
        // what a listing hands on
        let shown = root.join("a\u{FFFD}.txt");
        let t = || Arc::new(Tracker::new(Box::new(|_, _, _| {}), Default::default()));
        assert!(delete_tracked(std::slice::from_ref(&shown), true, t()).is_err());
        assert!(delete_tracked(std::slice::from_ref(&shown), false, t()).is_err());
        assert!(rename(&shown, "b.txt").is_err());
        assert!(transfer_tracked(Transfer::Copy, std::slice::from_ref(&shown), &root.join("to"), t()).is_err());
        assert_eq!(std::fs::read(&raw).unwrap(), b"x");
        // a file really called that, alone in its folder, is an ordinary one
        std::fs::write(root.join("to/c\u{FFFD}"), b"c").unwrap();
        assert!(require_text_names(&[root.join("to/c\u{FFFD}")]).is_ok());
        assert!(require_text_names(&[raw]).is_ok());
        // a folder above: the delete must not take "nothing there" for done
        let folder = root.join(std::ffi::OsStr::from_bytes(b"d\xff"));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("in"), b"i").unwrap();
        let under = root.join("d\u{FFFD}/in");
        assert!(delete_tracked(std::slice::from_ref(&under), false, t()).is_err());
        assert!(delete_tracked(std::slice::from_ref(&under), true, t()).is_err());
        assert_eq!(std::fs::read(folder.join("in")).unwrap(), b"i");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_server_that_renames_over_nothing_does_not_make_the_name_look_taken() {
        let root = std::env::temp_dir().join(format!("leaf-unix-rename-noover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("a"), b"a").unwrap();
        NO_RENAME2.with(|f| f.set(true));
        NO_OVERWRITE.with(|f| f.set(true));
        let file = rename_no_replace(&root.join("a"), &root.join("b"));
        let dir = rename_no_replace(&root.join("dir"), &root.join("dir2"));
        NO_RENAME2.with(|f| f.set(false));
        NO_OVERWRITE.with(|f| f.set(false));
        file.unwrap();
        assert_eq!(std::fs::read(root.join("b")).unwrap(), b"a");
        assert!(!root.join("a").exists());
        assert_ne!(dir.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(root.join("dir").is_dir() && !root.join("dir2").exists(), "the placeholder is gone");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rename_never_replaces() {
        let root = std::env::temp_dir().join(format!("leaf-unix-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dir")).unwrap();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        std::fs::write(&a, b"aaa").unwrap();
        std::fs::write(&b, b"bbb").unwrap();
        // onto an existing file: refused, both untouched
        assert!(rename(&a, "b.txt").is_err());
        assert_eq!(rename_no_replace(&a, &b).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        // onto an existing folder, and a folder onto a file: refused
        assert!(rename(&a, "dir").is_err());
        assert!(rename(&root.join("dir"), "b.txt").is_err());
        // a case-only change onto another item that exists (ext4/tmpfs tell case apart): refused
        let big = root.join("A.txt");
        std::fs::write(&big, b"AAA").unwrap();
        assert!(rename(&a, "A.txt").is_err());
        assert_eq!(std::fs::read(&a).unwrap(), b"aaa");
        assert_eq!(std::fs::read(&b).unwrap(), b"bbb");
        assert_eq!(std::fs::read(&big).unwrap(), b"AAA");
        assert!(root.join("dir").is_dir());
        // names that are not a plain name
        for bad in ["", ".", "..", "x/y"] {
            assert!(rename(&a, bad).is_err(), "{bad:?}");
        }
        // a free name works
        assert!(rename(&a, "c.txt").unwrap());
        assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"aaa");
        assert!(std::fs::symlink_metadata(&a).is_err());
        // new items never take a name that is held
        assert_eq!(new_text_file(&root, "b").unwrap(), root.join("b (2).txt"));
        assert_eq!(std::fs::read(&b).unwrap(), b"bbb");
        assert_eq!(new_folder(&root, "dir").unwrap(), root.join("dir (2)"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
