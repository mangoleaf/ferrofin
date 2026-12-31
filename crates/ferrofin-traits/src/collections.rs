//! Collection & playlist manager traits — user-curated item groupings.
//!
//! Ports of `MediaBrowser.Controller.Collections.ICollectionManager` and
//! `MediaBrowser.Controller.Playlists.IPlaylistManager`.
//!
//! Port rules applied:
//! - The C# `BoxSet` / `Folder` / `Playlist` domain items become
//!   [`BaseItemEntity`] rows
//!   (a box set and a playlist are both `BaseItem`s); item and user identities
//!   become [`uuid::Uuid`].
//! - `CollectionCreationOptions` lives under `MediaBrowser.Controller`
//!   (service-layer, not a wire DTO), so it is ported here as
//!   [`CollectionCreationOptions`].
//! - Playlist request/result value types are wire DTOs already defined in
//!   `ferrofin-model` and are reused
//!   ([`PlaylistCreationRequest`]/[`PlaylistCreationResult`]/
//!   [`PlaylistUpdateRequest`]/[`PlaylistUserUpdateRequest`]/
//!   [`PlaylistUserPermissions`]).
//! - Collection collapsing consumes item rows; `.NET` collection events remain
//!   outside the trait surface.
//! - `IEnumerable`/`IReadOnlyCollection` → `Vec`; `Task<T>` → `async fn ->
//!   Result<T, ServiceError>`.
//!
//! Both traits are object-safe and carry `_assert_object_safe_*` assertions.

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::entities_media::PlaylistUserPermissions;
use ferrofin_model::playlists::{
    PlaylistCreationRequest, PlaylistCreationResult, PlaylistUpdateRequest,
    PlaylistUserUpdateRequest,
};
use uuid::Uuid;

use crate::error::ServiceError;
use crate::persistence::PlaylistMembers;

/// The options for creating a collection (box set).
///
/// Port of `MediaBrowser.Controller.Collections.CollectionCreationOptions`; the
/// nullable `Guid ParentId` becomes `Option<Uuid>` and the item/user id lists
/// become `Vec<Uuid>`. `ProviderIds` is left out: `CreateCollectionAsync` copies
/// it onto the box set, but no caller sets it, upstream or here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CollectionCreationOptions {
    /// The display name of the new collection.
    pub name: String,
    /// The parent folder the client named. Unread: upstream's
    /// `CreateCollectionAsync` ignores `ParentId` too and always creates the box
    /// set in the Collections folder.
    pub parent_id: Option<Uuid>,
    /// Whether the collection's metadata is locked against refresh.
    pub is_locked: bool,
    /// The ids of the items to seed the collection with.
    pub item_id_list: Vec<Uuid>,
    /// The creating user, as `CollectionController` passes it. Unread:
    /// upstream's `CreateCollectionAsync` ignores `UserIds` too.
    pub user_ids: Vec<Uuid>,
}

/// Creates and mutates collections (box sets).
///
/// Port of `ICollectionManager`.
#[async_trait]
pub trait CollectionManager: Send + Sync {
    /// Creates a new collection, returning the persisted box-set row.
    async fn create_collection(
        &self,
        options: &CollectionCreationOptions,
    ) -> Result<BaseItemEntity, ServiceError>;

    /// Adds items to an existing collection.
    async fn add_to_collection(
        &self,
        collection_id: Uuid,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError>;

    /// Removes items from a collection.
    async fn remove_from_collection(
        &self,
        collection_id: Uuid,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError>;

    /// Makes `item_ids` the collection's items, in that order, each once, in
    /// one save: nobody sees it without them in between. The same list again
    /// saves nothing. Upstream has no such call; a plugin orders its own
    /// collections with it.
    ///
    /// The default refuses, so that a manager without it does not look like one
    /// that did it.
    async fn set_collection_items(
        &self,
        collection_id: Uuid,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        let _ = (collection_id, item_ids);
        Err(ServiceError::backend(
            "ordering a collection is not configured",
        ))
    }

    /// Gets the collections visible to `user` that manually link the given item
    /// (`ICollectionManager.GetCollectionsContainingItem`); callers sort.
    async fn get_collections_containing_item(
        &self,
        user: &UserEntity,
        item_id: Uuid,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Substitute visible collections for their Movie/Series members, retaining
    /// the order and identity of the other children (Folder post-filter path).
    async fn collapse_items_within_box_sets(
        &self,
        _items: &[BaseItemEntity],
        _user: Option<&ferrofin_db::entities::users::UserEntity>,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        Err(ServiceError::backend(
            "collection collapsing is not configured",
        ))
    }

    /// Gets the folder collections are stored under, creating it if requested.
    async fn get_collections_folder(
        &self,
        create_if_needed: bool,
    ) -> Result<Option<BaseItemEntity>, ServiceError>;

    /// `BoxSetResolver` for a scan of the library location `location`: stores
    /// a box set for each of `folders` (the `[boxset]` and `collection.xml`
    /// folders the scan found directly in it) that no box set holds yet, as
    /// the resolver and `Folder.AddChild` would, and returns the ids stored.
    /// `None` when `location` is not the folder box sets are created in, which
    /// is the only one resolved.
    async fn resolve_box_set_folders(
        &self,
        location: &str,
        folders: &[String],
    ) -> Result<Option<Vec<Uuid>>, ServiceError>;
}

fn _assert_object_safe_collection_manager(_: &dyn CollectionManager) {}

/// The caller's effective access level to a playlist.
///
/// Port of the checks `PlaylistsController` derives from `Playlist.OwnerUserId`
/// and `Playlist.Shares`: the owner may do everything, a `CanEdit` share may
/// edit content, and everything else that can *see* the playlist is read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistAccessLevel {
    /// The caller owns the playlist (or the row predates owner tracking).
    Owner,
    /// The caller holds a share with `CanEdit`.
    CanEdit,
    /// The caller can view only (a non-edit share, or an open-access playlist).
    Read,
}

impl PlaylistAccessLevel {
    /// Whether this level permits the C# edit actions (owner or `CanEdit`).
    #[must_use]
    pub fn can_edit(self) -> bool {
        matches!(self, Self::Owner | Self::CanEdit)
    }
}

/// A caller's resolved access to an existing, visible playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaylistAccess {
    /// The caller's effective access level.
    pub level: PlaylistAccessLevel,
    /// Whether the playlist is open-access (C# `Playlist.OpenAccess`).
    pub open_access: bool,
}

/// Creates and mutates playlists.
///
/// Port of `IPlaylistManager`, without `SavePlaylistFile` (writes the on-disk
/// `.m3u`/`.pls`): no change to a playlist writes its file.
#[async_trait]
pub trait PlaylistManager: Send + Sync {
    /// Resolves the caller's access to a playlist.
    ///
    /// Returns [`ServiceError::NotFound`] when the playlist does not exist **or**
    /// is not visible to `user_id` — the C# `GetPlaylistForUser` returns `null`
    /// for both, and no endpoint distinguishes them. A playlist with no recorded
    /// owner (created before owner tracking, by an older build's user-less
    /// API-key create, or imported from a `Data` naming no owner) grants
    /// [`PlaylistAccessLevel::Owner`] to every caller for
    /// back-compat. A nil `user_id` is [`ServiceError::InvalidInput`]
    /// (upstream's `GetUserById(Guid.Empty)` throw), here and in
    /// [`create_playlist`](Self::create_playlist) and
    /// [`get_playlist_items`](Self::get_playlist_items).
    ///
    /// This is the controllers' `GetPlaylistForUser` gate. What else they read
    /// off the playlist it returns (owner, shares, open access, members) comes
    /// from the access level and the other methods here.
    async fn get_playlist_access(
        &self,
        playlist_id: Uuid,
        user_id: Uuid,
    ) -> Result<PlaylistAccess, ServiceError>;

    /// Creates a new playlist, recording the requesting user as its owner,
    /// seeding shares from the request's `users`, and storing its open-access
    /// flag (C# `Playlist.OwnerUserId` / `Shares` / `OpenAccess`).
    async fn create_playlist(
        &self,
        request: &PlaylistCreationRequest,
    ) -> Result<PlaylistCreationResult, ServiceError>;

    /// Updates an existing playlist. A `Some(users)` replaces the share list
    /// wholesale and `Some(public)` updates the open-access flag, matching the
    /// C# update path.
    async fn update_playlist(&self, request: &PlaylistUpdateRequest) -> Result<(), ServiceError>;

    /// Gets the members of a playlist: each distinct member row once, and the
    /// entries in playlist order.
    ///
    /// Ports the read behind `PlaylistsController.GetPlaylistItems`; the C#
    /// `playlist.GetManageableItems()` walk over the playlist's children becomes
    /// a lookup of the playlist's manual linked-children rows.
    async fn get_playlist_items(
        &self,
        playlist_id: Uuid,
        user_id: Uuid,
    ) -> Result<PlaylistMembers, ServiceError>;

    /// The ids of the members [`get_playlist_items`](Self::get_playlist_items)
    /// lists, in playlist order, repeats kept, without its access check: the
    /// caller resolves access first ([`get_playlist_access`](Self::get_playlist_access)),
    /// as for [`get_playlist_shares`](Self::get_playlist_shares).
    async fn get_playlist_item_ids(&self, playlist_id: Uuid) -> Result<Vec<Uuid>, ServiceError>;

    /// Adds a user share to a playlist.
    async fn add_user_to_shares(
        &self,
        request: &PlaylistUserUpdateRequest,
    ) -> Result<(), ServiceError>;

    /// Removes a user share from a playlist.
    async fn remove_user_from_shares(
        &self,
        playlist_id: Uuid,
        user_id: Uuid,
        share: &PlaylistUserPermissions,
    ) -> Result<(), ServiceError>;

    /// Lists the per-user share permissions configured for a playlist. Port of
    /// the read side of `PlaylistsController.GetPlaylistUsers` (`Playlist.Shares`).
    async fn get_playlist_shares(
        &self,
        playlist_id: Uuid,
    ) -> Result<Vec<PlaylistUserPermissions>, ServiceError>;

    /// Adds items to a playlist, optionally at a zero-based position.
    async fn add_item_to_playlist(
        &self,
        playlist_id: Uuid,
        item_ids: &[Uuid],
        position: Option<i32>,
        user_id: Uuid,
    ) -> Result<(), ServiceError>;

    /// Removes entries from a playlist by their entry ids. An id that names no
    /// playlist is [`ServiceError::InvalidInput`] (C# `ArgumentException`),
    /// which the handler answers with upstream's bare `404`.
    async fn remove_item_from_playlist(
        &self,
        playlist_id: &str,
        entry_ids: &[String],
    ) -> Result<(), ServiceError>;

    /// Moves a playlist entry to a new zero-based index.
    async fn move_item(
        &self,
        playlist_id: &str,
        entry_id: &str,
        new_index: i32,
        calling_user_id: Uuid,
    ) -> Result<(), ServiceError>;

    /// Disposes of the playlists a deleted user owned (C#
    /// `RemovePlaylistsAsync`): one shared with users who still exist goes to
    /// the first of them with edit rights, else the first of them; any other
    /// is deleted unless it is open access, which keeps it as it is.
    async fn remove_playlists(&self, user_id: Uuid) -> Result<(), ServiceError>;
}

fn _assert_object_safe_playlist_manager(_: &dyn PlaylistManager) {}

#[cfg(test)]
mod tests {
    use super::{CollectionCreationOptions, PlaylistAccessLevel};

    #[test]
    fn access_level_edit_permission_matches_csharp() {
        assert!(PlaylistAccessLevel::Owner.can_edit());
        assert!(PlaylistAccessLevel::CanEdit.can_edit());
        assert!(!PlaylistAccessLevel::Read.can_edit());
    }

    #[test]
    fn creation_options_default_is_empty() {
        let o = CollectionCreationOptions::default();
        assert_eq!(o.name, "");
        assert!(o.parent_id.is_none());
        assert!(!o.is_locked);
        assert!(o.item_id_list.is_empty(), "{:?}", o.item_id_list);
        assert!(o.user_ids.is_empty(), "{:?}", o.user_ids);
    }
}
