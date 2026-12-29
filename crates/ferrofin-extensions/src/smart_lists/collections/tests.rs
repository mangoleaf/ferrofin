// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `CollectionService` and the queue's collection part over the real
//! catalog, users and list store of an in-memory database, with the box set
//! writes and the pool read faked: what each path writes is what the fake
//! store records.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::DisabledPluginManager;
use ferrofin_traits::smart_lists::{
    ProviderIdChange, SmartCollectionRecord, SmartCollectionSave, SmartCollectionStore,
    SmartPlaylistRecord, SmartPlaylistSave, SmartPlaylistStore, TetheredContainer,
};
use uuid::Uuid;

use super::{CollectionRefresher, DISPLAY_ORDER, collection_aggregate};
use crate::smart_lists::factory::tests::{Harness, row};
use crate::smart_lists::model::{
    Expression, ExpressionSet, OrderDto, SmartCollectionDto, SortOption, SortOrder,
};
use crate::smart_lists::playlists::tests::refresh::FakeMedia;
use crate::smart_lists::prefilters::PrefilterContext;
use crate::smart_lists::store::{SmartListFileSystem, SmartListStore};

/// One box set of the fake store, with the last save it took.
#[derive(Debug, Clone)]
pub(crate) struct FakeCollection {
    pub(crate) record: SmartCollectionRecord,
    pub(crate) items: Vec<Uuid>,
    pub(crate) last_save: Option<SmartCollectionSave>,
}

/// The box set writes, recorded. As a [`SmartPlaylistStore`] it only
/// deletes (`delete_tethered_container`); the rest is never called.
#[derive(Default)]
pub(crate) struct FakeCollections {
    collections: Mutex<HashMap<Uuid, FakeCollection>>,
    created: Mutex<Vec<Uuid>>,
    deleted: Mutex<Vec<Uuid>>,
    /// Creates that cannot be read back afterwards.
    pub(crate) lose_created: bool,
}

impl FakeCollections {
    pub(crate) fn insert(&self, name: &str, tether: Option<&str>, locked: bool) -> Uuid {
        let id = Uuid::new_v4();
        self.collections.lock().expect("collections").insert(
            id,
            FakeCollection {
                record: SmartCollectionRecord {
                    id,
                    name: name.to_owned(),
                    is_locked: locked,
                    smart_list_id: tether.map(str::to_owned),
                },
                items: Vec::new(),
                last_save: None,
            },
        );
        id
    }

    pub(crate) fn get(&self, id: Uuid) -> Option<FakeCollection> {
        self.collections
            .lock()
            .expect("collections")
            .get(&id)
            .cloned()
    }

    pub(crate) fn created(&self) -> Vec<Uuid> {
        self.created.lock().expect("created").clone()
    }

    pub(crate) fn deleted(&self) -> Vec<Uuid> {
        self.deleted.lock().expect("deleted").clone()
    }
}

#[async_trait]
impl SmartCollectionStore for FakeCollections {
    async fn smart_collection(
        &self,
        id: Uuid,
    ) -> Result<Option<SmartCollectionRecord>, ServiceError> {
        Ok(self.get(id).map(|c| c.record))
    }

    async fn tethered_smart_collections(
        &self,
        smart_list_id: &str,
    ) -> Result<Vec<SmartCollectionRecord>, ServiceError> {
        let mut found: Vec<SmartCollectionRecord> = self
            .collections
            .lock()
            .expect("collections")
            .values()
            .map(|c| c.record.clone())
            .filter(|r| {
                r.smart_list_id
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(smart_list_id))
            })
            .collect();
        found.sort_by_key(|r| r.id);
        Ok(found)
    }

    async fn create_smart_collection(
        &self,
        name: &str,
        items: &[Uuid],
        smart_list_id: Option<&str>,
    ) -> Result<Uuid, ServiceError> {
        let id = self.insert(name, smart_list_id, true);
        if self.lose_created {
            self.collections.lock().expect("collections").remove(&id);
        } else if let Some(c) = self.collections.lock().expect("collections").get_mut(&id) {
            c.items = items.to_vec();
        }
        self.created.lock().expect("created").push(id);
        Ok(id)
    }

    async fn save_smart_collection(&self, save: &SmartCollectionSave) -> Result<(), ServiceError> {
        let mut collections = self.collections.lock().expect("collections");
        let c = collections
            .get_mut(&save.id)
            .ok_or_else(|| ServiceError::not_found("box set"))?;
        if let Some(name) = &save.name {
            c.record.name.clone_from(name);
        }
        if let Some(locked) = save.is_locked {
            c.record.is_locked = locked;
        }
        match &save.smart_list_id {
            ProviderIdChange::Keep => {}
            ProviderIdChange::Set(id) => c.record.smart_list_id = Some(id.clone()),
            ProviderIdChange::Remove => c.record.smart_list_id = None,
        }
        if let Some(items) = &save.items {
            c.items.clone_from(items);
        }
        c.last_save = Some(save.clone());
        Ok(())
    }
}

#[async_trait]
impl SmartPlaylistStore for FakeCollections {
    async fn smart_playlist(&self, _id: Uuid) -> Result<Option<SmartPlaylistRecord>, ServiceError> {
        Ok(None)
    }

    async fn tethered_smart_playlists(
        &self,
        _smart_list_id: &str,
    ) -> Result<Vec<SmartPlaylistRecord>, ServiceError> {
        Ok(Vec::new())
    }

    async fn create_smart_playlist(
        &self,
        _name: &str,
        _owner: Uuid,
        _open_access: bool,
    ) -> Result<Uuid, ServiceError> {
        Err(ServiceError::backend("not a playlist store"))
    }

    async fn save_smart_playlist(&self, _save: &SmartPlaylistSave) -> Result<(), ServiceError> {
        Err(ServiceError::backend("not a playlist store"))
    }

    async fn delete_smart_playlist(&self, id: Uuid) -> Result<(), ServiceError> {
        self.delete_tethered_container(id).await
    }

    async fn tethered_containers(&self) -> Result<Vec<TetheredContainer>, ServiceError> {
        Ok(Vec::new())
    }

    async fn delete_tethered_container(&self, id: Uuid) -> Result<(), ServiceError> {
        self.collections.lock().expect("collections").remove(&id);
        self.deleted.lock().expect("deleted").push(id);
        Ok(())
    }
}

/// The refresher over the harness, the fakes and a list store in a
/// temporary directory.
struct Fixture {
    h: Harness,
    owner: Uuid,
    collections: Arc<FakeCollections>,
    media: Arc<FakeMedia>,
    store: Arc<SmartListStore>,
    refresher: CollectionRefresher,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        Self::with(FakeCollections::default()).await
    }

    async fn with(collections: FakeCollections) -> Self {
        let h = Harness::new().await;
        let owner = h.user("ana").await;
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(SmartListStore::new(
            SmartListFileSystem::new(dir.path()).expect("store"),
        ));
        let collections = Arc::new(collections);
        let media = Arc::new(FakeMedia::default());
        let refresher = CollectionRefresher::new(
            Arc::clone(&collections) as _,
            Arc::clone(&collections) as _,
            Arc::clone(&media) as _,
            Arc::clone(&h.users) as _,
            Arc::clone(&h.user_data) as _,
            Arc::new(DisabledPluginManager),
            Arc::clone(&store),
            h.services.clone(),
            PrefilterContext::new(None),
        );
        Self {
            h,
            owner,
            collections,
            media,
            store,
            refresher,
            _dir: dir,
        }
    }

    /// A movie named `name` with `genres`, `studios` and `minutes` of
    /// runtime, in the pool.
    async fn movie(&self, name: &str, genres: &str, studios: &str, minutes: i64) -> Uuid {
        let id = Uuid::new_v4();
        self.h
            .save(BaseItemEntity {
                sort_name: Some(name.to_lowercase()),
                genres: Some(genres.to_owned()),
                studios: Some(studios.to_owned()),
                run_time_ticks: Some(minutes * 600_000_000),
                ..row(id, BaseItemKind::Movie, name)
            })
            .await;
        self.media
            .0
            .lock()
            .expect("media")
            .push((id, BaseItemKind::Movie));
        id
    }

    /// A saved movie collection named `name` matching `genre`, sorted by
    /// name, owned by the fixture's user.
    fn list(&self, name: &str, genre: &str) -> SmartCollectionDto {
        let mut dto = SmartCollectionDto::new(name);
        dto.common.id = Some(Uuid::new_v4().to_string());
        dto.common.user_id = Some(self.owner.simple().to_string());
        dto.common.media_types = vec!["Movie".to_owned()];
        dto.common.expression_sets = Some(vec![ExpressionSet::of(vec![Expression::new(
            "Genres", "Contains", genre,
        )])]);
        dto.common.order = Some(OrderDto {
            name: None,
            sort_options: Some(vec![SortOption {
                sort_by: "Name".to_owned(),
                sort_order: SortOrder::Ascending,
                group_by_field: None,
                within_group_order: None,
                air_block_window_days: None,
            }]),
        });
        self.store.save_collection(dto).expect("save list")
    }

    /// The list as stored.
    fn stored(&self, dto: &SmartCollectionDto) -> SmartCollectionDto {
        let id = Uuid::parse_str(dto.common.id.as_deref().expect("id")).expect("guid");
        self.store.get_collection(id).expect("stored list")
    }

    /// The stored box set id of the list.
    fn box_set(&self, dto: &SmartCollectionDto) -> Option<Uuid> {
        self.stored(dto)
            .jellyfin_collection_id
            .and_then(|id| Uuid::parse_str(&id).ok())
    }
}

fn entity(genres: Option<&str>, studios: Option<&str>, ticks: i64, folder: bool) -> BaseItemEntity {
    BaseItemEntity {
        genres: genres.map(str::to_owned),
        studios: studios.map(str::to_owned),
        run_time_ticks: Some(ticks),
        is_folder: folder,
        ..BaseItemEntity::default()
    }
}

/// The aggregate: the non-folder runtime, and the genres and studios each
/// once case-blind (first spelling), sorted case-blind.
#[test]
fn the_aggregate_sums_runtime_and_sorts_distinct_genres_and_studios() {
    let (ticks, genres, studios) = collection_aggregate(&[
        entity(Some("drama|Action"), Some("Zeta"), 10, false),
        entity(Some("Drama|comedy"), Some("alpha|ZETA"), 20, false),
        entity(Some("Western"), None, 1000, true),
        entity(None, Some(""), 5, false),
    ]);
    assert_eq!(ticks, 35);
    assert_eq!(genres, vec!["Action", "comedy", "drama", "Western"]);
    assert_eq!(studios, vec!["alpha", "Zeta"]);
}

/// A first refresh creates the locked, tethered box set with the matches
/// in order, then finalizes it in one save: the aggregate, no Tmdb id,
/// `DisplayOrder`, re-rating and the custom metadata. The list stores the
/// box set id, its count, runtime and refresh time.
#[tokio::test]
async fn a_first_refresh_creates_the_box_set_and_stores_its_id() {
    let fx = Fixture::new().await;
    let b = fx.movie("B Drama", "Drama", "Zeta", 30).await;
    let a = fx.movie("A Drama", "drama|Crime", "alpha", 60).await;
    fx.movie("C Comedy", "Comedy", "Beta", 90).await;
    let mut dto = fx.list("Dramas", "Drama");
    dto.common.sort_title = Some("  ".to_owned());
    dto.common.overview = Some("Sad films".to_owned());
    dto.common.tags = Some(vec!["one".to_owned()]);
    let dto = fx.store.save_collection(dto).expect("save");

    fx.refresher.refresh(dto.clone()).await.expect("refresh");

    let created = fx.collections.created();
    assert_eq!(created.len(), 1);
    let box_set = fx.collections.get(created[0]).expect("created");
    assert_eq!(box_set.record.name, "Dramas [Smart]");
    assert!(box_set.record.is_locked);
    assert_eq!(box_set.record.smart_list_id, dto.common.id);
    assert_eq!(box_set.items, vec![a, b]);
    let save = box_set.last_save.expect("finalized");
    assert_eq!(save.name, None, "already the formatted name");
    assert_eq!(save.is_locked, None, "already locked");
    assert_eq!(save.smart_list_id, ProviderIdChange::Keep);
    assert!(save.remove_tmdb_id);
    assert!(save.rerate);
    assert_eq!(save.display_order.as_deref(), Some(DISPLAY_ORDER));
    assert_eq!(save.run_time_ticks, Some(90 * 600_000_000));
    assert_eq!(
        save.genres,
        Some(vec!["Crime".to_owned(), "drama".to_owned()])
    );
    assert_eq!(
        save.studios,
        Some(vec!["alpha".to_owned(), "Zeta".to_owned()])
    );
    let custom = save.custom.expect("custom");
    assert_eq!(custom.sort_title, None);
    assert_eq!(custom.overview.as_deref(), Some("Sad films"));
    let stored = fx.stored(&dto);
    assert_eq!(fx.box_set(&dto), Some(created[0]));
    assert_eq!(
        stored.jellyfin_collection_id,
        Some(created[0].simple().to_string())
    );
    assert_eq!(stored.common.item_count, Some(2));
    assert_eq!(stored.common.total_runtime_minutes, Some(90.0));
    assert!(stored.common.last_refreshed.is_some());
}

/// A later refresh updates the stored box set: the new name, the new
/// matches, the tether stamped and the lock set on one made before them.
#[tokio::test]
async fn a_later_refresh_updates_the_stored_box_set() {
    let fx = Fixture::new().await;
    let a = fx.movie("A Drama", "Drama", "", 10).await;
    let b = fx.movie("B Drama", "Drama", "", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    let old = fx.collections.insert("Old name", None, false);
    dto.jellyfin_collection_id = Some(old.to_string());
    dto.common.name = "Best Dramas".to_owned();
    let dto = fx.store.save_collection(dto).expect("save");

    fx.refresher.refresh(dto.clone()).await.expect("refresh");

    assert_eq!(fx.collections.created(), Vec::<Uuid>::new());
    let box_set = fx.collections.get(old).expect("kept");
    assert_eq!(box_set.record.name, "Best Dramas [Smart]");
    assert!(box_set.record.is_locked);
    assert_eq!(box_set.record.smart_list_id, dto.common.id);
    assert_eq!(box_set.items, vec![a, b]);
    assert_eq!(fx.box_set(&dto), Some(old));
}

/// A stale stored id finds the box set by its tether; the other box sets
/// tethered to the list are deleted as orphans.
#[tokio::test]
async fn a_stale_id_is_recovered_and_orphans_are_deleted() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", "", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    let list = dto.common.id.clone().expect("id");
    let first = fx.collections.insert("Dramas [Smart]", Some(&list), true);
    let second = fx
        .collections
        .insert("Dramas [Smart]", Some(&list.to_uppercase()), true);
    let (kept, orphan) = if first < second {
        (first, second)
    } else {
        (second, first)
    };
    dto.jellyfin_collection_id = Some(Uuid::new_v4().simple().to_string());
    let dto = fx.store.save_collection(dto).expect("save");

    fx.refresher.refresh(dto.clone()).await.expect("refresh");

    assert_eq!(fx.collections.created(), Vec::<Uuid>::new());
    assert_eq!(fx.box_set(&dto), Some(kept));
    assert_eq!(fx.collections.deleted(), vec![orphan]);
    assert!(fx.collections.get(kept).is_some());
}

/// Below its minimum, the box set is deleted and its id cleared; with no
/// box set the id is cleared all the same.
#[tokio::test]
async fn below_its_minimum_the_box_set_is_hidden() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", "", 10).await;
    let dto = fx.list("Dramas", "Drama");
    fx.refresher.refresh(dto.clone()).await.expect("first");
    let id = fx.box_set(&dto).expect("created");

    let mut strict = fx.stored(&dto);
    strict.common.min_items = Some(2);
    fx.refresher.refresh(strict.clone()).await.expect("hidden");
    assert_eq!(fx.collections.deleted(), vec![id]);
    assert_eq!(fx.box_set(&dto), None);
    assert!(fx.stored(&dto).common.last_refreshed.is_some());

    fx.refresher
        .refresh(fx.stored(&dto))
        .await
        .expect("still hidden");
    assert_eq!(fx.collections.deleted(), vec![id]);
    assert_eq!(fx.collections.created(), vec![id]);
}

/// A disabled collection is left alone.
#[tokio::test]
async fn a_disabled_collection_is_not_refreshed() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", "", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    dto.common.enabled = false;
    let dto = fx.store.save_collection(dto).expect("save");
    fx.refresher.refresh(dto.clone()).await.expect("skipped");
    assert_eq!(fx.collections.created(), Vec::<Uuid>::new());
    assert!(fx.stored(&dto).common.last_refreshed.is_some());
}

/// A create that cannot be read back fails the refresh, saving nothing.
#[tokio::test]
async fn a_lost_create_fails_the_refresh() {
    let fx = Fixture::with(FakeCollections {
        lose_created: true,
        ..FakeCollections::default()
    })
    .await;
    fx.movie("A Drama", "Drama", "", 10).await;
    let dto = fx.list("Dramas", "Drama");
    let error = fx.refresher.refresh(dto.clone()).await.expect_err("lost");
    assert!(
        error.to_string().contains(
            "Collection refresh failed: Failed to create collection 'Dramas' - the collection could not be retrieved after creation"
        ),
        "{error}"
    );
    assert_eq!(fx.box_set(&dto), None);
    assert!(fx.stored(&dto).common.last_refreshed.is_none());
}

/// A rule naming an external list leaves the collection unchanged.
#[tokio::test]
async fn an_external_list_rule_leaves_the_collection_unchanged() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", "", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    dto.common.expression_sets = Some(vec![ExpressionSet::of(vec![Expression::new(
        "ExternalList",
        "IsIn",
        "https://www.imdb.com/list/ls000000001/",
    )])]);
    let dto = fx.store.save_collection(dto).expect("save");
    let error = fx.refresher.refresh(dto).await.expect_err("unchanged");
    assert!(error.to_string().contains("was left unchanged"), "{error}");
    assert_eq!(fx.collections.created(), Vec::<Uuid>::new());
}

/// A `SimilarTo` rule, which is not scored yet, leaves the collection
/// unchanged rather than writing what the group's other rules match alone.
#[tokio::test]
async fn a_similar_to_rule_leaves_the_collection_unchanged() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", "", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    dto.common.expression_sets = Some(vec![ExpressionSet::of(vec![
        Expression::new("Genres", "Contains", "Drama"),
        Expression::new("SimilarTo", "Equal", "Some Film"),
    ])]);
    let dto = fx.store.save_collection(dto).expect("save");
    let error = fx.refresher.refresh(dto).await.expect_err("unchanged");
    assert!(error.to_string().contains("was left unchanged"), "{error}");
    assert_eq!(fx.collections.created(), Vec::<Uuid>::new());
}

/// An owner that is no GUID, or no user, and a list without media types
/// are refused.
#[tokio::test]
async fn a_collection_without_a_valid_owner_or_media_type_is_refused() {
    let fx = Fixture::new().await;
    let mut dto = fx.list("Box", "Drama");
    dto.common.user_id = Some("nobody".to_owned());
    let error = fx.refresher.refresh(dto.clone()).await.expect_err("owner");
    assert_eq!(
        error.to_string(),
        ServiceError::invalid_input("Invalid owner user ID for collection Box").to_string()
    );
    let gone = Uuid::new_v4();
    dto.common.user_id = Some(gone.simple().to_string());
    let error = fx.refresher.refresh(dto.clone()).await.expect_err("gone");
    assert!(
        error
            .to_string()
            .contains(&format!("Owner user {gone} not found for collection Box")),
        "{error}"
    );
    dto.common.user_id = Some(fx.owner.simple().to_string());
    dto.common.media_types.clear();
    fx.refresher.refresh(dto).await.expect_err("no media types");
    assert_eq!(fx.collections.created(), Vec::<Uuid>::new());
}

/// A delete removes the box set and clears the id; one already gone only
/// clears it, and no id is a no-op.
#[tokio::test]
async fn a_delete_removes_the_box_set() {
    let fx = Fixture::new().await;
    let mut dto = fx.list("Box", "Drama");
    fx.refresher.delete(&mut dto).await.expect("no id");
    let id = fx.collections.insert("Box [Smart]", None, true);
    dto.jellyfin_collection_id = Some(id.to_string());
    fx.refresher.disable(&mut dto).await.expect("delete");
    assert_eq!(fx.collections.deleted(), vec![id]);
    assert_eq!(dto.jellyfin_collection_id, None);
    dto.jellyfin_collection_id = Some(id.to_string());
    fx.refresher.delete(&mut dto).await.expect("gone");
    assert_eq!(dto.jellyfin_collection_id, None);
    assert_eq!(fx.collections.deleted(), vec![id]);
}

/// Keeping a collection hands its box set back unlocked and untethered,
/// renamed when it carries the formatted name; other box sets tethered to
/// the list are untethered too, and one tethered to another list is left.
#[tokio::test]
async fn keeping_a_collection_untethers_its_box_sets() {
    let fx = Fixture::new().await;
    let mut dto = fx.list("Box", "Drama");
    let list = dto.common.id.clone().expect("id");
    let own = fx.collections.insert("Box [Smart]", Some(&list), true);
    let stray = fx.collections.insert("Renamed by hand", Some(&list), true);
    let other = fx.collections.insert("Other [Smart]", Some("other"), true);
    dto.jellyfin_collection_id = Some(own.to_string());

    fx.refresher.remove_smart_suffix(&dto).await.expect("keep");

    let own = fx.collections.get(own).expect("own");
    assert_eq!(own.record.name, "Box");
    assert!(!own.record.is_locked);
    assert_eq!(own.record.smart_list_id, None);
    let stray = fx.collections.get(stray).expect("stray");
    assert_eq!(stray.record.name, "Renamed by hand");
    assert_eq!(stray.record.smart_list_id, None);
    assert!(!stray.record.is_locked);

    dto.jellyfin_collection_id = Some(other.to_string());
    fx.refresher.remove_smart_suffix(&dto).await.expect("skip");
    let other = fx.collections.get(other).expect("other");
    assert_eq!(other.record.smart_list_id.as_deref(), Some("other"));
    assert!(other.record.is_locked);
}

/// Deleting the smart list deletes or keeps the box set, then the list.
#[tokio::test]
async fn deleting_the_smart_list_removes_it_from_the_store() {
    let fx = Fixture::new().await;
    for delete_jellyfin_list in [true, false] {
        let mut dto = fx.list("Box", "Drama");
        let list = dto.common.id.clone().expect("id");
        let box_set = fx.collections.insert("Box [Smart]", Some(&list), true);
        dto.jellyfin_collection_id = Some(box_set.to_string());
        let id = Uuid::parse_str(&list).expect("id");
        fx.refresher
            .delete_smart_list(id, &mut dto, delete_jellyfin_list)
            .await
            .expect("delete");
        assert!(fx.store.get_collection(id).is_none());
        assert_eq!(fx.collections.get(box_set).is_none(), delete_jellyfin_list);
    }
}
