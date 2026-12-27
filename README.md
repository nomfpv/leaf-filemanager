<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/readme/hero-still.webp">
  <img src="docs/readme/hero.webp" alt="leaf, a fast file manager for Windows 11 and Linux" width="100%">
</picture>

<h3 align="center">Tabs and split panes, archives and servers that open like folders, a preview for almost every file.</h3>

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/readme/themes-still.webp">
  <img src="docs/readme/themes.webp" alt="leaf in three looks: HyperGlass, Canopy light and Canopy dark" width="100%">
</picture>

<p align="center"><sub>three themes, each dark and light · <a href="docs/themes.md">your own is one TOML file</a></sub></p>

<img src="docs/readme/features.webp" alt="browsing, files, servers, downloads and git" width="100%">

<details>
<summary><b>everything leaf can do</b></summary>
<br>

<details>
<summary><b>Browsing</b></summary>

- Tabs, several windows (they come back after a restart), and panes split side by side or top and bottom
- Five views: details, grid, columns, cards and a compact list
- A preview pane, and a full viewer on `Space` for pictures, video, PDF, text and code, Markdown, CSV, archives, fonts,
  e-mail and documents; camera RAW files are developed in the background
- Search by name, search inside file contents (plain text or regular expression), and a history of the folders you visited
- Folder aliases (`@name` in the address bar), tags, a shelf to park files on, saved sessions
- Zip, 7z, RAR and tar archives open like folders, and zip, 7z and tar can be made; disc images (`.iso`, `.img`) mount read-only

</details>

<details>
<summary><b>Files</b></summary>

- Copy, move, rename, duplicate and delete with undo and redo
- Compare two folders, find duplicate files, find build junk (`node_modules`, `target`, `.venv` ...) and see what it weighs
- Checkpoints: save how a folder is now and put it back later with one restore
- Remove metadata from pictures, PDFs, Office and OpenDocument files, music and video (EXIF, GPS, authors, thumbnails and
  more), with every result checked after it is written
- Turn an unprotected Blu-ray, AVCHD card or `.m2ts` files into one MKV without losing quality (copy-protected discs are not
  converted)

</details>

<details>
<summary><b>Servers and other devices</b></summary>

- SFTP, FTP, FTPS, WebDAV and SMB hosts in the sidebar; passwords can be kept in the system keyring
- Copy straight from one server to another, edit a remote file in place, follow a growing log file
- Sync jobs (mirror, backup, two-way) between folders or with a server, each with a preview before anything is copied
- Share a folder with a friend who runs leaf too, with no server in between
- Send files to a phone or computer nearby: leaf speaks LocalSend

</details>

<details>
<summary><b>Downloads</b></summary>

- Download a web address into the current folder: several connections at once, resumed after a cut line or a restart
- One list for every download: web addresses, videos, Usenet (NZB, checked and repaired with par2) and the browser's own
- A [browser extension](extension/README.md) for Chrome, Edge, Brave and Firefox hands downloads over to leaf
- An optional VPN (Mullvad) that only leaf's own connections use; nothing else on the PC changes

</details>

<details>
<summary><b>For developers</b></summary>

- Git: changed files with their differences in the preview pane, a review page to stage, revert and commit, and worktrees by
  branch
- Hide git-ignored files, copy a path relative to the repository, open the folder in your terminal or editor
- Docker containers listed as folders, with their mounts and volumes
- A [command line](docs/cli.md): `leaf <folder>`, `leaf reveal <file>`, `leaf download <address>`

</details>

<details>
<summary><b>For work with coding agents</b></summary>

- Copy files or a whole folder as one text block for a chat, with a token estimate; collect files in named context baskets
- See the Claude Code sessions that are running, by project, and what an agent reads in a project (the "project brain")
- Lanes: one worktree and branch per piece of work, with an agent started in it, reviewed and merged from leaf
- Protect files from agents, or allow them, by writing the permission rules for you (shown first)
- [leaf-mcp](docs/mcp.md): an MCP server through which an assistant can show, pick, search and list files in the running leaf.
  Moving and deleting through it is off by default and limited to the project folder.

</details>

<details>
<summary><b>Making it yours</b></summary>

- Three themes, each dark and light: **Canopy** (frosted glass), **Stem** (calm and solid) and **Index** (dense, ruled rows)
- Accent colours per theme, and a choice of window backdrops. **HyperGlass** (experimental, Windows only) frosts and bends whatever is
  behind the window.
- [Your own theme](docs/themes.md) is one TOML file; [icon packs](docs/icon-packs.md) replace the file and folder icons
- A Home page of widgets you can add, remove, resize and reorder
- An [extension seam](docs/extensions.md) for add-ons that live in their own crate

</details>

</details>

## Hands on the keyboard

<img src="docs/readme/keys.webp" alt="the most used shortcuts, also listed as text below" width="100%">

Every action has a name, and the command palette finds it from a few letters. All of them: [FEATURES.md](FEATURES.md)

<details>
<summary><b>the shortcuts as text</b></summary>
<br>

| | |
|---|---|
| Command palette | <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>P</kbd> |
| Guide ("How do I ...") | <kbd>F1</kbd> |
| New tab / close tab | <kbd>Ctrl</kbd>+<kbd>T</kbd> / <kbd>Ctrl</kbd>+<kbd>W</kbd> |
| Two panes | <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>D</kbd> |
| Copy / move to the other pane | <kbd>Shift</kbd>+<kbd>F5</kbd> / <kbd>Shift</kbd>+<kbd>F6</kbd> |
| Preview pane / viewer | <kbd>Alt</kbd>+<kbd>P</kbd> / <kbd>Space</kbd> |
| Select up to the first / last item | <kbd>Shift</kbd>+<kbd>Home</kbd> / <kbd>Shift</kbd>+<kbd>End</kbd> |
| Address bar | <kbd>Ctrl</kbd>+<kbd>L</kbd> |
| Past folders | <kbd>Ctrl</kbd>+<kbd>P</kbd> |
| Terminal here | <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>`</kbd> |

</details>

## Careful by design

| | |
|---|---|
| **your files** | deletes go to the Trash, on servers too. copy, move, rename and delete can be undone, a cut-off copy can be resumed |
| **before it acts** | tools that change files show what they would do first |
| **your connection** | no update checks unless you turn them on and give an address. it ships with none |

## Get it

leaf is young and moves fast.

- **Windows 11** is the main platform and works today.
- **Linux (KDE)** works too, tested on an Arch-based system. A few things exist on Windows only so far, and leaf does not
  offer what cannot work on your system.

| **0.11.0** | [latest release](https://github.com/nomfpv/leaf-filemanager/releases/latest) |
|---|---|
| **Windows 11** | [`leaf-win-Setup.exe`](https://github.com/nomfpv/leaf-filemanager/releases/latest/download/leaf-win-Setup.exe), or the `windows-x64.zip` to run it without installing |
| **Arch, CachyOS** | the `.pkg.tar.zst`, then `sudo pacman -U <file>` |
| **other Linux** | the `linux-x86_64.tar.gz`, then start `usr/bin/leaf` |

The Windows files are not signed, so SmartScreen warns the first time (More info, Run anyway).

Or build it yourself:

```
git clone https://github.com/nomfpv/leaf-filemanager
cd leaf-filemanager
cargo build --release -p rf-app
```

<details>
<summary><b>build and install in detail</b></summary>
<br>

You need a recent stable [Rust](https://rustup.rs) toolchain. On Windows also the Visual Studio C++ build tools.

```
git clone https://github.com/nomfpv/leaf-filemanager
cd leaf-filemanager
cargo build --release -p rf-app
```

The program is `target/release/leaf.exe` (`leaf` on Linux). To run the tests:

```
cargo test -p rf-core -p rf-app
```

#### Install on Windows

```powershell
tools\package.ps1         # release build, staged in dist\stage
tools\install-local.ps1   # copies it to %LOCALAPPDATA%\Programs\leaf and adds a Start menu shortcut
```

Installing for all users, making a setup program and how updates work are described in [docs/packaging.md](docs/packaging.md).

#### Install on Arch Linux

`packaging/linux/PKGBUILD` builds leaf from this repository:

```
cd packaging/linux && makepkg -si
```

</details>

## Documentation

| | |
|---|---|
| [FEATURES.md](FEATURES.md) | every command, what it does and its shortcut |
| [docs/cli.md](docs/cli.md) | leaf on the command line |
| [docs/themes.md](docs/themes.md) | the themes and how to write your own |
| [docs/icon-packs.md](docs/icon-packs.md) | your own file and folder icons |
| [docs/mcp.md](docs/mcp.md) | leaf for AI assistants |
| [docs/extensions.md](docs/extensions.md) | writing an extension |
| [docs/packaging.md](docs/packaging.md) | packaging, installing and updates on Windows |
| [extension/README.md](extension/README.md) | the browser extension |

Inside leaf, `F1` opens a searchable guide of short how-to steps.

## Contributing

Bug reports and ideas are welcome in the [issues](https://github.com/nomfpv/leaf-filemanager/issues). For a bug, say what you
did, what you expected and what happened, with your system and leaf's version (Settings > About).

<sub>Copyright (c) 2026 nomfpv. All rights reserved: you may read the code and use leaf, but not copy, change or redistribute it, see [LICENSE](LICENSE). leaf is a fork of [rustyfiles](https://github.com/gelenmedya/rustyfiles) by Özer Güzel (MIT), and is built on [GPUI](https://www.gpui.rs). The licences of everything leaf is built on, and of the bundled icons, are listed in [THIRD-PARTY.md](THIRD-PARTY.md); regenerate it with `tools\third-party.ps1`.</sub>
