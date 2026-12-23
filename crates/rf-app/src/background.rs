//! Running in the background (tray icon after the last window closes) and notifications for
//! long operations — Files' "leave app running in the background" and its toasts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::*;

use crate::status_center::{OpPhase, Ops};
use crate::t;

/// Set while "Quit" from the tray closes the windows (so closing them really exits).
static QUITTING: AtomicBool = AtomicBool::new(false);
static TRAY_ON: AtomicBool = AtomicBool::new(false);

/// Operations shorter than this never notify.
const NOTIFY_AFTER: Duration = Duration::from_secs(10);

pub fn quitting() -> bool {
    QUITTING.load(Ordering::Relaxed)
}

/// leaf stays after all: a window was opened while the quit waited for running work. Closing it leaves leaf in the tray again.
pub fn stays() {
    QUITTING.store(false, Ordering::Relaxed);
}

fn labels() -> leaf_sys::tray::Labels {
    leaf_sys::tray::Labels {
        tooltip: "leaf".into(),
        open: t!("Open leaf").into(),
        new_window: t!("New window").into(),
        settings: t!("Settings").into(),
        quit: t!("Exit").into(),
    }
}

/// Bu süreç leaf-look: leaf'ın bildirim alanı simgesi gösterilmez (leaf-look'un kendisi var).
pub static LOOK_PROCESS: AtomicBool = AtomicBool::new(false);

/// This process is the dock (`leaf --dock`): a side process like leaf-look, so it owns no tray icon, no name index and no
/// hotkey, and does not start or stop the dock itself.
pub static DOCK_PROCESS: AtomicBool = AtomicBool::new(false);

/// A process that only helps the main leaf (leaf-look, the dock) and must leave the machine-wide things to it.
pub fn side_process() -> bool {
    LOOK_PROCESS.load(Ordering::Relaxed) || DOCK_PROCESS.load(Ordering::Relaxed)
}

/// Settings changed: the tray icon is there exactly while background mode is on.
pub fn sync_tray(on: bool) {
    if side_process() {
        return;
    }
    if TRAY_ON.swap(on, Ordering::Relaxed) == on {
        return;
    }
    if on {
        leaf_sys::tray::show(labels());
    } else {
        leaf_sys::tray::hide();
    }
    // One icon in the notification area: while ours is there, leaf-look leaves its own out
    // (it reads this setting when told to reload; see look::app::tray_wanted).
    crate::look::ipc::send(crate::look::ipc::Msg::Reload, false);
}

/// The icon's tip while leaf works with no window: the first job, and how many more run.
pub fn working_tip(titles: &[String]) -> Option<String> {
    let first = titles.first()?;
    Some(match titles.len() {
        1 => format!("leaf: {first}"),
        n => format!("leaf (+{}): {first}", n - 1),
    })
}

/// The icon's tip while leaf stays only to show the sleep or shut down notice.
pub fn notice_tip() -> String {
    t!("leaf: waiting to say that the downloads are done").to_string()
}

/// leaf has no window but still works: the icon is there until the work is done, whatever the background setting says.
pub fn show_working(tip: &str) {
    if !side_process() {
        leaf_sys::tray::show(leaf_sys::tray::Labels { tooltip: tip.into(), ..labels() });
    }
}

/// Said once when the last window closes on running work; also where there is no notification area.
pub fn say_working(job: &str) {
    if !side_process() {
        leaf_sys::tray::notify(t!("leaf is still working"), &format!("{job}\n{}", t!("leaf finishes this, then ends.")));
    }
}

/// The work is over, or a window is back: the icon as the background setting has it.
pub fn end_working() {
    if side_process() {
        return;
    }
    if TRAY_ON.load(Ordering::Relaxed) {
        leaf_sys::tray::show(labels());
    } else {
        leaf_sys::tray::hide();
    }
}

/// Routes tray clicks to the app (call once at startup).
pub fn init(cx: &mut App) {
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<leaf_sys::tray::TrayEvent>();
    leaf_sys::tray::set_handler(move |e| {
        let _ = tx.unbounded_send(e);
    });
    cx.spawn(async move |cx| {
        use futures::StreamExt;
        while let Some(e) = rx.next().await {
            cx.update(|cx| on_tray(e, cx));
        }
    })
    .detach();
}

fn on_tray(e: leaf_sys::tray::TrayEvent, cx: &mut App) {
    use leaf_sys::tray::TrayEvent;
    match e {
        TrayEvent::Open => {
            // bring an open main window forward (not whichever window comes first: that can be a pop-up), or open one (restoring
            // the last session)
            let last_used = crate::workspace::windows_by_use(cx).into_iter().next();
            match last_used {
                Some((w, _)) => {
                    let _ = w.update(cx, |_, window, _| window.activate_window());
                }
                None => crate::open_main_window(None, None, None, cx),
            }
        }
        TrayEvent::NewWindow => crate::open_main_window(Some(rf_core::Location::Home), None, None, cx),
        TrayEvent::Settings => {
            crate::workspace::show_settings(cx);
        }
        TrayEvent::Quit => {
            QUITTING.store(true, Ordering::Relaxed);
            crate::workspace::save_all_sessions(cx);
            let windows = cx.windows();
            if !crate::workspace::any_main_window(cx) {
                crate::quit_when_idle(cx);
            }
            for w in windows {
                let _ = w.update(cx, |_, window, _| window.remove_window());
            }
        }
    }
}

/// An operation ended: notify when it was long and leaf is not in front.
pub fn op_finished(ops: &Entity<Ops>, id: u64, cx: &mut App) {
    if !cx.global::<crate::settings::Settings>().notify_long_ops {
        return;
    }
    let Some((title, phase, took)) = ops.read(cx).summary(id) else { return };
    if took < NOTIFY_AFTER || leaf_sys::window::app_in_front() {
        return;
    }
    let (head, body) = match phase {
        OpPhase::Done => (t!("Operation finished"), title),
        OpPhase::Failed(e) => (t!("Operation failed"), format!("{title}\n{e}")),
        OpPhase::Cancelled | OpPhase::Running => return,
    };
    leaf_sys::tray::notify(head, &body);
}
