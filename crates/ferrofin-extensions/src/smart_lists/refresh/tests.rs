// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The queue's reload of a list (`ProcessRefreshAsync`), and what the other
//! refresh tests share.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ferrofin_traits::error::ServiceError;
use uuid::Uuid;

use super::auto::ListRemover;
use super::queue::{Drain, QueueWorker, RefreshQueueItem};
use super::status::RefreshStatusService;
use super::{ListWorker, RefreshRuntime, Reloaded, reload};
use crate::smart_lists::collections::CollectionRefresher;
use crate::smart_lists::collections::tests::FakeCollections;
use crate::smart_lists::factory::tests::Harness;
use crate::smart_lists::model::{
    RefreshTriggerType, SmartCollectionDto, SmartListDto, SmartPlaylistDto,
};
use crate::smart_lists::playlists::tests::refresh::{FakeMedia, FakePlaylists};
use crate::smart_lists::service::RefreshOperation;
use crate::smart_lists::service::tests::FakePlugins;
use crate::smart_lists::store::{SmartListFileSystem, SmartListStore};

/// A queue worker that records what it ran, failing with `fail` when set.
#[derive(Default)]
pub(crate) struct RecordingWorker {
    pub(crate) seen: Mutex<Vec<RefreshQueueItem>>,
    pub(crate) fail: Option<String>,
}

impl RecordingWorker {
    pub(crate) fn ids(&self) -> Vec<String> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .map(|i| i.list_id.clone())
            .collect()
    }
}

#[async_trait]
impl QueueWorker for RecordingWorker {
    async fn process(
        &self,
        item: &RefreshQueueItem,
        _drain: &mut Drain,
        status: &Arc<RefreshStatusService>,
    ) -> Result<(), ServiceError> {
        status.update_progress(&item.list_id, 1, 2);
        self.seen.lock().expect("seen").push(item.clone());
        match &self.fail {
            Some(message) => Err(ServiceError::backend(message.clone())),
            None => Ok(()),
        }
    }
}

/// A list remover that records the lists it emptied and clears their
/// playlist and collection ids, as a successful delete does.
#[derive(Default)]
pub(crate) struct RecordingRemover {
    pub(crate) removed: Mutex<Vec<String>>,
}

#[async_trait]
impl ListRemover for RecordingRemover {
    async fn delete_all_for_users(&self, playlist: &mut SmartPlaylistDto) {
        playlist.jellyfin_playlist_id = None;
        for mapping in playlist.user_playlists.iter_mut().flatten() {
            mapping.jellyfin_playlist_id = None;
        }
        self.removed
            .lock()
            .expect("removed")
            .push(playlist.common.id.clone().unwrap_or_default());
    }

    async fn delete_collection(
        &self,
        collection: &mut SmartCollectionDto,
    ) -> Result<(), ServiceError> {
        collection.jellyfin_collection_id = None;
        self.removed
            .lock()
            .expect("removed")
            .push(collection.common.id.clone().unwrap_or_default());
        Ok(())
    }
}

/// A list store in its own folder.
pub(crate) fn temp_store() -> (Arc<SmartListStore>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SmartListStore::new(
        SmartListFileSystem::new(dir.path()).expect("store"),
    ));
    (store, dir)
}

/// The refresh services over `store` and the harness's catalog and user
/// data, with a recording worker and remover; nothing started.
pub(crate) fn runtime(
    h: &Harness,
    store: &Arc<SmartListStore>,
    enabled: bool,
) -> (RefreshRuntime, Arc<RecordingWorker>, Arc<RecordingRemover>) {
    let worker = Arc::new(RecordingWorker::default());
    let remover = Arc::new(RecordingRemover::default());
    let runtime = RefreshRuntime::new(
        store,
        Arc::clone(&worker) as _,
        Arc::clone(&remover) as _,
        Arc::clone(&h.catalog) as _,
        Arc::clone(&h.user_data) as _,
        Arc::new(FakePlugins { enabled }),
    );
    (runtime, worker, remover)
}

/// A saved playlist called `name`.
pub(crate) fn saved_playlist(store: &SmartListStore, name: &str) -> SmartPlaylistDto {
    let mut playlist = SmartPlaylistDto::new(name);
    playlist.common.id = Some(Uuid::new_v4().to_string());
    playlist.common.user_id = Some(Uuid::new_v4().simple().to_string());
    store.save_playlist(playlist).expect("save")
}

fn entry(list: SmartListDto) -> RefreshQueueItem {
    RefreshQueueItem::new(list, RefreshOperation::Refresh, RefreshTriggerType::Manual)
}

/// The stored list wins over the queued copy.
#[test]
fn the_stored_list_is_built_over_the_queued_copy() {
    let (store, _dir) = temp_store();
    let mut stored = saved_playlist(&store, "Stored");
    stored.common.name = "Renamed".to_owned();
    let stored = store.save_playlist(stored).expect("save");
    let mut queued = stored;
    queued.common.name = "Queued".to_owned();
    let item = entry(SmartListDto::Playlist(queued.clone()));
    match reload(&store, &item, queued, |id| store.get_playlist(id)) {
        Reloaded::Stored(p) => assert_eq!(p.common.name, "Renamed"),
        other => panic!("expected the stored list, got {other:?}"),
    }
}

/// A list deleted after it was queued is not resurrected.
#[test]
fn a_deleted_list_is_skipped() {
    let (store, _dir) = temp_store();
    let playlist = saved_playlist(&store, "Gone");
    let item = entry(SmartListDto::Playlist(playlist.clone()));
    store
        .delete(Uuid::parse_str(&item.list_id).expect("id"))
        .expect("delete");
    assert!(matches!(
        reload(&store, &item, playlist, |id| store.get_playlist(id)),
        Reloaded::Deleted
    ));
}

/// A list whose file cannot be read is built from the queued copy.
#[test]
fn an_unreadable_list_is_built_from_the_queued_copy() {
    let (store, _dir) = temp_store();
    let playlist = saved_playlist(&store, "Broken");
    let item = entry(SmartListDto::Playlist(playlist.clone()));
    let path = store
        .file_system()
        .file_path(&item.list_id)
        .expect("config path");
    std::fs::write(&path, "not json").expect("corrupt");
    match reload(&store, &item, playlist, |id| store.get_playlist(id)) {
        Reloaded::Queued(p) => assert_eq!(p.common.name, "Broken"),
        other => panic!("expected the queued copy, got {other:?}"),
    }
}

/// An id that is not a GUID is never reloaded.
#[test]
fn a_list_id_that_is_not_a_guid_uses_the_queued_copy() {
    let (store, _dir) = temp_store();
    let mut playlist = SmartPlaylistDto::new("Odd");
    playlist.common.id = Some("not-a-guid".to_owned());
    let item = entry(SmartListDto::Playlist(playlist.clone()));
    assert!(matches!(
        reload(&store, &item, playlist, |_| panic!("not reloaded")),
        Reloaded::Queued(_)
    ));
}

async fn worker_for(store: &Arc<SmartListStore>) -> (ListWorker, Harness) {
    let h = Harness::new().await;
    let playlists = Arc::new(FakePlaylists::default());
    let media = Arc::new(FakeMedia::default());
    let refresher = Arc::new(crate::smart_lists::playlists::PlaylistRefresher::new(
        Arc::clone(&playlists) as _,
        Arc::clone(&media) as _,
        Arc::clone(&h.users) as _,
        Arc::clone(&h.user_data) as _,
        Arc::new(FakePlugins { enabled: true }),
        Arc::clone(store),
        h.services.clone(),
        crate::smart_lists::prefilters::PrefilterContext::new(None),
    ));
    let collections = Arc::new(CollectionRefresher::new(
        Arc::new(FakeCollections::default()),
        playlists,
        media,
        Arc::clone(&h.users) as _,
        Arc::clone(&h.user_data) as _,
        Arc::new(FakePlugins { enabled: true }),
        Arc::clone(store),
        h.services.clone(),
        crate::smart_lists::prefilters::PrefilterContext::new(None),
    ));
    (
        ListWorker::new(Arc::clone(store), refresher, collections),
        h,
    )
}

/// A queued smart collection is refreshed from its stored copy (an owner
/// that is no user fails with the refresher's message), and a deleted one
/// is skipped.
#[tokio::test]
async fn a_queued_collection_is_refreshed_and_a_deleted_one_skipped() {
    let (store, _dir) = temp_store();
    let (worker, _h) = worker_for(&store).await;
    let mut collection = SmartCollectionDto::new("Box");
    collection.common.id = Some(Uuid::new_v4().to_string());
    let owner = Uuid::new_v4().simple().to_string();
    collection.common.user_id = Some(owner.clone());
    let collection = store.save_collection(collection).expect("save");
    let status = Arc::new(RefreshStatusService::new());
    let mut drain = Drain::detached();
    let item = entry(SmartListDto::Collection(collection.clone()));
    let error = worker
        .process(&item, &mut drain, &status)
        .await
        .expect_err("no such owner");
    assert!(
        error.to_string().contains(&format!(
            "Owner user {} not found for collection Box",
            Uuid::parse_str(&owner).expect("owner")
        )),
        "{error}"
    );

    store
        .delete(Uuid::parse_str(&item.list_id).expect("id"))
        .expect("delete");
    worker
        .process(&item, &mut drain, &status)
        .await
        .expect("a deleted collection is skipped");
}

/// A queued playlist that was deleted is skipped without refreshing.
#[tokio::test]
async fn a_deleted_playlist_is_not_refreshed() {
    let (store, _dir) = temp_store();
    let (worker, _h) = worker_for(&store).await;
    let playlist = saved_playlist(&store, "Gone");
    let item = entry(SmartListDto::Playlist(playlist));
    store
        .delete(Uuid::parse_str(&item.list_id).expect("id"))
        .expect("delete");
    worker
        .process(
            &item,
            &mut Drain::detached(),
            &Arc::new(RefreshStatusService::new()),
        )
        .await
        .expect("skipped");
}

/// An entry whose list is not of its type fails, as upstream's cast does.
#[tokio::test]
async fn an_entry_whose_list_is_not_its_type_fails() {
    let (store, _dir) = temp_store();
    let (worker, _h) = worker_for(&store).await;
    let mut item = entry(SmartListDto::Playlist(saved_playlist(&store, "Mixed")));
    item.list_type = crate::smart_lists::model::SmartListType::Collection;
    let error = worker
        .process(
            &item,
            &mut Drain::detached(),
            &Arc::new(RefreshStatusService::new()),
        )
        .await
        .expect_err("mismatch");
    assert!(error.to_string().contains("is not a Collection"), "{error}");
}
