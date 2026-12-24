//! Automatic analysis — port of the plugin's `Entrypoint` (intro-skipper
//! `12.0` `e29a760`, the library watcher of PR 983): added and updated
//! episodes and movies go to the analysis queue ([`super::scheduler`]), which
//! analyses their seasons once the library has been quiet for a while; a
//! removed item's cache is deleted. Gated by `AutoDetectIntros`. Also the
//! passes the queue's worker runs: changed items, a manual scan, a library
//! pass.
//!
//! The events arrive through the server's event bus (owner decision D8): the
//! library-change notifier's in-process `ItemsChanged` and the plugin
//! manager's `PluginConfigurationChanged`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::tasks::TaskProgress;
use uuid::Uuid;

use super::scheduler::{Job, Outcome, Scheduler};
use super::{DetectSegmentsTask, EXTENSION_ID, queue};

/// The Intro Skipper's run state, shared by every handle on it (the plugin's
/// statics and `Plugin.Instance` flags).
#[derive(Debug, Default)]
pub struct Runtime {
    /// `AnalysisScheduler`: every analysis pass, one at a time.
    pub(super) scheduler: Scheduler,
    /// `WarningManager`'s flags (`PluginWarning`).
    warnings: AtomicU8,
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
    /// Whether this process has tried the one-time copy of the plugin-wide
    /// preview choice (`PreviewSettingMigration` runs once per start).
    pub(super) preview_setting_tried: std::sync::atomic::AtomicBool,
    /// Wakes the projection worker when the settings are saved (12.0's
    /// `MediaSegmentMirrorPolicy.EnabledChanged` nudge), so work journaled
    /// while `UpdateMediaSegments` was off is published once it is on.
    pub(super) projection_nudge: tokio::sync::Notify,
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

impl DetectSegmentsTask {
    /// `OnItemChanged` / `OnItemRemoved`, for one change set: the added and
    /// updated episodes and movies (not virtual) are queued as changed items,
    /// their seasons resolved when their pass starts; a removed item's cache
    /// is deleted.
    pub(super) async fn items_changed(&self, added: &[Uuid], updated: &[Uuid], removed: &[Uuid]) {
        if !self.enabled().await || !self.load_config().await.auto_detect_intros {
            return;
        }
        if !removed.is_empty()
            && let Err(err) = self.erase_cache_files(Some(removed), None).await
        {
            tracing::warn!(%err, "intro skipper: removed items' cache not deleted");
        }
        let ids: Vec<Uuid> = added.iter().chain(updated).copied().collect();
        let mut changed = Vec::new();
        // One lookup per chunk, not per item: a first import announces a
        // whole library at once.
        for chunk in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let query = ferrofin_traits::options::InternalItemsQuery {
                item_ids: chunk.to_vec(),
                include_item_types: vec![BaseItemKind::Episode, BaseItemKind::Movie],
                is_virtual_item: Some(false),
                ..ferrofin_traits::options::InternalItemsQuery::default()
            };
            match self.library.get_item_list(&query).await {
                Ok(items) => changed.extend(
                    items
                        .iter()
                        .filter(|item| queue::kind(item).is_some())
                        .filter_map(|item| Uuid::parse_str(&item.id).ok()),
                ),
                Err(err) => {
                    tracing::warn!(%err, "intro skipper: changed items unreadable; they wait for the next pass");
                }
            }
        }
        if changed.is_empty() {
            return;
        }
        tracing::debug!(
            items = changed.len(),
            "intro skipper: library changed; analysis will start soon"
        );
        if self.runtime.scheduler.items_changed(changed) {
            self.start_worker();
        }
    }

    /// `OnSettingsChanged`: the next read takes the saved settings. Nothing
    /// is reopened here: each season's per-mode hash alone decides what the
    /// next pass analyses again (PR 948 removed `AnalyzeAgain`).
    pub(super) async fn plugin_configuration_changed(&self, plugin_id: Uuid) {
        if plugin_id == EXTENSION_ID {
            *self.runtime.config.lock().await = None;
            tracing::debug!("intro skipper: settings saved");
            self.runtime.projection_nudge.notify_one();
        }
    }

    /// Starts the queue's worker, which runs each pending pass in turn and
    /// ends when none is left. Each pass logs in a span of its own.
    pub(super) fn start_worker(&self) {
        let task = self.clone();
        tokio::spawn(tracing::Instrument::instrument(
            async move {
                let scheduler = &task.runtime.scheduler;
                Box::pin(scheduler.work(|job| task.run_job(job))).await;
            },
            tracing::Span::none(),
        ));
    }

    /// `RunPassAsync`: one pass, logged in its span: a library pass in its
    /// task's, a manual scan in an `intro_skipper_rescan` root span naming the
    /// season, changed items in an `intro_skipper_automatic` one.
    async fn run_job(&self, job: Job) -> Outcome {
        let kind = job.kind();
        // A scheduled task's failure is returned to the task manager, which
        // logs it; nobody awaits a manual scan's or the changed items'.
        let unawaited = matches!(job, Job::ManualScan(_) | Job::ChangedItems(_));
        let span = match &job {
            Job::Library(_, span) | Job::Clean(_, span) => span.clone(),
            Job::ManualScan(key) => tracing::info_span!(
                parent: None,
                "intro_skipper_rescan",
                item_id = %key,
                trigger = "api"
            ),
            Job::ChangedItems(_) => tracing::info_span!(
                parent: None,
                "intro_skipper_automatic",
                trigger = "library_change"
            ),
        };
        let pass = async move {
            tracing::info!(kind, "intro skipper: starting analysis pass");
            // Upstream copies the plugin-wide preview choice into the seasons
            // at startup, before any pass; here once, before the first pass.
            self.migrate_preview_setting().await;
            let outcome = match job {
                Job::Library(progress, _) => Box::pin(self.library_pass(&progress)).await,
                // Upstream hands its token to every step of the clean.
                Job::Clean(progress, _) => {
                    let clean = Box::pin(self.clean_cache());
                    match progress.cancel_token().unless_cancelled(clean).await {
                        Some(Ok(())) => Outcome::Completed,
                        Some(Err(err)) => Outcome::Failed(err.to_string()),
                        None => Outcome::Cancelled,
                    }
                }
                Job::ManualScan(key) => self.manual_scan(key).await,
                Job::ChangedItems(items) => self.changed_items_pass(&items).await,
            };
            match &outcome {
                Outcome::Cancelled => {
                    tracing::info!(kind, "intro skipper: analysis pass cancelled");
                }
                Outcome::Failed(err) if unawaited => {
                    tracing::error!(kind, %err, "intro skipper: analysis pass failed");
                }
                Outcome::Failed(_) | Outcome::Completed | Outcome::Held => {}
            }
            outcome
        };
        Box::pin(tracing::Instrument::instrument(pass, span)).await
    }

    /// `RunLibraryAsync`: queues a library pass (a cache clean with `clean`)
    /// and waits for it. A stop (`progress`'s token) withdraws the request
    /// while it waits, and stops its pass once it runs; so does dropping this
    /// future.
    pub(super) async fn request_library(&self, progress: &TaskProgress, clean: bool) -> Outcome {
        /// Withdraws the request if the caller stops waiting.
        struct Withdraw<'a>(&'a Scheduler, u64);
        impl Drop for Withdraw<'_> {
            fn drop(&mut self) {
                self.0.withdraw(self.1);
            }
        }
        let scheduler = &self.runtime.scheduler;
        let (id, mut settled, start) = scheduler.library(progress, tracing::Span::current(), clean);
        if start {
            self.start_worker();
        }
        let _withdraw = Withdraw(scheduler, id);
        tokio::select! {
            biased;
            outcome = &mut settled => return outcome.unwrap_or(Outcome::Cancelled),
            () = progress.cancel_token().cancelled() => {}
        }
        if scheduler.withdraw(id) {
            return Outcome::Cancelled;
        }
        settled.await.unwrap_or(Outcome::Cancelled)
    }

    /// The library pass (`AnalyzeItemsAsync` over every enabled library),
    /// stopped by its task's token. An inconclusive Chromaprint check skips
    /// it, logged, not failed (PR 1208, see [`Self::chromaprint_unsettled`]);
    /// an unreadable re-check request fails it.
    async fn library_pass(&self, progress: &TaskProgress) -> Outcome {
        if self.chromaprint_unsettled().await {
            return Outcome::Completed;
        }
        let recheck = match self.recheck_request().await {
            Ok(recheck) => recheck,
            Err(err) => return Outcome::Failed(err.to_string()),
        };
        let config = self.load_config().await;
        match progress
            .cancel_token()
            .unless_cancelled(Box::pin(self.run_analysis(progress, &config, &recheck)))
            .await
        {
            Some(()) => Outcome::Completed,
            None => Outcome::Cancelled,
        }
    }

    /// A manual scan's pass (`RunScanAsync`): the season is resolved, erased
    /// and analysed now, not when it was asked for. It fails when its erase
    /// or a season fails (PR 1111), or when the Chromaprint check is
    /// inconclusive, before anything is erased.
    async fn manual_scan(&self, key: Uuid) -> Outcome {
        // A disabled .NET plugin is not loaded: nothing of it runs.
        if !self.enabled().await {
            tracing::info!("intro skipper: disabled; the manual scan is dropped");
            return Outcome::Completed;
        }
        tracing::info!("intro skipper: rescanning a season");
        match self.rescan_season(key).await {
            Ok(()) => Outcome::Completed,
            Err(err) => Outcome::Failed(err.to_string()),
        }
    }

    /// The changed items' pass: the seasons they are analysed in, resolved
    /// now (`SeasonsInScope`: a season holding one of them, so a hosted
    /// special runs its host season), analysed. A new episode is attached to
    /// its season after its `ItemAdded`; one with no season yet joins its
    /// numbered siblings' or waits for the save that attaches it, which
    /// queues it again. An inconclusive Chromaprint check holds the items for
    /// the next change (PR 1208, [`Outcome::Held`]); a season that fails
    /// fails the pass once the others have run (PR 1111), and an unreadable
    /// re-check request before any.
    async fn changed_items_pass(&self, items: &HashSet<Uuid>) -> Outcome {
        if !self.enabled().await {
            return Outcome::Completed;
        }
        let recheck = match self.recheck_request().await {
            Ok(recheck) => recheck,
            Err(err) => return Outcome::Failed(err.to_string()),
        };
        let config = self.load_config().await;
        let queue = match self.queue(&config, Some(items)).await {
            Ok(queue) => queue,
            Err(err) => return Outcome::Failed(err.to_string()),
        };
        if !queue
            .iter()
            .any(|(_, entries)| entries.iter().any(|e| !e.is_excluded))
        {
            tracing::info!(
                items = items.len(),
                "intro skipper: none of the requested items resolved to a season to analyze"
            );
            return Outcome::Completed;
        }
        if self.chromaprint_unsettled().await {
            return Outcome::Held;
        }
        tracing::info!(
            seasons = queue.len(),
            "intro skipper: automatic analysis started"
        );
        let (_, failed) = self
            .analyze_queue(queue, &config, &recheck, &TaskProgress::default())
            .await;
        failed_seasons(failed)
    }
}

/// A scoped pass's outcome from how many of its seasons failed: it fails
/// once the others have run (`AggregateException`, PR 1111).
pub(super) fn failed_seasons(failed: usize) -> Outcome {
    if failed == 0 {
        Outcome::Completed
    } else {
        Outcome::Failed(format!("{failed} season(s) could not be analysed"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use async_trait::async_trait;
    use ferrofin_core::ScheduledTask as _;
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::intro_skipper::IntroSkipperAnalysis;

    use super::*;
    use crate::intro_skipper::scheduler::Status;
    use crate::intro_skipper::tests::{
        EP_A, EP_B, SEASON, SERIES, TWO_EPISODES, cache_files, harness, intros_of, wait_idle,
    };
    use ferrofin_model::intro_skipper::AnalysisMode as Mode;

    /// `h.task` over a queue whose quiet period is `quiet`.
    fn with_quiet_period(task: &DetectSegmentsTask, quiet: Duration) -> DetectSegmentsTask {
        DetectSegmentsTask {
            runtime: Arc::new(Runtime {
                scheduler: Scheduler::with_quiet_period(quiet),
                ..Runtime::default()
            }),
            ..task.clone()
        }
    }

    /// `OnItemChanged`: an added or updated episode is queued as a changed
    /// item (its quiet period running); `OnItemRemoved` deletes the item's
    /// cache. Nothing without `AutoDetectIntros`.
    #[tokio::test]
    async fn library_changes_queue_their_items() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("cache");
        let found = cache_files(&h, EP_A);
        assert!(!found.is_empty(), "{found:?}");
        h.task.items_changed(&[], &[EP_A], &[]).await;
        assert_eq!(h.task.runtime.scheduler.status().changed_items, 1);
        assert!(
            !h.task.is_running(),
            "a waiting change is not a running scan"
        );
        IntroSkipperAnalysis::items_changed(&h.task, &[], &[], &[EP_A]).await;
        assert!(cache_files(&h, EP_A).is_empty(), "the removed item's cache");

        let off = harness(&TWO_EPISODES, true, r#"{"AutoDetectIntros":false}"#, true).await;
        off.task.items_changed(&[EP_A], &[], &[]).await;
        assert_eq!(off.task.runtime.scheduler.status(), Status::default());
    }

    /// The changed items run once the library has been quiet: their season
    /// is analysed, in an `intro_skipper_automatic` root span tagged with its
    /// trigger, whatever span queued them (LOGGING.md, rule 4).
    #[tokio::test]
    async fn changed_items_are_analysed_after_the_quiet_period() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let task = with_quiet_period(&h.task, Duration::from_millis(50));
        let logs = crate::tests::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        tracing::Instrument::instrument(
            task.items_changed(&[EP_A], &[], &[]),
            tracing::info_span!("request"),
        )
        .await;
        wait_idle(&task).await;
        assert!(h.calls.load(Ordering::SeqCst) > 0);
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        let text = logs.text();
        let started = text
            .lines()
            .find(|line| line.contains("automatic analysis started"))
            .unwrap_or_else(|| panic!("no start line:\n{text}"));
        assert!(
            started.contains(r#" intro_skipper_automatic{trigger="library_change"}: "#),
            "{started}"
        );
        assert!(!started.contains("request"), "not the request's child");
    }

    /// gl-1272: the changed items' pass queues only their seasons' series,
    /// so another series' episode is not probed (`ProbeAudioDuration` on).
    #[tokio::test]
    async fn a_changed_items_pass_probes_only_their_seasons() {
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

        let outcome = task.changed_items_pass(&HashSet::from([EP_A])).await;

        assert_eq!(outcome, Outcome::Completed);
        let probed = ffmpeg.take_probes();
        assert_eq!(probed.len(), 2, "{probed:?}");
        assert!(probed.iter().all(|path| !path.contains("/other/")));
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

    /// PR 1208: a changed-items pass whose Chromaprint check is inconclusive
    /// (ffmpeg has the muxer the startup probe missed) analyses nothing and
    /// holds its items for the next change.
    #[tokio::test]
    async fn an_inconclusive_check_holds_the_changed_items() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let task = DetectSegmentsTask {
            ffmpeg: Arc::new(crate::ffmpeg::FakeFfmpeg {
                chromaprint: true,
                ..crate::ffmpeg::FakeFfmpeg::default()
            }),
            ..h.task.clone()
        };
        let outcome = task.changed_items_pass(&HashSet::from([EP_A])).await;
        assert_eq!(outcome, Outcome::Held);
        let records = h.actions.records();
        assert!(records.is_empty(), "{records:?}");
    }

    /// An episode with no season yet waits when no numbered sibling's season
    /// takes it: nothing resolves, nothing runs.
    #[tokio::test]
    async fn an_episode_without_a_season_waits() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let loose = Uuid::from_u128(0xC1);
        let path = h.cache.path().join("media/loose.mkv");
        std::fs::write(&path, b"").expect("media file");
        h.persistence
            .save_items(&[ferrofin_db::entities::base_items::BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(loose),
                type_: ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Episode)
                    .expect("type")
                    .to_owned(),
                path: Some(path.to_string_lossy().into_owned()),
                run_time_ticks: Some(1_800 * 10_000_000),
                ..Default::default()
            }])
            .await
            .expect("a loose episode");
        assert_eq!(
            h.task.changed_items_pass(&HashSet::from([loose])).await,
            Outcome::Completed
        );
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    }

    /// `SeasonsInScope` (PR 978): a changed in-season special runs the season
    /// it is analysed in, its host, not the Specials season it is stored
    /// under.
    #[tokio::test]
    async fn a_changed_hosted_special_runs_its_host_season() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let (specials, special) = (Uuid::from_u128(0x5ea5_0000), Uuid::from_u128(0xC2));
        let path = h.cache.path().join("media/show/s00e01.mkv");
        std::fs::create_dir_all(path.parent().expect("dir")).expect("dir");
        std::fs::write(&path, b"").expect("media file");
        let stored = |kind| {
            ferrofin_core::item_type_lookup::stored_type_name(kind)
                .expect("type")
                .to_owned()
        };
        h.persistence
            .save_items(&[
                ferrofin_db::entities::base_items::BaseItemEntity {
                    id: ferrofin_db::store::guid_to_db(specials),
                    type_: stored(BaseItemKind::Season),
                    index_number: Some(0),
                    series_id: Some(ferrofin_db::store::guid_to_db(SERIES)),
                    ..Default::default()
                },
                ferrofin_db::entities::base_items::BaseItemEntity {
                    id: ferrofin_db::store::guid_to_db(special),
                    type_: stored(BaseItemKind::Episode),
                    path: Some(path.to_string_lossy().into_owned()),
                    run_time_ticks: Some(1_800 * 10_000_000),
                    season_id: Some(ferrofin_db::store::guid_to_db(specials)),
                    series_id: Some(ferrofin_db::store::guid_to_db(SERIES)),
                    series_name: Some("Show".to_owned()),
                    parent_index_number: Some(0),
                    index_number: Some(1),
                    data: Some(r#"{"AirsBeforeSeasonNumber":1}"#.to_owned()),
                    ..Default::default()
                },
            ])
            .await
            .expect("a hosted special");
        h.persistence
            .set_ancestors(special, &[SERIES, specials])
            .await
            .expect("ancestors");
        assert_eq!(
            h.task.changed_items_pass(&HashSet::from([special])).await,
            Outcome::Completed
        );
        assert!(
            h.calls.load(Ordering::SeqCst) >= TWO_EPISODES.len(),
            "the host season was fingerprinted"
        );
        let records = h.actions.records();
        assert!(
            records.contains_key(&(EP_A, Mode::Introduction)),
            "the host season ran: {records:?}"
        );
        assert!(
            h.task
                .actions
                .season_states(specials)
                .await
                .expect("states")
                .is_empty(),
            "not the Specials season"
        );
    }

    /// A pass after the plugin was turned off does nothing.
    #[tokio::test]
    async fn a_disabled_plugin_runs_nothing() {
        let h = harness(&TWO_EPISODES, false, "{}", true).await;
        assert_eq!(
            h.task.changed_items_pass(&HashSet::from([EP_A])).await,
            Outcome::Completed
        );
        assert_eq!(
            h.task.manual_scan(SEASON).await,
            Outcome::Completed,
            "dropped"
        );
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    }

    /// Chapters that fail to read for one episode, as a locked database
    /// would for one row.
    struct FailFor(Uuid);

    #[async_trait]
    impl ferrofin_traits::chapters::ChapterManager for FailFor {
        async fn supports(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn save_chapters(
            &self,
            _item_id: Uuid,
            _chapters: &[ferrofin_model::entities_media::ChapterInfo],
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_chapter(
            &self,
            _item_id: Uuid,
            _index: i32,
        ) -> Result<Option<ferrofin_model::entities_media::ChapterInfo>, ServiceError> {
            Ok(None)
        }
        async fn get_chapters(
            &self,
            item_id: Uuid,
        ) -> Result<Vec<ferrofin_model::entities_media::ChapterInfo>, ServiceError> {
            if item_id == self.0 {
                Err(ServiceError::backend("chapter table locked"))
            } else {
                Ok(Vec::new())
            }
        }
        async fn delete_chapter_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// PR 1028 and PR 1111: a season that fails is logged and skipped, and
    /// the pass goes on to the others; a scoped pass then fails. It fails
    /// again on the next pass, and is skipped again.
    #[tokio::test]
    async fn a_failing_season_is_skipped_and_the_pass_goes_on() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let media = h.cache.path().join("media");
        let other = Uuid::from_u128(0xB2);
        let (b1, b2) = (Uuid::from_u128(0xB11), Uuid::from_u128(0xB12));
        let episode = |id: Uuid, name: &str, index: i64| {
            let path = media.join(name);
            std::fs::write(&path, b"").expect("media file");
            ferrofin_db::entities::base_items::BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(id),
                type_: ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Episode)
                    .expect("type")
                    .to_owned(),
                path: Some(path.to_string_lossy().into_owned()),
                run_time_ticks: Some(1_800 * 10_000_000),
                season_id: Some(ferrofin_db::store::guid_to_db(other)),
                series_id: Some(ferrofin_db::store::guid_to_db(Uuid::from_u128(0xB3))),
                series_name: Some("Other".to_owned()),
                parent_index_number: Some(2),
                index_number: Some(index),
                ..Default::default()
            }
        };
        h.persistence
            .save_items(&[
                ferrofin_db::entities::base_items::BaseItemEntity {
                    id: ferrofin_db::store::guid_to_db(other),
                    type_: ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Season)
                        .expect("type")
                        .to_owned(),
                    index_number: Some(2),
                    is_folder: true,
                    ..Default::default()
                },
                episode(b1, "s02e01.mkv", 1),
                episode(b2, "s02e02.mkv", 2),
            ])
            .await
            .expect("another season");
        for id in [b1, b2] {
            h.persistence
                .set_ancestors(id, &[other])
                .await
                .expect("ancestors");
        }
        let task = DetectSegmentsTask {
            chapters: Arc::new(FailFor(EP_A)),
            ..h.task.clone()
        };
        let logs = crate::tests::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        let changed = HashSet::from([EP_A, b1]);

        for pass in 1..=2 {
            let outcome = task.changed_items_pass(&changed).await;
            assert!(
                matches!(outcome, Outcome::Failed(_)),
                "pass {pass}: {outcome:?}"
            );
        }

        let failures = logs
            .text()
            .lines()
            .filter(|line| line.contains("failed to analyze the season; skipping it this pass"))
            .filter(|line| line.contains(&SEASON.to_string()))
            .count();
        assert_eq!(failures, 2, "{}", logs.text());
        let records = h.actions.records();
        let of = |ids: [Uuid; 2]| records.keys().any(|(id, _)| ids.contains(id));
        assert!(!of([EP_A, EP_B]), "nothing recorded: {records:?}");
        assert!(of([b1, b2]), "the other season went on");
    }
}
