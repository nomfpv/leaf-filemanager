//! Path identity that is right on both systems. Windows paths compare without case and
//! with either slash; on Linux a path is exact and only `/` separates. These helpers are
//! the one place that says so, so no call site needs its own `cfg`.

use std::path::{Path, PathBuf};

/// The separator this system writes.
pub const SEP: char = std::path::MAIN_SEPARATOR;

pub fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// Text folded the way this system's file names compare: lowercase on Windows, as is on Linux.
pub fn fold(s: &str) -> String {
    if cfg!(windows) { s.to_lowercase() } else { s.to_string() }
}

/// ASCII-only fold, the same rule.
pub fn fold_ascii(s: &str) -> String {
    if cfg!(windows) { s.to_ascii_lowercase() } else { s.to_string() }
}

/// Whether two file or folder names are the same name here.
pub fn name_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b }
}

/// Where `path` is after `moves` (renames and moves, old and new path): the new path of the item itself or of the folder it is in,
/// `None` when none of them touches it. Every pair is read against the old paths (names swapped in one batch stay right), and the
/// closest folder wins.
pub fn after_moves(path: &Path, moves: &[(PathBuf, PathBuf)]) -> Option<PathBuf> {
    moves
        .iter()
        .filter(|(from, to)| !from.as_os_str().is_empty() && !to.as_os_str().is_empty())
        .filter_map(|(from, to)| {
            let mut parts = path.components();
            for f in from.components() {
                let here = parts.next()?;
                if !name_eq(&here.as_os_str().to_string_lossy(), &f.as_os_str().to_string_lossy()) {
                    return None;
                }
            }
            let rest = parts.as_path();
            // (joining nothing would add a separator)
            let now = if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) };
            Some((from.components().count(), now))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, now)| now)
}

/// A path as the key two spellings of one place share.
pub fn path_key(p: &Path) -> String {
    fold(&p.to_string_lossy())
}

/// Like `path_key`, without trailing separators.
pub fn path_key_trimmed(p: &Path) -> String {
    fold(trim_seps(&p.to_string_lossy()))
}

/// `s` without trailing separators of this system.
pub fn trim_seps(s: &str) -> &str {
    s.trim_end_matches(is_sep)
}

/// Whether two paths are the same place by spelling.
pub fn same_path(a: &Path, b: &Path) -> bool {
    path_key_trimmed(a) == path_key_trimmed(b)
}

/// Whether two names differ only in case (a case-only rename). Never on Linux: there
/// `a.txt` and `A.txt` are two files.
pub fn differ_only_in_case(a: &str, b: &str) -> bool {
    cfg!(windows) && a != b && a.to_lowercase() == b.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_follow_the_system() {
        let a = Path::new("/Work/Pics/");
        let b = Path::new("/work/pics");
        assert_eq!(same_path(a, b), cfg!(windows));
        assert!(same_path(a, Path::new("/Work/Pics")));
        assert_eq!(differ_only_in_case("A.txt", "a.txt"), cfg!(windows));
        assert!(!name_eq("A", "B"));
        assert_eq!(trim_seps("/x//"), "/x");
    }

    #[test]
    fn a_path_goes_where_its_folder_went() {
        let at = |p: &[&str]| p.iter().collect::<PathBuf>();
        // (two names swapped in one batch, and a folder renamed)
        let moves = [(at(&["t", "a"]), at(&["t", "b"])), (at(&["t", "b"]), at(&["t", "a"])), (at(&["t", "old"]), at(&["t", "new"]))];
        assert_eq!(after_moves(&at(&["t", "a"]), &moves), Some(at(&["t", "b"])));
        assert_eq!(after_moves(&at(&["t", "b", "in"]), &moves), Some(at(&["t", "a", "in"])));
        assert_eq!(after_moves(&at(&["t", "old", "x", "y"]), &moves), Some(at(&["t", "new", "x", "y"])));
        assert_eq!(after_moves(&at(&["t", "older"]), &moves), None);
        assert_eq!(after_moves(&at(&["t"]), &moves), None);
    }
}
