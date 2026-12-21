//! `PlaystateController` — mark played/unplayed + session playback reporting.
//!
//! Ports Jellyfin's `PlaystateController` (tagged `Session` / `UserData`):
//!
//! - `POST`/`DELETE /UserPlayedItems/{itemId}` — mark an item played / unplayed
//!   for the caller (and every additional user on the session), returning the
//!   refreshed [`UserItemDataDto`].
//! - `POST /Sessions/Playing` — report playback start.
//! - `POST /Sessions/Playing/Progress` — report playback progress.
//! - `POST /Sessions/Playing/Ping` — ping a playback session.
//! - `POST /Sessions/Playing/Stopped` — report playback stop.
//! - `POST`/`DELETE /PlayingItems/{itemId}` (+ `/Progress`) — the obsolete
//!   query-param forms of start/progress/stop, kept for older clients.
//!
//! Faithfulness notes:
//! - `ValidatePlayMethod` keeps a reported `Transcode` only while the transcode
//!   runtime (`AppState::hls`) runs a job for the report's play session, and
//!   downgrades it to `DirectPlay` otherwise.
//! - `PingPlaybackSession`, the progress report's keep-alive and the stop
//!   report's kill go to the same runtime (`PingTranscodingJob`,
//!   `KillTranscodingJobs`) before the report reaches the `SessionManager`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use ferrofin_model::dto::UserItemDataDto;
use ferrofin_model::session::{
    PlayMethod, PlaybackProgressInfo, PlaybackStartInfo, PlaybackStopInfo, RepeatMode,
};
use uuid::Uuid;

use crate::auth::RequireAuth;
use crate::error::ApiError;
use crate::extract::{DotnetGuid, JsonBody, Query};
use crate::handlers::items::{resolve_user, user_uuid};
use crate::handlers::session_ctx::{current_session, current_session_id};
use crate::state::AppState;

/// Query parameters for the mark-played route (`datePlayed` + optional `userId`).
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MarkPlayedQuery {
    /// The target user; defaults to the authenticated caller when absent.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
    /// Optional date the item was played; defaults to now.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_date_time::deserialize_optional_legacy_date_time"
    )]
    date_played: Option<chrono::DateTime<chrono::Utc>>,
}

/// Query parameters for the unmark-played route (optional `userId`).
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserIdQuery {
    /// The target user; defaults to the authenticated caller when absent.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
}

/// `POST /UserPlayedItems/{itemId}` — marks an item played for the user.
///
/// Port of `PlaystateController.MarkPlayedItem`: resolve the user + item, mark
/// it played (via [`UserDataManager::mark_played`](ferrofin_traits::library::UserDataManager::mark_played)),
/// then apply the same mark to every additional user on the caller's session.
#[utoipa::path(
    post,
    path = "/UserPlayedItems/{itemId}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("datePlayed" = Option<String>, Query, description = "Optional date the item was played")
    ),
    responses(
        (status = 200, description = "Item marked as played (UserItemDataDto)", body = UserItemDataDto),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item or user not found")
    ),
    tag = "ferrofin"
)]
async fn mark_played_item(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<MarkPlayedQuery>,
) -> Result<Json<UserItemDataDto>, ApiError> {
    let user = resolve_user(&state, &auth, query.user_id).await?;
    let user_id = user_uuid(&user)?;
    assert_item_exists(&state, item_id, &user).await?;

    let dto = state
        .user_data
        .mark_played(user_id, item_id, query.date_played)
        .await?;

    for guest in additional_user_ids(&state, &auth).await? {
        state
            .user_data
            .mark_played(guest, item_id, query.date_played)
            .await?;
    }

    Ok(Json(dto))
}

/// `DELETE /UserPlayedItems/{itemId}` — marks an item unplayed for the user.
///
/// Port of `PlaystateController.MarkUnplayedItem`.
#[utoipa::path(
    delete,
    path = "/UserPlayedItems/{itemId}",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 200, description = "Item marked as unplayed (UserItemDataDto)", body = UserItemDataDto),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item or user not found")
    ),
    tag = "ferrofin"
)]
async fn mark_unplayed_item(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<UserIdQuery>,
) -> Result<Json<UserItemDataDto>, ApiError> {
    let user = resolve_user(&state, &auth, query.user_id).await?;
    let user_id = user_uuid(&user)?;
    assert_item_exists(&state, item_id, &user).await?;

    let dto = state.user_data.mark_unplayed(user_id, item_id).await?;

    for guest in additional_user_ids(&state, &auth).await? {
        state.user_data.mark_unplayed(guest, item_id).await?;
    }

    Ok(Json(dto))
}

/// `POST /Users/{userId}/PlayedItems/{itemId}` — the legacy per-user played
/// route jellyfin-web still calls (the contract form is `/UserPlayedItems/...`).
async fn mark_played_for_user(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((DotnetGuid(user_id), DotnetGuid(item_id))): Path<(DotnetGuid, DotnetGuid)>,
    Query(query): Query<MarkPlayedQuery>,
) -> Result<Json<UserItemDataDto>, ApiError> {
    let user = resolve_user(&state, &auth, Some(user_id)).await?;
    let uid = user_uuid(&user)?;
    assert_item_exists(&state, item_id, &user).await?;
    let dto = state
        .user_data
        .mark_played(uid, item_id, query.date_played)
        .await?;
    for guest in additional_user_ids(&state, &auth).await? {
        state
            .user_data
            .mark_played(guest, item_id, query.date_played)
            .await?;
    }
    Ok(Json(dto))
}

/// `DELETE /Users/{userId}/PlayedItems/{itemId}` — legacy per-user mark-unplayed.
async fn unmark_played_for_user(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((DotnetGuid(user_id), DotnetGuid(item_id))): Path<(DotnetGuid, DotnetGuid)>,
) -> Result<Json<UserItemDataDto>, ApiError> {
    let user = resolve_user(&state, &auth, Some(user_id)).await?;
    let uid = user_uuid(&user)?;
    assert_item_exists(&state, item_id, &user).await?;
    let dto = state.user_data.mark_unplayed(uid, item_id).await?;
    for guest in additional_user_ids(&state, &auth).await? {
        state.user_data.mark_unplayed(guest, item_id).await?;
    }
    Ok(Json(dto))
}

/// `POST /Sessions/Playing` — reports playback has started.
///
/// Port of `PlaystateController.ReportPlaybackStart`.
#[utoipa::path(
    post,
    path = "/Sessions/Playing",
    request_body = PlaybackStartInfo,
    responses((status = 204, description = "Playback start recorded")),
    tag = "ferrofin"
)]
async fn report_playback_start(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    JsonBody(mut info): JsonBody<PlaybackStartInfo>,
) -> Result<StatusCode, ApiError> {
    info.play_method =
        validate_play_method(&state, info.play_method, info.play_session_id.as_deref()).await?;
    info.session_id = Some(current_session_id(&state, &auth).await?);
    state.sessions.on_playback_start(&info).await?;
    record_metrics_started(&state, info.play_session_id.as_deref()).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Best-effort playback-decision metrics update: marks the `PlaybackSessions`
/// row started. Never fails the report.
async fn record_metrics_started(state: &AppState, play_session_id: Option<&str>) {
    if let (Some(metrics), Some(psid)) = (state.playback_metrics.as_ref(), play_session_id) {
        let _ = metrics.record_started(psid).await;
    }
}

/// Best-effort Track-A metrics update: marks the `PlaybackSessions` row stopped
/// with the final position. Never fails the report.
async fn record_metrics_stopped(
    state: &AppState,
    play_session_id: Option<&str>,
    position_ticks: Option<i64>,
) {
    if let (Some(metrics), Some(psid)) = (state.playback_metrics.as_ref(), play_session_id) {
        let _ = metrics.record_stopped(psid, position_ticks).await;
    }
}

/// `POST /Sessions/Playing/Progress` — reports playback progress.
///
/// Port of `PlaystateController.ReportPlaybackProgress`.
#[utoipa::path(
    post,
    path = "/Sessions/Playing/Progress",
    request_body = PlaybackProgressInfo,
    responses((status = 204, description = "Playback progress recorded")),
    tag = "ferrofin"
)]
async fn report_playback_progress(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    JsonBody(mut info): JsonBody<PlaybackProgressInfo>,
) -> Result<StatusCode, ApiError> {
    info.play_method =
        validate_play_method(&state, info.play_method, info.play_session_id.as_deref()).await?;
    info.session_id = Some(current_session_id(&state, &auth).await?);
    // Each progress report keeps the session's transcode alive (upstream wires
    // SessionManager.PlaybackProgress → PingTranscodingJob) — without it the
    // idle reaper would kill a healthy transcode whose client doesn't send
    // explicit /Sessions/Playing/Ping calls.
    if let Some(psid) = info.play_session_id.as_deref().filter(|s| !s.is_empty()) {
        let _ = state
            .hls
            .ping_transcoding_job(psid, Some(info.is_paused))
            .await;
    }
    // The controller reports client-driven progress, so `is_automated` is false.
    state.sessions.on_playback_progress(&info, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for `POST /Sessions/Playing/Ping`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PingQuery {
    /// The playback session id to ping.
    play_session_id: String,
}

/// `POST /Sessions/Playing/Ping` — pings a playback session.
///
/// Port of `PlaystateController.PingPlaybackSession`: refreshes the keep-alive
/// timer of the session's transcoding job(s) via the HLS/transcode runtime
/// (`_transcodeManager.PingTranscodingJob(playSessionId, null)`) so an active
/// transcode is not reaped while the client is between segment requests. A ping
/// for a session with no live job is a successful `204` no-op.
#[utoipa::path(
    post,
    path = "/Sessions/Playing/Ping",
    params(("playSessionId" = String, Query, description = "Playback session id")),
    responses((status = 204, description = "Playback session pinged")),
    tag = "ferrofin"
)]
async fn ping_playback_session(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    Query(query): Query<PingQuery>,
) -> Result<StatusCode, ApiError> {
    state
        .hls
        .ping_transcoding_job(&query.play_session_id, None)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /Sessions/Playing/Stopped` — reports playback has stopped.
///
/// Port of `PlaystateController.ReportPlaybackStopped`.
#[utoipa::path(
    post,
    path = "/Sessions/Playing/Stopped",
    request_body = PlaybackStopInfo,
    responses((status = 204, description = "Playback stop recorded")),
    tag = "ferrofin"
)]
async fn report_playback_stopped(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    JsonBody(mut info): JsonBody<PlaybackStopInfo>,
) -> Result<StatusCode, ApiError> {
    info.session_id = Some(current_session_id(&state, &auth).await?);
    // A stop report kills the session's live transcode and deletes its partial
    // files (C# PlaystateController → KillTranscodingJobs). Without it the job
    // encodes to the end of the item for nobody.
    finish_playback_stop(state, auth, info).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The rest of a stop report: the kill of the session's transcodes, then the
/// stop itself (`SessionManager.OnPlaybackStopped`) and its metrics.
///
/// It runs on a task of its own, which the request awaits: the kill waits out
/// the partial-file deletion (`DeletePartialStreamFiles` waits 1.5 s first),
/// and a client that hangs up meanwhile must not cut off the stop's user-data
/// save. Upstream's action does not observe the disconnect, so it finishes.
async fn finish_playback_stop(
    state: AppState,
    auth: ferrofin_traits::options::AuthorizationInfo,
    info: PlaybackStopInfo,
) -> Result<(), ApiError> {
    // In the request's span: the request awaits it (LOGGING.md §4).
    tokio::spawn(tracing::Instrument::in_current_span(async move {
        kill_session_transcodes(&state, &auth, info.play_session_id.as_deref()).await;
        state.sessions.on_playback_stopped(&info).await?;
        record_metrics_stopped(&state, info.play_session_id.as_deref(), info.position_ticks).await;
        Ok(())
    }))
    .await
    .map_err(|error| {
        ApiError::Service(ferrofin_traits::error::ServiceError::backend(format!(
            "playback stop task failed: {error}"
        )))
    })?
}

/// Query parameters for the obsolete `POST /PlayingItems/{itemId}` start form.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyStartQuery {
    #[serde(default)]
    media_source_id: Option<String>,
    #[serde(default)]
    audio_stream_index: Option<i32>,
    #[serde(default)]
    subtitle_stream_index: Option<i32>,
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::nullable_enum"
    )]
    play_method: Option<PlayMethod>,
    #[serde(default)]
    live_stream_id: Option<String>,
    #[serde(default)]
    play_session_id: Option<String>,
    #[serde(default)]
    can_seek: Option<bool>,
}

/// `POST /PlayingItems/{itemId}` — obsolete playback-start form.
///
/// Port of `PlaystateController.OnPlaybackStart`: build a [`PlaybackStartInfo`]
/// from the query params and forward to the same reporting path.
#[utoipa::path(
    post,
    path = "/PlayingItems/{itemId}",
    params(("itemId" = String, Path, description = "The item id")),
    responses((status = 204, description = "Play start recorded")),
    tag = "ferrofin"
)]
async fn on_playback_start(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<LegacyStartQuery>,
) -> Result<StatusCode, ApiError> {
    let mut info = PlaybackStartInfo {
        can_seek: query.can_seek.unwrap_or(false),
        item_id,
        media_source_id: query.media_source_id,
        audio_stream_index: query.audio_stream_index,
        subtitle_stream_index: query.subtitle_stream_index,
        play_method: query.play_method.unwrap_or(PlayMethod::Transcode),
        play_session_id: query.play_session_id,
        live_stream_id: query.live_stream_id,
        ..PlaybackStartInfo::default()
    };
    info.play_method =
        validate_play_method(&state, info.play_method, info.play_session_id.as_deref()).await?;
    info.session_id = Some(current_session_id(&state, &auth).await?);
    state.sessions.on_playback_start(&info).await?;
    record_metrics_started(&state, info.play_session_id.as_deref()).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for the obsolete `POST /PlayingItems/{itemId}/Progress` form.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyProgressQuery {
    #[serde(default)]
    media_source_id: Option<String>,
    #[serde(default)]
    position_ticks: Option<i64>,
    #[serde(default)]
    audio_stream_index: Option<i32>,
    #[serde(default)]
    subtitle_stream_index: Option<i32>,
    #[serde(default)]
    volume_level: Option<i32>,
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::nullable_enum"
    )]
    play_method: Option<PlayMethod>,
    #[serde(default)]
    live_stream_id: Option<String>,
    #[serde(default)]
    play_session_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::nullable_enum"
    )]
    repeat_mode: Option<RepeatMode>,
    #[serde(default)]
    is_paused: Option<bool>,
    #[serde(default)]
    is_muted: Option<bool>,
}

/// `POST /PlayingItems/{itemId}/Progress` — obsolete progress form.
///
/// Port of `PlaystateController.OnPlaybackProgress`.
#[utoipa::path(
    post,
    path = "/PlayingItems/{itemId}/Progress",
    params(("itemId" = String, Path, description = "The item id")),
    responses((status = 204, description = "Play progress recorded")),
    tag = "ferrofin"
)]
async fn on_playback_progress(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<LegacyProgressQuery>,
) -> Result<StatusCode, ApiError> {
    let mut info = PlaybackProgressInfo {
        item_id,
        position_ticks: query.position_ticks,
        is_muted: query.is_muted.unwrap_or(false),
        is_paused: query.is_paused.unwrap_or(false),
        media_source_id: query.media_source_id,
        audio_stream_index: query.audio_stream_index,
        subtitle_stream_index: query.subtitle_stream_index,
        volume_level: query.volume_level,
        play_method: query.play_method.unwrap_or(PlayMethod::Transcode),
        play_session_id: query.play_session_id,
        live_stream_id: query.live_stream_id,
        repeat_mode: query.repeat_mode.unwrap_or(RepeatMode::RepeatNone),
        ..PlaybackProgressInfo::default()
    };
    info.play_method =
        validate_play_method(&state, info.play_method, info.play_session_id.as_deref()).await?;
    info.session_id = Some(current_session_id(&state, &auth).await?);
    // Keep the session's transcode alive, as the modern progress route does.
    if let Some(psid) = info.play_session_id.as_deref().filter(|s| !s.is_empty()) {
        let _ = state
            .hls
            .ping_transcoding_job(psid, Some(info.is_paused))
            .await;
    }
    state.sessions.on_playback_progress(&info, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for the obsolete `DELETE /PlayingItems/{itemId}` stop form.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyStopQuery {
    #[serde(default)]
    media_source_id: Option<String>,
    #[serde(default)]
    next_media_type: Option<String>,
    #[serde(default)]
    position_ticks: Option<i64>,
    #[serde(default)]
    live_stream_id: Option<String>,
    #[serde(default)]
    play_session_id: Option<String>,
}

/// `DELETE /PlayingItems/{itemId}` — obsolete playback-stop form.
///
/// Port of `PlaystateController.OnPlaybackStopped`.
#[utoipa::path(
    delete,
    path = "/PlayingItems/{itemId}",
    params(("itemId" = String, Path, description = "The item id")),
    responses((status = 204, description = "Playback stop recorded")),
    tag = "ferrofin"
)]
async fn on_playback_stopped(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<LegacyStopQuery>,
) -> Result<StatusCode, ApiError> {
    let mut info = PlaybackStopInfo {
        item_id,
        position_ticks: query.position_ticks,
        media_source_id: query.media_source_id,
        play_session_id: query.play_session_id,
        live_stream_id: query.live_stream_id,
        next_media_type: query.next_media_type,
        ..PlaybackStopInfo::default()
    };
    info.session_id = Some(current_session_id(&state, &auth).await?);
    // The legacy stop form kills the session's transcode too (same upstream path).
    finish_playback_stop(state, auth, info).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /Users/{userId}/PlayingItems/{itemId}` — path-scoped form of
/// `POST /PlayingItems/{itemId}`.
///
/// Upstream keeps the `/Users/{userId}/…` forms `[Obsolete]` and hidden from
/// the OpenAPI doc but still serves them; the path `userId` is ignored there
/// too — the session (and thus the user) comes from the auth token.
async fn on_playback_start_for_user(
    state: State<AppState>,
    auth: RequireAuth,
    Path((DotnetGuid(_user_id), DotnetGuid(item_id))): Path<(DotnetGuid, DotnetGuid)>,
    query: Query<LegacyStartQuery>,
) -> Result<StatusCode, ApiError> {
    on_playback_start(state, auth, Path(DotnetGuid(item_id)), query).await
}

/// `POST /Users/{userId}/PlayingItems/{itemId}/Progress` — path-scoped form of
/// `POST /PlayingItems/{itemId}/Progress`.
async fn on_playback_progress_for_user(
    state: State<AppState>,
    auth: RequireAuth,
    Path((DotnetGuid(_user_id), DotnetGuid(item_id))): Path<(DotnetGuid, DotnetGuid)>,
    query: Query<LegacyProgressQuery>,
) -> Result<StatusCode, ApiError> {
    on_playback_progress(state, auth, Path(DotnetGuid(item_id)), query).await
}

/// `DELETE /Users/{userId}/PlayingItems/{itemId}` — path-scoped form of
/// `DELETE /PlayingItems/{itemId}`.
async fn on_playback_stopped_for_user(
    state: State<AppState>,
    auth: RequireAuth,
    Path((DotnetGuid(_user_id), DotnetGuid(item_id))): Path<(DotnetGuid, DotnetGuid)>,
    query: Query<LegacyStopQuery>,
) -> Result<StatusCode, ApiError> {
    on_playback_stopped(state, auth, Path(DotnetGuid(item_id)), query).await
}

/// Kills the live transcode job(s) of a stopping playback session, matched by
/// its `playSessionId`, deleting their partial files (C# `PlaystateController`
/// → `_transcodeManager.KillTranscodingJobs(deviceId, playSessionId, _ => true)`),
/// awaited whole as upstream awaits it: the deletion included. A stop with no
/// play session id, or a blank one, kills nothing, as upstream calls it only
/// `if (!string.IsNullOrWhiteSpace(PlaySessionId))`.
///
/// Best-effort: a stop report must still record playstate even if the kill
/// dispatch fails, so the error is logged, not returned.
async fn kill_session_transcodes(
    state: &AppState,
    auth: &ferrofin_traits::options::AuthorizationInfo,
    play_session_id: Option<&str>,
) {
    let Some(play_session_id) = play_session_id.filter(|id| !id.trim().is_empty()) else {
        return;
    };
    let request = ferrofin_traits::media_encoding::HlsStreamRequest {
        play_session_id: Some(play_session_id.to_owned()),
        device_id: auth.device_id.clone(),
        ..Default::default()
    };
    if let Err(error) = state.hls.stop_encoding_awaiting_deletion(&request).await {
        tracing::warn!(%error, "failed to stop transcodes for a stopped playback session");
    }
}

/// C# `ValidatePlayMethod`: a `Transcode` report stays one only while a
/// transcoding job runs for its play session
/// (`_transcodeManager.GetTranscodingJob(playSessionId)`, none for a blank id),
/// and is `DirectPlay` otherwise. Other methods pass through unchanged.
async fn validate_play_method(
    state: &AppState,
    method: PlayMethod,
    play_session_id: Option<&str>,
) -> Result<PlayMethod, ApiError> {
    if method != PlayMethod::Transcode {
        return Ok(method);
    }
    let job = match play_session_id.filter(|id| !id.trim().is_empty()) {
        Some(id) => state.hls.get_transcoding_job(id).await?,
        None => None,
    };
    Ok(if job.is_some() {
        method
    } else {
        PlayMethod::DirectPlay
    })
}

/// Asserts the item exists (C# `GetItemById` null-check → `404`). The nil id
/// is a `400`: `GetItemById(Guid.Empty)` throws.
async fn assert_item_exists(
    state: &AppState,
    item_id: Uuid,
    user: &ferrofin_db::entities::users::UserEntity,
) -> Result<(), ApiError> {
    super::user_library::reject_nil_item_id(item_id)?;
    state
        .library
        .get_item_by_id_for_user(item_id, Some(user))
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("item {item_id}")))?;
    Ok(())
}

/// The ids of the additional (guest) users on the caller's current session.
///
/// Mirrors the `session.AdditionalUsers` iteration in C# `MarkPlayedItem` /
/// `MarkUnplayedItem`: each guest is confirmed to still resolve (C#
/// `GetUserById` null-check → `404`) before its id is returned.
async fn additional_user_ids(
    state: &AppState,
    auth: &ferrofin_traits::options::AuthorizationInfo,
) -> Result<Vec<Uuid>, ApiError> {
    let session = current_session(state, auth).await?;
    let Some(additional) = session.additional_users else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::with_capacity(additional.len());
    for guest in additional {
        state
            .users
            .get_user_by_id(guest.user_id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("user {}", guest.user_id)))?;
        ids.push(guest.user_id);
    }
    Ok(ids)
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/Users/{userId}/PlayedItems/{itemId}",
            post(mark_played_for_user).delete(unmark_played_for_user),
        )
        .route(
            "/UserPlayedItems/{itemId}",
            post(mark_played_item).delete(mark_unplayed_item),
        )
        .route("/Sessions/Playing", post(report_playback_start))
        .route("/Sessions/Playing/Progress", post(report_playback_progress))
        .route("/Sessions/Playing/Ping", post(ping_playback_session))
        .route("/Sessions/Playing/Stopped", post(report_playback_stopped))
        .route(
            "/PlayingItems/{itemId}",
            post(on_playback_start).delete(on_playback_stopped),
        )
        .route(
            "/PlayingItems/{itemId}/Progress",
            post(on_playback_progress),
        )
        .route(
            "/Users/{userId}/PlayingItems/{itemId}",
            post(on_playback_start_for_user).delete(on_playback_stopped_for_user),
        )
        .route(
            "/Users/{userId}/PlayingItems/{itemId}/Progress",
            post(on_playback_progress_for_user),
        )
}

crate::query::query_parameters! {
    MarkPlayedQuery {} => [("post", "/UserPlayedItems/{itemId}")];
    UserIdQuery {} => [("delete", "/UserPlayedItems/{itemId}")];
    PingQuery {} => [("post", "/Sessions/Playing/Ping")];
    LegacyStartQuery {} => [("post", "/PlayingItems/{itemId}")];
    LegacyProgressQuery {} => [("post", "/PlayingItems/{itemId}/Progress")];
    LegacyStopQuery {} => [("delete", "/PlayingItems/{itemId}")];
}
