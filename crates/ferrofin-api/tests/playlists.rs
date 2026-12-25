//! Playlists handler tests: CRUD, items, and share management.
//!
//! Each test drives one real handler through `tower::ServiceExt::oneshot` with
//! recording `ferrofin-traits` fakes that authenticate and capture the manager
//! calls, asserting the wire status/body and the arguments handed to the
//! [`PlaylistManager`] seam. Managers a handler never touches reuse the
//! `test_support` panic fakes, catching a handler that strays.

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeAppHost, FakeConfig, FakeMediaSources, FakeMusic, FakeProviders, FakeSearch, FakeSessions,
    FakeSimilarItems, FakeSystem, FakeUserData, FakeUserViews, FixedAuth, fake_user_entity,
};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::dto::{BaseItemDto, PlaylistDto};
use ferrofin_model::playlists::{PlaylistCreationRequest, PlaylistCreationResult};
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::collections::{
    CollectionCreationOptions, CollectionManager, PlaylistAccess, PlaylistAccessLevel,
    PlaylistManager,
};
use ferrofin_traits::dto::DtoService;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::UserManager;
use ferrofin_traits::net::{AuthService, AuthorizationContext};
use ferrofin_traits::options::DtoOptions;
use tower::ServiceExt;
use uuid::Uuid;

const USER_ID: Uuid = Uuid::from_u128(0x1234_5678);
const PLAYLIST_ID: Uuid = Uuid::from_u128(0x91A);
const COLLECTION_ID: Uuid = Uuid::from_u128(0xC01);
const ITEM_A: Uuid = Uuid::from_u128(0xA1);
const ITEM_B: Uuid = Uuid::from_u128(0xB2);

/// Builds a minimal [`UserEntity`] carrying only the id/name fields the handlers
/// read; every other column is a neutral zero value.
fn user_entity(id: Uuid) -> UserEntity {
    UserEntity {
        password: Some("hashed".to_owned()),
        ..fake_user_entity(id, "alice")
    }
}

/// Builds a minimal audio [`BaseItemEntity`] with the given id; every column
/// other than id/name/type is a neutral zero value.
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
        is_movie: false,
        is_repeat: false,
        is_series: false,
        is_virtual_item: false,
        lufs: None,
        media_type: None,
        name: Some("track".to_owned()),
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
        type_: "Audio".to_owned(),
        unrated_type: None,
        width: None,
    }
}

/// An [`AuthService`]/[`AuthorizationContext`] that authenticates as [`USER_ID`].
fn ok_auth() -> FixedAuth {
    FixedAuth::signed_in(user_entity(USER_ID))
}

/// A [`UserManager`] resolving the fixed authenticated user.
struct OkUsers;

#[async_trait]
impl UserManager for OkUsers {
    async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        Ok((id == USER_ID).then(|| user_entity(USER_ID)))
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
    async fn rename_user(&self, _u: Uuid, _o: &str, _n: &str) -> Result<(), ServiceError> {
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
    /// An ordinary, non-administrator account.
    ///
    /// Implemented rather than `unimplemented!()` because the cross-user gate
    /// (C# `RequestHelpers.GetUserId`) resolves the caller's role through it: a
    /// panic here would make the *refused* side of `?userId=` untestable.
    async fn get_user_dto(
        &self,
        user: &UserEntity,
        server_id: Option<String>,
    ) -> Result<ferrofin_model::dto::UserDto, ServiceError> {
        Ok(ferrofin_model::dto::UserDto {
            id: Uuid::parse_str(&user.id).unwrap_or_default(),
            name: Some(user.username.clone()),
            server_id,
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

/// A [`DtoService`] projecting each entity to a bare id/name DTO.
/// Records the `DtoOptions` the handler built, so a test can assert the
/// CLIENT's `fields` reached the projection rather than a hardcoded default.
#[derive(Default)]
struct OkDto {
    seen_fields: std::sync::Mutex<Vec<Vec<ferrofin_model::querying::ItemFields>>>,
    /// Whether the linked-children projection ran.
    linked_children: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl DtoService for OkDto {
    async fn get_base_item_dto(
        &self,
        _item: &BaseItemEntity,
        _options: &DtoOptions,
        _user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
    ) -> Result<BaseItemDto, ServiceError> {
        unimplemented!()
    }
    async fn get_base_item_dtos(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        _user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
        _skip_visibility_check: bool,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        self.seen_fields
            .lock()
            .expect("seen_fields mutex")
            .push(options.fields.clone());
        Ok(items
            .iter()
            .map(|item| BaseItemDto {
                id: Uuid::parse_str(&item.id).unwrap_or_else(|_| Uuid::nil()),
                name: item.name.clone(),
                ..BaseItemDto::default()
            })
            .collect())
    }
    async fn get_linked_children_dtos(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        self.linked_children
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.get_base_item_dtos(items, options, user, None, true)
            .await
    }
}

/// A recorded `add_item_to_playlist` call: `(playlist_id, item_ids, position)`.
type AddCall = (Uuid, Vec<Uuid>, Option<i32>);
/// A recorded `remove_item_from_playlist` call: `(playlist_id, entry_ids)`.
type RemoveCall = (String, Vec<String>);
/// A recorded `move_item` call: `(playlist_id, entry_id, new_index)`.
type MoveCall = (String, String, i32);

/// A recording [`PlaylistManager`] capturing the last mutating call.
///
/// `access` configures what `get_playlist_access` reports for [`PLAYLIST_ID`]
/// (default `Owner`, so success-path tests pass unchanged); `shares` is the
/// canned `get_playlist_shares` result.
struct RecordingPlaylists {
    created: Mutex<Option<PlaylistCreationRequest>>,
    added: Mutex<Option<AddCall>>,
    removed: Mutex<Option<RemoveCall>>,
    moved: Mutex<Option<MoveCall>>,
    updated: Mutex<Option<ferrofin_model::playlists::PlaylistUpdateRequest>>,
    shared: Mutex<Option<ferrofin_model::playlists::PlaylistUserUpdateRequest>>,
    access: PlaylistAccess,
    shares: Vec<ferrofin_model::entities_media::PlaylistUserPermissions>,
}

impl Default for RecordingPlaylists {
    fn default() -> Self {
        Self {
            created: Mutex::default(),
            added: Mutex::default(),
            removed: Mutex::default(),
            moved: Mutex::default(),
            updated: Mutex::default(),
            shared: Mutex::default(),
            access: PlaylistAccess {
                level: PlaylistAccessLevel::Owner,
                open_access: false,
            },
            shares: Vec::new(),
        }
    }
}

#[async_trait]
impl PlaylistManager for RecordingPlaylists {
    async fn get_playlist_access(
        &self,
        playlist_id: Uuid,
        _user_id: Uuid,
    ) -> Result<PlaylistAccess, ServiceError> {
        if playlist_id == PLAYLIST_ID {
            Ok(self.access)
        } else {
            Err(ServiceError::not_found("playlist"))
        }
    }
    async fn create_playlist(
        &self,
        request: &PlaylistCreationRequest,
    ) -> Result<PlaylistCreationResult, ServiceError> {
        *self.created.lock().unwrap() = Some(request.clone());
        Ok(PlaylistCreationResult {
            id: PLAYLIST_ID.simple().to_string(),
        })
    }
    async fn update_playlist(
        &self,
        request: &ferrofin_model::playlists::PlaylistUpdateRequest,
    ) -> Result<(), ServiceError> {
        *self.updated.lock().unwrap() = Some(request.clone());
        Ok(())
    }
    async fn get_playlist_items(
        &self,
        _playlist_id: Uuid,
        _user_id: Uuid,
    ) -> Result<ferrofin_traits::persistence::PlaylistMembers, ServiceError> {
        // Dashed upper case, as a Jellyfin-scanned database stores `Id`.
        Ok(ferrofin_traits::persistence::PlaylistMembers {
            items: [ITEM_A, ITEM_B]
                .map(|id| BaseItemEntity {
                    id: id.to_string().to_uppercase(),
                    ..item_entity(id)
                })
                .into(),
            entries: vec![0, 1],
        })
    }
    async fn get_playlist_item_ids(&self, _playlist_id: Uuid) -> Result<Vec<Uuid>, ServiceError> {
        Ok(vec![ITEM_A, ITEM_B])
    }
    async fn add_user_to_shares(
        &self,
        request: &ferrofin_model::playlists::PlaylistUserUpdateRequest,
    ) -> Result<(), ServiceError> {
        *self.shared.lock().unwrap() = Some(request.clone());
        Ok(())
    }
    async fn remove_user_from_shares(
        &self,
        _playlist_id: Uuid,
        _user_id: Uuid,
        _share: &ferrofin_model::entities_media::PlaylistUserPermissions,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_playlist_shares(
        &self,
        _playlist_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::PlaylistUserPermissions>, ServiceError> {
        Ok(self.shares.clone())
    }
    async fn add_item_to_playlist(
        &self,
        playlist_id: Uuid,
        item_ids: &[Uuid],
        position: Option<i32>,
        _user_id: Uuid,
    ) -> Result<(), ServiceError> {
        *self.added.lock().unwrap() = Some((playlist_id, item_ids.to_vec(), position));
        Ok(())
    }
    async fn remove_item_from_playlist(
        &self,
        playlist_id: &str,
        entry_ids: &[String],
    ) -> Result<(), ServiceError> {
        // The manager's `ArgumentException` for an id that is no playlist's.
        if playlist_id != PLAYLIST_ID.to_string() {
            return Err(ServiceError::invalid_input("no playlist"));
        }
        *self.removed.lock().unwrap() = Some((playlist_id.to_owned(), entry_ids.to_vec()));
        Ok(())
    }
    async fn move_item(
        &self,
        playlist_id: &str,
        entry_id: &str,
        new_index: i32,
        _calling_user_id: Uuid,
    ) -> Result<(), ServiceError> {
        *self.moved.lock().unwrap() =
            Some((playlist_id.to_owned(), entry_id.to_owned(), new_index));
        Ok(())
    }
    async fn remove_playlists(&self, _user_id: Uuid) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// A recording [`CollectionManager`] capturing the last mutating call.
#[derive(Default)]
struct RecordingCollections {
    created: Mutex<Option<CollectionCreationOptions>>,
    added: Mutex<Option<(Uuid, Vec<Uuid>)>>,
    removed: Mutex<Option<(Uuid, Vec<Uuid>)>>,
}

#[async_trait]
impl CollectionManager for RecordingCollections {
    async fn create_collection(
        &self,
        options: &CollectionCreationOptions,
    ) -> Result<BaseItemEntity, ServiceError> {
        *self.created.lock().unwrap() = Some(options.clone());
        Ok(item_entity(COLLECTION_ID))
    }
    async fn add_to_collection(
        &self,
        collection_id: Uuid,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        *self.added.lock().unwrap() = Some((collection_id, item_ids.to_vec()));
        Ok(())
    }
    async fn remove_from_collection(
        &self,
        collection_id: Uuid,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        *self.removed.lock().unwrap() = Some((collection_id, item_ids.to_vec()));
        Ok(())
    }
    async fn get_collections_containing_item(
        &self,
        _user: &ferrofin_db::entities::users::UserEntity,
        _item_id: Uuid,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!()
    }
    async fn get_collections_folder(
        &self,
        _create_if_needed: bool,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        unimplemented!()
    }

    async fn resolve_box_set_folders(
        &self,
        _location: &str,
        _folders: &[String],
    ) -> Result<Option<Vec<Uuid>>, ServiceError> {
        unimplemented!()
    }
}

/// Assembles an [`AppState`] over the recording playlist/collection fakes.
fn state(playlists: Arc<RecordingPlaylists>, collections: Arc<RecordingCollections>) -> AppState {
    state_with_dto(playlists, collections, Arc::new(OkDto::default()))
}

/// [`state`] with a caller-held `OkDto`, so a test can read back the
/// `DtoOptions` the handler built.
fn state_with_dto(
    playlists: Arc<RecordingPlaylists>,
    collections: Arc<RecordingCollections>,
    dto: Arc<OkDto>,
) -> AppState {
    state_full(playlists, collections, dto, Arc::new(OkUsers))
}

/// [`state_with_dto`] with the caller's role chosen by the test: [`OkUsers`]
/// reports an ordinary account, `FakeAdminUsers` an administrator.
fn state_full(
    playlists: Arc<RecordingPlaylists>,
    collections: Arc<RecordingCollections>,
    dto: Arc<OkDto>,
    users: Arc<dyn ferrofin_traits::library::UserManager>,
) -> AppState {
    let auth = Arc::new(ok_auth());
    state_authed(playlists, collections, dto, users, (auth.clone(), auth))
}

/// [`state_full`] with the caller's credentials chosen by the test: [`ok_auth`]
/// is the fixed user, `FakeAuthContext` + `ApiKeyAuthService` an API key (no
/// user).
fn state_authed(
    playlists: Arc<RecordingPlaylists>,
    collections: Arc<RecordingCollections>,
    dto: Arc<OkDto>,
    users: Arc<dyn ferrofin_traits::library::UserManager>,
    (context, auth): (Arc<dyn AuthorizationContext>, Arc<dyn AuthService>),
) -> AppState {
    AppState::new(
        Arc::new(ferrofin_api::test_support::FakeLibrary),
        users,
        Arc::new(FakeUserViews),
        Arc::new(FakeUserData),
        Arc::new(FakeMediaSources),
        Arc::new(FakeSessions),
        Arc::new(FakeSystem),
        Arc::new(FakeAppHost),
        Arc::new(FakeConfig),
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        dto,
        context,
        auth,
        Arc::new(ferrofin_api::test_support::FakeQuickConnect),
        playlists,
        collections,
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
                .header("Authorization", "Token abc")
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
#[tokio::test]
async fn create_playlist_from_body_returns_id() {
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let body = serde_json::json!({ "Name": "Roadtrip", "Ids": [ITEM_A.to_string()] });
    let (status, bytes) = send(
        app,
        "POST",
        "/Playlists",
        Body::from(serde_json::to_vec(&body).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result: PlaylistCreationResult = serde_json::from_slice(&bytes).unwrap();
    // The manager's id passes through unchanged.
    assert_eq!(result.id, PLAYLIST_ID.simple().to_string());
    let created = pl.created.lock().unwrap().clone().expect("recorded");
    assert_eq!(created.name.as_deref(), Some("Roadtrip"));
    assert_eq!(created.item_id_list, vec![ITEM_A]);
    // The caller's id is used when neither query nor body names one.
    assert_eq!(created.user_id, USER_ID);
}

/// `Public = createPlaylistRequest?.IsPublic` over C#'s `bool IsPublic = true`
/// (v12.2 PlaylistsController.cs:99, CreatePlaylistDto.cs:44): a body without
/// `IsPublic` creates an open playlist; only the bodiless query-string form
/// leaves it to the manager's `Public ?? false`.
#[tokio::test]
async fn create_playlist_is_public_defaults_per_body() {
    let cases: [(&str, Body, Option<bool>); 4] = [
        (
            "/Playlists",
            Body::from(r#"{"Name":"Roadtrip"}"#),
            Some(true),
        ),
        (
            "/Playlists",
            Body::from(r#"{"Name":"Roadtrip","IsPublic":false}"#),
            Some(false),
        ),
        (
            "/Playlists",
            Body::from(r#"{"Name":"Roadtrip","IsPublic":true}"#),
            Some(true),
        ),
        ("/Playlists?name=Roadtrip", Body::empty(), None),
    ];
    for (uri, body, expected) in cases {
        let pl = Arc::new(RecordingPlaylists::default());
        let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
        let (status, _) = send(app, "POST", uri, body).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        let created = pl.created.lock().unwrap().clone().expect("recorded");
        assert_eq!(created.public, expected, "{uri}: {expected:?}");
    }
}

/// Bodies upstream's model binding refuses before `CreatePlaylist` runs
/// (v12.2 `CreatePlaylistDto`, nullable annotations on): `required string Name`
/// fails deserialization when absent, MVC's implicit `[Required]` refuses a
/// null or blank one, and the non-nullable `bool IsPublic` refuses a null.
/// A query-string `name` does not rescue a body without one. With no body and
/// no `name` either, upstream throws on the null name (500); Ferrofin refuses
/// it the same way (400) rather than create a nameless playlist.
#[tokio::test]
async fn create_playlist_rejects_bodies_upstream_binding_refuses() {
    let cases = [
        ("/Playlists", ""),
        ("/Playlists", r#"{"Ids":[]}"#),
        ("/Playlists?name=Roadtrip", "{}"),
        ("/Playlists", r#"{"Name":null}"#),
        ("/Playlists", r#"{"Name":""}"#),
        ("/Playlists", r#"{"Name":"  "}"#),
        ("/Playlists", r#"{"Name":"Roadtrip","IsPublic":null}"#),
    ];
    for (uri, body) in cases {
        let pl = Arc::new(RecordingPlaylists::default());
        let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
        let (status, _) = send(app, "POST", uri, Body::from(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {body}");
        assert!(pl.created.lock().unwrap().is_none(), "{uri} {body}");
    }
}

/// `Ids` carries `JsonCommaDelimitedCollectionConverterFactory` (v12.4
/// CreatePlaylistDto.cs:23): a string is split on `,`, each piece trimmed and
/// dropped when `GuidConverter` refuses it, and `""` is no ids; an array stays
/// strict, and `null` is MVC's implicit `[Required]` 400 (`IReadOnlyList<Guid>
/// Ids` is non-nullable). Each case was measured on a live Jellyfin 12.4.
#[tokio::test]
async fn create_playlist_ids_bind_a_comma_delimited_string() {
    let (a, b) = (ITEM_A.simple(), ITEM_B);
    for (body, expected) in [
        (
            format!(r#"{{"Name":"Mix","Ids":"{a},{b}"}}"#),
            vec![ITEM_A, ITEM_B],
        ),
        (
            format!(r#"{{"Name":"Mix","Ids":" {a} , not-a-guid,"}}"#),
            vec![ITEM_A],
        ),
        (r#"{"Name":"Mix","Ids":""}"#.to_owned(), vec![]),
    ] {
        let pl = Arc::new(RecordingPlaylists::default());
        let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
        let (status, _) = send(app, "POST", "/Playlists", Body::from(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let created = pl.created.lock().unwrap().clone().expect("recorded");
        assert_eq!(created.item_id_list, expected, "{body}");
    }
    for body in [
        r#"{"Name":"Mix","Ids":null}"#.to_owned(),
        format!(r#"{{"Name":"Mix","Ids":["{a}","not-a-guid"]}}"#),
    ] {
        let pl = Arc::new(RecordingPlaylists::default());
        let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
        let (status, _) = send(app, "POST", "/Playlists", Body::from(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(pl.created.lock().unwrap().is_none(), "{body}");
    }
}

/// `UpdatePlaylistDto.Ids` carries the same converter (v12.4
/// UpdatePlaylistDto.cs:22) but is nullable: `null` leaves the entries alone,
/// while `""` or a string whose every piece is malformed replaces them with
/// none (`UpdatePlaylist` clears `LinkedChildren` whenever `Ids` is not null).
/// Each case was measured on a live Jellyfin 12.4.
#[tokio::test]
async fn update_playlist_ids_bind_a_comma_delimited_string() {
    let uri = format!("/Playlists/{PLAYLIST_ID}");
    for (body, expected) in [
        (format!(r#"{{"Ids":"{ITEM_B}"}}"#), Some(vec![ITEM_B])),
        (r#"{"Ids":""}"#.to_owned(), Some(vec![])),
        (r#"{"Ids":"zzz"}"#.to_owned(), Some(vec![])),
        (r#"{"Ids":null}"#.to_owned(), None),
    ] {
        let pl = Arc::new(RecordingPlaylists::default());
        let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
        let (status, bytes) = send(app, "POST", &uri, Body::from(body.clone())).await;
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}: {text}");
        let updated = pl.updated.lock().unwrap().clone().expect("recorded");
        assert_eq!(updated.ids, expected, "{body}");
    }
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let (status, _) = send(app, "POST", &uri, Body::from(r#"{"Ids":["zzz"]}"#)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(pl.updated.lock().unwrap().is_none());
}

/// A `Users` entry binds through upstream's `PlaylistUserPermissions(Guid
/// userId, bool canEdit = false)` constructor on create and update alike: a
/// missing `CanEdit` is `false`, a missing or null `UserId` the empty GUID,
/// and a null `CanEdit` is a 400. Measured on a live Jellyfin 12.2.
#[tokio::test]
async fn playlist_users_entries_bind_through_the_constructor_defaults() {
    use ferrofin_model::entities_media::PlaylistUserPermissions as Share;
    let users = format!(
        r#"[{{"UserId":"{}"}},{{"CanEdit":true}},{{}},{{"UserId":null,"CanEdit":true}}]"#,
        USER_ID.simple()
    );
    let expected = vec![
        Share::new(USER_ID, false),
        Share::new(Uuid::nil(), true),
        Share::new(Uuid::nil(), false),
        Share::new(Uuid::nil(), true),
    ];

    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let body = format!(r#"{{"Name":"Roadtrip","Users":{users}}}"#);
    let (status, _) = send(app, "POST", "/Playlists", Body::from(body)).await;
    assert_eq!(status, StatusCode::OK);
    let created = pl.created.lock().unwrap().clone().expect("recorded");
    assert_eq!(created.users, expected);

    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let uri = format!("/Playlists/{PLAYLIST_ID}");
    let body = format!(r#"{{"Users":{users}}}"#);
    let (status, _) = send(app, "POST", &uri, Body::from(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let updated = pl.updated.lock().unwrap().clone().expect("recorded");
    assert_eq!(updated.users, Some(expected));

    for (uri, body) in [
        (
            "/Playlists".to_owned(),
            r#"{"Name":"Roadtrip","Users":[{"CanEdit":null}]}"#,
        ),
        (uri, r#"{"Users":[{"CanEdit":null}]}"#),
    ] {
        let pl = Arc::new(RecordingPlaylists::default());
        let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
        let (status, _) = send(app, "POST", &uri, Body::from(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {body}");
        assert!(pl.created.lock().unwrap().is_none(), "{uri} {body}");
        assert!(pl.updated.lock().unwrap().is_none(), "{uri} {body}");
    }
}

#[tokio::test]
async fn get_playlist_returns_item_ids() {
    let app = state(
        Arc::new(RecordingPlaylists::default()),
        Arc::new(RecordingCollections::default()),
    );
    let (status, bytes) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let dto: PlaylistDto = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(dto.item_ids, vec![ITEM_A, ITEM_B]);
    assert!(dto.shares.is_empty(), "{:?}", dto.shares);
}

#[tokio::test]
async fn get_missing_playlist_is_404() {
    let app = state(
        Arc::new(RecordingPlaylists::default()),
        Arc::new(RecordingCollections::default()),
    );
    let missing = Uuid::from_u128(0xDEAD);
    let (status, body) = send(app, "GET", &format!("/Playlists/{missing}"), Body::empty()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, br#""Playlist not found""#);
}

#[tokio::test]
async fn playlist_items_projects_the_fields_the_client_asked_for() {
    // C# builds the options from the REQUEST:
    //   var dtoOptions = new DtoOptions { Fields = fields }
    //       .AddAdditionalDtoOptions(enableImages, enableUserData, …);
    // Ferrofin hardcoded `DtoOptions::default()` — every field, always — and the
    // query struct did not even accept `fields`. A 50-item playlist came back as
    // 542 KB / 52 keys per item where the same items through `/Items` are 45 KB /
    // 20, and it cost 9.6 ms of CPU against 1.6 ms.
    let dto = Arc::new(OkDto::default());
    let app = state_with_dto(
        Arc::new(RecordingPlaylists::default()),
        Arc::new(RecordingCollections::default()),
        dto.clone(),
    );
    let (status, _) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Items?fields=Path"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let seen = dto.seen_fields.lock().expect("seen_fields mutex").clone();
    let fields = seen.first().expect("the projection ran");
    assert!(
        fields.contains(&ferrofin_model::querying::ItemFields::Path),
        "the client asked for Path and it must reach the projection: {fields:?}"
    );
    // The point of honouring `fields` is that it BOUNDS the projection. A
    // hardcoded default would carry the whole ItemFields set here.
    assert!(
        fields.len() < 10,
        "asking for one field must not project everything — got {} fields: {fields:?}",
        fields.len()
    );
    // `GetManageableItems()` → `ResolveLinkedChildren`: the members are
    // projected as linked children, loaded with every field.
    assert!(
        dto.linked_children
            .load(std::sync::atomic::Ordering::SeqCst)
    );
}

#[tokio::test]
async fn get_playlist_items_pages_and_tags_entry_id() {
    let app = state(
        Arc::new(RecordingPlaylists::default()),
        Arc::new(RecordingCollections::default()),
    );
    let (status, bytes) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Items?limit=1"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result: QueryResult<BaseItemDto> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result.total_record_count, 2);
    assert_eq!(result.items.len(), 1);
    // `ItemId?.ToString("N")` (v12.2 PlaylistsController.cs:559): 32 lower-case
    // hex digits, whatever case the row's stored id has.
    assert_eq!(
        result.items[0].playlist_item_id.as_deref(),
        Some(ITEM_A.simple().to_string().as_str())
    );
}

/// `GetPlaylistItems` pages with LINQ: `Skip(startIndex)` skips nothing for a
/// negative index, `Take(limit)` takes nothing for a negative limit, and the
/// total is counted before either. `StartIndex` echoes the request.
#[rstest::rstest]
#[case::negative_limit("limit=-1", &[], 0)]
#[case::zero_limit("limit=0", &[], 0)]
#[case::negative_start("startIndex=-1", &[ITEM_A, ITEM_B], -1)]
#[case::negative_start_with_limit("startIndex=-1&limit=1", &[ITEM_A], -1)]
#[case::limit_past_the_end("startIndex=1&limit=5", &[ITEM_B], 1)]
#[case::start_past_the_end("startIndex=5", &[], 5)]
#[case::start_with_negative_limit("startIndex=1&limit=-3", &[], 1)]
#[tokio::test]
async fn get_playlist_items_pages_as_skip_and_take(
    #[case] paging: &str,
    #[case] expected: &[Uuid],
    #[case] start_index: i32,
) {
    let app = state(
        Arc::new(RecordingPlaylists::default()),
        Arc::new(RecordingCollections::default()),
    );
    let (status, bytes) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Items?{paging}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result: QueryResult<BaseItemDto> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result.total_record_count, 2);
    assert_eq!(result.start_index, start_index);
    let ids: Vec<Uuid> = result.items.iter().map(|dto| dto.id).collect();
    assert_eq!(ids, expected);
}

/// `GET /Playlists/{id}/Items?userId=` is `RequestHelpers.GetUserId`: a
/// non-administrator naming another user is `403`, or the member filter
/// would run as whoever they named.
#[tokio::test]
async fn playlist_items_for_another_user_as_non_admin_is_forbidden() {
    let other = Uuid::from_u128(0x0999);
    let app = state(
        Arc::new(RecordingPlaylists::default()),
        Arc::new(RecordingCollections::default()),
    );
    let (status, _) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Items?userId={other}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn add_items_to_playlist_records_call() {
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Items?ids={ITEM_A},{ITEM_B}&position=2"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (pid, ids, pos) = pl.added.lock().unwrap().clone().expect("recorded");
    assert_eq!(pid, PLAYLIST_ID);
    assert_eq!(ids, vec![ITEM_A, ITEM_B]);
    assert_eq!(pos, Some(2));
}

#[tokio::test]
async fn remove_items_from_playlist_records_call() {
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app,
        "DELETE",
        &format!("/Playlists/{PLAYLIST_ID}/Items?entryIds={ITEM_A}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (pid, entries) = pl.removed.lock().unwrap().clone().expect("recorded");
    assert_eq!(pid, PLAYLIST_ID.to_string());
    assert_eq!(entries, vec![ITEM_A.to_string()]);
}

/// An API key skips the access gate, so the manager is what refuses an id
/// that is no playlist's — and `RemoveItemFromPlaylist` answers that with a
/// bare `NotFound()`, never the `400` its exception would otherwise be.
#[tokio::test]
async fn an_api_key_removing_from_a_non_playlist_is_not_found() {
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state_authed(
        pl.clone(),
        Arc::new(RecordingCollections::default()),
        Arc::new(OkDto::default()),
        Arc::new(OkUsers),
        (
            Arc::new(ferrofin_api::test_support::FakeAuthContext),
            Arc::new(ferrofin_api::test_support::ApiKeyAuthService),
        ),
    );
    let (status, body) = send(
        app,
        "DELETE",
        &format!("/Playlists/{ITEM_A}/Items?entryIds={ITEM_A}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The parameterless `NotFound()`'s ProblemDetails, not the gate's message.
    let document: serde_json::Value = serde_json::from_slice(&body).expect("problem details");
    assert_eq!(document["title"], "Not Found");
    assert!(pl.removed.lock().unwrap().is_none());
}

#[tokio::test]
async fn move_item_records_call() {
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Items/{ITEM_A}/Move/3"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (pid, entry, idx) = pl.moved.lock().unwrap().clone().expect("recorded");
    assert_eq!(pid, PLAYLIST_ID.to_string());
    assert_eq!(entry, ITEM_A.to_string());
    assert_eq!(idx, 3);
}

/// `{newIndex}` binds as ASP.NET binds an `int` route value: `0x3` is 3, and a
/// word is the binder's 400 before the manager is called (gl-1664).
#[tokio::test]
async fn move_item_binds_its_index_as_the_query_binder() {
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app.clone(),
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Items/{ITEM_A}/Move/0x3"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(pl.moved.lock().unwrap().clone().expect("recorded").2, 3);
    *pl.moved.lock().unwrap() = None;
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Items/{ITEM_A}/Move/third"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(pl.moved.lock().unwrap().is_none());
}

/// `MoveItem` binds `playlistId` as a string and parses it with `Guid.Parse`
/// (then `new Guid` in `MoveItemAsync`): the P and padded spellings move the
/// item, and `urn:uuid:`, which .NET has no format for, is refused.
#[tokio::test]
async fn move_item_parses_the_playlist_id_like_guid_parse() {
    for (spelling, moves) in [
        (format!("%28{PLAYLIST_ID}%29"), true),
        (format!("%20{PLAYLIST_ID}%20"), true),
        (format!("urn%3Auuid%3A{PLAYLIST_ID}"), false),
    ] {
        let pl = Arc::new(RecordingPlaylists::default());
        let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
        let uri = format!("/Playlists/{spelling}/Items/{ITEM_A}/Move/3");
        let (status, _) = send(app, "POST", &uri, Body::empty()).await;
        let moved = pl.moved.lock().unwrap().clone().map(|(pid, _, _)| pid);
        if moves {
            assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
            assert_eq!(moved, Some(PLAYLIST_ID.to_string()), "{uri}");
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(moved, None, "{uri}");
        }
    }
}

#[tokio::test]
async fn get_playlist_users_returns_empty_shares() {
    let app = state(
        Arc::new(RecordingPlaylists::default()),
        Arc::new(RecordingCollections::default()),
    );
    let (status, bytes) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Users"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let shares: Vec<ferrofin_model::entities_media::PlaylistUserPermissions> =
        serde_json::from_slice(&bytes).unwrap();
    assert!(shares.is_empty(), "{shares:?}");
}

#[tokio::test]
async fn get_playlist_user_self_is_owner_equivalent() {
    let app = state(
        Arc::new(RecordingPlaylists::default()),
        Arc::new(RecordingCollections::default()),
    );
    let (status, bytes) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Users/{USER_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let perm: ferrofin_model::entities_media::PlaylistUserPermissions =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(perm.user_id, USER_ID);
    assert!(perm.can_edit);
}
/// A [`RecordingPlaylists`] whose access probe reports the given level/flag.
fn playlists_with_access(level: PlaylistAccessLevel, open_access: bool) -> Arc<RecordingPlaylists> {
    Arc::new(RecordingPlaylists {
        access: PlaylistAccess { level, open_access },
        ..RecordingPlaylists::default()
    })
}

#[tokio::test]
async fn playlist_edit_routes_forbidden_for_read_access() {
    // A read-only caller (non-edit share / open-access) must get 403 from every
    // edit action — update, add items, remove items, move.
    let pl = playlists_with_access(PlaylistAccessLevel::Read, false);
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let cases = [
        (
            "POST",
            format!("/Playlists/{PLAYLIST_ID}"),
            Body::from("{}"),
        ),
        (
            "POST",
            format!("/Playlists/{PLAYLIST_ID}/Items?ids={ITEM_A}"),
            Body::empty(),
        ),
        (
            "DELETE",
            format!("/Playlists/{PLAYLIST_ID}/Items?entryIds={ITEM_A}"),
            Body::empty(),
        ),
        (
            "POST",
            format!("/Playlists/{PLAYLIST_ID}/Items/{ITEM_A}/Move/0"),
            Body::empty(),
        ),
    ];
    for (method, uri, body) in cases {
        let (status, _) = send(app.clone(), method, &uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
    }
    // Nothing was recorded: the gate fired before the manager call.
    assert!(pl.added.lock().unwrap().is_none());
    assert!(pl.removed.lock().unwrap().is_none());
    assert!(pl.moved.lock().unwrap().is_none());
}

#[tokio::test]
async fn playlist_users_routes_are_owner_only() {
    // Even a CanEdit share is not enough for share management (C# owner-only).
    let pl = playlists_with_access(PlaylistAccessLevel::CanEdit, false);
    let app = state(pl, Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app.clone(),
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Users"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Users/{USER_ID}"),
        Body::from("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// gl-1674: `UpdatePlaylistUser` binds its body
/// `[FromBody(EmptyBodyBehavior = EmptyBodyBehavior.Allow), Required]`, so an
/// empty body whatever the content type, or `null` with a JSON one, binds null,
/// and `[Required]` refuses it before the action runs: a 400 keyed `""`, ahead
/// of the playlist's 404 and the owner check's 403, and no share written.
/// Measured on Jellyfin 12.4.0.
#[rstest::rstest]
#[case::empty(PlaylistAccessLevel::Owner, PLAYLIST_ID, "", Some("application/json"))]
#[case::null(
    PlaylistAccessLevel::Owner,
    PLAYLIST_ID,
    "null",
    Some("application/json")
)]
#[case::no_content_type(PlaylistAccessLevel::Owner, PLAYLIST_ID, "", None)]
#[case::text_plain(PlaylistAccessLevel::Owner, PLAYLIST_ID, "", Some("text/plain"))]
#[case::not_the_owner(
    PlaylistAccessLevel::CanEdit,
    PLAYLIST_ID,
    "",
    Some("application/json")
)]
#[case::unknown_playlist(
    PlaylistAccessLevel::Owner,
    Uuid::from_u128(0xDEAD),
    "null",
    Some("application/json")
)]
#[tokio::test]
async fn a_share_update_without_a_body_is_the_required_400(
    #[case] level: PlaylistAccessLevel,
    #[case] playlist: Uuid,
    #[case] body: &'static str,
    #[case] content_type: Option<&str>,
) {
    let pl = playlists_with_access(level, false);
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("/Playlists/{playlist}/Users/{USER_ID}"))
        .header("Authorization", "Token abc");
    if let Some(content_type) = content_type {
        request = request.header("Content-Type", content_type);
    }
    let response = create_router(app)
        .oneshot(request.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let document: serde_json::Value = serde_json::from_slice(&bytes).expect("a problem document");
    assert_eq!(
        document["errors"],
        serde_json::json!({ "": ["The updatePlaylistUserRequest field is required."] })
    );
    assert!(pl.shared.lock().unwrap().is_none());
}

/// A present body writes the share: `{}` binds a null `CanEdit`
/// (`request.CanEdit ?? false` upstream). Both 204 on Jellyfin 12.4.0.
#[rstest::rstest]
#[case::empty_object("{}", None)]
#[case::can_edit(r#"{"CanEdit":true}"#, Some(true))]
#[tokio::test]
async fn a_share_update_with_a_body_writes_the_share(
    #[case] body: &'static str,
    #[case] can_edit: Option<bool>,
) {
    let pl = playlists_with_access(PlaylistAccessLevel::Owner, false);
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Users/{USER_ID}"),
        Body::from(body),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let shared = pl.shared.lock().unwrap().clone().expect("a share written");
    assert_eq!(
        (shared.id, shared.user_id, shared.can_edit),
        (PLAYLIST_ID, USER_ID, can_edit)
    );
}

/// `null` is something to read: with no JSON content type no formatter takes
/// it, so it is the 415, not the `[Required]` 400 (Jellyfin 12.4.0 too).
#[tokio::test]
async fn a_share_update_with_null_as_text_is_unsupported() {
    let pl = playlists_with_access(PlaylistAccessLevel::Owner, false);
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let response = create_router(app)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/Playlists/{PLAYLIST_ID}/Users/{USER_ID}"))
                .header("Authorization", "Token abc")
                .header("Content-Type", "text/plain")
                .body(Body::from("null"))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(pl.shared.lock().unwrap().is_none());
}

#[tokio::test]
async fn remove_user_share_missing_is_not_found() {
    // Owner deleting a share that doesn't exist → the C# 404 branch.
    let pl = playlists_with_access(PlaylistAccessLevel::Owner, false);
    let app = state(pl, Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app,
        "DELETE",
        &format!("/Playlists/{PLAYLIST_ID}/Users/{USER_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn get_playlist_user_owner_quirk_returns_caller_permission() {
    // The C# owner early-return reports the *caller's* permission even when the
    // route names a different user.
    let pl = playlists_with_access(PlaylistAccessLevel::Owner, false);
    let app = state(pl, Arc::new(RecordingCollections::default()));
    let other = Uuid::from_u128(0xDEAD);
    let (status, bytes) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Users/{other}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let perm: ferrofin_model::entities_media::PlaylistUserPermissions =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        perm.user_id, USER_ID,
        "the caller, not the asked-about user"
    );
    assert!(perm.can_edit);
}

#[tokio::test]
async fn get_playlist_user_unrelated_caller_is_forbidden() {
    // A read-only caller with no CanEdit share asking about a third user → 403.
    let pl = playlists_with_access(PlaylistAccessLevel::Read, false);
    let app = state(pl, Arc::new(RecordingCollections::default()));
    let other = Uuid::from_u128(0xBEEF);
    let (status, _) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}/Users/{other}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn get_playlist_reports_open_access() {
    let pl = playlists_with_access(PlaylistAccessLevel::Read, true);
    let app = state(pl, Arc::new(RecordingCollections::default()));
    let (status, bytes) = send(
        app,
        "GET",
        &format!("/Playlists/{PLAYLIST_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let dto: PlaylistDto = serde_json::from_slice(&bytes).unwrap();
    assert!(dto.open_access, "the DTO carries the real OpenAccess flag");
}

/// `POST /Playlists` runs C# `RequestHelpers.GetUserId` on the `userId` it takes
/// from the query (or the body): the resolved id becomes the new playlist's
/// **owner**, so a non-administrator naming another user is refused.
#[tokio::test]
async fn create_playlist_cross_user_as_non_admin_is_forbidden() {
    let other = Uuid::from_u128(0x0999);
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let body = serde_json::json!({ "Name": "Roadtrip", "Ids": [ITEM_A.to_string()] });
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists?userId={other}"),
        Body::from(serde_json::to_vec(&body).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(pl.created.lock().unwrap().is_none());
}

/// The body's `UserId` is the same parameter by another route and gets the same
/// gate — C# folds it into `userId` *before* calling `GetUserId`.
#[tokio::test]
async fn create_playlist_cross_user_in_body_as_non_admin_is_forbidden() {
    let other = Uuid::from_u128(0x0999);
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let body = serde_json::json!({ "Name": "Roadtrip", "UserId": other.to_string() });
    let (status, _) = send(
        app,
        "POST",
        "/Playlists",
        Body::from(serde_json::to_vec(&body).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(pl.created.lock().unwrap().is_none());
}

/// An administrator may still create a playlist owned by another user.
#[tokio::test]
async fn create_playlist_cross_user_as_admin_is_allowed() {
    let other = Uuid::from_u128(0x0999);
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state_full(
        pl.clone(),
        Arc::new(RecordingCollections::default()),
        Arc::new(OkDto::default()),
        Arc::new(ferrofin_api::test_support::FakeAdminUsers),
    );
    let body = serde_json::json!({ "Name": "Roadtrip", "Ids": [ITEM_A.to_string()] });
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists?userId={other}"),
        Body::from(serde_json::to_vec(&body).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        pl.created
            .lock()
            .unwrap()
            .clone()
            .expect("recorded")
            .user_id,
        other
    );
}

/// ...and a non-administrator naming their own id still creates their playlist.
#[tokio::test]
async fn create_playlist_self_as_non_admin_is_allowed() {
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let body = serde_json::json!({ "Name": "Roadtrip", "Ids": [ITEM_A.to_string()] });
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists?userId={USER_ID}"),
        Body::from(serde_json::to_vec(&body).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        pl.created
            .lock()
            .unwrap()
            .clone()
            .expect("recorded")
            .user_id,
        USER_ID
    );
}

/// `POST /Playlists/{id}/Items` makes its edit-permission check against the
/// resolved `userId`, so an ungated one let a caller borrow another user's
/// share. Refused for a non-administrator.
#[tokio::test]
async fn add_items_cross_user_as_non_admin_is_forbidden() {
    let other = Uuid::from_u128(0x0999);
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Items?ids={ITEM_A}&userId={other}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(pl.added.lock().unwrap().is_none());
}

/// An administrator may still act on another user's behalf.
#[tokio::test]
async fn add_items_cross_user_as_admin_is_allowed() {
    let other = Uuid::from_u128(0x0999);
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state_full(
        pl.clone(),
        Arc::new(RecordingCollections::default()),
        Arc::new(OkDto::default()),
        Arc::new(ferrofin_api::test_support::FakeAdminUsers),
    );
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Items?ids={ITEM_A}&userId={other}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(pl.added.lock().unwrap().is_some());
}

/// ...and a non-administrator naming their own id is unaffected.
#[tokio::test]
async fn add_items_self_as_non_admin_is_allowed() {
    let pl = Arc::new(RecordingPlaylists::default());
    let app = state(pl.clone(), Arc::new(RecordingCollections::default()));
    let (status, _) = send(
        app,
        "POST",
        &format!("/Playlists/{PLAYLIST_ID}/Items?ids={ITEM_A}&userId={USER_ID}"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(pl.added.lock().unwrap().is_some());
}
