//! Audio handler tests: direct/container + universal audio streaming, and Lyrics
//! read/delete/remote-search.
//!
//! Each test drives one real handler through `tower::ServiceExt::oneshot` with
//! stub `ferrofin-traits` impls that authenticate and return canned data. The
//! direct stream routes serve a real temp file so the `ServeFile` path is
//! exercised end to end.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeAppHost, FakeCollections, FakeConfig, FakeMediaSegments, FakeMusic, FakePlaylists,
    FakeProviders, FakeQuickConnect, FakeSearch, FakeSessions, FakeSimilarItems, FakeSubtitles,
    FakeSystem, FakeTrickplay, FakeTvSeries, FakeUserData, FakeUserViews, FixedAuth,
    fake_user_entity, minimal_base_item,
};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::dto::{MediaSourceInfo, MediaSourceType};
use ferrofin_model::entities_media::{MediaAttachment, MediaStream};
use ferrofin_model::lyrics::{LyricDto, RemoteLyricInfoDto};
use ferrofin_model::media_info::{LiveStreamRequest, MediaProtocol};
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, MediaSourceManager, UserManager};
use ferrofin_traits::options::{DeleteOptions, InternalItemsQuery, InternalPeopleQuery};
use ferrofin_traits::persistence::ItemWithCounts;
use ferrofin_traits::stubs::LyricManager;
use tower::ServiceExt;
use uuid::Uuid;

const USER_ID: Uuid = Uuid::from_u128(0x00A1_0000);
/// Another user an administrator may name in `userId`.
const OTHER_USER_ID: Uuid = Uuid::from_u128(0x00A1_00FF);
const ITEM_ID: Uuid = Uuid::from_u128(0x00A1_0001);
/// A non-audio item id: it EXISTS, but the lyric routes must still refuse it.
const MOVIE_ID: Uuid = Uuid::from_u128(0x00A1_0002);
/// A library track whose awaited refresh [`StreamLibrary`] reports stopped.
const STOPPED_ID: Uuid = Uuid::from_u128(0x00A1_0003);
/// [`STOPPED_ID`]'s file.
const STOPPED_TRACK: &str = "/music/Artist/Album/Stopped.flac";
/// Library tracks a single test each writes lyrics for, so a test's refresh
/// check reads only its own track's refreshes.
const TRACKS: [(Uuid, &str); 4] = [
    (
        Uuid::from_u128(0x00A1_0004),
        "/music/Artist/Album/Upload Hangup.flac",
    ),
    (
        Uuid::from_u128(0x00A1_0005),
        "/music/Artist/Album/Delete Hangup.flac",
    ),
    (
        Uuid::from_u128(0x00A1_0006),
        "/music/Artist/Album/Download Hangup.flac",
    ),
    (
        Uuid::from_u128(0x00A1_0007),
        "/music/Artist/Album/Nothing Saved.flac",
    ),
];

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

/// A [`UserManager`] resolving the fixed authenticated user. The flags are the
/// user's `IsAdministrator` and `EnableLyricManagement` policy bits — together
/// they decide `RequireLyricManagement`, which gates five of the six lyric
/// routes.
struct OkUsers {
    /// `Policy.IsAdministrator`.
    admin: bool,
    /// `Policy.EnableLyricManagement`.
    lyric: bool,
}

#[async_trait]
impl UserManager for OkUsers {
    async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        Ok(match id {
            USER_ID => Some(user()),
            OTHER_USER_ID => Some(UserEntity {
                id: OTHER_USER_ID.to_string(),
                username: "bob".to_owned(),
                normalized_username: "BOB".to_owned(),
                ..user()
            }),
            _ => None,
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
            id: USER_ID,
            policy: Some(ferrofin_model::users::UserPolicy {
                is_administrator: self.admin,
                enable_lyric_management: self.lyric,
                ..Default::default()
            }),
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

/// A [`MediaSourceManager`] that serves a static source for a temp file.
struct StreamSources {
    /// The on-disk path the static source points at.
    path: String,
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
        _request: &LiveStreamRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        unimplemented!()
    }
    async fn get_live_stream(&self, _id: &str) -> Result<MediaSourceInfo, ServiceError> {
        unimplemented!()
    }
    async fn close_live_stream(&self, _id: &str) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// A [`LibraryManager`] that resolves [`ITEM_ID`] and 404s everything else.
struct StreamLibrary;

/// The refreshes [`StreamLibrary`] ran for a caller that awaited them
/// (`refresh_item_metadata`), as the items' paths.
static AWAITED_REFRESHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The refreshes [`StreamLibrary`] queued (`queue_item_refresh`), as the
/// items' paths.
static QUEUED_REFRESHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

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
        if id == MOVIE_ID {
            // A real item that is NOT an `Audio`: every lyric route must 404 on
            // it, the way C# `GetItemById<Audio>` does.
            return Ok(Some(minimal_base_item(MOVIE_ID, "A Movie", "Movie")));
        }
        if id == STOPPED_ID {
            return Ok(Some(BaseItemEntity {
                path: Some(STOPPED_TRACK.to_owned()),
                top_parent_id: Some(Uuid::from_u128(0x11b).to_string()),
                ..minimal_base_item(STOPPED_ID, "Stopped", "Audio")
            }));
        }
        if let Some((_, path)) = TRACKS.iter().find(|(track, _)| *track == id) {
            return Ok(Some(BaseItemEntity {
                path: Some((*path).to_owned()),
                top_parent_id: Some(Uuid::from_u128(0x11b).to_string()),
                ..minimal_base_item(id, "Track", "Audio")
            }));
        }
        // A library track: the refresh a lyric delete awaits is of its file.
        Ok((id == ITEM_ID).then(|| BaseItemEntity {
            path: Some("/music/Artist/Album/A Song.flac".to_owned()),
            top_parent_id: Some(Uuid::from_u128(0x11b).to_string()),
            ..minimal_base_item(ITEM_ID, "A Song", "Audio")
        }))
    }

    async fn queue_item_refresh(
        &self,
        item: &BaseItemEntity,
        _options: &ferrofin_traits::providers::MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        QUEUED_REFRESHES
            .lock()
            .unwrap()
            .push(item.path.clone().unwrap_or_default());
        Ok(())
    }
    async fn refresh_item_metadata(
        &self,
        item: &BaseItemEntity,
        _options: &ferrofin_traits::providers::MetadataRefreshOptions,
    ) -> Result<bool, ServiceError> {
        let path = item.path.clone().unwrap_or_default();
        // The shutdown stopping a refresh before it finished.
        let finished = path != STOPPED_TRACK;
        AWAITED_REFRESHES.lock().unwrap().push(path);
        Ok(finished)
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

/// A [`LyricManager`] whose stored lyrics / mutation results are configurable.
struct CannedLyrics {
    stored: Option<LyricDto>,
    /// The remote lyric served for the namespaced id `remote.0`.
    remote: Option<(String, LyricDto)>,
    deleted: Arc<Mutex<bool>>,
    /// The last upload: its format and the body's bytes.
    saved: Arc<Mutex<Option<SavedUpload>>>,
}

/// An upload [`CannedLyrics`] received: its format and the body's bytes.
type SavedUpload = (String, Vec<u8>);

#[async_trait]
impl LyricManager for CannedLyrics {
    async fn get_lyrics(&self, _item_id: Uuid) -> Result<Option<LyricDto>, ServiceError> {
        Ok(self.stored.clone())
    }
    async fn search_lyrics(&self, _item_id: Uuid) -> Result<Vec<RemoteLyricInfoDto>, ServiceError> {
        Ok(Vec::new())
    }
    async fn download_lyrics(
        &self,
        _item_id: Uuid,
        _lyric_id: &str,
    ) -> Result<Option<LyricDto>, ServiceError> {
        Ok(None)
    }
    async fn get_remote_lyrics(&self, lyric_id: &str) -> Result<Option<LyricDto>, ServiceError> {
        Ok(self
            .remote
            .as_ref()
            .filter(|(id, _)| id == lyric_id)
            .map(|(_, dto)| dto.clone()))
    }
    async fn save_lyric(
        &self,
        _item_id: Uuid,
        format: &str,
        lyrics: &[u8],
    ) -> Result<Option<LyricDto>, ServiceError> {
        *self.saved.lock().unwrap() = Some((format.to_owned(), lyrics.to_vec()));
        Ok(self.stored.clone())
    }
    async fn delete_lyrics(&self, _item_id: Uuid) -> Result<(), ServiceError> {
        *self.deleted.lock().unwrap() = true;
        Ok(())
    }
    async fn get_supported_providers(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::providers::LyricProviderInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

/// A [`LyricManager`] whose upload, delete and download each signal they have
/// started, then wait to be released before they finish and record it.
#[derive(Default)]
struct GatedLyrics {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    /// The writes that finished.
    finished: Mutex<Vec<&'static str>>,
}

impl GatedLyrics {
    async fn write(&self, name: &'static str) {
        self.started.notify_one();
        self.release.notified().await;
        self.finished.lock().unwrap().push(name);
    }
}

#[async_trait]
impl LyricManager for GatedLyrics {
    async fn get_lyrics(&self, _item_id: Uuid) -> Result<Option<LyricDto>, ServiceError> {
        Ok(None)
    }
    async fn search_lyrics(&self, _item_id: Uuid) -> Result<Vec<RemoteLyricInfoDto>, ServiceError> {
        Ok(Vec::new())
    }
    async fn download_lyrics(
        &self,
        _item_id: Uuid,
        _lyric_id: &str,
    ) -> Result<Option<LyricDto>, ServiceError> {
        self.write("download").await;
        Ok(Some(LyricDto::default()))
    }
    async fn get_remote_lyrics(&self, _lyric_id: &str) -> Result<Option<LyricDto>, ServiceError> {
        Ok(None)
    }
    async fn save_lyric(
        &self,
        _item_id: Uuid,
        _format: &str,
        _lyrics: &[u8],
    ) -> Result<Option<LyricDto>, ServiceError> {
        self.write("upload").await;
        Ok(Some(LyricDto::default()))
    }
    async fn delete_lyrics(&self, _item_id: Uuid) -> Result<(), ServiceError> {
        self.write("delete").await;
        Ok(())
    }
    async fn get_supported_providers(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::providers::LyricProviderInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

/// Builds an [`AppState`] serving `path` for streams and using `lyrics` for the
/// Lyrics routes; every other manager is a shared panic fake.
fn state(path: &str, lyrics: Arc<dyn LyricManager>) -> AppState {
    state_as(path, lyrics, false, true)
}

/// [`state`] with the caller's `IsAdministrator` and `EnableLyricManagement`
/// policy bits set explicitly.
fn state_as(path: &str, lyrics: Arc<dyn LyricManager>, admin: bool, lyric: bool) -> AppState {
    AppState::new(
        Arc::new(StreamLibrary),
        Arc::new(OkUsers { admin, lyric }),
        Arc::new(FakeUserViews),
        Arc::new(FakeUserData),
        Arc::new(StreamSources {
            path: path.to_owned(),
        }),
        Arc::new(FakeSessions),
        Arc::new(FakeSystem),
        Arc::new(FakeAppHost),
        Arc::new(FakeConfig),
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(ferrofin_api::test_support::FakeDto),
        Arc::new(ok_auth()),
        Arc::new(ok_auth()),
        Arc::new(FakeQuickConnect),
        Arc::new(FakePlaylists),
        Arc::new(FakeCollections),
        Arc::new(FakeTvSeries),
        Arc::new(FakeSubtitles),
        lyrics,
        Arc::new(FakeMediaSegments),
        Arc::new(FakeTrickplay),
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

/// A [`LyricManager`] that panics if reached — for the stream tests that never
/// touch lyrics.
fn no_lyrics() -> Arc<dyn LyricManager> {
    Arc::new(ferrofin_api::test_support::FakeLyrics)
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
        path.push(format!("ferrofin-audio-{}-movie.mkv", Uuid::new_v4()));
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

/// Sends an authenticated request and returns `(status, body-bytes)`.
async fn call(app: AppState, method: &str, uri: &str) -> (StatusCode, Vec<u8>) {
    let response = create_router(app)
        .oneshot(authed(method, uri))
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, bytes)
}

#[tokio::test]
async fn audio_stream_by_container_serves_file() {
    let (_dir, path) = temp_media();
    let app = state(&path, no_lyrics());
    let router = create_router(app);
    // `/Audio/{itemId}/stream.mp3` normalizes to `/Audio/{itemId}/{container}`.
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Audio/{ITEM_ID}/stream.mp3?static=true"),
        ))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn universal_audio_serves_file() {
    let (_dir, path) = temp_media();
    let app = state(&path, no_lyrics());
    let router = create_router(app);
    let resp = router
        .oneshot(authed("GET", &format!("/Audio/{ITEM_ID}/universal")))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn lyrics_get_returns_stored_or_404() {
    let (_dir, path) = temp_media();
    let mut dto = LyricDto::default();
    dto.lyrics.push(ferrofin_model::lyrics::LyricLine {
        text: "la la la".to_owned(),
        start: Some(0),
        cues: None,
    });
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: Some(dto),
            remote: None,
            deleted: Arc::new(Mutex::new(false)),
            saved: Arc::default(),
        }),
    );
    let (ok, body) = call(app, "GET", &format!("/Audio/{ITEM_ID}/Lyrics")).await;
    assert_eq!(ok, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Lyrics"][0]["Text"], "la la la");

    // No stored lyrics → 404.
    let (_dir, path) = temp_media();
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: None,
            remote: None,
            deleted: Arc::new(Mutex::new(false)),
            saved: Arc::default(),
        }),
    );
    let (missing, _) = call(app, "GET", &format!("/Audio/{ITEM_ID}/Lyrics")).await;
    assert_eq!(missing, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn lyrics_routes_404_on_a_non_audio_item() {
    // Port of `GetItemById<Audio>`: the movie exists, but it is not an `Audio`,
    // so every item-scoped lyric route refuses it. Ferrofin used to accept it —
    // `DELETE /Audio/{movieId}/Lyrics` answered 204 against Jellyfin's 404.
    let deleted = Arc::new(Mutex::new(false));
    let canned = || CannedLyrics {
        stored: Some(LyricDto::default()),
        remote: Some(("abc_1".to_owned(), LyricDto::default())),
        deleted: deleted.clone(),
        saved: Arc::default(),
    };
    for (method, path) in [
        ("GET", format!("/Audio/{MOVIE_ID}/Lyrics")),
        ("POST", format!("/Audio/{MOVIE_ID}/Lyrics?fileName=x.lrc")),
        ("DELETE", format!("/Audio/{MOVIE_ID}/Lyrics")),
        ("GET", format!("/Audio/{MOVIE_ID}/RemoteSearch/Lyrics")),
        (
            "POST",
            format!("/Audio/{MOVIE_ID}/RemoteSearch/Lyrics/abc_1"),
        ),
    ] {
        let (_dir, path_media) = temp_media();
        let app = state(&path_media, Arc::new(canned()));
        let (status, _) = call(app, method, &path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    // …and nothing was deleted along the way.
    assert!(!*deleted.lock().unwrap());
}

#[tokio::test]
async fn lyrics_routes_400_on_a_nil_item_id() {
    // `GetItemById<Audio>(Guid.Empty, …)` reaches `GetItemById(Guid)`, which
    // throws `ArgumentException("Guid can't be empty")`: a 400, not a 404.
    let deleted = Arc::new(Mutex::new(false));
    let canned = || CannedLyrics {
        stored: Some(LyricDto::default()),
        remote: Some(("abc_1".to_owned(), LyricDto::default())),
        deleted: deleted.clone(),
        saved: Arc::default(),
    };
    let nil = Uuid::nil();
    for (method, path) in [
        ("GET", format!("/Audio/{nil}/Lyrics")),
        ("POST", format!("/Audio/{nil}/Lyrics?fileName=x.lrc")),
        ("DELETE", format!("/Audio/{nil}/Lyrics")),
        ("GET", format!("/Audio/{nil}/RemoteSearch/Lyrics")),
        ("POST", format!("/Audio/{nil}/RemoteSearch/Lyrics/abc_1")),
    ] {
        let (_dir, path_media) = temp_media();
        let app = state(&path_media, Arc::new(canned()));
        let (status, _) = call(app, method, &path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}");
    }
    assert!(!*deleted.lock().unwrap());
}

#[tokio::test]
async fn lyric_writes_need_the_lyric_management_permission() {
    // Port of `[Authorize(Policy = Policies.LyricManagement)]` — the
    // `UserPermissionRequirement(PermissionKind.EnableLyricManagement)` five of
    // the six `LyricsController` actions carry. The permission defaults to
    // FALSE for a new user (an administrator passes anyway, below), so without
    // this gate any authenticated account could overwrite or delete another
    // user's lyrics. A parity run cannot see it: the bench user holds it.
    let deleted = Arc::new(Mutex::new(false));
    let canned = || CannedLyrics {
        stored: Some(LyricDto::default()),
        remote: Some(("abc_1".to_owned(), LyricDto::default())),
        deleted: deleted.clone(),
        saved: Arc::default(),
    };
    let gated = [
        ("POST", format!("/Audio/{ITEM_ID}/Lyrics?fileName=x.lrc")),
        ("DELETE", format!("/Audio/{ITEM_ID}/Lyrics")),
        ("GET", format!("/Audio/{ITEM_ID}/RemoteSearch/Lyrics")),
        (
            "POST",
            format!("/Audio/{ITEM_ID}/RemoteSearch/Lyrics/abc_1"),
        ),
        ("GET", "/Providers/Lyrics/abc_1".to_owned()),
    ];
    for (method, path) in &gated {
        let (_dir, media) = temp_media();
        let app = state_as(&media, Arc::new(canned()), false, false);
        let (status, _) = call(app, method, path).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    // Nothing ran behind the refusal.
    assert!(!*deleted.lock().unwrap());

    // …and with the permission the same routes are reachable again.
    for (method, path) in &gated {
        let (_dir, media) = temp_media();
        let app = state_as(&media, Arc::new(canned()), false, true);
        let (status, _) = call(app, method, path).await;
        assert_ne!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    // An ADMINISTRATOR passes with the permission still false:
    // `UserPermissionRequirement` derives from `DefaultAuthorizationRequirement`,
    // so `DefaultAuthorizationHandler`'s "Admins can do everything" branch
    // succeeds it first. Measured against Jellyfin 10.11.8, whose bench
    // administrator uploads a lyric with `EnableLyricManagement: false`.
    for (method, path) in &gated {
        let (_dir, media) = temp_media();
        let app = state_as(&media, Arc::new(canned()), true, false);
        let (status, _) = call(app, method, path).await;
        assert_ne!(status, StatusCode::FORBIDDEN, "admin {method} {path}");
    }

    // `GetLyrics` is a plain `[Authorize]` upstream — it must NOT be gated.
    let (_dir, media) = temp_media();
    let app = state_as(&media, Arc::new(canned()), false, false);
    let (status, _) = call(app, "GET", &format!("/Audio/{ITEM_ID}/Lyrics")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn lyrics_delete_is_204_and_calls_manager() {
    let (_dir, path) = temp_media();
    let deleted = Arc::new(Mutex::new(false));
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: None,
            remote: None,
            deleted: deleted.clone(),
            saved: Arc::default(),
        }),
    );
    let (status, _) = call(app, "DELETE", &format!("/Audio/{ITEM_ID}/Lyrics")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(*deleted.lock().unwrap());
}

/// `DeleteLyricsAsync` ends with an awaited `audio.RefreshMetadata`, so the
/// track's lyric stream is gone by the `204`, not some time after it.
#[tokio::test]
async fn lyrics_delete_awaits_the_tracks_refresh() {
    let (_dir, path) = temp_media();
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: None,
            remote: None,
            deleted: Arc::default(),
            saved: Arc::default(),
        }),
    );
    let (status, _) = call(app, "DELETE", &format!("/Audio/{ITEM_ID}/Lyrics")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        AWAITED_REFRESHES
            .lock()
            .unwrap()
            .iter()
            .any(|target| target.contains("/music/Artist/Album/A Song.flac")),
        "{:?}",
        AWAITED_REFRESHES.lock().unwrap()
    );
}

/// A refresh the shutdown stops is no `204`: the files are gone, but the
/// track's streams were not re-read (upstream's awaited `RefreshMetadata`
/// throws then).
#[tokio::test]
async fn lyrics_delete_with_a_stopped_refresh_is_503() {
    let (_dir, path) = temp_media();
    let deleted = Arc::new(Mutex::new(false));
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: None,
            remote: None,
            deleted: Arc::clone(&deleted),
            saved: Arc::default(),
        }),
    );
    let (status, _) = call(app, "DELETE", &format!("/Audio/{STOPPED_ID}/Lyrics")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(*deleted.lock().unwrap());
}

/// A client that hangs up during a lyric upload, delete or download does not
/// stop it: upstream's `LyricsController` passes `CancellationToken.None` or no
/// token and never reads `RequestAborted`, so the file is saved or deleted and
/// the track's refresh runs (queued after an upload or a download, awaited by
/// the delete) (gl-1645).
#[rstest::rstest]
#[case::upload(TRACKS[0], "POST", "Lyrics?fileName=s.lrc", "upload", &QUEUED_REFRESHES)]
#[case::delete(TRACKS[1], "DELETE", "Lyrics", "delete", &AWAITED_REFRESHES)]
#[case::download(
    TRACKS[2],
    "POST",
    "RemoteSearch/Lyrics/abc_1",
    "download",
    &QUEUED_REFRESHES
)]
#[tokio::test]
async fn a_lyric_write_finishes_after_the_client_hangs_up(
    #[case] track: (Uuid, &str),
    #[case] method: &str,
    #[case] route: &str,
    #[case] write: &str,
    #[case] refreshes: &'static Mutex<Vec<String>>,
) {
    let (track_id, track) = track;
    let lyrics = Arc::new(GatedLyrics::default());
    let app = state("/unused", Arc::clone(&lyrics) as Arc<dyn LyricManager>);
    let request = Request::builder()
        .method(method)
        .uri(format!("/Audio/{track_id}/{route}"))
        .header("Authorization", "Bearer token")
        .header("Content-Type", "text/plain")
        .body(Body::from("[00:01.00]hi"))
        .expect("request");
    let pending = tokio::spawn(create_router(app).oneshot(request));
    lyrics.started.notified().await;
    pending.abort();
    assert!(
        pending.await.is_err_and(|e| e.is_cancelled()),
        "the request was dropped"
    );
    lyrics.release.notify_one();
    let refreshed = || refreshes.lock().unwrap().iter().any(|path| path == track);
    for _ in 0..200 {
        if refreshed() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(*lyrics.finished.lock().unwrap(), [write]);
    assert!(refreshed(), "the track's refresh ran");
}

/// A save or a download that yields no lyric answers as upstream does, `400`
/// or `404`, and queues no refresh: `UploadLyrics` and `DownloadRemoteLyrics`
/// return before their `QueueRefresh`.
#[tokio::test]
async fn a_lyric_write_that_yields_nothing_queues_no_refresh() {
    let (track_id, track) = TRACKS[3];
    let nothing = || {
        Arc::new(CannedLyrics {
            stored: None,
            remote: None,
            deleted: Arc::default(),
            saved: Arc::default(),
        })
    };
    let uri = format!("/Audio/{track_id}/Lyrics?fileName=s.lrc");
    let upload = post_body(state("/unused", nothing()), &uri, b"[00:01.00]hi".to_vec()).await;
    assert_eq!(upload, StatusCode::BAD_REQUEST);
    let uri = format!("/Audio/{track_id}/RemoteSearch/Lyrics/abc_1");
    let (download, _) = call(state("/unused", nothing()), "POST", &uri).await;
    assert_eq!(download, StatusCode::NOT_FOUND);
    assert!(
        !QUEUED_REFRESHES
            .lock()
            .unwrap()
            .iter()
            .any(|queued| queued == track),
        "nothing was queued"
    );
}

/// Sends an authenticated `POST` whose body is `body`.
async fn post_body(app: AppState, uri: &str, body: Vec<u8>) -> StatusCode {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("Authorization", "Bearer token")
        .header("Content-Type", "text/plain")
        .body(Body::from(body))
        .expect("request");
    create_router(app).oneshot(request).await.unwrap().status()
}

/// `UploadLyrics` takes the format from `Path.GetExtension(fileName)`, which
/// counts a leading dot, and hands the body's bytes to `SaveLyricAsync`
/// whatever their encoding: a UTF-16 body is no `400`.
#[rstest::rstest]
#[case::plain("s.lrc", b"[00:01.00]hi".to_vec(), "lrc")]
#[case::dot_only_name(".lrc", b"[00:01.00]hi".to_vec(), "lrc")]
#[case::folder_in_name("a.b/song.TXT", b"hi".to_vec(), "TXT")]
// gl-1027: neither `GetExtension` nor `RightPart` trims, so the padding
// reaches `SaveLyricAsync`, whose parsers then refuse it.
#[case::padded_extension("s.lrc%20", b"[00:01.00]hi".to_vec(), "lrc ")]
#[case::line_break_in_extension("s.lrc%0A", b"[00:01.00]hi".to_vec(), "lrc\n")]
#[case::utf16(
    "s.lrc",
    [&[0xFF, 0xFE][..], &[b'h', 0, b'i', 0]].concat(),
    "lrc"
)]
#[tokio::test]
async fn lyrics_upload_passes_format_and_raw_body(
    #[case] file_name: &str,
    #[case] body: Vec<u8>,
    #[case] format: &str,
) {
    let (_dir, path) = temp_media();
    let saved = Arc::new(Mutex::new(None));
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: Some(LyricDto::default()),
            remote: None,
            deleted: Arc::default(),
            saved: Arc::clone(&saved),
        }),
    );
    let uri = format!("/Audio/{ITEM_ID}/Lyrics?fileName={file_name}");
    assert_eq!(post_body(app, &uri, body.clone()).await, StatusCode::OK);
    assert_eq!(
        saved.lock().unwrap().clone(),
        Some((format.to_owned(), body))
    );
}

/// gl-24: `UploadLyrics` copies `Request.Body` under Kestrel's 30,000,000-byte
/// default, so a body past axum's implicit 2 MiB is saved whole, and one past
/// the limit is a `413` that saves nothing.
#[tokio::test]
async fn lyrics_upload_takes_bodies_up_to_kestrels_default_limit() {
    let saved = Arc::new(Mutex::new(None));
    let canned = || CannedLyrics {
        stored: Some(LyricDto::default()),
        remote: None,
        deleted: Arc::default(),
        saved: Arc::clone(&saved),
    };
    let uri = format!("/Audio/{ITEM_ID}/Lyrics?fileName=s.lrc");
    let (_dir, path) = temp_media();
    let large = vec![b'a'; 3_000_000];
    assert_eq!(
        post_body(state(&path, Arc::new(canned())), &uri, large.clone()).await,
        StatusCode::OK
    );
    assert_eq!(
        saved.lock().unwrap().take(),
        Some(("lrc".to_owned(), large))
    );

    assert_eq!(
        post_body(
            state(&path, Arc::new(canned())),
            &uri,
            vec![b'a'; 30_000_001]
        )
        .await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert!(saved.lock().unwrap().is_none());
}

/// No extension (`Path.GetExtension` is empty, a trailing dot included) is
/// the controller's `400`, and nothing is saved.
#[rstest::rstest]
#[case::bare("song")]
#[case::trailing_dot("song.")]
#[case::dot_in_folder("a.b/song")]
#[tokio::test]
async fn lyrics_upload_without_an_extension_is_400(#[case] file_name: &str) {
    let (_dir, path) = temp_media();
    let saved = Arc::new(Mutex::new(None));
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: Some(LyricDto::default()),
            remote: None,
            deleted: Arc::default(),
            saved: Arc::clone(&saved),
        }),
    );
    let uri = format!("/Audio/{ITEM_ID}/Lyrics?fileName={file_name}");
    assert_eq!(
        post_body(app, &uri, b"hi".to_vec()).await,
        StatusCode::BAD_REQUEST
    );
    assert!(saved.lock().unwrap().is_none());
}

/// gl-1027: `UploadLyrics` checks the item, then an empty `Content-Length`,
/// then the extension, and only then copies `Request.Body`, the read on which
/// Kestrel enforces its 30,000,000-byte limit. So an oversize upload for a
/// missing or non-audio item is the `404`, one whose name has no extension is
/// the `400`, and only one that gets as far as the read is the `413` (a
/// plain-text `500` upstream, recorded on the row). Ferrofin read the body
/// before the handler ran and answered all of them `413`.
#[rstest::rstest]
#[case::missing_item(Uuid::from_u128(0x00A1_0FFF), "s.lrc", StatusCode::NOT_FOUND)]
#[case::non_audio_item(MOVIE_ID, "s.lrc", StatusCode::NOT_FOUND)]
#[case::no_extension(ITEM_ID, "song", StatusCode::BAD_REQUEST)]
#[case::read(ITEM_ID, "s.lrc", StatusCode::PAYLOAD_TOO_LARGE)]
#[tokio::test]
async fn lyrics_upload_reads_the_body_after_the_item_and_name_checks(
    #[case] item_id: Uuid,
    #[case] file_name: &str,
    #[case] expected: StatusCode,
) {
    let (_dir, path) = temp_media();
    let saved = Arc::new(Mutex::new(None));
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: Some(LyricDto::default()),
            remote: None,
            deleted: Arc::default(),
            saved: Arc::clone(&saved),
        }),
    );
    let uri = format!("/Audio/{item_id}/Lyrics?fileName={file_name}");
    assert_eq!(post_body(app, &uri, vec![b'a'; 30_000_001]).await, expected);
    assert!(saved.lock().unwrap().is_none());
}

/// `Request.ContentLength.GetValueOrDefault(0) == 0` is the action's
/// `400 "No lyrics uploaded"`, checked after the item and before the file
/// name, and nothing is saved.
#[rstest::rstest]
#[case::empty(ITEM_ID, "s.lrc", StatusCode::BAD_REQUEST)]
#[case::empty_without_an_extension(ITEM_ID, "song", StatusCode::BAD_REQUEST)]
#[case::empty_for_a_missing_item(Uuid::from_u128(0x00A1_0FFF), "s.lrc", StatusCode::NOT_FOUND)]
#[tokio::test]
async fn lyrics_upload_with_an_empty_body_is_400_after_the_item_check(
    #[case] item_id: Uuid,
    #[case] file_name: &str,
    #[case] expected: StatusCode,
) {
    let (_dir, path) = temp_media();
    let saved = Arc::new(Mutex::new(None));
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: Some(LyricDto::default()),
            remote: None,
            deleted: Arc::default(),
            saved: Arc::clone(&saved),
        }),
    );
    let uri = format!("/Audio/{item_id}/Lyrics?fileName={file_name}");
    let (status, body) = call(app, "POST", &uri).await;
    assert_eq!(status, expected);
    if expected == StatusCode::BAD_REQUEST {
        assert!(
            String::from_utf8_lossy(&body).contains("no lyrics uploaded"),
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
    assert!(saved.lock().unwrap().is_none());
}

/// A chunked upload carries no `Content-Length`, so it is read (the row's
/// recorded divergence) and an empty one is the same `400` after the read.
#[tokio::test]
async fn lyrics_upload_with_an_empty_chunked_body_is_400() {
    let (_dir, path) = temp_media();
    let saved = Arc::new(Mutex::new(None));
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: Some(LyricDto::default()),
            remote: None,
            deleted: Arc::default(),
            saved: Arc::clone(&saved),
        }),
    );
    let chunks = futures_util::stream::empty::<Result<axum::body::Bytes, std::io::Error>>();
    let request = Request::builder()
        .method("POST")
        .uri(format!("/Audio/{ITEM_ID}/Lyrics?fileName=s.lrc"))
        .header("Authorization", "Bearer token")
        .header("Content-Type", "text/plain")
        .body(Body::from_stream(chunks))
        .expect("request");
    let response = create_router(app).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&body).contains("no lyrics uploaded"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(saved.lock().unwrap().is_none());
}

/// `[FromQuery, Required] string fileName` is bound before the action runs:
/// a missing, empty or blank one is a `400` even for a missing item (the
/// `Query` extractor, `query/required.json` and `query/non_nullable.json`).
#[rstest::rstest]
#[case::missing("")]
#[case::empty("?fileName=")]
#[case::blank("?fileName=%20")]
#[tokio::test]
async fn lyrics_upload_refuses_a_blank_file_name_before_the_item_check(#[case] query: &str) {
    let (_dir, path) = temp_media();
    let app = state(&path, no_lyrics());
    let uri = format!("/Audio/{}/Lyrics{query}", Uuid::from_u128(0x00A1_0FFF));
    assert_eq!(
        post_body(app, &uri, b"[00:01.00]hi".to_vec()).await,
        StatusCode::BAD_REQUEST
    );
}

/// gl-1028: `DownloadRemoteLyrics` and `GetRemoteLyrics` bind
/// `[FromRoute, Required] string lyricId`. ASP.NET's `SimpleTypeModelBinder`
/// reads a route value of nothing but white space as null
/// (`ConvertEmptyStringToNull`), `[Required]` fails, and `[ApiController]`
/// answers a `400` `ValidationProblemDetails` keyed `lyricId` before the
/// action runs: before the item check, but after the `LyricManagement`
/// policy. Ferrofin looked the blank id up and answered `404`.
#[rstest::rstest]
#[case::download_space("POST", "/Audio/ITEM/RemoteSearch/Lyrics/%20")]
#[case::download_tab("POST", "/Audio/ITEM/RemoteSearch/Lyrics/%09")]
#[case::download_no_break_space("POST", "/Audio/ITEM/RemoteSearch/Lyrics/%C2%A0")]
#[case::download_for_a_non_audio_item("POST", "/Audio/MOVIE/RemoteSearch/Lyrics/%20")]
#[case::remote_space("GET", "/Providers/Lyrics/%20")]
#[case::remote_spaces("GET", "/Providers/Lyrics/%20%20%20")]
#[case::remote_line_feed("GET", "/Providers/Lyrics/%0A")]
#[tokio::test]
async fn remote_lyric_routes_refuse_a_blank_lyric_id(#[case] method: &str, #[case] path: &str) {
    let canned = || CannedLyrics {
        stored: None,
        remote: None,
        deleted: Arc::default(),
        saved: Arc::default(),
    };
    let path = path
        .replace("ITEM", &ITEM_ID.to_string())
        .replace("MOVIE", &MOVIE_ID.to_string());

    let (_dir, media) = temp_media();
    let (status, body) = call(state(&media, Arc::new(canned())), method, &path).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}");
    let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        ferrofin_api::test_support::without_trace_id(problem),
        serde_json::json!({
            "type": "https://tools.ietf.org/html/rfc9110#section-15.5.1",
            "title": "One or more validation errors occurred.",
            "status": 400,
            "errors": { "lyricId": ["The lyricId field is required."] },
        }),
        "{method} {path}"
    );

    // The policy runs first: without the permission it is still the `403`.
    let (_dir, media) = temp_media();
    let app = state_as(&media, Arc::new(canned()), false, false);
    let (status, _) = call(app, method, &path).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
}

/// The binder drops only a value that is all white space: a padded id is
/// looked up as sent (the string binder does not trim).
#[tokio::test]
async fn remote_lyrics_look_a_padded_id_up_as_sent() {
    let (_dir, media) = temp_media();
    let app = state(
        &media,
        Arc::new(CannedLyrics {
            stored: None,
            remote: Some((" abc_1".to_owned(), LyricDto::default())),
            deleted: Arc::default(),
            saved: Arc::default(),
        }),
    );
    let (status, _) = call(app, "GET", "/Providers/Lyrics/%20abc_1").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn lyrics_remote_search_is_empty_list() {
    let (_dir, path) = temp_media();
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: None,
            remote: None,
            deleted: Arc::new(Mutex::new(false)),
            saved: Arc::default(),
        }),
    );
    let (status, body) = call(app, "GET", &format!("/Audio/{ITEM_ID}/RemoteSearch/Lyrics")).await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = v.as_array().unwrap();
    assert!(items.is_empty(), "{items:?}");
}

#[tokio::test]
async fn providers_lyrics_by_id_returns_remote_lyric_without_item() {
    // `GET /Providers/Lyrics/{lyricId}` resolves the namespaced id straight
    // through the manager (`LyricManager.GetRemoteLyricsAsync`): no item is
    // involved, and the parsed lyric is returned as-is.
    let (_dir, path) = temp_media();
    let mut dto = LyricDto::default();
    dto.metadata.is_synced = Some(true);
    dto.lyrics.push(ferrofin_model::lyrics::LyricLine {
        text: "I want to live".to_owned(),
        start: Some(171_200_000),
        cues: None,
    });
    let lyric_id = "0d3b1a5a9f1c4e8e8b1f2c3d4e5f6a7b_42_synced";
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: None,
            remote: Some((lyric_id.to_owned(), dto)),
            deleted: Arc::new(Mutex::new(false)),
            saved: Arc::default(),
        }),
    );
    let (status, body) = call(app, "GET", &format!("/Providers/Lyrics/{lyric_id}")).await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Metadata"]["IsSynced"], true);
    assert_eq!(v["Lyrics"][0]["Text"], "I want to live");
    assert_eq!(v["Lyrics"][0]["Start"], 171_200_000);

    // An id the providers don't know → 404 (the C# `NotFound` on null).
    let (_dir, path) = temp_media();
    let app = state(
        &path,
        Arc::new(CannedLyrics {
            stored: None,
            remote: None,
            deleted: Arc::new(Mutex::new(false)),
            saved: Arc::default(),
        }),
    );
    let (missing, _) = call(app, "GET", "/Providers/Lyrics/deadbeef_1").await;
    assert_eq!(missing, StatusCode::NOT_FOUND);
}

/// `GET /Audio/{itemId}/universal` runs C# `RequestHelpers.GetUserId` on
/// `userId` (v10.11.8 `UniversalAudioController.cs:120`) before it builds the
/// playback info, so a non-administrator naming another user is refused there.
/// Ferrofin dropped the parameter and served the stream.
#[tokio::test]
async fn universal_audio_cross_user_as_non_admin_is_forbidden() {
    let (_dir, path) = temp_media();
    let other = OTHER_USER_ID;
    let (status, _) = call(
        state(&path, no_lyrics()),
        "GET",
        &format!("/Audio/{ITEM_ID}/universal?userId={other}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// The administrator half of the rule still serves the stream.
#[tokio::test]
async fn universal_audio_cross_user_as_admin_is_allowed() {
    let (_dir, path) = temp_media();
    let other = OTHER_USER_ID;
    let (status, _) = call(
        state_as(&path, no_lyrics(), true, true),
        "GET",
        &format!("/Audio/{ITEM_ID}/universal?userId={other}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// A non-administrator naming their own id is served, as before the gate.
#[tokio::test]
async fn universal_audio_self_as_non_admin_is_allowed() {
    let (_dir, path) = temp_media();
    let (status, _) = call(
        state(&path, no_lyrics()),
        "GET",
        &format!("/Audio/{ITEM_ID}/universal?userId={USER_ID}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
