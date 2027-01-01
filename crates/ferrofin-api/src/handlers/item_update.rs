//! `ItemUpdateController` / `ItemRefreshController` — item writes.
//!
//! Ports the portable item-write surface:
//!
//! - `POST /Items/{itemId}` — applies an edited `BaseItemDto` onto the stored
//!   item row and persists it.
//! - `POST /Items/{itemId}/ContentType` — sets (or clears) the configured
//!   content-type override for the item's folder in the server configuration.
//! - `POST /Items/{itemId}/Refresh` — queues a metadata/image refresh for the
//!   item at high priority: a folder's refresh is a scan of its subtree, a
//!   file item's a scan of its own path, both with the request's options; an
//!   item with no file of its own refreshes through the provider manager.
//! - `GET /Items/{itemId}/MetadataEditor` — the reference data (parental ratings,
//!   countries, cultures, external-id descriptors, content-type options) a client
//!   needs to render the item's metadata editor.
//!
//! The edit is applied to the addressed row, its `LockedFields` and external
//! ids, then cascaded as the C# `UpdateItem` does: a series' name, rating and
//! tag edits onto its seasons and their episodes, a season's onto its
//! episodes, an album's onto its tracks (each child's own `LockedFields`
//! honoured, and a changed rating only onto the children that followed the
//! old one), and a change of `LockData` onto every descendant of a folder.
//! The item, and then each child, is read and saved under its metadata lock,
//! so a refresh saving it at the same time neither loses the edit nor has its
//! own save lost.
//!
//! The item's people (`request.People`) are written first, through
//! [`LibraryManager::update_people`](ferrofin_traits::library::LibraryManager::update_people),
//! so the metadata savers that follow read them.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use ferrofin_db::entities::base_items::{BaseItemEntity, PeopleEntity};
use ferrofin_model::data::{BaseItemKind, CollectionType, PersonKind};
use ferrofin_model::dto::{DayOfWeek, MetadataEditorInfo, NameGuidPair, NameValuePair};
use ferrofin_model::entities::{MetadataField, SeriesStatus, Video3DFormat};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::page_rules::{HiddenDetails, belongs_to, hidden_title};
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
use ferrofin_util::finite::finite_or_none;
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;

use serde::Deserialize;
use uuid::Uuid;

use crate::auth::RequireAdmin;
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{DotnetGuid, JsonBody, Path, Query};
use crate::state::AppState;

/// `POST /Items/{itemId}` — applies an edited item and persists it.
///
/// Port of `ItemUpdateController.UpdateItem`. A nil id is a `400`
/// (`GetItemById(Guid.Empty)` throws `ArgumentException`), a missing item a
/// `404`; on success the row is saved and the handler returns `204`.
#[utoipa::path(
    post,
    path = "/Items/{itemId}",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 204, description = "Item updated"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
pub(crate) async fn update_item(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    JsonBody(mut request): JsonBody<Box<UpdateItemRequest>>,
) -> Result<StatusCode, ApiError> {
    if item_id.is_nil() {
        return Err(ServiceError::invalid_input("Guid can't be empty").into());
    }
    // Upstream edits the cached item a running refresh also holds, so that
    // refresh's save carries the edit. Here each loads its own row: wait out
    // the save of the provider manager's refresh of this item (never its
    // fetches) and the library scan's save of it, and keep them out until the
    // edit is written.
    let metadata = state.providers.lock_item_metadata(item_id).await;
    let mut item = state
        .library
        .get_item_by_id_for_user(item_id, auth.user.as_deref())
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    // `var isLockedChanged = item.IsLocked != (request.LockData ?? false)`.
    let lock_changed = item.is_locked != request.lock_data.unwrap_or(false);
    let current_tags = split_list(item.tags.as_deref());
    // `displayOrderChanged`: only a series, compared `OrdinalIgnoreCase` with
    // null as empty (`ItemUpdateController.cs:86-90`).
    let is_series = BaseItemKind::from_stored_type_name(&item.type_) == Some(BaseItemKind::Series);
    let series_display_order_changed = is_series
        && !equals_ordinal_ignore_case(
            stored_display_order(&item).as_deref().unwrap_or_default(),
            request.display_order.as_deref().unwrap_or_default(),
        );
    // `previousOfficialRating` / `previousCustomRating` (v12.4
    // `ItemUpdateController.cs:295-296`): the cascade moves only the children
    // that followed the item's rating before the edit.
    let previous_ratings = Ratings::of(&item);
    // A series' `Status` must parse (`GetSeriesStatus`, only in the series
    // branch), checked before anything is written. Upstream's throw comes
    // after `UpdatePeople` and the series' cascade, leaving the cast, the
    // seasons and the episodes written; here nothing is.
    if is_series {
        parse_series_status(request.status.as_deref()).map_err(ServiceError::InvalidInput)?;
    }
    // `item.IsLocked = request.LockData ?? false` (`ItemUpdateController.cs:
    // 422`) — exactly, inside `apply_update`. Editing a field never locks the
    // row: the scan merges onto the stored row and honours `LockedFields`,
    // so an unlocked edit survives a rescan that runs no provider.
    if let Some(page_rules) = &state.page_rules {
        // An extra is hidden with the film it is of.
        let owner = match belongs_to(&item) {
            Some(owner) => state.library.get_item_by_id(owner).await?,
            None => None,
        };
        let hidden = page_rules.hidden_from_anyone(&item, owner.as_ref());
        keep_hidden(&mut request, &item, hidden);
    }
    apply_update(&mut item, &request, &*state.localization);
    let people: Option<Vec<PeopleEntity>> = request
        .people
        .as_ref()
        .map(|people| people.iter().filter_map(PersonRequest::entity).collect());
    // Checked before anything is written, so that no part of the edit is stored.
    let too_long = state.library.texts_too_long(
        &item,
        people.as_deref().unwrap_or_default(),
        request
            .provider_ids
            .as_ref()
            .map_or(&[], |ProviderIdPairs(pairs)| pairs.as_slice()),
    );
    if !too_long.is_empty() {
        let fields = too_long.join(", ");
        return Err(ApiError::BadRequest(format!(
            "too long for the database to store: {fields}"
        )));
    }
    // "Do this first so that metadata savers can pull the updates from the
    // database" (`ItemUpdateController.cs:93-103`).
    if let Some(people) = &people {
        state.library.update_people(&item, people).await?;
    }
    state
        .library
        .update_items(std::slice::from_ref(&item), None)
        .await?;
    // External ids live in their own table (`BaseItemProviders`), so they are a
    // second write rather than a column on the row. C# `SetProviderIds` ASSIGNS
    // the dictionary, which is why this replaces the set instead of merging into
    // it; the manager drops, trims and renames the pairs as `TrySetProviderId` does.
    if let Some(ProviderIdPairs(pairs)) = &request.provider_ids {
        state
            .library
            .update_item_provider_ids(item_id, pairs)
            .await?;
    }
    // `if (request.LockedFields is not null) item.LockedFields =
    // request.LockedFields;` — its own table too (`BaseItemMetadataFields`);
    // an absent key leaves the stored set alone.
    if let Some(fields) = &request.locked_fields {
        state
            .library
            .update_item_locked_fields(item_id, fields)
            .await?;
    }
    // `item.UpdateToRepositoryAsync(MetadataEdit)` (`ItemUpdateController.cs:
    // 107-109`): the savers, then `UpdateImagesAsync` measures every image and
    // drops one whose file is gone, and a video's local versions take the
    // measured rows. Under the lock, and so before the cascade (upstream
    // cascades before this save): until the savers have written, a box set's
    // or playlist's file says what it said before the edit, and a refresh
    // that merged it now would undo the edit.
    let saved = state
        .providers
        .update_to_repository(
            item_id,
            ferrofin_traits::providers::ItemUpdateType::MetadataEdit,
        )
        .await;
    // For a scan that read the item's file before it was written.
    state.library.item_edited(item_id);
    // The item's own writes are done; the cascade takes each child's lock. It
    // follows a failed save too, as it comes before that upstream: the row is
    // stored by now, so a retried edit would find no changed rating to pass on.
    drop(metadata);
    cascade_to_children(&state, &item, &previous_ratings, &request, &current_tags).await?;
    saved?;
    // `if (isLockedChanged && item.IsFolder)`: every descendant takes the
    // new lock (`:111-120`).
    if lock_changed && item.is_folder {
        for child in recursive_children(&state, item_id).await? {
            if let Ok(id) = Uuid::parse_str(&child.id) {
                rewrite_child(&state, id, |child, _| child.is_locked = item.is_locked).await?;
            }
        }
    }
    // `if (displayOrderChanged) QueueRefresh(series, FullRefresh/FullRefresh,
    // ReplaceAllMetadata, High)` (`:122-133`): the episodes are renumbered under
    // the new order. Last, as upstream queues it: the refresh reads the files
    // the savers wrote and finds the episodes already locked.
    if series_display_order_changed {
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            image_refresh_mode: MetadataRefreshMode::FullRefresh,
            replace_all_metadata: true,
            ..MetadataRefreshOptions::default()
        };
        state.library.queue_item_refresh(&item, &options).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The editable subset of a `BaseItemDto` the metadata editor `POST`s.
///
/// jellyfin-web's editor sends the whole item, but only these fields are applied;
/// modelling just them (unknown fields are ignored) keeps the write path focused.
/// Crucially, its number inputs serialize as **strings** (`"ProductionYear": "2010"`)
/// and cleared dates as `""`, which Jellyfin's C# binder coerces but strict serde
/// rejects. The shared request binder applies Jellyfin's numeric rules; nullable
/// value markers distinguish cleared values from empty strings.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct UpdateItemRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    forced_sort_name: Option<String>,
    #[serde(default)]
    original_title: Option<String>,
    #[serde(default)]
    original_language: Option<String>,
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    critic_rating: Option<f32>,
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    community_rating: Option<f32>,
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    index_number: Option<i32>,
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    parent_index_number: Option<i32>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    genres: Option<Vec<String>>,
    #[serde(default)]
    taglines: Option<Vec<String>>,
    #[serde(default)]
    studios: Option<Vec<NameGuidPair>>,
    #[serde(default, with = "ferrofin_model::json::datetime::option")]
    date_created: Option<DateTime<Utc>>,
    #[serde(default)]
    series_name: Option<String>,
    #[serde(default, with = "ferrofin_model::json::datetime::option")]
    end_date: Option<DateTime<Utc>>,
    #[serde(default, with = "ferrofin_model::json::datetime::option")]
    premiere_date: Option<DateTime<Utc>>,
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    production_year: Option<i32>,
    #[serde(default)]
    official_rating: Option<String>,
    #[serde(default)]
    custom_rating: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    production_locations: Option<Vec<String>>,
    #[serde(default)]
    preferred_metadata_country_code: Option<String>,
    #[serde(default)]
    preferred_metadata_language: Option<String>,
    #[serde(default)]
    #[serde(deserialize_with = "ferrofin_model::json::value::nullable")]
    lock_data: Option<bool>,
    /// The fields locked against provider updates. An absent key leaves the
    /// stored set alone (`if (request.LockedFields is not null)`).
    #[serde(default, deserialize_with = "opt_metadata_fields")]
    locked_fields: Option<Vec<i32>>,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    artist_items: Option<Vec<NameGuidPair>>,
    #[serde(default)]
    album_artists: Option<Vec<NameGuidPair>>,
    /// The item's external ids. C# assigns the whole dictionary
    /// (`item.SetProviderIds(request.ProviderIds)`), so a key the client
    /// dropped is REMOVED, not merged — and each pair is trimmed and dropped
    /// when blank or invalid for its provider (`ItemUpdateController.UpdateItem`,
    /// v12.4 lines 435-438).
    ///
    /// An ABSENT or null key leaves the stored ids alone
    /// (`if (request.ProviderIds is not null)`).
    #[serde(default)]
    provider_ids: Option<ProviderIdPairs>,
    /// `IHasDisplayOrder.DisplayOrder` — a series' episode ordering, a box
    /// set's member ordering — assigned as sent, a null clearing it.
    #[serde(default)]
    display_order: Option<String>,
    /// `IHasAspectRatio.AspectRatio` — a video's display aspect ratio (the
    /// editor's "Original aspect ratio") — assigned as sent, a null clearing it.
    #[serde(default)]
    aspect_ratio: Option<String>,
    /// The item's cast and crew, replacing its credits when present.
    #[serde(default)]
    people: Option<Vec<PersonRequest>>,
    /// `Series.Status` as sent; read by [`parse_series_status`] on a series
    /// only, as upstream reads it.
    #[serde(default)]
    status: Option<String>,
    /// `Series.AirDays`: with [`Self::air_time`], written only when present.
    #[serde(default)]
    air_days: Option<Vec<DayOfWeek>>,
    /// `Series.AirTime`, written with the air days.
    #[serde(default)]
    air_time: Option<String>,
    /// `Episode.AirsBeforeSeasonNumber` — a special's placement.
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    airs_before_season_number: Option<i32>,
    /// `Episode.AirsAfterSeasonNumber`.
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    airs_after_season_number: Option<i32>,
    /// `Episode.AirsBeforeEpisodeNumber`.
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    airs_before_episode_number: Option<i32>,
    /// `Video.Video3DFormat`, a null or the editor's blank option (`""`)
    /// clearing it.
    #[serde(
        default,
        rename = "Video3DFormat",
        deserialize_with = "ferrofin_model::json::value::nullable"
    )]
    video3d_format: Option<Video3DFormat>,
    /// A Live TV channel's `Height`, written only when present.
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    height: Option<i32>,
    /// A series' `RunTimeTicks` (a file's comes from its probe).
    #[serde(default, deserialize_with = "ferrofin_model::json::value::nullable")]
    run_time_ticks: Option<i64>,
}

/// `BaseItemDto.ProviderIds` as C# binds its `Dictionary<string, string>`:
/// the pairs in document order, which decides the value `SetProviderIds`
/// keeps of two spellings of one name (the later), and a null value left out,
/// as `TrySetProviderId` skips it.
#[derive(Debug)]
pub(crate) struct ProviderIdPairs(Vec<(String, String)>);

impl<'de> Deserialize<'de> for ProviderIdPairs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Pairs;
        impl<'de> serde::de::Visitor<'de> for Pairs {
            type Value = ProviderIdPairs;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("an object of provider ids")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<ProviderIdPairs, A::Error> {
                let mut pairs = Vec::new();
                while let Some((name, value)) = map.next_entry::<String, Option<String>>()? {
                    pairs.extend(value.map(|value| (name, value)));
                }
                Ok(ProviderIdPairs(pairs))
            }
        }
        deserializer.deserialize_map(Pairs)
    }
}

/// One `BaseItemPerson` of the request: what `UpdateItem` keeps of it
/// (`new PersonInfo { Name, Role, Type }`). An absent `Type` is
/// `PersonKind.Unknown`, the C# default; a null one is a 400, as the enum is
/// not nullable.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PersonRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(
        default,
        rename = "Type",
        deserialize_with = "ferrofin_model::json::value::non_nullable"
    )]
    kind: Option<PersonKind>,
}

impl PersonRequest {
    /// The credit to write; a person with no name is none. (Upstream's
    /// `UpdatePeople` trims the name and fails the request on a null one;
    /// dropping the entry keeps the rest of the edit.)
    fn entity(&self) -> Option<PeopleEntity> {
        let name = self
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())?;
        Some(PeopleEntity {
            id: ferrofin_db::store::guid_to_db(Uuid::new_v4()),
            name: name.to_owned(),
            person_type: Some(
                self.kind
                    .unwrap_or(PersonKind::Unknown)
                    .json_name()
                    .into_owned(),
            ),
            role: self.role.clone(),
            primary_image_url: None,
            image_from_plugin: false,
            provider_ids: Vec::new(),
            sort_order: None,
        })
    }
}

/// `GetSeriesStatus`: null or `""` is no status (`string.IsNullOrEmpty`),
/// else a member name ignoring case and surrounding whitespace, or its
/// number, 0–2 only (`Enum.Parse<SeriesStatus>(…, true)` also takes any
/// integer and comma lists, meaningless here).
///
/// # Errors
///
/// Any other value. For a name that is no member, or a value that is
/// whitespace alone, upstream's `Enum.Parse` throws `ArgumentException`,
/// which `ExceptionMiddleware` answers 400, as the handler does.
fn parse_series_status(value: Option<&str>) -> Result<Option<SeriesStatus>, String> {
    let Some(value) = value.filter(|value| !value.is_empty()).map(str::trim) else {
        return Ok(None);
    };
    [
        ("Continuing", "0", SeriesStatus::Continuing),
        ("Ended", "1", SeriesStatus::Ended),
        ("Unreleased", "2", SeriesStatus::Unreleased),
    ]
    .into_iter()
    .find(|(name, number, _)| value.eq_ignore_ascii_case(name) || value == *number)
    .map(|(_, _, status)| Some(status))
    .ok_or_else(|| format!("'{value}' is no SeriesStatus"))
}

/// Deserializes `LockedFields` the way `JsonStringEnumConverter` reads an
/// enum, into the stored `MetadataField` values (`MetadataField.cs`: `Cast`
/// = 0 … `OfficialRating` = 8): a member name (case-insensitively), an
/// integer, or an integer in a string. Like a C# enum, an integer names a
/// value even when no member has it; it is stored as sent and skipped on
/// read.
///
/// # Errors
///
/// Fails on a string that is neither a member name nor an integer.
fn opt_metadata_fields<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<i32>>, D::Error> {
    Option::<Vec<MetadataField>>::deserialize(d).map(|fields| {
        fields.map(|values| values.into_iter().map(MetadataField::json_value).collect())
    })
}

/// Puts the stored text of `item` back into `request` where that has only what
/// is shown instead of a `hidden` one. An editor loads an item and posts all of
/// it back, and may load it for a user it is hidden from. Whoever saves: a
/// tool reads with a user's id and saves with an API key.
fn keep_hidden(request: &mut UpdateItemRequest, item: &BaseItemEntity, hidden: HiddenDetails) {
    let keep = |posted: &mut Option<String>, stored: &Option<String>| {
        if non_blank(posted.as_deref()).is_none() {
            posted.clone_from(stored);
        }
    };
    if hidden.title {
        if request.name.as_deref() == Some(&hidden_title(item)) {
            request.name.clone_from(&item.name);
        }
        keep(&mut request.original_title, &item.original_title);
        keep(&mut request.forced_sort_name, &item.forced_sort_name);
    }
    if hidden.description {
        keep(&mut request.overview, &item.overview);
        // An absent list changes nothing.
        if let Some(taglines) = &mut request.taglines
            && taglines.iter().all(|line| line.trim().is_empty())
        {
            *taglines = item.tagline.iter().cloned().collect();
        }
    }
    if hidden.cast && request.people.as_ref().is_some_and(Vec::is_empty) {
        // As an absent list, which changes nothing.
        request.people = None;
    }
}

/// Applies the editable fields of `request` onto `item`. Mirrors the scalar and
/// collection assignments of C# `ItemUpdateController.UpdateItem`; the
/// series/season/album child cascades are [`cascade_to_children`].
fn apply_update(
    item: &mut BaseItemEntity,
    request: &UpdateItemRequest,
    localization: &dyn ferrofin_traits::localization::LocalizationManager,
) {
    item.name.clone_from(&request.name);
    item.forced_sort_name.clone_from(&request.forced_sort_name);
    item.original_title = non_blank(request.original_title.as_deref());
    // `item.OriginalLanguage = string.IsNullOrWhiteSpace(request.OriginalLanguage)
    // ? null : request.OriginalLanguage` (`ItemUpdateController.cs:245`): the
    // value is NOT trimmed, an absent member clears it, and the assignment
    // runs the `BaseItem.OriginalLanguage` setter (`"fra"` is stored `"fr"`).
    item.original_language = request
        .original_language
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            ferrofin_traits::localization::normalize_original_language(Some(localization), value)
        });
    // The `BaseItem` setters run `FiniteOrNull` (`ItemUpdateController.cs`
    // v12.4 :247-249): the binder reads `"NaN"` and `"Infinity"`, and the
    // item keeps no rating for them.
    item.critic_rating = finite_or_none(request.critic_rating).map(f64::from);
    item.community_rating = finite_or_none(request.community_rating).map(f64::from);
    item.index_number = request.index_number.map(i64::from);
    item.parent_index_number = request.parent_index_number.map(i64::from);
    item.overview.clone_from(&request.overview);

    if let Some(genres) = &request.genres {
        item.genres = Some(distinct_ordinal_ignore_case(genres.iter().cloned()).join("|"));
    }
    if let Some(taglines) = &request.taglines {
        item.tagline = taglines.first().cloned();
    }
    if let Some(studios) = &request.studios {
        let names: Vec<String> = studios
            .iter()
            .filter_map(|s| s.name.clone())
            .collect::<Vec<_>>();
        item.studios = Some(distinct_ordinal_ignore_case(names).join("|"));
    }
    if let Some(created) = request.date_created {
        item.date_created = Some(created);
    }
    let kind = BaseItemKind::from_stored_type_name(&item.type_);
    // `if (request.SeriesName is not null && item is IHasSeries)` (`:286-289`).
    if let Some(series_name) = &request.series_name
        && has_series(kind)
    {
        item.series_name = Some(series_name.clone());
    }

    item.end_date = request.end_date;
    item.premiere_date = request.premiere_date;
    item.production_year = request.production_year.map(i64::from);
    item.official_rating = non_blank(request.official_rating.as_deref());
    item.custom_rating.clone_from(&request.custom_rating);

    if let Some(tags) = &request.tags {
        item.tags = Some(trimmed_distinct(tags).join("|"));
    }
    if let Some(locations) = &request.production_locations {
        // `Distinct(OrdinalIgnoreCase)` here (`ItemUpdateController.cs:404-407`), then the
        // mapper drops the blank ones as it saves (`BaseItemMapper.cs:332`).
        item.production_locations = Some(
            distinct_ordinal_ignore_case(
                locations.iter().filter(|p| !p.trim().is_empty()).cloned(),
            )
            .join("|"),
        );
    }

    item.preferred_metadata_country_code
        .clone_from(&request.preferred_metadata_country_code);
    item.preferred_metadata_language
        .clone_from(&request.preferred_metadata_language);
    item.is_locked = request.lock_data.unwrap_or(false);

    // `if (item is IHasDisplayOrder hasDisplayOrder) hasDisplayOrder.DisplayOrder
    // = request.DisplayOrder` (`ItemUpdateController.cs:412-415`): kept in the
    // row's `Data`, where the series and the box set read it from.
    if matches!(kind, Some(BaseItemKind::Series | BaseItemKind::BoxSet)) {
        set_data_string(item, "DisplayOrder", request.display_order.as_deref());
    }
    apply_kind_fields(item, request);

    // `case Audio song: song.Album = request.Album` and the `MusicVideo` case
    // (`:461-467`): only there, and an absent member clears it.
    if has_album(kind) {
        item.album.clone_from(&request.album);
    }
    // `item is IHasArtist` (`:453-459`).
    if let Some(artist_items) = &request.artist_items
        && has_artist(kind)
    {
        let names: Vec<String> = artist_items
            .iter()
            .filter_map(|a| a.name.clone())
            .collect::<Vec<_>>();
        item.artists = Some(trimmed_distinct(&names).join("|"));
    }
    // `item is IHasAlbumArtist` (`:445-451`).
    if let Some(album_artists) = &request.album_artists
        && has_album_artist(kind)
    {
        let names: Vec<String> = album_artists
            .iter()
            .filter_map(|a| a.name.clone())
            .collect::<Vec<_>>();
        item.album_artists = Some(trimmed_distinct(&names).join("|"));
    }
}

/// An `IHasSeries` at `v12.4`: `AudioBook`, `Book`, `Episode`, `Season`
/// (gl-1619).
fn has_series(kind: Option<BaseItemKind>) -> bool {
    matches!(
        kind,
        Some(
            BaseItemKind::AudioBook
                | BaseItemKind::Book
                | BaseItemKind::Episode
                | BaseItemKind::Season
        )
    )
}

/// An `IHasArtist`: `Audio`, `AudioBook` (a subclass of `Audio`), `MusicAlbum`,
/// `MusicVideo`.
fn has_artist(kind: Option<BaseItemKind>) -> bool {
    matches!(
        kind,
        Some(
            BaseItemKind::Audio
                | BaseItemKind::AudioBook
                | BaseItemKind::MusicAlbum
                | BaseItemKind::MusicVideo
        )
    )
}

/// An `IHasAlbumArtist`: `Audio` (and `AudioBook`), `MusicAlbum`.
fn has_album_artist(kind: Option<BaseItemKind>) -> bool {
    matches!(
        kind,
        Some(BaseItemKind::Audio | BaseItemKind::AudioBook | BaseItemKind::MusicAlbum)
    )
}

/// The kinds the editor's `Album` switch names: `Audio` (and `AudioBook`) and
/// `MusicVideo`.
fn has_album(kind: Option<BaseItemKind>) -> bool {
    matches!(
        kind,
        Some(BaseItemKind::Audio | BaseItemKind::AudioBook | BaseItemKind::MusicVideo)
    )
}

/// The fields `UpdateItem` writes only on some kinds: a video's aspect ratio
/// and 3D format, an episode's special placement, a series' runtime, status
/// and air schedule, a Live TV channel's height.
fn apply_kind_fields(item: &mut BaseItemEntity, request: &UpdateItemRequest) {
    // `if (item is IHasAspectRatio hasAspectRatio) hasAspectRatio.AspectRatio =
    // request.AspectRatio` (`ItemUpdateController.cs:417-420`): `Video` and its
    // subclasses, kept in `Data` beside the disc format.
    if super::videos::is_video(item) {
        set_data_string(item, "AspectRatio", request.aspect_ratio.as_deref());
        // `video.Video3DFormat = request.Video3DFormat` (`:440-443`).
        set_data_value(
            item,
            "Video3DFormat",
            request
                .video3d_format
                .and_then(|format| serde_json::to_value(format).ok()),
        );
    }
    let kind = BaseItemKind::from_stored_type_name(&item.type_);
    match kind {
        // `episode.AirsAfterSeasonNumber = …` (`:259-264`), kept in `Data`
        // compactly, where the `AiredDuringSeason` filter matches them.
        Some(BaseItemKind::Episode) => {
            for (key, value) in [
                ("AirsAfterSeasonNumber", request.airs_after_season_number),
                (
                    "AirsBeforeEpisodeNumber",
                    request.airs_before_episode_number,
                ),
                ("AirsBeforeSeasonNumber", request.airs_before_season_number),
            ] {
                set_data_value(item, key, value.map(serde_json::Value::from));
            }
        }
        // "Only allow this for series. Runtimes for media comes from
        // ffprobe" (`:429-433`); then `series.Status`, and the air days and
        // time when the days are sent (`:469-477`).
        Some(BaseItemKind::Series) => {
            item.run_time_ticks = request.run_time_ticks;
            set_data_value(
                item,
                "Status",
                // Validated in `update_item` before anything was written.
                parse_series_status(request.status.as_deref())
                    .ok()
                    .flatten()
                    .and_then(|status| serde_json::to_value(status).ok()),
            );
            if let Some(days) = &request.air_days {
                set_data_value(item, "AirDays", serde_json::to_value(days).ok());
                set_data_string(item, "AirTime", request.air_time.as_deref());
            }
        }
        // `if (request.Height is not null && item is LiveTvChannel channel)`.
        Some(BaseItemKind::LiveTvChannel | BaseItemKind::TvChannel) => {
            if let Some(height) = request.height {
                item.height = Some(i64::from(height));
            }
        }
        _ => {}
    }
}

/// The `DisplayOrder` kept in the row's `Data`, if any.
fn stored_display_order(item: &BaseItemEntity) -> Option<String> {
    item.data
        .as_deref()
        .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .and_then(|data| {
            data.get("DisplayOrder")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
}

/// Stores `value` under `key` in the row's `Data`; `None` removes it.
fn set_data_string(item: &mut BaseItemEntity, key: &str, value: Option<&str>) {
    set_data_value(item, key, value.map(serde_json::Value::from));
}

/// Stores `value` under `key` in the row's `Data`, serialized compactly
/// (`"Key":value`); `None` removes it.
fn set_data_value(item: &mut BaseItemEntity, key: &str, value: Option<serde_json::Value>) {
    let mut data: serde_json::Map<String, serde_json::Value> = item
        .data
        .as_deref()
        .and_then(|data| serde_json::from_str(data).ok())
        .unwrap_or_default();
    match value {
        Some(value) => {
            data.insert(key.to_owned(), value);
        }
        None => {
            data.remove(key);
        }
    }
    item.data = (!data.is_empty()).then(|| serde_json::Value::Object(data).to_string());
}

/// `Folder.GetRecursiveChildren()` (`Folder.cs:1627-1682`): every physical
/// descendant, plus the folder's own linked children (a box set's or
/// playlist's members) — `AddChildrenToList(includeLinkedChildren: true)`
/// includes those for the first folder only, and does not descend into them.
async fn recursive_children(
    state: &AppState,
    folder: Uuid,
) -> Result<Vec<BaseItemEntity>, ApiError> {
    let mut all = state
        .library
        .get_item_list(&InternalItemsQuery {
            ancestor_ids: vec![folder],
            recursive: true,
            drive_from_parent_subtree: true,
            ..InternalItemsQuery::default()
        })
        .await?;
    // A non-recursive, non-physical `parent_id` browse merges the folder's
    // `LinkedChildren` into its direct children.
    let direct = state
        .library
        .get_item_list(&InternalItemsQuery {
            parent_id: folder,
            ..InternalItemsQuery::default()
        })
        .await?;
    for child in direct {
        if !all
            .iter()
            .any(|known| known.id.eq_ignore_ascii_case(&child.id))
        {
            all.push(child);
        }
    }
    Ok(all)
}

/// The values of a `|`-joined tag column, as upstream's `Tags` getter reads
/// them (`BaseItemMapper.cs:148`): none for a blank column, else every
/// segment, an empty one included, so a removed blank tag cascades too.
fn split_list(value: Option<&str>) -> Vec<String> {
    match value {
        Some(value) if !value.trim().is_empty() => {
            value.split('|').map(ToOwned::to_owned).collect()
        }
        _ => Vec::new(),
    }
}

/// `a.Except(b)` — ordinal, and distinct like every LINQ set operator.
fn except(a: &[String], b: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in a {
        if !b.contains(value) && !out.contains(value) {
            out.push(value.clone());
        }
    }
    out
}

/// The tag edit the cascade applies to each child: which tags the request
/// added to the item and which it removed. No `Tags` in the request changes
/// nothing (`removedTags = []; addedTags = []`).
struct TagEdit {
    /// `newTags.Except(currentTags)`.
    added: Vec<String>,
    /// `currentTags.Except(newTags)`.
    removed: Vec<String>,
}

impl TagEdit {
    fn of(current: &[String], request: &UpdateItemRequest) -> Self {
        let Some(tags) = &request.tags else {
            return Self {
                added: Vec::new(),
                removed: Vec::new(),
            };
        };
        // `request.Tags.Select(t => t.Trim()).Distinct(OrdinalIgnoreCase)`,
        // as the item's own column stores it.
        let new = trimmed_distinct(tags);
        Self {
            added: except(&new, current),
            removed: except(current, &new),
        }
    }

    /// `child.Tags.Concat(addedTags).Except(removedTags)
    /// .Distinct(StringComparer.OrdinalIgnoreCase)`.
    fn apply(&self, child: &mut BaseItemEntity) {
        let mut tags = split_list(child.tags.as_deref());
        tags.extend(self.added.iter().cloned());
        let kept = except(&tags, &self.removed);
        let joined = distinct_ordinal_ignore_case(kept).join("|");
        child.tags = (!joined.is_empty() || child.tags.is_some()).then_some(joined);
    }
}

/// The children an edit cascades onto: `Children.OfType<kind>()` (a direct,
/// physical child of `parent`), or every direct child when `kind` is `None`.
async fn children_of(
    state: &AppState,
    parent: Uuid,
    kind: Option<BaseItemKind>,
) -> Result<Vec<BaseItemEntity>, ApiError> {
    Ok(state
        .library
        .get_item_list(&InternalItemsQuery {
            parent_id: parent,
            physical_children_only: true,
            include_item_types: kind.into_iter().collect(),
            ..InternalItemsQuery::default()
        })
        .await?)
}

/// A season's episodes for the cascade. Upstream walks `season.Children`,
/// its `ParentId` children, which misses the episodes of a virtual season:
/// they are stored under the series (`CreateSeasonsAsync` links them by
/// `SeasonId` only). ACCEPTED DIVERGENCE (don't-port-bugs): they are reached
/// here by ancestry, so a season's rating and tag edits reach every episode
/// it lists.
async fn season_episodes_of(
    state: &AppState,
    season: Uuid,
) -> Result<Vec<BaseItemEntity>, ApiError> {
    Ok(state
        .library
        .get_item_list(&InternalItemsQuery {
            ancestor_ids: vec![season],
            include_item_types: vec![BaseItemKind::Episode],
            recursive: true,
            drive_from_parent_subtree: true,
            ..InternalItemsQuery::default()
        })
        .await?)
}

/// An item's `OfficialRating` and `CustomRating`, the pair the cascade
/// passes down.
struct Ratings {
    official: Option<String>,
    custom: Option<String>,
}

impl Ratings {
    fn of(item: &BaseItemEntity) -> Self {
        Self {
            official: item.official_rating.clone(),
            custom: item.custom_rating.clone(),
        }
    }
}

/// `GetPropagatedRating` (v12.4 `ItemUpdateController.cs:489`): when the
/// parent's rating moved from `previous` to `new` (ordinal-ignore-case, null
/// as empty), a child with no rating or with `previous` follows it to `new`;
/// a child with a rating of its own, or any child when the parent's rating
/// did not change, keeps its rating.
fn propagate_rating(child: &mut Option<String>, previous: Option<&str>, new: Option<&str>) {
    let previous = previous.unwrap_or_default();
    if equals_ordinal_ignore_case(previous, new.unwrap_or_default()) {
        return;
    }
    if child
        .as_deref()
        .is_none_or(|rating| rating.is_empty() || equals_ordinal_ignore_case(rating, previous))
    {
        *child = new.map(ToOwned::to_owned);
    }
}

/// The rating and tag half of the cascade on one child, as its parent's
/// ratings moved from `previous` to `new`, skipping a field in the child's
/// own `LockedFields` (v12.4 `ItemUpdateController.cs:317-402`):
/// `OfficialRating` unless locked, `CustomRating` always, the tag edit
/// unless `Tags` is locked.
fn cascade_onto(
    child: &mut BaseItemEntity,
    locked: &[MetadataField],
    previous: &Ratings,
    new: &Ratings,
    tags: &TagEdit,
) {
    if !locked.contains(&MetadataField::OfficialRating) {
        propagate_rating(
            &mut child.official_rating,
            previous.official.as_deref(),
            new.official.as_deref(),
        );
    }
    propagate_rating(
        &mut child.custom_rating,
        previous.custom.as_deref(),
        new.custom.as_deref(),
    );
    if !locked.contains(&MetadataField::Tags) {
        tags.apply(child);
    }
}

/// Port of the child walks in `ItemUpdateController.UpdateItem` (v12.4
/// `ItemUpdateController.cs:317-402`): a `Series` passes its name, rating and
/// tag edits to its seasons, and its name and tag edits to their episodes,
/// which take their season's own rating change; a `Season` its rating and tags
/// to its episodes, a `MusicAlbum` its rating and tags to its children.
/// A rating reaches only the children that followed the item's `previous`
/// one ([`propagate_rating`]). Each child's `LockedFields` shields its
/// `OfficialRating` and `Tags`; `SeriesName` and `CustomRating` are never
/// lock-checked. Each child is saved on its own ([`rewrite_child`]).
async fn cascade_to_children(
    state: &AppState,
    item: &BaseItemEntity,
    previous: &Ratings,
    request: &UpdateItemRequest,
    current_tags: &[String],
) -> Result<(), ApiError> {
    let kind = BaseItemKind::from_stored_type_name(&item.type_);
    if !matches!(
        kind,
        Some(BaseItemKind::Series | BaseItemKind::Season | BaseItemKind::MusicAlbum)
    ) {
        return Ok(());
    }
    let Ok(item_id) = Uuid::parse_str(&item.id) else {
        return Ok(());
    };
    let tags = TagEdit::of(current_tags, request);
    // `request.OfficialRating = string.IsNullOrWhiteSpace(...) ? null : ...`
    // — the same values the item itself took.
    let new = Ratings::of(item);
    let ids = |children: Vec<BaseItemEntity>| {
        children
            .into_iter()
            .filter_map(|child| Uuid::parse_str(&child.id).ok())
    };
    if kind == Some(BaseItemKind::Series) {
        for season_id in ids(children_of(state, item_id, Some(BaseItemKind::Season)).await?) {
            // Episodes follow the season's own change, so a season whose
            // rating stayed (its own, or locked) leaves theirs alone.
            let mut season_change = None;
            rewrite_child(state, season_id, |season, locked| {
                // `season.SeriesName = rseries.Name`.
                season.series_name.clone_from(&item.name);
                let season_previous = Ratings::of(season);
                cascade_onto(season, locked, previous, &new, &tags);
                season_change = Some((season_previous, Ratings::of(season)));
            })
            .await?;
            let Some((season_previous, season_new)) = season_change else {
                continue;
            };
            for episode_id in ids(season_episodes_of(state, season_id).await?) {
                rewrite_child(state, episode_id, |episode, locked| {
                    episode.series_name.clone_from(&item.name);
                    cascade_onto(episode, locked, &season_previous, &season_new, &tags);
                })
                .await?;
            }
        }
        return Ok(());
    }
    // A season's or album's children sit directly under the item.
    let children = if kind == Some(BaseItemKind::Season) {
        season_episodes_of(state, item_id).await?
    } else {
        children_of(state, item_id, None).await?
    };
    for child_id in ids(children) {
        rewrite_child(state, child_id, |child, locked| {
            // `ep.SeasonName = season.Name` (v12.4 `ItemUpdateController.cs:365`).
            if kind == Some(BaseItemKind::Season) {
                child.season_name.clone_from(&item.name);
            }
            cascade_onto(child, locked, previous, &new, &tags);
        })
        .await?;
    }
    Ok(())
}

/// One child's share of an edit's cascade, as upstream's loop sets the child
/// and calls `child.UpdateToRepositoryAsync(MetadataEdit)`: `apply` changes
/// the child's row, given its `LockedFields`, and the row is saved.
///
/// Upstream's child is the cached instance a running refresh of it also
/// holds, so neither write is lost. Here the row is read again and saved
/// under the child's metadata lock
/// ([`ProviderManager::lock_item_metadata`](ferrofin_traits::providers::ProviderManager::lock_item_metadata)),
/// which that refresh and the scan's save hold too. One lock at a time, so
/// two cascades never wait on each other. A child deleted since it was
/// listed is passed over, and `apply` is not called.
async fn rewrite_child(
    state: &AppState,
    id: Uuid,
    apply: impl FnOnce(&mut BaseItemEntity, &[MetadataField]),
) -> Result<(), ApiError> {
    let metadata = state.providers.lock_item_metadata(id).await;
    let Some(mut child) = state.library.get_item_by_id(id).await? else {
        return Ok(());
    };
    let locked = state
        .library
        .get_locked_fields_batch(&[id])
        .await?
        .remove(&id)
        .unwrap_or_default();
    apply(&mut child, &locked);
    state
        .library
        .update_items(std::slice::from_ref(&child), None)
        .await?;
    drop(metadata);
    state
        .providers
        .update_to_repository(id, ferrofin_traits::providers::ItemUpdateType::MetadataEdit)
        .await?;
    Ok(())
}

/// `string.IsNullOrWhiteSpace(x) ? null : x`: the value as sent, untrimmed, or
/// [`None`] when it is blank (`ItemUpdateController.cs:244,296-298`).
fn non_blank(value: Option<&str>) -> Option<String> {
    value
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
}

/// `Distinct(StringComparer.OrdinalIgnoreCase)`: the first of the values .NET's
/// ordinal ignore-case rule holds equal (the simple invariant uppercase, so `Ä`
/// and `ä` are one), in order. Nothing is trimmed or dropped: the editor trims
/// only the tags and the artists, and the mapper drops only blank production
/// locations (gl-1588).
fn distinct_ordinal_ignore_case(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for value in values {
        if !seen.iter().any(|s| equals_ordinal_ignore_case(s, &value)) {
            seen.push(value);
        }
    }
    seen
}

/// `values.Select(v => v.Trim()).Distinct(StringComparer.OrdinalIgnoreCase)`,
/// the editor's tags and artists (`ItemUpdateController.cs:306,449,457`).
fn trimmed_distinct(values: &[String]) -> Vec<String> {
    distinct_ordinal_ignore_case(values.iter().map(|v| v.trim().to_owned()))
}

/// Query parameters for `POST /Items/{itemId}/ContentType`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContentTypeQuery {
    /// The content type to set; absent/blank clears the override.
    #[serde(default)]
    content_type: Option<String>,
}

/// `POST /Items/{itemId}/ContentType` — sets the folder content-type override.
///
/// Port of `ItemUpdateController.UpdateItemContentType`. A nil id is a `400`
/// (`GetItemById(Guid.Empty)` throws `ArgumentException`), a missing item a
/// `404`. Otherwise the server configuration's `ContentTypes` list is saved
/// without the entry for the item's `ContainingFolderPath` (its own folder for
/// a folder, its file's directory for a file), with the new type added under
/// that folder unless it is blank, and the answer is `204`.
#[utoipa::path(
    post,
    path = "/Items/{itemId}/ContentType",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 204, description = "Content type updated"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn update_item_content_type(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<ContentTypeQuery>,
) -> Result<StatusCode, ApiError> {
    if item_id.is_nil() {
        return Err(ServiceError::invalid_input("Guid can't be empty").into());
    }
    // The synchronous action finishes for a client that hangs up.
    crate::handlers::run_detached(async move {
        let item = state
            .library
            .get_item_by_id_for_user(item_id, auth.user.as_deref())
            .await?
            .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
        let folder = state.library.containing_folder_path(&item).await;
        state
            .config
            .edit_configuration(Box::new(|configuration| {
                configuration.content_types =
                    ferrofin_model::content_type_overrides::with_content_type_override(
                        &configuration.content_types,
                        folder.as_deref(),
                        query.content_type.as_deref(),
                    );
                true
            }))
            .await?;
        Ok::<_, ApiError>(StatusCode::NO_CONTENT)
    })
    .await
}

/// Query parameters for `POST /Items/{itemId}/Refresh`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshQuery {
    /// The metadata refresh mode (defaults to `None`).
    #[serde(default)]
    metadata_refresh_mode: Option<RefreshMode>,
    /// The image refresh mode (defaults to `None`).
    #[serde(default)]
    image_refresh_mode: Option<RefreshMode>,
    /// Whether to replace all metadata (only for a full refresh).
    #[serde(default)]
    replace_all_metadata: Option<bool>,
    /// Whether to replace all images (only for a full refresh).
    #[serde(default)]
    replace_all_images: Option<bool>,
    /// Whether to regenerate trickplay images (only for a full refresh).
    #[serde(default)]
    regenerate_trickplay: Option<bool>,
}

/// The wire spelling of the refresh-mode query enum. Mirrors the vendored
/// contract's `MetadataRefreshMode` (PascalCase), mapped onto the service-layer
/// [`MetadataRefreshMode`].
#[derive(Debug, Clone, Copy, serde::Deserialize)]
enum RefreshMode {
    /// Do not refresh.
    None,
    /// Validate only what is present.
    ValidationOnly,
    /// Fetch missing metadata only.
    Default,
    /// Fetch all metadata.
    FullRefresh,
}

impl From<RefreshMode> for MetadataRefreshMode {
    fn from(mode: RefreshMode) -> Self {
        match mode {
            RefreshMode::None => Self::None,
            RefreshMode::ValidationOnly => Self::ValidationOnly,
            RefreshMode::Default => Self::Default,
            RefreshMode::FullRefresh => Self::FullRefresh,
        }
    }
}

/// `POST /Items/{itemId}/Refresh` — queues a metadata/image refresh.
///
/// Port of `ItemRefreshController.RefreshItem`. A missing item is a `404`, the
/// all-zero id a `400` (`GetItemById(Guid.Empty)` throws); on success the
/// refresh is queued at high priority and the handler returns `204`.
#[utoipa::path(
    post,
    path = "/Items/{itemId}/Refresh",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 204, description = "Refresh queued"),
        (status = 400, description = "A nil item id"),
        (status = 404, description = "Item not found")
    ),
    tag = "ferrofin"
)]
async fn refresh_item(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<RefreshQuery>,
) -> Result<StatusCode, ApiError> {
    if item_id.is_nil() {
        return Err(ServiceError::invalid_input("Guid can't be empty").into());
    }
    let item = state
        .library
        .get_item_by_id_for_user(item_id, auth.user.as_deref())
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;

    let metadata_refresh_mode = query
        .metadata_refresh_mode
        .map_or(MetadataRefreshMode::None, MetadataRefreshMode::from);
    let image_refresh_mode = query
        .image_refresh_mode
        .map_or(MetadataRefreshMode::None, MetadataRefreshMode::from);

    // Every refresh runs with the request's options: both modes (`None`
    // when omitted, `ItemRefreshController.cs:64-65`), the replace flags,
    // `ForceSave` and `RemoveOldMetadata` as the controller sets them
    // (`:76-89`), and `RegenerateTrickplay`, which a `FullRefresh` honours
    // (`TrickplayProvider`).
    let options = MetadataRefreshOptions::for_item_refresh(
        metadata_refresh_mode,
        image_refresh_mode,
        query.replace_all_metadata.unwrap_or(false),
        query.replace_all_images.unwrap_or(false),
        query.regenerate_trickplay.unwrap_or(false),
    );
    // `_providerManager.QueueRefresh(item.Id, refreshOptions,
    // RefreshPriority.High)`: a folder validates its subtree, a file
    // refreshes through the scan of its own path (`queue_item_refresh`).
    state.library.queue_item_refresh(&item, &options).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Registers the item-refresh + content-type routes.
///
/// The bare `POST /Items/{itemId}` route is registered by
/// [`crate::handlers::items::register`] so it shares one `MethodRouter` with the
/// `GET`/`DELETE` handlers (axum rejects a duplicate method+path across two
/// `route` calls).
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/Items/{itemId}/ContentType",
            post(update_item_content_type),
        )
        .route("/Items/{itemId}/Refresh", post(refresh_item))
        .route("/Items/{itemId}/MetadataEditor", get(get_metadata_editor))
}

/// `GET /Items/{itemId}/MetadataEditor` — the item's metadata-editor descriptor.
///
/// Port of `ItemUpdateController.GetMetadataEditorInfo`: resolves the item (`404`
/// when absent), then assembles the reference data — parental ratings, countries,
/// cultures (deduped by display name, name-ordered case-insensitively via the
/// shared [`crate::handlers::localization::distinct_ordered_cultures`]), the item's external-id
/// descriptors, and the item's content type ([`content_type_editor`]).
#[utoipa::path(
    get,
    path = "/Items/{itemId}/MetadataEditor",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 400, description = "A nil item id"),
        (status = 200, description = "Metadata editor returned", body = MetadataEditorInfo),
        (status = 404, description = "Item not found"),
    ),
    tag = "ferrofin"
)]
async fn get_metadata_editor(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
) -> Result<Json<MetadataEditorInfo>, ApiError> {
    super::user_library::reject_nil_item_id(item_id)?;
    let item = state
        .library
        .get_item_by_id_for_user(item_id, auth.user.as_deref())
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;

    let external_id_infos = state.providers.get_external_id_infos(item_id).await?;

    // Dedupe cultures by display name (case-insensitively) and order by it, as in
    // C#'s `DistinctBy(...).OrderBy(c => c.DisplayName)`. Shared with
    // `GET /Localization/Cultures` so both lists come back in the same order.
    let cultures =
        crate::handlers::localization::distinct_ordered_cultures(state.localization.get_cultures());

    let (content_type, content_type_options) = content_type_editor(&state, &item).await?;
    let info = MetadataEditorInfo {
        parental_rating_options: state.localization.get_parental_ratings(),
        countries: state.localization.get_countries(),
        cultures,
        external_id_infos,
        content_type,
        content_type_options,
    };
    Ok(Json(info))
}

/// The editor's `ContentType` and `ContentTypeOptions` for `item`
/// (`GetMetadataEditorInfo`, v12.2 `ItemUpdateController.cs:167-193`).
///
/// Only a library's own item offers the selector: not a virtual item, a library
/// (`ICollectionFolder`), a user view, the aggregate folder, a Live TV channel
/// or program, a channel or one of its items, a by-name item, or a recording
/// still being written. It is offered where the inherited type is unknown (a
/// mixed library), or where the item already has an override, which it then
/// shows. Where the inherited type is unknown, movies or shows, only Inherit,
/// Movies and Shows are offered.
async fn content_type_editor(
    state: &AppState,
    item: &BaseItemEntity,
) -> Result<(Option<CollectionType>, Vec<NameValuePair>), ApiError> {
    if !offers_content_type(state, item).await? {
        return Ok((None, Vec::new()));
    }
    let inherited = state.library.get_inherited_content_type(item).await?;
    let configured = state.library.get_configured_content_type(item).await?;
    if inherited.is_some() && configured.is_none() {
        return Ok((None, Vec::new()));
    }
    let mut options = content_type_options(state);
    if matches!(
        inherited,
        None | Some(CollectionType::tvshows | CollectionType::movies)
    ) {
        options.retain(|option| {
            option.value.as_deref().is_none_or(|value| {
                value.trim().is_empty()
                    || equals_ordinal_ignore_case(value, "TvShows")
                    || equals_ordinal_ignore_case(value, "Movies")
            })
        });
    }
    Ok((configured, options))
}

/// Whether `item` may carry a folder content-type override: the guard of
/// `GetMetadataEditorInfo` (`ItemUpdateController.cs:167-173`).
async fn offers_content_type(state: &AppState, item: &BaseItemEntity) -> Result<bool, ApiError> {
    if item.is_virtual_item || item.channel_id.as_deref().is_some_and(|id| !id.is_empty()) {
        return Ok(false);
    }
    // `BaseItemKind::from_stored_type_name` names every kind the guard
    // excludes; a type it cannot name is none of them.
    if BaseItemKind::from_stored_type_name(&item.type_).is_some_and(|kind| {
        matches!(
            kind,
            BaseItemKind::CollectionFolder
                | BaseItemKind::BasePluginFolder
                | BaseItemKind::PlaylistsFolder
                | BaseItemKind::ManualPlaylistsFolder
                | BaseItemKind::UserView
                | BaseItemKind::AggregateFolder
                | BaseItemKind::TvChannel
                | BaseItemKind::LiveTvChannel
                | BaseItemKind::TvProgram
                | BaseItemKind::LiveTvProgram
                | BaseItemKind::Channel
                | BaseItemKind::Genre
                | BaseItemKind::MusicGenre
                | BaseItemKind::Studio
                | BaseItemKind::Year
                | BaseItemKind::Person
                | BaseItemKind::MusicArtist
        )
    }) {
        return Ok(false);
    }
    // `Video.SourceType` is `LiveTV` while a recording still writes the file.
    let video = BaseItemKind::from_stored_type_name(&item.type_).is_some_and(|kind| {
        matches!(
            kind,
            BaseItemKind::Movie
                | BaseItemKind::Episode
                | BaseItemKind::MusicVideo
                | BaseItemKind::Trailer
                | BaseItemKind::Video
        )
    });
    if video
        && let (Some(live_tv), Some(path)) = (&state.live_tv, item.path.as_deref())
        && live_tv.is_active_recording(path).await?
    {
        return Ok(false);
    }
    Ok(true)
}

/// `ItemUpdateController.GetContentTypeOptions(isForItem: true)`: Inherit,
/// then the item content types, each name localized.
fn content_type_options(state: &AppState) -> Vec<NameValuePair> {
    [
        ("Inherit", ""),
        ("Movies", "movies"),
        ("Music", "music"),
        ("Shows", "tvshows"),
        ("HomeVideos", "homevideos"),
        ("MusicVideos", "musicvideos"),
        ("Photos", "photos"),
    ]
    .into_iter()
    .map(|(name, value)| NameValuePair {
        name: Some(state.localization.get_localized_string(name)),
        value: Some(value.to_owned()),
    })
    .collect()
}

crate::query::query_parameters! {
    ContentTypeQuery {} => [("post", "/Items/{itemId}/ContentType")];
    RefreshQuery {} => [("post", "/Items/{itemId}/Refresh")];
}

#[cfg(test)]
mod tests {
    use super::{
        TagEdit, UpdateItemRequest, distinct_ordinal_ignore_case, non_blank, parse_series_status,
        propagate_rating, split_list, trimmed_distinct,
    };
    use ferrofin_model::entities::SeriesStatus;
    use rstest::rstest;

    /// `GetSeriesStatus` (v12.4 `ItemUpdateController.cs:501-509`): only null
    /// or `""` is no status (`string.IsNullOrEmpty`); anything else goes to
    /// `Enum.Parse<SeriesStatus>(value, true)`, which trims, so whitespace
    /// alone is no member and throws.
    #[rstest]
    #[case::null(None, Ok(None))]
    #[case::empty(Some(""), Ok(None))]
    #[case::padded_name(Some(" ended "), Ok(Some(SeriesStatus::Ended)))]
    #[case::number(Some("2"), Ok(Some(SeriesStatus::Unreleased)))]
    #[case::whitespace(Some("  "), Err(()))]
    #[case::unknown(Some("Cancelled"), Err(()))]
    fn a_series_status_parses_as_get_series_status_does(
        #[case] value: Option<&str>,
        #[case] expected: Result<Option<SeriesStatus>, ()>,
    ) {
        assert_eq!(parse_series_status(value).map_err(|_| ()), expected);
    }

    /// `ItemUpdateController.UpdateItem` (v12.4 :417-420): a video
    /// (`IHasAspectRatio`) takes the request's `AspectRatio`, a null clearing
    /// it, and keeps the rest of its `Data`; any other kind ignores it.
    #[test]
    fn a_video_stores_the_requested_aspect_ratio() {
        let update = |item: &mut ferrofin_db::entities::base_items::BaseItemEntity, json: &str| {
            let request: UpdateItemRequest =
                crate::extract::deserialize_mvc(json).expect("request");
            super::apply_update(item, &request, &crate::test_support::FakeLocalization);
        };
        // Rows carry the stored type name, which the kind gate reads.
        let stored = |kind: ferrofin_model::data::BaseItemKind| {
            kind.stored_type_name().expect("stored name")
        };
        let mut movie = crate::test_support::minimal_base_item(
            uuid::Uuid::new_v4(),
            "Wide",
            stored(ferrofin_model::data::BaseItemKind::Movie),
        );
        movie.data = Some(r#"{"VideoType":"Dvd"}"#.to_owned());
        update(&mut movie, r#"{"Name":"Wide","AspectRatio":"2.35:1"}"#);
        let data: serde_json::Value =
            serde_json::from_str(movie.data.as_deref().expect("data")).expect("json");
        assert_eq!(data["AspectRatio"], "2.35:1");
        assert_eq!(data["VideoType"], "Dvd", "the rest of Data stays");
        update(&mut movie, r#"{"Name":"Wide","AspectRatio":null}"#);
        let data: serde_json::Value =
            serde_json::from_str(movie.data.as_deref().expect("data")).expect("json");
        assert!(data.get("AspectRatio").is_none(), "{data}");

        let mut album = crate::test_support::minimal_base_item(
            uuid::Uuid::new_v4(),
            "Album",
            stored(ferrofin_model::data::BaseItemKind::MusicAlbum),
        );
        update(&mut album, r#"{"Name":"Album","AspectRatio":"16:9"}"#);
        assert!(
            !album
                .data
                .as_deref()
                .unwrap_or_default()
                .contains("AspectRatio"),
            "{:?}",
            album.data
        );
    }

    /// A string the number cannot be read from is a REFUSAL, not a silent
    /// `None`.
    ///
    /// `JsonNumberHandling.AllowReadingFromString` reads `"2010"`; it does not
    /// make `"nope"` null — `Deserialize<int>` throws and the model binder
    /// answers 400. Measured on the parity pair before this fix:
    /// `POST /Items/{itemId}/PlaybackInfo` with
    /// `{"MaxStreamingBitrate":"nope"}` was Ferrofin 200 / Jellyfin 400,
    /// because `opt_i32` swallowed the parse failure.
    #[test]
    fn a_number_that_is_not_a_number_is_refused_not_swallowed() {
        let one = |body: &str| {
            crate::extract::deserialize_mvc::<UpdateItemRequest>(&format!(
                r#"{{"Id":"x","Type":"Movie","Name":"n",{body}}}"#
            ))
        };
        // The two ported leniencies still hold.
        assert_eq!(
            one(r#""ProductionYear":"2010""#)
                .expect("a numeric string reads")
                .production_year,
            Some(2010)
        );
        assert_eq!(
            one(r#""ProductionYear":"""#)
                .expect("an empty string is a cleared field")
                .production_year,
            None
        );
        assert_eq!(
            one(r#""ProductionYear":null"#)
                .expect("null is a cleared field")
                .production_year,
            None
        );
        assert_eq!(
            one(r#""CommunityRating":"8.5""#)
                .expect("a numeric string reads")
                .community_rating,
            Some(8.5)
        );
        // Everything else is an error, which the shared body binder turns into
        // the 400 ValidationProblemDetails Jellyfin answers.
        for body in [
            r#""ProductionYear":"nope""#,
            r#""ProductionYear":"20 10""#,
            // `Deserialize<int>` rejects a fractional number too.
            r#""ProductionYear":2010.5"#,
            r#""IndexNumber":"one""#,
            r#""CommunityRating":"great""#,
        ] {
            assert!(
                one(body).is_err(),
                "{body} must not bind: .NET throws and the binder answers 400"
            );
        }
    }

    /// `""` and null bind to a nullable enum member as no value
    /// (`JsonNullableStructConverter`). `BaseItemPerson.Type` is a non-nullable
    /// `PersonKind`, so neither binds there. An unknown name binds to neither.
    #[test]
    fn an_enum_that_does_not_bind_is_refused() {
        let binds = |body: &str| {
            crate::extract::deserialize_mvc::<UpdateItemRequest>(&format!("{{{body}}}")).is_ok()
        };
        for body in [
            r#""Video3DFormat":"mvc""#,
            r#""Video3DFormat":"""#,
            r#""Video3DFormat":null"#,
            r#""People":[{"Name":"n","Type":"Actor"}]"#,
            r#""People":[{"Name":"n"}]"#,
        ] {
            assert!(binds(body), "{body} must bind");
        }
        for body in [
            r#""Video3DFormat":"nope""#,
            r#""Video3DFormat":" ""#,
            r#""People":[{"Name":"n","Type":"nope"}]"#,
            r#""People":[{"Name":"n","Type":""}]"#,
            r#""People":[{"Name":"n","Type":null}]"#,
        ] {
            assert!(!binds(body), "{body} must not bind");
        }
    }

    #[test]
    fn update_request_accepts_editor_string_numbers_and_empty_dates() {
        // The metadata editor sends number inputs as strings and cleared dates as
        // "" — strict serde would 422; these must parse (was the save bug).
        let json = r#"{
            "Id": "ignored", "Type": "Movie", "Name": "Inception",
            "ProductionYear": "2010", "CommunityRating": "8.5", "IndexNumber": "1",
            "PremiereDate": "2010-07-16T00:00:00.0000000Z", "EndDate": "",
            "Genres": ["Action"], "Studios": [{"Name": "WB"}], "LockData": false
        }"#;
        let req: UpdateItemRequest = crate::extract::deserialize_mvc(json).expect("lenient parse");
        assert_eq!(req.production_year, Some(2010));
        assert_eq!(req.community_rating, Some(8.5));
        assert_eq!(req.index_number, Some(1));
        assert!(req.premiere_date.is_some());
        assert!(
            req.end_date.is_none(),
            "empty date string → None, not an error"
        );
        assert_eq!(req.name.as_deref(), Some("Inception"));
    }

    /// `JsonStringEnumConverter` reads an enum from its name (any case) or
    /// its integer value; anything else is refused.
    #[test]
    fn locked_fields_accept_names_and_integer_values() {
        let req: UpdateItemRequest = crate::extract::deserialize_mvc(
            r#"{"LockedFields": ["Overview", 8, "cast", "7", 0, 42]}"#,
        )
        .expect("names and numbers");
        // Overview 6, OfficialRating 8, Cast 0, Runtime 7; 42 is kept as sent.
        assert_eq!(req.locked_fields, Some(vec![6, 8, 0, 7, 0, 42]));
        let req: UpdateItemRequest =
            crate::extract::deserialize_mvc(r#"{"LockedFields": null}"#).expect("null");
        assert_eq!(req.locked_fields, None);
        assert!(
            crate::extract::deserialize_mvc::<UpdateItemRequest>(r#"{"LockedFields": ["Plot"]}"#)
                .is_err()
        );
    }

    /// The body binder reads `"NaN"`, `"Infinity"` and `"-Infinity"` as .NET
    /// does, and `UpdateItem`'s assignments run the `BaseItem` setters'
    /// `FiniteOrNull` (`ItemUpdateController.cs` v12.4 :247-249): the item
    /// keeps no rating.
    #[test]
    fn a_non_finite_rating_is_stored_as_no_value() {
        for (critic, community) in [
            (r#""Infinity""#, r#""NaN""#),
            (r#""-Infinity""#, r#""Infinity""#),
        ] {
            let request: UpdateItemRequest = crate::extract::deserialize_mvc(&format!(
                r#"{{"Name":"Movie","CriticRating":{critic},"CommunityRating":{community}}}"#
            ))
            .expect("the named literals bind");
            let mut item = crate::test_support::minimal_base_item(
                uuid::Uuid::new_v4(),
                "Movie",
                ferrofin_model::data::BaseItemKind::Movie
                    .stored_type_name()
                    .expect("stored name"),
            );
            item.critic_rating = Some(80.0);
            item.community_rating = Some(7.5);
            super::apply_update(&mut item, &request, &crate::test_support::FakeLocalization);
            assert_eq!(item.critic_rating, None, "{critic}");
            assert_eq!(item.community_rating, None, "{community}");
        }
    }

    #[test]
    fn update_request_accepts_native_number_types_too() {
        let req: UpdateItemRequest =
            crate::extract::deserialize_mvc(r#"{"ProductionYear": 1999, "CommunityRating": 7}"#)
                .expect("numbers parse");
        assert_eq!(req.production_year, Some(1999));
        assert_eq!(req.community_rating, Some(7.0));
    }

    /// `GetPropagatedRating(childRating, previousRating, newRating)`.
    #[rstest]
    // The parent's rating did not change: every child keeps its own.
    #[case(Some("TV-14"), Some("TV-PG"), Some("TV-PG"), Some("TV-14"))]
    #[case(None, Some("TV-PG"), Some("tv-pg"), None)]
    #[case(Some("TV-14"), None, Some(""), Some("TV-14"))]
    // It changed: a child with none, or with the old one, follows it.
    #[case(None, Some("TV-PG"), Some("TV-MA"), Some("TV-MA"))]
    #[case(Some(""), Some("TV-PG"), Some("TV-MA"), Some("TV-MA"))]
    #[case(Some("TV-PG"), Some("TV-PG"), Some("TV-MA"), Some("TV-MA"))]
    #[case(Some("pg-13"), Some("PG-13"), Some("R"), Some("R"))]
    #[case(Some("TV-PG"), Some("TV-PG"), None, None)]
    #[case(None, None, Some("TV-MA"), Some("TV-MA"))]
    // A child with a rating of its own keeps it.
    #[case(Some("TV-14"), Some("TV-PG"), Some("TV-MA"), Some("TV-14"))]
    #[case(Some("TV-14"), None, Some("TV-MA"), Some("TV-14"))]
    // An empty new rating is taken as sent, not as null.
    #[case(Some("XXX"), Some("XXX"), Some(""), Some(""))]
    fn a_rating_reaches_only_children_following_the_parent(
        #[case] child: Option<&str>,
        #[case] previous: Option<&str>,
        #[case] new: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        let mut rating = child.map(ToOwned::to_owned);
        propagate_rating(&mut rating, previous, new);
        assert_eq!(rating.as_deref(), expected);
    }

    /// `Distinct(StringComparer.OrdinalIgnoreCase)` folds non-ASCII case too and
    /// keeps every value as sent; the tags and artists alone are trimmed first.
    #[test]
    fn list_values_dedupe_as_dotnet_does() {
        let values = [
            "Action", "action", "Ärger", "ärger", " Sci-Fi ", "Sci-Fi", "",
        ]
        .map(ToOwned::to_owned);
        assert_eq!(
            distinct_ordinal_ignore_case(values.clone()),
            ["Action", "Ärger", " Sci-Fi ", "Sci-Fi", ""]
        );
        assert_eq!(trimmed_distinct(&values), ["Action", "Ärger", "Sci-Fi", ""]);
        // .NET's simple uppercase: `ß` has none, so it is not `SS`.
        assert_eq!(
            distinct_ordinal_ignore_case(["Straße", "STRASSE"].map(ToOwned::to_owned)).len(),
            2
        );
    }

    #[test]
    fn non_blank_keeps_the_value_as_sent() {
        assert_eq!(non_blank(Some("  x ")), Some("  x ".to_owned()));
        assert_eq!(non_blank(Some("   ")), None);
        assert_eq!(non_blank(None), None);
    }

    /// Each field the editor sends is stored as `ItemUpdateController.UpdateItem`
    /// and the mapper store it (gl-1588).
    #[test]
    fn the_editor_stores_each_field_as_upstream_does() {
        let request: UpdateItemRequest = crate::extract::deserialize_mvc(
            r#"{"Name":"Movie","OriginalTitle":" Le Film ","OfficialRating":" PG ",
                "Genres":["Drama"," drama ","Ärger","ärger"],
                "Studios":[{"Name":"Ölwerk"},{"Name":"ÖLWERK"},{"Name":" Ölwerk "}],
                "Tags":[" Kept ","kept","Neu"],
                "ProductionLocations":["Paris","paris"," ","Wien "]}"#,
        )
        .expect("binds");
        let mut item = crate::test_support::minimal_base_item(
            uuid::Uuid::new_v4(),
            "Movie",
            ferrofin_model::data::BaseItemKind::Movie
                .stored_type_name()
                .expect("stored name"),
        );
        super::apply_update(&mut item, &request, &crate::test_support::FakeLocalization);
        assert_eq!(item.original_title.as_deref(), Some(" Le Film "));
        assert_eq!(item.official_rating.as_deref(), Some(" PG "));
        assert_eq!(item.genres.as_deref(), Some("Drama| drama |Ärger"));
        assert_eq!(item.studios.as_deref(), Some("Ölwerk| Ölwerk "));
        assert_eq!(item.tags.as_deref(), Some("Kept|Neu"));
        assert_eq!(item.production_locations.as_deref(), Some("Paris|Wien "));
    }

    /// A track's artists and album artists are trimmed, then deduped with .NET's
    /// case rule (`ItemUpdateController.cs:449,457`).
    #[test]
    fn the_editor_trims_and_dedupes_a_tracks_artists() {
        let request: UpdateItemRequest = crate::extract::deserialize_mvc(
            r#"{"Name":"Song",
                "ArtistItems":[{"Name":" Ölwerk "},{"Name":"ölwerk"},{"Name":"Band"}],
                "AlbumArtists":[{"Name":"Ärger "},{"Name":"ärger"}]}"#,
        )
        .expect("binds");
        let mut item = crate::test_support::minimal_base_item(
            uuid::Uuid::new_v4(),
            "Song",
            ferrofin_model::data::BaseItemKind::Audio
                .stored_type_name()
                .expect("stored name"),
        );
        super::apply_update(&mut item, &request, &crate::test_support::FakeLocalization);
        assert_eq!(item.artists.as_deref(), Some("Ölwerk|Band"));
        assert_eq!(item.album_artists.as_deref(), Some("Ärger"));
    }

    /// jellyfin-web sends `Album`, `ArtistItems`, `AlbumArtists` and `SeriesName` with
    /// every save; each is written only on the kinds that have it, and a track's
    /// `Album` follows the request even when it is absent (gl-1619).
    #[test]
    fn the_music_and_series_fields_go_only_where_the_item_has_them() {
        use ferrofin_model::data::BaseItemKind as K;
        let item_of = |kind: ferrofin_model::data::BaseItemKind| {
            let mut item = crate::test_support::minimal_base_item(
                uuid::Uuid::new_v4(),
                "Item",
                kind.stored_type_name().expect("stored name"),
            );
            item.album = Some("Kept".to_owned());
            item.series_name = Some("Kept".to_owned());
            item
        };
        let web: UpdateItemRequest = crate::extract::deserialize_mvc(
            r#"{"Name":"Item","Album":"An Album","SeriesName":"A Show",
                "ArtistItems":[{"Name":"Band"}],"AlbumArtists":[{"Name":"Band"}]}"#,
        )
        .expect("binds");
        let cases = [
            (K::Movie, ("Kept", "Kept", None, None)),
            // A series is no `IHasSeries`: its own `SeriesName` is never written.
            (K::Series, ("Kept", "Kept", None, None)),
            (K::Audio, ("An Album", "Kept", Some("Band"), Some("Band"))),
            // `Audio`'s subclass, and an `IHasSeries` as well.
            (
                K::AudioBook,
                ("An Album", "A Show", Some("Band"), Some("Band")),
            ),
            // Artists, but no case in the `Album` switch.
            (K::MusicAlbum, ("Kept", "Kept", Some("Band"), Some("Band"))),
            (K::MusicVideo, ("An Album", "Kept", Some("Band"), None)),
            (K::Episode, ("Kept", "A Show", None, None)),
            (K::Season, ("Kept", "A Show", None, None)),
            (K::Book, ("Kept", "A Show", None, None)),
        ];
        for (kind, (album, series, artists, album_artists)) in cases {
            let mut item = item_of(kind);
            super::apply_update(&mut item, &web, &crate::test_support::FakeLocalization);
            assert_eq!(item.album.as_deref(), Some(album), "{kind:?}");
            assert_eq!(item.series_name.as_deref(), Some(series), "{kind:?}");
            assert_eq!(item.artists.as_deref(), artists, "{kind:?}");
            assert_eq!(item.album_artists.as_deref(), album_artists, "{kind:?}");
        }
        let bare: UpdateItemRequest =
            crate::extract::deserialize_mvc(r#"{"Name":"Item"}"#).expect("binds");
        for kind in [K::Audio, K::AudioBook, K::MusicVideo] {
            let mut item = item_of(kind);
            super::apply_update(&mut item, &bare, &crate::test_support::FakeLocalization);
            assert_eq!(item.album, None, "an absent Album clears a {kind:?}'s");
        }
    }

    /// The children's tags take `Concat(added).Except(removed).Distinct(OrdinalIgnoreCase)`,
    /// untrimmed; a blank tag the parent drops is removed from them too.
    #[test]
    fn the_tag_cascade_dedupes_as_dotnet_does_and_trims_nothing() {
        let edit = TagEdit {
            added: vec!["Ärger".to_owned()],
            removed: Vec::new(),
        };
        let mut child = crate::test_support::minimal_base_item(
            uuid::Uuid::new_v4(),
            "Episode",
            ferrofin_model::data::BaseItemKind::Episode
                .stored_type_name()
                .expect("stored name"),
        );
        child.tags = Some("ärger| x ".to_owned());
        edit.apply(&mut child);
        assert_eq!(child.tags.as_deref(), Some("ärger| x "));

        let request: UpdateItemRequest =
            crate::extract::deserialize_mvc(r#"{"Name":"Show","Tags":["Kept"]}"#).expect("binds");
        let edit = TagEdit::of(&split_list(Some("Kept|")), &request);
        assert_eq!(edit.removed, [String::new()]);
        assert_eq!(edit.added, Vec::<String>::new());
    }
}
