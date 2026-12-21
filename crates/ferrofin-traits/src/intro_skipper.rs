//! The Intro Skipper's own store — the seam between the plugin's routes, the
//! detection task and the plugin's segment tier.
//!
//! Port of the plugin's database API (intro-skipper `db09359`, `Plugin.cs`):
//! per-season analyzer actions (`SetAnalyzerActionAsync` /
//! `GetAllAnalyzerActionsAsync`), detected and user-provided segments
//! (12.0's plural `ReplaceAutoSegmentsAsync`, `GetSegmentsAsync`,
//! `DeleteTimestamp(s)Async`) with 12.0's provenance and tombstones
//! (`1390a29`), and episodes excluded from
//! media-segment output (`DbDisabledEpisode`). Segments
//! reach Jellyfin's `MediaSegments` only through [`refresh`], the port of the
//! plugin's `SegmentProvider` + `MediaSegmentRefreshService`. The trait is
//! object-safe and carries a `_assert_object_safe_*` assertion.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;
use ferrofin_model::intro_skipper::{
    AnalysisMode, AnalyzerAction, SegmentSource, SupportBundle, SupportBundleEntry,
    SupportBundleSection,
};
use ferrofin_model::media_segments::{MediaSegmentDto, MediaSegmentType};
use ferrofin_model::tasks::TaskInfo;
use uuid::Uuid;

use crate::error::ServiceError;
use crate::media_segments::MediaSegmentManager;

pub mod editing;
pub use editing::{
    EditOutcome, EditPlan, EditorSegment, ImageSegment, ItemRows, PublishedDelete, SegmentChange,
    SegmentEdit, plan_edit, segment_id, ticks,
};

/// The plugin's name (`Plugin.ProviderName`), from which Jellyfin derives its
/// media-segment provider id.
pub const PROVIDER_NAME: &str = "Intro Skipper";

/// Two segment bounds closer than this (seconds) are the same bound
/// (`Plugin.SegmentComparisonEpsilon`).
pub const SEGMENT_COMPARISON_EPSILON: f64 = 0.001;

/// The plugin's media-segment provider id: Jellyfin's
/// `MediaSegmentManager.GetProviderId(name)` — the lowercased name's .NET
/// `GetMD5`, `"N"` format (`b0338b450421c081992860f1d02f261f`).
#[must_use]
pub fn provider_id() -> String {
    ferrofin_common::extensions::get_md5(&PROVIDER_NAME.to_lowercase())
        .simple()
        .to_string()
}

/// One row of the plugin's segment tier (`DbSegment`).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSegment {
    /// The episode or movie.
    pub item_id: Uuid,
    /// The analysis mode it was detected or entered for.
    pub mode: AnalysisMode,
    /// Start, in seconds.
    pub start: f64,
    /// End, in seconds.
    pub end: f64,
    /// Entered by a user (never overwritten by analysis).
    pub is_user_provided: bool,
    /// Where it came from (`DbSegment.Source`): its analyzer,
    /// [`SegmentSource::User`] for a user's, [`SegmentSource::Unknown`] for an
    /// analysed one stored before provenance was.
    pub source: SegmentSource,
    /// The configuration hash the analysis ran under (empty for user input).
    pub config_hash: String,
}

/// One mode's state for a season (`DbSeasonState`): which episodes were
/// analysed, and under what, is each episode's [`AnalysisRecord`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeasonState {
    /// The season's analyzer action for the mode.
    pub action: AnalyzerAction,
    /// The episodes the last settled-season reanalysis covered.
    pub settled_episode_ids: HashSet<Uuid>,
}

/// One item's analysis record of a mode (12.0's `AnalysisRecord`, a
/// `DbAnalyzedItem` row): the item was analysed for the mode, with or without
/// a result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnalysisRecord {
    /// The configuration hash it was analysed under.
    pub config_hash: String,
    /// The file version it was analysed at (`RecordedFileVersion`): its media
    /// file's, or while the mode detected from subtitles its sidecars' (which
    /// carries the media file's); `None` makes no claim about the file.
    pub file_version: Option<i64>,
    /// The keep hash it was written or last confirmed under
    /// (`ConfigHasher.Keep`): `None` until a pass writes or confirms one, or
    /// after a restore re-armed it; empty once a re-check request found it
    /// `None`.
    pub keep_hash: Option<String>,
}

/// Records a pass found settled under another keep hash, or none, and that
/// take `keep_hash` (12.0's `KeepConfirmation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepConfirmation {
    /// Their mode.
    pub mode: AnalysisMode,
    /// The configuration hash they were judged under: a record rewritten
    /// since keeps its own keep hash.
    pub config_hash: String,
    /// The keep hash they take.
    pub keep_hash: String,
    /// Their items.
    pub item_ids: Vec<Uuid>,
}

/// A season's analysis overrides (`DbSeasonAnalysisOverride`, PR 994, PR 995,
/// PR 1180). A `None` inherits the plugin-wide setting, except
/// `preview_from_credits_end`: `None` only for a season with no stored choice
/// before the preview-setting migration ran, so the removed plugin-wide
/// `AnimePreviewFromCreditsEnd` still decides it; after the migration an
/// unset choice reads as `Some(false)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeasonOverrides {
    /// `AnalysisPercent` for the season.
    pub analysis_percent: Option<i32>,
    /// `AnalysisLengthLimit` (minutes) for the season.
    pub analysis_length_limit: Option<i32>,
    /// Whether the season derives a Preview from the end of its credits.
    pub preview_from_credits_end: Option<bool>,
    /// Whether analysis found recurring short tails after the season's
    /// credits (advice for the dashboard; never changes the choice).
    pub preview_from_credits_end_recommended: bool,
    /// `EnableSubtitleRecapDetection` for the season.
    pub subtitle_recap_detection: Option<bool>,
    /// `EnableSubtitlePreviewDetection` for the season.
    pub subtitle_preview_detection: Option<bool>,
}

/// What an analysis write did ([`IntroSkipperStore::replace_automatic`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Replaced {
    /// The writer's segments written or kept: 0 for a write refused whole
    /// or one a higher-ranked segment blocks.
    pub written: usize,
    /// Whether the item's served segments changed, so it is published again.
    pub changed: bool,
}

/// One item's journaled publishing work (12.0's `DbProjectionQueueItem` with
/// its `DbProjectionExternalOperation`s): its published segments are behind
/// what the store serves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectionWork {
    /// The marker's version, which every change to publish raises.
    pub version: i64,
    /// The failed attempts since the item was last published.
    pub attempts: i64,
    /// When the next attempt is due, in Unix milliseconds; `None`: now.
    pub next_attempt: Option<i64>,
    /// The last failure.
    pub failure: Option<String>,
    /// The journaled deletes of published segments, in the order journaled.
    pub deletes: Vec<PublishedDelete>,
    /// Every journaled delete read, one that could not be read included,
    /// by its journal id: what publishing the item retires.
    pub operations: Vec<i64>,
}

/// Why an analysed segment is refused (12.0's `AutoSegmentRejection`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rejection {
    /// It lies within a range a user deleted ([`within_deleted_range`]).
    Tombstone,
    /// It overlaps a user's segment of its mode.
    UserSegment,
    /// Credits over an introduction.
    Introduction,
}

/// How far past either end of a deleted automatic segment an analysed one
/// may reach and still be that segment found again: 3 seconds
/// (`AutoSegmentAdmissionPolicy.TombstoneToleranceTicks`). One reaching
/// further is new evidence, such as a correction of a segment deleted for
/// being too short, and is stored.
pub const TOMBSTONE_TOLERANCE: f64 = 3.0;

/// `AutoSegmentAdmissionPolicy`'s tombstone rule: an analysed `candidate`
/// lies within a range a user deleted — it overlaps a tombstone of its item
/// and mode (touching ends do not) and reaches no more than
/// [`TOMBSTONE_TOLERANCE`] past either of its ends. A user's segment is never
/// refused.
#[must_use]
pub fn within_deleted_range(tombstones: &[StoredSegment], candidate: &StoredSegment) -> bool {
    !candidate.is_user_provided
        && tombstones.iter().any(|t| {
            t.item_id == candidate.item_id
                && t.mode == candidate.mode
                && candidate.start < t.end
                && t.start < candidate.end
                && t.start - candidate.start <= TOMBSTONE_TOLERANCE
                && candidate.end - t.end <= TOMBSTONE_TOLERANCE
        })
}

/// 12.0's `SourceRank`: in Recap and Preview a chapter outranks a subtitle,
/// a subtitle every other analyzer, and those a preview derived from the
/// credits; in the other modes every source ranks the same.
fn source_rank(mode: AnalysisMode, source: SegmentSource) -> u8 {
    if !matches!(mode, AnalysisMode::Recap | AnalysisMode::Preview) {
        return 1;
    }
    match source {
        SegmentSource::Chapter => 3,
        SegmentSource::Subtitle => 2,
        SegmentSource::CreditsDerived => 0,
        _ => 1,
    }
}

/// Whether an automatic segment is `mode`'s pass's to judge stale or
/// re-stamp: a preview derived from the credits carries the credits' hash, so
/// the Credits pass owns it and the Preview pass leaves it alone (12.0's
/// `CleanStaleAutomaticSegmentsAsync` and `UpgradeAnalysisHashAsync`).
#[must_use]
pub fn belongs_to_pass(mode: AnalysisMode, segment: &StoredSegment) -> bool {
    if segment.source == SegmentSource::CreditsDerived {
        mode == AnalysisMode::Credits
    } else {
        segment.mode == mode
    }
}

/// `AutoSegmentAdmissionPolicy.Check`: why the item's `rows` refuse an
/// analysed `candidate`, checked in this order — it lies within a range a user
/// deleted ([`within_deleted_range`]), it overlaps a user's segment of its
/// mode, or it is credits overlapping an introduction (whoever entered it).
/// Touching ends do not overlap. Automatic rows of its mode never refuse it:
/// the write replaces them.
fn rejection(rows: &ItemRows, candidate: &StoredSegment) -> Option<Rejection> {
    let overlaps = |s: &StoredSegment| candidate.start < s.end && s.start < candidate.end;
    if within_deleted_range(&rows.tombstones, candidate) {
        Some(Rejection::Tombstone)
    } else if rows
        .segments
        .iter()
        .any(|s| s.mode == candidate.mode && s.is_user_provided && overlaps(s))
    {
        Some(Rejection::UserSegment)
    } else if candidate.mode == AnalysisMode::Credits
        && rows
            .segments
            .iter()
            .any(|s| s.mode == AnalysisMode::Introduction && overlaps(s))
    {
        Some(Rejection::Introduction)
    } else {
        None
    }
}

/// 12.0's `ReplaceAutoSegmentsCoreAsync` (`1390a29`), worked out against the
/// item's `rows`: the change that makes the automatic segments of `mode` the
/// admitted part of `segments`, under `config_hash`, and what it did.
///
/// `writer` is the writing analyzer's source, which each segment takes;
/// `None` for the credits pass's write, whose segments keep their own. In
/// Recap and Preview a chapter outranks a subtitle, a subtitle the other
/// analyzers, and those a preview derived from the credits; in the other
/// modes every source ranks the same. While a higher-ranked automatic
/// segment stands under `config_hash` or none (a derived preview, which
/// carries the credits' hash, compares sources alone), the write changes
/// nothing.
///
/// Each segment, by start, is refused where the admission policy says so
/// (`AutoSegmentAdmissionPolicy`: within a range a user deleted, over a
/// user's segment of its mode, or credits over an introduction) or its range
/// is not one (a negative start, an end not after it); a repeat of an
/// earlier one is dropped. A write whose segments were all refused leaves the
/// standing rows. Otherwise every other automatic segment of the mode goes,
/// except one on an accepted range, which stays and takes the writer's
/// source and hash; an empty write clears only the writer's rank, so a chapter
/// analyzer finding nothing keeps the derived preview. A user's segments and
/// the tombstones are never touched.
#[must_use]
pub fn plan_automatic(
    rows: &ItemRows,
    mode: AnalysisMode,
    segments: &[StoredSegment],
    writer: Option<SegmentSource>,
    config_hash: &str,
) -> (SegmentChange, Replaced) {
    let standing: Vec<&StoredSegment> = rows
        .segments
        .iter()
        .filter(|s| s.mode == mode && !s.is_user_provided)
        .collect();
    // A null writer ranks with the analyzers.
    let rank = writer.map_or(1, |w| source_rank(mode, w));
    if standing.iter().any(|s| {
        source_rank(mode, s.source) > rank
            && (writer == Some(SegmentSource::CreditsDerived)
                || s.config_hash.is_empty()
                || s.config_hash == config_hash)
    }) {
        return (SegmentChange::default(), Replaced::default());
    }
    let mut ordered: Vec<&StoredSegment> = segments.iter().collect();
    ordered.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut accepted: Vec<StoredSegment> = Vec::new();
    let mut rejected = false;
    for segment in ordered {
        let candidate = StoredSegment {
            mode,
            is_user_provided: false,
            source: writer.unwrap_or(segment.source),
            config_hash: config_hash.to_owned(),
            ..segment.clone()
        };
        let range =
            candidate.start >= 0.0 && candidate.end.is_finite() && candidate.end > candidate.start;
        if !range || rejection(rows, &candidate).is_some() {
            rejected = true;
            continue;
        }
        if !accepted.iter().any(|a| same_range(a, &candidate)) {
            accepted.push(candidate);
        }
    }
    // Each refusal is a user's intent or the credits rule, not evidence the
    // standing rows went stale (the stale cleanup's job).
    if accepted.is_empty() && rejected {
        return (SegmentChange::default(), Replaced::default());
    }
    let replaced = standing
        .into_iter()
        .filter(|s| !segments.is_empty() || source_rank(mode, s.source) == rank);
    let mut change = SegmentChange::default();
    let (mut kept, mut removed) = (0, false);
    for row in replaced {
        if let Some(i) = accepted.iter().position(|a| same_range(a, row)) {
            let taken = StoredSegment {
                source: accepted.remove(i).source,
                config_hash: config_hash.to_owned(),
                ..row.clone()
            };
            kept += 1;
            if taken != *row {
                change.remove.push(row.clone());
                change.insert.push(taken);
            }
        } else {
            change.remove.push(row.clone());
            removed = true;
        }
    }
    let replaced = Replaced {
        written: kept + accepted.len(),
        changed: removed || !accepted.is_empty(),
    };
    change.insert.extend(accepted);
    // Journaled only when what is served changed: a kept row's new source or
    // hash is not published.
    change.republish = replaced.changed;
    (change, replaced)
}

/// `Segment.Valid`: a positive end after the start. Analysis never stores
/// any other, and reads skip one stored by an older release.
#[must_use]
pub fn is_valid(start: f64, end: f64) -> bool {
    end > 0.0 && end > start
}

/// `Plugin.GetTimestampsAsync`: per mode, the earliest-starting valid
/// ([`is_valid`]) segment.
#[must_use]
pub fn timestamps(segments: &[StoredSegment]) -> HashMap<AnalysisMode, StoredSegment> {
    let mut by_mode: HashMap<AnalysisMode, StoredSegment> = HashMap::new();
    for segment in segments.iter().filter(|s| is_valid(s.start, s.end)) {
        by_mode
            .entry(segment.mode)
            .and_modify(|kept| {
                if segment.start < kept.start {
                    *kept = segment.clone();
                }
            })
            .or_insert_with(|| segment.clone());
    }
    by_mode
}

/// The media-segment type a mode publishes as (`SegmentProvider._segmentMappings`).
#[must_use]
pub fn segment_type(mode: AnalysisMode) -> Option<MediaSegmentType> {
    match mode {
        AnalysisMode::Introduction => Some(MediaSegmentType::Intro),
        AnalysisMode::Credits => Some(MediaSegmentType::Outro),
        AnalysisMode::Preview => Some(MediaSegmentType::Preview),
        AnalysisMode::Recap => Some(MediaSegmentType::Recap),
        AnalysisMode::Commercial => Some(MediaSegmentType::Commercial),
        AnalysisMode::Unrecognized(_) => None,
    }
}

/// The mode a media-segment type was entered as (`Plugin.MapSegmentTypeToMode`).
#[must_use]
pub fn segment_mode(kind: MediaSegmentType) -> Option<AnalysisMode> {
    match kind {
        MediaSegmentType::Intro => Some(AnalysisMode::Introduction),
        MediaSegmentType::Outro => Some(AnalysisMode::Credits),
        MediaSegmentType::Preview => Some(AnalysisMode::Preview),
        MediaSegmentType::Recap => Some(AnalysisMode::Recap),
        MediaSegmentType::Commercial => Some(AnalysisMode::Commercial),
        MediaSegmentType::Unknown | MediaSegmentType::Unrecognized(_) => None,
    }
}

/// 12.0's `SegmentDtoFactory.CreateAsync`: in start order, every valid
/// ([`is_valid`]) segment as a media segment under its [`segment_id`], the id
/// the editor routes show it by.
#[must_use]
pub fn published(item_id: Uuid, segments: &[StoredSegment]) -> Vec<MediaSegmentDto> {
    let mut ordered: Vec<&StoredSegment> = segments.iter().collect();
    ordered.sort_by(|a, b| a.start.total_cmp(&b.start));
    ordered
        .into_iter()
        .filter_map(|segment| {
            let kind = segment_type(segment.mode)?;
            is_valid(segment.start, segment.end).then(|| MediaSegmentDto {
                id: segment_id(segment),
                item_id,
                type_: kind,
                start_ticks: ticks(segment.start),
                end_ticks: ticks(segment.end),
            })
        })
        .collect()
}

/// `MediaSegmentRefreshService.RefreshAsync` with 12.0's projection
/// (`SegmentChange.ProjectItemAsync`, `MediaSegmentMirror.ApplyAsync`):
/// applies the item's journaled deletes of published segments
/// ([`IntroSkipperStore::projection_work`]), then replaces the plugin's
/// published segments of `item_id` with what the store serves
/// ([`IntroSkipperStore::segments_unless_excluded`]: only the user-provided
/// ones of a disabled item), then retires the work it read
/// ([`IntroSkipperStore::complete_projection`]). Upstream's
/// `RunSegmentPluginProviders(overwrite)` deletes every provider's rows of
/// the item and re-runs the external providers; Ferrofin's other segment
/// writers (WASM plugins) manage their own rows, so only the plugin's rows
/// are replaced, with one `replace_producer_segments` call: the real manager
/// runs it as one transaction (upstream's delete and inserts are separate),
/// so a failure part-way keeps the previous rows. Two refreshes of one item
/// run one at a time (12.0's `StripedAsyncLock`, 32 stripes), so a slower one
/// cannot publish what it read before the other's change.
///
/// `true` when the item's work is done; `false` when newer work was
/// journaled meanwhile, so the item is still behind (12.0's `Pending`).
///
/// # Errors
/// A store or media-segment failure. A failure with work journaled is
/// recorded on it, to be tried again after a backoff
/// ([`IntroSkipperStore::record_projection_failure`]).
pub async fn refresh(
    store: &dyn IntroSkipperStore,
    media_segments: &dyn MediaSegmentManager,
    item_id: Uuid,
) -> Result<bool, ServiceError> {
    static STRIPES: [tokio::sync::Mutex<()>; 32] =
        [const { tokio::sync::Mutex::const_new(()) }; 32];
    #[allow(clippy::cast_possible_truncation)]
    let _stripe = STRIPES[item_id.as_u128() as usize % STRIPES.len()]
        .lock()
        .await;
    let work = store.projection_work(item_id).await?;
    let published = async {
        for delete in work.iter().flat_map(|w| &w.deletes) {
            unpublish(media_segments, item_id, delete).await?;
        }
        let segments = store.segments_unless_excluded(item_id).await?;
        media_segments
            .replace_producer_segments(
                item_id,
                &provider_id(),
                None,
                &published(item_id, &segments),
            )
            .await
    }
    .await;
    let Some(work) = work else {
        return published.map(|()| true);
    };
    match published {
        Ok(()) => {
            store
                .complete_projection(item_id, work.version, &work.operations)
                .await
        }
        Err(err) => {
            let next = now_ms().saturating_add(projection_backoff(work.attempts + 1));
            let failure = sanitized(&err.to_string());
            if let Err(record) = store
                .record_projection_failure(item_id, work.version, next, &failure)
                .await
            {
                tracing::warn!(%record, %item_id, "intro skipper: could not record a failed publish; it is tried again");
            }
            Err(err)
        }
    }
}

/// `MediaSegmentMirror.ApplyAsync`'s delete of one journaled published
/// segment (`DeleteValidatedSegmentAsync`): the item's segment under the id,
/// only while it still has the recorded type and bounds. One rewritten under
/// the id since is left (deleting it would remove what no one approved), and
/// that, like one already gone, counts as done, or the item would never be
/// published again.
async fn unpublish(
    media_segments: &dyn MediaSegmentManager,
    item_id: Uuid,
    delete: &PublishedDelete,
) -> Result<(), ServiceError> {
    let found = media_segments
        .get_segments(item_id, None, false)
        .await?
        .into_iter()
        .find(|s| s.id == delete.id);
    match found {
        Some(s)
            if s.type_ == delete.kind
                && s.start_ticks == delete.start
                && s.end_ticks == delete.end =>
        {
            media_segments.delete_segment(delete.id).await
        }
        Some(_) => {
            tracing::warn!(segment_id = %delete.id, %item_id, "intro skipper: a journaled delete of a published segment was dropped: the segment no longer matches");
            Ok(())
        }
        None => Ok(()),
    }
}

/// The wait before the next attempt after `attempts` failed ones
/// (`SegmentChange`'s backoff): 5 seconds doubled per earlier failure, at
/// most an hour, in milliseconds.
#[must_use]
pub fn projection_backoff(attempts: i64) -> i64 {
    const BASE_MS: i64 = 5_000;
    const MAX_MS: i64 = 3_600_000;
    let doublings = u32::try_from((attempts - 1).clamp(0, 10)).unwrap_or(0);
    (BASE_MS << doublings).min(MAX_MS)
}

/// Now, in Unix milliseconds: the clock of the journal's attempt times.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `SegmentChange.Sanitize`: a failure on one line, at most 1024 characters.
fn sanitized(failure: &str) -> String {
    failure
        .replace(['\r', '\n'], " ")
        .trim()
        .chars()
        .take(1024)
        .collect()
}

/// `MediaSegmentRefreshService.RemoveIntroSkipperSegmentsAsync`: drops the
/// plugin's published segments of `item_id`. (Upstream deletes every
/// provider's rows and re-runs the others; Ferrofin has no other segment
/// provider to re-run, so only the plugin's rows go.)
///
/// # Errors
/// A media-segment failure.
pub async fn remove_published(
    media_segments: &dyn MediaSegmentManager,
    item_id: Uuid,
) -> Result<(), ServiceError> {
    media_segments
        .delete_provider_segments(item_id, &provider_id(), None)
        .await
}

/// Persists the plugin's per-season and per-item state.
#[async_trait]
pub trait IntroSkipperStore: Send + Sync {
    /// The season's stored actions; a mode with none is absent (the caller
    /// treats it as [`AnalyzerAction::Default`], as upstream does).
    async fn analyzer_actions(
        &self,
        season_id: Uuid,
    ) -> Result<HashMap<AnalysisMode, AnalyzerAction>, ServiceError>;

    /// Stores `actions` for the season, replacing each named mode's action and
    /// leaving the others as they are (`SetAnalyzerActionAsync`).
    async fn set_analyzer_actions(
        &self,
        season_id: Uuid,
        actions: &[(AnalysisMode, AnalyzerAction)],
    ) -> Result<(), ServiceError>;

    /// Drops the season state, analysis overrides and disabled episodes of
    /// every season not in `season_ids` — the seasons that still have
    /// episodes (`CleanSeasonStateAsync`).
    async fn retain_seasons(&self, season_ids: &[Uuid]) -> Result<(), ServiceError>;

    /// The season's analysis overrides (`GetAnalysisOverridesAsync`).
    async fn analysis_overrides(&self, season_id: Uuid) -> Result<SeasonOverrides, ServiceError>;

    /// Stores the season's overrides (`SetAnalysisOverridesAsync`): a `None`
    /// preview choice keeps the stored one, and with every value `None` the
    /// others are cleared. The recommendation is left as it is.
    async fn set_analysis_overrides(
        &self,
        season_id: Uuid,
        overrides: &SeasonOverrides,
    ) -> Result<(), ServiceError>;

    /// Stores whether analysis recommends deriving the season's previews
    /// (`SetPreviewFromCreditsEndRecommendationAsync`), leaving its choice.
    async fn set_preview_recommendation(
        &self,
        season_id: Uuid,
        recommended: bool,
    ) -> Result<(), ServiceError>;

    /// Whether the plugin-wide preview choice was copied into the seasons
    /// (`IsPreviewSettingMigrationCompleteAsync`).
    async fn preview_setting_migrated(&self) -> Result<bool, ServiceError>;

    /// Completes that copy in one transaction
    /// (`CompletePreviewSettingMigrationAsync`): each of `enabled` without a
    /// choice derives previews, and the completion is recorded, so every
    /// other season without one reads as not deriving.
    async fn complete_preview_setting_migration(
        &self,
        enabled: &[Uuid],
    ) -> Result<(), ServiceError>;

    /// An analysis write, in one transaction (12.0's
    /// `ReplaceAutoSegmentsAsync`): the item's automatic segments of `mode`
    /// become the admitted part of `segments`, as [`plan_automatic`] works it
    /// out from the rows that stand.
    async fn replace_automatic(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
        segments: &[StoredSegment],
        writer: Option<SegmentSource>,
        config_hash: &str,
    ) -> Result<Replaced, ServiceError> {
        let plan = |rows: &ItemRows| -> SegmentChange {
            plan_automatic(rows, mode, segments, writer, config_hash).0
        };
        let seen = self.change_segments(item_id, &plan).await?;
        Ok(plan_automatic(&seen, mode, segments, writer, config_hash).1)
    }

    /// Stores one segment; whether it is stored. An analysed one is written
    /// as its analyzer writes it ([`Self::replace_automatic`], under its
    /// source and hash). A user's, which only tests store this way (the
    /// routes go through [`Self::change_segments`]), is written as the
    /// Timestamps route writes it ([`SegmentEdit::Timestamps`]: the mode's
    /// other segments go), and a user's Credits drop the item's Preview
    /// record, so the next pass derives its preview from them (`1433a8d`).
    async fn update_timestamp(&self, segment: StoredSegment) -> Result<bool, ServiceError> {
        let item_id = segment.item_id;
        if !segment.is_user_provided {
            let written = self
                .replace_automatic(
                    item_id,
                    segment.mode,
                    std::slice::from_ref(&segment),
                    Some(segment.source),
                    &segment.config_hash,
                )
                .await?;
            return Ok(written.written > 0);
        }
        let edit = SegmentEdit::Timestamps {
            slots: vec![(segment.mode, segment.start, segment.end)],
        };
        let plan = |rows: &ItemRows| -> SegmentChange { plan_edit(rows, item_id, &edit).change };
        self.change_segments(item_id, &plan).await?;
        if segment.mode == AnalysisMode::Credits {
            self.clear_analysis(Some(AnalysisMode::Preview), &[item_id])
                .await?;
        }
        Ok(true)
    }

    /// Every stored segment of the item (`GetSegmentsAsync`).
    async fn segments(&self, item_id: Uuid) -> Result<Vec<StoredSegment>, ServiceError>;

    /// The item's segments and tombstones, in one read (12.0's
    /// `GetSegmentsAsync(includeSuppressed: true)`).
    async fn item_rows(&self, item_id: Uuid) -> Result<ItemRows, ServiceError>;

    /// Changes the item's rows as `plan` works out from them, in one
    /// transaction (12.0's `ApplyChangeAsync`): `plan` sees the rows as they
    /// stand, and what it returns is applied before anything else writes
    /// them. The rows it saw.
    async fn change_segments(
        &self,
        item_id: Uuid,
        plan: &(dyn for<'r> Fn(&'r ItemRows) -> SegmentChange + Send + Sync),
    ) -> Result<ItemRows, ServiceError>;

    /// The item's journaled publishing work, `None` when its published
    /// segments are not behind (12.0's `ReadProjectionWorkAsync`). Every
    /// write that changes what the item serves journals it in the write's
    /// transaction (12.0's `EnqueueProjectionsAsync`): a marker that is
    /// inserted, or whose version is raised and attempt cleared.
    async fn projection_work(&self, item_id: Uuid) -> Result<Option<ProjectionWork>, ServiceError>;

    /// Retires published work (12.0's `CompleteProjectionWorkAsync`): the
    /// journaled deletes `operations` go, then the marker, only while its
    /// version is still `version`. Whether the marker went: `false` when work
    /// journaled meanwhile keeps the item behind.
    async fn complete_projection(
        &self,
        item_id: Uuid,
        version: i64,
        operations: &[i64],
    ) -> Result<bool, ServiceError>;

    /// Records a failed publish on the marker while its version is still
    /// `version` (12.0's `RecordProjectionFailureAsync`): one more attempt,
    /// the next due at `next_attempt` (Unix milliseconds), and the failure.
    async fn record_projection_failure(
        &self,
        item_id: Uuid,
        version: i64,
        next_attempt: i64,
        failure: &str,
    ) -> Result<(), ServiceError>;

    /// The items with journaled work, by id: all of them, or with `due`
    /// (Unix milliseconds) those whose next attempt is due by then (12.0's
    /// `GetProjectionQueueAsync`, `GetDueProjectionItemIdsAsync`).
    async fn projection_items(&self, due: Option<i64>) -> Result<Vec<Uuid>, ServiceError>;

    /// Every valid ([`is_valid`]) stored segment of the items, by item, in one
    /// read (the segment half of `GetSeasonQueueSnapshotAsync`); items without
    /// one are absent.
    async fn segments_of(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<StoredSegment>>, ServiceError>;

    /// The item's segments as served to clients: its automatic ones are
    /// withheld while it is disabled, its user-provided ones always pass
    /// (12.0's `GetServableSegmentsAsync`).
    async fn segments_unless_excluded(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<StoredSegment>, ServiceError>;

    /// Deletes the item's segments of `mode`, or only the one matching `range`
    /// (`DeleteTimestampAsync`; a Commercial needs a range); how many went. A
    /// user's segment goes for good; an analysed one is kept as a tombstone,
    /// which stops analysis from storing that range again
    /// ([`within_deleted_range`]) until an erase removes it (12.0's
    /// `StageDelete`). Deleting Credits also drops the item's Preview
    /// record, together (`1433a8d`).
    async fn delete_timestamp(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
        range: Option<(f64, f64)>,
    ) -> Result<u64, ServiceError>;

    /// Deletes every automatic segment of `mode`, on every item, and every
    /// record of the mode, together, so the next pass detects them again
    /// (12.0's `DeleteSegmentsByModeAsync`). The mode's
    /// tombstones go too with `erase_tombstones`; kept, they go on refusing
    /// what a user deleted. An item holding a row of `mode` derived from the
    /// credits, a tombstone too, loses its Credits record as well: only the
    /// credits pass makes that row again. User-provided segments stay; the
    /// items that keep one of `mode`, which settles the mode for them.
    async fn delete_mode(
        &self,
        mode: AnalysisMode,
        erase_tombstones: bool,
    ) -> Result<Vec<Uuid>, ServiceError>;

    /// Deletes every segment, tombstone and record of the items,
    /// user-provided segments too: only for items the server no longer knows
    /// (12.0's `ForgetItemsAsync`, the clean task); how many segments and
    /// tombstones went.
    async fn delete_items(&self, item_ids: &[Uuid]) -> Result<u64, ServiceError>;

    /// The season's episodes excluded from media-segment output
    /// (`GetMediaSegmentExcludedEpisodeIdsAsync`).
    async fn excluded_episodes(&self, season_id: Uuid) -> Result<HashSet<Uuid>, ServiceError>;

    /// Which of `item_ids` are disabled, under any season
    /// (12.0's `GetDisabledItemIdsAsync`).
    async fn disabled_items(&self, item_ids: &[Uuid]) -> Result<HashSet<Uuid>, ServiceError>;

    /// Disables an item under `season_id` (a movie under its own id), or
    /// enables it again, under every season (`SetMediaSegmentExcludedAsync`;
    /// 12.0 keys a disabled item by its id alone). Whether the item's flag
    /// changed: `false` when it was already disabled under some season, or
    /// already enabled (12.0's `SetItemDisabledCoreAsync`).
    async fn set_excluded(
        &self,
        season_id: Uuid,
        episode_id: Uuid,
        excluded: bool,
    ) -> Result<bool, ServiceError>;

    /// Every item with a stored segment, tombstone or record.
    async fn stored_item_ids(&self) -> Result<Vec<Uuid>, ServiceError>;

    /// The season's state per mode (modes never touched are absent).
    async fn season_states(
        &self,
        season_id: Uuid,
    ) -> Result<HashMap<AnalysisMode, SeasonState>, ServiceError>;

    /// The items' analysis records, by item and mode; an item never analysed
    /// for a mode has none (the records half of `GetSeasonQueueSnapshotAsync`).
    async fn analysis_records(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<(Uuid, AnalysisMode), AnalysisRecord>, ServiceError>;

    /// Records `items` as analysed for `mode` under the configuration and
    /// keep hashes, each with the file version it was analysed at, replacing
    /// any record of the item and mode, in one transaction
    /// (`MarkItemsAnalyzedAsync`).
    async fn mark_analyzed(
        &self,
        mode: AnalysisMode,
        items: &[(Uuid, Option<i64>)],
        config_hash: &str,
        keep_hash: &str,
    ) -> Result<(), ServiceError>;

    /// Stamps each item's version on every record of it without one
    /// (`BackfillFileVersionsAsync`): a record written before versions makes
    /// no claim, and the stamp lets a later replacement of the file show.
    async fn backfill_file_versions(
        &self,
        versions: &HashMap<Uuid, i64>,
    ) -> Result<(), ServiceError>;

    /// Stores each confirmation's keep hash on its records that still carry
    /// the configuration hash they were judged under, in one transaction
    /// (`ConfirmKeepHashesAsync`); creates no record.
    async fn confirm_keep_hashes(
        &self,
        confirmations: &[KeepConfirmation],
    ) -> Result<(), ServiceError>;

    /// The current re-check request, empty when none was ever made
    /// (`GetAnalysisRecheckRequestAsync`).
    async fn analysis_recheck_request(&self) -> Result<String, ServiceError>;

    /// Stores a new re-check request and gives every record without a keep
    /// hash an empty one, together (`RequestAnalysisRecheckAsync`): the next
    /// pass over each season judges it by its configuration hash.
    async fn request_analysis_recheck(&self) -> Result<(), ServiceError>;

    /// Deletes the items' records of `mode`, or of every mode, so the next
    /// pass analyses them again (`ClearItemAnalysisCoreAsync`).
    async fn clear_analysis(
        &self,
        mode: Option<AnalysisMode>,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError>;

    /// Records the item as analysed for `mode` under `config_hash` (no file
    /// version, no keep hash) unless it has a record of the mode
    /// (`RestoreSegmentCoreAsync`'s re-arm: a record written since is newer).
    async fn rearm_analysis(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
        config_hash: &str,
    ) -> Result<(), ServiceError>;

    /// Deletes the items' automatic segments of `mode`'s pass
    /// ([`belongs_to_pass`]) analysed under another hash, or not valid
    /// ([`is_valid`]) (`CleanStaleAutomaticSegmentsAsync`). A user's segments
    /// stay, and so do the automatic ones beside a user's of their mode and
    /// one with no hash, which makes no staleness claim: a restored segment
    /// drops its hash so this cleanup keeps it.
    async fn clean_stale_automatic(
        &self,
        item_ids: &[Uuid],
        mode: AnalysisMode,
        config_hash: &str,
    ) -> Result<u64, ServiceError>;

    /// Re-stamps the items' `mode` records still carrying `previous_hash`
    /// with `current_hash`, and their automatic segments of `mode`'s pass
    /// ([`belongs_to_pass`]) analysed under it, together
    /// (`UpgradeAnalysisHashAsync`): what the chapter source check keeps. A
    /// missing or rewritten record is left as it is, and so are its item's
    /// segments.
    async fn upgrade_analysis_hash(
        &self,
        mode: AnalysisMode,
        item_ids: &[Uuid],
        previous_hash: &str,
        current_hash: &str,
    ) -> Result<(), ServiceError>;

    /// Deletes the items' automatic Preview segments derived from the credits
    /// and the Preview records of the items that had one, together (12.0's
    /// `ClearCreditsDerivedPreviewsAsync`): a season that no longer derives
    /// previews. The items cleared.
    async fn clear_derived_previews(&self, item_ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError>;

    /// Records that a settled-season reanalysis of `modes` covered
    /// `episode_ids` (`RecordSettleReanalysisAsync`).
    async fn record_settled(
        &self,
        season_id: Uuid,
        modes: &[AnalysisMode],
        episode_ids: &[Uuid],
    ) -> Result<(), ServiceError>;

    /// Deletes the items' automatic segments of `modes` and their records of
    /// those modes, together (12.0's `ResetItemsForReanalysisAsync`). An
    /// automatic segment beside a user's of its mode stays, since analysis
    /// never takes that mode up again, and so do the subtitle segments of
    /// `preserve_subtitle_modes`, standing until the subtitle analyzer
    /// replaces or clears them, and every automatic segment of
    /// `preserve_automatic_modes`, a fallback until its analyzer settles the
    /// item. Only the items that lost a segment are journaled.
    async fn reset_items(
        &self,
        item_ids: &[Uuid],
        modes: &[AnalysisMode],
        (preserve_subtitle_modes, preserve_automatic_modes): (&[AnalysisMode], &[AnalysisMode]),
    ) -> Result<(), ServiceError>;

    /// Deletes the items' automatic segments and records, and their
    /// tombstones with `erase_tombstones`, together, so the next pass
    /// analyses them again; user-provided segments
    /// stay (12.0's `EraseItemsAsync`: the season, movie and Clear Excluded
    /// erases and a rescan erase tombstones as asked, a changed file keeps
    /// them). With `journal_every_item` (the erases a user asks for), every
    /// addressed item's publish is journaled, as 12.0 journals them, so a
    /// publish brings each to what it serves; without it (a changed file's
    /// prune, whose scan clears the item's published rows itself), only the
    /// items that held a segment, whose kept ones are published back. How
    /// many segments and tombstones went.
    async fn forget_items(
        &self,
        item_ids: &[Uuid],
        erase_tombstones: bool,
        journal_every_item: bool,
    ) -> Result<u64, ServiceError>;

    /// Rebuilds the segment tier as 12.0's `RebuildDatabaseAsync` restores
    /// its backup: a segment or tombstone is kept only while its start is not
    /// negative and its end after its start, and of rows sharing a mode and
    /// range on one item a user's is kept first, then a tombstone, then an
    /// analysed one. How many went; `None`, with nothing changed, when a row
    /// cannot be read and `force` is off (the `409` of
    /// `forceCleanOnBackupFailure`); with `force` such rows go too.
    async fn rebuild(&self, force: bool) -> Result<Option<u64>, ServiceError>;
}

fn _assert_object_safe_intro_skipper_store(_: &dyn IntroSkipperStore) {}

/// The plugin settings its routes read, from the extension's typed (and
/// cached) configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntroSkipperSettings {
    /// `SkipButtonHideDelay`, seconds (upstream default 8).
    pub skip_button_hide_delay: u64,
    /// `UpdateMediaSegments`: publish segment-tier changes to `MediaSegments`
    /// right away (upstream default on).
    pub update_media_segments: bool,
}

impl Default for IntroSkipperSettings {
    /// The plugin's defaults.
    fn default() -> Self {
        Self {
            skip_button_hide_delay: 8,
            update_media_segments: true,
        }
    }
}

/// The plugin's analysis runtime: its analysis queue (`AnalysisScheduler`),
/// on-demand season rescans and the detection cache, plus the services its
/// routes call (the segment editor, the support bundle's probes) —
/// implemented by the Intro Skipper extension, so the routes reach them
/// without depending on it.
#[async_trait]
pub trait IntroSkipperAnalysis: Send + Sync {
    /// Whether a scan is running as the dashboard counts it
    /// (`AnalysisSchedulerStatus.IsRunning`): a pass in flight, or a manual
    /// scan or library pass waiting. Changed items waiting out their quiet
    /// period do not count.
    fn is_running(&self) -> bool;

    /// The season's (or movie's) manual scan (`AnalysisScheduler.ScanStatus`),
    /// with [`Self::is_running`]. Defaults to [`Self::is_running`] alone, for
    /// an analysis with no queue behind it.
    fn scan_status(&self, _season_id: Uuid) -> ScanStatus {
        ScanStatus {
            is_running: self.is_running(),
            ..ScanStatus::default()
        }
    }

    /// Queues a manual scan of the season (or movie) — erasing its segments
    /// and cache, then analysing only it (`VisualizationController.ScanSeason`):
    /// its own pass, once any pass in flight has finished. A repeat joins the
    /// season's pending scan; one made while its scan runs queues another.
    async fn rescan(&self, season_id: Uuid) -> Result<(), ServiceError>;

    /// Deletes cached analysis data of `items` (every item when `None`) for
    /// `mode` (every mode when `None`) — the plugin's `DeleteForItem` /
    /// `DeleteByMode`; how many entries went.
    async fn erase_cache(
        &self,
        items: Option<&[Uuid]>,
        mode: Option<AnalysisMode>,
    ) -> Result<u64, ServiceError>;

    /// Deletes the segments and cache of every item the exclusion policy now
    /// matches, their tombstones too with `erase_tombstones`, then
    /// republishes them (`ClearExcludedTimestampsAsync`).
    async fn clear_excluded(&self, erase_tombstones: bool) -> Result<ExcludedClear, ServiceError>;

    /// Items were added, updated or removed (the plugin `Entrypoint`'s
    /// `ItemAdded`/`ItemUpdated`/`ItemRemoved`): the episodes and movies are
    /// queued for automatic analysis, a removed item's cache deleted.
    async fn items_changed(&self, added: &[Uuid], updated: &[Uuid], removed: &[Uuid]);

    /// A plugin's configuration was saved (`ConfigurationChanged`).
    async fn plugin_configuration_changed(&self, plugin_id: Uuid);

    /// Publishes the journaled work for this process's lifetime (12.0's
    /// `SegmentChange.ExecuteAsync`): every item's once at the start,
    /// whatever its backoff, then the due ones every 10 seconds and when
    /// the settings are saved, while `UpdateMediaSegments` is on. Never ends
    /// on its own; the default ends at once.
    async fn run_projections(&self) {}

    /// Whether `GET /MediaSegments/{itemId}` hides the item's Intro segments
    /// (`MediaSegmentsFirstEpisodeFilter`: a season's first episode, under
    /// `FirstEpisodeIntroMode`).
    async fn hides_intros(&self, item_id: Uuid) -> bool;

    /// Whether the removed plugin-wide `AnimePreviewFromCreditsEnd` makes the
    /// season derive previews (`LegacyPreviewFromCreditsEnd`: the switch on
    /// and the season an anime series'), for a season with no stored choice
    /// before the preview-setting migration ran. Defaults to `false`, for an
    /// analysis with no configuration behind it.
    async fn legacy_preview_from_credits_end(&self, _season_id: Uuid) -> bool {
        false
    }

    /// The plugin's support bundle (`TroubleshootingController.BuildSupportBundle`),
    /// with the facts the server holds from `host`. Defaults to an overview of
    /// those facts alone, for an analysis with nothing behind it.
    async fn support_bundle(&self, host: SupportBundleHost) -> SupportBundle {
        SupportBundle::new(vec![SupportBundleSection::entries(
            "Overview",
            vec![
                SupportBundleEntry::new("Jellyfin version", host.jellyfin_version),
                SupportBundleEntry::new("Plugin version", host.plugin_version),
                SupportBundleEntry::new("Analysis", "not attached"),
            ],
        )])
    }

    /// Resets every setting to its default and saves the configuration,
    /// keeping the exclusion lists (user data, not tuning)
    /// (`TroubleshootingController.ResetConfiguration`). Defaults to a backend
    /// error, for an analysis with no configuration behind it.
    async fn reset_configuration(&self) -> Result<(), ServiceError> {
        Err(ServiceError::backend(
            "the intro skipper extension is not attached",
        ))
    }

    /// The settings the plugin's routes read. Defaults to the plugin's
    /// defaults, for an analysis with no configuration behind it.
    async fn settings(&self) -> IntroSkipperSettings {
        IntroSkipperSettings::default()
    }

    /// The season (or movie) the plugin's dashboard shows under `key`
    /// (`SeasonResolver.ResolveDisplayed`): `None` unless `key` is a movie, or
    /// a season of a series the server knows, in a library the plugin is not
    /// disabled for. A known season with nothing to show is an empty one.
    /// Defaults to `None`, for an analysis with nothing behind it.
    async fn displayed_season(&self, _key: Uuid) -> Result<Option<DisplayedSeason>, ServiceError> {
        Ok(None)
    }

    /// Whether [`Self::displayed_season`] resolves `key`
    /// (`SeasonResolver.IsKnownKey`), without reading its episodes. Defaults
    /// to asking [`Self::displayed_season`].
    async fn is_known_season(&self, key: Uuid) -> Result<bool, ServiceError> {
        Ok(self.displayed_season(key).await?.is_some())
    }
}

fn _assert_object_safe_intro_skipper_analysis(_: &dyn IntroSkipperAnalysis) {}

/// A season (or movie) as the plugin's dashboard shows it (`DisplayedSeason`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayedSeason {
    /// The series it belongs to (a movie's own id).
    pub series_id: Uuid,
    /// The episodes Jellyfin shows under it, virtual ones included, with
    /// their names (`ShownEpisodes`); a movie shows itself.
    pub shown: Vec<(Uuid, String)>,
    /// Those of them the analysis takes (`Episodes`): not virtual, with a
    /// path, probed and not excluded. An erase or a manual scan acts on these.
    pub episodes: Vec<Uuid>,
}

/// One season's manual scan as the dashboard polls it (`ScanStatusResponse`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStatus {
    /// Whether any scan is running ([`IntroSkipperAnalysis::is_running`]).
    pub is_running: bool,
    /// Whether the season's own manual scan is pending or running.
    pub is_queued: bool,
    /// Whether the season's most recent completed manual scan failed.
    pub failed: bool,
}

/// The support bundle's facts the server holds, not the analysis.
#[derive(Debug, Clone, Default)]
pub struct SupportBundleHost {
    /// The server version (`IApplicationHost.ApplicationVersionString`).
    pub jellyfin_version: String,
    /// The plugin's version.
    pub plugin_version: String,
    /// The ffmpeg the server runs (`EncodingOptions.EncoderAppPathDisplay`),
    /// when one is set.
    pub ffmpeg_path: Option<String>,
    /// The detection task (`DetectSegmentsTask`) as the task manager reports
    /// it, when registered.
    pub detect_task: Option<TaskInfo>,
}

/// What clearing the excluded items' data removed
/// (`ClearExcludedTimestampsResponse`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExcludedClear {
    /// The excluded items found.
    pub affected_items: u64,
    /// Their stored segments deleted.
    pub removed_segments: u64,
    /// Their cache entries deleted.
    pub removed_cache_entries: u64,
}

/// An [`IntroSkipperAnalysis`] with nothing behind it: the default of a state
/// built without the extension (tests), never the server's — it is never
/// running, and a rescan, cache erase or segment edit is a backend error.
#[derive(Debug, Default)]
pub struct DetachedIntroSkipperAnalysis;

#[async_trait]
impl IntroSkipperAnalysis for DetachedIntroSkipperAnalysis {
    fn is_running(&self) -> bool {
        false
    }

    async fn rescan(&self, _season_id: Uuid) -> Result<(), ServiceError> {
        Err(ServiceError::backend(
            "the intro skipper extension is not attached",
        ))
    }

    async fn erase_cache(
        &self,
        _items: Option<&[Uuid]>,
        _mode: Option<AnalysisMode>,
    ) -> Result<u64, ServiceError> {
        Err(ServiceError::backend(
            "the intro skipper extension is not attached",
        ))
    }

    async fn clear_excluded(&self, _erase_tombstones: bool) -> Result<ExcludedClear, ServiceError> {
        Err(ServiceError::backend(
            "the intro skipper extension is not attached",
        ))
    }

    // Without the extension there is nothing to analyse.
    async fn items_changed(&self, _added: &[Uuid], _updated: &[Uuid], _removed: &[Uuid]) {}

    async fn plugin_configuration_changed(&self, _plugin_id: Uuid) {}

    async fn hides_intros(&self, _item_id: Uuid) -> bool {
        false
    }
}

/// The [`InMemoryIntroSkipperStore`] state.
#[derive(Debug, Default)]
struct Memory {
    states: HashMap<(Uuid, AnalysisMode), SeasonState>,
    records: HashMap<(Uuid, AnalysisMode), AnalysisRecord>,
    segments: Vec<StoredSegment>,
    tombstones: Vec<StoredSegment>,
    disabled: HashSet<(Uuid, Uuid)>,
    recheck_request: String,
    overrides: HashMap<Uuid, SeasonOverrides>,
    preview_setting_migrated: bool,
    read_only: bool,
    unreadable: bool,
    /// The projection journal's markers, by item.
    queue: HashMap<Uuid, ProjectionWork>,
    /// Its journaled deletes, by journal id: `(id, item, delete)`.
    operations: Vec<(i64, Uuid, PublishedDelete)>,
    next_operation: i64,
}

impl Memory {
    /// Journals the items' publishing (12.0's `EnqueueProjectionsAsync`):
    /// a new marker, or a raised version due now; once per item, however
    /// often it is named.
    fn enqueue(&mut self, item_ids: impl IntoIterator<Item = Uuid>) {
        let mut named = HashSet::new();
        for item_id in item_ids.into_iter().filter(|id| named.insert(*id)) {
            let marker = self.queue.entry(item_id).or_default();
            marker.version += 1;
            marker.next_attempt = None;
        }
    }

    /// The item's journaled deletes, in order.
    fn unpublished(&self, item_id: Uuid) -> Vec<PublishedDelete> {
        self.operations
            .iter()
            .filter(|(_, item, _)| *item == item_id)
            .map(|(_, _, delete)| *delete)
            .collect()
    }

    /// Drops the items' Preview records.
    fn reopen_preview(&mut self, item_ids: &[Uuid]) {
        self.records
            .retain(|(id, mode), _| *mode != AnalysisMode::Preview || !item_ids.contains(id));
    }
}

/// Whether two segments of one item and mode share a range (within
/// [`SEGMENT_COMPARISON_EPSILON`]).
fn same_range(a: &StoredSegment, b: &StoredSegment) -> bool {
    a.item_id == b.item_id
        && a.mode == b.mode
        && (a.start - b.start).abs() <= SEGMENT_COMPARISON_EPSILON
        && (a.end - b.end).abs() <= SEGMENT_COMPARISON_EPSILON
}

/// A process-local [`IntroSkipperStore`]: the default of a state built without
/// a database (tests), never the server's.
#[derive(Debug, Default)]
pub struct InMemoryIntroSkipperStore(Mutex<Memory>);

impl InMemoryIntroSkipperStore {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Memory>, ServiceError> {
        self.0
            .lock()
            .map_err(|_| ServiceError::backend("intro skipper store poisoned"))
    }

    /// Makes segment writes fail (or succeed again), as a full disk or a
    /// locked database would — for tests of the failure paths.
    pub fn set_read_only(&self, read_only: bool) {
        if let Ok(mut memory) = self.0.lock() {
            memory.read_only = read_only;
        }
    }

    /// Every analysis record, by item and mode — for tests reading what a
    /// pass recorded.
    #[must_use]
    pub fn records(&self) -> HashMap<(Uuid, AnalysisMode), AnalysisRecord> {
        self.0
            .lock()
            .map_or_else(|_| HashMap::new(), |memory| memory.records.clone())
    }

    /// Makes a rebuild meet a row it cannot read (or not), as a damaged table
    /// would — for tests of `forceCleanOnBackupFailure`.
    pub fn set_unreadable(&self, unreadable: bool) {
        if let Ok(mut memory) = self.0.lock() {
            memory.unreadable = unreadable;
        }
    }
}

#[async_trait]
impl IntroSkipperStore for InMemoryIntroSkipperStore {
    async fn analyzer_actions(
        &self,
        season_id: Uuid,
    ) -> Result<HashMap<AnalysisMode, AnalyzerAction>, ServiceError> {
        Ok(self
            .lock()?
            .states
            .iter()
            .filter(|((season, _), _)| *season == season_id)
            .map(|((_, mode), state)| (*mode, state.action))
            .collect())
    }

    async fn set_analyzer_actions(
        &self,
        season_id: Uuid,
        actions: &[(AnalysisMode, AnalyzerAction)],
    ) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        for (mode, action) in actions {
            memory.states.entry((season_id, *mode)).or_default().action = *action;
        }
        Ok(())
    }

    async fn retain_seasons(&self, season_ids: &[Uuid]) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        memory
            .states
            .retain(|(season, _), _| season_ids.contains(season));
        memory
            .disabled
            .retain(|(season, _)| season_ids.contains(season));
        memory
            .overrides
            .retain(|season, _| season_ids.contains(season));
        Ok(())
    }

    async fn analysis_overrides(&self, season_id: Uuid) -> Result<SeasonOverrides, ServiceError> {
        let memory = self.lock()?;
        let mut overrides = memory
            .overrides
            .get(&season_id)
            .copied()
            .unwrap_or_default();
        if memory.preview_setting_migrated {
            overrides.preview_from_credits_end.get_or_insert(false);
        }
        Ok(overrides)
    }

    async fn set_analysis_overrides(
        &self,
        season_id: Uuid,
        overrides: &SeasonOverrides,
    ) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        let stored = memory.overrides.entry(season_id).or_default();
        *stored = SeasonOverrides {
            preview_from_credits_end: overrides
                .preview_from_credits_end
                .or(stored.preview_from_credits_end),
            preview_from_credits_end_recommended: stored.preview_from_credits_end_recommended,
            ..*overrides
        };
        Ok(())
    }

    async fn set_preview_recommendation(
        &self,
        season_id: Uuid,
        recommended: bool,
    ) -> Result<(), ServiceError> {
        self.lock()?
            .overrides
            .entry(season_id)
            .or_default()
            .preview_from_credits_end_recommended = recommended;
        Ok(())
    }

    async fn preview_setting_migrated(&self) -> Result<bool, ServiceError> {
        Ok(self.lock()?.preview_setting_migrated)
    }

    async fn complete_preview_setting_migration(
        &self,
        enabled: &[Uuid],
    ) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        for season in enabled {
            memory
                .overrides
                .entry(*season)
                .or_default()
                .preview_from_credits_end
                .get_or_insert(true);
        }
        memory.preview_setting_migrated = true;
        Ok(())
    }

    async fn segments(&self, item_id: Uuid) -> Result<Vec<StoredSegment>, ServiceError> {
        Ok(self
            .lock()?
            .segments
            .iter()
            .filter(|s| s.item_id == item_id)
            .cloned()
            .collect())
    }

    async fn item_rows(&self, item_id: Uuid) -> Result<ItemRows, ServiceError> {
        let memory = self.lock()?;
        let of_item = |rows: &[StoredSegment]| {
            rows.iter()
                .filter(|s| s.item_id == item_id)
                .cloned()
                .collect()
        };
        Ok(ItemRows {
            segments: of_item(&memory.segments),
            tombstones: of_item(&memory.tombstones),
            unpublished: memory.unpublished(item_id),
        })
    }

    async fn change_segments(
        &self,
        item_id: Uuid,
        plan: &(dyn for<'r> Fn(&'r ItemRows) -> SegmentChange + Send + Sync),
    ) -> Result<ItemRows, ServiceError> {
        let mut memory = self.lock()?;
        if memory.read_only {
            return Err(ServiceError::backend("intro skipper store is read-only"));
        }
        let (segments, others): (Vec<_>, Vec<_>) = std::mem::take(&mut memory.segments)
            .into_iter()
            .partition(|s| s.item_id == item_id);
        let (tombstones, other_tombstones): (Vec<_>, Vec<_>) =
            std::mem::take(&mut memory.tombstones)
                .into_iter()
                .partition(|s| s.item_id == item_id);
        let seen = ItemRows {
            segments,
            tombstones,
            unpublished: memory.unpublished(item_id),
        };
        let mut rows = seen.clone();
        let change = plan(&seen);
        editing::apply(&mut rows, &change);
        memory.segments = others.into_iter().chain(rows.segments).collect();
        memory.tombstones = other_tombstones
            .into_iter()
            .chain(rows.tombstones)
            .collect();
        for delete in change.unpublish {
            if !memory.unpublished(item_id).contains(&delete) {
                memory.next_operation += 1;
                let id = memory.next_operation;
                memory.operations.push((id, item_id, delete));
            }
        }
        if change.republish {
            memory.enqueue([item_id]);
        }
        Ok(seen)
    }

    async fn projection_work(&self, item_id: Uuid) -> Result<Option<ProjectionWork>, ServiceError> {
        let memory = self.lock()?;
        Ok(memory.queue.get(&item_id).map(|marker| {
            let of_item = memory
                .operations
                .iter()
                .filter(|(_, item, _)| *item == item_id);
            ProjectionWork {
                deletes: of_item.clone().map(|(_, _, delete)| *delete).collect(),
                operations: of_item.map(|(id, ..)| *id).collect(),
                ..marker.clone()
            }
        }))
    }

    async fn complete_projection(
        &self,
        item_id: Uuid,
        version: i64,
        operations: &[i64],
    ) -> Result<bool, ServiceError> {
        let mut memory = self.lock()?;
        memory
            .operations
            .retain(|(id, item, _)| *item != item_id || !operations.contains(id));
        let current = memory
            .queue
            .get(&item_id)
            .is_some_and(|marker| marker.version == version);
        if current {
            memory.queue.remove(&item_id);
        }
        Ok(current)
    }

    async fn record_projection_failure(
        &self,
        item_id: Uuid,
        version: i64,
        next_attempt: i64,
        failure: &str,
    ) -> Result<(), ServiceError> {
        if let Some(marker) = self.lock()?.queue.get_mut(&item_id)
            && marker.version == version
        {
            marker.attempts += 1;
            marker.next_attempt = Some(next_attempt);
            marker.failure = Some(failure.to_owned());
        }
        Ok(())
    }

    async fn projection_items(&self, due: Option<i64>) -> Result<Vec<Uuid>, ServiceError> {
        let memory = self.lock()?;
        let mut ids: Vec<Uuid> = memory
            .queue
            .iter()
            .filter(|(_, marker)| {
                due.is_none_or(|now| marker.next_attempt.is_none_or(|at| at <= now))
            })
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        Ok(ids)
    }

    async fn segments_of(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<StoredSegment>>, ServiceError> {
        let mut by_item: HashMap<Uuid, Vec<StoredSegment>> = HashMap::new();
        for segment in &self.lock()?.segments {
            if item_ids.contains(&segment.item_id) && is_valid(segment.start, segment.end) {
                by_item
                    .entry(segment.item_id)
                    .or_default()
                    .push(segment.clone());
            }
        }
        Ok(by_item)
    }

    async fn segments_unless_excluded(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<StoredSegment>, ServiceError> {
        let memory = self.lock()?;
        let disabled = memory
            .disabled
            .iter()
            .any(|(_, episode)| *episode == item_id);
        Ok(memory
            .segments
            .iter()
            .filter(|s| s.item_id == item_id && (s.is_user_provided || !disabled))
            .cloned()
            .collect())
    }

    async fn delete_timestamp(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
        range: Option<(f64, f64)>,
    ) -> Result<u64, ServiceError> {
        if range.is_none() && mode == AnalysisMode::Commercial {
            return Ok(0);
        }
        let mut memory = self.lock()?;
        let (deleted, kept): (Vec<StoredSegment>, Vec<StoredSegment>) =
            std::mem::take(&mut memory.segments)
                .into_iter()
                .partition(|s| {
                    s.item_id == item_id
                        && s.mode == mode
                        && range.is_none_or(|(start, end)| {
                            (s.start - start).abs() <= SEGMENT_COMPARISON_EPSILON
                                && (s.end - end).abs() <= SEGMENT_COMPARISON_EPSILON
                        })
                });
        memory.segments = kept;
        let count = deleted.len() as u64;
        memory
            .tombstones
            .extend(deleted.into_iter().filter(|s| !s.is_user_provided));
        if count > 0 {
            memory.enqueue([item_id]);
        }
        if count > 0 && mode == AnalysisMode::Credits {
            memory.reopen_preview(&[item_id]);
        }
        Ok(count)
    }

    async fn delete_mode(
        &self,
        mode: AnalysisMode,
        erase_tombstones: bool,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let mut memory = self.lock()?;
        // Every item holding a row of the mode, kept ones too, so a stale
        // publish of the mode converges.
        let held: Vec<Uuid> = memory
            .segments
            .iter()
            .chain(&memory.tombstones)
            .filter(|s| s.mode == mode)
            .map(|s| s.item_id)
            .collect();
        // Only the credits pass makes a derived row again, so its items'
        // Credits reopen too, a kept tombstone's included.
        let derived: Vec<Uuid> = memory
            .segments
            .iter()
            .chain(&memory.tombstones)
            .filter(|s| s.mode == mode && s.source == SegmentSource::CreditsDerived)
            .map(|s| s.item_id)
            .collect();
        memory.enqueue(held);
        memory
            .segments
            .retain(|s| s.mode != mode || s.is_user_provided);
        if erase_tombstones {
            memory.tombstones.retain(|t| t.mode != mode);
        }
        memory.records.retain(|(id, of), _| {
            *of != mode && (*of != AnalysisMode::Credits || !derived.contains(id))
        });
        let mut kept: Vec<Uuid> = memory
            .segments
            .iter()
            .filter(|s| s.mode == mode)
            .map(|s| s.item_id)
            .collect();
        kept.sort_unstable();
        kept.dedup();
        Ok(kept)
    }

    async fn delete_items(&self, item_ids: &[Uuid]) -> Result<u64, ServiceError> {
        let mut memory = self.lock()?;
        let before = memory.segments.len() + memory.tombstones.len();
        memory.segments.retain(|s| !item_ids.contains(&s.item_id));
        memory.tombstones.retain(|t| !item_ids.contains(&t.item_id));
        memory.records.retain(|(id, _), _| !item_ids.contains(id));
        memory.enqueue(item_ids.iter().copied());
        Ok((before - memory.segments.len() - memory.tombstones.len()) as u64)
    }

    async fn excluded_episodes(&self, season_id: Uuid) -> Result<HashSet<Uuid>, ServiceError> {
        Ok(self
            .lock()?
            .disabled
            .iter()
            .filter(|(season, _)| *season == season_id)
            .map(|(_, episode)| *episode)
            .collect())
    }

    async fn disabled_items(&self, item_ids: &[Uuid]) -> Result<HashSet<Uuid>, ServiceError> {
        Ok(self
            .lock()?
            .disabled
            .iter()
            .map(|(_, item)| *item)
            .filter(|item| item_ids.contains(item))
            .collect())
    }

    async fn set_excluded(
        &self,
        season_id: Uuid,
        episode_id: Uuid,
        excluded: bool,
    ) -> Result<bool, ServiceError> {
        let mut memory = self.lock()?;
        let was = memory.disabled.iter().any(|(_, item)| *item == episode_id);
        if excluded {
            memory.disabled.insert((season_id, episode_id));
        } else {
            memory.disabled.retain(|(_, item)| *item != episode_id);
        }
        memory.enqueue([episode_id]);
        Ok(was != excluded)
    }

    async fn stored_item_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
        let memory = self.lock()?;
        let mut ids: Vec<Uuid> = memory
            .segments
            .iter()
            .chain(&memory.tombstones)
            .map(|s| s.item_id)
            .chain(memory.records.keys().map(|(id, _)| *id))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    async fn rebuild(&self, force: bool) -> Result<Option<u64>, ServiceError> {
        let mut memory = self.lock()?;
        if memory.unreadable && !force {
            return Ok(None);
        }
        memory.unreadable = false;
        let before = memory.segments.len() + memory.tombstones.len();
        let valid = |s: &StoredSegment| s.start >= 0.0 && s.end > s.start;
        let rows: Vec<StoredSegment> = std::mem::take(&mut memory.segments)
            .into_iter()
            .filter(valid)
            .collect();
        let mut tombstones: Vec<StoredSegment> = Vec::new();
        for t in std::mem::take(&mut memory.tombstones)
            .into_iter()
            .filter(valid)
        {
            let user = rows.iter().any(|s| s.is_user_provided && same_range(s, &t));
            if !user && !tombstones.iter().any(|k| same_range(k, &t)) {
                tombstones.push(t);
            }
        }
        // Of rows sharing a range: a user's, then a tombstone, then an
        // analysed one, the earliest of equals.
        for (i, s) in rows.iter().enumerate() {
            let outranked = rows.iter().enumerate().any(|(j, e)| {
                j != i
                    && same_range(e, s)
                    && if e.is_user_provided == s.is_user_provided {
                        j < i
                    } else {
                        e.is_user_provided
                    }
            }) || (!s.is_user_provided
                && tombstones.iter().any(|t| same_range(t, s)));
            if !outranked {
                memory.segments.push(s.clone());
            }
        }
        memory.tombstones = tombstones;
        Ok(Some(
            (before - memory.segments.len() - memory.tombstones.len()) as u64,
        ))
    }

    async fn season_states(
        &self,
        season_id: Uuid,
    ) -> Result<HashMap<AnalysisMode, SeasonState>, ServiceError> {
        Ok(self
            .lock()?
            .states
            .iter()
            .filter(|((season, _), _)| *season == season_id)
            .map(|((_, mode), state)| (*mode, state.clone()))
            .collect())
    }

    async fn analysis_records(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<(Uuid, AnalysisMode), AnalysisRecord>, ServiceError> {
        Ok(self
            .lock()?
            .records
            .iter()
            .filter(|((id, _), _)| item_ids.contains(id))
            .map(|(key, record)| (*key, record.clone()))
            .collect())
    }

    async fn mark_analyzed(
        &self,
        mode: AnalysisMode,
        items: &[(Uuid, Option<i64>)],
        config_hash: &str,
        keep_hash: &str,
    ) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        for &(id, file_version) in items {
            let record = AnalysisRecord {
                config_hash: config_hash.to_owned(),
                file_version,
                keep_hash: Some(keep_hash.to_owned()),
            };
            memory.records.insert((id, mode), record);
        }
        Ok(())
    }

    async fn backfill_file_versions(
        &self,
        versions: &HashMap<Uuid, i64>,
    ) -> Result<(), ServiceError> {
        for ((id, _), record) in &mut self.lock()?.records {
            if record.file_version.is_none() {
                record.file_version = versions.get(id).copied();
            }
        }
        Ok(())
    }

    async fn confirm_keep_hashes(
        &self,
        confirmations: &[KeepConfirmation],
    ) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        for confirmation in confirmations {
            for id in &confirmation.item_ids {
                if let Some(record) = memory.records.get_mut(&(*id, confirmation.mode))
                    && record.config_hash == confirmation.config_hash
                {
                    record.keep_hash = Some(confirmation.keep_hash.clone());
                }
            }
        }
        Ok(())
    }

    async fn analysis_recheck_request(&self) -> Result<String, ServiceError> {
        Ok(self.lock()?.recheck_request.clone())
    }

    async fn request_analysis_recheck(&self) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        memory.recheck_request = Uuid::new_v4().simple().to_string();
        for record in memory.records.values_mut() {
            record.keep_hash.get_or_insert_default();
        }
        Ok(())
    }

    async fn clear_analysis(
        &self,
        mode: Option<AnalysisMode>,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        self.lock()?
            .records
            .retain(|(id, of), _| !item_ids.contains(id) || mode.is_some_and(|m| m != *of));
        Ok(())
    }

    async fn rearm_analysis(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
        config_hash: &str,
    ) -> Result<(), ServiceError> {
        self.lock()?
            .records
            .entry((item_id, mode))
            .or_insert_with(|| AnalysisRecord {
                config_hash: config_hash.to_owned(),
                ..AnalysisRecord::default()
            });
        Ok(())
    }

    async fn clean_stale_automatic(
        &self,
        item_ids: &[Uuid],
        mode: AnalysisMode,
        config_hash: &str,
    ) -> Result<u64, ServiceError> {
        let mut memory = self.lock()?;
        let before = memory.segments.len();
        let users: HashSet<(Uuid, AnalysisMode)> = memory
            .segments
            .iter()
            .filter(|s| s.is_user_provided)
            .map(|s| (s.item_id, s.mode))
            .collect();
        let mut removed = Vec::new();
        memory.segments.retain(|s| {
            let stale = item_ids.contains(&s.item_id)
                && belongs_to_pass(mode, s)
                && !s.is_user_provided
                && !users.contains(&(s.item_id, s.mode))
                && ((!s.config_hash.is_empty() && s.config_hash != config_hash)
                    || !is_valid(s.start, s.end));
            if stale {
                removed.push(s.item_id);
            }
            !stale
        });
        memory.enqueue(removed);
        Ok((before - memory.segments.len()) as u64)
    }

    async fn clear_derived_previews(&self, item_ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        let mut memory = self.lock()?;
        let mut cleared: Vec<Uuid> = Vec::new();
        memory.segments.retain(|s| {
            let derived = item_ids.contains(&s.item_id)
                && s.mode == AnalysisMode::Preview
                && !s.is_user_provided
                && s.source == SegmentSource::CreditsDerived;
            if derived && !cleared.contains(&s.item_id) {
                cleared.push(s.item_id);
            }
            !derived
        });
        memory.reopen_preview(&cleared);
        memory.enqueue(cleared.iter().copied());
        Ok(cleared)
    }

    async fn upgrade_analysis_hash(
        &self,
        mode: AnalysisMode,
        item_ids: &[Uuid],
        previous_hash: &str,
        current_hash: &str,
    ) -> Result<(), ServiceError> {
        if previous_hash.is_empty() || previous_hash == current_hash {
            return Ok(());
        }
        let memory = &mut *self.lock()?;
        let completed: Vec<Uuid> = (item_ids.iter().copied())
            .filter(|id| {
                memory
                    .records
                    .get(&(*id, mode))
                    .is_some_and(|r| r.config_hash == previous_hash)
            })
            .collect();
        for segment in &mut memory.segments {
            if completed.contains(&segment.item_id)
                && belongs_to_pass(mode, segment)
                && !segment.is_user_provided
                && segment.config_hash == previous_hash
            {
                current_hash.clone_into(&mut segment.config_hash);
            }
        }
        for id in completed {
            if let Some(record) = memory.records.get_mut(&(id, mode)) {
                current_hash.clone_into(&mut record.config_hash);
            }
        }
        Ok(())
    }

    async fn record_settled(
        &self,
        season_id: Uuid,
        modes: &[AnalysisMode],
        episode_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        for mode in modes {
            memory
                .states
                .entry((season_id, *mode))
                .or_default()
                .settled_episode_ids = episode_ids.iter().copied().collect();
        }
        Ok(())
    }

    async fn reset_items(
        &self,
        item_ids: &[Uuid],
        modes: &[AnalysisMode],
        (preserve_subtitle_modes, preserve_automatic_modes): (&[AnalysisMode], &[AnalysisMode]),
    ) -> Result<(), ServiceError> {
        if item_ids.is_empty() || modes.is_empty() {
            return Ok(());
        }
        let mut memory = self.lock()?;
        let users: HashSet<(Uuid, AnalysisMode)> = memory
            .segments
            .iter()
            .filter(|s| s.is_user_provided)
            .map(|s| (s.item_id, s.mode))
            .collect();
        let mut reset = Vec::new();
        memory.segments.retain(|s| {
            let kept = s.is_user_provided
                || users.contains(&(s.item_id, s.mode))
                || preserve_automatic_modes.contains(&s.mode)
                || (s.source == SegmentSource::Subtitle
                    && preserve_subtitle_modes.contains(&s.mode));
            let gone = item_ids.contains(&s.item_id) && modes.contains(&s.mode) && !kept;
            if gone {
                reset.push(s.item_id);
            }
            !gone
        });
        memory.enqueue(reset);
        memory
            .records
            .retain(|(id, mode), _| !item_ids.contains(id) || !modes.contains(mode));
        Ok(())
    }

    async fn forget_items(
        &self,
        item_ids: &[Uuid],
        erase_tombstones: bool,
        journal_every_item: bool,
    ) -> Result<u64, ServiceError> {
        let mut memory = self.lock()?;
        // What is journaled, as the SQLite store decides it.
        let held: Vec<Uuid> = if journal_every_item {
            item_ids.to_vec()
        } else {
            memory
                .segments
                .iter()
                .filter(|s| item_ids.contains(&s.item_id))
                .map(|s| s.item_id)
                .collect()
        };
        let before = memory.segments.len() + memory.tombstones.len();
        memory
            .segments
            .retain(|s| s.is_user_provided || !item_ids.contains(&s.item_id));
        if erase_tombstones {
            memory.tombstones.retain(|t| !item_ids.contains(&t.item_id));
        }
        let removed = (before - memory.segments.len() - memory.tombstones.len()) as u64;
        memory.records.retain(|(id, _), _| !item_ids.contains(id));
        memory.enqueue(held);
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(mode: AnalysisMode, start: f64, end: f64, user: bool) -> StoredSegment {
        StoredSegment {
            item_id: Uuid::from_u128(1),
            mode,
            start,
            end,
            is_user_provided: user,
            source: if user {
                SegmentSource::User
            } else {
                SegmentSource::Chromaprint
            },
            config_hash: String::new(),
        }
    }

    #[test]
    fn provider_id_is_jellyfins() {
        assert_eq!(provider_id(), "b0338b450421c081992860f1d02f261f");
    }

    /// One tick (100 ns) in seconds.
    const TICK: f64 = 1e-7;

    /// `TestAutoSegmentAdmissionPolicy.TombstoneCandidates`: candidates
    /// against a tombstone at 100-160 s.
    #[rstest::rstest]
    #[case::identical(100.0, 160.0, true)]
    #[case::shifted_within_the_tolerance(102.0, 161.0, true)]
    #[case::a_shorter_piece_of_the_deleted_range(120.0, 140.0, true)]
    #[case::each_end_the_tolerance_outside(97.0, 163.0, true)]
    #[case::one_shared_tick(97.0, 100.0 + TICK, true)]
    #[case::reaches_past_the_end_a_correction(100.0, 163.0 + TICK, false)]
    #[case::reaches_past_the_start(97.0 - TICK, 160.0, false)]
    #[case::disjoint(170.0, 180.0, false)]
    #[case::touches_the_end(160.0, 162.0, false)]
    #[case::touches_the_start(98.0, 100.0, false)]
    fn a_tombstone_refuses_only_re_detections_of_the_deleted_range(
        #[case] start: f64,
        #[case] end: f64,
        #[case] refused: bool,
    ) {
        use AnalysisMode::{Credits, Introduction};
        let tombstone = [seg(Introduction, 100.0, 160.0, false)];
        let candidate = seg(Introduction, start, end, false);
        assert_eq!(within_deleted_range(&tombstone, &candidate), refused);
        // A user's segment, or one of another mode or item, is never refused.
        assert!(!within_deleted_range(
            &tombstone,
            &StoredSegment {
                item_id: Uuid::from_u128(2),
                ..candidate
            }
        ));
        assert!(!within_deleted_range(
            &tombstone,
            &seg(Introduction, start, end, true)
        ));
        assert!(!within_deleted_range(
            &tombstone,
            &seg(Credits, start, end, false)
        ));
    }

    /// `TestAutoSegmentAdmissionPolicy.Check_RefusesForHumanIntentAndCreditsOverIntro`:
    /// a user's segment of the candidate's mode refuses it, automatic rows
    /// never do (the write replaces them); against credits only an active
    /// introduction refuses, whoever entered it, and the rule runs one way.
    #[rstest::rstest]
    #[case(
        AnalysisMode::Introduction,
        AnalysisMode::Introduction,
        true,
        SegmentSource::User,
        Some(Rejection::UserSegment)
    )]
    #[case(
        AnalysisMode::Introduction,
        AnalysisMode::Introduction,
        true,
        SegmentSource::Chapter,
        None
    )]
    #[case(
        AnalysisMode::Introduction,
        AnalysisMode::Commercial,
        false,
        SegmentSource::Chapter,
        None
    )]
    #[case(
        AnalysisMode::Introduction,
        AnalysisMode::Commercial,
        true,
        SegmentSource::User,
        None
    )]
    #[case(
        AnalysisMode::Introduction,
        AnalysisMode::Credits,
        true,
        SegmentSource::BlackFrame,
        None
    )]
    #[case(
        AnalysisMode::Credits,
        AnalysisMode::Introduction,
        true,
        SegmentSource::Chromaprint,
        Some(Rejection::Introduction)
    )]
    #[case(
        AnalysisMode::Credits,
        AnalysisMode::Introduction,
        true,
        SegmentSource::User,
        Some(Rejection::Introduction)
    )]
    #[case(
        AnalysisMode::Credits,
        AnalysisMode::Introduction,
        false,
        SegmentSource::Chromaprint,
        None
    )]
    #[case(
        AnalysisMode::Credits,
        AnalysisMode::Commercial,
        true,
        SegmentSource::Chapter,
        None
    )]
    fn the_admission_refuses_for_a_users_intent_and_credits_over_an_intro(
        #[case] candidate: AnalysisMode,
        #[case] mode: AnalysisMode,
        #[case] active: bool,
        #[case] source: SegmentSource,
        #[case] expected: Option<Rejection>,
    ) {
        let row = StoredSegment {
            source,
            ..seg(mode, 0.0, 10.0, source == SegmentSource::User)
        };
        let rows = if active {
            ItemRows {
                segments: vec![row],
                ..ItemRows::default()
            }
        } else {
            ItemRows {
                tombstones: vec![row],
                ..ItemRows::default()
            }
        };
        assert_eq!(
            rejection(&rows, &seg(candidate, 0.0, 10.0, false)),
            expected
        );
    }

    /// An analyzer's write of `ranges` under `source` and `hash`.
    async fn write(
        store: &InMemoryIntroSkipperStore,
        mode: AnalysisMode,
        ranges: &[(f64, f64)],
        (source, hash): (SegmentSource, &str),
    ) -> Replaced {
        let segments: Vec<StoredSegment> = ranges
            .iter()
            .map(|&(start, end)| StoredSegment {
                source,
                ..seg(mode, start, end, false)
            })
            .collect();
        store
            .replace_automatic(Uuid::from_u128(1), mode, &segments, Some(source), hash)
            .await
            .unwrap()
    }

    /// The item's segments by start, as `(mode, start, end, source, hash)`.
    async fn stored(
        store: &InMemoryIntroSkipperStore,
    ) -> Vec<(AnalysisMode, f64, f64, SegmentSource, String)> {
        let mut rows = store.segments(Uuid::from_u128(1)).await.unwrap();
        rows.sort_by(|a, b| a.start.total_cmp(&b.start));
        rows.into_iter()
            .map(|s| (s.mode, s.start, s.end, s.source, s.config_hash))
            .collect()
    }

    /// `ReplaceAutoSegmentsAsync_DoesNotOverwriteOverlappingUserSegment` and
    /// `ReplaceAutoSegmentsAsync_AcceptsAutoSegmentNotOverlappingBlocker`: a
    /// user's intro at 0-30 s keeps an analysed one at 300-330 s beside it;
    /// a find overlapping the user's is refused, one touching it is not. A
    /// tombstone refuses only a re-detection of its range, not a correction
    /// reaching past it.
    #[rstest::rstest]
    #[case::elsewhere(300.0, 330.0, false, true)]
    #[case::overlapping(10.0, 40.0, false, false)]
    #[case::touching_the_end(30.0, 60.0, false, true)]
    #[case::a_tombstone_elsewhere(300.0, 330.0, true, true)]
    #[case::a_tombstone_re_detected(1.0, 31.0, true, false)]
    #[case::a_tombstone_corrected(10.0, 40.0, true, true)]
    #[case::a_tombstone_touched(30.0, 60.0, true, true)]
    #[tokio::test]
    async fn an_analysed_find_is_refused_only_where_it_overlaps_a_users(
        #[case] start: f64,
        #[case] end: f64,
        #[case] tombstone: bool,
        #[case] stays: bool,
    ) {
        use AnalysisMode::Introduction;
        let store = InMemoryIntroSkipperStore::default();
        let item = Uuid::from_u128(1);
        let blocker = (SegmentSource::Chromaprint, "h1");
        if tombstone {
            write(&store, Introduction, &[(0.0, 30.0)], blocker).await;
            let range = Some((0.0, 30.0));
            store
                .delete_timestamp(item, Introduction, range)
                .await
                .unwrap();
        } else {
            store
                .update_timestamp(seg(Introduction, 0.0, 30.0, true))
                .await
                .unwrap();
        }
        let written = write(&store, Introduction, &[(start, end)], blocker).await;
        assert_eq!(written.written, usize::from(stays));
        let mut expected = Vec::new();
        if !tombstone {
            expected.push((Introduction, 0.0, 30.0, SegmentSource::User, String::new()));
        }
        if stays {
            expected.push((
                Introduction,
                start,
                end,
                SegmentSource::Chromaprint,
                "h1".to_owned(),
            ));
        }
        assert_eq!(stored(&store).await, expected);
    }

    /// `TickConversions.TryFromSecondsRange`: a range that is not one (a
    /// negative start, an end not after the start, NaN, infinity) is refused
    /// and, like any refusal, leaves the standing rows.
    #[rstest::rstest]
    #[case::a_negative_start(-1.0, 10.0)]
    #[case::an_end_at_the_start(10.0, 10.0)]
    #[case::not_a_number(f64::NAN, 10.0)]
    #[case::an_infinite_end(10.0, f64::INFINITY)]
    #[tokio::test]
    async fn a_range_that_is_not_one_is_refused(#[case] start: f64, #[case] end: f64) {
        use AnalysisMode::Introduction;
        let store = InMemoryIntroSkipperStore::default();
        let chromaprint = (SegmentSource::Chromaprint, "h");
        write(&store, Introduction, &[(50.0, 80.0)], chromaprint).await;
        let refused = write(&store, Introduction, &[(start, end)], chromaprint).await;
        assert_eq!(refused, Replaced::default());
        let rows = stored(&store).await;
        assert_eq!(
            rows.iter().map(|r| (r.1, r.2)).collect::<Vec<_>>(),
            [(50.0, 80.0)]
        );
    }

    /// `ReplaceAutoSegmentsAsync_KeepsIdsOfUnchangedRows`: a repeat in the
    /// write is stored once; re-analysis keeps an unchanged range, under the
    /// new hash, and replaces the moved one.
    #[tokio::test]
    async fn a_write_keeps_an_unchanged_range_and_drops_a_repeat() {
        use AnalysisMode::Commercial;
        let store = InMemoryIntroSkipperStore::default();
        let chapter = SegmentSource::Chapter;
        let ranges = [(10.0, 20.0), (50.0, 60.0), (50.0, 60.0)];
        let first = write(&store, Commercial, &ranges, (chapter, "hash-1")).await;
        assert_eq!(first.written, 2);
        let ranges = [(10.0, 20.0), (55.0, 65.0)];
        let again = write(&store, Commercial, &ranges, (chapter, "hash-2")).await;
        assert_eq!(
            again,
            Replaced {
                written: 2,
                changed: true
            }
        );
        let hash = || "hash-2".to_owned();
        assert_eq!(
            stored(&store).await,
            [
                (Commercial, 10.0, 20.0, chapter, hash()),
                (Commercial, 55.0, 65.0, chapter, hash()),
            ]
        );
        // The same write again changes nothing served.
        let same = write(&store, Commercial, &ranges, (chapter, "hash-2")).await;
        assert!(!same.changed, "{same:?}");
    }

    /// `ReplaceAutoSegmentsAsync_PerSegmentSources_StampAndRewriteEachRow`:
    /// the credits pass's mixed-source write keeps each part's source; the
    /// same range under a new source takes the source.
    #[tokio::test]
    async fn the_credits_pass_write_keeps_each_parts_source() {
        use AnalysisMode::Credits;
        use SegmentSource::{BlackFrame, Chapter, Combined};
        let store = InMemoryIntroSkipperStore::default();
        let item = Uuid::from_u128(1);
        let part = |start, end, source| StoredSegment {
            source,
            ..seg(Credits, start, end, false)
        };
        let parts = [part(600.0, 660.0, Chapter), part(950.0, 1000.0, BlackFrame)];
        let written = store
            .replace_automatic(item, Credits, &parts, None, "h")
            .await
            .unwrap();
        assert_eq!(written.written, 2);
        assert_eq!(
            stored(&store).await,
            [
                (Credits, 600.0, 660.0, Chapter, "h".to_owned()),
                (Credits, 950.0, 1000.0, BlackFrame, "h".to_owned()),
            ]
        );
        let combined = [part(600.0, 660.0, Combined)];
        store
            .replace_automatic(item, Credits, &combined, None, "h")
            .await
            .unwrap();
        assert_eq!(
            stored(&store).await,
            [(Credits, 600.0, 660.0, Combined, "h".to_owned())]
        );
    }

    /// `ReplaceAutoSegmentsAsync_CreditsOverlapGuard`: analysed credits over
    /// an intro are refused; a user's, or ones touching it, are stored.
    #[rstest::rstest]
    #[case::overlapping((0.0, 90.0), (60.0, 1440.0), false, 0)]
    #[case::apart((0.0, 90.0), (1200.0, 1440.0), false, 1)]
    #[case::a_users_overlapping((0.0, 90.0), (60.0, 1440.0), true, 1)]
    #[case::touching_the_end((0.0, 90.0), (90.0, 200.0), false, 1)]
    #[case::touching_the_start((100.0, 200.0), (0.0, 100.0), false, 1)]
    #[tokio::test]
    async fn analysed_credits_over_an_intro_are_refused(
        #[case] intro: (f64, f64),
        #[case] credits: (f64, f64),
        #[case] user: bool,
        #[case] count: usize,
    ) {
        use AnalysisMode::{Credits, Introduction};
        let store = InMemoryIntroSkipperStore::default();
        write(
            &store,
            Introduction,
            &[intro],
            (SegmentSource::Chromaprint, ""),
        )
        .await;
        if user {
            let users = seg(Credits, credits.0, credits.1, true);
            store.update_timestamp(users).await.unwrap();
        } else {
            write(&store, Credits, &[credits], (SegmentSource::BlackFrame, "")).await;
        }
        let rows = stored(&store).await;
        assert_eq!(rows.iter().filter(|r| r.0 == Credits).count(), count);
    }

    /// `TestSegmentTombstones.AnalysisWrite_FullyRejected_LeavesStandingRowsUntouched`:
    /// a re-analysis that finds only a deleted range again writes nothing and
    /// leaves the surviving segment standing.
    #[tokio::test]
    async fn a_write_refused_whole_leaves_the_standing_rows() {
        use AnalysisMode::Introduction;
        let store = InMemoryIntroSkipperStore::default();
        let item = Uuid::from_u128(1);
        let chromaprint = (SegmentSource::Chromaprint, "");
        let ranges = [(10.0, 60.0), (100.0, 150.0)];
        write(&store, Introduction, &ranges, chromaprint).await;
        let deleted = Some((100.0, 150.0));
        store
            .delete_timestamp(item, Introduction, deleted)
            .await
            .unwrap();
        let refused = write(&store, Introduction, &[(102.0, 151.0)], chromaprint).await;
        assert_eq!(refused, Replaced::default());
        let rows = store.item_rows(item).await.unwrap();
        assert_eq!(rows.segments, [seg(Introduction, 10.0, 60.0, false)]);
        assert_eq!(rows.tombstones, [seg(Introduction, 100.0, 150.0, false)]);
    }

    /// `ReplaceAutoSegmentsAsync_PreviewRows_RankChapterOverSubtitleOverCreditsDerived`:
    /// a chapter outranks a subtitle, a subtitle a derived preview, and a
    /// higher-ranked row blocks a lower-ranked write; an empty write clears
    /// only its own rank.
    #[tokio::test]
    async fn preview_rows_rank_chapter_over_subtitle_over_derived() {
        use AnalysisMode::Preview;
        use SegmentSource::{Chapter, CreditsDerived, Subtitle};
        let store = InMemoryIntroSkipperStore::default();
        let item = Uuid::from_u128(1);
        let (chapter, derived) = ((Chapter, "preview-hash"), (CreditsDerived, "credits-hash"));
        write(&store, Preview, &[(100.0, 110.0)], chapter).await;
        let deleted = Some((100.0, 110.0));
        store
            .delete_timestamp(item, Preview, deleted)
            .await
            .unwrap();
        write(&store, Preview, &[(1380.0, 1440.0)], derived).await;
        let derived_row = (
            Preview,
            1380.0,
            1440.0,
            CreditsDerived,
            "credits-hash".to_owned(),
        );
        // A chapter write leaving none of its segments standing keeps the
        // derived preview: an empty one, and one the tombstone refuses.
        assert_eq!(write(&store, Preview, &[], chapter).await.written, 0);
        assert_eq!(
            write(&store, Preview, &[(100.0, 110.0)], chapter)
                .await
                .written,
            0
        );
        assert_eq!(stored(&store).await, [derived_row]);
        // A chapter match retires it, and lower ranks cannot add beside it.
        assert_eq!(
            write(&store, Preview, &[(1350.0, 1440.0)], chapter)
                .await
                .written,
            1
        );
        assert_eq!(
            write(&store, Preview, &[(1380.0, 1440.0)], derived)
                .await
                .written,
            0
        );
        let subtitle = (Subtitle, "preview-hash");
        assert_eq!(
            write(&store, Preview, &[(1350.0, 1440.0)], subtitle)
                .await
                .written,
            0
        );
        let chapter_row = (Preview, 1350.0, 1440.0, Chapter, "preview-hash".to_owned());
        assert_eq!(stored(&store).await, [chapter_row]);
        // Under another hash the chapter's is stale and blocks nothing.
        let other = (Subtitle, "other-hash");
        assert_eq!(
            write(&store, Preview, &[(1350.0, 1440.0)], other)
                .await
                .written,
            1
        );
        assert_eq!(
            write(&store, Preview, &[(1350.0, 1440.0)], chapter)
                .await
                .written,
            1
        );
        // Clearing the chapter tier removes only the chapter's; a subtitle
        // then takes over a derived preview's unchanged range.
        let cleared = write(&store, Preview, &[], chapter).await;
        assert_eq!(
            cleared,
            Replaced {
                written: 0,
                changed: true
            }
        );
        assert_eq!(stored(&store).await, []);
        write(&store, Preview, &[(1380.0, 1440.0)], derived).await;
        assert_eq!(
            write(&store, Preview, &[(1380.0, 1440.0)], subtitle)
                .await
                .written,
            1
        );
        let taken = (Preview, 1380.0, 1440.0, Subtitle, "preview-hash".to_owned());
        assert_eq!(stored(&store).await, [taken]);
        // An admitted chapter result supersedes the subtitle row.
        assert_eq!(
            write(&store, Preview, &[(1300.0, 1440.0)], chapter)
                .await
                .written,
            1
        );
        assert_eq!(stored(&store).await[0].3, Chapter);
    }

    /// `SourceRank`: a chapter with no hash (a restored one) blocks a
    /// subtitle under any hash; outside Recap and Preview every source ranks
    /// the same, so another analyzer replaces a chapter.
    #[tokio::test]
    async fn a_hashless_chapter_blocks_and_other_modes_rank_alike() {
        use AnalysisMode::{Introduction, Recap};
        use SegmentSource::{Chapter, Chromaprint, Subtitle};
        let store = InMemoryIntroSkipperStore::default();
        write(&store, Recap, &[(0.0, 20.0)], (Chapter, "")).await;
        let blocked = write(&store, Recap, &[(0.0, 25.0)], (Subtitle, "h2")).await;
        assert_eq!(blocked, Replaced::default());
        write(&store, Introduction, &[(60.0, 90.0)], (Chapter, "h1")).await;
        let replaced = write(&store, Introduction, &[(61.0, 91.0)], (Chromaprint, "h1")).await;
        assert_eq!(replaced.written, 1);
        let rows: Vec<_> = stored(&store)
            .await
            .into_iter()
            .map(|r| (r.0, r.1, r.3))
            .collect();
        assert_eq!(
            rows,
            [(Recap, 0.0, Chapter), (Introduction, 61.0, Chromaprint)]
        );
    }

    /// `CleanStaleAutomaticSegmentsAsync`: only a hashed automatic segment
    /// of another hash goes; a restored one (no hash), a user's, and the
    /// automatic ones beside a user's of their mode stay.
    #[tokio::test]
    async fn the_stale_cleanup_keeps_hashless_and_user_held_rows() {
        use AnalysisMode::{Credits, Introduction};
        let store = InMemoryIntroSkipperStore::default();
        let item = Uuid::from_u128(1);
        let chromaprint = SegmentSource::Chromaprint;
        write(&store, Introduction, &[(0.0, 30.0)], (chromaprint, "old")).await;
        write(&store, Credits, &[(1300.0, 1400.0)], (chromaprint, "")).await;
        let cleaned = store
            .clean_stale_automatic(&[item], Credits, "new")
            .await
            .unwrap();
        assert_eq!(cleaned, 0, "a hashless row makes no staleness claim");
        store
            .change_segments(item, &|_: &ItemRows| SegmentChange {
                insert: vec![seg(Introduction, 300.0, 330.0, true)],
                ..SegmentChange::default()
            })
            .await
            .unwrap();
        let cleaned = store
            .clean_stale_automatic(&[item], Introduction, "new")
            .await
            .unwrap();
        assert_eq!(cleaned, 0, "a user's intro holds the mode");
        assert_eq!(store.segments(item).await.unwrap().len(), 3);
    }
    /// 12.0's `SegmentDtoFactory`: every valid segment, two of a mode too,
    /// each under the id the editor shows it by.
    #[test]
    fn published_keeps_every_valid_segment_under_its_id() {
        use AnalysisMode::{Commercial, Introduction, Recap};
        let item = Uuid::from_u128(1);
        let out = published(
            item,
            &[
                seg(Introduction, 50.0, 60.0, false),
                seg(Introduction, 10.0, 20.0, false),
                seg(Commercial, 300.0, 330.0, false),
                seg(Commercial, 100.0, 130.0, false),
                seg(Recap, 0.0, 0.0, false),
            ],
        );
        let shape: Vec<_> = out.iter().map(|s| (s.type_, s.start_ticks)).collect();
        assert_eq!(
            shape,
            [
                (MediaSegmentType::Intro, 100_000_000),
                (MediaSegmentType::Intro, 500_000_000),
                (MediaSegmentType::Commercial, 1_000_000_000),
                (MediaSegmentType::Commercial, 3_000_000_000),
            ]
        );
        assert_eq!(
            out[1].id,
            segment_id(&seg(Introduction, 50.0, 60.0, false)),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn the_memory_store_honours_exclusion_and_deletes() {
        let store = InMemoryIntroSkipperStore::default();
        let (season, item) = (Uuid::from_u128(9), Uuid::from_u128(1));
        assert!(
            store
                .update_timestamp(seg(AnalysisMode::Introduction, 0.0, 30.0, false))
                .await
                .unwrap()
        );
        store
            .update_timestamp(seg(AnalysisMode::Credits, 900.0, 960.0, true))
            .await
            .unwrap();
        store.set_excluded(season, item, true).await.unwrap();
        // A disabled item serves only what a user entered.
        let served = store.segments_unless_excluded(item).await.unwrap();
        assert_eq!(served, [seg(AnalysisMode::Credits, 900.0, 960.0, true)]);
        assert_eq!(store.segments(item).await.unwrap().len(), 2);
        assert_eq!(
            store.disabled_items(&[item, season]).await.unwrap(),
            HashSet::from([item])
        );
        // Enabling clears it under every season.
        store
            .set_excluded(Uuid::from_u128(8), item, true)
            .await
            .unwrap();
        store.set_excluded(season, item, false).await.unwrap();
        let disabled = store.disabled_items(&[item]).await.unwrap();
        assert!(disabled.is_empty(), "{disabled:?}");
        assert_eq!(store.segments_unless_excluded(item).await.unwrap().len(), 2);
        assert_eq!(
            store
                .delete_timestamp(item, AnalysisMode::Commercial, None)
                .await
                .unwrap(),
            0
        );
        // A mode erase keeps user input and deletes the mode's records.
        store
            .mark_analyzed(AnalysisMode::Credits, &[(item, None)], "h", "K")
            .await
            .unwrap();
        let kept = store
            .delete_mode(AnalysisMode::Introduction, true)
            .await
            .unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(
            store
                .delete_mode(AnalysisMode::Credits, true)
                .await
                .unwrap(),
            [item]
        );
        assert_eq!(store.segments(item).await.unwrap().len(), 1);
        let records = store.analysis_records(&[item]).await.unwrap();
        assert!(records.is_empty(), "{records:?}");
    }
}
