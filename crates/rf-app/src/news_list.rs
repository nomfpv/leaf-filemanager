//! What this release says, for the card after an update (`news_popup`) and for Settings -> What's new. The next release changes
//! only this file. A line is for a normal person: at most 9 words, what works now. In each list the most important lines come first:
//! the card shows the first three.

/// The release the lists below are about.
pub(crate) const VERSION: &str = "0.11.2";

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

pub(crate) const FIXED: &[Area] = &[];

pub(crate) const IMPROVED: &[Line] = &[
    (B, "Choose whether dragging moves or copies"),
    (B, "Set it per drive and for the network"),
];

pub(crate) const NEW: &[Line] = &[
    (L, "leaf can be every program's Open and Save window"),
    (L, "Open and save on your servers from any program"),
    (L, "The desktop's own title bar can be used"),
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
