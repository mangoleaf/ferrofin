//! [`FerrofinTaskManager`] — the scheduled-task registry and trigger scheduler.
//!
//! Port of `Emby.Server.Implementations.ScheduledTasks.TaskManager` +
//! `ScheduledTaskWorker` + the `ITaskTrigger` implementations
//! (`DailyTrigger`/`WeeklyTrigger`/`IntervalTrigger`/`StartupTrigger`). The
//! registry enumerates tasks, runs one now (foreground or queued to a spawned
//! tokio task), cancels a running one through its token, tracks live
//! progress, and — once [`FerrofinTaskManager::start_scheduler`] is called —
//! fires each task's configured triggers on its own. Trigger overrides set via
//! [`FerrofinTaskManager::set_triggers`] persist to a JSON file (the C# stores a
//! `{id}.js` per task; one file for the whole map is equivalent and simpler),
//! and so do run outcomes. An adopted Jellyfin's own per-task files are read,
//! never written, for a task those stores know nothing of.
//!
//! Reused verbatim from `ferrofin-model`: [`TaskInfo`], [`TaskResult`],
//! [`TaskState`], [`TaskCompletionStatus`], [`TaskTriggerInfo`] — no new DTOs
//! are defined here. The task contract, [`ScheduledTask`] and [`TaskProgress`],
//! lives in `ferrofin-traits` (re-exported here), so extensions and WASM
//! plugins implement it without this crate.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{
    DateTime, Datelike, Local, MappedLocalTime, NaiveDateTime, Offset as _, TimeZone, Utc,
};
use ferrofin_model::dto::DayOfWeek;
use ferrofin_model::tasks::{
    TaskCompletionStatus, TaskInfo, TaskResult, TaskState, TaskTriggerInfo, TaskTriggerInfoType,
};

use ferrofin_db::Database;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::localization::LocalizationManager;
use ferrofin_util::ticks::TICKS_PER_SECOND;
use tracing::Instrument as _;

pub mod application;
pub mod channels;
pub mod library;
pub mod live_tv;
pub mod maintenance;

pub use ferrofin_traits::tasks::{ScheduledTask, TaskProgress};

/// How often the scheduler evaluates triggers.
const SCHEDULER_PERIOD: Duration = Duration::from_secs(30);

/// An interval trigger firing every `hours` hours (the shape most upstream
/// tasks declare).
pub(crate) fn interval_hours(hours: i64) -> TaskTriggerInfo {
    TaskTriggerInfo {
        type_: TaskTriggerInfoType::IntervalTrigger,
        interval_ticks: Some(hours * 3600 * TICKS_PER_SECOND),
        ..TaskTriggerInfo::default()
    }
}

/// How long a `StartupTrigger` waits before firing — upstream's
/// `StartupTrigger.DelayMs` (3000), ported verbatim: the grace period keeps a
/// task's first run off the boot critical path.
const STARTUP_TRIGGER_DELAY: Duration = Duration::from_secs(3);

/// How long [`FerrofinTaskManager::shutdown`] waits for each cancelled run to
/// stop before recording it `Aborted`: upstream's `task.Wait(2000)` in
/// `ScheduledTaskWorker.Dispose`.
const SHUTDOWN_RUN_WAIT: Duration = Duration::from_secs(2);

/// How long a run asked to stop (Stop, its max runtime) has to return on its
/// own before its body is dropped where it stands. Upstream has no such
/// limit: it waits for the body however long it takes, which a body that
/// never checks its token turns into running to its end. The value is
/// upstream's shutdown wait ([`SHUTDOWN_RUN_WAIT`]); whether it becomes a
/// setting is the owner's call (gl-1710). Most bodies check
/// [`TaskProgress::stop_requested`] between their items; LDAP-Auth's profile
/// image sync never does, as upstream's never reads its token. Fix path for
/// the limit itself: each body hands its token to each item's work (gl-2006:
/// the Keyframe Extractor, the five library bodies, Update Plugins, Migrate
/// Trickplay Image Location and the guide refresh's writes).
pub(crate) const STOP_WAIT: Duration = Duration::from_secs(2);

/// How long after startup an interval task that has **never completed** first
/// becomes due — upstream's `IntervalTrigger.Start` arms `now.AddHours(1)` when
/// `lastResult is null`, rather than waiting a whole interval.
const FIRST_RUN_DELAY: chrono::TimeDelta = chrono::TimeDelta::hours(1);

/// How far past [`FIRST_RUN_DELAY`] the never-run tasks are spread.
///
/// On a fresh install — and on the first boot of an **adopted Jellyfin
/// database**, which has no Ferrofin task-result file — every interval task
/// takes the never-run branch at once. That is thirteen of them, including the
/// library scan, media-segment scan, audio normalization and both
/// merge-versions passes, and `queue_with_trigger` spawns each without any
/// global serialisation. Upstream never sees this because its timers are armed
/// per task from a running process; here they all become due on one sweep.
const FIRST_RUN_SPREAD_MINUTES: i64 = 55;

/// When a never-run interval task first becomes due, offset deterministically
/// by task key so the whole set does not start together.
///
/// Deterministic rather than random: a restart must not re-roll the offset, or
/// a task whose slot keeps moving could be starved by repeated reboots.
fn first_run_delay(task_key: &str) -> chrono::TimeDelta {
    let hash = task_key.bytes().fold(0u64, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u64::from(b))
    });
    let offset =
        i64::try_from(hash % u64::try_from(FIRST_RUN_SPREAD_MINUTES).unwrap_or(1)).unwrap_or(0);
    FIRST_RUN_DELAY + chrono::TimeDelta::minutes(offset)
}

/// One registered task plus the registry-owned run state and last result.
struct Registration {
    task: Arc<dyn ScheduledTask>,
    /// The wire id (`ScheduledTaskWorker.Id`), derived once at registration.
    ///
    /// Upstream memoises it the same way (`_id ??= …`); here it also keeps the
    /// MD5 off the read path, which projects every task on each
    /// `GET /ScheduledTasks` and on each `ScheduledTasksInfo` socket push.
    id: String,
    state: TaskState,
    last_result: Option<TaskResult>,
    /// An adopted Jellyfin's last result, shown while this task has none of
    /// its own. Kept apart so no interval trigger anchors on it: an adopted
    /// install's tasks keep the first-run spread instead of all firing at once.
    adopted_result: Option<TaskResult>,
    /// Triggers set via [`FerrofinTaskManager::set_triggers`] (or restored
    /// from the trigger store, else an adopted Jellyfin's file), overriding
    /// the task's [`default_triggers`](ScheduledTask::default_triggers).
    /// `None` until a client configures them.
    triggers_override: Option<Vec<TaskTriggerInfo>>,
    /// The current run's live progress handle and token (meaningful while
    /// not `Idle`).
    progress: TaskProgress,
    /// The queued (spawned) run, so shutdown can abort it and wait for it to
    /// stop.
    run: Option<tokio::task::JoinHandle<()>>,
    /// When the current run was claimed (meaningful while not `Idle`).
    started_at: Option<DateTime<Utc>>,
    /// The running invocation's own time limit: the `MaxRuntimeTicks` of the
    /// trigger that started it (`TaskOptions.MaxRuntimeTicks`), `None` for a
    /// manual run or a trigger without one.
    run_max_ticks: Option<i64>,
    /// Per-trigger-index last fire time, so a daily/weekly trigger fires once
    /// per scheduled occurrence and an interval trigger keeps its cadence.
    trigger_fires: HashMap<usize, DateTime<Utc>>,
    /// When this task's trigger set was last reconfigured via
    /// [`FerrofinTaskManager::set_triggers`], `None` while it still runs its
    /// defaults.
    ///
    /// Load-bearing for daily/weekly triggers: `set_triggers` clears
    /// [`trigger_fires`](Self::trigger_fires), so without this the scheduler
    /// forgets that today's occurrence already ran and re-fires it on the next
    /// sweep — saving the schedule of "Extract Chapter Images" at 20:00 kicked
    /// off its 4-hour ffmpeg pass 30 seconds later. Upstream's
    /// `DailyTrigger.Start` always arms the *next* occurrence, never a past
    /// one; this timestamp is that floor. Interval triggers deliberately keep
    /// using the scheduler start (upstream's `IntervalTrigger.Start` does
    /// re-arm a due interval shortly after a reload).
    triggers_since: Option<DateTime<Utc>>,
    /// Whether this key's `StartupTrigger` has already fired in this process —
    /// set under the `tasks` lock by whichever path fires it (the scheduler's
    /// startup sweep or a late [`register`](FerrofinTaskManager::register)),
    /// and carried across a re-registration of the same key so a task cannot
    /// be started twice at boot.
    startup_fired: bool,
}

impl Registration {
    /// Whether `run` (the progress handle a run got from `claim`) is this
    /// task's live run: `claim` gives each run a fresh handle, so a run that
    /// was recorded already (shut down), or replaced since, no longer
    /// matches. A run asked to stop is live until it returns.
    fn is_live(&self, run: &TaskProgress) -> bool {
        self.state != TaskState::Idle && self.progress.is_same_run(run)
    }

    /// `ScheduledTaskWorker.CancelIfRunning`: asks a `Running` run to stop by
    /// cancelling its token. The task shows
    /// [`Cancelling`](TaskState::Cancelling) until the run returns and records
    /// its own result. Returns whether a stop was requested.
    fn request_stop(&mut self) -> bool {
        if self.state != TaskState::Running {
            return false;
        }
        self.progress.cancel_token().cancel();
        self.state = TaskState::Cancelling;
        true
    }

    /// Whether this registration's effective triggers include a
    /// `StartupTrigger`.
    /// The time limit of the startup trigger that starts this task.
    fn startup_max_runtime(&self) -> Option<i64> {
        self.effective_triggers()
            .iter()
            .find(|t| t.type_ == TaskTriggerInfoType::StartupTrigger)
            .and_then(|t| t.max_runtime_ticks)
    }

    fn has_startup_trigger(&self) -> bool {
        self.effective_triggers()
            .iter()
            .any(|t| t.type_ == TaskTriggerInfoType::StartupTrigger)
    }

    /// The triggers the scheduler acts on: the configured override, else the
    /// task's defaults.
    fn effective_triggers(&self) -> Vec<TaskTriggerInfo> {
        self.triggers_override
            .clone()
            .unwrap_or_else(|| self.task.default_triggers())
    }

    /// Projects the registration onto the `ferrofin-model` wire DTO.
    ///
    /// `Id` and `Key` are the two distinct values `ScheduledTaskHelpers.GetTaskInfo`
    /// sets: `Key` is `ScheduledTask.Key`, `Id` is `ScheduledTaskWorker.Id` — the
    /// MD5 of the task type's name (see
    /// [`task_id_for_key`](ferrofin_traits::tasks::task_id_for_key)), which is
    /// what every client addresses the task by.
    fn to_info(&self, localization: &dyn LocalizationManager) -> TaskInfo {
        let key = self.task.key().to_string();
        let mut info = TaskInfo {
            state: self.state,
            current_progress_percentage: self
                .progress
                .reported()
                .filter(|_| self.state != TaskState::Idle),
            id: Some(self.id.clone()),
            last_execution_result: self
                .last_result
                .clone()
                .or_else(|| self.adopted_result.clone()),
            triggers: self.effective_triggers(),
            is_hidden: self.task.is_hidden(),
            key: Some(key),
            ..TaskInfo::default()
        };
        self.show_text(&mut info, localization);
        info
    }

    /// Sets `info`'s name, description and category in the ambient UI culture.
    fn show_text(&self, info: &mut TaskInfo, localization: &dyn LocalizationManager) {
        let task = self.task.as_ref();
        let mut description = shown(task, task.description(), localization);
        if let Some(value) = task.description_argument() {
            description = description.replace("{0}", &value);
        }
        info.name = Some(shown(task, task.name(), localization));
        info.description = Some(description);
        info.category = Some(shown(task, task.category(), localization));
    }
}

/// A run's length as `TaskCompletedLogger.ToUserFriendlyString` words it, in
/// English whatever the culture ("1 hour and 2 minutes"): years of 365 days,
/// months of 30, then days, hours, minutes and seconds, each only when at
/// least 1, the seconds also when nothing else is.
fn user_friendly_duration(span: chrono::TimeDelta) -> String {
    const DAYS_IN_YEAR: i64 = 365;
    const DAYS_IN_MONTH: i64 = 30;
    let mut values = Vec::new();
    let mut days = span.num_days();
    if days >= DAYS_IN_YEAR {
        values.push(value_string(days / DAYS_IN_YEAR, "year"));
        days %= DAYS_IN_YEAR;
    }
    if days >= DAYS_IN_MONTH {
        values.push(value_string(days / DAYS_IN_MONTH, "month"));
        days %= DAYS_IN_MONTH;
    }
    if days >= 1 {
        values.push(value_string(days, "day"));
    }
    // `TimeSpan.Hours`, `.Minutes`, `.Seconds`: truncated toward zero.
    let hours = span.num_hours() % 24;
    if hours >= 1 {
        values.push(value_string(hours, "hour"));
    }
    let minutes = span.num_minutes() % 60;
    if minutes >= 1 {
        values.push(value_string(minutes, "minute"));
    }
    let seconds = span.num_seconds() % 60;
    if seconds >= 1 || values.is_empty() {
        values.push(value_string(seconds, "second"));
    }
    let last = values.len() - 1;
    let mut out = String::new();
    for (i, value) in values.iter().enumerate() {
        if !out.is_empty() {
            out.push_str(if i == last { " and " } else { ", " });
        }
        out.push_str(value);
    }
    out
}

/// `TaskCompletedLogger.CreateValueString`: `{0:#,##0} {1}`, the unit plural
/// unless the value is 1.
///
/// shortcut: no thousands separator, which only a run of 1,000 years would
/// show.
fn value_string(value: i64, unit: &str) -> String {
    if value == 1 {
        format!("{value} {unit}")
    } else {
        format!("{value} {unit}s")
    }
}

/// A task's `text` as it is shown: a core task's localization key in the
/// ambient UI culture (upstream's `GetLocalizedString(key)`, which falls back
/// to the server culture, then `en-US`, then the key), any other task's string
/// as it is.
fn shown(task: &dyn ScheduledTask, text: &str, localization: &dyn LocalizationManager) -> String {
    if task.is_localized() {
        localization.get_localized_string(text)
    } else {
        text.to_owned()
    }
}

/// Orders tasks by name as C#'s `OrderBy(o => o.Name)` does: a stable sort
/// with `Comparer<string>.Default`, the current culture's compare.
fn sort_by_name(infos: &mut [TaskInfo]) {
    let comparer =
        ferrofin_util::current_culture::comparer(&ferrofin_util::current_culture::capture()).ok();
    infos.sort_by(|a, b| {
        let (a, b) = (
            a.name.as_deref().unwrap_or_default(),
            b.name.as_deref().unwrap_or_default(),
        );
        comparer
            .as_ref()
            .map_or_else(|| a.cmp(b), |comparer| comparer.compare(a, b))
    });
}

/// A run requested while its task was busy: the task key, the trigger tag
/// and the starting trigger's `MaxRuntimeTicks`.
type QueuedRun = (String, &'static str, Option<i64>);

/// The scheduled-task registry and scheduler.
///
/// Register tasks up front, enumerate them as [`TaskInfo`], run one now by key,
/// and call [`start_scheduler`](Self::start_scheduler) once to have the
/// configured triggers fire on their own.
#[derive(Clone, Default)]
pub struct FerrofinTaskManager {
    /// Captured lifecycle snapshots; bounded so slow clients cannot grow memory.
    updates: Arc<TaskUpdates>,
    // Keyed by `ScheduledTask::key`, mirroring the C# lookup-by-type. Guarded by
    // a std mutex — critical sections are trivial map edits, never held across an
    // `.await`; task execution happens on a clone taken *outside* the lock.
    tasks: Arc<Mutex<HashMap<String, Registration>>>,
    /// Runs requested while their task was busy, oldest first, as
    /// `(task key, trigger tag, max runtime)` — upstream's `_taskQueue`, whose
    /// entries carry their `TaskOptions`. Producers check the
    /// task's state and push under this lock, and the completion path drains
    /// under it after the task is `Idle`, so a request is either started
    /// directly or seen by the drain, never lost between the two.
    busy_queue: Arc<Mutex<std::collections::VecDeque<QueuedRun>>>,
    /// Trigger overrides loaded from / persisted to `store_path`, applied to a
    /// task when it registers.
    stored_overrides: Arc<Mutex<HashMap<String, Vec<TaskTriggerInfo>>>>,
    /// Where trigger overrides persist (`None` = in-memory only).
    store_path: Arc<Mutex<Option<PathBuf>>>,
    /// Last run outcomes loaded from / persisted to `result_store_path`,
    /// applied to a task when it registers so the dashboard's "Last ran"
    /// column survives a restart (upstream keeps one history file per task).
    stored_results: Arc<Mutex<HashMap<String, TaskResult>>>,
    /// Where run outcomes persist (`None` = in-memory only).
    result_store_path: Arc<Mutex<Option<PathBuf>>>,
    /// An adopted Jellyfin's history directory (`{DataPath}/ScheduledTasks`),
    /// read for a task the history store has no result for (`None` = unset).
    jellyfin_history_dir: Arc<Mutex<Option<PathBuf>>>,
    /// An adopted Jellyfin's trigger directory
    /// (`{ConfigurationDirectoryPath}/ScheduledTasks`), read for a task the
    /// trigger store has no override for (`None` = unset).
    jellyfin_triggers_dir: Arc<Mutex<Option<PathBuf>>>,
    /// Whether [`start_scheduler`](Self::start_scheduler) has run. A task
    /// registered *after* that moment fires its own `StartupTrigger` on
    /// registration (upstream arms each task's triggers when its worker is
    /// constructed, so registration order cannot cost a task its startup run).
    ///
    /// Written and read **while holding the `tasks` lock**, so a task either
    /// lands in the scheduler's startup snapshot or fires its own trigger —
    /// never both, never neither.
    scheduler_started: Arc<AtomicBool>,
    /// Optional domain-event seam: every recorded run outcome is published as
    /// a `TaskCompleted` event (the composition root forwards it to admin
    /// sessions as the `ScheduledTaskEnded` WebSocket push the dashboard
    /// listens for). Interior-mutable so it can be wired after construction;
    /// clones share it.
    events: Arc<Mutex<Option<Arc<dyn ferrofin_traits::events::EventManager>>>>,
    /// Optional activity-log seam: a run that ends
    /// [`Failed`](TaskCompletionStatus::Failed) is recorded as a `TaskFailed`
    /// dashboard Alert (port of upstream's `TaskCompletedLogger`).
    activity: Arc<Mutex<Option<Arc<dyn ferrofin_traits::activity::ActivityManager>>>>,
    /// The localizer that shows the core tasks' text
    /// ([`ScheduledTask::is_localized`]); `None` uses the embedded
    /// dictionaries with an `en-US` server culture.
    localization: Arc<Mutex<Option<Arc<dyn ferrofin_traits::localization::LocalizationManager>>>>,
    /// Set by [`shutdown`](Self::shutdown): no run starts after it, and the
    /// scheduler fires nothing (upstream's disposed worker, its triggers
    /// disposed). Written and read under the `tasks` lock; the queue's drain
    /// also reads it, where `claim` refusing is the guarantee.
    shut_down: Arc<AtomicBool>,
    /// On PostgreSQL, the shared database whose `FerrofinLeases` row makes one
    /// run of a task exclusive across pods (HA-05); `None` runs in-process.
    cluster: Arc<Mutex<Option<Database>>>,
    /// This process's id, the lease owner.
    instance: String,
}

/// Capacity of the [`TaskUpdates`] transitions broadcast; a fixed constant,
/// not a setting (owner decision). A subscriber further behind sees `Lagged`
/// and resubscribes for a fresh snapshot, so no state is lost.
const TASK_TRANSITIONS_CAPACITY: usize = 64;

/// Capacity of the [`TaskUpdates`] progress broadcast; a fixed constant, not
/// a setting (owner decision). A subscriber further behind sees `Lagged`,
/// which it counts as a forced send: one extra read, and no state lost.
const TASK_PROGRESS_CAPACITY: usize = 64;

/// The registry's broadcasts to the WebSocket `ScheduledTasksInfo` stream.
struct TaskUpdates {
    /// Snapshots captured at each run's start and end (`TaskExecuting`,
    /// `TaskCompleted`).
    transitions: tokio::sync::broadcast::Sender<Vec<TaskInfo>>,
    /// One `()` per progress report of a running task (`TaskProgress`).
    progress: tokio::sync::broadcast::Sender<()>,
}

impl Default for TaskUpdates {
    fn default() -> Self {
        Self {
            transitions: tokio::sync::broadcast::channel(TASK_TRANSITIONS_CAPACITY).0,
            progress: tokio::sync::broadcast::channel(TASK_PROGRESS_CAPACITY).0,
        }
    }
}

impl std::fmt::Debug for FerrofinTaskManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = lock(&self.tasks).len();
        // ponytail: task count only; the registration map isn't Debug.
        f.debug_struct("FerrofinTaskManager")
            .field("task_count", &count)
            .finish_non_exhaustive()
    }
}

/// Locks a mutex, recovering the guard from a poisoned lock (a prior panic
/// while holding it) — the maps stay consistent either way.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Serializes `value` to `path` **atomically** (temp file + rename), creating
/// the parent directory, and logs a warning on failure.
///
/// Persisting registry state is best-effort: a read-only config or data
/// directory must never fail a task run. The rename matters because one file
/// holds every task's state (upstream keeps one small file per task, so a torn
/// write there costs one task) — a half-written file would take the whole map
/// down with it.
///
/// Callers must hold the lock guarding `value` across this call, so concurrent
/// writers cannot lose each other's updates.
///
/// A failure is logged and returned, so a caller whose success depends on the
/// file (a trigger save) can refuse to report it.
fn write_store<T: serde::Serialize>(
    path: &std::path::Path,
    value: &T,
    store: &str,
) -> Result<(), String> {
    let bytes = match serde_json::to_vec_pretty(value) {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(store, error = %e, "failed to serialize task store");
            return Err(e.to_string());
        }
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // One fixed temp name per store: writers are serialized by the caller's
    // lock, and the two stores live in different directories. A crash between
    // the write and the rename leaves a stale `.tmp` behind, overwritten by the
    // next save.
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = write_synced(&tmp, &bytes) {
        tracing::warn!(store, path = %tmp.display(), error = %e, "failed to persist task store");
        return Err(e.to_string());
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        tracing::warn!(store, path = %path.display(), error = %e, "failed to persist task store");
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// Writes `bytes` to `path` and flushes them to the device, so the rename that
/// follows publishes a complete file rather than a possibly empty one.
fn write_synced(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Task keys Ferrofin once registered under another name: `(old, new, new
/// name)`. A store entry under the old key is adopted by the new one, so a
/// rename keeps a task's saved schedule and history.
const RENAMED_TASK_KEYS: &[(&str, &str, &str)] = &[(
    "IntroSkipper.Detect",
    "IntroSkipperDetectSegmentsTask",
    "Detect and Analyze Media Segments",
)];

/// Moves `map`'s entries under a renamed task's old key to its new one
/// (unless the new one has its own); `adopt` relabels a moved value with the
/// new key and name.
fn adopt_renamed_keys<T>(map: &mut HashMap<String, T>, adopt: impl Fn(&mut T, &str, &str)) {
    for (old, new, name) in RENAMED_TASK_KEYS {
        if let Some(mut value) = map.remove(*old)
            && !map.contains_key(*new)
        {
            adopt(&mut value, new, name);
            map.insert((*new).to_owned(), value);
        }
    }
}

/// Reads a JSON store written by [`write_store`] (or an adopted Jellyfin's
/// per-task file), returning `T::default()` when the file does not exist (a
/// first boot) or is empty, and warning — loudly, as upstream's
/// `Error deserializing {File}` does — when it exists but cannot be parsed, so
/// a corrupt store is never mistaken for "nothing has run yet".
fn read_store<T: serde::de::DeserializeOwned + Default>(path: &std::path::Path, store: &str) -> T {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(e) => {
            tracing::warn!(store, path = %path.display(), error = %e, "failed to read task store");
            return T::default();
        }
    };
    if bytes.is_empty() {
        return T::default();
    }
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        tracing::warn!(
            store,
            path = %path.display(),
            error = %e,
            "failed to parse task store; starting empty"
        );
        T::default()
    })
}

/// Reads an adopted Jellyfin's per-task file `{dir}/{new Guid(Id)}.js` for
/// the task whose wire id is `id`, as [`read_store`] does; `T::default()` when
/// `dir` is unset.
fn read_jellyfin_task_file<T: serde::de::DeserializeOwned + Default>(
    dir: &Mutex<Option<PathBuf>>,
    id: &str,
    store: &str,
) -> T {
    let Some(dir) = lock(dir).clone() else {
        return T::default();
    };
    // `new Guid(Id)`: the 32-digit id in its dashed form.
    let Ok(guid) = uuid::Uuid::parse_str(id) else {
        return T::default();
    };
    read_store(&dir.join(format!("{}.js", guid.hyphenated())), store)
}

/// A trigger no `ITaskTrigger` exists for: C#'s `GetTrigger` throws for an
/// unnamed trigger type, and a weekly trigger with an impossible weekday
/// fails while computing its next date.
fn unusable_trigger(trigger: &TaskTriggerInfo) -> bool {
    matches!(trigger.type_, TaskTriggerInfoType::Unrecognized(_))
        || (trigger.type_ == TaskTriggerInfoType::WeeklyTrigger
            && matches!(trigger.day_of_week, Some(DayOfWeek::Unrecognized(_))))
}

/// A trigger without the field its type needs, for which `GetTrigger` also
/// throws an `ArgumentException`: a daily or weekly trigger with no
/// `TimeOfDayTicks`, a weekly one with no `DayOfWeek`, an interval one with no
/// `IntervalTicks`. Refused when saved; an adopted file's is kept and never
/// fires (`ADOPTED_TRIGGER_FILE_DIVERGENCE` in the API's parity record).
fn incomplete_trigger(trigger: &TaskTriggerInfo) -> bool {
    match trigger.type_ {
        TaskTriggerInfoType::DailyTrigger => trigger.time_of_day_ticks.is_none(),
        TaskTriggerInfoType::WeeklyTrigger => {
            trigger.time_of_day_ticks.is_none() || trigger.day_of_week.is_none()
        }
        TaskTriggerInfoType::IntervalTrigger => trigger.interval_ticks.is_none(),
        TaskTriggerInfoType::StartupTrigger | TaskTriggerInfoType::Unrecognized(_) => false,
    }
}

impl FerrofinTaskManager {
    /// Captures transitions while holding the registry lock. A short task's
    /// start must survive even when it finishes before the socket reads it.
    fn publish_snapshot(&self, tasks: &HashMap<String, Registration>) {
        if self.updates.transitions.receiver_count() == 0 {
            return;
        }
        let _ = self.updates.transitions.send(self.snapshot(tasks));
    }

    /// Every registered task, ordered by name, in the ambient UI culture.
    fn snapshot(&self, tasks: &HashMap<String, Registration>) -> Vec<TaskInfo> {
        let localization = self.localizer();
        let mut snapshot: Vec<_> = tasks
            .values()
            .map(|reg| reg.to_info(localization.as_ref()))
            .collect();
        sort_by_name(&mut snapshot);
        snapshot
    }

    /// The attached localizer, or the embedded dictionaries with an `en-US`
    /// server culture when none is.
    fn localizer(&self) -> Arc<dyn LocalizationManager> {
        lock(&self.localization).clone().unwrap_or_else(|| {
            Arc::new(crate::localization_manager::LocalizationManager::default())
        })
    }

    /// Creates an empty task registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes each run take the `task:<key>` lease in `db` first (PostgreSQL): a
    /// trigger that loses the lease on another pod is a no-op (HA-05). Without
    /// it the registry runs in-process only.
    #[must_use]
    pub fn with_cluster(mut self, db: Database) -> Self {
        self.instance = crate::ha_leases::instance_id();
        *lock(&self.cluster) = Some(db);
        self
    }

    /// Like [`with_cluster`](Self::with_cluster), with an explicit owner id:
    /// two managers in one process can then act as two pods (tests).
    #[must_use]
    pub fn with_cluster_instance(mut self, db: Database, instance: &str) -> Self {
        instance.clone_into(&mut self.instance);
        *lock(&self.cluster) = Some(db);
        self
    }

    /// The cluster database, when one is configured.
    fn cluster_db(&self) -> Option<Database> {
        lock(&self.cluster).clone()
    }

    /// Puts a claimed task back to idle without recording a result: its run
    /// lost the cluster lease, so it did nothing.
    fn abandon(&self, key: &str, run: &TaskProgress) {
        let mut guard = lock(&self.tasks);
        let Some(reg) = guard.get_mut(key).filter(|reg| reg.is_live(run)) else {
            return;
        };
        reg.state = TaskState::Idle;
        reg.run = None;
        reg.started_at = None;
        reg.run_max_ticks = None;
        self.publish_snapshot(&guard);
        drop(guard);
        self.drain_busy_queue();
    }

    /// Points the registry at its trigger-override store, loading any
    /// previously persisted overrides (applied as tasks register).
    ///
    /// Call before [`register`](Self::register). A missing file is treated as
    /// empty (first boot); an unparseable one is warned about and treated as
    /// empty, rather than silently resetting every configured schedule. A task
    /// this store has no override for falls back to an adopted Jellyfin's own
    /// file (see [`set_jellyfin_config_path`](Self::set_jellyfin_config_path)).
    pub fn set_trigger_store(&self, path: PathBuf) {
        let mut overrides: HashMap<String, Vec<TaskTriggerInfo>> =
            read_store(&path, "task triggers");
        adopt_renamed_keys(&mut overrides, |_, _, _| {});
        *lock(&self.stored_overrides) = overrides;
        *lock(&self.store_path) = Some(path);
    }

    /// Persists the current trigger overrides to the store, if one is set.
    ///
    /// The map's lock is held across the write so two concurrent savers cannot
    /// lose each other's update (or interleave two truncating writes into
    /// invalid JSON).
    ///
    /// The key's triggers join the stored map only once the write succeeds, so
    /// a failed save leaves both the file and the in-memory overrides as they
    /// were (`ScheduledTaskWorker.Triggers` saves before it assigns).
    fn persist_overrides(&self, key: &str, triggers: &[TaskTriggerInfo]) -> Result<(), String> {
        let path = lock(&self.store_path).clone();
        let mut overrides = lock(&self.stored_overrides);
        let mut next = overrides.clone();
        next.insert(key.to_owned(), triggers.to_vec());
        if let Some(path) = path {
            write_store(&path, &next, "task triggers")?;
        }
        *overrides = next;
        Ok(())
    }

    /// Points the registry at its run-history store, loading any previously
    /// persisted last results (applied as tasks register).
    ///
    /// Call before [`register`](Self::register). A missing file is treated as
    /// empty (first boot); an unparseable one is warned about and treated as
    /// empty. Port of upstream's per-task history file
    /// (`{DataPath}/ScheduledTasks/{id}.js`, read back into
    /// `ScheduledTaskWorker.LastExecutionResult`); one file for the whole map
    /// is equivalent and simpler, matching the trigger store next to it. A
    /// task this store has no result for falls back to an adopted Jellyfin's
    /// own file (see [`set_jellyfin_data_path`](Self::set_jellyfin_data_path)).
    pub fn set_result_store(&self, path: PathBuf) {
        let mut results: HashMap<String, TaskResult> = read_store(&path, "task history");
        adopt_renamed_keys(&mut results, |result, key, name| {
            result.key = Some(key.to_owned());
            result.name = Some(name.to_owned());
        });
        *lock(&self.stored_results) = results;
        *lock(&self.result_store_path) = Some(path);
    }

    /// Points the registry at the server's `DataPath`, where an adopted
    /// Jellyfin kept each task's last run in `ScheduledTasks/{id}.js`.
    ///
    /// Call before [`register`](Self::register). A task the history store has
    /// no result for answers that file's as its `LastExecutionResult`, until
    /// it runs here: upstream's getter reads
    /// `{DataPath}/ScheduledTasks/{new Guid(Id)}.js` once, skipping an empty
    /// or malformed file. The file is only read, never written: adoption is
    /// one-way and Jellyfin's files stay as they are. The result is only
    /// shown: interval triggers treat the task as never run here, so an
    /// adopted install keeps the first-run spread (see
    /// `FIRST_RUN_SPREAD_MINUTES`).
    pub fn set_jellyfin_data_path(&self, data_path: &std::path::Path) {
        *lock(&self.jellyfin_history_dir) = Some(data_path.join("ScheduledTasks"));
    }

    /// Points the registry at the server's `ConfigurationDirectoryPath`, where
    /// an adopted Jellyfin kept the triggers its dashboard saved for a task in
    /// `ScheduledTasks/{id}.js`.
    ///
    /// Call before [`register`](Self::register). A task the trigger store has
    /// no override for takes that file's triggers, until triggers are saved
    /// here: upstream's `LoadTriggerSettings` reads
    /// `{ConfigurationDirectoryPath}/ScheduledTasks/{new Guid(Id)}.js`, drops
    /// its `null` entries, and falls back to the task's defaults when there is
    /// no file or it holds `null`. The file is only read, never written.
    pub fn set_jellyfin_config_path(&self, config_path: &std::path::Path) {
        *lock(&self.jellyfin_triggers_dir) = Some(config_path.join("ScheduledTasks"));
    }

    /// The triggers an adopted Jellyfin saved for the task `key`, whose wire
    /// id is `id`, or `None` for the task's defaults.
    ///
    /// A file Ferrofin cannot use, malformed or naming a trigger type or
    /// weekday no trigger has, is skipped with a warning: upstream's read
    /// throws there and Jellyfin does not start.
    fn jellyfin_triggers(&self, key: &str, id: &str) -> Option<Vec<TaskTriggerInfo>> {
        let saved: Option<Vec<Option<TaskTriggerInfo>>> =
            read_jellyfin_task_file(&self.jellyfin_triggers_dir, id, "Jellyfin task triggers");
        let triggers: Vec<TaskTriggerInfo> = saved?.into_iter().flatten().collect();
        if triggers.iter().any(unusable_trigger) {
            tracing::warn!(
                task = key,
                "an adopted Jellyfin trigger file names an unknown trigger type or weekday; \
                 using the task's default triggers"
            );
            return None;
        }
        Some(triggers)
    }

    /// Records a task's last run outcome in the history store and persists it,
    /// if one is set.
    ///
    /// Blocking serialize + write of a few KB, called once per finished run
    /// (upstream's write is synchronous too). The map's lock is held across
    /// the write — see [`persist_overrides`](Self::persist_overrides).
    fn persist_result(&self, key: &str, result: &TaskResult) {
        let Some(path) = lock(&self.result_store_path).clone() else {
            return;
        };
        let mut results = lock(&self.stored_results);
        results.insert(key.to_owned(), result.clone());
        // Already logged; a history write never fails the run it describes.
        let _ = write_store(&path, &*results, "task history");
    }

    /// Registers a task, replacing any existing task with the same key.
    ///
    /// Mirrors the C# `AddTasks`: the new registration starts
    /// [`Idle`](TaskState::Idle), picking up any persisted trigger override
    /// **and** last run result for its key (else an adopted Jellyfin's, see
    /// [`set_jellyfin_config_path`](Self::set_jellyfin_config_path) and
    /// [`set_jellyfin_data_path`](Self::set_jellyfin_data_path)). If the
    /// scheduler is already running and the task has a `StartupTrigger`, that
    /// trigger fires here —
    /// upstream arms a task's triggers when its worker is constructed, so a
    /// task registered late (after
    /// [`start_scheduler`](Self::start_scheduler)) must not silently lose its
    /// startup run.
    pub fn register(&self, task: Arc<dyn ScheduledTask>) {
        let key = task.key().to_string();
        let id = ferrofin_traits::tasks::task_id_for_key(&key);
        let stored_triggers = lock(&self.stored_overrides).get(&key).cloned();
        let triggers_override = stored_triggers.or_else(|| self.jellyfin_triggers(&key, &id));
        let last_result = lock(&self.stored_results).get(&key).cloned();
        let adopted_result = if last_result.is_none() {
            read_jellyfin_task_file(&self.jellyfin_history_dir, &id, "Jellyfin task history")
        } else {
            None
        };
        let mut registration = Registration {
            id,
            task,
            state: TaskState::Idle,
            last_result,
            adopted_result,
            triggers_override,
            progress: TaskProgress::default(),
            run: None,
            started_at: None,
            run_max_ticks: None,
            trigger_fires: HashMap::new(),
            triggers_since: None,
            startup_fired: false,
        };
        // Insert, and decide whether to fire, under the *same* `tasks` guard
        // `start_scheduler`'s startup snapshot takes — and record the decision
        // on the registration itself, so each key's startup trigger fires
        // exactly once per process even if the key is re-registered.
        let fire_startup = {
            let mut guard = lock(&self.tasks);
            registration.startup_fired = guard.get(&key).is_some_and(|r| r.startup_fired);
            let fire = self.scheduler_started.load(Ordering::Acquire)
                && registration.has_startup_trigger()
                && !registration.startup_fired;
            registration.startup_fired |= fire;
            guard.insert(key.clone(), registration);
            fire
        };
        if !fire_startup {
            return;
        }
        let startup_max_ticks = lock(&self.tasks)
            .get(&key)
            .and_then(Registration::startup_max_runtime);
        // Late registration: the scheduler's one startup sweep has already run,
        // so fire this task's startup trigger now — after upstream's grace
        // period (`StartupTrigger.Start` awaits `DelayMs` first).
        if tokio::runtime::Handle::try_current().is_err() {
            // No runtime to spawn the delayed run on (`register` is also called
            // from sync code, e.g. tests): nothing fires, and saying so keeps
            // "why didn't my task run at startup?" answerable.
            tracing::debug!(task = key, "no tokio runtime; startup trigger not fired");
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(STARTUP_TRIGGER_DELAY).await;
            match this.queue_with_trigger(&key, "startup", startup_max_ticks) {
                Ok(()) => {}
                // Benign: something (an admin pressing Run) started the task
                // inside the grace window, so the startup run is redundant.
                Err(ServiceError::InvalidInput(e)) => {
                    tracing::debug!(task = key, reason = %e, "startup trigger skipped");
                }
                Err(e) => {
                    tracing::warn!(task = key, error = %e, "startup trigger failed to queue");
                }
            }
        });
    }

    /// Lists every registered task as a wire [`TaskInfo`] (hidden tasks
    /// included), ordered by display name.
    ///
    /// The order is C#'s: `ScheduledTasksController.GetTasks` and
    /// `ScheduledTasksWebSocketListener.GetDataToSend` both enumerate
    /// `_taskManager.ScheduledTasks.OrderBy(o => o.Name)`. It is the wire order
    /// every client sees, so sorting by key instead is observable.
    #[must_use]
    pub fn list(&self) -> Vec<TaskInfo> {
        self.list_filtered(None, None)
    }

    /// Lists the registered tasks the `isHidden`/`isEnabled` filters keep.
    ///
    /// Port of the loop in `ScheduledTasksController.GetTasks`: the filters are
    /// applied **only** to tasks implementing `IConfigurableScheduledTask`; a
    /// non-configurable task is yielded unconditionally. Ordered by name, as C#
    /// orders before filtering.
    #[must_use]
    pub fn list_filtered(
        &self,
        is_hidden: Option<bool>,
        is_enabled: Option<bool>,
    ) -> Vec<TaskInfo> {
        let localization = self.localizer();
        let guard = lock(&self.tasks);
        let mut infos: Vec<TaskInfo> = guard
            .values()
            .filter(|reg| {
                if !reg.task.is_configurable() {
                    return true;
                }
                is_hidden.is_none_or(|want| want == reg.task.is_hidden())
                    && is_enabled.is_none_or(|want| want == reg.task.is_enabled())
            })
            .map(|reg| reg.to_info(localization.as_ref()))
            .collect();
        drop(guard);
        sort_by_name(&mut infos);
        infos
    }

    /// Gets a single task's info by key, if registered.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<TaskInfo> {
        let localization = self.localizer();
        lock(&self.tasks)
            .get(key)
            .map(|reg| reg.to_info(localization.as_ref()))
    }

    /// Resolves a wire task id (`ScheduledTaskWorker.Id`) to the registry key.
    ///
    /// The C# controller looks a task up by `Id` alone —
    /// `_taskManager.ScheduledTasks.FirstOrDefault(i => string.Equals(i.Id,
    /// taskId, StringComparison.OrdinalIgnoreCase))` — so the comparison is
    /// case-insensitive and a *key* is deliberately not accepted here: Jellyfin
    /// 404s on one, and a route that answered both would be a divergence a
    /// client could see.
    #[must_use]
    fn key_for_id(&self, task_id: &str) -> Option<String> {
        lock(&self.tasks)
            .iter()
            .find_map(|(key, reg)| reg.id.eq_ignore_ascii_case(task_id).then(|| key.clone()))
    }

    /// The wire id of the task registered under `key`.
    ///
    /// Reads the memoised [`Registration::id`], falling back to the derivation
    /// for a key that is no longer registered (a run that finished after the
    /// task was replaced).
    #[must_use]
    fn id_for_key(&self, key: &str) -> String {
        lock(&self.tasks).get(key).map_or_else(
            || ferrofin_traits::tasks::task_id_for_key(key),
            |reg| reg.id.clone(),
        )
    }

    /// [`key_for_id`](Self::key_for_id), with the C# `NotFound` for a miss.
    fn resolve_id(&self, task_id: &str) -> Result<String, ServiceError> {
        self.key_for_id(task_id)
            .ok_or_else(|| ServiceError::not_found(format!("scheduled task {task_id}")))
    }

    /// Attaches the domain-event seam so run outcomes are published as
    /// `TaskCompleted` events (→ the `ScheduledTaskEnded` client push).
    pub fn set_event_manager(&self, events: Arc<dyn ferrofin_traits::events::EventManager>) {
        *lock(&self.events) = Some(events);
    }

    /// Attaches the activity-log seam so failed runs surface in the
    /// dashboard's activity feed.
    pub fn set_activity_manager(
        &self,
        activity: Arc<dyn ferrofin_traits::activity::ActivityManager>,
    ) {
        *lock(&self.activity) = Some(activity);
    }

    /// Attaches the localizer the core tasks' names, descriptions and
    /// categories are shown through, so the server's live `UICulture` applies
    /// outside a request.
    pub fn set_localization_manager(
        &self,
        localization: Arc<dyn ferrofin_traits::localization::LocalizationManager>,
    ) {
        *lock(&self.localization) = Some(localization);
    }

    /// Writes the `TaskFailed` activity entry for a failed run (best-effort,
    /// spawned — recording never blocks on the write). Only `Failed` outcomes
    /// are logged, matching upstream's `TaskCompletedLogger`, whose text is in
    /// the server UI culture: the task's name, the run's length, and the error
    /// with its details on the next line.
    fn log_failed_task(&self, result: &TaskResult) {
        if result.status != TaskCompletionStatus::Failed {
            return;
        }
        let Some(activity) = lock(&self.activity).clone() else {
            return;
        };
        let localization = self.localizer();
        let running_time = user_friendly_duration(result.end_time_utc - result.start_time_utc);
        // `string.Join(Environment.NewLine, vals)` of the non-empty messages.
        let overview = [&result.error_message, &result.long_error_message]
            .into_iter()
            .filter_map(|message| message.as_deref().filter(|m| !m.is_empty()))
            .collect::<Vec<_>>()
            .join("\n");
        let entry = ferrofin_traits::activity::ActivityLogCreate {
            name: localization.format_server_localized(
                "ScheduledTaskFailedWithName",
                &[result.name.as_deref().unwrap_or_default()],
            ),
            type_: "TaskFailed".to_owned(),
            severity: ferrofin_model::activity::LogLevel::Error,
            overview: Some(overview),
            short_overview: Some(
                localization.format_server_localized("LabelRunningTimeValue", &[&running_time]),
            ),
            ..Default::default()
        };
        let task = result.key.clone().unwrap_or_default();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(error) = activity.create_entry(entry).await {
                    tracing::warn!(task, %error, "could not record the failed task in the activity log");
                }
            });
        }
    }

    /// Publishes a finished run's [`TaskResult`] as a `TaskCompleted` event
    /// (best-effort, on a spawned task — outcome recording never blocks on
    /// delivery). No-op without an event seam or outside a tokio runtime.
    fn publish_task_completed(&self, result: &TaskResult) {
        let Some(events) = lock(&self.events).clone() else {
            return;
        };
        let Ok(payload) = serde_json::to_string(result) else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = events.publish("TaskCompleted", &payload).await;
            });
        }
    }

    /// Records the outcome of `run` and returns the task to
    /// [`Idle`](TaskState::Idle), if `run` is still the task's live run.
    ///
    /// A run asked to stop records its own result here, as upstream's
    /// `ExecuteInternal` does once `ExecuteAsync` returns. A run the shutdown
    /// aborted can still get here (an abort cannot stop a run that does not
    /// yield again): [`stop_run`](Self::stop_run) has recorded it already.
    /// Like `stop_run`, the state changes under the lock before the result is
    /// published and saved, so a run is ended once.
    fn record_result(&self, key: &str, run: &TaskProgress, result: &TaskResult, drain: bool) {
        let mut guard = lock(&self.tasks);
        let Some(reg) = guard.get_mut(key).filter(|reg| reg.is_live(run)) else {
            tracing::debug!(
                task = key,
                "run is no longer the task's live run; its result is dropped"
            );
            return;
        };
        reg.state = TaskState::Idle;
        reg.last_result = Some(result.clone());
        reg.run = None;
        reg.started_at = None;
        reg.run_max_ticks = None;
        self.publish_snapshot(&guard);
        drop(guard);
        self.publish_task_completed(result);
        self.log_failed_task(result);
        self.persist_result(key, result);
        if drain {
            self.drain_busy_queue();
        }
    }

    /// `TaskManager.QueueScheduledTask`: starts the task when it is idle,
    /// otherwise remembers the request and starts it once the current run ends
    /// (`ExecuteQueuedTasks`).
    ///
    /// # Errors
    ///
    /// [`ServiceError::NotFound`] when no task has that key.
    fn queue_scheduled(
        &self,
        key: &str,
        trigger: &'static str,
        max_runtime_ticks: Option<i64>,
    ) -> Result<(), ServiceError> {
        let mut queue = lock(&self.busy_queue);
        let state = lock(&self.tasks)
            .get(key)
            .map(|reg| reg.state)
            .ok_or_else(|| ServiceError::not_found(format!("scheduled task {key}")))?;
        if state == TaskState::Idle {
            return self.queue_with_trigger(key, trigger, max_runtime_ticks);
        }
        queue.push_back((key.to_owned(), trigger, max_runtime_ticks));
        Ok(())
    }

    /// `TaskManager.ExecuteQueuedTasks`, run where a run completes: takes every
    /// remembered request, keeps the first for each task (a later request
    /// from another trigger takes a library change's place), and starts
    /// those tasks that are idle. It runs in the completing worker's context, so a
    /// started run inherits that worker's culture scope like upstream's.
    ///
    /// A request for a task that is still busy stays queued for the end of
    /// the run holding it, which drains again. Upstream drops it, which loses
    /// it whenever this drain is not that run's: another task's run ended, or
    /// a newer run took the task between the finished run going Idle and this
    /// drain (a Live TV write's guide refresh, a library change's scan).
    fn drain_busy_queue(&self) {
        let mut queue = lock(&self.busy_queue);
        // Nothing starts after a shutdown; dropped here, its refusals stay out of the log.
        if self.shut_down.load(Ordering::Acquire) {
            queue.clear();
            return;
        }
        let mut requests: Vec<QueuedRun> = Vec::new();
        while let Some(request) = queue.pop_front() {
            match requests.iter_mut().find(|(key, ..)| *key == request.0) {
                None => requests.push(request),
                // A library change's run scans only what library changes
                // asked for, so it never stands in for another trigger's run,
                // which scans every library and takes those changes with it.
                Some(kept) if kept.1 == LIBRARY_CHANGE_TRIGGER => *kept = request,
                Some(_) => {}
            }
        }
        for (key, trigger, max_runtime_ticks) in requests {
            let state = lock(&self.tasks).get(&key).map(|reg| reg.state);
            match state {
                Some(TaskState::Idle) => {
                    if let Err(error) = self.queue_with_trigger(&key, trigger, max_runtime_ticks) {
                        tracing::warn!(task = key, %error, "queued task failed to start");
                    }
                }
                Some(_) => queue.push_back((key, trigger, max_runtime_ticks)),
                None => {}
            }
        }
    }

    /// Runs the named task now, to completion, recording the outcome.
    ///
    /// This is the foreground `Execute` path. A failing task body is recorded
    /// as a [`TaskCompletionStatus::Failed`] result *and* propagated to the
    /// caller; so is a body that panics, whose panic does not reach the caller.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if no task has that key,
    /// [`ServiceError::InvalidInput`] if it is already running (mirroring the C#
    /// guard that only queues an `Idle` task), whatever error the task body
    /// itself returns, or [`ServiceError::Backend`] naming the panic when the
    /// body panics.
    #[cfg(test)]
    pub async fn run_now(&self, key: &str) -> Result<(), ServiceError> {
        let (task, progress) = self.claim(key, None)?;
        let start = Utc::now();
        let (outcome, panicked_at) = execute_contained(task.as_ref(), &progress).await;
        self.finish(key, &task, start, &outcome, panicked_at, &progress);
        outcome
    }

    /// Starts the named task in the background, returning as soon as it is
    /// [`Running`](TaskState::Running).
    ///
    /// Port of `TaskManager.Execute`, the `StartTask` HTTP path's: it starts an
    /// idle task and refuses a running one (the scheduler's trigger path
    /// queues behind a running task instead). The caller gets an immediate
    /// answer while the task runs to completion on a spawned tokio task — so the dashboard
    /// sees the `Running` state (and live progress) for the task's real
    /// duration. Failures are recorded on the task's last result (they have no
    /// caller to propagate to).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if no task has that key, or
    /// [`ServiceError::InvalidInput`] if it is already running.
    pub fn queue(&self, key: &str) -> Result<(), ServiceError> {
        // The public entry is the API/StartTask path; internal callers
        // (startup / scheduler) use `queue_with_trigger` with their own tag.
        self.queue_with_trigger(key, "api", None)
    }

    /// `LibraryManager.QueueLibraryScan`: queues the "Scan Media Library"
    /// task for a library change, which starts it now or, while it runs,
    /// once that run ends. The run scans what the library changes asked for
    /// ([`RefreshLibraryTask`]).
    ///
    /// # Errors
    ///
    /// As [`queue`](Self::queue), except that a running task queues the run.
    pub(crate) fn queue_library_change(&self) -> Result<(), ServiceError> {
        self.queue_scheduled(RefreshLibraryTask::KEY, LIBRARY_CHANGE_TRIGGER, None)
    }

    /// [`queue`](Self::queue) with an explicit `trigger` tag recorded on the
    /// run's root span (`api` / `schedule` / `startup` / `library_change`).
    ///
    /// The run gets its **own** root span (never parented under a request — a
    /// background unit of work per RULES_LOGGING); `.instrument()` makes the
    /// spawned future carry it, since a span created before `spawn` does not
    /// follow the task by itself.
    #[allow(clippy::too_many_lines)] // lease acquire, run, loss check, result, release
    fn queue_with_trigger(
        &self,
        key: &str,
        trigger: &'static str,
        max_runtime_ticks: Option<i64>,
    ) -> Result<(), ServiceError> {
        let (task, progress) = self.claim(key, max_runtime_ticks)?;
        let progress = progress.with_trigger(trigger);
        let run = progress.clone();
        let this = self.clone();
        let key_owned = key.to_owned();
        let start = Utc::now();
        let span = tracing::info_span!(
            parent: None,
            "scheduled_task",
            task = %key_owned,
            trigger,
            outcome = tracing::field::Empty,
        );
        let handle = tokio::spawn(ferrofin_util::current_culture::scope(
            ferrofin_util::current_culture::capture(),
            async move {
                let mut lease = match this.cluster_db() {
                    None => None,
                    Some(db) => {
                        match crate::ha_leases::HeldLease::acquire(
                            &db,
                            &format!("task:{key_owned}"),
                            &this.instance,
                        )
                        .await
                        {
                            Ok(Some(mut lease)) => {
                                lease.start_renewal();
                                Some(lease)
                            }
                            Ok(None) => {
                                tracing::debug!(
                                    task = %key_owned,
                                    "another pod holds the task lease; the trigger is a no-op"
                                );
                                this.abandon(&key_owned, &progress);
                                return;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    task = %key_owned,
                                    %err,
                                    "task lease failed; the trigger is a no-op"
                                );
                                this.abandon(&key_owned, &progress);
                                return;
                            }
                        }
                    }
                };
                let started = std::time::Instant::now();
                tracing::info!("scheduled task started");
                // If the lease is lost mid-run, stop the task (fail closed):
                // another pod may take the task over after its TTL.
                let (outcome, panicked_at, lease_lost) = if let Some(held) = lease.as_ref() {
                    tokio::select! {
                        result = execute_contained(task.as_ref(), &progress) => {
                            (result.0, result.1, held.lost())
                        }
                        () = held.wait_lost() => {
                            progress.cancel_token().cancel();
                            (Err(ServiceError::backend("the scheduled task lost its cluster lease")), None, true)
                        }
                    }
                } else {
                    let (outcome, panicked_at) =
                        execute_contained(task.as_ref(), &progress).await;
                    (outcome, panicked_at, false)
                };
                if lease_lost {
                    tracing::warn!(
                        task = %key_owned,
                        "scheduled task lost its cluster lease; its run is discarded"
                    );
                    if let Some(lease) = lease.as_mut() {
                        lease.release().await;
                    }
                    this.abandon(&key_owned, &progress);
                    return;
                }
                let elapsed_ms = started.elapsed().as_millis();
                let result = match &outcome {
                    Ok(()) if progress.was_stopped() => "cancelled",
                    Ok(()) => "completed",
                    Err(_) => "failed",
                };
                tracing::Span::current().record("outcome", result);
                match &outcome {
                    Ok(()) => tracing::info!(elapsed_ms, outcome = result, "scheduled task finished"),
                    // Logged exactly once, here, at the background task's top level.
                    Err(e) => {
                        tracing::error!(elapsed_ms, outcome = result, error = %e, "scheduled task failed");
                    }
                }
                // The last-run result is written while the lease is still
                // held; release before draining the next queued run.
                this.finish_with_drain(
                    &key_owned,
                    &task,
                    start,
                    &outcome,
                    panicked_at,
                    &progress,
                    false,
                );
                if let Some(lease) = lease.as_mut() {
                    lease.release().await;
                }
                this.drain_busy_queue();
            }
            .instrument(span),
        ));
        self.track_run(key, &run, handle);
        Ok(())
    }

    /// Keeps `handle` as the task's run handle while `run` is still its live
    /// run. Otherwise the run either finished (aborting it is a no-op) or the
    /// registry shut down between `claim` and its handle being stored, and a
    /// newer run may own the task: the handle is aborted so the run cannot
    /// outlive that.
    fn track_run(&self, key: &str, run: &TaskProgress, handle: tokio::task::JoinHandle<()>) {
        match lock(&self.tasks).get_mut(key) {
            Some(reg) if reg.is_live(run) => reg.run = Some(handle),
            _ => handle.abort(),
        }
    }

    /// Validates that `key` is registered and idle, flips it to
    /// [`Running`](TaskState::Running), and returns its task handle plus a
    /// fresh progress handle.
    fn claim(
        &self,
        key: &str,
        max_runtime_ticks: Option<i64>,
    ) -> Result<(Arc<dyn ScheduledTask>, TaskProgress), ServiceError> {
        let mut guard = lock(&self.tasks);
        let reg = guard
            .get_mut(key)
            .ok_or_else(|| ServiceError::not_found(format!("scheduled task {key}")))?;
        // A run that is stopping still holds the task (upstream's
        // `CurrentCancellationTokenSource` is set until it returns). This is
        // `claim`'s only `InvalidInput`: `start_task` answers it as success.
        if reg.state != TaskState::Idle {
            return Err(ServiceError::invalid_input(format!(
                "scheduled task {key} is already running"
            )));
        }
        if self.shut_down.load(Ordering::Acquire) {
            return Err(ServiceError::unavailable(format!(
                "scheduled task {key} cannot start: the server is shutting down"
            )));
        }
        reg.state = TaskState::Running;
        reg.progress = TaskProgress::for_run(self.updates.progress.clone());
        reg.started_at = Some(Utc::now());
        reg.run_max_ticks = max_runtime_ticks;
        let claimed = (Arc::clone(&reg.task), reg.progress.clone());
        self.publish_snapshot(&guard);
        Ok(claimed)
    }

    /// Records a finished run's outcome and returns the task to
    /// [`Idle`](TaskState::Idle), unless the run was stopped already (see
    /// [`record_result`](Self::record_result)). `start` is when the run was
    /// claimed; `panicked_at` is where a body that panicked did.
    #[cfg(test)]
    fn finish(
        &self,
        key: &str,
        task: &Arc<dyn ScheduledTask>,
        start: chrono::DateTime<Utc>,
        outcome: &Result<(), ServiceError>,
        panicked_at: Option<String>,
        progress: &TaskProgress,
    ) {
        self.finish_with_drain(key, task, start, outcome, panicked_at, progress, true);
    }

    /// [`finish`](Self::finish), optionally without draining the queue: the
    /// cluster-lease path keeps its lease through result persistence and only
    /// releases and drains afterwards, so the next owner cannot start beside
    /// this pod's last-run write.
    #[allow(clippy::too_many_arguments)]
    fn finish_with_drain(
        &self,
        key: &str,
        task: &Arc<dyn ScheduledTask>,
        start: chrono::DateTime<Utc>,
        outcome: &Result<(), ServiceError>,
        panicked_at: Option<String>,
        progress: &TaskProgress,
        drain: bool,
    ) {
        let (status, error_message, long_error_message) = match outcome {
            Ok(()) if progress.was_stopped() => (TaskCompletionStatus::Cancelled, None, None),
            Ok(()) => (TaskCompletionStatus::Completed, None, None),
            Err(e) => (
                TaskCompletionStatus::Failed,
                Some(e.to_string()),
                panicked_at.or_else(|| cause_chain(e)),
            ),
        };
        self.record_result(
            key,
            progress,
            &TaskResult {
                start_time_utc: start,
                end_time_utc: Utc::now(),
                status,
                // Upstream's `ScheduledTaskWorker.Name`, read as the run ends.
                name: Some(shown(task.as_ref(), task.name(), self.localizer().as_ref())),
                key: Some(key.to_string()),
                id: Some(self.id_for_key(key)),
                error_message,
                long_error_message,
            },
            drain,
        );
    }

    /// Cancels a task: `ScheduledTaskWorker.Cancel`. A running run's token is
    /// cancelled and the task shows [`Cancelling`](TaskState::Cancelling) until
    /// the run returns, then records what it ended with:
    /// [`Cancelled`](TaskCompletionStatus::Cancelled) when its body stopped
    /// for the request ([`TaskProgress::stop_requested`]), or was dropped
    /// `STOP_WAIT` after it, otherwise its own outcome. Requests queued behind
    /// it start once it has ended. An idle or already stopping task is left
    /// as it is, where upstream's `Cancel` throws, which its Stop route
    /// answers with a 500.
    ///
    /// The manual `Cancel`/`StopTask` path.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if no task has that key.
    pub fn cancel(&self, key: &str) -> Result<(), ServiceError> {
        let mut guard = lock(&self.tasks);
        let reg = guard
            .get_mut(key)
            .ok_or_else(|| ServiceError::not_found(format!("scheduled task {key}")))?;
        if reg.request_stop() {
            tracing::info!(task = key, "cancelling scheduled task");
        }
        Ok(())
    }

    /// Ends the registry with its host: port of `TaskManager.Dispose`, which
    /// disposes each `ScheduledTaskWorker`. From here on no run starts and the
    /// scheduler fires nothing (`DisposeTriggers`); each `Running` run is
    /// aborted, its token cancelled for the work the abort cannot reach (the
    /// blocking pool), waited on for at most `SHUTDOWN_RUN_WAIT`, and recorded
    /// as [`Aborted`](TaskCompletionStatus::Aborted), which jellyfin-web shows
    /// as "Aborted by server shutdown" (upstream's `wasRunning`). A run already
    /// `Cancelling` is only waited on, so it records its own result, as
    /// upstream's does when it returns within the wait.
    ///
    /// Requests queued behind a busy task are dropped, where upstream's
    /// completion path would start them on the workers it is disposing. A run
    /// that finished on its own while being waited on keeps its own result
    /// (upstream records Aborted over it).
    pub async fn shutdown(&self) {
        type Stopping = (
            String,
            Option<tokio::task::JoinHandle<()>>,
            crate::ScanCancel,
            bool,
        );
        let running: Vec<Stopping> = {
            let mut guard = lock(&self.tasks);
            self.shut_down.store(true, Ordering::Release);
            guard
                .iter_mut()
                .filter(|(_, reg)| reg.state != TaskState::Idle)
                .map(|(key, reg)| {
                    let was_running = reg.state == TaskState::Running;
                    (
                        key.clone(),
                        reg.run.take(),
                        reg.progress.cancel_token().clone(),
                        was_running,
                    )
                })
                .collect()
        };
        // `claim` refusing is the guarantee; clearing the queue (and the
        // sweep's and the drain's early returns) keeps those refusals out of
        // the log.
        lock(&self.busy_queue).clear();
        // Every run is cancelled before any is waited on, so the runs stop
        // together rather than one wait after another. The token goes after
        // the abort, so a body does not end itself as Cancelled first.
        for (key, run, cancel, was_running) in &running {
            if !was_running {
                continue;
            }
            tracing::info!(task = key, "cancelling scheduled task for shutdown");
            if let Some(run) = run {
                run.abort();
            }
            cancel.cancel();
        }
        for (key, run, _, was_running) in running {
            // A `run_now` run belongs to its caller: there is nothing to wait on.
            if let Some(run) = run
                && tokio::time::timeout(SHUTDOWN_RUN_WAIT, run).await.is_err()
            {
                tracing::warn!(task = key, "timed out waiting for scheduled task to stop");
            }
            if was_running {
                let _ = self.stop_run(&key, TaskCompletionStatus::Aborted);
            }
        }
    }

    /// Aborts a task's spawned run, recording `status`, and returns it to
    /// [`Idle`](TaskState::Idle): the shutdown's end of a run.
    fn stop_run(&self, key: &str, status: TaskCompletionStatus) -> Result<(), ServiceError> {
        let localization = self.localizer();
        let mut guard = lock(&self.tasks);
        let reg = guard
            .get_mut(key)
            .ok_or_else(|| ServiceError::not_found(format!("scheduled task {key}")))?;
        if reg.state == TaskState::Idle {
            return Ok(());
        }
        if let Some(run) = reg.run.take() {
            run.abort();
        }
        let start = reg.started_at.take().unwrap_or_else(Utc::now);
        reg.run_max_ticks = None;
        reg.state = TaskState::Idle;
        let result = TaskResult {
            start_time_utc: start,
            end_time_utc: Utc::now(),
            status,
            name: Some(shown(
                reg.task.as_ref(),
                reg.task.name(),
                localization.as_ref(),
            )),
            key: Some(key.to_string()),
            id: Some(reg.id.clone()),
            error_message: None,
            long_error_message: None,
        };
        reg.last_result = Some(result.clone());
        self.publish_snapshot(&guard);
        drop(guard);
        self.publish_task_completed(&result);
        self.persist_result(key, &result);
        self.drain_busy_queue();
        Ok(())
    }

    /// Replaces a task's configured triggers, surfaced on its next
    /// [`TaskInfo`] read, acted on by the scheduler, and persisted to the
    /// trigger store (if one is configured).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if no task has that key,
    /// [`ServiceError::InvalidInput`] if a trigger is one upstream's
    /// `GetTrigger` cannot build (nothing is saved), or
    /// [`ServiceError::Backend`] if the save fails.
    pub fn set_triggers(
        &self,
        key: &str,
        triggers: &[TaskTriggerInfo],
    ) -> Result<(), ServiceError> {
        // `GetTrigger`'s `ArgumentException`, a 400 through upstream's
        // `ExceptionMiddleware`. Upstream saves the list first, so the file
        // it rejects is what it loads next; nothing is saved here.
        if triggers
            .iter()
            .any(|trigger| unusable_trigger(trigger) || incomplete_trigger(trigger))
        {
            return Err(ServiceError::invalid_input(
                "a trigger has no type a task trigger can be built from, or lacks the time, \
                 weekday or interval its type needs",
            ));
        }
        if !lock(&self.tasks).contains_key(key) {
            return Err(ServiceError::not_found(format!("scheduled task {key}")));
        }
        // Save first: a failed write leaves the task's triggers as they were
        // and the caller sees the failure, as upstream's `SaveTriggers` throws
        // before it assigns.
        self.persist_overrides(key, triggers).map_err(|error| {
            ServiceError::backend(format!("could not save the triggers of {key}: {error}"))
        })?;
        {
            let mut guard = lock(&self.tasks);
            let Some(reg) = guard.get_mut(key) else {
                return Err(ServiceError::not_found(format!("scheduled task {key}")));
            };
            reg.triggers_override = Some(triggers.to_vec());
            reg.trigger_fires.clear();
            // The new trigger set only ever arms *future* occurrences; without
            // this floor the cleared fire history makes an already-run daily
            // occurrence look due again on the next sweep.
            reg.triggers_since = Some(Utc::now());
        }
        Ok(())
    }

    /// Starts the background trigger scheduler, returning its join handle.
    ///
    /// Fires each registered task's `StartupTrigger`s after
    /// `STARTUP_TRIGGER_DELAY`, then evaluates daily/weekly/interval triggers
    /// every `SCHEDULER_PERIOD` and cancels runs that exceed their trigger's
    /// `max_runtime_ticks`. Call once from the composition root; a task
    /// registered afterwards fires its own startup trigger from
    /// [`register`](Self::register).
    #[must_use = "dropping the handle is fine; aborting it stops the scheduler"]
    pub fn start_scheduler(&self) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        // The snapshot and the flag are taken under one `tasks` guard, and
        // `register` inserts + reads the flag under the same one: every task
        // fires its startup trigger from exactly one of the two paths.
        let startup_keys = {
            let mut guard = lock(&self.tasks);
            let keys: Vec<(String, Option<i64>)> = guard
                .iter()
                .filter(|(_, reg)| reg.has_startup_trigger() && !reg.startup_fired)
                .map(|(k, reg)| (k.clone(), reg.startup_max_runtime()))
                .collect();
            for (key, _) in &keys {
                if let Some(reg) = guard.get_mut(key) {
                    reg.startup_fired = true;
                }
            }
            self.scheduler_started.store(true, Ordering::Release);
            keys
        };
        tokio::spawn(async move {
            let scheduler_start = Utc::now();
            // Startup triggers fire once, after upstream's grace period.
            tokio::time::sleep(STARTUP_TRIGGER_DELAY).await;
            for (key, max_ticks) in startup_keys {
                if let Err(e) = this.queue_scheduled(&key, "startup", max_ticks) {
                    tracing::warn!(task = key, error = %e, "startup trigger failed to queue");
                }
            }
            let mut tick = tokio::time::interval(SCHEDULER_PERIOD);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                this.scheduler_sweep(scheduler_start, Utc::now());
            }
        })
    }

    /// One scheduler pass: queue tasks whose triggers are due and cancel runs
    /// past their max runtime. Does nothing once the registry is shut down.
    fn scheduler_sweep(&self, scheduler_start: DateTime<Utc>, now: DateTime<Utc>) {
        let mut due: Vec<(String, Option<i64>)> = Vec::new();
        let mut overrun: Vec<String> = Vec::new();
        {
            let mut guard = lock(&self.tasks);
            if self.shut_down.load(Ordering::Acquire) {
                return;
            }
            for (key, reg) in guard.iter_mut() {
                let triggers = reg.effective_triggers();
                // Upstream's `CancelAfter(MaxRuntimeTicks)`: the run's token,
                // under the lock that found it overrun, so it is that run's.
                if reg.state == TaskState::Running
                    && let (Some(started), Some(max_ticks)) = (reg.started_at, reg.run_max_ticks)
                    && now - started >= ticks_to_chrono(max_ticks)
                    && reg.request_stop()
                {
                    overrun.push(key.clone());
                }
                let last_run_end = reg.last_result.as_ref().map(|r| r.end_time_utc);
                let triggers_since = reg.triggers_since;
                for (idx, trigger) in triggers.iter().enumerate() {
                    let last_fire = reg.trigger_fires.get(&idx).copied();
                    if trigger_due(
                        trigger,
                        key,
                        now,
                        last_fire,
                        last_run_end,
                        scheduler_start,
                        triggers_since,
                    ) {
                        reg.trigger_fires.insert(idx, now);
                        due.push((key.clone(), trigger.max_runtime_ticks));
                        break;
                    }
                }
            }
        }
        // The run records Cancelled when it stops for it, as upstream's
        // `OperationCanceledException` does; Aborted is what a shutdown
        // records ([`Self::shutdown`]).
        for key in overrun {
            tracing::warn!(
                task = key,
                "scheduled task exceeded max runtime; cancelling"
            );
        }
        for (key, max_ticks) in due {
            tracing::info!(task = key, "trigger fired; queueing scheduled task");
            if let Err(e) = self.queue_scheduled(&key, "schedule", max_ticks) {
                tracing::warn!(task = key, error = %e, "trigger failed to queue task");
            }
        }
    }
}

/// Runs a claimed task's body, turning a panic in it into a failure.
///
/// `ScheduledTaskWorker.ExecuteInternal` catches every exception the body
/// throws as `Failed`, so a body that panics ends like one that returns an
/// error: [`finish`](FerrofinTaskManager::finish) records the failure, returns
/// the task to [`Idle`](TaskState::Idle) and starts its queued triggers. The
/// catch sits inside the run, so the shutdown's abort still ends the spawned
/// task. The panic hook has already logged the panic itself, and recorded
/// where it happened ([`take_location`](ferrofin_util::panic::take_location)),
/// which is returned beside a panic's error as `panicked at <file:line:column>`.
///
/// A body still running `STOP_WAIT` after its stop was requested is dropped
/// where it stands and counts as stopped.
async fn execute_contained(
    task: &dyn ScheduledTask,
    progress: &TaskProgress,
) -> (Result<(), ServiceError>, Option<String>) {
    let body =
        futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(task.execute(progress)));
    let overdue = async {
        progress.cancel_token().cancelled().await;
        tokio::time::sleep(STOP_WAIT).await;
    };
    let outcome = tokio::select! {
        biased;
        outcome = body => outcome,
        () = overdue => {
            tracing::warn!(
                wait_ms = STOP_WAIT.as_millis(),
                "scheduled task did not stop when asked; dropping it"
            );
            progress.stopped();
            Ok(Ok(()))
        }
    };
    match outcome {
        Ok(outcome) => (outcome, None),
        Err(panic) => (
            Err(ServiceError::backend(format!(
                "scheduled task panicked: {}",
                ferrofin_util::panic::message(panic.as_ref())
            ))),
            ferrofin_util::panic::take_location().map(|at| format!("panicked at {at}")),
        ),
    }
}

/// A failed run's `LongErrorMessage`, which upstream fills with the
/// exception's stack trace (`ScheduledTaskWorker.OnTaskCompleted`). A Rust
/// error carries no stack trace but its causes, so this is the `source()`
/// chain below `error`, one cause per line, or `None` when it has none. Each
/// URL is cut to its host (`LOGGING.md` rule 5): a cause is text Ferrofin did
/// not write, and a request URL can carry a key.
fn cause_chain(error: &ServiceError) -> Option<String> {
    let causes: Vec<String> =
        std::iter::successors(std::error::Error::source(error), |cause| cause.source())
            .map(|cause| ferrofin_util::source_url::redact_urls_in(&cause.to_string()).into_owned())
            .collect();
    (!causes.is_empty()).then(|| causes.join("\n"))
}

/// Converts trigger ticks (100 ns) to a chrono duration.
fn ticks_to_chrono(ticks: i64) -> chrono::Duration {
    chrono::Duration::microseconds(ticks / 10)
}

/// Maps the wire [`DayOfWeek`] onto chrono's weekday.
fn weekday_of(day: DayOfWeek) -> Option<chrono::Weekday> {
    Some(match day {
        DayOfWeek::Sunday => chrono::Weekday::Sun,
        DayOfWeek::Monday => chrono::Weekday::Mon,
        DayOfWeek::Tuesday => chrono::Weekday::Tue,
        DayOfWeek::Wednesday => chrono::Weekday::Wed,
        DayOfWeek::Thursday => chrono::Weekday::Thu,
        DayOfWeek::Friday => chrono::Weekday::Fri,
        DayOfWeek::Saturday => chrono::Weekday::Sat,
        DayOfWeek::Unrecognized(_) => return None,
    })
}

/// Whether `trigger` is due at `now`.
///
/// Port of the `ITaskTrigger` semantics:
/// - `DailyTrigger`: due once per day at `time_of_day_ticks` (local time).
/// - `WeeklyTrigger`: as daily, but only on `day_of_week`.
/// - `IntervalTrigger`: due `interval_ticks` after the most recent of its last
///   fire or the task's last run end — **not** scheduler start, which would
///   restart the cadence on every boot. A task with no recorded result is due
///   [`first_run_delay`] after startup. See the arm itself: this is an accepted
///   divergence from upstream, which does re-anchor on boot.
/// - `StartupTrigger`: handled at scheduler start, never due in a sweep.
///
/// `triggers_since` is when the task's trigger set was last reconfigured (see
/// [`Registration::triggers_since`]); a daily/weekly occurrence older than that
/// belongs to the previous configuration and never fires, matching upstream's
/// `DailyTrigger.Start`, which always arms the next future occurrence. Interval
/// triggers ignore it, so saving a schedule whose new interval has already
/// elapsed since the last run fires the task on the next sweep — upstream's
/// `ReloadTriggerEvents(false)` re-arms `now + 1min + interval` instead.
fn trigger_due(
    trigger: &TaskTriggerInfo,
    task_key: &str,
    now: DateTime<Utc>,
    last_fire: Option<DateTime<Utc>>,
    last_run_end: Option<DateTime<Utc>>,
    scheduler_start: DateTime<Utc>,
    triggers_since: Option<DateTime<Utc>>,
) -> bool {
    match trigger.type_ {
        TaskTriggerInfoType::StartupTrigger | TaskTriggerInfoType::Unrecognized(_) => false,
        TaskTriggerInfoType::IntervalTrigger => {
            let Some(interval) = trigger.interval_ticks.filter(|t| *t > 0) else {
                return false;
            };
            // ACCEPTED DIVERGENCE — anchored on the last COMPLETION, where
            // upstream re-anchors on every process start.
            //
            // `IntervalTrigger.Start`:
            //
            //   if (lastResult is null) triggerDate = now.AddHours(1);
            //   else triggerDate = new[] { lastResult.EndTimeUtc, _lastStartDate,
            //                              now.AddMinutes(1) }.Max().Add(_interval);
            //
            // Read that `Max()` carefully: the two stored instants are always in
            // the past, so `now.AddMinutes(1)` ALWAYS wins and the else-branch
            // is unconditionally `now + 1min + interval`. `Start` runs at boot
            // (`InitTriggerEvents` → `ReloadTriggerEvents(true)`), so Jellyfin
            // restarts the cadence on every boot too — a 24-hour task on a
            // server rebooted every 12 hours never fires **in Jellyfin either**.
            //
            // Ferrofin does not reproduce that (`docs`: do not port Jellyfin
            // bugs). Anchoring on the persisted completion is what makes a
            // "daily" task actually daily. Three consequences, all deliberate:
            //
            //  1. an overdue task fires on the next sweep, where upstream would
            //     wait a further `interval + 1min`;
            //  2. there is no 1-minute floor, so the cadence is
            //     `run_end + interval` rather than `fire + 1min + interval` —
            //     a 6-hour scan repeats every 24h here, every ~30h upstream;
            //  3. `set_triggers` clears `trigger_fires` but not `last_run_end`,
            //     so saving a schedule whose new interval has already elapsed
            //     launches the task on the next sweep.
            //
            // A task that has never completed is due `FIRST_RUN_DELAY` after
            // startup — upstream's `AddHours(1)` — spread per task so a fresh
            // or freshly-adopted install does not start thirteen of them at
            // once. See `first_run_due_at`.
            let Some(base) = [last_fire, last_run_end].into_iter().flatten().max() else {
                return now - scheduler_start >= first_run_delay(task_key);
            };
            now - base >= ticks_to_chrono(interval)
        }
        TaskTriggerInfoType::DailyTrigger | TaskTriggerInfoType::WeeklyTrigger => {
            calendar_trigger_due(
                &Local,
                trigger,
                now,
                last_fire,
                scheduler_start,
                triggers_since,
            )
        }
    }
}

/// [`trigger_due`] for a `DailyTrigger` or `WeeklyTrigger`, read on the wall clock
/// of `tz`: the host's [`Local`] zone in production, a fixed zone in tests.
///
/// Today's occurrence is the one considered, plus yesterday's when it reads on
/// today's date. That happens only for a time in a spring-forward gap at the end of
/// a day (Greenland jumps from 23:00 to 00:00), which fires just after midnight.
/// Any other occurrence of yesterday's, one missed while the host was suspended for
/// example, is not caught up.
fn calendar_trigger_due<Tz: TimeZone>(
    tz: &Tz,
    trigger: &TaskTriggerInfo,
    now: DateTime<Utc>,
    last_fire: Option<DateTime<Utc>>,
    scheduler_start: DateTime<Utc>,
    triggers_since: Option<DateTime<Utc>>,
) -> bool {
    let Some(time_of_day) = trigger.time_of_day_ticks else {
        return false;
    };
    let weekday = if trigger.type_ == TaskTriggerInfoType::WeeklyTrigger {
        let Some(day) = trigger.day_of_week.and_then(weekday_of) else {
            return false;
        };
        Some(day)
    } else {
        None
    };
    let seconds_of_day = time_of_day / TICKS_PER_SECOND;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (h, m, s) = (
        (seconds_of_day / 3600) as u32 % 24,
        ((seconds_of_day / 60) % 60) as u32,
        (seconds_of_day % 60) as u32,
    );
    // An occurrence that predates scheduler start — or the moment the
    // trigger set was last saved — never fires: booting at noon must
    // not immediately run every daily-at-3am task, and saving the
    // schedule at 20:00 must not re-run this morning's occurrence (the
    // C# DailyTrigger schedules the *next* occurrence in both cases).
    let floor = triggers_since.map_or(scheduler_start, |since| since.max(scheduler_start));
    let today = now.with_timezone(tz).date_naive();
    [today.pred_opt(), Some(today)]
        .into_iter()
        .flatten()
        .any(|date| {
            if weekday.is_some_and(|day| date.weekday() != day) {
                return false;
            }
            let Some(naive) = date.and_hms_opt(h, m, s) else {
                return false;
            };
            let scheduled = wall_clock_occurrence(tz, naive);
            let reads_today = date == today || scheduled.with_timezone(tz).date_naive() == today;
            reads_today
                && now >= scheduled
                && scheduled >= floor
                && last_fire.is_none_or(|f| f < scheduled)
        })
}

/// The instant a daily or weekly trigger fires for the wall-clock time `naive` in
/// `tz`.
///
/// `DailyTrigger.Start` and `WeeklyTrigger.Start` arm a timer for `triggerDate -
/// DateTime.Now`, a difference of local wall-clock values, which fires at the
/// trigger time read with the offset in effect when the timer was armed. Ferrofin
/// reads a time the way that timer does in the two cases the clock leaves open:
/// - A time in a fall-back overlap happens twice. It fires at its first occurrence
///   (02:30 CEST, not the second 02:30, in CET).
/// - A time inside a spring-forward gap does not exist on that day's clock. It
///   still fires, at that instant read with the pre-gap offset, just after the
///   jump: 02:30 in the CET → CEST gap is 01:30 UTC, which the clock shows as 03:30.
///
/// Every other time fires when the clock shows it. Upstream's timer, armed before
/// the change, also shifts the times after the change by it on that one day; that
/// drift is not ported. Booting the scheduler, or saving the triggers, within the changed hour
/// can differ from upstream by one fire that day: upstream compares the wall-clock
/// time of day at that moment, Ferrofin the instants.
fn wall_clock_occurrence<Tz: TimeZone>(tz: &Tz, naive: NaiveDateTime) -> DateTime<Utc> {
    match tz.from_local_datetime(&naive) {
        MappedLocalTime::Single(at) => at.with_timezone(&Utc),
        MappedLocalTime::Ambiguous(a, b) => {
            // chrono's `Local` lists the two instants by offset, not by time, so
            // compare the instants. It also reports the instant the clock falls
            // back at as ambiguous, with a candidate that never occurred (its offset
            // is not the zone's offset at that instant), so keep only real ones.
            let real = |at: &DateTime<Tz>| {
                tz.offset_from_utc_datetime(&at.naive_utc()).fix() == at.offset().fix()
            };
            let (a_utc, b_utc) = (a.with_timezone(&Utc), b.with_timezone(&Utc));
            match (real(&a), real(&b)) {
                (true, false) => a_utc,
                (false, true) => b_utc,
                _ => a_utc.min(b_utc),
            }
        }
        MappedLocalTime::None => {
            // The offset a day earlier is the one before the gap: no zone changes
            // its offset twice within a day.
            let before = tz
                .offset_from_utc_datetime(&(naive - chrono::TimeDelta::days(1)))
                .fix();
            (naive - chrono::TimeDelta::seconds(i64::from(before.local_minus_utc()))).and_utc()
        }
    }
}

/// The trigger tag of a "Scan Media Library" run a library change queued
/// ([`FerrofinTaskManager::queue_library_change`]).
pub(crate) const LIBRARY_CHANGE_TRIGGER: &str = "library_change";

/// The "Scan Media Library" task — port of `RefreshMediaLibraryTask`.
///
/// Its [`execute`](ScheduledTask::execute) scans every library, as
/// `POST /Library/Refresh` does through it, except in a run a library change
/// queued (`LibraryManager::queue_library_scan` and `_scoped`), which scans
/// what the changes asked for. The `Key` is Jellyfin's well-known
/// `"RefreshLibrary"`, so jellyfin-web's dashboard "Scan all libraries"
/// button (which starts the task by that key) drives it.
pub struct RefreshLibraryTask {
    library: Arc<dyn ferrofin_traits::library::LibraryManager>,
}

impl RefreshLibraryTask {
    /// The task's key, Jellyfin's `RefreshLibrary`.
    pub const KEY: &str = "RefreshLibrary";

    /// Builds the task over the library-manager seam it scans through.
    #[must_use]
    pub fn new(library: Arc<dyn ferrofin_traits::library::LibraryManager>) -> Self {
        Self { library }
    }
}

// Metadata accessors return `&'self str` backed by string literals — fine here.
#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for RefreshLibraryTask {
    fn key(&self) -> &str {
        Self::KEY
    }
    fn name(&self) -> &str {
        "TaskRefreshLibrary"
    }
    fn description(&self) -> &str {
        "TaskRefreshLibraryDescription"
    }
    fn category(&self) -> &str {
        library::LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(12 * 3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        }]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // AWAITS the scan, it does not queue it. Upstream's task body is
        // `await ValidateMediaLibraryInternal(progress, ct)`
        // (v10.11.8 `RefreshMediaLibraryTask.ExecuteAsync`:57-64), so the task
        // stays `Running` for the whole scan. Queueing instead made this task
        // report `Completed` in 0 ms with the scan still writing — the
        // dashboard showed "Scan Media Library" idle while it ran, and
        // `LastExecutionResult.EndTimeUtc` advanced before a single item had
        // been re-read. The scan carries the task run's own trigger (its
        // schedule, its startup trigger, or the dashboard's "Scan All
        // Libraries" over the API), so its root trace, its log lines and its
        // metrics record the origin. The scan's progress is the task's (the
        // dashboard's "Scan Media Library" bar), and a scan that failed fails
        // the task. Upstream reports 0 first, so the run shows 0 %, not no
        // progress, until the scan's first report.
        progress.report(0.0);
        let sink = progress.clone();
        let report: ferrofin_traits::library::ScanProgressSink =
            Arc::new(move |percent| sink.report(percent));
        // A library change's run scans what the changes asked for: one new
        // library alone, or every library.
        let scan = if progress.trigger() == LIBRARY_CHANGE_TRIGGER {
            self.library.run_requested_library_scans(Some(report))
        } else {
            let trigger =
                ferrofin_traits::library::ScanTrigger::from_task_trigger(progress.trigger());
            self.library.run_library_scan(trigger, Some(report))
        };
        // A stop withdraws the run's wait, and a scan nobody else waits for
        // stops at its next item. The run waits for that scan to end, so it
        // stays Cancelling until then, as upstream's does until
        // `ValidateMediaLibraryInternal` returns; the scan queue starts the
        // next scan after it.
        let finished = progress
            .cancel_token()
            .unless_cancelled(scan)
            .await
            .transpose()?;
        if finished.is_none() {
            self.library.stopped_scan_ended().await;
        }
        // Stopped by the task's own stop, by the library manager's own
        // shutdown or refused (already shut down): cancelled, not completed.
        // A host shutdown never gets here: the task registry's `shutdown`
        // aborts this run first and records it Aborted.
        if finished != Some(true) {
            progress.stopped();
        }
        Ok(())
    }
}

impl ferrofin_traits::tasks::TaskRegistry for FerrofinTaskManager {
    fn register(&self, task: Arc<dyn ScheduledTask>) {
        FerrofinTaskManager::register(self, task);
    }
}

/// Bridges the concrete registry onto the `ferrofin-traits` `TaskManager` seam
/// the API layer depends on.
///
/// Delegates to the inherent [`list`](FerrofinTaskManager::list) /
/// [`get`](FerrofinTaskManager::get) / [`queue`](FerrofinTaskManager::queue)
/// methods; the read side is infallible here (an in-memory registry), so the
/// `Result` wrappers always yield `Ok`.
#[async_trait]
impl ferrofin_traits::tasks::TaskManager for FerrofinTaskManager {
    fn subscribe_task_updates(&self) -> Option<ferrofin_traits::tasks::TaskSubscription> {
        let guard = lock(&self.tasks);
        let updates = self.updates.transitions.subscribe();
        let progress = self.updates.progress.subscribe();
        Some(ferrofin_traits::tasks::TaskSubscription {
            snapshot: self.snapshot(&guard),
            updates,
            progress,
        })
    }

    fn localize_tasks(&self, mut tasks: Vec<TaskInfo>) -> Vec<TaskInfo> {
        let localization = self.localizer();
        let guard = lock(&self.tasks);
        for info in &mut tasks {
            if let Some(reg) = info.key.as_deref().and_then(|key| guard.get(key)) {
                reg.show_text(info, localization.as_ref());
            }
        }
        drop(guard);
        sort_by_name(&mut tasks);
        tasks
    }

    async fn get_tasks(&self) -> Result<Vec<TaskInfo>, ServiceError> {
        Ok(self.list())
    }

    async fn get_tasks_filtered(
        &self,
        is_hidden: Option<bool>,
        is_enabled: Option<bool>,
    ) -> Result<Vec<TaskInfo>, ServiceError> {
        Ok(self.list_filtered(is_hidden, is_enabled))
    }

    async fn get_task(&self, task_id: &str) -> Result<Option<TaskInfo>, ServiceError> {
        Ok(self.key_for_id(task_id).and_then(|key| self.get(&key)))
    }

    async fn start_task(&self, task_id: &str) -> Result<(), ServiceError> {
        // `TaskManager.Execute`, not `QueueScheduledTask`: the run starts now
        // and the request returns as soon as the task is Running; the
        // dashboard tracks state from there. Nothing waits behind a running
        // task. A task already running or stopping keeps its run: upstream's
        // `Execute` starts one whose `ExecuteInternal` throws
        // `InvalidOperationException` unobserved, and `StartTask` answers 204.
        match self.queue(&self.resolve_id(task_id)?) {
            Err(ServiceError::InvalidInput(_)) => Ok(()),
            other => other,
        }
    }

    async fn cancel_task(&self, task_id: &str) -> Result<(), ServiceError> {
        self.cancel(&self.resolve_id(task_id)?)
    }

    async fn cancel_if_running_and_queue(&self, task_id: &str) -> Result<(), ServiceError> {
        let key = self.resolve_id(task_id)?;
        self.cancel(&key)?;
        // Upstream's `new TaskOptions()`: no max runtime.
        self.queue_scheduled(&key, "api", None)
    }

    async fn update_triggers(
        &self,
        task_id: &str,
        triggers: &[TaskTriggerInfo],
    ) -> Result<(), ServiceError> {
        self.set_triggers(&self.resolve_id(task_id)?, triggers)
    }
}

#[cfg(test)]
mod tests {
    use super::{FIRST_RUN_DELAY, first_run_delay};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use ferrofin_model::tasks::{
        TaskCompletionStatus, TaskResult, TaskState, TaskTriggerInfo, TaskTriggerInfoType,
    };

    use ferrofin_traits::error::ServiceError;

    use super::{
        FerrofinTaskManager, ScheduledTask, TICKS_PER_SECOND, TaskProgress, calendar_trigger_due,
        trigger_due, wall_clock_occurrence,
    };

    struct CountingTask {
        runs: Arc<AtomicU32>,
        fail: bool,
        hidden: bool,
    }

    // The metadata accessors return `&self`-lifetime `&str` per the trait, but
    // this test task backs them with literals; that's fine here.
    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for CountingTask {
        fn key(&self) -> &str {
            "counting"
        }
        fn name(&self) -> &str {
            "Counting Task"
        }
        fn description(&self) -> &str {
            "counts its runs"
        }
        fn category(&self) -> &str {
            "Test"
        }
        fn is_hidden(&self) -> bool {
            self.hidden
        }
        async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
            progress.report(50.0);
            self.runs.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err(ServiceError::backend("boom"))
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn task_transitions_capture_short_runs_and_failures() {
        use ferrofin_traits::tasks::TaskManager as _;
        for fail in [false, true] {
            let mgr = FerrofinTaskManager::new();
            mgr.register(Arc::new(CountingTask {
                runs: Arc::new(AtomicU32::new(0)),
                fail,
                hidden: false,
            }));
            let mut subscription = mgr.subscribe_task_updates().unwrap();
            assert_eq!(subscription.snapshot[0].state, TaskState::Idle);
            let result = mgr.run_now("counting").await;
            assert_eq!(result.is_err(), fail);
            // Receive only after the whole run has finished: the start is captured.
            let started = subscription.updates.try_recv().unwrap();
            assert_eq!(started[0].state, TaskState::Running);
            // Nothing reported yet: upstream's `CurrentProgress` is null.
            assert_eq!(started[0].current_progress_percentage, None);
            let ended = subscription.updates.try_recv().unwrap();
            assert_eq!(ended[0].state, TaskState::Idle);
            assert_eq!(
                ended[0].last_execution_result.as_ref().unwrap().status,
                if fail {
                    TaskCompletionStatus::Failed
                } else {
                    TaskCompletionStatus::Completed
                }
            );
            assert!(subscription.updates.try_recv().is_err());
        }
    }

    /// `ScheduledTaskWorker.OnProgressChanged` raises `TaskProgress` on every
    /// report of a running task: one report, one progress signal, and none
    /// before the run. Both run paths raise it: `run_now`, and `queue` (the
    /// dashboard's and the scheduler's), whose spawned run rebuilds the handle
    /// with its trigger tag.
    #[tokio::test]
    async fn a_running_tasks_progress_report_raises_the_progress_signal() {
        use ferrofin_traits::tasks::TaskManager as _;
        let mgr = FerrofinTaskManager::new();
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));
        let mut subscription = mgr.subscribe_task_updates().unwrap();
        assert!(subscription.progress.try_recv().is_err(), "nothing ran yet");
        mgr.run_now("counting").await.unwrap();
        assert_eq!(subscription.progress.try_recv(), Ok(()));
        assert!(subscription.progress.try_recv().is_err(), "one report");

        while subscription.updates.try_recv().is_ok() {}
        mgr.queue("counting").unwrap();
        // The run's start and end transitions; the end follows its report.
        for _ in 0..2 {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                subscription.updates.recv(),
            )
            .await
            .expect("the queued run in time")
            .unwrap();
        }
        assert_eq!(subscription.progress.try_recv(), Ok(()));
        assert!(subscription.progress.try_recv().is_err(), "one report");
    }

    /// `ScheduledTaskWorker.OnProgressChanged` caps a report with
    /// `Math.Min(e, 100)`: no lower bound, and a NaN stays NaN.
    #[test]
    fn a_progress_report_is_capped_at_100_with_no_lower_bound() {
        let progress = TaskProgress::default();
        progress.report(150.0);
        assert!((progress.current() - 100.0).abs() < f64::EPSILON);
        progress.report(-5.0);
        assert!((progress.current() + 5.0).abs() < f64::EPSILON);
        progress.report(f64::NAN);
        assert!(progress.current().is_nan());
    }

    /// A task recording the trigger each of its runs saw.
    struct TriggerTask {
        seen: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for TriggerTask {
        fn key(&self) -> &str {
            "trigger"
        }
        fn name(&self) -> &str {
            "Trigger Task"
        }
        fn description(&self) -> &str {
            "records its trigger"
        }
        fn category(&self) -> &str {
            "Test"
        }
        async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
            self.seen.lock().unwrap().push(progress.trigger());
            Ok(())
        }
    }

    /// A run started over the API sees `api` (what the "Scan Media Library"
    /// task hands its scan as the trigger); a foreground run sees none.
    #[tokio::test]
    async fn a_run_sees_the_trigger_that_started_it() {
        use ferrofin_traits::library::ScanTrigger;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mgr = FerrofinTaskManager::new();
        mgr.register(Arc::new(TriggerTask {
            seen: Arc::clone(&seen),
        }));
        mgr.run_now("trigger").await.expect("run");
        mgr.queue("trigger").expect("queued");
        for _ in 0..500 {
            if seen.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(*seen.lock().unwrap(), vec!["", "api"]);
        assert_eq!(ScanTrigger::from_task_trigger("api"), ScanTrigger::Api);
        assert_eq!(
            ScanTrigger::from_task_trigger(crate::scheduled_tasks::LIBRARY_CHANGE_TRIGGER),
            ScanTrigger::Api
        );
        assert_eq!(
            ScanTrigger::from_task_trigger("startup"),
            ScanTrigger::Startup
        );
        assert_eq!(
            ScanTrigger::from_task_trigger("schedule"),
            ScanTrigger::Schedule
        );
        assert_eq!(ScanTrigger::from_task_trigger(""), ScanTrigger::Schedule);
    }

    /// A minimal task whose key, name, hidden and configurable flags are set by
    /// the test — the four axes `GET /ScheduledTasks` orders and filters on.
    struct MetaTask {
        key: &'static str,
        name: &'static str,
        hidden: bool,
        configurable: bool,
        enabled: bool,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for MetaTask {
        fn key(&self) -> &str {
            self.key
        }
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "meta"
        }
        fn category(&self) -> &str {
            "Test"
        }
        fn is_hidden(&self) -> bool {
            self.hidden
        }
        fn is_configurable(&self) -> bool {
            self.configurable
        }
        fn is_enabled(&self) -> bool {
            self.enabled
        }
        async fn execute(&self, _progress: &TaskProgress) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    fn meta_registry() -> FerrofinTaskManager {
        let mgr = FerrofinTaskManager::new();
        // Registered so that key order and name order disagree: by key it is
        // Alpha, Bravo, Charlie; by name it is "A name", "B name", "C name"
        // attached to Charlie, Alpha, Bravo respectively.
        mgr.register(Arc::new(MetaTask {
            key: "Charlie",
            name: "A name",
            hidden: false,
            configurable: false,
            enabled: true,
        }));
        mgr.register(Arc::new(MetaTask {
            key: "Alpha",
            name: "B name",
            hidden: true,
            configurable: true,
            enabled: true,
        }));
        mgr.register(Arc::new(MetaTask {
            key: "Bravo",
            name: "C name",
            hidden: false,
            configurable: true,
            enabled: false,
        }));
        mgr
    }

    /// C# `ScheduledTasksController.GetTasks` / `ScheduledTasksWebSocketListener`
    /// both enumerate `_taskManager.ScheduledTasks.OrderBy(o => o.Name)`. The
    /// registry used to sort by key, which is a different — and observable —
    /// wire order.
    #[test]
    fn list_is_ordered_by_display_name_not_key() {
        let list = meta_registry().list();
        let names: Vec<&str> = list.iter().filter_map(|t| t.name.as_deref()).collect();
        assert_eq!(names, vec!["A name", "B name", "C name"]);
        let keys: Vec<&str> = list.iter().filter_map(|t| t.key.as_deref()).collect();
        assert_eq!(keys, vec!["Charlie", "Alpha", "Bravo"]);
        assert_ne!(keys, {
            let mut sorted = keys.clone();
            sorted.sort_unstable();
            sorted
        });
    }

    /// A core task whose name is the localization key it is registered under.
    struct KeyedTask(&'static str);

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for KeyedTask {
        fn key(&self) -> &str {
            self.0
        }
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "no such phrase"
        }
        fn category(&self) -> &str {
            "TasksMaintenanceCategory"
        }
        fn is_localized(&self) -> bool {
            true
        }
        async fn execute(&self, _progress: &TaskProgress) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    fn names(list: &[ferrofin_model::tasks::TaskInfo]) -> Vec<&str> {
        list.iter().filter_map(|t| t.name.as_deref()).collect()
    }

    /// Outside any request there is no ambient UI culture, so a core task is
    /// listed in the server's `UICulture`, as upstream's
    /// `GetLocalizedString` falls back to it; a phrase missing from the
    /// dictionaries is shown as it is.
    #[test]
    fn outside_a_request_core_tasks_use_the_server_culture() {
        let mgr = FerrofinTaskManager::new();
        mgr.set_localization_manager(Arc::new(
            crate::localization_manager::LocalizationManager::new("US").with_ui_culture("de"),
        ));
        mgr.register(Arc::new(KeyedTask("TaskCleanActivityLog")));
        let info = mgr.get("TaskCleanActivityLog").expect("registered");
        assert_eq!(info.name.as_deref(), Some("Aktivitätsverlauf bereinigen"));
        assert_eq!(info.category.as_deref(), Some("Wartung"));
        assert_eq!(info.description.as_deref(), Some("no such phrase"));
    }

    /// C#'s `OrderBy(o => o.Name)` compares in the current culture, which an
    /// ordinal sort gets wrong once a name leaves ASCII: ordinal puts "Écran"
    /// after "Zebra".
    #[tokio::test]
    async fn tasks_are_ordered_by_a_culture_compare() {
        let mgr = FerrofinTaskManager::new();
        for (key, name) in [("z", "Zebra"), ("e", "Écran"), ("a", "Apple")] {
            mgr.register(Arc::new(MetaTask {
                key,
                name,
                hidden: false,
                configurable: false,
                enabled: true,
            }));
        }
        let list =
            ferrofin_util::current_culture::scope("en-US".to_owned(), async { mgr.list() }).await;
        assert_eq!(names(&list), vec!["Apple", "Écran", "Zebra"]);
    }

    /// A transition snapshot published under one culture is re-localized, and
    /// re-ordered, in the culture of the socket that sends it. The two tasks
    /// change places between German and English.
    #[tokio::test]
    async fn localize_tasks_redoes_a_snapshot_in_the_ambient_culture() {
        use ferrofin_traits::tasks::TaskManager as _;
        async fn in_culture<T>(culture: &str, work: impl std::future::Future<Output = T>) -> T {
            ferrofin_util::current_culture::scope_with_ui(
                culture.to_owned(),
                Some(culture.to_owned()),
                work,
            )
            .await
        }
        let mgr = FerrofinTaskManager::new();
        mgr.register(Arc::new(KeyedTask("TaskDownloadMissingSubtitles")));
        mgr.register(Arc::new(KeyedTask("TaskOptimizeDatabase")));
        let german = in_culture("de", async { mgr.list() }).await;
        assert_eq!(
            names(&german),
            vec!["Datenbank optimieren", "Fehlende Untertitel herunterladen"]
        );
        let english = in_culture("en-US", async { mgr.localize_tasks(german) }).await;
        assert_eq!(
            names(&english),
            vec!["Download missing subtitles", "Optimize database"]
        );
        assert_eq!(english[0].category.as_deref(), Some("Maintenance"));
    }

    /// The C# applies `isHidden`/`isEnabled` only inside
    /// `if (task.ScheduledTask is IConfigurableScheduledTask)`, so a
    /// non-configurable task is yielded whatever the caller asked for.
    #[test]
    fn filters_apply_only_to_configurable_tasks() {
        let mgr = meta_registry();

        let keys = |infos: Vec<ferrofin_model::tasks::TaskInfo>| -> Vec<String> {
            infos.into_iter().filter_map(|t| t.key).collect()
        };

        // Charlie is non-configurable, so it survives every filter.
        assert_eq!(
            keys(mgr.list_filtered(Some(true), None)),
            vec!["Charlie", "Alpha"]
        );
        assert_eq!(
            keys(mgr.list_filtered(Some(false), None)),
            vec!["Charlie", "Bravo"]
        );
        assert_eq!(
            keys(mgr.list_filtered(None, Some(true))),
            vec!["Charlie", "Alpha"]
        );
        assert_eq!(
            keys(mgr.list_filtered(None, Some(false))),
            vec!["Charlie", "Bravo"]
        );
        assert_eq!(
            keys(mgr.list_filtered(Some(true), Some(false))),
            vec!["Charlie"]
        );
        assert_eq!(
            keys(mgr.list_filtered(None, None)),
            vec!["Charlie", "Alpha", "Bravo"]
        );
    }

    #[tokio::test]
    async fn register_list_and_run() {
        let mgr = FerrofinTaskManager::new();
        let runs = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(CountingTask {
            runs: runs.clone(),
            fail: false,
            hidden: false,
        }));

        let list = mgr.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key.as_deref(), Some("counting"));
        assert_eq!(list[0].state, TaskState::Idle);
        assert!(list[0].last_execution_result.is_none());
        assert!(list[0].current_progress_percentage.is_none());

        mgr.run_now("counting").await.expect("run");
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        let info = mgr.get("counting").expect("info");
        assert_eq!(info.state, TaskState::Idle);
        let result = info.last_execution_result.expect("result");
        assert_eq!(result.status, TaskCompletionStatus::Completed);
        assert!(result.end_time_utc >= result.start_time_utc);
    }

    // A finished run must publish `TaskCompleted` (→ the dashboard's
    // `ScheduledTaskEnded` push) carrying the run's TaskResult.
    #[tokio::test(flavor = "multi_thread")]
    async fn run_outcome_publishes_task_completed_event() {
        let mgr = FerrofinTaskManager::new();
        let events = crate::event_manager::FerrofinEventManager::new();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        events.subscribe(
            "TaskCompleted",
            Arc::new(move |payload: &str| {
                let _ = tx.send(payload.to_owned());
                crate::event_manager::consumer_done()
            }),
        );
        mgr.set_event_manager(Arc::new(events));
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));

        mgr.run_now("counting").await.expect("run");
        // The publish is spawned; wait for it (multi-thread runtime keeps the
        // spawned task progressing while this thread blocks on the channel).
        let payload = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("TaskCompleted published");
        let result: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(result["Key"], "counting");
        assert_eq!(result["Status"], "Completed");
    }

    /// An activity log that records the entries written to it.
    #[derive(Default)]
    struct RecordingActivity {
        entries: std::sync::Mutex<Vec<ferrofin_traits::activity::ActivityLogCreate>>,
    }

    #[async_trait::async_trait]
    impl ferrofin_traits::activity::ActivityManager for RecordingActivity {
        async fn get_paged_result(
            &self,
            _query: &ferrofin_traits::activity::ActivityLogQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_model::activity::ActivityLogEntry>,
            ServiceError,
        > {
            unimplemented!()
        }
        async fn create_entry(
            &self,
            entry: ferrofin_traits::activity::ActivityLogCreate,
        ) -> Result<(), ServiceError> {
            crate::scheduled_tasks::lock(&self.entries).push(entry);
            Ok(())
        }
        async fn clean(&self, _before: chrono::DateTime<Utc>) -> Result<u64, ServiceError> {
            Ok(0)
        }
    }

    /// A failed run must land a `TaskFailed` entry in the activity log (the
    /// dashboard's Alerts feed); a successful run must not.
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_run_writes_a_task_failed_activity_entry() {
        let mgr = FerrofinTaskManager::new();
        let activity = Arc::new(RecordingActivity::default());
        mgr.set_activity_manager(activity.clone());
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: true,
            hidden: false,
        }));

        let _ = mgr.run_now("counting").await;
        // The entry write is spawned; poll for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            {
                let entries = crate::scheduled_tasks::lock(&activity.entries);
                if !entries.is_empty() {
                    assert_eq!(entries.len(), 1);
                    assert_eq!(entries[0].type_, "TaskFailed");
                    assert_eq!(entries[0].name, "Counting Task failed");
                    assert_eq!(
                        entries[0].severity,
                        ferrofin_model::activity::LogLevel::Error
                    );
                    assert!(
                        entries[0]
                            .overview
                            .as_deref()
                            .unwrap_or("")
                            .contains("boom")
                    );
                    break;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "TaskFailed entry never written"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// `TaskCompletedLogger`'s entry is in the server UI culture: the name is
    /// `ScheduledTaskFailedWithName`, the short overview `LabelRunningTimeValue`
    /// over the run's length in English words, and the overview the error and
    /// its details (`LongErrorMessage`) on two lines.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_runs_entry_is_in_the_server_culture_with_its_running_time_and_details() {
        let mgr = FerrofinTaskManager::new();
        let activity = Arc::new(RecordingActivity::default());
        mgr.set_activity_manager(activity.clone());
        mgr.set_localization_manager(Arc::new(
            crate::localization_manager::LocalizationManager::new("US").with_ui_culture("de"),
        ));
        mgr.register(Arc::new(ChainedFailureTask));

        mgr.run_now("chained").await.expect_err("the body fails");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let entry = loop {
            if let Some(entry) = crate::scheduled_tasks::lock(&activity.entries).first() {
                break entry.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "TaskFailed entry never written"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(entry.name, "Chained Task ist fehlgeschlagen");
        assert_eq!(
            entry.overview.as_deref(),
            Some(
                "guide refresh failed\ncould not read the guide\n\
                 connection refused: https://guide.example"
            )
        );
        let short = entry.short_overview.expect("running time");
        assert!(
            short == "Laufzeit: 0 seconds" || short == "Laufzeit: 1 second",
            "{short}"
        );
    }

    /// `TaskCompletedLogger.ToUserFriendlyString`, worked through its C# for
    /// each case (Jellyfin ships no test of it).
    #[rstest::rstest]
    #[case::nothing(0, "0 seconds")]
    #[case::one_second(1, "1 second")]
    #[case::seconds(59, "59 seconds")]
    #[case::a_minute_and_a_second(61, "1 minute and 1 second")]
    #[case::an_hour_alone(3_600, "1 hour")]
    #[case::three_parts(3_661, "1 hour, 1 minute and 1 second")]
    #[case::two_hours_no_seconds(7_320, "2 hours and 2 minutes")]
    #[case::a_day(86_400, "1 day")]
    #[case::months_of_thirty_days(86_400 * 61, "2 months and 1 day")]
    #[case::years_of_365_days(86_400 * 400 + 7_200, "1 year, 1 month, 5 days and 2 hours")]
    #[case::a_clock_set_back(-5, "-5 seconds")]
    fn a_runs_length_is_worded_as_upstream_words_it(#[case] seconds: i64, #[case] expected: &str) {
        assert_eq!(
            super::user_friendly_duration(chrono::TimeDelta::seconds(seconds)),
            expected
        );
    }

    /// A task whose body panics, after waiting for its gate when it has one.
    struct PanickingTask {
        runs: Arc<AtomicU32>,
        gate: Option<Arc<tokio::sync::Notify>>,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for PanickingTask {
        fn key(&self) -> &str {
            "panicking"
        }
        fn name(&self) -> &str {
            "Panicking Task"
        }
        fn description(&self) -> &str {
            "panics"
        }
        fn category(&self) -> &str {
            "Test"
        }
        async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
            progress.report(10.0);
            self.runs.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            panic!("kaboom");
        }
    }

    /// How long a panicking-task test may take: a run left `Running` fails the
    /// test instead of hanging it.
    const PANIC_TEST_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

    /// What a run that panicked with `kaboom` records as its error.
    const KABOOM: &str = "backend error: scheduled task panicked: kaboom";

    fn panicking(gate: Option<Arc<tokio::sync::Notify>>) -> (FerrofinTaskManager, Arc<AtomicU32>) {
        let mgr = FerrofinTaskManager::new();
        let runs = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(PanickingTask {
            runs: runs.clone(),
            gate,
        }));
        (mgr, runs)
    }

    /// Waits for the task to be idle again and returns its last result.
    async fn idle_result(mgr: &FerrofinTaskManager, key: &str) -> TaskResult {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let info = mgr.get(key).expect("info");
            if info.state == TaskState::Idle
                && let Some(result) = info.last_execution_result
            {
                return result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the run never returned to Idle"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// `ScheduledTaskWorker.ExecuteInternal` catches every exception as
    /// `Failed`: a queued run whose body panics is recorded Failed, naming the
    /// panic, and leaves the task idle so it runs again.
    #[tokio::test]
    async fn a_panicking_queued_run_records_failed_and_runs_again() {
        tokio::time::timeout(PANIC_TEST_LIMIT, async {
            let (mgr, runs) = panicking(None);
            mgr.queue("panicking").expect("queued");
            let result = idle_result(&mgr, "panicking").await;
            assert_eq!(result.status, TaskCompletionStatus::Failed);
            assert_eq!(result.error_message.as_deref(), Some(KABOOM));
            assert_eq!(
                mgr.get("panicking")
                    .expect("info")
                    .current_progress_percentage,
                None
            );

            mgr.queue("panicking").expect("idle again: starts");
            wait_for_runs(&runs, 2).await;
            let result = idle_result(&mgr, "panicking").await;
            assert_eq!(result.status, TaskCompletionStatus::Failed);
        })
        .await
        .expect("test timed out");
    }

    /// `ExecuteQueuedTasks` follows every outcome, a panic included: a trigger
    /// parked behind a run that panics starts once that run is recorded.
    #[tokio::test]
    async fn a_trigger_queued_behind_a_panicking_run_still_starts() {
        tokio::time::timeout(PANIC_TEST_LIMIT, async {
            let gate = Arc::new(tokio::sync::Notify::new());
            let (mgr, runs) = panicking(Some(gate.clone()));
            mgr.queue_scheduled("panicking", "schedule", None)
                .expect("idle: starts");
            wait_for_runs(&runs, 1).await;
            mgr.queue_scheduled("panicking", "schedule", None)
                .expect("queued");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "nothing starts while busy");

            gate.notify_one();
            wait_for_runs(&runs, 2).await;
            assert_eq!(
                mgr.get("panicking").expect("info").state,
                TaskState::Running
            );
            gate.notify_one();
            let result = idle_result(&mgr, "panicking").await;
            assert_eq!(result.status, TaskCompletionStatus::Failed);
        })
        .await
        .expect("test timed out");
    }

    /// The foreground path too: a panic is `run_now`'s error and a Failed
    /// result, and the task is idle again.
    #[tokio::test]
    async fn run_now_turns_a_panic_into_a_failed_result() {
        tokio::time::timeout(PANIC_TEST_LIMIT, async {
            let (mgr, runs) = panicking(None);
            let err = mgr
                .run_now("panicking")
                .await
                .expect_err("a panic fails the run");
            assert!(
                matches!(&err, ServiceError::Backend(why) if why == "scheduled task panicked: kaboom"),
                "{err}"
            );
            let info = mgr.get("panicking").expect("info");
            assert_eq!(info.state, TaskState::Idle);
            let result = info.last_execution_result.expect("result");
            assert_eq!(result.status, TaskCompletionStatus::Failed);
            assert_eq!(result.error_message.as_deref(), Some(KABOOM));

            mgr.run_now("panicking")
                .await
                .expect_err("runs again and fails again");
            assert_eq!(runs.load(Ordering::SeqCst), 2);
        })
        .await
        .expect("test timed out");
    }

    /// A panicked run reaches the dashboard like any failure: a `TaskCompleted`
    /// with `Status: Failed` (the `ScheduledTaskEnded` push) and one
    /// `TaskFailed` activity entry naming the panic.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_panicked_run_publishes_task_completed_and_writes_task_failed() {
        tokio::time::timeout(PANIC_TEST_LIMIT, async {
            let (mgr, _runs) = panicking(None);
            let events = crate::event_manager::FerrofinEventManager::new();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            events.subscribe(
                "TaskCompleted",
                Arc::new(move |payload: &str| {
                    let _ = tx.send(payload.to_owned());
                    crate::event_manager::consumer_done()
                }),
            );
            mgr.set_event_manager(Arc::new(events));
            let activity = Arc::new(RecordingActivity::default());
            mgr.set_activity_manager(activity.clone());

            mgr.queue("panicking").expect("queued");
            let payload = rx.recv().await.expect("TaskCompleted published");
            let result: serde_json::Value = serde_json::from_str(&payload).expect("json");
            assert_eq!(result["Key"], "panicking");
            assert_eq!(result["Status"], "Failed");
            assert_eq!(result["ErrorMessage"], KABOOM);

            // The entry write is spawned; poll for it.
            loop {
                {
                    let entries = crate::scheduled_tasks::lock(&activity.entries);
                    if !entries.is_empty() {
                        assert_eq!(entries.len(), 1);
                        assert_eq!(entries[0].type_, "TaskFailed");
                        assert_eq!(entries[0].name, "Panicking Task failed");
                        assert_eq!(entries[0].overview.as_deref(), Some(KABOOM));
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("test timed out");
    }

    /// A task that stays running until its gate is released or its stop is
    /// requested.
    struct GatedTask {
        gate: Arc<tokio::sync::Notify>,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for GatedTask {
        fn key(&self) -> &str {
            "gated"
        }
        fn name(&self) -> &str {
            "Gated Task"
        }
        fn description(&self) -> &str {
            "waits for its gate"
        }
        fn category(&self) -> &str {
            "Test"
        }
        async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
            progress.report(25.0);
            tokio::select! {
                () = self.gate.notified() => {}
                () = progress.cancel_token().cancelled() => {
                    assert!(progress.stop_requested());
                }
            }
            Ok(())
        }
    }

    /// A task that counts its runs and stays running until its gate is released.
    struct CountedGatedTask {
        runs: Arc<AtomicU32>,
        gate: Arc<tokio::sync::Notify>,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for CountedGatedTask {
        fn key(&self) -> &str {
            "counted-gated"
        }
        fn name(&self) -> &str {
            "Counted Gated Task"
        }
        fn description(&self) -> &str {
            "counts runs, waits for its gate"
        }
        fn category(&self) -> &str {
            "Test"
        }
        async fn execute(&self, _progress: &TaskProgress) -> Result<(), ServiceError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            self.gate.notified().await;
            Ok(())
        }
    }

    async fn wait_for_runs(runs: &Arc<AtomicU32>, expected: u32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while runs.load(Ordering::SeqCst) < expected {
            assert!(
                std::time::Instant::now() < deadline,
                "run {expected} never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    fn counted_gated() -> (
        FerrofinTaskManager,
        Arc<AtomicU32>,
        Arc<tokio::sync::Notify>,
    ) {
        let mgr = FerrofinTaskManager::new();
        let runs = Arc::new(AtomicU32::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());
        mgr.register(Arc::new(CountedGatedTask {
            runs: runs.clone(),
            gate: gate.clone(),
        }));
        (mgr, runs, gate)
    }

    /// gl-2018: `StartTask` on a running task answers 204 and starts nothing,
    /// as upstream's `Execute` starts a run that throws out of sight.
    #[tokio::test]
    async fn starting_a_running_task_succeeds_and_keeps_its_one_run() {
        use ferrofin_traits::tasks::TaskManager as _;

        let (mgr, runs, gate) = counted_gated();
        let id = mgr.get("counted-gated").unwrap().id.expect("id");
        mgr.start_task(&id).await.expect("started");
        wait_for_runs(&runs, 1).await;
        mgr.start_task(&id)
            .await
            .expect("already running is not an error");
        gate.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1, "no second run");
        assert_eq!(mgr.get("counted-gated").unwrap().state, TaskState::Idle);
    }

    /// `TaskManager.QueueScheduledTask`: a request for a busy task is
    /// remembered, coalesced per task, and started when the run completes.
    #[tokio::test]
    async fn busy_requests_coalesce_and_start_after_the_run_completes() {
        let (mgr, runs, gate) = counted_gated();
        mgr.queue("counted-gated").expect("started");
        wait_for_runs(&runs, 1).await;
        // `queue` still refuses a running task; `start_task` answers that
        // refusal as success.
        assert!(matches!(
            mgr.queue("counted-gated"),
            Err(ServiceError::InvalidInput(_))
        ));
        for trigger in ["schedule", "startup", "schedule"] {
            mgr.queue_scheduled("counted-gated", trigger, None)
                .expect("queued");
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1, "nothing starts while busy");

        gate.notify_one();
        wait_for_runs(&runs, 2).await;
        assert_eq!(mgr.get("counted-gated").unwrap().state, TaskState::Running);
        gate.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            2,
            "three requests coalesce into one follow-up run"
        );
        assert_eq!(mgr.get("counted-gated").unwrap().state, TaskState::Idle);
        assert!(matches!(
            mgr.queue_scheduled("nope", "schedule", None),
            Err(ServiceError::NotFound(_))
        ));
    }

    /// Cancelling the running task drains the queue too (`OnTaskCompleted`
    /// follows every outcome), once the cancelled run has ended; an idle task
    /// starts directly.
    #[tokio::test(start_paused = true)]
    async fn cancelling_a_busy_task_starts_its_queued_request() {
        let (mgr, runs, gate) = counted_gated();
        mgr.queue_scheduled("counted-gated", "schedule", None)
            .expect("idle: starts");
        wait_for_runs(&runs, 1).await;
        mgr.queue_scheduled("counted-gated", "schedule", None)
            .expect("queued");
        mgr.cancel("counted-gated").expect("cancel");
        assert_eq!(
            mgr.get("counted-gated").unwrap().state,
            TaskState::Cancelling
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1, "nothing starts beside it");
        wait_for_runs(&runs, 2).await;
        assert_eq!(mgr.get("counted-gated").unwrap().state, TaskState::Running);
        gate.notify_one();
    }

    /// A busy task's request waits for that task's own run to end: another
    /// task's run ending first drains the queue without dropping it.
    #[tokio::test]
    async fn a_busy_tasks_request_outlasts_another_tasks_run_ending() {
        let (mgr, runs, gate) = counted_gated();
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));
        mgr.queue("counted-gated").expect("started");
        wait_for_runs(&runs, 1).await;
        mgr.queue_scheduled("counted-gated", "schedule", None)
            .expect("queued");
        mgr.run_now("counting").await.expect("the other task's run");

        gate.notify_one();
        wait_for_runs(&runs, 2).await;
        gate.notify_one();
    }

    /// A trigger that fires while its task runs is queued rather than dropped.
    #[tokio::test]
    async fn a_due_trigger_on_a_running_task_queues_a_follow_up_run() {
        let (mgr, runs, gate) = counted_gated();
        mgr.set_triggers(
            "counted-gated",
            &[TaskTriggerInfo {
                type_: TaskTriggerInfoType::IntervalTrigger,
                interval_ticks: Some(3600 * TICKS_PER_SECOND),
                ..TaskTriggerInfo::default()
            }],
        )
        .expect("triggers");
        mgr.queue("counted-gated").expect("started");
        wait_for_runs(&runs, 1).await;
        let now = Utc::now();
        mgr.scheduler_sweep(now - chrono::Duration::hours(2), now);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        gate.notify_one();
        wait_for_runs(&runs, 2).await;
        gate.notify_one();
    }

    #[tokio::test]
    async fn queue_reports_running_progress_for_the_tasks_real_duration() {
        let mgr = FerrofinTaskManager::new();
        let gate = Arc::new(tokio::sync::Notify::new());
        mgr.register(Arc::new(GatedTask { gate: gate.clone() }));

        // Queue returns immediately with the task now Running (the dashboard's
        // run button feedback), and a second start is rejected while it runs.
        mgr.queue("gated").expect("queued");
        let info = mgr.get("gated").expect("info");
        assert_eq!(info.state, TaskState::Running);
        // The spawned run has not reported yet (nothing awaited since).
        assert_eq!(info.current_progress_percentage, None);
        assert!(mgr.queue("gated").is_err());

        // The spawned run reports progress, visible while Running.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let info = mgr.get("gated").expect("info");
            if info.current_progress_percentage == Some(25.0) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "progress never seen");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // Release the gate; the spawned run finishes and records its result.
        gate.notify_one();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let info = mgr.get("gated").expect("info");
            if info.state == TaskState::Idle {
                let result = info.last_execution_result.expect("result");
                assert_eq!(result.status, TaskCompletionStatus::Completed);
                break;
            }
            assert!(std::time::Instant::now() < deadline, "task never finished");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queue_exports_a_scheduled_task_span_with_trigger_and_outcome() {
        // Span-coverage smoke: a queued run exports a `scheduled_task` root span
        // carrying `task`, `trigger`, and `outcome`. A current-thread runtime +
        // `set_default` keeps the spawned run on this thread/subscriber so the
        // `.instrument()`ed span is captured (guards against orphan-span bugs).
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, Sampler, SdkTracerProvider};
        use tracing_subscriber::layer::SubscriberExt as _;

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .with_simple_exporter(exporter.clone())
            .build();
        let layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("ferrofin"));
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));

        let mgr = FerrofinTaskManager::new();
        let runs = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(CountingTask {
            runs,
            fail: false,
            hidden: false,
        }));
        // Queued from inside a request (`POST /ScheduledTasks/Running/{id}`,
        // a library change), the run is still a trace of its own.
        tracing::info_span!("request").in_scope(|| mgr.queue("counting").expect("queued"));

        // Drive the spawned run to completion so its span closes and exports.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if mgr.get("counting").expect("info").state == TaskState::Idle {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "task never finished");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        provider.force_flush().expect("flush");

        let spans = exporter.get_finished_spans().expect("spans");
        let span = spans
            .iter()
            .find(|s| s.name == "scheduled_task")
            .expect("scheduled_task span exported");
        let attrs: std::collections::HashMap<String, String> = span
            .attributes
            .iter()
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect();
        assert_eq!(attrs.get("task").map(String::as_str), Some("counting"));
        assert_eq!(attrs.get("trigger").map(String::as_str), Some("api"));
        assert_eq!(attrs.get("outcome").map(String::as_str), Some("completed"));
        assert_eq!(
            span.parent_span_id,
            opentelemetry::trace::SpanId::INVALID,
            "a root span, never the request's child"
        );
    }

    /// `ScheduledTaskWorker.Cancel` only asks: the task reads `Cancelling`
    /// (its progress still shown, no second run beside it) until the run
    /// returns, which records `Cancelled` for a body that stopped for it.
    #[tokio::test]
    async fn a_stop_shows_cancelling_until_the_run_returns_cancelled() {
        let mgr = FerrofinTaskManager::new();
        mgr.register(Arc::new(GatedTask {
            gate: Arc::new(tokio::sync::Notify::new()),
        }));
        mgr.queue("gated").expect("queued");
        until_progress(&mgr, "gated", 25.0).await;

        mgr.cancel("gated").expect("cancel");
        let id = mgr.id_for_key("gated");
        let info = ferrofin_traits::tasks::TaskManager::get_task(&mgr, &id)
            .await
            .expect("read")
            .expect("task");
        assert_eq!(info.state, TaskState::Cancelling);
        assert_eq!(info.current_progress_percentage, Some(25.0));
        assert!(info.last_execution_result.is_none(), "nothing recorded yet");
        assert!(
            matches!(mgr.queue("gated"), Err(ServiceError::InvalidInput(_))),
            "no run starts beside the stopping one"
        );
        mgr.cancel("gated").expect("a second stop is a no-op");

        let result = idle_result(&mgr, "gated").await;
        assert_eq!(result.status, TaskCompletionStatus::Cancelled);
        assert_eq!(
            mgr.get("gated").expect("info").current_progress_percentage,
            None
        );
        // The task can be started again after cancellation.
        mgr.queue("gated").expect("requeued");
        assert_eq!(mgr.get("gated").expect("info").state, TaskState::Running);
        mgr.cancel("gated").expect("cancel");
    }

    /// A body that never checks its token records what it ended with: a run
    /// that returns while `Cancelling` is `Completed`, as upstream records an
    /// `ExecuteAsync` that returned; one still running `STOP_WAIT` after the
    /// stop is dropped and recorded `Cancelled`, its future gone.
    #[tokio::test(start_paused = true)]
    async fn a_body_that_ignores_its_stop_ends_on_its_own_or_is_dropped() {
        let (mgr, runs, gate) = counted_gated();
        mgr.queue("counted-gated").expect("queued");
        wait_for_runs(&runs, 1).await;
        mgr.cancel("counted-gated").expect("cancel");
        gate.notify_one();
        let result = idle_result(&mgr, "counted-gated").await;
        assert_eq!(result.status, TaskCompletionStatus::Completed);

        mgr.queue("counted-gated").expect("queued");
        wait_for_runs(&runs, 2).await;
        let stopped = tokio::time::Instant::now();
        mgr.cancel("counted-gated").expect("cancel");
        let result = idle_result(&mgr, "counted-gated").await;
        assert_eq!(result.status, TaskCompletionStatus::Cancelled);
        assert!(stopped.elapsed() >= super::STOP_WAIT, "it had its wait");
        // The dropped body consumed no permit: the next one is left for a run.
        gate.notify_one();
        mgr.queue("counted-gated").expect("queued");
        wait_for_runs(&runs, 3).await;
        let result = idle_result(&mgr, "counted-gated").await;
        assert_eq!(result.status, TaskCompletionStatus::Completed);
    }

    /// Waits until `key`'s run has reported `percent`.
    async fn until_progress(mgr: &FerrofinTaskManager, key: &str, percent: f64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while mgr.get(key).expect("info").current_progress_percentage != Some(percent) {
            assert!(std::time::Instant::now() < deadline, "progress never seen");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// A task whose first run is cancelled and started again, as
    /// `/Library/Refresh` does (`CancelIfRunningAndQueue`), after the body's
    /// last await: a re-send landing while the run records its result. The
    /// run never checks its token, so it still finishes. Later runs wait for
    /// `gate`.
    struct ReplacedAtItsEnd {
        mgr: std::sync::OnceLock<FerrofinTaskManager>,
        runs: Arc<AtomicU32>,
        gate: Arc<tokio::sync::Notify>,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for ReplacedAtItsEnd {
        fn key(&self) -> &str {
            "replaced"
        }
        fn name(&self) -> &str {
            "Replaced Task"
        }
        fn description(&self) -> &str {
            "replaced as its first run ends"
        }
        fn category(&self) -> &str {
            "Test"
        }
        async fn execute(&self, _progress: &TaskProgress) -> Result<(), ServiceError> {
            if self.runs.fetch_add(1, Ordering::SeqCst) == 0 {
                let mgr = self.mgr.get().expect("manager");
                let id = mgr.id_for_key("replaced");
                ferrofin_traits::tasks::TaskManager::cancel_if_running_and_queue(mgr, &id).await?;
            } else {
                self.gate.notified().await;
            }
            Ok(())
        }
    }

    /// gl-1025, and upstream's `CancelIfRunningAndQueue`: a run stopped as it
    /// ends records its own result, once, and the queued replacement starts
    /// only after it, so no run ever overlaps another.
    #[tokio::test]
    async fn a_stopped_run_that_still_finishes_is_replaced_after_it_ends() {
        let mgr = FerrofinTaskManager::new();
        let runs = Arc::new(AtomicU32::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());
        let task = Arc::new(ReplacedAtItsEnd {
            mgr: std::sync::OnceLock::new(),
            runs: runs.clone(),
            gate: gate.clone(),
        });
        mgr.register(task.clone());
        task.mgr.set(mgr.clone()).expect("set once");
        let dir = tempfile::tempdir().expect("tempdir");
        mgr.set_result_store(dir.path().join("task_results.json"));
        let events = crate::event_manager::FerrofinEventManager::new();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        events.subscribe(
            "TaskCompleted",
            Arc::new(move |payload: &str| {
                let _ = tx.send(payload.to_owned());
                crate::event_manager::consumer_done()
            }),
        );
        mgr.set_event_manager(Arc::new(events));

        mgr.queue("replaced").expect("first run");
        wait_for_runs(&runs, 2).await;
        let info = mgr.get("replaced").expect("info");
        assert_eq!(info.state, TaskState::Running, "the replacement runs");
        // It returned before it saw its token: upstream's `Completed`.
        assert_eq!(
            info.last_execution_result.expect("result").status,
            TaskCompletionStatus::Completed,
            "the first run's result stands"
        );
        assert!(
            matches!(mgr.queue("replaced"), Err(ServiceError::InvalidInput(_))),
            "no run starts beside the replacement"
        );
        assert_eq!(
            super::lock(&mgr.stored_results)["replaced"].status,
            TaskCompletionStatus::Completed
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut ended: Vec<String> = Vec::new();
        while ended.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the first run's end is announced"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            ended.extend(rx.try_iter());
        }
        // Long enough for a second publish, spawned before the first was read.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        ended.extend(rx.try_iter());
        assert_eq!(
            ended.len(),
            1,
            "one TaskCompleted, the first run's: {ended:?}"
        );
        let ended: serde_json::Value = serde_json::from_str(&ended[0]).expect("payload");
        assert_eq!(ended["Status"], "Completed");

        gate.notify_one();
        let result = idle_result(&mgr, "replaced").await;
        assert_eq!(result.status, TaskCompletionStatus::Completed);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// gl-1025: the handle of a run that ended before it was stored must not
    /// take the place of the run that replaced it, which the shutdown must
    /// still stop.
    #[tokio::test]
    async fn a_late_run_handle_does_not_replace_the_live_runs() {
        let mgr = FerrofinTaskManager::new();
        mgr.register(Arc::new(GatedTask {
            gate: Arc::new(tokio::sync::Notify::new()),
        }));
        // A run that only ends when aborted; the receiver sees its future dropped.
        let until_aborted = || {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let handle = tokio::spawn(async move {
                let _tx = tx;
                std::future::pending::<()>().await;
            });
            (handle, rx)
        };
        let (task, first) = mgr.claim("gated", None).expect("first claim");
        mgr.finish("gated", &task, Utc::now(), &Ok(()), None, &first);
        let (_, second) = mgr.claim("gated", None).expect("second claim");
        let (second_handle, mut second_dropped) = until_aborted();
        mgr.track_run("gated", &second, second_handle);
        let (first_handle, first_dropped) = until_aborted();
        mgr.track_run("gated", &first, first_handle);

        let wait = std::time::Duration::from_secs(5);
        assert!(
            tokio::time::timeout(wait, first_dropped).await.is_ok(),
            "the late handle is aborted"
        );
        assert!(
            matches!(
                second_dropped.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "the live run is left alone"
        );
        mgr.shutdown().await;
        assert!(
            tokio::time::timeout(wait, second_dropped).await.is_ok(),
            "the shutdown stops the live run"
        );
    }

    #[tokio::test]
    async fn failing_task_records_failed_and_propagates() {
        let mgr = FerrofinTaskManager::new();
        let runs = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(CountingTask {
            runs,
            fail: true,
            hidden: false,
        }));

        let err = mgr.run_now("counting").await.expect_err("should fail");
        assert!(matches!(err, ServiceError::Backend(_)));

        let result = mgr
            .get("counting")
            .expect("info")
            .last_execution_result
            .expect("result");
        assert_eq!(result.status, TaskCompletionStatus::Failed);
        assert_eq!(result.error_message.as_deref(), Some("backend error: boom"));
        assert_eq!(result.long_error_message, None, "the error has no causes");
    }

    /// The middle of [`ChainedFailureTask`]'s error.
    #[derive(Debug, thiserror::Error)]
    #[error("could not read the guide")]
    struct ReadGuide(#[source] std::io::Error);

    /// The top of [`ChainedFailureTask`]'s error.
    #[derive(Debug, thiserror::Error)]
    #[error("guide refresh failed")]
    struct RefreshGuide(#[source] ReadGuide);

    /// A task whose body fails with an error that has two causes, the last
    /// naming a URL that carries a token.
    struct ChainedFailureTask;

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for ChainedFailureTask {
        fn key(&self) -> &str {
            "chained"
        }
        fn name(&self) -> &str {
            "Chained Task"
        }
        fn description(&self) -> &str {
            "fails with causes"
        }
        fn category(&self) -> &str {
            "Test"
        }
        async fn execute(&self, _progress: &TaskProgress) -> Result<(), ServiceError> {
            Err(ServiceError::backend_source(RefreshGuide(ReadGuide(
                std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "connection refused: https://guide.example/xmltv?token=secret",
                ),
            ))))
        }
    }

    /// gl-908: upstream's `OnTaskCompleted` records a failure's
    /// `ex.StackTrace` as `LongErrorMessage`. A Rust error has no stack trace,
    /// so a failed run records the error's causes, one per line, with each URL
    /// cut to its host, on the result it keeps, saves and publishes.
    #[tokio::test]
    async fn a_failed_runs_long_error_message_is_its_cause_chain() {
        let mgr = FerrofinTaskManager::new();
        mgr.register(Arc::new(ChainedFailureTask));
        let dir = tempfile::tempdir().expect("tempdir");
        mgr.set_result_store(dir.path().join("task_results.json"));
        let events = crate::event_manager::FerrofinEventManager::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        events.subscribe(
            "TaskCompleted",
            Arc::new(move |payload: &str| {
                let _ = tx.send(payload.to_owned());
                crate::event_manager::consumer_done()
            }),
        );
        mgr.set_event_manager(Arc::new(events));

        mgr.run_now("chained").await.expect_err("the body fails");

        let causes = "could not read the guide\nconnection refused: https://guide.example";
        let result = mgr
            .get("chained")
            .expect("info")
            .last_execution_result
            .expect("result");
        assert_eq!(
            result.error_message.as_deref(),
            Some("guide refresh failed")
        );
        assert_eq!(result.long_error_message.as_deref(), Some(causes));
        assert_eq!(
            super::lock(&mgr.stored_results)["chained"]
                .long_error_message
                .as_deref(),
            Some(causes)
        );
        let published = tokio::time::timeout(PANIC_TEST_LIMIT, rx.recv())
            .await
            .expect("published in time")
            .expect("published");
        let published: serde_json::Value = serde_json::from_str(&published).expect("json");
        assert_eq!(published["LongErrorMessage"], causes);
    }

    /// gl-908: for a panic, `LongErrorMessage` is where the body panicked,
    /// which the server's panic hook records for the run that catches it. The
    /// run is queued, as the dashboard and the scheduler start one; this
    /// runtime has one thread, so the hook and the catch share it.
    #[tokio::test]
    async fn a_panicked_runs_long_error_message_is_where_it_panicked() {
        let (mgr, _runs) = panicking(None);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(ferrofin_util::panic::record_location));
        mgr.queue("panicking").expect("queued");
        let result = idle_result(&mgr, "panicking").await;
        std::panic::set_hook(previous);

        assert_eq!(result.error_message.as_deref(), Some(KABOOM));
        let long = result.long_error_message.expect("where it panicked");
        assert!(
            long.starts_with(concat!("panicked at ", file!(), ":")),
            "{long}"
        );
    }

    #[tokio::test]
    async fn unknown_key_is_not_found() {
        let mgr = FerrofinTaskManager::new();
        assert!(matches!(
            mgr.run_now("nope").await,
            Err(ServiceError::NotFound(_))
        ));
        assert!(mgr.get("nope").is_none());
        assert!(matches!(mgr.cancel("nope"), Err(ServiceError::NotFound(_))));
    }

    #[tokio::test]
    async fn register_replaces_same_key() {
        let mgr = FerrofinTaskManager::new();
        let first = Arc::new(AtomicU32::new(0));
        let second = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(CountingTask {
            runs: first.clone(),
            fail: false,
            hidden: false,
        }));
        mgr.register(Arc::new(CountingTask {
            runs: second.clone(),
            fail: false,
            hidden: true,
        }));
        assert_eq!(mgr.list().len(), 1);
        assert!(mgr.get("counting").expect("info").is_hidden);

        mgr.run_now("counting").await.expect("run");
        assert_eq!(first.load(Ordering::SeqCst), 0);
        assert_eq!(second.load(Ordering::SeqCst), 1);
    }

    /// `ScheduledTaskWorker.Triggers` saves the file before it assigns: a
    /// failed write is reported to the caller and leaves the task's triggers,
    /// and the stored overrides, as they were.
    #[tokio::test]
    async fn a_failed_trigger_save_is_reported_and_changes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A file where the store's directory should be: the write cannot land.
        let blocker = dir.path().join("blocked");
        std::fs::write(&blocker, b"not a directory").expect("blocker");
        let mgr = FerrofinTaskManager::new();
        mgr.set_trigger_store(blocker.join("triggers.json"));
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));
        let triggers = vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(42),
            ..TaskTriggerInfo::default()
        }];

        let error = mgr.set_triggers("counting", &triggers).unwrap_err();
        assert!(
            error.to_string().contains("could not save the triggers"),
            "{error}"
        );
        let triggers = mgr.get("counting").expect("info").triggers;
        assert!(triggers.is_empty(), "{triggers:?}");
        assert!(super::lock(&mgr.stored_overrides).is_empty());
    }

    /// A renamed task keeps what was saved under its old key; an entry the
    /// new key already has wins.
    #[test]
    fn a_renamed_task_adopts_its_old_entries() {
        use super::adopt_renamed_keys;
        use std::collections::HashMap;
        let mut overrides: HashMap<String, Vec<u8>> =
            HashMap::from([("IntroSkipper.Detect".to_owned(), vec![1])]);
        adopt_renamed_keys(&mut overrides, |_, _, _| {});
        assert_eq!(
            overrides,
            HashMap::from([("IntroSkipperDetectSegmentsTask".to_owned(), vec![1])])
        );

        let mut both: HashMap<String, Vec<u8>> = HashMap::from([
            ("IntroSkipper.Detect".to_owned(), vec![1]),
            ("IntroSkipperDetectSegmentsTask".to_owned(), vec![2]),
        ]);
        adopt_renamed_keys(&mut both, |_, _, _| {});
        assert_eq!(
            both,
            HashMap::from([("IntroSkipperDetectSegmentsTask".to_owned(), vec![2])])
        );

        let mut results: HashMap<String, Option<String>> = HashMap::from([(
            "IntroSkipper.Detect".to_owned(),
            Some("IntroSkipper.Detect".to_owned()),
        )]);
        adopt_renamed_keys(&mut results, |key, new, _| *key = Some(new.to_owned()));
        assert_eq!(
            results["IntroSkipperDetectSegmentsTask"].as_deref(),
            Some("IntroSkipperDetectSegmentsTask")
        );
    }

    #[tokio::test]
    async fn set_triggers_overrides_and_persists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("triggers.json");

        let mgr = FerrofinTaskManager::new();
        mgr.set_trigger_store(store.clone());
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));

        // Defaults are empty (CountingTask uses the trait default).
        let found = mgr.get("counting").expect("info").triggers;
        assert!(found.is_empty(), "{found:?}");

        let triggers = vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(42),
            ..TaskTriggerInfo::default()
        }];
        mgr.set_triggers("counting", &triggers).expect("set");

        let info = mgr.get("counting").expect("info");
        assert_eq!(info.triggers.len(), 1);
        assert_eq!(info.triggers[0].interval_ticks, Some(42));

        // A fresh manager pointed at the same store restores the override on
        // register (a restart survives).
        let mgr2 = FerrofinTaskManager::new();
        mgr2.set_trigger_store(store);
        mgr2.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));
        let info = mgr2.get("counting").expect("info");
        assert_eq!(info.triggers.len(), 1);
        assert_eq!(info.triggers[0].interval_ticks, Some(42));

        // Invalid unnamed enums are bound successfully, then rejected before
        // replacing the working schedule or writing its persisted copy.
        for trigger in [
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::Unrecognized(99),
                ..TaskTriggerInfo::default()
            },
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::WeeklyTrigger,
                time_of_day_ticks: Some(0),
                day_of_week: Some(ferrofin_model::dto::DayOfWeek::Unrecognized(99)),
                ..TaskTriggerInfo::default()
            },
            // gl-2018: `GetTrigger`'s other `ArgumentException`s, the fields
            // each trigger type needs.
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::DailyTrigger,
                ..TaskTriggerInfo::default()
            },
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::WeeklyTrigger,
                day_of_week: Some(ferrofin_model::dto::DayOfWeek::Monday),
                ..TaskTriggerInfo::default()
            },
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::WeeklyTrigger,
                time_of_day_ticks: Some(0),
                ..TaskTriggerInfo::default()
            },
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::IntervalTrigger,
                ..TaskTriggerInfo::default()
            },
        ] {
            // An `ArgumentException`: a 400 upstream, not a server error.
            assert!(matches!(
                mgr2.set_triggers("counting", &[trigger]),
                Err(ServiceError::InvalidInput(_))
            ));
            assert_eq!(
                mgr2.get("counting").expect("info").triggers[0].interval_ticks,
                Some(42)
            );
        }

        // What jellyfin-web's trigger dialog saves is accepted.
        let complete = [
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::DailyTrigger,
                time_of_day_ticks: Some(36_000_000_000),
                ..TaskTriggerInfo::default()
            },
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::WeeklyTrigger,
                time_of_day_ticks: Some(0),
                day_of_week: Some(ferrofin_model::dto::DayOfWeek::Sunday),
                ..TaskTriggerInfo::default()
            },
            TaskTriggerInfo {
                type_: TaskTriggerInfoType::StartupTrigger,
                ..TaskTriggerInfo::default()
            },
        ];
        mgr2.set_triggers("counting", &complete)
            .expect("complete triggers");
        assert_eq!(mgr2.get("counting").expect("info").triggers.len(), 3);

        // A missing task is NotFound.
        assert!(matches!(
            mgr2.set_triggers("nope", &triggers),
            Err(ServiceError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn last_execution_result_survives_a_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("task_results.json");

        let mgr = FerrofinTaskManager::new();
        mgr.set_result_store(store.clone());
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));
        mgr.run_now("counting").await.expect("run");
        let first = mgr
            .get("counting")
            .expect("info")
            .last_execution_result
            .expect("result");

        // A fresh registry over the same store reports the previous run — the
        // dashboard's "Last ran" column is not wiped by a restart.
        let mgr2 = FerrofinTaskManager::new();
        mgr2.set_result_store(store);
        mgr2.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));
        let restored = mgr2
            .get("counting")
            .expect("info")
            .last_execution_result
            .expect("restored result");
        assert_eq!(restored.status, TaskCompletionStatus::Completed);
        assert_eq!(restored.key.as_deref(), Some("counting"));
        assert_eq!(restored.name.as_deref(), Some("Counting Task"));
        // Times round-trip through the wire format, whose precision is coarser
        // than chrono's nanoseconds.
        assert_eq!(
            (restored.start_time_utc - first.start_time_utc).num_milliseconds(),
            0
        );
        assert_eq!(
            (restored.end_time_utc - first.end_time_utc).num_milliseconds(),
            0
        );
        // …and the restored task is idle, not stuck mid-run.
        assert_eq!(mgr2.get("counting").expect("info").state, TaskState::Idle);
    }

    #[tokio::test]
    async fn a_task_registered_after_the_scheduler_still_runs_at_startup() {
        // Regression: the composition root registers a few tasks *after*
        // `start_scheduler` (they need managers built later). Their
        // `StartupTrigger` used to be dropped on the floor, so those tasks
        // never ran and reported no `LastExecutionResult` at all.
        let mgr = FerrofinTaskManager::new();
        let handle = mgr.start_scheduler();

        let runs = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(StartupTask { runs: runs.clone() }));
        // Re-registering the same key must not queue a second startup run: the
        // fire is recorded on the registration and carried across the replace.
        mgr.register(Arc::new(StartupTask { runs: runs.clone() }));

        wait_for_run(&runs, "late registration never fired its startup trigger").await;
        // Exactly once — the scheduler's own startup sweep must not queue it a
        // second time.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        handle.abort();
    }

    /// A task with a `StartupTrigger` that counts its runs — the fixture both
    /// startup-path tests share.
    struct StartupTask {
        runs: Arc<AtomicU32>,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for StartupTask {
        fn key(&self) -> &str {
            "startup"
        }
        fn name(&self) -> &str {
            "Startup Task"
        }
        fn description(&self) -> &str {
            "runs at startup"
        }
        fn category(&self) -> &str {
            "Test"
        }
        fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
            vec![TaskTriggerInfo {
                type_: TaskTriggerInfoType::StartupTrigger,
                ..TaskTriggerInfo::default()
            }]
        }
        async fn execute(&self, _progress: &TaskProgress) -> Result<(), ServiceError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Waits for a counter to reach one run, allowing for the startup grace
    /// period (`STARTUP_TRIGGER_DELAY`) plus generous slack.
    async fn wait_for_run(runs: &Arc<AtomicU32>, message: &str) {
        let deadline = std::time::Instant::now()
            + super::STARTUP_TRIGGER_DELAY
            + std::time::Duration::from_secs(10);
        while runs.load(Ordering::SeqCst) == 0 {
            assert!(std::time::Instant::now() < deadline, "{message}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_corrupt_result_store_starts_empty_and_still_registers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("task_results.json");
        std::fs::write(&store, b"{not json").expect("write");

        let mgr = FerrofinTaskManager::new();
        mgr.set_result_store(store.clone());
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));
        let info = mgr.get("counting").expect("info");
        assert!(info.last_execution_result.is_none());

        // …and the next run overwrites the corrupt file with a good one.
        mgr.run_now("counting").await.expect("run");
        let reloaded = FerrofinTaskManager::new();
        reloaded.set_result_store(store);
        reloaded.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: false,
            hidden: false,
        }));
        assert!(
            reloaded
                .get("counting")
                .expect("info")
                .last_execution_result
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_failed_run_is_persisted_with_its_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("task_results.json");

        let mgr = FerrofinTaskManager::new();
        mgr.set_result_store(store.clone());
        mgr.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: true,
            hidden: false,
        }));
        mgr.run_now("counting").await.expect_err("task fails");

        let mgr2 = FerrofinTaskManager::new();
        mgr2.set_result_store(store);
        mgr2.register(Arc::new(CountingTask {
            runs: Arc::new(AtomicU32::new(0)),
            fail: true,
            hidden: false,
        }));
        let restored = mgr2
            .get("counting")
            .expect("info")
            .last_execution_result
            .expect("restored result");
        assert_eq!(restored.status, TaskCompletionStatus::Failed);
        assert!(restored.error_message.is_some());
    }

    #[tokio::test]
    async fn a_cancelled_run_is_persisted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("task_results.json");

        let mgr = FerrofinTaskManager::new();
        mgr.set_result_store(store.clone());
        let gate = Arc::new(tokio::sync::Notify::new());
        mgr.register(Arc::new(GatedTask { gate }));
        mgr.queue("gated").expect("queued");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        mgr.cancel("gated").expect("cancel");
        idle_result(&mgr, "gated").await;

        let mgr2 = FerrofinTaskManager::new();
        mgr2.set_result_store(store);
        mgr2.register(Arc::new(GatedTask {
            gate: Arc::new(tokio::sync::Notify::new()),
        }));
        let restored = mgr2
            .get("gated")
            .expect("info")
            .last_execution_result
            .expect("restored result");
        assert_eq!(restored.status, TaskCompletionStatus::Cancelled);
    }

    /// What Jellyfin 12.4 wrote for its "Scan Media Library" run on a fresh
    /// install, verbatim.
    const JELLYFIN_HISTORY: &str = r#"{"StartTimeUtc":"2026-11-04T07:54:06.825283Z","EndTimeUtc":"2026-11-04T07:54:07.7650739Z","Status":"Completed","Name":"Scan Media Library","Key":"RefreshLibrary","Id":"7738148ffcd07979c7ceb148e06b3aed"}"#;

    /// Writes `body` where Jellyfin keeps that task's file under `root` (its
    /// history under `DataPath`, its saved triggers under
    /// `ConfigurationDirectoryPath`), returning the file.
    fn write_jellyfin_task_file(root: &std::path::Path, body: &[u8]) -> std::path::PathBuf {
        let dir = root.join("ScheduledTasks");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("7738148f-fcd0-7979-c7ce-b148e06b3aed.js");
        std::fs::write(&file, body).expect("write");
        file
    }

    /// An adopted Jellyfin's history file answers a task's last result until
    /// the task runs here; from then on Ferrofin's own result wins, across a
    /// restart, and the file is never written.
    #[tokio::test]
    async fn an_adopted_jellyfin_history_file_answers_until_the_task_runs_here() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path().join("data");
        let file = write_jellyfin_task_file(&data, JELLYFIN_HISTORY.as_bytes());
        let store = dir.path().join("task_results.json");
        let boot = |mgr: &FerrofinTaskManager| {
            mgr.set_result_store(store.clone());
            mgr.set_jellyfin_data_path(&data);
            mgr.register(Arc::new(KeyedTask("RefreshLibrary")));
        };

        let mgr = FerrofinTaskManager::new();
        boot(&mgr);
        let info = mgr.get("RefreshLibrary").expect("info");
        assert_eq!(info.id.as_deref(), Some("7738148ffcd07979c7ceb148e06b3aed"));
        let imported = info.last_execution_result.expect("Jellyfin's result");
        assert_eq!(imported.status, TaskCompletionStatus::Completed);
        assert_eq!(imported.name.as_deref(), Some("Scan Media Library"));
        assert_eq!(imported.key.as_deref(), Some("RefreshLibrary"));
        assert_eq!(
            imported.id.as_deref(),
            Some("7738148ffcd07979c7ceb148e06b3aed")
        );
        assert_eq!(
            imported.end_time_utc,
            Utc.with_ymd_and_hms(2026, 11, 4, 7, 54, 7).unwrap()
                + chrono::Duration::nanoseconds(765_073_900)
        );
        assert!(imported.error_message.is_none());

        mgr.run_now("RefreshLibrary").await.expect("run");
        let own = mgr
            .get("RefreshLibrary")
            .expect("info")
            .last_execution_result
            .expect("own result");
        assert!(own.start_time_utc > imported.end_time_utc);

        let restarted = FerrofinTaskManager::new();
        boot(&restarted);
        let after_restart = restarted
            .get("RefreshLibrary")
            .expect("info")
            .last_execution_result
            .expect("restored result");
        assert_eq!(
            (after_restart.start_time_utc - own.start_time_utc).num_milliseconds(),
            0
        );
        assert_eq!(
            std::fs::read(&file).expect("read"),
            JELLYFIN_HISTORY.as_bytes()
        );
    }

    /// An adopted result is shown but anchors no interval trigger: an overdue
    /// task keeps the never-run first-run spread instead of firing on the
    /// first sweep with every other adopted task.
    #[tokio::test]
    async fn an_adopted_result_does_not_make_an_interval_task_due() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_jellyfin_task_file(dir.path(), JELLYFIN_HISTORY.as_bytes());
        let mgr = FerrofinTaskManager::new();
        mgr.set_jellyfin_data_path(dir.path());
        mgr.register(Arc::new(KeyedTask("RefreshLibrary")));
        let hourly = TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        };
        mgr.set_triggers("RefreshLibrary", &[hourly]).expect("set");
        let adopted = mgr
            .get("RefreshLibrary")
            .expect("info")
            .last_execution_result;
        assert!(adopted.is_some(), "the adopted result is shown");
        let settle = || tokio::time::sleep(std::time::Duration::from_millis(20));

        let now = Utc::now();
        mgr.scheduler_sweep(now, now);
        settle().await;
        let info = mgr.get("RefreshLibrary").expect("info");
        assert_eq!(info.state, TaskState::Idle);
        assert_eq!(info.last_execution_result, adopted);

        // Once its spread slot has passed it runs, and its own result shows.
        let later = now + first_run_delay("RefreshLibrary");
        mgr.scheduler_sweep(now, later);
        let own = idle_result(&mgr, "RefreshLibrary").await;
        assert_ne!(Some(own), adopted);
    }

    /// An empty or malformed Jellyfin history file is skipped, as upstream's
    /// read skips it, and the task still registers.
    #[test]
    fn an_unreadable_jellyfin_history_file_is_skipped() {
        for body in [&b""[..], b"{not json"] {
            let dir = tempfile::tempdir().expect("tempdir");
            write_jellyfin_task_file(dir.path(), body);
            let mgr = FerrofinTaskManager::new();
            mgr.set_jellyfin_data_path(dir.path());
            mgr.register(Arc::new(KeyedTask("RefreshLibrary")));
            let info = mgr.get("RefreshLibrary").expect("registered");
            assert!(info.last_execution_result.is_none(), "{body:?}");
        }
    }

    /// A history file missing a time or the status reads them as upstream's
    /// `JsonSerializer` does: `DateTime.MinValue` and `Completed`.
    #[test]
    fn a_jellyfin_history_file_missing_members_reads_their_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_jellyfin_task_file(dir.path(), br#"{"Name":"Scan Media Library"}"#);
        let mgr = FerrofinTaskManager::new();
        mgr.set_jellyfin_data_path(dir.path());
        mgr.register(Arc::new(KeyedTask("RefreshLibrary")));
        let result = mgr
            .get("RefreshLibrary")
            .expect("info")
            .last_execution_result
            .expect("result");
        let min = ferrofin_model::json::datetime::dotnet_min();
        assert_eq!(
            (result.start_time_utc, result.end_time_utc, result.status),
            (min, min, TaskCompletionStatus::Completed)
        );
        assert_eq!(result.name.as_deref(), Some("Scan Media Library"));
    }

    /// What Jellyfin 12.4 saved for "Scan Media Library" after its dashboard
    /// set a weekly and an interval trigger, verbatim.
    const JELLYFIN_TRIGGERS: &str = r#"[{"Type":"WeeklyTrigger","TimeOfDayTicks":36000000000,"DayOfWeek":"Tuesday","MaxRuntimeTicks":72000000000},{"Type":"IntervalTrigger","IntervalTicks":216000000000}]"#;

    /// An adopted Jellyfin's saved triggers are the task's until they are
    /// saved here; from then on Ferrofin's own win, across a restart, and the
    /// file is never written.
    #[tokio::test]
    async fn an_adopted_jellyfin_trigger_file_applies_until_triggers_are_saved_here() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config");
        let file = write_jellyfin_task_file(&config, JELLYFIN_TRIGGERS.as_bytes());
        let store = config.join("task_triggers.json");
        let boot = |mgr: &FerrofinTaskManager| {
            mgr.set_trigger_store(store.clone());
            mgr.set_jellyfin_config_path(&config);
            mgr.register(Arc::new(KeyedTask("RefreshLibrary")));
        };

        let mgr = FerrofinTaskManager::new();
        boot(&mgr);
        let adopted: Vec<TaskTriggerInfo> =
            serde_json::from_str(JELLYFIN_TRIGGERS).expect("triggers");
        assert_eq!(mgr.get("RefreshLibrary").expect("info").triggers, adopted);
        assert_eq!(
            adopted[0].day_of_week,
            Some(ferrofin_model::dto::DayOfWeek::Tuesday)
        );

        let own = vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::StartupTrigger,
            ..TaskTriggerInfo::default()
        }];
        mgr.set_triggers("RefreshLibrary", &own).expect("set");
        let restarted = FerrofinTaskManager::new();
        boot(&restarted);
        assert_eq!(restarted.get("RefreshLibrary").expect("info").triggers, own);
        assert_eq!(
            std::fs::read(&file).expect("read"),
            JELLYFIN_TRIGGERS.as_bytes()
        );
    }

    /// `LoadTriggerSettings`: a `null` file means the defaults, a `null`
    /// entry is dropped and `[]` means no triggers. A file Ferrofin cannot
    /// use (malformed, or naming a trigger type or weekday no trigger has) is
    /// skipped for the defaults, where upstream fails to start.
    #[rstest::rstest]
    #[case::null_file(b"null", &[TaskTriggerInfoType::StartupTrigger])]
    #[case::null_entry(
        br#"[null,{"Type":"IntervalTrigger","IntervalTicks":36000000000}]"#,
        &[TaskTriggerInfoType::IntervalTrigger]
    )]
    #[case::empty_list(b"[]", &[])]
    #[case::empty_file(b"", &[TaskTriggerInfoType::StartupTrigger])]
    #[case::malformed(b"{not json", &[TaskTriggerInfoType::StartupTrigger])]
    #[case::unnamed_type_name(br#"[{"Type":"BogusTrigger"}]"#, &[TaskTriggerInfoType::StartupTrigger])]
    #[case::unnamed_type_value(br#"[{"Type":7}]"#, &[TaskTriggerInfoType::StartupTrigger])]
    #[case::unnamed_weekday(
        br#"[{"Type":"WeeklyTrigger","DayOfWeek":9}]"#,
        &[TaskTriggerInfoType::StartupTrigger]
    )]
    fn an_adopted_jellyfin_trigger_file_is_read_as_upstream_reads_it(
        #[case] body: &[u8],
        #[case] types: &[TaskTriggerInfoType],
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = ferrofin_traits::tasks::task_id_for_key("startup");
        let name = uuid::Uuid::parse_str(&id)
            .expect("id")
            .hyphenated()
            .to_string();
        let tasks = dir.path().join("ScheduledTasks");
        std::fs::create_dir_all(&tasks).expect("mkdir");
        std::fs::write(tasks.join(format!("{name}.js")), body).expect("write");
        let mgr = FerrofinTaskManager::new();
        mgr.set_jellyfin_config_path(dir.path());
        mgr.register(Arc::new(StartupTask {
            runs: Arc::new(AtomicU32::new(0)),
        }));
        let triggers = mgr.get("startup").expect("registered").triggers;
        let got: Vec<_> = triggers.iter().map(|t| t.type_).collect();
        assert_eq!(got, types);
    }

    /// A restart must not reset the interval clock.
    ///
    /// The cadence is anchored on the last COMPLETION, which is persisted, so a
    /// task that is overdue when the process starts fires immediately and one
    /// that ran recently does not fire early. Including the scheduler's own
    /// start time in that anchor meant a 24-hour task on a server rebooted
    /// every 12 hours never ran at all — and that is the bug the merge-versions
    /// tasks work around with a `StartupTrigger` they call a deliberate
    /// divergence.
    #[test]
    fn a_restart_does_not_restart_the_interval_cadence() {
        let boot = Utc
            .with_ymd_and_hms(2026, 7, 1, 12, 0, 0)
            .single()
            .expect("ts");
        let daily = TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(24 * 3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        };
        let now = boot + chrono::Duration::minutes(1);

        // Completed 25 hours ago: overdue, so it fires a minute after boot
        // rather than 24 hours later.
        let stale = boot - chrono::Duration::hours(25);
        assert!(
            trigger_due(&daily, "TestTask", now, None, Some(stale), boot, None),
            "an overdue task must fire despite the restart"
        );

        // Completed an hour ago: NOT due, however many times we reboot. The old
        // anchor made this fire 24h after boot, i.e. 25h after the last run.
        let recent = boot - chrono::Duration::hours(1);
        assert!(
            !trigger_due(&daily, "TestTask", now, None, Some(recent), boot, None),
            "a recently-run task must not fire early after a restart"
        );
        // The anchor is the run, not the boot: the run was an hour BEFORE boot,
        // so the next fire is 23h after boot — not 24h after it.
        assert!(
            !trigger_due(
                &daily,
                "TestTask",
                boot + chrono::Duration::hours(22),
                None,
                Some(recent),
                boot,
                None
            ),
            "23h since the run is not yet a day"
        );
        assert!(
            trigger_due(
                &daily,
                "TestTask",
                boot + chrono::Duration::hours(23),
                None,
                Some(recent),
                boot,
                None
            ),
            "24h since the run, which is 23h after boot"
        );
    }

    /// The never-run tasks are spread, not released together.
    ///
    /// A fresh install — and the first boot of an adopted Jellyfin database,
    /// which carries no Ferrofin task-result file — puts every interval task on
    /// the never-run branch at once. Thirteen of them, including the library
    /// scan and both merge passes, all spawned from one sweep.
    #[test]
    fn never_run_tasks_do_not_all_become_due_at_the_same_moment() {
        let keys = [
            "RefreshLibrary",
            "MediaSegmentScan",
            "AudioNormalization",
            "DownloadSubtitles",
            "RefreshPeople",
            "OptimizeDatabase",
            "MergeMoviesTask",
            "MergeEpisodesTask",
        ];
        let delays: Vec<_> = keys.iter().map(|k| first_run_delay(k)).collect();
        let distinct: std::collections::HashSet<_> = delays.iter().collect();
        assert!(
            distinct.len() > keys.len() / 2,
            "the spread must actually separate them: {delays:?}"
        );
        for d in &delays {
            assert!(
                *d >= FIRST_RUN_DELAY && *d < FIRST_RUN_DELAY + chrono::TimeDelta::hours(1),
                "within the hour after the base delay: {d:?}"
            );
        }
        // Deterministic: a restart must not re-roll a task's slot, or repeated
        // reboots could starve whichever task keeps landing late.
        assert_eq!(first_run_delay("RefreshLibrary"), delays[0]);
    }

    /// A task that has never completed is due about an hour after startup, not
    /// a whole interval later (upstream's `lastResult is null` branch).
    #[test]
    fn a_never_run_interval_task_is_due_an_hour_after_startup() {
        let boot = Utc
            .with_ymd_and_hms(2026, 7, 1, 12, 0, 0)
            .single()
            .expect("ts");
        let daily = TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(24 * 3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        };
        // Its own jittered slot, not a bare hour — see `first_run_delay`.
        let due_at = first_run_delay("TestTask");
        assert!(!trigger_due(
            &daily,
            "TestTask",
            boot + due_at - chrono::Duration::minutes(1),
            None,
            None,
            boot,
            None
        ));
        assert!(
            trigger_due(&daily, "TestTask", boot + due_at, None, None, boot, None),
            "about an hour, not a whole interval"
        );
        // And emphatically not a whole interval later.
        assert!(due_at < chrono::TimeDelta::hours(2), "{due_at:?}");
    }

    #[test]
    fn interval_trigger_due_after_interval_from_latest_reference() {
        let start = Utc
            .with_ymd_and_hms(2026, 7, 1, 0, 0, 0)
            .single()
            .expect("ts");
        // TWO hours, deliberately not one: with a 1-hour interval these
        // assertions were indistinguishable from the never-run
        // `first_run_delay` branch, and passed whether or not the interval
        // logic worked at all.
        let trigger = TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(2 * 3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        };

        // A recent run end pushes the next fire out.
        let run_end = start + chrono::Duration::minutes(45);
        let now = start + chrono::Duration::hours(1);
        assert!(!trigger_due(
            &trigger,
            "TestTask",
            now,
            None,
            Some(run_end),
            start,
            None
        ));
        // Due exactly one interval after the run END — not after the boot.
        let now = run_end + chrono::Duration::hours(2);
        assert!(trigger_due(
            &trigger,
            "TestTask",
            now,
            None,
            Some(run_end),
            start,
            None
        ));

        // Missing/zero interval never fires.
        let no_interval = TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            ..TaskTriggerInfo::default()
        };
        assert!(!trigger_due(
            &no_interval,
            "TestTask",
            now,
            None,
            None,
            start,
            None
        ));
    }

    #[test]
    fn daily_trigger_due_once_per_day_at_time_of_day() {
        use chrono::{Local, TimeZone as _};

        // Anchor "today at 03:00 local" from a fixed local date.
        let scheduled_local = Local
            .with_ymd_and_hms(2026, 7, 1, 3, 0, 0)
            .single()
            .expect("ts");
        let scheduled = scheduled_local.with_timezone(&Utc);
        let start = scheduled - chrono::Duration::hours(6);
        let trigger = TaskTriggerInfo {
            type_: TaskTriggerInfoType::DailyTrigger,
            time_of_day_ticks: Some(3 * 3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        };

        // Before 03:00 local — not due.
        assert!(!trigger_due(
            &trigger,
            "TestTask",
            scheduled - chrono::Duration::minutes(5),
            None,
            None,
            start,
            None
        ));
        // After 03:00 local, never fired — due.
        let now = scheduled + chrono::Duration::minutes(5);
        assert!(trigger_due(
            &trigger, "TestTask", now, None, None, start, None
        ));
        // Already fired for this occurrence — not due again.
        assert!(!trigger_due(
            &trigger,
            "TestTask",
            now,
            Some(now),
            None,
            start,
            None
        ));
        // Next day, same wall time — due again.
        let tomorrow = now + chrono::Duration::days(1);
        assert!(trigger_due(
            &trigger,
            "TestTask",
            tomorrow,
            Some(now),
            None,
            start,
            None
        ));
        // An occurrence that predates scheduler start never fires: a boot at
        // noon must not immediately run a daily-at-3am task.
        let late_start = scheduled + chrono::Duration::hours(9);
        assert!(!trigger_due(
            &trigger,
            "TestTask",
            late_start + chrono::Duration::minutes(5),
            None,
            None,
            late_start,
            None
        ));
    }

    #[test]
    fn saving_triggers_does_not_re_fire_todays_daily_occurrence() {
        use chrono::{Local, TimeZone as _};

        // Daily at 02:00 local; the server booted yesterday, so scheduler start
        // predates today's occurrence and the task already ran at 02:00.
        let scheduled = Local
            .with_ymd_and_hms(2026, 7, 1, 2, 0, 0)
            .single()
            .expect("ts")
            .with_timezone(&Utc);
        let start = scheduled - chrono::Duration::days(1);
        let trigger = TaskTriggerInfo {
            type_: TaskTriggerInfoType::DailyTrigger,
            time_of_day_ticks: Some(2 * 3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        };
        // 20:00 the same evening — an admin saves this task's schedule, which
        // clears the fire history (`last_fire` is gone) and stamps
        // `triggers_since`.
        let saved_at = scheduled + chrono::Duration::hours(18);
        let now = saved_at + chrono::Duration::seconds(30);

        // Without the save floor the cleared history makes this morning's
        // occurrence look due again — the bug this guards.
        assert!(
            trigger_due(&trigger, "TestTask", now, None, None, start, None),
            "precondition: a cleared fire history alone makes the past occurrence due"
        );
        // With it, today's occurrence stays spent.
        assert!(!trigger_due(
            &trigger,
            "TestTask",
            now,
            None,
            None,
            start,
            Some(saved_at)
        ));
        // Tomorrow's occurrence still fires.
        let tomorrow = scheduled + chrono::Duration::days(1) + chrono::Duration::minutes(5);
        assert!(trigger_due(
            &trigger,
            "TestTask",
            tomorrow,
            None,
            None,
            start,
            Some(saved_at)
        ));
        // An interval trigger is unaffected by the save (upstream's
        // `IntervalTrigger.Start` re-arms a due interval after a reload).
        let interval = TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        };
        assert!(trigger_due(
            &interval,
            "TestTask",
            now,
            None,
            None,
            start,
            Some(saved_at)
        ));
    }

    #[test]
    fn weekly_trigger_requires_matching_weekday() {
        use chrono::{Datelike as _, Local, TimeZone as _};
        use ferrofin_model::dto::DayOfWeek;

        // 2026-07-01 is a Wednesday.
        let scheduled_local = Local
            .with_ymd_and_hms(2026, 7, 1, 3, 0, 0)
            .single()
            .expect("ts");
        assert_eq!(scheduled_local.weekday(), chrono::Weekday::Wed);
        let scheduled = scheduled_local.with_timezone(&Utc);
        let start = scheduled - chrono::Duration::hours(6);
        let now = scheduled + chrono::Duration::minutes(5);

        let wednesday = TaskTriggerInfo {
            type_: TaskTriggerInfoType::WeeklyTrigger,
            time_of_day_ticks: Some(3 * 3600 * TICKS_PER_SECOND),
            day_of_week: Some(DayOfWeek::Wednesday),
            ..TaskTriggerInfo::default()
        };
        assert!(trigger_due(
            &wednesday, "TestTask", now, None, None, start, None
        ));

        let thursday = TaskTriggerInfo {
            day_of_week: Some(DayOfWeek::Thursday),
            ..wednesday
        };
        assert!(!trigger_due(
            &thursday, "TestTask", now, None, None, start, None
        ));

        // Weekly without a day never fires.
        let dayless = TaskTriggerInfo {
            day_of_week: None,
            ..wednesday
        };
        assert!(!trigger_due(
            &dayless, "TestTask", now, None, None, start, None
        ));
    }

    #[tokio::test]
    async fn scheduler_fires_startup_triggers_and_cancels_overruns() {
        let mgr = FerrofinTaskManager::new();
        let runs = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(StartupTask { runs: runs.clone() }));

        let handle = mgr.start_scheduler();
        wait_for_run(&runs, "startup never fired").await;
        // Exactly once: registering before the scheduler must fire from the
        // startup snapshot only, never also from `register`.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        handle.abort();

        // Overrun: a run whose trigger caps runtime is asked to stop by a
        // sweep once the cap has passed, and recorded as Cancelled when it
        // stops (upstream's `CancelAfter` surfaces as
        // `OperationCanceledException`).
        let mgr = FerrofinTaskManager::new();
        let gate = Arc::new(tokio::sync::Notify::new());
        mgr.register(Arc::new(GatedTask { gate }));
        let cap = vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(3600 * TICKS_PER_SECOND),
            max_runtime_ticks: Some(1), // 100 ns — instantly overrun
            ..TaskTriggerInfo::default()
        }];
        mgr.set_triggers("gated", &cap).expect("set");
        // Started by that trigger, so its limit applies.
        mgr.queue_scheduled("gated", "schedule", Some(1))
            .expect("queued");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let start = Utc::now() - chrono::Duration::hours(1);
        mgr.scheduler_sweep(start, Utc::now());
        assert_eq!(mgr.get("gated").expect("info").state, TaskState::Cancelling);
        assert_eq!(
            idle_result(&mgr, "gated").await.status,
            TaskCompletionStatus::Cancelled
        );
    }

    /// `TaskOptions.MaxRuntimeTicks` belongs to the invocation the trigger
    /// starts: a manual run, or a run started by a trigger with no limit, is
    /// never stopped because another trigger of the task has one, and a run
    /// queued behind a busy task keeps its own trigger's limit.
    #[tokio::test]
    async fn a_runs_time_limit_is_the_firing_triggers_not_the_tasks() {
        let mgr = FerrofinTaskManager::new();
        let gate = Arc::new(tokio::sync::Notify::new());
        mgr.register(Arc::new(GatedTask { gate: gate.clone() }));
        let capped = TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(3600 * TICKS_PER_SECOND),
            max_runtime_ticks: Some(1), // 100 ns — instantly overrun
            ..TaskTriggerInfo::default()
        };
        let uncapped = TaskTriggerInfo {
            max_runtime_ticks: None,
            ..capped
        };
        mgr.set_triggers("gated", &[capped, uncapped]).expect("set");
        let hour_ago = Utc::now() - chrono::Duration::hours(1);
        let settle = || tokio::time::sleep(std::time::Duration::from_millis(20));

        // A manual run is unlimited.
        mgr.queue("gated").expect("queued");
        settle().await;
        mgr.scheduler_sweep(hour_ago, Utc::now());
        assert_eq!(mgr.get("gated").expect("info").state, TaskState::Running);

        // A request queued while it runs, from the capped trigger, waits.
        mgr.queue_scheduled("gated", "schedule", Some(1))
            .expect("remembered");
        gate.notify_one();
        settle().await;
        // The manual run ended; the queued one started with the capped
        // trigger's limit and is now past it.
        assert_eq!(mgr.get("gated").expect("info").state, TaskState::Running);
        mgr.scheduler_sweep(hour_ago, Utc::now());
        assert_eq!(mgr.get("gated").expect("info").state, TaskState::Cancelling);
        assert_eq!(
            idle_result(&mgr, "gated").await.status,
            TaskCompletionStatus::Cancelled
        );

        // A run the unlimited trigger starts is not stopped.
        mgr.queue_scheduled("gated", "schedule", None)
            .expect("queued");
        settle().await;
        mgr.scheduler_sweep(hour_ago, Utc::now());
        assert_eq!(mgr.get("gated").expect("info").state, TaskState::Running);
        mgr.cancel("gated").expect("cancel");
    }

    /// `ScheduledTaskWorker.Dispose`: a run the shutdown cuts off is recorded
    /// as Aborted (jellyfin-web: "Aborted by server shutdown") and kept for
    /// the next boot; an idle task gets no result; and nothing starts
    /// afterwards, neither a request nor a due trigger nor one queued behind
    /// the busy task.
    #[tokio::test]
    async fn shutdown_records_a_running_task_as_aborted_and_starts_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("task_results.json");
        let mgr = FerrofinTaskManager::new();
        mgr.set_result_store(store.clone());
        mgr.register(Arc::new(GatedTask {
            gate: Arc::new(tokio::sync::Notify::new()),
        }));
        let runs = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(CountingTask {
            runs: runs.clone(),
            fail: false,
            hidden: false,
        }));
        let due_now = TaskTriggerInfo {
            type_: TaskTriggerInfoType::IntervalTrigger,
            interval_ticks: Some(TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        };
        mgr.set_triggers("counting", &[due_now]).expect("set");
        mgr.queue("gated").expect("queued");
        mgr.queue_scheduled("gated", "schedule", None)
            .expect("remembered");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        mgr.shutdown().await;

        let info = mgr.get("gated").expect("info");
        assert_eq!(info.state, TaskState::Idle);
        assert_eq!(
            info.last_execution_result.expect("result").status,
            TaskCompletionStatus::Aborted
        );
        assert!(
            mgr.get("counting")
                .expect("info")
                .last_execution_result
                .is_none()
        );
        assert!(mgr.queue("counting").is_err());
        mgr.scheduler_sweep(Utc::now() - chrono::Duration::days(1), Utc::now());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert_eq!(mgr.get("gated").expect("info").state, TaskState::Idle);
        assert_eq!(mgr.get("counting").expect("info").state, TaskState::Idle);

        let next_boot = FerrofinTaskManager::new();
        next_boot.set_result_store(store);
        next_boot.register(Arc::new(GatedTask {
            gate: Arc::new(tokio::sync::Notify::new()),
        }));
        let restored = next_boot
            .get("gated")
            .expect("info")
            .last_execution_result
            .expect("restored result");
        assert_eq!(restored.status, TaskCompletionStatus::Aborted);
    }

    /// A run already stopping when the server shuts down is only waited on:
    /// it records its own Cancelled, as upstream's Dispose records Aborted
    /// only for a worker that was `Running`.
    #[tokio::test]
    async fn shutdown_lets_a_stopping_run_record_its_own_result() {
        let mgr = FerrofinTaskManager::new();
        mgr.register(Arc::new(GatedTask {
            gate: Arc::new(tokio::sync::Notify::new()),
        }));
        mgr.queue("gated").expect("queued");
        until_progress(&mgr, "gated", 25.0).await;
        mgr.cancel("gated").expect("cancel");

        mgr.shutdown().await;

        let info = mgr.get("gated").expect("info");
        assert_eq!(info.state, TaskState::Idle);
        assert_eq!(
            info.last_execution_result.expect("result").status,
            TaskCompletionStatus::Cancelled
        );
    }

    /// A run with no spawned handle (`run_now`, which runs in its caller) is
    /// recorded as Aborted by shutdown too, as upstream records any running
    /// worker whatever started it.
    #[tokio::test]
    async fn shutdown_records_a_run_now_run_as_aborted() {
        let mgr = FerrofinTaskManager::new();
        mgr.register(Arc::new(GatedTask {
            gate: Arc::new(tokio::sync::Notify::new()),
        }));
        let caller = tokio::spawn({
            let mgr = mgr.clone();
            async move { mgr.run_now("gated").await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(mgr.get("gated").expect("info").state, TaskState::Running);

        mgr.shutdown().await;

        let info = mgr.get("gated").expect("info");
        assert_eq!(info.state, TaskState::Idle);
        assert_eq!(
            info.last_execution_result.expect("result").status,
            TaskCompletionStatus::Aborted
        );
        caller.abort();
    }

    #[tokio::test]
    async fn trait_delegates() {
        use ferrofin_traits::tasks::{TaskManager, task_id_for_key};

        // The trait seam addresses tasks by their WIRE id
        // (`ScheduledTaskWorker.Id`), never by the key — the C# controller's
        // lookup is `string.Equals(i.Id, taskId, OrdinalIgnoreCase)`.
        let id = task_id_for_key("counting");
        let mgr = FerrofinTaskManager::new();
        let runs = Arc::new(AtomicU32::new(0));
        mgr.register(Arc::new(CountingTask {
            runs: runs.clone(),
            fail: false,
            hidden: false,
        }));

        // `get_tasks` mirrors the inherent list; `get_task` hits / misses.
        let tasks = TaskManager::get_tasks(&mgr).await.expect("tasks");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id.as_deref(), Some(id.as_str()));
        assert_eq!(tasks[0].key.as_deref(), Some("counting"));
        assert!(
            TaskManager::get_task(&mgr, &id)
                .await
                .expect("get")
                .is_some()
        );
        // Case-insensitive, exactly as `OrdinalIgnoreCase` is.
        assert!(
            TaskManager::get_task(&mgr, &id.to_uppercase())
                .await
                .expect("get")
                .is_some()
        );
        // The KEY is not an id: Jellyfin 404s on it, so Ferrofin must too.
        assert!(
            TaskManager::get_task(&mgr, "counting")
                .await
                .expect("get")
                .is_none()
        );
        assert!(
            TaskManager::get_task(&mgr, "nope")
                .await
                .expect("get")
                .is_none()
        );

        // `start_task` queues it; poll for the completed result.
        TaskManager::start_task(&mgr, &id).await.expect("start");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let result = loop {
            let info = TaskManager::get_task(&mgr, &id)
                .await
                .expect("get")
                .expect("info");
            if let Some(result) = info.last_execution_result {
                break result;
            }
            assert!(std::time::Instant::now() < deadline, "task never finished");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(result.status, TaskCompletionStatus::Completed);
        // `TaskResult.Id` is the same wire id, `TaskResult.Key` the key
        // (`ScheduledTaskWorker.OnTaskCompleted`).
        assert_eq!(result.id.as_deref(), Some(id.as_str()));
        assert_eq!(result.key.as_deref(), Some("counting"));

        // Cancel and trigger updates delegate; an unknown id is NotFound.
        TaskManager::cancel_task(&mgr, &id).await.expect("cancel");
        let triggers = vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::StartupTrigger,
            ..TaskTriggerInfo::default()
        }];
        TaskManager::update_triggers(&mgr, &id, &triggers)
            .await
            .expect("update");
        assert_eq!(
            TaskManager::get_task(&mgr, &id)
                .await
                .expect("get")
                .expect("info")
                .triggers
                .len(),
            1
        );
        for miss in ["nope", "counting"] {
            assert!(matches!(
                TaskManager::start_task(&mgr, miss).await,
                Err(ServiceError::NotFound(_))
            ));
            assert!(matches!(
                TaskManager::cancel_task(&mgr, miss).await,
                Err(ServiceError::NotFound(_))
            ));
            assert!(matches!(
                TaskManager::update_triggers(&mgr, miss, &triggers).await,
                Err(ServiceError::NotFound(_))
            ));
        }
    }

    struct CultureTask {
        captured: std::sync::Mutex<Vec<String>>,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        finished: tokio::sync::Notify,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for CultureTask {
        fn key(&self) -> &str {
            "culture"
        }
        fn name(&self) -> &str {
            "Culture task"
        }
        fn description(&self) -> &str {
            "Captures queued refresh context"
        }
        fn category(&self) -> &str {
            "Test"
        }
        async fn execute(&self, _: &TaskProgress) -> Result<(), ServiceError> {
            self.captured
                .lock()
                .unwrap()
                .push(ferrofin_util::current_culture::capture());
            self.started.notify_one();
            self.release.notified().await;
            self.captured
                .lock()
                .unwrap()
                .push(ferrofin_util::current_culture::capture());
            self.finished.notify_one();
            Ok(())
        }
    }

    #[tokio::test]
    async fn library_refresh_scheduled_task_inherits_the_starting_request_culture() {
        let manager = FerrofinTaskManager::new();
        let task = Arc::new(CultureTask {
            captured: std::sync::Mutex::new(Vec::new()),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            finished: tokio::sync::Notify::new(),
        });
        manager.register(task.clone());
        ferrofin_util::current_culture::scope("sv".into(), async {
            manager.queue("culture").unwrap();
        })
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), task.started.notified())
            .await
            .unwrap();
        assert_eq!(manager.get("culture").unwrap().state, TaskState::Running);
        task.release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), task.finished.notified())
            .await
            .unwrap();
        assert_eq!(*task.captured.lock().unwrap(), ["sv", "sv"]);
    }

    /// `ExecuteQueuedTasks` runs in the completing worker's context: a request
    /// queued under another culture starts with the finishing run's, not the
    /// producer's.
    #[tokio::test]
    async fn a_drained_run_inherits_the_completing_workers_culture() {
        let manager = FerrofinTaskManager::new();
        let task = Arc::new(CultureTask {
            captured: std::sync::Mutex::new(Vec::new()),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            finished: tokio::sync::Notify::new(),
        });
        manager.register(task.clone());
        let wait = std::time::Duration::from_secs(2);
        ferrofin_util::current_culture::scope("sv".into(), async {
            manager.queue("culture").unwrap();
        })
        .await;
        tokio::time::timeout(wait, task.started.notified())
            .await
            .unwrap();
        ferrofin_util::current_culture::scope("de".into(), async {
            manager
                .queue_scheduled("culture", "schedule", None)
                .unwrap();
        })
        .await;
        task.release.notify_one();
        tokio::time::timeout(wait, task.finished.notified())
            .await
            .unwrap();
        tokio::time::timeout(wait, task.started.notified())
            .await
            .unwrap();
        assert_eq!(task.captured.lock().unwrap()[2], "sv");
        task.release.notify_one();
    }

    /// A zone with one standard and one daylight offset and a single pair of
    /// transitions, so the DST edges are testable on any host. It maps wall-clock
    /// times the way chrono's `Local` does on real tzdata, so the tests pin what
    /// production sees:
    /// - a time strictly inside the spring-forward gap is `None`;
    /// - the gap's start reads with the standard offset;
    /// - the whole fall-back overlap, both ends included, is `Ambiguous`, its two
    ///   instants listed by offset, smaller first.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct DstZone {
        standard: i32,
        daylight: i32,
        /// The UTC instants daylight time starts and ends.
        spring: chrono::NaiveDateTime,
        fall: chrono::NaiveDateTime,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct DstOffset {
        zone: DstZone,
        seconds: i32,
    }

    impl chrono::Offset for DstOffset {
        fn fix(&self) -> chrono::FixedOffset {
            chrono::FixedOffset::east_opt(self.seconds).unwrap()
        }
    }

    /// The wall-clock time `seconds` east of UTC shows at the UTC instant `utc`.
    fn wall_at(utc: chrono::NaiveDateTime, seconds: i32) -> chrono::NaiveDateTime {
        utc + chrono::TimeDelta::seconds(seconds.into())
    }

    impl DstZone {
        fn offset(self, seconds: i32) -> DstOffset {
            DstOffset {
                zone: self,
                seconds,
            }
        }

        fn in_daylight(self, utc: chrono::NaiveDateTime) -> bool {
            if self.spring < self.fall {
                (self.spring..self.fall).contains(&utc)
            } else {
                // Southern hemisphere: daylight time spans the new year.
                utc >= self.spring || utc < self.fall
            }
        }
    }

    impl chrono::TimeZone for DstZone {
        type Offset = DstOffset;

        fn from_offset(offset: &DstOffset) -> Self {
            offset.zone
        }

        fn offset_from_local_date(
            &self,
            local: &chrono::NaiveDate,
        ) -> chrono::MappedLocalTime<DstOffset> {
            self.offset_from_local_datetime(&local.and_time(chrono::NaiveTime::MIN))
        }

        fn offset_from_local_datetime(
            &self,
            local: &chrono::NaiveDateTime,
        ) -> chrono::MappedLocalTime<DstOffset> {
            let (standard, daylight) = (self.offset(self.standard), self.offset(self.daylight));
            let gap = (
                wall_at(self.spring, self.standard),
                wall_at(self.spring, self.daylight),
            );
            let overlap = (
                wall_at(self.fall, self.standard),
                wall_at(self.fall, self.daylight),
            );
            if gap.0 < *local && *local < gap.1 {
                chrono::MappedLocalTime::None
            } else if overlap.0 <= *local && *local <= overlap.1 {
                chrono::MappedLocalTime::Ambiguous(standard, daylight)
            } else if self.in_daylight(*local - chrono::TimeDelta::seconds(self.daylight.into())) {
                // Outside the gap and the overlap exactly one offset round-trips.
                chrono::MappedLocalTime::Single(daylight)
            } else {
                chrono::MappedLocalTime::Single(standard)
            }
        }

        fn offset_from_utc_date(&self, utc: &chrono::NaiveDate) -> DstOffset {
            self.offset_from_utc_datetime(&utc.and_time(chrono::NaiveTime::MIN))
        }

        fn offset_from_utc_datetime(&self, utc: &chrono::NaiveDateTime) -> DstOffset {
            self.offset(if self.in_daylight(*utc) {
                self.daylight
            } else {
                self.standard
            })
        }
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> chrono::DateTime<Utc> {
        at(y, mo, d, h, mi).and_utc()
    }

    /// Europe/Berlin in 2026: CET +1, CEST +2 from 29 March to 25 October, both at
    /// 01:00 UTC.
    const BERLIN: DstZone = DstZone {
        standard: 3600,
        daylight: 7200,
        spring: chrono::NaiveDate::from_ymd_opt(2026, 3, 29)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap(),
        fall: chrono::NaiveDate::from_ymd_opt(2026, 10, 25)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap(),
    };
    /// America/New_York in 2026: EST −5, EDT −4 from 8 March 07:00 UTC to 1
    /// November 06:00 UTC.
    const NEW_YORK: DstZone = DstZone {
        standard: -5 * 3600,
        daylight: -4 * 3600,
        spring: chrono::NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(7, 0, 0)
            .unwrap(),
        fall: chrono::NaiveDate::from_ymd_opt(2026, 11, 1)
            .unwrap()
            .and_hms_opt(6, 0, 0)
            .unwrap(),
    };
    /// Australia/Lord_Howe in 2026: +10:30, +11 from 4 October (02:00 local, 3
    /// October 15:30 UTC) to 5 April (02:00 local daylight, 4 April 15:00 UTC); a
    /// 30-minute change, with daylight time spanning the new year.
    const LORD_HOWE: DstZone = DstZone {
        standard: 10 * 3600 + 1800,
        daylight: 11 * 3600,
        spring: chrono::NaiveDate::from_ymd_opt(2026, 10, 3)
            .unwrap()
            .and_hms_opt(15, 30, 0)
            .unwrap(),
        fall: chrono::NaiveDate::from_ymd_opt(2026, 4, 4)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap(),
    };
    /// America/Nuuk in 2026: −2, −1 from 28 March 23:00 local (29 March 01:00 UTC),
    /// a gap at the end of the local day.
    const NUUK: DstZone = DstZone {
        standard: -2 * 3600,
        daylight: -3600,
        spring: chrono::NaiveDate::from_ymd_opt(2026, 3, 29)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap(),
        fall: chrono::NaiveDate::from_ymd_opt(2026, 10, 25)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap(),
    };

    fn at_time_of_day(type_: TaskTriggerInfoType, hours: i64, minutes: i64) -> TaskTriggerInfo {
        TaskTriggerInfo {
            type_,
            time_of_day_ticks: Some((hours * 3600 + minutes * 60) * TICKS_PER_SECOND),
            day_of_week: Some(ferrofin_model::dto::DayOfWeek::Sunday),
            ..TaskTriggerInfo::default()
        }
    }

    #[rstest::rstest]
    #[case::berlin_summer(BERLIN, at(2026, 7, 1, 2, 30), utc(2026, 7, 1, 0, 30))]
    #[case::berlin_winter(BERLIN, at(2026, 1, 15, 2, 30), utc(2026, 1, 15, 1, 30))]
    // Inside the gap: read with CET, so 01:30 UTC, which the clock shows as 03:30.
    #[case::berlin_gap(BERLIN, at(2026, 3, 29, 2, 30), utc(2026, 3, 29, 1, 30))]
    #[case::berlin_gap_start(BERLIN, at(2026, 3, 29, 2, 0), utc(2026, 3, 29, 1, 0))]
    // The overlap's first occurrence, in CEST.
    #[case::berlin_overlap(BERLIN, at(2026, 10, 25, 2, 30), utc(2026, 10, 25, 0, 30))]
    // 03:00 is the instant the clock falls back at; its CEST reading never happened.
    #[case::berlin_overlap_end(BERLIN, at(2026, 10, 25, 3, 0), utc(2026, 10, 25, 2, 0))]
    #[case::new_york_gap(NEW_YORK, at(2026, 3, 8, 2, 30), utc(2026, 3, 8, 7, 30))]
    #[case::new_york_overlap(NEW_YORK, at(2026, 11, 1, 1, 30), utc(2026, 11, 1, 5, 30))]
    #[case::new_york_overlap_end(NEW_YORK, at(2026, 11, 1, 2, 0), utc(2026, 11, 1, 7, 0))]
    // A 30-minute change: 02:15 sits in the 02:00–02:30 gap, read with +10:30.
    #[case::lord_howe_gap(LORD_HOWE, at(2026, 10, 4, 2, 15), utc(2026, 10, 3, 15, 45))]
    #[case::lord_howe_overlap(LORD_HOWE, at(2026, 4, 5, 1, 45), utc(2026, 4, 4, 14, 45))]
    #[case::lord_howe_overlap_end(LORD_HOWE, at(2026, 4, 5, 2, 0), utc(2026, 4, 4, 15, 30))]
    fn a_wall_clock_time_reads_as_the_clock_shows_it_or_as_upstreams_timer_reads_a_gap_or_overlap(
        #[case] zone: DstZone,
        #[case] wall: chrono::NaiveDateTime,
        #[case] expected: chrono::DateTime<Utc>,
    ) {
        assert_eq!(wall_clock_occurrence(&zone, wall), expected);
    }

    #[test]
    fn daily_and_weekly_triggers_in_the_spring_forward_gap_fire_just_after_the_jump() {
        let boot = utc(2026, 3, 28, 12, 0);
        // 29 March 2026 is a Sunday, so the weekly trigger falls on the gap day too.
        for type_ in [
            TaskTriggerInfoType::DailyTrigger,
            TaskTriggerInfoType::WeeklyTrigger,
        ] {
            let trigger = at_time_of_day(type_, 2, 30);
            let due = |now, last_fire| {
                calendar_trigger_due(&BERLIN, &trigger, now, last_fire, boot, None)
            };
            // 03:00 CEST, just after the jump: 02:30 CET (01:30 UTC) is still ahead.
            assert!(!due(utc(2026, 3, 29, 1, 0), None), "{type_:?}");
            // 03:31 CEST: due, where the gap used to skip the day.
            assert!(due(utc(2026, 3, 29, 1, 31), None), "{type_:?}");
            // Once fired, not again that day, nor the next.
            assert!(
                !due(utc(2026, 3, 29, 5, 0), Some(utc(2026, 3, 29, 1, 31))),
                "{type_:?}"
            );
            assert!(
                !due(utc(2026, 3, 29, 22, 30), Some(utc(2026, 3, 29, 1, 31))),
                "{type_:?}"
            );
        }
    }

    #[test]
    fn a_gap_at_the_end_of_the_day_fires_just_after_midnight() {
        // Nuuk jumps from 23:00 to 00:00, so 23:30 on Saturday 28 March reads as
        // 00:30 on Sunday 29 March. The weekly trigger is for Saturday.
        let boot = utc(2026, 3, 28, 12, 0);
        for type_ in [
            TaskTriggerInfoType::DailyTrigger,
            TaskTriggerInfoType::WeeklyTrigger,
        ] {
            let trigger = TaskTriggerInfo {
                day_of_week: Some(ferrofin_model::dto::DayOfWeek::Saturday),
                ..at_time_of_day(type_, 23, 30)
            };
            let due =
                |now, last_fire| calendar_trigger_due(&NUUK, &trigger, now, last_fire, boot, None);
            assert!(!due(utc(2026, 3, 29, 1, 29), None), "{type_:?}");
            assert!(due(utc(2026, 3, 29, 1, 31), None), "{type_:?}");
            assert!(
                !due(utc(2026, 3, 29, 2, 0), Some(utc(2026, 3, 29, 1, 31))),
                "{type_:?}"
            );
        }
    }

    #[test]
    fn an_occurrence_missed_yesterday_is_not_caught_up() {
        // The host was suspended across yesterday's 22:00 (and Sunday 03:00): on
        // resume nothing fires until today's own occurrence.
        let boot = utc(2026, 7, 1, 12, 0);
        let daily = at_time_of_day(TaskTriggerInfoType::DailyTrigger, 22, 0);
        let weekly = at_time_of_day(TaskTriggerInfoType::WeeklyTrigger, 3, 0);
        // Suspended from Friday 3 July to Monday 6 July 07:00 UTC (09:00 CEST).
        let last = Some(utc(2026, 7, 2, 20, 0));
        assert!(!calendar_trigger_due(
            &BERLIN,
            &daily,
            utc(2026, 7, 6, 7, 0),
            last,
            boot,
            None
        ));
        // Monday 00:30 CEST, the day after the weekly trigger's Sunday.
        assert!(!calendar_trigger_due(
            &BERLIN,
            &weekly,
            utc(2026, 7, 5, 22, 30),
            None,
            boot,
            None
        ));
        // Today's own occurrence still fires.
        assert!(calendar_trigger_due(
            &BERLIN,
            &daily,
            utc(2026, 7, 6, 20, 1),
            last,
            boot,
            None
        ));
    }

    #[test]
    fn a_daily_trigger_in_the_fall_back_overlap_fires_once_at_the_first_occurrence() {
        let boot = utc(2026, 10, 24, 12, 0);
        let trigger = at_time_of_day(TaskTriggerInfoType::DailyTrigger, 2, 30);
        let due =
            |now, last_fire| calendar_trigger_due(&BERLIN, &trigger, now, last_fire, boot, None);
        assert!(!due(utc(2026, 10, 25, 0, 29), None));
        assert!(due(utc(2026, 10, 25, 0, 31), None));
        // The second 02:30 (CET, 01:30 UTC) does not fire again.
        assert!(!due(
            utc(2026, 10, 25, 1, 31),
            Some(utc(2026, 10, 25, 0, 31))
        ));
    }

    #[test]
    fn a_trigger_at_the_instant_the_clock_falls_back_keeps_its_time() {
        // Generate Trickplay's default 03:00: on 25 October the clock reads 03:00
        // only once, at 02:00 UTC (CET), not an hour earlier.
        let boot = utc(2026, 10, 24, 12, 0);
        let trigger = at_time_of_day(TaskTriggerInfoType::DailyTrigger, 3, 0);
        let due = |now| calendar_trigger_due(&BERLIN, &trigger, now, None, boot, None);
        assert!(!due(utc(2026, 10, 25, 1, 30)));
        assert!(due(utc(2026, 10, 25, 2, 0)));
    }

    struct MarkerTask {
        marker: std::path::PathBuf,
        park: bool,
    }

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for MarkerTask {
        fn key(&self) -> &str {
            "ha-05-task"
        }
        fn name(&self) -> &str {
            "HA-05 Marker Task"
        }
        fn description(&self) -> &str {
            "writes a run marker"
        }
        fn category(&self) -> &str {
            "Test"
        }
        async fn execute(&self, _progress: &TaskProgress) -> Result<(), ServiceError> {
            std::fs::write(&self.marker, "ran").expect("write run marker");
            if self.park {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    struct PodGuard(Option<std::process::Child>);

    impl PodGuard {
        fn kill_and_wait(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for PodGuard {
        fn drop(&mut self) {
            self.kill_and_wait();
        }
    }

    const HA05_POD_MODE: &str = "FERROFIN_HA_POD";

    fn ha05_test_name() -> String {
        let module = module_path!();
        format!(
            "{}::ha_05_scheduled_task_runs_once_per_cluster_and_fails_over",
            module.split_once("::").map_or(module, |(_, rest)| rest)
        )
    }

    async fn ha05_pod_db() -> ferrofin_db::Database {
        let mut settings = ferrofin_db::postgres::PostgresSettings {
            host: std::env::var("FERROFIN_HA_HOST").expect("pod host"),
            port: Some(
                std::env::var("FERROFIN_HA_PORT")
                    .expect("pod port")
                    .parse()
                    .expect("port"),
            ),
            user: std::env::var("FERROFIN_HA_USER").expect("pod user"),
            name: std::env::var("FERROFIN_HA_DB").expect("pod database"),
            password: None,
            ssl_mode: None,
            ssl_root_cert: None,
        };
        let password = std::env::var("FERROFIN_HA_PASS").unwrap_or_default();
        if !password.is_empty() {
            settings.password = Some(ferrofin_model::secret::Secret::new(password));
        }
        ferrofin_db::Database::connect_postgres(&settings, Some(2), Some(128))
            .await
            .expect("pod database")
    }

    /// `HA-05`: a real pod process holds `task:<key>` and writes the shared
    /// run marker; a second pod's trigger is a no-op. After SIGKILL and an
    /// injected expiry on the database clock, the survivor runs once more and
    /// the fence grows.
    #[allow(clippy::too_many_lines)] // two processes, SIGKILL, expiry, takeover
    #[tokio::test]
    async fn ha_05_scheduled_task_runs_once_per_cluster_and_fails_over() {
        use ferrofin_db::cluster_leases;
        use ferrofin_db::cluster_sessions;
        use ferrofin_db::sql;
        use ferrofin_db::test_support::postgres::TestServer;

        if std::env::var(HA05_POD_MODE).is_ok() {
            let db = ha05_pod_db().await;
            let marker =
                std::path::PathBuf::from(std::env::var("FERROFIN_HA_MARKER").expect("marker file"));
            let manager = FerrofinTaskManager::new().with_cluster_instance(db, "ha-05-a");
            manager.register(Arc::new(MarkerTask { marker, park: true }));
            manager.queue("ha-05-task").expect("queue child task");
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db_a = test.open().await;
        let db_b = test.open().await;
        let marker_dir = tempfile::tempdir().expect("marker dir");
        let child_marker = marker_dir.path().join("child-run");
        let survivor_marker = marker_dir.path().join("survivor-run");

        // Pod A is a real process whose task writes its marker and parks.
        let exe = std::env::current_exe().expect("test binary");
        let child = std::process::Command::new(exe)
            .arg("--exact")
            .arg(ha05_test_name())
            .arg("--nocapture")
            .env(HA05_POD_MODE, "hold")
            .env("FERROFIN_HA_MARKER", &child_marker)
            .env("FERROFIN_HA_HOST", &test.settings.host)
            .env(
                "FERROFIN_HA_PORT",
                test.settings.port.unwrap_or(5432).to_string(),
            )
            .env("FERROFIN_HA_USER", &test.settings.user)
            .env("FERROFIN_HA_DB", &test.settings.name)
            .env(
                "FERROFIN_HA_PASS",
                test.settings
                    .password
                    .as_ref()
                    .map_or("", ferrofin_model::secret::Secret::expose),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn pod A");
        let mut pod = PodGuard(Some(child));

        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                if child_marker.exists() {
                    let mut connection = db_a.writer().acquire().await.expect("acquire");
                    let lease = cluster_leases::read(&mut connection, "task:ha-05-task")
                        .await
                        .expect("lease");
                    drop(connection);
                    if lease
                        .is_some_and(|lease| lease.owner_instance_id.as_deref() == Some("ha-05-a"))
                    {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("pod A holds the task lease and wrote its marker");

        // Pod B's trigger while A is alive is a no-op.
        let b = FerrofinTaskManager::new().with_cluster_instance(db_b.clone(), "ha-05-b");
        b.register(Arc::new(MarkerTask {
            marker: survivor_marker.clone(),
            park: false,
        }));
        b.queue("ha-05-task").expect("queue B");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while b.get("ha-05-task").map(|info| info.state) != Some(TaskState::Idle) {
            assert!(std::time::Instant::now() < deadline, "B's refused run ends");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !survivor_marker.exists(),
            "pod B must not run while A holds the lease"
        );

        // SIGKILL A, inject expiry on the database clock, trigger B.
        pod.kill_and_wait();
        {
            let mut connection = db_a.writer().acquire().await.expect("writer");
            let now = cluster_sessions::database_now_ms(&mut connection)
                .await
                .expect("clock");
            sql::query(r#"UPDATE "FerrofinLeases" SET "ExpiresAtMs" = ?1 WHERE "Name" = ?2"#)
                .bind(now - 1)
                .bind("task:ha-05-task")
                .execute(&mut connection)
                .await
                .expect("expire");
        }
        b.queue("ha-05-task").expect("takeover on B");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !survivor_marker.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("pod B takes over after expiry");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while b.get("ha-05-task").map(|info| info.state) != Some(TaskState::Idle) {
            assert!(
                std::time::Instant::now() < deadline,
                "B's takeover run ends"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let markers: Vec<_> = std::fs::read_dir(marker_dir.path())
            .expect("marker dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(markers.len(), 2, "one marker per run: {markers:?}");
        assert!(markers.iter().any(|name| name == "child-run"));
        assert!(markers.iter().any(|name| name == "survivor-run"));
        let mut connection = db_a.writer().acquire().await.expect("acquire");
        let lease = cluster_leases::read(&mut connection, "task:ha-05-task")
            .await
            .expect("read")
            .expect("lease");
        assert!(lease.fencing_token >= 2, "the takeover bumped the fence");
    }
}
