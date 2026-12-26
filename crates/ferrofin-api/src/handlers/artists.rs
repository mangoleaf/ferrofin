//! `ArtistsController` — browse artists / album artists and resolve one by name.
//!
//! Ports:
//!
//! - `GET /Artists` — the library's artists as a [`QueryResult<BaseItemDto>`].
//! - `GET /Artists/AlbumArtists` — the album artists.
//! - `GET /Artists/{name}` — a single artist by name.
//!
//! Jellyfin marks these `[Obsolete("Use GetPersons")]`, but they remain in the
//! contract and TV/mobile clients still call them, so they are ported. The
//! artist instant-mix, similar and per-name image routes live in
//! [`instant_mix`](super::instant_mix), [`similar`](super::similar) and
//! [`images`](super::images).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::options::DtoOptions;

use crate::auth::RequireAuth;
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{Query, RequiredRouteString, RouteParameter};
use crate::handlers::by_name::{ByNameItemQuery, ByNameListQuery, project_query_result};
use crate::handlers::items::resolve_user_or_api_key;
use crate::state::AppState;

/// `GET /Artists` — the library's artists.
///
/// Port of `ArtistsController.GetArtists`.
#[utoipa::path(
    get,
    path = "/Artists",
    // Body schema omitted: `BaseItemDto` recurses in the OpenAPI generator.
    responses((status = 200, description = "Artists returned (QueryResult<BaseItemDto>)")),
    tag = "ferrofin"
)]
async fn get_artists(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<ByNameListQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    // Model binding: refused before the action runs.
    query.check_min_community_rating()?;
    let user = resolve_user_or_api_key(&state, &auth, query.user_id).await?;
    // `GetParentItem`: an id naming no item is a 400.
    let parent = query.parent(&state, &auth, user.as_deref()).await?;
    let internal = query
        .artists_query(&state, user.clone(), parent.as_ref())
        .await?;
    let result = state.library.get_artists(&internal).await?;
    let options = query.dto_options(query.enable_user_data);
    let projected = project_query_result(
        &state,
        result,
        &options,
        query.should_include_item_types(),
        user.as_deref(),
    )
    .await?;
    Ok(Json(projected))
}

/// `GET /Artists/AlbumArtists` — the library's album artists.
///
/// Port of `ArtistsController.GetAlbumArtists`.
#[utoipa::path(
    get,
    path = "/Artists/AlbumArtists",
    // Body schema omitted: `BaseItemDto` recurses in the OpenAPI generator.
    responses((status = 200, description = "Album artists returned (QueryResult<BaseItemDto>)")),
    tag = "ferrofin"
)]
async fn get_album_artists(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<ByNameListQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    // Model binding: refused before the action runs.
    query.check_min_community_rating()?;
    let user = resolve_user_or_api_key(&state, &auth, query.user_id).await?;
    // `GetParentItem`: an id naming no item is a 400.
    let parent = query.parent(&state, &auth, user.as_deref()).await?;
    let internal = query
        .artists_query(&state, user.clone(), parent.as_ref())
        .await?;
    let result = state.library.get_album_artists(&internal).await?;
    let options = query.dto_options(query.enable_user_data);
    let projected = project_query_result(
        &state,
        result,
        &options,
        query.should_include_item_types(),
        user.as_deref(),
    )
    .await?;
    Ok(Json(projected))
}

/// `{name}`, the `[FromRoute, Required] string` of `GetArtistByName`, which
/// the router registers as `{itemId}`.
struct ArtistName;

impl RouteParameter for ArtistName {
    const NAME: &'static str = "name";
    const ROUTE_NAME: &'static str = "itemId";
}

/// `GET /Artists/{name}` — a single artist by name.
///
/// Port of `ArtistsController.GetArtistByName`, whose
/// `LibraryManager.GetArtist(name)` is a `CreateItemByName<MusicArtist>` — it
/// materializes the row on first lookup. That is ported (`by_name_store`), so
/// this route resolves an artist Ferrofin has never scanned, exactly as
/// upstream does; a name that resolves to nothing at all is a `404`.
#[utoipa::path(
    get,
    path = "/Artists/{name}",
    params(("name" = String, Path, description = "The artist name")),
    responses(
        (status = 200, description = "Artist returned (BaseItemDto)"),
        (status = 404, description = "Artist not found")
    ),
    tag = "ferrofin"
)]
async fn get_artist_by_name(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(name, _): RequiredRouteString<ArtistName>,
    Query(query): Query<ByNameItemQuery>,
) -> Result<Json<BaseItemDto>, ApiError> {
    let user = resolve_user_or_api_key(&state, &auth, query.user_id).await?;
    let item = state
        .library
        .get_named_item(BaseItemKind::MusicArtist, &name)
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    let options = DtoOptions::default();
    let dto = state
        .dto
        .get_base_item_dto(&item, &options, user.as_deref(), None)
        .await?;
    Ok(Json(dto))
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/Artists", get(get_artists))
        .route("/Artists/AlbumArtists", get(get_album_artists))
        // Normalized path: the `{name}` position canonicalizes to `{itemId}`
        // (first-seen name at `/Artists/{}` across the vendored table).
        .route("/Artists/{itemId}", get(get_artist_by_name))
}
