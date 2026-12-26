//! A playlist or box set changed while it is refreshed (gl-2287).
//!
//! A refresh reads the container's `playlist.xml` or `collection.xml` and
//! merges it over the stored container. A change that lands between two steps
//! of that refresh, or whose own file is not written yet, must not be undone
//! by what the file said before it: a user whose share was taken away would
//! have their access back.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::configuration::{
    LibraryOptions, MediaPathInfo, MetadataPluginSummary, TypeOptions,
};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::ImageType;
use ferrofin_model::entities_media::PlaylistUserPermissions;
use ferrofin_model::playlists::{
    PlaylistCreationRequest, PlaylistUpdateRequest, PlaylistUserUpdateRequest,
};
use ferrofin_providers::container_xml::{self, ContainerXmlSaver, local_file};
use ferrofin_providers::local_xml::LocalContainerXml;
use ferrofin_providers::{LocalProviderManager, TmdbClient};
use ferrofin_traits::collections::{CollectionManager as _, PlaylistManager as _};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, SelfWriteSlot, VirtualFolderManager};
use ferrofin_traits::persistence::{ItemPersistenceService as _, LinkedChildrenService as _};
use ferrofin_traits::providers::{
    ItemUpdateType, MetadataRefreshMode, MetadataRefreshOptions, ProviderManager, RefreshPriority,
};
use futures_util::FutureExt as _;
use rstest::rstest;
use uuid::Uuid;

use super::container_scan_tests::Stop;
use super::{
    FerrofinCollectionManager, FerrofinPlaylistManager, LINKED_CHILD_MANUAL, item_data,
    read_entries,
};
use crate::app_paths::FerrofinServerApplicationPaths;
use crate::configuration_manager::FerrofinServerConfigurationManager;
use crate::item_persistence_service::FerrofinItemPersistenceService;
use crate::item_type_lookup::stored_type_name;
use crate::linked_children_service::FerrofinLinkedChildrenService;
use crate::people_repository::FerrofinPeopleRepository;
use crate::test_support::{
    fetch_item, item_repository_over, library_manager_over, seed_item, seed_named_user, test_db,
};
use crate::virtual_folder_manager::FerrofinVirtualFolderManager;

/// Long enough for a step that nothing holds back to finish.
pub(super) const UNHINDERED: Duration = Duration::from_millis(500);
/// Bounds every wait: a lock taken twice would hang otherwise.
const HUNG: Duration = Duration::from_secs(30);

pub(super) const OWNER: Uuid = Uuid::from_u128(0xA0);
/// Shares the playlist, with the right to edit, before each change.
pub(super) const FRIEND: Uuid = Uuid::from_u128(0xF1);
pub(super) const GUEST: Uuid = Uuid::from_u128(0xF2);
const TRACKS: [Uuid; 3] = [
    Uuid::from_u128(0xB1),
    Uuid::from_u128(0xB2),
    Uuid::from_u128(0xB3),
];

/// "Scan for new and updated files": a changed file replaces what is stored.
pub(super) fn default_refresh() -> MetadataRefreshOptions {
    MetadataRefreshOptions::default()
}

/// "Search for missing metadata": the file is read whether or not it changed,
/// and joined with what is stored.
pub(super) fn full_refresh() -> MetadataRefreshOptions {
    MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    }
}

/// The options of the media library: whether it saves into its folders, and
/// no downloaders, so a box set's refresh asks nobody over the network.
pub(super) fn media_library(root: &Path, saves: bool) -> LibraryOptions {
    LibraryOptions {
        path_infos: vec![MediaPathInfo {
            path: root.join("media").to_string_lossy().into_owned(),
        }],
        save_local_metadata: saves,
        type_options: vec![TypeOptions {
            type_: Some("BoxSet".to_owned()),
            ..TypeOptions::default()
        }],
        ..LibraryOptions::default()
    }
}

/// The real provider manager with the real XML saver over one database.
pub(super) struct Lab {
    pub(super) db: Database,
    pub(super) root: tempfile::TempDir,
    pub(super) persistence: Arc<FerrofinItemPersistenceService>,
    links: Arc<FerrofinLinkedChildrenService>,
    pub(super) providers: Arc<LocalProviderManager>,
    pub(super) folders: Arc<dyn VirtualFolderManager>,
    /// The saver `providers` writes the files with.
    pub(super) saver: Arc<ContainerXmlSaver>,
    /// Told of each file before it is written.
    pub(super) writes: Arc<SelfWriteSlot>,
}

impl Lab {
    pub(super) async fn new() -> Self {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("tempdir");
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let links = Arc::new(FerrofinLinkedChildrenService::new(db.clone()));
        let items = item_repository_over(db.clone());
        // A library that saves into its folders, for a container outside the
        // data directory.
        let folders: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(root.path().join("default"))
                .with_item_store(persistence.clone()),
        );
        std::fs::create_dir_all(root.path().join("media")).expect("media");
        folders
            .add_virtual_folder("Media", None, &media_library(root.path(), true))
            .await
            .expect("library");
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            root.path(),
            root.path().join("log"),
            root.path().join("config"),
            root.path().join("cache"),
            root.path().join("web"),
        ));
        let configuration = Arc::new(
            FerrofinServerConfigurationManager::load(paths)
                .await
                .expect("configuration"),
        );
        let writes = Arc::new(SelfWriteSlot::default());
        let saver = ContainerXmlSaver::new(
            Arc::clone(&items),
            persistence.clone(),
            Arc::new(FerrofinPeopleRepository::new(db.clone())),
            links.clone(),
            Arc::clone(&folders),
            configuration,
        );
        let saver = Arc::new(saver.with_self_writes(writes.clone()));
        let providers = Arc::new(
            LocalProviderManager::new(Vec::new())
                .with_container_xml(saver.clone())
                .with_image_store(persistence.clone(), root.path().join("metadata"))
                .with_remote_images(Arc::new(TmdbClient::new()), items)
                .with_virtual_folders(Arc::clone(&folders)),
        );
        super::tests::provision_root_folder(&db, &super::tests::test_paths_in(root.path())).await;
        for (id, name) in [(OWNER, "owner"), (FRIEND, "friend"), (GUEST, "guest")] {
            seed_named_user(&db, id, name).await;
        }
        for track in TRACKS {
            seed_item(&db, track, BaseItemKind::Audio).await;
            let mut row = fetch_item(&db, track).await;
            row.path = Some(format!("/music/{track}.flac"));
            persistence
                .save_items(&[row])
                .await
                .expect("a track's path");
        }
        Self {
            db,
            root,
            persistence,
            links,
            providers,
            folders,
            saver,
            writes,
        }
    }

    pub(super) fn playlists(&self, providers: Arc<dyn ProviderManager>) -> FerrofinPlaylistManager {
        self.playlists_over(library_manager_over(self.db.clone()), providers)
    }

    pub(super) fn playlists_over(
        &self,
        library: Arc<dyn LibraryManager>,
        providers: Arc<dyn ProviderManager>,
    ) -> FerrofinPlaylistManager {
        FerrofinPlaylistManager::new(
            self.db.clone(),
            library,
            item_repository_over(self.db.clone()),
            super::tests::test_paths_in(self.root.path()),
        )
        .with_item_persistence(self.persistence.clone())
        .with_providers(providers)
    }

    fn collections(&self, providers: Arc<dyn ProviderManager>) -> FerrofinCollectionManager {
        FerrofinCollectionManager::new(
            self.db.clone(),
            library_manager_over(self.db.clone()),
            self.links.clone(),
            super::tests::test_paths_in(self.root.path()),
        )
        .with_providers(providers)
    }

    /// `Mix`, open to everybody and shared with [`FRIEND`], its file written.
    pub(super) async fn playlist(&self) -> Uuid {
        let created = self
            .playlists(self.providers.clone())
            .create_playlist(&PlaylistCreationRequest {
                name: Some("Mix".to_owned()),
                user_id: OWNER,
                public: Some(true),
                users: vec![PlaylistUserPermissions::new(FRIEND, true)],
                ..PlaylistCreationRequest::default()
            })
            .await
            .expect("create");
        Uuid::parse_str(&created.id).expect("uuid")
    }

    /// Moves the container `row` into the media library, where its members
    /// come from its file too, links the first two [`TRACKS`] and writes the
    /// file.
    async fn in_the_library(&self, mut row: BaseItemEntity, folder: &str) -> Uuid {
        let id = Uuid::parse_str(&row.id).expect("uuid");
        let path = self.root.path().join("media").join(folder);
        std::fs::create_dir_all(&path).expect("folder");
        row.path = Some(path.to_string_lossy().into_owned());
        self.persistence.save_items(&[row]).await.expect("move");
        for track in &TRACKS[..2] {
            self.links
                .upsert_linked_child(id, *track, LINKED_CHILD_MANUAL)
                .await
                .expect("link");
        }
        self.providers
            .update_to_repository(id, ItemUpdateType::MetadataEdit)
            .await
            .expect("write");
        id
    }

    /// A playlist or a box set [`in_the_library`](Self::in_the_library).
    pub(super) async fn container_in_the_library(&self, kind: BaseItemKind) -> Uuid {
        if kind == BaseItemKind::Playlist {
            let id = self.playlist().await;
            return self
                .in_the_library(self.row(id).await, "Mix [playlist]")
                .await;
        }
        let set = BaseItemEntity {
            id: guid_to_db(Uuid::from_u128(0xC0)),
            type_: stored_type_name(BaseItemKind::BoxSet)
                .expect("type")
                .to_owned(),
            name: Some("Set".to_owned()),
            is_folder: true,
            ..BaseItemEntity::default()
        };
        self.in_the_library(set, "Set [boxset]").await
    }

    pub(super) async fn row(&self, id: Uuid) -> BaseItemEntity {
        fetch_item(&self.db, id).await
    }

    /// The container's file as it is, `with` applied, and dated after the
    /// container's last save, so the next refresh reads it: what a user's
    /// edit does, or a file written moments before that save's stamp.
    pub(super) async fn file_is_newer(&self, id: Uuid, with: impl FnOnce(String) -> String) {
        let path = self.file(id).await;
        let text = with(std::fs::read_to_string(&path).expect("read"));
        std::fs::write(&path, text).expect("write");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open")
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .expect("date");
    }

    pub(super) async fn file(&self, id: Uuid) -> PathBuf {
        local_file(&self.row(id).await).await.expect("a file").path
    }

    pub(super) async fn state(&self, id: Uuid) -> State {
        let name = self.row(id).await.name.expect("name");
        let mut conn = self.db.pool().acquire().await.expect("connection");
        let permissions = item_data::playlist_permissions_in(&mut conn, id)
            .await
            .expect("read")
            .expect("permissions");
        State {
            name,
            owner: permissions.owner.expect("owner"),
            open: permissions.open_access,
            shares: permissions
                .shares
                .iter()
                .map(|share| (share.user_id, share.can_edit))
                .collect(),
        }
    }

    /// What the playlist's file says ([`State`]; it never names open access).
    pub(super) async fn file_state(&self, id: Uuid) -> State {
        let file = self.read_file(id).await;
        State {
            name: file.item.item.name.expect("name"),
            owner: file.owner_user_id.expect("owner"),
            open: self.state(id).await.open,
            shares: file
                .shares
                .iter()
                .map(|share| (share.user_id, share.can_edit))
                .collect(),
        }
    }

    /// The [`TRACKS`] the container's file names, in its order.
    async fn file_members(&self, id: Uuid) -> Vec<Uuid> {
        let file = self.read_file(id).await;
        file.children
            .iter()
            .map(|child| {
                let path = child.path.as_deref().expect("path");
                *TRACKS
                    .iter()
                    .find(|track| path == format!("/music/{track}.flac"))
                    .expect("a track")
            })
            .collect()
    }

    pub(super) async fn read_file(&self, id: Uuid) -> LocalContainerXml {
        let kind = BaseItemKind::from_stored_type_name(&self.row(id).await.type_).expect("kind");
        container_xml::read(&self.file(id).await, kind, &[])
            .await
            .expect("a file that reads")
    }

    async fn members(&self, id: Uuid) -> Vec<Uuid> {
        read_entries(self.db.pool(), &guid_to_db(id))
            .await
            .expect("read")
            .iter()
            .map(|(child, _)| Uuid::parse_str(child).expect("uuid"))
            .collect()
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct State {
    pub(super) name: String,
    owner: Uuid,
    open: bool,
    pub(super) shares: Vec<(Uuid, bool)>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Change {
    Grant,
    Revoke,
    /// Open access switched off.
    Close,
    Rename,
    /// The owner's account is deleted: the first editor inherits.
    HandOver,
}

impl Change {
    pub(super) async fn make(
        self,
        manager: &FerrofinPlaylistManager,
        id: Uuid,
    ) -> Result<(), ServiceError> {
        let update = PlaylistUpdateRequest {
            id,
            user_id: OWNER,
            ..PlaylistUpdateRequest::default()
        };
        match self {
            Self::Grant => {
                manager
                    .add_user_to_shares(&PlaylistUserUpdateRequest {
                        id,
                        user_id: GUEST,
                        can_edit: Some(false),
                    })
                    .await
            }
            Self::Revoke => {
                let share = PlaylistUserPermissions::new(FRIEND, true);
                manager.remove_user_from_shares(id, FRIEND, &share).await
            }
            Self::Close => {
                manager
                    .update_playlist(&PlaylistUpdateRequest {
                        public: Some(false),
                        ..update
                    })
                    .await
            }
            Self::Rename => {
                manager
                    .update_playlist(&PlaylistUpdateRequest {
                        name: Some("Renamed".to_owned()),
                        ..update
                    })
                    .await
            }
            Self::HandOver => manager.remove_playlists(OWNER).await,
        }
    }

    /// The playlist once the change is made.
    pub(super) fn outcome(self) -> State {
        let before = State {
            name: "Mix".to_owned(),
            owner: OWNER,
            open: true,
            shares: vec![(FRIEND, true)],
        };
        match self {
            Self::Grant => State {
                shares: vec![(FRIEND, true), (GUEST, false)],
                ..before
            },
            Self::Revoke => State {
                shares: Vec::new(),
                ..before
            },
            Self::Close => State {
                open: false,
                ..before
            },
            Self::Rename => State {
                name: "Renamed".to_owned(),
                ..before
            },
            Self::HandOver => State {
                owner: FRIEND,
                shares: Vec::new(),
                ..before
            },
        }
    }
}

/// The refresh has checked that nobody changed the playlist and has saved its
/// row; it is about to replace the shares with the file's. The entry lock,
/// which it takes for that, holds it there. Open access is not in the file and
/// the name is saved by then, so those two were never lost here.
#[rstest]
#[case::grant(Change::Grant)]
#[case::revoke(Change::Revoke)]
#[case::close(Change::Close)]
#[case::rename(Change::Rename)]
#[case::hand_over(Change::HandOver)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_during_the_merge_of_the_file_stays(#[case] change: Change) {
    let lab = Lab::new().await;
    let id = lab.playlist().await;
    lab.file_is_newer(id, |xml| {
        xml.replacen("<Item>", "<Item>\n  <Overview>read</Overview>", 1)
    })
    .await;

    let edits = lab.persistence.playlist_entry_edits();
    let held = edits.lock().await;
    let refresh = tokio::spawn({
        let providers = Arc::clone(&lab.providers);
        async move { providers.refresh_full_item(id, &default_refresh()).await }
    });
    bounded(async {
        while lab.row(id).await.overview.as_deref() != Some("read") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    let manager = lab.playlists(lab.providers.clone());
    let changed = change.make(&manager, id);
    tokio::pin!(changed);
    let early = tokio::time::timeout(UNHINDERED, &mut changed).await;
    drop(held);
    let changed = match early {
        Ok(changed) => changed,
        Err(_) => bounded(changed).await,
    };
    changed.expect("change");
    bounded(refresh).await.expect("join").expect("refresh");

    assert_eq!(lab.state(id).await, change.outcome());
}

/// The real provider manager, with a whole refresh of the container run after
/// a change was committed and before its file is written.
pub(super) struct RefreshBeforeSave {
    real: Arc<LocalProviderManager>,
    options: MetadataRefreshOptions,
    /// Where a library scan or a change of the container stops; no refresh
    /// runs then.
    pub(super) stop: Option<Stop>,
    /// The refreshes that had to wait for the change.
    waiting: Mutex<Vec<tokio::task::JoinHandle<Result<(), ServiceError>>>>,
}

impl RefreshBeforeSave {
    fn new(lab: &Lab, options: MetadataRefreshOptions) -> Arc<Self> {
        Self::with_stop(lab, options, None)
    }

    pub(super) fn with_stop(
        lab: &Lab,
        options: MetadataRefreshOptions,
        stop: Option<Stop>,
    ) -> Arc<Self> {
        Arc::new(Self {
            real: Arc::clone(&lab.providers),
            options,
            stop,
            waiting: Mutex::default(),
        })
    }

    async fn settle(&self) {
        let waiting = std::mem::take(&mut *self.waiting.lock().expect("lock"));
        for refresh in waiting {
            bounded(refresh).await.expect("join").expect("refresh");
        }
    }
}

#[async_trait::async_trait]
impl ProviderManager for RefreshBeforeSave {
    async fn update_to_repository(
        &self,
        item_id: Uuid,
        update_type: ItemUpdateType,
    ) -> Result<(), ServiceError> {
        if let Some(stop) = &self.stop {
            stop.reached(item_id).await;
            return self.real.update_to_repository(item_id, update_type).await;
        }
        // While the change holds the item, the refresh waits to save.
        let held = self
            .real
            .lock_item_metadata(item_id)
            .now_or_never()
            .is_none();
        let refresh = tokio::spawn({
            let (real, options) = (Arc::clone(&self.real), self.options.clone());
            async move { real.refresh_full_item(item_id, &options).await }
        });
        if held {
            self.waiting.lock().expect("lock").push(refresh);
        } else {
            bounded(refresh).await.expect("join")?;
        }
        self.real.update_to_repository(item_id, update_type).await
    }
    async fn lock_item_metadata(&self, item_id: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
        if let Some(stop) = &self.stop {
            stop.reached(item_id).await;
        }
        self.real.lock_item_metadata(item_id).await
    }
    /// Run at once: a queued refresh is over when the change returns.
    async fn queue_refresh(
        &self,
        item_id: Uuid,
        options: &MetadataRefreshOptions,
        _priority: RefreshPriority,
    ) -> Result<(), ServiceError> {
        self.settle().await;
        self.real.refresh_full_item(item_id, options).await
    }
    async fn refresh_full_item(
        &self,
        _item_id: Uuid,
        _options: &MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        unreachable!("not on these paths")
    }
    async fn refresh_single_item(
        &self,
        _item_id: Uuid,
        _options: &MetadataRefreshOptions,
    ) -> Result<ItemUpdateType, ServiceError> {
        unreachable!("not on these paths")
    }
    async fn save_image_from_url(
        &self,
        _item_id: Uuid,
        _url: &str,
        _image_type: ImageType,
        _image_index: Option<i32>,
    ) -> Result<(), ServiceError> {
        unreachable!("not on these paths")
    }
    async fn save_image(
        &self,
        _item_id: Uuid,
        _content: &[u8],
        _mime_type: &str,
        _image_type: ImageType,
        _image_index: Option<i32>,
    ) -> Result<(), ServiceError> {
        unreachable!("not on these paths")
    }
    async fn get_available_remote_images(
        &self,
        _item_id: Uuid,
        _query: &ferrofin_model::providers::RemoteImageQuery,
    ) -> Result<Vec<ferrofin_model::providers::RemoteImageInfo>, ServiceError> {
        unreachable!("not on these paths")
    }
    async fn get_remote_image_provider_info(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::providers::ImageProviderInfo>, ServiceError> {
        unreachable!("not on these paths")
    }
    async fn save_metadata(
        &self,
        item_id: Uuid,
        update_type: ItemUpdateType,
    ) -> Result<(), ServiceError> {
        self.real.save_metadata(item_id, update_type).await
    }
    async fn get_external_id_infos(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::providers::ExternalIdInfo>, ServiceError> {
        unreachable!("not on these paths")
    }
    async fn get_all_metadata_plugins(&self) -> Result<Vec<MetadataPluginSummary>, ServiceError> {
        unreachable!("not on these paths")
    }
    async fn get_metadata_options(
        &self,
        _item_id: Uuid,
    ) -> Result<ferrofin_model::configuration::MetadataOptions, ServiceError> {
        unreachable!("not on these paths")
    }
    async fn get_refresh_queue(&self) -> Result<Vec<Uuid>, ServiceError> {
        unreachable!("not on these paths")
    }
}

/// The change is committed, its `playlist.xml` still says what it said
/// before, and a refresh reads that file (which never says who has open
/// access, so that change was never lost).
#[rstest]
#[case::grant(Change::Grant, default_refresh())]
#[case::revoke(Change::Revoke, default_refresh())]
#[case::revoke_and_missing_metadata(Change::Revoke, full_refresh())]
#[case::close(Change::Close, default_refresh())]
#[case::rename(Change::Rename, default_refresh())]
#[case::hand_over(Change::HandOver, default_refresh())]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_whose_file_is_not_written_yet_stays(
    #[case] change: Change,
    #[case] options: MetadataRefreshOptions,
) {
    let lab = Lab::new().await;
    let id = lab.playlist().await;
    lab.file_is_newer(id, |xml| xml).await;
    let providers = RefreshBeforeSave::new(&lab, options);

    let manager = lab.playlists(providers.clone());
    bounded(change.make(&manager, id)).await.expect("change");
    providers.settle().await;

    assert_eq!(lab.state(id).await, change.outcome());
}

#[derive(Clone, Copy, Debug)]
enum EntryChange {
    Add,
    Remove,
    Move,
}

impl EntryChange {
    async fn make(self, manager: &FerrofinPlaylistManager, id: Uuid) -> Result<(), ServiceError> {
        let (playlist, first) = (id.simple().to_string(), TRACKS[0].simple().to_string());
        match self {
            Self::Add => {
                let added = [TRACKS[2]];
                manager.add_item_to_playlist(id, &added, None, OWNER).await
            }
            Self::Remove => manager.remove_item_from_playlist(&playlist, &[first]).await,
            Self::Move => manager.move_item(&playlist, &first, 1, OWNER).await,
        }
    }
}

/// The same for the entries of a playlist in a media library, which its file
/// also names (in the data directory the database alone does). An added or
/// removed entry is undone here too when the change leaves writing the file to
/// the refresh it queues.
#[rstest]
#[case::add(EntryChange::Add, &[0, 1, 2])]
#[case::remove(EntryChange::Remove, &[1])]
#[case::move_first(EntryChange::Move, &[1, 0])]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_change_whose_file_is_not_written_yet_stays(
    #[case] change: EntryChange,
    #[case] expected: &[usize],
) {
    let lab = Lab::new().await;
    let id = lab.container_in_the_library(BaseItemKind::Playlist).await;
    lab.file_is_newer(id, |xml| xml).await;
    let providers = RefreshBeforeSave::new(&lab, default_refresh());

    let manager = lab.playlists(providers.clone());
    bounded(change.make(&manager, id)).await.expect("change");
    providers.settle().await;

    let expected: Vec<Uuid> = expected.iter().map(|track| TRACKS[*track]).collect();
    assert_eq!(lab.members(id).await, expected);
}

/// The same for a box set in a media library: the members of its
/// `collection.xml` join the stored ones, so a removed one would come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_removed_from_a_box_set_stays_removed() {
    let lab = Lab::new().await;
    let id = lab.container_in_the_library(BaseItemKind::BoxSet).await;
    lab.file_is_newer(id, |xml| xml).await;
    let providers = RefreshBeforeSave::new(&lab, default_refresh());

    bounded(
        lab.collections(providers.clone())
            .remove_from_collection(id, &TRACKS[..1]),
    )
    .await
    .expect("remove");
    providers.settle().await;

    assert_eq!(lab.members(id).await, [TRACKS[1]]);
}

/// "Replace all metadata".
pub(super) fn replace_all() -> MetadataRefreshOptions {
    MetadataRefreshOptions {
        replace_all_metadata: true,
        ..full_refresh()
    }
}

/// `change`, committed, by a server that is killed before it writes the file
/// (gl-2318).
pub(super) async fn killed_before_the_file(lab: &Lab, id: Uuid, change: Change) {
    killed(lab, id, |providers| {
        let manager = lab.playlists(providers);
        async move { change.make(&manager, id).await }
    })
    .await;
}

/// The change `make` returns, given the providers it saves through, killed as
/// [`killed_before_the_file`] says.
async fn killed<F>(lab: &Lab, id: Uuid, make: impl FnOnce(Arc<RefreshBeforeSave>) -> F)
where
    F: Future<Output = Result<(), ServiceError>> + Send + 'static,
{
    // The first stop is the change's lock, the second its save.
    let providers = RefreshBeforeSave::stopping(lab, id, 2);
    let change = tokio::spawn(make(providers.clone()));
    providers.stopped().await;
    change.abort();
    assert!(change.await.expect_err("killed").is_cancelled());
}

/// A file that still says what it said before the last change is written
/// again by the next refresh, not read.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_whose_file_was_never_written_stays(
    #[values(
        Change::Grant,
        Change::Revoke,
        Change::Close,
        Change::Rename,
        Change::HandOver
    )]
    change: Change,
    #[values(default_refresh(), full_refresh(), replace_all())] options: MetadataRefreshOptions,
) {
    let lab = Lab::new().await;
    let id = lab.playlist().await;
    killed_before_the_file(&lab, id, change).await;
    // Newer than the playlist's last save, so a default refresh reads it too.
    lab.file_is_newer(id, |xml| xml).await;

    lab.providers
        .refresh_full_item(id, &options)
        .await
        .expect("refresh");

    assert_eq!(lab.state(id).await, change.outcome());
    assert_eq!(lab.file_state(id).await, change.outcome());
}

/// The same for the members of a container in a media library, whose file's
/// members count.
#[rstest]
#[case::add(Some(EntryChange::Add), &[0, 1, 2])]
#[case::remove(Some(EntryChange::Remove), &[1])]
#[case::move_first(Some(EntryChange::Move), &[1, 0])]
#[case::remove_from_a_box_set(None, &[1])]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_change_whose_file_was_never_written_stays(
    #[case] change: Option<EntryChange>,
    #[case] expected: &[usize],
    #[values(default_refresh(), full_refresh())] options: MetadataRefreshOptions,
) {
    let lab = Lab::new().await;
    let id = if let Some(change) = change {
        let id = lab.container_in_the_library(BaseItemKind::Playlist).await;
        killed(&lab, id, |providers| {
            let manager = lab.playlists(providers);
            async move { change.make(&manager, id).await }
        })
        .await;
        id
    } else {
        let id = lab.container_in_the_library(BaseItemKind::BoxSet).await;
        killed(&lab, id, |providers| {
            let manager = lab.collections(providers);
            async move { manager.remove_from_collection(id, &TRACKS[..1]).await }
        })
        .await;
        id
    };
    lab.file_is_newer(id, |xml| xml).await;

    lab.providers
        .refresh_full_item(id, &options)
        .await
        .expect("refresh");

    let expected: Vec<Uuid> = expected.iter().map(|track| TRACKS[*track]).collect();
    assert_eq!(lab.members(id).await, expected);
    assert_eq!(lab.file_members(id).await, expected);
}

/// A merge, a split or a deletion of versions moves the entries of one item
/// to another, in containers nobody changed themselves.
#[rstest]
#[case::playlist(BaseItemKind::Playlist)]
#[case::box_set(BaseItemKind::BoxSet)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_moved_to_another_version_stays_moved(
    #[case] kind: BaseItemKind,
    #[values(default_refresh(), full_refresh())] options: MetadataRefreshOptions,
) {
    let lab = Lab::new().await;
    let id = lab.container_in_the_library(kind).await;
    lab.links
        .reroute_linked_children(TRACKS[0], TRACKS[2])
        .await
        .expect("reroute");
    lab.file_is_newer(id, |xml| xml).await;

    lab.providers
        .refresh_full_item(id, &options)
        .await
        .expect("refresh");

    assert_eq!(lab.members(id).await, [TRACKS[2], TRACKS[1]]);
    assert_eq!(lab.file_members(id).await, [TRACKS[2], TRACKS[1]]);
}

/// The same while a refresh that has read the file already waits to save.
#[rstest]
#[case::playlist(BaseItemKind::Playlist)]
#[case::box_set(BaseItemKind::BoxSet)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_moves_while_a_refresh_waits_stays_moved(#[case] kind: BaseItemKind) {
    let lab = Lab::new().await;
    let id = lab.container_in_the_library(kind).await;
    lab.file_is_newer(id, |xml| xml).await;
    let held = lab.providers.lock_item_metadata(id).await;
    let mut refresh = tokio::spawn({
        let providers = Arc::clone(&lab.providers);
        async move { providers.refresh_full_item(id, &default_refresh()).await }
    });
    let early = tokio::time::timeout(UNHINDERED, &mut refresh).await;
    assert!(early.is_err(), "the refresh waits for the lock");

    lab.links
        .reroute_linked_children(TRACKS[0], TRACKS[2])
        .await
        .expect("reroute");
    drop(held);
    bounded(refresh).await.expect("join").expect("refresh");

    assert_eq!(lab.members(id).await, [TRACKS[2], TRACKS[1]]);
    assert_eq!(lab.file_members(id).await, [TRACKS[2], TRACKS[1]]);
}

/// Changes, refreshes and a deletion of one playlist, all at once and with
/// the locks shared as the server shares them, all finish: none waits for a
/// lock another holds while that one waits for its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_and_refreshes_at_once_all_finish() {
    let lab = Lab::new().await;
    let id = lab.playlist().await;
    let manager = lab
        .playlists(lab.providers.clone())
        .with_entry_edits(lab.persistence.playlist_entry_edits());
    let playlist = id.simple().to_string();
    let round = |n: usize| {
        let (lab, manager, playlist) = (&lab, &manager, &playlist);
        async move {
            let track = [TRACKS[n % TRACKS.len()]];
            let entry = [track[0].simple().to_string()];
            let refresh = if n.is_multiple_of(2) {
                default_refresh()
            } else {
                full_refresh()
            };
            let results: [_; 6] = tokio::join!(
                Change::Grant.make(manager, id),
                lab.providers.refresh_full_item(id, &refresh),
                manager.add_item_to_playlist(id, &track, None, OWNER),
                Change::Close.make(manager, id),
                manager.remove_item_from_playlist(playlist, &entry),
                Change::Revoke.make(manager, id),
            )
            .into();
            for result in results {
                result.expect("finishes");
            }
        }
    };
    bounded(futures_util::future::join_all((0..8).map(round))).await;
    let state = lab.state(id).await;
    assert!(!state.open, "{state:?}");
    assert_eq!(state.shares, [(GUEST, false)]);
}

pub(super) async fn bounded<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(HUNG, work).await.expect("hung")
}
