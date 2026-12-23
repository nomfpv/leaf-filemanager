//! `~` in a path the user typed: the home folder of this PC, on Windows and Linux alike. Only at the start and only before a
//! separator or the end (`~x`, `a~b`, `x~1` and `~$doc.docx` are names); `~user` is not supported. Server addresses have their own
//! `sftp://host/~` and are not touched, as they do not start with it.

use std::borrow::Cow;
use std::path::Path;

/// `~`, `~/x` and (with `windows`) `~\x` with `home` in place; any other text as it is, as is all of it when there is no home.
pub fn expand_in<'a>(text: &'a str, home: Option<&Path>, windows: bool) -> Cow<'a, str> {
    let sep = |c: char| c == '/' || (windows && c == '\\');
    let Some(rest) = text.strip_prefix('~').filter(|r| r.is_empty() || r.starts_with(sep)) else { return Cow::Borrowed(text) };
    let Some(home) = home.map(Path::to_string_lossy).filter(|h| !h.is_empty()) else { return Cow::Borrowed(text) };
    if rest.is_empty() {
        return Cow::Owned(home.into_owned());
    }
    // (a home of `/` or `C:\` trims to what the rest's separator completes)
    let base = home.trim_end_matches(sep);
    Cow::Owned(if windows { format!("{base}{}", rest.replace('/', "\\")) } else { format!("{base}{rest}") })
}

/// [`expand_in`] for this user on this system.
pub fn expand(text: &str) -> Cow<'_, str> {
    if !text.starts_with('~') {
        return Cow::Borrowed(text);
    }
    expand_in(text, std::env::home_dir().as_deref(), cfg!(windows))
}

/// Whether `text` starts with a `~` that stands for the home folder.
pub fn is_home(text: &str) -> bool {
    matches!(expand_in(text, Some(Path::new("h")), cfg!(windows)), Cow::Owned(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_stands_for_the_home_folder_only_alone_or_before_a_separator() {
        let win = |t: &str| expand_in(t, Some(Path::new(r"C:\Users\u")), true).into_owned();
        assert_eq!(win("~"), r"C:\Users\u");
        assert_eq!(win(r"~\a\b"), r"C:\Users\u\a\b");
        assert_eq!(win("~/a/b"), r"C:\Users\u\a\b");
        assert_eq!(win("~/"), "C:\\Users\\u\\");
        assert_eq!(expand_in(r"~\a", Some(Path::new("C:\\")), true), r"C:\a");
        let unix = |t: &str| expand_in(t, Some(Path::new("/home/u")), false).into_owned();
        assert_eq!(unix("~"), "/home/u");
        assert_eq!(unix("~/a"), "/home/u/a");
        assert_eq!(expand_in("~/a", Some(Path::new("/")), false), "/a");
        // (a backslash is part of a name there)
        assert_eq!(unix(r"~\a"), r"~\a");
        for name in ["~x", "~x/a", "a~b", "x~1", "~$doc.docx", r"C:\~", "/a/~/b", "sftp://host/~/a", ""] {
            assert_eq!(win(name), name);
            assert_eq!(unix(name), name);
        }
        assert_eq!(expand_in("~/a", None, false), "~/a");
        assert!(is_home("~") && is_home("~/x") && !is_home("~x"));
    }
}
