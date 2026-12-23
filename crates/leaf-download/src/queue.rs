//! The queue: at most `max` downloads run at once, the others wait in the order they were started.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

struct Q {
    running: usize,
    waiting: VecDeque<u64>,
    next: u64,
}

static QUEUE: Mutex<Q> = Mutex::new(Q { running: 0, waiting: VecDeque::new(), next: 0 });
static CHANGED: Condvar = Condvar::new();
/// Closed (by the queue's schedule): nobody gets a turn until it is opened again.
static CLOSED: AtomicBool = AtomicBool::new(false);

/// Opens or closes the queue: while it is closed the downloads that wait stay waiting (the ones running are the caller's to pause).
pub fn set_open(open: bool) {
    CLOSED.store(!open, Ordering::Relaxed);
    CHANGED.notify_all();
}

pub fn is_open() -> bool {
    !CLOSED.load(Ordering::Relaxed)
}

/// A running place; given back when dropped.
pub struct Turn(());

impl Drop for Turn {
    fn drop(&mut self) {
        let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        q.running = q.running.saturating_sub(1);
        CHANGED.notify_all();
    }
}

/// Blocks until it is this download's turn (`max` at a time, first come first served). `None` when `cancel` was set meanwhile.
/// `waiting` is called with the place in the line (1 = next) when it changes, or when the queue is closed or opened.
pub fn wait_turn(max: usize, cancel: &AtomicBool, mut waiting: impl FnMut(usize)) -> Option<Turn> {
    let max = max.max(1);
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let me = q.next;
    q.next += 1;
    q.waiting.push_back(me);
    let mut last = (0, true);
    loop {
        let place = q.waiting.iter().position(|w| *w == me).unwrap_or(0) + 1;
        if place == 1 && q.running < max && is_open() {
            q.waiting.pop_front();
            q.running += 1;
            CHANGED.notify_all();
            return Some(Turn(()));
        }
        if cancel.load(Ordering::Relaxed) {
            q.waiting.retain(|w| *w != me);
            CHANGED.notify_all();
            return None;
        }
        if (place, is_open()) != last {
            last = (place, is_open());
            waiting(place);
        }
        q = CHANGED.wait_timeout(q, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// Runs a job that holds `turn` and can be paused (`user`, the card's switch): a paused job gives its place back, and takes a
/// new one, at the end of the line, before it goes on. `work` gets the switch its engine has to obey: set while the job is
/// paused or waits for its new place. `waiting` is [`wait_turn`]'s, `resumed` is called when the job goes on.
pub fn run_pausable<R>(turn: Turn, max: usize, user: &AtomicBool, cancel: &AtomicBool, waiting: impl FnMut(usize) + Send, resumed: impl FnMut() + Send, work: impl FnOnce(Arc<AtomicBool>) -> R) -> R {
    /// Set when `work` is over, also by a panic.
    struct Over<'a>(&'a AtomicBool);
    impl Drop for Over<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let held = Arc::new(AtomicBool::new(user.load(Ordering::Relaxed)));
    let over = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let (hold, over_seen) = (held.clone(), &over);
        let (mut waiting, mut resumed) = (waiting, resumed);
        sc.spawn(move || {
            let mut turn = Some(turn);
            let stopped = || over_seen.load(Ordering::SeqCst) || cancel.load(Ordering::Relaxed);
            while !stopped() {
                if user.load(Ordering::Relaxed) {
                    hold.store(true, Ordering::Relaxed);
                    turn = None;
                } else if turn.is_none() {
                    turn = wait_turn(max, cancel, &mut waiting);
                    // (paused again while it waited: the place goes back on the next look)
                    if turn.is_some() && !user.load(Ordering::Relaxed) {
                        hold.store(false, Ordering::Relaxed);
                        resumed();
                    }
                    continue;
                } else if hold.swap(false, Ordering::Relaxed) {
                    resumed();
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // (a cancelled job's engine must not stay held)
            hold.store(false, Ordering::Relaxed);
        });
        let _over = Over(&over);
        work(held)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_job_gives_its_place_back() {
        let (cancel, user) = (AtomicBool::new(false), AtomicBool::new(false));
        let until = |what: &dyn Fn() -> bool| {
            for _ in 0..200 {
                if what() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        };
        let turn = wait_turn(1, &cancel, |_| {}).unwrap();
        run_pausable(turn, 1, &user, &cancel, |_| {}, || {}, |held| {
            user.store(true, Ordering::Relaxed);
            assert!(until(&|| held.load(Ordering::Relaxed)));
            // the next one starts
            let other = wait_turn(1, &cancel, |_| {}).unwrap();
            user.store(false, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(400));
            assert!(held.load(Ordering::Relaxed), "it went on without a place");
            drop(other);
            assert!(until(&|| !held.load(Ordering::Relaxed)));
        });
    }
}
