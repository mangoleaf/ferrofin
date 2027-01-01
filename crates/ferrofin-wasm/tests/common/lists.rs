//! A server with the managers playlists and collections go through, over a
//! test database.
#![allow(dead_code)] // each test binary uses a subset

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use ferrofin_core::item_type_lookup::IdDerivation;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::users::UserPolicy;
use ferrofin_traits::library::VirtualFolderManager as _;
use ferrofin_traits::options::DeleteOptions;
use ferrofin_traits::persistence::{ItemPersistenceService as _, LinkedChildrenService as _};
use ferrofin_traits::system::ServerApplicationPaths;
use ferrofin_wasm::access::Caller;
use ferrofin_wasm::bindings::HostState;
use ferrofin_wasm::capabilities::Collaborators;
use uuid::Uuid;

use crate::common;

/// A server with the movies A, B and C, of which the user `viewer` may not open
/// C, and with an account for somebody else.
pub struct Server {
    pub dir: tempfile::TempDir,
    pub db: ferrofin_db::Database,
    pub cx: Arc<OnceLock<Collaborators>>,
    pub a: Uuid,
    pub b: Uuid,
    pub c: Uuid,
    pub viewer: Uuid,
    pub other: Uuid,
}

impl Server {
    pub async fn start() -> Self {
        Self::start_with(false).await
    }

    /// One whose library saves the metadata beside the films, or does not.
    pub async fn start_with(save_local_metadata: bool) -> Self {
        Box::pin(Self::build(save_local_metadata)).await
    }

    /// Where the films are.
    pub fn media(&self) -> PathBuf {
        self.dir.path().join("media")
    }

    /// How many collections and playlists there are.
    pub async fn lists(&self) -> i64 {
        ferrofin_db::sql::query_scalar(
            r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Type" LIKE '%BoxSet' OR "Type" LIKE '%Playlist'"#,
        )
        .fetch_one(self.db.pool())
        .await
        .unwrap()
    }

    #[allow(clippy::too_many_lines, reason = "one server, manager by manager")]
    async fn build(save_local_metadata: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let [data, log, config, cache, web] =
            ["data", "log", "config", "cache", "web"].map(|name| dir.path().join(name));
        let paths = Arc::new(ferrofin_core::FerrofinServerApplicationPaths::new(
            data, log, config, cache, web,
        ));
        let configuration =
            ferrofin_core::FerrofinServerConfigurationManager::load(Arc::clone(&paths));
        let paths: Arc<dyn ServerApplicationPaths> = paths;
        let db = ferrofin_db::test_support::test_db().await;
        let mode = IdDerivation::from_meta(
            db.meta_get("item_id_derivation").await.unwrap().as_deref(),
            Some(paths.program_data_path()),
        );
        let root = ferrofin_core::AggregateFolderStore::new(
            db.clone(),
            mode,
            paths.root_folder_path(),
            paths.data_path(),
        );
        root.ensure().await.unwrap();
        let roots = ferrofin_core::RootFolderIds {
            user_root: root.user_root_id(),
            aggregate: root.id(),
        };

        let [shown, hidden, a, b, c] = std::array::from_fn(|_| Uuid::new_v4());
        let library = |id, name| BaseItemEntity {
            is_folder: true,
            parent_id: Some(guid_to_db(roots.user_root)),
            ..common::item_row(id, name, BaseItemKind::CollectionFolder)
        };
        let media = dir.path().join("media");
        std::fs::create_dir(&media).unwrap();
        let movie = |id, name: &str, library| {
            let path = media.join(format!("{name}.mkv"));
            std::fs::write(&path, b"").unwrap();
            BaseItemEntity {
                parent_id: Some(guid_to_db(library)),
                top_parent_id: Some(guid_to_db(library)),
                path: Some(path.to_string_lossy().into_owned()),
                media_type: Some("Video".to_owned()),
                ..common::item_row(id, name, BaseItemKind::Movie)
            }
        };
        let rows = [
            BaseItemEntity {
                is_folder: true,
                parent_id: Some(guid_to_db(roots.aggregate)),
                ..common::item_row(
                    roots.user_root,
                    "Media Folders",
                    BaseItemKind::UserRootFolder,
                )
            },
            library(shown, "Shown"),
            library(hidden, "Hidden"),
            movie(a, "A", shown),
            movie(b, "B", shown),
            movie(c, "C", hidden),
        ];
        let library = common::persisted_library(&db, &rows, Some(roots)).await;
        let items = Arc::new(ferrofin_core::FerrofinItemPersistenceService::new(
            db.clone(),
        ));
        for (id, library) in [(a, shown), (b, shown), (c, hidden)] {
            let above = [library, roots.user_root, roots.aggregate];
            items.set_ancestors(id, &above).await.unwrap();
        }
        let repository = Arc::new(
            ferrofin_core::FerrofinItemRepository::new(
                db.clone(),
                Arc::new(ferrofin_core::ItemTypeLookup::new()),
            )
            .with_root_ids(roots),
        );

        let users = Arc::new(ferrofin_core::FerrofinUserManager::new(db.clone()));
        let [viewer, other] = ["viewer", "other"].map(|name| (Arc::clone(&users), name));
        let create = |(users, name): (Arc<ferrofin_core::FerrofinUserManager>, &'static str)| async move {
            use ferrofin_traits::library::UserManager as _;
            let user = users.create_user(name).await.unwrap();
            user.id.parse::<Uuid>().unwrap()
        };
        let (viewer, other) = (create(viewer).await, create(other).await);
        ferrofin_core::user_entity_ext::set_preference(
            &db,
            &guid_to_db(viewer),
            ferrofin_db::enums::PreferenceKind::BlockedMediaFolders,
            &[guid_to_db(hidden)],
        )
        .await
        .unwrap();

        let folders = Arc::new(ferrofin_core::FerrofinVirtualFolderManager::new(
            paths.default_user_views_path(),
        ));
        let options = ferrofin_model::configuration::LibraryOptions {
            path_infos: vec![ferrofin_model::configuration::MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            save_local_metadata,
            ..Default::default()
        };
        folders
            .add_virtual_folder("Shown", None, &options)
            .await
            .unwrap();
        let configuration = Arc::new(configuration.await.unwrap());
        let metadata = dir.path().join("data/metadata/library");
        let images = ferrofin_providers::image_save::ImageFileSaver::new(
            repository.clone(),
            folders.clone(),
            configuration.clone(),
            metadata.clone().into(),
        );
        let nfo = ferrofin_providers::nfo_save::NfoSaver::new(
            repository.clone(),
            items.clone(),
            Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
            Arc::new(ferrofin_core::FerrofinMediaStreamRepository::new(
                db.clone(),
            )),
            folders,
            configuration,
        );
        let providers = Arc::new(
            ferrofin_providers::LocalProviderManager::new(Vec::new())
                .with_image_saver(Arc::new(images))
                .with_nfo_saver(Arc::new(nfo))
                .with_image_store(items.clone(), metadata)
                // The repository the image saver finds the item in; nothing is
                // fetched.
                .with_remote_images(
                    Arc::new(ferrofin_providers::TmdbClient::new()),
                    repository.clone(),
                ),
        );
        let cx = Collaborators {
            library: library.clone(),
            users,
            collections: Arc::new(ferrofin_core::FerrofinCollectionManager::new(
                db.clone(),
                library.clone(),
                Arc::new(ferrofin_core::FerrofinLinkedChildrenService::new(
                    db.clone(),
                )),
                Arc::clone(&paths),
            )),
            playlists: Arc::new(ferrofin_core::FerrofinPlaylistManager::new(
                db.clone(),
                library,
                repository,
                paths,
            )),
            providers,
            ..common::armed(tokio::runtime::Handle::current())
        };
        Self {
            dir,
            db,
            cx: Arc::new(OnceLock::from(cx)),
            a,
            b,
            c,
            viewer,
            other,
        }
    }

    pub fn cx(&self) -> &Collaborators {
        self.cx.get().unwrap()
    }

    /// The same managers, for a plugin host.
    pub fn collaborators(&self) -> Collaborators {
        let cx = self.cx();
        Collaborators {
            library: Arc::clone(&cx.library),
            users: Arc::clone(&cx.users),
            collections: Arc::clone(&cx.collections),
            playlists: Arc::clone(&cx.playlists),
            providers: Arc::clone(&cx.providers),
            ..common::armed(tokio::runtime::Handle::current())
        }
    }

    pub fn state(&self) -> PathBuf {
        self.dir.path().join("p.state.json")
    }

    /// What `calls` answers in a call of the plugin that acts for `caller`.
    pub async fn call<T: Send + 'static>(
        &self,
        caller: Caller,
        calls: impl FnOnce(&mut HostState) -> T + Send + 'static,
    ) -> T {
        let (cx, state) = (Arc::clone(&self.cx), self.state());
        // Off the runtime, as on a plugin's thread: the calls block on it.
        tokio::task::spawn_blocking(move || {
            let mut host = common::host_state(cx);
            host.state_path = Some(state);
            host.caller = caller;
            calls(&mut host)
        })
        .await
        .unwrap()
    }

    /// The same from a task.
    pub async fn task<T: Send + 'static>(
        &self,
        calls: impl FnOnce(&mut HostState) -> T + Send + 'static,
    ) -> T {
        self.call(Caller::Background, calls).await
    }

    pub async fn row(&self, id: &str) -> Option<BaseItemEntity> {
        let library = &self.cx().library;
        library.get_item_by_id(id.parse().unwrap()).await.unwrap()
    }

    /// The members of the list `id`, in order.
    pub async fn members(&self, id: &str) -> Vec<Uuid> {
        let links = ferrofin_core::FerrofinLinkedChildrenService::new(self.db.clone());
        let id = id.parse().unwrap();
        links.get_linked_children_ids(id, None).await.unwrap()
    }

    pub async fn tags(&self, id: Uuid) -> Option<String> {
        self.row(&id.to_string()).await.unwrap().tags
    }

    /// Runs `sql` on the item `id`.
    pub async fn set(&self, sql: &'static str, id: &str) {
        ferrofin_db::sql::query(sql)
            .bind(guid_to_db(id.parse().unwrap()))
            .execute(self.db.writer())
            .await
            .unwrap();
    }

    /// Deletes the list `id` as a user does.
    pub async fn delete(&self, id: &str) {
        let options = DeleteOptions {
            delete_file_location: true,
            ..DeleteOptions::default()
        };
        let library = &self.cx().library;
        let id = id.parse().unwrap();
        library.delete_item(id, &options).await.unwrap();
    }

    pub async fn set_policy(&self, user: Uuid, change: impl FnOnce(&mut UserPolicy)) {
        let users = &self.cx().users;
        let row = users.get_user_by_id(user).await.unwrap().unwrap();
        let mut policy = users
            .get_user_dto(&row, None)
            .await
            .unwrap()
            .policy
            .unwrap();
        change(&mut policy);
        users.update_policy(user, &policy).await.unwrap();
    }
}
