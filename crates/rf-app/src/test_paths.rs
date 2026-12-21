//! Paths for tests of behaviour every system has: written as Windows paths, read on another system as that system's.

use std::path::PathBuf;

/// `C:\x` stays as written on Windows and is `/C/x` elsewhere; `\\server\share` is `//server/share` there.
pub(crate) fn os(windows: &str) -> String {
    if cfg!(windows) {
        return windows.to_string();
    }
    let t = windows.replace('\\', "/");
    match t.split_once(':') {
        Some((drive, rest)) if drive.len() == 1 => format!("/{drive}{rest}"),
        _ => t,
    }
}

pub(crate) fn osp(windows: &str) -> PathBuf {
    PathBuf::from(os(windows))
}
