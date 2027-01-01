//! The per-plugin runtime actor: one dedicated OS thread that owns the
//! plugin's [`Store`] and instance for the life of the server.
//!
//! wasmtime stores are single-threaded by design, and guest calls can burn
//! CPU for up to the configured deadline — both reasons they must never run
//! on the tokio workers. Each loaded plugin therefore gets one long-lived
//! thread (cost is per-plugin, not per-call) fed by a bounded command queue:
//!
//! - scheduled-task runs and metadata lookups `send().await` on the queue
//!   and await a typed reply;
//! - events are fire-and-forget `try_send`s — when a slow guest's queue is
//!   full the event is dropped (with a debug log), never the server's time;
//! - web requests (`/Plugins/{id}/web/*`, reachable without authentication)
//!   never wait either: they `try_send`, and together they may hold at most
//!   [`web_request_slots`] of the queue (half), queued or running. Beyond
//!   that, or when the queue is full, a request is turned away at once with
//!   [`RequestError::Busy`], so a flood of them cannot fill the queue that
//!   scans, tasks and events share. Requests without a sign-in may hold at
//!   most [`anonymous_request_slots`] of those, so some always stay free for
//!   signed-in ones.
//!
//! The async `send().await` suspends (rather than parking a tokio worker)
//! when the queue is full, which is the right trade — but it is an
//! *unbounded* wait. A plugin that is slow without ever failing can keep its
//! queue full and stall a `run-task` call or a scan's per-item
//! `metadata-lookup` until it drains. That is bounded in practice by the
//! per-call deadline (each queued call still trips it, driving the
//! breaker; [`InstanceSpec::arm_deadline`] holds wasm code, WASI clock
//! waits and the bounded host waits to it), but a genuinely
//! slow-not-failing metadata plugin can drag a scan. If that ever bites,
//! give lookups a `try_send` + "plugin busy — skip this item" fast path
//! rather than making them wait.
//!
//! **Containment:** a trap, deadline overrun, or memory-cap hit fails only
//! the one call; the actor rebuilds a fresh instance for the next call. After
//! [`BREAKER_LIMIT`] consecutive failures the plugin is declared dead for the
//! rest of the process (commands are refused, events discarded) — the same
//! circuit-breaker shape as the HLS transcode restart breaker.
//!
//! **The watchdog:** a host function that blocks past the deadline (one with
//! no bound of its own, such as a database write) parks the thread where the
//! deadline cannot reach it. So every caller waits under a [`CallWatch`]: once
//! the call the thread is running outlives its deadline by the grace
//! (`FERROFIN_WASM_CALL_GRACE_SECS`), the call is lost, the plugin is
//! declared dead and its thread and store are abandoned until restart. The
//! watch times a call from when it starts running, never from when it was
//! queued.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Receiver, Sender};

use tracing::warn;
use wasmtime::{Engine, Store, StoreLimitsBuilder, UpdateDeadline};

use crate::access::Caller;
use crate::bindings::{HostState, types};
use crate::contract::{Guest, GuestPre};

/// Consecutive guest-call failures after which a plugin is declared dead
/// until restart. Mirrors the HLS transcode breaker's `RESTART_FAILURE_LIMIT`
/// (3): one flake retries, a pattern trips.
pub const BREAKER_LIMIT: u32 = 3;

/// wasmtime's `memory_size` limit applies to EACH linear memory, and the
/// store default allows 10,000 of them — which would make the documented
/// per-plugin ceiling meaningless. Rust wasip2 components link to exactly
/// one linear memory, so one is what a plugin gets (a multi-memory
/// component fails instantiation with a clear error; raise deliberately if
/// such plugins ever appear).
pub const MEMORIES_PER_PLUGIN: usize = 1;

/// Function-reference tables a component may create. Components carry a few
/// (call-indirect table + adapter shims); 8 is generous headroom.
pub const TABLES_PER_PLUGIN: usize = 8;

/// Total table elements per table (~8 bytes of host memory each, so the cap
/// bounds table growth at a few MiB — the same runaway class as memory).
pub const TABLE_ELEMENTS_PER_PLUGIN: usize = 500_000;

/// Core-module instances per plugin store. A wasip2 component instantiates
/// a handful (main module + WASI adapters); 64 is generous headroom.
pub const INSTANCES_PER_PLUGIN: usize = 64;

/// How often the epoch ticker advances the engine epoch, which is when a
/// running guest's deadline is looked at: a call that overruns is interrupted
/// up to one tick early.
pub const EPOCH_TICK: Duration = Duration::from_millis(100);

/// How many of a plugin's `queue_capacity` command slots its web requests
/// may hold at once, queued or running: half, and at least one (owner
/// decision 2026-10-20). The anonymous web route can then never fill the
/// queue that scans, tasks and events share.
#[must_use]
pub fn web_request_slots(queue_capacity: usize) -> usize {
    (queue_capacity / 2).max(1)
}

/// How many of the [`web_request_slots`] requests without a sign-in may hold
/// at once: half, and at least one (owner decision 2026-12-30). The rest stay
/// free for signed-in users. A queue with room for one web request has none
/// to keep free.
#[must_use]
pub fn anonymous_request_slots(queue_capacity: usize) -> usize {
    (web_request_slots(queue_capacity) / 2).max(1)
}

/// What a queued or running web request holds: one of the plugin's
/// [`web_request_slots`] and, without a sign-in, one of its
/// [`anonymous_request_slots`]. Dropping it frees both.
pub struct WebSlot {
    _web: tokio::sync::OwnedSemaphorePermit,
    _anonymous: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// The deadline of the guest call a plugin's thread is running, shared with
/// everyone waiting on that thread: the caller-side watchdog.
///
/// [`InstanceSpec::arm_deadline`] sets it as each guest call (or
/// instantiation) starts; the runtime thread clears it between calls. A
/// waiter declares the call lost once it outlives that deadline by the grace:
/// a running guest is interrupted about at its deadline and every bounded host
/// wait is held to it, so only a wait that ignores it is ever declared lost.
#[derive(Debug)]
pub struct CallWatch {
    deadline: std::sync::Mutex<Option<Instant>>,
    budget: Duration,
    grace: Duration,
}

impl CallWatch {
    /// A watch for calls of `budget` (the per-call timeout) that are lost
    /// `grace` past their deadline.
    #[must_use]
    pub fn new(budget: Duration, grace: Duration) -> Self {
        Self {
            deadline: std::sync::Mutex::new(None),
            budget,
            grace,
        }
    }

    /// The grace a call gets past its deadline.
    #[must_use]
    pub fn grace(&self) -> Duration {
        self.grace
    }

    fn set(&self, deadline: Option<Instant>) {
        *self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = deadline;
    }

    /// When the running call counts as lost; `None` between calls.
    fn lost_at(&self) -> Option<Instant> {
        let deadline = *self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        deadline.and_then(|deadline| deadline.checked_add(self.grace))
    }

    /// When a waiter looks again: when the running call would be lost, or,
    /// between calls, one whole budget and grace from now (a call that starts
    /// meanwhile cannot be lost any sooner).
    fn next_check(&self) -> Instant {
        self.lost_at()
            .unwrap_or_else(|| Instant::now() + self.budget + self.grace)
    }

    /// Whether the running call has outlived its deadline by the grace.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.lost_at().is_some_and(|at| Instant::now() >= at)
    }
}

/// Why [`run_watched`] has no result.
#[derive(Debug)]
pub(crate) enum Unwatched {
    /// The guest call outlived its deadline by the grace; the thread was
    /// abandoned.
    Lost,
    /// The work panicked (the panic hook logged it).
    Panicked,
    /// The OS refused a thread.
    NoThread(std::io::Error),
}

/// Runs `work` (loading or validating one plugin) on a thread of its own and
/// waits while the guest calls it makes, stamped on `watch`, keep within
/// their deadline plus the grace. A lost call abandons the thread with
/// whatever store it holds, so the caller never waits on it again. The time
/// before the first guest call (compiling the component) is not watched.
///
/// # Errors
/// [`Unwatched`]: the call was lost, the work panicked, or no thread could
/// be spawned.
pub(crate) fn run_watched<T: Send + 'static>(
    watch: &CallWatch,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Unwatched> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("wasm-plugin-load".to_owned())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(Unwatched::NoThread)?;
    loop {
        let wait = watch.next_check().saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(out) => return Ok(out),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Unwatched::Panicked);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if watch.is_lost() => {
                return Err(Unwatched::Lost);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Why [`RuntimeHandle::handle_request`] produced no guest response.
#[derive(Debug)]
pub enum RequestError {
    /// The plugin cannot take another web request now: web requests already
    /// hold their [`web_request_slots`], those without a sign-in (for one of
    /// them) their [`anonymous_request_slots`], or the queue is full. Not a plugin
    /// failure; the caller may retry later.
    Busy(String),
    /// The guest or host failed the call, the breaker is open, or the
    /// runtime thread is gone.
    Failed(String),
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

/// The guest analysis result plus a host-only live-policy observation.
#[derive(Debug)]
pub struct ScanMediaOutcome {
    /// Guest success or its orderly/host error.
    pub result: Result<(), String>,
    /// A live library/plugin gate suppressed at least one output write during the call.
    pub policy_skipped: bool,
}

/// How the runtime calls one of a plugin's optional exports: with a question,
/// for the guest's answer or its error text. A trap is the outer error.
type Export<Q, A> = fn(&Guest, &mut Store<HostState>, Q) -> wasmtime::Result<Result<A, String>>;

/// A question for one of a plugin's optional exports, and who awaits the answer.
struct Question<Q, A> {
    asked: Q,
    export: Export<Q, A>,
    reply: tokio::sync::oneshot::Sender<Result<A, String>>,
}

/// A [`Question`] of any type, as the queue holds it.
pub trait Ask: Send {
    /// Calls the guest and answers. Returns whether the call trapped.
    fn run(self: Box<Self>, guest: &Guest, store: &mut Store<HostState>) -> bool;
    /// Answers without calling the guest.
    fn refuse(self: Box<Self>, why: String);
    /// Whether nobody awaits the answer any more.
    fn is_abandoned(&self) -> bool;
}

impl<Q: Send, A: Send> Ask for Question<Q, A> {
    fn run(self: Box<Self>, guest: &Guest, store: &mut Store<HostState>) -> bool {
        let called = (self.export)(guest, store, self.asked);
        let trapped = called.is_err();
        let answer = called.unwrap_or_else(|trap| Err(format!("plugin call failed: {trap:#}")));
        let _ = self.reply.send(answer);
        trapped
    }

    fn refuse(self: Box<Self>, why: String) {
        let _ = self.reply.send(Err(why));
    }

    fn is_abandoned(&self) -> bool {
        self.reply.is_closed()
    }
}

/// A command sent to a plugin's runtime thread.
pub enum Command {
    /// Run one step of the guest task with the given id and reply with where
    /// it stands.
    RunTask {
        /// The plugin-local task id (the WIT `task-descriptor.id`).
        task_id: String,
        /// The cursor of the step before, `None` for the first.
        cursor: Option<String>,
        /// Fresh configuration JSON to snapshot before the call.
        config: String,
        /// Receives the step's outcome or the guest/host error text.
        reply: tokio::sync::oneshot::Sender<Result<types::TaskStep, String>>,
    },
    /// Deliver a domain event (fire-and-forget).
    OnEvent {
        /// The stable event type name (`LibraryChanged`, …).
        name: String,
        /// The event's JSON payload.
        json: String,
        /// Fresh configuration JSON to snapshot before the call, shared with
        /// the event fan-out's cache rather than copied per event.
        config: Arc<str>,
    },
    /// Route one HTTP request from the plugin's URL space to the guest.
    HandleRequest {
        /// The request, already identity-resolved by the host.
        request: crate::bindings::types::PluginRequest,
        /// Fresh configuration JSON to snapshot before the call.
        config: String,
        /// Receives the guest's response (or the host/trap error text).
        reply: tokio::sync::oneshot::Sender<Result<crate::bindings::types::PluginResponse, String>>,
        /// Its share of the plugin's queue, freed once the guest is done with
        /// this request.
        slot: WebSlot,
    },
    /// Offer the guest one library item for media analysis.
    ScanMedia {
        /// The item, as the shared summary projection.
        item: crate::bindings::types::ItemSummary,
        /// Fresh configuration JSON to snapshot before the call.
        config: String,
        /// Receives the guest's outcome (or the host/trap error text).
        reply: tokio::sync::oneshot::Sender<Result<ScanMediaOutcome, String>>,
    },
    /// Ask the guest for remote-artwork candidates for one item.
    RemoteImages {
        /// The item, and what helps find its artwork.
        request: crate::bindings::types::MetadataRequest,
        /// Fresh configuration JSON to snapshot before the call.
        config: String,
        /// Receives the guest's candidates (or the host/trap error text).
        reply: tokio::sync::oneshot::Sender<
            Result<Vec<crate::bindings::types::ImageCandidate>, String>,
        >,
    },
    /// Ask the guest for metadata on one item (the scan's dynamic pass).
    MetadataLookup {
        /// The item as scanned so far, and what helps find it.
        request: crate::bindings::types::MetadataRequest,
        /// Fresh configuration JSON to snapshot before the call.
        config: String,
        /// Receives the guest's offer (or its error text).
        reply: tokio::sync::oneshot::Sender<
            Result<Option<crate::bindings::types::MetadataResult>, String>,
        >,
    },
    /// Ask the guest what it finds for an administrator's Identify search.
    RemoteSearch {
        /// What is searched for.
        request: crate::bindings::types::SearchRequest,
        /// Fresh configuration JSON to snapshot before the call.
        config: String,
        /// Receives the guest's results (or its error text).
        reply:
            tokio::sync::oneshot::Sender<Result<Vec<crate::bindings::types::SearchResult>, String>>,
    },
    /// Ask the guest as a source of subtitles, lyrics or similar titles.
    Ask {
        /// The question, with where its answer goes.
        question: Box<dyn Ask>,
        /// Fresh configuration JSON to snapshot before the call.
        config: String,
    },
}

impl Command {
    /// Who this command's guest call acts for.
    fn caller(&self) -> Caller {
        match self {
            Self::HandleRequest { request, .. } => Caller::of(request),
            // Any user may be the one searching, so what the guest answers must
            // not come from what only some of them may see.
            Self::Ask { .. } => Caller::Nobody,
            Self::RunTask { .. }
            | Self::RemoteImages { .. }
            | Self::ScanMedia { .. }
            | Self::MetadataLookup { .. }
            | Self::RemoteSearch { .. }
            | Self::OnEvent { .. } => Caller::Background,
        }
    }

    /// Whether this is a scheduled task's call whose run was stopped, or a
    /// search or an image listing given up on, while it was queued: nobody
    /// awaits the answer, so the guest is not called.
    fn is_abandoned(&self) -> bool {
        match self {
            Self::RunTask { reply, .. } => reply.is_closed(),
            Self::ScanMedia { reply, .. } => reply.is_closed(),
            Self::RemoteSearch { reply, .. } => reply.is_closed(),
            Self::RemoteImages { reply, .. } => reply.is_closed(),
            Self::Ask { question, .. } => question.is_abandoned(),
            _ => false,
        }
    }
}

/// Everything needed to (re)build a plugin's store + instance from scratch.
pub struct InstanceSpec {
    /// The shared engine (cheap to clone; one per host).
    pub engine: Engine,
    /// The plugin's compiled component, checked against its contract.
    pub guest: GuestPre,
    /// Display name for log tagging.
    pub plugin_name: String,
    /// Stable id (canonical UUID string) for log tagging.
    pub plugin_id: String,
    /// Linear-memory ceiling in bytes.
    pub memory_limit_bytes: usize,
    /// The time budget of one guest call, in seconds.
    pub timeout_secs: u32,
    /// Where each guest call's deadline is published for the watchdog.
    pub watch: Arc<CallWatch>,
    /// The blocking HTTP clients behind `http-fetch`, which hold the private
    /// destinations listed for this plugin.
    pub http: Arc<crate::capabilities::GuestHttp>,
    /// Whether this plugin may reach every private/loopback HTTP destination.
    pub private_http_allowed: bool,
    /// The manager handles behind the E2 capabilities (installed post-load).
    pub collaborators: Arc<std::sync::OnceLock<crate::capabilities::Collaborators>>,
    /// Where the plugin's key/value state persists (`None` until the id is
    /// known / in validation stores).
    pub state_path: Option<std::path::PathBuf>,
    /// The plugin's declared public-egress allowlist.
    pub egress: Arc<crate::capabilities::EgressPolicy>,
    /// The plugin's access groups (empty until they are read).
    pub groups: crate::access::Groups,
    /// What the plugin did lately that is limited.
    pub rates: Arc<crate::rates::Rates>,
    /// The operator-configured total state cap, in bytes.
    pub state_total_cap: usize,
    /// The operator-configured lyric/subtitle write cap, in bytes.
    pub write_content_cap: usize,
    /// The operator-configured extracted-subtitle-track cap, in bytes.
    pub subtitle_extract_cap: usize,
}

impl InstanceSpec {
    /// Builds a fresh store and world instance, with the memory limiter and
    /// an initial config snapshot installed.
    ///
    /// # Errors
    /// Any instantiation failure: a trap, or a limit hit.
    pub fn instantiate(&self, config_json: String) -> wasmtime::Result<(Store<HostState>, Guest)> {
        let state = HostState {
            plugin_name: self.plugin_name.clone(),
            plugin_id: self.plugin_id.clone(),
            config_json,
            segment_policy_skipped: false,
            user_data_writes: 0,
            limits: StoreLimitsBuilder::new()
                .memory_size(self.memory_limit_bytes)
                .memories(MEMORIES_PER_PLUGIN)
                .tables(TABLES_PER_PLUGIN)
                .table_elements(TABLE_ELEMENTS_PER_PLUGIN)
                .instances(INSTANCES_PER_PLUGIN)
                .build(),
            memory_limit_bytes: self.memory_limit_bytes,
            http: Arc::clone(&self.http),
            http_timeout: Duration::from_secs(self.timeout_secs.into()),
            state_path: self.state_path.clone(),
            egress: Arc::clone(&self.egress),
            state_total_cap: self.state_total_cap,
            write_content_cap: self.write_content_cap,
            subtitle_extract_cap: self.subtitle_extract_cap,
            private_http_allowed: self.private_http_allowed,
            collaborators: Arc::clone(&self.collaborators),
            call_deadline: std::time::Instant::now(), // placeholder; armed below
            caller: Caller::Nobody,
            groups: self.groups.clone(),
            rates: Arc::clone(&self.rates),
            wasi: HostState::empty_wasi(),
            table: wasmtime::component::ResourceTable::new(),
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);
        // Ticks are not counted: they come whenever the call began.
        store.epoch_deadline_callback(|call| {
            let has_time = Instant::now() + EPOCH_TICK < call.data().call_deadline;
            Ok(if has_time {
                UpdateDeadline::Continue(1)
            } else {
                UpdateDeadline::Interrupt
            })
        });
        // Instantiation itself runs guest code (start sections, allocators),
        // so it gets a deadline too. Loading's identity calls share it.
        self.arm_deadline(&mut store);
        let guest = self.guest.instantiate(&mut store)?;
        Ok((store, guest))
    }

    /// Starts a guest call's time budget of [`timeout_secs`](Self::timeout_secs):
    /// the instant at which wasm code is interrupted (up to one [`EPOCH_TICK`]
    /// early; late only if the ticker is) and that caps the guest's WASI clock
    /// waits and bounded host waits (host code, which epochs never interrupt;
    /// see [`DeadlineClocks`](crate::bindings::DeadlineClocks)).
    /// The instant is also published on the [`watch`](Self::watch).
    pub fn arm_deadline(&self, store: &mut Store<HostState>) {
        store.set_epoch_deadline(1);
        let budget = Duration::from_secs(self.timeout_secs.into());
        let now = Instant::now();
        // Unrepresentable only for a budget of centuries; fail closed (no waits).
        let deadline = now.checked_add(budget).unwrap_or(now);
        store.data_mut().call_deadline = deadline;
        self.watch.set(Some(deadline));
    }
}

/// The sending half owned by the host: a bounded queue into the plugin's
/// runtime thread plus the shared dead flag and call watch.
pub struct RuntimeHandle {
    sender: Sender<Command>,
    dead: Arc<AtomicBool>,
    /// The deadline of the call the thread is running (the watchdog).
    watch: Arc<CallWatch>,
    /// The [`web_request_slots`] that web requests take before queueing.
    web_slots: Arc<tokio::sync::Semaphore>,
    /// The [`anonymous_request_slots`] that requests without a sign-in take
    /// as well.
    anonymous_slots: Arc<tokio::sync::Semaphore>,
    plugin_name: String,
    plugin_id: String,
    /// The plugin's thread.
    thread: std::thread::ThreadId,
    /// The events a full queue dropped.
    dropped: std::sync::Mutex<DroppedEvents>,
}

/// How often a plugin that loses events is reported.
const DROPPED_EVENTS_PERIOD: Duration = Duration::from_secs(60);

/// The events a full queue dropped since they were last reported.
#[derive(Default)]
struct DroppedEvents {
    count: u64,
    reported: Option<Instant>,
}

impl DroppedEvents {
    /// How many to report at `now`: all that were dropped, at most once per
    /// [`DROPPED_EVENTS_PERIOD`].
    fn due(&mut self, now: Instant) -> Option<u64> {
        let waits = self
            .reported
            .is_some_and(|at| now.duration_since(at) < DROPPED_EVENTS_PERIOD);
        if self.count == 0 || waits {
            return None;
        }
        self.reported = Some(now);
        Some(std::mem::take(&mut self.count))
    }
}

impl RuntimeHandle {
    /// Whether the caller runs on the plugin's own thread, inside a function the
    /// guest called: a question asked there waits for itself.
    #[must_use]
    pub fn is_this_thread(&self) -> bool {
        std::thread::current().id() == self.thread
    }

    /// Whether the plugin is disabled until restart: the breaker tripped, or
    /// a call was lost. Asking is enough to find a lost call, so no reader
    /// (event delivery, the analysis pass) takes a stuck plugin for alive
    /// just because no caller is waiting on it.
    #[must_use]
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed) || self.lost()
    }

    /// Whether the call the thread is running is lost; the first to find it
    /// disables the plugin and says so.
    fn lost(&self) -> bool {
        if !self.watch.is_lost() {
            return false;
        }
        if !self.dead.swap(true, Ordering::Relaxed) {
            warn!(
                plugin = self.plugin_name,
                plugin_id = self.plugin_id,
                grace_secs = self.watch.grace().as_secs(),
                "wasm plugin call outlived its deadline plus the grace; \
                 plugin disabled until restart and its thread abandoned"
            );
        }
        true
    }

    /// The error every call to a disabled plugin gets.
    fn disabled(&self) -> String {
        format!("plugin `{}` is disabled until restart", self.plugin_name)
    }

    /// Awaits `step` (room in the queue, or a reply) while the call the
    /// plugin's thread is running stays within its deadline plus the grace.
    /// Past that the call is lost: the plugin is disabled until restart and
    /// its thread, stuck in host code, is abandoned with its store. Every
    /// other waiter fails at the same moment, so nothing queued behind the
    /// stuck call waits forever either.
    async fn watched<T>(&self, step: impl std::future::Future<Output = T>) -> Result<T, String> {
        let mut step = std::pin::pin!(step);
        loop {
            tokio::select! {
                biased;
                out = &mut step => return Ok(out),
                () = tokio::time::sleep_until(self.watch.next_check().into()) => {}
            }
            // Read `dead` before `lost()`, never `is_dead()` after it (that
            // re-runs `lost()` a moment later). A waiter that found the call
            // lost set `dead`, and `lost_at` does not move while the thread is
            // stuck, so `lost()` below is still true: the caller is told the
            // call was lost, not merely that the plugin is disabled.
            let dead = self.dead.load(Ordering::Relaxed);
            if self.lost() {
                return Err(format!(
                    "plugin `{}` did not finish a call within its deadline plus the {} s \
                     grace; it is disabled until restart",
                    self.plugin_name,
                    self.watch.grace().as_secs()
                ));
            }
            // Disabled otherwise (the breaker): fail as the thread itself would.
            if dead {
                return Err(self.disabled());
            }
        }
    }

    /// Queues `command` and awaits `rx`, both under the watchdog.
    async fn call<T>(
        &self,
        command: Command,
        rx: tokio::sync::oneshot::Receiver<Result<T, String>>,
        what: &str,
    ) -> Result<T, String> {
        if self.is_dead() {
            return Err(self.disabled());
        }
        // Async send: a queue full of pending events suspends this future —
        // it never parks the tokio worker the way a blocking send would.
        self.watched(self.sender.send(command))
            .await?
            .map_err(|_| "plugin runtime thread has exited".to_owned())?;
        self.watched(rx)
            .await?
            .map_err(|_| format!("plugin runtime dropped the {what} reply"))?
    }

    /// Queues one step of a task and awaits its outcome.
    ///
    /// # Errors
    /// The guest's error text, the plugin being disabled, a lost call, or the
    /// runtime thread being gone.
    pub async fn run_task(
        &self,
        task_id: String,
        cursor: Option<String>,
        config: String,
    ) -> Result<types::TaskStep, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let command = Command::RunTask {
            task_id,
            cursor,
            config,
            reply,
        };
        self.call(command, rx, "task").await
    }

    /// Routes one HTTP request to the guest and awaits its response.
    ///
    /// The request never waits for queue room: when web requests already
    /// hold all their [`web_request_slots`] (or, for a request without a
    /// sign-in, its [`anonymous_request_slots`]), or the queue is full, it is
    /// turned away at once. Its slot travels with the command and frees when
    /// the guest is done, so a caller that hangs up keeps holding it until
    /// then.
    ///
    /// # Errors
    /// [`RequestError::Busy`] when the plugin has no room for the request;
    /// [`RequestError::Failed`] with the guest/host error text, the plugin
    /// being disabled, a lost call, or the runtime thread being gone.
    pub async fn handle_request(
        &self,
        request: crate::bindings::types::PluginRequest,
        config: String,
    ) -> Result<crate::bindings::types::PluginResponse, RequestError> {
        if self.is_dead() {
            return Err(RequestError::Failed(self.disabled()));
        }
        let busy = || {
            RequestError::Busy(format!(
                "plugin `{}` is busy; retry the request later",
                self.plugin_name
            ))
        };
        let take = |slots: &Arc<tokio::sync::Semaphore>| {
            Arc::clone(slots).try_acquire_owned().map_err(|_| busy())
        };
        let slot = WebSlot {
            _anonymous: (!request.is_authenticated)
                .then(|| take(&self.anonymous_slots))
                .transpose()?,
            _web: take(&self.web_slots)?,
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        match self.sender.try_send(Command::HandleRequest {
            request,
            config,
            reply,
            slot,
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(busy()),
            Err(TrySendError::Closed(_)) => {
                return Err(RequestError::Failed(
                    "plugin runtime thread has exited".to_owned(),
                ));
            }
        }
        self.watched(rx)
            .await
            .map_err(RequestError::Failed)?
            .map_err(|_| {
                RequestError::Failed("plugin runtime dropped the request reply".to_owned())
            })?
            .map_err(RequestError::Failed)
    }

    /// Offers the guest one item for media analysis and awaits its outcome.
    ///
    /// # Errors
    /// The guest's error text, the plugin being disabled, a lost call, or the
    /// runtime thread being gone.
    pub async fn scan_media(
        &self,
        item: crate::bindings::types::ItemSummary,
        config: String,
    ) -> Result<ScanMediaOutcome, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let command = Command::ScanMedia {
            item,
            config,
            reply,
        };
        self.call(command, rx, "scan").await
    }

    /// Asks the guest for artwork candidates and awaits them.
    ///
    /// # Errors
    /// The guest's error text, the plugin being disabled, a lost call, or the
    /// runtime thread being gone.
    pub async fn remote_images(
        &self,
        request: crate::bindings::types::MetadataRequest,
        config: String,
    ) -> Result<Vec<crate::bindings::types::ImageCandidate>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let command = Command::RemoteImages {
            request,
            config,
            reply,
        };
        self.call(command, rx, "images").await
    }

    /// Asks the guest for metadata on one item and awaits its offer.
    ///
    /// # Errors
    /// The guest's error text, the plugin being disabled, a lost call, or the
    /// runtime thread being gone.
    pub async fn metadata_lookup(
        &self,
        request: crate::bindings::types::MetadataRequest,
        config: String,
    ) -> Result<Option<crate::bindings::types::MetadataResult>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let command = Command::MetadataLookup {
            request,
            config,
            reply,
        };
        self.call(command, rx, "lookup").await
    }

    /// The time limit of one guest call.
    #[must_use]
    pub fn call_limit(&self) -> Duration {
        self.watch.budget
    }

    /// Asks the guest what it finds for an Identify search. A guest without
    /// the export finds nothing.
    ///
    /// The other providers' results wait for this one, so the time limit of a
    /// call covers the wait for the plugin's earlier calls too.
    ///
    /// # Errors
    /// The guest's error text, no answer in time, the plugin being disabled, a
    /// lost call, or the runtime thread being gone.
    pub async fn remote_search(
        &self,
        request: crate::bindings::types::SearchRequest,
        config: String,
    ) -> Result<Vec<crate::bindings::types::SearchResult>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let command = Command::RemoteSearch {
            request,
            config,
            reply,
        };
        let budget = self.call_limit();
        tokio::time::timeout(budget, self.call(command, rx, "search"))
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "no answer to a search within {} s",
                    budget.as_secs()
                ))
            })
    }

    /// Asks one of the guest's optional `export`s, for nobody. As with
    /// [`remote_search`](Self::remote_search), the time limit of a call covers
    /// the wait for the plugin's earlier calls.
    ///
    /// # Errors
    /// The guest's error text, no answer in time, the plugin being disabled, a
    /// lost call, or the runtime thread being gone.
    pub async fn ask<Q: Send + 'static, A: Send + 'static>(
        &self,
        asked: Q,
        config: String,
        export: Export<Q, A>,
    ) -> Result<A, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let question = Box::new(Question {
            asked,
            export,
            reply,
        });
        let budget = self.call_limit();
        let call = self.call(Command::Ask { question, config }, rx, "source");
        tokio::time::timeout(budget, call)
            .await
            .unwrap_or_else(|_| Err(format!("no answer within {} s", budget.as_secs())))
    }

    /// Delivers an event without waiting. A full queue or dead plugin drops
    /// the event — event delivery must never apply back-pressure to the
    /// server — and what a full queue dropped is reported once a minute, with
    /// the first event after it at the latest. `config` is the plugin's configuration,
    /// which `get-config` answers during the guest's `on-event`.
    pub fn deliver_event(&self, name: &str, json: &str, config: Arc<str>) {
        if self.is_dead() {
            return;
        }
        let sent = self.sender.try_send(Command::OnEvent {
            name: name.to_owned(),
            json: json.to_owned(),
            config,
        });
        let mut dropped = self
            .dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(sent, Err(TrySendError::Full(_))) {
            dropped.count += 1;
        }
        if let Some(count) = dropped.due(Instant::now()) {
            warn!(
                plugin = self.plugin_name,
                dropped = count,
                "wasm plugin event queue full; events dropped"
            );
        }
    }
}

/// Spawns the runtime thread for one plugin and returns its handle.
///
/// `store` and `guest` are the already-instantiated pair from loading (the
/// loader has just called `descriptor`/`default-config`/`tasks` on them), so
/// the first command reuses the warm instance instead of paying a rebuild.
///
/// # Panics
/// Only if the OS refuses to spawn a thread (resource exhaustion at startup —
/// the process is already unviable at that point).
#[must_use]
pub fn spawn(
    spec: InstanceSpec,
    store: Store<HostState>,
    guest: Guest,
    queue_capacity: usize,
) -> RuntimeHandle {
    let (sender, receiver) = tokio::sync::mpsc::channel(queue_capacity);
    let dead = Arc::new(AtomicBool::new(false));
    let watch = Arc::clone(&spec.watch);
    let (plugin_name, plugin_id) = (spec.plugin_name.clone(), spec.plugin_id.clone());
    // Named from the validated id: the descriptor name is guest-controlled,
    // and an interior NUL in a thread name panics `spawn`.
    let thread = std::thread::Builder::new()
        .name(format!("wasm-plugin-{}", spec.plugin_id))
        .spawn({
            let dead = Arc::clone(&dead);
            move || {
                let mut receiver = receiver;
                run_loop(&spec, store, guest, &mut receiver, &dead);
            }
        })
        .expect("spawning a wasm plugin runtime thread cannot fail");
    RuntimeHandle {
        sender,
        dead,
        watch,
        web_slots: Arc::new(tokio::sync::Semaphore::new(web_request_slots(
            queue_capacity,
        ))),
        anonymous_slots: Arc::new(tokio::sync::Semaphore::new(anonymous_request_slots(
            queue_capacity,
        ))),
        plugin_name,
        plugin_id,
        thread: thread.thread().id(),
        dropped: std::sync::Mutex::default(),
    }
}

/// The actor loop: execute commands against the live instance, rebuilding it
/// after any failure, until the breaker trips or the channel closes.
// One arm per world export; the dispatch table IS the function.
#[allow(clippy::too_many_lines)]
fn run_loop(
    spec: &InstanceSpec,
    store: Store<HostState>,
    guest: Guest,
    receiver: &mut Receiver<Command>,
    dead: &AtomicBool,
) {
    let mut live = Some((store, guest));
    let mut consecutive_failures: u32 = 0;

    loop {
        // Between calls nothing runs, so there is no deadline to watch.
        spec.watch.set(None);
        let Some(command) = receiver.blocking_recv() else {
            break;
        };
        if command.is_abandoned() {
            continue;
        }
        if dead.load(Ordering::Relaxed) {
            refuse(command, &spec.plugin_name);
            continue;
        }

        // Rebuild the instance if the previous call wrecked it.
        if live.is_none() {
            match spec.instantiate(String::from("{}")) {
                Ok(pair) => live = Some(pair),
                Err(err) => {
                    warn!(
                        plugin = spec.plugin_name,
                        error = %err,
                        "wasm plugin re-instantiation failed"
                    );
                    consecutive_failures += 1;
                    trip_if_due(spec, dead, consecutive_failures);
                    refuse(command, &spec.plugin_name);
                    continue;
                }
            }
        }
        let (store, instance) = live.as_mut().expect("instance was just ensured");
        store.data_mut().caller = command.caller();

        let failed = match command {
            Command::RunTask {
                task_id,
                cursor,
                config,
                reply,
            } => {
                store.data_mut().config_json = config;
                spec.arm_deadline(store);
                match instance.call_run_task(store, &task_id, cursor.as_deref()) {
                    // An orderly guest err(string) leaves the instance healthy.
                    Ok(outcome) => {
                        let _ = reply.send(outcome);
                        false
                    }
                    Err(trap) => {
                        let _ = reply.send(Err(format!("plugin call failed: {trap:#}")));
                        true
                    }
                }
            }
            Command::HandleRequest {
                request,
                config,
                reply,
                slot,
            } => dispatch_request(spec, store, instance, request, config, reply, slot),
            Command::RemoteImages {
                request,
                config,
                reply,
            } => {
                store.data_mut().config_json = config;
                spec.arm_deadline(store);
                match instance.call_remote_images(store, request) {
                    Ok(outcome) => {
                        let _ = reply.send(outcome);
                        false
                    }
                    Err(trap) => {
                        let _ = reply.send(Err(format!("plugin call failed: {trap:#}")));
                        true
                    }
                }
            }
            Command::ScanMedia {
                item,
                config,
                reply,
            } => dispatch_scan(spec, store, instance, item, config, reply),
            Command::MetadataLookup {
                request,
                config,
                reply,
            } => {
                store.data_mut().config_json = config;
                spec.arm_deadline(store);
                match instance.call_metadata_lookup(store, request) {
                    // An orderly guest err(string) leaves the instance healthy.
                    Ok(outcome) => {
                        let _ = reply.send(outcome);
                        false
                    }
                    Err(trap) => {
                        let _ = reply.send(Err(format!("plugin call failed: {trap:#}")));
                        true
                    }
                }
            }
            Command::RemoteSearch {
                request,
                config,
                reply,
            } => {
                store.data_mut().config_json = config;
                spec.arm_deadline(store);
                match instance.call_remote_search(store, request) {
                    Ok(outcome) => {
                        let _ = reply.send(outcome);
                        false
                    }
                    Err(trap) => {
                        let _ = reply.send(Err(format!("plugin call failed: {trap:#}")));
                        true
                    }
                }
            }
            Command::Ask { question, config } => {
                store.data_mut().config_json = config;
                spec.arm_deadline(store);
                question.run(instance, store)
            }
            Command::OnEvent { name, json, config } => {
                store.data_mut().config_json = String::from(&*config);
                spec.arm_deadline(store);
                match instance.call_on_event(store, &name, &json) {
                    Ok(()) => false,
                    Err(trap) => {
                        warn!(
                            plugin = spec.plugin_name,
                            event = name,
                            error = %trap,
                            "wasm plugin trapped handling an event"
                        );
                        true
                    }
                }
            }
        };
        // Before a trap's instance goes: its writes happened.
        store.data_mut().log_user_data_writes();
        store.data_mut().caller = Caller::Nobody;

        if failed {
            // A trap (including epoch timeout and memory-cap hits) leaves the
            // instance suspect: drop it and rebuild lazily on the next call.
            live = None;
            consecutive_failures += 1;
            trip_if_due(spec, dead, consecutive_failures);
        } else {
            consecutive_failures = 0;
        }
    }
}

/// Trips the breaker once the consecutive-failure count reaches the limit.
fn trip_if_due(spec: &InstanceSpec, dead: &AtomicBool, consecutive_failures: u32) {
    if consecutive_failures >= BREAKER_LIMIT {
        warn!(
            plugin = spec.plugin_name,
            plugin_id = spec.plugin_id,
            failures = consecutive_failures,
            "wasm plugin disabled until restart (circuit breaker)"
        );
        dead.store(true, Ordering::Relaxed);
    }
}

/// Answers a command that will not be executed (dead plugin / broken state).
#[allow(clippy::match_same_arms)] // arms differ by reply TYPE, not intent
fn refuse(command: Command, plugin_name: &str) {
    let message = format!("plugin `{plugin_name}` is disabled until restart");
    match command {
        Command::RunTask { reply, .. } => {
            let _ = reply.send(Err(message));
        }
        Command::HandleRequest { reply, slot, .. } => {
            drop(slot);
            let _ = reply.send(Err(message));
        }
        Command::RemoteImages { reply, .. } => {
            let _ = reply.send(Err(message));
        }
        Command::ScanMedia { reply, .. } => {
            let _ = reply.send(Err(message));
        }
        Command::MetadataLookup { reply, .. } => {
            let _ = reply.send(Err(message));
        }
        Command::RemoteSearch { reply, .. } => {
            let _ = reply.send(Err(message));
        }
        Command::Ask { question, .. } => question.refuse(message),
        Command::OnEvent { .. } => {}
    }
}

/// Runs one `handle-request` guest call (extracted from the actor loop to
/// keep it readable). Returns whether the call trapped.
fn dispatch_request(
    spec: &InstanceSpec,
    store: &mut Store<HostState>,
    instance: &Guest,
    request: crate::bindings::types::PluginRequest,
    config: String,
    reply: tokio::sync::oneshot::Sender<Result<crate::bindings::types::PluginResponse, String>>,
    slot: WebSlot,
) -> bool {
    store.data_mut().config_json = config;
    spec.arm_deadline(store);
    let outcome = instance.call_handle_request(store, request);
    // Free the web slot before answering, so the caller's next request never
    // finds it still taken.
    drop(slot);
    match outcome {
        Ok(response) => {
            let _ = reply.send(Ok(response));
            false
        }
        Err(trap) => {
            let _ = reply.send(Err(format!("plugin call failed: {trap:#}")));
            true
        }
    }
}

/// Runs one `scan-media` guest call (extracted from the actor loop for the
/// same readability reason as [`dispatch_request`]). Returns whether the
/// call trapped.
fn dispatch_scan(
    spec: &InstanceSpec,
    store: &mut Store<HostState>,
    instance: &Guest,
    item: crate::bindings::types::ItemSummary,
    config: String,
    reply: tokio::sync::oneshot::Sender<Result<ScanMediaOutcome, String>>,
) -> bool {
    store.data_mut().config_json = config;
    store.data_mut().segment_policy_skipped = false;
    spec.arm_deadline(store);
    match instance.call_scan_media(store, item) {
        Ok(outcome) => {
            let _ = reply.send(Ok(ScanMediaOutcome {
                result: outcome,
                policy_skipped: store.data().segment_policy_skipped,
            }));
            false
        }
        Err(trap) => {
            let _ = reply.send(Ok(ScanMediaOutcome {
                result: Err(format!("plugin call failed: {trap:#}")),
                policy_skipped: store.data().segment_policy_skipped,
            }));
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use rstest::rstest;

    use ferrofin_traits::providers::DynamicMetadataLookup;

    use super::{
        CallWatch, Command, DroppedEvents, Unwatched, anonymous_request_slots, run_watched,
        web_request_slots,
    };

    const BUDGET: Duration = Duration::from_millis(200);
    const GRACE: Duration = Duration::from_millis(800);

    /// Work that starts a guest call (publishes its deadline) and then
    /// blocks for `blocked`, the way a guest stuck in a host function does.
    fn call_blocking_for(
        watch: &Arc<CallWatch>,
        blocked: Duration,
    ) -> impl FnOnce() -> &'static str + Send + 'static {
        let watch = Arc::clone(watch);
        move || {
            watch.set(Some(Instant::now() + BUDGET));
            std::thread::sleep(blocked);
            "done"
        }
    }

    /// An image dialog closed, or out of time, leaves no call behind for a busy
    /// plugin.
    #[test]
    fn an_image_listing_given_up_on_is_not_run() {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let command = Command::RemoteImages {
            request: crate::metadata_request(&DynamicMetadataLookup::default()),
            config: String::new(),
            reply,
        };
        assert!(!command.is_abandoned());
        drop(answer);
        assert!(command.is_abandoned());
    }

    /// A search acts for nobody, and one given up on leaves no call behind.
    #[tokio::test]
    async fn a_question_acts_for_nobody_and_is_dropped_with_its_asker() {
        let ask = || {
            let (reply, answer) = tokio::sync::oneshot::channel();
            let question = Box::new(super::Question {
                asked: "1".to_owned(),
                export: super::Guest::call_subtitle_download,
                reply,
            });
            let config = String::new();
            (Command::Ask { question, config }, answer)
        };
        let (command, answer) = ask();
        assert!(matches!(command.caller(), super::Caller::Nobody));
        assert!(!command.is_abandoned());
        drop(answer);
        assert!(command.is_abandoned());

        let (command, answer) = ask();
        super::refuse(command, "Test plugin");
        assert!(answer.await.expect("answered").is_err());
    }

    #[test]
    fn a_call_within_its_deadline_plus_grace_finishes() {
        let watch = Arc::new(CallWatch::new(BUDGET, GRACE));
        // Past the deadline, well inside the grace.
        let work = call_blocking_for(&watch, BUDGET + GRACE / 4);
        assert_eq!(run_watched(&watch, work).unwrap(), "done");
    }

    #[test]
    fn a_call_past_its_deadline_plus_grace_is_lost_and_abandoned() {
        let watch = Arc::new(CallWatch::new(BUDGET, GRACE));
        let started = Instant::now();
        let work = call_blocking_for(&watch, Duration::from_secs(30));
        assert!(matches!(run_watched(&watch, work), Err(Unwatched::Lost)));
        let waited = started.elapsed();
        assert!(waited >= BUDGET + GRACE, "{waited:?}");
        assert!(waited < Duration::from_secs(5), "{waited:?}");
    }

    #[test]
    fn work_before_the_first_guest_call_is_not_timed() {
        // Compiling a component publishes no deadline: however long it
        // takes, nothing is lost.
        let watch = Arc::new(CallWatch::new(BUDGET, GRACE));
        let work = || {
            std::thread::sleep(BUDGET + GRACE * 2);
            "compiled"
        };
        assert_eq!(run_watched(&watch, work).unwrap(), "compiled");
    }

    #[test]
    fn panicking_work_is_reported() {
        let watch = CallWatch::new(BUDGET, GRACE);
        let work = || -> u8 { panic!("load blew up") };
        assert!(matches!(
            run_watched(&watch, work),
            Err(Unwatched::Panicked)
        ));
    }

    #[rstest]
    #[case::default_queue(256, 128, 64)]
    #[case::even(4, 2, 1)]
    #[case::odd_rounds_down(7, 3, 1)]
    #[case::one_slot_queue_still_serves_the_web(1, 1, 1)]
    fn web_requests_get_half_the_queue_and_at_least_one_slot(
        #[case] queue_capacity: usize,
        #[case] slots: usize,
        #[case] anonymous: usize,
    ) {
        assert_eq!(web_request_slots(queue_capacity), slots);
        assert_eq!(anonymous_request_slots(queue_capacity), anonymous);
    }

    #[test]
    fn dropped_events_are_reported_once_a_minute_with_their_number() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut dropped = DroppedEvents::default();
        assert_eq!(dropped.due(at(0)), None, "none dropped");
        dropped.count += 1;
        assert_eq!(dropped.due(at(1)), Some(1), "the first at once");
        dropped.count += 40;
        assert_eq!(dropped.due(at(60)), None);
        assert_eq!(dropped.due(at(61)), Some(40));
        assert_eq!(dropped.due(at(500)), None, "reported already");
    }
}
