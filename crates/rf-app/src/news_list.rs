//! What this release says, for the card after an update (`news_popup`) and for Settings -> What's new. The next release changes
//! only this file. A line is for a normal person: at most 9 words, what works now. In each list the most important lines come first:
//! the card shows the first three.

/// The release the lists below are about.
pub(crate) const VERSION: &str = "0.11.1";

/// The system a line concerns.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum On {
    Both,
    Win,
    Linux,
}

pub(crate) type Line = (On, &'static str);

pub(crate) struct Area {
    pub name: &'static str,
    /// Two to four words for the card.
    pub summary: &'static str,
    pub lines: &'static [Line],
}

/// The lines of `list` that concern this system.
pub(crate) fn here(list: &'static [Line]) -> impl Iterator<Item = &'static str> {
    list.iter().filter(|(on, _)| *on == On::Both || *on == if cfg!(windows) { On::Win } else { On::Linux }).map(|l| l.1)
}

use On::{Both as B, Linux as L, Win as W};

pub(crate) const FIXED: &[Area] = &[
    Area {
        name: "Servers",
        summary: "address bar on servers",
        lines: &[(B, "The address bar shows a server folder's path")],
    },
    Area {
        name: "Memory",
        summary: "much less memory used",
        lines: &[
            (L, "leaf needs far less memory with many files"),
            (L, "The file name index is kept compressed"),
        ],
    },
];

pub(crate) const IMPROVED: &[Line] = &[
    (B, "Measure all sizes every folder on a server"),
    (B, "Folder pictures can stay in Places only"),
];

pub(crate) const NEW: &[Line] = &[
    (B, "Edit the right-click menu in Settings"),
    (B, "Right-click a menu entry to remove it"),
    (W, "Other programs' menu entries can go too"),
];

pub(crate) const REMOVED: &[Line] = &[];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_is_short_said_once_and_no_group_is_empty() {
        let mut groups: Vec<(&str, &[Line])> = FIXED.iter().map(|a| (a.name, a.lines)).collect();
        groups.extend([("Improved", IMPROVED), ("New", NEW), ("Removed", REMOVED)].into_iter().filter(|(_, l)| !l.is_empty()));
        let mut seen = std::collections::HashSet::new();
        for (name, lines) in groups {
            assert!(!lines.is_empty(), "{name}");
            for (_, l) in lines {
                assert!(l.split_whitespace().count() <= 9, "too long: {l}");
                assert!(seen.insert(*l), "twice: {l}");
            }
        }
        for a in FIXED {
            assert!((2..=4).contains(&a.summary.split_whitespace().count()), "{}", a.name);
        }
    }
}
