//! [`FerrofinSmartListCatalog`] — the batch reads behind the SmartLists
//! extension's rule evaluation ([`SmartListCatalog`]).
//!
//! The item rows, credits and media streams come through the repositories
//! that already own them (so a row's tokenised path is restored and a credit's
//! role read as everywhere else); the provider ids, the descendants and the
//! box sets and playlists are [`crate::smart_list_repository`]'s statements,
//! each read in padded `IN (…)` chunks and pinned by an `EXPLAIN QUERY PLAN`
//! test below.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities_media::MediaStream;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::localization::LocalizationManager;
use ferrofin_traits::persistence::{ItemRepository, MediaStreamRepository, PeopleRepository};
use ferrofin_traits::smart_lists::{
    CatalogContainer, CatalogPerson, ContainerKind, SmartListCatalog,
};
use serde_json::Value;
use uuid::Uuid;

use crate::smart_list_repository as repo;

/// The provider name SmartLists tags the playlists and collections it
/// creates with (upstream `ProviderKeys.SmartLists`).
pub const SMART_LISTS_PROVIDER: &str = "SmartLists";

/// The concrete [`SmartListCatalog`].
#[derive(Clone)]
pub struct FerrofinSmartListCatalog {
    db: Database,
    items: Arc<dyn ItemRepository>,
    people: Arc<dyn PeopleRepository>,
    streams: Arc<dyn MediaStreamRepository>,
    localization: Option<Arc<dyn LocalizationManager>>,
}

impl FerrofinSmartListCatalog {
    /// Creates the catalog over the database and the repositories whose reads
    /// it reuses.
    #[must_use]
    pub fn new(
        db: Database,
        items: Arc<dyn ItemRepository>,
        people: Arc<dyn PeopleRepository>,
        streams: Arc<dyn MediaStreamRepository>,
    ) -> Self {
        Self {
            db,
            items,
            people,
            streams,
            localization: None,
        }
    }

    /// Rewrites each stream's ISO 639-2/B language to its /T code on read,
    /// as Jellyfin's `MediaStreamRepository.Map` does (`ger` → `deu`), so the
    /// language rules see what `BaseItem.GetMediaStreams()` returns upstream
    /// and agree with the stream-language prefilter, which normalises too.
    #[must_use]
    pub fn with_localization(mut self, localization: Arc<dyn LocalizationManager>) -> Self {
        self.localization = Some(localization);
        self
    }
}

/// A playlist's owner and open access from its `Data`, for one no boot has
/// imported into `FerrofinPlaylists` yet (C# `Playlist.OwnerUserId`,
/// `OpenAccess`).
fn playlist_access_from_data(data: Option<&str>) -> (Option<Uuid>, bool) {
    let Some(Value::Object(data)) = data.and_then(|d| serde_json::from_str(d).ok()) else {
        return (None, false);
    };
    let owner = data
        .get("OwnerUserId")
        .and_then(Value::as_str)
        .and_then(|owner| Uuid::parse_str(owner).ok())
        .filter(|owner| !owner.is_nil());
    let open_access = data
        .get("OpenAccess")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (owner, open_access)
}

#[async_trait]
impl SmartListCatalog for FerrofinSmartListCatalog {
    async fn items(&self, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.items.retrieve_items(ids).await
    }

    async fn provider_ids(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, HashMap<String, String>>, ServiceError> {
        repo::provider_ids(&self.db, ids).await
    }

    async fn people(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<CatalogPerson>>, ServiceError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self
            .people
            .get_people_batch(ids)
            .await?
            .into_iter()
            .filter(|(_, credits)| !credits.is_empty())
            .map(|(item, credits)| {
                let credits = credits
                    .into_iter()
                    .map(|credit| CatalogPerson {
                        name: credit.name,
                        person_type: credit.person_type,
                        role: credit.role,
                    })
                    .collect();
                (item, credits)
            })
            .collect())
    }

    async fn media_streams(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<MediaStream>>, ServiceError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self
            .streams
            .get_media_streams_batch(ids)
            .await?
            .into_iter()
            .map(|(item, rows)| {
                let streams = rows
                    .into_iter()
                    .map(|row| {
                        let mut stream = crate::media_source_manager::stream_to_dto(row);
                        // MediaStreamRepository.cs:115-124, the B-to-T step
                        // of the read (the localized labels are not needed).
                        if let Some(iso_t) = self.localization.as_deref().and_then(|l| {
                            stream
                                .language
                                .as_deref()
                                .and_then(|language| l.try_get_iso6392_t_from_b(language))
                        }) {
                            stream.language = Some(iso_t);
                        }
                        stream
                    })
                    .collect();
                (item, streams)
            })
            .collect())
    }

    async fn descendants(
        &self,
        ancestor_ids: &[Uuid],
        kind: BaseItemKind,
        exclude_virtual: bool,
    ) -> Result<Vec<(Uuid, BaseItemEntity)>, ServiceError> {
        let Some(type_name) = kind.stored_type_name() else {
            return Ok(Vec::new());
        };
        let pairs =
            repo::descendant_pairs(&self.db, ancestor_ids, type_name, exclude_virtual).await?;
        let mut child_ids: Vec<Uuid> = pairs.iter().map(|(_, item)| *item).collect();
        child_ids.sort_unstable();
        child_ids.dedup();
        let rows: HashMap<Uuid, BaseItemEntity> = self
            .items(&child_ids)
            .await?
            .into_iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok().map(|id| (id, row)))
            .collect();
        Ok(pairs
            .into_iter()
            .filter_map(|(ancestor, item)| rows.get(&item).map(|row| (ancestor, row.clone())))
            .collect())
    }

    async fn containers(&self, kind: ContainerKind) -> Result<Vec<CatalogContainer>, ServiceError> {
        let item_kind = match kind {
            ContainerKind::BoxSet => BaseItemKind::BoxSet,
            ContainerKind::Playlist => BaseItemKind::Playlist,
        };
        let Some(type_name) = item_kind.stored_type_name() else {
            return Ok(Vec::new());
        };
        let rows = repo::container_rows(&self.db, type_name).await?;
        let mut containers: Vec<CatalogContainer> = rows
            .into_iter()
            .filter_map(
                |(id, name, data, imported, owner, open_access, smart_list_id)| {
                    let id = Uuid::parse_str(&id).ok()?;
                    let (owner_user_id, open_access) = match kind {
                        ContainerKind::BoxSet => (None, false),
                        ContainerKind::Playlist if imported => (
                            owner.as_deref().and_then(|o| Uuid::parse_str(o).ok()),
                            open_access.unwrap_or(false),
                        ),
                        ContainerKind::Playlist => playlist_access_from_data(data.as_deref()),
                    };
                    Some(CatalogContainer {
                        id,
                        name: name.unwrap_or_default(),
                        smart_list_id,
                        owner_user_id,
                        open_access,
                        member_ids: Vec::new(),
                    })
                },
            )
            .collect();
        let ids: Vec<Uuid> = containers.iter().map(|c| c.id).collect();
        let mut members = repo::container_members(&self.db, &ids).await?;
        for container in &mut containers {
            let mut seen = HashSet::new();
            container.member_ids = members
                .remove(&container.id)
                .unwrap_or_default()
                .into_iter()
                .filter(|child| seen.insert(*child))
                .collect();
        }
        Ok(containers)
    }

    async fn alternate_versions(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<BaseItemEntity>>, ServiceError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        // The repository's batched `PrimaryVersionId` read, already pinned
        // by its own plan test.
        self.items.get_items_by_primary_version_batch(ids).await
    }
}

#[cfg(test)]
mod tests;
