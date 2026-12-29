//! [`SmartPlaylistStore`] over the playlist manager: the writes the
//! SmartLists extension makes on a playlist the way upstream's
//! `PlaylistService` mutates a `Playlist` entity and saves it
//! (`UpdateToRepositoryAsync(MetadataEdit)`).
//!
//! The playlist keeps every invariant [`FerrofinPlaylistManager`]'s own
//! writes keep: the entries are rewritten under the entry-edit lock, the
//! owner, open access, entries, media type and `Data` sync commit in one
//! writer transaction, the sort name is re-derived, the genre, studio and
//! tag links are re-indexed, and the save is announced (the metadata savers
//! write the folder's `playlist.xml`). A create is `create_playlist`'s; a
//! delete is the library's, folder included.

use ferrofin_db::sql;
use ferrofin_traits::options::DeleteOptions;
use ferrofin_traits::smart_lists::{
    SmartPlaylistRecord, SmartPlaylistSave, SmartPlaylistStore, TetheredContainer,
};

use super::{
    BaseItemKind, Entry, FerrofinPlaylistManager, LINKED_CHILD_MANUAL, PlaylistCreationRequest,
    PlaylistManager, Rerate, ServiceError, Uuid, async_trait, db_err, guid_to_db, item_data,
    update_rating_to_items, write_entries_in,
};
use crate::smart_list_repository as repo;

/// The stored type name of a playlist.
fn playlist_type() -> Result<&'static str, ServiceError> {
    BaseItemKind::Playlist
        .stored_type_name()
        .ok_or_else(|| ServiceError::backend("the playlist kind has no stored type name"))
}

impl FerrofinPlaylistManager {
    /// The records of `ids` that are playlists, in no order. A playlist no
    /// boot has given its owner row yet (an adopted one) takes it from its
    /// `Data` first, so its owner reads as Jellyfin stored it.
    async fn smart_playlist_records(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<SmartPlaylistRecord>, ServiceError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = self.record_rows(ids).await?;
        let unimported: Vec<Uuid> = rows
            .iter()
            .filter(|row| row.3.is_none())
            .filter_map(|row| Uuid::parse_str(&row.0).ok())
            .collect();
        if !unimported.is_empty() {
            let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
            for id in &unimported {
                item_data::import_playlist_meta_if_missing_in(&mut tx, *id).await?;
            }
            tx.commit().await.map_err(db_err)?;
            rows = self.record_rows(ids).await?;
        }
        let found: Vec<Uuid> = rows
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.0).ok())
            .collect();
        let mut locked = self.library_manager.get_locked_fields_batch(&found).await?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, name, is_locked, _, owner, open_access, provider)| {
                let id = Uuid::parse_str(&id).ok()?;
                Some(SmartPlaylistRecord {
                    id,
                    name: name.unwrap_or_default(),
                    owner_user_id: owner
                        .as_deref()
                        .and_then(|o| Uuid::parse_str(o).ok())
                        .filter(|o| !o.is_nil()),
                    open_access: open_access.unwrap_or(false),
                    smart_list_id: provider.filter(|p| !p.is_empty()),
                    is_locked,
                    locked_fields: locked.remove(&id).unwrap_or_default(),
                })
            })
            .collect())
    }

    /// The playlist records' rows of `ids`.
    async fn record_rows(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<repo::PlaylistRecordRow>, ServiceError> {
        repo::playlist_record_rows(&self.db, ids, playlist_type()?).await
    }

    /// The writes of `save` that commit together, on the writer transaction
    /// `tx`: the columns, the owner row, the entries, the media type, the
    /// provider id and the `Data` sync.
    async fn write_smart_playlist_in(
        conn: &mut sql::Conn<'_>,
        save: &SmartPlaylistSave,
    ) -> Result<(), ServiceError> {
        let id = save.id;
        let id_db = guid_to_db(id);
        item_data::import_playlist_meta_if_missing_in(conn, id).await?;
        repo::write_metadata_columns_in(conn, &id_db, save.into()).await?;
        // The name, or a new sort title under the old name, re-derives the
        // sort name, as the C# setters make the save do.
        if save.name.is_some() || save.custom.is_some() {
            let name = match &save.name {
                Some(name) => name.clone(),
                None => repo::item_name_in(conn, &id_db).await?,
            };
            crate::item_persistence_service::rename_named_item_in(
                conn,
                id,
                BaseItemKind::Playlist,
                &name,
            )
            .await?;
        }
        if let Some(owner) = save.owner_user_id {
            repo::set_playlist_owner_in(conn, &id_db, owner).await?;
        }
        if let Some(open_access) = save.open_access {
            repo::set_playlist_open_access_in(conn, &id_db, open_access).await?;
        }
        let media_type = save
            .media_type
            .map(|media_type| {
                // The enum's serde form IS Jellyfin's JSON string ("Video", …).
                serde_json::to_value(media_type)
                    .map_err(|e| ServiceError::Backend(format!("serialize MediaType: {e}")))
            })
            .transpose()?;
        let media_added = match &save.items {
            Some(items) => {
                let entries: Vec<Entry> = items
                    .iter()
                    .map(|item| (guid_to_db(*item), LINKED_CHILD_MANUAL))
                    .collect();
                write_entries_in(conn, &id_db, &entries).await?;
                (!entries.is_empty()).then(chrono::Utc::now)
            }
            None => None,
        };
        if media_type.is_some() || media_added.is_some() {
            crate::item_persistence_service::stamp_playlist_in(
                conn,
                id,
                media_type.as_ref().and_then(serde_json::Value::as_str),
                media_added,
            )
            .await?;
        }
        if let Some(media_type) = media_type {
            // `Playlist.PlaylistMediaType`, which Jellyfin reads back from `Data`.
            item_data::set_data_key_in(conn, id, "PlaylistMediaType", media_type).await?;
        }
        repo::write_provider_change_in(conn, &id_db, &save.smart_list_id).await?;
        // The owner, open access and shares through to `BaseItems.Data`.
        item_data::sync_container_data_in(conn, id).await
    }

    /// Re-indexes the playlist's genre, studio and tag links from its saved
    /// row (the filters and by-name browses read `ItemValues`).
    async fn reindex_item_values(&self, id: Uuid) -> Result<(), ServiceError> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        let Some(row) = self.library_manager.get_item_by_id(id).await? else {
            return Ok(());
        };
        persistence
            .save_item_values(id, &ferrofin_db::entities::base_items::item_values_of(&row))
            .await
    }
}

#[async_trait]
impl SmartPlaylistStore for FerrofinPlaylistManager {
    async fn smart_playlist(&self, id: Uuid) -> Result<Option<SmartPlaylistRecord>, ServiceError> {
        Ok(self.smart_playlist_records(&[id]).await?.into_iter().next())
    }

    async fn tethered_smart_playlists(
        &self,
        smart_list_id: &str,
    ) -> Result<Vec<SmartPlaylistRecord>, ServiceError> {
        if smart_list_id.is_empty() {
            return Ok(Vec::new());
        }
        let ids = repo::tethered_ids(&self.db, smart_list_id, playlist_type()?).await?;
        let mut records = self.smart_playlist_records(&ids).await?;
        records.sort_by_key(|record| record.id);
        Ok(records)
    }

    async fn create_smart_playlist(
        &self,
        name: &str,
        owner: Uuid,
        open_access: bool,
    ) -> Result<Uuid, ServiceError> {
        let created = self
            .create_playlist(&PlaylistCreationRequest {
                name: Some(name.to_owned()),
                user_id: owner,
                public: Some(open_access),
                ..PlaylistCreationRequest::default()
            })
            .await?;
        Uuid::parse_str(&created.id)
            .map_err(|e| ServiceError::Backend(format!("created playlist id: {e}")))
    }

    async fn save_smart_playlist(&self, save: &SmartPlaylistSave) -> Result<(), ServiceError> {
        self.require_playlist(save.id).await?;
        let edit = self.entry_edits.lock().await;
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        Self::write_smart_playlist_in(&mut tx, save).await?;
        tx.commit().await.map_err(db_err)?;
        let values_changed = save.genres.is_some()
            || save.studios.is_some()
            || save.custom.as_ref().is_some_and(|c| c.tags.is_some());
        let reindexed = if values_changed {
            self.reindex_item_values(save.id).await
        } else {
            Ok(())
        };
        // `UpdateAggregateMetadata`'s direct `UpdateRatingToItems`: the
        // caller has checked the locks.
        let rated = if save.rerate {
            update_rating_to_items(
                self.library_manager.as_ref(),
                self.visibility
                    .as_ref()
                    .map(|(visibility, _)| visibility.as_ref()),
                save.id,
                Rerate::Direct,
            )
            .await
        } else {
            Ok(())
        };
        // The save and its savers' file write run after the edit guard is
        // released; the committed change is saved even when a follow-up
        // failed.
        drop(edit);
        self.announce_updated(save.id).await;
        reindexed?;
        rated
    }

    async fn delete_smart_playlist(&self, id: Uuid) -> Result<(), ServiceError> {
        self.delete_tethered_container(id).await
    }

    async fn tethered_containers(&self) -> Result<Vec<TetheredContainer>, ServiceError> {
        let box_set = BaseItemKind::BoxSet
            .stored_type_name()
            .ok_or_else(|| ServiceError::backend("the box set kind has no stored type name"))?;
        let rows = repo::tethered_container_rows(&self.db, playlist_type()?, box_set).await?;
        let mut containers: Vec<TetheredContainer> = rows
            .into_iter()
            .filter_map(|(id, type_name, name, created, owner, tether)| {
                Some(TetheredContainer {
                    id: Uuid::parse_str(&id).ok()?,
                    kind: BaseItemKind::from_stored_type_name(&type_name)?,
                    name: name.unwrap_or_default(),
                    owner_user_id: owner.as_deref().and_then(|o| Uuid::parse_str(o).ok()),
                    smart_list_id: tether.unwrap_or_default(),
                    date_created: created.into(),
                })
            })
            .collect();
        containers.sort_by_key(|c| c.id);
        Ok(containers)
    }

    async fn delete_tethered_container(&self, id: Uuid) -> Result<(), ServiceError> {
        self.library_manager
            .delete_item(
                id,
                &DeleteOptions {
                    delete_file_location: true,
                    ..DeleteOptions::default()
                },
            )
            .await
    }
}

#[cfg(test)]
mod tests;
