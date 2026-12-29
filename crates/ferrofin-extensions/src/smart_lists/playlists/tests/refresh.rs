// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The refresh flow (`PlaylistService`'s refresh, create, update, delete
//! and keep paths, and the refresh queue's per-user loop) over the real
//! catalog, users and list store of an in-memory database, with the
//! playlist writes and the pool read faked: what each path writes is what
//! the fake store records.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::{BaseItemKind, MediaType};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::DisabledPluginManager;
use ferrofin_traits::smart_lists::{
    ProviderIdChange, SmartPlaylistRecord, SmartPlaylistSave, SmartPlaylistStore, TetheredContainer,
};
use uuid::Uuid;

use super::super::{
    PlaylistMediaSource, PlaylistRefresher, SmartPlaylistWriter, UserMedia, UserMediaQuery,
    normalize_uuid,
};
use crate::smart_lists::factory::tests::{Harness, row};
use crate::smart_lists::model::{
    BumperConfigDto, Expression, ExpressionSet, OrderDto, SmartPlaylistDto, SortOption, SortOrder,
    UserPlaylistMapping,
};
use crate::smart_lists::prefilters::PrefilterContext;
use crate::smart_lists::refresh::ListWorker;
use crate::smart_lists::refresh::queue::RefreshQueue;
use crate::smart_lists::refresh::status::RefreshStatusService;
use crate::smart_lists::service::{PlaylistWriter, RefreshOperation};
use crate::smart_lists::store::{SmartListFileSystem, SmartListStore};

/// One playlist of the fake store.
#[derive(Debug, Clone)]
struct FakePlaylist {
    record: SmartPlaylistRecord,
    items: Vec<Uuid>,
    media_type: Option<MediaType>,
    run_time_ticks: Option<i64>,
    genres: Option<Vec<String>>,
}

/// The playlist writes, recorded.
#[derive(Default)]
pub(crate) struct FakePlaylists {
    playlists: Mutex<HashMap<Uuid, FakePlaylist>>,
    created: Mutex<Vec<Uuid>>,
    deleted: Mutex<Vec<Uuid>>,
}

impl FakePlaylists {
    fn insert(&self, owner: Uuid, name: &str, tether: Option<&str>) -> Uuid {
        let id = Uuid::new_v4();
        self.playlists.lock().expect("playlists").insert(
            id,
            FakePlaylist {
                record: SmartPlaylistRecord {
                    id,
                    name: name.to_owned(),
                    owner_user_id: Some(owner),
                    open_access: false,
                    smart_list_id: tether.map(str::to_owned),
                    is_locked: false,
                    locked_fields: Vec::new(),
                },
                items: Vec::new(),
                media_type: None,
                run_time_ticks: None,
                genres: None,
            },
        );
        id
    }

    fn get(&self, id: Uuid) -> Option<FakePlaylist> {
        self.playlists.lock().expect("playlists").get(&id).cloned()
    }

    fn all(&self) -> Vec<FakePlaylist> {
        self.playlists
            .lock()
            .expect("playlists")
            .values()
            .cloned()
            .collect()
    }

    fn created(&self) -> Vec<Uuid> {
        self.created.lock().expect("created").clone()
    }

    fn deleted(&self) -> Vec<Uuid> {
        self.deleted.lock().expect("deleted").clone()
    }
}

#[async_trait]
impl SmartPlaylistStore for FakePlaylists {
    async fn smart_playlist(&self, id: Uuid) -> Result<Option<SmartPlaylistRecord>, ServiceError> {
        Ok(self.get(id).map(|p| p.record))
    }

    async fn tethered_smart_playlists(
        &self,
        smart_list_id: &str,
    ) -> Result<Vec<SmartPlaylistRecord>, ServiceError> {
        let mut found: Vec<SmartPlaylistRecord> = self
            .all()
            .into_iter()
            .map(|p| p.record)
            .filter(|r| {
                r.smart_list_id
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(smart_list_id))
            })
            .collect();
        found.sort_by_key(|r| r.id);
        Ok(found)
    }

    async fn create_smart_playlist(
        &self,
        name: &str,
        owner: Uuid,
        open_access: bool,
    ) -> Result<Uuid, ServiceError> {
        let id = self.insert(owner, name, None);
        if let Some(p) = self.playlists.lock().expect("playlists").get_mut(&id) {
            p.record.open_access = open_access;
        }
        self.created.lock().expect("created").push(id);
        Ok(id)
    }

    async fn save_smart_playlist(&self, save: &SmartPlaylistSave) -> Result<(), ServiceError> {
        let mut playlists = self.playlists.lock().expect("playlists");
        let p = playlists
            .get_mut(&save.id)
            .ok_or_else(|| ServiceError::not_found("playlist"))?;
        if let Some(name) = &save.name {
            p.record.name.clone_from(name);
        }
        if let Some(owner) = save.owner_user_id {
            p.record.owner_user_id = Some(owner);
        }
        if let Some(open) = save.open_access {
            p.record.open_access = open;
        }
        match &save.smart_list_id {
            ProviderIdChange::Keep => {}
            ProviderIdChange::Set(id) => p.record.smart_list_id = Some(id.clone()),
            ProviderIdChange::Remove => p.record.smart_list_id = None,
        }
        if let Some(items) = &save.items {
            p.items.clone_from(items);
        }
        if save.media_type.is_some() {
            p.media_type = save.media_type;
        }
        if save.run_time_ticks.is_some() {
            p.run_time_ticks = save.run_time_ticks;
        }
        if save.genres.is_some() {
            p.genres.clone_from(&save.genres);
        }
        Ok(())
    }

    async fn delete_smart_playlist(&self, id: Uuid) -> Result<(), ServiceError> {
        self.delete_tethered_container(id).await
    }

    async fn tethered_containers(&self) -> Result<Vec<TetheredContainer>, ServiceError> {
        let mut found: Vec<TetheredContainer> = self
            .all()
            .into_iter()
            .filter_map(|p| {
                Some(TetheredContainer {
                    id: p.record.id,
                    kind: BaseItemKind::Playlist,
                    name: p.record.name,
                    owner_user_id: p.record.owner_user_id,
                    smart_list_id: p.record.smart_list_id?,
                    date_created: None,
                })
            })
            .collect();
        found.sort_by_key(|c| c.id);
        Ok(found)
    }

    async fn delete_tethered_container(&self, id: Uuid) -> Result<(), ServiceError> {
        self.playlists.lock().expect("playlists").remove(&id);
        self.deleted.lock().expect("deleted").push(id);
        Ok(())
    }
}

/// The pool: every saved item of the query's kinds, in saved order.
#[derive(Default)]
pub(crate) struct FakeMedia(pub(crate) Mutex<Vec<(Uuid, BaseItemKind)>>);

#[async_trait]
impl PlaylistMediaSource for FakeMedia {
    async fn user_media(
        &self,
        _user: &Arc<UserEntity>,
        query: &UserMediaQuery,
    ) -> Result<UserMedia, ServiceError> {
        Ok(UserMedia {
            ids: self
                .0
                .lock()
                .expect("media")
                .iter()
                .filter(|(_, kind)| query.kinds.contains(kind))
                .map(|(id, _)| *id)
                .collect(),
            extra_owner_series: Vec::new(),
        })
    }
}

/// The refresher over the harness, the fakes and a list store in a
/// temporary directory.
struct Fixture {
    h: Harness,
    user: Uuid,
    playlists: Arc<FakePlaylists>,
    media: Arc<FakeMedia>,
    store: Arc<SmartListStore>,
    refresher: Arc<PlaylistRefresher>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let h = Harness::new().await;
        let user = h.user("ana").await;
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(SmartListStore::new(
            SmartListFileSystem::new(dir.path()).expect("store"),
        ));
        let playlists = Arc::new(FakePlaylists::default());
        let media = Arc::new(FakeMedia::default());
        let refresher = Arc::new(PlaylistRefresher::new(
            Arc::clone(&playlists) as _,
            Arc::clone(&media) as _,
            Arc::clone(&h.users) as _,
            Arc::clone(&h.user_data) as _,
            Arc::new(DisabledPluginManager),
            Arc::clone(&store),
            h.services.clone(),
            PrefilterContext::new(None),
        ));
        Self {
            h,
            user,
            playlists,
            media,
            store,
            refresher,
            _dir: dir,
        }
    }

    /// A movie named `name` with `genres` and `minutes` of runtime, in the
    /// pool.
    async fn movie(&self, name: &str, genres: &str, minutes: i64) -> Uuid {
        let id = Uuid::new_v4();
        self.h
            .save(BaseItemEntity {
                sort_name: Some(name.to_lowercase()),
                genres: Some(genres.to_owned()),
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

    /// A saved movie list named `name` matching `genre`, sorted by name,
    /// mapped to the fixture's user.
    fn list(&self, name: &str, genre: &str) -> SmartPlaylistDto {
        let mut dto = SmartPlaylistDto::new(name);
        dto.common.id = Some(Uuid::new_v4().to_string());
        dto.common.media_types = vec!["Movie".to_owned()];
        dto.common.expression_sets = Some(vec![genre_set(genre)]);
        dto.common.order = Some(by_name());
        dto.user_playlists = Some(vec![UserPlaylistMapping {
            user_id: normalize_uuid(self.user),
            jellyfin_playlist_id: None,
        }]);
        self.store.save_playlist(dto).expect("save list")
    }

    /// The list as stored.
    fn stored(&self, dto: &SmartPlaylistDto) -> SmartPlaylistDto {
        let id = Uuid::parse_str(dto.common.id.as_deref().expect("id")).expect("guid");
        self.store.get_playlist(id).expect("stored list")
    }

    /// The user's Jellyfin playlist id in the stored list.
    fn mapped(&self, dto: &SmartPlaylistDto) -> Option<Uuid> {
        self.stored(dto)
            .user_playlists
            .and_then(|m| m.into_iter().next())
            .and_then(|m| m.jellyfin_playlist_id)
            .and_then(|id| Uuid::parse_str(&id).ok())
    }
}

fn genre_set(genre: &str) -> ExpressionSet {
    ExpressionSet::of(vec![Expression::new("Genres", "Contains", genre)])
}

fn by_name() -> OrderDto {
    OrderDto {
        name: None,
        sort_options: Some(vec![SortOption {
            sort_by: "Name".to_owned(),
            sort_order: SortOrder::Ascending,
            group_by_field: None,
            within_group_order: None,
            air_block_window_days: None,
        }]),
    }
}

/// A first refresh creates the user's playlist: the formatted name, the
/// matches in order, the tether, the media type and the aggregate runtime
/// and genres; the list stores the playlist id, its count, runtime and
/// refresh time.
#[tokio::test]
async fn a_first_refresh_creates_the_playlist_and_stores_its_id() {
    let fx = Fixture::new().await;
    let b = fx.movie("B Drama", "Drama", 30).await;
    let a = fx.movie("A Drama", "Drama|Crime", 60).await;
    fx.movie("C Comedy", "Comedy", 90).await;
    let dto = fx.list("Dramas", "Drama");

    fx.refresher.refresh(dto.clone()).await.expect("refresh");

    let created = fx.playlists.created();
    assert_eq!(created.len(), 1);
    let playlist = fx.playlists.get(created[0]).expect("created");
    assert_eq!(playlist.record.name, "Dramas [Smart]");
    assert_eq!(playlist.record.owner_user_id, Some(fx.user));
    assert_eq!(playlist.record.smart_list_id, dto.common.id);
    assert_eq!(playlist.items, vec![a, b]);
    assert_eq!(playlist.media_type, Some(MediaType::Video));
    assert_eq!(playlist.run_time_ticks, Some(90 * 600_000_000));
    assert_eq!(
        playlist.genres,
        Some(vec!["Drama".to_owned(), "Crime".to_owned()])
    );
    let stored = fx.stored(&dto);
    assert_eq!(fx.mapped(&dto), Some(created[0]));
    assert_eq!(stored.common.item_count, Some(2));
    assert_eq!(stored.common.total_runtime_minutes, Some(90.0));
    assert!(stored.common.last_refreshed.is_some());
}

/// A later refresh updates the playlist it stored: the new name and the
/// new matches, no second playlist.
#[tokio::test]
async fn a_later_refresh_updates_the_stored_playlist() {
    let fx = Fixture::new().await;
    let a = fx.movie("A Drama", "Drama", 10).await;
    let dto = fx.list("Dramas", "Drama");
    fx.refresher.refresh(dto.clone()).await.expect("first");
    let id = fx.mapped(&dto).expect("mapped");

    let b = fx.movie("B Drama", "Drama", 10).await;
    let mut renamed = fx.stored(&dto);
    renamed.common.name = "Best Dramas".to_owned();
    fx.refresher.refresh(renamed).await.expect("second");

    assert_eq!(fx.playlists.created(), vec![id]);
    let playlist = fx.playlists.get(id).expect("kept");
    assert_eq!(playlist.record.name, "Best Dramas [Smart]");
    assert_eq!(playlist.items, vec![a, b]);
    assert_eq!(fx.mapped(&dto), Some(id));
}

/// Below its minimum, the playlist is deleted and its id cleared; a
/// refresh with enough items makes a new one.
#[tokio::test]
async fn below_its_minimum_the_playlist_is_hidden() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", 10).await;
    let dto = fx.list("Dramas", "Drama");
    fx.refresher.refresh(dto.clone()).await.expect("first");
    let id = fx.mapped(&dto).expect("mapped");

    let mut strict = fx.stored(&dto);
    strict.common.min_items = Some(2);
    fx.refresher.refresh(strict).await.expect("hidden");
    assert_eq!(fx.playlists.deleted(), vec![id]);
    assert_eq!(fx.mapped(&dto), None);
    assert_eq!(fx.playlists.created().len(), 1);

    fx.movie("B Drama", "Drama", 10).await;
    fx.refresher.refresh(fx.stored(&dto)).await.expect("back");
    let created = fx.playlists.created();
    assert_eq!(created.len(), 2);
    assert_eq!(fx.mapped(&dto), Some(created[1]));
}

/// A stale stored id finds the user's playlist by its tether, updates it
/// and stores its id again; no playlist is created.
#[tokio::test]
async fn a_stale_id_is_recovered_by_the_tether() {
    let fx = Fixture::new().await;
    let a = fx.movie("A Drama", "Drama", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    let list_id = dto.common.id.clone().expect("id");
    let tethered = fx
        .playlists
        .insert(fx.user, "Dramas [Smart]", Some(&list_id.to_uppercase()));
    if let Some(mapping) = dto.user_playlists.as_mut().and_then(|m| m.first_mut()) {
        mapping.jellyfin_playlist_id = Some(Uuid::new_v4().simple().to_string());
    }
    let dto = fx.store.save_playlist(dto).expect("save");

    fx.refresher.refresh(dto.clone()).await.expect("refresh");

    assert_eq!(fx.playlists.created(), Vec::<Uuid>::new());
    assert_eq!(fx.playlists.get(tethered).expect("kept").items, vec![a]);
    assert_eq!(fx.mapped(&dto), Some(tethered));
}

/// The user's other playlists tethered to the list are deleted; another
/// user's is not.
#[tokio::test]
async fn the_users_orphaned_duplicates_are_deleted() {
    let fx = Fixture::new().await;
    let other = fx.h.user("ben").await;
    fx.movie("A Drama", "Drama", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    let list_id = dto.common.id.clone().expect("id");
    let canonical = fx
        .playlists
        .insert(fx.user, "Dramas [Smart]", Some(&list_id));
    let orphan = fx
        .playlists
        .insert(fx.user, "Dramas [Smart]", Some(&list_id));
    let others = fx.playlists.insert(other, "Dramas [Smart]", Some(&list_id));
    if let Some(mapping) = dto.user_playlists.as_mut().and_then(|m| m.first_mut()) {
        mapping.jellyfin_playlist_id = Some(canonical.simple().to_string());
    }
    let dto = fx.store.save_playlist(dto).expect("save");

    fx.refresher.refresh(dto).await.expect("refresh");

    assert_eq!(fx.playlists.deleted(), vec![orphan]);
    assert!(fx.playlists.get(canonical).is_some());
    assert!(fx.playlists.get(others).is_some());
}

/// A disabled list is not written.
#[tokio::test]
async fn a_disabled_list_writes_nothing() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    dto.common.enabled = false;
    fx.refresher.refresh(dto).await.expect("refresh");
    assert_eq!(fx.playlists.created(), Vec::<Uuid>::new());
}

/// Disabling deletes every user's playlist and clears the ids; keeping
/// hands each back untethered under the list's own name.
#[tokio::test]
async fn disable_deletes_and_remove_suffix_keeps() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", 10).await;
    let dto = fx.list("Dramas", "Drama");
    fx.refresher.refresh(dto.clone()).await.expect("refresh");
    let id = fx.mapped(&dto).expect("mapped");

    let mut kept = fx.stored(&dto);
    fx.refresher
        .remove_smart_suffix_from_all(&kept)
        .await
        .expect("keep");
    let playlist = fx.playlists.get(id).expect("kept");
    assert_eq!(playlist.record.name, "Dramas");
    assert_eq!(playlist.record.smart_list_id, None);

    fx.refresher.disable(&mut kept).await;
    assert_eq!(fx.playlists.deleted(), vec![id]);
    assert_eq!(
        kept.user_playlists
            .as_deref()
            .and_then(|m| m.first())
            .and_then(|m| m.jellyfin_playlist_id.clone()),
        None
    );
}

/// The writer the admin routes use clears the deleted playlists' ids on the
/// list it is handed, which the disable routes then save
/// (`DeleteAllJellyfinPlaylistsForUsersAsync` changes its argument).
#[tokio::test]
async fn the_writer_clears_the_deleted_playlists_ids_on_the_list() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", 10).await;
    let dto = fx.list("Dramas", "Drama");
    fx.refresher.refresh(dto.clone()).await.expect("refresh");
    let id = fx.mapped(&dto).expect("mapped");
    let queue = Arc::new(RefreshQueue::new(
        Arc::new(RefreshStatusService::new()),
        Arc::new(ListWorker::new(
            Arc::clone(&fx.store),
            Arc::clone(&fx.refresher),
            Arc::new(crate::smart_lists::collections::CollectionRefresher::new(
                Arc::new(crate::smart_lists::collections::tests::FakeCollections::default()),
                Arc::clone(&fx.playlists) as _,
                Arc::clone(&fx.media) as _,
                Arc::clone(&fx.h.users) as _,
                Arc::clone(&fx.h.user_data) as _,
                Arc::new(DisabledPluginManager),
                Arc::clone(&fx.store),
                fx.h.services.clone(),
                PrefilterContext::new(None),
            )),
        )),
    ));
    let writer = SmartPlaylistWriter::new(Arc::clone(&fx.refresher), queue);

    let mut stored = fx.stored(&dto);
    writer
        .delete_all_jellyfin_playlists_for_users(&mut stored)
        .await
        .expect("deleted");
    assert_eq!(fx.playlists.deleted(), vec![id]);
    assert_eq!(stored.jellyfin_playlist_id, None);
    assert_eq!(
        stored
            .user_playlists
            .as_deref()
            .and_then(|m| m.first())
            .and_then(|m| m.jellyfin_playlist_id.clone()),
        None
    );
}

/// A `SimilarTo` rule, which is not scored yet, leaves the playlist
/// unchanged rather than writing what the group's other rules match alone.
#[tokio::test]
async fn a_similar_to_rule_leaves_the_playlist_unchanged() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", 10).await;
    let mut dto = fx.list("Dramas", "Drama");
    dto.common.expression_sets = Some(vec![ExpressionSet::of(vec![
        Expression::new("Genres", "Contains", "Drama"),
        Expression::new("SimilarTo", "Equal", "Some Film"),
    ])]);
    let dto = fx.store.save_playlist(dto).expect("save");
    let error = fx
        .refresher
        .refresh(dto.clone())
        .await
        .expect_err("unchanged");
    assert!(error.to_string().contains("was left unchanged"), "{error}");
    assert_eq!(fx.mapped(&dto), None);
    assert_eq!(fx.playlists.created(), Vec::<Uuid>::new());
}

/// A playlist renamed by hand keeps its name when it is kept.
#[tokio::test]
async fn remove_suffix_leaves_a_hand_made_name() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", 10).await;
    let dto = fx.list("Dramas", "Drama");
    fx.refresher.refresh(dto.clone()).await.expect("refresh");
    let id = fx.mapped(&dto).expect("mapped");
    fx.playlists
        .save_smart_playlist(&SmartPlaylistSave {
            id,
            name: Some("My dramas".to_owned()),
            ..SmartPlaylistSave::default()
        })
        .await
        .expect("rename");
    fx.refresher
        .remove_smart_suffix_from_all(&fx.stored(&dto))
        .await
        .expect("keep");
    let playlist = fx.playlists.get(id).expect("kept");
    assert_eq!(playlist.record.name, "My dramas");
    assert_eq!(playlist.record.smart_list_id, None);
}

/// Deleting the list with its playlists deletes them and the list file.
#[tokio::test]
async fn delete_smart_list_deletes_the_playlists_and_the_list() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", 10).await;
    let dto = fx.list("Dramas", "Drama");
    fx.refresher.refresh(dto.clone()).await.expect("refresh");
    let id = fx.mapped(&dto).expect("mapped");
    let guid = Uuid::parse_str(dto.common.id.as_deref().expect("id")).expect("guid");
    let mut stored = fx.stored(&dto);
    fx.refresher
        .delete_smart_list(guid, &mut stored, true)
        .await
        .expect("delete");
    assert_eq!(fx.playlists.deleted(), vec![id]);
    assert!(fx.store.get_playlist(guid).is_none());
}

/// Bumpers end to end: the bumper rules make a pool of their own, main
/// items never become bumpers, and a break follows every main item but the
/// last.
#[tokio::test]
async fn bumpers_are_woven_between_the_main_items() {
    let fx = Fixture::new().await;
    let a = fx.movie("A Drama", "Drama", 10).await;
    let b = fx.movie("B Drama", "Drama", 10).await;
    let c = fx.movie("C Drama", "Drama", 10).await;
    let bumper = fx.movie("Z Bumper", "Bumper", 1).await;
    let mut dto = fx.list("Dramas", "Drama");
    dto.bumpers = Some(BumperConfigDto {
        expression_sets: Some(vec![ExpressionSet::of(vec![Expression::new(
            "Name", "Contains", "Bumper",
        )])]),
        media_types: Some(vec!["Movie".to_owned()]),
        bumper_order: "Name".to_owned(),
        interval: 1,
        break_size: 1,
        alternate_rule_groups: false,
    });
    let dto = fx.store.save_playlist(dto).expect("save");

    fx.refresher.refresh(dto.clone()).await.expect("refresh");

    let id = fx.mapped(&dto).expect("mapped");
    assert_eq!(
        fx.playlists.get(id).expect("created").items,
        vec![a, bumper, b, bumper, c]
    );
    assert_eq!(fx.stored(&dto).common.item_count, Some(5));
}

/// A refresh enqueued through the writer runs on a task of its own.
#[tokio::test]
async fn the_writer_refreshes_on_a_task() {
    let fx = Fixture::new().await;
    fx.movie("A Drama", "Drama", 10).await;
    let dto = fx.list("Dramas", "Drama");
    let queue = Arc::new(RefreshQueue::new(
        Arc::new(RefreshStatusService::new()),
        Arc::new(ListWorker::new(
            Arc::clone(&fx.store),
            Arc::clone(&fx.refresher),
            Arc::new(crate::smart_lists::collections::CollectionRefresher::new(
                Arc::new(crate::smart_lists::collections::tests::FakeCollections::default()),
                Arc::clone(&fx.playlists) as _,
                Arc::clone(&fx.media) as _,
                Arc::clone(&fx.h.users) as _,
                Arc::clone(&fx.h.user_data) as _,
                Arc::new(DisabledPluginManager),
                Arc::clone(&fx.store),
                fx.h.services.clone(),
                PrefilterContext::new(None),
            )),
        )),
    ));
    queue.start().expect("queue");
    let writer = SmartPlaylistWriter::new(Arc::clone(&fx.refresher), Arc::clone(&queue));
    writer
        .enqueue_refresh(dto.clone(), RefreshOperation::Create)
        .expect("enqueue");
    for _ in 0..200 {
        if fx.mapped(&dto).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(fx.mapped(&dto), fx.playlists.created().first().copied());
    assert!(fx.mapped(&dto).is_some());
}

/// A list naming no valid user is refused.
#[tokio::test]
async fn a_list_without_a_user_is_refused() {
    let fx = Fixture::new().await;
    let mut dto = SmartPlaylistDto::new("Nobody");
    dto.common.id = Some(Uuid::new_v4().to_string());
    dto.common.media_types = vec!["Movie".to_owned()];
    let error = fx.refresher.refresh(dto).await.expect_err("no user");
    assert!(
        error
            .to_string()
            .contains("Invalid user ID for playlist Nobody"),
        "{error}"
    );
}
