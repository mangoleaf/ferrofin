//! Handler tests for the HLS / dynamic-transcode routes (`handlers::hls`).
//!
//! Each test drives one real handler through `tower::ServiceExt::oneshot` with a
//! fake [`HlsStreamManager`] / [`AttachmentExtractor`] injected via
//! [`AppState::with_media_encoding`], plus an OK auth stub. The playlist routes
//! assert the `.m3u8` content type + body; the segment/legacy routes serve a real
//! temp file so the `ServeFile` path is exercised and the seam's content type
//! override lands; the attachment route asserts the bytes + MIME type; the
//! `DELETE /Videos/ActiveEncodings` route asserts the recorded stop call.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{FixedAuth, minimal_base_item};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::entities_media::MediaAttachment;
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::filesystem::OpenedFile;
use ferrofin_traits::library::LibraryManager;
use ferrofin_traits::media_encoding::{
    AttachmentExtractor, ExtractedAttachment, HlsStreamManager, HlsStreamRequest, ServedFile,
    TranscodingJobHandle,
};
use ferrofin_traits::net::{AuthService, AuthorizationContext, RequestContext};
use ferrofin_traits::options::{AuthorizationInfo, InternalItemsQuery};
use rstest::rstest;
use tower::ServiceExt;
use uuid::Uuid;

const ITEM_ID: Uuid = Uuid::from_u128(0x00B1_0001);

/// The last request the fake HLS manager was asked to serve (for assertions).
#[derive(Default)]
struct Recorded {
    last: Mutex<Option<HlsStreamRequest>>,
    stopped: Mutex<Vec<(Option<String>, Option<String>)>>,
    resolved: Mutex<Vec<(String, bool, Option<String>)>>,
    stream_bytes: std::sync::atomic::AtomicUsize,
    stream_completed: std::sync::atomic::AtomicUsize,
}

/// A fake [`HlsStreamManager`] that returns canned playlists and serves a real
/// temp file for segment/legacy routes.
struct FakeHls {
    /// The temp file every segment/legacy/transcode route serves.
    served_path: String,
    rec: Arc<Recorded>,
    /// When set, every method fails with this error (drives the error paths).
    fail: Option<ServiceError>,
    /// The transcode job [`HlsStreamManager::get_transcoding_job`] finds for
    /// its play session.
    running: Option<TranscodingJobHandle>,
}

impl FakeHls {
    fn served(&self, ct: &str) -> Result<ServedFile, ServiceError> {
        if let Some(e) = &self.fail {
            return Err(clone_err(e));
        }
        Ok(ServedFile {
            path: self.served_path.clone(),
            content_type: ct.to_owned(),
            progress: Some(Arc::new(RecordingStream(Arc::clone(&self.rec)))),
            progressive_range: None,
        })
    }
    fn playlist(&self, body: &str) -> Result<String, ServiceError> {
        if let Some(e) = &self.fail {
            return Err(clone_err(e));
        }
        Ok(body.to_owned())
    }
}

/// `ServiceError` is not `Clone`; reproduce the variant we use in tests.
fn clone_err(e: &ServiceError) -> ServiceError {
    match e {
        ServiceError::NotFound(m) => ServiceError::NotFound(m.clone()),
        ServiceError::InvalidInput(m) => ServiceError::InvalidInput(m.clone()),
        ServiceError::Busy {
            message,
            retry_after_secs,
        } => ServiceError::busy(message.clone(), *retry_after_secs),
        other => ServiceError::NotFound(format!("{other:?}")),
    }
}

struct RecordingStream(Arc<Recorded>);
impl ferrofin_traits::media_encoding::TranscodeStreamProgress for RecordingStream {
    fn add_bytes(&self, bytes: usize) {
        self.0
            .stream_bytes
            .fetch_add(bytes, std::sync::atomic::Ordering::SeqCst);
    }
    fn complete(&self) {
        self.0
            .stream_completed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn has_exited(&self) -> bool {
        true
    }
    fn is_progressive(&self) -> bool {
        false
    }
}

#[async_trait]
impl HlsStreamManager for FakeHls {
    async fn master_playlist(
        &self,
        request: &HlsStreamRequest,
        _is_audio: bool,
    ) -> Result<String, ServiceError> {
        *self.rec.last.lock().unwrap() = Some(request.clone());
        self.playlist("#EXTM3U\n#MASTER\n")
    }

    async fn variant_playlist(
        &self,
        request: &HlsStreamRequest,
        _is_audio: bool,
    ) -> Result<String, ServiceError> {
        *self.rec.last.lock().unwrap() = Some(request.clone());
        self.playlist("#EXTM3U\n#VARIANT\n")
    }

    async fn live_playlist(&self, request: &HlsStreamRequest) -> Result<String, ServiceError> {
        *self.rec.last.lock().unwrap() = Some(request.clone());
        self.playlist("#EXTM3U\n#LIVE\n")
    }

    async fn dynamic_segment(
        &self,
        request: &HlsStreamRequest,
        _segment_id: i32,
        _is_audio: bool,
    ) -> Result<ServedFile, ServiceError> {
        *self.rec.last.lock().unwrap() = Some(request.clone());
        self.served("video/mp2t")
    }

    async fn resolve_transcode_file(
        &self,
        file_name: &str,
        require_m3u8: bool,
        playlist_id: Option<&str>,
    ) -> Result<ServedFile, ServiceError> {
        self.rec.resolved.lock().unwrap().push((
            file_name.to_owned(),
            require_m3u8,
            playlist_id.map(ToOwned::to_owned),
        ));
        self.served(if require_m3u8 {
            "application/vnd.apple.mpegurl"
        } else {
            "video/mp2t"
        })
    }

    async fn transcode_stream(
        &self,
        request: &HlsStreamRequest,
        _is_audio: bool,
    ) -> Result<ServedFile, ServiceError> {
        *self.rec.last.lock().unwrap() = Some(request.clone());
        self.served("video/mp4")
    }

    async fn transcode_stream_with_range(
        &self,
        request: &HlsStreamRequest,
        _is_audio: bool,
        range_start: Option<u64>,
    ) -> Result<ServedFile, ServiceError> {
        let mut file = self.transcode_stream(request, false).await?;
        if let Some(start) = range_start {
            file.progressive_range = Some(ferrofin_traits::media_encoding::ProgressiveRange {
                start,
                file_offset: start,
            });
        }
        Ok(file)
    }

    async fn stop_encoding(&self, request: &HlsStreamRequest) -> Result<(), ServiceError> {
        if let Some(e) = &self.fail {
            return Err(clone_err(e));
        }
        self.rec
            .stopped
            .lock()
            .unwrap()
            .push((request.device_id.clone(), request.play_session_id.clone()));
        Ok(())
    }

    async fn stop_encoding_awaiting_deletion(
        &self,
        _request: &HlsStreamRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!("StopEncodingProcess does not await KillTranscodingJobs")
    }

    async fn ping_transcoding_job(
        &self,
        play_session_id: &str,
        _is_user_paused: Option<bool>,
    ) -> Result<(), ServiceError> {
        if let Some(e) = &self.fail {
            return Err(clone_err(e));
        }
        if play_session_id.trim().is_empty() {
            return Err(ServiceError::invalid_input("playSessionId is empty"));
        }
        Ok(())
    }
    async fn get_transcoding_job(
        &self,
        play_session_id: &str,
    ) -> Result<Option<TranscodingJobHandle>, ServiceError> {
        Ok(self.running.clone().filter(|job| {
            job.play_session_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(play_session_id))
        }))
    }
}

/// A fake [`AttachmentExtractor`] returning a file of fixed bytes + MIME.
struct FakeAttachments {
    mime: Option<String>,
    data: Vec<u8>,
}

#[async_trait]
impl AttachmentExtractor for FakeAttachments {
    async fn get_attachment(
        &self,
        _item_id: Uuid,
        _media_source_id: &str,
        _attachment_stream_index: i32,
    ) -> Result<ExtractedAttachment, ServiceError> {
        Ok(ExtractedAttachment {
            attachment: MediaAttachment {
                codec: None,
                codec_tag: None,
                comment: None,
                index: 0,
                file_name: Some("font.ttf".to_owned()),
                mime_type: self.mime.clone(),
                delivery_url: None,
            },
            file: OpenedFile {
                path: "font.ttf".to_owned(),
                length: self.data.len() as u64,
                reader: Box::new(std::io::Cursor::new(self.data.clone())),
            },
        })
    }

    async fn extract_all_attachments(
        &self,
        _input_file: &str,
        _media_source: &ferrofin_model::dto::MediaSourceInfo,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
}

/// An [`AuthService`]/[`AuthorizationContext`] that authenticates any request.
fn ok_auth() -> FixedAuth {
    FixedAuth(ok_auth_info())
}

/// The authorization every request resolves to: authenticated, carrying the
/// presented token (the master playlist embeds it as `ApiKey`).
fn ok_auth_info() -> AuthorizationInfo {
    AuthorizationInfo {
        token: Some(ferrofin_model::secret::Secret::new("token")),
        user_policy: Some(Arc::new(ferrofin_model::users::UserPolicy {
            enable_video_playback_transcoding: false,
            enable_audio_playback_transcoding: false,
            enable_playback_remuxing: false,
            // Upstream's default, so a remote peer reaches the route.
            enable_remote_access: true,
            ..ferrofin_model::users::UserPolicy::default()
        })),
        is_authenticated: true,
        ..ferrofin_api::test_support::authenticated_user_info()
    }
}

/// A [`LibraryManager`] whose `get_item_by_id` returns a present item (or `None`
/// when `present` is false), used only by the attachment route.
struct ItemLibrary {
    present: bool,
}

#[async_trait]
impl LibraryManager for ItemLibrary {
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
        Ok(self.present.then(|| minimal_base_item(id, "clip", "Movie")))
    }
    async fn query_items(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_item_ids(&self, _query: &InternalItemsQuery) -> Result<Vec<Uuid>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_item_list(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_latest_item_list(
        &self,
        _query: &InternalItemsQuery,
        _collection_type: ferrofin_model::data::CollectionType,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        unimplemented!("unused")
    }
    async fn update_items(
        &self,
        _items: &[BaseItemEntity],
        _parent_id: Option<Uuid>,
    ) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    async fn delete_item(
        &self,
        _id: Uuid,
        _options: &ferrofin_traits::options::DeleteOptions,
    ) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    async fn get_people(
        &self,
        _query: &ferrofin_traits::options::InternalPeopleQuery,
    ) -> Result<Vec<ferrofin_db::entities::base_items::PeopleEntity>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_people_names(
        &self,
        _query: &ferrofin_traits::options::InternalPeopleQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_count(&self, _query: &InternalItemsQuery) -> Result<i32, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_item_counts(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_genres(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_studios(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_artists(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_music_genres(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_album_artists(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ferrofin_traits::persistence::ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_query_filters_legacy(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_media_stream_languages(
        &self,
        _stream_type: ferrofin_model::entities::MediaStreamType,
        _query: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!("unused")
    }
    async fn queue_library_scan(&self) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
}

/// An RAII temp file the segment/legacy routes serve.
struct TempFile {
    path: String,
}
impl TempFile {
    fn new() -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!("ferrofin-hls-{}.ts", Uuid::new_v4()));
        std::fs::write(&p, b"SEGMENT-BYTES").unwrap();
        Self {
            path: p.to_string_lossy().into_owned(),
        }
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A [`MediaSourceManager`] holding these static sources. With none, the
/// direct-play handlers `404` and fall through to the transcode branch.
struct StaticSources(Vec<ferrofin_model::dto::MediaSourceInfo>);

#[async_trait]
impl ferrofin_traits::library::MediaSourceManager for StaticSources {
    async fn get_media_streams(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaStream>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_media_attachments(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<MediaAttachment>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_playback_media_sources(
        &self,
        _item_id: Uuid,
        _user_id: Uuid,
        _allow_media_probe: bool,
        _enable_path_substitution: bool,
    ) -> Result<Vec<ferrofin_model::dto::MediaSourceInfo>, ServiceError> {
        // What the stream routes read: the static sources.
        Ok(self.0.clone())
    }
    async fn get_static_media_sources(
        &self,
        _item_id: Uuid,
        _enable_path_substitution: bool,
        _user_id: Option<Uuid>,
    ) -> Result<Vec<ferrofin_model::dto::MediaSourceInfo>, ServiceError> {
        // No direct-playable source → the handler's `404` branch → transcode.
        Ok(self.0.clone())
    }
    async fn open_live_stream(
        &self,
        _request: &ferrofin_model::media_info::LiveStreamRequest,
    ) -> Result<ferrofin_model::dto::MediaSourceInfo, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_live_stream(
        &self,
        _id: &str,
    ) -> Result<ferrofin_model::dto::MediaSourceInfo, ServiceError> {
        unimplemented!("unused")
    }
    async fn close_live_stream(&self, _id: &str) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
}

/// Builds a router whose HLS seam is `hls` and library is `library`, with OK auth.
fn router_with(
    hls: Arc<dyn HlsStreamManager>,
    attachments: Arc<dyn AttachmentExtractor>,
    library: Arc<dyn LibraryManager>,
) -> axum::Router {
    create_router(build_state(hls, attachments, library))
}

/// Like [`router_with`] but with a media-source manager that yields no static
/// sources, so the direct-play stream routes fall through to transcode.
fn router_no_static(hls: Arc<dyn HlsStreamManager>) -> axum::Router {
    router_no_static_with_auth(hls, Arc::new(ok_auth()))
}

fn router_no_static_with_auth(
    hls: Arc<dyn HlsStreamManager>,
    auth: Arc<impl AuthService + AuthorizationContext + 'static>,
) -> axum::Router {
    router_with_sources(hls, auth, Vec::new())
}

/// Like [`router_no_static_with_auth`], with these static sources.
fn router_with_sources(
    hls: Arc<dyn HlsStreamManager>,
    auth: Arc<impl AuthService + AuthorizationContext + 'static>,
    sources: Vec<ferrofin_model::dto::MediaSourceInfo>,
) -> axum::Router {
    use ferrofin_api::test_support as t;
    let app = AppState::new(
        Arc::new(ItemLibrary { present: true }),
        Arc::new(t::FakeUsers),
        Arc::new(t::FakeUserViews),
        Arc::new(t::FakeUserData),
        Arc::new(StaticSources(sources)),
        Arc::new(t::FakeSessions),
        Arc::new(t::FakeSystem),
        Arc::new(t::FakeAppHost),
        Arc::new(t::FakeConfig),
        Arc::new(t::FakeProviders),
        Arc::new(t::FakeMusic),
        Arc::new(t::FakeSimilarItems),
        Arc::new(t::FakeSearch),
        Arc::new(t::FakeDto),
        auth.clone(),
        auth,
        Arc::new(t::FakeQuickConnect),
        Arc::new(t::FakePlaylists),
        Arc::new(t::FakeCollections),
        Arc::new(t::FakeTvSeries),
        Arc::new(t::FakeSubtitles),
        Arc::new(t::FakeLyrics),
        Arc::new(t::FakeMediaSegments),
        Arc::new(t::FakeTrickplay),
        Arc::new(t::FakeDevices),
        Arc::new(t::FakeClientEventLogger),
        Arc::new(t::FakeApiKeys),
        Arc::new(t::FakeLocalization),
        Arc::new(t::FakeDisplayPreferences),
        Arc::new(t::FakeActivity),
        Arc::new(t::FakeFileSystem),
        Arc::new(t::FakeTasks),
    )
    .with_media_encoding(
        hls,
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
    );
    create_router(app)
}

/// Assembles an [`AppState`] with OK auth, the given library, and the media
/// seams; every other manager is a panicking fake (unused by these routes).
fn build_state(
    hls: Arc<dyn HlsStreamManager>,
    attachments: Arc<dyn AttachmentExtractor>,
    library: Arc<dyn LibraryManager>,
) -> AppState {
    use ferrofin_api::test_support as t;
    AppState::new(
        library,
        Arc::new(t::FakeUsers),
        Arc::new(t::FakeUserViews),
        Arc::new(t::FakeUserData),
        Arc::new(t::FakeMediaSources),
        Arc::new(t::FakeSessions),
        Arc::new(t::FakeSystem),
        Arc::new(t::FakeAppHost),
        Arc::new(t::FakeConfig),
        Arc::new(t::FakeProviders),
        Arc::new(t::FakeMusic),
        Arc::new(t::FakeSimilarItems),
        Arc::new(t::FakeSearch),
        Arc::new(t::FakeDto),
        Arc::new(ok_auth()),
        Arc::new(ok_auth()),
        Arc::new(t::FakeQuickConnect),
        Arc::new(t::FakePlaylists),
        Arc::new(t::FakeCollections),
        Arc::new(t::FakeTvSeries),
        Arc::new(t::FakeSubtitles),
        Arc::new(t::FakeLyrics),
        Arc::new(t::FakeMediaSegments),
        Arc::new(t::FakeTrickplay),
        Arc::new(t::FakeDevices),
        Arc::new(t::FakeClientEventLogger),
        Arc::new(t::FakeApiKeys),
        Arc::new(t::FakeLocalization),
        Arc::new(t::FakeDisplayPreferences),
        Arc::new(t::FakeActivity),
        Arc::new(t::FakeFileSystem),
        Arc::new(t::FakeTasks),
    )
    .with_media_encoding(hls, attachments)
}

/// An authorization context that rejects everything, so a route's auth gate is
/// observable: with [`ok_auth`] every extractor succeeds and a missing gate looks
/// identical to a present one.
struct DenyAuth;

#[async_trait]
impl AuthorizationContext for DenyAuth {
    async fn get_authorization_info(
        &self,
        _request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        Ok(AuthorizationInfo::default())
    }
}

#[async_trait]
impl AuthService for DenyAuth {
    async fn authenticate(
        &self,
        _request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        Err(ServiceError::unauthorized("no token"))
    }
}

/// Authenticates a request carrying a token, in the `Authorization` header or
/// the `ApiKey` query parameter, and leaves any other anonymous.
struct ApiKeyOrHeaderAuth;

impl ApiKeyOrHeaderAuth {
    fn resolve(request: &RequestContext) -> Option<AuthorizationInfo> {
        let in_query = request
            .query_string
            .as_deref()
            .is_some_and(|query| query.split('&').any(|pair| pair == "ApiKey=token"));
        (in_query || request.header("Authorization").is_some()).then(ok_auth_info)
    }
}

#[async_trait]
impl AuthorizationContext for ApiKeyOrHeaderAuth {
    async fn get_authorization_info(
        &self,
        request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        Ok(Self::resolve(request).unwrap_or_default())
    }
}

#[async_trait]
impl AuthService for ApiKeyOrHeaderAuth {
    async fn authenticate(
        &self,
        request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        Self::resolve(request).ok_or_else(|| ServiceError::unauthorized("no token"))
    }
}

/// Like [`build_state`] but with an auth service that rejects every request, so
/// a route's auth gate becomes observable.
fn router_denying_auth(hls: Arc<dyn HlsStreamManager>) -> axum::Router {
    use ferrofin_api::test_support as t;
    let app = AppState::new(
        Arc::new(ItemLibrary { present: true }),
        Arc::new(t::FakeUsers),
        Arc::new(t::FakeUserViews),
        Arc::new(t::FakeUserData),
        Arc::new(t::FakeMediaSources),
        Arc::new(t::FakeSessions),
        Arc::new(t::FakeSystem),
        Arc::new(t::FakeAppHost),
        Arc::new(t::FakeConfig),
        Arc::new(t::FakeProviders),
        Arc::new(t::FakeMusic),
        Arc::new(t::FakeSimilarItems),
        Arc::new(t::FakeSearch),
        Arc::new(t::FakeDto),
        Arc::new(DenyAuth),
        Arc::new(DenyAuth),
        Arc::new(t::FakeQuickConnect),
        Arc::new(t::FakePlaylists),
        Arc::new(t::FakeCollections),
        Arc::new(t::FakeTvSeries),
        Arc::new(t::FakeSubtitles),
        Arc::new(t::FakeLyrics),
        Arc::new(t::FakeMediaSegments),
        Arc::new(t::FakeTrickplay),
        Arc::new(t::FakeDevices),
        Arc::new(t::FakeClientEventLogger),
        Arc::new(t::FakeApiKeys),
        Arc::new(t::FakeLocalization),
        Arc::new(t::FakeDisplayPreferences),
        Arc::new(t::FakeActivity),
        Arc::new(t::FakeFileSystem),
        Arc::new(t::FakeTasks),
    )
    .with_media_encoding(
        hls,
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
    );
    create_router(app)
}

fn ok_hls(served_path: &str, rec: Arc<Recorded>) -> Arc<FakeHls> {
    Arc::new(FakeHls {
        served_path: served_path.to_owned(),
        rec,
        fail: None,
        running: None,
    })
}

fn authed(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", "Bearer token")
        .body(Body::empty())
        .unwrap()
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn every_planning_route_carries_trusted_playback_permissions() {
    use ferrofin_traits::library::PlaybackPermissions;
    let temp = tempfile::NamedTempFile::new().unwrap();
    let rec = Arc::new(Recorded::default());
    let router = router_no_static(ok_hls(temp.path().to_str().unwrap(), rec.clone()));
    for route in [
        "Videos/ITEM/master.m3u8",
        "Videos/ITEM/main.m3u8",
        "Videos/ITEM/live.m3u8",
        "Audio/ITEM/master.m3u8",
        "Audio/ITEM/main.m3u8",
        "Videos/ITEM/hls1/main/0.ts",
        "Audio/ITEM/hls1/main/0.ts",
        "Videos/ITEM/stream.ts",
        "Audio/ITEM/stream.aac",
    ] {
        // Each route's `[Required]` members (`CheckModel` refuses without).
        let required = if route.ends_with("master.m3u8") {
            "&MediaSourceId=source"
        } else if route.contains("/hls1/") {
            "&RuntimeTicks=0&ActualSegmentLengthTicks=0"
        } else {
            ""
        };
        let uri = format!(
            "/{}?EnableVideoPlaybackTranscoding=true&EnableAudioPlaybackTranscoding=true&EnablePlaybackRemuxing=true{required}",
            route.replace("ITEM", &ITEM_ID.to_string())
        );
        let response = router.clone().oneshot(authed("GET", &uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let request = rec.last.lock().unwrap().clone().unwrap();
        // Query parameters cannot replace the saved policy. The restricted
        // test user's policy is still carried on every route, including segments.
        assert_eq!(
            request.playback_permissions,
            Some(PlaybackPermissions {
                video_transcoding: false,
                audio_transcoding: false,
                remuxing: false,
            }),
            "{uri}"
        );
    }
}

/// The routes that start a transcode, each with its `[Required]` members.
fn starting_routes() -> [String; 5] {
    [
        "Videos/ITEM/live.m3u8?x=1",
        "Videos/ITEM/hls1/main/0.ts?RuntimeTicks=0&ActualSegmentLengthTicks=0",
        "Audio/ITEM/hls1/main/0.ts?RuntimeTicks=0&ActualSegmentLengthTicks=0",
        "Videos/ITEM/stream.ts?x=1",
        "Audio/ITEM/stream.aac?x=1",
    ]
    .map(|route| format!("/{}", route.replace("ITEM", &ITEM_ID.to_string())))
}

/// An API key: authenticated, with no user behind it.
fn userless_api_key_auth() -> FixedAuth {
    FixedAuth(AuthorizationInfo {
        token: Some(ferrofin_model::secret::Secret::new("key")),
        is_api_key: true,
        is_authenticated: true,
        ..AuthorizationInfo::default()
    })
}

/// The transcode caps count the user the authorization names, through every
/// way a request is built. A `UserId` in the query is the client's own word
/// and must not move a job onto another account's count.
#[rstest]
#[case::signed_in(false)]
#[case::api_key(true)]
#[tokio::test]
async fn a_transcode_is_the_authorizations_user_never_the_querys(#[case] api_key: bool) {
    let temp = tempfile::NamedTempFile::new().unwrap();
    let rec = Arc::new(Recorded::default());
    let hls = ok_hls(temp.path().to_str().unwrap(), rec.clone());
    let (router, expected) = if api_key {
        (
            router_no_static_with_auth(hls, Arc::new(userless_api_key_auth())),
            None,
        )
    } else {
        (router_no_static(hls), Some(ok_auth_info().user_id()))
    };
    let claimed = Uuid::from_u128(0xB0B);
    for route in starting_routes() {
        *rec.last.lock().unwrap() = None;
        let uri = format!("{route}&UserId={claimed}");
        let response = router.clone().oneshot(authed("GET", &uri)).await.unwrap();
        let status = response.status();
        let request = rec.last.lock().unwrap().clone();
        let request = request.unwrap_or_else(|| panic!("{uri} reached no manager: {status}"));
        assert_eq!(request.user_id, expected, "{uri}");
    }
}

/// Everything logged at `debug` and above while a test runs.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// Captures this thread's events until the guard drops.
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(move || writer.clone())
                .finish(),
        )
    }

    /// The lines captured so far at `level`.
    fn lines(&self, level: &str) -> Vec<String> {
        let log = String::from_utf8(self.0.lock().expect("log").clone()).expect("utf-8");
        log.lines()
            .filter(|line| line.contains(&format!(" {level} ")))
            .map(str::to_owned)
            .collect()
    }
}

/// A refused transcode reaches the client as 503 with its wait, on every
/// route that starts one, and a client can read why. It is load shedding,
/// logged at `debug` only, so a refused client's retries write no error
/// lines (gl-904).
#[tokio::test]
async fn a_refused_transcode_answers_503_with_retry_after() {
    let captured = Captured::default();
    let _guard = captured.install();
    let hls = Arc::new(FakeHls {
        served_path: "/unused".to_owned(),
        rec: Arc::new(Recorded::default()),
        fail: Some(ServiceError::busy("at the limit", 10)),
        running: None,
    });
    let router = router_no_static(hls);
    let starting = starting_routes();
    for route in &starting {
        let response = router.clone().oneshot(authed("GET", route)).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{route}"
        );
        assert_eq!(response.headers()["retry-after"], "10", "{route}");
        let body = body_string(response).await;
        assert_eq!(body, r#""at the limit""#, "{route}");
    }
    for level in ["INFO", "WARN", "ERROR"] {
        assert_eq!(captured.lines(level), Vec::<String>::new(), "{level}");
    }
    let shed = captured
        .lines("DEBUG")
        .iter()
        .filter(|l| l.contains("request shed"))
        .count();
    assert_eq!(shed, starting.len(), "one debug line per refusal");
}

/// The audio HLS routes encode to `audioBitRate ?? maxStreamingBitrate`
/// (`DynamicHlsController`'s audio actions); the video ones never read the cap.
#[tokio::test]
async fn audio_hls_routes_encode_to_the_streaming_bitrate_cap() {
    let temp = tempfile::NamedTempFile::new().unwrap();
    let rec = Arc::new(Recorded::default());
    let router = router_no_static(ok_hls(temp.path().to_str().unwrap(), rec.clone()));
    let segment = "&RuntimeTicks=0&ActualSegmentLengthTicks=0";
    for (route, query, expected) in [
        (
            "Audio/ITEM/master.m3u8",
            "MaxStreamingBitrate=192000&MediaSourceId=s",
            Some(192_000),
        ),
        (
            "Audio/ITEM/main.m3u8",
            "maxStreamingBitrate=192000",
            Some(192_000),
        ),
        (
            "Audio/ITEM/hls1/main/0.ts",
            "maxStreamingBitrate=192000",
            Some(192_000),
        ),
        (
            "Audio/ITEM/main.m3u8",
            "maxStreamingBitrate=192000&audioBitRate=96000",
            Some(96_000),
        ),
        ("Videos/ITEM/main.m3u8", "maxStreamingBitrate=192000", None),
    ] {
        let extra = if route.contains("/hls1/") {
            segment
        } else {
            ""
        };
        let uri = format!(
            "/{}?{query}{extra}",
            route.replace("ITEM", &ITEM_ID.to_string())
        );
        let response = router.clone().oneshot(authed("GET", &uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let request = rec.last.lock().unwrap().clone().unwrap();
        assert_eq!(request.audio_bitrate, expected, "{uri}");
    }
}

#[tokio::test]
async fn hls_binds_first_scalars_and_forwards_the_original_query() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nonexistent", rec.clone()),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let raw = "DEVICEID=first&deviceId=second&MaxWidth=1280&maxwidth=bad&VideoBitRate=1000000&videobitrate=bad&mediaSourceId=src";
    let response = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/master.m3u8?{raw}"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let request = rec.last.lock().unwrap().clone().unwrap();
    assert_eq!(request.device_id.as_deref(), Some("first"));
    assert_eq!(request.max_width, Some(1280));
    assert_eq!(request.video_bitrate, Some(1_000_000));
    assert_eq!(request.query_string, format!("?{raw}"));
}

#[tokio::test]
async fn video_master_playlist_returns_m3u8() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nonexistent", rec.clone()),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!(
                "/Videos/{ITEM_ID}/master.m3u8?deviceId=dev1&playSessionId=s1&mediaSourceId=src9"
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/vnd.apple.mpegurl"
    );
    let last = rec.last.lock().unwrap().clone().unwrap();
    assert_eq!(last.item_id, ITEM_ID);
    assert_eq!(last.device_id.as_deref(), Some("dev1"));
    assert_eq!(last.play_session_id.as_deref(), Some("s1"));
    assert_eq!(last.media_source_id.as_deref(), Some("src9"));
    assert!(last.query_string.starts_with('?'));
    // The HTTP-context inputs `DynamicHlsHelper` reads: the session token (for
    // the subtitle/trickplay `ApiKey`), the peer locality (none in a oneshot
    // → not local), and the master route's DTO defaults.
    assert_eq!(last.api_key.as_deref(), Some("token"));
    assert!(!last.is_in_local_network);
    assert!(!last.enable_subtitles_in_manifest);
    assert!(!last.enable_adaptive_bitrate_streaming);
    assert!(last.enable_trickplay);
    // `GetMasterPlaylistInternal` stamps `Expires: 0` on every master response.
    assert_eq!(resp.headers().get("expires").unwrap(), "0");
    let body = body_string(resp).await;
    assert!(body.contains("#MASTER"));
}

/// `DynamicHlsHelper` decides locality from `GetNormalizedRemoteIP()` (the
/// client behind a known proxy) with `INetworkManager.IsInLocalNetwork` (the
/// configured LAN subnets), not from the raw TCP peer and a fixed private
/// range: a client behind the proxy is remote, a private address outside the
/// configured subnets is remote, and a connection with no peer address is
/// not local.
#[tokio::test]
async fn master_playlist_locality_follows_the_network_policy() {
    let config = ferrofin_networking::NetworkConfiguration {
        known_proxies: vec!["10.0.0.1".to_owned()],
        local_network_subnets: vec!["192.168.50.0/24".to_owned()],
        ..ferrofin_networking::NetworkConfiguration::default()
    };
    let rec = Arc::new(Recorded::default());
    let state = build_state(
        ok_hls("/nonexistent", rec.clone()),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    )
    .with_network(Arc::new(std::sync::RwLock::new(
        ferrofin_networking::NetworkManager::with_defaults(config, ""),
    )));
    let router = create_router(state);
    for (peer, forwarded, local) in [
        (Some("10.0.0.1:5000"), Some("203.0.113.9"), false),
        (Some("192.168.1.5:5000"), None, false),
        (Some("192.168.50.7:5000"), None, true),
        (Some("10.0.0.1:5000"), Some("192.168.50.7"), true),
        (None, None, false),
    ] {
        let mut request = authed(
            "GET",
            &format!(
                "/Videos/{ITEM_ID}/master.m3u8?deviceId=dev1&playSessionId=s1&mediaSourceId=src9"
            ),
        );
        if let Some(peer) = peer {
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                peer.parse::<std::net::SocketAddr>().expect("peer"),
            ));
        }
        if let Some(forwarded) = forwarded {
            request
                .headers_mut()
                .insert("X-Forwarded-For", forwarded.parse().expect("header value"));
        }
        let resp = router.clone().oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let last = rec.last.lock().unwrap().clone().unwrap();
        assert_eq!(
            last.is_in_local_network, local,
            "peer {peer:?} forwarded {forwarded:?}"
        );
    }
}

/// The contract spells the caps `videoBitRate`/`audioBitRate` and the manifest
/// flags `enableAdaptiveBitrateStreaming`/`enableTrickplay`; all reach the seam.
#[tokio::test]
async fn video_master_playlist_parses_contract_spellings() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nonexistent", rec.clone()),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!(
                "/Videos/{ITEM_ID}/master.m3u8?mediaSourceId=src&videoBitRate=1000000&audioBitRate=128000&\
                 enableAdaptiveBitrateStreaming=true&enableTrickplay=false&\
                 enableSubtitlesInManifest=true&subtitleStreamIndex=3&subtitleMethod=Hls&\
                 profile=high&level=41&framerate=30&width=640&height=360&minSegments=2&\
                 transcodeReasons=ContainerNotSupported"
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let last = rec.last.lock().unwrap().clone().unwrap();
    assert_eq!(last.video_bitrate, Some(1_000_000));
    assert_eq!(last.audio_bitrate, Some(128_000));
    assert!(last.enable_adaptive_bitrate_streaming);
    assert!(!last.enable_trickplay);
    assert!(last.enable_subtitles_in_manifest);
    assert_eq!(last.subtitle_stream_index, Some(3));
    assert_eq!(last.subtitle_method.as_deref(), Some("Hls"));
    assert_eq!(last.profile.as_deref(), Some("high"));
    assert_eq!(last.level.as_deref(), Some("41"));
    assert_eq!(last.framerate, Some(30.0));
    assert_eq!((last.width, last.height), (Some(640), Some(360)));
    assert_eq!(last.min_segments, Some(2));
    assert_eq!(
        last.transcode_reasons.as_deref(),
        Some("ContainerNotSupported")
    );
}

#[tokio::test]
async fn video_master_head_is_ok() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nope", rec),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "HEAD",
            &format!("/Videos/{ITEM_ID}/master.m3u8?mediaSourceId=src"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // A HEAD answers with the playlist MIME, `Expires: 0`, and no body
    // (`new FileContentResult(Array.Empty<byte>(), playlist mime)`).
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/vnd.apple.mpegurl"
    );
    assert_eq!(resp.headers().get("expires").unwrap(), "0");
    assert_eq!(body_string(resp).await, "");
}

#[tokio::test]
async fn video_main_and_live_and_audio_playlists() {
    let rec = Arc::new(Recorded::default());
    let attachments: Arc<dyn AttachmentExtractor> = Arc::new(FakeAttachments {
        mime: None,
        data: vec![],
    });
    for (uri, marker) in [
        (format!("/Videos/{ITEM_ID}/main.m3u8"), "#VARIANT"),
        (format!("/Videos/{ITEM_ID}/live.m3u8"), "#LIVE"),
        (
            format!("/Audio/{ITEM_ID}/master.m3u8?mediaSourceId=src"),
            "#MASTER",
        ),
        (format!("/Audio/{ITEM_ID}/main.m3u8"), "#VARIANT"),
    ] {
        let router = router_with(
            ok_hls("/nope", rec.clone()),
            attachments.clone(),
            Arc::new(ItemLibrary { present: true }),
        );
        let resp = router.oneshot(authed("GET", &uri)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "uri {uri}");
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/vnd.apple.mpegurl"
        );
        assert!(body_string(resp).await.contains(marker), "uri {uri}");
        // `GetLiveHlsStream` defaults `EnableSubtitlesInManifest` to true;
        // every other route's DTO defaults it to false.
        let last = rec.last.lock().unwrap().clone().unwrap();
        assert_eq!(
            last.enable_subtitles_in_manifest,
            uri.ends_with("live.m3u8"),
            "uri {uri}"
        );
    }
}

#[tokio::test]
async fn dynamic_video_segment_serves_file_with_seam_content_type() {
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls(&tmp.path, rec),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/hls1/main/3.ts?runtimeTicks=0&actualSegmentLengthTicks=0"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("content-type").unwrap(), "video/mp2t");
    assert_eq!(body_string(resp).await, "SEGMENT-BYTES");
}

#[tokio::test]
async fn dynamic_audio_segment_serves_file() {
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls(&tmp.path, rec),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Audio/{ITEM_ID}/hls1/main/0.aac?runtimeTicks=0&actualSegmentLengthTicks=0"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_string(resp).await, "SEGMENT-BYTES");
}

#[tokio::test]
async fn bad_segment_id_is_400() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nope", rec),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/hls1/main/notanint"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// What ASP.NET's model state files against a parameter.
#[derive(Debug, Clone, Copy)]
enum Complaint {
    /// The value fails `EncodingHelper.ContainerValidationRegexStr`.
    Container,
    /// The value fails `EncodingHelper.LevelValidationRegexStr`.
    Level,
    /// A `[Required]` value is blank.
    Required,
}

impl Complaint {
    /// The complaint, verbatim from Jellyfin 12.4.
    fn message(self, name: &str) -> String {
        match self {
            Self::Container => format!(
                r"The field {name} must match the regular expression '^[a-zA-Z0-9\-\._,|]{{0,40}}$'."
            ),
            Self::Level => format!(
                r"The field {name} must match the regular expression '-?[0-9]+(?:\.[0-9]+)?'."
            ),
            Self::Required => format!("The {name} field is required."),
        }
    }
}

/// A router over a present item whose HLS seam records into `rec`.
fn pattern_router(rec: &Arc<Recorded>) -> axum::Router {
    router_with(
        ok_hls("/nope", Arc::clone(rec)),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    )
}

/// The segment query every `hls1` request needs (`[Required]` upstream).
const TICKS: &str = "runtimeTicks=1&actualSegmentLengthTicks=1";

/// `DynamicHlsController` binds `segmentContainer`, `audioCodec`,
/// `videoCodec` and `subtitleCodec` (and `container` on `live.m3u8` and the
/// `hls1` routes' `{container}`) with `ContainerValidationRegexStr`, and
/// `level` with `LevelValidationRegexStr`: a value failing its pattern is
/// the model-state `400` naming every failing parameter, before the item is
/// looked up or a playlist or segment is made. Each body is the one stock
/// Jellyfin 12.4 answered, `traceId` aside.
#[rstest]
#[case::master_line_break(
    "/Videos/{id}/master.m3u8?mediaSourceId=src&segmentContainer=ts%0A",
    &[("segmentContainer", Complaint::Container)]
)]
#[case::master_any_key_case(
    "/Videos/{id}/master.m3u8?mediaSourceId=src&SegmentContainer=%20mp4",
    &[("segmentContainer", Complaint::Container)]
)]
#[case::master_every_codec(
    "/Videos/{id}/master.m3u8?mediaSourceId=src&audioCodec=a%24b&videoCodec=b%24c&subtitleCodec=c%24d",
    &[("audioCodec", Complaint::Container), ("videoCodec", Complaint::Container), ("subtitleCodec", Complaint::Container)]
)]
#[case::master_forty_one_characters(
    "/Videos/{id}/master.m3u8?mediaSourceId=src&segmentContainer=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    &[("segmentContainer", Complaint::Container)]
)]
#[case::master_first_value_binds(
    "/Videos/{id}/master.m3u8?mediaSourceId=src&segmentContainer=a%24b&segmentContainer=ts",
    &[("segmentContainer", Complaint::Container)]
)]
#[case::master_level(
    "/Videos/{id}/master.m3u8?mediaSourceId=src&level=1e1",
    &[("level", Complaint::Level)]
)]
#[case::variant(
    "/Videos/{id}/main.m3u8?segmentContainer=a%24b",
    &[("segmentContainer", Complaint::Container)]
)]
#[case::live_container(
    "/Videos/{id}/live.m3u8?container=a%24b",
    &[("container", Complaint::Container)]
)]
#[case::live_several(
    "/Videos/{id}/live.m3u8?segmentContainer=a%24b&videoCodec=x%24y&level=abc",
    &[("segmentContainer", Complaint::Container), ("videoCodec", Complaint::Container), ("level", Complaint::Level)]
)]
#[case::audio_master(
    "/Audio/{id}/master.m3u8?mediaSourceId=src&segmentContainer=a%24b",
    &[("segmentContainer", Complaint::Container)]
)]
#[case::audio_variant(
    "/Audio/{id}/main.m3u8?audioCodec=a%24b",
    &[("audioCodec", Complaint::Container)]
)]
#[case::video_segment_query(
    "/Videos/{id}/hls1/main/0.ts?{ticks}&segmentContainer=a%24b",
    &[("segmentContainer", Complaint::Container)]
)]
#[case::video_segment_route(
    "/Videos/{id}/hls1/main/0.a%24b?{ticks}",
    &[("container", Complaint::Container)]
)]
#[case::video_segment_route_and_query(
    "/Videos/{id}/hls1/main/0.a%24b?{ticks}&segmentContainer=c%24d",
    &[("container", Complaint::Container), ("segmentContainer", Complaint::Container)]
)]
#[case::video_segment_blank_route(
    "/Videos/{id}/hls1/main/0.%20?{ticks}",
    &[("container", Complaint::Required)]
)]
#[case::video_segment_blank_route_and_query(
    "/Videos/{id}/hls1/main/0.%20?{ticks}&segmentContainer=a%24b",
    &[("container", Complaint::Required), ("segmentContainer", Complaint::Container)]
)]
#[case::audio_segment(
    "/Audio/{id}/hls1/main/0.aac?{ticks}&subtitleCodec=a%24b&level=4.1.2",
    &[("subtitleCodec", Complaint::Container), ("level", Complaint::Level)]
)]
#[tokio::test]
async fn hls_routes_refuse_a_value_failing_its_pattern(
    #[case] uri: &str,
    #[case] failures: &[(&str, Complaint)],
) {
    let uri = uri
        .replace("{id}", &ITEM_ID.to_string())
        .replace("{ticks}", TICKS);
    let rec = Arc::new(Recorded::default());
    let response = pattern_router(&rec)
        .oneshot(authed("GET", &uri))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
    let errors: serde_json::Map<String, serde_json::Value> = failures
        .iter()
        .map(|(name, complaint)| {
            (
                (*name).to_owned(),
                serde_json::json!([complaint.message(name)]),
            )
        })
        .collect();
    assert_eq!(
        ferrofin_api::test_support::without_trace_id(
            serde_json::from_str::<serde_json::Value>(&body_string(response).await).unwrap()
        ),
        serde_json::json!({
            "type": "https://tools.ietf.org/html/rfc9110#section-15.5.1",
            "title": "One or more validation errors occurred.",
            "status": 400,
            "errors": errors,
        }),
        "{uri}"
    );
    assert!(rec.last.lock().unwrap().is_none(), "{uri} reached the seam");
}

/// What the pattern leaves alone, as Jellyfin 12.4 did: a `container` query on
/// the routes that declare no such parameter, a blank value (the binder's
/// `null`), a later repeat of a key, and values inside both patterns, on a
/// stream route too.
#[rstest]
#[case::master_container("/Videos/{id}/master.m3u8?mediaSourceId=src&container=a%24b")]
#[case::variant_container("/Videos/{id}/main.m3u8?container=a%24b")]
#[case::audio_master_container("/Audio/{id}/master.m3u8?mediaSourceId=src&container=a%24b")]
#[case::segment_container_query("/Videos/{id}/hls1/main/0.ts?{ticks}&container=a%24b")]
#[case::blank("/Videos/{id}/master.m3u8?mediaSourceId=src&segmentContainer=%20")]
#[case::later_repeat(
    "/Videos/{id}/master.m3u8?mediaSourceId=src&segmentContainer=ts&segmentContainer=a%24b"
)]
#[case::forty_characters(
    "/Videos/{id}/master.m3u8?mediaSourceId=src&segmentContainer=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
)]
#[case::levels("/Videos/{id}/live.m3u8?level=4.1&videoCodec=h264,hevc&audioCodec=aac|mp3")]
#[case::negative_level("/Audio/{id}/main.m3u8?level=-41&segmentContainer=mp4")]
#[case::stream_level("/Videos/{id}/stream?level=41&videoCodec=h264,hevc&container=mkv")]
#[tokio::test]
async fn hls_routes_pass_values_the_pattern_allows(#[case] uri: &str) {
    let uri = uri
        .replace("{id}", &ITEM_ID.to_string())
        .replace("{ticks}", TICKS);
    let rec = Arc::new(Recorded::default());
    let response = pattern_router(&rec)
        .oneshot(authed("GET", &uri))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
    assert!(
        rec.last.lock().unwrap().is_some(),
        "{uri} never reached the seam"
    );
}

/// A `HEAD` of the master playlist is refused the same way, and an
/// unauthenticated request still gets its `401` first.
#[tokio::test]
async fn hls_pattern_failures_follow_authorization() {
    let uri = format!("/Videos/{ITEM_ID}/master.m3u8?mediaSourceId=src&segmentContainer=a%24b");
    let rec = Arc::new(Recorded::default());
    let head = pattern_router(&rec)
        .oneshot(authed("HEAD", &uri))
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::BAD_REQUEST);
    let anonymous = router_denying_auth(ok_hls("/nope", Arc::clone(&rec)))
        .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    assert!(rec.last.lock().unwrap().is_none());
}

#[tokio::test]
async fn legacy_video_segment_and_playlist_and_audio() {
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let attachments: Arc<dyn AttachmentExtractor> = Arc::new(FakeAttachments {
        mime: None,
        data: vec![],
    });
    // Legacy video segment.
    let router = router_with(
        ok_hls(&tmp.path, rec.clone()),
        attachments.clone(),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed("GET", &format!("/Videos/{ITEM_ID}/hls/pl7/9.ts")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Legacy playlist (requires m3u8).
    let router = router_with(
        ok_hls(&tmp.path, rec.clone()),
        attachments.clone(),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/hls/pl7/stream.m3u8"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Legacy audio segment (.mp3).
    let router = router_with(
        ok_hls(&tmp.path, rec.clone()),
        attachments,
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Audio/{ITEM_ID}/hls/seg2/stream.mp3"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resolved = rec.resolved.lock().unwrap();
    // The video segment reconstructs `<segmentId><ext>` and names its
    // playlist; the playlist requires m3u8.
    assert_eq!(
        resolved.as_slice(),
        [
            ("9.ts".to_owned(), false, Some("pl7".to_owned())),
            ("pl7.m3u8".to_owned(), true, None),
            ("seg2.mp3".to_owned(), false, None),
        ]
    );
}

/// The legacy routes build the file name from the whole route value and the
/// path's extension (`string.Concat(segmentId, Path.GetExtension(Request.Path))`),
/// so a dotted id keeps its dots; the video segment splits
/// `{segmentId}.{segmentContainer}` at its last `.` and names its playlist. An
/// encoded slash stays `%2F`, as Kestrel leaves it, so the name stays one file
/// of the transcode folder.
#[rstest]
#[case::video_segment("/Videos/{id}/hls/pl.7/a.b.ts", "a.b.ts", false, Some("pl.7"))]
#[case::playlist("/Videos/{id}/hls/x.y/stream.m3u8", "x.y.m3u8", true, None)]
#[case::audio_mp3("/Audio/{id}/hls/s.2/stream.mp3", "s.2.mp3", false, None)]
#[case::audio_aac("/Audio/{id}/hls/s.2/stream.aac", "s.2.aac", false, None)]
#[case::video_slash(
    "/Videos/{id}/hls/a%2Fb/..%2F..%2Fx.ts",
    "..%2F..%2Fx.ts",
    false,
    Some("a%2Fb")
)]
#[case::playlist_slash("/Videos/{id}/hls/..%2Fx/stream.m3u8", "..%2Fx.m3u8", true, None)]
#[case::audio_slash("/Audio/{id}/hls/..%2Fx/stream.mp3", "..%2Fx.mp3", false, None)]
#[tokio::test]
async fn legacy_routes_bind_the_whole_route_value(
    #[case] template: &str,
    #[case] file_name: &str,
    #[case] require_m3u8: bool,
    #[case] playlist_id: Option<&str>,
) {
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls(&tmp.path, rec.clone()),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let uri = template.replace("{id}", &ITEM_ID.to_string());
    let resp = router.oneshot(authed("GET", &uri)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    assert_eq!(
        rec.resolved.lock().unwrap().as_slice(),
        [(
            file_name.to_owned(),
            require_m3u8,
            playlist_id.map(ToOwned::to_owned)
        )],
        "{uri}"
    );
}

/// `{segmentId}.{segmentContainer}` is an ASP.NET complex segment: a last
/// path segment without a `.`, or with nothing on one side of its last `.`,
/// matches no route upstream, an empty 404, and looks nothing up. Route
/// matching comes first, so a blank `{itemId}` or `{playlistId}` beside it is
/// no 400.
#[rstest]
#[case::no_dot("{id}/hls/pl7/9")]
#[case::no_segment_id("{id}/hls/pl7/.ts")]
#[case::no_container("{id}/hls/pl7/9.")]
#[case::blank_item_id("%20/hls/pl7/9")]
#[case::blank_playlist_id("{id}/hls/%20/9")]
#[tokio::test]
async fn legacy_video_segment_without_a_container_is_no_route(#[case] tail: &str) {
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls(&tmp.path, rec.clone()),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let uri = format!("/Videos/{}", tail.replace("{id}", &ITEM_ID.to_string()));
    let resp = router.oneshot(authed("GET", &uri)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(body.is_empty(), "{uri}: {body:?}");
    assert!(rec.resolved.lock().unwrap().is_empty(), "{uri}");
}

/// The served file's observer is the keep-alive `GetFileResult` ends in
/// `Response.OnCompleted`: the legacy routes release it when the body is read
/// to its end, and when the response is dropped unread (a client that hangs
/// up), never before.
#[rstest]
#[case::video_segment("/Videos/{id}/hls/pl7/9.ts")]
#[case::playlist("/Videos/{id}/hls/pl7/stream.m3u8")]
#[case::audio_mp3("/Audio/{id}/hls/seg2/stream.mp3")]
#[tokio::test]
async fn legacy_serves_release_the_keep_alive_with_the_body(#[case] template: &str) {
    use std::sync::atomic::Ordering::SeqCst;
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let uri = template.replace("{id}", &ITEM_ID.to_string());
    for read in [true, false] {
        let router = router_with(
            ok_hls(&tmp.path, rec.clone()),
            Arc::new(FakeAttachments {
                mime: None,
                data: vec![],
            }),
            Arc::new(ItemLibrary { present: true }),
        );
        let completed = rec.stream_completed.load(SeqCst);
        let resp = router.oneshot(authed("GET", &uri)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(rec.stream_completed.load(SeqCst), completed, "{uri}");
        if read {
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), b"SEGMENT-BYTES", "{uri}");
        } else {
            drop(resp);
        }
        assert_eq!(rec.stream_completed.load(SeqCst), completed + 1, "{uri}");
    }
}

/// What each legacy action answers for a name it refuses (`BadRequest("Invalid
/// segment.")`) and for a file that is not there: the video segment looks its
/// playlist up first and has a message for that.
#[rstest]
#[case::video_segment("/Videos/{id}/hls/pl7/9.ts", r#""Hls segment not found.""#)]
#[case::playlist("/Videos/{id}/hls/pl7/stream.m3u8", "Error processing request.")]
#[case::audio_mp3("/Audio/{id}/hls/seg2/stream.mp3", "Error processing request.")]
#[tokio::test]
async fn legacy_serves_refuse_with_jellyfins_bodies(#[case] template: &str, #[case] missing: &str) {
    let uri = template.replace("{id}", &ITEM_ID.to_string());
    for (fail, status, body) in [
        (
            ServiceError::invalid_input("invalid segment"),
            StatusCode::BAD_REQUEST,
            r#""Invalid segment.""#,
        ),
        (
            ServiceError::not_found("segment"),
            StatusCode::NOT_FOUND,
            missing,
        ),
    ] {
        let router = router_with(
            Arc::new(FakeHls {
                served_path: String::new(),
                rec: Arc::default(),
                fail: Some(fail),
                running: None,
            }),
            Arc::new(FakeAttachments {
                mime: None,
                data: vec![],
            }),
            Arc::new(ItemLibrary { present: true }),
        );
        let resp = router.oneshot(authed("GET", &uri)).await.unwrap();
        assert_eq!(resp.status(), status, "{uri}");
        assert_eq!(body_string(resp).await, body, "{uri}");
    }
}

/// The legacy `HlsSegmentController` actions bind `{itemId}` as a
/// `[FromRoute, Required] string` they never read: any value serves the file,
/// and only a blank one is the binder's 400, before the file is looked up.
#[rstest]
#[case::video_segment("/Videos/{id}/hls/pl7/9.ts", "9.ts")]
#[case::playlist("/Videos/{id}/hls/pl7/stream.m3u8", "pl7.m3u8")]
#[case::audio_aac("/Audio/{id}/hls/seg2/stream.aac", "seg2.aac")]
#[case::audio_mp3("/Audio/{id}/hls/seg2/stream.mp3", "seg2.mp3")]
#[tokio::test]
async fn legacy_routes_take_any_item_id_but_a_blank_one(
    #[case] template: &str,
    #[case] file_name: &str,
) {
    let tmp = TempFile::new();
    for (item_id, served) in [
        ("not-a-guid", true),
        ("urn:uuid:{ITEM_ID}", true),
        ("%28{ITEM_ID}%29", true),
        ("%20", false),
    ] {
        let rec = Arc::new(Recorded::default());
        let router = router_with(
            ok_hls(&tmp.path, rec.clone()),
            Arc::new(FakeAttachments {
                mime: None,
                data: vec![],
            }),
            Arc::new(ItemLibrary { present: true }),
        );
        let uri = template.replace("{id}", &item_id.replace("{ITEM_ID}", &ITEM_ID.to_string()));
        let resp = router.oneshot(authed("GET", &uri)).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let resolved = rec.resolved.lock().unwrap().clone();
        if served {
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(resolved.len(), 1, "{uri}");
            assert_eq!(resolved[0].0, file_name, "{uri}");
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            let body = String::from_utf8_lossy(&body);
            assert!(
                body.contains("The itemId field is required."),
                "{uri}: {body}"
            );
            assert!(resolved.is_empty(), "{uri}: {resolved:?}");
        }
    }
}

/// Authorization runs before model binding upstream, so the authenticated
/// legacy playlist route answers a refused caller 401 even for a blank
/// `{itemId}`, and looks nothing up.
#[tokio::test]
async fn legacy_playlist_checks_auth_before_the_blank_item_id() {
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let router = router_denying_auth(ok_hls(&tmp.path, rec.clone()));
    let resp = router
        .oneshot(authed("GET", "/Videos/%20/hls/pl7/stream.m3u8"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(rec.resolved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stop_encoding_returns_204_and_records() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nope", rec.clone()),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "DELETE",
            "/Videos/ActiveEncodings?deviceId=devX&playSessionId=psY",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let stopped = rec.stopped.lock().unwrap();
    assert_eq!(
        stopped[0],
        (Some("devX".to_owned()), Some("psY".to_owned()))
    );
}

/// The file streams in chunks, whole and in order, with `FileStreamResult`'s
/// headers: its `Content-Length` and no `Accept-Ranges`.
#[tokio::test]
async fn attachment_streams_the_file_with_mime() {
    let data: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nope", rec),
        Arc::new(FakeAttachments {
            mime: Some("font/ttf".to_owned()),
            data: data.clone(),
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/src1/Attachments/2"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("content-type").unwrap(), "font/ttf");
    assert_eq!(resp.headers().get("content-length").unwrap(), "200000");
    assert!(resp.headers().get("accept-ranges").is_none());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body.as_ref(), data.as_slice());
}

/// `{index}` binds as ASP.NET binds an `int` route value: its hex form is read
/// (`bind_route_number`'s unit test pins the values), and a word is the
/// binder's 400 (gl-1664).
#[tokio::test]
async fn attachment_binds_its_index_as_the_query_binder() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nope", rec),
        Arc::new(FakeAttachments {
            mime: Some("font/ttf".to_owned()),
            data: b"FONT".to_vec(),
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .clone()
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/src1/Attachments/0x2"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/src1/Attachments/two"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// A MIME type no header can carry is sent as a missing one is.
#[tokio::test]
async fn attachment_with_an_unusable_mime_is_octet_stream() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nope", rec),
        Arc::new(FakeAttachments {
            mime: Some("font/ttf\n".to_owned()),
            data: b"X".to_vec(),
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/src1/Attachments/0"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/octet-stream"
    );
}

#[tokio::test]
async fn attachment_defaults_octet_stream_when_no_mime() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nope", rec),
        Arc::new(FakeAttachments {
            mime: None,
            data: b"X".to_vec(),
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/src1/Attachments/0"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/octet-stream"
    );
}

#[tokio::test]
async fn attachment_missing_item_is_404() {
    let rec = Arc::new(Recorded::default());
    let router = router_with(
        ok_hls("/nope", rec),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: false }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/src1/Attachments/0"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn playlist_seam_error_maps_to_status() {
    // A seam NotFound (disabled runtime) surfaces as 404 through ApiError.
    let hls: Arc<dyn HlsStreamManager> = Arc::new(FakeHls {
        served_path: "/nope".to_owned(),
        rec: Arc::new(Recorded::default()),
        fail: Some(ServiceError::NotFound("no runtime".to_owned())),
        running: None,
    });
    let router = router_with(
        hls,
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/master.m3u8?mediaSourceId=src"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn video_stream_container_falls_back_to_transcode() {
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let router = router_no_static(ok_hls(&tmp.path, rec.clone()));
    // No static source → direct-play 404 → transcode_stream serves the file.
    let resp = router
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/stream.mp4?deviceId=d1"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("content-type").unwrap(), "video/mp4");
    assert_eq!(body_string(resp).await, "SEGMENT-BYTES");
    let last = rec.last.lock().unwrap().clone().unwrap();
    assert_eq!(last.item_id, ITEM_ID);
    assert_eq!(last.device_id.as_deref(), Some("d1"));
}

/// Universal audio negotiates over the item's playback sources, so an item
/// with none has nothing to serve (upstream indexes the empty list).
#[tokio::test]
async fn audio_universal_without_a_media_source_is_404() {
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let router = router_no_static(ok_hls(&tmp.path, rec.clone()));
    let resp = router
        .oneshot(authed("GET", &format!("/Audio/{ITEM_ID}/universal")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(rec.last.lock().unwrap().is_none());
}

#[tokio::test]
async fn hls1_segments_require_auth_but_legacy_segments_stay_open() {
    // Upstream `DynamicHlsController` carries a class-level `[Authorize]` with no
    // `[AllowAnonymous]`, so the `hls1` segment routes are authenticated in
    // Jellyfin. The LEGACY `hls` segment routes are deliberately anonymous
    // upstream — `HlsSegmentController` says so in a comment ("Can't require
    // authentication just yet due to seeing some requests come from Chrome
    // without full query string"). Both halves are pinned here: gating the
    // legacy routes would be as much a parity break as leaving hls1 open.
    let tmp = TempFile::new();
    let rec = Arc::new(Recorded::default());
    let router = router_denying_auth(ok_hls(&tmp.path, rec));

    for uri in [
        format!("/Videos/{ITEM_ID}/hls1/main/3.ts?runtimeTicks=0"),
        format!("/Audio/{ITEM_ID}/hls1/main/0.aac"),
    ] {
        let resp = router.clone().oneshot(authed("GET", &uri)).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "hls1 segment {uri} must be gated"
        );
    }

    let legacy = format!("/Videos/{ITEM_ID}/hls/main/3.ts");
    let resp = router.oneshot(authed("GET", &legacy)).await.unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "legacy hls segments are anonymous upstream — gating them breaks parity"
    );
}

#[tokio::test]
async fn dynamic_segment_download_query_and_body_completion_are_observed_separately() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("segment.ts");
    std::fs::write(&file, b"actual segment bytes").unwrap();
    let rec = Arc::new(Recorded::default());
    let app = router_with(
        ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let response=app.oneshot(authed("GET",&format!("/Videos/{ITEM_ID}/hls1/main/4.ts?RuntimeTicks=123456789&ACTUALSEGMENTLENGTHTICKS=45678901"))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let captured = rec.last.lock().unwrap().clone().unwrap();
    assert_eq!(captured.current_runtime_ticks, 123_456_789);
    assert_eq!(captured.actual_segment_length_ticks, 45_678_901);
    assert_eq!(
        rec.stream_completed
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body.as_ref(), b"actual segment bytes");
    assert_eq!(
        rec.stream_bytes.load(std::sync::atomic::Ordering::SeqCst),
        20
    );
    assert_eq!(
        rec.stream_completed
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn dynamic_segment_disconnect_and_failed_file_run_completion() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("segment.ts");
    std::fs::write(&file, b"segment").unwrap();
    let rec = Arc::new(Recorded::default());
    let app = router_with(
        ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let response = app
        .clone()
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/hls1/main/0.ts?runtimeTicks=0&actualSegmentLengthTicks=0"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        rec.last
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .current_runtime_ticks,
        0
    );
    assert_eq!(
        rec.last
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .actual_segment_length_ticks,
        0
    );
    drop(response);
    assert_eq!(
        rec.stream_completed
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    std::fs::remove_file(file).unwrap();
    let response = app
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/hls1/main/0.ts?runtimeTicks=9&actualSegmentLengthTicks=9"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        rec.stream_completed
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

#[tokio::test]
async fn ordinary_stream_default_and_head_forward_progressive_delivery() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("output.mp4");
    std::fs::write(&file, b"progressive bytes").unwrap();
    let rec = Arc::new(Recorded::default());
    let app = router_with(
        ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let response = app
        .clone()
        .oneshot(authed(
            "GET",
            &format!("/Videos/{ITEM_ID}/stream.mp4?videoCodec=h264&startTimeTicks=300000000"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("accept-ranges").unwrap(), "none");
    assert!(!response.headers().contains_key("content-length"));
    assert_eq!(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .as_ref(),
        b"progressive bytes"
    );
    let captured = rec.last.lock().unwrap().clone().unwrap();
    assert!(!captured.is_static);
    assert_eq!(captured.context, None);
    assert_eq!(captured.output_container.as_deref(), Some("mp4"));
    assert_eq!(captured.start_time_ticks, Some(300_000_000));
    std::fs::remove_file(&file).unwrap();
    let response = app
        .oneshot(authed(
            "HEAD",
            &format!("/Videos/{ITEM_ID}/stream?Container=mp4&Context=Static"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("accept-ranges").unwrap(), "none");
    assert!(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(rec.last.lock().unwrap().as_ref().unwrap().is_head_request);
    assert_eq!(
        rec.last.lock().unwrap().as_ref().unwrap().context,
        Some(ferrofin_model::dlna::EncodingContext::Static)
    );
}

#[tokio::test]
async fn progressive_range_is_answered_with_206_and_content_range() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("output.mp4");
    std::fs::write(&file, b"0123456789").unwrap();
    let rec = Arc::new(Recorded::default());
    let app = router_with(
        ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/Videos/{ITEM_ID}/stream.mp4?videoCodec=h264"))
                .header("Authorization", "Bearer token")
                .header("Range", "bytes=4-")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers().get("accept-ranges").unwrap(), "bytes");
    assert_eq!(
        response.headers().get("content-range").unwrap(),
        "bytes 4-9/10"
    );
    assert_eq!(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .as_ref(),
        b"456789",
        "the body starts at the requested byte offset and matches Content-Range"
    );

    // A Range beyond the current length is 416 with the complete length, and
    // HEAD with a valid Range carries the same 206 headers without a body.
    let app = router_with(
        ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
        Arc::new(FakeAttachments {
            mime: None,
            data: vec![],
        }),
        Arc::new(ItemLibrary { present: true }),
    );
    let beyond = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/Videos/{ITEM_ID}/stream.mp4?videoCodec=h264"))
                .header("Authorization", "Bearer token")
                .header("Range", "bytes=99-")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(beyond.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(beyond.headers().get("content-range").unwrap(), "bytes */10");
    let head = app
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri(format!("/Videos/{ITEM_ID}/stream.mp4?videoCodec=h264"))
                .header("Authorization", "Bearer token")
                .header("Range", "bytes=4-")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(head.headers().get("content-range").unwrap(), "bytes 4-9/10");
    assert_eq!(head.headers().get("accept-ranges").unwrap(), "bytes");
    assert!(
        axum::body::to_bytes(head.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn invalid_progressive_containers_are_rejected_before_dispatch() {
    let rec = Arc::new(Recorded::default());
    let app = router_no_static(ok_hls("/unused", Arc::clone(&rec)));
    for path in [
        format!("/Videos/{ITEM_ID}/stream?Container=ts%2F..%2F..%2Foutside"),
        format!("/Audio/{ITEM_ID}/stream?Container=a%3Bb"),
        format!("/Videos/{ITEM_ID}/stream?static=true&Container=ts%2Fbad"),
        format!("/Videos/{ITEM_ID}/stream.bad%3Bname"),
    ] {
        let response = app.clone().oneshot(authed("GET", &path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }
    assert!(rec.last.lock().unwrap().is_none());
}

/// `subtitleCodec` is bound with `[RegularExpression(ContainerValidationRegexStr)]`
/// on the stream routes (`VideosController.cs:363`), like the container and
/// the other codecs: its first entry is written into the ffmpeg command line,
/// so a value outside the pattern is a 400 before anything runs.
#[tokio::test]
async fn invalid_subtitle_codecs_are_rejected_before_dispatch() {
    let rec = Arc::new(Recorded::default());
    let app = router_no_static(ok_hls("/unused", Arc::clone(&rec)));
    for path in [
        format!("/Videos/{ITEM_ID}/stream?SubtitleCodec=ass%20-f%20null%20-"),
        format!("/Videos/{ITEM_ID}/stream.mkv?subtitleCodec=a%3Bb"),
        format!("/Videos/{ITEM_ID}/stream.mkv?SubtitleCodec=..%2Fout"),
    ] {
        let response = app.clone().oneshot(authed("HEAD", &path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }
    assert!(rec.last.lock().unwrap().is_none());
}

/// The stream routes bind the same parameters with the same patterns
/// (`VideosController.GetVideoStream[ByContainer]`,
/// `AudioController.GetAudioStream[ByContainer]`), `container` being the
/// query's or the `stream.{container}` route's: the model-state `400` names
/// every failing one before the item is looked up, whatever the caller, as
/// stock Jellyfin 12.4 answered.
#[rstest]
#[case::level_and_codec(
    "GET",
    "/Videos/{id}/stream?level=abc&videoCodec=a%24b",
    &[("level", Complaint::Level), ("videoCodec", Complaint::Container)]
)]
#[case::segment_container("GET", "/Videos/{id}/stream.mkv?segmentContainer=a%24b", &[("segmentContainer", Complaint::Container)])]
#[case::static_container("GET", "/Videos/{id}/stream?static=true&container=a%24b", &[("container", Complaint::Container)])]
#[case::route_container("GET", "/Videos/{id}/stream.a%24b", &[("container", Complaint::Container)])]
#[case::audio_codec("GET", "/Audio/{id}/stream?audioCodec=a%24b&container=ts", &[("audioCodec", Complaint::Container)])]
#[case::audio_subtitle_head("HEAD", "/Audio/{id}/stream.mp3?subtitleCodec=a%24b", &[("subtitleCodec", Complaint::Container)])]
#[tokio::test]
async fn stream_routes_refuse_a_value_failing_its_pattern(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] failures: &[(&str, Complaint)],
) {
    let uri = uri.replace("{id}", &ITEM_ID.to_string());
    let rec = Arc::new(Recorded::default());
    let app = router_no_static(ok_hls("/unused", Arc::clone(&rec)));
    let response = app.oneshot(authed(method, &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
    if method == "GET" {
        let errors: serde_json::Map<String, serde_json::Value> = failures
            .iter()
            .map(|(name, complaint)| {
                (
                    (*name).to_owned(),
                    serde_json::json!([complaint.message(name)]),
                )
            })
            .collect();
        assert_eq!(
            ferrofin_api::test_support::without_trace_id(
                serde_json::from_str::<serde_json::Value>(&body_string(response).await).unwrap()
            ),
            serde_json::json!({
                "type": "https://tools.ietf.org/html/rfc9110#section-15.5.1",
                "title": "One or more validation errors occurred.",
                "status": 400,
                "errors": errors,
            }),
            "{uri}"
        );
    }
    assert!(rec.last.lock().unwrap().is_none(), "{uri} reached the seam");
}

/// The stream actions are anonymous upstream, and an anonymous request with a
/// value outside the pattern gets the same `400`.
#[tokio::test]
async fn an_anonymous_stream_request_gets_the_pattern_400() {
    let rec = Arc::new(Recorded::default());
    let app = router_no_static_with_auth(ok_hls("/unused", Arc::clone(&rec)), Arc::new(DenyAuth));
    let request = Request::builder()
        .uri(format!("/Videos/{ITEM_ID}/stream?container=a%24b"))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(body_string(response).await.contains(r#""container":["#));
    assert!(rec.last.lock().unwrap().is_none());
}

/// The subtitle codec list reaches the request whatever the key's case
/// (`StreamInfo` writes `SubtitleCodec`; the binding ignores case).
#[tokio::test]
async fn the_subtitle_codec_list_binds_in_any_key_case() {
    for key in ["SubtitleCodec", "subtitleCodec"] {
        let rec = Arc::new(Recorded::default());
        let app = router_no_static(ok_hls("/unused", Arc::clone(&rec)));
        let path = format!("/Videos/{ITEM_ID}/stream.mkv?{key}=ass,srt");
        let response = app.oneshot(authed("HEAD", &path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{key}");
        assert_eq!(
            rec.last
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .subtitle_codec
                .as_deref(),
            Some("ass,srt"),
            "{key}"
        );
    }
}

#[tokio::test]
async fn ordinary_static_and_progressive_head_allow_anonymous_requests() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("missing.mp4");
    let rec = Arc::new(Recorded::default());
    let app = router_no_static_with_auth(
        ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
        Arc::new(DenyAuth),
    );
    let request = axum::http::Request::builder()
        .method("HEAD")
        .uri(format!("/Videos/{ITEM_ID}/stream.mp4"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        rec.last
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .playback_permissions
            .is_none()
    );
    let request = axum::http::Request::builder()
        .method("HEAD")
        .uri(format!("/Audio/{ITEM_ID}/stream?static=true"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "anonymous static requests reach source resolution"
    );
    let request = axum::http::Request::builder()
        .uri(format!("/Audio/{ITEM_ID}/stream?static=true"))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an anonymous static read is not refused"
    );
}

/// A request with no credentials at all.
fn anonymous(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

/// The four progressive stream routes. Each `GET` here is a transcode: none says
/// `static=true`.
fn progressive_routes() -> [String; 4] {
    [
        format!("/Videos/{ITEM_ID}/stream"),
        format!("/Videos/{ITEM_ID}/stream.mp4"),
        format!("/Audio/{ITEM_ID}/stream"),
        format!("/Audio/{ITEM_ID}/stream.mp3"),
    ]
}

/// A deliberate divergence: upstream's `GetVideoStream` and `GetAudioStream`
/// are anonymous. Here the request is refused before the transcode manager is
/// reached.
#[tokio::test]
async fn a_progressive_transcode_needs_a_caller() {
    for path in progressive_routes() {
        let rec = Arc::new(Recorded::default());
        let app =
            router_no_static_with_auth(ok_hls("/unused", Arc::clone(&rec)), Arc::new(DenyAuth));
        let response = app.oneshot(anonymous("GET", &path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert!(rec.last.lock().unwrap().is_none(), "{path} was dispatched");
    }
}

/// A caller is refused the same way whether the item exists or not, so the
/// answer says nothing about which ids are real.
#[tokio::test]
async fn an_anonymous_transcode_of_a_missing_item_is_refused_alike() {
    let rec = Arc::new(Recorded::default());
    let hls = Arc::new(FakeHls {
        served_path: "/unused".to_owned(),
        rec: Arc::clone(&rec),
        fail: Some(ServiceError::NotFound("no item".to_owned())),
        running: None,
    });
    let app = router_no_static_with_auth(hls, Arc::new(DenyAuth));
    let path = format!("/Videos/{ITEM_ID}/stream.mp4");
    let response = app.oneshot(anonymous("GET", &path)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// The transcode a server-issued `TranscodingUrl` asks for: the token is in the
/// `Authorization` header or, as `to_url` writes it, in `ApiKey`.
#[rstest]
#[case::header("", true)]
#[case::api_key("?ApiKey=token", false)]
#[tokio::test]
async fn a_caller_with_a_token_still_transcodes(#[case] query: &str, #[case] header: bool) {
    for route in progressive_routes() {
        let path = format!("{route}{query}");
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("output.mp4");
        std::fs::write(&file, b"progressive bytes").unwrap();
        let rec = Arc::new(Recorded::default());
        let app = router_no_static_with_auth(
            ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
            Arc::new(ApiKeyOrHeaderAuth),
        );
        let request = if header {
            authed("GET", &path)
        } else {
            anonymous("GET", &path)
        };
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let captured = rec.last.lock().unwrap().clone().unwrap();
        assert!(!captured.is_head_request, "{path}");
        assert!(
            captured.playback_permissions.is_some(),
            "{path} lost the caller's policy"
        );
    }
}

/// An API key has no user, and may transcode as it may on the HLS routes.
#[tokio::test]
async fn an_api_key_may_transcode() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("output.mp4");
    std::fs::write(&file, b"progressive bytes").unwrap();
    let rec = Arc::new(Recorded::default());
    let auth = FixedAuth(AuthorizationInfo {
        is_authenticated: true,
        is_api_key: true,
        token: Some(ferrofin_model::secret::Secret::new("key")),
        ..AuthorizationInfo::default()
    });
    let app = router_no_static_with_auth(
        ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
        Arc::new(auth),
    );
    let path = format!("/Videos/{ITEM_ID}/stream.mp4");
    let response = app.oneshot(authed("GET", &path)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(rec.last.lock().unwrap().is_some());
}

/// The default policy runs on the transcode, as it does on the HLS routes: the
/// token is real, and the account may still not start one.
#[rstest]
#[case::disabled(
    ferrofin_model::users::UserPolicy {
        is_disabled: true,
        enable_remote_access: true,
        ..ferrofin_model::users::UserPolicy::default()
    },
    StatusCode::UNAUTHORIZED,
)]
#[case::remote_access_off(
    ferrofin_model::users::UserPolicy {
        enable_remote_access: false,
        ..ferrofin_model::users::UserPolicy::default()
    },
    StatusCode::FORBIDDEN,
)]
#[case::outside_access_schedule(
    ferrofin_model::users::UserPolicy {
        enable_remote_access: true,
        access_schedules: vec![ferrofin_model::users::AccessSchedule {
            id: 0,
            user_id: Uuid::nil(),
            day_of_week: ferrofin_model::users::DynamicDayOfWeek::Everyday,
            // No hour of any day is in this window.
            start_hour: 25.0,
            end_hour: 26.0,
        }],
        ..ferrofin_model::users::UserPolicy::default()
    },
    StatusCode::FORBIDDEN,
)]
#[tokio::test]
async fn a_token_does_not_override_the_account_policy(
    #[case] policy: ferrofin_model::users::UserPolicy,
    #[case] expected: StatusCode,
) {
    let auth = FixedAuth(AuthorizationInfo {
        user_policy: Some(Arc::new(policy)),
        ..ok_auth_info()
    });
    // A static, subtitle or attachment read takes no credential, but one that
    // names a user is held to that account as a transcode is (gl-1090).
    let reads = [
        format!("/Videos/{ITEM_ID}/stream?static=true"),
        format!("/Audio/{ITEM_ID}/stream?static=true"),
        format!("/Videos/{ITEM_ID}/{ITEM_ID}/Subtitles/0/Stream.srt"),
        format!("/Videos/{ITEM_ID}/{ITEM_ID}/Subtitles/0/0/Stream.srt"),
        format!("/Videos/{ITEM_ID}/{ITEM_ID}/Attachments/0"),
    ];
    for path in progressive_routes().into_iter().chain(reads) {
        let rec = Arc::new(Recorded::default());
        let app =
            router_no_static_with_auth(ok_hls("/unused", Arc::clone(&rec)), Arc::new(auth.clone()));
        let mut request = authed("GET", &path);
        // A peer outside the local network, where the remote-access rule applies.
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            "203.0.113.7:1234".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected, "{path}");
        assert!(rec.last.lock().unwrap().is_none(), "{path} was dispatched");
    }
}

/// An API key names no user, so no account rule binds it, whatever policy the
/// resolved identity happens to carry (gl-1090).
#[tokio::test]
async fn an_api_key_is_held_to_no_account() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("movie.mkv");
    std::fs::write(&file, b"bytes").unwrap();
    let auth = FixedAuth(AuthorizationInfo {
        is_api_key: true,
        user_policy: Some(Arc::new(ferrofin_model::users::UserPolicy {
            is_disabled: true,
            ..ferrofin_model::users::UserPolicy::default()
        })),
        ..ok_auth_info()
    });
    let app = router_no_static_with_auth(
        ok_hls(file.to_str().unwrap(), Arc::new(Recorded::default())),
        Arc::new(auth),
    );
    for (method, path) in [
        ("GET", format!("/Videos/{ITEM_ID}/{ITEM_ID}/Attachments/0")),
        ("HEAD", format!("/Videos/{ITEM_ID}/stream.mp4")),
    ] {
        let response = app.clone().oneshot(authed(method, &path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

/// ASP.NET matches a route's literals in any case, so `STREAM.mp4` is the stream
/// route. The container keeps the case it was sent in; a segment that is not
/// `stream.{container}` is no route.
#[rstest]
#[case::lower("stream.mp4", StatusCode::OK, Some("mp4"))]
#[case::upper("STREAM.mp4", StatusCode::OK, Some("mp4"))]
#[case::mixed("Stream.MP4", StatusCode::OK, Some("MP4"))]
#[case::no_container("stream.", StatusCode::NOT_FOUND, None)]
#[case::another_literal("streams.mp4", StatusCode::NOT_FOUND, None)]
#[case::shorter_than_the_literal("str", StatusCode::NOT_FOUND, None)]
#[case::multibyte_at_the_literal_end("stream\u{e9}mp4", StatusCode::NOT_FOUND, None)]
#[tokio::test]
async fn the_stream_route_literal_matches_in_any_case(
    #[case] segment: &str,
    #[case] expected: StatusCode,
    #[case] container: Option<&str>,
) {
    for route in ["Videos", "Audio"] {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("output.mp4");
        std::fs::write(&file, b"progressive bytes").unwrap();
        let rec = Arc::new(Recorded::default());
        let app = router_no_static(ok_hls(file.to_str().unwrap(), Arc::clone(&rec)));
        let encoded: String = form_urlencoded::byte_serialize(segment.as_bytes()).collect();
        let path = format!("/{route}/{ITEM_ID}/{encoded}");
        let response = app.oneshot(authed("GET", &path)).await.unwrap();
        assert_eq!(response.status(), expected, "{path}");
        assert_eq!(
            rec.last
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|request| request.output_container.as_deref()),
            container,
            "{path}"
        );
    }
}

/// The positions of the legacy `params` key (`StreamingHelpers.ParseParams`)
/// that set a field: the position, the parameter naming that field, a value the
/// parameter carries, the value `params` carries, and whether only a video
/// request takes it. `Static` (3) is apart: it also picks who answers.
const LEGACY_PARAMS: [(usize, &str, &str, &str, bool); 26] = [
    (1, "deviceId", "old", "new device/1", false),
    (2, "mediaSourceId", "old", "new", false),
    (4, "videoCodec", "h264", "hevc,av1", true),
    (5, "audioCodec", "aac", "ac3|mp3", false),
    (6, "audioStreamIndex", "1", " 2 ", true),
    (7, "subtitleStreamIndex", "3", "-1", true),
    (8, "videoBitRate", "1000", "+2000", true),
    (9, "audioBitRate", "1000", "2000", false),
    (10, "maxAudioChannels", "2", "6", false),
    (11, "maxFramerate", "30", "23.976", true),
    (12, "maxWidth", "1280", "640", true),
    (13, "maxHeight", "720", "360", true),
    (14, "startTimeTicks", "1", "99999999999", false),
    (15, "level", "41", "3.1", true),
    (16, "maxRefFrames", "1", "4", true),
    (17, "maxVideoBitDepth", "8", "10", true),
    (18, "profile", "main", "high", true),
    (20, "playSessionId", "old", "new", false),
    (22, "liveStreamId", "old", "new", false),
    (24, "copyTimestamps", "false", "TRUE", true),
    (25, "subtitleMethod", "Encode", "Hls", true),
    (26, "transcodingMaxAudioChannels", "2", "6", false),
    (29, "requireAvc", "false", "True", true),
    (31, "requireNonAnamorphic", "false", "true", true),
    (32, "deInterlace", "false", "TRUE", true),
    (
        33,
        "transcodeReasons",
        "old",
        "ContainerNotSupported,AudioCodecNotSupported",
        false,
    ),
];

/// The route families that read `params`, each with its `[Required]` members
/// and whether it is a video request.
fn legacy_params_routes() -> [(String, bool); 11] {
    [
        ("Videos/ITEM/master.m3u8?x=1", true),
        ("Videos/ITEM/main.m3u8?x=1", true),
        ("Videos/ITEM/live.m3u8?x=1", true),
        (
            "Videos/ITEM/hls1/main/0.ts?runtimeTicks=0&actualSegmentLengthTicks=0",
            true,
        ),
        ("Videos/ITEM/stream?x=1", true),
        ("Videos/ITEM/stream.ts?x=1", true),
        ("Audio/ITEM/master.m3u8?maxStreamingBitrate=9000", false),
        ("Audio/ITEM/main.m3u8?x=1", false),
        (
            "Audio/ITEM/hls1/main/0.ts?runtimeTicks=0&actualSegmentLengthTicks=0",
            false,
        ),
        ("Audio/ITEM/stream?x=1", false),
        ("Audio/ITEM/stream.mp3?x=1", false),
    ]
    .map(|(route, video)| {
        (
            format!("/{}", route.replace("ITEM", &ITEM_ID.to_string())),
            video,
        )
    })
}

fn encoded(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// `&params=` with `values` at their positions.
fn legacy_params(values: &[(usize, &str)]) -> String {
    let last = values.iter().map(|(at, _)| *at).max().unwrap_or_default();
    let mut positions = vec![""; last + 1];
    for (at, value) in values {
        positions[*at] = value;
    }
    format!("&params={}", encoded(&positions.join(";")))
}

/// The status and body `uri` answers with, and the request the stream manager
/// got, without the query string it forwards. A master playlist needs a
/// `mediaSourceId`; the first one sent binds, so this one is only a default.
async fn dispatched(uri: &str) -> (StatusCode, String, Option<HlsStreamRequest>) {
    let uri = &format!("{uri}&mediaSourceId=default");
    let file = tempfile::NamedTempFile::new().unwrap();
    let rec = Arc::new(Recorded::default());
    let router = router_no_static(ok_hls(file.path().to_str().unwrap(), Arc::clone(&rec)));
    let response = router.oneshot(authed("GET", uri)).await.unwrap();
    let status = response.status();
    let body = body_string(response).await;
    let request = rec.last.lock().unwrap().take();
    let forwarded = uri.split_once('?').map(|(_, query)| format!("?{query}"));
    let request = request.map(|request| {
        assert_eq!(Some(&request.query_string), forwarded.as_ref(), "{uri}");
        HlsStreamRequest {
            query_string: String::new(),
            ..request
        }
    });
    (status, body, request)
}

/// `StreamingHelpers.ParseParams`: each position of `params` overwrites the
/// field its named parameter sets, so the request is the one the named
/// parameters alone make; an audio request leaves the video-only ones as named.
/// The manager gets the query as sent, so the URLs in a playlist carry the key
/// on.
#[tokio::test]
async fn params_positions_overwrite_the_named_parameters_on_every_stream_route() {
    let values: Vec<_> = LEGACY_PARAMS.iter().map(|p| (p.0, p.3)).collect();
    let named = |pick: &dyn Fn(bool) -> bool| {
        let pairs = LEGACY_PARAMS
            .iter()
            .map(|&(_, name, old, new, video_only)| {
                (name, if pick(video_only) { new } else { old })
            });
        form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish()
    };
    for (route, is_video) in legacy_params_routes() {
        let sent = format!("{route}&{}{}", named(&|_| false), legacy_params(&values));
        let (status, body, got) = dispatched(&sent).await;
        assert_eq!(status, StatusCode::OK, "{sent}: {body}");
        let wanted = format!("{route}&{}", named(&|video_only| is_video || !video_only));
        let (status, body, want) = dispatched(&wanted).await;
        assert_eq!(status, StatusCode::OK, "{wanted}: {body}");
        assert!(want.is_some(), "{wanted}");
        assert_eq!(got, want, "{route}");
        // A blank position, and a key of nothing else, leaves the field alone.
        let blank = format!("{wanted}{}", legacy_params(&[(4, " "), (33, "")]));
        assert_eq!(dispatched(&blank).await.2, want, "{route}");
    }
}

/// The copy vetoes and timestamp switches a PlaybackInfo URL carries
/// (`StreamInfo.ToUrl` writes `True`, `false`) bind on every stream route, and
/// a URL without them asks for upstream's defaults.
#[tokio::test]
async fn the_copy_vetoes_and_timestamp_switches_bind_on_every_stream_route() {
    let switches = |request: &HlsStreamRequest| {
        [
            request.copy_timestamps,
            request.enable_mpegts_m2ts_mode,
            request.require_avc,
            request.require_non_anamorphic,
            request.enable_auto_stream_copy,
        ]
    };
    for (route, _) in legacy_params_routes() {
        let request = dispatched(&route).await.2.unwrap();
        assert_eq!(
            switches(&request),
            [false, false, false, false, true],
            "{route}"
        );
        let uri = format!(
            "{route}&CopyTimestamps=True&EnableMpegtsM2TsMode=True&RequireAvc=true\
             &RequireNonAnamorphic=True&EnableAutoStreamCopy=false"
        );
        let request = dispatched(&uri).await.2.unwrap();
        assert_eq!(switches(&request), [true, true, true, true, false], "{uri}");
    }
}

/// The two positions no text comparison covers: the manifest flag, whose
/// default differs by route, and the subtitle codec beside its pattern.
#[tokio::test]
async fn params_set_the_manifest_flag_and_the_subtitle_codec() {
    let values = legacy_params(&[(27, "True"), (30, "ass")]);
    for (route, is_video) in legacy_params_routes() {
        let request = dispatched(&format!("{route}{values}")).await.2.unwrap();
        assert_eq!(request.subtitle_codec.as_deref(), Some("ass"), "{route}");
        if is_video {
            assert!(request.enable_subtitles_in_manifest, "{route}");
        }
        let off = legacy_params(&[(27, "yes")]);
        let request = dispatched(&format!("{route}{off}")).await.2.unwrap();
        assert!(!request.enable_subtitles_in_manifest, "{route}");
    }
}

/// Text that must never reach an ffmpeg command line from a codec, profile or
/// level: more arguments, quotes, paths, a filter, a line break, a long value.
const HOSTILE: [&str; 10] = [
    "h264 -vf scale=1:1",
    "41 -y /tmp/x",
    "\"h264\"",
    "'41'",
    "../../etc/passwd",
    "movie=/etc/passwd",
    "h264\n",
    "41\n-f",
    "$(id)",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
];

/// A codec, profile or level in `params` passes the check its named parameter
/// passes, or is dropped: the request stays as the named parameters made it.
#[tokio::test]
async fn params_text_outside_the_named_pattern_is_dropped() {
    let named = "&videoCodec=h264&audioCodec=aac&level=41&profile=main&subtitleCodec=srt";
    let routes = legacy_params_routes();
    for (route, _) in routes
        .iter()
        .filter(|(route, _)| route.contains("/stream?"))
    {
        let want = dispatched(&format!("{route}{named}")).await.2;
        assert!(want.is_some(), "{route}");
        for position in [4, 5, 15, 18, 30] {
            for hostile in HOSTILE {
                let params = legacy_params(&[(position, hostile)]);
                let (status, body, got) = dispatched(&format!("{route}{named}{params}")).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{route} {position} {hostile}: {body}"
                );
                assert_eq!(got, want, "{route} {position} {hostile}");
            }
        }
    }
    // The same text is refused from the named parameters themselves.
    let (route, _) = &legacy_params_routes()[0];
    for name in ["videoCodec", "audioCodec", "level", "subtitleCodec"] {
        for hostile in HOSTILE {
            let uri = format!("{route}&{name}={}", encoded(hostile));
            assert_eq!(dispatched(&uri).await.0, StatusCode::BAD_REQUEST, "{uri}");
        }
    }
    // A codec's own characters include a leading `-`, wherever it is sent.
    let dash = dispatched(&format!("{route}{}", legacy_params(&[(4, "-h264")]))).await;
    assert_eq!(
        dash.2,
        dispatched(&format!("{route}&videoCodec=-h264")).await.2
    );
}

/// The ids are the ones their named parameters carry, whatever their text: the
/// same request, so the same item, version, session and device checks.
#[tokio::test]
async fn params_ids_are_read_as_the_named_ones() {
    let routes = legacy_params_routes();
    for (route, _) in routes
        .iter()
        .filter(|(route, _)| route.contains("/stream?"))
    {
        for (position, name) in [
            (1, "deviceId"),
            (2, "mediaSourceId"),
            (20, "playSessionId"),
            (22, "liveStreamId"),
        ] {
            for hostile in HOSTILE {
                let named = format!("{route}&{name}={}", encoded(hostile));
                let params = format!("{route}{}", legacy_params(&[(position, hostile)]));
                let want = dispatched(&named).await;
                assert!(want.2.is_some(), "{named}: {}", want.1);
                assert_eq!(dispatched(&params).await, want, "{params}");
            }
        }
    }
}

/// The reasons go into a URL of the master playlist as they are, so text that
/// is no list of names is dropped.
#[tokio::test]
async fn params_transcode_reasons_are_names() {
    let (route, _) = &legacy_params_routes()[0];
    for reasons in [
        "x\n#EXT-X-Y",
        "x\0",
        "x#y",
        "x&level=1",
        "x y",
        "../x",
        "\"x\"",
    ] {
        let uri = format!("{route}{}", legacy_params(&[(33, reasons)]));
        assert_eq!(dispatched(&uri).await.2.unwrap().transcode_reasons, None);
    }
}

/// `Enum.TryParse`: a method by its exact name or its number; anything else
/// leaves the named one.
#[rstest]
#[case::name(" External ", "External")]
#[case::number("1", "Embed")]
#[case::another_case("encode", "Hls")]
#[case::undefined_number("99", "Hls")]
#[case::hostile("Encode -y", "Hls")]
#[tokio::test]
async fn params_subtitle_method_is_a_defined_member(#[case] value: &str, #[case] expected: &str) {
    let (route, _) = &legacy_params_routes()[0];
    let params = legacy_params(&[(25, value)]);
    let uri = format!("{route}&subtitleMethod=Hls{params}");
    let request = dispatched(&uri).await.2.unwrap();
    assert_eq!(request.subtitle_method.as_deref(), Some(expected));
}

/// A number `int.Parse`, `long.Parse` or `float.Parse` refuses is a `400` with
/// nothing started (upstream's exception is a `500`), on the routes that read
/// its position; a named parameter's own complaint comes first.
#[tokio::test]
async fn a_params_number_that_does_not_parse_is_a_400() {
    for (route, is_video) in legacy_params_routes() {
        for (position, video_only) in [
            (6, true),
            (7, true),
            (8, true),
            (9, false),
            (10, false),
            (11, true),
            (12, true),
            (13, true),
            (14, false),
            (16, true),
            (17, true),
            (26, false),
        ] {
            for value in ["abc", "0x10", "1 -y", "--1", "1\n2"] {
                let uri = format!("{route}{}", legacy_params(&[(position, value)]));
                let (status, body, request) = dispatched(&uri).await;
                let read = is_video || !video_only;
                let expected = if read {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::OK
                };
                assert_eq!(status, expected, "{uri}: {body}");
                assert_eq!(request.is_none(), read, "{uri}");
            }
        }
        let overflow = legacy_params(&[(9, "2147483648")]);
        let uri = format!("{route}{overflow}");
        assert_eq!(dispatched(&uri).await.0, StatusCode::BAD_REQUEST, "{uri}");
        let uri = format!("{route}&level=abc{overflow}");
        let (_, body, _) = dispatched(&uri).await;
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(body["errors"]["level"].is_array(), "{uri}: {body}");
    }
}

/// `VideosController.GetVideoStream` branches on its own `static` and
/// `AudioHelper.GetAudioStream` on the one `params` may have replaced.
#[tokio::test]
async fn params_static_decides_for_audio_and_not_for_video() {
    let directory = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let path = directory.path().join(name);
        std::fs::write(&path, name).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let transcode = file("transcode");
    let source = ferrofin_model::dto::MediaSourceInfo {
        path: Some(file("source")),
        ..ferrofin_model::dto::MediaSourceInfo::default()
    };
    for (kind, named, params, expected) in [
        ("Videos", "false", "true", "transcode"),
        ("Videos", "true", "false", "source"),
        ("Audio", "false", "true", "source"),
        ("Audio", "true", "false", "transcode"),
    ] {
        for route in ["stream", "stream.mkv"] {
            let app = router_with_sources(
                ok_hls(&transcode, Arc::default()),
                Arc::new(ok_auth()),
                vec![source.clone()],
            );
            let uri = format!(
                "/{kind}/{ITEM_ID}/{route}?static={named}{}",
                legacy_params(&[(3, params)])
            );
            let response = app.oneshot(authed("GET", &uri)).await.unwrap();
            assert_eq!(body_string(response).await, expected, "{uri}");
        }
    }
}

/// `params` signs nobody in: its `api_key` position (21) is read by nothing, on
/// the routes that need a caller.
#[tokio::test]
async fn params_carry_no_credential() {
    let params = legacy_params(&[(4, "h264"), (21, "token")]);
    for (route, _) in legacy_params_routes() {
        let rec = Arc::new(Recorded::default());
        let app = router_no_static_with_auth(
            ok_hls("/unused", Arc::clone(&rec)),
            Arc::new(ApiKeyOrHeaderAuth),
        );
        let uri = format!("{route}{params}");
        let response = app.oneshot(anonymous("GET", &uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        assert!(rec.last.lock().unwrap().is_none(), "{uri}");
    }
}

/// `StreamingHelpers.GetStreamingState`: a static request whose
/// `PlaySessionId` names a running transcode reads that job's source, whatever
/// `mediaSourceId` names; another play session, or another user's job, leaves
/// it reading the version it names.
#[tokio::test]
async fn a_static_stream_reads_the_source_of_its_play_sessions_running_job() {
    let directory = tempfile::tempdir().unwrap();
    let source = |id: &str, bytes: &[u8]| {
        let file = directory.path().join(format!("{id}.mkv"));
        std::fs::write(&file, bytes).unwrap();
        ferrofin_model::dto::MediaSourceInfo {
            id: Some(id.to_owned()),
            path: Some(file.to_string_lossy().into_owned()),
            ..ferrofin_model::dto::MediaSourceInfo::default()
        }
    };
    let named = source("named", b"named version");
    let running = Arc::new(source("running", b"running version"));
    let requester = ok_auth_info().user_id();
    let app = |job_user: Uuid| {
        let hls = Arc::new(FakeHls {
            served_path: "/unused".to_owned(),
            rec: Arc::new(Recorded::default()),
            fail: None,
            running: Some(TranscodingJobHandle {
                play_session_id: Some("job-session".to_owned()),
                path: "/transcodes/running.m3u8".to_owned(),
                job_type: ferrofin_traits::media_encoding::TranscodingJobType::Hls,
                device_id: None,
                live_stream_id: None,
                media_source: Some(Arc::clone(&running)),
                user_id: Some(job_user),
            }),
        });
        router_with_sources(hls, Arc::new(ok_auth()), vec![named.clone()])
    };
    for (job_user, session, expected) in [
        (requester, "JOB-SESSION", &b"running version"[..]),
        (requester, "another", &b"named version"[..]),
        (
            Uuid::from_u128(0x0BE7),
            "job-session",
            &b"named version"[..],
        ),
    ] {
        for session in [
            format!("&PlaySessionId={session}"),
            legacy_params(&[(20, session)]),
        ] {
            let path = format!("/Videos/{ITEM_ID}/stream?static=true&mediaSourceId=named{session}");
            let response = app(job_user).oneshot(authed("GET", &path)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(&body[..], expected, "{job_user} {path}");
        }
    }
}

/// A Blu-ray or DVD folder is never served as a file: a `static=true` video
/// request for one goes to ffmpeg, so it needs a caller too. Its `HEAD` starts
/// nothing and stays anonymous; audio has no such exception.
#[tokio::test]
async fn a_static_request_for_a_disc_folder_needs_a_caller_to_transcode() {
    let disc = || {
        vec![ferrofin_model::dto::MediaSourceInfo {
            path: Some("/media/disc".to_owned()),
            video_type: Some(ferrofin_model::entities::VideoType::BluRay),
            ..ferrofin_model::dto::MediaSourceInfo::default()
        }]
    };
    let path = format!("/Videos/{ITEM_ID}/stream?static=true");

    let rec = Arc::new(Recorded::default());
    let app = router_with_sources(
        ok_hls("/unused", Arc::clone(&rec)),
        Arc::new(DenyAuth),
        disc(),
    );
    let response = app.clone().oneshot(anonymous("GET", &path)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(rec.last.lock().unwrap().is_none());
    let response = app.oneshot(anonymous("HEAD", &path)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(rec.last.lock().unwrap().as_ref().unwrap().is_head_request);

    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("output.ts");
    std::fs::write(&file, b"progressive bytes").unwrap();
    let rec = Arc::new(Recorded::default());
    let app = router_with_sources(
        ok_hls(file.to_str().unwrap(), Arc::clone(&rec)),
        Arc::new(ok_auth()),
        disc(),
    );
    let response = app.oneshot(authed("GET", &path)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!rec.last.lock().unwrap().as_ref().unwrap().is_head_request);
}

#[tokio::test]
async fn progressive_context_query_uses_jellyfin_nullable_enum_binding() {
    use ferrofin_model::dlna::EncodingContext;
    let rec = Arc::new(Recorded::default());
    let app = router_no_static(ok_hls("/unused", Arc::clone(&rec)));
    for (query, expected) in [
        ("", None),
        ("Context=", None),
        ("Context=%20%09", None),
        ("Context", None),
        ("CONTEXT=streamING", Some(EncodingContext::Streaming)),
        ("context=STATIC", Some(EncodingContext::Static)),
        ("Context=0", Some(EncodingContext::Streaming)),
        ("Context=1", Some(EncodingContext::Static)),
        ("Context=%20Static%20", Some(EncodingContext::Static)),
        (
            "Context=Streaming&context=Static",
            Some(EncodingContext::Streaming),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(authed(
                "HEAD",
                &format!("/Videos/{ITEM_ID}/stream.mkv?{query}"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{query}");
        assert_eq!(
            rec.last.lock().unwrap().as_ref().unwrap().context,
            expected,
            "{query}"
        );
    }
    for query in ["Context=other", "Context=1.0", "Context=2147483648"] {
        let response = app
            .clone()
            .oneshot(authed(
                "HEAD",
                &format!("/Videos/{ITEM_ID}/stream.mkv?{query}"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{query}");
        assert!(rec.last.lock().unwrap().as_ref().unwrap().context.is_none());
    }
}

#[tokio::test]
async fn progressive_context_matches_actual_nullable_enum_converter() {
    use ferrofin_model::dlna::EncodingContext;
    #[derive(serde::Deserialize)]
    struct Case {
        value: String,
        result: Option<i32>,
    }
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("data/t06-nullable-context.json")).unwrap();
    let rec = Arc::new(Recorded::default());
    let app = router_no_static(ok_hls("/unused", Arc::clone(&rec)));
    for route in ["Videos", "Audio"] {
        for case in &cases {
            let query = form_urlencoded::Serializer::new(String::new())
                .append_pair("Context", &case.value)
                .finish();
            let response = app
                .clone()
                .oneshot(authed(
                    "HEAD",
                    &format!("/{route}/{ITEM_ID}/stream.mkv?{query}"),
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{route}: {:?}",
                case.value
            );
            let expected = case.result.map(|number| match number {
                0 => EncodingContext::Streaming,
                1 => EncodingContext::Static,
                number => EncodingContext::Unrecognized(number),
            });
            assert_eq!(
                rec.last.lock().unwrap().as_ref().unwrap().context,
                expected,
                "{route}: {:?}",
                case.value
            );
        }
    }
}
