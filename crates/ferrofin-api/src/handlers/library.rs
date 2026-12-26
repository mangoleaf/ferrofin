//! `LibraryController` — the portable library read/serve/scan routes.
//!
//! Ports the slice of Jellyfin's `LibraryController` whose logic is backed by
//! the DB-portable manager seam:
//!
//! - `GET /Items/{itemId}/ThemeSongs` — the item's `ThemeSong` extras.
//! - `GET /Items/{itemId}/ThemeVideos` — the item's `ThemeVideo` extras.
//! - `GET /Items/{itemId}/ThemeMedia` — both of the above (plus an empty
//!   soundtrack result, matching C#).
//! - `GET /Items/{itemId}/File` — the item's original on-disk file.
//! - `GET /Items/{itemId}/Collections` — the visible collections that include
//!   the item (Jellyfin 12.1, outside the 10.11.8 contract).
//! - `POST /Library/Refresh` — queues a full library scan.
//! - `GET /Library/MediaFolders` — the server's media (collection) folders,
//!   name-sorted, projected to [`BaseItemDto`].
//! - `GET /Library/PhysicalPaths` — the physical on-disk locations of every
//!   virtual folder, from the
//!   [`VirtualFolderManager`](ferrofin_traits::library::VirtualFolderManager) seam
//!   (`RootFolder.Children.SelectMany(c => c.PhysicalLocations)`).
//! - `GET /Libraries/AvailableOptions` — the library options info, projected
//!   from Ferrofin's compiled-in provider registry (via the `ProviderManager`):
//!   real per-type metadata/image fetchers plus the flat saver/reader/subtitle/
//!   segment lists.
//!
//! The external-source **change-report webhooks** are also ported here, over the
//! [`LibraryMonitor`](ferrofin_traits::library::LibraryMonitor) seam on `AppState`:
//! - `POST /Library/Series/Added` / `Updated` — reports the on-disk path of every
//!   `Series` whose TVDB id matches `tvdbId`.
//! - `POST /Library/Movies/Added` / `Updated` — reports every `Movie` matching
//!   `imdbId` (preferred) or else `tmdbId`; neither ⇒ no items (matching C#).
//! - `POST /Library/Media/Updated` — reports each path in the request body.
//!
//! The `LibraryStructureController` virtual-folder CRUD lives in the sibling
//! [`library_structure`](crate::handlers::library_structure) module. One
//! `LibraryController` branch is a faithful projection of an unmodelled field:
//! - `GET /Items/{itemId}/ThemeMedia`'s soundtrack branch (no soundtrack
//!   provider is ported — it is returned empty, exactly as C#).

use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::configuration::LibraryOptionsResultDto;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::entities::ExtraType;
use ferrofin_model::entities_media::MetadataProvider;
use ferrofin_model::querying::{AllThemeMediaResult, QueryResult, ThemeMediaResult};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
use uuid::Uuid;

use crate::auth::{FirstTimeSetupOrAuth, RequireAdmin, RequireAuth};
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{DotnetGuid, JsonBody, Path, Query};
use crate::handlers::items::resolve_user_opt;
use crate::handlers::query_parse::{parse_csv_enums_lenient, parse_order_by};
use crate::handlers::streaming::{physical_file_path, serve_physical_file};
use crate::state::AppState;

/// Query parameters shared by the theme-media routes.
///
/// Ports the `userId` / `inheritFromParent` / `sortBy` / `sortOrder` binding of
/// `LibraryController.GetThemeSongs` / `GetThemeVideos` / `GetThemeMedia`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThemeMediaQuery {
    /// Optional. Filter by user id, and attach user data.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
    /// Optional. Whether parents should be searched when the item has none.
    #[serde(default)]
    inherit_from_parent: bool,
    /// Optional. Comma-delimited sort keys.
    #[serde(default)]
    sort_by: Option<String>,
    /// Optional. Comma-delimited sort orders (paired with `sort_by`).
    #[serde(default)]
    sort_order: Option<String>,
}

/// Resolves the theme-media owner for `item_id`, projecting its extras of
/// `extra_type` into a [`ThemeMediaResult`].
///
/// Ports the shared body of `GetThemeSongs` / `GetThemeVideos`: the empty guid
/// maps to the (user) root folder; otherwise the item is resolved (`404` when
/// absent). When it owns no matching extras and `inherit_from_parent` is set,
/// the walk climbs the ancestor chain (C# `item.GetParent()` loop) until an
/// owner with extras — or the root — is found. Extras are the DB items owned by
/// that item and tagged with `extra_type`, ordered by `order_by`.
async fn theme_media(
    state: &AppState,
    auth: &ferrofin_traits::options::AuthorizationInfo,
    query: &ThemeMediaQuery,
    item_id: Uuid,
    extra_type: ExtraType,
) -> Result<ThemeMediaResult, ApiError> {
    let user = resolve_user_opt(state, auth, query.user_id).await?;

    // The empty guid resolves to the (user) root folder; a real id must exist.
    let mut owner = if item_id.is_nil() {
        state
            .library
            .get_user_root_folder()
            .await?
            .ok_or_else(|| ServiceError::not_found("user root folder"))?
    } else {
        state
            .library
            .get_item_by_id_for_user(item_id, user.as_deref())
            .await?
            .ok_or(ApiError::Problem(ProblemStatus::NotFound))?
    };

    let order_by = parse_order_by(query.sort_by.as_deref(), query.sort_order.as_deref());

    // Walk up the ancestor chain while empty and inheritance is requested.
    let (owner_id, items) = loop {
        let owner_id = Uuid::parse_str(&owner.id).map_err(|e| {
            ApiError::from(ferrofin_traits::error::ServiceError::backend(format!(
                "stored item id is not a uuid: {e}"
            )))
        })?;
        let mut owners = state
            .library
            .get_extra_owner_ids_batch(std::slice::from_ref(&owner))
            .await?;
        let items = state
            .library
            .get_item_list(&InternalItemsQuery {
                user: user.clone(),
                owner_ids: owners.remove(&owner_id).unwrap_or_else(|| vec![owner_id]),
                extra_types: vec![extra_type],
                order_by: order_by.clone(),
                ..InternalItemsQuery::default()
            })
            .await?;
        if !items.is_empty() || !query.inherit_from_parent {
            break (owner_id, items);
        }
        // Climb to the nearest parent; stop at the root.
        let Some(parent) =
            state
                .library
                .get_ancestors(owner_id)
                .await?
                .and_then(|mut ancestors| {
                    if ancestors.is_empty() {
                        None
                    } else {
                        Some(ancestors.remove(0))
                    }
                })
        else {
            break (owner_id, items);
        };
        owner = parent;
    };

    let dtos = state
        .dto
        .get_base_item_dtos(
            &items,
            &DtoOptions::default(),
            user.as_deref(),
            Some(owner_id),
            true,
        )
        .await?;
    let count = i32::try_from(dtos.len()).unwrap_or(i32::MAX);
    Ok(ThemeMediaResult {
        result: QueryResult::new(Some(0), Some(count), dtos),
        owner_id,
    })
}

/// `GET /Items/{itemId}/ThemeSongs` — the item's theme songs.
///
/// Port of `LibraryController.GetThemeSongs`.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/ThemeSongs",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("userId" = Option<String>, Query, description = "Optional user id"),
        ("inheritFromParent" = Option<bool>, Query, description = "Search parents when empty"),
        ("sortBy" = Option<String>, Query, description = "Comma-delimited sort keys"),
        ("sortOrder" = Option<String>, Query, description = "Comma-delimited sort orders")
    ),
    responses(
        (status = 200, description = "Theme songs returned", body = ThemeMediaResult),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn get_theme_songs(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<ThemeMediaQuery>,
) -> Result<Json<ThemeMediaResult>, ApiError> {
    Ok(Json(
        theme_media(&state, &auth, &query, item_id, ExtraType::ThemeSong).await?,
    ))
}

/// `GET /Items/{itemId}/ThemeVideos` — the item's theme videos.
///
/// Port of `LibraryController.GetThemeVideos`.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/ThemeVideos",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("userId" = Option<String>, Query, description = "Optional user id"),
        ("inheritFromParent" = Option<bool>, Query, description = "Search parents when empty"),
        ("sortBy" = Option<String>, Query, description = "Comma-delimited sort keys"),
        ("sortOrder" = Option<String>, Query, description = "Comma-delimited sort orders")
    ),
    responses(
        (status = 200, description = "Theme videos returned", body = ThemeMediaResult),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn get_theme_videos(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<ThemeMediaQuery>,
) -> Result<Json<ThemeMediaResult>, ApiError> {
    Ok(Json(
        theme_media(&state, &auth, &query, item_id, ExtraType::ThemeVideo).await?,
    ))
}

/// `GET /Items/{itemId}/ThemeMedia` — the item's theme songs and videos.
///
/// Port of `LibraryController.GetThemeMedia`: combines the theme-song and
/// theme-video results; the soundtrack result is always empty (no soundtrack
/// provider is ported), matching C#.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/ThemeMedia",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("userId" = Option<String>, Query, description = "Optional user id"),
        ("inheritFromParent" = Option<bool>, Query, description = "Search parents when empty"),
        ("sortBy" = Option<String>, Query, description = "Comma-delimited sort keys"),
        ("sortOrder" = Option<String>, Query, description = "Comma-delimited sort orders")
    ),
    responses(
        (status = 200, description = "Theme media returned", body = AllThemeMediaResult),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn get_theme_media(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<ThemeMediaQuery>,
) -> Result<Json<AllThemeMediaResult>, ApiError> {
    let theme_songs_result =
        theme_media(&state, &auth, &query, item_id, ExtraType::ThemeSong).await?;
    let theme_videos_result =
        theme_media(&state, &auth, &query, item_id, ExtraType::ThemeVideo).await?;
    Ok(Json(AllThemeMediaResult {
        theme_songs_result,
        theme_videos_result,
        soundtrack_songs_result: ThemeMediaResult::default(),
    }))
}

/// Query parameters of `GET /Items/{itemId}/Collections`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemCollectionsQuery {
    /// Optional. Filter by user id, and attach user data.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
    /// Optional. The index of the first record in the output.
    #[serde(default)]
    start_index: Option<i32>,
    /// Optional. The maximum number of records to return.
    #[serde(default)]
    limit: Option<i32>,
    /// Optional. Comma-delimited extra fields to populate.
    #[serde(default)]
    fields: Option<String>,
}

/// `GET /Items/{itemId}/Collections` — the collections that include an item.
///
/// Port of `LibraryController.GetItemCollections` (Jellyfin 12.1; not in the
/// 10.11.8 contract): no user is a `401`, an item the user cannot see a `404`;
/// the visible box sets that manually link the item are sorted by `SortName`
/// then `Name` (both `OrdinalIgnoreCase`), here then by id, and paged, with the
/// pre-paging count as the total. The projection is `new DtoOptions { Fields = fields }` — no
/// client or image options.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/Collections",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("userId" = Option<String>, Query, description = "Optional user id"),
        ("startIndex" = Option<i32>, Query, description = "The index of the first record"),
        ("limit" = Option<i32>, Query, description = "The maximum number of records"),
        ("fields" = Option<String>, Query, description = "Comma-delimited extra fields")
    ),
    responses(
        (status = 200, description = "Collections returned", body = QueryResult<BaseItemDto>),
        (status = 401, description = "User context missing"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn get_item_collections(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<ItemCollectionsQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    use ferrofin_util::string_extensions::compare_ordinal_ignore_case;
    let Some(user) = resolve_user_opt(&state, &auth, query.user_id).await? else {
        return Err(ApiError::Problem(ProblemStatus::Unauthorized));
    };
    if state
        .library
        .get_item_by_id_for_user(item_id, Some(&user))
        .await?
        .is_none()
    {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    let mut collections = state
        .collections
        .get_collections_containing_item(&user, item_id)
        .await?;
    // C# `BaseItem.SortName` is never null: with none stored it derives from the
    // name. `Name` can be, and `StringComparer.OrdinalIgnoreCase` orders null first.
    let sort_name = |item: &BaseItemEntity| {
        item.sort_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                item.name
                    .as_deref()
                    .map(ferrofin_util::sort_name::create_sort_name)
            })
            .unwrap_or_default()
    };
    collections.sort_by(|a, b| {
        compare_ordinal_ignore_case(&sort_name(a), &sort_name(b))
            .then_with(|| match (a.name.as_deref(), b.name.as_deref()) {
                (Some(a), Some(b)) => compare_ordinal_ignore_case(a, b),
                (a, b) => a.is_some().cmp(&b.is_some()),
            })
            // Two of one name keep their places from page to page.
            .then_with(|| a.id.cmp(&b.id))
    });
    let total = i32::try_from(collections.len()).unwrap_or(i32::MAX);
    // LINQ `Skip`/`Take`: a negative count skips nothing / takes nothing.
    let skip = query
        .start_index
        .map_or(0, |n| usize::try_from(n).unwrap_or(0));
    let take = query
        .limit
        .map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(0));
    let page: Vec<BaseItemEntity> = collections.into_iter().skip(skip).take(take).collect();
    let options = DtoOptions {
        fields: parse_csv_enums_lenient(query.fields.as_deref()),
        ..DtoOptions::default()
    };
    let dtos = state
        .dto
        .get_base_item_dtos(&page, &options, Some(&user), None, true)
        .await?;
    Ok(Json(QueryResult::new(query.start_index, Some(total), dtos)))
}

/// `GET /Items/{itemId}/File` — the original file of an item.
///
/// Port of `LibraryController.GetFile`: resolves the item (`404` when absent,
/// `400` when it has no path), then serves its on-disk `Path`, a link's final
/// target, with HTTP `Range`/`HEAD` support, typed by `MimeTypes.GetMimeType`
/// (Jellyfin's `PhysicalFile`).
#[utoipa::path(
    get,
    path = "/Items/{itemId}/File",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 200, description = "File stream returned"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn get_file(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    request: Request,
) -> Result<Response, ApiError> {
    let item = state
        .library
        .get_item_by_id_for_user(item_id, auth.user.as_deref())
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    // An empty path is MimeTypes.GetMimeType's ArgumentException, a 400.
    let path = item
        .path
        .filter(|p| !p.is_empty())
        .ok_or_else(|| ServiceError::invalid_input(format!("item {item_id} has no file")))?;
    serve_physical_file(&physical_file_path(path).await?, request).await
}

/// The scheduled task `POST /Library/Refresh` starts, keyed exactly as Jellyfin
/// keys it (`RefreshMediaLibraryTask.Key`), so a client that watches the
/// dashboard's task list sees the same row move.
///
/// The task-manager seam addresses a task by its WIRE ID (the md5 of the C#
/// type name), because that is what `POST /ScheduledTasks/Running/{taskId}`
/// carries; upstream's `CancelIfRunningAndQueue<RefreshMediaLibraryTask>()`
/// addresses it by TYPE. [`task_id_for_key`] is the one derivation both sides
/// of that go through, so this route names the key and converts once.
const REFRESH_LIBRARY_TASK_KEY: &str = "RefreshLibrary";

/// `POST /Library/Refresh` — starts a library scan.
///
/// Port of `LibraryController.RefreshLibrary`
/// (`Jellyfin.Api/Controllers/LibraryController.cs:332-343` at `v10.11.8`),
/// whose body is `_libraryManager.ValidateMediaLibrary(...)` inside a
/// `try { } catch (Exception ex) { LogError }` that returns `NoContent()`
/// either way.
///
/// `LibraryManager.ValidateMediaLibrary` is, verbatim
/// (`Emby.Server.Implementations/Library/LibraryManager.cs:1117-1123`):
///
/// ```text
/// // Just run the scheduled task so that the user can see it
/// _taskManager.CancelIfRunningAndQueue<RefreshMediaLibraryTask>();
/// ```
///
/// So the scan is started **through the task registry**, not as a detached
/// background job. That routing is the whole observable effect of this route:
/// it is what puts "Scan Media Library" into `GET /ScheduledTasks` as `Running`
/// and advances its `LastExecutionResult`, which is what jellyfin-web's
/// "Scan all libraries" button reports back to the operator. A scan spawned
/// beside the registry would leave that button looking like it did nothing.
///
/// Errors from either half are logged and swallowed, because the C# `catch`
/// swallows them and still answers `204` — this route never returns a 5xx.
#[utoipa::path(
    post,
    path = "/Library/Refresh",
    responses((status = 204, description = "Library scan started")),
    tag = "ferrofin"
)]
async fn refresh_library(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> axum::http::StatusCode {
    // `CancelIfRunningAndQueue`: a scan already in flight is cancelled and
    // the new one starts when it has ended, rather than being rejected.
    let task_id = ferrofin_traits::tasks::task_id_for_key(REFRESH_LIBRARY_TASK_KEY);
    if let Err(err) = state.tasks.cancel_if_running_and_queue(&task_id).await {
        tracing::error!(%err, "Error refreshing library");
    }
    axum::http::StatusCode::NO_CONTENT
}

/// The query parameters accepted by `GET /Library/MediaFolders`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaFoldersQuery {
    /// Optional. Filter by folders marked hidden (`BaseItem.IsHidden`), which
    /// only the playlists folder is.
    #[serde(default)]
    is_hidden: Option<bool>,
}

/// `GET /Library/PhysicalPaths` — the physical on-disk paths of every library.
///
/// Port of `LibraryController.GetPhysicalPaths`
/// (`RootFolder.Children.SelectMany(c => c.PhysicalLocations)`): the union of
/// every virtual folder's resolved `.mblink` shortcut targets, served by the
/// [`VirtualFolderManager`](ferrofin_traits::library::VirtualFolderManager) seam.
#[utoipa::path(
    get,
    path = "/Library/PhysicalPaths",
    responses((status = 200, description = "Physical paths returned", body = [String])),
    tag = "ferrofin"
)]
async fn get_physical_paths(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Json<Vec<String>>, ApiError> {
    Ok(Json(state.virtual_folders.get_physical_paths().await?))
}

/// The query parameters of `GET /Libraries/AvailableOptions`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AvailableOptionsQuery {
    /// Optional. The library content (collection) type to scope the options to.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::nullable_enum"
    )]
    library_content_type: Option<ferrofin_model::data::CollectionType>,
    /// Optional. Whether this is a new library (jellyfin-web's add-library
    /// dialog sends `true`): it decides which fetchers and savers report
    /// `DefaultEnabled` — the dialog's initial checkboxes — as upstream's
    /// `IsSaverEnabledByDefault` / `IsMetadataFetcherEnabledByDefault` /
    /// `IsImageFetcherEnabledByDefault` do (a plugin's fetcher starts
    /// unticked in a new library).
    #[serde(default)]
    is_new_library: bool,
}

/// The representative item types for a collection type.
///
/// Port of `LibraryController.GetRepresentativeItemTypes`: maps a collection type
/// to the item kinds whose metadata/image options a library of that type exposes.
fn representative_item_types(
    content_type: Option<ferrofin_model::data::CollectionType>,
) -> Vec<&'static str> {
    use ferrofin_model::data::CollectionType;
    match content_type {
        Some(CollectionType::boxsets) => vec!["BoxSet"],
        Some(CollectionType::playlists) => vec!["Playlist"],
        Some(CollectionType::movies) => vec!["Movie"],
        Some(CollectionType::tvshows) => vec!["Series", "Season", "Episode"],
        Some(CollectionType::books) => vec!["Book", "AudioBook"],
        Some(CollectionType::music) => vec!["MusicArtist", "MusicAlbum", "Audio", "MusicVideo"],
        Some(CollectionType::homevideos | CollectionType::photos) => vec!["Video", "Photo"],
        Some(CollectionType::musicvideos) => vec!["MusicVideo"],
        _ => vec!["Series", "Season", "Episode", "Movie"],
    }
}

/// `GET /Libraries/AvailableOptions` — the library options info.
///
/// Port of `LibraryController.GetLibraryOptionsInfo`: projects Ferrofin's
/// compiled-in provider registry (via the
/// [`ProviderManager`](ferrofin_traits::providers::ProviderManager)) into the
/// available metadata/image/subtitle/lyric/segment providers, grouped by the
/// representative item types of `libraryContentType`. A saver, a reader or a
/// fetcher is listed only when one of those types is its own (Open Subtitles for
/// movies and episodes, LrcLib for audio and audiobooks), and the media segment
/// providers only when one of them is a `Video` or an `Audio`.
#[utoipa::path(
    get,
    path = "/Libraries/AvailableOptions",
    params(
        ("libraryContentType" = Option<ferrofin_model::data::CollectionType>, Query, description = "Library content type"),
        ("isNewLibrary" = Option<bool>, Query, description = "Whether this is a new library")
    ),
    responses((status = 200, description = "Library options info returned", body = LibraryOptionsResultDto)),
    tag = "ferrofin"
)]
async fn get_available_options(
    State(state): State<AppState>,
    // `[Authorize(Policy = Policies.FirstTimeSetupOrDefault)]` (method-level,
    // LibraryController.cs:865): the setup wizard's add-library step reads this
    // before login, and any signed-in user may read it afterwards.
    FirstTimeSetupOrAuth(_auth): FirstTimeSetupOrAuth,
    Query(query): Query<AvailableOptionsQuery>,
) -> Result<Json<LibraryOptionsResultDto>, ApiError> {
    let item_types: Vec<String> = representative_item_types(query.library_content_type)
        .into_iter()
        .map(str::to_owned)
        .collect();
    // `isNewLibrary` decides which providers report `DefaultEnabled` — it is the
    // add-library wizard's pre-ticked checkbox set, not a cosmetic hint. Ignoring
    // it pre-enabled every saver and remote fetcher on a new library.
    let mut options = state
        .providers
        .get_library_options_info(&item_types, query.is_new_library)
        .await?;
    // A disabled plugin's subtitle provider is not loaded upstream, so it is
    // no subtitle fetcher a library can pick (gl-2025).
    if let Some(enabled) = state.subtitles.enabled_provider_names().await {
        options.subtitle_fetchers.retain(|fetcher| {
            fetcher
                .name
                .as_deref()
                .is_some_and(|name| enabled.iter().any(|enabled| enabled == name))
        });
    }
    // `GetPluginSummary` asks `GetSupportedProviders` about each type's item,
    // which answers none for one that is not a `Video` or an `Audio`.
    let has_segments = item_types.iter().any(|kind| {
        matches!(
            kind.as_str(),
            "Movie" | "Episode" | "MusicVideo" | "Video" | "Audio" | "AudioBook"
        )
    });
    options.media_segment_providers = if has_segments {
        state
            .media_segments
            .enabled_segment_providers()
            .await
            .into_iter()
            .map(
                |provider| ferrofin_model::configuration::LibraryOptionInfoDto {
                    name: Some(provider.name),
                    default_enabled: true,
                },
            )
            .collect()
    } else {
        Vec::new()
    };
    Ok(Json(options))
}

/// `GET /Library/MediaFolders` — the server's media (collection) folders.
///
/// Port of `LibraryController.GetMediaFolders`: the user-root collection folders
/// and the playlists folder, less the libraries whose options disable them,
/// name-sorted, projected to [`BaseItemDto`] as a
/// [`QueryResult`](ferrofin_model::querying::QueryResult).
///
/// Upstream reads no user here: the folders are the same for every caller, an
/// API key with no user included, and carry no user data. `isHidden` compares
/// `BaseItem.IsHidden`, which only `PlaylistsFolder` overrides (to `true`), so
/// `true` keeps the playlists folder, `false` the libraries, and no value both.
#[utoipa::path(
    get,
    path = "/Library/MediaFolders",
    params(("isHidden" = Option<bool>, Query, description = "Filter by folders marked hidden")),
    responses((status = 200, description = "Media folders returned (QueryResult<BaseItemDto>)")),
    tag = "ferrofin"
)]
async fn get_media_folders(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    Query(query): Query<MediaFoldersQuery>,
) -> Result<Json<QueryResult<BaseItemDto>>, ApiError> {
    // The media folders are the user-root children — the collection folders plus
    // the auto-provisioned Playlists folder — returned sorted by the view seam
    // (C# GetUserRootFolder().Children.Concat(RootFolder.VirtualChildren)).
    //
    // Upstream reads no user here (`LibraryController.GetMediaFolders`),
    // so an API key with none is served like an administrator.
    let mut folders = state.user_views.get_media_folders().await?;
    if let Some(hidden) = query.is_hidden {
        // `PlaylistsFolder.IsHidden => true` is the only override of
        // `BaseItem.IsHidden => false`; both stored spellings are that folder.
        folders.retain(|folder| {
            matches!(
                BaseItemKind::from_stored_type_name(&folder.type_),
                Some(BaseItemKind::PlaylistsFolder | BaseItemKind::ManualPlaylistsFolder)
            ) == hidden
        });
    }
    let options = DtoOptions::default();
    // NO user, matching C# `GetMediaFolders`:
    //   var dtoOptions = new DtoOptions();
    //   var resultArray = _dtoService.GetBaseItemDtos(items, dtoOptions);
    //
    // `IDtoService.GetBaseItemDtos(items, options, User? user = null, ...)` —
    // the call passes no user, so upstream's media folders carry no `UserData`.
    // Ferrofin was passing `Some(&user)`, which both added a `UserData` block
    // Jellyfin does not send AND paid for the user-data prefetch to build it.
    let dtos = state
        .dto
        .get_base_item_dtos(&folders, &options, None, None, true)
        .await?;
    Ok(Json(QueryResult::from_items(dtos)))
}

/// Query parameters of `POST /Library/Series/Added` / `Updated`.
///
/// Ports `LibraryController.PostUpdatedSeries`'s `tvdbId` binding.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeriesUpdatedQuery {
    /// Optional. The TVDB id of the series whose files changed.
    #[serde(default)]
    tvdb_id: Option<String>,
}

/// Query parameters of `POST /Library/Movies/Added` / `Updated`.
///
/// Ports `LibraryController.PostUpdatedMovies`'s `tmdbId` / `imdbId` binding.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoviesUpdatedQuery {
    /// Optional. The TMDb id of the movie whose files changed.
    #[serde(default)]
    tmdb_id: Option<String>,
    /// Optional. The IMDb id of the movie whose files changed (preferred over
    /// `tmdbId` when both are supplied).
    #[serde(default)]
    imdb_id: Option<String>,
}

/// One path entry of a [`MediaUpdateInfoDto`] batch.
///
/// Port of Jellyfin's `MediaUpdateInfoPathDto`. `UpdateType` (`Created` /
/// `Modified` / `Deleted`) is accepted for contract parity but unused — the
/// monitor only needs the changed path.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaUpdateInfoPathDto {
    /// The changed media path.
    #[serde(default)]
    path: Option<String>,
    /// The kind of change (`Created` / `Modified` / `Deleted`). Accepted for
    /// parity; not read.
    #[serde(default)]
    update_type: Option<String>,
}

/// The request body of `POST /Library/Media/Updated`.
///
/// Port of Jellyfin's `MediaUpdateInfoDto`: a batch of changed media paths.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaUpdateInfoDto {
    /// The list of path updates to report.
    #[serde(default)]
    updates: Vec<MediaUpdateInfoPathDto>,
}

/// Reports every changed `path` to the library monitor, as a webhook's
/// (the scan it queues is tagged `trigger=webhook`).
///
/// Ports the `foreach (item) _libraryMonitor.ReportFileSystemChanged(item.Path)`
/// loop shared by all three webhook actions. Empty paths are skipped (the C#
/// item paths are never empty for a real item; the monitor also rejects empties).
async fn report_paths(
    state: &AppState,
    paths: impl IntoIterator<Item = String>,
) -> Result<(), ApiError> {
    for path in paths {
        if path.is_empty() {
            continue;
        }
        state.library_monitor.report_webhook_change(&path).await?;
    }
    Ok(())
}

/// Resolves the on-disk paths of every item of `kind` whose `provider` id equals
/// `value` (case-insensitive), via the [`LibraryManager`] query seam.
///
/// Mirrors the C# `GetItemList(IncludeItemTypes = kind).Where(i =>
/// i.GetProviderId(provider) == value)` selection, but pushes the exact
/// provider-id match into the query
/// ([`InternalItemsQuery::any_provider_id_equals`]) so the database does the
/// filtering. Items without a stored path contribute nothing.
async fn paths_by_provider_id(
    state: &AppState,
    kind: BaseItemKind,
    provider: MetadataProvider,
    value: &str,
) -> Result<Vec<String>, ApiError> {
    let items = state
        .library
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![kind],
            any_provider_id_equals: vec![(provider.as_name().to_owned(), value.to_owned())],
            ..InternalItemsQuery::default()
        })
        .await?;
    Ok(items.into_iter().filter_map(|i| i.path).collect())
}

/// `POST /Library/Series/Added` / `Updated` — report changed series files.
///
/// Port of `LibraryController.PostUpdatedSeries`, which reports the path of
/// every `Series` where `string.Equals(tvdbId, i.GetProviderId(Tvdb),
/// OrdinalIgnoreCase)`. Its query passes `DtoOptions(false)`, which loads no
/// provider ids, so `GetProviderId` is `null` for every series: with no
/// `tvdbId` (absent or blank, both bound as `null`) every series is reported,
/// as here. With a `tvdbId` upstream reports none; this reports the series
/// with that TVDB id (a divergence its `VERIFIED` row records). Always `204`.
#[utoipa::path(
    post,
    path = "/Library/Series/Updated",
    params(("tvdbId" = Option<String>, Query, description = "The TVDB id of the updated series")),
    responses((status = 204, description = "Report success")),
    tag = "ferrofin"
)]
async fn post_updated_series(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    Query(query): Query<SeriesUpdatedQuery>,
) -> Result<axum::http::StatusCode, ApiError> {
    let paths = if let Some(tvdb_id) = query.tvdb_id.as_deref() {
        paths_by_provider_id(
            &state,
            BaseItemKind::Series,
            MetadataProvider::Tvdb,
            tvdb_id,
        )
        .await?
    } else {
        let items = state
            .library
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Series],
                ..InternalItemsQuery::default()
            })
            .await?;
        items.into_iter().filter_map(|i| i.path).collect()
    };
    report_paths(&state, paths).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// `POST /Library/Movies/Added` / `Updated` — report changed movie files.
///
/// Port of `LibraryController.PostUpdatedMovies`: reports the path of every
/// `Movie` matching `imdbId` (preferred), else `tmdbId`. With neither supplied
/// no movies match (C# assigns an empty list), so nothing is reported. Always
/// `204`.
#[utoipa::path(
    post,
    path = "/Library/Movies/Updated",
    params(
        ("tmdbId" = Option<String>, Query, description = "The TMDb id of the updated movie"),
        ("imdbId" = Option<String>, Query, description = "The IMDb id of the updated movie")
    ),
    responses((status = 204, description = "Report success")),
    tag = "ferrofin"
)]
async fn post_updated_movies(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    Query(query): Query<MoviesUpdatedQuery>,
) -> Result<axum::http::StatusCode, ApiError> {
    // IMDb takes precedence over TMDb, matching the C# `if/else if` chain.
    let selector = query
        .imdb_id
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(|v| (MetadataProvider::Imdb, v))
        .or_else(|| {
            query
                .tmdb_id
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| (MetadataProvider::Tmdb, v))
        });

    if let Some((provider, value)) = selector {
        let paths = paths_by_provider_id(&state, BaseItemKind::Movie, provider, value).await?;
        report_paths(&state, paths).await?;
    }
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// `POST /Library/Media/Updated` — report a batch of changed media paths.
///
/// Port of `LibraryController.PostUpdatedMedia`: reports each `Path` in the
/// request body. C# throws `ArgumentException` (mapped to `400`) on a null path;
/// here a missing/empty path in an entry is a [`ApiError::BadRequest`]. Always
/// `204` on success.
#[utoipa::path(
    post,
    path = "/Library/Media/Updated",
    request_body = (),
    responses(
        (status = 204, description = "Report success"),
        (status = 400, description = "An update entry has no path")
    ),
    tag = "ferrofin"
)]
async fn post_updated_media(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    JsonBody(dto): JsonBody<MediaUpdateInfoDto>,
) -> Result<axum::http::StatusCode, ApiError> {
    // Reported one at a time, in order, as the C# `foreach` does — NOT collected
    // and then dispatched. The C# throws from inside the loop
    // (`item.Path ?? throw new ArgumentException(...)`, and
    // `ReportFileSystemChanged`'s own `ArgumentException.ThrowIfNullOrEmpty` for
    // the empty string, both mapped to 400 by
    // `Jellyfin.Api/Middleware/ExceptionMiddleware.cs:127`), so the entries
    // BEFORE a bad one have already been reported when the 400 goes out.
    // Validating the whole batch up front would be atomic where Jellyfin is not.
    for update in dto.updates {
        let path = update
            .path
            .filter(|p| !p.is_empty())
            .ok_or_else(|| ServiceError::invalid_input("Item path can't be null."))?;
        let _ = update.update_type; // Accepted for parity; the monitor ignores it.
        state.library_monitor.report_webhook_change(&path).await?;
    }
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/Items/{itemId}/ThemeSongs", get(get_theme_songs))
        .route("/Items/{itemId}/ThemeVideos", get(get_theme_videos))
        .route("/Items/{itemId}/ThemeMedia", get(get_theme_media))
        .route("/Items/{itemId}/File", get(get_file))
        // A Jellyfin 12.1 operation outside the 10.11.8 contract, so it has no
        // `REAL_ROUTES` row; `contract_superset` probes it against the 12.1 spec.
        .route("/Items/{itemId}/Collections", get(get_item_collections))
        .route("/Library/Refresh", post(refresh_library))
        .route("/Library/MediaFolders", get(get_media_folders))
        .route("/Library/PhysicalPaths", get(get_physical_paths))
        .route("/Libraries/AvailableOptions", get(get_available_options))
        .route("/Library/Series/Added", post(post_updated_series))
        .route("/Library/Series/Updated", post(post_updated_series))
        .route("/Library/Movies/Added", post(post_updated_movies))
        .route("/Library/Movies/Updated", post(post_updated_movies))
        .route("/Library/Media/Updated", post(post_updated_media))
}
crate::query::query_parameters! {
    ThemeMediaQuery {
        "sortBy" => ',',
        "sortOrder" => ',',
    } => [("get", "/Items/{itemId}/ThemeSongs"), ("get", "/Items/{itemId}/ThemeVideos"), ("get", "/Items/{itemId}/ThemeMedia")];
    ItemCollectionsQuery {
        "fields" => ',',
    } => [("get", "/Items/{itemId}/Collections")];
    MediaFoldersQuery {} => [("get", "/Library/MediaFolders")];
    AvailableOptionsQuery {} => [("get", "/Libraries/AvailableOptions")];
    SeriesUpdatedQuery {} => [("post", "/Library/Series/Updated")];
    MoviesUpdatedQuery {} => [("post", "/Library/Movies/Updated")];
}
