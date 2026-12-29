// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `SmartListController` — the SmartLists plugin's admin routes.
//!
//! The HTTP seam of the **SmartLists extension**
//! (`ferrofin-extensions::smart_lists`, upstream `jellyfin-smartlists-plugin`
//! `v12.3.1.0`). The lists, their validation and the writes live with the
//! extension; this handler is the thin seam over the [`SmartListsApi`] trait:
//! - `GET /Plugins/SmartLists?type=` — every list, or those of one kind;
//! - `GET /Plugins/SmartLists/{id}` — one list;
//! - `POST /Plugins/SmartLists?skipRefresh=` — create a list;
//! - `PUT /Plugins/SmartLists/{id}?skipRefresh=` — replace a list;
//! - `DELETE /Plugins/SmartLists/{id}?deleteJellyfinList=` — delete a list;
//! - `GET /Plugins/SmartLists/fields`, `/users`, `/currentuser`, `/libraries`
//!   — what the list editor offers;
//! - `POST /Plugins/SmartLists/{id}/enable` and `/disable`.
//!
//! Not Jellyfin contract operations, so they are listed in
//! [`PLUGIN_ROUTES`](super::PLUGIN_ROUTES) rather than in `REAL_ROUTES` or
//! `EXTENSION_ROUTES`, and carry no `VERIFIED` row: their comparison with the
//! plugin is recorded in `docs/PLUGINS_UPSTREAM.md`. The path layer matches
//! them ignoring case, as ASP.NET does.
//!
//! Administrators only, as upstream's `[Authorize(Policy =
//! "RequiresElevation")]` controller. While the plugin is disabled (or the
//! extension is not wired) every route answers `404` whatever the request
//! holds: the observable behaviour of a Jellyfin server whose disabled
//! plugin's controller is not registered.
//!
//! The controller's error bodies come in three shapes (`new { message }`,
//! `new { error }`, a bare string); its `SmartListsProblemDetailsAttribute`
//! rewrites each into a `ProblemDetails` carrying the text in `detail`
//! ([`apply_problem_details_filter`]), which [`render`] writes as ASP.NET
//! does, `application/json` per the controller's `[Produces]`.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::smart_lists_api::{
    SmartListsApi, SmartListsBody, SmartListsProblem, SmartListsReply,
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::auth::{RequireAdmin, RequireAuth};
use crate::error::ApiError;
use crate::extract::{
    JsonBody, ProblemDetails, Query, QueryRejection, RequiredRouteString, RouteParameter,
};
use crate::state::AppState;

/// Resolves the wired SmartLists service, or the `404` an absent plugin
/// controller produces.
fn service(state: &AppState) -> Result<Arc<dyn SmartListsApi>, ApiError> {
    state
        .smart_lists
        .clone()
        .ok_or_else(|| ServiceError::not_found("the SmartLists plugin is not available").into())
}

/// The wired service, once it says the plugin is enabled.
async fn enabled_service(state: &AppState) -> Result<Arc<dyn SmartListsApi>, ApiError> {
    let lists = service(state)?;
    lists.ensure_enabled().await?;
    Ok(lists)
}

/// `{id}`, the `[FromRoute, Required] string` of the per-list actions.
struct ListId;

impl RouteParameter for ListId {
    const NAME: &'static str = "id";
}

/// Query for `GET /Plugins/SmartLists`: `string? type = null`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListsQuery {
    #[serde(default)]
    r#type: Option<String>,
}

/// Query for `POST /Plugins/SmartLists` and `PUT /Plugins/SmartLists/{id}`:
/// `bool skipRefresh = false`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveQuery {
    #[serde(default)]
    skip_refresh: Option<bool>,
}

/// Query for `DELETE /Plugins/SmartLists/{id}`: `bool deleteJellyfinList =
/// true`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteQuery {
    #[serde(default)]
    delete_jellyfin_list: Option<bool>,
}

crate::query::query_parameters! {
    ListsQuery {} => [];
    SaveQuery {} => [];
    DeleteQuery {} => [];
}

/// The signed-in user's id; none for an API key (upstream's
/// `User.GetUserId()` is then `Guid.Empty`).
fn caller(admin: &RequireAdmin) -> Option<Uuid> {
    admin
        .0
        .user
        .as_ref()
        .and_then(|user| Uuid::parse_str(&user.id).ok())
}

/// `GET /Plugins/SmartLists` — every smart list, or those of one kind.
///
/// Port of `SmartListController.GetSmartLists`: the playlists when `type` is
/// absent or `Playlist`, the collections when it is absent or `Collection`
/// (either in any case), each with its Jellyfin list's name and sort name.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists",
    params(("type" = Option<String>, Query, description = "Playlist or Collection; both when absent")),
    responses(
        (status = 200, description = "The smart lists", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 500, description = "The lists could not be read")
    ),
    tag = "ferrofin"
)]
async fn get_lists(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    query: Result<Query<ListsQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    Ok(render(lists.get_lists(query.r#type).await?))
}

/// `GET /Plugins/SmartLists/{id}` — one smart list.
///
/// Port of `SmartListController.GetSmartList`: a `400` for an id that is not
/// a GUID, a `404` for no such list.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/{id}",
    params(("id" = String, Path, description = "The list's id")),
    responses(
        (status = 200, description = "The smart list", body = Object),
        (status = 400, description = "The id is not a GUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn get_list(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    id: Result<RequiredRouteString<ListId>, Response>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    Ok(render(lists.get_list(&id).await?))
}

/// `POST /Plugins/SmartLists` — creates a smart list.
///
/// Port of `SmartListController.CreateSmartList`: the body is validated
/// (`InputValidator.ValidateSmartList`, a `400` `Validation Error` problem),
/// saved, and enqueued for its first refresh unless it is disabled or
/// `skipRefresh` asks the caller to start it. Answers `201` with the list
/// and its `Location`. An absent body is a `400` problem, a body that does
/// not bind as a list a `400` model-state problem. A collection without an
/// owner is owned by the caller (`CreateCollectionInternal`).
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists",
    params(("skipRefresh" = Option<bool>, Query, description = "Leave the first refresh to the caller")),
    request_body = Object,
    responses(
        (status = 201, description = "The created list", body = Object),
        (status = 400, description = "The list is missing or invalid"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be saved")
    ),
    tag = "ferrofin"
)]
async fn create_list(
    State(state): State<AppState>,
    admin: RequireAdmin,
    query: Result<Query<SaveQuery>, QueryRejection>,
    body: Result<Option<JsonBody<Value>>, ProblemDetails>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    let body = match body {
        Ok(body) => body.map(|JsonBody(body)| body),
        Err(problem) => return Ok(problem.into_response()),
    };
    let skip_refresh = query.skip_refresh.unwrap_or(false);
    Ok(render(
        lists
            .create_list(body, skip_refresh, caller(&admin))
            .await?,
    ))
}

/// `PUT /Plugins/SmartLists/{id}` — replaces a smart list.
///
/// Port of `SmartListController.UpdateSmartList` with
/// `UpdatePlaylistInternal`: the body is validated, its users normalised,
/// the Jellyfin playlists of users it drops deleted (and every one when it
/// disables the list), what an edit never changes kept from the stored list,
/// and the list saved and enqueued for a refresh unless it is disabled or
/// `skipRefresh` is set. A `400` for an id that is not a GUID, a `404` for no
/// such list. A body of the other kind converts the list
/// (`UpdateCollectionInternal` and the conversions are the collection
/// side).
#[utoipa::path(
    put,
    path = "/Plugins/SmartLists/{id}",
    params(
        ("id" = String, Path, description = "The list's id"),
        ("skipRefresh" = Option<bool>, Query, description = "Leave the refresh to the caller")
    ),
    request_body = Object,
    responses(
        (status = 200, description = "The updated list", body = Object),
        (status = 400, description = "The id is not a GUID, or the list is missing or invalid"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be saved")
    ),
    tag = "ferrofin"
)]
async fn update_list(
    State(state): State<AppState>,
    admin: RequireAdmin,
    id: Result<RequiredRouteString<ListId>, Response>,
    query: Result<Query<SaveQuery>, QueryRejection>,
    body: Result<JsonBody<Value>, ProblemDetails>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    let JsonBody(body) = match body {
        Ok(body) => body,
        Err(problem) => return Ok(problem.into_response()),
    };
    let skip_refresh = query.skip_refresh.unwrap_or(false);
    Ok(render(
        lists
            .update_list(&id, body, skip_refresh, caller(&admin))
            .await?,
    ))
}

/// `DELETE /Plugins/SmartLists/{id}` — deletes a smart list.
///
/// Port of `SmartListController.DeleteSmartList`: each user's Jellyfin
/// playlist is deleted (`deleteJellyfinList`, the default) or kept as an
/// ordinary playlist without the smart prefix and suffix, then the list is
/// removed. `204` when done.
#[utoipa::path(
    delete,
    path = "/Plugins/SmartLists/{id}",
    params(
        ("id" = String, Path, description = "The list's id"),
        ("deleteJellyfinList" = Option<bool>, Query, description = "Delete the Jellyfin playlists too (default true)")
    ),
    responses(
        (status = 204, description = "The list was deleted"),
        (status = 400, description = "The id is not a GUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be deleted")
    ),
    tag = "ferrofin"
)]
async fn delete_list(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    id: Result<RequiredRouteString<ListId>, Response>,
    query: Result<Query<DeleteQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    let delete_jellyfin_list = query.delete_jellyfin_list.unwrap_or(true);
    Ok(render(lists.delete_list(&id, delete_jellyfin_list).await?))
}

/// `GET /Plugins/SmartLists/fields` — the rule fields, operators and options
/// the list editor offers.
///
/// Port of `SmartListController.GetAvailableFields`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/fields",
    responses(
        (status = 200, description = "The field document", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn fields(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.fields().await?))
}

/// `GET /Plugins/SmartLists/users` — every user, by name, as `{ Id, Name }`.
///
/// Port of `SmartListController.GetUsers`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/users",
    responses(
        (status = 200, description = "The users", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 500, description = "The users could not be read")
    ),
    tag = "ferrofin"
)]
async fn users(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.users().await?))
}

/// `GET /Plugins/SmartLists/currentuser` — the signed-in user as `{ Id, Name
/// }`.
///
/// Port of `SmartListController.GetCurrentUser`: a `400` for a caller that is
/// no user (an API key), a `404` for a user that no longer exists.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/currentuser",
    responses(
        (status = 200, description = "The signed-in user", body = Object),
        (status = 400, description = "The caller is not a user"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "No such user, or the SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn current_user(
    State(state): State<AppState>,
    admin: RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.current_user(caller(&admin)).await?))
}

/// `GET /Plugins/SmartLists/libraries` — every library as `{ Id, Name,
/// CollectionType }`, by name.
///
/// Port of `SmartListController.GetLibraries`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/libraries",
    responses(
        (status = 200, description = "The libraries", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 500, description = "The libraries could not be read")
    ),
    tag = "ferrofin"
)]
async fn libraries(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.libraries().await?))
}

/// `POST /Plugins/SmartLists/{id}/enable` — enables a list and enqueues its
/// refresh.
///
/// Port of `SmartListController.EnableSmartList`: `200` with `{ message }`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/{id}/enable",
    params(("id" = String, Path, description = "The list's id")),
    responses(
        (status = 200, description = "The list was enabled", body = Object),
        (status = 400, description = "The id is not a GUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be saved")
    ),
    tag = "ferrofin"
)]
async fn enable_list(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    id: Result<RequiredRouteString<ListId>, Response>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    Ok(render(lists.enable_list(&id).await?))
}

/// `POST /Plugins/SmartLists/{id}/disable` — disables a list, deleting its
/// Jellyfin playlists.
///
/// Port of `SmartListController.DisableSmartList`: `200` with `{ message }`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/{id}/disable",
    params(("id" = String, Path, description = "The list's id")),
    responses(
        (status = 200, description = "The list was disabled", body = Object),
        (status = 400, description = "The id is not a GUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The Jellyfin playlists could not be deleted or the list saved")
    ),
    tag = "ferrofin"
)]
async fn disable_list(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    id: Result<RequiredRouteString<ListId>, Response>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    Ok(render(lists.disable_list(&id).await?))
}

/// `POST /Plugins/SmartLists/{id}/refresh` — queues one list's refresh.
///
/// Port of `SmartListController.TriggerSingleListRefresh`: `200` with
/// `{ message }`; a refused refresh is recorded in the refresh status.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/{id}/refresh",
    params(("id" = String, Path, description = "The list's id")),
    responses(
        (status = 200, description = "The refresh was queued", body = Object),
        (status = 400, description = "The id is not a GUID, or the list is disabled"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be saved")
    ),
    tag = "ferrofin"
)]
async fn refresh_list(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    id: Result<RequiredRouteString<ListId>, Response>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    Ok(render(lists.refresh_list(&id).await?))
}

/// `POST /Plugins/SmartLists/refresh` — queues every playlist's refresh.
///
/// Port of `SmartListController.TriggerRefresh`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/refresh",
    responses(
        (status = 200, description = "The refreshes were queued", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 409, description = "A refresh is already in progress", body = Object),
        (status = 500, description = "The refreshes could not be queued")
    ),
    tag = "ferrofin"
)]
async fn refresh_all(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.refresh_all().await?))
}

/// `POST /Plugins/SmartLists/refresh-direct` — queues every list's refresh.
///
/// Port of `SmartListController.RefreshAllPlaylistsDirect`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/refresh-direct",
    responses(
        (status = 200, description = "The refreshes were queued", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 409, description = "A refresh is already in progress", body = Object),
        (status = 500, description = "The refreshes could not be queued")
    ),
    tag = "ferrofin"
)]
async fn refresh_direct(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.refresh_direct().await?))
}

/// `GET /Plugins/SmartLists/Status` — the running refreshes, the last refresh of each list, and their statistics.
///
/// Port of `SmartListController.GetRefreshStatus`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/Status",
    responses(
        (status = 200, description = "The refresh status", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn refresh_status(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.refresh_status().await?))
}

/// `GET /Plugins/SmartLists/Status/History` — the last refresh of each list.
///
/// Port of `SmartListController.GetRefreshHistory`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/Status/History",
    responses(
        (status = 200, description = "The refresh history", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn refresh_history(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.refresh_history().await?))
}

/// `GET /Plugins/SmartLists/Status/Ongoing` — the running refreshes.
///
/// Port of `SmartListController.GetOngoingOperations`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/Status/Ongoing",
    responses(
        (status = 200, description = "The running refreshes", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn ongoing_operations(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.ongoing_operations().await?))
}

/// `GET /Plugins/SmartLists/Timer/Status` — whether the schedule timer runs, and its next check.
///
/// Port of `SmartListController.GetScheduleTimerStatus`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/Timer/Status",
    responses(
        (status = 200, description = "The schedule timer's state", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn timer_status(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.timer_status().await?))
}

/// `POST /Plugins/SmartLists/Timer/Restart` — restarts the schedule timer.
///
/// Port of `SmartListController.RestartScheduleTimer`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/Timer/Restart",
    responses(
        (status = 200, description = "The schedule timer was restarted", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 500, description = "The timer could not be restarted")
    ),
    tag = "ferrofin"
)]
async fn restart_timer(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.restart_timer().await?))
}

// ---- `SmartListsProblemDetailsAttribute` ----------------------------------------------------

/// What `SmartListsProblemDetailsAttribute.OnResultExecuting` makes of an
/// action's reply: below `400`, a body that is already a `ProblemDetails`
/// (a validation one included) and an empty body (not an `ObjectResult`)
/// are left alone; an error body the filter recognises ([`extract_detail`])
/// becomes the `ProblemDetails` `ProblemDetailsFactory` builds for its
/// status, with the text as `detail`; anything else passes through. The
/// status never changes.
fn apply_problem_details_filter(reply: SmartListsReply) -> SmartListsReply {
    if reply.status < 400 {
        return reply;
    }
    let detail = match &reply.body {
        SmartListsBody::Text(text) => Some(text.clone()),
        SmartListsBody::Json(value) => extract_detail(value),
        SmartListsBody::Empty
        | SmartListsBody::Problem(_)
        | SmartListsBody::Validation(_)
        | SmartListsBody::Content { .. } => None,
    };
    match detail {
        Some(detail) => SmartListsReply {
            body: SmartListsBody::Problem(SmartListsProblem::factory(Some(detail))),
            ..reply
        },
        None => reply,
    }
}

/// `ExtractDetail`: a bare string, else the `message` member when it is a
/// string, else the `error` member when it is a string; none for anything
/// else (`null` included).
fn extract_detail(value: &Value) -> Option<String> {
    let member = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Object(_) => member("message").or_else(|| member("error")),
        _ => None,
    }
}

/// ASP.NET's `ClientErrorMapping` (`ApiBehaviorOptions`): the `title` and
/// `type` a problem of `status` gets when it names none.
fn client_error_mapping(status: u16) -> Option<(&'static str, &'static str)> {
    Some(match status {
        400 => (
            "Bad Request",
            "https://tools.ietf.org/html/rfc9110#section-15.5.1",
        ),
        401 => (
            "Unauthorized",
            "https://tools.ietf.org/html/rfc9110#section-15.5.2",
        ),
        403 => (
            "Forbidden",
            "https://tools.ietf.org/html/rfc9110#section-15.5.4",
        ),
        404 => (
            "Not Found",
            "https://tools.ietf.org/html/rfc9110#section-15.5.5",
        ),
        405 => (
            "Method Not Allowed",
            "https://tools.ietf.org/html/rfc9110#section-15.5.6",
        ),
        406 => (
            "Not Acceptable",
            "https://tools.ietf.org/html/rfc9110#section-15.5.7",
        ),
        408 => (
            "Request Timeout",
            "https://tools.ietf.org/html/rfc9110#section-15.5.9",
        ),
        409 => (
            "Conflict",
            "https://tools.ietf.org/html/rfc9110#section-15.5.10",
        ),
        412 => (
            "Precondition Failed",
            "https://tools.ietf.org/html/rfc9110#section-15.5.13",
        ),
        415 => (
            "Unsupported Media Type",
            "https://tools.ietf.org/html/rfc9110#section-15.5.16",
        ),
        422 => (
            "Unprocessable Entity",
            "https://tools.ietf.org/html/rfc9110#section-15.5.21",
        ),
        426 => (
            "Upgrade Required",
            "https://tools.ietf.org/html/rfc9110#section-15.5.22",
        ),
        500 => (
            "An error occurred while processing your request.",
            "https://tools.ietf.org/html/rfc9110#section-15.6.1",
        ),
        502 => (
            "Bad Gateway",
            "https://tools.ietf.org/html/rfc9110#section-15.6.3",
        ),
        503 => (
            "Service Unavailable",
            "https://tools.ietf.org/html/rfc9110#section-15.6.4",
        ),
        504 => (
            "Gateway Timeout",
            "https://tools.ietf.org/html/rfc9110#section-15.6.5",
        ),
        _ => return None,
    })
}

/// A `ProblemDetails` as ASP.NET writes it: `type` and `title` defaulted
/// from the status ([`client_error_mapping`]; an action's own title kept),
/// `status`, `detail`, then the factory's `traceId` (`trace_id`, `None` for
/// an action's own problem). Members without a value are left out, every
/// string escaped as `System.Text.Json` escapes it.
fn problem_json(status: u16, problem: &SmartListsProblem, trace_id: Option<&str>) -> String {
    use ferrofin_util::dotnet_json::string;
    let defaults = client_error_mapping(status);
    let title = problem
        .title
        .as_deref()
        .or_else(|| defaults.map(|(title, _)| title));
    let mut members = Vec::with_capacity(5);
    if let Some((_, type_)) = defaults {
        members.push(format!(r#""type":{}"#, string(type_)));
    }
    if let Some(title) = title {
        members.push(format!(r#""title":{}"#, string(title)));
    }
    members.push(format!(r#""status":{status}"#));
    if let Some(detail) = problem.detail.as_deref() {
        members.push(format!(r#""detail":{}"#, string(detail)));
    }
    if let Some(trace_id) = trace_id {
        members.push(format!(r#""traceId":{}"#, string(trace_id)));
    }
    format!("{{{}}}", members.join(","))
}

/// Writes a reply after the problem-details filter: JSON for a body, the
/// problem documents as ASP.NET writes them, and the `Location` of a created
/// list.
fn render(reply: SmartListsReply) -> Response {
    let reply = apply_problem_details_filter(reply);
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = match reply.body {
        SmartListsBody::Empty => status.into_response(),
        SmartListsBody::Json(value) => (status, Json(value)).into_response(),
        // Below 400 the filter keeps a string, which `[Produces("application/json")]`
        // writes as a JSON string.
        SmartListsBody::Text(text) => (status, Json(Value::String(text))).into_response(),
        SmartListsBody::Problem(problem) => {
            let trace_id = problem.from_factory.then(crate::extract::trace_id);
            (
                status,
                [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                problem_json(reply.status, &problem, trace_id.as_deref()),
            )
                .into_response()
        }
        SmartListsBody::Validation(errors) => ProblemDetails::members_validation(errors)
            .map_or_else(|| status.into_response(), IntoResponse::into_response),
        SmartListsBody::Content { content_type, text } => {
            let mut response = (status, text).into_response();
            if let Ok(value) = HeaderValue::from_str(&content_type) {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
            response
        }
    };
    if let Some(location) = reply
        .location
        .as_deref()
        .and_then(|l| HeaderValue::from_str(l).ok())
    {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

// ---- `UserPagesController` and `UserSmartListController` ----

/// The signed-in user's id; none for an API key, which the user routes'
/// access check answers with `401`.
fn user_caller(auth: &RequireAuth) -> Option<Uuid> {
    auth.0
        .user
        .as_ref()
        .and_then(|user| Uuid::parse_str(&user.id).ok())
}

/// `GET /Plugins/SmartLists/Pages/UserPlaylists` — the user page.
///
/// Port of `UserPagesController.GetUserPlaylistsPage`: the page for a user
/// the access rule lets in, else a page saying it is disabled. Without the
/// Plugin Pages plugin (which Ferrofin does not have) the page is reached at
/// this address.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/Pages/UserPlaylists",
    responses(
        (status = 200, description = "The user page, or the page saying it is disabled", content_type = "text/html"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn user_page(State(state): State<AppState>, auth: RequireAuth) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.user_page(user_caller(&auth)).await?))
}

/// `GET /Plugins/SmartLists/User` (and `/User/Playlists`) — the caller's
/// lists.
///
/// Port of `UserSmartListController.GetUserPlaylists`: the playlists the
/// caller is on and the collections they own. Every user route first
/// applies `RequireUserPageAccess` (`401` without a user, `403` when the
/// page is off or not theirs).
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/User",
    responses(
        (status = 200, description = "The caller's lists", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The user page is disabled or not open to the caller"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 500, description = "The lists could not be read")
    ),
    tag = "ferrofin"
)]
async fn user_lists(
    State(state): State<AppState>,
    auth: RequireAuth,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.user_lists(user_caller(&auth)).await?))
}

/// `GET /Plugins/SmartLists/User/{id}` — one of the caller's lists.
///
/// Port of `UserSmartListController.GetSmartList`: `403` for a list that
/// is not theirs.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/User/{id}",
    params(("id" = String, Path, description = "The list's id")),
    responses(
        (status = 200, description = "The list", body = Object),
        (status = 400, description = "The id is not a GUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not the caller's list, or the user page is not open to them"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn user_get_list(
    State(state): State<AppState>,
    auth: RequireAuth,
    id: Result<RequiredRouteString<ListId>, Response>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    Ok(render(lists.user_get_list(user_caller(&auth), &id).await?))
}

/// `POST /Plugins/SmartLists/User` — creates a list for the caller.
///
/// Port of `UserSmartListController.CreateUserSmartList`: the caller owns
/// it whatever the body names; a collection needs the "manage collections"
/// permission. `201` with the list and its `Location`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/User",
    request_body = Object,
    responses(
        (status = 201, description = "The created list", body = Object),
        (status = 400, description = "The list is missing or invalid"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "No permission for collections, or the user page is not open to the caller"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be saved")
    ),
    tag = "ferrofin"
)]
async fn user_create_list(
    State(state): State<AppState>,
    auth: RequireAuth,
    body: Result<Option<JsonBody<Value>>, ProblemDetails>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let body = match body {
        Ok(body) => body.map(|JsonBody(body)| body),
        Err(problem) => return Ok(problem.into_response()),
    };
    Ok(render(
        lists.user_create_list(user_caller(&auth), body).await?,
    ))
}

/// `POST /Plugins/SmartLists/User/Playlists` — creates a playlist from the
/// simple form.
///
/// Port of `UserSmartListController.CreateUserPlaylist`: a name, media
/// types and rule groups (`CreatePlaylistRequest`).
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/User/Playlists",
    request_body = Object,
    responses(
        (status = 201, description = "The created playlist", body = Object),
        (status = 400, description = "The request is missing or invalid"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The user page is not open to the caller"),
        (status = 404, description = "The SmartLists plugin is disabled or not available"),
        (status = 500, description = "The playlist could not be saved")
    ),
    tag = "ferrofin"
)]
async fn user_create_playlist(
    State(state): State<AppState>,
    auth: RequireAuth,
    body: Result<JsonBody<Value>, ProblemDetails>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let JsonBody(body) = match body {
        Ok(body) => body,
        Err(problem) => return Ok(problem.into_response()),
    };
    Ok(render(
        lists.user_create_playlist(user_caller(&auth), body).await?,
    ))
}

/// `GET /Plugins/SmartLists/User/Fields` — the rule fields.
///
/// Port of `UserSmartListController.GetFields`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/User/Fields",
    responses(
        (status = 200, description = "The field document", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The user page is not open to the caller"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn user_fields(
    State(state): State<AppState>,
    auth: RequireAuth,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.user_fields(user_caller(&auth)).await?))
}

/// `GET /Plugins/SmartLists/User/Capabilities` — what the caller may
/// create.
///
/// Port of `UserSmartListController.GetUserCapabilities`.
#[utoipa::path(
    get,
    path = "/Plugins/SmartLists/User/Capabilities",
    responses(
        (status = 200, description = "`CanCreatePlaylists` and `CanCreateCollections`", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The user page is not open to the caller"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn user_capabilities(
    State(state): State<AppState>,
    auth: RequireAuth,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.user_capabilities(user_caller(&auth)).await?))
}

/// `POST /Plugins/SmartLists/User/refresh-direct` — queues every list of
/// the caller's.
///
/// Port of `UserSmartListController.RefreshUserLists`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/User/refresh-direct",
    responses(
        (status = 200, description = "How many lists were queued", body = Object),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The user page is not open to the caller"),
        (status = 404, description = "The SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn user_refresh_all(
    State(state): State<AppState>,
    auth: RequireAuth,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    Ok(render(lists.user_refresh_all(user_caller(&auth)).await?))
}

/// `PUT /Plugins/SmartLists/User/{id}` — edits one of the caller's lists.
///
/// Port of `UserSmartListController.UpdateSmartList`: the list keeps its
/// owner and users; a body of the other kind converts it.
#[utoipa::path(
    put,
    path = "/Plugins/SmartLists/User/{id}",
    params(("id" = String, Path, description = "The list's id")),
    request_body = Object,
    responses(
        (status = 200, description = "The updated list", body = Object),
        (status = 400, description = "The id is not a GUID, or the list is missing or invalid"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not the caller's list, no permission for collections, or the user page is not open to them"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be saved")
    ),
    tag = "ferrofin"
)]
async fn user_update_list(
    State(state): State<AppState>,
    auth: RequireAuth,
    id: Result<RequiredRouteString<ListId>, Response>,
    body: Result<JsonBody<Value>, ProblemDetails>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    let JsonBody(body) = match body {
        Ok(body) => body,
        Err(problem) => return Ok(problem.into_response()),
    };
    Ok(render(
        lists
            .user_update_list(user_caller(&auth), &id, body)
            .await?,
    ))
}

/// `DELETE /Plugins/SmartLists/User/{id}` — deletes one of the caller's
/// lists.
///
/// Port of `UserSmartListController.DeleteSmartList`: the Jellyfin list is
/// deleted too unless `deleteJellyfinList` is `false`.
#[utoipa::path(
    delete,
    path = "/Plugins/SmartLists/User/{id}",
    params(
        ("id" = String, Path, description = "The list's id"),
        ("deleteJellyfinList" = Option<bool>, Query, description = "Delete the Jellyfin list too (default true)")
    ),
    responses(
        (status = 204, description = "The list was deleted"),
        (status = 400, description = "The id is not a GUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not the caller's list, no permission for collections, or the user page is not open to them"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be deleted")
    ),
    tag = "ferrofin"
)]
async fn user_delete_list(
    State(state): State<AppState>,
    auth: RequireAuth,
    id: Result<RequiredRouteString<ListId>, Response>,
    query: Result<Query<DeleteQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let lists = enabled_service(&state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    let delete_jellyfin_list = query.delete_jellyfin_list.unwrap_or(true);
    Ok(render(
        lists
            .user_delete_list(user_caller(&auth), &id, delete_jellyfin_list)
            .await?,
    ))
}

/// Which `ExecuteListAction` a per-list user route runs.
#[derive(Clone, Copy)]
enum UserAction {
    Enable,
    Disable,
    Refresh,
}

/// Runs `action` on the list `{id}` for the caller.
async fn user_list_action(
    state: &AppState,
    auth: &RequireAuth,
    id: Result<RequiredRouteString<ListId>, Response>,
    action: UserAction,
) -> Result<Response, ApiError> {
    let lists = enabled_service(state).await?;
    let RequiredRouteString(id, _) = match id {
        Ok(id) => id,
        Err(rejection) => return Ok(rejection),
    };
    let caller = user_caller(auth);
    let reply = match action {
        UserAction::Enable => lists.user_enable_list(caller, &id).await?,
        UserAction::Disable => lists.user_disable_list(caller, &id).await?,
        UserAction::Refresh => lists.user_refresh_list(caller, &id).await?,
    };
    Ok(render(reply))
}

/// `POST /Plugins/SmartLists/User/{id}/enable` — enables one of the
/// caller's lists and queues its refresh.
///
/// Port of `UserSmartListController.EnableSmartList`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/User/{id}/enable",
    params(("id" = String, Path, description = "The list's id")),
    responses(
        (status = 200, description = "The list was enabled", body = Object),
        (status = 400, description = "The id is not a GUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not the caller's list, no permission for collections, or the user page is not open to them"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The list could not be saved")
    ),
    tag = "ferrofin"
)]
async fn user_enable_list(
    State(state): State<AppState>,
    auth: RequireAuth,
    id: Result<RequiredRouteString<ListId>, Response>,
) -> Result<Response, ApiError> {
    user_list_action(&state, &auth, id, UserAction::Enable).await
}

/// `POST /Plugins/SmartLists/User/{id}/disable` — disables one of the
/// caller's lists, deleting its Jellyfin list.
///
/// Port of `UserSmartListController.DisableSmartList`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/User/{id}/disable",
    params(("id" = String, Path, description = "The list's id")),
    responses(
        (status = 200, description = "The list was disabled", body = Object),
        (status = 400, description = "The id is not a GUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not the caller's list, no permission for collections, or the user page is not open to them"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available"),
        (status = 500, description = "The Jellyfin list could not be deleted or the list saved")
    ),
    tag = "ferrofin"
)]
async fn user_disable_list(
    State(state): State<AppState>,
    auth: RequireAuth,
    id: Result<RequiredRouteString<ListId>, Response>,
) -> Result<Response, ApiError> {
    user_list_action(&state, &auth, id, UserAction::Disable).await
}

/// `POST /Plugins/SmartLists/User/{id}/refresh` — queues a refresh of one
/// of the caller's lists.
///
/// Port of `UserSmartListController.RefreshSmartList`: a disabled list is
/// refused with `400`.
#[utoipa::path(
    post,
    path = "/Plugins/SmartLists/User/{id}/refresh",
    params(("id" = String, Path, description = "The list's id")),
    responses(
        (status = 200, description = "The refresh was queued", body = Object),
        (status = 400, description = "The id is not a GUID, or the list is disabled"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not the caller's list, no permission for collections, or the user page is not open to them"),
        (status = 404, description = "No such list, or the SmartLists plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn user_refresh_list(
    State(state): State<AppState>,
    auth: RequireAuth,
    id: Result<RequiredRouteString<ListId>, Response>,
) -> Result<Response, ApiError> {
    user_list_action(&state, &auth, id, UserAction::Refresh).await
}

/// Registers this controller's routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/Plugins/SmartLists", get(get_lists).post(create_list))
        .route("/Plugins/SmartLists/fields", get(fields))
        .route("/Plugins/SmartLists/users", get(users))
        .route("/Plugins/SmartLists/currentuser", get(current_user))
        .route("/Plugins/SmartLists/libraries", get(libraries))
        .route(
            "/Plugins/SmartLists/{id}",
            get(get_list).put(update_list).delete(delete_list),
        )
        .route("/Plugins/SmartLists/{id}/enable", post(enable_list))
        .route("/Plugins/SmartLists/{id}/disable", post(disable_list))
        .route("/Plugins/SmartLists/{id}/refresh", post(refresh_list))
        .route("/Plugins/SmartLists/refresh", post(refresh_all))
        .route("/Plugins/SmartLists/refresh-direct", post(refresh_direct))
        .route("/Plugins/SmartLists/Status", get(refresh_status))
        .route("/Plugins/SmartLists/Status/History", get(refresh_history))
        .route(
            "/Plugins/SmartLists/Status/Ongoing",
            get(ongoing_operations),
        )
        .route("/Plugins/SmartLists/Timer/Status", get(timer_status))
        .route("/Plugins/SmartLists/Timer/Restart", post(restart_timer))
        .route("/Plugins/SmartLists/Pages/UserPlaylists", get(user_page))
        .route(
            "/Plugins/SmartLists/User",
            get(user_lists).post(user_create_list),
        )
        .route(
            "/Plugins/SmartLists/User/Playlists",
            get(user_lists).post(user_create_playlist),
        )
        .route("/Plugins/SmartLists/User/Fields", get(user_fields))
        .route(
            "/Plugins/SmartLists/User/Capabilities",
            get(user_capabilities),
        )
        .route(
            "/Plugins/SmartLists/User/refresh-direct",
            post(user_refresh_all),
        )
        .route(
            "/Plugins/SmartLists/User/{id}",
            get(user_get_list)
                .put(user_update_list)
                .delete(user_delete_list),
        )
        .route(
            "/Plugins/SmartLists/User/{id}/enable",
            post(user_enable_list),
        )
        .route(
            "/Plugins/SmartLists/User/{id}/disable",
            post(user_disable_list),
        )
        .route(
            "/Plugins/SmartLists/User/{id}/refresh",
            post(user_refresh_list),
        )
}

// Transliterated from jellyfin-smartlists-plugin's
// `Jellyfin.Plugin.SmartLists.Tests/DateUtilsAndFilterTests.cs`, region (B),
// `SmartListsProblemDetailsAttributeTests` (v12.3.1.0); the C# expected values are the oracle.
// Not transliterated, as nothing here corresponds: `NonObjectResult_IsNotTouched` (a `JsonResult`),
// `ObjectResultWithoutStatusCode_IsNotTouched` (a reply always has a status),
// `ControllerFromAnotherAssembly_IsNotTouched` and `NullController_IsNotTouched` (only these
// handlers call the filter), and `ProblemDetailsFactoryNotRegistered_LeavesTheBodyUnchanged`
// (the factory is this file's).
#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    fn reply(status: u16, body: SmartListsBody) -> SmartListsReply {
        SmartListsReply {
            status,
            body,
            location: None,
        }
    }

    /// The factory problem the filter builds for `detail`.
    fn rewritten(status: u16, detail: &str) -> SmartListsReply {
        reply(
            status,
            SmartListsBody::Problem(SmartListsProblem::factory(Some(detail.to_owned()))),
        )
    }

    #[test]
    fn error_body_with_message_property_becomes_problem_details_carrying_the_text() {
        let filtered = apply_problem_details_filter(reply(
            400,
            SmartListsBody::Json(json!({ "message": "Rule 3 has no value" })),
        ));
        assert_eq!(filtered, rewritten(400, "Rule 3 has no value"));
    }

    #[test]
    fn error_body_with_error_property_becomes_problem_details_carrying_the_text() {
        let filtered = apply_problem_details_filter(reply(
            404,
            SmartListsBody::Json(json!({ "error": "Playlist not found" })),
        ));
        assert_eq!(filtered, rewritten(404, "Playlist not found"));
    }

    #[test]
    fn body_with_both_message_and_error_keeps_message_and_drops_error() {
        let filtered = apply_problem_details_filter(reply(
            500,
            SmartListsBody::Json(json!({
                "message": "Failed to refresh list",
                "error": "System.IO.IOException: disk full"
            })),
        ));
        assert_eq!(filtered, rewritten(500, "Failed to refresh list"));
    }

    #[test]
    fn bare_string_body_becomes_problem_details_carrying_the_string() {
        let filtered =
            apply_problem_details_filter(SmartListsReply::text(400, "Invalid list ID format"));
        assert_eq!(filtered, rewritten(400, "Invalid list ID format"));
        // A string carried as a JSON value reads the same.
        let filtered =
            apply_problem_details_filter(reply(400, SmartListsBody::Json(json!("Invalid"))));
        assert_eq!(filtered, rewritten(400, "Invalid"));
    }

    #[test]
    fn non_string_message_property_falls_back_to_error_property() {
        let filtered = apply_problem_details_filter(reply(
            409,
            SmartListsBody::Json(json!({ "message": 42, "error": "Real text" })),
        ));
        assert_eq!(filtered, rewritten(409, "Real text"));
    }

    #[rstest]
    #[case(400)]
    #[case(401)]
    #[case(403)]
    #[case(404)]
    #[case(409)]
    #[case(422)]
    #[case(500)]
    #[case(503)]
    fn rewriting_preserves_the_status_code_exactly(#[case] status: u16) {
        let filtered = apply_problem_details_filter(reply(
            status,
            SmartListsBody::Json(json!({ "message": "nope" })),
        ));
        assert_eq!(filtered.status, status);
        assert_eq!(filtered, rewritten(status, "nope"));
        let rendered = render(reply(
            status,
            SmartListsBody::Json(json!({ "message": "nope" })),
        ));
        assert_eq!(rendered.status().as_u16(), status);
    }

    #[rstest]
    #[case(200)]
    #[case(201)]
    #[case(202)]
    #[case(302)]
    #[case(399)]
    fn status_below_400_leaves_the_body_untouched(#[case] status: u16) {
        let body = SmartListsBody::Json(json!({ "message": "Smart list created" }));
        let filtered = apply_problem_details_filter(reply(status, body.clone()));
        assert_eq!(filtered, reply(status, body));
    }

    #[test]
    fn ok_object_result_with_message_leaves_the_body_untouched() {
        let ok = SmartListsReply::ok(json!({ "message": "Refresh queued" }));
        assert_eq!(apply_problem_details_filter(ok.clone()), ok);
    }

    #[test]
    fn value_already_problem_details_is_not_double_wrapped() {
        let shaped =
            SmartListsReply::problem(404, SmartListsProblem::new("Not Found", "Already shaped"));
        assert_eq!(apply_problem_details_filter(shaped.clone()), shaped);
    }

    #[test]
    fn value_already_validation_problem_details_is_not_double_wrapped() {
        let shaped = reply(
            400,
            SmartListsBody::Validation(vec![(
                "Name".to_owned(),
                "The Name field is required.".to_owned(),
            )]),
        );
        assert_eq!(apply_problem_details_filter(shaped.clone()), shaped);
    }

    #[test]
    fn unrecognised_value_shape_passes_through_unchanged() {
        let body = reply(
            500,
            SmartListsBody::Json(json!({ "failedIds": ["a", "b"], "processed": 7 })),
        );
        assert_eq!(apply_problem_details_filter(body.clone()), body);
    }

    #[test]
    fn message_property_that_is_not_a_string_passes_through_unchanged() {
        let body = reply(400, SmartListsBody::Json(json!({ "message": 42 })));
        assert_eq!(apply_problem_details_filter(body.clone()), body);
    }

    #[test]
    fn null_value_passes_through_unchanged() {
        let body = reply(500, SmartListsBody::Json(Value::Null));
        assert_eq!(apply_problem_details_filter(body.clone()), body);
    }

    // ---- Ferrofin's: how the problems are written ----

    #[test]
    fn an_empty_body_is_not_an_object_result() {
        let none = reply(404, SmartListsBody::Empty);
        assert_eq!(apply_problem_details_filter(none.clone()), none);
    }

    #[test]
    fn a_factory_problem_has_the_default_title_and_type_and_a_trace() {
        let problem = SmartListsProblem::factory(Some("Smart list not found".to_owned()));
        assert_eq!(
            problem_json(404, &problem, Some("00-abc-def-00")),
            r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.5","title":"Not Found","status":404,"detail":"Smart list not found","traceId":"00-abc-def-00"}"#
        );
    }

    #[test]
    fn a_bare_not_found_has_no_detail() {
        let problem = SmartListsProblem::factory(None);
        assert_eq!(
            problem_json(404, &problem, Some("t")),
            r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.5","title":"Not Found","status":404,"traceId":"t"}"#
        );
    }

    #[test]
    fn an_actions_own_problem_keeps_its_title_and_has_no_trace() {
        let problem = SmartListsProblem::new("Validation Error", "Playlist name is required");
        assert_eq!(
            problem_json(400, &problem, None),
            r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.1","title":"Validation Error","status":400,"detail":"Playlist name is required"}"#
        );
    }

    #[test]
    fn a_server_error_has_aspnets_title_and_strings_are_escaped_as_dotnet_does() {
        let problem = SmartListsProblem::factory(Some("Smart playlist 'Mine'".to_owned()));
        assert_eq!(
            problem_json(500, &problem, None),
            r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.6.1","title":"An error occurred while processing your request.","status":500,"detail":"Smart playlist \u0027Mine\u0027"}"#
        );
    }

    #[test]
    fn a_status_without_a_mapping_has_no_type_or_title() {
        let problem = SmartListsProblem::factory(Some("x".to_owned()));
        assert_eq!(
            problem_json(507, &problem, None),
            r#"{"status":507,"detail":"x"}"#
        );
    }

    #[rstest]
    #[case(400, "15.5.1")]
    #[case(401, "15.5.2")]
    #[case(403, "15.5.4")]
    #[case(404, "15.5.5")]
    #[case(405, "15.5.6")]
    #[case(406, "15.5.7")]
    #[case(408, "15.5.9")]
    #[case(409, "15.5.10")]
    #[case(412, "15.5.13")]
    #[case(415, "15.5.16")]
    #[case(422, "15.5.21")]
    #[case(426, "15.5.22")]
    #[case(500, "15.6.1")]
    #[case(502, "15.6.3")]
    #[case(503, "15.6.4")]
    #[case(504, "15.6.5")]
    fn every_mapped_status_links_its_rfc_section(#[case] status: u16, #[case] section: &str) {
        let (_, link) = client_error_mapping(status).expect("mapped");
        assert_eq!(
            link,
            format!("https://tools.ietf.org/html/rfc9110#section-{section}")
        );
    }

    #[test]
    fn a_created_reply_carries_its_location() {
        let created = SmartListsReply {
            status: 201,
            body: SmartListsBody::Json(json!({ "Id": "abc" })),
            location: Some("/Plugins/SmartLists/abc".to_owned()),
        };
        let response = render(created);
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .map(HeaderValue::as_bytes),
            Some(&b"/Plugins/SmartLists/abc"[..])
        );
    }
}
