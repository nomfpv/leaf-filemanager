//! The agent layer (PLAN F2, D2, D11): what coding agents on this PC are doing, from `leaf-agents`. This file keeps the list fresh and
//! answers the questions the rest of the app asks (is an agent working in this folder? how many are running?). The Agents page is
//! `agents_view`.
//!
//! Everything is behind `Settings::ai_layer`: off, nothing is read, no thread or timer runs and every question here answers "no".
//! Refreshed when the agents' folders change (watched, at most every 2 s) and at a slow tick (10 s while a session is open, 30 s
//! otherwise): the tick finds programs that start or stop without touching a file. With leaf not in front the tick is 60 s and
//! 120 s, with no window there is none; coming to the front looks at once when the last look is older than the front tick.
//! Prompt text is only held for the Agents page.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui_kit::*;
use leaf_agents::{Session, State, folder_key};

use crate::settings::Settings;
use crate::t;

/// How long ago a session may have been touched to be listed.
const RECENT: Duration = Duration::from_secs(3 * 24 * 3600);
const MAX_SESSIONS: usize = 200;
const TICK_OPEN: Duration = Duration::from_secs(10);
const TICK_QUIET: Duration = Duration::from_secs(30);
/// The same while another program is in front.
const TICK_OPEN_BEHIND: Duration = Duration::from_secs(60);
const TICK_QUIET_BEHIND: Duration = Duration::from_secs(120);

/// How old a look may get before the next one; `None`: no tick at all (no window to show anything in).
fn look_after(any_open: bool, in_front: bool, windows: bool) -> Option<Duration> {
    if !windows {
        return None;
    }
    Some(match (any_open, in_front) {
        (true, true) => TICK_OPEN,
        (false, true) => TICK_QUIET,
        (true, false) => TICK_OPEN_BEHIND,
        (false, false) => TICK_QUIET_BEHIND,
    })
}

#[derive(Default)]
pub struct AgentsState {
    sessions: Arc<Vec<Session>>,
    /// Folder key -> the state worth showing (Running over Waiting), for sessions that are running or waiting.
    active: HashMap<String, State>,
    /// Bumped to stop the loop that runs (a switch off, a new start).
    generation: u64,
    running: bool,
    _watch: Option<leaf_agents::Watch>,
    /// Wakes the loop to think about its tick again.
    front: Option<futures::channel::mpsc::UnboundedSender<()>>,
}

impl Global for AgentsState {}

pub fn init(cx: &mut App) {
    cx.set_global(AgentsState::default());
    apply(cx);
}

/// Check scripts: looks at the agents' folders again at once (after `demo agents` wrote its sessions).
pub fn restart(cx: &mut App) {
    if cx.try_global::<AgentsState>().is_none() {
        return;
    }
    cx.update_global::<AgentsState, _>(|s, _| s.running = false);
    apply(cx);
}

fn on(cx: &App) -> bool {
    cx.try_global::<Settings>().is_some_and(|s| s.ai_layer)
}

/// A window of leaf came to the front: what is shown may be as old as the slow tick behind allows, so it is looked at again.
pub fn came_to_front(cx: &App) {
    if let Some(tx) = cx.try_global::<AgentsState>().and_then(|s| s.front.as_ref()) {
        let _ = tx.unbounded_send(());
    }
}

/// Starts or stops the layer to match the setting. Cheap when nothing changed.
pub fn apply(cx: &mut App) {
    if cx.try_global::<AgentsState>().is_none() {
        return;
    }
    // (a test copy does not read the agents' folders, unless a check asks for it: `LEAF_CHECK_AGENTS`, with a throwaway `CLAUDE_CONFIG_DIR`)
    let want = on(cx) && (std::env::var_os("LEAF_MULTI_INSTANCE").is_none() || std::env::var_os("LEAF_CHECK_AGENTS").is_some());
    let running = cx.global::<AgentsState>().running;
    if want == running {
        return;
    }
    if !want {
        cx.update_global::<AgentsState, _>(|s, _| {
            s.generation += 1;
            *s = AgentsState { generation: s.generation, ..AgentsState::default() };
        });
        crate::agent_usage::clear(cx);
        cx.refresh_windows();
        return;
    }
    let generation = cx.update_global::<AgentsState, _>(|s, _| {
        s.generation += 1;
        s.running = true;
        s.generation
    });
    let adapters: Arc<Vec<Box<dyn leaf_agents::Adapter>>> = Arc::new(leaf_agents::adapters());
    let roots: Vec<_> = adapters.iter().flat_map(|a| a.watch_roots()).collect();
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
    // (kept by the loop: with no folder to watch the watch's sender is dropped at once, and a closed channel would answer every wait
    // at once, so the loop would scan without end)
    let keep = tx.clone();
    let watch = leaf_agents::Watch::start(&roots, move || {
        let _ = tx.unbounded_send(());
    });
    let (front_tx, mut front_rx) = futures::channel::mpsc::unbounded::<()>();
    cx.update_global::<AgentsState, _>(|s, _| {
        s._watch = watch;
        s.front = Some(front_tx);
    });
    cx.spawn(async move |cx| {
        let _keep = keep;
        loop {
            let a = adapters.clone();
            let got = cx.background_executor().spawn(async move { leaf_agents::snapshot(&a, RECENT, MAX_SESSIONS) }).await;
            let alive = cx.update(|cx| {
                if cx.try_global::<AgentsState>().is_none_or(|s| s.generation != generation) {
                    return None;
                }
                let any_open = got.iter().any(|s| s.state.is_live());
                if *cx.global::<AgentsState>().sessions != got {
                    cx.update_global::<AgentsState, _>(|s, _| {
                        s.active = active_map(&got);
                        s.sessions = Arc::new(got);
                    });
                    crate::agent_usage::update(cx);
                    cx.refresh_windows();
                }
                Some(any_open)
            });
            let Some(any_open) = alive else { return };
            // the next look: a change in the agents' folders, or the slow tick
            let looked = Instant::now();
            loop {
                let (in_front, windows) = cx.update(|cx| (cx.active_window().is_some(), !cx.windows().is_empty()));
                let left = look_after(any_open, in_front, windows).map(|every| every.saturating_sub(looked.elapsed()));
                if left.is_some_and(|l| l.is_zero()) {
                    break;
                }
                let timer = cx.background_executor().timer(left.unwrap_or(Duration::from_secs(24 * 3600)));
                let woken = futures::future::select(rx.next(), front_rx.next());
                match futures::future::select(woken, Box::pin(timer)).await {
                    // (a change in the folders: look at once)
                    futures::future::Either::Left((futures::future::Either::Left((Some(()), _)), _)) => break,
                    // (the switch went off: both senders are gone)
                    futures::future::Either::Left((futures::future::Either::Right((None, _)), _)) => return,
                    // (leaf came to the front, or the time is up: asked again above)
                    _ => {}
                }
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tick_tests {
    use super::{TICK_OPEN, TICK_QUIET, look_after};

    #[test]
    fn the_tick_is_slower_behind_and_stops_without_a_window() {
        for open in [true, false] {
            assert!(look_after(open, false, true) > look_after(open, true, true));
            assert_eq!(look_after(open, true, false), None);
        }
        assert_eq!(look_after(true, true, true), Some(TICK_OPEN));
        assert_eq!(look_after(false, true, true), Some(TICK_QUIET));
    }
}

fn active_map(sessions: &[Session]) -> HashMap<String, State> {
    let mut m: HashMap<String, State> = HashMap::new();
    for s in sessions.iter().filter(|s| s.state.is_active()) {
        let e = m.entry(folder_key(&s.folder)).or_insert(s.state);
        *e = (*e).min(s.state);
    }
    m
}

/// All sessions now (newest first); empty while the layer is off.
pub fn sessions(cx: &App) -> Arc<Vec<Session>> {
    cx.try_global::<AgentsState>().map(|s| s.sessions.clone()).unwrap_or_default()
}

/// Some session is running or waiting.
pub fn any_active(cx: &App) -> bool {
    cx.try_global::<AgentsState>().is_some_and(|s| !s.active.is_empty())
}

/// A running or waiting session works exactly in this folder (the dot on its row).
pub fn folder_state(cx: &App, dir: &Path) -> Option<State> {
    let s = cx.try_global::<AgentsState>().filter(|s| !s.active.is_empty())?;
    s.active.get(&folder_key(dir)).copied()
}

/// A running or waiting session works in this folder or in one inside it (the dot on a tab that shows the folder or one of its subfolders).
pub fn tab_state(cx: &App, dir: &Path) -> Option<State> {
    let s = cx.try_global::<AgentsState>().filter(|s| !s.active.is_empty())?;
    let key = folder_key(dir);
    s.active.iter().filter(|(k, _)| key == **k || key.strip_prefix(k.as_str()).is_some_and(|rest| rest.starts_with('/'))).map(|(_, st)| *st).min()
}

/// The status-bar line ("2 agents running"), `None` when no session is running or waiting.
pub fn status_line(cx: &App) -> Option<String> {
    let s = cx.try_global::<AgentsState>().filter(|s| !s.active.is_empty())?;
    let running = s.sessions.iter().filter(|x| x.state == State::Running).count();
    let waiting = s.sessions.iter().filter(|x| x.state == State::Waiting).count();
    let agents = |n: usize| if n == 1 { t!("agent") } else { t!("agents") };
    Some(match (running, waiting) {
        (0, 0) => return None,
        (r, 0) => format!("{r} {} {}", agents(r), t!("running")),
        (0, w) => format!("{w} {} {}", agents(w), t!("waiting for you")),
        (r, w) => format!("{r} {} {}, {w} {}", agents(r), t!("running"), t!("waiting for you")),
    })
}

/// "just now", "5 min ago", "3 h ago", "2 d ago".
pub fn ago(ms: i64) -> String {
    let secs = ((std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64) - ms) / 1000).max(0);
    match secs {
        0..=19 => t!("just now").to_string(),
        20..=3599 => format!("{} {}", (secs / 60).max(1), t!("min ago")),
        3600..=86399 => format!("{} {}", secs / 3600, t!("h ago")),
        _ => format!("{} {}", secs / 86400, t!("d ago")),
    }
}

/// The colour of a state's dot, from the theme: working is the success colour, waiting for the user the warning colour, the rest quiet.
pub fn state_color(state: State, p: &crate::theme::Palette) -> Hsla {
    match state {
        State::Running => p.success,
        State::Waiting => p.warning,
        State::Idle => p.text_tertiary,
        State::Ended => p.text_disabled,
    }
}

pub fn state_text(state: State) -> &'static str {
    match state {
        State::Running => t!("Running"),
        State::Waiting => t!("Waiting for you"),
        State::Idle => t!("Idle"),
        State::Ended => t!("Ended"),
    }
}

/// The agent's program has a way to resume this session (F4).
pub fn can_resume(s: &Session) -> bool {
    leaf_agents::adapters().iter().find(|a| a.id() == s.agent).is_some_and(|a| a.resume(&s.id).is_some())
}

/// "Resume in terminal": the agent's resume command in the session's folder, in the terminal of the settings. The session id goes
/// to the program as one argument, never as text typed into a shell.
pub fn resume(s: &Session, cx: &App) {
    let Some((program, args)) = leaf_agents::adapters().iter().find(|a| a.id() == s.agent).and_then(|a| a.resume(&s.id)) else { return };
    let kind = cx.global::<Settings>().terminal;
    let folder = s.folder.clone();
    std::thread::spawn(move || {
        let Some(dir) = crate::terminal::target(&folder) else { return };
        let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
        if let Err(e) = leaf_sys::shell::open_terminal_running(kind, &dir, std::path::Path::new(program), &args, &[]) {
            log::warn!("resume: {e:#}");
        }
    });
}

/// A session of the list works in this folder or in one above `path`: the file is inside a project that has sessions.
pub fn in_project_with_sessions(cx: &App, path: &Path) -> bool {
    let Some(s) = cx.try_global::<AgentsState>().filter(|s| !s.sessions.is_empty()) else { return false };
    let key = folder_key(path);
    s.sessions.iter().any(|x| {
        let f = folder_key(&x.folder);
        key.strip_prefix(f.as_str()).is_some_and(|rest| rest.starts_with('/'))
    })
}

/// The last activity (ms) of every session whose folder is `dir` or one above it: the sessions that could have changed a file in `dir`.
/// Empty while the layer is off or no session works there; a quick check first so a folder without sessions costs nothing per row.
pub fn sessions_over(cx: &App, dir: &Path) -> Vec<(i64, State)> {
    let Some(s) = cx.try_global::<AgentsState>().filter(|s| !s.sessions.is_empty()) else { return Vec::new() };
    let key = folder_key(dir);
    s.sessions
        .iter()
        .filter(|x| {
            let f = folder_key(&x.folder);
            key == f || key.strip_prefix(f.as_str()).is_some_and(|rest| rest.starts_with('/'))
        })
        .map(|x| (x.last_activity_ms, x.state))
        .collect()
}
