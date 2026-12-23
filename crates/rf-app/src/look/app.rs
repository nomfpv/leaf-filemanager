//! leaf-look programının girişi: ayrı süreç, kendi tek örnek borusu, kendi bildirim alanı simgesi.
//! leaf'tan iletiler (`ipc::Msg`) ve isteğe bağlı sistem geneli klavye kancasıyla çalışır.
//! leaf'ın `settings.toml`'undan yalnız dil ve temayı okur, hiç yazmaz.

use gpui_kit::*;

use super::config::LookSettings;
use super::ipc::{Msg, ToApp, app_name};
use super::{LookManager, ShowOpts};

/// Açılış argümanları: `--msg <ileti>` (leaf), `--look <yol> [top,pin]` (komut satırı),
/// `--background` (Windows'la başlama, ön ısıtma).
pub fn parse_args(args: &[&str]) -> Msg {
    match args.first().copied() {
        Some("--msg") => args.get(1).and_then(|m| Msg::decode(m)).unwrap_or(Msg::Wake),
        Some("--look") => match super::system::parse_look_args(args) {
            Some((p, o)) => Msg::Show(p, o),
            None => Msg::Wake,
        },
        // yalnız bir yol: göster
        Some(p) if !p.starts_with("--") => Msg::Show(p.into(), ShowOpts::default()),
        _ => Msg::Wake,
    }
}

fn tray_labels() -> leaf_sys::tray::Labels {
    leaf_sys::tray::Labels {
        tooltip: "leaf Preview".into(),
        open: crate::t!("Preview settings").into(),
        new_window: String::new(),
        settings: String::new(),
        quit: crate::t!("Exit").into(),
    }
}

/// An arrow key: tells leaf to move its selection by one (see `ToApp::Step`). Nothing happens when leaf is not running
/// or the preview was not opened from it: it then has no list to step through.
pub(crate) fn step(forward: bool) {
    std::thread::spawn(move || {
        let _ = leaf_sys::single_instance::send_to(&leaf_sys::single_instance::instance_name(), &ToApp::Step(forward).encode());
    });
}

/// Ayarlar sayfasını leaf'ta açar (çalışmıyorsa başlatır).
fn open_settings() {
    std::thread::spawn(|| {
        if leaf_sys::single_instance::send_to(&leaf_sys::single_instance::instance_name(), &ToApp::OpenSettings.encode()) {
            return;
        }
        if let Ok(me) = std::env::current_exe() {
            let _ = std::process::Command::new(me.with_file_name(leaf_sys::exe_name(leaf_sys::APP_EXE_STEM))).arg("--settings=look").spawn();
        }
    });
}

/// The guide's topic for the viewer, in leaf (leaf is started when it is not running).
pub(crate) fn open_guide() {
    std::thread::spawn(|| {
        if leaf_sys::single_instance::send_to(&leaf_sys::single_instance::instance_name(), &ToApp::OpenGuide.encode()) {
            return;
        }
        if let Ok(me) = std::env::current_exe() {
            let _ = std::process::Command::new(me.with_file_name(leaf_sys::exe_name(leaf_sys::APP_EXE_STEM))).arg("--settings=guide").spawn();
        }
    });
}

/// leaf-look's own icon: when its setting is on and leaf has none (leaf running in
/// the background has one, with the settings in its menu): one icon, not two.
fn tray_wanted(cx: &App) -> bool {
    cx.global::<LookSettings>().look_tray_icon && !cx.global::<crate::settings::Settings>().run_in_background
}

fn sync_tray(cx: &App) {
    if tray_wanted(cx) {
        leaf_sys::tray::show(tray_labels());
    } else {
        leaf_sys::tray::hide();
    }
}

fn handle(msg: Msg, cx: &mut App) {
    match msg {
        Msg::Show(p, o) => LookManager::show(p, o, cx),
        Msg::Toggle(p) => {
            if LookManager::is_visible(cx) {
                LookManager::close(cx);
            } else {
                super::system::app_source(cx);
                if !super::system::show_filtered(p, ShowOpts::default(), cx) {
                    // leaf took the request for an open window: say that none is, so the next Space opens
                    std::thread::spawn(|| {
                        let _ = leaf_sys::single_instance::send_to(&leaf_sys::single_instance::instance_name(), &ToApp::LookClosed.encode());
                    });
                }
            }
        }
        Msg::Follow(p) => {
            if LookManager::is_visible(cx) {
                LookManager::switch(p, cx);
            }
        }
        Msg::Tail(p, step) => {
            if step == super::ipc::TailStep::Open {
                super::system::app_source(cx);
                super::system::show_filtered(p.clone(), ShowOpts::default(), cx);
            }
            LookManager::tail(p, step, cx);
        }
        Msg::Close => LookManager::close(cx),
        Msg::Reload => {
            cx.set_global(LookSettings::load());
            // leaf's settings too: language, theme, and whether it has a tray icon
            cx.set_global(crate::settings::Settings::load());
            sync_tray(cx);
        }
        Msg::Quit => LookManager::quit(cx),
        Msg::Wake => {}
    }
}

/// leaf-look.exe
pub fn main() {
    // (not in the installation folder: see `leaf_sys::ownfolder`)
    leaf_sys::ownfolder::leave();
    crate::install_panic_log();
    leaf_sys::shell::suppress_critical_error_dialogs();
    leaf_sys::thumbs::keep_gdiplus_alive();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(if cfg!(windows) { "warn" } else { crate::platform::LOG_FILTER })).target(env_logger::Target::Stderr).init();
    crate::background::LOOK_PROCESS.store(true, std::sync::atomic::Ordering::Relaxed);

    let raw: Vec<String> = std::env::args().skip(1).collect();
    let first = parse_args(&raw.iter().map(String::as_str).collect::<Vec<_>>());
    let _instance = match leaf_sys::single_instance::acquire_app(&app_name(), &first.encode()) {
        leaf_sys::single_instance::Role::Forwarded => return,
        leaf_sys::single_instance::Role::Primary(g) => g,
    };
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<Msg>();
    {
        let tx = tx.clone();
        leaf_sys::single_instance::serve_app(&app_name(), move |m| {
            if let Some(msg) = Msg::decode(&m) {
                let _ = tx.unbounded_send(msg);
            }
        });
    }
    let (tray_tx, mut tray_rx) = futures::channel::mpsc::unbounded::<leaf_sys::tray::TrayEvent>();
    leaf_sys::tray::set_handler(move |e| {
        let _ = tray_tx.unbounded_send(e);
    });

    // (leaf-look opens on the card: the fast start is for the file manager's own window only, see `fast_start::before_app`)
    crate::fast_start::before_app(false);
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        // leaf'ın ayarları: yalnız dil, tema, tarih biçimi için okunur, asla yazılmaz
        cx.set_global(crate::settings::Settings::load());
        if !leaf_sys::encoding::user_locale_is_turkish() {
            rf_core::textload::set_locale_hint(None);
        }
        crate::settings::apply_component_theme(cx);
        cx.set_global(LookSettings::load());
        sync_tray(cx);
        // önizleme penceresi kapanınca leaf-look çalışmayı sürdürür (arka planda bekler)
        cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
        cx.on_window_closed(|cx, _| {
            if !LookManager::is_visible(cx) {
                std::thread::spawn(|| {
                    let _ = leaf_sys::single_instance::send_to(&leaf_sys::single_instance::instance_name(), &ToApp::LookClosed.encode());
                });
            }
        })
        .detach();
        super::system::sync(cx);
        cx.observe_global::<LookSettings>(|cx| {
            super::system::sync(cx);
            sync_tray(cx);
        })
        .detach();
        handle(first.clone(), cx);
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            while let Some(m) = rx.next().await {
                cx.update(|cx| handle(m, cx));
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            while let Some(e) = tray_rx.next().await {
                match e {
                    leaf_sys::tray::TrayEvent::Quit => cx.update(|cx| handle(Msg::Quit, cx)),
                    _ => open_settings(),
                }
            }
        })
        .detach();
        drop(tx);
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::parse_args;
    use crate::look::ShowOpts;
    use crate::look::ipc::Msg;

    #[test]
    fn launch_arguments() {
        assert_eq!(parse_args(&["--background"]), Msg::Wake);
        assert_eq!(parse_args(&[]), Msg::Wake);
        let m = Msg::Toggle(PathBuf::from(r"C:\a.jpg"));
        assert_eq!(parse_args(&["--msg", &m.encode()]), m);
        assert_eq!(parse_args(&["--look", r"C:\x.mp4", "top"]), Msg::Show(PathBuf::from(r"C:\x.mp4"), ShowOpts { topmost: true, pin: false }));
        assert_eq!(parse_args(&[r"C:\y.png"]), Msg::Show(PathBuf::from(r"C:\y.png"), ShowOpts::default()));
    }
}
