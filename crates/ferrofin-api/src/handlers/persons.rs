//! `PersonsController` — browse people and resolve one by name.
//!
//! Ports:
//!
//! - `GET /Persons` — the library's people as a [`QueryResult<BaseItemDto>`].
//! - `GET /Persons/{name}` — a single person by name.
//!
//! The people list resolves each credited person (from the people repository)
//! to its by-name `Person` item, mirroring `ILibraryManager.GetPeopleItems`. The
//! per-name image routes are Batch 9.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::querying::{ItemFilter, QueryResult};
use ferrofin_traits::options::{DtoOptions, InternalPeopleQuery};
use uuid::Uuid;

use crate::auth::RequireAuth;
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{Query, RequiredRouteString, RouteParameter};
use crate::handlers::by_name::{ByNameItemQuery, additional_dto_options, project_item_rows};
use crate::handlers::items::{resolve_user_or_api_key, user_uuid};
use crate::handlers::query_parse::{parse_csv_enums_lenient, parse_csv_strings};
use crate::state::AppState;

/// The query parameters honoured by `GET /Persons`.
///
/// The wider Jellyfin query (image/user-data toggles) is accepted but only the
/// name/paging/person filters change which people come back.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersonsQuery {
    /// The target user; defaults to the authenticated caller when absent.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
    /// The index of the first record to return.
    #[serde(default)]
    start_index: Option<i32>,
    /// The maximum number of records to return.
    #[serde(default)]
    limit: Option<i32>,
    /// A case-insensitive term the person name must contain.
    #[serde(default)]
    search_term: Option<String>,
    /// Restrict to people whose name starts with this value.
    #[serde(default)]
    name_starts_with: Option<String>,
    /// Restrict to people whose name sorts before this value.
    #[serde(default)]
    name_less_than: Option<String>,
    /// Restrict to people whose name sorts at or after this value.
    #[serde(default)]
    name_starts_with_or_greater: Option<String>,
    /// Restrict to people the caller has (not) favourited.
    #[serde(default)]
    is_favorite: Option<bool>,
    /// Comma-delimited [`ItemFilter`] flags (`IsFavorite`, …).
    #[serde(default)]
    filters: Option<String>,
    /// Restrict to people appearing in this item.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    appears_in_item_id: Option<Uuid>,
    /// Localizes the browse to a specific parent when set.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    parent_id: Option<Uuid>,
    /// Comma-delimited person types to include (`Actor`, `Director`, …).
    #[serde(default)]
    person_types: Option<String>,
    /// Comma-delimited person types to exclude.
    #[serde(default)]
    exclude_person_types: Option<String>,
    /// Comma-delimited [`ItemFields`](ferrofin_model::querying::ItemFields) to
    /// populate on each DTO. Absent/empty ⇒ the base DTO.
    #[serde(default)]
    fields: Option<String>,
    /// Whether image information is populated (C# default `true`).
    #[serde(default)]
    enable_images: Option<bool>,
    /// The maximum number of images to return, per image type.
    #[serde(default)]
    image_type_limit: Option<i32>,
    /// Comma-delimited [`ImageType`](ferrofin_model::entities::ImageType) set to
    /// populate. Empty ⇒ every type, as upstream.
    #[serde(default)]
    enable_image_types: Option<String>,
    /// Whether user data is populated.
    #[serde(default)]
    enable_user_data: Option<bool>,
}

/// `GET /Persons` — the library's people.
///
/// Port of `PersonsController.GetPersons`.
#[utoipa::path(
    get,
    path = "/Persons",
    // Body schema omitted: `BaseItemDto` recurses in the OpenAPI generator.
    responses((status = 200, description = "Persons returned (QueryResult<BaseItemDto>)")),
    tag = "ferrofin"
)]
async fn get_persons(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<PersonsQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    let user = resolve_user_or_api_key(&state, &auth, query.user_id).await?;
    let user_id = user.as_deref().map(user_uuid).transpose()?;
    for scope in [query.parent_id, query.appears_in_item_id] {
        crate::handlers::items::require_scope_id_visible(&state, &auth, scope, user.as_deref())
            .await?;
    }
    if let Some(item) = query.appears_in_item_id {
        let hidden = crate::hidden::hidden_items(&state, user.as_deref(), &[item]).await?;
        if hidden.get(&item).is_some_and(|(_, hidden)| hidden.cast) {
            return Ok(Json(QueryResult::new(
                query.start_index,
                Some(0),
                Vec::new(),
            )));
        }
    }
    // C# folds `filters ∋ IsFavorite` onto the tri-state when `isFavorite` is
    // absent (PersonsController: `!isFavorite.HasValue && isFavoriteInFilters`).
    let filters = parse_csv_enums_lenient::<ItemFilter>(query.filters.as_deref());
    let is_favorite = query
        .is_favorite
        .or_else(|| filters.contains(&ItemFilter::IsFavorite).then_some(true));
    let people_query = InternalPeopleQuery {
        start_index: query.start_index,
        limit: query.limit.unwrap_or(0),
        parent_id: query.parent_id,
        person_types: parse_csv_strings(query.person_types.as_deref()),
        exclude_person_types: parse_csv_strings(query.exclude_person_types.as_deref()),
        appears_in_item_id: query.appears_in_item_id.unwrap_or_else(Uuid::nil),
        name_contains: query.search_term.clone(),
        name_starts_with: query.name_starts_with.clone(),
        name_less_than: query.name_less_than.clone(),
        name_starts_with_or_greater: query.name_starts_with_or_greater.clone(),
        user_id,
        is_favorite,
        // People belong to no library: what a restricted user may see follows
        // from the items they are credited on. With no user (an API key)
        // nothing is filtered (`BuildAccessFilter(null)`).
        access_filter: match &user {
            Some(user) => state.library.build_access_filter(user).await?,
            None => None,
        },
        ..InternalPeopleQuery::default()
    };
    let result = state.library.get_people_items(&people_query).await?;
    let options = additional_dto_options(
        query.fields.as_deref(),
        query.enable_images,
        query.enable_user_data,
        query.image_type_limit,
        query.enable_image_types.as_deref(),
    );
    // People carry no aggregated counts (Jellyfin passes none here).
    let projected = project_item_rows(&state, result, &options, user.as_deref()).await?;
    Ok(Json(projected))
}

/// `{name}`, the `[FromRoute, Required] string` of `GetPerson`.
struct Name;

impl RouteParameter for Name {
    const NAME: &'static str = "name";
}

/// `GET /Persons/{name}` — a single person by name.
///
/// Port of `PersonsController.GetPerson`. A missing person is a `404`, matching
/// the C# `NotFound()`.
#[utoipa::path(
    get,
    path = "/Persons/{name}",
    params(("name" = String, Path, description = "The person name")),
    responses(
        (status = 200, description = "Person returned (BaseItemDto)"),
        (status = 404, description = "Person not found")
    ),
    tag = "ferrofin"
)]
async fn get_person(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(name, _): RequiredRouteString<Name>,
    Query(query): Query<ByNameItemQuery>,
) -> Result<Json<BaseItemDto>, ApiError> {
    let user = resolve_user_or_api_key(&state, &auth, query.user_id).await?;
    let item = state
        .library
        .get_named_item(BaseItemKind::Person, &name)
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
        .route("/Persons", get(get_persons))
        .route("/Persons/{name}", get(get_person))
}
crate::query::query_parameters! {
    PersonsQuery {
        "filters" => ',',
        "personTypes" => ',',
        "excludePersonTypes" => ',',
        "fields" => ',',
        "enableImageTypes" => ',',
    } => [("get", "/Persons")];
}
