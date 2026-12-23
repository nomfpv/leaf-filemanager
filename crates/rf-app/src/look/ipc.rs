//! leaf ↔ leaf-look iletileri (tek örnek borusu üzerinden, satır başına bir ileti).

use std::path::PathBuf;

use super::ShowOpts;

/// leaf-look'un tek örnek adı (boru ve kilit).
pub const APP: &str = leaf_sys::LOOK_EXE_STEM;

/// The single-instance name. `LEAF_LOOK_INSTANCE=<x>` gives a test copy its own
/// ("leaf-look-<x>"), so it never talks to the user's running leaf-look.
pub fn app_name() -> String {
    match std::env::var("LEAF_LOOK_INSTANCE") {
        Ok(x) if !x.is_empty() => format!("{APP}-{x}"),
        _ => APP.to_string(),
    }
}
const PREFIX: &str = "\u{1}dl:";
const TO_APP_PREFIX: &str = "\u{1}leaf-look:";

/// leaf-look'a giden ileti.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    /// Göster (komut satırı `--look`).
    Show(PathBuf, ShowOpts),
    /// Açıksa kapat, değilse göster (leaf'ta Boşluk).
    Toggle(PathBuf),
    /// Seçim değişti: açıksa bu dosyaya geç, değilse bir şey yapma.
    Follow(PathBuf),
    /// The copy of a followed server file (Alt+F in leaf): show it at its end, or take in what changed in it.
    Tail(PathBuf, TailStep),
    Close,
    /// Ayar dosyası değişti.
    Reload,
    Quit,
    /// Yalnız çalışsın (arka planda başlatma).
    Wake,
}

impl Msg {
    pub fn encode(&self) -> String {
        let opts = |o: &ShowOpts| [(o.topmost, "top"), (o.pin, "pin")].iter().filter(|(on, _)| *on).map(|(_, n)| *n).collect::<Vec<_>>().join(",");
        match self {
            Msg::Show(p, o) => format!("{PREFIX}show|{}|{}", opts(o), p.display()),
            Msg::Toggle(p) => format!("{PREFIX}toggle|{}", p.display()),
            Msg::Follow(p) => format!("{PREFIX}follow|{}", p.display()),
            Msg::Tail(p, step) => {
                let step = match step {
                    TailStep::Open => "open",
                    TailStep::Grew => "grew",
                    TailStep::Restarted => "restarted",
                    TailStep::Ended => "ended",
                };
                format!("{PREFIX}tail|{step}|{}", p.display())
            }
            Msg::Close => format!("{PREFIX}close"),
            Msg::Reload => format!("{PREFIX}reload"),
            Msg::Quit => format!("{PREFIX}quit"),
            Msg::Wake => String::new(),
        }
    }

    pub fn decode(s: &str) -> Option<Msg> {
        if s.trim().is_empty() {
            return Some(Msg::Wake);
        }
        let rest = s.strip_prefix(PREFIX)?;
        let (verb, arg) = rest.split_once('|').unwrap_or((rest, ""));
        Some(match verb {
            "show" => {
                let (opts, path) = arg.split_once('|')?;
                let mut o = ShowOpts::default();
                for w in opts.split(',') {
                    match w {
                        "top" => o.topmost = true,
                        "pin" => o.pin = true,
                        _ => {}
                    }
                }
                Msg::Show(PathBuf::from(path), o)
            }
            "toggle" => Msg::Toggle(PathBuf::from(arg)),
            "follow" => Msg::Follow(PathBuf::from(arg)),
            "tail" => {
                let (step, path) = arg.split_once('|')?;
                let step = match step {
                    "open" => TailStep::Open,
                    "grew" => TailStep::Grew,
                    "restarted" => TailStep::Restarted,
                    "ended" => TailStep::Ended,
                    _ => return None,
                };
                Msg::Tail(PathBuf::from(path), step)
            }
            "close" => Msg::Close,
            "reload" => Msg::Reload,
            "quit" => Msg::Quit,
            _ => return None,
        })
    }
}

/// What a followed file's copy did ([`Msg::Tail`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TailStep {
    /// Following starts: show the copy.
    Open,
    Grew,
    /// The copy was written anew.
    Restarted,
    /// "Disconnect" on the file's server: the copy stays as it is.
    Ended,
}

/// leaf-look'tan leaf'a giden ileti.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToApp {
    /// Önizleme penceresi kapandı (leaf "açık" bilgisini bırakır).
    LookClosed,
    /// Ayarlar → leaf-look sayfasını aç.
    OpenSettings,
    /// The viewer's "How to use the viewer": leaf's guide, on the viewer's topic.
    OpenGuide,
    /// An arrow key in leaf-look: the list's selection moves to the next (true) or the previous item, and leaf-look shows that.
    Step(bool),
}

impl ToApp {
    pub fn encode(&self) -> String {
        match self {
            ToApp::LookClosed => format!("{TO_APP_PREFIX}closed"),
            ToApp::OpenSettings => format!("{TO_APP_PREFIX}settings"),
            ToApp::OpenGuide => format!("{TO_APP_PREFIX}guide"),
            ToApp::Step(true) => format!("{TO_APP_PREFIX}next"),
            ToApp::Step(false) => format!("{TO_APP_PREFIX}prev"),
        }
    }

    pub fn decode(s: &str) -> Option<ToApp> {
        match s.strip_prefix(TO_APP_PREFIX)? {
            "closed" => Some(ToApp::LookClosed),
            "settings" => Some(ToApp::OpenSettings),
            "guide" => Some(ToApp::OpenGuide),
            "next" => Some(ToApp::Step(true)),
            "prev" => Some(ToApp::Step(false)),
            _ => None,
        }
    }
}

/// leaf-look.exe: bu programın yanında.
pub fn exe() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let p = me.with_file_name(leaf_sys::exe_name(leaf_sys::LOOK_EXE_STEM));
    p.exists().then_some(p)
}

/// İletiyi leaf-look'a gönderir; çalışmıyorsa (ve `start` ise) onu bu iletiyle başlatır.
/// Hiç beklemez: arka planda yapılır.
pub fn send(msg: Msg, start: bool) {
    std::thread::spawn(move || {
        let text = msg.encode();
        if leaf_sys::single_instance::send_to(&app_name(), &text) {
            return;
        }
        if !start {
            return;
        }
        let Some(exe) = exe() else {
            log::warn!("{} not found", leaf_sys::exe_name(leaf_sys::LOOK_EXE_STEM));
            return;
        };
        let mut cmd = std::process::Command::new(exe);
        if text.is_empty() {
            cmd.arg("--background");
        } else {
            cmd.args(["--msg", &text]);
        }
        if let Err(e) = cmd.spawn() {
            log::warn!("couldn't start {}: {e}", leaf_sys::LOOK_EXE_STEM);
        }
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Msg, TailStep, ToApp};
    use crate::look::ShowOpts;

    #[test]
    fn messages_round_trip() {
        let p = PathBuf::from(r"C:\a b\ş|x.mp4");
        for m in [
            Msg::Show(p.clone(), ShowOpts { topmost: true, pin: false }),
            Msg::Toggle(p.clone()),
            Msg::Follow(p.clone()),
            Msg::Tail(p.clone(), TailStep::Open),
            Msg::Tail(p.clone(), TailStep::Restarted),
            Msg::Tail(p.clone(), TailStep::Ended),
            Msg::Close,
            Msg::Reload,
            Msg::Quit,
            Msg::Wake,
        ] {
            assert_eq!(Msg::decode(&m.encode()), Some(m.clone()), "{m:?}");
        }
        assert_eq!(Msg::decode(r"C:\klasör"), None);
        assert_eq!(Msg::decode(""), Some(Msg::Wake));
    }

    #[test]
    fn messages_to_leaf() {
        for m in [ToApp::LookClosed, ToApp::OpenSettings, ToApp::OpenGuide, ToApp::Step(true), ToApp::Step(false)] {
            assert_eq!(ToApp::decode(&m.encode()), Some(m));
        }
        assert_eq!(ToApp::decode(r"C:\Windows"), None);
    }
}
