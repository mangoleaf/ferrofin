//! The SmartLists catalog seam: the batch reads the SmartLists extension's
//! rule evaluation needs from the library, in a few queries per refresh
//! instead of one per item.
//!
//! Upstream (`jellyfin-smartlists-plugin`'s `OperandFactory`) reads each
//! candidate's data through `ILibraryManager` one `BaseItem` at a time and
//! caches it per refresh (`RefreshQueueService.RefreshCache`). A library of
//! 10k items would make that 10k round-trips per data kind here, so the
//! extension asks this trait for whole batches instead: item rows, provider
//! ids, credited people, media streams, descendants (a series' episodes, an
//! album's tracks) and the box sets and playlists with their members.
//!
//! What this trait does not read, the extension takes from the managers that
//! already own it, so the rules are not written twice: per-user data comes
//! from `UserDataManager::get_stored_user_data_batch` (which resolves
//! Jellyfin's provider-keyed `UserData` rows), a user's visibility from
//! `LibraryManager::get_visible_item_ids`, and the libraries from
//! `VirtualFolderManager`.
//!
//! [`SmartPlaylistStore`] is the other half: the writes upstream's
//! `PlaylistService` makes on a `Playlist` entity it holds (`LinkedChildren`,
//! `OwnerUserId`, `OpenAccess`, the `SmartLists` provider id, the media type,
//! the aggregate and custom metadata, then `UpdateToRepositoryAsync`), which
//! `PlaylistManager`'s own calls cannot make: they expand containers, check
//! the caller's access and never touch provider ids or custom metadata.

use std::collections::HashMap;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::{BaseItemKind, MediaType};
use ferrofin_model::entities::MetadataField;
use ferrofin_model::entities_media::MediaStream;
use uuid::Uuid;

use crate::error::ServiceError;

/// One credit of a person on an item, in the item's credit order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogPerson {
    /// The person's name.
    pub name: String,
    /// The credit's kind (`Actor`, `Director`, `GuestStar`, …), as stored.
    pub person_type: Option<String>,
    /// The character or role, for an actor or guest star.
    pub role: Option<String>,
}

/// The kind of container whose members [`SmartListCatalog::containers`]
/// lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContainerKind {
    /// Box sets (collections).
    BoxSet,
    /// Playlists.
    Playlist,
}

/// A box set or playlist with its members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogContainer {
    /// The container's item id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// The value of its `SmartLists` provider id: the id of the smart list
    /// that created it, which keeps a list out of its own membership rules.
    pub smart_list_id: Option<String>,
    /// A playlist's owner (`Playlist.OwnerUserId`); `None` for a box set or an
    /// unowned playlist.
    pub owner_user_id: Option<Uuid>,
    /// Whether every user may read a playlist (`Playlist.OpenAccess`); `false`
    /// for a box set.
    pub open_access: bool,
    /// The member item ids (`LinkedChildren`), in the container's order.
    pub member_ids: Vec<Uuid>,
}

/// The batch reads behind SmartLists rule evaluation.
///
/// Every method takes any number of ids and answers in a bounded number of
/// statements; ids that name no item are absent from the answer, never an
/// error. The core implementation pins each statement's plan with an
/// `EXPLAIN QUERY PLAN` test.
#[async_trait]
pub trait SmartListCatalog: Send + Sync {
    /// The `BaseItems` rows of `ids`, in no particular order.
    async fn items(&self, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// The provider ids (`BaseItemProviders`) of `ids`, keyed by item, each
    /// keyed by provider name (`Imdb`, `Tmdb`, `Tvdb`, `SmartLists`, …).
    async fn provider_ids(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, HashMap<String, String>>, ServiceError>;

    /// The credited people of `ids`, keyed by item, in each item's credit
    /// order (`ListOrder`, then `SortOrder`), as Jellyfin's `GetPeople` for one
    /// item answers them.
    async fn people(&self, ids: &[Uuid])
    -> Result<HashMap<Uuid, Vec<CatalogPerson>>, ServiceError>;

    /// The media streams of `ids` (`MediaStreamInfos`), keyed by item, in
    /// stream order: what `BaseItem.GetMediaStreams()` answers.
    async fn media_streams(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<MediaStream>>, ServiceError>;

    /// Every item of `kind` below each of `ancestor_ids` at any depth (an
    /// `AncestorIds` row naming it), as `(ancestor id, row)` pairs: the C#
    /// `InternalItemsQuery { ParentId, Recursive = true, IncludeItemTypes }`
    /// for many parents at once. With `exclude_virtual` set, virtual items
    /// (missing episodes) are left out (`IsVirtualItem = false`).
    async fn descendants(
        &self,
        ancestor_ids: &[Uuid],
        kind: BaseItemKind,
        exclude_virtual: bool,
    ) -> Result<Vec<(Uuid, BaseItemEntity)>, ServiceError>;

    /// Every container of `kind` with its members, for the `Collections` and
    /// `Playlists` rules.
    async fn containers(&self, kind: ContainerKind) -> Result<Vec<CatalogContainer>, ServiceError>;

    /// The alternate versions of each of `ids` (the rows naming it as their
    /// `PrimaryVersionId`), keyed by primary; an id without versions is
    /// absent. Jellyfin's `GetLocalAlternateVersionIds` and
    /// `GetLinkedAlternateVersions` together, for the `Match alternate
    /// versions` option.
    async fn alternate_versions(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<BaseItemEntity>>, ServiceError>;
}

fn _assert_object_safe_smart_list_catalog(_: &dyn SmartListCatalog) {}

/// The provider id a SmartLists playlist carries its smart list's id under
/// (upstream `ProviderKeys.SmartLists`), so a lost Jellyfin playlist id can
/// be recovered and duplicates found.
pub const SMART_LISTS_PROVIDER: &str = "SmartLists";

/// A playlist or box set tethered to a smart list
/// ([`SmartPlaylistStore::tethered_containers`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TetheredContainer {
    /// The item's id.
    pub id: Uuid,
    /// [`BaseItemKind::Playlist`] or [`BaseItemKind::BoxSet`].
    pub kind: BaseItemKind,
    /// Its name.
    pub name: String,
    /// A playlist's owner (`Playlist.OwnerUserId`).
    pub owner_user_id: Option<Uuid>,
    /// The smart list it is tethered to (its [`SMART_LISTS_PROVIDER`] id).
    pub smart_list_id: String,
    /// When it was created (`DateCreated`), if known.
    pub date_created: Option<chrono::DateTime<chrono::Utc>>,
}

/// A playlist as the SmartLists writer reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartPlaylistRecord {
    /// The playlist's id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// Its owner (`OwnerUserId`); `None` for a playlist with no owner row
    /// or the empty owner.
    pub owner_user_id: Option<Uuid>,
    /// Whether every user may read it (`OpenAccess`).
    pub open_access: bool,
    /// Its [`SMART_LISTS_PROVIDER`] provider id, when it has one.
    pub smart_list_id: Option<String>,
    /// Whether the whole item is locked (`IsLocked`).
    pub is_locked: bool,
    /// Its locked fields (`LockedFields`).
    pub locked_fields: Vec<MetadataField>,
}

/// What a save does with the [`SMART_LISTS_PROVIDER`] provider id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProviderIdChange {
    /// Leaves it as it is.
    #[default]
    Keep,
    /// Sets it (`SetProviderId`).
    Set(String),
    /// Removes it (`ProviderIds.Remove`).
    Remove,
}

/// The custom metadata a smart list manages on its playlist
/// (`MetadataHelper.ApplyCustomMetadataAsync`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmartPlaylistCustomMetadata {
    /// `ForcedSortName`; `None` clears it.
    pub sort_title: Option<String>,
    /// `Overview`; `None` clears it.
    pub overview: Option<String>,
    /// `Tags`, replacing the playlist's; `None` leaves them as they are.
    pub tags: Option<Vec<String>>,
}

/// One save of a playlist (upstream's member writes followed by
/// `UpdateToRepositoryAsync(MetadataEdit)`). Every `None` leaves its member
/// as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmartPlaylistSave {
    /// The playlist.
    pub id: Uuid,
    /// The new name.
    pub name: Option<String>,
    /// The new owner.
    pub owner_user_id: Option<Uuid>,
    /// The new open access.
    pub open_access: Option<bool>,
    /// The [`SMART_LISTS_PROVIDER`] provider id.
    pub smart_list_id: ProviderIdChange,
    /// The new `PlaylistMediaType`.
    pub media_type: Option<MediaType>,
    /// The entries (`LinkedChildren`), in order, each a manual link to the
    /// item as given: no container is expanded and repeats stay. An item
    /// whose row is gone is skipped.
    pub items: Option<Vec<Uuid>>,
    /// The cumulative runtime of the entries.
    pub run_time_ticks: Option<i64>,
    /// The genres, replacing the playlist's.
    pub genres: Option<Vec<String>>,
    /// The studios, replacing the playlist's.
    pub studios: Option<Vec<String>>,
    /// Whether the official rating is taken from the entries
    /// (`UpdateRatingToItems`), after the save.
    pub rerate: bool,
    /// The custom metadata.
    pub custom: Option<SmartPlaylistCustomMetadata>,
}

/// The playlist writes of the SmartLists extension.
#[async_trait]
pub trait SmartPlaylistStore: Send + Sync {
    /// The playlist `id`; `None` when no playlist has that id.
    ///
    /// # Errors
    /// [`ServiceError::Backend`] on a storage failure.
    async fn smart_playlist(&self, id: Uuid) -> Result<Option<SmartPlaylistRecord>, ServiceError>;

    /// Every playlist whose [`SMART_LISTS_PROVIDER`] provider id is
    /// `smart_list_id`, compared case-blind, of any owner.
    ///
    /// # Errors
    /// [`ServiceError::Backend`] on a storage failure.
    async fn tethered_smart_playlists(
        &self,
        smart_list_id: &str,
    ) -> Result<Vec<SmartPlaylistRecord>, ServiceError>;

    /// A new, empty playlist named `name`, owned by `owner` and open to
    /// everyone when `open_access` (`PlaylistManager.CreatePlaylist`).
    /// Returns its id.
    ///
    /// # Errors
    /// [`ServiceError::InvalidInput`] for the nil owner;
    /// [`ServiceError::Backend`] on a storage failure.
    async fn create_smart_playlist(
        &self,
        name: &str,
        owner: Uuid,
        open_access: bool,
    ) -> Result<Uuid, ServiceError>;

    /// Applies `save` to its playlist and saves it, as one change.
    ///
    /// # Errors
    /// [`ServiceError::NotFound`] when the playlist is gone;
    /// [`ServiceError::Backend`] on a storage failure.
    async fn save_smart_playlist(&self, save: &SmartPlaylistSave) -> Result<(), ServiceError>;

    /// Deletes the playlist and its folder
    /// (`DeleteItem(playlist, new DeleteOptions { DeleteFileLocation = true })`).
    /// A playlist already gone is no error.
    ///
    /// # Errors
    /// [`ServiceError::Backend`] on a storage failure.
    async fn delete_smart_playlist(&self, id: Uuid) -> Result<(), ServiceError>;

    /// Every playlist and box set carrying a [`SMART_LISTS_PROVIDER`]
    /// provider id, of any owner (the `CleanupTask` query:
    /// `IncludeItemTypes = [Playlist, BoxSet]`, `HasAnyProviderId`).
    ///
    /// # Errors
    /// [`ServiceError::Backend`] on a storage failure.
    async fn tethered_containers(&self) -> Result<Vec<TetheredContainer>, ServiceError>;

    /// Deletes the playlist or box set `id` and its folder
    /// (`DeleteItem(item, new DeleteOptions { DeleteFileLocation = true }, true)`).
    /// One already gone is no error.
    ///
    /// # Errors
    /// [`ServiceError::Backend`] on a storage failure.
    async fn delete_tethered_container(&self, id: Uuid) -> Result<(), ServiceError>;
}

fn _assert_object_safe_smart_playlist_store(_: &dyn SmartPlaylistStore) {}

/// A box set as the SmartLists collection writer reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartCollectionRecord {
    /// The box set's id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// Whether the whole item is locked (`IsLocked`).
    pub is_locked: bool,
    /// Its [`SMART_LISTS_PROVIDER`] provider id, when it has one.
    pub smart_list_id: Option<String>,
}

/// One save of a box set (upstream `CollectionService`'s member writes
/// followed by `UpdateToRepositoryAsync(MetadataEdit)`). Every `None` leaves
/// its member as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmartCollectionSave {
    /// The box set.
    pub id: Uuid,
    /// The new name.
    pub name: Option<String>,
    /// The [`SMART_LISTS_PROVIDER`] provider id.
    pub smart_list_id: ProviderIdChange,
    /// The new `IsLocked`.
    pub is_locked: Option<bool>,
    /// Whether its `Tmdb` provider id is removed
    /// (`ProviderIds.Remove(MetadataProvider.Tmdb)`).
    pub remove_tmdb_id: bool,
    /// The new `DisplayOrder`.
    pub display_order: Option<String>,
    /// The members (`LinkedChildren`), in order, each a manual link. An
    /// item whose row is gone is skipped.
    pub items: Option<Vec<Uuid>>,
    /// The cumulative runtime of the members.
    pub run_time_ticks: Option<i64>,
    /// The genres, replacing the box set's.
    pub genres: Option<Vec<String>>,
    /// The studios, replacing the box set's.
    pub studios: Option<Vec<String>>,
    /// Whether the official rating is taken from the members
    /// (`UpdateRatingToItems`), after the save.
    pub rerate: bool,
    /// The custom metadata.
    pub custom: Option<SmartPlaylistCustomMetadata>,
}

/// The box set writes of the SmartLists extension.
#[async_trait]
pub trait SmartCollectionStore: Send + Sync {
    /// The box set `id`; `None` when no box set has that id.
    ///
    /// # Errors
    /// [`ServiceError::Backend`] on a storage failure.
    async fn smart_collection(
        &self,
        id: Uuid,
    ) -> Result<Option<SmartCollectionRecord>, ServiceError>;

    /// Every box set whose [`SMART_LISTS_PROVIDER`] provider id is
    /// `smart_list_id`, compared case-blind, ordered by id.
    ///
    /// # Errors
    /// [`ServiceError::Backend`] on a storage failure.
    async fn tethered_smart_collections(
        &self,
        smart_list_id: &str,
    ) -> Result<Vec<SmartCollectionRecord>, ServiceError>;

    /// A new locked box set named `name` holding `items`, tethered to
    /// `smart_list_id` when given (`CollectionManager.CreateCollectionAsync`
    /// with `IsLocked`, `ItemIdList` and `ProviderIds`, which queues the box
    /// set's refresh). Returns its id.
    ///
    /// # Errors
    /// [`ServiceError::InvalidInput`] for an item that does not exist;
    /// [`ServiceError::Backend`] on a storage failure.
    async fn create_smart_collection(
        &self,
        name: &str,
        items: &[Uuid],
        smart_list_id: Option<&str>,
    ) -> Result<Uuid, ServiceError>;

    /// Applies `save` to its box set and saves it, as one change.
    ///
    /// # Errors
    /// [`ServiceError::NotFound`] when the box set is gone;
    /// [`ServiceError::Backend`] on a storage failure.
    async fn save_smart_collection(&self, save: &SmartCollectionSave) -> Result<(), ServiceError>;
}

fn _assert_object_safe_smart_collection_store(_: &dyn SmartCollectionStore) {}
