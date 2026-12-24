//! The Maintenance-category scheduled tasks.
//!
//! Faithful ports of the upstream maintenance `IScheduledTask`s (keys, default
//! triggers and the localization keys of their names, categories and
//! descriptions match `Emby.Server.Implementations/ScheduledTasks/Tasks/*`):
//!
//! - [`CleanActivityLogTask`] — `CleanActivityLogTask` (`CleanActivityLog`)
//! - [`DeleteCacheFileTask`] — `DeleteCacheFileTask` (`DeleteCacheFiles`)
//! - [`DeleteLogFileTask`] — `DeleteLogFileTask` (`CleanLogFiles`)
//! - [`DeleteTranscodeFileTask`] — `DeleteTranscodeFileTask` (`DeleteTranscodeFiles`)
//! - [`OptimizeDatabaseTask`] — `OptimizeDatabaseTask` (`OptimizeDatabaseTask`)
//! - [`CleanupUserDataTask`] — `CleanupUserDataTask` (`CleanupUserDataTask`)
//!
//! The C# `IProgress<double>` and `CancellationToken` both map to
//! [`TaskProgress`]: the file sweeps check
//! [`TaskProgress::stop_requested`] before each file, as upstream's
//! `ThrowIfCancellationRequested` does, since a sweep on the blocking pool
//! outlives a dropped body. Optimize database and Clean up user data check it
//! before their first statement, and Migrate Trickplay Image Location before
//! each item, where upstream's token is first observed (gl-2004).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use chrono::Utc;
use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_db::store::datetime_to_db;
use ferrofin_model::tasks::{TaskTriggerInfo, TaskTriggerInfoType};
use ferrofin_traits::activity::ActivityManager;
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::LibraryManager;
use ferrofin_traits::session::SessionManager;
use ferrofin_traits::system::ServerApplicationPaths;
use uuid::Uuid;

use crate::db_error::db_err;
use crate::translate_query::PLACEHOLDER_ID;

use super::{ScheduledTask, TaskProgress, interval_hours};

/// The upstream Maintenance category's localization key.
const MAINTENANCE: &str = "TasksMaintenanceCategory";

/// A startup trigger.
fn startup() -> TaskTriggerInfo {
    TaskTriggerInfo {
        type_: TaskTriggerInfoType::StartupTrigger,
        ..TaskTriggerInfo::default()
    }
}

// ---------------------------------------------------------------------------
// file-sweep helpers (the C# FileSystemHelper used by the cleanup tasks)
// ---------------------------------------------------------------------------

/// Recursively collects the files under `dir` that `wanted` accepts (missing
/// dir = empty). The filter runs during the walk, so a sweep holds only the
/// paths it acts on, not one per file in the tree (upstream's lazy
/// `GetFiles(…).Where(…).ToList()`).
fn files_under(dir: &Path, wanted: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                Ok(t) if t.is_file() && wanted(&path) => files.push(path),
                _ => {}
            }
        }
    }
    files
}

/// Port of `TranscodeManager.DeleteEncodedMediaCache`
/// (`TranscodeManager.cs:718-736`), which the upstream constructor runs at
/// startup: deletes every file under the transcode directory, whatever its
/// age, so the segments and outputs a crash left behind do not outlive the
/// restart. Directories stay. The `.jellyfin-transcode` marker goes with the
/// rest, as upstream, and the next `prepare_transcode_path` recreates it. A
/// directory that cannot be prepared (a conflicting marker says it is not
/// ours) is left alone. Per-file failures are logged and skipped.
///
/// Run it before any transcode job can start. Returns how many files were
/// deleted.
pub fn delete_encoded_media_cache(paths: &dyn ServerApplicationPaths) -> u64 {
    let dir = match paths.prepare_transcode_path() {
        Ok(dir) => PathBuf::from(dir),
        Err(error) => {
            tracing::error!(%error, "cannot clear the transcode cache");
            return 0;
        }
    };
    let mut deleted = 0;
    for file in files_under(&dir, &|_| true) {
        match std::fs::remove_file(&file) {
            Ok(()) => deleted += 1,
            Err(e) => tracing::warn!(path = %file.display(), error = %e, "failed to delete file"),
        }
    }
    deleted
}

/// Deletes every file under `dir` last modified before `cutoff`, then prunes
/// empty subdirectories (the root is kept). Returns how many files were
/// deleted. Per-file failures are logged and skipped (the C# helper's
/// swallow-and-log behavior). `keep` filters which file names are eligible.
/// A stop request ends the sweep before its next file, the pruning skipped.
fn delete_files_older_than(
    dir: &Path,
    cutoff: SystemTime,
    progress: &TaskProgress,
    progress_base: f64,
    progress_span: f64,
    keep: &dyn Fn(&Path) -> bool,
) -> u64 {
    if progress.stop_requested() {
        return 0;
    }
    let candidates = files_under(dir, &|f| {
        !keep(f)
            && std::fs::metadata(f)
                .and_then(|m| m.modified())
                .is_ok_and(|modified| modified < cutoff)
    });
    let total = candidates.len();
    let mut deleted = 0u64;
    for (index, file) in candidates.iter().enumerate() {
        if progress.stop_requested() {
            return deleted;
        }
        match std::fs::remove_file(file) {
            Ok(()) => deleted += 1,
            Err(e) => tracing::warn!(path = %file.display(), error = %e, "failed to delete file"),
        }
        #[allow(clippy::cast_precision_loss)]
        progress.report(progress_base + progress_span * ((index + 1) as f64 / total as f64));
    }
    delete_empty_dirs(dir, false);
    progress.report(progress_base + progress_span);
    deleted
}

/// Depth-first removal of empty directories under `dir`; removes `dir` itself
/// only when `remove_root` is set (the C# `DeleteEmptyFolders`).
fn delete_empty_dirs(dir: &Path, remove_root: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            delete_empty_dirs(&entry.path(), true);
        }
    }
    if remove_root
        && std::fs::read_dir(dir).is_ok_and(|mut e| e.next().is_none())
        && let Err(e) = std::fs::remove_dir(dir)
    {
        tracing::warn!(path = %dir.display(), error = %e, "failed to remove empty directory");
    }
}

/// Runs a blocking filesystem sweep on the blocking pool.
async fn run_sweep<F>(sweep: F) -> Result<u64, ServiceError>
where
    F: FnOnce() -> u64 + Send + 'static,
{
    tokio::task::spawn_blocking(sweep)
        .await
        .map_err(|e| ServiceError::backend(format!("file sweep panicked: {e}")))
}

// ---------------------------------------------------------------------------
// Clean Activity Log
// ---------------------------------------------------------------------------

/// "Clean Activity Log" — deletes activity log entries older than the
/// configured age. Port of `CleanActivityLogTask`.
pub struct CleanActivityLogTask {
    config: Arc<dyn ServerConfigurationManager>,
    activity: Arc<dyn ActivityManager>,
}

impl CleanActivityLogTask {
    /// Builds the task over the config (retention days) and activity seams.
    #[must_use]
    pub fn new(
        config: Arc<dyn ServerConfigurationManager>,
        activity: Arc<dyn ActivityManager>,
    ) -> Self {
        Self { config, activity }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for CleanActivityLogTask {
    fn key(&self) -> &str {
        "CleanActivityLog"
    }
    /// C# `CleanActivityLogTask` implements `IConfigurableScheduledTask`, so the
    /// `GET /ScheduledTasks` `isHidden`/`isEnabled` filters apply to it.
    fn is_configurable(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "TaskCleanActivityLog"
    }
    fn description(&self) -> &str {
        "TaskCleanActivityLogDescription"
    }
    fn category(&self) -> &str {
        MAINTENANCE
    }
    fn is_localized(&self) -> bool {
        true
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let retention_days = self
            .config
            .configuration()
            .await?
            .activity_log_retention_days;
        let Some(retention_days) = retention_days.filter(|d| *d >= 0) else {
            // The C# task throws when retention is unset/negative.
            return Err(ServiceError::invalid_input(format!(
                "Activity Log Retention days must be at least 0. Currently: {retention_days:?}"
            )));
        };
        let cutoff = Utc::now() - chrono::Duration::days(i64::from(retention_days));
        let removed = self.activity.clean(cutoff).await?;
        tracing::info!(removed, "cleaned activity log entries");
        progress.report(100.0);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Clean Cache Directory
// ---------------------------------------------------------------------------

/// How long a cache file outlives its last write before "Clean Cache
/// Directory" deletes it (C# `DateTime.UtcNow.AddDays(-30)`).
pub(crate) const CACHE_FILE_MAX_AGE: std::time::Duration = std::time::Duration::from_hours(30 * 24);

/// "Clean Cache Directory" — deletes cache files no longer needed by the
/// system. Port of `DeleteCacheFileTask`: cache files older than 30 days, temp
/// files ([`ServerApplicationPaths::temp_path`], `{cache}/temp`) older than 1
/// day, then empty-folder pruning.
pub struct DeleteCacheFileTask {
    paths: Arc<dyn ServerApplicationPaths>,
}

impl DeleteCacheFileTask {
    /// Builds the task over the application-paths seam.
    #[must_use]
    pub fn new(paths: Arc<dyn ServerApplicationPaths>) -> Self {
        Self { paths }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for DeleteCacheFileTask {
    fn key(&self) -> &str {
        "DeleteCacheFiles"
    }
    /// C# `DeleteCacheFileTask` implements `IConfigurableScheduledTask`, so the
    /// `GET /ScheduledTasks` `isHidden`/`isEnabled` filters apply to it.
    fn is_configurable(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "TaskCleanCache"
    }
    fn description(&self) -> &str {
        "TaskCleanCacheDescription"
    }
    fn category(&self) -> &str {
        MAINTENANCE
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![interval_hours(24)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let cache = PathBuf::from(self.paths.cache_path());
        let temp = PathBuf::from(self.paths.temp_path());
        let progress = progress.clone();
        let deleted = run_sweep(move || {
            let now = SystemTime::now();
            let month_old = now - CACHE_FILE_MAX_AGE;
            let day_old = now - std::time::Duration::from_hours(24);
            // The temp subtree gets the shorter retention; exclude it from the
            // 30-day cache pass so its files are judged by the 1-day cutoff.
            let temp_for_filter = temp.clone();
            let deleted = delete_files_older_than(&cache, month_old, &progress, 0.0, 90.0, &|f| {
                f.starts_with(&temp_for_filter)
            });
            deleted + delete_files_older_than(&temp, day_old, &progress, 90.0, 10.0, &|_| false)
        })
        .await?;
        tracing::info!(deleted, "cleaned cache directory");
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Clean Log Directory
// ---------------------------------------------------------------------------

/// "Clean Log Directory" — deletes log files past the configured retention.
/// Port of `DeleteLogFileTask`.
pub struct DeleteLogFileTask {
    config: Arc<dyn ServerConfigurationManager>,
    /// Reads the live retention the description is formatted with, as the C#
    /// formats `TaskCleanLogsDescription` with `LogFileRetentionDays` on every
    /// read (the async configuration seam has no synchronous read).
    retention_days: Box<dyn Fn() -> i32 + Send + Sync>,
}

impl DeleteLogFileTask {
    /// Builds the task over the config seam; `retention_days` reads the live
    /// `log_file_retention_days` formatted into the description.
    #[must_use]
    pub fn new(
        config: Arc<dyn ServerConfigurationManager>,
        retention_days: impl Fn() -> i32 + Send + Sync + 'static,
    ) -> Self {
        Self {
            config,
            retention_days: Box::new(retention_days),
        }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for DeleteLogFileTask {
    fn key(&self) -> &str {
        "CleanLogFiles"
    }
    /// C# `DeleteLogFileTask` implements `IConfigurableScheduledTask`, so the
    /// `GET /ScheduledTasks` `isHidden`/`isEnabled` filters apply to it.
    fn is_configurable(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "TaskCleanLogs"
    }
    fn description(&self) -> &str {
        "TaskCleanLogsDescription"
    }
    fn description_argument(&self) -> Option<String> {
        Some((self.retention_days)().to_string())
    }
    fn category(&self) -> &str {
        MAINTENANCE
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![interval_hours(24)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let retention_days = self.config.configuration().await?.log_file_retention_days;
        let log_dir = PathBuf::from(self.config.application_paths().log_directory_path());
        let progress = progress.clone();
        let deleted = run_sweep(move || {
            let retention_days = u64::try_from(retention_days.max(0)).unwrap_or(0);
            let cutoff =
                SystemTime::now() - std::time::Duration::from_secs(retention_days * 24 * 3600);
            // The C# task skips serilog-managed files (names starting `log_`),
            // which the logging pipeline rotates itself.
            delete_files_older_than(&log_dir, cutoff, &progress, 0.0, 100.0, &|f| {
                f.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("log_"))
            })
        })
        .await?;
        tracing::info!(deleted, "cleaned log directory");
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Clean Transcode Directory
// ---------------------------------------------------------------------------

/// "Clean Transcode Directory" — deletes transcode files more than one day
/// old. Port of `DeleteTranscodeFileTask`.
pub struct DeleteTranscodeFileTask {
    paths: Arc<dyn ServerApplicationPaths>,
    sessions: Arc<dyn SessionManager>,
}

impl DeleteTranscodeFileTask {
    /// Builds the task over the application-paths seam and the session manager
    /// (the sweep is skipped while anything is playing — deleting a live
    /// stream's segments mid-playback black-screens the client).
    #[must_use]
    pub fn new(paths: Arc<dyn ServerApplicationPaths>, sessions: Arc<dyn SessionManager>) -> Self {
        Self { paths, sessions }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for DeleteTranscodeFileTask {
    fn key(&self) -> &str {
        "DeleteTranscodeFiles"
    }
    /// C# `DeleteTranscodeFileTask` implements `IConfigurableScheduledTask`, so the
    /// `GET /ScheduledTasks` `isHidden`/`isEnabled` filters apply to it.
    fn is_configurable(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "TaskCleanTranscode"
    }
    fn description(&self) -> &str {
        "TaskCleanTranscodeDescription"
    }
    fn category(&self) -> &str {
        MAINTENANCE
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![startup(), interval_hours(24)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // Playback guard: a session started >24h ago (paused overnight, a long
        // binge) still owns files in this directory — sweeping now deletes its
        // init/segment files mid-stream. Skip; the 24h interval (and the
        // startup trigger) retries when nothing is playing.
        if self.sessions.has_active_playback().await? {
            tracing::info!("skipping transcode-directory sweep: playback is active");
            return Ok(());
        }
        let dir = PathBuf::from(
            ferrofin_traits::system::prepare_transcode_path_off_runtime(Arc::clone(&self.paths))
                .await?,
        );
        let progress = progress.clone();
        let deleted = run_sweep(move || {
            let cutoff = SystemTime::now() - std::time::Duration::from_hours(24);
            delete_files_older_than(&dir, cutoff, &progress, 0.0, 100.0, &|_| false)
        })
        .await?;
        tracing::info!(deleted, "cleaned transcode directory");
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Optimize database
// ---------------------------------------------------------------------------

/// "Optimize database" — compacts the database and truncates free space. Port
/// of `OptimizeDatabaseTask` + the SQLite provider's `RunScheduledOptimisation`
/// (WAL checkpoint truncation, `VACUUM`, truncation again). Before the
/// vacuum the task also prunes Ferrofin's own `FerrofinPlaybackSessions` rows
/// (no upstream equivalent) older than `ActivityLogRetentionDays`.
///
/// Upstream sets `temp_store=1` around its vacuum to undo its connections'
/// in-memory default. Ferrofin's bundled SQLite keeps temporary files on disk
/// already, so its vacuum copy goes to SQLite's temporary directory as
/// upstream's does (pinned by `ferrofin-db`'s `temp_store_stays_on_disk`).
///
/// Accepted divergence (owner decision, 2026-11-11): Jellyfin 12.x's
/// `OptimizeAsync` also runs a full `ANALYZE` (under `analysis_limit=0`, once
/// the library holds items), as its `RefreshDatabaseStatisticsPostScanTask`
/// does after every library scan, and Ferrofin deliberately does neither. Its
/// plan pins and `EXPLAIN QUERY PLAN` tests assume the planner has no
/// statistics (`sqlite_stat1` never exists). `PRAGMA optimize` is not run
/// either: it analyses every populated, indexed table that has none.
/// Statistics an earlier version left behind are dropped at boot
/// (`ferrofin-db`'s `Database::connect_tuned`).
///
/// Accepted divergence (owner decision, 2026-11-19): upstream's
/// `ExecuteAsync` catches whatever `RunScheduledOptimisation` throws and only
/// logs it, so a failed vacuum or checkpoint ends its run `Completed`.
/// Ferrofin returns the error, so the run is recorded `Failed` with its
/// message and a `TaskFailed` activity entry, as every release up to v1.5.1
/// did: the dashboard's "(Failed)" and Alerts entry are an administrator's
/// only sign that the database is not being compacted (a full disk, the
/// write lock held past the busy timeout). No client acts on the status.
///
/// Jellyfin bug not ported: the same `catch` records a run stopped before its
/// optimisation `Completed`; Ferrofin records it `Cancelled` (the
/// `DELETE /ScheduledTasks/Running/{taskId}` parity row). The run checks its
/// stop at its first statement only; upstream's token also reaches each later
/// statement (gl-2006).
pub struct OptimizeDatabaseTask {
    db: Database,
    sessions: Arc<dyn SessionManager>,
    library: Arc<dyn LibraryManager>,
    config: Arc<dyn ServerConfigurationManager>,
}

impl OptimizeDatabaseTask {
    /// Builds the task over the database handle (skipped while a backup
    /// snapshot holds its maintenance turn), the session manager (the
    /// vacuum is skipped while anything is playing — `VACUUM` and the
    /// truncating checkpoint take exclusive locks that fail live requests; a
    /// real mid-playback black-screen traced to exactly this window), the
    /// library manager (skipped, as upstream, while a library scan runs) and
    /// the config (the playback-metrics retention window).
    #[must_use]
    pub fn new(
        db: Database,
        sessions: Arc<dyn SessionManager>,
        library: Arc<dyn LibraryManager>,
        config: Arc<dyn ServerConfigurationManager>,
    ) -> Self {
        Self {
            db,
            sessions,
            library,
            config,
        }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for OptimizeDatabaseTask {
    fn key(&self) -> &str {
        "OptimizeDatabaseTask"
    }
    /// C# `OptimizeDatabaseTask` implements `IConfigurableScheduledTask`, so the
    /// `GET /ScheduledTasks` `isHidden`/`isEnabled` filters apply to it.
    fn is_configurable(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "TaskOptimizeDatabase"
    }
    fn description(&self) -> &str {
        "TaskOptimizeDatabaseDescription"
    }
    fn category(&self) -> &str {
        MAINTENANCE
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![interval_hours(6)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // `OptimizeDatabaseTask.ExecuteAsync`: the vacuum and the truncating
        // checkpoint hold the only writer a library scan writes through, and
        // can stall it, so the run waits for the next trigger.
        if self.library.is_scan_running() {
            tracing::info!("skipping database optimization: a library scan is running");
            return Ok(());
        }
        // Playback guard: VACUUM + wal_checkpoint(TRUNCATE) take exclusive
        // locks; concurrent requests (HLS auth, playstate) hard-fail once the
        // reader busy-timeout elapses. Skip while anything is playing — the
        // 6h interval retries soon enough.
        if self.sessions.has_active_playback().await? {
            tracing::info!("skipping database optimize/vacuum: playback is active");
            return Ok(());
        }
        // A backup snapshot holds a read for its whole copy: the truncating
        // checkpoint would wait on it through the busy timeout holding the
        // one writer, and the vacuum would grow the WAL by the database's
        // size. Skipped like the guards above. A snapshot asked for while
        // this pass runs waits for it.
        let Some(_turn) = self.db.try_maintenance_turn() else {
            tracing::info!("skipping database optimization: a database snapshot is running");
            return Ok(());
        };
        // `RunScheduledOptimisation(cancellationToken)` throws for a run already
        // stopped. Upstream's `catch (Exception)` then logs it as an error and
        // records the run Completed; here it is Cancelled (gl-2004). The
        // statements below take no token (gl-2006).
        if progress.stop_requested() {
            return Ok(());
        }
        // Playback-decision rows hold per-user, per-device history: they expire
        // with the activity log (unset keeps both), before the vacuum reclaims
        // their pages. Clean Activity Log has no default trigger; this task does.
        // A window reaching past chrono's earliest date keeps every row too.
        let retention = self
            .config
            .configuration()
            .await?
            .activity_log_retention_days;
        if let Some((days, cutoff)) = retention.filter(|d| *d >= 0).and_then(|days| {
            Utc::now()
                .checked_sub_signed(chrono::Duration::days(i64::from(days)))
                .map(|cutoff| (days, cutoff))
        }) {
            // Ferrofin's own side job: a failure must not cost the optimize.
            match crate::playback_sessions_repository::prune(&self.db, cutoff).await {
                Ok(removed) => tracing::info!(removed, days, "pruned playback-decision metrics"),
                Err(err) => tracing::warn!(
                    %err,
                    "could not prune playback-decision metrics; optimizing anyway"
                ),
            }
        }
        tracing::info!("optimizing and vacuuming the database");
        // Unlike upstream's `ExecuteAsync`, a failure below is returned, so
        // the run is recorded `Failed`: see the type's doc.
        // `OptimizeAsync` empties the log before the vacuum, which then
        // writes its copy of the database into it.
        self.db.truncate_wal().await.map_err(ServiceError::from)?;
        // Unlike upstream, no `ANALYZE`, and no `PRAGMA optimize` either:
        // see the type's doc.
        sql::query("VACUUM")
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        progress.report(75.0);
        // `PRAGMA wal_checkpoint(TRUNCATE)`, in turn with the background
        // checkpoints: the vacuum's commit has just started one, which the
        // truncation would otherwise answer busy against.
        self.db.truncate_wal().await.map_err(ServiceError::from)?;
        progress.report(100.0);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// User data cleanup task
// ---------------------------------------------------------------------------

/// How long detached user data is retained before cleanup (the C# `LimitDays`).
const USER_DATA_RETENTION_DAYS: i64 = 90;

/// "User data cleanup task" — cleans user data (watch state, favorite status,
/// …) detached from media that has been gone for at least 90 days. Port of
/// `CleanupUserDataTask`: rows parked on the placeholder item at delete time
/// (see `FerrofinItemPersistenceService`) whose `RetentionDate` passed the limit
/// are removed.
pub struct CleanupUserDataTask {
    db: Database,
}

impl CleanupUserDataTask {
    /// Builds the task over the database handle.
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self { db }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for CleanupUserDataTask {
    fn key(&self) -> &str {
        "CleanupUserDataTask"
    }
    fn name(&self) -> &str {
        "CleanupUserDataTask"
    }
    fn description(&self) -> &str {
        "CleanupUserDataTaskDescription"
    }
    fn category(&self) -> &str {
        MAINTENANCE
    }
    fn is_localized(&self) -> bool {
        true
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // Upstream's first call that observes the token is
        // `ExecuteDeleteAsync(cancellationToken)`, after two counts it only
        // logs: a run already stopped deletes nothing (gl-2004).
        if progress.stop_requested() {
            return Ok(());
        }
        let detached: i64 =
            sql::query_scalar(r#"SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1"#)
                .bind(PLACEHOLDER_ID)
                .fetch_one(self.db.pool())
                .await
                .map_err(db_err)?;
        tracing::info!(detached, "detached user-data entries");

        let cutoff = Utc::now() - chrono::Duration::days(USER_DATA_RETENTION_DAYS);
        let removed =
            crate::user_data_retention_repository::purge_expired(&self.db, &datetime_to_db(cutoff))
                .await?;
        tracing::info!(
            removed,
            days = USER_DATA_RETENTION_DAYS,
            "removed expired detached user-data entries"
        );
        progress.report(100.0);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Migrate Trickplay Image Location
// ---------------------------------------------------------------------------

/// "Migrate Trickplay Image Location" — moves existing trickplay files
/// according to the library settings. Port of `TrickplayMoveImagesTask`: pages
/// the stored trickplay infos and asks the trickplay manager to consolidate
/// each item's tiles into the configured layout.
pub struct MoveTrickplayImagesTask {
    trickplay: Arc<crate::trickplay_manager::FerrofinTrickplayManager>,
}

impl MoveTrickplayImagesTask {
    /// Builds the task over the concrete trickplay manager (the move helper is
    /// an inherent method — the C# `MoveGeneratedTrickplayDataAsync`).
    #[must_use]
    pub fn new(trickplay: Arc<crate::trickplay_manager::FerrofinTrickplayManager>) -> Self {
        Self { trickplay }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for MoveTrickplayImagesTask {
    fn key(&self) -> &str {
        "MoveTrickplayImages"
    }
    fn name(&self) -> &str {
        "TaskMoveTrickplayImages"
    }
    fn description(&self) -> &str {
        "TaskMoveTrickplayImagesDescription"
    }
    fn category(&self) -> &str {
        MAINTENANCE
    }
    fn is_localized(&self) -> bool {
        true
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        use ferrofin_traits::trickplay::TrickplayManager as _;

        const PAGE: i32 = 100;
        let mut offset = 0i32;
        let mut moved = 0usize;
        loop {
            let infos = self.trickplay.get_trickplay_items(PAGE, offset).await?;
            let count = infos.len();
            let mut seen: Vec<Uuid> = infos
                .iter()
                .filter_map(|i| Uuid::parse_str(&i.item_id).ok())
                .collect();
            seen.dedup();
            for item_id in seen {
                // `ThrowIfCancellationRequested()` before each item (gl-2004).
                if progress.stop_requested() {
                    return Ok(());
                }
                if let Err(e) = self
                    .trickplay
                    .move_generated_library_trickplay_data(item_id)
                    .await
                {
                    tracing::warn!(%item_id, error = %e, "error moving trickplay files");
                } else {
                    moved += 1;
                }
            }
            offset += PAGE;
            #[allow(clippy::cast_precision_loss)]
            progress.report((f64::from(offset) / f64::from(offset + PAGE)) * 100.0);
            if i32::try_from(count).unwrap_or(0) < PAGE {
                break;
            }
        }
        tracing::info!(moved, "trickplay migration complete");
        progress.report(100.0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use ferrofin_model::configuration::ServerConfiguration;
    use ferrofin_model::tasks::TaskTriggerInfoType;
    use ferrofin_traits::activity::{ActivityLogCreate, ActivityLogQuery, ActivityManager};
    use ferrofin_traits::configuration::ServerConfigurationManager;
    use ferrofin_traits::error::ServiceError;

    use super::*;
    use crate::playback_sessions_repository::test_rows;
    use crate::scheduled_tasks::TaskProgress;
    use crate::test_support::test_db;
    use ferrofin_db::entities::security::DeviceEntity;
    use ferrofin_db::entities::users::UserEntity;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_model::dto::SessionInfoDto;
    use ferrofin_model::session::{
        ClientCapabilities, GeneralCommand, MessageCommand, PlayRequest, PlaybackProgressInfo,
        PlaybackStartInfo, PlaybackStopInfo, PlaystateRequest, SessionMessageType, TranscodingInfo,
    };
    use ferrofin_traits::session::{AuthenticationRequest, AuthenticationResultData};

    /// A [`SessionManager`] fake for the playback-gated maintenance tasks:
    /// reports a fixed `has_active_playback`; every other method is
    /// unreachable (the tasks only consult the guard).
    struct FakePlaybackSessions(bool);

    /// A stop request ends a sweep before its next file, the empty-folder
    /// pruning included, as upstream's `ThrowIfCancellationRequested` before
    /// each delete does: a sweep on the blocking pool outlives its dropped body.
    #[test]
    fn a_sweep_stops_before_its_next_file_once_asked() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("old.tmp"), b"x").expect("write");
        std::fs::create_dir(dir.path().join("empty")).expect("mkdir");
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        let everything = SystemTime::now() + std::time::Duration::from_secs(3600);
        let deleted =
            delete_files_older_than(dir.path(), everything, &progress, 0.0, 100.0, &|_| false);
        assert_eq!(deleted, 0);
        assert!(dir.path().join("old.tmp").exists());
        assert!(dir.path().join("empty").exists(), "nothing pruned either");
        assert!(progress.was_stopped(), "the run is recorded Cancelled");
    }

    #[allow(unused_variables)] // stub bodies are unreachable!(), params deliberately unused
    #[async_trait]
    impl ferrofin_traits::session::SessionManager for FakePlaybackSessions {
        async fn has_active_playback(&self) -> Result<bool, ServiceError> {
            Ok(self.0)
        }
        async fn log_session_activity(
            &self,
            app_name: &str,
            app_version: &str,
            device_id: &str,
            device_name: &str,
            remote_endpoint: &str,
            user: Option<&UserEntity>,
        ) -> Result<SessionInfoDto, ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn on_playback_start(&self, info: &PlaybackStartInfo) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn on_playback_progress(
            &self,
            info: &PlaybackProgressInfo,
            is_automated: bool,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn on_playback_stopped(&self, info: &PlaybackStopInfo) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn report_session_ended(&self, session_id: &str) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn send_general_command(
            &self,
            controlling_session_id: &str,
            session_id: &str,
            command: &GeneralCommand,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn send_message_command(
            &self,
            controlling_session_id: &str,
            session_id: &str,
            command: &MessageCommand,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn send_play_command(
            &self,
            controlling_session_id: &str,
            session_id: &str,
            command: &PlayRequest,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn send_playstate_command(
            &self,
            controlling_session_id: &str,
            session_id: &str,
            command: &PlaystateRequest,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn send_message_to_admin_sessions(
            &self,
            message_type: SessionMessageType,
            data: &str,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn send_message_to_user_sessions(
            &self,
            user_ids: &[Uuid],
            message_type: SessionMessageType,
            data: &str,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn send_restart_required_notification(&self) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn add_additional_user(
            &self,
            session_id: &str,
            user_id: Uuid,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn remove_additional_user(
            &self,
            session_id: &str,
            user_id: Uuid,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn report_now_viewing_item(
            &self,
            session_id: &str,
            item_id: &str,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn authenticate_new_session(
            &self,
            request: &AuthenticationRequest,
        ) -> Result<AuthenticationResultData, ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn authenticate_direct(
            &self,
            request: &AuthenticationRequest,
        ) -> Result<AuthenticationResultData, ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn report_capabilities(
            &self,
            session_id: &str,
            capabilities: &ClientCapabilities,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn report_transcoding_info(
            &self,
            device_id: &str,
            info: &TranscodingInfo,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn clear_transcoding_info(&self, device_id: &str) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn get_sessions(
            &self,
            user_id: Uuid,
            device_id: Option<&str>,
            active_within_seconds: Option<i32>,
            controllable_user_to_check: Option<Uuid>,
            is_api_key: bool,
        ) -> Result<Vec<SessionInfoDto>, ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn get_session_by_authentication_token(
            &self,
            token: &str,
            device_id: &str,
            remote_endpoint: &str,
        ) -> Result<SessionInfoDto, ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn logout(&self, access_token: &str) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn logout_device(&self, device: &DeviceEntity) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn revoke_user_tokens(
            &self,
            user_id: Uuid,
            current_access_token: &str,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
        async fn close_live_stream_if_needed(
            &self,
            live_stream_id: &str,
            session_or_play_session_id: &str,
        ) -> Result<(), ServiceError> {
            unreachable!("not used by maintenance tasks")
        }
    }

    fn idle_sessions() -> Arc<dyn ferrofin_traits::session::SessionManager> {
        Arc::new(FakePlaybackSessions(false))
    }

    fn playing_sessions() -> Arc<dyn ferrofin_traits::session::SessionManager> {
        Arc::new(FakePlaybackSessions(true))
    }

    /// Seeds a playback-decision row a year old, past any test's retention.
    async fn seed_old_session(db: &Database) {
        test_rows::insert(db, "old", Utc::now() - chrono::Duration::days(365)).await;
    }

    /// A config whose `ActivityLogRetentionDays` is `days`; the database
    /// task never touches its paths.
    fn retention_days(days: Option<i32>) -> Arc<dyn ServerConfigurationManager> {
        Arc::new(FakeConfig::over(std::path::Path::new("unused"), |c| {
            c.activity_log_retention_days = days;
        }))
    }

    // -- fakes ------------------------------------------------------------

    struct FakeConfig {
        configuration: ServerConfiguration,
        paths: Arc<crate::FerrofinServerApplicationPaths>,
    }

    impl FakeConfig {
        fn over(dir: &std::path::Path, mutate: impl FnOnce(&mut ServerConfiguration)) -> Self {
            let mut configuration = crate::default_server_configuration();
            mutate(&mut configuration);
            let paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
                dir.join("data"),
                dir.join("logs"),
                dir.join("config"),
                dir.join("cache"),
                dir.join("web"),
            ));
            Self {
                configuration,
                paths,
            }
        }
    }

    #[async_trait]
    impl ServerConfigurationManager for FakeConfig {
        fn application_paths(&self) -> Arc<dyn ServerApplicationPaths> {
            Arc::clone(&self.paths) as Arc<dyn ServerApplicationPaths>
        }
        async fn configuration(&self) -> Result<Arc<ServerConfiguration>, ServiceError> {
            Ok(Arc::new(self.configuration.clone()))
        }
        async fn update_configuration(
            &self,
            _configuration: &ServerConfiguration,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
            unimplemented!("fake")
        }
        async fn update_branding(
            &self,
            _branding: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
    }

    struct FakeActivity {
        cleaned_before: Mutex<Option<DateTime<Utc>>>,
    }

    #[async_trait]
    impl ActivityManager for FakeActivity {
        async fn get_paged_result(
            &self,
            _query: &ActivityLogQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_model::activity::ActivityLogEntry>,
            ServiceError,
        > {
            unimplemented!("fake")
        }
        async fn create_entry(&self, _entry: ActivityLogCreate) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn clean(&self, before: DateTime<Utc>) -> Result<u64, ServiceError> {
            *self.cleaned_before.lock().expect("lock") = Some(before);
            Ok(3)
        }
    }

    // -- helpers ----------------------------------------------------------

    /// Creates a file with content under `dir`, returning its path.
    fn touch(dir: &std::path::Path, rel: &str) -> std::path::PathBuf {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&path, b"x").expect("write");
        path
    }

    /// Backdates a file's mtime by `days` days.
    fn backdate(path: &std::path::Path, days: u64) {
        let mtime = SystemTime::now() - std::time::Duration::from_secs(days * 24 * 3600 + 60);
        let file = std::fs::File::options()
            .append(true)
            .open(path)
            .expect("open");
        file.set_modified(mtime).expect("set mtime");
    }

    // -- Clean Activity Log ------------------------------------------------

    #[tokio::test]
    async fn clean_activity_log_uses_configured_retention() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Arc::new(FakeConfig::over(dir.path(), |c| {
            c.activity_log_retention_days = Some(10);
        }));
        let activity = Arc::new(FakeActivity {
            cleaned_before: Mutex::new(None),
        });
        let task = CleanActivityLogTask::new(config, activity.clone());
        assert_eq!(task.key(), "CleanActivityLog");
        assert_eq!(task.category(), "TasksMaintenanceCategory");
        let default_triggers = task.default_triggers();
        assert!(default_triggers.is_empty(), "{default_triggers:?}");

        task.execute(&TaskProgress::default()).await.expect("run");
        let before = activity
            .cleaned_before
            .lock()
            .expect("lock")
            .expect("cleaned");
        let expected = Utc::now() - chrono::Duration::days(10);
        assert!((before - expected).num_seconds().abs() < 5);
    }

    #[tokio::test]
    async fn clean_activity_log_rejects_missing_retention() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Arc::new(FakeConfig::over(dir.path(), |c| {
            c.activity_log_retention_days = None;
        }));
        let activity = Arc::new(FakeActivity {
            cleaned_before: Mutex::new(None),
        });
        let task = CleanActivityLogTask::new(config, activity);
        let err = task
            .execute(&TaskProgress::default())
            .await
            .expect_err("should reject");
        assert!(matches!(err, ServiceError::InvalidInput(_)));
    }

    // -- file sweeps -------------------------------------------------------

    #[tokio::test]
    async fn clean_cache_deletes_old_files_and_prunes_empty_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = FakeConfig::over(dir.path(), |_| {});
        let paths = config.application_paths();
        let cache = std::path::PathBuf::from(paths.cache_path());

        let old = touch(&cache, "sub/old.bin");
        backdate(&old, 31);
        let fresh = touch(&cache, "fresh.bin");
        let old_temp = touch(&cache, "temp/stale.tmp");
        backdate(&old_temp, 2);
        let fresh_temp = touch(&cache, "temp/live.tmp");

        let task = DeleteCacheFileTask::new(paths);
        assert_eq!(task.key(), "DeleteCacheFiles");
        assert_eq!(task.default_triggers().len(), 1);
        task.execute(&TaskProgress::default()).await.expect("run");

        assert!(!old.exists(), "30-day-old cache file should be deleted");
        assert!(fresh.exists(), "fresh cache file should remain");
        assert!(!old_temp.exists(), "day-old temp file should be deleted");
        assert!(fresh_temp.exists(), "fresh temp file should remain");
        assert!(
            !cache.join("sub").exists(),
            "emptied subdir should be pruned"
        );
        assert!(cache.exists(), "cache root should remain");
    }

    /// The walk lists only the files its filter accepts, so a sweep over a
    /// large cache holds the paths it deletes, not one per file in the tree:
    /// neither a younger file nor a keep-listed old one is listed.
    #[test]
    fn files_under_lists_only_the_wanted_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old = touch(dir.path(), "images/ab/old.webp");
        backdate(&old, 31);
        let kept = touch(dir.path(), "temp/old.tmp");
        backdate(&kept, 31);
        for rel in ["images/ab/fresh.webp", "images/cd/fresh.webp", "top.bin"] {
            touch(dir.path(), rel);
        }
        let cutoff = SystemTime::now() - CACHE_FILE_MAX_AGE;
        let temp = dir.path().join("temp");
        let wanted = |f: &Path| {
            !f.starts_with(&temp)
                && std::fs::metadata(f)
                    .and_then(|m| m.modified())
                    .is_ok_and(|modified| modified < cutoff)
        };

        assert_eq!(files_under(dir.path(), &wanted), vec![old]);
        assert_eq!(files_under(dir.path(), &|_| true).len(), 5);
        assert_eq!(
            files_under(&dir.path().join("missing"), &|_| true),
            Vec::<PathBuf>::new()
        );
    }

    #[tokio::test]
    async fn clean_logs_respects_retention_and_serilog_exclusion() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Arc::new(FakeConfig::over(dir.path(), |c| {
            c.log_file_retention_days = 3;
        }));
        let logs = std::path::PathBuf::from(config.application_paths().log_directory_path());

        let old = touch(&logs, "ferrofin-2026-01-01.log");
        backdate(&old, 4);
        let managed = touch(&logs, "log_managed.log");
        backdate(&managed, 40);
        let fresh = touch(&logs, "ferrofin-today.log");

        let task = Arc::new(DeleteLogFileTask::new(config, || 3));
        assert_eq!(task.key(), "CleanLogFiles");
        // `string.Format(GetLocalizedString("TaskCleanLogsDescription"), days)`.
        let registry = crate::scheduled_tasks::FerrofinTaskManager::new();
        registry.register(task.clone());
        assert_eq!(
            registry
                .get("CleanLogFiles")
                .expect("registered")
                .description
                .as_deref(),
            Some("Deletes log files that are more than 3 days old.")
        );
        let german = ferrofin_util::current_culture::scope_with_ui(
            "de".to_owned(),
            Some("de".to_owned()),
            async { registry.get("CleanLogFiles").expect("registered") },
        )
        .await;
        assert_eq!(
            german.description.as_deref(),
            Some("Lösche Log-Dateien, die älter als 3 Tage sind.")
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        assert!(!old.exists(), "old log should be deleted");
        assert!(managed.exists(), "serilog-style log_ files are skipped");
        assert!(fresh.exists(), "fresh log should remain");
    }

    #[tokio::test]
    async fn clean_transcodes_deletes_day_old_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = FakeConfig::over(dir.path(), |_| {});
        let paths = config.application_paths();
        let transcodes = std::path::PathBuf::from(paths.transcode_path());

        let old = touch(&transcodes, "abc/segment0.ts");
        backdate(&old, 2);
        let fresh = touch(&transcodes, "live/segment1.ts");

        let task = DeleteTranscodeFileTask::new(paths, idle_sessions());
        assert_eq!(task.key(), "DeleteTranscodeFiles");
        let trigger_types: Vec<TaskTriggerInfoType> =
            task.default_triggers().iter().map(|t| t.type_).collect();
        assert_eq!(
            trigger_types,
            vec![
                TaskTriggerInfoType::StartupTrigger,
                TaskTriggerInfoType::IntervalTrigger
            ]
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        assert!(!old.exists(), "day-old transcode file should be deleted");
        assert!(fresh.exists(), "in-flight transcode file should remain");
    }

    /// The boot purge deletes every file whatever its age and keeps the
    /// directories; a transcode directory carrying another directory's marker
    /// is not ours, so nothing in it is touched.
    #[test]
    fn delete_encoded_media_cache_clears_only_its_own_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = FakeConfig::over(dir.path(), |_| {});
        let paths = config.application_paths();
        let transcodes = std::path::PathBuf::from(paths.transcode_path());
        let fresh = touch(&transcodes, "abc/segment0.ts");
        let playlist = touch(&transcodes, "abc.m3u8");

        // The two files and the `.jellyfin-transcode` marker, as upstream.
        assert_eq!(delete_encoded_media_cache(&*paths), 3);
        assert!(!fresh.exists() && !playlist.exists());
        assert!(transcodes.join("abc").is_dir(), "directories stay");

        let kept = touch(&transcodes, "abc/segment1.ts");
        let foreign = touch(&transcodes, "media/.jellyfin-data");
        assert_eq!(delete_encoded_media_cache(&*paths), 0);
        assert!(kept.exists() && foreign.exists());
    }

    // -- Optimize database -------------------------------------------------

    #[tokio::test]
    async fn optimize_database_runs_pragmas_and_vacuum() {
        let db = test_db().await;
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            idle_sessions(),
            crate::test_support::library_manager_over(db),
            retention_days(Some(30)),
        );
        assert_eq!(task.key(), "OptimizeDatabaseTask");
        assert_eq!(
            task.default_triggers()[0].interval_ticks,
            Some(216_000_000_000)
        );
        let progress = TaskProgress::default();
        task.execute(&progress).await.expect("run");
        assert!((progress.current() - 100.0).abs() < f64::EPSILON);
    }

    /// gl-2004: a run stopped before the optimisation runs none of it, not
    /// even the prune, and is recorded Cancelled, where upstream's `catch`
    /// records it Completed.
    #[tokio::test]
    async fn a_stopped_optimisation_runs_nothing() {
        let db = test_db().await;
        seed_old_session(&db).await;
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            idle_sessions(),
            crate::test_support::library_manager_over(db.clone()),
            retention_days(Some(30)),
        );
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        task.execute(&progress).await.expect("run");
        assert!(progress.reported().is_none(), "nothing reported");
        assert!(progress.was_stopped(), "recorded Cancelled");
        assert_eq!(test_rows::remaining(&db).await, ["old"], "nor the prune");
    }

    /// Ferrofin's plan pins assume the planner has no statistics, so the
    /// run takes none, over populated, indexed tables (Jellyfin 12.x runs a
    /// full `ANALYZE` here).
    #[tokio::test]
    async fn optimize_database_leaves_no_planner_statistics() {
        let db = test_db().await;
        // The placeholder `BaseItems` row is there too.
        seed_old_session(&db).await;
        test_rows::insert(&db, "recent", Utc::now()).await;
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            idle_sessions(),
            crate::test_support::library_manager_over(db.clone()),
            retention_days(Some(30)),
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(
            test_rows::remaining(&db).await,
            ["recent"],
            "the run went through"
        );
        // SQLite only: `sqlite_stat1` would change the plans its pins rely on.
        if ferrofin_db::test_support::is_sqlite(&db) {
            assert_eq!(test_rows::stat_tables(&db).await, Vec::<String>::new());
        }
    }

    #[tokio::test]
    async fn optimize_database_skips_while_playback_is_active() {
        let db = test_db().await;
        seed_old_session(&db).await;
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            playing_sessions(),
            crate::test_support::library_manager_over(db.clone()),
            retention_days(Some(30)),
        );
        let progress = TaskProgress::default();
        task.execute(&progress).await.expect("skip is Ok");
        assert!(
            progress.current().abs() < f64::EPSILON,
            "guarded run must not have executed the vacuum steps"
        );
        assert_eq!(test_rows::remaining(&db).await, ["old"], "nor the prune");
    }

    /// `OptimizeDatabaseTask.ExecuteAsync` returns at once while a library
    /// scan runs (`IsScanRunning`): the vacuum and the truncating checkpoint
    /// would hold the only writer the scan writes through. The skipped run
    /// still succeeds, so the task records `Completed`.
    #[tokio::test]
    async fn optimize_database_skips_while_a_library_scan_runs() {
        let db = test_db().await;
        seed_old_session(&db).await;
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            idle_sessions(),
            crate::test_support::library_manager_mid_scan(db.clone()).await,
            retention_days(Some(30)),
        );
        let progress = TaskProgress::default();
        task.execute(&progress).await.expect("skip is Ok");
        assert!(
            progress.current().abs() < f64::EPSILON,
            "a run during a library scan must not have executed the vacuum steps"
        );
        assert_eq!(test_rows::remaining(&db).await, ["old"], "nor the prune");
    }

    /// While a backup snapshot holds the database's maintenance turn, the
    /// optimize run is skipped: its truncating checkpoint would wait on the
    /// snapshot's read through the busy timeout, holding the one writer.
    #[tokio::test]
    async fn optimize_database_skips_while_a_snapshot_runs() {
        let db = test_db().await;
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            idle_sessions(),
            crate::test_support::library_manager_over(db.clone()),
            retention_days(Some(30)),
        );
        seed_old_session(&db).await;
        let snapshot = db.try_maintenance_turn().expect("free");
        let progress = TaskProgress::default();
        task.execute(&progress).await.expect("skip is Ok");
        assert!(
            progress.current().abs() < f64::EPSILON,
            "a run during a snapshot must not have executed the vacuum steps"
        );
        assert_eq!(test_rows::remaining(&db).await, ["old"], "nor the prune");
        drop(snapshot);
        task.execute(&progress).await.expect("run");
        assert!((progress.current() - 100.0).abs() < f64::EPSILON);
        assert_eq!(test_rows::remaining(&db).await, Vec::<String>::new());
    }

    /// A failed prune is Ferrofin's own side job: it is logged, and the
    /// upstream optimize steps still run to the end.
    #[tokio::test]
    async fn optimize_database_runs_on_when_the_prune_fails() {
        let db = test_db().await;
        test_rows::drop_table(&db).await;
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            idle_sessions(),
            crate::test_support::library_manager_over(db),
            retention_days(Some(30)),
        );
        let progress = TaskProgress::default();
        task.execute(&progress).await.expect("run");
        assert!((progress.current() - 100.0).abs() < f64::EPSILON);
    }

    /// A failed vacuum is returned, so the runner records the run `Failed`
    /// (accepted divergence: upstream's `ExecuteAsync` catches it and ends
    /// `Completed`; see the type's doc). The runner logs it, the task does
    /// not. `OptimizeAsync` empties the write-ahead log before the vacuum.
    /// The vacuum fails here and the trailing truncation never runs, so an
    /// empty log can only come from the leading one.
    #[tokio::test]
    async fn optimize_database_fails_when_the_vacuum_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("jellyfin.db");
        let db = Database::connect(&format!("sqlite://{}?mode=rwc", file.display()))
            .await
            .expect("connect");
        db.run_migrations().await.expect("migrate");
        test_rows::insert(&db, "recent", Utc::now()).await;
        let wal = dir.path().join("jellyfin.db-wal");
        assert!(
            std::fs::metadata(&wal).expect("wal").len() > 0,
            "the log holds the last write"
        );
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            idle_sessions(),
            crate::test_support::library_manager_over(db.clone()),
            retention_days(None),
        );
        // On the one writer connection: the checkpoints still run, the vacuum
        // cannot write.
        test_rows::query_only_writer(&db).await;
        let logs = crate::test_support::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        let progress = TaskProgress::default();
        let error = task
            .execute(&progress)
            .await
            .expect_err("a failed vacuum fails the run");
        assert!(error.to_string().contains("readonly"), "{error}");
        assert_eq!(progress.reported(), None, "the vacuum did not go through");
        assert_eq!(
            std::fs::metadata(&wal).expect("wal").len(),
            0,
            "the log was emptied before the vacuum"
        );
        assert!(
            !logs.text().contains("ERROR"),
            "the runner logs the failure, the task does not: {}",
            logs.text()
        );
    }

    /// A failed checkpoint fails the run as a failed vacuum does.
    #[tokio::test]
    async fn optimize_database_fails_when_the_checkpoint_fails() {
        let db = test_db().await;
        let task = OptimizeDatabaseTask::new(
            db.clone(),
            idle_sessions(),
            crate::test_support::library_manager_over(db.clone()),
            retention_days(None),
        );
        db.writer().close().await;
        let progress = TaskProgress::default();
        task.execute(&progress)
            .await
            .expect_err("a failed checkpoint fails the run");
        assert_eq!(progress.reported(), None, "no step went through");
    }

    /// Ferrofin's playback-decision rows expire with the activity log: the
    /// optimize run drops those decided before `ActivityLogRetentionDays`,
    /// and `null` keeps every row, as it keeps the log.
    #[tokio::test]
    async fn optimize_database_prunes_playback_sessions_past_activity_log_retention() {
        let db = test_db().await;
        test_rows::insert(&db, "old", Utc::now() - chrono::Duration::days(11)).await;
        test_rows::insert(&db, "recent", Utc::now() - chrono::Duration::days(9)).await;
        let task = |days| {
            OptimizeDatabaseTask::new(
                db.clone(),
                idle_sessions(),
                crate::test_support::library_manager_over(db.clone()),
                retention_days(days),
            )
        };

        task(None)
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        assert_eq!(test_rows::remaining(&db).await, ["old", "recent"]);

        // A window past chrono's earliest date keeps every row, and the
        // optimize still runs to the end.
        let progress = TaskProgress::default();
        task(Some(i32::MAX)).execute(&progress).await.expect("run");
        assert!((progress.current() - 100.0).abs() < f64::EPSILON);
        assert_eq!(test_rows::remaining(&db).await, ["old", "recent"]);

        // A negative window keeps every row, as unset does; its cutoff would
        // otherwise lie in the future and take them all.
        task(Some(-1))
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        assert_eq!(test_rows::remaining(&db).await, ["old", "recent"]);

        task(Some(10))
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        assert_eq!(test_rows::remaining(&db).await, ["recent"]);
    }

    #[tokio::test]
    async fn transcode_sweep_skips_while_playback_is_active() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = FakeConfig::over(dir.path(), |_| {});
        let paths = config.application_paths();
        let transcodes = std::path::PathBuf::from(paths.transcode_path());
        let old = touch(&transcodes, "abc/segment0.ts");
        backdate(&old, 2);

        let task = DeleteTranscodeFileTask::new(paths, playing_sessions());
        task.execute(&TaskProgress::default())
            .await
            .expect("skip is Ok");
        assert!(
            old.exists(),
            "a live playback session must protect even day-old transcode files"
        );
    }

    // -- Migrate Trickplay Image Location ------------------------------------

    #[tokio::test]
    async fn move_trickplay_task_pages_and_completes() {
        use ferrofin_traits::media_encoding::TrickplayFrameExtractor;

        /// A frame extractor that is never invoked by this test.
        struct NoExtract;
        #[async_trait]
        impl TrickplayFrameExtractor for NoExtract {
            async fn extract_trickplay_frames(
                &self,
                _request: &ferrofin_traits::media_encoding::TrickplayExtraction<'_>,
            ) -> Result<Vec<String>, ServiceError> {
                unimplemented!("not used")
            }
        }

        let db = test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Arc::new(FakeConfig::over(dir.path(), |_| {}));
        let app_paths = config.paths.clone();
        let trickplay = Arc::new(crate::trickplay_manager::FerrofinTrickplayManager::new(
            db.clone(),
            Arc::new(crate::FerrofinPathManager::new(app_paths)),
            config,
            Arc::new(crate::FerrofinItemRepository::new(
                db.clone(),
                Arc::new(crate::ItemTypeLookup::new()),
            )),
            Arc::new(crate::FerrofinMediaStreamRepository::new(db.clone())),
            Arc::new(NoExtract),
            Arc::new(ferrofin_drawing::ImageCrateEncoder::new()),
        ));

        let task = MoveTrickplayImagesTask::new(trickplay.clone());
        assert_eq!(task.key(), "MoveTrickplayImages");
        assert_eq!(task.name(), "TaskMoveTrickplayImages");
        let default_triggers = task.default_triggers();
        assert!(default_triggers.is_empty(), "{default_triggers:?}");

        // No stored trickplay rows: one empty page, clean completion.
        let progress = TaskProgress::default();
        task.execute(&progress).await.expect("run");
        assert!((progress.current() - 100.0).abs() < f64::EPSILON);

        // gl-2004: with a stored row, a stopped run moves nothing: it stops
        // before the item, and reports no page.
        let item = uuid::Uuid::from_u128(0x7A);
        crate::test_support::seed_item(&db, item, ferrofin_model::data::BaseItemKind::Movie).await;
        ferrofin_traits::trickplay::TrickplayManager::save_trickplay_info(
            trickplay.as_ref(),
            &ferrofin_db::entities::playback::TrickplayInfoEntity {
                item_id: ferrofin_db::store::guid_to_db(item),
                width: 320,
                bandwidth: 0,
                height: 180,
                interval: 10_000,
                thumbnail_count: 1,
                tile_height: 10,
                tile_width: 10,
            },
        )
        .await
        .expect("trickplay row");
        let stopped = TaskProgress::default();
        stopped.cancel_token().cancel();
        task.execute(&stopped).await.expect("stopped run");
        assert!(stopped.reported().is_none(), "no page reported");
        assert!(stopped.was_stopped(), "recorded Cancelled");
    }

    // -- User data cleanup -------------------------------------------------

    /// gl-2004: a run stopped before it starts purges nothing and is
    /// recorded Cancelled.
    #[tokio::test]
    async fn a_stopped_user_data_cleanup_does_nothing() {
        let task = CleanupUserDataTask::new(test_db().await);
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        task.execute(&progress).await.expect("run");
        assert!(progress.reported().is_none(), "nothing reported");
        assert!(progress.was_stopped(), "recorded Cancelled");
    }

    #[tokio::test]
    async fn user_data_cleanup_removes_expired_detached_rows() {
        use crate::test_support::{seed_item, seed_user};
        use ferrofin_model::data::BaseItemKind;
        use uuid::Uuid;

        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(7)).await;
        let live_item = Uuid::from_u128(0x11);
        seed_item(&db, live_item, BaseItemKind::Movie).await;

        // Attached history never expires, even with a legacy timestamp.
        // Detached rows expire only with an old, non-null retention date.
        let insert = |item_id: String, key: &str, retention: Option<String>| {
            let db = db.clone();
            let user_id = user.id.clone();
            let key = key.to_owned();
            async move {
                sql::query(
                    r#"INSERT INTO "UserData"
                       ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount",
                        "PlaybackPositionTicks", "Played", "RetentionDate")
                       VALUES (?1, ?2, ?3, 0, 0, 0, 1, ?4)"#,
                )
                .bind(item_id)
                .bind(user_id)
                .bind(key)
                .bind(retention)
                .execute(db.writer())
                .await
                .expect("insert userdata");
            }
        };
        insert(
            guid_to_db(live_item),
            "live",
            Some(datetime_to_db(Utc::now() - chrono::Duration::days(120))),
        )
        .await;
        insert(PLACEHOLDER_ID.to_owned(), "undated", None).await;
        insert(
            PLACEHOLDER_ID.to_owned(),
            "expired",
            Some(datetime_to_db(Utc::now() - chrono::Duration::days(120))),
        )
        .await;
        insert(
            PLACEHOLDER_ID.to_owned(),
            "recent",
            Some(datetime_to_db(Utc::now() - chrono::Duration::days(5))),
        )
        .await;

        let task = CleanupUserDataTask::new(db.clone());
        assert_eq!(task.key(), "CleanupUserDataTask");
        task.execute(&TaskProgress::default()).await.expect("run");

        let remaining: Vec<String> =
            sql::query_scalar(r#"SELECT "CustomDataKey" FROM "UserData" ORDER BY "CustomDataKey""#)
                .fetch_all(db.pool())
                .await
                .expect("query");
        assert_eq!(
            remaining,
            vec!["live".to_owned(), "recent".to_owned(), "undated".to_owned()]
        );
    }
}
