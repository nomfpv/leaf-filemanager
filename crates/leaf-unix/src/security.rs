//! Linux backend of rf_win::security. Status: REAL for what Linux has (owner, group, the mode; chmod; `getfacl` text when the tool
//! exists). There is no Windows-style ACL list here: `read` answers the owner and an empty list, and the app shows the mode grid of
//! `unix_info` instead (the pure part of it is `leaf_common::perms`).

use anyhow::{Result, anyhow};
use leaf_common::perms::Mode;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

// TYPE-COPY(rf-win src/security.rs:33)
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Security {
    pub owner: Option<String>,
    pub entries: Vec<Entry>,
    pub null_dacl: bool,
    pub protected: bool,
}

pub fn read(path: &Path) -> Result<Security> {
    let m = std::fs::symlink_metadata(path)?;
    Ok(Security { owner: Some(user_name(m.uid())), ..Default::default() })
}

/// What the Security tab shows on Linux.
#[derive(Debug, Clone, PartialEq)]
pub struct UnixInfo {
    pub owner: String,
    pub group: String,
    pub mode: Mode,
    pub is_dir: bool,
    pub is_link: bool,
    /// The user running leaf may change the mode (owner or root).
    pub can_change: bool,
}

fn user_name(uid: u32) -> String {
    let mut buf = vec![0u8; 4096];
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut out) };
    if rc == 0 && !out.is_null() {
        unsafe { std::ffi::CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned()
    } else {
        uid.to_string()
    }
}

fn group_name(gid: u32) -> String {
    let mut buf = vec![0u8; 4096];
    let mut gr: libc::group = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::group = std::ptr::null_mut();
    let rc = unsafe { libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr().cast(), buf.len(), &mut out) };
    if rc == 0 && !out.is_null() {
        unsafe { std::ffi::CStr::from_ptr(gr.gr_name) }.to_string_lossy().into_owned()
    } else {
        gid.to_string()
    }
}

/// Owner, group and mode of `path` (a link answers its own, not its target's).
pub fn unix_info(path: &Path) -> Result<UnixInfo> {
    let m = std::fs::symlink_metadata(path)?;
    let euid = unsafe { libc::geteuid() };
    Ok(UnixInfo {
        owner: user_name(m.uid()),
        group: group_name(m.gid()),
        mode: Mode::new(m.mode()),
        is_dir: m.is_dir(),
        is_link: m.file_type().is_symlink(),
        can_change: euid == 0 || euid == m.uid(),
    })
}

fn not_yours(path: &Path) -> anyhow::Error {
    anyhow!("Only the owner of \"{}\" can change its permissions.", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
}

fn chmod_one(path: &Path, mode: Mode) -> Result<bool> {
    let m = std::fs::symlink_metadata(path)?;
    if m.file_type().is_symlink() {
        return Ok(false);
    }
    let euid = unsafe { libc::geteuid() };
    if euid != 0 && euid != m.uid() {
        return Err(not_yours(path));
    }
    if m.mode() & 0o7777 == mode.0 {
        return Ok(false);
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode.0)).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    Ok(true)
}

/// Sets the mode of one item (a link is left alone: chmod would follow it). Only the owner (or root) may; the error text says so.
pub fn chmod(path: &Path, mode: Mode) -> Result<()> {
    crate::fileops::require_text_names(&[path])?;
    chmod_one(path, mode).map(|_| ())
}

/// The mode a folder gets from a `chmod` of a whole tree that asked for `mode`: the x of `chmod -R X`. Its owner can always enter
/// it (else the walk could not either), and so can every class that may read it.
fn folder_mode(mode: Mode) -> u32 {
    let m = mode.0 & 0o777;
    m | (m & 0o444) >> 2 | 0o100
}

/// The mode a file of such a tree gets: x only when it had one before (`had`), so that documents do not become programs.
fn file_mode(mode: Mode, had: u32) -> u32 {
    let m = mode.0 & 0o777;
    if had & 0o111 != 0 { m } else { m & 0o666 }
}

/// What [`chmod_tree`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeChmod {
    /// Items whose mode changed, the folder itself included.
    pub changed: usize,
    /// The mode the folder itself has now.
    pub top: Mode,
    pub cancelled: bool,
    /// The first thing that failed; the walk ended there.
    pub error: Option<String>,
}

/// `chmod` on `dir` and everything under it, as `chmod -R` with `X`: folders stay enterable, files get x only if they had it. `dir`
/// is left as it is when it already has what a folder would get; the special bits of `mode` go to `dir` only, and the folders
/// below keep their setgid bit (what makes new files take the folder's group). Links are neither changed nor entered.
/// The first error stops, `cancel` is polled per item; either way the answer says how far it came.
pub fn chmod_tree(dir: &Path, mode: Mode, cancel: &dyn Fn() -> bool) -> TreeChmod {
    let now = std::fs::symlink_metadata(dir).map(|m| m.mode() & 0o7777).unwrap_or(mode.0);
    let mut done = TreeChmod { changed: 0, top: Mode::new(now), cancelled: false, error: None };
    if let Err(e) = crate::fileops::require_text_names(&[dir]).and_then(|()| walk_chmod(dir, mode, cancel, &mut done)) {
        done.error = Some(format!("{e:#}"));
    }
    done
}

fn walk_chmod(dir: &Path, mode: Mode, cancel: &dyn Fn() -> bool, done: &mut TreeChmod) -> Result<()> {
    if cancel() {
        done.cancelled = true;
        return Ok(());
    }
    // (compared with the folder form: with 0644 asked for, a folder that is 0644 now is closed and the walk would end in it)
    let top = Mode::new(mode.0 & !0o777 | folder_mode(mode));
    if done.top != top {
        if chmod_one(dir, top)? {
            done.changed += 1;
            done.top = top;
        }
    }
    let inner = Mode::new(folder_mode(mode));
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).map_err(|e| anyhow!("{}: {e}", d.display()))? {
            if cancel() {
                done.cancelled = true;
                return Ok(());
            }
            let p = e?.path();
            let m = std::fs::symlink_metadata(&p).map_err(|e| anyhow!("{}: {e}", p.display()))?;
            if m.file_type().is_symlink() {
                continue;
            }
            let want = if m.is_dir() { Mode::new(inner.0 | m.mode() & 0o2000) } else { Mode::new(file_mode(mode, m.mode())) };
            if chmod_one(&p, want)? {
                done.changed += 1;
            }
            if m.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(())
}

/// The output of `getfacl` for `path` when that tool is installed (a few lines of text); `None` when it is not, or has nothing to say.
pub fn acl_text(path: &Path) -> Option<String> {
    use std::process::Command;
    let mut cmd = Command::new("getfacl");
    cmd.arg("-p").arg("--").arg(path);
    // (a time limit, and what getfacl prints is read whole: a few lines)
    let o = leaf_proc::output_helper(&mut cmd, Some(std::time::Duration::from_secs(10))).ok()?;
    let out = String::from_utf8_lossy(&o.stdout[..o.stdout.len().min(64 * 1024)]).into_owned();
    let ok = o.status.success();
    let t: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')).collect();
    (ok && !t.is_empty()).then(|| t.join("\n"))
}

// TYPE-COPY(rf-win src/security.rs:186)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Right {
    Full,
    Modify,
    ReadExecute,
    List,
    Read,
    Write,
    Special,
}

pub const RIGHTS: [Right; 7] = [
    Right::Full,
    Right::Modify,
    Right::ReadExecute,
    Right::List,
    Right::Read,
    Right::Write,
    Right::Special,
];

/// No Windows access masks here: nothing is ticked.
pub fn ticks(_mask: u32, _is_dir: bool) -> Vec<Right> {
    Vec::new()
}

// TYPE-COPY(rf-win security.rs:21)
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub sid: String,
    pub allow: u32,
    pub deny: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chmod_changes_own_files_and_trees_but_not_links() {
        let dir = std::env::temp_dir().join(format!("leaf-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::write(dir.join("sub/b.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.join("a.txt"), dir.join("link")).unwrap();
        chmod(&dir.join("a.txt"), Mode::new(0o600)).unwrap();
        assert_eq!(unix_info(&dir.join("a.txt")).unwrap().mode.octal(), "600");
        assert!(unix_info(&dir.join("a.txt")).unwrap().can_change);
        let mode_of = |p: &str| std::fs::metadata(dir.join(p)).unwrap().mode() & 0o777;
        std::fs::write(dir.join("run.sh"), b"x").unwrap();
        chmod(&dir.join("run.sh"), Mode::new(0o700)).unwrap();
        let done = chmod_tree(&dir, Mode::new(0o755), &|| false);
        assert!(done.error.is_none() && !done.cancelled && done.changed >= 2, "{done:?}");
        assert_eq!((mode_of("sub"), mode_of("sub/b.txt"), mode_of("run.sh")), (0o755, 0o644, 0o755));
        // without any x asked for, folders stay enterable and programs stop being ones
        let done = chmod_tree(&dir, Mode::new(0o644), &|| false);
        assert!(done.error.is_none(), "{done:?}");
        assert_eq!(done.top.0, 0o755);
        assert_eq!((mode_of("sub"), mode_of("sub/b.txt"), mode_of("run.sh")), (0o755, 0o644, 0o644));
        assert!(unix_info(&dir.join("link")).unwrap().is_link);
        // a shared folder below keeps handing its group on
        std::fs::set_permissions(dir.join("sub"), std::fs::Permissions::from_mode(0o2775)).unwrap();
        assert!(chmod_tree(&dir, Mode::new(0o755), &|| false).error.is_none());
        assert_eq!(std::fs::metadata(dir.join("sub")).unwrap().mode() & 0o7777, 0o2755);
        // a top folder that is closed is opened although its mode is the one asked for
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o644)).unwrap();
        let done = chmod_tree(&dir, Mode::new(0o644), &|| false);
        assert!(done.error.is_none() && done.top.0 == 0o755, "{done:?}");
        let none = chmod_tree(&dir, Mode::new(0o700), &|| true);
        assert!(none.cancelled && none.changed == 0, "{none:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
