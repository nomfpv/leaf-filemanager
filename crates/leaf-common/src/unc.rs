//! Is a path a network share? Asked before anything looks at a path a connected program named: merely asking a `\\host\share`
//! whether a file is there connects to the host and offers it the user's Windows login. Text only.

/// The share `path` is on, as `\\host\share` in lower case, `None` for a local path. A mapped drive letter is a local path
/// here (the user mapped it). Device paths that are no plain drive count as shares. Always `None` outside Windows.
pub fn share_of(path: &str) -> Option<String> {
    if cfg!(windows) { windows_share(path) } else { None }
}

fn windows_share(path: &str) -> Option<String> {
    let p = path.trim().replace('/', "\\").to_lowercase();
    let rest = if let Some(device) = p.strip_prefix(r"\\?\").or_else(|| p.strip_prefix(r"\\.\")).or_else(|| p.strip_prefix(r"\??\")) {
        match device.strip_prefix("unc\\") {
            Some(unc) => unc,
            None if device.as_bytes().get(1) == Some(&b':') => return None,
            None => return Some(p),
        }
    } else {
        p.strip_prefix(r"\\")?
    };
    let mut parts = rest.split('\\').filter(|c| !c.is_empty());
    let host = parts.next().unwrap_or("");
    Some(match parts.next() {
        Some(share) => format!(r"\\{host}\{share}"),
        None => format!(r"\\{host}"),
    })
}

#[cfg(test)]
mod tests {
    use super::windows_share;

    #[test]
    fn shares_are_told_from_local_paths() {
        for p in [r"\\Host\Share\a\b", "//host/share/a", r"\\?\UNC\host\share\a", r"\\.\unc\host\share"] {
            assert_eq!(windows_share(p).as_deref(), Some(r"\\host\share"), "{p}");
        }
        assert!(windows_share(r"\\?\GLOBALROOT\Device\Mup\host\share").is_some());
        for p in [r"C:\a", r"z:\a", r"\\?\C:\a", r"a\b", r"\a"] {
            assert_eq!(windows_share(p), None, "{p}");
        }
    }
}
