//! The warm-ups of a start (Quick search's lists, the look process, the name index): after the first window has been quiet for a
//! few seconds, one after the other, at low priority, so that none competes with the start or with the first thing the user does.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A window that was not drawn for this long (and was first drawn at least this long ago) counts as quiet.
const QUIET: Duration = Duration::from_secs(3);
/// With no window at all (started for the background or the quick search) the warm-ups do not wait longer than this.
const NO_WINDOW: Duration = Duration::from_secs(8);
/// A window that never comes to rest (a blinking caret, a running copy) does not put them off for longer than this.
const LATEST: Duration = Duration::from_secs(30);

/// (first, latest) drawing of a window.
static DRAWN: Mutex<Option<(Instant, Instant)>> = Mutex::new(None);
type Job = (u8, Box<dyn FnOnce() + Send>);
static QUEUE: Mutex<(Vec<Job>, bool)> = Mutex::new((Vec::new(), false));

/// A window was drawn (called by every drawing: cheap).
pub fn frame_drawn() {
    let now = Instant::now();
    let mut d = DRAWN.lock().unwrap_or_else(|e| e.into_inner());
    *d = Some((d.map_or(now, |(first, _)| first), now));
}

/// `waited` since the warm-ups were asked for; `drawn`: how long ago a window was first and last drawn.
fn due(waited: Duration, drawn: Option<(Duration, Duration)>) -> bool {
    match drawn {
        None => waited >= NO_WINDOW,
        Some((first, last)) => (first >= QUIET && last >= QUIET) || waited >= LATEST,
    }
}

/// Runs `job` when the start is over; the lowest `rank` first.
pub fn when_quiet(rank: u8, job: impl FnOnce() + Send + 'static) {
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    q.0.push((rank, Box::new(job)));
    if !std::mem::replace(&mut q.1, true) && std::thread::Builder::new().name("warm-up".into()).spawn(run).is_err() {
        q.1 = false;
    }
}

fn run() {
    leaf_sys::process::lower_priority();
    let asked = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let drawn = DRAWN.lock().unwrap_or_else(|e| e.into_inner()).map(|(first, last)| (first.elapsed(), last.elapsed()));
        if !due(asked.elapsed(), drawn) {
            continue;
        }
        let job = {
            let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let next = (0..q.0.len()).min_by_key(|&i| q.0[i].0);
            if next.is_none() {
                q.1 = false;
            }
            next.map(|i| q.0.remove(i).1)
        };
        let Some(job) = job else { return };
        job();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_ups_wait_for_a_quiet_window_but_not_for_ever() {
        let s = Duration::from_secs;
        assert!(!due(s(2), Some((s(2), s(2)))));
        assert!(!due(s(10), Some((s(10), s(1)))), "still being drawn");
        assert!(due(s(4), Some((s(4), s(3)))));
        assert!(due(s(30), Some((s(30), s(0)))));
        assert!(!due(s(7), None));
        assert!(due(s(8), None));
    }
}
