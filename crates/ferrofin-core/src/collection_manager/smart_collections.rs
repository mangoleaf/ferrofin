//! [`SmartCollectionStore`] over the collection manager: the writes the
//! SmartLists extension makes on a box set the way upstream's
//! `CollectionService` mutates a `BoxSet` and saves it
//! (`UpdateToRepositoryAsync(MetadataEdit)`).
//!
//! A create is `create_collection`'s (locked, with its members and tether,
//! which queues the box set's refresh). A save rewrites the members, the
//! columns, the lock, the provider ids and `DisplayOrder` in one writer
//! transaction, re-derives the sort name, re-indexes the genre, studio and
//! tag links, re-rates from the members and runs the metadata savers (the
//! box set's `collection.xml`). A delete is the library's
//! ([`ferrofin_traits::smart_lists::SmartPlaylistStore::delete_tethered_container`]).

use ferrofin_db::sql;
use ferrofin_traits::smart_lists::{
    SMART_LISTS_PROVIDER, SmartCollectionRecord, SmartCollectionSave, SmartCollectionStore,
};

use super::{
    BaseItemKind, CollectionCreationOptions, Entry, FerrofinCollectionManager, LINKED_CHILD_MANUAL,
    Rerate, ServiceError, Uuid, async_trait, db_err, guid_to_db, item_data, item_of_kind,
    write_entries_in,
};
use crate::smart_list_repository::{self as repo, MetadataColumns};

/// `MetadataProvider.Tmdb.ToString()`.
const TMDB_PROVIDER: &str = "Tmdb";

/// The stored type name of a box set.
fn box_set_type() -> Result<&'static str, ServiceError> {
    BaseItemKind::BoxSet
        .stored_type_name()
        .ok_or_else(|| ServiceError::backend("the box set kind has no stored type name"))
}

impl FerrofinCollectionManager {
    /// The records of `ids` that are box sets, in no order.
    async fn smart_collection_records(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<SmartCollectionRecord>, ServiceError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = repo::box_set_record_rows(&self.db, ids, box_set_type()?).await?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, name, is_locked, provider)| {
                Some(SmartCollectionRecord {
                    id: Uuid::parse_str(&id).ok()?,
                    name: name.unwrap_or_default(),
                    is_locked,
                    smart_list_id: provider.filter(|p| !p.is_empty()),
                })
            })
            .collect())
    }

    /// The writes of `save` that commit together, on the writer transaction
    /// `conn`.
    async fn write_smart_collection_in(
        conn: &mut sql::Conn<'_>,
        save: &SmartCollectionSave,
    ) -> Result<(), ServiceError> {
        let id = save.id;
        let id_db = guid_to_db(id);
        if let Some(items) = &save.items {
            // A box set lists each item once.
            let mut seen = std::collections::HashSet::new();
            let entries: Vec<Entry> = items
                .iter()
                .filter(|item| seen.insert(**item))
                .map(|item| (guid_to_db(*item), LINKED_CHILD_MANUAL))
                .collect();
            write_entries_in(conn, &id_db, &entries).await?;
        }
        repo::write_metadata_columns_in(
            conn,
            &id_db,
            MetadataColumns {
                run_time_ticks: save.run_time_ticks,
                genres: &save.genres,
                studios: &save.studios,
                custom: &save.custom,
            },
        )
        .await?;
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
                BaseItemKind::BoxSet,
                &name,
            )
            .await?;
        }
        if let Some(is_locked) = save.is_locked {
            repo::set_locked_in(conn, &id_db, is_locked).await?;
        }
        repo::write_provider_change_in(conn, &id_db, &save.smart_list_id).await?;
        if save.remove_tmdb_id {
            repo::remove_provider_in(conn, &id_db, TMDB_PROVIDER).await?;
        }
        if let Some(order) = &save.display_order {
            // `BoxSet.DisplayOrder`, which Jellyfin reads back from `Data`.
            item_data::set_data_key_in(
                conn,
                id,
                "DisplayOrder",
                serde_json::Value::String(order.clone()),
            )
            .await?;
        }
        Ok(())
    }

    /// Re-indexes the box set's genre, studio and tag links from its saved
    /// row (the filters and by-name browses read `ItemValues`).
    async fn reindex_box_set_values(&self, id: Uuid) -> Result<(), ServiceError> {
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
impl SmartCollectionStore for FerrofinCollectionManager {
    async fn smart_collection(
        &self,
        id: Uuid,
    ) -> Result<Option<SmartCollectionRecord>, ServiceError> {
        Ok(self
            .smart_collection_records(&[id])
            .await?
            .into_iter()
            .next())
    }

    async fn tethered_smart_collections(
        &self,
        smart_list_id: &str,
    ) -> Result<Vec<SmartCollectionRecord>, ServiceError> {
        if smart_list_id.is_empty() {
            return Ok(Vec::new());
        }
        let ids = repo::tethered_ids(&self.db, smart_list_id, box_set_type()?).await?;
        let mut records = self.smart_collection_records(&ids).await?;
        records.sort_by_key(|record| record.id);
        Ok(records)
    }

    async fn create_smart_collection(
        &self,
        name: &str,
        items: &[Uuid],
        smart_list_id: Option<&str>,
    ) -> Result<Uuid, ServiceError> {
        // Awaited: the refresh queued after a create would otherwise race the
        // finalize save that follows it.
        let created = self
            .create_box_set(
                &CollectionCreationOptions {
                    name: name.to_owned(),
                    is_locked: true,
                    item_id_list: items.to_vec(),
                    provider_ids: smart_list_id
                        .filter(|id| !id.is_empty())
                        .map(|id| (SMART_LISTS_PROVIDER.to_owned(), id.to_owned()))
                        .into_iter()
                        .collect(),
                    ..CollectionCreationOptions::default()
                },
                true,
            )
            .await?;
        Uuid::parse_str(&created.id)
            .map_err(|e| ServiceError::Backend(format!("created box set id: {e}")))
    }

    async fn save_smart_collection(&self, save: &SmartCollectionSave) -> Result<(), ServiceError> {
        item_of_kind(self.library_manager.as_ref(), save.id, BaseItemKind::BoxSet)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("collection {}", save.id)))?;
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        Self::write_smart_collection_in(&mut tx, save).await?;
        tx.commit().await.map_err(db_err)?;
        let values_changed = save.genres.is_some()
            || save.studios.is_some()
            || save.custom.as_ref().is_some_and(|c| c.tags.is_some());
        let reindexed = if values_changed {
            self.reindex_box_set_values(save.id).await
        } else {
            Ok(())
        };
        // `UpdateAggregateMetadata`'s direct `UpdateRatingToItems`, which
        // runs whatever the box set's lock.
        let rated = if save.rerate {
            self.update_rating_to_items(save.id, Rerate::Direct).await
        } else {
            Ok(())
        };
        // The committed change is saved (the savers run, the save is
        // announced) even when a follow-up failed.
        let saved = self.save_membership(save.id).await;
        reindexed?;
        rated?;
        saved
    }
}

#[cfg(test)]
mod tests;
