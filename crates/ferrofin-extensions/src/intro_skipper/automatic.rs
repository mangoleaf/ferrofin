//! Automatic analysis — port of the plugin's `Entrypoint` (intro-skipper
//! `db09359`): seasons whose items are added or updated are queued, and
//! analysed once the library has been quiet for a while; a library scan's end
//! starts the same wait. A removed item's cache is deleted. Gated by
//! `AutoDetectIntros`.
//!
//! The events arrive through the server's event bus (owner decision D8): the
//! library-change notifier's in-process `ItemsChanged`, the task manager's
//! `TaskCompleted` and the plugin manager's `PluginConfigurationChanged`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::tasks::TaskProgress;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{DetectSegmentsTask, EXTENSION_ID, queue};

/// The wait after an item is added (`OnItemChanged`, `UpdateReason == 0`).
const ADDED_DELAY: Duration = Duration::from_secs(120);
/// The wait after an item is updated, a library scan ends, or a run ended with
/// more queued (`StartTimer`'s default).
const UPDATED_DELAY: Duration = Duration::from_secs(60);

/// `ScheduledTaskSemaphore`: one analysis pass at a time. Waiters take it in
/// turn as it is released, and a permit releases it when dropped, so an
/// aborted (cancelled) run cannot leave it held.
#[derive(Debug, Clone)]
pub(super) struct Latch(Arc<Semaphore>);

impl Default for Latch {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(1)))
    }
}

impl Latch {
    /// `IsBusy`.
    pub(super) fn is_busy(&self) -> bool {
        self.0.available_permits() == 0
    }

    /// `TryAcquireAsync`: the latch, unless a pass holds it.
    pub(super) fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.0).try_acquire_owned().ok()
    }

    /// `AcquireAsync`: waits for the latch.
    ///
    /// # Errors
    /// The semaphore was closed, which nothing does.
    pub(super) async fn acquire(&self) -> Result<OwnedSemaphorePermit, ServiceError> {
        Arc::clone(&self.0)
            .acquire_owned()
            .await
            .map_err(|err| ServiceError::backend(format!("intro skipper latch: {err}")))
    }
}

/// The Intro Skipper's run state, shared by every handle on it (the plugin's
/// statics and `Plugin.Instance` flags).
#[derive(Debug, Default)]
pub struct Runtime {
    /// `ScheduledTaskSemaphore`: one analysis at a time.
    pub(super) running: Latch,
    automatic: Mutex<Automatic>,
    /// `WarningManager`'s flags (`PluginWarning`).
    warnings: AtomicU8,
    /// `TotalQueued` / `TotalSeasons`: the last whole queue's analysable
    /// entries and seasons.
    pub(super) queued: AtomicUsize,
    pub(super) seasons: AtomicUsize,
    /// A queue for some seasons only was built since `queued`/`seasons` were
    /// counted: the support bundle counts the whole queue again.
    pub(super) counts_stale: AtomicBool,
    /// The parsed configuration (`Plugin.Configuration`), read once and again
    /// after each save. A tokio lock held across the read, so a save landing
    /// mid-read still ends with the cache empty, never stale.
    pub(super) config: tokio::sync::Mutex<Option<Arc<super::IntroSkipperConfig>>>,
    /// The episodes a season's analysis is working on, so a changed file's
    /// prune meanwhile is applied again once it has stored its results.
    pub(super) analyses: ferrofin_util::change_watch::ChangeWatch<Uuid>,
    /// `WarningManager`'s fingerprint failures since the last full library
    /// pass: the first [`MAX_FINGERPRINT_FAILURES`] descriptions, and how many
    /// more were dropped.
    fingerprint_failures: Mutex<(Vec<String>, usize)>,
}

/// `WarningManager.MaxFingerprintFailures`: how many fingerprint failure
/// descriptions are kept; later ones are counted only.
pub(super) const MAX_FINGERPRINT_FAILURES: usize = 50;

/// `PluginWarning.InvalidChromaprintFingerprint`: a fingerprint failed.
pub(super) const INVALID_CHROMAPRINT_FINGERPRINT: u8 = 2;
/// `PluginWarning.IncompatibleFFmpegBuild`: ffmpeg cannot fingerprint.
pub(super) const INCOMPATIBLE_FFMPEG_BUILD: u8 = 4;

impl Runtime {
    /// `WarningManager.SetFlag`.
    pub(super) fn warn(&self, warning: u8) {
        self.warnings.fetch_or(warning, Ordering::Relaxed);
    }

    /// `WarningManager.GetWarnings`: the `[Flags]` enum's `ToString()`.
    pub(super) fn warnings(&self) -> String {
        let flags = self.warnings.load(Ordering::Relaxed);
        let names: Vec<&str> = [
            (
                INVALID_CHROMAPRINT_FINGERPRINT,
                "InvalidChromaprintFingerprint",
            ),
            (INCOMPATIBLE_FFMPEG_BUILD, "IncompatibleFFmpegBuild"),
        ]
        .into_iter()
        .filter(|(flag, _)| flags & flag != 0)
        .map(|(_, name)| name)
        .collect();
        if names.is_empty() {
            "None".to_owned()
        } else {
            names.join(", ")
        }
    }

    /// `WarningManager.RecordFingerprintFailure`: keeps `description` (an
    /// item id and the reason, never a path: the bundle that lists it is
    /// pasted into public issues) and raises `InvalidChromaprintFingerprint`.
    pub(super) fn record_fingerprint_failure(&self, description: String) {
        let mut failures = self
            .fingerprint_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.warn(INVALID_CHROMAPRINT_FINGERPRINT);
        if failures.0.len() < MAX_FINGERPRINT_FAILURES {
            failures.0.push(description);
        } else {
            failures.1 += 1;
        }
    }

    /// `WarningManager.ResetFingerprintFailures`, as a full library pass
    /// starts: forgets the failures and clears `InvalidChromaprintFingerprint`.
    pub(super) fn reset_fingerprint_failures(&self) {
        let mut failures = self
            .fingerprint_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.warnings
            .fetch_and(!INVALID_CHROMAPRINT_FINGERPRINT, Ordering::Relaxed);
        *failures = (Vec::new(), 0);
    }

    /// `WarningManager.GetFingerprintFailures`: the kept descriptions and how
    /// many more were dropped.
    pub(super) fn fingerprint_failures(&self) -> (Vec<String>, usize) {
        self.fingerprint_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// `Entrypoint`'s state.
#[derive(Debug, Default)]
struct Automatic {
    /// `_seasonsToAnalyze`.
    seasons: HashSet<Uuid>,
    /// `_queueTimer`.
    timer: Option<JoinHandle<()>>,
    /// The run (`_cancellationTokenSource`): `Running` until it finishes.
    run: Option<JoinHandle<()>>,
    /// `_analyzeAgain`: more was queued while a run was going.
    again: bool,
}

impl Automatic {
    /// `AutomaticTaskState == Running`.
    fn running(&self) -> bool {
        self.run.as_ref().is_some_and(|run| !run.is_finished())
    }
}

impl DetectSegmentsTask {
    /// `CancelAutomaticTaskAsync`: stops the automatic run, if one is going,
    /// and waits for it to let go of the latch.
    pub(super) async fn cancel_automatic(&self) {
        let run = self
            .runtime
            .automatic
            .lock()
            .ok()
            .and_then(|mut auto| auto.run.take());
        if let Some(run) = run.filter(|run| !run.is_finished()) {
            tracing::info!(
                "intro skipper: cancelling the automatic analysis for the scheduled one"
            );
            run.abort();
            let _ = run.await;
        }
    }

    /// `OnItemChanged` / `OnItemRemoved`, for one change set.
    pub(super) async fn items_changed(&self, added: &[Uuid], updated: &[Uuid], removed: &[Uuid]) {
        if !self.enabled().await || !self.load_config().await.auto_detect_intros {
            return;
        }
        if !removed.is_empty()
            && let Err(err) = self.erase_cache_files(Some(removed), None).await
        {
            tracing::warn!(%err, "intro skipper: removed items' cache not deleted");
        }
        // An added item waits longer (its metadata is still arriving); one
        // change set counts as added when any of it is.
        let delay = if added.is_empty() {
            UPDATED_DELAY
        } else {
            ADDED_DELAY
        };
        let ids: Vec<Uuid> = added.iter().chain(updated).copied().collect();
        let mut seasons = HashSet::new();
        // One lookup per chunk, not per item: a first import announces a
        // whole library at once.
        for chunk in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let query = ferrofin_traits::options::InternalItemsQuery {
                item_ids: chunk.to_vec(),
                include_item_types: vec![BaseItemKind::Episode, BaseItemKind::Movie],
                is_virtual_item: Some(false),
                ..ferrofin_traits::options::InternalItemsQuery::default()
            };
            let items = match self.library.get_item_list(&query).await {
                Ok(items) => items,
                Err(err) => {
                    tracing::warn!(%err, "intro skipper: changed items unreadable; they wait for the next pass");
                    continue;
                }
            };
            seasons.extend(items.iter().filter_map(|item| {
                match queue::kind(item) {
                    Some(BaseItemKind::Episode) => item
                        .season_id
                        .as_deref()
                        .and_then(|s| Uuid::parse_str(s).ok()),
                    Some(BaseItemKind::Movie) => Uuid::parse_str(&item.id).ok(),
                    _ => None,
                }
            }));
        }
        if seasons.is_empty() {
            return;
        }
        if let Ok(mut auto) = self.runtime.automatic.lock() {
            auto.seasons.extend(seasons);
        }
        self.start_timer(delay);
    }

    /// `OnLibraryRefresh`: a completed library scan starts the wait.
    pub(super) async fn task_completed(&self, key: &str, completed: bool) {
        if key == "RefreshLibrary"
            && completed
            && self.enabled().await
            && self.load_config().await.auto_detect_intros
            && !self
                .runtime
                .automatic
                .lock()
                .is_ok_and(|auto| auto.running())
        {
            self.start_timer(UPDATED_DELAY);
        }
    }

    /// `OnSettingsChanged`: the next read takes the saved settings. Nothing
    /// is reopened here: each season's per-mode hash alone decides what the
    /// next pass analyses again (PR 948 removed `AnalyzeAgain`).
    pub(super) async fn plugin_configuration_changed(&self, plugin_id: Uuid) {
        if plugin_id == EXTENSION_ID {
            *self.runtime.config.lock().await = None;
            tracing::debug!("intro skipper: settings saved");
        }
    }

    /// `StartTimer`: (re)starts the wait, unless a run is going — then it
    /// runs again when done.
    fn start_timer(&self, delay: Duration) {
        let Ok(mut auto) = self.runtime.automatic.lock() else {
            return;
        };
        if auto.running() {
            auto.again = true;
            return;
        }
        tracing::debug!(
            ?delay,
            "intro skipper: library changed; automatic analysis queued"
        );
        self.schedule(&mut auto, delay);
    }

    /// `_queueTimer.Change(delay)`: the run starts after `delay`, replacing a
    /// pending start.
    fn schedule(&self, auto: &mut Automatic, delay: Duration) {
        if let Some(timer) = auto.timer.take() {
            timer.abort();
        }
        let task = self.clone();
        auto.timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            task.start_run();
        }));
    }

    /// `OnTimerCallback`.
    fn start_run(&self) {
        let Ok(mut auto) = self.runtime.automatic.lock() else {
            return;
        };
        if auto.running() {
            return;
        }
        let task = self.clone();
        auto.run = Some(tokio::spawn(tracing::Instrument::instrument(
            async move { task.run_automatic().await },
            tracing::info_span!(
                parent: None,
                "intro_skipper_automatic",
                trigger = "library_change"
            ),
        )));
    }

    /// `PerformAnalysisAsync`: analyse the queued seasons under the latch,
    /// and again later when more was queued meanwhile.
    async fn run_automatic(&self) {
        let _latch = match self.running.acquire().await {
            Ok(latch) => latch,
            Err(err) => {
                tracing::warn!(%err, "intro skipper: automatic analysis not run");
                return;
            }
        };
        // The plugin may have been turned off during the wait.
        if !self.enabled().await {
            return;
        }
        let seasons = match self.runtime.automatic.lock() {
            Ok(mut auto) => {
                auto.again = false;
                std::mem::take(&mut auto.seasons)
            }
            Err(_) => return,
        };
        tracing::info!(
            seasons = seasons.len(),
            "intro skipper: automatic analysis started"
        );
        // An inconclusive check keeps the seasons for the next run (PR 1208);
        // no timer, as only a restart probes Chromaprint again.
        if !seasons.is_empty() && self.chromaprint_unsettled().await {
            if let Ok(mut auto) = self.runtime.automatic.lock() {
                auto.seasons.extend(seasons);
            }
            return;
        }
        // `AnalyzeItemsAsync(seasonsToAnalyze)`: an empty set is nothing to do.
        if !seasons.is_empty() {
            let Some(recheck) = self.recheck_request().await else {
                if let Ok(mut auto) = self.runtime.automatic.lock() {
                    auto.seasons.extend(seasons);
                }
                return;
            };
            let config = self.load_config().await;
            match self.queue(&config, Some(&seasons)).await {
                Ok(queue) => {
                    self.analyze_queue(queue, &config, &recheck, &TaskProgress::default())
                        .await;
                }
                Err(err) => {
                    tracing::warn!(%err, "intro skipper: could not build the analysis queue");
                }
            }
        }
        if let Ok(mut auto) = self.runtime.automatic.lock()
            && auto.again
        {
            tracing::info!(
                "intro skipper: more changed during the automatic analysis; it runs again"
            );
            self.schedule(&mut auto, UPDATED_DELAY);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use ferrofin_core::ScheduledTask as _;
    use ferrofin_traits::intro_skipper::IntroSkipperAnalysis;

    use super::*;
    use crate::intro_skipper::tests::{
        EP_A, SEASON, TWO_EPISODES, cache_files, harness, intros_of,
    };

    fn queued(task: &DetectSegmentsTask) -> (HashSet<Uuid>, bool) {
        let auto = task.runtime.automatic.lock().expect("lock");
        (auto.seasons.clone(), auto.timer.is_some())
    }

    /// `OnItemChanged`: an added or updated episode queues its season and
    /// starts the wait; `OnItemRemoved` deletes the item's cache. Nothing
    /// without `AutoDetectIntros`.
    #[tokio::test]
    async fn library_changes_queue_their_seasons() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("cache");
        let found = cache_files(&h, EP_A);
        assert!(!found.is_empty(), "{found:?}");
        h.task.items_changed(&[], &[EP_A], &[]).await;
        assert_eq!(queued(&h.task), (HashSet::from([SEASON]), true));
        IntroSkipperAnalysis::items_changed(&h.task, &[], &[], &[EP_A]).await;
        assert!(cache_files(&h, EP_A).is_empty(), "the removed item's cache");

        let off = harness(&TWO_EPISODES, true, r#"{"AutoDetectIntros":false}"#, true).await;
        off.task.items_changed(&[EP_A], &[], &[]).await;
        assert_eq!(queued(&off.task), (HashSet::new(), false));
    }

    /// `OnLibraryRefresh`: only a completed `RefreshLibrary` starts the wait.
    #[tokio::test]
    async fn a_finished_library_scan_starts_the_wait() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task.task_completed("RefreshLibrary", false).await;
        h.task
            .task_completed("IntroSkipperDetectSegmentsTask", true)
            .await;
        assert!(!queued(&h.task).1);
        h.task.task_completed("RefreshLibrary", true).await;
        assert!(queued(&h.task).1);
    }

    /// `PerformAnalysisAsync`: the queued seasons are analysed (and taken);
    /// none queued is nothing to do.
    #[tokio::test]
    async fn the_automatic_run_analyses_the_queued_seasons() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task.run_automatic().await;
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
        h.task.items_changed(&[EP_A], &[], &[]).await;
        h.task.run_automatic().await;
        assert!(h.calls.load(Ordering::SeqCst) > 0);
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        assert!(queued(&h.task).0.is_empty());
        assert!(!h.task.running.is_busy());
    }

    /// gl-1272: the automatic run queues only the changed seasons' series, so
    /// another series' episode is not probed (`ProbeAudioDuration` on). The
    /// support bundle then counts the whole library itself, without ffprobe.
    #[tokio::test]
    async fn an_automatic_run_probes_only_the_changed_seasons() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let h = harness(&TWO_EPISODES, true, r#"{"ProbeAudioDuration":true}"#, true).await;
        let media = h
            .task
            .virtual_folders
            .get_virtual_folders()
            .await
            .expect("folders")[0]
            .locations[0]
            .clone();
        let guid = |n: u128| ferrofin_db::store::guid_to_db(Uuid::from_u128(n));
        h.persistence
            .save_items(&[ferrofin_db::entities::base_items::BaseItemEntity {
                id: guid(0xB1),
                type_: ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Episode)
                    .expect("type")
                    .to_owned(),
                path: Some(format!("{media}/other/s01e01.mkv")),
                run_time_ticks: Some(1_800 * 10_000_000),
                season_id: Some(guid(0xB2)),
                series_id: Some(guid(0xB3)),
                series_name: Some("Other".to_owned()),
                parent_index_number: Some(1),
                index_number: Some(1),
                ..Default::default()
            }])
            .await
            .expect("another series");
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg::default());
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn crate::ffmpeg::FfmpegService>,
            ..h.task.clone()
        };
        task.runtime
            .automatic
            .lock()
            .expect("lock")
            .seasons
            .insert(SEASON);

        task.run_automatic().await;

        assert!(task.runtime.counts_stale.load(Ordering::Relaxed));
        let probed = ffmpeg.take_probes();
        assert_eq!(probed.len(), 2, "{probed:?}");
        assert!(probed.iter().all(|path| !path.contains("/other/")));
        let bundle = IntroSkipperAnalysis::support_bundle(
            &task,
            ferrofin_traits::intro_skipper::SupportBundleHost::default(),
        )
        .await;
        assert!(
            bundle
                .markdown
                .contains("* Queue contents: `3 episodes, 2 seasons`\n"),
            "{}",
            bundle.markdown
        );
        assert_eq!(
            ffmpeg.take_probes(),
            Vec::<String>::new(),
            "the recount probes nothing"
        );
        assert!(!task.runtime.counts_stale.load(Ordering::Relaxed));
    }

    /// `OnSettingsChanged` without `AnalyzeAgain` (PR 948): a settings save
    /// that changes no analysis setting analyses nothing again (here even
    /// with the fingerprint cache gone); the saved settings are read by the
    /// next pass.
    #[tokio::test]
    async fn a_settings_save_alone_analyses_nothing_again() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("first");
        std::fs::remove_dir_all(h.task.cache_dir.resolve()).expect("drop the cache");
        let first = h.calls.load(Ordering::SeqCst);
        h.task.plugin_configuration_changed(EXTENSION_ID).await;
        assert!(h.task.runtime.config.lock().await.is_none(), "read again");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("second");
        assert_eq!(h.calls.load(Ordering::SeqCst), first, "already analysed");
    }

    /// PR 1208: an automatic run whose Chromaprint check is inconclusive
    /// (ffmpeg has the muxer the startup probe missed) analyses nothing and
    /// keeps its seasons for the next run.
    #[tokio::test]
    async fn an_inconclusive_check_keeps_the_automatic_seasons() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let task = DetectSegmentsTask {
            ffmpeg: Arc::new(crate::ffmpeg::FakeFfmpeg {
                chromaprint: true,
                ..crate::ffmpeg::FakeFfmpeg::default()
            }),
            ..h.task.clone()
        };
        task.items_changed(&[], &[EP_A], &[]).await;
        task.run_automatic().await;
        assert_eq!(queued(&task).0, HashSet::from([SEASON]), "kept");
        let states = task.actions.season_states(SEASON).await.expect("states");
        assert!(states.is_empty(), "{states:?}");
    }

    /// A scheduled pass cancels the automatic one (`CancelAutomaticTaskAsync`)
    /// rather than waiting behind it.
    #[tokio::test]
    async fn a_scheduled_pass_cancels_the_automatic_one() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let stuck = {
            let task = h.task.clone();
            tokio::spawn(async move {
                let _latch = task.running.acquire().await.expect("latch");
                tokio::time::sleep(Duration::from_secs(3600)).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.task.runtime.automatic.lock().expect("lock").run = Some(stuck);
        tokio::time::timeout(
            Duration::from_secs(30),
            h.task.execute(&TaskProgress::default()),
        )
        .await
        .expect("not stuck behind the automatic run")
        .expect("run");
        assert!(h.calls.load(Ordering::SeqCst) > 0);
    }

    /// gl-1327: a run waiting for the latch takes it as soon as it is
    /// released (`SemaphoreSlim.WaitAsync`), not at its next look, so a
    /// `ScanSeason` arriving then cannot overtake it.
    #[tokio::test]
    async fn a_waiting_run_takes_the_latch_on_release() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let held = h.task.running.acquire().await.expect("latch");
        let task = h.task.clone();
        let waiting = tokio::spawn(async move { drop(task.running.acquire().await) });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "waits while the latch is held");
        drop(held);
        assert!(h.task.running.is_busy(), "handed to the waiter");
        assert!(h.task.running.try_acquire().is_none(), "not overtaken");
        tokio::time::timeout(Duration::from_millis(500), waiting)
            .await
            .expect("woken on release")
            .expect("join");
    }

    /// `StartTimer` while a run is going: no new wait, the run goes again
    /// when done.
    #[tokio::test]
    async fn a_change_during_a_run_marks_it_to_run_again() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let run = tokio::spawn(tokio::time::sleep(Duration::from_secs(3600)));
        h.task.runtime.automatic.lock().expect("lock").run = Some(run);
        h.task.start_timer(UPDATED_DELAY);
        let auto = h.task.runtime.automatic.lock().expect("lock");
        assert!(auto.again && auto.timer.is_none());
    }

    /// `_queueTimer.Change`: a later change replaces the pending wait, and the
    /// wait's end runs the analysis.
    #[tokio::test]
    async fn the_wait_restarts_and_then_runs() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task.items_changed(&[EP_A], &[], &[]).await;
        {
            let mut auto = h.task.runtime.automatic.lock().expect("lock");
            h.task.schedule(&mut auto, Duration::from_millis(50));
            h.task.schedule(&mut auto, Duration::from_secs(3600));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            h.task.runtime.automatic.lock().expect("lock").run.is_none(),
            "replaced"
        );
        {
            let mut auto = h.task.runtime.automatic.lock().expect("lock");
            h.task.schedule(&mut auto, Duration::from_millis(50));
        }
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let done = h
                .task
                .runtime
                .automatic
                .lock()
                .expect("lock")
                .run
                .as_ref()
                .is_some_and(JoinHandle::is_finished);
            if done {
                break;
            }
        }
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
    }

    /// The run logs in an `intro_skipper_automatic` root span tagged with its
    /// trigger, whatever span started it (LOGGING.md, rule 4).
    #[tokio::test]
    async fn the_automatic_run_logs_in_a_root_span_of_its_own() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let logs = crate::tests::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        tracing::info_span!("request").in_scope(|| h.task.start_run());
        let run = h.task.runtime.automatic.lock().expect("lock").run.take();
        run.expect("a run").await.expect("the run");
        let text = logs.text();
        let started = text
            .lines()
            .find(|line| line.contains("automatic analysis started"))
            .unwrap_or_else(|| panic!("no start line:\n{text}"));
        assert!(
            started.contains(r#" intro_skipper_automatic{trigger="library_change"}: "#),
            "{started}"
        );
    }

    /// A run after the plugin was turned off does nothing.
    #[tokio::test]
    async fn a_disabled_plugin_runs_nothing() {
        let h = harness(&TWO_EPISODES, false, "{}", true).await;
        h.task
            .runtime
            .automatic
            .lock()
            .expect("lock")
            .seasons
            .insert(SEASON);
        h.task.run_automatic().await;
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    }
}
