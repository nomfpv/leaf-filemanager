//! The size of a folder on a server, measured when asked for and never by itself (`leaf_remote::walk::measure`: the server's
//! `du`, else a walk), on a thread of its own. Dropping a [`Sizing`] stops it.

use std::sync::Arc;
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

impl Drop for Sizing {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Sizing {
    /// Measures `dir`. `slot` finds this measure again in its owner, to put the news there.
    pub(crate) fn start<T: 'static>(dir: VPath, cx: &mut Context<T>, slot: impl Fn(&mut T) -> Option<&mut Sizing> + 'static) -> Sizing {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::unbounded::<State>();
        let stop = cancel.clone();
        let spawned = std::thread::Builder::new().name("leaf-remote-size".into()).spawn(move || {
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
        });
        let state = match spawned {
            Ok(_) => State::Running(0),
            Err(e) => State::Failed(e.to_string()),
        };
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
        Sizing { cancel, state }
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
