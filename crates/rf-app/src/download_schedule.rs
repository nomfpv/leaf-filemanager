//! The download queue's schedule and what leaf does when the queue is done: a window of time (start, stop, weekdays) outside of which
//! the queue does not run (waiting downloads wait, running ones are paused and carry on when the window opens again), and then
//! nothing / close leaf / sleep / shut down. Sleep and shut down give a 60 s notice that can be cancelled.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::*;

use crate::prompt::{self, Button, Kind};
use crate::settings::{Settings, WhenDone};
use crate::t;

/// Seconds of notice before the PC sleeps or shuts down.
const NOTICE_SECS: u64 = 60;

/// Whether `minute` (after midnight) of weekday `weekday` (0 = Monday) is inside the window that starts at `start` on the days in
/// the bit mask `days` and stops at `stop` (a stop before the start is after midnight, on the next day; equal: the whole day).
pub fn in_window(start: u16, stop: u16, days: u8, weekday: u32, minute: u16) -> bool {
    let on = |d: u32| days >> (d % 7) & 1 == 1;
    if start == stop {
        on(weekday)
    } else if start < stop {
        on(weekday) && minute >= start && minute < stop
    } else {
        (on(weekday) && minute >= start) || (on(weekday + 6) && minute < stop)
    }
}

fn open_now(s: &Settings) -> bool {
    if !s.download_schedule {
        return true;
    }
    use chrono::{Datelike, Timelike};
    let now = chrono::Local::now();
    in_window(s.download_schedule_start, s.download_schedule_stop, s.download_schedule_days, now.weekday().num_days_from_monday(), (now.hour() * 60 + now.minute()) as u16)
}

static LAST_OPEN: Mutex<Option<bool>> = Mutex::new(None);
static HAD_WORK: AtomicBool = AtomicBool::new(false);
static FINISHED_ONE: AtomicBool = AtomicBool::new(false);

/// A download was started (the queue has work, whether or not a tick sees it while it runs).
pub fn note_started() {
    HAD_WORK.store(true, Ordering::Relaxed);
}

/// A download finished: the queue running dry afterwards counts as "done" (cancelling everything does not).
pub fn note_finished() {
    FINISHED_ONE.store(true, Ordering::Relaxed);
}

/// Looks at the schedule and the queue every 5 seconds, for as long as leaf runs.
/// Whether the timer is running.
static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The jobs without a gate of their own (videos, torrents): their pause switch, and whether the schedule set it.
static FOLLOWERS: Mutex<Vec<(Arc<AtomicBool>, bool)>> = Mutex::new(Vec::new());

/// A job's place in [`FOLLOWERS`], given up when dropped.
pub struct Followed(Arc<AtomicBool>);

impl Drop for Followed {
    fn drop(&mut self) {
        FOLLOWERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(f, _)| !Arc::ptr_eq(f, &self.0));
    }
}

/// Pauses the job whose switch is `paused` while the schedule has the queue closed, from now on.
pub fn follow(paused: &Arc<AtomicBool>) -> Followed {
    let mut all = FOLLOWERS.lock().unwrap_or_else(|e| e.into_inner());
    // (one that is paused already stays the user's pause)
    let by_schedule = !leaf_download::queue::is_open() && !paused.swap(true, Ordering::Relaxed);
    all.push((paused.clone(), by_schedule));
    Followed(paused.clone())
}

/// As for the downloads: closing pauses what runs, opening resumes what the schedule paused.
fn gate_followers(open: bool) {
    for (paused, by_schedule) in FOLLOWERS.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
        if !open {
            *by_schedule |= !paused.swap(true, Ordering::Relaxed);
        } else if std::mem::take(by_schedule) {
            paused.store(false, Ordering::Relaxed);
        }
    }
}

pub fn start(cx: &mut App) {
    // (the downloads module off: no timer; `modules::changed` starts it when the module is turned on)
    if !crate::modules::enabled(cx, crate::modules::Module::Downloads) || RUNNING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    tick(cx);
    cx.spawn(async move |cx| {
        loop {
            if !cx.update(|cx| crate::modules::enabled(cx, crate::modules::Module::Downloads)) {
                RUNNING.store(false, std::sync::atomic::Ordering::Release);
                break;
            }
            let _ = cx.update(tick);
            cx.background_executor().timer(Duration::from_secs(5)).await;
        }
    })
    .detach();
}

fn tick(cx: &mut App) {
    let s = cx.global::<Settings>();
    let (open, when) = (open_now(s), s.download_when_done);
    {
        let mut last = LAST_OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if *last != Some(open) {
            *last = Some(open);
            crate::downloads::schedule_gate(open);
            crate::usenet::schedule_gate(open);
            gate_followers(open);
        }
    }
    // (empty: it is "done" when something was started and one of them finished; otherwise the mark is dropped, so a download
    // cancelled later is never taken for the end of a queue)
    if crate::downloads::live_count() + crate::usenet::live_count() + crate::torrent::live_count() + crate::videodl::live_count() == 0 {
        let started = HAD_WORK.swap(false, Ordering::Relaxed);
        if FINISHED_ONE.swap(false, Ordering::Relaxed) && started {
            done(when, cx);
        }
    }
}

fn done(when: WhenDone, cx: &mut App) {
    match when {
        WhenDone::Nothing => {}
        WhenDone::Close => cx.quit(),
        WhenDone::Sleep => countdown(leaf_sys::power::Action::Sleep, cx),
        WhenDone::Shutdown => countdown(leaf_sys::power::Action::Shutdown, cx),
    }
}

/// Which actions this system can do.
pub fn available(when: WhenDone) -> bool {
    match when {
        WhenDone::Sleep => leaf_sys::power::available(leaf_sys::power::Action::Sleep),
        WhenDone::Shutdown => leaf_sys::power::available(leaf_sys::power::Action::Shutdown),
        _ => true,
    }
}

/// What the countdown does next. `state`: 0 = counting, 1 = "now" was pressed, 2 = cancelled; `own_open`: the countdown's own dialog
/// is the one on screen (any other dialog replaced it, or Esc closed it: not open); `due`: the 60 s are over.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    Go,
    Cancel,
}

fn step(state: u8, own_open: bool, due: bool) -> Step {
    match state {
        1 => Step::Go,
        2 => Step::Cancel,
        _ if !own_open => Step::Cancel,
        _ if due => Step::Go,
        _ => Step::Wait,
    }
}

static COUNTING: AtomicBool = AtomicBool::new(false);

/// How often the countdown looks at itself.
const TICK: Duration = Duration::from_millis(500);
/// The ticks the notice has to be on screen before the PC may sleep or shut down. Counted rather than read off the clock: time in
/// which leaf did not run (the PC asleep) is not time the notice was seen.
const NOTICE_TICKS: u64 = NOTICE_SECS * 2;

/// Whether a sleep or shut down notice is due or running: leaf must not end before it was seen, even with no window left.
pub fn notice_pending(cx: &App) -> bool {
    notice_due(COUNTING.load(Ordering::Relaxed), RUNNING.load(Ordering::Relaxed), HAD_WORK.load(Ordering::Relaxed) && FINISHED_ONE.load(Ordering::Relaxed), cx.global::<Settings>().download_when_done)
}

/// `counting`: the notice is up; `timer`: the queue is being watched; `marked`: a download was started and one finished.
fn notice_due(counting: bool, timer: bool, marked: bool, when: WhenDone) -> bool {
    counting || (timer && marked && matches!(when, WhenDone::Sleep | WhenDone::Shutdown))
}

/// Why the countdown stands still: nobody can see the notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unseen {
    FullScreen,
    Minimized,
}

/// `None`: the notice can be seen, this tick counts. `full_screen`: a program has the screen to itself (leaf itself does not count).
fn unseen(full_screen: bool, leaf_in_front: bool, minimized: bool) -> Option<Unseen> {
    if full_screen && !leaf_in_front {
        Some(Unseen::FullScreen)
    } else if minimized {
        Some(Unseen::Minimized)
    } else {
        None
    }
}

/// The notice: a dialog that counts down and can be cancelled (or left with Esc, which cancels too); then the PC does it. It is shown
/// when no other dialog is open (it waits its turn), and only its own dialog counts: if something else takes the place on screen, the
/// PC is left as it is. With no window open, one is opened for it. The time runs only while the notice can be seen, and the focus is
/// not taken from a full-screen program.
fn countdown(action: leaf_sys::power::Action, cx: &mut App) {
    if COUNTING.swap(true, Ordering::Relaxed) {
        return;
    }
    let sleep = action == leaf_sys::power::Action::Sleep;
    leaf_sys::tray::notify(
        if sleep { t!("Sleep") } else { t!("Shut down") },
        if sleep { t!("The downloads are done. This PC goes to sleep in 60 seconds") } else { t!("The downloads are done. This PC shuts down in 60 seconds") },
    );
    let state = Rc::new(Cell::new(0u8));
    let seen = Rc::new(Cell::new(0u64));
    let why = Rc::new(Cell::new(None::<Unseen>));
    let was_quitting = crate::background::quitting();
    cx.spawn(async move |cx| {
        let mut shown: Option<(AnyWindowHandle, Entity<prompt::DialogView>)> = None;
        let mut raised = false;
        loop {
            cx.background_executor().timer(TICK).await;
            let Some((w, own)) = shown.clone() else {
                // ("Exit" while the notice waits for a full-screen program to end: nothing is left to cancel it in)
                if !was_quitting && crate::background::quitting() {
                    break;
                }
                match cx.update(|cx| put_up(sleep, &state, &seen, &why, cx)) {
                    Ok(d) => shown = d,
                    Err(()) => {
                        log::warn!("downloads done: no window to ask in, the PC is left as it is");
                        break;
                    }
                }
                continue;
            };
            let looked = w.update(cx, |_, window, cx| {
                let hidden = unseen(leaf_sys::window::covered_by_full_screen(), leaf_sys::window::app_in_front(), leaf_sys::window::is_minimized(crate::platform::hwnd_of(window)));
                // brought forward once, as soon as that takes the focus from no full-screen program
                if !raised && hidden != Some(Unseen::FullScreen) {
                    window.activate_window();
                    raised = true;
                }
                (prompt::current(window, cx).is_some_and(|c| c == own), hidden)
            });
            let Ok((own_open, hidden)) = looked else { break };
            why.set(hidden);
            if hidden.is_none() {
                seen.set(seen.get() + 1);
            }
            match step(state.get(), own_open, seen.get() >= NOTICE_TICKS) {
                Step::Go => {
                    let _ = w.update(cx, |_, window, cx| {
                        if prompt::current(window, cx).is_some_and(|c| c == own) {
                            prompt::close(window, cx);
                        }
                    });
                    if let Err(e) = leaf_sys::power::run(action) {
                        log::warn!("downloads done: {e}");
                    }
                    break;
                }
                Step::Cancel => break,
                Step::Wait => {
                    let _ = cx.update(|cx| cx.refresh_windows());
                }
            }
        }
        COUNTING.store(false, Ordering::Relaxed);
    })
    .detach();
}

/// Shows the notice in a main window. `Ok(None)`: not yet (another dialog is open, or a window would have to be opened over a
/// full-screen program); `Err`: no window can be made.
#[allow(clippy::type_complexity)]
fn put_up(sleep: bool, state: &Rc<Cell<u8>>, seen: &Rc<Cell<u64>>, why: &Rc<Cell<Option<Unseen>>>, cx: &mut App) -> Result<Option<(AnyWindowHandle, Entity<prompt::DialogView>)>, ()> {
    // (a main window only: a menu or the preview draws no dialog)
    let main = crate::workspace::main_windows(cx);
    let active = cx.active_window().map(|w| w.window_id());
    let w = match main.iter().find(|w| Some(w.window_id()) == active).or_else(|| main.first()) {
        Some(w) => *w,
        None => {
            // (a new window takes the focus)
            if leaf_sys::window::covered_by_full_screen() {
                return Ok(None);
            }
            crate::open_main_window(None, None, None, cx);
            crate::workspace::main_windows(cx).into_iter().next().ok_or(())?
        }
    };
    let (state, seen, why) = (state.clone(), seen.clone(), why.clone());
    let own = w.update(cx, |_, window, cx| {
        if prompt::current(window, cx).is_some() {
            return None;
        }
        let live: Rc<dyn Fn() -> String> = Rc::new(move || {
            let left = NOTICE_TICKS.saturating_sub(seen.get()).div_ceil(2);
            let text = format!("{} {left} {}", if sleep { t!("The downloads are done. This PC goes to sleep in") } else { t!("The downloads are done. This PC shuts down in") }, t!("seconds."));
            match why.get() {
                Some(Unseen::FullScreen) => format!("{text}\n{}", t!("The time waits while another program fills the screen.")),
                Some(Unseen::Minimized) => format!("{text}\n{}", t!("The time waits while this window is minimized.")),
                None => text,
            }
        });
        let (now, stop) = (state.clone(), state.clone());
        let buttons = vec![
            Button::new(if sleep { t!("Sleep now") } else { t!("Shut down now") }, Kind::Primary, move |_, _, _| {
                now.set(1);
                Ok(())
            }),
            Button::new(t!("Cancel"), Kind::Normal, move |_, _, _| {
                stop.set(2);
                Ok(())
            }),
        ];
        prompt::show_live(if sleep { t!("Sleep") } else { t!("Shut down") }, live, Vec::new(), buttons, window, cx);
        prompt::current(window, cx)
    });
    Ok(own.ok().flatten().map(|own| (w, own)))
}

#[cfg(test)]
mod tests {
    use super::{Step, Unseen, WhenDone, notice_due, step, unseen};

    #[test]
    fn the_time_runs_only_while_the_notice_can_be_seen() {
        assert_eq!(unseen(false, false, false), None);
        assert_eq!(unseen(true, false, false), Some(Unseen::FullScreen));
        // leaf itself in full screen shows its own notice
        assert_eq!(unseen(true, true, false), None);
        assert_eq!(unseen(false, false, true), Some(Unseen::Minimized));
    }

    #[test]
    fn leaf_waits_for_a_notice_that_is_still_to_come() {
        // the queue just ran dry: stay until the notice was seen
        assert!(notice_due(false, true, true, WhenDone::Shutdown));
        assert!(notice_due(true, false, false, WhenDone::Sleep));
        // nothing to announce: no reason to stay
        assert!(!notice_due(false, true, true, WhenDone::Close));
        assert!(!notice_due(false, true, false, WhenDone::Sleep));
        assert!(!notice_due(false, false, true, WhenDone::Sleep));
    }

    #[test]
    fn only_the_countdowns_own_dialog_counts() {
        // another dialog took its place: no shutdown, even when the time is up
        assert_eq!(step(0, false, true), Step::Cancel);
        assert_eq!(step(0, false, false), Step::Cancel);
        // its own dialog, time up: go; before: wait
        assert_eq!(step(0, true, true), Step::Go);
        assert_eq!(step(0, true, false), Step::Wait);
        assert_eq!(step(2, true, true), Step::Cancel);
    }
}
