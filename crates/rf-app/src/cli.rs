//! The documented command line (`docs/cli.md`): `leaf <path>`, `leaf reveal <file>`, `leaf --new-tab <path>`, `leaf download <address> [folder]`.
//! The arguments are brought into the shape the start-up code reads (Explorer's `/select,<file>` for `reveal`, absolute paths,
//! no `--new-tab`), because the window that takes the request over may run in another folder.

use std::path::Path;

/// The marker a hand-over message carries when the folder must open as a tab of the running window, whatever the setting
/// "open folders from other programs in a new window" says.
pub const NEW_TAB_PREFIX: &str = "\u{1}new-tab:";

/// The argument itself (the jump list's "New tab" task passes it).
pub const NEW_TAB_ARG: &str = "--new-tab";

/// The path a `file:` address names (`file:///a%20b` or `file://localhost/a`: what `gio open` and GTK programs pass to a desktop
/// entry with `%U`). `None` for anything else: another scheme, another host, or bytes that are no name leaf can be given.
fn from_file_uri(a: &str) -> Option<String> {
    let a = a.trim();
    if !a.get(..7)?.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &a[7..];
    let (host, path) = rest.split_at(rest.find('/')?);
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = path.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    if out.contains(&0) {
        return None;
    }
    String::from_utf8(out).ok()
}

/// The command line after normalising: the arguments (the program's name first, as `std::env::args` gives them) and whether
/// `--new-tab` was asked for.
pub struct Cli {
    pub args: Vec<String>,
    pub new_tab: bool,
    /// `leaf download <address> [folder]`: the address and the folder (absolute) when one was named. The arguments are then just
    /// the program's name.
    pub download: Option<(String, Option<String>)>,
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Cli {
    // (the program's name stays; `file:` addresses become paths before anything reads an argument, so a hand-over carries paths too.
    // Windows programs pass paths, and Explorer reads what they pass as addresses)
    let mut it = args.into_iter().enumerate().map(|(i, a)| if i > 0 && cfg!(unix) { from_file_uri(&a).unwrap_or(a) } else { a });
    let mut out: Vec<String> = it.next().into_iter().collect();
    // `leaf download <address> [folder]` (only with a web address after it: a folder that is called "download" still opens)
    // (PowerShell and cmd pass `~` on as typed, as does a quoted argument elsewhere)
    let rest: Vec<String> = it.map(home).collect();
    if let [verb, url, more @ ..] = rest.as_slice()
        && verb.eq_ignore_ascii_case("download")
        && (leaf_download::is_http_url(url.trim()) || url.trim().to_ascii_lowercase().ends_with(".nzb"))
    {
        // (an NZB file: its absolute path stands in for the address)
        let url = if leaf_download::is_http_url(url.trim()) { url.trim().to_string() } else { absolute(url) };
        let folder = more.iter().find(|a| !a.starts_with('-')).map(|a| absolute(a));
        return Cli { args: out, new_tab: false, download: Some((url, folder)) };
    }
    let it = rest.into_iter();
    let mut new_tab = false;
    let mut reveal_next = false;
    let mut first_positional = true;
    for a in it {
        if a == NEW_TAB_ARG {
            new_tab = true;
            continue;
        }
        if reveal_next {
            reveal_next = false;
            out.push(format!("/select,{}", absolute(&a)));
            continue;
        }
        if first_positional && a.eq_ignore_ascii_case("reveal") && !Path::new(&a).exists() {
            first_positional = false;
            reveal_next = true;
            continue;
        }
        if !a.starts_with('-') {
            first_positional = false;
        }
        out.push(if is_plain_relative(&a) { absolute(&a) } else { a });
    }
    Cli { args: out, new_tab, download: None }
}

/// An argument that starts with `~`, with the home folder in place; any other as it came.
fn home(a: String) -> String {
    let t = a.trim().trim_matches('"');
    if rf_core::tilde::is_home(t) { rf_core::tilde::expand(t).into_owned() } else { a }
}

/// A relative file name that is there (not a switch, a shell name or a URL).
fn is_plain_relative(a: &str) -> bool {
    let t = a.trim().trim_matches('"');
    !t.is_empty() && !t.starts_with(['-', '/', '\\']) && !t.contains("://") && !t.starts_with("::") && !t.to_ascii_lowercase().starts_with("shell:") && Path::new(t).is_relative() && Path::new(t).exists()
}

fn absolute(a: &str) -> String {
    let t = a.trim().trim_matches('"');
    match std::path::absolute(t) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => t.to_string(),
    }
}

#[cfg(test)]
mod uri_tests {
    use super::*;

    #[test]
    fn a_file_address_is_read_as_its_path() {
        assert_eq!(from_file_uri("file:///srv/My%20Photos/%C3%BC").as_deref(), Some("/srv/My Photos/\u{fc}"));
        assert_eq!(from_file_uri("file://localhost/srv/a").as_deref(), Some("/srv/a"));
        assert_eq!(from_file_uri("FILE:///100%/x%2").as_deref(), Some("/100%/x%2"));
        for other in ["file://nas/share", "sftp://host/a", "/srv/a%20b", "file:", "file://", "file:///a%00b", "file:///%FF"] {
            assert_eq!(from_file_uri(other), None, "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn every_file_address_on_the_command_line_becomes_a_path() {
        let args = ["leaf", "--new-tab", "file:///srv/a%20b", "file://localhost/srv/c"].map(String::from);
        let cli = parse(args);
        assert_eq!(cli.args, ["leaf", "/srv/a b", "/srv/c"]);
        assert!(cli.new_tab);
    }
}
