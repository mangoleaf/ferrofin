//! `InstantMixController` — "instant mix" playlists seeded by an item or genre.
//!
//! Ports every InstantMix route:
//!
//! - `GET /Songs/{itemId}/InstantMix`, `/Albums/{itemId}/InstantMix`,
//!   `/Playlists/{itemId}/InstantMix`, `/Artists/{itemId}/InstantMix`,
//!   `/Items/{itemId}/InstantMix` — a mix seeded by the item id.
//! - `GET /MusicGenres/{genreName}/InstantMix` — a mix seeded by a genre name.
//! - `GET /Artists/InstantMix`, `/MusicGenres/InstantMix` — the obsolete
//!   `?id=` query-param variants seeded by an item id.
//!
//! Each resolves the effective user, builds the mix through the
//! [`MusicManager`](ferrofin_traits::library::MusicManager) seam, applies the
//! caller's `limit`, and projects the songs to [`BaseItemDto`]s wrapped in a
//! [`QueryResult`] whose total is the pre-limit count (mirroring C# `GetResult`).
//!
//! Every route builds its projection from the request's `fields`/image
//! parameters, exactly as the C# controller does
//! (`new DtoOptions { Fields = fields }.AddAdditionalDtoOptions(…)`). That is an
//! object initializer, so a request with no `fields=` projects an EMPTY field
//! list — not [`DtoOptions::default`], which is Jellyfin's *parameterless*
//! constructor with all 47 fields on.

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::options::DtoOptions;
use uuid::Uuid;

use crate::auth::RequireAuth;
use crate::error::ApiError;
use crate::extract::{DotnetGuid, Query, RequiredRouteString, RouteParameter};
use crate::handlers::by_name::additional_dto_options;
use crate::handlers::items::resolve_user_opt;
use crate::state::AppState;

/// The query parameters common to every InstantMix route.
///
/// Port of the controller's signature, including the projection controls: C#
/// builds `new DtoOptions { Fields = fields }.AddClientFields(User)
/// .AddAdditionalDtoOptions(enableImages, enableUserData, imageTypeLimit,
/// enableImageTypes)`. Hardcoding `DtoOptions::default()` here made every mix a
/// 48-key all-fields projection against Jellyfin's 24.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstantMixQuery {
    /// The target user; scopes visibility and attaches user data when present.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
    /// The maximum number of records to return.
    #[serde(default)]
    limit: Option<i32>,
    /// Comma-delimited [`ItemFields`](ferrofin_model::querying::ItemFields) to
    /// populate on each DTO. Absent/empty ⇒ the base DTO.
    #[serde(default)]
    fields: Option<String>,
    /// Whether image information is populated (C# default `true`).
    #[serde(default)]
    enable_images: Option<bool>,
    /// Whether user data is populated.
    #[serde(default)]
    enable_user_data: Option<bool>,
    /// The maximum number of images to return, per image type.
    #[serde(default)]
    image_type_limit: Option<i32>,
    /// Comma-delimited [`ImageType`](ferrofin_model::entities::ImageType) set to
    /// populate. Empty ⇒ every type, as upstream.
    #[serde(default)]
    enable_image_types: Option<String>,
}

impl InstantMixQuery {
    /// This request's projection options (C# `AddAdditionalDtoOptions`).
    fn dto_options(&self) -> DtoOptions {
        additional_dto_options(
            self.fields.as_deref(),
            self.enable_images,
            self.enable_user_data,
            self.image_type_limit,
            self.enable_image_types.as_deref(),
        )
    }
}

/// The `?id=` parameter of the obsolete InstantMix variants.
///
/// It is a **separate** extractor rather than a `#[serde(flatten)]` field on
/// [`InstantMixQuery`]: `flatten` makes serde buffer every other parameter as a
/// self-describing `Content::Str`, and `ContentDeserializer` will not parse a
/// number out of a string the way `serde_urlencoded`'s own value deserializer
/// does. That turned `?id=<guid>&limit=100` — the exact request the parity read
/// layer issues — into `400 invalid type: string "100", expected i32`, measured
/// live on the lane-3 pair as `H=400 J=200`. Two `Query<T>` extractors both read
/// the same URI, which is how `audio.rs` composes its query too.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstantMixIdQuery {
    /// The seed item id (passed as a query parameter in the obsolete routes).
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    id: Option<Uuid>,
}

/// Applies the caller's `limit`, projects the mix to DTOs, and wraps the page in
/// a [`QueryResult`] whose total record count is the pre-limit song count.
///
/// Port of the controller's private `GetResult`.
async fn build_result(
    state: &AppState,
    mut items: Vec<BaseItemEntity>,
    user: Option<&UserEntity>,
    limit: Option<i32>,
    options: &DtoOptions,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    let total = i32::try_from(items.len()).unwrap_or(i32::MAX);
    if let Some(limit) = limit {
        // `Take(limit)`: a negative count takes no item.
        items.truncate(usize::try_from(limit).unwrap_or(0));
    }
    let dtos = state
        .dto
        .get_base_item_dtos(&items, options, user, None, true)
        .await?;
    Ok(Json(QueryResult::new(Some(0), Some(total), dtos)))
}

/// Resolves the seed item (a `404` when it does not exist), builds the mix, and
/// returns the projected page. Shared by every by-id InstantMix route.
///
/// `require_kind` mirrors the C# controller's **typed** lookup. Every route on
/// `InstantMixController` resolves its seed with `GetItemById<BaseItem>` —
/// except `GetInstantMixFromPlaylist`, which uses `GetItemById<Playlist>`, and
/// `LibraryManager.GetItemById<T>` returns `null` when the item is not a `T`
/// (`if (item is T typedItem) return typedItem; return null;`), so a non-playlist
/// id is a `404` upstream. Without the guard Ferrofin answered `200` (with an
/// empty or, for an audio id, a fully populated mix) to a request the contract
/// defines as not-found — a missing type check, not an extra capability.
async fn instant_mix_from_item(
    state: &AppState,
    auth: &ferrofin_traits::options::AuthorizationInfo,
    item_id: Uuid,
    query: &InstantMixQuery,
    require_kind: Option<ferrofin_model::data::BaseItemKind>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    let user = resolve_user_opt(state, auth, query.user_id).await?;
    // `GetItemById<T>(itemId, user)` throws for `Guid.Empty`: a 400, not a 404.
    super::user_library::reject_nil_item_id(item_id)?;
    let entity = state
        .library
        .get_item_by_id_for_user(item_id, user.as_deref())
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("item {item_id}")))?;
    if let Some(kind) = require_kind
        && !crate::handlers::user_library::type_name_matches(&entity.type_, kind)
    {
        return Err(ApiError::NotFound(format!("item {item_id}")));
    }
    let user_uuid = user.as_ref().and_then(|u| Uuid::parse_str(&u.id).ok());
    let options = query.dto_options();
    let items = state
        .music
        .get_instant_mix_from_item(item_id, user_uuid, &options)
        .await?;
    build_result(state, items, user.as_deref(), query.limit, &options).await
}

/// `GET /Songs/{itemId}/InstantMix`.
#[utoipa::path(
    get,
    path = "/Songs/{itemId}/InstantMix",
    params(("itemId" = String, Path, description = "The seed song id")),
    responses(
        (status = 200, description = "Instant playlist returned (QueryResult<BaseItemDto>)"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn from_song(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<InstantMixQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    instant_mix_from_item(&state, &auth, item_id, &query, None).await
}

/// `GET /Albums/{itemId}/InstantMix`.
#[utoipa::path(
    get,
    path = "/Albums/{itemId}/InstantMix",
    params(("itemId" = String, Path, description = "The seed album id")),
    responses(
        (status = 200, description = "Instant playlist returned (QueryResult<BaseItemDto>)"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn from_album(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<InstantMixQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    instant_mix_from_item(&state, &auth, item_id, &query, None).await
}

/// `GET /Playlists/{itemId}/InstantMix`.
#[utoipa::path(
    get,
    path = "/Playlists/{itemId}/InstantMix",
    params(("itemId" = String, Path, description = "The seed playlist id")),
    responses(
        (status = 200, description = "Instant playlist returned (QueryResult<BaseItemDto>)"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Playlist not found (or the id is not a playlist)")
    ),
    tag = "ferrofin"
)]
async fn from_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<InstantMixQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    instant_mix_from_item(
        &state,
        &auth,
        item_id,
        &query,
        Some(ferrofin_model::data::BaseItemKind::Playlist),
    )
    .await
}

/// `GET /Artists/{itemId}/InstantMix`.
#[utoipa::path(
    get,
    path = "/Artists/{itemId}/InstantMix",
    params(("itemId" = String, Path, description = "The seed artist id")),
    responses(
        (status = 200, description = "Instant playlist returned (QueryResult<BaseItemDto>)"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn from_artist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<InstantMixQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    instant_mix_from_item(&state, &auth, item_id, &query, None).await
}

/// `GET /Items/{itemId}/InstantMix`.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/InstantMix",
    params(("itemId" = String, Path, description = "The seed item id")),
    responses(
        (status = 200, description = "Instant playlist returned (QueryResult<BaseItemDto>)"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn from_item(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<InstantMixQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    instant_mix_from_item(&state, &auth, item_id, &query, None).await
}

/// `{name}`, the `[FromRoute, Required] string` of
/// `GetInstantMixFromMusicGenreByName`, which the router registers as
/// `{genreName}`.
struct MusicGenreName;

impl RouteParameter for MusicGenreName {
    const NAME: &'static str = "name";
    const ROUTE_NAME: &'static str = "genreName";
}

/// `GET /MusicGenres/{genreName}/InstantMix` — a mix seeded by a genre name.
#[utoipa::path(
    get,
    path = "/MusicGenres/{genreName}/InstantMix",
    params(("genreName" = String, Path, description = "The seed genre name")),
    responses((status = 200, description = "Instant playlist returned (QueryResult<BaseItemDto>)")),
    tag = "ferrofin"
)]
async fn from_music_genre_name(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(name, _): RequiredRouteString<MusicGenreName>,
    Query(query): Query<InstantMixQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    let user = resolve_user_opt(&state, &auth, query.user_id).await?;
    let user_uuid = user.as_ref().and_then(|u| Uuid::parse_str(&u.id).ok());
    let options = query.dto_options();
    let items = state
        .music
        .get_instant_mix_from_genres(&[name], user_uuid, &options)
        .await?;
    build_result(&state, items, user.as_deref(), query.limit, &options).await
}

/// `GET /Artists/InstantMix` — the obsolete `?id=` artist variant.
#[utoipa::path(
    get,
    path = "/Artists/InstantMix",
    responses(
        (status = 200, description = "Instant playlist returned (QueryResult<BaseItemDto>)"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn from_artist_by_id(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(seed): Query<InstantMixIdQuery>,
    Query(query): Query<InstantMixQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    let id = seed
        .id
        .ok_or_else(|| ApiError::BadRequest("missing id".to_owned()))?;
    instant_mix_from_item(&state, &auth, id, &query, None).await
}

/// `GET /MusicGenres/InstantMix` — the obsolete `?id=` genre variant.
#[utoipa::path(
    get,
    path = "/MusicGenres/InstantMix",
    responses(
        (status = 200, description = "Instant playlist returned (QueryResult<BaseItemDto>)"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn from_music_genre_by_id(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(seed): Query<InstantMixIdQuery>,
    Query(query): Query<InstantMixQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    let id = seed
        .id
        .ok_or_else(|| ApiError::BadRequest("missing id".to_owned()))?;
    instant_mix_from_item(&state, &auth, id, &query, None).await
}

/// Registers this controller's real routes onto `router`.
///
/// The static `/Artists/InstantMix` and `/MusicGenres/InstantMix` are registered
/// before their `{itemId}`/`{genreName}` siblings so axum matches the literal
/// segment first.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/Songs/{itemId}/InstantMix", get(from_song))
        .route("/Albums/{itemId}/InstantMix", get(from_album))
        .route("/Playlists/{itemId}/InstantMix", get(from_playlist))
        .route("/Artists/InstantMix", get(from_artist_by_id))
        .route("/Artists/{itemId}/InstantMix", get(from_artist))
        .route("/Items/{itemId}/InstantMix", get(from_item))
        .route("/MusicGenres/InstantMix", get(from_music_genre_by_id))
        .route(
            "/MusicGenres/{genreName}/InstantMix",
            get(from_music_genre_name),
        )
}
crate::query::query_parameters! {
    InstantMixQuery {
        "fields" => ',',
        "enableImageTypes" => ',',
    } => [("get", "/Songs/{itemId}/InstantMix"), ("get", "/Albums/{itemId}/InstantMix"), ("get", "/Playlists/{itemId}/InstantMix"), ("get", "/Artists/{itemId}/InstantMix"), ("get", "/Items/{itemId}/InstantMix"), ("get", "/MusicGenres/{name}/InstantMix"), ("get", "/Artists/InstantMix"), ("get", "/MusicGenres/InstantMix")];
    InstantMixIdQuery {} => [("get", "/Artists/InstantMix"), ("get", "/MusicGenres/InstantMix")];
}
