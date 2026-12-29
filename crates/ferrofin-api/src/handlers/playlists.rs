//! `PlaylistsController` — create/read/update playlists, membership, and shares.
//!
//! Ports every route of `Jellyfin.Api.Controllers.PlaylistsController`:
//!
//! - `POST /Playlists` — create a playlist (query or body payload).
//! - `GET /Playlists/{playlistId}` — read a playlist's shares + item ids.
//! - `POST /Playlists/{playlistId}` — update a playlist's name/members/shares.
//! - `GET /Playlists/{playlistId}/Items` — the playlist's member items, paged.
//! - `POST /Playlists/{playlistId}/Items` — add items (optionally at a position).
//! - `DELETE /Playlists/{playlistId}/Items` — remove entries by id.
//! - `POST /Playlists/{playlistId}/Items/{itemId}/Move/{newIndex}` — reorder.
//! - `GET /Playlists/{playlistId}/Users` — the playlist's share list.
//! - `GET /Playlists/{playlistId}/Users/{userId}` — one user's permission.
//! - `POST /Playlists/{playlistId}/Users/{userId}` — set a user's permission.
//! - `DELETE /Playlists/{playlistId}/Users/{userId}` — revoke a user's share.
//!
//! Every route is behind `[Authorize]`, so it takes the [`RequireAuth`]
//! extractor (a missing/invalid token is `401`). The `404 Playlist not found`
//! path is faithful (it flows from
//! [`PlaylistManager::get_playlist_access`](ferrofin_traits::collections::PlaylistManager::get_playlist_access)).
//!
//! Ownership and shares are persisted and **enforced**: the `Playlists` table
//! records the owner + open-access flag and `PlaylistShares` the per-user
//! permissions, and every route resolves the caller's
//! [`PlaylistAccess`] first. Edit
//! actions (update, add/remove/move items) need owner or a `CanEdit` share
//! (`403` otherwise); share management is owner-only; an invisible playlist is
//! `404` (the C# `GetPlaylistForUser` null). Playlists predating owner tracking
//! grant owner-equivalent access to every caller (back-compat).

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::dto::PlaylistDto;
use ferrofin_model::entities_media::PlaylistUserPermissions;
use ferrofin_model::playlists::{
    CreatePlaylistDto, PlaylistCreationRequest, PlaylistCreationResult, PlaylistUpdateRequest,
    PlaylistUserUpdateRequest, UpdatePlaylistDto, UpdatePlaylistUserDto,
};
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::collections::{PlaylistAccess, PlaylistAccessLevel};
use ferrofin_traits::error::ServiceError;
use uuid::Uuid;

use crate::auth::RequireAuth;
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{
    DotnetGuid, JsonBody, Path, ProblemDetails, Query, RequiredRouteString, RouteParameter,
    blank_route_values,
};
use crate::handlers::items::effective_user_id;
use crate::handlers::query_parse::{parse_csv_strings, parse_csv_uuids};
use crate::state::AppState;

/// Gates an edit action: owner or a `CanEdit` share passes, anything else is the
/// `NotFound("Playlist not found")`, the actions' answer for an id that names
/// no playlist the caller may see.
fn not_found(error: ServiceError) -> ApiError {
    match error {
        ServiceError::NotFound(_) => ApiError::NotFound("Playlist not found".to_owned()),
        error => error.into(),
    }
}

/// C# `Forbid()` → `403`.
fn require_edit(access: PlaylistAccess) -> Result<PlaylistAccess, ApiError> {
    if access.level.can_edit() {
        Ok(access)
    } else {
        Err(ApiError::Denied(
            "playlist edit requires the owner or a CanEdit share",
        ))
    }
}

/// The query parameters for the obsolete query-string variant of `POST /Playlists`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatePlaylistQuery {
    /// The playlist name (obsolete query form).
    #[serde(default)]
    name: Option<String>,
    /// Comma-delimited item ids (obsolete query form).
    #[serde(default)]
    ids: Option<String>,
    /// The user id (obsolete query form).
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
    /// The media type (obsolete query form).
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::nullable_enum"
    )]
    media_type: Option<ferrofin_model::data::MediaType>,
}

/// `POST /Playlists` — creates a new playlist.
///
/// Port of `PlaylistsController.CreatePlaylist`. Query parameters (obsolete) take
/// precedence over the body, matching the C# merge: `ids` fall back to the body,
/// and `name`/`userId`/`mediaType` prefer the query when present.
#[utoipa::path(
    post,
    path = "/Playlists",
    request_body = CreatePlaylistDto,
    responses((status = 200, description = "Playlist created (PlaylistCreationResult)")),
    tag = "ferrofin"
)]
async fn create_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<CreatePlaylistQuery>,
    body: Option<JsonBody<CreatePlaylistDto>>,
) -> Result<Json<PlaylistCreationResult>, ApiError> {
    let body = body.map_or_default(|JsonBody(b)| b);

    let query_ids = parse_csv_uuids(query.ids.as_deref())?;
    let item_id_list = if query_ids.is_empty() {
        body.ids.clone()
    } else {
        query_ids
    };

    // C# `userId ??= createPlaylistRequest?.UserId ?? default; userId =
    // RequestHelpers.GetUserId(User, userId)`: the query id wins over the body
    // id, an absent/all-zero id falls back to the caller, and naming another
    // user (which would make *them* the playlist owner) requires the
    // administrator role.
    let user_id = effective_user_id(&state, &auth, query.user_id.or(body.user_id)).await?;
    // C# `Name = name ?? createPlaylistRequest?.Name`: with neither, upstream's
    // GetValidFilename(null) throws (500). A nameless playlist is refused here.
    let Some(name) = query.name.or(body.name) else {
        return Err(ApiError::BadRequest(
            "The Name field is required.".to_owned(),
        ));
    };

    let request = PlaylistCreationRequest {
        name: Some(name),
        item_id_list,
        media_type: query.media_type.or(body.media_type),
        user_id,
        users: body.users,
        public: body.is_public,
    };
    let result = state.playlists.create_playlist(&request).await?;
    Ok(Json(result))
}

/// `GET /Playlists/{playlistId}` — reads a playlist's shares + item ids.
///
/// Port of `PlaylistsController.GetPlaylist`: the caller must be able to see the
/// playlist (`404` otherwise); the DTO carries the real open-access flag, the
/// share list, and the member item ids.
#[utoipa::path(
    get,
    path = "/Playlists/{playlistId}",
    params(("playlistId" = String, Path, description = "The playlist id")),
    responses(
        (status = 200, description = "The playlist (PlaylistDto)"),
        (status = 404, description = "Playlist not found")
    ),
    tag = "ferrofin"
)]
async fn get_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(playlist_id)): Path<DotnetGuid>,
) -> Result<Json<PlaylistDto>, ApiError> {
    let user_id = auth.user_id();
    let access = state
        .playlists
        .get_playlist_access(playlist_id, user_id)
        .await
        .map_err(not_found)?;
    // `GetManageableItems().Select(t => t.Item2.Id)`: the ids alone, no row.
    let item_ids = state.playlists.get_playlist_item_ids(playlist_id).await?;
    Ok(Json(PlaylistDto {
        open_access: access.open_access,
        shares: state.playlists.get_playlist_shares(playlist_id).await?,
        item_ids,
    }))
}

/// `POST /Playlists/{playlistId}` — updates a playlist.
///
/// Port of `PlaylistsController.UpdatePlaylist`: requires owner or a `CanEdit`
/// share (`403` otherwise); a missing/invisible playlist is `404`.
#[utoipa::path(
    post,
    path = "/Playlists/{playlistId}",
    request_body = UpdatePlaylistDto,
    params(("playlistId" = String, Path, description = "The playlist id")),
    responses(
        (status = 204, description = "Playlist updated"),
        (status = 403, description = "Access forbidden"),
        (status = 404, description = "Playlist not found")
    ),
    tag = "ferrofin"
)]
async fn update_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(playlist_id)): Path<DotnetGuid>,
    JsonBody(body): JsonBody<UpdatePlaylistDto>,
) -> Result<StatusCode, ApiError> {
    let calling_user_id = auth.user_id();
    require_edit(
        state
            .playlists
            .get_playlist_access(playlist_id, calling_user_id)
            .await
            .map_err(not_found)?,
    )?;
    let request = PlaylistUpdateRequest {
        id: playlist_id,
        user_id: calling_user_id,
        name: body.name,
        ids: body.ids,
        users: body.users,
        public: body.is_public,
    };
    state.playlists.update_playlist(&request).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The query parameters for `GET /Playlists/{playlistId}/Items`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetPlaylistItemsQuery {
    /// The target user (falls back to the caller).
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
    /// The record index to start at.
    #[serde(default)]
    start_index: Option<i32>,
    /// The maximum number of records to return.
    #[serde(default)]
    limit: Option<i32>,
    /// Comma-delimited `ItemFields` to include beyond the base projection.
    #[serde(default)]
    fields: Option<String>,
    /// Whether to include image tags.
    #[serde(default)]
    enable_images: Option<bool>,
    /// Whether to include per-user data.
    #[serde(default)]
    enable_user_data: Option<bool>,
    /// Maximum images to return per image type.
    #[serde(default)]
    image_type_limit: Option<i32>,
    /// Comma-delimited image types to include.
    #[serde(default)]
    enable_image_types: Option<String>,
}

/// `GET /Playlists/{playlistId}/Items` — the playlist's member items, paged.
///
/// Port of `PlaylistsController.GetPlaylistItems`. Each returned DTO carries its
/// `PlaylistItemId`: the member item id, as upstream's
/// `Item1.ItemId?.ToString("N")`. An invisible playlist is `404`; the separate
/// C# `Forbid()` branch is unreachable here because visible ⇔ permitted-to-read.
#[utoipa::path(
    get,
    path = "/Playlists/{playlistId}/Items",
    params(("playlistId" = String, Path, description = "The playlist id")),
    responses(
        (status = 200, description = "Original playlist returned (QueryResult<BaseItemDto>)"),
        (status = 403, description = "Another user's id without administrator rights"),
        (status = 404, description = "Playlist not found")
    ),
    tag = "ferrofin"
)]
async fn get_playlist_items(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(playlist_id)): Path<DotnetGuid>,
    Query(query): Query<GetPlaylistItemsQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    // `RequestHelpers.GetUserId(User, userId)`: another user's id only for an
    // administrator, or every member filter below would be the caller's pick.
    let calling_user_id = effective_user_id(&state, &auth, query.user_id).await?;
    let user = if calling_user_id.is_nil() {
        None
    } else {
        state.users.get_user_by_id(calling_user_id).await?
    };

    let mut members = state
        .playlists
        .get_playlist_items(playlist_id, calling_user_id)
        .await
        .map_err(not_found)?;
    // `GetManageableItems().Where(i => i.Item2.IsVisible(user))`: a member
    // the caller may not see is out of the page and the count, checked on the
    // rows just read, once per distinct member. Divergence (gl-1092): the
    // standalone check, which also walks the member's library, where
    // upstream's `IsVisible` reads only its rating and tags, so a member from
    // a library the caller was not granted is dropped too.
    if let Some(user) = &user {
        let ids: Vec<String> = members.items.iter().map(|row| row.id.clone()).collect();
        let visible = state
            .library
            .filter_visible_items_standalone(std::mem::take(&mut members.items), user)
            .await?;
        // The filter only drops rows, so with none dropped the entries stand.
        if visible.len() != ids.len() {
            let at: std::collections::HashMap<&str, usize> = visible
                .iter()
                .enumerate()
                .map(|(index, row)| (row.id.as_str(), index))
                .collect();
            members.entries = members
                .entries
                .iter()
                .filter_map(|&index| at.get(ids.get(index)?.as_str()).copied())
                .collect();
        }
        members.items = visible;
    }
    let total = i32::try_from(members.entries.len()).unwrap_or(i32::MAX);

    // LINQ's `Skip` skips nothing for a negative index and `Take` takes
    // nothing for a negative limit.
    let entries = &mut members.entries;
    if let Some(start) = query.start_index {
        entries.drain(..usize::try_from(start).unwrap_or(0).min(entries.len()));
    }
    if let Some(limit) = query.limit {
        entries.truncate(usize::try_from(limit).unwrap_or(0));
    }
    let items = members.into_entry_rows();

    // Built from the CLIENT's parameters, matching C# (v12.4 dropped
    // `.AddClientFields(User)` here):
    //   var dtoOptions = new DtoOptions { Fields = fields }
    //       .AddAdditionalDtoOptions(enableImages, enableUserData, imageTypeLimit,
    //                                enableImageTypes);
    //
    // This was `DtoOptions::default()` — every field, always — and the query
    // struct did not even accept the five parameters the contract lists, so a
    // client asking for a lean page got the full projection anyway. On a
    // 50-item playlist that is 542 KB and 9.6 ms of CPU where the same 50 items
    // through `/Items` (which does honour `fields`) are 45 KB and 1.6 ms.
    let options = super::tv_shows::build_dto_options(
        query.fields.as_deref(),
        query.enable_images,
        query.image_type_limit,
        query.enable_image_types.as_deref(),
        query.enable_user_data,
    );
    // `GetManageableItems()` resolves the members through
    // `ResolveLinkedChildren`, with every field loaded whatever the client
    // asked for.
    let mut dtos = state
        .dto
        .get_linked_children_dtos(&items, &options, user.as_ref())
        .await?;
    // Tag each DTO with its playlist-entry id: C#'s
    // `Item1.ItemId?.ToString("N")`, the linked child's item id — the member's
    // own id, written as 32 lower-case hex digits whatever case the row stores.
    for dto in &mut dtos {
        dto.playlist_item_id = Some(dto.id.simple().to_string());
    }

    Ok(Json(QueryResult::new(query.start_index, Some(total), dtos)))
}

/// The query parameters for `POST /Playlists/{playlistId}/Items`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddItemsQuery {
    /// Comma-delimited item ids to add.
    #[serde(default)]
    ids: Option<String>,
    /// The zero-based position to insert at, or the end when absent.
    #[serde(default)]
    position: Option<i32>,
    /// The target user (falls back to the caller).
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
}

/// `POST /Playlists/{playlistId}/Items` — adds items to a playlist.
///
/// Port of `PlaylistsController.AddItemToPlaylist`: the *effective* user
/// (`userId` query, else the caller — matching C#) needs owner or a `CanEdit`
/// share (`403` otherwise); a missing/invisible playlist is `404`.
#[utoipa::path(
    post,
    path = "/Playlists/{playlistId}/Items",
    params(("playlistId" = String, Path, description = "The playlist id")),
    responses(
        (status = 204, description = "Items added to playlist"),
        (status = 403, description = "Access forbidden"),
        (status = 404, description = "Playlist not found")
    ),
    tag = "ferrofin"
)]
async fn add_item_to_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(playlist_id)): Path<DotnetGuid>,
    Query(query): Query<AddItemsQuery>,
) -> Result<StatusCode, ApiError> {
    // C# `userId = RequestHelpers.GetUserId(User, userId)` — the share check
    // below is made against this id, so an ungated one let a caller borrow
    // another user's edit rights on the playlist.
    let user_id = effective_user_id(&state, &auth, query.user_id).await?;
    require_edit(
        state
            .playlists
            .get_playlist_access(playlist_id, user_id)
            .await
            .map_err(not_found)?,
    )?;
    let ids = parse_csv_uuids(query.ids.as_deref())?;
    state
        .playlists
        .add_item_to_playlist(playlist_id, &ids, query.position, user_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The query parameters for `DELETE /Playlists/{playlistId}/Items`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveItemsQuery {
    /// Comma-delimited playlist entry ids to remove.
    #[serde(default)]
    entry_ids: Option<String>,
}

/// `{playlistId}`, the `[FromRoute, Required] string` of
/// `RemoveItemFromPlaylist`, which the router registers as `{itemId}`: a blank
/// one is the binder's `400`, before the GUID parse.
struct RemovedFromPlaylistId;

impl RouteParameter for RemovedFromPlaylistId {
    const NAME: &'static str = "playlistId";
    const ROUTE_NAME: &'static str = "itemId";
}

/// `DELETE /Playlists/{playlistId}/Items` — removes entries from a playlist.
///
/// Port of `PlaylistsController.RemoveItemFromPlaylist`: requires owner or a
/// `CanEdit` share (`403` otherwise). A nil caller skips the check: it is an
/// API key, the one caller [`RequireAuth`] admits without a user, which the C#
/// lets past (`GetIsApiKey`); a missing/invisible playlist is `404`.
#[utoipa::path(
    delete,
    path = "/Playlists/{playlistId}/Items",
    params(("playlistId" = String, Path, description = "The playlist id")),
    responses(
        (status = 204, description = "Items removed"),
        (status = 403, description = "Access forbidden"),
        (status = 404, description = "Playlist not found")
    ),
    tag = "ferrofin"
)]
async fn remove_item_from_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    _: RequiredRouteString<RemovedFromPlaylistId>,
    Path(DotnetGuid(playlist_id)): Path<DotnetGuid>,
    Query(query): Query<RemoveItemsQuery>,
) -> Result<StatusCode, ApiError> {
    let calling_user_id = auth.user_id();
    if !calling_user_id.is_nil() {
        require_edit(
            state
                .playlists
                .get_playlist_access(playlist_id, calling_user_id)
                .await
                .map_err(not_found)?,
        )?;
    }
    let entry_ids = parse_csv_strings(query.entry_ids.as_deref());
    // C# `catch (ArgumentException) { return NotFound(); }`: the manager's
    // "no such playlist" is a bare `404` here, which is how an API key, past
    // no gate above, hears that the id names no playlist.
    match state
        .playlists
        .remove_item_from_playlist(&playlist_id.to_string(), &entry_ids)
        .await
    {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(ServiceError::InvalidInput(_)) => Err(ApiError::Problem(ProblemStatus::NotFound)),
        Err(error) => Err(error.into()),
    }
}

/// `POST /Playlists/{playlistId}/Items/{itemId}/Move/{newIndex}` — reorders.
///
/// Port of `PlaylistsController.MoveItem`. Because the normalized axum path
/// captures both the playlist id and the item id under the same positional name
/// (`{itemId}`), the three path segments are read positionally through
/// [`axum::extract::RawPathParams`]. Both ids are `[FromRoute, Required]
/// string`s, so a blank one is the binder's `400`, naming each. Requires owner
/// or a `CanEdit` share (`403` otherwise); a missing/invisible playlist is
/// `404`.
#[utoipa::path(
    post,
    path = "/Playlists/{playlistId}/Items/{itemId}/Move/{newIndex}",
    params(
        ("playlistId" = String, Path, description = "The playlist id"),
        ("itemId" = String, Path, description = "The item id"),
        ("newIndex" = i32, Path, description = "The new index")
    ),
    responses(
        (status = 204, description = "Item moved to new index"),
        (status = 403, description = "Access forbidden"),
        (status = 404, description = "Playlist not found")
    ),
    tag = "ferrofin"
)]
async fn move_item(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    raw: axum::extract::RawPathParams,
) -> Result<Response, ApiError> {
    let values: Vec<&str> = raw.iter().map(|(_, value)| value).collect();
    let [playlist_id, item_id, new_index] = values.as_slice() else {
        return Err(ServiceError::invalid_input("missing path parameters").into());
    };
    if let Some(rejection) =
        blank_route_values([("playlistId", *playlist_id), ("itemId", *item_id)])
    {
        return Ok(rejection);
    }
    let new_index: i32 = crate::query::bind_route_number(new_index, "newIndex")?;
    let calling_user_id = auth.user_id();
    // `Guid.Parse(playlistId)` here, and `new Guid(playlistId)` in `MoveItemAsync`.
    let playlist_uuid = DotnetGuid::parse(playlist_id)
        .ok_or_else(|| ServiceError::invalid_input(format!("invalid id {playlist_id:?}")))?;
    require_edit(
        state
            .playlists
            .get_playlist_access(playlist_uuid, calling_user_id)
            .await
            .map_err(not_found)?,
    )?;
    state
        .playlists
        .move_item(
            &playlist_uuid.to_string(),
            item_id,
            new_index,
            calling_user_id,
        )
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `GET /Playlists/{playlistId}/Users` — the playlist's share list.
///
/// Port of `PlaylistsController.GetPlaylistUsers`: **owner-only** — any other
/// caller who can see the playlist gets `403`; a missing/invisible playlist is
/// `404`.
#[utoipa::path(
    get,
    path = "/Playlists/{playlistId}/Users",
    params(("playlistId" = String, Path, description = "The playlist id")),
    responses(
        (status = 200, description = "Found shares (list of PlaylistUserPermissions)"),
        (status = 403, description = "Access forbidden"),
        (status = 404, description = "Playlist not found")
    ),
    tag = "ferrofin"
)]
async fn get_playlist_users(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(playlist_id)): Path<DotnetGuid>,
) -> Result<Json<Vec<PlaylistUserPermissions>>, ApiError> {
    let access = state
        .playlists
        .get_playlist_access(playlist_id, auth.user_id())
        .await
        .map_err(not_found)?;
    if access.level != PlaylistAccessLevel::Owner {
        return Err(ApiError::Denied("only the playlist owner may list shares"));
    }
    Ok(Json(
        state.playlists.get_playlist_shares(playlist_id).await?,
    ))
}

/// `GET /Playlists/{playlistId}/Users/{userId}` — one user's permission.
///
/// Port of `PlaylistsController.GetPlaylistUser`, including its quirk: an
/// **owner** caller is answered with their own `(caller, true)` permission even
/// when asking about a different user. A non-owner is permitted only when they
/// hold a `CanEdit` share or ask about themselves (`403` otherwise); a share the
/// lookup doesn't find is `404 User permissions not found`.
#[utoipa::path(
    get,
    path = "/Playlists/{playlistId}/Users/{userId}",
    params(
        ("playlistId" = String, Path, description = "The playlist id"),
        ("userId" = String, Path, description = "The user id")
    ),
    responses(
        (status = 200, description = "User permission found (PlaylistUserPermissions)"),
        (status = 403, description = "Access forbidden"),
        (status = 404, description = "Playlist or user permissions not found")
    ),
    tag = "ferrofin"
)]
async fn get_playlist_user(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((DotnetGuid(playlist_id), DotnetGuid(user_id))): Path<(DotnetGuid, DotnetGuid)>,
) -> Result<Json<PlaylistUserPermissions>, ApiError> {
    let calling_user_id = auth.user_id();
    let access = state
        .playlists
        .get_playlist_access(playlist_id, calling_user_id)
        .await
        .map_err(not_found)?;
    // C# quirk, ported faithfully: the owner's early-return reports the *caller's*
    // permission regardless of which user was asked about.
    if access.level == PlaylistAccessLevel::Owner {
        return Ok(Json(PlaylistUserPermissions::new(calling_user_id, true)));
    }
    let shares = state.playlists.get_playlist_shares(playlist_id).await?;
    let caller_can_edit = shares
        .iter()
        .any(|s| s.can_edit && s.user_id == calling_user_id);
    if !caller_can_edit && user_id != calling_user_id {
        return Err(ApiError::Denied(
            "not permitted to view this user's playlist permission",
        ));
    }
    shares
        .into_iter()
        .find(|s| s.user_id == user_id)
        .map(Json)
        .ok_or_else(|| ApiError::NotFound("User permissions not found".to_owned()))
}

/// `POST /Playlists/{playlistId}/Users/{userId}` — sets a user's permission.
///
/// Port of `PlaylistsController.UpdatePlaylistUser`: **owner-only** (`403` for
/// any other caller); a missing/invisible playlist is `404`. The upsert persists
/// to the `PlaylistShares` table.
///
/// The body is `[FromBody(EmptyBodyBehavior = EmptyBodyBehavior.Allow),
/// Required]`: an empty body whatever the content type, or `null` with a JSON
/// one, binds null, and `[Required]` refuses it before the action runs, so it
/// is a `400` ahead of the `404` and the `403`.
#[utoipa::path(
    post,
    path = "/Playlists/{playlistId}/Users/{userId}",
    request_body = UpdatePlaylistUserDto,
    params(
        ("playlistId" = String, Path, description = "The playlist id"),
        ("userId" = String, Path, description = "The user id")
    ),
    responses(
        (status = 204, description = "User's permissions modified"),
        (status = 400, description = "No body, one that does not bind, or a nil user id"),
        (status = 403, description = "Access forbidden"),
        (status = 404, description = "Playlist not found")
    ),
    tag = "ferrofin"
)]
async fn update_playlist_user(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((DotnetGuid(playlist_id), DotnetGuid(user_id))): Path<(DotnetGuid, DotnetGuid)>,
    body: Option<JsonBody<UpdatePlaylistUserDto>>,
) -> Result<Response, ApiError> {
    // The one `[Required]` body upstream binds with `EmptyBodyBehavior.Allow`,
    // so its entry is spelled here, not looked up in `query/body.json`.
    let Some(JsonBody(body)) = body else {
        return Ok(ProblemDetails::validation(
            "",
            "The updatePlaylistUserRequest field is required.",
        )
        .into_response());
    };
    let access = state
        .playlists
        .get_playlist_access(playlist_id, auth.user_id())
        .await
        .map_err(not_found)?;
    if access.level != PlaylistAccessLevel::Owner {
        return Err(ApiError::Denied(
            "only the playlist owner may modify shares",
        ));
    }
    let request = PlaylistUserUpdateRequest {
        id: playlist_id,
        user_id,
        can_edit: body.can_edit,
    };
    state.playlists.add_user_to_shares(&request).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE /Playlists/{playlistId}/Users/{userId}` — revokes a user's share.
///
/// Port of `PlaylistsController.RemoveUserFromPlaylist`: requires owner or a
/// `CanEdit` share (`403` otherwise); a missing/invisible playlist is `404`, and
/// a target user with no share is `404 User permissions not found` (the C#
/// share-lookup branch).
#[utoipa::path(
    delete,
    path = "/Playlists/{playlistId}/Users/{userId}",
    params(
        ("playlistId" = String, Path, description = "The playlist id"),
        ("userId" = String, Path, description = "The user id")
    ),
    responses(
        (status = 204, description = "User permissions removed from playlist"),
        (status = 403, description = "Access forbidden"),
        (status = 404, description = "Playlist or user permissions not found")
    ),
    tag = "ferrofin"
)]
async fn remove_user_from_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((DotnetGuid(playlist_id), DotnetGuid(user_id))): Path<(DotnetGuid, DotnetGuid)>,
) -> Result<StatusCode, ApiError> {
    let calling_user_id = auth.user_id();
    require_edit(
        state
            .playlists
            .get_playlist_access(playlist_id, calling_user_id)
            .await
            .map_err(not_found)?,
    )?;
    let share = state
        .playlists
        .get_playlist_shares(playlist_id)
        .await?
        .into_iter()
        .find(|s| s.user_id == user_id)
        .ok_or_else(|| ApiError::NotFound("User permissions not found".to_owned()))?;
    state
        .playlists
        .remove_user_from_shares(playlist_id, user_id, &share)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Registers the playlist routes onto `router`.
///
/// The static `/Playlists` is registered alongside the `{playlistId}` siblings;
/// the deeper `.../Items/{itemId}/Move/{newIndex}` route is registered on its
/// normalized (duplicate-`{itemId}`) axum path.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/Playlists", post(create_playlist))
        .route(
            "/Playlists/{itemId}",
            get(get_playlist).post(update_playlist),
        )
        .route(
            "/Playlists/{itemId}/Items",
            get(get_playlist_items)
                .post(add_item_to_playlist)
                .delete(remove_item_from_playlist),
        )
        .route(
            "/Playlists/{itemId}/Items/{itemId}/Move/{newIndex}",
            post(move_item),
        )
        .route("/Playlists/{itemId}/Users", get(get_playlist_users))
        .route(
            "/Playlists/{itemId}/Users/{userId}",
            get(get_playlist_user)
                .post(update_playlist_user)
                .delete(remove_user_from_playlist),
        )
}
crate::query::query_parameters! {
    CreatePlaylistQuery {
        "ids" => ',',
    } => [("post", "/Playlists")];
    GetPlaylistItemsQuery {
        "fields" => ',',
        "enableImageTypes" => ',',
    } => [("get", "/Playlists/{playlistId}/Items")];
    AddItemsQuery {
        "ids" => ',',
    } => [("post", "/Playlists/{playlistId}/Items")];
    RemoveItemsQuery {
        "entryIds" => ',',
    } => [("delete", "/Playlists/{playlistId}/Items")];
}
