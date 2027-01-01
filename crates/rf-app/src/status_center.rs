//! Status Center: in-app progress for copy/move/delete with cancel (Files' "StatusCenter").
//! Work runs on its own thread; progress is throttled before it reaches the UI.

use crate::t;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_linux::fileops::{self, Tracker, Transfer, WorkUnit};

use crate::speed_chart::{self, Sample};
use crate::theme::{self, Palette};

#[derive(Clone, PartialEq)]
pub enum OpPhase {
    /// A multi-file transfer's card waiting for its source's turn (0 %).
    Pending,
    Running,
    Done,
    Cancelled,
    Failed(String),
}

/// The card's logo: what kind of work this card is, at a glance.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CardLogo {
    FileCopy,
    DirCopy,
    FileMove,
    DirMove,
    Archive,
    Delete,
    Convert,
}

pub struct OpState {
    id: u64,
    title: String,
    /// The card's tooltip: the full path of the one item this card is about, if any.
    tip: Option<String>,
    total: u32,
    done: u32,
    current: Option<String>,
    phase: OpPhase,
    /// The logo a transfer card wears; `None` keeps the phase glyph.
    logo: Option<CardLogo>,
    cancel: Arc<AtomicBool>,
    /// The user pressed Cancel on this card (or its group), not a dialog closing or a worker
    /// giving up: only then is the card's cancellation "Cancelled by User".
    cancelled_by_user: bool,
    /// The undo stack entry this completed operation recorded; while it is still there the
    /// card's Details chevron is an Undo button.
    undo_id: Option<u64>,
    /// Our copy engine waits while set (the shell engine ignores it).
    paused: Arc<AtomicBool>,
    started: Instant,
    /// The moment this card reached its final phase (None while it runs): its run lasted
    /// `ended_at - started`, which a finished card shows ("Completed in 200 ms").
    ended_at: Option<Instant>,
    /// The top-level source this card follows, when a transfer shows one card per source;
    /// `None`: the whole operation is this one card.
    src: Option<std::path::PathBuf>,
    /// The group this card is a sub-task of, when several sources were transferred at once.
    group: Option<u64>,
    /// A move's card (the "Move Pending" wording).
    moving: bool,
    /// The source's last tick settled every item of it, and whether they all made it.
    ended: bool,
    ended_ok: bool,
    /// (when, work done) pairs for the speed graph, newest last, bounded by time.
    samples: std::collections::VecDeque<Sample>,
    /// What the samples count, once the first one lands.
    unit: Option<WorkUnit>,
    /// The work planned for the whole card (0 = not known), in `unit`.
    work_total: u64,
    /// The last work value seen, to keep the samples monotonic.
    last_work: f64,
    /// The current speed, averaged over the last second.
    speed: f64,
    /// The details (speed graph) are open under this card.
    expanded: bool,
}

/// A batch operation shown as an expandable folder-like group: the top-level row follows the
/// whole while its child cards are the individual tasks started with it.
pub struct OpGroup {
    id: u64,
    title: String,
    /// The destination (or other whole-operation hint) shown when hovering the group title.
    tip: Option<String>,
    /// The cards under this group, in creation order.
    children: Vec<u64>,
    moving: bool,
    /// The group's sub-tasks are visible under the top-level row.
    expanded: bool,
    /// The user pressed Cancel on this group and the operation did not finish as done.
    user_cancelled: bool,
    /// The undo stack entry of the whole completed operation.
    undo_id: Option<u64>,
    started: Instant,
}

/// Where a worker leaves the undo entry id it recorded, for the card to read once the work
/// finishes (0 = none).
pub(crate) type UndoSlot = Arc<AtomicU64>;

pub(crate) fn new_undo_slot() -> UndoSlot {
    Arc::new(AtomicU64::new(0))
}

pub(crate) fn set_undo_slot(slot: &UndoSlot, id: u64) {
    slot.store(id, Ordering::Relaxed);
}

fn read_undo_slot(slot: &Option<UndoSlot>) -> Option<u64> {
    let id = slot.as_ref().map_or(0, |s| s.load(Ordering::Relaxed));
    (id != 0).then_some(id)
}

pub struct Ops {
    ops: Vec<OpState>,
    groups: Vec<OpGroup>,
    next: u64,
    pub open: bool,
    /// A failure the user has not looked at yet (the button turns red until opened).
    unseen_failure: bool,
    /// The window whose button opened the flyout (it is anchored there).
    owner: Option<AnyWindowHandle>,
    /// The flyout is drawn inside the window (it follows `open`, see `sync_popup`).
    in_window: bool,
    /// When the click-away layer closed the flyout: gpui records a press on every hovered
    /// hitbox, so the button sees the same click's other half on release — its toggle would
    /// flip the flyout straight back open. A click on the button within 350 ms of such a close
    /// is that half, and is swallowed.
    auto_closed: Option<Instant>,
    /// The list's scroll position, so the overlay scrollbar can follow it.
    scroll: ScrollHandle,
}

/// Finished operations kept in the list (Files keeps them until "Clear").
const HISTORY: usize = 30;

pub struct OpsGlobal(pub Entity<Ops>);
impl Global for OpsGlobal {}

impl OpState {
    /// One work tick (bytes or items) for the speed graph: a sample lands at most every
    /// `SAMPLE_INTERVAL`, the current speed is the average over the last second, and anything
    /// older than the graph's window leaves the buffer. `now` is when the work happened (the
    /// worker's timestamp), not when the UI happened to process the event: a batch of queued
    /// events must not look like a burst of instant work.
    fn push_work(&mut self, mut now: Instant, work: f64, unit: WorkUnit, total: u64) {
        if work < self.last_work {
            // a counter that went backwards (a new archive's bytes): not a speed sample
            return;
        }
        if self.unit.is_none() {
            self.unit = Some(unit);
        } else if self.unit != Some(unit) {
            return;
        }
        if total > 0 {
            self.work_total = total;
        }
        if let Some(last) = self.samples.back() {
            if now < last.t {
                now = last.t;
            }
        }
        self.last_work = work;
        let keep = match self.samples.back() {
            None => true,
            Some(last) => {
                let dt = now.saturating_duration_since(last.t).as_secs_f64();
                // the last tick of an operation always lands, even within the interval
                dt >= speed_chart::SAMPLE_INTERVAL || (total > 0 && work >= total as f64 && work > last.work)
            }
        };
        if keep {
            self.samples.push_back(Sample::new(now, work));
        }
        while self.samples.front().is_some_and(|s| now.saturating_duration_since(s.t).as_secs_f64() > speed_chart::KEEP) {
            self.samples.pop_front();
        }
        while self.samples.len() > speed_chart::MAX_SAMPLES {
            self.samples.pop_front();
        }
        let speed = speed_chart::smooth_rate(self.samples.make_contiguous(), now, speed_chart::SMOOTH_WIN);
        self.speed = speed;
    }

    /// A top-level source's byte tick, for the one-card-per-file view.
    fn push_source(&mut self, now: Instant, tick: &rf_linux::fileops::SourceTick) {
        self.push_work(now, tick.done as f64, WorkUnit::Byte, tick.total);
    }
}

enum Ev {
    Progress(u32, u32, Option<String>),
    /// One top-level source's tick (the per-file cards), stamped by the worker.
    Source(Instant, rf_linux::fileops::SourceTick),
    /// Work in real units (bytes or items), for the speed graph, stamped by the worker.
    Work(Instant, u64, u64, WorkUnit),
    /// The copy thread asks about names that already exist and waits for the reply.
    Ask(Vec<rf_linux::fastcopy::Conflict>, crate::conflict_dialog::Reply),
    Done(Result<bool, String>),
}

impl Ops {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self { ops: Vec::new(), groups: Vec::new(), next: 1, open: false, unseen_failure: false, owner: None, in_window: false, auto_closed: None, scroll: ScrollHandle::new() }
    }

    pub fn toggle(&mut self, owner: AnyWindowHandle, cx: &mut Context<Self>) {
        if !self.open && self.auto_closed.is_some_and(|t| t.elapsed() < Duration::from_millis(350)) {
            // this click is what closed it (the click-away layer took its half on the press)
            self.auto_closed = None;
            return;
        }
        self.owner = Some(owner);
        self.open = !self.open;
        if self.open {
            self.unseen_failure = false;
            self.auto_closed = None;
        }
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            // the button's hitbox recorded this same click's press: its toggle on release must
            // not flip the flyout back open (see `auto_closed`)
            self.auto_closed = Some(Instant::now());
            cx.notify();
        }
    }

    fn clear_finished(&mut self, cx: &mut Context<Self>) {
        self.ops.retain(|o| matches!(o.phase, OpPhase::Running | OpPhase::Pending));
        let alive: std::collections::HashSet<u64> = self.ops.iter().map(|o| o.id).collect();
        for g in &mut self.groups {
            g.children.retain(|id| alive.contains(id));
        }
        self.groups.retain(|g| !g.children.is_empty());
        self.unseen_failure = false;
        cx.notify();
    }

    /// Drops the oldest finished top-level entries (a whole group with its cards) past `HISTORY`.
    fn trim_history(&mut self) {
        loop {
            let top = self.ops.iter().filter(|o| o.group.is_none()).count() + self.groups.iter().filter(|g| !g.children.is_empty()).count();
            if top <= HISTORY {
                return;
            }
            let mut victim: Option<(u64, bool)> = None;
            for o in &self.ops {
                if o.group.is_none() && !matches!(o.phase, OpPhase::Running | OpPhase::Pending) && victim.is_none_or(|(id, _)| o.id < id) {
                    victim = Some((o.id, false));
                }
            }
            for g in &self.groups {
                if g.children.is_empty() {
                    continue;
                }
                let finished = g.children.iter().all(|id| {
                    self.ops.iter().find(|o| o.id == *id).is_none_or(|o| !matches!(o.phase, OpPhase::Running | OpPhase::Pending))
                });
                if finished && victim.is_none_or(|(id, _)| g.id < id) {
                    victim = Some((g.id, true));
                }
            }
            let Some((id, is_group)) = victim else { return };
            if is_group {
                self.remove_group(id);
            } else {
                self.remove_op(id);
            }
        }
    }

    fn remove_op(&mut self, id: u64) {
        let gid = self.ops.iter().find(|o| o.id == id).and_then(|o| o.group);
        if let Some(gid) = gid {
            if let Some(g) = self.groups.iter_mut().find(|g| g.id == gid) {
                g.children.retain(|c| *c != id);
            }
            self.groups.retain(|g| !g.children.is_empty());
        }
        self.ops.retain(|o| o.id != id);
    }

    fn remove_group(&mut self, id: u64) {
        let Some(g) = self.groups.iter().find(|g| g.id == id) else { return };
        let children = g.children.clone();
        self.ops.retain(|o| !children.contains(&o.id));
        self.groups.retain(|g| g.id != id);
    }

    fn cancel_group(&mut self, id: u64) {
        let Some(g) = self.groups.iter_mut().find(|g| g.id == id) else { return };
        let children = g.children.clone();
        g.user_cancelled = true;
        for op in self
            .ops
            .iter_mut()
            .filter(|o| children.contains(&o.id) && matches!(o.phase, OpPhase::Running | OpPhase::Pending))
        {
            op.cancel.store(true, Ordering::Relaxed);
            op.cancelled_by_user = true;
        }
    }

    fn cancel_op(&mut self, id: u64) {
        let group = self.ops.iter().find(|o| o.id == id).and_then(|o| o.group);
        if let Some(gid) = group {
            self.cancel_group(gid);
            return;
        }
        if let Some(op) = self.ops.iter_mut().find(|o| o.id == id) {
            op.cancel.store(true, Ordering::Relaxed);
            if matches!(op.phase, OpPhase::Running | OpPhase::Pending) {
                op.cancelled_by_user = true;
            }
        }
    }

    fn toggle_group_pause(&mut self, id: u64) {
        let Some(g) = self.groups.iter().find(|g| g.id == id) else { return };
        let children = g.children.clone();
        let active: Vec<&OpState> = self
            .ops
            .iter()
            .filter(|o| children.contains(&o.id) && matches!(o.phase, OpPhase::Running | OpPhase::Pending))
            .collect();
        if active.is_empty() {
            return;
        }
        let target = !active.iter().all(|o| o.paused.load(Ordering::Relaxed));
        for op in self
            .ops
            .iter_mut()
            .filter(|o| children.contains(&o.id) && matches!(o.phase, OpPhase::Running | OpPhase::Pending))
        {
            op.paused.store(target, Ordering::Relaxed);
        }
    }

    fn toggle_group_expanded(&mut self, id: u64) {
        if let Some(g) = self.groups.iter_mut().find(|g| g.id == id) {
            g.expanded = !g.expanded;
        }
    }

    /// Title, outcome and duration of an operation (for the "finished" notification).
    pub fn summary(&self, id: u64) -> Option<(String, OpPhase, Duration)> {
        self.ops.iter().find(|o| o.id == id).map(|o| (o.title.clone(), o.phase.clone(), o.started.elapsed()))
    }

    pub fn running(&self) -> usize {
        self.ops.iter().filter(|o| matches!(o.phase, OpPhase::Running | OpPhase::Pending)).count()
    }

    /// True when every running operation is paused: the button's loader stands still then.
    fn all_paused(&self) -> bool {
        let run: Vec<&OpState> = self.ops.iter().filter(|o| matches!(o.phase, OpPhase::Running | OpPhase::Pending)).collect();
        !run.is_empty() && run.iter().all(|o| o.paused.load(Ordering::Relaxed))
    }

    /// What the taskbar buttons show: the running operations' progress, yellow when all are
    /// paused, red while a failure is unseen.
    fn taskbar(&self) -> rf_linux::taskbar_progress::State {
        use rf_linux::taskbar_progress::State;
        let run: Vec<&OpState> = self.ops.iter().filter(|o| matches!(o.phase, OpPhase::Running | OpPhase::Pending)).collect();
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
        let run: Vec<&OpState> = self.ops.iter().filter(|o| matches!(o.phase, OpPhase::Running | OpPhase::Pending)).collect();
        if run.is_empty() {
            return None;
        }
        // pending cards and ones whose total is not known yet have no share to average in
        let known: Vec<f32> = run.iter().filter(|o| o.total > 0).map(|o| o.done as f32 / o.total as f32).collect();
        if known.is_empty() {
            return Some(0.0);
        }
        Some(known.iter().sum::<f32>() / known.len() as f32)
    }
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

/// The conflict questions' channel: the worker blocks on it, the UI shows the dialog and sends
/// the answers back. No reply (the dialog went away) or a cancel meanwhile = cancel.
#[allow(clippy::type_complexity)]
fn ask_hook(tx: mpsc::UnboundedSender<Ev>, asking_cancel: Arc<AtomicBool>) -> Box<dyn Fn(&[rf_linux::fastcopy::Conflict]) -> Option<Vec<rf_linux::fastcopy::Resolve>> + Send + Sync> {
    Box::new(move |list| {
        let (rtx, rrx) = std::sync::mpsc::channel();
        tx.unbounded_send(Ev::Ask(list.to_vec(), rtx)).ok()?;
        loop {
            match rrx.recv_timeout(Duration::from_millis(200)) {
                Ok(answer) => return answer,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !asking_cancel.load(Ordering::Relaxed) => {}
                Err(_) => return None,
            }
        }
    })
}

/// Like [`start`], with a callback when the work is over (e.g. refresh a view after `git pull`).
pub fn start_with(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
) {
    start_with_logo(cx, title, work, on_done, None, None)
}

/// Like [`start_with`], with a tooltip on the card's title (an item's path or a list of names).
pub fn start_with_tip(
    cx: &mut App,
    title: String,
    tip: Option<String>,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
) {
    start_with_logo(cx, title, work, on_done, None, tip)
}

/// Like [`start`], but the card wears the given logo and a tooltip on its title.
pub fn start_logo_tip(
    cx: &mut App,
    title: String,
    logo: CardLogo,
    tip: Option<String>,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
) {
    start_with_logo(cx, title, work, None, Some(logo), tip)
}

/// Like [`start_with`], but the card wears the logo of its kind of work.
pub fn start_with_logo(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
    logo: Option<CardLogo>,
    tip: Option<String>,
) {
    start_with_logo_undo(cx, title, work, on_done, logo, tip, None);
}

pub(crate) fn start_recorded(
    cx: &mut App,
    title: String,
    tip: Option<String>,
    undo: UndoSlot,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
) {
    start_with_logo_undo(cx, title, work, on_done, None, tip, Some(undo));
}

fn start_with_logo_undo(
    cx: &mut App,
    title: String,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
    logo: Option<CardLogo>,
    tip: Option<String>,
    undo: Option<UndoSlot>,
) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    let cancel = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    // questions about the operation go to the window it was started from
    let origin = cx.active_window();
    let (tx, mut rx) = mpsc::unbounded::<Ev>();
    let id = entity.update(cx, |ops, cx| {
        let id = ops.next;
        ops.next += 1;
        ops.ops.push(OpState {
            id,
            title,
            tip,
            total: 0,
            done: 0,
            current: None,
            phase: OpPhase::Running,
            cancel: cancel.clone(),
            cancelled_by_user: false,
            undo_id: None,
            paused: paused.clone(),
            started: Instant::now(),
            ended_at: None,
            src: None,
            group: None,
            moving: false,
            ended: false,
            ended_ok: false,
            samples: Default::default(),
            unit: None,
            work_total: 0,
            last_work: 0.0,
            speed: 0.0,
            logo,
            expanded: false,
        });
        cx.notify();
        id
    });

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
    // the speed graph listens: per-source byte ticks and the whole's work in real units
    let stx = tx.clone();
    tracker.on_source = Some(Box::new(move |tick| {
        let _ = stx.unbounded_send(Ev::Source(Instant::now(), tick));
    }));
    let wtx = tx.clone();
    tracker.on_work = Some(Box::new(move |done, total, unit| {
        let _ = wtx.unbounded_send(Ev::Work(Instant::now(), done, total, unit));
    }));
    tracker.ask = Some(ask_hook(tx.clone(), asking_cancel));
    let tracker = Arc::new(tracker);
    std::thread::Builder::new()
        .name("rf-op".into())
        .spawn(move || {
            rf_linux::shell::ensure_com();
            let r = work(tracker).map_err(|e| format!("{e:#}"));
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
            let mut asks = Vec::new();
            let _ = entity.update(cx, |ops, cx| {
                if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
                    for e in evs {
                        match e {
                            Ev::Ask(list, reply) => {
                                op.current = Some(t!("Items with the same name exist at the destination").to_string());
                                asks.push((list, reply));
                            }
                            Ev::Progress(t, d, cur) => {
                                if t > 0 {
                                    op.total = t;
                                    op.done = d;
                                }
                                if cur.is_some() {
                                    op.current = cur;
                                }
                            }
                            // (a single card has no per-source ticks to follow: the byte ticks
                            // only feed its speed graph)
                            Ev::Source(at, tick) => {
                                op.push_source(at, &tick);
                            }
                            Ev::Work(at, done, total, unit) => {
                                op.push_work(at, done as f64, unit, total);
                            }
                            Ev::Done(r) => {
                                finished = true;
                                ok = matches!(r, Ok(true));
                                op.phase = match r {
                                    Ok(true) => OpPhase::Done,
                                    Ok(false) => OpPhase::Cancelled,
                                    Err(e) => OpPhase::Failed(e),
                                };
                                op.ended_at = Some(Instant::now());
                                op.done = op.total;
                                if matches!(op.phase, OpPhase::Done) {
                                    op.undo_id = read_undo_slot(&undo);
                                }
                            }
                        }
                    }
                }
                if finished {
                    if ops.ops.iter().any(|o| o.id == id && matches!(o.phase, OpPhase::Failed(_))) && !ops.open {
                        ops.unseen_failure = true;
                    }
                    // keep a bounded history of finished operations (oldest finished go first)
                    ops.trim_history();
                }
                cx.notify();
            });
            for (list, reply) in asks {
                let _ = cx.update(|cx| crate::conflict_dialog::show(list, reply, origin, cx));
            }
            if finished {
                ended = true;
                break;
            }
        }
        if !ended {
            // worker died without reporting (panic / spawn failure): don't spin forever
            let _ = entity.update(cx, |ops, cx| {
                if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
                    op.phase = OpPhase::Failed(t!("The operation ended unexpectedly").into());
                }
                ops.unseen_failure |= !ops.open;
                cx.notify();
            });
        }
        let _ = cx.update(|cx| crate::background::op_finished(&entity, id, cx));
        if let Some(done) = on_done {
            let _ = cx.update(|cx| done(ok, cx));
        }
        // an undo entry recorded by `on_done` (after the result was reported) still belongs
        // to a completed card
        if let Some(uid) = read_undo_slot(&undo) {
            let _ = entity.update(cx, |ops, cx| {
                if let Some(op) = ops.ops.iter_mut().find(|o| o.id == id) {
                    if op.phase == OpPhase::Done && op.undo_id != Some(uid) {
                        op.undo_id = Some(uid);
                        cx.notify();
                    }
                }
            });
        }
    })
    .detach();
}

/// Starts a transfer that shows one Status Center card per top-level source: every card starts
/// Pending ("Copy Pending" / "Move Pending", 0 %) and follows its own source's ticks until the
/// operation ends. `cards` are (title, source) pairs; `notify` is the whole's word for the
/// "finished" notification.
fn start_group(
    cx: &mut App,
    notify: String,
    tip: Option<String>,
    cards: Vec<(String, std::path::PathBuf)>,
    moving: bool,
    work: impl FnOnce(Arc<Tracker>) -> anyhow::Result<bool> + Send + 'static,
    on_done: Option<OnDone>,
    undo: Option<UndoSlot>,
) {
    let Some(entity) = cx.try_global::<OpsGlobal>().map(|g| g.0.clone()) else { return };
    let cancel = Arc::new(AtomicBool::new(false));
    // every card pauses on its own: the engine waits only the paused source's items
    let mut src_pause: Vec<(std::path::PathBuf, Arc<AtomicBool>)> = Vec::new();
    // questions about the operation go to the window it was started from
    let origin = cx.active_window();
    let (tx, mut rx) = mpsc::unbounded::<Ev>();
    let started = Instant::now();
    let group_title = notify.clone();
    let (group_id, ids): (u64, Vec<u64>) = entity.update(cx, |ops, cx| {
        let group_id = ops.next;
        ops.next += 1;
        let mut ids = Vec::new();
        for (title, src) in cards {
            let paused = Arc::new(AtomicBool::new(false));
            src_pause.push((src.clone(), paused.clone()));
            let is_dir = src.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false);
            let tip = Some(src.display().to_string());
            let id = ops.next;
            ops.next += 1;
            ids.push(id);
            ops.ops.push(OpState {
                id,
                title,
                tip,
                total: 0,
                done: 0,
                current: None,
                phase: OpPhase::Pending,
                cancel: cancel.clone(),
                cancelled_by_user: false,
                undo_id: None,
                paused,
                started,
                ended_at: None,
                src: Some(src),
                group: Some(group_id),
                moving,
                ended: false,
                ended_ok: false,
                samples: Default::default(),
                unit: None,
                work_total: 0,
                last_work: 0.0,
                speed: 0.0,
                logo: Some(logo_for(moving, is_dir)),
                expanded: false,
            });
        }
        ops.groups.push(OpGroup { id: group_id, title: group_title, tip, children: ids.clone(), moving, expanded: false, user_cancelled: false, undo_id: None, started });
        cx.notify();
        (group_id, ids)
    });

    let ptx = tx.clone();
    let stx = tx.clone();
    let asking_cancel = cancel.clone();
    let last = std::sync::Mutex::new(Instant::now() - Duration::from_secs(1));
    let mut tracker = Tracker::new(
        Box::new(move |t, d, cur| {
            // the cards follow their sources' own ticks; the aggregate only throttles here
            let mut l = last.lock().unwrap();
            if cur.is_some() || l.elapsed() >= Duration::from_millis(50) || d >= t {
                *l = Instant::now();
                let _ = ptx.unbounded_send(Ev::Progress(t, d, cur));
            }
        }),
        cancel,
    );
    tracker.src_pause = src_pause;
    tracker.on_source = Some(Box::new(move |tick| {
        let _ = stx.unbounded_send(Ev::Source(Instant::now(), tick));
    }));
    tracker.ask = Some(ask_hook(tx.clone(), asking_cancel));
    let tracker = Arc::new(tracker);
    std::thread::Builder::new()
        .name("rf-op".into())
        .spawn(move || {
            rf_linux::shell::ensure_com();
            let r = work(tracker).map_err(|e| format!("{e:#}"));
            let _ = tx.unbounded_send(Ev::Done(r));
        })
        .ok();

    cx.spawn(async move |cx| {
        let mut ended = false;
        let mut ok = false;
        let mut final_phase = OpPhase::Cancelled;
        while let Some(first) = rx.next().await {
            let mut evs = vec![first];
            while let Ok(e) = rx.try_recv() {
                evs.push(e);
            }
            let mut finished = false;
            let mut asks = Vec::new();
            let _ = entity.update(cx, |ops, cx| {
                for e in evs {
                    match e {
                        Ev::Ask(list, reply) => asks.push((list, reply)),
                        // the aggregate means nothing per card: each follows its own source
                        Ev::Progress(_, _, _) => {}
                        // (each card follows its own source's ticks; the whole's word adds nothing)
                        Ev::Work(_, _, _, _) => {}
                        Ev::Source(at, tick) => {
                            // (this group's cards only: another transfer of the same folder has
                            // its own channel — but its cards live in the same list)
                            if let Some(op) = ops.ops.iter_mut().filter(|o| ids.contains(&o.id)).find(|o| o.src.as_deref() == Some(tick.src.as_path())) {
                                op.push_source(at, &tick);
                                if tick.total > 0 {
                                    op.total = 1000;
                                    op.done = (tick.done.min(tick.total) as u128 * 1000 / tick.total as u128) as u32;
                                }
                                if tick.current.is_some() || op.done > 0 {
                                    op.phase = OpPhase::Running;
                                }
                                if let Some(c) = tick.current {
                                    op.current = Some(c);
                                }
                                if tick.ended {
                                    op.ended = true;
                                    op.ended_ok = tick.ok;
                                    // the card's own finish, kept over the whole operation's one
                                    op.ended_at = Some(Instant::now());
                                    op.done = op.total;
                                }
                            }
                        }
                        Ev::Done(r) => {
                            finished = true;
                            ok = matches!(r, Ok(true));
                            for op in ops.ops.iter_mut().filter(|o| ids.contains(&o.id)) {
                                op.phase = group_card_phase(&r, op.ended, op.ended_ok);
                                // a card its source never settled on: the whole's end is its end
                                op.ended_at.get_or_insert_with(Instant::now);
                                if matches!(op.phase, OpPhase::Done) {
                                    op.done = op.total;
                                    op.current = None;
                                }
                            }
                            if let Some(g) = ops.groups.iter_mut().find(|g| g.id == group_id) {
                                // (cancel was clicked at the last moment, and the work finished anyway)
                                if matches!(r, Ok(true)) {
                                    g.user_cancelled = false;
                                }
                            }
                            let user_cancelled = ops.groups.iter().find(|g| g.id == group_id).is_some_and(|g| g.user_cancelled);
                            let completed = ops.ops.iter().filter(|o| ids.contains(&o.id)).all(|o| o.phase == OpPhase::Done);
                            if completed && !user_cancelled {
                                if let Some(uid) = read_undo_slot(&undo) {
                                    for op in ops.ops.iter_mut().filter(|o| ids.contains(&o.id)) {
                                        op.undo_id = Some(uid);
                                    }
                                    if let Some(g) = ops.groups.iter_mut().find(|g| g.id == group_id) {
                                        g.undo_id = Some(uid);
                                    }
                                }
                            }
                            // the notification's word for the whole: the result itself
                            final_phase = match &r {
                                Ok(true) => OpPhase::Done,
                                Ok(false) => {
                                    if !user_cancelled && ops.ops.iter().filter(|o| ids.contains(&o.id)).all(|o| o.ended && o.ended_ok) {
                                        OpPhase::Done
                                    } else {
                                        OpPhase::Cancelled
                                    }
                                }
                                Err(e) => OpPhase::Failed(e.clone()),
                            };
                            if matches!(r, Err(_)) && !ops.open {
                                ops.unseen_failure = true;
                            }
                            // keep a bounded history of finished cards (oldest finished go first)
                            ops.trim_history();
                        }
                    }
                }
                cx.notify();
            });
            for (list, reply) in asks {
                let _ = cx.update(|cx| crate::conflict_dialog::show(list, reply, origin, cx));
            }
            if finished {
                ended = true;
                break;
            }
        }
        if !ended {
            // worker died without reporting (panic / spawn failure): don't spin forever
            let _ = entity.update(cx, |ops, cx| {
                for op in ops.ops.iter_mut().filter(|o| ids.contains(&o.id)) {
                    if matches!(op.phase, OpPhase::Running | OpPhase::Pending) {
                        op.phase = OpPhase::Failed(t!("The operation ended unexpectedly").into());
                    }
                }
                ops.unseen_failure |= !ops.open;
                cx.notify();
            });
            final_phase = OpPhase::Failed(t!("The operation ended unexpectedly").into());
        }
        let took = entity.update(cx, |ops, _| ops.ops.iter().filter(|o| ids.contains(&o.id)).map(|o| o.started.elapsed()).max().unwrap_or_default());
        let _ = cx.update(|cx| crate::background::notify_finish(notify, final_phase, took, cx));
        if let Some(done) = on_done {
            let _ = cx.update(|cx| done(ok, cx));
        }
        // an undo entry recorded by `on_done` still belongs to a completed group
        if let Some(uid) = read_undo_slot(&undo) {
            let _ = entity.update(cx, |ops, cx| {
                let completed = ops.ops.iter().filter(|o| ids.contains(&o.id)).all(|o| o.phase == OpPhase::Done)
                    && ops.groups.iter().find(|g| g.id == group_id).is_some_and(|g| !g.user_cancelled);
                if completed {
                    let mut changed = false;
                    for op in ops.ops.iter_mut().filter(|o| ids.contains(&o.id)) {
                        if op.undo_id != Some(uid) {
                            op.undo_id = Some(uid);
                            changed = true;
                        }
                    }
                    if let Some(g) = ops.groups.iter_mut().find(|g| g.id == group_id) {
                        if g.undo_id != Some(uid) {
                            g.undo_id = Some(uid);
                            changed = true;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                }
            });
        }
    })
    .detach();
}

fn short(p: &Path) -> String {
    rf_core::history::display_name(p)
}

/// What a card's title calls its items: the item's own name for a single one, otherwise the count.
fn item_label(paths: &[std::path::PathBuf]) -> String {
    match paths {
        [one] => short(one),
        _ => crate::i18n::items(paths.len()),
    }
}

/// What hovering a card's title shows: the full path for one item, otherwise its items' names
/// as a list.
pub(crate) fn item_tip(paths: &[std::path::PathBuf]) -> Option<String> {
    match paths {
        [] => None,
        [one] => Some(one.display().to_string()),
        many => Some(crate::tc_confirm::listed(&crate::tc_confirm::item_names(many))),
    }
}

/// Copy/move with progress in the Status Center.
pub fn transfer(cx: &mut App, kind: Transfer, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf) {
    transfer_ex(cx, kind, sources, dest, true)
}

/// Like [`transfer`], then `after` on the UI thread with the items that arrived at the top of
/// `dest` (new copies, merged folders), e.g. to select them.
pub fn transfer_then(cx: &mut App, kind: Transfer, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, after: impl FnOnce(Vec<std::path::PathBuf>, &mut App) + 'static) {
    transfer_inner(cx, kind, sources, dest, true, Some(Box::new(after)));
}

/// `record = false` for undo/redo replays (they must not land on the undo stack again).
pub fn transfer_ex(cx: &mut App, kind: Transfer, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, record: bool) {
    transfer_inner(cx, kind, sources, dest, record, None);
}

#[allow(clippy::type_complexity)]
fn transfer_inner(
    cx: &mut App,
    kind: Transfer,
    sources: Vec<std::path::PathBuf>,
    dest: std::path::PathBuf,
    record: bool,
    after: Option<Box<dyn FnOnce(Vec<std::path::PathBuf>, &mut App)>>,
) {
    // into a folder inside an archive: add to the archive (copy semantics; RAR/ISO refuse)
    if let Some((archive, inner)) = crate::archive_view::split(&dest) {
        if some_inside_archive(&sources) {
            // members of an archive dragged into another archive's view: out of theirs first
            take_out(cx, sources, move |real, cx| crate::archive_view::add_into(cx, archive.clone(), inner.clone(), real));
        } else {
            crate::archive_view::add_into(cx, archive, inner, sources);
        }
        return;
    }
    // items dragged out of an archive's folder view: their places are not files on the disk —
    // they are taken out into `dest` (the archive stays as it is), and the copies land there
    if some_inside_archive(&sources) {
        // TEMP (drag-debug): the drop reached the archive-out branch
        crate::dbg_log(&format!("drop out of archive: {} item(s) → {}", sources.len(), dest.display()));
        transfer_from_archives(cx, sources, dest);
        return;
    }
    let verb = match kind {
        Transfer::Copy => t!("Copying"),
        Transfer::Move => t!("Moving"),
    };
    let title = format!("{verb}: {} → {}", item_label(&sources), short(&dest));
    let tip = item_tip(&sources);
    let s = cx.global::<crate::settings::Settings>();
    let (fast, verify, limit) = (s.fast_file_ops, s.copy_verify.engine(), u64::from(s.copy_speed_limit) << 20);
    let arrived = Arc::new(std::sync::Mutex::new(Vec::<std::path::PathBuf>::new()));
    let landed = arrived.clone();
    let top = dest.clone();
    // a tag follows its item to where a move takes it (it followed a rename only): what is tagged is looked up here,
    // before the move; where each went is read from the engine's pairs on the worker, and the tags move when it is done
    let tagged = if kind == Transfer::Move { crate::tags::under(cx, &sources) } else { Vec::new() };
    let tag_moves = Arc::new(std::sync::Mutex::new(Vec::<(std::path::PathBuf, std::path::PathBuf)>::new()));
    let tags_went = tag_moves.clone();
    let on_done: Option<OnDone> = Some(Box::new(move |_, cx: &mut App| {
        crate::tags::follow(cx, &std::mem::take(&mut *tag_moves.lock().unwrap()));
        if let Some(f) = after {
            f(std::mem::take(&mut *arrived.lock().unwrap()), cx);
        }
    }));
    let cards: Vec<(String, std::path::PathBuf)> = if sources.len() > 1 { sources.iter().map(|s| (short(s), s.clone())).collect() } else { Vec::new() };
    // a single source's card wears the logo of its kind (before `work` takes the sources)
    let one_logo = sources
        .first()
        .map(|s| std::fs::symlink_metadata(s).map(|m| m.is_dir()).unwrap_or(false))
        .map(|dir| logo_for(kind == Transfer::Move, dir));
    let undo_slot: Option<UndoSlot> = record.then(new_undo_slot);
    let work_slot = undo_slot.clone();
    let work = move |t: Arc<Tracker>| {
        t.set_verify(verify);
        t.limit.store(limit, Ordering::Relaxed);
        // the scan before the first byte walks the whole batch: say so, instead of leaving a
        // silent elapsed timer while a big tree is being looked at (Explorer's word for it)
        (t.on_progress)(0, 0, Some(t!("Calculating").to_string()));
        // our engine (conflicts asked in one list); Windows' engine when it is turned off
        let r = if fast {
            rf_linux::fastcopy::transfer(kind, &sources, &dest, t.clone())
        } else {
            fileops::transfer_tracked(kind, &sources, &dest, t.clone())
        };
        let pairs = t.results.lock().unwrap().clone();
        *tags_went.lock().unwrap() = rf_core::tags::moved_to(&tagged, &pairs);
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
        if record && !pairs.is_empty() {
            let id = crate::undo::push(crate::undo::UndoOp::Transferred { kind, pairs });
            if let Some(slot) = &work_slot {
                set_undo_slot(slot, id);
            }
        }
        r
    };
    if cards.is_empty() {
        start_with_logo_undo(cx, title, work, on_done, one_logo, tip, undo_slot);
    } else {
        // one card per file: each follows its own progress, and the ones that have not started
        // yet wait as "Copy Pending" / "Move Pending" at 0 %
        start_group(cx, title.clone(), tip, cards, kind == Transfer::Move, work, on_done, undo_slot);
    }
}

/// Whether any of the sources sits inside an archive (a place in its folder view, not a file
/// on the disk — see [`crate::archive_view::split_inside`]).
fn some_inside_archive(sources: &[std::path::PathBuf]) -> bool {
    sources.iter().any(|p| crate::archive_view::split_inside(p).is_some())
}

/// Takes items out of the archives they sit in (in the background), then runs `then` on the
/// UI thread with the real files. An extraction failure lands in the Status Center as a failed
/// job of its own.
fn take_out(cx: &mut App, sources: Vec<std::path::PathBuf>, then: impl FnOnce(Vec<std::path::PathBuf>, &mut App) + 'static) {
    let work = cx.background_spawn({
        let s = sources.clone();
        async move { crate::archive_view::extract_items(&s, &|| false, &mut |_| {}) }
    });
    cx.spawn(async move |cx| {
        match work.await {
            Ok(real) => {
                cx.update(|cx| then(real, cx));
            }
            Err(e) => {
                let msg = format!("{e:#}");
                cx.update(|cx| {
                    start(cx, t!("Copying from archive:").to_string(), move |_| Err(anyhow::anyhow!(msg)))
                });
            }
        }
    })
    .detach();
}

/// A copy or move whose sources sit inside an archive (dragged out of its folder view): the
/// members are extracted into `dest` — the archive stays as it is, a member cannot be taken
/// out of it — so this is a copy whatever the drop asked for. The extraction folders are only
/// a stepping stone and are removed once the copies have landed.
fn transfer_from_archives(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf) {
    let inside: Vec<std::path::PathBuf> = sources
        .iter()
        .filter(|p| crate::archive_view::split_inside(p).is_some())
        .cloned()
        .collect();
    let plain: Vec<std::path::PathBuf> = sources
        .iter()
        .filter(|p| crate::archive_view::split_inside(p).is_none())
        .cloned()
        .collect();
    let title = format!("{} {} → {}", t!("Copying from archive:"), crate::i18n::items(sources.len()), short(&dest));
    let tip = item_tip(&sources);
    let s = cx.global::<crate::settings::Settings>();
    let (fast, verify, limit) = (s.fast_file_ops, s.copy_verify.engine(), u64::from(s.copy_speed_limit) << 20);
    start_logo_tip(cx, title, CardLogo::Archive, tip, move |t| {
        t.set_verify(verify);
        t.limit.store(limit, Ordering::Relaxed);
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        let real = match crate::archive_view::extract_items(&inside, &|| cancel.load(Ordering::Relaxed), &mut prog) {
            Ok(r) => r,
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => return Ok(false),
            Err(e) => return Err(e),
        };
        let mut all = plain.clone();
        all.extend(real.iter().cloned());
        let r = if fast {
            rf_linux::fastcopy::transfer(Transfer::Copy, &all, &dest, t.clone())
        } else {
            fileops::transfer_tracked(Transfer::Copy, &all, &dest, t.clone())
        };
        // the copies have landed: the extraction folders are not needed (clean_temp would
        // sweep up anything left behind days later)
        clean_out_temps(&real);
        r
    });
}

/// Removes the temp folders `extract_items` made for `real` (best effort): each one is the
/// direct child of the temp root the extraction went into.
fn clean_out_temps(real: &[std::path::PathBuf]) {
    let Ok(root) = crate::archive_view::temp_root() else { return };
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for p in real {
        let mut cur = p.as_path();
        while let Some(parent) = cur.parent() {
            if parent == root.as_path() {
                if !dirs.iter().any(|d| d == cur) {
                    dirs.push(cur.to_path_buf());
                }
                break;
            }
            cur = parent;
        }
    }
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A copy or move cut off by a crash or a shutdown: asked about once the main window is up
/// (Resume / Discard / Later), one job at a time.
pub fn offer_resume(cx: &mut App) {
    let found = cx.background_spawn(async {
        // let the window settle first; the scan itself is a directory listing
        std::thread::sleep(std::time::Duration::from_millis(700));
        rf_linux::fastcopy::interrupted()
    });
    cx.spawn(async move |cx| {
        let list = found.await;
        let Some(job) = list.into_iter().next() else { return };
        cx.update(|cx| {
            let Some(w) = cx.active_window().or_else(|| cx.windows().first().copied()) else { return };
            let _ = w.update(cx, |_, window, cx| ask_resume(job, window, cx));
        });
    })
    .detach();
}

fn ask_resume(job: rf_linux::fastcopy::Interrupted, window: &mut gpui_kit::Window, cx: &mut App) {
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
                rf_linux::fastcopy::discard(&j2.journal);
                offer_resume(cx);
                Ok(())
            }),
            Button::new(t!("Later"), Kind::Normal, |_, _, _| Ok(())),
        ],
        window,
        cx,
    );
}

/// Carries a cut-off job on in the Status Center, with its original plan.
pub fn resume_job(cx: &mut App, job: rf_linux::fastcopy::Interrupted) {
    let verb = match job.kind {
        Transfer::Copy => t!("Copying"),
        Transfer::Move => t!("Moving"),
    };
    let title = format!("{verb}: {} → {}", item_label(&job.sources), short(&job.dest));
    let tip = item_tip(&job.sources);
    let limit = u64::from(cx.global::<crate::settings::Settings>().copy_speed_limit) << 20;
    start_with_logo(cx, title, move |t| {
        t.limit.store(limit, Ordering::Relaxed);
        rf_linux::fastcopy::resume(&job.journal, t)
    }, None, None, tip);
}

pub fn archive_progress_pub(t: &Tracker) -> impl FnMut(rf_archive::Progress) + '_ {
    archive_progress(t)
}

/// Archive progress (bytes) → tracker units (permille, fits u32).
fn archive_progress(t: &Tracker) -> impl FnMut(rf_archive::Progress) + '_ {
    move |p: rf_archive::Progress| {
        let total = p.total_bytes.max(1);
        let done = (p.done_bytes.min(total) * 1000 / total) as u32;
        t.report_work(p.done_bytes.min(total), total, WorkUnit::Byte);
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

/// Asks for a folder (the desktop's folder dialog) and extracts the archives there: one
/// archive as is, several each the "smart" way (its own folder, unless it already is one).
/// Asks for a folder (the desktop's folder chooser) and copies the items there: F5 of Total Commander's keys in a tab with one
/// pane.
pub fn copy_pick(cx: &mut App, sources: Vec<std::path::PathBuf>) {
    let (tx, rx) = futures::channel::oneshot::channel::<Option<std::path::PathBuf>>();
    let title = t!("Copy to a folder").to_string();
    rf_linux::sta::run(move |owner| {
        let _ = tx.send(rf_linux::dialogs::pick(owner, &title, rf_linux::dialogs::Pick::Folder { initial: None }));
    });
    cx.spawn(async move |cx| {
        let Ok(Some(dest)) = rx.await else { return };
        cx.update(|cx| transfer(cx, Transfer::Copy, sources, dest));
    })
    .detach();
}

/// Asks for a folder (the desktop's folder chooser) and moves the items there.
pub fn move_pick(cx: &mut App, sources: Vec<std::path::PathBuf>) {
    let (tx, rx) = futures::channel::oneshot::channel::<Option<std::path::PathBuf>>();
    let title = t!("Move to a folder").to_string();
    rf_linux::sta::run(move |owner| {
        let _ = tx.send(rf_linux::dialogs::pick(owner, &title, rf_linux::dialogs::Pick::Folder { initial: None }));
    });
    cx.spawn(async move |cx| {
        let Ok(Some(dest)) = rx.await else { return };
        cx.update(|cx| transfer(cx, Transfer::Move, sources, dest));
    })
    .detach();
}

pub fn extract_pick(cx: &mut App, archives: Vec<std::path::PathBuf>) {
    if archives.is_empty() {
        return;
    }
    let (tx, rx) = futures::channel::oneshot::channel::<Option<std::path::PathBuf>>();
    let title = t!("Folder to extract to").to_string();
    rf_linux::sta::run(move |owner| {
        let _ = tx.send(rf_linux::dialogs::pick(owner, &title, rf_linux::dialogs::Pick::Folder { initial: None }));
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
    let title = match &to {
        ExtractTo::Into(d) | ExtractTo::SmartInto(d) => format!("{} {} → {}", t!("Extracting:"), short(&archive), short(d)),
        _ => format!("{} {}", t!("Extracting:"), short(&archive)),
    };
    // the folder holding the result, when it is a new one: opened afterwards if the user wants
    let made = Arc::new(parking_lot::Mutex::new(None::<std::path::PathBuf>));
    let made2 = made.clone();
    let work = move |t: Arc<Tracker>| {
        let opts = crate::archive_view::options(&archive);
        let parent = archive.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let smart = |into: &std::path::Path| match rf_archive::list_with(&archive, &opts) {
            Ok(entries) => {
                let (d, r) = rf_archive::smart_dest(&archive, into, &entries);
                let r = (r != parent).then_some(r);
                (d, r)
            }
            // (a wrong password and the like: the extraction below reports it)
            Err(_) => {
                let d = rf_archive::named_dir(&archive, into);
                (d.clone(), Some(d))
            }
        };
        let (dest, result) = match &to {
            ExtractTo::Here => (parent.clone(), None),
            ExtractTo::Named => {
                let d = rf_archive::smart_extract_dir(&archive);
                (d.clone(), Some(d))
            }
            ExtractTo::Into(d) => (d.clone(), Some(d.clone())),
            ExtractTo::Smart => smart(&parent),
            ExtractTo::SmartInto(d) => smart(d),
        };
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        match rf_archive::extract_with(&archive, &dest, &opts, &mut prog, &|| cancel.load(Ordering::Relaxed)) {
            Ok(_) => {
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
        let dir = made.lock().take();
        if let (true, Some(dir), true) = (ok, dir, cx.global::<crate::settings::Settings>().open_after_extract)
            && dir.is_dir()
        {
            crate::workspace::route_ipc(dir.to_string_lossy().into_owned(), cx);
        }
    });
    start_with_logo(cx, title, work, Some(done), Some(CardLogo::Archive), None);
}

/// Creates an archive with options: a password, a 7z dictionary size, parts of a given size.
pub fn compress_opts(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, format: rf_archive::Format, level: u32, opts: rf_archive::CompressOptions) {
    let title = format!("{} {} → {}", t!("Compressing:"), crate::i18n::items(sources.len()), short(&dest));
    let tip = item_tip(&sources);
    start_logo_tip(cx, title, CardLogo::Archive, tip, move |t| {
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        match rf_archive::compress_with(&sources, &dest, format, level, &opts, &mut prog, &|| cancel.load(Ordering::Relaxed)) {
            Ok(_) => Ok(true),
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(false),
            Err(e) => Err(e),
        }
    });
}

/// RAR through WinRAR's Rar.exe (`level` 0…9).
pub fn compress_rar(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, level: u32, password: Option<String>) {
    let title = format!("{} {} → {}", t!("Compressing:"), crate::i18n::items(sources.len()), short(&dest));
    let tip = item_tip(&sources);
    start_logo_tip(cx, title, CardLogo::Archive, tip, move |t| {
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        match rf_archive::compress_rar(&sources, &dest, level, password.as_deref(), &mut prog, &|| cancel.load(Ordering::Relaxed)) {
            Ok(_) => Ok(true),
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(false),
            Err(e) => Err(e),
        }
    });
}

pub fn compress(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, format: rf_archive::Format) {
    compress_level(cx, sources, dest, format, 5)
}

/// `level`: 0 store … 9 smallest.
pub fn compress_level(cx: &mut App, sources: Vec<std::path::PathBuf>, dest: std::path::PathBuf, format: rf_archive::Format, level: u32) {
    let title = format!("{} {} → {}", t!("Compressing:"), crate::i18n::items(sources.len()), short(&dest));
    let tip = item_tip(&sources);
    start_logo_tip(cx, title, CardLogo::Archive, tip, move |t| {
        let cancel = t.cancel.clone();
        let mut prog = archive_progress(&t);
        match rf_archive::compress(&sources, &dest, format, level, &mut prog, &|| cancel.load(Ordering::Relaxed)) {
            Ok(_) => Ok(true),
            Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => Ok(false),
            Err(e) => Err(e),
        }
    });
}

/// Archives into another archive format, each beside itself (`rf_archive::convert`). One after another in one Status Center entry;
/// the files that could not be converted are said at the end.
pub fn convert_archives(cx: &mut App, sources: Vec<std::path::PathBuf>, format: rf_archive::Format) {
    let title = format!("{} {} → {}", t!("Converting:"), crate::i18n::items(sources.len()), format.extension());
    let tip = item_tip(&sources);
    start_logo_tip(cx, title, CardLogo::Convert, tip, move |t| {
        let cancel = t.cancel.clone();
        let mut failed: Vec<(String, String)> = Vec::new();
        let n = sources.len() as u64;
        // (bytes of the archives finished, bytes of the one in work: the speed graph's counter
        // walks the whole run, not one archive)
        let mut cum = (0u64, 0u64);
        for (i, source) in sources.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let i = i as u64;
            // (each archive is its share of the bar)
            let mut prog = |p: rf_archive::Progress| {
                let total = p.total_bytes.max(1);
                let done = ((i * 1000 + p.done_bytes.min(total) * 1000 / total) / n.max(1)) as u32;
                if p.total_bytes != cum.1 {
                    cum.0 += cum.1;
                    cum.1 = p.total_bytes;
                }
                t.report_work(cum.0 + p.done_bytes.min(cum.1), cum.0 + cum.1, WorkUnit::Byte);
                (t.on_progress)(1000, done, Some(p.current));
            };
            match rf_archive::convert(source, format, 5, &mut prog, &|| cancel.load(Ordering::Relaxed)) {
                Ok(_) => {}
                Err(e) if e.downcast_ref::<rf_archive::Cancelled>().is_some() => return Ok(false),
                Err(e) => {
                    log::warn!("convert to {}: {}: {e:#}", format.extension(), source.display());
                    failed.push((rf_core::history::display_name(source), format!("{e:#}")));
                }
            }
        }
        match failed.first() {
            Some((name, why)) => anyhow::bail!(
                "{}",
                t!("{n} file(s) could not be converted. The first: {name}: {why}").replace("{n}", &failed.len().to_string()).replace("{name}", name).replace("{why}", why)
            ),
            None => Ok(true),
        }
    });
}

/// The files of `outcomes` that failed, named, with why (and logged).
fn failures(outcomes: &[rf_linux::convert::Outcome], to: &str) -> Vec<(String, String)> {
    outcomes
        .iter()
        .filter_map(|o| {
            let e = o.result.as_ref().err()?;
            log::warn!("convert to {to}: {}: {e:#}", o.source.display());
            Some((rf_core::history::display_name(&o.source), format!("{e:#}")))
        })
        .collect()
}

/// Pictures written in another format next to their originals (the converter). Nothing is replaced: a name that is taken gets a
/// number. The files run a few at a time; one that cannot be read is named when the work ends, and the others are still made.
pub fn convert_pictures(cx: &mut App, sources: Vec<std::path::PathBuf>, format: rf_convert::PictureFormat, options: rf_convert::PictureOptions) {
    let title = format!("{} {} → {}", t!("Converting:"), crate::convert_documents::named(&sources), format.label());
    let tip = item_tip(&sources);
    start_logo_tip(cx, title, CardLogo::Convert, tip, move |t| {
        let progress = |done: u32, total: u32, name: &str| {
            (t.on_progress)(total, done, Some(name.to_string()));
            t.report_work(done as u64, total as u64, WorkUnit::Item);
        };
        let outcomes = rf_linux::convert::pictures(&sources, format, &options, &t.cancel, &progress);
        match crate::convert_documents::failed_message(&failures(&outcomes, format.label())) {
            Some(m) => anyhow::bail!("{m}"),
            // (stopped before every file was begun: cancelled, not done)
            None => Ok(outcomes.len() == sources.len()),
        }
    });
}

/// Text files (plain text, Markdown, HTML) into one another, each beside itself.
pub fn convert_texts(cx: &mut App, sources: Vec<std::path::PathBuf>, format: rf_convert::TextFormat) {
    let title = format!("{} {} → {}", t!("Converting:"), crate::convert_documents::named(&sources), format.label());
    let tip = item_tip(&sources);
    start_logo_tip(cx, title, CardLogo::Convert, tip, move |t| {
        let mut failed: Vec<(String, String)> = Vec::new();
        let n = sources.len() as u32;
        for (i, source) in sources.iter().enumerate() {
            if t.cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            (t.on_progress)(n, i as u32, Some(rf_core::history::display_name(source)));
            t.report_work(i as u64, n as u64, WorkUnit::Item);
            if let Err(e) = rf_convert::convert_text_file(source, format) {
                log::warn!("convert to {}: {}: {e:#}", format.label(), source.display());
                failed.push((rf_core::history::display_name(source), format!("{e:#}")));
            }
        }
        match crate::convert_documents::failed_message(&failed) {
            Some(m) => anyhow::bail!("{m}"),
            None => Ok(true),
        }
    });
}

/// Audio files written in another audio format next to the originals: one after another, each in a helper process of its own
/// (`convert_audio`), the bar moving with the time of the file in work. A cancel ends the helper and removes the half-written file.
pub fn convert_audio(cx: &mut App, sources: Vec<std::path::PathBuf>, format: rf_convert::AudioFormat, options: rf_convert::AudioOptions) {
    let title = format!("{} {} → {}", t!("Converting:"), crate::convert_documents::named(&sources), format.label());
    let tip = item_tip(&sources);
    start_logo_tip(cx, title, CardLogo::Convert, tip, move |t| {
        let mut progress = |overall: f32, name: &str| {
            (t.on_progress)(1000, (overall.clamp(0.0, 1.0) * 1000.0) as u32, Some(name.to_string()));
            // (files done: the helper reports the whole's fraction, one file at a time)
            let count = (overall.clamp(0.0, 1.0) * sources.len() as f32) as u64;
            t.report_work(count, sources.len() as u64, WorkUnit::Item);
        };
        let outcomes = crate::convert_audio::convert_files(&sources, format, &options, &t.cancel, &mut progress);
        match crate::convert_documents::failed_message(&failures(&outcomes, format.label())) {
            Some(m) => anyhow::bail!("{m}"),
            // (stopped before every file was done: cancelled, not finished)
            None => Ok(outcomes.len() == sources.len()),
        }
    });
}

/// Tables (CSV, XLSX, ODS, JSON…) into one another, each beside itself, each in a helper process (`convert_table`).
pub fn convert_tables(cx: &mut App, sources: Vec<std::path::PathBuf>, format: rf_convert::TableFormat, options: rf_convert::TableOptions) {
    let title = format!("{} {} → {}", t!("Converting:"), crate::convert_documents::named(&sources), format.label());
    let tip = item_tip(&sources);
    start_logo_tip(cx, title, CardLogo::Convert, tip, move |t| {
        let mut failed: Vec<(String, String)> = Vec::new();
        let n = sources.len() as u32;
        for (i, source) in sources.iter().enumerate() {
            if t.cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            (t.on_progress)(n, i as u32, Some(rf_core::history::display_name(source)));
            t.report_work(i as u64, n as u64, WorkUnit::Item);
            match crate::convert_table::convert_file(source, format, &options, &t.cancel) {
                Ok(Some(_)) => {}
                Ok(None) => return Ok(false),
                Err(e) => {
                    log::warn!("convert to {}: {}: {e:#}", format.label(), source.display());
                    failed.push((rf_core::history::display_name(source), format!("{e:#}")));
                }
            }
        }
        match crate::convert_documents::failed_message(&failed) {
            Some(m) => anyhow::bail!("{m}"),
            None => Ok(true),
        }
    });
}

pub fn delete(cx: &mut App, paths: Vec<std::path::PathBuf>, permanent: bool) {
    delete_ex(cx, paths, permanent, true)
}

pub fn delete_ex(cx: &mut App, paths: Vec<std::path::PathBuf>, permanent: bool, record: bool) {
    let what = item_label(&paths);
    let title = if permanent {
        format!("{} {what}", t!("Permanently deleting:"))
    } else {
        format!("{} {what}", t!("Moving to Trash:"))
    };
    let tip = item_tip(&paths);
    let fast = cx.global::<crate::settings::Settings>().fast_file_ops;
    let undo_slot: UndoSlot = new_undo_slot();
    let work_slot = undo_slot.clone();
    start_with_logo_undo(cx, title, move |t| {
        // permanent: our parallel delete (the shell takes what it can't); recycle bin: the shell
        let r = if permanent && fast {
            rf_linux::fastdelete::delete_permanent(&paths, t.clone(), rf_linux::fastdelete::threads_for(&paths))
        } else {
            fileops::delete_tracked(&paths, permanent, t.clone())
        };
        let pairs = t.results.lock().unwrap().clone();
        if record && !permanent && !pairs.is_empty() {
            let id = crate::undo::push(crate::undo::UndoOp::Recycled { pairs });
            set_undo_slot(&work_slot, id);
        }
        r
    }, None, Some(CardLogo::Delete), tip, Some(undo_slot));
}

/// Puts the operations' progress on TimFolders' taskbar / dock icon (when it changed by a tenth of
/// a percent or more).
pub fn sync_taskbar(ops: &Entity<Ops>, cx: &mut App) {
    use rf_linux::taskbar_progress::State;
    thread_local! {
        static LAST: std::cell::Cell<State> = const { std::cell::Cell::new(State::None) };
    }
    let state = match ops.read(cx).taskbar() {
        State::Normal(v) => State::Normal((v * 1000.0).round() / 1000.0),
        State::Paused(v) => State::Paused((v * 1000.0).round() / 1000.0),
        State::Error(v) => State::Error((v * 1000.0).round() / 1000.0),
        s => s,
    };
    if LAST.with(|l| l.replace(state)) != state {
        rf_linux::taskbar_progress::set(state);
    }
}

/// Title-bar button (top right, like Files): a spinning loader while work runs — still when
/// every job is paused — the checklist when idle, red when a failure has not been looked at.
/// Click toggles the flyout.
pub fn render_button(ops: &Entity<Ops>, p: &Palette, cx: &App) -> AnyElement {
    let o = ops.read(cx);
    let running = o.running();
    let all_paused = o.all_paused();
    let (open, unseen) = (o.open, o.unseen_failure);
    let ops = ops.clone();
    let color = if unseen { p.danger } else if running > 0 { p.accent } else { p.text };
    // an unseen failure wins over all of it; otherwise the loader says "working" — spinning
    // while something actually runs, still when the whole set is paused
    let icon: AnyElement = if unseen {
        Icon::new(L::CircleAlert).size(px(16.)).into_any_element()
    } else if running == 0 {
        Icon::new(L::ListChecks).size(px(16.)).into_any_element()
    } else if all_paused {
        Icon::new(L::LoaderCircle).size(px(16.)).into_any_element()
    } else {
        Icon::new(L::LoaderCircle)
            .size(px(16.))
            // one turn per 0.9 s, linear (easing wobbles at this size), 30 fps is plenty
            .with_animation(
                "sc-spin",
                Animation::new(Duration::from_millis(900)).repeat().with_max_fps(30.),
                move |el, t| el.rotate(radians(t * 2.0 * std::f32::consts::PI)),
            )
            .into_any_element()
    };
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
        .child(icon)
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

/// Which logo a transfer card wears.
fn logo_for(moving: bool, is_dir: bool) -> CardLogo {
    match (moving, is_dir) {
        (true, true) => CardLogo::DirMove,
        (true, false) => CardLogo::FileMove,
        (false, true) => CardLogo::DirCopy,
        (false, false) => CardLogo::FileCopy,
    }
}

const FILE_MOVE_SVG: &[u8] = include_bytes!("../assets/icons/file-move.svg");
const DIR_MOVE_SVG: &[u8] = include_bytes!("../assets/icons/folder-move.svg");

/// The move logos: vector traces of the original pictures, drawn like the Lucide glyphs —
/// `currentColor` tinted with the same colour, so they match the copy icons in every theme.
fn move_logo(source: &'static [u8], color: gpui_kit::Hsla) -> AnyElement {
    svg()
        .data(source)
        .size(px(16.))
        .flex_shrink_0()
        .text_color(color)
        .into_any_element()
}

/// The Status Center flyout under the title-bar button, with a click-away layer behind it.
pub fn render_flyout(ops: &Entity<Ops>, p: &Palette, top: Pixels, cx: &App) -> Option<AnyElement> {
    let o = ops.read(cx);
    if !o.open || !o.in_window {
        return None;
    }
    let any_finished = o.ops.iter().any(|x| x.group.is_none() && !matches!(x.phase, OpPhase::Running | OpPhase::Pending))
        || o.groups.iter().any(|g| {
            !g.children.is_empty()
                && g.children
                    .iter()
                    .all(|id| o.ops.iter().find(|x| x.id == *id).is_none_or(|x| !matches!(x.phase, OpPhase::Running | OpPhase::Pending)))
        });
    let mut list = v_flex().gap_1();
    // newest first: standalone cards and group headers, each group owning its child cards
    let mut entries: Vec<(u64, bool)> = Vec::new();
    for op in &o.ops {
        if op.group.is_none() {
            entries.push((op.id, false));
        }
    }
    for g in &o.groups {
        if !g.children.is_empty() {
            entries.push((g.id, true));
        }
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    for (id, is_group) in entries {
        if is_group {
            if let Some(g) = o.groups.iter().find(|g| g.id == id) {
                list = list.child(render_group(ops, o, g, p));
            }
        } else if let Some(op) = o.ops.iter().find(|x| x.id == id) {
            list = list.child(render_op(ops, op, p));
        }
    }
    // the heading's second line: how much runs, how fast right now, how long left —
    // the speed summed per unit, the ETA the slowest predictable card sets
    let run: Vec<&OpState> = o.ops.iter().filter(|x| matches!(x.phase, OpPhase::Running | OpPhase::Pending)).collect();
    let stats: Option<String> = (!run.is_empty()).then(|| {
        let mut parts: Vec<String> = vec![format!("{} {}", run.len(), t!("running"))];
        let mut speed: Vec<String> = Vec::new();
        let (mut bytes, mut items, mut eta) = (0.0f64, 0.0f64, 0.0f32);
        for x in run.iter() {
            if x.paused.load(Ordering::Relaxed) {
                continue;
            }
            let elapsed = x.started.elapsed().as_secs_f32();
            match x.unit {
                Some(WorkUnit::Byte) => bytes += x.speed,
                Some(WorkUnit::Item) => items += x.speed,
                None => {}
            }
            let (frac, have) = if x.work_total > 0 {
                ((x.last_work / x.work_total as f64) as f32, x.speed > 0.0)
            } else if x.total > 0 {
                ((x.done as f32 / x.total as f32).clamp(0.0, 1.0), true)
            } else {
                (0.0, false)
            };
            if have && frac > 0.03 && frac < 1.0 && elapsed > 1.5 {
                eta = eta.max(elapsed * (1.0 - frac) / frac);
            }
        }
        if bytes > 0.0 {
            speed.push(format!("{}{}", rf_core::format::size(bytes as u64), "/s"));
        }
        if items > 0.0 {
            speed.push(format!("{} {}", items as u64, t!("files/s")));
        }
        if !speed.is_empty() {
            parts.push(speed.join(" + "));
        }
        if eta > 0.0 {
            parts.push(format!("{} {}", fmt_duration(eta), t!("left")));
        }
        parts.join(" · ")
    });
    let (close_e, clear_e) = (ops.clone(), ops.clone());
    let body: AnyElement = if o.ops.is_empty() {
        div()
            .py_6()
            .flex()
            .justify_center()
            .text_sm()
            .text_color(p.text_secondary)
            .child(t!("No ongoing file operations"))
            .into_any_element()
    } else {
        // the overlay bar the file lists use: it shows while the list is scrolled, like Explorer's
        div()
            .relative()
            .child(div().id("sc-list").max_h(px(460.)).overflow_y_scroll().track_scroll(&o.scroll).child(list))
            .child(Scrollbar::vertical(&o.scroll).id("sc-scrollbar").mode(crate::settings::vertical_scrollbar_mode(cx)))
            .into_any_element()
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
                    // swallow hover and clicks so the file list behind stays inert while the
                    // flyout is up; once it closes the layer is gone and the list reacts again
                    .occlude()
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
                            .child(
                                v_flex()
                                    .flex_1()
                                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Status Center")))
                                    .when_some(stats, |d, s| d.child(div().text_xs().text_color(p.text_secondary).child(s))),
                            )
                            .child(
                                div()
                                    .id("sc-clear")
                                    .size(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(theme::RADIUS_SM)
                                    .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Clear")).build(w, cx))
                                    .when(!any_finished, |d| d.text_color(p.text_tertiary))
                                    .when(any_finished, |d| {
                                        d.text_color(p.text_secondary)
                                            .hover(|s| s.bg(p.hover))
                                            .active(|s| s.bg(p.pressed))
                                            .on_click(move |_, _, cx| clear_e.update(cx, |o, cx| o.clear_finished(cx)))
                                    })
                                    .child(Icon::new(L::Trash).size(px(14.))),
                            ),
                    )
                    .child(body),
            )
            .into_any_element(),
    )
}

fn card_logo(logo: Option<CardLogo>, fallback: L, color: gpui_kit::Hsla) -> AnyElement {
    match logo {
        Some(CardLogo::FileCopy) => Icon::new(L::Files).size(px(16.)).text_color(color).into_any_element(),
        Some(CardLogo::DirCopy) => Icon::new(L::Folders).size(px(16.)).text_color(color).into_any_element(),
        Some(CardLogo::FileMove) => move_logo(FILE_MOVE_SVG, color),
        Some(CardLogo::DirMove) => move_logo(DIR_MOVE_SVG, color),
        Some(CardLogo::Archive) => Icon::new(L::FileArchive).size(px(16.)).text_color(color).into_any_element(),
        Some(CardLogo::Delete) => Icon::new(L::Trash).size(px(16.)).text_color(color).into_any_element(),
        Some(CardLogo::Convert) => Icon::new(L::FilePen).size(px(16.)).text_color(color).into_any_element(),
        None => Icon::new(fallback).size(px(16.)).text_color(color).into_any_element(),
    }
}

/// An Undo icon button for a completed card or group whose recorded entry is still on the
/// undo stack.
fn undo_button(id: (&'static str, usize), ops: &Entity<Ops>, undo_id: u64, p: &Palette) -> AnyElement {
    let ops_e = ops.clone();
    div()
        .id(id)
        .size(px(24.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_SM)
        .text_color(p.text_secondary)
        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Undo")).build(w, cx))
        .hover(|s| s.bg(p.pressed))
        .child(Icon::new(L::Undo2).size(px(14.)))
        .on_click(move |_, _, cx| {
            crate::undo::undo_entry(undo_id, cx);
            ops_e.update(cx, |_, cx| cx.notify());
        })
        .into_any_element()
}

fn render_op(ops: &Entity<Ops>, op: &OpState, p: &Palette) -> AnyElement {
    let frac = if op.total > 0 { op.done as f32 / op.total as f32 } else { 0.0 };
    let pause = op.paused.clone();
    let is_paused = op.paused.load(Ordering::Relaxed);
    let pending = op.phase == OpPhase::Pending;
    // pending cards are part of the operation too: they show the bar and the pause button
    let active = matches!(op.phase, OpPhase::Running | OpPhase::Pending);
    let (ops_e, op_id) = (ops.clone(), op.id);
    let (status, color, icon) = match &op.phase {
        OpPhase::Pending => (
            (if op.moving { t!("Move Pending") } else { t!("Copy Pending") }).to_string(),
            p.text_secondary,
            L::Clock,
        ),
        OpPhase::Running if is_paused => (t!("Paused").to_string(), p.text_secondary, L::Pause),
        OpPhase::Running => {
            let elapsed = op.started.elapsed().as_secs_f32();
            // ETA from the average rate so far; only once there is enough signal
            let eta = (frac > 0.03 && frac < 1.0 && elapsed > 1.5).then(|| elapsed * (1.0 - frac) / frac);
            let text = if op.total == 0 {
                format!("{} {}", elapsed as u64, t!("s"))
            } else {
                let pct = crate::i18n::pct(frac * 100.0);
                match eta {
                    Some(r) => format!("{pct} · {} {}", fmt_duration(r), t!("left")),
                    None => format!("{pct} · {} {}", elapsed as u64, t!("s")),
                }
            };
            (text, p.text_secondary, L::LoaderCircle)
        }
        OpPhase::Done => (match op.ended_at {
            Some(end) => completed_in(end.duration_since(op.started).as_millis() as u64),
            None => t!("Completed").to_string(),
        }, p.accent, L::CircleCheck),
        OpPhase::Cancelled if op.cancelled_by_user => {
            let ms = op
                .ended_at
                .map_or_else(|| op.started.elapsed().as_millis() as u64, |end| end.saturating_duration_since(op.started).as_millis() as u64);
            (cancelled_by_user_in(ms), p.danger, L::CircleSlash)
        }
        OpPhase::Cancelled => (t!("Cancelled").to_string(), p.text_secondary, L::CircleSlash),
        OpPhase::Failed(e) => (format!("{} {}", t!("Error:"), crate::i18n::td(e)), p.danger, L::CircleAlert),
    };
    let can_details = !op.samples.is_empty();
    let undo_id = if op.phase == OpPhase::Done {
        op.undo_id.filter(|id| crate::undo::is_undoable(*id))
    } else {
        None
    };
    let icon_color = match &op.phase {
        OpPhase::Running => p.accent,
        OpPhase::Done => gpui_kit::rgb(0x30D158).into(),
        _ => color,
    };
    // the card's logo: the kind of work at a glance; other operations keep their phase glyph
    let logo_el = card_logo(op.logo, icon, icon_color);
    let row = h_flex()
        .id(("op", op.id as usize))
        .group("op")
        .gap_3()
        .px_3()
        .py_2()
        .items_start()
        .rounded(theme::RADIUS_SM)
        .hover(|s| s.bg(p.hover))
        .child(div().pt(px(2.)).child(logo_el))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .id(("op-title", op.id as usize))
                        .text_sm()
                        .overflow_hidden()
                        .text_overflow(crate::theme::ellipsis())
                        .whitespace_nowrap()
                        .when_some(op.tip.clone(), |d, tip| {
                            d.tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
                        })
                        .child(op.title.clone()),
                )
                .when(active, |d| {
                    d.child(
                        div()
                            .h(px(3.))
                            .w_full()
                            .rounded_full()
                            .bg(p.pressed)
                            // pending: an empty track; unknown total (git, network): a short accent segment
                            .child(div().h_full().rounded_full().bg(p.accent).w(relative(if pending { 0.0 } else if op.total == 0 { 0.15 } else { frac.max(0.02) }))),
                    )
                })
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(p.text_secondary)
                        // no flex_shrink_0: a long error (a path plus a message) wraps onto as
                        // many lines as it needs instead of running past the panel's edge
                        .child(div().text_color(color).child(status))
                        .children(op.current.clone().filter(|_| active).map(|c| {
                            div().flex_1().min_w_0().overflow_hidden().text_overflow(crate::theme::ellipsis()).whitespace_nowrap().child(c)
                        })),
                ),
        )
        .when(active, |d| {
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
                        move |_, _, cx| {
                            pause.store(!is_paused, Ordering::Relaxed);
                            ops_e.update(cx, |_, cx| cx.notify());
                        }
                    }),
            )
        })
        .when_some(undo_id, |d, uid| d.child(undo_button(("op-undo", op.id as usize), ops, uid, p)))
        .when(can_details && undo_id.is_none(), |d| {
            d.child(
                div()
                    .id(("op-details", op.id as usize))
                    .size(px(24.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme::RADIUS_SM)
                    .text_color(p.text_secondary)
                    .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Details")).build(w, cx))
                    .hover(|s| s.bg(p.pressed))
                    .child(Icon::new(if op.expanded { L::ChevronUp } else { L::ChevronDown }).size(px(12.)))
                    .on_click({
                        let ops_e = ops.clone();
                        move |_, _, cx| {
                            ops_e.update(cx, |o, cx| {
                                if let Some(op) = o.ops.iter_mut().find(|x| x.id == op_id) {
                                    op.expanded = !op.expanded;
                                    cx.notify();
                                }
                            });
                            // the curve slides between progress ticks: the wake-up loop
                            // (idempotent) covers this card and every other one
                            ensure_scroll(ops_e.clone(), cx);
                        }
                    }),
            )
        })
        .child(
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
                    gpui_kit::component::tooltip::Tooltip::new(if active { t!("Cancel") } else { t!("Close") }).build(w, cx)
                })
                .hover(|s| s.bg(p.pressed))
                .child(Icon::new(L::X).size(px(12.)))
                .on_click(move |_, _, cx| {
                    ops_e.update(cx, |o, cx| {
                        if active {
                            o.cancel_op(op_id);
                        } else {
                            o.remove_op(op_id);
                        }
                        cx.notify();
                    });
                }),
        );
    let mut card = v_flex().child(row);
    if op.expanded && can_details {
        card = card.child(render_details(op, p));
    }
    card.into_any_element()
}

/// A group of cards started together (one per source): the top level shows the whole
/// operation's title, progress, percentage and time left, with Pause/Cancel for all of its
/// sub-tasks; the chevron expands the individual cards like a folder.
fn render_group(ops: &Entity<Ops>, o: &Ops, group: &OpGroup, p: &Palette) -> AnyElement {
    let children: Vec<&OpState> = group.children.iter().filter_map(|id| o.ops.iter().find(|op| op.id == *id)).collect();
    if children.is_empty() {
        return div().into_any_element();
    }
    let active_children: Vec<&OpState> = children
        .iter()
        .copied()
        .filter(|op| matches!(op.phase, OpPhase::Running | OpPhase::Pending))
        .collect();
    let active = !active_children.is_empty();
    let any_running = active_children.iter().any(|op| op.phase == OpPhase::Running);
    let all_paused = active && active_children.iter().all(|op| op.paused.load(Ordering::Relaxed));

    // The group's progress: byte-weighted when the cards know their bytes, otherwise the
    // average of the cards' own fractions. The speed sums the cards that are actually working.
    let mut bytes_total = 0u64;
    let mut bytes_done = 0u64;
    let mut frac_sum = 0.0f64;
    let mut frac_n = 0usize;
    let mut byte_speed = 0.0f64;
    for c in &children {
        let is_done = c.phase == OpPhase::Done;
        if c.work_total > 0 {
            bytes_total += c.work_total;
            let done = if is_done { c.work_total } else { (c.last_work.max(0.0) as u64).min(c.work_total) };
            bytes_done += done;
            if c.phase == OpPhase::Running && !c.paused.load(Ordering::Relaxed) {
                byte_speed += c.speed;
            }
        } else if c.total > 0 {
            frac_sum += if is_done { 1.0 } else { (c.done as f64 / c.total as f64).clamp(0.0, 1.0) };
            frac_n += 1;
        } else if is_done {
            frac_sum += 1.0;
            frac_n += 1;
        }
    }
    let frac = if bytes_total > 0 {
        (bytes_done as f64 / bytes_total as f64).clamp(0.0, 1.0) as f32
    } else if frac_n > 0 {
        (frac_sum / frac_n as f64) as f32
    } else {
        0.0
    };
    let elapsed = group.started.elapsed().as_secs_f32();
    let eta = if active && frac > 0.03 && frac < 1.0 && elapsed > 1.5 {
        if bytes_total > 0 && byte_speed > 0.0 {
            let remaining = bytes_total.saturating_sub(bytes_done) as f64;
            Some((remaining / byte_speed) as f32)
        } else {
            Some(elapsed * (1.0 - frac) / frac)
        }
    } else {
        None
    };
    let pct_text = crate::i18n::pct(frac * 100.0);
    let (status, color, icon) = if active {
        if all_paused {
            let text = if frac > 0.0 { format!("{pct_text} · {}", t!("Paused")) } else { t!("Paused").to_string() };
            (text, p.text_secondary, L::Pause)
        } else if !any_running {
            ((if group.moving { t!("Move Pending") } else { t!("Copy Pending") }).to_string(), p.text_secondary, L::Clock)
        } else {
            let text = match eta {
                Some(r) => format!("{pct_text} · {} {}", fmt_duration(r), t!("left")),
                None => format!("{pct_text} · {} {}", elapsed as u64, t!("s")),
            };
            (text, p.text_secondary, L::LoaderCircle)
        }
    } else if let Some(e) = children.iter().find_map(|c| match &c.phase {
        OpPhase::Failed(e) => Some(e),
        _ => None,
    }) {
        (format!("{} {}", t!("Error:"), crate::i18n::td(e)), p.danger, L::CircleAlert)
    } else if group.user_cancelled || (children.iter().any(|c| matches!(c.phase, OpPhase::Cancelled)) && children.iter().any(|c| !matches!(c.phase, OpPhase::Done))) {
        if group.user_cancelled || children.iter().any(|c| matches!(c.phase, OpPhase::Cancelled) && c.cancelled_by_user) {
            let end = children.iter().filter_map(|c| c.ended_at).max();
            let ms = end.map_or_else(|| group.started.elapsed().as_millis() as u64, |end| end.saturating_duration_since(group.started).as_millis() as u64);
            (cancelled_by_user_in(ms), p.danger, L::CircleSlash)
        } else {
            (t!("Cancelled").to_string(), p.text_secondary, L::CircleSlash)
        }
    } else {
        let end = children.iter().filter_map(|c| c.ended_at).max();
        let text = match end {
            Some(end) => completed_in(end.saturating_duration_since(group.started).as_millis() as u64),
            None => t!("Completed").to_string(),
        };
        (text, p.accent, L::CircleCheck)
    };
    let icon_color = if active {
        p.accent
    } else if !group.user_cancelled && children.iter().all(|c| c.phase == OpPhase::Done) {
        gpui_kit::rgb(0x30D158).into()
    } else {
        color
    };
    let group_logo = children.iter().find_map(|c| c.logo);
    let logo_el = card_logo(group_logo, icon, icon_color);
    let expanded = group.expanded;
    let gid = group.id;
    let group_undo = group.undo_id.filter(|id| crate::undo::is_undoable(*id));
    let (ops_toggle, ops_pause, ops_close) = (ops.clone(), ops.clone(), ops.clone());

    let row = h_flex()
        .id(("grp", gid as usize))
        .gap_2()
        .px_3()
        .py_2()
        .items_start()
        .rounded(theme::RADIUS_SM)
        .hover(|s| s.bg(p.hover))
        .child(
            div()
                .id(("grp-toggle", gid as usize))
                .size(px(20.))
                .mt(px(1.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme::RADIUS_SM)
                .text_color(p.text_secondary)
                .hover(|s| s.bg(p.pressed))
                .child(Icon::new(if expanded { L::ChevronDown } else { L::ChevronRight }).size(px(12.)))
                .on_click(move |_, _, cx| {
                    ops_toggle.update(cx, |o, cx| {
                        o.toggle_group_expanded(gid);
                        cx.notify();
                    });
                }),
        )
        .child(div().pt(px(2.)).child(logo_el))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .id(("grp-title", gid as usize))
                        .text_sm()
                        .overflow_hidden()
                        .text_overflow(crate::theme::ellipsis())
                        .whitespace_nowrap()
                        .when_some(group.tip.clone(), |d, tip| {
                            d.tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
                        })
                        .child(group.title.clone()),
                )
                .when(active, |d| {
                    let fill = if !any_running {
                        0.0
                    } else if bytes_total > 0 || frac_n > 0 {
                        frac.max(0.02)
                    } else {
                        0.15
                    };
                    d.child(
                        div()
                            .h(px(3.))
                            .w_full()
                            .rounded_full()
                            .bg(p.pressed)
                            .child(div().h_full().rounded_full().bg(p.accent).w(relative(fill))),
                    )
                })
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .child(div().text_color(color).child(status)),
                ),
        )
        .when(active, |d| {
            d.child(
                div()
                    .id(("grp-pause", gid as usize))
                    .size(px(24.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme::RADIUS_SM)
                    .text_color(p.text_secondary)
                    .tooltip(move |w, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(if all_paused { t!("Resume") } else { t!("Pause") }).build(w, cx)
                    })
                    .hover(|s| s.bg(p.pressed))
                    .child(Icon::new(if all_paused { L::Play } else { L::Pause }).size(px(12.)))
                    .on_click(move |_, _, cx| {
                        ops_pause.update(cx, |o, cx| {
                            o.toggle_group_pause(gid);
                            cx.notify();
                        });
                    }),
            )
        })
        .when_some(group_undo, |d, uid| d.child(undo_button(("grp-undo", gid as usize), ops, uid, p)))
        .child(
            div()
                .id(("grp-x", gid as usize))
                .size(px(24.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme::RADIUS_SM)
                .text_color(p.text_secondary)
                .tooltip(move |w, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(if active { t!("Cancel") } else { t!("Close") }).build(w, cx)
                })
                .hover(|s| s.bg(p.pressed))
                .child(Icon::new(L::X).size(px(12.)))
                .on_click(move |_, _, cx| {
                    ops_close.update(cx, |o, cx| {
                        if active {
                            o.cancel_group(gid);
                        } else {
                            o.remove_group(gid);
                        }
                        cx.notify();
                    });
                }),
        );
    let mut card = v_flex().child(row);
    if expanded {
        let kids: Vec<AnyElement> = children.iter().map(|child| render_op(ops, child, p)).collect();
        card = card.child(
            div()
                .ml(px(10.))
                .pl(px(8.))
                .border_l_1()
                .border_color(p.border)
                .child(v_flex().gap_1().children(kids)),
        );
    }
    card.into_any_element()
}

/// While an expanded card's operation runs, wake the graph every 150 ms so the curve slides
/// smoothly between progress ticks. The loop ends by itself when the card collapses, the panel
/// closes, the operation ends or the work is paused.
/// The graph's wake-up: one loop for the app's whole life, awake while a card's
/// details are open over a running operation. The old per-card spawn died on
/// events it should not have seen (a theme switch, a reopened panel), leaving
/// the graph moving only with the cursor; a permanent loop cannot die early.
fn ensure_scroll(entity: Entity<Ops>, cx: &mut App) {
    static SPAWNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if SPAWNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    cx.spawn(async move |cx| {
        loop {
            entity.update(cx, |o, cx| {
                let visible = |x: &OpState| x.group.is_none_or(|gid| o.groups.iter().find(|g| g.id == gid).is_none_or(|g| g.expanded));
                let live = o.open && o.ops.iter().any(|x| x.expanded && matches!(x.phase, OpPhase::Running) && visible(x));
                if live {
                    // paused cards keep the graph running: a zero-rate sample each tick
                    // makes the curve fall to 0 and the window slide on
                    for x in o.ops.iter_mut() {
                        if x.expanded && matches!(x.phase, OpPhase::Running) && x.paused.load(Ordering::Relaxed) && visible(x) {
                            x.push_work(Instant::now(), x.last_work, x.unit.unwrap_or(WorkUnit::Byte), x.work_total);
                        }
                    }
                    cx.notify();
                }
            });
            cx.background_executor().timer(Duration::from_millis(150)).await;
        }
    })
    .detach();
}

/// The card's open details: the current and the average speed, how much of the work is done,
/// and the speed curve. The curve fills the plot from the left while the operation is younger
/// than the window; past it the window slides — old speed leaves at the left, new enters at the
/// right. Colors follow the theme, dark and light alike.
fn render_details(op: &OpState, p: &Palette) -> AnyElement {
    let unit = op.unit.unwrap_or(WorkUnit::Byte);
    let running = matches!(op.phase, OpPhase::Running | OpPhase::Pending);
    // a finished operation's curve freezes where its last sample landed
    let now = if running { Instant::now() } else { op.samples.back().map(|s| s.t).unwrap_or(op.started) };
    let cur = if op.paused.load(Ordering::Relaxed) && matches!(op.phase, OpPhase::Running) { 0.0 } else { op.speed };
    let samples: Vec<Sample> = op.samples.iter().copied().collect();
    let avg = speed_chart::average_rate(&samples);
    let (x0, _x1, pts) = speed_chart::graph_points(&samples, now, cur);
    // the axis is pinned: times rebase onto the window's start, so the scale never
    // moves and no tick flickers in or out — 0 s is always the window's left edge
    let curve: Vec<(f64, f64)> = speed_chart::catmull_rom(&pts, 8).into_iter().map(|(t, v)| (t - x0, v)).collect();
    let peak = curve.iter().fold(0.0f64, |m, (_, v)| m.max(*v));
    let (step, top) = speed_chart::axis(peak);
    let speed_text = |v: f64| match unit {
        WorkUnit::Byte => format!("{}{}", rf_core::format::size(v.max(0.0) as u64), "/s"),
        WorkUnit::Item => format!("{:.1} {}", v.max(0.0), t!("files/s")),
    };
    let done_text = if op.work_total > 0 {
        match unit {
            WorkUnit::Byte => format!("{} {} {}", rf_core::format::size(op.last_work.max(0.0) as u64), t!("of"), rf_core::format::size(op.work_total)),
            WorkUnit::Item => format!("{} {} {}", op.last_work as u64, t!("of"), op.work_total),
        }
    } else {
        String::new()
    };
    let telemetry = h_flex()
        .gap_3()
        .text_xs()
        .text_color(p.text_secondary)
        .child(div().child(format!("{} {}", t!("Current"), speed_text(cur))))
        .child(div().child(format!("{} {}", t!("Average"), speed_text(avg))))
        .when(!done_text.is_empty(), |d| d.child(div().child(done_text)));

    // the plot: gridlines, fill, curve and guide on a canvas; labels, badge are real text
    let (line_c, fill_c, muted_c) = if p.dark {
        (0x38D9FFu32, 0x6366F1u32, 0x94A3B8u32)
    } else {
        (0x005FB8u32, 0x6366F1u32, 0x64748Bu32)
    };

    // the axis speaks in whole numbers of one unit ("15 MB/s", never "14.3 MB/s")
    let (y_scale, axis_unit) = match unit {
        WorkUnit::Byte => {
            if step >= 1e9 {
                (1e9, "GB/s")
            } else if step >= 1e6 {
                (1e6, "MB/s")
            } else if step >= 1e3 {
                (1e3, "KB/s")
            } else {
                (1.0, "B/s")
            }
        }
        WorkUnit::Item => (1.0, t!("files/s")),
    };
    let y_label = |v: f64| format!("{} {}", (v / y_scale).round() as u64, axis_unit);
    let mut y_labels: Vec<String> = Vec::new();
    let mut v = top;
    while v > -1e-9 {
        y_labels.push(if v <= 1e-9 { "0".to_string() } else { y_label(v) });
        v -= step;
    }
    let (lx, ly) = curve.last().copied().unwrap_or((0.0, 0.0));
    let fx = ((lx / speed_chart::WINDOW) as f32).clamp(0.0, 1.0);
    let fy = (1.0 - (ly / top).clamp(0.0, 1.0)) as f32;

    let plot = div()
        // no flex_1 here: a column-flex child with flex-basis 0 collapses, and the
        // absolute children (canvas, badge) then inherit the collapsed height
        .relative()
        .h(px(96.))
        .child(
            // the plot as SVG: crisp at any scale, its colors from the theme. The element
            // paints only when a text color is set (it stands in for currentColor).
            svg()
                .data(speed_chart::svg(&curve, 0.0, speed_chart::WINDOW, top, lx, ly, step, line_c, fill_c, muted_c).as_bytes())
                .text_color(p.text)
                .w_full()
                .h_full(),
        )
        // the badge over the current point: the speed right now, in the reference's box.
        // Near the edges it anchors to the point's other side so it stays inside the chart.
        .child(
            div()
                .absolute()
                .top(relative(fy))
                .when(fx < 0.25, |d| d.left(relative(fx)))
                .when((0.25..=0.75).contains(&fx), |d| d.left(relative(fx)).ml(px(-36.)))
                .when(fx > 0.75, |d| d.right(relative(1.0 - fx)))
                .when(fy < 0.28, |d| d.mt(px(4.)))
                .when(fy >= 0.28, |d| d.mt(px(-26.)))
                .w(px(72.))
                .flex()
                .justify_center()
                .rounded(theme::RADIUS_SM)
                .border_1()
                .border_color(if p.dark { gpui_kit::rgb(0x475569).into() } else { p.border })
                .bg(if p.dark { gpui_kit::rgb(0x1E293B) } else { gpui_kit::rgb(0xFFFFFF) })
                .child(div().text_xs().text_color(p.text).child(speed_text(cur))),
        );
    let chart = h_flex()
        // the y-label column lines up with the plot's top, not the middle of the row
        .items_start()
        .gap_2()
        .child(
            div()
                .w(px(64.))
                .h(px(96.))
                .flex()
                .flex_col()
                .items_end()
                .justify_between()
                .text_xs()
                .text_color(p.text_secondary)
                .children(y_labels.into_iter().map(|l| div().child(l))),
        )
        .child(v_flex().flex_1().min_w_0().gap_0().child(plot));
    v_flex().gap_1().px_3().pb_2().child(telemetry).child(chart).into_any_element()
}



/// "~45 sn", "~3 dk", "~1 sa 5 dk" (rounded; it is an estimate).
fn fmt_duration(secs: f32) -> String {
    fmt_duration_with(secs, (crate::t!("s"), crate::t!("min"), crate::t!("h")))
}

/// "Completed in 200 ms": a finished job says how long it ran (upstream rustyfiles), the time
/// inside the text for the same reason as the estimate below — each language puts its words where
/// they belong.
fn completed_in(ms: u64) -> String {
    let took = took_text_with(ms, (crate::t!("s"), crate::t!("min"), crate::t!("h")), rf_core::format::decimal_mark());
    t!("Completed in {t}", t = took)
}

/// How one card of a group ends given the whole operation's result. A source whose own work
/// settled cleanly (`ended` with `ok`) stays Done even when another source was cancelled or
/// failed; a source interrupted by a cancel ends with `ended` but not `ok`, so it is Cancelled,
/// not Done.
fn group_card_phase(result: &Result<bool, String>, ended: bool, ended_ok: bool) -> OpPhase {
    match result {
        Ok(true) => OpPhase::Done,
        Ok(false) if ended && ended_ok => OpPhase::Done,
        Ok(false) => OpPhase::Cancelled,
        Err(_) if ended && ended_ok => OpPhase::Done,
        Err(e) => OpPhase::Failed(e.clone()),
    }
}

/// "Cancelled by User after 5 s": a job the user stopped, with how long it ran before that.
fn cancelled_by_user_in(ms: u64) -> String {
    let took = took_text_with(ms, (crate::t!("s"), crate::t!("min"), crate::t!("h")), rf_core::format::decimal_mark());
    t!("Cancelled by User after {t}", t = took)
}

/// The exact time a finished job ran: milliseconds under a second, one decimal under ten seconds,
/// then whole seconds, minutes and hours. Unlike `fmt_duration` this is a measurement, not an
/// estimate, so there is no "~". Pure: the unit labels and the decimal separator are parameters.
fn took_text_with(ms: u64, (sec, min, hour): (&str, &str, &str), dec: char) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    if ms < 10_000 {
        let tenths = (ms + 50) / 100;
        return format!("{}{dec}{} {sec}", tenths / 10, tenths % 10);
    }
    let s = (ms + 500) / 1000;
    match s {
        0..=59 => format!("{s} {sec}"),
        60..=3599 if s % 60 == 0 => format!("{} {min}", s / 60),
        60..=3599 => format!("{} {min} {} {sec}", s / 60, s % 60),
        _ => {
            let m = (s + 30) / 60;
            if m % 60 == 0 { format!("{} {hour}", m / 60) } else { format!("{} {hour} {} {min}", m / 60, m % 60) }
        }
    }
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
    use super::{OpPhase, OpState, fmt_duration_with, took_text_with};
    use crate::speed_chart;
    use rf_linux::fileops::WorkUnit;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    #[test]
    fn a_finished_job_says_how_long_it_took() {
        // upstream rustyfiles
        let t = |ms| took_text_with(ms, ("s", "min", "h"), '.');
        assert_eq!(t(0), "0 ms");
        assert_eq!(t(200), "200 ms");
        assert_eq!(t(999), "999 ms");
        assert_eq!(t(1000), "1.0 s");
        assert_eq!(t(4249), "4.2 s");
        assert_eq!(t(9_960), "10.0 s");
        assert_eq!(t(10_000), "10 s");
        assert_eq!(t(42_400), "42 s");
        assert_eq!(t(60_000), "1 min");
        assert_eq!(t(185_000), "3 min 5 s");
        assert_eq!(t(3_600_000), "1 h");
        assert_eq!(t(3_720_000), "1 h 2 min");
        assert_eq!(took_text_with(4249, ("sn", "dk", "sa"), ','), "4,2 sn");
    }

    fn dummy_op() -> OpState {
        OpState {
            id: 1,
            title: String::new(),
            tip: None,
            total: 0,
            done: 0,
            current: None,
            phase: OpPhase::Running,
            cancel: Arc::new(AtomicBool::new(false)),
            cancelled_by_user: false,
            undo_id: None,
            paused: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
            ended_at: None,
            src: None,
            group: None,
            moving: false,
            ended: false,
            ended_ok: false,
            samples: Default::default(),
            unit: None,
            work_total: 0,
            last_work: 0.0,
            speed: 0.0,
            logo: None,
            expanded: false,
        }
    }

    #[test]
    fn the_samples_track_a_changing_speed() {
        let base = Instant::now();
        let mut op = dummy_op();
        op.push_work(base, 0.0, WorkUnit::Byte, 10_000);
        // 10 KB/s for the first tenth of a second, then 20 KB/s
        op.push_work(base + Duration::from_millis(100), 1_000.0, WorkUnit::Byte, 10_000);
        op.push_work(base + Duration::from_millis(200), 3_000.0, WorkUnit::Byte, 10_000);
        assert_eq!(op.unit, Some(WorkUnit::Byte));
        assert_eq!(op.work_total, 10_000);
        let speed = op.speed;
        assert!(speed > 10_000.0 && speed < 20_000.0, "the averaged speed sits between the two: {speed}");
        // and the curve it draws is not flat: the two rates land at different heights
        let samples: Vec<speed_chart::Sample> = op.samples.iter().copied().collect();
        let (_, _, pts) = speed_chart::graph_points(&samples, base + Duration::from_millis(200), speed);
        let curve = speed_chart::catmull_rom(&pts, 4);
        let heights: Vec<f64> = curve.iter().map(|&(_, v)| v).collect();
        assert!(heights.windows(2).any(|w| (w[0] - w[1]).abs() > 1.0), "the curve moves: {heights:?}");
        // a counter that goes backwards (the next archive's bytes) is not a sample
        op.push_work(base + Duration::from_millis(300), 50.0, WorkUnit::Byte, 10_000);
        assert_eq!(op.samples.len(), 3);
    }

    #[test]
    fn durations() {
        let u = ("sn", "dk", "sa");
        assert_eq!(fmt_duration_with(0.2, u), "~1 sn");
        assert_eq!(fmt_duration_with(45.0, u), "~45 sn");
        assert_eq!(fmt_duration_with(150.0, u), "~3 dk");
        assert_eq!(fmt_duration_with(3580.0, u), "~1 sa 0 dk");
        assert_eq!(fmt_duration_with(3900.0, u), "~1 sa 5 dk");
    }

    #[test]
    fn cancel_marks_active_cards_as_cancelled_by_the_user() {
        use super::{OpGroup, Ops};
        let mut first = dummy_op();
        first.id = 2;
        first.group = Some(1);
        let mut second = dummy_op();
        second.id = 3;
        second.phase = OpPhase::Done;
        second.group = Some(1);
        let cancel = first.cancel.clone();
        let mut ops = Ops {
            ops: vec![first, second],
            groups: vec![OpGroup { id: 1, title: String::new(), tip: None, children: vec![2, 3], moving: false, expanded: true, user_cancelled: false, undo_id: None, started: Instant::now() }],
            next: 4,
            open: false,
            unseen_failure: false,
            owner: None,
            in_window: false,
            auto_closed: None,
            scroll: gpui_kit::ScrollHandle::new(),
        };
        ops.cancel_op(2);
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(ops.ops[0].cancelled_by_user);
        assert!(ops.groups[0].user_cancelled);
        assert!(!ops.ops[1].cancelled_by_user, "an already finished card is not called cancelled by the user");
    }

    #[test]
    fn a_group_card_interrupted_by_cancel_is_cancelled_not_completed() {
        use super::{OpPhase, group_card_phase};
        let stopped: Result<bool, String> = Err(String::new());
        // fastcopy's source tick says ended=true, ok=false when a cancel stops its job
        assert!(matches!(group_card_phase(&Ok(false), true, false), OpPhase::Cancelled));
        // a source that had already settled cleanly stays Done
        assert!(matches!(group_card_phase(&Ok(false), true, true), OpPhase::Done));
        // a source that never started
        assert!(matches!(group_card_phase(&Ok(false), false, false), OpPhase::Cancelled));
        assert!(matches!(group_card_phase(&Ok(true), false, false), OpPhase::Done));
        assert!(matches!(group_card_phase(&stopped, false, false), OpPhase::Failed(_)));
    }

    /// A place inside an archive (dragged out of its folder view) is recognised; the archive
    /// file itself and plain files on the disk are not.
    #[test]
    fn the_items_inside_an_archive_are_recognized() {
        let base = std::env::temp_dir().join(format!("rf-sc-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("a.txt"), b"a").unwrap();
        let zip = base.join("arsiv.zip");
        rf_archive::compress(&[base.join("a.txt")], &zip, rf_archive::Format::Zip, 5, &mut |_| {}, &|| false).unwrap();
        // the archive file and the plain file stand on the disk
        assert!(!super::some_inside_archive(&[zip.clone(), base.join("a.txt")]));
        // a place inside the archive is not a file on the disk
        assert!(super::some_inside_archive(&[zip.join("a.txt")]));
        assert!(super::some_inside_archive(&[base.join("a.txt"), zip.join("a.txt")]));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The stepping-stone folders of an extraction out of an archive are removed once the
    /// copies have landed; anything outside the temp root is left alone.
    #[test]
    fn the_extraction_folders_are_removed_once_the_copies_landed() {
        let root = crate::archive_view::temp_root().unwrap();
        let dir = root.join(format!("arsiv-{:#x}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("alt")).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("alt").join("b.txt"), b"b").unwrap();
        let elsewhere = std::env::temp_dir().join(format!("rf-sc-elsewhere-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&elsewhere);
        std::fs::write(&elsewhere, b"x").unwrap();
        super::clean_out_temps(&[dir.join("a.txt"), dir.join("alt").join("b.txt"), elsewhere.clone()]);
        assert!(!dir.exists());
        assert!(elsewhere.exists());
        let _ = std::fs::remove_dir_all(&elsewhere);
    }
}

// ---------- the flyout ----------

/// Keeps the in-window flyout in step with `Ops::open` (call from an observer of the ops entity).
pub fn sync_popup(ops: &Entity<Ops>, cx: &mut App) {
    let (open, in_window) = {
        let o = ops.read(cx);
        (o.open, o.in_window)
    };
    if open != in_window {
        ops.update(cx, |o, cx| {
            o.in_window = open;
            cx.notify();
        });
    }
}
