// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `AutoRefreshService`: the refreshes no one asked for. Library and
//! user-data changes queue the lists they may affect, batched for three
//! seconds; every quarter hour the lists whose schedules are due are queued
//! and the visibility schedules enable and disable lists.
//!
//! Ferrofin's library reports its changes in debounced batches of ids
//! (`ITEMS_CHANGED`) where Jellyfin raises `ItemAdded`/`ItemRemoved`/
//! `ItemUpdated` per item; each id here is handled as its own event was.
//! User-data saves come through a [`UserDataSaveListener`], which carries
//! no data: the saved row is read back.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Local, TimeZone, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::UserDataSaveReason;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{UserDataManager, UserDataSaveListener};
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::smart_lists::SmartListCatalog;
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;
use uuid::Uuid;

use super::super::EXTENSION_ID;
use super::super::collections::CollectionRefresher;
use super::super::model::{
    AutoRefreshMode, ExpressionSet, RefreshTriggerType, Schedule, ScheduleAction, ScheduleTrigger,
    SmartCollectionDto, SmartListDto, SmartPlaylistDto,
};
use super::super::playlists::{PlaylistRefresher, has_rule_pinned_to_any_user, normalize_user_id};
use super::super::prefilters::is_parent_aware_favorite_expression;
use super::super::service::RefreshOperation;
use super::super::store::SmartListStore;
use super::queue::{RefreshQueue, RefreshQueueItem};
use super::schedule::{ScheduleError, is_any_due, is_schedule_due, next_quarter_hour};

/// `MAX_USERDATA_CACHE_SIZE`.
const MAX_USER_DATA_CACHE_SIZE: usize = 1000;

/// `ParentFavoriteRoute`: the media-type key of the lists whose rules read
/// an ancestor's favorite flag.
const PARENT_FAVORITE_ROUTE: &str = "@ParentFavorite";

/// `_batchDelay`.
const BATCH_DELAY: chrono::TimeDelta = chrono::TimeDelta::seconds(3);

/// `MediaTypes.Unknown`.
const UNKNOWN_MEDIA_TYPE: &str = "Unknown";

/// `LibraryChangeType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryChangeType {
    /// An item was added.
    Added,
    /// An item was removed.
    Removed,
    /// An item's metadata or a user's data of it changed.
    Updated,
}

/// `UserDataState`: what of a user's data of an item can change a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserDataState {
    /// `Played`.
    pub played: bool,
    /// `PlayCount`.
    pub play_count: i32,
    /// `IsFavorite`.
    pub is_favorite: bool,
    /// `LastPlayedDate`.
    pub last_played_date: Option<DateTime<Utc>>,
    /// `LastUpdated`, the eviction order.
    pub last_updated: DateTime<Utc>,
}

impl UserDataState {
    /// Whether `self` differs from `previous` in what a list reads
    /// (`LastUpdated` aside).
    fn differs_from(&self, previous: &Self) -> bool {
        self.played != previous.played
            || self.play_count != previous.play_count
            || self.is_favorite != previous.is_favorite
            || self.last_played_date != previous.last_played_date
    }
}

/// `FavoriteMayHaveChanged`: exact against a previous state; a first-seen
/// event counts when its save carries favorite changes or the item is now a
/// favorite.
#[must_use]
pub fn favorite_may_have_changed(
    current: &UserDataState,
    previous: Option<&UserDataState>,
    reason: UserDataSaveReason,
) -> bool {
    match previous {
        Some(previous) => current.is_favorite != previous.is_favorite,
        None => {
            matches!(
                reason,
                UserDataSaveReason::UpdateUserRating | UserDataSaveReason::UpdateUserData
            ) || current.is_favorite
        }
    }
}

/// `IsRelevantFirstUserDataEvent`: an explicit user edit always counts;
/// playback and import saves only with a meaningful state.
#[must_use]
pub fn is_relevant_first_user_data_event(
    state: &UserDataState,
    reason: UserDataSaveReason,
) -> bool {
    matches!(
        reason,
        UserDataSaveReason::UpdateUserRating
            | UserDataSaveReason::TogglePlayed
            | UserDataSaveReason::UpdateUserData
    ) || state.played
        || state.play_count > 0
        || state.is_favorite
        || state.last_played_date.is_some()
}

/// `IsParentFavoriteTrigger`: (un)favoriting a folder can flip the
/// parent-favorite state of everything below it.
#[must_use]
pub fn is_parent_favorite_trigger(is_folder: bool, favorite_may_have_changed: bool) -> bool {
    favorite_may_have_changed && is_folder
}

/// `UsesParentFavorite(expressionSets)`.
#[must_use]
pub fn uses_parent_favorite(sets: Option<&[ExpressionSet]>) -> bool {
    sets.is_some_and(|sets| {
        sets.iter().any(|set| {
            set.expressions
                .iter()
                .flatten()
                .any(is_parent_aware_favorite_expression)
        })
    })
}

/// `UsesParentFavorite(playlist)`: its rules or its bumper rules.
fn playlist_uses_parent_favorite(playlist: &SmartPlaylistDto) -> bool {
    uses_parent_favorite(playlist.common.expression_sets.as_deref())
        || uses_parent_favorite(
            playlist
                .bumpers
                .as_ref()
                .and_then(|b| b.expression_sets.as_deref()),
        )
}

/// `GetMediaTypeForItem`: the C# class first (so an audiobook is `Audio`
/// and a trailer `Video`), then `BaseItemKindToMediaType`.
#[must_use]
pub fn media_type_for_kind(kind: Option<BaseItemKind>) -> &'static str {
    match kind {
        Some(BaseItemKind::Movie) => "Movie",
        Some(BaseItemKind::Series) => "Series",
        Some(BaseItemKind::Episode) => "Episode",
        Some(BaseItemKind::Audio | BaseItemKind::AudioBook) => "Audio",
        Some(BaseItemKind::MusicVideo) => "MusicVideo",
        Some(BaseItemKind::Video | BaseItemKind::Trailer) => "Video",
        Some(BaseItemKind::Photo) => "Photo",
        Some(BaseItemKind::Book) => "Book",
        Some(BaseItemKind::LiveTvChannel) => "LiveTvChannel",
        Some(BaseItemKind::Season) => "Season",
        Some(BaseItemKind::MusicAlbum) => "MusicAlbum",
        Some(BaseItemKind::BoxSet) => "Collection",
        Some(BaseItemKind::Playlist) => "Playlist",
        _ => UNKNOWN_MEDIA_TYPE,
    }
}

/// What auto-refresh knows of a changed item (upstream's `BaseItem`).
#[derive(Debug, Clone)]
pub struct ChangedItem {
    /// Its id.
    pub id: Uuid,
    /// Its name, for the logs.
    pub name: String,
    /// Its kind.
    pub kind: Option<BaseItemKind>,
    /// `IsFolder`.
    pub is_folder: bool,
    /// An episode's series.
    pub series_id: Option<Uuid>,
}

impl ChangedItem {
    /// The item of a `BaseItems` row.
    #[must_use]
    pub fn from_row(row: &BaseItemEntity) -> Option<Self> {
        Some(Self {
            id: Uuid::try_parse(&row.id).ok()?,
            name: row.name.clone().unwrap_or_default(),
            kind: BaseItemKind::from_stored_type_name(&row.type_),
            is_folder: row.is_folder,
            series_id: row
                .series_id
                .as_deref()
                .and_then(parse_dotnet_guid)
                .filter(|id| !id.is_nil()),
        })
    }

    fn media_type(&self) -> &'static str {
        media_type_for_kind(self.kind)
    }
}

/// `ShouldPlaylistRefreshForChangeType` / `ShouldCollectionRefreshForChangeType`.
#[must_use]
pub fn should_refresh_for_change_type(mode: AutoRefreshMode, change: LibraryChangeType) -> bool {
    match change {
        LibraryChangeType::Added => mode.value() >= AutoRefreshMode::OnLibraryChanges.value(),
        // Jellyfin drops a removed item from its playlists and collections itself.
        LibraryChangeType::Removed => false,
        LibraryChangeType::Updated => mode.value() >= AutoRefreshMode::OnAllChanges.value(),
    }
}

/// `IsUserRelevantToPlaylist`: an all-users playlist, one of its users, its
/// legacy user, or a rule pinned to the user.
#[must_use]
pub fn is_user_relevant_to_playlist(user_id: Uuid, playlist: &SmartPlaylistDto) -> bool {
    if playlist.all_users {
        return true;
    }
    let normalized = user_id.simple().to_string();
    if playlist
        .user_playlists
        .iter()
        .flatten()
        .filter(|m| !m.user_id.is_empty())
        .any(|m| equals_ordinal_ignore_case(&normalize_user_id(&m.user_id), &normalized))
    {
        return true;
    }
    // The legacy single user.
    if playlist
        .common
        .user_id
        .as_deref()
        .filter(|u| !u.is_empty())
        .and_then(parse_dotnet_guid)
        == Some(user_id)
    {
        return true;
    }
    has_rule_pinned_to_any_user(playlist, &[normalized])
}

/// `IsItemRelevantToPlaylist`: no media types match everything; else the
/// list's or its bumper pool's.
fn is_item_relevant_to_playlist(item: &ChangedItem, playlist: &SmartPlaylistDto) -> bool {
    if playlist.common.media_types.is_empty() {
        return true;
    }
    let media_type = item.media_type();
    playlist.common.media_types.iter().any(|m| m == media_type)
        || playlist
            .bumpers
            .as_ref()
            .and_then(|b| b.media_types.as_ref())
            .is_some_and(|m| m.iter().any(|m| m == media_type))
}

/// `IsItemRelevantToCollection`.
fn is_item_relevant_to_collection(item: &ChangedItem, collection: &SmartCollectionDto) -> bool {
    collection.common.media_types.is_empty()
        || collection
            .common
            .media_types
            .iter()
            .any(|m| m == item.media_type())
}

/// The media types a playlist is filed under (`AddPlaylistToRuleCache`):
/// its own (none filed when it has none), its bumper pool's, and the
/// parent-favorite route.
fn playlist_route_keys(playlist: &SmartPlaylistDto) -> Vec<String> {
    // Upstream's `?? MediaTypes.All` arm is unreachable: `MediaTypes` is never null.
    let mut keys: Vec<String> = playlist.common.media_types.clone();
    if let Some(bumper_types) = playlist
        .bumpers
        .as_ref()
        .and_then(|b| b.media_types.as_ref())
        .filter(|m| !m.is_empty())
    {
        for media_type in bumper_types {
            if !keys.contains(media_type) {
                keys.push(media_type.clone());
            }
        }
    }
    if playlist_uses_parent_favorite(playlist) {
        keys.push(PARENT_FAVORITE_ROUTE.to_owned());
    }
    keys
}

/// The media types a collection is filed under (`AddCollectionToRuleCache`).
fn collection_route_keys(collection: &SmartCollectionDto) -> Vec<String> {
    let mut keys = collection.common.media_types.clone();
    if uses_parent_favorite(collection.common.expression_sets.as_deref()) {
        keys.push(PARENT_FAVORITE_ROUTE.to_owned());
    }
    keys
}

/// The rule cache: media type → list ids. Upstream also keeps a
/// field-based cache it never reads; it is not kept here.
#[derive(Debug, Default)]
struct RuleCache {
    playlists: HashMap<String, HashSet<String>>,
    collections: HashMap<String, HashSet<String>>,
    initialized: bool,
}

fn add_to(map: &mut HashMap<String, HashSet<String>>, keys: Vec<String>, id: &str) {
    for key in keys {
        map.entry(key).or_default().insert(id.to_owned());
    }
}

fn remove_from(map: &mut HashMap<String, HashSet<String>>, id: &str) {
    map.retain(|_, ids| {
        ids.remove(id);
        !ids.is_empty()
    });
}

impl RuleCache {
    fn add_playlist(&mut self, playlist: &SmartPlaylistDto) {
        if let Some(id) = playlist.common.id.as_deref().filter(|i| !i.is_empty()) {
            add_to(&mut self.playlists, playlist_route_keys(playlist), id);
        }
    }

    fn add_collection(&mut self, collection: &SmartCollectionDto) {
        if let Some(id) = collection.common.id.as_deref().filter(|i| !i.is_empty()) {
            add_to(&mut self.collections, collection_route_keys(collection), id);
        }
    }

    fn lookup(map: &HashMap<String, HashSet<String>>, keys: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for key in keys {
            for id in map.get(*key).into_iter().flatten() {
                if !out.contains(id) {
                    out.push(id.clone());
                }
            }
        }
        out
    }
}

fn auto_refreshes(common: &super::super::model::SmartListCommon) -> bool {
    common.enabled && common.auto_refresh != AutoRefreshMode::Never
}

/// The batching state (`_pendingLibraryRefreshes`, `_pendingFullAutoRefreshes`,
/// `_pendingUserDataRefreshUsers`).
#[derive(Debug, Default)]
struct Pending {
    due: HashMap<String, DateTime<Utc>>,
    full: HashSet<String>,
    users: HashMap<String, Vec<String>>,
}

impl Pending {
    /// Files `list_id` to run after the batch delay; a user-data change
    /// narrows it to its users unless a full refresh is already waiting.
    fn schedule(&mut self, list_id: &str, now: DateTime<Utc>, triggering_user: Option<Uuid>) {
        self.due.insert(list_id.to_owned(), now + BATCH_DELAY);
        if let Some(user) = triggering_user {
            if !self.full.contains(list_id) {
                let users = self.users.entry(list_id.to_owned()).or_default();
                let user = user.simple().to_string();
                if !users.iter().any(|u| equals_ordinal_ignore_case(u, &user)) {
                    users.push(user);
                }
            }
        } else {
            self.full.insert(list_id.to_owned());
            self.users.remove(list_id);
        }
    }

    /// `ProcessPendingBatchRefreshes`' scan: the lists whose delay has
    /// passed, with the users a user-data-only refresh is narrowed to.
    fn take_ready(&mut self, now: DateTime<Utc>) -> (Vec<String>, HashMap<String, Vec<String>>) {
        let ready: Vec<String> = self
            .due
            .iter()
            .filter(|(_, due)| now >= **due)
            .map(|(id, _)| id.clone())
            .collect();
        let mut users_by_list = HashMap::new();
        for id in &ready {
            self.due.remove(id);
            let full = self.full.remove(id);
            let users = self.users.remove(id);
            if !full && let Some(users) = users {
                users_by_list.insert(id.clone(), users);
            }
        }
        (ready, users_by_list)
    }
}

/// The list services' part of a visibility schedule
/// (`PlaylistService.DeleteAllJellyfinPlaylistsForUsersAsync`,
/// `CollectionService.DeleteAsync`).
#[async_trait]
pub trait ListRemover: Send + Sync {
    /// Deletes every user's Jellyfin playlist of `playlist`, clearing the
    /// id of each one deleted.
    async fn delete_all_for_users(&self, playlist: &mut SmartPlaylistDto);

    /// Deletes the Jellyfin collection of `collection`, clearing its id when
    /// it is deleted or already gone.
    ///
    /// # Errors
    /// The collection could not be read or deleted; its id stays.
    async fn delete_collection(
        &self,
        collection: &mut SmartCollectionDto,
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe(_: &dyn ListRemover) {}

/// [`ListRemover`] over the two refreshers.
pub struct ListRemovers {
    /// The playlists'.
    pub playlists: Arc<PlaylistRefresher>,
    /// The collections'.
    pub collections: Arc<CollectionRefresher>,
}

#[async_trait]
impl ListRemover for ListRemovers {
    async fn delete_all_for_users(&self, playlist: &mut SmartPlaylistDto) {
        self.playlists.delete_all_for_users(playlist).await;
    }

    async fn delete_collection(
        &self,
        collection: &mut SmartCollectionDto,
    ) -> Result<(), ServiceError> {
        self.collections.delete(collection).await
    }
}

/// `AutoRefreshService`.
pub struct AutoRefreshService {
    store: Arc<SmartListStore>,
    queue: Arc<RefreshQueue>,
    catalog: Arc<dyn SmartListCatalog>,
    user_data: Arc<dyn UserDataManager>,
    plugins: Arc<dyn PluginManager>,
    remover: Arc<dyn ListRemover>,
    rules: Mutex<RuleCache>,
    pending: Mutex<Pending>,
    user_data_states: Mutex<HashMap<(Uuid, Uuid), UserDataState>>,
    schedule_timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    batch_timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl AutoRefreshService {
    /// The service over these seams. Nothing runs until [`Self::start`].
    #[must_use]
    pub fn new(
        store: Arc<SmartListStore>,
        queue: Arc<RefreshQueue>,
        catalog: Arc<dyn SmartListCatalog>,
        user_data: Arc<dyn UserDataManager>,
        plugins: Arc<dyn PluginManager>,
        remover: Arc<dyn ListRemover>,
    ) -> Self {
        Self {
            store,
            queue,
            catalog,
            user_data,
            plugins,
            remover,
            rules: Mutex::default(),
            pending: Mutex::default(),
            user_data_states: Mutex::default(),
            schedule_timer: Mutex::new(None),
            batch_timer: Mutex::new(None),
        }
    }

    /// The constructor's work: the batch timer (every second), the schedule
    /// timer (every quarter hour) and the rule cache.
    ///
    /// # Errors
    /// There is no runtime to run the timers on.
    pub fn start(self: &Arc<Self>) -> Result<(), ServiceError> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|e| {
            ServiceError::backend(format!("no runtime for SmartLists auto-refresh: {e}"))
        })?;
        let this = Arc::clone(self);
        let batch = runtime.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tick.tick().await;
                this.process_pending_batch_refreshes(Utc::now());
            }
        });
        if let Some(old) = lock(&self.batch_timer).replace(batch) {
            old.abort();
        }
        self.initialize_schedule_timer(&runtime);
        self.initialize_rule_cache();
        tracing::debug!("SmartLists: auto-refresh initialized (batch delay: 3s for all changes)");
        Ok(())
    }

    /// Whether the SmartLists plugin is enabled. A disabled plugin is not
    /// loaded upstream, so nothing of this service runs then.
    async fn plugin_enabled(&self) -> bool {
        self.plugins
            .get_plugin(EXTENSION_ID)
            .await
            .ok()
            .flatten()
            .is_some_and(|p| p.enabled)
    }

    // ---- The rule cache ----

    /// `InitializeRuleCache`.
    pub fn initialize_rule_cache(&self) {
        let read = self.store.read_all();
        let mut rules = lock(&self.rules);
        let mut playlists = 0;
        let mut collections = 0;
        for playlist in read.playlists.iter().filter(|p| auto_refreshes(&p.common)) {
            rules.add_playlist(playlist);
            playlists += 1;
        }
        for collection in read
            .collections
            .iter()
            .filter(|c| auto_refreshes(&c.common))
        {
            rules.add_collection(collection);
            collections += 1;
        }
        rules.initialized = true;
        tracing::info!(
            playlists,
            collections,
            media_types = rules.playlists.len() + rules.collections.len(),
            "SmartLists: auto-refresh cache initialized"
        );
    }

    /// `UpdatePlaylistInCache`: re-files `playlist` (an enabled
    /// auto-refreshing one only).
    pub fn update_playlist_in_cache(&self, playlist: &SmartPlaylistDto) {
        let mut rules = lock(&self.rules);
        if !rules.initialized {
            return;
        }
        if let Some(id) = playlist.common.id.as_deref().filter(|i| !i.is_empty()) {
            remove_from(&mut rules.playlists, id);
        }
        if auto_refreshes(&playlist.common) {
            rules.add_playlist(playlist);
            tracing::debug!(playlist = %playlist.common.name, "SmartLists: updated cache for playlist");
        }
    }

    /// `RemovePlaylistFromCache`.
    pub fn remove_playlist_from_cache(&self, playlist_id: &str) {
        let mut rules = lock(&self.rules);
        if rules.initialized {
            remove_from(&mut rules.playlists, playlist_id);
            tracing::debug!(playlist_id, "SmartLists: removed playlist from cache");
        }
    }

    /// `UpdateCollectionInCache`.
    pub fn update_collection_in_cache(&self, collection: &SmartCollectionDto) {
        let mut rules = lock(&self.rules);
        if !rules.initialized {
            return;
        }
        if let Some(id) = collection.common.id.as_deref().filter(|i| !i.is_empty()) {
            remove_from(&mut rules.collections, id);
        }
        if auto_refreshes(&collection.common) {
            rules.add_collection(collection);
            tracing::debug!(collection = %collection.common.name, "SmartLists: updated cache for collection");
        }
    }

    /// `RemoveCollectionFromCache`.
    pub fn remove_collection_from_cache(&self, collection_id: &str) {
        let mut rules = lock(&self.rules);
        if rules.initialized {
            remove_from(&mut rules.collections, collection_id);
            tracing::debug!(collection_id, "SmartLists: removed collection from cache");
        }
    }

    // ---- Library changes ----

    /// `OnItemAdded`, `OnItemRemoved` and `OnItemUpdated` for one batch of
    /// the library's changes. The container child lists of what was added
    /// or removed, and of the folders that gained or lost children, are
    /// dropped from the queue's caches before anything is queued.
    pub async fn items_changed(
        &self,
        added: &[Uuid],
        updated: &[Uuid],
        removed: &[Uuid],
        folders: &[Uuid],
    ) {
        let ids: Vec<Uuid> = added
            .iter()
            .chain(updated)
            .chain(removed)
            .copied()
            .collect();
        if ids.is_empty() && folders.is_empty() {
            return;
        }
        let rows: HashMap<Uuid, BaseItemEntity> = match self.catalog.items(&ids).await {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|row| Uuid::try_parse(&row.id).ok().map(|id| (id, row)))
                .collect(),
            Err(error) => {
                tracing::error!(%error, "SmartLists: could not read the changed items");
                HashMap::new()
            }
        };
        // A removed item's row is gone: the queue's cached copy names its parents.
        for id in added.iter().chain(removed) {
            self.queue
                .invalidate_container_children(*id, rows.get(id).cloned());
        }
        for folder in folders {
            self.queue.invalidate_container(*folder);
        }
        if !self.plugin_enabled().await {
            return;
        }
        let changes = [
            (added, LibraryChangeType::Added),
            (removed, LibraryChangeType::Removed),
            (updated, LibraryChangeType::Updated),
        ];
        for (ids, change) in changes {
            for id in ids {
                // A removed item is gone; its event changes no list (`Removed` never refreshes).
                let Some(item) = rows.get(id).and_then(ChangedItem::from_row) else {
                    continue;
                };
                self.handle_library_change(&item, change, None, false);
            }
        }
    }

    /// `OnUserDataSaved`.
    async fn user_data_saved(&self, user_id: Uuid, item_id: Uuid, reason: UserDataSaveReason) {
        if !self.plugin_enabled().await {
            return;
        }
        let saved = self
            .user_data
            .get_user_data_batch(&[item_id], user_id)
            .await
            .map(|mut found| found.remove(&item_id));
        let (relevant, favorite_may_have_changed) = match saved {
            Ok(Some(data)) => self.is_relevant_user_data_change(
                item_id,
                user_id,
                UserDataState {
                    played: data.played,
                    play_count: data.play_count,
                    is_favorite: data.is_favorite,
                    last_played_date: data.last_played_date,
                    last_updated: Utc::now(),
                },
                reason,
            ),
            // Upstream's `e.UserData == null`.
            Ok(None) => (false, false),
            Err(error) => {
                tracing::error!(%error, "SmartLists: error checking user data relevance, assuming relevant");
                (true, true)
            }
        };
        if !relevant {
            tracing::debug!(%item_id, "SmartLists: ignoring non-relevant user data change (progress update, etc.)");
            return;
        }
        let row = match self.catalog.items(&[item_id]).await {
            Ok(rows) => rows.into_iter().next(),
            Err(error) => {
                tracing::error!(%item_id, %error, "SmartLists: error handling a user data save");
                return;
            }
        };
        let Some(item) = row.as_ref().and_then(ChangedItem::from_row) else {
            tracing::debug!(%item_id, "SmartLists: item not found when processing user data change, it may have been deleted");
            return;
        };
        let parent_favorite = is_parent_favorite_trigger(item.is_folder, favorite_may_have_changed);
        tracing::debug!(item = %item.name, %user_id, "SmartLists: relevant user data change, queuing for batched refresh");
        self.handle_library_change(
            &item,
            LibraryChangeType::Updated,
            Some(user_id),
            parent_favorite,
        );
    }

    /// `IsRelevantUserDataChange`: whether the save changed what a list
    /// reads, and whether the favorite flag may have changed.
    fn is_relevant_user_data_change(
        &self,
        item: Uuid,
        user: Uuid,
        current: UserDataState,
        reason: UserDataSaveReason,
    ) -> (bool, bool) {
        let mut states = lock(&self.user_data_states);
        if let Some(previous) = states.get(&(item, user)) {
            if !current.differs_from(previous) {
                // Likely a progress update.
                return (false, false);
            }
            let favorite = favorite_may_have_changed(&current, Some(previous), reason);
            states.insert((item, user), current);
            evict_oldest_quarter(&mut states);
            return (true, favorite);
        }
        let meaningful = is_relevant_first_user_data_event(&current, reason);
        let favorite = meaningful && favorite_may_have_changed(&current, None, reason);
        states.insert((item, user), current);
        (meaningful, favorite)
    }

    /// `HandleLibraryChangeAsync`: files the lists `item`'s change may
    /// affect for the next batch.
    fn handle_library_change(
        &self,
        item: &ChangedItem,
        change: LibraryChangeType,
        triggering_user: Option<Uuid>,
        parent_favorite: bool,
    ) {
        match item.kind {
            Some(BaseItemKind::Playlist) => {
                tracing::debug!(item = %item.name, "SmartLists: skipping auto-refresh for a playlist item");
                return;
            }
            Some(BaseItemKind::BoxSet) => {
                tracing::debug!(item = %item.name, "SmartLists: skipping auto-refresh for a collection item");
                return;
            }
            _ => {}
        }
        let playlists = self.affected_playlists(item, change, triggering_user, parent_favorite);
        let collections = self.affected_collections(item, change, parent_favorite);
        if playlists.is_empty() && collections.is_empty() {
            return;
        }
        tracing::debug!(
            playlists = playlists.len(),
            collections = collections.len(),
            change = ?change,
            item = %item.name,
            "SmartLists: queued lists for batched refresh"
        );
        let now = Utc::now();
        let mut pending = lock(&self.pending);
        for id in &playlists {
            pending.schedule(id, now, triggering_user);
        }
        for id in &collections {
            pending.due.insert(id.clone(), now + BATCH_DELAY);
        }
    }

    /// `GetAffectedPlaylistsAsync`: from the cache once it is built, else
    /// from every list.
    fn affected_playlists(
        &self,
        item: &ChangedItem,
        change: LibraryChangeType,
        triggering_user: Option<Uuid>,
        parent_favorite: bool,
    ) -> Vec<String> {
        let candidates = {
            let rules = lock(&self.rules);
            if rules.initialized {
                if change == LibraryChangeType::Removed {
                    return Vec::new();
                }
                let mut keys = vec![item.media_type()];
                if parent_favorite {
                    keys.push(PARENT_FAVORITE_ROUTE);
                }
                Some(RuleCache::lookup(&rules.playlists, &keys))
            } else {
                None
            }
        };
        let Some(candidates) = candidates else {
            return self.affected_playlists_fallback(
                item,
                change,
                triggering_user,
                parent_favorite,
            );
        };
        // `FilterPlaylistsByChangeTypeAsync`.
        candidates
            .into_iter()
            .filter(|id| {
                let Some(guid) = parse_dotnet_guid(id) else {
                    tracing::warn!(playlist_id = %id, "SmartLists: invalid playlist ID format, skipping");
                    return false;
                };
                let Some(playlist) = self.store.get_playlist(guid) else {
                    return false;
                };
                playlist.common.enabled
                    && should_refresh_for_change_type(playlist.common.auto_refresh, change)
                    && triggering_user.is_none_or(|u| is_user_relevant_to_playlist(u, &playlist))
            })
            .collect()
    }

    /// `GetAffectedPlaylistsFallbackAsync`.
    fn affected_playlists_fallback(
        &self,
        item: &ChangedItem,
        change: LibraryChangeType,
        triggering_user: Option<Uuid>,
        parent_favorite: bool,
    ) -> Vec<String> {
        self.store
            .read_all()
            .playlists
            .into_iter()
            .filter(|p| auto_refreshes(&p.common))
            .filter(|p| should_refresh_for_change_type(p.common.auto_refresh, change))
            .filter(|p| {
                is_item_relevant_to_playlist(item, p)
                    || (parent_favorite && playlist_uses_parent_favorite(p))
            })
            .filter(|p| triggering_user.is_none_or(|u| is_user_relevant_to_playlist(u, p)))
            .filter_map(|p| p.common.id.filter(|i| !i.is_empty()))
            .collect()
    }

    /// `GetAffectedCollectionsAsync`. An episode's change also reaches the
    /// series collections: marking a series watched saves only its episodes.
    fn affected_collections(
        &self,
        item: &ChangedItem,
        change: LibraryChangeType,
        parent_favorite: bool,
    ) -> Vec<String> {
        let is_episode_of_series =
            item.kind == Some(BaseItemKind::Episode) && item.series_id.is_some();
        let candidates = {
            let rules = lock(&self.rules);
            if rules.initialized {
                if change == LibraryChangeType::Removed {
                    return Vec::new();
                }
                let mut keys = vec![item.media_type()];
                if is_episode_of_series {
                    keys.push("Series");
                }
                if parent_favorite {
                    keys.push(PARENT_FAVORITE_ROUTE);
                }
                Some(RuleCache::lookup(&rules.collections, &keys))
            } else {
                None
            }
        };
        let Some(candidates) = candidates else {
            return self
                .store
                .read_all()
                .collections
                .into_iter()
                .filter(|c| auto_refreshes(&c.common))
                .filter(|c| should_refresh_for_change_type(c.common.auto_refresh, change))
                .filter(|c| {
                    is_item_relevant_to_collection(item, c)
                        || (parent_favorite
                            && uses_parent_favorite(c.common.expression_sets.as_deref()))
                        || (is_episode_of_series
                            && c.common.media_types.iter().any(|m| m == "Series"))
                })
                .filter_map(|c| c.common.id.filter(|i| !i.is_empty()))
                .collect();
        };
        candidates
            .into_iter()
            .filter(|id| {
                parse_dotnet_guid(id)
                    .and_then(|guid| self.store.get_collection(guid))
                    .is_some_and(|c| {
                        c.common.enabled
                            && should_refresh_for_change_type(c.common.auto_refresh, change)
                    })
            })
            .collect()
    }

    /// `ProcessPendingBatchRefreshes` and `ProcessListRefreshes`: queues the
    /// lists whose batch delay has passed.
    pub fn process_pending_batch_refreshes(&self, now: DateTime<Utc>) {
        let (ready, users_by_list) = lock(&self.pending).take_ready(now);
        if ready.is_empty() {
            return;
        }
        tracing::info!(
            lists = ready.len(),
            "SmartLists: auto-refreshing smart lists after library changes"
        );
        let mut playlists = 0;
        let mut collections = 0;
        for id in ready {
            let Some(guid) = parse_dotnet_guid(&id) else {
                continue;
            };
            if let Some(playlist) = self.store.get_playlist(guid) {
                let mut item = RefreshQueueItem::new(
                    SmartListDto::Playlist(playlist),
                    RefreshOperation::Refresh,
                    RefreshTriggerType::Auto,
                );
                item.triggering_user_ids = users_by_list.get(&id).cloned();
                self.queue.enqueue(item);
                playlists += 1;
            } else if let Some(collection) = self.store.get_collection(guid)
                && collection.common.enabled
            {
                self.queue.enqueue(RefreshQueueItem::new(
                    SmartListDto::Collection(collection),
                    RefreshOperation::Refresh,
                    RefreshTriggerType::Auto,
                ));
                collections += 1;
            }
        }
        if playlists > 0 {
            tracing::info!(playlists, "SmartLists: enqueued playlists for auto-refresh");
        }
        if collections > 0 {
            tracing::info!(
                collections,
                "SmartLists: enqueued collections for auto-refresh"
            );
        }
    }

    // ---- Schedules ----

    /// `InitializeScheduleTimer`: a one-shot timer at the next quarter
    /// hour, re-armed after each check.
    fn initialize_schedule_timer(self: &Arc<Self>, runtime: &tokio::runtime::Handle) {
        let this = Arc::clone(self);
        let next = next_quarter_hour(Utc::now());
        let timer = runtime.spawn(async move {
            loop {
                let now = Utc::now();
                let next = next_quarter_hour(now);
                let delay = (next - now).to_std().unwrap_or_default();
                tokio::time::sleep(delay).await;
                this.check_scheduled_refreshes(Utc::now(), &Local).await;
            }
        });
        if let Some(old) = lock(&self.schedule_timer).replace(timer) {
            old.abort();
        }
        tracing::info!(next_check = %next, "SmartLists: schedule timer initialized, checking every 15 minutes");
    }

    /// `RestartScheduleTimer`.
    ///
    /// # Errors
    /// There is no runtime to run the timer on.
    pub fn restart_schedule_timer(self: &Arc<Self>) -> Result<(), ServiceError> {
        tracing::info!("SmartLists: restarting schedule timer");
        let runtime = tokio::runtime::Handle::try_current().map_err(|e| {
            ServiceError::backend(format!("no runtime for the SmartLists schedule timer: {e}"))
        })?;
        self.initialize_schedule_timer(&runtime);
        Ok(())
    }

    /// `IsScheduleTimerRunning`.
    #[must_use]
    pub fn is_schedule_timer_running(&self) -> bool {
        lock(&self.schedule_timer)
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    /// `GetNextScheduledCheckTime`.
    #[must_use]
    pub fn next_scheduled_check_time(&self) -> Option<DateTime<Utc>> {
        self.is_schedule_timer_running()
            .then(|| next_quarter_hour(Utc::now()))
    }

    /// `CheckScheduledRefreshes` at `now`, the calendar schedules read in
    /// `local`. A schedule that throws upstream ends the check.
    pub async fn check_scheduled_refreshes<Tz>(self: &Arc<Self>, now: DateTime<Utc>, local: &Tz)
    where
        Tz: TimeZone + Send + Sync + 'static,
        Tz::Offset: Send + Sync,
    {
        if !self.plugin_enabled().await {
            return;
        }
        tracing::debug!(%now, "SmartLists: checking for scheduled list refreshes");
        // Not awaited: it waits for the queue's processing lock, and waiting
        // out a long refresh would push this check past the next boundary.
        let this = Arc::clone(self);
        let visibility_zone = local.clone();
        tokio::spawn(async move { this.apply_visibility_schedules(now, &visibility_zone).await });
        if let Err(error) = self.enqueue_due_lists(now, local) {
            tracing::error!(%error, "SmartLists: error checking scheduled refreshes");
        }
    }

    /// The due part of `CheckScheduledRefreshes`.
    fn enqueue_due_lists<Tz: TimeZone>(
        &self,
        now: DateTime<Utc>,
        local: &Tz,
    ) -> Result<(), ScheduleError> {
        let read = self.store.read_all();
        let has_schedules = |schedules: Option<&Vec<Schedule>>| {
            schedules.is_some_and(|s| s.iter().any(|s| s.trigger != ScheduleTrigger::None))
        };
        let scheduled_playlists: Vec<SmartPlaylistDto> = read
            .playlists
            .into_iter()
            .filter(|p| p.common.enabled && has_schedules(p.common.schedules.as_ref()))
            .collect();
        let scheduled_collections: Vec<SmartCollectionDto> = read
            .collections
            .into_iter()
            .filter(|c| c.common.enabled && has_schedules(c.common.schedules.as_ref()))
            .collect();
        if scheduled_playlists.is_empty() && scheduled_collections.is_empty() {
            tracing::debug!("SmartLists: no lists with custom schedules found");
            return Ok(());
        }
        // Every list is checked before any is queued, as upstream's `ToList()` does.
        let mut due: Vec<SmartListDto> = Vec::new();
        for playlist in scheduled_playlists {
            if is_due(&playlist.common, now, local)? {
                due.push(SmartListDto::Playlist(playlist));
            }
        }
        for collection in scheduled_collections {
            if is_due(&collection.common, now, local)? {
                due.push(SmartListDto::Collection(collection));
            }
        }
        if due.is_empty() {
            tracing::debug!(%now, "SmartLists: no lists are due for scheduled refresh");
        }
        for list in due {
            tracing::info!(list = %list.common().name, "SmartLists: list due for scheduled refresh");
            self.queue.enqueue(RefreshQueueItem::new(
                list,
                RefreshOperation::Refresh,
                RefreshTriggerType::Scheduled,
            ));
        }
        Ok(())
    }

    /// `ApplyVisibilitySchedulesAsync`: under the queue's processing lock,
    /// as disabling deletes what a refresh may be writing.
    pub async fn apply_visibility_schedules<Tz: TimeZone + Sync>(
        &self,
        now: DateTime<Utc>,
        local: &Tz,
    ) where
        Tz::Offset: Send + Sync,
    {
        let _lock = self.queue.acquire_processing_lock().await;
        let read = self.store.read_all();
        let has_visibility = |schedules: Option<&Vec<Schedule>>| {
            schedules.is_some_and(|s| s.iter().any(is_visibility_schedule))
        };
        for playlist in read
            .playlists
            .into_iter()
            .filter(|p| has_visibility(p.common.visibility_schedules.as_ref()))
        {
            self.process_playlist_visibility(playlist, now, local).await;
        }
        for collection in read
            .collections
            .into_iter()
            .filter(|c| has_visibility(c.common.visibility_schedules.as_ref()))
        {
            self.process_collection_visibility(collection, now, local)
                .await;
        }
    }

    /// `ProcessPlaylistVisibilitySchedule`: Enable wins over Disable.
    async fn process_playlist_visibility<Tz: TimeZone + Sync>(
        &self,
        mut playlist: SmartPlaylistDto,
        now: DateTime<Utc>,
        local: &Tz,
    ) where
        Tz::Offset: Send + Sync,
    {
        let (enable, disable) = match due_actions(&playlist.common, now, local) {
            Ok(actions) => actions,
            Err(error) => {
                tracing::error!(playlist = %playlist.common.name, %error, "SmartLists: error processing visibility schedule for playlist");
                return;
            }
        };
        if enable && !playlist.common.enabled {
            tracing::info!(playlist = %playlist.common.name, "SmartLists: visibility schedule enabling playlist");
            playlist.common.enabled = true;
            match self.store.save_playlist(playlist) {
                Ok(saved) => self.queue.enqueue(RefreshQueueItem::new(
                    SmartListDto::Playlist(saved),
                    RefreshOperation::Refresh,
                    RefreshTriggerType::Scheduled,
                )),
                Err(error) => {
                    tracing::error!(%error, "SmartLists: error processing visibility schedule for playlist");
                }
            }
        } else if disable && !enable && playlist.common.enabled {
            tracing::info!(playlist = %playlist.common.name, "SmartLists: visibility schedule disabling playlist");
            self.remover.delete_all_for_users(&mut playlist).await;
            playlist.common.enabled = false;
            let name = playlist.common.name.clone();
            if let Err(error) = self.store.save_playlist(playlist) {
                tracing::error!(playlist = %name, %error, "SmartLists: error processing visibility schedule for playlist");
            }
        }
    }

    /// `ProcessCollectionVisibilitySchedule`.
    async fn process_collection_visibility<Tz: TimeZone + Sync>(
        &self,
        mut collection: SmartCollectionDto,
        now: DateTime<Utc>,
        local: &Tz,
    ) where
        Tz::Offset: Send + Sync,
    {
        let (enable, disable) = match due_actions(&collection.common, now, local) {
            Ok(actions) => actions,
            Err(error) => {
                tracing::error!(collection = %collection.common.name, %error, "SmartLists: error processing visibility schedule for collection");
                return;
            }
        };
        if enable && !collection.common.enabled {
            tracing::info!(collection = %collection.common.name, "SmartLists: visibility schedule enabling collection");
            collection.common.enabled = true;
            match self.store.save_collection(collection) {
                Ok(saved) => self.queue.enqueue(RefreshQueueItem::new(
                    SmartListDto::Collection(saved),
                    RefreshOperation::Refresh,
                    RefreshTriggerType::Scheduled,
                )),
                Err(error) => {
                    tracing::error!(%error, "SmartLists: error processing visibility schedule for collection");
                }
            }
        } else if disable && !enable && collection.common.enabled {
            tracing::info!(collection = %collection.common.name, "SmartLists: visibility schedule disabling collection");
            if collection
                .jellyfin_collection_id
                .as_deref()
                .is_some_and(|i| !i.is_empty())
            {
                // A failed delete keeps the id, so it can be retried.
                match self.remover.delete_collection(&mut collection).await {
                    Ok(()) => {
                        tracing::debug!(collection = %collection.common.name, "SmartLists: deleted Jellyfin collection via visibility schedule");
                    }
                    Err(error) => {
                        tracing::warn!(collection = %collection.common.name, %error, "SmartLists: failed to delete Jellyfin collection");
                    }
                }
            }
            collection.common.enabled = false;
            let name = collection.common.name.clone();
            if let Err(error) = self.store.save_collection(collection) {
                tracing::error!(collection = %name, %error, "SmartLists: error processing visibility schedule for collection");
            }
        }
    }

    /// Stops the timers (`Dispose`).
    pub fn stop(&self) {
        for timer in [&self.batch_timer, &self.schedule_timer] {
            if let Some(timer) = lock(timer).take() {
                timer.abort();
            }
        }
        lock(&self.pending).due.clear();
        lock(&self.user_data_states).clear();
    }
}

/// `CleanupUserDataCacheIfNeeded`: past the cap, the oldest quarter goes.
fn evict_oldest_quarter(states: &mut HashMap<(Uuid, Uuid), UserDataState>) {
    if states.len() <= MAX_USER_DATA_CACHE_SIZE {
        return;
    }
    let mut by_age: Vec<((Uuid, Uuid), DateTime<Utc>)> =
        states.iter().map(|(k, v)| (*k, v.last_updated)).collect();
    by_age.sort_by_key(|(_, updated)| *updated);
    let remove = states.len() / 4;
    for (key, _) in by_age.into_iter().take(remove) {
        states.remove(&key);
    }
    tracing::debug!(
        removed = remove,
        "SmartLists: cleaned up old user data cache entries"
    );
}

/// `IsPlaylistDueForRefresh` / `IsCollectionDueForRefresh`.
fn is_due<Tz: TimeZone>(
    common: &super::super::model::SmartListCommon,
    now: DateTime<Utc>,
    local: &Tz,
) -> Result<bool, ScheduleError> {
    let schedules: Vec<Schedule> = common
        .schedules
        .iter()
        .flatten()
        .filter(|s| s.trigger != ScheduleTrigger::None)
        .cloned()
        .collect();
    is_any_due(&schedules, now, local, &common.name)
}

/// A visibility schedule upstream reads: a trigger and an action.
fn is_visibility_schedule(schedule: &Schedule) -> bool {
    schedule.trigger != ScheduleTrigger::None && schedule.action.is_some()
}

/// The due Enable and Disable actions of a list's visibility schedules.
fn due_actions<Tz: TimeZone>(
    common: &super::super::model::SmartListCommon,
    now: DateTime<Utc>,
    local: &Tz,
) -> Result<(bool, bool), ScheduleError> {
    let mut enable = false;
    let mut disable = false;
    for schedule in common
        .visibility_schedules
        .iter()
        .flatten()
        .filter(|s| is_visibility_schedule(s))
    {
        if is_schedule_due(schedule, now, local, &common.name)? {
            match schedule.action {
                Some(ScheduleAction::Enable) => enable = true,
                Some(ScheduleAction::Disable) => disable = true,
                None => {}
            }
        }
    }
    Ok((enable, disable))
}

/// The user-data side of [`AutoRefreshService`], registered with the
/// user-data manager.
pub struct AutoRefreshUserDataListener {
    queue: Arc<RefreshQueue>,
    auto: std::sync::Weak<AutoRefreshService>,
}

impl AutoRefreshUserDataListener {
    /// The listener for `auto`, invalidating `queue`'s caches.
    #[must_use]
    pub fn new(auto: &Arc<AutoRefreshService>) -> Self {
        Self {
            queue: Arc::clone(&auto.queue),
            auto: Arc::downgrade(auto),
        }
    }
}

#[async_trait]
impl UserDataSaveListener for AutoRefreshUserDataListener {
    async fn user_data_saved(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        reason: UserDataSaveReason,
    ) -> Result<(), ServiceError> {
        // Before anything is queued: a refresh later in the current drain must
        // not read this pair's pre-save data from the drain's cache.
        self.queue.invalidate_user_data(item_id, user_id);
        if let Some(auto) = self.auto.upgrade() {
            auto.user_data_saved(user_id, item_id, reason).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
