//! [`AppState`] — the dependency-injection seam shared by every handler.
//!
//! Handlers depend only on the `ferrofin-traits` manager traits, held here as
//! `Arc<dyn Trait>`. The concrete implementations are wired at the composition
//! root (`ferrofin-server`, Wave 8); `ferrofin-api` never names `ferrofin-core`. Tests
//! inject small fake trait impls instead.
//!
//! [`AppState`] is a thin `Arc<`[`Inner`]`>` newtype so it is cheap to
//! [`Clone`] into every axum handler (axum requires `State` to be `Clone`).

use std::sync::Arc;

use ferrofin_traits::activity::ActivityManager;
use ferrofin_traits::collections::{CollectionManager, PlaylistManager};
use ferrofin_traits::configuration::{DisplayPreferencesManager, ServerConfigurationManager};
use ferrofin_traits::devices::DeviceManager;
use ferrofin_traits::dto::DtoService;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::ClientEventLogger;
use ferrofin_traits::filesystem::FileSystem;
use ferrofin_traits::library::{
    LibraryManager, LibraryMonitor, MediaSourceManager, MusicManager, SearchManager,
    SimilarItemsManager, UserDataManager, UserManager, UserViewManager, VirtualFolderManager,
};
use ferrofin_traits::localization::LocalizationManager;
use ferrofin_traits::media_encoding::{AttachmentExtractor, HlsStreamManager, SubtitleEncoder};
use ferrofin_traits::media_segments::MediaSegmentManager;
use ferrofin_traits::net::{AuthService, AuthorizationContext};
use ferrofin_traits::plugins::{DisabledPluginManager, PluginManager};
use ferrofin_traits::providers::ProviderManager;
use ferrofin_traits::security::{ApiKeyManager, QuickConnect};
use ferrofin_traits::server_settings::{DisabledServerSettings, ServerSettingsManager};
use ferrofin_traits::session::SessionManager;
use ferrofin_traits::stubs::DisabledHlsStreamManager;
use ferrofin_traits::stubs::DisabledSubtitleEncoder;
use ferrofin_traits::stubs::DisabledVirtualFolderManager;
use ferrofin_traits::stubs::LyricManager;
use ferrofin_traits::stubs::NoopLibraryMonitor;
use ferrofin_traits::subtitles::SubtitleManager;
use ferrofin_traits::system::{ServerApplicationHost, SystemManager};
use ferrofin_traits::tasks::TaskManager;
use ferrofin_traits::trickplay::TrickplayManager;
use ferrofin_traits::tv::TvSeriesManager;

use crate::error::ApiError;

/// C# `GetNormalizedRemoteIP`: an IPv4-mapped IPv6 peer is compared as the IPv4
/// address it actually is.
#[must_use]
pub fn normalize_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, std::net::IpAddr::V4),
        std::net::IpAddr::V4(_) => ip,
    }
}

/// The `X-Forwarded-For` chain the client-address walk steps through, nearest
/// hop first: the entries from the right, up to the first that does not parse
/// as an address.
///
/// ASP.NET's `ApplyForwarders` walks the entries from the right while the
/// address it trusts so far is a known proxy, and stops at the first one that
/// does not parse ("Stop at the first unparsable IP"), keeping the last
/// address it trusted. No entry left of that one is ever reached, so none is
/// yielded. A known proxy that writes an obfuscated token for its client
/// (Squid's `unknown`) therefore leaves the proxy as the client, and the
/// entries before the token, which that client wrote itself, cannot be taken
/// for its address.
///
/// The entries are split and unquoted as `GetCommaSeparatedValues` does, the
/// list [`walk_forwarded_headers`](crate::forwarded_headers::walk_forwarded_headers)
/// walks for the scheme and host, and read lazily: the walk reads only the
/// entries it reaches, none for a peer that is not a known proxy. A port may
/// be appended to an entry (`203.0.113.9:41234`), and an IPv6 entry may be
/// bracketed; both spellings are read.
pub fn forwarded_for(
    headers: &axum::http::HeaderMap,
) -> impl Iterator<Item = std::net::IpAddr> + '_ {
    crate::forwarded_headers::entries_from_right(headers, "x-forwarded-for")
        .map_while(|entry| parse_forwarded_entry(&entry))
}

/// One `X-Forwarded-For` entry as an address: port of .NET's
/// `IPEndPoint.TryParse`, which `ApplyForwarders` reads each entry with.
///
/// A port follows the last colon when a `]` comes just before it or no other
/// colon does; it is digits only and at most 65535. The rest is read by
/// `IPAddress.TryParse`
/// ([`try_parse_ip_address`](ferrofin_networking::net_utils::try_parse_ip_address)),
/// so the old numeric IPv4 spellings (`2130706434`, `127.2:80`) and an IPv6
/// scope (`[fe80::1%2]`) parse, and a bracketed IPv4 address and unbalanced or
/// doubled brackets do not.
///
/// The scope is dropped, where Jellyfin keeps it in the client address it
/// reports (a session's `RemoteEndPoint` reads `fe80::1%2`). Fix path: gl-1822.
#[must_use]
pub(crate) fn parse_forwarded_entry(entry: &str) -> Option<std::net::IpAddr> {
    let (address, port) = match entry.rfind(':') {
        Some(colon)
            if colon > 0 && (entry[..colon].ends_with(']') || !entry[..colon].contains(':')) =>
        {
            (&entry[..colon], Some(&entry[colon + 1..]))
        }
        _ => (entry, None),
    };
    let address = ferrofin_networking::net_utils::try_parse_ip_address(address)?;
    // `uint.TryParse` with `NumberStyles.None`, then at most `MaxPort`.
    port.is_none_or(|port| port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok())
        .then(|| normalize_ip(address))
}

/// The managers behind [`AppState`], held once and shared via [`Arc`].
///
/// One field per `ferrofin-traits` manager the API layer calls. Each is a trait
/// object so the concrete type is chosen at the composition root, not baked into
/// this crate.
pub struct Inner {
    /// Serializes named saves through validation, persistence and live updates,
    /// and with the Live TV manager's own write of `livetv`.
    pub configuration_write_lock: Arc<tokio::sync::Mutex<()>>,
    /// Store validators registered by the composition root, keyed case-insensitively.
    pub configuration_validators: std::collections::HashMap<
        String,
        Arc<dyn ferrofin_common::configuration::ValidatingConfiguration + Send + Sync>,
    >,
    /// Checks run after every committed named save, registered by the
    /// composition root (Jellyfin's `NamedConfigurationUpdated` handlers).
    pub committed_configuration_checks:
        Vec<Arc<dyn ferrofin_common::configuration::CommittedConfigurationCheck>>,
    /// The network policy — which peers count as local, and which remote ones
    /// may reach the server at all (`RemoteIPFilter`).
    ///
    /// `None` in tests and until the composition root wires it, in which case
    /// the private-range fallback in `handlers::system::is_in_local_network`
    /// applies and no remote filter is enforced. Behind a lock because
    /// `NetworkManager::update_settings` rewrites its caches when an admin
    /// saves the network configuration.
    pub network: Option<Arc<std::sync::RwLock<ferrofin_networking::NetworkManager>>>,
    /// Library catalogue queries and item resolution.
    pub library: Arc<dyn LibraryManager>,
    /// User accounts, authentication policy, and profiles.
    pub users: Arc<dyn UserManager>,
    /// A user's home-screen views (folders, collections, latest).
    pub user_views: Arc<dyn UserViewManager>,
    /// Per-user playback state (played flags, resume positions, favourites).
    pub user_data: Arc<dyn UserDataManager>,
    /// Playable media sources and stream selection for an item.
    pub media_sources: Arc<dyn MediaSourceManager>,
    /// Active client sessions and playback reporting.
    pub sessions: Arc<dyn SessionManager>,
    /// System information, restart/shutdown, and logs.
    pub system: Arc<dyn SystemManager>,
    /// The hosting application (URLs, capabilities, environment).
    pub app_host: Arc<dyn ServerApplicationHost>,
    /// Server configuration read/write.
    pub config: Arc<dyn ServerConfigurationManager>,
    /// Metadata/image refresh orchestration (queueing item refreshes).
    pub providers: Arc<dyn ProviderManager>,
    /// On-the-fly image resize/format conversion for image serving. `None` until
    /// the composition root wires a concrete processor (image routes then serve the
    /// stored original untransformed).
    pub image_processor: Option<Arc<dyn ferrofin_traits::drawing::ImageProcessor>>,
    /// Builds "instant mix" playlists from a seed song/album/artist/genre.
    pub music: Arc<dyn MusicManager>,
    /// Finds items similar to a seed and builds recommendation categories.
    pub similar_items: Arc<dyn SimilarItemsManager>,
    /// Ranked search-hint queries across the library.
    pub search: Arc<dyn SearchManager>,
    /// Builds the wire DTOs returned to clients from domain entities.
    pub dto: Arc<dyn DtoService>,
    /// Parses a request's credentials into an authorization context.
    pub auth_context: Arc<dyn AuthorizationContext>,
    /// Validates a request's credentials, rejecting unauthenticated ones.
    pub auth_service: Arc<dyn AuthService>,
    /// Drives the Quick Connect pairing flow.
    pub quick_connect: Arc<dyn QuickConnect>,
    /// Creates and mutates playlists and their shares/membership.
    pub playlists: Arc<dyn PlaylistManager>,
    /// Creates and mutates collections (box sets) and their membership.
    pub collections: Arc<dyn CollectionManager>,
    /// Computes a user's "Next Up" TV-episode queue.
    pub tv_series: Arc<dyn TvSeriesManager>,
    /// Searches/uploads/deletes an item's subtitles.
    pub subtitles: Arc<dyn SubtitleManager>,
    /// Serves/searches/uploads an audio item's lyrics.
    pub lyrics: Arc<dyn LyricManager>,
    /// Queries an item's media segments (intros/outros/etc.).
    pub media_segments: Arc<dyn MediaSegmentManager>,
    /// Serves trickplay (scrubbing-preview) playlists and tiles.
    pub trickplay: Arc<dyn TrickplayManager>,
    /// Registers client devices and their per-device options.
    pub devices: Arc<dyn DeviceManager>,
    /// Persists client-uploaded diagnostic documents.
    pub client_event_logger: Arc<dyn ClientEventLogger>,
    /// Lists, creates, and revokes long-lived server API keys.
    pub api_keys: Arc<dyn ApiKeyManager>,
    /// Culture/country/parental-rating reference data.
    pub localization: Arc<dyn LocalizationManager>,
    /// Per-user, per-client display preferences.
    pub display_preferences: Arc<dyn DisplayPreferencesManager>,
    /// Paged retrieval of server activity-log entries.
    pub activity: Arc<dyn ActivityManager>,
    /// Server-side filesystem browsing (Environment endpoints).
    pub file_system: Arc<dyn FileSystem>,
    /// Enumerates and runs the server's scheduled tasks.
    pub tasks: Arc<dyn TaskManager>,
    /// The dynamic-HLS + transcode-stream runtime (playlists, segments, the
    /// transcode branch of `/Videos|Audio/{id}/stream`). Defaults to the
    /// disabled stub; the composition root injects the ffmpeg-backed impl.
    pub hls: Arc<dyn HlsStreamManager>,
    /// Extracts embedded attachments (fonts/covers) for the
    /// `Videos/{id}/{source}/Attachments/{index}` route. Defaults to the
    /// disabled stub; the composition root injects the ffmpeg-backed impl.
    pub attachments: Arc<dyn AttachmentExtractor>,
    /// Converts subtitle tracks on the fly (charset-normalize + reformat) for the
    /// `Videos/{id}/{source}/Subtitles/{index}/{format}` + HLS-playlist routes.
    /// Defaults to the disabled stub; the composition root injects the
    /// ffmpeg-backed `SubtitleEncoderImpl`.
    pub subtitle_encoder: Arc<dyn SubtitleEncoder>,
    /// The encoders the probed ffmpeg has, which the playback negotiation
    /// asks before offering an audio transcode (`ITranscoderSupport`).
    /// Defaults to none, a server without ffmpeg; the composition root
    /// injects the probed set.
    pub encoder_support: Arc<dyn ferrofin_traits::media_encoding::EncoderSupport>,
    /// The on-disk virtual-folder (library-structure) admin surface backing
    /// `/Library/VirtualFolders*` and `/Library/PhysicalPaths`. Defaults to the
    /// disabled stub (empty reads, rejected writes); the composition root injects
    /// the filesystem-backed `FerrofinVirtualFolderManager` rooted at
    /// `DefaultUserViewsPath` via [`AppState::with_virtual_folders`].
    pub virtual_folders: Arc<dyn VirtualFolderManager>,

    /// The filesystem-change monitor backing the external-source change-report
    /// webhooks (`/Library/Movies/*`, `/Library/Series/*`,
    /// `/Library/Media/Updated`). Defaults to the no-op monitor (change reports
    /// are validated and logged, succeed, and touch no filesystem); the
    /// composition root injects the watcher-backed `FerrofinLibraryMonitor` via
    /// [`AppState::with_library_monitor`].
    pub library_monitor: Arc<dyn LibraryMonitor>,
    /// The dependency checks behind `/health` and `/health/ready`. Empty by
    /// default (both always healthy); the composition root injects the
    /// database check via [`AppState::with_health_checkers`].
    pub health_checkers: Vec<Arc<dyn ferrofin_health::HealthChecker>>,
    /// The Intro Skipper's per-season analyzer actions
    /// (`/Intros/AnalyzerActions/*`). Defaults to a process-local store; the
    /// composition root injects the database-backed one via
    /// [`AppState::with_intro_skipper_store`].
    pub intro_skipper: Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperStore>,
    /// The Intro Skipper's analysis runtime (season rescans, the analysis queue,
    /// the detection cache). Defaults to a detached handle; the composition
    /// root injects the extension's via
    /// [`AppState::with_intro_skipper_analysis`].
    pub intro_skipper_analysis: Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperAnalysis>,

    /// The Tier-1 (compile-time) plugin manager backing `/Plugins/*`,
    /// `/Packages/*` and `/Repositories`. Defaults to the disabled stub (no
    /// plugins, no repositories, mutators rejected); the composition root injects
    /// the registry-backed `FerrofinPluginManager` via [`AppState::with_plugins`].
    pub plugins: Arc<dyn PluginManager>,

    /// The Ferrofin bootstrap settings behind `GET /Ferrofin/Settings`, the
    /// Ferrofin plugin's settings page. Defaults to the disabled stub (every
    /// call `404`s); the composition root injects the real manager via
    /// [`AppState::with_server_settings`].
    pub server_settings: Arc<dyn ServerSettingsManager>,

    /// Synchronized group playback (`/SyncPlay/*`). `None` until the composition
    /// root wires a manager via [`AppState::with_sync_play`]; the SyncPlay routes
    /// return `501` while unset.
    pub sync_play: Option<Arc<dyn ferrofin_traits::stubs::SyncPlayManager>>,

    /// The server→client WebSocket message bus (session-socket registry). `None`
    /// until the composition root wires it via [`AppState::with_session_bus`]; the
    /// session socket then registers/unregisters its sink here so SyncPlay (and
    /// future now-playing/remote-control pushes) can reach the client.
    pub session_bus: Option<Arc<dyn ferrofin_traits::session_bus::SessionMessageBus>>,

    /// Live TV (`/LiveTv/*`). `None` until the composition root wires the real
    /// manager via [`AppState::with_live_tv`]; while unset the Live TV routes
    /// report the disabled/empty state.
    pub live_tv: Option<Arc<dyn ferrofin_traits::stubs::LiveTvManager>>,

    /// The web-file transformation pipeline (the File Transformation
    /// extension). `None` until the composition root wires it via
    /// [`AppState::with_file_transformations`]; while unset a transformation
    /// registration is accepted and dropped (nothing serves transformable
    /// files without the composition root's web mount anyway).
    pub file_transformations: Option<Arc<dyn ferrofin_traits::plugins::FileTransformationService>>,
    /// Dispatches `/Plugins/{id}/web/…` requests into the owning runtime
    /// plugin. `None` (no WASM host wired) ⇒ those routes 404.
    pub plugin_routes: Option<Arc<dyn ferrofin_traits::plugins::PluginRequestHandler>>,

    /// The playback-decision metrics recorder (feeds the benchmark suite's
    /// playback metrics). `None` until the composition root wires it via
    /// [`AppState::with_playback_metrics`]; while unset decisions are simply
    /// not recorded (recording is observability, never load-bearing).
    pub playback_metrics: Option<Arc<dyn ferrofin_traits::metrics::PlaybackMetrics>>,

    /// The Merge Versions extension's bulk merge/split service backing the
    /// `/MergeVersions/*` routes. `None` until the composition root wires it
    /// via [`AppState::with_merge_versions`]; while unset those routes report
    /// the plugin unavailable (`404`, like a Jellyfin server without the
    /// plugin's controller).
    pub merge_versions: Option<Arc<dyn ferrofin_traits::merge_versions::MergeVersionsManager>>,

    /// The LDAP-Auth extension's service backing the `/Ldap/*` routes. `None`
    /// until the composition root wires it via [`AppState::with_ldap`]; while
    /// unset those routes report the plugin unavailable (`404`, like a
    /// Jellyfin server without the plugin's controller).
    pub ldap: Option<Arc<dyn ferrofin_traits::ldap::LdapManager>>,

    /// The SmartLists extension's service backing the `/Plugins/SmartLists`
    /// routes. `None` until the composition root wires it via
    /// [`AppState::with_smart_lists`]; while unset those routes answer `404`,
    /// like a Jellyfin server without the plugin's controller.
    pub smart_lists: Option<Arc<dyn ferrofin_traits::smart_lists_api::SmartListsApi>>,

    /// The JavaScript Injector extension's service backing the
    /// `/JavaScriptInjector/*` routes. `None` until the composition root wires
    /// it via [`AppState::with_javascript_injector`]; while unset those routes
    /// answer `404`, like a Jellyfin server without the plugin's controller.
    pub javascript_injector:
        Option<Arc<dyn ferrofin_traits::javascript_injector::JavaScriptInjectorManager>>,

    /// The Single Sign-On extension's service backing the `/sso` routes.
    /// `None` until the composition root wires it via [`AppState::with_sso`];
    /// while unset those routes answer `404`, as a server without the plugin.
    pub sso: Option<Arc<dyn ferrofin_traits::sso::SsoManager>>,

    /// The backup engine behind the `/Backup*` routes. `None` until the
    /// composition root wires it via [`AppState::with_backup`]; while unset
    /// those routes answer `500`.
    pub backup: Option<Arc<dyn ferrofin_traits::backup::BackupService>>,
}

/// How many [`FileSystem`] calls handlers may have on the blocking pool at once
/// (`AppState::blocking_file_system`). Well above the few a browse click or a
/// font takes, and well below the pool's 512. A candidate setting, recorded
/// with the owner on gl-26.
pub const MAX_BLOCKING_FILE_SYSTEM_CALLS: usize = 32;

/// The shared application state passed to every axum handler as
/// [`axum::extract::State`].
///
/// Cloning an [`AppState`] clones a single [`Arc`], so it is cheap to hand to
/// each route. Construct one with [`AppState::new`] (or [`AppState::from_inner`])
/// at the composition root.
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
    request_culture: Arc<crate::request_culture::RequestCultureOptions>,
    file_system_calls: Arc<tokio::sync::Semaphore>,
}

impl AppState {
    /// Wraps an already-assembled [`Inner`] set of managers.
    #[must_use]
    ///
    /// # Panics
    /// Panics if the built-in English request culture cannot be parsed.
    pub fn from_inner(inner: Inner) -> Self {
        let request_culture = crate::request_culture::RequestCultureOptions::new(
            "en-US",
            inner.localization.get_supported_ui_cultures(),
        )
        .expect("built-in request culture is valid");
        Self {
            inner: Arc::new(inner),
            request_culture: Arc::new(request_culture),
            file_system_calls: Arc::new(tokio::sync::Semaphore::new(
                MAX_BLOCKING_FILE_SYSTEM_CALLS,
            )),
        }
    }

    /// Runs `work` against the [`FileSystem`] on the blocking pool, the one way
    /// a handler reaches it, since every one of its calls blocks.
    ///
    /// A call on a hung network mount sleeps uninterruptibly and takes its
    /// thread with it, whatever becomes of the request: the pool's 512 threads
    /// would go one browse click or ASS playback at a time, and with them every
    /// `tokio::fs` read the server's direct play depends on. So at most
    /// [`MAX_BLOCKING_FILE_SYSTEM_CALLS`] run at once. Past that a request
    /// waits here, holding no thread, until a call returns or its client
    /// gives up. A hung call keeps its slot until the mount answers, so with
    /// every slot hung, every path behind this method waits, the local disk's
    /// too: the browser, the log routes and the fallback fonts stop and
    /// everything else goes on. `/Environment/Drives` and a body already
    /// streaming take no slot.
    ///
    /// # Errors
    /// [`ApiError`] when the call panicked.
    pub(crate) async fn blocking_file_system<R>(
        &self,
        work: impl FnOnce(&dyn FileSystem) -> R + Send + 'static,
    ) -> Result<R, ApiError>
    where
        R: Send + 'static,
    {
        let slot = Arc::clone(&self.file_system_calls)
            .acquire_owned()
            .await
            .map_err(|error| ServiceError::backend(format!("filesystem call: {error}")))?;
        let file_system = Arc::clone(&self.inner.file_system);
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            work(file_system.as_ref())
        })
        .await
        .map_err(|error| ServiceError::backend(format!("filesystem call: {error}")).into())
    }

    /// Snapshots Startup's request-localization culture and supported UI list.
    /// Later UICulture saves only affect UI localization, as in the source.
    ///
    /// # Errors
    /// Returns an error if the startup culture is invalid.
    pub fn with_request_culture(
        mut self,
        culture: &str,
    ) -> Result<Self, ferrofin_traits::error::ServiceError> {
        self.request_culture = Arc::new(
            crate::request_culture::RequestCultureOptions::new(
                culture,
                self.inner.localization.get_supported_ui_cultures(),
            )
            .map_err(|error| ferrofin_traits::error::ServiceError::backend(error.to_string()))?,
        );
        Ok(self)
    }

    pub(crate) fn request_culture(&self) -> Arc<crate::request_culture::RequestCultureOptions> {
        Arc::clone(&self.request_culture)
    }

    /// Builds an [`AppState`] from each manager trait object.
    ///
    /// The composition root passes the concrete `ferrofin-core` impls (as
    /// `Arc<dyn Trait>`); tests pass fakes. The argument order matches the field
    /// order of [`Inner`].
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        library: Arc<dyn LibraryManager>,
        users: Arc<dyn UserManager>,
        user_views: Arc<dyn UserViewManager>,
        user_data: Arc<dyn UserDataManager>,
        media_sources: Arc<dyn MediaSourceManager>,
        sessions: Arc<dyn SessionManager>,
        system: Arc<dyn SystemManager>,
        app_host: Arc<dyn ServerApplicationHost>,
        config: Arc<dyn ServerConfigurationManager>,
        providers: Arc<dyn ProviderManager>,
        music: Arc<dyn MusicManager>,
        similar_items: Arc<dyn SimilarItemsManager>,
        search: Arc<dyn SearchManager>,
        dto: Arc<dyn DtoService>,
        auth_context: Arc<dyn AuthorizationContext>,
        auth_service: Arc<dyn AuthService>,
        quick_connect: Arc<dyn QuickConnect>,
        playlists: Arc<dyn PlaylistManager>,
        collections: Arc<dyn CollectionManager>,
        tv_series: Arc<dyn TvSeriesManager>,
        subtitles: Arc<dyn SubtitleManager>,
        lyrics: Arc<dyn LyricManager>,
        media_segments: Arc<dyn MediaSegmentManager>,
        trickplay: Arc<dyn TrickplayManager>,
        devices: Arc<dyn DeviceManager>,
        client_event_logger: Arc<dyn ClientEventLogger>,
        api_keys: Arc<dyn ApiKeyManager>,
        localization: Arc<dyn LocalizationManager>,
        display_preferences: Arc<dyn DisplayPreferencesManager>,
        activity: Arc<dyn ActivityManager>,
        file_system: Arc<dyn FileSystem>,
        tasks: Arc<dyn TaskManager>,
    ) -> Self {
        Self::from_inner(Inner {
            configuration_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            configuration_validators: std::collections::HashMap::new(),
            committed_configuration_checks: Vec::new(),
            // Wired by the composition root via `with_network`.
            network: None,
            library,
            users,
            user_views,
            user_data,
            media_sources,
            sessions,
            system,
            app_host,
            config,
            providers,
            image_processor: None,
            sync_play: None,
            session_bus: None,
            live_tv: None,
            file_transformations: None,
            plugin_routes: None,
            playback_metrics: None,
            merge_versions: None,
            ldap: None,
            smart_lists: None,
            javascript_injector: None,
            sso: None,
            backup: None,
            music,
            similar_items,
            search,
            dto,
            auth_context,
            auth_service,
            quick_connect,
            playlists,
            collections,
            tv_series,
            subtitles,
            lyrics,
            media_segments,
            trickplay,
            devices,
            client_event_logger,
            api_keys,
            localization,
            display_preferences,
            activity,
            file_system,
            tasks,
            // Default to the disabled stubs; a host with a transcode runtime
            // overrides them via `with_media_encoding` at the composition root.
            hls: Arc::new(DisabledHlsStreamManager),
            attachments: Arc::new(ferrofin_traits::stubs::DisabledAttachmentExtractor),
            subtitle_encoder: Arc::new(DisabledSubtitleEncoder),
            encoder_support: Arc::new(ferrofin_traits::media_encoding::NoEncoders),
            // Default to the disabled virtual-folder store; the composition root
            // overrides it via `with_virtual_folders`.
            virtual_folders: Arc::new(DisabledVirtualFolderManager),
            // Default to the no-op library monitor; the composition root overrides
            // it via `with_library_monitor` once the filesystem watcher is wired.
            library_monitor: Arc::new(NoopLibraryMonitor),
            health_checkers: Vec::new(),
            intro_skipper: Arc::new(
                ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore::default(),
            ),
            intro_skipper_analysis: Arc::new(
                ferrofin_traits::intro_skipper::DetachedIntroSkipperAnalysis,
            ),
            // Default to the disabled plugin manager; the composition root injects
            // the registry-backed `FerrofinPluginManager` via `with_plugins`.
            plugins: Arc::new(DisabledPluginManager),
            // Default to the disabled settings manager; the composition root
            // injects the real one via `with_server_settings`.
            server_settings: Arc::new(DisabledServerSettings),
        })
    }

    /// Replaces the media-encoding seams (HLS/transcode runtime + attachment
    /// extractor) with concrete implementations.
    ///
    /// [`new`](Self::new) installs the disabled stubs so the many test
    /// constructors keep compiling; the composition root calls this to wire the
    /// ffmpeg-backed [`HlsStreamManager`] and [`AttachmentExtractor`] before the
    /// state is shared. Panics only if called after the state has been cloned
    /// (the inner `Arc` is still uniquely held here at construction time).
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_media_encoding(
        mut self,
        hls: Arc<dyn HlsStreamManager>,
        attachments: Arc<dyn AttachmentExtractor>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_media_encoding must be called before the state is shared");
        inner.hls = hls;
        inner.attachments = attachments;
        self
    }

    /// Replaces the subtitle encoder with a concrete implementation.
    ///
    /// [`new`](Self::new) installs the disabled stub (every conversion reports
    /// "subtitle conversion is not available") so the test constructors keep
    /// compiling; the composition root calls this to wire the ffmpeg-backed
    /// `SubtitleEncoderImpl` before the state is shared.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_subtitle_encoder(mut self, subtitle_encoder: Arc<dyn SubtitleEncoder>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_subtitle_encoder must be called before the state is shared");
        inner.subtitle_encoder = subtitle_encoder;
        self
    }

    /// Replaces the encoder set the playback negotiation reads with the
    /// probed ffmpeg's ([`new`](Self::new) installs none).
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_encoder_support(
        mut self,
        encoder_support: Arc<dyn ferrofin_traits::media_encoding::EncoderSupport>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_encoder_support must be called before the state is shared");
        inner.encoder_support = encoder_support;
        self
    }

    /// Replaces the virtual-folder store with a concrete implementation.
    ///
    /// [`new`](Self::new) installs the disabled stub (empty reads, rejected
    /// writes) so the many test constructors keep compiling; the composition root
    /// calls this to wire the filesystem-backed
    /// `FerrofinVirtualFolderManager` (rooted at `DefaultUserViewsPath`) before the
    /// state is shared.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_virtual_folders(mut self, virtual_folders: Arc<dyn VirtualFolderManager>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_virtual_folders must be called before the state is shared");
        inner.virtual_folders = virtual_folders;
        self
    }

    /// Replaces the Intro Skipper's analyzer-action store with the
    /// database-backed one ([`new`](Self::new) installs a process-local store
    /// so every test constructor keeps compiling).
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_intro_skipper_store(
        mut self,
        store: Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperStore>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_intro_skipper_store must be called before the state is shared");
        inner.intro_skipper = store;
        self
    }

    /// Replaces the Intro Skipper's analysis runtime with the extension's.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_intro_skipper_analysis(
        mut self,
        analysis: Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperAnalysis>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_intro_skipper_analysis must be called before the state is shared");
        inner.intro_skipper_analysis = analysis;
        self
    }

    /// Replaces the library monitor with a concrete implementation.
    ///
    /// [`new`](Self::new) installs the no-op monitor (change reports succeed and
    /// are logged, no filesystem is touched) so every test constructor keeps
    /// compiling; the composition root calls this to wire the watcher-backed
    /// `FerrofinLibraryMonitor` before the state is shared.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_library_monitor(mut self, library_monitor: Arc<dyn LibraryMonitor>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_library_monitor must be called before the state is shared");
        inner.library_monitor = library_monitor;
        self
    }

    /// Shares the named-configuration save lock with whoever else writes those
    /// files. Called once by the composition root.
    ///
    /// # Panics
    ///
    /// Panics if the state has already been shared.
    #[must_use]
    pub fn with_configuration_write_lock(mut self, lock: Arc<tokio::sync::Mutex<()>>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_configuration_write_lock must be called before the state is shared");
        inner.configuration_write_lock = lock;
        self
    }

    /// Replaces the dependency checks run by `/health` and `/health/ready`.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_health_checkers(
        mut self,
        checkers: Vec<Arc<dyn ferrofin_health::HealthChecker>>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_health_checkers must be called before the state is shared");
        inner.health_checkers = checkers;
        self
    }

    /// Replaces the plugin manager with a concrete implementation.
    ///
    /// [`new`](Self::new) installs the disabled stub (no plugins, no repositories,
    /// mutators rejected) so the many test constructors keep compiling; the
    /// composition root calls this to wire the registry-backed
    /// `FerrofinPluginManager` before the state is shared.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_plugins(mut self, plugins: Arc<dyn PluginManager>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_plugins must be called before the state is shared");
        inner.plugins = plugins;
        self
    }

    /// Replaces the default [`DisabledServerSettings`] with the composition
    /// root's server settings manager, which backs `GET /Ferrofin/Settings`.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned) — only valid to call
    /// at the composition root before the router is built.
    #[must_use]
    pub fn with_server_settings(mut self, server_settings: Arc<dyn ServerSettingsManager>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_server_settings must be called before the state is shared");
        inner.server_settings = server_settings;
        self
    }

    /// Wires the on-the-fly image processor used by the image-serving routes.
    ///
    /// [`new`](Self::new) leaves it `None` (image routes serve the stored original
    /// untransformed); the composition root calls this with the real
    /// `image`-crate-backed processor so `maxWidth`/`format`/… requests resize.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_image_processor(
        mut self,
        image_processor: Arc<dyn ferrofin_traits::drawing::ImageProcessor>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_image_processor must be called before the state is shared");
        inner.image_processor = Some(image_processor);
        self
    }

    /// Wires the SyncPlay manager backing the `/SyncPlay/*` routes.
    ///
    /// [`new`](Self::new) leaves it unset (those routes return `501`); the
    /// composition root calls this with the real group-coordinating manager.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_sync_play(
        mut self,
        sync_play: Arc<dyn ferrofin_traits::stubs::SyncPlayManager>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_sync_play must be called before the state is shared");
        inner.sync_play = Some(sync_play);
        self
    }

    /// Wires the real Live TV manager.
    ///
    /// [`new`](Self::new) leaves it unset (Live TV reports disabled/empty); the
    /// composition root calls this with the `ferrofin-livetv` implementation.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_live_tv(mut self, live_tv: Arc<dyn ferrofin_traits::stubs::LiveTvManager>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_live_tv must be called before the state is shared");
        inner.live_tv = Some(live_tv);
        self
    }

    /// Registers a named store's validation before the state is shared.
    ///
    /// # Panics
    ///
    /// Panics if the state has already been cloned.
    #[must_use]
    pub fn with_configuration_validator(
        mut self,
        key: &str,
        validator: Arc<dyn ferrofin_common::configuration::ValidatingConfiguration + Send + Sync>,
    ) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("with_configuration_validator must precede sharing")
            .configuration_validators
            .insert(key.to_ascii_lowercase(), validator);
        self
    }

    /// Adds a check run after every committed named save.
    ///
    /// # Panics
    ///
    /// Panics if the state has already been cloned.
    #[must_use]
    pub fn with_committed_configuration_check(
        mut self,
        check: Arc<dyn ferrofin_common::configuration::CommittedConfigurationCheck>,
    ) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("with_committed_configuration_check must precede sharing")
            .committed_configuration_checks
            .push(check);
        self
    }

    /// Wires the network policy so the local-network test and the remote-IP
    /// filter are the CONFIGURED ones rather than a private-range guess.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_network(
        mut self,
        network: Arc<std::sync::RwLock<ferrofin_networking::NetworkManager>>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_network must be called before the state is shared");
        inner.network = Some(network);
        self
    }

    /// The address of the client that actually made `parts`' request.
    ///
    /// The transport peer, unless `KnownProxies` is configured and the peer is
    /// one — then the `X-Forwarded-For` chain is walked (see
    /// [`ferrofin_networking::NetworkManager::client_address`]). Behind a
    /// reverse proxy this is the difference between every request looking like
    /// it came from the ingress and the policy seeing who is really calling.
    ///
    /// Falls back to loopback when there is no peer at all, exactly as C#
    /// `GetNormalizedRemoteIP` defaults it.
    ///
    /// A request that came through the IP gate already carries the answer
    /// (`ip_access::ResolvedClientAddress`), which saves walking the
    /// forwarded chain again for each check behind it.
    #[must_use]
    pub fn client_address(&self, parts: &axum::http::request::Parts) -> std::net::IpAddr {
        self.client_address_of(&parts.extensions, &parts.headers)
    }

    /// [`Self::client_address`] for a caller that holds a request's extensions
    /// and headers rather than its `Parts`.
    #[must_use]
    pub(crate) fn client_address_of(
        &self,
        extensions: &axum::http::Extensions,
        headers: &axum::http::HeaderMap,
    ) -> std::net::IpAddr {
        if let Some(resolved) = extensions.get::<crate::ip_access::ResolvedClientAddress>() {
            return resolved.0;
        }
        let peer = extensions
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), |ci| {
                normalize_ip(ci.0.ip())
            });
        self.client_address_for(peer, headers)
    }

    /// [`walk_forwarded_headers`](crate::forwarded_headers::walk_forwarded_headers)
    /// from `parts`' peer under the configured known proxies: the scheme and
    /// host `ForwardedHeadersMiddleware` gives the request. Nothing is
    /// forwarded without a network policy, as Jellyfin forwards nothing
    /// without known proxies, nor without a peer to start the walk from.
    #[must_use]
    pub fn forwarded_request(
        &self,
        parts: &axum::http::request::Parts,
    ) -> crate::forwarded_headers::ForwardedRequest {
        use crate::forwarded_headers::{ForwardedRequest, forwarded_through};
        match (
            self.inner.network.as_deref(),
            parts
                .extensions
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>(),
        ) {
            (Some(network), Some(axum::extract::ConnectInfo(peer))) => {
                forwarded_through(network, peer.ip(), &parts.headers)
            }
            _ => ForwardedRequest::default(),
        }
    }

    /// [`Self::client_address`] over an already-extracted peer and the request's
    /// headers, so the middleware (which holds a `Request`, not `Parts`) shares
    /// the one rule.
    #[must_use]
    pub fn client_address_for(
        &self,
        peer: std::net::IpAddr,
        headers: &axum::http::HeaderMap,
    ) -> std::net::IpAddr {
        crate::forwarded_headers::client_address_through(
            self.inner.network.as_deref(),
            peer,
            headers,
        )
    }

    /// Whether `ip` is on the local network.
    ///
    /// The configured answer (`NetworkManager::IsInLocalNetwork`, which
    /// intersects `LocalNetworkSubnets` and subtracts the `!`-prefixed
    /// exclusions) when the policy is wired; otherwise the private-range
    /// fallback, which is what the whole server used before.
    #[must_use]
    pub fn is_in_local_network(&self, ip: std::net::IpAddr) -> bool {
        match self.inner.network.as_ref() {
            Some(network) => network.read().map_or_else(
                |e| e.into_inner().is_in_local_network(ip),
                |n| n.is_in_local_network(ip),
            ),
            None => crate::handlers::system::is_in_local_network(ip),
        }
    }

    /// Whether a request from `ip` may be served at all — C#
    /// `NetworkManager.ShouldAllowServerAccess`, the `RemoteIPFilter` /
    /// `EnableRemoteAccess` gate. `Allow` when no policy is wired.
    #[must_use]
    pub fn remote_access_policy(
        &self,
        ip: std::net::IpAddr,
    ) -> ferrofin_networking::RemoteAccessPolicyResult {
        match self.inner.network.as_ref() {
            Some(network) => network.read().map_or_else(
                |e| e.into_inner().should_allow_server_access(ip),
                |n| n.should_allow_server_access(ip),
            ),
            None => ferrofin_networking::RemoteAccessPolicyResult::Allow,
        }
    }

    /// Re-reads the network configuration into the policy after an admin saves
    /// it, so a changed `LocalNetworkSubnets` / `RemoteIPFilter` takes effect
    /// without a restart (C# `NetworkManager` subscribes to the config event).
    ///
    /// `KnownProxies` host names are resolved first, on a blocking thread and
    /// outside the manager's lock: every request reads that lock, so a DNS
    /// lookup under it would stall them all.
    pub async fn update_network_settings(
        &self,
        config: &ferrofin_networking::NetworkConfiguration,
    ) {
        let Some(network) = self.inner.network.as_ref() else {
            return;
        };
        let resolver = network
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resolver();
        let owned = config.clone();
        let proxies = tokio::task::spawn_blocking(move || {
            ferrofin_networking::KnownProxies::resolve(&owned, resolver)
        })
        .await
        .unwrap_or_else(|error| {
            // The lookup thread panicked or was cancelled. Keep the saved
            // settings, with the addresses and subnets parsed and no host name
            // looked up: a lookup under the lock is what this avoids.
            tracing::warn!(%error, "KnownProxies host-name lookup failed; host names left unresolved");
            ferrofin_networking::KnownProxies::resolve(config, |_| None)
        });
        network
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update_settings_with_known_proxies(config, proxies);
    }

    /// Wires the web-file transformation pipeline (the File Transformation
    /// extension), shared with the static web mount so registrations made via
    /// `POST /FileTransformation/RegisterTransformation` apply to served files.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_file_transformations(
        mut self,
        service: Arc<dyn ferrofin_traits::plugins::FileTransformationService>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_file_transformations must be called before the state is shared");
        inner.file_transformations = Some(service);
        self
    }

    /// Injects the plugin-request dispatcher (the WASM host's URL space).
    ///
    /// # Panics
    /// If called after the state has been shared (composition-root only).
    #[must_use]
    pub fn with_plugin_request_handler(
        mut self,
        handler: Arc<dyn ferrofin_traits::plugins::PluginRequestHandler>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_plugin_request_handler must be called before the state is shared");
        inner.plugin_routes = Some(handler);
        self
    }

    /// Wires the session message bus the WebSocket handler registers sinks on.
    ///
    /// [`new`](Self::new) leaves it unset (server→client pushes are dropped); the
    /// composition root calls this with the concrete bus, shared with the SyncPlay
    /// manager so its commands reach connected sockets.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_session_bus(
        mut self,
        session_bus: Arc<dyn ferrofin_traits::session_bus::SessionMessageBus>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_session_bus must be called before the state is shared");
        inner.session_bus = Some(session_bus);
        self
    }

    /// Injects the playback-decision metrics recorder.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_playback_metrics(
        mut self,
        playback_metrics: Arc<dyn ferrofin_traits::metrics::PlaybackMetrics>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_playback_metrics must be called before the state is shared");
        inner.playback_metrics = Some(playback_metrics);
        self
    }

    /// Wires the Merge Versions extension's bulk merge/split service.
    ///
    /// [`new`](Self::new) leaves it unset (the `/MergeVersions/*` routes report
    /// the plugin unavailable); the composition root calls this with the
    /// `ferrofin-extensions` implementation.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_merge_versions(
        mut self,
        merge_versions: Arc<dyn ferrofin_traits::merge_versions::MergeVersionsManager>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_merge_versions must be called before the state is shared");
        inner.merge_versions = Some(merge_versions);
        self
    }

    /// Wires the LDAP-Auth extension's service behind the `/Ldap/*` routes.
    ///
    /// [`new`](Self::new) leaves it unset (the routes report the plugin
    /// unavailable); the composition root calls this with the
    /// `ferrofin-extensions` implementation.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_ldap(mut self, ldap: Arc<dyn ferrofin_traits::ldap::LdapManager>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_ldap must be called before the state is shared");
        inner.ldap = Some(ldap);
        self
    }

    /// Wires the SmartLists extension's service behind the
    /// `/Plugins/SmartLists` routes.
    ///
    /// [`new`](Self::new) leaves it unset (the routes answer `404`); the
    /// composition root calls this with the `ferrofin-extensions`
    /// implementation.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_smart_lists(
        mut self,
        smart_lists: Arc<dyn ferrofin_traits::smart_lists_api::SmartListsApi>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_smart_lists must be called before the state is shared");
        inner.smart_lists = Some(smart_lists);
        self
    }

    /// Wires the JavaScript Injector extension's service behind the
    /// `/JavaScriptInjector/*` routes.
    ///
    /// [`new`](Self::new) leaves it unset (the routes answer `404`); the
    /// composition root calls this with the `ferrofin-extensions`
    /// implementation.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_javascript_injector(
        mut self,
        javascript_injector: Arc<
            dyn ferrofin_traits::javascript_injector::JavaScriptInjectorManager,
        >,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_javascript_injector must be called before the state is shared");
        inner.javascript_injector = Some(javascript_injector);
        self
    }

    /// Wires the Single Sign-On extension's service behind the `/sso` routes.
    ///
    /// [`new`](Self::new) leaves it unset (the routes answer `404`); the
    /// composition root calls this with the `ferrofin-extensions`
    /// implementation.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_sso(mut self, sso: Arc<dyn ferrofin_traits::sso::SsoManager>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_sso must be called before the state is shared");
        inner.sso = Some(sso);
        self
    }

    /// Wires the backup engine behind the `/Backup*` routes.
    ///
    /// [`new`](Self::new) leaves it unset (the routes answer `500`); the
    /// composition root calls this with the `ferrofin-core` implementation.
    ///
    /// # Panics
    ///
    /// Panics if the inner state is already shared (cloned).
    #[must_use]
    pub fn with_backup(mut self, backup: Arc<dyn ferrofin_traits::backup::BackupService>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("with_backup must be called before the state is shared");
        inner.backup = Some(backup);
        self
    }

    /// The parsed-authorization context resolver.
    #[must_use]
    pub fn auth_context(&self) -> &Arc<dyn AuthorizationContext> {
        &self.inner.auth_context
    }

    /// The credential-validating authentication service.
    #[must_use]
    pub fn auth_service(&self) -> &Arc<dyn AuthService> {
        &self.inner.auth_service
    }
}

impl std::ops::Deref for AppState {
    type Target = Inner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
