//! Intro Skipper extension controllers — the plugin API surface a Jellyfin
//! client (and the plugin's own dashboard pages) call to read/write skip
//! timestamps, drive re-scans and inject the skip-button CSS.
//!
//! Ports the routes of the upstream Intro Skipper plugin's five controllers
//! (`SkipIntro`, `SegmentEditor`, `SkipButtonCss`, `Troubleshooting`,
//! `Visualization`) plus the `FileTransformation` registration hook it depends
//! on. In Jellyfin these live in a dynamically-loaded plugin; Ferrofin compiles
//! the extension in, so the routes are served here over the same managers the
//! rest of the API uses.
//!
//! **Data-model mapping.** As upstream, the plugin keeps its own segment tier
//! (detected and user-provided timestamps, season state, disabled episodes —
//! Ferrofin-owned tables behind [`ferrofin_traits::intro_skipper`]) plus an
//! on-disk fingerprint cache. A "timestamp" read/write here is a read/write of
//! that tier; what clients play against is published into the core
//! `MediaSegments` table under Jellyfin's provider id for the plugin (the MD5
//! of `intro skipper`), with the plugin `AnalysisMode` mapped onto
//! [`MediaSegmentType`]:
//!
//! | `AnalysisMode` | [`MediaSegmentType`] |
//! |----------------|----------------------|
//! | Introduction   | `Intro`              |
//! | Credits        | `Outro`              |
//! | Preview        | `Preview`            |
//! | Recap          | `Recap`              |
//! | Commercial     | `Commercial`         |

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::branding::BrandingOptions;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::intro_skipper::{AnalysisMode, AnalyzerAction, SegmentSource, SupportBundle};
use ferrofin_model::media_segments::{MediaSegmentDto, MediaSegmentType};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::{
    self as intro_store, EditOutcome, EditorSegment, ItemRows, SeasonOverrides, SegmentEdit,
    StoredSegment, SupportBundleHost,
};
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_util::ticks::TICKS_PER_SECOND_F64;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::{RequireAdmin, RequireAdminWithDefault, RequireAuth};
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{DotnetGuid, JsonBody, JsonSeqBody, Query};
use crate::state::AppState;

/// The compiled-in Intro Skipper extension id (mirrors `EXTENSION_ID` in
/// `ferrofin-extensions` — the upstream plugin's GUID, which the plugin's own
/// dashboard app and client integrations hardcode).
const INTRO_SKIPPER_ID: Uuid = Uuid::from_u128(0xc83d_86bb_a1e0_4c35_a113_e210_1cf4_ee6b);

/// The skip-button CSS `@import` the plugin injects into server branding.
const IMPORT_STRING: &str = r#"@import url("https://cdn.jsdelivr.net/gh/intro-skipper/intro-skipper-css@main/skip-button.min.css");"#;

// ---------------------------------------------------------------------------
// Mode ↔ segment-type ↔ name helpers
// ---------------------------------------------------------------------------

/// The kind a stored item names (its full CLR type name).
fn kind_of(item: &BaseItemEntity) -> Option<BaseItemKind> {
    BaseItemKind::from_stored_type_name(&item.type_)
}

/// Whether an item is an Episode or Movie — the kinds the plugin's timestamp
/// routes accept.
fn is_episode_or_movie(item: &BaseItemEntity) -> bool {
    matches!(
        kind_of(item),
        Some(BaseItemKind::Episode | BaseItemKind::Movie)
    )
}

/// The season the plugin keeps `item`'s state under: an episode's season,
/// else the item itself (a movie is its own season).
fn season_key(item: &BaseItemEntity, item_id: Uuid) -> Uuid {
    (kind_of(item) == Some(BaseItemKind::Episode))
        .then(|| {
            item.season_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
        })
        .flatten()
        .unwrap_or(item_id)
}

#[allow(clippy::cast_precision_loss)]
fn ticks_to_secs(ticks: i64) -> f64 {
    ticks as f64 / TICKS_PER_SECOND_F64
}

// ---------------------------------------------------------------------------
// Wire DTOs (local to these handlers — the plugin's contract types)
// ---------------------------------------------------------------------------

/// A single skippable region, in seconds. Mirrors the plugin `Segment`; `Valid`
/// is the computed `End > 0 && End > Start` flag it exposes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Segment {
    #[serde(default, with = "ferrofin_model::json::guid")]
    episode_id: Uuid,
    start: f64,
    end: f64,
    #[serde(default)]
    valid: bool,
}

impl Segment {
    /// Builds an output segment, computing `Valid` the way the plugin does.
    fn output(episode_id: Uuid, start: f64, end: f64) -> Self {
        Self {
            episode_id,
            start,
            end,
            valid: intro_store::is_valid(start, end),
        }
    }
}

/// The per-mode timestamp bundle for an episode (`TimeStamps` upstream).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TimeStamps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    introduction: Option<Segment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credits: Option<Segment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recap: Option<Segment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preview: Option<Segment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commercial: Option<Segment>,
}

/// Whether a detection scan is running (10.11's `ScanStatusResponse`). Note
/// the plugin serialises this one type as camelCase, unlike its others.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanStatusResponse {
    is_running: bool,
}

/// One season's scan (12.0's `ScanStatusResponse`, camelCase as 10.11's).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SeasonScanStatusResponse {
    /// A pass in flight, or a manual scan or library pass pending.
    is_running: bool,
    /// The season's own manual scan is pending or running.
    is_queued: bool,
    /// The season's most recent completed manual scan failed.
    failed: bool,
}

/// An episode's id and name for the visualization list (`EpisodeVisualization`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct EpisodeVisualization {
    #[serde(with = "ferrofin_model::json::guid")]
    id: Uuid,
    name: String,
}

/// Query for `POST /MediaSegmentsApi/{itemId}` (`[Required] string providerId`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSegmentQuery {
    #[serde(default)]
    provider_id: Option<String>,
}

/// Request body for `POST /MediaSegmentsApi/{itemId}` — a segment to create. The
/// item id comes from the path, and `Id` is server-assigned, so both default;
/// only `Type`/`StartTicks`/`EndTicks` are meaningful.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SegmentInput {
    #[serde(rename = "Type")]
    type_: MediaSegmentType,
    start_ticks: i64,
    end_ticks: i64,
}

/// Query for `POST /Intros/EraseTimestamps` — the mode to erase.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EraseQuery {
    #[serde(default)]
    mode: Option<AnalysisMode>,
    /// Also erase the cached fingerprints (`bool eraseCache = false`).
    #[serde(default)]
    erase_cache: Option<bool>,
    /// Also erase the mode's tombstones (`bool eraseTombstones = true`).
    #[serde(default)]
    erase_tombstones: Option<bool>,
}

/// Query for the season/movie erase: `bool eraseCache = false`,
/// `bool eraseTombstones = true`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EraseSeasonQuery {
    #[serde(default)]
    erase_cache: Option<bool>,
    #[serde(default)]
    erase_tombstones: Option<bool>,
}

/// Query for `POST /Intros/ExcludedTimestamps/Clear`:
/// `bool eraseTombstones = true`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EraseTombstonesQuery {
    #[serde(default)]
    erase_tombstones: Option<bool>,
}

/// Query for `POST /Intros/RebuildDatabase`:
/// `bool forceCleanOnBackupFailure = false`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RebuildQuery {
    #[serde(default)]
    force_clean_on_backup_failure: Option<bool>,
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Publishes `items`' segments when `UpdateMediaSegments` is on
/// (`MediaSegmentRefreshService.RefreshAsync`, `suppressErrors: true`: a
/// failure is logged and the request still succeeds — the tier already
/// changed, and the next refresh repairs the published rows).
async fn publish(state: &AppState, items: &[Uuid]) {
    if state
        .intro_skipper_analysis
        .settings()
        .await
        .update_media_segments
    {
        for &item_id in items {
            if let Err(err) = intro_store::refresh(
                state.intro_skipper.as_ref(),
                state.media_segments.as_ref(),
                item_id,
            )
            .await
            {
                tracing::error!(%err, %item_id, "intro skipper: publishing media segments failed");
            }
        }
    }
}

/// The extension's version string (falls back to `0.0.0.0` if unknown).
async fn plugin_version(state: &AppState) -> String {
    state
        .plugins
        .get_plugin(INTRO_SKIPPER_ID)
        .await
        .ok()
        .flatten()
        .map_or_else(|| "0.0.0.0".to_owned(), |d| d.version)
}

/// A season's episodes (empty if the season has none). By ancestry, not
/// `ParentId`: an episode of a virtual season is stored under its series and
/// has its season among its ancestors (`Episode.GetAncestorIds()`), so a
/// series without season folders keeps its intros here.
async fn season_episodes(
    state: &AppState,
    season_id: Uuid,
) -> Result<Vec<BaseItemEntity>, ApiError> {
    let query = InternalItemsQuery {
        ancestor_ids: vec![season_id],
        include_item_types: vec![BaseItemKind::Episode],
        ..InternalItemsQuery::default()
    };
    Ok(state.library.get_item_list(&query).await?)
}

/// The item's timestamps from the plugin's tier, one per mode — the
/// earliest-starting (`Plugin.GetTimestampsAsync`).
async fn timestamps_for(state: &AppState, item_id: Uuid) -> Result<TimeStamps, ApiError> {
    let segments = state.intro_skipper.segments(item_id).await?;
    let mut ts = TimeStamps::default();
    for (mode, s) in intro_store::timestamps(&segments) {
        let seg = Segment::output(item_id, s.start, s.end);
        match mode {
            AnalysisMode::Introduction => ts.introduction = Some(seg),
            AnalysisMode::Credits => ts.credits = Some(seg),
            AnalysisMode::Recap => ts.recap = Some(seg),
            AnalysisMode::Preview => ts.preview = Some(seg),
            AnalysisMode::Commercial => ts.commercial = Some(seg),
            AnalysisMode::Unrecognized(_) => {}
        }
    }
    Ok(ts)
}

// ---------------------------------------------------------------------------
// SkipIntro controller
// ---------------------------------------------------------------------------
//
// `SkipIntroController` is `[Authorize]` and its three writes add
// `RequiresElevation`, so they need both: the administrator role and the
// default policy's remote-access check, which bare elevation (the other four
// controllers) skips.

/// `POST /Episode/{Id}/Timestamps` — replace an episode/movie's user timestamps.
///
/// Port of `SkipIntroController.UpdateTimestampsAsync`: each present, valid
/// (`End > 0`, after `Start`) mode replaces that provider/type's stored segment. 404 when the
/// item is not an Episode or Movie.
async fn update_timestamps(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
    Path(DotnetGuid(id)): Path<DotnetGuid>,
    JsonBody(timestamps): JsonBody<TimeStamps>,
) -> Result<StatusCode, ApiError> {
    let Some(item) = state.library.get_item_by_id(id).await? else {
        return Err(ApiError::NotFound(format!("item {id}")));
    };
    if !is_episode_or_movie(&item) {
        return Err(ApiError::NotFound(format!(
            "item {id} is not an episode/movie"
        )));
    }

    // `UpdateTimestampsAsync`: each valid (`End > 0`, after `Start`) mode is stored as
    // user-provided — analysis never replaces it — then published.
    let modes = [
        (AnalysisMode::Introduction, timestamps.introduction),
        (AnalysisMode::Credits, timestamps.credits),
        (AnalysisMode::Recap, timestamps.recap),
        (AnalysisMode::Preview, timestamps.preview),
        (AnalysisMode::Commercial, timestamps.commercial),
    ];
    for (mode, segment) in modes {
        let Some(seg) = segment.filter(|s| intro_store::is_valid(s.start, s.end)) else {
            continue;
        };
        state
            .intro_skipper
            .update_timestamp(StoredSegment {
                item_id: id,
                mode,
                start: seg.start,
                end: seg.end,
                is_user_provided: true,
                source: SegmentSource::User,
                config_hash: String::new(),
            })
            .await?;
    }
    publish(&state, &[id]).await;

    Ok(StatusCode::NO_CONTENT)
}

/// `GET /Episode/{Id}/Timestamps` — an episode/movie's stored timestamps.
async fn get_timestamps(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    Path(DotnetGuid(id)): Path<DotnetGuid>,
) -> Result<Json<TimeStamps>, ApiError> {
    let Some(item) = state.library.get_item_by_id(id).await? else {
        return Err(ApiError::NotFound(format!("item {id}")));
    };
    if !is_episode_or_movie(&item) {
        return Err(ApiError::NotFound(format!(
            "item {id} is not an episode/movie"
        )));
    }
    Ok(Json(timestamps_for(&state, id).await?))
}

/// `GET /Episode/{id}/IntroSkipperSegments` — a mode→segment dictionary of all
/// skippable regions (the shape the web skip-button script polls).
async fn get_skippable_segments(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    Path(DotnetGuid(id)): Path<DotnetGuid>,
) -> Result<Json<std::collections::BTreeMap<AnalysisMode, Segment>>, ApiError> {
    let segments = state.intro_skipper.segments(id).await?;
    let out = intro_store::timestamps(&segments)
        .into_iter()
        .map(|(mode, s)| (mode, Segment::output(id, s.start, s.end)))
        .collect();
    Ok(Json(out))
}

/// `POST /Intros/EraseTimestamps` — erase the automatic segments of one mode.
///
/// Port of `SkipIntroController.ResetIntroTimestamps` (12.0,
/// `SegmentEraser.EraseModeAsync`): `[FromQuery] AnalysisMode mode` is
/// non-nullable, so an absent one is `Introduction` and an undefined one a
/// 400. The mode's analysed lists empty with its segments, so the next pass
/// detects it again; user-provided segments stay (PR 1091). The published
/// rows follow at once, as 12.0's projection does (when
/// `UpdateMediaSegments` is on): the mode's go, then the items that kept a
/// user segment of it are republished.
/// `eraseCache` also erases the mode's cached fingerprints (Introduction and
/// Credits only, as upstream); `eraseTombstones` (default on) the segments
/// of the mode a user deleted, so detection may store them again.
async fn erase_timestamps(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
    Query(query): Query<EraseQuery>,
) -> Result<StatusCode, ApiError> {
    let mode = query.mode.unwrap_or(AnalysisMode::Introduction);
    let Some(kind) = intro_store::segment_type(mode) else {
        return Err(ApiError::BadRequest(format!(
            "mode: The value '{}' is invalid.",
            mode.value()
        )));
    };
    let kept = state
        .intro_skipper
        .delete_mode(mode, query.erase_tombstones != Some(false))
        .await?;
    if query.erase_cache == Some(true)
        && matches!(mode, AnalysisMode::Introduction | AnalysisMode::Credits)
    {
        state
            .intro_skipper_analysis
            .erase_cache(None, Some(mode))
            .await?;
    }
    if state
        .intro_skipper_analysis
        .settings()
        .await
        .update_media_segments
    {
        state
            .media_segments
            .delete_all_provider_segments(&intro_store::provider_id(), Some(kind))
            .await?;
        publish(&state, &kept).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /Intros/RebuildDatabase` — rebuild the plugin's tier.
///
/// Port of `SkipIntroController.RebuildDatabase` (12.0): upstream backs up its
/// rows, recreates its database and restores only valid segments, a user's
/// before a tombstone before an analysed one of the same range
/// ([`intro_store::IntroSkipperStore::rebuild`]). Ferrofin's tables are
/// migration-managed, so the observable effect is the prune. A row that
/// cannot be read answers `409` and changes nothing, unless
/// `forceCleanOnBackupFailure` discards it. Not published, as upstream does
/// not refresh.
async fn rebuild_database(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
    Query(query): Query<RebuildQuery>,
) -> Result<axum::response::Response, ApiError> {
    let force = query.force_clean_on_backup_failure == Some(true);
    let Some(pruned) = state.intro_skipper.rebuild(force).await? else {
        return Ok((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "message": "The existing database could not be read for backup. Repeat the request with forceCleanOnBackupFailure=true to discard what cannot be read and rebuild."
            })),
        )
            .into_response());
    };
    tracing::info!(pruned, "intro skipper: database rebuilt");
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /Intros/RecheckAnalysis` — requests a re-check of every analysis
/// that exists now: the next pass over each season judges it by its
/// configuration hash even while existing analysis is kept, so a result whose
/// settings changed reruns and the rest are kept again. Queues no pass
/// (`SkipIntroController.RecheckAnalysis`, PR 1197).
async fn recheck_analysis(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
) -> Result<StatusCode, ApiError> {
    state.intro_skipper.request_analysis_recheck().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// SegmentEditor controller
// ---------------------------------------------------------------------------

/// `GET /MediaSegmentsApi` — plugin metadata (version).
async fn segment_editor_metadata(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "version": plugin_version(&state).await }))
}

/// `POST /MediaSegmentsApi/{itemId}` — create/replace a segment for an item.
///
/// Port of `SegmentEditorController.CreateSegmentAsync`: the segment is stored
/// as user-provided in the plugin's tier (`UpdateTimestampAsync`), then
/// `MediaSegmentEditorService.CreateOrReplaceSegmentAsync` writes it under the
/// plugin's provider id — replacing the item's other segments of that type
/// (any provider), or, for a Commercial, skipping an identical one; an item
/// that is not a video or audio keeps the tier row and publishes nothing. The
/// `providerId` query is `[Required]` (400 when absent) but not used for the
/// write.
async fn create_segment(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<CreateSegmentQuery>,
    JsonBody(segment): JsonBody<SegmentInput>,
) -> Result<StatusCode, ApiError> {
    if query.provider_id.is_none() {
        return Err(ApiError::BadRequest("providerId is required".to_owned()));
    }
    if state.library.get_item_by_id(item_id).await?.is_none() {
        return Err(ApiError::NotFound(format!("item {item_id}")));
    }
    let Some(mode) = intro_store::segment_mode(segment.type_) else {
        return Err(ApiError::BadRequest(format!(
            "segment type {:?} has no analysis mode",
            segment.type_
        )));
    };
    state
        .intro_skipper
        .update_timestamp(StoredSegment {
            item_id,
            mode,
            start: ticks_to_secs(segment.start_ticks),
            end: ticks_to_secs(segment.end_ticks),
            is_user_provided: true,
            source: SegmentSource::User,
            config_hash: String::new(),
        })
        .await?;
    state
        .intro_skipper_analysis
        .create_or_replace_segment(&MediaSegmentDto {
            id: Uuid::nil(),
            item_id,
            type_: segment.type_,
            start_ticks: segment.start_ticks,
            end_ticks: segment.end_ticks,
        })
        .await?;
    Ok(StatusCode::OK)
}

/// Query for `DELETE /MediaSegmentsApi/{segmentId}` (both `[Required]`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteSegmentQuery {
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    item_id: Option<Uuid>,
    #[serde(default, rename = "type")]
    type_: Option<String>,
}

/// 12.0's correlated arm of the editor delete: the plugin's own segment (or
/// tombstone) under the id, which its published segment shares; `None` when
/// the item has none. A type that contradicts it is `400`; a tombstone is
/// already deleted, and the item is published again, as 12.0 re-projects it.
async fn delete_own_segment(
    state: &AppState,
    item_id: Uuid,
    segment_id: Uuid,
    mode: AnalysisMode,
) -> Result<Option<Response>, ApiError> {
    let Some(row) = state
        .intro_skipper
        .item_rows(item_id)
        .await?
        .find(segment_id)
    else {
        return Ok(None);
    };
    let (Some(actual), Some(expected)) = (
        intro_store::segment_type(row.segment.mode),
        intro_store::segment_type(mode),
    ) else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    if actual != expected {
        return Ok(Some(message(
            StatusCode::BAD_REQUEST,
            format!(
                "Segment '{}' is {}, not the requested type '{}'.",
                segment_id.hyphenated(),
                type_name(actual),
                type_name(expected)
            ),
        )));
    }
    let season = state
        .library
        .get_item_by_id(item_id)
        .await?
        .map_or(item_id, |item| season_key(&item, item_id));
    let edit = SegmentEdit::Delete { id: segment_id };
    let Some(changed) = apply_edit(state, season, item_id, &edit, &|_| true).await? else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    let ok = |_: &[EditorSegment]| StatusCode::OK.into_response();
    Ok(Some(answer(changed, ok, ok)))
}

/// `DELETE /MediaSegmentsApi/{segmentId}` — delete one segment.
///
/// Port of `SegmentEditorController.DeleteSegmentAsync`: the plugin's own
/// segment under the id goes as [`delete_own_segment`] deletes it. Otherwise
/// the matching row of
/// the plugin's tier goes first (by type, and by the published segment's
/// bounds when it exists; a Commercial needs them), an analysed one kept as a
/// tombstone so analysis does not store it again (12.0, `1390a29`), then the
/// published segment.
/// Then the episode leaves the mode's analysed list (`RemoveEpisodeIdAsync`),
/// so the next analysis treats it as not analysed. Another provider's
/// published segment is deleted on its own: it says nothing about the
/// plugin's rows or analysis (12.0, `8d2b7a5`).
async fn delete_segment(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(segment_id)): Path<DotnetGuid>,
    Query(query): Query<DeleteSegmentQuery>,
) -> Result<Response, ApiError> {
    let (Some(item_id), Some(type_)) = (query.item_id, query.type_) else {
        return Err(ApiError::BadRequest(
            "itemId and type are required".to_owned(),
        ));
    };
    let mode = match type_.to_ascii_lowercase().as_str() {
        "intro" => AnalysisMode::Introduction,
        "recap" => AnalysisMode::Recap,
        "preview" => AnalysisMode::Preview,
        "outro" | "credits" => AnalysisMode::Credits,
        "commercial" => AnalysisMode::Commercial,
        _ => {
            return Err(ApiError::BadRequest(format!(
                "Unknown segment type '{type_}'"
            )));
        }
    };
    // `EditorDeleteSegmentIntent`'s validation: an empty item or segment id
    // addresses nothing (`EmptyItemId`, `EmptySegmentId`: `404`).
    if item_id.is_nil() || segment_id.is_nil() {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    if let Some(response) = delete_own_segment(&state, item_id, segment_id, mode).await? {
        return Ok(response);
    }
    let existing = state
        .media_segments
        .get_segments(item_id, None, false)
        .await?
        .into_iter()
        .find(|s| s.id == segment_id);
    if existing.is_some()
        && !state
            .media_segments
            .get_producer_segments(item_id, &intro_store::provider_id())
            .await?
            .iter()
            .any(|s| s.id == segment_id)
    {
        state.media_segments.delete_segment(segment_id).await?;
        return Ok(StatusCode::OK.into_response());
    }
    let range = existing
        .as_ref()
        .map(|s| (ticks_to_secs(s.start_ticks), ticks_to_secs(s.end_ticks)));
    if range.is_none() && mode == AnalysisMode::Commercial {
        return Err(ApiError::NotFound(format!("segment {segment_id}")));
    }
    // The tier row goes first; if the published delete then fails, it is put
    // back as it was, its tombstone gone, as upstream rolls back.
    let removed: Vec<StoredSegment> = state
        .intro_skipper
        .segments(item_id)
        .await?
        .into_iter()
        .filter(|s| {
            s.mode == mode
                && range.is_none_or(|(start, end)| {
                    (s.start - start).abs() <= intro_store::SEGMENT_COMPARISON_EPSILON
                        && (s.end - end).abs() <= intro_store::SEGMENT_COMPARISON_EPSILON
                })
        })
        .collect();
    state
        .intro_skipper
        .delete_timestamp(item_id, mode, range)
        .await?;
    if let Err(err) = state.media_segments.delete_segment(segment_id).await {
        if let Err(restore) = state.intro_skipper.undelete(&removed).await {
            tracing::error!(%restore, %item_id, "intro skipper: could not restore a segment after a failed delete");
        }
        return Err(err.into());
    }
    let season_id = state
        .library
        .get_item_by_id(item_id)
        .await?
        .map_or(item_id, |item| season_key(&item, item_id));
    state
        .intro_skipper
        .remove_episode_ids(Some(season_id), Some(mode), &[item_id])
        .await?;
    Ok(StatusCode::OK.into_response())
}

// ---------------------------------------------------------------------------
// The segment editor's changes (12.0's `SegmentsController` and the editor
// image of `SegmentEditorController`)
// ---------------------------------------------------------------------------
//
// Every change goes through `IntroSkipperStore::change_segments`, which works
// it out (`intro_store::plan_edit`) from the item's rows in the transaction
// that applies it, as 12.0's `SegmentChange.ApplyAsync` does. Then the item is
// published at once (12.0's immediate projection); there is no journal here,
// so a publish skipped while `UpdateMediaSegments` is off, or failed, waits for
// the next refresh of the item (a Media Segment Scan publishes every item).

/// A segment as the plural segments API shows it (12.0's `SegmentDto`):
/// seconds, and the mode and source by name.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct SegmentDto {
    #[serde(with = "ferrofin_model::json::guid")]
    id: Uuid,
    #[serde(rename = "Type")]
    type_: AnalysisMode,
    start: f64,
    end: f64,
    source: SegmentSource,
    suppressed: bool,
}

impl SegmentDto {
    /// `SegmentDto.FromDbSegment`, from the row's ticks.
    fn of(row: &EditorSegment) -> Self {
        Self {
            id: row.id,
            type_: row.segment.mode,
            start: ticks_to_secs(intro_store::ticks(row.segment.start)),
            end: ticks_to_secs(intro_store::ticks(row.segment.end)),
            source: row.segment.source,
            suppressed: row.suppressed,
        }
    }
}

/// `SegmentEditorController.ToMediaSegment`; a row of an unnamed mode has no
/// media segment.
fn media_segment(item_id: Uuid, row: &EditorSegment) -> Option<MediaSegmentDto> {
    Some(MediaSegmentDto {
        id: row.id,
        item_id,
        type_: intro_store::segment_type(row.segment.mode)?,
        start_ticks: intro_store::ticks(row.segment.start),
        end_ticks: intro_store::ticks(row.segment.end),
    })
}

/// The body of a change's `202 Accepted` (12.0's `SegmentChangeAcceptedResponse`):
/// committed, its publishing `Pending` or `Skipped`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct SegmentChangeAccepted {
    change_status: &'static str,
    projection: &'static str,
    segments: Vec<SegmentDto>,
}

/// Request body of `POST /Episode/{itemId}/Segments` (12.0's
/// `CreateSegmentRequest`): `Type` is `[JsonRequired]`, an omitted bound 0.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CreateSegmentRequest {
    #[serde(rename = "Type")]
    type_: AnalysisMode,
    #[serde(default)]
    start: f64,
    #[serde(default)]
    end: f64,
}

/// Request body of `PUT /Episode/{itemId}/Segments/{segmentId}` (12.0's
/// `UpdateSegmentRequest`, `b8908d5`): an omitted `Type` keeps the segment's.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UpdateSegmentRequest {
    #[serde(default)]
    start: f64,
    #[serde(default)]
    end: f64,
    #[serde(default, rename = "Type")]
    type_: Option<AnalysisMode>,
}

/// One element of `PUT /MediaSegmentsApi/{itemId}`'s body: a Jellyfin
/// `MediaSegmentDto`, every member defaulting as the C# class's do.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ImageSegmentInput {
    #[serde(default, with = "ferrofin_model::json::guid")]
    id: Uuid,
    #[serde(default, with = "ferrofin_model::json::guid")]
    item_id: Uuid,
    #[serde(default, rename = "Type")]
    type_: MediaSegmentType,
    #[serde(default)]
    start_ticks: i64,
    #[serde(default)]
    end_ticks: i64,
}

/// Query of `GET /Episode/{itemId}/Segments`: `bool includeSuppressed = false`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SegmentsQuery {
    #[serde(default)]
    include_suppressed: Option<bool>,
}

/// A media-segment type's name, as C# writes an enum (its number when it has
/// no name).
fn type_name(kind: MediaSegmentType) -> String {
    match serde_json::to_value(kind) {
        Ok(serde_json::Value::String(name)) => name,
        Ok(other) => other.to_string(),
        Err(_) => format!("{kind:?}"),
    }
}

/// An ASP.NET `ObjectResult` of a message: the status, and the message as a
/// JSON string.
fn message(status: StatusCode, text: impl Into<String>) -> Response {
    (status, Json(text.into())).into_response()
}

/// `MediaItemHelper.FindSupported`: the item, when it is an episode or a
/// movie; else `NotFound()`.
async fn supported_item(state: &AppState, item_id: Uuid) -> Result<BaseItemEntity, ApiError> {
    match state.library.get_item_by_id(item_id).await? {
        Some(item) if is_episode_or_movie(&item) => Ok(item),
        _ => Err(ApiError::Problem(ProblemStatus::NotFound)),
    }
}

/// `TickConversions.IsValidTickRange`.
fn valid_ticks(start: i64, end: i64) -> bool {
    start >= 0 && end > start
}

/// `TickConversions.TryFromSecondsRange`: both bounds whole ticks (finite, not
/// negative, below `long.MaxValue`) with the end after the start; the bounds
/// as seconds of those ticks.
fn seconds_range(start: f64, end: f64) -> Option<(f64, f64)> {
    #[allow(clippy::cast_precision_loss)]
    let tick = |seconds: f64| {
        (seconds.is_finite()
            && seconds >= 0.0
            && (seconds * 10_000_000.0).round_ties_even() < i64::MAX as f64)
            .then(|| intro_store::ticks(seconds))
    };
    let (start, end) = (tick(start)?, tick(end)?);
    valid_ticks(start, end).then(|| (ticks_to_secs(start), ticks_to_secs(end)))
}

/// `SegmentRevision.Compute`: the SHA-256 of every row of the item,
/// tombstones too, by id, as upper-case hex.
fn revision(rows: &ItemRows) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    let mut lines: Vec<String> = rows
        .editor_view(true)
        .iter()
        .map(|row| {
            format!(
                "{}|{}|{}|{}|{}|{}\n",
                row.id.hyphenated(),
                row.segment.mode.value(),
                intro_store::ticks(row.segment.start),
                intro_store::ticks(row.segment.end),
                row.segment.source.value(),
                u8::from(row.suppressed)
            )
        })
        .collect();
    lines.sort_unstable();
    let digest = sha2::Sha256::digest(lines.concat().as_bytes());
    digest.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02X}");
        hex
    })
}

/// The `ETag` of a revision.
fn etag(revision: &str) -> (axum::http::HeaderName, String) {
    (axum::http::header::ETAG, format!("\"{revision}\""))
}

/// `ProjectionState`: how a committed change reached `MediaSegments`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Projection {
    Applied,
    Pending,
    Skipped,
}

/// Publishes the item after a change (12.0's immediate projection): skipped
/// while `UpdateMediaSegments` is off; a failure is logged and leaves it
/// pending.
async fn project(state: &AppState, item_id: Uuid) -> Projection {
    if !state
        .intro_skipper_analysis
        .settings()
        .await
        .update_media_segments
    {
        return Projection::Skipped;
    }
    match intro_store::refresh(
        state.intro_skipper.as_ref(),
        state.media_segments.as_ref(),
        item_id,
    )
    .await
    {
        Ok(()) => Projection::Applied,
        Err(err) => {
            tracing::warn!(%err, %item_id, "intro skipper: publishing an edited item failed; its next refresh publishes it");
            Projection::Pending
        }
    }
}

/// What a change came to, and how it reached `MediaSegments`.
struct ChangeResult {
    outcome: EditOutcome,
    projection: Projection,
}

/// Applies `edit` to the item (12.0's `SegmentChange.ApplyAsync`) unless
/// `allow` refuses the rows it meets (`None`), then does the analysis
/// bookkeeping under `season`, the season the item's state is kept under
/// (the item leaves the reopened modes' analysed lists; a restored segment's
/// mode counts it analysed again when its season was analysed under the
/// segment's hash, `RestoreSegmentCoreAsync`) and publishes the item. An id
/// that names nothing publishes nothing.
async fn apply_edit(
    state: &AppState,
    season: Uuid,
    item_id: Uuid,
    edit: &SegmentEdit,
    allow: &(dyn Fn(&ItemRows) -> bool + Send + Sync),
) -> Result<Option<ChangeResult>, ApiError> {
    let seen = state
        .intro_skipper
        .change_segments(item_id, &|rows| {
            if allow(rows) {
                intro_store::plan_edit(rows, item_id, edit).change
            } else {
                intro_store::SegmentChange::default()
            }
        })
        .await?;
    if !allow(&seen) {
        return Ok(None);
    }
    let plan = intro_store::plan_edit(&seen, item_id, edit);
    if matches!(plan.outcome, EditOutcome::Changed(_)) {
        if plan.reopen.len() == AnalysisMode::ALL.len() {
            state
                .intro_skipper
                .remove_episode_ids(Some(season), None, &[item_id])
                .await?;
        } else {
            for &mode in &plan.reopen {
                state
                    .intro_skipper
                    .remove_episode_ids(Some(season), Some(mode), &[item_id])
                    .await?;
            }
        }
        if let Some((mode, hash)) = &plan.rearm
            && let Some(analysed) = state.intro_skipper.season_states(season).await?.get(mode)
            && analysed.config_hash == *hash
            && !analysed.episode_ids.contains(&item_id)
        {
            let mut ids: Vec<Uuid> = analysed.episode_ids.iter().copied().collect();
            ids.push(item_id);
            // The state keeps its keep hash. shortcut: one the season never
            // had is written empty, as a re-check request would leave it, so
            // the next pass judges the mode by the current settings; an
            // `Option` keep hash on `set_episode_ids` would keep it unset.
            let keep = analysed.keep_hash.as_deref().unwrap_or_default();
            state
                .intro_skipper
                .set_episode_ids(season, *mode, &ids, hash, keep)
                .await?;
        }
    }
    let projection = if plan.outcome == EditOutcome::Missing {
        Projection::Applied
    } else {
        project(state, item_id).await
    };
    Ok(Some(ChangeResult {
        outcome: plan.outcome,
        projection,
    }))
}

/// `SegmentChangeHttp.Map`: a change published at once answers with
/// `applied`, one whose publishing is pending or skipped `202` with
/// [`SegmentChangeAccepted`]; one the rows already held answers with
/// `unchanged`, and an id naming nothing `NotFound()`.
fn answer(
    changed: ChangeResult,
    applied: impl FnOnce(&[EditorSegment]) -> Response,
    unchanged: impl FnOnce(&[EditorSegment]) -> Response,
) -> Response {
    match changed.outcome {
        EditOutcome::Changed(rows) if changed.projection != Projection::Applied => (
            StatusCode::ACCEPTED,
            Json(SegmentChangeAccepted {
                change_status: "Accepted",
                projection: if changed.projection == Projection::Skipped {
                    "Skipped"
                } else {
                    "Pending"
                },
                segments: rows.iter().map(SegmentDto::of).collect(),
            }),
        )
            .into_response(),
        EditOutcome::Changed(rows) => applied(&rows),
        EditOutcome::Unchanged(rows) => unchanged(&rows),
        EditOutcome::Missing => ApiError::Problem(ProblemStatus::NotFound).into_response(),
    }
}

/// `NotFound()`.
fn not_found(_: &[EditorSegment]) -> Response {
    ApiError::Problem(ProblemStatus::NotFound).into_response()
}

/// The one segment a change answers with, as a `SegmentDto`.
fn single(status: StatusCode) -> impl FnOnce(&[EditorSegment]) -> Response {
    move |rows| match rows.first() {
        Some(row) => (status, Json(SegmentDto::of(row))).into_response(),
        None => ApiError::Problem(ProblemStatus::NotFound).into_response(),
    }
}

/// `GET /Episode/{itemId}/Segments` — an item's stored segments, and its
/// tombstones with `includeSuppressed=true`, by mode then start.
///
/// Port of 12.0's `SegmentsController.GetSegments`: `[Authorize]` and
/// `RequiresElevation`, `404` for an item that is not an episode or movie,
/// whatever the item's disabled flag says.
async fn get_episode_segments(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<SegmentsQuery>,
) -> Result<Json<Vec<SegmentDto>>, ApiError> {
    supported_item(&state, item_id).await?;
    let rows = state.intro_skipper.item_rows(item_id).await?;
    Ok(Json(
        rows.editor_view(query.include_suppressed == Some(true))
            .iter()
            .map(SegmentDto::of)
            .collect(),
    ))
}

/// `POST /Episode/{itemId}/Segments` — add a user's segment.
///
/// Port of 12.0's `SegmentsController.CreateSegment`: `201` with the segment
/// and a `Location` of the item's segments (an analysed segment on exactly
/// that range becomes the user's, a tombstone there comes back as the user's,
/// a user's already there answers as created); `400` for a mode without a
/// segment type or bounds that are not whole ticks from 0 with the end after
/// the start.
async fn create_episode_segment(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    JsonBody(request): JsonBody<CreateSegmentRequest>,
) -> Result<Response, ApiError> {
    let item = supported_item(&state, item_id).await?;
    if intro_store::segment_type(request.type_).is_none() {
        return Ok(message(
            StatusCode::BAD_REQUEST,
            format!("Unknown segment type '{}'.", request.type_.value()),
        ));
    }
    let Some((start, end)) = seconds_range(request.start, request.end) else {
        return Ok(message(
            StatusCode::BAD_REQUEST,
            "Start must be non-negative and End must be after Start.",
        ));
    };
    let edit = SegmentEdit::Add {
        mode: request.type_,
        start,
        end,
    };
    let Some(changed) = apply_edit(&state, season_key(&item, item_id), item_id, &edit, &|_| {
        true
    })
    .await?
    else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    // `CreatedAtAction(nameof(GetSegments), new { itemId })`, root-relative so
    // the server's base URL is kept.
    let created = |rows: &[EditorSegment]| {
        let mut response = single(StatusCode::CREATED)(rows);
        if let Ok(location) = axum::http::HeaderValue::from_str(&format!(
            "/Episode/{}/Segments",
            item_id.hyphenated()
        )) {
            response
                .headers_mut()
                .insert(axum::http::header::LOCATION, location);
        }
        response
    };
    Ok(answer(changed, created, created))
}

/// `PUT /Episode/{itemId}/Segments/{segmentId}` — move a segment, and re-type
/// it with `Type` (`b8908d5`).
///
/// Port of 12.0's `SegmentsController.UpdateSegment`: `200` with the segment,
/// now the user's (moved exactly onto another of its mode, that one survives
/// and is answered; re-typed, an analysed segment's old range stays as a
/// tombstone); `404` for a tombstone or an id the item does not have; `400`
/// for a mode without a segment type or bad bounds.
async fn update_episode_segment(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
    Path((DotnetGuid(item_id), DotnetGuid(segment_id))): Path<(DotnetGuid, DotnetGuid)>,
    JsonBody(request): JsonBody<UpdateSegmentRequest>,
) -> Result<Response, ApiError> {
    let item = supported_item(&state, item_id).await?;
    if let Some(mode) = request.type_
        && intro_store::segment_type(mode).is_none()
    {
        return Ok(message(
            StatusCode::BAD_REQUEST,
            format!("Unknown segment type '{}'.", mode.value()),
        ));
    }
    let Some((start, end)) = seconds_range(request.start, request.end) else {
        return Ok(message(
            StatusCode::BAD_REQUEST,
            "Start must be non-negative and End must be after Start.",
        ));
    };
    if segment_id.is_nil() {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    let edit = SegmentEdit::Update {
        id: segment_id,
        mode: request.type_,
        start,
        end,
    };
    let Some(changed) = apply_edit(&state, season_key(&item, item_id), item_id, &edit, &|_| {
        true
    })
    .await?
    else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    Ok(answer(
        changed,
        single(StatusCode::OK),
        single(StatusCode::OK),
    ))
}

/// `DELETE /Episode/{itemId}/Segments/{segmentId}` — delete a segment.
///
/// Port of 12.0's `SegmentsController.DeleteSegment`: `204`; an analysed
/// segment is kept as a tombstone, so analysis does not store that range
/// again, a user's goes for good, and the item's analysis of the mode is
/// reopened. `404` for a tombstone or an id the item does not have.
async fn delete_episode_segment(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
    Path((DotnetGuid(item_id), DotnetGuid(segment_id))): Path<(DotnetGuid, DotnetGuid)>,
) -> Result<Response, ApiError> {
    let item = supported_item(&state, item_id).await?;
    if segment_id.is_nil() {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    let edit = SegmentEdit::Delete { id: segment_id };
    let Some(changed) = apply_edit(&state, season_key(&item, item_id), item_id, &edit, &|_| {
        true
    })
    .await?
    else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    Ok(answer(
        changed,
        |_| StatusCode::NO_CONTENT.into_response(),
        not_found,
    ))
}

/// `POST /Episode/{itemId}/Segments/{segmentId}/Restore` — bring a tombstone
/// back.
///
/// Port of 12.0's `SegmentsController.RestoreSegment`: `200` with the segment,
/// an analysed one again with its source (its hash dropped, so the stale
/// cleanup leaves it); `404` for a segment that is not a tombstone or an id
/// the item does not have.
async fn restore_episode_segment(
    State(state): State<AppState>,
    RequireAdminWithDefault(_auth): RequireAdminWithDefault,
    Path((DotnetGuid(item_id), DotnetGuid(segment_id))): Path<(DotnetGuid, DotnetGuid)>,
) -> Result<Response, ApiError> {
    let item = supported_item(&state, item_id).await?;
    if segment_id.is_nil() {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    let edit = SegmentEdit::Restore { id: segment_id };
    let Some(changed) = apply_edit(&state, season_key(&item, item_id), item_id, &edit, &|_| {
        true
    })
    .await?
    else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    Ok(answer(changed, single(StatusCode::OK), not_found))
}

/// `GET /MediaSegmentsApi/{itemId}` — the item's segments as media segments,
/// with the image's revision as the `ETag`.
///
/// Port of 12.0's `SegmentEditorController.GetSegmentsAsync`: every segment by
/// mode then start, a disabled item's analysed ones too; tombstones are not
/// listed but count in the revision. `404` for an item that is not an episode
/// or movie.
async fn get_editor_image(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
) -> Result<Response, ApiError> {
    supported_item(&state, item_id).await?;
    let rows = state.intro_skipper.item_rows(item_id).await?;
    let image: Vec<MediaSegmentDto> = rows
        .editor_view(false)
        .iter()
        .filter_map(|row| media_segment(item_id, row))
        .collect();
    Ok(([etag(&revision(&rows))], Json(image)).into_response())
}

/// `SegmentEditorController.TryParseIfMatch`: the strong entity tags of an
/// `If-Match` list and whether it holds `*`; `None` when it is no valid list.
fn parse_if_match(value: &str) -> Option<(Vec<String>, bool)> {
    let chars: Vec<char> = value.chars().collect();
    let (mut tags, mut index, mut saw_tag, mut wildcard) = (Vec::new(), 0, false, false);
    let skip_space = |index: &mut usize| {
        while *index < chars.len() && chars[*index].is_whitespace() {
            *index += 1;
        }
    };
    loop {
        skip_space(&mut index);
        if index == chars.len() {
            return saw_tag.then_some((tags, wildcard));
        }
        if chars[index] == '*' {
            if wildcard || saw_tag {
                return None;
            }
            wildcard = true;
            saw_tag = true;
            index += 1;
        } else {
            let weak = chars[index..].len() >= 2
                && chars[index].eq_ignore_ascii_case(&'W')
                && chars[index + 1] == '/';
            if weak {
                index += 2;
            }
            if chars.get(index) != Some(&'"') {
                return None;
            }
            index += 1;
            let start = index;
            while index < chars.len() && chars[index] != '"' {
                let code = u32::from(chars[index]);
                if code < 0x21 || (code > 0x7E && code < 0x80) {
                    return None;
                }
                index += 1;
            }
            if index == chars.len() {
                return None;
            }
            if !weak {
                tags.push(chars[start..index].iter().collect());
            }
            saw_tag = true;
            index += 1;
        }
        skip_space(&mut index);
        if index == chars.len() {
            return Some((tags, wildcard));
        }
        if chars[index] != ',' {
            return None;
        }
        index += 1;
    }
}

/// `PUT /MediaSegmentsApi/{itemId}` — make the item's segments the given
/// image (ticks), when `If-Match` names its current revision or is `*`.
///
/// Port of 12.0's `SegmentEditorController.ReplaceSegmentsAsync`: each
/// segment keeps the row on exactly its range (an analysed one stays
/// analysed), else the one its `Id` names, moved and made the user's, else is
/// added as the user's; what the image leaves out is deleted (an analysed one
/// kept as a tombstone), and every mode of the item is reopened. `200` with
/// the saved image and its `ETag`; `428` without `If-Match`, `412` when it
/// names another revision, `400` for an invalid list, a null segment, another
/// item's, a type without a mode, bad ticks or one `Id` twice; `404` for an
/// item that is not an episode or movie.
async fn replace_editor_image(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    headers: axum::http::HeaderMap,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    JsonSeqBody(segments): JsonSeqBody<Vec<Option<ImageSegmentInput>>>,
) -> Result<Response, ApiError> {
    let item = supported_item(&state, item_id).await?;
    let if_match = headers
        .get_all(axum::http::header::IF_MATCH)
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect::<Vec<_>>()
        .join(",");
    let if_match = if_match.trim();
    if if_match.is_empty() {
        return Ok(message(
            StatusCode::PRECONDITION_REQUIRED,
            "If-Match is required; read the item before replacing its segments.",
        ));
    }
    let Some((tags, wildcard)) = parse_if_match(if_match) else {
        return Ok(message(
            StatusCode::BAD_REQUEST,
            "If-Match must contain a valid entity-tag list returned by GET /MediaSegmentsApi/{itemId}.",
        ));
    };
    let mut image = Vec::with_capacity(segments.len());
    for segment in &segments {
        let Some(segment) = segment else {
            return Ok(message(
                StatusCode::BAD_REQUEST,
                "Every segment must be non-null.",
            ));
        };
        if !segment.item_id.is_nil() && segment.item_id != item_id {
            return Ok(message(
                StatusCode::BAD_REQUEST,
                "Every segment must belong to the requested item.",
            ));
        }
        let Some(mode) = intro_store::segment_mode(segment.type_) else {
            return Ok(message(
                StatusCode::BAD_REQUEST,
                format!("Unknown segment type '{}'.", type_name(segment.type_)),
            ));
        };
        if !valid_ticks(segment.start_ticks, segment.end_ticks) {
            return Ok(message(
                StatusCode::BAD_REQUEST,
                "EndTicks must be after StartTicks and both must be non-negative.",
            ));
        }
        image.push(intro_store::ImageSegment {
            id: (!segment.id.is_nil()).then_some(segment.id),
            mode,
            start: ticks_to_secs(segment.start_ticks),
            end: ticks_to_secs(segment.end_ticks),
        });
    }
    let ids: Vec<Uuid> = image.iter().filter_map(|segment| segment.id).collect();
    if ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id)) {
        return Ok(message(
            StatusCode::BAD_REQUEST,
            "Invalid mode, tick range, or duplicate segment ID.",
        ));
    }
    let edit = SegmentEdit::Replace { segments: image };
    let current = |rows: &ItemRows| wildcard || tags.contains(&revision(rows));
    let Some(changed) =
        apply_edit(&state, season_key(&item, item_id), item_id, &edit, &current).await?
    else {
        return Ok(message(
            StatusCode::PRECONDITION_FAILED,
            "The segment image has changed since it was read.",
        ));
    };
    let saved = etag(&revision(&state.intro_skipper.item_rows(item_id).await?));
    let mut response = answer(
        changed,
        |rows| {
            Json(
                rows.iter()
                    .filter_map(|row| media_segment(item_id, row))
                    .collect::<Vec<_>>(),
            )
            .into_response()
        },
        not_found,
    );
    if let Ok(value) = axum::http::HeaderValue::from_str(&saved.1) {
        response.headers_mut().insert(saved.0, value);
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// SkipButtonCss controller
// ---------------------------------------------------------------------------

/// The `:root` block the plugin appends to carry the hide-duration variable.
fn root_css(delay: u64) -> String {
    format!(":root {{\n    /* Skip button timing */\n    --skip-hide-duration: {delay}s;\n}}")
}

/// Locates the byte span of an existing `--skip-hide-duration: <n>s;` value.
/// Mirrors the plugin's `--skip-hide-duration:\s*[\d.]+s;` regex.
fn find_skip_duration_span(css: &str) -> Option<(usize, usize)> {
    const KEY: &str = "--skip-hide-duration:";
    let key_at = css.find(KEY)?;
    let after_key = key_at + KEY.len();
    let bytes = css.as_bytes();
    let mut i = after_key;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let num_start = i;
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
        i += 1;
    }
    // Require at least one digit, then a literal `s;`.
    if i == num_start || !css[i..].starts_with("s;") {
        return None;
    }
    Some((key_at, i + 2))
}

/// Updates or appends the `--skip-hide-duration` value, returning the new CSS
/// and whether anything changed. Port of `UpdateDurationValue`.
fn update_duration_value(css: &str, delay: u64) -> (String, bool) {
    let expected = format!("--skip-hide-duration: {delay}s;");
    if let Some((start, end)) = find_skip_duration_span(css) {
        if css[start..end] == expected {
            return (css.to_owned(), false);
        }
        let mut updated = String::with_capacity(css.len());
        updated.push_str(&css[..start]);
        updated.push_str(&expected);
        updated.push_str(&css[end..]);
        return (updated, true);
    }
    (format!("{css}\n{}", root_css(delay)), true)
}

/// Byte offset of the last ASCII-case-insensitive occurrence of `needle`.
///
/// Searches `haystack`'s own bytes so the offset stays valid for slicing it.
/// Lowercasing a copy first would not: `str::to_lowercase` is Unicode-aware and
/// not byte-length preserving (`İ` U+0130 is 2 bytes and lowercases to 3, `ẞ`
/// U+1E9E is 3 and lowercases to 2), so offsets taken from the copy drift and
/// can land mid-character in the original — a wrong insertion point or a panic.
/// `needle` is ASCII (`@import`), and .NET's `StringComparison.OrdinalIgnoreCase`
/// folds nothing outside ASCII onto an ASCII needle, so ASCII folding matches
/// upstream exactly. A match implies `haystack[i]` is ASCII, hence a boundary.
fn rfind_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let (hay, ndl) = (haystack.as_bytes(), needle.as_bytes());
    let last_start = hay.len().checked_sub(ndl.len())?;
    (0..=last_start)
        .rev()
        .find(|&i| hay[i..i + ndl.len()].eq_ignore_ascii_case(ndl))
}

/// Inserts the `@import` after the last existing `@import`, else prepends it.
/// Port of `InjectImport`.
fn inject_import(css: &str) -> String {
    if let Some(last_import) = rfind_ascii_case_insensitive(css, "@import") {
        if let Some(rel_semi) = css[last_import..].find(';') {
            let mut insert_at = last_import + rel_semi + 1;
            let bytes = css.as_bytes();
            if insert_at < bytes.len() && bytes[insert_at] == b'\n' {
                insert_at += 1;
            } else if insert_at + 1 < bytes.len()
                && bytes[insert_at] == b'\r'
                && bytes[insert_at + 1] == b'\n'
            {
                insert_at += 2;
            }
            let mut out = String::with_capacity(css.len() + IMPORT_STRING.len() + 1);
            out.push_str(&css[..insert_at]);
            out.push_str(IMPORT_STRING);
            out.push('\n');
            out.push_str(&css[insert_at..]);
            return out;
        }
        return format!("{css}\n{IMPORT_STRING}");
    }
    format!("{IMPORT_STRING}\n{css}")
}

/// `POST /SkipButtonCss/InjectCss` — inject the skip-button import and duration
/// variable into server branding CSS. Port of `SkipButtonCssController.InjectCss`.
async fn inject_css(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<StatusCode, ApiError> {
    let delay = state
        .intro_skipper_analysis
        .settings()
        .await
        .skip_button_hide_delay;
    let mut branding = state.config.get_branding().await?;
    let mut css = branding.custom_css.clone().unwrap_or_default();
    let mut modified = false;

    if !css.contains(IMPORT_STRING) {
        css = inject_import(&css);
        modified = true;
    }
    let (updated, duration_modified) = update_duration_value(&css, delay);
    if duration_modified {
        css = updated;
        modified = true;
    }
    if modified {
        branding.custom_css = Some(css);
        save_branding(&state, branding).await?;
    }
    Ok(StatusCode::OK)
}

/// `POST /SkipButtonCss/UpdateSkipDuration` — refresh the duration variable if
/// it is already present (no-op otherwise). Port of `UpdateSkipDuration`.
async fn update_skip_duration(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<StatusCode, ApiError> {
    let delay = state
        .intro_skipper_analysis
        .settings()
        .await
        .skip_button_hide_delay;
    let mut branding = state.config.get_branding().await?;
    let css = branding.custom_css.clone().unwrap_or_default();
    if find_skip_duration_span(&css).is_none() {
        return Ok(StatusCode::OK);
    }
    let (updated, modified) = update_duration_value(&css, delay);
    if modified {
        branding.custom_css = Some(updated);
        save_branding(&state, branding).await?;
    }
    Ok(StatusCode::OK)
}

/// Persists branding, preserving whatever the config manager already holds for
/// the fields the CSS routes don't touch.
async fn save_branding(state: &AppState, branding: BrandingOptions) -> Result<(), ApiError> {
    state.config.update_branding(&branding).await?;
    crate::handlers::config::run_committed_checks(state, "branding")
}

// ---------------------------------------------------------------------------
// Troubleshooting controller
// ---------------------------------------------------------------------------

/// `GET /IntroSkipper` — plugin metadata (version).
async fn troubleshooting_metadata(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "version": plugin_version(&state).await }))
}

/// The detection task's key (mirrors `DetectSegmentsTask` in
/// `ferrofin-extensions`), which the bundle's last scan and scan state read.
const DETECT_TASK_KEY: &str = "IntroSkipperDetectSegmentsTask";

/// `TroubleshootingController.BuildSupportBundle`: the analysis's bundle,
/// with the server's facts.
async fn build_support_bundle(state: &AppState) -> SupportBundle {
    // `ApplicationVersionString`: the version `/System/Info` reports.
    let server = state
        .system
        .get_public_system_info(&ferrofin_traits::net::RequestContext::default())
        .await
        .inspect_err(
            |err| tracing::debug!(%err, "intro skipper: support bundle without the server version"),
        )
        .ok()
        .and_then(|info| info.version)
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    // `Plugin.FFmpegPath`: the encoding options' `EncoderAppPathDisplay`.
    let ffmpeg_path = state
        .config
        .get_encoding_options()
        .await
        .inspect_err(
            |err| tracing::debug!(%err, "intro skipper: support bundle without the ffmpeg path"),
        )
        .ok()
        .and_then(|options| options.encoder_app_path_display);
    let detect_task = state
        .tasks
        .get_tasks()
        .await
        .inspect_err(
            |err| tracing::debug!(%err, "intro skipper: support bundle without the detection task"),
        )
        .ok()
        .and_then(|tasks| {
            tasks
                .into_iter()
                .find(|task| task.key.as_deref() == Some(DETECT_TASK_KEY))
        });
    let host = SupportBundleHost {
        jellyfin_version: format!("{server} (Ferrofin {})", ferrofin_health::RELEASE_VERSION),
        plugin_version: plugin_version(state).await,
        ffmpeg_path,
        detect_task,
    };
    state.intro_skipper_analysis.support_bundle(host).await
}

/// `GET /IntroSkipper/SupportBundle` — the support bundle as Markdown, ready
/// to paste into a bug report (`TroubleshootingController.GetSupportBundle`).
async fn support_bundle(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> String {
    build_support_bundle(&state).await.markdown
}

/// `GET /IntroSkipper/SupportBundle/Json` — the support bundle as sections for
/// the dashboard, with its Markdown
/// (`TroubleshootingController.GetSupportBundleJson`).
async fn support_bundle_json(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Json<SupportBundle> {
    Json(build_support_bundle(&state).await)
}

/// `POST /IntroSkipper/Configuration/Reset` — every setting back to its
/// default, the exclusion lists kept (`TroubleshootingController.ResetConfiguration`).
async fn reset_configuration(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<StatusCode, ApiError> {
    state.intro_skipper_analysis.reset_configuration().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Visualization controller
// ---------------------------------------------------------------------------

/// `GET /Intros/ScanStatus` — whether a scan is running, as 10.11's
/// dashboard polls it. 12.0 removed the route (PR 983); it keeps answering,
/// with the analysis queue's `IsRunning`: a pass in flight, or a manual scan
/// or library pass pending.
async fn scan_status(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Json<ScanStatusResponse>, ApiError> {
    Ok(Json(ScanStatusResponse {
        is_running: state.intro_skipper_analysis.is_running(),
    }))
}

/// `GET /Intros/ScanStatus/{SeasonId}` — the season's scan
/// (`VisualizationController.GetScanStatus`, PR 983): whether any scan is
/// running, whether the season's own manual scan is pending or running, and
/// whether its most recent completed one failed. Any id answers.
async fn season_scan_status(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(season_id)): Path<DotnetGuid>,
) -> Result<Json<SeasonScanStatusResponse>, ApiError> {
    let scan = state.intro_skipper_analysis.scan_status(season_id);
    Ok(Json(SeasonScanStatusResponse {
        is_running: scan.is_running,
        is_queued: scan.is_queued,
        failed: scan.failed,
    }))
}

/// Projects a season's episode rows into the visualization list.
///
/// A row whose stored `Id` is not a Guid is **dropped** rather than listed under
/// the nil GUID: `Id` is the key the visualization page sends straight back to
/// fetch that episode's segments, and the nil one resolves to nothing. Upstream
/// reads a `Guid` column here and can only ever emit real ids.
fn episode_visualizations(episodes: Vec<BaseItemEntity>) -> Vec<EpisodeVisualization> {
    episodes
        .into_iter()
        .filter_map(|e| {
            let id = Uuid::parse_str(&e.id).ok()?;
            Some(EpisodeVisualization {
                id,
                name: e.name.unwrap_or_default(),
            })
        })
        .collect()
}

/// `GET /Intros/Show/{SeriesId}/{SeasonId}` — the episodes of a season.
async fn get_season_episodes(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path((DotnetGuid(_series_id), DotnetGuid(season_id))): Path<(DotnetGuid, DotnetGuid)>,
) -> Result<Json<Vec<EpisodeVisualization>>, ApiError> {
    let episodes = season_episodes(&state, season_id).await?;
    if episodes.is_empty() {
        return Err(ApiError::NotFound(format!(
            "season {season_id} has no episodes"
        )));
    }
    Ok(Json(episode_visualizations(episodes)))
}

/// `DELETE /Intros/Show/{SeriesId}/{SeasonId}` — erase the season's Intro
/// Skipper segments. Port of `VisualizationController.EraseSeasonAsync`.
async fn erase_season(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path((DotnetGuid(_series_id), DotnetGuid(season_id))): Path<(DotnetGuid, DotnetGuid)>,
    Query(query): Query<EraseSeasonQuery>,
) -> Result<StatusCode, ApiError> {
    let episodes = season_episodes(&state, season_id).await?;
    if episodes.is_empty() {
        return Err(ApiError::NotFound(format!(
            "season {season_id} has no episodes"
        )));
    }
    let ids: Vec<Uuid> = episodes
        .iter()
        .filter_map(|e| Uuid::parse_str(&e.id).ok())
        .collect();
    erase_items(&state, &ids, &query).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `EraseSeasonAsync`'s body (12.0's `SegmentEraser.EraseItemsAsync`): the
/// automatic segments of `ids` go and they leave every analysed list, in one
/// transaction, so they are analysed afresh; user-provided segments stay
/// (PR 1091). The cache goes with them when asked, and the segments a user
/// deleted unless `eraseTombstones` is off; then they are republished.
async fn erase_items(
    state: &AppState,
    ids: &[Uuid],
    query: &EraseSeasonQuery,
) -> Result<(), ApiError> {
    state
        .intro_skipper
        .forget_items(ids, query.erase_tombstones != Some(false))
        .await?;
    if query.erase_cache == Some(true) {
        state
            .intro_skipper_analysis
            .erase_cache(Some(ids), None)
            .await?;
    }
    publish(state, ids).await;
    Ok(())
}

/// `DELETE /Intros/Show/{MovieId}` — erase a movie's Intro Skipper segments.
///
/// Not an upstream route: the plugin's dashboard erases a movie with this
/// single-id form, which upstream never serves (its button fails). Owner
/// decision D9 serves it: `EraseSeasonAsync` with the movie as the one item,
/// as the plugin queues a movie under its own id. 404 unless the id is a Movie.
async fn erase_movie(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(movie_id)): Path<DotnetGuid>,
    Query(query): Query<EraseSeasonQuery>,
) -> Result<StatusCode, ApiError> {
    let is_movie = state
        .library
        .get_item_by_id(movie_id)
        .await?
        .is_some_and(|item| kind_of(&item) == Some(BaseItemKind::Movie));
    if !is_movie {
        return Err(ApiError::NotFound(format!("movie {movie_id}")));
    }
    erase_items(&state, &[movie_id], &query).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The episode ids a JSON array carries, in Jellyfin's `"N"` form.
#[derive(Debug, Serialize)]
#[serde(transparent)]
struct GuidList(#[serde(with = "ferrofin_model::json::guid::vec")] Vec<Uuid>);

/// `GET /Intros/DisabledEpisodes/{SeasonId}` — the season's episodes excluded
/// from media-segment output.
///
/// Port of `VisualizationController.GetDisabledEpisodes` →
/// `Plugin.GetMediaSegmentExcludedEpisodeIdsAsync` (no existence check: an
/// unknown season has none).
async fn get_disabled_episodes(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(season_id)): Path<DotnetGuid>,
) -> Result<Json<GuidList>, ApiError> {
    let mut ids: Vec<Uuid> = state
        .intro_skipper
        .excluded_episodes(season_id)
        .await?
        .into_iter()
        .collect();
    ids.sort_unstable();
    Ok(Json(GuidList(ids)))
}

/// The body of `POST /Intros/DisabledEpisodes/Update`
/// (`UpdateEpisodeMediaSegmentRequest`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UpdateEpisodeMediaSegmentRequest {
    /// The season.
    #[serde(default, with = "ferrofin_model::json::guid")]
    season_id: Uuid,
    /// The episode.
    #[serde(default, with = "ferrofin_model::json::guid")]
    episode_id: Uuid,
    /// Exclude (`true`) or include it again.
    #[serde(default)]
    disabled: bool,
}

/// `POST /Intros/DisabledEpisodes/Update` — exclude or re-include an episode's
/// media-segment output.
///
/// Port of `VisualizationController.UpdateDisabledEpisode` (10.11; 12.0
/// replaced it with `PUT`/`DELETE /Intros/DisabledItems/{ItemId}`, over the
/// same flag): 404 unless the episode belongs to the season
/// (`IsEpisodeInSeason`'s library arm: an `Episode` whose `SeasonId` is it);
/// the flag is stored, then the episode is republished from what it now
/// serves — a disabled one keeps its user-provided segments, as 12.0's
/// toggle does (not gated on `UpdateMediaSegments`, as 10.11's was not).
/// The stored segments stay, so re-including restores them without
/// re-analysis.
async fn update_disabled_episode(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    JsonBody(request): JsonBody<UpdateEpisodeMediaSegmentRequest>,
) -> Result<StatusCode, ApiError> {
    let in_season = state
        .library
        .get_item_by_id(request.episode_id)
        .await?
        .is_some_and(|item| {
            kind_of(&item) == Some(BaseItemKind::Episode)
                && item
                    .season_id
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    == Some(request.season_id)
        });
    if !in_season {
        return Err(ApiError::NotFound(format!(
            "episode {} in season {}",
            request.episode_id, request.season_id
        )));
    }
    state
        .intro_skipper
        .set_excluded(request.season_id, request.episode_id, request.disabled)
        .await?;
    intro_store::refresh(
        state.intro_skipper.as_ref(),
        state.media_segments.as_ref(),
        request.episode_id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /Intros/DisabledItems/{SeasonId}` — the disabled items among those
/// shown under the season (a movie's own id for a movie).
///
/// Port of 12.0's `VisualizationController.GetDisabledItems`: the season's
/// episodes, as `GET /Intros/Show/{SeriesId}/{SeasonId}` lists them, or the
/// movie, filtered by `GetDisabledItemIdsAsync`; an unknown or empty season
/// has none (no 404).
async fn get_disabled_items(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(season_id)): Path<DotnetGuid>,
) -> Result<Json<GuidList>, ApiError> {
    let mut shown: Vec<Uuid> = season_episodes(&state, season_id)
        .await?
        .iter()
        .filter_map(|e| Uuid::parse_str(&e.id).ok())
        .collect();
    if shown.is_empty()
        && state
            .library
            .get_item_by_id(season_id)
            .await?
            .is_some_and(|item| kind_of(&item) == Some(BaseItemKind::Movie))
    {
        shown.push(season_id);
    }
    let mut ids: Vec<Uuid> = state
        .intro_skipper
        .disabled_items(&shown)
        .await?
        .into_iter()
        .collect();
    ids.sort_unstable();
    Ok(Json(GuidList(ids)))
}

/// `PUT /Intros/DisabledItems/{ItemId}` — withhold the item's automatic
/// segments from playback (12.0's `DisableItem`).
async fn disable_item(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
) -> Result<StatusCode, ApiError> {
    set_item_disabled(&state, item_id, true).await
}

/// `DELETE /Intros/DisabledItems/{ItemId}` — serve the item's automatic
/// segments again, without re-analysis (12.0's `EnableItem`).
async fn enable_item(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
) -> Result<StatusCode, ApiError> {
    set_item_disabled(&state, item_id, false).await
}

/// 12.0's `SetItemDisabledAsync`: 404 unless the id is an episode or a movie
/// (`MediaItemHelper.FindSupported`); the flag is stored under the item's
/// season (a movie under its own id), where `GET /Intros/DisabledEpisodes`
/// reads it too, then the item is republished from what it now serves (its
/// user-provided segments always pass), a repeated request included, which
/// heals a diverged mirror. Upstream journals that projection and answers 202
/// while `UpdateMediaSegments` is off; there is no journal here, so it is
/// published at once, as the `DisabledEpisodes` route always was.
async fn set_item_disabled(
    state: &AppState,
    item_id: Uuid,
    disabled: bool,
) -> Result<StatusCode, ApiError> {
    let Some(item) = state
        .library
        .get_item_by_id(item_id)
        .await?
        .filter(is_episode_or_movie)
    else {
        return Err(ApiError::NotFound(format!("item {item_id}")));
    };
    state
        .intro_skipper
        .set_excluded(season_key(&item, item_id), item_id, disabled)
        .await?;
    intro_store::refresh(
        state.intro_skipper.as_ref(),
        state.media_segments.as_ref(),
        item_id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `ClearExcludedTimestampsResponse` (PascalCase, as the dashboard reads it).
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ClearExcludedTimestampsResponse {
    affected_items: u64,
    removed_segments: u64,
    removed_cache_entries: u64,
}

/// `POST /Intros/ExcludedTimestamps/Clear` — clear the data of items the
/// exclusion policy now matches.
///
/// Port of `VisualizationController.ClearExcludedTimestampsAsync`: their
/// stored segments and cache go, with the segments a user deleted unless
/// `eraseTombstones` is off, and they are republished; a failure is a 500,
/// as upstream answers.
async fn clear_excluded_timestamps(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Query(query): Query<EraseTombstonesQuery>,
) -> Result<Json<ClearExcludedTimestampsResponse>, ApiError> {
    match state
        .intro_skipper_analysis
        .clear_excluded(query.erase_tombstones != Some(false))
        .await
    {
        Ok(cleared) => Ok(Json(ClearExcludedTimestampsResponse {
            affected_items: cleared.affected_items,
            removed_segments: cleared.removed_segments,
            removed_cache_entries: cleared.removed_cache_entries,
        })),
        Err(err) => {
            tracing::error!(%err, "intro skipper: failed to clear excluded timestamp data");
            Err(ApiError::Service(ServiceError::backend(
                "An unexpected error occurred while clearing excluded timestamp data.",
            )))
        }
    }
}

/// `GET /Intros/AnalyzerActions/{SeasonId}` — the per-mode analyzer actions for
/// a season.
///
/// Port of `VisualizationController.GetAnalyzerAction` →
/// `Plugin.GetAllAnalyzerActionsAsync`: every mode in declaration order, the
/// stored action or `Default`. Elevated, as the whole controller is upstream.
/// 404 unless the id is a season key ([`is_known_key`]).
async fn get_analyzer_actions(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(season_id)): Path<DotnetGuid>,
) -> Result<Json<std::collections::BTreeMap<AnalysisMode, AnalyzerAction>>, ApiError> {
    if !is_known_key(&state, season_id).await? {
        return Err(ApiError::NotFound(format!("season {season_id}")));
    }
    let stored = state.intro_skipper.analyzer_actions(season_id).await?;
    Ok(Json(
        AnalysisMode::ALL
            .into_iter()
            .map(|mode| (mode, stored.get(&mode).copied().unwrap_or_default()))
            .collect(),
    ))
}

/// `SeasonResolver.IsKnownKey`: a season with episodes, or a movie — the
/// analysis keys a movie by its own id.
async fn is_known_key(state: &AppState, id: Uuid) -> Result<bool, ApiError> {
    Ok(!season_episodes(state, id).await?.is_empty()
        || state
            .library
            .get_item_by_id(id)
            .await?
            .is_some_and(|item| kind_of(&item) == Some(BaseItemKind::Movie)))
}

/// A season's analysis overrides (`IntroSkipper.Data.AnalysisOverrides`),
/// null members left out as Jellyfin's JSON writer does.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct AnalysisOverridesResponse {
    /// The season's `AnalysisPercent`; absent, the setting's.
    #[serde(skip_serializing_if = "Option::is_none")]
    analysis_percent: Option<i32>,
    /// The season's `AnalysisLengthLimit` (minutes); absent, the setting's.
    #[serde(skip_serializing_if = "Option::is_none")]
    analysis_length_limit: Option<i32>,
    /// Whether the season derives previews from the credits end.
    preview_from_credits_end: bool,
    /// Whether analysis recommends that.
    preview_from_credits_end_recommended: bool,
    /// The season's `EnableSubtitleRecapDetection`; absent, the setting's.
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle_recap_detection: Option<bool>,
    /// The season's `EnableSubtitlePreviewDetection`; absent, the setting's.
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle_preview_detection: Option<bool>,
}

/// `GET /Intros/AnalysisOverrides/{SeasonId}` — the season's analysis
/// overrides (`VisualizationController.GetAnalysisOverrides`, PR 994, PR
/// 1180). A season with no stored preview choice before the plugin-wide one
/// was copied into the seasons reads what that switch gave it
/// (`LegacyPreviewFromCreditsEnd`). Elevated, as the whole controller is
/// upstream; 404 unless the id is a season key (`NotFound()`: a problem
/// document).
async fn get_analysis_overrides(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path(DotnetGuid(season_id)): Path<DotnetGuid>,
) -> Result<Json<AnalysisOverridesResponse>, ApiError> {
    if !is_known_key(&state, season_id).await? {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    let stored = state.intro_skipper.analysis_overrides(season_id).await?;
    let preview_from_credits_end = match stored.preview_from_credits_end {
        Some(choice) => choice,
        None => {
            state
                .intro_skipper_analysis
                .legacy_preview_from_credits_end(season_id)
                .await
        }
    };
    Ok(Json(AnalysisOverridesResponse {
        analysis_percent: stored.analysis_percent,
        analysis_length_limit: stored.analysis_length_limit,
        preview_from_credits_end,
        preview_from_credits_end_recommended: stored.preview_from_credits_end_recommended,
        subtitle_recap_detection: stored.subtitle_recap_detection,
        subtitle_preview_detection: stored.subtitle_preview_detection,
    }))
}

/// The body of `POST /Intros/AnalysisOverrides/UpdateSeason`
/// (`IntroSkipper.Data.UpdateAnalysisOverridesRequest`), bound by the MVC
/// binder upstream, so it takes an object only and its names bind ignoring
/// case.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UpdateAnalysisOverridesRequest {
    /// The season. `null` is the empty id, as Jellyfin's `JsonGuidConverter` reads it.
    #[serde(default, with = "ferrofin_model::json::guid")]
    id: Uuid,
    /// `AnalysisPercent`, or `null` to inherit the setting.
    #[serde(default)]
    analysis_percent: Option<i32>,
    /// `AnalysisLengthLimit` (minutes), or `null` to inherit the setting.
    #[serde(default)]
    analysis_length_limit: Option<i32>,
    /// Whether to derive previews from the credits end; `null` keeps the
    /// stored choice (clients of the earlier nullable contract).
    #[serde(default)]
    preview_from_credits_end: Option<bool>,
    /// `EnableSubtitleRecapDetection`, or `null` to inherit the setting.
    #[serde(default)]
    subtitle_recap_detection: Option<bool>,
    /// `EnableSubtitlePreviewDetection`, or `null` to inherit the setting.
    #[serde(default)]
    subtitle_preview_detection: Option<bool>,
}

/// `PluginConfiguration.MinimumAnalysisPercent` and `MaximumAnalysisPercent`.
const ANALYSIS_PERCENT: std::ops::RangeInclusive<i32> = 1..=50;

/// `POST /Intros/AnalysisOverrides/UpdateSeason` — store the season's
/// analysis overrides (`VisualizationController.UpdateAnalysisOverrides`):
/// the season's next analysis follows them, no other season's. 404 unless
/// the id is a season key (`NotFound()`: a problem document); 400 for a
/// percentage outside 1–50 or a length limit under 1, its message a bare
/// JSON string as `BadRequest("…")` writes it. Elevated, as the whole
/// controller is upstream.
async fn update_analysis_overrides(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    JsonBody(request): JsonBody<UpdateAnalysisOverridesRequest>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    if !is_known_key(&state, request.id).await? {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    if request
        .analysis_percent
        .is_some_and(|p| !ANALYSIS_PERCENT.contains(&p))
        || request.analysis_length_limit.is_some_and(|l| l < 1)
    {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json("Analysis overrides are outside the supported range."),
        )
            .into_response());
    }
    state
        .intro_skipper
        .set_analysis_overrides(
            request.id,
            &SeasonOverrides {
                analysis_percent: request.analysis_percent,
                analysis_length_limit: request.analysis_length_limit,
                preview_from_credits_end: request.preview_from_credits_end,
                preview_from_credits_end_recommended: false,
                subtitle_recap_detection: request.subtitle_recap_detection,
                subtitle_preview_detection: request.subtitle_preview_detection,
            },
        )
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The body of `POST /Intros/AnalyzerActions/UpdateSeason`. Port of
/// `IntroSkipper.Data.UpdateAnalyzerActionsRequest`, bound by the MVC binder
/// upstream (`VisualizationController.UpdateAnalyzerActions([FromBody] …)`), so
/// it takes an object only and its names and enum values bind ignoring case.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UpdateAnalyzerActionsRequest {
    /// The season. `null` is the empty id, as Jellyfin's `JsonGuidConverter` reads it.
    #[serde(default, with = "ferrofin_model::json::guid")]
    id: Uuid,
    /// The action per analysis mode.
    #[serde(default)]
    analyzer_actions: HashMap<AnalysisMode, AnalyzerAction>,
}

/// `POST /Intros/AnalyzerActions/UpdateSeason` — store per-season analyzer
/// actions.
///
/// Port of `VisualizationController.UpdateAnalyzerActions` →
/// `Plugin.SetAnalyzerActionAsync`: each named mode's action is replaced, the
/// others kept; detection honours them (a mode set to `None` is not analysed
/// for the season). Elevated, as the whole controller is upstream.
async fn update_analyzer_actions(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    JsonBody(request): JsonBody<UpdateAnalyzerActionsRequest>,
) -> Result<StatusCode, ApiError> {
    let actions: Vec<(AnalysisMode, AnalyzerAction)> =
        request.analyzer_actions.into_iter().collect();
    state
        .intro_skipper
        .set_analyzer_actions(request.id, &actions)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /Intros/ScanSeason/{SeriesId}/{SeasonId}` — rescan one season.
///
/// Port of `VisualizationController.ScanSeason` (PR 978, PR 983): 202 once a
/// manual scan is queued — the season's segments and cache are erased and
/// only it analysed again, as its own pass once any pass in flight has
/// finished. 404 unless the id is a movie (its own series) or a season of
/// the series in the route, and while the plugin is disabled, as the route of
/// an unloaded plugin.
async fn scan_season(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Path((DotnetGuid(series_id), DotnetGuid(season_id))): Path<(DotnetGuid, DotnetGuid)>,
) -> Result<StatusCode, ApiError> {
    if !season_of_series(&state, series_id, season_id).await? {
        return Err(ApiError::NotFound(format!(
            "season {season_id} of series {series_id}"
        )));
    }
    state.intro_skipper_analysis.rescan(season_id).await?;
    Ok(StatusCode::ACCEPTED)
}

/// Whether `season_id` is a season key under `series_id`
/// (`SeasonResolver.ResolveDisplayed(seasonId)?.SeriesId == seriesId`): a
/// movie, keyed and "seriesed" by its own id, or a season whose series the
/// server knows.
async fn season_of_series(
    state: &AppState,
    series_id: Uuid,
    season_id: Uuid,
) -> Result<bool, ApiError> {
    let Some(item) = state.library.get_item_by_id(season_id).await? else {
        return Ok(false);
    };
    Ok(match kind_of(&item) {
        Some(BaseItemKind::Movie) => series_id == season_id,
        Some(BaseItemKind::Season) => {
            item.series_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                == Some(series_id)
                && state.library.get_item_by_id(series_id).await?.is_some()
        }
        _ => false,
    })
}

// ---------------------------------------------------------------------------
// FileTransformation hook
// ---------------------------------------------------------------------------

/// The File Transformation plugin's registration body
/// (`TransformationRegistrationPayload` upstream, camelCase on the wire).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct TransformationRegistration {
    /// The registering plugin's id.
    #[serde(with = "ferrofin_model::json::guid")]
    id: Uuid,
    /// The exact web-root-relative path or regex to transform.
    file_name_pattern: String,
    /// The HTTP callback the pipeline POSTs `{"contents": …}` to.
    transformation_endpoint: String,
    /// A .NET named-pipe callback (unsupported — .NET-process-specific).
    transformation_pipe: Option<String>,
    /// A .NET assembly-reflection callback (unsupported — compiled-in
    /// extensions register natively through the service instead).
    callback_assembly: Option<String>,
}

/// `POST /FileTransformation/RegisterTransformation` — register a web-file
/// transformation.
///
/// Port of `FileTransformationController.RegisterTransformation`: registers an
/// HTTP-callback transformation with the pipeline the static `/web` mount
/// consults. The .NET-specific callback forms (assembly reflection, named
/// pipes) cannot exist in a Rust process; a registration carrying only those is
/// still `200` (upstream always is) but logged, since it can never fire.
///
/// **Elevation is required**, as upstream requires it
/// (`[Authorize(Policy = Policies.RequiresElevation)]` on
/// `FileTransformationController.RegisterTransformation`). This port previously
/// took a bare [`RequireAuth`], which was both a divergence from upstream and
/// the reachable end of an unbounded registry: a registration is keyed by an id
/// **and** a pattern the caller supplies, nothing sweeps it, and each accepted
/// one retains the caller's strings for the life of the process — measured at
/// +157 MB of RssAnon over 150 requests carrying 1 MB of strings each. The
/// registry is capped independently in `ferrofin-extensions`; this gate is what
/// keeps a guest profile or a stolen playback token away from it at all, and it
/// belongs here for the same reason `plugins::require_admin` does — registering
/// a callback that rewrites the JavaScript served to every browser is staging
/// code, not editing metadata.
async fn register_transformation(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    JsonBody(payload): JsonBody<TransformationRegistration>,
) -> Result<StatusCode, ApiError> {
    let Some(service) = state.file_transformations.as_ref() else {
        tracing::warn!("file-transformation registration dropped: pipeline not wired");
        return Ok(StatusCode::OK);
    };
    if payload.transformation_endpoint.is_empty() {
        tracing::warn!(
            id = %payload.id,
            pattern = payload.file_name_pattern,
            assembly = payload.callback_assembly.as_deref().unwrap_or_default(),
            pipe = payload.transformation_pipe.as_deref().unwrap_or_default(),
            "file-transformation registration has no HTTP endpoint; \
             .NET assembly/pipe callbacks are unsupported in Ferrofin"
        );
        return Ok(StatusCode::OK);
    }
    service
        .add_endpoint_transformation(
            payload.id,
            &payload.file_name_pattern,
            &payload.transformation_endpoint,
        )
        .await;
    Ok(StatusCode::OK)
}

/// Registers the Intro Skipper extension's routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/Episode/{Id}/Timestamps",
            get(get_timestamps).post(update_timestamps),
        )
        .route(
            "/Episode/{Id}/IntroSkipperSegments",
            get(get_skippable_segments),
        )
        .route("/Intros/EraseTimestamps", post(erase_timestamps))
        .route("/Intros/RebuildDatabase", post(rebuild_database))
        .route("/Intros/RecheckAnalysis", post(recheck_analysis))
        .route("/MediaSegmentsApi", get(segment_editor_metadata))
        .route(
            "/MediaSegmentsApi/{itemId}",
            get(get_editor_image)
                .post(create_segment)
                .put(replace_editor_image)
                .delete(delete_segment),
        )
        .route(
            "/Episode/{itemId}/Segments",
            get(get_episode_segments).post(create_episode_segment),
        )
        .route(
            "/Episode/{itemId}/Segments/{segmentId}",
            put(update_episode_segment).delete(delete_episode_segment),
        )
        .route(
            "/Episode/{itemId}/Segments/{segmentId}/Restore",
            post(restore_episode_segment),
        )
        .route("/SkipButtonCss/InjectCss", post(inject_css))
        .route(
            "/SkipButtonCss/UpdateSkipDuration",
            post(update_skip_duration),
        )
        .route("/IntroSkipper", get(troubleshooting_metadata))
        .route("/IntroSkipper/SupportBundle", get(support_bundle))
        .route("/IntroSkipper/SupportBundle/Json", get(support_bundle_json))
        .route(
            "/IntroSkipper/Configuration/Reset",
            post(reset_configuration),
        )
        .route(
            "/Intros/AnalyzerActions/{SeasonId}",
            get(get_analyzer_actions),
        )
        .route(
            "/Intros/AnalyzerActions/UpdateSeason",
            post(update_analyzer_actions),
        )
        .route(
            "/Intros/AnalysisOverrides/{SeasonId}",
            get(get_analysis_overrides),
        )
        .route(
            "/Intros/AnalysisOverrides/UpdateSeason",
            post(update_analysis_overrides),
        )
        .route(
            "/Intros/DisabledEpisodes/{SeasonId}",
            get(get_disabled_episodes),
        )
        .route(
            "/Intros/DisabledEpisodes/Update",
            post(update_disabled_episode),
        )
        // Upstream's GET names the segment `{SeasonId}`; one path can bind
        // only one name.
        .route(
            "/Intros/DisabledItems/{ItemId}",
            get(get_disabled_items)
                .put(disable_item)
                .delete(enable_item),
        )
        .route(
            "/Intros/ExcludedTimestamps/Clear",
            post(clear_excluded_timestamps),
        )
        .route(
            "/Intros/Show/{SeriesId}/{SeasonId}",
            get(get_season_episodes).delete(erase_season),
        )
        .route("/Intros/Show/{MovieId}", axum::routing::delete(erase_movie))
        .route(
            "/Intros/ScanSeason/{SeriesId}/{SeasonId}",
            post(scan_season),
        )
        .route("/Intros/ScanStatus", get(scan_status))
        .route("/Intros/ScanStatus/{SeasonId}", get(season_scan_status))
        .route(
            "/FileTransformation/RegisterTransformation",
            post(register_transformation),
        )
}

crate::query::query_parameters! {
    CreateSegmentQuery {} => [];
    DeleteSegmentQuery {} => [];
    EraseSeasonQuery {} => [];
    EraseQuery {} => [];
    EraseTombstonesQuery {} => [];
    RebuildQuery {} => [];
    SegmentsQuery {} => [];
}

#[cfg(test)]
mod tests {
    use super::{
        IMPORT_STRING, episode_visualizations, find_skip_duration_span, inject_import,
        ticks_to_secs, update_duration_value,
    };
    use ferrofin_db::entities::base_items::BaseItemEntity;
    use uuid::Uuid;

    #[test]
    fn items_are_told_apart_by_their_stored_type_name() {
        use ferrofin_model::data::BaseItemKind;
        let item = |kind: BaseItemKind| BaseItemEntity {
            type_: kind.stored_type_name().expect("stored name").to_owned(),
            ..BaseItemEntity::default()
        };
        assert_eq!(
            super::kind_of(&item(BaseItemKind::Movie)),
            Some(BaseItemKind::Movie)
        );
        assert!(super::is_episode_or_movie(&item(BaseItemKind::Episode)));
        assert!(super::is_episode_or_movie(&item(BaseItemKind::Movie)));
        assert!(!super::is_episode_or_movie(&item(BaseItemKind::Season)));
    }

    #[test]
    fn episode_visualizations_drop_rows_whose_id_is_not_a_guid() {
        let good = Uuid::from_u128(0x5EA5);
        let episodes = vec![
            BaseItemEntity {
                id: good.to_string(),
                name: Some("S01E01".to_owned()),
                ..BaseItemEntity::default()
            },
            BaseItemEntity {
                id: "not-a-guid".to_owned(),
                name: Some("S01E02".to_owned()),
                ..BaseItemEntity::default()
            },
        ];
        let out = episode_visualizations(episodes);
        // The malformed row is skipped, not published as the nil GUID — an id the
        // page would send back to a segments lookup that can never match.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, good);
        assert_eq!(out[0].name, "S01E01");
        assert!(!out.iter().any(|e| e.id.is_nil()));
    }

    #[test]
    fn episode_visualizations_default_a_missing_name_to_empty() {
        let out = episode_visualizations(vec![BaseItemEntity {
            id: Uuid::from_u128(1).to_string(),
            name: None,
            ..BaseItemEntity::default()
        }]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "");
    }

    #[test]
    fn ticks_convert_to_seconds() {
        assert!((ticks_to_secs(15_000_000) - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn inject_import_prepends_when_absent_and_after_existing() {
        // No existing @import → prepended.
        let out = inject_import(".x { color: red; }");
        assert!(out.starts_with(IMPORT_STRING));
        // Existing @import → our import lands right after its semicolon.
        let existing = "@import url(\"a.css\");\n.x{}";
        let out = inject_import(existing);
        assert!(out.contains(IMPORT_STRING));
        let our = out.find(IMPORT_STRING).unwrap();
        let theirs = out.find("a.css").unwrap();
        assert!(theirs < our, "existing import stays first");
    }

    /// Non-ASCII branding CSS must not shift the `@import` search offset.
    /// `str::to_lowercase` is not byte-length preserving, so an offset taken
    /// from a lowercased copy and used on the original either lands mid-char
    /// (panic) or points somewhere else entirely (import injected into the
    /// wrong place, where a browser drops it).
    #[test]
    fn inject_import_handles_non_ascii_css() {
        // `ẞ` (U+1E9E, 3 bytes) lowercases to `ß` (2 bytes), so a lowercased-copy
        // offset points one byte *before* the real `@` — here into the middle of
        // the 2-byte `é`, which is a slicing panic, not merely a wrong answer.
        let shrinking = "/* ẞ */é@import url(\"a.css\");\n.x{}";
        let out = inject_import(shrinking);
        let theirs = out.find("a.css").expect("existing import kept");
        let ours = out.find(IMPORT_STRING).expect("our import injected");
        assert!(theirs < ours, "our import follows the existing one");
        assert!(
            out.starts_with("/* ẞ */é@import url(\"a.css\");\n"),
            "existing rules are preserved verbatim: {out:?}"
        );

        // `İ` (U+0130, 2 bytes) lowercases to 3 bytes: the offset drifts
        // forward, past the existing import's `;` and into the next rule.
        let growing = format!(
            "/* {} */\n@import url(\"a.css\");\n.x {{ color: red; }}\n",
            "İ".repeat(25)
        );
        let out = inject_import(&growing);
        let theirs = out.find("a.css").expect("existing import kept");
        let ours = out.find(IMPORT_STRING).expect("our import injected");
        let rule = out.find(".x {").expect("following rule kept");
        assert!(theirs < ours, "our import follows the existing one");
        assert!(
            ours < rule,
            "our import stays at top level, not inside the next rule: {out:?}"
        );
    }

    #[test]
    fn duration_value_inserts_updates_and_is_idempotent() {
        // Absent → appends a :root block.
        let (css, modified) = update_duration_value(".x{}", 8);
        assert!(modified);
        assert!(css.contains("--skip-hide-duration: 8s;"));
        // Present but different → replaced.
        let start = "--skip-hide-duration: 5s;";
        let (css2, modified) = update_duration_value(start, 8);
        assert!(modified);
        assert_eq!(css2, "--skip-hide-duration: 8s;");
        // Present and equal → unchanged.
        let (css3, modified) = update_duration_value(&css2, 8);
        assert!(!modified);
        assert_eq!(css3, css2);
        // The span finder matches whitespace variants.
        assert!(find_skip_duration_span("--skip-hide-duration:   12.5s;").is_some());
        assert!(find_skip_duration_span("--skip-hide-duration: ;").is_none());
    }
}

#[cfg(test)]
mod numeric_contract_tests {
    #[test]
    fn analyzer_enums_accept_numbers_in_values_and_dictionary_keys() {
        use super::{AnalysisMode as Mode, AnalyzerAction as Action, UpdateAnalyzerActionsRequest};
        let body: UpdateAnalyzerActionsRequest = crate::extract::deserialize_mvc(
            r#"{"AnalyzerActions":{"0":"2","Credits":3,"999":-1}}"#,
        )
        .unwrap();
        assert_eq!(
            body.analyzer_actions[&Mode::Introduction],
            Action::Chromaprint
        );
        assert_eq!(body.analyzer_actions[&Mode::Credits], Action::BlackFrame);
        assert_eq!(
            body.analyzer_actions[&Mode::Unrecognized(999)],
            Action::Unrecognized(-1)
        );
        for bad in [
            r#"{"AnalyzerActions":{"Introduction":2.0}}"#,
            r#"{"AnalyzerActions":{"no-such-mode":2}}"#,
            r#"{"AnalyzerActions":{"0":"no-such-action"}}"#,
        ] {
            assert!(crate::extract::deserialize_mvc::<UpdateAnalyzerActionsRequest>(bad).is_err());
        }
    }
    #[test]
    fn segment_contract_numbers_accept_quoted_values() {
        assert_eq!(
            crate::extract::contract_numbers::check_model(
                "Segment",
                super::Segment::output(uuid::Uuid::nil(), 0.0, 0.0)
            ),
            2
        );
    }
}
