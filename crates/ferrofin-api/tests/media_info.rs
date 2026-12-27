//! Media info domain integration tests: `GET`/`POST /Items/{id}/PlaybackInfo`
//! returning the item's `MediaSources`.
//!
//! Ported from `handler_success_paths.rs`. The `ok_state` harness wires a library
//! resolving one fixed item and a media-source manager returning one source with
//! a known on-disk path, so the PlaybackInfo body shape can be asserted.

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeConfig, FakeMusic, FakeProviders, FakeSearch, FakeSimilarItems, FakeSystem, FakeUserData,
    FixedAuth, fake_user_entity,
};
use ferrofin_db::entities::base_items::{BaseItemEntity, PeopleEntity};
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::dto::{BaseItemDto, MediaSourceInfo, SessionInfoDto};
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::dto::DtoService;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, MediaSourceManager, UserManager, UserViewManager};
use ferrofin_traits::net::{AuthService, AuthorizationContext};
use ferrofin_traits::options::{
    AuthorizationInfo, DtoOptions, InternalItemsQuery, InternalPeopleQuery,
};
use ferrofin_traits::session::{AuthenticationRequest, AuthenticationResultData, SessionManager};
use tower::ServiceExt;
use uuid::Uuid;

// A fixed authenticated user id shared across the stubs and the assertions.
const USER_ID: Uuid = Uuid::from_u128(0x1234_5678);

/// Builds a minimal [`UserEntity`] carrying the given id + username.
fn user_entity(id: Uuid, username: &str) -> UserEntity {
    UserEntity {
        password: Some("hashed".to_owned()),
        ..fake_user_entity(id, username)
    }
}

/// An [`AuthService`] that always authenticates as [`USER_ID`].
fn ok_auth_service() -> FixedAuth {
    FixedAuth::signed_in(user_entity(USER_ID, "alice"))
}

/// An [`AuthorizationContext`] that resolves the same authenticated user.
fn ok_auth_context() -> FixedAuth {
    FixedAuth(AuthorizationInfo {
        user: Some(Arc::new(user_entity(USER_ID, "alice"))),
        client: Some("Wolphin".to_owned()),
        version: Some("1.0".to_owned()),
        device_id: Some("dev-1".to_owned()),
        device: Some("Test Device".to_owned()),
        is_authenticated: true,
        ..AuthorizationInfo::default()
    })
}

/// A [`UserManager`] whose `get_user_by_id` returns the fixed user.
struct OkUsers;

#[async_trait]
impl UserManager for OkUsers {
    async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        Ok((id == USER_ID).then(|| user_entity(USER_ID, "alice")))
    }
    async fn get_users(&self) -> Result<Vec<UserEntity>, ServiceError> {
        unimplemented!()
    }
    async fn initialize(&self) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_first_user(&self) -> Result<Option<UserEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_user_by_name(&self, _name: &str) -> Result<Option<UserEntity>, ServiceError> {
        unimplemented!()
    }
    async fn rename_user(
        &self,
        _user_id: Uuid,
        _old_name: &str,
        _new_name: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn update_user(&self, _user: &UserEntity) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn create_user(&self, _name: &str) -> Result<UserEntity, ServiceError> {
        unimplemented!()
    }
    async fn delete_user(&self, _user_id: Uuid) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn reset_password(&self, _user_id: Uuid) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn change_password(
        &self,
        _user_id: Uuid,
        _new_password: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn authenticate_user(
        &self,
        _username: &str,
        _password: &str,
        _remote_endpoint: &str,
        _is_user_session: bool,
    ) -> Result<Option<UserEntity>, ServiceError> {
        unimplemented!()
    }
    async fn ensure_sign_in_allowed(
        &self,
        _user: &UserEntity,
        _remote_endpoint: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_authentication_providers(
        &self,
    ) -> Result<Vec<ferrofin_model::dto::NameIdPair>, ServiceError> {
        unimplemented!()
    }
    async fn get_password_reset_providers(
        &self,
    ) -> Result<Vec<ferrofin_model::dto::NameIdPair>, ServiceError> {
        unimplemented!()
    }
    async fn get_user_dto(
        &self,
        user: &UserEntity,
        server_id: Option<String>,
    ) -> Result<ferrofin_model::dto::UserDto, ServiceError> {
        Ok(ferrofin_model::dto::UserDto {
            id: Uuid::parse_str(&user.id).unwrap_or_else(|_| Uuid::nil()),
            name: Some(user.username.clone()),
            server_id,
            // All-false: these tests' user may not transcode or remux.
            policy: Some(ferrofin_model::users::UserPolicy::default()),
            ..ferrofin_model::dto::UserDto::default()
        })
    }
    async fn update_configuration(
        &self,
        _user_id: Uuid,
        _config: &ferrofin_model::configuration::UserConfiguration,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn update_policy(
        &self,
        _user_id: Uuid,
        _policy: &ferrofin_model::users::UserPolicy,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn clear_profile_image(&self, _user: &UserEntity) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// Builds a minimal [`BaseItemEntity`] with the given id + a fixed name.
fn base_item_entity(id: Uuid) -> BaseItemEntity {
    BaseItemEntity {
        id: id.to_string(),
        album: None,
        album_artists: None,
        artists: None,
        audio: None,
        channel_id: None,
        clean_name: None,
        community_rating: None,
        critic_rating: None,
        custom_rating: None,
        data: None,
        date_created: None,
        date_last_media_added: None,
        date_last_refreshed: None,
        date_last_saved: None,
        date_modified: None,
        end_date: None,
        episode_title: None,
        external_id: None,
        external_series_id: None,
        external_service_id: None,
        extra_type: None,
        forced_sort_name: None,
        genres: None,
        height: None,
        index_number: None,
        inherited_parental_rating_sub_value: None,
        inherited_parental_rating_value: None,
        is_folder: false,
        is_in_mixed_folder: false,
        is_locked: false,
        is_movie: false,
        is_repeat: false,
        is_series: false,
        is_virtual_item: false,
        lufs: None,
        media_type: None,
        name: Some("Test Item".to_owned()),
        normalization_gain: None,
        official_rating: None,
        original_title: None,
        original_language: None,
        overview: None,
        owner_id: None,
        parent_id: None,
        parent_index_number: None,
        path: None,
        preferred_metadata_country_code: None,
        preferred_metadata_language: None,
        premiere_date: None,
        presentation_unique_key: None,
        primary_version_id: None,
        production_locations: None,
        production_year: None,
        run_time_ticks: None,
        season_id: None,
        season_name: None,
        series_id: None,
        series_name: None,
        series_presentation_unique_key: None,
        show_id: None,
        size: None,
        sort_name: None,
        start_date: None,
        studios: None,
        tagline: None,
        tags: None,
        top_parent_id: None,
        total_bitrate: None,
        type_: String::new(),
        unrated_type: None,
        width: None,
    }
}

/// A [`LibraryManager`] resolving a single known item id (any other is `None`).
struct OkLibrary {
    item_id: Uuid,
}

#[async_trait]
impl LibraryManager for OkLibrary {
    async fn is_item_visible_standalone(
        &self,
        _item: &ferrofin_db::entities::base_items::BaseItemEntity,
        _user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<bool, ferrofin_traits::error::ServiceError> {
        Ok(true)
    }
    async fn is_item_visible(
        &self,
        _item: &ferrofin_db::entities::base_items::BaseItemEntity,
        _user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<bool, ferrofin_traits::error::ServiceError> {
        Ok(true)
    }

    async fn get_item_by_id(&self, id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
        Ok((id == self.item_id).then(|| base_item_entity(self.item_id)))
    }
    async fn query_items(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_item_ids(&self, _query: &InternalItemsQuery) -> Result<Vec<Uuid>, ServiceError> {
        unimplemented!()
    }
    async fn get_item_list(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_latest_item_list(
        &self,
        _query: &InternalItemsQuery,
        _collection_type: ferrofin_model::data::CollectionType,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!()
    }
    async fn update_items(
        &self,
        _items: &[BaseItemEntity],
        _parent_id: Option<Uuid>,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn delete_item(
        &self,
        _id: Uuid,
        _options: &ferrofin_traits::options::DeleteOptions,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_people(
        &self,
        _query: &InternalPeopleQuery,
    ) -> Result<Vec<PeopleEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_people_names(
        &self,
        _query: &InternalPeopleQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!()
    }
    async fn get_count(&self, _query: &InternalItemsQuery) -> Result<i32, ServiceError> {
        unimplemented!()
    }
    async fn get_item_counts(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
        unimplemented!()
    }
    async fn get_genres(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_studios(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_artists(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_music_genres(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_album_artists(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_query_filters_legacy(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
        unimplemented!()
    }
    async fn get_media_stream_languages(
        &self,
        _stream_type: ferrofin_model::entities::MediaStreamType,
        _query: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!()
    }
    async fn queue_library_scan(&self) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// A [`UserViewManager`] returning one folder view.
struct OkUserViews {
    item_id: Uuid,
}

#[async_trait]
impl UserViewManager for OkUserViews {
    async fn get_user_views(&self, _user_id: Uuid) -> Result<Vec<BaseItemEntity>, ServiceError> {
        Ok(vec![base_item_entity(self.item_id)])
    }
    async fn get_media_folders(&self) -> Result<Vec<BaseItemEntity>, ServiceError> {
        self.get_user_views(Uuid::nil()).await
    }
    async fn get_user_root_children(
        &self,
        _user: &UserEntity,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        self.get_media_folders().await
    }
    async fn get_latest_items(
        &self,
        _query: &ferrofin_traits::options::LatestItemsQuery,
        _options: &DtoOptions,
    ) -> Result<Vec<(Option<BaseItemEntity>, Vec<BaseItemEntity>)>, ServiceError> {
        unimplemented!()
    }
}

/// A [`DtoService`] projecting each entity into id + name.
struct OkDto;

fn entity_to_dto(item: &BaseItemEntity) -> BaseItemDto {
    BaseItemDto {
        id: Uuid::parse_str(&item.id).unwrap_or_else(|_| Uuid::nil()),
        name: item.name.clone(),
        ..BaseItemDto::default()
    }
}

#[async_trait]
impl DtoService for OkDto {
    async fn get_base_item_dto(
        &self,
        item: &BaseItemEntity,
        _options: &DtoOptions,
        _user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
    ) -> Result<BaseItemDto, ServiceError> {
        Ok(entity_to_dto(item))
    }
    async fn get_base_item_dtos(
        &self,
        items: &[BaseItemEntity],
        _options: &DtoOptions,
        _user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
        _skip_visibility_check: bool,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        Ok(items.iter().map(entity_to_dto).collect())
    }
}

/// A [`MediaSourceManager`] returning one media source (with the given on-disk
/// path) from both the playback and static resolvers.
struct OkMediaSources {
    path: String,
    /// The last request `open_live_stream` was called with, so a test can read
    /// back the user id the handler resolved.
    opened: Mutex<Option<ferrofin_model::media_info::LiveStreamRequest>>,
}

fn media_source(path: &str) -> MediaSourceInfo {
    MediaSourceInfo {
        id: Some("source-1".to_owned()),
        path: Some(path.to_owned()),
        ..MediaSourceInfo::default()
    }
}

/// An opened live stream, as Live TV hands it back: HTTP, with its id.
fn live_source(path: &str) -> MediaSourceInfo {
    MediaSourceInfo {
        live_stream_id: Some("live-1".to_owned()),
        protocol: ferrofin_model::media_info::MediaProtocol::Http,
        ..media_source(path)
    }
}

#[async_trait]
impl MediaSourceManager for OkMediaSources {
    async fn get_media_streams(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaStream>, ServiceError> {
        unimplemented!()
    }
    async fn get_media_attachments(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaAttachment>, ServiceError> {
        unimplemented!()
    }
    async fn get_playback_media_sources(
        &self,
        _item_id: Uuid,
        _user_id: Uuid,
        _allow_media_probe: bool,
        _enable_path_substitution: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        Ok(vec![media_source(&self.path)])
    }
    async fn get_static_media_sources(
        &self,
        _item_id: Uuid,
        _enable_path_substitution: bool,
        _user_id: Option<Uuid>,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        Ok(vec![media_source(&self.path)])
    }
    async fn open_live_stream(
        &self,
        request: &ferrofin_model::media_info::LiveStreamRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        *self.opened.lock().expect("lock") = Some(request.clone());
        Ok(live_source(&self.path))
    }
    async fn get_live_stream(&self, _id: &str) -> Result<MediaSourceInfo, ServiceError> {
        Ok(live_source(&self.path))
    }
    async fn close_live_stream(&self, _id: &str) -> Result<(), ServiceError> {
        Ok(())
    }
}

/// A [`SessionManager`] whose `authenticate_new_session` returns a canned session.
struct OkSessions;

#[async_trait]
impl SessionManager for OkSessions {
    async fn authenticate_new_session(
        &self,
        _request: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        Ok(AuthenticationResultData {
            user: ferrofin_model::dto::UserDto::default(),
            session: SessionInfoDto {
                id: Some("session-1".to_owned()),
                user_id: USER_ID,
                user_name: Some("alice".to_owned()),
                server_id: Some("server-1".to_owned()),
                ..SessionInfoDto::default()
            },
            access_token: "canned-token".into(),
        })
    }
    async fn log_session_activity(
        &self,
        _app_name: &str,
        _app_version: &str,
        _device_id: &str,
        _device_name: &str,
        _remote_endpoint: &str,
        _user: Option<&UserEntity>,
    ) -> Result<SessionInfoDto, ServiceError> {
        unimplemented!()
    }
    async fn on_playback_start(
        &self,
        _info: &ferrofin_model::session::PlaybackStartInfo,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn on_playback_progress(
        &self,
        _info: &ferrofin_model::session::PlaybackProgressInfo,
        _is_automated: bool,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn on_playback_stopped(
        &self,
        _info: &ferrofin_model::session::PlaybackStopInfo,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn report_session_ended(&self, _session_id: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_general_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &ferrofin_model::session::GeneralCommand,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_message_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &ferrofin_model::session::MessageCommand,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_play_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &ferrofin_model::session::PlayRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_playstate_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &ferrofin_model::session::PlaystateRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_message_to_admin_sessions(
        &self,
        _message_type: ferrofin_model::session::SessionMessageType,
        _data: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_message_to_user_sessions(
        &self,
        _user_ids: &[Uuid],
        _message_type: ferrofin_model::session::SessionMessageType,
        _data: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_restart_required_notification(&self) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn add_additional_user(
        &self,
        _session_id: &str,
        _user_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn remove_additional_user(
        &self,
        _session_id: &str,
        _user_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn report_now_viewing_item(
        &self,
        _session_id: &str,
        _item_id: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn authenticate_direct(
        &self,
        _request: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        unimplemented!()
    }
    async fn report_capabilities(
        &self,
        _session_id: &str,
        _capabilities: &ferrofin_model::session::ClientCapabilities,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn report_transcoding_info(
        &self,
        _device_id: &str,
        _info: &ferrofin_model::session::TranscodingInfo,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn clear_transcoding_info(&self, _device_id: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_sessions(
        &self,
        _user_id: Uuid,
        _device_id: Option<&str>,
        _active_within_seconds: Option<i32>,
        _controllable_user_to_check: Option<Uuid>,
        _is_api_key: bool,
    ) -> Result<Vec<SessionInfoDto>, ServiceError> {
        unimplemented!()
    }
    async fn get_session_by_authentication_token(
        &self,
        _token: &str,
        _device_id: &str,
        _remote_endpoint: &str,
    ) -> Result<SessionInfoDto, ServiceError> {
        unimplemented!()
    }
    async fn logout(&self, _access_token: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn logout_device(
        &self,
        _device: &ferrofin_db::entities::security::DeviceEntity,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn revoke_user_tokens(
        &self,
        _user_id: Uuid,
        _current_access_token: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn close_live_stream_if_needed(
        &self,
        _live_stream_id: &str,
        _session_or_play_session_id: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// Assembles an [`AppState`] wired for the media-info paths.
fn ok_state(item_id: Uuid, media_path: &str) -> AppState {
    ok_state_full(
        item_id,
        Arc::new(OkMediaSources {
            path: media_path.to_owned(),
            opened: Mutex::new(None),
        }),
        Arc::new(OkUsers),
    )
}

/// [`ok_state`] with the media-source fake and the caller's role chosen by the
/// test: [`OkUsers`] reports an ordinary account, `FakeAdminUsers` an
/// administrator.
fn ok_state_full(
    item_id: Uuid,
    media_sources: Arc<OkMediaSources>,
    users: Arc<dyn ferrofin_traits::library::UserManager>,
) -> AppState {
    ok_state_with_auth(
        item_id,
        media_sources,
        users,
        Arc::new(ok_auth_context()),
        Arc::new(ok_auth_service()),
    )
}

fn ok_state_with_auth(
    item_id: Uuid,
    media_sources: Arc<OkMediaSources>,
    users: Arc<dyn ferrofin_traits::library::UserManager>,
    auth_context: Arc<dyn AuthorizationContext>,
    auth_service: Arc<dyn AuthService>,
) -> AppState {
    ok_state_parts(
        item_id,
        media_sources,
        users,
        auth_context,
        auth_service,
        Arc::new(ferrofin_api::test_support::FakeDevices),
    )
}

/// [`ok_state_with_auth`] with any media-source and device manager.
fn ok_state_parts(
    item_id: Uuid,
    media_sources: Arc<dyn MediaSourceManager>,
    users: Arc<dyn ferrofin_traits::library::UserManager>,
    auth_context: Arc<dyn AuthorizationContext>,
    auth_service: Arc<dyn AuthService>,
    devices: Arc<dyn ferrofin_traits::devices::DeviceManager>,
) -> AppState {
    ok_state_parts_with_config(
        item_id,
        media_sources,
        users,
        auth_context,
        auth_service,
        devices,
        Arc::new(FakeConfig),
    )
}

/// [`ok_state_parts`] with any server configuration.
fn ok_state_parts_with_config(
    item_id: Uuid,
    media_sources: Arc<dyn MediaSourceManager>,
    users: Arc<dyn ferrofin_traits::library::UserManager>,
    auth_context: Arc<dyn AuthorizationContext>,
    auth_service: Arc<dyn AuthService>,
    devices: Arc<dyn ferrofin_traits::devices::DeviceManager>,
    config: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
) -> AppState {
    AppState::new(
        Arc::new(OkLibrary { item_id }),
        users,
        Arc::new(OkUserViews { item_id }),
        Arc::new(FakeUserData),
        media_sources,
        Arc::new(OkSessions),
        Arc::new(FakeSystem),
        Arc::new(ferrofin_api::test_support::FakeAppHost),
        config,
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(OkDto),
        auth_context,
        auth_service,
        Arc::new(ferrofin_api::test_support::FakeQuickConnect),
        Arc::new(ferrofin_api::test_support::FakePlaylists),
        Arc::new(ferrofin_api::test_support::FakeCollections),
        Arc::new(ferrofin_api::test_support::FakeTvSeries),
        Arc::new(ferrofin_api::test_support::FakeSubtitles),
        Arc::new(ferrofin_api::test_support::FakeLyrics),
        Arc::new(ferrofin_api::test_support::FakeMediaSegments),
        Arc::new(ferrofin_api::test_support::FakeTrickplay),
        devices,
        Arc::new(ferrofin_api::test_support::FakeClientEventLogger),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(ferrofin_api::test_support::FakeLocalization),
        Arc::new(ferrofin_api::test_support::FakeDisplayPreferences),
        Arc::new(ferrofin_api::test_support::FakeActivity),
        Arc::new(ferrofin_api::test_support::FakeFileSystem),
        Arc::new(ferrofin_api::test_support::FakeTasks),
    )
}

/// Reads a response body into a JSON value.
async fn json_body(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn playback_info_get_returns_media_sources() {
    let item_id = Uuid::from_u128(0xABCD);
    let router = create_router(ok_state(item_id, "/tmp/ferrofin-test-media.mp4"));
    let response = router
        .oneshot(
            Request::builder()
                .uri(format!("/Items/{item_id}/PlaybackInfo"))
                .header("X-Emby-Token", "valid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["MediaSources"][0]["Id"], "source-1");
    assert_eq!(
        json["MediaSources"][0]["Path"],
        "/tmp/ferrofin-test-media.mp4"
    );
}

#[tokio::test]
async fn playback_info_post_returns_media_sources() {
    let item_id = Uuid::from_u128(0xABCD);
    let router = create_router(ok_state(item_id, "/tmp/ferrofin-test-media.mp4"));
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/Items/{item_id}/PlaybackInfo"))
                .header("X-Emby-Token", "valid")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"DeviceProfile":{}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["MediaSources"][0]["Id"], "source-1");
}

#[tokio::test]
async fn api_key_playback_info_only_requires_a_user_for_profile_negotiation() {
    let item_id = Uuid::from_u128(0xABCD);
    for (body, expected) in [
        (serde_json::json!({}), StatusCode::OK),
        (
            serde_json::json!({"DeviceProfile": {}}),
            StatusCode::BAD_REQUEST,
        ),
        (
            serde_json::json!({"DeviceProfile": {}, "UserId": USER_ID}),
            StatusCode::OK,
        ),
        (
            serde_json::json!({"DeviceProfile": {}, "UserId": Uuid::from_u128(999)}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let app = ok_state_with_auth(
            item_id,
            Arc::new(OkMediaSources {
                path: "/tmp/ferrofin-test-media.mp4".to_owned(),
                opened: Mutex::new(None),
            }),
            Arc::new(OkUsers),
            Arc::new(ferrofin_api::test_support::FakeAuthContext),
            Arc::new(ferrofin_api::test_support::ApiKeyAuthService),
        );
        let response = create_router(app)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/Items/{item_id}/PlaybackInfo"))
                    .header("X-Emby-Token", "valid")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{body}");
    }
}

#[tokio::test]
async fn posted_playback_user_is_authorized_and_query_takes_precedence() {
    let item_id = Uuid::from_u128(0xABCD);
    for (query, expected) in [
        (String::new(), StatusCode::FORBIDDEN),
        (format!("?userId={USER_ID}"), StatusCode::OK),
    ] {
        let response = create_router(ok_state(item_id, "/tmp/ferrofin-test-media.mp4"))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/Items/{item_id}/PlaybackInfo{query}"))
                    .header("X-Emby-Token", "valid")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"UserId": Uuid::from_u128(999)}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{query}");
    }
}

/// `POST /LiveStreams/Open` folds `?userId=` and the body's `UserId` and then
/// runs C# `RequestHelpers.GetUserId` on the result
/// (v10.11.8 `MediaInfoController.cs`), so a non-administrator naming another
/// user is refused. The resolved id is what the stream is opened AS — and for a
/// Live TV source that is what opens the tuner — so an ungated one let any
/// account open a stream under another identity.
#[tokio::test]
async fn open_live_stream_cross_user_as_non_admin_is_forbidden() {
    let other = Uuid::from_u128(0x0BAD);
    for uri in [
        format!("/LiveStreams/Open?userId={other}"),
        "/LiveStreams/Open".to_owned(),
    ] {
        let ms = Arc::new(OkMediaSources {
            path: "/tmp/x.mkv".to_owned(),
            opened: Mutex::new(None),
        });
        let app = ok_state_full(Uuid::from_u128(0x0177), ms.clone(), Arc::new(OkUsers));
        // The second leg carries the id in the BODY, which C# folds in first.
        let body = if uri.contains("userId") {
            r#"{"OpenToken":"tok"}"#.to_owned()
        } else {
            format!(r#"{{"OpenToken":"tok","UserId":"{other}"}}"#)
        };
        let response = create_router(app)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&uri)
                    .header("Authorization", "Bearer t")
                    .header("Content-Type", "application/json")
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
        assert!(ms.opened.lock().expect("lock").is_none(), "{uri}");
    }
}

/// An administrator may still open a stream on another user's behalf, and the
/// request carries THAT user's id.
#[tokio::test]
async fn open_live_stream_cross_user_as_admin_is_allowed() {
    let other = Uuid::from_u128(0x0BAD);
    let ms = Arc::new(OkMediaSources {
        path: "/tmp/x.mkv".to_owned(),
        opened: Mutex::new(None),
    });
    let app = ok_state_full(
        Uuid::from_u128(0x0177),
        ms.clone(),
        Arc::new(ferrofin_api::test_support::FakeAdminUsers),
    );
    let response = create_router(app)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/LiveStreams/Open?userId={other}"))
                .header("Authorization", "Bearer t")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"OpenToken":"tok"}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        ms.opened
            .lock()
            .expect("lock")
            .as_ref()
            .expect("opened")
            .user_id,
        other
    );
}

/// A non-administrator naming their own id is served, and the request carries
/// their id — the first half of the rule still applies.
#[tokio::test]
async fn open_live_stream_self_as_non_admin_is_allowed() {
    let ms = Arc::new(OkMediaSources {
        path: "/tmp/x.mkv".to_owned(),
        opened: Mutex::new(None),
    });
    let app = ok_state_full(Uuid::from_u128(0x0177), ms.clone(), Arc::new(OkUsers));
    let response = create_router(app)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/LiveStreams/Open?userId={USER_ID}"))
                .header("Authorization", "Bearer t")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"OpenToken":"tok"}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        ms.opened
            .lock()
            .expect("lock")
            .as_ref()
            .expect("opened")
            .user_id,
        USER_ID
    );
}

/// Live TV's shared buffer URL, built on the loopback address for the
/// server's own readers (its ffmpeg and the DVR)…
const LOOPBACK_BUFFER: &str = "http://127.0.0.1:8096/LiveTv/LiveStreamFiles/abc/stream.ts";
/// …and the same URL at the address this request reached the server by
/// ([`ferrofin_api::test_support::FakeAppHost`]'s smart API URL).
const PUBLISHED_BUFFER: &str = "http://localhost:8096/LiveTv/LiveStreamFiles/abc/stream.ts";

/// `MediaInfoHelper.OpenMediaSource` → `RewritePublishedLiveStreamPath`
/// (v12.2): the opened stream's response copy points its buffer URL at the
/// request's smart API URL, not at the client's own loopback.
#[tokio::test]
async fn open_live_stream_publishes_the_buffer_url_at_the_request_url() {
    let app = ok_state(Uuid::from_u128(0x0177), LOOPBACK_BUFFER);
    let response = create_router(app)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/LiveStreams/Open?userId={USER_ID}"))
                .header("Authorization", "Bearer t")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"OpenToken":"tok"}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await["MediaSource"]["Path"],
        PUBLISHED_BUFFER
    );
}

/// `MediaInfoHelper.GetPlaybackInfo` rewrites the cloned sources the same
/// way: an already-open live stream named by `liveStreamId` is published at
/// the request's URL.
#[tokio::test]
async fn playback_info_publishes_an_open_live_stream_buffer_url() {
    let item_id = Uuid::from_u128(0xABCD);
    let response = create_router(ok_state(item_id, LOOPBACK_BUFFER))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/Items/{item_id}/PlaybackInfo?liveStreamId=live-1"))
                .header("X-Emby-Token", "valid")
                .header("Content-Type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["MediaSources"][0]["LiveStreamId"], "live-1");
    assert_eq!(json["MediaSources"][0]["Path"], PUBLISHED_BUFFER);
}

/// A [`MediaSourceManager`] serving a fixed set of versions and any open live
/// stream by id, and recording what `open_live_stream` was asked to open.
struct VersionedSources {
    sources: Vec<MediaSourceInfo>,
    opened: Mutex<Option<ferrofin_model::media_info::LiveStreamRequest>>,
    /// The source an open hands back, when a test needs a real one.
    open_as: Option<MediaSourceInfo>,
    /// The ids `close_live_stream` was given.
    closed: Mutex<Vec<String>>,
}

impl VersionedSources {
    /// The first streams closed, once there are any.
    async fn closed(&self) -> Vec<String> {
        for _ in 0..1000 {
            let closed = self.closed.lock().expect("lock").clone();
            if !closed.is_empty() {
                return closed;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the live stream was left open");
    }
}

#[async_trait]
impl MediaSourceManager for VersionedSources {
    async fn get_media_streams(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaStream>, ServiceError> {
        unimplemented!()
    }
    async fn get_media_attachments(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaAttachment>, ServiceError> {
        unimplemented!()
    }
    async fn get_playback_media_sources(
        &self,
        _item_id: Uuid,
        _user_id: Uuid,
        _allow_media_probe: bool,
        _enable_path_substitution: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        Ok(self.sources.clone())
    }
    async fn get_static_media_sources(
        &self,
        _item_id: Uuid,
        _enable_path_substitution: bool,
        _user_id: Option<Uuid>,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        Ok(self.sources.clone())
    }
    async fn open_live_stream(
        &self,
        request: &ferrofin_model::media_info::LiveStreamRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        *self.opened.lock().expect("lock") = Some(request.clone());
        if let Some(source) = &self.open_as {
            return Ok(source.clone());
        }
        Ok(MediaSourceInfo {
            id: Some("opened".to_owned()),
            live_stream_id: Some("live-1".to_owned()),
            protocol: ferrofin_model::media_info::MediaProtocol::Http,
            path: Some(LOOPBACK_BUFFER.to_owned()),
            ..MediaSourceInfo::default()
        })
    }
    async fn get_live_stream(&self, id: &str) -> Result<MediaSourceInfo, ServiceError> {
        Ok(MediaSourceInfo {
            id: Some(format!("open-{id}")),
            live_stream_id: Some(id.to_owned()),
            ..MediaSourceInfo::default()
        })
    }
    async fn close_live_stream(&self, id: &str) -> Result<(), ServiceError> {
        self.closed.lock().expect("lock").push(id.to_owned());
        Ok(())
    }
}

/// An h264 mp4 version with two `audio` tracks (1, 2) and a text subtitle (3).
fn version(id: &str, audio: &str) -> MediaSourceInfo {
    use ferrofin_model::entities::MediaStreamType;
    use ferrofin_model::entities_media::MediaStream;
    let stream = |stream_type, index, codec: &str| MediaStream {
        stream_type,
        index,
        codec: Some(codec.to_owned()),
        ..MediaStream::default()
    };
    MediaSourceInfo {
        id: Some(id.to_owned()),
        path: Some(format!("/media/{id}.mp4")),
        container: Some("mp4".to_owned()),
        bitrate: Some(8_000_000),
        supports_direct_play: true,
        supports_direct_stream: true,
        supports_transcoding: true,
        default_audio_stream_index: Some(1),
        media_streams: vec![
            stream(MediaStreamType::Video, 0, "h264"),
            stream(MediaStreamType::Audio, 1, audio),
            stream(MediaStreamType::Audio, 2, audio),
            stream(MediaStreamType::Subtitle, 3, "subrip"),
        ],
        ..MediaSourceInfo::default()
    }
}

/// A browser-like profile: direct-plays h264/aac mp4, transcodes to HLS ts.
fn web_profile() -> serde_json::Value {
    serde_json::json!({
        "DirectPlayProfiles": [
            {"Container": "mp4", "VideoCodec": "h264", "AudioCodec": "aac", "Type": "Video"}
        ],
        "TranscodingProfiles": [
            {"Container": "ts", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac",
             "Protocol": "hls", "Context": "Streaming"}
        ],
        "SubtitleProfiles": [{"Format": "vtt", "Method": "External"}]
    })
}

fn versioned(sources: Vec<MediaSourceInfo>) -> Arc<VersionedSources> {
    Arc::new(VersionedSources {
        sources,
        opened: Mutex::new(None),
        open_as: None,
        closed: Mutex::default(),
    })
}

/// [`versioned`] whose opens hand back `open_as`.
fn versioned_opening(
    sources: Vec<MediaSourceInfo>,
    open_as: MediaSourceInfo,
) -> Arc<VersionedSources> {
    Arc::new(VersionedSources {
        sources,
        opened: Mutex::new(None),
        open_as: Some(open_as),
        closed: Mutex::default(),
    })
}

/// An opened live stream with tracks: [`version`] `opened` (h264 video,
/// `audio` tracks) carrying a live-stream id.
fn opened_live(audio: &str) -> MediaSourceInfo {
    MediaSourceInfo {
        live_stream_id: Some("live-1".to_owned()),
        ..version("opened", audio)
    }
}

/// POSTs `body` to `/LiveStreams/Open` as [`USER_ID`] with `state`.
async fn open_response(state: AppState, body: &serde_json::Value) -> axum::response::Response {
    post_response(state, &format!("/LiveStreams/Open?userId={USER_ID}"), body).await
}

/// POSTs `body` to `uri` with `state`.
async fn post_response(
    state: AppState,
    uri: &str,
    body: &serde_json::Value,
) -> axum::response::Response {
    create_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("X-Emby-Token", "valid")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// [`open_response`], expecting `200 OK`, as JSON.
async fn post_open(state: AppState, body: &serde_json::Value) -> serde_json::Value {
    let response = open_response(state, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

/// POSTs `body` (or no body) to the item's PlaybackInfo with `state`.
async fn post_playback(
    state: AppState,
    item_id: Uuid,
    body: Option<&serde_json::Value>,
) -> serde_json::Value {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/Items/{item_id}/PlaybackInfo"))
        .header("X-Emby-Token", "valid");
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    };
    let response = create_router(state)
        .oneshot(request.unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

/// An [`AppState`] over `sources` and `devices`.
fn versions_state(
    item_id: Uuid,
    sources: Arc<VersionedSources>,
    devices: Arc<dyn ferrofin_traits::devices::DeviceManager>,
) -> AppState {
    ok_state_parts(
        item_id,
        sources,
        Arc::new(OkUsers),
        Arc::new(ok_auth_context()),
        Arc::new(ok_auth_service()),
        devices,
    )
}

/// POSTs `body` to the item's PlaybackInfo against `sources`.
async fn post_versions(
    item_id: Uuid,
    sources: Arc<VersionedSources>,
    body: &serde_json::Value,
) -> serde_json::Value {
    let state = versions_state(
        item_id,
        sources,
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    post_playback(state, item_id, Some(body)).await
}

#[tokio::test]
async fn posted_media_source_id_returns_only_that_version_with_the_picked_tracks() {
    // jellyfin-web's version picker posts the alternate's id with the tracks
    // chosen on the details page; upstream ResolvePlaybackMediaSources returns
    // that version alone, so the client cannot fall back to the primary.
    let item_id = Uuid::from_u128(0xABCD);
    let primary = item_id.simple().to_string();
    let json = post_versions(
        item_id,
        versioned(vec![version(&primary, "aac"), version("alt", "aac")]),
        &serde_json::json!({
            "DeviceProfile": web_profile(),
            "MediaSourceId": "ALT",
            "AudioStreamIndex": 2,
            "SubtitleStreamIndex": -1,
        }),
    )
    .await;
    let sources = json["MediaSources"].as_array().expect("sources");
    assert_eq!(sources.len(), 1, "{json}");
    assert_eq!(sources[0]["Id"], "alt");
    assert_eq!(sources[0]["DefaultAudioStreamIndex"], 2);
    // "Off" stays off rather than falling back to the default subtitle.
    assert_eq!(sources[0]["DefaultSubtitleStreamIndex"], -1);
}

/// gl-125: a posted profile condition upstream's `ConditionProcessor` cannot
/// evaluate throws, and `ExceptionMiddleware` answers the exception: a
/// property the stream kind has none of is an `ArgumentException` (400), a
/// comparison the value's type has none of an `InvalidOperationException`
/// (500). Ferrofin used to panic on both.
#[rstest::rstest]
#[case::property_an_audio_track_lacks(
    "VideoAudio",
    "aac",
    "Width",
    "Equals",
    "1",
    StatusCode::BAD_REQUEST
)]
#[case::comparison_a_string_lacks(
    "Video",
    "h264",
    "VideoProfile",
    "LessThanEqual",
    "high",
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[tokio::test]
async fn an_unevaluable_profile_condition_is_answered_as_upstream_does(
    #[case] codec_type: &str,
    #[case] codec: &str,
    #[case] property: &str,
    #[case] condition: &str,
    #[case] value: &str,
    #[case] expected: StatusCode,
) {
    let item_id = Uuid::from_u128(0xABCD);
    let mut source = version(&item_id.simple().to_string(), "aac");
    source.media_streams[0].profile = Some("High".to_owned());
    let mut profile = web_profile();
    profile["CodecProfiles"] = serde_json::json!([{
        "Type": codec_type,
        "Codec": codec,
        "Conditions": [{"Condition": condition, "Property": property, "Value": value, "IsRequired": false}]
    }]);
    let state = versions_state(
        item_id,
        versioned(vec![source]),
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/Items/{item_id}/PlaybackInfo"))
                .header("X-Emby-Token", "valid")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({"DeviceProfile": profile}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
}

#[tokio::test]
async fn track_picks_without_a_media_source_id_apply_to_no_version() {
    // SetDeviceSpecificData applies the picks only to the version whose id
    // matches; with none named every version keeps its default track.
    let item_id = Uuid::from_u128(0xABCD);
    let primary = item_id.simple().to_string();
    let json = post_versions(
        item_id,
        versioned(vec![version("alt", "aac"), version(&primary, "aac")]),
        &serde_json::json!({"DeviceProfile": web_profile(), "AudioStreamIndex": 2}),
    )
    .await;
    let sources = json["MediaSources"].as_array().expect("sources");
    assert_eq!(sources.len(), 2);
    // SortMediaSources puts the queried item's own version first.
    assert_eq!(sources[0]["Id"], primary.as_str());
    assert!(
        sources.iter().all(|s| s["DefaultAudioStreamIndex"] == 1),
        "{json}"
    );
}

#[tokio::test]
async fn unknown_media_source_id_reports_no_compatible_stream() {
    let item_id = Uuid::from_u128(0xABCD);
    let json = post_versions(
        item_id,
        versioned(vec![version("alt", "aac")]),
        &serde_json::json!({"MediaSourceId": "missing"}),
    )
    .await;
    assert_eq!(json["MediaSources"], serde_json::json!([]));
    assert_eq!(json["ErrorCode"], "NoCompatibleStream");
    assert!(json.get("PlaySessionId").is_none(), "{json}");
}

#[tokio::test]
async fn live_stream_id_plays_the_open_stream() {
    let item_id = Uuid::from_u128(0xABCD);
    let json = post_versions(
        item_id,
        versioned(vec![version("alt", "aac")]),
        &serde_json::json!({"LiveStreamId": "live-7"}),
    )
    .await;
    assert_eq!(json["MediaSources"].as_array().map(Vec::len), Some(1));
    assert_eq!(json["MediaSources"][0]["Id"], "open-live-7");
}

#[tokio::test]
async fn auto_open_live_stream_opens_a_source_that_requires_opening() {
    let item_id = Uuid::from_u128(0xABCD);
    let channel = MediaSourceInfo {
        id: Some("channel".to_owned()),
        requires_opening: true,
        open_token: Some("tok".to_owned()),
        ..MediaSourceInfo::default()
    };
    let sources = versioned(vec![channel]);
    let json = post_versions(
        item_id,
        Arc::clone(&sources),
        &serde_json::json!({"AutoOpenLiveStream": true, "StartTimeTicks": 5, "MaxAudioChannels": 2}),
    )
    .await;
    assert_eq!(json["MediaSources"][0]["Id"], "opened");
    // Published as `POST /LiveStreams/Open` publishes it (`OpenMediaSource`).
    assert_eq!(json["MediaSources"][0]["Path"], PUBLISHED_BUFFER);
    let opened = sources
        .opened
        .lock()
        .expect("lock")
        .clone()
        .expect("opened");
    assert_eq!(opened.open_token.as_deref(), Some("tok"));
    assert_eq!(opened.user_id, USER_ID);
    assert_eq!(opened.item_id, item_id);
    assert_eq!(opened.start_time_ticks, Some(5));
    assert_eq!(opened.max_audio_channels, Some(2));
    assert_eq!(
        opened.play_session_id.as_deref(),
        json["PlaySessionId"].as_str()
    );
}

/// An HTTP M3U tuner source as the Live TV manager builds it, read from `path`.
fn tuner_source(path: &str) -> MediaSourceInfo {
    MediaSourceInfo {
        id: Some("channel".to_owned()),
        path: Some(path.to_owned()),
        path_is_private: true,
        protocol: ferrofin_model::media_info::MediaProtocol::Http,
        requires_opening: true,
        is_infinite_stream: true,
        open_token: Some("tok".to_owned()),
        supports_direct_play: true,
        supports_direct_stream: true,
        supports_transcoding: true,
        ..MediaSourceInfo::default()
    }
}

/// A tuner's upstream channel URL.
const TUNER_URL: &str = "http://iptv.example/live/user/secret/1.ts";

/// An unopened Live TV source's `Path` is the tuner's upstream channel URL,
/// which for an IPTV service carries the account's credentials. A caller who
/// is not an administrator gets it blank, and no direct play: jellyfin-web
/// plays `Path` as it stands while `SupportsDirectPlay` is set, so the client
/// has to stream through the server instead.
#[tokio::test]
async fn unopened_live_source_path_is_hidden_from_a_caller_who_is_not_an_administrator() {
    let item_id = Uuid::from_u128(0xABCD);
    let channel = tuner_source(TUNER_URL);
    let json = post_versions(item_id, versioned(vec![channel]), &serde_json::json!({})).await;
    let source = &json["MediaSources"][0];
    assert_eq!(source["Id"], "channel", "{json}");
    assert_eq!(source["Path"], "", "{source}");
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
    assert_eq!(source["SupportsDirectStream"], true, "{source}");
    assert_eq!(source["OpenToken"], "tok", "{source}");
}

/// With no profile nothing negotiates the source, and a user who may not remux
/// has it direct playable but not direct streamable. Taking direct play must
/// not leave it unplayable: the relay is the way left.
#[tokio::test]
async fn a_hidden_source_that_could_be_direct_played_stays_direct_streamable() {
    let item_id = Uuid::from_u128(0xABCD);
    let channel = MediaSourceInfo {
        supports_direct_stream: false,
        ..tuner_source(TUNER_URL)
    };
    let json = post_versions(item_id, versioned(vec![channel]), &serde_json::json!({})).await;
    let source = &json["MediaSources"][0];
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
    assert_eq!(source["SupportsDirectStream"], true, "{source}");
}

/// An RTSP channel's URL is hidden the same way, but the relay is no way to
/// play it: `/Videos/{id}/stream` with `Static=true` refuses every protocol
/// but HTTP and a file with a `400`. Taking direct play does not make it
/// direct streamable in exchange, so no direct stream that cannot start is
/// offered.
#[tokio::test]
async fn a_hidden_rtsp_source_is_not_made_direct_streamable() {
    let item_id = Uuid::from_u128(0xABCD);
    let url = "rtsp://cam:secret@192.168.1.30/stream";
    let channel = MediaSourceInfo {
        protocol: ferrofin_model::media_info::MediaProtocol::Rtsp,
        supports_direct_stream: false,
        ..tuner_source(url)
    };
    let json = post_versions(item_id, versioned(vec![channel]), &serde_json::json!({})).await;
    let source = &json["MediaSources"][0];
    assert_eq!(source["Path"], "", "{source}");
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
    assert_eq!(source["SupportsDirectStream"], false, "{source}");
    assert_eq!(source["SupportsTranscoding"], true, "{source}");
}

/// The `GET` form answers as the `POST` form does.
#[tokio::test]
async fn the_get_form_of_playback_info_hides_a_tuner_url() {
    let item_id = Uuid::from_u128(0xABCD);
    let state = versions_state(
        item_id,
        versioned(vec![tuner_source(TUNER_URL)]),
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri(format!("/Items/{item_id}/PlaybackInfo"))
                .header("X-Emby-Token", "valid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    let source = &json["MediaSources"][0];
    assert_eq!(source["Path"], "", "{source}");
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
}

/// The same request from an administrator: the URL and direct play stay.
#[tokio::test]
async fn an_administrator_keeps_a_tuner_url() {
    let item_id = Uuid::from_u128(0xABCD);
    let state = ok_state_parts(
        item_id,
        versioned(vec![tuner_source(TUNER_URL)]),
        Arc::new(ferrofin_api::test_support::FakeAdminUsers),
        Arc::new(ok_auth_context()),
        Arc::new(ok_auth_service()),
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    let json = post_playback(state, item_id, Some(&serde_json::json!({}))).await;
    let source = &json["MediaSources"][0];
    assert_eq!(source["Path"], TUNER_URL, "{source}");
    assert_eq!(source["SupportsDirectPlay"], true, "{source}");
}

/// An opened stream that is not shared keeps the tuner URL as its path. Both
/// routes that open one hide it, and a device profile that would direct play
/// the source leaves the client direct streaming it through the server: that
/// is the only way left to read it, so no `TranscodingUrl` is needed.
#[tokio::test]
async fn an_opened_tuner_source_is_hidden_on_both_routes_that_open_it() {
    let item_id = Uuid::from_u128(0xABCD);
    let opened = MediaSourceInfo {
        path: Some("http://iptv.example/live/user/secret/1.mp4".to_owned()),
        live_stream_id: Some("live-1".to_owned()),
        path_is_private: true,
        protocol: ferrofin_model::media_info::MediaProtocol::Http,
        requires_opening: true,
        is_infinite_stream: true,
        ..opened_live("aac")
    };
    let devices = || Arc::new(ferrofin_api::test_support::FakeDevices);
    let body = serde_json::json!({
        "OpenToken": "tok",
        "ItemId": item_id,
        "DeviceProfile": web_profile(),
    });

    let sources = versioned_opening(vec![tuner_source(TUNER_URL)], opened.clone());
    let json = post_open(versions_state(item_id, sources, devices()), &body).await;
    let by_open = json["MediaSource"].clone();

    let sources = versioned_opening(vec![tuner_source(TUNER_URL)], opened);
    let body = serde_json::json!({ "AutoOpenLiveStream": true, "DeviceProfile": web_profile() });
    let json = post_playback(
        versions_state(item_id, sources, devices()),
        item_id,
        Some(&body),
    )
    .await;
    let by_playback_info = json["MediaSources"][0].clone();

    for source in [by_open, by_playback_info] {
        assert_eq!(source["LiveStreamId"], "live-1", "{source}");
        assert_eq!(source["Path"], "", "{source}");
        assert_eq!(source["SupportsDirectPlay"], false, "{source}");
        assert_eq!(source["SupportsDirectStream"], true, "{source}");
        assert!(source.get("TranscodingUrl").is_none(), "{source}");
    }
}

/// A shared stream's path is the server's own buffer, which holds no
/// credentials, but the client reads it through the same route as any other
/// tuner source, so one rule covers them all.
#[tokio::test]
async fn a_buffered_tuner_source_is_hidden_too() {
    let item_id = Uuid::from_u128(0xABCD);
    let opened = MediaSourceInfo {
        path: Some(PUBLISHED_BUFFER.to_owned()),
        live_stream_id: Some("live-1".to_owned()),
        ..tuner_source(TUNER_URL)
    };
    let state = versions_state(
        item_id,
        versioned_opening(vec![tuner_source(TUNER_URL)], opened),
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    let json = post_open(state, &serde_json::json!({ "OpenToken": "tok" })).await;
    let source = &json["MediaSource"];
    assert_eq!(source["Path"], "", "{source}");
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
}

/// The decision covers the sources `create_media_source_info` builds. An opened
/// HDHomeRun stream is `Http` and requires opening like one, and a `.strm`
/// shortcut's target is `Http` too: both stay as Jellyfin answers them.
#[tokio::test]
async fn sources_that_are_not_private_keep_their_path_and_direct_play() {
    let item_id = Uuid::from_u128(0xABCD);
    let hdhomerun = MediaSourceInfo {
        id: Some("native_a_b".to_owned()),
        path: Some("http://192.168.1.20:5004/auto/v2.1".to_owned()),
        path_is_private: false,
        live_stream_id: Some("live-1".to_owned()),
        ..tuner_source(TUNER_URL)
    };
    let shortcut = MediaSourceInfo {
        id: Some("strm".to_owned()),
        path: Some("https://cdn.example/film.mp4".to_owned()),
        protocol: ferrofin_model::media_info::MediaProtocol::Http,
        is_remote: true,
        supports_direct_play: true,
        ..MediaSourceInfo::default()
    };
    // In one list with a private source, so that only that source is blanked.
    let json = post_versions(
        item_id,
        versioned(vec![hdhomerun, shortcut, tuner_source(TUNER_URL)]),
        &serde_json::json!({}),
    )
    .await;
    let sources = &json["MediaSources"];
    assert_eq!(sources[0]["Path"], "http://192.168.1.20:5004/auto/v2.1");
    assert_eq!(sources[0]["SupportsDirectPlay"], true, "{json}");
    assert_eq!(sources[1]["Path"], "https://cdn.example/film.mp4");
    assert_eq!(sources[1]["SupportsDirectPlay"], true, "{json}");
    assert_eq!(sources[2]["Path"], "", "{json}");
    assert_eq!(sources[2]["SupportsDirectPlay"], false, "{json}");
}

/// A [`DeviceManager`](ferrofin_traits::devices::DeviceManager) whose stored
/// capabilities carry the web profile, recording which device was asked for.
struct ProfileDevices {
    asked: Mutex<Option<String>>,
}

#[async_trait]
impl ferrofin_traits::devices::DeviceManager for ProfileDevices {
    async fn create_device(
        &self,
        _device: &ferrofin_db::entities::security::DeviceEntity,
    ) -> Result<ferrofin_db::entities::security::DeviceEntity, ServiceError> {
        unimplemented!()
    }
    async fn save_capabilities(
        &self,
        _device_id: &str,
        _capabilities: &ferrofin_model::session::ClientCapabilities,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_capabilities(
        &self,
        device_id: Option<&str>,
    ) -> Result<ferrofin_model::session::ClientCapabilities, ServiceError> {
        *self.asked.lock().expect("lock") = device_id.map(str::to_owned);
        Ok(ferrofin_model::session::ClientCapabilities {
            device_profile: Some(serde_json::from_value(web_profile()).expect("profile")),
            ..ferrofin_model::session::ClientCapabilities::default()
        })
    }
    async fn get_device(
        &self,
        _id: &str,
    ) -> Result<Option<ferrofin_model::dto::DeviceInfoDto>, ServiceError> {
        unimplemented!()
    }
    async fn get_devices(
        &self,
        _query: &ferrofin_traits::devices::DeviceQuery,
    ) -> Result<QueryResult<ferrofin_db::entities::security::DeviceEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_devices_for_user(
        &self,
        _user_id: Option<Uuid>,
    ) -> Result<QueryResult<ferrofin_model::dto::DeviceInfoDto>, ServiceError> {
        unimplemented!()
    }
    async fn delete_device(
        &self,
        _device: &ferrofin_db::entities::security::DeviceEntity,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn update_device(
        &self,
        _device: &ferrofin_db::entities::security::DeviceEntity,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn can_access_device(
        &self,
        _user: &UserEntity,
        _device_id: &str,
    ) -> Result<bool, ServiceError> {
        unimplemented!()
    }
    async fn update_device_options(
        &self,
        _device_id: &str,
        _device_name: Option<&str>,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_device_options(
        &self,
        _device_id: &str,
    ) -> Result<Option<ferrofin_db::entities::security::DeviceOptionsEntity>, ServiceError> {
        unimplemented!()
    }
}

#[tokio::test]
async fn a_post_without_a_profile_negotiates_with_the_stored_capabilities() {
    // AC3 cannot direct-play under the stored web profile, so a negotiated
    // response clears SupportsDirectPlay; the static source would keep it.
    let item_id = Uuid::from_u128(0xABCD);
    let devices = Arc::new(ProfileDevices {
        asked: Mutex::new(None),
    });
    let state = versions_state(
        item_id,
        versioned(vec![version("alt", "ac3")]),
        Arc::clone(&devices) as Arc<dyn ferrofin_traits::devices::DeviceManager>,
    );
    let json = post_playback(state, item_id, None).await;
    assert_eq!(
        devices.asked.lock().expect("lock").as_deref(),
        Some("dev-1")
    );
    assert_eq!(
        json["MediaSources"][0]["SupportsDirectPlay"], false,
        "{json}"
    );
}

/// `MediaInfoHelper.OpenMediaSource` (v12.2): with a posted `DeviceProfile`,
/// the opened source is negotiated as PlaybackInfo negotiates — here AC3
/// audio the profile cannot play loses the source its direct play (it kept
/// `SupportsDirectPlay: true` before; the test user's policy permits no
/// transcode, so no transcoding URL is built, as in the PlaybackInfo tests).
#[tokio::test]
async fn open_live_stream_negotiates_the_opened_source_against_the_posted_profile() {
    let item_id = Uuid::from_u128(0xABCD);
    let sources = versioned_opening(vec![version("v1", "aac")], opened_live("ac3"));
    let state = versions_state(
        item_id,
        sources,
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    let json = post_open(
        state,
        &serde_json::json!({"OpenToken": "tok", "ItemId": item_id, "DeviceProfile": web_profile()}),
    )
    .await;
    let source = &json["MediaSource"];
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
}

/// Without a profile (none posted, none stored for the device), an opened
/// source's existing transcoding URL is tagged with its live stream.
#[tokio::test]
async fn open_live_stream_without_a_profile_tags_the_transcoding_url_with_its_live_stream() {
    let item_id = Uuid::from_u128(0xABCD);
    let opened = MediaSourceInfo {
        transcoding_url: Some("/videos/x/master.m3u8?MediaSourceId=opened".to_owned()),
        ..opened_live("aac")
    };
    let sources = versioned_opening(vec![version("v1", "aac")], opened);
    let state = versions_state(
        item_id,
        sources,
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    let json = post_open(
        state,
        &serde_json::json!({"OpenToken": "tok", "ItemId": item_id}),
    )
    .await;
    assert_eq!(
        json["MediaSource"]["TranscodingUrl"],
        "/videos/x/master.m3u8?MediaSourceId=opened&LiveStreamId=live-1"
    );
}

/// PlaybackInfo's `AutoOpenLiveStream` opens through the same
/// `OpenMediaSource`, so the opened source is negotiated against the
/// posted profile too.
#[tokio::test]
async fn auto_open_negotiates_the_opened_source_against_the_posted_profile() {
    let item_id = Uuid::from_u128(0xABCD);
    let channel = MediaSourceInfo {
        id: Some("channel".to_owned()),
        requires_opening: true,
        open_token: Some("tok".to_owned()),
        ..MediaSourceInfo::default()
    };
    let sources = versioned_opening(vec![channel], opened_live("ac3"));
    let json = post_versions(
        item_id,
        sources,
        &serde_json::json!({"AutoOpenLiveStream": true, "DeviceProfile": web_profile()}),
    )
    .await;
    let source = &json["MediaSources"][0];
    assert_eq!(source["Id"], "opened");
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
}

/// With no profile posted, `OpenMediaSource` negotiates against the profile the
/// device last reported, and narrows the opened source's container list to the
/// one that profile plays (`NormalizeMediaSourceContainer`).
#[tokio::test]
async fn open_live_stream_negotiates_against_the_stored_profile_and_normalizes_the_container() {
    let item_id = Uuid::from_u128(0xABCD);
    let devices = Arc::new(ProfileDevices {
        asked: Mutex::new(None),
    });
    let opened = MediaSourceInfo {
        container: Some("mov,mp4,m4a".to_owned()),
        ..opened_live("ac3")
    };
    let state = versions_state(
        item_id,
        versioned_opening(vec![version("v1", "aac")], opened),
        Arc::clone(&devices) as Arc<dyn ferrofin_traits::devices::DeviceManager>,
    );
    let json = post_open(
        state,
        &serde_json::json!({"OpenToken": "tok", "ItemId": item_id}),
    )
    .await;
    assert_eq!(
        devices.asked.lock().expect("lock").as_deref(),
        Some("dev-1")
    );
    let source = &json["MediaSource"];
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
    assert_eq!(source["Container"], "mp4", "{source}");
}

/// Negotiating needs the item: an unknown `ItemId` with a profile is a 404
/// (upstream's `ResourceNotFoundException`). The answer names no live stream,
/// so the one just opened is closed.
#[tokio::test]
async fn open_live_stream_with_a_profile_for_an_unknown_item_is_not_found() {
    let item_id = Uuid::from_u128(0xABCD);
    let sources = versioned_opening(vec![version("v1", "aac")], opened_live("ac3"));
    let state = versions_state(
        item_id,
        Arc::clone(&sources),
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    let response = open_response(
        state,
        &serde_json::json!({
            "OpenToken": "tok",
            "ItemId": Uuid::from_u128(0xDEAD),
            "DeviceProfile": web_profile()
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(sources.closed().await, ["live-1"]);
}

/// Only the answer tells a client the id it closes the stream by: the stream
/// stays open for one that takes it, and is closed for one that has hung up.
#[rstest::rstest]
#[case::playback_info(
    "/Items/0000000000000000000000000000abcd/PlaybackInfo",
    serde_json::json!({"AutoOpenLiveStream": true})
)]
#[case::open("/LiveStreams/Open", serde_json::json!({"OpenToken": "tok"}))]
#[tokio::test]
async fn a_live_stream_stays_open_only_for_a_client_that_takes_the_answer(
    #[case] uri: &str,
    #[case] body: serde_json::Value,
) {
    let channel = MediaSourceInfo {
        requires_opening: true,
        open_token: Some("tok".to_owned()),
        ..MediaSourceInfo::default()
    };
    let sources = versioned(vec![channel]);
    let state = versions_state(
        Uuid::from_u128(0xABCD),
        Arc::clone(&sources),
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );

    let taken = post_response(state.clone(), uri, &body).await;
    assert_eq!(taken.status(), StatusCode::OK);
    let length = taken.headers()[header::CONTENT_LENGTH].clone();
    let taken = axum::body::to_bytes(taken.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(length, taken.len().to_string());
    assert!(String::from_utf8_lossy(&taken).contains(r#""LiveStreamId":"live-1""#));
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(sources.closed.lock().expect("lock").is_empty());

    drop(post_response(state, uri, &body).await);
    assert_eq!(sources.closed().await, ["live-1"]);
}

/// [`FakeConfig`] whose encoding options set `EnableSubtitleExtraction`.
struct ExtractionConfig(bool);

#[async_trait]
impl ferrofin_traits::configuration::ServerConfigurationManager for ExtractionConfig {
    fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
        ferrofin_traits::configuration::ServerConfigurationManager::application_paths(&FakeConfig)
    }
    async fn configuration(
        &self,
    ) -> Result<Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError> {
        FakeConfig.configuration().await
    }
    async fn update_configuration(
        &self,
        _configuration: &ferrofin_model::configuration::ServerConfiguration,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn get_branding(
        &self,
    ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
        unimplemented!("fake")
    }
    async fn update_branding(
        &self,
        _branding: &ferrofin_model::branding::BrandingOptions,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn get_encoding_options(
        &self,
    ) -> Result<ferrofin_model::configuration::EncodingOptions, ServiceError> {
        Ok(ferrofin_model::configuration::EncodingOptions {
            enable_subtitle_extraction: self.0,
            ..ferrofin_model::configuration::EncodingOptions::default()
        })
    }
}

/// The authenticated user, with a policy that allows every transcode.
fn transcoding_auth() -> FixedAuth {
    FixedAuth(AuthorizationInfo {
        user: Some(Arc::new(user_entity(USER_ID, "alice"))),
        user_policy: Some(Arc::new(ferrofin_model::users::UserPolicy {
            enable_audio_playback_transcoding: true,
            enable_video_playback_transcoding: true,
            enable_playback_remuxing: true,
            ..ferrofin_model::users::UserPolicy::default()
        })),
        device_id: Some("dev-1".to_owned()),
        is_authenticated: true,
        ..AuthorizationInfo::default()
    })
}

/// `MediaEncoder.CanExtractSubtitles` answers `EnableSubtitleExtraction`
/// (jellyfin/jellyfin#16380): during a transcode, an embedded text
/// subtitle is delivered External to a profile that takes it while the
/// setting is on, and burned in (Encode) while it is off.
#[tokio::test]
async fn the_subtitle_extraction_setting_decides_external_delivery_in_a_transcode() {
    for (extraction, expected) in [(true, "External"), (false, "Encode")] {
        let item_id = Uuid::from_u128(0x5AB);
        let primary = item_id.simple().to_string();
        // dts audio the profile cannot play: the source is transcoded. Its
        // embedded subrip can be served on its own, as a probe reports it.
        let mut source = version(&primary, "dts");
        source.media_streams[3].supports_external_stream = true;
        let state = ok_state_parts_with_config(
            item_id,
            versioned(vec![source]),
            Arc::new(OkUsers),
            Arc::new(transcoding_auth()),
            Arc::new(transcoding_auth()),
            Arc::new(ferrofin_api::test_support::FakeDevices),
            Arc::new(ExtractionConfig(extraction)),
        )
        .with_encoder_support(Arc::new(ferrofin_api::test_support::CommonEncoders));
        let body = serde_json::json!({
            "DeviceProfile": web_profile(),
            "MediaSourceId": primary,
            "SubtitleStreamIndex": 3,
        });
        let json = post_playback(state, item_id, Some(&body)).await;
        let source = &json["MediaSources"][0];
        assert!(source["TranscodingUrl"].is_string(), "transcoded: {json}");
        let subtitle = source["MediaStreams"]
            .as_array()
            .expect("streams")
            .iter()
            .find(|stream| stream["Index"] == 3)
            .expect("the subtitle stream");
        assert_eq!(
            subtitle["DeliveryMethod"], expected,
            "extraction {extraction}: {subtitle}"
        );
    }
}

/// An `mkv` source with `video` video and 5.1 AC3 audio, as a scan reports one.
fn mkv_source(id: &str, video: &str) -> MediaSourceInfo {
    use ferrofin_model::entities::MediaStreamType;
    use ferrofin_model::entities_media::MediaStream;
    MediaSourceInfo {
        id: Some(id.to_owned()),
        path: Some(format!("/media/{id}.mkv")),
        container: Some("mkv".to_owned()),
        bitrate: Some(8_000_000),
        supports_direct_play: true,
        supports_direct_stream: true,
        supports_transcoding: true,
        default_audio_stream_index: Some(1),
        media_streams: vec![
            MediaStream {
                stream_type: MediaStreamType::Video,
                index: 0,
                codec: Some(video.to_owned()),
                ..MediaStream::default()
            },
            MediaStream {
                stream_type: MediaStreamType::Audio,
                index: 1,
                codec: Some("ac3".to_owned()),
                channels: Some(6),
                ..MediaStream::default()
            },
        ],
        ..MediaSourceInfo::default()
    }
}

/// A profile that direct plays the `direct_play` containers with its video
/// codecs and transcodes to the HLS `hls` profiles, each a container with its
/// video codecs, in order. Every profile takes AAC and AC3 audio.
fn hls_client(direct_play: (&str, &str), hls: &[(&str, &str)]) -> serde_json::Value {
    let transcoding: Vec<serde_json::Value> = hls
        .iter()
        .map(|(container, video)| {
            serde_json::json!({
                "Container": container, "Type": "Video", "VideoCodec": video,
                "AudioCodec": "aac,ac3", "Protocol": "hls", "Context": "Streaming"
            })
        })
        .collect();
    serde_json::json!({
        "DirectPlayProfiles": [{
            "Container": direct_play.0, "Type": "Video",
            "VideoCodec": direct_play.1, "AudioCodec": "aac,ac3"
        }],
        "TranscodingProfiles": transcoding,
    })
}

/// The value of the `name` query parameter in `url`.
fn url_param<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    url.split(['?', '&'])
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

/// POSTs `body` to the PlaybackInfo of an item whose one source is `source`,
/// as a user who may transcode, and returns that source.
async fn negotiate(source: MediaSourceInfo, body: &serde_json::Value) -> serde_json::Value {
    let item_id = Uuid::from_u128(0x1019);
    let state = ok_state_parts(
        item_id,
        versioned(vec![source]),
        Arc::new(OkUsers),
        Arc::new(transcoding_auth()),
        Arc::new(transcoding_auth()),
        Arc::new(ferrofin_api::test_support::FakeDevices),
    )
    .with_encoder_support(Arc::new(ferrofin_api::test_support::CommonEncoders));
    let json = post_playback(state, item_id, Some(body)).await;
    json["MediaSources"][0].clone()
}

/// The source's transcoding URL's `SegmentContainer` and `VideoCodec`, and
/// its `TranscodingContainer`, checking that it transcodes over HLS.
fn hls_transcode(source: &serde_json::Value) -> (&str, &str, &str) {
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
    assert_eq!(source["TranscodingSubProtocol"], "hls", "{source}");
    let url = source["TranscodingUrl"].as_str().expect("a transcode");
    (
        url_param(url, "SegmentContainer").expect("a segment container"),
        url_param(url, "VideoCodec").expect("the video codecs"),
        source["TranscodingContainer"]
            .as_str()
            .expect("a transcoding container"),
    )
}

/// gl-1019: the HLS segment container is the one the StreamBuilder
/// negotiated, the chosen transcoding profile's: upstream's `StreamInfo.ToUrl`
/// writes `playlistItem.Container` as `SegmentContainer`, with no override for
/// the source's video codec. `SetDeviceSpecificData` also switches the
/// builder's direct stream off, so a source the client cannot direct play is
/// negotiated against the transcoding profiles and never hands back its own
/// container (`mkv`). The first two cases are Jellyfin for Android 2.7.3's
/// profile, the report's: Jellyfin 12.2 sends it h264 in MPEG-TS segments.
#[rstest::rstest]
#[case::a_ts_profile_gets_hevc_transcoded_into_ts(
    ("mp4,mkv", "h264"),
    &[("ts", "h264"), ("mkv", "h264")],
    "hevc",
    "ts",
    "h264"
)]
#[case::a_ts_profile_gets_av1_transcoded_into_ts(
    ("mp4,mkv", "h264"),
    &[("ts", "h264"), ("mkv", "h264")],
    "av1",
    "ts",
    "h264"
)]
#[case::an_mp4_profile_gets_hevc_copied_into_fmp4(
    ("mp4,m4v", "h264,hevc"),
    &[("mp4", "hevc,h264"), ("ts", "h264")],
    "hevc",
    "mp4",
    "hevc,h264"
)]
#[case::hevc_without_an_mp4_profile_is_transcoded_into_ts(
    ("mp4,m4v", "h264,hevc"),
    &[("ts", "h264")],
    "hevc",
    "ts",
    "h264"
)]
#[case::the_source_container_is_never_the_segment_container(
    ("mp4", "h264"),
    &[("mp4", "h264")],
    "h264",
    "mp4",
    "h264"
)]
#[case::a_profile_that_can_copy_the_video_ranks_first(
    ("mp4,m4v", "h264,hevc"),
    &[("ts", "h264"), ("mp4", "hevc,h264")],
    "hevc",
    "mp4",
    "hevc,h264"
)]
#[tokio::test]
async fn the_hls_segment_container_is_the_negotiated_one(
    #[case] direct_play: (&str, &str),
    #[case] hls: &[(&str, &str)],
    #[case] source_video: &str,
    #[case] segment_container: &str,
    #[case] video_codec: &str,
) {
    let source = negotiate(
        mkv_source(&Uuid::from_u128(0x1019).simple().to_string(), source_video),
        &serde_json::json!({"DeviceProfile": hls_client(direct_play, hls)}),
    )
    .await;
    assert_eq!(
        hls_transcode(&source),
        (segment_container, video_codec, segment_container),
        "{source}"
    );
}

/// gl-1019: `SetDeviceSpecificData` hands the client's `AllowVideoStreamCopy`
/// to the StreamBuilder, which ranks a profile that can copy the video first
/// only while copying is allowed; with it vetoed the profiles keep their order.
#[tokio::test]
async fn a_stream_copy_veto_keeps_the_profiles_in_their_order() {
    let profile = hls_client(
        ("mp4,m4v", "h264,hevc"),
        &[("ts", "h264"), ("mp4", "hevc,h264")],
    );
    let source = negotiate(
        mkv_source(&Uuid::from_u128(0x1019).simple().to_string(), "hevc"),
        &serde_json::json!({"DeviceProfile": profile, "AllowVideoStreamCopy": false}),
    )
    .await;
    assert_eq!(hls_transcode(&source), ("ts", "h264", "ts"), "{source}");
}

/// A profile that direct plays h264 in `mp4` and transcodes to HLS `ts` with
/// AAC, then HLS `mp4` with AC3 or AAC.
fn ac3_copy_client() -> serde_json::Value {
    serde_json::json!({
        "DirectPlayProfiles": [
            {"Container": "mp4", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac"}
        ],
        "TranscodingProfiles": [
            {"Container": "ts", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac",
             "Protocol": "hls", "Context": "Streaming"},
            {"Container": "mp4", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "ac3,aac",
             "Protocol": "hls", "Context": "Streaming"}
        ]
    })
}

/// gl-1019: the StreamBuilder also ranks a profile that can copy the audio
/// first (the source's AC3 here), but only while the client's
/// `AllowAudioStreamCopy` lets it; vetoed, the profiles keep their order.
#[rstest::rstest]
#[case::copy_allowed(true, "mp4")]
#[case::copy_vetoed(false, "ts")]
#[tokio::test]
async fn a_profile_that_can_copy_the_audio_ranks_first_while_copying_is_allowed(
    #[case] allow_audio_stream_copy: bool,
    #[case] segment_container: &str,
) {
    let source = negotiate(
        mkv_source(&Uuid::from_u128(0x1019).simple().to_string(), "h264"),
        &serde_json::json!({
            "DeviceProfile": ac3_copy_client(),
            "AllowAudioStreamCopy": allow_audio_stream_copy,
        }),
    )
    .await;
    assert_eq!(
        hls_transcode(&source),
        (segment_container, "h264", segment_container),
        "{source}"
    );
}

/// gl-1019: the transcode takes the audio-channel cap of the profile the
/// StreamBuilder chose (`SetStreamInfoOptionsFromTranscodingProfile`), and
/// never one borrowed from another HLS profile.
#[rstest::rstest]
#[case::the_chosen_profile_caps_the_channels(Some("2"), None, Some("2"))]
#[case::another_profiles_cap_is_not_borrowed(None, Some("2"), None)]
#[tokio::test]
async fn the_channel_cap_is_the_chosen_profiles_own(
    #[case] ts_cap: Option<&str>,
    #[case] mp4_cap: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut profile = hls_client(("mp4", "h264"), &[("ts", "h264"), ("mp4", "h264")]);
    profile["TranscodingProfiles"][0]["MaxAudioChannels"] = serde_json::json!(ts_cap);
    profile["TranscodingProfiles"][1]["MaxAudioChannels"] = serde_json::json!(mp4_cap);
    let source = negotiate(
        mkv_source(&Uuid::from_u128(0x1019).simple().to_string(), "h264"),
        &serde_json::json!({"DeviceProfile": profile}),
    )
    .await;
    assert_eq!(hls_transcode(&source).0, "ts", "{source}");
    let url = source["TranscodingUrl"].as_str().expect("a transcode");
    assert_eq!(
        url_param(url, "TranscodingMaxAudioChannels"),
        expected,
        "{url}"
    );
}

/// gl-1019, gl-1023: with no transcoding profile chosen (the source can neither
/// be transcoded nor remuxed), the stream keeps `StreamInfo`'s defaults, no
/// container and the `http` sub-protocol, so `StreamInfo.ToUrl` builds a bare
/// `/videos/{id}/stream` URL naming no container, and the source keeps its own
/// `TranscodingContainer` and `TranscodingSubProtocol`, which only a chosen
/// profile stamps (`SetStreamInfoOptionsFromTranscodingProfile`). A
/// transcoding URL is still built because the `SupportsTranscoding` that
/// `SetDeviceSpecificData` recomputes is true: the source already names a
/// `TranscodingContainer`, and the profile has a video transcoding profile.
/// The source's `mkv` is one no profile here and no container rule would
/// produce.
#[tokio::test]
async fn without_a_chosen_profile_the_url_names_no_container() {
    let id = Uuid::from_u128(0x1019);
    let mut source = mkv_source(&id.simple().to_string(), "hevc");
    source.supports_transcoding = false;
    source.supports_direct_stream = false;
    source.transcoding_container = Some("mkv".to_owned());
    source.transcoding_sub_protocol = ferrofin_model::data::MediaStreamProtocol::hls;
    let source = negotiate(
        source,
        &serde_json::json!({"DeviceProfile": hls_client(("mp4", "h264"), &[("ts", "h264")])}),
    )
    .await;
    let url = source["TranscodingUrl"].as_str().expect("a transcode");
    assert!(url.starts_with(&format!("/videos/{id}/stream?")), "{url}");
    assert_eq!(url_param(url, "SegmentContainer"), None, "{url}");
    assert_eq!(source["TranscodingContainer"], "mkv", "{source}");
    assert_eq!(source["TranscodingSubProtocol"], "hls", "{source}");
}

/// gl-1019: a profile with no video transcoding profile gets no transcode for a
/// source it cannot direct play, as from Jellyfin, whose PlaybackInfo never
/// offers the builder's direct stream. Ferrofin used to hand it an HLS remux.
#[tokio::test]
async fn a_profile_without_transcoding_profiles_gets_no_transcode() {
    let profile = serde_json::json!({
        "DirectPlayProfiles": [
            {"Container": "mp4", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac,ac3"}
        ]
    });
    let source = negotiate(
        mkv_source(&Uuid::from_u128(0x1019).simple().to_string(), "h264"),
        &serde_json::json!({"DeviceProfile": profile}),
    )
    .await;
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
    assert_eq!(source["SupportsDirectStream"], false, "{source}");
    assert_eq!(source["SupportsTranscoding"], false, "{source}");
    assert!(source.get("TranscodingUrl").is_none(), "{source}");
}

/// gl-1023: a transcode negotiated against an `http` (progressive) profile is
/// delivered with that profile's protocol, as `StreamInfo.ToUrl` builds it:
/// `/videos/{id}/stream.{container}` with the start position and no HLS
/// segment container, and the profile's own video codecs (the HLS codec filter
/// applies only to an `hls` profile, so `webm` keeps VP8). An external
/// subtitle's `DeliveryUrl` starts at the same position, since the progressive
/// output starts there (`GetSubtitleProfiles`; an HLS one starts at 0). The
/// profiles have the shape of the `Chrome-NoHLS` and Tizen fixtures' `http`
/// ones.
#[rstest::rstest]
#[case::mp4("mp4", "h264", "aac", "hevc", "h264")]
#[case::webm("webm", "vp8,vp9", "vorbis,opus", "vp9", "vp8,vp9")]
#[tokio::test]
async fn an_http_profile_is_streamed_progressively(
    #[case] container: &str,
    #[case] video: &str,
    #[case] audio: &str,
    #[case] source_video: &str,
    #[case] video_codec: &str,
) {
    let id = Uuid::from_u128(0x1019);
    let profile = serde_json::json!({
        "DirectPlayProfiles": [
            {"Container": "mp4", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac"}
        ],
        "TranscodingProfiles": [{
            "Container": container, "Type": "Video", "VideoCodec": video,
            "AudioCodec": audio, "Protocol": "http", "Context": "Streaming"
        }],
        "SubtitleProfiles": [{"Format": "vtt", "Method": "External"}],
    });
    let mut source = mkv_source(&id.simple().to_string(), source_video);
    source
        .media_streams
        .push(ferrofin_model::entities_media::MediaStream {
            stream_type: ferrofin_model::entities::MediaStreamType::Subtitle,
            index: 2,
            codec: Some("subrip".to_owned()),
            supports_external_stream: true,
            ..ferrofin_model::entities_media::MediaStream::default()
        });
    let source = negotiate(
        source,
        &serde_json::json!({"DeviceProfile": profile, "StartTimeTicks": 600_000_000}),
    )
    .await;
    let subtitle = &source["MediaStreams"][2];
    assert_eq!(subtitle["DeliveryMethod"], "External", "{subtitle}");
    let delivery = subtitle["DeliveryUrl"].as_str().expect("a delivery URL");
    assert!(
        delivery.contains("/Subtitles/2/600000000/Stream.vtt"),
        "{delivery}"
    );
    assert_eq!(source["SupportsDirectPlay"], false, "{source}");
    assert_eq!(source["TranscodingSubProtocol"], "http", "{source}");
    assert_eq!(source["TranscodingContainer"], container, "{source}");
    let url = source["TranscodingUrl"].as_str().expect("a transcode");
    assert!(
        url.starts_with(&format!("/videos/{id}/stream.{container}?")),
        "{url}"
    );
    assert_eq!(url_param(url, "SegmentContainer"), None, "{url}");
    assert_eq!(url_param(url, "StartTimeTicks"), Some("600000000"), "{url}");
    assert_eq!(url_param(url, "VideoCodec"), Some(video_codec), "{url}");
}

/// gl-1022: `SetDeviceSpecificData` applies the client's `EnableDirectPlay=false`
/// to the source only (`SupportsDirectPlay = false`), so the builder still
/// evaluates the direct-play profiles and reports why they fail: an `mkv` the
/// client plays only in `mp4` transcodes with `ContainerNotSupported`, vetoed
/// or not, and one it could direct play (jellyfin-web's forced transcode)
/// with `DirectPlayError`, as `GetVideoDirectPlayProfile` reports a profile
/// that fits but whose method is vetoed.
#[rstest::rstest]
#[case::container_not_supported(("mp4", "h264"), true, "ContainerNotSupported")]
#[case::container_not_supported_vetoed(("mp4", "h264"), false, "ContainerNotSupported")]
#[case::direct_playable_vetoed(("mkv", "h264"), false, "DirectPlayError")]
#[tokio::test]
async fn a_direct_play_veto_keeps_the_direct_play_transcode_reasons(
    #[case] direct_play_profile: (&str, &str),
    #[case] direct_play: bool,
    #[case] reasons: &str,
) {
    let source = negotiate(
        mkv_source(&Uuid::from_u128(0x1019).simple().to_string(), "h264"),
        &serde_json::json!({
            "DeviceProfile": hls_client(direct_play_profile, &[("ts", "h264")]),
            "EnableDirectPlay": direct_play,
        }),
    )
    .await;
    assert_eq!(hls_transcode(&source).0, "ts", "{source}");
    let url = source["TranscodingUrl"].as_str().expect("a transcode");
    assert_eq!(url_param(url, "TranscodeReasons"), Some(reasons), "{url}");
}

/// `source` carrying one font attachment at stream index `index`.
fn with_font(source: MediaSourceInfo, index: i32) -> MediaSourceInfo {
    MediaSourceInfo {
        media_attachments: vec![ferrofin_model::entities_media::MediaAttachment {
            codec: Some("ttf".to_owned()),
            index,
            file_name: Some("font.ttf".to_owned()),
            mime_type: Some("application/x-truetype-font".to_owned()),
            ..Default::default()
        }],
        ..source
    }
}

/// The `DeliveryUrl` of each source's first attachment, by source id.
fn attachment_urls(sources: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
    let mut urls: Vec<_> = sources
        .as_array()
        .expect("sources")
        .iter()
        .map(|source| {
            (
                source["Id"].as_str().expect("id").to_owned(),
                source["MediaAttachments"][0]["DeliveryUrl"].clone(),
            )
        })
        .collect();
    urls.sort_by(|a, b| a.0.cmp(&b.0));
    urls
}

/// gl-1134: `MediaInfoHelper.SetDeviceSpecificData` (v12.4) ends by giving
/// every attachment of each negotiated source the URL
/// `/Videos/{item.Id}/{mediaSource.Id}/Attachments/{Index}`, the item id in
/// .NET's default (hyphenated) spelling and the queried item's for every
/// version. jellyfin-web hands each font's URL to its ASS renderer. Without a
/// profile (none posted, none stored) no source is negotiated, so none gets
/// one, as upstream calls `SetDeviceSpecificData` only with a profile.
#[tokio::test]
async fn a_negotiated_source_gives_each_attachment_its_delivery_url() {
    let item_id = Uuid::from_u128(0xABCD);
    let sources = || {
        versioned(vec![
            with_font(version("v1", "aac"), 4),
            with_font(version("v2", "ac3"), 5),
        ])
    };
    let json = post_versions(
        item_id,
        sources(),
        &serde_json::json!({"DeviceProfile": web_profile()}),
    )
    .await;
    let item = item_id.as_hyphenated();
    assert_eq!(
        attachment_urls(&json["MediaSources"]),
        [
            (
                "v1".to_owned(),
                serde_json::json!(format!("/Videos/{item}/v1/Attachments/4"))
            ),
            (
                "v2".to_owned(),
                serde_json::json!(format!("/Videos/{item}/v2/Attachments/5"))
            ),
        ],
        "{json}"
    );

    let json = post_versions(item_id, sources(), &serde_json::json!({})).await;
    assert_eq!(
        attachment_urls(&json["MediaSources"]),
        [
            ("v1".to_owned(), serde_json::Value::Null),
            ("v2".to_owned(), serde_json::Value::Null),
        ],
        "{json}"
    );
}

/// gl-1134: `POST /LiveStreams/Open` negotiates the opened source through the
/// same `SetDeviceSpecificData` (`MediaInfoHelper.OpenMediaSource`), so its
/// attachments get their URLs under the requested item.
#[tokio::test]
async fn an_opened_live_stream_gives_each_attachment_its_delivery_url() {
    let item_id = Uuid::from_u128(0xABCD);
    let sources = versioned_opening(vec![version("v1", "aac")], with_font(opened_live("aac"), 6));
    let state = versions_state(
        item_id,
        sources,
        Arc::new(ferrofin_api::test_support::FakeDevices),
    );
    let json = post_open(
        state,
        &serde_json::json!({"OpenToken": "tok", "ItemId": item_id, "DeviceProfile": web_profile()}),
    )
    .await;
    assert_eq!(
        json["MediaSource"]["MediaAttachments"][0]["DeliveryUrl"],
        format!("/Videos/{}/opened/Attachments/6", item_id.as_hyphenated()),
        "{json}"
    );
}
