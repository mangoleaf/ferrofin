//! Videos streaming routes, direct play and progressive transcoding.
//! Ordinary stream requests honour Static (default false), requested codecs,
//! output container and HEAD. Universal-audio negotiation remains separate.

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::DtoOptions;
use uuid::Uuid;

use crate::auth::{RequireAdmin, RequireAuth, RequireDownload};
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{DotnetGuid, Path, Query};
use crate::handlers::items::{require_visible_item, resolve_user_opt};
use crate::handlers::query_parse::parse_csv_uuids;
use crate::handlers::streaming::{
    physical_file_path, require_streamable_item, serve_physical_file, static_or_transcode,
    stream_route_container,
};
use crate::state::AppState;

/// `GET`/`HEAD /Videos/{itemId}/stream` — stream the requested video source.
///
/// Port of `VideosController.GetVideoStream`: `Static=true` serves the version
/// or open live stream the request names ([`static_or_transcode`]); a disc
/// folder, and anything else, is transcoded. Range requests yield `206 Partial
/// Content`; `HEAD` returns headers only.
async fn get_video_stream(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<ferrofin_traits::options::AuthorizationInfo>,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<crate::handlers::hls::HlsQueryPub>,
    request: Request,
) -> Result<Response, ApiError> {
    let raw = request.uri().query().map(ToOwned::to_owned);
    let mut req = crate::handlers::hls::request_from_query(item_id, query, raw, &auth);
    if let Some(rejection) =
        crate::handlers::hls::stream_pattern_failures(&req, req.output_container.as_deref())
    {
        return Ok(rejection);
    }
    // The action branches on its own `static`; the one `params` sets shapes only the transcode.
    let is_static = req.is_static;
    crate::handlers::hls::apply_params(&mut req, false)?;
    require_streamable_item(
        &state,
        &auth,
        request.extensions(),
        request.headers(),
        item_id,
        req.media_source_id.as_deref(),
    )
    .await?;
    static_or_transcode(&state, item_id, false, is_static, req, request).await
}

/// The extension route has the same Static=false default as the bare route.
async fn get_video_stream_by_container(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<ferrofin_traits::options::AuthorizationInfo>,
    Path((DotnetGuid(item_id), container)): Path<(DotnetGuid, String)>,
    Query(query): Query<crate::handlers::hls::HlsQueryPub>,
    request: Request,
) -> Result<Response, ApiError> {
    let raw = request.uri().query().map(ToOwned::to_owned);
    let mut req = crate::handlers::hls::request_from_query(item_id, query, raw, &auth);
    let container =
        stream_route_container(&container).ok_or(ApiError::NoRoute("stream.{container}"))?;
    if let Some(rejection) = crate::handlers::hls::route_container_failures(&req, Some(container)) {
        return Ok(rejection);
    }
    // The action branches on its own `static`; the one `params` sets shapes only the transcode.
    let is_static = req.is_static;
    crate::handlers::hls::apply_params(&mut req, false)?;
    req.output_container = Some(container.to_owned());
    require_streamable_item(
        &state,
        &auth,
        request.extensions(),
        request.headers(),
        item_id,
        req.media_source_id.as_deref(),
    )
    .await?;
    static_or_transcode(&state, item_id, false, is_static, req, request).await
}

/// Query parameters for `GET /Videos/{itemId}/AdditionalParts`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdditionalPartsQuery {
    /// Optional. Filter by user id, and attach user data.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
}

/// `GET /Videos/{itemId}/AdditionalParts` — the item's additional parts.
///
/// Port of `VideosController.GetAdditionalPart` (`VideosController.cs:
/// 97-130`): for a video, its `GetAdditionalParts(user)` — the other files of
/// a stacked movie, those the user may see, ordered by `SortName` — each
/// projected with the video as its owner; for any other item, none. An empty
/// item id means the (user) root folder, which is no video. A missing item is
/// `404`.
// Body schema omitted: `BaseItemDto` is self-referential and its derived
// `utoipa::ToSchema` recurses without bound (a `ferrofin-model` DTO defect),
// overflowing the OpenAPI generator when inlined — see `items::get_items`.
#[utoipa::path(
    get,
    path = "/Videos/{itemId}/AdditionalParts",
    params(("itemId" = String, Path, description = "The item id")),
    responses((status = 200, description = "Additional parts returned (QueryResult<BaseItemDto>)")),
    tag = "ferrofin"
)]
async fn get_additional_parts(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<AdditionalPartsQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    let user = resolve_user_opt(&state, &auth, query.user_id).await?;
    let empty = || Json(QueryResult::from_items(Vec::new()));
    if item_id.is_nil() {
        // The (user) root folder: it must exist, but it is no video.
        state
            .library
            .get_user_root_folder()
            .await?
            .ok_or_else(|| ServiceError::not_found("user root folder"))?;
        return Ok(empty());
    }
    // `GetItemById<BaseItem>(itemId, user)`: an item the user cannot see is
    // `null`, a `404`.
    let video = require_visible_item(&state, item_id, user.as_deref()).await?;
    let parts = state
        .library
        .get_additional_parts(&video, user.as_deref())
        .await?;
    if parts.is_empty() {
        return Ok(empty());
    }
    // `_dtoService.GetBaseItemDto(i, dtoOptions, user, video)` per part: no
    // visibility pass beyond the parts' own.
    let dtos = state
        .dto
        .get_base_item_dtos(
            &parts,
            &DtoOptions::default(),
            user.as_deref(),
            Some(item_id),
            true,
        )
        .await?;
    // `new QueryResult<BaseItemDto>(items)`: the count is the items'.
    Ok(Json(QueryResult::from_items(dtos)))
}

/// Query parameters for `POST /Videos/MergeVersions`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeVersionsQuery {
    /// Comma-delimited item ids to merge into one version group.
    ids: String,
}

/// `POST /Videos/MergeVersions` — merge videos into a single version group.
///
/// Port of `VideosController.MergeVersions`. A nil id is `GetItemById`'s
/// `400` before anything changes; the ids that name a video the caller can
/// see are kept, a repeated one each time it is named, and fewer than two is
/// a `400`. Delegates the primary selection, the `PrimaryVersionId` links
/// and the saves to
/// [`LibraryManager::merge_versions`](ferrofin_traits::library::LibraryManager::merge_versions),
/// on a task of its own ([`crate::handlers::run_detached`]).
/// Returns `204 No Content` on success. Administrators and API keys only
/// (`Policies.RequiresElevation`, enforced by [`RequireAdmin`]).
#[utoipa::path(
    post,
    path = "/Videos/MergeVersions",
    params(("ids" = String, Query, description = "Item id list, comma delimited")),
    responses(
        (status = 204, description = "Videos merged"),
        (status = 400, description = "Supply at least 2 video ids")
    ),
    tag = "ferrofin"
)]
async fn merge_versions(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Query(query): Query<MergeVersionsQuery>,
) -> Result<StatusCode, ApiError> {
    let requested = parse_csv_uuids(Some(&query.ids))?;
    // `ids.Select(i => GetItemById<BaseItem>(i, userId))` reaches
    // `GetItemById(Guid.Empty)`, which throws for a nil id wherever it
    // stands: a `400`, and nothing is merged.
    for &id in &requested {
        super::user_library::reject_nil_item_id(id)?;
    }
    // `.OfType<Video>()` keeps every entry, so a repeated id counts each time.
    let mut ids = Vec::new();
    for id in requested {
        if state
            .library
            .get_item_by_id_for_user(id, auth.user.as_deref())
            .await?
            .is_some_and(|item| is_video(&item))
        {
            ids.push(id);
        }
    }
    if ids.len() < 2 {
        return Err(ApiError::BadRequest(
            "Please supply at least two videos to merge.".to_owned(),
        ));
    }
    // Upstream saves with `CancellationToken.None`: a client that hangs up
    // does not leave the group half merged.
    let library = std::sync::Arc::clone(&state.library);
    crate::handlers::run_detached(async move { library.merge_versions(&ids).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /Videos/{itemId}/AlternateSources` — split a version group apart.
///
/// Port of `VideosController.DeleteAlternateSources`: clears the group's
/// `PrimaryVersionId` links and saves each version, then the primary, via
/// [`LibraryManager::remove_alternate_sources`](ferrofin_traits::library::LibraryManager::remove_alternate_sources),
/// on a task of its own ([`crate::handlers::run_detached`]).
/// Returns `204 No Content`, or `404` when the item, or the primary a
/// version stands for, is missing or no video.
/// Administrators and API keys only (`Policies.RequiresElevation`, enforced by
/// [`RequireAdmin`]); upstream asks no `CanDelete(user)` here, and no item or
/// file is deleted — only the version links are cleared.
#[utoipa::path(
    delete,
    path = "/Videos/{itemId}/AlternateSources",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 400, description = "A nil item id"),
        (status = 204, description = "Alternate sources deleted"),
        (status = 404, description = "Video not found")
    ),
    tag = "ferrofin"
)]
async fn delete_alternate_sources(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
) -> Result<StatusCode, ApiError> {
    super::user_library::reject_nil_item_id(item_id)?;
    let item = require_visible_item(&state, item_id, auth.user.as_deref()).await?;
    if !is_video(&item) {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    // Upstream saves with `CancellationToken.None`: a client that hangs up
    // does not leave the group half split.
    let library = std::sync::Arc::clone(&state.library);
    crate::handlers::run_detached(async move { library.remove_alternate_sources(item_id).await })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /Items/{itemId}/Download` — download the item's media file.
///
/// Port of `LibraryController.GetDownload`: resolves the item and streams its
/// on-disk file (a link's final target) as an attachment after enforcing the
/// download permission (an item with no path is a `400`). The file is served
/// through the shared streaming helper (Range / `HEAD` / `404`), typed by
/// `MimeTypes.GetMimeType`, with a `Content-Disposition: attachment` header
/// carrying the item's file name on a 200, 206 or 416 (matching the C#
/// `FileResult` download semantics).
#[utoipa::path(
    get,
    path = "/Items/{itemId}/Download",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 200, description = "Media downloaded"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn get_download(
    State(state): State<AppState>,
    RequireDownload(auth, policy): RequireDownload,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    request: Request,
) -> Result<Response, ApiError> {
    let item = state
        .library
        .get_item_by_id_for_user(item_id, auth.user.as_deref())
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    // The controller's CanDownload(user) check follows the policy check.
    // Administrators pass the policy, but an explicitly disabled download
    // permission still fails this per-item check. API keys have no user policy.
    if policy.is_some_and(|p| !p.enable_content_downloading)
        || !state.dto.can_download(&item).await?
    {
        return Err(
            ServiceError::invalid_input("user cannot download this item".to_owned()).into(),
        );
    }
    // Download the requested item's own file. Playback-source resolution can
    // promote an alternate version to its primary and would serve the wrong file.
    // An empty path is MimeTypes.GetMimeType's ArgumentException, a 400.
    let path = item
        .path
        .filter(|p| !p.is_empty())
        .ok_or_else(|| ServiceError::invalid_input("item has no download path"))?;
    let filename = std::path::Path::new(&path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download");
    let mut response =
        serve_physical_file(&physical_file_path(path.clone()).await?, request).await?;
    // SetHeadersAndLog names the file only past its 304/412 short cut, and a
    // missing file is PhysicalFile's FileNotFoundException before it.
    if matches!(
        response.status(),
        StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE
    ) && let Ok(value) = header::HeaderValue::from_str(&attachment_disposition(filename))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// The `Content-Disposition` value Jellyfin's `GetDownload` produces:
/// `attachment; filename=<name>; filename*=UTF-8''<rfc5987>`.
///
/// `LibraryController.GetDownload` first strips every `"` from the file name,
/// then ASP.NET's `ContentDispositionHeaderValue.SetHttpFileName` builds both
/// forms: `filename=` carries the name with each control character, and each
/// UTF-16 code unit of a non-ASCII one, replaced by `_` (an astral-plane
/// character such as an emoji becomes `__`), quoted (with `\` escaped) only
/// when the result is not a plain HTTP token; `filename*` carries the exact
/// UTF-8 name percent-encoded per RFC 5987 (only `attr-char` survives
/// unencoded). Every disposition the download sends carries both, so a client
/// with a non-ASCII title still gets the real file name.
fn attachment_disposition(filename: &str) -> String {
    let filename = filename.replace('"', "");
    // ASP.NET `HttpRuleParser` token characters.
    let is_token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    let sanitized: String = filename
        .chars()
        .flat_map(|c| {
            let kept = c.is_ascii() && !c.is_ascii_control();
            std::iter::repeat_n(if kept { c } else { '_' }, c.len_utf16())
        })
        .collect();
    let plain = if sanitized.chars().all(is_token) {
        sanitized
    } else {
        format!("\"{}\"", sanitized.replace('\\', "\\\\"))
    };
    let mut star = String::with_capacity(filename.len() * 3);
    for b in filename.bytes() {
        // RFC 5987 attr-char: ALPHA / DIGIT / "!" / "#" / "$" / "&" / "+" / "-" / "." /
        // "^" / "_" / "`" / "|" / "~".
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            star.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(star, "%{b:02X}");
        }
    }
    format!("attachment; filename={plain}; filename*=UTF-8''{star}")
}

/// Whether the stored type is Video or one of its concrete subclasses.
pub(crate) fn is_video(item: &ferrofin_db::entities::base_items::BaseItemEntity) -> bool {
    matches!(
        item.type_.rsplit('.').next().unwrap_or(&item.type_),
        "Video" | "Movie" | "Episode" | "MusicVideo" | "Trailer"
    )
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/Videos/{itemId}/stream",
            get(get_video_stream).head(get_video_stream),
        )
        .route(
            "/Videos/{itemId}/{container}",
            get(get_video_stream_by_container).head(get_video_stream_by_container),
        )
        .route(
            "/Videos/{itemId}/AdditionalParts",
            get(get_additional_parts),
        )
        .route("/Videos/MergeVersions", post(merge_versions))
        .route(
            "/Videos/{itemId}/AlternateSources",
            delete(delete_alternate_sources),
        )
        .route("/Items/{itemId}/Download", get(get_download))
}

crate::query::query_parameters! {
    AdditionalPartsQuery {} => [("get", "/Videos/{itemId}/AdditionalParts")];
    MergeVersionsQuery {
        "ids" => ',',
    } => [("post", "/Videos/MergeVersions")];
}

#[cfg(test)]
mod tests {
    use super::attachment_disposition;

    #[test]
    fn disposition_matches_aspnet_set_http_file_name() {
        // Spaces and parens: quoted verbatim, percent-encoded in the RFC 5987 form.
        assert_eq!(
            attachment_disposition("Movie 0001 (2020).mkv"),
            "attachment; filename=\"Movie 0001 (2020).mkv\"; \
             filename*=UTF-8''Movie%200001%20%282020%29.mkv"
        );
        // A plain HTTP token (the dot-separated release shape) is NOT quoted.
        assert_eq!(
            attachment_disposition("Movie.2020.1080p.mkv"),
            "attachment; filename=Movie.2020.1080p.mkv; filename*=UTF-8''Movie.2020.1080p.mkv"
        );
        // Non-ASCII: `_` in the sanitized form (still a token), exact UTF-8 in the star form.
        assert_eq!(
            attachment_disposition("Amélie.mkv"),
            "attachment; filename=Am_lie.mkv; filename*=UTF-8''Am%C3%A9lie.mkv"
        );
        // An astral-plane character is two UTF-16 code units, so two `_`.
        assert_eq!(
            attachment_disposition("\u{1F3AC}.mkv"),
            "attachment; filename=__.mkv; filename*=UTF-8''%F0%9F%8E%AC.mkv"
        );
        // Quotes are stripped up front (GetDownload); a backslash forces quoting and is escaped.
        assert_eq!(
            attachment_disposition("a\"b\\c.mkv"),
            "attachment; filename=\"ab\\\\c.mkv\"; filename*=UTF-8''ab%5Cc.mkv"
        );
    }
}
