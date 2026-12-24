//! Subtitle handler tests: on-the-fly subtitle transcode, the HLS subtitle
//! playlist, FallbackFont listing/serving, and remote subtitle search.
//!
//! Drives the real handlers through `tower::ServiceExt::oneshot`:
//! - `GET /Videos/{id}/{source}/Subtitles/{index}/{format}` (+ the ticks and
//!   `subtitles.m3u8` variants) call the [`SubtitleEncoder`] seam;
//! - `GET /FallbackFont/Fonts` + `/{name}` resolve `EncodingOptions.
//!   FallbackFontPath` via the config seam and read fonts through the
//!   [`FileSystem`] seam;
//! - `GET /Items/{id}/RemoteSearch/Subtitles/{lang}` calls the
//!   [`SubtitleManager`] seam.
//!
//! Purpose-built fakes stand in for the managers these handlers touch (library,
//! config, file-system, media-sources, subtitle manager) plus the encoder; every
//! other manager is a `test_support` panic double.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeActivity, FakeApiKeys, FakeAppHost, FakeClientEventLogger, FakeCollections, FakeDevices,
    FakeDisplayPreferences, FakeDto, FakeLocalization, FakeLyrics, FakeMediaSegments, FakeMusic,
    FakePlaylists, FakeProviders, FakeQuickConnect, FakeSearch, FakeSessions, FakeSimilarItems,
    FakeSubtitles, FakeSystem, FakeTasks, FakeTrickplay, FakeTvSeries, FakeUserData, FakeUserViews,
    FakeUsers, FixedAuth, minimal_base_item,
};
use ferrofin_api::test_support::{FakeAuthContext, FakeMediaSources};
use ferrofin_db::entities::base_items::{BaseItemEntity, PeopleEntity};
use ferrofin_model::configuration::EncodingOptions;
use ferrofin_model::data::CollectionType;
use ferrofin_model::dto::{ItemCounts, MediaSourceInfo};
use ferrofin_model::entities::MediaStreamType;
use ferrofin_model::entities_media::{MediaAttachment, MediaStream};
use ferrofin_model::media_info::LiveStreamRequest;
use ferrofin_model::providers::RemoteSubtitleInfo;
use ferrofin_model::querying::{QueryFiltersLegacy, QueryResult};
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::filesystem::{FileMetadata, FileSystem};
use ferrofin_traits::library::{LibraryManager, MediaSourceManager};
use ferrofin_traits::media_encoding::SubtitleEncoder;
use ferrofin_traits::options::{DeleteOptions, InternalItemsQuery, InternalPeopleQuery};
use ferrofin_traits::persistence::ItemWithCounts;
use ferrofin_traits::subtitles::{
    ProviderLogin, SubtitleManager, SubtitleResponse, SubtitleSearchRequest,
};
use ferrofin_traits::system::ServerApplicationPaths;
use tower::ServiceExt;
use uuid::Uuid;

const ITEM_ID: Uuid = Uuid::from_u128(0x00B5_0001);
/// A non-video item: the subtitle routes upstream binds to `Video` 404 on it.
const SERIES_ID: Uuid = Uuid::from_u128(0x00B5_0002);
/// A Movie with a library file: its refresh goes through the library scan,
/// which [`OneItemLibrary`] can run and await but not queue, so queueing it
/// fails.
const FILED_ITEM_ID: Uuid = Uuid::from_u128(0x00B5_0003);
/// [`FILED_ITEM_ID`]'s file: the refresh a subtitle delete awaits is of it.
const FILED_ITEM_PATH: &str = "/media/Film.mkv";
/// Movies without a file, one per test that hangs up on a subtitle write, so
/// each test's refresh check reads only its own item's refreshes.
const DOWNLOAD_HANGUP_ID: Uuid = Uuid::from_u128(0x00B5_0004);
/// See [`DOWNLOAD_HANGUP_ID`].
const UPLOAD_HANGUP_ID: Uuid = Uuid::from_u128(0x00B5_0005);

// ---- Fakes -----------------------------------------------------------------

/// The refreshes [`OneItemLibrary`] ran for a caller that awaited them
/// (`refresh_item_metadata`), as the items' paths.
static AWAITED_REFRESHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The culture each of [`AWAITED_REFRESHES`] ran under.
static AWAITED_REFRESH_CULTURES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The ids of the items [`OneItemLibrary`] queued a refresh for
/// (`queue_item_refresh`).
static QUEUED_REFRESHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A library where only [`ITEM_ID`], [`FILED_ITEM_ID`], [`DOWNLOAD_HANGUP_ID`]
/// and [`UPLOAD_HANGUP_ID`] (Movies) and [`SERIES_ID`] exist.
struct OneItemLibrary;

#[async_trait]
impl LibraryManager for OneItemLibrary {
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
        Ok(match id {
            ITEM_ID | DOWNLOAD_HANGUP_ID | UPLOAD_HANGUP_ID => {
                Some(minimal_base_item(id, "The Item", "Movie"))
            }
            SERIES_ID => Some(minimal_base_item(id, "The Show", "Series")),
            FILED_ITEM_ID => Some(BaseItemEntity {
                path: Some(FILED_ITEM_PATH.to_owned()),
                top_parent_id: Some(Uuid::from_u128(0x00B5_00FF).to_string()),
                ..minimal_base_item(id, "Film", "Movie")
            }),
            _ => None,
        })
    }
    async fn queue_item_refresh(
        &self,
        item: &BaseItemEntity,
        _options: &ferrofin_traits::providers::MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        // A file's queued refresh is the library scan's, which this library
        // has none of.
        if item.path.is_some() {
            return Err(ServiceError::backend(
                "queue_item_refresh needs a library scanner",
            ));
        }
        QUEUED_REFRESHES.lock().unwrap().push(item.id.clone());
        Ok(())
    }
    async fn refresh_item_metadata(
        &self,
        item: &BaseItemEntity,
        _options: &ferrofin_traits::providers::MetadataRefreshOptions,
    ) -> Result<bool, ServiceError> {
        AWAITED_REFRESHES
            .lock()
            .unwrap()
            .push(item.path.clone().unwrap_or_default());
        AWAITED_REFRESH_CULTURES
            .lock()
            .unwrap()
            .push(ferrofin_util::current_culture::capture());
        Ok(true)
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
        _collection_type: CollectionType,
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
    async fn delete_item(&self, _id: Uuid, _options: &DeleteOptions) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    async fn get_people(
        &self,
        _query: &InternalPeopleQuery,
    ) -> Result<Vec<PeopleEntity>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_people_names(
        &self,
        _query: &InternalPeopleQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_count(&self, _query: &InternalItemsQuery) -> Result<i32, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_item_counts(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<ItemCounts, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_genres(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_studios(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_artists(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_music_genres(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_album_artists(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_query_filters_legacy(
        &self,
        _query: &InternalItemsQuery,
    ) -> Result<QueryFiltersLegacy, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_media_stream_languages(
        &self,
        _stream_type: MediaStreamType,
        _query: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError> {
        unimplemented!("unused")
    }
    async fn queue_library_scan(&self) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
}

/// A config manager returning a fixed [`EncodingOptions`].
struct FontConfig(EncodingOptions);

#[async_trait]
impl ServerConfigurationManager for FontConfig {
    fn application_paths(&self) -> Arc<dyn ServerApplicationPaths> {
        unimplemented!("unused")
    }
    async fn configuration(
        &self,
    ) -> Result<std::sync::Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError>
    {
        // Read by the response-time layer on every request.
        Ok(std::sync::Arc::default())
    }
    async fn update_configuration(
        &self,
        _configuration: &ferrofin_model::configuration::ServerConfiguration,
    ) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    async fn get_branding(
        &self,
    ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
        unimplemented!("unused")
    }
    async fn update_branding(
        &self,
        _branding: &ferrofin_model::branding::BrandingOptions,
    ) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    async fn get_encoding_options(&self) -> Result<EncodingOptions, ServiceError> {
        Ok(self.0.clone())
    }
}

/// A file-system serving a fixed set of font files (and their bytes).
struct FontFs {
    files: Vec<FileMetadata>,
    bytes: Vec<u8>,
}

impl FileSystem for FontFs {
    fn get_file_system_entries(&self, _path: &str) -> Vec<ferrofin_model::io::FileSystemEntryInfo> {
        unimplemented!("unused")
    }
    fn get_drives(&self) -> Vec<ferrofin_model::io::FileSystemEntryInfo> {
        unimplemented!("unused")
    }
    fn file_exists(&self, _path: &str) -> bool {
        unimplemented!("unused")
    }
    fn directory_exists(&self, _path: &str) -> bool {
        unimplemented!("unused")
    }
    fn validate_writable(&self, _path: &str) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    fn get_files(&self, _path: &str, _extensions: &[&str]) -> Vec<FileMetadata> {
        self.files.clone()
    }
    fn read_file(&self, _path: &str) -> Result<Vec<u8>, ServiceError> {
        Ok(self.bytes.clone())
    }
}

/// A media-source manager returning a fixed playback source list.
struct FixedSources(Vec<MediaSourceInfo>);

#[async_trait]
impl MediaSourceManager for FixedSources {
    async fn get_media_streams(&self, _item_id: Uuid) -> Result<Vec<MediaStream>, ServiceError> {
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
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        Ok(self.0.clone())
    }
    async fn get_static_media_sources(
        &self,
        _item_id: Uuid,
        _enable_path_substitution: bool,
        _user_id: Option<Uuid>,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        // Its path of a symlinked file is the link, the playback sources' the
        // target: an encoder handed both extracts the file again each time.
        unimplemented!("the subtitle routes read the playback sources")
    }
    async fn open_live_stream(
        &self,
        _request: &LiveStreamRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_live_stream(&self, _id: &str) -> Result<MediaSourceInfo, ServiceError> {
        unimplemented!("unused")
    }
    async fn close_live_stream(&self, _id: &str) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
}

/// A subtitle encoder returning fixed bytes (or an error).
struct StubEncoder(Result<Vec<u8>, ()>);

#[async_trait]
impl SubtitleEncoder for StubEncoder {
    async fn get_subtitles(
        &self,
        _item_id: Uuid,
        _media_source_id: &str,
        _subtitle_stream_index: i32,
        _output_format: &str,
        _start_time_ticks: i64,
        _end_time_ticks: i64,
        _preserve_original_timestamps: bool,
    ) -> Result<Vec<u8>, ServiceError> {
        self.0
            .clone()
            .map_err(|()| ServiceError::not_found("no subtitle"))
    }
    async fn get_subtitle_file_character_set(
        &self,
        _subtitle_stream: &MediaStream,
        _language: &str,
        _media_source: &MediaSourceInfo,
    ) -> Result<String, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_subtitle_file_path(
        &self,
        _subtitle_stream: &MediaStream,
        _media_source: &MediaSourceInfo,
    ) -> Result<String, ServiceError> {
        unimplemented!("unused")
    }
    async fn extract_all_extractable_subtitles(
        &self,
        _media_source: &MediaSourceInfo,
    ) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    async fn get_trimmed_subtitles(
        &self,
        _subtitle_stream: &MediaStream,
        _media_source: &MediaSourceInfo,
        _start_time_ticks: i64,
    ) -> Result<ferrofin_traits::media_encoding::TrimmedSubtitle, ServiceError> {
        unimplemented!("unused")
    }
}

/// The `(provider, config bytes)` of each `validate_provider_login` call.
type Logins = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A [`SubtitleManager`] recording deletes and provider-login validations, and
/// returning empty search results.
#[derive(Default)]
struct CannedSubtitles {
    deleted: Arc<Mutex<Vec<(Uuid, i32)>>>,
    /// Each `drop_missing_subtitle_rows` item, with whether a refresh of the
    /// filed item ran after the delete and before the sweep.
    swept: Arc<Mutex<Vec<(Uuid, bool)>>>,
    /// The filed item's awaited refreshes counted at the last delete.
    refreshes_at_delete: Mutex<usize>,
    logins: Logins,
    /// The decoded size of each upload that reached the manager.
    uploads: Arc<Mutex<Vec<usize>>>,
    /// Whether a remote download succeeds; it fails by default.
    download_succeeds: bool,
    /// When set, a download or an upload signals it has started, waits to be
    /// released, then succeeds and records itself.
    gate: Option<Arc<WriteGate>>,
}

/// The awaited refreshes of the filed item so far, in this process.
fn filed_item_refreshes() -> usize {
    AWAITED_REFRESHES
        .lock()
        .unwrap()
        .iter()
        .filter(|target| target.contains(FILED_ITEM_PATH))
        .count()
}

/// Holds a [`CannedSubtitles`] write until the test releases it.
#[derive(Default)]
struct WriteGate {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    /// Whether the released download fails instead of succeeding.
    download_fails: bool,
    /// The writes that finished.
    finished: Mutex<Vec<&'static str>>,
}

impl WriteGate {
    async fn write(&self, name: &'static str) {
        self.started.notify_one();
        self.release.notified().await;
        self.finished.lock().unwrap().push(name);
    }
}

#[async_trait]
impl SubtitleManager for CannedSubtitles {
    async fn search_subtitles(
        &self,
        _request: &SubtitleSearchRequest,
    ) -> Result<Vec<RemoteSubtitleInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn download_subtitles(
        &self,
        _item_id: Uuid,
        _subtitle_id: &str,
    ) -> Result<(), ServiceError> {
        if let Some(gate) = &self.gate {
            gate.write("download").await;
            if gate.download_fails {
                return Err(ServiceError::backend("the provider went away"));
            }
            return Ok(());
        }
        if self.download_succeeds {
            return Ok(());
        }
        Err(ServiceError::invalid_input("no providers"))
    }
    async fn upload_subtitle(
        &self,
        _item_id: Uuid,
        response: &SubtitleResponse,
    ) -> Result<(), ServiceError> {
        if let Some(gate) = &self.gate {
            gate.write("upload").await;
            return Ok(());
        }
        self.uploads.lock().unwrap().push(response.content.len());
        Err(ServiceError::invalid_input("no providers"))
    }
    /// An id `canned_<format>` is a subtitle of that format; any other names
    /// no provider.
    async fn get_remote_subtitles(&self, id: &str) -> Result<SubtitleResponse, ServiceError> {
        let format = id
            .strip_prefix("canned_")
            .ok_or_else(|| ServiceError::invalid_input("no providers"))?;
        Ok(SubtitleResponse {
            language: "eng".to_owned(),
            format: format.to_owned(),
            is_forced: false,
            is_hearing_impaired: false,
            content: b"1".to_vec(),
        })
    }
    /// The item's subtitle files are its streams 1 to 3; stream 4's folder is
    /// missing (`DirectoryNotFoundException`); any other index is the
    /// `ArgumentException` upstream's lookup throws.
    async fn delete_subtitles(&self, item_id: Uuid, index: i32) -> Result<(), ServiceError> {
        self.deleted.lock().unwrap().push((item_id, index));
        *self.refreshes_at_delete.lock().unwrap() = filed_item_refreshes();
        match index {
            1..=3 => Ok(()),
            4 => Err(ServiceError::not_found("subtitle folder not found")),
            _ => Err(ServiceError::invalid_input("no subtitle file at the index")),
        }
    }
    async fn drop_missing_subtitle_rows(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let refreshed = filed_item_refreshes() > *self.refreshes_at_delete.lock().unwrap();
        self.swept.lock().unwrap().push((item_id, refreshed));
        Ok(())
    }
    async fn get_supported_providers(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::providers::SubtitleProviderInfo>, ServiceError> {
        Ok(Vec::new())
    }
    /// Accepts every account but `bad`, whose login OpenSubtitles refuses.
    async fn validate_provider_login(
        &self,
        provider_name: &str,
        config_json: &[u8],
    ) -> Result<ProviderLogin, ServiceError> {
        self.logins
            .lock()
            .unwrap()
            .push((provider_name.to_owned(), config_json.to_vec()));
        let config: serde_json::Value = serde_json::from_slice(config_json).unwrap();
        if config["Username"] == "bad" {
            return Err(ServiceError::Unauthorized("Unauthorized - nope".to_owned()));
        }
        Ok(ProviderLogin {
            allowed_downloads: 20,
        })
    }
}

/// A subtitle encoder resolving every track to `path`, and recording whether
/// a track was encoded (`get_subtitles`), which answers `[1, 2, 3]`.
struct PathEncoder {
    path: String,
    encoded: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl SubtitleEncoder for PathEncoder {
    async fn get_subtitles(
        &self,
        _item_id: Uuid,
        _media_source_id: &str,
        _subtitle_stream_index: i32,
        _output_format: &str,
        _start_time_ticks: i64,
        _end_time_ticks: i64,
        _preserve_original_timestamps: bool,
    ) -> Result<Vec<u8>, ServiceError> {
        self.encoded
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![1, 2, 3])
    }
    async fn get_subtitle_file_character_set(
        &self,
        _subtitle_stream: &MediaStream,
        _language: &str,
        _media_source: &MediaSourceInfo,
    ) -> Result<String, ServiceError> {
        unimplemented!("unused")
    }
    async fn get_subtitle_file_path(
        &self,
        _subtitle_stream: &MediaStream,
        _media_source: &MediaSourceInfo,
    ) -> Result<String, ServiceError> {
        Ok(self.path.clone())
    }
    async fn extract_all_extractable_subtitles(
        &self,
        _media_source: &MediaSourceInfo,
    ) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    async fn get_trimmed_subtitles(
        &self,
        _subtitle_stream: &MediaStream,
        _media_source: &MediaSourceInfo,
        _start_time_ticks: i64,
    ) -> Result<ferrofin_traits::media_encoding::TrimmedSubtitle, ServiceError> {
        unimplemented!("unused")
    }
}

// ---- Harness ---------------------------------------------------------------

/// Builds an authenticated [`AppState`] wired for the subtitle handlers. Every
/// manager the subtitle/font routes touch is caller-supplied; the rest are the
/// shared panic fakes.
#[allow(clippy::too_many_arguments)]
fn build_state(
    library: Arc<dyn LibraryManager>,
    config: Arc<dyn ServerConfigurationManager>,
    file_system: Arc<dyn FileSystem>,
    media_sources: Arc<dyn MediaSourceManager>,
    subtitles: Arc<dyn SubtitleManager>,
    subtitle_encoder: Arc<dyn SubtitleEncoder>,
) -> AppState {
    build_state_with_auth(
        library,
        config,
        file_system,
        media_sources,
        subtitles,
        subtitle_encoder,
        Arc::new(FixedAuth(ferrofin_traits::options::AuthorizationInfo {
            user_policy: Some(Arc::new(ferrofin_model::users::UserPolicy {
                enable_subtitle_management: true,
                enable_remote_access: true,
                ..Default::default()
            })),
            ..ferrofin_api::test_support::authenticated_user_info()
        })),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_state_with_auth(
    library: Arc<dyn LibraryManager>,
    config: Arc<dyn ServerConfigurationManager>,
    file_system: Arc<dyn FileSystem>,
    media_sources: Arc<dyn MediaSourceManager>,
    subtitles: Arc<dyn SubtitleManager>,
    subtitle_encoder: Arc<dyn SubtitleEncoder>,
    auth: Arc<dyn ferrofin_traits::net::AuthService>,
) -> AppState {
    AppState::new(
        library,
        Arc::new(FakeUsers),
        Arc::new(FakeUserViews),
        Arc::new(FakeUserData),
        media_sources,
        Arc::new(FakeSessions),
        Arc::new(FakeSystem),
        Arc::new(FakeAppHost),
        config,
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(FakeDto),
        Arc::new(FakeAuthContext),
        auth,
        Arc::new(FakeQuickConnect),
        Arc::new(FakePlaylists),
        Arc::new(FakeCollections),
        Arc::new(FakeTvSeries),
        subtitles,
        Arc::new(FakeLyrics),
        Arc::new(FakeMediaSegments),
        Arc::new(FakeTrickplay),
        Arc::new(FakeDevices),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeApiKeys),
        Arc::new(FakeLocalization),
        Arc::new(FakeDisplayPreferences),
        Arc::new(FakeActivity),
        file_system,
        Arc::new(FakeTasks),
    )
    .with_subtitle_encoder(subtitle_encoder)
}

// ---- Helpers ---------------------------------------------------------------

fn font(name: &str, size: i64) -> FileMetadata {
    let ts = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
    FileMetadata {
        name: name.to_owned(),
        full_name: format!("/fonts/{name}"),
        length: size,
        date_created: ts,
        date_modified: ts,
    }
}

fn subtitle_state(encoder: StubEncoder) -> AppState {
    build_state(
        Arc::new(OneItemLibrary),
        Arc::new(FontConfig(EncodingOptions::default())),
        Arc::new(FontFs {
            files: Vec::new(),
            bytes: Vec::new(),
        }),
        Arc::new(FixedSources(Vec::new())),
        Arc::new(FakeSubtitles),
        Arc::new(encoder),
    )
}

fn font_state(options: EncodingOptions, fs: FontFs) -> AppState {
    build_state(
        Arc::new(OneItemLibrary),
        Arc::new(FontConfig(options)),
        Arc::new(fs),
        Arc::new(FixedSources(Vec::new())),
        Arc::new(FakeSubtitles),
        Arc::new(StubEncoder(Ok(Vec::new()))),
    )
}

fn playlist_state(sources: Vec<MediaSourceInfo>) -> AppState {
    build_state(
        Arc::new(OneItemLibrary),
        Arc::new(FontConfig(EncodingOptions::default())),
        Arc::new(FontFs {
            files: Vec::new(),
            bytes: Vec::new(),
        }),
        Arc::new(FixedSources(sources)),
        Arc::new(FakeSubtitles),
        Arc::new(StubEncoder(Ok(Vec::new()))),
    )
}

fn remote_search_state(subtitles: Arc<dyn SubtitleManager>) -> AppState {
    build_state(
        Arc::new(OneItemLibrary),
        Arc::new(FontConfig(EncodingOptions::default())),
        Arc::new(FontFs {
            files: Vec::new(),
            bytes: Vec::new(),
        }),
        Arc::new(FakeMediaSources),
        subtitles,
        Arc::new(StubEncoder(Ok(Vec::new()))),
    )
}

/// An administrator's state, for `DELETE /Videos/{itemId}/Subtitles/{index}`
/// (`RequiresElevation` upstream).
fn admin_state(subtitles: Arc<dyn SubtitleManager>) -> AppState {
    build_state_with_auth(
        Arc::new(OneItemLibrary),
        Arc::new(FontConfig(EncodingOptions::default())),
        Arc::new(FontFs {
            files: Vec::new(),
            bytes: Vec::new(),
        }),
        Arc::new(FakeMediaSources),
        subtitles,
        Arc::new(StubEncoder(Ok(Vec::new()))),
        Arc::new(FixedAuth(ferrofin_traits::options::AuthorizationInfo {
            user_policy: Some(Arc::new(ferrofin_model::users::UserPolicy {
                is_administrator: true,
                enable_remote_access: true,
                ..Default::default()
            })),
            ..ferrofin_api::test_support::authenticated_user_info()
        })),
    )
}

async fn call(app: AppState, uri: &str) -> (StatusCode, Vec<u8>, Option<String>) {
    call_method(app, "GET", uri).await
}

async fn call_method(
    app: AppState,
    method: &str,
    uri: &str,
) -> (StatusCode, Vec<u8>, Option<String>) {
    let router = create_router(app);
    let response = router
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-emby-token", "tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body, content_type)
}

// ---- Subtitle deletion -----------------------------------------------------

/// `{index}` binds as ASP.NET binds an `int` route value: `0x3` is 3
/// (gl-1664), and a word is the binder's 400, before anything is deleted.
#[tokio::test]
async fn delete_subtitle_binds_its_index_as_the_query_binder() {
    let deleted = Arc::new(Mutex::new(Vec::new()));
    let app = admin_state(Arc::new(CannedSubtitles {
        deleted: deleted.clone(),
        ..CannedSubtitles::default()
    }));
    let (status, body, _) = call_method(
        app.clone(),
        "DELETE",
        &format!("/Videos/{FILED_ITEM_ID}/Subtitles/0x3"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
    let (status, _, _) = call_method(
        app,
        "DELETE",
        &format!("/Videos/{FILED_ITEM_ID}/Subtitles/three"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(*deleted.lock().unwrap(), [(FILED_ITEM_ID, 3)]);
}

/// `DeleteSubtitle` awaits `DeleteSubtitles`, which deletes the file and then
/// awaits the item's refresh (`item.RefreshMetadata`) before the `204`. The
/// rows of subtitle files gone from disk are dropped after the refresh, for
/// one that cannot probe (gl-1875).
#[tokio::test]
async fn delete_subtitle_awaits_the_items_refresh_before_204() {
    let deleted = Arc::new(Mutex::new(Vec::new()));
    let swept = Arc::new(Mutex::new(Vec::new()));
    let app = admin_state(Arc::new(CannedSubtitles {
        deleted: deleted.clone(),
        swept: swept.clone(),
        ..CannedSubtitles::default()
    }));
    let (status, body, _) = call_method(
        app,
        "DELETE",
        &format!("/Videos/{FILED_ITEM_ID}/Subtitles/3"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
    assert_eq!(*deleted.lock().unwrap(), [(FILED_ITEM_ID, 3)]);
    assert_eq!(
        *swept.lock().unwrap(),
        [(FILED_ITEM_ID, true)],
        "swept once, after the refresh"
    );
    assert!(
        AWAITED_REFRESHES
            .lock()
            .unwrap()
            .iter()
            .any(|target| target.contains(FILED_ITEM_PATH)),
        "the refresh ran before the answer"
    );
}

/// The delete and the refresh it awaits run under the request's culture, as
/// upstream's awaited `DeleteSubtitles` does, so the refresh's NFO save orders
/// names as the request asked, not as the system locale would (gl-1808).
#[tokio::test]
async fn delete_subtitle_refreshes_under_the_requests_culture() {
    let app = admin_state(Arc::new(CannedSubtitles::default()))
        // A culture no CI host runs under, so the system locale cannot pass.
        .with_request_culture("sv")
        .expect("culture");
    let (status, body, _) = call_method(
        app,
        "DELETE",
        &format!("/Videos/{FILED_ITEM_ID}/Subtitles/3"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
    let cultures = AWAITED_REFRESH_CULTURES.lock().unwrap();
    assert!(
        cultures.iter().any(|culture| culture == "sv"),
        "{cultures:?}"
    );
}

/// gl-846: an index with no subtitle file (none at all, or an embedded
/// stream's) is the `ArgumentException` `DeleteSubtitles` throws, and a nil id
/// the one `GetItemById` throws: `ExceptionMiddleware` answers both `400`. A
/// nil id never reaches the manager. gl-1723: a subtitle whose folder is
/// missing is the `DirectoryNotFoundException` `File.Delete` throws, a `404`.
/// Each is `text/plain`, "Error processing request.".
#[rstest::rstest]
#[case::no_subtitle_file(ITEM_ID, 9, true, StatusCode::BAD_REQUEST)]
#[case::nil_item_id(Uuid::nil(), 1, false, StatusCode::BAD_REQUEST)]
#[case::folder_missing(ITEM_ID, 4, true, StatusCode::NOT_FOUND)]
#[tokio::test]
async fn delete_subtitle_answers_upstreams_exception(
    #[case] item_id: Uuid,
    #[case] index: i32,
    #[case] reaches_the_manager: bool,
    #[case] expected: StatusCode,
) {
    let deleted = Arc::new(Mutex::new(Vec::new()));
    let swept = Arc::new(Mutex::new(Vec::new()));
    let app = admin_state(Arc::new(CannedSubtitles {
        deleted: deleted.clone(),
        swept: swept.clone(),
        ..CannedSubtitles::default()
    }));
    let (status, body, content_type) = call_method(
        app,
        "DELETE",
        &format!("/Videos/{}/Subtitles/{index}", item_id.simple()),
    )
    .await;
    assert_eq!(status, expected);
    assert_eq!(content_type.as_deref(), Some("text/plain"));
    assert_eq!(body, b"Error processing request.");
    assert_eq!(deleted.lock().unwrap().is_empty(), !reaches_the_manager);
    assert!(
        swept.lock().unwrap().is_empty(),
        "a failed delete sweeps nothing"
    );
}

/// `DeleteSubtitle` writes a parameterless `NotFound()` for no item: ASP.NET's
/// `ProblemDetails` (measured on Jellyfin 12.4), with its per-request `traceId`.
#[tokio::test]
async fn delete_subtitle_for_no_item_is_a_not_found_problem() {
    let (status, body, _) = call_method(
        admin_state(Arc::new(CannedSubtitles::default())),
        "DELETE",
        &format!("/Videos/{}/Subtitles/1", Uuid::from_u128(7)),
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

// ---- On-the-fly subtitle conversion ----------------------------------------

#[tokio::test]
async fn get_subtitle_converts_and_serves_vtt() {
    let app = subtitle_state(StubEncoder(Ok(b"WEBVTT\n\nHi".to_vec())));
    let (status, body, ct) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/Stream.vtt"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("text/vtt"));
    assert_eq!(body, b"WEBVTT\n\nHi");
}

#[tokio::test]
async fn get_subtitle_serves_ttml_as_application_ttml_xml() {
    // `MimeTypes.GetMimeType("file.ttml")`: the `MimeTypes` package's `.ttml` entry.
    let app = subtitle_state(StubEncoder(Ok(b"<?xml version=\"1.0\"?><tt />".to_vec())));
    let (status, _, ct) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/Stream.ttml"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("application/ttml+xml"));
}

#[tokio::test]
async fn get_subtitle_adds_vtt_time_map_when_requested() {
    let app = subtitle_state(StubEncoder(Ok(b"WEBVTT\n\nHi".to_vec())));
    let (status, body, _) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/Stream.vtt?AddVttTimeMap=true"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("X-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000"));
}

#[tokio::test]
async fn get_subtitle_js_alias_maps_to_json_mime() {
    let app = subtitle_state(StubEncoder(Ok(b"[]".to_vec())));
    let (status, _, ct) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/Stream.js"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // js → json; served as application/json (Jellyfin: MimeTypes.GetMimeType("file.json")).
    assert_eq!(ct.as_deref(), Some("application/json"));
}

/// `GetSubtitle` (both encoded branches) and `GetRemoteSubtitles` type the body
/// `MimeTypes.GetMimeType("file." + format)`: the ported table's type, and
/// `application/octet-stream` for a format it does not name (`subrip`). The
/// `vtt` case takes the time-map branch.
#[rstest::rstest]
#[case("vtt", "text/vtt")]
#[case("srt", "application/x-subrip")]
#[case("ass", "text/x-ssa")]
#[case("smi", "application/smil+xml")]
#[case("subrip", "application/octet-stream")]
#[tokio::test]
async fn subtitles_are_typed_by_the_mime_types_table(#[case] format: &str, #[case] mime: &str) {
    let app = subtitle_state(StubEncoder(Ok(b"1".to_vec())));
    let (status, _, ct) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/Stream.{format}?AddVttTimeMap=true"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some(mime));
    let app = remote_search_state(Arc::new(CannedSubtitles::default()));
    let (status, _, ct) = call(
        app,
        &format!("/Providers/Subtitles/Subtitles/canned_{format}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some(mime));
}

#[tokio::test]
async fn get_subtitle_with_ticks_route_reaches_encoder() {
    let app = subtitle_state(StubEncoder(Ok(b"WEBVTT".to_vec())));
    let (status, body, _) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/1230000/Stream.vtt"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"WEBVTT");
}

/// `{routeIndex}` and `{routeStartPositionTicks}` bind as ASP.NET binds an
/// `int` and a `long` route value: their hex forms are read
/// (`bind_route_number`'s unit test pins the values), and a word is the
/// binder's 400 (gl-1664).
#[tokio::test]
async fn subtitle_stream_routes_bind_their_numbers_as_the_query_binder() {
    let app = subtitle_state(StubEncoder(Ok(b"WEBVTT".to_vec())));
    for uri in [
        format!("/Videos/{ITEM_ID}/msrc/Subtitles/0x0/Stream.vtt"),
        format!("/Videos/{ITEM_ID}/msrc/Subtitles/%230/0x12C4B0/Stream.vtt"),
    ] {
        let (status, body, _) = call(app.clone(), &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(body, b"WEBVTT", "{uri}");
    }
    let (status, _, _) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/later/Stream.vtt"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn get_subtitle_disabled_encoder_is_not_found() {
    let app = subtitle_state(StubEncoder(Err(())));
    let (status, _, _) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/Stream.vtt"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- HLS subtitle playlist -------------------------------------------------

fn source_with_runtime(id: &str, runtime: Option<i64>) -> MediaSourceInfo {
    MediaSourceInfo {
        id: Some(id.to_owned()),
        run_time_ticks: runtime,
        ..MediaSourceInfo::default()
    }
}

#[tokio::test]
async fn subtitle_playlist_builds_segments() {
    // 25s runtime, 10s segments → 3 segments.
    let app = playlist_state(vec![source_with_runtime("msrc", Some(250_000_000))]);
    let (status, body, ct) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/subtitles.m3u8?segmentLength=10"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("application/vnd.apple.mpegurl"));
    let text = String::from_utf8(body).unwrap();
    assert!(text.starts_with("#EXTM3U"));
    assert!(text.contains("#EXT-X-TARGETDURATION:10"));
    assert!(text.trim_end().ends_with("#EXT-X-ENDLIST"));
    assert_eq!(text.matches("stream.vtt?").count(), 3);
}

#[tokio::test]
async fn subtitle_playlist_missing_item_is_not_found() {
    let app = playlist_state(vec![source_with_runtime("msrc", Some(250_000_000))]);
    let other = Uuid::from_u128(0xDEAD);
    let (status, _, _) = call(
        app,
        &format!("/Videos/{other}/msrc/Subtitles/0/subtitles.m3u8?segmentLength=10"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn subtitle_playlist_zero_runtime_is_bad_request() {
    let app = playlist_state(vec![source_with_runtime("msrc", Some(0))]);
    let (status, _, _) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/subtitles.m3u8?segmentLength=10"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn subtitle_playlist_zero_segment_length_is_bad_request() {
    let app = playlist_state(vec![source_with_runtime("msrc", Some(250_000_000))]);
    let (status, _, _) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/subtitles.m3u8?segmentLength=0"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn subtitle_playlist_unknown_source_is_not_found() {
    let app = playlist_state(vec![source_with_runtime("other", Some(250_000_000))]);
    let (status, _, _) = call(
        app,
        &format!("/Videos/{ITEM_ID}/msrc/Subtitles/0/subtitles.m3u8?segmentLength=10"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- Remote subtitle search ------------------------------------------------

#[tokio::test]
async fn subtitle_remote_search_is_empty_list() {
    let app = remote_search_state(Arc::new(CannedSubtitles::default()));
    let (status, body, _) =
        call(app, &format!("/Items/{ITEM_ID}/RemoteSearch/Subtitles/eng")).await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = v.as_array().unwrap();
    assert!(items.is_empty(), "{items:?}");
}

// ---- Remote subtitle download ----------------------------------------------

/// Collects what a `tracing` fmt subscriber writes.
#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `SubtitleController.DownloadRemoteSubtitles` catches whatever its `try`
/// throws, the download or the refresh queued after it, logs it at error and
/// still answers `204` (gl-178).
#[tokio::test]
async fn a_failed_remote_download_or_refresh_is_logged_and_still_answers_204() {
    for (download_succeeds, item_id, cause) in [
        (false, ITEM_ID, "no providers"),
        (true, FILED_ITEM_ID, "needs a library scanner"),
    ] {
        let app = remote_search_state(Arc::new(CannedSubtitles {
            download_succeeds,
            ..CannedSubtitles::default()
        }));
        let log = CapturedLog::default();
        let writer = log.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        let response = create_router(app)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/Items/{item_id}/RemoteSearch/Subtitles/abc_42"))
                    .header("X-Emby-Token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{cause}");
        let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let line = logged
            .lines()
            .find(|line| line.contains("ERROR") && line.contains("Error downloading subtitles"))
            .unwrap_or_else(|| panic!("no error line for {cause}: {logged}"));
        // The event's own fields: the request span also prints the path, which holds both ids.
        assert!(
            line.contains(&format!("item_id={item_id}"))
                && line.contains("subtitle_id=\"abc_42\"")
                && line.contains(cause),
            "{line}"
        );
    }
}

/// A client that hangs up during a subtitle download or upload does not stop
/// it: upstream passes `CancellationToken.None` (or no token) and never reads
/// `RequestAborted`, so the subtitle is saved and the item's refresh queued
/// (gl-1645).
#[rstest::rstest]
#[case::download(
    DOWNLOAD_HANGUP_ID,
    "Items",
    "RemoteSearch/Subtitles/abc_42",
    "",
    "download"
)]
#[case::upload(
    UPLOAD_HANGUP_ID,
    "Videos",
    "Subtitles",
    r#"{"Language":"eng","Format":"srt","IsForced":false,"IsHearingImpaired":false,"Data":"aGk="}"#,
    "upload"
)]
#[tokio::test]
async fn a_subtitle_write_finishes_after_the_client_hangs_up(
    #[case] item_id: Uuid,
    #[case] controller: &str,
    #[case] route: &str,
    #[case] body: &'static str,
    #[case] write: &str,
) {
    let gate = Arc::new(WriteGate::default());
    let app = remote_search_state(Arc::new(CannedSubtitles {
        gate: Some(Arc::clone(&gate)),
        ..CannedSubtitles::default()
    }));
    let request = Request::builder()
        .method("POST")
        .uri(format!("/{controller}/{item_id}/{route}"))
        .header("X-Emby-Token", "tok")
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let pending = tokio::spawn(create_router(app).oneshot(request));
    gate.started.notified().await;
    pending.abort();
    assert!(
        pending.await.is_err_and(|e| e.is_cancelled()),
        "the request was dropped"
    );
    gate.release.notify_one();
    let refreshed = || {
        QUEUED_REFRESHES
            .lock()
            .unwrap()
            .iter()
            .any(|id| Uuid::parse_str(id).ok() == Some(item_id))
    };
    for _ in 0..200 {
        if refreshed() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(*gate.finished.lock().unwrap(), [write]);
    assert!(refreshed(), "the item's refresh was queued");
}

/// A download that fails after its client hung up is still logged, once, as
/// upstream's `catch` logs it (gl-1645): the log is inside the download's task.
#[tokio::test]
async fn a_subtitle_download_that_fails_after_the_client_hung_up_is_logged() {
    let log = CapturedLog::default();
    let writer = log.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let gate = Arc::new(WriteGate {
        download_fails: true,
        ..WriteGate::default()
    });
    let app = remote_search_state(Arc::new(CannedSubtitles {
        gate: Some(Arc::clone(&gate)),
        ..CannedSubtitles::default()
    }));
    let request = Request::builder()
        .method("POST")
        .uri(format!("/Items/{ITEM_ID}/RemoteSearch/Subtitles/abc_42"))
        .header("X-Emby-Token", "tok")
        .body(Body::empty())
        .unwrap();
    let pending = tokio::spawn(create_router(app).oneshot(request));
    gate.started.notified().await;
    pending.abort();
    assert!(
        pending.await.is_err_and(|e| e.is_cancelled()),
        "the request was dropped"
    );
    gate.release.notify_one();
    let errors = || {
        String::from_utf8(log.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("ERROR") && line.contains("Error downloading subtitles"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    for _ in 0..200 {
        if !errors().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let errors = errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains(&format!("item_id={ITEM_ID}"))
            && errors[0].contains("subtitle_id=\"abc_42\"")
            && errors[0].contains("the provider went away"),
        "{errors:?}"
    );
}

// ---- OpenSubtitles login validation ----------------------------------------

/// Upstream binds `[FromBody] LoginInfoInput` through the MVC binder, so member
/// names bind ignoring case; the provider receives the canonical PascalCase
/// shape it deserializes (`OpenSubtitlesConfig`).
#[tokio::test]
async fn open_subtitles_login_binds_ignoring_case_and_forwards_pascal_case() {
    let subtitles = Arc::new(CannedSubtitles::default());
    let app = remote_search_state(subtitles.clone());
    let post = |content_type: Option<&'static str>, body: &'static str| {
        let mut request = Request::builder()
            .method("POST")
            .uri("/Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo");
        if let Some(content_type) = content_type {
            request = request.header("Content-Type", content_type);
        }
        create_router(app.clone()).oneshot(request.body(Body::from(body)).unwrap())
    };
    let response = post(
        Some("application/json"),
        r#"{"username":"u","PASSWORD":"p","apiKey":"k"}"#,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // gl-25: `Ok(new { Downloads = …AllowedDownloads ?? 0 })`.
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"Downloads": 20})
    );
    let logins = subtitles.logins.lock().unwrap().clone();
    assert_eq!(logins.len(), 1);
    assert_eq!(logins[0].0, "Open Subtitles");
    let forwarded: serde_json::Value = serde_json::from_slice(&logins[0].1).unwrap();
    assert_eq!(
        forwarded,
        serde_json::json!({"ApiKey": "k", "Username": "u", "Password": "p"})
    );

    // `[ApiController]`: no JSON content type is 415, before any login.
    let response = post(None, r#"{"Username":"u"}"#).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(subtitles.logins.lock().unwrap().len(), 1);

    // gl-25: a refused login is `Unauthorized(new { Message = msg })`.
    let response = post(
        Some("application/json"),
        r#"{"Username":"bad","Password":"p"}"#,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"Message": "Unauthorized - nope"})
    );
}

/// gl-1673, measured on Jellyfin 12.4.0 with the OpenSubtitles plugin 25.0.0.0:
/// a body that does not bind also names the plugin's `[FromBody]
/// LoginInfoInput body`, required under its nullable reference types.
#[tokio::test]
async fn open_subtitles_login_names_the_body_parameter_when_the_body_does_not_bind() {
    let subtitles = Arc::new(CannedSubtitles::default());
    let app = remote_search_state(subtitles.clone());
    for (body, complaint) in [("", ""), ("[]", "$")] {
        let response = create_router(app.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo")
                    .header("Content-Type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let errors = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["errors"].clone();
        assert_eq!(
            errors["body"],
            serde_json::json!(["The body field is required."]),
            "{body}"
        );
        assert_eq!(errors.as_object().unwrap().len(), 2, "{body}: {errors}");
        assert!(errors.get(complaint).is_some(), "{body}: {errors}");
    }
    assert!(subtitles.logins.lock().unwrap().is_empty());
}

// ---- FallbackFont ----------------------------------------------------------

fn options_with_path(path: Option<&str>) -> EncodingOptions {
    EncodingOptions {
        fallback_font_path: path.map(str::to_owned),
        ..EncodingOptions::default()
    }
}

#[tokio::test]
async fn fallback_font_list_empty_when_unconfigured() {
    let app = font_state(
        options_with_path(None),
        FontFs {
            files: Vec::new(),
            bytes: Vec::new(),
        },
    );
    let (status, body, _) = call(app, "/FallbackFont/Fonts").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"[]");
}

#[tokio::test]
async fn fallback_font_list_returns_sorted_fonts() {
    let app = font_state(
        options_with_path(Some("/fonts")),
        FontFs {
            files: vec![font("b.ttf", 200), font("a.ttf", 100)],
            bytes: Vec::new(),
        },
    );
    let (status, body, _) = call(app, "/FallbackFont/Fonts").await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    // Sorted by size ascending → a.ttf (100) precedes b.ttf (200).
    let a = text.find("a.ttf").unwrap();
    let b = text.find("b.ttf").unwrap();
    assert!(a < b, "fonts should be size-ordered: {text}");
}

#[tokio::test]
async fn fallback_font_list_stops_at_size_cap() {
    // Two 15 MiB fonts: the running total reaches the 20 MiB cap on the second,
    // so only the first is served.
    let fifteen_mib = 15 * 1024 * 1024;
    let app = font_state(
        options_with_path(Some("/fonts")),
        FontFs {
            files: vec![font("a.ttf", fifteen_mib), font("b.ttf", fifteen_mib)],
            bytes: Vec::new(),
        },
    );
    let (status, body, _) = call(app, "/FallbackFont/Fonts").await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("a.ttf"));
    assert!(!text.contains("b.ttf"), "second font past cap: {text}");
}

#[tokio::test]
async fn fallback_font_serves_named_file() {
    let app = font_state(
        options_with_path(Some("/fonts")),
        FontFs {
            files: vec![font("Roboto.ttf", 42)],
            bytes: b"FONTBYTES".to_vec(),
        },
    );
    let (status, body, ct) = call(app, "/FallbackFont/Fonts/roboto.ttf").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("font/ttf"));
    assert_eq!(body, b"FONTBYTES");
}

#[tokio::test]
async fn fallback_font_unconfigured_path_is_ok_empty() {
    let app = font_state(
        options_with_path(None),
        FontFs {
            files: Vec::new(),
            bytes: Vec::new(),
        },
    );
    let (status, body, _) = call(app, "/FallbackFont/Fonts/roboto.ttf").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty(), "{body:?}");
}

#[tokio::test]
async fn fallback_font_missing_named_file_is_ok_empty() {
    let app = font_state(
        options_with_path(Some("/fonts")),
        FontFs {
            files: vec![font("Roboto.ttf", 42)],
            bytes: b"FONTBYTES".to_vec(),
        },
    );
    let (status, body, _) = call(app, "/FallbackFont/Fonts/absent.ttf").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty(), "{body:?}");
}

/// Fetches `name` with `headers` from a folder holding `Roboto.ttf`.
async fn get_font(
    file_system: impl FileSystem + 'static,
    name: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    let mut request = Request::builder()
        .uri(format!("/FallbackFont/Fonts/{name}"))
        .header("x-emby-token", "tok");
    for (header, value) in headers {
        request = request.header(*header, *value);
    }
    let app = build_state(
        Arc::new(OneItemLibrary),
        Arc::new(FontConfig(options_with_path(Some("/fonts")))),
        Arc::new(file_system),
        Arc::new(FixedSources(Vec::new())),
        Arc::new(FakeSubtitles),
        Arc::new(StubEncoder(Ok(Vec::new()))),
    );
    create_router(app)
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn roboto() -> FontFs {
    FontFs {
        files: vec![font("Roboto.ttf", 42)],
        bytes: b"FONTBYTES".to_vec(),
    }
}

/// What `font()` stamps on a file, as an HTTP date.
const FONT_DATE: &str = "Mon, 01 Jan 2024 00:00:00 GMT";

/// Oracle: Jellyfin 12.4. `PhysicalFile(path, type)` sends the length and the
/// date, and leaves range processing off, so a `Range` gets the whole font.
#[tokio::test]
async fn a_font_answers_as_upstreams_physical_file() {
    let response = get_font(roboto(), "ROBOTO.TTF", &[("Range", "bytes=0-1")]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], "font/ttf");
    assert_eq!(headers["content-length"], "9");
    assert_eq!(headers["last-modified"], FONT_DATE);
    assert!(!headers.contains_key("accept-ranges"));
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body.as_ref(), b"FONTBYTES");
}

/// A font dated before 1970 sends its date, as upstream's `Last-Modified` does.
#[tokio::test]
async fn a_font_from_before_the_epoch_keeps_its_date() {
    let mut old = font("Roboto.ttf", 42);
    old.date_modified = Utc.with_ymd_and_hms(1969, 7, 20, 20, 17, 0).unwrap();
    let fs = FontFs {
        files: vec![old],
        bytes: b"FONTBYTES".to_vec(),
    };
    let response = get_font(fs, "roboto.ttf", &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["last-modified"],
        "Sun, 20 Jul 1969 20:17:00 GMT"
    );
}

/// Oracle: Jellyfin 12.4's `PhysicalFile`, but for two cases. `modified_since_later`
/// was not run (the file was dated the day it ran), so its 304 is inferred from the
/// same-date case. `no_entity_tag_to_match` sends together two headers that were
/// run singly, each a 200.
#[rstest::rstest]
#[case::modified_since_the_same_date(&[("If-Modified-Since", FONT_DATE)], StatusCode::NOT_MODIFIED)]
#[case::modified_since_rfc_850(&[("If-Modified-Since", "Monday, 01-Jan-24 00:00:00 GMT")], StatusCode::NOT_MODIFIED)]
#[case::modified_since_asctime(&[("If-Modified-Since", "Mon Jan  1 00:00:00 2024")], StatusCode::NOT_MODIFIED)]
#[case::modified_since_later(&[("If-Modified-Since", "Tue, 02 Jan 2024 00:00:00 GMT")], StatusCode::NOT_MODIFIED)]
#[case::modified_since_earlier(&[("If-Modified-Since", "Sun, 31 Dec 2023 00:00:00 GMT")], StatusCode::OK)]
#[case::modified_since_the_future(&[("If-Modified-Since", "Fri, 01 Jan 2100 00:00:00 GMT")], StatusCode::OK)]
#[case::modified_since_garbage(&[("If-Modified-Since", "garbage")], StatusCode::OK)]
#[case::modified_since_the_wrong_weekday(&[("If-Modified-Since", "Tue, 01 Jan 2024 00:00:00 GMT")], StatusCode::OK)]
#[case::unmodified_since_earlier(&[("If-Unmodified-Since", "Sun, 31 Dec 2023 00:00:00 GMT")], StatusCode::PRECONDITION_FAILED)]
#[case::unmodified_since_the_same_date(&[("If-Unmodified-Since", FONT_DATE)], StatusCode::OK)]
#[case::failed_beats_not_modified(
    &[("If-Modified-Since", FONT_DATE), ("If-Unmodified-Since", "Sun, 31 Dec 2023 00:00:00 GMT")],
    StatusCode::PRECONDITION_FAILED
)]
#[case::passed_beats_not_modified(
    &[("If-Modified-Since", FONT_DATE), ("If-Unmodified-Since", FONT_DATE)],
    StatusCode::OK
)]
#[case::no_entity_tag_to_match(&[("If-None-Match", "*"), ("If-Match", "\"x\"")], StatusCode::OK)]
#[tokio::test]
async fn a_fonts_preconditions_answer_as_upstream_does(
    #[case] headers: &[(&str, &str)],
    #[case] expected: StatusCode,
) {
    let response = get_font(roboto(), "roboto.ttf", headers).await;
    assert_eq!(response.status(), expected);
    assert_eq!(response.headers()["last-modified"], FONT_DATE);
    if expected != StatusCode::OK {
        assert!(!response.headers().contains_key("content-type"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body.is_empty(), "{body:?}");
    }
}

/// Oracle: Jellyfin 12.4, `MimeTypes.GetMimeType` on each extension.
#[rstest::rstest]
#[case("a.ttf", "font/ttf")]
#[case("a.TTF", "font/ttf")]
#[case(".ttf", "font/ttf")]
#[case("a.otf", "font/otf")]
#[case("a.OTF", "font/otf")]
#[case("a.woff", "font/woff")]
#[case("a.woff2", "font/woff2")]
#[case("a.ttc", "font/collection")]
#[case("a.eot", "application/vnd.ms-fontobject")]
#[case("a.pfb", "application/x-font-type1")]
#[case("a.foo", "application/octet-stream")]
#[case("noext", "application/octet-stream")]
#[tokio::test]
async fn a_font_has_upstreams_content_type(#[case] name: &str, #[case] expected: &str) {
    let fs = FontFs {
        files: vec![font(name, 42)],
        bytes: b"FONTBYTES".to_vec(),
    };
    let response = get_font(fs, name, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], expected);
}

/// A folder listing `Roboto.ttf`, which then cannot be opened.
struct UnopenableFont(fn() -> ServiceError);

impl FileSystem for UnopenableFont {
    fn get_file_system_entries(&self, _path: &str) -> Vec<ferrofin_model::io::FileSystemEntryInfo> {
        unimplemented!("unused")
    }
    fn get_drives(&self) -> Vec<ferrofin_model::io::FileSystemEntryInfo> {
        unimplemented!("unused")
    }
    fn file_exists(&self, _path: &str) -> bool {
        unimplemented!("unused")
    }
    fn directory_exists(&self, _path: &str) -> bool {
        unimplemented!("unused")
    }
    fn validate_writable(&self, _path: &str) -> Result<(), ServiceError> {
        unimplemented!("unused")
    }
    fn get_files(&self, _path: &str, _extensions: &[&str]) -> Vec<FileMetadata> {
        vec![font("Roboto.ttf", 42)]
    }
    fn read_file(&self, _path: &str) -> Result<Vec<u8>, ServiceError> {
        Err((self.0)())
    }
}

/// Oracle: Jellyfin 12.4 answers 500 for a font it cannot read. One gone since
/// the listing is a `FileNotFoundException`, a 404. Both as before streaming.
#[tokio::test]
async fn a_font_that_cannot_be_opened_keeps_its_status() {
    let refused = UnopenableFont(|| ServiceError::backend("permission denied"));
    let response = get_font(refused, "roboto.ttf", &[]).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let gone = UnopenableFont(|| ServiceError::not_found("gone"));
    let response = get_font(gone, "roboto.ttf", &[]).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Only a 200 opens the file: `PhysicalFile` stats it for the preconditions.
    let refused = UnopenableFont(|| ServiceError::backend("permission denied"));
    let response = get_font(refused, "roboto.ttf", &[("If-Modified-Since", FONT_DATE)]).await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
}

/// `[FromRoute, Required] string name`: a blank value is no value.
#[tokio::test]
async fn a_blank_font_name_is_a_bad_request() {
    let response = get_font(roboto(), "%20", &[]).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

/// `ThenBy(i => i.Name)` is the culture's order, not the bytes'.
#[tokio::test]
async fn fallback_font_list_orders_names_by_the_culture() {
    let app = font_state(
        options_with_path(Some("/fonts")),
        FontFs {
            files: vec![font("Z.ttf", 1), font("a.ttf", 1), font("B.ttf", 1)],
            bytes: Vec::new(),
        },
    );
    let (status, body, _) = call(app, "/FallbackFont/Fonts").await;
    assert_eq!(status, StatusCode::OK);
    let fonts: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = fonts
        .as_array()
        .unwrap()
        .iter()
        .map(|font| font["Name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a.ttf", "B.ttf", "Z.ttf"]);
}

/// Listing the fallback fonts and serving one run on the blocking pool, never
/// inline on a runtime worker: the endpoint is hit on every ASS playback and
/// a CJK font runs to 20 MB. With the pool's only thread held busy neither
/// request can finish, which an inline read would ignore.
#[test]
fn fallback_font_calls_go_through_the_blocking_pool() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let hog = tokio::task::spawn_blocking(move || {
            busy_tx.send(()).ok();
            release_rx.recv().ok();
        });
        busy_rx.await.unwrap();

        for uri in ["/FallbackFont/Fonts", "/FallbackFont/Fonts/roboto.ttf"] {
            let app = font_state(
                options_with_path(Some("/fonts")),
                FontFs {
                    files: vec![font("Roboto.ttf", 42)],
                    bytes: b"FONTBYTES".to_vec(),
                },
            );
            let starved =
                tokio::time::timeout(std::time::Duration::from_millis(250), call(app, uri)).await;
            assert!(starved.is_err(), "{uri} answered inline");
        }

        release_tx.send(()).unwrap();
        hog.await.unwrap();
    });
}

#[tokio::test]
async fn subtitle_management_gates_every_operation_but_deletion_requires_admin() {
    use ferrofin_api::test_support::sample_user;
    use ferrofin_model::users::UserPolicy;
    use ferrofin_traits::options::AuthorizationInfo;
    for (admin, enabled, api_key) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (false, false, true),
    ] {
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let info = AuthorizationInfo {
            is_authenticated: true,
            is_api_key: api_key,
            user: (!api_key).then(sample_user).map(Arc::new),
            user_policy: Some(Arc::new(UserPolicy {
                is_administrator: admin,
                enable_subtitle_management: enabled,
                enable_remote_access: true,
                ..Default::default()
            })),
            ..Default::default()
        };
        let app = build_state_with_auth(
            Arc::new(OneItemLibrary),
            Arc::new(FontConfig(EncodingOptions::default())),
            Arc::new(FontFs {
                files: Vec::new(),
                bytes: Vec::new(),
            }),
            Arc::new(FakeMediaSources),
            Arc::new(CannedSubtitles {
                deleted: deleted.clone(),
                ..CannedSubtitles::default()
            }),
            Arc::new(StubEncoder(Ok(Vec::new()))),
            Arc::new(FixedAuth(info)),
        );
        for (method, uri, body, allowed) in [
            (
                "POST",
                format!("/Videos/{ITEM_ID}/Subtitles"),
                r#"{"Language":"eng","Format":"srt","Data":"aGk="}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                "GET",
                format!("/Items/{ITEM_ID}/RemoteSearch/Subtitles/eng"),
                "",
                StatusCode::OK,
            ),
            (
                "POST",
                format!("/Items/{ITEM_ID}/RemoteSearch/Subtitles/missing"),
                "",
                StatusCode::NO_CONTENT,
            ),
            (
                "GET",
                "/Providers/Subtitles/Subtitles/missing".to_owned(),
                "",
                StatusCode::BAD_REQUEST,
            ),
            (
                "DELETE",
                format!("/Videos/{FILED_ITEM_ID}/Subtitles/1"),
                "",
                StatusCode::NO_CONTENT,
            ),
            // gl-25: the plugin controller is `[Authorize(Policy =
            // Policies.SubtitleManagement)]`, as the contract records.
            (
                "POST",
                "/Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo".to_owned(),
                r#"{"Username":"u","Password":"p"}"#,
                StatusCode::OK,
            ),
        ] {
            let permitted = admin || api_key || (enabled && method != "DELETE");
            let response = create_router(app.clone())
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(&uri)
                        .header("X-Emby-Token", "tok")
                        .header("Content-Type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if permitted {
                    allowed
                } else {
                    StatusCode::FORBIDDEN
                },
                "{admin} {enabled} {api_key} {method} {uri}"
            );
        }
        assert_eq!(deleted.lock().unwrap().len(), usize::from(admin || api_key));
    }
}

// ---- Item kind --------------------------------------------------------------

/// `SubtitleController` resolves `GetItemById<Video>` for search, download,
/// upload and the subtitle playlist, so a non-video item is a `404` there and
/// no sidecar is ever written beside a series, season or audio path.
#[tokio::test]
async fn video_only_subtitle_routes_refuse_a_non_video_item() {
    let app = remote_search_state(Arc::new(CannedSubtitles::default()));
    for (method, uri, body) in [
        (
            "GET",
            format!("/Items/{SERIES_ID}/RemoteSearch/Subtitles/eng"),
            "",
        ),
        (
            "POST",
            format!("/Items/{SERIES_ID}/RemoteSearch/Subtitles/sub1"),
            "",
        ),
        (
            "POST",
            format!("/Videos/{SERIES_ID}/Subtitles"),
            r#"{"Language":"eng","Format":"srt","IsForced":false,"IsHearingImpaired":false,"Data":"aGk="}"#,
        ),
        (
            "GET",
            format!("/Videos/{SERIES_ID}/msrc/Subtitles/0/subtitles.m3u8?segmentLength=10"),
            "",
        ),
    ] {
        let response = create_router(app.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header("X-Emby-Token", "tok")
                    .header("Content-Type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

/// gl-24: `UploadSubtitle` binds its `[FromBody]` DTO under Kestrel's
/// 30,000,000-byte default, so a subtitle with embedded fonts past axum's
/// implicit 2 MiB reaches the manager whole, and a body past the limit is a
/// `413`, not a `400` claiming the body is required.
#[tokio::test]
async fn subtitle_upload_takes_bodies_up_to_kestrels_default_limit() {
    let subtitles = Arc::new(CannedSubtitles::default());
    let uploads = subtitles.uploads.clone();
    let app = remote_search_state(subtitles);
    let upload = |data: String| {
        let app = app.clone();
        async move {
            let body = format!(
                r#"{{"Language":"eng","Format":"ass","IsForced":false,"IsHearingImpaired":false,"Data":"{data}"}}"#
            );
            let response = create_router(app)
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/Videos/{ITEM_ID}/Subtitles"))
                        .header("X-Emby-Token", "tok")
                        .header("Content-Type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };

    let (status, body) = upload("A".repeat(4_000_000)).await;
    // The canned manager refuses every upload: reaching it is the point.
    assert_eq!(*uploads.lock().unwrap(), [3_000_000], "{status} {body}");

    let (status, body) = upload("A".repeat(30_000_000)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!body.contains("The body field is required."), "{body}");
    assert_eq!(uploads.lock().unwrap().len(), 1);
}

// ---- Graphical subtitles served raw ----------------------------------------

/// `SubtitleControllerTests.SubtitleIndex`.
const SUBTITLE_INDEX: i32 = 2;

/// A state whose item has one source (id = the item id, `N` format) with an
/// external subtitle track at [`SUBTITLE_INDEX`] of `codec`, and an encoder
/// resolving that track to `path`.
fn graphical_state(codec: &str, path: &str) -> (AppState, Arc<PathEncoder>) {
    let source = MediaSourceInfo {
        id: Some(ITEM_ID.simple().to_string()),
        media_streams: vec![MediaStream {
            stream_type: MediaStreamType::Subtitle,
            index: SUBTITLE_INDEX,
            codec: Some(codec.to_owned()),
            path: Some(path.to_owned()),
            is_external: true,
            ..MediaStream::default()
        }],
        ..MediaSourceInfo::default()
    };
    let encoder = Arc::new(PathEncoder {
        path: path.to_owned(),
        encoded: std::sync::atomic::AtomicBool::new(false),
    });
    let state = build_state(
        Arc::new(OneItemLibrary),
        Arc::new(FontConfig(EncodingOptions::default())),
        Arc::new(FontFs {
            files: Vec::new(),
            bytes: Vec::new(),
        }),
        Arc::new(FixedSources(vec![source])),
        Arc::new(FakeSubtitles),
        Arc::clone(&encoder) as Arc<dyn SubtitleEncoder>,
    );
    (state, encoder)
}

/// `GET` with a `Range` header; returns the status, body and the
/// `Content-Type` and `Accept-Ranges` headers.
async fn call_range(
    app: AppState,
    uri: &str,
    range: &str,
) -> (StatusCode, Vec<u8>, Option<String>, Option<String>) {
    let response = create_router(app)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("x-emby-token", "tok")
                .header("range", range)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let (content_type, accept_ranges) = (header("content-type"), header("accept-ranges"));
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body, content_type, accept_ranges)
}

/// `GetSubtitle_GraphicalStream_ReturnsRawFileWithRangeProcessing` (v12.2):
/// a PGS `.sup` and an extracted VobSub `.mks` are handed over untouched,
/// with Range processing, and never encoded. Both routes. The type is
/// `MimeTypes.GetMimeType(subtitlePath)`: the `MimeTypes` package's `.mks` row,
/// and its default for `.sup`, which it does not know.
#[rstest::rstest]
#[case("pgssub", "sub.sup", "Stream.pgssub", "application/octet-stream")]
#[case("dvdsub", "sub.mks", "Stream.vobsub", "video/x-matroska")]
#[case("pgssub", "sub.sup", "0/Stream.pgssub", "application/octet-stream")]
#[tokio::test]
async fn get_subtitle_graphical_stream_returns_raw_file_with_range_processing(
    #[case] codec: &str,
    #[case] file_name: &str,
    #[case] route: &str,
    #[case] expected_type: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(file_name);
    let payload: Vec<u8> = (0..=255).collect();
    std::fs::write(&path, &payload).unwrap();
    let (state, encoder) = graphical_state(codec, &path.to_string_lossy());

    let (status, body, content_type, accept_ranges) = call_range(
        state,
        &format!(
            "/Videos/{ITEM_ID}/{}/Subtitles/{SUBTITLE_INDEX}/{route}",
            ITEM_ID.simple()
        ),
        "bytes=10-19",
    )
    .await;

    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, payload[10..20]);
    assert_eq!(content_type.as_deref(), Some(expected_type));
    assert_eq!(accept_ranges.as_deref(), Some("bytes"));
    assert!(
        !encoder.encoded.load(std::sync::atomic::Ordering::SeqCst),
        "a raw track is never encoded"
    );
}

/// `GetSubtitle_RemotelyHostedGraphicalStream_FallsBackToEncoder`,
/// `GetSubtitle_VobSubIdxPair_FallsBackToEncoder` and
/// `GetSubtitle_TextStream_IsEncoded`: no local `.sup`/`.mks` to hand over,
/// so the encoder answers.
#[rstest::rstest]
#[case("pgssub", "https://example.com/sub.sup", "pgssub")]
#[case("dvdsub", "/media/sub.idx", "vobsub")]
#[case("subrip", "/media/sub.srt", "vtt")]
#[tokio::test]
async fn get_subtitle_without_a_local_graphical_file_falls_back_to_the_encoder(
    #[case] codec: &str,
    #[case] path: &str,
    #[case] format: &str,
) {
    let (state, encoder) = graphical_state(codec, path);
    let (status, body, _) = call(
        state,
        &format!(
            "/Videos/{ITEM_ID}/{}/Subtitles/{SUBTITLE_INDEX}/Stream.{format}",
            ITEM_ID.simple()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, vec![1, 2, 3]);
    assert!(encoder.encoded.load(std::sync::atomic::Ordering::SeqCst));
}
