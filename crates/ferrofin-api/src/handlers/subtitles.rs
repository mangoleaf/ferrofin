//! `SubtitleController` — subtitle management + fallback fonts.
//!
//! Ports the portable slice of Jellyfin's `SubtitleController`:
//! - `DELETE /Videos/{itemId}/Subtitles/{index}` — delete an external
//!   subtitle file, then refresh the item.
//! - `POST /Videos/{itemId}/Subtitles` — upload an external subtitle file.
//! - `GET /Items/{itemId}/RemoteSearch/Subtitles/{language}` — search providers.
//! - `POST /Items/{itemId}/RemoteSearch/Subtitles/{subtitleId}` — download one.
//! - `GET /Providers/Subtitles/Subtitles/{subtitleId}` — fetch a remote subtitle.
//!
//! Delete, upload, remote search, download and get go through the
//! [`SubtitleManager`](ferrofin_traits::subtitles::SubtitleManager) seam, which
//! searches the registered subtitle providers (OpenSubtitles), routes a
//! download or fetch to the provider the id names, and saves or removes the
//! external subtitle file; the item refresh that follows records the change in
//! its streams.
//!
//! On-the-fly subtitle *conversion*: the
//! `Videos/{itemId}/{container}/Subtitles/{index}/{format}` (with and without a
//! start-position segment) routes call the
//! [`SubtitleEncoder`](ferrofin_traits::media_encoding::SubtitleEncoder) seam
//! (ffmpeg-backed `SubtitleEncoderImpl` at the composition root; the disabled
//! stub `404`s), and the `subtitles.m3u8` route builds the segment playlist from
//! the media source's runtime. The `FallbackFont` routes resolve
//! `EncodingOptions.FallbackFontPath` (via the config seam's
//! `get_encoding_options`) and enumerate / stream fonts through the
//! [`FileSystem`](ferrofin_traits::filesystem::FileSystem) seam, on the
//! blocking pool.

use std::fmt::Write as _;

use axum::extract::{Path, Request, State};
use axum::handler::Handler;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ferrofin_model::entities::MediaStreamType;
use ferrofin_model::entities_media::MediaStream;
use ferrofin_model::providers::RemoteSubtitleInfo;
use ferrofin_model::secret::Secret;
use ferrofin_model::subtitles::FontFile;
use ferrofin_traits::subtitles::{SubtitleResponse, SubtitleSearchRequest};
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;
use ferrofin_util::ticks::TICKS_PER_SECOND;
use uuid::Uuid;

use crate::auth::{RequireAdmin, RequireAuth, RequireSubtitleManagement};
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{
    DotnetGuid, JsonBody, Query, RequiredRouteString, RouteParameter, blank_route_values,
    upload_body_limit,
};
use crate::handlers::image_upload::decode_base64;
use crate::handlers::items::resolve_user_opt;
use crate::handlers::streaming::{
    opened_file_response, physical_file_precondition, require_streamable_item,
    stream_route_container,
};
use crate::handlers::{queue_high_priority_refresh, run_detached, run_item_refresh};
use crate::state::AppState;

/// The MIME type Jellyfin serves an HLS subtitle playlist with
/// (`MimeTypes.GetMimeType("playlist.m3u8")`).
const HLS_PLAYLIST_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";

/// The maximum total size of fallback fonts served by `GET /FallbackFont/Fonts`
/// (Jellyfin's hard-coded 20 MiB cap; fonts past it are dropped).
const FALLBACK_FONT_MAX_TOTAL_BYTES: i64 = 20 * 1024 * 1024;

/// The fallback-font file extensions Jellyfin enumerates
/// (`.woff`/`.woff2`/`.ttf`/`.otf`).
const FALLBACK_FONT_EXTENSIONS: &[&str] = &[".woff", ".woff2", ".ttf", ".otf"];

/// Ensures an item exists, returning `NotFound()`'s `ProblemDetails` `404`
/// otherwise (`GetItemById<BaseItem>`, as `DeleteSubtitle` resolves it).
async fn require_item(
    state: &AppState,
    item_id: Uuid,
    auth: &ferrofin_traits::options::AuthorizationInfo,
) -> Result<(), ApiError> {
    if state
        .library
        .get_item_by_id_for_user(item_id, auth.user.as_deref())
        .await?
        .is_none()
    {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    Ok(())
}

/// Ensures the item exists **and is a video**, returning `404` otherwise.
///
/// Mirrors the C# `GetItemById<Video>(itemId, User.GetUserId())` null check of
/// `SearchRemoteSubtitles`, `DownloadRemoteSubtitles`, `UploadSubtitle` and
/// `GetSubtitlePlaylist`: a series, season or audio id is a `404`, so no
/// subtitle sidecar is ever written beside a non-video path.
async fn require_video(
    state: &AppState,
    item_id: Uuid,
    auth: &ferrofin_traits::options::AuthorizationInfo,
) -> Result<(), ApiError> {
    let is_video = state
        .library
        .get_item_by_id_for_user(item_id, auth.user.as_deref())
        .await?
        .is_some_and(|item| super::videos::is_video(&item));
    if !is_video {
        return Err(ApiError::NotFound(format!("item {item_id}")));
    }
    Ok(())
}

/// `DELETE /Videos/{itemId}/Subtitles/{index}` — delete an external subtitle.
///
/// Port of `SubtitleController.DeleteSubtitle`, which requires elevation,
/// independently of the subtitle-management permission: `NotFound()` when the
/// item is missing, else `204` once `SubtitleManager.DeleteSubtitles` has
/// deleted the subtitle's file and awaited the item's refresh, whose re-probe
/// drops that stream and renumbers the rest. A refresh that cannot probe (no
/// ffprobe, a failed probe) leaves the rows, so the rows of subtitle files no
/// longer on disk are dropped after it. A nil id (`GetItemById`) and an
/// index with no subtitle file (no subtitle stream there, or an embedded one)
/// throw `ArgumentException`s upstream, and a subtitle whose folder is missing
/// throws `File.Delete`'s `DirectoryNotFoundException`, before the refresh. So
/// every failure but the missing item is answered as `ExceptionMiddleware`
/// answers a throw: `400` or `404`, `text/plain`, "Error processing request.".
#[utoipa::path(
    delete,
    path = "/Videos/{itemId}/Subtitles/{index}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("index" = i32, Path, description = "The index of the subtitle file")
    ),
    responses(
        (status = 204, description = "Subtitle deleted"),
        (status = 400, description = "No subtitle file at that index"),
        (status = 404, description = "Item not found, or the subtitle's folder is missing")
    ),
    tag = "ferrofin"
)]
async fn delete_subtitle(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(item_id), index)): Path<(DotnetGuid, String)>,
) -> Response {
    let index: i32 = match crate::query::bind_route_number(&index, "index") {
        Ok(index) => index,
        Err(err) => return err.into_response(),
    };
    let deleted = async move {
        if item_id.is_nil() {
            return Err(ApiError::BadRequest("Guid can't be empty".to_owned()));
        }
        require_item(&state, item_id, &auth).await?;
        // Upstream finishes the delete and its refresh for a client that hangs up.
        run_detached(async move {
            state.subtitles.delete_subtitles(item_id, index).await?;
            run_item_refresh(&state, item_id).await?;
            // After the refresh, which rewrites the rows only when it probes.
            Ok::<(), ApiError>(state.subtitles.drop_missing_subtitle_rows(item_id).await?)
        })
        .await
    }
    .await;
    match deleted {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        // `NotFound()` is an action result, not a throw.
        Err(error @ ApiError::Problem(_)) => error.into_response(),
        Err(error) => error.into_exception_response(),
    }
}

/// The `POST /Videos/{itemId}/Subtitles` request body — a base64-encoded subtitle
/// plus its metadata (port of the C# `UploadSubtitleDto`).
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "PascalCase")]
struct UploadSubtitleDto {
    /// The subtitle language (three-letter ISO code).
    language: String,
    /// The subtitle format (e.g. `srt`, `ass`).
    format: String,
    /// Whether the subtitle is forced.
    is_forced: bool,
    /// Whether the subtitle is for the hearing impaired (SDH).
    is_hearing_impaired: bool,
    /// The base64-encoded subtitle file bytes.
    data: String,
}

/// `POST /Videos/{itemId}/Subtitles` — upload an external subtitle file.
///
/// Port of `SubtitleController.UploadSubtitle`: `404` when the item is missing,
/// `400` when the `Data` is not valid base64. The decoded bytes are handed to the
/// [`SubtitleManager`](ferrofin_traits::subtitles::SubtitleManager), which
/// writes them beside the item as an external subtitle file. Then a metadata
/// refresh is queued, whose probe records the file as a stream, and `204` is
/// returned. Subtitle management is checked before decoding or writing the
/// upload. The save and the refresh finish for a client that hangs up, as
/// upstream's do.
#[utoipa::path(
    post,
    path = "/Videos/{itemId}/Subtitles",
    params(("itemId" = String, Path, description = "The item the subtitle belongs to")),
    request_body = UploadSubtitleDto,
    responses(
        (status = 204, description = "Subtitle uploaded"),
        (status = 400, description = "Invalid subtitle data"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn upload_subtitle(
    State(state): State<AppState>,
    RequireSubtitleManagement(auth): RequireSubtitleManagement,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    JsonBody(body): JsonBody<UploadSubtitleDto>,
) -> Result<StatusCode, ApiError> {
    require_video(&state, item_id, &auth).await?;
    let content = decode_base64(&body.data)
        .ok_or_else(|| ApiError::BadRequest("subtitle data is not valid base64".to_owned()))?;
    let response = SubtitleResponse {
        language: body.language,
        format: body.format,
        is_forced: body.is_forced,
        is_hearing_impaired: body.is_hearing_impaired,
        content,
    };
    // Upstream finishes the save and its queued refresh for a client that hangs up.
    run_detached(async move {
        state.subtitles.upload_subtitle(item_id, &response).await?;
        queue_high_priority_refresh(&state, item_id).await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for `GET /Items/{itemId}/RemoteSearch/Subtitles/{language}`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteSearchQuery {
    /// Optional. Only show subtitles which are a perfect match.
    #[serde(default)]
    is_perfect_match: Option<bool>,
}

/// `{language}`, the `[FromRoute, Required] string` of `SearchRemoteSubtitles`.
struct Language;

impl RouteParameter for Language {
    const NAME: &'static str = "language";
}

/// `GET /Items/{itemId}/RemoteSearch/Subtitles/{language}` — search providers.
///
/// Port of `SubtitleController.SearchRemoteSubtitles`: `404` for a missing item,
/// else the (possibly empty) provider results for the language.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/RemoteSearch/Subtitles/{language}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("language" = String, Path, description = "The language of the subtitles"),
        ("isPerfectMatch" = Option<bool>, Query, description = "Only show subtitles which are a perfect match")
    ),
    responses(
        (status = 200, description = "Subtitles retrieved", body = [RemoteSubtitleInfo]),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn search_remote_subtitles(
    State(state): State<AppState>,
    RequireSubtitleManagement(auth): RequireSubtitleManagement,
    RequiredRouteString(language, _): RequiredRouteString<Language>,
    Path((DotnetGuid(item_id), _)): Path<(DotnetGuid, String)>,
    Query(query): Query<RemoteSearchQuery>,
) -> Result<Json<Vec<RemoteSubtitleInfo>>, ApiError> {
    require_video(&state, item_id, &auth).await?;
    // The manager enriches this from the resolved item (name/year/imdb/…) before
    // querying providers; the handler supplies the caller-visible fields.
    let request = SubtitleSearchRequest {
        item_id,
        language,
        is_perfect_match: query.is_perfect_match,
        is_automated: false,
        ..Default::default()
    };
    let results = state.subtitles.search_subtitles(&request).await?;
    Ok(Json(results))
}

/// `{subtitleId}`, the `[FromRoute, Required] string` of
/// `DownloadRemoteSubtitles`, which the router registers as `{language}`.
struct DownloadedSubtitleId;

impl RouteParameter for DownloadedSubtitleId {
    const NAME: &'static str = "subtitleId";
    const ROUTE_NAME: &'static str = "language";
}

/// `POST /Items/{itemId}/RemoteSearch/Subtitles/{subtitleId}` — download one.
///
/// Port of `SubtitleController.DownloadRemoteSubtitles`: `404` for a missing
/// item, else `204` after attempting the download and queueing a metadata
/// refresh. Like the C# `try`, a failure of either is logged at error and still
/// answered `204`. Both finish, and a failure is logged, for a client that
/// hangs up (`CancellationToken.None`). After router normalization the
/// trailing id segment is captured as `{language}`.
#[utoipa::path(
    post,
    path = "/Items/{itemId}/RemoteSearch/Subtitles/{language}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("language" = String, Path, description = "The subtitle id")
    ),
    responses(
        (status = 204, description = "Subtitle downloaded"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn download_remote_subtitles(
    State(state): State<AppState>,
    RequireSubtitleManagement(auth): RequireSubtitleManagement,
    RequiredRouteString(subtitle_id, _): RequiredRouteString<DownloadedSubtitleId>,
    Path((DotnetGuid(item_id), _)): Path<(DotnetGuid, String)>,
) -> Result<StatusCode, ApiError> {
    require_video(&state, item_id, &auth).await?;
    // Upstream finishes the download and its queued refresh for a client that
    // hangs up (`CancellationToken.None`), and its `catch` logs a failure.
    run_detached(async move {
        let downloaded = async {
            state
                .subtitles
                .download_subtitles(item_id, &subtitle_id)
                .await?;
            queue_high_priority_refresh(&state, item_id).await
        }
        .await;
        if let Err(error) = downloaded {
            tracing::error!(%item_id, ?subtitle_id, %error, "Error downloading subtitles");
        }
        Ok::<_, ApiError>(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `{subtitleId}`, the `[FromRoute, Required] string` of `GetRemoteSubtitles`.
struct RemoteSubtitleId;

impl RouteParameter for RemoteSubtitleId {
    const NAME: &'static str = "subtitleId";
}

/// `GET /Providers/Subtitles/Subtitles/{subtitleId}` — fetch a remote subtitle.
///
/// Port of `SubtitleController.GetRemoteSubtitles`: streams the raw subtitle
/// bytes with a MIME type derived from its format. The id's provider prefix
/// picks the registered provider that fetches the file; an id naming no
/// provider is a `400`.
#[utoipa::path(
    get,
    path = "/Providers/Subtitles/Subtitles/{subtitleId}",
    params(("subtitleId" = String, Path, description = "The subtitle id")),
    responses((status = 200, description = "File returned")),
    tag = "ferrofin"
)]
async fn get_remote_subtitles(
    State(state): State<AppState>,
    RequireSubtitleManagement(_auth): RequireSubtitleManagement,
    RequiredRouteString(subtitle_id, _): RequiredRouteString<RemoteSubtitleId>,
) -> Result<Response, ApiError> {
    let result = state.subtitles.get_remote_subtitles(&subtitle_id).await?;
    let mime = subtitle_mime(&result.format);
    Ok(([(header::CONTENT_TYPE, mime)], result.content).into_response())
}

/// `MimeTypes.GetMimeType("file." + format)`: the type of a subtitle body of
/// `format`, `application/octet-stream` for one the table does not name.
fn subtitle_mime(format: &str) -> &'static str {
    ferrofin_model::net::mime_types::get_mime_type(&format!("file.{format}"))
}

/// Extracts the subtitle output format from a captured route segment.
///
/// The axum route normalizes Jellyfin's `Stream.{routeFormat}` to a single
/// `{routeFormat}` capture holding the whole segment (e.g. `Stream.vtt`), so the
/// literal `Stream.` prefix is stripped and the trailing extension taken. A bare
/// segment without the prefix (defensive) is returned as-is. The C# `js` alias
/// maps to `json`.
fn parse_subtitle_format(segment: &str) -> String {
    let ext = segment
        .rsplit_once('.')
        .map_or(segment, |(_, ext)| ext)
        .to_ascii_lowercase();
    if ext == "js" { "json".to_owned() } else { ext }
}

/// Query parameters shared by the on-the-fly subtitle-conversion routes.
///
/// Keys bind ignoring case ([`crate::extract::Query`]), so the PascalCase keys
/// the server emits in its own HLS subtitle-playlist links
/// (`stream.vtt?CopyTimestamps=true&AddVttTimeMap=…`) reach these fields.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubtitleStreamQuery {
    /// Optional. The end position of the subtitle in ticks.
    #[serde(default)]
    end_position_ticks: Option<i64>,
    /// Optional. Whether to copy (preserve) the original timestamps.
    #[serde(default)]
    copy_timestamps: bool,
    /// Optional. Whether to prepend a WebVTT `X-TIMESTAMP-MAP` header.
    #[serde(default)]
    add_vtt_time_map: bool,
    /// The start position of the subtitle in ticks. Nullable: upstream's
    /// route-ticks action takes `long? startPositionTicks` (an empty value is
    /// unset there), the other `long startPositionTicks = 0`.
    #[serde(default)]
    start_position_ticks: Option<i64>,
}

/// Serves an encoded subtitle: converts the stream, then wraps the bytes with the
/// format's MIME type, adding the WebVTT time-map header when requested.
async fn encode_subtitle_response(
    state: &AppState,
    item_id: Uuid,
    media_source_id: &str,
    index: i32,
    format: &str,
    query: &SubtitleStreamQuery,
) -> Result<Response, ApiError> {
    let bytes = state
        .subtitle_encoder
        .get_subtitles(
            item_id,
            media_source_id,
            index,
            format,
            query.start_position_ticks.unwrap_or(0),
            query.end_position_ticks.unwrap_or(0),
            query.copy_timestamps,
        )
        .await?;

    let mime = subtitle_mime(format);

    // For WebVTT with AddVttTimeMap, splice the MPEG-TS offset the HLS spec wants
    // (port of the `WEBVTT` → `WEBVTT\nX-TIMESTAMP-MAP=…` string replace).
    if format.eq_ignore_ascii_case("vtt") && query.add_vtt_time_map {
        // Jellyfin reads the encoded stream through a BOM-detecting StreamReader and
        // re-encodes the text without a preamble. Its WebVTT writer emits no BOM, but a
        // `.vtt` file served verbatim can carry one, and it does not survive this path.
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim_prefix('\u{feff}').replace(
            "WEBVTT",
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000",
        );
        return Ok(([(header::CONTENT_TYPE, mime)], text.into_bytes()).into_response());
    }

    Ok(([(header::CONTENT_TYPE, mime)], bytes).into_response())
}

/// `SubtitleController.GetGraphicalSubtitlePath` (v12.2): the local file a
/// PGS or VobSub track can be handed to the client untouched, a `.sup`/PGS
/// payload or an extracted `.mks`, or `None` when it has to be encoded: a
/// VobSub `.idx`/`.sub` pair (which the encoder converts), a remotely hosted
/// file, or a track that is not graphical.
///
/// Divergence: upstream reads the static sources, whose path of a symlinked
/// file is the link, where the text subtitles and the transcodes read the
/// playback sources, whose path is the link's target. The subtitle cache is
/// valid for one path (PR 18577), so there each switch between a graphical
/// and a text track extracts the whole file again; here all read the same.
async fn graphical_subtitle_path(
    state: &AppState,
    item_id: Uuid,
    media_source_id: &str,
    index: i32,
) -> Result<Option<String>, ApiError> {
    let sources = state
        .media_sources
        .get_playback_media_sources(item_id, Uuid::nil(), false, false)
        .await?;
    let Some(source) = sources.into_iter().find(|source| {
        source
            .id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(media_source_id))
    }) else {
        return Ok(None);
    };
    let Some(stream) = source
        .media_streams
        .iter()
        .find(|stream| stream.stream_type == MediaStreamType::Subtitle && stream.index == index)
    else {
        return Ok(None);
    };
    if !(stream.is_pgs_subtitle_stream() || stream.is_vob_sub_subtitle_stream()) {
        return Ok(None);
    }
    // Extracts an embedded track first.
    let path = state
        .subtitle_encoder
        .get_subtitle_file_path(stream, &source)
        .await?;
    let extension = std::path::Path::new(&path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    if !(MediaStream::is_pgs_format(Some(extension)) || extension.eq_ignore_ascii_case("mks")) {
        return Ok(None);
    }
    Ok(tokio::fs::try_exists(&path)
        .await
        .unwrap_or(false)
        .then_some(path))
}

/// `GetSubtitle`'s graphical branch: a PGS or VobSub request whose track has
/// a local file is answered with that file, Range processing on and typed by
/// `MimeTypes.GetMimeType(path)` (`PhysicalFile(path, mime, true)`). `None`
/// leaves the request to the encoder.
async fn serve_graphical_subtitle(
    state: &AppState,
    item_id: Uuid,
    media_source_id: &str,
    index: i32,
    format: &str,
    request: Request,
) -> Result<Option<Response>, ApiError> {
    if !(MediaStream::is_pgs_format(Some(format)) || MediaStream::is_vob_sub_format(Some(format))) {
        return Ok(None);
    }
    let Some(path) = graphical_subtitle_path(state, item_id, media_source_id, index).await? else {
        return Ok(None);
    };
    Ok(Some(
        crate::handlers::streaming::serve_physical_file(&path, request).await?,
    ))
}

/// `{routeMediaSourceId}`, the `[FromRoute, Required] string` of `GetSubtitle`
/// and `GetSubtitleWithTicks`, which the router registers as `{container}`.
struct RouteMediaSourceId;

impl RouteParameter for RouteMediaSourceId {
    const NAME: &'static str = "routeMediaSourceId";
    const ROUTE_NAME: &'static str = "container";
}

/// `GET /Videos/{itemId}/{container}/Subtitles/{index}/{routeFormat}` — convert a
/// subtitle stream to the requested format on the fly.
///
/// Port of `SubtitleController.GetSubtitle` (the `Stream.{format}` route). The
/// `{container}` segment is the media source id; `{routeFormat}` collapses the
/// `Stream.{format}` literal. A PGS or VobSub track with a local `.sup` or
/// `.mks` is served raw, with Range ([`serve_graphical_subtitle`]). Otherwise
/// the [`SubtitleEncoder`] resolves the source, charset-normalizes the stream
/// and converts it over `[start, end]`; with no encoder wired (disabled stub)
/// this surfaces as `404`.
#[utoipa::path(
    get,
    path = "/Videos/{itemId}/{container}/Subtitles/{index}/{routeFormat}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("container" = String, Path, description = "The media source id"),
        ("index" = i32, Path, description = "The subtitle stream index"),
        ("routeFormat" = String, Path, description = "The requested subtitle format (Stream.{format})"),
        ("endPositionTicks" = Option<i64>, Query, description = "The end position of the subtitle in ticks"),
        ("copyTimestamps" = Option<bool>, Query, description = "Whether to copy the timestamps"),
        ("addVttTimeMap" = Option<bool>, Query, description = "Whether to add a VTT time map"),
        ("startPositionTicks" = Option<i64>, Query, description = "The start position of the subtitle in ticks")
    ),
    responses((status = 200, description = "File returned")),
    tag = "ferrofin"
)]
async fn get_subtitle(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<ferrofin_traits::options::AuthorizationInfo>,
    RequiredRouteString(media_source_id, _): RequiredRouteString<RouteMediaSourceId>,
    Path((DotnetGuid(item_id), _, index, route_format)): Path<(DotnetGuid, String, String, String)>,
    Query(query): Query<SubtitleStreamQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    let index: i32 = crate::query::bind_route_number(&index, "routeIndex")?;
    // `Stream.{routeFormat}`: a required string after the literal, which
    // matches only with something after it (the same `stream.` literal).
    if let Some(value) = stream_route_container(&route_format)
        && let Some(rejection) = blank_route_values([("routeFormat", value)])
    {
        return Ok(rejection);
    }
    require_streamable_item(
        &state,
        &auth,
        request.extensions(),
        request.headers(),
        item_id,
        Some(&media_source_id),
    )
    .await?;
    let format = parse_subtitle_format(&route_format);
    if let Some(response) =
        serve_graphical_subtitle(&state, item_id, &media_source_id, index, &format, request).await?
    {
        return Ok(response);
    }
    encode_subtitle_response(&state, item_id, &media_source_id, index, &format, &query).await
}

/// `GET /Videos/{itemId}/{container}/Subtitles/{index}/{routeFormat}/{routeFormat}`
/// — convert a subtitle stream, with the start position carried in the path.
///
/// Port of `SubtitleController.GetSubtitleWithTicks`: the first trailing segment
/// is the start-position ticks, the second is the `Stream.{format}` literal. The
/// path start position wins when the query omits it (matching the C# default).
#[utoipa::path(
    get,
    path = "/Videos/{itemId}/{container}/Subtitles/{index}/{routeStartPositionTicks}/{routeFormat}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("container" = String, Path, description = "The media source id"),
        ("index" = i32, Path, description = "The subtitle stream index"),
        ("routeStartPositionTicks" = i64, Path, description = "The start position of the subtitle in ticks"),
        ("routeFormat" = String, Path, description = "The requested subtitle format (Stream.{format})"),
        ("endPositionTicks" = Option<i64>, Query, description = "The end position of the subtitle in ticks"),
        ("copyTimestamps" = Option<bool>, Query, description = "Whether to copy the timestamps"),
        ("addVttTimeMap" = Option<bool>, Query, description = "Whether to add a VTT time map")
    ),
    responses((status = 200, description = "File returned")),
    tag = "ferrofin"
)]
async fn get_subtitle_with_ticks(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<ferrofin_traits::options::AuthorizationInfo>,
    RequiredRouteString(media_source_id, _): RequiredRouteString<RouteMediaSourceId>,
    Path((DotnetGuid(item_id), _, index, start_position_ticks, route_format)): Path<(
        DotnetGuid,
        String,
        String,
        String,
        String,
    )>,
    Query(mut query): Query<SubtitleStreamQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    let index: i32 = crate::query::bind_route_number(&index, "routeIndex")?;
    let start_position_ticks: i64 =
        crate::query::bind_route_number(&start_position_ticks, "routeStartPositionTicks")?;
    // `Stream.{routeFormat}`: a required string after the literal, which
    // matches only with something after it (the same `stream.` literal).
    if let Some(value) = stream_route_container(&route_format)
        && let Some(rejection) = blank_route_values([("routeFormat", value)])
    {
        return Ok(rejection);
    }
    require_streamable_item(
        &state,
        &auth,
        request.extensions(),
        request.headers(),
        item_id,
        Some(&media_source_id),
    )
    .await?;
    // The route-supplied start position applies unless the query names one
    // (the C# `startPositionTicks ?? routeStartPositionTicks`).
    query
        .start_position_ticks
        .get_or_insert(start_position_ticks);
    let format = parse_subtitle_format(&route_format);
    if let Some(response) =
        serve_graphical_subtitle(&state, item_id, &media_source_id, index, &format, request).await?
    {
        return Ok(response);
    }
    encode_subtitle_response(&state, item_id, &media_source_id, index, &format, &query).await
}

/// Query parameters for `GET …/Subtitles/{index}/subtitles.m3u8`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubtitlePlaylistQuery {
    /// The subtitle segment length, in seconds.
    #[serde(default)]
    segment_length: i32,
}

/// `{mediaSourceId}`, the `[FromRoute, Required] string` of
/// `GetSubtitlePlaylist`, which the router registers as `{container}`.
struct PlaylistMediaSourceId;

impl RouteParameter for PlaylistMediaSourceId {
    const NAME: &'static str = "mediaSourceId";
    const ROUTE_NAME: &'static str = "container";
}

/// `GET /Videos/{itemId}/{container}/Subtitles/{index}/subtitles.m3u8` — the HLS
/// subtitle playlist for a stream.
///
/// Port of `SubtitleController.GetSubtitlePlaylist`: `404` for a missing item,
/// `400` when the media source has no runtime or `segmentLength` is not positive.
/// Each segment is a relative `stream.vtt?…` link (with `CopyTimestamps` +
/// `AddVttTimeMap` + the position window + the caller's `ApiKey`), matching the
/// C# builder byte-for-byte.
#[utoipa::path(
    get,
    path = "/Videos/{itemId}/{container}/Subtitles/{index}/subtitles.m3u8",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("container" = String, Path, description = "The media source id"),
        ("index" = i32, Path, description = "The subtitle stream index"),
        ("segmentLength" = i32, Query, description = "The subtitle segment length")
    ),
    responses(
        (status = 200, description = "Subtitle playlist retrieved"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn get_subtitle_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    // The subtitle stream index is part of the URL but does not affect the
    // playlist body (the segments all point at the same `stream.vtt`); the C#
    // suppresses the same unused parameter (CA1801).
    RequiredRouteString(media_source_id, _): RequiredRouteString<PlaylistMediaSourceId>,
    Path((DotnetGuid(item_id), _, index)): Path<(DotnetGuid, String, String)>,
    Query(query): Query<SubtitlePlaylistQuery>,
    parts: axum::http::request::Parts,
) -> Result<Response, ApiError> {
    let _index: i32 = crate::query::bind_route_number(&index, "index")?;
    require_streamable_item(
        &state,
        &auth,
        &parts.extensions,
        &parts.headers,
        item_id,
        Some(&media_source_id),
    )
    .await?;
    require_video(&state, item_id, &auth).await?;

    let user = resolve_user_opt(&state, &auth, None).await?;
    let user_id = user
        .as_ref()
        .and_then(|u| Uuid::parse_str(&u.id).ok())
        .unwrap_or_else(Uuid::nil);

    let sources = state
        .media_sources
        .get_playback_media_sources(item_id, user_id, false, false)
        .await?;
    let media_source = sources
        .into_iter()
        .find(|s| s.id_matches(&media_source_id))
        .ok_or_else(|| ApiError::NotFound(format!("media source {media_source_id}")))?;

    let runtime = media_source.run_time_ticks.unwrap_or(-1);
    if runtime <= 0 {
        return Err(ApiError::BadRequest(
            "HLS Subtitles are not supported for this media.".to_owned(),
        ));
    }

    let segment_length_ticks = i64::from(query.segment_length) * TICKS_PER_SECOND;
    if segment_length_ticks <= 0 {
        return Err(ApiError::BadRequest(
            "segmentLength was not given, or it was given incorrectly. (It should be bigger than 0)"
                .to_owned(),
        ));
    }

    let playlist = build_subtitle_playlist(
        runtime,
        query.segment_length,
        segment_length_ticks,
        auth.token.as_ref().map_or("", Secret::expose),
    );
    Ok((
        [(header::CONTENT_TYPE, HLS_PLAYLIST_CONTENT_TYPE)],
        playlist,
    )
        .into_response())
}

/// Builds the `#EXTM3U` subtitle playlist body.
///
/// Split out so the tick arithmetic (segment count, per-segment `#EXTINF`
/// durations, and the relative `stream.vtt?…` links) is unit-testable without a
/// request. Mirrors the C# `StringBuilder` output exactly (including the trailing
/// `#EXT-X-ENDLIST`).
fn build_subtitle_playlist(
    runtime_ticks: i64,
    segment_length_seconds: i32,
    segment_length_ticks: i64,
    access_token: &str,
) -> String {
    let mut builder = String::new();
    builder.push_str("#EXTM3U\n");
    let _ = writeln!(builder, "#EXT-X-TARGETDURATION:{segment_length_seconds}");
    builder.push_str("#EXT-X-VERSION:3\n");
    builder.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
    builder.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");

    let mut position_ticks: i64 = 0;
    while position_ticks < runtime_ticks {
        let remaining = runtime_ticks - position_ticks;
        let length_ticks = remaining.min(segment_length_ticks);
        // Ticks → seconds as a float, matching `TimeSpan.FromTicks(..).TotalSeconds`.
        #[allow(clippy::cast_precision_loss)]
        let length_seconds = length_ticks as f64 / TICKS_PER_SECOND as f64;
        let _ = writeln!(builder, "#EXTINF:{length_seconds},");

        let end_position_ticks = runtime_ticks.min(position_ticks + segment_length_ticks);
        let _ = writeln!(
            builder,
            "stream.vtt?CopyTimestamps=true&AddVttTimeMap=true&StartPositionTicks={position_ticks}&EndPositionTicks={end_position_ticks}&ApiKey={access_token}"
        );

        position_ticks += segment_length_ticks;
    }

    builder.push_str("#EXT-X-ENDLIST\n");
    builder
}

/// `GET /FallbackFont/Fonts` — list the available fallback font files.
///
/// Port of `SubtitleController.GetFallbackFontList`: when `FallbackFontPath` is
/// configured, enumerate the `.woff`/`.woff2`/`.ttf`/`.otf` files, order them
/// (size, then name in the request's culture, then newest), and yield until the running total would reach the 20 MiB
/// cap. An unset path yields an empty list (the C# logs a warning and returns
/// nothing).
#[utoipa::path(
    get,
    path = "/FallbackFont/Fonts",
    responses((status = 200, description = "Information retrieved", body = [FontFile])),
    tag = "ferrofin"
)]
async fn get_fallback_font_list(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
) -> Result<Json<Vec<FontFile>>, ApiError> {
    let options = state.config.get_encoding_options().await?;
    let Some(path) = options.fallback_font_path.filter(|p| !p.is_empty()) else {
        return Ok(Json(Vec::new()));
    };

    let mut files = state
        .blocking_file_system(move |file_system| {
            file_system.get_files(&path, FALLBACK_FONT_EXTENSIONS)
        })
        .await?;
    let comparer =
        ferrofin_util::current_culture::comparer(&ferrofin_util::current_culture::capture()).ok();
    // The C# `OrderBy(Size).ThenBy(Name).ThenByDescending(DateModified)
    // .ThenByDescending(DateCreated)`.
    files.sort_by(|a, b| {
        a.length
            .cmp(&b.length)
            .then_with(|| {
                comparer
                    .as_ref()
                    .map_or_else(|| a.name.cmp(&b.name), |c| c.compare(&a.name, &b.name))
            })
            .then_with(|| b.date_modified.cmp(&a.date_modified))
            .then_with(|| b.date_created.cmp(&a.date_created))
    });

    let mut fonts = Vec::new();
    let mut size_counter: i64 = 0;
    for file in files {
        size_counter += file.length;
        if size_counter >= FALLBACK_FONT_MAX_TOTAL_BYTES {
            break;
        }
        fonts.push(FontFile {
            name: Some(file.name),
            size: file.length,
            date_created: file.date_created,
            date_modified: file.date_modified,
        });
    }
    Ok(Json(fonts))
}

/// `{name}`, the `[FromRoute, Required] string` of `GetFallbackFont`.
struct FontName;

impl RouteParameter for FontName {
    const NAME: &'static str = "name";
}

/// `GET /FallbackFont/Fonts/{name}` — serve a single fallback font file.
///
/// Port of `SubtitleController.GetFallbackFont`: locate the named file under
/// `FallbackFontPath` (case-insensitively) and stream it as `PhysicalFile` does,
/// with a font MIME type, a `Last-Modified` the request's preconditions are
/// checked against, and no ranges. A missing path / font returns `200` with an
/// empty body (the C# returns `Ok()` rather than `204`, which would break
/// SubtitlesOctopus).
#[utoipa::path(
    get,
    path = "/FallbackFont/Fonts/{name}",
    params(("name" = String, Path, description = "The name of the fallback font file to get")),
    responses(
        (status = 200, description = "Fallback font file retrieved"),
        (status = 304, description = "Not modified since the date the client holds"),
        (status = 412, description = "Modified since the date the client required")
    ),
    tag = "ferrofin"
)]
async fn get_fallback_font(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    RequiredRouteString(name, _): RequiredRouteString<FontName>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let options = state.config.get_encoding_options().await?;
    let Some(path) = options.fallback_font_path.filter(|p| !p.is_empty()) else {
        return Ok(StatusCode::OK.into_response());
    };

    let file = state
        .blocking_file_system(move |file_system| {
            file_system
                .get_files(&path, &[])
                .into_iter()
                .find(|f| equals_ordinal_ignore_case(&f.name, &name))
        })
        .await?;
    // Null/empty font: the C# returns `Ok()` (200, empty) to avoid breaking
    // the SubtitlesOctopus renderer.
    let Some(file) = file.filter(|f| f.length > 0) else {
        return Ok(StatusCode::OK.into_response());
    };

    // chrono, not httpdate: a font dated before 1970 is a date to send, and
    // httpdate's formatter panics on one.
    let last_modified = file
        .date_modified
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    if let Some(status) = physical_file_precondition(&headers, file.date_modified) {
        return Ok((status, [(header::LAST_MODIFIED, last_modified)]).into_response());
    }
    let mime = ferrofin_model::net::mime_types::get_mime_type(&file.name);
    let opened = state
        .blocking_file_system(move |file_system| file_system.open_file(&file.full_name))
        .await??;
    let mut response = opened_file_response(opened, mime)?;
    response.headers_mut().insert(
        header::LAST_MODIFIED,
        HeaderValue::from_str(&last_modified)
            .map_err(|error| ApiError::BadRequest(error.to_string()))?,
    );
    Ok(response)
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/Videos/{itemId}/Subtitles",
            post(upload_subtitle.layer(upload_body_limit())),
        )
        .route(
            "/Videos/{itemId}/Subtitles/{index}",
            delete(delete_subtitle),
        )
        .route(
            "/Items/{itemId}/RemoteSearch/Subtitles/{language}",
            get(search_remote_subtitles).post(download_remote_subtitles),
        )
        .route(
            "/Providers/Subtitles/Subtitles/{subtitleId}",
            get(get_remote_subtitles),
        )
        .route(
            "/Videos/{itemId}/{container}/Subtitles/{index}/subtitles.m3u8",
            get(get_subtitle_playlist),
        )
        .route(
            "/Videos/{itemId}/{container}/Subtitles/{index}/{routeFormat}",
            get(get_subtitle),
        )
        .route(
            "/Videos/{itemId}/{container}/Subtitles/{index}/{routeFormat}/{routeFormat}",
            get(get_subtitle_with_ticks),
        )
        .route("/FallbackFont/Fonts", get(get_fallback_font_list))
        .route("/FallbackFont/Fonts/{name}", get(get_fallback_font))
        .route(
            "/Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo",
            post(validate_open_subtitles_login),
        )
}

/// `POST /Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo` — validate the
/// OpenSubtitles credentials the dashboard is about to save.
///
/// Ports the OpenSubtitles plugin's login-check action
/// (`OpenSubtitlesController.ValidateLoginInfo`, plugin @ `3e1ea64`), which the
/// controller's `[Authorize(Policy = Policies.SubtitleManagement)]` gates: the
/// posted `{ApiKey,Username,Password}` body is validated by attempting a real
/// login via the provider, which logs the session out again. `200
/// {"Downloads": n}` means the credentials work (the account's allowed
/// downloads); a rejected login is `401 {"Message": …}`, a missing account and
/// API key override `400`, and a disabled OpenSubtitles plugin `404`, as
/// upstream's unloaded controller does. The API key is optional when account
/// credentials are provided (Jellyfin's shared key is used).
///
/// The body binds like every MVC body (member names ignoring case), then
/// reaches the provider in its canonical PascalCase.
async fn validate_open_subtitles_login(
    RequireSubtitleManagement(_auth): RequireSubtitleManagement,
    State(state): State<AppState>,
    JsonBody(body): JsonBody<LoginInfoBody>,
) -> Result<Response, ApiError> {
    let canonical =
        serde_json::to_vec(&body).map_err(|e| ApiError::BadRequest(format!("login info: {e}")))?;
    match state
        .subtitles
        .validate_provider_login("Open Subtitles", &canonical)
        .await
    {
        Ok(login) => Ok(Json(ValidatedLogin {
            downloads: login.allowed_downloads,
        })
        .into_response()),
        Err(ferrofin_traits::error::ServiceError::Unauthorized(message)) => {
            Ok((StatusCode::UNAUTHORIZED, Json(RejectedLogin { message })).into_response())
        }
        Err(error) => Err(error.into()),
    }
}

/// `ValidateLoginInfo`'s success body, `Ok(new { Downloads })`.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct ValidatedLogin {
    /// The account's allowed downloads per day.
    downloads: i32,
}

/// `ValidateLoginInfo`'s rejection body, `Unauthorized(new { Message })`.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct RejectedLogin {
    /// Why OpenSubtitles refused the login.
    message: String,
}

/// The `ValidateLoginInfo` body: upstream's `LoginInfoInput`
/// (`Username`/`Password`, bound by the MVC binder) plus Ferrofin's optional
/// `ApiKey` override.
///
/// No `Debug`: it carries a plaintext password.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LoginInfoBody {
    /// The optional API key override.
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
    /// The account username.
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    /// The account password.
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<String>,
}

crate::query::query_parameters! {
    RemoteSearchQuery {} => [("get", "/Items/{itemId}/RemoteSearch/Subtitles/{language}")];
    SubtitleStreamQuery {} => [("get", "/Videos/{routeItemId}/{routeMediaSourceId}/Subtitles/{routeIndex}/Stream.{routeFormat}"), ("get", "/Videos/{routeItemId}/{routeMediaSourceId}/Subtitles/{routeIndex}/{routeStartPositionTicks}/Stream.{routeFormat}")];
    SubtitlePlaylistQuery {} => [("get", "/Videos/{itemId}/{mediaSourceId}/Subtitles/{index}/subtitles.m3u8")];
}

#[cfg(test)]
mod tests {
    use crate::handlers::image_upload::decode_base64;

    #[test]
    fn base64_round_trips_known_values() {
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64("").unwrap(), b"");
        // Whitespace is ignored.
        assert_eq!(decode_base64("aGVs\nbG8=").unwrap(), b"hello");
    }

    #[test]
    fn base64_rejects_invalid_chars() {
        assert!(decode_base64("!!!!").is_none());
        // `=` is padding only at the end; FromBase64Transform refuses it inside.
        assert!(decode_base64("aG=k").is_none());
    }
}
