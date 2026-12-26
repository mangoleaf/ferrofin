//! Streaming/playback handler tests: bitrate-test, live-stream open/close, and
//! item download.
//!
//! Each test drives one real handler through `tower::ServiceExt::oneshot` with
//! stub `ferrofin-traits` impls that authenticate and return canned data. The
//! download route serves a real temp file so the `ServeFile` path is exercised
//! end to end.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeAppHost, FakeCollections, FakeConfig, FakeMusic, FakePlaylists, FakeProviders,
    FakeQuickConnect, FakeSearch, FakeSessions, FakeSimilarItems, FakeSystem, FakeTvSeries,
    FakeUserData, FakeUserViews, FixedAuth, fake_user_entity, minimal_base_item,
};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::dto::{MediaSourceInfo, MediaSourceType};
use ferrofin_model::entities_media::{MediaAttachment, MediaStream};
use ferrofin_model::media_info::{LiveStreamRequest, MediaProtocol};
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, MediaSourceManager, UserManager};
use ferrofin_traits::options::{DeleteOptions, InternalItemsQuery, InternalPeopleQuery};
use ferrofin_traits::persistence::ItemWithCounts;
use tower::ServiceExt;
use uuid::Uuid;

const USER_ID: Uuid = Uuid::from_u128(0x00A1_0000);
const ITEM_ID: Uuid = Uuid::from_u128(0x00A1_0001);

/// A minimal authenticated user for the stubs.
fn user() -> UserEntity {
    UserEntity {
        password: Some("hashed".to_owned()),
        ..fake_user_entity(USER_ID, "alice")
    }
}

/// An `AuthService`/`AuthorizationContext` that authenticates as [`USER_ID`].
fn ok_auth() -> FixedAuth {
    FixedAuth::signed_in(user())
}

/// A [`UserManager`] resolving the fixed authenticated user.
struct OkUsers(ferrofin_model::users::UserPolicy);

#[async_trait]
impl UserManager for OkUsers {
    async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        Ok((id == USER_ID).then(user))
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
        _user: &UserEntity,
        _server_id: Option<String>,
    ) -> Result<ferrofin_model::dto::UserDto, ServiceError> {
        Ok(ferrofin_model::dto::UserDto {
            policy: Some(self.0.clone()),
            ..Default::default()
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

/// A [`MediaSourceManager`] that serves a static source for a temp file, and
/// records live-stream open/close so the round-trip is observable.
struct StreamSources {
    /// The on-disk path the static source points at.
    path: String,
    /// Ids passed to `open_live_stream`/`close_live_stream`, for assertions.
    opened: Arc<Mutex<Vec<String>>>,
    closed: Arc<Mutex<Vec<String>>>,
}

fn static_source(path: &str) -> MediaSourceInfo {
    MediaSourceInfo {
        id: Some(ITEM_ID.to_string()),
        path: Some(path.to_owned()),
        protocol: MediaProtocol::File,
        type_: MediaSourceType::Default,
        supports_direct_play: true,
        supports_direct_stream: true,
        ..Default::default()
    }
}

#[async_trait]
impl MediaSourceManager for StreamSources {
    async fn get_media_streams(&self, _item_id: Uuid) -> Result<Vec<MediaStream>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_media_attachments(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<MediaAttachment>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_playback_media_sources(
        &self,
        _item_id: Uuid,
        _user_id: Uuid,
        _allow_media_probe: bool,
        _enable_path_substitution: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        Ok(vec![static_source(&self.path)])
    }
    async fn get_static_media_sources(
        &self,
        _item_id: Uuid,
        _enable_path_substitution: bool,
        _user_id: Option<Uuid>,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        Ok(vec![static_source(&self.path)])
    }
    async fn open_live_stream(
        &self,
        request: &LiveStreamRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        let live_id = "live-123".to_owned();
        self.opened
            .lock()
            .unwrap()
            .push(request.item_id.to_string());
        let mut source = static_source(&self.path);
        source.live_stream_id = Some(live_id);
        source.requires_closing = true;
        Ok(source)
    }
    async fn get_live_stream(&self, _id: &str) -> Result<MediaSourceInfo, ServiceError> {
        unimplemented!()
    }
    async fn close_live_stream(&self, id: &str) -> Result<(), ServiceError> {
        self.closed.lock().unwrap().push(id.to_owned());
        Ok(())
    }
}

/// A [`LibraryManager`] that resolves [`ITEM_ID`].
struct StreamLibrary(String);

#[async_trait]
impl LibraryManager for StreamLibrary {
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
        Ok((id == ITEM_ID).then(|| {
            let mut item = minimal_base_item(ITEM_ID, "A Movie", "Movie");
            item.path = Some(self.0.clone());
            item
        }))
    }
    async fn query_items(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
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
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_studios(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_artists(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_music_genres(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!()
    }
    async fn get_album_artists(
        &self,
        _q: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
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
        _stream_type: ferrofin_model::entities::MediaStreamType,
        _q: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!()
    }
    async fn queue_library_scan(&self) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// The wired [`AppState`] plus the call-recording handles the tests assert on.
struct Harness {
    /// The assembled application state to build a router from.
    app: AppState,
    /// Item ids passed to `open_live_stream`.
    opened: Arc<Mutex<Vec<String>>>,
    /// Ids passed to `close_live_stream`.
    closed: Arc<Mutex<Vec<String>>>,
}

/// A DTO fake exposing an explicit file-eligibility answer, independently of
/// the authenticated user's flag. The default can_download seam projects it.
struct DownloadDto(bool);

#[async_trait]
impl ferrofin_traits::dto::DtoService for DownloadDto {
    async fn get_base_item_dto(
        &self,
        _item: &BaseItemEntity,
        _options: &ferrofin_traits::options::DtoOptions,
        _user: Option<&UserEntity>,
        _owner: Option<Uuid>,
    ) -> Result<ferrofin_model::dto::BaseItemDto, ServiceError> {
        Ok(ferrofin_model::dto::BaseItemDto {
            can_download: Some(self.0),
            ..Default::default()
        })
    }
    async fn get_base_item_dtos(
        &self,
        _items: &[BaseItemEntity],
        _options: &ferrofin_traits::options::DtoOptions,
        _user: Option<&UserEntity>,
        _owner: Option<Uuid>,
        _skip: bool,
    ) -> Result<Vec<ferrofin_model::dto::BaseItemDto>, ServiceError> {
        unimplemented!()
    }
    async fn can_delete(
        &self,
        _item: &BaseItemEntity,
        _user: &UserEntity,
    ) -> Result<bool, ServiceError> {
        Ok(false)
    }
}

/// Builds a [`Harness`] serving `path` for streams.
fn state(path: &str) -> Harness {
    state_with_policy(
        path,
        ferrofin_model::users::UserPolicy {
            enable_content_downloading: true,
            ..Default::default()
        },
    )
}

fn state_with_policy(path: &str, policy: ferrofin_model::users::UserPolicy) -> Harness {
    state_with_download(path, path, true, policy)
}

fn state_with_download(
    path: &str,
    item_path: &str,
    downloadable: bool,
    policy: ferrofin_model::users::UserPolicy,
) -> Harness {
    let opened = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(Mutex::new(Vec::new()));
    let sources = StreamSources {
        path: path.to_owned(),
        opened: opened.clone(),
        closed: closed.clone(),
    };
    let app = AppState::new(
        Arc::new(StreamLibrary(item_path.to_owned())),
        Arc::new(OkUsers(policy)),
        Arc::new(FakeUserViews),
        Arc::new(FakeUserData),
        Arc::new(sources),
        Arc::new(FakeSessions),
        Arc::new(FakeSystem),
        Arc::new(FakeAppHost),
        Arc::new(FakeConfig),
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(DownloadDto(downloadable)),
        Arc::new(ok_auth()),
        Arc::new(ok_auth()),
        Arc::new(FakeQuickConnect),
        Arc::new(FakePlaylists),
        Arc::new(FakeCollections),
        Arc::new(FakeTvSeries),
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
    );
    Harness {
        app,
        opened,
        closed,
    }
}

/// An RAII temp media file: writes known contents under the system temp dir and
/// removes the file on drop. Its `path` is served by the stub media source.
struct TempMedia {
    path: String,
}

impl TempMedia {
    fn new() -> Self {
        let mut path = std::env::temp_dir();
        // A unique name per invocation so parallel tests don't collide.
        path.push(format!("ferrofin-streaming-{}-movie.mkv", Uuid::new_v4()));
        std::fs::write(&path, b"hello-ferrofin-media").expect("write temp media");
        Self {
            path: path.to_string_lossy().into_owned(),
        }
    }
}

impl Drop for TempMedia {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Writes a temp file with known contents and returns its RAII guard + path.
fn temp_media() -> (TempMedia, String) {
    let media = TempMedia::new();
    let path = media.path.clone();
    (media, path)
}

fn authed(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", "Bearer token")
        .body(Body::empty())
        .expect("request")
}

#[tokio::test]
async fn download_sets_content_disposition() {
    let (_dir, path) = temp_media();
    let app = state(&path).app;
    let router = create_router(app);
    let resp = router
        .oneshot(authed("GET", &format!("/Items/{ITEM_ID}/Download")))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    let cd = resp
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    // Both forms ASP.NET's FileResult emits (Jellyfin parity): the token-safe name
    // (unquoted — it is a plain HTTP token) and the RFC 5987 `filename*`.
    let name = std::path::Path::new(&path)
        .file_name()
        .and_then(|n| n.to_str())
        .expect("file name");
    assert_eq!(
        cd,
        format!("attachment; filename={name}; filename*=UTF-8''{name}"),
        "got: {cd}"
    );
}

#[tokio::test]
async fn download_requires_item_eligibility_and_serves_the_requested_version() {
    let (_dir, primary) = temp_media();
    let policy = ferrofin_model::users::UserPolicy {
        enable_content_downloading: true,
        ..Default::default()
    };
    let denied = state_with_download(&primary, &primary, false, policy.clone()).app;
    let response = create_router(denied)
        .oneshot(authed("GET", &format!("/Items/{ITEM_ID}/Download")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let alternate = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(alternate.path(), b"requested alternate version").unwrap();
    let app = state_with_download(&primary, alternate.path().to_str().unwrap(), true, policy).app;
    let response = create_router(app)
        .oneshot(authed("GET", &format!("/Items/{ITEM_ID}/Download")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), b"requested alternate version");
}

#[tokio::test]
async fn download_permission_is_enforced_before_serving_files() {
    let (_dir, path) = temp_media();
    for method in ["GET", "HEAD"] {
        let app = state_with_policy(
            &path,
            ferrofin_model::users::UserPolicy {
                enable_content_downloading: false,
                ..Default::default()
            },
        )
        .app;
        let mut request = authed(method, &format!("/Items/{ITEM_ID}/Download"));
        request
            .headers_mut()
            .insert("Range", "bytes=0-4".parse().unwrap());
        let response = create_router(app).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!response.headers().contains_key("content-disposition"));
        assert!(!response.headers().contains_key("content-range"));
    }
}

#[tokio::test]
async fn administrator_download_still_honors_the_item_permission() {
    let (_dir, path) = temp_media();
    let app = state_with_policy(
        &path,
        ferrofin_model::users::UserPolicy {
            is_administrator: true,
            enable_content_downloading: false,
            ..Default::default()
        },
    )
    .app;
    let response = create_router(app)
        .oneshot(authed("GET", &format!("/Items/{ITEM_ID}/Download")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key("content-disposition"));
}

/// `GetDownload` and `GetFile` answer `PhysicalFile(filePath,
/// MimeTypes.GetMimeType(filePath), …)`, `filePath` a link's final target
/// (`FileSystemHelper.ResolveLinkTarget`): the ported table's type, not the one
/// `ServeFile` guesses (`audio/aiff`), on a whole file, a range and a link.
#[cfg(unix)]
#[rstest::rstest]
#[case::download("Download")]
#[case::file("File")]
#[tokio::test]
async fn download_and_file_are_typed_by_the_mime_types_table(#[case] route: &str) {
    let dir = tempfile::tempdir().unwrap();
    let tone = dir.path().join("tone.aiff");
    std::fs::write(&tone, b"FORM-aiff").unwrap();
    // A chain: linked.mkv -> hop.mkv -> tone.aiff, typed by its final target.
    let hop = dir.path().join("hop.mkv");
    std::os::unix::fs::symlink(&tone, &hop).unwrap();
    let link = dir.path().join("linked.mkv");
    std::os::unix::fs::symlink(&hop, &link).unwrap();
    for (path, range) in [(&tone, None), (&tone, Some("bytes=0-3")), (&link, None)] {
        let mut request = authed("GET", &format!("/Items/{ITEM_ID}/{route}"));
        if let Some(range) = range {
            request
                .headers_mut()
                .insert("Range", range.parse().unwrap());
        }
        let response = create_router(state(path.to_str().unwrap()).app)
            .oneshot(request)
            .await
            .unwrap();
        assert!(response.status().is_success(), "{path:?} {range:?}");
        assert_eq!(
            response.headers()["content-type"],
            "audio/x-aiff",
            "{path:?} {range:?}"
        );
        // The download keeps the item's own name: Path.GetFileName(item.Path).
        if route == "Download" && path == &link {
            let disposition = response.headers()["content-disposition"].to_str().unwrap();
            assert!(
                disposition.contains("filename=linked.mkv;"),
                "{disposition}"
            );
        }
    }
}

/// A directory, a link to one and a dangling link are `PhysicalFile`'s
/// `FileNotFoundException`, a 404 (`ServeFile` would open the directory).
#[cfg(unix)]
#[rstest::rstest]
#[case::download("Download")]
#[case::file("File")]
#[tokio::test]
async fn download_and_file_of_a_directory_or_a_dangling_link_are_404(#[case] route: &str) {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Rip (2020)");
    std::fs::create_dir(&folder).unwrap();
    let folder_link = dir.path().join("rip-link");
    std::os::unix::fs::symlink(&folder, &folder_link).unwrap();
    let dangling = dir.path().join("gone.mkv");
    std::os::unix::fs::symlink(dir.path().join("missing.mkv"), &dangling).unwrap();
    for path in [&folder, &folder_link, &dangling] {
        let response = create_router(state(path.to_str().unwrap()).app)
            .oneshot(authed("GET", &format!("/Items/{ITEM_ID}/{route}")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path:?}");
        assert!(!response.headers().contains_key("content-disposition"));
        // The body never carries the on-disk path.
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("Rip (2020)"));
    }
}

/// An item with an empty path is `MimeTypes.GetMimeType`'s
/// `ArgumentException` in `GetFile` and `GetDownload`: a 400, not a 404.
#[rstest::rstest]
#[case::download("Download")]
#[case::file("File")]
#[tokio::test]
async fn download_and_file_of_an_item_without_a_path_are_400(#[case] route: &str) {
    let response = create_router(state("").app)
        .oneshot(authed("GET", &format!("/Items/{ITEM_ID}/{route}")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

/// `GetDownload` names the file on the answers ASP.NET's `SetHeadersAndLog`
/// names it on (200, 206 and 416), not on its 304/412 short cut nor on a
/// missing file's 404 (`PhysicalFile`'s `FileNotFoundException`).
#[rstest::rstest]
#[case::whole(None, StatusCode::OK, true)]
#[case::range(Some(("Range", "bytes=0-4")), StatusCode::PARTIAL_CONTENT, true)]
#[case::past_the_end(Some(("Range", "bytes=1000-")), StatusCode::RANGE_NOT_SATISFIABLE, true)]
#[case::precondition_failed(
    Some(("If-Unmodified-Since", "Sat, 01 Jan 2000 00:00:00 GMT")),
    StatusCode::PRECONDITION_FAILED,
    false
)]
#[tokio::test]
async fn download_names_the_file_only_where_upstream_does(
    #[case] header: Option<(&'static str, &'static str)>,
    #[case] status: StatusCode,
    #[case] named: bool,
) {
    let (_dir, path) = temp_media();
    let mut request = authed("GET", &format!("/Items/{ITEM_ID}/Download"));
    if let Some((name, value)) = header {
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    let response = create_router(state(&path).app)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(
        response.headers().contains_key("content-disposition"),
        named
    );
}

/// A 304 is `SetHeadersAndLog`'s short cut too (an `If-Modified-Since` at the
/// file's own `Last-Modified`, which ASP.NET also answers 304).
#[tokio::test]
async fn download_not_modified_names_no_file() {
    let (_dir, path) = temp_media();
    let uri = format!("/Items/{ITEM_ID}/Download");
    let first = create_router(state(&path).app)
        .oneshot(authed("GET", &uri))
        .await
        .unwrap();
    let mut request = authed("GET", &uri);
    request.headers_mut().insert(
        "If-Modified-Since",
        first.headers()["last-modified"].clone(),
    );
    let response = create_router(state(&path).app)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert!(!response.headers().contains_key("content-disposition"));
}

#[tokio::test]
async fn download_of_a_missing_file_names_no_file() {
    let response = create_router(state("/nonexistent/ferrofin/movie.mkv").app)
        .oneshot(authed("GET", &format!("/Items/{ITEM_ID}/Download")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!response.headers().contains_key("content-disposition"));
}

/// The body is `size` random bytes (`Random.Shared.NextBytes`), which a
/// compressing proxy or VPN between server and client cannot shrink: a body it
/// could would download faster than the link allows and inflate the bitrate the
/// client measures.
#[tokio::test]
async fn bitrate_test_returns_requested_size_of_incompressible_bytes() {
    use std::io::Write as _;
    let (_dir, path) = temp_media();
    let app = state(&path).app;
    let router = create_router(app);
    let resp = router
        .oneshot(authed("GET", "/Playback/BitrateTest?size=2048"))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body.len(), 2048);
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&body).unwrap();
    let compressed = gzip.finish().unwrap().len();
    assert!(
        compressed >= body.len(),
        "gzip shrank the {} bytes to {compressed}",
        body.len()
    );
}

/// No `size` is the C# default, 102400 bytes, exactly: not the power of two
/// upstream's `ArrayPool` rental rounds it up to.
#[tokio::test]
async fn bitrate_test_defaults_to_102400_bytes() {
    let (_dir, path) = temp_media();
    let router = create_router(state(&path).app);
    let resp = router
        .oneshot(authed("GET", "/Playback/BitrateTest"))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body.len(), 102_400);
}

#[tokio::test]
async fn bitrate_test_rejects_oversize() {
    let (_dir, path) = temp_media();
    let app = state(&path).app;
    let router = create_router(app);
    let resp = router
        .oneshot(authed("GET", "/Playback/BitrateTest?size=999999999"))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn live_stream_open_then_close() {
    let (_dir, path) = temp_media();
    let h = state(&path);
    let (opened, closed) = (h.opened.clone(), h.closed.clone());
    let router = create_router(h.app);

    let open = router
        .clone()
        .oneshot(authed(
            "POST",
            &format!("/LiveStreams/Open?itemId={ITEM_ID}"),
        ))
        .await
        .expect("open response");
    assert_eq!(open.status(), StatusCode::OK);
    // A client that takes the answer keeps the stream.
    axum::body::to_bytes(open.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(opened.lock().unwrap().len(), 1);

    let close = router
        .oneshot(authed("POST", "/LiveStreams/Close?liveStreamId=live-123"))
        .await
        .expect("close response");
    assert_eq!(close.status(), StatusCode::NO_CONTENT);
    assert_eq!(closed.lock().unwrap().as_slice(), ["live-123"]);
}

#[tokio::test]
async fn deletion_requires_permission_for_single_and_batch_routes() {
    for uri in [format!("/Items/{ITEM_ID}"), format!("/Items?ids={ITEM_ID}")] {
        let app = state_with_policy(
            "unused",
            ferrofin_model::users::UserPolicy {
                enable_content_deletion: false,
                ..Default::default()
            },
        )
        .app;
        // `FakeDto`'s `CanDelete(user)` refuses, as the DTO service does for a
        // user without "Allow media deletion"; the stub's delete method
        // panics, proving the rejection happens first.
        let response = create_router(app)
            .oneshot(authed("DELETE", &uri))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
