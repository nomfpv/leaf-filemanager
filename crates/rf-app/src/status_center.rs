//! Status Center: in-app progress for copy/move/delete with cancel (Files' "StatusCenter").
//! Work runs on its own thread; progress is throttled before it reaches the UI.

use crate::t;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::transfer::{self as xfer, OpStats, Outcome, Pace, Stage};
use leaf_sys::fileops::{self, ByteProgress, Tracker, Transfer};

use crate::theme::{self, Palette};

#[derive(Clone, PartialEq)]
pub enum OpPhase {
    Running,
    Done,
    Cancelled,
    Failed(String),
}

/// A button's label and what it does.
pub type ResultAction = (String, std::rc::Rc<dyn Fn(&mut App)>);

pub struct OpState {
    id: u64,
    /// What an extension is told the job is (see `ext::OpKind`).
    kind: crate::ext::OpKind,
    title: String,
    total: u32,
    done: u32,
    current: Option<String>,
    phase: OpPhase,
    cancel: Arc<AtomicBool>,
    /// Our copy engine waits while set (the shell engine ignores it).
    paused: Arc<AtomicBool>,
    started: Instant,
    /// A button on the finished operation (the folder organizer's "Geri al"), see [`set_result`].
    action: Option<ResultAction>,
    /// The button is there while the operation runs too ("İzle" on a video being downloaded), see [`set_live_action`].
    live: bool,
    /// When it ended (for how long its card stays).
    ended: Option<Instant>,
    /// Speed, time left and the pace chart, fed from the progress reports.
    stats: OpStats,
    /// Bytes done and in all, when the engine counts them (shared with the worker's tracker).
    bytes: Arc<ByteProgress>,
    /// What the status bar's strip says while it runs ("12 öğe kopyalanıyor: Belgeler"); the title when `None`.
    words: Option<String>,
    /// The user sent its card / strip away (a failure stays up until then).
    dismissed: bool,
    /// Its card is folded to a one-line pill.
    collapsed: bool,
    /// Names that already exist, waiting for an answer.
    question: Option<Question>,
    /// A folder the finished card offers to open.
    open_dest: Option<std::path::PathBuf>,
    /// What the undo stack's top must hold for this operation to be undone from its card: a path it made.
    undo_mark: Option<Arc<std::sync::Mutex<Option<std::path::PathBuf>>>>,
    /// The files the operation works on: when it fails, they are asked who holds them open ("In use by: ...").
    lock_paths: Vec<std::path::PathBuf>,
    /// Says what a transfer is, so that its end goes into the history of transfers (`xfer_history`).
    note: Option<crate::xfer_history::Note>,
    /// Its engine waits while `paused` is set (set by the code that starts it, see [`set_pausable`]). A job that does not look at
    /// the flag cannot be held by "Pause all": it is listed as "cannot pause, finishing".
    pausable: bool,
    /// Its engine looks at `cancel`, or may get one: a job that must not be cut has no Cancel (see [`start_uncancellable`]).
    cancellable: bool,
    /// A cut-off copy or move that waits to be resumed: "Clear" and the history limit leave its row.
    resumable: bool,
    /// The journal of the cut-off job this row offers or carries on: it is not listed a second time.
    journal: Option<std::path::PathBuf>,
    /// What the download page (`dlist`) knows about this job when it is one of the download manager's; kept after the job ends.
    dl: Option<DlMeta>,
}

/// "Pause all" while it is on: since when, and the jobs it holds (only those it paused itself: a job the user had paused
/// stays paused when everything goes on).
struct AllPause {
    since: Instant,
    held: Vec<u64>,
    /// New downloads are held too, and for whom.
    downloads: Option<Holder>,
    /// New copies, moves and other jobs are held too.
    others: bool,
}

/// Which "Pause all" holds a job: the status bar's (every job; a restart starts without it) or the Downloads page's (downloads
/// only; still held after a restart).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    Bar,
    Page,
}

impl AllPause {
    /// For whom a job that starts now is held; `None`: it runs.
    fn holds_new(&self, download: bool) -> Option<Holder> {
        if download { self.downloads } else { self.others.then_some(Holder::Bar) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
    paused: bool,
    /// `None` on a paused job: the user paused it, or the schedule did.
    held: Option<Holder>,
}

#[derive(Clone, Copy, Debug)]
enum Press {
    PauseAll(Holder),
    ResumeAll(Holder),
    /// The job's own pause button.
    ByHand,
}

/// What a press does to one job that can wait (`download`: one the Downloads page lists).
fn pressed(m: Mark, press: Press, download: bool) -> Mark {
    match press {
        Press::PauseAll(Holder::Page) if !download => m,
        Press::PauseAll(by) if !m.paused => Mark { paused: true, held: Some(by) },
        // (the page takes over what the bar holds, so that it stays held after a restart)
        Press::PauseAll(Holder::Page) if m.held == Some(Holder::Bar) => Mark { held: Some(Holder::Page), ..m },
        Press::ResumeAll(by) if m.held.is_some() && (by == Holder::Bar || download) => Mark { paused: false, held: None },
        Press::PauseAll(_) | Press::ResumeAll(_) => m,
        Press::ByHand => Mark { paused: !m.paused, held: None },
    }
}

/// The pause flags "Pause all" set: the saved download and Usenet lists do not write them as a pause of the user's (a restart
/// starts without it).
static HELD_FLAGS: std::sync::Mutex<Vec<(Arc<AtomicBool>, Holder)>> = std::sync::Mutex::new(Vec::new());

fn held_flags() -> std::sync::MutexGuard<'static, Vec<(Arc<AtomicBool>, Holder)>> {
    HELD_FLAGS.lock().unwrap_or_else(|e| e.into_inner())
}

fn holder_of(flag: &Arc<AtomicBool>) -> Option<Holder> {
    held_flags().iter().find(|(f, _)| Arc::ptr_eq(f, flag)).map(|(_, by)| *by)
}

/// Writes who holds the flag (`None`: nobody).
fn set_holder(flag: &Arc<AtomicBool>, by: Option<Holder>) {
    let mut flags = held_flags();
    flags.retain(|(f, _)| !Arc::ptr_eq(f, flag));
    if let Some(by) = by {
        flags.push((flag.clone(), by));
    }
}

/// Whether "Pause all" (not the user's own pause button) holds this pause flag.
pub fn held_by_all(flag: &Arc<AtomicBool>) -> bool {
    holder_of(flag).is_some()
}

/// Whether the Downloads page's "Pause all" holds this pause flag: the saved queues keep that over a restart.
pub fn held_by_page(flag: &Arc<AtomicBool>) -> bool {
    holder_of(flag) == Some(Holder::Page)
}

/// What the status bar's switch and its list say about "Pause all".
pub struct PauseAllView {
    pub secs: f32,
    /// (job title, how long it has been held)
    pub held: Vec<(String, f32)>,
    /// Running jobs that cannot be held.
    pub cannot: Vec<String>,
}

/// A download manager job as the page lists it.
struct DlMeta {
    via: crate::xfer_history::Via,
    name: String,
    from: String,
    to: String,
    saved: Option<crate::xfer_history::Saved>,
    /// A queue of its own (Usenet) that can move the job and give it a priority.
    queue: Option<std::rc::Rc<dyn Fn(QueueAct)>>,
}

/// What the download page asks a job's own queue for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum QueueAct {
    Up,
    Down,
    High,
    Low,
}

/// A download manager job, copied out of [`Ops`] for the download page.
pub struct LiveDl {
    pub id: u64,
    pub via: crate::xfer_history::Via,
    pub name: String,
    /// The address (without a query or a sign-in), or for Usenet the NZB file.
    pub from: String,
    /// The folder it was asked to go into.
    pub to: String,
    /// The files it made (a finished job).
    pub saved: Vec<std::path::PathBuf>,
    pub phase: OpPhase,
    pub paused: bool,
    /// What it says it is doing ("Connecting", "Waiting for the downloads before it (2)").
    pub current: Option<String>,
    pub bytes: Option<(u64, u64)>,
    pub frac: Option<f32>,
    pub speed: Option<f64>,
    pub eta_secs: Option<f64>,
    /// When it began, ms since 1970.
    pub started_ms: i64,
    /// "Retry" on a failed one: starts it again like the card's button.
    pub retry: Option<ResultAction>,
    pub can_queue: bool,
}

/// A question from the copy engine, kept here so every window's strip or card can ask it, not
/// only the dialog in the window the copy began in. Whoever answers first takes the reply.
#[derive(Clone)]
pub struct Question {
    count: usize,
    /// What the dialog lists, kept for "Seç…" on the strip or a card (the dialog is not opened until then).
    list: Vec<leaf_sys::fastcopy::Conflict>,
    reply: std::rc::Rc<std::cell::RefCell<Option<crate::conflict_dialog::Reply>>>,
}

impl Question {
    /// Still waiting (the dialog may have answered it already).
    fn pending(&self) -> bool {
        self.reply.borrow().is_some()
    }
}

impl OpState {
    fn new(id: u64, title: String, cancel: Arc<AtomicBool>, paused: Arc<AtomicBool>, bytes: Arc<ByteProgress>) -> Self {
        Self {
            id,
            kind: crate::ext::take_kind(),
            title,
            total: 0,
            done: 0,
            current: None,
            phase: OpPhase::Running,
            cancel,
            paused,
            started: Instant::now(),
            action: None,
            live: false,
            ended: None,
            stats: OpStats::default(),
            bytes,
            words: None,
            dismissed: false,
            collapsed: false,
            question: None,
            open_dest: None,
            undo_mark: None,
            lock_paths: Vec::new(),
            note: None,
            pausable: false,
            cancellable: true,
            resumable: false,
            journal: None,
            dl: None,
        }
    }

    fn secs(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// Undo takes back the newest step only: offered while that is still this operation's.
    fn can_undo(&self) -> bool {
        self.undo_mark.as_ref().and_then(|m| m.lock().ok().and_then(|g| g.clone())).is_some_and(|p| crate::undo::last_made(&p))
    }
}

pub struct Ops {
    ops: Vec<OpState>,
    next: u64,
    pub open: bool,
    /// A failure the user has not looked at yet (the button turns red until opened).
    unseen_failure: bool,
    /// The window whose button opened the flyout (it is anchored there).
    owner: Option<AnyWindowHandle>,
    /// The Acrylic popup could not be opened: draw the flyout inside the window instead.
    in_window: bool,
    /// When the popup closed itself (focus left it): a click on the button right after must
    /// not reopen it.
    auto_closed: Option<Instant>,
    /// Since when something has been running without a break (None = nothing runs).
    busy_since: Option<Instant>,
    /// The button's attention pulse: when it began, and which one it is (an animation restarts only under a new id).
    pulse: Option<(Instant, u64)>,
    pulse_count: u64,
    /// When the last of the running operations ended after a run long enough to be noticed (the ring closes and fades from here).
    all_done: Option<Instant>,
    /// Which pulse that was (the ring's fade is an animation under this id).
    done_epoch: u64,
    /// A once-a-second wake-up task is running (see [`keep_ticking`]).
    ticking: bool,
    /// "Pause all" is on.
    all_paused: Option<AllPause>,
}

/// Finished operations kept in the list (Files keeps them until "Clear").
const HISTORY: usize = 30;

pub struct OpsGlobal(pub Entity<Ops>);
impl Global for OpsGlobal {}

/// The title of the job whose question `reply` answers.
pub(crate) fn job_asking(reply: &std::rc::Rc<std::cell::RefCell<Option<crate::conflict_dialog::Reply>>>, cx: &App) -> Option<String> {
    let ops = cx.try_global::<OpsGlobal>()?.0.read(cx);
    ops.ops.iter().find(|o| o.question.as_ref().is_some_and(|q| std::rc::Rc::ptr_eq(&q.reply, reply))).map(|o| o.title.clone())
}

enum Ev {
    Progress(u32, u32, Option<String>),
    /// The copy thread asks about names that already exist and waits for the reply.
    Ask(Vec<leaf_sys::fastcopy::Conflict>, crate::conflict_dialog::Reply),
    Done(Result<bool, String>),
}

impl Ops {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self::blank()
    }

    fn blank() -> Self {
        Self { ops: Vec::new(), next: 1, open: false, unseen_failure: false, owner: None, in_window: false, auto_closed: None, busy_since: None, pulse: None, pulse_count: 0, all_done: None, done_epoch: 0, ticking: false, all_paused: None }
    }

    pub fn toggle(&mut self, owner: AnyWindowHandle, cx: &mut Context<Self>) {
        if !self.open && self.auto_closed.is_some_and(|t| t.elapsed() < Duration::from_millis(350)) {
            // this click is what closed it (the popup lost focus to the button)
            self.auto_closed = None;
            return;
        }
        self.owner = Some(owner);
        self.open = !self.open;
        if self.open {
            self.unseen_failure = false;
            // the failures are in front of the user now: their strip / card is done
            for o in &mut self.ops {
                if matches!(o.phase, OpPhase::Failed(_)) {
                    o.dismissed = true;
                }
            }
        }
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            cx.notify();
        }
    }

    fn clear_finished(&mut self, cx: &mut Context<Self>) {
        self.ops.retain(|o| o.phase == OpPhase::Running || o.resumable);
        self.unseen_failure = false;
        cx.notify();
    }

    /// Title, outcome and duration of an operation (for the "finished" notification).
    pub fn summary(&self, id: u64) -> Option<(String, OpPhase, Duration)> {
        self.ops.iter().find(|o| o.id == id).map(|o| (o.title.clone(), o.phase.clone(), o.started.elapsed()))
    }

    /// What the title bar's status dot shows: the flyout is open, a failure is unseen, the operations running.
    pub(crate) fn dot_state(&self) -> (bool, bool, usize) {
        (self.open, self.unseen_failure, self.running())
    }

    pub fn running(&self) -> usize {
        self.ops.iter().filter(|o| o.phase == OpPhase::Running).count()
    }

    /// What the running operations are called, oldest first.
    pub(crate) fn running_titles(&self) -> Vec<String> {
        self.ops.iter().filter(|o| o.phase == OpPhase::Running).map(|o| o.words.clone().unwrap_or_else(|| o.title.clone())).collect()
    }

    /// What the taskbar buttons show: the running operations' progress, yellow when all are
    /// paused, red while a failure is unseen.
    fn taskbar(&self) -> leaf_sys::taskbar_progress::State {
        use leaf_sys::taskbar_progress::State;
        let run: Vec<&OpState> = self.ops.iter().filter(|o| o.phase == OpPhase::Running).collect();
        let Some(v) = self.overall() else { return State::None };
        if run.iter().all(|o| o.total == 0) {
            State::Busy
        } else if self.unseen_failure {
            State::Error(v)
        } else if run.iter().all(|o| o.paused.load(Ordering::Relaxed)) {
            State::Paused(v)
        } else {
            State::Normal(v)
        }
    }

    fn overall(&self) -> Option<f32> {
        let run: Vec<&OpState> = self.ops.iter().filter(|o| o.phase == OpPhase::Running).collect();
        if run.is_empty() {
            return None;
        }
        let f: f32 = run.iter().map(|o| if o.total > 0 { o.done as f32 / o.total as f32 } else { 0.0 }).sum();
        Some(f / run.len() as f32)
    }

    /// An operation was added: the attention pulse, and a new run begins when nothing ran before.
    /// True when the caller must start the once-a-second wake-up (none runs yet).
    fn began(&mut self) -> bool {
        self.busy_since.get_or_insert_with(Instant::now);
        self.all_done = None;
        self.pulse_now();
        !std::mem::replace(&mut self.ticking, true)
    }

    /// Something runs that is not waiting: its speed and time left change by the clock, not only
    /// by progress reports (a disk that stops answering sends none).
    fn wants_tick(&self) -> bool {
        self.all_paused.is_some() || self.ops.iter().any(|o| o.phase == OpPhase::Running && !o.paused.load(Ordering::Relaxed))
    }

    /// "Pause all" / "Resume all" of the status bar or the Downloads page: [`pressed`] on every running job that can wait.
    fn press_all(&mut self, press: Press) {
        match press {
            Press::PauseAll(by) => {
                let all = self.all_paused.get_or_insert_with(|| AllPause { since: Instant::now(), held: Vec::new(), downloads: None, others: false });
                if by == Holder::Bar {
                    all.others = true;
                    all.downloads.get_or_insert(by);
                } else {
                    all.downloads = Some(by);
                }
            }
            Press::ResumeAll(Holder::Page) => {
                if let Some(all) = &mut self.all_paused {
                    all.downloads = None;
                }
            }
            Press::ResumeAll(Holder::Bar) | Press::ByHand => {}
        }
        let Some(all) = &mut self.all_paused else { return };
        for op in self.ops.iter_mut().filter(|o| o.phase == OpPhase::Running && o.pausable) {
            let before = Mark { paused: op.paused.load(Ordering::Relaxed), held: holder_of(&op.paused) };
            let after = pressed(before, press, op.dl.is_some());
            if after.paused != before.paused {
                op.paused.store(after.paused, Ordering::Relaxed);
                if after.paused {
                    op.stats.pause();
                } else {
                    let t = op.secs();
                    op.stats.resume(t);
                }
            }
            if after.held != before.held {
                set_holder(&op.paused, after.held);
                all.held.retain(|h| *h != op.id);
                if after.held.is_some() {
                    all.held.push(op.id);
                }
            }
        }
        match press {
            Press::ResumeAll(Holder::Bar) => {
                self.all_paused = None;
                held_flags().clear();
            }
            // the page's "Resume all" leaves the switch on only while it still holds something else
            Press::ResumeAll(Holder::Page) if !self.holds_any() || self.all_paused.as_ref().is_some_and(|a| !a.others) => self.all_paused = None,
            _ => {}
        }
    }

    /// Some running job is held by a "Pause all".
    fn holds_any(&self) -> bool {
        self.all_paused.as_ref().is_some_and(|a| self.ops.iter().any(|o| o.phase == OpPhase::Running && a.held.contains(&o.id)))
    }

    /// The hold of downloads that came back after a restart (it holds no new job) ends with the last of them.
    fn settle(&mut self) {
        if self.all_paused.as_ref().is_some_and(|a| !a.others && a.downloads.is_none()) && !self.holds_any() {
            self.all_paused = None;
        }
    }

    /// Whose "Pause all" holds downloads now: the bar's when it holds any of them, else the page's; `None`: none is held.
    pub fn downloads_held(&self) -> Option<Holder> {
        let all = self.all_paused.as_ref()?;
        let held = |by: Holder| self.ops.iter().any(|o| o.phase == OpPhase::Running && o.dl.is_some() && all.held.contains(&o.id) && holder_of(&o.paused) == Some(by));
        [Holder::Bar, Holder::Page].into_iter().find(|by| held(*by))
    }

    /// What the switch shows; `None` while it is off.
    pub fn pause_all_view(&self) -> Option<PauseAllView> {
        let all = self.all_paused.as_ref()?;
        let held = self
            .ops
            .iter()
            .filter(|o| o.phase == OpPhase::Running && all.held.contains(&o.id))
            .map(|o| (o.title.clone(), o.secs() as f32))
            .collect();
        let cannot = self.ops.iter().filter(|o| o.phase == OpPhase::Running && !o.pausable && (all.others || o.dl.is_some())).map(|o| o.title.clone()).collect();
        Some(PauseAllView { secs: all.since.elapsed().as_secs_f32(), held, cannot })
    }

    /// An operation ended. When it was the last one of a run long enough to be noticed, the ring
    /// closes and fades and the button pulses once; a run that was over before anyone could see
    /// it leaves nothing behind.
    fn ended_one(&mut self) {
        crate::recycle_view::bin_changed();
        self.settle();
        if self.running() > 0 {
            return;
        }
        let long = self.busy_since.take().is_some_and(|t| t.elapsed() >= Duration::from_millis(xfer::CARD_APPEAR_MS));
        if long {
            self.all_done = Some(Instant::now());
            self.pulse_now();
            self.done_epoch = self.pulse_count;
        }
    }

    fn pulse_now(&mut self) {
        self.pulse_count += 1;
        self.pulse = Some((Instant::now(), self.pulse_count));
    }

    /// What the button's ring and pulse need: (something runs, the overall progress when any
    /// total is known, how long since the last run ended, the pulse's id and age in ms).
    fn ring_state(&self) -> RingState {
        let running = self.running() > 0;
        let known = self.ops.iter().any(|o| o.phase == OpPhase::Running && o.total > 0);
        RingState {
            running,
            fraction: if known { self.overall() } else { None },
            since_end_ms: if running { None } else { self.all_done.map(|t| t.elapsed().as_millis() as u64) },
            end_epoch: self.done_epoch,
            pulse: self.pulse.map(|(t, n)| (n, t.elapsed().as_millis() as u64)).filter(|&(_, ms)| ms < xfer::PULSE_MS),
        }
    }

    /// The running jobs that go to or from a server: (title, part done).
    pub(crate) fn server_transfers(&self) -> Vec<(String, Option<f32>)> {
        let remote = |s: &str| s.contains("://") || s.starts_with(r"\\");
        self.ops
            .iter()
            .filter(|o| o.phase == OpPhase::Running && o.note.as_ref().is_some_and(|n| remote(&n.from) || remote(&n.to)))
            .map(|o| (o.title.clone(), (o.total > 0).then(|| (o.done as f32 / o.total as f32).clamp(0.0, 1.0))))
            .collect()
    }

    /// The operations as the strip and the cards see them, oldest first: the running ones, the
    /// ones that ended lately and the failures nobody has looked at.
    pub(crate) fn views(&self) -> Vec<OpView> {
        let mut v: Vec<OpView> = self
            .ops
            .iter()
            .filter(|o| match &o.phase {
                OpPhase::Running => true,
                OpPhase::Failed(_) => !o.dismissed,
                _ => o.ended.is_some_and(|e| e.elapsed() < Duration::from_secs(10)),
            })
            .map(OpState::view)
            .collect();
        // LEAF_MOCKUP_DEMO: the mockup's running copy (in the status line only, no card)
        if crate::mockup_demo::on() {
            let (words, frac, speed, eta) = crate::mockup_demo::COPY;
            v.push(OpView {
                id: u64::MAX,
                words: words.into(),
                title: words.into(),
                current: None,
                phase: OpPhase::Running,
                frac: Some(frac),
                bytes: None,
                pace: Pace { speed: Some(speed), eta_secs: Some(eta) },
                bars: Vec::new(),
                paused: false,
                pausable: true,
                cancellable: true,
                question: None,
                stage: Stage::Hidden,
                collapsed: false,
                open_dest: None,
                can_undo: false,
                action: None,
                brief: xfer::Brief { running: true, noticed: true, asking: false, failed: false, dismissed: false },
                download: false,
                kind: crate::ext::OpKind::Copy,
            });
        }
        v
    }

    // The state changes below take no window or context so they can be tested; the methods after
    // them are the thin callers the buttons use.

    fn pause_toggled(&mut self, id: u64) {
        if let Some(op) = self.ops.iter_mut().find(|o| o.id == id) {
            let before = Mark { paused: op.paused.load(Ordering::Relaxed), held: holder_of(&op.paused) };
            let now_paused = pressed(before, Press::ByHand, op.dl.is_some()).paused;
            op.paused.store(now_paused, Ordering::Relaxed);
            // the user's own click takes the job out of what "Pause all" holds
            if let Some(all) = &mut self.all_paused {
                all.held.retain(|h| *h != id);
            }
            set_holder(&op.paused, None);
            if now_paused {
                op.stats.pause();
            } else {
                let t = op.secs();
                op.stats.resume(t);
            }
        }
        self.settle();
    }

    /// Stops operation `id`. Gives back the reply of the question it was waiting on, if any
    /// (answered "cancel" here), so the dialog showing it can be taken away.
    fn cancelled(&mut self, id: u64) -> Option<std::rc::Rc<std::cell::RefCell<Option<crate::conflict_dialog::Reply>>>> {
        let op = self.ops.iter_mut().find(|o| o.id == id)?;
        op.cancel.store(true, Ordering::Relaxed);
        let q = op.question.take()?;
        let reply = q.reply.borrow_mut().take()?;
        let _ = reply.send(None);
        Some(q.reply)
    }

    fn dismissed(&mut self, id: u64) {
        if let Some(op) = self.ops.iter_mut().find(|o| o.id == id) {
            op.dismissed = true;
        }
        if !self.ops.iter().any(|o| matches!(o.phase, OpPhase::Failed(_)) && !o.dismissed) {
            self.unseen_failure = false;
        }
    }

    fn collapsed_toggled(&mut self, id: u64) {
        if let Some(op) = self.ops.iter_mut().find(|o| o.id == id) {
            op.collapsed = !op.collapsed;
        }
    }

    /// Answers operation `id`'s question for every name. Gives back the reply it took (the
    /// dialog showing it is taken away), or `None` when there was nothing to answer: no such
    /// operation, no question, or somebody answered first.
    fn answered(&mut self, id: u64, r: leaf_sys::fastcopy::Resolve) -> Option<std::rc::Rc<std::cell::RefCell<Option<crate::conflict_dialog::Reply>>>> {
        let q = self.ops.iter_mut().find(|o| o.id == id)?.question.take()?;
        let reply = q.reply.borrow_mut().take()?;
        let _ = reply.send(Some(vec![r; q.count]));
        Some(q.reply)
    }

    pub(crate) fn toggle_pause(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pause_toggled(id);
        // (a download that was paused comes back paused after a restart)
        persist_marks();
        cx.notify();
    }

    pub(crate) fn cancel_op(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(reply) = self.cancelled(id) {
            // (not now: the click that got us here may be in the window holding the dialog)
            cx.defer(move |cx| crate::conflict_dialog::dismiss_if(&reply, cx));
        }
        cx.notify();
    }

    /// Sends a card / strip away (a failure stays until this).
    pub(crate) fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        self.dismissed(id);
        cx.notify();
    }

    pub(crate) fn toggle_collapsed(&mut self, id: u64, cx: &mut Context<Self>) {
        self.collapsed_toggled(id);
        cx.notify();
    }

    /// The same answer for every name the copy asked about, from the strip or a card.
    pub(crate) fn answer(&mut self, id: u64, r: leaf_sys::fastcopy::Resolve, cx: &mut Context<Self>) {
        if let Some(reply) = self.answered(id, r) {
            // the dialog (if "Seç…" opened one) is answered by this: take it away
            cx.defer(move |cx| crate::conflict_dialog::dismiss_if(&reply, cx));
        }
        cx.notify();
    }

    /// "Seç…" on the strip or a card: the per-name dialog, in the window the click was in.
    pub(crate) fn choose_each(&mut self, id: u64, window: AnyWindowHandle, cx: &mut Context<Self>) {
        let Some(q) = self.ops.iter().find(|o| o.id == id).and_then(|o| o.question.clone()).filter(Question::pending) else { return };
        // (not now: the click is inside that window's update)
        cx.defer(move |cx| crate::conflict_dialog::show_shared(q.list, q.reply, Some(window), cx));
    }

    /// Opens the Status Center from a strip or card in `owner`.
    pub(crate) fn show_center(&mut self, owner: AnyWindowHandle, cx: &mut Context<Self>) {
        if !self.open {
            self.toggle(owner, cx);
        }
    }
}

/// What the Status Center button's ring and pulse are drawn from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RingState {
    pub running: bool,
    pub fraction: Option<f32>,
    pub since_end_ms: Option<u64>,
    /// The id of the run that ended (its fade is an animation under it).
    pub end_epoch: u64,
    /// The pulse's id and how many milliseconds old it is.
    pub pulse: Option<(u64, u64)>,
}

/// An operation as the views draw it: copied out of [`Ops`] so they hold nothing of it.
pub(crate) struct OpView {
    pub id: u64,
    /// The strip's sentence ("12 öğe kopyalanıyor: Belgeler"), the title when there is no better one.
    pub words: String,
    pub title: String,
    pub current: Option<String>,
    pub phase: OpPhase,
    /// `None` while the total is unknown.
    pub frac: Option<f32>,
    /// Bytes done and in all, when the engine counts them.
    pub bytes: Option<(u64, u64)>,
    pub pace: Pace,
    /// The last minute's speed, 0 ..= 1 a bar.
    pub bars: Vec<f32>,
    pub paused: bool,
    /// Its engine waits while paused: only then is a pause button drawn.
    pub pausable: bool,
    /// It can be stopped: only then is a Cancel button drawn.
    pub cancellable: bool,
    /// Names waiting for an answer: how many.
    pub question: Option<usize>,
    pub stage: Stage,
    pub collapsed: bool,
    pub open_dest: Option<std::path::PathBuf>,
    pub can_undo: bool,
    pub action: Option<ResultAction>,
    pub brief: xfer::Brief,
    /// A job of the download manager: its title opens the Downloads page on it.
    pub download: bool,
    /// What the job is, for an extension's progress bar visual.
    pub kind: crate::ext::OpKind,
}

impl OpState {
    fn view(&self) -> OpView {
        let running = self.phase == OpPhase::Running;
        let paused = running && self.paused.load(Ordering::Relaxed);
        let b = self.bytes.get();
        let outcome = match &self.phase {
            OpPhase::Running => None,
            OpPhase::Done => Some(Outcome::Done),
            OpPhase::Cancelled => Some(Outcome::Cancelled),
            OpPhase::Failed(_) => Some(Outcome::Failed),
        };
        let ran_ms = self.ended.unwrap_or_else(Instant::now).duration_since(self.started).as_millis() as u64;
        let since_end_ms = self.ended.map_or(0, |e| e.elapsed().as_millis() as u64);
        let question = self.question.as_ref().filter(|q| q.pending()).map(|q| q.count);
        let stage = xfer::card_stage(&xfer::CardIn { outcome, ran_ms, since_end_ms, asking: question.is_some(), dismissed: self.dismissed });
        let pace = if running && !paused { self.stats.pace(self.secs(), (self.done, self.total), b) } else { Pace::default() };
        let can_undo = self.can_undo();
        OpView {
            id: self.id,
            words: self.words.clone().unwrap_or_else(|| self.title.clone()),
            title: self.title.clone(),
            current: self.current.clone(),
            phase: self.phase.clone(),
            frac: (self.total > 0).then(|| (self.done as f32 / self.total as f32).clamp(0.0, 1.0)),
            bytes: (b.1 > 0).then_some(b),
            pace,
            bars: if stage == Stage::Running { self.stats.bars(self.secs()) } else { Vec::new() },
            paused,
            pausable: self.pausable,
            cancellable: self.cancellable,
            question,
            stage,
            collapsed: self.collapsed,
            open_dest: self.open_dest.clone(),
            can_undo,
            action: self.action.clone(),
            brief: xfer::Brief { running, noticed: ran_ms >= xfer::CARD_APPEAR_MS, asking: question.is_some(), failed: matches!(self.phase, OpPhase::Failed(_)), dismissed: self.dismissed },
            download: self.dl.is_some(),
            kind: self.kind,
        }
    }
}

/// Wakes the windows `ms` from now (a card appears or goes by the clock, not by an event).
fn notify_in(cx: &mut App, ops: &Entity<Ops>, ms: u64) {
    let ops = ops.clone();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_millis(ms)).await;
        ops.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

/// How often the windows are woken while something runs.
const TICK_MS: u64 = 1000;

/// While something runs, wakes the windows once a second. The speed and the time left are worked
/// out from the clock each time a window draws, and a window draws on progress reports: when a
/// disk or a share stops answering no report comes, and without this the last "45 MB/sn · ~12 sn"
/// would stay on screen. Stops by itself once nothing runs (nothing wakes anything when idle).
fn keep_ticking(cx: &mut App, ops: &Entity<Ops>) {
    let ops = ops.clone();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(Duration::from_millis(TICK_MS)).await;
            let go = ops.update(cx, |o, cx| {
                if o.running() == 0 {
                    o.ticking = false;
                    return false;
                }
                if o.wants_tick() {
                    cx.notify();
                }
                true
            });
            if !go {
                break;
            }
        }
    })
    .detach();
}

/// Starts a tracked operation. `work` runs on a new thread with COM initialized.
pub fn start(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
) {
    start_with(cx, title, work, None)
}

/// Called on the UI thread when the operation ends; `true` = it succeeded.
pub type OnDone = Box<dyn FnOnce(bool, &mut App)>;

/// Like [`start`], with a callback when the work is over (e.g. refresh a view after `git pull`).
pub fn start_with(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
) {
    start_with_id(cx, title, work, on_done);
}

/// [`start_with`] for a job that must not be cut in the middle (a commit): it shows no Cancel.
pub fn start_uncancellable(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
) {
    let id = start_with_id(cx, title, work, on_done);
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, cx| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            op.cancellable = false;
        }
        cx.notify();
    });
}

/// [`start_with`] giving the operation's id (0 when there is no Status Center), for
/// [`set_result`].
pub fn start_with_id(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
) -> u64 {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return 0 };
    // the mockup demo shows made-up folders: nothing is done to files while it runs
    if crate::mockup_demo::on() {
        log::warn!("LEAF_MOCKUP_DEMO: operation \"{title}\" not started");
        return 0;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    let bytes = Arc::new(ByteProgress::default());
    // questions about the operation go to the window it was started from
    let origin = cx.active_window();
    let (tx, mut rx) = mpsc::unbounded::<Ev>();
    let (id, tick) = entity.update(cx, |ops, cx| {
        let id = ops.next;
        ops.next += 1;
        ops.ops.push(OpState::new(id, title, cancel.clone(), paused.clone(), bytes.clone()));
        let tick = ops.began();
        // ring pictures an earlier colour left behind are given back to the toolkit now and then (see `transfer_view::release_retired`)
        crate::transfer_view::release_retired(cx);
        cx.notify();
        (id, tick)
    });
    if tick {
        keep_ticking(cx, &entity);
    }
    if crate::ext::active() {
        // (after the caller has marked the job a transfer, which tells its kind)
        let entity = entity.clone();
        cx.defer(move |cx| {
            let Some((kind, title)) = entity.read(cx).ops.iter().find(|o| o.id == id).map(|o| (o.kind, o.title.clone())) else { return };
            crate::ext::emit(cx, || crate::ext::Event::OperationStarted { id, kind, title });
        });
    }
    // the card is due once the operation has run a moment, the attention pulse is over a moment after it began
    notify_in(cx, &entity, xfer::CARD_APPEAR_MS + 50);
    notify_in(cx, &entity, xfer::PULSE_MS + 50);

    let ptx = tx.clone();
    let asking_cancel = cancel.clone();
    let last = std::sync::Mutex::new(Instant::now() - Duration::from_secs(1));
    let mut tracker = Tracker::new(
        Box::new(move |t, d, cur| {
            // ~20 updates/s max; item names always go through.
            let mut l = last.lock().unwrap();
            if cur.is_some() || l.elapsed() >= Duration::from_millis(50) || d >= t {
                *l = Instant::now();
                let _ = ptx.unbounded_send(Ev::Progress(t, d, cur));
            }
        }),
        cancel,
    );
    tracker.paused = paused;
    tracker.bytes = bytes;
    let atx = tx.clone();
    tracker.ask = Some(Box::new(move |list| {
        let (rtx, rrx) = std::sync::mpsc::channel();
        atx.unbounded_send(Ev::Ask(list.to_vec(), rtx)).ok()?;
        // no reply (the dialog went away) or the operation cancelled meanwhile = cancel
        loop {
            match rrx.recv_timeout(Duration::from_millis(200)) {
                Ok(answer) => return answer,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !asking_cancel.load(Ordering::Relaxed) => {}
                Err(_) => return None,
            }
        }
    }));
    let tracker = Arc::new(tracker);
    std::thread::Builder::new()
        .name("rf-op".into())
        .spawn(move || {
            leaf_sys::shell::ensure_com();
            // (a failure the shell's absence causes gets a sentence that says so: shellless.rs)
            // (a panic on a file's data ends the job as failed, with a message)
            let r = crate::guarded_result(|| work(tracker)).map_err(|e| crate::shellless::op_failure_text(&e));
            let _ = tx.unbounded_send(Ev::Done(r));
        })
        .ok();

    cx.spawn(async move |cx| {
        let mut ended = false;
        let mut ok = false;
        while let Some(first) = rx.next().await {
            let mut evs = vec![first];
            while let Ok(e) = rx.try_recv() {
                evs.push(e);
            }
            let mut finished = false;
            let mut lookup: Vec<std::path::PathBuf> = Vec::new();
            let mut asks = Vec::new();
            // what the extensions are told once this batch is applied (only built when one is registered)
            let mut told: Vec<crate::ext::Event> = Vec::new();
            let mut progressed = false;
            let mut speed: Option<u64> = None;
            let _ = entity.update(cx, |ops, cx| {
                if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
                    for e in evs {
                        match e {
                            Ev::Ask(list, reply) => {
                                op.current = Some(t!("Items with the same name exist at the destination").to_string());
                                // shared with the dialog: the strip or card of any window can answer too, the first answer wins
                                let reply = std::rc::Rc::new(std::cell::RefCell::new(Some(reply)));
                                op.question = Some(Question { count: list.len(), list: list.clone(), reply: reply.clone() });
                                asks.push((list, reply));
                            }
                            Ev::Progress(t, d, cur) => {
                                if t > 0 {
                                    op.total = t;
                                    op.done = d;
                                    op.stats.update(op.started.elapsed().as_secs_f64(), (d, t), op.bytes.get());
                                }
                                if cur.is_some() {
                                    op.current = cur;
                                }
                                progressed = t > 0;
                            }
                            Ev::Done(r) => {
                                finished = true;
                                op.ended = Some(Instant::now());
                                op.question = None;
                                ok = matches!(r, Ok(true));
                                op.phase = match r {
                                    Ok(true) => OpPhase::Done,
                                    Ok(false) => OpPhase::Cancelled,
                                    Err(e) => OpPhase::Failed(e),
                                };
                                op.done = op.total;
                                if let Some(n) = op.note.take() {
                                    let result = match op.phase {
                                        OpPhase::Done => crate::xfer_history::Outcome::Done,
                                        OpPhase::Cancelled => crate::xfer_history::Outcome::Cancelled,
                                        _ => crate::xfer_history::Outcome::Failed,
                                    };
                                    let reason = if let OpPhase::Failed(e) = &op.phase { Some(e.clone()) } else { None };
                                    crate::xfer_history::record_with(n, op.bytes.get().0, op.started.elapsed().as_millis() as u64, result, reason);
                                }
                                if matches!(op.phase, OpPhase::Failed(_)) {
                                    lookup = std::mem::take(&mut op.lock_paths);
                                }
                                if crate::ext::active() {
                                    told.push(crate::ext::Event::OperationFinished {
                                        id,
                                        kind: op.kind,
                                        title: op.title.clone(),
                                        result: match &op.phase {
                                            OpPhase::Done => crate::ext::OpResult::Done,
                                            OpPhase::Cancelled => crate::ext::OpResult::Cancelled,
                                            OpPhase::Failed(e) => crate::ext::OpResult::Failed(e.clone()),
                                            OpPhase::Running => crate::ext::OpResult::Done,
                                        },
                                        bytes: op.bytes.get().0,
                                        elapsed_ms: op.started.elapsed().as_millis() as u64,
                                    });
                                }
                            }
                        }
                    }
                    if progressed && !finished && crate::ext::active() {
                        let (bd, bt) = op.bytes.get();
                        let units = (op.done, op.total);
                        let pace = op.stats.pace(op.started.elapsed().as_secs_f64(), units, (bd, bt));
                        if let Some(sp) = pace.speed {
                            speed = Some(sp as u64);
                        }
                        told.push(crate::ext::Event::OperationProgress {
                            id,
                            kind: op.kind,
                            title: op.title.clone(),
                            items_done: op.done,
                            items_total: op.total,
                            bytes: (bt > 0).then_some((bd, bt)),
                            bytes_per_sec: pace.speed.map(|s| s as u64),
                            current: op.current.clone(),
                        });
                    }
                }
                if finished {
                    ops.ended_one();
                    crate::workspace::files_changed(cx, &[]);
                    crate::transfer_view::release_retired(cx);
                    if ops.ops.iter().any(|o| o.id == id && matches!(o.phase, OpPhase::Failed(_))) && !ops.open {
                        ops.unseen_failure = true;
                    }
                    // a failure that ends while the Status Center is open is in front of the user already: no strip or card for it
                    if ops.open
                        && let Some(op) = ops.ops.iter_mut().find(|o| o.id == id && matches!(o.phase, OpPhase::Failed(_)))
                    {
                        op.dismissed = true;
                    }
                    // keep a bounded history of finished operations (oldest finished go first)
                    while ops.ops.len() > HISTORY {
                        let Some(ix) = ops.ops.iter().position(|o| o.phase != OpPhase::Running && !o.resumable) else { break };
                        ops.ops.remove(ix);
                    }
                }
                cx.notify();
            });
            if crate::ext::active() {
                cx.update(|cx| {
                    for ev in told {
                        crate::ext::emit(cx, || ev);
                    }
                    if let Some(sp) = speed {
                        crate::ext::note_speed(id, sp, cx);
                    }
                    if finished {
                        crate::ext::forget_speed(id);
                    }
                    // (what a worker thread posted: the archive jobs)
                    crate::ext::pump(cx);
                });
            }
            for (list, reply) in asks {
                cx.update(|cx| {
                    let mode = cx.global::<crate::settings::Settings>().transfer_progress;
                    if crate::transfer_view::question_in_dialog(mode, !cx.windows().is_empty()) {
                        crate::conflict_dialog::show_shared(list, reply, origin, cx);
                    } else if let Some(w) = origin.or_else(|| cx.active_window()).or_else(|| cx.windows().first().copied()) {
                        // the question is on the strip or the card (every window's); the app comes forward as the dialog would have brought it
                        let _ = w.update(cx, |_, window, _| window.activate_window());
                    }
                });
            }
            if finished {
                ended = true;
                // a failure on files may be a file in use: ask (off the UI thread) which program holds them and say so on a second line
                if !lookup.is_empty() {
                    let found = cx.background_spawn(async move { leaf_sys::locks::who_locks(&lookup) }).await;
                    if !found.is_empty() {
                        let line = in_use_line(&found);
                        let _ = entity.update(cx, |ops, cx| {
                            if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id)
                                && let OpPhase::Failed(e) = &mut op.phase
                            {
                                e.push('\n');
                                e.push_str(&line);
                            }
                            cx.notify();
                        });
                    }
                }
                // the result card goes away by itself, and the ring and the pulse after the last one: wake the windows up then
                cx.update(|cx| {
                    notify_in(cx, &entity, xfer::CARD_CANCELLED_MS + 100);
                    notify_in(cx, &entity, xfer::CARD_DONE_MS + 100);
                    notify_in(cx, &entity, xfer::RING_FADE_MS + 100);
                });
                break;
            }
        }
        if !ended {
            // worker died without reporting (panic / spawn failure): don't spin forever
            let _ = entity.update(cx, |ops, cx| {
                if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
                    op.phase = OpPhase::Failed(t!("The operation ended unexpectedly").into());
                    op.ended = Some(Instant::now());
                    op.question = None;
                }
                ops.ended_one();
                ops.unseen_failure |= !ops.open;
                cx.notify();
            });
        }
        let _ = cx.update(|cx| crate::background::op_finished(&entity, id, cx));
        if let Some(done) = on_done {
            let _ = cx.update(|cx| done(ok, cx));
        }
    })
    .detach();
    id
}

/// Gives a finished operation its final words and, optionally, one button (the folder
/// organizer: "12 dosya düzenlendi" and "Geri al"). `title: None` keeps the title.
pub fn set_result(cx: &mut App, id: u64, title: Option<String>, action: Option<ResultAction>) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, cx| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            if let Some(t) = title {
                op.title = t;
            }
            op.action = action;
        }
        cx.notify();
    });
}

/// A button on the card while the operation runs ("Limit speed" on a download), see [`OpState::live`]; [`set_result`] replaces it at the end.
pub fn set_live_action(cx: &mut App, id: u64, action: ResultAction) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, cx| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            op.action = Some(action);
            op.live = true;
        }
        cx.notify();
    });
}

/// Takes a finished operation off the list (an automatic run that found nothing to do should
/// not leave a row behind).
pub fn remove(cx: &mut App, id: u64) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, cx| {
        ops.ops.retain(|o| o.id != id || o.phase == OpPhase::Running);
        cx.notify();
    });
}

fn short(p: &Path) -> String {
    rf_core::history::display_name(p)
}

/// Copy/move with progress in the Status Center.
pub fn transfer(cx: &mut App, kind: Transfer, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf) {
    transfer_ex(cx, kind, sources, dest, true)
}

/// Like [`transfer`], then `after` on the UI thread with the items that arrived at the top of
/// `dest` (new copies, merged folders), e.g. to select them.
pub fn transfer_then(cx: &mut App, kind: Transfer, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, after: impl FnOnce(Vec<std::path::PathBuf>, &mut App) + 'static) {
    transfer_inner(cx, kind, sources, dest, Record::New, Some(Box::new(move |_, arrived, cx| after(arrived, cx))));
}

/// [`transfer_then`] that also hands `after` whether the job ended successfully.
pub fn transfer_ended(cx: &mut App, kind: Transfer, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, after: impl FnOnce(bool, Vec<std::path::PathBuf>, &mut App) + 'static) {
    transfer_inner(cx, kind, sources, dest, Record::New, Some(Box::new(after)));
}

/// Pastes the clipboard's VIRTUAL files into `dest`: files that exist only in the program that copied them, which hands their bytes
/// over while they are written (`leaf_sys::vfiles`, which says what is written and what never is). A tracked operation like a copy:
/// its progress is in bytes when the source told the sizes and in files when it did not, and it can be cancelled. Then `after` on
/// the UI thread with the top-level items that arrived. Not into an archive.
pub fn paste_virtual(cx: &mut App, dest: std::path::PathBuf, after: impl FnOnce(Vec<std::path::PathBuf>, &mut App) + 'static) {
    if crate::archive_view::split(&dest).is_some() {
        return;
    }
    let title = format!("{}: {}", t!("Pasting"), short(&dest));
    let unread = t!("Could not be read from the source").to_string();
    let arrived = Arc::new(std::sync::Mutex::new(Vec::new()));
    let out = arrived.clone();
    start_with(
        cx,
        title,
        move |t| {
            let got = leaf_sys::vfiles::paste_clipboard(
                &dest,
                &mut |p| {
                    let current = p.current.map(str::to_string);
                    if p.bytes.1 > 0 {
                        t.bytes.set(p.bytes.0, p.bytes.1);
                        (t.on_progress)(1000, (u128::from(p.bytes.0.min(p.bytes.1)) * 1000 / u128::from(p.bytes.1)) as u32, current);
                    } else {
                        (t.on_progress)(p.files.1.max(1) as u32, p.files.0 as u32, current);
                    }
                },
                &t.cancel,
            )?;
            if !got.arrived.is_empty() {
                crate::undo::more::push_final(t!("Paste"));
            }
            *out.lock().unwrap() = got.arrived;
            if got.failed > 0 {
                anyhow::bail!("{unread} ({}): {}", got.failed, got.first_error.unwrap_or_default());
            }
            Ok(!got.cancelled)
        },
        Some(Box::new(move |_, cx| {
            let list = std::mem::take(&mut *arrived.lock().unwrap());
            after(list, cx)
        })),
    );
}

/// What becomes of a transfer's (source, result) pairs.
pub enum Record {
    No,
    /// A new step on the undo list.
    New,
    /// An undo or redo: handed over on the job's thread when the engine is done; what it returns is the job's error.
    Replay(Landed),
}

pub type Landed = Box<dyn FnOnce(&[(std::path::PathBuf, std::path::PathBuf)]) -> Option<String> + Send>;

/// An undo's or redo's copy or move. `after` runs on the UI thread however it ended, also when it was never started
/// (`landed` has not run then).
pub fn transfer_replay(
    cx: &mut App,
    kind: Transfer,
    sources: Vec<std::path::PathBuf>,
    dest: std::path::PathBuf,
    landed: impl FnOnce(&[(std::path::PathBuf, std::path::PathBuf)]) -> Option<String> + Send + 'static,
    after: impl FnOnce(bool, &mut App) + 'static,
) {
    transfer_inner(cx, kind, sources, dest, Record::Replay(Box::new(landed)), Some(Box::new(|ok, _, cx| after(ok, cx))));
}

/// `record = false` for what must not land on the undo stack.
pub fn transfer_ex(cx: &mut App, kind: Transfer, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, record: bool) {
    transfer_inner(cx, kind, sources, dest, if record { Record::New } else { Record::No }, None);
}

/// `sources` as (those the job is for, those a move would leave where they are: they are in `dest` already). A copy takes all of
/// them: into their own folder it makes a second one.
fn split_stayers(kind: Transfer, sources: Vec<std::path::PathBuf>, dest: &Path) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    sources.into_iter().partition(|s| kind != Transfer::Move || !s.parent().is_some_and(|p| rf_core::pathkey::same_path(p, dest)))
}

#[allow(clippy::type_complexity)]
fn transfer_inner(
    cx: &mut App,
    kind: Transfer,
    sources: Vec<std::path::PathBuf>,
    dest: std::path::PathBuf,
    record: Record,
    after: Option<Box<dyn FnOnce(bool, Vec<std::path::PathBuf>, &mut App)>>,
) {
    // moved into the folder they are in: the engines skip them, and the job then said "Completed" though nothing happened
    let (sources, stayed) = split_stayers(kind, sources, &dest);
    if sources.is_empty() && !stayed.is_empty() {
        let text = if stayed.len() == 1 {
            t!("It is already in this folder, so nothing was moved.")
        } else {
            t!("They are already in this folder, so nothing was moved.")
        };
        crate::hosts_ui::notice_anywhere(t!("Move"), text.to_string(), cx);
        return;
    }
    // to another drive: the selection's size against the target's free space first (asks before starting when it will not fit)
    if crate::space_check::needed(kind, &sources, &dest) {
        return measure_then_run(cx, kind, sources, dest, record, after);
    }
    transfer_run(cx, kind, sources, dest, record, after)
}

/// Counting a big or slow tree takes a while: it is a job of its own, seen and cancellable, so nobody pastes a second time.
#[allow(clippy::type_complexity)]
fn measure_then_run(
    cx: &mut App,
    kind: Transfer,
    sources: Vec<std::path::PathBuf>,
    dest: std::path::PathBuf,
    record: Record,
    after: Option<Box<dyn FnOnce(bool, Vec<std::path::PathBuf>, &mut App)>>,
) {
    let words = match kind {
        Transfer::Copy => t!("Preparing to copy {items}: {dest}"),
        Transfer::Move => t!("Preparing to move {items}: {dest}"),
    }
    .replace("{items}", &crate::i18n::items(sources.len()))
    .replace("{dest}", &short(&dest));
    let short_by = Arc::new(std::sync::Mutex::new(None));
    let found = short_by.clone();
    let (measured, to) = (sources.clone(), dest.clone());
    let own_id = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let own_id_done = own_id.clone();
    let id = start_with_id(cx, words.clone(), move |t| {
        (t.on_progress)(0, 0, Some(t!("Counting the files…").to_string()));
        *found.lock().unwrap() = crate::space_check::shortfall(kind, &measured, &to, &t.cancel);
        Ok(!t.cancel.load(Ordering::Relaxed))
    }, Some(Box::new(move |ok, cx: &mut App| {
        let go = move |yes: bool, cx: &mut App| {
            if yes {
                transfer_run(cx, kind, sources, dest, record, after);
            } else if let (Record::Replay(_), Some(after)) = (record, after) {
                // (an undo that was not started is not used up: it has to hear of it)
                after(false, Vec::new(), cx);
            }
        };
        if !ok {
            return go(false, cx);
        }
        // (the transfer's own row takes over)
        remove(cx, own_id_done.get());
        let short_by = short_by.lock().unwrap().take();
        match short_by {
            Some((need, free)) => crate::space_check::ask(cx, need, free, go),
            None => go(true, cx),
        }
    })));
    own_id.set(id);
    set_extras(cx, id, Some(words), None, None);
}

#[allow(clippy::type_complexity)]
fn transfer_run(
    cx: &mut App,
    kind: Transfer,
    sources: Vec<std::path::PathBuf>,
    dest: std::path::PathBuf,
    record: Record,
    after: Option<Box<dyn FnOnce(bool, Vec<std::path::PathBuf>, &mut App)>>,
) {
    // into a folder inside an archive: add to the archive (copy semantics; RAR/ISO refuse)
    if let Some((archive, inner)) = crate::archive_view::split(&dest) {
        if crate::archive_view::refuse_read_only(cx, &archive) {
            return;
        }
        crate::archive_view::add_into(cx, archive, inner, sources);
        if kind == Transfer::Move {
            crate::archive_view::say_originals_stay(cx);
        }
        return;
    }
    let verb = match kind {
        Transfer::Copy => t!("Copying"),
        Transfer::Move => t!("Moving"),
    };
    let title = format!("{verb}: {} → {}", crate::i18n::items(sources.len()), short(&dest));
    let s = cx.global::<crate::settings::Settings>();
    let (fast, verify, limit) = (s.fast_file_ops, s.copy_verify.engine(), u64::from(s.copy_speed_limit) << 20);
    leaf_sys::fastcopy::DROP_WSL_ZONE.store(s.wsl_drop_zone, std::sync::atomic::Ordering::Relaxed);
    let arrived = Arc::new(std::sync::Mutex::new(Vec::<std::path::PathBuf>::new()));
    let landed = arrived.clone();
    let top = dest.clone();
    // a move re-keys the tags of what it moved (a copy leaves the copy untagged); undo and redo of moves come through here too
    let tag_moves = Arc::new(std::sync::Mutex::new(Vec::<(std::path::PathBuf, std::path::PathBuf)>::new()));
    let tag_moves_out = tag_moves.clone();
    // refused with "access denied": the finished card offers the same transfer again as administrator
    let denied = Arc::new(AtomicBool::new(false));
    let denied_seen = denied.clone();
    let own_id = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let own_id_done = own_id.clone();
    let (retry_sources, retry_dest) = (sources.clone(), dest.clone());
    let recorded = matches!(record, Record::New);
    // a move that left originals behind: the finished card offers to remove them again
    let stayed = Arc::new(std::sync::Mutex::new(None));
    let (stayed_seen, stayed_dest) = (stayed.clone(), dest.clone());
    // (what a second try removes joins this job's own undo step)
    let step = crate::undo::next_job();
    let on_done: Option<OnDone> = Some(Box::new(move |ok, cx: &mut App| {
        if denied_seen.load(Ordering::Relaxed) {
            offer_admin(cx, own_id_done.get(), move |cx| crate::admin::retry_transfer(cx, kind, retry_sources.clone(), retry_dest.clone(), recorded));
        }
        if let Some(left) = stayed_seen.lock().unwrap().take() {
            offer_removal(cx, own_id_done.get(), left, stayed_dest, recorded.then_some(step));
        }
        crate::tags::follow(cx, &std::mem::take(&mut *tag_moves.lock().unwrap()));
        if let Some(f) = after {
            f(ok, std::mem::take(&mut *arrived.lock().unwrap()), cx);
        }
    }));
    // the strip's sentence, what the finished card opens, and the mark that tells its "Geri al" which undo record is its own
    let words = match kind {
        Transfer::Copy => t!("Copying {items}: {dest}"),
        Transfer::Move => t!("Moving {items}: {dest}"),
    }
    .replace("{items}", &crate::i18n::items(sources.len()))
    .replace("{dest}", &short(&dest));
    let open_dest = dest.clone();
    let mark = Arc::new(std::sync::Mutex::new(None::<std::path::PathBuf>));
    let marker = mark.clone();
    let lock_paths = sources.clone();
    // only leaf's own engine waits while the pause flag is set; the system's does not look at it
    let pausable = cfg!(not(windows)) || fast && leaf_sys::fastcopy::own_engine(&sources, &dest);
    let note_what = match sources.as_slice() {
        [one] => one.file_name().map_or_else(|| one.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned()),
        many => crate::i18n::items(many.len()),
    };
    let note_from = sources.first().and_then(|p| p.parent()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let note_to = dest.to_string_lossy().into_owned();
    if kind == Transfer::Move && crate::ext::active() && sources.first().and_then(|p| p.parent()) != Some(dest.as_path()) {
        crate::ext::rows_leaving(crate::ext::LeaveCause::Move, sources.first().and_then(|p| p.parent()).map(|p| p.to_path_buf()), &sources, cx);
    }
    let id = start_with_id(cx, title, move |t| {
        t.set_verify(verify);
        t.limit.store(limit, Ordering::Relaxed);
        // our engine (conflicts asked in one list); Windows' engine when it is turned off
        let r = if fast {
            leaf_sys::fastcopy::transfer(kind, &sources, &dest, t.clone())
        } else {
            fileops::transfer_tracked(kind, &sources, &dest, t.clone())
        };
        if r.as_ref().is_err_and(crate::admin::denied) {
            denied.store(true, Ordering::Relaxed);
        }
        *stayed.lock().unwrap() = stayed_in(&r);
        let pairs = t.results.lock().unwrap().clone();
        if matches!(r, Ok(true)) {
            use crate::usage::{Counter, bump};
            bump(if kind == Transfer::Copy { Counter::FilesCopied } else { Counter::FilesMoved }, sources.len() as u64);
            bump(Counter::BytesCopied, t.bytes.get().0);
        }
        // what now sits directly in the destination: the new item, or the folder a merge went into
        let mut tops: Vec<std::path::PathBuf> = Vec::new();
        for (_, dst) in &pairs {
            if let Some(first) = dst.strip_prefix(&top).ok().and_then(|rel| rel.components().next()) {
                let p = top.join(first);
                if !tops.contains(&p) {
                    tops.push(p);
                }
            }
        }
        *landed.lock().unwrap() = tops;
        if kind == Transfer::Move {
            // only what really left its old place (a cancelled or half-failed move leaves the rest where it was)
            *tag_moves_out.lock().unwrap() = crate::tags::settled(pairs.clone());
        }
        match record {
            Record::New if !pairs.is_empty() => {
                *marker.lock().unwrap() = pairs.first().map(|(_, made)| made.clone());
                crate::undo::push(crate::undo::of_job(crate::undo::transferred(kind, pairs), step));
            }
            Record::Replay(landed) => {
                if let Some(said) = landed(&pairs) {
                    return r.and(Err(anyhow::anyhow!(said)));
                }
            }
            _ => {}
        }
        r
    }, on_done);
    own_id.set(id);
    set_extras(cx, id, Some(words), Some(open_dest), recorded.then_some(mark));
    set_lock_paths(cx, id, lock_paths);
    if pausable {
        set_pausable(cx, id);
    }
    set_transfer(cx, id, crate::xfer_history::Note::new(if kind == Transfer::Copy { crate::xfer_history::Kind::Copy } else { crate::xfer_history::Kind::Move }, note_what, note_from, note_to));
}

fn stayed_in(r: &anyhow::Result<bool>) -> Option<leaf_sys::fastcopy::Stayed> {
    r.as_ref().err().and_then(|e| e.downcast_ref::<leaf_sys::fastcopy::Stayed>()).cloned()
}

/// The card of a move that left originals behind gets "Try again". `step`: what goes then belongs to that job's undo step.
fn offer_removal(cx: &mut App, id: u64, left: leaf_sys::fastcopy::Stayed, dest: std::path::PathBuf, step: Option<u64>) {
    if id == 0 {
        return;
    }
    let again: std::rc::Rc<dyn Fn(&mut App)> = std::rc::Rc::new(move |cx: &mut App| {
        remove(cx, id);
        remove_originals(cx, left.clone(), dest.clone(), step);
    });
    set_result(cx, id, None, Some((t!("Try again").to_string(), again)));
}

fn remove_originals(cx: &mut App, left: leaf_sys::fastcopy::Stayed, dest: std::path::PathBuf, step: Option<u64>) {
    let title = format!("{} {}", t!("Removing the originals:"), crate::i18n::items(left.files.len().max(1)));
    let stayed = Arc::new(std::sync::Mutex::new(None));
    let moved = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (stayed_seen, moved_seen) = (stayed.clone(), moved.clone());
    let journal = left.journal.clone();
    let own_id = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let own_id_done = own_id.clone();
    let id = start_with_id(cx, title, move |_| {
        let (removed, still) = leaf_sys::fastcopy::remove_left(&left);
        *moved.lock().unwrap() = removed.clone();
        if let Some(step) = step.filter(|_| !removed.is_empty()) {
            crate::undo::push_moved(step, removed);
        }
        match still {
            Some(still) => {
                *stayed.lock().unwrap() = Some(still.clone());
                Err(still.into())
            }
            None => {
                // (a resumed move: it is finished now, and the next start must not offer it as cut off)
                if let Some(journal) = &left.journal {
                    leaf_sys::fastcopy::discard(journal);
                }
                Ok(true)
            }
        }
    }, Some(Box::new(move |_, cx| {
        if let Some(left) = stayed_seen.lock().unwrap().take() {
            offer_removal(cx, own_id_done.get(), left, dest, step);
        }
        crate::tags::follow(cx, &std::mem::take(&mut *moved_seen.lock().unwrap()));
    })));
    own_id.set(id);
    if let Some(journal) = journal {
        set_journal(cx, id, journal);
    }
}

/// A failed operation's card gets "Retry as administrator" (the click starts the helper, or uses the one that runs).
fn offer_admin(cx: &mut App, id: u64, retry: impl Fn(&mut App) + 'static) {
    // (an install that cannot do it, per user: no button; the dialogs of rename, new folder and save say why)
    if id == 0 || crate::admin::blocked().is_some() {
        return;
    }
    set_result(cx, id, None, Some((t!("Retry as administrator").to_string(), std::rc::Rc::new(retry))));
}

/// The job's engine waits while its pause flag is set, so "Pause all" can hold it. While "Pause all" is on, a job that starts
/// and can wait is held at once. A download is marked with [`set_transfer`] first: the page's "Pause all" holds only those.
pub fn set_pausable(cx: &mut App, id: u64) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, cx| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            op.pausable = true;
            let download = op.dl.is_some();
            if let Some(all) = &mut ops.all_paused
                && let Some(by) = all.holds_new(download)
                && !op.paused.load(Ordering::Relaxed)
            {
                op.paused.store(true, Ordering::Relaxed);
                op.stats.pause();
                set_holder(&op.paused, Some(by));
                all.held.push(id);
            }
        }
        cx.notify();
    });
}

/// The pause flag of a job, for the saved queue that keeps it.
pub fn pause_flag(cx: &App, id: u64) -> Option<Arc<AtomicBool>> {
    let entity = cx.try_global::<OpsGlobal>().map(|g| g.0.clone())?;
    entity.read(cx).ops.iter().find(|o| o.id == id).map(|o| o.paused.clone())
}

/// A download the page's "Pause all" held when leaf was closed is held again, for "Resume all" to let go. New jobs are not
/// held by this.
pub fn hold_again(cx: &mut App, id: u64) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, cx| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            if !op.paused.swap(true, Ordering::Relaxed) {
                op.stats.pause();
            }
            set_holder(&op.paused, Some(Holder::Page));
            let all = ops.all_paused.get_or_insert_with(|| AllPause { since: Instant::now(), held: Vec::new(), downloads: None, others: false });
            if !all.held.contains(&id) {
                all.held.push(id);
            }
        }
        cx.notify();
    });
}

/// Writes the pause marks into the saved queues.
fn persist_marks() {
    crate::downloads::persist_soon();
    crate::usenet::persist();
    crate::torrent::persist();
}

/// "Pause all" / "Resume all": the command and the status bar's switch.
pub fn set_pause_all(cx: &mut App, on: bool) {
    press(cx, if on { Press::PauseAll(Holder::Bar) } else { Press::ResumeAll(Holder::Bar) });
}

/// "Pause all" / "Resume all" of the Downloads page: downloads only, never a copy, a move or another job.
pub fn set_pause_downloads(cx: &mut App, on: bool) {
    press(cx, if on { Press::PauseAll(Holder::Page) } else { Press::ResumeAll(Holder::Page) });
}

fn press(cx: &mut App, press: Press) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    let hold_new = entity.update(cx, |ops, cx| {
        ops.press_all(press);
        cx.notify();
        ops.all_paused.as_ref().is_some_and(|a| a.downloads.is_some())
    });
    // the Usenet queue holds its waiting jobs back too, as its own "Pause all" does (only when the user had not paused it already)
    if hold_new {
        if !leaf_nzb::queue::all_paused() {
            crate::usenet::pause_all(true);
            USENET_BY_ALL.store(true, Ordering::Relaxed);
        }
    } else if USENET_BY_ALL.swap(false, Ordering::Relaxed) {
        crate::usenet::pause_all(false);
    }
    persist_marks();
}

static USENET_BY_ALL: AtomicBool = AtomicBool::new(false);

/// Marks a running job as a transfer: when it ends, it is written to the history of transfers.
pub fn set_transfer(cx: &mut App, id: u64, note: crate::xfer_history::Note) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, _| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            if let Some(via) = note.via {
                op.dl = Some(DlMeta { via, name: note.what.clone(), from: note.from.clone(), to: note.to.clone(), saved: note.saved.clone(), queue: None });
            }
            if op.kind == crate::ext::OpKind::Other {
                use crate::xfer_history::Kind;
                op.kind = match note.kind {
                    Kind::Copy => crate::ext::OpKind::Copy,
                    Kind::Move => crate::ext::OpKind::Move,
                    Kind::Download => crate::ext::OpKind::Download,
                    Kind::Upload => crate::ext::OpKind::Upload,
                };
            }
            op.note = Some(note);
        }
    });
}

/// The download manager's own queue (Usenet) for a job: what moves it up or down and sets its priority.
pub fn set_download_queue(cx: &mut App, id: u64, queue: std::rc::Rc<dyn Fn(QueueAct)>) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, _| {
        if let Some(d) = ops.ops.iter_mut().find(|o| o.id == id).and_then(|o| o.dl.as_mut()) {
            d.queue = Some(queue);
        }
    });
}

/// Moves a job in its own queue (see [`set_download_queue`]).
pub fn queue_act(cx: &mut App, id: u64, act: QueueAct) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    let q = entity.read(cx).ops.iter().find(|o| o.id == id).and_then(|o| o.dl.as_ref()).and_then(|d| d.queue.clone());
    if let Some(q) = q {
        q(act);
    }
    entity.update(cx, |_, cx| cx.notify());
}

impl Ops {
    /// The download manager's jobs, running and ended (the ended stay while the Status Center keeps them), oldest first.
    pub fn downloads(&self) -> Vec<LiveDl> {
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        self.ops
            .iter()
            .filter_map(|o| {
                let d = o.dl.as_ref()?;
                let v = o.view();
                Some(LiveDl {
                    id: o.id,
                    via: d.via,
                    name: d.name.clone(),
                    from: d.from.clone(),
                    to: d.to.clone(),
                    saved: d.saved.as_ref().map(|f| f()).unwrap_or_default(),
                    phase: o.phase.clone(),
                    paused: v.paused,
                    current: o.current.clone(),
                    bytes: v.bytes.or_else(|| Some(o.bytes.get()).filter(|b| b.0 > 0)),
                    frac: v.frac,
                    speed: v.pace.speed,
                    eta_secs: v.pace.eta_secs,
                    started_ms: now_ms - o.started.elapsed().as_millis() as i64,
                    retry: o.action.clone().filter(|(label, _)| *label == t!("Retry")),
                    can_queue: d.queue.is_some(),
                })
            })
            .collect()
    }
}

/// The running jobs' pace for Home's transfers widget: (title, speed bars of the last minute, bytes a second).
pub fn live_paces(ops: &Ops) -> Vec<(String, Vec<f32>, Option<f64>)> {
    ops.ops.iter().filter(|o| o.phase == OpPhase::Running).map(|o| {
        let v = o.view();
        (v.title, v.bars, v.pace.speed)
    }).collect()
}

/// Words for the strip, a folder for the finished card to open, and the mark that tells the
/// card's "Geri al" which undo record is this operation's own (see `undo::last_made`).
pub fn set_extras(cx: &mut App, id: u64, words: Option<String>, open_dest: Option<std::path::PathBuf>, undo_mark: Option<Arc<std::sync::Mutex<Option<std::path::PathBuf>>>>) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, cx| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            op.words = words;
            op.open_dest = open_dest;
            op.undo_mark = undo_mark;
        }
        cx.notify();
    });
}

/// A copy or move cut off by a crash or a shutdown: asked about once the main window is up
/// (Resume / Discard / Later), one job at a time.
pub fn offer_resume(cx: &mut App) {
    let found = cx.background_spawn(async {
        // let the window settle first; the scan itself is a directory listing
        std::thread::sleep(std::time::Duration::from_millis(700));
        leaf_sys::fastcopy::interrupted()
    });
    cx.spawn(async move |cx| {
        let list = found.await;
        cx.update(|cx| {
            // (one that waits in a row already is resumed from there)
            let Some(job) = list.into_iter().find(|j| !has_row(cx, &j.journal)) else { return };
            let Some(w) = cx.active_window().or_else(|| cx.windows().first().copied()) else { return };
            let _ = w.update(cx, |_, window, cx| ask_resume(job, window, cx));
        });
    })
    .detach();
}

fn ask_resume(job: leaf_sys::fastcopy::Interrupted, window: &mut gpui_kit::Window, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let title = match job.kind {
        Transfer::Copy => t!("A copy was cut off"),
        Transfer::Move => t!("A move was cut off"),
    };
    let what = format!("{} → {}", crate::i18n::items(job.sources.len()), short(&job.dest));
    let msg = format!(
        "{what}\n{} / {} {}\n\n{}",
        job.done.min(job.files),
        job.files,
        t!("files done"),
        t!("Carry on where it stopped? Files already done are checked against their sources again; partly copied ones are copied again.")
    );
    let (j1, j2) = (job.clone(), job.clone());
    crate::prompt::show(
        title,
        Some(msg),
        None,
        vec![
            Button::new(t!("Resume"), Kind::Primary, move |_, _, cx| {
                resume_job(cx, j1.clone());
                offer_resume(cx);
                Ok(())
            }),
            Button::new(t!("Discard"), Kind::Normal, move |_, _, cx| {
                // what was copied stays where it is
                leaf_sys::fastcopy::discard(&j2.journal);
                offer_resume(cx);
                Ok(())
            }),
            Button::new(t!("Later"), Kind::Normal, |_, _, cx| {
                list_for_later(cx);
                Ok(())
            }),
        ],
        window,
        cx,
    );
}

/// "Later": every cut-off job gets a row in the Status Center, to be resumed from there without a restart.
fn list_for_later(cx: &mut App) {
    let found = cx.background_spawn(async { leaf_sys::fastcopy::interrupted() });
    cx.spawn(async move |cx| {
        let list = found.await;
        cx.update(|cx| {
            for job in list {
                if has_row(cx, &job.journal) {
                    continue;
                }
                let journal = job.journal.clone();
                let what = match job.kind {
                    Transfer::Copy => t!("A copy was cut off"),
                    Transfer::Move => t!("A move was cut off"),
                };
                let title = format!("{what}: {} → {}", crate::i18n::items(job.sources.len()), short(&job.dest));
                let own_id = std::rc::Rc::new(std::cell::Cell::new(0u64));
                let own_id_done = own_id.clone();
                let waiting = t!("Not finished. Resume it here when you are ready.");
                let id = start_with_id(cx, title, move |_| Err(anyhow::anyhow!(waiting)), Some(Box::new(move |_, cx| offer_again(cx, own_id_done.get(), job))));
                own_id.set(id);
                set_journal(cx, id, journal);
            }
        });
    })
    .detach();
}

/// Whether a row already offers, or carries on, the job of this journal: two would finish it twice.
fn has_row(cx: &App, journal: &std::path::Path) -> bool {
    cx.try_global::<OpsGlobal>().is_some_and(|g| g.0.read(cx).ops.iter().any(|o| o.journal.as_deref() == Some(journal)))
}

fn set_journal(cx: &mut App, id: u64, journal: std::path::PathBuf) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, _| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            op.journal = Some(journal);
        }
    });
}

/// The row of a cut-off job gets "Resume", and stays until that is used.
fn offer_again(cx: &mut App, id: u64, job: leaf_sys::fastcopy::Interrupted) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    let again: std::rc::Rc<dyn Fn(&mut App)> = std::rc::Rc::new(move |cx: &mut App| {
        remove(cx, id);
        resume_job(cx, job.clone());
    });
    entity.update(cx, |ops, _| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            op.resumable = true;
        }
    });
    set_result(cx, id, None, Some((t!("Resume").to_string(), again)));
}

/// Carries a cut-off job on in the Status Center, with its original plan.
pub fn resume_job(cx: &mut App, job: leaf_sys::fastcopy::Interrupted) {
    let verb = match job.kind {
        Transfer::Copy => t!("Copying"),
        Transfer::Move => t!("Moving"),
    };
    let title = format!("{verb}: {} → {}", crate::i18n::items(job.sources.len()), short(&job.dest));
    let limit = u64::from(cx.global::<crate::settings::Settings>().copy_speed_limit) << 20;
    let kind = job.kind;
    let moved = Arc::new(std::sync::Mutex::new(Vec::new()));
    let moved_out = moved.clone();
    let stayed = Arc::new(std::sync::Mutex::new(None));
    let (stayed_seen, dest) = (stayed.clone(), job.dest.clone());
    let unfinished = job.clone();
    let journal = job.journal.clone();
    let own_id = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let own_id_done = own_id.clone();
    let step = crate::undo::next_job();
    let id = start_with_id(cx, title, move |t| {
        t.limit.store(limit, Ordering::Relaxed);
        // (finished or discarded by now: there is nothing to do, and nothing to record over what can be redone)
        if !job.journal.exists() {
            return Ok(true);
        }
        let r = leaf_sys::fastcopy::resume(&job.journal, t.clone());
        // Ctrl+Z takes back what this job did, not something older
        let pairs = t.results.lock().unwrap().clone();
        if kind == Transfer::Move {
            *moved_out.lock().unwrap() = crate::tags::settled(pairs.clone());
        }
        if !pairs.is_empty() {
            crate::undo::push_resumed(crate::undo::of_job(crate::undo::transferred(kind, pairs), step));
        } else if matches!(r, Ok(true)) {
            crate::undo::more::push_final(if kind == Transfer::Copy { t!("Copy") } else { t!("Move") });
        }
        *stayed.lock().unwrap() = stayed_in(&r);
        r
    }, Some(Box::new(move |ok, cx| {
        if let Some(left) = stayed_seen.lock().unwrap().take() {
            offer_removal(cx, own_id_done.get(), left, dest, Some(step));
        } else if !ok && unfinished.journal.exists() {
            // (the engine kept the journal: it can be carried on)
            offer_again(cx, own_id_done.get(), unfinished);
        }
        crate::tags::follow(cx, &std::mem::take(&mut *moved.lock().unwrap()));
    })));
    own_id.set(id);
    set_journal(cx, id, journal);
    set_pausable(cx, id);
}

pub fn archive_progress_pub(t: &Tracker) -> impl FnMut(rf_archive::Progress) + '_ {
    archive_progress(t)
}

/// Archive progress (bytes) → tracker units (permille, fits u32).
fn archive_progress(t: &Tracker) -> impl FnMut(rf_archive::Progress) + '_ {
    move |p: rf_archive::Progress| {
        let total = p.total_bytes.max(1);
        let done = (p.done_bytes.min(total) * 1000 / total) as u32;
        // the bytes too, for a speed in MB/s
        t.bytes.set(p.done_bytes, p.total_bytes);
        (t.on_progress)(1000, done, Some(p.current))
    }
}

/// Where an archive from the file list is extracted.
#[derive(Debug, Clone, PartialEq)]
pub enum ExtractTo {
    /// Its own folder, as is.
    Here,
    /// A new folder named after it, next to it.
    Named,
    /// Its own folder when everything in it is under one folder (or it is a single file),
    /// otherwise a new folder named after it.
    Smart,
    /// This folder, as is.
    Into(std::path::PathBuf),
    /// "Smart", inside this folder (several archives extracted to a chosen folder).
    SmartInto(std::path::PathBuf),
}

/// Extracts each archive as its own job. Protected ones ask for their password one after the
/// other (probed off the UI thread); the others start at once.
pub fn extract_to(cx: &mut App, archives: Vec<std::path::PathBuf>, to: ExtractTo) {
    let probe = cx.background_spawn({
        let list = archives.clone();
        async move { list.iter().map(|a| crate::archive_view::needs_password_now(a)).collect::<Vec<bool>>() }
    });
    cx.spawn(async move |cx| {
        let need = probe.await;
        cx.update(|cx| {
            let mut ask = Vec::new();
            for (a, need) in archives.into_iter().zip(need) {
                if need { ask.push(a) } else { extract_now(cx, a, to.clone()) }
            }
            ask.reverse();
            ask_then_extract(cx, ask, to);
        });
    })
    .detach();
}

/// Asks for a folder (Windows' folder dialog) and extracts the archives there: one archive as
/// is, several each the "smart" way (its own folder, unless it already is one folder).
pub fn extract_pick(cx: &mut App, archives: Vec<std::path::PathBuf>) {
    if archives.is_empty() {
        return;
    }
    let (tx, rx) = futures::channel::oneshot::channel::<Option<std::path::PathBuf>>();
    let title = t!("Folder to extract to").to_string();
    leaf_sys::sta::run(move |owner| {
        let _ = tx.send(leaf_sys::dialogs::pick(owner, &title, leaf_sys::dialogs::Pick::Folder));
    });
    cx.spawn(async move |cx| {
        let Ok(Some(dir)) = rx.await else { return };
        cx.update(|cx| {
            let to = if archives.len() == 1 { ExtractTo::Into(dir) } else { ExtractTo::SmartInto(dir) };
            extract_to(cx, archives, to);
        });
    })
    .detach();
}

/// Asks for the password of the last archive of `rest`, starts it, and goes on with the others.
fn ask_then_extract(cx: &mut App, mut rest: Vec<std::path::PathBuf>, to: ExtractTo) {
    let Some(archive) = rest.pop() else { return };
    if let Some(w) = cx.active_window() {
        let (a, t, r) = (archive.clone(), to.clone(), rest.clone());
        let asked = w
            .update(cx, |_, window, cx| {
                crate::archive_view::ask_password(archive.clone(), false, window, cx, move |cx| {
                    extract_now(cx, a.clone(), t.clone());
                    // (the prompt is still closing: the next one opens after it)
                    let (r, t) = (r.clone(), t.clone());
                    cx.defer(move |cx| ask_then_extract(cx, r, t));
                })
            })
            .is_ok();
        if asked {
            return;
        }
    }
    extract_now(cx, archive, to.clone());
    ask_then_extract(cx, rest, to);
}

fn extract_now(cx: &mut App, archive: std::path::PathBuf, to: ExtractTo) {
    crate::ext::kind_hint(crate::ext::OpKind::Extract);
    let title = match &to {
        ExtractTo::Into(d) | ExtractTo::SmartInto(d) => format!("{} {} → {}", t!("Extracting:"), short(&archive), short(d)),
        _ => format!("{} {}", t!("Extracting:"), short(&archive)),
    };
    // the folder holding the result, when it is a new one: opened afterwards if the user wants
    let made = Arc::new(parking_lot::Mutex::new(None::<std::path::PathBuf>));
    let made2 = made.clone();
    // what the extensions are told: known once the worker has the destination, read back when the job ends
    let told: Arc<parking_lot::Mutex<Option<crate::ext::ExtractInfo>>> = Arc::default();
    let told_w = told.clone();
    // what was left out, said when the job ends
    let left: Arc<parking_lot::Mutex<Option<rf_archive::ExtractStats>>> = Arc::default();
    let left_w = left.clone();
    let id = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let id_done = id.clone();
    let done_title = title.clone();
    let work = move |t: Arc<Tracker>| {
        let opts = crate::archive_view::options(&archive);
        let parent = archive.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let smart = |into: &std::path::Path| match rf_archive::list_with(&archive, &opts) {
            Ok(entries) => {
                let (d, r, strip_root) = rf_archive::smart_dest(&archive, into, &entries);
                let r = (r != parent).then_some(r);
                (d, r, strip_root)
            }
            // (a wrong password and the like: the extraction below reports it)
            Err(_) => {
                let d = rf_archive::named_dir(&archive, into);
                (d.clone(), Some(d), false)
            }
        };
        let (dest, result, strip_root) = match &to {
            ExtractTo::Here => (parent.clone(), None, false),
            ExtractTo::Named => {
                let d = rf_archive::smart_extract_dir(&archive);
                (d.clone(), Some(d), false)
            }
            ExtractTo::Into(d) => (d.clone(), Some(d.clone()), false),
            ExtractTo::Smart => smart(&parent),
            ExtractTo::SmartInto(d) => smart(d),
        };
        if crate::ext::active() {
            // (read only when an extension is registered; a list that cannot be read gives an empty summary)
            let entries = rf_archive::list_with(&archive, &opts).unwrap_or_default();
            let largest = entries.iter().filter(|e| !e.is_dir).max_by_key(|e| e.size).map(|e| {
                let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_string();
                let kind = crate::ext::FileKind::of_name(&name, false);
                (name, kind)
            });
            let info = crate::ext::ExtractInfo { archive: archive.clone(), dest: dest.clone(), entries: entries.len(), total_bytes: entries.iter().map(|e| e.size).sum(), largest };
            *told_w.lock() = Some(info.clone());
            crate::ext::post(crate::ext::Event::ArchiveExtractStarting { info });
        }
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        let opts = rf_archive::Options { strip_root, ..opts.clone() };
        let undo = Extraction::before(&archive, &dest, &opts);
        // (caught here, not only by the job: the undo step below is needed after a panic too)
        let done = crate::guarded_result(|| rf_archive::extract_with(&archive, &dest, &opts, &mut prog, &|| cancel.load(Ordering::Relaxed)));
        // (a cancelled or failed one leaves what it had written)
        undo.record();
        match done {
            Ok(stats) => {
                *left_w.lock() = Some(stats);
                crate::usage::bump(crate::usage::Counter::ArchivesExtracted, 1);
                *made2.lock() = result;
                Ok(true)
            }
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(false),
            Err(e) => {
                if crate::archive_view::password_problem(&e) == Some(true) {
                    // forget it: the next attempt asks again
                    crate::archive_view::set_password(&archive, None);
                }
                Err(e)
            }
        }
    };
    let done: OnDone = Box::new(move |ok, cx| {
        if let Some(info) = told.lock().take() {
            crate::ext::emit(cx, || crate::ext::Event::ArchiveExtracted { info, result: if ok { crate::ext::OpResult::Done } else { crate::ext::OpResult::Failed(String::new()) } });
        }
        if let Some(s) = left.lock().take().filter(|_| ok)
            && say_left_out(cx, &s)
        {
            set_result(cx, id_done.load(Ordering::Relaxed), Some(format!("{done_title} · {}", t!("not everything was extracted"))), None);
        }
        let dir = made.lock().take();
        if let (true, Some(dir), true) = (ok, dir, cx.global::<crate::settings::Settings>().open_after_extract) {
            if dir.is_dir() {
                crate::workspace::route_ipc(dir.to_string_lossy().into_owned(), cx);
            }
        }
    });
    id.store(start_with_id(cx, title, work, Some(done)), Ordering::Relaxed);
}

/// Shows what an extraction left out or wrote under another name; false when everything came out (renamed or not).
pub(crate) fn say_left_out(cx: &mut App, stats: &rf_archive::ExtractStats) -> bool {
    let left = left_out_message(stats);
    let incomplete = left.is_some();
    let lines: Vec<String> = left.into_iter().chain(renamed_message(stats.renamed)).collect();
    if lines.is_empty() {
        return false;
    }
    let msg = lines.join("\n\n");
    if let Some(w) = cx.active_window().or_else(|| cx.windows().first().copied()) {
        let title = if incomplete { t!("Not everything was extracted") } else { t!("Extracted under new names") };
        // (deferred: this may run inside that window's own update)
        cx.defer(move |cx| {
            let _ = w.update(cx, |_, window, cx| crate::prompt::notice(title, msg, window, cx));
        });
    }
    incomplete
}

/// Nothing is written over: what found its name taken is beside the old one as "name (2)", and that has to be said.
fn renamed_message(renamed: u64) -> Option<String> {
    (renamed > 0).then(|| format!("{}: {renamed}", t!("Files that got another name, such as \"name (2)\", because theirs was taken")))
}

#[cfg(test)]
mod renamed_message_tests {
    // (not `super::*`: that brings gpui's own `test` attribute in with the toolkit's prelude)
    use super::renamed_message;

    #[test]
    fn new_names_are_counted_and_none_is_silence() {
        assert_eq!(renamed_message(0), None);
        assert!(renamed_message(3).is_some_and(|m| m.ends_with(": 3")));
    }
}

/// [`start`] for a job that extracts: what `work` puts into the slot as left out is said when it ends.
pub(crate) fn start_extracting(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>, &parking_lot::Mutex<Option<rf_archive::ExtractStats>>) -> anyhow::Result<bool> + Send + 'static,
) {
    start_extracting_then(cx, title, work, |_| {});
}

/// [`start_extracting`] with `then` run after a job that succeeded.
pub(crate) fn start_extracting_then(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>, &parking_lot::Mutex<Option<rf_archive::ExtractStats>>) -> anyhow::Result<bool> + Send + 'static,
    then: impl FnOnce(&mut App) + 'static,
) {
    let left: Arc<parking_lot::Mutex<Option<rf_archive::ExtractStats>>> = Arc::default();
    let left_w = left.clone();
    let done: OnDone = Box::new(move |ok, cx| {
        if let Some(s) = left.lock().take().filter(|_| ok) {
            say_left_out(cx, &s);
        }
        if ok {
            then(cx);
        }
    });
    start_with(cx, title, move |t| work(t, &left_w), Some(done));
}

/// Links and names an extraction left out, in words; None when everything came out.
fn left_out_message(s: &rf_archive::ExtractStats) -> Option<String> {
    let mut lines = Vec::new();
    if s.skipped > 0 {
        lines.push(format!("{}: {}", t!("Links and special files that were not extracted"), s.skipped));
    }
    if !s.rejected.is_empty() {
        lines.push(t!("These names can't be used on this system or lead out of the folder:").to_string());
        lines.extend(s.rejected.iter().take(12).cloned());
        if s.rejected.len() > 12 {
            lines.push(format!("... (+{})", s.rejected.len() - 12));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// What an extraction can be undone by: the destination when it is new, else the top items it adds there. One that goes into
/// something that was there cannot be taken back.
struct Extraction {
    new: Vec<std::path::PathBuf>,
    merged: bool,
}

impl Extraction {
    fn before(archive: &Path, dest: &Path, opts: &rf_archive::Options) -> Self {
        if dest.symlink_metadata().is_err() {
            return Self { new: vec![dest.to_path_buf()], merged: false };
        }
        let mut tops = std::collections::BTreeSet::new();
        let listed = rf_archive::list_with(archive, opts);
        for e in listed.iter().flatten() {
            // (the name it is written under; one that is left out adds nothing)
            tops.extend(rf_archive::safe_rel(&e.path).and_then(|r| r.components().next().map(|c| c.as_os_str().to_owned())));
        }
        let (merged, new): (Vec<_>, Vec<_>) = tops.into_iter().map(|n| dest.join(n)).partition(|p| p.symlink_metadata().is_ok());
        Self { new, merged: !merged.is_empty() || listed.is_err() }
    }

    fn record(self) {
        let made: Vec<_> = self.new.into_iter().filter(|p| p.symlink_metadata().is_ok()).collect();
        if self.merged {
            // (however it ended, files may have been written into what was there)
            crate::undo::more::push_final(t!("Extract"));
        } else if !made.is_empty() {
            crate::undo::more::push_made(t!("Extract"), made);
        }
    }
}

/// Creates an archive with options: a password, a 7z dictionary size, parts of a given size.
pub fn compress_opts(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, format: rf_archive::Format, level: u32, opts: rf_archive::CompressOptions) {
    crate::ext::kind_hint(crate::ext::OpKind::Compress);
    let title = format!("{} {} → {}", t!("Compressing:"), crate::i18n::items(sources.len()), short(&dest));
    start_compress(cx, title, move |t| {
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        match rf_archive::compress_with(&sources, &dest, format, level, &opts, &mut prog, &|| cancel.load(Ordering::Relaxed)) {
            Ok(made) => {
                // (parts of a split archive are not followed one by one)
                if opts.volume_size.is_some() {
                    crate::undo::more::push_final(t!("Compress"));
                } else {
                    crate::undo::more::push_made(t!("Compress"), vec![made.path.clone()]);
                }
                crate::usage::bump(crate::usage::Counter::ArchivesMade, 1);
                Ok(Some(made.path))
            },
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(None),
            Err(e) => Err(e),
        }
    });
}

/// RAR through WinRAR's Rar.exe (`level` 0…9).
pub fn compress_rar(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, level: u32, password: Option<String>) {
    crate::ext::kind_hint(crate::ext::OpKind::Compress);
    let title = format!("{} {} → {}", t!("Compressing:"), crate::i18n::items(sources.len()), short(&dest));
    start_compress(cx, title, move |t| {
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        let fresh = dest.symlink_metadata().is_err();
        match rf_archive::compress_rar(&sources, &dest, level, password.as_deref(), &mut prog, &|| cancel.load(Ordering::Relaxed)) {
            Ok(_) => {
                if fresh && dest.is_file() {
                    crate::undo::more::push_made(t!("Compress"), vec![dest.clone()]);
                } else {
                    crate::undo::more::push_final(t!("Compress"));
                }
                crate::usage::bump(crate::usage::Counter::ArchivesMade, 1);
                Ok(Some(dest))
            },
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(None),
            Err(e) => Err(e),
        }
    });
}

/// A compress job: the archive it made (`None`: cancelled) is selected in its folder.
fn start_compress(cx: &mut App, title: String, work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<Option<std::path::PathBuf>> + Send + 'static) {
    let slot = Arc::new(std::sync::Mutex::new(None));
    let made = slot.clone();
    start_with(
        cx,
        title,
        move |t| {
            let path = work(t)?;
            let ok = path.is_some();
            *slot.lock().unwrap() = path;
            Ok(ok)
        },
        Some(Box::new(move |_, cx| {
            if let Some(path) = made.lock().unwrap().take() {
                crate::workspace::select_made(&[path], cx);
            }
        })),
    );
}

pub fn compress(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, format: rf_archive::Format) {
    compress_level(cx, sources, dest, format, 5)
}

/// `level`: 0 store … 9 smallest.
pub fn compress_level(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, format: rf_archive::Format, level: u32) {
    crate::ext::kind_hint(crate::ext::OpKind::Compress);
    let title = format!("{} {} → {}", t!("Compressing:"), crate::i18n::items(sources.len()), short(&dest));
    start_compress(cx, title, move |t| {
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        match rf_archive::compress(&sources, &dest, format, level, &mut prog, &|| cancel.load(Ordering::Relaxed)) {
            Ok(made) => {
                crate::undo::more::push_made(t!("Compress"), vec![made.path.clone()]);
                crate::usage::bump(crate::usage::Counter::ArchivesMade, 1);
                Ok(Some(made.path))
            },
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(None),
            Err(e) => Err(e),
        }
    });
}

/// The second line of a failure on files that are in use: "In use by: Name (PID 1234), ...".
pub fn in_use_line(lockers: &[leaf_sys::locks::Locker]) -> String {
    format!("{} {}", t!("In use by:"), lockers.iter().map(|l| format!("{} (PID {})", l.name, l.pid)).collect::<Vec<_>>().join(", "))
}

/// Tells operation `id` which files it works on, so a failure can name the program that holds one open.
pub fn set_lock_paths(cx: &mut App, id: u64, paths: Vec<std::path::PathBuf>) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    entity.update(cx, |ops, _| {
        if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
            op.lock_paths = paths;
        }
    });
}

pub fn delete(cx: &mut App, paths: Vec<std::path::PathBuf>, permanent: bool) {
    delete_ex(cx, paths, permanent, true)
}

/// What the user chose for items that lie on a drive without a trash.
#[cfg(not(windows))]
pub enum NoTrashChoice {
    Permanent,
    HomeTrash,
}

/// A question from a delete job to the window: how many items have no trash, and where the answer goes.
#[cfg(not(windows))]
pub type NoTrashAsk = (usize, std::sync::mpsc::Sender<NoTrashChoice>);

/// "This drive has no trash." Delete permanently / Move to home trash / Cancel. A dialog put away without an answer drops the
/// sender, which the job reads as Cancel.
#[cfg(not(windows))]
fn ask_no_trash(count: usize, reply: std::sync::mpsc::Sender<NoTrashChoice>, origin: Option<AnyWindowHandle>, cx: &mut App) {
    use crate::prompt::{Button, Kind};
    let Some(w) = origin.or_else(|| cx.active_window()).or_else(|| cx.windows().first().copied()) else { return };
    let reply = std::rc::Rc::new(std::cell::Cell::new(Some(reply)));
    let answer = |c: Option<fn() -> NoTrashChoice>| {
        let reply = reply.clone();
        move |_: Option<String>, _: &mut Window, _: &mut App| {
            if let (Some(tx), Some(c)) = (reply.take(), c) {
                let _ = tx.send(c());
            }
            Ok(())
        }
    };
    let message = if count == 1 {
        t!("This drive has no trash. Delete the item permanently, or move it to the trash in your home folder (it is copied there first, which can take a while)?").to_string()
    } else {
        format!(
            "{} {}",
            crate::i18n::items(count),
            t!("lie on a drive that has no trash. Delete them permanently, or move them to the trash in your home folder (they are copied there first, which can take a while)?")
        )
    };
    let buttons = vec![
        Button::new(t!("Delete permanently"), Kind::Danger, answer(Some(|| NoTrashChoice::Permanent))),
        Button::new(t!("Move to home trash"), Kind::Primary, answer(Some(|| NoTrashChoice::HomeTrash))),
        Button::new(t!("Cancel"), Kind::Normal, answer(None)),
    ];
    let _ = w.update(cx, |_, window, cx| crate::prompt::show(t!("This drive has no trash"), Some(message), None, buttons, window, cx));
}

/// A delete that answered `NoTrash`: asks the user (nothing was moved yet), puts the items that do have a trash there, and does what
/// was chosen with the others.
#[cfg(not(windows))]
fn resolve_no_trash(
    none: Vec<std::path::PathBuf>,
    all: &[std::path::PathBuf],
    t: &Arc<Tracker>,
    ask: &mpsc::UnboundedSender<NoTrashAsk>,
) -> anyhow::Result<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    ask.unbounded_send((none.len(), tx)).map_err(|_| anyhow::anyhow!("There is no window to ask in"))?;
    let choice = loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(c) => break Some(c),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !t.cancel.load(Ordering::Relaxed) => {}
            Err(_) => break None,
        }
    };
    let Some(choice) = choice else { return Ok(false) };
    let rest: Vec<std::path::PathBuf> = all.iter().filter(|p| !none.contains(p)).cloned().collect();
    if !rest.is_empty() && !leaf_sys::recycle::trash_tracked(&rest, t.clone())? {
        return Ok(false);
    }
    match choice {
        NoTrashChoice::Permanent => leaf_sys::fastdelete::delete_permanent(&none, t.clone(), leaf_sys::fastdelete::threads_for(&none)),
        NoTrashChoice::HomeTrash => leaf_sys::recycle::to_home_trash(&none, t.clone()),
    }
}

/// The window side of the "this drive has no trash" question: call on the UI thread, hand the sender to a job.
#[cfg(not(windows))]
pub type NoTrashTx = mpsc::UnboundedSender<NoTrashAsk>;

#[cfg(not(windows))]
pub fn no_trash_asker(cx: &mut App) -> NoTrashTx {
    let (qtx, mut qrx) = mpsc::unbounded::<NoTrashAsk>();
    let origin = cx.active_window();
    cx.spawn(async move |cx| {
        while let Some((count, reply)) = qrx.next().await {
            cx.update(|cx| ask_no_trash(count, reply, origin, cx));
        }
    })
    .detach();
    qtx
}

/// The Trash step of a revert: moves `p` to the Trash and gives the (original, in the Trash) pairs. Anything short of the file
/// being in the Trash and gone from its place (the job cancelled: `Ok(false)`, nothing recorded, the file still there) is an
/// `Err`, so the revert never writes over a file whose content was not kept.
pub(crate) fn trash_for_revert(p: &std::path::Path, t: &Arc<Tracker>) -> Result<Vec<(std::path::PathBuf, std::path::PathBuf)>, String> {
    match fileops::delete_tracked(&[p.to_path_buf()], false, t.clone()) {
        Ok(true) => {}
        Ok(false) => return Err(t!("Moving the current version to the Trash was stopped; nothing was changed").to_string()),
        Err(e) => return Err(format!("{} ({e:#})", t!("The current version could not be moved to the Trash; nothing was changed"))),
    }
    let pairs = t.results.lock().unwrap().clone();
    if pairs.is_empty() || p.symlink_metadata().is_ok() {
        return Err(t!("The current version did not reach the Trash; nothing was changed").to_string());
    }
    Ok(pairs)
}
/// "Revert this file" of the Changes page: the file's current content goes to the Trash (a job like any delete, undoable), then
/// git puts the HEAD version back.
pub fn revert_file(cx: &mut App, root: std::path::PathBuf, rel: String) {
    crate::git_ui::with_filters(root.clone(), cx, move |cx| revert_file_allowed(cx, root, rel));
}

fn revert_file_allowed(cx: &mut App, root: std::path::PathBuf, rel: String) {
    let path = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let title = format!("{} {}", t!("Reverting:"), rf_core::history::display_name(&path));
    let mark = Arc::new(std::sync::Mutex::new(None::<std::path::PathBuf>));
    let marker = mark.clone();
    let id = start_with_id(cx, title, move |t| {
        let put_away = |p: &std::path::Path| -> Result<(), String> {
            let pairs = trash_for_revert(p, &t)?;
            *marker.lock().unwrap() = pairs.first().map(|(_, bin)| bin.clone());
            crate::undo::push(crate::undo::recycled(pairs));
            Ok(())
        };
        leaf_dev::gitread::revert_file(&root, &rel, &put_away).map_err(|e| anyhow::anyhow!("{}: {e}", t!("The file could not be reverted")))?;
        Ok(true)
    }, None);
    set_lock_paths(cx, id, vec![path]);
    set_extras(cx, id, None, None, Some(mark));
}

/// "Revert" of the Review page, on a work file: `what` writes the reverted content beside the file and renames it in after handing
/// the file to its `put_away`, which moves it to the Trash here as a job like "Revert this file" (undoable the same way).
pub fn revert_with_trash(
    cx: &mut App,
    path: std::path::PathBuf,
    what: impl FnOnce(&dyn Fn(&std::path::Path) -> Result<(), String>) -> Result<(), String> + Send + 'static,
    on_done: Option<OnDone>,
) {
    let title = format!("{} {}", t!("Reverting:"), rf_core::history::display_name(&path));
    let mark = Arc::new(std::sync::Mutex::new(None::<std::path::PathBuf>));
    let marker = mark.clone();
    let target = path.clone();
    let id = start_with_id(cx, title, move |t| {
        let put_away = |p: &std::path::Path| -> Result<(), String> {
            let pairs = trash_for_revert(p, &t)?;
            *marker.lock().unwrap() = pairs.first().map(|(_, bin)| bin.clone());
            Ok(())
        };
        what(&put_away).map_err(|e| anyhow::anyhow!("{}: {e}", t!("The change could not be reverted")))?;
        // its own undo record: Ctrl+Z checks the file is still what the revert wrote, moves that to the Trash, then brings the
        // previous version back (never a restore over whatever is there now)
        if let Some(bin) = marker.lock().unwrap().clone() {
            let wrote = leaf_dev::review::Stamp::of_file(&target);
            crate::undo::push(crate::undo::UndoOp::Reverted { path: target.clone(), bin, wrote });
        }
        Ok(true)
    }, on_done);
    set_lock_paths(cx, id, vec![path]);
    set_extras(cx, id, None, None, Some(mark));
}

pub fn delete_ex(cx: &mut App, paths: Vec<std::path::PathBuf>, permanent: bool, record: bool) {
    delete_inner(cx, paths, permanent, record, None, None);
}

/// [`delete`], with `after` told how it went (the list selects the next row).
pub fn delete_then(cx: &mut App, paths: Vec<std::path::PathBuf>, permanent: bool, after: OnDone) {
    delete_inner(cx, paths, permanent, true, Some(after), None);
}

/// An undo's or redo's delete to the bin: only what `pick` answers goes, its text is the job's error, and `done` hears what was
/// asked to go and what the engine reported. Both run on the job's thread.
pub struct DeleteReplay {
    pub pick: Box<dyn FnOnce(&[std::path::PathBuf]) -> (Vec<std::path::PathBuf>, Option<String>) + Send>,
    pub done: Box<dyn FnOnce(&[std::path::PathBuf], &[(std::path::PathBuf, std::path::PathBuf)]) + Send>,
}

pub fn delete_replay(cx: &mut App, paths: Vec<std::path::PathBuf>, replay: DeleteReplay) {
    delete_inner(cx, paths, false, false, None, Some(replay));
}

fn delete_inner(cx: &mut App, paths: Vec<std::path::PathBuf>, permanent: bool, record: bool, after: Option<OnDone>, replay: Option<DeleteReplay>) {
    let title = if permanent {
        format!("{} {}", t!("Permanently deleting:"), crate::i18n::items(paths.len()))
    } else {
        format!("{} {}", t!("Moving to Trash:"), crate::i18n::items(paths.len()))
    };
    let fast = cx.global::<crate::settings::Settings>().fast_file_ops;
    let mark = Arc::new(std::sync::Mutex::new(None::<std::path::PathBuf>));
    let marker = mark.clone();
    let lock_paths = paths.clone();
    // a drive without a trash: the job asks here, on the UI side, and waits for the answer
    #[cfg(not(windows))]
    let ask_tx = no_trash_asker(cx);
    let denied = Arc::new(AtomicBool::new(false));
    let denied_seen = denied.clone();
    let own_id = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let own_id_done = own_id.clone();
    // (what "as administrator" would delete: for an undo only what was picked, never the rest)
    let retry_paths = Arc::new(std::sync::Mutex::new(paths.clone()));
    let picked = retry_paths.clone();
    let asked = paths.clone();
    let done_paths = crate::ext::active().then(|| paths.clone());
    // (as administrator nothing goes to the Recycle Bin: a bin delete is offered again as a permanent one, asked first)
    let offer_retry = true;
    // for the extensions: the names and sizes as they are before the delete (read only when one is registered)
    let gone = crate::ext::active().then(|| {
        let shown: Vec<&std::path::PathBuf> = paths.iter().take(200).collect();
        let names: Vec<String> = shown.iter().map(|p| rf_core::history::display_name(p)).collect();
        let sizes: Vec<u64> = shown.iter().map(|p| std::fs::symlink_metadata(p).ok().filter(|m| m.is_file()).map_or(0, |m| m.len())).collect();
        (names, sizes, paths.len())
    });
    let on_done: Option<OnDone> = Some(Box::new(move |ok, cx: &mut App| {
        if let Some(after) = after {
            after(ok, cx);
        }
        // a pinned folder that was deleted leaves the sidebar, only now: a failed or cancelled delete keeps it
        crate::places::pins_follow_deleted(cx, &asked);
        if ok && permanent {
            crate::tags::forget(cx, &asked);
        }
        if ok && let Some(done) = done_paths && let Some((_, sizes, _)) = &gone {
            let bytes = sizes.iter().sum();
            crate::ext::emit(cx, || crate::ext::Event::DeleteCompleted { paths: done, permanent, bytes });
        }
        if ok && let Some((names, sizes, total)) = gone {
            crate::ext::emit(cx, || crate::ext::Event::ItemsDeleted { names, sizes, permanent, total });
        }
        if offer_retry && denied_seen.load(Ordering::Relaxed) {
            let again = retry_paths.lock().unwrap().clone();
            offer_admin(cx, own_id_done.get(), move |cx| crate::admin::retry_delete(cx, again.clone(), permanent, record));
        }
    }));
    crate::ext::kind_hint(crate::ext::OpKind::Delete);
    crate::ext::rows_leaving(crate::ext::LeaveCause::Delete { permanent }, paths.first().and_then(|p| p.parent()).map(|p| p.to_path_buf()), &paths, cx);
    let id = start_with_id(cx, title, move |t| {
        let (paths, said, done) = match replay {
            Some(replay) => {
                let (go, said) = (replay.pick)(&paths);
                *picked.lock().unwrap() = go.clone();
                (go, said, Some(replay.done))
            }
            None => (paths, None, None),
        };
        // permanent: our parallel delete (the shell takes what it can't); recycle bin: the shell
        let r = if paths.is_empty() {
            Ok(true)
        } else if permanent && fast {
            leaf_sys::fastdelete::delete_permanent(&paths, t.clone(), leaf_sys::fastdelete::threads_for(&paths))
        } else {
            fileops::delete_tracked(&paths, permanent, t.clone())
        };
        #[cfg(not(windows))]
        let r = match r {
            Err(e) => match e.downcast::<leaf_sys::recycle::NoTrash>() {
                Ok(no) => resolve_no_trash(no.paths, &paths, &t, &ask_tx),
                Err(e) => Err(e),
            },
            ok => ok,
        };
        if r.as_ref().is_err_and(crate::admin::denied) {
            denied.store(true, Ordering::Relaxed);
        }
        if matches!(r, Ok(true)) {
            crate::usage::bump(crate::usage::Counter::FilesDeleted, paths.len() as u64);
        }
        let pairs = t.results.lock().unwrap().clone();
        if let Some(done) = done {
            done(&paths, &pairs);
        }
        if record && !permanent && !pairs.is_empty() {
            *marker.lock().unwrap() = pairs.first().map(|(_, bin)| bin.clone());
            crate::undo::push(crate::undo::recycled(pairs));
        } else if record && pairs.is_empty() && crate::undo::more::gone_for_good(permanent && !matches!(r, Ok(true)), &paths) {
            // (permanent, or a drive without a trash: Ctrl+Z must say so, not undo something older)
            crate::undo::more::push_final(t!("Delete"));
        }
        match said {
            Some(said) => r.and(Err(anyhow::anyhow!(said))),
            None => r,
        }
    }, on_done);
    own_id.set(id);
    set_lock_paths(cx, id, lock_paths);
    // the shell's delete cannot be held; leaf's own (and on Linux the Trash too) can
    if cfg!(not(windows)) || permanent && fast {
        set_pausable(cx, id);
    }
    if record && !permanent {
        set_extras(cx, id, None, None, Some(mark));
    }
}

/// Title-bar button (top right, like Files): idle icon, a progress bar under it while work
/// runs, red when a failure has not been looked at. Click toggles the flyout.
/// Puts the operations' progress on every main window's taskbar button (when it changed by a
/// tenth of a percent or more).
pub fn sync_taskbar(ops: &Entity<Ops>, cx: &mut App) {
    use leaf_sys::taskbar_progress::State;
    thread_local! {
        static LAST: std::cell::Cell<(State, usize)> = const { std::cell::Cell::new((State::None, 0)) };
    }
    let state = match ops.read(cx).taskbar() {
        State::Normal(v) => State::Normal((v * 1000.0).round() / 1000.0),
        State::Paused(v) => State::Paused((v * 1000.0).round() / 1000.0),
        State::Error(v) => State::Error((v * 1000.0).round() / 1000.0),
        s => s,
    };
    // (Linux: the launcher entry is the app's, not a window's: no handle is needed, and it is there with no window open too)
    if !cfg!(windows) {
        leaf_sys::taskbar_progress::set(0, state);
        return;
    }
    let windows = crate::workspace::main_windows(cx);
    // (a window opened meanwhile gets the state too)
    if LAST.with(|l| l.get()) == (state, windows.len()) {
        return;
    }
    LAST.with(|l| l.set((state, windows.len())));
    for w in windows {
        let _ = w.update(cx, |_, window, _| {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(RawWindowHandle::Win32(h)) = HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
                leaf_sys::taskbar_progress::set(h.hwnd.get(), state);
            }
        });
    }
}

pub fn render_button(ops: &Entity<Ops>, p: &Palette, cx: &App) -> AnyElement {
    let o = ops.read(cx);
    let running = o.running();
    let ring = o.ring_state();
    let (open, unseen) = (o.open, o.unseen_failure);
    let ops = ops.clone();
    let color = if unseen { p.danger } else if running > 0 { p.accent } else { p.text };
    // the ring around the icon: the overall progress, a turning arc before the first report, the failed look in red
    let animate = crate::settings::animations();
    let ring_color = if unseen { p.danger } else { p.accent };
    div()
        .id("status-center")
        // no tooltip while the flyout is open: it would sit on top of the flyout
        .when(!open, |d| d.tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Status Center")).build(w, cx)))
        .relative()
        .size(px(32.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_SM)
        .text_color(color)
        .when(open, |d| d.bg(p.pressed))
        .when(!open, |d| d.hover(|s| s.bg(p.hover)))
        .active(|s| s.bg(p.pressed))
        .children(crate::transfer_view::ring_layer(&ring, ring_color, p.text, animate))
        .children(crate::transfer_view::pulse_layer(&ring, p.accent, animate))
        .child(Icon::new(if unseen { L::CircleAlert } else { L::ListChecks }).size(px(16.)))
        .when(running == 0 && matches!(crate::installer::state(), crate::installer::State::Ready(_)), |d| {
            let dot = div().absolute().top(px(5.)).right(px(5.)).size(px(7.)).rounded_full().bg(p.accent);
            // a few seconds of pulse when it becomes ready (an endless one would keep drawing frames)
            let fresh = crate::installer::ready_since().is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(8));
            if fresh {
                let ring = p.accent;
                d.child(dot).child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(theme::RADIUS_SM)
                        .border_2()
                        .border_color(ring)
                        .with_animation(
                            "sc-pulse",
                            Animation::new(std::time::Duration::from_millis(1300)).repeat().with_easing(pulsating_between(0.0, 0.9)),
                            |el, t| el.opacity(t),
                        ),
                )
            } else {
                d.child(dot)
            }
        })
        .when(running > 1, |d| {
            d.child(
                div()
                    .absolute()
                    .top(px(2.))
                    .right(px(2.))
                    .min_w(px(14.))
                    .h(px(14.))
                    .px(px(3.))
                    .rounded_full()
                    .bg(p.accent)
                    .text_color(p.accent_text)
                    .text_size(px(9.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(running.to_string()),
            )
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            let owner = window.window_handle();
            ops.update(cx, |o, cx| o.toggle(owner, cx))
        })
        .into_any_element()
}

/// The Status Center flyout under the title-bar button, with a click-away layer behind it.
pub fn render_flyout(ops: &Entity<Ops>, p: &Palette, top: Pixels, cx: &App) -> Option<AnyElement> {
    let o = ops.read(cx);
    if !o.open || !o.in_window {
        return None;
    }
    let any_finished = o.ops.iter().any(|x| x.phase != OpPhase::Running);
    let mut list = v_flex().gap_1();
    // newest first
    for op in o.ops.iter().rev() {
        list = list.child(render_op(ops, op, p));
    }
    let (close_e, clear_e) = (ops.clone(), ops.clone());
    let update = update_row(p);
    let body: AnyElement = if o.ops.is_empty() && update.is_some() {
        div().into_any_element()
    } else if o.ops.is_empty() {
        div()
            .py_6()
            .flex()
            .justify_center()
            .text_sm()
            .text_color(p.text_secondary)
            .child(t!("No ongoing file operations"))
            .into_any_element()
    } else {
        div().id("sc-list").max_h(px(460.)).overflow_y_scroll().child(list).into_any_element()
    };
    Some(
        div()
            .absolute()
            .inset_0()
            // click-away layer
            .child(
                div()
                    .id("sc-away")
                    .absolute()
                    .inset_0()
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| close_e.update(cx, |o, cx| o.close(cx)))
                    .on_mouse_down(MouseButton::Right, {
                        let e = ops.clone();
                        move |_, _, cx| e.update(cx, |o, cx| o.close(cx))
                    }),
            )
            .child(
                v_flex()
                    .id("sc-flyout")
                    .absolute()
                    .top(top)
                    .right(px(8.))
                    .w(px(400.))
                    .p_1()
                    .rounded(theme::RADIUS)
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .px_3()
                            .pt_2()
                            .pb_2()
                            .items_center()
                            .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Status Center")))
                            .child(
                                div()
                                    .id("sc-clear")
                                    .px_2()
                                    .py_1()
                                    .rounded(theme::RADIUS_SM)
                                    .text_xs()
                                    .border_1()
                                    .border_color(p.border)
                                    .when(!any_finished, |d| d.text_color(p.text_tertiary))
                                    .when(any_finished, |d| {
                                        d.hover(|s| s.bg(p.hover))
                                            .active(|s| s.bg(p.pressed))
                                            .on_click(move |_, _, cx| clear_e.update(cx, |o, cx| o.clear_finished(cx)))
                                    })
                                    .child(t!("Clear completed")),
                            ),
                    )
                    .children(update)
                    .children(crate::admin::status_row(p))
                    .child(body),
            )
            .into_any_element(),
    )
}

fn render_op(ops: &Entity<Ops>, op: &OpState, p: &Palette) -> AnyElement {
    let frac = if op.total > 0 { op.done as f32 / op.total as f32 } else { 0.0 };
    let is_paused = op.paused.load(Ordering::Relaxed);
    let running = op.phase == OpPhase::Running;
    let (ops_e, op_id) = (ops.clone(), op.id);
    let (status, color, icon) = match &op.phase {
        OpPhase::Running if is_paused => (t!("Paused").to_string(), p.text_secondary, L::Pause),
        OpPhase::Running => {
            let elapsed = op.started.elapsed().as_secs_f32();
            // speed and time left from the moving average of the last few seconds
            let pace = op.stats.pace(op.secs(), (op.done, op.total), op.bytes.get());
            let text = if op.total == 0 {
                format!("{} {}", elapsed as u64, t!("s"))
            } else {
                let mut text = crate::i18n::pct(frac * 100.0);
                if let Some(v) = pace.speed.filter(|v| *v >= 1.0) {
                    text = format!("{text} · {}", crate::transfer_view::speed_text(v));
                }
                match pace.eta_secs {
                    Some(r) => format!("{text} · {} {}", fmt_duration(r as f32), t!("left")),
                    None => format!("{text} · {} {}", elapsed as u64, t!("s")),
                }
            };
            (text, p.text_secondary, L::LoaderCircle)
        }
        OpPhase::Done => {
            // the history line of a finished job: what it moved and how long it took
            let mut text = t!("Completed").to_string();
            let total = op.bytes.get().1;
            if total > 0 {
                text = format!("{text} · {}", rf_core::format::size(total));
            }
            if let Some(e) = op.ended {
                let ran = e.duration_since(op.started).as_secs_f32();
                if ran >= 1.0 {
                    text = format!("{text} · {}", fmt_duration(ran));
                }
            }
            (text, p.accent, L::CircleCheck)
        }
        OpPhase::Cancelled => (t!("Cancelled").to_string(), p.text_secondary, L::CircleSlash),
        OpPhase::Failed(e) => (format!("{} {}", t!("Error:"), crate::i18n::td(e)), p.danger, L::CircleAlert),
    };
    // the speed graph of the last minute (bytes only; the engine's own units have no speed)
    let graph = if running && !is_paused { op.stats.bars(op.secs()) } else { Vec::new() };
    let graph = (graph.iter().any(|b| *b > 0.0)).then(|| {
        h_flex().h(px(22.)).gap(px(1.)).items_end().children(graph.into_iter().map(|b| {
            div().flex_1().max_w(px(6.)).h(px(22. * b.max(0.06))).rounded(px(1.)).bg(p.accent).opacity(0.35 + 0.65 * b)
        }))
    });
    // what the finished card offered stays on the row
    let done = op.phase == OpPhase::Done;
    let row_button = |id: &'static str, label: &'static str| {
        div()
            .id((id, op.id as usize))
            .flex_shrink_0()
            .h(px(24.))
            .flex()
            .items_center()
            .px_2()
            .rounded(theme::RADIUS_SM)
            .text_xs()
            .text_color(p.accent)
            .cursor_pointer()
            .hover(|s| s.bg(p.pressed))
            .tab_index(0)
            .child(label)
    };
    let open = op.open_dest.clone().filter(|_| done).map(|dir| {
        row_button("op-open", t!("Open destination")).on_click(move |_, _, cx| crate::workspace::route_ipc(dir.to_string_lossy().into_owned(), cx))
    });
    let undo = (done && op.can_undo()).then(|| {
        let ops = ops.clone();
        row_button("op-undo", t!("Undo")).on_click(move |_, _, cx| {
            crate::undo::undo(cx);
            ops.update(cx, |_, cx| cx.notify());
        })
    });
    let buttons = (open.is_some() || undo.is_some()).then(|| h_flex().gap_1().children(open).children(undo));
    let icon_color = match &op.phase {
        OpPhase::Running => p.accent,
        OpPhase::Done => gpui_kit::rgb(0x30D158).into(),
        _ => color,
    };
    h_flex()
        .id(("op", op.id as usize))
        .group("op")
        .gap_3()
        .px_3()
        .py_2()
        .items_start()
        .rounded(theme::RADIUS_SM)
        .hover(|s| s.bg(p.hover))
        .child(div().pt(px(2.)).child(Icon::new(icon).size(px(16.)).text_color(icon_color)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child({
                    let title = div().id(("op-title", op.id as usize)).text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(op.title.clone());
                    if op.dl.is_some() {
                        // a download's title opens the Downloads page on its row
                        let id = op.id;
                        title.cursor_pointer().hover(|s| s.text_color(p.accent)).on_click(move |_, window, cx| crate::download_view::reveal(id, window, cx))
                    } else {
                        title
                    }
                })
                .when(running, |d| {
                    d.child(
                        div()
                            .h(px(3.))
                            .w_full()
                            .rounded_full()
                            .bg(p.pressed)
                            // unknown total (git, network): a short accent segment
                            .child(div().h_full().rounded_full().bg(p.accent).w(relative(if op.total == 0 { 0.15 } else { frac.max(0.02) }))),
                    )
                })
                .children(graph)
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .child(div().flex_shrink_0().text_color(color).child(status))
                        .children(op.current.clone().filter(|_| running).map(|c| {
                            div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(c)
                        }))
                        .children(op.action.as_ref().filter(|_| !running || op.live).map(|(label, run)| {
                            let run = run.clone();
                            div()
                                .id(("op-act", op.id as usize))
                                .flex_shrink_0()
                                .h(px(24.))
                                .flex()
                                .items_center()
                                .px_2()
                                .rounded(theme::RADIUS_SM)
                                .text_color(p.accent)
                                .cursor_pointer()
                                .hover(|s| s.bg(p.pressed))
                                .tab_index(0)
                                .child(label.clone())
                                .on_click(move |_, _, cx| run(cx))
                        })),
                )
                .children(buttons),
        )
        .when(running && op.pausable, |d| {
            d.child(
                div()
                    .id(("op-pause", op.id as usize))
                    .size(px(24.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme::RADIUS_SM)
                    .text_color(p.text_secondary)
                    .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(if is_paused { t!("Resume") } else { t!("Pause") }).build(w, cx))
                    .hover(|s| s.bg(p.pressed))
                    .child(Icon::new(if is_paused { L::Play } else { L::Pause }).size(px(12.)))
                    .on_click({
                        let ops_e = ops.clone();
                        move |_, _, cx| ops_e.update(cx, |o, cx| o.toggle_pause(op_id, cx))
                    }),
            )
        })
        .when(!running || op.cancellable, |d| d.child(
            div()
                .id(("op-x", op.id as usize))
                .size(px(24.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme::RADIUS_SM)
                .text_color(p.text_secondary)
                .tooltip(move |w, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(if running { t!("Cancel") } else { t!("Close") }).build(w, cx)
                })
                .hover(|s| s.bg(p.pressed))
                .child(Icon::new(L::X).size(px(12.)))
                .on_click(move |_, _, cx| {
                    if running {
                        ops_e.update(cx, |o, cx| o.cancel_op(op_id, cx));
                    } else {
                        ops_e.update(cx, |o, cx| {
                            o.ops.retain(|x| x.id != op_id);
                            cx.notify();
                        })
                    }
                }),
        ))
        .into_any_element()
}

/// "~45 sn", "~3 dk", "~1 sa 5 dk" (rounded; it is an estimate).
pub(crate) fn fmt_duration(secs: f32) -> String {
    fmt_duration_with(secs, (crate::t!("s"), crate::t!("min"), crate::t!("h")))
}

/// Unit labels are parameters so the formatting is testable without the global language.
fn fmt_duration_with(secs: f32, (sec, min, hour): (&str, &str, &str)) -> String {
    let s = secs.max(1.0).round() as u64;
    if s < 60 {
        return format!("~{s} {sec}");
    }
    // round to whole minutes first, then roll over (3590 s is "~1 sa", never "~60 dk")
    let total_min = (s + 30) / 60;
    if total_min < 60 {
        format!("~{total_min} {min}")
    } else {
        format!("~{} {hour} {} {min}", total_min / 60, total_min % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::{Holder, Mark, OpPhase, OpState, Ops, Ordering, Press, Question, fmt_duration_with, pressed};
    use rf_core::transfer::{self as xfer, Stage};
    use leaf_sys::fastcopy::Resolve;
    use std::time::{Duration, Instant};

    fn op(id: u64, title: &str, phase: OpPhase, done: u32, total: u32) -> OpState {
        OpState { total, done, phase, ..OpState::new(id, title.into(), Default::default(), Default::default(), Default::default()) }
    }

    #[test]
    fn page_and_bar_pause_all_hold_and_let_go_only_what_is_theirs() {
        use Holder::{Bar, Page};
        use Press::{ByHand, PauseAll, ResumeAll};
        let after = |m: Mark, presses: &[Press], download: bool| presses.iter().fold(m, |m, p| pressed(m, *p, download));
        let runs = Mark { paused: false, held: None };
        // paused by the user's own button, or by the schedule
        let other = Mark { paused: true, held: None };
        let by = |by| Mark { paused: true, held: Some(by) };

        // the page holds downloads only
        assert_eq!(after(runs, &[PauseAll(Page)], true), by(Page));
        assert_eq!(after(runs, &[PauseAll(Page)], false), runs);
        // each "Resume all" lets go what either holds; the page's never a copy
        for (pause, resume) in [(Page, Page), (Page, Bar), (Bar, Page), (Bar, Bar)] {
            assert_eq!(after(runs, &[PauseAll(pause), ResumeAll(resume)], true), runs, "{pause:?} {resume:?}");
        }
        assert_eq!(after(runs, &[PauseAll(Bar), ResumeAll(Page)], false), by(Bar));
        assert_eq!(after(runs, &[PauseAll(Bar), ResumeAll(Bar)], false), runs);
        // the page takes over the bar's hold of a download (kept over a restart), never the other way round
        assert_eq!(after(runs, &[PauseAll(Bar), PauseAll(Page)], true), by(Page));
        assert_eq!(after(runs, &[PauseAll(Page), PauseAll(Bar)], true), by(Page));
        assert_eq!(after(runs, &[PauseAll(Bar), PauseAll(Page)], false), by(Bar));
        // what the user or the schedule paused stays theirs
        for presses in [[PauseAll(Page), ResumeAll(Page)], [PauseAll(Bar), ResumeAll(Bar)], [PauseAll(Bar), ResumeAll(Page)]] {
            assert_eq!(after(other, &presses, true), other, "{presses:?}");
        }
        // the job's own button takes it out of the hold
        assert_eq!(after(runs, &[PauseAll(Page), ByHand], true), runs);
        assert_eq!(after(runs, &[PauseAll(Bar), ByHand, ByHand, ResumeAll(Bar)], true), other);
    }

    #[test]
    fn durations() {
        let u = ("s", "min", "h");
        assert_eq!(fmt_duration_with(0.2, u), "~1 s");
        assert_eq!(fmt_duration_with(45.0, u), "~45 s");
        assert_eq!(fmt_duration_with(150.0, u), "~3 min");
        assert_eq!(fmt_duration_with(3580.0, u), "~1 h 0 min");
        assert_eq!(fmt_duration_with(3900.0, u), "~1 h 5 min");
    }

    fn ago(ms: u64) -> Instant {
        Instant::now().checked_sub(Duration::from_millis(ms)).expect("the clock is far enough from its start")
    }

    #[test]
    fn a_run_that_was_over_before_anyone_could_see_it_leaves_no_ring_and_no_pulse_at_the_end() {
        let mut o = Ops::blank();
        o.began();
        assert!(o.ring_state().pulse.is_some(), "a start pulses at once");
        o.ops.push(op(1, "a", OpPhase::Done, 1, 1));
        o.ended_one();
        assert_eq!(o.all_done, None);
        assert_eq!(o.ring_state().since_end_ms, None);
        assert_eq!(o.busy_since, None, "the run is over");
    }

    #[test]
    fn a_long_run_closes_its_ring_and_pulses_once_more_when_the_last_operation_ends() {
        let mut o = Ops::blank();
        o.began();
        let first = o.pulse_count;
        o.busy_since = Some(ago(3000));
        o.ops.push(op(1, "a", OpPhase::Running, 1, 2));
        o.began();
        assert_eq!(o.busy_since.map(|t| t.elapsed() >= Duration::from_millis(2900)), Some(true), "a second operation does not restart the run");
        assert!(o.pulse_count > first, "each start pulses");
        // one of the two ends: the other still runs
        o.ops.push(op(2, "b", OpPhase::Running, 0, 0));
        o.ops[0].phase = OpPhase::Done;
        o.ended_one();
        assert_eq!(o.all_done, None);
        assert!(o.ring_state().running);
        // the last one ends
        o.ops[1].phase = OpPhase::Done;
        let before = o.pulse_count;
        o.ended_one();
        assert!(o.all_done.is_some() && o.pulse_count == before + 1 && o.done_epoch == o.pulse_count);
        let r = o.ring_state();
        assert!(!r.running && r.since_end_ms.is_some() && r.end_epoch == o.done_epoch);
        // a new run takes the fade away
        o.began();
        assert_eq!(o.all_done, None);
    }

    #[test]
    fn the_ring_has_no_amount_until_a_total_is_known() {
        let mut o = Ops::blank();
        assert_eq!(o.ring_state().fraction, None);
        o.ops.push(op(1, "git", OpPhase::Running, 0, 0));
        let r = o.ring_state();
        assert!(r.running && r.fraction.is_none(), "an unknown total turns the short arc");
        o.ops.push(op(2, "copy", OpPhase::Running, 1, 4));
        // the overall progress is the mean of the running ones (the unknown counts as nothing done)
        assert_eq!(o.ring_state().fraction, Some(0.125));
    }

    #[test]
    fn the_strip_and_cards_see_what_runs_what_just_ended_and_failures_nobody_looked_at() {
        let mut o = Ops::blank();
        let mut old = op(1, "old", OpPhase::Done, 1, 1);
        old.ended = Some(ago(11_000));
        let mut recent = op(2, "recent", OpPhase::Done, 1, 1);
        recent.ended = Some(ago(500));
        let failed = op(3, "failed", OpPhase::Failed("x".into()), 0, 1);
        let mut seen = op(4, "seen", OpPhase::Failed("y".into()), 0, 1);
        seen.dismissed = true;
        let running = op(5, "running", OpPhase::Running, 1, 3);
        o.ops = vec![old, recent, failed, seen, running];
        let ids: Vec<u64> = o.views().iter().map(|v| v.id).collect();
        assert_eq!(ids, [2, 3, 5]);
        // the real thing the button calls
        o.dismissed(3);
        assert_eq!(o.views().iter().map(|v| v.id).collect::<Vec<_>>(), [2, 5]);
    }

    type Replies = std::sync::mpsc::Receiver<Option<Vec<Resolve>>>;

    /// An operation waiting on a question about `count` names, and where its answer will arrive.
    fn asking(id: u64, count: usize) -> (OpState, Replies) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut o = op(id, "asking", OpPhase::Running, 0, 1);
        o.question = Some(Question { count, list: Vec::new(), reply: std::rc::Rc::new(std::cell::RefCell::new(Some(tx))) });
        (o, rx)
    }

    #[test]
    fn an_answer_goes_to_the_operation_that_asked_and_the_first_answer_wins() {
        let mut o = Ops::blank();
        let ((a, rx_a), (b, rx_b)) = (asking(1, 2), asking(2, 3));
        o.ops = vec![a, b];
        // the second operation is answered: only its channel hears, with one answer per name
        assert!(o.answered(2, Resolve::Replace).is_some());
        assert_eq!(rx_b.try_recv().unwrap(), Some(vec![Resolve::Replace; 3]));
        assert!(rx_a.try_recv().is_err(), "the first operation's question is still open");
        assert!(o.ops[0].question.is_some() && o.ops[1].question.is_none());
        // a second answer for it finds nothing to answer
        assert!(o.answered(2, Resolve::Skip).is_none());
        assert!(rx_b.try_recv().is_err());
        // the dialog answered the first one before the strip: the strip's answer is not sent
        let taken = o.ops[0].question.as_ref().unwrap().reply.borrow_mut().take();
        taken.unwrap().send(Some(vec![Resolve::KeepBoth; 2])).unwrap();
        assert!(o.answered(1, Resolve::Skip).is_none());
        assert_eq!(rx_a.try_recv().unwrap(), Some(vec![Resolve::KeepBoth; 2]));
        assert!(rx_a.try_recv().is_err());
        // an operation that is not there
        assert!(o.answered(99, Resolve::Skip).is_none());
    }

    #[test]
    fn cancelling_stops_that_operation_and_answers_its_question_cancel() {
        let mut o = Ops::blank();
        let ((a, rx_a), (b, rx_b)) = (asking(1, 2), asking(2, 2));
        o.ops = vec![a, b, op(3, "plain", OpPhase::Running, 1, 4)];
        assert!(o.cancelled(1).is_some());
        assert!(o.ops[0].cancel.load(Ordering::Relaxed));
        assert_eq!(rx_a.try_recv().unwrap(), None, "a cancelled copy is told to stop");
        // the others were not touched
        assert!(!o.ops[1].cancel.load(Ordering::Relaxed) && o.ops[1].question.is_some());
        assert!(rx_b.try_recv().is_err());
        // one without a question is only flagged
        assert!(o.cancelled(3).is_none());
        assert!(o.ops[2].cancel.load(Ordering::Relaxed));
        assert!(o.cancelled(99).is_none());
    }

    #[test]
    fn pausing_flips_the_operation_and_hides_its_pace() {
        let mut o = Ops::blank();
        let mut running = op(1, "copy", OpPhase::Running, 0, 1000);
        let mut t = 0.0;
        while t < 4.0 {
            t += 0.1;
            running.stats.update(t, (0, 1000), ((t * 1_000_000.0) as u64, 8_000_000));
        }
        o.ops = vec![running, op(2, "other", OpPhase::Running, 0, 10)];
        assert!(!o.ops[0].paused.load(Ordering::Relaxed));
        o.pause_toggled(1);
        assert!(o.ops[0].paused.load(Ordering::Relaxed));
        assert!(!o.ops[1].paused.load(Ordering::Relaxed), "only the one asked about");
        let pace = o.ops[0].stats.pace(t, (0, 1000), ((t * 1_000_000.0) as u64, 8_000_000));
        assert_eq!(pace.speed, None, "no speed while it waits");
        o.pause_toggled(1);
        assert!(!o.ops[0].paused.load(Ordering::Relaxed));
        o.pause_toggled(99);
    }

    #[test]
    fn a_failure_stays_unseen_until_the_last_one_is_sent_away() {
        let mut o = Ops::blank();
        o.ops = vec![op(1, "a", OpPhase::Failed("x".into()), 0, 1), op(2, "b", OpPhase::Failed("y".into()), 0, 1)];
        o.unseen_failure = true;
        o.dismissed(1);
        assert!(o.ops[0].dismissed && !o.ops[1].dismissed);
        assert!(o.unseen_failure, "another failure is still waiting");
        o.dismissed(2);
        assert!(!o.unseen_failure);
        o.collapsed_toggled(1);
        assert!(o.ops[0].collapsed && !o.ops[1].collapsed);
        o.collapsed_toggled(1);
        assert!(!o.ops[0].collapsed);
    }

    #[test]
    fn the_wake_up_runs_once_per_run_and_only_for_work_that_is_not_waiting() {
        let mut o = Ops::blank();
        assert!(!o.wants_tick(), "nothing runs");
        assert!(o.began(), "the first operation starts the wake-up");
        assert!(!o.began(), "a second one does not start another");
        o.ops = vec![op(1, "a", OpPhase::Running, 0, 1)];
        assert!(o.wants_tick());
        o.ops[0].paused.store(true, Ordering::Relaxed);
        assert!(!o.wants_tick(), "a paused operation changes nothing by the clock");
        o.ops[0].paused.store(false, Ordering::Relaxed);
        o.ops[0].phase = OpPhase::Done;
        assert!(!o.wants_tick());
    }

    #[test]
    fn a_card_waits_for_the_operation_to_have_run_a_moment_and_a_question_does_not() {
        let mut slow = op(1, "slow", OpPhase::Running, 1, 4);
        slow.started = ago(2000);
        assert_eq!(slow.view().stage, Stage::Running);
        let fresh = op(2, "fresh", OpPhase::Running, 1, 4);
        assert_eq!(fresh.view().stage, Stage::Hidden);
        // a question
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut asking = op(3, "asking", OpPhase::Running, 0, 1);
        asking.question = Some(Question { count: 3, list: Vec::new(), reply: std::rc::Rc::new(std::cell::RefCell::new(Some(tx))) });
        let v = asking.view();
        assert_eq!((v.stage, v.question), (Stage::Asking, Some(3)));
        assert!(v.brief.asking);
        // answered elsewhere (the dialog took the reply): the question is gone
        if let Some(q) = &asking.question {
            q.reply.borrow_mut().take();
        }
        let v = asking.view();
        assert_eq!(v.question, None);
        assert!(!v.brief.asking);
    }

    #[test]
    fn a_finished_operations_card_lives_by_how_long_ago_it_ended() {
        let mut done = op(1, "done", OpPhase::Done, 1, 1);
        done.started = ago(10_000);
        done.ended = Some(ago(1000));
        assert_eq!(done.view().stage, Stage::Result(xfer::Outcome::Done));
        done.ended = Some(ago(5000));
        assert_eq!(done.view().stage, Stage::Hidden);
        // a failure stays however long ago it was, until it is sent away
        let mut bad = op(2, "bad", OpPhase::Failed("disk full".into()), 0, 1);
        bad.started = ago(3_600_000);
        bad.ended = Some(ago(3_000_000));
        assert_eq!(bad.view().stage, Stage::Result(xfer::Outcome::Failed));
        bad.dismissed = true;
        assert_eq!(bad.view().stage, Stage::Hidden);
    }
}

// ---------- Acrylic popup (Windows 11 flyout material) ----------

const FLYOUT_W: f32 = 400.;

struct ScPopup(Option<AnyWindowHandle>);
impl Global for ScPopup {}

/// Keeps the popup window in step with `Ops::open` (call from an observer of the ops entity).
pub fn sync_popup(ops: &Entity<Ops>, cx: &mut App) {
    let (open, owner, in_window) = {
        let o = ops.read(cx);
        (o.open, o.owner, o.in_window)
    };
    let cur = cx.try_global::<ScPopup>().and_then(|g| g.0);
    match (open, cur) {
        (true, None) if !in_window => {
            let Some(owner) = owner else { return };
            // the app window keeps its active look (Mica, caption) while the flyout has focus
            crate::platform::gpui::KEEP_ACTIVE_LOOK.store(true, std::sync::atomic::Ordering::Relaxed);
            let opened = if crate::platform::popup_windows() { open_popup(ops, owner, cx) } else { None };
            match opened {
                Some(h) => cx.set_global(ScPopup(Some(h))),
                None => ops.update(cx, |o, cx| {
                    crate::platform::gpui::KEEP_ACTIVE_LOOK.store(false, std::sync::atomic::Ordering::Relaxed);
                    o.in_window = true;
                    cx.notify();
                }),
            }
        }
        (false, Some(h)) => {
            crate::platform::gpui::KEEP_ACTIVE_LOOK.store(false, std::sync::atomic::Ordering::Relaxed);
            cx.set_global(ScPopup(None));
            let _ = h.update(cx, |_, w, _| w.remove_window());
        }
        (false, None) if in_window => ops.update(cx, |o, _| o.in_window = false),
        _ => {}
    }
}

fn open_popup(ops: &Entity<Ops>, owner: AnyWindowHandle, cx: &mut App) -> Option<AnyWindowHandle> {
    // anchored under the title-bar button: right edge 8 px in from the window's
    let (origin, width, dark, display) = owner
        .update(cx, |_, w, cx| (w.bounds().origin, w.viewport_size().width, Palette::for_window(w).dark, crate::theme::popup_display(w, cx)))
        .ok()?;
    let top = theme::TITLEBAR_H + px(44.);
    let x = origin.x + width - px(8. + FLYOUT_W);
    let bounds = Bounds::new(point(x, origin.y + top), size(px(FLYOUT_W), px(120.)));
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display,
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: crate::theme::window_material(WindowBackgroundAppearance::Blurred),
        ..Default::default()
    };
    let ops = ops.clone();
    let r = cx.open_window(opts, move |w, cx| {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(h) = w.window_handle() {
            if let RawWindowHandle::Win32(h) = h.as_raw() {
                leaf_sys::window::set_dark_mode(h.hwnd.get(), dark);
                crate::glass::keep_out_of_capture(h.hwnd.get());
            }
        }
        cx.new(|cx| ScView::new(ops, w, cx))
    });
    match r {
        Ok(h) => Some(h.into()),
        Err(e) => {
            log::warn!("status center popup: {e:#}");
            None
        }
    }
}

/// The Status Center in its own Acrylic window; sizes itself to its content.
struct ScView {
    ops: Entity<Ops>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl ScView {
    fn new(ops: Entity<Ops>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe(&ops, |_, _, cx| cx.notify()),
            // clicking anywhere else closes it, like a Windows 11 flyout
            cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                if window.is_window_active() {
                    return;
                }
                let ops = this.ops.clone();
                cx.defer(move |cx| {
                    ops.update(cx, |o, cx| {
                        if o.open {
                            o.open = false;
                            o.auto_closed = Some(Instant::now());
                            cx.notify();
                        }
                    })
                });
            }),
        ];
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self { ops, focus, _subs: subs }
    }
}

impl Render for ScView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let ops = self.ops.clone();
        let panel = panel(&ops, &p, cx);
        let vh = window.viewport_size().height;
        v_flex()
            .size_full()
            // (the Acrylic window is the surface; a Windows without it gets the plain fill)
            .when_some(crate::theme::popup_fill(&p), |d, f| d.bg(f))
            .track_focus(&self.focus)
            .text_color(p.text)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    this.ops.update(cx, |o, cx| o.close(cx));
                }
            }))
            .child(
                div()
                    .relative()
                    .w_full()
                    .child(panel)
                    // measure the content; the window follows its height
                    .child(
                        canvas(
                            move |b, window, _| {
                                let h = b.size.height.ceil();
                                if (f32::from(h) - f32::from(vh)).abs() > 1. {
                                    window.on_next_frame(move |w, _| w.resize(size(px(FLYOUT_W), h)));
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    ),
            )
    }
}

/// Header + list for the popup.
fn panel(ops: &Entity<Ops>, p: &Palette, cx: &App) -> Div {
    let o = ops.read(cx);
    let any_finished = o.ops.iter().any(|x| x.phase != OpPhase::Running);
    let mut list = v_flex().gap_1();
    for op in o.ops.iter().rev() {
        list = list.child(render_op(ops, op, p));
    }
    let clear_e = ops.clone();
    let update = update_row(p);
    let body: AnyElement = if o.ops.is_empty() && update.is_some() {
        div().into_any_element()
    } else if o.ops.is_empty() {
        div().py_6().flex().justify_center().text_sm().text_color(p.text_secondary).child(t!("No ongoing file operations")).into_any_element()
    } else {
        div().id("sc-list").max_h(px(460.)).overflow_y_scroll().child(list).into_any_element()
    };
    v_flex()
        .w_full()
        .p_1()
        .child(
            h_flex()
                .px_3()
                .pt_2()
                .pb_2()
                .items_center()
                .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Status Center")))
                .child(
                    div()
                        .id("sc-clear")
                        .px_2()
                        .py_1()
                        .rounded(theme::RADIUS_SM)
                        .text_xs()
                        .border_1()
                        .border_color(p.border)
                        .when(!any_finished, |d| d.text_color(p.text_tertiary))
                        .when(any_finished, |d| {
                            d.hover(|s| s.bg(p.hover)).active(|s| s.bg(p.pressed)).on_click(move |_, _, cx| clear_e.update(cx, |o, cx| o.clear_finished(cx)))
                        })
                        .child(t!("Clear completed")),
                ),
        )
        .children(update)
        .children(crate::admin::status_row(p))
        .child(body)
}

/// The app's own update, pinned at the top of the Status Center while it downloads and once it
/// is ready (`None` otherwise).
fn update_row(p: &Palette) -> Option<AnyElement> {
    use crate::installer::State;
    let (title, detail, pct, ready) = match crate::installer::state() {
        State::Downloading(v, pct) => (t!("Downloading leaf {v}").replace("{v}", &v), format!("%{pct}"), Some(pct), false),
        State::Ready(v) => (t!("leaf {v} is ready").replace("{v}", &v), t!("Installs when you restart").to_string(), None, true),
        _ => return None,
    };
    Some(
        v_flex()
            .mx_1()
            .mb_1()
            .px_3()
            .py_2p5()
            .gap_2()
            .rounded(theme::RADIUS_SM)
            .bg(p.selection)
            .border_1()
            .border_color(p.accent)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(Icon::new(if ready { L::RefreshCw } else { L::Download }).size(px(16.)).text_color(p.accent))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                            .child(div().text_xs().text_color(p.text_secondary).child(detail)),
                    )
                    .when(ready, |d| {
                        d.child(
                            div()
                                .id("sc-update-restart")
                                .px_3()
                                .py_1()
                                .rounded(theme::RADIUS_SM)
                                .bg(p.accent)
                                .text_color(p.accent_text)
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.9))
                                .child(t!("Restart"))
                                .on_click(|_, _, _| {
                                    std::thread::spawn(crate::installer::restart_to_update);
                                }),
                        )
                    }),
            )
            .children(pct.map(|pct| {
                div().h(px(3.)).w_full().rounded_full().bg(p.pressed).child(div().h_full().rounded_full().bg(p.accent).w(relative((pct as f32 / 100.).clamp(0.02, 1.0))))
            }))
            .into_any_element(),
    )
}

/// The version whose "update ready" toast was closed (it doesn't come back for that version).
static TOAST_CLOSED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// A small card at the bottom of the window once an update is downloaded: the version, Restart
/// and Later. Slides in once; "Later" (or restarting) hides it for that version.
pub fn update_toast(p: &Palette, picker: bool) -> Option<AnyElement> {
    let crate::installer::State::Ready(v) = crate::installer::state() else { return None };
    // file dialogs of other apps don't get it
    if picker || TOAST_CLOSED.lock().unwrap().as_deref() == Some(v.as_str()) {
        return None;
    }
    let ver = v.clone();
    // an important fix (see `installer::IMPORTANT_MARK`): said so, in the danger colour, with a warning sign
    let important = crate::installer::is_important(&v);
    let (edge, sign) = if important { (p.danger, L::TriangleAlert) } else { (p.accent, L::RefreshCw) };
    let (title, line) = if important {
        (t!("Important update: leaf {v}").replace("{v}", &v), t!("It brings important fixes. Restart now.").to_string())
    } else {
        (t!("leaf {v} is ready").replace("{v}", &v), t!("Installs when you restart").to_string())
    };
    Some(
        div()
            .absolute()
            .bottom(px(44.))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                h_flex()
                    .id("update-toast")
                    .gap_3()
                    .pl_4()
                    .pr_2()
                    .py_2()
                    .items_center()
                    .rounded(theme::RADIUS)
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(edge)
                    .when(important, |d| d.border_2())
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(Icon::new(sign).size(px(16.)).text_color(edge))
                    .child(
                        v_flex()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                            .child(div().text_xs().text_color(p.text_secondary).child(line)),
                    )
                    .child(
                        div()
                            .id("update-toast-restart")
                            .ml_2()
                            .px_3()
                            .py_1p5()
                            .rounded(theme::RADIUS_SM)
                            .bg(p.accent)
                            .text_color(p.accent_text)
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.9))
                            .child(t!("Restart"))
                            .on_click(|_, _, _| {
                                std::thread::spawn(crate::installer::restart_to_update);
                            }),
                    )
                    .child(
                        div()
                            .id("update-toast-later")
                            .px_3()
                            .py_1p5()
                            .rounded(theme::RADIUS_SM)
                            .text_sm()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .child(t!("Later"))
                            .on_click(move |_, window, _| {
                                *TOAST_CLOSED.lock().unwrap() = Some(ver.clone());
                                window.refresh();
                            }),
                    )
                    .with_animation(("update-toast-in", v.len()), Animation::new(std::time::Duration::from_millis(260)).with_easing(ease_out_quint()), |el, t| {
                        el.opacity(t).mb(px(-12. * (1. - t)))
                    }),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod stayers_tests {
    // (named imports: `super::*` would bring gpui's own `test` attribute along and shadow the standard one)
    use super::{Transfer, split_stayers};
    use std::path::PathBuf;

    #[test]
    fn a_move_leaves_out_what_is_in_the_folder_already() {
        let dest = PathBuf::from("base").join("here");
        let (stays, comes) = (dest.join("a.txt"), PathBuf::from("base").join("there").join("b.txt"));
        let both = vec![stays.clone(), comes.clone()];
        assert_eq!(split_stayers(Transfer::Move, both.clone(), &dest), (vec![comes], vec![stays]));
        assert_eq!(split_stayers(Transfer::Copy, both.clone(), &dest), (both, vec![]));
    }
}
