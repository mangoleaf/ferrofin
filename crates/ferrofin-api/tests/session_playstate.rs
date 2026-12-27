//! Batch-5 handler **success-path** tests: Playstate + Session playback
//! reporting.
//!
//! Each test drives one real handler through `tower::ServiceExt::oneshot` with
//! stub `ferrofin-traits` impls that authenticate and record their calls, asserting
//! the success status (and body shape / recorded arguments). A [`RecordingSessions`]
//! captures the last command/capabilities/logout/etc.; a [`RecordingUserData`]
//! captures the mark-played / mark-unplayed calls. Managers a handler never
//! touches reuse the `test_support` panic fakes, catching a stray call.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeAppHost, FakeConfig, FakeDto, FakeMediaSources, FakeMusic, FakeProviders, FakeSearch,
    FakeSimilarItems, FakeSystem, FakeUserViews, fake_user_entity,
};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::security::DeviceEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::dto::{
    BaseItemDto, NameIdPair, SessionInfoDto, UpdateUserItemDataDto, UserItemDataDto,
};
use ferrofin_model::session::{
    ClientCapabilities, GeneralCommand, GeneralCommandType, MessageCommand, PlayMethod,
    PlayRequest, PlaybackProgressInfo, PlaybackStartInfo, PlaybackStopInfo, PlaystateCommand,
    PlaystateRequest, SessionMessageType, SessionUserInfo, TranscodingInfo,
};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, UserDataManager, UserManager};
use ferrofin_traits::media_encoding::{
    HlsStreamManager, HlsStreamRequest, ServedFile, TranscodingJobHandle, TranscodingJobType,
};
use ferrofin_traits::net::{AuthService, AuthorizationContext, RequestContext};
use ferrofin_traits::options::{
    AuthorizationInfo, DeleteOptions, InternalItemsQuery, InternalPeopleQuery,
};
use ferrofin_traits::session::{AuthenticationRequest, AuthenticationResultData, SessionManager};
use ferrofin_traits::stubs::{
    DisabledAttachmentExtractor, PlaybackRequest, SyncPlayManager, SyncPlayNowPlaying,
    SyncPlaySession,
};
use tower::ServiceExt;
use uuid::Uuid;

use ferrofin_model::sync_play::GroupInfoDto;

const USER_ID: Uuid = Uuid::from_u128(0x1234_5678);
const GUEST_ID: Uuid = Uuid::from_u128(0x9999);
const ITEM_ID: Uuid = Uuid::from_u128(0xBEEF);
const SESSION_ID: &str = "session-current";

/// Builds a minimal [`UserEntity`] with the given id/name; neutral zero fields.
fn user_entity(id: Uuid, username: &str) -> UserEntity {
    UserEntity {
        password: Some("hashed".to_owned()),
        ..fake_user_entity(id, username)
    }
}

/// A blank [`UserItemDataDto`] carrying the given item id + played flag.
fn data_dto(item_id: Uuid, played: bool) -> UserItemDataDto {
    UserItemDataDto {
        rating: None,
        played_percentage: None,
        unplayed_item_count: None,
        playback_position_ticks: 0,
        play_count: i32::from(played),
        is_favorite: false,
        likes: None,
        last_played_date: None,
        played,
        key: item_id.to_string(),
        item_id,
    }
}

/// An [`AuthService`]/[`AuthorizationContext`] authenticating as [`USER_ID`],
/// carrying a token + client/device fields (so session-id resolution runs).
/// `elevated` authenticates as an API key. Off by default: `GET /Auth/Providers` and `GET /Auth/PasswordResetProviders` are,
/// but most routes in this file are not, and over-gating them would break
/// ordinary clients.
struct OkAuth {
    elevated: bool,
    /// An API key: no user behind the token.
    api_key: bool,
}

impl OkAuth {
    fn info(&self) -> AuthorizationInfo {
        if self.api_key {
            AuthorizationInfo {
                is_api_key: true,
                user: None,
                ..authed_info()
            }
        } else {
            authed_info_as(self.elevated)
        }
    }
}

fn authed_info_as(elevated: bool) -> AuthorizationInfo {
    AuthorizationInfo {
        is_api_key: elevated,
        ..authed_info()
    }
}

fn authed_info() -> AuthorizationInfo {
    AuthorizationInfo {
        device_id: Some("dev-1".to_owned()),
        device: Some("Test Device".to_owned()),
        client: Some("TestClient".to_owned()),
        version: Some("1.0".to_owned()),
        token: Some("token-abc".into()),
        is_api_key: false,
        user: Some(Arc::new(user_entity(USER_ID, "alice"))),
        user_policy: None,
        is_authenticated: true,
        remote_endpoint: Some("203.0.113.9".to_owned()),
    }
}

#[async_trait]
impl AuthService for OkAuth {
    async fn authenticate(&self, _r: &RequestContext) -> Result<AuthorizationInfo, ServiceError> {
        Ok(self.info())
    }
}

#[async_trait]
impl AuthorizationContext for OkAuth {
    async fn get_authorization_info(
        &self,
        _r: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        Ok(self.info())
    }
}

/// A [`UserManager`] resolving the caller + guest and canned auth providers.
struct OkUsers;

#[async_trait]
impl UserManager for OkUsers {
    async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        if id == USER_ID {
            Ok(Some(user_entity(USER_ID, "alice")))
        } else if id == GUEST_ID {
            Ok(Some(user_entity(GUEST_ID, "guest")))
        } else {
            Ok(None)
        }
    }
    async fn get_authentication_providers(&self) -> Result<Vec<NameIdPair>, ServiceError> {
        Ok(vec![NameIdPair {
            name: Some("Default".to_owned()),
            id: Some("default".to_owned()),
        }])
    }
    async fn get_password_reset_providers(&self) -> Result<Vec<NameIdPair>, ServiceError> {
        Ok(vec![NameIdPair {
            name: Some("Reset".to_owned()),
            id: Some("reset".to_owned()),
        }])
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
            ..ferrofin_model::dto::UserDto::default()
        })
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
    async fn get_user_by_name(&self, _n: &str) -> Result<Option<UserEntity>, ServiceError> {
        unimplemented!()
    }
    async fn rename_user(&self, _u: Uuid, _o: &str, _n: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn update_user(&self, _u: &UserEntity) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn create_user(&self, _n: &str) -> Result<UserEntity, ServiceError> {
        unimplemented!()
    }
    async fn delete_user(&self, _u: Uuid) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn reset_password(&self, _u: Uuid) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn change_password(&self, _u: Uuid, _p: &str) -> Result<(), ServiceError> {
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
    async fn update_configuration(
        &self,
        _u: Uuid,
        _c: &ferrofin_model::configuration::UserConfiguration,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn update_policy(
        &self,
        _u: Uuid,
        _p: &ferrofin_model::users::UserPolicy,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn clear_profile_image(&self, _u: &UserEntity) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// A [`LibraryManager`] that resolves [`ITEM_ID`] and nothing else.
struct OkLibrary;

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
        Ok((id == ITEM_ID).then(|| item_entity(ITEM_ID)))
    }
    async fn query_items(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_item_ids(&self, _q: &InternalItemsQuery) -> Result<Vec<Uuid>, ServiceError> {
        unimplemented!()
    }
    async fn get_item_list(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_latest_item_list(
        &self,
        _q: &InternalItemsQuery,
        _c: ferrofin_model::data::CollectionType,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!()
    }
    async fn update_items(
        &self,
        _i: &[BaseItemEntity],
        _p: Option<Uuid>,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn delete_item(&self, _id: Uuid, _o: &DeleteOptions) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_people(
        &self,
        _q: &InternalPeopleQuery,
    ) -> Result<Vec<ferrofin_db::entities::base_items::PeopleEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_people_names(
        &self,
        _q: &InternalPeopleQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!()
    }
    async fn get_count(&self, _q: &InternalItemsQuery) -> Result<i32, ServiceError> {
        unimplemented!()
    }
    async fn get_item_counts(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
        unimplemented!()
    }
    async fn get_genres(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!()
    }
    async fn get_studios(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!()
    }
    async fn get_artists(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!()
    }
    async fn get_music_genres(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!()
    }
    async fn get_album_artists(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<
        ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
        ServiceError,
    > {
        unimplemented!()
    }
    async fn get_query_filters_legacy(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
        unimplemented!()
    }
    async fn get_media_stream_languages(
        &self,
        _t: ferrofin_model::entities::MediaStreamType,
        _q: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!()
    }
    async fn queue_library_scan(&self) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// Builds a minimal [`BaseItemEntity`] for [`ITEM_ID`] (Movie).
fn item_entity(id: Uuid) -> BaseItemEntity {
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
        is_movie: true,
        is_repeat: false,
        is_series: false,
        is_virtual_item: false,
        lufs: None,
        media_type: None,
        name: Some("Movie".to_owned()),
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
        type_: "Movie".to_owned(),
        unrated_type: None,
        width: None,
    }
}

/// What the [`RecordingSessions`] fake last observed.
#[derive(Default)]
struct SessionCalls {
    listed: Option<(Option<String>, Option<i32>)>,
    played_starts: usize,
    progress: usize,
    /// The `PlayMethod` each start and progress report reached the session
    /// manager with, after `ValidatePlayMethod`.
    reported_methods: Vec<PlayMethod>,
    stops: usize,
    general_command: Option<GeneralCommand>,
    play: Option<PlayRequest>,
    playstate: Option<PlaystateRequest>,
    message: Option<MessageCommand>,
    capabilities: Option<(String, ClientCapabilities)>,
    added_user: Option<(String, Uuid)>,
    removed_user: Option<(String, Uuid)>,
    now_viewing: Option<(String, String)>,
    logged_out: Option<String>,
    /// The user each `log_session_activity` call carried (`None` for none).
    logged_users: Vec<Option<String>>,
    /// How many users had been marked played or unplayed when each
    /// `log_session_activity` call came.
    marks_at_log: Vec<usize>,
    /// The item the listed session shows as playing.
    playing: Option<Uuid>,
    /// The library item the session plays (`FullNowPlayingItem`).
    library_item: Option<Uuid>,
}

/// A recording [`SessionManager`]: `log_session_activity` yields a fixed session
/// (carrying `guests` as its additional users, if any), every command records
/// its arguments. Unused methods panic.
struct RecordingSessions {
    calls: Arc<Mutex<SessionCalls>>,
    guests: Vec<Uuid>,
    /// The users [`RecordingUserData`] has marked, shared with it.
    marked: Arc<Mutex<Vec<Uuid>>>,
}

fn current_session_dto(guests: &[Uuid]) -> SessionInfoDto {
    SessionInfoDto {
        id: Some(SESSION_ID.to_owned()),
        user_id: USER_ID,
        additional_users: (!guests.is_empty()).then(|| {
            guests
                .iter()
                .map(|&user_id| SessionUserInfo {
                    user_id,
                    user_name: Some("guest".to_owned()),
                })
                .collect()
        }),
        ..SessionInfoDto::default()
    }
}

#[async_trait]
impl SessionManager for RecordingSessions {
    async fn assert_can_control(&self, controller: &str, target: &str) -> Result<(), ServiceError> {
        assert_eq!(controller, SESSION_ID);
        if target == "forbidden-session" {
            return Err(ServiceError::Forbidden("control denied".to_owned()));
        }
        Ok(())
    }

    async fn log_session_activity(
        &self,
        _app_name: &str,
        _app_version: &str,
        _device_id: &str,
        _device_name: &str,
        _remote_endpoint: &str,
        user: Option<&UserEntity>,
    ) -> Result<SessionInfoDto, ServiceError> {
        let marked = self.marked.lock().unwrap().len();
        let mut calls = self.calls.lock().unwrap();
        calls.logged_users.push(user.map(|user| user.id.clone()));
        calls.marks_at_log.push(marked);
        Ok(current_session_dto(&self.guests))
    }
    async fn on_playback_start(&self, i: &PlaybackStartInfo) -> Result<(), ServiceError> {
        let mut calls = self.calls.lock().unwrap();
        calls.played_starts += 1;
        calls.reported_methods.push(i.play_method);
        Ok(())
    }
    async fn on_playback_progress(
        &self,
        i: &PlaybackProgressInfo,
        _a: bool,
    ) -> Result<(), ServiceError> {
        let mut calls = self.calls.lock().unwrap();
        calls.progress += 1;
        calls.reported_methods.push(i.play_method);
        Ok(())
    }
    async fn on_playback_stopped(&self, _i: &PlaybackStopInfo) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().stops += 1;
        Ok(())
    }
    async fn send_general_command(
        &self,
        _c: &str,
        _s: &str,
        command: &GeneralCommand,
    ) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().general_command = Some(command.clone());
        Ok(())
    }
    async fn send_message_command(
        &self,
        _c: &str,
        _s: &str,
        command: &MessageCommand,
    ) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().message = Some(command.clone());
        Ok(())
    }
    async fn send_play_command(
        &self,
        _c: &str,
        _s: &str,
        command: &PlayRequest,
    ) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().play = Some(command.clone());
        Ok(())
    }
    async fn send_playstate_command(
        &self,
        _c: &str,
        _s: &str,
        command: &PlaystateRequest,
    ) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().playstate = Some(command.clone());
        Ok(())
    }
    async fn add_additional_user(&self, s: &str, u: Uuid) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().added_user = Some((s.to_owned(), u));
        Ok(())
    }
    async fn remove_additional_user(&self, s: &str, u: Uuid) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().removed_user = Some((s.to_owned(), u));
        Ok(())
    }
    async fn report_now_viewing_item(&self, s: &str, i: &str) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().now_viewing = Some((s.to_owned(), i.to_owned()));
        Ok(())
    }
    async fn report_capabilities(
        &self,
        session_id: &str,
        capabilities: &ClientCapabilities,
    ) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().capabilities =
            Some((session_id.to_owned(), capabilities.clone()));
        Ok(())
    }
    async fn get_sessions(
        &self,
        _user_id: Uuid,
        device_id: Option<&str>,
        active_within_seconds: Option<i32>,
        _controllable_user_to_check: Option<Uuid>,
        _is_api_key: bool,
    ) -> Result<Vec<SessionInfoDto>, ServiceError> {
        let mut calls = self.calls.lock().unwrap();
        calls.listed = Some((device_id.map(ToOwned::to_owned), active_within_seconds));
        Ok(vec![SessionInfoDto {
            now_playing_item: calls.playing.map(|id| BaseItemDto {
                id,
                ..BaseItemDto::default()
            }),
            ..current_session_dto(&[])
        }])
    }
    async fn now_playing_library_item_id(
        &self,
        session_id: &str,
    ) -> Result<Option<Uuid>, ServiceError> {
        assert_eq!(session_id, SESSION_ID);
        Ok(self.calls.lock().unwrap().library_item)
    }
    async fn logout(&self, access_token: &str) -> Result<(), ServiceError> {
        self.calls.lock().unwrap().logged_out = Some(access_token.to_owned());
        Ok(())
    }
    async fn report_session_ended(&self, _s: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_message_to_admin_sessions(
        &self,
        _m: SessionMessageType,
        _d: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn send_message_to_user_sessions(
        &self,
        _u: &[Uuid],
        _m: SessionMessageType,
        _d: &str,
    ) -> Result<(), ServiceError> {
        // The user-data manager's batched `UserDataChanged` goes out here;
        // delivery is covered by the ferrofin-core session-manager tests.
        Ok(())
    }
    async fn send_restart_required_notification(&self) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn authenticate_new_session(
        &self,
        _r: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        unimplemented!()
    }
    async fn authenticate_direct(
        &self,
        _r: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        unimplemented!()
    }
    async fn report_transcoding_info(
        &self,
        _d: &str,
        _i: &TranscodingInfo,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn clear_transcoding_info(&self, _d: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_session_by_authentication_token(
        &self,
        _t: &str,
        _d: &str,
        _r: &str,
    ) -> Result<SessionInfoDto, ServiceError> {
        unimplemented!()
    }
    async fn logout_device(&self, _d: &DeviceEntity) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn revoke_user_tokens(&self, _u: Uuid, _t: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn close_live_stream_if_needed(&self, _l: &str, _s: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// A recording [`UserDataManager`]: mark-played / mark-unplayed record the users
/// they were called for, each in its own list and both in `marked`.
#[derive(Default)]
struct RecordingUserData {
    played: Arc<Mutex<Vec<Uuid>>>,
    /// The `datePlayed` each `mark_played` call received.
    dates_played: Arc<Mutex<Vec<Option<chrono::DateTime<chrono::Utc>>>>>,
    unplayed: Arc<Mutex<Vec<Uuid>>>,
    /// Every marked user, played or unplayed, in call order.
    marked: Arc<Mutex<Vec<Uuid>>>,
}

#[async_trait]
impl UserDataManager for RecordingUserData {
    async fn mark_played(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        date_played: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<UserItemDataDto, ServiceError> {
        self.played.lock().unwrap().push(user_id);
        self.marked.lock().unwrap().push(user_id);
        self.dates_played.lock().unwrap().push(date_played);
        Ok(data_dto(item_id, true))
    }
    async fn mark_unplayed(
        &self,
        user_id: Uuid,
        item_id: Uuid,
    ) -> Result<UserItemDataDto, ServiceError> {
        self.unplayed.lock().unwrap().push(user_id);
        self.marked.lock().unwrap().push(user_id);
        Ok(data_dto(item_id, false))
    }
    async fn save_user_data(
        &self,
        _u: Uuid,
        _i: Uuid,
        _d: &UpdateUserItemDataDto,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_user_data_dto(
        &self,
        _i: Uuid,
        _u: Uuid,
    ) -> Result<Option<UserItemDataDto>, ServiceError> {
        unimplemented!()
    }
    async fn get_user_data_batch(
        &self,
        _i: &[Uuid],
        _u: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
        unimplemented!()
    }
    async fn update_play_state(
        &self,
        _u: Uuid,
        _i: Uuid,
        _p: Option<i64>,
    ) -> Result<bool, ServiceError> {
        unimplemented!()
    }
    async fn reset_playback_stream_selections(
        &self,
        _u: Uuid,
        _i: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// A recording [`HlsStreamManager`]: the keep-alive ping and the stop-encoding
/// kill record their arguments; methods the playstate handlers never touch
/// panic, catching a stray call.
#[derive(Default)]
struct RecordingHls {
    /// Every `ping_transcoding_job` call: `(play_session_id, is_user_paused)`.
    pings: Mutex<Vec<(String, Option<bool>)>>,
    /// Every `stop_encoding` call: `(device_id, play_session_id)`.
    stops: Mutex<Vec<(Option<String>, Option<String>)>>,
    /// The play sessions a transcoding job runs for.
    jobs: Mutex<Vec<String>>,
    /// Every `stop_encoding_awaiting_deletion` call, which then records in
    /// [`Self::stops`] too.
    awaited_stops: std::sync::atomic::AtomicUsize,
    /// When set, `stop_encoding` waits for [`Self::release`], as a kill still
    /// waiting out its partial-file deletion.
    hold: std::sync::atomic::AtomicBool,
    /// Signalled when a held `stop_encoding` starts waiting.
    reached: tokio::sync::Notify,
    /// Lets a held `stop_encoding` finish.
    release: tokio::sync::Notify,
}

#[async_trait]
impl HlsStreamManager for RecordingHls {
    async fn master_playlist(
        &self,
        _r: &HlsStreamRequest,
        _a: bool,
    ) -> Result<String, ServiceError> {
        unimplemented!()
    }
    async fn variant_playlist(
        &self,
        _r: &HlsStreamRequest,
        _a: bool,
    ) -> Result<String, ServiceError> {
        unimplemented!()
    }
    async fn live_playlist(&self, _r: &HlsStreamRequest) -> Result<String, ServiceError> {
        unimplemented!()
    }
    async fn dynamic_segment(
        &self,
        _r: &HlsStreamRequest,
        _s: i32,
        _a: bool,
    ) -> Result<ServedFile, ServiceError> {
        unimplemented!()
    }
    async fn resolve_transcode_file(
        &self,
        _f: &str,
        _m: bool,
        _p: Option<&str>,
    ) -> Result<ServedFile, ServiceError> {
        unimplemented!()
    }
    async fn transcode_stream(
        &self,
        _r: &HlsStreamRequest,
        _a: bool,
    ) -> Result<ServedFile, ServiceError> {
        unimplemented!()
    }
    async fn stop_encoding(&self, request: &HlsStreamRequest) -> Result<(), ServiceError> {
        if self.hold.load(std::sync::atomic::Ordering::SeqCst) {
            self.reached.notify_one();
            self.release.notified().await;
        }
        self.stops
            .lock()
            .unwrap()
            .push((request.device_id.clone(), request.play_session_id.clone()));
        Ok(())
    }
    async fn stop_encoding_awaiting_deletion(
        &self,
        request: &HlsStreamRequest,
    ) -> Result<(), ServiceError> {
        self.awaited_stops
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.stop_encoding(request).await
    }
    async fn ping_transcoding_job(
        &self,
        play_session_id: &str,
        is_user_paused: Option<bool>,
    ) -> Result<(), ServiceError> {
        self.pings
            .lock()
            .unwrap()
            .push((play_session_id.to_owned(), is_user_paused));
        Ok(())
    }
    async fn get_transcoding_job(
        &self,
        play_session_id: &str,
    ) -> Result<Option<TranscodingJobHandle>, ServiceError> {
        Ok(self
            .jobs
            .lock()
            .unwrap()
            .iter()
            .any(|job| job == play_session_id)
            .then(|| TranscodingJobHandle {
                play_session_id: Some(play_session_id.to_owned()),
                path: "/cache/job.m3u8".to_owned(),
                job_type: TranscodingJobType::Hls,
                device_id: None,
                live_stream_id: None,
                media_source: None,
                user_id: None,
            }))
    }
}

/// Builds an [`AppState`] with the recording session + user-data fakes.
fn state(sessions: Arc<RecordingSessions>, user_data: Arc<RecordingUserData>) -> AppState {
    state_as(sessions, user_data, false)
}

/// `state` for a caller satisfying `RequiresElevation` — `GET /Auth/Providers`
/// and `GET /Auth/PasswordResetProviders` are admin-only upstream.
fn elevated_state(sessions: Arc<RecordingSessions>, user_data: Arc<RecordingUserData>) -> AppState {
    state_as(sessions, user_data, true)
}

fn state_as(
    sessions: Arc<RecordingSessions>,
    user_data: Arc<RecordingUserData>,
    elevated: bool,
) -> AppState {
    state_with_users(sessions, user_data, elevated, Arc::new(OkUsers))
}

/// [`state_as`], with the caller's role coming from `users`: [`OkUsers`] reports
/// an ordinary account, `FakeAdminUsers` an administrator. The cross-user gate
/// on `controllableByUserId` needs both sides.
fn state_with_users(
    sessions: Arc<RecordingSessions>,
    user_data: Arc<RecordingUserData>,
    elevated: bool,
    users: Arc<dyn UserManager>,
) -> AppState {
    state_with_auth(
        sessions,
        user_data,
        users,
        &OkAuth {
            elevated,
            api_key: false,
        },
    )
}

/// [`state_with_users`] with the caller `auth` authenticates.
fn state_with_auth(
    sessions: Arc<RecordingSessions>,
    user_data: Arc<RecordingUserData>,
    users: Arc<dyn UserManager>,
    auth: &OkAuth,
) -> AppState {
    AppState::new(
        Arc::new(OkLibrary),
        users,
        Arc::new(FakeUserViews),
        user_data,
        Arc::new(FakeMediaSources),
        sessions,
        Arc::new(FakeSystem),
        Arc::new(FakeAppHost),
        Arc::new(FakeConfig),
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(FakeDto),
        Arc::new(OkAuth { ..*auth }),
        Arc::new(OkAuth { ..*auth }),
        Arc::new(ferrofin_api::test_support::FakeQuickConnect),
        Arc::new(ferrofin_api::test_support::FakePlaylists),
        Arc::new(ferrofin_api::test_support::FakeCollections),
        Arc::new(ferrofin_api::test_support::FakeTvSeries),
        Arc::new(ferrofin_api::test_support::FakeSubtitles),
        Arc::new(ferrofin_api::test_support::FakeLyrics),
        Arc::new(ferrofin_api::test_support::FakeMediaSegments),
        Arc::new(ferrofin_api::test_support::FakeTrickplay),
        Arc::new(ferrofin_api::test_support::FakeDevices),
        Arc::new(ferrofin_api::test_support::FakeClientEventLogger),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(ferrofin_api::test_support::FakeLocalization),
        Arc::new(ferrofin_api::test_support::FakeDisplayPreferences),
        Arc::new(ferrofin_api::test_support::FakeActivity),
        Arc::new(ferrofin_api::test_support::FakeFileSystem),
        Arc::new(ferrofin_api::test_support::FakeTasks),
    )
}

/// Drives one authenticated request through the router, returning (status, body).
async fn send(app: AppState, method: &str, uri: &str, body: Body) -> (StatusCode, Vec<u8>) {
    let response = create_router(app)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("Authorization", "Token token-abc")
                .header("Content-Type", "application/json")
                .body(body)
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    (status, bytes)
}

/// Like [`state`], but with the recording HLS fake wired in place of the
/// disabled transcode runtime (the attachment seam stays disabled).
fn state_with_hls(
    sessions: Arc<RecordingSessions>,
    user_data: Arc<RecordingUserData>,
    hls: Arc<RecordingHls>,
) -> AppState {
    state(sessions, user_data).with_media_encoding(hls, Arc::new(DisabledAttachmentExtractor))
}

fn recording() -> (Arc<RecordingSessions>, Arc<RecordingUserData>) {
    recording_with_guests(&[])
}

/// [`recording`] whose session carries `guests` as its additional users.
fn recording_with_guests(guests: &[Uuid]) -> (Arc<RecordingSessions>, Arc<RecordingUserData>) {
    let user_data = Arc::new(RecordingUserData::default());
    let sessions = Arc::new(RecordingSessions {
        calls: Arc::new(Mutex::new(SessionCalls::default())),
        guests: guests.to_vec(),
        marked: Arc::clone(&user_data.marked),
    });
    (sessions, user_data)
}

/// A canned [`SyncPlayManager`]: group ops return a fixed group, playback
/// requests succeed. Enough to drive the `/SyncPlay/*` handler wiring.
const GROUP_ID: Uuid = Uuid::from_u128(0xABCD);
/// A group [`FakeSyncPlay`] does not have, or the caller may not see.
const MISSING_GROUP_ID: Uuid = Uuid::from_u128(0xDEAD);

#[derive(Default)]
struct FakeSyncPlay {
    /// The item each new group was seeded with.
    seeds: Mutex<Vec<Option<Uuid>>>,
}

#[async_trait]
impl SyncPlayManager for FakeSyncPlay {
    async fn new_group(
        &self,
        session: &SyncPlaySession,
        group_name: &str,
        now_playing: Option<&SyncPlayNowPlaying>,
    ) -> Result<GroupInfoDto, ServiceError> {
        self.seeds
            .lock()
            .unwrap()
            .push(now_playing.map(|playing| playing.item_id));
        Ok(GroupInfoDto {
            group_id: GROUP_ID,
            group_name: group_name.to_owned(),
            participants: vec![session.user_name.clone()],
            ..Default::default()
        })
    }
    async fn join_group(&self, _s: &SyncPlaySession, _g: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn leave_group(&self, _s: &SyncPlaySession) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn list_groups(&self, _s: &SyncPlaySession) -> Result<Vec<GroupInfoDto>, ServiceError> {
        Ok(vec![GroupInfoDto {
            group_id: GROUP_ID,
            group_name: "g".to_owned(),
            ..Default::default()
        }])
    }
    async fn get_group(
        &self,
        _s: &SyncPlaySession,
        group_id: Uuid,
    ) -> Result<GroupInfoDto, ServiceError> {
        if group_id == MISSING_GROUP_ID {
            return Err(ServiceError::not_found("sync-play group"));
        }
        Ok(GroupInfoDto {
            group_id,
            ..Default::default()
        })
    }
    async fn handle_request(
        &self,
        _s: &SyncPlaySession,
        _r: PlaybackRequest,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn is_user_active(&self, _u: Uuid) -> Result<bool, ServiceError> {
        Ok(true)
    }
}

/// An authenticated state with the fake SyncPlay manager wired in.
fn sync_state() -> AppState {
    let (sessions, user_data) = recording();
    state(sessions, user_data).with_sync_play(Arc::new(FakeSyncPlay::default()))
}

/// C# `Group.CreateGroup` seeds a new group from the session's
/// `FullNowPlayingItem`, the library item, not the item it shows, which may
/// be a client's own `Item`; with no library item it seeds nothing (gl-1062).
#[tokio::test]
async fn sync_play_new_seeds_from_the_library_item() {
    let (sessions, user_data) = recording();
    let sync_play = Arc::new(FakeSyncPlay::default());
    let app = state(sessions.clone(), user_data).with_sync_play(sync_play.clone());
    sessions.calls.lock().unwrap().playing = Some(Uuid::from_u128(0x0062_0001));
    for library_item in [Some(ITEM_ID), None] {
        sessions.calls.lock().unwrap().library_item = library_item;
        let (status, _) = send(
            app.clone(),
            "POST",
            "/SyncPlay/New",
            Body::from(r#"{"GroupName":"g"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(*sync_play.seeds.lock().unwrap(), [Some(ITEM_ID), None]);
}

#[tokio::test]
async fn sync_play_new_returns_group_with_participant() {
    let (status, body) = send(
        sync_state(),
        "POST",
        "/SyncPlay/New",
        Body::from(r#"{"GroupName":"movie night"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["GroupName"], "movie night");
    // One participant — the handler resolved the caller's session and passed it
    // through to the manager (the fake session's user name is empty).
    assert_eq!(v["Participants"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn sync_play_list_get_and_playback_ops() {
    let (status, body) = send(sync_state(), "GET", "/SyncPlay/List", Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);

    let (status, _) = send(
        sync_state(),
        "GET",
        &format!("/SyncPlay/{GROUP_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The body-carrying and bodyless playback ops all resolve to 204.
    let cases: &[(&str, &str)] = &[
        (
            "/SyncPlay/SetNewQueue",
            r#"{"PlayingQueue":[],"PlayingItemPosition":0,"StartPositionTicks":0}"#,
        ),
        ("/SyncPlay/Seek", r#"{"PositionTicks":100}"#),
        ("/SyncPlay/Queue", r#"{"ItemIds":[],"Mode":"Queue"}"#),
        ("/SyncPlay/Pause", "{}"),
        ("/SyncPlay/Unpause", "{}"),
        ("/SyncPlay/Ping", r#"{"Ping":5}"#),
        ("/SyncPlay/SetRepeatMode", r#"{"Mode":"RepeatAll"}"#),
    ];
    for (uri, body) in cases {
        let (status, _) = send(sync_state(), "POST", uri, Body::from(*body)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
    }

    let (status, _) = send(sync_state(), "POST", "/SyncPlay/Leave", Body::empty()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// `SyncPlayGetGroup` answers a group that does not exist, or one the caller
/// may not see, with a parameterless `NotFound()`: ASP.NET's `ProblemDetails`.
#[tokio::test]
async fn sync_play_get_group_answers_a_missing_group_with_problem_details() {
    let (status, body) = send(
        sync_state(),
        "GET",
        &format!("/SyncPlay/{MISSING_GROUP_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        ferrofin_api::test_support::without_trace_id(serde_json::from_slice(&body).unwrap()),
        serde_json::json!({
            "type": "https://tools.ietf.org/html/rfc9110#section-15.5.5",
            "title": "Not Found",
            "status": 404
        })
    );
}

#[tokio::test]
async fn sync_play_returns_501_when_manager_unwired() {
    // The route is registered, but with no SyncPlay manager composed in the
    // handler yields `501` rather than `404`.
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions, user_data),
        "GET",
        "/SyncPlay/List",
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
}

// ── SyncPlay access policy (C# `SyncPlayAccessHandler`) ────────────────────

/// Authenticates as [`USER_ID`] with a chosen stored `SyncPlayAccess` value, so
/// the policy table can be driven from a test, or, for [`ANONYMOUS`],
/// authenticates no one.
struct PolicyAuth {
    access: i32,
    admin: bool,
    api_key: bool,
}

impl PolicyAuth {
    fn info(&self) -> AuthorizationInfo {
        if self.access == ANONYMOUS {
            return AuthorizationInfo::default();
        }
        let mut user = user_entity(USER_ID, "alice");
        user.sync_play_access = self.access;
        AuthorizationInfo {
            user: (!self.api_key).then_some(Arc::new(user)),
            is_api_key: self.api_key,
            user_policy: Some(Arc::new(ferrofin_model::users::UserPolicy {
                is_administrator: self.admin,
                enable_remote_access: true,
                ..Default::default()
            })),
            ..authed_info()
        }
    }
}

#[async_trait]
impl AuthService for PolicyAuth {
    async fn authenticate(&self, _r: &RequestContext) -> Result<AuthorizationInfo, ServiceError> {
        Ok(self.info())
    }
}

#[async_trait]
impl AuthorizationContext for PolicyAuth {
    async fn get_authorization_info(
        &self,
        _r: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        Ok(self.info())
    }
}

/// A SyncPlay manager with a fixed `is_user_active`, recording whether any group
/// operation was reached — so a test can prove a denial short-circuits.
struct GatedSyncPlay {
    active: bool,
    reached: Arc<std::sync::atomic::AtomicBool>,
}

impl GatedSyncPlay {
    fn touch(&self) {
        self.reached
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl SyncPlayManager for GatedSyncPlay {
    async fn new_group(
        &self,
        _s: &SyncPlaySession,
        _n: &str,
        _p: Option<&SyncPlayNowPlaying>,
    ) -> Result<GroupInfoDto, ServiceError> {
        self.touch();
        Ok(GroupInfoDto::default())
    }
    async fn join_group(&self, _s: &SyncPlaySession, _g: Uuid) -> Result<(), ServiceError> {
        self.touch();
        Ok(())
    }
    async fn leave_group(&self, _s: &SyncPlaySession) -> Result<(), ServiceError> {
        self.touch();
        Ok(())
    }
    async fn list_groups(&self, _s: &SyncPlaySession) -> Result<Vec<GroupInfoDto>, ServiceError> {
        self.touch();
        Ok(Vec::new())
    }
    async fn get_group(&self, _s: &SyncPlaySession, g: Uuid) -> Result<GroupInfoDto, ServiceError> {
        self.touch();
        Ok(GroupInfoDto {
            group_id: g,
            ..Default::default()
        })
    }
    async fn handle_request(
        &self,
        _s: &SyncPlaySession,
        _r: PlaybackRequest,
    ) -> Result<(), ServiceError> {
        self.touch();
        Ok(())
    }
    async fn is_user_active(&self, _u: Uuid) -> Result<bool, ServiceError> {
        Ok(self.active)
    }
}

/// A state whose caller has `access` and whose SyncPlay membership is `active`,
/// plus the "the manager was reached" flag.
fn policy_state(access: i32, active: bool) -> (AppState, Arc<std::sync::atomic::AtomicBool>) {
    policy_state_as(access, active, false, false)
}

fn policy_state_as(
    access: i32,
    active: bool,
    admin: bool,
    api_key: bool,
) -> (AppState, Arc<std::sync::atomic::AtomicBool>) {
    let (sessions, user_data) = recording();
    let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let auth = Arc::new(PolicyAuth {
        access,
        admin,
        api_key,
    });
    let state = AppState::new(
        Arc::new(OkLibrary),
        Arc::new(OkUsers),
        Arc::new(FakeUserViews),
        user_data,
        Arc::new(FakeMediaSources),
        sessions,
        Arc::new(FakeSystem),
        Arc::new(FakeAppHost),
        Arc::new(FakeConfig),
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(FakeDto),
        Arc::clone(&auth) as Arc<dyn AuthorizationContext>,
        auth,
        Arc::new(ferrofin_api::test_support::FakeQuickConnect),
        Arc::new(ferrofin_api::test_support::FakePlaylists),
        Arc::new(ferrofin_api::test_support::FakeCollections),
        Arc::new(ferrofin_api::test_support::FakeTvSeries),
        Arc::new(ferrofin_api::test_support::FakeSubtitles),
        Arc::new(ferrofin_api::test_support::FakeLyrics),
        Arc::new(ferrofin_api::test_support::FakeMediaSegments),
        Arc::new(ferrofin_api::test_support::FakeTrickplay),
        Arc::new(ferrofin_api::test_support::FakeDevices),
        Arc::new(ferrofin_api::test_support::FakeClientEventLogger),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(ferrofin_api::test_support::FakeLocalization),
        Arc::new(ferrofin_api::test_support::FakeDisplayPreferences),
        Arc::new(ferrofin_api::test_support::FakeActivity),
        Arc::new(ferrofin_api::test_support::FakeFileSystem),
        Arc::new(ferrofin_api::test_support::FakeTasks),
    )
    .with_sync_play(Arc::new(GatedSyncPlay {
        active,
        reached: Arc::clone(&reached),
    }));
    (state, reached)
}

/// Stored `SyncPlayAccess` discriminants (`Users.SyncPlayAccess`).
const CREATE_AND_JOIN: i32 = 0;
const JOIN_ONLY: i32 = 1;
const NO_SYNC_PLAY: i32 = 2;
/// Not a stored value: [`PolicyAuth`] then authenticates no one.
const ANONYMOUS: i32 = -1;

#[tokio::test]
async fn sync_play_new_requires_create_access() {
    for (access, expected) in [
        (CREATE_AND_JOIN, StatusCode::OK),
        (JOIN_ONLY, StatusCode::FORBIDDEN),
        (NO_SYNC_PLAY, StatusCode::FORBIDDEN),
    ] {
        let (state, reached) = policy_state(access, false);
        let (status, _) = send(
            state,
            "POST",
            "/SyncPlay/New",
            Body::from(r#"{"GroupName":"g"}"#),
        )
        .await;
        assert_eq!(status, expected, "access {access}");
        assert_eq!(
            reached.load(std::sync::atomic::Ordering::SeqCst),
            expected == StatusCode::OK,
            "a denied create must not reach the manager (access {access})"
        );
    }
}

/// `NewGroupRequestDto.GroupName` carries `[StringLength(200)]`
/// (GHSA-v2jv-54xj-h76w): ASP.NET counts UTF-16 code units and validates the
/// name as sent, before the controller trims it, and answers a longer one with
/// a 400 `ValidationProblemDetails` keyed by the member, never reaching
/// `SyncPlayManager.NewGroup`.
#[tokio::test]
async fn sync_play_new_caps_the_group_name_at_200_utf16_units() {
    let non_bmp = "\u{1F3AC}"; // two UTF-16 units
    for (name, allowed) in [
        ("a".repeat(200), true),
        ("a".repeat(201), false),
        (format!("{}{non_bmp}", "a".repeat(198)), true),
        (format!("{}{non_bmp}", "a".repeat(199)), false),
        // Validated before the trim: trailing blanks still count.
        (format!("{}  ", "a".repeat(199)), false),
    ] {
        let (state, reached) = policy_state(CREATE_AND_JOIN, false);
        let body = serde_json::json!({ "GroupName": name }).to_string();
        let (status, bytes) = send(state, "POST", "/SyncPlay/New", Body::from(body)).await;
        let units = name.encode_utf16().count();
        assert_eq!(reached.load(std::sync::atomic::Ordering::SeqCst), allowed);
        if allowed {
            assert_eq!(status, StatusCode::OK, "{units} units");
            continue;
        }
        assert_eq!(status, StatusCode::BAD_REQUEST, "{units} units");
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            ferrofin_api::test_support::without_trace_id(v),
            serde_json::json!({
                "type": "https://tools.ietf.org/html/rfc9110#section-15.5.1",
                "title": "One or more validation errors occurred.",
                "status": 400,
                "errors": { "GroupName": ["Group name must not exceed 200 characters."] },
            }),
            "{units} units"
        );
    }

    // The policy gate is an authorization filter, which runs before model
    // validation: a caller who may not create groups is 403 whatever the name.
    let (state, reached) = policy_state(JOIN_ONLY, false);
    let body = serde_json::json!({ "GroupName": "a".repeat(201) }).to_string();
    let (status, _) = send(state, "POST", "/SyncPlay/New", Body::from(body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!reached.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn sync_play_join_and_list_require_join_access() {
    for (method, uri, body) in [
        (
            "POST",
            "/SyncPlay/Join",
            r#"{"GroupId":"00000000-0000-0000-0000-000000000001"}"#,
        ),
        ("GET", "/SyncPlay/List", ""),
        ("GET", "/SyncPlay/00000000-0000-0000-0000-000000000001", ""),
    ] {
        for (access, permitted) in [
            (CREATE_AND_JOIN, true),
            (JOIN_ONLY, true),
            (NO_SYNC_PLAY, false),
        ] {
            let (state, reached) = policy_state(access, false);
            let (status, _) = send(state, method, uri, Body::from(body)).await;
            if permitted {
                assert_ne!(status, StatusCode::FORBIDDEN, "{uri} access {access}");
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN, "{uri} access {access}");
            }
            assert_eq!(
                reached.load(std::sync::atomic::Ordering::SeqCst),
                permitted,
                "{uri} access {access}"
            );
        }
    }
}

/// `[HttpGet("{id:guid}")]` is a route constraint: an id that is not a GUID
/// matches no route, so it is a 404 with no body before authentication or any
/// policy runs, for a caller the SyncPlay policy refuses and for no caller at
/// all. Every `Guid.TryParse` spelling matches (`parse_dotnet_guid`'s tests);
/// the B format, percent-encoded, stands for them here.
#[tokio::test]
async fn sync_play_get_group_with_an_id_that_is_not_a_guid_matches_no_route() {
    for access in [NO_SYNC_PLAY, ANONYMOUS] {
        let (state, _) = policy_state(access, false);
        let (status, body) = send(state, "GET", "/SyncPlay/not-a-guid", Body::empty()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "access {access}");
        assert!(body.is_empty(), "{}", String::from_utf8_lossy(&body));
    }

    let (state, _) = policy_state(ANONYMOUS, false);
    let (status, _) = send(
        state,
        "GET",
        &format!("/SyncPlay/{GROUP_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a GUID matches, then authenticates"
    );

    let (state, _) = policy_state(NO_SYNC_PLAY, false);
    let (status, _) = send(
        state,
        "GET",
        "/SyncPlay/%7B00000000-0000-0000-0000-000000000001%7D",
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a B-format GUID matches");
}

#[tokio::test]
async fn sync_play_playback_verbs_require_group_membership() {
    // `IsInGroup` is membership alone — a full-access user who is not in a group
    // is refused, and a user whose policy is `None` but who *is* in a group is
    // allowed (they were downgraded mid-session; C# lets them keep playing).
    for (access, active, expected) in [
        (CREATE_AND_JOIN, true, StatusCode::NO_CONTENT),
        (CREATE_AND_JOIN, false, StatusCode::FORBIDDEN),
        (NO_SYNC_PLAY, true, StatusCode::NO_CONTENT),
        (NO_SYNC_PLAY, false, StatusCode::FORBIDDEN),
    ] {
        let (state, reached) = policy_state(access, active);
        let (status, _) = send(state, "POST", "/SyncPlay/Pause", Body::from("{}")).await;
        assert_eq!(status, expected, "access {access} active {active}");
        assert_eq!(
            reached.load(std::sync::atomic::Ordering::SeqCst),
            active,
            "a non-member's playback verb must not reach the manager"
        );
    }
}

/// `POST /SyncPlay/Ping` is the ONE playback verb upstream leaves off
/// `Policies.SyncPlayIsInGroup` (`SyncPlayController.SyncPlayPing` carries no
/// `[Authorize]` of its own), so the class-level `SyncPlayHasAccess` decides:
/// the policy allows joining groups, OR the user is already in one.
#[tokio::test]
async fn sync_play_ping_needs_only_has_access() {
    for (access, active, expected) in [
        // Not in any group, but the policy allows joining — upstream answers
        // 204 and pushes `NotInGroup`; Ferrofin used to answer 403.
        (CREATE_AND_JOIN, false, StatusCode::NO_CONTENT),
        (JOIN_ONLY, false, StatusCode::NO_CONTENT),
        // No policy and no membership: refused.
        (NO_SYNC_PLAY, false, StatusCode::FORBIDDEN),
        // No policy, but in a group already (downgraded mid-session).
        (NO_SYNC_PLAY, true, StatusCode::NO_CONTENT),
    ] {
        let (state, reached) = policy_state(access, active);
        let (status, _) = send(state, "POST", "/SyncPlay/Ping", Body::from(r#"{"Ping":5}"#)).await;
        assert_eq!(status, expected, "access {access} active {active}");
        assert_eq!(
            reached.load(std::sync::atomic::Ordering::SeqCst),
            expected == StatusCode::NO_CONTENT,
            "access {access} active {active}"
        );
    }

    // ...and the gate is still real for the verbs that DO carry `IsInGroup`.
    let (state, _) = policy_state(CREATE_AND_JOIN, false);
    let (status, _) = send(state, "POST", "/SyncPlay/Pause", Body::from("{}")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn sync_play_leave_requires_group_membership() {
    let (state, reached) = policy_state(CREATE_AND_JOIN, false);
    let (status, _) = send(state, "POST", "/SyncPlay/Leave", Body::empty()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!reached.load(std::sync::atomic::Ordering::SeqCst));

    let (state, reached) = policy_state(CREATE_AND_JOIN, true);
    let (status, _) = send(state, "POST", "/SyncPlay/Leave", Body::empty()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
}

/// Upstream's `UseAuthorization` middleware runs before MVC binds the
/// `[FromBody, Required]` request DTO, so a caller the route's SyncPlay policy
/// refuses is `403` whatever the body: missing, malformed, or sent with a
/// content type the JSON binder cannot read. A caller the policy admits gets
/// the binder's `415` or `400` (gl-696).
#[tokio::test]
async fn sync_play_policy_is_checked_before_the_body_is_bound() {
    // Every SyncPlay route with a body, and whether a user who may only join
    // groups (and is in none) passes its policy.
    let routes = [
        ("/SyncPlay/New", false),
        ("/SyncPlay/Join", true),
        ("/SyncPlay/SetNewQueue", false),
        ("/SyncPlay/SetPlaylistItem", false),
        ("/SyncPlay/RemoveFromPlaylist", false),
        ("/SyncPlay/MovePlaylistItem", false),
        ("/SyncPlay/Queue", false),
        ("/SyncPlay/Seek", false),
        ("/SyncPlay/Buffering", false),
        ("/SyncPlay/Ready", false),
        ("/SyncPlay/SetIgnoreWait", false),
        ("/SyncPlay/NextItem", false),
        ("/SyncPlay/PreviousItem", false),
        ("/SyncPlay/SetRepeatMode", false),
        ("/SyncPlay/SetShuffleMode", false),
        ("/SyncPlay/Ping", true),
    ];
    let bodies = [
        (None, "", StatusCode::UNSUPPORTED_MEDIA_TYPE),
        (Some("text/plain"), "{}", StatusCode::UNSUPPORTED_MEDIA_TYPE),
        (Some("application/json"), "", StatusCode::BAD_REQUEST),
        (Some("application/json"), "{", StatusCode::BAD_REQUEST),
        (Some("application/json"), "[]", StatusCode::BAD_REQUEST),
    ];
    for (uri, joiner_passes) in routes {
        for (access, admin, api_key, passes) in [
            (NO_SYNC_PLAY, false, false, false),
            (JOIN_ONLY, false, false, joiner_passes),
            // The default handler admits these whatever the SyncPlay policy.
            (NO_SYNC_PLAY, true, false, true),
            (NO_SYNC_PLAY, false, true, true),
        ] {
            for (content_type, body, binder_status) in bodies {
                let (state, reached) = policy_state_as(access, false, admin, api_key);
                let mut request = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("Authorization", "Token token-abc");
                if let Some(content_type) = content_type {
                    request = request.header("Content-Type", content_type);
                }
                let response = create_router(state)
                    .oneshot(request.body(Body::from(body)).expect("request"))
                    .await
                    .expect("response");
                let want = if passes {
                    binder_status
                } else {
                    StatusCode::FORBIDDEN
                };
                assert_eq!(
                    response.status(),
                    want,
                    "{uri} access {access} admin {admin} api key {api_key}, \
                     {content_type:?} {body:?}"
                );
                assert!(!reached.load(std::sync::atomic::Ordering::SeqCst));
            }
        }
    }
}

#[tokio::test]
async fn mark_played_returns_dto_and_hits_user_data() {
    let (sessions, user_data) = recording();
    let (status, body) = send(
        state(sessions, user_data.clone()),
        "POST",
        &format!("/UserPlayedItems/{ITEM_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "body: {}",
        String::from_utf8_lossy(&body)
    );
    let dto: UserItemDataDto = serde_json::from_slice(&body).expect("dto");
    assert!(dto.played);
    assert_eq!(user_data.played.lock().unwrap().as_slice(), &[USER_ID]);
}

/// `datePlayed` binds through `LegacyDateTimeModelBinder`: the compact
/// `yyyyMMddHHmmss` form as UTC, else ASP.NET's default `DateTime` binder,
/// where EF's `ToUniversalTime` reads an offset-less value as server time.
#[tokio::test]
async fn mark_played_binds_legacy_and_offsetless_dates_played() {
    if ferrofin_api::test_support::rerun_in_time_zone(
        "mark_played_binds_legacy_and_offsetless_dates_played",
    ) {
        return;
    }
    let played = |query: &'static str| async move {
        let (sessions, user_data) = recording();
        let (status, body) = send(
            state(sessions, user_data.clone()),
            "POST",
            &format!("/UserPlayedItems/{ITEM_ID}?{query}"),
            Body::empty(),
        )
        .await;
        let dates = user_data.dates_played.lock().unwrap().clone();
        (status, body, dates)
    };
    // The offset-less forms are Asia/Kolkata (+05:30) wall time.
    for (query, expected) in [
        ("datePlayed=20261028123456", "2026-10-28T12:34:56Z"),
        ("datePlayed=2026-10-28T12:34:56Z", "2026-10-28T12:34:56Z"),
        ("datePlayed=2026-10-28T12:34:56", "2026-10-28T07:04:56Z"),
        ("datePlayed=2026-10-28", "2026-10-27T18:30:00Z"),
    ] {
        let (status, body, dates) = played(query).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{query}: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            dates,
            vec![Some(expected.parse().expect("date"))],
            "{query}"
        );
    }
    // The compact form is exact: no fourteenth digit, no leap second, no
    // padding (the default binder then cannot read the digits either).
    for query in [
        "datePlayed=2026102812345",
        "datePlayed=20261028123460",
        "datePlayed=%2020261028123456",
    ] {
        let (status, _, dates) = played(query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert!(dates.is_empty(), "{query}");
    }
}

#[tokio::test]
async fn mark_played_applies_to_additional_users() {
    let (sessions, user_data) = recording_with_guests(&[GUEST_ID]);
    let (status, _) = send(
        state(sessions, user_data.clone()),
        "POST",
        &format!("/UserPlayedItems/{ITEM_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The caller and the guest both get marked.
    assert_eq!(
        user_data.played.lock().unwrap().as_slice(),
        &[USER_ID, GUEST_ID]
    );
}

/// [`state`] for an API key, which may act for any user.
fn api_key_state(sessions: Arc<RecordingSessions>, user_data: Arc<RecordingUserData>) -> AppState {
    state_with_auth(
        sessions,
        user_data,
        Arc::new(OkUsers),
        &OkAuth {
            elevated: false,
            api_key: true,
        },
    )
}

/// `RequestHelpers.GetSession(…, userId)` runs with the user the request
/// names, before any mark (v12.4 `PlaystateController.cs:94`, `:160`): a
/// caller acting for another user logs that user's session on its own device
/// (measured on 12.4: `GET /Sessions` lists it, with its "is online" activity
/// entry), and only that session's guests are marked with it.
#[tokio::test]
async fn the_played_routes_log_the_named_users_session_before_marking() {
    for method in ["POST", "DELETE"] {
        for uri in [
            format!("/UserPlayedItems/{ITEM_ID}?userId={GUEST_ID}"),
            format!("/Users/{GUEST_ID}/PlayedItems/{ITEM_ID}"),
        ] {
            let (sessions, user_data) = recording();
            let (status, body) = send(
                api_key_state(sessions.clone(), user_data.clone()),
                method,
                &uri,
                Body::empty(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{method} {uri}: {}",
                String::from_utf8_lossy(&body)
            );
            let calls = sessions.calls.lock().unwrap();
            assert_eq!(
                calls.logged_users,
                vec![Some(GUEST_ID.to_string())],
                "{method} {uri}"
            );
            assert_eq!(calls.marks_at_log, vec![0], "{method} {uri}");
            assert_eq!(
                user_data.marked.lock().unwrap().as_slice(),
                &[GUEST_ID],
                "{method} {uri}"
            );
        }
    }
}

/// The session's additional users are marked one at a time, and the first
/// that no longer exists ends the request with a `404`, the ones before it
/// staying marked (v12.4 `PlaystateController.cs:97-106`, `:163-172`).
#[tokio::test]
async fn the_played_routes_mark_guests_in_turn_up_to_a_missing_one() {
    let missing = Uuid::from_u128(0xDEAD);
    for method in ["POST", "DELETE"] {
        for uri in [
            format!("/UserPlayedItems/{ITEM_ID}"),
            format!("/Users/{USER_ID}/PlayedItems/{ITEM_ID}"),
        ] {
            let (sessions, user_data) = recording_with_guests(&[GUEST_ID, missing, USER_ID]);
            let (status, _) = send(
                state(sessions, user_data.clone()),
                method,
                &uri,
                Body::empty(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
            assert_eq!(
                user_data.marked.lock().unwrap().as_slice(),
                &[USER_ID, GUEST_ID],
                "{method} {uri}"
            );
        }
    }
}

/// `LegacyDateTimeModelBinder` binds `datePlayed` only when the key has
/// exactly one value (`Values.Count == 1`): given twice, in any case and even
/// with a value that does not convert, it stays null and the play is dated
/// the time of the request (measured on 12.4).
#[tokio::test]
async fn a_repeated_date_played_binds_null() {
    for path in [
        format!("/UserPlayedItems/{ITEM_ID}"),
        format!("/Users/{USER_ID}/PlayedItems/{ITEM_ID}"),
    ] {
        for query in [
            "datePlayed=20240101000000&datePlayed=20240102000000",
            "datePlayed=20240101000000&DATEPLAYED=20240101000000",
            "datePlayed=not-a-date&datePlayed=20240101000000",
            "datePlayed=&datePlayed=20240101000000",
        ] {
            let (sessions, user_data) = recording();
            let uri = format!("{path}?{query}");
            let (status, body) = send(
                state(sessions, user_data.clone()),
                "POST",
                &uri,
                Body::empty(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{uri}: {}",
                String::from_utf8_lossy(&body)
            );
            assert_eq!(
                user_data.dates_played.lock().unwrap().as_slice(),
                &[None],
                "{uri}"
            );
        }
    }
}

#[tokio::test]
async fn mark_unplayed_returns_dto() {
    let (sessions, user_data) = recording();
    let (status, body) = send(
        state(sessions, user_data.clone()),
        "DELETE",
        &format!("/UserPlayedItems/{ITEM_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let dto: UserItemDataDto = serde_json::from_slice(&body).expect("dto");
    assert!(!dto.played);
    assert_eq!(user_data.unplayed.lock().unwrap().as_slice(), &[USER_ID]);
}

/// The played routes answer a missing item with a `404` and the nil id with a
/// `400`, the contract form and the legacy one, marking nothing: `GetItemById(Guid.Empty)` throws
/// `ArgumentException` ("Guid can't be empty"), which `ExceptionMiddleware`
/// answers 400 (v12.4 `LibraryManager.cs:1691-1694`).
#[rstest::rstest]
#[case::missing(Uuid::from_u128(0xDEAD), StatusCode::NOT_FOUND)]
#[case::nil(Uuid::nil(), StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn mark_played_unresolved_item(#[case] item_id: Uuid, #[case] expected: StatusCode) {
    for method in ["POST", "DELETE"] {
        for uri in [
            format!("/UserPlayedItems/{item_id}"),
            format!("/Users/{USER_ID}/PlayedItems/{item_id}"),
        ] {
            let (sessions, user_data) = recording();
            let (status, _) = send(
                state(sessions, user_data.clone()),
                method,
                &uri,
                Body::empty(),
            )
            .await;
            assert_eq!(status, expected, "{method} {uri}");
            assert!(
                user_data.played.lock().unwrap().is_empty(),
                "{method} {uri}"
            );
            assert!(
                user_data.unplayed.lock().unwrap().is_empty(),
                "{method} {uri}"
            );
        }
    }
}

#[tokio::test]
async fn report_playback_start_is_204() {
    let (sessions, user_data) = recording();
    let info = PlaybackStartInfo {
        item_id: ITEM_ID,
        ..PlaybackStartInfo::default()
    };
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        "/Sessions/Playing",
        Body::from(serde_json::to_vec(&info).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().played_starts, 1);
}

/// `RequestHelpers.GetSession` resolves the caller's user only when it has
/// one and logs the session with whatever it found: an API key's playback
/// report gets a user-less session and goes on, where it used to answer 400.
#[tokio::test]
async fn an_api_key_reports_playback_through_a_user_less_session() {
    let (sessions, user_data) = recording();
    let info = PlaybackStartInfo {
        item_id: ITEM_ID,
        ..PlaybackStartInfo::default()
    };
    let (status, body) = send(
        state_with_auth(
            sessions.clone(),
            user_data,
            Arc::new(OkUsers),
            &OkAuth {
                elevated: false,
                api_key: true,
            },
        ),
        "POST",
        "/Sessions/Playing",
        Body::from(serde_json::to_vec(&info).unwrap()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let calls = sessions.calls.lock().unwrap();
    assert_eq!(calls.played_starts, 1);
    assert_eq!(calls.logged_users, vec![None]);
}

#[tokio::test]
async fn report_playback_progress_is_204() {
    let (sessions, user_data) = recording();
    let info = PlaybackProgressInfo {
        item_id: ITEM_ID,
        ..PlaybackProgressInfo::default()
    };
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        "/Sessions/Playing/Progress",
        Body::from(serde_json::to_vec(&info).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().progress, 1);
}

#[tokio::test]
async fn report_playback_stopped_is_204() {
    let (sessions, user_data) = recording();
    let info = PlaybackStopInfo {
        item_id: ITEM_ID,
        ..PlaybackStopInfo::default()
    };
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        "/Sessions/Playing/Stopped",
        Body::from(serde_json::to_vec(&info).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().stops, 1);
}

#[tokio::test]
async fn ping_playback_session_is_204() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions, user_data),
        "POST",
        "/Sessions/Playing/Ping?playSessionId=ps-1",
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// `PlaystateController.ValidatePlayMethod`: a `Transcode` report stays one
/// only while a transcoding job runs for its play session, on the four routes
/// that call it; without one it becomes `DirectPlay`.
#[tokio::test]
async fn a_transcode_report_stays_one_only_while_its_play_session_transcodes() {
    use PlayMethod::{DirectPlay, DirectStream, Transcode};

    let (sessions, user_data) = recording();
    let hls = Arc::new(RecordingHls::default());
    hls.jobs.lock().unwrap().push("transcoding".to_owned());
    let app = state_with_hls(sessions.clone(), user_data, hls);
    for uri in ["/Sessions/Playing", "/Sessions/Playing/Progress"] {
        for play_session_id in [Some("transcoding"), Some("idle"), None] {
            let info = PlaybackProgressInfo {
                item_id: ITEM_ID,
                play_method: PlayMethod::Transcode,
                play_session_id: play_session_id.map(str::to_owned),
                ..PlaybackProgressInfo::default()
            };
            let (status, _) = send(
                app.clone(),
                "POST",
                uri,
                Body::from(serde_json::to_vec(&info).unwrap()),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        }
    }
    for uri in [
        format!("/PlayingItems/{ITEM_ID}?playMethod=Transcode&playSessionId=transcoding"),
        format!("/PlayingItems/{ITEM_ID}/Progress?playMethod=Transcode&playSessionId=idle"),
        format!("/PlayingItems/{ITEM_ID}?playMethod=DirectStream&playSessionId=idle"),
    ] {
        let (status, _) = send(app.clone(), "POST", &uri, Body::empty()).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
    }
    assert_eq!(
        sessions.calls.lock().unwrap().reported_methods,
        vec![
            Transcode,
            DirectPlay,
            DirectPlay,
            Transcode,
            DirectPlay,
            DirectPlay,
            Transcode,
            DirectPlay,
            DirectStream,
        ]
    );
}

#[tokio::test]
async fn obsolete_playing_items_start_is_204() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/PlayingItems/{ITEM_ID}?playMethod=DirectPlay"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().played_starts, 1);
}

#[tokio::test]
async fn get_sessions_returns_list() {
    let (sessions, user_data) = recording();
    let (status, body) = send(
        state(sessions, user_data),
        "GET",
        "/Sessions",
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list: Vec<SessionInfoDto> = serde_json::from_slice(&body).expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id.as_deref(), Some(SESSION_ID));
}

#[tokio::test]
async fn repeated_session_scalars_forward_only_the_first_value() {
    // An empty first value is `null` (`ConvertEmptyStringToNull`), so the
    // filter is absent — a live Jellyfin 12.2 lists every session for
    // `?deviceId=&deviceId=probe1`.
    for (query, expected) in [
        ("deviceId=probe1&deviceId=nope", Some("probe1")),
        ("DeviceId=nope&deviceid=probe1", Some("nope")),
        (
            "DEVICEID=probe1&deviceId=nope&deviceid=third",
            Some("probe1"),
        ),
        ("deviceId=a%2Cb&deviceId=c", Some("a,b")),
        ("deviceId=&deviceId=probe1", None),
    ] {
        let (sessions, user_data) = recording();
        let (status, _) = send(
            state(sessions.clone(), user_data),
            "GET",
            &format!("/Sessions?{query}&activeWithinSeconds=7&ACTIVEWITHINSECONDS=invalid"),
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}");
        assert_eq!(
            sessions.calls.lock().unwrap().listed,
            Some((expected.map(str::to_owned), Some(7))),
            "{query}"
        );
    }
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "GET",
        "/Sessions?activeWithinSeconds=invalid&activeWithinSeconds=7",
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(sessions.calls.lock().unwrap().listed.is_none());
}

#[tokio::test]
async fn play_forwards_item_ids() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/Sessions/{SESSION_ID}/Playing?playCommand=PlayNow&itemIds={ITEM_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let play = sessions.calls.lock().unwrap().play.clone().expect("play");
    assert_eq!(play.item_ids, vec![ITEM_ID]);
}

/// `CommaDelimitedCollectionModelBinder` binds an absent or empty `itemIds`
/// to an empty `Guid[]`, which `[Required]` accepts: the command goes out with
/// an empty queue.
#[tokio::test]
async fn play_without_item_ids_sends_an_empty_queue() {
    for query in ["playCommand=PlayNow", "playCommand=PlayNow&itemIds="] {
        let (sessions, user_data) = recording();
        let (status, body) = send(
            state(sessions.clone(), user_data),
            "POST",
            &format!("/Sessions/{SESSION_ID}/Playing?{query}"),
            Body::empty(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "{query}: {}",
            String::from_utf8_lossy(&body)
        );
        let play = sessions.calls.lock().unwrap().play.clone().expect(query);
        assert!(play.item_ids.is_empty(), "{query}");
    }
}

#[tokio::test]
async fn send_playstate_command_parses_path_enum() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/Sessions/{SESSION_ID}/Playing/Pause?seekPositionTicks=5"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let ps = sessions
        .calls
        .lock()
        .unwrap()
        .playstate
        .clone()
        .expect("playstate");
    assert_eq!(ps.seek_position_ticks, Some(5));
}

/// `[FromRoute, Required] PlaystateCommand command` binds as `EnumConverter`
/// converts it, a name in any case or a defined number, and
/// `EnumTypeModelBinder` refuses a number no member has (measured on Jellyfin
/// 12.4: `stop` and `0` bind, `99` is "invalid", `Nope` "not valid").
#[tokio::test]
async fn the_playstate_route_command_binds_like_jellyfin() {
    for (command, bound) in [
        ("stop", PlaystateCommand::Stop),
        ("0", PlaystateCommand::Stop),
        ("%20playpause%20", PlaystateCommand::PlayPause),
    ] {
        let (sessions, user_data) = recording();
        let uri = format!("/Sessions/{SESSION_ID}/Playing/{command}");
        let (status, _) = send(
            state(sessions.clone(), user_data),
            "POST",
            &uri,
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        let sent = sessions.calls.lock().unwrap().playstate.clone();
        assert_eq!(sent.map(|p| p.command), Some(bound), "{uri}");
    }
    for (command, complaint) in [
        ("99", r"The value \u002799\u0027 is invalid."),
        ("Nope", r"The value \u0027Nope\u0027 is not valid."),
    ] {
        let (sessions, user_data) = recording();
        let uri = format!("/Sessions/{SESSION_ID}/Playing/{command}");
        let (status, body) = send(
            state(sessions.clone(), user_data),
            "POST",
            &uri,
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains(&format!(r#""errors":{{"command":["{complaint}"]}}"#)),
            "{uri}: {body}"
        );
        assert!(sessions.calls.lock().unwrap().playstate.is_none(), "{uri}");
    }
}

#[tokio::test]
async fn send_general_command_stamps_controlling_user() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/Sessions/{SESSION_ID}/Command/Mute"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cmd = sessions
        .calls
        .lock()
        .unwrap()
        .general_command
        .clone()
        .expect("cmd");
    assert_eq!(cmd.controlling_user_id, USER_ID);
}

/// `[FromRoute, Required] GeneralCommandType command`: `EnumTypeModelBinder`
/// refuses a number no member has before the action runs, in the model-state
/// `400` (measured on Jellyfin 12.4, gl-2177); a defined number binds.
#[tokio::test]
async fn an_undefined_route_command_is_the_binders_400() {
    for route in ["Command", "System"] {
        let (sessions, user_data) = recording();
        let uri = format!("/Sessions/{SESSION_ID}/{route}/99");
        let (status, body) = send(
            state(sessions.clone(), user_data.clone()),
            "POST",
            &uri,
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        let body = String::from_utf8_lossy(&body);
        let (document, _) = body.rsplit_once(r#","traceId":"#).expect(&body);
        assert_eq!(
            document,
            concat!(
                r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.1","#,
                r#""title":"One or more validation errors occurred.","status":400,"#,
                r#""errors":{"command":["The value \u002799\u0027 is invalid."]}"#
            ),
            "{uri}"
        );
        assert!(sessions.calls.lock().unwrap().general_command.is_none());
        let uri = format!("/Sessions/{SESSION_ID}/{route}/19");
        let (status, _) = send(
            state(sessions.clone(), user_data),
            "POST",
            &uri,
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        let sent = sessions.calls.lock().unwrap().general_command.clone();
        assert_eq!(
            sent.map(|c| c.name),
            Some(ferrofin_model::session::GeneralCommandType::Mute),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn send_full_general_command_is_204() {
    let (sessions, user_data) = recording();
    let command = GeneralCommand {
        name: ferrofin_model::session::GeneralCommandType::SetVolume,
        controlling_user_id: Uuid::nil(),
        arguments: std::collections::HashMap::new(),
    };
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/Sessions/{SESSION_ID}/Command"),
        Body::from(serde_json::to_vec(&command).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cmd = sessions
        .calls
        .lock()
        .unwrap()
        .general_command
        .clone()
        .expect("cmd");
    // The controller overwrites the controlling user with the caller's id.
    assert_eq!(cmd.controlling_user_id, USER_ID);
}

/// `GeneralCommand.Name` is a plain enum property, so a body without it binds
/// `MoveUp` (0), and its `[JsonConstructor]` turns a null `Arguments` into an
/// empty map.
#[tokio::test]
async fn a_full_general_command_body_takes_the_dtos_defaults() {
    use ferrofin_model::session::GeneralCommandType;
    for (body, name) in [
        ("{}", GeneralCommandType::MoveUp),
        (r#"{"Arguments":null}"#, GeneralCommandType::MoveUp),
        (
            r#"{"Name":"Mute","Arguments":null}"#,
            GeneralCommandType::Mute,
        ),
        (r#"{"Name":999}"#, GeneralCommandType::Unrecognized(999)),
    ] {
        let (sessions, user_data) = recording();
        let (status, response) = send(
            state(sessions.clone(), user_data),
            "POST",
            &format!("/Sessions/{SESSION_ID}/Command"),
            Body::from(body),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "{body}: {}",
            String::from_utf8_lossy(&response)
        );
        let cmd = sessions.calls.lock().unwrap().general_command.clone();
        let cmd = cmd.expect(body);
        assert_eq!(cmd.name, name, "{body}");
        assert!(cmd.arguments.is_empty(), "{body}");
        assert_eq!(cmd.controlling_user_id, USER_ID, "{body}");
    }
}

/// `JsonStringConverter` reads a number or bool argument as its raw text, and
/// a `null` one stays `null` all the way to the session (measured on Jellyfin
/// 12.4: `{"Header":null}` is pushed as `"Header":null`).
#[tokio::test]
async fn full_general_command_arguments_bind_like_jellyfin() {
    let (sessions, user_data) = recording();
    let body = r#"{"Name":"DisplayMessage","Arguments":{"Text":5,"Header":true,"TimeoutMs":null}}"#;
    let (status, response) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/Sessions/{SESSION_ID}/Command"),
        Body::from(body),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&response)
    );
    let cmd = sessions.calls.lock().unwrap().general_command.clone();
    let arguments = cmd.expect("command").arguments;
    assert_eq!(arguments.get("Text"), Some(&Some("5".to_owned())));
    assert_eq!(arguments.get("Header"), Some(&Some("true".to_owned())));
    assert_eq!(arguments.get("TimeoutMs"), Some(&None));
}

#[tokio::test]
async fn send_message_defaults_header() {
    let (sessions, user_data) = recording();
    let command = MessageCommand {
        header: None,
        text: "hello".to_owned(),
        timeout_ms: None,
    };
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/Sessions/{SESSION_ID}/Message"),
        Body::from(serde_json::to_vec(&command).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let msg = sessions.calls.lock().unwrap().message.clone().expect("msg");
    assert_eq!(msg.header.as_deref(), Some("Message from Server"));
}

/// `MessageCommand.Text` is `[Required(AllowEmptyStrings = false)]`: a body
/// that leaves it out, sends `null` or a blank text fails model validation
/// before the action runs, and nothing is sent.
#[tokio::test]
async fn send_message_without_text_is_the_validation_400() {
    for body in [
        "{}",
        r#"{"Text":null}"#,
        r#"{"Text":""}"#,
        r#"{"Header":"Hi","Text":" \t "}"#,
    ] {
        let (sessions, user_data) = recording();
        let (status, response) = send(
            state(sessions.clone(), user_data),
            "POST",
            &format!("/Sessions/{SESSION_ID}/Message"),
            Body::from(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.contains(r#""errors":{"Text":["The Text field is required."]}"#),
            "{body}: {response}"
        );
        assert!(sessions.calls.lock().unwrap().message.is_none(), "{body}");
    }
}

/// `SendMessageCommand` defaults a header `string.IsNullOrWhiteSpace` matches,
/// and keeps any other.
#[tokio::test]
async fn send_message_defaults_a_blank_header() {
    for (header, sent) in [
        ("null", "Message from Server"),
        (r#""""#, "Message from Server"),
        (r#""  ""#, "Message from Server"),
        (r#""Hi""#, "Hi"),
    ] {
        let (sessions, user_data) = recording();
        let body = format!(r#"{{"Header":{header},"Text":"hello"}}"#);
        let (status, _) = send(
            state(sessions.clone(), user_data),
            "POST",
            &format!("/Sessions/{SESSION_ID}/Message"),
            Body::from(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let msg = sessions.calls.lock().unwrap().message.clone().expect("msg");
        assert_eq!(msg.header.as_deref(), Some(sent), "{body}");
        assert_eq!(msg.text, "hello");
    }
}

/// `SendBrowseCommand` builds its `DisplayContent` command without a
/// controlling user and `SendGeneralCommand` stamps none, so it goes out with
/// the nil id, unlike the `/Command` routes.
#[tokio::test]
async fn display_content_carries_no_controlling_user() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/Sessions/{SESSION_ID}/Viewing?itemType=Movie&itemId={ITEM_ID}&itemName=Film"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cmd = sessions
        .calls
        .lock()
        .unwrap()
        .general_command
        .clone()
        .expect("command");
    assert_eq!(cmd.name, GeneralCommandType::DisplayContent);
    assert_eq!(cmd.controlling_user_id, Uuid::nil());
    assert_eq!(
        cmd.arguments.get("ItemName").cloned().flatten().as_deref(),
        Some("Film")
    );
}

/// `RequestHelpers.GetSessionId` logs the caller's session before each of
/// these actions, an API key's user-less one too, and that session controls
/// the target (`AssertCanControl` lets a user-less controller through).
#[tokio::test]
async fn an_api_key_controls_a_session_from_its_own_user_less_session() {
    for (uri, body) in [
        (
            format!("/Sessions/{SESSION_ID}/Message"),
            r#"{"Text":"hello"}"#,
        ),
        (
            format!("/Sessions/{SESSION_ID}/Viewing?itemType=Movie&itemId={ITEM_ID}&itemName=Film"),
            "",
        ),
        (format!("/Sessions/{SESSION_ID}/User/{GUEST_ID}"), ""),
        (
            format!("/Sessions/Viewing?sessionId={SESSION_ID}&itemId={ITEM_ID}"),
            "",
        ),
    ] {
        let (sessions, user_data) = recording();
        let (status, response) = send(
            state_with_auth(
                sessions.clone(),
                user_data,
                Arc::new(OkUsers),
                &OkAuth {
                    elevated: false,
                    api_key: true,
                },
            ),
            "POST",
            &uri,
            Body::from(body),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "{uri}: {}",
            String::from_utf8_lossy(&response)
        );
        assert_eq!(
            sessions.calls.lock().unwrap().logged_users,
            vec![None],
            "{uri}"
        );
    }
}

#[tokio::test]
async fn attaching_another_user_needs_admin_but_removal_only_needs_control() {
    let (sessions, user_data) = recording();
    let app = state(sessions.clone(), user_data);
    let (status, _) = send(
        app.clone(),
        "POST",
        &format!("/Sessions/{SESSION_ID}/User/{GUEST_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(sessions.calls.lock().unwrap().added_user, None);

    let (status, _) = send(
        app,
        "DELETE",
        &format!("/Sessions/{SESSION_ID}/User/{GUEST_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        sessions.calls.lock().unwrap().removed_user,
        Some((SESSION_ID.to_owned(), GUEST_ID))
    );
}

#[tokio::test]
async fn post_capabilities_parses_csv() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        "/Sessions/Capabilities?id=sess-x&playableMediaTypes=Audio,Video&supportsMediaControl=true",
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (id, caps) = sessions
        .calls
        .lock()
        .unwrap()
        .capabilities
        .clone()
        .expect("caps");
    assert_eq!(id, "sess-x");
    assert!(caps.supports_media_control);
    assert_eq!(caps.playable_media_types.len(), 2);
}

/// `PlayableMediaTypes` and `SupportedCommands` carry
/// `JsonCommaDelimitedCollectionConverterFactory` (v12.4
/// ClientCapabilitiesDto.cs:18-25): a string is split on `,`, each piece
/// converted as `Enum.Parse(…, ignoreCase: true)` does and dropped when it does
/// not parse; `null` is MVC's implicit `[Required]` 400, and an array stays
/// strict. Each case was measured on a live Jellyfin 12.4.
#[tokio::test]
async fn post_full_capabilities_binds_comma_delimited_lists() {
    use ferrofin_model::data::MediaType;
    use ferrofin_model::session::GeneralCommandType;
    let uri = "/Sessions/Capabilities/Full?id=sess-x";
    let cases = [
        (
            r#"{"PlayableMediaTypes":"Audio, video,Bogus,","SupportedCommands":"MoveUp,,TotallyNotAValidCommand, movedown"}"#,
            vec![MediaType::Audio, MediaType::Video],
            vec![GeneralCommandType::MoveUp, GeneralCommandType::MoveDown],
        ),
        (
            r#"{"PlayableMediaTypes":"","SupportedCommands":["MoveUp"]}"#,
            vec![],
            vec![GeneralCommandType::MoveUp],
        ),
    ];
    for (body, media_types, commands) in cases {
        let (sessions, user_data) = recording();
        let (status, _) = send(
            state(sessions.clone(), user_data),
            "POST",
            uri,
            Body::from(body),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let (_, caps) = sessions
            .calls
            .lock()
            .unwrap()
            .capabilities
            .clone()
            .expect("caps");
        assert_eq!(caps.playable_media_types, media_types, "{body}");
        assert_eq!(caps.supported_commands, commands, "{body}");
    }
    for body in [
        r#"{"PlayableMediaTypes":null}"#,
        r#"{"SupportedCommands":null}"#,
        r#"{"SupportedCommands":["Bogus"]}"#,
    ] {
        let (sessions, user_data) = recording();
        let (status, _) = send(
            state(sessions.clone(), user_data),
            "POST",
            uri,
            Body::from(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            sessions.calls.lock().unwrap().capabilities.is_none(),
            "{body}"
        );
    }
}

/// A posted capability object is kept per session and, for good, per device, so
/// its route reads 256 KiB where the others read 2 MiB (gl-1491). A stop report
/// past 256 KiB, whose play queue can be that long, still binds.
#[tokio::test]
async fn post_full_capabilities_reads_at_most_256_kib() {
    let sized = |bytes: usize| {
        let (head, tail) = (r#"{"DeviceProfile":{"Name":""#, r#""}}"#);
        format!(
            "{head}{}{tail}",
            "a".repeat(bytes - head.len() - tail.len())
        )
    };
    let uri = "/Sessions/Capabilities/Full";
    for (bytes, expected) in [
        (256 * 1024, StatusCode::NO_CONTENT),
        (256 * 1024 + 1, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let (sessions, user_data) = recording();
        let app = state(sessions.clone(), user_data);
        let (status, _) = send(app, "POST", uri, Body::from(sized(bytes))).await;
        assert_eq!(status, expected, "{bytes} bytes");
        assert_eq!(
            sessions.calls.lock().unwrap().capabilities.is_some(),
            expected == StatusCode::NO_CONTENT,
            "{bytes} bytes"
        );
    }

    let entry = format!(r#"{{"Id":"{ITEM_ID}"}}"#);
    let queue = format!(
        r#"{{"NowPlayingQueue":[{}]}}"#,
        vec![entry; 10_000].join(",")
    );
    assert!(queue.len() > 256 * 1024);
    let (sessions, user_data) = recording();
    let app = state(sessions, user_data);
    let (status, _) = send(app, "POST", "/Sessions/Playing/Stopped", Body::from(queue)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn report_viewing_uses_current_session_when_absent() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        &format!("/Sessions/Viewing?itemId={ITEM_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (session, item) = sessions
        .calls
        .lock()
        .unwrap()
        .now_viewing
        .clone()
        .expect("viewing");
    assert_eq!(session, SESSION_ID);
    assert_eq!(item, ITEM_ID.to_string());
}

/// `ReportViewing`'s `[FromQuery, Required] string? itemId` fails model
/// validation, a 400, before the action runs, whatever session it names; and
/// a blank `sessionId` binds as null (`ConvertEmptyStringToNull`), so the
/// caller's own session is the one viewing.
#[tokio::test]
async fn report_viewing_wants_an_item_first_and_reads_a_blank_session_as_the_callers() {
    let (sessions, user_data) = recording();
    let app = state(sessions.clone(), user_data);
    for uri in [
        "/Sessions/Viewing?sessionId=forbidden-session",
        "/Sessions/Viewing?sessionId=forbidden-session&itemId=%20",
    ] {
        let (status, _) = send(app.clone(), "POST", uri, Body::empty()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
    }
    let (status, _) = send(
        app,
        "POST",
        &format!("/Sessions/Viewing?sessionId=%20&itemId={ITEM_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let viewing = sessions.calls.lock().unwrap().now_viewing.clone();
    assert_eq!(
        viewing.map(|(session, _)| session).as_deref(),
        Some(SESSION_ID)
    );
}

/// `ReportNowViewingItem` reads the id with `new Guid(itemId)` and looks it
/// up before it finds the session: a malformed id and the nil id answer 400
/// even for a session the caller may not control, and every spelling
/// `Guid.Parse` reads names the item.
#[tokio::test]
async fn report_viewing_reads_the_item_id_as_new_guid_does_before_the_session() {
    let (sessions, user_data) = recording();
    let app = state(sessions.clone(), user_data);
    for item in ["not-a-guid", "00000000-0000-0000-0000-000000000000"] {
        let (status, _) = send(
            app.clone(),
            "POST",
            &format!("/Sessions/Viewing?sessionId=forbidden-session&itemId={item}"),
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{item}");
    }
    assert!(sessions.calls.lock().unwrap().now_viewing.is_none());
    for item in [
        format!("%20{ITEM_ID}%20"),
        format!("({ITEM_ID})"),
        format!("%7B{ITEM_ID}%7D"),
        ITEM_ID.simple().to_string().to_uppercase(),
    ] {
        let (status, _) = send(
            app.clone(),
            "POST",
            &format!("/Sessions/Viewing?itemId={item}"),
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{item}");
        let viewing = sessions.calls.lock().unwrap().now_viewing.take();
        assert_eq!(
            viewing.map(|(_, id)| id),
            Some(ITEM_ID.to_string()),
            "{item}"
        );
    }
}

#[tokio::test]
async fn logout_uses_caller_token() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions.clone(), user_data),
        "POST",
        "/Sessions/Logout",
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        sessions.calls.lock().unwrap().logged_out.as_deref(),
        Some("token-abc")
    );
}

#[tokio::test]
async fn auth_providers_are_listed() {
    let (sessions, user_data) = recording();
    let app = elevated_state(sessions, user_data);
    let (status, body) = send(app.clone(), "GET", "/Auth/Providers", Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    let providers: Vec<NameIdPair> = serde_json::from_slice(&body).expect("providers");
    assert_eq!(providers.len(), 1);

    let (status, body) = send(app, "GET", "/Auth/PasswordResetProviders", Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    let providers: Vec<NameIdPair> = serde_json::from_slice(&body).expect("providers");
    assert_eq!(providers[0].id.as_deref(), Some("reset"));
}

// Playback reports drive the transcode lifecycle: a progress report carrying
// a play session pings the job keep-alive (with the paused flag), a stop
// report dispatches the kill scoped to the play session + the caller's device.
// The [`RecordingHls`] fake proves the wiring; the disabled-runtime test
// proves a rejected dispatch is swallowed (best-effort) and playstate still
// records.

#[tokio::test]
async fn progress_with_session_pings_transcode_and_records() {
    let (sessions, user_data) = recording();
    let hls = Arc::new(RecordingHls::default());
    let info = PlaybackProgressInfo {
        item_id: ITEM_ID,
        play_session_id: Some("abc".to_owned()),
        is_paused: true,
        ..PlaybackProgressInfo::default()
    };
    let (status, _) = send(
        state_with_hls(sessions.clone(), user_data, hls.clone()),
        "POST",
        "/Sessions/Playing/Progress",
        Body::from(serde_json::to_vec(&info).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().progress, 1);
    // The keep-alive ping carried the play session and the paused flag.
    assert_eq!(
        hls.pings.lock().unwrap().as_slice(),
        &[("abc".to_owned(), Some(true))]
    );
    assert!(hls.stops.lock().unwrap().is_empty());
}

#[tokio::test]
async fn progress_without_session_does_not_ping_transcode() {
    let (sessions, user_data) = recording();
    let hls = Arc::new(RecordingHls::default());
    let info = PlaybackProgressInfo {
        item_id: ITEM_ID,
        ..PlaybackProgressInfo::default()
    };
    let (status, _) = send(
        state_with_hls(sessions.clone(), user_data, hls.clone()),
        "POST",
        "/Sessions/Playing/Progress",
        Body::from(serde_json::to_vec(&info).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().progress, 1);
    // No play session → nothing to keep alive.
    assert!(hls.pings.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stopped_with_session_kills_transcode_and_records() {
    let (sessions, user_data) = recording();
    let hls = Arc::new(RecordingHls::default());
    let info = PlaybackStopInfo {
        item_id: ITEM_ID,
        play_session_id: Some("abc".to_owned()),
        ..PlaybackStopInfo::default()
    };
    let (status, _) = send(
        state_with_hls(sessions.clone(), user_data, hls.clone()),
        "POST",
        "/Sessions/Playing/Stopped",
        Body::from(serde_json::to_vec(&info).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().stops, 1);
    // The kill is scoped to the play session + the caller's device (from auth).
    assert_eq!(
        hls.stops.lock().unwrap().as_slice(),
        &[(Some("dev-1".to_owned()), Some("abc".to_owned()))]
    );
    // Awaited with its partial-file deletion, as PlaystateController awaits
    // KillTranscodingJobs.
    assert_eq!(
        hls.awaited_stops.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert!(hls.pings.lock().unwrap().is_empty());
}

/// The stop report's kill waits out the partial-file deletion. A client that
/// hangs up meanwhile does not cut off the stop: upstream's action finishes
/// whatever the client does, and so does the user-data save here.
#[tokio::test]
async fn a_stop_the_client_hangs_up_on_still_records() {
    let (sessions, user_data) = recording();
    let hls = Arc::new(RecordingHls::default());
    hls.hold.store(true, std::sync::atomic::Ordering::SeqCst);
    let info = PlaybackStopInfo {
        item_id: ITEM_ID,
        play_session_id: Some("abc".to_owned()),
        ..PlaybackStopInfo::default()
    };
    let mut request = tokio::spawn(send(
        state_with_hls(sessions.clone(), user_data, hls.clone()),
        "POST",
        "/Sessions/Playing/Stopped",
        Body::from(serde_json::to_vec(&info).unwrap()),
    ));
    tokio::select! {
        () = hls.reached.notified() => {}
        done = &mut request => panic!("the request ended before its kill: {done:?}"),
    }
    // The client hangs up while the kill waits.
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(sessions.calls.lock().unwrap().stops, 0);

    hls.release.notify_one();
    for _ in 0..100 {
        if sessions.calls.lock().unwrap().stops == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(sessions.calls.lock().unwrap().stops, 1);
}

/// `PlaystateController.ReportPlaybackStopped` and `OnPlaybackStopped` kill
/// transcodes only `if (!string.IsNullOrWhiteSpace(PlaySessionId))`: a stop
/// with no play session, or a blank one, records playstate and leaves every
/// transcode on the caller's device running (gl-1184).
#[tokio::test]
async fn a_stop_without_a_play_session_kills_no_transcode() {
    let user = Uuid::from_u128(0x11);
    let (sessions, user_data) = recording();
    let hls = Arc::new(RecordingHls::default());
    let app = state_with_hls(sessions.clone(), user_data, hls.clone());
    for play_session_id in [None, Some(""), Some(" ")] {
        let info = PlaybackStopInfo {
            item_id: ITEM_ID,
            play_session_id: play_session_id.map(str::to_owned),
            ..PlaybackStopInfo::default()
        };
        let (status, _) = send(
            app.clone(),
            "POST",
            "/Sessions/Playing/Stopped",
            Body::from(serde_json::to_vec(&info).unwrap()),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    for uri in [
        format!("/PlayingItems/{ITEM_ID}"),
        format!("/PlayingItems/{ITEM_ID}?playSessionId=%20"),
        format!("/Users/{user}/PlayingItems/{ITEM_ID}"),
    ] {
        let (status, _) = send(app.clone(), "DELETE", &uri, Body::empty()).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
    }
    assert_eq!(sessions.calls.lock().unwrap().stops, 6);
    assert!(hls.stops.lock().unwrap().is_empty());
}

#[tokio::test]
async fn transcode_dispatch_rejection_is_swallowed() {
    // The default state's disabled HLS runtime rejects both the ping and the
    // kill; the handlers must swallow that and still record playstate.
    let (sessions, user_data) = recording();
    let app = state(sessions.clone(), user_data);
    let progress = PlaybackProgressInfo {
        item_id: ITEM_ID,
        play_session_id: Some("ps-1".to_owned()),
        is_paused: true,
        ..PlaybackProgressInfo::default()
    };
    let (status, _) = send(
        app.clone(),
        "POST",
        "/Sessions/Playing/Progress",
        Body::from(serde_json::to_vec(&progress).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().progress, 1);

    let stop = PlaybackStopInfo {
        item_id: ITEM_ID,
        play_session_id: Some("ps-1".to_owned()),
        ..PlaybackStopInfo::default()
    };
    let (status, _) = send(
        app,
        "POST",
        "/Sessions/Playing/Stopped",
        Body::from(serde_json::to_vec(&stop).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().stops, 1);
}

// The path-scoped `/Users/{userId}/PlayingItems/…` aliases forward to the
// obsolete query forms (the path user is ignored; the session comes from auth).

#[tokio::test]
async fn user_scoped_playing_items_start_progress_stop_forward() {
    let user = uuid::Uuid::from_u128(0x11);
    let (sessions, user_data) = recording();
    let hls = Arc::new(RecordingHls::default());
    let (status, _) = send(
        state_with_hls(sessions.clone(), user_data.clone(), hls.clone()),
        "POST",
        &format!("/Users/{user}/PlayingItems/{ITEM_ID}?playMethod=DirectPlay"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().played_starts, 1);

    let (status, _) = send(
        state_with_hls(sessions.clone(), user_data.clone(), hls.clone()),
        "POST",
        &format!(
            "/Users/{user}/PlayingItems/{ITEM_ID}/Progress?playSessionId=ps-1&positionTicks=7"
        ),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().progress, 1);
    // Forwarding reached the transcode keep-alive too (isPaused defaults false).
    assert_eq!(
        hls.pings.lock().unwrap().as_slice(),
        &[("ps-1".to_owned(), Some(false))]
    );

    let (status, _) = send(
        state_with_hls(sessions.clone(), user_data, hls.clone()),
        "DELETE",
        &format!("/Users/{user}/PlayingItems/{ITEM_ID}?playSessionId=ps-1&positionTicks=9"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(sessions.calls.lock().unwrap().stops, 1);
    // The legacy stop form dispatches the transcode kill as well.
    assert_eq!(
        hls.stops.lock().unwrap().as_slice(),
        &[(Some("dev-1".to_owned()), Some("ps-1".to_owned()))]
    );
}

/// `GET /Sessions?controllableByUserId=` runs C# `RequestHelpers.GetUserId` on
/// the filter (`SessionController.cs:60`), so a non-administrator naming another
/// user is refused. Ferrofin passed the raw id straight to the session manager.
#[tokio::test]
async fn get_sessions_controllable_by_other_user_as_non_admin_is_forbidden() {
    let (sessions, user_data) = recording();
    let other = Uuid::from_u128(0x0055_0001);
    let (status, _) = send(
        state(sessions, user_data),
        "GET",
        &format!("/Sessions?controllableByUserId={other}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// An administrator may still filter by another user's id.
#[tokio::test]
async fn get_sessions_controllable_by_other_user_as_admin_is_allowed() {
    let (sessions, user_data) = recording();
    let other = Uuid::from_u128(0x0055_0001);
    let app = state_with_users(
        sessions,
        user_data,
        false,
        Arc::new(ferrofin_api::test_support::FakeAdminUsers),
    );
    let (status, _) = send(
        app,
        "GET",
        &format!("/Sessions?controllableByUserId={other}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// A non-administrator filtering by their own id is served.
#[tokio::test]
async fn get_sessions_controllable_by_self_as_non_admin_is_allowed() {
    let (sessions, user_data) = recording();
    let (status, _) = send(
        state(sessions, user_data),
        "GET",
        &format!("/Sessions?controllableByUserId={USER_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn session_mutations_refuse_an_uncontrollable_target_before_writing() {
    let (sessions, user_data) = recording();
    let app = state(sessions.clone(), user_data);
    for (method, uri, body) in [
        (
            "POST",
            format!("/Sessions/forbidden-session/User/{USER_ID}"),
            "",
        ),
        (
            "DELETE",
            format!("/Sessions/forbidden-session/User/{GUEST_ID}"),
            "",
        ),
        (
            "POST",
            "/Sessions/Capabilities?id=forbidden-session".to_owned(),
            "",
        ),
        (
            "POST",
            "/Sessions/Capabilities/Full?id=forbidden-session".to_owned(),
            "{}",
        ),
        (
            "POST",
            format!("/Sessions/Viewing?sessionId=forbidden-session&itemId={ITEM_ID}"),
            "",
        ),
    ] {
        let (status, _) = send(app.clone(), method, &uri, Body::from(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    let calls = sessions.calls.lock().unwrap();
    assert!(
        calls.added_user.is_none()
            && calls.removed_user.is_none()
            && calls.capabilities.is_none()
            && calls.now_viewing.is_none()
    );
}

/// `SyncPlayAccessRequirement` derives from `DefaultAuthorizationRequirement`,
/// whose handler succeeds it for an administrator and for every API key ("Api
/// keys are unrestricted"); `SyncPlayAccessHandler` returns early for an API
/// key's empty user id and never fails it. So both reach the manager on every
/// route, whatever the stored policy and membership; for an API key the manager
/// then answers as upstream's does (its own tests pin `Join`/`List`/`{id}`).
#[tokio::test]
async fn sync_play_admits_administrators_and_api_keys_whatever_the_policy() {
    for access in [CREATE_AND_JOIN, JOIN_ONLY, NO_SYNC_PLAY] {
        for (method, uri, body, allowed) in [
            (
                "POST",
                "/SyncPlay/New",
                r#"{"GroupName":"g"}"#,
                StatusCode::OK,
            ),
            (
                "POST",
                "/SyncPlay/Join",
                r#"{"GroupId":"00000000-0000-0000-0000-000000000001"}"#,
                StatusCode::NO_CONTENT,
            ),
            ("GET", "/SyncPlay/List", "", StatusCode::OK),
            (
                "GET",
                "/SyncPlay/00000000-0000-0000-0000-000000000001",
                "",
                StatusCode::OK,
            ),
            ("POST", "/SyncPlay/Leave", "", StatusCode::NO_CONTENT),
            ("POST", "/SyncPlay/Pause", "{}", StatusCode::NO_CONTENT),
            (
                "POST",
                "/SyncPlay/Ping",
                r#"{"Ping":5}"#,
                StatusCode::NO_CONTENT,
            ),
        ] {
            for api_key in [false, true] {
                let (app, reached) = policy_state_as(access, false, !api_key, api_key);
                let (status, _) = send(app, method, uri, Body::from(body)).await;
                assert_eq!(status, allowed, "{access} {api_key} {uri}");
                assert!(
                    reached.load(std::sync::atomic::Ordering::SeqCst),
                    "{access} {api_key} {uri}"
                );
            }
        }
    }
}
