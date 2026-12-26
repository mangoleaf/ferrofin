// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The playlist writer (`Services/Playlists/PlaylistService.cs`) and the
//! helpers it shares with the refresh queue (`Utilities/PlaylistUserResolver`,
//! `Utilities/MediaTypesKey`, `Utilities/MediaTypeConverter`,
//! `Utilities/SmartListUtilities.UsesLibraryNameRule`).
//!
//! Where each upstream member of `PlaylistService` goes:
//!
//! | Upstream member | Where |
//! |---|---|
//! | `ProcessPlaylistRefreshWithCachedMediaAsync`, `ProcessPlaylistRefreshAsync` | [`PlaylistRefresher::process_with_cached_media`] |
//! | `DeleteAsync`, `DisableAsync`, `DeleteAllJellyfinPlaylistsForUsersAsync`, `DeleteSmartListAsync` | [`PlaylistRefresher::delete`], [`PlaylistRefresher::disable`], [`PlaylistRefresher::delete_all_for_users`], [`PlaylistRefresher::delete_smart_list`] |
//! | `RemoveSmartSuffixAsync`, `RemoveSmartSuffixFromAllPlaylistsAsync`, `StripSmartName` | [`PlaylistRefresher::remove_smart_suffix`], [`PlaylistRefresher::remove_smart_suffix_from_all`] |
//! | `UpdatePlaylistPublicStatusAsync`, `CreateNewPlaylistAsync`, `ApplyCustomMetadataAsync` | the refresher's update and create, one [`SmartPlaylistSave`] each, and its favorite write |
//! | `GetAllUserMediaForPlaylist`, `GetAllUserMedia` (with `LibraryManagerHelper.FetchExtras`) | the refresher's pool read over a [`PlaylistMediaSource`] ([`LibraryMediaSource`]) |
//! | `GetBumperPools` | the refresher's bumper pools; its split is [`split_bumper_pools`] |
//! | `DeleteOrphanedTetheredPlaylists` | the refresher, after an update or create |
//! | `SetPlaylistMediaType` | the save writes what [`determine_playlist_media_type`] decides |
//! | `UpdateAggregateMetadata` | [`aggregate_metadata`] computes it; the save writes it and re-rates |
//! | `ValidateUnsupportedMediaTypes` | [`validate_unsupported_media_types`] |
//! | `GetPlaylistUser` | [`playlist_user_id`] |
//! | `DeterminePlaylistMediaType` | [`determine_playlist_media_type`] |
//! | `SplitBumperPools`, `WeaveBumpers` | [`split_bumper_pools`], [`weave_bumpers`] |
//! | `ForUser` | [`for_user`] |
//! | `RestoreUnbadgedCoversAsync`, `ApplyPlaylistCoversAsync`, `ApplyCustomImagesToPlaylistAsync`, `RemoveOrphanedCustomImages`, `GetImageFileName`, `GeneratePlaylistCoverAsync`, `GetPrimaryImagePath`, `IsManuallyUploadedPlaylistCover`, `TryDeleteCoverFile` | `TODO(smart-lists): images` at each hook |
//!
//! The refresh queue's per-playlist part (`RefreshQueueService.
//! ProcessPlaylistRefreshAsync`, `ProcessPlaylistForUserAsync`) is
//! [`PlaylistRefresher::refresh_in_drain`]; [`SmartPlaylistWriter`] hands
//! the routes' refreshes to the queue ([`super::refresh::queue`]).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::{BaseItemKind, MediaType};
use ferrofin_model::dto::UpdateUserItemDataDto;
use ferrofin_model::entities::{ExtraType, UserDataSaveReason};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, UserDataManager, UserManager};
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::smart_lists::{
    CatalogContainer, ProviderIdChange, SmartPlaylistCustomMetadata, SmartPlaylistRecord,
    SmartPlaylistSave, SmartPlaylistStore,
};
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use ferrofin_util::string_extensions::{equals_ordinal_ignore_case, ordinal_ignore_case_key};
use uuid::Uuid;

use super::factory::{CatalogServices, LibraryVisibility, RefreshCache};
use super::fields::FieldRequirements;
use super::model::{
    BumperConfigDto, ExpressionSet, JsonDateTime, OrderDto, RefreshTriggerType, SmartListCommon,
    SmartListDto, SmartPlaylistDto, SortOption, SortOrder, UserPlaylistMapping, media_type_kind,
};
use super::name_formatter::NameAffixes;
use super::prefilters::PrefilterContext;
use super::refresh::queue::{Drain, ProgressFn, RefreshQueue, RefreshQueueItem};
use super::service::{PlaylistWriter, RefreshOperation};
use super::smart_list::{EvaluationContext, SmartList, SmartListError};
use super::store::SmartListStore;
use super::{EXTENSION_ID, SmartListsConfig};
use crate::ExtensionContext;

// ---- Media types (`Core/Constants/MediaTypes.cs`) ----

/// The audio-only media types (`MediaTypes.AudioOnly`).
pub const AUDIO_ONLY: &[&str] = &["Audio", "AudioBook"];

/// The media types that are not audio (`MediaTypes.NonAudioTypes`).
pub const NON_AUDIO_TYPES: &[&str] = &[
    "Movie",
    "Episode",
    "Season",
    "MusicVideo",
    "Video",
    "Photo",
    "Book",
];

/// Why a playlist's media cannot be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaTypeError {
    /// A media type Jellyfin playlists cannot hold
    /// (`ValidateUnsupportedMediaTypes`).
    #[error("{0}")]
    Unsupported(String),
    /// No media type is selected.
    #[error("No media types specified. At least one media type must be selected.")]
    NoneSelected,
    /// None of the media types is known
    /// (`GetBaseItemKindsFromMediaTypes`).
    #[error("No valid media types found - this should have been caught by validation")]
    NoneValid,
}

/// `ValidateUnsupportedMediaTypes`: Series, Season, `MusicAlbum` and
/// `LiveTvChannel` are collection-only.
///
/// # Errors
///
/// [`MediaTypeError::Unsupported`] with upstream's message for the first
/// such media type.
pub fn validate_unsupported_media_types(
    media_types: &[String],
    playlist_name: &str,
) -> Result<(), MediaTypeError> {
    let has = |media_type: &str| media_types.iter().any(|m| m == media_type);
    for (media_type, suggested, container) in [
        ("Series", "Episode", "Series"),
        ("Season", "Episode", "Season"),
        ("MusicAlbum", "Audio", "Album"),
    ] {
        if has(media_type) {
            tracing::error!(
                playlist = playlist_name,
                media_type,
                suggested,
                "SmartLists: {media_type} playlists are not supported due to Jellyfin playlist \
                 limitations; use {suggested}, or create a Collection for {container} support. \
                 Skipping playlist refresh"
            );
            return Err(MediaTypeError::Unsupported(format!(
                "{media_type} media type is not supported for Playlists. Use {suggested} media \
                 type, or create a Collection instead."
            )));
        }
    }
    if has("LiveTvChannel") {
        tracing::error!(
            playlist = playlist_name,
            "SmartLists: Jellyfin playlists cannot contain Live TV channels; create a Collection \
             for Live TV support. Skipping playlist refresh"
        );
        return Err(MediaTypeError::Unsupported(
            "LiveTvChannel media type is not supported for Playlists. Jellyfin playlists cannot \
             contain Live TV channels - create a Collection instead."
                .to_owned(),
        ));
    }
    Ok(())
}

/// The checks `GetAllUserMediaForPlaylist` makes before it reads the
/// library: the supported media types, and at least one.
///
/// # Errors
///
/// [`MediaTypeError::Unsupported`] or [`MediaTypeError::NoneSelected`].
pub fn validate_playlist_media_types(
    media_types: &[String],
    playlist_name: &str,
) -> Result<(), MediaTypeError> {
    validate_unsupported_media_types(media_types, playlist_name)?;
    if media_types.is_empty() {
        tracing::error!(
            playlist = playlist_name,
            "SmartLists: smart playlist has no media types specified; at least one media type \
             must be selected"
        );
        return Err(MediaTypeError::NoneSelected);
    }
    Ok(())
}

/// Whether a rule reads `Collections` with "include episodes within
/// series" on.
fn has_collections_episode_expansion(list: &SmartListCommon) -> bool {
    any_rule(list.expression_sets.as_deref(), |rule| {
        rule.member_name.as_deref() == Some("Collections")
            && rule.include_episodes_within_series == Some(true)
    })
}

fn any_rule(
    sets: Option<&[ExpressionSet]>,
    predicate: impl Fn(&super::model::Expression) -> bool,
) -> bool {
    sets.unwrap_or_default().iter().any(|set| {
        set.expressions
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(&predicate)
    })
}

/// `MediaTypeConverter.GetBaseItemKindsFromMediaTypes`: the item kinds the
/// media types select, in order, with `Series` added to `Episode` when a
/// `Collections` rule expands series into their episodes.
///
/// # Errors
///
/// [`MediaTypeError::NoneSelected`] for no media type,
/// [`MediaTypeError::NoneValid`] when none is known.
pub fn base_item_kinds_from_media_types(
    media_types: &[String],
    list: Option<&SmartListCommon>,
) -> Result<Vec<BaseItemKind>, MediaTypeError> {
    if media_types.is_empty() {
        tracing::error!(
            "SmartLists: GetBaseItemKindsFromMediaTypes called with empty media types - this \
             should have been caught by validation"
        );
        return Err(MediaTypeError::NoneSelected);
    }
    let mut kinds = Vec::new();
    for media_type in media_types {
        match media_type_kind(media_type) {
            Some(kind) => kinds.push(kind),
            None => {
                tracing::warn!(media_type = %media_type, "SmartLists: unknown media type, skipping");
            }
        }
    }
    if let Some(list) = list
        && kinds.contains(&BaseItemKind::Episode)
        && !kinds.contains(&BaseItemKind::Series)
        && has_collections_episode_expansion(list)
    {
        kinds.push(BaseItemKind::Series);
        tracing::debug!(
            "SmartLists: auto-including Series in the query for Episodes due to Collections \
             episode expansion"
        );
    }
    if kinds.is_empty() {
        tracing::error!(
            "SmartLists: no valid media types found after processing - this should have been \
             caught by validation"
        );
        return Err(MediaTypeError::NoneValid);
    }
    Ok(kinds)
}

/// `SmartListUtilities.UsesLibraryNameRule`: a `LibraryName` rule (any
/// case), which widens the pool to virtual items.
#[must_use]
pub fn uses_library_name_rule(list: Option<&SmartListCommon>) -> bool {
    list.is_some_and(|list| {
        any_rule(list.expression_sets.as_deref(), |rule| {
            rule.member_name
                .as_deref()
                .is_some_and(|m| equals_ordinal_ignore_case(m, "LibraryName"))
        })
    })
}

/// The per-user pool cache key (`MediaTypesKey`): two lists share a cached
/// pool exactly when the pool query would be the same.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct MediaTypesKey {
    sorted_types: Vec<String>,
    has_collections_expansion: bool,
    include_extras: bool,
    include_virtual_items: bool,
}

impl MediaTypesKey {
    /// `MediaTypesKey.Create(mediaTypes, dto)`: the media types each once in
    /// ordinal order, and the flags that change the query.
    #[must_use]
    pub fn create(media_types: &[String], list: Option<&SmartListCommon>) -> Self {
        if media_types.is_empty() {
            return Self::default();
        }
        let mut sorted_types: Vec<String> = media_types.to_vec();
        sorted_types.sort();
        sorted_types.dedup();
        let has = |t: &str| sorted_types.iter().any(|s| s == t);
        let has_collections_expansion =
            list.is_some_and(has_collections_episode_expansion) && has("Episode") && !has("Series");
        let include_extras = list.is_some_and(|l| l.include_extras);
        let include_virtual_items = uses_library_name_rule(list);
        Self {
            sorted_types,
            has_collections_expansion,
            include_extras,
            include_virtual_items,
        }
    }

    /// `ContainsType`: whether the key's media types include `media_type`.
    #[must_use]
    pub fn contains_type(&self, media_type: &str) -> bool {
        self.sorted_types.iter().any(|t| t == media_type)
    }
}

impl fmt::Display for MediaTypesKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.sorted_types.join(","))?;
        if self.has_collections_expansion {
            f.write_str("[CollectionsExpansion]")?;
        }
        if self.include_extras {
            f.write_str("[IncludeExtras]")?;
        }
        if self.include_virtual_items {
            f.write_str("[VirtualItems]")?;
        }
        Ok(())
    }
}

/// `DeterminePlaylistMediaType`: Audio for audio-only lists, Video for
/// lists with no audio type, Audio for anything mixed or unknown (Jellyfin's
/// default). `SetPlaylistMediaType` writes it as the playlist's
/// `PlaylistMediaType`.
#[must_use]
pub fn determine_playlist_media_type(playlist: &SmartPlaylistDto) -> MediaType {
    let media_types = &playlist.common.media_types;
    let name = playlist.common.name.as_str();
    if !media_types.is_empty() {
        let is_audio = |m: &String| AUDIO_ONLY.contains(&m.as_str());
        if media_types.iter().all(is_audio) {
            tracing::debug!(
                playlist = name,
                "SmartLists: playlist contains only audio content, setting MediaType to Audio"
            );
            return MediaType::Audio;
        }
        let has_video = media_types
            .iter()
            .any(|m| NON_AUDIO_TYPES.contains(&m.as_str()));
        if has_video && !media_types.iter().any(is_audio) {
            tracing::debug!(
                playlist = name,
                "SmartLists: playlist contains only non-audio content, setting MediaType to Video"
            );
            return MediaType::Video;
        }
    }
    tracing::debug!(
        playlist = name,
        "SmartLists: playlist has mixed/unknown content, defaulting to Audio"
    );
    MediaType::Audio
}

// ---- Users (`PlaylistUserResolver`, `GetPlaylistUser`) ----

/// `PlaylistUserResolver.NormalizeUserId(Guid)`: the `N` form.
#[must_use]
pub fn normalize_uuid(user_id: Uuid) -> String {
    user_id.simple().to_string()
}

/// `PlaylistUserResolver.NormalizeUserId(string)`: a GUID in its `N` form,
/// anything else as it is.
#[must_use]
pub fn normalize_user_id(user_id: &str) -> String {
    parse_dotnet_guid(user_id).map_or_else(|| user_id.to_owned(), normalize_uuid)
}

/// A user id as `Guid.TryParse` reads it, the empty GUID counting as none.
fn parse_user(user_id: &str) -> Option<Uuid> {
    parse_dotnet_guid(user_id).filter(|id| !id.is_nil())
}

/// `PlaylistUserResolver.HasRulePinnedToAnyUser`: whether a rule, bumper
/// rules included, reads the data of one of the users (`N` form) through its
/// `UserId`. Such a rule reads that user's data for every user's copy, so a
/// change by that user affects all of them. The ids compare case-blind, as
/// the refresh queue's set does.
#[must_use]
pub fn has_rule_pinned_to_any_user(
    playlist: &SmartPlaylistDto,
    normalized_user_ids: &[String],
) -> bool {
    let pinned = |sets: Option<&[ExpressionSet]>| {
        any_rule(sets, |rule| {
            rule.user_id.as_deref().is_some_and(|user| {
                !user.is_empty() && {
                    let normalized = normalize_user_id(user);
                    normalized_user_ids
                        .iter()
                        .any(|id| equals_ordinal_ignore_case(id, &normalized))
                }
            })
        })
    };
    pinned(playlist.common.expression_sets.as_deref())
        || pinned(
            playlist
                .bumpers
                .as_ref()
                .and_then(|b| b.expression_sets.as_deref()),
        )
}

/// `PlaylistUserResolver.GetAllUsers` over the users the server lists, as
/// `(id, name)` pairs: the ids of the ones with an id, by name, case-blind.
#[must_use]
pub fn sort_users<'a>(users: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<Uuid> {
    let mut users: Vec<(Uuid, &str)> = users
        .into_iter()
        .filter_map(|(id, name)| parse_user(id).map(|id| (id, name)))
        .collect();
    users.sort_by(|a, b| ferrofin_util::string_extensions::compare_ordinal_ignore_case(a.1, b.1));
    users.into_iter().map(|(id, _)| id).collect()
}

/// `PlaylistUserResolver.ExpandAllUsers`: an all-users playlist gets one
/// mapping per user (`all_users`, in [`sort_users`]' order), each keeping
/// the Jellyfin playlist it had, and stops being public.
pub fn expand_all_users(playlist: &mut SmartPlaylistDto, all_users: &[Uuid]) {
    if !playlist.all_users {
        return;
    }
    let mut existing: HashMap<String, Option<String>> = HashMap::new();
    for mapping in playlist.user_playlists.as_deref().unwrap_or_default() {
        if let Some(user) = parse_user(&mapping.user_id) {
            existing
                .entry(normalize_uuid(user))
                .or_insert_with(|| mapping.jellyfin_playlist_id.clone());
        }
    }
    playlist.user_playlists = Some(
        all_users
            .iter()
            .filter(|user| !user.is_nil())
            .map(|user| {
                let user_id = normalize_uuid(*user);
                UserPlaylistMapping {
                    jellyfin_playlist_id: existing.get(&user_id).cloned().flatten(),
                    user_id,
                }
            })
            .collect(),
    );
    playlist.public = false;
}

/// `PlaylistUserResolver.GetEffectiveUserIds`: every user (`all_users`) for
/// an all-users playlist when they are known, else the mapped users, else
/// the legacy single user; each in `N` form.
#[must_use]
pub fn effective_user_ids(
    playlist: &SmartPlaylistDto,
    all_users: Option<&[Uuid]>,
) -> HashSet<String> {
    let mut ids = HashSet::new();
    if playlist.all_users
        && let Some(all_users) = all_users
    {
        ids.extend(
            all_users
                .iter()
                .filter(|u| !u.is_nil())
                .map(|u| normalize_uuid(*u)),
        );
        return ids;
    }
    match playlist.user_playlists.as_deref() {
        Some(mappings) if !mappings.is_empty() => {
            ids.extend(
                mappings
                    .iter()
                    .filter_map(|m| parse_user(&m.user_id))
                    .map(normalize_uuid),
            );
        }
        _ => {
            if let Some(user) = playlist_user_id(playlist) {
                ids.insert(normalize_uuid(user));
            }
        }
    }
    ids
}

/// `PlaylistUserResolver.FindMapping`: the mapping of `user_id`, compared in
/// `N` form, case-blind.
#[must_use]
pub fn find_mapping<'a>(
    playlist: &'a SmartPlaylistDto,
    user_id: &str,
) -> Option<&'a UserPlaylistMapping> {
    let normalized = ordinal_ignore_case_key(&normalize_user_id(user_id));
    playlist.user_playlists.as_deref()?.iter().find(|m| {
        !m.user_id.is_empty()
            && ordinal_ignore_case_key(&normalize_user_id(&m.user_id)) == normalized
    })
}

/// `GetPlaylistUser`'s id: the legacy single user (`UserId`), when it parses
/// and is not the empty GUID.
#[must_use]
pub fn playlist_user_id(playlist: &SmartPlaylistDto) -> Option<Uuid> {
    playlist
        .common
        .user_id
        .as_deref()
        .filter(|u| !u.is_empty())
        .and_then(parse_user)
}

/// `ForUser`: a multi-user playlist scoped to one user's Jellyfin playlist,
/// for the per-user delete and keep paths. Only the id, the name, the user,
/// the Jellyfin playlist and the custom images are carried; the rest is at
/// its initializer.
#[must_use]
pub fn for_user(playlist: &SmartPlaylistDto, mapping: &UserPlaylistMapping) -> SmartPlaylistDto {
    let mut scoped = SmartPlaylistDto::new(&playlist.common.name);
    scoped.common.id.clone_from(&playlist.common.id);
    scoped.common.user_id = Some(mapping.user_id.clone());
    scoped
        .jellyfin_playlist_id
        .clone_from(&mapping.jellyfin_playlist_id);
    scoped
        .common
        .custom_images
        .clone_from(&playlist.common.custom_images);
    scoped
}

// ---- Bumpers ----

/// `SplitBumperPools`: the bumpers, sorted, into one pool per rule group
/// when `group_mappings` maps them (an item in several groups joins each),
/// else into one pool. Main items, repeats and ids `is_resolved` rejects are
/// skipped. Returns the pools and how many ids no group mapped. A group
/// index past `group_count` is skipped (upstream throws).
#[must_use]
pub fn split_bumper_pools<S: std::hash::BuildHasher>(
    sorted_ids: impl IntoIterator<Item = Uuid>,
    group_mappings: Option<&HashMap<Uuid, Vec<usize>, S>>,
    group_count: usize,
    main_ids: &HashSet<Uuid, S>,
    is_resolved: impl Fn(Uuid) -> bool,
) -> (Vec<Vec<Uuid>>, usize) {
    let pool_count = if group_mappings.is_some() {
        group_count
    } else {
        1
    };
    let mut pools: Vec<Vec<Uuid>> = vec![Vec::new(); pool_count];
    let mut seen = HashSet::new();
    let mut unmapped = 0;
    for id in sorted_ids {
        // Library-name virtual-item queries can emit an id twice.
        if main_ids.contains(&id) || !seen.insert(id) || !is_resolved(id) {
            continue;
        }
        match group_mappings {
            None => {
                if let Some(pool) = pools.first_mut() {
                    pool.push(id);
                }
            }
            Some(mappings) => match mappings.get(&id) {
                Some(groups) => {
                    for group in groups {
                        if let Some(pool) = pools.get_mut(*group) {
                            pool.push(id);
                        }
                    }
                }
                None => unmapped += 1,
            },
        }
    }
    (pools, unmapped)
}

/// `WeaveBumpers`: a break of `break_size` bumpers after every `interval`
/// main items. Slot s of a break draws from pool s mod G over the G pools
/// that hold anything, so every break starts at the first pool; each pool
/// keeps its own wrapping cursor across breaks. No break follows the last
/// main item, and the main order never changes. An `interval` below 1
/// weaves nothing (upstream divides by it).
#[must_use]
pub fn weave_bumpers(
    main_ids: &[Uuid],
    bumper_pools: &[Vec<Uuid>],
    interval: usize,
    break_size: usize,
) -> Vec<Uuid> {
    let pools: Vec<&Vec<Uuid>> = bumper_pools.iter().filter(|p| !p.is_empty()).collect();
    if pools.is_empty() || interval == 0 {
        return main_ids.to_vec();
    }
    let mut woven = Vec::with_capacity(main_ids.len() + main_ids.len() / interval * break_size);
    let mut cursors = vec![0_usize; pools.len()];
    for (i, id) in main_ids.iter().enumerate() {
        woven.push(*id);
        let is_last = i + 1 == main_ids.len();
        if !is_last && (i + 1) % interval == 0 {
            for slot in 0..break_size {
                let p = slot % pools.len();
                woven.push(pools[p][cursors[p] % pools[p].len()]);
                cursors[p] += 1;
            }
        }
    }
    woven
}

// ---- Aggregate metadata ----

/// What `UpdateAggregateMetadata` sets on a playlist from its children.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AggregateMetadata {
    /// The total runtime of the non-folder children.
    pub run_time_ticks: i64,
    /// The children's genres, each once (case-blind, first spelling); `None`
    /// when the playlist is locked or its genres are.
    pub genres: Option<Vec<String>>,
    /// The children's studios, the same way.
    pub studios: Option<Vec<String>>,
    /// Whether the official rating is taken from the children
    /// (`UpdateRatingToItems`): unless locked.
    pub update_rating: bool,
}

/// The values of a pipe-joined column, each once case-blind, in order.
fn distinct_values<'a>(columns: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    columns
        .flat_map(|c| c.split('|'))
        .filter(|v| !v.is_empty())
        .filter(|v| seen.insert(ordinal_ignore_case_key(v)))
        .map(str::to_owned)
        .collect()
}

/// `UpdateAggregateMetadata`: the cumulative runtime, genres, studios and
/// whether to re-rate, as the provider refresh's
/// `UpdateMetadataFromChildren` would set them. `locked_fields` holds the
/// playlist's locked `MetadataField` names.
#[must_use]
pub fn aggregate_metadata(
    children: &[BaseItemEntity],
    is_locked: bool,
    locked_fields: &[String],
) -> AggregateMetadata {
    let unlocked = |field: &str| !is_locked && !locked_fields.iter().any(|f| f == field);
    AggregateMetadata {
        run_time_ticks: children
            .iter()
            .filter(|c| !c.is_folder)
            .map(|c| c.run_time_ticks.unwrap_or(0))
            .fold(0, i64::wrapping_add),
        genres: unlocked("Genres")
            .then(|| distinct_values(children.iter().filter_map(|c| c.genres.as_deref()))),
        studios: unlocked("Studios")
            .then(|| distinct_values(children.iter().filter_map(|c| c.studios.as_deref()))),
        update_rating: unlocked("OfficialRating"),
    }
}

// ---- The refresh flow (`PlaylistService`, `RefreshQueueService`) ----

/// What a refresh asks the library for (`GetAllUserMedia`'s query).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMediaQuery {
    /// The item kinds (`MediaTypeConverter.GetBaseItemKindsFromMediaTypes`).
    pub kinds: Vec<BaseItemKind>,
    /// Whether virtual items count (`UsesLibraryNameRule`).
    pub include_virtual_items: bool,
    /// Whether the extras of the user's movies, series, seasons and music
    /// videos join the pool (`IncludeExtras`, `LibraryManagerHelper.FetchExtras`).
    pub include_extras: bool,
    /// Whether box sets, playlists and Live TV channels are read apart, with
    /// the user's own scope only, after the other kinds (a collection's
    /// `GetAllMedia`: they sit outside the libraries' folders).
    pub split_unscoped: bool,
}

/// The kinds a collection's pool reads outside the libraries' scope
/// (`CollectionService.GetAllMedia`'s `unscopedKinds`).
const UNSCOPED_KINDS: [BaseItemKind; 3] = [
    BaseItemKind::BoxSet,
    BaseItemKind::Playlist,
    BaseItemKind::LiveTvChannel,
];

/// A user's pool: the item ids, extras last, and the series owning each
/// extra of a series or season.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserMedia {
    /// The items, each once.
    pub ids: Vec<Uuid>,
    /// `(extra, series)` for every extra a series or season owns.
    pub extra_owner_series: Vec<(Uuid, Uuid)>,
}

/// Where a refresh reads a user's pool (`GetAllUserMediaForPlaylist`).
#[async_trait]
pub trait PlaylistMediaSource: Send + Sync {
    /// The items `query` selects for `user`.
    ///
    /// # Errors
    /// The library could not be read.
    async fn user_media(
        &self,
        user: &Arc<UserEntity>,
        query: &UserMediaQuery,
    ) -> Result<UserMedia, ServiceError>;
}

fn _assert_object_safe_media_source(_: &dyn PlaylistMediaSource) {}

/// The parent kinds that own extras (`LibraryManagerHelper.ExtrasParentKinds`).
const EXTRAS_PARENT_KINDS: [BaseItemKind; 4] = [
    BaseItemKind::Movie,
    BaseItemKind::Series,
    BaseItemKind::Season,
    BaseItemKind::MusicVideo,
];

/// Every extra type (`BaseItem.GetExtras()` reads them all).
const ALL_EXTRA_TYPES: [ExtraType; 12] = [
    ExtraType::Unknown,
    ExtraType::Clip,
    ExtraType::Trailer,
    ExtraType::BehindTheScenes,
    ExtraType::DeletedScene,
    ExtraType::Interview,
    ExtraType::Scene,
    ExtraType::Sample,
    ExtraType::ThemeSong,
    ExtraType::ThemeVideo,
    ExtraType::Featurette,
    ExtraType::Short,
];

/// [`PlaylistMediaSource`] over the library: `InternalItemsQuery(user) {
/// IncludeItemTypes, Recursive }` with `ApplyVirtualItemQueryScope`, then
/// `FetchExtras`.
///
/// Upstream scopes a query without virtual items to the libraries' physical
/// folders the user may see, skipping `/livetv/` recording locations; here
/// the repository's own user scope (the user's visible libraries) applies,
/// which leaves Live TV recordings in a pool that holds their kinds.
pub struct LibraryMediaSource {
    library: Arc<dyn LibraryManager>,
}

impl LibraryMediaSource {
    /// The source over `library`.
    #[must_use]
    pub fn new(library: Arc<dyn LibraryManager>) -> Self {
        Self { library }
    }

    /// `FetchExtras`: the extras of the user's movies, series, seasons and
    /// music videos, those already in `seen` left out, in their parents'
    /// order, with the series of each extra a series or season owns.
    async fn extras(
        &self,
        user: &Arc<UserEntity>,
        seen: &mut HashSet<Uuid>,
        media: &mut UserMedia,
    ) -> Result<(), ServiceError> {
        let mut parents_query = InternalItemsQuery {
            include_item_types: EXTRAS_PARENT_KINDS.to_vec(),
            recursive: true,
            is_virtual_item: Some(false),
            ..InternalItemsQuery::default()
        };
        parents_query.set_user(Arc::clone(user));
        let parents = self.library.get_item_list(&parents_query).await?;
        if parents.is_empty() {
            return Ok(());
        }
        let owner_groups = self.library.get_extra_owner_ids_batch(&parents).await?;
        // Each owner id → the first parent it belongs to, and that parent's
        // series (a series' own id, a season's series).
        let mut owner_parent: HashMap<Uuid, (usize, Option<Uuid>)> = HashMap::new();
        for (index, parent) in parents.iter().enumerate() {
            let Ok(parent_id) = Uuid::parse_str(&parent.id) else {
                continue;
            };
            let series = if parent.type_.ends_with(".Series") {
                Some(parent_id)
            } else if parent.type_.ends_with(".Season") {
                parent
                    .series_id
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .filter(|s| !s.is_nil())
            } else {
                None
            };
            let owners = owner_groups
                .get(&parent_id)
                .cloned()
                .unwrap_or_else(|| vec![parent_id]);
            for owner in owners {
                owner_parent.entry(owner).or_insert((index, series));
            }
        }
        let extras_query = InternalItemsQuery {
            owner_ids: owner_parent.keys().copied().collect(),
            extra_types: ALL_EXTRA_TYPES.to_vec(),
            ..InternalItemsQuery::default()
        };
        let mut extras: Vec<(usize, Uuid, Option<Uuid>)> = self
            .library
            .get_item_list(&extras_query)
            .await?
            .iter()
            .filter_map(|extra| {
                let id = Uuid::parse_str(&extra.id).ok()?;
                let owner = Uuid::parse_str(extra.owner_id.as_deref()?).ok()?;
                let (index, series) = owner_parent.get(&owner)?;
                Some((*index, id, *series))
            })
            .collect();
        extras.sort_by_key(|(index, _, _)| *index);
        let mut added = 0_usize;
        for (_, id, series) in extras {
            if seen.insert(id) {
                media.ids.push(id);
                added += 1;
                if let Some(series) = series {
                    media.extra_owner_series.push((id, series));
                }
            }
        }
        tracing::debug!(
            extras = added,
            parents = parents.len(),
            "SmartLists: fetched the extras of parent items"
        );
        Ok(())
    }
}

#[async_trait]
impl PlaylistMediaSource for LibraryMediaSource {
    async fn user_media(
        &self,
        user: &Arc<UserEntity>,
        query: &UserMediaQuery,
    ) -> Result<UserMedia, ServiceError> {
        let (unscoped, kinds): (Vec<BaseItemKind>, Vec<BaseItemKind>) = if query.split_unscoped {
            query
                .kinds
                .iter()
                .partition(|kind| UNSCOPED_KINDS.contains(kind))
        } else {
            (Vec::new(), query.kinds.clone())
        };
        let mut ids = Vec::new();
        if !kinds.is_empty() {
            let mut items_query = InternalItemsQuery {
                include_item_types: kinds,
                recursive: true,
                is_virtual_item: (!query.include_virtual_items).then_some(false),
                ..InternalItemsQuery::default()
            };
            items_query.set_user(Arc::clone(user));
            ids = self.library.get_item_ids(&items_query).await?;
        }
        let scoped = ids.len();
        if !unscoped.is_empty() {
            let mut unscoped_query = InternalItemsQuery {
                include_item_types: unscoped,
                recursive: true,
                ..InternalItemsQuery::default()
            };
            unscoped_query.set_user(Arc::clone(user));
            let mut listed: HashSet<Uuid> = ids.iter().copied().collect();
            ids.extend(
                self.library
                    .get_item_ids(&unscoped_query)
                    .await?
                    .into_iter()
                    .filter(|id| listed.insert(*id)),
            );
        }
        let mut media = UserMedia {
            ids,
            extra_owner_series: Vec::new(),
        };
        // Extras belong to library items only; containers have none.
        if query.include_extras && (scoped > 0 || !query.split_unscoped) {
            let mut seen: HashSet<Uuid> = media.ids.iter().copied().collect();
            self.extras(user, &mut seen, &mut media).await?;
        }
        Ok(media)
    }
}

/// What one refresh of one user's playlist came to
/// (`ProcessPlaylistRefreshAsync`'s tuple).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshOutcome {
    /// Whether it succeeded.
    pub success: bool,
    /// What happened, upstream's message.
    pub message: String,
    /// The user's Jellyfin playlist (`N` form), or empty.
    pub jellyfin_playlist_id: String,
}

impl RefreshOutcome {
    pub(super) fn ok(message: String, jellyfin_playlist_id: String) -> Self {
        Self {
            success: true,
            message,
            jellyfin_playlist_id,
        }
    }

    pub(super) fn failed(message: String) -> Self {
        Self {
            success: false,
            message,
            jellyfin_playlist_id: String::new(),
        }
    }
}

/// `RuntimeCalculator.CalculateTotalRuntimeMinutes`: the minutes of the
/// entries with a runtime; `None` when none has one.
#[must_use]
pub fn total_runtime_minutes<'a>(
    entries: impl IntoIterator<Item = Option<&'a BaseItemEntity>>,
) -> Option<f64> {
    let mut ticks: Option<i128> = None;
    for row in entries.into_iter().flatten() {
        if let Some(t) = row.run_time_ticks {
            *ticks.get_or_insert(0) += i128::from(t);
        }
    }
    // TimeSpan.FromTicks(t).TotalMinutes, summed.
    #[allow(clippy::cast_precision_loss)]
    ticks.map(|t| t as f64 / 600_000_000.0)
}

/// `MetadataHelper.ApplyCustomMetadataAsync`'s tags: trimmed, blank ones
/// dropped, each once case-blind.
#[must_use]
pub fn custom_tags(tags: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    tags.iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .filter(|t| seen.insert(ordinal_ignore_case_key(t)))
        .map(str::to_owned)
        .collect()
}

/// `string.IsNullOrWhiteSpace(v) ? null : v`.
pub(super) fn non_blank(value: Option<&String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty()).cloned()
}

/// The `MetadataField` names a record's locks compare by.
fn locked_field_names(record: &SmartPlaylistRecord) -> Vec<String> {
    record
        .locked_fields
        .iter()
        .map(|f| format!("{f:?}"))
        .collect()
}

/// Whether `record` is tethered to the smart list `id` (case-blind).
fn tethered_to(record: &SmartPlaylistRecord, id: &str) -> bool {
    record
        .smart_list_id
        .as_deref()
        .is_some_and(|t| equals_ordinal_ignore_case(t, id))
}

/// The id of a stored Jellyfin playlist id, when it parses.
pub(super) fn playlist_guid(id: Option<&str>) -> Option<Uuid> {
    id.filter(|i| !i.is_empty()).and_then(parse_dotnet_guid)
}

/// The rule evaluation's seams over the extension context: the refresh
/// cache's managers and the prefilters' queries.
pub(super) fn evaluation_seams(cx: &ExtensionContext) -> (CatalogServices, PrefilterContext) {
    let services = CatalogServices {
        catalog: Arc::clone(&cx.smart_list_catalog),
        library: Arc::new(LibraryVisibility(Arc::clone(&cx.library))),
        user_data: Arc::clone(&cx.user_data),
        users: Arc::clone(&cx.users),
        virtual_folders: Arc::clone(&cx.virtual_folders),
    };
    let mut prefilter = PrefilterContext::new(Some(Arc::clone(&cx.library)));
    prefilter.localization = Some(Arc::clone(&cx.localization));
    prefilter.users = Some(Arc::clone(&cx.users));
    prefilter.items.clone_from(&cx.item_repository);
    prefilter.streams.clone_from(&cx.media_streams);
    (services, prefilter)
}

/// `PlaylistService` and the refresh queue's per-playlist part
/// (`RefreshQueueService.ProcessPlaylistRefreshAsync`,
/// `ProcessPlaylistForUserAsync`), over the seams.
pub struct PlaylistRefresher {
    playlists: Arc<dyn SmartPlaylistStore>,
    media: Arc<dyn PlaylistMediaSource>,
    users: Arc<dyn UserManager>,
    user_data: Arc<dyn UserDataManager>,
    plugins: Arc<dyn PluginManager>,
    store: Arc<SmartListStore>,
    services: CatalogServices,
    prefilter: PrefilterContext,
}

impl PlaylistRefresher {
    /// The refresher over these seams; `prefilter` carries the prefilters'
    /// queries (its user, media types and pool are filled per refresh).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        playlists: Arc<dyn SmartPlaylistStore>,
        media: Arc<dyn PlaylistMediaSource>,
        users: Arc<dyn UserManager>,
        user_data: Arc<dyn UserDataManager>,
        plugins: Arc<dyn PluginManager>,
        store: Arc<SmartListStore>,
        services: CatalogServices,
        prefilter: PrefilterContext,
    ) -> Self {
        Self {
            playlists,
            media,
            users,
            user_data,
            plugins,
            store,
            services,
            prefilter,
        }
    }

    /// The refresher over the extension context's seams and `store`.
    #[must_use]
    pub fn from_context(cx: &ExtensionContext, store: Arc<SmartListStore>) -> Self {
        let (services, prefilter) = evaluation_seams(cx);
        Self::new(
            Arc::clone(&cx.smart_playlists),
            Arc::new(LibraryMediaSource::new(Arc::clone(&cx.library))),
            Arc::clone(&cx.users),
            Arc::clone(&cx.user_data),
            Arc::clone(&cx.plugins),
            store,
            services,
            prefilter,
        )
    }

    /// The plugin configuration, its defaults when unreadable.
    async fn config(&self) -> SmartListsConfig {
        match self.plugins.get_plugin_configuration(EXTENSION_ID).await {
            Ok(bytes) if !bytes.is_empty() => serde_json::from_slice(&bytes).unwrap_or_default(),
            _ => SmartListsConfig::default(),
        }
    }

    /// `NameFormatter`'s prefix and suffix.
    fn affixes(config: &SmartListsConfig) -> NameAffixes {
        NameAffixes::new(&config.playlist_name_prefix, &config.playlist_name_suffix)
    }

    /// `PlaylistStore.SaveAsync`, which also folds the users into the
    /// mappings of `playlist` as the upstream save does in place.
    fn save(&self, playlist: &mut SmartPlaylistDto) -> Result<(), ServiceError> {
        let saved = self
            .store
            .save_playlist(playlist.clone())
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        *playlist = saved;
        Ok(())
    }

    /// The save callback's `try { await saveCallback(dto) } catch { warn }`.
    fn save_or_warn(&self, playlist: &mut SmartPlaylistDto, what: &str) {
        if let Err(error) = self.save(playlist) {
            tracing::warn!(
                playlist = %playlist.common.name,
                %error,
                "SmartLists: failed to save {what}, but continuing with operation"
            );
        }
    }

    // ---- The refresh queue's part ----

    /// One refresh of every user's playlist of `playlist`, outside the
    /// queue: [`Self::refresh_in_drain`] in a drain of its own.
    ///
    /// # Errors
    /// As [`Self::refresh_in_drain`].
    pub async fn refresh(&self, playlist: SmartPlaylistDto) -> Result<(), ServiceError> {
        self.refresh_in_drain(playlist, None, &mut Drain::detached(), None)
            .await
    }

    /// `RefreshQueueService.ProcessPlaylistRefreshAsync`: each user's
    /// playlist of `playlist` is refreshed in turn, an all-users playlist
    /// first expanded to every user. A refresh for `triggering_user_ids`
    /// (a user-data change) only refreshes those users' copies of an
    /// all-users playlist, unless a rule reads one of them for everyone.
    /// Every user reads through `drain`'s caches.
    ///
    /// # Errors
    /// A playlist with no valid user, or a user's refresh that failed
    /// ("Playlist refresh failed for user …"); the users after it are not
    /// refreshed.
    #[tracing::instrument(skip_all, fields(smart_list = playlist.common.id.as_deref().unwrap_or_default()))]
    pub async fn refresh_in_drain(
        &self,
        mut playlist: SmartPlaylistDto,
        triggering_user_ids: Option<&[String]>,
        drain: &mut Drain,
        progress: Option<&ProgressFn>,
    ) -> Result<(), ServiceError> {
        let mut narrowed: Option<Vec<UserPlaylistMapping>> = None;
        if playlist.all_users {
            let users = self.users.get_users().await?;
            expand_all_users(
                &mut playlist,
                &sort_users(users.iter().map(|u| (u.id.as_str(), u.username.as_str()))),
            );
            if let Some(triggering) = triggering_user_ids.filter(|t| !t.is_empty())
                && let Some(mappings) = playlist.user_playlists.as_deref()
            {
                let triggering: Vec<String> = triggering
                    .iter()
                    .filter(|u| !u.is_empty() && parse_dotnet_guid(u).is_some())
                    .map(|u| normalize_user_id(u))
                    .collect();
                // A rule like "Is Favorite for user B" reads B's data for
                // every user's copy.
                if !has_rule_pinned_to_any_user(&playlist, &triggering) {
                    narrowed = Some(
                        mappings
                            .iter()
                            .filter(|m| {
                                !m.user_id.is_empty() && {
                                    let user = normalize_user_id(&m.user_id);
                                    triggering
                                        .iter()
                                        .any(|t| equals_ordinal_ignore_case(t, &user))
                                }
                            })
                            .cloned()
                            .collect(),
                    );
                }
            }
        }
        if narrowed.as_ref().is_some_and(Vec::is_empty) {
            tracing::debug!(playlist = %playlist.common.name, "SmartLists: skipping all-users playlist because no triggering users matched current users");
            return Ok(());
        }
        let mappings = narrowed
            .or_else(|| playlist.user_playlists.clone())
            .unwrap_or_default();
        if !mappings.is_empty() {
            let mut valid = 0_usize;
            for mapping in &mappings {
                let Some(user_id) = parse_user(&mapping.user_id) else {
                    tracing::warn!(playlist = %playlist.common.name, "SmartLists: skipping an invalid user id in UserPlaylists");
                    continue;
                };
                let Some(user) = self.users.get_user_by_id(user_id).await? else {
                    tracing::warn!(user_id = %user_id, playlist = %playlist.common.name, "SmartLists: user not found for playlist, skipping");
                    continue;
                };
                self.refresh_for_user(&mut playlist, user_id, user, drain, progress)
                    .await?;
                valid += 1;
            }
            if valid == 0 {
                tracing::warn!(
                    playlist = %playlist.common.name,
                    users = mappings.len(),
                    "SmartLists: playlist had no valid users to refresh (all were invalid or missing)"
                );
            }
            Ok(())
        } else if let Some(user_id) = playlist_user_id(&playlist) {
            let Some(user) = self.users.get_user_by_id(user_id).await? else {
                tracing::warn!(user_id = %user_id, playlist = %playlist.common.name, "SmartLists: user not found for playlist, skipping refresh for this user");
                return Ok(());
            };
            self.refresh_for_user(&mut playlist, user_id, user, drain, progress)
                .await
        } else {
            Err(ServiceError::invalid_input(format!(
                "Invalid user ID for playlist {}",
                playlist.common.name
            )))
        }
    }

    /// `ProcessPlaylistForUserAsync`: the user's pool (read once per drain
    /// for each [`MediaTypesKey`]), then the refresh, saving the list
    /// through the store. A written playlist makes the drain's
    /// `Playlist`-typed pools stale.
    async fn refresh_for_user(
        &self,
        playlist: &mut SmartPlaylistDto,
        user_id: Uuid,
        user: UserEntity,
        drain: &mut Drain,
        progress: Option<&ProgressFn>,
    ) -> Result<(), ServiceError> {
        drain.apply_pending();
        let user = Arc::new(user);
        let config = self.config().await;
        let affixes = Self::affixes(&config);
        let mut prefilter = self.prefilter.clone();
        prefilter.affixes = Arc::new(affixes.clone());
        let cx = EvaluationContext {
            services: self.services.clone(),
            prefilter,
            processing_batch_size: config.processing_batch_size,
        };
        let key = MediaTypesKey::create(&playlist.common.media_types, Some(&playlist.common));
        let media = if let Some(media) = drain.pool(user_id, &key) {
            tracing::debug!(playlist = %playlist.common.name, items = media.len(), "SmartLists: retrieved pool from the drain's cache");
            media.clone()
        } else {
            tracing::debug!(playlist = %playlist.common.name, media_types = %key, "SmartLists: cache miss for media types, fetching media");
            let media = self
                .user_media(
                    &user,
                    &playlist.common.media_types,
                    Some(&playlist.common),
                    playlist.common.include_extras,
                    &playlist.common.name,
                    drain.cache(user_id),
                )
                .await?;
            drain.set_pool(user_id, key, media.clone());
            media
        };
        if let Some(progress) = progress {
            progress(0, media.len());
        }
        let outcome = self
            .process_with_cached_media(
                playlist,
                user_id,
                &user,
                &media,
                drain.cache(user_id),
                &cx,
                &affixes,
                progress,
            )
            .await?;
        drain.invalidate_container_media("Playlist");
        if outcome.success {
            tracing::info!(playlist = %playlist.common.name, user_id = %user_id, outcome = %outcome.message, "SmartLists: refreshed playlist");
            Ok(())
        } else {
            Err(ServiceError::backend(format!(
                "Playlist refresh failed for user {}: {}",
                user.username, outcome.message
            )))
        }
    }

    /// `GetAllUserMediaForPlaylist`: the media types checked, then the pool,
    /// whose extras' series go into `cache`.
    async fn user_media(
        &self,
        user: &Arc<UserEntity>,
        media_types: &[String],
        list: Option<&SmartListCommon>,
        include_extras: bool,
        name: &str,
        cache: &mut RefreshCache,
    ) -> Result<Vec<Uuid>, ServiceError> {
        validate_playlist_media_types(media_types, name)
            .map_err(|e| ServiceError::invalid_input(e.to_string()))?;
        let kinds = base_item_kinds_from_media_types(media_types, list)
            .map_err(|e| ServiceError::invalid_input(e.to_string()))?;
        let media = self
            .media
            .user_media(
                user,
                &UserMediaQuery {
                    kinds,
                    include_virtual_items: uses_library_name_rule(list),
                    include_extras,
                    split_unscoped: false,
                },
            )
            .await?;
        for (extra, series) in &media.extra_owner_series {
            cache.set_extra_owner_series(*extra, *series);
        }
        Ok(media.ids)
    }

    // ---- PlaylistService ----

    /// `ProcessPlaylistRefreshWithCachedMediaAsync`: the refresh, then
    /// `LastRefreshed` stamped and the list saved when it succeeded.
    ///
    /// # Errors
    /// The final save failed (upstream's callback throws there).
    #[allow(clippy::too_many_arguments)]
    pub async fn process_with_cached_media(
        &self,
        playlist: &mut SmartPlaylistDto,
        user_id: Uuid,
        user: &Arc<UserEntity>,
        media: &[Uuid],
        cache: &mut RefreshCache,
        cx: &EvaluationContext,
        affixes: &NameAffixes,
        progress: Option<&ProgressFn>,
    ) -> Result<RefreshOutcome, ServiceError> {
        let outcome = self
            .process_refresh(playlist, user_id, user, media, cache, cx, affixes, progress)
            .await;
        if outcome.success {
            playlist.common.last_refreshed = Some(JsonDateTime::from_utc(chrono::Utc::now()));
            self.save(playlist)?;
        }
        Ok(outcome)
    }

    /// `ProcessPlaylistRefreshAsync`, its `catch` included.
    #[allow(clippy::too_many_arguments)]
    async fn process_refresh(
        &self,
        playlist: &mut SmartPlaylistDto,
        user_id: Uuid,
        user: &Arc<UserEntity>,
        media: &[Uuid],
        cache: &mut RefreshCache,
        cx: &EvaluationContext,
        affixes: &NameAffixes,
        progress: Option<&ProgressFn>,
    ) -> RefreshOutcome {
        if !playlist.common.enabled {
            tracing::debug!(playlist = %playlist.common.name, "SmartLists: smart playlist is disabled, skipping refresh");
            return RefreshOutcome::ok("Playlist is disabled".to_owned(), String::new());
        }
        match self
            .try_process_refresh(playlist, user_id, user, media, cache, cx, affixes, progress)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::error!(playlist = %playlist.common.name, %error, "SmartLists: error processing playlist refresh");
                RefreshOutcome::failed(format!(
                    "Error processing playlist '{}': {error}",
                    playlist.common.name
                ))
            }
        }
    }

    /// The body of `ProcessPlaylistRefreshAsync`'s `try`.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn try_process_refresh(
        &self,
        playlist: &mut SmartPlaylistDto,
        user_id: Uuid,
        user: &Arc<UserEntity>,
        media: &[Uuid],
        cache: &mut RefreshCache,
        cx: &EvaluationContext,
        affixes: &NameAffixes,
        progress: Option<&ProgressFn>,
    ) -> Result<RefreshOutcome, ServiceError> {
        let name = playlist.common.name.clone();
        let mut smart_list = SmartList::from_playlist(playlist).map_err(list_error)?;
        tracing::debug!(playlist = %name, items = media.len(), "SmartLists: found total media items for user");

        // Upstream pre-fetches the external lists the rules (bumpers' too)
        // name and leaves the playlist unchanged when one cannot be read.
        // TODO(smart-lists): external lists — no list is fetched yet
        // (`ExternalListService`), so a list naming one is never written.
        let mut sets: Vec<ExpressionSet> =
            playlist.common.expression_sets.clone().unwrap_or_default();
        if let Some(bumper_sets) = playlist
            .bumpers
            .as_ref()
            .and_then(|b| b.expression_sets.as_ref())
        {
            sets.extend(bumper_sets.iter().cloned());
        }
        let requirements = FieldRequirements::analyze(&sets, None, None);
        if !requirements.external_list_urls.is_empty() {
            let message = format!(
                "Could not fetch external list(s) {}; playlist '{name}' was left unchanged",
                requirements.external_list_urls.join(", ")
            );
            tracing::warn!(playlist = %name, "SmartLists: {message}");
            return Ok(RefreshOutcome::failed(message));
        }
        // TODO(smart-lists): SimilarTo scoring is not ported. Evaluating the
        // other rules alone would write a list wider than upstream's (a
        // group's SimilarTo narrows it), so the playlist is left unchanged, as
        // for an external list that cannot be read.
        if !requirements.similar_to_expressions.is_empty() {
            let message = format!(
                "'Similar To' rules are not supported yet; playlist '{name}' was left unchanged"
            );
            tracing::warn!(playlist = %name, "SmartLists: {message}");
            return Ok(RefreshOutcome::failed(message));
        }

        let new_items = smart_list
            .filter_playlist_items(media, user_id, cache, cx, progress)
            .await
            .map_err(list_error)?;
        let media_set: HashSet<Uuid> = media.iter().copied().collect();
        let mut seen = HashSet::new();
        let main_ids: Vec<Uuid> = new_items
            .into_iter()
            .filter(|id| seen.insert(*id) && media_set.contains(id))
            .collect();

        // Bumpers may repeat, so the woven list is never de-duplicated.
        let mut final_ids = main_ids.clone();
        if let Some(bumpers) = playlist.bumpers.as_ref()
            && bumpers
                .expression_sets
                .as_ref()
                .is_some_and(|s| !s.is_empty())
            && !main_ids.is_empty()
        {
            let pools = self
                .bumper_pools(playlist, bumpers, user_id, user, cache, cx, &main_ids)
                .await;
            let bumper_count: usize = pools.iter().map(Vec::len).sum();
            if bumper_count > 0 {
                // Clamped as well as validated: stored lists are never re-validated.
                let break_size = bumpers.break_size.clamp(1, BumperConfigDto::MAX_BREAK_SIZE);
                let interval = bumpers.interval.max(1);
                final_ids = weave_bumpers(
                    &main_ids,
                    &pools,
                    usize::try_from(interval).unwrap_or(1),
                    usize::try_from(break_size).unwrap_or(1),
                );
                tracing::debug!(playlist = %name, main = main_ids.len(), pooled = bumper_count, total = final_ids.len(), "SmartLists: wove bumpers into playlist");
            } else {
                tracing::debug!(playlist = %name, "SmartLists: bumper rules matched no items; writing playlist without bumpers");
            }
        }

        let children: Vec<BaseItemEntity> = final_ids
            .iter()
            .filter_map(|id| cache.row(*id).cloned())
            .collect();
        playlist.common.item_count = Some(i32::try_from(final_ids.len()).unwrap_or(i32::MAX));
        playlist.common.total_runtime_minutes =
            total_runtime_minutes(final_ids.iter().map(|id| cache.row(*id)));

        let user_n = normalize_uuid(user_id);
        let id_for_user = match playlist.user_playlists.as_deref() {
            Some(mappings) if !mappings.is_empty() => {
                find_mapping(playlist, &user_n).and_then(|m| m.jellyfin_playlist_id.clone())
            }
            _ => playlist.jellyfin_playlist_id.clone(),
        };
        let mut existing = match playlist_guid(id_for_user.as_deref()) {
            Some(id) => self.playlists.smart_playlist(id).await?,
            None => None,
        };
        // Recovery: a stale stored id finds the user's playlist by its tether.
        let mut recovered = false;
        if existing.is_none()
            && let Some(list_id) = playlist.common.id.as_deref().filter(|i| !i.is_empty())
        {
            existing = self
                .playlists
                .tethered_smart_playlists(list_id)
                .await?
                .into_iter()
                .find(|p| p.owner_user_id == Some(user_id));
            if let Some(found) = &existing {
                recovered = true;
                tracing::info!(playlist = %found.name, playlist_id = %found.id, user_id = %user_id, "SmartLists: recovered playlist via SmartLists provider ID; stored Jellyfin playlist ID was stale");
            }
        }

        let smart_name = affixes.format(&name);
        let count = final_ids.len();
        if let Some(min_items) = playlist.common.min_items.filter(|m| *m > 0)
            && i64::try_from(count).unwrap_or(i64::MAX) < i64::from(min_items)
        {
            if let Some(found) = &existing {
                tracing::info!(playlist = %name, count, min_items, "SmartLists: smart playlist is below its minimum, deleting Jellyfin playlist");
                self.playlists.delete_smart_playlist(found.id).await?;
                cache.on_container_removed(found.id);
            }
            self.clear_mapping(playlist, &user_n);
            self.save_or_warn(playlist, "playlist DTO");
            return Ok(RefreshOutcome::ok(
                format!(
                    "Playlist '{smart_name}' has {count} item(s), below its minimum of {min_items} - hidden"
                ),
                String::new(),
            ));
        }

        if let Some(found) = existing {
            self.update_existing(
                playlist,
                &found,
                &smart_name,
                user_id,
                &final_ids,
                &children,
            )
            .await?;
            if recovered {
                self.set_mapping(playlist, &user_n, found.id.simple().to_string());
                self.save_or_warn(playlist, "recovered Jellyfin playlist ID");
            }
            self.delete_orphaned_tethered(playlist, user_id, found.id, cache)
                .await;
            let current = self
                .playlists
                .smart_playlist(found.id)
                .await?
                .map_or(smart_name, |p| p.name);
            cache.on_playlist_written(written(playlist, found.id, &current, user_id, &final_ids));
            return Ok(RefreshOutcome::ok(
                format!("Updated playlist '{current}' with {count} items"),
                found.id.simple().to_string(),
            ));
        }

        let Some(created) = self
            .create_new(playlist, &smart_name, user_id, &final_ids, &children)
            .await?
        else {
            tracing::error!(playlist = %smart_name, "SmartLists: failed to create playlist - no valid playlist ID returned");
            return Ok(RefreshOutcome::failed(format!(
                "Failed to create playlist '{smart_name}' - the playlist could not be retrieved after creation"
            )));
        };
        self.delete_orphaned_tethered(playlist, user_id, created, cache)
            .await;
        let created_n = created.simple().to_string();
        self.set_mapping(playlist, &user_n, created_n.clone());
        playlist.common.last_refreshed = Some(JsonDateTime::from_utc(chrono::Utc::now()));
        self.save_or_warn(playlist, "playlist DTO");
        cache.on_playlist_written(written(playlist, created, &smart_name, user_id, &final_ids));
        Ok(RefreshOutcome::ok(
            format!("Created playlist '{smart_name}' with {count} items"),
            created_n,
        ))
    }

    /// Clears the user's stored Jellyfin playlist (the min-items hide).
    fn clear_mapping(&self, playlist: &mut SmartPlaylistDto, user_n: &str) {
        let _ = self;
        match playlist.user_playlists.as_mut() {
            Some(mappings) if !mappings.is_empty() => {
                let key = ordinal_ignore_case_key(user_n);
                if let Some(mapping) = mappings
                    .iter_mut()
                    .find(|m| ordinal_ignore_case_key(&normalize_user_id(&m.user_id)) == key)
                {
                    mapping.jellyfin_playlist_id = None;
                }
                playlist
                    .jellyfin_playlist_id
                    .clone_from(&mappings[0].jellyfin_playlist_id);
            }
            _ => playlist.jellyfin_playlist_id = None,
        }
    }

    /// Stores the user's Jellyfin playlist, adding their mapping when it is
    /// missing, and keeps the legacy member at the first user's.
    fn set_mapping(&self, playlist: &mut SmartPlaylistDto, user_n: &str, playlist_id: String) {
        let _ = self;
        match playlist.user_playlists.as_mut() {
            Some(mappings) if !mappings.is_empty() => {
                let key = ordinal_ignore_case_key(user_n);
                if let Some(mapping) = mappings
                    .iter_mut()
                    .find(|m| ordinal_ignore_case_key(&normalize_user_id(&m.user_id)) == key)
                {
                    mapping.jellyfin_playlist_id = Some(playlist_id);
                } else {
                    tracing::warn!(user_id = user_n, playlist = %playlist.common.name, "SmartLists: user not found in UserPlaylists, adding mapping");
                    mappings.push(UserPlaylistMapping {
                        user_id: user_n.to_owned(),
                        jellyfin_playlist_id: Some(playlist_id),
                    });
                }
                playlist
                    .jellyfin_playlist_id
                    .clone_from(&mappings[0].jellyfin_playlist_id);
            }
            _ => playlist.jellyfin_playlist_id = Some(playlist_id),
        }
    }

    /// The save `UpdatePlaylistPublicStatusAsync` and `CreateNewPlaylistAsync`
    /// share: the entries, open access, media type and aggregate metadata,
    /// then the custom metadata (`ApplyCustomMetadataAsync`).
    fn content_save(
        playlist: &SmartPlaylistDto,
        record: &SmartPlaylistRecord,
        items: &[Uuid],
        children: &[BaseItemEntity],
    ) -> SmartPlaylistSave {
        let aggregate = aggregate_metadata(children, record.is_locked, &locked_field_names(record));
        SmartPlaylistSave {
            id: record.id,
            open_access: Some(playlist.public),
            media_type: Some(determine_playlist_media_type(playlist)),
            items: Some(items.to_vec()),
            run_time_ticks: Some(aggregate.run_time_ticks),
            genres: aggregate.genres,
            studios: aggregate.studios,
            rerate: aggregate.update_rating,
            custom: Some(SmartPlaylistCustomMetadata {
                sort_title: non_blank(playlist.common.sort_title.as_ref()),
                overview: non_blank(playlist.common.overview.as_ref()),
                tags: playlist.common.tags.as_deref().map(custom_tags),
            }),
            ..SmartPlaylistSave::default()
        }
    }

    /// The existing playlist's update: name, owner, open access and tether
    /// when changed, then `UpdatePlaylistPublicStatusAsync`.
    async fn update_existing(
        &self,
        playlist: &SmartPlaylistDto,
        found: &SmartPlaylistRecord,
        smart_name: &str,
        user_id: Uuid,
        items: &[Uuid],
        children: &[BaseItemEntity],
    ) -> Result<(), ServiceError> {
        let mut save = Self::content_save(playlist, found, items, children);
        if found.name != smart_name {
            tracing::debug!(from = %found.name, to = smart_name, "SmartLists: playlist name changing");
            save.name = Some(smart_name.to_owned());
        }
        if found.owner_user_id != Some(user_id) {
            save.owner_user_id = Some(user_id);
        }
        // Retro-stamps the tether on playlists made before it existed.
        if let Some(list_id) = playlist.common.id.as_deref().filter(|i| !i.is_empty())
            && !tethered_to(found, list_id)
        {
            save.smart_list_id = ProviderIdChange::Set(list_id.to_owned());
        }
        self.playlists.save_smart_playlist(&save).await?;
        // TODO(smart-lists): images — ApplyPlaylistCoversAsync (custom images, the
        // generated cover and its badge) after the save.
        self.apply_favorite(playlist, found.id, user_id).await;
        Ok(())
    }

    /// `CreateNewPlaylistAsync`: an empty playlist, then its content and
    /// tether in one save. `None` when it cannot be read back.
    async fn create_new(
        &self,
        playlist: &SmartPlaylistDto,
        smart_name: &str,
        user_id: Uuid,
        items: &[Uuid],
        children: &[BaseItemEntity],
    ) -> Result<Option<Uuid>, ServiceError> {
        let id = self
            .playlists
            .create_smart_playlist(smart_name, user_id, playlist.public)
            .await?;
        let Some(record) = self.playlists.smart_playlist(id).await? else {
            tracing::warn!(playlist_id = %id, "SmartLists: failed to retrieve newly created playlist");
            return Ok(None);
        };
        let mut save = Self::content_save(playlist, &record, items, children);
        if let Some(list_id) = playlist.common.id.as_deref().filter(|i| !i.is_empty()) {
            save.smart_list_id = ProviderIdChange::Set(list_id.to_owned());
        }
        self.playlists.save_smart_playlist(&save).await?;
        // TODO(smart-lists): images — ApplyPlaylistCoversAsync for the new playlist.
        self.apply_favorite(playlist, id, user_id).await;
        Ok(Some(id))
    }

    /// `ApplyCustomMetadataAsync`'s favorite: the user's flag on the
    /// playlist, when the list manages it. A failure is logged.
    async fn apply_favorite(&self, playlist: &SmartPlaylistDto, item: Uuid, user_id: Uuid) {
        apply_favorite(
            self.user_data.as_ref(),
            playlist.common.favorite,
            item,
            user_id,
        )
        .await;
    }

    /// `GetBumperPools`: the bumper rules run as a list of their own over
    /// the user's pool with extras, sorted by the bumper order, then split
    /// per rule group when the groups take turns. Main items never become
    /// bumpers. Any failure means no bumpers.
    #[allow(clippy::too_many_arguments)]
    async fn bumper_pools(
        &self,
        playlist: &SmartPlaylistDto,
        bumpers: &BumperConfigDto,
        user_id: Uuid,
        user: &Arc<UserEntity>,
        cache: &mut RefreshCache,
        cx: &EvaluationContext,
        main_ids: &[Uuid],
    ) -> Vec<Vec<Uuid>> {
        let name = &playlist.common.name;
        let media_types = bumpers.media_types.clone().unwrap_or_default();
        if let Err(error) =
            validate_unsupported_media_types(&media_types, &format!("{name} (Bumpers)"))
        {
            tracing::warn!(playlist = %name, %error, "SmartLists: skipping bumpers for playlist");
            return Vec::new();
        }
        let sets = bumpers.expression_sets.clone().unwrap_or_default();
        let sort_by = match bumpers.bumper_order.as_str() {
            "Name" => "Name",
            "ReleaseDate" => "ReleaseDate",
            _ => "Random",
        };
        let mut bumper = SmartPlaylistDto::new(&format!("{name} (Bumpers)"));
        bumper.common.id = Some(format!(
            "{}-bumpers",
            playlist
                .common
                .id
                .clone()
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string())
        ));
        bumper.common.expression_sets = Some(sets.clone());
        bumper.common.media_types.clone_from(&media_types);
        bumper.common.order = Some(OrderDto {
            name: None,
            sort_options: Some(vec![SortOption {
                sort_by: sort_by.to_owned(),
                sort_order: SortOrder::Ascending,
                group_by_field: None,
                within_group_order: None,
                air_block_window_days: None,
            }]),
        });
        // The parent's own playlists stay out of the pool's Playlists rules.
        bumper
            .jellyfin_playlist_id
            .clone_from(&playlist.jellyfin_playlist_id);
        bumper.user_playlists.clone_from(&playlist.user_playlists);
        // Extras are the archetypal bumper content.
        bumper.common.include_extras = true;
        let per_group = bumpers.alternate_rule_groups && sets.len() > 1;
        let pools = async {
            let mut list = SmartList::from_playlist(&bumper).map_err(list_error)?;
            list.track_rule_groups = per_group;
            let media = self
                .user_media(user, &media_types, Some(&bumper.common), true, &bumper.common.name, cache)
                .await?;
            let ids = list
                .filter_playlist_items(&media, user_id, cache, cx, None)
                .await
                .map_err(list_error)?;
            let main: HashSet<Uuid> = main_ids.iter().copied().collect();
            let matched: HashSet<Uuid> = media.iter().copied().collect();
            let (pools, unmapped) = split_bumper_pools(
                ids,
                per_group.then(|| list.item_group_mappings()),
                sets.len(),
                &main,
                |id| matched.contains(&id) && cache.row(id).is_some(),
            );
            if per_group {
                if unmapped > 0 {
                    tracing::debug!(playlist = %name, unmapped, "SmartLists: bumper items with no rule group mapping are left out");
                }
                for (group, pool) in pools.iter().enumerate() {
                    if pool.is_empty() {
                        tracing::debug!(playlist = %name, group = group + 1, "SmartLists: bumper rule group matched no items; it is left out of the rotation");
                    }
                }
            }
            Ok::<_, ServiceError>(pools)
        }
        .await;
        pools.unwrap_or_else(|error| {
            tracing::error!(playlist = %name, %error, "SmartLists: failed to build bumper pool; playlist will be written without bumpers");
            Vec::new()
        })
    }

    /// `DeleteOrphanedTetheredPlaylists`: the user's other playlists
    /// tethered to the list go. Failures are logged.
    async fn delete_orphaned_tethered(
        &self,
        playlist: &SmartPlaylistDto,
        user_id: Uuid,
        canonical: Uuid,
        cache: &mut RefreshCache,
    ) {
        let Some(list_id) = playlist.common.id.as_deref().filter(|i| !i.is_empty()) else {
            return;
        };
        let tethered = match self.playlists.tethered_smart_playlists(list_id).await {
            Ok(tethered) => tethered,
            Err(error) => {
                tracing::warn!(playlist = %playlist.common.name, %error, "SmartLists: failed to clean up orphaned duplicate playlists, continuing");
                return;
            }
        };
        for orphan in tethered
            .into_iter()
            .filter(|p| p.id != canonical && p.owner_user_id == Some(user_id))
        {
            tracing::warn!(playlist = %orphan.name, playlist_id = %orphan.id, smart_list = list_id, user_id = %user_id, "SmartLists: deleting orphaned duplicate playlist");
            match self.playlists.delete_smart_playlist(orphan.id).await {
                Ok(()) => cache.on_container_removed(orphan.id),
                Err(error) => {
                    tracing::warn!(playlist = %orphan.name, playlist_id = %orphan.id, %error, "SmartLists: failed to delete orphaned duplicate playlist, continuing with remaining orphans");
                }
            }
        }
    }

    /// `DeleteAsync`: deletes the one Jellyfin playlist `playlist` names.
    ///
    /// # Errors
    /// The playlist could not be read or deleted.
    pub async fn delete(&self, playlist: &SmartPlaylistDto) -> Result<(), ServiceError> {
        if playlist_user_id(playlist).is_none() {
            tracing::warn!(playlist = %playlist.common.name, "SmartLists: no user found for playlist; will attempt deletion anyway");
        }
        let Some(id) = playlist_guid(playlist.jellyfin_playlist_id.as_deref()) else {
            tracing::warn!(playlist = %playlist.common.name, "SmartLists: no Jellyfin playlist ID available for playlist; cannot delete Jellyfin playlist");
            return Ok(());
        };
        let Some(found) = self.playlists.smart_playlist(id).await? else {
            tracing::warn!(playlist_id = %id, "SmartLists: no Jellyfin playlist found by ID for deletion; it may have been deleted by hand");
            return Ok(());
        };
        tracing::info!(playlist = %found.name, playlist_id = %found.id, "SmartLists: deleting Jellyfin playlist");
        self.playlists.delete_smart_playlist(found.id).await
    }

    /// `DeleteAllJellyfinPlaylistsForUsersAsync`: every user's playlist
    /// goes, and each deleted one's id is cleared on `playlist`; a failed
    /// delete keeps its id. The caller saves the list.
    pub async fn delete_all_for_users(&self, playlist: &mut SmartPlaylistDto) {
        match playlist.user_playlists.clone() {
            Some(mappings) if !mappings.is_empty() => {
                let mut kept = mappings.clone();
                for (index, mapping) in mappings.iter().enumerate() {
                    if mapping
                        .jellyfin_playlist_id
                        .as_deref()
                        .is_none_or(str::is_empty)
                    {
                        continue;
                    }
                    match self.delete(&for_user(playlist, mapping)).await {
                        Ok(()) => kept[index].jellyfin_playlist_id = None,
                        Err(error) => {
                            tracing::warn!(user_id = %mapping.user_id, %error, "SmartLists: failed to delete Jellyfin playlist for user, continuing");
                        }
                    }
                }
                playlist
                    .jellyfin_playlist_id
                    .clone_from(&kept[0].jellyfin_playlist_id);
                playlist.user_playlists = Some(kept);
            }
            _ => {
                if playlist
                    .jellyfin_playlist_id
                    .as_deref()
                    .is_some_and(|i| !i.is_empty())
                {
                    match self.delete(playlist).await {
                        Ok(()) => playlist.jellyfin_playlist_id = None,
                        Err(error) => {
                            tracing::warn!(playlist = %playlist.common.name, %error, "SmartLists: failed to delete Jellyfin playlist");
                        }
                    }
                }
            }
        }
    }

    /// `DisableAsync`.
    pub async fn disable(&self, playlist: &mut SmartPlaylistDto) {
        self.delete_all_for_users(playlist).await;
        tracing::info!(playlist = %playlist.common.name, "SmartLists: disabled smart playlist");
    }

    /// `StripSmartName`: the list's own name back when the playlist's is the
    /// formatted one; `None` (and a warning) otherwise.
    fn strip_smart_name(
        record: &SmartPlaylistRecord,
        playlist: &SmartPlaylistDto,
        affixes: &NameAffixes,
    ) -> Option<String> {
        let expected = affixes.format(&playlist.common.name);
        if record.name == expected {
            Some(playlist.common.name.clone())
        } else {
            tracing::warn!(name = %record.name, expected = %expected, "SmartLists: playlist name doesn't match the expected smart format; skipping rename");
            None
        }
    }

    /// Hands one playlist back as an ordinary one: no tether, the smart
    /// name stripped.
    async fn untether(
        &self,
        record: &SmartPlaylistRecord,
        playlist: &SmartPlaylistDto,
        affixes: &NameAffixes,
    ) -> Result<(), ServiceError> {
        self.playlists
            .save_smart_playlist(&SmartPlaylistSave {
                id: record.id,
                name: Self::strip_smart_name(record, playlist, affixes),
                smart_list_id: ProviderIdChange::Remove,
                ..SmartPlaylistSave::default()
            })
            .await
        // TODO(smart-lists): images — RestoreUnbadgedCoversAsync after the save.
    }

    /// `RemoveSmartSuffixAsync`: keeps the playlist `playlist` names (and any
    /// other of the user's tethered to it) as an ordinary playlist. Without
    /// a user, every stored id and every tethered playlist of any owner.
    ///
    /// # Errors
    /// A playlist could not be read or saved.
    pub async fn remove_smart_suffix(
        &self,
        playlist: &SmartPlaylistDto,
    ) -> Result<(), ServiceError> {
        let affixes = Self::affixes(&self.config().await);
        let list_id = playlist.common.id.as_deref().filter(|i| !i.is_empty());
        let user = match playlist_user_id(playlist) {
            Some(id) => self.users.get_user_by_id(id).await?.map(|_| id),
            None => None,
        };
        let Some(user_id) = user else {
            tracing::warn!(playlist = %playlist.common.name, "SmartLists: no user found for playlist; clearing every stored playlist");
            let mut ids: Vec<&str> = playlist
                .jellyfin_playlist_id
                .as_deref()
                .into_iter()
                .collect();
            ids.extend(
                playlist
                    .user_playlists
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|m| m.jellyfin_playlist_id.as_deref()),
            );
            let mut handled = HashSet::new();
            for stored in ids {
                let Some(id) = playlist_guid(Some(stored)) else {
                    continue;
                };
                let Some(found) = self.playlists.smart_playlist(id).await? else {
                    continue;
                };
                if found.smart_list_id.is_some() && !list_id.is_some_and(|l| tethered_to(&found, l))
                {
                    tracing::warn!(playlist = %found.name, stored, "SmartLists: stored ID points at an item tethered to a different smart list; skipping");
                    continue;
                }
                self.untether(&found, playlist, &affixes).await?;
                handled.insert(found.id);
            }
            if let Some(list_id) = list_id {
                for found in self.playlists.tethered_smart_playlists(list_id).await? {
                    if handled.contains(&found.id) {
                        continue;
                    }
                    self.untether(&found, playlist, &affixes).await?;
                    tracing::info!(playlist = %found.name, playlist_id = %found.id, "SmartLists: stripped smart list tether from playlist via fallback sweep; stored ID was stale or mismatched");
                }
            }
            return Ok(());
        };

        let mut existing = None;
        if let Some(id) = playlist_guid(playlist.jellyfin_playlist_id.as_deref()) {
            existing = self.playlists.smart_playlist(id).await?;
            if existing.is_none() {
                tracing::warn!(playlist_id = %id, "SmartLists: no Jellyfin playlist found by ID for suffix removal; it may have been deleted by hand");
            }
        } else {
            tracing::warn!(playlist = %playlist.common.name, "SmartLists: no Jellyfin playlist ID available for playlist");
        }
        if let Some(found) = &existing
            && found.smart_list_id.is_some()
            && !list_id.is_some_and(|l| tethered_to(found, l))
        {
            tracing::warn!(playlist = %found.name, "SmartLists: stored ID points at an item tethered to a different smart list; skipping");
            existing = None;
        }
        if let Some(found) = &existing {
            tracing::info!(playlist = %found.name, playlist_id = %found.id, user_id = %user_id, "SmartLists: removing smart playlist");
            self.untether(found, playlist, &affixes).await?;
        }
        if let Some(list_id) = list_id {
            for found in self.playlists.tethered_smart_playlists(list_id).await? {
                if found.owner_user_id != Some(user_id)
                    || existing.as_ref().is_some_and(|e| e.id == found.id)
                {
                    continue;
                }
                self.untether(&found, playlist, &affixes).await?;
                tracing::info!(playlist = %found.name, playlist_id = %found.id, "SmartLists: stripped smart list tether from playlist via fallback sweep; stored ID was stale or mismatched");
            }
        }
        Ok(())
    }

    /// `RemoveSmartSuffixFromAllPlaylistsAsync`: every user's playlist kept.
    ///
    /// # Errors
    /// The legacy single playlist could not be kept (a user's failure is
    /// logged and the rest go on).
    pub async fn remove_smart_suffix_from_all(
        &self,
        playlist: &SmartPlaylistDto,
    ) -> Result<(), ServiceError> {
        match playlist.user_playlists.as_deref() {
            Some(mappings) if !mappings.is_empty() => {
                for mapping in mappings {
                    if mapping
                        .jellyfin_playlist_id
                        .as_deref()
                        .is_none_or(str::is_empty)
                    {
                        continue;
                    }
                    if let Err(error) = self.remove_smart_suffix(&for_user(playlist, mapping)).await
                    {
                        tracing::warn!(user_id = %mapping.user_id, %error, "SmartLists: failed to remove smart suffix from Jellyfin playlist for user, continuing");
                    }
                }
                Ok(())
            }
            _ => self.remove_smart_suffix(playlist).await,
        }
    }

    /// `DeleteSmartListAsync`: the Jellyfin playlists deleted or kept, then
    /// the list removed from the store.
    ///
    /// # Errors
    /// The kept playlist could not be saved, or the store could not delete.
    pub async fn delete_smart_list(
        &self,
        id: Uuid,
        playlist: &mut SmartPlaylistDto,
        delete_jellyfin_list: bool,
    ) -> Result<(), ServiceError> {
        if delete_jellyfin_list {
            self.delete_all_for_users(playlist).await;
            tracing::info!(playlist = %playlist.common.name, "SmartLists: deleted smart playlist");
        } else {
            self.remove_smart_suffix_from_all(playlist).await?;
            tracing::info!(playlist = %playlist.common.name, "SmartLists: deleted smart playlist configuration");
        }
        self.store
            .delete(id)
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        // Upstream's `AutoRefreshService.RemovePlaylistFromCache` is the
        // caller's: [`super::service::SmartListsService`] drops the list from
        // the auto-refresh cache after its delete.
        Ok(())
    }
}

/// `ApplyCustomMetadataAsync`'s favorite: `user_id`'s flag on `item`, when
/// the list manages it (`favorite`). A failure is logged.
pub(super) async fn apply_favorite(
    user_data: &dyn UserDataManager,
    favorite: Option<bool>,
    item: Uuid,
    user_id: Uuid,
) {
    let Some(favorite) = favorite else {
        return;
    };
    let current = match user_data.get_user_data_dto(item, user_id).await {
        Ok(data) => data.is_some_and(|d| d.is_favorite),
        Err(error) => {
            tracing::warn!(item_id = %item, user_id = %user_id, %error, "SmartLists: could not load user data; favorite state was not applied");
            return;
        }
    };
    if current == favorite {
        return;
    }
    let update = UpdateUserItemDataDto {
        is_favorite: Some(favorite),
        ..UpdateUserItemDataDto::default()
    };
    if let Err(error) = user_data
        .save_user_data_with_reason(user_id, item, &update, UserDataSaveReason::UpdateUserData)
        .await
    {
        tracing::warn!(item_id = %item, user_id = %user_id, %error, "SmartLists: could not save the favorite state");
    }
}

/// The playlist a refresh just wrote, as the drain's playlist snapshot
/// holds it (`OnPlaylistWritten`'s arguments).
fn written(
    playlist: &SmartPlaylistDto,
    id: Uuid,
    name: &str,
    owner: Uuid,
    members: &[Uuid],
) -> CatalogContainer {
    CatalogContainer {
        id,
        name: name.to_owned(),
        smart_list_id: playlist.common.id.clone().filter(|i| !i.is_empty()),
        owner_user_id: Some(owner),
        open_access: playlist.public,
        member_ids: members.to_vec(),
    }
}

/// A [`SmartListError`] as the refresh reports it.
pub(super) fn list_error(error: SmartListError) -> ServiceError {
    match error {
        SmartListError::Service(error) => error,
        other => ServiceError::invalid_input(other.to_string()),
    }
}

/// [`PlaylistWriter`] over a [`PlaylistRefresher`] and the refresh queue:
/// a refresh is queued as the controller queues it (a manual trigger); the
/// deletes and keeps run in the request.
pub struct SmartPlaylistWriter {
    refresher: Arc<PlaylistRefresher>,
    queue: Arc<RefreshQueue>,
}

impl SmartPlaylistWriter {
    /// The writer over `refresher`, queuing on `queue`.
    #[must_use]
    pub fn new(refresher: Arc<PlaylistRefresher>, queue: Arc<RefreshQueue>) -> Self {
        Self { refresher, queue }
    }
}

#[async_trait]
impl PlaylistWriter for SmartPlaylistWriter {
    fn enqueue_refresh(
        &self,
        playlist: SmartPlaylistDto,
        operation: RefreshOperation,
    ) -> Result<(), ServiceError> {
        self.queue.enqueue(RefreshQueueItem::new(
            SmartListDto::Playlist(playlist),
            operation,
            RefreshTriggerType::Manual,
        ));
        Ok(())
    }

    async fn delete(&self, playlist: &SmartPlaylistDto) -> Result<(), ServiceError> {
        self.refresher.delete(playlist).await
    }

    async fn delete_all_jellyfin_playlists_for_users(
        &self,
        playlist: &mut SmartPlaylistDto,
    ) -> Result<(), ServiceError> {
        self.refresher.delete_all_for_users(playlist).await;
        Ok(())
    }

    async fn remove_smart_suffix_from_all_playlists(
        &self,
        playlist: &SmartPlaylistDto,
    ) -> Result<(), ServiceError> {
        self.refresher.remove_smart_suffix_from_all(playlist).await
    }
}

#[cfg(test)]
pub(crate) mod tests;
