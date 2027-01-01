//! Shared test support for the ferrofin-wasm integration tests: stub
//! managers (an always-enabled plugin manager, a one-movie library, a
//! recording segment store) and a loopback one-shot HTTP server.
#![allow(dead_code)] // each test binary uses a subset

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use uuid::Uuid;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities::{ImageType, MediaStreamType};
use ferrofin_model::entities_media::MediaStream;
use ferrofin_model::media_segments::{MediaSegmentDto, MediaSegmentType};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::LibraryManager;
use ferrofin_traits::media_segments::MediaSegmentManager;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::plugins::{PluginDescriptor, PluginImage, PluginManager};
use ferrofin_wasm::TEST_FIXTURE_WAT;
use ferrofin_wasm::bindings::HostState;
use ferrofin_wasm::capabilities::Collaborators;

/// A one-shot loopback HTTP server: returns (url, join-handle yielding the
/// raw request bytes). Responds with `status` and `body`.
pub fn one_shot_http(
    status: &'static str,
    body: &'static [u8],
) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = vec![0_u8; 65536];
        let n = stream.read(&mut request).expect("read request");
        request.truncate(n);
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nx-demo: yes\r\nconnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        request
    });
    (format!("http://{addr}/hook"), handle)
}

/// The real plugin manager over `plugins` installed in `dir`, able to
/// uninstall them; its own state goes in `dir/manager`.
pub fn installed_plugins(
    dir: &std::path::Path,
    plugins: Vec<ferrofin_traits::plugins::RegisteredPlugin>,
) -> ferrofin_core::plugin_manager::FerrofinPluginManager {
    ferrofin_core::plugin_manager::FerrofinPluginManager::new(plugins, dir.join("manager"))
        .with_installer(
            dir.to_path_buf(),
            Arc::new(ferrofin_wasm::WasmArtifactValidator::new(
                &ferrofin_wasm::WasmSettings::default(),
            )),
            Arc::new(NoLifecycle),
        )
}

/// A lifecycle that never restarts anything.
struct NoLifecycle;

#[async_trait::async_trait]
impl ferrofin_core::system_manager::LifecycleController for NoLifecycle {
    async fn stop(&self, _restart: bool) -> Result<(), ServiceError> {
        Ok(())
    }
    fn has_pending_restart(&self) -> bool {
        false
    }
    fn mark_restart_required(&self) {}
    fn is_shutting_down(&self) -> bool {
        false
    }
}

/// A plugin manager stub: every plugin enabled, canned config JSON.
pub struct EnabledStub(pub Vec<u8>);

#[async_trait::async_trait]
impl PluginManager for EnabledStub {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok(Some(PluginDescriptor {
            id,
            enabled: true,
            ..PluginDescriptor::default()
        }))
    }
    async fn enable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn disable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn remove_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_plugin_configuration(&self, _id: Uuid) -> Result<Vec<u8>, ServiceError> {
        Ok(self.0.clone())
    }
    async fn set_plugin_configuration(
        &self,
        _id: Uuid,
        _config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn plugin_image(&self, _id: Uuid) -> Result<Option<PluginImage>, ServiceError> {
        Ok(None)
    }
    async fn get_repositories(
        &self,
    ) -> Result<Vec<ferrofin_model::updates::RepositoryInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn set_repositories(
        &self,
        _repositories: Vec<ferrofin_model::updates::RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn list_packages(
        &self,
    ) -> Result<Vec<ferrofin_model::updates::PackageInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

/// Library stub: records the query, returns one canned movie row. Only
/// `get_item_list` (from `query-items` and the analysis pass) and
/// `get_item_ids` (the analysis pass) are reachable; everything else
/// panics. `seen` holds the last filter query: a lookup by id, the analysis
/// pass loading a page, does not replace it.
pub struct OneMovieLibrary {
    pub seen: Mutex<Option<InternalItemsQuery>>,
}

/// The user whose visibility check a [`OneMovieLibrary`] never answers; every
/// other one may open every item.
pub const STALLED_USER: Uuid = Uuid::from_u128(0x5_7a11);

/// The collection a [`StubCollections`] makes, which a [`OneMovieLibrary`] has.
pub const STUB_COLLECTION: Uuid = Uuid::from_u128(0x1212_1212_3434_5656_7878_9090_9090_9090);

/// The ids of the items a [`OneMovieLibrary`] was asked to refresh, in the
/// test process that asked.
pub static QUEUED_REFRESHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl LibraryManager for OneMovieLibrary {
    async fn get_item_by_id(&self, _id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
        // The box set a `StubCollections` makes.
        if _id == STUB_COLLECTION {
            return Ok(Some(item_row(_id, "Set", BaseItemKind::BoxSet)));
        }
        // The canned movie, for the id it advertises; None otherwise (the
        // analysis capabilities resolve items through this).
        if _id.to_string() != "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01" {
            return Ok(None);
        }
        Ok(Some(BaseItemEntity {
            id: "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF01".to_owned(),
            name: Some("Big Buck Bunny".to_owned()),
            type_: ferrofin_core::item_type_lookup::stored_type_name(
                ferrofin_model::data::BaseItemKind::Movie,
            )
            .unwrap()
            .to_owned(),
            path: Some("/media/movies/bbb.mkv".to_owned()),
            run_time_ticks: Some(5_000_000_000),
            ..BaseItemEntity::default()
        }))
    }
    async fn is_item_visible_standalone(
        &self,
        _item: &BaseItemEntity,
        user: &UserEntity,
    ) -> Result<bool, ServiceError> {
        if user.id.eq_ignore_ascii_case(&STALLED_USER.to_string()) {
            std::future::pending::<()>().await;
        }
        Ok(true)
    }
    async fn queue_item_refresh(
        &self,
        item: &BaseItemEntity,
        _options: &ferrofin_traits::providers::MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        QUEUED_REFRESHES.lock().unwrap().push(item.id.clone());
        Ok(())
    }
    async fn query_items(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_item_ids(&self, query: &InternalItemsQuery) -> Result<Vec<Uuid>, ServiceError> {
        *self.seen.lock().unwrap() = Some(query.clone());
        Ok(vec![
            Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01").unwrap(),
        ])
    }
    async fn get_item_list(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        // A lookup by id is the analysis pass loading a page of the ids it
        // queried: `seen` keeps that query.
        if query.item_ids.is_empty() {
            *self.seen.lock().unwrap() = Some(query.clone());
        }
        let entity = BaseItemEntity {
            id: "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF01".to_owned(),
            name: Some("Big Buck Bunny".to_owned()),
            type_: ferrofin_core::item_type_lookup::stored_type_name(
                ferrofin_model::data::BaseItemKind::Movie,
            )
            .unwrap()
            .to_owned(),
            path: Some("/media/movies/bbb.mkv".to_owned()),
            run_time_ticks: Some(5_000_000_000),
            ..BaseItemEntity::default()
        };
        Ok(vec![entity])
    }
    async fn get_latest_item_list(
        &self,
        _query: &InternalItemsQuery,
        _collection_type: ferrofin_model::data::CollectionType,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!("stub")
    }
    async fn provider_ids_for_items(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<(String, String)>>, ServiceError> {
        let ids = [("Tmdb", "12345"), ("Imdb", "tt1")];
        let ids = ids.map(|(name, id)| (name.to_owned(), id.to_owned()));
        Ok(item_ids.iter().map(|id| (*id, ids.to_vec())).collect())
    }
    async fn update_items(
        &self,
        _items: &[BaseItemEntity],
        _parent_id: Option<Uuid>,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn delete_item(
        &self,
        _id: Uuid,
        _options: &ferrofin_traits::options::DeleteOptions,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn get_people(
        &self,
        _query: &ferrofin_traits::options::InternalPeopleQuery,
    ) -> Result<Vec<ferrofin_db::entities::base_items::PeopleEntity>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_people_names(
        &self,
        _query: &ferrofin_traits::options::InternalPeopleQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_count(&self, _query: &InternalItemsQuery) -> Result<i32, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_item_counts(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_genres(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!("stub")
    }
    async fn get_studios(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!("stub")
    }
    async fn get_artists(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!("stub")
    }
    async fn get_music_genres(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!("stub")
    }
    async fn get_album_artists(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!("stub")
    }
    async fn get_query_filters_legacy(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_media_stream_languages(
        &self,
        _stream_type: ferrofin_model::entities::MediaStreamType,
        _query: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!("stub")
    }
    async fn queue_library_scan(&self) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
}

/// Segment stub: records deletes and creates.
#[derive(Default)]
pub struct RecordingSegments {
    /// How many more segments than one every item has.
    pub more: Mutex<usize>,
    pub deleted: Mutex<Vec<(Uuid, String)>>,
    pub created: Mutex<Vec<(MediaSegmentDto, String)>>,
    /// A plugin uninstalled just before a producer's output is kept, which is
    /// after the write passed the host's installed-and-enabled check.
    pub uninstalls: Option<(Arc<dyn PluginManager>, Uuid)>,
    /// A run stopped as a producer's output is kept, the n-th one kept here.
    pub stops: Option<(ferrofin_core::TaskProgress, usize)>,
}

#[async_trait::async_trait]
impl MediaSegmentManager for RecordingSegments {
    async fn is_type_supported(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
        Ok(true)
    }
    async fn create_segment(
        &self,
        segment: &MediaSegmentDto,
        segment_provider_id: &str,
    ) -> Result<MediaSegmentDto, ServiceError> {
        self.created
            .lock()
            .unwrap()
            .push((segment.clone(), segment_provider_id.to_owned()));
        Ok(segment.clone())
    }
    async fn delete_segment(&self, _segment_id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn delete_segments(&self, _item_id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn delete_provider_segments(
        &self,
        item_id: Uuid,
        provider_id: &str,
        _type_filter: Option<MediaSegmentType>,
    ) -> Result<(), ServiceError> {
        self.deleted
            .lock()
            .unwrap()
            .push((item_id, provider_id.to_owned()));
        Ok(())
    }
    async fn replace_loaded_producer_segments(
        &self,
        item_id: Uuid,
        provider: Arc<dyn ferrofin_traits::media_segments::MediaSegmentProvider>,
        segments: &[MediaSegmentDto],
    ) -> Result<(), ServiceError> {
        if let Some((plugins, id)) = &self.uninstalls {
            plugins.remove_plugin(*id).await?;
        }
        if let Some((run, nth)) = &self.stops
            && self.deleted.lock().unwrap().len() + 1 == *nth
        {
            run.cancel_token().cancel();
            // The run must let go of the call, not see it finish first.
            while !run.was_stopped() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }
        provider.cache_segments(item_id, segments).await?;
        let id = ferrofin_traits::media_segments::media_segment_provider_id(provider.name());
        self.replace_producer_segments(item_id, &id, None, segments)
            .await
    }
    async fn get_segments(
        &self,
        item_id: Uuid,
        type_filter: Option<&[MediaSegmentType]>,
        filter_by_provider: bool,
    ) -> Result<Vec<MediaSegmentDto>, ServiceError> {
        // Every type, of the providers the library uses.
        assert_eq!((type_filter, filter_by_provider), (None, true));
        let intro = MediaSegmentDto {
            id: Uuid::nil(),
            item_id,
            type_: MediaSegmentType::Intro,
            start_ticks: 50_000_000,
            end_ticks: 900_000_000,
        };
        Ok(vec![intro; 1 + *self.more.lock().unwrap()])
    }
    async fn has_segments(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
        Ok(false)
    }
    async fn get_supported_providers(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_traits::media_segments::MediaSegmentProviderInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

// ── stubs for the user/tv collaborator seams (0.3.0 capabilities) ──
#[allow(unused_imports)]
use ferrofin_db::entities::base_items::BaseItemEntity as _StubBI;
use ferrofin_db::entities::users::UserEntity;
#[allow(unused_imports)]
use ferrofin_model::configuration::UserConfiguration;
#[allow(unused_imports)]
use ferrofin_model::dto::NameIdPair;
#[allow(unused_imports)]
use ferrofin_model::dto::{BaseItemDto, UpdateUserItemDataDto, UserDto, UserItemDataDto};
#[allow(unused_imports)]
use ferrofin_model::querying::QueryResult;
#[allow(unused_imports)]
use ferrofin_model::users::UserPolicy;
#[allow(unused_imports)]
use ferrofin_traits::options::DtoOptions;
#[allow(unused_imports)]
use ferrofin_traits::tv::NextUpQuery;

/// Panic-on-call stub — only the methods a test exercises matter.
pub struct StubUsers;

#[async_trait::async_trait]
impl ferrofin_traits::library::UserManager for StubUsers {
    /// One more than `users` lists.
    async fn get_users(&self) -> Result<Vec<UserEntity>, ServiceError> {
        Ok((0..=10_000)
            .map(|n| test_user(Uuid::from_u128(n)))
            .collect())
    }
    async fn initialize(&self) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn get_user_by_id(&self, _id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        Ok(Some(test_user(_id)))
    }
    async fn get_first_user(&self) -> Result<Option<UserEntity>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_user_by_name(&self, _name: &str) -> Result<Option<UserEntity>, ServiceError> {
        unimplemented!("stub")
    }
    async fn rename_user(
        &self,
        _user_id: Uuid,
        _old_name: &str,
        _new_name: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn update_user(&self, _user: &UserEntity) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn create_user(&self, _name: &str) -> Result<UserEntity, ServiceError> {
        unimplemented!("stub")
    }
    async fn delete_user(&self, _user_id: Uuid) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn reset_password(&self, _user_id: Uuid) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn change_password(
        &self,
        _user_id: Uuid,
        _new_password: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn authenticate_user(
        &self,
        _username: &str,
        _password: &str,
        _remote_endpoint: &str,
        _is_user_session: bool,
    ) -> Result<Option<UserEntity>, ServiceError> {
        unimplemented!("stub")
    }
    async fn ensure_sign_in_allowed(
        &self,
        _user: &UserEntity,
        _remote_endpoint: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn get_authentication_providers(&self) -> Result<Vec<NameIdPair>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_password_reset_providers(&self) -> Result<Vec<NameIdPair>, ServiceError> {
        unimplemented!("stub")
    }
    /// Nobody in particular, without a policy.
    async fn get_user_dto(
        &self,
        _user: &UserEntity,
        _server_id: Option<String>,
    ) -> Result<UserDto, ServiceError> {
        Ok(UserDto {
            policy: None,
            ..Default::default()
        })
    }
    async fn update_configuration(
        &self,
        _user_id: Uuid,
        _config: &UserConfiguration,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn update_policy(
        &self,
        _user_id: Uuid,
        _policy: &UserPolicy,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn clear_profile_image(&self, _user: &UserEntity) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
}

/// A server's configuration with nothing changed.
pub async fn server_configuration() -> Arc<ferrofin_core::FerrofinServerConfigurationManager> {
    let dir = tempfile::tempdir().unwrap();
    let [data, log, config, cache, web] =
        ["data", "log", "config", "cache", "web"].map(|name| dir.path().join(name));
    let paths = ferrofin_core::FerrofinServerApplicationPaths::new(data, log, config, cache, web);
    let config = ferrofin_core::FerrofinServerConfigurationManager::load(Arc::new(paths));
    Arc::new(config.await.unwrap())
}

/// An update that marks an item played.
pub fn watched() -> ferrofin_wasm::bindings::types::UserDataUpdate {
    ferrofin_wasm::bindings::types::UserDataUpdate {
        played: Some(true),
        favorite: None,
        playback_position_ticks: None,
        last_played_date: None,
        play_count: None,
        likes: None,
    }
}

/// Panic-on-call stub — only the methods a test exercises matter. A save
/// succeeds and keeps nothing.
pub struct StubUserData;

#[async_trait::async_trait]
impl ferrofin_traits::library::UserDataManager for StubUserData {
    async fn save_user_data(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
        _user_data: &UpdateUserItemDataDto,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_user_data_dto(
        &self,
        _item_id: Uuid,
        _user_id: Uuid,
    ) -> Result<Option<UserItemDataDto>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_user_data_batch(
        &self,
        _item_ids: &[Uuid],
        _user_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
        unimplemented!("stub")
    }
    async fn update_play_state(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
        _reported_position_ticks: Option<i64>,
    ) -> Result<bool, ServiceError> {
        unimplemented!("stub")
    }
    async fn mark_played(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
        _date_played: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<UserItemDataDto, ServiceError> {
        unimplemented!("stub")
    }
    async fn mark_unplayed(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
    ) -> Result<UserItemDataDto, ServiceError> {
        unimplemented!("stub")
    }
    async fn reset_playback_stream_selections(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
}

/// Projects every row as an item with one credit, a poster and two backdrops,
/// two files and, for a user, one watch state, and keeps the user each page was
/// projected for.
#[derive(Default)]
pub struct StubDto {
    pub users: Mutex<Vec<Option<String>>>,
}

#[async_trait::async_trait]
impl ferrofin_traits::dto::DtoService for StubDto {
    async fn get_base_item_dto(
        &self,
        _item: &BaseItemEntity,
        _options: &DtoOptions,
        _user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
    ) -> Result<BaseItemDto, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_base_item_dtos(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
        _skip_visibility_check: bool,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        self.users.lock().unwrap().push(user.map(|u| u.id.clone()));
        let credit = ferrofin_model::dto::BaseItemPerson {
            name: Some("Kristen Wiig".to_owned()),
            role: Some(String::new()),
            id: Uuid::nil(),
            type_: ferrofin_model::data::PersonKind::Actor,
            primary_image_tag: None,
            image_blur_hashes: None,
        };
        let stream = |stream_type, codec: &str| MediaStream {
            stream_type,
            codec: Some(codec.to_owned()),
            language: Some("eng".to_owned()),
            ..MediaStream::default()
        };
        let version = |name: &str, media_streams| MediaSourceInfo {
            name: Some(name.to_owned()),
            path: Some(format!("/media/{name}.mkv")),
            container: Some("mkv".to_owned()),
            size: Some(7_000_000_000),
            bitrate: Some(9_000_000),
            media_streams,
            ..MediaSourceInfo::default()
        };
        let atmos = MediaStream {
            channels: Some(8),
            profile: Some("Dolby TrueHD + Dolby Atmos".to_owned()),
            ..stream(MediaStreamType::Audio, "truehd")
        };
        let hdr = MediaStream {
            width: Some(3840),
            height: Some(2160),
            profile: Some("Main 10".to_owned()),
            color_transfer: Some("smpte2084".to_owned()),
            ..stream(MediaStreamType::Video, "hevc")
        };
        let versions = vec![
            version("Secret cut", vec![hdr, atmos]),
            version("Theatrical", vec![stream(MediaStreamType::Subtitle, "srt")]),
        ];
        Ok(items
            .iter()
            .map(|item| BaseItemDto {
                id: Uuid::parse_str(&item.id).unwrap(),
                name: item.name.clone(),
                people: Some(vec![credit.clone()]),
                image_tags: Some([(ImageType::Primary, "p1".to_owned())].into()),
                backdrop_image_tags: Some(vec!["b2".to_owned(), "b1".to_owned()]),
                media_sources: Some(versions.clone()),
                chapters: Some(vec![ferrofin_model::entities_media::ChapterInfo {
                    start_position_ticks: 600_000_000,
                    name: Some("The heist".to_owned()),
                    image_path: Some("/cache/chapter.jpg".to_owned()),
                    image_tag: Some("c1".to_owned()),
                    ..Default::default()
                }]),
                collection_type: Some(ferrofin_model::data::CollectionType::movies),
                user_data: user
                    .filter(|_| options.enable_user_data)
                    .map(|_| UserItemDataDto {
                        rating: None,
                        played_percentage: None,
                        unplayed_item_count: None,
                        playback_position_ticks: 1230,
                        play_count: 2,
                        is_favorite: true,
                        likes: Some(false),
                        last_played_date: Some("2026-12-24T20:15:00Z".parse().unwrap()),
                        played: true,
                        key: String::new(),
                        item_id: Uuid::nil(),
                    }),
                ..BaseItemDto::default()
            })
            .collect())
    }
}

/// Panic-on-call stub — only the methods a test exercises matter.
pub struct StubTv;

#[async_trait::async_trait]
impl ferrofin_traits::tv::TvSeriesManager for StubTv {
    async fn get_next_up(
        &self,
        _query: &NextUpQuery,
        _options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError> {
        Ok(QueryResult {
            items: vec![BaseItemDto {
                id: Uuid::parse_str("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF01").unwrap(),
                ..BaseItemDto::default()
            }],
            total_record_count: 1,
            start_index: 0,
        })
    }
}

/// A minimal-but-complete user entity for user-scoped query tests.
#[must_use]
pub fn test_user(id: Uuid) -> UserEntity {
    UserEntity {
        id: id.to_string(),
        audio_language_preference: None,
        authentication_provider_id: String::new(),
        cast_receiver_id: None,
        display_collections_view: false,
        display_missing_episodes: false,
        enable_auto_login: false,
        enable_local_password: false,
        enable_next_episode_auto_play: false,
        enable_user_preference_access: false,
        hide_played_in_latest: false,
        internal_id: 0,
        invalid_login_attempt_count: 0,
        last_activity_date: None,
        last_login_date: None,
        login_attempts_before_lockout: None,
        max_active_sessions: 0,
        max_parental_rating_score: None,
        max_parental_rating_sub_score: None,
        must_update_password: false,
        password: Some("hashed".to_owned()),
        password_reset_provider_id: String::new(),
        play_default_audio_track: false,
        remember_audio_selections: false,
        remember_subtitle_selections: false,
        remote_client_bitrate_limit: None,
        row_version: 0,
        subtitle_language_preference: None,
        subtitle_mode: 0,
        sync_play_access: 0,
        username: "plugin-test-user".to_owned(),
        normalized_username: "PLUGIN-TEST-USER".to_owned(),
    }
}

/// A recording extractor: returns a deterministic tone/frame so capability
/// tests can assert caps + plumbing without ffmpeg.
#[derive(Default)]
pub struct StubExtractor {
    /// The (path, start, duration) of the last audio request.
    pub last_audio: Mutex<Option<(String, f64, f64)>>,
}

#[async_trait::async_trait]
impl ferrofin_traits::media_analysis::MediaExtractor for StubExtractor {
    async fn extract_audio(
        &self,
        path: &str,
        start_seconds: f64,
        duration_seconds: f64,
        spec: ferrofin_traits::media_analysis::AudioSpec,
    ) -> Result<Vec<i16>, ServiceError> {
        *self.last_audio.lock().unwrap() = Some((path.to_owned(), start_seconds, duration_seconds));
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // bounded test durations
        let samples =
            (duration_seconds * f64::from(spec.sample_rate)) as usize * usize::from(spec.channels);
        Ok(vec![7i16; samples.min(1024)])
    }

    async fn extract_subtitle(
        &self,
        _path: &str,
        stream_index: u32,
    ) -> Result<Vec<u8>, ServiceError> {
        Ok(format!("1\n00:00:00,000 --> 00:00:01,000\nstream {stream_index}\n").into_bytes())
    }

    async fn extract_frames(
        &self,
        _path: &str,
        timestamps_seconds: &[f64],
        max_dimension: u32,
        jpeg: bool,
    ) -> Result<Vec<ferrofin_traits::media_analysis::ExtractedFrame>, ServiceError> {
        Ok(timestamps_seconds
            .iter()
            .map(|&t| ferrofin_traits::media_analysis::ExtractedFrame {
                seconds: t,
                width: max_dimension,
                height: max_dimension,
                jpeg,
                data: vec![0u8; 16],
            })
            .collect())
    }
}

/// Stream stub: one audio + one video row for any item.
pub struct StubStreams;

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl ferrofin_traits::persistence::MediaStreamRepository for StubStreams {
    async fn get_media_streams(
        &self,
        filter: &ferrofin_traits::persistence::MediaStreamQuery,
    ) -> Result<Vec<ferrofin_db::entities::base_items::MediaStreamInfoEntity>, ServiceError> {
        let mut audio = ferrofin_db::entities::base_items::MediaStreamInfoEntity {
            item_id: filter.item_id.to_string(),
            ..Default::default()
        };
        audio.stream_type = 0;
        let mut video = audio.clone();
        video.stream_type = 1;
        Ok(vec![audio, video])
    }

    async fn get_media_stream_languages(
        &self,
        _stream_type: ferrofin_model::entities::MediaStreamType,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!("stub")
    }

    async fn save_media_streams(
        &self,
        _item_id: Uuid,
        _streams: &[ferrofin_db::entities::base_items::MediaStreamInfoEntity],
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }

    async fn get_media_streams_batch(
        &self,
        _item_ids: &[Uuid],
    ) -> Result<
        std::collections::HashMap<
            Uuid,
            Vec<ferrofin_db::entities::base_items::MediaStreamInfoEntity>,
        >,
        ServiceError,
    > {
        unimplemented!("stub")
    }
}

/// Like [`EnabledStub`] but every plugin reads as DISABLED.
/// A plugin manager stub: every plugin enabled, canned config JSON.
pub struct DisabledStub(pub Vec<u8>);

#[async_trait::async_trait]
impl PluginManager for DisabledStub {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok(Some(PluginDescriptor {
            id,
            enabled: false,
            ..PluginDescriptor::default()
        }))
    }
    async fn enable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn disable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn remove_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_plugin_configuration(&self, _id: Uuid) -> Result<Vec<u8>, ServiceError> {
        Ok(self.0.clone())
    }
    async fn set_plugin_configuration(
        &self,
        _id: Uuid,
        _config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn plugin_image(&self, _id: Uuid) -> Result<Option<PluginImage>, ServiceError> {
        Ok(None)
    }
    async fn get_repositories(
        &self,
    ) -> Result<Vec<ferrofin_model::updates::RepositoryInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn set_repositories(
        &self,
        _repositories: Vec<ferrofin_model::updates::RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn list_packages(
        &self,
    ) -> Result<Vec<ferrofin_model::updates::PackageInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

// ── G2 write-capability stubs ──
#[allow(unused_imports)]
use ferrofin_model::lyrics::{LyricDto, RemoteLyricInfoDto};
#[allow(unused_imports)]
use ferrofin_model::providers::{LyricProviderInfo, RemoteSubtitleInfo, SubtitleProviderInfo};
#[allow(unused_imports)]
use ferrofin_traits::subtitles::{SubtitleResponse, SubtitleSearchRequest};

/// Recording/panic stub for the G2 write capabilities.
#[derive(Default)]
pub struct StubLyrics {
    /// The lyrics every item has.
    pub stored: Mutex<Option<LyricDto>>,
    /// The recorded write calls (method, item-id, detail).
    pub writes: Mutex<Vec<(String, String, String)>>,
}

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl ferrofin_traits::stubs::LyricManager for StubLyrics {
    async fn get_lyrics(&self, _item_id: Uuid) -> Result<Option<LyricDto>, ServiceError> {
        Ok(self.stored.lock().unwrap().clone())
    }
    async fn search_lyrics(&self, _item_id: Uuid) -> Result<Vec<RemoteLyricInfoDto>, ServiceError> {
        unimplemented!("stub")
    }
    async fn download_lyrics(
        &self,
        _item_id: Uuid,
        _lyric_id: &str,
    ) -> Result<Option<LyricDto>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_remote_lyrics(&self, _lyric_id: &str) -> Result<Option<LyricDto>, ServiceError> {
        unimplemented!("stub")
    }
    async fn save_lyric(
        &self,
        item_id: Uuid,
        format: &str,
        lyrics: &[u8],
    ) -> Result<Option<LyricDto>, ServiceError> {
        self.writes.lock().unwrap().push((
            "lyric".into(),
            item_id.to_string(),
            format!("{format}:{}", lyrics.len()),
        ));
        Ok(None)
    }
    async fn delete_lyrics(&self, _item_id: Uuid) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn get_supported_providers(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<LyricProviderInfo>, ServiceError> {
        unimplemented!("stub")
    }
}

/// Recording/panic stub for the G2 write capabilities.
#[derive(Default)]
pub struct StubSubtitles {
    /// The recorded write calls (method, item-id, detail).
    pub writes: Mutex<Vec<(String, String, String)>>,
}

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl ferrofin_traits::subtitles::SubtitleManager for StubSubtitles {
    async fn search_subtitles(
        &self,
        _request: &SubtitleSearchRequest,
    ) -> Result<Vec<RemoteSubtitleInfo>, ServiceError> {
        unimplemented!("stub")
    }
    async fn download_subtitles(
        &self,
        _item_id: Uuid,
        _subtitle_id: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn upload_subtitle(
        &self,
        item_id: Uuid,
        response: &ferrofin_traits::subtitles::SubtitleResponse,
    ) -> Result<(), ServiceError> {
        self.writes.lock().unwrap().push((
            "subtitle".into(),
            item_id.to_string(),
            format!(
                "{}:{}:{}",
                response.language,
                response.format,
                response.content.len()
            ),
        ));
        Ok(())
    }
    async fn get_remote_subtitles(&self, _id: &str) -> Result<SubtitleResponse, ServiceError> {
        unimplemented!("stub")
    }
    async fn delete_subtitles(&self, _item_id: Uuid, _index: i32) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn drop_missing_subtitle_rows(&self, _item_id: Uuid) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn get_supported_providers(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<SubtitleProviderInfo>, ServiceError> {
        unimplemented!("stub")
    }
}

/// Keeps the entries written to the activity log.
#[derive(Default)]
pub struct RecordingActivity(pub Mutex<Vec<ferrofin_traits::activity::ActivityLogCreate>>);

#[async_trait::async_trait]
impl ferrofin_traits::activity::ActivityManager for RecordingActivity {
    async fn get_paged_result(
        &self,
        _query: &ferrofin_traits::activity::ActivityLogQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_model::activity::ActivityLogEntry>,
        ServiceError,
    > {
        unimplemented!("stub")
    }
    async fn create_entry(
        &self,
        entry: ferrofin_traits::activity::ActivityLogCreate,
    ) -> Result<(), ServiceError> {
        self.0.lock().unwrap().push(entry);
        Ok(())
    }
    async fn clean(&self, _before: chrono::DateTime<chrono::Utc>) -> Result<u64, ServiceError> {
        unimplemented!("stub")
    }
}

/// Panic-on-call stub.
pub struct StubPlaylists;

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl ferrofin_traits::collections::PlaylistManager for StubPlaylists {
    async fn get_playlist_access(
        &self,
        _playlist_id: Uuid,
        _user_id: Uuid,
    ) -> Result<ferrofin_traits::collections::PlaylistAccess, ServiceError> {
        unimplemented!("stub")
    }
    async fn create_playlist(
        &self,
        _request: &ferrofin_model::playlists::PlaylistCreationRequest,
    ) -> Result<ferrofin_model::playlists::PlaylistCreationResult, ServiceError> {
        unimplemented!("stub")
    }
    async fn update_playlist(
        &self,
        _request: &ferrofin_model::playlists::PlaylistUpdateRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn get_playlist_items(
        &self,
        _playlist_id: Uuid,
        _user_id: Uuid,
    ) -> Result<ferrofin_traits::persistence::PlaylistMembers, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_playlist_item_ids(&self, _playlist_id: Uuid) -> Result<Vec<Uuid>, ServiceError> {
        unimplemented!("stub")
    }
    async fn add_user_to_shares(
        &self,
        _request: &ferrofin_model::playlists::PlaylistUserUpdateRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn remove_user_from_shares(
        &self,
        _playlist_id: Uuid,
        _user_id: Uuid,
        _share: &ferrofin_model::entities_media::PlaylistUserPermissions,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn get_playlist_shares(
        &self,
        _playlist_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::PlaylistUserPermissions>, ServiceError> {
        unimplemented!("stub")
    }
    async fn add_item_to_playlist(
        &self,
        _playlist_id: Uuid,
        _item_ids: &[Uuid],
        _position: Option<i32>,
        _user_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn remove_item_from_playlist(
        &self,
        _playlist_id: &str,
        _entry_ids: &[String],
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn move_item(
        &self,
        _playlist_id: &str,
        _entry_id: &str,
        _new_index: i32,
        _calling_user_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn remove_playlists(&self, _user_id: Uuid) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
}

/// Recording/panic stub for the G2 write capabilities.
#[derive(Default)]
pub struct StubCollections {
    /// The recorded write calls (method, item-id, detail).
    pub writes: Mutex<Vec<(String, String, String)>>,
}

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl ferrofin_traits::collections::CollectionManager for StubCollections {
    async fn create_collection(
        &self,
        options: &ferrofin_traits::collections::CollectionCreationOptions,
    ) -> Result<BaseItemEntity, ServiceError> {
        self.writes.lock().unwrap().push((
            "create".into(),
            options.name.clone(),
            options.item_id_list.len().to_string(),
        ));
        Ok(BaseItemEntity {
            id: STUB_COLLECTION.to_string(),
            ..BaseItemEntity::default()
        })
    }
    async fn add_to_collection(
        &self,
        collection_id: Uuid,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        self.writes.lock().unwrap().push((
            "add".into(),
            collection_id.to_string(),
            item_ids.len().to_string(),
        ));
        Ok(())
    }
    async fn remove_from_collection(
        &self,
        collection_id: Uuid,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        self.writes.lock().unwrap().push((
            "remove".into(),
            collection_id.to_string(),
            item_ids.len().to_string(),
        ));
        Ok(())
    }
    async fn get_collections_containing_item(
        &self,
        _user: &ferrofin_db::entities::users::UserEntity,
        _item_id: Uuid,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_collections_folder(
        &self,
        _create_if_needed: bool,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        unimplemented!("stub")
    }

    async fn resolve_box_set_folders(
        &self,
        _location: &str,
        _folders: &[String],
    ) -> Result<Option<Vec<Uuid>>, ServiceError> {
        unimplemented!("stub")
    }
}

/// The shared WAT fixture, re-identified (`id` must stay 36 chars) and
/// upgraded from `provider-info: none` to `some({name, supported-kinds:
/// []})` — the canonical-ABI ret area gains the payload (name ptr/len, empty
/// list) and the name string lands in otherwise-unused memory at 1280.
/// Used by the load tests (name-collision guard) and the validator test
/// (install-time reserved-name refusal).
pub fn named_provider_fixture(id: &str, provider_name: &str) -> String {
    assert_eq!(id.len(), 36, "must byte-replace the 36-char fixture id");
    ferrofin_wasm::TEST_FIXTURE_WAT
        .replace("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff", id)
        .replace(
            "(data (i32.const 488) \"Movie\")",
            &format!(
                "(data (i32.const 488) \"Movie\")\n    (data (i32.const 1280) \"{provider_name}\")"
            ),
        )
        .replace(
            "    (func (export \"provider-info\") (result i32)\n      \
             (i32.store (i32.const 1184) (i32.const 0))\n      i32.const 1184)",
            &format!(
                "    (func (export \"provider-info\") (result i32)\n      \
                 (i32.store (i32.const 1184) (i32.const 1))\n      \
                 (i32.store (i32.const 1188) (i32.const 1280))\n      \
                 (i32.store (i32.const 1192) (i32.const {len}))\n      \
                 (i32.store (i32.const 1196) (i32.const 1280))\n      \
                 (i32.store (i32.const 1200) (i32.const 0))\n      \
                 i32.const 1184)",
                len = provider_name.len()
            ),
        )
}

/// What [`metadata_provider_fixture`]'s `metadata-lookup` answers, for every
/// item it is offered.
#[derive(Debug, Clone, Copy)]
pub enum LookupAnswer {
    /// `ok(some(metadata-result))`: overview [`FIXTURE_OVERVIEW`], community
    /// rating [`FIXTURE_RATING`], tagline [`FIXTURE_TAGLINE`] and the
    /// provider id `WatDb` = `w1`; every other field empty.
    Metadata,
    /// [`Metadata`](Self::Metadata)'s overview and tagline, the title
    /// [`FIXTURE_TITLE`], the premiere date [`FIXTURE_PREMIERE`], the actor
    /// [`FIXTURE_ACTOR`] playing [`FIXTURE_ROLE`], whose TMDB id is
    /// [`FIXTURE_ACTOR_ID`], and what the plugin was asked, told back: the
    /// language as the original title, the country as the sort name, the
    /// item's number as the year, its last number as the community rating, its
    /// parent's as the critics', and its series' ids as its own. For a plugin
    /// built for 0.6.0.
    Credits,
    /// `err("down")`: an orderly guest error (no trap, so the plugin's
    /// breaker never opens and every offer fails the same way).
    Down,
}

/// The overview a [`LookupAnswer::Metadata`] fixture answers with.
pub const FIXTURE_OVERVIEW: &str = "WatDb overview.";
/// The tagline a [`LookupAnswer::Metadata`] fixture answers with.
pub const FIXTURE_TAGLINE: &str = "WatDb tagline.";
/// The community rating a [`LookupAnswer::Metadata`] fixture answers with.
pub const FIXTURE_RATING: f64 = 6.5;
/// The title a [`LookupAnswer::Credits`] fixture answers with.
pub const FIXTURE_TITLE: &str = "WatDb Title";
/// The premiere date a [`LookupAnswer::Credits`] fixture answers with.
pub const FIXTURE_PREMIERE: &str = "2001-02-03";
/// The person a [`LookupAnswer::Credits`] fixture credits.
pub const FIXTURE_ACTOR: &str = "Wat Actor";
/// The role of [`FIXTURE_ACTOR`].
pub const FIXTURE_ROLE: &str = "Lead";
/// The TMDB id of [`FIXTURE_ACTOR`].
pub const FIXTURE_ACTOR_ID: &str = "77";

/// A stretch of the fixture's memory, below 4096, where its bump allocator
/// starts: an export's answer, then what it points to.
struct AnswerMemory {
    /// Its address.
    base: usize,
    bytes: Vec<u8>,
    /// Where the next string or list goes.
    free: usize,
}

/// Where [`metadata_provider_fixture`]'s `metadata-lookup` answers.
const ANSWER_AT: usize = 3648;

impl AnswerMemory {
    fn put(&mut self, at: usize, bytes: &[u8]) {
        self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn word(&mut self, at: usize, value: usize) {
        self.put(at, &u32::try_from(value).unwrap().to_le_bytes());
    }

    /// Claims `len` bytes and writes their address, then `count`, at `at`.
    fn list(&mut self, at: usize, len: usize, count: usize) -> usize {
        let start = self.free;
        self.free = (start + len).next_multiple_of(4);
        self.word(at, self.base + start);
        self.word(at + 4, count);
        start
    }

    fn text(&mut self, at: usize, text: &str) {
        let start = self.list(at, text.len(), text.len());
        self.put(start, text.as_bytes());
    }

    fn some_text(&mut self, at: usize, text: &str) {
        self.word(at, 1);
        self.text(at + 4, text);
    }

    /// A list of one (provider, id) pair.
    fn one_id(&mut self, at: usize, provider: &str, id: &str) {
        let pair = self.list(at, 16, 1);
        self.text(pair, provider);
        self.text(pair + 8, id);
    }

    /// The bytes as the text of a WAT data segment.
    fn wat(&self) -> String {
        self.bytes.iter().fold(String::new(), |mut text, b| {
            write!(text, "\\{b:02x}").unwrap();
            text
        })
    }
}

/// A NAMED metadata provider built from the shared WAT fixture: its
/// `provider-info` is `some({name: provider_name, supported-kinds:
/// [kind]})` and its `metadata-lookup` answers as `answer` says.
///
/// Canonical-ABI layout of the `result<option<metadata-result>, string>`,
/// from [`ANSWER_AT`] (8-aligned, the record carries an f64): the result's
/// tag at 0; `ok` → the option's tag at 8, the record at 16; `err` → the
/// string at 8. The offsets of the record's fields are named below.
pub fn metadata_provider_fixture(
    id: &str,
    provider_name: &str,
    kind: &str,
    answer: LookupAnswer,
) -> String {
    assert_eq!(id.len(), 36, "must byte-replace the 36-char fixture id");
    let mut memory = AnswerMemory {
        base: ANSWER_AT,
        bytes: vec![0; 4096 - ANSWER_AT],
        free: 200, // past the record's 184 bytes
    };
    if let LookupAnswer::Down = answer {
        memory.word(0, 1);
        memory.text(8, "down");
    } else {
        memory.word(8, 1);
        memory.some_text(16, FIXTURE_OVERVIEW); // overview
        memory.word(40, 1); // community-rating
        memory.put(48, &FIXTURE_RATING.to_le_bytes());
        memory.some_text(72, FIXTURE_TAGLINE); // tagline
    }
    // Copies what the request says into the answer.
    let mut told_back = String::new();
    match answer {
        LookupAnswer::Down => {}
        LookupAnswer::Metadata => memory.one_id(64, "WatDb", "w1"), // provider-ids
        LookupAnswer::Credits => {
            memory.some_text(124, FIXTURE_TITLE); // name
            memory.word(136, 1); // original-title
            memory.word(148, 1); // sort-name
            memory.some_text(160, FIXTURE_PREMIERE); // premiere-date
            let person = memory.list(192, 48, 1); // people
            memory.text(person, FIXTURE_ACTOR);
            memory.some_text(person + 8, FIXTURE_ROLE);
            memory.text(person + 20, "Actor");
            memory.one_id(person + 28, "Tmdb", FIXTURE_ACTOR_ID);
            let mut tell = |to: usize, value: &str| {
                let to = ANSWER_AT + to;
                write!(told_back, "(i32.store (i32.const {to}) {value})").unwrap();
            };
            let asked = |at: usize| format!("(i32.load (i32.add (local.get 0) (i32.const {at})))");
            tell(28, &asked(196)); // production-year: item.index-number, its tag
            tell(32, &asked(200)); // and its value
            tell(40, &asked(204)); // community-rating: item.index-number-end's tag
            tell(64, &asked(416)); // provider-ids: series-provider-ids
            tell(68, &asked(420));
            tell(140, &asked(400)); // original-title: language
            tell(144, &asked(404));
            tell(152, &asked(408)); // sort-name: country
            tell(156, &asked(412));
            tell(176, &asked(212)); // critic-rating: item.parent-index-number's tag
            // The two ratings' values: item.index-number-end and
            // item.parent-index-number.
            for (to, from) in [(48, 208), (184, 216)] {
                let (to, from) = (ANSWER_AT + to, asked(from));
                write!(
                    told_back,
                    "(f64.store (i32.const {to}) (f64.convert_i32_s {from}))"
                )
                .unwrap();
            }
        }
    }
    let answer = memory.wat();
    let data = format!(
        "(data (i32.const 488) \"Movie\")\n    \
         (data (i32.const 1280) \"{provider_name}\")\n    \
         (data (i32.const 1472) \"{kind}\")\n    \
         (data (i32.const {ANSWER_AT}) \"{answer}\")"
    );
    let provider_info = format!(
        "    (func (export \"provider-info\") (result i32)\n      \
         (i32.store (i32.const 1312) (i32.const 1472))\n      \
         (i32.store (i32.const 1316) (i32.const {kind_len}))\n      \
         (i32.store (i32.const 1184) (i32.const 1))\n      \
         (i32.store (i32.const 1188) (i32.const 1280))\n      \
         (i32.store (i32.const 1192) (i32.const {len}))\n      \
         (i32.store (i32.const 1196) (i32.const 1312))\n      \
         (i32.store (i32.const 1200) (i32.const 1))\n      \
         i32.const 1184)",
        len = provider_name.len(),
        kind_len = kind.len()
    );
    let lookup = format!(
        "    (func (export \"metadata-lookup\")\n      (param i32)\n      (result i32)\n      \
         {told_back}i32.const {ANSWER_AT})"
    );
    let fixture = ferrofin_wasm::TEST_FIXTURE_WAT;
    let original_lookup = "    (func (export \"metadata-lookup\")\n      (param i32)\n      \
         (result i32)\n      (i32.store (i32.const 832) (i32.const 0))\n      \
         (i32.store (i32.const 840) (i32.const 0))\n      i32.const 832)";
    let original_info = "    (func (export \"provider-info\") (result i32)\n      \
         (i32.store (i32.const 1184) (i32.const 0))\n      i32.const 1184)";
    assert!(
        fixture.contains(original_lookup) && fixture.contains(original_info),
        "the shared fixture's metadata-lookup/provider-info changed shape"
    );
    fixture
        .replace("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff", id)
        .replace("(data (i32.const 488) \"Movie\")", &data)
        .replace(original_info, &provider_info)
        .replace(original_lookup, &lookup)
}

/// `fixture`, a [`metadata_provider_fixture`], declaring the image `types` and
/// offering `images` (type, address, width) for every item. Its `remote-images`
/// tells back the language it was asked in as each image's.
pub fn offering(fixture: &str, types: &[&str], images: &[(&str, &str, Option<u32>)]) -> String {
    /// Free in the fixture, up to `searching`'s memory.
    const AT: usize = 1536;
    /// The size of an `image-candidate`.
    const IMAGE: usize = 44;
    let mut memory = AnswerMemory {
        base: AT,
        bytes: vec![0; 512],
        free: 20,
    };
    // The declared types' list at 0, the answer at 8: its tag, then its list.
    let list = memory.list(0, types.len() * 8, types.len());
    for (n, name) in types.iter().enumerate() {
        memory.text(list + n * 8, name);
    }
    let list = memory.list(12, images.len() * IMAGE, images.len());
    let mut told_back = String::new();
    for (n, (kind, url, width)) in images.iter().enumerate() {
        let image = list + n * IMAGE;
        memory.text(image, kind);
        memory.text(image + 8, url);
        if let Some(width) = width {
            memory.word(image + 16, 1);
            memory.word(image + 20, usize::try_from(*width).unwrap());
        }
        // language: the request's, after its item.
        memory.word(image + 32, 1);
        for (to, from) in [(36, 400), (40, 404)] {
            write!(
                told_back,
                "(i32.store (i32.const {}) (i32.load (i32.add (local.get 0) (i32.const {from}))))",
                AT + image + to
            )
            .unwrap();
        }
    }
    let declared: String = memory.wat().chars().take(8 * 3).collect();
    let data = format!(
        "(data (i32.const {AT}) \"{}\")\n    (data (i32.const 1204) \"{declared}\")\n    ",
        memory.wat()
    );
    let start = fixture
        .find("    (func (export \"remote-images\")")
        .expect("the export");
    let last_line = "\n      i32.const 1216)";
    let end = start + fixture[start..].find(last_line).expect("its end") + last_line.len();
    let mut out = fixture.to_owned();
    out.replace_range(
        start..end,
        &format!(
            "    {data}(func (export \"remote-images\") (param i32) (result i32)\n      \
             {told_back}i32.const {})",
            AT + 8
        ),
    );
    out
}

/// `fixture` with the `identify` world: its `remote-search` tells back what it
/// was asked in two results. The first has the title and year searched for, the
/// language as its overview, the premiere date [`FIXTURE_PREMIERE`], a poster
/// on a host the plugin does not declare, and the ids searched for; the second
/// the kind, the number and the country. Asked for `down` it answers an error,
/// for `trap` it traps, and for `spin` it never answers.
pub fn searching(fixture: &str) -> String {
    const RESULTS: usize = 2064;
    let poster = "https://elsewhere.example/a.jpg";
    let mut stores = String::new();
    let mut store = |at: usize, value: &str| {
        write!(stores, "(i32.store (i32.const {at}) {value})").unwrap();
    };
    // The request's 16 flat values, in the order of its fields.
    let asked = |n: usize| format!("(local.get {n})");
    let fixed = |n: usize| format!("(i32.const {n})");
    // The first result, 60 bytes: name, production-year, overview,
    // premiere-date, image-url, provider-ids.
    for (at, value) in [
        (0, asked(2)),
        (4, asked(3)),
        (8, asked(4)),
        (12, asked(5)),
        (16, fixed(1)),
        (20, asked(6)),
        (24, asked(7)),
        (28, fixed(1)),
        (32, fixed(2208)),
        (36, fixed(FIXTURE_PREMIERE.len())),
        (40, fixed(1)),
        (44, fixed(2224)),
        (48, fixed(poster.len())),
        (52, asked(14)),
        (56, asked(15)),
        // The second.
        (60, asked(0)),
        (64, asked(1)),
        (68, asked(10)),
        (72, asked(11)),
        (76, fixed(1)),
        (80, asked(8)),
        (84, asked(9)),
    ] {
        store(RESULTS + at, &value);
    }
    let core = format!(
        "    (data (i32.const 2200) \"down\")
    (data (i32.const 2208) \"{FIXTURE_PREMIERE}\")
    (data (i32.const 2224) \"{poster}\")
    (func (export \"remote-search\") (param {params}) (result i32)
      (if (i32.eq (local.get 3) (i32.const 4)) (then
        (if (i32.eq (i32.load8_u (local.get 2)) (i32.const 116)) (then unreachable)) ;; 't'rap
        (if (i32.eq (i32.load8_u (local.get 2)) (i32.const 115)) (then (loop $l (br $l)))) ;; 's'pin
        (if (i32.eq (i32.load8_u (local.get 2)) (i32.const 100)) (then ;; 'd'own
          (i32.store (i32.const 2048) (i32.const 1))
          (i32.store (i32.const 2052) (i32.const 2200))
          (i32.store (i32.const 2056) (i32.const 4))
          (return (i32.const 2048))))))
      {stores}
      (i32.store (i32.const 2048) (i32.const 0))
      (i32.store (i32.const 2052) (i32.const {RESULTS}))
      (i32.store (i32.const 2056) (i32.const 2))
      i32.const 2048)

",
        params = "i32 ".repeat(16)
    );
    let types = "  (type $sreq0 (record
    (field \"kind\" string) (field \"name\" string)
    (field \"production-year\" (option s32))
    (field \"language\" string) (field \"country\" string)
    (field \"index-number\" (option s32)) (field \"parent-index-number\" (option s32))
    (field \"provider-ids\" (list (tuple string string)))))
  (export $sreq \"search-request\" (type $sreq0))
  (type $sres0 (record
    (field \"name\" string) (field \"production-year\" (option s32))
    (field \"overview\" (option string)) (field \"premiere-date\" (option string))
    (field \"image-url\" (option string))
    (field \"provider-ids\" (list (tuple string string)))))
  (export $sres \"search-result\" (type $sres0))
  (func $remote-search (param \"request\" $sreq) (result (result (list $sres) (error string)))
    (canon lift (core func $i \"remote-search\") (memory (core memory $i \"memory\"))
      (realloc (core func $i \"realloc\")) string-encoding=utf8))
  (export \"remote-search\" (func $remote-search))
";
    let mut out = fixture.to_owned();
    for (before, addition) in [
        ("    ;; declared-access: ()", core.as_str()),
        ("  (export \"descriptor\" (func $descriptor))", types),
    ] {
        assert_eq!(out.matches(before).count(), 1, "{before}");
        out = out.replace(before, &format!("{addition}{before}"));
    }
    out
}

/// Stores a real movie under an isolated library path for live policy tests.
pub async fn persisted_movie_library(
    db: &ferrofin_db::Database,
    media: &std::path::Path,
    id: Uuid,
) -> Arc<dyn LibraryManager> {
    std::fs::create_dir_all(media).unwrap();
    let path = media.join("fixture.mkv");
    std::fs::write(&path, b"fixture video").unwrap();
    let movie = BaseItemEntity {
        path: Some(path.to_string_lossy().into_owned()),
        date_created: Some(chrono::Utc::now()),
        run_time_ticks: Some(5_000_000_000),
        ..item_row(id, "Policy fixture", BaseItemKind::Movie)
    };
    persisted_library(db, &[movie], None).await
}

/// The row of an item called `name`.
pub fn item_row(id: Uuid, name: &str, kind: BaseItemKind) -> BaseItemEntity {
    BaseItemEntity {
        id: ferrofin_db::store::guid_to_db(id),
        name: Some(name.to_owned()),
        type_: ferrofin_core::item_type_lookup::stored_type_name(kind)
            .unwrap()
            .to_owned(),
        ..Default::default()
    }
}

/// Stores `rows` and returns the library over them. A user's libraries are
/// found under `roots`; without them a user opens nothing.
pub async fn persisted_library(
    db: &ferrofin_db::Database,
    rows: &[BaseItemEntity],
    roots: Option<ferrofin_core::RootFolderIds>,
) -> Arc<dyn LibraryManager> {
    use ferrofin_traits::persistence::{ItemPersistenceService, ItemRepository};
    let persistence = Arc::new(ferrofin_core::FerrofinItemPersistenceService::new(
        db.clone(),
    ));
    persistence.save_items(rows).await.unwrap();
    let mut items = ferrofin_core::FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ferrofin_core::ItemTypeLookup::new()),
    );
    if let Some(roots) = roots {
        items = items.with_root_ids(roots);
    }
    let items: Arc<dyn ItemRepository> = Arc::new(items);
    let visibility = ferrofin_core::item_visibility::ItemVisibility::new(
        db.clone(),
        items.clone(),
        Arc::new(ferrofin_core::LocalizationManager::new("US")),
        "/data".to_owned(),
    );
    Arc::new(
        ferrofin_core::FerrofinLibraryManager::new(
            items,
            Arc::new(ferrofin_core::FerrofinItemCountService::new(db.clone())),
            persistence,
            Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
        )
        .with_visibility(Arc::new(visibility))
        .with_chapters(Arc::new(ferrofin_core::FerrofinChapterRepository::new(
            db.clone(),
        ))),
    )
}

/// A `query-items` query for everything on the server.
pub fn base_item_query() -> ferrofin_wasm::bindings::types::ItemQuery {
    ferrofin_wasm::bindings::types::ItemQuery {
        scope: ferrofin_wasm::bindings::types::ItemScope::Server,
        kinds: Vec::new(),
        parent_id: None,
        recursive: false,
        search_term: None,
        name: None,
        provider_ids: Vec::new(),
        studios: Vec::new(),
        tags: Vec::new(),
        person: None,
        limit: None,
        start_index: 0,
        count_total: false,
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        genres: Vec::new(),
        sort_by: None,
        sort_descending: false,
        ids: Vec::new(),
    }
}

/// `fixture` with the types of the 0.5.0 contract: its `item-summary` ends at
/// the watch position and its `metadata-result` at the end date, and
/// `metadata-lookup` takes the item and its external ids; its
/// `provider-descriptor` has no image types, and `remote-images` takes the item.
/// Its tasks have no default triggers and run in one call.
pub fn with_0_5_types(fixture: &str) -> String {
    let mut out = fixture.to_owned();
    // What stands between each pair is not in 0.5.0.
    for (after, until) in [
        (
            "(field \"playback-position-ticks\" (option s64))",
            "))\n  (export $item \"item-summary\"",
        ),
        (
            "(export $war \"web-access-rule\" (type $war0))",
            "\n  (type $meta0 (record",
        ),
        (
            "(field \"end-date\" (option string))",
            "))\n  (export $meta \"metadata-result\"",
        ),
        (
            "(field \"name\" string) (field \"supported-kinds\" (list string))",
            "))\n  (export $pd \"provider-descriptor\"",
        ),
        (
            "(field \"description\" string) (field \"category\" string)",
            "))\n  (export $task \"task-descriptor\"",
        ),
    ] {
        let start = out.find(after).expect("the last field of 0.5.0") + after.len();
        let end = out.find(until).expect("the type's end");
        out.replace_range(start..end, "");
    }
    // The second task moves up, to the end of the smaller first one.
    for at in (680..712).step_by(4) {
        let store = |at: u32| format!("(i32.store (i32.const {at}) ");
        assert!(out.contains(&store(at)), "a field of the second task");
        out = out.replace(&store(at), &store(at - 8));
    }
    for (now, then) in [
        (
            "(param $ptr i32) (param $len i32) (param $more i32) (param $cptr i32) (param $clen i32)",
            "(param $ptr i32) (param $len i32)",
        ),
        (
            "(param \"task-id\" string) (param \"cursor\" (option string))
    (result (result $step (error string)))",
            "(param \"task-id\" string) (result (result (error string)))",
        ),
    ] {
        assert!(out.contains(now), "how a task is run");
        out = out.replace(now, then);
    }
    let images = "(func $remote-images (param \"request\" $mreq)";
    assert!(out.contains(images), "the image offer's parameter");
    let out = out.replace(images, "(func $remote-images (param \"item\" $item)");
    let request = "(param \"request\" $mreq)";
    assert!(out.contains(request), "the lookup's parameter");
    out.replace(
        request,
        "(param \"item\" $item) (param \"provider-ids\" (list (tuple string string)))",
    )
}

/// `fixture` as a guest toolchain ships it: importing the `host` interface of
/// the contract `version` it was built for.
pub fn built_for(version: &str, fixture: &str) -> Vec<u8> {
    let fixture = match version {
        "0.5.0" => with_0_5_types(fixture),
        _ => fixture.to_owned(),
    };
    let imports = format!(
        "(component (import \"ferrofin:plugin/host@{version}\" \
         (instance (export \"get-config\" (func (result string)))))"
    );
    wat::parse_str(fixture.replacen("(component", &imports, 1)).expect("fixture WAT must compile")
}

/// `fixture` analyzing no item, which needs `library-background` whatever else
/// a plugin does.
pub fn analyzing_nothing(fixture: &str) -> String {
    let one = "(i32.store (i32.const 1156) (i32.const 1))";
    assert!(fixture.contains(one));
    fixture.replace(one, "(i32.store (i32.const 1156) (i32.const 0))")
}

/// `fixture`, which declares every access group, declaring `groups` instead.
pub fn declaring(fixture: &str, groups: &[&str]) -> String {
    let word = |n: usize| {
        let bytes = u32::try_from(n).unwrap().to_le_bytes();
        bytes.map(|b| format!("\\{b:02x}")).concat()
    };
    let mut at = 3200;
    let mut table = String::new();
    for group in groups {
        table += &(word(at) + &word(group.len()));
        at += group.len();
    }
    let data = [
        (3056, word(3072) + &word(groups.len())),
        (3072, table),
        (3200, groups.concat()),
    ];
    let mut out = fixture.to_owned();
    for (offset, content) in data {
        let segment = format!("(data (i32.const {offset}) \"");
        let start = out.find(&segment).expect("the fixture's segment") + segment.len();
        let end = start + out[start..].find('"').unwrap();
        out.replace_range(start..end, &content);
    }
    out
}

/// The state a plugin's store holds, with every limit wide and `collaborators`
/// behind the capabilities.
pub fn host_state(collaborators: Arc<std::sync::OnceLock<Collaborators>>) -> HostState {
    HostState {
        plugin_name: "host-impl-test".to_owned(),
        plugin_id: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff99".to_owned(),
        config_json: r#"{"k":"v"}"#.to_owned(),
        segment_policy_skipped: false,
        user_data_writes: 0,
        limits: wasmtime::StoreLimitsBuilder::new().build(),
        memory_limit_bytes: 1024 * 1024,
        http: Arc::new(
            ferrofin_wasm::capabilities::GuestHttp::new(
                std::time::Duration::from_secs(5),
                ferrofin_providers::destination::PrivateAllowList::default(),
            )
            .unwrap(),
        ),
        http_timeout: std::time::Duration::from_secs(5),
        state_path: None,
        state_total_cap: 8 * 1024 * 1024,
        write_content_cap: 2 * 1024 * 1024,
        subtitle_extract_cap: 10 * 1024 * 1024,
        egress: std::sync::Arc::new(ferrofin_wasm::capabilities::EgressPolicy::parse(&[
            "*".to_owned()
        ])),
        collaborators,
        private_http_allowed: true, // tests hit a loopback listener
        caller: ferrofin_wasm::access::Caller::Background,
        groups: ferrofin_wasm::access::Group::ALL.into(),
        rates: std::sync::Arc::default(),
        // Time left for the capability calls these tests make.
        call_deadline: std::time::Instant::now() + std::time::Duration::from_secs(600),
        wasi: HostState::empty_wasi(),
        table: wasmtime::component::ResourceTable::new(),
    }
}

/// Collections and playlists that all hold `members`. The rest panics: it runs
/// against the real managers.
#[derive(Default)]
pub struct StubRelations {
    pub members: Vec<Uuid>,
}

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl ferrofin_traits::persistence::LinkedChildrenService for StubRelations {
    async fn get_linked_children_ids(
        &self,
        _parent_id: Uuid,
        _child_type: Option<i32>,
    ) -> Result<Vec<Uuid>, ServiceError> {
        Ok(self.members.clone())
    }
    async fn find_artists(
        &self,
        _artist_names: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<BaseItemEntity>>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_manual_linked_parent_ids(
        &self,
        _child_id: Uuid,
        _parent_type: Option<BaseItemKind>,
    ) -> Result<Vec<Uuid>, ServiceError> {
        unimplemented!("stub")
    }
    async fn reroute_linked_children(
        &self,
        _from_child_id: Uuid,
        _to_child_id: Uuid,
    ) -> Result<Vec<Uuid>, ServiceError> {
        unimplemented!("stub")
    }
    async fn upsert_linked_child(
        &self,
        _parent_id: Uuid,
        _child_id: Uuid,
        _child_type: i32,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
}

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl ferrofin_traits::library::SimilarItemsManager for StubRelations {
    async fn get_similar_items(
        &self,
        _item_id: Uuid,
        _exclude_artist_ids: &[Uuid],
        _user_id: Option<Uuid>,
        _dto_options: &DtoOptions,
        _limit: Option<i32>,
    ) -> Result<Option<Vec<BaseItemEntity>>, ServiceError> {
        unimplemented!("stub")
    }
    async fn get_movie_recommendations(
        &self,
        _user_id: Option<Uuid>,
        _parent_id: Uuid,
        _category_limit: i32,
        _item_limit: i32,
        _dto_options: &DtoOptions,
    ) -> Result<Vec<ferrofin_traits::library::SimilarItemsRecommendation>, ServiceError> {
        unimplemented!("stub")
    }
}

use ferrofin_db::entities::security::DeviceEntity;
use ferrofin_model::dto::SessionInfoDto;
use ferrofin_model::session::{
    ClientCapabilities, GeneralCommand, MessageCommand, PlayRequest, PlaybackProgressInfo,
    PlaybackStartInfo, PlaybackStopInfo, PlaystateRequest, SessionMessageType, TranscodingInfo,
};
use ferrofin_traits::session::{AuthenticationRequest, AuthenticationResultData};

/// Answers these sessions to whoever asks: what a user may see of them is the
/// plugin host's to decide.
#[derive(Default)]
pub struct StubSessions(pub Vec<SessionInfoDto>, pub SentMessages);

/// The messages a [`StubSessions`] was given, each with its session.
pub type SentMessages = Arc<std::sync::Mutex<Vec<(String, MessageCommand)>>>;

#[async_trait::async_trait]
impl ferrofin_traits::session::SessionManager for StubSessions {
    async fn log_session_activity(
        &self,
        _app_name: &str,
        _app_version: &str,
        _device_id: &str,
        _device_name: &str,
        _remote_endpoint: &str,
        _user: Option<&UserEntity>,
    ) -> Result<SessionInfoDto, ServiceError> {
        unimplemented!("stub")
    }
    async fn on_playback_start(&self, _info: &PlaybackStartInfo) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn on_playback_progress(
        &self,
        _info: &PlaybackProgressInfo,
        _is_automated: bool,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn on_playback_stopped(&self, _info: &PlaybackStopInfo) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn report_session_ended(&self, _session_id: &str) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn send_general_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &GeneralCommand,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn send_message_command(
        &self,
        controlling_session_id: &str,
        session_id: &str,
        command: &MessageCommand,
    ) -> Result<(), ServiceError> {
        assert_eq!(controlling_session_id, "", "the server sends it");
        if session_id == "gone" {
            return Err(ServiceError::not_found("session gone"));
        }
        let sent = (session_id.to_owned(), command.clone());
        self.1.lock().unwrap().push(sent);
        Ok(())
    }
    async fn send_play_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &PlayRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn send_playstate_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &PlaystateRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn send_message_to_admin_sessions(
        &self,
        _message_type: SessionMessageType,
        _data: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn send_message_to_user_sessions(
        &self,
        _user_ids: &[Uuid],
        _message_type: SessionMessageType,
        _data: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn send_restart_required_notification(&self) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn add_additional_user(
        &self,
        _session_id: &str,
        _user_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn remove_additional_user(
        &self,
        _session_id: &str,
        _user_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn report_now_viewing_item(
        &self,
        _session_id: &str,
        _item_id: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn authenticate_new_session(
        &self,
        _request: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        unimplemented!("stub")
    }
    async fn authenticate_direct(
        &self,
        _request: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        unimplemented!("stub")
    }
    async fn report_capabilities(
        &self,
        _session_id: &str,
        _capabilities: &ClientCapabilities,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn report_transcoding_info(
        &self,
        _device_id: &str,
        _info: &TranscodingInfo,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn clear_transcoding_info(&self, _device_id: &str) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn get_sessions(
        &self,
        user_id: Uuid,
        _device_id: Option<&str>,
        _active_within_seconds: Option<i32>,
        _controllable_user_to_check: Option<Uuid>,
        is_api_key: bool,
    ) -> Result<Vec<SessionInfoDto>, ServiceError> {
        // Nobody's list is the whole one only to someone who may see it.
        assert_eq!(is_api_key, user_id.is_nil());
        Ok(self.0.clone())
    }
    async fn get_session_by_authentication_token(
        &self,
        _token: &str,
        _device_id: &str,
        _remote_endpoint: &str,
    ) -> Result<SessionInfoDto, ServiceError> {
        unimplemented!("stub")
    }
    async fn logout(&self, _access_token: &str) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn logout_device(&self, _device: &DeviceEntity) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn revoke_user_tokens(
        &self,
        _user_id: Uuid,
        _current_access_token: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
    async fn close_live_stream_if_needed(
        &self,
        _live_stream_id: &str,
        _session_or_play_session_id: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
}

/// The server's own image processor, keeping what it makes in `cache`.
pub fn image_processor(
    cache: &std::path::Path,
) -> Arc<dyn ferrofin_traits::drawing::ImageProcessor> {
    Arc::new(ferrofin_drawing::ImageProcessor::new(
        Arc::new(ferrofin_drawing::ImageCrateEncoder::new()),
        cache.to_string_lossy().into_owned(),
    ))
}

/// The server's own store of page rules, with every plugin enabled.
pub fn page_rules() -> Arc<dyn ferrofin_traits::page_rules::PageRuleStore> {
    Arc::new(ferrofin_core::page_rules::FerrofinPageRuleStore::new(
        Arc::new(EnabledStub(b"{}".to_vec())),
    ))
}

/// A server's user manager with the users `names`, and their ids.
pub async fn server_with_users(
    names: &[&str],
) -> (
    Arc<dyn ferrofin_traits::library::UserManager>,
    Vec<uuid::Uuid>,
) {
    use ferrofin_traits::library::UserManager as _;
    let db = ferrofin_db::test_support::test_db().await;
    let users = ferrofin_core::FerrofinUserManager::new(db);
    let mut ids = Vec::new();
    for name in names {
        let user = users.create_user(name).await.expect("a user");
        ids.push(user.id.parse().expect("an id"));
    }
    (Arc::new(users), ids)
}

/// Collaborators of stubs, on `handle`.
pub fn armed(handle: tokio::runtime::Handle) -> Collaborators {
    Collaborators {
        lyrics: std::sync::Arc::new(StubLyrics::default()),
        subtitles: std::sync::Arc::new(StubSubtitles::default()),
        collections: std::sync::Arc::new(StubCollections::default()),
        playlists: Arc::new(StubPlaylists),
        providers: Arc::new(ferrofin_providers::LocalProviderManager::new(Vec::new())),
        activity: Arc::new(RecordingActivity::default()),
        linked_children: Arc::new(StubRelations::default()),
        similar_items: Arc::new(StubRelations::default()),
        sessions: Arc::new(StubSessions::default()),
        images: image_processor(std::path::Path::new("/nonexistent")),
        page_rules: page_rules(),

        media_streams: std::sync::Arc::new(StubStreams),
        extractor: std::sync::Arc::new(StubExtractor::default()),
        analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),

        users: std::sync::Arc::new(StubUsers),
        user_data: std::sync::Arc::new(StubUserData),
        dto: std::sync::Arc::new(StubDto::default()),
        tv: std::sync::Arc::new(StubTv),
        handle,
        library: Arc::new(OneMovieLibrary {
            seen: std::sync::Mutex::new(None),
        }),
        media_segments: Arc::new(RecordingSegments::default()),
        plugins: Arc::new(EnabledStub(b"{}".to_vec())),
    }
}

/// A `run-task` branch for the fixture: 'c'fg answers err(the string `on-event`
/// kept at 2240, as ptr and len).
pub const KEPT_STRING_TASK: &str = r";; 'c'fg
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 99))
        (then
          (i32.store (i32.const 768) (i32.const 1))
          (i32.store (i32.const 772) (i32.load (i32.const 2240)))
          (i32.store (i32.const 776) (i32.load (i32.const 2244)))
          (return (i32.const 768))))
      ;; len-4 ids dispatch on the first byte";

/// `fixture` keeping the payload of the last event, which [`kept_event`] reads.
pub fn keeping_event(fixture: &str) -> String {
    fixture
        .replace(
            "(global.set $events (i32.add (global.get $events) (i32.const 1))))",
            "(i32.store (i32.const 2240) (local.get $pp))
             (i32.store (i32.const 2244) (local.get $pl)))",
        )
        .replace(";; len-4 ids dispatch on the first byte", KEPT_STRING_TASK)
}

/// The payload of the last event `plugin`, [`keeping_event`], was sent: empty
/// for none. Asked after what was sent before, which the queue keeps in order.
pub async fn kept_event(plugin: &ferrofin_wasm::LoadedPlugin) -> String {
    plugin
        .run_task_for_test("cfg".to_owned())
        .await
        .unwrap_err()
}

/// Has the same data for every user and item, counts the reads of it, and tells
/// `listener` of each save as the server's manager does.
#[derive(Default)]
pub struct AnnouncingUserData {
    pub listener: std::sync::OnceLock<Arc<dyn ferrofin_traits::library::UserDataSaveListener>>,
    favorite: std::sync::atomic::AtomicBool,
    reads: std::sync::atomic::AtomicUsize,
}

impl AnnouncingUserData {
    pub fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl ferrofin_traits::library::UserDataManager for AnnouncingUserData {
    async fn save_user_data(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
        _user_data: &UpdateUserItemDataDto,
    ) -> Result<(), ServiceError> {
        unimplemented!("saved with a reason")
    }
    async fn save_user_data_with_reason(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        user_data: &UpdateUserItemDataDto,
        _clear_likes: bool,
        reason: ferrofin_model::entities::UserDataSaveReason,
    ) -> Result<(), ServiceError> {
        if let Some(favorite) = user_data.is_favorite {
            self.favorite
                .store(favorite, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(listener) = self.listener.get() {
            listener.user_data_saved(user_id, item_id, reason).await?;
        }
        Ok(())
    }
    async fn get_user_data_dto(
        &self,
        _item_id: Uuid,
        _user_id: Uuid,
    ) -> Result<Option<UserItemDataDto>, ServiceError> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Some(UserItemDataDto {
            rating: None,
            played_percentage: None,
            unplayed_item_count: None,
            playback_position_ticks: 70,
            play_count: 2,
            is_favorite: self.favorite.load(std::sync::atomic::Ordering::Relaxed),
            likes: Some(false),
            last_played_date: Some("2026-12-31T20:15:00Z".parse().unwrap()),
            played: true,
            key: String::new(),
            item_id: Uuid::nil(),
        }))
    }
    async fn get_user_data_batch(
        &self,
        _item_ids: &[Uuid],
        _user_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
        unimplemented!("stub")
    }
    async fn update_play_state(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
        _reported_position_ticks: Option<i64>,
    ) -> Result<bool, ServiceError> {
        unimplemented!("stub")
    }
    async fn mark_played(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
        _date_played: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<UserItemDataDto, ServiceError> {
        unimplemented!("stub")
    }
    async fn mark_unplayed(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
    ) -> Result<UserItemDataDto, ServiceError> {
        unimplemented!("stub")
    }
    async fn reset_playback_stream_selections(
        &self,
        _user_id: Uuid,
        _item_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!("stub")
    }
}

/// The fixture plus real `wasi:clocks/monotonic-clock` + `wasi:io/poll`
/// imports, shaped like a std guest's. Extra `run-task` ids: `slep` loops
/// on `subscribe-duration(u64::MAX).block()` (`std::thread::sleep(MAX)`),
/// `wait` does the same with a far-future `subscribe-instant`, and `nap!`
/// blocks 10 ms, then succeeds.
pub fn clock_sleeper_wat() -> String {
    let prelude = r#"
  (type $poll-interface (instance
    (export "pollable" (type $pollable (sub resource)))
    (type $borrowed (borrow $pollable))
    (type $block (func (param "self" $borrowed)))
    (export "[method]pollable.block" (func (type $block)))
  ))
  (import "wasi:io/poll@0.2.0" (instance $poll (type $poll-interface)))
  (alias export $poll "pollable" (type $pollable))
  (type $clock-interface (instance
    (alias outer 1 $pollable (type $outer-pollable))
    (export "pollable" (type $pollable (eq $outer-pollable)))
    (type $owned (own $pollable))
    (type $subscribe (func (param "when" u64) (result $owned)))
    (export "subscribe-duration" (func (type $subscribe)))
    (export "subscribe-instant" (func (type $subscribe)))
  ))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clock (type $clock-interface)))
  (alias export $clock "subscribe-duration" (func $subscribe-duration))
  (alias export $clock "subscribe-instant" (func $subscribe-instant))
  (alias export $poll "[method]pollable.block" (func $block))
  (core func $subscribe-duration (canon lower (func $subscribe-duration)))
  (core func $subscribe-instant (canon lower (func $subscribe-instant)))
  (core func $block (canon lower (func $block)))
  (core instance $wasi
    (export "subscribe-duration" (func $subscribe-duration))
    (export "subscribe-instant" (func $subscribe-instant))
    (export "block" (func $block)))
"#;
    let imports = r#"(core module $m
    (import "wasi" "subscribe-duration" (func $subscribe-duration (param i64) (result i32)))
    (import "wasi" "subscribe-instant" (func $subscribe-instant (param i64) (result i32)))
    (import "wasi" "block" (func $block (param i32)))"#;
    let tasks = r";; 's'lep / 'w'ait: wait forever, like a std guest's sleep loop
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 115))
        (then (loop $again
          (call $block (call $subscribe-duration (i64.const -1)))
          (br $again))))
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 119))
        (then (loop $again
          (call $block (call $subscribe-instant (i64.const -1)))
          (br $again))))
      ;; 'n'ap: a 10 ms sleep well inside the deadline, then ok
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 110))
        (then
          (call $block (call $subscribe-duration (i64.const 10000000)))
          (i32.store (i32.const 768) (i32.const 0))
          (i32.store (i32.const 772) (i32.const 0))
          (i32.store (i32.const 776) (i32.const 0))
          (return (i32.const 768))))
      ;; len-4 ids dispatch on the first byte";
    TEST_FIXTURE_WAT
        .replace("(core module $m", imports)
        .replace(";; len-4 ids dispatch on the first byte", tasks)
        .replace(
            "(core instance $i (instantiate $m))",
            "(core instance $i (instantiate $m (with \"wasi\" (instance $wasi))))",
        )
        .replace("(component", &format!("(component{prelude}"))
}
