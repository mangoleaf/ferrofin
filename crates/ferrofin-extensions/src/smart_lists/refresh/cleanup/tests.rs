// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Upstream ships no tests of `CleanupTask`; these follow its code.

use std::sync::Mutex;

use ferrofin_traits::smart_lists::{SmartPlaylistRecord, SmartPlaylistSave};

use super::super::tests::{saved_playlist, temp_store};
use super::*;
use crate::smart_lists::model::UserPlaylistMapping;
use crate::smart_lists::service::tests::FakePlugins;

/// The tethered containers, and the ones deleted.
#[derive(Default)]
struct FakeContainers {
    items: Mutex<Vec<TetheredContainer>>,
    deleted: Mutex<Vec<Uuid>>,
    fail: Option<Uuid>,
}

#[async_trait]
impl SmartPlaylistStore for FakeContainers {
    async fn smart_playlist(&self, _id: Uuid) -> Result<Option<SmartPlaylistRecord>, ServiceError> {
        Err(ServiceError::backend("not read by the cleanup task"))
    }
    async fn tethered_smart_playlists(
        &self,
        _smart_list_id: &str,
    ) -> Result<Vec<SmartPlaylistRecord>, ServiceError> {
        Err(ServiceError::backend("not read by the cleanup task"))
    }
    async fn create_smart_playlist(
        &self,
        _name: &str,
        _owner: Uuid,
        _open_access: bool,
    ) -> Result<Uuid, ServiceError> {
        Err(ServiceError::backend("not written by the cleanup task"))
    }
    async fn save_smart_playlist(&self, _save: &SmartPlaylistSave) -> Result<(), ServiceError> {
        Err(ServiceError::backend("not written by the cleanup task"))
    }
    async fn delete_smart_playlist(&self, _id: Uuid) -> Result<(), ServiceError> {
        Err(ServiceError::backend("not written by the cleanup task"))
    }
    async fn tethered_containers(&self) -> Result<Vec<TetheredContainer>, ServiceError> {
        Ok(self.items.lock().expect("items").clone())
    }
    async fn delete_tethered_container(&self, id: Uuid) -> Result<(), ServiceError> {
        if self.fail == Some(id) {
            return Err(ServiceError::backend("locked"));
        }
        self.items.lock().expect("items").retain(|i| i.id != id);
        self.deleted.lock().expect("deleted").push(id);
        Ok(())
    }
}

fn now() -> DateTime<Utc> {
    Utc::now()
}

fn tethered(
    kind: BaseItemKind,
    tether: &str,
    owner: Option<Uuid>,
    age_hours: i64,
) -> TetheredContainer {
    TetheredContainer {
        id: Uuid::new_v4(),
        kind,
        name: "Leftover".to_owned(),
        owner_user_id: owner,
        smart_list_id: tether.to_owned(),
        date_created: Some(now() - TimeDelta::hours(age_hours)),
    }
}

fn task(store: &Arc<SmartListStore>, containers: &Arc<FakeContainers>) -> CleanupTask {
    CleanupTask::new(
        Arc::clone(store),
        Arc::clone(containers) as _,
        Arc::new(FakePlugins { enabled: true }),
    )
}

/// A playlist list of one user, with that user's Jellyfin playlist id.
fn owned_playlist(
    store: &SmartListStore,
    owner: Uuid,
    jellyfin_playlist: Option<Uuid>,
) -> SmartPlaylistDto {
    let mut playlist = saved_playlist(store, "Mine");
    playlist.common.user_id = None;
    playlist.user_playlists = Some(vec![UserPlaylistMapping {
        user_id: owner.simple().to_string(),
        jellyfin_playlist_id: jellyfin_playlist.map(|i| i.to_string()),
    }]);
    store.save_playlist(playlist).expect("save")
}

/// A playlist is kept while its list is enabled and its owner one of the
/// list's users; a box set while its list is enabled.
#[test]
fn orphans_are_told_by_kind_and_owner() {
    let (store, _dir) = temp_store();
    let owner = Uuid::new_v4();
    let playlist = owned_playlist(&store, owner, None);
    let id = playlist.common.id.expect("id").to_uppercase();
    let mut collection = SmartCollectionDto::new("Box");
    collection.common.id = Some(Uuid::new_v4().to_string());
    let collection = store.save_collection(collection).expect("save");
    let read = store.read_all();
    let exemptions = build_tether_exemptions(&read.playlists, &read.collections);
    // The tether compares case-blind.
    assert!(!is_orphaned_tethered_item(
        &tethered(BaseItemKind::Playlist, &id, Some(owner), 100),
        &exemptions
    ));
    // Another user's leftover playlist of an enabled list goes.
    assert!(is_orphaned_tethered_item(
        &tethered(BaseItemKind::Playlist, &id, Some(Uuid::new_v4()), 100),
        &exemptions
    ));
    assert!(is_orphaned_tethered_item(
        &tethered(BaseItemKind::Playlist, &id, None, 100),
        &exemptions
    ));
    let collection_id = collection.common.id.expect("id");
    assert!(!is_orphaned_tethered_item(
        &tethered(BaseItemKind::BoxSet, &collection_id, None, 100),
        &exemptions
    ));
    // A box set tethered to a playlist list is not that list's.
    assert!(is_orphaned_tethered_item(
        &tethered(BaseItemKind::BoxSet, &id, None, 100),
        &exemptions
    ));
    assert!(!is_orphaned_tethered_item(
        &tethered(BaseItemKind::Playlist, "", None, 100),
        &exemptions
    ));
    assert!(!is_orphaned_tethered_item(
        &tethered(BaseItemKind::Movie, "gone", None, 100),
        &exemptions
    ));
}

/// A disabled list exempts nothing.
#[test]
fn a_disabled_list_exempts_nothing() {
    let (store, _dir) = temp_store();
    let owner = Uuid::new_v4();
    let mut playlist = owned_playlist(&store, owner, None);
    playlist.common.enabled = false;
    let playlist = store.save_playlist(playlist).expect("save");
    let read = store.read_all();
    let exemptions = build_tether_exemptions(&read.playlists, &read.collections);
    assert!(is_orphaned_tethered_item(
        &tethered(
            BaseItemKind::Playlist,
            &playlist.common.id.expect("id"),
            Some(owner),
            100
        ),
        &exemptions
    ));
}

/// The sweep deletes old orphans, leaves young ones and kept ones, and
/// clears the stored ids of what it deleted.
#[tokio::test]
async fn the_sweep_deletes_old_orphans_and_clears_their_ids() {
    let (store, _dir) = temp_store();
    let owner = Uuid::new_v4();
    let leftover = Uuid::new_v4();
    let kept = owned_playlist(&store, owner, Some(leftover));
    let list_id = kept.common.id.clone().expect("id");
    // The list's stored id names a playlist of a user no longer on it.
    let mut stale = tethered(BaseItemKind::Playlist, &list_id, Some(Uuid::new_v4()), 100);
    stale.id = leftover;
    let young = tethered(BaseItemKind::Playlist, "deleted-list", None, 1);
    let undated = TetheredContainer {
        date_created: None,
        ..tethered(BaseItemKind::BoxSet, "deleted-list", None, 0)
    };
    let mine = tethered(BaseItemKind::Playlist, &list_id, Some(owner), 100);
    let containers = Arc::new(FakeContainers {
        items: Mutex::new(vec![
            stale.clone(),
            young.clone(),
            undated.clone(),
            mine.clone(),
        ]),
        ..FakeContainers::default()
    });
    task(&store, &containers)
        .run(&TaskProgress::default(), now())
        .await
        .expect("run");
    let mut deleted = containers.deleted.lock().expect("deleted").clone();
    deleted.sort();
    let mut expected = vec![stale.id, undated.id];
    expected.sort();
    assert_eq!(deleted, expected);
    let stored = store
        .get_playlist(Uuid::parse_str(&list_id).expect("id"))
        .expect("stored");
    assert_eq!(
        stored.user_playlists.expect("mappings")[0].jellyfin_playlist_id,
        None
    );
}

/// A failed delete is logged and the rest go on; its id stays stored.
#[tokio::test]
async fn a_failed_delete_does_not_stop_the_sweep() {
    let (store, _dir) = temp_store();
    let first = tethered(BaseItemKind::Playlist, "gone", None, 100);
    let second = tethered(BaseItemKind::BoxSet, "gone", None, 100);
    let containers = Arc::new(FakeContainers {
        items: Mutex::new(vec![first.clone(), second.clone()]),
        fail: Some(first.id),
        ..FakeContainers::default()
    });
    task(&store, &containers)
        .run(&TaskProgress::default(), now())
        .await
        .expect("run");
    assert_eq!(
        *containers.deleted.lock().expect("deleted"),
        vec![second.id]
    );
}

/// A list file that cannot be read stops the sweep: it cannot be told from
/// a deleted list.
#[tokio::test]
async fn an_unreadable_list_stops_the_sweep() {
    let (store, _dir) = temp_store();
    let broken = saved_playlist(&store, "Broken");
    let path = store
        .file_system()
        .file_path(&broken.common.id.expect("id"))
        .expect("path");
    std::fs::write(path, "not json").expect("corrupt");
    let containers = Arc::new(FakeContainers {
        items: Mutex::new(vec![tethered(BaseItemKind::Playlist, "gone", None, 100)]),
        ..FakeContainers::default()
    });
    task(&store, &containers)
        .run(&TaskProgress::default(), now())
        .await
        .expect("run");
    assert!(containers.deleted.lock().expect("deleted").is_empty());
}

/// Folders without a `config.json` go; lists, `backups` and other folders
/// stay; the empty legacy `images` folder goes.
#[tokio::test]
async fn orphaned_folders_and_the_empty_images_folder_go() {
    let (store, _dir) = temp_store();
    let list = saved_playlist(&store, "Kept");
    let base = store.file_system().base_path().to_path_buf();
    let orphan = base.join(Uuid::new_v4().to_string());
    std::fs::create_dir_all(orphan.join("images")).expect("orphan");
    std::fs::create_dir_all(base.join("backups")).expect("backups");
    std::fs::create_dir_all(base.join("not-a-guid")).expect("other");
    std::fs::create_dir_all(base.join("images").join("old")).expect("images");
    std::fs::write(base.join("images").join("old").join("Thumbs.db"), b"").expect("thumbs");
    let containers = Arc::new(FakeContainers::default());
    task(&store, &containers)
        .run(&TaskProgress::default(), now())
        .await
        .expect("run");
    assert!(!orphan.exists());
    assert!(base.join("backups").exists());
    assert!(base.join("not-a-guid").exists());
    assert!(!base.join("images").exists());
    assert!(
        store
            .file_system()
            .file_path(&list.common.id.expect("id"))
            .is_some()
    );
}

/// A legacy `images` folder that still holds files stays.
#[tokio::test]
async fn a_non_empty_images_folder_stays() {
    let (store, _dir) = temp_store();
    let base = store.file_system().base_path().to_path_buf();
    std::fs::create_dir_all(base.join("images").join("empty")).expect("empty");
    std::fs::write(base.join("images").join("cover.jpg"), b"jpg").expect("cover");
    task(&store, &Arc::new(FakeContainers::default()))
        .run(&TaskProgress::default(), now())
        .await
        .expect("run");
    assert!(base.join("images").join("cover.jpg").exists());
    assert!(!base.join("images").join("empty").exists());
}

/// The task's identity and trigger are upstream's, and it does nothing
/// while the plugin is off.
#[tokio::test]
async fn the_task_is_weekly_and_gated_on_the_plugin() {
    let (store, _dir) = temp_store();
    let containers = Arc::new(FakeContainers {
        items: Mutex::new(vec![tethered(BaseItemKind::Playlist, "gone", None, 100)]),
        ..FakeContainers::default()
    });
    let task = CleanupTask::new(
        Arc::clone(&store),
        Arc::clone(&containers) as _,
        Arc::new(FakePlugins { enabled: false }),
    );
    assert_eq!(task.key(), "SmartListsCleanup");
    assert_eq!(task.name(), "SmartLists cleanup task");
    assert_eq!(task.category(), "SmartLists");
    let triggers = task.default_triggers();
    assert_eq!(triggers.len(), 1);
    assert_eq!(triggers[0].type_, TaskTriggerInfoType::WeeklyTrigger);
    assert_eq!(triggers[0].day_of_week, Some(DayOfWeek::Sunday));
    assert_eq!(triggers[0].time_of_day_ticks, Some(4 * TICKS_PER_HOUR));
    task.execute(&TaskProgress::default()).await.expect("run");
    assert!(containers.deleted.lock().expect("deleted").is_empty());
}
