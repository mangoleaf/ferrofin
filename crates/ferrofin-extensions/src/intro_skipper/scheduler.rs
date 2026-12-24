//! The analysis queue — port of the plugin's `AnalysisScheduler`
//! (intro-skipper `12.0` `e29a760`: PR 983 `98e8066`, with PR 1111's failed
//! manual scan).
//!
//! Every analysis pass runs through here, one at a time, on one worker task.
//! Three kinds of request feed it. Changed items (the library watcher) run
//! together once [`QUIET_PERIOD`] has passed since the most recent change; the
//! window slides with every change. A manual scan (`ScanSeason`) runs as its
//! own pass, ahead of any pending library pass: a repeat of a pending scan
//! joins it, and one asked for while its scan runs queues a follow-up. A
//! library pass (the scheduled tasks) starts once every pending manual scan
//! has run. A pass never cancels another; only a library request's own token
//! stops its pass. The worker is started by the request that finds none and
//! ends once nothing is pending, so an idle server holds no task.

use std::collections::{HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ferrofin_traits::tasks::TaskProgress;
use futures_util::FutureExt as _;
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;
use uuid::Uuid;

/// `AnalysisScheduler.QuietPeriod`: how long changed items wait after the
/// most recent change before their pass starts.
pub(super) const QUIET_PERIOD: Duration = Duration::from_secs(60);

/// What a pass runs, handed to the worker's runner.
#[derive(Debug, Clone)]
pub(super) enum Job {
    /// The changed episodes and movies (`PassKind.ChangedItems`).
    ChangedItems(HashSet<Uuid>),
    /// A manual scan of one season or movie key (`PassKind.ManualScan`).
    ManualScan(Uuid),
    /// Every enabled library (`PassKind.Library`), reporting to and stopped
    /// by the requesting task's progress, logged in its span.
    Library(TaskProgress, tracing::Span),
    /// The Clean Intro Skipper Cache task's run, which here waits its turn
    /// as a library pass does (upstream's takes no lock), stopped by its
    /// task's progress and logged in its span.
    Clean(TaskProgress, tracing::Span),
}

impl Job {
    /// `PassKind`'s name, as the pass logs it.
    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::ChangedItems(_) => "ChangedItems",
            Self::ManualScan(_) => "ManualScan",
            Self::Library(..) => "Library",
            Self::Clean(..) => "Clean",
        }
    }
}

/// How a pass ended (`PassOutcome`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    /// It ran to its end.
    Completed,
    /// Its request's token stopped it.
    Cancelled,
    /// It failed, for this reason.
    Failed(String),
    /// A changed-items pass whose Chromaprint check was inconclusive: its
    /// items wait for the next change (upstream retries them after a fresh
    /// quiet period; here only a restart probes Chromaprint again).
    Held,
}

/// `AnalysisSchedulerStatus`: what the queue holds and does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Status {
    /// A pass is in flight.
    pub pass_running: bool,
    /// Changed items waiting for their pass.
    pub changed_items: usize,
    /// Manual scans waiting for their pass.
    pub manual_scans: usize,
    /// A library pass is waiting.
    pub library_pending: bool,
}

impl Status {
    /// `IsRunning`, the dashboard's definition: a pass in flight, or a manual
    /// scan or library pass pending. Changed items waiting out their quiet
    /// period do not count, so a library change never locks the scan button.
    pub(super) fn is_running(self) -> bool {
        self.pass_running || self.manual_scans > 0 || self.library_pending
    }
}

/// The next thing the worker does.
#[derive(Debug)]
pub(super) enum Next {
    /// Run this pass, then call [`Scheduler::finish`].
    Run(Job),
    /// Nothing is due before this instant (or a wake).
    Wait(Instant),
    /// Nothing is pending: the worker ends.
    Idle,
}

/// A scheduled task's library request (`LibraryRequest`).
#[derive(Debug)]
struct LibraryRequest {
    id: u64,
    progress: TaskProgress,
    span: tracing::Span,
    /// A Clean Intro Skipper Cache run.
    clean: bool,
    done: oneshot::Sender<Outcome>,
}

/// The pass in flight: what its settling needs.
#[derive(Debug, Default)]
struct Running {
    /// A manual scan's key.
    scan: Option<Uuid>,
    /// A library pass's request.
    library: Option<LibraryRequest>,
    /// A changed-items pass's items.
    changed: Option<HashSet<Uuid>>,
}

#[derive(Debug, Default)]
struct State {
    changed: HashSet<Uuid>,
    last_change: Option<Instant>,
    /// Changed items an inconclusive Chromaprint check put back
    /// ([`Outcome::Held`]): they join the next change's pass.
    held: HashSet<Uuid>,
    /// The pending manual scans' keys, in request order.
    manual: Vec<Uuid>,
    library: VecDeque<LibraryRequest>,
    running: Option<Running>,
    /// Keys whose most recent completed manual scan failed. Set or cleared
    /// when a scan completes, never when one is queued, so a follow-up
    /// reports its own result.
    failed_scans: HashSet<Uuid>,
    /// A worker task is alive.
    worker: bool,
    next_id: u64,
}

/// The analysis queue's state, shared by every handle on the extension.
#[derive(Debug)]
pub(super) struct Scheduler {
    state: Mutex<State>,
    /// Wakes a worker waiting out the quiet period when other work arrives.
    wake: Notify,
    /// [`QUIET_PERIOD`]; shorter in tests.
    quiet: Duration,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::with_quiet_period(QUIET_PERIOD)
    }
}

impl Scheduler {
    /// A queue whose changed items wait `quiet` after the most recent change.
    pub(super) fn with_quiet_period(quiet: Duration) -> Self {
        Self {
            state: Mutex::default(),
            wake: Notify::new(),
            quiet,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the caller must start the worker: none is alive. A live one
    /// is woken, in case it waits out the quiet period.
    fn claim_worker(&self, state: &mut State) -> bool {
        if state.worker {
            self.wake.notify_one();
            false
        } else {
            state.worker = true;
            true
        }
    }

    /// `Status`.
    pub(super) fn status(&self) -> Status {
        let state = self.lock();
        Status {
            pass_running: state.running.is_some(),
            changed_items: state.changed.len() + state.held.len(),
            manual_scans: state.manual.len(),
            library_pending: !state.library.is_empty(),
        }
    }

    /// `ScanStatus(key)`: whether the key's manual scan is pending or
    /// running, and whether its most recent completed one failed.
    pub(super) fn scan_status(&self, key: Uuid) -> (bool, bool) {
        let state = self.lock();
        let queued = state
            .running
            .as_ref()
            .is_some_and(|running| running.scan == Some(key))
            || state.manual.contains(&key);
        (queued, state.failed_scans.contains(&key))
    }

    /// `ItemChangedAsync`: queues changed episodes and movies, restarting the
    /// quiet period. Whether the caller must start the worker.
    pub(super) fn items_changed(&self, ids: impl IntoIterator<Item = Uuid>) -> bool {
        let mut state = self.lock();
        let held = std::mem::take(&mut state.held);
        state.changed.extend(ids.into_iter().chain(held));
        state.last_change = Some(Instant::now());
        self.claim_worker(&mut state)
    }

    /// `ScanAsync`: queues a manual scan of `key`, joining a pending one.
    /// Whether the caller must start the worker.
    pub(super) fn scan(&self, key: Uuid) -> bool {
        let mut state = self.lock();
        if !state.manual.contains(&key) {
            state.manual.push(key);
        }
        self.claim_worker(&mut state)
    }

    /// `RunLibraryAsync`'s request: a library pass (a cache clean with
    /// `clean`) reporting to `progress`, logged in `span`. Its id (for
    /// [`Self::withdraw`]), the handle its pass settles, and whether the
    /// caller must start the worker. Library requests run one after another:
    /// three scheduled tasks request them here.
    pub(super) fn library(
        &self,
        progress: &TaskProgress,
        span: tracing::Span,
        clean: bool,
    ) -> (u64, oneshot::Receiver<Outcome>, bool) {
        let mut state = self.lock();
        let (done, settled) = oneshot::channel();
        state.next_id += 1;
        let id = state.next_id;
        state.library.push_back(LibraryRequest {
            id,
            progress: progress.clone(),
            span,
            clean,
            done,
        });
        (id, settled, self.claim_worker(&mut state))
    }

    /// `Withdraw`: a library request still pending is removed (`true`); the
    /// pass of one running is stopped through its token, and settles its
    /// handle once it has stopped.
    pub(super) fn withdraw(&self, id: u64) -> bool {
        let mut state = self.lock();
        if let Some(index) = state.library.iter().position(|request| request.id == id) {
            state.library.remove(index);
            return true;
        }
        if let Some(Running {
            library: Some(request),
            ..
        }) = &state.running
            && request.id == id
        {
            request.progress.cancel_token().cancel();
        }
        false
    }

    /// `TakeNext`: manual scans first, then library passes, then the changed
    /// items once their quiet period has passed. The pass becomes the running
    /// one under the lock that dequeued it, so the status never shows its
    /// request as neither pending nor running. With nothing pending the
    /// worker is released ([`Next::Idle`]) under the same lock.
    pub(super) fn next(&self) -> Next {
        let mut state = self.lock();
        let (job, running) = if state.manual.is_empty() {
            if let Some(request) = state.library.pop_front() {
                let span = request.span.clone();
                let progress = request.progress.clone();
                let job = if request.clean {
                    Job::Clean(progress, span)
                } else {
                    Job::Library(progress, span)
                };
                (
                    job,
                    Running {
                        library: Some(request),
                        ..Running::default()
                    },
                )
            } else if state.changed.is_empty() {
                state.worker = false;
                return Next::Idle;
            } else {
                let due = state.last_change.unwrap_or_else(Instant::now) + self.quiet;
                if Instant::now() < due {
                    return Next::Wait(due);
                }
                let items = std::mem::take(&mut state.changed);
                (
                    Job::ChangedItems(items.clone()),
                    Running {
                        changed: Some(items),
                        ..Running::default()
                    },
                )
            }
        } else {
            let key = state.manual.remove(0);
            (
                Job::ManualScan(key),
                Running {
                    scan: Some(key),
                    ..Running::default()
                },
            )
        };
        state.running = Some(running);
        Next::Run(job)
    }

    /// Settles the running pass. The pass is over before its handle settles,
    /// so whoever awaits it sees the queue idle, and a manual scan's result is
    /// recorded first: set on failure, cleared on success, left as it was by
    /// a cancelled pass.
    pub(super) fn finish(&self, outcome: &Outcome) {
        let mut state = self.lock();
        let Some(running) = state.running.take() else {
            return;
        };
        if let Some(key) = running.scan {
            match outcome {
                Outcome::Failed(_) => {
                    state.failed_scans.insert(key);
                }
                Outcome::Completed => {
                    state.failed_scans.remove(&key);
                }
                Outcome::Cancelled | Outcome::Held => {}
            }
        }
        if let (Outcome::Held, Some(items)) = (outcome, running.changed) {
            state.held.extend(items);
        }
        drop(state);
        if let Some(request) = running.library {
            // The requester may have stopped waiting.
            let _ = request.done.send(outcome.clone());
        }
    }

    /// The worker: runs each pass `run` makes of the next job, until nothing
    /// is pending. A pass that panics fails, as upstream's worker catches a
    /// pass's exception, so the queue goes on and its requester is settled.
    pub(super) async fn work<F, Fut>(&self, run: F)
    where
        F: Fn(Job) -> Fut,
        Fut: std::future::Future<Output = Outcome>,
    {
        loop {
            match self.next() {
                Next::Run(job) => {
                    let kind = job.kind();
                    let outcome = std::panic::AssertUnwindSafe(run(job))
                        .catch_unwind()
                        .await
                        .unwrap_or_else(|_| {
                            tracing::error!(kind, "intro skipper: analysis pass panicked");
                            Outcome::Failed("the analysis pass panicked".to_owned())
                        });
                    self.finish(&outcome);
                }
                Next::Wait(due) => {
                    tokio::select! {
                        () = tokio::time::sleep_until(due) => {}
                        () = self.wake.notified() => {}
                    }
                }
                Next::Idle => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const KEY: Uuid = Uuid::from_u128(0x5ea5);
    const OTHER: Uuid = Uuid::from_u128(0x5eb5);
    const ITEM: Uuid = Uuid::from_u128(0xe1);

    /// A runner that records each job and waits for the test to release it,
    /// answering the outcome the test sends (`gated ffmpeg stub`).
    #[derive(Clone, Default)]
    struct Gate {
        ran: Arc<Mutex<Vec<String>>>,
        release: Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::Receiver<Outcome>>>>,
    }

    impl Gate {
        fn new() -> (Self, tokio::sync::mpsc::Sender<Outcome>) {
            let (send, receive) = tokio::sync::mpsc::channel(16);
            let gate = Self {
                ran: Arc::default(),
                release: Arc::new(tokio::sync::Mutex::new(Some(receive))),
            };
            (gate, send)
        }

        async fn run(&self, job: Job) -> Outcome {
            let name = match &job {
                Job::ChangedItems(items) => {
                    let mut items: Vec<_> = items.iter().map(Uuid::as_u128).collect();
                    items.sort_unstable();
                    format!("changed {items:x?}")
                }
                Job::ManualScan(key) => format!("scan {:x}", key.as_u128()),
                Job::Library(..) => "library".to_owned(),
                Job::Clean(..) => "clean".to_owned(),
            };
            self.ran.lock().expect("ran").push(name);
            let mut release = self.release.lock().await;
            match release.as_mut().expect("gate").recv().await {
                Some(outcome) => outcome,
                None => Outcome::Completed,
            }
        }

        fn ran(&self) -> Vec<String> {
            self.ran.lock().expect("ran").clone()
        }
    }

    fn start(scheduler: &Arc<Scheduler>, gate: &Gate) -> tokio::task::JoinHandle<()> {
        let (scheduler, gate) = (Arc::clone(scheduler), gate.clone());
        tokio::spawn(async move {
            scheduler
                .work(|job| {
                    let gate = gate.clone();
                    async move { gate.run(job).await }
                })
                .await;
        })
    }

    /// Waits (up to 10 s) until the gate has started `count` jobs.
    async fn ran(gate: &Gate, count: usize) -> Vec<String> {
        for _ in 0..1000 {
            let ran = gate.ran();
            if ran.len() >= count {
                return ran;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{count} jobs never started: {:?}", gate.ran());
    }

    /// A manual scan runs ahead of a pending library pass; a repeat of the
    /// pending scan joins it; one asked for while the scan runs queues a
    /// follow-up. The status counts what waits, and `IsRunning` holds while
    /// any of it does.
    #[tokio::test]
    async fn manual_scans_go_first_join_while_pending_and_follow_up_while_running() {
        let scheduler = Arc::new(Scheduler::with_quiet_period(Duration::from_secs(3600)));
        let (gate, release) = Gate::new();
        let progress = TaskProgress::default();
        let (_, library, spawn) = scheduler.library(&progress, tracing::Span::none(), false);
        assert!(spawn, "the first request starts the worker");
        assert!(!scheduler.scan(KEY), "the worker is claimed");
        assert!(!scheduler.scan(KEY));
        assert_eq!(
            scheduler.status(),
            Status {
                pass_running: false,
                changed_items: 0,
                manual_scans: 1,
                library_pending: true,
            }
        );
        let worker = start(&scheduler, &gate);
        assert_eq!(ran(&gate, 1).await, ["scan 5ea5"]);
        assert_eq!(scheduler.scan_status(KEY), (true, false), "running");
        assert!(scheduler.status().is_running());
        // Requested while its scan runs: a follow-up.
        assert!(!scheduler.scan(KEY));
        release.send(Outcome::Completed).await.expect("release");
        assert_eq!(ran(&gate, 2).await, ["scan 5ea5", "scan 5ea5"]);
        release.send(Outcome::Completed).await.expect("release");
        assert_eq!(ran(&gate, 3).await, ["scan 5ea5", "scan 5ea5", "library"]);
        release.send(Outcome::Completed).await.expect("release");
        assert_eq!(library.await.expect("settled"), Outcome::Completed);
        worker.await.expect("worker");
        assert_eq!(scheduler.status(), Status::default());
        assert!(!scheduler.status().is_running());
        assert_eq!(scheduler.scan_status(KEY), (false, false));
    }

    /// PR 1111: a failed manual scan is reported until the key's next scan
    /// completes; a cancelled one leaves the last result.
    #[tokio::test]
    async fn a_failed_scan_is_reported_until_one_completes() {
        let scheduler = Arc::new(Scheduler::default());
        let (gate, release) = Gate::new();
        scheduler.scan(KEY);
        let worker = start(&scheduler, &gate);
        release
            .send(Outcome::Failed("a season failed".to_owned()))
            .await
            .expect("release");
        worker.await.expect("worker");
        assert_eq!(scheduler.scan_status(KEY), (false, true));
        assert_eq!(scheduler.scan_status(OTHER), (false, false));

        // Queued again: still the failure until this scan has run.
        assert!(scheduler.scan(KEY));
        assert_eq!(scheduler.scan_status(KEY), (true, true));
        let worker = start(&scheduler, &gate);
        release.send(Outcome::Cancelled).await.expect("release");
        worker.await.expect("worker");
        assert_eq!(scheduler.scan_status(KEY), (false, true), "kept");

        scheduler.scan(KEY);
        let worker = start(&scheduler, &gate);
        release.send(Outcome::Completed).await.expect("release");
        worker.await.expect("worker");
        assert_eq!(scheduler.scan_status(KEY), (false, false));
    }

    /// Changed items run together once the quiet period has passed since the
    /// most recent change (never sooner), and do not count as running
    /// meanwhile.
    #[tokio::test]
    async fn changed_items_wait_out_a_sliding_quiet_period() {
        let quiet = Duration::from_millis(500);
        let scheduler = Arc::new(Scheduler::with_quiet_period(quiet));
        let (gate, release) = Gate::new();
        assert!(scheduler.items_changed([ITEM]));
        let worker = start(&scheduler, &gate);
        tokio::time::sleep(quiet / 2).await;
        assert!(!scheduler.items_changed([OTHER]), "slides the window");
        let last_change = std::time::Instant::now();
        assert_eq!(scheduler.status().changed_items, 2);
        assert!(!scheduler.status().is_running());
        assert_eq!(ran(&gate, 1).await, ["changed [e1, 5eb5]"]);
        assert!(
            last_change.elapsed() >= quiet,
            "measured from the last change"
        );
        release.send(Outcome::Completed).await.expect("release");
        worker.await.expect("worker");
        assert_eq!(scheduler.status(), Status::default());
    }

    /// A manual scan wakes a worker waiting out the quiet period and runs at
    /// once, ahead of the changed items.
    #[tokio::test]
    async fn a_scan_does_not_wait_out_the_quiet_period() {
        let scheduler = Arc::new(Scheduler::with_quiet_period(Duration::from_secs(3600)));
        let (gate, release) = Gate::new();
        scheduler.items_changed([ITEM]);
        let worker = start(&scheduler, &gate);
        assert!(!scheduler.scan(KEY));
        assert_eq!(ran(&gate, 1).await, ["scan 5ea5"]);
        release.send(Outcome::Completed).await.expect("release");
        while scheduler.status().pass_running {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(gate.ran(), ["scan 5ea5"], "the changed items still wait");
        assert_eq!(scheduler.status().changed_items, 1);
        worker.abort();
    }

    /// A held changed-items pass keeps its items for the next change's pass.
    #[tokio::test]
    async fn held_items_join_the_next_change() {
        let scheduler = Arc::new(Scheduler::with_quiet_period(Duration::ZERO));
        let (gate, release) = Gate::new();
        scheduler.items_changed([ITEM]);
        let worker = start(&scheduler, &gate);
        release.send(Outcome::Held).await.expect("release");
        worker.await.expect("worker");
        assert_eq!(scheduler.status().changed_items, 1, "held");
        assert!(scheduler.items_changed([OTHER]));
        let worker = start(&scheduler, &gate);
        release.send(Outcome::Completed).await.expect("release");
        worker.await.expect("worker");
        assert_eq!(gate.ran(), ["changed [e1]", "changed [e1, 5eb5]"]);
        assert_eq!(scheduler.status(), Status::default());
    }

    /// A pending library request is withdrawn; a running one's pass is
    /// stopped through its token and settles its handle.
    #[tokio::test]
    async fn a_library_request_is_withdrawn_or_its_pass_stopped() {
        let scheduler = Arc::new(Scheduler::default());
        let (gate, release) = Gate::new();
        let (first_progress, second_progress) = (TaskProgress::default(), TaskProgress::default());
        let (first, done, _) = scheduler.library(&first_progress, tracing::Span::none(), false);
        let (second, _, _) = scheduler.library(&second_progress, tracing::Span::none(), false);
        assert!(scheduler.withdraw(second), "pending: withdrawn");
        let worker = start(&scheduler, &gate);
        assert_eq!(ran(&gate, 1).await, ["library"]);
        assert!(!scheduler.withdraw(first), "running: stopped");
        assert!(first_progress.cancel_token().is_cancelled());
        release.send(Outcome::Cancelled).await.expect("release");
        assert_eq!(done.await.expect("settled"), Outcome::Cancelled);
        worker.await.expect("worker");
        assert_eq!(gate.ran(), ["library"], "the withdrawn one never ran");
    }

    /// A pass that panics fails, as upstream's worker catches a pass's
    /// exception: the scan is recorded failed, and the queue goes on to the
    /// library pass, whose requester is settled.
    #[tokio::test]
    async fn a_panicking_pass_fails_and_the_queue_goes_on() {
        let scheduler = Scheduler::default();
        let progress = TaskProgress::default();
        let (_, done, _) = scheduler.library(&progress, tracing::Span::none(), false);
        scheduler.scan(KEY);
        let kinds = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&kinds);
        scheduler
            .work(move |job| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().expect("kinds").push(job.kind());
                    if matches!(job, Job::ManualScan(_)) {
                        panic!("a pass panics");
                    }
                    Outcome::Completed
                }
            })
            .await;
        assert_eq!(*kinds.lock().expect("kinds"), ["ManualScan", "Library"]);
        assert_eq!(scheduler.scan_status(KEY), (false, true));
        assert_eq!(done.await.expect("settled"), Outcome::Completed);
        assert_eq!(scheduler.status(), Status::default());
    }
}
