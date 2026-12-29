//! The Intro Skipper extension — Ferrofin's first built-in extension.
//!
//! Port of the Intro Skipper plugin's orchestration (`QueueManager` +
//! `BaseItemAnalyzerTask` + the I/O half of `ChromaprintAnalyzer`,
//! GPL-3.0-only): group episodes by season, fingerprint each one's intro and
//! credits windows, compare them within the season via [`ferrofin_chromaprint`],
//! and store the shared regions in the plugin's own segment tier
//! ([`ferrofin_traits::intro_skipper`]), publishing them as `Intro`/`Outro`
//! [`MediaSegmentDto`]s — which is
//! what makes jellyfin-web show the "Skip Intro" / "Skip Credits" button.
//!
//! It surfaces on `/Plugins` as "Intro Skipper"; its analysis runs as the
//! `IntroSkipperDetectSegmentsTask` scheduled task and, before the providers,
//! in the "Media Segment Scan" dashboard task (`TaskExtractMediaSegments`,
//! D5); its registered segment provider serves the stored segments to that
//! scan, as the plugin's `SegmentProvider` does. The task self-gates on the
//! plugin's enabled flag; without a Chromaprint backend it warns and runs the
//! analyzers that do not need one.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_chromaprint::AnalysisMode;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::intro_skipper::{AnalysisMode as WireMode, SupportBundle};
use ferrofin_model::media_segments::{MediaSegmentDto, MediaSegmentGenerationRequest};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::{
    self as intro_store, IntroSkipperAnalysis, IntroSkipperSettings,
};
use ferrofin_traits::library::{LibraryManager, VirtualFolderManager};
use ferrofin_traits::media_segments::{MediaSegmentManager, MediaSegmentProvider};
use ferrofin_traits::plugins::{PluginConfigPage, PluginDescriptor, PluginManager};
use ferrofin_traits::tasks::{ScheduledTask, TaskProgress};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ffmpeg::{FfmpegService, ProcessError, ProcessOptions};
use crate::fingerprint::Fingerprinter;

mod audio_stream;
mod automatic;
mod black_frame;
mod chapter_analyzer;
pub(crate) use chapter_analyzer::dotnet_pattern;
mod config_hash;
mod credits_combiner;
mod credits_pass;
mod engine;
mod keyframe_analyzer;
mod keyframe_scan;
mod platform;
mod preview_deriver;
mod projection;
mod queue;
mod scheduler;
mod subtitle_analyzer;
mod support_bundle;

use crate::{Extension, ExtensionContext};
pub use automatic::Runtime;

/// The Intro Skipper's stable plugin id (also its `/Plugins` id) — the
/// **upstream plugin's GUID**, because the vendored dashboard app and third-party
/// client integrations address the plugin by that id.
pub const EXTENSION_ID: Uuid = Uuid::from_u128(0xc83d_86bb_a1e0_4c35_a113_e210_1cf4_ee6b);

/// The Intro Skipper's settings file in Jellyfin's `plugins/configurations`, named after
/// its assembly (`BasePlugin<T>.ConfigurationFileName`), which `/Plugins`
/// reports and adoption imports.
pub const CONFIGURATION_FILE_NAME: &str = "IntroSkipper.xml";

/// The default introduction chapter pattern (intro-skipper `fc9580b`, PR
/// 1134): after an optional number or ♪ prefix or a slash, Intro or
/// Introduction (optionally with Start), or a title starting with OP, Opening,
/// Abertura, オープニング or (Main) Title(s), optionally followed by Theme, Song,
/// Music, Credits, Titles, Sequence or Start, that then ends or meets a
/// separator. "Opening Night" and "Photo Op" stay out, and "Opening Credits"
/// counts as an introduction.
const DEFAULT_INTRO_PATTERN: &str = r"(^[\s0-9.\u266A-]*|/\s*)((Intro|Introduction)(\s+Start)?:?$|(OP[0-9]*|Opening|Abertura|\u30AA\u30FC\u30D7\u30CB\u30F3\u30B0|(Main\s+)?Titles?)(\s+(Theme|Song|Music|Credits|Titles?|Sequences?|Start))?(?![\s:]+End)\s*($|[-\u2013\u2014/:(]))";

/// The default end-credits chapter pattern (`fc9580b`): after an optional
/// number or ♪ prefix, or after `+ , ; :`, a title starting with (The)
/// Credits, ED, Ending, Outro, Closing, Cast List, Abspann, Encerramento or
/// エンディング, optionally followed by Theme, Song, Music or Start, that then ends
/// or meets a colon or a spaced dash; End, Ending, Closing, Early or Final
/// followed by Credits or Titles anywhere in the title. "Ed Gein", "Happy
/// Ending" and "Opening Credits" stay out.
const DEFAULT_CREDITS_PATTERN: &str = r"(^[0-9.\s\u266A]*|[+,;:]\s*)((The\s+)?Credits?|(Mixed\s+)?(ED[0-9]*(v[0-9]+)?|Ending)|Outro|Closing|Cast\s+List|Abspann|Encerramento|\u30A8\u30F3\u30C7\u30A3\u30F3\u30B0)(\s+(Theme|Song|Music|Start))?(?![\s:]+End)\s*($|:|[-\u2013\u2014]\s)|(^|[^a-z])(End|Ending|Closing|Early|Final)\s+(Credits?|Titles?)(?![a-z])(?![\s:]+End)";

/// The default subtitle recap pattern (`67c224a`, PR 1076): recap wordings in
/// English, German, Spanish, French, Portuguese, Italian, Dutch, Japanese,
/// Chinese and Korean. "previously on", the Italian "episodio precedente" and
/// "episodi precedenti" and the Chinese one match anywhere in the cue, and
/// "previously on" ends without a word boundary ("Previously onShow"); the
/// German, Spanish, French, Portuguese, Dutch and Japanese ones must open the
/// cue, since a title card is a whole cue and some also occur in dialogue;
/// the Korean one follows the title, so it must close the cue.
const DEFAULT_SUBTITLE_RECAP_PATTERN: &str = r"\bpreviously\s+on|^\W*(?:zuvor\s+bei|zuletzt\s+bei|was\s+bisher\s+geschah|bisher\s+bei|anteriormente|previamente|précédemment|wat\s+voorafging)|episodio?\s+precedent[ei]|^\W*前回までは|前情提要|지난\s*이야기\W*$";

/// The default subtitle preview pattern (`67c224a`, PR 1076): "next time"
/// only at the start of the cue, after at most one speaker label
/// (`NARRATOR:`, `[Narrator]`, `(narrator)`), so dialogue that only contains
/// it does not match; or "here's the preview" or "now the preview".
const DEFAULT_SUBTITLE_PREVIEW_PATTERN: &str = r"\b(?:here(?:'|’)?s|now)\s+the\s+preview\b|^\W*(?:\[[^\]]*\]|\([^)]*\)|[^\s:]+:)?\s*next\s+time\b";

/// The default recap chapter pattern (`14929a7`, PR 1132): a recap phrase only
/// at the start of the title or after a separator (a hyphen, an en or em dash,
/// or one of `| : . ( ) [ ]`), so "The Last Supper" or "2023 Recap" stay out.
/// "Recap" may be followed by more text. Summary, Previously, Previous
/// episode, Earlier, Last time/week/episode/season, Catch up and (The)
/// Story/Road so far must end the title or meet a separator. Last, Last
/// time/week/episode/season and Catch up may instead be followed by "on".
/// Only "Previously on" or "Previously in" may follow other words.
const DEFAULT_RECAP_PATTERN: &str = r"(^|[-\u2013\u2014|:.()\[\]])\s*(Recap(?![a-z])(?![\s:]+End)|(Last(\s+(time|week|episode|season))?|Catch[ -]?up),?\s+on(?![a-z])|(Summary|Previously|Previous\s+episode|Earlier|Last\s+(time|week|episode|season)|Catch[ -]?up|(The\s+)?(Story|Road)\s+so\s+far)(?![\s:]+End)\s*($|[-\u2013\u2014|:.()\[\]\u2026]))|(^|\s)Previously,?\s+(on|in)(?![a-z])";

/// The default chapter patterns of every release through 12.0.6 that
/// `UpgradeLegacyDefaults` replaces, newest first (frozen). Introduction: from
/// 10.11.22 on, from 10.10.10 to 10.11.21, and before 10.10.10.
const LEGACY_INTRO_PATTERNS: [&str; 3] = [
    r"(^|\s)(Intro|Introduction|OP|Opening)(?![\s:]+End)(\s|:|$)",
    r"(^|\s)(Intro|Introduction|OP|Opening)(?!\sEnd)(\s|$)",
    r"(^|\s)(Intro|Introduction|OP|Opening)(\s|$)",
];

/// Credits: the same three releases, then 10.8 and 10.9 before v0.2.0.18, and
/// 2022 to March 2024.
const LEGACY_CREDITS_PATTERNS: [&str; 5] = [
    r"(^|\s)(Credits?|ED|Ending|Outro)(?![\s:]+End)(\s|:|$)",
    r"(^|\s)(Credits?|ED|Ending|Outro)(?!\sEnd)(\s|$)",
    r"(^|\s)(Credits?|ED|Ending|End|Outro)(\s|$)",
    r"(^|\s)(Credits?|ED|Ending)(\s|$)",
    r"(^|\s)(Credits?|Ending)(\s|$)",
];

/// Recap: from 10.11.22 on, and before it.
const LEGACY_RECAP_PATTERNS: [&str; 2] = [
    r"(^|\s)(Re?cap|Sum{1,2}ary|Prev(ious(ly)?)?|(Last|Earlier)(\s\w+)?|Catch[ -]up)(?![\s:]+End)(\s|:|$)",
    r"(^|\s)(Re?cap|Sum{1,2}ary|Prev(ious(ly)?)?|(Last|Earlier)(\s\w+)?|Catch[ -]up)(?!\sEnd)(\s|:|$)",
];

/// The settings `12.0` removed, which settings saved by Ferrofin's `10.11`
/// port still hold: `CacheFingerprints` (PR 966, fingerprints are always
/// cached), `ExcludeSeries` (`f04deaa` PR 967) and
/// `UseAlternativeBlackFrameAnalyzer` (`300a240` PR 907, not carried over to
/// `UseLegacyBlackFrameAnalyzer`, owner decision D6).
pub const REMOVED_SETTINGS: [&str; 3] = [
    "CacheFingerprints",
    "ExcludeSeries",
    "UseAlternativeBlackFrameAnalyzer",
];

/// The Intro Skipper's configuration document read as `T`, or why it cannot
/// be, naming the setting (`IntroStartOffset: invalid type: …`).
pub(crate) fn read_config<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    let mut document = serde_json::Deserializer::from_slice(bytes);
    let config = serde_path_to_error::deserialize(&mut document).map_err(|e| e.to_string())?;
    document.end().map_err(|e| e.to_string())?;
    Ok(config)
}

/// `PluginConfiguration.UpgradeLegacyDefaults`, as the read view of the
/// stored settings: a chapter pattern still at a default an earlier release
/// saved reads as the current default; one the user edited is kept; and
/// `FirstEpisodeIntroMode` reads as its getter answers. The
/// [`REMOVED_SETTINGS`] are left out, as `XmlSerializer` skips an element the
/// class no longer declares. Like upstream's call in the plugin's
/// constructor, it changes no file, so the stored settings keep the old
/// values until the next save from the settings page.
fn upgrade_legacy_defaults(config: &mut serde_json::Map<String, serde_json::Value>) {
    for member in REMOVED_SETTINGS {
        config.remove(member);
    }
    for (member, legacy, current) in [
        (
            "ChapterAnalyzerIntroductionPattern",
            &LEGACY_INTRO_PATTERNS[..],
            DEFAULT_INTRO_PATTERN,
        ),
        (
            "ChapterAnalyzerEndCreditsPattern",
            &LEGACY_CREDITS_PATTERNS[..],
            DEFAULT_CREDITS_PATTERN,
        ),
        (
            "ChapterAnalyzerRecapPattern",
            &LEGACY_RECAP_PATTERNS[..],
            DEFAULT_RECAP_PATTERN,
        ),
    ] {
        if let Some(value) = config.get_mut(member)
            && value.as_str().is_some_and(|saved| legacy.contains(&saved))
        {
            *value = current.into();
        }
    }
    // The getter's value, as upstream serializes it.
    let switch = |member: &str| config.get(member).and_then(serde_json::Value::as_bool);
    let mode = first_episode_mode(
        config
            .get("FirstEpisodeIntroMode")
            .and_then(serde_json::Value::as_str),
        switch("SkipFirstEpisode").unwrap_or(false),
        switch("SkipFirstEpisodeAnime").unwrap_or(false),
    );
    config.insert("FirstEpisodeIntroMode".to_owned(), mode.into());
}

/// The Intro Skipper extension.
#[derive(Debug, Default, Clone, Copy)]
pub struct IntroSkipperExtension;

impl IntroSkipperExtension {
    /// Creates the extension.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extension for IntroSkipperExtension {
    fn id(&self) -> Uuid {
        EXTENSION_ID
    }

    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: EXTENSION_ID,
            name: "Intro Skipper".to_owned(),
            version: "1.0.0".to_owned(),
            description: "Detects TV episode intros and end credits (Chromaprint audio \
                          fingerprinting) and exposes them as media segments so clients show \
                          Skip Intro / Skip Credits."
                .to_owned(),
            enabled: true,
            has_image: false,
            can_uninstall: false,
            configuration_file_name: Some(CONFIGURATION_FILE_NAME.to_owned()),
        }
    }

    fn default_config(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(&IntroSkipperConfig::default()).unwrap_or_else(|_| b"{}".to_vec())
    }

    fn config_view(&self) -> Option<fn(&mut serde_json::Map<String, serde_json::Value>)> {
        Some(upgrade_legacy_defaults)
    }

    fn config_pages(&self) -> Vec<PluginConfigPage> {
        // The upstream plugin's own dashboard pages, vendored at build time
        // (see `build.rs`): the "Intro Skipper" shell page (main-menu-enabled,
        // vetoed at list time by the `EnableMainMenu` config toggle) plus the
        // built JS/CSS app it loads by name — so the settings page renders
        // exactly as on a Jellyfin-hosted install.
        vec![
            PluginConfigPage {
                name: "Intro Skipper".to_owned(),
                bytes: include_bytes!(concat!(env!("OUT_DIR"), "/introskipper/configPage.html"))
                    .to_vec(),
                enable_in_main_menu: true,
                content_type: None,
                display_name: None,
                menu_icon: None,
            },
            PluginConfigPage {
                name: "introskipper.js".to_owned(),
                bytes: include_bytes!(concat!(env!("OUT_DIR"), "/introskipper/introskipper.js"))
                    .to_vec(),
                enable_in_main_menu: false,
                content_type: None,
                display_name: None,
                menu_icon: None,
            },
            PluginConfigPage {
                name: "introskipper.css".to_owned(),
                bytes: include_bytes!(concat!(env!("OUT_DIR"), "/introskipper/introskipper.css"))
                    .to_vec(),
                enable_in_main_menu: false,
                content_type: None,
                display_name: None,
                menu_icon: None,
            },
        ]
    }

    fn tasks(&self, cx: &ExtensionContext) -> Vec<Arc<dyn ScheduledTask>> {
        let detect = Arc::new(detector(cx));
        vec![
            Arc::clone(&detect) as Arc<dyn ScheduledTask>,
            Arc::new(MediaSegmentScanTask {
                detect: Arc::clone(&detect),
                providers: Arc::clone(&cx.media_segment_scan),
            }),
            Arc::new(CleanCacheTask { detect }),
        ]
    }

    fn media_segment_providers(&self, cx: &ExtensionContext) -> Vec<Arc<dyn MediaSegmentProvider>> {
        vec![Arc::new(SegmentProvider {
            detect: detector(cx),
        })]
    }
}

/// The plugin's `SegmentProvider`: what the plugin's store holds for an
/// episode or movie, none for an excluded episode
/// ([`intro_store::published`]). The core "Media Segment Scan" runs it over
/// the library; it analyses nothing.
struct SegmentProvider {
    /// The detection pass; its segment manager holds this provider, a cycle
    /// that lives as long as the server does.
    detect: DetectSegmentsTask,
}

#[async_trait]
impl MediaSegmentProvider for SegmentProvider {
    fn name(&self) -> &str {
        intro_store::PROVIDER_NAME
    }
    /// The namespace segments were written under before the provider id.
    fn legacy_ids(&self) -> Vec<String> {
        vec!["IntroSkipper".to_owned()]
    }
    async fn is_enabled(&self) -> bool {
        self.detect.enabled().await
    }
    async fn supports(&self, item: &BaseItemEntity) -> Result<bool, ServiceError> {
        if !matches!(
            queue::kind(item),
            Some(BaseItemKind::Episode | BaseItemKind::Movie)
        ) {
            return Ok(false);
        }
        Ok(self
            .detect
            .plugins
            .get_plugin(EXTENSION_ID)
            .await?
            .is_some_and(|plugin| plugin.enabled))
    }
    async fn get_segments(
        &self,
        request: &MediaSegmentGenerationRequest,
    ) -> Result<Vec<MediaSegmentDto>, ServiceError> {
        let stored = self
            .detect
            .actions
            .segments_unless_excluded(request.item_id)
            .await?;
        Ok(intro_store::published(request.item_id, &stored))
    }
    /// A changed file (the scan's prune): [`DetectSegmentsTask::forget_item`],
    /// with the plugin enabled or not, or the old analysis would come back
    /// with it. Upstream's provider has no cleanup and keeps the old analysis.
    async fn cleanup(&self, item_id: Uuid) -> Result<(), ServiceError> {
        self.detect.forget_item(item_id).await
    }
}

/// The detection pass over `cx`. Every instance shares the context's runtime,
/// so the scheduled tasks, the library watcher and the routes' [`analysis`]
/// handle run their passes through one analysis queue (`AnalysisScheduler`).
fn detector(cx: &ExtensionContext) -> DetectSegmentsTask {
    DetectSegmentsTask {
        library: Arc::clone(&cx.library),
        media_segments: Arc::clone(&cx.media_segments),
        plugins: Arc::clone(&cx.plugins),
        fingerprinter: cx.fingerprinter.clone(),
        ffmpeg: Arc::clone(&cx.ffmpeg),
        cache_dir: cx.cache_dir.child("introskipper"),
        runtime: Arc::clone(&cx.intro_skipper_runtime),
        actions: Arc::clone(&cx.intro_skipper),
        virtual_folders: Arc::clone(&cx.virtual_folders),
        chapters: Arc::clone(&cx.chapters),
        localization: Arc::clone(&cx.localization),
        server_config: Arc::clone(&cx.server_config),
        paths: cx.paths.clone(),
    }
}

/// The Intro Skipper's analysis runtime for the plugin routes (`ScanSeason`,
/// `ScanStatus`, `eraseCache`, the segment editor, the support bundle).
#[must_use]
pub fn analysis(cx: &ExtensionContext) -> Arc<dyn IntroSkipperAnalysis> {
    Arc::new(detector(cx))
}

#[async_trait]
impl IntroSkipperAnalysis for DetectSegmentsTask {
    fn is_running(&self) -> bool {
        self.runtime.scheduler.status().is_running()
    }

    fn scan_status(&self, season_id: Uuid) -> intro_store::ScanStatus {
        let (is_queued, failed) = self.runtime.scheduler.scan_status(season_id);
        intro_store::ScanStatus {
            is_running: self.is_running(),
            is_queued,
            failed,
        }
    }

    async fn rescan(&self, season_id: Uuid) -> Result<(), ServiceError> {
        // A disabled .NET plugin is not loaded, so upstream's route 404s; a
        // stale dashboard tab must not erase a season or start ffmpeg here.
        if !self.enabled().await {
            return Err(ServiceError::NotFound(
                "Intro Skipper is disabled".to_owned(),
            ));
        }
        // `ScanAsync`: the request has already returned when the pass runs,
        // which logs its own failure.
        tracing::info!(%season_id, "intro skipper: queued a manual scan");
        if self.runtime.scheduler.scan(season_id) {
            self.start_worker();
        }
        Ok(())
    }

    async fn erase_cache(
        &self,
        items: Option<&[Uuid]>,
        mode: Option<WireMode>,
    ) -> Result<u64, ServiceError> {
        self.erase_cache_files(items, mode).await
    }

    async fn items_changed(&self, added: &[Uuid], updated: &[Uuid], removed: &[Uuid]) {
        DetectSegmentsTask::items_changed(self, added, updated, removed).await;
    }

    async fn plugin_configuration_changed(&self, plugin_id: Uuid) {
        DetectSegmentsTask::plugin_configuration_changed(self, plugin_id).await;
    }

    async fn run_projections(&self) {
        DetectSegmentsTask::run_projections(self).await;
    }

    async fn settings(&self) -> IntroSkipperSettings {
        let config = self.load_config().await;
        IntroSkipperSettings {
            // A negative delay is no delay upstream's CSS can use: default.
            skip_button_hide_delay: u64::try_from(config.skipbutton_hide_delay)
                .unwrap_or_else(|_| IntroSkipperSettings::default().skip_button_hide_delay),
            update_media_segments: config.update_media_segments,
        }
    }

    async fn hides_intros(&self, item_id: Uuid) -> bool {
        self.hides_intros(item_id).await
    }

    async fn displayed_season(
        &self,
        key: Uuid,
    ) -> Result<Option<intro_store::DisplayedSeason>, ServiceError> {
        self.displayed(key).await
    }

    async fn is_known_season(&self, key: Uuid) -> Result<bool, ServiceError> {
        let folders = self.virtual_folders.get_virtual_folders().await?;
        queue::is_known_key(self.library.as_ref(), &folders, key).await
    }

    async fn legacy_preview_from_credits_end(&self, season_id: Uuid) -> bool {
        self.legacy_preview_from_credits_end(season_id).await
    }

    async fn support_bundle(&self, host: intro_store::SupportBundleHost) -> SupportBundle {
        DetectSegmentsTask::support_bundle(self, host).await
    }

    async fn reset_configuration(&self) -> Result<(), ServiceError> {
        DetectSegmentsTask::reset_configuration(self).await
    }

    async fn clear_excluded(
        &self,
        erase_tombstones: bool,
    ) -> Result<intro_store::ExcludedClear, ServiceError> {
        let config = self.load_config().await;
        // `GetExcludedInventoryAsync`: the queue with the excluded items in.
        let mut ids: Vec<Uuid> = self
            .queue(&config, None)
            .await?
            .into_iter()
            .flat_map(|(_, entries)| entries)
            .filter(|e| e.is_excluded)
            .map(|e| e.episode_id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(intro_store::ExcludedClear::default());
        }
        // 12.0's `EraseItemsAsync`: automatic segments only (PR 1091), and
        // every record of the items, together.
        let removed_segments = self
            .actions
            .forget_items(&ids, erase_tombstones, true)
            .await?;
        let removed_cache_entries = self.erase_cache_files(Some(&ids), None).await?;
        if config.update_media_segments {
            for &item_id in &ids {
                if let Err(err) = intro_store::refresh(
                    self.actions.as_ref(),
                    self.media_segments.as_ref(),
                    item_id,
                )
                .await
                {
                    tracing::error!(%err, %item_id, "intro skipper: publishing media segments failed");
                }
            }
        }
        Ok(intro_store::ExcludedClear {
            affected_items: ids.len() as u64,
            removed_segments,
            removed_cache_entries,
        })
    }
}

/// The "Media Segment Scan" task (`TaskExtractMediaSegments`), which this
/// extension registers in place of the core one while it is loaded: the
/// detection pass first (owner decision D5: the scan keeps running
/// detection), then the core task
/// ([`ExtensionContext::media_segment_scan`]), which runs every registered
/// segment provider — this plugin's [`SegmentProvider`], which publishes what
/// detection stored, and any other — over the library.
struct MediaSegmentScanTask {
    detect: Arc<DetectSegmentsTask>,
    providers: Arc<dyn ScheduledTask>,
}

#[async_trait]
impl ScheduledTask for MediaSegmentScanTask {
    fn key(&self) -> &str {
        self.providers.key()
    }
    fn name(&self) -> &str {
        self.providers.name()
    }
    fn description(&self) -> &str {
        self.providers.description()
    }
    fn category(&self) -> &str {
        self.providers.category()
    }
    // The core task's text is its localization keys.
    fn is_localized(&self) -> bool {
        self.providers.is_localized()
    }
    fn description_argument(&self) -> Option<String> {
        self.providers.description_argument()
    }
    fn default_triggers(&self) -> Vec<ferrofin_model::tasks::TaskTriggerInfo> {
        self.providers.default_triggers()
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        self.detect.execute(progress).await?;
        self.providers.execute(progress).await
    }
}

/// The plugin's "Clean Intro Skipper Cache" task (`CleanCacheTask`): drops
/// what nothing analysed needs any more — the segments of items no longer in
/// an analysed library (unpublished first), the cache files of such items and
/// those no current setting reads, and the state of vanished seasons. No
/// default trigger, as upstream.
struct CleanCacheTask {
    detect: Arc<DetectSegmentsTask>,
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for CleanCacheTask {
    fn key(&self) -> &str {
        "CPBIntroSkipperCleanCache"
    }
    fn name(&self) -> &str {
        "Clean Intro Skipper Cache"
    }
    fn description(&self) -> &str {
        "Clear Intro Skipper cache of unused rows."
    }
    fn category(&self) -> &str {
        "Intro Skipper"
    }
    fn default_triggers(&self) -> Vec<ferrofin_model::tasks::TaskTriggerInfo> {
        Vec::new()
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        if self.detect.enabled().await {
            settle(progress, self.detect.request_library(progress, true).await)?;
        }
        progress.report(100.0);
        Ok(())
    }
}

/// `ExclusionListJsonConverter`: an array of strings, nulls skipped. Anything
/// else is refused, as upstream throws (PR 967 dropped the legacy
/// comma-separated string).
fn exclusion_list<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    Ok(Vec::<Option<String>>::deserialize(deserializer)?
        .into_iter()
        .flatten()
        .collect())
}

/// The Intro Skipper's configuration — the full schema of the upstream plugin
/// (`IntroSkipper/Configuration/PluginConfiguration.cs`), so the settings page is
/// 1:1 with it. Field names (via `PascalCase`) and defaults match the C# exactly;
/// `#[serde(default)]` lets a partial JSON fill the rest.
///
/// Not every field drives Ferrofin's current analysis pipeline (which fingerprints
/// intros/credits) — the black-frame, chapter, silence, and keyframe refiners are
/// stored for parity and consumed as those analyzers land. The knobs the pipeline
/// uses today: the `Scan*` toggles, the min/max durations, the analysis window
/// (`AnalysisPercent`/`AnalysisLengthLimit`), the fingerprint match parameters,
/// and the intro and credits offsets.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
#[allow(clippy::struct_excessive_bools)] // a faithful mirror of the plugin's config
pub struct IntroSkipperConfig {
    // ---- General ----------------------------------------------------------
    /// Automatically analyze newly added media.
    pub auto_detect_intros: bool,
    /// Keep existing analysis when the plugin or its plugin-wide settings
    /// change: a season's results rerun only when its own action, overrides,
    /// preview choice, Chromaprint availability or files change, or on a
    /// re-check (`POST /Intros/RecheckAnalysis`).
    pub keep_existing_analysis: bool,
    /// Re-analyze a season once it has settled (no new episodes for a while).
    pub reanalyze_settled_seasons: bool,
    /// A settled season's reanalysis keeps a Chromaprint intro or credits
    /// only when neighbouring episodes share it
    /// (`UseSettledSeasonChromaprintConsensus`, PR 1099).
    pub use_settled_season_chromaprint_consensus: bool,
    /// The episodes such a consensus group aims for, read as 2 to 1000
    /// (`SettledSeasonChromaprintConsensusEpisodes`, PR 1099).
    pub settled_season_chromaprint_consensus_episodes: i32,
    /// Hours without new episodes before a season is "settled".
    pub settled_season_delay_hours: i32,
    /// Update missing media segments during a library scan.
    pub update_media_segments: bool,
    /// Series excluded from analysis (exact, case-insensitive names).
    #[serde(deserialize_with = "exclusion_list")]
    pub series_exclusions: Vec<String>,
    /// Movies excluded from analysis.
    #[serde(deserialize_with = "exclusion_list")]
    pub movie_exclusions: Vec<String>,
    /// Paths excluded from analysis.
    #[serde(deserialize_with = "exclusion_list")]
    pub path_exclusions: Vec<String>,
    /// Detect introductions.
    pub scan_introduction: bool,
    /// Detect end credits.
    pub scan_credits: bool,
    /// Detect recaps.
    pub scan_recap: bool,
    /// Detect previews.
    pub scan_preview: bool,
    /// Detect commercials.
    pub scan_commercial: bool,
    /// Analyze Season 0 (specials / extras).
    pub analyze_season_zero: bool,
    /// Use the File Transformation plugin to patch the web UI.
    pub use_file_transformation_plugin: bool,
    /// Seconds before the client's skip button auto-hides (0 = never).
    pub skipbutton_hide_delay: i32,
    /// Skip intros without showing the skip button (the web client's default
    /// action; a user's own choice wins).
    pub auto_skip_intro: bool,
    /// Skip credits without showing the skip button (the web client's default
    /// action; a user's own choice wins).
    pub auto_skip_credits: bool,
    /// Seconds before a segment's end at which the skip button hides (0 = it
    /// stays for the whole segment).
    pub skip_button_visible_seconds: i32,
    /// Show an Intro Skipper entry in the client's main menu.
    pub enable_main_menu: bool,

    // ---- Analysis ---------------------------------------------------------
    /// Prefer Chromaprint analysis over other analyzers.
    pub prefer_chromaprint: bool,
    /// Allow a chapter-derived segment to ignore the duration limits.
    pub full_length_chapters: bool,
    /// Percent of each item, from the start, to analyze (1–50).
    pub analysis_percent: i32,
    /// Hard cap (minutes) on the analysis window.
    pub analysis_length_limit: i32,
    /// Minimum recap length (seconds).
    pub minimum_recap_duration: i32,
    /// Maximum recap length (seconds).
    pub maximum_recap_duration: i32,
    /// Minimum detected-recap length (seconds).
    pub minimum_recap_detection_duration: i32,
    /// Maximum detected-recap length (seconds).
    pub maximum_recap_detection_duration: i32,
    /// Minimum intro length (seconds) to accept.
    pub minimum_intro_duration: i32,
    /// Maximum intro length (seconds).
    pub maximum_intro_duration: i32,
    /// Minimum credits length (seconds).
    pub minimum_credits_duration: i32,
    /// Maximum credits length (seconds).
    pub maximum_credits_duration: i32,
    /// Maximum movie-credits length (seconds).
    pub maximum_movie_credits_duration: i32,
    /// Minimum preview length (seconds).
    pub minimum_preview_duration: i32,
    /// Maximum preview length (seconds).
    pub maximum_preview_duration: i32,
    /// Minimum commercial length (seconds).
    pub minimum_commercial_duration: i32,
    /// Maximum commercial length (seconds).
    pub maximum_commercial_duration: i32,

    // ---- Detection --------------------------------------------------------
    /// Adjust segment endpoints to the nearest silence point.
    pub adjust_intro_based_on_silence: bool,
    /// Silence noise tolerance (negative dB).
    pub silence_detection_maximum_noise: i32,
    /// Minimum silence duration (seconds) before adjusting.
    pub silence_detection_minimum_duration: f64,
    /// Adjust segment endpoints to the nearest video keyframe.
    pub snap_to_keyframe: bool,
    /// Adjust segment endpoints to the nearest chapter boundary.
    pub adjust_intro_based_on_chapters: bool,
    /// Seconds searched toward a segment's interior for an adjustment point.
    pub adjust_window_inward: f64,
    /// Seconds searched away from a segment for an adjustment point.
    pub adjust_window_outward: f64,
    /// Snap a segment start/end within this many seconds of the episode boundary.
    pub end_snap_threshold: f64,
    /// How a season's first episode's intros are served
    /// (`FirstEpisodeIntroMode`, PR 995): `Analyze`, `Ignore` or
    /// `IgnoreAnime`. Unset in settings saved before it existed, where the
    /// two legacy switches decide ([`first_episode_mode`]).
    pub first_episode_intro_mode: Option<String>,
    /// The legacy switch `FirstEpisodeIntroMode` replaced: ignore intros for
    /// the first episode of a season.
    pub skip_first_episode: bool,
    /// The legacy switch restricting that to anime seasons.
    pub skip_first_episode_anime: bool,
    /// The removed plugin-wide choice to derive an anime episode's preview
    /// from its credits end, kept for the one-time copy into each season
    /// (PR 1180); each season decides since.
    pub anime_preview_from_credits_end: bool,
    /// Seconds of the intro to play before the skip point.
    pub intro_start_offset: i32,
    /// Apply `IntroStartOffset` also when the intro start snaps to the
    /// episode start.
    pub include_intro_start_offset_when_snapping: bool,
    /// Seconds before the intro end to resume playback.
    pub intro_end_offset: i32,
    /// Seconds of the credits to play before the skip point (applied also
    /// when the credits start snaps to the episode start).
    pub credits_start_offset: f64,
    /// Seconds before the credits end to resume playback.
    pub credits_end_offset: f64,
    /// Apply `CreditsEndOffset` also when the credits end snaps to the episode
    /// end.
    pub include_credits_end_offset_when_snapping: bool,

    // ---- Black Frame ------------------------------------------------------
    /// Fall back to black-frame detection for recaps.
    pub detect_recap_using_black_frames: bool,
    /// Start a Chromaprint recap at the fade before its shared sting instead
    /// of 0:00, so a cold open before it is not skipped
    /// (`AnchorRecapToColdOpen`, PR 955).
    pub anchor_recap_to_cold_open: bool,
    /// Detect credits with the legacy black-frame analyzer instead of the
    /// keyframe analyzer (`12.0` PR 907; `10.11`'s
    /// `UseAlternativeBlackFrameAnalyzer`, inverted, is not carried over).
    pub use_legacy_black_frame_analyzer: bool,
    /// Start a credits part on the cut before its first keyframe (the
    /// keyframe analyzer decodes the keyframe gap).
    pub refine_credits_boundary: bool,
    /// Also detect credits on a near-uniform (non-black) card (the keyframe
    /// analyzer's card run).
    pub detect_non_black_credits: bool,
    /// Use chapter markers to locate credits via nearby black frames (the
    /// legacy analyzer only).
    pub use_chapter_markers_black_frame: bool,
    /// Minimum percent of black pixels for a frame to count as black.
    pub black_frame_minimum_percentage: i32,
    /// Luma value below which a pixel is considered black.
    pub black_frame_threshold: i32,

    // ---- Chapters ---------------------------------------------------------
    /// Combine a recognized credits chapter with the keyframe and Chromaprint
    /// candidates (`12.0` PR 958, PR 976); off, a credits chapter that no
    /// story follows settles its episode. Season analyzer actions still
    /// restrict the credits pass.
    pub enhance_chapter_credits: bool,
    /// Regex identifying introduction chapters.
    pub chapter_analyzer_introduction_pattern: String,
    /// Regex identifying end-credits chapters.
    pub chapter_analyzer_end_credits_pattern: String,
    /// Regex identifying preview chapters.
    pub chapter_analyzer_preview_pattern: String,
    /// Regex identifying recap chapters.
    pub chapter_analyzer_recap_pattern: String,
    /// Regex identifying commercial chapters.
    pub chapter_analyzer_commercial_pattern: String,
    /// Also detect known SponsorBlock chapter labels.
    pub enable_sponsor_block_chapter_detection: bool,
    /// Analysis reads the chapters embedded in the media file instead of the
    /// server's chapter table, so chapters other plugins add are ignored; each
    /// analysed episode then costs one ffprobe.
    pub use_embedded_chapters_for_analysis: bool,

    // ---- Subtitles ----------------------------------------------------------
    /// Detect recaps from text subtitle cues matching `SubtitleRecapPattern`
    /// (`e5f447b` PR 1072); each analysed episode then costs one ffprobe and
    /// one ffmpeg run over its first minutes.
    pub enable_subtitle_recap_detection: bool,
    /// Detect previews from text subtitle cues matching
    /// `SubtitlePreviewPattern`; each analysed episode then costs one ffprobe
    /// and one ffmpeg run over its last `MaximumPreviewDuration` seconds.
    pub enable_subtitle_preview_detection: bool,
    /// The .NET regular expression a recap's title card matches, against the
    /// cue text with markup removed and whitespace collapsed.
    pub subtitle_recap_pattern: String,
    /// The .NET regular expression a preview's title card matches, against
    /// the cue text with markup removed and whitespace collapsed.
    pub subtitle_preview_pattern: String,
    /// The comma-separated language codes of the subtitles that subtitle
    /// detection reads (`ger, eng`; ISO 639-1, 639-2/B and 639-2/T alike);
    /// empty reads every language. Untagged streams and sidecars without a
    /// language in their name are always read.
    pub subtitle_languages: String,

    // ---- FFmpeg -----------------------------------------------------------
    /// The maximum number of seasons analysed concurrently (`f0de806`).
    pub max_parallelism: i32,
    /// The relative priority of analysis ffmpeg processes
    /// (`Idle`/`BelowNormal`/`Normal`/`AboveNormal`/`High`/`RealTime`).
    pub process_priority: String,
    /// The codec worker threads of each ffmpeg process; 0 lets ffmpeg choose.
    /// It does not limit how many processes run: `MaxParallelism` does.
    pub process_threads: i32,
    /// Seconds a fingerprint or detection scan may run before its ffmpeg is
    /// killed (0 = no limit).
    pub scan_timeout_seconds: i32,
    /// Decode H.264 and HEVC for the keyframe scan, the recap black-frame
    /// scan and the black interval probe on the hardware the server's
    /// playback uses (NVENC, VAAPI, QSV or VideoToolbox), in software while a
    /// session transcodes video (`12.0`, `3050644`). In no hash: in those
    /// formats, under VAAPI and D3D11VA, the scans matched software's, apart
    /// from the differences upstream accepts. QSV on Windows and VideoToolbox
    /// were not compared, so their rows share software's hash on upstream's
    /// untested assumption that they match too.
    pub use_hardware_decoding: bool,
    /// Probe the audio-stream duration for credits fingerprinting.
    pub probe_audio_duration: bool,
    /// The language tag of the audio stream Chromaprint fingerprints; with
    /// no stream in it, or empty, the stream selection policy below picks
    /// among all of them (`PreferredAudioLanguage`, PR 879).
    pub preferred_audio_language: String,
    /// Fingerprint the stream ffmpeg would pick (the default-disposition
    /// stream, then the most channels, then the lowest index); off, the
    /// lowest index (`PreferAudioStreamWithMostChannels`, PR 879, PR 1109).
    pub prefer_audio_stream_with_most_channels: bool,
    /// Detection-cache compression (`NoCompression`/`Fastest`/`Optimal`/`SmallestSize`).
    pub cache_compression_level: String,

    // ---- Advanced matching (Analysis tab, advanced) -----------------------
    /// Max Hamming distance (bits) two fingerprint points may differ.
    pub maximum_fingerprint_point_differences: i32,
    /// Max gap (seconds) between matched points before a run breaks.
    pub maximum_time_skip: f64,
    /// Fuzzy point-value tolerance when matching points across episodes.
    pub inverted_index_shift: i32,

    /// Server-managed flag: whether the File Transformation plugin is present.
    /// Read-only from the dashboard's perspective; the File Transformation
    /// extension is compiled in, so this is always `true` (the settings page
    /// uses it to enable the `UseFileTransformationPlugin` toggle).
    pub file_transformation_plugin_enabled: bool,
}

/// `PluginConfiguration.FirstEpisodeIntroMode`'s getter: a saved mode
/// (`Ignore`, `IgnoreAnime`, anything else `Analyze`), else what the legacy
/// `SkipFirstEpisode` and `SkipFirstEpisodeAnime` meant.
fn first_episode_mode(saved: Option<&str>, skip: bool, anime_only: bool) -> &'static str {
    match saved {
        Some("Ignore") => "Ignore",
        Some("IgnoreAnime") => "IgnoreAnime",
        None if skip && anime_only => "IgnoreAnime",
        None if skip => "Ignore",
        Some(_) | None => "Analyze",
    }
}

impl IntroSkipperConfig {
    /// [`first_episode_mode`] of these settings.
    fn first_episode_mode(&self) -> &'static str {
        first_episode_mode(
            self.first_episode_intro_mode.as_deref(),
            self.skip_first_episode,
            self.skip_first_episode_anime,
        )
    }

    /// How the analysis runs ffmpeg: `ProcessPriority`, `ProcessThreads` and
    /// `ScanTimeoutSeconds`.
    fn process_options(&self) -> ProcessOptions {
        ProcessOptions::new(
            &self.process_priority,
            self.process_threads,
            self.scan_timeout_seconds,
        )
    }

    /// `ActiveSubtitlePattern(mode, detectionOverride)`: the subtitle pattern
    /// that detects `mode` in a season whose detection override for it is
    /// `detection` (`None` inherits the setting), the single answer to "is
    /// subtitle detection active" (the analysis hash, the analyzer chain and
    /// the subtitle analyzer all ask it); `None` unless the mode is Recap or
    /// Preview, its detection is on and its pattern is not blank.
    fn active_subtitle_pattern(&self, mode: WireMode, detection: Option<bool>) -> Option<&str> {
        let (enabled, pattern) = match mode {
            WireMode::Recap => (
                detection.unwrap_or(self.enable_subtitle_recap_detection),
                &self.subtitle_recap_pattern,
            ),
            WireMode::Preview => (
                detection.unwrap_or(self.enable_subtitle_preview_detection),
                &self.subtitle_preview_pattern,
            ),
            _ => return None,
        };
        (enabled && !pattern.trim().is_empty()).then_some(pattern.as_str())
    }
}

impl Default for IntroSkipperConfig {
    fn default() -> Self {
        Self {
            // General
            auto_detect_intros: true,
            keep_existing_analysis: false,
            reanalyze_settled_seasons: false,
            use_settled_season_chromaprint_consensus: true,
            settled_season_chromaprint_consensus_episodes: 10,
            settled_season_delay_hours: 24,
            update_media_segments: true,
            series_exclusions: Vec::new(),
            movie_exclusions: Vec::new(),
            path_exclusions: Vec::new(),
            scan_introduction: true,
            scan_credits: true,
            scan_recap: true,
            scan_preview: true,
            scan_commercial: true,
            analyze_season_zero: false,
            use_file_transformation_plugin: false,
            skipbutton_hide_delay: 8,
            auto_skip_intro: false,
            auto_skip_credits: false,
            skip_button_visible_seconds: 0,
            enable_main_menu: true,
            // Analysis
            prefer_chromaprint: false,
            full_length_chapters: false,
            analysis_percent: 25,
            analysis_length_limit: 10,
            minimum_recap_duration: 15,
            maximum_recap_duration: 120,
            minimum_recap_detection_duration: 15,
            maximum_recap_detection_duration: 120,
            minimum_intro_duration: 15,
            maximum_intro_duration: 120,
            minimum_credits_duration: 15,
            maximum_credits_duration: 450,
            maximum_movie_credits_duration: 900,
            minimum_preview_duration: 15,
            maximum_preview_duration: 120,
            minimum_commercial_duration: 15,
            maximum_commercial_duration: 120,
            // Detection
            adjust_intro_based_on_silence: true,
            silence_detection_maximum_noise: -50,
            silence_detection_minimum_duration: 0.33,
            snap_to_keyframe: true,
            adjust_intro_based_on_chapters: true,
            adjust_window_inward: 5.0,
            adjust_window_outward: 2.0,
            end_snap_threshold: 2.0,
            first_episode_intro_mode: None,
            skip_first_episode: false,
            skip_first_episode_anime: false,
            anime_preview_from_credits_end: false,
            intro_start_offset: 0,
            include_intro_start_offset_when_snapping: false,
            intro_end_offset: 0,
            credits_start_offset: 0.0,
            credits_end_offset: 0.0,
            include_credits_end_offset_when_snapping: false,
            // Black Frame
            detect_recap_using_black_frames: false,
            anchor_recap_to_cold_open: false,
            use_legacy_black_frame_analyzer: false,
            refine_credits_boundary: true,
            detect_non_black_credits: true,
            use_chapter_markers_black_frame: true,
            black_frame_minimum_percentage: 85,
            black_frame_threshold: 28,
            // Chapters
            enhance_chapter_credits: false,
            chapter_analyzer_introduction_pattern: DEFAULT_INTRO_PATTERN.to_owned(),
            chapter_analyzer_end_credits_pattern: DEFAULT_CREDITS_PATTERN.to_owned(),
            chapter_analyzer_preview_pattern: r"(^|\s)(Preview|PV|Sneak\s?Peek|Coming\s?(Up|Soon)|Next\s+(time|on|episode)|Extra|Teaser|Trailer)(?![\s:]+End)(\s|:|$)".to_owned(),
            chapter_analyzer_recap_pattern: DEFAULT_RECAP_PATTERN.to_owned(),
            chapter_analyzer_commercial_pattern:
                r"(^|\s)(Ad(vert(isement)?)?|Commercial|Intermission)(?![\s:]+End)(\s|:|$)".to_owned(),
            enable_sponsor_block_chapter_detection: true,
            use_embedded_chapters_for_analysis: false,
            // Subtitles
            enable_subtitle_recap_detection: false,
            enable_subtitle_preview_detection: false,
            subtitle_recap_pattern: DEFAULT_SUBTITLE_RECAP_PATTERN.to_owned(),
            subtitle_preview_pattern: DEFAULT_SUBTITLE_PREVIEW_PATTERN.to_owned(),
            subtitle_languages: String::new(),
            // FFmpeg
            max_parallelism: 2,
            process_priority: "BelowNormal".to_owned(),
            process_threads: 0,
            scan_timeout_seconds: crate::ffmpeg::DEFAULT_SCAN_TIMEOUT_SECONDS,
            use_hardware_decoding: false,
            probe_audio_duration: false,
            preferred_audio_language: String::new(),
            prefer_audio_stream_with_most_channels: true,
            cache_compression_level: "Optimal".to_owned(),
            // Advanced matching
            maximum_fingerprint_point_differences: 6,
            maximum_time_skip: 3.5,
            inverted_index_shift: 2,
            // The File Transformation extension is compiled in, so it is
            // always "installed" (the upstream flag = plugin presence).
            file_transformation_plugin_enabled: true,
        }
    }
}

impl IntroSkipperConfig {
    /// `SettledSeasonChromaprintConsensusEpisodes` as its setter clamps it.
    pub(crate) fn settled_consensus_episodes(&self) -> i32 {
        self.settled_season_chromaprint_consensus_episodes
            .clamp(2, 1000)
    }
}

/// The scheduled task that detects intros/credits across the library.
#[derive(Clone)]
struct DetectSegmentsTask {
    library: Arc<dyn LibraryManager>,
    media_segments: Arc<dyn MediaSegmentManager>,
    plugins: Arc<dyn PluginManager>,
    fingerprinter: Option<Arc<dyn Fingerprinter>>,
    /// Silence and keyframe detection, the audio duration probe.
    ffmpeg: Arc<dyn FfmpegService>,
    cache_dir: ferrofin_util::directory_path::DirectoryPath,
    /// The shared run state, with the analysis queue.
    runtime: Arc<Runtime>,
    /// The per-season analyzer actions (`POST /Intros/AnalyzerActions/UpdateSeason`).
    actions: Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperStore>,
    /// The libraries, whose options decide which ones are analysed.
    virtual_folders: Arc<dyn VirtualFolderManager>,
    /// Items' chapters (segment bounds snap to them).
    chapters: Arc<dyn ferrofin_traits::chapters::ChapterManager>,
    /// The server's `ChapterNameValue`, for untitled embedded chapters.
    localization: Arc<dyn ferrofin_traits::localization::LocalizationManager>,
    /// The server's `DisplaySpecialsWithinSeasons`, which decides what the
    /// dashboard shows under a season.
    server_config: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
    /// Items' metadata folders, where subtitles saved for them live.
    paths: Option<Arc<dyn ferrofin_traits::system::PathManager>>,
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for DetectSegmentsTask {
    fn key(&self) -> &str {
        "IntroSkipperDetectSegmentsTask"
    }
    fn name(&self) -> &str {
        "Detect and Analyze Media Segments"
    }
    fn description(&self) -> &str {
        "Analyzes media to determine the timestamp and length of intros and credits."
    }
    /// Daily at midnight, as upstream.
    fn default_triggers(&self) -> Vec<ferrofin_model::tasks::TaskTriggerInfo> {
        vec![ferrofin_model::tasks::TaskTriggerInfo {
            type_: ferrofin_model::tasks::TaskTriggerInfoType::DailyTrigger,
            time_of_day_ticks: Some(0),
            ..ferrofin_model::tasks::TaskTriggerInfo::default()
        }]
    }
    fn category(&self) -> &str {
        "Intro Skipper"
    }

    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // Gate on the plugin being enabled (live toggle — no restart needed).
        if !self.enabled().await {
            tracing::debug!("intro skipper disabled; skipping analysis");
            return Ok(());
        }
        // Upstream analyses without Chromaprint too: the other analyzers still
        // run, and the season state records it (a later Chromaprint changes
        // the configuration hash, so those episodes are analysed again).
        if self.fingerprinter.is_none() {
            tracing::warn!(
                "intro skipper: no Chromaprint backend — use an ffmpeg built with the \
                 `chromaprint` muxer (jellyfin-ffmpeg is), or install `chromaprint`/`fpcalc`, \
                 to enable intro/credits detection"
            );
        }
        // `RunLibraryAsync`: the pass runs on the analysis queue once any
        // pass in flight and every pending manual scan have run, and this
        // waits for it, so the dashboard shows the task running for as long
        // as its pass does. It cancels no other pass.
        settle(progress, self.request_library(progress, false).await)
    }
}

/// A scheduled task's result from its pass: a stopped pass is recorded as
/// cancelled, a failed one fails the run.
fn settle(progress: &TaskProgress, outcome: scheduler::Outcome) -> Result<(), ServiceError> {
    match outcome {
        scheduler::Outcome::Completed | scheduler::Outcome::Held => Ok(()),
        scheduler::Outcome::Cancelled => {
            progress.stopped();
            Ok(())
        }
        scheduler::Outcome::Failed(err) => Err(ServiceError::backend(err)),
    }
}

/// Whether a capability check, run while no fingerprinter exists, leaves
/// Chromaprint's availability open (`FFmpegCheckResult.IsInconclusive`, PR
/// 1208). The fingerprinter is chosen once at startup, so a check that now
/// finds the `chromaprint` muxer means that startup probe failed, and a probe
/// that cannot run after ffmpeg reported its version is upstream's
/// `unknown_error`. A missing muxer settles it, and so does an ffmpeg that
/// cannot even report its version: without ffmpeg, chapters still analyse.
fn chromaprint_unknown(check: &crate::ffmpeg::FfmpegCheck) -> bool {
    match check.status {
        "chromaprint_not_supported" => false,
        "unknown_error" => check
            .logs
            .last()
            .is_some_and(|(name, _)| *name != "version"),
        _ => true,
    }
}

impl DetectSegmentsTask {
    /// Whether a pass must not run (PR 1208): Chromaprint's availability is
    /// not established, and a pass without it would record its analysis
    /// under hashes the next pass with it reopens. With a fingerprinter
    /// nothing is checked (upstream keeps a successful check).
    async fn chromaprint_unsettled(&self) -> bool {
        if self.fingerprinter.is_some() {
            return false;
        }
        let check = self.ffmpeg.check().await;
        let unknown = chromaprint_unknown(&check);
        if unknown {
            tracing::warn!(
                status = check.status,
                "intro skipper: analysis skipped, its results kept: the ffmpeg capability check \
                 was inconclusive; Chromaprint is probed at startup, so restart the server to retry"
            );
        }
        unknown
    }

    /// The queue (`SeasonResolver.ResolveLibrary(includeExcluded: true)`):
    /// every entry, excluded ones flagged; with `scope`, just the seasons (and
    /// movies) keyed by or holding one of its ids, as `SeasonsInScope`
    /// filters a scoped pass.
    async fn queue(
        &self,
        config: &IntroSkipperConfig,
        scope: Option<&HashSet<Uuid>>,
    ) -> Result<queue::Queue, ServiceError> {
        Ok(self.inventory(config, scope).await?.0)
    }

    /// [`Self::queue`], with how many items it could not queue for want of a
    /// path ([`queue::build`]).
    async fn inventory(
        &self,
        config: &IntroSkipperConfig,
        scope: Option<&HashSet<Uuid>>,
    ) -> Result<(queue::Queue, usize), ServiceError> {
        let folders = self.virtual_folders.get_virtual_folders().await?;
        queue::build(self.library.as_ref(), &folders, config, true, scope).await
    }

    /// `SeasonResolver.ResolveDisplayed` ([`queue::displayed`]), with the
    /// server's `DisplaySpecialsWithinSeasons` (Jellyfin's default, on, when
    /// the server configuration cannot be read).
    async fn displayed(
        &self,
        key: Uuid,
    ) -> Result<Option<intro_store::DisplayedSeason>, ServiceError> {
        let specials_within_seasons = match self.server_config.configuration().await {
            Ok(config) => config.display_specials_within_seasons,
            Err(err) => {
                tracing::warn!(%err, "intro skipper: server configuration unreadable; specials are shown within seasons");
                true
            }
        };
        let folders = self.virtual_folders.get_virtual_folders().await?;
        let config = self.load_config().await;
        queue::displayed(
            self.library.as_ref(),
            &folders,
            &config,
            specials_within_seasons,
            key,
        )
        .await
    }

    /// `PluginConfiguration.LegacyPreviewFromCreditsEnd` of the season the
    /// dashboard shows: the removed plugin-wide switch on, and the season's
    /// episodes an anime series' (a movie, keyed by its own id, never is). An
    /// unreadable library reads as not deriving.
    async fn legacy_preview_from_credits_end(&self, season_id: Uuid) -> bool {
        if !self.load_config().await.anime_preview_from_credits_end {
            return false;
        }
        // As the first-episode filter finds a season's episodes: by ancestry.
        let query = ferrofin_traits::options::InternalItemsQuery {
            is_virtual_item: Some(false),
            limit: Some(1),
            ..queue::episodes_below(season_id)
        };
        let series = match self.library.get_item_list(&query).await {
            Ok(episodes) => episodes
                .first()
                .and_then(|e| e.series_id.as_deref())
                .and_then(|id| Uuid::parse_str(id).ok()),
            Err(err) => {
                tracing::warn!(%err, %season_id, "intro skipper: season unreadable; its legacy preview choice reads as off");
                None
            }
        };
        match series {
            Some(series) => matches!(
                self.library.get_item_by_id(series).await,
                Ok(Some(series)) if queue::is_anime(&series)
            ),
            None => false,
        }
    }

    /// `PreviewSettingMigration` (PR 1180), tried once per start, before the
    /// first pass analyses anything: the removed plugin-wide
    /// `AnimePreviewFromCreditsEnd` is copied into every season it made derive
    /// previews (each with an anime episode), a choice already stored kept,
    /// and the completion recorded in the same transaction, after which a
    /// season without a choice derives none. With the switch off only the
    /// completion is recorded. Libraries the plugin is disabled in count, so
    /// their choices are there if they are enabled later. While an item has
    /// no path the copy waits for the next start, storing nothing; so does a
    /// failure, logged. It only adds rows the previous version never reads,
    /// so it is safe beside it in a rolling update.
    pub(super) async fn migrate_preview_setting(&self) {
        if self
            .runtime
            .preview_setting_tried
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        match self.actions.preview_setting_migrated().await {
            Ok(false) => {}
            Ok(true) => return,
            Err(err) => {
                tracing::warn!(%err, "intro skipper: could not read whether the preview setting was migrated");
                return;
            }
        }
        let config = self.load_config().await;
        let enabled = if config.anime_preview_from_credits_end {
            match self.legacy_preview_seasons(&config).await {
                Ok(Some(seasons)) => seasons,
                Ok(None) => {
                    tracing::warn!(
                        "intro skipper: could not migrate the legacy post-credits preview choice: some library items cannot be resolved yet; retrying at the next server start"
                    );
                    return;
                }
                Err(err) => {
                    tracing::warn!(%err, "intro skipper: could not migrate the legacy post-credits preview choice; retrying at the next server start");
                    return;
                }
            }
        } else {
            Vec::new()
        };
        match self
            .actions
            .complete_preview_setting_migration(&enabled)
            .await
        {
            Ok(()) => tracing::info!(
                seasons = enabled.len(),
                "intro skipper: migrated the legacy post-credits preview choice into each season"
            ),
            Err(err) => {
                tracing::warn!(%err, "intro skipper: could not migrate the legacy post-credits preview choice; retrying at the next server start");
            }
        }
    }

    /// The seasons (with an anime episode) of every library, the ones the
    /// plugin is disabled in included, or `None` while an item cannot be
    /// queued for want of a path (`ResolveLibrary(includeExcluded: true,
    /// includePluginDisabled: true, countUnresolvedItems: true)`).
    async fn legacy_preview_seasons(
        &self,
        config: &IntroSkipperConfig,
    ) -> Result<Option<Vec<Uuid>>, ServiceError> {
        let mut folders = self.virtual_folders.get_virtual_folders().await?;
        for options in folders
            .iter_mut()
            .filter_map(|f| f.library_options.as_mut())
        {
            options
                .disabled_media_segment_providers
                .retain(|p| p != queue::PLUGIN_NAME);
        }
        let (queue, missing) =
            queue::build(self.library.as_ref(), &folders, config, true, None).await?;
        // shortcut: an episode with no season yet is skipped by the queue,
        // not counted here as upstream's `HasUnresolvedItems` does; its season
        // reads as not deriving if it first appears after the copy.
        Ok((missing == 0).then(|| {
            queue
                .into_iter()
                .filter(|(_, entries)| {
                    entries
                        .iter()
                        .any(|e| e.category == queue::Category::AnimeEpisode)
                })
                .map(|(season, _)| season)
                .collect()
        }))
    }

    /// The background analysis pass (`DetectSegmentsTask` →
    /// `AnalyzeItemsAsync`): build the queue and analyse it. Season state is
    /// left alone — only the Clean Intro Skipper Cache task drops it, as
    /// upstream's `CleanSeasonStateAsync` runs only there, so a library taken
    /// out of analysis keeps its seasons' settings.
    #[tracing::instrument(name = "extension_run", skip_all, fields(extension = "intro_skipper"))]
    async fn run_analysis(
        &self,
        progress: &TaskProgress,
        config: &IntroSkipperConfig,
        recheck: &str,
    ) {
        // The bundle lists the failures since the last full pass.
        self.runtime.reset_fingerprint_failures();
        let queue = match self.queue(config, None).await {
            Ok(queue) => queue,
            Err(err) => {
                tracing::warn!(%err, "intro skipper: could not build the analysis queue");
                return;
            }
        };
        // A full pass skips a failed season and goes on (PR 1028): each is
        // logged, and analysed again on the next pass.
        let (stored, failed) = self.analyze_queue(queue, config, recheck, progress).await;
        progress.report(100.0);
        tracing::info!(
            analyzed = stored,
            failed_seasons = failed,
            "intro skipper: analysis complete"
        );
    }

    /// `MediaSegmentsFirstEpisodeFilter`: unless `FirstEpisodeIntroMode` is
    /// `Analyze`, the Intro segments of a season's first episode (by index,
    /// real episodes only, under the season in either layout, PR 1160) are
    /// hidden — of an anime series only, with `IgnoreAnime`.
    async fn hides_intros(&self, item_id: Uuid) -> bool {
        if !self.enabled().await {
            return false;
        }
        let config = self.load_config().await;
        let mode = config.first_episode_mode();
        if mode == "Analyze" {
            return false;
        }
        let episode = match self.library.get_item_by_id(item_id).await {
            Ok(Some(episode)) => episode,
            Ok(None) => return false,
            Err(err) => {
                tracing::warn!(%err, %item_id, "intro skipper: item unreadable; its intros are shown");
                return false;
            }
        };
        if queue::kind(&episode) != Some(ferrofin_model::data::BaseItemKind::Episode) {
            return false;
        }
        let Some(season_id) = episode
            .season_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .filter(|id| !id.is_nil())
        else {
            tracing::debug!(%item_id, "intro skipper: episode without a season; intros shown");
            return false;
        };
        // By ancestry, not `ParentId`: an episode of a virtual season is
        // stored under its series, with the season among its ancestors.
        let query = ferrofin_traits::options::InternalItemsQuery {
            is_virtual_item: Some(false),
            order_by: vec![(
                ferrofin_model::live_tv::ItemSortBy::IndexNumber,
                ferrofin_model::dto::SortOrder::Ascending,
            )],
            limit: Some(1),
            ..queue::episodes_below(season_id)
        };
        let first = match self.library.get_item_list(&query).await {
            Ok(items) => items
                .into_iter()
                .next()
                .and_then(|first| Uuid::parse_str(&first.id).ok()),
            Err(err) => {
                tracing::warn!(%err, %item_id, %season_id, "intro skipper: season unreadable; its intros are shown");
                return false;
            }
        };
        if first != Some(item_id) {
            return false;
        }
        if mode == "Ignore" {
            tracing::debug!(%item_id, %season_id, "intro skipper: first episode's intros hidden");
            return true;
        }
        let series = episode
            .series_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok());
        match series {
            Some(series) => matches!(
                self.library.get_item_by_id(series).await,
                Ok(Some(series)) if queue::is_anime(&series)
            ),
            None => false,
        }
    }

    /// `CleanCacheTask.ExecuteAsync`, run as a pass of the analysis queue
    /// (waiting out a running pass): upstream takes no lock, so a pass
    /// analysing a new episode between the clean's queue snapshot and its
    /// delete could lose that episode's segments — an accepted divergence. An
    /// incomplete or empty queue removes nothing (PR 948, PR 847): every
    /// removal below starts from what is not in it.
    pub(super) async fn clean_cache(&self) -> Result<(), ServiceError> {
        let config = self.load_config().await;
        // Excluded items keep their state: only leaving a library is stale.
        let (queue, missing) = self.inventory(&config, None).await?;
        if missing > 0 {
            tracing::warn!(
                items = missing,
                "intro skipper: skipping cache cleanup: items without a path could not be queued, so stale-data detection would over-delete"
            );
            return Ok(());
        }
        let live: HashSet<Uuid> = queue
            .iter()
            .flat_map(|(_, entries)| entries.iter().map(|e| e.episode_id))
            .collect();
        if live.is_empty() {
            tracing::warn!(
                "intro skipper: skipping cache cleanup: no episodes or movies were found in enabled libraries. To erase Intro Skipper data intentionally, use the erase actions on the plugin configuration page"
            );
            return Ok(());
        }
        let stale: Vec<Uuid> = self
            .actions
            .stored_item_ids()
            .await?
            .into_iter()
            .filter(|id| !live.contains(id))
            .collect();
        if !stale.is_empty() {
            // Unpublished first, so a failure leaves the segments for a
            // later run to hand off again.
            if config.update_media_segments {
                for &item_id in &stale {
                    intro_store::remove_published(self.media_segments.as_ref(), item_id).await?;
                }
            }
            self.actions.delete_items(&stale).await?;
        }
        let removed = self.remove_stale_cache_files(&live, &config).await;
        let seasons: Vec<Uuid> = queue.iter().map(|(season, _)| *season).collect();
        self.actions.retain_seasons(&seasons).await?;
        tracing::info!(
            stale_items = stale.len(),
            cache_files = removed,
            "intro skipper: cache cleaned"
        );
        Ok(())
    }

    /// Deletes the cache files of items not in `live`, and those no current
    /// setting reads — an older tag's, or a detection made under other
    /// settings (upstream's one row per key is overwritten; files under a new
    /// hash are new files). How many went.
    async fn remove_stale_cache_files(
        &self,
        live: &HashSet<Uuid>,
        config: &IntroSkipperConfig,
    ) -> u64 {
        let mut entries = match tokio::fs::read_dir(self.cache_dir.resolve()).await {
            Ok(entries) => entries,
            Err(err) => {
                tracing::debug!(%err, "intro skipper: no cache to clean");
                return 0;
            }
        };
        let mut removed = 0;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let Some(current) = name.to_str().map(|n| cache_file_current(n, live, config)) else {
                continue;
            };
            if current != Some(false) {
                continue;
            }
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => {
                    tracing::debug!(file = ?name, "intro skipper: stale cache file removed");
                    removed += 1;
                }
                Err(err) => {
                    tracing::debug!(%err, file = ?name, "intro skipper: stale cache file kept");
                }
            }
        }
        removed
    }

    /// A manual scan's pass (`AnalysisScheduler.RunScanAsync`): the season is
    /// resolved now, as the dashboard shows it ([`Self::displayed`]), its
    /// analysed items' automatic segments and cache erased and republished
    /// (`EraseItemsAsync(eraseCache: true)`), then the seasons they are
    /// analysed in run (`AnalyzeItemsAsync(itemIds, manualScan: true)`), so a
    /// hosted special's scan runs its host season. Season 0 is included while
    /// `AnalyzeSeasonZero` is off (PR 1106). An inconclusive Chromaprint check
    /// fails it before the erase, which keeps the season's analysis
    /// (PR 1208); so does a failed erase, and a season that fails to analyse
    /// fails it (PR 1111). A key that no longer resolves, or resolves to
    /// nothing to analyse, completes without running.
    async fn rescan_season(&self, season_id: Uuid) -> Result<(), ServiceError> {
        if self.chromaprint_unsettled().await {
            return Err(ServiceError::backend(
                "the ffmpeg capability check was inconclusive",
            ));
        }
        let Some(season) = self.displayed(season_id).await? else {
            tracing::info!(%season_id, "intro skipper: skipping the manual scan: it no longer resolves to a season");
            return Ok(());
        };
        let ids = season.episodes;
        if ids.is_empty() {
            tracing::info!(%season_id, "intro skipper: skipping the manual scan: the season has no items to analyse");
            return Ok(());
        }
        let recheck = self.recheck_request().await?;
        let config = IntroSkipperConfig {
            analyze_season_zero: true,
            ..(*self.load_config().await).clone()
        };
        // 12.0's `EraseItemsAsync`: user segments stay (PR 1091); what a
        // user deleted may be found again (`eraseTombstones: true`).
        self.actions.forget_items(&ids, true, true).await?;
        if let Err(err) = self.erase_cache_files(Some(&ids), None).await {
            tracing::warn!(%err, %season_id, "intro skipper: could not erase the season's cache");
        }
        if config.update_media_segments {
            for &item_id in &ids {
                if let Err(err) = intro_store::refresh(
                    self.actions.as_ref(),
                    self.media_segments.as_ref(),
                    item_id,
                )
                .await
                {
                    tracing::error!(%err, %item_id, "intro skipper: publishing media segments failed");
                }
            }
        }
        let scope: HashSet<Uuid> = ids.into_iter().collect();
        let queue = self.queue(&config, Some(&scope)).await?;
        let (stored, failed) = self
            .analyze_queue(queue, &config, &recheck, &TaskProgress::default())
            .await;
        tracing::info!(%season_id, analyzed = stored, "intro skipper: season rescanned");
        if failed > 0 {
            return Err(ServiceError::backend("the season could not be analysed"));
        }
        Ok(())
    }

    /// Forgets what was detected in an item's old file, so the next pass
    /// analyses the new one: its detection caches, then its detected segments
    /// and records; segments a user entered stay.
    /// Only a changed file's prune runs it (the provider's cleanup), and a
    /// season's analysis that was working on the item when it ran, once more
    /// after storing its results ([`Self::forget_changed`]).
    async fn forget_item(&self, item_id: Uuid) -> Result<(), ServiceError> {
        // Caches first: if the store write then fails, the old analysis
        // stands whole, where the other order could analyse the new file
        // from the old one's prints. A file that cannot be removed is passed
        // over, as the erase route does.
        let forget = async {
            let removed = self.erase_cache_files(Some(&[item_id]), None).await?;
            // The item still exists: what a user deleted stays deleted
            // (`CleanupExtractedData`, `eraseTombstones: false`).
            // Its scan clears the item's published rows (`delete_segments`).
            self.actions.forget_items(&[item_id], false, false).await?;
            Ok::<_, ServiceError>(removed)
        };
        let removed = self.runtime.analyses.change(&item_id, forget).await?;
        tracing::debug!(%item_id, cache_files = removed, "intro skipper: a changed file's analysis forgotten");
        Ok(())
    }

    /// Deletes the detection caches (`{item}.{mode tag}.…`: prints, silences,
    /// keyframes) of `items` (all when `None`) for `mode` (all when `None`).
    /// Like the plugin's `DeleteByMode`.
    async fn erase_cache_files(
        &self,
        items: Option<&[Uuid]>,
        mode: Option<WireMode>,
    ) -> Result<u64, ServiceError> {
        let tags: Option<&[&str]> = match mode {
            None => None,
            // Older tags are orphaned caches of the same mode (see `mode_tag`).
            Some(WireMode::Introduction) => Some(&["intro2", "intro"]),
            Some(WireMode::Credits) => Some(&["credits3", "credits2", "credits"]),
            Some(WireMode::Recap) => Some(&["recap2", "recap"]),
            Some(WireMode::Preview) => Some(&["preview"]),
            Some(WireMode::Commercial) => Some(&["commercial"]),
            Some(WireMode::Unrecognized(_)) => return Ok(0),
        };
        let mut entries = match tokio::fs::read_dir(self.cache_dir.resolve()).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(ServiceError::backend(err.to_string())),
        };
        let mut removed = 0;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|err| ServiceError::backend(err.to_string()))?
        {
            let path = entry.path();
            // Every detection's cache (`DeleteForItem`/`DeleteByMode`).
            if path.extension().is_none_or(|ext| {
                ![
                    "fp",
                    SILENCE_CACHE,
                    KEYFRAME_CACHE,
                    BLACK_FRAME_CACHE,
                    BLACK_INTERVAL_CACHE,
                    KEYFRAME_PAGE_CACHE,
                    CUT_CACHE,
                    RETIRED_KEYFRAME_VISUAL_CACHE,
                ]
                .contains(&ext.to_str().unwrap_or_default())
            }) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let mut parts = name.splitn(3, '.');
            let (Some(item), Some(tag)) = (parts.next(), parts.next()) else {
                continue;
            };
            let item_matches =
                items.is_none_or(|items| Uuid::parse_str(item).is_ok_and(|id| items.contains(&id)));
            let tag_matches = tags.is_none_or(|tags| tags.contains(&tag));
            if item_matches && tag_matches && tokio::fs::remove_file(entry.path()).await.is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Whether the extension's plugin is currently enabled.
    async fn enabled(&self) -> bool {
        matches!(
            self.plugins.get_plugin(EXTENSION_ID).await,
            Ok(Some(p)) if p.enabled
        )
    }

    /// The re-check request (`GetAnalysisRecheckRequestAsync`), which every
    /// pass reads before its configuration, as upstream's season pass reads
    /// it before the live configuration: a request made after the read waits
    /// for the next pass, so no result analysed under the settings this pass
    /// read is kept under it. A failed read fails the pass before it runs.
    async fn recheck_request(&self) -> Result<String, ServiceError> {
        self.actions.analysis_recheck_request().await
    }

    /// The configuration: cached after the first read, until the next save
    /// (`plugin_configuration_changed`); defaults when it cannot be read,
    /// which are not cached, so a transient failure does not hide the saved
    /// settings. A stored document its type cannot read is the defaults until
    /// the next save, with a warning naming the setting ([`read_config`]).
    async fn load_config(&self) -> Arc<IntroSkipperConfig> {
        let mut cached = self.runtime.config.lock().await;
        if let Some(config) = &*cached {
            return Arc::clone(config);
        }
        let bytes = match self.plugins.get_plugin_configuration(EXTENSION_ID).await {
            Ok(bytes) => bytes,
            Err(e) => {
                // Not cached, so it repeats on every read: `debug` (LOGGING.md §1).
                tracing::debug!(error = %e, "Intro Skipper configuration not read; using the defaults");
                return Arc::new(IntroSkipperConfig::default());
            }
        };
        let config = Arc::new(read_config(&bytes).unwrap_or_else(|e| {
            // Cached until the next save, so this warns once per save.
            tracing::warn!(error = %e, "Intro Skipper configuration unusable; analysing with the defaults");
            IntroSkipperConfig::default()
        }));
        *cached = Some(Arc::clone(&config));
        config
    }

    /// The cache file of an episode window's fingerprint.
    fn print_path(&self, id: Uuid, start: f64, end: f64, mode: AnalysisMode) -> PathBuf {
        self.cache_dir
            .join(format!("{id}.{}.{start:.0}-{end:.0}.fp", mode_tag(mode)))
    }

    /// Fingerprints an episode window from the item's audio stream
    /// ([`audio_stream::resolve`]), through its cache file, always (PR 966
    /// removed `CacheFingerprints`: a new episode is compared with its
    /// analysed siblings' cached prints).
    ///
    /// A print is keyed by the item, the mode and the window in whole
    /// seconds, and holds its stream ([`decode_print`]); like 12.0's since PR
    /// 971 it carries no settings hash: the settings `DetectionCache` folded
    /// in (`AnalysisPercent`, `AnalysisLengthLimit`, the credits maxima,
    /// `ProbeAudioDuration`) change a print by moving its window — except by
    /// less than half a second (an audio stream barely shorter than the
    /// container, a file replaced by one of nearly the same length), when the
    /// old print is reused with its times off by that much. A recap reads and
    /// writes the introduction's print, the same window (PR 954); one an older
    /// version cached under the recap's own key is copied under the shared
    /// key when read, and stays.
    async fn fingerprint_cached(
        &self,
        item: &engine::Item,
        (start, end): (f64, f64),
        mode: AnalysisMode,
        fingerprinter: &dyn Fingerprinter,
        config: &IntroSkipperConfig,
    ) -> Result<Vec<u32>, ProcessError> {
        let entry = &item.entry;
        let options = config.process_options();
        let selection = audio_stream::resolve(
            &item.audio_stream,
            self.ffmpeg.as_ref(),
            &entry.path,
            config,
            options,
        )
        .await;
        let cache_mode = fingerprint_cache_mode(mode);
        let cache = self.print_path(entry.episode_id, start, end, cache_mode);
        if let Some(points) = read_print(&cache, selection).await {
            return Ok(points);
        }
        let own = self.print_path(entry.episode_id, start, end, mode);
        if cache_mode != mode
            && let Some(points) = read_print(&own, selection).await
        {
            let _ = tokio::fs::write(&cache, encode_print(selection, &points)).await;
            return Ok(points);
        }
        let points = fingerprinter
            .fingerprint(&entry.path, start, end, selection.stream, options)
            .await?;
        let _ = tokio::fs::create_dir_all(self.cache_dir.resolve()).await;
        let _ = tokio::fs::write(&cache, encode_print(selection, &points)).await;
        Ok(points)
    }

    /// A silence or keyframe detection, through its cache file
    /// (`DetectionCacheService.TryRead`/`Write`, kept as files beside the
    /// prints): keyed by the item, the mode, the exact window and the
    /// detection's `ConfigHasher.DetectionCache` hash, so a setting the
    /// detection reads misses the cache.
    async fn detection_cached<T, F>(
        &self,
        (entry, mode, window): (&queue::QueuedEpisode, WireMode, (f64, f64)),
        (kind, hash): (&str, &str),
        detect: F,
    ) -> Result<Vec<T>, ProcessError>
    where
        T: Serialize + serde::de::DeserializeOwned,
        F: Future<Output = Result<Vec<T>, ProcessError>>,
    {
        let cache = self.cache_dir.join(format!(
            "{}.{}.{}-{}.{hash}.{kind}",
            entry.episode_id,
            cache_tag(mode),
            window.0,
            window.1
        ));
        if let Ok(bytes) = tokio::fs::read(&cache).await
            && let Ok(found) = serde_json::from_slice(&bytes)
        {
            return Ok(found);
        }
        let found = detect.await?;
        if let Ok(bytes) = serde_json::to_vec(&found) {
            let _ = tokio::fs::create_dir_all(self.cache_dir.resolve()).await;
            let _ = tokio::fs::write(&cache, bytes).await;
        }
        Ok(found)
    }

    /// `DetectSilenceAsync` over the window.
    async fn silences(
        &self,
        entry: &queue::QueuedEpisode,
        mode: WireMode,
        window: (f64, f64),
        config: &IntroSkipperConfig,
        options: ProcessOptions,
    ) -> Result<Vec<(f64, f64)>, ProcessError> {
        let hash = config_hash::detection_cache(config, config_hash::Detection::Silence);
        self.detection_cached(
            (entry, mode, window),
            (SILENCE_CACHE, &hash),
            self.ffmpeg.detect_silence(
                &entry.path,
                window.0,
                window.1,
                config.silence_detection_maximum_noise,
                options,
            ),
        )
        .await
    }

    /// `DetectBlackFramesAsync(episode, range, minimum, threshold, mode)` at
    /// `BlackFrameMinimumPercentage`.
    pub(super) async fn black_frames(
        &self,
        entry: &queue::QueuedEpisode,
        mode: WireMode,
        window: (f64, f64),
        config: &IntroSkipperConfig,
    ) -> Result<Vec<crate::ffmpeg::BlackFrame>, ProcessError> {
        self.black_frames_at(
            entry,
            mode,
            window,
            config.black_frame_minimum_percentage,
            config,
        )
        .await
    }

    /// `DetectBlackFramesAsync(episode, range, minimum, threshold, mode)`:
    /// the window's frames at least `minimum` percent black, times relative
    /// to its start. The cache keeps every frame the filter reported, as
    /// upstream, so the minimum applies on reading. A recap scan reports
    /// every frame (`amount=0`, PR 873) for `adaptive_recap_black_frames`
    /// to see the window's darkness; the other modes' frames at least half
    /// black.
    pub(super) async fn black_frames_at(
        &self,
        entry: &queue::QueuedEpisode,
        mode: WireMode,
        window: (f64, f64),
        minimum: i32,
        config: &IntroSkipperConfig,
    ) -> Result<Vec<crate::ffmpeg::BlackFrame>, ProcessError> {
        // Only the recap scan decodes on hardware: upstream never measured
        // the legacy analyzer's scans there.
        let options = config
            .process_options()
            .with_hardware_decoding(config.use_hardware_decoding && mode == WireMode::Recap);
        let hash = config_hash::detection_cache(config, config_hash::Detection::BlackFrame(mode));
        let amount = if mode == WireMode::Recap { 0 } else { 50 };
        let frames = self
            .detection_cached(
                (entry, mode, window),
                (BLACK_FRAME_CACHE, &hash),
                self.ffmpeg.detect_black_frames(
                    &entry.path,
                    window.0,
                    window.1,
                    amount,
                    config.black_frame_threshold,
                    options,
                ),
            )
            .await?;
        Ok(frames
            .into_iter()
            .filter(|f| f.percentage >= minimum)
            .collect())
    }

    /// `ScanKeyframesAsync`: every keyframe page from the credits window's
    /// start to the end of the file, times relative to that start. The cache
    /// keeps every page, keyed by the window's start and an end of 0, and the
    /// read clips them: a page past the window loses its visual, so where the
    /// window ends stays out of the key and no roll end or card run reaches
    /// past it.
    pub(super) async fn keyframe_pages(
        &self,
        entry: &queue::QueuedEpisode,
        config: &IntroSkipperConfig,
    ) -> Result<Vec<crate::ffmpeg::KeyframePage>, ProcessError> {
        let options = config
            .process_options()
            .with_hardware_decoding(config.use_hardware_decoding);
        let hash = config_hash::detection_cache(config, config_hash::Detection::KeyframePage);
        let start = entry.credits_fingerprint_start;
        let end = keyframe_analyzer::credits_window_end(entry);
        let pages = self
            .detection_cached(
                (entry, WireMode::Credits, (start, 0.0)),
                (KEYFRAME_PAGE_CACHE, &hash),
                self.ffmpeg.scan_keyframes(
                    &entry.path,
                    start,
                    config.black_frame_threshold,
                    options,
                ),
            )
            .await?;
        let duration = end - start;
        Ok(pages
            .into_iter()
            .map(|page| crate::ffmpeg::KeyframePage {
                visual: page.visual.filter(|_| page.time <= duration),
                ..page
            })
            .collect())
    }

    /// The cut start of a keyframe gap (`CutStartAsync`'s read): the time of
    /// the frame `window` (absolute) cuts on, or `None` to keep the page; a
    /// cut decode that fails keeps the page and is not cached. The rule is a
    /// function of the file between the two keyframes, so it is cached under
    /// them.
    pub(super) async fn cut_start_between(
        &self,
        entry: &queue::QueuedEpisode,
        window: (f64, f64),
        page_difference: f64,
        config: &IntroSkipperConfig,
    ) -> Option<f64> {
        let hash = config_hash::detection_cache(config, config_hash::Detection::Cut);
        let detect = async {
            let frames = self
                .ffmpeg
                .decode_cut_window(&entry.path, window, config.process_options())
                .await?;
            Ok(keyframe_scan::locate_cut(&frames, window, page_difference)
                .into_iter()
                .collect())
        };
        self.detection_cached(
            (entry, WireMode::Credits, window),
            (CUT_CACHE, &hash),
            detect,
        )
        .await
        .inspect_err(|err| {
            tracing::debug!(%err, item = entry.name, "intro skipper: cut window could not be decoded");
        })
        .ok()
        .and_then(|cut: Vec<f64>| cut.first().copied())
    }

    /// `DetectBlackIntervalsAsync`: `blackdetect`'s intervals in the window,
    /// each clipped to it, relative to the credits window's start. The cache
    /// holds them in absolute media time, as its key names the window
    /// absolutely (PR 1163): a moved credits window start reads them shifted
    /// correctly.
    pub(super) async fn black_intervals(
        &self,
        entry: &queue::QueuedEpisode,
        window: (f64, f64),
        (threshold, minimum): (i32, i32),
        config: &IntroSkipperConfig,
    ) -> Result<Vec<crate::ffmpeg::BlackInterval>, ProcessError> {
        let options = config
            .process_options()
            .with_hardware_decoding(config.use_hardware_decoding);
        let hash = config_hash::detection_cache(config, config_hash::Detection::BlackInterval);
        let offset = entry.credits_fingerprint_start;
        let found = self
            .detection_cached(
                (entry, WireMode::Credits, window),
                (BLACK_INTERVAL_CACHE, &hash),
                self.ffmpeg.detect_black_intervals(
                    &entry.path,
                    window,
                    (threshold, minimum),
                    options,
                ),
            )
            .await?;
        // `blackdetect` logs under its class name, so no instance name keeps a
        // file's tags from printing an interval. Clipping to the probed range
        // bounds what such a line can claim, but a forged interval inside the
        // range still stands. The clip runs at the read, in the cache's media
        // time, so it covers rows cached before it too.
        Ok(found
            .into_iter()
            .map(|i| crate::ffmpeg::BlackInterval {
                start: i.start.max(window.0),
                end: i.end.min(window.1),
            })
            .filter(|i| i.end > i.start)
            .map(|i| crate::ffmpeg::BlackInterval {
                start: i.start - offset,
                end: i.end - offset,
            })
            .collect())
    }

    /// `DetectKeyFramesAsync` over the window. `-to` trims after `showinfo`
    /// has logged the next keyframe or two past the window, so the keyframes
    /// are clipped to it when read, cached ones included (`0eebbd8` PR 1044):
    /// a snap never moves an end past its window.
    async fn keyframes(
        &self,
        entry: &queue::QueuedEpisode,
        mode: WireMode,
        window: (f64, f64),
        config: &IntroSkipperConfig,
        options: ProcessOptions,
    ) -> Result<Vec<f64>, ProcessError> {
        let hash = config_hash::detection_cache(config, config_hash::Detection::Keyframe);
        let keyframes = self
            .detection_cached(
                (entry, mode, window),
                (KEYFRAME_CACHE, &hash),
                self.ffmpeg
                    .detect_keyframes(&entry.path, window.0, window.1, options),
            )
            .await?;
        Ok(keyframes
            .into_iter()
            .filter(|time| *time >= window.0 && *time <= window.1)
            .collect())
    }
}

/// The cache-file extensions of the detections besides the prints (`.fp`).
const SILENCE_CACHE: &str = "silence";
const KEYFRAME_CACHE: &str = "keyframes";
const BLACK_FRAME_CACHE: &str = "blackframes";
const BLACK_INTERVAL_CACHE: &str = "blackintervals";
const KEYFRAME_PAGE_CACHE: &str = "pages";
const CUT_CACHE: &str = "cuts";
/// The keyframe visuals the scan kept before its pages: no read hits them.
const RETIRED_KEYFRAME_VISUAL_CACHE: &str = "visuals";

/// A plugin mode's cache-file tag: its print's for the fingerprinted modes,
/// so erasing a mode reaches every cache of it.
fn cache_tag(mode: WireMode) -> &'static str {
    match mode {
        WireMode::Introduction => mode_tag(AnalysisMode::Introduction),
        WireMode::Credits => mode_tag(AnalysisMode::Credits),
        WireMode::Recap => mode_tag(AnalysisMode::Recap),
        WireMode::Preview => "preview",
        WireMode::Commercial => "commercial",
        WireMode::Unrecognized(_) => "unrecognized",
    }
}

/// The plugin mode a current cache tag stands for.
fn tag_mode(tag: &str) -> Option<WireMode> {
    [
        WireMode::Introduction,
        WireMode::Credits,
        WireMode::Recap,
        WireMode::Preview,
        WireMode::Commercial,
    ]
    .into_iter()
    .find(|mode| cache_tag(*mode) == tag)
}

/// Whether a cache file (`{item}.{tag}.{start}-{end}[.{hash}].{kind}`) is
/// still read: its item is analysed, its tag current, and a detection's hash
/// the current settings'. `None` for a file that is not a cache file.
fn cache_file_current(
    name: &str,
    live: &HashSet<Uuid>,
    config: &IntroSkipperConfig,
) -> Option<bool> {
    let (rest, kind) = name.rsplit_once('.')?;
    let detection = match kind {
        "fp" => None,
        SILENCE_CACHE => Some(config_hash::Detection::Silence),
        KEYFRAME_CACHE => Some(config_hash::Detection::Keyframe),
        BLACK_INTERVAL_CACHE => Some(config_hash::Detection::BlackInterval),
        KEYFRAME_PAGE_CACHE => Some(config_hash::Detection::KeyframePage),
        CUT_CACHE => Some(config_hash::Detection::Cut),
        BLACK_FRAME_CACHE => Some(config_hash::Detection::BlackFrame(WireMode::Credits)),
        RETIRED_KEYFRAME_VISUAL_CACHE => return Some(false),
        _ => return None,
    };
    let mut parts = rest.splitn(3, '.');
    let item = Uuid::parse_str(parts.next()?).ok()?;
    let Some(mode) = parts.next().and_then(tag_mode) else {
        return Some(false);
    };
    if !live.contains(&item) {
        return Some(false);
    }
    let Some(detection) = detection else {
        return Some(true);
    };
    let (window, hash) = parts.next()?.rsplit_once('.')?;
    let detection = match detection {
        // The black frames the keyframe scan kept before its pages, keyed by
        // the credits start and an end of 0: no read hits them. The legacy
        // analyzer's range scans have an end of their own.
        config_hash::Detection::BlackFrame(WireMode::Credits)
            if mode == WireMode::Credits && window.ends_with("-0") =>
        {
            return Some(false);
        }
        config_hash::Detection::BlackFrame(_) => config_hash::Detection::BlackFrame(mode),
        other => other,
    };
    let hash = Some(hash);
    Some(hash == Some(&config_hash::detection_cache(config, detection)))
}

/// A short filename tag for an analysis mode (part of the fingerprint-cache
/// key).
fn mode_tag(mode: AnalysisMode) -> &'static str {
    match mode {
        // Each bump orphans prints made by an older command, which would
        // otherwise be compared with new ones: "credits2" left fpcalc's
        // default 120 s `-length` cap (a truncated tail window); "intro2",
        // "credits3" and "recap2" the mono downmix and rounded-up `-t` that
        // preceded upstream's `-ac 2` and exact `-to`.
        AnalysisMode::Introduction => "intro2",
        AnalysisMode::Credits => "credits3",
        AnalysisMode::Recap => "recap2",
    }
}

/// Encodes fingerprint points as little-endian bytes for the cache.
fn encode_points(points: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(points.len() * 4);
    for p in points {
        bytes.extend_from_slice(&p.to_le_bytes());
    }
    bytes
}

/// `QueuedEpisode.FingerprintCacheMode`: a recap fingerprints the opening
/// window an introduction does, so both read and write one print (PR 954).
fn fingerprint_cache_mode(mode: AnalysisMode) -> AnalysisMode {
    match mode {
        AnalysisMode::Recap => AnalysisMode::Introduction,
        other => other,
    }
}

/// The header of a cached print of a stream other than ffmpeg's own pick
/// (12.0's `stream-index=N` variant), before the stream's index and a line
/// feed. A print of ffmpeg's pick has none, as every print cached before
/// stream selection, all of which hold ffmpeg's pick.
const PRINT_STREAM_HEADER: &[u8] = b"stream-index=";

/// A print's cache file: its points, after [`PRINT_STREAM_HEADER`] when the
/// selection maps a stream other than ffmpeg's pick.
fn encode_print(selection: audio_stream::AudioStreamSelection, points: &[u32]) -> Vec<u8> {
    let mut bytes = selection.cached_stream().map_or_else(Vec::new, |stream| {
        [PRINT_STREAM_HEADER, format!("{stream}\n").as_bytes()].concat()
    });
    bytes.extend(encode_points(points));
    bytes
}

/// A print's cache file: the stream it names (`None` for ffmpeg's own pick)
/// and its points; `None` for a file that is neither, a header that does not
/// read included.
fn decode_print(bytes: &[u8]) -> Option<(Option<u32>, Vec<u32>)> {
    let Some(rest) = bytes.strip_prefix(PRINT_STREAM_HEADER) else {
        return Some((None, decode_points(bytes)?));
    };
    let line = rest.iter().position(|&b| b == b'\n')?;
    let stream = std::str::from_utf8(&rest[..line]).ok()?.parse().ok()?;
    Some((Some(stream), decode_points(&rest[line + 1..])?))
}

/// The cached print at `path` when it holds `selection`'s stream: a print of
/// another stream is not this item's audio (`IsStreamScopedDetectionCacheHashFor`,
/// PR 971), and the next print replaces it.
async fn read_print(
    path: &Path,
    selection: audio_stream::AudioStreamSelection,
) -> Option<Vec<u32>> {
    let (stream, points) = decode_print(&tokio::fs::read(path).await.ok()?)?;
    (stream == selection.cached_stream()).then_some(points)
}

/// Decodes cached little-endian bytes back into fingerprint points.
fn decode_points(bytes: &[u8]) -> Option<Vec<u32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    Some(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
    )
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact compares on deterministic window/tick math
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ferrofin_traits::persistence::ItemPersistenceService;
    use rstest::rstest;

    use super::*;
    use ferrofin_db::entities::base_items::BaseItemEntity;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::entities::CollectionTypeOptions;
    use ferrofin_model::media_segments::{MediaSegmentDto, MediaSegmentType};
    use ferrofin_traits::intro_skipper::IntroSkipperStore as _;
    use ferrofin_traits::intro_skipper::{
        AnalysisRecord, SeasonOverrides, SeasonState, StoredSegment,
    };
    use std::collections::HashMap;

    #[test]
    fn default_config_round_trips_json() {
        let bytes = IntroSkipperExtension.default_config();
        let cfg: IntroSkipperConfig = serde_json::from_slice(&bytes).expect("parse");
        assert!(cfg.scan_introduction);
        assert_eq!(cfg.analysis_percent, 25);
        assert_eq!(cfg.maximum_fingerprint_point_differences, 6);
    }

    #[test]
    fn partial_config_fills_defaults() {
        let cfg: IntroSkipperConfig =
            serde_json::from_str(r#"{"ScanCredits":false,"AnalysisPercent":40}"#).unwrap();
        assert!(!cfg.scan_credits);
        assert!(cfg.scan_introduction); // default kept
        assert_eq!(cfg.analysis_percent, 40);
    }

    #[test]
    fn points_cache_round_trips() {
        let points = vec![1u32, 2, 3, u32::MAX, 0];
        assert_eq!(decode_points(&encode_points(&points)), Some(points));
        assert_eq!(decode_points(&[1, 2, 3]), None); // not a multiple of 4
    }

    /// A cached print names its stream unless it is ffmpeg's pick, as every
    /// print before stream selection; a header that does not read is no print.
    #[rstest::rstest]
    #[case::ffmpegs_pick(&[1, 0, 0, 0], Some((None, vec![1])))]
    #[case::a_stream(b"stream-index=12\n\x02\0\0\0", Some((Some(12), vec![2])))]
    #[case::a_bad_index(b"stream-index=1x\n\x02\0\0\0", None)]
    #[case::no_line_feed(b"stream-index=12\x02\0\0\0", None)]
    #[case::a_header_alone(b"stream-index=12\n", None)]
    #[case::torn_points(&[1, 0, 0], None)]
    fn cached_prints_decode_with_their_stream(
        #[case] bytes: &[u8],
        #[case] expected: Option<(Option<u32>, Vec<u32>)>,
    ) {
        assert_eq!(decode_print(bytes), expected);
        if let Some((stream, points)) = expected {
            let selection = audio_stream::AudioStreamSelection {
                stream,
                ffmpeg_pick: stream.is_none(),
            };
            assert_eq!(encode_print(selection, &points), bytes);
        }
    }

    #[rstest]
    #[case(AnalysisMode::Introduction, "intro2")]
    #[case(AnalysisMode::Credits, "credits3")]
    #[case(AnalysisMode::Recap, "recap2")]
    fn mode_tag_is_the_cache_key_discriminator(#[case] mode: AnalysisMode, #[case] tag: &str) {
        assert_eq!(mode_tag(mode), tag);
    }

    // ---- extension surface -------------------------------------------------

    #[test]
    fn descriptor_uses_the_upstream_guid() {
        let d = IntroSkipperExtension::new().descriptor();
        assert_eq!(
            d.id.to_string(),
            "c83d86bb-a1e0-4c35-a113-e2101cf4ee6b",
            "clients and the vendored dashboard address the plugin by this id"
        );
        assert_eq!(IntroSkipperExtension.id(), d.id);
        assert_eq!(d.name, "Intro Skipper");
        assert!(!d.can_uninstall);
    }

    #[test]
    fn config_pages_ship_the_vendored_dashboard_app() {
        let pages = IntroSkipperExtension.config_pages();
        let names: Vec<&str> = pages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            ["Intro Skipper", "introskipper.js", "introskipper.css"]
        );
        // Only the shell page is a main-menu entry; the JS/CSS are loaded by name.
        assert!(pages[0].enable_in_main_menu);
        assert!(!pages[1].enable_in_main_menu);
        assert!(!pages[2].enable_in_main_menu);
        assert!(pages.iter().all(|p| !p.bytes.is_empty()));
    }

    // ---- the detection task over real managers ------------------------------

    /// A fingerprinter returning a canned fingerprint per path, counting calls so
    /// a test can prove the on-disk cache short-circuits the (expensive) decode.
    pub(super) struct FakeFingerprinter {
        pub(super) prints: HashMap<String, Vec<u32>>,
        pub(super) calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Fingerprinter for FakeFingerprinter {
        async fn fingerprint(
            &self,
            path: &str,
            _start: f64,
            _end: f64,
            _stream: Option<u32>,
            _options: ProcessOptions,
        ) -> Result<Vec<u32>, ProcessError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.prints.get(path).cloned().ok_or_else(|| {
                // A file named for a hang stands for a print past its limit;
                // the name, not the path, so a temporary directory's cannot match.
                let message = format!("no canned fingerprint for {path}");
                if std::path::Path::new(path)
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().contains("hang"))
                {
                    ProcessError::TimedOut(message)
                } else {
                    ProcessError::Failed(message)
                }
            })
        }
    }

    /// Two episodes sharing a 30 s "intro" (identical leading points) and
    /// diverging afterwards — the shape `compare_episodes` is built to find.
    fn shared_intro_prints() -> (Vec<u32>, Vec<u32>) {
        // ferrofin-chromaprint samples at ~0.1238 s/point, so 30 s ≈ 242 points.
        let shared: Vec<u32> = (0..400u32).map(|i| i.wrapping_mul(0x9E37_79B9)).collect();
        let mut a = shared.clone();
        let mut b = shared;
        a.extend((0..400u32).map(|i| i.wrapping_mul(0x1234_5678) | 1));
        b.extend((0..400u32).map(|i| i.wrapping_mul(0x8765_4321) | 2));
        (a, b)
    }

    /// The season every harness episode belongs to.
    pub(super) const SEASON: Uuid = Uuid::from_u128(0x5ea5_0001);
    /// The series every harness episode belongs to.
    pub(super) const SERIES: Uuid = Uuid::from_u128(0x5e_0001);

    pub(super) struct Harness {
        pub(super) task: DetectSegmentsTask,
        pub(super) segments: Arc<dyn MediaSegmentManager>,
        pub(super) actions: Arc<ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore>,
        pub(super) calls: Arc<AtomicUsize>,
        pub(super) persistence: Arc<ferrofin_core::FerrofinItemPersistenceService>,
        pub(super) cache: tempfile::TempDir,
    }

    /// The series and season the harness episodes are children of.
    async fn seed_season(persistence: &ferrofin_core::FerrofinItemPersistenceService) {
        let stored = |kind| {
            ferrofin_core::item_type_lookup::stored_type_name(kind)
                .expect("stored type name")
                .to_owned()
        };
        let series = BaseItemEntity {
            id: guid_to_db(SERIES),
            type_: stored(BaseItemKind::Series),
            name: Some("Show".to_owned()),
            is_folder: true,
            ..BaseItemEntity::default()
        };
        let season = BaseItemEntity {
            id: guid_to_db(SEASON),
            type_: stored(BaseItemKind::Season),
            name: Some("Season 1".to_owned()),
            index_number: Some(1),
            series_id: Some(guid_to_db(SERIES)),
            is_folder: true,
            ..BaseItemEntity::default()
        };
        persistence
            .save_items(&[series, season])
            .await
            .expect("seed season");
    }

    /// Ancestor rows, as the scanner links an episode to its series and
    /// season, so `ancestor_ids` queries find the episodes.
    async fn seed_ancestors(
        persistence: &ferrofin_core::FerrofinItemPersistenceService,
        episodes: &[(Uuid, &str, f64)],
    ) {
        for &(ep_id, _, _) in episodes {
            persistence
                .set_ancestors(ep_id, &[SERIES, SEASON])
                .await
                .expect("seed ancestors");
        }
    }

    /// Builds the task over an in-memory database seeded with `episodes`
    /// (`(id, path, duration_secs)`), all in one season, numbered from 1.
    pub(super) async fn harness(
        episodes: &[(Uuid, &str, f64)],
        plugin_enabled: bool,
        config: &str,
        with_fingerprinter: bool,
    ) -> Harness {
        let numbers: Vec<i64> = (1..).take(episodes.len()).collect();
        numbered_harness(
            episodes,
            &numbers,
            plugin_enabled,
            config,
            with_fingerprinter,
        )
        .await
    }

    /// [`harness`] with each episode's number given.
    #[allow(clippy::too_many_lines)] // one fixture, field by field
    pub(super) async fn numbered_harness(
        episodes: &[(Uuid, &str, f64)],
        numbers: &[i64],
        plugin_enabled: bool,
        config: &str,
        with_fingerprinter: bool,
    ) -> Harness {
        // Real (empty) files: the queue's verification skips a missing one,
        // as upstream's `File.Exists` does. `/media/...` maps under `media`.
        let cache = tempfile::tempdir().expect("cache dir");
        let media = cache.path().join("media");
        let real = |path: &str| -> String {
            let file = media.join(path.trim_start_matches("/media/"));
            std::fs::create_dir_all(file.parent().expect("parent")).expect("media dir");
            std::fs::write(&file, b"").expect("media file");
            file.to_string_lossy().into_owned()
        };
        let db = ferrofin_db::test_support::test_db().await;

        let persistence = Arc::new(ferrofin_core::FerrofinItemPersistenceService::new(
            db.clone(),
        ));
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let items = Arc::new(ferrofin_core::FerrofinItemRepository::new(
            db.clone(),
            lookup,
        ));
        let library: Arc<dyn LibraryManager> =
            Arc::new(ferrofin_core::FerrofinLibraryManager::new(
                items,
                Arc::new(ferrofin_core::FerrofinItemCountService::new(db.clone())),
                persistence.clone(),
                Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
            ));

        let type_name = ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Episode)
            .expect("stored type name");
        let rows: Vec<BaseItemEntity> = episodes
            .iter()
            .zip(numbers.iter().copied())
            .map(|((id, path, secs), index)| BaseItemEntity {
                id: guid_to_db(*id),
                type_: type_name.to_owned(),
                path: Some(real(path)),
                // As a scan stores a video (the Media Segment Scan reads it).
                media_type: Some("Video".to_owned()),
                // Episodes of SEASON, in order.
                parent_id: Some(guid_to_db(SEASON)),
                index_number: Some(index),
                #[allow(clippy::cast_possible_truncation)]
                run_time_ticks: Some((secs * 10_000_000.0) as i64),
                season_id: Some(guid_to_db(SEASON)),
                series_id: Some(guid_to_db(SERIES)),
                series_name: Some("Show".to_owned()),
                parent_index_number: Some(1),
                ..BaseItemEntity::default()
            })
            .collect();
        seed_season(&persistence).await;
        persistence.save_items(&rows).await.expect("seed episodes");
        seed_ancestors(&persistence, episodes).await;

        let segments: Arc<dyn MediaSegmentManager> = Arc::new(
            ferrofin_core::FerrofinMediaSegmentManager::new(db.clone(), Arc::clone(&library)),
        );

        let (a, b) = shared_intro_prints();
        let calls = Arc::new(AtomicUsize::new(0));
        let prints = episodes
            .iter()
            .enumerate()
            .map(|(i, (_, path, _))| (real(path), if i % 2 == 0 { a.clone() } else { b.clone() }))
            .collect();
        let fingerprinter: Option<Arc<dyn Fingerprinter>> = with_fingerprinter.then(|| {
            Arc::new(FakeFingerprinter {
                prints,
                calls: Arc::clone(&calls),
            }) as Arc<dyn Fingerprinter>
        });

        let actions =
            Arc::new(ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore::default());
        let runtime = Arc::new(Runtime::default());
        Harness {
            task: DetectSegmentsTask {
                library,
                media_segments: Arc::clone(&segments),
                plugins: Arc::new(FakePlugins {
                    enabled: plugin_enabled,
                    config: config.as_bytes().to_vec(),
                }),
                fingerprinter,
                ffmpeg: Arc::new(crate::ffmpeg::FakeFfmpeg {
                    chromaprint: with_fingerprinter,
                    ..crate::ffmpeg::FakeFfmpeg::default()
                }),
                cache_dir: cache.path().join("introskipper").into(),
                runtime: Arc::clone(&runtime),
                virtual_folders: Arc::new(MediaLibrary {
                    media: media.to_string_lossy().into_owned(),
                    stops: None,
                }),
                chapters: Arc::new(crate::tests::NoChapters),
                localization: Arc::new(ferrofin_core::LocalizationManager::default()),
                server_config: Arc::new(crate::tests::SpecialsWithinSeasons(true)),
                paths: None,
                actions: Arc::clone(&actions)
                    as Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperStore>,
            },
            segments,
            actions,
            persistence,
            calls,
            cache,
        }
    }

    /// One library holding everything under `media`, whose read stops the run
    /// in `stops`.
    struct MediaLibrary {
        media: String,
        stops: Option<TaskProgress>,
    }

    #[async_trait]
    impl VirtualFolderManager for MediaLibrary {
        async fn get_virtual_folders(
            &self,
        ) -> Result<Vec<ferrofin_model::entities_media::VirtualFolderInfo>, ServiceError> {
            if let Some(run) = &self.stops {
                run.cancel_token().cancel();
            }
            Ok(vec![ferrofin_model::entities_media::VirtualFolderInfo {
                name: Some("TV".to_owned()),
                locations: vec![self.media.clone()],
                ..Default::default()
            }])
        }
        async fn add_virtual_folder(
            &self,
            _name: &str,
            _collection_type: Option<CollectionTypeOptions>,
            _options: &LibraryOptions,
        ) -> Result<Option<uuid::Uuid>, ServiceError> {
            unreachable!("read-only")
        }
        async fn remove_virtual_folder(&self, _name: &str) -> Result<(), ServiceError> {
            unreachable!("read-only")
        }
        async fn rename_virtual_folder(
            &self,
            _name: &str,
            _new_name: &str,
        ) -> Result<(), ServiceError> {
            unreachable!("read-only")
        }
        async fn add_media_path(
            &self,
            _folder: &str,
            _path: &MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unreachable!("read-only")
        }
        async fn update_media_path(
            &self,
            _folder: &str,
            _path: &MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unreachable!("read-only")
        }
        async fn remove_media_path(&self, _folder: &str, _path: &str) -> Result<(), ServiceError> {
            unreachable!("read-only")
        }
        async fn update_library_options(
            &self,
            _folder: &str,
            _options: &LibraryOptions,
        ) -> Result<(), ServiceError> {
            unreachable!("read-only")
        }
    }

    /// A plugin manager reporting one plugin with a fixed enabled flag + config.
    struct FakePlugins {
        enabled: bool,
        config: Vec<u8>,
    }

    #[async_trait]
    impl PluginManager for FakePlugins {
        async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
            Ok(Some(PluginDescriptor {
                id,
                enabled: self.enabled,
                ..PluginDescriptor::default()
            }))
        }
        async fn enable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn disable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn remove_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_plugin_configuration(&self, _id: Uuid) -> Result<Vec<u8>, ServiceError> {
            Ok(self.config.clone())
        }
        async fn set_plugin_configuration(
            &self,
            _id: Uuid,
            _config: Vec<u8>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn plugin_image(
            &self,
            _id: Uuid,
        ) -> Result<Option<ferrofin_traits::plugins::PluginImage>, ServiceError> {
            Ok(None)
        }
        async fn get_repositories(
            &self,
        ) -> Result<Vec<ferrofin_model::updates::RepositoryInfo>, ServiceError> {
            Ok(Vec::new())
        }
        async fn set_repositories(
            &self,
            _repositories: Vec<ferrofin_model::updates::RepositoryInfo>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn list_packages(
            &self,
        ) -> Result<Vec<ferrofin_model::updates::PackageInfo>, ServiceError> {
            Ok(Vec::new())
        }
    }

    pub(super) const EP_A: Uuid = Uuid::from_u128(0xA1);
    pub(super) const EP_B: Uuid = Uuid::from_u128(0xA2);
    pub(super) const TWO_EPISODES: [(Uuid, &str, f64); 2] = [
        (EP_A, "/media/s01e01.mkv", 1800.0),
        (EP_B, "/media/s01e02.mkv", 1800.0),
    ];

    pub(super) async fn intros_of(
        segments: &Arc<dyn MediaSegmentManager>,
        id: Uuid,
    ) -> Vec<MediaSegmentDto> {
        segments
            .get_segments(id, Some(&[MediaSegmentType::Intro]), false)
            .await
            .expect("segments")
    }

    /// 12.0's `SegmentChange` worker (`StartupRecovery_AppliesPendingWorkIgnoringBackoff`,
    /// `DisabledProjection_IsSkippedThenAppliedOnEnable`): a start publishes
    /// every journaled item, whatever its backoff; a poll only the due ones;
    /// nothing is published, nor a failure recorded, while
    /// `UpdateMediaSegments` is off or the plugin is disabled.
    #[rstest::rstest]
    #[case::publishing_on(true, "{}", true)]
    #[case::publishing_off(true, r#"{"UpdateMediaSegments":false}"#, false)]
    #[case::plugin_disabled(false, "{}", false)]
    #[tokio::test]
    async fn the_projection_worker_publishes_journaled_work(
        #[case] plugin_enabled: bool,
        #[case] config: &str,
        #[case] publishes: bool,
    ) {
        let h = harness(&TWO_EPISODES, plugin_enabled, config, false).await;
        h.actions
            .update_timestamp(ferrofin_traits::intro_skipper::StoredSegment {
                item_id: EP_A,
                mode: WireMode::Introduction,
                start: 0.0,
                end: 30.0,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("store");
        let work = h.actions.projection_work(EP_A).await.unwrap().unwrap();
        h.actions
            .record_projection_failure(EP_A, work.version, i64::MAX, "down")
            .await
            .unwrap();
        h.task.publish_journaled(Some(intro_store::now_ms())).await;
        assert!(intros_of(&h.segments, EP_A).await.is_empty(), "not due");
        h.task.publish_journaled(None).await;
        assert_eq!(
            intros_of(&h.segments, EP_A).await.len(),
            usize::from(publishes)
        );
        let left = h.actions.projection_work(EP_A).await.unwrap();
        if publishes {
            assert_eq!(left, None);
        } else {
            assert_eq!(left.map(|w| w.attempts), Some(1), "no failure recorded");
        }
    }

    #[tokio::test]
    async fn detects_a_shared_intro_and_writes_segments() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let progress = TaskProgress::default();
        h.task.execute(&progress).await.expect("execute");

        assert_eq!(progress.current(), 100.0);
        for id in [EP_A, EP_B] {
            let found = intros_of(&h.segments, id).await;
            assert_eq!(found.len(), 1, "episode {id} should get one Intro segment");
            assert!(
                found[0].end_ticks > found[0].start_ticks,
                "segment must be non-empty"
            );
        }
    }

    /// B19 (intro-skipper `e1c9d80`): with `IncludeIntroStartOffsetWhenSnapping`,
    /// an intro found at the episode start plays its first `IntroStartOffset`
    /// seconds before the skip; without it the skip starts at 0.
    #[rstest::rstest]
    #[case::opted_in(true, 50_000_000)]
    #[case::default(false, 0)]
    #[tokio::test]
    async fn the_intro_start_offset_applies_to_a_snapped_start_when_opted_in(
        #[case] include: bool,
        #[case] start_ticks: i64,
    ) {
        let config =
            format!(r#"{{"IntroStartOffset":5,"IncludeIntroStartOffsetWhenSnapping":{include}}}"#);
        let h = harness(&TWO_EPISODES, true, &config, true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("execute");
        for id in [EP_A, EP_B] {
            let found = intros_of(&h.segments, id).await;
            assert_eq!(found.len(), 1, "episode {id}");
            assert_eq!(found[0].start_ticks, start_ticks, "episode {id}");
        }
    }

    /// A pass that clears a stored segment analysed under other settings and
    /// finds nothing to replace it takes the published one away too, as
    /// 12.0's store mirrors the delete; it used to stay, a skip button for a
    /// segment the plugin no longer has.
    #[tokio::test]
    async fn a_pass_that_clears_a_stale_segment_republishes() {
        // No fingerprinter and no chapters: the pass finds no intro.
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        h.actions
            .update_timestamp(ferrofin_traits::intro_skipper::StoredSegment {
                item_id: EP_A,
                mode: WireMode::Introduction,
                start: 0.0,
                end: 30.0,
                is_user_provided: false,
                source: ferrofin_model::intro_skipper::SegmentSource::Unknown,
                config_hash: "OLD".to_owned(),
            })
            .await
            .expect("store");
        intro_store::refresh(h.actions.as_ref(), h.segments.as_ref(), EP_A)
            .await
            .expect("publish");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("execute");
        let stored = h.actions.segments(EP_A).await.expect("read");
        assert!(stored.is_empty(), "{stored:?}");
        let published = intros_of(&h.segments, EP_A).await;
        assert!(published.is_empty(), "{published:?}");
    }

    #[tokio::test]
    async fn a_season_whose_intro_action_is_none_is_not_analysed() {
        use ferrofin_model::intro_skipper::{AnalysisMode, AnalyzerAction};
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.actions
            .set_analyzer_actions(
                SEASON,
                &[(AnalysisMode::Introduction, AnalyzerAction::None)],
            )
            .await
            .expect("store");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("execute");
        for id in [EP_A, EP_B] {
            assert!(intros_of(&h.segments, id).await.is_empty(), "episode {id}");
        }
        // Any other action analyses as before. A season with no episodes left
        // keeps its actions through a detection pass; the clean task drops
        // them (`CleanSeasonStateAsync` runs only there).
        h.actions
            .set_analyzer_actions(
                SEASON,
                &[(AnalysisMode::Introduction, AnalyzerAction::Chromaprint)],
            )
            .await
            .expect("store");
        let gone = Uuid::from_u128(0x5ea5_0002);
        h.actions
            .set_analyzer_actions(gone, &[(AnalysisMode::Credits, AnalyzerAction::None)])
            .await
            .expect("store");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("execute");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        let kept = h.actions.analyzer_actions(gone).await.expect("read");
        assert!(!kept.is_empty(), "a detection pass keeps it");
        CleanCacheTask {
            detect: Arc::new(h.task.clone()),
        }
        .execute(&TaskProgress::default())
        .await
        .expect("clean");
        let dropped = h.actions.analyzer_actions(gone).await.expect("read");
        assert!(dropped.is_empty(), "the clean task drops it");
        assert_eq!(
            h.actions.analyzer_actions(SEASON).await.expect("read")[&AnalysisMode::Introduction],
            AnalyzerAction::Chromaprint,
            "a live season keeps its state"
        );
    }

    /// 12.0's `ReplaceAutoSegmentsAsync`: analysis never replaces a user's
    /// segment (it refuses a find overlapping one), so a corrected intro
    /// survives the next detection run (it used to be clobbered: both wrote
    /// the same provider's `MediaSegments` row).
    #[tokio::test]
    async fn a_user_provided_intro_survives_detection() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_A,
                mode: WireMode::Introduction,
                start: 1.0,
                end: 2.5,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("store");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("execute");
        let a = intros_of(&h.segments, EP_A).await;
        assert_eq!(a.len(), 1);
        assert_eq!((a[0].start_ticks, a[0].end_ticks), (10_000_000, 25_000_000));
        // The other episode got the detected intro, under Jellyfin's provider id.
        assert_eq!(intros_of(&h.segments, EP_B).await.len(), 1);
    }

    /// With `UpdateMediaSegments` off, detection only stores; the Media
    /// Segment Scan then publishes the stored segments, as upstream's
    /// `SegmentProvider` does when that task runs it.
    #[tokio::test]
    async fn the_segment_scan_publishes_when_detection_does_not() {
        let h = harness(
            &TWO_EPISODES,
            true,
            r#"{"UpdateMediaSegments":false}"#,
            true,
        )
        .await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("detect");
        let tier = h.actions.segments(EP_A).await.expect("tier");
        assert!(
            tier.iter().any(|s| s.mode == WireMode::Introduction),
            "stored"
        );
        assert!(
            intros_of(&h.segments, EP_A).await.is_empty(),
            "not published yet"
        );
        register_provider(&h);
        scan_task(&h)
            .execute(&TaskProgress::default())
            .await
            .expect("scan");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        assert_eq!(intros_of(&h.segments, EP_B).await.len(), 1);
    }

    /// The Media Segment Scan the extension registers (D5), over `h`.
    fn scan_task(h: &Harness) -> MediaSegmentScanTask {
        MediaSegmentScanTask {
            detect: Arc::new(h.task.clone()),
            providers: Arc::new(
                ferrofin_core::scheduled_tasks::library::MediaSegmentExtractionTask::new(
                    Arc::clone(&h.task.library),
                    Arc::clone(&h.segments),
                ),
            ),
        }
    }

    /// The Media Segment Scan keeps upstream's identity and runs detection
    /// before the providers (D5): a scan alone detects and publishes.
    #[tokio::test]
    async fn media_segment_scan_task_drives_the_same_detection() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        register_provider(&h);
        let scan = scan_task(&h);
        assert_eq!(scan.key(), "TaskExtractMediaSegments");
        // The core task's localization keys, shown by the registry.
        assert!(scan.is_localized());
        let registry = ferrofin_core::scheduled_tasks::FerrofinTaskManager::new();
        registry.register(Arc::new(scan_task(&h)));
        let shown = registry
            .get("TaskExtractMediaSegments")
            .expect("registered");
        assert_eq!(shown.name.as_deref(), Some("Media Segment Scan"));
        assert_eq!(shown.category.as_deref(), Some("Library"));
        assert_eq!(
            shown.description.as_deref(),
            Some("Extracts or obtains media segments from MediaSegment enabled plugins.")
        );
        let triggers = scan.default_triggers();
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0].interval_ticks, Some(12 * 3600 * 10_000_000));

        scan.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
    }

    /// Registers the plugin's `SegmentProvider` with the harness's manager.
    fn register_provider(h: &Harness) {
        h.segments
            .register_segment_provider(Arc::new(SegmentProvider {
                detect: h.task.clone(),
            }));
    }

    /// The cache files a detection run left behind for `id`.
    pub(super) fn cache_files(h: &Harness, id: Uuid) -> Vec<String> {
        std::fs::read_dir(h.task.cache_dir.resolve()).map_or_default(|entries| {
            entries
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|name| name.starts_with(&id.to_string()))
                .collect()
        })
    }

    /// `DeleteForItem` / `DeleteByMode`: by item, by mode, or everything —
    /// every detection's cache (print, silence, keyframes).
    #[tokio::test]
    async fn erase_cache_deletes_by_item_and_mode() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("detect");
        let before_a = cache_files(&h, EP_A);
        assert!(
            before_a.iter().any(|f| f.contains(".intro2.")),
            "{before_a:?}"
        );
        assert_eq!(
            h.task
                .erase_cache(Some(&[EP_A]), Some(WireMode::Introduction))
                .await
                .expect("erase"),
            3
        );
        let after_a = cache_files(&h, EP_A);
        assert!(!after_a.iter().any(|f| f.contains(".intro2.")));
        assert_eq!(after_a.len(), before_a.len() - 3, "the credits caches stay");
        assert_eq!(
            h.task
                .erase_cache(None, Some(WireMode::Recap))
                .await
                .expect("recap"),
            0,
            "a recap reads the introduction's print (PR 954): it caches none of its own"
        );
        h.task.erase_cache(None, None).await.expect("all");
        assert!(cache_files(&h, EP_A).is_empty() && cache_files(&h, EP_B).is_empty());
    }

    /// Waits for the analysis queue to run everything pending.
    pub(super) async fn wait_idle(task: &DetectSegmentsTask) {
        for _ in 0..500 {
            if task.runtime.scheduler.status() == scheduler::Status::default() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the analysis queue is still busy");
    }

    /// With the plugin disabled a rescan is refused and erases nothing.
    #[tokio::test]
    async fn a_rescan_is_refused_while_disabled() {
        let h = harness(&TWO_EPISODES, false, "{}", true).await;
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_A,
                mode: WireMode::Recap,
                start: 0.0,
                end: 5.0,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("store");
        let err = h.task.rescan(SEASON).await.expect_err("disabled");
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
        assert!(!h.task.is_running());
        assert_eq!(h.actions.segments(EP_A).await.expect("read").len(), 1);
    }

    /// `ScanSeason`: the season's automatic segments and cache are erased and
    /// it is analysed again in the background, as a pass of the analysis
    /// queue, which reports it queued until it has run. A user's segment
    /// stays (12.0, PR 1091).
    #[tokio::test]
    async fn a_rescan_erases_then_reanalyses_the_season() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("detect");
        let calls = h.calls.load(Ordering::SeqCst);
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_A,
                mode: WireMode::Recap,
                start: 0.0,
                end: 5.0,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("store");
        h.task.rescan(SEASON).await.expect("queued");
        assert!(h.task.scan_status(SEASON).is_queued);
        wait_idle(&h.task).await;
        assert_eq!(
            h.task.scan_status(SEASON),
            intro_store::ScanStatus::default(),
            "the rescan ran and did not fail"
        );
        assert!(
            h.calls.load(Ordering::SeqCst) > calls,
            "the erased cache was re-fingerprinted"
        );
        let modes: Vec<_> = h
            .actions
            .segments(EP_A)
            .await
            .expect("tier")
            .iter()
            .map(|s| s.mode)
            .collect();
        assert!(
            modes.contains(&WireMode::Introduction) && modes.contains(&WireMode::Recap),
            "{modes:?}"
        );
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
    }

    /// The rescan logs in an `intro_skipper_rescan` root span naming the
    /// season, not in the request's (LOGGING.md, rule 4).
    #[tokio::test]
    async fn a_rescan_logs_in_a_root_span_naming_the_season() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let logs = crate::tests::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        tracing::Instrument::instrument(h.task.rescan(SEASON), tracing::info_span!("request"))
            .await
            .expect("queued");
        wait_idle(&h.task).await;
        let text = logs.text();
        let line = text
            .lines()
            .find(|line| line.contains("rescanning a season"))
            .unwrap_or_else(|| panic!("no rescan line:\n{text}"));
        let span = format!(" intro_skipper_rescan{{item_id={SEASON} trigger=\"api\"}}: ");
        assert!(line.contains(&span), "{line}");
        assert!(!line.contains("request"), "not the request's child: {line}");
    }

    /// `QueueManager.GetMediaItems`: a disabled library is skipped, an
    /// in-season special joins the season it aired in, an excluded series is
    /// flagged, a movie is queued under its own id, anime is read off the
    /// series, and an episode without a path is counted, not queued.
    #[tokio::test]
    async fn the_queue_follows_queue_manager() {
        let h = harness(&[], true, "{}", true).await;
        let ty = |kind| ferrofin_core::item_type_lookup::stored_type_name(kind).expect("type");
        let id = |n: u128| Uuid::from_u128(n);
        let (series, season, specials, other) = (id(0x51), id(0x52), id(0x53), id(0x54));
        let episode =
            |n: u128, path: &str, season_id: Uuid, series_id: Uuid, number: i64| BaseItemEntity {
                id: guid_to_db(id(n)),
                type_: ty(BaseItemKind::Episode).to_owned(),
                path: Some(path.to_owned()),
                run_time_ticks: Some(1_800 * 10_000_000),
                season_id: Some(guid_to_db(season_id)),
                series_id: Some(guid_to_db(series_id)),
                series_name: Some(if series_id == other { "Other" } else { "Show" }.to_owned()),
                parent_index_number: Some(number),
                ..BaseItemEntity::default()
            };
        let mut special = episode(0x63, "/media/show/s00e01.mkv", specials, series, 0);
        special.data = Some(r#"{"AirsBeforeSeasonNumber":1}"#.to_owned());
        let rows = vec![
            BaseItemEntity {
                id: guid_to_db(series),
                type_: ty(BaseItemKind::Series).to_owned(),
                genres: Some("Anime".to_owned()),
                ..BaseItemEntity::default()
            },
            episode(0x61, "/media/show/s01e01.mkv", season, series, 1),
            episode(0x62, "/media/show/s01e02.mkv", season, series, 1),
            special,
            episode(0x64, "/media/other/s01e01.mkv", id(0x55), other, 1),
            episode(0x65, "/disabled/show/s01e01.mkv", id(0x56), series, 1),
            episode(0x67, "", season, series, 1),
            BaseItemEntity {
                id: guid_to_db(id(0x66)),
                type_: ty(BaseItemKind::Movie).to_owned(),
                path: Some("/media/movies/film.mkv".to_owned()),
                name: Some("Film".to_owned()),
                run_time_ticks: Some(6_000 * 10_000_000),
                ..BaseItemEntity::default()
            },
        ];
        h.persistence.save_items(&rows).await.expect("seed");
        let folders = vec![
            ferrofin_model::entities_media::VirtualFolderInfo {
                locations: vec!["/media".to_owned()],
                ..Default::default()
            },
            ferrofin_model::entities_media::VirtualFolderInfo {
                locations: vec!["/disabled".to_owned()],
                library_options: Some(LibraryOptions {
                    disabled_media_segment_providers: vec!["Intro Skipper".to_owned()],
                    ..LibraryOptions::default()
                }),
                ..Default::default()
            },
        ];
        let config: IntroSkipperConfig =
            serde_json::from_str(r#"{"SeriesExclusions":["Other"]}"#).expect("config");
        let (queue, missing) = queue::build(h.task.library.as_ref(), &folders, &config, true, None)
            .await
            .expect("queue");
        assert_eq!(missing, 1, "the episode without a path");
        let find = |key: Uuid| queue.iter().find(|(k, _)| *k == key).map(|(_, v)| v);
        let shows = find(season).expect("season 1");
        let ids: Vec<Uuid> = shows.iter().map(|e| e.episode_id).collect();
        assert_eq!(ids.len(), 3, "the special joined season 1: {ids:?}");
        assert!(ids.contains(&id(0x63)));
        assert!(
            shows
                .iter()
                .all(|e| e.category == queue::Category::AnimeEpisode)
        );
        assert!(find(specials).is_none());
        assert!(find(id(0x55)).expect("excluded, flagged")[0].is_excluded);
        assert!(find(id(0x56)).is_none(), "the library disables the plugin");
        let movie = &find(id(0x66)).expect("movie")[0];
        assert_eq!(movie.category, queue::Category::Movie);
        assert_eq!(movie.credits_fingerprint_start, 6_000.0 - 900.0);
        // Excluded items stay out unless asked for.
        let strict = queue::build(h.task.library.as_ref(), &folders, &config, false, None)
            .await
            .expect("queue")
            .0;
        assert!(strict.iter().all(|(k, _)| *k != id(0x55)));
    }

    /// A library over an empty database whose list reads go through
    /// [`OnePageAtATime`](crate::library_pages::tests::OnePageAtATime) (more
    /// than a page at once fails; the rows read are logged), with that fake.
    async fn paged_library() -> (
        ferrofin_core::FerrofinItemPersistenceService,
        ferrofin_core::FerrofinLibraryManager,
        Arc<crate::library_pages::tests::OnePageAtATime>,
    ) {
        let db = ferrofin_db::test_support::test_db().await;
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let items = Arc::new(crate::library_pages::tests::OnePageAtATime::new(Arc::new(
            ferrofin_core::FerrofinItemRepository::new(db.clone(), lookup),
        )));
        let library = ferrofin_core::FerrofinLibraryManager::new(
            Arc::clone(&items) as Arc<dyn ferrofin_traits::persistence::ItemRepository>,
            Arc::new(ferrofin_core::FerrofinItemCountService::new(db.clone())),
            Arc::new(ferrofin_core::FerrofinItemPersistenceService::new(
                db.clone(),
            )),
            Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
        );
        (
            ferrofin_core::FerrofinItemPersistenceService::new(db),
            library,
            items,
        )
    }

    /// gl-1013: the queue reads the library a page at a time and keeps the
    /// order of the whole-list walk: each item under the first enabled
    /// library one of whose locations holds its file (a disabled library
    /// nested in an enabled one included), libraries in order, and the
    /// query's order within each.
    #[tokio::test]
    async fn the_queue_reads_the_library_a_page_at_a_time() {
        let (persistence, library, _) = paged_library().await;
        // More episodes than a page, one per series. The series take the
        // three roots in turn, so the query's order interleaves the libraries.
        let roots = ["/lib/kids", "/lib/main", "/lib/old"];
        let count = crate::library_pages::PAGE + 37;
        let season = |n: usize| Uuid::from_u128(0x2000 + u128::try_from(n).expect("n"));
        let episode_type =
            ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Episode).expect("type");
        let mut rows: Vec<BaseItemEntity> = Vec::from_fn(count, |n| {
            let n128 = u128::try_from(n).expect("n");
            BaseItemEntity {
                id: guid_to_db(Uuid::from_u128(0x1000 + n128)),
                type_: episode_type.to_owned(),
                path: Some(format!("{}/show {n:03}/s01e01.mkv", roots[n % 3])),
                run_time_ticks: Some(1_800 * 10_000_000),
                season_id: Some(guid_to_db(season(n))),
                series_id: Some(guid_to_db(Uuid::from_u128(0x3000 + n128))),
                series_name: Some(format!("Show {n:03}")),
                parent_index_number: Some(1),
                index_number: Some(1),
                ..BaseItemEntity::default()
            }
        });
        // A file under no library's location is never queued.
        rows.push(BaseItemEntity {
            id: guid_to_db(Uuid::from_u128(0x1fff)),
            type_: episode_type.to_owned(),
            path: Some("/elsewhere/show 000/s01e01.mkv".to_owned()),
            season_id: Some(guid_to_db(Uuid::from_u128(0x2fff))),
            series_name: Some("Show 000".to_owned()),
            parent_index_number: Some(1),
            index_number: Some(1),
            ..BaseItemEntity::default()
        });
        persistence.save_items(&rows).await.expect("seed");
        let folder =
            |location: &str, enabled: bool| ferrofin_model::entities_media::VirtualFolderInfo {
                locations: vec![location.to_owned()],
                library_options: (!enabled).then(|| LibraryOptions {
                    disabled_media_segment_providers: vec!["Intro Skipper".to_owned()],
                    ..LibraryOptions::default()
                }),
                ..Default::default()
            };
        // `/lib/old` disables the plugin but lies inside the enabled `/lib`,
        // so its files are queued under `/lib`, after the kids' library.
        let folders = vec![
            folder("/lib/kids", true),
            folder("/lib/old", false),
            folder("/lib", true),
        ];

        let queue = queue::build(
            &library,
            &folders,
            &IntroSkipperConfig::default(),
            true,
            None,
        )
        .await
        .expect("queue")
        .0;

        let kids = (0..count).filter(|n| n % 3 == 0);
        let rest = (0..count).filter(|n| n % 3 != 0);
        let expected: Vec<Uuid> = kids.chain(rest).map(season).collect();
        let seasons: Vec<Uuid> = queue.iter().map(|(season, _)| *season).collect();
        assert_eq!(seasons, expected);
        // One entry per file: the kids' files, which `/lib` holds too, are
        // queued once.
        assert!(queue.iter().all(|(_, entries)| entries.len() == 1));
    }

    /// gl-1272: a queue for some seasons or items (an automatic run's, a
    /// rescan's) reads only their series' items and the movies asked for,
    /// and keeps those seasons as the whole queue has them, the special that
    /// aired in one included; an item keeps the season it is analysed in.
    #[tokio::test]
    async fn a_queue_for_some_seasons_reads_only_their_series() {
        let (persistence, library, items) = paged_library().await;
        let id = |n: u128| Uuid::from_u128(n);
        let row = |n: u128, kind, series: Option<Uuid>| BaseItemEntity {
            id: guid_to_db(id(n)),
            type_: (ferrofin_core::item_type_lookup::stored_type_name(kind).expect("type"))
                .to_owned(),
            series_id: series.map(guid_to_db),
            ..BaseItemEntity::default()
        };
        let (show, season, specials, other, other_season) =
            (id(0x51), id(0x52), id(0x53), id(0x54), id(0x55));
        let episode = |n: u128, season_id: Uuid, series_id: Uuid, number: i64| BaseItemEntity {
            path: Some(format!("/media/{n:x}.mkv")),
            run_time_ticks: Some(1_800 * 10_000_000),
            season_id: Some(guid_to_db(season_id)),
            series_name: Some(format!("{series_id}")),
            parent_index_number: Some(number),
            index_number: Some(1),
            ..row(n, BaseItemKind::Episode, Some(series_id))
        };
        let movie = |n: u128| BaseItemEntity {
            path: Some(format!("/media/{n:x}.mkv")),
            name: Some(format!("Film {n:x}")),
            run_time_ticks: Some(6_000 * 10_000_000),
            ..row(n, BaseItemKind::Movie, None)
        };
        let mut special = episode(0x63, specials, show, 0);
        special.data = Some(r#"{"AirsBeforeSeasonNumber":1}"#.to_owned());
        persistence
            .save_items(&[
                row(0x51, BaseItemKind::Series, None),
                row(0x52, BaseItemKind::Season, Some(show)),
                row(0x53, BaseItemKind::Season, Some(show)),
                row(0x54, BaseItemKind::Series, None),
                row(0x55, BaseItemKind::Season, Some(other)),
                episode(0x61, season, show, 1),
                episode(0x62, season, show, 1),
                special,
                episode(0x64, other_season, other, 1),
                movie(0x66),
                movie(0x67),
            ])
            .await
            .expect("seed");
        // As the scanner links them: the series and the season.
        for (item, parents) in [
            (0x61, [show, season]),
            (0x62, [show, season]),
            (0x63, [show, specials]),
            (0x64, [other, other_season]),
        ] {
            persistence
                .set_ancestors(id(item), &parents)
                .await
                .expect("ancestors");
        }
        let folders = vec![ferrofin_model::entities_media::VirtualFolderInfo {
            locations: vec!["/media".to_owned()],
            ..Default::default()
        }];
        let config = IntroSkipperConfig::default();
        let (whole, _) = queue::build(&library, &folders, &config, true, None)
            .await
            .expect("whole queue");
        items.1.lock().expect("read").clear();

        let only = HashSet::from([season, id(0x66)]);
        let (some, _) = queue::build(&library, &folders, &config, true, Some(&only))
            .await
            .expect("queue for some seasons");

        let expected: queue::Queue = whole
            .iter()
            .filter(|(key, _)| only.contains(key))
            .cloned()
            .collect();
        assert_eq!(some, expected);
        let joined = some
            .iter()
            .find(|(key, _)| *key == season)
            .expect("season 1");
        assert_eq!(joined.1.len(), 3, "the special joined season 1");
        let read = items.1.lock().expect("read").clone();
        assert!(read.contains(&guid_to_db(id(0x61))), "{read:?}");
        for unread in [0x64, 0x67] {
            assert!(!read.contains(&guid_to_db(id(unread))), "{read:?}");
        }

        // `SeasonsInScope`: an item id keeps the season it is analysed in, so
        // the hosted special's keeps season 1, not its Specials season.
        let (hosting, _) = queue::build(
            &library,
            &folders,
            &config,
            true,
            Some(&HashSet::from([id(0x63)])),
        )
        .await
        .expect("queue for the special");
        let keys: Vec<Uuid> = hosting.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, [season]);
        assert_eq!(hosting[0].1.len(), 3);
    }

    /// The series of the resolver's cases.
    const SHOW: Uuid = Uuid::from_u128(0xA0);

    /// A row of `kind`.
    fn kind_row(id: Uuid, kind: BaseItemKind) -> BaseItemEntity {
        BaseItemEntity {
            id: guid_to_db(id),
            type_: ferrofin_core::item_type_lookup::stored_type_name(kind)
                .expect("type")
                .to_owned(),
            ..BaseItemEntity::default()
        }
    }

    /// A season of [`SHOW`], its folder under `/media/show`.
    fn season_row(id: Uuid, number: i64) -> BaseItemEntity {
        BaseItemEntity {
            name: Some(format!("Season {number}")),
            path: Some(format!("/media/show/{}", id.simple())),
            index_number: Some(number),
            series_id: Some(guid_to_db(SHOW)),
            is_folder: true,
            ..kind_row(id, BaseItemKind::Season)
        }
    }

    /// A probed episode of [`SHOW`] numbered `number` (`None`: no season
    /// number), the `index`th, stored under `season` (`None`: not attached).
    fn episode_row(
        id: Uuid,
        season: Option<Uuid>,
        number: Option<i64>,
        index: i64,
    ) -> BaseItemEntity {
        BaseItemEntity {
            name: Some(format!("E{index:02}")),
            path: Some(format!("/media/show/{}.mkv", id.simple())),
            run_time_ticks: Some(1_800 * 10_000_000),
            season_id: season.map(guid_to_db),
            series_id: Some(guid_to_db(SHOW)),
            series_name: Some("Show".to_owned()),
            parent_index_number: number,
            index_number: Some(index),
            ..kind_row(id, BaseItemKind::Episode)
        }
    }

    /// An in-season special of [`SHOW`] (Season 0, airing before `aired`).
    fn special_row(id: Uuid, specials: Uuid, index: i64, aired: Option<i64>) -> BaseItemEntity {
        BaseItemEntity {
            data: aired.map(|n| format!(r#"{{"AirsBeforeSeasonNumber":{n}}}"#)),
            ..episode_row(id, Some(specials), Some(0), index)
        }
    }

    /// [`SHOW`] and `rows` saved, each episode linked to the series and its
    /// season as the scanner links them.
    async fn seed_show(
        rows: &[BaseItemEntity],
    ) -> (
        ferrofin_core::FerrofinItemPersistenceService,
        ferrofin_core::FerrofinLibraryManager,
    ) {
        let (persistence, library, _) = paged_library().await;
        let mut all = vec![BaseItemEntity {
            name: Some("Show".to_owned()),
            is_folder: true,
            ..kind_row(SHOW, BaseItemKind::Series)
        }];
        all.extend_from_slice(rows);
        persistence.save_items(&all).await.expect("seed");
        for row in rows
            .iter()
            .filter(|r| queue::kind(r) == Some(BaseItemKind::Episode))
        {
            let mut parents = vec![SHOW];
            parents.extend(
                row.season_id
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok()),
            );
            persistence
                .set_ancestors(Uuid::parse_str(&row.id).expect("id"), &parents)
                .await
                .expect("ancestors");
        }
        (persistence, library)
    }

    /// The one library, `/media`, with its options.
    fn media_library(
        options: Option<LibraryOptions>,
    ) -> Vec<ferrofin_model::entities_media::VirtualFolderInfo> {
        vec![ferrofin_model::entities_media::VirtualFolderInfo {
            locations: vec!["/media".to_owned()],
            library_options: options,
            ..Default::default()
        }]
    }

    /// The queue's keys, each with its items' ids and season numbers.
    fn keyed(queue: &queue::Queue) -> Vec<(Uuid, Vec<(Uuid, i64)>)> {
        queue
            .iter()
            .map(|(key, entries)| {
                (
                    *key,
                    entries
                        .iter()
                        .map(|e| (e.episode_id, e.season_number))
                        .collect(),
                )
            })
            .collect()
    }

    /// `SeasonResolver.PlaceEpisodes` (PR 978): two season folders sharing a
    /// number each keep their episodes, and the number resolves to the one
    /// holding the lowest episode: an in-season special and an episode not
    /// attached to a season join it, the latter though it is listed before
    /// any episode of that season (upstream's
    /// `Resolve_HostsAnInSeasonSpecialWithTheSeasonOfItsFirstEpisode_WhenTwoSeasonsShareANumber`,
    /// `Resolve_KeysEpisodeWithoutSeasonIdWithItsNumberedSiblings_ElseWaitsForJellyfin`).
    #[tokio::test]
    async fn a_season_number_resolves_to_the_folder_holding_its_lowest_episode() {
        let id = Uuid::from_u128;
        let (folder_a, folder_b, specials) = (id(0xA1), id(0xA2), id(0xA3));
        let (loose, first, second, special, waiting) =
            (id(0xB0), id(0xB1), id(0xB2), id(0xB3), id(0xB4));
        let (_p, library) = seed_show(&[
            season_row(folder_a, 1),
            season_row(folder_b, 1),
            season_row(specials, 0),
            episode_row(loose, None, Some(1), 0),
            episode_row(first, Some(folder_b), Some(1), 1),
            episode_row(second, Some(folder_a), Some(1), 2),
            episode_row(waiting, None, Some(5), 1),
            special_row(special, specials, 1, Some(1)),
        ])
        .await;
        let (queue, _) = queue::build(
            &library,
            &media_library(None),
            &IntroSkipperConfig::default(),
            true,
            None,
        )
        .await
        .expect("queue");
        assert_eq!(
            keyed(&queue),
            [
                (folder_b, vec![(loose, 1), (first, 1), (special, 1)]),
                (folder_a, vec![(second, 1)]),
            ],
            "the fifth season's episode waits for its season"
        );
    }

    /// Only an episode the analysis keeps seeds the season its number
    /// resolves to: not an unprobed one, nor an excluded one, so a special
    /// airing in a season of those stays in Specials, numbered 0
    /// (`Resolve_KeepsInSeasonSpecialInSpecials_WhenHostSeasonIsExcluded`).
    #[tokio::test]
    async fn only_a_kept_episode_seeds_a_season() {
        let id = Uuid::from_u128;
        let (folder_a, folder_b, third, specials) = (id(0xA1), id(0xA2), id(0xA4), id(0xA3));
        let (unprobed, probed, excluded, hosted, unhosted) =
            (id(0xB1), id(0xB2), id(0xB5), id(0xB3), id(0xB4));
        let (_p, library) = seed_show(&[
            season_row(folder_a, 1),
            season_row(folder_b, 1),
            season_row(third, 3),
            season_row(specials, 0),
            BaseItemEntity {
                run_time_ticks: None,
                ..episode_row(unprobed, Some(folder_a), Some(1), 1)
            },
            episode_row(probed, Some(folder_b), Some(1), 2),
            BaseItemEntity {
                path: Some("/media/excluded/s03e01.mkv".to_owned()),
                ..episode_row(excluded, Some(third), Some(3), 1)
            },
            special_row(hosted, specials, 1, Some(1)),
            special_row(unhosted, specials, 2, Some(3)),
        ])
        .await;
        let config: IntroSkipperConfig =
            serde_json::from_str(r#"{"PathExclusions":["/media/excluded"]}"#).expect("config");
        let (queue, _) = queue::build(&library, &media_library(None), &config, true, None)
            .await
            .expect("queue");
        let keys = keyed(&queue);
        assert!(
            keys.contains(&(folder_b, vec![(probed, 1), (hosted, 1)])),
            "{keys:?}"
        );
        assert!(keys.contains(&(folder_a, vec![(unprobed, 1)])), "{keys:?}");
        assert!(keys.contains(&(specials, vec![(unhosted, 0)])), "{keys:?}");
        // `SeasonsInScope`: an item that is not probed yet keeps no season.
        let (scoped, _) = queue::build(
            &library,
            &media_library(None),
            &config,
            true,
            Some(&HashSet::from([unprobed])),
        )
        .await
        .expect("queue");
        assert_eq!(keyed(&scoped), []);
    }

    /// `SeasonResolver.ResolveDisplayed` / `IsShownIn`: a season shows every
    /// episode of its series numbered with it, from either folder of that
    /// number, virtual and unprobed ones included, and the in-season specials
    /// airing within it while the server shows specials within seasons;
    /// Specials shows every special. Only the episodes the analysis takes are
    /// erased or rescanned, wherever each is analysed
    /// (`ResolveDisplayed_ListsTheEpisodesJellyfinShowsUnderASeason_WithTheKeyEachIsAnalyzedUnder`,
    /// `…_ListsIneligibleEpisodesAsShown_ButNotForAnalysis`,
    /// `…_ListsVirtualEpisodesAsShown_ButNotForAnalysis`).
    #[rstest]
    #[case::specials_within_seasons(true)]
    #[case::specials_apart(false)]
    #[tokio::test]
    async fn the_dashboard_shows_a_season_as_jellyfin_does(#[case] within: bool) {
        let id = Uuid::from_u128;
        let (folder_a, folder_b, specials) = (id(0xA1), id(0xA2), id(0xA3));
        let (first, second, missing, unprobed, excluded, hosted, plain) = (
            id(0xB1),
            id(0xB2),
            id(0xB3),
            id(0xB4),
            id(0xB5),
            id(0xB6),
            id(0xB7),
        );
        let (_p, library) = seed_show(&[
            season_row(folder_a, 1),
            season_row(folder_b, 1),
            season_row(specials, 0),
            episode_row(first, Some(folder_b), Some(1), 1),
            episode_row(second, Some(folder_a), Some(1), 2),
            BaseItemEntity {
                is_virtual_item: true,
                path: None,
                ..episode_row(missing, Some(folder_a), Some(1), 3)
            },
            BaseItemEntity {
                run_time_ticks: None,
                ..episode_row(unprobed, Some(folder_a), Some(1), 4)
            },
            BaseItemEntity {
                path: Some("/media/excluded/s01e05.mkv".to_owned()),
                ..episode_row(excluded, Some(folder_a), Some(1), 5)
            },
            special_row(hosted, specials, 1, Some(1)),
            special_row(plain, specials, 2, None),
        ])
        .await;
        let config: IntroSkipperConfig =
            serde_json::from_str(r#"{"PathExclusions":["/media/excluded"]}"#).expect("config");
        let folders = media_library(None);
        let shown = |key| {
            let (library, folders, config) = (&library, &folders, &config);
            async move {
                queue::displayed(library, folders, config, within, key)
                    .await
                    .expect("read")
                    .expect("known")
            }
        };
        let season = shown(folder_a).await;
        assert_eq!(season.series_id, SHOW);
        let mut expected = vec![first, second, missing, unprobed, excluded];
        let mut analysed = vec![first, second];
        if within {
            expected.push(hosted);
            analysed.push(hosted);
        }
        let ids: Vec<Uuid> = season.shown.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, expected);
        assert_eq!(season.shown[0].1, "E01");
        assert_eq!(season.episodes, analysed);
        assert_eq!(shown(folder_b).await, season, "either folder of the number");
        let specials = shown(specials).await;
        let ids: Vec<Uuid> = specials.shown.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, [hosted, plain]);
        assert_eq!(specials.episodes, [hosted, plain]);
    }

    /// Episodes with the same numbers and name, here one file in each folder
    /// of a season, are shown as they were stored, whatever their ids. Upstream
    /// sorts them by nothing more.
    #[tokio::test]
    async fn the_dashboard_shows_episodes_that_tie_as_stored() {
        let id = Uuid::from_u128;
        let (folder_a, folder_b) = (id(0xA1), id(0xA2));
        let (first, second, third) = (id(0xB9), id(0xB3), id(0xB6));
        let (_p, library) = seed_show(&[
            season_row(folder_a, 1),
            season_row(folder_b, 1),
            episode_row(first, Some(folder_b), Some(1), 1),
            episode_row(second, Some(folder_a), Some(1), 1),
            episode_row(third, Some(folder_b), Some(1), 1),
        ])
        .await;
        let season = queue::displayed(
            &library,
            &media_library(None),
            &IntroSkipperConfig::default(),
            true,
            folder_a,
        )
        .await
        .expect("read")
        .expect("known");
        let shown: Vec<Uuid> = season.shown.iter().map(|(id, _)| *id).collect();
        assert_eq!(shown, [first, second, third]);
        assert_eq!(season.episodes, shown);
    }

    /// The questions about one series or season read its own episodes by id,
    /// not every episode on the server (gl-2242).
    #[tokio::test]
    async fn the_episodes_below_a_folder_are_reached_by_id() {
        use ferrofin_core::translate_query::{QueryShape, build_query};
        use ferrofin_db::sql::QueryBuilder;
        use ferrofin_model::dto::SortOrder::{Ascending, Descending};
        use ferrofin_model::live_tv::ItemSortBy::{IndexNumber, ParentIndexNumber};
        use ferrofin_traits::options::InternalItemsQuery;
        let db = ferrofin_db::test_support::test_db().await;
        let shown = InternalItemsQuery {
            order_by: vec![(ParentIndexNumber, Descending), (IndexNumber, Ascending)],
            ..queue::episodes_below(SHOW)
        };
        let any = InternalItemsQuery {
            is_virtual_item: Some(false),
            limit: Some(1),
            ..queue::episodes_below(SHOW)
        };
        let first = InternalItemsQuery {
            order_by: vec![(IndexNumber, Ascending)],
            ..any.clone()
        };
        let in_scope = queue::below(
            &[SHOW, SERIES, SEASON],
            &InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Episode, BaseItemKind::Movie],
                recursive: true,
                is_virtual_item: Some(false),
                ..InternalItemsQuery::default()
            },
        );
        for query in [shown, any, first, in_scope] {
            let (sql, binds) = build_query(&query, QueryShape::FullRows)
                .build()
                .into_parts();
            let explain = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            let plan: Vec<String> = QueryBuilder::with_arguments(explain, binds)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("plan")
                .iter()
                .map(|row| row.get("detail"))
                .collect();
            let reads: Vec<&String> = plan
                .iter()
                .filter(|step| step.starts_with("SCAN bi") || step.starts_with("SEARCH bi"))
                .collect();
            assert!(
                !reads.is_empty()
                    && reads
                        .iter()
                        .all(|step| step.ends_with("(Id=?)") || step.ends_with("(rowid=?)")),
                "{plan:#?}"
            );
        }
    }

    /// `ResolveDisplayed` and `IsKnownKey`: a movie is its own season (not
    /// analysed until probed); a season with nothing to show is known and
    /// empty; a season whose series the server does not know, an episode
    /// id, an unknown id and the nil id are not; neither is anything of a
    /// library that disables the plugin
    /// (`ResolveDisplayed_ResolvesMoviesAndSeasons_AndAnswersNullForUnknownIds`,
    /// `OwnersOf_…_AndDropsUnknownIdsAndOptedOutLibraries`).
    #[tokio::test]
    async fn the_dashboard_knows_movies_and_seasons_of_known_series() {
        let id = Uuid::from_u128;
        let (season, empty, orphan, episode, movie, unprobed_movie) =
            (id(0xA1), id(0xA2), id(0xA5), id(0xB1), id(0xC1), id(0xC2));
        let movie_row = |id: Uuid, ticks: Option<i64>| BaseItemEntity {
            name: Some("Film".to_owned()),
            path: Some(format!("/media/movies/{}.mkv", id.simple())),
            run_time_ticks: ticks,
            ..kind_row(id, BaseItemKind::Movie)
        };
        let (_p, library) = seed_show(&[
            season_row(season, 1),
            season_row(empty, 2),
            BaseItemEntity {
                series_id: Some(guid_to_db(id(0xDEAD))),
                ..season_row(orphan, 3)
            },
            episode_row(episode, Some(season), Some(1), 1),
            movie_row(movie, Some(6_000 * 10_000_000)),
            movie_row(unprobed_movie, None),
        ])
        .await;
        let config = IntroSkipperConfig::default();
        let enabled = media_library(None);
        let resolve = |key, folders| {
            let (library, config) = (&library, &config);
            async move {
                queue::displayed(library, folders, config, true, key)
                    .await
                    .expect("read")
            }
        };
        let film = resolve(movie, &enabled).await.expect("a movie");
        assert_eq!(film.series_id, movie);
        assert_eq!(film.shown, [(movie, "Film".to_owned())]);
        assert_eq!(film.episodes, [movie]);
        assert_eq!(
            resolve(unprobed_movie, &enabled)
                .await
                .expect("a movie")
                .episodes,
            Vec::<Uuid>::new(),
            "not probed yet"
        );
        let none = resolve(empty, &enabled).await.expect("known, empty");
        assert_eq!(none.series_id, SHOW);
        assert!(none.shown.is_empty() && none.episodes.is_empty());
        for unknown in [orphan, episode, id(0x7F), Uuid::nil()] {
            assert_eq!(resolve(unknown, &enabled).await, None, "{unknown}");
        }
        for (key, known) in [
            (season, true),
            (empty, true),
            (movie, true),
            (orphan, false),
            (episode, false),
        ] {
            assert_eq!(
                queue::is_known_key(&library, &enabled, key)
                    .await
                    .expect("read"),
                known,
                "{key}"
            );
        }
        let opted_out = media_library(Some(LibraryOptions {
            disabled_media_segment_providers: vec!["Intro Skipper".to_owned()],
            ..LibraryOptions::default()
        }));
        for key in [season, movie] {
            assert_eq!(resolve(key, &opted_out).await, None, "{key}");
            assert!(
                !queue::is_known_key(&library, &opted_out, key)
                    .await
                    .expect("read")
            );
        }
    }

    /// `ClearExcludedTimestampsAsync`: the items the exclusion policy now
    /// matches lose their automatic segments and cache, and are republished;
    /// a user's segment stays and is not counted (12.0, PR 1091).
    #[tokio::test]
    async fn clearing_excluded_items_removes_their_data() {
        // Detect first, then exclude the series.
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("detect");
        assert_eq!(
            h.task.clear_excluded(true).await.expect("nothing excluded"),
            intro_store::ExcludedClear::default()
        );
        let segments = h.actions.segments_of(&[EP_A, EP_B]).await.expect("read");
        let automatic: usize = segments.values().map(Vec::len).sum();
        let cache = cache_files(&h, EP_A).len() + cache_files(&h, EP_B).len();
        assert!(segments.len() == 2 && cache > 0);
        let user = StoredSegment {
            item_id: EP_B,
            mode: WireMode::Recap,
            start: 0.0,
            end: 5.0,
            is_user_provided: true,
            source: ferrofin_model::intro_skipper::SegmentSource::User,
            config_hash: String::new(),
        };
        h.actions
            .update_timestamp(user.clone())
            .await
            .expect("store");
        let excluding = configured(&h, r#"{"SeriesExclusions":["show"]}"#);
        let cleared = excluding.clear_excluded(true).await.expect("clear");
        assert_eq!(cleared.affected_items, 2);
        assert_eq!(
            usize::try_from(cleared.removed_segments).unwrap(),
            automatic
        );
        assert_eq!(
            usize::try_from(cleared.removed_cache_entries).unwrap(),
            cache
        );
        let left = h.actions.segments(EP_A).await.expect("read");
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(h.actions.segments(EP_B).await.expect("read"), [user]);
        assert!(
            intros_of(&h.segments, EP_A).await.is_empty(),
            "republished as empty"
        );
    }

    /// `SetCreditsWindowsAsync`: the audio duration is probed only as the
    /// credits pass starts, so building the queue, Clean cache, Clear
    /// excluded and a pass that settles a season without credits work spawn
    /// no ffprobe; a pass with credits work probes each item of its season.
    #[tokio::test]
    async fn the_audio_is_probed_only_in_the_credits_pass() {
        let h = harness(&TWO_EPISODES, true, r#"{"ProbeAudioDuration":true}"#, true).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            audio_duration: Some(1_700.0),
            chromaprint: true,
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        task.clean_cache().await.expect("clean");
        task.clear_excluded(true).await.expect("clear");
        assert_eq!(ffmpeg.take_probes(), Vec::<String>::new());
        let config = task.load_config().await;
        task.queue(&config, None).await.expect("queue");
        assert_eq!(ffmpeg.take_probes(), Vec::<String>::new());
        task.execute(&TaskProgress::default()).await.expect("first");
        assert_eq!(
            ffmpeg.take_probes().len(),
            TWO_EPISODES.len(),
            "the credits pass"
        );
        task.execute(&TaskProgress::default())
            .await
            .expect("settled");
        assert_eq!(
            ffmpeg.take_probes(),
            Vec::<String>::new(),
            "nothing to analyse"
        );
    }

    /// `VerifyQueueAsync` + the configuration hash: an analysed season is not
    /// analysed again (no fingerprinting at all), until a setting the mode
    /// reads changes; a user-provided segment survives both.
    #[tokio::test]
    async fn analysis_is_incremental_under_the_config_hash() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("first");
        let first = h.calls.load(Ordering::SeqCst);
        let intro = |segments: Vec<StoredSegment>| {
            segments
                .into_iter()
                .find(|s| s.mode == WireMode::Introduction)
                .expect("intro")
        };
        let hash = intro(h.actions.segments(EP_A).await.expect("tier")).config_hash;
        assert!(first > 0 && !hash.is_empty());
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_B,
                mode: WireMode::Introduction,
                start: 1.0,
                end: 2.0,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("user edit");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("second");
        assert_eq!(
            h.calls.load(Ordering::SeqCst),
            first,
            "nothing to analyse again"
        );
        // A setting the intro hash reads: re-analysed (from the cached prints)
        // and stored under the new hash; the user's intro stays.
        let changed = configured(&h, r#"{"MaximumIntroDuration":119}"#);
        changed
            .execute(&TaskProgress::default())
            .await
            .expect("third");
        let rehashed = intro(h.actions.segments(EP_A).await.expect("tier"));
        assert_ne!(rehashed.config_hash, hash);
        let user = intro(h.actions.segments(EP_B).await.expect("tier"));
        assert!(user.is_user_provided && user.start == 1.0);
    }

    const THREE_EPISODES: [(Uuid, &str, f64); 3] = [
        (EP_A, "/media/s01e01.mkv", 1800.0),
        (EP_B, "/media/s01e02.mkv", 1800.0),
        (Uuid::from_u128(0xA3), "/media/s01e03.mkv", 1800.0),
    ];

    /// An intro end not snapped to the episode end moves to the first long
    /// enough silence starting in its window, then to the nearest keyframe;
    /// both detections are cached beside the prints.
    #[tokio::test]
    async fn an_intro_end_snaps_to_silence_then_a_keyframe() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            // The match ends at ~49.5 s; its window is [~44.5, ~51.5].
            silences: vec![(40.0, 45.0), (46.0, 46.1), (46.0, 47.0)],
            keyframes: vec![45.9, 48.0],
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        task.execute(&TaskProgress::default()).await.expect("run");
        let intro = intros_of(&h.segments, EP_A).await;
        assert_eq!((intro[0].start_ticks, intro[0].end_ticks), (0, 459_000_000));
        // Silence and keyframes for each episode's intro and credits, over
        // the window around the matched end, with the configured noise and
        // process settings.
        let log = ffmpeg.log.lock().expect("log").clone();
        // The credits' keyframe scans and black probe are not the snaps'.
        let log: Vec<_> = log
            .into_iter()
            .filter(|c| !matches!(c.0, "blackframe" | "pages" | "intervals"))
            .collect();
        assert_eq!(log.len(), 8, "{log:?}");
        let intro_calls: Vec<_> = log.iter().filter(|c| c.2 < 100.0).collect();
        assert_eq!(intro_calls.len(), 4, "{log:?}");
        for (kind, _, start, end, noise, options) in intro_calls {
            assert!(
                (44.0..45.0).contains(start) && (51.0..52.0).contains(end),
                "{kind} {start}-{end}"
            );
            assert_eq!(*noise, if *kind == "silence" { -50 } else { 0 });
            assert_eq!(*options, ProcessOptions::default());
        }
        let files = std::fs::read_dir(h.cache.path().join("introskipper"))
            .expect("cache")
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect::<Vec<_>>();
        assert!(files.iter().any(|f| f.ends_with(".silence")), "{files:?}");
        assert!(files.iter().any(|f| f.ends_with(".keyframes")), "{files:?}");
    }

    /// A detection is cached under the settings it reads
    /// (`ConfigHasher.DetectionCache`).
    #[tokio::test]
    async fn detections_are_cached_under_their_settings() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            silences: vec![(1.0, 2.0)],
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        let base = IntroSkipperConfig::default();
        let queue = task.queue(&base, None).await.expect("queue");
        let entry = &queue[0].1[0];
        let detect = |config: IntroSkipperConfig| {
            let task = task.clone();
            async move {
                task.silences(
                    entry,
                    WireMode::Introduction,
                    (0.0, 5.0),
                    &config,
                    ProcessOptions::default(),
                )
                .await
                .expect("silences")
            }
        };
        let calls = || ffmpeg.calls.load(Ordering::SeqCst);
        assert_eq!(detect(base.clone()).await, [(1.0, 2.0)]);
        assert_eq!(detect(base.clone()).await, [(1.0, 2.0)]);
        assert_eq!(calls(), 1, "the second read is the cache's");
        let noisier = IntroSkipperConfig {
            silence_detection_maximum_noise: -40,
            ..base.clone()
        };
        detect(noisier).await;
        assert_eq!(calls(), 2, "a setting the detection reads misses");
    }

    /// The same named chapters for every item.
    pub(super) struct FakeChapters(pub(super) Vec<(&'static str, i64)>);

    /// Named chapters per item; none for an item not listed.
    pub(super) struct ChaptersByItem(pub(super) HashMap<Uuid, Vec<(&'static str, i64)>>);

    #[async_trait]
    impl ferrofin_traits::chapters::ChapterManager for ChaptersByItem {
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
            let named = FakeChapters(self.0.get(&item_id).cloned().unwrap_or_default());
            named.get_chapters(item_id).await
        }
        async fn delete_chapter_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    #[async_trait]
    impl ferrofin_traits::chapters::ChapterManager for FakeChapters {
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
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_model::entities_media::ChapterInfo>, ServiceError> {
            Ok(self
                .0
                .iter()
                .map(
                    |(name, seconds)| ferrofin_model::entities_media::ChapterInfo {
                        start_position_ticks: seconds * 10_000_000,
                        name: Some((*name).to_owned()),
                        image_path: None,
                        image_date_modified: chrono::Utc::now(),
                        image_tag: None,
                    },
                )
                .collect())
        }
        async fn delete_chapter_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// The chapter analyzer runs in the chain: a "Preview" chapter becomes
    /// each episode's Preview segment (its end at the episode's end).
    #[tokio::test]
    async fn a_named_chapter_becomes_a_segment() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let task = DetectSegmentsTask {
            chapters: Arc::new(FakeChapters(vec![("Episode", 0), ("Preview", 1700)])),
            localization: Arc::new(ferrofin_core::LocalizationManager::default()),
            server_config: Arc::new(crate::tests::SpecialsWithinSeasons(true)),
            paths: None,
            ..h.task.clone()
        };
        task.execute(&TaskProgress::default()).await.expect("run");
        for id in [EP_A, EP_B] {
            let preview = h
                .actions
                .segments(id)
                .await
                .expect("tier")
                .into_iter()
                .find(|s| s.mode == WireMode::Preview)
                .expect("preview");
            assert_eq!((preview.start, preview.end), (1700.0, 1800.0));
        }
    }

    /// The item's Preview segment, `(start, end, source)`.
    async fn preview_of(
        h: &Harness,
        id: Uuid,
    ) -> Option<(f64, f64, ferrofin_model::intro_skipper::SegmentSource)> {
        h.actions
            .segments(id)
            .await
            .expect("tier")
            .into_iter()
            .find(|s| s.mode == WireMode::Preview)
            .map(|s| (s.start, s.end, s.source))
    }

    /// B17 (12.0's tombstones, `1390a29`): a detected segment the editor
    /// deleted (its tombstone, and the episode out of the mode's analysed
    /// list, as `DELETE /MediaSegmentsApi/{segmentId}` leaves them) is not
    /// detected again by the next pass, nor after a mode erase that keeps
    /// tombstones; the default erase lets the pass find it again.
    #[tokio::test]
    async fn a_deleted_segment_is_not_detected_again_until_erased() {
        use ferrofin_model::intro_skipper::SegmentSource::Chapter;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let task = DetectSegmentsTask {
            chapters: Arc::new(FakeChapters(vec![("Episode", 0), ("Preview", 1700)])),
            ..h.task.clone()
        };
        task.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(preview_of(&h, EP_A).await, Some((1700.0, 1800.0, Chapter)));

        h.actions
            .delete_timestamp(EP_A, WireMode::Preview, None)
            .await
            .expect("delete");
        h.actions
            .clear_analysis(Some(WireMode::Preview), &[EP_A])
            .await
            .expect("unrecord");
        task.execute(&TaskProgress::default()).await.expect("rerun");
        assert_eq!(preview_of(&h, EP_A).await, None, "stays deleted");

        h.actions
            .delete_mode(WireMode::Preview, false)
            .await
            .expect("erase keeping tombstones");
        task.execute(&TaskProgress::default()).await.expect("rerun");
        assert_eq!(preview_of(&h, EP_A).await, None, "still deleted");
        assert_eq!(preview_of(&h, EP_B).await, Some((1700.0, 1800.0, Chapter)));

        h.actions
            .delete_mode(WireMode::Preview, true)
            .await
            .expect("erase");
        task.execute(&TaskProgress::default()).await.expect("rerun");
        assert_eq!(preview_of(&h, EP_A).await, Some((1700.0, 1800.0, Chapter)));
    }

    /// A Chromaprint match snaps to a chapter inside its window only with
    /// `AdjustIntroBasedOnChapters` (chapters no pattern matches).
    #[rstest]
    #[case::snapping("{}", 51.0)]
    #[case::not_snapping(r#"{"AdjustIntroBasedOnChapters":false}"#, 49.5)]
    #[tokio::test]
    async fn a_match_snaps_to_a_chapter_when_asked(#[case] config: &str, #[case] end: f64) {
        let h = harness(&TWO_EPISODES, true, config, true).await;
        let task = DetectSegmentsTask {
            chapters: Arc::new(FakeChapters(vec![("Part A", 0), ("Part B", 51)])),
            localization: Arc::new(ferrofin_core::LocalizationManager::default()),
            server_config: Arc::new(crate::tests::SpecialsWithinSeasons(true)),
            paths: None,
            ..h.task.clone()
        };
        task.execute(&TaskProgress::default()).await.expect("run");
        let intro = h
            .actions
            .segments(EP_A)
            .await
            .expect("tier")
            .into_iter()
            .find(|s| s.mode == WireMode::Introduction)
            .expect("intro");
        assert!((intro.end - end).abs() < 0.1, "{intro:?}");
    }

    /// The chapter analyzer leaves a user's segment alone.
    #[tokio::test]
    async fn the_chapter_analyzer_keeps_a_user_segment() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_A,
                mode: WireMode::Preview,
                start: 1650.0,
                end: 1700.0,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("user edit");
        let task = DetectSegmentsTask {
            chapters: Arc::new(FakeChapters(vec![("Episode", 0), ("Preview", 1700)])),
            localization: Arc::new(ferrofin_core::LocalizationManager::default()),
            server_config: Arc::new(crate::tests::SpecialsWithinSeasons(true)),
            paths: None,
            ..h.task.clone()
        };
        task.execute(&TaskProgress::default()).await.expect("run");
        let previews = |segments: Vec<StoredSegment>| {
            segments
                .into_iter()
                .filter(|s| s.mode == WireMode::Preview)
                .map(|s| (s.start, s.end, s.is_user_provided))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            previews(h.actions.segments(EP_A).await.expect("tier")),
            [(1650.0, 1700.0, true)]
        );
        assert_eq!(
            previews(h.actions.segments(EP_B).await.expect("tier")),
            [(1700.0, 1800.0, false)]
        );
    }

    /// The legacy black-frame analyzer instead of the keyframe analyzer.
    const LEGACY: &str = r#"{"UseLegacyBlackFrameAnalyzer":true}"#;

    /// The task over the harness with these ffmpeg detections (and chapters).
    fn with_ffmpeg(
        h: &Harness,
        ffmpeg: crate::ffmpeg::FakeFfmpeg,
        chapters: Vec<(&'static str, i64)>,
    ) -> DetectSegmentsTask {
        DetectSegmentsTask {
            ffmpeg: Arc::new(ffmpeg),
            chapters: Arc::new(FakeChapters(chapters)),
            localization: Arc::new(ferrofin_core::LocalizationManager::default()),
            server_config: Arc::new(crate::tests::SpecialsWithinSeasons(true)),
            paths: None,
            ..h.task.clone()
        }
    }

    // ---- The chapter source (`TestEmbeddedChapters`, and `TestSeasonReanalysis`'s
    // chapter source cases, intro-skipper `12.0`) ----

    /// Introduction only, without SponsorBlock labels, read from the file's
    /// chapters or not.
    fn introduction_only(embedded: bool) -> String {
        format!(
            r#"{{"ScanCredits":false,"ScanRecap":false,"ScanPreview":false,"ScanCommercial":false,"EnableSponsorBlockChapterDetection":false,"UseEmbeddedChaptersForAnalysis":{embedded}}}"#
        )
    }

    /// An intro chapter from `start` to `end` seconds.
    fn intro_chapters(start: i64, end: i64) -> Vec<(&'static str, i64)> {
        vec![("Episode", 0), ("Opening", start), ("Story", end)]
    }

    /// The same chapters as each harness file's embedded ones.
    fn embedded_in_both(
        h: &Harness,
        chapters: &[(&str, i64)],
    ) -> HashMap<String, Vec<ferrofin_model::entities_media::ChapterInfo>> {
        let infos: Vec<_> = chapters
            .iter()
            .map(
                |(name, seconds)| ferrofin_model::entities_media::ChapterInfo {
                    start_position_ticks: seconds * 10_000_000,
                    name: Some((*name).to_owned()),
                    ..ferrofin_model::entities_media::ChapterInfo::default()
                },
            )
            .collect();
        TWO_EPISODES
            .iter()
            .map(|(_, path, _)| (media_path(h, path), infos.clone()))
            .collect()
    }

    /// The harness's file of a `/media/…` path.
    fn media_path(h: &Harness, path: &str) -> String {
        h.cache
            .path()
            .join("media")
            .join(path.trim_start_matches("/media/"))
            .to_string_lossy()
            .into_owned()
    }

    /// One pass under `config`, the server's chapter table holding `table`
    /// for every episode and each file the chapters `embedded` gives it (a
    /// file absent there cannot be read); how many embedded reads it made.
    async fn pass_with_chapters(
        h: &Harness,
        config: &str,
        table: Vec<(&'static str, i64)>,
        embedded: &HashMap<String, Vec<ferrofin_model::entities_media::ChapterInfo>>,
    ) -> usize {
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            embedded: embedded.clone(),
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            chapters: Arc::new(FakeChapters(table)),
            ..with_plugins(h, true, config)
        }
        .execute(&TaskProgress::default())
        .await
        .expect("pass");
        let log = ffmpeg.log.lock().expect("log");
        log.iter().filter(|call| call.0 == "chapters").count()
    }

    /// The hash a pass under `config` records for Introduction (no
    /// Chromaprint).
    fn intro_hash(config: &str) -> String {
        let config: IntroSkipperConfig = serde_json::from_str(config).expect("config");
        config_hash::analysis(
            &config,
            WireMode::Introduction,
            ferrofin_model::intro_skipper::AnalyzerAction::Default,
            false,
            &config_hash::SeasonInputs::default(),
        )
    }

    /// `SeasonPass_ReadsChaptersFromTheConfiguredSource`: the server's table
    /// holds an intro chapter another plugin added, the file its own; the pass
    /// analyses the source in effect, and without the setting it runs no
    /// ffprobe for chapters (B16).
    #[rstest]
    #[case::table(false, (20.0, 60.0), 0)]
    #[case::embedded(true, (100.0, 140.0), 2)]
    #[tokio::test]
    async fn the_season_pass_reads_chapters_from_the_configured_source(
        #[case] embedded: bool,
        #[case] intro: (f64, f64),
        #[case] reads: usize,
    ) {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let files = embedded_in_both(&h, &intro_chapters(100, 140));
        let made = pass_with_chapters(
            &h,
            &introduction_only(embedded),
            intro_chapters(20, 60),
            &files,
        )
        .await;
        assert_eq!(made, reads);
        for id in [EP_A, EP_B] {
            assert_eq!(
                segment_of(&h, id, WireMode::Introduction).await,
                Some(intro)
            );
        }
    }

    /// `SeasonPass_EpisodeWithUnreadableChapters_SitsOutAndKeepsItsRows`: the
    /// episode whose embedded chapters cannot be read is not analysed or
    /// recorded in any mode and keeps the intro it had; its sibling is
    /// analysed. The next pass retries it.
    #[tokio::test]
    async fn an_episode_whose_chapters_cannot_be_read_sits_out_and_keeps_its_rows() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let standing = StoredSegment {
            item_id: EP_B,
            mode: WireMode::Introduction,
            start: 10.0,
            end: 40.0,
            is_user_provided: false,
            source: ferrofin_model::intro_skipper::SegmentSource::Chapter,
            config_hash: "old-hash".to_owned(),
        };
        h.actions
            .update_timestamp(standing.clone())
            .await
            .expect("seed");
        let mut files = embedded_in_both(&h, &[("Episode", 0), ("Ending", 1700)]);
        files.remove(&media_path(&h, TWO_EPISODES[1].1));
        let config = r#"{"ScanRecap":false,"ScanPreview":false,"ScanCommercial":false,"EnableSponsorBlockChapterDetection":false,"UseEmbeddedChaptersForAnalysis":true}"#;
        pass_with_chapters(&h, config, Vec::new(), &files).await;
        for mode in [WireMode::Introduction, WireMode::Credits] {
            assert_eq!(recorded(&h, mode), [EP_A].into(), "{mode:?}");
        }
        assert_eq!(
            segment_of(&h, EP_A, WireMode::Credits).await,
            Some((1700.0, 1800.0))
        );
        assert_eq!(h.actions.segments(EP_B).await.expect("tier"), [standing]);
    }

    /// `SeasonPass_WithNothingToAnalyze_ReadsNoChapters`: a settled season
    /// runs no ffprobe for chapters.
    #[tokio::test]
    async fn a_season_with_nothing_to_analyze_reads_no_chapters() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let files = embedded_in_both(&h, &intro_chapters(100, 140));
        let config = introduction_only(true);
        assert_eq!(pass_with_chapters(&h, &config, Vec::new(), &files).await, 2);
        assert_eq!(pass_with_chapters(&h, &config, Vec::new(), &files).await, 0);
    }

    /// A failed read of the server's chapter table fails the season, which
    /// records nothing and is retried next pass.
    #[tokio::test]
    async fn a_failed_chapter_table_read_fails_the_season() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        DetectSegmentsTask {
            chapters: Arc::new(crate::tests::FailingChapters),
            ..with_plugins(&h, true, &introduction_only(false))
        }
        .execute(&TaskProgress::default())
        .await
        .expect("pass");
        assert!(recorded(&h, WireMode::Introduction).is_empty());
    }

    /// `ChapterSourceSwitch_ReanalyzesFromTheSourceInEffect`: each switch
    /// reruns Introduction against the source then in effect.
    #[tokio::test]
    async fn a_chapter_source_switch_reanalyses_from_the_source_in_effect() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let files = embedded_in_both(&h, &intro_chapters(100, 140));
        for (embedded, intro) in [
            (false, (20.0, 60.0)),
            (true, (100.0, 140.0)),
            (false, (20.0, 60.0)),
        ] {
            pass_with_chapters(
                &h,
                &introduction_only(embedded),
                intro_chapters(20, 60),
                &files,
            )
            .await;
            assert_eq!(
                segment_of(&h, EP_A, WireMode::Introduction).await,
                Some(intro),
                "{embedded}"
            );
        }
    }

    /// `ChapterSourceSwitch_WithTheSameChaptersInBothSources_KeepsTheResult`:
    /// both sources hold the same chapters, so a switch probes each episode
    /// once for the comparison, re-stamps its record and segment, and runs no
    /// analyzer; the next pass reads nothing. The stored range differs from
    /// what the chapter analyzer writes, so a rerun would show.
    #[tokio::test]
    async fn a_chapter_source_switch_with_the_same_chapters_keeps_the_result() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let chapters = intro_chapters(20, 60);
        let files = embedded_in_both(&h, &chapters);
        let (table, embedded) = (introduction_only(false), introduction_only(true));
        assert_eq!(
            pass_with_chapters(&h, &table, chapters.clone(), &files).await,
            0
        );
        assert_eq!(
            hashes_of(&h, WireMode::Introduction),
            [intro_hash(&table)].into()
        );
        let stored = |hash: &str| StoredSegment {
            item_id: EP_A,
            mode: WireMode::Introduction,
            start: 20.0,
            end: 59.0,
            is_user_provided: false,
            source: ferrofin_model::intro_skipper::SegmentSource::Chapter,
            config_hash: hash.to_owned(),
        };
        h.actions
            .update_timestamp(stored(&intro_hash(&table)))
            .await
            .expect("store");

        assert_eq!(
            pass_with_chapters(&h, &embedded, chapters.clone(), &files).await,
            2
        );
        assert_eq!(
            h.actions.segments(EP_A).await.expect("tier"),
            [stored(&intro_hash(&embedded))]
        );
        assert_eq!(
            hashes_of(&h, WireMode::Introduction),
            [intro_hash(&embedded)].into()
        );
        assert_eq!(
            pass_with_chapters(&h, &embedded, chapters.clone(), &files).await,
            0
        );

        assert_eq!(
            pass_with_chapters(&h, &table, chapters.clone(), &files).await,
            2
        );
        assert_eq!(
            h.actions.segments(EP_A).await.expect("tier"),
            [stored(&intro_hash(&table))]
        );
        assert_eq!(
            hashes_of(&h, WireMode::Introduction),
            [intro_hash(&table)].into()
        );
    }

    /// A switch where one episode's two sources agree and the other's differ:
    /// the first keeps its (re-stamped) analysis, the second is analysed again
    /// from the file, and the mode's run records the season.
    #[tokio::test]
    async fn a_chapter_source_switch_reopens_only_the_episodes_whose_sources_differ() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let mut files = embedded_in_both(&h, &intro_chapters(20, 60));
        files.extend(
            embedded_in_both(&h, &intro_chapters(100, 140))
                .into_iter()
                .filter(|(path, _)| *path == media_path(&h, TWO_EPISODES[1].1)),
        );
        let (table, embedded) = (introduction_only(false), introduction_only(true));
        pass_with_chapters(&h, &table, intro_chapters(20, 60), &files).await;
        let kept = StoredSegment {
            item_id: EP_A,
            mode: WireMode::Introduction,
            start: 20.0,
            end: 59.0,
            is_user_provided: false,
            source: ferrofin_model::intro_skipper::SegmentSource::Chapter,
            config_hash: intro_hash(&table),
        };
        h.actions
            .update_timestamp(kept.clone())
            .await
            .expect("store");

        assert_eq!(
            pass_with_chapters(&h, &embedded, intro_chapters(20, 60), &files).await,
            2
        );
        let restamped = StoredSegment {
            config_hash: intro_hash(&embedded),
            ..kept
        };
        assert_eq!(h.actions.segments(EP_A).await.expect("tier"), [restamped]);
        assert_eq!(
            segment_of(&h, EP_B, WireMode::Introduction).await,
            Some((100.0, 140.0))
        );
        assert_eq!(
            hashes_of(&h, WireMode::Introduction),
            [intro_hash(&embedded)].into()
        );
        assert_eq!(recorded(&h, WireMode::Introduction), [EP_A, EP_B].into());
    }

    /// An episode ffprobe cannot read during the check sits it out: its
    /// sibling's record and segment are re-stamped, and it keeps its own
    /// record and segment under the hash they had, so the next pass checks it
    /// once it can be read, and keeps its analysis then.
    #[tokio::test]
    async fn an_episode_that_cannot_be_read_during_the_check_is_checked_once_readable() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let readable = embedded_in_both(&h, &intro_chapters(20, 60));
        let mut only_a = readable.clone();
        only_a.remove(&media_path(&h, TWO_EPISODES[1].1));
        let (table, embedded) = (introduction_only(false), introduction_only(true));
        pass_with_chapters(&h, &table, intro_chapters(20, 60), &readable).await;

        assert_eq!(
            pass_with_chapters(&h, &embedded, intro_chapters(20, 60), &only_a).await,
            2
        );
        let hash = |id| record_of(&h, id, WireMode::Introduction).map(|r| r.config_hash);
        assert_eq!(hash(EP_A), Some(intro_hash(&embedded)));
        assert_eq!(hash(EP_B), Some(intro_hash(&table)));
        let hash_of = |segments: Vec<StoredSegment>| {
            segments
                .into_iter()
                .map(|s| s.config_hash)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            hash_of(h.actions.segments(EP_A).await.expect("tier")),
            [intro_hash(&embedded)]
        );
        assert_eq!(
            hash_of(h.actions.segments(EP_B).await.expect("tier")),
            [intro_hash(&table)]
        );

        // The check alone: one read, and no analyzer.
        assert_eq!(
            pass_with_chapters(&h, &embedded, intro_chapters(20, 60), &readable).await,
            1
        );
        assert_eq!(
            hash_of(h.actions.segments(EP_B).await.expect("tier")),
            [intro_hash(&embedded)]
        );
        assert_eq!(hash(EP_B), Some(intro_hash(&embedded)));
    }

    /// `ChapterSourceSwitch_WhenTheFileCannotBeProbedForTheComparison_Reanalyzes`:
    /// the setting goes off and ffprobe can no longer read the files for the
    /// comparison, so the episodes are analysed again from the table.
    #[tokio::test]
    async fn a_chapter_source_switch_without_a_readable_file_reanalyses() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let files = embedded_in_both(&h, &intro_chapters(100, 140));
        pass_with_chapters(&h, &introduction_only(true), intro_chapters(20, 60), &files).await;
        assert_eq!(
            segment_of(&h, EP_A, WireMode::Introduction).await,
            Some((100.0, 140.0))
        );
        pass_with_chapters(
            &h,
            &introduction_only(false),
            intro_chapters(20, 60),
            &HashMap::new(),
        )
        .await;
        assert_eq!(
            segment_of(&h, EP_A, WireMode::Introduction).await,
            Some((20.0, 60.0))
        );
    }

    /// `UpgradeLegacyDefaults_ReplacesOnlyAnUntouchedOld{Recap,Intro,Credits}Default`
    /// (`14929a7`, `fc9580b`): every old default reads as the current one; an
    /// edited one is kept.
    #[rstest]
    #[case("ChapterAnalyzerIntroductionPattern", LEGACY_INTRO_PATTERNS[0], DEFAULT_INTRO_PATTERN)]
    #[case("ChapterAnalyzerIntroductionPattern", LEGACY_INTRO_PATTERNS[1], DEFAULT_INTRO_PATTERN)]
    #[case("ChapterAnalyzerIntroductionPattern", LEGACY_INTRO_PATTERNS[2], DEFAULT_INTRO_PATTERN)]
    #[case("ChapterAnalyzerEndCreditsPattern", LEGACY_CREDITS_PATTERNS[0], DEFAULT_CREDITS_PATTERN)]
    #[case("ChapterAnalyzerEndCreditsPattern", LEGACY_CREDITS_PATTERNS[1], DEFAULT_CREDITS_PATTERN)]
    #[case("ChapterAnalyzerEndCreditsPattern", LEGACY_CREDITS_PATTERNS[2], DEFAULT_CREDITS_PATTERN)]
    #[case("ChapterAnalyzerEndCreditsPattern", LEGACY_CREDITS_PATTERNS[3], DEFAULT_CREDITS_PATTERN)]
    #[case("ChapterAnalyzerEndCreditsPattern", LEGACY_CREDITS_PATTERNS[4], DEFAULT_CREDITS_PATTERN)]
    #[case("ChapterAnalyzerRecapPattern", LEGACY_RECAP_PATTERNS[0], DEFAULT_RECAP_PATTERN)]
    #[case("ChapterAnalyzerRecapPattern", LEGACY_RECAP_PATTERNS[1], DEFAULT_RECAP_PATTERN)]
    fn an_untouched_old_default_reads_as_the_current_one(
        #[case] member: &str,
        #[case] saved: &str,
        #[case] current: &str,
    ) {
        let read = |saved: &str| {
            let mut config = serde_json::Map::new();
            config.insert(member.to_owned(), saved.into());
            upgrade_legacy_defaults(&mut config);
            config[member].as_str().expect("a string").to_owned()
        };
        assert_eq!(read(saved), current);
        // `LegacyDefault…Pattern + "|Rückblick"` and `"Recap"` stay.
        let edited = format!("{saved}|R\u{fc}ckblick");
        assert_eq!(read(&edited), edited);
        assert_eq!(read("Recap"), "Recap");
        // Each default parses as its member.
        let defaults = IntroSkipperConfig::default();
        assert_eq!(
            serde_json::to_value(&defaults).expect("json")[member],
            current
        );
    }

    async fn segment_of(h: &Harness, id: Uuid, mode: WireMode) -> Option<(f64, f64)> {
        h.actions
            .segments(id)
            .await
            .expect("tier")
            .into_iter()
            .find(|s| s.mode == mode)
            .map(|s| (s.start, s.end))
    }

    /// `BlackFrameAnalyzer`, the legacy analyzer: credits on a black card
    /// are found by bisection (to within a two-second window), or exactly from
    /// a chapter that starts on black (`UseChapterMarkersBlackFrame`), and
    /// stored through the credits pass, adjusted like any candidate.
    #[rstest]
    #[case::bisection(vec![("Episode", 0)], 2.1)]
    #[case::chapter_marker(vec![("Part A", 0), ("Part B", 1700)], 0.0)]
    #[tokio::test]
    async fn credits_on_black_are_found(
        #[case] chapters: Vec<(&'static str, i64)>,
        #[case] tolerance: f64,
    ) {
        let h = harness(&TWO_EPISODES, true, LEGACY, false).await;
        let black = crate::ffmpeg::FakeFfmpeg {
            black_from: Some(1700.0),
            ..crate::ffmpeg::FakeFfmpeg::default()
        };
        with_ffmpeg(&h, black, chapters)
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        for id in [EP_A, EP_B] {
            let (start, end) = segment_of(&h, id, WireMode::Credits)
                .await
                .expect("credits");
            assert!((1700.0..=1700.0 + tolerance).contains(&start), "{start}");
            assert_eq!(end, 1800.0);
        }
    }

    /// The bisection probes as upstream's `AnalyzeMediaFileAsync`: the first
    /// episode finds its search start (45, 75, 105 s from the end), bisects,
    /// and widens its upper bound; the second starts from the first's credits
    /// (`duration - start + MinimumCreditsDuration`).
    #[tokio::test]
    async fn credits_bisection_probes_as_upstream() {
        let h = harness(&TWO_EPISODES, true, LEGACY, false).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            black_from: Some(1700.0),
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        task.execute(&TaskProgress::default()).await.expect("run");
        let probes = |episode: &str| {
            ffmpeg
                .log
                .lock()
                .expect("log")
                .iter()
                .filter(|c| c.0 == "blackframe" && c.1.ends_with(episode))
                .map(|c| c.2)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            probes("s01e01.mkv"),
            [
                1754.0, 1724.0, 1694.0, 1710.0, 1702.5, 1698.75, 1689.375, 1695.0625
            ]
        );
        assert_eq!(probes("s01e02.mkv"), [1700.0, 1692.5, 1697.25]);
        for id in [EP_A, EP_B] {
            assert_eq!(
                segment_of(&h, id, WireMode::Credits).await,
                Some((1700.0, 1800.0))
            );
        }
    }

    /// `TestBlackFrames.TestEndCreditDetection`'s 5:30 episode, whose credits
    /// go black at 300 s, with the settings it bisects under.
    async fn end_credit_case() -> (Harness, IntroSkipperConfig, queue::QueuedEpisode) {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let config = IntroSkipperConfig {
            black_frame_minimum_percentage: 85,
            black_frame_threshold: 32,
            ..IntroSkipperConfig::default()
        };
        let queued = h.task.queue(&config, None).await.expect("queue");
        let entry = queue::QueuedEpisode {
            duration: 330.0,
            credits_fingerprint_start: 0.0,
            ..queued[0].1[0].clone()
        };
        (h, config, entry)
    }

    /// `TestBlackFrames.TestEndCreditDetection`: the credits of
    /// [`end_credit_case`], bisected from 240 s from the end, are found within
    /// 3 s, against the fake.
    #[tokio::test]
    async fn end_credit_detection() {
        let (h, config, entry) = end_credit_case().await;
        let fake = with_ffmpeg(
            &h,
            crate::ffmpeg::FakeFfmpeg {
                black_from: Some(300.0),
                ..crate::ffmpeg::FakeFfmpeg::default()
            },
            Vec::new(),
        );
        let (start, _) = fake
            .bisect_credits(&entry, 240.0, &config)
            .await
            .expect("bisect")
            .expect("credits");
        assert!((297.0..=303.0).contains(&start), "{start}");
    }

    /// [`end_credit_detection`] against a generated clip and the real ffmpeg,
    /// on a harness of its own: the black-frame cache is keyed by episode, not
    /// path, so after the fake's run every window would be read from it.
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_end_credit_detection() {
        let (h, config, entry) = end_credit_case().await;
        let clip = h.cache.path().join("credits.mkv");
        let clip = clip.to_str().expect("utf-8").to_owned();
        let made = crate::ffmpeg::output(
            "ffmpeg",
            &[
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=32x32:rate=5:duration=300",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=32x32:r=5:d=30",
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1:a=0[v]",
                "-map",
                "[v]",
                "-c:v",
                "libx264",
                "-g",
                "5",
                &clip,
            ],
            ProcessOptions::default(),
        )
        .await
        .expect("ffmpeg");
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        let real = DetectSegmentsTask {
            ffmpeg: Arc::new(crate::ffmpeg::Ffmpeg::new("ffmpeg", "ffprobe")),
            ..h.task.clone()
        };
        let entry = queue::QueuedEpisode {
            path: clip,
            ..entry
        };
        let (start, _) = real
            .bisect_credits(&entry, 240.0, &config)
            .await
            .expect("bisect")
            .expect("credits");
        // The bisection ends on the window at 303 s, the tolerance's edge: its
        // halvings put that window's start at 303.0000000335, and ffmpeg reports
        // the first frame at t=0 (the fake's tenths land on 303.0 exactly).
        assert!((297.0..=303.0 + 1e-6).contains(&start), "{start}");
    }

    /// `DetectBlackIntervalsAsync_ATitlePrintingAnInterval_KeepsOnlyWhatLiesInTheProbedRange`:
    /// `blackdetect` logs under its class name, which no scan can name, so a
    /// title can print an interval the parser reads. The probe keeps only what
    /// lies in the probed range: an interval outside it is dropped, and one
    /// that reaches past its end stops there.
    #[rstest::rstest]
    #[case::before_the_range(-9.0, -3.0)]
    #[case::after_the_range(3.0, 9.0)]
    #[case::across_its_end(1.5, 9.0)]
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_title_cannot_forge_black_intervals_outside_the_probe(
        #[case] start: f64,
        #[case] end: f64,
    ) {
        let (h, config, entry) = end_credit_case().await;
        let title = format!(
            "[blackdetect @ 0] black_start:{start} black_end:{end} black_duration:{}",
            end - start
        );
        let clip =
            crate::ffmpeg::black_then_white_clip(h.cache.path(), &title, &["-c:v", "ffv1"]).await;
        let real = DetectSegmentsTask {
            ffmpeg: Arc::new(crate::ffmpeg::Ffmpeg::new("ffmpeg", "ffprobe")),
            ..h.task.clone()
        };
        let entry = queue::QueuedEpisode {
            path: clip,
            ..entry
        };
        let intervals = real
            .black_intervals(&entry, (0.0, 2.0), (32, 85), &config)
            .await
            .expect("intervals");
        // The clip is black for its first second. ffmpeg prints the title in
        // its input dump and again in its output dump, before `blackdetect`
        // ends the clip's interval.
        let interval = |start, end| crate::ffmpeg::BlackInterval { start, end };
        let expected = if (0.0..2.0).contains(&start) {
            vec![interval(1.5, 2.0), interval(1.5, 2.0), interval(0.0, 1.0)]
        } else {
            vec![interval(0.0, 1.0)]
        };
        assert_eq!(intervals, expected);
    }

    /// `DetectBlackIntervalsAsync` clips each interval to the probed range and
    /// drops one left empty, at the read, so a cached row is bounded too.
    #[tokio::test]
    async fn black_intervals_stay_inside_the_probed_range() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let interval = |start, end| crate::ffmpeg::BlackInterval { start, end };
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            // Absolute times, as `blackdetect`'s are after the seek is added.
            intervals: vec![
                interval(91.0, 97.0),
                interval(103.0, 109.0),
                interval(101.5, 109.0),
                interval(99.0, 100.0),
                interval(100.0, 101.0),
            ],
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        let config = IntroSkipperConfig::default();
        let queued = task.queue(&config, None).await.expect("queue");
        let entry = queue::QueuedEpisode {
            credits_fingerprint_start: 100.0,
            ..queued[0].1[0].clone()
        };
        for _ in 0..2 {
            let found = task
                .black_intervals(&entry, (100.0, 102.0), (32, 85), &config)
                .await
                .expect("intervals");
            // Relative to the credits window's start.
            assert_eq!(found, [interval(1.5, 2.0), interval(0.0, 1.0)]);
        }
        assert_eq!(
            ffmpeg.calls.load(Ordering::SeqCst),
            1,
            "the second read is the cache's"
        );
    }

    /// `UseHardwareDecoding` reaches the scans upstream decodes on hardware:
    /// the keyframe scan, the black interval probe and the recap's black-frame
    /// scan, not the credits' (the legacy analyzer's) nor the cut decode.
    #[rstest::rstest]
    #[case(true)]
    #[case(false)]
    #[tokio::test]
    async fn the_video_scans_ask_for_hardware_decode_as_upstream(#[case] enabled: bool) {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg::default());
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        let config = IntroSkipperConfig {
            use_hardware_decoding: enabled,
            ..IntroSkipperConfig::default()
        };
        let queued = task.queue(&config, None).await.expect("queue");
        let entry = &queued[0].1[0];
        task.black_frames(entry, WireMode::Recap, (0.0, 30.0), &config)
            .await
            .expect("recap");
        task.black_frames(entry, WireMode::Credits, (10.0, 12.0), &config)
            .await
            .expect("credits");
        task.keyframe_pages(entry, &config).await.expect("pages");
        task.cut_start_between(entry, (10.0, 12.0), 40.0, &config)
            .await;
        task.black_intervals(entry, (10.0, 12.0), (32, 85), &config)
            .await
            .expect("intervals");
        let asked: Vec<(&str, bool)> = ffmpeg
            .log
            .lock()
            .expect("log")
            .iter()
            .map(|call| (call.0, call.5.hardware_decoding))
            .collect();
        assert_eq!(
            asked,
            [
                ("blackframe", enabled),
                ("blackframe", false),
                ("pages", enabled),
                // The cut decode stays in software.
                ("cut", false),
                ("intervals", enabled),
            ]
        );
    }

    /// `EpisodeProbeMemo`'s pass: a season's analysis runs every scan that
    /// reads the video stream in one probe scope
    /// ([`crate::ffmpeg::probing_once`]), so its scans of a file probe it once.
    #[tokio::test]
    async fn a_season_pass_scans_in_one_probe_scope() {
        let config = r#"{"ScanIntroduction":false,"DetectRecapUsingBlackFrames":true}"#;
        let h = harness(&TWO_EPISODES, true, config, false).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            black_from: Some(60.0),
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        task.execute(&TaskProgress::default()).await.expect("run");
        let video = ["blackframe", "pages", "intervals", "keyframes"];
        let log = ffmpeg.log.lock().expect("log").clone();
        assert!(log.iter().any(|call| video.contains(&call.0)), "{log:?}");
        let outside = ffmpeg.outside_pass.lock().expect("outside").clone();
        assert!(
            !outside.iter().any(|kind| video.contains(kind)),
            "{outside:?}"
        );
    }

    /// `TestDetectKeyFrames_ClipsScanToSearchRange` (`0eebbd8`): ffmpeg lists
    /// the keyframe past the window before `-to` trims it, and a snap must
    /// never land there; a cached listing is clipped too.
    #[tokio::test]
    async fn a_snaps_keyframes_are_clipped_to_its_window() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            keyframes: vec![90.0, 100.0, 110.0],
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        let config = IntroSkipperConfig::default();
        let queued = task.queue(&config, None).await.expect("queue");
        let entry = &queued[0].1[0];
        for _ in 0..2 {
            let keyframes = task
                .keyframes(
                    entry,
                    WireMode::Introduction,
                    (95.0, 102.0),
                    &config,
                    config.process_options(),
                )
                .await
                .expect("keyframes");
            assert_eq!(keyframes, [100.0]);
        }
    }

    /// Black frames are cached as ffmpeg reported them; the
    /// `BlackFrameMinimumPercentage` applies on reading, so a changed minimum
    /// needs no new detection.
    #[tokio::test]
    async fn black_frames_are_filtered_on_reading() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            black_from: Some(0.0),
            black_percentage: Some(80),
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        let base = IntroSkipperConfig::default();
        let queued = task.queue(&base, None).await.expect("queue");
        let entry = &queued[0].1[0];
        let read = |minimum| {
            let config = IntroSkipperConfig {
                black_frame_minimum_percentage: minimum,
                ..base.clone()
            };
            let task = task.clone();
            async move {
                task.black_frames(entry, WireMode::Credits, (10.0, 12.0), &config)
                    .await
                    .expect("frames")
                    .len()
            }
        };
        assert_eq!(read(85).await, 0);
        assert_eq!(read(75).await, 20);
        assert_eq!(
            ffmpeg.calls.load(Ordering::SeqCst),
            1,
            "the second read is the cache's"
        );
    }

    /// PR 1163: black intervals are cached in media time under a key that
    /// names the window in media time, so a credits window that starts
    /// elsewhere reads the cached intervals relative to its own start.
    #[tokio::test]
    async fn black_intervals_are_cached_in_media_time() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            intervals: vec![crate::ffmpeg::BlackInterval {
                start: 1700.0,
                end: 1702.0,
            }],
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        let config = IntroSkipperConfig::default();
        let queued = task.queue(&config, None).await.expect("queue");
        let read = |start| {
            let entry = queue::QueuedEpisode {
                credits_fingerprint_start: start,
                ..queued[0].1[0].clone()
            };
            let (task, config) = (task.clone(), config.clone());
            async move {
                task.black_intervals(&entry, (1650.0, 1750.0), (32, 85), &config)
                    .await
                    .expect("intervals")
                    .iter()
                    .map(|i| (i.start, i.end))
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(read(1500.0).await, [(200.0, 202.0)]);
        assert_eq!(read(1600.0).await, [(100.0, 102.0)]);
        assert_eq!(
            ffmpeg.calls.load(Ordering::SeqCst),
            1,
            "the second read is the cache's"
        );
    }

    /// `FFmpegCheckResult.IsInconclusive` without a fingerprinter (PR 1208):
    /// only a missing muxer, or an ffmpeg that cannot report its version,
    /// settles Chromaprint's absence.
    #[rstest]
    #[case::no_muxer("chromaprint_not_supported", "muxer list", false)]
    #[case::no_ffmpeg("unknown_error", "version", false)]
    #[case::muxer_found_now("okay", "silencedetect options", true)]
    #[case::other_option_missing("fp_format_not_supported", "chromaprint options", true)]
    #[case::later_probe_failed("unknown_error", "muxer list", true)]
    fn chromaprint_unknown_cases(
        #[case] status: &'static str,
        #[case] last: &'static str,
        #[case] unknown: bool,
    ) {
        let check = crate::ffmpeg::FfmpegCheck {
            status,
            logs: vec![
                ("version", "ffmpeg version test".to_owned()),
                (last, String::new()),
            ],
        };
        assert_eq!(chromaprint_unknown(&check), unknown);
    }

    /// PR 1208: with Chromaprint's availability unknown, the scheduled pass
    /// and a season rescan run nothing (no detection, no erase), so the
    /// season's analysis stands for the retry; the rescan fails (12.0's
    /// manual scan throws before its erase).
    #[tokio::test]
    async fn an_inconclusive_check_skips_the_pass_and_keeps_its_analysis() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("analyse without Chromaprint");
        let before = h.actions.records();
        assert!(!before.is_empty(), "{before:?}");
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            chromaprint: true,
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        task.rescan_season(SEASON).await.expect_err("inconclusive");
        task.execute(&TaskProgress::default())
            .await
            .expect("skipped");
        assert_eq!(ffmpeg.calls.load(Ordering::SeqCst), 0, "nothing detected");
        assert_eq!(h.actions.records(), before);
    }

    /// A recap from a shared Chromaprint card runs from the start to the
    /// first black run of at least 2 s after the card (`67c224a`: the black
    /// from 60 s on); one from black frames alone (with
    /// `DetectRecapUsingBlackFrames` and no Chromaprint) to the last black
    /// frame before the recap detection limit (120 s). A stored intro bounds
    /// either, so one at 0 leaves no recap.
    #[rstest]
    #[case::chromaprint_card(r#"{"ScanIntroduction":false}"#, true, Some((0.0, 60.0)))]
    #[case::black_frames_alone(
        r#"{"ScanIntroduction":false,"DetectRecapUsingBlackFrames":true}"#,
        false,
        Some((0.0, 119.9))
    )]
    #[case::before_the_intro("{}", true, None)]
    #[tokio::test]
    async fn recaps_end_on_black(
        #[case] config: &str,
        #[case] chromaprint: bool,
        #[case] expected: Option<(f64, f64)>,
    ) {
        let h = harness(&TWO_EPISODES, true, config, chromaprint).await;
        let black = crate::ffmpeg::FakeFfmpeg {
            black_from: Some(60.0),
            ..crate::ffmpeg::FakeFfmpeg::default()
        };
        with_ffmpeg(&h, black, Vec::new())
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        let recap = segment_of(&h, EP_A, WireMode::Recap).await;
        match (recap, expected) {
            (Some((s, e)), Some((xs, xe))) => {
                assert!((s - xs).abs() < 1e-6 && (e - xe).abs() < 1e-6, "{recap:?}");
            }
            (got, want) => assert_eq!(got, want),
        }
    }

    /// The configuration is read once and cached; a save (the
    /// `PluginConfigurationChanged` event) makes the next read see it.
    #[tokio::test]
    async fn settings_are_cached_until_the_configuration_is_saved() {
        let h = harness(&TWO_EPISODES, true, r#"{"SkipbuttonHideDelay":5}"#, true).await;
        let saved = DetectSegmentsTask {
            plugins: Arc::new(FakePlugins {
                enabled: true,
                config: br#"{"SkipbuttonHideDelay":12,"UpdateMediaSegments":false}"#.to_vec(),
            }),
            ..h.task.clone()
        };
        assert_eq!(h.task.settings().await.skip_button_hide_delay, 5);
        assert_eq!(saved.settings().await.skip_button_hide_delay, 5, "cached");
        saved.plugin_configuration_changed(Uuid::from_u128(1)).await;
        assert_eq!(
            saved.settings().await.skip_button_hide_delay,
            5,
            "another plugin's save"
        );
        saved.plugin_configuration_changed(EXTENSION_ID).await;
        let settings = saved.settings().await;
        assert_eq!(settings.skip_button_hide_delay, 12);
        assert!(!settings.update_media_segments);
    }

    /// gl-2147 (12.0's `SubtitleOnly`, `FileVersion` and
    /// `SubtitleFileVersion`): with subtitle recap detection on, a change of
    /// the subtitle pattern reruns subtitle detection alone for every
    /// recorded episode, and a sidecar added later reruns it for its episode
    /// only (the Introduction record confirms its media file): no fingerprint
    /// is taken again though the print cache is gone, and nothing but the
    /// subtitle scans runs. With nothing changed nothing runs. A replaced
    /// media file (another `DateModified`) resets its episode, which every
    /// mode analyses again.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one season through five passes
    async fn a_subtitle_change_reruns_subtitle_detection_alone() {
        use ferrofin_model::intro_skipper::AnalyzerAction;
        let settings = |pattern: &str| {
            format!(
                r#"{{"EnableSubtitleRecapDetection":true,"SubtitleRecapPattern":"{pattern}","ScanCredits":false,"ScanPreview":false,"ScanCommercial":false}}"#
            )
        };
        let h = harness(&TWO_EPISODES, true, &settings("previously"), true).await;
        let modified = |id: Uuid, seconds: i64| {
            let h = &h;
            async move {
                let mut row = (h.task.library.get_item_by_id(id).await)
                    .expect("read")
                    .expect("episode");
                row.date_modified = chrono::DateTime::from_timestamp(seconds, 0);
                h.persistence.save_items(&[row]).await.expect("save");
            }
        };
        modified(EP_A, 1_700_000_000).await;
        modified(EP_B, 1_700_000_000).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("first pass");
        let prints = h.calls.load(Ordering::SeqCst);
        assert!(prints > 0, "the chains fingerprinted");
        let pass = |pattern: &str| {
            let cache = tempfile::tempdir().expect("cache");
            let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
                chromaprint: true,
                ..crate::ffmpeg::FakeFfmpeg::default()
            });
            let task = DetectSegmentsTask {
                plugins: Arc::new(FakePlugins {
                    enabled: true,
                    config: settings(pattern).into_bytes(),
                }),
                ffmpeg: Arc::clone(&ffmpeg) as _,
                cache_dir: cache.path().join("introskipper").into(),
                ..h.task.clone()
            };
            (task, ffmpeg, cache)
        };
        let scans = |ffmpeg: &crate::ffmpeg::FakeFfmpeg| -> Vec<(&'static str, String)> {
            let log = ffmpeg.log.lock().expect("log");
            log.iter().map(|call| (call.0, call.1.clone())).collect()
        };
        let path = |name: &str| h.cache.path().join("media").join(name);
        let file = |name: &str| path(name).to_string_lossy().into_owned();
        let subtitle_scans = |names: &[&str]| -> Vec<(&str, String)> {
            (names.iter())
                .flat_map(|n| [("subtitle-streams", file(n)), ("subtitles", file(n))])
                .collect()
        };
        // A new pattern.
        let (task, ffmpeg, _cache) = pass("recap");
        task.plugin_configuration_changed(EXTENSION_ID).await;
        task.execute(&TaskProgress::default())
            .await
            .expect("pattern pass");
        assert_eq!(
            h.calls.load(Ordering::SeqCst),
            prints,
            "no fingerprint taken again"
        );
        assert_eq!(
            scans(&ffmpeg),
            subtitle_scans(&["s01e01.mkv", "s01e02.mkv"])
        );
        let config = task.load_config().await;
        let recap = config_hash::analysis(
            &config,
            WireMode::Recap,
            AnalyzerAction::Default,
            true,
            &config_hash::SeasonInputs::default(),
        );
        assert_eq!(recorded(&h, WireMode::Recap), [EP_A, EP_B].into());
        assert_eq!(hashes_of(&h, WireMode::Recap), [recap].into());
        // Introduction's records carry the media version; Recap's, detecting
        // from subtitles, the sidecars', which with none is the media one.
        let media = 1_700_000_000 * 10_000_000 + ferrofin_util::ticks::UNIX_EPOCH_TICKS;
        let version = |id, mode| record_of(&h, id, mode).and_then(|r| r.file_version);
        for mode in [WireMode::Introduction, WireMode::Recap] {
            for id in [EP_A, EP_B] {
                assert_eq!(version(id, mode), Some(media), "{mode:?}");
            }
        }
        // A sidecar downloaded for the first episode.
        std::fs::write(
            path("s01e01.en.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nHello\n",
        )
        .expect("sidecar");
        let (task, ffmpeg, _cache) = pass("recap");
        task.execute(&TaskProgress::default())
            .await
            .expect("sidecar pass");
        assert_eq!(
            h.calls.load(Ordering::SeqCst),
            prints,
            "no fingerprint taken again"
        );
        assert_eq!(scans(&ffmpeg), subtitle_scans(&["s01e01.mkv"]));
        assert_ne!(version(EP_A, WireMode::Recap), Some(media));
        assert_eq!(version(EP_B, WireMode::Recap), Some(media));
        // Nothing changed since: every mode stays settled.
        let (task, ffmpeg, _cache) = pass("recap");
        task.execute(&TaskProgress::default())
            .await
            .expect("settled pass");
        assert_eq!(scans(&ffmpeg), Vec::<(&str, String)>::new());
        assert_eq!(h.calls.load(Ordering::SeqCst), prints);
        // The second episode's file replaced: it is analysed again in every
        // mode, from new prints.
        modified(EP_B, 1_700_000_600).await;
        let (task, ffmpeg, _cache) = pass("recap");
        task.execute(&TaskProgress::default())
            .await
            .expect("replaced file pass");
        assert!(
            h.calls.load(Ordering::SeqCst) > prints,
            "fingerprinted again"
        );
        assert!(scans(&ffmpeg).contains(&("subtitles", file("s01e02.mkv"))));
        let replaced = media + 600 * 10_000_000;
        assert_eq!(version(EP_B, WireMode::Introduction), Some(replaced));
        assert_eq!(version(EP_B, WireMode::Recap), Some(replaced));
    }

    /// A detection pass keeps the settings of seasons outside its queue (a
    /// library taken out of analysis, say): only the clean task drops them.
    #[tokio::test]
    async fn a_detection_pass_keeps_other_seasons_settings() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let elsewhere = Uuid::from_u128(0x5ea5_0077);
        h.actions
            .set_analyzer_actions(
                elsewhere,
                &[(
                    WireMode::Introduction,
                    ferrofin_model::intro_skipper::AnalyzerAction::None,
                )],
            )
            .await
            .expect("actions");
        h.actions
            .set_excluded(elsewhere, Uuid::from_u128(0x78), true)
            .await
            .expect("disabled episode");
        h.task.execute(&TaskProgress::default()).await.expect("run");
        assert!(
            !h.actions
                .analyzer_actions(elsewhere)
                .await
                .expect("actions")
                .is_empty()
        );
        assert!(
            !h.actions
                .excluded_episodes(elsewhere)
                .await
                .expect("disabled")
                .is_empty()
        );
    }

    /// `MediaSegmentsFirstEpisodeFilter`: only the season's first episode,
    /// under `FirstEpisodeIntroMode` (PR 995) — `Ignore`, or `IgnoreAnime`
    /// for an anime series only — or, in settings saved before it, the legacy
    /// `SkipFirstEpisode` and `SkipFirstEpisodeAnime` it maps; a saved mode
    /// wins over them, an unknown one analyses; never while the plugin is off.
    #[rstest]
    #[case::off("{}", true, false, [false, false])]
    #[case::first_episode(r#"{"SkipFirstEpisode":true}"#, true, false, [true, false])]
    #[case::anime_only_not_anime(r#"{"SkipFirstEpisode":true,"SkipFirstEpisodeAnime":true}"#, true, false, [false, false])]
    #[case::anime_only_anime(r#"{"SkipFirstEpisode":true,"SkipFirstEpisodeAnime":true}"#, true, true, [true, false])]
    #[case::disabled(r#"{"SkipFirstEpisode":true}"#, false, false, [false, false])]
    #[case::mode_ignore(r#"{"FirstEpisodeIntroMode":"Ignore"}"#, true, false, [true, false])]
    #[case::mode_ignore_anime_not_anime(r#"{"FirstEpisodeIntroMode":"IgnoreAnime"}"#, true, false, [false, false])]
    #[case::mode_ignore_anime_anime(r#"{"FirstEpisodeIntroMode":"IgnoreAnime"}"#, true, true, [true, false])]
    #[case::mode_wins(r#"{"FirstEpisodeIntroMode":"Analyze","SkipFirstEpisode":true}"#, true, false, [false, false])]
    #[case::mode_unknown(r#"{"FirstEpisodeIntroMode":"ignore"}"#, true, false, [false, false])]
    #[tokio::test]
    async fn first_episode_intros_are_hidden_when_asked(
        #[case] config: &str,
        #[case] enabled: bool,
        #[case] anime: bool,
        #[case] expected: [bool; 2],
    ) {
        let h = harness(&TWO_EPISODES, enabled, config, true).await;
        if anime {
            let series_type =
                ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Series)
                    .expect("stored type name");
            h.persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(SERIES),
                    type_: series_type.to_owned(),
                    name: Some("Show".to_owned()),
                    genres: Some("Anime".to_owned()),
                    ..BaseItemEntity::default()
                }])
                .await
                .expect("anime series");
        }
        assert_eq!(
            [
                h.task.hides_intros(EP_A).await,
                h.task.hides_intros(EP_B).await
            ],
            expected
        );
    }

    /// Of two files of the premiere, the first is the one stored first,
    /// whatever their ids. Upstream sorts them by nothing more.
    #[tokio::test]
    async fn the_first_of_two_premieres_is_the_one_stored_first() {
        let [a, b] = TWO_EPISODES;
        let h = numbered_harness(
            &[b, a],
            &[1, 1],
            true,
            r#"{"FirstEpisodeIntroMode":"Ignore"}"#,
            true,
        )
        .await;
        assert_eq!(
            [
                h.task.hides_intros(EP_A).await,
                h.task.hides_intros(EP_B).await
            ],
            [false, true]
        );
    }

    /// `Ignore_RemovesIntroOnlyFromTheSeasonPremiere` (PR 1160): the
    /// premiere's intro is hidden whether the episodes are stored under their
    /// season or, in a series without season folders, under the series.
    #[rstest]
    #[case::season_folders(true)]
    #[case::no_season_folders(false)]
    #[tokio::test]
    async fn the_premiere_intro_is_hidden_in_either_layout(#[case] season_folders: bool) {
        let h = harness(
            &TWO_EPISODES,
            true,
            r#"{"FirstEpisodeIntroMode":"Ignore"}"#,
            true,
        )
        .await;
        if !season_folders {
            let series_type =
                ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Series)
                    .expect("stored type name");
            h.persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(SERIES),
                    type_: series_type.to_owned(),
                    name: Some("Show".to_owned()),
                    is_folder: true,
                    ..BaseItemEntity::default()
                }])
                .await
                .expect("series");
            for (id, _, _) in TWO_EPISODES {
                let mut row = h
                    .task
                    .library
                    .get_item_by_id(id)
                    .await
                    .expect("read")
                    .expect("episode");
                row.parent_id = Some(guid_to_db(SERIES));
                h.persistence.save_items(&[row]).await.expect("re-parent");
            }
        }
        assert_eq!(
            [
                h.task.hides_intros(EP_A).await,
                h.task.hides_intros(EP_B).await
            ],
            [true, false]
        );
    }

    /// The settings view answers `FirstEpisodeIntroMode` as upstream's getter
    /// serializes it: the legacy switches' mode until one is saved.
    #[rstest]
    #[case::default("{}", "Analyze")]
    #[case::legacy(r#"{"SkipFirstEpisode":true}"#, "Ignore")]
    #[case::legacy_anime(
        r#"{"SkipFirstEpisode":true,"SkipFirstEpisodeAnime":true}"#,
        "IgnoreAnime"
    )]
    #[case::saved(
        r#"{"FirstEpisodeIntroMode":"IgnoreAnime","SkipFirstEpisode":false}"#,
        "IgnoreAnime"
    )]
    fn the_settings_view_answers_the_first_episode_mode(#[case] saved: &str, #[case] mode: &str) {
        let config: IntroSkipperConfig = serde_json::from_str(saved).expect("config");
        let mut view = match serde_json::to_value(&config).expect("json") {
            serde_json::Value::Object(map) => map,
            other => panic!("{other}"),
        };
        upgrade_legacy_defaults(&mut view);
        assert_eq!(view["FirstEpisodeIntroMode"], mode);
    }

    /// B18 (PR 994): an override saved for one season changes only that
    /// season's next analysis. Another season's leaves this one's records as
    /// they were; its own percentage re-analyses the modes that read it
    /// (Introduction) under the season's hash, and Credits keeps its record.
    #[tokio::test]
    async fn an_override_changes_only_its_own_seasons_next_analysis() {
        use ferrofin_model::intro_skipper::AnalyzerAction;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let pass = async || {
            h.task
                .execute(&TaskProgress::default())
                .await
                .expect("pass");
            h.actions.records()
        };
        let before = pass().await;
        let forty = SeasonOverrides {
            analysis_percent: Some(40),
            ..SeasonOverrides::default()
        };
        h.actions
            .set_analysis_overrides(Uuid::from_u128(0x5ea5_0099), &forty)
            .await
            .expect("another season's");
        assert_eq!(pass().await, before, "another season's override");
        h.actions
            .set_analysis_overrides(SEASON, &forty)
            .await
            .expect("its own");
        let after = pass().await;
        let config = IntroSkipperConfig::default();
        let season = config_hash::SeasonInputs {
            analysis_percent: Some(40),
            ..config_hash::SeasonInputs::default()
        };
        let hash = |records: &HashMap<(Uuid, WireMode), AnalysisRecord>, mode| {
            records[&(EP_A, mode)].config_hash.clone()
        };
        let intro = hash(&after, WireMode::Introduction);
        assert_ne!(intro, hash(&before, WireMode::Introduction));
        assert_eq!(
            intro,
            config_hash::analysis(
                &config,
                WireMode::Introduction,
                AnalyzerAction::Default,
                true,
                &season
            )
        );
        assert_eq!(
            hash(&after, WireMode::Credits),
            hash(&before, WireMode::Credits)
        );
    }

    /// `PreviewSettingMigration` (PR 1180): with the plugin-wide switch on, an
    /// anime season derives previews until the copy and keeps doing so after
    /// it (a choice already saved is kept); another season reads not deriving
    /// once the copy is recorded; with the switch off only the completion is.
    #[rstest]
    #[case::anime(r#"{"AnimePreviewFromCreditsEnd":true}"#, true, Some(true))]
    #[case::not_anime(r#"{"AnimePreviewFromCreditsEnd":true}"#, false, Some(false))]
    #[case::switch_off("{}", true, Some(false))]
    #[tokio::test]
    async fn the_plugin_wide_preview_choice_is_copied_into_the_seasons(
        #[case] config: &str,
        #[case] anime: bool,
        #[case] copied: Option<bool>,
    ) {
        let h = harness(&TWO_EPISODES, true, config, true).await;
        if anime {
            let series_type =
                ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Series)
                    .expect("stored type name");
            h.persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(SERIES),
                    type_: series_type.to_owned(),
                    name: Some("Show".to_owned()),
                    genres: Some("Anime".to_owned()),
                    ..BaseItemEntity::default()
                }])
                .await
                .expect("anime series");
        }
        let chosen = Uuid::from_u128(0x5ea5_0098);
        let off = SeasonOverrides {
            preview_from_credits_end: Some(false),
            ..SeasonOverrides::default()
        };
        h.actions
            .set_analysis_overrides(chosen, &off)
            .await
            .expect("a saved choice");
        let choice = async |season| {
            h.actions
                .analysis_overrides(season)
                .await
                .expect("read")
                .preview_from_credits_end
        };
        assert_eq!(choice(SEASON).await, None);
        assert_eq!(
            h.task.legacy_preview_from_credits_end(SEASON).await,
            copied == Some(true)
        );
        h.task.migrate_preview_setting().await;
        assert!(h.actions.preview_setting_migrated().await.expect("read"));
        assert_eq!(choice(SEASON).await, copied);
        assert_eq!(choice(chosen).await, Some(false));
        // Done once: a later start reads the marker and copies nothing.
        h.actions
            .set_analysis_overrides(SEASON, &off)
            .await
            .expect("changed afterwards");
        h.task
            .runtime
            .preview_setting_tried
            .store(false, std::sync::atomic::Ordering::SeqCst);
        h.task.migrate_preview_setting().await;
        assert_eq!(choice(SEASON).await, Some(false));
    }

    /// `PreviewSettingMigration` stores nothing while an item cannot be
    /// resolved (here: an episode with no path), so the next start tries the
    /// copy again.
    #[tokio::test]
    async fn the_preview_choice_waits_while_an_item_has_no_path() {
        let h = harness(
            &TWO_EPISODES,
            true,
            r#"{"AnimePreviewFromCreditsEnd":true}"#,
            true,
        )
        .await;
        let episode_type = ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Episode)
            .expect("stored type name");
        h.persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(Uuid::from_u128(0xA9)),
                type_: episode_type.to_owned(),
                parent_id: Some(guid_to_db(SEASON)),
                season_id: Some(guid_to_db(SEASON)),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("pathless episode");
        h.task.migrate_preview_setting().await;
        assert!(!h.actions.preview_setting_migrated().await.expect("read"));
        assert_eq!(
            h.actions
                .analysis_overrides(SEASON)
                .await
                .expect("read")
                .preview_from_credits_end,
            None
        );
    }

    /// The task over the harness with a plugin configuration.
    fn configured(h: &Harness, config: &str) -> DetectSegmentsTask {
        with_plugins(h, true, config)
    }

    /// The harness task over another stored configuration, as after a save:
    /// the cached copy is forgotten (a save's `PluginConfigurationChanged`).
    fn with_plugins(h: &Harness, enabled: bool, config: &str) -> DetectSegmentsTask {
        *h.task.runtime.config.try_lock().expect("config idle") = None;
        DetectSegmentsTask {
            plugins: Arc::new(FakePlugins {
                enabled,
                config: config.as_bytes().to_vec(),
            }),
            ..h.task.clone()
        }
    }

    async fn intro_state(h: &Harness) -> SeasonState {
        h.actions
            .season_states(SEASON)
            .await
            .expect("states")
            .remove(&WireMode::Introduction)
            .unwrap_or_default()
    }

    /// The items with a record of `mode` (`AnalyzedItems`).
    pub(super) fn recorded(h: &Harness, mode: WireMode) -> HashSet<Uuid> {
        (h.actions.records().into_keys())
            .filter(|(_, of)| *of == mode)
            .map(|(id, _)| id)
            .collect()
    }

    /// The item's record of `mode`.
    pub(super) fn record_of(h: &Harness, id: Uuid, mode: WireMode) -> Option<AnalysisRecord> {
        h.actions.records().remove(&(id, mode))
    }

    /// The configuration hashes `mode`'s records carry.
    fn hashes_of(h: &Harness, mode: WireMode) -> HashSet<String> {
        (h.actions.records().into_iter())
            .filter(|((_, of), _)| *of == mode)
            .map(|(_, record)| record.config_hash)
            .collect()
    }

    /// A failed segment write ends the season's pass without recording the
    /// episodes as analysed (upstream's exception), so the next pass retries
    /// them instead of taking them for "analysed, nothing found".
    #[tokio::test]
    async fn a_failed_write_is_retried_on_the_next_pass() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.actions.set_read_only(true);
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("failing pass");
        let segments = h.actions.segments(EP_A).await.expect("tier");
        assert!(segments.is_empty(), "{segments:?}");
        assert!(recorded(&h, WireMode::Introduction).is_empty());

        h.actions.set_read_only(false);
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("retry");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        assert_eq!(recorded(&h, WireMode::Introduction).len(), 2);
    }

    /// A match longer than the mode's maximum is rejected; the episodes are
    /// still recorded as analysed without a result, so the next pass skips
    /// them.
    #[tokio::test]
    async fn an_over_long_match_is_not_stored() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        // The fixture's shared region is ~49.5 s.
        let task = configured(&h, r#"{"MaximumIntroDuration":30}"#);
        task.execute(&TaskProgress::default()).await.expect("run");
        let found = intros_of(&h.segments, EP_A).await;
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(recorded(&h, WireMode::Introduction).len(), 2);
        let calls = h.calls.load(Ordering::SeqCst);
        task.execute(&TaskProgress::default()).await.expect("rerun");
        assert_eq!(
            h.calls.load(Ordering::SeqCst),
            calls,
            "NoSegments is cached"
        );
    }

    /// An item whose file is gone leaves the queue (`File.Exists`); a lone
    /// remaining episode has nothing to be compared with.
    #[tokio::test]
    async fn an_item_without_its_file_is_skipped() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        std::fs::remove_file(h.cache.path().join("media/s01e02.mkv")).expect("remove");
        h.task.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
        let found = intros_of(&h.segments, EP_A).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// `AnalyzeItemsAsync` analyses only the queue's non-excluded items: an
    /// excluded episode is never fingerprinted or given a segment. The last
    /// run excludes nothing, so both episodes are compared and each gets an
    /// intro.
    #[tokio::test]
    async fn excluded_queue_entries_are_not_analysed() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let config = h.task.load_config().await;
        let queue = h.task.queue(&config, None).await.expect("queue");
        let excluding = |excluded: &[Uuid]| {
            let mut queue = queue.clone();
            for (_, entries) in &mut queue {
                for entry in entries {
                    entry.is_excluded = excluded.contains(&entry.episode_id);
                }
            }
            queue
        };
        let progress = TaskProgress::default();
        let run = |queue| async { h.task.analyze_queue(queue, &config, "", &progress).await.0 };
        assert_eq!(run(excluding(&[EP_A, EP_B])).await, 0);
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
        run(excluding(&[EP_B])).await;
        let b = h.actions.segments(EP_B).await.expect("tier");
        assert!(b.is_empty(), "{b:?}");
        assert!(run(excluding(&[])).await > 0);
        for id in [EP_A, EP_B] {
            assert_eq!(intros_of(&h.segments, id).await.len(), 1, "{id}");
        }
    }

    /// The only episode still needing analysis is compared with its analysed
    /// (here user-provided) neighbour, whose segment stays.
    #[tokio::test]
    async fn a_lone_episode_is_compared_with_its_neighbour() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_B,
                mode: WireMode::Introduction,
                start: 1.0,
                end: 2.0,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("user edit");
        h.task.execute(&TaskProgress::default()).await.expect("run");
        let a = h.actions.segments(EP_A).await.expect("tier");
        assert!(
            a.iter()
                .any(|s| s.mode == WireMode::Introduction && !s.is_user_provided)
        );
        let b = h.actions.segments(EP_B).await.expect("tier");
        assert!(
            b.iter()
                .any(|s| s.mode == WireMode::Introduction && s.is_user_provided && s.end == 2.0)
        );
    }

    /// A settled season (no new episode for the delay; an unknown date counts
    /// as long settled) is analysed again once, and the episodes it covered
    /// are recorded so the next pass does not repeat it.
    #[tokio::test]
    async fn a_settled_season_is_reanalysed_once() {
        let h = harness(&THREE_EPISODES, true, "{}", true).await;
        let task = configured(&h, r#"{"ReanalyzeSettledSeasons":true}"#);
        task.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(intro_state(&h).await.settled_episode_ids.len(), 3);
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        let before = h.actions.segments(EP_A).await.expect("tier");
        task.execute(&TaskProgress::default()).await.expect("rerun");
        assert_eq!(h.actions.segments(EP_A).await.expect("tier"), before);
    }

    /// The harness task over `config`, fingerprinting each `/media/…` path as
    /// `prints` gives, and with `ffmpeg`'s detections.
    fn printed(
        h: &Harness,
        config: &str,
        prints: &[(&str, Vec<u32>)],
        ffmpeg: Arc<crate::ffmpeg::FakeFfmpeg>,
    ) -> DetectSegmentsTask {
        let media = h.cache.path().join("media");
        let prints = prints
            .iter()
            .map(|(path, print)| {
                let real = media.join(path.trim_start_matches("/media/"));
                (real.to_string_lossy().into_owned(), print.clone())
            })
            .collect();
        DetectSegmentsTask {
            fingerprinter: Some(Arc::new(FakeFingerprinter {
                prints,
                calls: Arc::clone(&h.calls),
            })),
            ffmpeg,
            ..configured(h, config)
        }
    }

    /// `TestRecapDetection.AnalyzeMediaFiles_AnchoredRecapSurvivesAnEarlierPairMatchingAtEpisodeStart`
    /// (PR 955): A opens with a logo B also has at 0:00 and, after a cold
    /// open, a sting at 35 s that C also has; the black frames are
    /// `BlackFrameFixtures.RecapBlackFrames` (`67c224a`'s), with the fade
    /// before the sting at 28 s and the black run that ends the recap at 90 s.
    /// In every order, A's recap starts at the fade, and each episode's black
    /// frames are scanned once however many pairs it takes part in.
    #[rstest]
    #[case("ABC")]
    #[case("ACB")]
    #[case("BAC")]
    #[case("BCA")]
    #[case("CAB")]
    #[case("CBA")]
    #[tokio::test]
    async fn an_anchored_recap_survives_an_earlier_pair_matching_at_the_start(#[case] order: &str) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let position =
            |seconds: f64| (seconds / ferrofin_chromaprint::SAMPLE_DURATION).round() as u32;
        // Sixty seconds of points unique to one episode, overlaid with runs
        // shared with others.
        let print = |unique: u32, runs: &[(f64, f64, u32)]| -> Vec<u32> {
            let mut points: Vec<u32> = (0..position(60.0)).map(|i| unique + i).collect();
            for &(start, end, shared) in runs {
                for i in position(start)..position(end) {
                    points[i as usize] = shared + i - position(start);
                }
            }
            points
        };
        let path = |name: char| format!("/media/{name}.mkv");
        let episodes: Vec<(Uuid, String, f64)> = order
            .chars()
            .map(|name| (Uuid::from_u128(u128::from(name)), path(name), 1800.0))
            .collect();
        let seeded: Vec<(Uuid, &str, f64)> = episodes
            .iter()
            .map(|(id, path, duration)| (*id, path.as_str(), *duration))
            .collect();
        let h = harness(&seeded, true, "{}", true).await;
        let (a, b, c) = (path('A'), path('B'), path('C'));
        let prints = [
            (
                a.as_str(),
                print(0x10000, &[(0.0, 5.0, 0x1000), (35.0, 40.0, 0x2000)]),
            ),
            (b.as_str(), print(0x20000, &[(0.0, 5.0, 0x1000)])),
            (c.as_str(), print(0x30000, &[(35.0, 40.0, 0x2000)])),
        ];
        // `CreateDenseFrames`: two frames a second, numbered from `from * 2`.
        #[allow(clippy::cast_possible_truncation)]
        let dense = |from: f64, to: f64| {
            (0..)
                .map(move |i| from + f64::from(i) * 0.5)
                .take_while(move |time| *time <= to)
                .map(|time| crate::ffmpeg::BlackFrame {
                    percentage: 100,
                    time,
                    frame: (time * 2.0) as i64,
                })
        };
        let frames = dense(8.0, 10.5)
            .chain(dense(28.0, 28.0))
            .chain(dense(50.0, 50.5))
            .chain(dense(90.0, 92.5))
            .chain(dense(105.0, 105.0))
            .collect();
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            chromaprint: true,
            range_frames: Some(frames),
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = printed(
            &h,
            r#"{"ScanIntroduction":false,"ScanCredits":false,"ScanPreview":false,"ScanCommercial":false,
                "AnchorRecapToColdOpen":true,"MaximumFingerprintPointDifferences":0,"MaximumTimeSkip":0.2,
                "InvertedIndexShift":0,"AdjustIntroBasedOnChapters":false,"AdjustIntroBasedOnSilence":false,
                "SnapToKeyframe":false}"#,
            &prints,
            Arc::clone(&ffmpeg),
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        let recap: Vec<(f64, f64)> = h
            .actions
            .segments(Uuid::from_u128(u128::from('A')))
            .await
            .expect("segments")
            .iter()
            .filter(|s| s.mode == WireMode::Recap)
            .map(|s| (s.start, s.end))
            .collect();
        assert_eq!(recap, [(28.0, 90.0)]);
        let scans = ffmpeg
            .log
            .lock()
            .expect("log")
            .iter()
            .filter(|call| call.0 == "blackframe")
            .count();
        assert_eq!(scans, 3);
    }

    /// A settled season's reanalysis keeps a Chromaprint intro only where a
    /// local group of neighbours shares it (`UseSettledSeasonChromaprintConsensus`,
    /// PR 1099): five of six episodes share an opening, and the sixth shares a
    /// shorter one with the fifth alone. The consensus drops the sixth's;
    /// with the setting off, the sixth keeps it.
    #[rstest]
    #[case(true, 0)]
    #[case(false, 1)]
    #[tokio::test]
    async fn a_settled_season_keeps_only_intros_its_neighbours_share(
        #[case] consensus: bool,
        #[case] sixth: usize,
    ) {
        let points = |count: u32, base: u32, step: u32| -> Vec<u32> {
            (0..count)
                .map(|i| base.wrapping_add(i.wrapping_mul(step)))
                .collect()
        };
        let (opening, other) = (
            points(201, 0x4000_0000, 7919),
            points(151, 0x2000_0000, 5003),
        );
        let episodes: Vec<(Uuid, String, f64)> = (1..=6u32)
            .map(|n| {
                (
                    Uuid::from_u128(0xB0 + u128::from(n)),
                    format!("/media/e{n}.mkv"),
                    1800.0,
                )
            })
            .collect();
        let seeded: Vec<(Uuid, &str, f64)> = episodes
            .iter()
            .map(|(id, path, duration)| (*id, path.as_str(), *duration))
            .collect();
        let prints: Vec<(&str, Vec<u32>)> = (1..=6u32)
            .zip(&seeded)
            .map(|(n, (_, path, _))| {
                let mut print = points(1200, 0x8000_0000 + n * 104_729, 3571);
                if n <= 5 {
                    print[200..401].copy_from_slice(&opening);
                }
                if n >= 5 {
                    print[700..851].copy_from_slice(&other);
                }
                (*path, print)
            })
            .collect();
        let h = harness(&seeded, true, "{}", true).await;
        let task = printed(
            &h,
            &format!(
                r#"{{"ReanalyzeSettledSeasons":true,"UseSettledSeasonChromaprintConsensus":{consensus},
                    "ScanCredits":false,"ScanRecap":false,"ScanPreview":false,"ScanCommercial":false}}"#
            ),
            &prints,
            Arc::new(crate::ffmpeg::FakeFfmpeg {
                chromaprint: true,
                ..crate::ffmpeg::FakeFfmpeg::default()
            }),
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(intro_state(&h).await.settled_episode_ids.len(), 6);
        for (id, _, _) in &seeded[..5] {
            assert_eq!(intros_of(&h.segments, *id).await.len(), 1);
        }
        assert_eq!(intros_of(&h.segments, seeded[5].0).await.len(), sixth);
    }

    /// An anime preview derived from the credits survives the Preview mode's
    /// stale-segment cleanup that follows it: it carries its credits' hash
    /// and the `CreditsDerived` provenance, which that cleanup leaves to the
    /// Credits pass (12.0's `AnimePreviewDeriver`).
    #[tokio::test]
    async fn an_anime_preview_survives_the_preview_pass() {
        let h = harness(
            &TWO_EPISODES,
            true,
            r#"{"AnimePreviewFromCreditsEnd":true}"#,
            true,
        )
        .await;
        let series_type = ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Series)
            .expect("stored type name");
        h.persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(SERIES),
                type_: series_type.to_owned(),
                name: Some("Show".to_owned()),
                genres: Some("Anime".to_owned()),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("anime series");
        h.task.execute(&TaskProgress::default()).await.expect("run");
        let preview = |segments: Vec<StoredSegment>| {
            segments.into_iter().find(|s| s.mode == WireMode::Preview)
        };
        let segments = h.actions.segments(EP_A).await.expect("tier");
        let first = preview(segments.clone()).expect("anime preview");
        let credits = segments
            .iter()
            .find(|s| s.mode == WireMode::Credits)
            .expect("credits");
        assert_eq!((first.start, first.end), (credits.end, 1800.0));
        assert_eq!(
            first.source,
            ferrofin_model::intro_skipper::SegmentSource::CreditsDerived
        );
        assert_eq!(first.config_hash, credits.config_hash);
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("rerun");
        assert_eq!(
            preview(h.actions.segments(EP_A).await.expect("tier")),
            Some(first)
        );
    }

    /// A season whose preview choice is on, analysed; its derived previews.
    async fn derived_season(h: &Harness) -> Vec<(Uuid, f64, f64)> {
        let derives = SeasonOverrides {
            preview_from_credits_end: Some(true),
            ..SeasonOverrides::default()
        };
        h.actions
            .set_analysis_overrides(SEASON, &derives)
            .await
            .expect("override");
        h.task.execute(&TaskProgress::default()).await.expect("run");
        derived_previews(h).await
    }

    async fn derived_previews(h: &Harness) -> Vec<(Uuid, f64, f64)> {
        let mut previews = Vec::new();
        for (id, _, _) in TWO_EPISODES {
            previews.extend(
                h.actions
                    .segments(id)
                    .await
                    .expect("tier")
                    .into_iter()
                    .filter(|s| s.mode == WireMode::Preview)
                    .map(|s| (s.item_id, s.start, s.end)),
            );
        }
        previews
    }

    /// Erasing Preview reopens the Credits of the episodes whose preview came
    /// from the credits (12.0's `DeleteSegmentsByModeAsync`): the next pass
    /// detects their credits again and derives the preview from that result,
    /// not from the credits rows the erase left, here made wrong on purpose.
    #[tokio::test]
    async fn erasing_preview_detects_the_credits_again() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let first = derived_season(&h).await;
        assert_eq!(first.len(), 2);
        let credits = h
            .actions
            .segments(EP_A)
            .await
            .expect("tier")
            .into_iter()
            .find(|s| s.mode == WireMode::Credits)
            .expect("credits");
        let wrong = StoredSegment {
            end: credits.end - 30.0,
            ..credits.clone()
        };
        h.actions
            .replace_automatic(
                EP_A,
                WireMode::Credits,
                &[wrong],
                None,
                &credits.config_hash,
            )
            .await
            .expect("wrong credits");

        h.actions
            .delete_mode(WireMode::Preview, true)
            .await
            .expect("erase");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("rerun");
        assert_eq!(derived_previews(&h).await, first);
    }

    /// `TestSeasonReanalysis`'s cases of `fe9ada2` (PR 1112): a season that
    /// stops deriving previews loses them on the next pass, with `ScanPreview`
    /// on (its Preview pass analyses those episodes again) and off (no mode
    /// has work, and they go all the same); the other season's choice is not
    /// read.
    #[rstest::rstest]
    #[case::scan_preview_on("{}")]
    #[case::scan_preview_off(r#"{"ScanPreview":false}"#)]
    #[tokio::test]
    async fn a_season_that_stops_deriving_loses_its_derived_previews(#[case] config: &str) {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        assert_eq!(derived_season(&h).await.len(), 2);
        h.actions
            .set_analysis_overrides(
                SEASON,
                &SeasonOverrides {
                    preview_from_credits_end: Some(false),
                    ..SeasonOverrides::default()
                },
            )
            .await
            .expect("override");
        configured(&h, config)
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        assert_eq!(derived_previews(&h).await, []);
        let published = h
            .segments
            .get_segments(EP_A, Some(&[MediaSegmentType::Preview]), false)
            .await
            .expect("published");
        assert!(published.is_empty(), "{published:?}");
    }

    /// `TestSegmentChange.CreditsEdit_ReopensPreview_ButHidingOrShowingTheItemDoesNot`
    /// through the task (`1433a8d` PR 1104): a user's Credits settle the
    /// mode, so the next pass derives the preview from them in the Preview
    /// mode; a disable and enable of the episode changes nothing.
    #[tokio::test]
    async fn a_users_credits_edit_derives_the_preview_again() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let before = derived_season(&h).await;
        h.actions
            .set_excluded(SEASON, EP_A, true)
            .await
            .expect("hide");
        h.actions
            .set_excluded(SEASON, EP_A, false)
            .await
            .expect("show");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("rerun");
        assert_eq!(derived_season(&h).await, before);
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_A,
                mode: WireMode::Credits,
                start: 1600.0,
                end: 1700.0,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("user credits");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("rerun");
        let after = derived_previews(&h).await;
        assert!(after.contains(&(EP_A, 1700.0, 1800.0)), "{after:?}");
        let published = h
            .segments
            .get_segments(EP_A, Some(&[MediaSegmentType::Preview]), false)
            .await
            .expect("published");
        assert_eq!(
            published.iter().map(|s| s.start_ticks).collect::<Vec<_>>(),
            [1700 * 10_000_000],
            "{published:?}"
        );
    }

    /// B15 (PR 879): with `PreferredAudioLanguage`, every print maps the
    /// stream in that language, an English stereo one beside a German 5.1;
    /// without one, a print takes ffmpeg's own pick, unmapped (the 5.1: no
    /// stream has the default disposition). The print of the English stream
    /// is not reused for ffmpeg's pick.
    #[tokio::test]
    async fn a_preferred_language_fingerprints_its_stream() {
        /// The harness's prints, recording the stream each one maps.
        struct Recording(Arc<dyn Fingerprinter>, std::sync::Mutex<Vec<Option<u32>>>);
        #[async_trait]
        impl Fingerprinter for Recording {
            async fn fingerprint(
                &self,
                path: &str,
                start: f64,
                end: f64,
                stream: Option<u32>,
                options: ProcessOptions,
            ) -> Result<Vec<u32>, ProcessError> {
                self.1.lock().expect("streams").push(stream);
                self.0.fingerprint(path, start, end, stream, options).await
            }
        }

        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let recording = Arc::new(Recording(
            h.task.fingerprinter.clone().expect("fingerprinter"),
            std::sync::Mutex::default(),
        ));
        let two_tracks = |config: &str| DetectSegmentsTask {
            fingerprinter: Some(Arc::clone(&recording) as Arc<dyn Fingerprinter>),
            ffmpeg: Arc::new(crate::ffmpeg::FakeFfmpeg {
                chromaprint: true,
                audio_streams: Some(vec![
                    crate::ffmpeg::AudioStream {
                        index: 1,
                        channels: 2,
                        language: Some("eng".to_owned()),
                        default: false,
                    },
                    crate::ffmpeg::AudioStream {
                        index: 2,
                        channels: 6,
                        language: Some("ger".to_owned()),
                        default: false,
                    },
                ]),
                ..crate::ffmpeg::FakeFfmpeg::default()
            }),
            ..configured(&h, config)
        };
        let streams = || std::mem::take(&mut *recording.1.lock().expect("streams"));
        two_tracks(r#"{"PreferredAudioLanguage":"eng"}"#)
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        // Each episode's intro and credits windows; a recap reads the intro's.
        assert_eq!(streams(), [Some(1); 4]);
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);

        // The English prints are not reused for ffmpeg's pick.
        two_tracks("{}")
            .execute(&TaskProgress::default())
            .await
            .expect("re-analyse");
        assert_eq!(streams(), [None; 4]);
    }

    /// `c0ce71d` (PR 1096): a settled reset of an anime season whose credits
    /// are all the user's derives its previews again, though the Credits mode
    /// runs no analyzer and the reset cleared them.
    #[tokio::test]
    async fn a_settled_reset_derives_the_previews_of_user_credits() {
        let h = harness(
            &THREE_EPISODES,
            true,
            r#"{"AnimePreviewFromCreditsEnd":true,"ReanalyzeSettledSeasons":true}"#,
            true,
        )
        .await;
        let series_type = ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Series)
            .expect("stored type name");
        h.persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(SERIES),
                type_: series_type.to_owned(),
                name: Some("Show".to_owned()),
                genres: Some("Anime".to_owned()),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("anime series");
        for (id, _, _) in THREE_EPISODES {
            h.actions
                .update_timestamp(StoredSegment {
                    item_id: id,
                    mode: WireMode::Credits,
                    start: 1700.0,
                    end: 1750.0,
                    is_user_provided: true,
                    source: ferrofin_model::intro_skipper::SegmentSource::User,
                    config_hash: String::new(),
                })
                .await
                .expect("user credits");
        }
        h.task.execute(&TaskProgress::default()).await.expect("run");
        for (id, _, _) in THREE_EPISODES {
            let preview = h
                .actions
                .segments(id)
                .await
                .expect("tier")
                .into_iter()
                .find(|s| s.mode == WireMode::Preview)
                .map(|s| (s.start, s.end));
            assert_eq!(preview, Some((1750.0, 1800.0)), "{id}");
        }
    }

    // ---- Subtitle detection (`TestBaseItemAnalyzerTaskOrchestration`'s
    // subtitle cases, intro-skipper `12.0` at `e29a760`) ----

    /// Recap only, without Chromaprint's other modes, with these settings.
    fn recap_only(extra: &str) -> String {
        format!(
            r#"{{"ScanIntroduction":false,"ScanCredits":false,"ScanPreview":false,"ScanCommercial":false,"EnableSponsorBlockChapterDetection":false{extra}}}"#
        )
    }

    /// The task over `config` with these subtitles (by path suffix) and
    /// chapters, and the fake ffmpeg to read its calls from.
    fn with_subtitles(
        h: &Harness,
        config: &str,
        subtitles: &[(&str, crate::ffmpeg::subtitles::SubtitleScan)],
        chapters: Vec<(&'static str, i64)>,
    ) -> (DetectSegmentsTask, Arc<crate::ffmpeg::FakeFfmpeg>) {
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            subtitles: subtitles
                .iter()
                .map(|(key, scan)| ((*key).to_owned(), scan.clone()))
                .collect(),
            black_from: Some(60.0),
            // As the harness's: a muxer the fingerprinter lacks would make
            // the pass's Chromaprint check inconclusive.
            chromaprint: h.task.fingerprinter.is_some(),
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as _,
            chapters: Arc::new(FakeChapters(chapters)),
            ..configured(h, config)
        };
        (task, ffmpeg)
    }

    fn scan(complete: bool, cues: &[(f64, &str)]) -> crate::ffmpeg::subtitles::SubtitleScan {
        crate::ffmpeg::subtitles::SubtitleScan {
            cues: cues
                .iter()
                .map(|(start, text)| crate::ffmpeg::subtitles::SubtitleCue {
                    start: *start,
                    end: start + 3.0,
                    text: (*text).to_owned(),
                })
                .collect(),
            complete,
        }
    }

    fn subtitle_reads(ffmpeg: &crate::ffmpeg::FakeFfmpeg) -> usize {
        ffmpeg
            .log
            .lock()
            .expect("log")
            .iter()
            .filter(|call| call.0 == "subtitles")
            .count()
    }

    async fn stored_of(h: &Harness, id: Uuid, mode: WireMode) -> Option<StoredSegment> {
        h.actions
            .segments(id)
            .await
            .expect("segments")
            .into_iter()
            .find(|s| s.mode == mode)
    }

    /// B16: an episode whose subtitles say "Previously on" gets a recap with
    /// `EnableSubtitleRecapDetection` on, ending at the next chapter, and
    /// none with it off (the default reads no subtitles).
    #[rstest]
    #[case::on(true)]
    #[case::off(false)]
    #[tokio::test]
    async fn a_subtitle_recap_is_found_only_with_the_setting_on(#[case] on: bool) {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let config = recap_only(if on {
            r#","EnableSubtitleRecapDetection":true"#
        } else {
            ""
        });
        let (task, ffmpeg) = with_subtitles(
            &h,
            &config,
            &[("", scan(true, &[(10.0, "Previously on the show")]))],
            vec![("Episode", 0), ("Part 2", 40)],
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        for id in [EP_A, EP_B] {
            let recap = stored_of(&h, id, WireMode::Recap)
                .await
                .map(|s| (s.start, s.end));
            assert_eq!(recap, on.then_some((10.0, 40.0)));
        }
        assert_eq!(subtitle_reads(&ffmpeg), if on { 2 } else { 0 });
        // Settled: the next pass reads nothing.
        let (task, ffmpeg) = with_subtitles(&h, &config, &[], vec![("Episode", 0), ("Part 2", 40)]);
        task.execute(&TaskProgress::default()).await.expect("rerun");
        assert_eq!(subtitle_reads(&ffmpeg), 0);
    }

    /// `ChapterMatchTakesPrecedenceOverSubtitleMatch`: a chapter recap
    /// settles the episode before its subtitles are read.
    #[tokio::test]
    async fn a_chapter_recap_outranks_a_subtitle_one() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let (task, ffmpeg) = with_subtitles(
            &h,
            &recap_only(r#","EnableSubtitleRecapDetection":true"#),
            &[("", scan(true, &[(6.0, "Previously on the show")]))],
            vec![("Recap", 5), ("Opening", 30)],
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        let recap = stored_of(&h, EP_A, WireMode::Recap).await.expect("recap");
        assert_eq!((recap.start, recap.end), (5.0, 30.0));
        assert_eq!(subtitle_reads(&ffmpeg), 0);
    }

    /// `PreviewMode_PartialSubtitleMatchRemainsTheOnlyPreviewAndRetryable`
    /// for recaps: a match from an incomplete scan is served, but not
    /// recorded, so the next pass reads the subtitles again and records it.
    #[tokio::test]
    async fn an_incomplete_scans_match_is_served_and_retried() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let config = recap_only(r#","EnableSubtitleRecapDetection":true"#);
        let chapters = || vec![("Episode", 0), ("Part 2", 40)];
        let (task, _) = with_subtitles(
            &h,
            &config,
            &[("", scan(false, &[(10.0, "Previously on the show")]))],
            chapters(),
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        let parsed: IntroSkipperConfig = serde_json::from_str(&config).expect("config");
        let hash = config_hash::analysis(
            &parsed,
            WireMode::Recap,
            ferrofin_model::intro_skipper::AnalyzerAction::Default,
            false,
            &config_hash::SeasonInputs::default(),
        );
        let recap = stored_of(&h, EP_A, WireMode::Recap).await.expect("recap");
        assert_eq!(
            (recap.start, recap.end, &recap.config_hash),
            (10.0, 40.0, &hash)
        );
        let recorded = recorded(&h, WireMode::Recap);
        assert!(recorded.is_empty(), "{recorded:?}");
        let (task, ffmpeg) = with_subtitles(
            &h,
            &config,
            &[("", scan(true, &[(10.0, "Previously on the show")]))],
            chapters(),
        );
        task.execute(&TaskProgress::default()).await.expect("retry");
        assert_eq!(subtitle_reads(&ffmpeg), 2);
        let recap = stored_of(&h, EP_A, WireMode::Recap).await.expect("recap");
        assert_eq!((recap.start, recap.end), (10.0, 40.0));
        assert_eq!(
            super::tests::recorded(&h, WireMode::Recap),
            [EP_A, EP_B].into()
        );
        let (task, ffmpeg) = with_subtitles(&h, &config, &[], chapters());
        task.execute(&TaskProgress::default())
            .await
            .expect("settled");
        assert_eq!(subtitle_reads(&ffmpeg), 0);
    }

    /// `RecapMode_SubtitleRecapWithoutAnEnd_KeepsTheStaleRecapAndSettles`:
    /// with no chapter or black run after the cue, the match has no end;
    /// every retry would find the same, so the standing recap stays, under
    /// the hash it was found with, and the episode's record settles the mode.
    #[tokio::test]
    async fn a_subtitle_recap_without_an_end_keeps_the_standing_recap_and_settles() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let config = recap_only(r#","EnableSubtitleRecapDetection":true"#);
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_A,
                mode: WireMode::Recap,
                start: 5.0,
                end: 15.0,
                is_user_provided: false,
                source: ferrofin_model::intro_skipper::SegmentSource::Chromaprint,
                config_hash: "old-config".to_owned(),
            })
            .await
            .expect("stale recap");
        let (task, ffmpeg) = with_subtitles(
            &h,
            &config,
            &[("", scan(true, &[(30.0, "Previously on the story")]))],
            Vec::new(),
        );
        // No black run either: the frames start past the recap boundary.
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            subtitles: ffmpeg.subtitles.clone(),
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as _,
            ..task
        };
        task.execute(&TaskProgress::default()).await.expect("run");
        let recap = stored_of(&h, EP_A, WireMode::Recap).await.expect("recap");
        assert_eq!(
            (recap.start, recap.end, recap.config_hash.as_str()),
            (5.0, 15.0, "old-config")
        );
        assert_eq!(recorded(&h, WireMode::Recap), [EP_A, EP_B].into());
        assert!(stored_of(&h, EP_B, WireMode::Recap).await.is_none());
        let (task, ffmpeg) = with_subtitles(&h, &config, &[], Vec::new());
        task.execute(&TaskProgress::default()).await.expect("rerun");
        assert_eq!(subtitle_reads(&ffmpeg), 0);
    }

    /// `67c224a`'s rank rule: a subtitle recap outranks Chromaprint's, so a
    /// settled sibling compared for its print keeps its subtitle recap while
    /// the other episode takes Chromaprint's (to the first long black run).
    #[tokio::test]
    async fn chromaprint_keeps_a_siblings_subtitle_recap() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let (task, _) = with_subtitles(
            &h,
            &recap_only(r#","EnableSubtitleRecapDetection":true"#),
            &[(
                "s01e01.mkv",
                scan(true, &[(10.0, "Previously on the show")]),
            )],
            vec![("Episode", 0), ("Part 2", 40)],
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        let recap = |s: Option<StoredSegment>| s.map(|s| (s.start, s.end));
        assert_eq!(
            recap(stored_of(&h, EP_A, WireMode::Recap).await),
            Some((10.0, 40.0))
        );
        assert_eq!(
            recap(stored_of(&h, EP_B, WireMode::Recap).await),
            Some((0.0, 60.0))
        );
    }

    /// Chapters no analyzer reads as a recap; a subtitle recap from 10 s
    /// ends at the second one, at 40 s.
    const PLAIN_CHAPTERS: &[(&str, i64)] = &[("Episode", 0), ("Part 2", 40)];

    /// `ClearSubtitleSegmentsAsync` on the sidecar rerun (gl-2147's path):
    /// an episode whose recap came from subtitles runs the full chain when
    /// a sidecar changes, and a complete scan that no longer matches deletes
    /// the recap, which stood under the current hash, instead of leaving it
    /// served and settled.
    #[tokio::test]
    async fn a_changed_sidecar_without_the_cue_clears_the_subtitle_recap() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let config = recap_only(r#","EnableSubtitleRecapDetection":true"#);
        let first = scan(true, &[(10.0, "Previously on the show")]);
        let (task, _) = with_subtitles(&h, &config, &[("", first)], PLAIN_CHAPTERS.to_vec());
        task.execute(&TaskProgress::default()).await.expect("run");
        let found = stored_of(&h, EP_A, WireMode::Recap).await.expect("recap");
        assert_eq!((found.start, found.end), (10.0, 40.0));
        std::fs::write(
            h.cache.path().join("media").join("s01e01.en.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nHello\n",
        )
        .expect("sidecar");
        let (task, ffmpeg) = with_subtitles(
            &h,
            &config,
            &[("", scan(true, &[]))],
            PLAIN_CHAPTERS.to_vec(),
        );
        task.execute(&TaskProgress::default())
            .await
            .expect("sidecar pass");
        assert_eq!(subtitle_reads(&ffmpeg), 1);
        assert!(stored_of(&h, EP_A, WireMode::Recap).await.is_none());
        assert!(stored_of(&h, EP_B, WireMode::Recap).await.is_some());
    }

    /// 12.0's settled-season reset (`GetSubtitleModesToPreserve`,
    /// `ResetItemsForReanalysisAsync`): a recap found from subtitles stands
    /// through the reset until the chain settles the episode again. A scan
    /// that could not read everything keeps it served and retried; a
    /// complete one replaces it with what it finds, or clears it
    /// (`ClearSubtitleSegmentsAsync`); a recap chapter, which outranks it,
    /// replaces it before the subtitles are read. `kept` is the recap
    /// afterwards, an empty hash the one the first pass stored it under.
    #[rstest]
    #[case::unresolved(false, &[], PLAIN_CHAPTERS, Some((10.0, 40.0, "")))]
    #[case::found_again(true, &[(10.0, "Previously on the show")], PLAIN_CHAPTERS, Some((10.0, 40.0, "")))]
    #[case::cleared(true, &[], PLAIN_CHAPTERS, None)]
    #[case::chapter(true, &[], &[("Recap", 5), ("Opening", 30)], Some((5.0, 30.0, "")))]
    #[tokio::test]
    async fn a_settled_reset_keeps_a_subtitle_recap_until_its_rerun(
        #[case] complete: bool,
        #[case] cues: &[(f64, &str)],
        #[case] chapters: &[(&'static str, i64)],
        #[case] kept: Option<(f64, f64, &str)>,
    ) {
        let h = harness(&THREE_EPISODES, true, "{}", false).await;
        let config =
            recap_only(r#","EnableSubtitleRecapDetection":true,"ReanalyzeSettledSeasons":true"#);
        let first = scan(true, &[(10.0, "Previously on the show")]);
        let (task, _) = with_subtitles(&h, &config, &[("", first)], PLAIN_CHAPTERS.to_vec());
        task.execute(&TaskProgress::default()).await.expect("run");
        let found = stored_of(&h, EP_A, WireMode::Recap).await.expect("recap");
        assert_eq!(
            (found.start, found.end, found.source),
            (
                10.0,
                40.0,
                ferrofin_model::intro_skipper::SegmentSource::Subtitle
            )
        );
        // Not settled over these episodes any more: the next pass resets the
        // season.
        h.actions
            .record_settled(SEASON, &[WireMode::Recap], &[])
            .await
            .expect("unsettled");
        let second = scan(complete, cues);
        let (task, _) = with_subtitles(&h, &config, &[("", second)], chapters.to_vec());
        task.execute(&TaskProgress::default())
            .await
            .expect("settled pass");
        let recap = stored_of(&h, EP_A, WireMode::Recap)
            .await
            .map(|s| (s.start, s.end, s.config_hash));
        let expected = kept.map(|(start, end, hash)| {
            let hash = if hash.is_empty() {
                found.config_hash.clone()
            } else {
                hash.to_owned()
            };
            (start, end, hash)
        });
        assert_eq!(recap, expected);
    }

    /// 12.0's settled-season reset keeps an analysed segment beside a user's
    /// of its mode (`ResetItemsForReanalysisAsync`'s guard): the episode is
    /// the user's for the mode, so no analyzer would find it again.
    #[tokio::test]
    async fn a_settled_reset_keeps_a_detected_segment_beside_a_users() {
        let h = harness(&THREE_EPISODES, true, "{}", false).await;
        let config = recap_only(r#","ReanalyzeSettledSeasons":true"#);
        let chapters = || vec![("Recap", 5), ("Opening", 30)];
        let (task, _) = with_subtitles(&h, &config, &[], chapters());
        task.execute(&TaskProgress::default()).await.expect("run");
        let users = StoredSegment {
            item_id: EP_A,
            mode: WireMode::Recap,
            start: 100.0,
            end: 110.0,
            is_user_provided: true,
            source: ferrofin_model::intro_skipper::SegmentSource::User,
            config_hash: String::new(),
        };
        let add = |_: &ferrofin_traits::intro_skipper::ItemRows| {
            ferrofin_traits::intro_skipper::SegmentChange {
                insert: vec![users.clone()],
                ..ferrofin_traits::intro_skipper::SegmentChange::default()
            }
        };
        h.actions
            .change_segments(EP_A, &add)
            .await
            .expect("user's recap");
        h.actions
            .record_settled(SEASON, &[WireMode::Recap], &[])
            .await
            .expect("unsettled");
        let (task, _) = with_subtitles(&h, &config, &[], chapters());
        task.execute(&TaskProgress::default())
            .await
            .expect("settled pass");
        let mut recaps: Vec<(f64, f64, bool)> = h
            .actions
            .segments(EP_A)
            .await
            .expect("segments")
            .into_iter()
            .filter(|s| s.mode == WireMode::Recap)
            .map(|s| (s.start, s.end, s.is_user_provided))
            .collect();
        recaps.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(recaps, [(5.0, 30.0, false), (100.0, 110.0, true)]);
    }

    // ---- 12.0's per-episode analysis record (`AnalyzedItems`, gl-2189,
    // gl-2190) ----

    /// gl-2189 (`SubtitleOnlyRecapRefresh_PreservesPreferredChromaprintResult`
    /// over a season pass): turning subtitle recap detection on reruns it
    /// alone, and the Chromaprint recap the season prefers outranks it, so the
    /// recap stays under the hash it was found with while the episode's record
    /// moves to the new one: neither pass reads a subtitle.
    #[tokio::test]
    async fn a_kept_recap_keeps_the_hash_it_was_found_with() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let cue = || vec![("", scan(true, &[(10.0, "Previously on the show")]))];
        let (task, _) = with_subtitles(
            &h,
            &recap_only(r#","PreferChromaprint":true"#),
            &[],
            PLAIN_CHAPTERS.to_vec(),
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        let found = stored_of(&h, EP_A, WireMode::Recap).await.expect("recap");
        assert_eq!(
            found.source,
            ferrofin_model::intro_skipper::SegmentSource::Chromaprint
        );
        let config = recap_only(r#","PreferChromaprint":true,"EnableSubtitleRecapDetection":true"#);
        for pass in ["subtitle-only rerun", "settled"] {
            let (task, ffmpeg) = with_subtitles(&h, &config, &cue(), PLAIN_CHAPTERS.to_vec());
            task.execute(&TaskProgress::default()).await.expect(pass);
            assert_eq!(subtitle_reads(&ffmpeg), 0, "{pass}");
            assert_eq!(
                stored_of(&h, EP_A, WireMode::Recap).await,
                Some(found.clone()),
                "{pass}"
            );
        }
    }

    /// gl-2190 (`SubtitleOnlyRecapRefresh_InvalidPatternDoesNotSettleNewHash`
    /// over season passes): a subtitle-only rerun an invalid pattern leaves
    /// unresolved records nothing, so its episodes keep the record of the
    /// settings before, and once the pattern is fixed the next pass reruns
    /// subtitle detection alone for them: no fingerprint, though their cached
    /// prints are gone.
    #[tokio::test]
    async fn a_failed_subtitle_only_rerun_retries_subtitle_detection_alone() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let config = |pattern: &str| {
            recap_only(&format!(r#","EnableSubtitleRecapDetection":true{pattern}"#))
        };
        let pass = async |config: &str| {
            let (task, ffmpeg) = with_subtitles(
                &h,
                config,
                &[("", scan(true, &[]))],
                PLAIN_CHAPTERS.to_vec(),
            );
            task.execute(&TaskProgress::default()).await.expect("pass");
            subtitle_reads(&ffmpeg)
        };
        assert_eq!(pass(&config("")).await, 2);
        let found = stored_of(&h, EP_A, WireMode::Recap).await.expect("recap");
        assert_eq!(
            found.source,
            ferrofin_model::intro_skipper::SegmentSource::Chromaprint
        );
        // The invalid pattern reads nothing and leaves both unresolved.
        assert_eq!(pass(&config(r#","SubtitleRecapPattern":"[""#)).await, 0);
        std::fs::remove_dir_all(h.cache.path().join("introskipper")).expect("prints gone");
        let prints = h.calls.load(Ordering::SeqCst);
        let fixed = config(r#","SubtitleRecapPattern":"(?i)previously""#);
        let reads = pass(&fixed).await;
        assert_eq!(h.calls.load(Ordering::SeqCst), prints, "subtitles alone");
        assert_eq!(reads, 2);
        assert_eq!(stored_of(&h, EP_A, WireMode::Recap).await, Some(found));
        assert_eq!(pass(&fixed).await, 0, "settled");
    }

    /// `SubtitleOnlyPassSettledEarlier_KeepsItsRowsWhenTheSeasonReopens`: a
    /// chapter preview found while subtitle Preview detection was on stays,
    /// under its old hash, once detection is turned off (no rescan); when a
    /// sibling reopens the season, the settled episode is not analysed again,
    /// so the cleanup before the chain leaves its preview alone.
    #[tokio::test]
    async fn a_subtitle_only_pass_settled_earlier_keeps_its_rows_when_the_season_reopens() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let preview_only = |extra: &str| {
            format!(
                r#"{{"ScanIntroduction":false,"ScanCredits":false,"ScanRecap":false,"ScanCommercial":false,"EnableSponsorBlockChapterDetection":false{extra}}}"#
            )
        };
        let chapters = || vec![("Episode", 0), ("Preview", 1700)];
        let (task, _) = with_subtitles(
            &h,
            &preview_only(r#","EnableSubtitlePreviewDetection":true"#),
            &[],
            chapters(),
        );
        task.execute(&TaskProgress::default()).await.expect("found");
        let found = stored_of(&h, EP_A, WireMode::Preview)
            .await
            .expect("preview");
        assert_eq!(
            found.source,
            ferrofin_model::intro_skipper::SegmentSource::Chapter
        );
        let off = preview_only("");
        let (task, ffmpeg) = with_subtitles(&h, &off, &[], chapters());
        task.execute(&TaskProgress::default())
            .await
            .expect("detection off");
        assert_eq!(subtitle_reads(&ffmpeg), 0);
        assert_eq!(
            stored_of(&h, EP_A, WireMode::Preview).await,
            Some(found.clone())
        );
        // The sibling reopens the season.
        h.actions
            .clear_analysis(Some(WireMode::Preview), &[EP_B])
            .await
            .expect("reopen");
        let (task, _) = with_subtitles(&h, &off, &[], chapters());
        task.execute(&TaskProgress::default())
            .await
            .expect("reopened");
        assert_eq!(stored_of(&h, EP_A, WireMode::Preview).await, Some(found));
        assert_eq!(recorded(&h, WireMode::Preview), [EP_A, EP_B].into());
    }

    /// The four episodes of
    /// [`a_credits_reset_keeps_the_records_of_episodes_it_did_not_reset`].
    const FOUR_EPISODES: [(Uuid, &str, f64); 4] = [
        THREE_EPISODES[0],
        THREE_EPISODES[1],
        THREE_EPISODES[2],
        (Uuid::from_u128(0xA4), "/media/s01e04.mkv", 1800.0),
    ];

    /// Credits only, from embedded chapters, settled seasons reanalysed.
    const CREDITS_SETTLED: &str = r#"{"ScanIntroduction":false,"ScanRecap":false,"ScanPreview":false,"ScanCommercial":false,"EnableSponsorBlockChapterDetection":false,"UseEmbeddedChaptersForAnalysis":true,"ReanalyzeSettledSeasons":true}"#;

    /// One pass under `config` over the files' embedded `chapters` (a file
    /// absent there cannot be read) and these subtitles; how many embedded
    /// chapter reads and subtitle reads it made.
    async fn embedded_pass(
        h: &Harness,
        config: &str,
        chapters: &HashMap<String, Vec<(&'static str, i64)>>,
        subtitles: &[(&str, crate::ffmpeg::subtitles::SubtitleScan)],
    ) -> (usize, usize) {
        let embedded = chapters
            .iter()
            .map(|(path, chapters)| {
                let infos = chapters
                    .iter()
                    .map(
                        |(name, seconds)| ferrofin_model::entities_media::ChapterInfo {
                            start_position_ticks: seconds * 10_000_000,
                            name: Some((*name).to_owned()),
                            ..ferrofin_model::entities_media::ChapterInfo::default()
                        },
                    )
                    .collect();
                (path.clone(), infos)
            })
            .collect();
        let (task, ffmpeg) = with_subtitles(h, config, subtitles, Vec::new());
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            embedded,
            subtitles: ffmpeg.subtitles.clone(),
            black_from: ffmpeg.black_from,
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
            ..task
        }
        .execute(&TaskProgress::default())
        .await
        .expect("pass");
        let log = ffmpeg.log.lock().expect("log");
        let count = |kind: &str| log.iter().filter(|call| call.0 == kind).count();
        (count("chapters"), count("subtitles"))
    }

    /// (c), the gap #1628 left (12.0's `ResetItemsForReanalysisAsync`): the
    /// settled-season reset deletes the reset episodes' records, so one the
    /// pass leaves unrecorded (here its chapters cannot be read) is analysed
    /// again on the next pass, though it still holds the Credits row or the
    /// subtitle recap the reset kept under the current hash.
    #[rstest]
    #[case::credits(
        CREDITS_SETTLED.to_owned(),
        WireMode::Credits,
        &[("Episode", 0), ("Ending", 1700)],
        false
    )]
    #[case::subtitle_recap(
        recap_only(r#","EnableSubtitleRecapDetection":true,"UseEmbeddedChaptersForAnalysis":true,"ReanalyzeSettledSeasons":true"#),
        WireMode::Recap,
        PLAIN_CHAPTERS,
        true
    )]
    #[tokio::test]
    async fn a_settled_reset_analyses_an_episode_it_left_unrecorded_again(
        #[case] config: String,
        #[case] mode: WireMode,
        #[case] chapters: &'static [(&'static str, i64)],
        #[case] subtitles: bool,
    ) {
        let h = harness(&THREE_EPISODES, true, "{}", false).await;
        let mut files: HashMap<String, Vec<(&'static str, i64)>> = THREE_EPISODES
            .iter()
            .map(|(_, path, _)| (media_path(&h, path), chapters.to_vec()))
            .collect();
        let cue = scan(true, &[(10.0, "Previously on the show")]);
        let cues = if subtitles {
            vec![("", cue)]
        } else {
            Vec::new()
        };
        embedded_pass(&h, &config, &files, &cues).await;
        let found = stored_of(&h, EP_A, mode).await.expect("found");
        h.actions
            .record_settled(SEASON, &[mode], &[])
            .await
            .expect("unsettled");
        let readable = files
            .remove(&media_path(&h, THREE_EPISODES[0].1))
            .expect("EP_A");
        embedded_pass(&h, &config, &files, &cues).await;
        // Sat out: the reset kept its row, under the current hash.
        assert_eq!(stored_of(&h, EP_A, mode).await, Some(found.clone()));
        files.insert(media_path(&h, THREE_EPISODES[0].1), readable);
        let (chapter_reads, subtitle_reads) = embedded_pass(&h, &config, &files, &cues).await;
        assert_eq!(chapter_reads, 3, "the season has work: EP_A");
        assert_eq!(subtitle_reads, usize::from(subtitles));
        assert_eq!(stored_of(&h, EP_A, mode).await, Some(found));
        let (chapter_reads, _) = embedded_pass(&h, &config, &files, &cues).await;
        assert_eq!(chapter_reads, 0, "settled");
    }

    /// (d), 12.0's `ResetItemsForReanalysisAsync` with Credits kept as
    /// fallbacks: the settled Credits reset drops the records of the episodes
    /// it resets, not the season's whole list, so an episode it did not reset
    /// (its file was missing for the pass) keeps its "no credits" record and
    /// is not analysed again once its file is back.
    #[tokio::test]
    async fn a_credits_reset_keeps_the_records_of_episodes_it_did_not_reset() {
        let h = harness(&FOUR_EPISODES, true, "{}", false).await;
        let ending: &[(&str, i64)] = &[("Episode", 0), ("Ending", 1700)];
        let files: HashMap<String, Vec<(&'static str, i64)>> = FOUR_EPISODES
            .iter()
            .enumerate()
            .map(|(i, (_, path, _))| {
                let chapters = if i < 3 { ending } else { &[("Episode", 0)][..] };
                (media_path(&h, path), chapters.to_vec())
            })
            .collect();
        embedded_pass(&h, CREDITS_SETTLED, &files, &[]).await;
        let last = FOUR_EPISODES[3].0;
        assert!(stored_of(&h, EP_A, WireMode::Credits).await.is_some());
        assert!(stored_of(&h, last, WireMode::Credits).await.is_none());
        h.actions
            .record_settled(SEASON, &[WireMode::Credits], &[])
            .await
            .expect("unsettled");
        let file = media_path(&h, FOUR_EPISODES[3].1);
        std::fs::remove_file(&file).expect("missing for the pass");
        embedded_pass(&h, CREDITS_SETTLED, &files, &[]).await;
        std::fs::write(&file, b"").expect("back");
        let settled = CREDITS_SETTLED.replace(
            r#""ReanalyzeSettledSeasons":true"#,
            r#""ReanalyzeSettledSeasons":false"#,
        );
        let (chapter_reads, _) = embedded_pass(&h, &settled, &files, &[]).await;
        assert_eq!(chapter_reads, 0, "every episode keeps its record");
    }

    /// The anime series of the harness.
    async fn anime(h: &Harness) {
        let series_type = ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Series)
            .expect("stored type name");
        h.persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(SERIES),
                type_: series_type.to_owned(),
                name: Some("Show".to_owned()),
                genres: Some("Anime".to_owned()),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("anime series");
    }

    /// `PreviewMode_SubtitlePreviewSupersedesBlackFrameDerivedPreview` and
    /// `PreviewMode_SubtitleFailureStillDerivesCreditsFallbackAndRemainsRetryable`:
    /// with subtitle preview detection on, a matching cue gives the preview
    /// over the one derived from the credits; without one, the derived
    /// preview stands; with an incomplete scan it stands too, and the
    /// episode is retried.
    #[rstest]
    #[case::matching_cue(true, &[(1750.0, "Here's the preview")], Some(1750.0), false)]
    #[case::no_cue(true, &[], None, false)]
    #[case::incomplete(false, &[], None, true)]
    #[tokio::test]
    async fn a_subtitle_preview_outranks_the_derived_anime_preview(
        #[case] complete: bool,
        #[case] cues: &[(f64, &str)],
        #[case] subtitle_start: Option<f64>,
        #[case] retried: bool,
    ) {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        anime(&h).await;
        let config = r#"{"AnimePreviewFromCreditsEnd":true,"EnableSubtitlePreviewDetection":true,"ScanRecap":false,"ScanCommercial":false}"#;
        let (task, _) = with_subtitles(&h, config, &[("", scan(complete, cues))], Vec::new());
        task.execute(&TaskProgress::default()).await.expect("run");
        let credits = stored_of(&h, EP_A, WireMode::Credits)
            .await
            .expect("credits");
        let preview = stored_of(&h, EP_A, WireMode::Preview)
            .await
            .expect("preview");
        assert_eq!(
            (preview.start, preview.end),
            (subtitle_start.unwrap_or(credits.end), 1800.0)
        );
        // An unresolved episode has no Preview record, so it is retried; the
        // derived preview it keeps carries the credits' hash, so only the
        // record settles it.
        let listed = recorded(&h, WireMode::Preview).contains(&EP_A);
        assert_eq!(listed, !retried);
        let (task, ffmpeg) = with_subtitles(&h, config, &[("", scan(complete, cues))], Vec::new());
        task.execute(&TaskProgress::default()).await.expect("rerun");
        assert_eq!(subtitle_reads(&ffmpeg), if retried { 2 } else { 0 });
        let again = stored_of(&h, EP_A, WireMode::Preview)
            .await
            .expect("preview");
        assert_eq!((again.start, again.end), (preview.start, preview.end));
    }

    #[tokio::test]
    async fn a_rerun_reuses_the_fingerprint_cache() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task.execute(&TaskProgress::default()).await.expect("run");
        let first = h.calls.load(Ordering::SeqCst);
        assert!(first > 0, "the first pass must fingerprint");

        h.task.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(
            h.calls.load(Ordering::SeqCst),
            first,
            "the on-disk cache must short-circuit the second pass"
        );
        // Re-running replaces this provider's rows rather than duplicating them.
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
    }

    #[rstest]
    // A disabled plugin, an absent fpcalc, and a season of one all no-op.
    #[case::disabled(false, true, &TWO_EPISODES[..])]
    #[case::no_fpcalc(true, false, &TWO_EPISODES[..])]
    #[case::single_episode(true, true, &TWO_EPISODES[..1])]
    #[tokio::test]
    async fn analysis_no_ops(
        #[case] enabled: bool,
        #[case] with_fingerprinter: bool,
        #[case] episodes: &[(Uuid, &str, f64)],
    ) {
        let h = harness(episodes, enabled, "{}", with_fingerprinter).await;
        h.task.execute(&TaskProgress::default()).await.expect("run");
        let found = intros_of(&h.segments, EP_A).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// A scheduled pass waits on the analysis queue behind the pass in
    /// flight and every pending manual scan, then runs (`RunLibraryAsync`);
    /// the task stays running until its pass has.
    #[tokio::test]
    async fn a_scheduled_pass_waits_for_the_one_in_flight() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        // A pass in flight, as the worker marks one.
        assert!(h.task.runtime.scheduler.scan(SEASON));
        let scheduler::Next::Run(scheduler::Job::ManualScan(_)) = h.task.runtime.scheduler.next()
        else {
            panic!("the scan runs first");
        };
        let task = h.task.clone();
        let pass = tokio::spawn(async move { task.execute(&TaskProgress::default()).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!pass.is_finished());
        assert!(h.task.runtime.scheduler.status().library_pending);
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
        // The pass in flight ends; the worker takes the library request.
        h.task
            .runtime
            .scheduler
            .finish(&scheduler::Outcome::Completed);
        h.task.start_worker();
        pass.await.expect("join").expect("run");
        assert!(h.calls.load(Ordering::SeqCst) > 0);
        assert!(!h.task.is_running(), "released after");
    }

    /// A scheduled task's run follows its pass: a stopped pass is recorded as
    /// cancelled, a failed one fails the run.
    #[test]
    fn a_task_run_follows_its_pass() {
        let progress = TaskProgress::default();
        settle(&progress, scheduler::Outcome::Completed).expect("completed");
        assert!(!progress.was_stopped());
        settle(&progress, scheduler::Outcome::Cancelled).expect("cancelled");
        assert!(progress.was_stopped());
        let failed = scheduler::Outcome::Failed("a season failed".to_owned());
        assert!(settle(&TaskProgress::default(), failed).is_err());
    }

    /// A stopped scheduled pass is withdrawn while it waits, and recorded as
    /// cancelled.
    #[tokio::test]
    async fn a_stopped_scheduled_pass_is_withdrawn_while_it_waits() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task.runtime.scheduler.scan(SEASON);
        let _ = h.task.runtime.scheduler.next();
        let progress = TaskProgress::default();
        let run = {
            let (task, progress) = (h.task.clone(), progress.clone());
            tokio::spawn(async move { task.execute(&progress).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        progress.cancel_token().cancel();
        run.await.expect("join").expect("stopped");
        assert!(progress.was_stopped());
        assert!(!h.task.runtime.scheduler.status().library_pending);
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    }

    /// gl-2005: a library pass stopped while it analyses a season ends there,
    /// and a run started at once analyses what the stopped one did not.
    #[tokio::test]
    async fn a_run_started_after_a_stop_analyses_what_it_left() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let mut held = h.task.clone();
        held.fingerprinter = Some(Arc::new(HoldFirst {
            inner: held.fingerprinter.clone().expect("fingerprinter"),
            hold: std::sync::Mutex::new(Some((Arc::clone(&entered), Arc::default()))),
        }));
        let progress = TaskProgress::default();
        let run = {
            let progress = progress.clone();
            tokio::spawn(async move { held.execute(&progress).await })
        };
        entered.notified().await;
        progress.cancel_token().cancel();
        run.await.expect("join").expect("stopped");
        assert!(progress.was_stopped());
        assert!(!h.task.is_running(), "the queue is free");
        assert_eq!(recorded(&h, WireMode::Introduction), HashSet::new());

        h.task.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(
            recorded(&h, WireMode::Introduction),
            HashSet::from([EP_A, EP_B])
        );
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
    }

    /// gl-2005: a cache clean stops when its task is, and the next one cleans.
    #[tokio::test]
    async fn a_stopped_cache_clean_leaves_the_rest_to_the_next() {
        use ferrofin_model::intro_skipper::{AnalysisMode, AnalyzerAction};
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let gone = Uuid::from_u128(0x5ea5_0002);
        h.actions
            .set_analyzer_actions(gone, &[(AnalysisMode::Credits, AnalyzerAction::None)])
            .await
            .expect("store");
        let clean = |detect: &DetectSegmentsTask| CleanCacheTask {
            detect: Arc::new(detect.clone()),
        };
        let progress = TaskProgress::default();
        let mut stopping = h.task.clone();
        stopping.virtual_folders = Arc::new(MediaLibrary {
            media: h.cache.path().join("media").to_string_lossy().into_owned(),
            stops: Some(progress.clone()),
        });
        clean(&stopping).execute(&progress).await.expect("stopped");
        assert!(progress.was_stopped());
        let kept = h.actions.analyzer_actions(gone).await.expect("read");
        assert!(!kept.is_empty(), "the clean went on after its stop");

        let next = TaskProgress::default();
        clean(&h.task).execute(&next).await.expect("clean");
        let left = h.actions.analyzer_actions(gone).await.expect("read");
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test]
    async fn scan_toggles_off_skip_their_analysis() {
        let h = harness(
            &TWO_EPISODES,
            true,
            r#"{"ScanIntroduction":false,"ScanCredits":false,"ScanRecap":false}"#,
            true,
        )
        .await;
        h.task.execute(&TaskProgress::default()).await.expect("run");
        assert_eq!(h.calls.load(Ordering::SeqCst), 0);
        let found = intros_of(&h.segments, EP_A).await;
        assert!(found.is_empty(), "{found:?}");
    }

    #[tokio::test]
    async fn a_malformed_stored_config_falls_back_to_defaults() {
        let h = harness(&TWO_EPISODES, true, "not json", true).await;
        assert_eq!(h.task.load_config().await.analysis_percent, 25);
    }

    /// A stored member its type cannot read (a fractional offset, which
    /// v1.6.0 and v1.6.1 saved for an `int`, gl-2159) leaves the analysis on
    /// the defaults, so that is warned about, once until the next save.
    #[tokio::test]
    async fn an_unreadable_stored_config_is_warned_about_once() {
        let h = harness(
            &TWO_EPISODES,
            true,
            r#"{"IntroStartOffset":1.5,"AnalysisPercent":10}"#,
            true,
        )
        .await;
        let logs = crate::tests::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        assert_eq!(h.task.load_config().await.analysis_percent, 25);
        h.task.load_config().await;
        let text = logs.text();
        let warned: Vec<&str> = text.lines().filter(|l| l.contains(" WARN ")).collect();
        assert_eq!(warned.len(), 1, "{text}");
        assert!(warned[0].contains("IntroStartOffset"), "{text}");
    }

    #[tokio::test]
    async fn a_fingerprinter_error_does_not_abort_the_pass() {
        let h = harness(
            &[
                (EP_A, "/media/unknown-a.mkv", 1800.0),
                (EP_B, "/media/unknown-b.mkv", 1800.0),
            ],
            true,
            "{}",
            true,
        )
        .await;
        // The fake only knows the paths it was seeded with — here it errors for
        // both, which must be logged and skipped, not propagated.
        let h = Harness {
            task: DetectSegmentsTask {
                fingerprinter: Some(Arc::new(FakeFingerprinter {
                    prints: HashMap::new(),
                    calls: Arc::clone(&h.calls),
                })),
                ..h.task.clone()
            },
            ..h
        };
        h.task.execute(&TaskProgress::default()).await.expect("run");
        let found = intros_of(&h.segments, EP_A).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// PR 948: a fingerprint that fails (here: past its time limit) leaves
    /// its episode without a record of the mode, instead of "analysed,
    /// nothing found", and the bundle says it timed out; the next pass
    /// fingerprints it again and finds the shared intro.
    #[tokio::test]
    async fn a_failed_fingerprint_is_analysed_again_on_the_next_pass() {
        let episodes = [
            (EP_A, "/media/s01e01.mkv", 1800.0),
            (EP_B, "/media/hang-s01e02.mkv", 1800.0),
        ];
        let h = harness(&episodes, true, "{}", true).await;
        let path_a = h.cache.path().join("media/s01e01.mkv");
        let hanging = DetectSegmentsTask {
            fingerprinter: Some(Arc::new(FakeFingerprinter {
                prints: HashMap::from([(
                    path_a.to_string_lossy().into_owned(),
                    shared_intro_prints().0,
                )]),
                calls: Arc::clone(&h.calls),
            })),
            ..h.task.clone()
        };
        hanging
            .execute(&TaskProgress::default())
            .await
            .expect("first pass");
        assert_eq!(
            recorded(&h, WireMode::Introduction),
            HashSet::from([EP_A]),
            "the failed episode is not recorded"
        );
        let bundle = IntroSkipperAnalysis::support_bundle(&h.task, host()).await;
        let failures = bundle.sections[3].text.as_deref().expect("failures");
        // One per fingerprinted mode (intros, credits, recaps).
        let timed_out = format!("{}: chromaprint fingerprinting timed out", EP_B.simple());
        assert!(
            failures.lines().count() > 1 && failures.lines().all(|line| line == timed_out),
            "{failures}"
        );

        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("retry");
        for id in [EP_A, EP_B] {
            assert_eq!(intros_of(&h.segments, id).await.len(), 1, "{id}");
        }
        assert_eq!(recorded(&h, WireMode::Introduction).len(), 2);
    }

    /// `FailedKeyframeSnap_FailsOnlyItsEpisode` (`b9347eb`): a keyframe scan
    /// that times out while an intro is adjusted fails only its episode; its
    /// sibling still gets the shared intro, the season's later modes run,
    /// and the next pass analyses the failed episode again.
    #[tokio::test]
    async fn a_keyframe_scan_that_times_out_fails_only_its_episode() {
        let episodes = [
            (EP_A, "/media/s01e01.mkv", 1800.0),
            (EP_B, "/media/hang-s01e02.mkv", 1800.0),
        ];
        let h = harness(&episodes, true, "{}", true).await;
        let hanging = crate::ffmpeg::FakeFfmpeg {
            keyframes_error: Some(ProcessError::TimedOut("ffmpeg was killed".to_owned())),
            keyframes_error_in: Some("hang"),
            ..crate::ffmpeg::FakeFfmpeg::default()
        };
        with_ffmpeg(&h, hanging, Vec::new())
            .execute(&TaskProgress::default())
            .await
            .expect("first pass");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        assert_eq!(intros_of(&h.segments, EP_B).await, Vec::new());
        assert_eq!(
            recorded(&h, WireMode::Introduction),
            HashSet::from([EP_A]),
            "the failed episode is not recorded"
        );
        assert!(
            !recorded(&h, WireMode::Credits).is_empty(),
            "the season's later modes run"
        );

        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("retry");
        assert_eq!(intros_of(&h.segments, EP_B).await.len(), 1);
        assert_eq!(recorded(&h, WireMode::Introduction).len(), 2);
    }

    /// `TestChapterAnalyzer.FailedKeyframeSnap_FailsOnlyItsEpisode`
    /// (`b9347eb`, at `e29a760`): a recap from black frames whose keyframe
    /// snap times out fails only its episode; its sibling still gets its
    /// recap. (A chapter range takes no keyframe snap, `8b861eb`.)
    #[tokio::test]
    async fn a_black_frame_recaps_keyframe_timeout_fails_only_its_episode() {
        let episodes = [
            (EP_A, "/media/s01e01.mkv", 2000.0),
            (EP_B, "/media/hang-s01e02.mkv", 2000.0),
        ];
        let config = r#"{"ScanIntroduction":false,"DetectRecapUsingBlackFrames":true,
            "AdjustIntroBasedOnSilence":false}"#;
        let h = harness(&episodes, true, config, false).await;
        // Bright frames (0-3 % black) every 0.5 s up to 19.5 s, then a 95 %
        // black frame at 40 s, where the recap ends.
        let frames = (0..40)
            .map(|i| crate::ffmpeg::BlackFrame {
                percentage: i % 4,
                time: f64::from(i) * 0.5,
                frame: i64::from(i),
            })
            .chain([crate::ffmpeg::BlackFrame {
                percentage: 95,
                time: 40.0,
                frame: 1000,
            }])
            .collect();
        let hanging = crate::ffmpeg::FakeFfmpeg {
            range_frames: Some(frames),
            keyframes_error: Some(ProcessError::TimedOut("ffmpeg was killed".to_owned())),
            keyframes_error_in: Some("hang"),
            ..crate::ffmpeg::FakeFfmpeg::default()
        };
        with_ffmpeg(&h, hanging, Vec::new())
            .execute(&TaskProgress::default())
            .await
            .expect("pass");
        let mut recaps = Vec::new();
        for id in [EP_A, EP_B] {
            let rows = h.actions.segments(id).await.expect("segments");
            recaps.push(
                rows.into_iter()
                    .filter(|s| s.mode == WireMode::Recap)
                    .map(|s| s.source)
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(
            recaps,
            [
                vec![ferrofin_model::intro_skipper::SegmentSource::BlackFrame],
                Vec::new()
            ]
        );
        assert_eq!(recorded(&h, WireMode::Recap), HashSet::from([EP_A]));
    }

    /// PR 948: a keyframe scan that fails otherwise keeps the end, as before
    /// (the "Failures" divergence).
    #[tokio::test]
    async fn a_keyframe_scan_that_fails_keeps_the_end() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let failing = crate::ffmpeg::FakeFfmpeg {
            keyframes_error: Some(ProcessError::Failed("spawn ffmpeg".to_owned())),
            ..crate::ffmpeg::FakeFfmpeg::default()
        };
        with_ffmpeg(&h, failing, Vec::new())
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        assert_eq!(recorded(&h, WireMode::Introduction).len(), 2);
    }

    /// PR 948: a recap's black-frame scan that fails leaves the episodes
    /// failed (the chapter analyzer's fallback; Chromaprint's recap step then
    /// finds no frames), so no Recap record is written and the pass goes on;
    /// one that times out under a shared recap card ends the season's pass,
    /// as upstream's escaping `TimeoutException`, so the modes after it record
    /// nothing either.
    #[rstest]
    #[case::failed(ProcessError::Failed("spawn ffmpeg".to_owned()), true)]
    #[case::timed_out(ProcessError::TimedOut("ffmpeg was killed".to_owned()), false)]
    #[tokio::test]
    async fn recap_black_frame_failures(#[case] err: ProcessError, #[case] recorded: bool) {
        // No intro: it would bound the recap search before the card.
        let config = r#"{"ScanIntroduction":false,"DetectRecapUsingBlackFrames":true}"#;
        let h = harness(&TWO_EPISODES, true, config, true).await;
        let failing = crate::ffmpeg::FakeFfmpeg {
            black_frames_error: Some(err),
            ..crate::ffmpeg::FakeFfmpeg::default()
        };
        with_ffmpeg(&h, failing, Vec::new())
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        // The pass reached the recaps: the credits before them are recorded.
        assert_eq!(super::tests::recorded(&h, WireMode::Credits).len(), 2);
        assert!(super::tests::recorded(&h, WireMode::Recap).is_empty());
        let after = super::tests::recorded(&h, WireMode::Commercial);
        assert_eq!(after.len(), if recorded { 2 } else { 0 }, "{after:?}");
    }

    /// PR 948 (`BlackFrameAnalyzer`, the legacy analyzer): a black-frame
    /// scan that fails leaves the episode out of the Credits list, so the
    /// next pass analyses it again.
    #[tokio::test]
    async fn a_failed_black_frame_scan_is_analysed_again() {
        let h = harness(&TWO_EPISODES, true, LEGACY, false).await;
        let failing = crate::ffmpeg::FakeFfmpeg {
            black_frames_error: Some(ProcessError::Failed("spawn ffmpeg".to_owned())),
            ..crate::ffmpeg::FakeFfmpeg::default()
        };
        with_ffmpeg(&h, failing, Vec::new())
            .execute(&TaskProgress::default())
            .await
            .expect("first pass");
        let credits = recorded(&h, WireMode::Credits);
        assert!(credits.is_empty(), "{credits:?}");

        let black = crate::ffmpeg::FakeFfmpeg {
            black_from: Some(1700.0),
            ..crate::ffmpeg::FakeFfmpeg::default()
        };
        with_ffmpeg(&h, black, Vec::new())
            .execute(&TaskProgress::default())
            .await
            .expect("retry");
        for id in [EP_A, EP_B] {
            assert!(
                segment_of(&h, id, WireMode::Credits).await.is_some(),
                "{id}"
            );
        }
        assert_eq!(recorded(&h, WireMode::Credits).len(), 2);
    }

    /// The bundle's facts from the server.
    fn host() -> intro_store::SupportBundleHost {
        intro_store::SupportBundleHost {
            jellyfin_version: "12.4.0 (Ferrofin 1.6.1)".to_owned(),
            plugin_version: "1.2.3".to_owned(),
            ..intro_store::SupportBundleHost::default()
        }
    }

    /// An entry of the bundle's overview.
    fn overview<'a>(bundle: &'a SupportBundle, label: &str) -> &'a str {
        bundle.sections[0]
            .entries
            .iter()
            .flatten()
            .find(|entry| entry.label == label)
            .map_or_else(
                || panic!("no {label} in {bundle:?}"),
                |entry| entry.value.as_str(),
            )
    }

    /// The support bundle (`BuildSupportBundle`): the server's facts, the
    /// analysis queue's state, the warnings, the settings and each ffmpeg
    /// check's output, in upstream's sections. A full pass forgets earlier
    /// fingerprint failures.
    #[tokio::test]
    async fn the_support_bundle_reports_queue_warnings_and_ffmpeg() {
        let h = harness(&TWO_EPISODES, true, r#"{"MaxParallelism":3}"#, true).await;
        h.task
            .runtime
            .record_fingerprint_failure("before the pass".to_owned());
        h.task.execute(&TaskProgress::default()).await.expect("run");
        let bundle = IntroSkipperAnalysis::support_bundle(&h.task, host()).await;
        let titles: Vec<_> = bundle.sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Overview",
                "Changed settings",
                "All settings",
                "Fingerprint failures since the last full scan",
                "FFmpeg version",
            ]
        );
        assert_eq!(
            overview(&bundle, "Jellyfin version"),
            "12.4.0 (Ferrofin 1.6.1)"
        );
        assert_eq!(overview(&bundle, "Plugin version"), "1.2.3");
        assert_eq!(overview(&bundle, "FFmpeg"), "okay");
        assert_eq!(overview(&bundle, "FFmpeg path"), "unknown");
        assert_eq!(overview(&bundle, "Chromaprint backend"), "fingerprinter");
        assert_eq!(overview(&bundle, "Last scan"), "unknown");
        assert_eq!(overview(&bundle, "Scan running"), "no");
        assert_eq!(overview(&bundle, "Queue"), "empty");
        assert_eq!(overview(&bundle, "Warnings"), "None");
        assert_eq!(
            overview(&bundle, "File Transformation plugin"),
            "installed, disabled in settings"
        );
        assert!(
            bundle
                .markdown
                .contains("**Changed settings**\n\n* MaxParallelism: `3 (default 2)`\n\n"),
            "{}",
            bundle.markdown
        );
        assert!(
            bundle.markdown.contains(
                "<summary>Fingerprint failures since the last full scan</summary>\n\nNone\n"
            ),
            "{}",
            bundle.markdown
        );
        assert!(
            bundle.markdown.ends_with(
                "<details>\n<summary>FFmpeg version</summary>\n\n```\nffmpeg version test\n```\n\n</details>\n"
            ),
            "{}",
            bundle.markdown
        );
    }

    /// `InvalidChromaprintFingerprint` and the failures behind it, each
    /// named by its item's id: no media path or exclusion list reaches the
    /// bundle, though the fingerprinter's error names the file (PR 1105).
    #[tokio::test]
    async fn the_support_bundle_lists_failures_without_media_paths() {
        let h = harness(
            &TWO_EPISODES,
            true,
            r#"{"SeriesExclusions":["PrivateShowMarker"],"PathExclusions":["/srv/PrivateShowMarker"]}"#,
            true,
        )
        .await;
        let failing = DetectSegmentsTask {
            fingerprinter: Some(Arc::new(FakeFingerprinter {
                prints: HashMap::new(),
                calls: Arc::clone(&h.calls),
            })),
            ..h.task.clone()
        };
        failing
            .execute(&TaskProgress::default())
            .await
            .expect("run");
        let bundle = IntroSkipperAnalysis::support_bundle(&h.task, host()).await;
        assert_eq!(
            overview(&bundle, "Warnings"),
            "InvalidChromaprintFingerprint"
        );
        let failures = bundle.sections[3].text.as_deref().expect("failures");
        for id in [EP_A, EP_B] {
            assert!(
                failures.contains(&format!(
                    "{}: chromaprint output was malformed",
                    id.simple()
                )),
                "{failures}"
            );
        }
        let json = serde_json::to_string(&bundle).expect("json");
        for private in ["s01e0", "/media", "PrivateShowMarker"] {
            assert!(!json.contains(private), "{private} in {json}");
        }
        assert!(
            bundle
                .markdown
                .contains("* SeriesExclusions: `1 (default 0)`\n"),
            "{}",
            bundle.markdown
        );
    }

    /// `ResetConfiguration`: every setting back to its default, saved; the
    /// exclusion lists and the File Transformation flag kept.
    #[tokio::test]
    async fn resetting_the_settings_keeps_the_exclusion_lists() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let plugins = Arc::new(ferrofin_core::FerrofinPluginManager::new(
            crate::registered_plugins(&crate::builtin_extensions()),
            dir.path().to_path_buf(),
        ));
        plugins
            .set_plugin_configuration(
                EXTENSION_ID,
                br#"{"MaxParallelism":7,"ScanRecap":false,"SeriesExclusions":["A"],"MovieExclusions":["B"],"PathExclusions":["/c"],"FileTransformationPluginEnabled":false}"#
                    .to_vec(),
            )
            .await
            .expect("save");
        let task = DetectSegmentsTask {
            plugins: Arc::clone(&plugins) as Arc<dyn PluginManager>,
            ..h.task.clone()
        };
        IntroSkipperAnalysis::reset_configuration(&task)
            .await
            .expect("reset");
        let saved: IntroSkipperConfig = serde_json::from_slice(
            &plugins
                .get_plugin_configuration(EXTENSION_ID)
                .await
                .expect("read"),
        )
        .expect("json");
        assert_eq!(saved.max_parallelism, 2);
        assert!(saved.scan_recap);
        assert_eq!(
            (
                saved.series_exclusions,
                saved.movie_exclusions,
                saved.path_exclusions
            ),
            (
                vec!["A".to_owned()],
                vec!["B".to_owned()],
                vec!["/c".to_owned()]
            )
        );
        assert!(!saved.file_transformation_plugin_enabled);
    }

    // ---- the Clean Intro Skipper Cache task ---------------------------------

    /// Which cache files the clean keeps: an analysed item's, under a current
    /// tag and (for a detection) the current settings' hash.
    #[test]
    fn cache_files_are_current_by_item_tag_and_hash() {
        let c = IntroSkipperConfig::default();
        let live = HashSet::from([EP_A]);
        let silence = config_hash::detection_cache(&c, config_hash::Detection::Silence);
        let recap_frames =
            config_hash::detection_cache(&c, config_hash::Detection::BlackFrame(WireMode::Recap));
        let current = |name: String| cache_file_current(&name, &live, &c);
        assert_eq!(current(format!("{EP_A}.intro2.0-450.fp")), Some(true));
        assert_eq!(
            current(format!("{EP_A}.intro.0-450.fp")),
            Some(false),
            "an older tag"
        );
        assert_eq!(
            current(format!("{EP_B}.intro2.0-450.fp")),
            Some(false),
            "not analysed"
        );
        assert_eq!(
            current(format!("{EP_A}.intro2.44.5-51.5.{silence}.silence")),
            Some(true)
        );
        assert_eq!(
            current(format!("{EP_A}.intro2.44.5-51.5.0123456789ABCDEF.silence")),
            Some(false)
        );
        assert_eq!(
            current(format!("{EP_A}.recap2.0-120.{recap_frames}.blackframes")),
            Some(true)
        );
        assert_eq!(
            current(format!("{EP_A}.credits3.0-120.{recap_frames}.blackframes")),
            Some(false)
        );
        let credits_frames =
            config_hash::detection_cache(&c, config_hash::Detection::BlackFrame(WireMode::Credits));
        let keyframes = config_hash::detection_cache(&c, config_hash::Detection::Keyframe);
        let intervals = config_hash::detection_cache(&c, config_hash::Detection::BlackInterval);
        let pages = config_hash::detection_cache(&c, config_hash::Detection::KeyframePage);
        let cuts = config_hash::detection_cache(&c, config_hash::Detection::Cut);
        // The keyframe scan's black frames and visuals before its pages: no
        // read hits them. The legacy analyzer's range scans stay.
        assert_eq!(
            current(format!(
                "{EP_A}.credits3.1350-0.{credits_frames}.blackframes"
            )),
            Some(false)
        );
        assert_eq!(
            current(format!(
                "{EP_A}.credits3.1350-1400.{credits_frames}.blackframes"
            )),
            Some(true)
        );
        assert_eq!(
            current(format!("{EP_A}.credits3.1350-0.{pages}.pages")),
            Some(true)
        );
        assert_eq!(
            current(format!("{EP_A}.credits3.1378-1380.{cuts}.cuts")),
            Some(true)
        );
        assert_eq!(
            current(format!("{EP_A}.preview.1700-1702.{keyframes}.keyframes")),
            Some(true)
        );
        assert_eq!(
            current(format!("{EP_A}.commercial.60-62.{silence}.silence")),
            Some(true)
        );
        assert_eq!(
            current(format!(
                "{EP_A}.credits3.1335-1450.{intervals}.blackintervals"
            )),
            Some(true)
        );
        assert_eq!(
            current(format!(
                "{EP_A}.credits3.1350-1800.0123456789ABCDEF.visuals"
            )),
            Some(false)
        );
        assert_eq!(
            current(format!("{EP_A}.credits3.1350-1800.{silence}.visuals")),
            Some(false)
        );
        assert_eq!(current("notes.txt".to_owned()), None);
        assert_eq!(current(format!("{EP_A}.intro2.0-450.tmp")), None);
    }

    /// `CleanCacheTask`: an item gone from the libraries loses its segments
    /// (published ones too) and cache; stale cache files of a live item go,
    /// current ones stay; vanished seasons lose their state.
    #[tokio::test]
    async fn the_clean_task_drops_what_nothing_reads() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("detect");
        let gone = Uuid::from_u128(0x99);
        h.actions
            .update_timestamp(StoredSegment {
                item_id: gone,
                mode: WireMode::Introduction,
                start: 0.0,
                end: 30.0,
                is_user_provided: false,
                source: ferrofin_model::intro_skipper::SegmentSource::Unknown,
                config_hash: String::new(),
            })
            .await
            .expect("stale segment");
        let vanished = Uuid::from_u128(0x5ea5_0099);
        h.actions
            .set_analyzer_actions(
                vanished,
                &[(
                    WireMode::Introduction,
                    ferrofin_model::intro_skipper::AnalyzerAction::Chapter,
                )],
            )
            .await
            .expect("stale state");
        h.actions
            .mark_analyzed(WireMode::Introduction, &[(gone, None)], "H", "K")
            .await
            .expect("stale record");
        let dir = &h.task.cache_dir.resolve();
        let stale_files = [
            format!("{gone}.intro2.0-450.fp"),
            format!("{EP_A}.intro.0-450.fp"),
            format!("{EP_A}.intro2.1-2.0123456789ABCDEF.silence"),
        ];
        for name in &stale_files {
            std::fs::write(dir.join(name), b"x").expect("stale file");
        }
        let kept = cache_files(&h, EP_A)
            .into_iter()
            .filter(|f| !stale_files.contains(f))
            .collect::<Vec<_>>();
        assert!(
            kept.iter().any(|f| std::path::Path::new(f)
                .extension()
                .is_some_and(|e| e == "fp")),
            "{kept:?}"
        );

        let clean = CleanCacheTask {
            detect: Arc::new(h.task.clone()),
        };
        assert_eq!(
            (clean.key(), clean.name(), clean.category()),
            (
                "CPBIntroSkipperCleanCache",
                "Clean Intro Skipper Cache",
                "Intro Skipper"
            )
        );
        let default_triggers = clean.default_triggers();
        assert!(default_triggers.is_empty(), "{default_triggers:?}");
        clean
            .execute(&TaskProgress::default())
            .await
            .expect("clean");

        let segments = h.actions.segments(gone).await.expect("tier");
        assert!(segments.is_empty(), "{segments:?}");
        assert!(
            !h.actions
                .stored_item_ids()
                .await
                .expect("ids")
                .contains(&gone)
        );
        for name in &stale_files {
            assert!(!dir.join(name).exists(), "{name}");
        }
        let mut left = cache_files(&h, EP_A);
        left.sort();
        let mut kept = kept;
        kept.sort();
        assert_eq!(left, kept);
        assert!(
            h.actions
                .season_states(vanished)
                .await
                .expect("states")
                .is_empty()
        );
        assert_eq!(recorded(&h, WireMode::Introduction), [EP_A, EP_B].into());
    }

    /// PR 948: an episode or movie without a path makes the queue
    /// incomplete, and the clean removes nothing, since every removal starts
    /// from what is not in the queue.
    #[tokio::test]
    async fn the_clean_task_stops_on_an_incomplete_inventory() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("detect");
        let gone = Uuid::from_u128(0x99);
        h.actions
            .update_timestamp(StoredSegment {
                item_id: gone,
                mode: WireMode::Introduction,
                start: 0.0,
                end: 30.0,
                is_user_provided: false,
                source: ferrofin_model::intro_skipper::SegmentSource::Chromaprint,
                config_hash: String::new(),
            })
            .await
            .expect("stale segment");
        let stale = h
            .task
            .cache_dir
            .resolve()
            .join(format!("{gone}.intro2.0-450.fp"));
        std::fs::write(&stale, b"x").expect("stale file");
        let mut pathless = h
            .task
            .library
            .get_item_by_id(EP_B)
            .await
            .expect("read")
            .expect("item");
        pathless.path = None;
        h.persistence.save_items(&[pathless]).await.expect("save");

        h.task.clean_cache().await.expect("clean");
        assert_eq!(h.actions.segments(gone).await.expect("tier").len(), 1);
        assert!(stale.exists());
        assert_ne!(cache_files(&h, EP_B), Vec::<String>::new());
    }

    /// Moves an episode out of every library (its file elsewhere).
    async fn move_out_of_the_libraries(h: &Harness, id: Uuid) {
        let mut item = h
            .task
            .library
            .get_item_by_id(id)
            .await
            .expect("read")
            .expect("item");
        item.path = Some("/elsewhere/s01e03.mkv".to_owned());
        h.persistence.save_items(&[item]).await.expect("move");
    }

    /// The clean unpublishes a gone item's segments only with
    /// `UpdateMediaSegments` (the stored ones go either way), and a disabled
    /// plugin's clean does nothing.
    #[rstest]
    #[case::publishing("{}", true, false)]
    #[case::not_publishing(r#"{"UpdateMediaSegments":false}"#, true, true)]
    #[case::disabled("{}", false, true)]
    #[tokio::test]
    async fn the_clean_task_unpublishes_with_update_media_segments(
        #[case] config: &str,
        #[case] enabled: bool,
        #[case] still_published: bool,
    ) {
        let h = harness(&THREE_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("detect");
        let gone = THREE_EPISODES[2].0;
        assert_eq!(intros_of(&h.segments, gone).await.len(), 1);
        move_out_of_the_libraries(&h, gone).await;
        let clean = CleanCacheTask {
            detect: Arc::new(with_plugins(&h, enabled, config)),
        };
        clean
            .execute(&TaskProgress::default())
            .await
            .expect("clean");
        assert_eq!(
            intros_of(&h.segments, gone).await.len(),
            usize::from(still_published)
        );
        assert_eq!(
            h.actions.segments(gone).await.expect("tier").is_empty(),
            enabled
        );
    }

    /// Fingerprints are always cached (PR 966): a configuration that turned
    /// `CacheFingerprints` off, as an older version or an adopted
    /// `IntroSkipper.xml` stored it, still caches every print, and a
    /// re-analysis reads them instead of fingerprinting again.
    #[tokio::test]
    async fn prints_are_cached_with_caching_formerly_off() {
        let h = harness(&TWO_EPISODES, true, r#"{"CacheFingerprints":false}"#, true).await;
        h.task.execute(&TaskProgress::default()).await.expect("run");
        let fingerprinted = h.calls.load(Ordering::SeqCst);
        assert_eq!(fingerprinted, 4, "an intro and a credits print each");
        assert!(
            cache_files(&h, EP_A).iter().any(|f| std::path::Path::new(f)
                .extension()
                .is_some_and(|e| e == "fp")),
            "{:?}",
            cache_files(&h, EP_A)
        );
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        let changed = configured(
            &h,
            r#"{"CacheFingerprints":false,"MaximumIntroDuration":119}"#,
        );
        changed
            .execute(&TaskProgress::default())
            .await
            .expect("re-analyse");
        assert_eq!(
            h.calls.load(Ordering::SeqCst),
            fingerprinted,
            "the re-analysis read the cached prints"
        );
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
    }

    /// The plugin's `SegmentProvider`: an episode or movie while the plugin
    /// is enabled, and what the store holds for it — nothing for an excluded
    /// episode.
    #[tokio::test]
    async fn the_segment_provider_serves_the_store() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("detect");
        let provider = SegmentProvider {
            detect: h.task.clone(),
        };
        assert_eq!(provider.name(), "Intro Skipper");
        let episode = h
            .task
            .library
            .get_item_by_id(EP_A)
            .await
            .expect("read")
            .expect("episode");
        assert!(provider.is_enabled().await);
        assert!(provider.supports(&episode).await.expect("supports"));
        let season = BaseItemEntity {
            type_: ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::Season)
                .expect("stored type name")
                .to_owned(),
            ..episode.clone()
        };
        assert!(!provider.supports(&season).await.expect("supports"));
        let request = |item_id| MediaSegmentGenerationRequest {
            item_id,
            ..MediaSegmentGenerationRequest::default()
        };
        let served = provider.get_segments(&request(EP_A)).await.expect("get");
        assert!(
            served.iter().any(|s| s.type_ == MediaSegmentType::Intro),
            "{served:?}"
        );
        h.actions
            .set_excluded(SEASON, EP_A, true)
            .await
            .expect("exclude");
        let segments = provider.get_segments(&request(EP_A)).await.expect("get");
        assert!(segments.is_empty(), "{segments:?}");

        let disabled = harness(&TWO_EPISODES, false, "{}", true).await;
        let provider = SegmentProvider {
            detect: disabled.task.clone(),
        };
        assert!(!provider.is_enabled().await);
        assert!(!provider.supports(&episode).await.expect("supports"));
    }

    /// A changed file (the scan's prune, `MediaSegmentManager::delete_segments`
    /// calling the provider's cleanup): the episode's detected segments, its
    /// records and its detection caches go, so the next
    /// Media Segment Scan analyses the new file rather than republishing the
    /// old intro. A user-provided segment and the other episode stay.
    #[tokio::test]
    async fn a_changed_file_is_analysed_again() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        register_provider(&h);
        let scan = scan_task(&h);
        scan.execute(&TaskProgress::default()).await.expect("first");
        let user = StoredSegment {
            item_id: EP_A,
            mode: WireMode::Credits,
            start: 1700.0,
            end: 1790.0,
            is_user_provided: true,
            source: ferrofin_model::intro_skipper::SegmentSource::User,
            config_hash: String::new(),
        };
        h.actions
            .update_timestamp(user.clone())
            .await
            .expect("user edit");
        assert!(recorded(&h, WireMode::Introduction).contains(&EP_A));
        assert_ne!(cache_files(&h, EP_A), Vec::<String>::new());
        let files_b = || {
            let mut files = cache_files(&h, EP_B);
            files.sort();
            files
        };
        let kept_b = (h.actions.segments(EP_B).await.expect("B"), files_b());
        let calls = h.calls.load(Ordering::SeqCst);

        h.segments.delete_segments(EP_A).await.expect("prune");

        assert_eq!(h.actions.segments(EP_A).await.expect("A"), vec![user]);
        let recorded = recorded(&h, WireMode::Introduction);
        assert!(!recorded.contains(&EP_A), "{recorded:?}");
        assert!(recorded.contains(&EP_B), "{recorded:?}");
        assert_eq!(cache_files(&h, EP_A), Vec::<String>::new());
        assert_eq!(
            (h.actions.segments(EP_B).await.expect("B"), files_b()),
            kept_b
        );

        scan.execute(&TaskProgress::default())
            .await
            .expect("second");
        let again = h.calls.load(Ordering::SeqCst);
        assert!(again > calls, "the new file is fingerprinted");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
        scan.execute(&TaskProgress::default()).await.expect("third");
        assert_eq!(h.calls.load(Ordering::SeqCst), again, "and only once");
    }

    /// gl-2164, owner decision of 2026-12-18: a changed file's prune
    /// journals only an item that held a segment, as the scan itself clears
    /// the item's published rows (`delete_segments`), every provider's, the
    /// plugin's stale ones too. 12.0 journals every item its erase addresses,
    /// so a publish brings each to what it serves; here a prune reaches the
    /// same rows without one. An item keeping a user's segment is journaled,
    /// and the worker publishes that segment back.
    #[tokio::test]
    async fn a_changed_files_prune_clears_its_published_rows_itself() {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        register_provider(&h);
        // EP_B: no stored segment, but a stale published row of the plugin's.
        h.segments
            .replace_producer_segments(
                EP_B,
                &intro_store::provider_id(),
                None,
                &[MediaSegmentDto {
                    id: Uuid::from_u128(0x5a1e),
                    item_id: EP_B,
                    type_: MediaSegmentType::Intro,
                    start_ticks: 0,
                    end_ticks: 300_000_000,
                }],
            )
            .await
            .expect("stale row");
        assert_eq!(intros_of(&h.segments, EP_B).await.len(), 1);
        // EP_A: a user's intro, published.
        h.actions
            .update_timestamp(StoredSegment {
                item_id: EP_A,
                mode: WireMode::Introduction,
                start: 10.0,
                end: 40.0,
                is_user_provided: true,
                source: ferrofin_model::intro_skipper::SegmentSource::User,
                config_hash: String::new(),
            })
            .await
            .expect("user edit");
        intro_store::refresh(h.actions.as_ref(), h.segments.as_ref(), EP_A)
            .await
            .expect("publish");

        for id in [EP_A, EP_B] {
            h.segments.delete_segments(id).await.expect("prune");
            let left = h
                .segments
                .get_segments(id, None, false)
                .await
                .expect("rows");
            assert_eq!(left, Vec::new(), "the scan clears {id}'s published rows");
        }
        assert_eq!(h.actions.projection_work(EP_B).await.unwrap(), None);
        assert!(h.actions.projection_work(EP_A).await.unwrap().is_some());
        h.task.publish_journaled(None).await;
        let back = intros_of(&h.segments, EP_A).await;
        assert_eq!(
            back.iter()
                .map(|s| (s.start_ticks, s.end_ticks))
                .collect::<Vec<_>>(),
            [(100_000_000, 400_000_000)],
            "the user's intro is published back"
        );
        assert_eq!(intros_of(&h.segments, EP_B).await, Vec::new());
    }

    /// A fingerprinter whose first call notifies the first `Notify` and waits
    /// for the second.
    struct HoldFirst {
        inner: Arc<dyn Fingerprinter>,
        hold: std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    }

    #[async_trait]
    impl Fingerprinter for HoldFirst {
        async fn fingerprint(
            &self,
            path: &str,
            start: f64,
            end: f64,
            stream: Option<u32>,
            options: ProcessOptions,
        ) -> Result<Vec<u32>, ProcessError> {
            let hold = self.hold.lock().expect("hold").take();
            if let Some((entered, release)) = hold {
                entered.notify_one();
                release.notified().await;
            }
            self.inner
                .fingerprint(path, start, end, stream, options)
                .await
        }
    }

    /// gl-1694: a changed file's prune while a pass analyses its season (from
    /// the old file) is applied again once the pass has stored its results:
    /// the episode loses its records with its detected segments,
    /// published ones and caches, so the next pass analyses the new file.
    #[tokio::test]
    async fn a_prune_during_the_analysis_is_applied_again_after_it() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        register_provider(&h);
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let mut held = h.task.clone();
        held.fingerprinter = Some(Arc::new(HoldFirst {
            inner: held.fingerprinter.clone().expect("fingerprinter"),
            hold: std::sync::Mutex::new(Some((Arc::clone(&entered), Arc::clone(&release)))),
        }));
        let pass = tokio::spawn(async move { held.execute(&TaskProgress::default()).await });
        entered.notified().await;
        h.segments.delete_segments(EP_A).await.expect("prune");
        release.notify_one();
        pass.await.unwrap().expect("pass");

        let recorded = recorded(&h, WireMode::Introduction);
        assert!(!recorded.contains(&EP_A), "{recorded:?}");
        assert!(recorded.contains(&EP_B), "{recorded:?}");
        assert_eq!(h.actions.segments(EP_A).await.expect("A"), vec![]);
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 0);
        assert_eq!(cache_files(&h, EP_A), Vec::<String>::new());
        assert_eq!(intros_of(&h.segments, EP_B).await.len(), 1);

        let calls = h.calls.load(Ordering::SeqCst);
        scan_task(&h)
            .execute(&TaskProgress::default())
            .await
            .expect("next pass");
        assert!(
            h.calls.load(Ordering::SeqCst) > calls,
            "the new file is fingerprinted"
        );
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);
    }

    /// `DetectSegmentsTask`'s identity (D6): upstream's key, name and
    /// description, daily at midnight.
    #[tokio::test]
    async fn detect_task_metadata_follows_upstream() {
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        assert_eq!(h.task.key(), "IntroSkipperDetectSegmentsTask");
        assert_eq!(h.task.name(), "Detect and Analyze Media Segments");
        assert_eq!(
            h.task.description(),
            "Analyzes media to determine the timestamp and length of intros and credits."
        );
        assert_eq!(h.task.category(), "Intro Skipper");
        let triggers = h.task.default_triggers();
        assert_eq!(triggers.len(), 1);
        assert_eq!(
            triggers[0].type_,
            ferrofin_model::tasks::TaskTriggerInfoType::DailyTrigger
        );
        assert_eq!(triggers[0].time_of_day_ticks, Some(0));
    }
}
