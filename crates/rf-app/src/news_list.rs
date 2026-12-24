//! What this release says, for the card after an update (`news_popup`) and for Settings -> What's new. The next release changes
//! only this file. A line is for a normal person: at most 9 words, what works now. In each list the most important lines come first:
//! the card shows the first three.

/// The release the lists below are about.
pub(crate) const VERSION: &str = "0.11.0";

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
        name: "Files",
        summary: "rename, undo, move, resume",
        lines: &[
            (B, "Renaming in Properties never replaces another file"),
            (B, "A move never deletes an original changed meanwhile"),
            (B, "A move that left originals says so"),
            (B, "Undo of a copy keeps files you edited"),
            (B, "Redo of a delete keeps newer files"),
            (B, "Undo of a rename works after editing"),
            (B, "Redo of \"Keep both\" works across drives"),
            (B, "Two quick undos no longer mix up history"),
            (B, "A cut-off copy can be resumed later"),
            (B, "Flatten folder never replaces a new file"),
            (B, "Unreadable saved lists are kept, not overwritten"),
            (B, "Rules no longer move files again after undo"),
            (B, "Dragging from several folders carries all items"),
            (W, "Pause also holds what Windows is doing"),
            (W, "OneDrive files count against the Recycle Bin's size"),
            (L, "Renaming a.txt to A.txt never replaces a file"),
            (L, "Folders with hard links move across drives whole"),
        ],
    },
    Area {
        name: "Selection and view",
        summary: "keyboard, tabs, columns",
        lines: &[
            (B, "Arrow keys go on from a dragged box"),
            (B, "Tabs follow a renamed or moved folder"),
            (B, "Moving a split tab takes both panes"),
            (B, "F5 on searches and tags keeps your place"),
            (B, "Columns view follows the sorting"),
            (B, "New items hidden by the filter now show"),
            (B, "A taken name keeps what you typed"),
            (B, "Tag and library pages remember their sorting"),
            (B, "A default view keeps its item size"),
        ],
    },
    Area {
        name: "Menus and dialogs",
        summary: "right-click, dialogs, palette",
        lines: &[
            (W, "Right-click rows stay where they are"),
            (B, "Dialogs that never appeared now do"),
            (B, "Paste works when text or pictures are copied"),
            (B, "Escape leaves the address bar"),
            (B, "A dialog no longer closes another window's"),
            (B, "Cut-off buttons on several pages are whole"),
            (B, "The palette finds commands by search words"),
            (L, "The right-click menu opens at the pointer"),
        ],
    },
    Area {
        name: "Search and archives",
        summary: "results, extracting, tar",
        lines: &[
            (B, "The search box shows what is really applied"),
            (B, "Search checks the disk while indexing"),
            (B, "Search says when results were cut"),
            (B, "Typing filters servers, tags and libraries"),
            (B, "Archive lists follow rename, paste and delete"),
            (B, "RAR and ISO say they are read-only"),
            (L, "Extracted programs stay programs"),
        ],
    },
    Area {
        name: "Preview",
        summary: "pictures, arrow keys, size",
        lines: &[
            (B, "A turned picture shows at once"),
            (B, "Arrow keys step through the right window"),
            (B, "The preview keeps its size"),
            (L, "The Space preview fits the screen"),
        ],
    },
    Area {
        name: "Trash",
        summary: "restore, empty, other drives",
        lines: &[
            (B, "Restore and Empty wait while busy"),
            (B, "Deleting for good forgets the file's tags"),
            (L, "Trash works on NFS, sshfs and NTFS"),
            (L, "Empty Trash reports drives that did not answer"),
            (L, "Trashed folders show their real size"),
        ],
    },
    Area {
        name: "Servers",
        summary: "tabs, names, slow servers",
        lines: &[
            (B, "Dropping server files hits the right folder"),
            (B, "Open server tabs follow every change"),
            (B, "One bad name no longer stops a transfer"),
            (B, "Slow servers can be cancelled"),
            (B, "Cut items are greyed until pasted"),
            (W, "Network paths no longer double the share"),
        ],
    },
    Area {
        name: "Downloads",
        summary: "retry, pause, schedule",
        lines: &[
            (B, "Retry works for cancelled downloads of every kind"),
            (B, "A wrong checksum downloads the file again"),
            (B, "Paused downloads give way to the next"),
            (B, "The schedule also pauses videos and torrents"),
            (B, "Torrents never write into existing files"),
            (B, "Two same-named transfers never share a file"),
            (B, "Failed videos in a list are named"),
            (B, "Shutdown when done also works for videos"),
        ],
    },
    Area {
        name: "Sync and sharing",
        summary: "backups, shared folders, Nearby",
        lines: &[
            (B, "Sync runs with failed files say so"),
            (B, "An edited job never runs its old plan"),
            (B, "Mirror keeps files only one side ignores"),
            (B, "Deletions no longer pause a shared folder"),
            (B, "\"In sync\" shows only when it is true"),
            (B, "Cancel stops a send that is connecting"),
            (B, "A failed pairing says so"),
            (L, "Share works or tells you why"),
        ],
    },
    Area {
        name: "Git",
        summary: "commits, branches, cancel",
        lines: &[
            (B, "Conflict markers are no longer committed"),
            (B, "Discarded changes go to a stash first"),
            (B, "Switching branches keeps ignored files"),
            (B, "Cancel stops pull, push, sync and clone"),
            (B, "Checkpoints hold every tracked file"),
        ],
    },
    Area {
        name: "Privacy",
        summary: "VPN, git, received files",
        lines: &[
            (B, "Video checks never go around the VPN"),
            (B, "Looking at a folder runs no repository programs"),
            (B, "Links in received folders cannot lead out"),
            (B, "PDF clean-up also removes comment authors"),
            (B, "The palette no longer reads the clipboard"),
            (W, "Odd folder names cannot run terminal commands"),
        ],
    },
    Area {
        name: "Freezes",
        summary: "git menus, offline drives",
        lines: &[
            (B, "Git menus no longer freeze the window"),
            (B, "Offline network folders no longer freeze the organizer"),
            (B, "Starting programs never blocks the window"),
            (L, "A dead network mount no longer freezes leaf"),
        ],
    },
];

pub(crate) const IMPROVED: &[Line] = &[
    (B, "The right-click menu is much shorter"),
    (B, "Server folders work much like local ones"),
    (B, "After Delete the next item is selected"),
    (B, "Text size also applies to the file list"),
    (B, "Closing during a copy finishes the copy first"),
    (W, "Win+E in leaf opens a new tab"),
    (B, "Page keys move by what you see"),
    (B, "A click selects one of several items"),
    (B, "Settings search finds pages and hidden settings"),
    (B, "The shortcut list has a search box"),
    (B, "Shared folders ask before many removals"),
    (B, "Big copies finish sooner"),
    (B, "Greyed commands say why"),
    (L, "Names may contain colons and question marks"),
];

pub(crate) const NEW: &[Line] = &[
    (B, "Connect to a server by name or address"),
    (B, "Real icons for folders, files and drives"),
    (B, "A new setup guide with live preview"),
    (L, "Windows shares open without mounting"),
    (B, "Move files between this PC and servers"),
    (B, "Search below a server folder"),
    (B, "Hosts show folders and can be grouped"),
    (B, "Every sidebar section folds with a click"),
    (B, "Downloads list the newest files first"),
    (B, "~ means your home folder everywhere"),
    (B, "Paste text and pictures into archives"),
    (B, "A moved shared folder can be found again"),
    (B, "Many more commands in the command palette"),
    (L, "Eject and mount drives from the sidebar"),
    (L, "Open with can always use one program"),
    (L, "Copy progress on the launcher icon"),
];

pub(crate) const REMOVED: &[Line] = &[
    (B, "Toolbar switches that did nothing"),
    (W, "Double entries in the right-click menu"),
    (B, "Extra windows for history and About"),
    (L, "Settings that could not work on Linux"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_is_short_said_once_and_no_group_is_empty() {
        let mut groups: Vec<(&str, &[Line])> = FIXED.iter().map(|a| (a.name, a.lines)).collect();
        groups.extend([("Improved", IMPROVED), ("New", NEW), ("Removed", REMOVED)]);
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
