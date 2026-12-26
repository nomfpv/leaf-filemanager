//! The size of a folder on a server, measured when asked for and never by itself (`leaf_remote::walk::measure`: the server's
//! `du`, else a walk), on a thread of its own. Dropping a [`Sizing`] stops it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::*;
use leaf_remote::walk::Measured;
use leaf_vfs::FsError;
use rf_core::format;
use rf_core::vpath::VPath;

use crate::t;

pub(crate) enum State {
    /// Bytes counted so far (0 with `du`, which says nothing until it is done).
    Running(u64),
    Done(Measured),
    Failed(String),
}

pub(crate) struct Sizing {
    cancel: Arc<AtomicBool>,
    pub(crate) state: State,
}

/// How many folders of one [`Sizing::start_all`] are measured at the same time. FTP has few connections per server, and browsing needs one.
fn at_once(scheme: &str) -> usize {
    if scheme.starts_with("ftp") { 1 } else { 2 }
}

/// One folder to measure, on whichever thread takes it.
struct Job {
    dir: VPath,
    stop: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<State>,
}

impl Job {
    fn run(self) {
        let Job { dir, stop, tx } = self;
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let mut said = Instant::now();
        let mut progress = |bytes: u64| {
            if said.elapsed() >= Duration::from_millis(200) {
                said = Instant::now();
                let _ = tx.unbounded_send(State::Running(bytes));
            }
        };
        let end = match leaf_remote::walk::measure(&dir, &|| stop.load(Ordering::Relaxed), &mut progress) {
            Ok(m) => State::Done(m),
            Err(FsError::Cancelled) => return,
            Err(e) => State::Failed(e.to_string()),
        };
        let _ = tx.unbounded_send(end);
    }
}

impl Drop for Sizing {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Sizing {
    /// Measures `dir`. `slot` finds this measure again in its owner, to put the news there.
    pub(crate) fn start<T: 'static>(dir: VPath, cx: &mut Context<T>, slot: impl Fn(&mut T) -> Option<&mut Sizing> + 'static) -> Sizing {
        let (mut s, job) = Self::prepare(dir, cx, slot);
        if let Err(e) = std::thread::Builder::new().name("leaf-remote-size".into()).spawn(move || job.run()) {
            s.state = State::Failed(e.to_string());
        }
        s
    }

    /// Measures many folders of one server, a few at a time and in this order; each can be stopped by itself, also while it waits.
    pub(crate) fn start_all<T: 'static, S: Fn(&mut T) -> Option<&mut Sizing> + 'static>(dirs: Vec<VPath>, cx: &mut Context<T>, slot: impl Fn(&VPath) -> S) -> Vec<(VPath, Sizing)> {
        let workers = dirs.first().map_or(0, |d| at_once(d.scheme())).min(dirs.len());
        let mut jobs = VecDeque::with_capacity(dirs.len());
        let mut out = Vec::with_capacity(dirs.len());
        for d in dirs {
            let (s, job) = Self::prepare(d.clone(), cx, slot(&d));
            jobs.push_back(job);
            out.push((d, s));
        }
        let jobs = Arc::new(Mutex::new(jobs));
        let mut failed = None;
        let mut running = 0;
        for _ in 0..workers {
            let jobs = jobs.clone();
            let spawned = std::thread::Builder::new().name("leaf-remote-size".into()).spawn(move || {
                loop {
                    // (the lock is let go before the measuring starts)
                    let job = jobs.lock().ok().and_then(|mut q| q.pop_front());
                    let Some(job) = job else { break };
                    job.run();
                }
            });
            match spawned {
                Ok(_) => running += 1,
                Err(e) => failed = Some(e.to_string()),
            }
        }
        if let Some(e) = failed.filter(|_| running == 0) {
            for (_, s) in &mut out {
                s.state = State::Failed(e.clone());
            }
        }
        out
    }

    fn prepare<T: 'static>(dir: VPath, cx: &mut Context<T>, slot: impl Fn(&mut T) -> Option<&mut Sizing> + 'static) -> (Sizing, Job) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::unbounded::<State>();
        let job = Job { dir, stop: cancel.clone(), tx };
        let mine = cancel.clone();
        cx.spawn(async move |this, cx| {
            while let Some(state) = rx.next().await {
                let taken = this.update(cx, |v, cx| {
                    if let Some(s) = slot(v).filter(|s| Arc::ptr_eq(&s.cancel, &mine)) {
                        s.state = state;
                        cx.notify();
                    }
                });
                if taken.is_err() {
                    break;
                }
            }
        })
        .detach();
        (Sizing { cancel, state: State::Running(0) }, job)
    }

    pub(crate) fn running(&self) -> bool {
        matches!(self.state, State::Running(_))
    }

    /// What the Size column and Properties show.
    pub(crate) fn text(&self) -> String {
        match &self.state {
            State::Running(0) => "…".into(),
            State::Running(b) => format!("{}…", format::size(*b)),
            State::Done(m) if m.partial => format!("{} {}", t!("at least"), format::size(m.bytes)),
            State::Done(m) => format::size(m.bytes),
            State::Failed(_) => t!("Not measured").to_string(),
        }
    }
}
