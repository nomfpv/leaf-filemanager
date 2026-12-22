//! What this release says, for the card after an update (`news_popup`) and for Settings -> What's new. The next release changes
//! only this file. A line is for a normal person: at most 9 words, what works now. In each list the most important lines come first:
//! the card shows the first three.

/// The release the lists below are about.
pub(crate) const VERSION: &str = "0.10.0";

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
        summary: "undo, replace, resume, trash",
        lines: &[
            (B, "Undo after a cancelled Replace keeps your files"),
            (W, "Resume never overwrites a newer file"),
            (W, "Resume no longer calls an unfinished job done"),
            (W, "A finished job is not offered for resume again"),
            (W, "Cancelled or postponed copies leave no half files"),
            (W, "Names ending in a dot never hit their neighbour"),
            (W, "Pause really holds deletes and archive jobs"),
            (W, "A move keeps the originals if folders fail"),
            (L, "Replace for all no longer silently skips clashes"),
            (B, "A held Enter no longer answers the next question"),
            (B, "Closing a clash question no longer stalls jobs"),
            (W, "\"Keep both\" is no longer lost during a copy"),
            (W, "Two jobs never share one temporary file"),
            (B, "Undoing a failed restore keeps unrelated files"),
            (B, "Undo brings back folders that a move merged"),
            (W, "Undoing a folder merge keeps the older folder"),
            (B, "Undo never reaches past to an older action"),
            (B, "Undo of \"New folder with selection\" is complete"),
            (W, "Delete asks first where no Recycle Bin exists"),
            (B, "A failed delete keeps the folder's sidebar pin"),
            (L, "Moving to another drive keeps tags and permissions"),
            (L, "Downloaded files now move to other drives"),
            (L, "Moves within one drive need no free space"),
            (L, "Trashing an already deleted item no longer stops"),
            (L, "A cancelled move to trash leaves nothing behind"),
            (W, "A failed restore or emptying is now shown"),
            (W, "Files on a cloned disk are copied again"),
            (W, "Cloud folders are merged, not made twice"),
            (W, "Long names in other alphabets copy to shares"),
            (W, "Copying warns when the drive is too full"),
            (B, "Duplicate puts the copy beside its original"),
            (B, "Pasting a cut twice no longer fails"),
            (B, "Copy to other pane works or says why"),
        ],
    },
    Area {
        name: "Keyboard and selection",
        summary: "Enter, drag, rename",
        lines: &[
            (B, "Enter opens what is selected, also after sorting"),
            (B, "Enter opens everything you selected"),
            (B, "Dragging takes exactly the selected files"),
            (L, "Dragging thousands of files takes all of them"),
            (B, "Hidden files no longer stay selected unseen"),
            (B, "Selecting during a reload no longer crashes leaf"),
            (W, "Ctrl+D while renaming no longer trashes the file"),
            (B, "Clicking away while renaming keeps the new name"),
            (B, "Rename boxes no longer open in other folders"),
            (B, "F2 does what the right-click menu offers"),
            (B, "The menu key opens beside the selected item"),
            (B, "The keyboard works on the Trash page"),
            (B, "Escape closes bulk rename"),
            (B, "A new selection stays put after pasting"),
        ],
    },
    Area {
        name: "Windows and tabs",
        summary: "split view, refresh",
        lines: &[
            (B, "Keys act in the pane you clicked"),
            (B, "Closing split view keeps the pane in use"),
            (B, "Each pane shows its own search text"),
            (B, "Back and Forward clear the filter"),
            (B, "Refresh keeps your selection and scroll position"),
            (B, "Search results follow delete, rename and paste"),
            (B, "A busy folder no longer looks empty"),
            (B, "Changes made while loading are no longer missed"),
            (B, "Column view drops deleted files at once"),
            (B, "The Trash page stays up to date"),
            (L, "The path bar can reach the top folder"),
        ],
    },
    Area {
        name: "Home and sidebar",
        summary: "tree, pins, hosts",
        lines: &[
            (B, "Delete and F2 work in the folder tree"),
            (B, "Pinned folders offer Unpin instead of Pin"),
            (B, "Reachable hosts no longer show as offline"),
            (L, "A Home tooltip no longer mentions Windows"),
        ],
    },
    Area {
        name: "Servers",
        summary: "permissions, edit, delete",
        lines: &[
            (B, "Hidden server files are no longer overwritten"),
            (B, "Uploads work on servers that hide files"),
            (B, "Replaced server files keep their permissions"),
            (B, "Folders with unusual names delete completely"),
            (B, "Editing never loses a change you saved"),
            (B, "Replace never writes a file over itself"),
            (B, "Saved passwords are no longer deleted by mistake"),
            (B, "Logins with a second step work"),
            (B, "Uploads work where setting file times is refused"),
            (B, "Changes work again after a long pause"),
            (B, "Items left out of a copy are listed"),
            (B, "Failed deletes are no longer reported as done"),
            (B, "Links on servers open or say why not"),
            (B, "Dropping onto a folder lands inside it"),
            (B, "Changing only upper or lower case works"),
            (B, "Following a growing file logs in once"),
            (B, "Web folders no longer show as empty"),
            (B, "Toolbar buttons work in server folders"),
            (B, "Search says where it cannot look deeper"),
            (W, "Downloads keep names that differ only in case"),
            (L, "Unreadable file names give a clear message"),
            (L, "Web folders found on the network now open"),
        ],
    },
    Area {
        name: "Archives",
        summary: "editing, extracting, privacy",
        lines: &[
            (B, "Two edits at once no longer damage archives"),
            (B, "Editing an archive no longer silently drops data"),
            (B, "Extracting says when something was left out"),
            (B, "Smart extract no longer fills an existing folder"),
            (B, "App packages run again on double click"),
            (B, "Names differing only in case all show"),
            (B, "Renaming works with very long paths inside"),
            (B, "Splitting no longer fails beside old parts"),
            (W, "A failed drag out of an archive explains"),
            (L, "One bad name no longer blocks extracting"),
            (L, "Files opened from private archives stay private"),
        ],
    },
    Area {
        name: "Preview",
        summary: "Space viewer, pictures",
        lines: &[
            (B, "One broken file no longer closes leaf"),
            (B, "Previewing a document never reaches other files"),
            (B, "Rotating keeps picture details and colours"),
            (L, "Rotating keeps all pages and animation frames"),
            (B, "Pictures in Markdown documents now show"),
            (B, "Space works on the first press"),
            (B, "Arrow keys in archives show the right file"),
            (B, "Opening from a slow drive no longer freezes"),
            (B, "Arrowing no longer downloads online-only files"),
            (B, "Long animations no longer use up all memory"),
            (B, "Selecting a huge compressed file stays quick"),
            (B, "A failed \"Save as PNG\" says so"),
            (W, "Huge pictures no longer fill the memory"),
            (W, "Sound stops when the preview closes"),
            (L, "Videos and songs show an info card"),
            (L, "Downloads in the preview show their name"),
        ],
    },
    Area {
        name: "Settings and menus",
        summary: "saving, shortcuts, menus",
        lines: &[
            (B, "A broken settings file is kept, not replaced"),
            (B, "leaf says when settings cannot be saved"),
            (B, "Shortcut recording stops when you leave"),
            (B, "Single letters cannot become global shortcuts"),
            (B, "Failed exports and system switches are reported"),
            (B, "\"Use open tabs\" records the right folders"),
            (B, "Sort and group defaults reach open folders"),
            (B, "The theme button keeps your system choice"),
            (B, "Broken themes are reported"),
            (B, "Switching developer tools off keeps terminal settings"),
            (B, "Modules you turned off leave no buttons"),
            (B, "The appearance button opens Appearance"),
            (B, "The light image choice is labelled correctly"),
            (B, "Menus show only shortcuts that match"),
            (B, "Copy path never empties the clipboard"),
            (B, "Right-click in column view fits the item"),
            (B, "New archives and shortcuts get selected"),
            (B, "The Cut button is called Cut"),
            (W, "Adding an excluded folder no longer closes leaf"),
            (L, "Adding an excluded folder no longer freezes leaf"),
            (L, "The log folder opens"),
            (L, "Quick commands understand your home folder"),
            (L, "The current git worktree is recognised"),
            (L, "Speed test shows real numbers"),
            (L, "The example organizer rule works"),
            (L, "Properties of the top folder are right"),
        ],
    },
    Area {
        name: "Speed",
        summary: "big folders, less idle",
        lines: &[
            (B, "Big folders no longer freeze on sort or filter"),
            (B, "Large selections no longer make the list stutter"),
            (B, "Slow network drives no longer freeze menus"),
            (B, "A running copy redraws less"),
            (B, "Typing to find is smooth in huge folders"),
            (B, "Commands on many files start sooner"),
            (B, "Starting does less work for unused features"),
            (B, "An idle leaf wakes far less often"),
            (B, "Hiding ignored files no longer stutters"),
            (B, "Looking for agents no longer keeps the processor busy"),
            (B, "Moving through files no longer piles up previews"),
            (W, "Dropping files from archive programs starts at once"),
            (W, "Busy folders ask the sync programs less"),
        ],
    },
];

pub(crate) const IMPROVED: &[Line] = &[
    (B, "All windows come back after a restart"),
    (B, "Several clash questions now wait in line"),
    (B, "Changed shortcuts work without a restart"),
    (L, "Moving to trash can be paused and cancelled"),
    (B, "Undo covers extracting, compressing and server renames"),
    (B, "Clash questions show which job is asking"),
    (B, "Dragging within a server moves, Ctrl copies"),
    (B, "Resetting Home asks first"),
    (B, "An edited settings file applies at once"),
    (B, "Opening a server file says it is read-only"),
    (B, "Files opened from archives are read-only"),
    (B, "Cut in archives says the originals stay"),
];

pub(crate) const NEW: &[Line] = &[
    (B, "Shift+Home, End and Page keys select"),
    (B, "Right-click menus on Home tiles"),
    (L, "SVG pictures open in the Space viewer"),
    (B, "Ctrl+drag in the same folder makes copies"),
    (B, "Server folders offer Properties and New document"),
];

pub(crate) const REMOVED: &[Line] = &[
    (W, "Disc mounting switch that never found discs"),
    (L, "Windows-only commands"),
    (L, "Glass look that could never start"),
    (L, "\"Always on top\", which did nothing"),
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
