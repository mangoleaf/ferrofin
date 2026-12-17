//! The Intro Skipper's own store — the seam between the plugin's routes, the
//! detection task and the plugin's segment tier.
//!
//! Port of the plugin's database API (intro-skipper `db09359`, `Plugin.cs`):
//! per-season analyzer actions (`SetAnalyzerActionAsync` /
//! `GetAllAnalyzerActionsAsync`), detected and user-provided segments
//! (`UpdateTimestampAsync`, `GetSegmentsAsync`, `DeleteTimestamp(s)Async`) with
//! 12.0's provenance and tombstones (`1390a29`), and episodes excluded from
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
    EditOutcome, EditPlan, EditorSegment, ImageSegment, ItemRows, SegmentChange, SegmentEdit,
    plan_edit, segment_id, ticks,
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

/// One mode's state for a season (`DbSeasonState`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeasonState {
    /// The season's analyzer action for the mode.
    pub action: AnalyzerAction,
    /// The episodes the mode has analysed (with or without a result).
    pub episode_ids: HashSet<Uuid>,
    /// The configuration hash they were analysed under.
    pub config_hash: String,
    /// The keep hash they were written or last confirmed under
    /// (`ConfigHasher.Keep`): `None` until a pass writes or confirms one,
    /// empty once a re-check request found it `None`.
    pub keep_hash: Option<String>,
    /// The episodes the last settled-season reanalysis covered.
    pub settled_episode_ids: HashSet<Uuid>,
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

/// What `UpdateTimestampAsync` does with a new segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateDecision {
    /// Keep the store as it is: the segment is refused.
    Skip,
    /// Keep the store as it is: an equal segment is already stored, which
    /// counts as the write (12.0 keeps an unchanged row, `kept`).
    Keep,
    /// Add the segment (a Commercial alongside the others).
    Insert,
    /// Replace the item's segments of this mode with it.
    Replace,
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

/// `Plugin.UpdateTimestampAsync`'s rules, given every stored segment of the
/// item (its tombstones are [`within_deleted_range`]'s): a Commercial is
/// added unless an equal one exists; otherwise an analysis result never
/// replaces a user-provided segment, analysed credits that overlap the
/// stored introduction are dropped, and in Recap and Preview an analysis
/// result never replaces one of a higher-ranked source analysed under the
/// same or no hash (12.0's `ReplaceAutoSegmentsAsync`; a preview derived from
/// the credits compares sources alone).
#[must_use]
pub fn decide_update(existing: &[StoredSegment], candidate: &StoredSegment) -> UpdateDecision {
    let StoredSegment {
        mode,
        start,
        end,
        is_user_provided,
        source,
        ..
    } = *candidate;
    let same = |s: &&StoredSegment| s.mode == mode;
    if mode == AnalysisMode::Commercial {
        let duplicate = existing.iter().filter(same).any(|s| {
            (s.start - start).abs() <= SEGMENT_COMPARISON_EPSILON
                && (s.end - end).abs() <= SEGMENT_COMPARISON_EPSILON
        });
        return if duplicate {
            UpdateDecision::Keep
        } else {
            UpdateDecision::Insert
        };
    }
    if !is_user_provided && existing.iter().filter(same).any(|s| s.is_user_provided) {
        return UpdateDecision::Skip;
    }
    if mode == AnalysisMode::Credits
        && !is_user_provided
        && let Some(intro) = existing
            .iter()
            .find(|s| s.mode == AnalysisMode::Introduction)
        && start < intro.end
        && intro.start < end
    {
        return UpdateDecision::Skip;
    }
    let rank = source_rank(mode, source);
    if !is_user_provided
        && existing.iter().filter(same).any(|s| {
            !s.is_user_provided
                && source_rank(mode, s.source) > rank
                && (source == SegmentSource::CreditsDerived
                    || s.config_hash.is_empty()
                    || s.config_hash == candidate.config_hash)
        })
    {
        return UpdateDecision::Skip;
    }
    UpdateDecision::Replace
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

/// `MediaSegmentRefreshService.RefreshAsync`: replaces the plugin's published
/// segments of `item_id` with what the store serves
/// ([`IntroSkipperStore::segments_unless_excluded`]: only the user-provided
/// ones of a disabled item). Upstream's
/// `RunSegmentPluginProviders(overwrite)` deletes every provider's rows of
/// the item and re-runs the external providers; Ferrofin's
/// other segment writers (WASM plugins) manage their own rows, so only the
/// plugin's rows are replaced, with one `replace_producer_segments` call: the
/// real manager runs it as one transaction (upstream's delete and inserts are
/// separate), so a failure part-way keeps the previous rows. Two refreshes of
/// one item run one at a time (12.0's `StripedAsyncLock`, 32 stripes), so a
/// slower one cannot publish what it read before the other's change. A
/// success forgets the item's [`note_unpublished_delete`] records.
///
/// # Errors
/// A store or media-segment failure.
pub async fn refresh(
    store: &dyn IntroSkipperStore,
    media_segments: &dyn MediaSegmentManager,
    item_id: Uuid,
) -> Result<(), ServiceError> {
    static STRIPES: [tokio::sync::Mutex<()>; 32] =
        [const { tokio::sync::Mutex::const_new(()) }; 32];
    #[allow(clippy::cast_possible_truncation)]
    let _stripe = STRIPES[item_id.as_u128() as usize % STRIPES.len()]
        .lock()
        .await;
    let segments = store.segments_unless_excluded(item_id).await?;
    media_segments
        .replace_producer_segments(
            item_id,
            &provider_id(),
            None,
            &published(item_id, &segments),
        )
        .await?;
    unpublished_deletes().retain(|(item, ..)| *item != item_id);
    Ok(())
}

/// The published segments of the plugin whose delete committed while their
/// item's publish was skipped or failed, as `(item, mode, start, end)` in
/// ticks, until a [`refresh`] of the item succeeds: 12.0's pending-operation
/// guard (`HasJournaledExternalDeleteAsync`). A segment is still published
/// until then, so an editor deleting it again finds it, and this is how that
/// delete answers as done instead of matching another segment.
/// shortcut: kept in memory, so a restart forgets it; a projection journal
/// (12.0's `ProjectionExternalOperations`) would keep it.
fn unpublished_deletes() -> std::sync::MutexGuard<'static, Vec<(Uuid, AnalysisMode, i64, i64)>> {
    static DELETES: Mutex<Vec<(Uuid, AnalysisMode, i64, i64)>> = Mutex::new(Vec::new());
    DELETES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records that the item's published segment of `mode` on `start`–`end`
/// (ticks) was deleted while its publish was skipped or failed.
pub fn note_unpublished_delete(item_id: Uuid, mode: AnalysisMode, start: i64, end: i64) {
    let mut deletes = unpublished_deletes();
    if !deletes.contains(&(item_id, mode, start, end)) {
        deletes.push((item_id, mode, start, end));
    }
}

/// Whether [`note_unpublished_delete`] recorded the published segment and no
/// publish of its item has succeeded since.
#[must_use]
pub fn is_unpublished_delete(item_id: Uuid, mode: AnalysisMode, start: i64, end: i64) -> bool {
    unpublished_deletes().contains(&(item_id, mode, start, end))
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

    /// Stores a segment under [`decide_update`]'s rules
    /// (`UpdateTimestampAsync`); whether it is stored (an equal one already
    /// there counts). A user's Credits segment also drops the item from every
    /// season's Preview analysed list, together, so the next pass derives its
    /// preview from the changed credits (12.0's `ApplyChangeAsync`,
    /// `1433a8d`).
    async fn update_timestamp(&self, segment: StoredSegment) -> Result<bool, ServiceError>;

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
    /// `StageDelete`). Deleting Credits also drops the item from every
    /// season's Preview analysed list, together (`1433a8d`).
    async fn delete_timestamp(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
        range: Option<(f64, f64)>,
    ) -> Result<u64, ServiceError>;

    /// Deletes the item's automatic segments of `mode`; user-provided ones
    /// stay (`DeleteAutomaticTimestampAsync`).
    async fn delete_automatic(&self, item_id: Uuid, mode: AnalysisMode)
    -> Result<(), ServiceError>;

    /// Deletes every automatic segment of `mode`, on every item, and empties
    /// the mode's analysed lists in every season, together, so the next pass
    /// detects them again (12.0's `DeleteSegmentsByModeAsync`). The mode's
    /// tombstones go too with `erase_tombstones`; kept, they go on refusing
    /// what a user deleted. User-provided segments stay; the items that keep
    /// one of `mode`, which settles the mode for them.
    async fn delete_mode(
        &self,
        mode: AnalysisMode,
        erase_tombstones: bool,
    ) -> Result<Vec<Uuid>, ServiceError>;

    /// Deletes every segment and tombstone of the items, user-provided
    /// segments too: only for items the server no longer knows (12.0's
    /// `ForgetItemsAsync`, the clean task); how many went.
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

    /// Every item with a stored segment or tombstone.
    async fn stored_item_ids(&self) -> Result<Vec<Uuid>, ServiceError>;

    /// The season's state per mode (modes never touched are absent).
    async fn season_states(
        &self,
        season_id: Uuid,
    ) -> Result<HashMap<AnalysisMode, SeasonState>, ServiceError>;

    /// Records the episodes `mode` analysed and the configuration and keep
    /// hashes they were analysed under, keeping the action
    /// (`SetEpisodeIdsAsync`, `MarkItemsAnalyzedAsync`).
    async fn set_episode_ids(
        &self,
        season_id: Uuid,
        mode: AnalysisMode,
        episode_ids: &[Uuid],
        config_hash: &str,
        keep_hash: &str,
    ) -> Result<(), ServiceError>;

    /// Stores `keep_hash` on the season's `mode` state while it still holds
    /// `config_hash`, the hash verification judged it under, so a state
    /// rewritten in between keeps its own (`ConfirmKeepHashesAsync`).
    async fn confirm_keep_hash(
        &self,
        season_id: Uuid,
        mode: AnalysisMode,
        config_hash: &str,
        keep_hash: &str,
    ) -> Result<(), ServiceError>;

    /// The current re-check request, empty when none was ever made
    /// (`GetAnalysisRecheckRequestAsync`).
    async fn analysis_recheck_request(&self) -> Result<String, ServiceError>;

    /// Stores a new re-check request and gives every season state without a
    /// keep hash an empty one, together (`RequestAnalysisRecheckAsync`): the
    /// next pass over each season judges it by its configuration hash.
    async fn request_analysis_recheck(&self) -> Result<(), ServiceError>;

    /// Drops `episode_ids` from the season's analysed lists — of `mode`, or of
    /// every mode (`RemoveEpisodeIdAsync`, `ClearExcludedTimestampsAsync`);
    /// every season when `season_id` is `None`.
    async fn remove_episode_ids(
        &self,
        season_id: Option<Uuid>,
        mode: Option<AnalysisMode>,
        episode_ids: &[Uuid],
    ) -> Result<(), ServiceError>;

    /// Empties the season's analysed lists, of `modes` or of every mode
    /// (`EraseSeasonAsync`).
    async fn clear_episode_ids(
        &self,
        season_id: Uuid,
        modes: Option<&[AnalysisMode]>,
    ) -> Result<(), ServiceError>;

    /// Deletes the items' automatic segments of `mode`'s pass
    /// ([`belongs_to_pass`]) analysed under another hash or not valid
    /// ([`is_valid`]) (`CleanStaleAutomaticSegmentsAsync`); user-provided ones
    /// stay.
    async fn clean_stale_automatic(
        &self,
        item_ids: &[Uuid],
        mode: AnalysisMode,
        config_hash: &str,
    ) -> Result<u64, ServiceError>;

    /// Re-stamps the items' automatic segments of `mode`'s pass
    /// ([`belongs_to_pass`]) analysed under `previous_hash` with
    /// `current_hash`, and with a season, that season's
    /// `mode` state while it still holds `previous_hash`, together
    /// (`UpgradeAnalysisHashAsync`): what the chapter source check keeps.
    /// Nothing else changes.
    async fn restamp_analysis(
        &self,
        season_id: Option<Uuid>,
        mode: AnalysisMode,
        item_ids: &[Uuid],
        previous_hash: &str,
        current_hash: &str,
    ) -> Result<(), ServiceError>;

    /// Deletes the items' automatic Preview segments derived from the credits
    /// and drops the items that had one from every season's Preview analysed
    /// list, together (12.0's `ClearCreditsDerivedPreviewsAsync`): a season
    /// that no longer derives previews. The items cleared.
    async fn clear_derived_previews(&self, item_ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError>;

    /// Records that a settled-season reanalysis of `modes` covered
    /// `episode_ids` (`RecordSettleReanalysisAsync`).
    async fn record_settled(
        &self,
        season_id: Uuid,
        modes: &[AnalysisMode],
        episode_ids: &[Uuid],
    ) -> Result<(), ServiceError>;

    /// Deletes the items' automatic segments of `modes` and empties those
    /// modes' analysed lists, together (`ResetSeasonForReanalysisAsync`).
    async fn reset_season(
        &self,
        season_id: Uuid,
        episode_ids: &[Uuid],
        modes: &[AnalysisMode],
    ) -> Result<(), ServiceError>;

    /// Deletes the items' automatic segments, and their tombstones with
    /// `erase_tombstones`, and drops them from every season's analysed lists,
    /// together, so the next pass analyses them again; user-provided segments
    /// stay (12.0's `EraseItemsAsync`: the season, movie and Clear Excluded
    /// erases and a rescan erase tombstones as asked, a changed file keeps
    /// them). How many segments and tombstones went.
    async fn forget_items(
        &self,
        item_ids: &[Uuid],
        erase_tombstones: bool,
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

    /// The season (a movie's own id) the analysis takes `item_id` in
    /// (`SeasonResolver.Place`): its own season, or for an in-season special
    /// or an episode not attached to a season yet the season of its number.
    /// `None` when no season the analysis takes holds it, and by default.
    /// Upstream keeps an item's analysis records per item; here they are the
    /// season's, so the segment routes reopen and re-arm the item there.
    async fn analysis_season(&self, _item_id: Uuid) -> Result<Option<Uuid>, ServiceError> {
        Ok(None)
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
    segments: Vec<StoredSegment>,
    tombstones: Vec<StoredSegment>,
    disabled: HashSet<(Uuid, Uuid)>,
    recheck_request: String,
    overrides: HashMap<Uuid, SeasonOverrides>,
    preview_setting_migrated: bool,
    read_only: bool,
    unreadable: bool,
}

impl Memory {
    /// Drops the items from every season's Preview analysed list.
    fn reopen_preview(&mut self, item_ids: &[Uuid]) {
        for ((_, mode), state) in &mut self.states {
            if *mode == AnalysisMode::Preview {
                state.episode_ids.retain(|id| !item_ids.contains(id));
            }
        }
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

    async fn update_timestamp(&self, segment: StoredSegment) -> Result<bool, ServiceError> {
        let mut memory = self.lock()?;
        if memory.read_only {
            return Err(ServiceError::backend("intro skipper store is read-only"));
        }
        if within_deleted_range(&memory.tombstones, &segment) {
            return Ok(false);
        }
        let existing: Vec<StoredSegment> = memory
            .segments
            .iter()
            .filter(|s| s.item_id == segment.item_id)
            .cloned()
            .collect();
        match decide_update(&existing, &segment) {
            UpdateDecision::Skip => return Ok(false),
            UpdateDecision::Keep => return Ok(true),
            UpdateDecision::Replace => memory
                .segments
                .retain(|s| !(s.item_id == segment.item_id && s.mode == segment.mode)),
            UpdateDecision::Insert => {}
        }
        // A user's segment over a deleted range takes the tombstone's place.
        if segment.is_user_provided {
            memory.tombstones.retain(|t| !same_range(t, &segment));
            if segment.mode == AnalysisMode::Credits {
                memory.reopen_preview(&[segment.item_id]);
            }
        }
        memory.segments.push(segment);
        Ok(true)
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
        };
        let mut rows = seen.clone();
        editing::apply(&mut rows, &plan(&seen));
        memory.segments = others.into_iter().chain(rows.segments).collect();
        memory.tombstones = other_tombstones
            .into_iter()
            .chain(rows.tombstones)
            .collect();
        Ok(seen)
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
        if count > 0 && mode == AnalysisMode::Credits {
            memory.reopen_preview(&[item_id]);
        }
        Ok(count)
    }

    async fn delete_automatic(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
    ) -> Result<(), ServiceError> {
        self.lock()?
            .segments
            .retain(|s| !(s.item_id == item_id && s.mode == mode && !s.is_user_provided));
        Ok(())
    }

    async fn delete_mode(
        &self,
        mode: AnalysisMode,
        erase_tombstones: bool,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let mut memory = self.lock()?;
        memory
            .segments
            .retain(|s| s.mode != mode || s.is_user_provided);
        if erase_tombstones {
            memory.tombstones.retain(|t| t.mode != mode);
        }
        for ((_, state_mode), state) in &mut memory.states {
            if *state_mode == mode {
                state.episode_ids.clear();
            }
        }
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
        Ok(was != excluded)
    }

    async fn stored_item_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
        let memory = self.lock()?;
        let mut ids: Vec<Uuid> = memory
            .segments
            .iter()
            .chain(&memory.tombstones)
            .map(|s| s.item_id)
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

    async fn set_episode_ids(
        &self,
        season_id: Uuid,
        mode: AnalysisMode,
        episode_ids: &[Uuid],
        config_hash: &str,
        keep_hash: &str,
    ) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        let state = memory.states.entry((season_id, mode)).or_default();
        state.episode_ids = episode_ids.iter().copied().collect();
        config_hash.clone_into(&mut state.config_hash);
        state.keep_hash = Some(keep_hash.to_owned());
        Ok(())
    }

    async fn confirm_keep_hash(
        &self,
        season_id: Uuid,
        mode: AnalysisMode,
        config_hash: &str,
        keep_hash: &str,
    ) -> Result<(), ServiceError> {
        if let Some(state) = self.lock()?.states.get_mut(&(season_id, mode))
            && state.config_hash == config_hash
        {
            state.keep_hash = Some(keep_hash.to_owned());
        }
        Ok(())
    }

    async fn analysis_recheck_request(&self) -> Result<String, ServiceError> {
        Ok(self.lock()?.recheck_request.clone())
    }

    async fn request_analysis_recheck(&self) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        memory.recheck_request = Uuid::new_v4().simple().to_string();
        for state in memory.states.values_mut() {
            state.keep_hash.get_or_insert_default();
        }
        Ok(())
    }

    async fn remove_episode_ids(
        &self,
        season_id: Option<Uuid>,
        mode: Option<AnalysisMode>,
        episode_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        for ((season, state_mode), state) in &mut self.lock()?.states {
            if season_id.is_none_or(|s| s == *season) && mode.is_none_or(|m| m == *state_mode) {
                state.episode_ids.retain(|id| !episode_ids.contains(id));
            }
        }
        Ok(())
    }

    async fn clear_episode_ids(
        &self,
        season_id: Uuid,
        modes: Option<&[AnalysisMode]>,
    ) -> Result<(), ServiceError> {
        for ((season, mode), state) in &mut self.lock()?.states {
            if *season == season_id && modes.is_none_or(|m| m.contains(mode)) {
                state.episode_ids.clear();
            }
        }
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
        memory.segments.retain(|s| {
            !(item_ids.contains(&s.item_id)
                && belongs_to_pass(mode, s)
                && !s.is_user_provided
                && (s.config_hash != config_hash || !is_valid(s.start, s.end)))
        });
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
        Ok(cleared)
    }

    async fn restamp_analysis(
        &self,
        season_id: Option<Uuid>,
        mode: AnalysisMode,
        item_ids: &[Uuid],
        previous_hash: &str,
        current_hash: &str,
    ) -> Result<(), ServiceError> {
        let mut memory = self.lock()?;
        for segment in &mut memory.segments {
            if item_ids.contains(&segment.item_id)
                && belongs_to_pass(mode, segment)
                && !segment.is_user_provided
                && segment.config_hash == previous_hash
            {
                current_hash.clone_into(&mut segment.config_hash);
            }
        }
        if let Some(state) = season_id.and_then(|id| memory.states.get_mut(&(id, mode)))
            && state.config_hash == previous_hash
        {
            current_hash.clone_into(&mut state.config_hash);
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

    async fn reset_season(
        &self,
        season_id: Uuid,
        episode_ids: &[Uuid],
        modes: &[AnalysisMode],
    ) -> Result<(), ServiceError> {
        if episode_ids.is_empty() || modes.is_empty() {
            return Ok(());
        }
        let mut memory = self.lock()?;
        memory.segments.retain(|s| {
            !(episode_ids.contains(&s.item_id) && modes.contains(&s.mode) && !s.is_user_provided)
        });
        for ((season, mode), state) in &mut memory.states {
            if *season == season_id && modes.contains(mode) {
                state.episode_ids.clear();
            }
        }
        Ok(())
    }

    async fn forget_items(
        &self,
        item_ids: &[Uuid],
        erase_tombstones: bool,
    ) -> Result<u64, ServiceError> {
        let mut memory = self.lock()?;
        let before = memory.segments.len() + memory.tombstones.len();
        memory
            .segments
            .retain(|s| s.is_user_provided || !item_ids.contains(&s.item_id));
        if erase_tombstones {
            memory.tombstones.retain(|t| !item_ids.contains(&t.item_id));
        }
        let removed = (before - memory.segments.len() - memory.tombstones.len()) as u64;
        for state in memory.states.values_mut() {
            state.episode_ids.retain(|id| !item_ids.contains(id));
        }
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

    #[test]
    fn update_rules_follow_update_timestamp_async() {
        use AnalysisMode::{Commercial, Credits, Introduction};
        let user_intro = [seg(Introduction, 0.0, 30.0, true)];
        // Analysis never replaces a user-provided segment; the user can.
        assert_eq!(
            decide_update(&user_intro, &seg(Introduction, 1.0, 31.0, false)),
            UpdateDecision::Skip
        );
        assert_eq!(
            decide_update(&user_intro, &seg(Introduction, 1.0, 31.0, true)),
            UpdateDecision::Replace
        );
        // Analysed credits overlapping the intro are dropped; a user's are kept.
        assert_eq!(
            decide_update(&user_intro, &seg(Credits, 20.0, 60.0, false)),
            UpdateDecision::Skip
        );
        assert_eq!(
            decide_update(&user_intro, &seg(Credits, 20.0, 60.0, true)),
            UpdateDecision::Replace
        );
        assert_eq!(
            decide_update(&user_intro, &seg(Credits, 30.0, 60.0, false)),
            UpdateDecision::Replace
        );
        // Commercials accumulate, except an equal one (within the epsilon).
        let ads = [seg(Commercial, 100.0, 130.0, false)];
        assert_eq!(
            decide_update(&ads, &seg(Commercial, 100.0005, 130.0, false)),
            UpdateDecision::Keep
        );
        assert_eq!(
            decide_update(&ads, &seg(Commercial, 200.0, 230.0, false)),
            UpdateDecision::Insert
        );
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

    /// 12.0's `SourceRank` in `ReplaceAutoSegmentsAsync`: in Recap and
    /// Preview a chapter's segment stands against other analyzers under its
    /// hash or none, a derived preview never replaces another, and a user's
    /// segment outranks every source.
    #[test]
    fn recap_and_preview_rank_their_sources() {
        use AnalysisMode::{Introduction, Preview, Recap};
        let with = |mode, source, hash: &str| StoredSegment {
            source,
            config_hash: hash.to_owned(),
            ..seg(mode, 600.0, 660.0, false)
        };
        let chapter = [with(Preview, SegmentSource::Chapter, "h1")];
        for (candidate, expected) in [
            (
                with(Preview, SegmentSource::BlackFrame, "h1"),
                UpdateDecision::Skip,
            ),
            (
                with(Preview, SegmentSource::CreditsDerived, "h2"),
                UpdateDecision::Skip,
            ),
            // Analysed under another hash, the chapter's is stale.
            (
                with(Preview, SegmentSource::BlackFrame, "h2"),
                UpdateDecision::Replace,
            ),
            (
                with(Preview, SegmentSource::Chapter, "h1"),
                UpdateDecision::Replace,
            ),
        ] {
            assert_eq!(
                decide_update(&chapter, &candidate),
                expected,
                "{candidate:?}"
            );
        }
        let hashless = [with(Recap, SegmentSource::Chapter, "")];
        assert_eq!(
            decide_update(&hashless, &with(Recap, SegmentSource::Subtitle, "h2")),
            UpdateDecision::Skip
        );
        let derived = [with(Preview, SegmentSource::CreditsDerived, "h1")];
        assert_eq!(
            decide_update(&derived, &with(Preview, SegmentSource::Chromaprint, "h1")),
            UpdateDecision::Replace
        );
        // The other modes rank every source the same.
        let intro = [with(Introduction, SegmentSource::Chapter, "h1")];
        assert_eq!(
            decide_update(
                &intro,
                &with(Introduction, SegmentSource::Chromaprint, "h1")
            ),
            UpdateDecision::Replace
        );
        // A user's segment outranks a derived one for the same range, and
        // replaces it.
        let user = [seg(Preview, 600.0, 660.0, true)];
        assert_eq!(
            decide_update(&user, &with(Preview, SegmentSource::CreditsDerived, "h1")),
            UpdateDecision::Skip
        );
        assert_eq!(
            decide_update(&derived, &seg(Preview, 600.0, 660.0, true)),
            UpdateDecision::Replace
        );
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
        // A mode erase keeps user input and reopens the mode's lists.
        store
            .set_episode_ids(season, AnalysisMode::Credits, &[item], "h", "K")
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
        let states = store.season_states(season).await.unwrap();
        let listed = &states[&AnalysisMode::Credits].episode_ids;
        assert!(listed.is_empty(), "{listed:?}");
    }
}
