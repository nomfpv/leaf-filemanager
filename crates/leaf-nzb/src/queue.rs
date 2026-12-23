//! The Usenet queue: one job downloads at a time (all connections on it, as Usenet clients do); the others wait by priority,
//! then in their order, which the user can change. "Pause all" holds every job.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum JobPriority {
    High,
    #[default]
    Normal,
    Low,
}

struct Entry {
    id: u64,
    priority: JobPriority,
    /// The job's own pause switch, once it waits: a paused job is passed over.
    paused: Option<Arc<AtomicBool>>,
}

impl Entry {
    fn held(&self) -> bool {
        self.paused.as_ref().is_some_and(|p| p.load(Ordering::Relaxed))
    }
}

struct Q {
    running: Option<u64>,
    /// In queue order (the user's order within a priority).
    waiting: Vec<Entry>,
}

static QUEUE: Mutex<Q> = Mutex::new(Q { running: None, waiting: Vec::new() });
static CHANGED: Condvar = Condvar::new();
static PAUSED_ALL: AtomicBool = AtomicBool::new(false);

fn q() -> std::sync::MutexGuard<'static, Q> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The order the waiting jobs get their turn in.
fn next(q: &Q) -> Option<u64> {
    q.waiting.iter().filter(|e| !e.held()).min_by_key(|e| e.priority).map(|e| e.id)
}

pub fn pause_all(on: bool) {
    PAUSED_ALL.store(on, Ordering::Relaxed);
    CHANGED.notify_all();
}

pub fn all_paused() -> bool {
    PAUSED_ALL.load(Ordering::Relaxed)
}

/// Adds a job to the line (before it waits for its turn).
pub fn add(id: u64, priority: JobPriority) {
    let mut q = q();
    if !q.waiting.iter().any(|e| e.id == id) && q.running != Some(id) {
        q.waiting.push(Entry { id, priority, paused: None });
    }
    CHANGED.notify_all();
}

pub fn set_priority(id: u64, priority: JobPriority) {
    if let Some(e) = q().waiting.iter_mut().find(|e| e.id == id) {
        e.priority = priority;
    }
    CHANGED.notify_all();
}

/// Moves a waiting job one place earlier (`up`) or later in the line.
pub fn move_by(id: u64, up: bool) {
    let mut q = q();
    if let Some(i) = q.waiting.iter().position(|e| e.id == id) {
        let j = if up { i.checked_sub(1) } else { (i + 1 < q.waiting.len()).then_some(i + 1) };
        if let Some(j) = j {
            q.waiting.swap(i, j);
        }
    }
    CHANGED.notify_all();
}

/// The place in the line (1 = next), `None` when running or not in it.
pub fn place(id: u64) -> Option<usize> {
    let q = q();
    let mut order: Vec<&Entry> = q.waiting.iter().collect();
    order.sort_by_key(|e| e.priority);
    order.iter().position(|e| e.id == id).map(|p| p + 1)
}

pub struct Turn(u64);

impl Drop for Turn {
    fn drop(&mut self) {
        let mut q = q();
        if q.running == Some(self.0) {
            q.running = None;
        }
        CHANGED.notify_all();
    }
}

/// Blocks until it is job `id`'s turn (`open`: the download schedule lets jobs start). While `paused` is set the job keeps its
/// place in the line but lets the ones behind it go. `None` when `cancel` was set.
pub fn wait_turn(id: u64, cancel: &AtomicBool, paused: &Arc<AtomicBool>, open: &dyn Fn() -> bool, mut waiting: impl FnMut(Option<usize>)) -> Option<Turn> {
    let mut q = q();
    if let Some(e) = q.waiting.iter_mut().find(|e| e.id == id) {
        e.paused = Some(paused.clone());
    }
    let mut last = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            q.waiting.retain(|e| e.id != id);
            CHANGED.notify_all();
            return None;
        }
        if q.running.is_none() && next(&q) == Some(id) && open() && !all_paused() {
            q.waiting.retain(|e| e.id != id);
            q.running = Some(id);
            return Some(Turn(id));
        }
        let mut order: Vec<&Entry> = q.waiting.iter().collect();
        order.sort_by_key(|e| e.priority);
        let place = if all_paused() || !open() || paused.load(Ordering::Relaxed) { None } else { order.iter().position(|e| e.id == id).map(|p| p + 1) };
        if last != Some(place) {
            last = Some(place);
            waiting(place);
        }
        q = CHANGED.wait_timeout(q, Duration::from_millis(300)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_job_lets_the_ones_behind_it_go() {
        let (cancel, paused, running) = (AtomicBool::new(false), Arc::new(AtomicBool::new(true)), Arc::default());
        add(901, JobPriority::Normal);
        add(902, JobPriority::Normal);
        std::thread::scope(|sc| {
            let first = sc.spawn(|| wait_turn(901, &cancel, &paused, &|| true, |_| {}).is_some());
            std::thread::sleep(Duration::from_millis(400));
            drop(wait_turn(902, &cancel, &running, &|| true, |_| {}).expect("the second job starts"));
            assert!(!first.is_finished());
            paused.store(false, Ordering::Relaxed);
            assert!(first.join().unwrap());
        });
    }
}
