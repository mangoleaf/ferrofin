// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The `/Plugins/SmartLists` admin routes (`Api/Controllers/SmartListController.cs`):
//! [`SmartListsService`] implements the
//! [`SmartListsApi`](ferrofin_traits::smart_lists_api::SmartListsApi) seam
//! the `ferrofin-api` handlers call.
//!
//! Each method answers what the controller's action answers, status and body
//! as the action wrote them; the handlers apply the controller's
//! `SmartListsProblemDetailsAttribute` to the error bodies.
//!
//! Ported here: `GetSmartLists` (with `LibraryManagerHelper.ApplyJellyfinSortKeys`),
//! `GetSmartList`, `CreateSmartList` with `CreatePlaylistInternal` and
//! `CreateCollectionInternal`, `UpdateSmartList` with `UpdatePlaylistInternal`,
//! `UpdateCollectionInternal` and the playlist-to-collection and
//! collection-to-playlist conversions, `DeleteSmartList` (with
//! `PlaylistService.DeleteSmartListAsync` and
//! `CollectionService.DeleteSmartListAsync`), `GetAvailableFields`,
//! `GetUsers`, `GetCurrentUser`, `GetLibraries`, `EnableSmartList` and
//! `DisableSmartList`. The writes go through [`PlaylistWriter`] and
//! [`CollectionWriter`], the list services' and refresh queue's side of
//! them.
//!
//! The refresh routes (`TriggerSingleListRefresh`, `TriggerRefresh`,
//! `RefreshAllPlaylistsDirect`, `GetRefreshStatus`, `GetRefreshHistory`,
//! `GetOngoingOperations`, `GetScheduleTimerStatus`, `RestartScheduleTimer`)
//! answer from the [`RefreshRuntime`]. Every write keeps auto-refresh's rule
//! cache current. Upstream's `SmartList.ClearRuleCache` after a write has no
//! counterpart: no rule is compiled ahead of a refresh here.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{
    LibraryManager, UserDataManager, UserManager, VirtualFolderManager,
};
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::smart_lists_api::{
    SmartListsApi, SmartListsBody, SmartListsProblem, SmartListsReply,
};
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use ferrofin_util::numeric_collation::invariant_cmp;
use ferrofin_util::string_extensions::{compare_ordinal_ignore_case, equals_ordinal_ignore_case};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::model::{
    JsonDateTime, OrderDto, SmartCollectionDto, SmartListCommon, SmartListDto, SmartListType,
    SmartPlaylistDto, UserPlaylistMapping,
};
use super::name_formatter::NameAffixes;
use super::refresh::RefreshRuntime;
use super::refresh::manual;
use super::refresh::status::{
    history_json, operation_json, round_trip_local, round_trip_utc, statistics_json,
};
use super::store::{SmartListStore, parse_guid};
use super::{EXTENSION_ID, SmartListsConfig, fields, playlists, validation};
use crate::ExtensionContext;

mod user;

/// The title of the controller's own validation problems.
const VALIDATION_ERROR: &str = "Validation Error";
/// `BadRequest("Invalid list ID format")`.
const INVALID_ID: &str = "Invalid list ID format";
/// `NotFound("Smart list not found")`.
const LIST_NOT_FOUND: &str = "Smart list not found";
/// `CollectionOwnerUnresolvable`'s detail.
const OWNER_UNRESOLVABLE: &str = "Collection owner could not be determined. Supply 'UserId' (or 'CreatedByUserId') in the request body when calling with an API key.";
/// ASP.NET's complaint for the `[Required]` body of `UpdateSmartList`.
const LIST_REQUIRED: &str = "The list field is required.";

/// What a refresh queue entry was enqueued for (`RefreshOperationType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOperation {
    /// A list was created (`Create`).
    Create,
    /// A list was edited (`Edit`).
    Edit,
    /// A list was refreshed or enabled (`Refresh`).
    Refresh,
}

/// The playlist service and refresh queue's side of the routes: what the
/// controller hands to `PlaylistService` and `RefreshQueueService`.
///
/// Implemented by the playlist refresh flow (`playlists.rs`'s writer and the
/// Day-6 refresh queue).
#[async_trait]
pub trait PlaylistWriter: Send + Sync {
    /// `RefreshQueueService.EnqueueOperation` for `playlist`, a manual
    /// trigger. The queue picks the user (`UserPlaylists[0]`, else the
    /// legacy `UserId`).
    ///
    /// # Errors
    /// The queue refused the entry.
    fn enqueue_refresh(
        &self,
        playlist: SmartPlaylistDto,
        operation: RefreshOperation,
    ) -> Result<(), ServiceError>;

    /// `PlaylistService.DeleteAsync`: deletes the one Jellyfin playlist a
    /// user-scoped `playlist` names (`UserId`, `JellyfinPlaylistId`).
    ///
    /// # Errors
    /// The playlist could not be deleted.
    async fn delete(&self, playlist: &SmartPlaylistDto) -> Result<(), ServiceError>;

    /// `PlaylistService.DeleteAllJellyfinPlaylistsForUsersAsync`: deletes
    /// every user's Jellyfin playlist of `playlist`, clearing on `playlist`
    /// the id of each one deleted (a failed delete keeps its id), for the
    /// caller to save.
    ///
    /// # Errors
    /// A playlist could not be deleted.
    async fn delete_all_jellyfin_playlists_for_users(
        &self,
        playlist: &mut SmartPlaylistDto,
    ) -> Result<(), ServiceError>;

    /// `PlaylistService.RemoveSmartSuffixFromAllPlaylistsAsync`: keeps every
    /// user's Jellyfin playlist of `playlist` as an ordinary playlist, without
    /// the configured prefix and suffix.
    ///
    /// # Errors
    /// A playlist could not be renamed.
    async fn remove_smart_suffix_from_all_playlists(
        &self,
        playlist: &SmartPlaylistDto,
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe(_: &dyn PlaylistWriter) {}

/// The collection service and refresh queue's side of the routes: what the
/// controller hands to `CollectionService` and `RefreshQueueService`.
///
/// Implemented by [`super::collections::SmartCollectionWriter`].
#[async_trait]
pub trait CollectionWriter: Send + Sync {
    /// `RefreshQueueService.EnqueueOperation` for `collection`, a manual
    /// trigger.
    ///
    /// # Errors
    /// The queue refused the entry.
    fn enqueue_refresh(
        &self,
        collection: SmartCollectionDto,
        operation: RefreshOperation,
    ) -> Result<(), ServiceError>;

    /// `CollectionService.DeleteAsync` (and `DisableAsync`): deletes the
    /// Jellyfin collection, clearing its id on `collection` when it is
    /// deleted or already gone.
    ///
    /// # Errors
    /// The collection could not be deleted; its id stays.
    async fn delete(&self, collection: &mut SmartCollectionDto) -> Result<(), ServiceError>;

    /// `CollectionService.RemoveSmartSuffixAsync`: keeps the Jellyfin
    /// collection as an ordinary one, untethered, unlocked and without the
    /// configured prefix and suffix.
    ///
    /// # Errors
    /// The collection could not be saved.
    async fn remove_smart_suffix(
        &self,
        collection: &SmartCollectionDto,
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe_collections(_: &dyn CollectionWriter) {}

/// Who a collection without an owner gets (`GetCurrentUserId`,
/// `ValidateAndGetCurrentUser`, `ResolveCreatedByUser`): the signed-in
/// caller, else the body's `CreatedByUserId`; or the answer refusing it.
type OwnerResolution = Result<Uuid, SmartListsReply>;

/// `SmartListController`'s admin routes over the list store, the server's
/// users and libraries, and a [`PlaylistWriter`].
pub struct SmartListsService {
    plugins: Arc<dyn PluginManager>,
    store: Arc<SmartListStore>,
    users: Arc<dyn UserManager>,
    user_data: Arc<dyn UserDataManager>,
    library: Arc<dyn LibraryManager>,
    virtual_folders: Arc<dyn VirtualFolderManager>,
    writer: Arc<dyn PlaylistWriter>,
    collections: Arc<dyn CollectionWriter>,
    refresh: Arc<RefreshRuntime>,
}

impl SmartListsService {
    /// The routes over these seams.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        plugins: Arc<dyn PluginManager>,
        store: Arc<SmartListStore>,
        users: Arc<dyn UserManager>,
        user_data: Arc<dyn UserDataManager>,
        library: Arc<dyn LibraryManager>,
        virtual_folders: Arc<dyn VirtualFolderManager>,
        writer: Arc<dyn PlaylistWriter>,
        collections: Arc<dyn CollectionWriter>,
        refresh: Arc<RefreshRuntime>,
    ) -> Self {
        Self {
            plugins,
            store,
            users,
            user_data,
            library,
            virtual_folders,
            writer,
            collections,
            refresh,
        }
    }

    /// The routes over the extension context's seams, `store`, the writers
    /// and the refresh services.
    #[must_use]
    pub fn from_context(
        cx: &ExtensionContext,
        store: Arc<SmartListStore>,
        writer: Arc<dyn PlaylistWriter>,
        collections: Arc<dyn CollectionWriter>,
        refresh: Arc<RefreshRuntime>,
    ) -> Self {
        Self::new(
            Arc::clone(&cx.plugins),
            store,
            Arc::clone(&cx.users),
            Arc::clone(&cx.user_data),
            Arc::clone(&cx.library),
            Arc::clone(&cx.virtual_folders),
            writer,
            collections,
            refresh,
        )
    }

    /// `NameFormatter`'s prefix and suffix, from the plugin configuration.
    async fn affixes(&self) -> NameAffixes {
        let config: SmartListsConfig =
            match self.plugins.get_plugin_configuration(EXTENSION_ID).await {
                Ok(bytes) if !bytes.is_empty() => {
                    serde_json::from_slice(&bytes).unwrap_or_default()
                }
                _ => SmartListsConfig::default(),
            };
        NameAffixes::new(&config.playlist_name_prefix, &config.playlist_name_suffix)
    }

    /// `CollectionNameConflict.FindAsync`: the stored collection, other than
    /// `self_id`, whose formatted name lands on the same folder as
    /// `candidate` (already formatted).
    fn collection_name_conflict(
        &self,
        affixes: &NameAffixes,
        candidate: &str,
        self_id: Option<&str>,
    ) -> Option<SmartCollectionDto> {
        let self_id = self_id.and_then(parse_dotnet_guid).unwrap_or_default();
        self.store.read_all().collections.into_iter().find(|c| {
            c.common
                .id
                .as_deref()
                .and_then(parse_dotnet_guid)
                .is_none_or(|other| other != self_id)
                && validation::names_resolve_to_same_folder(
                    &affixes.format(&c.common.name),
                    candidate,
                )
        })
    }

    /// The `400` naming the collection `candidate` (formatted) collides with.
    fn conflict_reply(
        affixes: &NameAffixes,
        candidate: &str,
        other: &SmartCollectionDto,
    ) -> SmartListsReply {
        validation_problem(validation::build_collection_name_conflict_detail(
            candidate,
            &affixes.format(&other.common.name),
        ))
    }

    /// The owner a collection without one gets: the signed-in `caller`
    /// (`ValidateAndGetCurrentUser`: a `401` when the account is gone),
    /// else the body's `CreatedByUserId` (`ResolveCreatedByUser`), else
    /// `CollectionOwnerUnresolvable`'s `400`.
    async fn resolve_owner(
        &self,
        caller: Option<Uuid>,
        created_by: Option<&str>,
    ) -> Result<OwnerResolution, ServiceError> {
        if let Some(caller) = caller.filter(|c| !c.is_nil()) {
            if self.users.get_user_by_id(caller).await?.is_some() {
                return Ok(Ok(caller));
            }
            tracing::error!(user_id = %caller, "SmartLists: the current user exists in the claims but was not found");
            return Ok(Err(SmartListsReply::problem(
                401,
                SmartListsProblem::new(
                    "Authentication Error",
                    "The authenticated user could not be found. Please log out and log back in.",
                ),
            )));
        }
        if let Some(creator) = created_by.and_then(parse_user)
            && self.users.get_user_by_id(creator).await?.is_some()
        {
            return Ok(Ok(creator));
        }
        tracing::warn!(
            "SmartLists: could not determine collection owner: no valid UserId or CreatedByUserId in the request body and no Jellyfin-UserId claim on the request"
        );
        Ok(Err(validation_problem(OWNER_UNRESOLVABLE)))
    }

    /// `PlaylistUserResolver.GetAllUsers`' ids when `all_users` asks for
    /// them (an all-users playlist), else none.
    async fn all_users_if(&self, all_users: bool) -> Result<Vec<Uuid>, ServiceError> {
        if !all_users {
            return Ok(Vec::new());
        }
        let users = self.users.get_users().await?;
        Ok(playlists::sort_users(
            users.iter().map(|u| (u.id.as_str(), u.username.as_str())),
        ))
    }

    /// `LibraryManagerHelper.ApplyJellyfinSortKeys` for one list: the sort
    /// name and name of the first of `item_ids` the library holds.
    async fn apply_jellyfin_sort_keys(
        &self,
        list: &mut SmartListCommon,
        item_ids: &[Option<String>],
    ) -> Result<(), ServiceError> {
        let mut found = None;
        for id in item_ids.iter().flatten() {
            // `GetItemById` throws on the empty GUID, so it is skipped.
            let Some(item_id) = parse_guid(id).filter(|i| !i.is_nil()) else {
                continue;
            };
            if let Some(item) = self.library.get_item_by_id(item_id).await? {
                found = Some(item);
                break;
            }
        }
        list.jellyfin_sort_name = found.as_ref().and_then(|i| i.sort_name.clone());
        list.jellyfin_name = found.and_then(|i| i.name);
        Ok(())
    }

    /// The `GetSmartLists` rows: each list with its Jellyfin sort keys.
    async fn list_rows(&self, lists: Vec<SmartListDto>) -> Result<Vec<Value>, ServiceError> {
        let mut rows = Vec::with_capacity(lists.len());
        for mut list in lists {
            // A playlist shared by several users is one Jellyfin playlist per
            // user, all with the same name.
            let item_ids: Vec<Option<String>> = match &list {
                SmartListDto::Collection(c) => vec![c.jellyfin_collection_id.clone()],
                SmartListDto::Playlist(p) => std::iter::once(p.jellyfin_playlist_id.clone())
                    .chain(
                        p.user_playlists
                            .iter()
                            .flatten()
                            .map(|m| m.jellyfin_playlist_id.clone()),
                    )
                    .collect(),
            };
            self.apply_jellyfin_sort_keys(list.common_mut(), &item_ids)
                .await?;
            rows.push(api_json(&list)?);
        }
        Ok(rows)
    }

    /// `CreatePlaylistInternal`.
    async fn create_playlist(
        &self,
        mut playlist: SmartPlaylistDto,
        skip_refresh: bool,
    ) -> Result<SmartListsReply, ServiceError> {
        if playlist.common.id.as_deref().is_none_or(str::is_empty) {
            playlist.common.id = Some(Uuid::new_v4().to_string());
        }
        default_order(&mut playlist.common);
        playlist.common.r#type = SmartListType::Playlist;
        if playlist.common.name.trim().is_empty() {
            tracing::warn!("SmartLists: a new playlist has no name");
            return Ok(validation_problem("Playlist name is required"));
        }
        // The legacy single `UserId` becomes the one mapping.
        if playlist.user_playlists.as_ref().is_none_or(Vec::is_empty)
            && let Some(user_id) = playlist
                .common
                .user_id
                .clone()
                .filter(|u| parse_user(u).is_some())
        {
            playlist.user_playlists = Some(vec![UserPlaylistMapping {
                user_id,
                jellyfin_playlist_id: playlist.jellyfin_playlist_id.clone(),
            }]);
        }
        let all_users = self.all_users_if(playlist.all_users).await?;
        if let Err(error) =
            validation::normalize_and_validate_user_playlists(&mut playlist, &all_users)
        {
            tracing::warn!(playlist = %playlist.common.name, %error, "SmartLists: a new playlist's users are invalid");
            return Ok(validation_problem(error));
        }
        playlist.common.user_id = None;
        playlist.jellyfin_playlist_id = None;
        if playlist
            .common
            .file_name
            .as_deref()
            .is_none_or(str::is_empty)
        {
            playlist.common.file_name = Some(format!(
                "{}.json",
                playlist.common.id.as_deref().unwrap_or_default()
            ));
        }
        if let Err(message) =
            validation::validate_rule_regexes(playlist.common.expression_sets.as_deref())
        {
            return Ok(SmartListsReply::text(400, message));
        }
        playlist.common.date_created = Some(JsonDateTime::from_utc(chrono::Utc::now()));
        let name = playlist.common.name.clone();
        let created = match self.store.save_playlist(playlist) {
            Ok(created) => created,
            Err(error) => {
                tracing::error!(playlist = %name, %error, "SmartLists: error creating smart playlist");
                return Ok(SmartListsReply::text(500, "Error creating smart playlist"));
            }
        };
        self.refresh.auto.update_playlist_in_cache(&created);
        if created.common.enabled && !skip_refresh {
            if let Err(error) = self
                .writer
                .enqueue_refresh(created.clone(), RefreshOperation::Create)
            {
                tracing::error!(playlist = %name, %error, "SmartLists: error creating smart playlist");
                return Ok(SmartListsReply::text(500, "Error creating smart playlist"));
            }
            tracing::info!(playlist = %name, "SmartLists: created smart playlist and enqueued it for refresh");
        } else if skip_refresh {
            tracing::info!(playlist = %name, "SmartLists: created smart playlist, refresh left to the caller");
        } else {
            tracing::info!(playlist = %name, "SmartLists: created disabled smart playlist");
        }
        let id = created.common.id.clone().unwrap_or_default();
        Ok(SmartListsReply {
            status: 201,
            body: SmartListsBody::Json(api_json(&created)?),
            location: Some(format!("/Plugins/SmartLists/{id}")),
        })
    }

    /// `UpdatePlaylistInternal`.
    async fn update_playlist(
        &self,
        id: &str,
        guid: Uuid,
        mut playlist: SmartPlaylistDto,
        skip_refresh: bool,
    ) -> Result<SmartListsReply, ServiceError> {
        let Some(mut existing) = self.store.get_playlist(guid) else {
            return Ok(SmartListsReply::text(404, "Smart playlist not found"));
        };
        if let Err(message) =
            validation::validate_rule_regexes(playlist.common.expression_sets.as_deref())
        {
            return Ok(SmartListsReply::text(400, message));
        }
        migrate_legacy_user(&mut existing);
        default_users(&existing, &mut playlist);
        let all_users = match self.all_users_if(playlist.all_users).await {
            Ok(users) => users,
            Err(error) => return Ok(update_failed(id, &error)),
        };
        if let Err(error) =
            validation::normalize_and_validate_user_playlists(&mut playlist, &all_users)
        {
            tracing::warn!(playlist = %playlist.common.name, %error, "SmartLists: an edited playlist's users are invalid");
            return Ok(validation_problem(error));
        }
        let old_users = playlists::effective_user_ids(&existing, None);
        let new_users = playlists::effective_user_ids(&playlist, Some(all_users.as_slice()));
        self.delete_removed_users(&existing, &old_users, &new_users)
            .await;
        carry_playlist_ids(&existing, &mut playlist, false);
        if existing.common.enabled && !playlist.common.enabled {
            tracing::info!(playlist = %existing.common.name, "SmartLists: disabling playlist, deleting its Jellyfin playlists");
            if let Err(error) = self
                .writer
                .delete_all_jellyfin_playlists_for_users(&mut existing)
                .await
            {
                tracing::warn!(playlist = %existing.common.name, %error, "SmartLists: could not delete the Jellyfin playlists of a disabled playlist, continuing");
            }
            carry_playlist_ids(&existing, &mut playlist, true);
            playlist
                .jellyfin_playlist_id
                .clone_from(&existing.jellyfin_playlist_id);
        }
        if let Some(first) = playlist.user_playlists.as_ref().and_then(|m| m.first()) {
            playlist.common.user_id = Some(first.user_id.clone());
            playlist.jellyfin_playlist_id = first.jellyfin_playlist_id.clone();
        }
        playlist.common.id = Some(id.to_owned());
        keep_existing_state(&existing.common, &mut playlist.common);
        let updated = match self.store.save_playlist(playlist) {
            Ok(updated) => updated,
            Err(error) => return Ok(update_failed(id, &error)),
        };
        self.refresh.auto.update_playlist_in_cache(&updated);
        if updated.common.enabled && !skip_refresh {
            if let Err(error) = self
                .writer
                .enqueue_refresh(updated.clone(), RefreshOperation::Edit)
            {
                return Ok(update_failed(id, &error));
            }
            tracing::info!(playlist = %updated.common.name, "SmartLists: updated smart playlist and enqueued it for refresh");
        } else {
            tracing::info!(playlist = %updated.common.name, "SmartLists: updated smart playlist");
        }
        Ok(SmartListsReply::ok(api_json(&updated)?))
    }

    /// `UpdatePlaylistInternal`'s removed users: each one's Jellyfin
    /// playlist is deleted, a failure only logged.
    async fn delete_removed_users(
        &self,
        existing: &SmartPlaylistDto,
        old_users: &HashSet<String>,
        new_users: &HashSet<String>,
    ) {
        let removed = old_users.iter().filter(|old| {
            !new_users
                .iter()
                .any(|new| equals_ordinal_ignore_case(new, old))
        });
        for removed_user in removed {
            let Some(jellyfin_playlist_id) = playlists::find_mapping(existing, removed_user)
                .and_then(|m| m.jellyfin_playlist_id.clone())
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let mut scoped = SmartPlaylistDto::new(&existing.common.name);
            scoped.common.id.clone_from(&existing.common.id);
            scoped.common.user_id = Some(removed_user.clone());
            scoped.jellyfin_playlist_id = Some(jellyfin_playlist_id.clone());
            match self.writer.delete(&scoped).await {
                Ok(()) => tracing::info!(
                    jellyfin_playlist_id = %jellyfin_playlist_id,
                    user_id = %removed_user,
                    "SmartLists: deleted the Jellyfin playlist of a removed user"
                ),
                Err(error) => tracing::warn!(
                    jellyfin_playlist_id = %jellyfin_playlist_id,
                    user_id = %removed_user,
                    %error,
                    "SmartLists: could not delete the Jellyfin playlist of a removed user, continuing"
                ),
            }
        }
    }

    /// `PlaylistService.DeleteSmartListAsync`.
    async fn delete_playlist(
        &self,
        guid: Uuid,
        playlist: &SmartPlaylistDto,
        delete_jellyfin_list: bool,
    ) -> Result<(), ServiceError> {
        if delete_jellyfin_list {
            // The list's file goes next, so the cleared ids are not kept.
            self.writer
                .delete_all_jellyfin_playlists_for_users(&mut playlist.clone())
                .await?;
            tracing::info!(playlist = %playlist.common.name, "SmartLists: deleted smart playlist");
        } else {
            self.writer
                .remove_smart_suffix_from_all_playlists(playlist)
                .await?;
            tracing::info!(playlist = %playlist.common.name, "SmartLists: deleted smart playlist configuration");
        }
        self.store
            .delete(guid)
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        self.refresh
            .auto
            .remove_playlist_from_cache(&guid.to_string());
        Ok(())
    }

    /// `DisableSmartList`'s playlist branch.
    async fn disable_playlist(
        &self,
        mut playlist: SmartPlaylistDto,
    ) -> Result<SmartPlaylistDto, ServiceError> {
        playlist.common.enabled = false;
        self.writer
            .delete_all_jellyfin_playlists_for_users(&mut playlist)
            .await?;
        let saved = self
            .store
            .save_playlist(playlist)
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        self.refresh.auto.update_playlist_in_cache(&saved);
        Ok(saved)
    }

    /// `CreateCollectionInternal`.
    async fn create_collection(
        &self,
        mut collection: SmartCollectionDto,
        skip_refresh: bool,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        if collection.common.id.as_deref().is_none_or(str::is_empty) {
            collection.common.id = Some(Uuid::new_v4().to_string());
        }
        default_order(&mut collection.common);
        match collection.common.user_id.as_deref().and_then(parse_user) {
            Some(owner) => collection.common.user_id = Some(playlists::normalize_uuid(owner)),
            None => {
                match self
                    .resolve_owner(caller, collection.common.created_by_user_id.as_deref())
                    .await?
                {
                    Ok(owner) => {
                        collection.common.user_id = Some(playlists::normalize_uuid(owner));
                    }
                    Err(reply) => return Ok(reply),
                }
            }
        }
        collection.common.r#type = SmartListType::Collection;
        if collection.common.name.trim().is_empty() {
            tracing::warn!("SmartLists: a new collection has no name");
            return Ok(validation_problem("Collection name is required"));
        }
        if collection
            .common
            .file_name
            .as_deref()
            .is_none_or(str::is_empty)
        {
            collection.common.file_name = Some(format!(
                "{}.json",
                collection.common.id.as_deref().unwrap_or_default()
            ));
        }
        let affixes = self.affixes().await;
        let formatted = affixes.format(&collection.common.name);
        if let Some(duplicate) =
            self.collection_name_conflict(&affixes, &formatted, collection.common.id.as_deref())
        {
            tracing::warn!(collection = %collection.common.name, "SmartLists: cannot create collection - a collection with this name already exists");
            return Ok(Self::conflict_reply(&affixes, &formatted, &duplicate));
        }
        if let Err(message) =
            validation::validate_rule_regexes(collection.common.expression_sets.as_deref())
        {
            return Ok(SmartListsReply::text(400, message));
        }
        collection.common.date_created = Some(JsonDateTime::from_utc(chrono::Utc::now()));
        let name = collection.common.name.clone();
        let created = match self.store.save_collection(collection) {
            Ok(created) => created,
            Err(error) => {
                tracing::error!(collection = %name, %error, "SmartLists: error creating smart collection");
                return Ok(SmartListsReply::text(
                    500,
                    "Error creating smart collection",
                ));
            }
        };
        tracing::info!(collection = %name, "SmartLists: created smart collection");
        self.refresh.auto.update_collection_in_cache(&created);
        if created.common.enabled && !skip_refresh {
            if let Err(error) = self
                .collections
                .enqueue_refresh(created.clone(), RefreshOperation::Create)
            {
                tracing::error!(collection = %name, %error, "SmartLists: error creating smart collection");
                return Ok(SmartListsReply::text(
                    500,
                    "Error creating smart collection",
                ));
            }
            tracing::info!(collection = %name, "SmartLists: created smart collection and enqueued it for refresh");
        } else if skip_refresh {
            tracing::info!(collection = %name, "SmartLists: created smart collection, refresh left to the caller");
        } else {
            tracing::info!(collection = %name, "SmartLists: created disabled smart collection");
        }
        let id = created.common.id.clone().unwrap_or_default();
        Ok(SmartListsReply {
            status: 201,
            body: SmartListsBody::Json(api_json(&created)?),
            location: Some(format!("/Plugins/SmartLists/{id}")),
        })
    }

    /// `UpdateCollectionInternal`.
    async fn update_collection(
        &self,
        id: &str,
        guid: Uuid,
        mut collection: SmartCollectionDto,
        skip_refresh: bool,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        let Some(mut existing) = self.store.get_collection(guid) else {
            return Ok(SmartListsReply::text(404, "Smart collection not found"));
        };
        // An update keeps the stored owner when the body names none, as long
        // as that owner is still a user.
        if let Some(owner) = collection.common.user_id.as_deref().and_then(parse_user) {
            collection.common.user_id = Some(playlists::normalize_uuid(owner));
        } else {
            let stored = existing.common.user_id.as_deref().and_then(parse_user);
            let stored = match stored {
                Some(owner) => self.users.get_user_by_id(owner).await?.map(|_| owner),
                None => None,
            };
            if let Some(owner) = stored {
                collection.common.user_id = Some(playlists::normalize_uuid(owner));
            } else {
                match self
                    .resolve_owner(caller, collection.common.created_by_user_id.as_deref())
                    .await?
                {
                    Ok(owner) => {
                        collection.common.user_id = Some(playlists::normalize_uuid(owner));
                    }
                    Err(reply) => return Ok(reply),
                }
            }
        }
        if !equals_ordinal_ignore_case(&existing.common.name, &collection.common.name) {
            let affixes = self.affixes().await;
            let formatted = affixes.format(&collection.common.name);
            if let Some(duplicate) =
                self.collection_name_conflict(&affixes, &formatted, Some(&guid.to_string()))
            {
                tracing::warn!(from = %existing.common.name, to = %collection.common.name, "SmartLists: cannot rename collection - a collection with this name already exists");
                return Ok(Self::conflict_reply(&affixes, &formatted, &duplicate));
            }
        }
        if let Err(message) =
            validation::validate_rule_regexes(collection.common.expression_sets.as_deref())
        {
            return Ok(SmartListsReply::text(400, message));
        }
        collection.common.id = Some(id.to_owned());
        if existing
            .jellyfin_collection_id
            .as_deref()
            .is_some_and(|i| !i.is_empty())
        {
            collection
                .jellyfin_collection_id
                .clone_from(&existing.jellyfin_collection_id);
        }
        if existing.common.enabled && !collection.common.enabled {
            tracing::info!(collection = %existing.common.name, "SmartLists: disabling collection, deleting its Jellyfin collection");
            if let Err(error) = self.collections.delete(&mut existing).await {
                tracing::warn!(collection = %existing.common.name, %error, "SmartLists: failed to delete Jellyfin collection when disabling collection, continuing");
            }
            // A failed delete keeps the id, so it can be retried.
            collection
                .jellyfin_collection_id
                .clone_from(&existing.jellyfin_collection_id);
        }
        keep_existing_state(&existing.common, &mut collection.common);
        let updated = match self.store.save_collection(collection) {
            Ok(updated) => updated,
            Err(error) => return Ok(collection_update_failed(id, &error)),
        };
        self.refresh.auto.update_collection_in_cache(&updated);
        if updated.common.enabled && !skip_refresh {
            if let Err(error) = self
                .collections
                .enqueue_refresh(updated.clone(), RefreshOperation::Edit)
            {
                return Ok(collection_update_failed(id, &error));
            }
            tracing::info!(collection = %updated.common.name, "SmartLists: updated smart collection and enqueued it for refresh");
        } else {
            tracing::info!(collection = %updated.common.name, "SmartLists: updated smart collection");
        }
        Ok(SmartListsReply::ok(api_json(&updated)?))
    }

    /// `UpdateSmartList`'s playlist-to-collection conversion: the owner
    /// resolved, the name checked, the playlists deleted, then the list
    /// saved as a collection under the same id.
    async fn convert_to_collection(
        &self,
        id: &str,
        guid: Uuid,
        existing: &SmartPlaylistDto,
        mut collection: SmartCollectionDto,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        tracing::info!(playlist = %existing.common.name, "SmartLists: converting playlist to collection");
        collection.common.id = Some(id.to_owned());
        collection
            .common
            .file_name
            .clone_from(&existing.common.file_name);
        collection.jellyfin_collection_id = None;
        if collection
            .common
            .user_id
            .as_deref()
            .is_none_or(str::is_empty)
        {
            let caller = caller.filter(|c| !c.is_nil());
            let mappings = existing.user_playlists.as_deref().unwrap_or_default();
            let candidate =
                if let Some(user) = existing.common.user_id.clone().filter(|u| !u.is_empty()) {
                    Some(user)
                } else if let Some(caller) = caller.filter(|c| {
                    mappings
                        .iter()
                        .any(|m| parse_dotnet_guid(&m.user_id) == Some(*c))
                }) {
                    Some(playlists::normalize_uuid(caller))
                } else if let Some(first) = mappings.first() {
                    Some(first.user_id.clone())
                } else if let Some(creator) = existing
                    .common
                    .created_by_user_id
                    .clone()
                    .filter(|c| !c.is_empty())
                {
                    Some(creator)
                } else {
                    caller.map(playlists::normalize_uuid)
                };
            let Some(candidate) = candidate.filter(|c| !c.is_empty()) else {
                tracing::error!(playlist = %existing.common.name, "SmartLists: cannot convert playlist to collection: unable to determine owner user ID");
                return Ok(conversion_problem(
                    "Cannot determine collection owner. The playlist has no associated users and you are not authenticated.",
                ));
            };
            let Some(owner) = parse_user(&candidate) else {
                tracing::error!(playlist = %existing.common.name, user_id = %candidate, "SmartLists: cannot convert playlist to collection: owner user ID is not a valid GUID");
                return Ok(conversion_problem(
                    "Collection owner is not a valid user ID.",
                ));
            };
            if self.users.get_user_by_id(owner).await?.is_none() {
                tracing::error!(playlist = %existing.common.name, user_id = %owner, "SmartLists: cannot convert playlist to collection: owner user not found");
                return Ok(conversion_problem(
                    "Collection owner user not found. The user may have been deleted. Please choose a valid owner.",
                ));
            }
            collection.common.user_id = Some(playlists::normalize_uuid(owner));
        }
        keep_creation(&existing.common, &mut collection.common);
        // Checked before the playlists go, so a refused conversion loses nothing.
        let affixes = self.affixes().await;
        let formatted = affixes.format(&collection.common.name);
        if let Some(duplicate) =
            self.collection_name_conflict(&affixes, &formatted, collection.common.id.as_deref())
        {
            tracing::warn!(playlist = %existing.common.name, "SmartLists: cannot convert playlist to a collection - a collection with a conflicting name already exists");
            return Ok(Self::conflict_reply(&affixes, &formatted, &duplicate));
        }
        if let Err(error) = self
            .writer
            .delete_all_jellyfin_playlists_for_users(&mut existing.clone())
            .await
        {
            return Ok(list_update_failed(id, &error));
        }
        // No store delete first: both kinds share the list's folder, whose
        // uploaded images a delete would take.
        let saved = match self.store.save_collection(collection) {
            Ok(saved) => saved,
            Err(error) => return Ok(list_update_failed(id, &error)),
        };
        self.refresh.auto.update_collection_in_cache(&saved);
        self.refresh
            .auto
            .remove_playlist_from_cache(&guid.to_string());
        if saved.common.enabled {
            match self
                .collections
                .enqueue_refresh(saved.clone(), RefreshOperation::Create)
            {
                Ok(()) => {
                    tracing::info!(collection = %saved.common.name, "SmartLists: converted playlist to collection and enqueued it for refresh");
                }
                Err(error) => {
                    tracing::warn!(collection = %saved.common.name, %error, "SmartLists: failed to enqueue refresh for converted collection, but conversion succeeded");
                }
            }
        } else {
            tracing::info!(collection = %saved.common.name, "SmartLists: converted playlist to disabled collection");
        }
        Ok(SmartListsReply::ok(api_json(&saved)?))
    }

    /// `UpdateSmartList`'s collection-to-playlist conversion: the users
    /// checked, the collection deleted, then the list saved as a playlist
    /// under the same id.
    async fn convert_to_playlist(
        &self,
        id: &str,
        guid: Uuid,
        mut existing: SmartCollectionDto,
        mut playlist: SmartPlaylistDto,
    ) -> Result<SmartListsReply, ServiceError> {
        tracing::info!(collection = %existing.common.name, "SmartLists: converting collection to playlist");
        playlist.common.id = Some(id.to_owned());
        playlist
            .common
            .file_name
            .clone_from(&existing.common.file_name);
        playlist.jellyfin_playlist_id = None;
        if playlist.common.user_id.as_deref().is_none_or(str::is_empty) {
            playlist.common.user_id.clone_from(&existing.common.user_id);
        }
        keep_creation(&existing.common, &mut playlist.common);
        if !playlist.all_users
            && playlist.user_playlists.as_ref().is_none_or(Vec::is_empty)
            && let Some(user_id) = playlist
                .common
                .user_id
                .clone()
                .filter(|u| parse_user(u).is_some())
        {
            playlist.user_playlists = Some(vec![UserPlaylistMapping {
                user_id,
                jellyfin_playlist_id: None,
            }]);
        }
        let all_users = match self.all_users_if(playlist.all_users).await {
            Ok(users) => users,
            Err(error) => return Ok(list_update_failed(id, &error)),
        };
        if let Err(error) =
            validation::normalize_and_validate_user_playlists(&mut playlist, &all_users)
        {
            tracing::warn!(playlist = %playlist.common.name, %error, "SmartLists: collection-to-playlist conversion validation failed");
            return Ok(validation_problem(error));
        }
        if let Err(error) = self.collections.delete(&mut existing).await {
            return Ok(list_update_failed(id, &error));
        }
        let saved = match self.store.save_playlist(playlist) {
            Ok(saved) => saved,
            Err(error) => return Ok(list_update_failed(id, &error)),
        };
        self.refresh.auto.update_playlist_in_cache(&saved);
        self.refresh
            .auto
            .remove_collection_from_cache(&guid.to_string());
        if saved.common.enabled {
            match self
                .writer
                .enqueue_refresh(saved.clone(), RefreshOperation::Create)
            {
                Ok(()) => {
                    tracing::info!(playlist = %saved.common.name, "SmartLists: converted collection to playlist and enqueued it for refresh");
                }
                Err(error) => {
                    tracing::warn!(playlist = %saved.common.name, %error, "SmartLists: failed to enqueue refresh for converted playlist, but conversion succeeded");
                }
            }
        } else {
            tracing::info!(playlist = %saved.common.name, "SmartLists: converted collection to disabled playlist");
        }
        Ok(SmartListsReply::ok(api_json(&saved)?))
    }

    /// `CollectionService.DeleteSmartListAsync`.
    async fn delete_collection(
        &self,
        guid: Uuid,
        collection: &mut SmartCollectionDto,
        delete_jellyfin_list: bool,
    ) -> Result<(), ServiceError> {
        if delete_jellyfin_list {
            self.collections.delete(collection).await?;
            tracing::info!(collection = %collection.common.name, "SmartLists: deleted smart collection");
        } else {
            self.collections.remove_smart_suffix(collection).await?;
            tracing::info!(collection = %collection.common.name, "SmartLists: deleted smart collection configuration");
        }
        self.store
            .delete(guid)
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        self.refresh
            .auto
            .remove_collection_from_cache(&guid.to_string());
        Ok(())
    }

    /// `DisableSmartList`'s collection branch: `DisableAsync`, then the save.
    async fn disable_collection(
        &self,
        mut collection: SmartCollectionDto,
    ) -> Result<SmartCollectionDto, ServiceError> {
        collection.common.enabled = false;
        self.collections.delete(&mut collection).await?;
        let saved = self
            .store
            .save_collection(collection)
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        self.refresh.auto.update_collection_in_cache(&saved);
        Ok(saved)
    }
}

#[async_trait]
impl SmartListsApi for SmartListsService {
    async fn ensure_enabled(&self) -> Result<(), ServiceError> {
        let enabled = self
            .plugins
            .get_plugin(EXTENSION_ID)
            .await
            .ok()
            .flatten()
            .is_some_and(|p| p.enabled);
        if enabled {
            Ok(())
        } else {
            Err(ServiceError::not_found("the SmartLists plugin is disabled"))
        }
    }

    async fn get_lists(&self, list_type: Option<String>) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let wants = |kind: &str| {
            list_type
                .as_deref()
                .is_none_or(|t| equals_ordinal_ignore_case(t, kind))
        };
        let read = self.store.read_all();
        let mut lists = Vec::new();
        if wants("Playlist") {
            for mut playlist in read.playlists {
                playlist.common.migrate_legacy_fields();
                lists.push(SmartListDto::Playlist(playlist));
            }
        }
        if wants("Collection") {
            for mut collection in read.collections {
                collection.common.migrate_legacy_fields();
                lists.push(SmartListDto::Collection(collection));
            }
        }
        match self.list_rows(lists).await {
            Ok(rows) => Ok(SmartListsReply::ok(Value::Array(rows))),
            Err(error) => {
                tracing::error!(%error, "SmartLists: error retrieving smart lists");
                Ok(SmartListsReply::text(500, "Error retrieving smart lists"))
            }
        }
    }

    async fn get_list(&self, id: &str) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let Some(guid) = parse_guid(id) else {
            return Ok(SmartListsReply::text(400, INVALID_ID));
        };
        let list = if let Some(mut playlist) = self.store.get_playlist(guid) {
            playlist.common.migrate_legacy_fields();
            SmartListDto::Playlist(playlist)
        } else if let Some(mut collection) = self.store.get_collection(guid) {
            collection.common.migrate_legacy_fields();
            SmartListDto::Collection(collection)
        } else {
            return Ok(SmartListsReply::not_found());
        };
        Ok(SmartListsReply::ok(api_json(&list)?))
    }

    async fn create_list(
        &self,
        body: Option<Value>,
        skip_refresh: bool,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let Some(body) = body else {
            tracing::warn!("SmartLists: create called without list data");
            return Ok(validation_problem("List data is required"));
        };
        let mut list = match bind_list(body, false) {
            Ok(list) => list,
            Err(reply) => return Ok(reply),
        };
        if let Err(error) = validation::validate_smart_list(Some(&list)) {
            tracing::warn!(list = %list.common().name, %error, "SmartLists: a new list failed validation");
            return Ok(validation_problem(error));
        }
        // An older client may still send a legacy field.
        list.common_mut().migrate_legacy_fields();
        match list {
            SmartListDto::Collection(collection) => {
                self.create_collection(collection, skip_refresh, caller)
                    .await
            }
            SmartListDto::Playlist(playlist) => self.create_playlist(playlist, skip_refresh).await,
        }
    }

    async fn update_list(
        &self,
        id: &str,
        body: Value,
        skip_refresh: bool,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let mut list = match bind_list(body, true) {
            Ok(list) => list,
            Err(reply) => return Ok(reply),
        };
        if let Err(error) = validation::validate_smart_list(Some(&list)) {
            tracing::warn!(list = %list.common().name, %error, "SmartLists: an edited list failed validation");
            return Ok(validation_problem(error));
        }
        list.common_mut().migrate_legacy_fields();
        let Some(guid) = parse_guid(id) else {
            return Ok(SmartListsReply::text(400, INVALID_ID));
        };
        if let Some(existing) = self.store.get_playlist(guid) {
            return match list {
                SmartListDto::Collection(collection) => {
                    self.convert_to_collection(id, guid, &existing, collection, caller)
                        .await
                }
                SmartListDto::Playlist(playlist) => {
                    self.update_playlist(id, guid, playlist, skip_refresh).await
                }
            };
        }
        if let Some(existing) = self.store.get_collection(guid) {
            return match list {
                SmartListDto::Playlist(playlist) => {
                    self.convert_to_playlist(id, guid, existing, playlist).await
                }
                SmartListDto::Collection(collection) => {
                    self.update_collection(id, guid, collection, skip_refresh, caller)
                        .await
                }
            };
        }
        Ok(SmartListsReply::text(404, LIST_NOT_FOUND))
    }

    async fn delete_list(
        &self,
        id: &str,
        delete_jellyfin_list: bool,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let Some(guid) = parse_guid(id) else {
            return Ok(SmartListsReply::text(400, INVALID_ID));
        };
        // The queue reloads a list before building it: a delete landing after
        // that reload would leave the refresh recreating what was deleted.
        let _processing = self.refresh.queue.acquire_processing_lock().await;
        if let Some(playlist) = self.store.get_playlist(guid) {
            return Ok(
                match self
                    .delete_playlist(guid, &playlist, delete_jellyfin_list)
                    .await
                {
                    Ok(()) => SmartListsReply::no_content(),
                    Err(error) => {
                        tracing::error!(list_id = id, %error, "SmartLists: error deleting smart list");
                        SmartListsReply::text(500, "Error deleting smart list")
                    }
                },
            );
        }
        if let Some(mut collection) = self.store.get_collection(guid) {
            return Ok(
                match self
                    .delete_collection(guid, &mut collection, delete_jellyfin_list)
                    .await
                {
                    Ok(()) => SmartListsReply::no_content(),
                    Err(error) => {
                        tracing::error!(list_id = id, %error, "SmartLists: error deleting smart list");
                        SmartListsReply::text(500, "Error deleting smart list")
                    }
                },
            );
        }
        Ok(SmartListsReply::text(404, LIST_NOT_FOUND))
    }

    async fn fields(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        Ok(SmartListsReply::ok(fields::available_fields_for_api()))
    }

    async fn users(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        match self.users.get_users().await {
            Ok(users) => Ok(SmartListsReply::ok(user_rows(
                users.iter().map(|u| (u.id.as_str(), u.username.as_str())),
            ))),
            Err(error) => {
                tracing::error!(%error, "SmartLists: error retrieving users");
                Ok(SmartListsReply::text(500, "Error retrieving users"))
            }
        }
    }

    async fn current_user(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let Some(user_id) = caller.filter(|id| !id.is_nil()) else {
            tracing::warn!("SmartLists: could not determine the current user");
            return Ok(SmartListsReply::text(
                400,
                "Unable to determine current user",
            ));
        };
        match self.users.get_user_by_id(user_id).await {
            Ok(Some(user)) => Ok(SmartListsReply::ok(json!({
                "Id": parse_dotnet_guid(&user.id).map_or_else(|| user.id.clone(), playlists::normalize_uuid),
                "Name": user.username,
            }))),
            Ok(None) => Ok(SmartListsReply::text(404, "Current user not found")),
            Err(error) => {
                tracing::error!(%user_id, %error, "SmartLists: error getting current user");
                Ok(SmartListsReply::text(500, "Error getting current user"))
            }
        }
    }

    async fn libraries(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let rows = self
            .virtual_folders
            .get_virtual_folders()
            .await
            .and_then(|folders| {
                library_rows(folders).map_err(|e| ServiceError::backend(e.to_string()))
            });
        match rows {
            Ok(rows) => Ok(SmartListsReply::ok(rows)),
            Err(error) => {
                tracing::error!(%error, "SmartLists: error retrieving libraries");
                Ok(SmartListsReply::text(500, "Error retrieving libraries"))
            }
        }
    }

    async fn enable_list(&self, id: &str) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let Some(guid) = parse_guid(id) else {
            return Ok(SmartListsReply::text(400, INVALID_ID));
        };
        if let Some(mut playlist) = self.store.get_playlist(guid) {
            playlist.common.enabled = true;
            let saved = match self.store.save_playlist(playlist) {
                Ok(saved) => saved,
                Err(error) => {
                    tracing::error!(list_id = id, %error, "SmartLists: error enabling smart list");
                    return Ok(SmartListsReply::text(500, "Error enabling smart list"));
                }
            };
            self.refresh.auto.update_playlist_in_cache(&saved);
            let name = saved.common.name.clone();
            if let Err(error) = self
                .writer
                .enqueue_refresh(saved, RefreshOperation::Refresh)
            {
                tracing::warn!(playlist = %name, %error, "SmartLists: could not enqueue a refresh for an enabled playlist, but it is enabled");
            }
            tracing::info!(list_id = id, playlist = %name, "SmartLists: enabled smart playlist");
            return Ok(SmartListsReply::ok(json!({
                "message": format!("Smart playlist '{name}' has been enabled")
            })));
        }
        if let Some(mut collection) = self.store.get_collection(guid) {
            collection.common.enabled = true;
            let saved = match self.store.save_collection(collection) {
                Ok(saved) => saved,
                Err(error) => {
                    tracing::error!(list_id = id, %error, "SmartLists: error enabling smart list");
                    return Ok(SmartListsReply::text(500, "Error enabling smart list"));
                }
            };
            self.refresh.auto.update_collection_in_cache(&saved);
            let name = saved.common.name.clone();
            if let Err(error) = self
                .collections
                .enqueue_refresh(saved, RefreshOperation::Refresh)
            {
                tracing::warn!(collection = %name, %error, "SmartLists: could not enqueue a refresh for an enabled collection, but it is enabled");
            }
            tracing::info!(list_id = id, collection = %name, "SmartLists: enabled smart collection");
            return Ok(SmartListsReply::ok(json!({
                "message": format!("Smart collection '{name}' has been enabled")
            })));
        }
        Ok(SmartListsReply::text(404, LIST_NOT_FOUND))
    }

    async fn disable_list(&self, id: &str) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let Some(guid) = parse_guid(id) else {
            return Ok(SmartListsReply::text(400, INVALID_ID));
        };
        if let Some(playlist) = self.store.get_playlist(guid) {
            return Ok(match self.disable_playlist(playlist).await {
                Ok(saved) => {
                    tracing::info!(list_id = id, playlist = %saved.common.name, "SmartLists: disabled smart playlist");
                    SmartListsReply::ok(json!({
                        "message": format!("Smart playlist '{}' has been disabled", saved.common.name)
                    }))
                }
                Err(error) => {
                    tracing::error!(list_id = id, %error, "SmartLists: error disabling smart list");
                    SmartListsReply::text(500, "Error disabling smart list")
                }
            });
        }
        if let Some(collection) = self.store.get_collection(guid) {
            return Ok(match self.disable_collection(collection).await {
                Ok(saved) => {
                    tracing::info!(list_id = id, collection = %saved.common.name, "SmartLists: disabled smart collection");
                    SmartListsReply::ok(json!({
                        "message": format!("Smart collection '{}' has been disabled", saved.common.name)
                    }))
                }
                Err(error) => {
                    tracing::error!(list_id = id, %error, "SmartLists: error disabling smart list");
                    SmartListsReply::text(500, "Error disabling smart list")
                }
            });
        }
        Ok(SmartListsReply::text(404, LIST_NOT_FOUND))
    }

    async fn refresh_list(&self, id: &str) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let status = &self.refresh.status;
        let Some(guid) = parse_dotnet_guid(id) else {
            status.record_refused(
                id,
                &format!("List ({id})"),
                SmartListType::Playlist,
                INVALID_ID,
            );
            return Ok(SmartListsReply::text(400, INVALID_ID));
        };
        if let Some(playlist) = self.store.get_playlist(guid) {
            if !playlist.common.enabled {
                status.record_refused(
                    id,
                    &playlist.common.name,
                    SmartListType::Playlist,
                    "Cannot refresh disabled list",
                );
                return Ok(SmartListsReply::json(
                    400,
                    json!({ "message": format!("Cannot refresh disabled playlist '{}'. Please enable the playlist first.", playlist.common.name) }),
                ));
            }
            let name = playlist.common.name.clone();
            let message = manual::refresh_single(
                &self.refresh.queue,
                SmartListDto::Playlist(playlist.clone()),
            );
            // Upstream saves the list again: a queued refresh hands back no
            // playlist id, so only the save's own normalization lands.
            if let Err(error) = self.store.save_playlist(playlist) {
                tracing::error!(list_id = id, %error, "SmartLists: error refreshing single smart list");
                status.record_refused(
                    id,
                    &name,
                    SmartListType::Playlist,
                    &format!("Error refreshing smart list: {error}"),
                );
                return Ok(SmartListsReply::text(500, "Error refreshing smart list"));
            }
            return Ok(SmartListsReply::ok(json!({ "message": message })));
        }
        if let Some(collection) = self.store.get_collection(guid) {
            if !collection.common.enabled {
                status.record_refused(
                    id,
                    &collection.common.name,
                    SmartListType::Collection,
                    "Cannot refresh disabled list",
                );
                return Ok(SmartListsReply::json(
                    400,
                    json!({ "message": format!("Cannot refresh disabled collection '{}'. Please enable the collection first.", collection.common.name) }),
                ));
            }
            let name = collection.common.name.clone();
            let message = manual::refresh_single(
                &self.refresh.queue,
                SmartListDto::Collection(collection.clone()),
            );
            if let Err(error) = self.store.save_collection(collection) {
                tracing::error!(list_id = id, %error, "SmartLists: error refreshing single smart list");
                status.record_refused(
                    id,
                    &name,
                    SmartListType::Collection,
                    &format!("Error refreshing smart list: {error}"),
                );
                return Ok(SmartListsReply::text(500, "Error refreshing smart list"));
            }
            return Ok(SmartListsReply::ok(json!({ "message": message })));
        }
        status.record_refused(
            id,
            &format!("List ({id})"),
            SmartListType::Playlist,
            LIST_NOT_FOUND,
        );
        Ok(SmartListsReply::text(404, LIST_NOT_FOUND))
    }

    async fn refresh_all(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        Ok(refresh_reply(manual::refresh_all_playlists(
            &self.store,
            &self.refresh.queue,
        )))
    }

    async fn refresh_direct(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        Ok(refresh_reply(manual::refresh_all_lists(
            &self.store,
            &self.refresh.queue,
        )))
    }

    async fn refresh_status(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let status = &self.refresh.status;
        let ongoing: Vec<Value> = status
            .ongoing_operations()
            .iter()
            .map(operation_json)
            .collect();
        let history: Vec<Value> = status.refresh_history().iter().map(history_json).collect();
        let statistics = status.statistics(self.refresh.queue.queue_count());
        Ok(SmartListsReply::ok(json!({
            "ongoingOperations": ongoing,
            "history": history,
            "statistics": statistics_json(&statistics),
        })))
    }

    async fn refresh_history(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let history: Vec<Value> = self
            .refresh
            .status
            .refresh_history()
            .iter()
            .map(history_json)
            .collect();
        Ok(SmartListsReply::ok(Value::Array(history)))
    }

    async fn ongoing_operations(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let ongoing: Vec<Value> = self
            .refresh
            .status
            .ongoing_operations()
            .iter()
            .map(operation_json)
            .collect();
        Ok(SmartListsReply::ok(Value::Array(ongoing)))
    }

    async fn timer_status(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let auto = &self.refresh.auto;
        Ok(SmartListsReply::ok(timer_json(
            None,
            auto.is_schedule_timer_running(),
            auto.next_scheduled_check_time(),
            Some(chrono::Local::now()),
        )))
    }

    async fn restart_timer(&self) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let auto = &self.refresh.auto;
        if let Err(error) = auto.restart_schedule_timer() {
            tracing::error!(%error, "SmartLists: error restarting schedule timer");
            return Ok(SmartListsReply::text(
                500,
                "Error restarting schedule timer",
            ));
        }
        Ok(SmartListsReply::ok(timer_json(
            Some("Schedule timer restarted successfully"),
            auto.is_schedule_timer_running(),
            auto.next_scheduled_check_time(),
            None,
        )))
    }

    async fn user_page(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError> {
        self.user_page_reply(caller).await
    }

    async fn user_lists(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError> {
        self.user_lists_reply(caller).await
    }

    async fn user_get_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_get_list_reply(caller, id).await
    }

    async fn user_create_list(
        &self,
        caller: Option<Uuid>,
        body: Option<Value>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_create_list_reply(caller, body).await
    }

    async fn user_create_playlist(
        &self,
        caller: Option<Uuid>,
        body: Value,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_create_playlist_reply(caller, &body).await
    }

    async fn user_fields(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError> {
        self.user_fields_reply(caller).await
    }

    async fn user_capabilities(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_capabilities_reply(caller).await
    }

    async fn user_refresh_all(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_refresh_all_reply(caller).await
    }

    async fn user_enable_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_enable_reply(caller, id).await
    }

    async fn user_disable_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_disable_reply(caller, id).await
    }

    async fn user_update_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
        body: Value,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_update_reply(caller, id, body).await
    }

    async fn user_delete_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
        delete_jellyfin_list: bool,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_delete_reply(caller, id, delete_jellyfin_list)
            .await
    }

    async fn user_refresh_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.user_refresh_reply(caller, id).await
    }
}

/// `TriggerRefresh` / `RefreshAllPlaylistsDirect`'s answer: `409` for a
/// refresh already running, `500` for any other failure.
fn refresh_reply(result: manual::RefreshResult) -> SmartListsReply {
    if result.success {
        SmartListsReply::ok(json!({ "message": result.notification_message }))
    } else if result.notification_message.contains("already in progress") {
        SmartListsReply::json(409, json!({ "message": result.notification_message }))
    } else {
        SmartListsReply::text(500, result.notification_message)
    }
}

/// The timer routes' body: `message` (a restart), `isRunning`,
/// `nextScheduledCheck` (UTC) and `currentTime` (the status, local), nulls
/// left out.
fn timer_json(
    message: Option<&str>,
    is_running: bool,
    next_check: Option<chrono::DateTime<chrono::Utc>>,
    current_time: Option<chrono::DateTime<chrono::Local>>,
) -> Value {
    let mut body = serde_json::Map::new();
    if let Some(message) = message {
        body.insert("message".to_owned(), Value::from(message));
    }
    body.insert("isRunning".to_owned(), Value::from(is_running));
    if let Some(next) = next_check {
        body.insert(
            "nextScheduledCheck".to_owned(),
            Value::from(round_trip_utc(next)),
        );
    }
    if let Some(now) = current_time {
        body.insert("currentTime".to_owned(), Value::from(round_trip_local(now)));
    }
    Value::Object(body)
}

/// `BadRequest(new ProblemDetails { Title = "Validation Error", Detail })`.
fn validation_problem(detail: impl Into<String>) -> SmartListsReply {
    SmartListsReply::problem(400, SmartListsProblem::new(VALIDATION_ERROR, detail))
}

/// A conversion's `400` (`Title = "Conversion Error"`).
fn conversion_problem(detail: &str) -> SmartListsReply {
    SmartListsReply::problem(400, SmartListsProblem::new("Conversion Error", detail))
}

/// `UpdateCollectionInternal`'s catch-all `500`.
fn collection_update_failed(id: &str, error: &dyn std::fmt::Display) -> SmartListsReply {
    tracing::error!(list_id = id, %error, "SmartLists: error updating smart collection");
    SmartListsReply::text(500, "Error updating smart collection")
}

/// `UpdateSmartList`'s catch-all `500` (a conversion's failure).
fn list_update_failed(id: &str, error: &dyn std::fmt::Display) -> SmartListsReply {
    tracing::error!(list_id = id, %error, "SmartLists: error updating smart list");
    SmartListsReply::text(500, "Error updating smart list")
}

/// `UpdatePlaylistInternal`'s catch-all `500`.
fn update_failed(id: &str, error: &dyn std::fmt::Display) -> SmartListsReply {
    tracing::error!(list_id = id, %error, "SmartLists: error updating smart playlist");
    SmartListsReply::text(500, "Error updating smart playlist")
}

/// The request's list as `SmartListDtoJsonConverter` binds it. A body it
/// refuses is ASP.NET's model-state answer: a `400` keyed `$`, and, for the
/// `[Required]` body of `UpdateSmartList` (`required`), the parameter's own
/// complaint.
fn bind_list(body: Value, required: bool) -> Result<SmartListDto, SmartListsReply> {
    SmartListDto::from_json_value(body).map_err(|error| {
        tracing::debug!(%error, "SmartLists: a list body does not bind");
        let mut errors = vec![("$".to_owned(), error.to_string())];
        if required {
            errors.push(("list".to_owned(), LIST_REQUIRED.to_owned()));
        }
        SmartListsReply {
            status: 400,
            body: SmartListsBody::Validation(errors),
            location: None,
        }
    })
}

/// `Guid.TryParse(id) && id != Guid.Empty`.
fn parse_user(user_id: &str) -> Option<Uuid> {
    parse_dotnet_guid(user_id).filter(|id| !id.is_nil())
}

/// `Order ??= new OrderDto { SortOptions = [] }`, and an empty sort list
/// for one without.
fn default_order(list: &mut SmartListCommon) {
    let order = list.order.get_or_insert_with(OrderDto::default);
    if order.sort_options.as_ref().is_none_or(Vec::is_empty) {
        order.sort_options = Some(Vec::new());
    }
}

/// `UpdatePlaylistInternal`: the stored playlist's legacy single user as
/// its one mapping (`N` form).
fn migrate_legacy_user(existing: &mut SmartPlaylistDto) {
    if existing.user_playlists.as_ref().is_none_or(Vec::is_empty)
        && let Some(user_id) = existing.common.user_id.as_deref().filter(|u| !u.is_empty())
    {
        existing.user_playlists = Some(vec![UserPlaylistMapping {
            user_id: playlists::normalize_user_id(user_id),
            jellyfin_playlist_id: existing.jellyfin_playlist_id.clone(),
        }]);
    }
}

/// `UpdatePlaylistInternal`: a body without users keeps its legacy
/// `UserId` as the one mapping, else the stored playlist's users.
fn default_users(existing: &SmartPlaylistDto, playlist: &mut SmartPlaylistDto) {
    if !playlist.user_playlists.as_ref().is_none_or(Vec::is_empty) {
        return;
    }
    if let Some(user_id) = playlist.common.user_id.clone().filter(|u| !u.is_empty()) {
        playlist.user_playlists = Some(vec![UserPlaylistMapping {
            user_id,
            jellyfin_playlist_id: None,
        }]);
    } else if existing
        .user_playlists
        .as_ref()
        .is_some_and(|m| !m.is_empty())
    {
        playlist.user_playlists.clone_from(&existing.user_playlists);
    }
}

/// Each new mapping takes the Jellyfin playlist its user had: only when there
/// was one, or, `overwrite` (after a disable deleted them), whatever there
/// was.
fn carry_playlist_ids(
    existing: &SmartPlaylistDto,
    playlist: &mut SmartPlaylistDto,
    overwrite: bool,
) {
    if !overwrite && existing.user_playlists.is_none() {
        return;
    }
    let Some(mappings) = playlist.user_playlists.as_mut() else {
        return;
    };
    for mapping in mappings {
        let previous = playlists::find_mapping(existing, &mapping.user_id)
            .and_then(|m| m.jellyfin_playlist_id.clone());
        if overwrite {
            mapping.jellyfin_playlist_id = previous;
        } else if let Some(previous) = previous.filter(|id| !id.is_empty()) {
            mapping.jellyfin_playlist_id = Some(previous);
        }
    }
}

/// `UpdatePlaylistInternal`: what an edit never changes — the creation
/// date, the creator (when the body names none), the last refresh's counts
/// and time, and the uploaded images.
fn keep_existing_state(old: &SmartListCommon, list: &mut SmartListCommon) {
    keep_creation(old, list);
    if old.item_count.is_some() {
        list.item_count = old.item_count;
    }
    if old.total_runtime_minutes.is_some() {
        list.total_runtime_minutes = old.total_runtime_minutes;
    }
    if old.last_refreshed.is_some() {
        list.last_refreshed.clone_from(&old.last_refreshed);
    }
}

/// What every edit and conversion keeps: the creator (when the body names
/// none), the creation date and the uploaded images.
fn keep_creation(old: &SmartListCommon, list: &mut SmartListCommon) {
    if list.created_by_user_id.as_deref().is_none_or(str::is_empty)
        && old
            .created_by_user_id
            .as_deref()
            .is_some_and(|c| !c.is_empty())
    {
        list.created_by_user_id.clone_from(&old.created_by_user_id);
    }
    if old.date_created.is_some() {
        list.date_created.clone_from(&old.date_created);
    }
    if old.custom_images.as_ref().is_some_and(|i| !i.is_empty()) {
        list.custom_images.clone_from(&old.custom_images);
    }
}

/// `value` as Jellyfin's MVC JSON writes it: PascalCase (the DTOs' own
/// names) and nulls left out (`WhenWritingNull`).
fn api_json<T: Serialize>(value: &T) -> Result<Value, ServiceError> {
    serde_json::to_value(value)
        .map(without_nulls)
        .map_err(|e| ServiceError::backend(e.to_string()))
}

/// `value` without its `null` members, at every depth.
fn without_nulls(value: Value) -> Value {
    match value {
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, without_nulls(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(without_nulls).collect()),
        other => other,
    }
}

/// The `GetUsers` rows over `(id, name)` pairs: `PlaylistUserResolver.GetAllUsers`
/// (the users with an id, by name, case-blind), each as `{ Id, Name }`, the
/// id in the `N` form Jellyfin writes a `Guid` in.
fn user_rows<'a>(users: impl IntoIterator<Item = (&'a str, &'a str)>) -> Value {
    let mut rows: Vec<(Uuid, &str)> = users
        .into_iter()
        .filter_map(|(id, name)| parse_user(id).map(|id| (id, name)))
        .collect();
    rows.sort_by(|a, b| compare_ordinal_ignore_case(a.1, b.1));
    Value::Array(
        rows.into_iter()
            .map(|(id, name)| json!({ "Id": playlists::normalize_uuid(id), "Name": name }))
            .collect(),
    )
}

/// The `GetLibraries` rows: each virtual folder as `{ Id, Name,
/// CollectionType }`, by name (`OrderBy(l => l.Name)`: the invariant
/// culture's order, a library without a name first).
fn library_rows(folders: Vec<VirtualFolderInfo>) -> Result<Value, serde_json::Error> {
    let mut rows: Vec<(Option<String>, Value)> = Vec::with_capacity(folders.len());
    for folder in folders {
        let mut row = serde_json::Map::new();
        if let Some(id) = &folder.item_id {
            row.insert("Id".to_owned(), Value::String(id.clone()));
        }
        if let Some(name) = &folder.name {
            row.insert("Name".to_owned(), Value::String(name.clone()));
        }
        if let Some(collection_type) = folder.collection_type {
            row.insert(
                "CollectionType".to_owned(),
                serde_json::to_value(collection_type)?,
            );
        }
        rows.push((folder.name, Value::Object(row)));
    }
    rows.sort_by(|a, b| match (a.0.as_deref(), b.0.as_deref()) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a), Some(b)) => invariant_cmp(a, b),
    });
    Ok(Value::Array(rows.into_iter().map(|(_, row)| row).collect()))
}

#[cfg(test)]
pub(crate) mod tests;
