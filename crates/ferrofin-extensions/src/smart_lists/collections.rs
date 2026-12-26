// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The collection writer (`Services/Collections/CollectionService.cs`) and
//! the refresh queue's collection part
//! (`RefreshQueueService.ProcessCollectionRefreshAsync`).
//!
//! A smart collection is one box set, server-wide, whose rules read its
//! owner's library and data (`UserId`). Where each upstream member goes:
//!
//! | Upstream member | Where |
//! |---|---|
//! | `ProcessPlaylistRefreshWithCachedMediaAsync`, `ProcessCollectionRefreshAsync` | [`CollectionRefresher::process_with_cached_media`] |
//! | `GetAllUserMediaForPlaylist`, `GetAllMedia` | the refresher's pool read over a [`PlaylistMediaSource`], containers and Live TV channels read apart |
//! | `UpdateCollectionItemsAsync`, `CreateNewCollectionAsync`, `FinalizeCollectionMetadataAsync`, `SetCollectionDisplayOrder`, `ApplyCustomMetadataAsync` | one [`SmartCollectionSave`] per refresh, and the owner's favorite |
//! | `UpdateAggregateMetadata` | [`collection_aggregate`] computes it; the save writes it and re-rates |
//! | `DeleteOrphanedTetheredCollections` | the refresher, after an update or create |
//! | `WrittenMembers` | the members the drain's box set snapshot gets ([`RefreshCache::on_collection_written`]) |
//! | `DeleteAsync`, `DisableAsync`, `DeleteSmartListAsync` | [`CollectionRefresher::delete`], [`CollectionRefresher::disable`], [`CollectionRefresher::delete_smart_list`] |
//! | `RemoveSmartSuffixAsync` | [`CollectionRefresher::remove_smart_suffix`] |
//! | `ApplyCustomImagesToCollectionAsync`, `RemoveOrphanedCustomImages`, `GetImageFileName`, `RefreshCollectionMetadataAsync`, `SetPhotoForCollection`, `RestoreUnbadgedCoversAsync` and their helpers | `TODO(smart-lists): images` at each hook |
//!
//! [`SmartCollectionWriter`] hands the routes' refreshes to the queue.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{UserDataManager, UserManager};
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::smart_lists::{
    CatalogContainer, ProviderIdChange, SmartCollectionRecord, SmartCollectionSave,
    SmartCollectionStore, SmartPlaylistCustomMetadata, SmartPlaylistStore,
};
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use ferrofin_util::string_extensions::{equals_ordinal_ignore_case, ordinal_ignore_case_key};
use uuid::Uuid;

use super::factory::{CatalogServices, RefreshCache};
use super::fields::FieldRequirements;
use super::model::{
    JsonDateTime, RefreshTriggerType, SmartCollectionDto, SmartListCommon, SmartListDto,
};
use super::name_formatter::NameAffixes;
use super::playlists::{
    LibraryMediaSource, MediaTypeError, MediaTypesKey, PlaylistMediaSource, RefreshOutcome,
    UserMediaQuery, apply_favorite, base_item_kinds_from_media_types, custom_tags,
    evaluation_seams, list_error, non_blank, playlist_guid, total_runtime_minutes,
    uses_library_name_rule,
};
use super::prefilters::PrefilterContext;
use super::refresh::queue::{Drain, ProgressFn, RefreshQueue, RefreshQueueItem};
use super::service::{CollectionWriter, RefreshOperation};
use super::smart_list::{EvaluationContext, SmartList};
use super::store::SmartListStore;
use super::{EXTENSION_ID, SmartListsConfig};
use crate::ExtensionContext;

/// `SetCollectionDisplayOrder`'s value: "Default" keeps the members in the
/// order the collection lists them.
pub const DISPLAY_ORDER: &str = "Default";

/// `UpdateAggregateMetadata`: the cumulative runtime of the non-folder
/// members, and their genres and studios, each once case-blind (its first
/// spelling), sorted case-blind so a reordering is no change. Unlike a
/// playlist's, it runs whatever the box set's locks: the lock is the
/// plugin's own.
#[must_use]
pub fn collection_aggregate(children: &[BaseItemEntity]) -> (i64, Vec<String>, Vec<String>) {
    let ticks = children
        .iter()
        .filter(|c| !c.is_folder)
        .map(|c| c.run_time_ticks.unwrap_or(0))
        .fold(0, i64::wrapping_add);
    let sorted = |columns: Vec<Option<&str>>| {
        let mut seen = HashSet::new();
        let mut values: Vec<String> = columns
            .into_iter()
            .flatten()
            .flat_map(|c| c.split('|'))
            .filter(|v| !v.is_empty())
            .filter(|v| seen.insert(ordinal_ignore_case_key(v)))
            .map(str::to_owned)
            .collect();
        values.sort_by_cached_key(|v| ordinal_ignore_case_key(v));
        values
    };
    let genres = sorted(children.iter().map(|c| c.genres.as_deref()).collect());
    let studios = sorted(children.iter().map(|c| c.studios.as_deref()).collect());
    (ticks, genres, studios)
}

/// Whether `record` is tethered to the smart list `id` (case-blind).
fn tethered_to(record: &SmartCollectionRecord, id: &str) -> bool {
    record
        .smart_list_id
        .as_deref()
        .is_some_and(|t| equals_ordinal_ignore_case(t, id))
}

/// The collection's own list id, when it has one.
fn list_id(collection: &SmartCollectionDto) -> Option<&str> {
    collection.common.id.as_deref().filter(|i| !i.is_empty())
}

/// `CollectionService` and the refresh queue's collection part, over the
/// seams.
pub struct CollectionRefresher {
    collections: Arc<dyn SmartCollectionStore>,
    containers: Arc<dyn SmartPlaylistStore>,
    media: Arc<dyn PlaylistMediaSource>,
    users: Arc<dyn UserManager>,
    user_data: Arc<dyn UserDataManager>,
    plugins: Arc<dyn PluginManager>,
    store: Arc<SmartListStore>,
    services: CatalogServices,
    prefilter: PrefilterContext,
}

impl CollectionRefresher {
    /// The refresher over these seams: `collections` writes the box sets,
    /// `containers` deletes them; `prefilter` carries the prefilters'
    /// queries.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        collections: Arc<dyn SmartCollectionStore>,
        containers: Arc<dyn SmartPlaylistStore>,
        media: Arc<dyn PlaylistMediaSource>,
        users: Arc<dyn UserManager>,
        user_data: Arc<dyn UserDataManager>,
        plugins: Arc<dyn PluginManager>,
        store: Arc<SmartListStore>,
        services: CatalogServices,
        prefilter: PrefilterContext,
    ) -> Self {
        Self {
            collections,
            containers,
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
            Arc::clone(&cx.smart_collections),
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
    async fn affixes(&self) -> NameAffixes {
        let config = self.config().await;
        NameAffixes::new(&config.playlist_name_prefix, &config.playlist_name_suffix)
    }

    /// `CollectionStore.SaveAsync`.
    fn save(&self, collection: &mut SmartCollectionDto) -> Result<(), ServiceError> {
        let saved = self
            .store
            .save_collection(collection.clone())
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        *collection = saved;
        Ok(())
    }

    // ---- The refresh queue's part ----

    /// One refresh of `collection`, outside the queue:
    /// [`Self::refresh_in_drain`] in a drain of its own.
    ///
    /// # Errors
    /// As [`Self::refresh_in_drain`].
    pub async fn refresh(&self, collection: SmartCollectionDto) -> Result<(), ServiceError> {
        self.refresh_in_drain(collection, &mut Drain::detached(), None)
            .await
    }

    /// `RefreshQueueService.ProcessCollectionRefreshAsync`: the owner's pool
    /// (read once per drain for each [`MediaTypesKey`]), then the refresh,
    /// saving the list through the store. A written collection makes the
    /// drain's `Collection`-typed pools stale.
    ///
    /// # Errors
    /// No valid owner ("Invalid owner user ID for collection …", "Owner user
    /// … not found for collection …"), or a failed refresh ("Collection
    /// refresh failed: …").
    #[tracing::instrument(skip_all, fields(smart_list = collection.common.id.as_deref().unwrap_or_default()))]
    pub async fn refresh_in_drain(
        &self,
        mut collection: SmartCollectionDto,
        drain: &mut Drain,
        progress: Option<&ProgressFn>,
    ) -> Result<(), ServiceError> {
        let name = collection.common.name.clone();
        let Some(owner_id) = collection
            .common
            .user_id
            .as_deref()
            .and_then(parse_dotnet_guid)
            .filter(|id| !id.is_nil())
        else {
            tracing::error!(collection = %name, user_id = ?collection.common.user_id, "SmartLists: invalid owner user ID for collection");
            return Err(ServiceError::invalid_input(format!(
                "Invalid owner user ID for collection {name}"
            )));
        };
        let Some(owner) = self.users.get_user_by_id(owner_id).await? else {
            tracing::error!(user_id = %owner_id, collection = %name, "SmartLists: owner user not found for collection");
            return Err(ServiceError::invalid_input(format!(
                "Owner user {owner_id} not found for collection {name}"
            )));
        };
        drain.apply_pending();
        let owner = Arc::new(owner);
        let affixes = self.affixes().await;
        let config = self.config().await;
        let mut prefilter = self.prefilter.clone();
        prefilter.affixes = Arc::new(affixes.clone());
        let cx = EvaluationContext {
            services: self.services.clone(),
            prefilter,
            processing_batch_size: config.processing_batch_size,
        };
        let key = MediaTypesKey::create(&collection.common.media_types, Some(&collection.common));
        let media = if let Some(media) = drain.pool(owner_id, &key) {
            media.clone()
        } else {
            tracing::debug!(collection = %name, media_types = %key, "SmartLists: cache miss for media types, fetching media");
            let media = self
                .user_media(&owner, &collection.common, drain.cache(owner_id))
                .await?;
            drain.set_pool(owner_id, key, media.clone());
            media
        };
        if let Some(progress) = progress {
            progress(0, media.len());
        }
        let outcome = self
            .process_with_cached_media(
                &mut collection,
                owner_id,
                &media,
                drain.cache(owner_id),
                &cx,
                &affixes,
                progress,
            )
            .await;
        // The written (or deleted) box set makes `Collection`-typed pools stale.
        drain.invalidate_container_media("Collection");
        let outcome = outcome?;
        if outcome.success {
            tracing::info!(collection = %name, outcome = %outcome.message, "SmartLists: refreshed collection");
            Ok(())
        } else {
            Err(ServiceError::backend(format!(
                "Collection refresh failed: {}",
                outcome.message
            )))
        }
    }

    /// `GetAllUserMediaForPlaylist`: at least one media type, then
    /// `GetAllMedia` in the owner's context, whose extras' series go into
    /// `cache`.
    async fn user_media(
        &self,
        owner: &Arc<UserEntity>,
        list: &SmartListCommon,
        cache: &mut RefreshCache,
    ) -> Result<Vec<Uuid>, ServiceError> {
        if list.media_types.is_empty() {
            tracing::error!(collection = %list.name, "SmartLists: smart collection has no media types specified. At least one media type must be selected.");
            return Err(ServiceError::invalid_input(
                MediaTypeError::NoneSelected.to_string(),
            ));
        }
        let kinds = base_item_kinds_from_media_types(&list.media_types, Some(list))
            .map_err(|e| ServiceError::invalid_input(e.to_string()))?;
        let media = self
            .media
            .user_media(
                owner,
                &UserMediaQuery {
                    kinds,
                    include_virtual_items: uses_library_name_rule(Some(list)),
                    include_extras: list.include_extras,
                    split_unscoped: true,
                },
            )
            .await?;
        for (extra, series) in &media.extra_owner_series {
            cache.set_extra_owner_series(*extra, *series);
        }
        Ok(media.ids)
    }

    // ---- CollectionService ----

    /// `ProcessPlaylistRefreshWithCachedMediaAsync`: the refresh, then
    /// `LastRefreshed` stamped and the list saved when it succeeded.
    ///
    /// # Errors
    /// The refresh could not read or write the library, or the final save
    /// failed (upstream lets both throw).
    #[allow(clippy::too_many_arguments)]
    pub async fn process_with_cached_media(
        &self,
        collection: &mut SmartCollectionDto,
        owner_id: Uuid,
        media: &[Uuid],
        cache: &mut RefreshCache,
        cx: &EvaluationContext,
        affixes: &NameAffixes,
        progress: Option<&ProgressFn>,
    ) -> Result<RefreshOutcome, ServiceError> {
        let outcome = self
            .process_refresh(collection, owner_id, media, cache, cx, affixes, progress)
            .await?;
        if outcome.success {
            collection.common.last_refreshed = Some(JsonDateTime::from_utc(chrono::Utc::now()));
            self.save(collection)?;
        }
        Ok(outcome)
    }

    /// `ProcessCollectionRefreshAsync`.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn process_refresh(
        &self,
        collection: &mut SmartCollectionDto,
        owner_id: Uuid,
        media: &[Uuid],
        cache: &mut RefreshCache,
        cx: &EvaluationContext,
        affixes: &NameAffixes,
        progress: Option<&ProgressFn>,
    ) -> Result<RefreshOutcome, ServiceError> {
        // The queue reloads the list first: one disabled while it waited is
        // not rebuilt.
        if !collection.common.enabled {
            tracing::debug!(collection = %collection.common.name, "SmartLists: smart collection is disabled, skipping refresh");
            return Ok(RefreshOutcome::ok(
                "Collection is disabled".to_owned(),
                String::new(),
            ));
        }
        let name = collection.common.name.clone();
        let mut smart_list = SmartList::from_collection(collection).map_err(list_error)?;
        if let Some(progress) = progress {
            progress(0, media.len());
        }

        // Upstream pre-fetches the external lists the rules name and leaves
        // the collection unchanged when one cannot be read.
        // TODO(smart-lists): external lists — no list is fetched yet
        // (`ExternalListService`), so a list naming one is never written.
        let sets = collection
            .common
            .expression_sets
            .clone()
            .unwrap_or_default();
        let requirements = FieldRequirements::analyze(&sets, None, None);
        if !requirements.external_list_urls.is_empty() {
            let message = format!(
                "Could not fetch external list(s) {}; collection '{name}' was left unchanged",
                requirements.external_list_urls.join(", ")
            );
            tracing::warn!(collection = %name, "SmartLists: {message}");
            return Ok(RefreshOutcome::failed(message));
        }
        // TODO(smart-lists): SimilarTo scoring is not ported. Evaluating the
        // other rules alone would write a list wider than upstream's (a
        // group's SimilarTo narrows it), so the collection is left unchanged, as
        // for an external list that cannot be read.
        if !requirements.similar_to_expressions.is_empty() {
            let message = format!(
                "'Similar To' rules are not supported yet; collection '{name}' was left unchanged"
            );
            tracing::warn!(collection = %name, "SmartLists: {message}");
            return Ok(RefreshOutcome::failed(message));
        }

        let new_items = smart_list
            .filter_playlist_items(media, owner_id, cache, cx, progress)
            .await
            .map_err(list_error)?;
        let mut seen = HashSet::new();
        let distinct: Vec<Uuid> = new_items
            .into_iter()
            .filter(|id| seen.insert(*id))
            .collect();
        // Grouped results are box sets the pool never held: they are read
        // by id, and kept when they exist.
        cache
            .load_rows(&cx.services, &distinct)
            .await
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        let pool: HashSet<Uuid> = media.iter().copied().collect();
        let grouped = collection.common.group_into_collections;
        let members: Vec<Uuid> = distinct
            .into_iter()
            .filter(|id| pool.contains(id) || (grouped && cache.row(*id).is_some()))
            .collect();
        let count = members.len();
        collection.common.item_count = Some(i32::try_from(count).unwrap_or(i32::MAX));
        collection.common.total_runtime_minutes =
            total_runtime_minutes(members.iter().map(|id| cache.row(*id)));

        let mut existing = match playlist_guid(collection.jellyfin_collection_id.as_deref()) {
            Some(id) => self.collections.smart_collection(id).await?,
            None => None,
        };
        // Recovery: a stale stored id finds the box set by its tether, before
        // the minimum check so a recovered one below it is deleted.
        if existing.is_none()
            && let Some(list) = list_id(collection)
        {
            existing = self
                .collections
                .tethered_smart_collections(list)
                .await?
                .into_iter()
                .next();
            if let Some(found) = &existing {
                tracing::info!(collection = %found.name, collection_id = %found.id, "SmartLists: recovered collection via SmartLists provider ID; stored Jellyfin collection ID was stale");
                collection.jellyfin_collection_id = Some(found.id.simple().to_string());
            }
        }

        if let Some(min_items) = collection.common.min_items.filter(|m| *m > 0)
            && i64::try_from(count).unwrap_or(i64::MAX) < i64::from(min_items)
        {
            if let Some(found) = &existing {
                tracing::info!(collection = %name, count, min_items, "SmartLists: smart collection is below its minimum, deleting Jellyfin collection");
                self.containers.delete_tethered_container(found.id).await?;
                cache.on_container_removed(found.id);
            }
            collection.jellyfin_collection_id = None;
            return Ok(RefreshOutcome::ok(
                format!(
                    "Collection '{}' has {count} item(s), below its minimum of {min_items} - hidden",
                    affixes.format(&name)
                ),
                String::new(),
            ));
        }

        let smart_name = affixes.format(&name);
        let children: Vec<BaseItemEntity> = members
            .iter()
            .filter_map(|id| cache.row(*id).cloned())
            .collect();
        if let Some(found) = existing {
            tracing::debug!(collection = %found.name, collection_id = %found.id, "SmartLists: processing existing collection");
            self.finalize(
                collection,
                &found,
                &smart_name,
                owner_id,
                &members,
                &children,
            )
            .await?;
            collection.common.last_refreshed = Some(JsonDateTime::from_utc(chrono::Utc::now()));
            self.delete_orphaned_tethered(collection, found.id, cache)
                .await;
            cache.on_collection_written(written(collection, found.id, &smart_name, &members));
            return Ok(RefreshOutcome::ok(
                format!("Updated collection '{smart_name}' with {count} items"),
                found.id.simple().to_string(),
            ));
        }

        tracing::debug!(collection = %name, "SmartLists: creating new collection");
        let created = self
            .collections
            .create_smart_collection(&smart_name, &members, list_id(collection))
            .await?;
        let Some(record) = self.collections.smart_collection(created).await? else {
            tracing::warn!(collection_id = %created, "SmartLists: failed to retrieve newly created collection");
            tracing::error!(collection = %name, "SmartLists: failed to create collection - no valid collection ID returned");
            return Ok(RefreshOutcome::failed(format!(
                "Failed to create collection '{name}' - the collection could not be retrieved after creation"
            )));
        };
        // TODO(smart-lists): images — ApplyCustomImagesToCollectionAsync for the new box set.
        self.finalize(
            collection,
            &record,
            &smart_name,
            owner_id,
            &members,
            &children,
        )
        .await?;
        let created_n = created.simple().to_string();
        collection.jellyfin_collection_id = Some(created_n.clone());
        self.delete_orphaned_tethered(collection, created, cache)
            .await;
        collection.common.last_refreshed = Some(JsonDateTime::from_utc(chrono::Utc::now()));
        cache.on_collection_written(written(collection, created, &smart_name, &members));
        Ok(RefreshOutcome::ok(
            format!("Created collection '{name}' with {count} items"),
            created_n,
        ))
    }

    /// The members written and `FinalizeCollectionMetadataAsync` in one
    /// save: the name, the tether (stamped on box sets made before it
    /// existed), the lock, no Tmdb id, the aggregate metadata,
    /// `DisplayOrder` and the custom metadata; then the owner's favorite.
    async fn finalize(
        &self,
        collection: &SmartCollectionDto,
        record: &SmartCollectionRecord,
        smart_name: &str,
        owner_id: Uuid,
        members: &[Uuid],
        children: &[BaseItemEntity],
    ) -> Result<(), ServiceError> {
        let (ticks, genres, studios) = collection_aggregate(children);
        let mut save = SmartCollectionSave {
            id: record.id,
            is_locked: (!record.is_locked).then_some(true),
            remove_tmdb_id: true,
            display_order: Some(DISPLAY_ORDER.to_owned()),
            items: Some(members.to_vec()),
            run_time_ticks: Some(ticks),
            genres: Some(genres),
            studios: Some(studios),
            rerate: true,
            custom: Some(SmartPlaylistCustomMetadata {
                sort_title: non_blank(collection.common.sort_title.as_ref()),
                overview: non_blank(collection.common.overview.as_ref()),
                tags: collection.common.tags.as_deref().map(custom_tags),
            }),
            ..SmartCollectionSave::default()
        };
        if record.name != smart_name {
            tracing::debug!(from = %record.name, to = smart_name, "SmartLists: collection name changing");
            save.name = Some(smart_name.to_owned());
        }
        if let Some(list) = list_id(collection)
            && !tethered_to(record, list)
        {
            save.smart_list_id = ProviderIdChange::Set(list.to_owned());
        }
        self.collections.save_smart_collection(&save).await?;
        // TODO(smart-lists): images — ApplyCustomImagesToCollectionAsync,
        // RefreshCollectionMetadataAsync and SetPhotoForCollection (the
        // uploaded covers, the generated collage and its badge).
        apply_favorite(
            self.user_data.as_ref(),
            collection.common.favorite,
            record.id,
            owner_id,
        )
        .await;
        Ok(())
    }

    /// `DeleteOrphanedTetheredCollections`: the other box sets tethered to
    /// the list go. Failures are logged.
    async fn delete_orphaned_tethered(
        &self,
        collection: &SmartCollectionDto,
        canonical: Uuid,
        cache: &mut RefreshCache,
    ) {
        let Some(list) = list_id(collection) else {
            return;
        };
        let tethered = match self.collections.tethered_smart_collections(list).await {
            Ok(tethered) => tethered,
            Err(error) => {
                tracing::warn!(collection = %collection.common.name, %error, "SmartLists: failed to clean up orphaned duplicate collections, continuing");
                return;
            }
        };
        for orphan in tethered.into_iter().filter(|c| c.id != canonical) {
            tracing::warn!(collection = %orphan.name, collection_id = %orphan.id, smart_list = list, "SmartLists: deleting orphaned duplicate collection");
            match self.containers.delete_tethered_container(orphan.id).await {
                Ok(()) => cache.on_container_removed(orphan.id),
                Err(error) => {
                    tracing::warn!(collection = %orphan.name, collection_id = %orphan.id, %error, "SmartLists: failed to delete orphaned duplicate collection, continuing with remaining orphans");
                }
            }
        }
    }

    /// `DeleteAsync`: deletes the box set `collection` names, clearing its
    /// id when it is deleted or already gone. The caller saves the list.
    ///
    /// # Errors
    /// The box set could not be read or deleted; the id stays.
    pub async fn delete(&self, collection: &mut SmartCollectionDto) -> Result<(), ServiceError> {
        let Some(id) = playlist_guid(collection.jellyfin_collection_id.as_deref()) else {
            tracing::warn!(collection = %collection.common.name, "SmartLists: no Jellyfin collection ID available for collection; cannot delete Jellyfin collection");
            return Ok(());
        };
        let Some(found) = self.collections.smart_collection(id).await? else {
            tracing::warn!(collection_id = %id, "SmartLists: no Jellyfin collection found by ID for deletion; it may have been deleted by hand");
            collection.jellyfin_collection_id = None;
            return Ok(());
        };
        tracing::info!(collection = %found.name, collection_id = %found.id, "SmartLists: deleting Jellyfin collection");
        self.containers.delete_tethered_container(found.id).await?;
        collection.jellyfin_collection_id = None;
        Ok(())
    }

    /// `DisableAsync`: [`Self::delete`].
    ///
    /// # Errors
    /// As [`Self::delete`].
    pub async fn disable(&self, collection: &mut SmartCollectionDto) -> Result<(), ServiceError> {
        self.delete(collection).await?;
        tracing::info!(collection = %collection.common.name, "SmartLists: disabled smart collection");
        Ok(())
    }

    /// Hands one box set back as an ordinary collection: no tether,
    /// unlocked, and the smart name stripped when it is the formatted one.
    async fn untether(
        &self,
        record: &SmartCollectionRecord,
        collection: &SmartCollectionDto,
        rename: bool,
        affixes: &NameAffixes,
    ) -> Result<(), ServiceError> {
        let name = if rename {
            let expected = affixes.format(&collection.common.name);
            if record.name == expected {
                Some(collection.common.name.clone())
            } else {
                tracing::warn!(name = %record.name, expected = %expected, "SmartLists: collection name doesn't match expected smart format; skipping rename");
                None
            }
        } else {
            None
        };
        self.collections
            .save_smart_collection(&SmartCollectionSave {
                id: record.id,
                name,
                smart_list_id: ProviderIdChange::Remove,
                is_locked: Some(false),
                ..SmartCollectionSave::default()
            })
            .await
        // TODO(smart-lists): images — RestoreUnbadgedCoversAsync after the save.
    }

    /// `RemoveSmartSuffixAsync`: keeps the box set `collection` names (and
    /// any other tethered to it) as an ordinary collection.
    ///
    /// # Errors
    /// A box set could not be read or saved.
    pub async fn remove_smart_suffix(
        &self,
        collection: &SmartCollectionDto,
    ) -> Result<(), ServiceError> {
        let affixes = self.affixes().await;
        let list = list_id(collection);
        let mut existing = None;
        if let Some(id) = playlist_guid(collection.jellyfin_collection_id.as_deref()) {
            existing = self.collections.smart_collection(id).await?;
            if existing.is_none() {
                tracing::warn!(collection_id = %id, "SmartLists: no Jellyfin collection found by ID for suffix removal; it may have been deleted by hand");
            }
        } else {
            tracing::warn!(collection = %collection.common.name, "SmartLists: no Jellyfin collection ID available for collection");
        }
        if let Some(found) = &existing
            && found.smart_list_id.is_some()
            && !list.is_some_and(|l| tethered_to(found, l))
        {
            tracing::warn!(collection = %found.name, "SmartLists: stored ID points at an item tethered to a different smart list; skipping");
            existing = None;
        }
        if let Some(found) = &existing {
            tracing::info!(collection = %found.name, collection_id = %found.id, "SmartLists: removing smart collection suffix");
            self.untether(found, collection, true, &affixes).await?;
        }
        if let Some(list) = list {
            for found in self.collections.tethered_smart_collections(list).await? {
                if existing.as_ref().is_some_and(|e| e.id == found.id) {
                    continue;
                }
                self.untether(&found, collection, false, &affixes).await?;
                tracing::info!(collection = %found.name, collection_id = %found.id, "SmartLists: stripped smart list tether from collection via fallback sweep; stored ID was stale or mismatched");
            }
        }
        Ok(())
    }

    /// `DeleteSmartListAsync`: the box set deleted or kept, then the list
    /// removed from the store. Upstream's
    /// `AutoRefreshService.RemoveCollectionFromCache` is the caller's.
    ///
    /// # Errors
    /// The box set could not be deleted or kept, or the store could not
    /// delete.
    pub async fn delete_smart_list(
        &self,
        id: Uuid,
        collection: &mut SmartCollectionDto,
        delete_jellyfin_list: bool,
    ) -> Result<(), ServiceError> {
        if delete_jellyfin_list {
            self.delete(collection).await?;
            tracing::info!(collection = %collection.common.name, "SmartLists: deleted smart collection");
        } else {
            self.remove_smart_suffix(collection).await?;
            tracing::info!(collection = %collection.common.name, "SmartLists: deleted smart collection configuration");
        }
        self.store
            .delete(id)
            .map_err(|e| ServiceError::backend(e.to_string()))
    }
}

/// The box set a refresh just wrote, as the drain's box set snapshot holds
/// it (`OnCollectionWritten`'s arguments).
fn written(
    collection: &SmartCollectionDto,
    id: Uuid,
    name: &str,
    members: &[Uuid],
) -> CatalogContainer {
    CatalogContainer {
        id,
        name: name.to_owned(),
        smart_list_id: list_id(collection).map(str::to_owned),
        owner_user_id: None,
        open_access: false,
        member_ids: members.to_vec(),
    }
}

/// [`CollectionWriter`] over a [`CollectionRefresher`] and the refresh
/// queue: a refresh is queued as the controller queues it (a manual
/// trigger); the deletes and keeps run in the request.
pub struct SmartCollectionWriter {
    refresher: Arc<CollectionRefresher>,
    queue: Arc<RefreshQueue>,
}

impl SmartCollectionWriter {
    /// The writer over `refresher`, queuing on `queue`.
    #[must_use]
    pub fn new(refresher: Arc<CollectionRefresher>, queue: Arc<RefreshQueue>) -> Self {
        Self { refresher, queue }
    }
}

#[async_trait]
impl CollectionWriter for SmartCollectionWriter {
    fn enqueue_refresh(
        &self,
        collection: SmartCollectionDto,
        operation: RefreshOperation,
    ) -> Result<(), ServiceError> {
        self.queue.enqueue(RefreshQueueItem::new(
            SmartListDto::Collection(collection),
            operation,
            RefreshTriggerType::Manual,
        ));
        Ok(())
    }

    async fn delete(&self, collection: &mut SmartCollectionDto) -> Result<(), ServiceError> {
        self.refresher.delete(collection).await
    }

    async fn remove_smart_suffix(
        &self,
        collection: &SmartCollectionDto,
    ) -> Result<(), ServiceError> {
        self.refresher.remove_smart_suffix(collection).await
    }
}

#[cfg(test)]
pub(crate) mod tests;
