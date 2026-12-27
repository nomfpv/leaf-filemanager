//! The steps of the setup guide: every setting of the program in exactly one of them (the tests below hold it to that).
//!
//! A setting is named by the title of its card on a Settings page; `settings_view::pick` takes the card itself. Within a chapter the
//! steps go from what is seen most to what is seen least.

use super::plan::{Chapter, Item, Scene, Spot, Step};
use crate::modules::Module;
use crate::settings_view::Page;

/// A setting of `Settings`.
const fn item(page: Page, title: &'static str, keys: &'static [&'static str], spot: Spot, shows: &'static str) -> Item {
    Item { title, page, keys, look_keys: &[], system: false, spot, shows }
}

/// A setting that changes something outside leaf's own settings.
const fn system(page: Page, title: &'static str, keys: &'static [&'static str], spot: Spot, shows: &'static str) -> Item {
    Item { title, page, keys, look_keys: &[], system: true, spot, shows }
}

/// A setting of the Preview program (`LookSettings`).
const fn viewer(title: &'static str, look_keys: &'static [&'static str], spot: Spot, shows: &'static str) -> Item {
    Item { title, page: Page::Look, keys: &[], look_keys, system: false, spot, shows }
}

pub static STEPS: &[Step] = &[
    // ---------------------------------------------------------------- Look
    Step {
        id: "theme",
        chapter: Chapter::Look,
        title: "Theme",
        lead: "The three looks of leaf, in light, dark or black.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Theme", &["theme_name"], Spot::Whole, "The whole window changes its surfaces, lines and row height."),
            item(Page::Appearance, "Mode", &["theme"], Spot::Whole, "Light, dark, or pure black for OLED screens."),
        ],
    },
    Step {
        id: "accent",
        chapter: Chapter::Look,
        title: "Accent and material",
        lead: "The colour that marks where you are, and what the window is made of.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Accent color", &["accent", "accent_color"], Spot::Whole, "The selected row, the active tab and the switches take the new colour."),
            item(Page::Appearance, "Background material", &["backdrop"], Spot::Whole, "Watch how much of what lies behind the window comes through."),
            item(Page::Appearance, "HyperGlass settings", &["hg_frost", "hg_tint", "hg_refraction", "hg_saturation", "hg_surface", "hg_freeze_behind"], Spot::Whole, "With HyperGlass chosen, the blur, tint and edges of the glass follow the sliders."),
            item(Page::Appearance, "Visibility", &["visibility"], Spot::List, "Text, dividing lines and the selection get stronger or calmer."),
        ],
    },
    Step {
        id: "icons",
        chapter: Chapter::Look,
        title: "Icons",
        lead: "What stands in front of every name.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Icons", &["real_icons", "system_icons", "icon_pack"], Spot::Icons, "The pictures before the names change for folders and files."),
            item(Page::Appearance, "Folder pictures only in Places", &["plain_folders"], Spot::Icons, "Folders in the list all look the same; the sidebar keeps its pictures."),
            item(Page::Files, "Show thumbnails", &["show_thumbnails"], Spot::Icons, "The photo files show their picture or a plain file icon."),
            item(Page::Files, "Show other programs' icon overlays", &["show_overlays"], Spot::Icons, "A small sync mark appears in the corner of some icons."),
        ],
    },
    Step {
        id: "text",
        chapter: Chapter::Look,
        title: "Text",
        lead: "The typeface and size of everything you read.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Text size", &["text_percent"], Spot::List, "Names and columns grow or shrink, and more or fewer rows fit."),
            item(Page::Appearance, "Font", &["font"], Spot::Whole, "Every label in the window is set in the chosen font."),
        ],
    },
    Step {
        id: "background",
        chapter: Chapter::Look,
        title: "Background",
        lead: "A tint or a picture behind the files.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Background color", &["tint"], Spot::Whole, "A soft wash of the chosen colour lies over the window."),
            item(Page::Appearance, "Background image", &["background_image", "background_opacity"], Spot::List, "The picture shows faintly behind the file list."),
        ],
    },
    Step {
        id: "motion",
        chapter: Chapter::Look,
        title: "Motion",
        lead: "How things move when they open, close and scroll.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Animations", &["animations"], Spot::Tabs, "Open and close a tab to see it slide or appear at once."),
            item(Page::General, "Smooth scrolling", &["smooth_scroll"], Spot::List, "Scroll the list: it glides or jumps row by row."),
        ],
    },
    // ---------------------------------------------------------------- Window
    Step {
        id: "toolbar",
        chapter: Chapter::Window,
        title: "Toolbar",
        lead: "The row of buttons above the files.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Show toolbar", &["show_toolbar"], Spot::Toolbar, "The whole button row appears or leaves more room for files."),
            item(Page::Appearance, "Toolbar buttons", &["toolbar_hidden", "toolbar_extra", "toolbar_commands"], Spot::Toolbar, "Each switch adds or removes its button in the row."),
        ],
    },
    Step {
        id: "layout",
        chapter: Chapter::Window,
        title: "Layout",
        lead: "How a folder is laid out when you open it.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Layout, "Default layout", &["default_view"], Spot::List, "The folder turns into rows, tiles or side by side columns."),
            item(Page::Layout, "Use the same layout and sorting in all folders", &["sync_layout"], Spot::List, "Change the view in one folder and open another to see whether it follows."),
        ],
    },
    Step {
        id: "columns",
        chapter: Chapter::Window,
        title: "Columns and formats",
        lead: "What the list says about each file, and how it writes it.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Layout, "Columns", &["columns"], Spot::Columns, "Columns appear and disappear beside the names."),
            item(Page::General, "Date format", &["date_format"], Spot::Dates, "The date column rewrites itself, from \"Today, 10:05\" to a full date."),
            item(Page::Files, "Size format", &["decimal_sizes"], Spot::Sizes, "The Size column counts in steps of 1024 or of 1000."),
        ],
    },
    Step {
        id: "sorting",
        chapter: Chapter::Window,
        title: "Sorting and grouping",
        lead: "The order your files come in.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Layout, "Sort", &["default_sort"], Spot::List, "The rows change places to follow the chosen column."),
            item(Page::Layout, "Descending order", &["default_sort_desc"], Spot::List, "The list turns upside down."),
            item(Page::Layout, "Folders first", &["folders_first"], Spot::List, "Folders gather at the top or mix with the files."),
            item(Page::Layout, "Newest first in Downloads", &["downloads_newest"], Spot::List, "Your Downloads folder always starts with the newest file."),
            item(Page::Layout, "Group by", &["default_group"], Spot::List, "Headings split the list into blocks."),
        ],
    },
    Step {
        id: "bars",
        chapter: Chapter::Window,
        title: "Status bar and scrollbar",
        lead: "The thin parts at the edges of the window.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Show status bar", &["show_statusbar"], Spot::StatusBar, "The line with the item count at the bottom appears or goes."),
            item(Page::Appearance, "Show scrollbar", &["show_scrollbar"], Spot::Scrollbar, "A scrollbar stands at the right edge of the list."),
            item(Page::Advanced, "Selection details", &["selection_details"], Spot::StatusBar, "Select files and the bottom line adds their lines, play time or pixels."),
        ],
    },
    Step {
        id: "tabs",
        chapter: Chapter::Window,
        title: "Tabs",
        lead: "What your tabs look like.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Tabs as wide as their names", &["tabs_fit_names"], Spot::Tabs, "Short names give narrow tabs instead of equal ones."),
            item(Page::Appearance, "Terminal button on tabs", &["tab_terminal_button"], Spot::Tabs, "A small terminal button appears on the folder's tab."),
            item(Page::Files, "Show the full path on tabs", &["tab_full_path"], Spot::Tabs, "The tab names the whole path instead of the folder."),
        ],
    },
    Step {
        id: "address",
        chapter: Chapter::Window,
        title: "Address bar and title",
        lead: "How leaf says where you are, and what you can type there.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Files, "Show the full path in the address bar", &["address_full_path"], Spot::AddressBar, "Clickable folder parts turn into one line of text."),
            item(Page::Files, "Show the full path in the window title", &["title_full_path"], Spot::TitleBar, "The title of the window grows from a name to a path."),
            item(Page::Appearance, "Title bar of the desktop", &["system_titlebar"], Spot::TitleBar, "Your desktop's own bar and buttons sit above the tabs."),
            item(Page::Files, "Run commands from the address bar", &["address_commands"], Spot::AddressBar, "Type a program name into the address bar to start it here."),
            item(Page::Files, "Aliases", &["folder_aliases"], Spot::AddressBar, "A short @name in the address bar stands for a folder."),
        ],
    },
    Step {
        id: "dual-pane",
        chapter: Chapter::Window,
        title: "Two panes",
        lead: "Two folders in one tab.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::General, "Open new tabs in dual pane", &["dual_pane_new_tabs"], Spot::List, "A new tab starts split into two lists."),
            item(Page::General, "Dual pane orientation", &["dual_pane_vertical"], Spot::List, "The two lists stand side by side or one above the other."),
        ],
    },
    // ---------------------------------------------------------------- Files
    Step {
        id: "names",
        chapter: Chapter::Files,
        title: "What is listed",
        lead: "Which files you see and how their names are written.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Files, "Show file extensions", &["show_extensions"], Spot::Names, "Endings such as .md and .jpg appear after the names."),
            item(Page::Files, "Hidden items", &["show_hidden", "show_system_files", "show_dot_files"], Spot::List, "Faint rows for hidden files join the list."),
        ],
    },
    Step {
        id: "folder-sizes",
        chapter: Chapter::Files,
        title: "Folder sizes and fresh files",
        lead: "What takes space and what has just changed.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Files, "Calculate folder sizes", &["calculate_folder_sizes"], Spot::Sizes, "Folders get a number in the Size column."),
            item(Page::Files, "Show size on disk for folders", &["folder_size_on_disk"], Spot::Sizes, "Folder numbers round up to the space they really occupy."),
            item(Page::Files, "Tint fresh changes", &["fresh_tint"], Spot::List, "Rows changed in the last minutes carry a faint tint."),
        ],
    },
    Step {
        id: "archives",
        chapter: Chapter::Files,
        title: "Archives",
        lead: "Opening, packing and unpacking.",
        module: None,
        essential: false,
        scene: Scene::ContextMenu,
        items: &[
            item(Page::Files, "Open archives like folders", &["browse_archives"], Spot::List, "A double click on a ZIP walks into it instead of starting another program."),
            item(Page::Files, "Where archives open", &["archives_open_in"], Spot::Tabs, "The archive takes this tab, a new tab or a new window."),
            item(Page::Files, "Clicking Compress", &["quick_compress"], Spot::Whole, "The Compress entry of the menu names what one click makes."),
            item(Page::Files, "Open the folder after extracting", &["open_after_extract"], Spot::Tabs, "A new tab with the unpacked folder follows an extraction."),
        ],
    },
    Step {
        id: "file-types",
        chapter: Chapter::Files,
        title: "Programs by file type",
        lead: "Your own choice of what opens what, used by leaf only.",
        module: None,
        essential: false,
        scene: Scene::ContextMenu,
        items: &[item(Page::FileTypes, "Programs by file type", &["open_rules"], Spot::Whole, "\"Open with\" lists your programs first for the types you name.")],
    },
    Step {
        id: "tags",
        chapter: Chapter::Files,
        title: "Tags",
        lead: "Coloured labels that group files wherever they are.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[item(Page::Tags, "Tags", &[], Spot::Names, "Coloured dots follow the names of tagged files, and the sidebar lists the tags.")],
    },
    // ---------------------------------------------------------------- Clicks and keys
    Step {
        id: "clicks",
        chapter: Chapter::Behavior,
        title: "Clicks",
        lead: "What the mouse does in the list.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Files, "Open items with a single click", &["single_click"], Spot::List, "Click a folder once: it opens, or it is only selected."),
            item(Page::Files, "Open folders in a new tab", &["open_folders_in_new_tab"], Spot::Tabs, "Opening a folder adds a tab instead of changing this one."),
            item(Page::Files, "Select on hover", &["select_on_hover"], Spot::List, "Rest the pointer on a row and it becomes selected."),
        ],
    },
    Step {
        id: "delete",
        chapter: Chapter::Behavior,
        title: "Deleting and renaming",
        lead: "When leaf asks before it does something.",
        module: None,
        essential: true,
        scene: Scene::DeleteDialog,
        items: &[
            item(Page::Files, "Confirm before deleting", &["confirm_delete"], Spot::Whole, "The question appears before a delete, or the file just goes."),
            item(Page::Files, "Warn when the extension changes", &["warn_extension_change"], Spot::Names, "Renaming .jpg to something else raises a warning first."),
        ],
    },
    Step {
        id: "selecting",
        chapter: Chapter::Behavior,
        title: "Selecting and moving around",
        lead: "Small habits of the keyboard and the mouse.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Files, "Show checkboxes when selecting", &["show_checkboxes"], Spot::Names, "Select a file and boxes appear beside the rows."),
            item(Page::Files, "Typing filters this folder", &["type_to_filter"], Spot::List, "Type a few letters: the list narrows, or the selection jumps."),
            item(Page::Files, "Double-click empty space to go up a folder", &["double_click_up"], Spot::List, "A double click below the rows leads to the parent folder."),
            item(Page::Files, "Select the previous folder when going up", &["select_previous_on_up"], Spot::List, "After going up, the folder you came from is selected."),
        ],
    },
    Step {
        id: "opening",
        chapter: Chapter::Behavior,
        title: "Start, tabs and windows",
        lead: "What opens when leaf starts and where new things go.",
        module: None,
        essential: false,
        scene: Scene::Startup,
        items: &[
            item(Page::General, "Startup settings", &["startup", "startup_pages"], Spot::Whole, "The window leaf starts with holds your last tabs, one new tab or your pages."),
            item(Page::General, "A new tab opens", &["new_tab_opens"], Spot::Tabs, "The next tab shows Home or the folder in front."),
            item(Page::General, "Always switch to the newly opened tab", &["focus_new_tab"], Spot::Tabs, "The new tab comes to the front or waits behind."),
            item(Page::General, "Open folders from other programs in a new window", &["launch_in_new_window"], Spot::Whole, "A folder from outside arrives as a tab or as a window."),
            system(Page::Advanced, "Open and Save windows of other programs", &[], Spot::Whole, "Another program asks for a file and leaf's window opens for it."),
            item(Page::General, "Open saved sessions in this window", &["sessions_in_this_window"], Spot::Tabs, "A saved session replaces these tabs or opens beside them."),
        ],
    },
    // ---------------------------------------------------------------- Home and sidebar
    Step {
        id: "sidebar",
        chapter: Chapter::Home,
        title: "Sidebar",
        lead: "The list of places on the left.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Sidebar sections", &["sidebar_hidden", "show_libraries", "sidebar_tree", "sidebar_tree_follow"], Spot::Sidebar, "Sections and the folder tree come and go in the sidebar."),
            item(Page::Files, "Hidden drives", &["hidden_drives"], Spot::Sidebar, "A hidden drive letter leaves the sidebar."),
            item(Page::Files, "Hidden cloud and Linux places", &["hidden_places"], Spot::Sidebar, "A place you bring back returns to the sidebar."),
        ],
    },
    Step {
        id: "home",
        chapter: Chapter::Home,
        title: "Home",
        lead: "The page of widgets a new tab can start on.",
        module: None,
        essential: true,
        scene: Scene::Home,
        items: &[
            item(Page::Appearance, "Home page widgets", &["home_layout"], Spot::Whole, "Widgets appear and disappear on the Home page."),
            item(Page::Numbers, "Count my usage", &["count_usage"], Spot::Whole, "The Your numbers widget keeps counting or stands still."),
            item(Page::Numbers, "Keep a history of transfers", &["record_transfers"], Spot::Whole, "The Transfers widget lists what was copied lately, or nothing."),
        ],
    },
    // ---------------------------------------------------------------- Preview
    Step {
        id: "preview-pane",
        chapter: Chapter::Preview,
        title: "Preview pane",
        lead: "A look into the selected file, beside the list.",
        module: None,
        essential: true,
        scene: Scene::Browser,
        items: &[
            item(Page::Appearance, "Preview pane", &["preview_open"], Spot::PreviewPane, "A pane with the selected file opens beside the list."),
            item(Page::Appearance, "Preview pane position", &["preview_position"], Spot::PreviewPane, "The pane moves from the right side to below the list."),
            item(Page::Appearance, "File details in the preview", &["preview_details"], Spot::PreviewPane, "Type, size and dates stand under the preview."),
        ],
    },
    Step {
        id: "space",
        chapter: Chapter::Preview,
        title: "Preview with Space",
        lead: "Press Space on a file to see it large.",
        module: None,
        essential: false,
        scene: Scene::Viewer,
        items: &[
            item(Page::Look, "Use Preview", &["look_enabled"], Spot::Whole, "Space opens a viewer window over the folder, or does not."),
            item(Page::Look, "Space opens QuickLook", &["space_quicklook"], Spot::Whole, "QuickLook's window takes the place of leaf's viewer."),
            Item { title: "Preview with Space outside leaf too (other file managers, the desktop)", page: Page::Look, keys: &[], look_keys: &["look_system_wide", "look_ignore_quicklook"], system: true, spot: Spot::Whole, shows: "The viewer also opens from the desktop, with its icon in the tray." },
            viewer("Preview icon in the system tray", &["look_tray_icon"], Spot::Corner, "An icon for the viewer sits in the tray."),
        ],
    },
    Step {
        id: "viewer-window",
        chapter: Chapter::Preview,
        title: "The viewer's window",
        lead: "How the Space viewer behaves as a window.",
        module: None,
        essential: false,
        scene: Scene::Viewer,
        items: &[
            viewer("Background", &["look_backdrop"], Spot::Whole, "The viewer's surface turns frosted, blurred or solid."),
            viewer("Image background", &["look_image_theme"], Spot::List, "The area around a picture is dark or light."),
            viewer("Always on top", &["look_topmost"], Spot::Whole, "Other windows cannot cover the viewer."),
            viewer("Show in the taskbar", &["look_show_in_taskbar"], Spot::Corner, "The viewer gets its own button on the taskbar."),
            viewer("Focus the window when it opens", &["look_focus_on_open"], Spot::TitleBar, "The viewer takes the keyboard, or the list keeps it."),
            viewer("Close when another window is activated", &["look_close_on_lost_focus"], Spot::Whole, "Click elsewhere and the viewer is gone."),
        ],
    },
    Step {
        id: "viewer-files",
        chapter: Chapter::Preview,
        title: "What the viewer plays",
        lead: "Which files it takes and how it follows them.",
        module: None,
        essential: false,
        scene: Scene::Viewer,
        items: &[
            viewer("Files to preview", &["look_ext_allow_mode", "look_ext_allowlist", "look_ext_blocklist"], Spot::Whole, "A file type on the list opens in the viewer or is passed over."),
            viewer("Loop videos", &["look_loop"], Spot::Whole, "A video starts again when it ends."),
            viewer("Transition animation", &["look_transition"], Spot::Whole, "The window eases in or appears at once."),
            viewer("Reload button", &["look_show_reload"], Spot::TitleBar, "A reload button joins the title bar."),
            viewer("Reload when the file changes", &["look_auto_reload"], Spot::Whole, "Save the file elsewhere and the viewer updates itself."),
        ],
    },
    Step {
        id: "viewer-text",
        chapter: Chapter::Preview,
        title: "Text in the viewer",
        lead: "How notes and code are shown.",
        module: None,
        essential: false,
        scene: Scene::Viewer,
        items: &[
            viewer("Text font", &["look_text_font"], Spot::List, "The text is set in the chosen font."),
            viewer("Text size", &["look_text_font_size"], Spot::List, "The letters grow or shrink."),
            viewer("Line numbers in text", &["look_text_line_numbers"], Spot::List, "Numbers run down the left edge of the text."),
            viewer("Word wrap in text", &["look_text_wrap"], Spot::List, "Long lines fold, or run out to the right."),
        ],
    },
    // ---------------------------------------------------------------- Search
    Step {
        id: "hypersearch",
        chapter: Chapter::Search,
        title: "HyperSearch",
        lead: "One box for apps, files and the web, from anywhere.",
        module: None,
        essential: false,
        scene: Scene::HyperSearch,
        items: &[
            item(Page::Search, "HyperSearch", &["quick_search"], Spot::Whole, "The search box can be called up over any program."),
            item(Page::Search, "Shortcut", &["quick_search_keys"], Spot::Whole, "The keys that call the box are written on it."),
            item(Page::Search, "Web search", &["web_search"], Spot::List, "The last row offers the chosen search engine."),
            item(Page::Search, "Search Chrome and Edge bookmarks too", &["quick_search_bookmarks"], Spot::List, "Bookmarks show up among the results."),
            item(Page::Search, "Show recent items when empty", &["quick_search_recent"], Spot::List, "The empty box lists recent items, or nothing."),
        ],
    },
    Step {
        id: "search-index",
        chapter: Chapter::Search,
        title: "Search indexes",
        lead: "How fast a search finds names and contents.",
        module: None,
        essential: false,
        scene: Scene::HyperSearch,
        items: &[
            item(Page::Files, "Fast search index", &["name_index"], Spot::List, "Results from deep folders arrive as you type."),
            item(Page::Files, "Folders left out of the index", &["index_excluded"], Spot::List, "Files in a folder you leave out are not offered from the index."),
            item(Page::Files, "Use the system search index", &["search_index"], Spot::List, "Matches inside files join the matches by name."),
        ],
    },
    // ---------------------------------------------------------------- Menus and shortcuts
    Step {
        id: "menu",
        chapter: Chapter::Commands,
        title: "Right-click menu",
        lead: "What the menu offers and how it is arranged.",
        module: None,
        essential: false,
        scene: Scene::ContextMenu,
        items: &[
            item(Page::Menu, "Quick actions in the right-click menu", &[], Spot::Whole, "Cut, copy and paste form a row of icons or ordinary lines."),
            item(Page::Menu, "Right-click menu", &["menu"], Spot::Whole, "Click x to remove an entry, drag it to move it, click one beside it to add it."),
            item(Page::Menu, "Move shell extensions to a submenu", &[], Spot::Whole, "Entries of other programs hide behind one line."),
            item(Page::Advanced, "Show the flatten option", &["show_flatten"], Spot::Whole, "A folder's menu gains the flatten command."),
        ],
    },
    Step {
        id: "shortcuts",
        chapter: Chapter::Commands,
        title: "Shortcuts and the palette",
        lead: "Every command has a key, and the palette finds it by name.",
        module: None,
        essential: false,
        scene: Scene::Palette,
        items: &[
            item(Page::Actions, "Keyboard shortcuts", &["keybindings"], Spot::List, "The keys beside each command in the palette are the ones you set."),
            item(Page::Actions, "Show past folders in the command palette", &["palette_folder_history"], Spot::List, "Type part of a folder you visited and it is listed."),
        ],
    },
    Step {
        id: "your-actions",
        chapter: Chapter::Commands,
        title: "Your actions",
        lead: "Commands of your own for the menu and the palette.",
        module: None,
        essential: false,
        scene: Scene::ContextMenu,
        items: &[item(Page::YourActions, "Your actions", &[], Spot::Whole, "Each action you add becomes a line of the menu.")],
    },
    // ---------------------------------------------------------------- Copies and downloads
    Step {
        id: "copies",
        chapter: Chapter::Transfers,
        title: "Copying",
        lead: "How files are copied and checked.",
        module: None,
        essential: false,
        scene: Scene::Transfer,
        items: &[
            item(Page::Files, "Drag and drop", &["drop_same_drive", "drop_other_drive", "drop_network"], Spot::List, "Files dropped on a folder move there or are copied, by where they come from."),
            item(Page::Advanced, "Fast file operations", &["fast_file_ops"], Spot::Whole, "The copy's speed and progress come from leaf's own engine or from the system's."),
            item(Page::Advanced, "Verify copies", &["copy_verify"], Spot::Whole, "A verifying phase follows the copy."),
            item(Page::Advanced, "Copy speed limit", &["copy_speed_limit"], Spot::Whole, "The speed stops climbing at your limit."),
            item(Page::Advanced, "Leave no download mark when copying into WSL", &["wsl_drop_zone"], Spot::List, "Copies into WSL arrive without an extra Zone.Identifier file."),
        ],
    },
    Step {
        id: "progress",
        chapter: Chapter::Transfers,
        title: "Progress and notices",
        lead: "Where you watch a long job.",
        module: None,
        essential: false,
        scene: Scene::Transfer,
        items: &[
            item(Page::Advanced, "Transfer progress", &["transfer_progress"], Spot::StatusBar, "Progress sits in the status bar, in a floating card or behind the ring."),
            item(Page::Advanced, "Notify when long operations finish", &["notify_long_ops"], Spot::Corner, "A notice pops up when a long job ends behind another window."),
        ],
    },
    Step {
        id: "download-files",
        chapter: Chapter::Transfers,
        title: "Where downloads go",
        lead: "The folder they land in and how they are sorted.",
        module: Some(Module::Downloads),
        essential: false,
        scene: Scene::Downloads,
        items: &[
            item(Page::Advanced, "Download folder", &["download_folder"], Spot::AddressBar, "New downloads name this folder."),
            item(Page::Advanced, "Sort downloads by file type", &["download_sort"], Spot::List, "Each download goes into a subfolder for its kind."),
            item(Page::Advanced, "Categories", &["download_categories"], Spot::List, "The subfolder names follow your categories."),
        ],
    },
    Step {
        id: "download-speed",
        chapter: Chapter::Transfers,
        title: "Speed and queue",
        lead: "How hard and when leaf downloads.",
        module: Some(Module::Downloads),
        essential: false,
        scene: Scene::Downloads,
        items: &[
            item(Page::Advanced, "Connections per download", &["download_segments"], Spot::List, "A file is fetched in this many parts at once."),
            item(Page::Advanced, "Downloads at once", &["download_parallel"], Spot::List, "This many run and the rest wait."),
            item(Page::Advanced, "Download speed limit", &["download_speed_limit"], Spot::List, "The speed of each download stays under the limit."),
            item(Page::Advanced, "Connections to one server", &["download_per_host", "download_servers"], Spot::List, "Downloads from one server share this many connections."),
            item(Page::Advanced, "Run the download queue at set times", &["download_schedule", "download_schedule_start", "download_schedule_stop", "download_schedule_days", "download_when_done"], Spot::Whole, "Outside your hours the queue waits."),
            item(Page::Advanced, "Proxy for downloads", &["download_proxy", "download_proxy_type", "download_proxy_host", "download_proxy_port", "download_proxy_user"], Spot::Whole, "Downloads take the route through your proxy."),
        ],
    },
    Step {
        id: "browser",
        chapter: Chapter::Transfers,
        title: "Downloads from your browser",
        lead: "Let leaf take over what the browser would fetch.",
        module: Some(Module::Downloads),
        essential: false,
        scene: Scene::BrowserCapture,
        items: &[
            item(Page::Advanced, "Capture browser downloads", &["capture_browser"], Spot::Whole, "A download clicked in the browser shows up in leaf."),
            system(Page::Advanced, "Connect browsers", &[], Spot::Whole, "The browsers are linked to leaf so that the extension can reach it."),
            item(Page::Advanced, "Smallest download to capture", &["capture_min_mb"], Spot::List, "Files under this size stay with the browser."),
        ],
    },
    Step {
        id: "video",
        chapter: Chapter::Transfers,
        title: "Videos from websites",
        lead: "Paste the address of a video to download it.",
        module: Some(Module::VideoDl),
        essential: false,
        scene: Scene::Video,
        items: &[item(Page::Advanced, "Videos from websites", &["ytdlp_path", "ytdlp_quality"], Spot::Whole, "The quality you pick is the one the download dialog starts with.")],
    },
    Step {
        id: "usenet",
        chapter: Chapter::Transfers,
        title: "Usenet",
        lead: "NZB files, fetched, repaired and unpacked.",
        module: Some(Module::Usenet),
        essential: false,
        scene: Scene::Usenet,
        items: &[item(Page::Advanced, "Usenet servers", &["usenet_servers", "usenet_vpn_only", "usenet_watch_folder", "usenet_unpack", "usenet_cleanup"], Spot::Whole, "A job runs through download, repair and unpacking.")],
    },
    Step {
        id: "torrent",
        chapter: Chapter::Transfers,
        title: "Torrents",
        lead: "Magnet links and torrent files.",
        module: Some(Module::Torrent),
        essential: false,
        scene: Scene::Torrent,
        items: &[item(Page::Advanced, "Torrents", &["torrent_vpn_only", "torrent_no_upload"], Spot::Whole, "A torrent waits for the VPN or runs without it, with or without upload.")],
    },
    // ---------------------------------------------------------------- Servers and sharing
    Step {
        id: "hosts",
        chapter: Chapter::Network,
        title: "Hosts",
        lead: "Servers that open like folders.",
        module: Some(Module::Servers),
        essential: false,
        scene: Scene::Hosts,
        items: &[item(Page::Hosts, "Add a host", &[], Spot::Sidebar, "A saved server appears in the sidebar and on Home.")],
    },
    Step {
        id: "vpn",
        chapter: Chapter::Network,
        title: "VPN",
        lead: "leaf's own tunnel through Mullvad, for leaf's connections.",
        module: Some(Module::Vpn),
        essential: false,
        scene: Scene::Vpn,
        items: &[
            system(Page::Vpn, "Account", &[], Spot::Whole, "Once signed in, the tunnel can connect."),
            item(Page::Vpn, "Country", &["vpn_country"], Spot::Whole, "The server's place changes to the country."),
            item(Page::Vpn, "City", &["vpn_city"], Spot::Whole, "The server's place narrows to one city."),
            item(Page::Vpn, "Fastest server", &["vpn_fastest"], Spot::Whole, "Connecting measures a few servers and takes the quickest."),
            item(Page::Vpn, "Connect when leaf starts", &["vpn_connect_on_start"], Spot::Whole, "The tunnel is up as soon as the window is."),
        ],
    },
    Step {
        id: "vpn-use",
        chapter: Chapter::Network,
        title: "What uses the VPN",
        lead: "Which connections go through the tunnel.",
        module: Some(Module::Vpn),
        essential: false,
        scene: Scene::Vpn,
        items: &[
            item(Page::Vpn, "Downloads through the VPN", &["vpn_downloads"], Spot::List, "New downloads take the tunnel."),
            item(Page::Vpn, "Kill switch for leaf", &["vpn_kill_switch"], Spot::List, "With the tunnel down, its traffic waits instead of going out directly."),
            item(Page::Vpn, "Let other programs use the VPN", &["vpn_socks"], Spot::List, "A local proxy opens for your browser."),
            item(Page::Vpn, "Port", &["vpn_socks_port"], Spot::List, "The proxy's address ends in this number."),
            item(Page::Vpn, "Ask for a password", &["vpn_socks_password"], Spot::List, "Programs have to sign in to the proxy."),
        ],
    },
    Step {
        id: "vpn-dns",
        chapter: Chapter::Network,
        title: "Blocking by name",
        lead: "Mullvad's lists, applied while the tunnel looks up names.",
        module: Some(Module::Vpn),
        essential: false,
        scene: Scene::Vpn,
        items: &[
            item(Page::Vpn, "Block ads", &["vpn_block_ads"], Spot::List, "Names that serve ads get no answer."),
            item(Page::Vpn, "Block trackers", &["vpn_block_trackers"], Spot::List, "Names that follow you get no answer."),
            item(Page::Vpn, "Block malware", &["vpn_block_malware"], Spot::List, "Known harmful names get no answer."),
            item(Page::Vpn, "Block adult content", &["vpn_block_adult"], Spot::List, "Adult sites get no answer."),
            item(Page::Vpn, "Block gambling", &["vpn_block_gambling"], Spot::List, "Gambling sites get no answer."),
            item(Page::Vpn, "Block social media", &["vpn_block_social"], Spot::List, "Social networks get no answer."),
        ],
    },
    Step {
        id: "nearby",
        chapter: Chapter::Network,
        title: "Nearby",
        lead: "Send files straight to another leaf on your network.",
        module: Some(Module::Shares),
        essential: false,
        scene: Scene::Nearby,
        items: &[
            item(Page::Nearby, "Use Nearby", &["nearby_enabled"], Spot::Whole, "Other devices with leaf appear in the list."),
            item(Page::Nearby, "Who can see this PC", &["nearby_visibility"], Spot::List, "Your PC is hidden, shown to paired devices or to everyone."),
            item(Page::Nearby, "Device name", &["nearby_name"], Spot::TitleBar, "Others see this PC under this name."),
            item(Page::Nearby, "Received files", &["nearby_inbox"], Spot::AddressBar, "What arrives is put into this folder."),
            item(Page::Nearby, "Take files from trusted devices without asking", &["nearby_auto_accept_trusted"], Spot::Whole, "A paired device's files arrive without a question."),
        ],
    },
    Step {
        id: "sharing",
        chapter: Chapter::Network,
        title: "Phones and friends",
        lead: "LocalSend devices and shared folders.",
        module: Some(Module::Shares),
        essential: false,
        scene: Scene::Nearby,
        items: &[
            item(Page::Nearby, "Receive from nearby devices", &["nearby_localsend_receive"], Spot::List, "Phones with LocalSend can find this PC."),
            item(Page::Nearby, "PIN for receiving", &["nearby_localsend_pin"], Spot::Whole, "A sender is asked for the PIN first."),
            item(Page::Nearby, "Port for shared folders", &["share_port"], Spot::Whole, "Shared folders are reached on this port."),
        ],
    },
    // ---------------------------------------------------------------- Developer
    Step {
        id: "terminal",
        chapter: Chapter::Developer,
        title: "Terminal and editor",
        lead: "The programs leaf hands a folder to.",
        module: None,
        essential: false,
        scene: Scene::Terminal,
        items: &[
            item(Page::Advanced, "Terminal", &["terminal"], Spot::Whole, "\"Open in terminal\" starts the one you pick."),
            item(Page::Advanced, "Custom terminal command", &["terminal_custom"], Spot::Whole, "Your own command line starts instead."),
            item(Page::Advanced, "\"Open in editor\" button in the status bar", &["ide_button"], Spot::StatusBar, "The button shows in code folders, always or never."),
            item(Page::Advanced, "Editor", &["ide_path"], Spot::StatusBar, "The button names the editor it opens."),
        ],
    },
    Step {
        id: "marks",
        chapter: Chapter::Developer,
        title: "Marks in the list",
        lead: "Small signs beside names for people who write code.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Advanced, "Git marks after names", &["git_marks"], Spot::Names, "Letters such as M and ? follow changed files."),
            item(Page::Advanced, "Lock mark on secret files", &["secret_marks"], Spot::Names, "A small lock follows files that hold secrets."),
            item(Page::Advanced, "Show token estimate", &["show_token_estimate"], Spot::StatusBar, "The bottom line adds a token count for the selection."),
        ],
    },
    Step {
        id: "context",
        chapter: Chapter::Developer,
        title: "Copy as context",
        lead: "How much text goes to the clipboard for a chat.",
        module: Some(Module::Dev),
        essential: false,
        scene: Scene::ContextMenu,
        items: &[
            item(Page::Advanced, "Copy as context: biggest file", &["context_max_file_kb"], Spot::Whole, "Larger files are named as left out."),
            item(Page::Advanced, "Copy as context: most text", &["context_max_total_kb"], Spot::Whole, "A copy beyond this size stops with a message."),
        ],
    },
    Step {
        id: "checkpoints",
        chapter: Chapter::Developer,
        title: "Checkpoints",
        lead: "Copies of a folder to go back to.",
        module: Some(Module::Dev),
        essential: false,
        scene: Scene::Checkpoints,
        items: &[
            item(Page::Advanced, "Checkpoints to keep", &["checkpoint_keep"], Spot::List, "The list holds this many and drops the oldest."),
            item(Page::Advanced, "Checkpoint size limit", &["checkpoint_cap_mb"], Spot::Whole, "A bigger folder outside git is refused."),
        ],
    },
    Step {
        id: "agents",
        chapter: Chapter::Developer,
        title: "Coding agents",
        lead: "Whether leaf watches agents and lets them handle files.",
        module: None,
        essential: false,
        scene: Scene::Agents,
        items: &[
            item(Page::Advanced, "Agent layer", &["ai_layer"], Spot::Whole, "Sessions, dots on folders and the status line appear or go."),
            item(Page::Advanced, "Let agents move and delete files through leaf", &["agent_file_ops"], Spot::Whole, "An agent asks you once, then its changes are listed and can be undone."),
        ],
    },
    Step {
        id: "agents-more",
        chapter: Chapter::Developer,
        title: "Agent details",
        lead: "Deleted files, budget and lanes.",
        module: Some(Module::Agents),
        essential: false,
        scene: Scene::Agents,
        items: &[
            item(Page::Advanced, "Ghost files", &["ghost_files"], Spot::List, "Deleted files stay as faint rows you can restore."),
            item(Page::Advanced, "Agent budget ring", &["agent_budget_k"], Spot::StatusBar, "A ring in the bottom line fills as tokens are used."),
            item(Page::Advanced, "Lane folders", &["lane_folder"], Spot::AddressBar, "A new lane is created at this kind of path."),
        ],
    },
    // ---------------------------------------------------------------- leaf and your PC
    Step {
        id: "default-manager",
        chapter: Chapter::System,
        title: "Default file manager",
        lead: "Whether folders everywhere on this PC open in leaf.",
        module: None,
        essential: true,
        scene: Scene::DefaultManager,
        items: &[
            system(Page::Advanced, "Set as default file manager", &[], Spot::Whole, "Folders and Win+E lead to leaf or to what was there before."),
            system(Page::Advanced, "Open archives with leaf", &[], Spot::Whole, "The system's page for default apps opens for you to choose."),
        ],
    },
    Step {
        id: "background-run",
        chapter: Chapter::System,
        title: "Sign-in and background",
        lead: "Whether leaf is ready before you ask for it.",
        module: None,
        essential: false,
        scene: Scene::Tray,
        items: &[
            system(Page::Advanced, "Open leaf when you sign in", &[], Spot::Whole, "leaf is there after you sign in."),
            item(Page::Advanced, "Keep running in the background when the window is closed", &["run_in_background"], Spot::Corner, "Closing the window leaves an icon in the tray."),
            item(Page::About, "Check for leaf updates", &["update_check", "update_feed"], Spot::Whole, "leaf asks your feed for a newer version, or asks nobody."),
        ],
    },
    Step {
        id: "speed",
        chapter: Chapter::System,
        title: "Drawing and speed",
        lead: "What draws the window, and numbers about it.",
        module: None,
        essential: false,
        scene: Scene::Browser,
        items: &[
            item(Page::Advanced, "Rendering mode", &["renderer"], Spot::StatusBar, "The window looks the same; the bottom line can say which chip drew it."),
            item(Page::Advanced, "Performance info in the status bar", &["show_perf_info"], Spot::StatusBar, "Listing time and renderer join the bottom line."),
            item(Page::Advanced, "Speed overlay", &["speed_hud"], Spot::Corner, "A small readout sits in the corner of the window."),
        ],
    },
    Step {
        id: "storage",
        chapter: Chapter::System,
        title: "Memory and extensions",
        lead: "What leaf keeps around while it runs.",
        module: None,
        essential: false,
        scene: Scene::Storage,
        items: &[
            item(Page::Advanced, "Thumbnail cache", &["thumb_cache_mb"], Spot::Whole, "The limit for pictures held in memory moves."),
            item(Page::About, "Sounds from extensions", &["ext_sounds"], Spot::Whole, "Extensions may play sounds, or stay silent."),
        ],
    },
];

#[cfg(test)]
mod tests {
    // (not `super::*`: the glob of the UI kit would carry its own `test` attribute)
    use std::collections::HashSet;

    use super::{Chapter, Page, STEPS};

    /// The fields that no step holds, and why.
    const NOT_IN_GUIDE: &[(&str, &str)] = &[
        ("modules", "own page of the guide"),
        ("setup_seen", "state of the guide itself"),
        ("setup_step", "state of the guide itself"),
        ("setup_done", "own page of the guide"),
        ("tips_off", "own page of the guide"),
        ("tips_seen", "state: the tips that were dismissed"),
        ("hide_ignored", "no control in Settings"),
        ("sidebar_open", "no control in Settings"),
        ("sidebar_rail", "no control in Settings"),
        ("sidebar_width", "no control in Settings"),
        ("preview_width", "no control in Settings"),
        ("preview_height", "no control in Settings"),
        ("home_hidden", "state: read once into home_layout"),
        ("sidebar_folded", "state: a click on a heading of the sidebar"),
        ("recent_cleared_ms", "state: when Home's recent items were cleared"),
        ("search_history", "state"),
        ("restore_session", "no control in Settings"),
        ("session_tabs", "state"),
        ("session_active", "state"),
        ("session_panes", "state"),
        ("session_windows", "state"),
        ("saved_sessions", "state: saved from the tab menu"),
        ("pinned", "no control in Settings"),
        ("adaptive_offered", "state: a one-time move"),
        ("backdrop_theme_offered", "state: a one-time move"),
        ("download_defaults_raised", "state: a one-time move"),
        ("whats_new_seen", "state"),
        ("news_seen", "state"),
        ("window", "state"),
        ("window_display", "state"),
        ("files_first", "no control in Settings"),
        ("default_grid_style", "set by the Sort menu's \"Make default for all folders\""),
        ("default_row_size", "set by the Sort menu's \"Make default for all folders\""),
        ("default_grid_size", "set by the Sort menu's \"Make default for all folders\""),
        ("diff_wrap_lines", "no control in Settings"),
        ("usenet_incomplete_folder", "no control in Settings"),
        ("vpn_signed_in", "state: set by signing in"),
        ("ext_messages", "no control in Settings"),
        ("look_backdrop_color", "no control in Settings"),
        ("look_hold_to_close", "no control in Settings"),
        ("look_software_render", "no control in Settings"),
        ("look_svg_web", "no control in Settings"),
        ("look_volume", "no control in Settings"),
        ("look_text_detect_format", "no control in Settings"),
        ("look_hint_seen", "state"),
    ];

    /// The cards of `settings_view.rs` that are no setting of their own, and why.
    const NOT_SETTINGS: &[(&str, &str)] = &[
        ("Export settings", "an action"),
        ("Import settings", "an action"),
        ("Edit settings file", "an action"),
        ("Log file", "an action"),
        ("Download history", "an action"),
        ("QuickLook is running", "a warning, part of the card for outside leaf"),
        ("Extensions to preview", "part of \"Files to preview\""),
        ("Extensions not to preview", "part of \"Files to preview\""),
        ("Your own themes", "opens a folder"),
        ("Browser extension, step 1: connect", "instructions"),
        ("Browser extension, step 2: the extension folder", "instructions"),
        ("Browser extension, step 3: load it in the browser", "instructions"),
        ("The extension has talked to leaf", "state"),
        ("leaf", "About: the version"),
        ("About this PC and leaf", "a page of facts"),
        ("Source code", "a link"),
        ("Report a bug or suggest something", "a link"),
        ("Open log and settings folder", "an action"),
        ("Third-party libraries", "a list of licences"),
    ];

    /// The sources whose cards the guide can show.
    const PAGES: &[&str] = &[
        include_str!("../settings_view.rs"),
        include_str!("../vpn_page.rs"),
        include_str!("../nearby.rs"),
        include_str!("../share_ui.rs"),
        include_str!("../thumb_cache.rs"),
        include_str!("../usenet.rs"),
        include_str!("../torrent.rs"),
        include_str!("../videodl.rs"),
        include_str!("../numbers_page.rs"),
        include_str!("../home/transfers.rs"),
        include_str!("../ext.rs"),
        include_str!("../hosts_ui.rs"),
        include_str!("../open_rules_page.rs"),
        include_str!("../custom_actions_page.rs"),
    ];

    /// The `pub` fields of the struct `name` in `source`.
    fn fields(source: &str, name: &str) -> Vec<String> {
        let start = format!("pub struct {name} {{");
        let body: Vec<String> = source
            .lines()
            .skip_while(|l| l.trim_end() != start)
            .skip(1)
            .take_while(|l| l.trim_end() != "}")
            .filter_map(|l| l.strip_prefix("    pub ")?.split_once(':').map(|(n, _)| n.to_string()))
            .collect();
        assert!(!body.is_empty(), "struct {name} was not found");
        body
    }

    #[test]
    fn every_setting_is_in_exactly_one_item_or_has_a_reason() {
        let settings = fields(include_str!("../settings.rs"), "Settings");
        let look = fields(include_str!("../look/config.rs"), "LookSettings");
        let items = || STEPS.iter().flat_map(|s| s.items);
        for (names, look_side) in [(&settings, false), (&look, true)] {
            for name in names {
                let held = items().filter(|i| if look_side { i.look_keys } else { i.keys }.contains(&name.as_str())).count();
                let excused = NOT_IN_GUIDE.iter().any(|(n, _)| n == name);
                assert_eq!(held + usize::from(excused), 1, "{name}: in {held} items, excused: {excused}");
            }
        }
        for i in items() {
            for k in i.keys {
                assert!(settings.iter().any(|f| f == k), "{}: no field {k} in Settings", i.title);
            }
            for k in i.look_keys {
                assert!(look.iter().any(|f| f == k), "{}: no field {k} in LookSettings", i.title);
            }
        }
        for (name, _) in NOT_IN_GUIDE {
            assert!(settings.iter().chain(&look).any(|f| f == name), "NOT_IN_GUIDE names {name}, which is no field");
        }
    }

    #[test]
    fn the_table_holds_together() {
        let mut ids = HashSet::new();
        let mut titles: Vec<(Page, &str)> = Vec::new();
        for step in STEPS {
            assert!(ids.insert(step.id), "step id twice: {}", step.id);
            assert!(!step.items.is_empty() && step.items.len() <= 6, "{}: {} items", step.id, step.items.len());
            for i in step.items {
                assert!(!titles.contains(&(i.page, i.title)), "{} twice on {:?}", i.title, i.page);
                titles.push((i.page, i.title));
            }
        }
        for c in Chapter::ALL {
            assert!(STEPS.iter().any(|s| s.chapter == c), "no step in {c:?}");
        }
    }

    #[test]
    fn every_title_is_a_card_of_a_settings_page() {
        for i in STEPS.iter().flat_map(|s| s.items) {
            let literal = format!("\"{}\"", i.title.replace('"', "\\\""));
            assert!(PAGES.iter().any(|src| src.contains(&literal)), "no settings page has the title {}", i.title);
        }
    }

    /// The source without its line comments (string and character literals are kept as they are).
    fn without_comments(source: &str) -> Vec<char> {
        let c: Vec<char> = source.chars().collect();
        let mut out = Vec::with_capacity(c.len());
        let mut i = 0;
        while i < c.len() {
            if c[i] == '/' && c.get(i + 1) == Some(&'/') {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            let end = if c[i] == 'r' && c.get(i + 1) == Some(&'"') {
                // a raw string: a backslash is just a backslash
                (i + 2..c.len()).find(|&j| c[j] == '"').unwrap_or(c.len() - 1)
            } else if c[i] == '"' {
                string_end(&c, i)
            } else if c[i] == '\'' && c.get(i + 1) == Some(&'\\') {
                (i + 3..c.len()).find(|&j| c[j] == '\'').unwrap_or(c.len() - 1)
            } else if c[i] == '\'' && c.get(i + 2) == Some(&'\'') {
                i + 2
            } else {
                i
            };
            out.extend_from_slice(&c[i..=end]);
            i = end + 1;
        }
        out
    }

    /// The closing quote of the string that opens at `open`.
    fn string_end(c: &[char], open: usize) -> usize {
        let mut j = open + 1;
        while j < c.len() && c[j] != '"' {
            j += if c[j] == '\\' { 2 } else { 1 };
        }
        j.min(c.len() - 1)
    }

    /// The text of the literals in argument number `arg` of the call whose "(" is at `open`.
    fn literals_in_argument(c: &[char], open: usize, arg: usize) -> Vec<String> {
        let (mut depth, mut at, mut found) = (0usize, 0usize, Vec::new());
        let mut i = open;
        while i < c.len() {
            match c[i] {
                '"' => {
                    let end = string_end(c, i);
                    if at == arg && depth >= 1 {
                        found.push(c[i + 1..end].iter().collect::<String>().replace("\\\"", "\""));
                    }
                    i = end;
                }
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                ',' if depth == 1 => at += 1,
                _ => {}
            }
            i += 1;
        }
        found
    }

    #[test]
    fn every_card_of_the_settings_view_is_in_the_guide_or_has_a_reason() {
        let c = without_comments(include_str!("../settings_view.rs"));
        let mut seen = 0;
        for (name, arg) in [("card", 2), ("expander", 3), ("link_row", 3), ("own_card", 0), ("own_group", 0)] {
            let call: Vec<char> = format!("{name}(").chars().collect();
            for at in 0..c.len().saturating_sub(call.len()) {
                let part_of_a_longer_name = at > 0 && (c[at - 1].is_alphanumeric() || c[at - 1] == '_');
                if part_of_a_longer_name || c[at..at + call.len()] != call[..] {
                    continue;
                }
                for title in literals_in_argument(&c, at + call.len() - 1, arg) {
                    seen += 1;
                    let known = STEPS.iter().flat_map(|s| s.items).any(|i| i.title == title) || NOT_SETTINGS.iter().any(|(t, _)| *t == title);
                    assert!(known, "{name}(\"{title}\") is in no step and not in NOT_SETTINGS");
                }
            }
        }
        assert!(seen > 100, "only {seen} titles were read from the source");
    }
}
