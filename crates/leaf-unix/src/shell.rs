//! Linux backend of rf_win::shell. Status: REAL for open (xdg-open), open-with and the terminal; properties (the system's own
//! dialog, leaf has its own page) goes through the FileManager1 D-Bus call; the admin terminal stays a stub.

use crate::Owner;
use leaf_common::{stub, stub_err};
use rf_core::terminal::Terminal;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn ensure_com() {
    stub!("shell::ensure_com")
}

/// Start a program detached from our streams; a thread waits for it so it never stays a zombie.
fn spawn_reaped(mut cmd: Command) -> anyhow::Result<()> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // (xdg-open, a terminal: programs the user asked for, they stay when leaf ends)
    let mut child = leaf_proc::spawn_user(&mut cmd)?;
    std::thread::Builder::new().name("reaper".into()).spawn(move || {
        let _ = child.wait();
    })?;
    Ok(())
}

/// A program on `PATH` (or an absolute path that is executable).
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let is_exe = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_exe(&p).then_some(p);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| is_exe(p))
}

/// An AppImage the user made executable: an ELF program with the AppImage mark (`AI`, then its type 1 or 2) at byte 8.
fn is_runnable_appimage(path: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    // (metadata first: opening a pipe would wait for its other end)
    if !path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
        return false;
    }
    let mut head = [0u8; 11];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head.starts_with(b"\x7fELF") && matches!(&head[8..], b"AI\x01" | b"AI\x02")
}

/// Starts a program file itself, in its own folder.
fn run_program(path: &Path) -> anyhow::Result<()> {
    let abs = std::path::absolute(path)?;
    let mut c = Command::new(&abs);
    if let Some(dir) = abs.parent() {
        c.current_dir(dir);
    }
    spawn_reaped(c)
}

/// Opens a file or an address with the desktop's default. An executable AppImage is started directly: KDE's opener behind `xdg-open`
/// refuses every program ("launching executables is not allowed in this context"), whatever its permissions.
pub fn open(path: &Path) -> anyhow::Result<()> {
    if is_runnable_appimage(path) {
        return run_program(path);
    }
    crate::fileops::require_text_names(&[path])?;
    let exe = which("xdg-open").ok_or_else(|| anyhow::anyhow!("xdg-open is not installed"))?;
    let mut c = Command::new(exe);
    c.arg(path);
    spawn_reaped(c)
}

/// "Open with": a chooser of the programs that list the file's type (kdialog or zenity), then the chosen one is started.
pub fn open_with(path: &Path) -> anyhow::Result<()> {
    crate::openwith::open_with(path, false).map(|_| ())
}

/// [`open_with`] for a selection: one chooser, and the chosen program gets every file.
pub fn open_all_with(paths: &[PathBuf]) -> anyhow::Result<()> {
    crate::openwith::open_all_with(paths).map(|_| ())
}

/// The file manager's own properties window through the freedesktop `org.freedesktop.FileManager1.ShowItemProperties` call (Nautilus,
/// Dolphin, Nemo and others answer it), made with `gdbus` or `dbus-send`. An error when neither tool or no such service is there.
pub fn properties(path: &Path) -> anyhow::Result<()> {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // a file: URI with the bytes that are not safe percent-encoded
    let mut uri = String::from("file://");
    {
        use std::os::unix::ffi::OsStrExt;
        for &b in abs.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
                uri.push(b as char);
            } else {
                uri.push_str(&format!("%{b:02X}"));
            }
        }
    }
    let (exe, args): (PathBuf, Vec<String>) = if let Some(g) = which("gdbus") {
        (
            g,
            vec!["call".into(), "--session".into(), "--dest".into(), "org.freedesktop.FileManager1".into(), "--object-path".into(), "/org/freedesktop/FileManager1".into(),
                 "--method".into(), "org.freedesktop.FileManager1.ShowItemProperties".into(), format!("['{uri}']"), "".into()],
        )
    } else if let Some(d) = which("dbus-send") {
        (
            d,
            vec!["--session".into(), "--print-reply".into(), "--dest=org.freedesktop.FileManager1".into(), "/org/freedesktop/FileManager1".into(),
                 "org.freedesktop.FileManager1.ShowItemProperties".into(), format!("array:string:{uri}"), "string:".into()],
        )
    } else {
        anyhow::bail!("neither gdbus nor dbus-send is installed");
    };
    let out = leaf_proc::output_helper(Command::new(exe).args(args), Some(std::time::Duration::from_secs(15)))?;
    anyhow::ensure!(out.status.success(), "no file manager answers the properties request");
    Ok(())
}

pub fn open_terminal(dir: &Path) -> anyhow::Result<()> {
    open_terminal_with(Terminal::Auto, "", dir)
}

pub fn open_terminal_admin(_dir: &Path) -> anyhow::Result<()> {
    stub_err!("shell::open_terminal_admin")
}

pub fn resolve_shell_path(_s: &str) -> Option<std::path::PathBuf> {
    stub!("shell::resolve_shell_path")
}

pub fn suppress_critical_error_dialogs() {
    stub!("shell::suppress_critical_error_dialogs")
}

/// The same chooser, but the choice becomes the type's default program (`xdg-mime default`), as the properties page's "Change…" means.
pub fn open_with_dialog(_owner: Owner, path: &Path) -> anyhow::Result<()> {
    crate::openwith::open_with(path, true).map(|_| ())
}

/// The program of a terminal kind, when installed (`$TERMINAL` for [`Terminal::EnvTerminal`]).
pub fn terminal_exe(kind: Terminal) -> Option<PathBuf> {
    match kind {
        Terminal::Konsole => which("konsole"),
        Terminal::Kitty => which("kitty"),
        Terminal::Alacritty => which("alacritty"),
        Terminal::Foot => which("foot"),
        Terminal::WezTerm => which("wezterm"),
        Terminal::Ghostty => which("ghostty"),
        Terminal::EnvTerminal => {
            let t = std::env::var("TERMINAL").ok()?;
            which(t.split_whitespace().next()?)
        }
        _ => None,
    }
}

/// The Linux terminals that can be started here, in the list's order.
pub fn installed_terminals() -> &'static [Terminal] {
    static CACHE: std::sync::OnceLock<Vec<Terminal>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        [Terminal::Konsole, Terminal::Kitty, Terminal::Alacritty, Terminal::Foot, Terminal::WezTerm, Terminal::Ghostty, Terminal::EnvTerminal]
            .into_iter()
            .filter(|k| terminal_exe(*k).is_some())
            .collect()
    })
}

/// The command that opens `exe` in `dir`.
fn terminal_command(kind: Terminal, exe: &Path, dir: &Path) -> Command {
    let mut c = Command::new(exe);
    match kind {
        Terminal::Konsole => {
            c.arg("--workdir").arg(dir);
        }
        Terminal::Kitty => {
            c.arg("--directory").arg(dir);
        }
        Terminal::Alacritty => {
            c.arg("--working-directory").arg(dir);
        }
        Terminal::Foot => {
            let mut a = OsString::from("--working-directory=");
            a.push(dir);
            c.arg(a);
        }
        Terminal::WezTerm => {
            c.arg("start").arg("--cwd").arg(dir);
        }
        Terminal::Ghostty => {
            let mut a = OsString::from("--working-directory=");
            a.push(dir);
            c.arg(a);
        }
        _ => {}
    }
    // every terminal also inherits the folder as its working directory
    c.current_dir(dir);
    c
}

pub fn open_terminal_with(kind: Terminal, custom: &str, dir: &Path) -> anyhow::Result<()> {
    if kind == Terminal::Custom {
        if custom.trim().is_empty() {
            anyhow::bail!("no custom terminal command is set");
        }
        let line = custom.replace("{path}", &dir.to_string_lossy());
        let mut c = Command::new("sh");
        c.arg("-c").arg(line).current_dir(dir);
        return spawn_reaped(c);
    }
    if kind == Terminal::EnvTerminal {
        let t = std::env::var("TERMINAL").map_err(|_| anyhow::anyhow!("$TERMINAL is not set"))?;
        let mut parts = t.split_whitespace();
        let exe = which(parts.next().unwrap_or("")).ok_or_else(|| anyhow::anyhow!("$TERMINAL names no installed program"))?;
        let mut c = Command::new(exe);
        c.args(parts).current_dir(dir);
        return spawn_reaped(c);
    }
    if let Some(exe) = terminal_exe(kind) {
        return spawn_reaped(terminal_command(kind, &exe, dir));
    }
    // automatic: $TERMINAL, then the installed ones, then gnome-terminal and xterm
    if std::env::var_os("TERMINAL").is_some() && terminal_exe(Terminal::EnvTerminal).is_some() {
        return open_terminal_with(Terminal::EnvTerminal, "", dir);
    }
    if let Some(k) = installed_terminals().iter().find(|k| **k != Terminal::EnvTerminal) {
        return open_terminal_with(*k, "", dir);
    }
    if let Some(exe) = which("gnome-terminal") {
        let mut c = Command::new(exe);
        c.arg("--working-directory").arg(dir).current_dir(dir);
        return spawn_reaped(c);
    }
    if let Some(exe) = which("xterm") {
        let mut c = Command::new(exe);
        c.current_dir(dir);
        return spawn_reaped(c);
    }
    anyhow::bail!("no terminal program found")
}


/// Runs `program` with `args` (and `env` set) inside the terminal `kind` in `dir`; the window stays open until Enter is pressed.
pub fn open_terminal_running(kind: Terminal, dir: &Path, program: &Path, args: &[OsString], env: &[(&str, OsString)]) -> anyhow::Result<()> {
    // sh runs the program, then waits so the output can be read
    let mut payload: Vec<OsString> = vec!["sh".into(), "-c".into(), "\"$0\" \"$@\"; echo; printf 'Press Enter to close '; read _".into(), program.into()];
    payload.extend(args.iter().cloned());
    let kind = if kind == Terminal::Custom { Terminal::Auto } else { kind };
    let mut candidates: Vec<Terminal> = Vec::new();
    if kind != Terminal::Auto {
        candidates.push(kind);
    }
    if std::env::var_os("TERMINAL").is_some() {
        candidates.push(Terminal::EnvTerminal);
    }
    candidates.extend(installed_terminals().iter().copied());
    for k in candidates {
        let Some(exe) = terminal_exe(k) else { continue };
        let mut c = terminal_command(k, &exe, dir);
        match k {
            Terminal::Kitty | Terminal::Foot => {}
            Terminal::WezTerm => {
                c.arg("--");
            }
            Terminal::EnvTerminal => {
                // $TERMINAL may carry its own words after the program
                let t = std::env::var("TERMINAL").unwrap_or_default();
                c.args(t.split_whitespace().skip(1)).arg("-e");
            }
            _ => {
                c.arg("-e");
            }
        }
        c.args(&payload).envs(env.iter().map(|(k, v)| (*k, v.clone())));
        return spawn_reaped(c);
    }
    if let Some(exe) = which("gnome-terminal") {
        let mut c = Command::new(exe);
        c.arg("--working-directory").arg(dir).arg("--").args(&payload).current_dir(dir).envs(env.iter().map(|(k, v)| (*k, v.clone())));
        return spawn_reaped(c);
    }
    if let Some(exe) = which("xterm") {
        let mut c = Command::new(exe);
        c.arg("-e").args(&payload).current_dir(dir).envs(env.iter().map(|(k, v)| (*k, v.clone())));
        return spawn_reaped(c);
    }
    anyhow::bail!("no terminal program found")
}

#[cfg(test)]
mod appimage_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_an_executable_file_with_the_appimage_mark_is_started_directly() {
        let dir = std::env::temp_dir().join(format!("leaf-appimage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, bytes: &[u8], mode: u32| {
            let p = dir.join(name);
            std::fs::write(&p, bytes).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        };
        let app = b"\x7fELF\x02\x01\x01\x00AI\x02\x00";
        assert!(is_runnable_appimage(&file("a.AppImage", app, 0o755)));
        assert!(is_runnable_appimage(&file("no-extension", app, 0o755)));
        assert!(!is_runnable_appimage(&file("not-allowed.AppImage", app, 0o644)));
        assert!(!is_runnable_appimage(&file("text.AppImage", b"just some text", 0o755)));
        assert!(!is_runnable_appimage(&file("short.AppImage", b"\x7fELF", 0o755)));
        assert!(!is_runnable_appimage(&dir));
        assert!(!is_runnable_appimage(&dir.join("missing")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
