//! Curated, compiled-in **extensions** for Ferrofin — the Rust answer to Jellyfin
//! plugins (Rust cannot load .NET assemblies at runtime; see
//! `docs/EXTENSIONS.md`).
//!
//! An [`Extension`] is a repo-curated capability that **surfaces as a plugin** on
//! the frozen `/Plugins` API (enable/disable toggle, config page) via the
//! existing [`PluginManager`], and can
//! contribute background [`ScheduledTask`]s. The set is static —
//! [`builtin_extensions`] — but each is enable/disable-able at runtime; a task
//! self-gates on its plugin's enabled flag, so toggling needs no restart.
//!
//! The composition root drives this: it picks the extensions to register
//! ([`registered_extensions`]), builds [`RegisteredPlugin`]s from their
//! descriptors ([`registered_plugins`]), registers each extension's tasks
//! ([`register_tasks`]) and hands their authentication providers to the user
//! manager ([`register_auth_providers`]).

use std::sync::Arc;

use ferrofin_traits::library::{LibraryManager, UserManager};
use ferrofin_traits::media_segments::{MediaSegmentManager, MediaSegmentProvider};
use ferrofin_traits::merge_versions::MergeVersionsManager;
use ferrofin_traits::plugins::{
    PluginConfigPage, PluginDescriptor, PluginManager, RegisteredPlugin,
};
use ferrofin_traits::security::{
    AuthProviderRegistry, AuthenticationManager, PasswordResetManager,
};
use ferrofin_traits::tasks::{ScheduledTask, TaskRegistry};
use uuid::Uuid;

use crate::fingerprint::Fingerprinter;

pub mod ferrofin_settings;
pub mod ffmpeg;
pub mod file_transformation;
pub mod fingerprint;
pub mod intro_skipper;
pub mod javascript_injector;
pub mod ldap_auth;
mod library_pages;
pub mod merge_versions;
mod profile_images;
pub mod smart_lists;
pub mod sso;

/// The collaborators an extension's tasks are allowed to touch (trait objects
/// only, so extensions stay decoupled from the concrete managers).
#[derive(Clone)]
pub struct ExtensionContext {
    /// Enumerate library items (episodes to analyze).
    pub library: Arc<dyn LibraryManager>,
    /// Persist detected intro/credit segments.
    pub media_segments: Arc<dyn MediaSegmentManager>,
    /// Read the extension's enabled flag + JSON configuration.
    pub plugins: Arc<dyn PluginManager>,
    /// The audio fingerprinter, or `None` when no Chromaprint backend exists
    /// (ffmpeg's `chromaprint` muxer, else `fpcalc`) — the intro skipper then
    /// reports unavailable.
    pub fingerprinter: Option<Arc<dyn Fingerprinter>>,
    /// ffmpeg's other detections (silence, keyframes) and the audio-duration
    /// probe.
    pub ffmpeg: Arc<dyn ffmpeg::FfmpegService>,
    /// Root for per-extension caches (fingerprints): `{cache}/extensions`.
    pub cache_dir: ferrofin_util::directory_path::DirectoryPath,
    /// Bulk merge/split of duplicate versions — the Merge Versions extension's
    /// service, shared by its scheduled tasks and the `/MergeVersions/*` routes.
    pub merge_versions: Arc<dyn MergeVersionsManager>,
    /// The Intro Skipper's own store (segments, season state, disabled
    /// episodes), which detection writes and honours.
    pub intro_skipper: Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperStore>,
    /// The Intro Skipper's run state (its analysis queue, the automatic
    /// analysis), shared by its scheduled tasks and the routes' analysis
    /// handle.
    pub intro_skipper_runtime: Arc<intro_skipper::Runtime>,
    /// The libraries and their options (which libraries an extension may
    /// analyse).
    pub virtual_folders: Arc<dyn ferrofin_traits::library::VirtualFolderManager>,
    /// Items' chapters (analysis snaps segment bounds to them).
    pub chapters: Arc<dyn ferrofin_traits::chapters::ChapterManager>,
    /// The server's localized strings: the Intro Skipper names an untitled
    /// embedded chapter with `ChapterNameValue`, as the server's probe does.
    pub localization: Arc<dyn ferrofin_traits::localization::LocalizationManager>,
    /// The server configuration: the Intro Skipper's dashboard shows a
    /// season's episodes by Jellyfin's `DisplaySpecialsWithinSeasons`.
    pub server_config: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
    /// The server's paths: the Intro Skipper's subtitle detection also reads
    /// the subtitles saved in an item's metadata folder. `None` where the
    /// server keeps none (tests), so only the media folder is read.
    pub paths: Option<Arc<dyn ferrofin_traits::system::PathManager>>,
    /// The user accounts: an authentication provider looks up and provisions
    /// the users it signs in through them. Such a provider is registered with
    /// this same manager ([`register_auth_providers`]), so each holds the
    /// other. Both live for the whole process, so the cycle is never freed,
    /// which is harmless.
    pub users: Arc<dyn UserManager>,
    /// Links from outside identities (an LDAP uid, later an OIDC subject) to
    /// users: an authentication provider finds and records through it who
    /// signs in with which identity.
    pub external_identities: Arc<dyn ferrofin_traits::external_identities::ExternalIdentityStore>,
    /// Image downloads under the server's limits (no private address unless
    /// `image_private_http_allow` lists it, `image_download_max_mb`): how an
    /// extension fetches a picture it was given as a URL, such as an LDAP
    /// user's.
    pub remote_images: Arc<dyn ferrofin_traits::remote_images::RemoteImageFetcher>,
    /// The core "Media Segment Scan" task (`TaskExtractMediaSegments`), which
    /// runs every registered segment provider. The Intro Skipper registers its
    /// own scan in its place, which runs detection and then this one.
    pub media_segment_scan: Arc<dyn ScheduledTask>,
    /// The JavaScript Injector: an extension registers the scripts it needs in
    /// the web client through it, listed under "Plugin Scripts" on its page.
    pub javascript_injector:
        Arc<dyn ferrofin_traits::javascript_injector::JavaScriptInjectorManager>,
    /// The playlists: SmartLists writes the playlists its lists produce
    /// through them.
    pub playlists: Arc<dyn ferrofin_traits::collections::PlaylistManager>,
    /// The playlist writes SmartLists makes the way upstream mutates a
    /// `Playlist` entity (entries, owner, tether, metadata).
    pub smart_playlists: Arc<dyn ferrofin_traits::smart_lists::SmartPlaylistStore>,
    /// The box set writes of the SmartLists extension (its collections).
    pub smart_collections: Arc<dyn ferrofin_traits::smart_lists::SmartCollectionStore>,
    /// Per-user item data (played, favorites, ratings): what SmartLists'
    /// rules read and its writer marks.
    pub user_data: Arc<dyn ferrofin_traits::library::UserDataManager>,
    /// The item repository: SmartLists' prefilters read its name dumps
    /// (`ItemRepository` upstream). `None` where none is wired (tests), so
    /// those rules are checked item by item.
    pub item_repository: Option<Arc<dyn ferrofin_traits::persistence::ItemRepository>>,
    /// The media streams: SmartLists' stream-language prefilter reads their
    /// language dump. `None` where none is wired (tests).
    pub media_streams: Option<Arc<dyn ferrofin_traits::persistence::MediaStreamRepository>>,
    /// The batch reads SmartLists builds its rule operands from.
    pub smart_list_catalog: Arc<dyn ferrofin_traits::smart_lists::SmartListCatalog>,
    /// The server's data directory (`{data}`): SmartLists keeps its lists in
    /// `{data}/smartlists/`, as upstream keeps them in Jellyfin's data path.
    pub data_dir: std::path::PathBuf,
}

/// A curated, compiled-in capability that surfaces as a Jellyfin plugin.
pub trait Extension: Send + Sync {
    /// Stable id — also the plugin id in `/Plugins`.
    fn id(&self) -> Uuid;
    /// The `/Plugins` presentation (name, version, description). `enabled` is the
    /// plugin's default: the plugin manager reports it until an administrator
    /// enables or disables the plugin, and the persisted choice after that.
    fn descriptor(&self) -> PluginDescriptor;
    /// The seed configuration written on first run (the plugin config schema).
    /// A C# `double` is written with a fraction (`1.0`), an `int` without: a
    /// save refuses a fraction for an integer (`docs/EXTENSIONS.md`).
    fn default_config(&self) -> Vec<u8>;
    /// The dashboard pages/resources this extension ships; the first entry is
    /// the main settings page (jellyfin-web links the first page whose
    /// `PluginId` matches). Providing any makes a Settings link appear on the
    /// plugin in the dashboard (served via `GET /web/ConfigurationPage`).
    /// Defaults to none.
    fn config_pages(&self) -> Vec<PluginConfigPage> {
        Vec::new()
    }
    /// Removes what the configuration must never hold from a document posted
    /// to `POST /Plugins/{id}/Configuration`, before it is stored
    /// ([`RegisteredPlugin::config_save`]). Defaults to none.
    fn config_save(&self) -> Option<fn(&mut serde_json::Map<String, serde_json::Value>)> {
        None
    }
    /// Changes every read of the configuration, `GET /Plugins/{id}/Configuration`
    /// and the extension's own ([`RegisteredPlugin::config_view`]). Defaults to
    /// none.
    fn config_view(&self) -> Option<fn(&mut serde_json::Map<String, serde_json::Value>)> {
        None
    }
    /// Providers backed by this actual loaded extension.
    fn media_segment_providers(
        &self,
        _cx: &ExtensionContext,
    ) -> Vec<Arc<dyn MediaSegmentProvider>> {
        Vec::new()
    }
    /// The authentication providers this extension contributes. Sign-in
    /// consults them after the built-in default, and `GET /Auth/Providers`
    /// lists each one its `is_enabled` admits, so a provider gates itself on
    /// its plugin's enabled flag. Defaults to none.
    fn auth_providers(&self, _cx: &ExtensionContext) -> Vec<Arc<dyn AuthenticationManager>> {
        Vec::new()
    }
    /// The password-reset providers this extension contributes. A
    /// forgotten-password request goes to the one a user's
    /// `PasswordResetProviderId` names, when it is enabled, and every provider
    /// is offered a PIN after the built-in one. Defaults to none.
    fn password_reset_providers(
        &self,
        _cx: &ExtensionContext,
    ) -> Vec<Arc<dyn PasswordResetManager>> {
        Vec::new()
    }
    /// The background tasks this extension contributes.
    fn tasks(&self, cx: &ExtensionContext) -> Vec<Arc<dyn ScheduledTask>>;
}

/// The curated set of extensions — the only place they are listed.
#[must_use]
pub fn builtin_extensions() -> Vec<Arc<dyn Extension>> {
    vec![
        Arc::new(intro_skipper::IntroSkipperExtension::new()),
        Arc::new(file_transformation::FileTransformationExtension),
        Arc::new(merge_versions::MergeVersionsExtension),
        Arc::new(ferrofin_settings::FerrofinSettingsExtension),
        Arc::new(ldap_auth::LdapAuthExtension),
        Arc::new(sso::SsoExtension),
        Arc::new(javascript_injector::JavaScriptInjectorExtension),
        Arc::new(smart_lists::SmartListsExtension),
    ]
}

/// The extensions a server registers: every one of [`builtin_extensions`],
/// or, with `disable_extensions` set (the benchmark's switch, so Ferrofin is
/// measured against a Jellyfin with no plugins), only the Ferrofin settings
/// extension. That one ports no plugin and has no tasks or hooks to fire
/// inside a measurement: it is the server's own settings page.
#[must_use]
pub fn registered_extensions(disable_extensions: bool) -> Vec<Arc<dyn Extension>> {
    builtin_extensions()
        .into_iter()
        .filter(|extension| {
            !disable_extensions || extension.id() == ferrofin_settings::EXTENSION_ID
        })
        .collect()
}

/// Builds the [`RegisteredPlugin`]s the plugin manager needs, so every extension
/// appears in `/Plugins` with its seed config.
#[must_use]
pub fn registered_plugins(extensions: &[Arc<dyn Extension>]) -> Vec<RegisteredPlugin> {
    extensions
        .iter()
        .map(|ext| {
            let mut plugin = RegisteredPlugin::new(ext.descriptor(), None)
                .with_default_config(ext.default_config());
            for page in ext.config_pages() {
                plugin = plugin.with_config_page(page);
            }
            if let Some(view) = ext.config_view() {
                plugin = plugin.with_config_view(view);
            }
            match ext.config_save() {
                Some(save) => plugin.with_config_save(save),
                None => plugin,
            }
        })
        .collect()
}

/// Registers every extension's tasks with the task manager.
pub fn register_tasks(
    extensions: &[Arc<dyn Extension>],
    cx: &ExtensionContext,
    task_manager: &dyn TaskRegistry,
) {
    for ext in extensions {
        for task in ext.tasks(cx) {
            task_manager.register(task);
        }
    }
}

/// Hands every extension's authentication and password-reset providers to the
/// user manager, in extension order. The manager is built long before the
/// extensions, so this fills its late slots
/// ([`AuthProviderRegistry::set_extension_providers`],
/// [`AuthProviderRegistry::set_extension_reset_providers`]); call it once.
pub fn register_auth_providers(
    extensions: &[Arc<dyn Extension>],
    cx: &ExtensionContext,
    users: &dyn AuthProviderRegistry,
) {
    users.set_extension_providers(
        extensions
            .iter()
            .flat_map(|ext| ext.auth_providers(cx))
            .collect(),
    );
    users.set_extension_reset_providers(
        extensions
            .iter()
            .flat_map(|ext| ext.password_reset_providers(cx))
            .collect(),
    );
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use ferrofin_core::{FerrofinTaskManager, FerrofinUserManager};
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::merge_versions::{MergeProgress, MergeVersionsManager};
    use ferrofin_traits::plugins::DisabledPluginManager;
    use ferrofin_traits::tasks::{TaskManager, TaskProgress};

    use super::*;

    struct NoMerges;

    #[async_trait]
    impl MergeVersionsManager for NoMerges {
        async fn merge_movies(&self, _p: Option<MergeProgress<'_>>) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn split_movies(&self, _p: Option<MergeProgress<'_>>) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn merge_episodes(&self, _p: Option<MergeProgress<'_>>) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn split_episodes(&self, _p: Option<MergeProgress<'_>>) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A "Media Segment Scan" that does nothing, for the extension contexts
    /// these tests build without the core task.
    pub(crate) struct NoScan;

    #[allow(clippy::unnecessary_literal_bound)]
    #[async_trait]
    impl ScheduledTask for NoScan {
        fn key(&self) -> &str {
            "TaskExtractMediaSegments"
        }
        fn name(&self) -> &str {
            "Media Segment Scan"
        }
        fn description(&self) -> &str {
            ""
        }
        fn category(&self) -> &str {
            "Library"
        }
        async fn execute(&self, _progress: &TaskProgress) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// An in-memory log sink for a scoped `fmt` subscriber
    /// (`tracing_subscriber::fmt().with_writer(logs.clone())`).
    #[derive(Clone, Default)]
    pub(crate) struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLogs {
        /// Everything logged so far, as text.
        pub(crate) fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("logs")).into_owned()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("logs").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// The playlists, SmartLists' playlist and collection writes, user data
    /// and catalog of a test context.
    pub(crate) type SmartListSeams = (
        Arc<dyn ferrofin_traits::collections::PlaylistManager>,
        Arc<dyn ferrofin_traits::smart_lists::SmartPlaylistStore>,
        Arc<dyn ferrofin_traits::smart_lists::SmartCollectionStore>,
        Arc<dyn ferrofin_traits::library::UserDataManager>,
        Arc<dyn ferrofin_traits::smart_lists::SmartListCatalog>,
    );

    /// The context's SmartLists seams over `db`: the real playlist manager
    /// (its folders under a path nothing writes to), user data and catalog.
    pub(crate) fn smart_list_seams(
        db: &ferrofin_db::Database,
        library: Arc<dyn LibraryManager>,
    ) -> SmartListSeams {
        let items: Arc<dyn ferrofin_traits::persistence::ItemRepository> =
            Arc::new(ferrofin_core::FerrofinItemRepository::new(
                db.clone(),
                Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new()),
            ));
        let root = std::path::Path::new("/tmp/ferrofin-extensions-test-paths");
        let paths = Arc::new(
            ferrofin_core::app_paths::FerrofinServerApplicationPaths::new(
                root.join("program"),
                root.join("log"),
                root.join("config"),
                root.join("cache"),
                root.join("web"),
            ),
        );
        let playlists = Arc::new(ferrofin_core::FerrofinPlaylistManager::new(
            db.clone(),
            Arc::clone(&library),
            Arc::clone(&items),
            Arc::clone(&paths) as _,
        ));
        let collections = Arc::new(ferrofin_core::FerrofinCollectionManager::new(
            db.clone(),
            library,
            Arc::new(
                ferrofin_core::linked_children_service::FerrofinLinkedChildrenService::new(
                    db.clone(),
                ),
            ),
            paths,
        ));
        let user_data = Arc::new(ferrofin_core::FerrofinUserDataManager::new(
            db.clone(),
            Arc::new(SpecialsWithinSeasons(false)),
        ));
        let catalog = Arc::new(
            ferrofin_core::smart_list_catalog::FerrofinSmartListCatalog::new(
                db.clone(),
                items,
                Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
                Arc::new(ferrofin_core::FerrofinMediaStreamRepository::new(
                    db.clone(),
                )),
            ),
        );
        (
            Arc::clone(&playlists) as _,
            playlists,
            collections,
            user_data,
            catalog,
        )
    }

    /// A server configuration that is the defaults but for
    /// `DisplaySpecialsWithinSeasons` (its field); nothing else is read.
    pub(crate) struct SpecialsWithinSeasons(pub bool);

    #[async_trait]
    impl ferrofin_traits::configuration::ServerConfigurationManager for SpecialsWithinSeasons {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("not read")
        }
        async fn configuration(
            &self,
        ) -> Result<Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError> {
            Ok(Arc::new(
                ferrofin_model::configuration::ServerConfiguration {
                    display_specials_within_seasons: self.0,
                    ..ferrofin_model::configuration::ServerConfiguration::default()
                },
            ))
        }
        async fn update_configuration(
            &self,
            _configuration: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ServiceError> {
            unreachable!("not written")
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
            unreachable!("not read")
        }
        async fn update_branding(
            &self,
            _branding: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ServiceError> {
            unreachable!("not written")
        }
    }

    /// A [`ferrofin_traits::chapters::ChapterManager`] with no chapters, for
    /// the extension contexts these tests build without the chapter store.
    pub(crate) struct NoChapters;

    #[async_trait]
    impl ferrofin_traits::chapters::ChapterManager for NoChapters {
        async fn supports(&self, _item_id: uuid::Uuid) -> Result<bool, ServiceError> {
            Ok(false)
        }
        async fn save_chapters(
            &self,
            _item_id: uuid::Uuid,
            _chapters: &[ferrofin_model::entities_media::ChapterInfo],
        ) -> Result<(), ServiceError> {
            Err(ServiceError::backend("no chapter store attached"))
        }
        async fn get_chapter(
            &self,
            _item_id: uuid::Uuid,
            _index: i32,
        ) -> Result<Option<ferrofin_model::entities_media::ChapterInfo>, ServiceError> {
            Ok(None)
        }
        async fn get_chapters(
            &self,
            _item_id: uuid::Uuid,
        ) -> Result<Vec<ferrofin_model::entities_media::ChapterInfo>, ServiceError> {
            Ok(Vec::new())
        }
        async fn delete_chapter_data(&self, _item_id: uuid::Uuid) -> Result<(), ServiceError> {
            Err(ServiceError::backend("no chapter store attached"))
        }
    }

    /// A [`ferrofin_traits::chapters::ChapterManager`] whose reads fail, as a
    /// locked database would.
    pub(crate) struct FailingChapters;

    #[async_trait]
    impl ferrofin_traits::chapters::ChapterManager for FailingChapters {
        async fn supports(&self, _item_id: uuid::Uuid) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn save_chapters(
            &self,
            _item_id: uuid::Uuid,
            _chapters: &[ferrofin_model::entities_media::ChapterInfo],
        ) -> Result<(), ServiceError> {
            Err(ServiceError::backend("chapters unreadable"))
        }
        async fn get_chapter(
            &self,
            _item_id: uuid::Uuid,
            _index: i32,
        ) -> Result<Option<ferrofin_model::entities_media::ChapterInfo>, ServiceError> {
            Err(ServiceError::backend("chapters unreadable"))
        }
        async fn get_chapters(
            &self,
            _item_id: uuid::Uuid,
        ) -> Result<Vec<ferrofin_model::entities_media::ChapterInfo>, ServiceError> {
            Err(ServiceError::backend("chapters unreadable"))
        }
        async fn delete_chapter_data(&self, _item_id: uuid::Uuid) -> Result<(), ServiceError> {
            Err(ServiceError::backend("chapters unreadable"))
        }
    }

    async fn context() -> ExtensionContext {
        context_with_users().await.0
    }

    /// The context, and its user manager as the concrete type the composition
    /// root registers providers with.
    async fn context_with_users() -> (ExtensionContext, Arc<FerrofinUserManager>) {
        let db = ferrofin_db::test_support::test_db().await;
        let users = Arc::new(FerrofinUserManager::new(db.clone()));
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let library: Arc<dyn LibraryManager> =
            Arc::new(ferrofin_core::FerrofinLibraryManager::new(
                Arc::new(ferrofin_core::FerrofinItemRepository::new(
                    db.clone(),
                    lookup,
                )),
                Arc::new(ferrofin_core::FerrofinItemCountService::new(db.clone())),
                Arc::new(ferrofin_core::FerrofinItemPersistenceService::new(
                    db.clone(),
                )),
                Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
            ));
        let (playlists, smart_playlists, smart_collections, user_data, smart_list_catalog) =
            crate::tests::smart_list_seams(&db, Arc::clone(&library));
        let cx = ExtensionContext {
            media_segments: Arc::new(ferrofin_core::FerrofinMediaSegmentManager::new(
                db.clone(),
                Arc::clone(&library),
            )),
            library,
            plugins: Arc::new(DisabledPluginManager),
            fingerprinter: None,
            ffmpeg: Arc::new(crate::ffmpeg::FakeFfmpeg::default()),
            cache_dir: ferrofin_util::directory_path::DirectoryPath::from(
                "/tmp/ferrofin-extensions-test-cache",
            ),
            merge_versions: Arc::new(NoMerges),
            intro_skipper: Arc::new(
                ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore::default(),
            ),
            intro_skipper_runtime: Arc::default(),
            virtual_folders: Arc::new(
                ferrofin_traits::stubs::virtual_folders::DisabledVirtualFolderManager,
            ),
            chapters: Arc::new(NoChapters),
            localization: Arc::new(ferrofin_core::LocalizationManager::default()),
            server_config: Arc::new(crate::tests::SpecialsWithinSeasons(true)),
            paths: None,
            users: Arc::clone(&users) as Arc<dyn UserManager>,
            external_identities: Arc::new(
                ferrofin_core::external_identity_repository::FerrofinExternalIdentityStore::new(db),
            ),
            remote_images: Arc::new(
                crate::ldap_auth::provider::profile_image::FakeImages::default(),
            ),
            media_segment_scan: Arc::new(NoScan),
            javascript_injector: Arc::new(
                crate::javascript_injector::JavaScriptInjectorService::new(Arc::new(
                    DisabledPluginManager,
                )),
            ),
            playlists,
            smart_playlists,
            smart_collections,
            user_data,
            smart_list_catalog,
            item_repository: None,
            media_streams: None,
            data_dir: std::path::PathBuf::from("/tmp/ferrofin-extensions-test-data"),
        };
        (cx, users)
    }

    /// A test-only extension contributing one directory-style provider, whose
    /// display name and stored id differ, as LDAP-Auth's do.
    struct DirectoryExtension;

    /// Signs anyone in with the password "directory", provisioning a
    /// first-time user through the context's user manager.
    struct DirectoryProvider {
        users: Arc<dyn UserManager>,
    }

    #[async_trait]
    impl AuthenticationManager for DirectoryProvider {
        fn name(&self) -> &'static str {
            "Tests Directory"
        }
        fn id(&self) -> &'static str {
            "Tests.Plugin.DirectoryProvider"
        }
        async fn is_enabled(&self) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn authenticate(
            &self,
            username: &str,
            password: &str,
            resolved_user: Option<&ferrofin_db::entities::users::UserEntity>,
        ) -> Result<ferrofin_traits::security::ProviderAuthenticationResult, ServiceError> {
            if password != "directory" {
                return Err(ServiceError::unauthorized("wrong password"));
            }
            if resolved_user.is_none() {
                self.users.create_user(username).await?;
            }
            Ok(ferrofin_traits::security::ProviderAuthenticationResult {
                username: username.to_owned(),
                ..Default::default()
            })
        }
        async fn change_password(
            &self,
            _user: &ferrofin_db::entities::users::UserEntity,
            _new_password: &str,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        fn new_user_policy(&self) -> Option<ferrofin_model::users::UserPolicy> {
            None
        }
    }

    impl Extension for DirectoryExtension {
        fn id(&self) -> Uuid {
            Uuid::from_u128(0x5eed_d1ec_7012)
        }
        fn descriptor(&self) -> PluginDescriptor {
            PluginDescriptor {
                id: self.id(),
                name: "Tests Directory".to_owned(),
                ..PluginDescriptor::default()
            }
        }
        fn default_config(&self) -> Vec<u8> {
            b"{}".to_vec()
        }
        fn auth_providers(&self, cx: &ExtensionContext) -> Vec<Arc<dyn AuthenticationManager>> {
            vec![Arc::new(DirectoryProvider {
                users: Arc::clone(&cx.users),
            })]
        }
        fn password_reset_providers(
            &self,
            _cx: &ExtensionContext,
        ) -> Vec<Arc<dyn PasswordResetManager>> {
            vec![Arc::new(DirectoryResetPage)]
        }
        fn tasks(&self, _cx: &ExtensionContext) -> Vec<Arc<dyn ScheduledTask>> {
            Vec::new()
        }
    }

    /// Sends a forgotten password to the directory's own reset page, as
    /// LDAP-Auth's reset provider does.
    struct DirectoryResetPage;

    #[async_trait]
    impl PasswordResetManager for DirectoryResetPage {
        fn name(&self) -> &'static str {
            "Tests Directory"
        }
        fn id(&self) -> &'static str {
            "Tests.Plugin.DirectoryProvider"
        }
        async fn is_enabled(&self) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn start_forgot_password_process(
            &self,
            _user: Option<&ferrofin_db::entities::users::UserEntity>,
            _entered_username: &str,
            _is_in_network: bool,
        ) -> Result<ferrofin_model::users::ForgotPasswordResult, ServiceError> {
            Ok(ferrofin_model::users::ForgotPasswordResult {
                action: ferrofin_model::users::ForgotPasswordAction::ContactAdmin,
                pin_file: Some("https://directory.example/reset".to_owned()),
                pin_expiration_date: None,
            })
        }
        async fn redeem_password_reset_pin(
            &self,
            _pin: &str,
        ) -> Result<ferrofin_model::users::PinRedeemResult, ServiceError> {
            Ok(ferrofin_model::users::PinRedeemResult::default())
        }
    }

    #[tokio::test]
    async fn an_extensions_reset_provider_is_listed_and_answers_its_users() {
        let (cx, users) = context_with_users().await;
        let extensions: Vec<Arc<dyn Extension>> = vec![Arc::new(DirectoryExtension)];
        register_auth_providers(&extensions, &cx, users.as_ref());

        let ids: Vec<Option<String>> = cx
            .users
            .get_password_reset_providers()
            .await
            .expect("list")
            .into_iter()
            .map(|pair| pair.id)
            .collect();
        assert_eq!(
            ids,
            [
                Some(
                    "Jellyfin.Server.Implementations.Users.DefaultPasswordResetProvider".to_owned()
                ),
                Some("Tests.Plugin.DirectoryProvider".to_owned()),
            ]
        );
        let user = cx.users.create_user("dana").await.expect("create");
        let uid = Uuid::parse_str(&user.id).expect("id");
        cx.users
            .update_policy(
                uid,
                &ferrofin_model::users::UserPolicy {
                    authentication_provider_id:
                        "Jellyfin.Server.Implementations.Users.DefaultAuthenticationProvider"
                            .to_owned(),
                    password_reset_provider_id: "Tests.Plugin.DirectoryProvider".to_owned(),
                    ..Default::default()
                },
            )
            .await
            .expect("policy");
        let result = cx
            .users
            .start_forgot_password_process("dana", true)
            .await
            .expect("forgot password");
        assert_eq!(
            result.pin_file.as_deref(),
            Some("https://directory.example/reset"),
            "the saved reset provider answers"
        );
    }

    #[tokio::test]
    async fn an_extensions_auth_provider_is_listed_and_signs_its_users_in() {
        let (cx, users) = context_with_users().await;
        let extensions: Vec<Arc<dyn Extension>> = vec![Arc::new(DirectoryExtension)];
        register_auth_providers(&extensions, &cx, users.as_ref());

        let pair = |name: &str, id: &str| ferrofin_model::dto::NameIdPair {
            name: Some(name.to_owned()),
            id: Some(id.to_owned()),
        };
        assert_eq!(
            cx.users.get_authentication_providers().await.expect("list"),
            vec![
                pair(
                    "Default",
                    "Jellyfin.Server.Implementations.Users.DefaultAuthenticationProvider"
                ),
                pair("Tests Directory", "Tests.Plugin.DirectoryProvider"),
            ],
            "after Default, under a name that differs from its id"
        );

        // A first sign-in provisions the user and saves the provider's id.
        let user = cx
            .users
            .authenticate_user("dana", "directory", "127.0.0.1", true)
            .await
            .expect("sign in")
            .expect("provisioned");
        assert_eq!(
            user.authentication_provider_id,
            "Tests.Plugin.DirectoryProvider"
        );
        // That saved id selects the provider from then on.
        assert!(
            cx.users
                .authenticate_user("dana", "wrong", "127.0.0.1", true)
                .await
                .expect("sign in")
                .is_none()
        );
        assert!(
            cx.users
                .authenticate_user("dana", "directory", "127.0.0.1", true)
                .await
                .expect("sign in")
                .is_some()
        );
    }

    #[test]
    fn registered_plugins_carry_each_extensions_seed_config_and_pages() {
        let extensions = builtin_extensions();
        assert_eq!(extensions.len(), 8);
        let plugins = registered_plugins(&extensions);
        assert_eq!(plugins.len(), extensions.len());
        for (plugin, ext) in plugins.iter().zip(&extensions) {
            assert_eq!(plugin.descriptor.id, ext.id());
            assert!(
                serde_json::from_slice::<serde_json::Value>(&plugin.default_config)
                    .expect("seed config is JSON")
                    .is_object(),
                "{} must seed an object config",
                plugin.descriptor.name
            );
            assert_eq!(plugin.config_pages.len(), ext.config_pages().len());
        }
    }

    #[test]
    fn extension_ids_are_unique() {
        let ids: std::collections::HashSet<Uuid> =
            builtin_extensions().iter().map(|e| e.id()).collect();
        assert_eq!(ids.len(), 8, "plugin ids double as /Plugins keys");
    }

    #[tokio::test]
    async fn ldap_auth_is_listed_under_the_upstream_guid_and_off_by_default() {
        let id = Uuid::parse_str("958aad66-3784-4d2a-b89a-a7b6fab6e25c").expect("guid");
        let ldap = builtin_extensions()
            .into_iter()
            .find(|e| e.id() == id)
            .expect("LDAP-Auth is a built-in extension");
        let descriptor = ldap.descriptor();
        assert_eq!(descriptor.name, "LDAP-Auth");
        assert!(
            !descriptor.enabled,
            "D3: disabled until an admin enables it"
        );
        // It contributes the sign-in provider under upstream's name and id,
        // which stays out of `GET /Auth/Providers` while the plugin is off.
        let (cx, users) = context_with_users().await;
        let providers = ldap.auth_providers(&cx);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].name(), "LDAP-Authentication");
        assert_eq!(
            providers[0].id(),
            "Jellyfin.Plugin.LDAP_Auth.LdapAuthenticationProviderPlugin"
        );
        assert!(!providers[0].is_enabled().await.expect("enabled"));
        assert!(
            providers[0].counts_failed_passwords(),
            "a refused password counts toward lockout, as upstream's"
        );
        register_auth_providers(std::slice::from_ref(&ldap), &cx, users.as_ref());
        let listed: Vec<Option<String>> = cx
            .users
            .get_authentication_providers()
            .await
            .expect("list")
            .into_iter()
            .map(|pair| pair.name)
            .collect();
        assert_eq!(listed, [Some("Default".to_owned())]);
        // And the password-reset provider, under the same name and id, which
        // stays out of `GET /Auth/PasswordResetProviders` while it is off.
        let reset = ldap.password_reset_providers(&cx);
        assert_eq!(reset.len(), 1);
        assert_eq!(reset[0].name(), "LDAP-Authentication");
        assert_eq!(
            reset[0].id(),
            "Jellyfin.Plugin.LDAP_Auth.LdapAuthenticationProviderPlugin"
        );
        assert!(!reset[0].is_enabled().await.expect("enabled"));
        let listed: Vec<Option<String>> = cx
            .users
            .get_password_reset_providers()
            .await
            .expect("list")
            .into_iter()
            .map(|pair| pair.name)
            .collect();
        assert_eq!(listed, [Some("Default Password Reset Provider".to_owned())]);
        // `LdapProfileImageSyncTask`, as upstream names and schedules it.
        let tasks = ldap.tasks(&cx);
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0];
        assert_eq!(task.key(), "LdapProfileImageSync");
        assert_eq!(task.name(), "LDAP - Synchronize profile images");
        assert_eq!(
            task.description(),
            "Synchronizes user profile images from LDAP."
        );
        assert_eq!(task.category(), "Application");
        let triggers = task.default_triggers();
        assert_eq!(triggers.len(), 1);
        assert_eq!(
            triggers[0].type_,
            ferrofin_model::tasks::TaskTriggerInfoType::IntervalTrigger
        );
        assert_eq!(triggers[0].interval_ticks, Some(24 * 3600 * 10_000_000));
    }

    #[test]
    fn single_sign_on_is_listed_under_its_own_guid_off_by_default_with_a_page() {
        let sso = builtin_extensions()
            .into_iter()
            .find(|e| e.descriptor().name == "Single Sign-On")
            .expect("Single Sign-On is a built-in extension");
        // D15: a Ferrofin identity, never the community SSO-Auth plugin's.
        assert_eq!(
            sso.id(),
            Uuid::parse_str("67a29a1d-e02b-4aaa-bba0-4b2275e765d0").expect("guid")
        );
        assert_ne!(
            sso.id(),
            Uuid::parse_str("505ce9d1-d916-42fa-86ca-673ef241d7df").expect("guid")
        );
        assert!(
            !sso.descriptor().enabled,
            "D1: off until an admin enables it"
        );
        assert_eq!(sso.config_pages().len(), 1, "its settings page");
    }

    #[tokio::test]
    async fn disable_extensions_keeps_only_the_ferrofin_settings() {
        let ids = |extensions: Vec<Arc<dyn Extension>>| -> Vec<Uuid> {
            extensions.iter().map(|e| e.id()).collect()
        };
        assert_eq!(
            ids(registered_extensions(false)),
            ids(builtin_extensions()),
            "unset, every extension is registered"
        );
        let kept = registered_extensions(true);
        assert_eq!(ids(kept.clone()), vec![ferrofin_settings::EXTENSION_ID]);
        // Nothing of it can fire inside a measurement window.
        let cx = context().await;
        assert!(kept[0].tasks(&cx).is_empty());
        assert!(kept[0].media_segment_providers(&cx).is_empty());
        assert!(kept[0].auth_providers(&cx).is_empty());
        assert!(kept[0].password_reset_providers(&cx).is_empty());
    }

    #[tokio::test]
    async fn register_tasks_registers_every_extensions_tasks() {
        let cx = context().await;
        let extensions = builtin_extensions();
        let expected: Vec<String> = extensions
            .iter()
            .flat_map(|e| e.tasks(&cx))
            .map(|t| t.key().to_owned())
            .collect();
        assert!(!expected.is_empty(), "{expected:?}");

        let tasks = FerrofinTaskManager::new();
        register_tasks(&extensions, &cx, &tasks);
        let registered: std::collections::HashSet<String> = tasks
            .get_tasks()
            .await
            .expect("tasks")
            .into_iter()
            .filter_map(|t| t.key)
            .collect();
        for key in expected {
            assert!(registered.contains(&key), "{key} was not registered");
        }
    }
}
