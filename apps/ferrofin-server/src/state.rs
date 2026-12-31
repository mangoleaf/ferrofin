//! Composition root — assembles every concrete `ferrofin-core` manager into a
//! `ferrofin_api::AppState`.
//!
//! Port of the Autofac service-registration in `Jellyfin.Server`'s `Startup`
//! plus `CoreAppHost.RegisterServices`: it constructs the managers in strict
//! dependency order (leaf repositories first, then the services that consume
//! them, then the managers that consume those services) and injects them as the
//! `Arc<dyn Trait>` fields of [`AppState`].
//!
//! The construction order is the topological order of the manager dependency
//! DAG. This unit wires the 33 core managers
//! and then replaces the media-encoding seams (`hls` / `attachments`) — installed
//! as disabled stubs by [`AppState::new`] — with the real ffmpeg-backed transcode
//! pair via [`with_media_encoding`](AppState::with_media_encoding) (built by
//! [`build_media_encoding`]).

use std::sync::Arc;

use anyhow::Context as _;
use ferrofin_api::AppState;
use ferrofin_api::openapi::JELLYFIN_API_VERSION;
use ferrofin_core::application_host::HostNetworkInfo;
use ferrofin_core::system_manager::{LifecycleController, SystemHostFacts};
use ferrofin_core::{
    FerrofinActivityManager, FerrofinApiKeyManager, FerrofinAuthService,
    FerrofinAuthorizationContext, FerrofinChapterManager, FerrofinChapterRepository,
    FerrofinClientEventLogger, FerrofinCollectionManager, FerrofinDeviceManager,
    FerrofinDisplayPreferencesManager, FerrofinDtoService, FerrofinEventManager,
    FerrofinExternalDataManager, FerrofinFileSystem, FerrofinItemCountService,
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinKeyframeRepository,
    FerrofinLibraryManager, FerrofinLinkedChildrenService, FerrofinLyricManager,
    FerrofinMediaAttachmentRepository, FerrofinMediaSegmentManager, FerrofinMediaSourceManager,
    FerrofinMediaStreamRepository, FerrofinMusicManager, FerrofinNextUpService,
    FerrofinPathManager, FerrofinPeopleRepository, FerrofinPlaylistManager, FerrofinQuickConnect,
    FerrofinSearchManager, FerrofinServerApplicationHost, FerrofinServerConfigurationManager,
    FerrofinSessionManager, FerrofinSimilarItemsManager, FerrofinSubtitleManager,
    FerrofinSystemManager, FerrofinTaskManager, FerrofinTrickplayManager, FerrofinTvSeriesManager,
    FerrofinUserDataManager, FerrofinUserManager, FerrofinUserViewManager, ItemTypeLookup,
    LocalizationManager,
};
use ferrofin_db::Database;
use ferrofin_drawing::{ImageCrateEncoder, ImageProcessor};
use ferrofin_livetv::FerrofinLiveTvManager;
use ferrofin_mediaencoding::transcoding::TranscodeLimits;
use ferrofin_mediaencoding::{
    MediaEncoderConfig, MediaEncoderImpl, TokioTranscoder, TrickplayFrameExtractorImpl,
};
use ferrofin_providers::LocalProviderManager;
use ferrofin_traits::system::ServerApplicationPaths as _;

use crate::bootstrap::FfmpegPaths;
use crate::config::Config;
use crate::media_encoding::build_media_encoding;

/// Starts the task that reads the network interfaces again after the
/// operating system reports a network change ([`ferrofin_networking::network_change`]),
/// from `source`, the listener `build_app_state` opened as it built the
/// manager. Where it could not be opened the server goes on without it, as
/// with the setting off, and says so.
fn start_network_change_monitor(
    source: std::io::Result<ferrofin_networking::network_change::OsNetworkChanges>,
    network: &Arc<std::sync::RwLock<ferrofin_networking::NetworkManager>>,
) -> Option<tokio::task::JoinHandle<()>> {
    use ferrofin_networking::network_change;
    match source {
        Ok(source) => Some(tokio::spawn(tracing::Instrument::instrument(
            network_change::monitor(
                source,
                Arc::clone(network),
                network_change::NETWORK_CHANGE_DELAY,
            ),
            tracing::info_span!(
                parent: None,
                "network_change_monitor",
                task = "network_change_monitor",
                trigger = "startup"
            ),
        ))),
        Err(error) => {
            tracing::warn!(
                %error,
                "cannot listen for network changes: network interfaces are read again only \
                 when the network settings are saved or the server restarts"
            );
            None
        }
    }
}

/// Reads the saved network configuration, or the default when there is none.
///
/// The same `{config}/network.json` that
/// `GET/POST /System/Configuration/network` reads and writes — so what the
/// dashboard's policy settings feed the shared network manager. `AutoDiscovery`,
/// `BaseUrl` (`base_url::resolve`) and the ports (`listen::ports`) are sampled
/// for each server lifetime. Before the configuration manager has seeded that
/// file on an adopted install's first boot, Jellyfin's `{config}/network.xml`
/// is read instead, so the listeners bound before it bind what it will hold.
/// Missing or unreadable files use defaults; malformed JSON
/// also logs a warning that the remote-IP filter will not be enforced.
pub(crate) async fn load_network_configuration(
    paths: &impl ferrofin_traits::system::ServerApplicationPaths,
) -> ferrofin_networking::NetworkConfiguration {
    let config_dir = std::path::PathBuf::from(paths.configuration_directory_path());
    // The listeners bind before the boot moves an earlier release's file, and
    // the export never moves it.
    let path = ferrofin_core::named_configuration_files::readable(&config_dir, "network.json");
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        // As the seeding, which imports `network.xml` only while there is no
        // `network.json`.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return adopted_network_configuration(Some(&config_dir.join("network.xml"))).await;
        }
        Err(_) => return ferrofin_networking::NetworkConfiguration::default(),
    };
    match serde_json::from_slice(&bytes) {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                %err,
                "the saved network configuration could not be read; \
                 falling back to the defaults, so no remote-IP filter is enforced"
            );
            ferrofin_networking::NetworkConfiguration::default()
        }
    }
}

/// Jellyfin's `network.xml` at `path`, imported as the configuration
/// manager's seeding will import it, or the defaults when there is none or it
/// does not import.
async fn adopted_network_configuration(
    path: Option<&std::path::Path>,
) -> ferrofin_networking::NetworkConfiguration {
    let default = ferrofin_networking::NetworkConfiguration::default();
    let Some(path) = path else {
        return default;
    };
    let Ok(xml) = tokio::fs::read_to_string(path).await else {
        return default;
    };
    // Unlogged: the seeding imports the same file moments later and says
    // what it skipped or could not read.
    tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
        ferrofin_core::config_import::import_over(
            &default,
            &xml,
            "NetworkConfiguration",
            ferrofin_core::config_import::NETWORK_XML_DENY,
        )
    })
    .unwrap_or(default)
}

/// Marks a restart pending in `lifecycle` when a saved network configuration
/// resolves (`resolve`) to another value than `running`, the one this
/// lifetime serves with, and logs that the server needs a restart to
/// `change`. Every value the server samples from the network configuration
/// once per lifetime (the base URL, the ports) uses it. `on_save` is told,
/// for every network save, whether it resolves to another value.
pub(crate) fn network_restart_listener<T>(
    running: T,
    resolve: impl Fn(&ferrofin_networking::NetworkConfiguration) -> T + Send + Sync + 'static,
    change: &'static str,
    lifecycle: Arc<dyn LifecycleController>,
    on_save: impl Fn(bool) + Send + Sync + 'static,
) -> Arc<ferrofin_traits::configuration::ConfigurationListener>
where
    T: PartialEq + Send + Sync + 'static,
{
    Arc::new(move |update| {
        let ferrofin_traits::configuration::ConfigurationUpdate::Named { key, json } = update
        else {
            return;
        };
        if key != "network" {
            return;
        }
        // A document that does not parse boots as the defaults
        // (`load_network_configuration`), so it is compared as them.
        let saved = serde_json::from_str(json).unwrap_or_default();
        let changed = resolve(&saved) != running;
        on_save(changed);
        if !changed {
            return;
        }
        // A restart already pending, for this or any other reason, is not
        // announced again.
        let flagged = !lifecycle.has_pending_restart();
        lifecycle.mark_restart_required();
        if flagged {
            tracing::info!("the server needs a restart to {change}");
        }
    })
}

/// The plugin-analysis decode budget: a quarter of the visible cores.
fn num_cpus_for_analysis() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get() / 4)
}

// The product name lives in `ferrofin_core::application_host::PRODUCT_NAME`
// (the port of `ApplicationHost.ApplicationProductName`) so that
// `PublicSystemInfo.ProductName` and `GET /System/Ping` — which C# both source
// from `_appHost.Name` — cannot drift apart.

/// The package name reported in system info (`IStartupOptions.PackageName`).
const PACKAGE_NAME: &str = "ferrofin-server";

/// The OpenSubtitles plugin's settings before an admin saves them; the export
/// reads them too. `CredentialsInvalid` is the plugin's own: the provider sets
/// it when the API refuses the account, and clears it when a login check of
/// that account works; a save that leaves it out clears it too.
pub(crate) const OPENSUBTITLES_DEFAULT_CONFIG: &[u8] =
    br#"{"ApiKey":"","Username":"","Password":"","CredentialsInvalid":false}"#;

/// The assembled application state plus the handles the composition root still
/// needs after wiring (the concrete host, to flip its startup flag and drive
/// name refresh, and the lifecycle controller's restart flag).
pub struct WiredApp {
    /// Persisted identity shared by discovery and public system information.
    pub server_id: String,
    /// Snapshot of the persisted discovery setting for this server lifetime.
    pub discovery_enabled: bool,
    /// The fully-wired shared state handed to every axum handler.
    pub state: AppState,
    /// The concrete host — the composition root calls
    /// [`FerrofinServerApplicationHost::mark_core_startup_complete`] on it once
    /// the router is mounted, mirroring `CoreAppHost`'s post-startup flag.
    pub app_host: Arc<FerrofinServerApplicationHost>,
    /// The web-file transformation pipeline, shared with the static `/web`
    /// mount so registered transformations apply to the served files.
    pub file_transformations: Arc<dyn ferrofin_traits::plugins::FileTransformationService>,
    /// The lifecycle controller — after the server drains, the composition root
    /// asks it whether an API restart was requested and re-creates the host
    /// in-process (Jellyfin's `Program.Main` `do … while (_restartOnShutdown)`).
    pub lifecycle: Arc<FerrofinLifecycleController>,
    /// The host's background tasks (trigger scheduler, filesystem-event pump):
    /// aborted when the lifetime ends so they — and the manager graph they
    /// hold — do not outlive it (Jellyfin disposes its `CoreAppHost` per
    /// `StartServer` iteration).
    pub background: Vec<tokio::task::JoinHandle<()>>,
    /// The scheduled-task registry behind `state.tasks`: the composition root
    /// shuts it down when the lifetime ends, recording each run it cuts off as
    /// `Aborted` (Jellyfin disposes its `TaskManager` with the host).
    pub task_manager: FerrofinTaskManager,
    /// HTTPS for this lifetime, when the server listens with it
    /// (`ListenWithHttps`): the certificate the HTTPS listeners serve.
    pub https: Option<crate::tls::HttpsServing>,
    /// The base URL this lifetime mounts, redirects to and advertises
    /// (`base_url::resolve`); empty for none.
    pub base_url: String,
    /// The concrete configuration manager behind `state.config`, for the
    /// listeners the composition root registers once the boot checks have run.
    pub configuration: Arc<FerrofinServerConfigurationManager>,
}

/// How long one readiness checker may wait for the database before reporting
/// it unavailable: probes fail fast during an outage (M3).
const READINESS_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The process's lifecycle role (`HA-10`): the local half of
/// `FerrofinInstances.Role`. Readiness refuses anything but [`Self::Serving`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessRole {
    /// Booting: not ready to serve.
    Starting,
    /// Serving requests.
    Serving,
    /// A stop began: readiness fails while the drain finishes.
    Draining,
}

/// The concrete [`LifecycleController`] for the running server.
///
/// Port of the slice of `IHostApplicationLifetime` the system manager drives:
/// `stop(restart)` records whether a restart was requested (`ShouldRestart`)
/// and signals the axum graceful-shutdown handle; the `has_pending_restart` /
/// `is_shutting_down` flags mirror `IServerApplicationHost.HasPendingRestart` /
/// `ApplicationStopping.IsCancellationRequested`. Only a test `Fake` existed
/// before this unit.
pub struct FerrofinLifecycleController {
    /// Fires the axum `with_graceful_shutdown` future; taken on the first stop.
    shutdown: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// The lifecycle role, for the readiness check and `FerrofinInstances`.
    role: std::sync::atomic::AtomicU8,
    /// This pod's presence row on PostgreSQL (`FerrofinInstances`), mirrored
    /// with the local role; `None` on SQLite.
    presence: Option<Arc<ferrofin_cluster::presence::InstanceRegistry>>,
    /// Set once a stop or a signal began the drain (the server is winding down).
    shutting_down: std::sync::atomic::AtomicBool,
    /// Set when a change takes a restart to apply (`NotifyPendingRestart`): a
    /// plugin install or uninstall, a settings or networking save that needs
    /// one, a scheduled backup restore. A stop leaves it alone, as
    /// `ShutdownInternal` does.
    restart_pending: std::sync::atomic::AtomicBool,
    /// Set only by `stop(true)`: the drain in progress is an API restart, as
    /// opposed to a shutdown or a signal (which exit the process even when a
    /// plugin had flagged restart-required).
    restart_requested: std::sync::atomic::AtomicBool,
}

impl FerrofinLifecycleController {
    /// Builds the controller over the axum graceful-shutdown trigger.
    #[must_use]
    pub fn new(shutdown: tokio::sync::oneshot::Sender<()>) -> Self {
        Self {
            shutdown: tokio::sync::Mutex::new(Some(shutdown)),
            role: std::sync::atomic::AtomicU8::new(0),
            presence: None,
            shutting_down: std::sync::atomic::AtomicBool::new(false),
            restart_pending: std::sync::atomic::AtomicBool::new(false),
            restart_requested: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Attaches the pod presence registry so role changes also update
    /// `FerrofinInstances.Role` on PostgreSQL.
    #[must_use]
    pub fn with_presence(
        mut self,
        presence: Arc<ferrofin_cluster::presence::InstanceRegistry>,
    ) -> Self {
        self.presence = Some(presence);
        self
    }

    /// [`Self::with_presence`] with an optional registry.
    #[must_use]
    pub fn with_presence_opt(
        mut self,
        presence: Option<Arc<ferrofin_cluster::presence::InstanceRegistry>>,
    ) -> Self {
        self.presence = presence;
        self
    }

    /// The lifecycle role, for the readiness check.
    #[must_use]
    pub fn role(&self) -> ProcessRole {
        match self.role.load(std::sync::atomic::Ordering::SeqCst) {
            1 => ProcessRole::Serving,
            2 => ProcessRole::Draining,
            _ => ProcessRole::Starting,
        }
    }

    /// The router is up: the process is serving.
    pub fn set_serving(&self) {
        self.role.store(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(presence) = &self.presence {
            presence.set_role(ferrofin_cluster::presence::InstanceRole::Serving);
        }
    }

    /// A stop began: readiness fails while the drain finishes.
    pub fn mark_draining(&self) {
        self.role.store(2, std::sync::atomic::Ordering::SeqCst);
        if let Some(presence) = &self.presence {
            presence.set_role(ferrofin_cluster::presence::InstanceRole::Draining);
        }
    }

    /// Writes this pod's presence row with its current role (best effort).
    pub async fn write_presence(&self) {
        if let Some(presence) = &self.presence
            && let Err(error) = presence.register().await
        {
            tracing::warn!(%error, "could not write this pod's presence row");
        }
    }

    /// Removes this pod's presence row on a clean shutdown (best effort).
    pub async fn deregister_presence(&self) {
        if let Some(presence) = &self.presence
            && let Err(error) = presence.deregister().await
        {
            tracing::warn!(%error, "could not remove this pod's presence row");
        }
    }

    /// Whether the stop that drained the server was `POST /System/Restart` (or a
    /// scheduled backup restore) rather than a shutdown or a signal.
    #[must_use]
    pub fn restart_requested(&self) -> bool {
        self.restart_requested
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Marks the drain begun, whatever started it: `ApplicationStopping` is
    /// cancelled by a SIGTERM or SIGINT as by `StopApplication` (a stop has
    /// already set it).
    pub fn mark_shutting_down(&self) {
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.mark_draining();
    }
}

#[async_trait::async_trait]
impl LifecycleController for FerrofinLifecycleController {
    async fn stop(&self, restart: bool) -> Result<(), ferrofin_traits::error::ServiceError> {
        use std::sync::atomic::Ordering;
        self.restart_requested.store(restart, Ordering::SeqCst);
        self.shutting_down.store(true, Ordering::SeqCst);
        self.mark_draining();
        // Fire the graceful-shutdown trigger once; a second stop is a no-op.
        if let Some(tx) = self.shutdown.lock().await.take() {
            let _ = tx.send(());
        }
        Ok(())
    }

    fn has_pending_restart(&self) -> bool {
        self.restart_pending
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn mark_restart_required(&self) {
        self.restart_pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Adapts the [`VirtualFolderManager`](ferrofin_traits::library::VirtualFolderManager)
/// to the system manager's [`LibraryStorageProvider`] seam, so the storage page
/// reports each library folder's real disk usage.
struct VirtualFolderStorage(Arc<dyn ferrofin_traits::library::VirtualFolderManager>);

#[async_trait::async_trait]
impl ferrofin_core::system_manager::LibraryStorageProvider for VirtualFolderStorage {
    async fn libraries(&self) -> Vec<(uuid::Uuid, String, Vec<String>)> {
        // The snapshot, not `get_virtual_folders`: only the ids, names and
        // locations are reported, and the full listing re-reads every library.
        let mut libraries: Vec<_> = self
            .0
            .library_folders()
            .await
            .unwrap_or_default()
            .iter()
            // C# `SystemManager.GetSystemStorageInfo` filters
            // `.Where(e => !string.IsNullOrWhiteSpace(e.ItemId))` before parsing
            // the guid ("this should not be null but for some users it is"), so
            // a folder with no id is dropped rather than reported under
            // Guid.Empty.
            .filter_map(|vf| {
                let id = vf
                    .item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                let id = uuid::Uuid::parse_str(id).ok()?;
                Some((
                    id,
                    vf.name.clone().unwrap_or_default(),
                    vf.locations.clone(),
                ))
            })
            .collect();
        ferrofin_core::virtual_folder_manager::sort_locations_in_current_culture(
            libraries.iter_mut().map(|(_, _, locations)| locations),
        );
        libraries
    }
}

/// Assembles every concrete manager over `db` + `config` and returns the wired
/// [`AppState`].
///
/// The `ffmpeg` paths seed the (probe-only) media encoder; pass the discovered
/// paths, or [`FfmpegPaths`] pointing at bare `ffmpeg`/`ffprobe` when discovery
/// failed (playback then 500s until a working ffmpeg is configured). The
/// `shutdown` sender is handed to the [`FerrofinLifecycleController`] so a
/// `/System/Restart|Shutdown` request can trigger axum's graceful shutdown.
///
/// `fpcalc` is the intro skipper's fallback fingerprint backend, pre-probed by
/// the caller (`ferrofin_extensions::fingerprint::discover_fpcalc_async`)
/// alongside the ffmpeg capability reads. Probing it here instead cost 18 ms of
/// a 71 ms warm start, because it is a synchronous process spawn in the middle
/// of an otherwise CPU-bound wiring sequence. `None` means "no `fpcalc`" — the
/// same answer a failed probe gives.
///
/// Managers are constructed in dependency order: leaf repositories and the
/// `Database`-only services first, then the managers that consume them, then the
/// managers that consume *those*. The media-encoding seams are left as the
/// disabled stubs — the transcode pair is injected by a later unit.
///
/// # Errors
///
/// Returns an error if the configuration manager fails to load its persisted
/// `system.json`, or if refreshing the advertised server name fails.
// The composition root is one long linear wiring sequence: every manager is
// constructed exactly once, in dependency order, and handed to `AppState::new`.
// Splitting it would only scatter the topological order across helpers that each
// take (and re-thread) most of the same collaborators, so the single-function
// form is the clearest expression of the DAG.
#[allow(clippy::too_many_lines)]
pub async fn build_app_state(
    db: &Database,
    config: &Config,
    ffmpeg: &FfmpegPaths,
    fpcalc: Option<String>,
    shutdown: tokio::sync::oneshot::Sender<()>,
) -> anyhow::Result<WiredApp> {
    // ---- paths (concrete) -------------------------------------------------
    let paths = Arc::new(crate::bootstrap::application_paths(config));
    // The file actually opened (an adopted `jellyfin.db` may live elsewhere) —
    // what a backup archives and a restore writes.
    paths.set_database_path(config.database_path());

    // ---- configuration manager (loads persisted system.json) --------------
    let config_mgr = Arc::new(
        FerrofinServerConfigurationManager::load(Arc::clone(&paths))
            .await
            .context("failed to load server configuration")?,
    );
    if let Some(display) = ffmpeg.encoder_app_path_display.as_ref() {
        config_mgr
            .set_encoder_app_path_display(&display.to_string_lossy())
            .await
            .context("failed to persist resolved ffmpeg path")?;
    }
    let server_config = config_mgr.snapshot();
    // `GetSortName` reads `SortRemoveWords` / `SortRemoveCharacters` /
    // `SortReplaceCharacters` from the configuration on every call: install
    // them now and again on each save, before the boot repairs, the scans
    // and the request paths derive one. Two things ran earlier, in
    // `open_database`, on Jellyfin's defaults: the migrations (whose SQLite
    // sort functions are fixed on the defaults anyway), and the backfill of
    // the NULL `SortName`s rows from before the persistence service derived
    // them carry, which an item's next refresh re-derives on these rules.
    ferrofin_util::sort_name::install_sort_rules(sort_rules(&server_config));
    config_mgr.add_configuration_listener(Arc::new(|update| {
        if let ferrofin_traits::configuration::ConfigurationUpdate::Server(config) = update {
            ferrofin_util::sort_name::install_sort_rules(sort_rules(config));
        }
    }));
    let metadata_root = {
        let paths = Arc::clone(&paths);
        ferrofin_util::directory_path::DirectoryPath::live(move || {
            paths.internal_metadata_path().into()
        })
    };
    let cache_root = {
        let paths = Arc::clone(&paths);
        ferrofin_util::directory_path::DirectoryPath::live(move || paths.cache_path().into())
    };

    let server_id =
        load_server_id(&config.config_dir, std::path::Path::new(&paths.data_path())).await?;

    // ---- leaf: lookup + repositories (Database-only) ----------------------
    let item_type_lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
        Arc::new(ItemTypeLookup::new());
    // The per-database item-id derivation mode: Jellyfin 10.11.8 parity
    // (case-sensitive + data-dir-relative rewrite) for fresh and adopted
    // databases, grandfathered lowercase for pre-parity Ferrofin ones
    // (`FerrofinMeta.item_id_derivation`, seeded by migration 0009). Resolved
    // here because the people repository needs it for per-name person ids —
    // and, before the repositories, because the two root-folder ids they are
    // handed derive from it.
    let id_derivation = ferrofin_core::item_type_lookup::IdDerivation::from_meta(
        db.meta_get("item_id_derivation")
            .await
            .context("failed to read the item-id derivation mode")?
            .as_deref(),
        Some(paths.program_data_path()),
    );
    // `LibraryManager.CreateRootFolder()`: the `AggregateFolder` at
    // `{program data}/root` and the plug-in folders it owns. ONE-SHOT startup
    // work — the browse and count paths take the resolved ids as constants and
    // never re-probe, which is what keeps `/Library/MediaFolders` off the
    // writer connection.
    let aggregate_store = ferrofin_core::AggregateFolderStore::new(
        db.clone(),
        id_derivation.clone(),
        paths.root_folder_path(),
        paths.data_path(),
    );
    // Whether every start-time conversion below succeeded: one that fails
    // warns, runs again at the next start, and clears this, so the start is
    // not recorded for the export at the end (gl-1952).
    let mut converted = true;
    // One-shot, on a database's first boot: Jellyfin's timers and series
    // timers (`data/livetv/*.json`), which nothing else reads. Before the path
    // rebase below, which moves a completed recording's file onto this
    // server's directories as it moves the library's; before the DVR's start
    // arms the stored timers; and before the Live TV configuration import
    // further down marks the database as booted.
    match ferrofin_livetv::import_jellyfin_timers(
        db,
        &server_id,
        std::path::Path::new(&paths.data_path()),
    )
    .await
    {
        Ok(ferrofin_livetv::ImportedTimers {
            timers: 0,
            series_timers: 0,
            ..
        }) => {}
        Ok(ferrofin_livetv::ImportedTimers {
            timers,
            recordings,
            series_timers,
        }) => tracing::info!(
            timers,
            recordings,
            series_timers,
            "imported jellyfin's live tv timers"
        ),
        Err(err) => {
            converted = false;
            tracing::warn!(
                %err,
                "live tv timer import failed; it runs again at the next start"
            );
        }
    }
    // A database whose program-data directory moved (an adopted Debian
    // `/var/lib/jellyfin`, or a relocated data_dir) keeps its ids but stores
    // stale absolute paths for the library root and artwork. Before `ensure()`,
    // which re-paths the aggregate root: the repair reads the old directory
    // from the root rows.
    if let Some(rebased) = ferrofin_core::adoption_repairs::rebase_program_data_paths(
        db,
        &id_derivation,
        &ferrofin_core::adoption_repairs::ProgramDataDirs {
            root: paths.root_folder_path(),
            metadata: paths.internal_metadata_path(),
            data: paths.data_path(),
            config: paths.configuration_directory_path(),
        },
    )
    .await
    .context("failed to rebase paths under the previous program-data directory")?
    {
        tracing::info!(
            from = ?rebased.from,
            to = %paths.program_data_path(),
            rows = rebased.rows,
            "rewrote stored paths under a previous program-data directory"
        );
    }
    let root_folder_ids = aggregate_store
        .ensure()
        .await
        .context("failed to provision the aggregate root folder")?;
    // Adopted Jellyfin rows store the metadata/data directories as
    // `%MetadataPath%`/`%AppDataPath%`; every reader of item and image paths
    // expands them against this server's directories (`BaseItemRepository.Map`),
    // and the item save keeps a stored token the path it writes expands from.
    let virtual_paths =
        ferrofin_core::virtual_paths::VirtualPathExpander::from_paths(Arc::clone(&paths));
    // Live TV is built after the repository and must not be owned by it, so the
    // repository asks it for the files being recorded through this late slot.
    let active_recordings = ferrofin_core::ActiveRecordingSlot::default();
    // The `IsVisible` evaluator is built over the repository, so the query
    // scope (`AddUserToQuery`'s playlists and box-set gate) reaches it through
    // this late slot, filled once the evaluator exists.
    let scope_visibility = ferrofin_core::VisibilitySlot::default();
    // The user-view manager is built over the repository too, so the scope's
    // `GetUserViews` call (`AddUserToQuery` writes the user's views) reaches it
    // through this late slot.
    let scope_user_views = ferrofin_core::UserViewsSlot::default();
    let item_repository_impl = Arc::new(
        FerrofinItemRepository::new(db.clone(), Arc::clone(&item_type_lookup))
            .with_root_ids(root_folder_ids)
            .with_virtual_paths(virtual_paths.clone())
            .with_active_recordings(Arc::clone(&active_recordings))
            .with_visibility(Arc::clone(&scope_visibility))
            .with_user_views(Arc::clone(&scope_user_views)),
    );
    let item_repository: Arc<dyn ferrofin_traits::persistence::ItemRepository> =
        Arc::clone(&item_repository_impl) as _;
    let item_count_service: Arc<dyn ferrofin_traits::persistence::ItemCountService> = Arc::new(
        FerrofinItemCountService::new(db.clone())
            .with_root_ids(root_folder_ids)
            .with_visibility(Arc::clone(&scope_visibility))
            .with_user_views(Arc::clone(&scope_user_views))
            .with_virtual_paths(virtual_paths.clone()),
    );
    // Genre, music genre, studio and new artist rows take the ids Jellyfin
    // derives from their metadata paths (gl-1597, gl-1624); a pre-parity
    // database keeps its own.
    let by_name_identity = ferrofin_core::item_type_lookup::ByNameIdentity::new(
        &id_derivation,
        paths.genre_path(),
        paths.music_genre_path(),
        paths.studio_path(),
        paths.artists_path(),
    );
    let item_persistence_impl = Arc::new(
        FerrofinItemPersistenceService::new(db.clone())
            .with_virtual_paths(virtual_paths.clone())
            .with_by_name_identity(by_name_identity.clone()),
    );
    let item_persistence_service: Arc<dyn ferrofin_traits::persistence::ItemPersistenceService> =
        Arc::clone(&item_persistence_impl) as _;
    // One-shot (12.0 `RefreshCleanNamesAndValues`): move every stored
    // `CleanName`/`CleanValue` written under 10.11.8's rule to the 12.0 form
    // the query translator now computes, so by-name lookups of a punctuated
    // name resolve without waiting for a full rescan.
    match item_persistence_impl.repair_clean_values().await {
        Ok(0) => {}
        Ok(repaired) => {
            tracing::info!(
                repaired,
                "rewrote clean name/value columns to the 12.0 form"
            );
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "clean-value repair failed; punctuated by-name lookups may miss until the next boot retries it");
        }
    }
    // One-shot (12.0 `RefreshForcedSortNames`): a forced sort name now goes
    // through the full `GetSortName` cleaning, so recompute every stored one.
    match item_persistence_impl.repair_forced_sort_names().await {
        Ok(0) => {}
        Ok(repaired) => {
            tracing::info!(repaired, "recomputed sort names from forced sort names");
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "forced sort-name repair failed; items with a sort-title override may sort by the 10.11.8 key until the next boot retries it");
        }
    }
    // One-shot: sort keys earlier builds stored for non-Latin names were not
    // romanised; move them to upstream's (`ModifySortChunks` → `Transliterated`).
    match item_persistence_impl
        .repair_transliterated_sort_names()
        .await
    {
        Ok(0) => {}
        Ok(repaired) => {
            tracing::info!(repaired, "romanised the sort names of non-Latin titles");
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "sort-name transliteration repair failed; non-Latin titles may sort as written until the next boot retries it");
        }
    }
    // One-shot: earlier builds folded every combining mark out of a name's
    // `CleanName`/`CleanValue`/`SortName`, and kept the letters outside the
    // BMP in its clean values; move those keys to upstream's (gl-1908).
    match item_persistence_impl.repair_diacritic_folds().await {
        Ok(0) => {}
        Ok(repaired) => {
            tracing::info!(
                repaired,
                "re-derived name keys with Jellyfin's diacritic table"
            );
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "diacritic-fold repair failed; names with combining marks or characters outside the BMP may miss by-name lookups until the next boot retries it");
        }
    }
    // One-shot: box sets and playlists an older build created had no dates,
    // and a renamed playlist kept its old name's `CleanName`/`SortName`, so a
    // search for its new name missed it.
    match item_persistence_impl.repair_named_item_rows().await {
        Ok(0) => {}
        Ok(repaired) => {
            tracing::info!(
                repaired,
                "backfilled dates and re-derived names of created box sets and playlists"
            );
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "box set and playlist repair failed; a renamed playlist may not be found by its new name until the next boot retries it");
        }
    }
    // One-shot: the Playlists folder and the Collections library an older
    // build created were left without some of their dates, and an older
    // build filled the `DateModified` a refreshed folder has none of.
    match item_persistence_impl
        .repair_container_dates(&format!("{}/collections", paths.data_path()))
        .await
    {
        Ok(0) => {}
        Ok(repaired) => {
            tracing::info!(
                repaired,
                "repaired dates of the playlists folder and the collections library"
            );
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "container date repair failed; the playlists folder or the collections library stays undated until the next boot retries it");
        }
    }
    // One-shot: fold every localized `UserView` (id derived from its translated
    // name, the 10.11 rule) onto the name-independent id Jellyfin 12.0 derives
    // from the view type, moving children, ancestors and per-user settings.
    match ferrofin_core::user_view_repository::consolidate_localized_user_views(
        db,
        &id_derivation,
        std::path::Path::new(&paths.internal_metadata_path()),
    )
    .await
    {
        Ok(0) => {}
        Ok(dropped) => {
            tracing::info!(
                dropped,
                "consolidated localized user views onto their canonical ids"
            );
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "user view consolidation failed; localized views stay duplicated until the next boot");
        }
    }
    let people_repository_impl = Arc::new(
        FerrofinPeopleRepository::new(db.clone())
            .with_identity(id_derivation.clone(), paths.people_path())
            .with_virtual_paths(virtual_paths.clone()),
    );
    // One-shot: collapse pre-unification per-(name, type) person items onto
    // the deterministic per-name id (repointing favorites/images), so a
    // favorited person reads back from every credit surface.
    match people_repository_impl.unify_person_identities().await {
        Ok(0) => {}
        Ok(collapsed) => {
            tracing::info!(collapsed, "unified person identities onto per-name ids");
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "person identity unification failed; person favorites may not round-trip");
        }
    }
    // One-shot: rewrite `Person` rows missing their metadata `Path`, or
    // carrying the generic lower-cased sort key instead of the verbatim name
    // Jellyfin sorts people by. C# recomputes both on every save; Ferrofin's
    // person inserts are `INSERT OR IGNORE`, so without this a row written by
    // an older build stays wrong forever. (A keyless row's
    // `PresentationUniqueKey` was already written by `run_migrations`.)
    match people_repository_impl.repair_person_items().await {
        Ok(0) => {}
        Ok(repaired) => {
            tracing::info!(repaired, "repaired person metadata paths and sort keys");
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "person metadata repair failed; person sort order and Path may diverge until the next scan");
        }
    }
    let people_validation_repository = (*people_repository_impl).clone();
    let people_repository: Arc<dyn ferrofin_traits::persistence::PeopleRepository> =
        people_repository_impl;
    let media_stream_repository: Arc<dyn ferrofin_traits::persistence::MediaStreamRepository> =
        Arc::new(
            FerrofinMediaStreamRepository::new(db.clone())
                .with_virtual_paths(virtual_paths.clone()),
        );
    let media_attachment_repository: Arc<
        dyn ferrofin_traits::persistence::MediaAttachmentRepository,
    > = Arc::new(FerrofinMediaAttachmentRepository::new(db.clone()));
    let chapter_repository: Arc<dyn ferrofin_traits::persistence::ChapterRepository> =
        Arc::new(FerrofinChapterRepository::new(db.clone()));
    let keyframe_repository: Arc<dyn ferrofin_traits::persistence::KeyframeRepository> =
        Arc::new(FerrofinKeyframeRepository::new(db.clone()));
    // A reroute waits for a playlist entry edit, as the scan and deletion do.
    let linked_children_service: Arc<dyn ferrofin_traits::persistence::LinkedChildrenService> =
        Arc::new(
            FerrofinLinkedChildrenService::new(db.clone())
                .with_entry_edits(item_persistence_impl.playlist_entry_edits()),
        );
    let next_up_service: Arc<dyn ferrofin_traits::persistence::NextUpService> = Arc::new(
        FerrofinNextUpService::new(db.clone())
            .with_virtual_paths(virtual_paths.clone())
            .with_user_views(Arc::clone(&scope_user_views)),
    );

    let image_encoding_limit = parallel_image_encoding_limit(
        server_config.parallel_image_encoding_limit,
        ferrofin_db::database::usable_cores(),
    );
    // Upstream has a separate pool for frame extraction, shared by single
    // thumbnails and interval extraction (trickplay).
    let thumbnail_pool = Arc::new(tokio::sync::Semaphore::new(image_encoding_limit));

    // ---- standalone leaves (no manager deps) ------------------------------
    // The real `image`-crate encoder (resize + format-convert), not the no-op
    // `NullImageEncoder` — so `maxWidth`/`fillHeight`/`format` image requests are
    // honoured instead of serving the full-size original.
    // One encoder for the processor, trickplay and the scan's splashscreen
    // pass, which writes `{data}/splashscreen.png`.
    let image_encoder = Arc::new(
        ImageCrateEncoder::new()
            .with_data_path(paths.data_path())
            .with_limits(ferrofin_drawing::ImageLimits::from_settings(
                config.image_decode_max_megapixels,
                config.image_decode_max_memory_mb,
                config.image_resize_budget_mb,
            )),
    );
    let image_processor: Arc<dyn ferrofin_traits::drawing::ImageProcessor> = Arc::new(
        ImageProcessor::new(Arc::clone(&image_encoder) as _, cache_root.child("images"))
            .with_encoding_limit(image_encoding_limit),
    );
    // The shared TMDB client — the scan's automatic artwork, the remote-search
    // ("Identify") providers, and the remote-image ("Choose Image") methods all
    // use Jellyfin's built-in key.
    //
    // `config.provider_endpoints` is a test seam (never set from a file or the
    // environment): the end-to-end scan test points every provider a scan
    // reaches at its mock server. Unset, each client keeps its public host.
    let endpoints = &config.provider_endpoints;
    // Every provider limiter's timeout, longest wait and largest download, set
    // before any request of this lifetime, so a changed `config.toml` applies on
    // an in-process restart (the image limiters live for the whole process).
    ferrofin_providers::rate_limit::set_request_limits(
        ferrofin_providers::rate_limit::RequestLimits::from_settings(
            config.provider_timeout_seconds,
            config.provider_max_wait_seconds,
            config.image_download_max_mb,
        ),
    );
    let mut tmdb_client = ferrofin_providers::TmdbClient::new();
    if let Some(base) = endpoints.tmdb.as_deref() {
        tmdb_client = tmdb_client.with_base_url(base);
    }
    if let Some(root) = endpoints.tmdb_images.as_deref() {
        tmdb_client = tmdb_client.with_image_root(root);
    }
    let tmdb_client = Arc::new(tmdb_client);
    let metadata_library = metadata_root.child("library");
    // TheTVDB — a remote provider of series, seasons and episodes. Ships on
    // with the built-in project key (like TMDB); a user key/PIN override
    // enables their subscription tier. The plugin's `CacheDurationInHours`
    // (FERROFIN_TVDB_CACHE_HOURS, config `tvdb_cache_hours`; a bad value
    // warns and keeps the one-hour default) bounds its resolved-id caches;
    // FERROFIN_TVDB_TOKEN_DAYS (config `tvdb_token_days`, default the
    // plugin's 25) bounds how long its bearer token is reused.
    let the_tvdb = ferrofin_providers::TvdbClient::with_config(
        &config.tvdb_api_key,
        &config.tvdb_subscriber_pin,
    )
    .with_cache_duration(config.tvdb_cache_duration())
    .with_token_max_age(config.tvdb_token_max_age());
    let the_tvdb = Arc::new(match endpoints.tvdb.as_deref() {
        Some(base) => the_tvdb.with_base_url(base),
        None => the_tvdb,
    });
    // OMDb — IMDb-sourced text, the community rating and the Rotten Tomatoes
    // critic score TMDB has no data for. Uses Jellyfin's built-in key unless
    // FERROFIN_OMDB_KEY (config `omdb_api_key`) overrides it. Its responses
    // are cached for a day under `{cache}/omdb`, as Jellyfin caches them.
    let omdb_client = ferrofin_providers::OmdbClient::new(&config.omdb_api_key)
        .with_cache_dir(cache_root.child("omdb"));
    let omdb_client = Arc::new(match endpoints.omdb.as_deref() {
        Some(base) => omdb_client.with_base_url(base),
        None => omdb_client,
    });
    // MusicBrainz — the music authority (keyless; a mirror URL lifts the 1
    // req/sec limit). Shared by the scan's enrichment pass and the
    // MusicAlbum/MusicArtist "Identify" providers.
    let musicbrainz_client = Arc::new(ferrofin_providers::MusicBrainzClient::new(
        &config.musicbrainz_base_url,
        ferrofin_health::RELEASE_VERSION,
    ));
    // TheAudioDb — artist bio/genre + artist/album artwork by MusicBrainz id
    // (built-in free key). Shared by the scan, the "Choose Image" methods and
    // Identify. Its answers by id are kept for two days under
    // `{cache}/audiodb-artist` and `{cache}/audiodb-album`, as Jellyfin keeps
    // them.
    let audiodb_client = match endpoints.audiodb.as_deref() {
        Some(base) => ferrofin_providers::AudioDbClient::with_base_url(base),
        None => ferrofin_providers::AudioDbClient::new(),
    };
    let audiodb_client = Arc::new(audiodb_client.with_cache_dir(cache_root.clone()));
    // fanart.tv — logos/clear-art/disc/banners keyed off the Tmdb/Imdb/Tvdb/
    // MusicBrainz ids. Built-in key works keyless; FERROFIN_FANART_KEY adds a
    // personal client_key. Shared by the scan and the "Choose Image" methods.
    let fanart_client = ferrofin_providers::FanartClient::new(
        (!config.fanart_personal_api_key.is_empty())
            .then(|| config.fanart_personal_api_key.clone()),
    );
    let fanart_client = Arc::new(match endpoints.fanart.as_deref() {
        Some(base) => fanart_client.with_base_url(base),
        None => fanart_client,
    });
    // Studio logos from the artwork repository (name-matched, keyless). The repo
    // URL is overridable; empty falls back to the built-in emby-artwork tree.
    let studios_client = Arc::new(ferrofin_providers::StudiosClient::with_repo_url(
        &config.studios_repo_url,
    ));
    // Where the plugin manager keeps each plugin's state (`state.json`) and
    // `config.json`; the boot's plugin deletes and the LDAP-Auth import below
    // read the same directory.
    let plugin_state_dir = config.config_dir.join("plugins");
    // Tier-1b: runtime-installed WASM plugins from `{data_dir}/plugins/*.wasm`
    // (see docs/EXTENSIONS.md). Loading compiles components —
    // CPU-heavy, so it runs on the blocking pool. A load failure degrades to
    // "no WASM plugins", never a failed boot; per-file failures are logged
    // and skipped inside the loader.
    let wasm_host = {
        let wasm_settings = ferrofin_wasm::WasmSettings::resolve(
            config.wasm_call_timeout_secs,
            config.wasm_memory_limit_mb,
            config.wasm_event_queue_capacity,
            config.wasm_private_http_allow.as_deref(),
        )
        .with_call_grace_secs(config.wasm_call_grace_secs)
        .with_state_limit_mb(config.wasm_state_limit_mb)
        .with_image_download_mb(config.wasm_image_download_mb)
        .with_image_timeout_secs(config.wasm_image_timeout_secs)
        .with_write_content_mb(config.wasm_write_content_mb)
        .with_subtitle_extract_mb(config.wasm_subtitle_extract_mb)
        // A hand-dropped file must never run as a compiled-in plugin (on its
        // enabled flag, with its configuration): those ids are refused at
        // load, before any surface is wired. Extensions are reserved even
        // with `disable_extensions`, so the outcome never depends on it.
        // The id OpenSubtitles had before is reserved too: its directory
        // holds the account until the boot after the move removes it.
        .with_reserved_ids(
            [
                ferrofin_providers::opensubtitles::PLUGIN_ID,
                ferrofin_providers::opensubtitles::LEGACY_PLUGIN_ID,
            ]
            .into_iter()
            .chain(
                ferrofin_providers::builtin_plugins::ALL
                    .iter()
                    .map(|p| p.id),
            )
            .chain(
                ferrofin_extensions::builtin_extensions()
                    .iter()
                    .map(|extension| extension.id()),
            ),
        );
        let wasm_dir = config.data_dir.join("plugins");
        let plugin_state_dir = plugin_state_dir.clone();
        match tokio::task::spawn_blocking(move || {
            // `LoadAssemblies`: the files an uninstall could not delete go
            // first, and one that still cannot be deleted is not loaded.
            let undeletable = ferrofin_core::FerrofinPluginManager::delete_plugins_marked_deleted(
                &plugin_state_dir,
                &wasm_dir,
            );
            ferrofin_wasm::WasmPluginHost::load(
                &wasm_dir,
                &wasm_settings.with_skipped_files(undeletable),
            )
        })
        .await
        {
            Ok(Ok(host)) => host,
            Ok(Err(err)) => {
                tracing::warn!(%err, "wasm plugin host unavailable; continuing without it");
                ferrofin_wasm::WasmPluginHost::empty()
            }
            Err(join_err) => {
                tracing::warn!(%join_err, "wasm plugin load task panicked; continuing without it");
                ferrofin_wasm::WasmPluginHost::empty()
            }
        }
    };

    let file_system: Arc<dyn ferrofin_traits::filesystem::FileSystem> =
        Arc::new(FerrofinFileSystem::new());
    // Kept concrete alongside the trait handle: consumers subscribe on the
    // concrete bus (below, once the session manager exists) while publishers
    // take the `dyn EventManager` seam. Clones share one registry.
    let event_bus = FerrofinEventManager::new();
    let event_manager: Arc<dyn ferrofin_traits::events::EventManager> = Arc::new(event_bus.clone());
    let localization_impl = Arc::new(
        LocalizationManager::new(&server_config.metadata_country_code)
            .with_metadata_country_source({
                let config_mgr = Arc::clone(&config_mgr);
                move || config_mgr.snapshot_shared().metadata_country_code.clone()
            })
            .with_ui_culture_source({
                let config_mgr = Arc::clone(&config_mgr);
                move || config_mgr.snapshot_shared().ui_culture.clone()
            }),
    );
    let localization: Arc<dyn ferrofin_traits::localization::LocalizationManager> =
        localization_impl.clone();
    let built_in_search: Vec<Arc<dyn ferrofin_providers::RemoteSearchProvider>> = vec![
        Arc::new(ferrofin_providers::TmdbSearchProvider::new(
            Arc::clone(&tmdb_client),
            ferrofin_providers::TmdbKind::Movie,
        )),
        Arc::new(ferrofin_providers::TmdbSearchProvider::new(
            Arc::clone(&tmdb_client),
            ferrofin_providers::TmdbKind::Series,
        )),
        Arc::new(
            ferrofin_providers::TvdbSearchProvider::new(Arc::clone(&the_tvdb))
                .with_localization(Arc::clone(&localization)),
        ),
        Arc::new(ferrofin_providers::OmdbSearchProvider::new(
            Arc::clone(&omdb_client),
            ferrofin_providers::OmdbKind::Movie,
        )),
        Arc::new(ferrofin_providers::OmdbSearchProvider::new(
            Arc::clone(&omdb_client),
            ferrofin_providers::OmdbKind::Series,
        )),
        // Box sets identify against TMDB's collections, a separate endpoint.
        Arc::new(ferrofin_providers::TmdbBoxSetSearchProvider::new(
            Arc::clone(&tmdb_client),
        )),
        // Trailers: OMDb's `IRemoteMetadataProvider<Trailer, TrailerInfo>`.
        Arc::new(ferrofin_providers::OmdbSearchProvider::for_trailers(
            Arc::clone(&omdb_client),
        )),
        // People identify against TMDB's person search.
        Arc::new(ferrofin_providers::TmdbPersonSearchProvider::new(
            Arc::clone(&tmdb_client),
        )),
        // Albums/artists identify against MusicBrainz and TheAudioDb, which,
        // as in Jellyfin, finds artists only (its album search is empty).
        Arc::new(ferrofin_providers::MusicBrainzAlbumSearchProvider::new(
            Arc::clone(&musicbrainz_client),
        )),
        Arc::new(ferrofin_providers::MusicBrainzArtistSearchProvider::new(
            Arc::clone(&musicbrainz_client),
        )),
        Arc::new(ferrofin_providers::AudioDbSearchProvider::new(
            ferrofin_model::data::BaseItemKind::MusicAlbum,
            Arc::clone(&audiodb_client),
        )),
        Arc::new(ferrofin_providers::AudioDbSearchProvider::new(
            ferrofin_model::data::BaseItemKind::MusicArtist,
            Arc::clone(&audiodb_client),
        )),
    ];
    // Plugins first, which decides a full tie, as for a refresh's providers.
    let search_providers = wasm_host
        .remote_search_providers()
        .into_iter()
        .chain(built_in_search)
        .collect();
    let item_visibility = Arc::new(
        ferrofin_core::item_visibility::ItemVisibility::new(
            db.clone(),
            Arc::clone(&item_repository),
            Arc::clone(&localization),
            ferrofin_traits::system::ServerApplicationPaths::data_path(paths.as_ref()),
        )
        .with_virtual_paths(virtual_paths.clone()),
    );
    // An owned video's parental score follows the ratings its owner gives it,
    // by the rule the scan, a refresh and a metadata edit store it by.
    item_persistence_impl.set_rating_scorer(Arc::clone(&item_visibility) as _);
    let path_manager: Arc<dyn ferrofin_traits::system::PathManager> =
        Arc::new(FerrofinPathManager::new(Arc::clone(&paths)));
    // The one boot repair that re-keys items: a Jellyfin 10.11 local version
    // or stacked part takes the shape 12.x's scanner stores, so the first
    // scan moves nothing; then the local versions 12.x re-creates are handed
    // back to that scan to probe and name afresh. It needs the id
    // derivation, the folders named after an item and the scorer that
    // scores the ratings a primary copies to its versions, so it runs here
    // rather than with the others in `open_database`; nothing has scanned
    // yet.
    let metadata_library_now = metadata_library.resolve();
    ferrofin_core::adoption_repairs::run_rehome_local_versions(
        db,
        &id_derivation,
        &virtual_paths,
        Some(metadata_library_now.as_path()),
        Some(path_manager.as_ref()),
        item_persistence_service.as_ref(),
    )
    .await
    .context("failed to re-home local alternate versions")?;
    // Likewise: a season with no folder an older Ferrofin scan keyed by a
    // synthetic path takes the id Jellyfin keys it by.
    converted &= ferrofin_core::adoption_repairs::run_rekey_virtual_seasons(
        db,
        &id_derivation,
        &virtual_paths,
        Some(metadata_library_now.as_path()),
        Some(path_manager.as_ref()),
    )
    .await
    .context("failed to re-key seasons with no folder")?;
    // …and a playlist an older Ferrofin created with no folder gets the one
    // Jellyfin's `CreatePlaylist` makes, and the id Jellyfin keys it by.
    converted &= ferrofin_core::adoption_repairs::run_rekey_pathless_playlists(
        db,
        &id_derivation,
        &format!("{}/playlists", paths.data_path()),
        &virtual_paths,
        Some(metadata_library_now.as_path()),
        Some(path_manager.as_ref()),
    )
    .await
    .context("failed to give playlists their folders")?;
    // Every boot (gl-1597): genre, music genre and studio rows an earlier
    // version wrote under its own ids move to the ids Jellyfin derives, their
    // art folders with them. Rows the version beside this one in a rolling
    // update writes after this point move on the next boot.
    converted &= ferrofin_core::adoption_repairs::run_rekey_by_name_rows(
        db,
        by_name_identity.as_ref(),
        &virtual_paths,
        Some(metadata_library_now.as_path()),
        Some(path_manager.as_ref()),
    )
    .await;
    let client_event_logger: Arc<dyn ferrofin_traits::events::ClientEventLogger> =
        Arc::new(FerrofinClientEventLogger::new(
            Arc::clone(&paths) as Arc<dyn ferrofin_traits::system::ServerApplicationPaths>
        ));

    // ---- media encoder (probe-only; ffmpeg process seam) ------------------
    // Upstream's `SetFFmpegPath` reads the encoding thread count once, at
    // startup, for every probe and frame extraction: a saved change applies
    // from the next start.
    let encoding_options = crate::encoding_options::EncodingOptionsReader::new("media encoder")
        .read(config_mgr.as_ref())
        .await;
    let media_encoder: Arc<dyn ferrofin_traits::media_encoding::MediaEncoder> = Arc::new(
        MediaEncoderImpl::new(
            Arc::new(TokioTranscoder::new()),
            ffmpeg.ffmpeg.to_string_lossy().into_owned(),
            ffmpeg.ffprobe.to_string_lossy().into_owned(),
            MediaEncoderConfig {
                // Jellyfin's `FFmpeg:analyzeduration` / `FFmpeg:probesize`
                // (`200M` / `1G` unless configured), which every probe passes;
                // without them ffprobe falls back to its own 5 s / 5 MB and
                // can miss late streams.
                analyze_duration: Some(config.ffmpeg_analyze_duration.to_string()),
                probe_size: Some(config.ffmpeg_probe_size.to_string()),
                // `GetNumberOfThreads(null, options, null)`; it reads no
                // capability, only the usable cores, as the planner's does.
                threads: ferrofin_mediaencoding::EncodingHelper::new(
                    ferrofin_mediaencoding::NoOptionalEncoders,
                )
                .number_of_threads(None, &encoding_options),
                // Frame extraction (chapter images) writes here, never next to
                // the media file — media mounts are commonly read-only. The
                // path comes from `ServerApplicationPaths` so the chapter-image
                // task's pre-flight probes the same directory this writes to.
                temp_dir: cache_root.child("temp"),
                ffmpeg_version: ffmpeg.capabilities.ffmpeg_version(),
                img_extract_perf_tradeoff: config.ffmpeg_img_extract_perf_tradeoff,
            },
        )
        .with_image_encoding_pool(Arc::clone(&thumbnail_pool))
        // Frame extraction tone-maps an HDR source with the filters it has.
        .with_capabilities(Arc::new(ffmpeg.capabilities.clone()))
        // A local video probe reads its first frame for HDR10+ when ffprobe can.
        .with_first_video_frame_probe(ffmpeg.capabilities.prober_supports_first_video_frame())
        .with_localization(Arc::clone(&localization))
        .with_chapter_image_resolution({
            let config_mgr = Arc::clone(&config_mgr);
            move || config_mgr.snapshot_shared().chapter_image_resolution
        })
        .with_image_extraction_timeout({
            let config_mgr = Arc::clone(&config_mgr);
            move || config_mgr.snapshot_shared().image_extraction_timeout_ms
        }),
    );

    // ---- config trait object (shared by many managers) --------------------
    let config_trait: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager> =
        Arc::clone(&config_mgr) as Arc<_>;

    // ---- managers over repositories/services ------------------------------
    // ONE auth cache shared by the authorization context (read-through) and the
    // user/device managers (invalidation on mutation) — the sharing is what
    // makes cached auth revocation-correct. See ferrofin_core::auth_cache.
    let auth_cache = Arc::new(ferrofin_core::auth_cache::AuthCache::new(
        config
            .auth_cache_ttl_secs
            .map_or(ferrofin_core::auth_cache::AUTH_CACHE_TTL, |secs| {
                std::time::Duration::from_secs(secs.into())
            }),
    ));
    let activity: Arc<dyn ferrofin_traits::activity::ActivityManager> =
        Arc::new(FerrofinActivityManager::new(db.clone()));
    // One manager supplies peer-aware advertisement and HTTP access policy.
    // Configuration saves update this same object through AppState.
    let network_config = load_network_configuration(paths.as_ref()).await;
    let discovery_enabled = network_config.auto_discovery;
    // `ApplicationHost.Init`: the ports and the certificate are read once per
    // lifetime. The HTTP listener resolved the same port before this.
    let ports = crate::listen::ports(config, &network_config);
    let https =
        crate::tls::HttpsServing::from_network_configuration(&network_config, ports.0, ports.1);
    let loaded_certificate_path = network_config.certificate_path.clone();
    // Read after the configuration manager has imported an adopted
    // `network.xml`, so an adopted install's prefix applies on its first boot.
    let base_url =
        crate::base_url::resolve(&config.base_url, config.base_url_from_env, &network_config);
    let started_network = network_config.clone();
    let network = Arc::new(std::sync::RwLock::new(
        ferrofin_networking::NetworkManager::live(
            network_config,
            Arc::new(ferrofin_networking::TracingLogger),
        ),
    ));
    // `DetectNetworkChange` subscribes as the manager is built (upstream's
    // `NetworkManager` constructor): a request reads the manager's snapshot,
    // so the listener opens now, and a change made during the rest of the
    // wiring waits in it for the monitor started last.
    let network_changes = config
        .detect_network_change
        .then(ferrofin_networking::network_change::os_source);

    let users_impl = Arc::new(
        FerrofinUserManager::new(db.clone())
            .with_network(Arc::clone(&network))
            .with_image_processor(Arc::clone(&image_processor))
            .with_server_id(server_id.clone())
            // Upstream `PostUserImage`: `{UserConfigurationDirectoryPath}/{Username}/`.
            .with_profile_image_dir(paths.user_configuration_directory_path())
            // Upstream `DefaultPasswordResetProvider`: PIN files in `ProgramDataPath`.
            .with_password_reset_dir(paths.program_data_path())
            .with_auth_cache(Arc::clone(&auth_cache))
            .with_login_backoff(config.login_backoff_settings())
            // A lockout is a dashboard Alert, not just a log line, and every
            // password change writes its entry (`UserPasswordChangedLogger`).
            .with_activity(Arc::clone(&activity))
            .with_localization(Arc::clone(&localization))
            // A rename or policy save is announced (`UserUpdated`).
            .with_events(Arc::clone(&event_manager))
            // Resolves each user's CastReceiverId against the configured
            // receivers — jellyfin-web shows no cast devices without one.
            .with_configuration(Arc::clone(&config_trait)),
    );
    // Kept concrete until the extensions exist: their authentication providers
    // join it late (`register_auth_providers`, below).
    let users: Arc<dyn ferrofin_traits::library::UserManager> = users_impl.clone();
    // Kept concrete until the session manager exists: the versions a
    // played-state change propagates to are announced through it (below).
    let user_data_impl = Arc::new(FerrofinUserDataManager::new(
        db.clone(),
        Arc::clone(&config_trait),
    ));
    let user_data: Arc<dyn ferrofin_traits::library::UserDataManager> = user_data_impl.clone();
    // The server's own writes beside the media (DVR recordings, subtitles,
    // lyrics, NFO and image saves, box-set and playlist folders) are
    // bracketed through this slot, so the library monitor does not rescan
    // them (`ReportFileSystemChangeBeginning`/`Complete`). The writers are
    // built before the monitor, which fills it once it exists, below.
    let self_writes = Arc::new(ferrofin_traits::library::SelfWriteSlot::default());
    let self_writes_guard: Arc<dyn ferrofin_traits::library::SelfWriteGuard> = self_writes.clone();
    // One claim worker for this pod: the shared scan queue and the Live TV
    // recording/tuner ownership both claim as this instance id. On SQLite
    // there is no cluster, so neither is attached.
    let claim_worker = if db.backend() == ferrofin_db::sql::Backend::Postgres {
        Some(Arc::new(ferrofin_core::ha_claims::ClaimWorker::new(
            db.clone(),
        )))
    } else {
        None
    };
    // Live TV. Built after `users` (EnabledUsers needs the user manager) and
    // kept concrete: the DTO service the channel/programme projections need is
    // built later — it consumes the media-source manager, which consumes this
    // manager — so `set_dto` closes that cycle below once the DTO service
    // exists (the C# equivalent is its `Lazy<ILiveTvManager>`).
    let live_tv_impl = Arc::new({
        let manager = FerrofinLiveTvManager::new(
            db.clone(),
            Arc::new(ferrofin_livetv::ReqwestFetcher::new()),
            server_id.clone(),
            // `{cache}/sd-countries.json` — `IApplicationPaths.CachePath` upstream.
            cache_root.clone(),
        )
        .with_users(Arc::clone(&users))
        .with_self_writes(Arc::clone(&self_writes_guard))
        // `XmlTvListingsProvider.GetLanguage`'s fallback, read live so a changed
        // setting applies to the next guide read.
        .with_metadata_language({
            let config_mgr = Arc::clone(&config_mgr);
            Arc::new(move || {
                config_mgr
                    .snapshot_shared()
                    .preferred_metadata_language
                    .clone()
            })
        })
        // `M3UTunerHost`'s `IsInLocalNetwork(uri.Host)`: the configured
        // policy, resolving tuner host names. The name is resolved with the
        // policy's lock released, so a slow resolver never holds up a
        // network-settings save or the request paths that read the policy.
        // Like upstream's `Dns.GetHostAddresses`, the lookup has no deadline
        // of its own beyond the resolver's; it runs on a blocking thread.
        .with_local_network({
            let network = Arc::clone(&network);
            Arc::new(move |host: &str| {
                let read = || {
                    network
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                };
                let lookup = read().host_lookup();
                lookup.addresses(host).is_some_and(|addresses| {
                    let policy = read();
                    addresses.iter().any(|a| policy.is_in_local_network(*a))
                })
            })
        })
        // ffmpeg, for the DVR's encoded recorder (the remux upstream falls
        // back to when a tuner is not a transport stream).
        .with_encoder(Arc::clone(&media_encoder))
        // A recording NFO's dates, in the `xbmcmetadata` options'
        // `ReleaseDateFormat`, as the NFO savers write theirs.
        .with_release_date_format({
            let nfo = Arc::new(ferrofin_providers::xbmc::config::NfoConfigurationFile::new(
                std::path::PathBuf::from(paths.configuration_directory_path())
                    .join("xbmcmetadata.json"),
            ));
            Arc::new(move |date| {
                ferrofin_providers::xbmc::dotnet_date::format_date_time(
                    date,
                    &nfo.current().release_date_format,
                )
                .unwrap_or_else(|| date.format("%Y-%m-%d").to_string())
            })
        })
        // Where a shared tuner stream buffers, where the DVR records, and where
        // the dashboard's Live TV options live (C# `GetTranscodePath()`,
        // `CommonApplicationPaths.DataPath`, the `livetv` named config).
        .with_paths(ferrofin_livetv::LiveTvPaths {
            transcode_dir: {
                let paths = Arc::clone(&paths);
                ferrofin_util::directory_path::DirectoryPath::live(move || {
                    paths.transcode_path().into()
                })
            },
            data_dir: std::path::PathBuf::from(paths.data_path()),
            options_file: std::path::PathBuf::from(paths.configuration_directory_path())
                .join("livetv.json"),
            metadata_dir: metadata_root.clone(),
        });
        // On PostgreSQL one pod owns a capture and its tuner (HA-07);
        // SQLite stays single-process.
        match &claim_worker {
            Some(worker) => {
                let ownership: Arc<dyn ferrofin_traits::stubs::RecordingOwnership> =
                    Arc::clone(worker) as _;
                manager.with_recording_ownership(ownership)
            }
            None => manager,
        }
    });
    let live_tv: Arc<dyn ferrofin_traits::stubs::LiveTvManager> = live_tv_impl.clone();
    // What image downloads may reach beyond the public internet (gl-1096):
    // the configuration's allow-list, and the configured tuners' hosts, read
    // when a private address needs them so that a tuner added later counts at
    // once. Weak, so this lifetime's manager goes on an in-process restart.
    ferrofin_providers::destination::set_image_destinations(
        ferrofin_providers::destination::ImageDestinations::new(
            config.image_private_allow_list(),
        )
        .with_tuner_hosts({
            let live_tv = Arc::downgrade(&live_tv);
            Arc::new(move || {
                let live_tv = live_tv.upgrade();
                Box::pin(async move {
                    let Some(live_tv) = live_tv else {
                        return Vec::new();
                    };
                    match live_tv.get_tuner_hosts().await {
                        Ok(tuners) => tuners.iter().filter_map(tuner_host).collect(),
                        Err(error) => {
                            tracing::debug!(%error, "tuner hosts unreadable; no tuner's host exempts an image download");
                            Vec::new()
                        }
                    }
                })
            })
        }),
    );
    let recording_source = Arc::downgrade(&live_tv);
    active_recordings
        .set(Arc::new(move || {
            let live_tv = recording_source.upgrade();
            Box::pin(async move {
                match live_tv {
                    Some(live_tv) => live_tv.active_recording_paths().await,
                    None => Ok(Vec::new()),
                }
            })
        }))
        .ok();
    let devices: Arc<dyn ferrofin_traits::devices::DeviceManager> =
        Arc::new(FerrofinDeviceManager::new(db.clone()).with_auth_cache(Arc::clone(&auth_cache)));
    let api_keys: Arc<dyn ferrofin_traits::security::ApiKeyManager> =
        Arc::new(FerrofinApiKeyManager::new(db.clone()).with_auth_cache(Arc::clone(&auth_cache)));
    let display_preferences: Arc<dyn ferrofin_traits::configuration::DisplayPreferencesManager> =
        Arc::new(FerrofinDisplayPreferencesManager::new(db.clone()));
    let search: Arc<dyn ferrofin_traits::library::SearchManager> = Arc::new(
        FerrofinSearchManager::new(Arc::clone(&item_repository), Arc::clone(&users))
            .with_image_processor(Arc::clone(&image_processor))
            .with_metadata_root(metadata_root.clone()),
    );
    // One VAAPI device probe for trickplay and playback, as upstream keeps one
    // set of device flags: each prober caches its own answers per render node.
    let vaapi_prober = Arc::new(crate::vaapi_probe::VaapiProber::new(
        ffmpeg.ffmpeg.clone(),
        ffmpeg.capabilities.clone(),
    ));
    // Kept concrete so the "Migrate Trickplay Image Location" task can call the
    // inherent `move_generated_library_trickplay_data` helper.
    let trickplay_impl = Arc::new(
        FerrofinTrickplayManager::new(
            db.clone(),
            Arc::clone(&path_manager),
            Arc::clone(&config_trait),
            Arc::clone(&item_repository),
            Arc::clone(&media_stream_repository),
            Arc::new(
                TrickplayFrameExtractorImpl::new(
                    Arc::new(TokioTranscoder::new()),
                    ffmpeg.ffmpeg.to_string_lossy().into_owned(),
                    ffmpeg.capabilities.ffmpeg_version(),
                )
                .with_image_encoding_pool(Arc::clone(&thumbnail_pool))
                .with_image_extraction_timeout({
                    let config_mgr = Arc::clone(&config_mgr);
                    move || config_mgr.snapshot_shared().image_extraction_timeout_ms
                })
                // Trickplay decodes a whole file to produce a handful of frames,
                // which is what a GPU is for and what makes a library-wide pass
                // take hours in software. Gated by the dashboard's trickplay
                // "hardware acceleration" switch, not the playback one.
                .with_hardware(
                    Arc::new(ffmpeg.capabilities.clone()),
                    Arc::clone(&config_trait),
                )
                // The VAAPI driver and Vulkan interop, as playback probes them.
                .with_device_capabilities(Arc::clone(&vaapi_prober) as _),
            ),
            Arc::clone(&image_encoder) as _,
        )
        .with_live_tv(&live_tv)
        .with_generation_concurrency(trickplay_concurrency(
            config.trickplay_concurrency,
            image_encoding_limit,
        )),
    );
    let trickplay: Arc<dyn ferrofin_traits::trickplay::TrickplayManager> = trickplay_impl.clone();
    // The first boot after upgrading records the trickplay settings the images
    // on disk are taken to match, so only a later change makes the Generate
    // Trickplay Images task check them.
    if let Err(err) = trickplay_impl.record_trickplay_settings_once().await {
        tracing::warn!(%err, "cannot read the trickplay settings of the last pass; the next Generate Trickplay Images run records them");
    }

    // ---- library + media-sources (consume repositories/services) ----------
    // The virtual-folder manager (shared with `with_virtual_folders` below) and
    // the filesystem scanner the library manager runs on `queue_library_scan`.
    // Kept concrete so the library monitor can take it as its `WatchRootsSource`
    // (the roots of every library with realtime monitoring enabled, and every
    // library's locations).
    // The playlists media folder lives at `{data}/playlists` (stored as
    // `PlaylistsFolder`; `ManualPlaylistsFolder` is only its
    // `GetClientTypeName()`). `aggregate_store.ensure()` above provisioned it;
    // the virtual-folder manager reports it among the root's physical
    // locations (`LibraryManager.CreateRootFolder` adds it as a virtual child
    // of the root, so `GET /Library/PhysicalPaths` lists it).
    let playlists_path = std::path::PathBuf::from(paths.data_path()).join("playlists");
    // The `UserRootFolder` provisioner (`GetUserRootFolder()`): the row
    // `Items/Root` resolves to and the parent of every library's
    // `CollectionFolder`. The playlists plugin folder is NOT its child —
    // `CreateRootFolder()` parents that to the `AggregateFolder`, which
    // `aggregate_store.ensure()` above already did. Built FIRST and shared by
    // every holder: the store memoizes its pass in an `Arc<OnceCell>` that
    // survives cloning, so the virtual-folder, user-view and library managers
    // settle the root together instead of each re-probing it per request.
    // No holder may call its `ensure()` before `rebase_program_data_paths`
    // above: the first pass resets a moved root's path, one of the anchors
    // that repair reads.
    let user_root_store = ferrofin_core::UserRootFolderStore::new(
        Arc::clone(&item_persistence_service),
        id_derivation.clone(),
        paths.default_user_views_path(),
    );
    let scan_progress = ferrofin_core::scan_progress::ScanProgressTracker::default();
    let virtual_folders_impl = Arc::new(
        ferrofin_core::FerrofinVirtualFolderManager::new(paths.default_user_views_path())
            .with_item_store(Arc::clone(&item_persistence_service))
            .with_items(Arc::clone(&item_repository))
            .with_physical_root(db.clone(), root_folder_ids.aggregate)
            .with_user_preferences(db.clone(), Arc::clone(&auth_cache))
            .with_id_derivation(id_derivation.clone())
            .with_playlists_path(playlists_path)
            .with_user_root(user_root_store.clone())
            .with_scan_progress(scan_progress.clone())
            .with_virtual_paths(virtual_paths.clone())
            .with_server_configuration(Arc::clone(&config_trait)),
    );
    let virtual_folders: Arc<dyn ferrofin_traits::library::VirtualFolderManager> =
        virtual_folders_impl.clone();
    trickplay_impl.attach_virtual_folders(Arc::clone(&virtual_folders));
    // A bare `CollectionFolder` an older build made for the Collections library
    // becomes the real library: before any scan, and before the sweep below
    // reads the libraries' locations.
    converted &= ferrofin_core::adoption_repairs::run_merge_legacy_collections_library(
        db,
        &virtual_folders_impl,
        &id_derivation,
        (&paths.data_path(), &paths.root_folder_path()),
        &virtual_paths,
    )
    .await;
    // Then a box set an older Ferrofin created with no folder gets the one
    // Jellyfin's `CreateCollectionAsync` makes in that library's folder, and
    // the id Jellyfin keys it by.
    converted &= ferrofin_core::adoption_repairs::run_rekey_pathless_box_sets(
        db,
        &id_derivation,
        (&paths.data_path(), &paths.root_folder_path()),
        &virtual_paths,
        Some(metadata_library_now.as_path()),
        Some(path_manager.as_ref()),
    )
    .await;
    // One-shot (Jellyfin 12.2 `20260915120000_MigrateRatingLevels`): recompute
    // every row's inherited parental-rating columns from its OWN
    // `OfficialRating` through `GetRatingScore`, so a rating string an older
    // build scored differently (or not at all) reads back under 12.2's tables.
    match item_persistence_impl
        .repair_rating_levels(localization.as_ref())
        .await
    {
        Ok(0) => {}
        Ok(repaired) => {
            tracing::info!(
                repaired,
                "recomputed parental rating levels from rating strings"
            );
        }
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "parental rating level repair failed; max-rating filters may misjudge until the next scan");
        }
    }
    // One-shot (Jellyfin 12.0 `RecomputeSeriesPresentationKey`): rekey every
    // series under 12.0's `Series.CreatePresentationUniqueKey` (name fallback,
    // ordered library folders) and re-point its seasons/episodes by `SeriesId`.
    // Reads `EnableAutomaticSeriesGrouping` and the preferred metadata language
    // off each library's options, then the server's.
    match virtual_folders.get_virtual_folders().await {
        Ok(folders) => match item_persistence_impl
            .repair_series_presentation_keys(&folders, &server_config.preferred_metadata_language)
            .await
        {
            Ok(0) => {}
            Ok(repaired) => {
                tracing::info!(repaired, "recomputed series presentation keys");
            }
            Err(err) => {
                converted = false;
                tracing::warn!(%err, "series presentation key repair failed; grouped series may list per library until the next scan");
            }
        },
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "could not list libraries; series presentation key repair skipped until the next boot");
        }
    }

    // Lyrics: sidecars for an audio item plus the remote providers. The
    // internal-metadata root is where an uploaded/downloaded lyric always
    // lands (Jellyfin's `TrySaveLyric`), and the virtual folders answer the
    // library's `SaveLyricsWithMedia` flag that decides whether the media
    // folder is a save target at all — so an upload works over a read-only
    // media mount.
    let mut lrclib = ferrofin_providers::LrcLibProvider::new();
    if let Some(endpoint) = &config.provider_endpoints.lrclib {
        lrclib = lrclib.with_base_url(endpoint);
    }
    let mut lyric_providers: Vec<Arc<dyn ferrofin_traits::stubs::LyricProvider>> =
        vec![Arc::new(lrclib)];
    lyric_providers.extend(wasm_host.lyric_providers());
    let lyrics: Arc<dyn ferrofin_traits::stubs::LyricManager> = Arc::new(
        FerrofinLyricManager::new()
            .with_self_writes(Arc::clone(&self_writes_guard))
            .with_items(Arc::clone(&item_repository))
            .with_provider_ids(Arc::clone(&item_persistence_service))
            .with_providers(lyric_providers)
            .with_metadata_path(metadata_root.clone())
            .with_virtual_folders(Arc::clone(&virtual_folders))
            .with_media_streams(Arc::clone(&media_stream_repository)),
    );
    // Built after the virtual-folder manager: the refresh path reads the
    // owning library's saved options through it (C# `BaseItemManager`). Two
    // more things read it: the remote-image ("Choose Image") language filter
    // resolves `LibraryOptions.PreferredMetadataLanguage` through it, and the
    // remote-search path resolves the library's metadata downloaders. Nothing
    // consumes `providers` before this point.
    let image_saver = Arc::new(
        ferrofin_providers::image_save::ImageFileSaver::new(
            Arc::clone(&item_repository),
            Arc::clone(&virtual_folders),
            Arc::clone(&config_trait),
            metadata_library.clone(),
        )
        .with_self_writes(Arc::clone(&self_writes_guard)),
    );
    let nfo_saver = Arc::new(
        ferrofin_providers::nfo_save::NfoSaver::new(
            Arc::clone(&item_repository),
            Arc::clone(&item_persistence_service),
            Arc::clone(&people_repository),
            Arc::clone(&media_stream_repository),
            Arc::clone(&virtual_folders),
            Arc::clone(&config_trait),
        )
        .with_users(Arc::clone(&users), Arc::clone(&user_data))
        .with_localization(Arc::clone(&localization))
        .with_self_writes(Arc::clone(&self_writes_guard)),
    );
    let nfo_listener: Arc<dyn ferrofin_traits::library::UserDataSaveListener> = nfo_saver.clone();
    // A box set's `collection.xml`: written by the metadata save, read by
    // the box set's refresh.
    let container_xml = Arc::new(
        ferrofin_providers::container_xml::ContainerXmlSaver::new(
            Arc::clone(&item_repository),
            Arc::clone(&item_persistence_service),
            Arc::clone(&people_repository),
            Arc::clone(&linked_children_service),
            Arc::clone(&virtual_folders),
            Arc::clone(&config_trait),
        )
        .with_self_writes(Arc::clone(&self_writes_guard)),
    );
    user_data_impl.set_save_listener(Arc::downgrade(&nfo_listener))?;
    // Held weakly by the repository and the count service: the evaluator owns
    // the repository. `set` fails only if already set, which nothing else does.
    let _ = scope_visibility.set(Arc::downgrade(&item_visibility));
    // The dynamic image providers an item refresh runs: a genre's, playlist's
    // or folder's generated Primary, and a user's view's collage.
    let generated_images: Arc<dyn ferrofin_traits::providers::GeneratedImageProvider> = Arc::new(
        ferrofin_core::dynamic_images::DynamicImageProviders::new(
            Arc::clone(&item_repository),
            Arc::clone(&item_persistence_service),
            Arc::clone(&image_processor),
            metadata_library.clone(),
        )
        .with_users(Arc::clone(&users)),
    );
    let providers: Arc<dyn ferrofin_traits::providers::ProviderManager> = Arc::new(
        LocalProviderManager::new(Vec::new())
            .with_image_saver(Arc::clone(&image_saver))
            .with_image_processor(Arc::clone(&image_processor))
            .with_nfo_saver(Arc::clone(&nfo_saver))
            .with_container_xml(Arc::clone(&container_xml))
            .with_image_store(
                Arc::clone(&item_persistence_service),
                metadata_library.clone(),
            )
            .with_remote_image_cache(
                cache_root.child("remote-images"),
                std::time::Duration::from_secs(config.image_negative_cache_ttl_secs),
            )
            .with_schedules_direct(live_tv_impl.schedules_direct_images())
            .with_remote_images(Arc::clone(&tmdb_client), Arc::clone(&item_repository))
            // A Chapter image's delete removes the file its chapter names.
            .with_chapters(Arc::clone(&chapter_repository))
            .with_remote_search_providers(search_providers)
            .with_dynamic_fetchers(wasm_host.provider_names())
            .with_dynamic_providers(wasm_host.metadata_providers())
            .with_studios(Arc::clone(&studios_client))
            // The other "Choose Image" providers: fanart.tv (movies/box sets/
            // music videos/series/seasons/artists/albums), TheAudioDb
            // (artists/albums) and OMDb's poster
            // (movies/trailers/episodes; shared API key by default).
            .with_fanart(Arc::clone(&fanart_client))
            .with_audiodb(Arc::clone(&audiodb_client))
            .with_omdb(Arc::clone(&omdb_client))
            // A path-less (virtual) season's refresh runs both season
            // providers, TheMovieDb's and TheTVDB's, in the library's order
            // (as the scan does), matches TheTVDB's translations against the
            // culture table, and saves the credits they answer with.
            .with_tvdb(Arc::clone(&the_tvdb))
            .with_localization(Arc::clone(&localization))
            .with_people(Arc::clone(&people_repository))
            // A box set's or playlist's refresh takes its members' rating.
            .with_linked_children(Arc::clone(&linked_children_service))
            // Every refresh stores the item's parental score by the rule the
            // scan and a metadata edit use (`BaseItem.OnMetadataChanged`).
            .with_rating_scorer(Arc::clone(&item_visibility) as _)
            // A genre's, music genre's or playlist's refresh redraws its
            // generated Primary, as the scan's closing pass draws it.
            .with_generated_images(Arc::clone(&generated_images))
            // The SERVER-WIDE per-item-type MetadataOptions. Identify's
            // provider ordering falls back to this array's
            // `MetadataFetcherOrder` for a kind whose library saved no
            // `TypeOptions` entry (C# `ProviderManager.cs:445`); without it an
            // admin's server-wide fetcher order is silently ignored. Read live
            // for the same reason the language defaults are.
            .with_metadata_options({
                let config_mgr = Arc::clone(&config_mgr);
                move || config_mgr.snapshot_shared().metadata_options.clone()
            })
            // A season's refresh reads its episodes (`Season.GetEpisodes`),
            // with the specials airing within it when the setting is on.
            .with_display_specials_within_seasons({
                let config_mgr = Arc::clone(&config_mgr);
                move || config_mgr.snapshot_shared().display_specials_within_seasons
            })
            // Enables the kind-filtered built-in external-id descriptors the
            // Identify dialog renders as id input fields.
            .with_item_types(item_type_lookup.as_ref())
            // The library-options gate for an on-demand refresh: without it a
            // `POST /Items/{id}/Refresh` ignores the library's metadata/image
            // fetcher checkboxes that the scan honours.
            .with_virtual_folders(Arc::clone(&virtual_folders))
            // `BaseItem.GetPreferredMetadataLanguage()`'s two off-row tiers,
            // which the remote-image language filter runs on. Read live rather
            // than snapshotted so changing the setting takes effect without a
            // restart.
            .with_metadata_language(Arc::clone(&virtual_folders), {
                let config_mgr = Arc::clone(&config_mgr);
                Arc::new(move || {
                    config_mgr
                        .snapshot_shared()
                        .preferred_metadata_language
                        .clone()
                })
            })
            // `SearchInfo.MetadataCountryCode`'s server-config fallback on the
            // remote-search ("Identify") path. Together with
            // `with_metadata_language` above this is the whole of C#
            // `GetRemoteSearchResults`' two `IsNullOrWhiteSpace` defaults
            // (`ProviderManager.cs:836-844`): an Identify search that sends no
            // language/country gets the server's configured pair, read live.
            .with_metadata_country({
                let config_mgr = Arc::clone(&config_mgr);
                Arc::new(move || config_mgr.snapshot_shared().metadata_country_code.clone())
            })
            // `GetRebasedPath` of the by-name kinds the item refresh moves
            // (`Genre`/`MusicGenre`/`Person`/`Studio`/`Year.RequiresRefresh`).
            .with_by_name_rebase({
                let paths = Arc::clone(&paths);
                move |kind, path: &str| {
                    ferrofin_core::item_type_lookup::rebased_by_name_path(
                        paths.as_ref(),
                        kind,
                        path,
                    )
                }
            }),
    );

    // The virtual-folder manager gives `/Items/Latest` each library's collection
    // type (C# `CollectionFolder.CollectionType`), which is why the user-view
    // manager is built after it.
    let user_views_impl = Arc::new(
        FerrofinUserViewManager::new(Arc::clone(&item_repository))
            .with_dashboard_configuration(Arc::clone(&config_trait), Arc::clone(&localization))
            .with_visibility(Arc::clone(&item_visibility))
            // The playlists folder it lists is `aggregate_store.ensure()`'s,
            // made once above, as `CreateRootFolder` makes it once per process.
            .with_item_store(Arc::clone(&item_persistence_service))
            // Settles the `UserRootFolder` row on the first read of the root
            // folders, memoized by the store.
            .with_user_root(user_root_store.clone())
            .with_metadata_path(metadata_root.clone())
            // A view's refresh draws its collage (`DynamicImageProvider`).
            .with_generated_images(Arc::clone(&generated_images))
            .with_id_derivation(id_derivation.clone())
            .with_virtual_folders(Arc::clone(&virtual_folders))
            // 12.2 lists a playlists/boxsets view only when the user can see
            // an item of its kind, which needs the user's own visibility rules.
            .with_users(Arc::clone(&users))
            .with_database(db.clone()),
    );
    let user_views: Arc<dyn ferrofin_traits::library::UserViewManager> =
        Arc::clone(&user_views_impl) as _;
    scope_user_views.bind(&user_views);

    // Close the Live TV <-> item-layer cycle: the guide refresh mirrors the
    // channel lineup into `BaseItems` (C# `GuideManager.GetChannel` ->
    // `LibraryManager.CreateItem`), parented to the Live TV `UserView` this
    // manager provisions, so a channel resolves through the ordinary item
    // routes and not just through `/LiveTv/Channels`.
    live_tv_impl.set_item_store(
        Arc::clone(&item_persistence_service),
        Arc::clone(&item_repository),
        Arc::clone(&user_views),
        Arc::clone(&item_visibility) as _,
        item_repository_impl,
    );
    // Channel logos and guide artwork are remote image rows: the refresh warms
    // their cache and tags a channel's logo for programme DTOs.
    live_tv_impl.set_images(Arc::clone(&providers), Arc::clone(&image_processor));
    // Similar items: the local weighted-overlap scorer always runs; the remote
    // providers below run only for a library that ticked them in its
    // "Similarity providers" list, in the admin's configured order.
    let listenbrainz_client = Arc::new(ferrofin_providers::ListenBrainzClient::new());
    let mut similar_providers: Vec<Arc<dyn ferrofin_traits::library::RemoteSimilarItemsProvider>> = vec![
        Arc::new(ferrofin_providers::TmdbSimilarProvider::new(
            Arc::clone(&tmdb_client),
            ferrofin_providers::TmdbKind::Movie,
        )),
        Arc::new(ferrofin_providers::TmdbSimilarProvider::new(
            Arc::clone(&tmdb_client),
            ferrofin_providers::TmdbKind::Series,
        )),
        Arc::new(ferrofin_providers::ListenBrainzSimilarArtistProvider::new(
            Arc::clone(&listenbrainz_client),
        )),
    ];
    similar_providers.extend(wasm_host.similar_providers());
    let similar_items: Arc<dyn ferrofin_traits::library::SimilarItemsManager> = Arc::new(
        FerrofinSimilarItemsManager::new(db.clone(), Arc::clone(&item_repository))
            .with_remote_providers(similar_providers, Arc::clone(&virtual_folders))
            // The cache root itself: the manager appends Jellyfin's own
            // `{provider}-similar-{type}/{id}.json` layout under it, so a
            // cache directory shared with a Jellyfin install stays valid.
            .with_cache_dir(cache_root.clone())
            // `EnableExternalContentInSuggestions` (Trailer/LiveTvProgram fold-in).
            .with_configuration(Arc::clone(&config_trait)),
    );
    // The by-name `Year` provisioner (`GetYear`): one row per production year
    // at `{metadata}/Year/{year}` with Jellyfin's normalized by-name id,
    // created on demand by the library manager when `/Years` resolves a year.
    // A scan creates none, as upstream's does not.
    let year_store = ferrofin_core::YearStore::new(
        Arc::clone(&item_persistence_service),
        id_derivation.clone(),
        paths.year_path(),
    );
    // The rest of the `CreateItemByName<T>` family (`GetGenre`/`GetMusicGenre`/
    // `GetStudio`/`GetArtist`): a by-name lookup upstream MATERIALIZES the row
    // at `{metadata}/<Kind>/{name}` rather than 404-ing. Shared by the scan's
    // post-pass (which backfills the `Path` of rows written without one) and
    // the library manager's on-demand `/MusicGenres/{name}` resolution.
    let by_name_store = ferrofin_core::by_name_store::ByNameStore::new(
        Arc::clone(&item_persistence_service),
        paths.genre_path(),
        paths.music_genre_path(),
        paths.studio_path(),
        paths.artists_path(),
    );
    // The instant mix resolves its seed genre NAMES through the same
    // provisioner: C# `GetInstantMixFromGenres` calls
    // `_libraryManager.GetMusicGenre(i).Id`, which creates the row. Without it
    // an unresolved name empties `GenreIds`, and an empty `GenreIds` is no
    // filter — the mix would answer with the whole audio library.
    let music: Arc<dyn ferrofin_traits::library::MusicManager> = Arc::new(
        FerrofinMusicManager::new(Arc::clone(&item_repository))
            .with_users(Arc::clone(&users))
            .with_by_name_store(by_name_store.clone())
            .with_visibility(Arc::clone(&item_visibility)),
    );
    // What a deleted item leaves on disk besides its media — its metadata
    // folders and extracted data — removed before its rows by the library
    // manager's delete and by every scan removal alike
    // (`LibraryManager.DeleteItem`). The extracted-data half is bound once
    // its managers exist, below.
    let item_data_cleanup = Arc::new(ferrofin_core::item_data_cleanup::ItemDataCleanup::new(
        Arc::clone(&paths),
    ));
    // The files Live TV is writing (`Video.IsActiveRecording`): the scan gives
    // each its item but does not probe it, and the notifier does not announce
    // it, until its capture ends.
    let recording_paths: Arc<dyn Fn() -> Vec<String> + Send + Sync> = {
        let live_tv = Arc::downgrade(&live_tv);
        Arc::new(move || {
            live_tv
                .upgrade()
                .map_or_default(|live_tv| live_tv.paths_being_recorded())
        })
    };
    let mut scanner = ferrofin_core::LibraryScanner::new(
        Arc::clone(&virtual_folders),
        Arc::clone(&file_system),
        Arc::clone(&item_persistence_service),
    )
    .with_metadata_savers(Arc::clone(&providers))
    .with_image_saver(image_saver)
    .with_self_writes(Arc::clone(&self_writes_guard))
    .with_recording_paths(Arc::clone(&recording_paths))
    .with_trickplay(Arc::clone(&trickplay), {
        let config_mgr = Arc::clone(&config_mgr);
        move || config_mgr.snapshot_shared().trickplay_options.scan_behavior
    })
    .with_id_derivation(id_derivation.clone())
    // Adopted image rows' `%MetadataPath%` tokens, for the scan's local image
    // validation (the same expansion every image reader applies).
    .with_virtual_paths(virtual_paths.clone())
    // An item moved to a new id (its kind changed) takes its folders along.
    .with_path_manager(Arc::clone(&path_manager))
    // A row the scan removes takes its metadata folders and extracted data,
    // and a video whose file changed loses its extracted data.
    .with_item_data_cleanup(Arc::clone(&item_data_cleanup))
    // Each library location is the `Folder` row Jellyfin keeps for it, under
    // the aggregate root, and what it holds hangs off it (owner decision D1).
    .with_root_folder(root_folder_ids.aggregate)
    .with_by_name_store(by_name_store.clone())
    // OfficialRating → numeric parental score on each scanned row (the
    // Parental Rating sort and max-rating filters read the numeric column).
    .with_localization(Arc::clone(&localization_impl))
    .with_rating_resolver(Arc::clone(&item_visibility))
    // `ServerConfiguration.PreferredMetadataLanguage`, the last fallback a
    // series' presentation key embeds (`Series.AddLibrariesToPresentationUniqueKey`).
    .with_default_metadata_language(server_config.preferred_metadata_language.clone())
    // Probe each media file during the scan (duration/size + per-stream codecs)
    // so the web client can pick direct play and the transcoder has stream info.
    .with_probe(
        Arc::clone(&media_encoder),
        Arc::clone(&media_stream_repository),
        Arc::clone(&chapter_repository),
    )
    // Embedded attachments (fonts, attached pictures) ride along with the probe,
    // as `FFProbeVideoInfo.SaveMediaAttachments` does.
    .with_attachments(Arc::clone(&media_attachment_repository))
    // TMDB metadata and remote artwork for movies and TV, using Jellyfin's
    // built-in key so posters/backdrops appear with no setup.
    .with_metadata(Arc::clone(&tmdb_client), metadata_library)
    // TheTVDB for series and episodes. Every enabled remote provider runs, in
    // the library's fetcher order, each answer filling what the ones before
    // it left (`ExecuteRemoteProviders`); the artwork follows the image order.
    .with_tvdb(Arc::clone(&the_tvdb))
    // fanart.tv artwork (logos/clear-art/disc/banners on top of TMDB's
    // poster/backdrop), keyed off the Tmdb/Imdb/Tvdb ids persisted during scan.
    // Built-in key works keyless; FERROFIN_FANART_KEY adds a personal client_key.
    .with_fanart(Arc::clone(&fanart_client))
    // OMDb: a remote provider of movies, series and episodes in the library's
    // fetcher order (plot/genres/cast/certificate/ratings, the Rotten
    // Tomatoes score, and a last-resort poster). Uses the built-in key by
    // default (FERROFIN_OMDB_KEY overrides it); gated by the library's
    // fetcher settings.
    .with_omdb(Arc::clone(&omdb_client))
    // Persist TMDB cast/crew credits fetched alongside the metadata.
    .with_people(Arc::clone(&people_repository))
    // Resolve MusicBrainz ids for music items in the post-scan enrichment pass
    // (the item repository lets it query the MusicAlbum/MusicArtist rows + tracks
    // it created). Keyless; a mirror URL lifts the 1 req/sec limit.
    .with_music(
        Arc::clone(&musicbrainz_client),
        Arc::clone(&item_repository),
    )
    // AudioDb artist bio/genre + artist/album artwork (by MusicBrainz id),
    // fetched in the post-scan music pass. Built-in free key.
    .with_audiodb(Arc::clone(&audiodb_client))
    // Studio thumbs from the artwork repository, downloaded post-scan for the
    // by-name Studio rows so the TV Networks / Studios tabs carry artwork.
    .with_studio_images(Arc::clone(&studios_client))
    // Compute each artwork's dimensions + blurhash during the scan (feeds the DTO's
    // Width/Height + ImageBlurHashes).
    .with_image_processor(Arc::clone(&image_processor))
    // Builds `{data}/splashscreen.png` in the post-scan splashscreen pass.
    .with_image_encoder(Arc::clone(&image_encoder) as _)
    // The SERVER-WIDE per-item-type MetadataOptions: the fetcher gate for a
    // kind a library saved no checkboxes for, and for an item in no library
    // (a by-name artist), as upstream's `IsMetadataFetcherEnabled` falls
    // back to them. Read live, once per scan.
    .with_metadata_options({
        let config_mgr = Arc::clone(&config_mgr);
        move || config_mgr.snapshot_shared().metadata_options.clone()
    })
    .with_dummy_chapter_duration({
        let config_mgr = Arc::clone(&config_mgr);
        move || config_mgr.snapshot_shared().dummy_chapter_duration
    })
    // "Display specials within seasons" decides a season's episodes when its
    // premiere date is derived from them. Read live, once per season refresh.
    .with_display_specials_within_seasons({
        let config_mgr = Arc::clone(&config_mgr);
        move || config_mgr.snapshot_shared().display_specials_within_seasons
    })
    // The metadata editor's folder content-type overrides, read once per plan
    // pass: a folder set to Movies or Shows resolves so from its next scan.
    .with_content_types({
        let config_mgr = Arc::clone(&config_mgr);
        move || config_mgr.snapshot_shared().content_types.clone()
    })
    // The saved `xbmcmetadata` options (ReleaseDateFormat, UserId) every NFO
    // sidecar is parsed with, re-read when the dashboard changes the file.
    .with_nfo_configuration({
        use ferrofin_traits::configuration::ServerConfigurationManager as _;
        let source = Arc::new(ferrofin_providers::xbmc::config::NfoConfigurationFile::new(
            std::path::PathBuf::from(
                config_mgr
                    .application_paths()
                    .configuration_directory_path(),
            )
            .join("xbmcmetadata.json"),
        ));
        move || source.current()
    })
    .with_metadata_locale({
        let config_mgr = Arc::clone(&config_mgr);
        move || {
            let config = config_mgr.snapshot_shared();
            (
                config.preferred_metadata_language.clone(),
                config.metadata_country_code.clone(),
            )
        }
    })
    .with_scan_fanout({
        let config_mgr = Arc::clone(&config_mgr);
        move || config_mgr.snapshot_shared().library_scan_fanout_concurrency
    })
    // The `metadata` named configuration's "Date added behavior for new
    // content" (Dashboard → Libraries → Display): whether a new item is
    // dated by its file's creation time or by the moment the scan finds it.
    // Read live, once per scan, from the document the dashboard saves.
    .with_metadata_configuration({
        let config_mgr = Arc::clone(&config_mgr);
        move || config_mgr.metadata_configuration()
    });
    scanner = scanner.with_statistics_after_items(config.db_statistics_after_items as usize);
    // Scan-progress log cadence (bootstrap knob); `None` keeps the 100-item default.
    if let Some(every) = config.scan_progress_every {
        scanner = scanner.with_progress_every(every as usize);
    }
    // The most ffprobe processes the scan keeps in flight (bootstrap knob),
    // beside the dashboard's limit above; `None`/zero is the usable cores.
    if let Some(concurrency) = config.scan_probe_concurrency.filter(|c| *c > 0) {
        scanner = scanner.with_probe_concurrency(concurrency as usize);
    }
    // The bounds of each scan's directory listings (bootstrap knobs, both
    // clamped to positive ranges); unset keeps upstream's `DirectoryService`
    // values.
    {
        let mut limits = ferrofin_core::library_scan::DirectoryCacheLimits::default();
        if let Some(records) = config
            .scan_directory_cache_records
            .and_then(|n| std::num::NonZeroUsize::new(n as usize))
        {
            limits.max_records = records;
        }
        if let Some(secs) = config.scan_directory_cache_idle_secs {
            limits.idle_timeout = std::time::Duration::from_secs(u64::from(secs));
        }
        scanner = scanner.with_directory_cache_limits(limits);
    }
    // The comic-archive entry cap a book's page count stops at (bootstrap
    // knob, clamped to a positive range); unset keeps the providers' default.
    if let Some(max_entries) = config.book_archive_max_entries {
        scanner = scanner.with_book_archive_max_entries(max_entries);
    }
    // Scans publish `RefreshProgress` events, which the consumers registered
    // below (once the session manager exists) forward to clients over the
    // WebSocket; the items a scan changes go to the `LibraryChanged`
    // notifier, which tells each user what they may see.
    // The plugins' metadata sources: every loaded WASM plugin is a remote
    // metadata provider the scan folds with the built-in ones at its rank in
    // the library's fetcher order (inert until the collaborators are armed
    // below and while a plugin is disabled).
    scanner = scanner.with_dynamic_providers(wasm_host.metadata_providers());
    // `ServerConfiguration.LibraryUpdateDuration` — how long a batch of changes
    // waits, from its first change, before the notifier pushes it. Read live as
    // each batch opens; Jellyfin's default covers a failed read.
    let change_notifier = Arc::new(
        ferrofin_core::library_changed_notifier::LibraryChangedNotifier::new(
            Arc::clone(&event_manager),
            std::time::Duration::from_secs(
                ferrofin_core::library_changed_notifier::DEFAULT_LIBRARY_UPDATE_DURATION_SECS,
            ),
        )
        .with_config(Arc::clone(&config_trait))
        .with_recording_paths(Arc::clone(&recording_paths)),
    );
    scanner = scanner
        .with_events(Arc::clone(&event_manager))
        .with_change_notifier(Arc::clone(&change_notifier))
        .with_scan_progress(scan_progress.clone());
    let library_scanner = Arc::new(scanner);
    // Kept concrete so the library monitor can take it as a `LibraryScanTrigger`
    // (the `dyn LibraryManager` object does not carry that narrow impl).
    // `IsVisible`/`IsVisibleStandalone`: one evaluator, shared by the library's
    // user-scoped lookups and the media sources' per-user version filter.
    let item_visibility = Arc::new(
        ferrofin_core::item_visibility::ItemVisibility::new(
            db.clone(),
            Arc::clone(&item_repository),
            Arc::clone(&localization),
            ferrofin_traits::system::ServerApplicationPaths::data_path(paths.as_ref()),
        )
        .with_virtual_paths(virtual_paths.clone()),
    );
    let library_impl = Arc::new({
        let manager = FerrofinLibraryManager::new(
            Arc::clone(&item_repository),
            Arc::clone(&item_count_service),
            Arc::clone(&item_persistence_service),
            Arc::clone(&people_repository),
        )
        .with_dashboard_configuration(Arc::clone(&config_trait))
        .with_visibility(Arc::clone(&item_visibility))
        .with_virtual_folders(Arc::clone(&virtual_folders))
        .with_scanner(Arc::clone(&library_scanner))
        // An item no scan covers (a box set, a person…) refreshes through it.
        .with_providers(Arc::clone(&providers))
        .with_scan_progress(&scan_progress)
        // `LibraryChangedNotifier`: item writes through the API (a metadata
        // edit, a delete) announce themselves, as the scanner's changes do,
        // `LibraryUpdateDuration` seconds after a batch's first change, so a
        // client sitting on a library view sees an edit land.
        .with_change_notifier(Arc::clone(&change_notifier))
        // Chapter thumbnails are served from the chapter rows, not the item's
        // image rows.
        .with_chapters(Arc::clone(&chapter_repository))
        // A merge re-points playlist and collection entries to the primary.
        .with_linked_children(Arc::clone(&linked_children_service))
        // A delete spares the file Live TV is writing.
        .with_recording_paths(recording_paths)
        // `Items/Root` creates the root on first use; `/Years/{year}` creates
        // the year on first use — both as Jellyfin does.
        .with_user_root(user_root_store)
        .with_years(year_store)
        .with_by_name_store(by_name_store)
        // A movies or TV view browsed without `Recursive` lists its sub-views.
        .with_user_views(Arc::clone(&user_views_impl))
        // A stacked video's parts are found by the ids their paths derive to.
        .with_id_derivation(id_derivation)
        // `DELETE /Items` removes the item's files (`DeleteFileLocation`),
        // expanding a stored `%AppDataPath%` path first (an adopted
        // collection's or playlist's folder). Nothing confines the delete to
        // the library locations, as upstream.
        .with_app_paths(Arc::clone(&paths))
        // Every delete removes the deleted rows' metadata folders and
        // extracted data first.
        .with_item_data_cleanup(Arc::clone(&item_data_cleanup))
        // How many items' links one transaction of a batched save rewrites.
        .with_item_values_write_chunk(config.item_values_write_chunk as usize);
        // On PostgreSQL a queued scan claims its shared row before it runs
        // (HA-06); SQLite keeps its single-process queue.
        match &claim_worker {
            Some(worker) => manager.with_claim_worker(Arc::clone(worker)),
            None => manager,
        }
    });
    let library: Arc<dyn ferrofin_traits::library::LibraryManager> = library_impl.clone();
    // Marking a series, season, box set or folder played marks the items
    // under it (`Folder.MarkPlayed`/`BoxSet.MarkPlayed`), listed through here.
    user_data_impl.set_container_members(Arc::downgrade(&library), Arc::clone(&item_count_service));
    let collection_paths: Arc<dyn ferrofin_traits::system::ServerApplicationPaths> =
        Arc::clone(&paths) as Arc<_>;
    let collections: Arc<dyn ferrofin_traits::collections::CollectionManager> = Arc::new(
        FerrofinCollectionManager::new(
            db.clone(),
            Arc::clone(&library),
            Arc::clone(&linked_children_service),
            Arc::clone(&collection_paths),
        )
        // A box set takes its members' rating when they change.
        .with_visibility(Arc::clone(&item_visibility))
        // …and its metadata and artwork, through a queued refresh (the first
        // collection's runs at once, ahead of its library's scan).
        .with_providers(Arc::clone(&providers))
        .with_self_writes(Arc::clone(&self_writes_guard))
        // …and names a new Collections library in the server's language.
        .with_localization(Arc::clone(&localization))
        // …which the first box set makes, like any library.
        .with_virtual_folders(Arc::clone(&virtual_folders))
        .with_virtual_paths(virtual_paths.clone()),
    );
    library_impl.attach_collections(&collections);
    library_scanner.attach_collections(&collections);
    // The library monitor drives refreshes from two change sources: the
    // external-source webhooks (`POST /Library/{Series,Movies,Media}/{Added,
    // Updated}` — Radarr/Sonarr pokes) and the live OS filesystem watcher over
    // the roots of every library with `EnableRealtimeMonitor` on. Watcher
    // events are pumped into `report_file_system_changed`, which suppresses
    // server-initiated writes and queues a (coalescing) scan for the rest. If
    // the OS watcher cannot initialize (inotify limits), fall back to the
    // no-op watcher — webhook-driven refresh still works.
    let (fs_watcher, fs_events): (
        Arc<dyn ferrofin_core::resolvers::FileSystemWatcher>,
        Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    ) = match ferrofin_core::NotifyFileSystemWatcher::new() {
        Ok((watcher, rx)) => (Arc::new(watcher), Some(rx)),
        Err(err) => {
            tracing::warn!(%err, "filesystem watcher unavailable; realtime library monitoring disabled");
            (Arc::new(ferrofin_core::NoopFileSystemWatcher), None)
        }
    };
    // Change reports debounce for `LibraryMonitorDelay` seconds (read live from
    // the server configuration) so a burst — a torrent finishing, a Sonarr
    // import batch — settles into one scan.
    let library_monitor_impl = Arc::new(
        ferrofin_core::FerrofinLibraryMonitor::new(fs_watcher, virtual_folders_impl.clone())
            .with_refresh_target(library_impl.clone())
            .with_config(Arc::clone(&config_trait)),
    );
    // From here the writers' bracketed writes reach the monitor.
    self_writes.set(library_monitor_impl.clone());
    // Its watch lifecycle, spawned below.
    let monitor_lifecycle = (*library_monitor_impl).clone();
    let library_monitor: Arc<dyn ferrofin_traits::library::LibraryMonitor> = library_monitor_impl;
    // Close the Live TV <-> library cycle: the recording folders become
    // libraries through this, on the lock a `livetv` save over the API holds.
    let configuration_write_lock = Arc::new(tokio::sync::Mutex::new(()));
    live_tv_impl.set_recording_library(
        Arc::new(crate::recording_library::ServerRecordingLibrary {
            virtual_folders: Arc::clone(&virtual_folders),
            library: Arc::clone(&library),
            monitor: Arc::clone(&library_monitor),
            virtual_paths: virtual_paths.clone(),
        }),
        Arc::clone(&configuration_write_lock),
    );
    let mut background = Vec::new();
    // For the network-change monitor, started once nothing below can fail.
    let changing_network = Arc::clone(&network);
    if let Some(mut rx) = fs_events {
        let monitor = Arc::clone(&library_monitor);
        background.push(tokio::spawn(tracing::Instrument::instrument(
            async move {
                while let Some(path) = rx.recv().await {
                    if let Err(err) = monitor.report_file_system_changed(&path).await {
                        tracing::warn!(%err, path, "failed to report filesystem change");
                    }
                }
            },
            tracing::info_span!(
                parent: None,
                "file_system_events",
                task = "library_monitor",
                trigger = "watcher"
            ),
        )));
    }
    // Scheduled tasks: the registry + trigger scheduler behind the dashboard's
    // "Scheduled Tasks" page. Trigger overrides persist across restarts; the
    // full Library/Maintenance task set is registered below once its backing
    // managers exist, and the scheduler starts after registration.
    // On PostgreSQL one run of a task is exclusive across pods through its
    // `task:<key>` lease (HA-05); SQLite stays single-process.
    let task_manager = if db.backend() == ferrofin_db::sql::Backend::Postgres {
        FerrofinTaskManager::new().with_cluster(db.clone())
    } else {
        FerrofinTaskManager::new()
    };
    task_manager.set_trigger_store(config.config_dir.join("task_triggers.json"));
    // A task with no override there takes an adopted Jellyfin's saved
    // `{ConfigurationDirectoryPath}/ScheduledTasks/{id}.js` (read only).
    task_manager
        .set_jellyfin_config_path(std::path::Path::new(&paths.configuration_directory_path()));
    // Last run outcomes persist too (upstream keeps a per-task history file
    // under the data directory), so the dashboard's "Last ran" column and the
    // `LastExecutionResult` field survive a restart.
    task_manager.set_result_store(config.data_dir.join("task_results.json"));
    // A task with no result there answers an adopted Jellyfin's own
    // `{DataPath}/ScheduledTasks/{id}.js` until it runs here (read only).
    task_manager.set_jellyfin_data_path(std::path::Path::new(&paths.data_path()));
    // Run outcomes publish `TaskCompleted` → forwarded to admin sessions as
    // the `ScheduledTaskEnded` push the dashboard's task page listens for.
    task_manager.set_event_manager(Arc::clone(&event_manager));
    // Failed runs also land in the dashboard's activity feed as `TaskFailed`
    // Alerts (port of upstream's `TaskCompletedLogger`).
    task_manager.set_activity_manager(Arc::clone(&activity));
    // Core task names, descriptions and categories are shown in the request's
    // UI culture, else the live server `UICulture`.
    task_manager.set_localization_manager(Arc::clone(&localization));
    task_manager.register(Arc::new(ferrofin_core::RefreshLibraryTask::new(
        Arc::clone(&library),
    )));
    // The curated, compiled-in extensions (Intro Skipper, …). Their descriptors
    // feed the plugin manager below (so they appear in `/Plugins`); their tasks
    // are registered once `media_segments` exists, and the `task_manager` is
    // wrapped into the `tasks` seam after that.
    // Suppressed when `disable_extensions` is set: no descriptors in
    // `/Plugins`, no scheduled tasks, no event hooks. A benchmark leg must
    // compare like with like, and the Jellyfin leg runs with no plugins. The
    // Ferrofin settings extension stays (owner decision D4): it ports no
    // plugin and has no tasks or hooks, only the server's own settings page.
    if config.disable_extensions {
        tracing::info!(
            "extensions disabled by configuration; the Ferrofin settings extension stays"
        );
    }
    let extensions = ferrofin_extensions::registered_extensions(config.disable_extensions);
    let media_sources: Arc<dyn ferrofin_traits::library::MediaSourceManager> = Arc::new(
        FerrofinMediaSourceManager::new(
            Arc::clone(&item_repository),
            Arc::clone(&media_stream_repository),
            Arc::clone(&media_attachment_repository),
            Arc::clone(&media_encoder),
        )
        .with_live_tv(Arc::clone(&live_tv))
        // `LiveStreamHelper`'s probe cache.
        .with_probe_cache_dir(cache_root.child("mediainfo"))
        // `GetPlaybackMediaSources`' forced probe of a `.strm` shortcut or an
        // item with no main stream: a full refresh of that file with the
        // remote content probe on, awaited before the sources are read again.
        // It is the library manager's item refresh, never a scan of its own:
        // the scan queue keeps it from running beside a library scan.
        .with_remote_probe(
            ferrofin_core::media_source_manager::item_refresh_remote_probe(Arc::downgrade(
                &library,
            )),
        )
        // `GetPlaybackMediaSources`' per-user overwrite of
        // `SupportsTranscoding`/`SupportsDirectStream` reads the requesting
        // user's policy; without it the overwrite cannot run at all.
        .with_user_data(Arc::clone(&user_data))
        // A user is offered only the versions they may see standalone
        // (`GetStaticMediaSources`' per-user filter).
        .with_users(Arc::clone(&users))
        .with_visibility(Arc::clone(&item_visibility))
        .with_localization(Arc::clone(&localization))
        // `GetVersionInfo` maps a source's path through `PathSubstitutions`
        // when the caller asks for it.
        .with_configuration(Arc::clone(&config_trait)),
    );

    // ---- managers over library -------------------------------------------
    let chapters: Arc<dyn ferrofin_traits::chapters::ChapterManager> = Arc::new(
        FerrofinChapterManager::new(Arc::clone(&chapter_repository), Arc::clone(&library)),
    );
    // The Tier-1 plugin manager is built here (ahead of its `with_plugins`
    // injection) so the OpenSubtitles subtitle provider can read its
    // dashboard-managed credentials through it. The OpenSubtitles plugin is
    // registered so it appears in the dashboard with the plugin's own
    // settings page, which reads and saves its `{ApiKey,Username,Password,
    // CredentialsInvalid}` config through `/Plugins/{id}/Configuration`.
    let [opensubtitles_page, opensubtitles_script] =
        ferrofin_providers::opensubtitles::config_pages();
    let mut registered_plugins = vec![
        ferrofin_core::RegisteredPlugin::new(
            ferrofin_traits::plugins::PluginDescriptor {
                id: ferrofin_providers::opensubtitles::PLUGIN_ID,
                name: ferrofin_providers::opensubtitles::PLUGIN_NAME.to_owned(),
                version: ferrofin_providers::opensubtitles::PLUGIN_VERSION.to_owned(),
                description: "Download subtitles from opensubtitles.com".to_owned(),
                enabled: true,
                has_image: false,
                can_uninstall: false,
                configuration_file_name: Some(
                    ferrofin_providers::opensubtitles::CONFIGURATION_FILE_NAME.to_owned(),
                ),
                not_supported: false,
            },
            None,
        )
        .with_default_config(OPENSUBTITLES_DEFAULT_CONFIG.to_vec())
        .with_config_page(opensubtitles_page)
        .with_config_page(opensubtitles_script),
    ];
    // Jellyfin's six IN-TREE provider plugins (TMDb, Studio Images, OMDb,
    // MusicBrainz, ListenBrainz, AudioDB). They are compiled into
    // `MediaBrowser.Providers` upstream, so every stock server has them and
    // every dashboard shows their settings pages; Ferrofin ports all six as
    // native providers but had never given them a plugin identity, which is why
    // `/web/ConfigurationPages`, `/Plugins` and `/Plugins/{id}/Configuration`
    // came back empty against Jellyfin's entries.
    //
    // Registered UNCONDITIONALLY — outside the `disable_extensions` branch
    // above. That flag exists so a benchmark leg compares against a
    // plugin-free Jellyfin; these six are never absent from Jellyfin, so
    // suppressing them would recreate the exact divergence being closed.
    registered_plugins.extend(ferrofin_providers::builtin_plugins::ALL.iter().map(|p| {
        let plugin = ferrofin_core::RegisteredPlugin::new(
            ferrofin_traits::plugins::PluginDescriptor {
                id: p.id,
                name: p.name.to_owned(),
                // Upstream reports the server assembly's version for an in-tree
                // plugin; Ferrofin's equivalent is the Jellyfin API version it
                // speaks, with the .NET fourth component.
                version: format!("{JELLYFIN_API_VERSION}.0"),
                description: p.description.to_owned(),
                enabled: true,
                has_image: false,
                can_uninstall: false,
                configuration_file_name: Some(p.configuration_file_name.to_owned()),
                not_supported: false,
            },
            None,
        )
        .non_removable()
        .with_default_config(p.default_config.as_bytes().to_vec())
        .with_config_page(ferrofin_core::PluginConfigPage {
            // C# `GetPages()` yields a page named `Name`, with no main-menu
            // flag — `GET /web/ConfigurationPage?name=TMDb` matches it
            // case-insensitively.
            name: p.name.to_owned(),
            bytes: p.config_page.to_vec(),
            enable_in_main_menu: false,
            content_type: None,
            display_name: None,
            menu_icon: None,
        });
        // ListenBrainz's second page, `Name + "Notice"`, served with the type
        // its resource's name gives (`MimeTypes.GetMimeType`).
        let plugin = match p.notice {
            Some(notice) => plugin.with_config_page(ferrofin_core::PluginConfigPage {
                name: format!("{}Notice", p.name),
                bytes: notice.to_vec(),
                enable_in_main_menu: false,
                content_type: Some(ferrofin_model::net::mime_types::get_mime_type("NOTICE.md")),
                display_name: None,
                menu_icon: None,
            }),
            None => plugin,
        };
        match p.config_view {
            Some(view) => plugin.with_config_view(view),
            None => plugin,
        }
    }));
    // Every curated extension surfaces as a plugin here.
    registered_plugins.extend(ferrofin_extensions::registered_plugins(&extensions));
    // Loaded WASM plugins surface on `/Plugins` exactly like compiled-in ones.
    // Guid + page-name collision rules live in one testable place —
    // `merge_plugin_registrations` (ferrofin-core) — covering both the
    // repository-install and hand-dropped-file doors.
    ferrofin_core::merge_plugin_registrations(
        &mut registered_plugins,
        wasm_host.registered_plugins(),
    );
    // On PostgreSQL this pod is a row in FerrofinInstances (presence, not
    // ownership): the same instance id its leases and transcode rows use, with
    // its role mirrored from the lifecycle controller.
    let presence = (db.backend() == ferrofin_db::sql::Backend::Postgres).then(|| {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let max_jobs = if config.max_transcodes > 0 {
            config.max_transcodes
        } else {
            u32::try_from((cores / 2).max(1)).unwrap_or(1)
        };
        let probe = ferrofin_mediaencoding::transcoding::placement::FfmpegCapabilityProbe::new(
            &ffmpeg.capabilities,
            max_jobs,
            0,
        );
        let capabilities = ferrofin_traits::media_encoding::CapabilityProbe::probe(&probe);
        let json = serde_json::to_string(&capabilities).unwrap_or_else(|_| "{}".to_owned());
        Arc::new(
            ferrofin_cluster::presence::InstanceRegistry::new(
                db.clone(),
                ferrofin_cluster::presence::InstanceIdentity {
                    id: ferrofin_core::ha_leases::instance_id(),
                    pod_name: std::env::var("HOSTNAME").ok(),
                    version: crate::service_version(),
                },
            )
            .with_capabilities(
                json,
                i64::from(capabilities.max_jobs),
                i64::from(capabilities.max_hw_jobs),
            ),
        )
    });
    // The lifecycle controller is built early so the plugin manager can flag
    // restart-required after a repository install/uninstall; the system
    // manager receives the same handle further down.
    let lifecycle_concrete =
        Arc::new(FerrofinLifecycleController::new(shutdown).with_presence_opt(presence.clone()));
    if let Some(registry) = &presence {
        let registry = Arc::clone(registry);
        background.push(tokio::spawn(tracing::Instrument::instrument(
            async move {
                if let Err(error) = registry.register().await {
                    tracing::warn!(%error, "could not register this pod's presence row");
                }
                if let Err(error) = registry
                    .run_heartbeat(
                        ferrofin_cluster::presence::DEFAULT_HEARTBEAT_EVERY,
                        std::future::pending::<()>(),
                    )
                    .await
                {
                    tracing::warn!(%error, "pod presence heartbeat ended");
                }
            },
            tracing::info_span!(
                parent: None,
                "pod_presence",
                task = "pod_presence",
                trigger = "startup"
            ),
        )));
    }
    let lifecycle: Arc<dyn ferrofin_core::system_manager::LifecycleController> =
        lifecycle_concrete.clone();
    {
        let lifecycle = Arc::downgrade(&lifecycle_concrete);
        let paths = Arc::clone(&paths);
        let startup_cache = config.cache_dir.clone();
        let startup_image_limit = server_config.parallel_image_encoding_limit;
        config_mgr.add_configuration_listener(Arc::new(move |update| {
            if let ferrofin_traits::configuration::ConfigurationUpdate::Server(config) = update {
                let cache_needs_restart = config
                    .cache_path
                    .as_deref()
                    .is_none_or(|p| p.trim().is_empty())
                    && std::path::Path::new(&paths.cache_path()) != startup_cache;
                if (cache_needs_restart
                    || config.parallel_image_encoding_limit != startup_image_limit)
                    && let Some(lifecycle) = lifecycle.upgrade()
                {
                    lifecycle.mark_restart_required();
                }
            }
        }));
    }
    // A new HTTPS certificate path takes a restart, or is refused when the file
    // is missing (`ApplicationHost.OnConfigurationUpdated`).
    let certificate_check = Arc::new(crate::tls::CertificatePathCheck::new(
        loaded_certificate_path,
        Arc::clone(&network),
        Arc::clone(&lifecycle),
    ));
    config_mgr.add_configuration_listener(certificate_check.configuration_listener());
    // The install-time artifact validator (component + descriptor checks) —
    // built from the same settings as the host so limits match.
    let wasm_validator: Arc<dyn ferrofin_traits::plugins::PluginArtifactValidator> =
        Arc::new(ferrofin_wasm::WasmArtifactValidator::new(
            &ferrofin_wasm::WasmSettings::resolve(
                config.wasm_call_timeout_secs,
                config.wasm_memory_limit_mb,
                config.wasm_event_queue_capacity,
                config.wasm_private_http_allow.as_deref(),
            )
            .with_call_grace_secs(config.wasm_call_grace_secs)
            .with_state_limit_mb(config.wasm_state_limit_mb)
            .with_image_download_mb(config.wasm_image_download_mb)
            .with_image_timeout_secs(config.wasm_image_timeout_secs)
            .with_write_content_mb(config.wasm_write_content_mb)
            .with_subtitle_extract_mb(config.wasm_subtitle_extract_mb),
        ));
    // Which items the "Plugin media analysis" pass offered to which plugin:
    // the pass reads and writes it, an uninstall forgets the plugin's.
    let plugin_offered_items: Arc<dyn ferrofin_traits::plugins::PluginOfferedItemStore> = Arc::new(
        ferrofin_core::plugin_offered_item_repository::FerrofinPluginOfferedItemStore::new(
            db.clone(),
        ),
    );
    // OpenSubtitles took upstream's id (gl-2109): its account and enabled flag
    // come across from the id it had before.
    let opensubtitles_moved = ferrofin_core::FerrofinPluginManager::move_plugin_state(
        &plugin_state_dir,
        ferrofin_providers::opensubtitles::LEGACY_PLUGIN_ID,
        ferrofin_providers::opensubtitles::PLUGIN_ID,
    );
    let plugins: Arc<dyn ferrofin_traits::plugins::PluginManager> = Arc::new(
        ferrofin_core::FerrofinPluginManager::new(registered_plugins, plugin_state_dir.clone())
            .with_offered_items(Arc::clone(&plugin_offered_items))
            .with_installer(
                config.data_dir.join("plugins"),
                Arc::clone(&wasm_validator),
                Arc::clone(&lifecycle),
            )
            .with_download_cap_mb(config.max_plugin_download_mb)
            // The package repositories live in the server configuration — the single
            // store upstream keeps them in — so `/Repositories`, `/Packages` and
            // `/System/Configuration` can never disagree.
            .with_configuration(Arc::clone(&config_trait))
            .with_application_version(JELLYFIN_API_VERSION)
            // A saved configuration is announced in-process (`ConfigurationChanged`).
            .with_events(Arc::clone(&event_manager)),
    );
    // Jellyfin's six in-tree provider plugins read their settings through
    // `Plugin.Instance.Configuration` at call time, so an admin's save on a
    // settings page takes effect on the next lookup with no restart. The
    // metadata clients are built far above this line (they are leaves with no
    // manager dependencies), so the manager is handed to them here instead of
    // through their constructors — each holds a `ConfigSource` that is unbound,
    // and therefore serves the C# defaults, until this runs.
    tmdb_client.attach_plugin_manager(Arc::clone(&plugins));
    omdb_client.attach_plugin_manager(Arc::clone(&plugins));
    musicbrainz_client.attach_plugin_manager(Arc::clone(&plugins));
    audiodb_client.attach_plugin_manager(Arc::clone(&plugins));
    studios_client.attach_plugin_manager(Arc::clone(&plugins));
    listenbrainz_client.attach_plugin_manager(Arc::clone(&plugins));

    // The download link OpenSubtitles answers with refuses private addresses
    // but those its own allow-list names (gl-1160); the image list does not
    // apply to it.
    let mut opensubtitles = ferrofin_providers::OpenSubtitlesProvider::new(Arc::clone(&plugins))
        .with_link_destinations(config.subtitle_private_allow_list());
    if let Some(endpoint) = &config.provider_endpoints.opensubtitles {
        opensubtitles = opensubtitles.with_base_url(endpoint);
    }
    let opensubtitles = Arc::new(opensubtitles);
    subscribe_opensubtitles(&event_bus, &opensubtitles);
    let mut subtitle_providers: Vec<Arc<dyn ferrofin_traits::subtitles::SubtitleProvider>> =
        vec![opensubtitles];
    subtitle_providers.extend(wasm_host.subtitle_providers());
    let subtitles: Arc<dyn ferrofin_traits::subtitles::SubtitleManager> = Arc::new(
        FerrofinSubtitleManager::new(
            db.clone(),
            Arc::clone(&library),
            Arc::clone(&media_stream_repository),
            subtitle_providers,
            metadata_root.clone(),
        )
        .with_virtual_folders(Arc::clone(&virtual_folders))
        .with_self_writes(Arc::clone(&self_writes_guard))
        .with_activity(Arc::clone(&activity))
        .with_localization(Arc::clone(&localization)),
    );
    let subtitle_downloader = Arc::new(
        ferrofin_core::subtitle_downloader::SubtitleDownloader::new(
            &subtitles,
            Arc::clone(&media_stream_repository),
        )
        .with_live_tv(&live_tv),
    );
    library_scanner.attach_subtitle_downloader(Arc::clone(&subtitle_downloader));
    let media_segments: Arc<dyn ferrofin_traits::media_segments::MediaSegmentManager> = Arc::new(
        FerrofinMediaSegmentManager::new(db.clone(), Arc::clone(&library))
            .with_virtual_folders(Arc::clone(&virtual_folders)),
    );

    // Wire the curated extensions' background tasks now that their collaborators
    // (library, media segments, plugin config) exist. The intro skipper gets a
    // fingerprinter only when a Chromaprint backend exists — ffmpeg's
    // `chromaprint` muxer, else `fpcalc`; otherwise it loads but reports
    // unavailable at run time.
    let fingerprinter: Option<Arc<dyn ferrofin_extensions::fingerprint::Fingerprinter>> =
        ferrofin_extensions::fingerprint::ChromaprintFingerprinter::with_backends(
            &ffmpeg.ffmpeg.to_string_lossy(),
            // Already probed by `discover_ffmpeg`, concurrently with the other
            // capability reads — re-probing here spawned `ffmpeg -muxers` a
            // second time, synchronously, on the startup critical path. The
            // `fpcalc` fallback arrives the same way and for the same reason:
            // its own `-version` spawn was 18 ms of a 71 ms warm start.
            ffmpeg.chromaprint_muxer,
            fpcalc,
        )
        .map(|fp| {
            tracing::debug!(backend = fp.backend(), "intro skipper: fingerprint backend");
            Arc::new(
                // The `fpcalc` fallback decodes the credits window under the
                // server's cache dir, not the system temp dir: a container's
                // /tmp is routinely small or read-only, and the failed decode
                // silently cost every "Skip Credits" segment.
                fp.with_scratch_dir(cache_root.child("extensions")),
            ) as Arc<dyn ferrofin_extensions::fingerprint::Fingerprinter>
        });
    // The Merge Versions extension's bulk merge/split service — shared by its
    // scheduled tasks (via the context below) and the `/MergeVersions/*` routes
    // (via `with_merge_versions` on the app state).
    let merge_versions: Arc<dyn ferrofin_traits::merge_versions::MergeVersionsManager> = Arc::new(
        ferrofin_extensions::merge_versions::MergeVersionsService::new(
            Arc::clone(&item_repository) as Arc<_>,
            Arc::clone(&item_persistence_service) as Arc<_>,
            Arc::clone(&library),
            Arc::clone(&virtual_folders),
            Arc::clone(&plugins),
        ),
    );
    let intro_skipper: Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperStore> = Arc::new(
        ferrofin_core::intro_skipper_repository::FerrofinIntroSkipperStore::new(db.clone()),
    );
    // The core "Media Segment Scan", registered below; the Intro Skipper's
    // scan, registered after it under the same key, runs it after detection.
    let media_segment_scan: Arc<dyn ferrofin_traits::tasks::ScheduledTask> = Arc::new(
        ferrofin_core::scheduled_tasks::library::MediaSegmentExtractionTask::new(
            Arc::clone(&library),
            Arc::clone(&media_segments),
        ),
    );
    // The JavaScript Injector extension's service behind the
    // `/JavaScriptInjector/*` routes, gated on its plugin's enabled flag, and
    // where the other extensions register their scripts (so built before
    // their context).
    let javascript_injector_service = Arc::new(
        ferrofin_extensions::javascript_injector::JavaScriptInjectorService::new(Arc::clone(
            &plugins,
        )),
    );
    // A save of the scripts is served from the next request.
    ferrofin_extensions::javascript_injector::subscribe(&event_bus, &javascript_injector_service);
    let javascript_injector: Arc<
        dyn ferrofin_traits::javascript_injector::JavaScriptInjectorManager,
    > = javascript_injector_service;
    // What the Intro Skipper's hardware decode reads when a scan starts; the
    // sessions join once they are built, below.
    let hardware_gates = Arc::new(
        ferrofin_extensions::ffmpeg::hardware::ServerHardwareGates::new(
            Arc::clone(&config_trait),
            Arc::new(ffmpeg.capabilities.clone()),
        ),
    );
    let extension_cx = ferrofin_extensions::ExtensionContext {
        library: Arc::clone(&library),
        media_segments: Arc::clone(&media_segments),
        plugins: Arc::clone(&plugins),
        fingerprinter,
        ffmpeg: Arc::new(
            ferrofin_extensions::ffmpeg::Ffmpeg::new(
                ffmpeg.ffmpeg.to_string_lossy(),
                ffmpeg.ffprobe.to_string_lossy(),
            )
            .with_hardware_decode(Arc::clone(&hardware_gates) as _),
        ),
        cache_dir: cache_root.child("extensions"),
        merge_versions: Arc::clone(&merge_versions),
        intro_skipper: Arc::clone(&intro_skipper),
        intro_skipper_runtime: Arc::default(),
        virtual_folders: Arc::clone(&virtual_folders),
        chapters: Arc::clone(&chapters),
        localization: Arc::clone(&localization),
        server_config: Arc::clone(&config_trait),
        paths: Some(Arc::clone(&path_manager)),
        users: Arc::clone(&users),
        external_identities: Arc::new(
            ferrofin_core::external_identity_repository::FerrofinExternalIdentityStore::new(
                db.clone(),
            ),
        ),
        // The providers' own download path, so an extension's image fetch keeps
        // the destination policy and size limit set above.
        remote_images: Arc::new(ferrofin_providers::remote_images::LimitedImageFetcher),
        media_segment_scan: Arc::clone(&media_segment_scan),
        javascript_injector: Arc::clone(&javascript_injector),
    };
    // The user manager was built long before the extensions: their
    // authentication and password-reset providers fill its late slots now,
    // before the server takes a request. Every clone of the manager shares them.
    ferrofin_extensions::register_auth_providers(&extensions, &extension_cx, users_impl.as_ref());
    // One-shot, before the server takes a request: an adopted Jellyfin's
    // LDAP-Auth settings and uid map come across from the plugin's XML, so its
    // directory users sign in with no admin action (B7). This and the import
    // below do not clear `converted`: until one succeeds, the export keeps the
    // source's own document as it is (`export_cmd::plugins`).
    ferrofin_extensions::ldap_auth::adoption::import_adopted_config(
        &std::path::Path::new(&paths.plugins_path())
            .join("configurations")
            .join(ferrofin_extensions::ldap_auth::adoption::CONFIGURATION_FILE_NAME),
        &plugin_state_dir,
        plugins.as_ref(),
        users.as_ref(),
        extension_cx.external_identities.as_ref(),
    )
    .await;
    // Likewise the settings of every other plugin with a Jellyfin counterpart,
    // from their `PluginConfiguration` documents, so an adopted server does not
    // come up with them at the defaults: the metadata plugins Jellyfin builds
    // in (gl-1574), Intro Skipper, Merge Versions, File Transformation and
    // OpenSubtitles (gl-1935), and JavaScript Injector (gl-2097), under the
    // file names the export writes. Not OpenSubtitles' while its settings
    // still wait under its previous id: the next boot would remove them.
    let adopted: Vec<_> = crate::export_cmd::plugins::adopted_documents()
        .into_iter()
        .filter(|d| opensubtitles_moved || d.id != ferrofin_providers::opensubtitles::PLUGIN_ID)
        .collect();
    ferrofin_core::plugin_config_adoption::import_adopted_plugin_configs(
        &std::path::Path::new(&paths.plugins_path()).join("configurations"),
        &plugin_state_dir,
        plugins.as_ref(),
        &adopted,
    )
    .await;
    let intro_skipper_analysis = ferrofin_extensions::intro_skipper::analysis(&extension_cx);
    subscribe_intro_skipper(&event_bus, &intro_skipper_analysis);
    // Register actual loaded producers before the core "Media Segment Scan"
    // runs them. Season/analyzer work remains in each producer's own pass;
    // the scan serves what each one stored.
    for extension in &extensions {
        for provider in extension.media_segment_providers(&extension_cx) {
            media_segments.register_segment_provider(provider);
        }
    }
    for candidate in wasm_host.media_segment_provider_candidates(&plugins) {
        media_segments
            .adopt_loaded_segment_provider(candidate)
            .await?;
    }
    for provider in wasm_host.media_segment_providers(&plugins) {
        media_segments.register_segment_provider(provider);
    }
    task_manager.register(media_segment_scan);
    ferrofin_extensions::register_tasks(&extensions, &extension_cx, &task_manager);
    // Tier-1b WASM plugin tasks and event delivery. Tasks self-gate on the
    // plugin's enabled flag (the Tier-1a pattern); event delivery is
    // non-blocking (spawn + bounded per-plugin queue), so a slow guest can
    // never hold up publication.
    for task in wasm_host.scheduled_tasks(&plugins) {
        task_manager.register(task);
    }
    wasm_host.subscribe_events(&event_bus, &plugins);
    let playlists = Arc::new(
        FerrofinPlaylistManager::new(
            db.clone(),
            Arc::clone(&library),
            Arc::clone(&item_repository),
            Arc::clone(&collection_paths),
        )
        // `Playlist.IsVisible`'s parental half, beside the owner/shares.
        .with_visibility(Arc::clone(&item_visibility), Arc::clone(&users))
        // The refresh an entry change queues (collage, rating).
        .with_providers(Arc::clone(&providers))
        .with_self_writes(Arc::clone(&self_writes_guard))
        // Each playlist change announced as `ItemAdded`/`ItemUpdated`.
        .with_item_persistence(Arc::clone(&item_persistence_service))
        // The scan's playlist sync and re-keys, deletion and version reroutes
        // wait for an entry edit.
        .with_entry_edits(item_persistence_impl.playlist_entry_edits())
        // A new playlist's folder stored as `%AppDataPath%/playlists/<name>`.
        .with_virtual_paths(virtual_paths.clone()),
    );
    // A playlist an older Ferrofin saved with a container as one entry, or
    // with no media type, takes what a create or add stores today. It needs
    // the playlist manager's expansion, so it runs here, before the scheduler
    // can start a scan.
    converted &=
        ferrofin_core::adoption_repairs::run_expand_saved_playlist_containers(db, &playlists).await;
    // The playlists folder's playlist.xml files, which no earlier Ferrofin
    // wrote, written from the database before a refresh reads one (gl-341).
    // Boxed: inlined, its future puts startup's over `large_futures`.
    converted &= Box::pin(ferrofin_core::adoption_repairs::run_save_playlist_xml_once(
        db,
        &playlists,
        &container_xml,
        item_persistence_service.as_ref(),
    ))
    .await;
    let playlists: Arc<dyn ferrofin_traits::collections::PlaylistManager> = playlists;

    // The full Jellyfin dashboard task set (Library + Maintenance categories),
    // now that every backing manager exists. Once registered, the scheduler
    // fires their default (or overridden) triggers.
    {
        use ferrofin_core::scheduled_tasks::library as lib_tasks;
        use ferrofin_core::scheduled_tasks::maintenance as maint_tasks;
        let paths_dyn: Arc<dyn ferrofin_traits::system::ServerApplicationPaths> =
            Arc::clone(&paths) as Arc<_>;
        task_manager.register(Arc::new(lib_tasks::KeyframeExtractionTask::new(
            Arc::clone(&library),
            Arc::clone(&keyframe_repository),
            Arc::clone(&media_encoder),
        )));
        task_manager.register(Arc::new(lib_tasks::AudioNormalizationTask::new(
            db.clone(),
            Arc::clone(&library),
            Arc::clone(&virtual_folders),
            Arc::clone(&media_encoder),
            Arc::new(lib_tasks::TokioFfmpegRunner),
            Arc::clone(&paths_dyn),
        )));
        let chapter_images = Arc::new(
            ferrofin_core::chapter_image_extractor::ChapterImageExtractor::new(
                Arc::clone(&virtual_folders),
                Arc::clone(&media_stream_repository),
                Arc::clone(&media_encoder),
                Arc::clone(&path_manager),
            )
            .with_live_tv(&live_tv),
        );
        library_scanner.attach_chapter_image_extractor(Arc::clone(&chapter_images));
        task_manager.register(Arc::new(lib_tasks::ChapterImagesTask::new(
            Arc::clone(&library),
            Arc::clone(&virtual_folders),
            Arc::clone(&chapters),
            chapter_images,
            Arc::clone(&paths_dyn),
        )));
        task_manager.register(Arc::new(lib_tasks::PeopleValidationTask::new(
            db.clone(),
            Arc::clone(&providers),
            Arc::clone(&library),
            people_validation_repository,
        )));
        task_manager.register(Arc::new(lib_tasks::SubtitleDownloadTask::new(
            Arc::clone(&library),
            Arc::clone(&virtual_folders),
            Arc::clone(&subtitle_downloader),
        )));
        task_manager.register(Arc::new(lib_tasks::LyricDownloadTask::new(
            Arc::clone(&library),
            Arc::clone(&lyrics),
            Arc::clone(&media_stream_repository),
        )));
        // Its interval is the TMDb settings page's, read here and again on
        // every run (the page's save takes effect by the next run).
        let tmdb_upcoming = Arc::new(lib_tasks::TmdbUpcomingEpisodesTask::new(
            Arc::clone(&tmdb_client),
            Arc::clone(&library),
        ));
        tmdb_upcoming.set_interval_days(
            tmdb_client
                .missing_episode_settings()
                .await
                .refresh_interval_days,
        );
        task_manager.register(tmdb_upcoming);
        task_manager.register(Arc::new(lib_tasks::TrickplayImagesTask::new(
            Arc::clone(&library),
            Arc::clone(&virtual_folders),
            Arc::clone(&trickplay),
            Arc::clone(&media_stream_repository),
        )));
        task_manager.register(Arc::new(maint_tasks::CleanActivityLogTask::new(
            Arc::clone(&config_trait),
            Arc::clone(&activity),
        )));
        task_manager.register(Arc::new(maint_tasks::DeleteCacheFileTask::new(Arc::clone(
            &paths_dyn,
        ))));
        task_manager.register(Arc::new(maint_tasks::DeleteLogFileTask::new(
            Arc::clone(&config_trait),
            {
                let config_mgr = Arc::clone(&config_mgr);
                move || config_mgr.snapshot_shared().log_file_retention_days
            },
        )));
        task_manager.register(Arc::new(maint_tasks::CleanupUserDataTask::new(db.clone())));
        task_manager.register(Arc::new(maint_tasks::MoveTrickplayImagesTask::new(
            Arc::clone(&trickplay_impl),
        )));
        // "Refresh Guide" (Live TV category): the 24 h guide re-fetch, hidden
        // while no tuner host exists. One tuner-host read seeds the flag its
        // hidden rule polls, so the dashboard is right from the first paint.
        if let Err(err) = live_tv.get_tuner_hosts().await {
            // Only the task's hidden state depends on this; boot continues.
            tracing::warn!(%err, "could not seed the Live TV tuner-host flag");
        }
        task_manager.register(Arc::new(
            ferrofin_core::scheduled_tasks::live_tv::RefreshGuideTask::new(Arc::clone(&live_tv)),
        ));
        // "Update Plugins" (Application category): installs available updates
        // for the runtime-installed (Tier-1b WASM) plugins through the same
        // path as `POST /Packages/Installed/{name}`.
        task_manager.register(Arc::new(
            ferrofin_core::scheduled_tasks::application::PluginUpdateTask::new(Arc::clone(
                &plugins,
            )),
        ));
        // "Refresh Channels" (Internet Channels category): registered exactly
        // as upstream does, over Ferrofin's own channel set — which is empty
        // (no channel-plugin mechanism, see `docs/EXTENSIONS.md`), so the task
        // reports itself hidden just like a Jellyfin with no channel plugin.
        task_manager.register(Arc::new(
            ferrofin_core::scheduled_tasks::channels::RefreshChannelsTask::new(
                Arc::new(ferrofin_core::FerrofinChannelManager::new()),
                Arc::clone(&library),
            )
            .await,
        ));
    }
    let task_registry = Arc::new(task_manager.clone());
    // A library change's scan (a library added or removed, the first
    // collection's library, the seeded libraries) is a "Scan Media Library"
    // run, as upstream's `QueueLibraryScan` queues it.
    library_impl.attach_refresh_task(&task_registry);
    let tasks: Arc<dyn ferrofin_traits::tasks::TaskManager> = task_registry;
    // Every item delete and scan removal removes the deleted rows' extracted
    // data (`LibraryManager.DeleteItem` → `DeleteExternalItemFiles`); the
    // library manager and the scanner are built before the chapter and
    // segment managers this needs.
    let external_data: Arc<dyn ferrofin_traits::system::ExternalDataManager> =
        Arc::new(FerrofinExternalDataManager::new(
            Arc::clone(&path_manager),
            Arc::clone(&keyframe_repository),
            Arc::clone(&media_segments),
            Arc::clone(&trickplay),
            Arc::clone(&chapters),
        ));
    item_data_cleanup.set_external_data(external_data);
    // The rows the repairs deleted while the database opened (orphaned
    // extras, path duplicates) take their metadata folders and extracted
    // data, now that the configured directories and the cleanup are known.
    converted &=
        ferrofin_core::adoption_repairs::run_cleanup_deleted_item_data(db, &item_data_cleanup)
            .await;
    // Jellyfin 12.0's sweeps of a 10.11 database's items whose library or
    // file is gone delete through the library manager, so they run once it
    // removes extracted data too, and before a startup trigger can scan.
    ferrofin_core::adoption_repairs::run_sweep_missing_items(
        db,
        library.as_ref(),
        virtual_folders.as_ref(),
        &virtual_paths,
        &paths.internal_metadata_path(),
        &paths.default_user_views_path(),
    )
    .await
    .context("failed to remove items whose library or file is gone")?;
    // Once per database: the playlists of users deleted before the fix for
    // gl-131 (or by a hand-over that failed) are handed over or deleted, as
    // deleting their owner now does. It deletes through the library manager
    // too; a failure only warns.
    converted &=
        ferrofin_core::adoption_repairs::run_remove_orphaned_playlists(db, playlists.as_ref())
            .await;
    // Jellyfin 12.0's `CleanupOrphanedExternalData`, once per database: the
    // extracted data and chapter images left behind for items no longer
    // stored (every earlier Ferrofin left them when a scan removed an item).
    // After the sweeps that delete items, and before a startup trigger can
    // scan; under the configured metadata path.
    converted &= ferrofin_core::adoption_repairs::run_cleanup_orphaned_external_data(
        db,
        &ferrofin_core::adoption_repairs::ExtractedDataRoots {
            data: std::path::PathBuf::from(paths.data_path()),
            trickplay: std::path::PathBuf::from(paths.trickplay_path()),
            internal_metadata: std::path::PathBuf::from(paths.internal_metadata_path()),
        },
    )
    .await
    .context("failed to remove extracted data of items that no longer exist")?;
    // Once per database (gl-1616): the item and stream paths an earlier
    // version stored resolved under the data and metadata directories take
    // the `%AppDataPath%`/`%MetadataPath%` form every save writes. Last of the
    // repairs that store a path, and before a scan.
    converted &=
        ferrofin_core::adoption_repairs::run_reverse_stored_virtual_paths(db, &virtual_paths).await;
    // Once per database (gl-1911): the videos an earlier version probed get the
    // `HasSubtitles` a probe stores in `Data` since gl-1632, from their stored
    // subtitle streams, before a scan.
    converted &= ferrofin_core::adoption_repairs::run_store_has_subtitles(db).await;
    // The trigger scheduler: fires startup triggers now, then evaluates
    // daily/weekly/interval triggers for the life of this host.
    background.push(task_manager.start_scheduler());

    // ---- dto (consumes many of the above) ---------------------------------
    let dto_impl = Arc::new(
        FerrofinDtoService::new(
            db.clone(),
            server_id.clone(),
            Arc::clone(&library),
            Arc::clone(&user_data),
            Arc::clone(&item_count_service),
            Arc::clone(&image_processor),
            Arc::clone(&media_sources),
            Arc::clone(&chapters),
            Arc::clone(&trickplay),
        )
        // The music "Links" row points at the configured MusicBrainz mirror, as
        // Jellyfin's link providers use the plugin's configured server.
        .with_musicbrainz_server(&config.musicbrainz_base_url)
        .with_virtual_paths(virtual_paths)
        .with_metadata_root(metadata_root.clone())
        // A genre or studio link to a name with no row yet carries the id its
        // row is created with (gl-1597).
        .with_by_name_identity(by_name_identity.clone())
        // `GetMappedPath` maps `Path` and the sources through `PathSubstitutions`.
        .with_configuration(Arc::clone(&config_trait)),
    );
    // `DtoService` finishes a Live TV channel's DTO itself (C#
    // `DtoService.LivetvManager.AddChannelInfo`), so it needs the Live TV
    // manager — which needs the DTO service. Both sides are late-bound seams.
    dto_impl.set_live_tv(Arc::clone(&live_tv));
    let dto: Arc<dyn ferrofin_traits::dto::DtoService> = dto_impl;
    // Close the Live TV ↔ media-sources ↔ DTO cycle: the channel/programme
    // projections run through the same DTO service as every other item.
    live_tv_impl.set_dto(Arc::clone(&dto));
    // Re-arm every persisted recording timer (C# `TimerManager.RestartTimers`),
    // so a restart mid-schedule still records. Failing here must not stop the
    // server: everything else about Live TV still works.
    if let Err(err) = live_tv.start_dvr().await {
        tracing::warn!(%err, "could not restart the Live TV recording timers");
    }
    // `RecordingsHost.StartAsync`'s other half. A folder it adds becomes a
    // library (written to disk, the library monitor's restart asked for, a
    // scan queued), none of which boot waits for.
    let recordings = Arc::clone(&live_tv);
    background.push(tokio::spawn(tracing::Instrument::instrument(
        async move { recordings.create_recording_folders().await },
        tracing::info_span!(parent: None, "recording_folders", trigger = "startup"),
    )));

    // ---- sessions + tv_series (consume dto) -------------------------------
    // The session message bus is created here (not with SyncPlay below) because
    // the session manager needs it too: a bus-registered `/socket` sink is what
    // makes a session remote-controllable (cast-to-device), and it is the
    // delivery path for Play/Playstate/GeneralCommand pushes.
    let session_bus: Arc<dyn ferrofin_traits::session_bus::SessionMessageBus> =
        Arc::new(ferrofin_core::FerrofinSessionMessageBus::new());
    let sessions_impl = Arc::new(
        FerrofinSessionManager::new(
            Arc::clone(&users),
            Arc::clone(&devices),
            Arc::clone(&user_data),
            Arc::clone(&library),
            Arc::clone(&dto),
            Arc::clone(&event_manager),
            db.clone(),
            server_id.clone(),
        )
        .with_session_bus(Arc::clone(&session_bus))
        // So a playback-stopped report closes the live stream it names (C#
        // `OnPlaybackStopped` -> `CloseLiveStreamIfNeededAsync`).
        .with_media_sources(Arc::clone(&media_sources))
        // So casting an instant mix expands the seed into the mix (C#
        // `SendPlayCommand` -> `TranslateItemForInstantMix`).
        .with_music_manager(Arc::clone(&music))
        // `DisplaySpecialsWithinSeasons` for a cast continuing into a series
        // (`SendPlayCommand` -> `Series.GetEpisodes`).
        .with_configuration(Arc::clone(&config_trait)),
    );
    // The idle-playback and inactive-session checks (C# `StartCheckTimers`)
    // and the idle-session sweep, for this host's lifetime.
    background.push(tokio::spawn(tracing::Instrument::instrument(
        Arc::clone(&sessions_impl).run_playback_checks(
            Arc::clone(&config_trait),
            std::time::Duration::from_hours(u64::from(config.session_idle_hours)),
        ),
        tracing::info_span!(
            parent: None,
            "playback_checks",
            task = "playback_checks",
            trigger = "startup"
        ),
    )));
    // Refresh this pod's session-socket ownership well within its 60 s TTL.
    background.push(tokio::spawn(tracing::Instrument::instrument(
        Arc::clone(&sessions_impl).run_session_heartbeat(
            ferrofin_core::session_manager::SESSION_HEARTBEAT_PERIOD,
            std::future::pending::<()>(),
        ),
        tracing::info_span!(
            parent: None,
            "session_heartbeat",
            task = "session_heartbeat",
            trigger = "startup"
        ),
    )));
    // Each playing session's position between its client's reports (C#
    // `SessionInfo.StartAutomaticProgress`), for this host's lifetime.
    background.push(tokio::spawn(tracing::Instrument::instrument(
        Arc::clone(&sessions_impl).run_automatic_progress(),
        tracing::info_span!(
            parent: None,
            "automatic_progress",
            task = "automatic_progress",
            trigger = "startup"
        ),
    )));
    let sessions: Arc<dyn ferrofin_traits::session::SessionManager> = sessions_impl;
    hardware_gates.set_sessions(Arc::clone(&sessions));
    // Every user-data save but a progress report reaches the user's sessions
    // as a batched `UserDataChanged` (upstream's `UserDataChangeNotifier`).
    user_data_impl.set_user_data_changed_sink(Arc::new(
        ferrofin_core::user_data_manager::SessionUserDataSink(Arc::downgrade(&sessions)),
    ));

    // Every repository save announces itself (`ItemUpdated`), which is where
    // Jellyfin's notifier hooks in. Attached here rather than at construction
    // because the persistence service is built before the event bus exists.
    item_persistence_impl.set_change_notifier(Arc::clone(&change_notifier));

    // The notifier's per-user fan-out, attachable only now that the session
    // manager exists. Until this line the notifier falls back to publishing one
    // payload on the bus; after it, each user gets a payload filtered to the
    // libraries they can actually see and, within them, the items they may see.
    change_notifier.set_audience(Arc::new(SessionLibraryAudience {
        sessions: Arc::clone(&sessions),
        users: Arc::clone(&users),
        items: Arc::clone(&item_repository),
        persistence: Arc::clone(&item_persistence_service),
        visibility: Arc::clone(&item_visibility),
    }));

    // Every rename and policy save the user manager announces, whoever made
    // it, reaches the user's sessions and then the device check (upstream's
    // `UserUpdatedNotifier` and `DeviceAccessHost`). Attachable only now that
    // the session manager exists.
    ferrofin_core::user_updated::subscribe(
        &event_bus,
        Arc::clone(&users),
        Arc::clone(&sessions),
        Arc::clone(&devices),
    );

    // The playlist.xml and collection.xml files a failed write or a stopped
    // server left out of date (gl-2318). Beside the start, not before it: a
    // folder can be slow or refuse the write.
    background.push(tokio::spawn(tracing::Instrument::instrument(
        async move {
            match container_xml.write_stale_files().await {
                Ok(did) if did.pending > 0 => tracing::warn!(
                    written = did.written,
                    pending = did.pending,
                    first_error = did.first_error.as_deref().unwrap_or_default(),
                    "could not write some out-of-date playlist.xml or collection.xml files \
                     (each one's reason is logged at debug); the playlist's or collection's next \
                     change, refresh or scan and the next start try again"
                ),
                Ok(did) if did.written > 0 => tracing::info!(
                    written = did.written,
                    "wrote the out-of-date playlist.xml and collection.xml files from the database"
                ),
                Ok(_) => {}
                Err(err) => tracing::warn!(
                    %err,
                    "could not look for out-of-date playlist.xml and collection.xml files"
                ),
            }
        },
        tracing::info_span!(parent: None, "stale_container_files", trigger = "startup"),
    )));

    // Forward domain events to client sessions over the WebSocket — the Rust
    // shape of Jellyfin's notifier entry points (`LibraryChangedNotifier`,
    // `ScheduledTaskEnded`, refresh progress). Consumers subscribe on the
    // concrete bus and spawn the async send so publication never blocks.
    {
        use ferrofin_model::session::SessionMessageType;
        use ferrofin_traits::localization::LocalizationManager as Localizer;
        let forward = |bus: &FerrofinEventManager,
                       event: &'static str,
                       message_type: SessionMessageType,
                       admin_only: bool| {
            let sessions = Arc::clone(&sessions);
            bus.subscribe(
                event,
                Arc::new(move |payload: &str| {
                    let sessions = Arc::clone(&sessions);
                    let payload = payload.to_owned();
                    // In the publisher's span (a scan, a task run, a request):
                    // the push is the tail of its work, and a root per event
                    // would be a trace per progress report.
                    tokio::spawn(tracing::Instrument::in_current_span(async move {
                        let result = if admin_only {
                            sessions
                                .send_message_to_admin_sessions(message_type, &payload)
                                .await
                        } else {
                            sessions
                                .send_message_to_all_sessions(message_type, &payload)
                                .await
                        };
                        if let Err(err) = result {
                            tracing::debug!(%err, ?message_type, "failed to push event to sessions");
                        }
                    }));
                    // A client push is best-effort and must never hold up the
                    // publisher (a scan publishes RefreshProgress repeatedly),
                    // so this one stays spawned.
                    ferrofin_core::event_manager::consumer_done()
                }),
            );
        };
        // `LibraryChanged` is never forwarded from the bus: the notifier
        // delivers it to each user's sessions, filtered to what they may see.
        // Scan % + task completion → the admin dashboard's live displays.
        // The scan reporter already runs independently of item processing.
        // Await its delivery here to preserve start/tick/end ordering; spawning
        // each send independently can resurrect a finished indicator.
        let progress_sessions = Arc::clone(&sessions);
        event_bus.subscribe(
            "RefreshProgress",
            Arc::new(move |payload: &str| {
                let sessions = Arc::clone(&progress_sessions);
                let payload = payload.to_owned();
                Box::pin(async move {
                    sessions
                        .send_message_to_admin_sessions(
                            SessionMessageType::RefreshProgress,
                            &payload,
                        )
                        .await
                })
            }),
        );
        forward(
            &event_bus,
            "TaskCompleted",
            SessionMessageType::ScheduledTaskEnded,
            true,
        );
        forward(
            &event_bus,
            ferrofin_traits::events::PLUGIN_INSTALLATION_CANCELLED,
            SessionMessageType::PackageInstallationCancelled,
            true,
        );

        // Session start/end also land in the dashboard's activity feed — the
        // bulk of what Jellyfin's feed shows (port of the SessionStartedLogger
        // / SessionEndedLogger event consumers). `template` formats the entry's
        // name from the user and the device, in the server UI culture.
        let log_session_event =
            |bus: &FerrofinEventManager,
             event: &'static str,
             type_: &'static str,
             template: fn(&dyn Localizer, &str, &str) -> String| {
                let activity = Arc::clone(&activity);
                let localization = Arc::clone(&localization);
                bus.subscribe(
                    event,
                    Arc::new(move |payload: &str| {
                        let Ok(session) =
                            serde_json::from_str::<ferrofin_model::dto::SessionInfoDto>(payload)
                        else {
                            return ferrofin_core::event_manager::consumer_done();
                        };
                        // A session with no user (an API key client) writes nothing,
                        // matching upstream's user-scoped loggers.
                        let Some(user_name) = session.user_name.filter(|n| !n.is_empty()) else {
                            return ferrofin_core::event_manager::consumer_done();
                        };
                        let user_id = (!session.user_id.is_nil()).then_some(session.user_id);
                        let device = session.device_name.unwrap_or_default();
                        let entry = ferrofin_traits::activity::ActivityLogCreate {
                            name: template(localization.as_ref(), &user_name, &device),
                            type_: type_.to_owned(),
                            user_id,
                            // `LabelIpAddressValue`, formatted whatever the
                            // endpoint: a session with none (Quick Connect's)
                            // gets a bare "IP address: ", as upstream's does.
                            short_overview: Some(localization.format_server_localized(
                                "LabelIpAddressValue",
                                &[session.remote_end_point.as_deref().unwrap_or_default()],
                            )),
                            ..Default::default()
                        };
                        let activity = Arc::clone(&activity);
                        // Awaited, not spawned: C# `AuthenticateNewSessionInternal`
                        // awaits `LogSessionActivity` (which raises SessionStarted)
                        // *before* publishing AuthenticationSucceeded, so the two
                        // rows land in that order. A spawned write always lost that
                        // race and showed the dashboard's login pair backwards.
                        // A failed write is logged here at warn rather than returned
                        // to the bus, which logs at error: logins set its volume.
                        Box::pin(async move {
                            if let Err(error) = activity.create_entry(entry).await {
                                tracing::warn!(
                                    %error,
                                    activity_type = type_,
                                    "could not write the activity entry"
                                );
                            }
                            Ok(())
                        })
                    }),
                );
            };
        log_session_event(
            &event_bus,
            "SessionStarted",
            "SessionStarted",
            |l, user, device| l.format_server_localized("UserOnlineFromDevice", &[user, device]),
        );
        log_session_event(
            &event_bus,
            "SessionEnded",
            "SessionEnded",
            |l, user, device| l.format_server_localized("UserOfflineFromDevice", &[user, device]),
        );
        // Port of `AuthenticationSucceededLogger`. It lives here, on the same
        // awaited bus, rather than in the `/Users/AuthenticateByName` handler:
        // C# raises this event from `AuthenticateNewSessionInternal` *after*
        // `LogSessionActivity` has raised `SessionStarted`, so the dashboard's
        // login pair reads SessionStarted then AuthenticationSucceeded. Writing
        // it in the handler put it first. Registering it here also covers the
        // Quick Connect path, which shares the same session-manager call.
        log_session_event(
            &event_bus,
            "AuthenticationSucceeded",
            "AuthenticationSucceeded",
            |l, user, _device| {
                l.format_server_localized("AuthenticationSucceededWithUserName", &[user])
            },
        );
        // Port of `PlaybackStartLogger` / `PlaybackStopLogger`, on the same
        // awaited bus, so every route that reports playback (the obsolete
        // `/PlayingItems/{itemId}` forms included) writes its entry.
        ferrofin_core::playback_activity::subscribe(&event_bus, &activity, &localization);
    }

    // These two maintenance tasks gate on active playback, so they register
    // once the session manager exists (registration order is otherwise inert).
    {
        use ferrofin_core::scheduled_tasks::maintenance as maint_tasks;
        let paths_dyn: Arc<dyn ferrofin_traits::system::ServerApplicationPaths> =
            Arc::clone(&paths) as Arc<_>;
        task_manager.register(Arc::new(maint_tasks::DeleteTranscodeFileTask::new(
            paths_dyn,
            Arc::clone(&sessions),
        )));
        task_manager.register(Arc::new(maint_tasks::OptimizeDatabaseTask::new(
            db.clone(),
            Arc::clone(&sessions),
            Arc::clone(&library),
            Arc::clone(&config_trait),
        )));
    }
    let tv_series: Arc<dyn ferrofin_traits::tv::TvSeriesManager> =
        Arc::new(FerrofinTvSeriesManager::new(
            Arc::clone(&users),
            Arc::clone(&library),
            Arc::clone(&next_up_service),
            Arc::clone(&dto),
            Arc::clone(&config_trait),
        ));
    // Arm the guest capabilities (query-items / write-media-segments /
    // next-up) now that every backing manager exists — plugin load happened
    // earlier, so a guest calling these during load got a clean
    // "not available" error, and the server is not yet serving, so nothing
    // can race the arming.
    wasm_host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        handle: tokio::runtime::Handle::current(),
        library: Arc::clone(&library),
        media_segments: Arc::clone(&media_segments),
        plugins: Arc::clone(&plugins),
        users: Arc::clone(&users),
        user_data: Arc::clone(&user_data),
        dto: Arc::clone(&dto),
        tv: Arc::clone(&tv_series),
        media_streams: Arc::clone(&media_stream_repository),
        lyrics: Arc::clone(&lyrics),
        subtitles: Arc::clone(&subtitles),
        collections: Arc::clone(&collections),
        linked_children: Arc::clone(&linked_children_service),
        similar_items: Arc::clone(&similar_items),
        sessions: Arc::clone(&sessions),
        images: Arc::clone(&image_processor),
        extractor: Arc::new(ferrofin_mediaencoding::FfmpegMediaExtractor::new(
            ffmpeg.ffmpeg.to_string_lossy().into_owned(),
        )),
        // Global decode budget for plugin analysis — operator-tunable
        // (FERROFIN_WASM_ANALYSIS_CONCURRENCY); default a quarter of the
        // cores, at least one: analysis must never starve transcodes.
        analysis: Arc::new(tokio::sync::Semaphore::new(
            config
                .wasm_analysis_concurrency
                .filter(|n| *n > 0)
                .map_or_else(num_cpus_for_analysis, |n| n as usize)
                .max(1),
        )),
    });
    // The analysis driver (offers new items to analyzer plugins) exists
    // only when some loaded plugin declares scan-targets.
    if let Some(task) = wasm_host.analysis_task(&plugins, plugin_offered_items) {
        task_manager.register(task);
    }

    // ---- host + system + auth + quick-connect -----------------------------
    let app_host = Arc::new(
        FerrofinServerApplicationHost::new(
            Arc::clone(&config_trait),
            HostNetworkInfo {
                http_port: ports.0,
                https_port: ports.1,
                listen_with_https: https.is_some(),
                published_server_url: config.published_url.clone(),
                base_url: base_url.clone(),
                // Read live from the network manager attached below; this is
                // only the startup fact.
                enable_published_server_uri_by_request: network
                    .read()
                    .is_ok_and(|network| network.enable_published_server_uri_by_request()),
            },
            config.server_name.clone(),
        )
        .with_network(
            Arc::clone(&network),
            config.bind_addr_explicit.then_some(config.bind_addr),
        ),
    );
    config_mgr.add_configuration_listener(app_host.configuration_listener());
    // A Networking page save that changes the base URL or a port served takes
    // a restart (`ApplicationHost.OnConfigurationUpdated`, for the ports).
    config_mgr.add_configuration_listener(crate::base_url::restart_listener(
        base_url.clone(),
        config.base_url.clone(),
        config.base_url_from_env,
        Arc::clone(&lifecycle),
    ));
    config_mgr.add_configuration_listener(crate::listen::restart_listener(
        ports,
        config.clone(),
        Arc::clone(&lifecycle),
        Arc::downgrade(&config_mgr),
    ));
    app_host.warn_if_published_url_base_path_differs();
    app_host
        .refresh_server_name()
        .await
        .context("failed to refresh advertised server name")?;
    // Where a live stream's buffered file and an in-progress recording are
    // served from (C# `GetApiUrlForLocalAccess()`), asked per stream: the
    // bound listener and the live network settings, never the published URL.
    live_tv_impl.set_local_api_access(Arc::clone(&app_host) as Arc<_>);
    let app_host_trait: Arc<dyn ferrofin_traits::system::ServerApplicationHost> =
        Arc::clone(&app_host) as Arc<_>;

    let system: Arc<dyn ferrofin_traits::system::SystemManager> = Arc::new(
        FerrofinSystemManager::new(
            Arc::clone(&app_host_trait),
            Arc::clone(&config_trait),
            Arc::clone(&paths),
            Arc::clone(&lifecycle),
            SystemHostFacts {
                // Report the emulated Jellyfin API version (clients gate on this), not
                // Ferrofin's own crate version — see JELLYFIN_API_VERSION.
                version: Some(JELLYFIN_API_VERSION.to_owned()),
                product_name: Some(ferrofin_core::application_host::PRODUCT_NAME.to_owned()),
                system_id: Some(server_id.clone()),
                package_name: Some(PACKAGE_NAME.to_owned()),
                transcoding_temp_path: None,
            },
        )
        .with_installation_manager(Arc::clone(&plugins))
        .with_library_storage(Arc::new(VirtualFolderStorage(Arc::clone(&virtual_folders))))
        .with_database(db.clone()),
    );

    // The auth service wraps an owned concrete authorization context, so build
    // that concrete value, clone it into the service, and box the other for the
    // `auth_context` slot.
    let auth_context_concrete = FerrofinAuthorizationContext::new(
        db.clone(),
        Arc::clone(&users),
        Arc::clone(&app_host_trait),
        Arc::clone(&config_trait),
        server_id.clone(),
        crate::service_version(),
    )
    .with_auth_cache(Arc::clone(&auth_cache));
    let auth_service: Arc<dyn ferrofin_traits::net::AuthService> =
        Arc::new(FerrofinAuthService::new(auth_context_concrete.clone()));
    let auth_context: Arc<dyn ferrofin_traits::net::AuthorizationContext> =
        Arc::new(auth_context_concrete);

    let quick_connect: Arc<dyn ferrofin_traits::security::QuickConnect> = {
        let manager = FerrofinQuickConnect::with_pending_limits(
            Arc::clone(&config_trait),
            Arc::clone(&sessions),
            config.quick_connect_pending_per_ip.unwrap_or(0) as usize,
            config.quick_connect_pending_total.unwrap_or(0) as usize,
        );
        // On PostgreSQL the pairing requests are shared rows (HA-04); SQLite
        // stays single-process.
        if db.backend() == ferrofin_db::sql::Backend::Postgres {
            Arc::new(manager.with_cluster(db.clone()))
        } else {
            Arc::new(manager)
        }
    };

    // Clone the collaborators the media-encoding pair needs before they are
    // moved into `AppState::new` below.
    let me_media_sources = Arc::clone(&media_sources);
    let me_media_encoder = Arc::clone(&media_encoder);
    let me_config = Arc::clone(&config_trait);
    let me_path_manager = Arc::clone(&path_manager);
    // The transcode planner resolves item/library display names for its logs.
    let me_library = Arc::clone(&library);
    // The master playlist lists the item's trickplay tile streams.
    let me_trickplay = Arc::clone(&trickplay);
    // A killed transcode releases the live stream it was reading.
    let me_sessions = Arc::clone(&sessions);
    // SyncPlay resolves each member's library access; it is built after the
    // state below, which takes ownership of these.
    let sync_play_users = Arc::clone(&users);
    let sync_play_library = Arc::clone(&library);

    // The policy, library and tuner-presence row caches (ferrofin_db::row_cache), on only now: the
    // boot repairs above write those rows outside the managers that invalidate them.
    db.enable_row_cache(
        config
            .row_cache_ttl_secs
            .map_or(ferrofin_db::row_cache::ROW_CACHE_TTL, |secs| {
                std::time::Duration::from_secs(secs.into())
            }),
    );

    // ---- assemble (33 managers, in AppState::new field order) -------------
    let state = AppState::new(
        library,
        users,
        user_views,
        user_data,
        media_sources,
        sessions,
        system,
        app_host_trait,
        Arc::clone(&config_trait),
        providers,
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
    );

    let state = state.with_request_culture(&server_config.ui_culture)?;

    // ---- media-encoding pair (real transcode/HLS + attachments) -----------
    // Replace the disabled stubs `AppState::new` installed with the
    // ffmpeg-backed transcode/HLS chain and the real attachment extractor.
    // Called before the state is cloned/shared (mirrors the C# Autofac
    // registration of ITranscodeManager/IDynamicHlsPlaylistGenerator +
    // IAttachmentExtractor).
    let (hls, attachments, subtitle_encoder) = build_media_encoding(
        me_media_sources,
        me_media_encoder,
        me_config,
        Arc::clone(&paths),
        me_path_manager,
        ffmpeg,
        crate::media_encoding::MediaEncodingExtras {
            // Transcode logs resolve item/series/library names through the library.
            library: Some(me_library),
            vaapi_prober: Some(vaapi_prober),
            virtual_folders: Some(Arc::clone(&virtual_folders)),
            trickplay: Some(me_trickplay),
            sessions: Some(me_sessions),
            // Remux playlists are cut on the stored or extracted keyframes.
            keyframes: Some(Arc::clone(&keyframe_repository)),
            transcode_limits: TranscodeLimits {
                server: config.max_transcodes,
                per_user: config.max_transcodes_per_user,
            },
            input_analysis: ferrofin_mediaencoding::encoder::media_encoder::InputAnalysis {
                analyze_duration: config.ffmpeg_analyze_duration,
                probe_size: config.ffmpeg_probe_size,
            },
            cluster_db: (db.backend() == ferrofin_db::sql::Backend::Postgres).then(|| db.clone()),
        },
    );
    subscribe_transcode_keep_alive(&event_bus, &hls);
    let state = state
        .with_media_encoding(hls, attachments)
        .with_subtitle_encoder(subtitle_encoder)
        // The playback negotiation asks the probed ffmpeg's encoders
        // (`MediaEncoder` as `ITranscoderSupport`).
        .with_encoder_support(Arc::new(ffmpeg.capabilities.clone()));

    // One-shot: carry Jellyfin's Live TV configuration across on adoption.
    // Ferrofin keeps tuners and listing providers in the database rather than a
    // config file, so nothing else would pick them up — and with no tuner
    // configured Live TV is OFF (`live_tv_enabled_for`), which means adopting a
    // server that had Live TV would silently lose the tuner, the guide and the
    // view. It stays after the timer import above, which reads its marker as
    // "a Ferrofin booted this database before".
    match ferrofin_core::live_tv_import::import_live_tv_config(
        db,
        std::path::Path::new(&paths.configuration_directory_path()),
    )
    .await
    {
        Ok(0) => {}
        Ok(rows) => tracing::info!(rows, "imported jellyfin's live tv configuration"),
        Err(err) => {
            converted = false;
            tracing::warn!(%err, "live tv configuration import failed; live tv starts unconfigured");
        }
    }

    // The host and HTTP policy share one network manager, constructed above.
    let state = state
        .with_network(network)
        .with_configuration_validator(
            "encoding",
            Arc::new(
                ferrofin_mediaencoding::configuration::store::EncodingConfigurationStore::default(),
            ),
        )
        .with_committed_configuration_check(certificate_check);

    // ---- virtual-folder (library-structure) store -------------------------
    // The `/Library/VirtualFolders*` + `/Library/PhysicalPaths` admin surface is
    // filesystem-backed: each library is a directory under `DefaultUserViewsPath`
    // (`.mblink` shortcuts + `options.json`). Replace the disabled stub
    // `AppState::new` installed with the real filesystem-backed manager rooted
    // there (mirrors the C# `ILibraryManager` virtual-folder methods).
    let state = state.with_virtual_folders(Arc::clone(&virtual_folders));

    // Image serving runs through the real `image`-crate processor so
    // `maxWidth`/`format`/… requests resize/convert instead of serving the original.
    let state = state.with_image_processor(Arc::clone(&image_processor));

    // `/health` and `/health/ready` check the database, as upstream's
    // `DbContextFactoryHealthCheck` does; the HA design adds the schema's
    // compatibility level and the pod's lifecycle role (HA-10, section 7.3).
    let health_db = db.clone();
    let schema_db = db.clone();
    let role_lifecycle = Arc::clone(&lifecycle_concrete);
    let mut health_checkers: Vec<Arc<dyn ferrofin_health::HealthChecker>> = vec![
        Arc::new(ferrofin_health::FnChecker::new("database", move || {
            let db = health_db.clone();
            async move {
                match tokio::time::timeout(READINESS_CHECK_TIMEOUT, db.can_connect()).await {
                    Ok(result) => result.map_err(|e| e.to_string()),
                    Err(_) => Err("database check timed out".to_owned()),
                }
            }
        })),
        Arc::new(ferrofin_health::FnChecker::new("schema", move || {
            let db = schema_db.clone();
            async move {
                let level = match tokio::time::timeout(
                    READINESS_CHECK_TIMEOUT,
                    ferrofin_db::schema_compat::level_of(&db),
                )
                .await
                {
                    Ok(Ok(level)) => level,
                    Ok(Err(err)) => {
                        return Err(format!("schema compatibility unreadable: {err}"));
                    }
                    Err(_) => return Err("schema compatibility check timed out".to_owned()),
                };
                if ferrofin_db::schema_compat::is_compatible(level) {
                    Ok(())
                } else {
                    Err(format!(
                        "schema compatibility level {level} is outside {}..={}",
                        ferrofin_db::schema_compat::MIN_SCHEMA_COMPAT,
                        ferrofin_db::schema_compat::MAX_SCHEMA_COMPAT
                    ))
                }
            }
        })),
        Arc::new(ferrofin_health::FnChecker::new("role", move || {
            let role = role_lifecycle.role();
            async move {
                if role == ProcessRole::Serving {
                    Ok(())
                } else {
                    Err(format!("instance role is {role:?}"))
                }
            }
        })),
    ];
    health_checkers.shrink_to_fit();
    let state = state.with_health_checkers(health_checkers);

    // Replace the `NoopLibraryMonitor` default with the webhook-driven monitor
    // built above, so `POST /Library/*/{Added,Updated}` actually refreshes.
    let state = state
        .with_library_monitor(library_monitor)
        .with_configuration_write_lock(configuration_write_lock)
        .with_intro_skipper_store(intro_skipper)
        .with_intro_skipper_analysis(intro_skipper_analysis);

    // ---- plugin manager ---------------------------------------------------
    // Backs `/Plugins/*`, `/Packages/*`, and `/Repositories` over the plugin
    // registry built above (the compiled-in plugins, OpenSubtitles among them,
    // and the WASM plugins the host loaded). The manager persists the repository
    // list and per-plugin configuration under `{config}/plugins/` and stages WASM
    // installs for the next start; `docs/EXTENSIONS.md` describes the two tiers.
    let state = state.with_plugins(Arc::clone(&plugins));

    // ---- Ferrofin settings -----------------------------------------------
    // `GET /Ferrofin/Settings`: the bootstrap configuration this lifetime runs
    // with and where each value comes from, and the settings stored in the
    // server configuration, while the Ferrofin plugin is enabled in the plugin
    // manager.
    let state = state.with_server_settings(Arc::new(
        crate::settings::FerrofinServerSettings::new(
            config.clone(),
            Arc::clone(&lifecycle),
            Arc::clone(&plugins),
            Arc::clone(&config_trait),
        )
        .with_network(started_network),
    ));

    // ---- SyncPlay ---------------------------------------------------------
    // The SyncPlay manager shares the session message bus (created with the
    // session manager above) to deliver group commands to member sockets.
    let sync_play_core = Arc::new({
        let manager = ferrofin_core::FerrofinSyncPlayManager::new(Arc::clone(&session_bus))
            // So a group whose queue a user cannot see is hidden from them and
            // refuses their join (C# `Group.HasAccessToPlayQueue`).
            .with_library_access(sync_play_users, sync_play_library);
        // On PostgreSQL the groups are shared rows (HA-03); SQLite stays
        // single-process.
        if db.backend() == ferrofin_db::sql::Backend::Postgres {
            manager.with_cluster(db.clone())
        } else {
            manager
        }
    });
    let sync_play: Arc<dyn ferrofin_traits::stubs::SyncPlayManager> =
        Arc::clone(&sync_play_core) as _;
    // A session that ended (its last socket closed, or it logged out) leaves its
    // SyncPlay group — port of `SyncPlayManager.OnSessionEnded`. Without it the
    // group keeps a participant that can never receive another command, and the
    // registry's session→group map keeps an entry nothing will ever remove.
    {
        let sync_play = sync_play_core;
        event_bus.subscribe(
            "SessionEnded",
            Arc::new(move |payload: &str| {
                let Ok(session) =
                    serde_json::from_str::<ferrofin_model::dto::SessionInfoDto>(payload)
                else {
                    return ferrofin_core::event_manager::consumer_done();
                };
                let Some(session_id) = session.id.filter(|id| !id.is_empty()) else {
                    return ferrofin_core::event_manager::consumer_done();
                };
                let member = ferrofin_traits::stubs::SyncPlaySession {
                    session_id,
                    user_id: session.user_id,
                    user_name: session.user_name,
                };
                // Inline, so it runs in the publisher's span.
                sync_play.session_ended(&member);
                ferrofin_core::event_manager::consumer_done()
            }),
        );
    }
    // ---- File Transformation pipeline --------------------------------------
    // The registry the static `/web` mount consults per request. The Intro
    // Skipper's skip-button patch for `main.jellyfin.bundle.js` is its
    // compiled-in registration (the upstream plugin registers it via .NET
    // reflection); both transformers self-gate on their plugin's enabled flag
    // and configuration, so dashboard toggles apply live.
    let file_transformation_service = Arc::new(
        ferrofin_extensions::file_transformation::WebFileTransformationService::new(
            Arc::clone(&plugins),
            Arc::clone(&app_host) as Arc<_>,
        ),
    );
    // A save of the admin-defined transformations applies from the next request.
    ferrofin_extensions::file_transformation::subscribe(&event_bus, &file_transformation_service);
    let file_transformations: Arc<dyn ferrofin_traits::plugins::FileTransformationService> =
        file_transformation_service;
    ferrofin_extensions::file_transformation::register_skip_button_transformer(
        file_transformations.as_ref(),
        Arc::clone(&plugins),
    )
    .await;
    // Runtime (WASM) plugins' declared web transforms, each applied only
    // while its plugin is enabled; the WIT trust note applies (client-side
    // injection).
    wasm_host
        .register_web_transforms(&file_transformations, &plugins)
        .await;

    // ---- playback-decision metrics (feeds the benchmark suite) -------------
    let playback_metrics: Arc<dyn ferrofin_traits::metrics::PlaybackMetrics> =
        Arc::new(ferrofin_core::FerrofinPlaybackMetrics::with_queue_depth(
            db.clone(),
            config.playback_metrics_queue.unwrap_or(0) as usize,
        ));

    // The runtime plugins' URL space (`/Plugins/{id}/web/…`).
    let plugin_routes: Arc<dyn ferrofin_traits::plugins::PluginRequestHandler> = Arc::new(
        ferrofin_wasm::WasmRequestDispatcher::new(&wasm_host, Arc::clone(&plugins)),
    );
    // The LDAP-Auth extension's service behind the `/Ldap/*` routes. It reads
    // the plugin's enabled flag and configuration through the plugin manager,
    // so the routes answer 404 while the plugin is disabled or unregistered
    // (`FERROFIN_DISABLE_EXTENSIONS`).
    let ldap: Arc<dyn ferrofin_traits::ldap::LdapManager> =
        Arc::new(ferrofin_extensions::ldap_auth::LdapAuthService::new(
            Arc::clone(&plugins),
            Arc::new(ferrofin_extensions::ldap_auth::directory::Ldap3Directory::default()),
        ));
    // The Single Sign-On extension's service behind the `/sso` routes, gated
    // the same way. Its callback URLs fall back to the published URL, never
    // to a request's Host header. It finds or creates the account a sign-in
    // ends at through the extensions' user manager and identity links, opens
    // its session through the session manager, ties a link flow to the
    // session that started it through the devices holding the tokens, and
    // writes a refused sign-in and each link change to the activity log; a
    // native app's Quick Connect code it approves through the Quick Connect
    // manager. These exist only long after the extension context, so they
    // come from the state, not from it.
    let sso: Arc<dyn ferrofin_traits::sso::SsoManager> = Arc::new(
        ferrofin_extensions::sso::SsoService::new(
            Arc::clone(&plugins),
            Arc::clone(&extension_cx.users),
            Arc::clone(&extension_cx.external_identities),
            Arc::clone(&state.sessions),
            Arc::clone(&state.activity),
            Arc::clone(&state.localization),
            config.published_url.clone(),
        )
        .with_quick_connect(Arc::clone(&state.quick_connect))
        // A `picture` claim's URL is downloaded under the image limits.
        .with_remote_images(Arc::clone(&extension_cx.remote_images)),
    );
    // The backup engine behind `/Backup*`: archives come from and go back to
    // the live application paths, and each manifest records this release.
    let backup_paths: Arc<dyn ferrofin_traits::system::ServerApplicationPaths> =
        Arc::clone(&paths) as Arc<_>;
    let backup: Arc<dyn ferrofin_traits::backup::BackupService> =
        Arc::new(ferrofin_core::backup::FerrofinBackupService::new(
            backup_paths,
            Arc::clone(&state.library),
            Arc::clone(&state.system),
            Arc::clone(&lifecycle),
            db.backend(),
            ferrofin_health::RELEASE_VERSION,
        ));
    let state = state
        .with_plugin_request_handler(plugin_routes)
        .with_session_bus(Arc::clone(&session_bus))
        .with_sync_play(sync_play)
        .with_live_tv(live_tv)
        .with_file_transformations(Arc::clone(&file_transformations))
        .with_merge_versions(merge_versions)
        .with_ldap(ldap)
        .with_javascript_injector(javascript_injector)
        .with_sso(sso)
        .with_backup(backup)
        .with_playback_metrics(playback_metrics);

    // Intro Skipper's projection worker (12.0's hosted `SegmentChange`):
    // publishes the segment changes journaled before this start, then what
    // later publishes leave pending. Boot never waits for it, and it never
    // ends, so it starts with the other endless tasks at the end.
    let projections = Arc::clone(&state.intro_skipper_analysis);
    background.push(tokio::spawn(tracing::Instrument::instrument(
        async move { projections.run_projections().await },
        tracing::info_span!(
            parent: None,
            "intro_skipper_projections",
            task = "intro_skipper_projections",
            trigger = "startup"
        ),
    )));

    // The timers created and cancelled, by a request or by the guide refresh,
    // reach the users who may use Live TV (upstream's `RecordingNotifier`).
    // Endless too, so started here.
    background.push(tokio::spawn(tracing::Instrument::instrument(
        live_tv_impl.relay_timer_events(Arc::clone(&state.sessions)),
        tracing::info_span!(
            parent: None,
            "timer_event_relay",
            task = "timer_event_relay",
            trigger = "startup"
        ),
    )));

    // Establishing the watches is a FILESYSTEM WALK, not a registration: an
    // inotify recursive watch adds one kernel watch per directory under every
    // library root, so its cost scales with the library's directory count and
    // with how slow that filesystem is (measured on warm tmpfs: 10 ms at 1,000
    // directories, 21 ms at 5,000, 60 ms at 20,000 — a cold network mount is
    // far worse). Awaiting it here put that walk *before* the listener binds,
    // where every millisecond is a client getting connection-refused rather
    // than a slow response.
    //
    // Nothing needs the watches to exist before the server serves: they only
    // feed realtime change detection, which is already blind for the whole of
    // boot, and a change arriving during the walk is picked up by the next
    // scheduled scan exactly as one arriving a moment earlier would be. So it
    // is spawned and boot continues. The same holds after a library-structure
    // change, so the restart it asks for runs on this task too, and the
    // request answers first. It is a background task like the event pump, so
    // an in-process restart's teardown stops the walk rather than letting the
    // old lifetime keep adding watches (upstream's `ApplicationStopping`
    // disposes the monitor). Started last, as the network-change monitor
    // below is: it never ends on its own, and a restart asked for before it
    // runs waits for it.
    background.push(tokio::spawn(tracing::Instrument::instrument(
        monitor_lifecycle.run(),
        // The first start and each restart have spans of their own.
        tracing::info_span!(parent: None, "library_monitor", task = "library_monitor"),
    )));
    // `DetectNetworkChange`: the OS's network changes refresh the shared
    // network manager for this lifetime (upstream subscribes in the
    // `NetworkManager` constructor and unsubscribes in `Dispose`). Started
    // last: a `background` handle dropped by an early return would not stop
    // a task that never ends on its own.
    if let Some(source) = network_changes {
        background.extend(start_network_change_monitor(source, &changing_network));
    }
    // Last of `build_app_state`, after every start-time conversion and import
    // above (keep it last): the export takes this data directory only once a start
    // of the exporting build has recorded it (gl-1910), and only a start where
    // every one succeeded records it. One where one failed removes the record
    // an earlier start left, so the export refuses until a start gets through
    // them all (gl-1952).
    if converted {
        if let Err(err) = db.record_started(ferrofin_health::build_version()).await {
            tracing::warn!(%err, "could not record this start; an export will refuse the data directory until a start records it");
        }
    } else if let Err(err) = db.clear_started().await {
        tracing::warn!(%err, "could not remove the record of an earlier start; an export may take the data directory without the start-time conversion that failed");
    } else {
        tracing::warn!(
            "a start-time conversion failed (warned above); an export will refuse the data directory until a start gets through them all"
        );
    }

    Ok(WiredApp {
        server_id,
        discovery_enabled,
        state,
        app_host,
        file_transformations,
        lifecycle: lifecycle_concrete,
        background,
        task_manager,
        https,
        base_url,
        configuration: config_mgr,
    })
}

use uuid::Uuid;

/// The per-user fan-out for `LibraryChanged` (`LibraryChangedNotifier`'s
/// `ISessionManager` + `ILibraryManager` collaborators).
///
/// "Which libraries can this user see" is `ItemRepository::visible_library_ids`
/// — the per-user gate itself. NOT `UserViewManager::get_user_views`, which
/// returns every collection folder and leaves the filtering to the query
/// pipeline: asking that one would have made this filter a no-op that still
/// read like a filter.
///
/// Neither collaborator is on the library manager's ownership ring (library
/// manager owns the notifier, notifier owns this audience), so a strong handle
/// back would have closed the ring and leaked both for the process lifetime.
struct SessionLibraryAudience {
    sessions: Arc<dyn ferrofin_traits::session::SessionManager>,
    users: Arc<dyn ferrofin_traits::library::UserManager>,
    items: Arc<dyn ferrofin_traits::persistence::ItemRepository>,
    persistence: Arc<dyn ferrofin_traits::persistence::ItemPersistenceService>,
    /// `IsVisibleStandalone`, for which changed items each user is told about.
    visibility: Arc<ferrofin_core::item_visibility::ItemVisibility>,
}

#[async_trait::async_trait]
impl ferrofin_traits::events::LibraryChangeAudience for SessionLibraryAudience {
    async fn active_user_ids(&self) -> Result<Vec<Uuid>, ferrofin_traits::error::ServiceError> {
        // The session table itself (`_sessionManager.Sessions`): only the
        // user ids are read, so no session DTO is copied out.
        let sessions = self.sessions.get_session_summaries().await?;
        let mut seen = std::collections::HashSet::new();
        Ok(sessions
            .into_iter()
            .map(|s| s.user_id)
            .filter(|id| !id.is_nil() && seen.insert(*id))
            .collect())
    }

    async fn visible_library_ids(
        &self,
        user_id: Uuid,
    ) -> Result<Vec<Uuid>, ferrofin_traits::error::ServiceError> {
        // A user that no longer exists gets told nothing, rather than
        // everything.
        let Some(user) = self.users.get_user_by_id(user_id).await? else {
            return Ok(Vec::new());
        };
        self.items.visible_library_ids(&user).await
    }

    async fn library_top_parents(
        &self,
        libraries: &[Uuid],
    ) -> Result<Vec<Uuid>, ferrofin_traits::error::ServiceError> {
        let mut tops = Vec::with_capacity(libraries.len() * 2);
        for &library in libraries {
            match self.persistence.library_top_parents(library).await? {
                Some(ids) => tops.extend(ids),
                None => tops.push(library),
            }
        }
        Ok(tops)
    }

    async fn visible_item_ids(
        &self,
        user_id: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<Uuid>, ferrofin_traits::error::ServiceError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let Some(user) = self.users.get_user_by_id(user_id).await? else {
            return Ok(Vec::new());
        };
        // An id whose row is gone has nothing to be visible through.
        let rows = self.items.retrieve_items(ids).await?;
        let verdicts = self.visibility.visible(&rows, &user, true).await?;
        Ok(rows
            .iter()
            .zip(verdicts)
            .filter(|(_, visible)| *visible)
            .filter_map(|(row, _)| Uuid::parse_str(&row.id).ok())
            .collect())
    }

    async fn deliver(
        &self,
        user_id: Uuid,
        payload: &str,
    ) -> Result<(), ferrofin_traits::error::ServiceError> {
        self.sessions
            .send_message_to_user_sessions(
                &[user_id],
                ferrofin_model::session::SessionMessageType::LibraryChanged,
                payload,
            )
            .await
    }
}

/// `FERROFIN_TRICKPLAY_CONCURRENCY` against its auto value, the image-encoding
/// pool size that already bounds trickplay's ffmpeg processes: unset (auto, or
/// zero/negative) and anything above it resolve to it.
fn trickplay_concurrency(configured: Option<u32>, auto: usize) -> usize {
    match configured.and_then(|n| usize::try_from(n).ok()) {
        Some(n) if n <= auto => n,
        Some(n) => {
            tracing::warn!(
                configured = n,
                auto,
                "trickplay concurrency is above the image-encoding limit; using auto"
            );
            auto
        }
        None => auto,
    }
}

/// C# ImageProcessor / MediaEncoder constructor rule: nonpositive means CPU count.
fn parallel_image_encoding_limit(setting: i32, processors: u32) -> usize {
    usize::try_from(setting)
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or_else(|| usize::try_from(processors).unwrap_or(1).max(1))
}

/// Tells the OpenSubtitles provider of every save of its plugin's settings,
/// as `OpenSubtitlesPlugin`'s `ConfigurationChanged` handler tells the
/// downloader: its login and login backoff are dropped.
fn subscribe_opensubtitles(
    bus: &FerrofinEventManager,
    provider: &Arc<ferrofin_providers::OpenSubtitlesProvider>,
) {
    let provider = Arc::clone(provider);
    bus.subscribe(
        ferrofin_core::plugin_manager::PLUGIN_CONFIGURATION_CHANGED,
        Arc::new(move |payload: &str| {
            let id = serde_json::from_str::<serde_json::Value>(payload)
                .ok()
                .and_then(|v| uuid::Uuid::parse_str(v.get("Id")?.as_str()?).ok());
            if id == Some(ferrofin_providers::opensubtitles::PLUGIN_ID) {
                provider.configuration_changed();
            }
            ferrofin_core::event_manager::consumer_done()
        }),
    );
}

/// Keeps a session's transcode alive while its position advances on its own
/// (C# `TranscodeManager.OnPlaybackProgress` for an automated progress). A
/// client's own report does so in its handler. Holds `hls` weakly: it reports
/// to the sessions, which publish here.
fn subscribe_transcode_keep_alive(
    bus: &FerrofinEventManager,
    hls: &Arc<dyn ferrofin_traits::media_encoding::HlsStreamManager>,
) {
    let hls = Arc::downgrade(hls);
    bus.subscribe(
        "PlaybackProgress",
        Arc::new(move |payload: &str| {
            let (Some(hls), Some(id)) = (hls.upgrade(), automated_play_session(payload)) else {
                return ferrofin_core::event_manager::consumer_done();
            };
            // Only an unpaused session advances on its own.
            Box::pin(async move { hls.ping_transcoding_job(&id, Some(false)).await })
        }),
    );
}

/// The play session a `PlaybackProgress` payload names, when the progress is
/// automated.
fn automated_play_session(payload: &str) -> Option<String> {
    let event = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    let id = event.get("PlaySessionId")?.as_str()?;
    (event.get("IsAutomated")?.as_bool()? && !id.trim().is_empty()).then(|| id.to_owned())
}

/// Feeds the Intro Skipper's automatic analysis from the event bus (its
/// `Entrypoint` subscribes to `ILibraryManager.ItemAdded`/`ItemUpdated`/
/// `ItemRemoved`, and the plugin to its `ConfigurationChanged`). Each event is
/// handed over on its own task, so the publisher never waits on analysis
/// bookkeeping.
fn subscribe_intro_skipper(
    bus: &FerrofinEventManager,
    analysis: &Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperAnalysis>,
) {
    let ids = |list: &[String]| -> Vec<uuid::Uuid> {
        list.iter()
            .filter_map(|id| uuid::Uuid::parse_str(id).ok())
            .collect()
    };
    let changes = Arc::clone(analysis);
    bus.subscribe(
        ferrofin_core::library_changed_notifier::ITEMS_CHANGED,
        Arc::new(move |payload: &str| {
            let info =
                serde_json::from_str::<ferrofin_model::entities_media::LibraryUpdateInfo>(payload);
            if let Err(err) = &info {
                tracing::debug!(%err, "intro skipper: unreadable ItemsChanged payload");
            }
            if let Ok(info) = info {
                let analysis = Arc::clone(&changes);
                let (added, updated, removed) = (
                    ids(&info.items_added),
                    ids(&info.items_updated),
                    ids(&info.items_removed),
                );
                tokio::spawn(tracing::Instrument::in_current_span(async move {
                    analysis.items_changed(&added, &updated, &removed).await;
                }));
            }
            ferrofin_core::event_manager::consumer_done()
        }),
    );
    let settings = Arc::clone(analysis);
    bus.subscribe(
        ferrofin_core::plugin_manager::PLUGIN_CONFIGURATION_CHANGED,
        Arc::new(move |payload: &str| {
            let id = serde_json::from_str::<serde_json::Value>(payload)
                .ok()
                .and_then(|v| {
                    v.get("Id")?
                        .as_str()
                        .and_then(|id| uuid::Uuid::parse_str(id).ok())
                });
            if id.is_none() {
                tracing::debug!(
                    payload,
                    "intro skipper: unreadable PluginConfigurationChanged payload"
                );
            }
            if let Some(id) = id {
                let analysis = Arc::clone(&settings);
                tokio::spawn(tracing::Instrument::in_current_span(async move {
                    analysis.plugin_configuration_changed(id).await;
                }));
            }
            ferrofin_core::event_manager::consumer_done()
        }),
    );
}

/// The sort-name lists of `config` (`SortRemoveWords`, `SortRemoveCharacters`,
/// `SortReplaceCharacters`), as every sort-name derivation reads them.
fn sort_rules(
    config: &ferrofin_model::configuration::ServerConfiguration,
) -> ferrofin_util::sort_name::SortRules {
    ferrofin_util::sort_name::SortRules {
        remove_words: config.sort_remove_words.clone(),
        remove_characters: config.sort_remove_characters.clone(),
        replace_characters: config.sort_replace_characters.clone(),
    }
}

/// The host a tuner's images may come from: its URL's, with the scheme an
/// HDHomeRun's leaves out (`HdHomerunHost.GetApiUrl`). `None` for an M3U
/// tuner read from a file.
fn tuner_host(info: &ferrofin_model::live_tv::TunerHostInfo) -> Option<String> {
    let url = if info
        .type_
        .as_deref()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("hdhomerun"))
    {
        ferrofin_livetv::hdhomerun::host::get_api_url(info).ok()?
    } else {
        info.url.clone()?
    };
    ferrofin_providers::destination::url_host(&url)
}

/// The server's stable id (`ApplicationHost.SystemId`), persisted across
/// restarts. Jellyfin persists its SystemId and the web client keys stored
/// sessions by it, so regenerating it on every boot breaks reconnect:
/// `ServerConnections.getApiClient` throws on the now-unknown id and the UI
/// dies with a black screen.
///
/// In order:
/// - Ferrofin's own `{config}/system_id`, once written, so an id clients
///   already know never changes;
/// - on the first boot over an adopted Jellyfin install, Jellyfin's
///   `{DataPath}/device.txt`, used as stored when it parses as a GUID
///   (`DeviceId.GetCachedId`), so clients keep recognising the server;
/// - otherwise a new N-format GUID (`DeviceId.GetNewId`).
///
/// The choice is written to `system_id` through a temporary file and a
/// rename, so a crash cannot leave an empty file behind.
// ponytail: a plain id file, not a new field threaded through the config manager.
async fn load_server_id(
    config_dir: &std::path::Path,
    data_path: &std::path::Path,
) -> anyhow::Result<String> {
    let id_path = config_dir.join("system_id");
    // An id clients know is never replaced because its file could not be read
    // this once: only a missing or empty file lets a new one be chosen.
    match tokio::fs::read_to_string(&id_path).await {
        Ok(stored) if !stored.trim().is_empty() => return Ok(stored.trim().to_owned()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("failed to read {}", id_path.display()));
        }
    }
    let device_id_path = data_path.join("device.txt");
    // Kept as stored once it parses, like `GetCachedId`; trimmed (and a BOM
    // dropped, as `File.ReadAllText` drops it) so a stray newline never
    // reaches the `Id` clients see. The server never writes Jellyfin's file
    // (a minted id lives in `system_id` alone); `export-jellyfin` writes it
    // into its output.
    let adopted = match tokio::fs::read_to_string(&device_id_path).await {
        Ok(value) => {
            let value = value.trim_start_matches('\u{feff}').trim();
            if uuid::Uuid::try_parse(value).is_ok() {
                Some(value.to_owned())
            } else {
                tracing::warn!(
                    path = %device_id_path.display(),
                    "invalid value in Jellyfin's device id file; minting a new server id"
                );
                None
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            tracing::warn!(
                path = %device_id_path.display(),
                error = %e,
                "could not read Jellyfin's device id file; minting a new server id"
            );
            None
        }
    };
    let adopted_jellyfin_id = adopted.is_some();
    let id = adopted.unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    tokio::fs::create_dir_all(config_dir)
        .await
        .context("failed to create the config directory for system_id")?;
    let staged = config_dir.join("system_id.tmp");
    {
        use tokio::io::AsyncWriteExt as _;
        let mut file = tokio::fs::File::create(&staged)
            .await
            .context("failed to create system_id.tmp")?;
        file.write_all(id.as_bytes())
            .await
            .context("failed to write system_id.tmp")?;
        file.sync_all()
            .await
            .context("failed to sync system_id.tmp")?;
    }
    tokio::fs::rename(&staged, &id_path)
        .await
        .context("failed to move system_id.tmp into place")?;
    if adopted_jellyfin_id {
        tracing::info!(
            path = %device_id_path.display(),
            "adopted Jellyfin's server id from its device id file"
        );
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ferrofin_core::system_manager::LibraryStorageProvider as _;

    /// Each compiled-in plugin's number members as `(doubles, ints)`, from its
    /// `PluginConfiguration.cs`: Jellyfin v12.4's
    /// `MediaBrowser.Providers/Plugins/*/Configuration`, intro-skipper 12.0 at
    /// `e29a760` and jellyfin-plugin-ldapauth at `d11c86a`.
    const NUMBER_MEMBERS: &[(&str, &[&str], &[&str])] = &[
        ("LDAP-Auth", &[], &["LdapPort"]),
        (
            "TMDb",
            &[],
            &[
                "MaxCastMembers",
                "MaxCrewMembers",
                "MissingEpisodeRefreshIntervalDays",
                "SimilarItemsCacheDays",
                "UpcomingEpisodeGracePeriodDays",
            ],
        ),
        ("MusicBrainz", &["RateLimit"], &[]),
        (
            "ListenBrainz Similarity Provider",
            &["RateLimit"],
            &["SimilarItemsCacheDays"],
        ),
        (
            "Intro Skipper",
            &[
                "AdjustWindowInward",
                "AdjustWindowOutward",
                "CreditsEndOffset",
                "CreditsStartOffset",
                "EndSnapThreshold",
                "MaximumTimeSkip",
                "SilenceDetectionMinimumDuration",
            ],
            &[
                "AnalysisLengthLimit",
                "AnalysisPercent",
                "BlackFrameMinimumPercentage",
                "BlackFrameThreshold",
                "IntroEndOffset",
                "IntroStartOffset",
                "InvertedIndexShift",
                "MaxParallelism",
                "MaximumCommercialDuration",
                "MaximumCreditsDuration",
                "MaximumFingerprintPointDifferences",
                "MaximumIntroDuration",
                "MaximumMovieCreditsDuration",
                "MaximumPreviewDuration",
                "MaximumRecapDetectionDuration",
                "MaximumRecapDuration",
                "MinimumCommercialDuration",
                "MinimumCreditsDuration",
                "MinimumIntroDuration",
                "MinimumPreviewDuration",
                "MinimumRecapDetectionDuration",
                "MinimumRecapDuration",
                "ProcessThreads",
                "ScanTimeoutSeconds",
                "SettledSeasonChromaprintConsensusEpisodes",
                "SettledSeasonDelayHours",
                "SilenceDetectionMaximumNoise",
                "SkipButtonVisibleSeconds",
                "SkipbuttonHideDelay",
            ],
        ),
    ];

    /// Every number in a compiled-in plugin's default configuration is written
    /// as its C# member is declared: a `double` with a fraction (`1.0`), an
    /// `int` without. A save refuses a fraction where the default is an integer
    /// (`plugin_manager::bind_number`, gl-2159), so a `double` written `1` would
    /// refuse a valid value, and an `int` written `1.0` would store one its
    /// reader and Jellyfin's plugin cannot read. A number member this list does
    /// not name fails until it is checked against the plugin's C#.
    #[test]
    fn compiled_in_defaults_write_a_double_with_a_fraction() {
        fn numbers(value: &serde_json::Value, path: &str, out: &mut Vec<(String, bool)>) {
            match value {
                serde_json::Value::Number(n) => out.push((path.to_owned(), n.is_f64())),
                serde_json::Value::Object(members) => {
                    for (key, value) in members {
                        let path = if path.is_empty() {
                            key.clone()
                        } else {
                            format!("{path}.{key}")
                        };
                        numbers(value, &path, out);
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        numbers(item, &format!("{path}[]"), out);
                    }
                }
                _ => {}
            }
        }
        let mut plugins = vec![(
            "OpenSubtitles".to_owned(),
            super::OPENSUBTITLES_DEFAULT_CONFIG.to_vec(),
        )];
        plugins.extend(
            ferrofin_providers::builtin_plugins::ALL
                .iter()
                .map(|p| (p.name.to_owned(), p.default_config.as_bytes().to_vec())),
        );
        plugins.extend(
            ferrofin_extensions::builtin_extensions()
                .iter()
                .map(|e| (e.descriptor().name, e.default_config())),
        );
        let mut written = Vec::new();
        for (name, defaults) in plugins {
            let defaults: serde_json::Value =
                serde_json::from_slice(&defaults).expect("a JSON default");
            let mut found = Vec::new();
            numbers(&defaults, "", &mut found);
            written.extend(
                found
                    .into_iter()
                    .map(|(path, fraction)| (name.clone(), path, fraction)),
            );
        }
        let mut declared: Vec<(String, String, bool)> = NUMBER_MEMBERS
            .iter()
            .flat_map(|(name, doubles, ints)| {
                let kind =
                    |fraction| move |m: &&str| ((*name).to_owned(), (*m).to_owned(), fraction);
                doubles
                    .iter()
                    .map(kind(true))
                    .chain(ints.iter().map(kind(false)))
            })
            .collect();
        written.sort();
        declared.sort();
        assert_eq!(
            written, declared,
            "(plugin, member, written with a fraction)"
        );
    }

    /// gl-554: before the configuration manager seeds `network.json` on an
    /// adopted install's first boot, the listeners bound first read
    /// Jellyfin's `network.xml`; one that does not import is the defaults,
    /// and once `network.json` exists it wins.
    #[tokio::test]
    async fn the_listeners_read_an_adopted_network_xml_until_network_json_exists() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = crate::config::Config::test_stub(tmp.path());
        let paths = crate::bootstrap::application_paths(&config);
        let legacy = config.config_dir.join("users").join("named");
        std::fs::create_dir_all(&legacy).expect("legacy named configuration directory");
        let port = || async {
            super::load_network_configuration(&paths)
                .await
                .internal_http_port
        };
        assert_eq!(port().await, 8096, "nothing saved");

        let xml = config.config_dir.join("network.xml");
        std::fs::write(&xml, "not xml").expect("write network.xml");
        assert_eq!(port().await, 8096, "a network.xml that does not import");
        std::fs::write(
            &xml,
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
             <NetworkConfiguration><InternalHttpPort>8097</InternalHttpPort></NetworkConfiguration>",
        )
        .expect("write network.xml");
        assert_eq!(port().await, 8097, "Jellyfin's network.xml");

        // gl-319: a release before 1.6.0 kept it in `users/named/`, read
        // until the boot moves it.
        std::fs::write(legacy.join("network.json"), r#"{"InternalHttpPort":8098}"#)
            .expect("write the legacy network.json");
        assert_eq!(
            port().await,
            8098,
            "the network.json an earlier release saved"
        );
        ferrofin_core::named_configuration_files::move_legacy(&config.config_dir).expect("move");
        assert_eq!(port().await, 8098, "the moved network.json");
        std::fs::write(
            config.config_dir.join("network.json"),
            r#"{"InternalHttpPort":8099}"#,
        )
        .expect("write network.json");
        assert_eq!(port().await, 8099, "the seeded or saved network.json");
    }

    /// The storage page lists the libraries from the snapshot, not the full
    /// listing that re-reads every library from disk, and still orders each
    /// library's locations in the current culture, as `GetVirtualFolders` does.
    #[tokio::test]
    async fn storage_lists_the_library_snapshot_in_culture_order() {
        let id = uuid::Uuid::new_v4();
        let folders = Arc::new(ferrofin_api::test_support::FakeVirtualFolders::seeded(
            vec![
                ferrofin_model::entities_media::VirtualFolderInfo {
                    name: Some("Movies".to_owned()),
                    locations: vec!["/media/B".to_owned(), "/media/a".to_owned()],
                    item_id: Some(id.simple().to_string()),
                    ..Default::default()
                },
                // No id: dropped, as upstream filters a blank `ItemId`.
                ferrofin_model::entities_media::VirtualFolderInfo {
                    name: Some("Broken".to_owned()),
                    locations: vec!["/media/c".to_owned()],
                    ..Default::default()
                },
            ],
        ));
        let libraries = super::VirtualFolderStorage(folders.clone())
            .libraries()
            .await;
        assert_eq!(folders.listings(), 0, "a full listing was asked for");
        assert_eq!(
            libraries,
            vec![(
                id,
                "Movies".to_owned(),
                vec!["/media/a".to_owned(), "/media/B".to_owned()]
            )]
        );
    }

    /// The hosts that exempt a tuner's own artwork from the image downloads'
    /// private-address refusal (gl-1096).
    #[test]
    fn a_tuner_host_is_its_urls() {
        let tuner = |kind: &str, url: &str| ferrofin_model::live_tv::TunerHostInfo {
            type_: Some(kind.to_owned()),
            url: Some(url.to_owned()),
            ..Default::default()
        };
        for (kind, url, host) in [
            ("hdhomerun", "192.168.1.50", Some("192.168.1.50")),
            ("hdhomerun", "http://HDHR.lan:80", Some("hdhr.lan")),
            (
                "m3u",
                "http://tvh.lan:9981/playlist/channels",
                Some("tvh.lan"),
            ),
            ("m3u", "/config/channels.m3u", None),
        ] {
            assert_eq!(
                super::tuner_host(&tuner(kind, url)).as_deref(),
                host,
                "{kind} {url}"
            );
        }
        assert_eq!(
            super::tuner_host(&ferrofin_model::live_tv::TunerHostInfo::default()),
            None
        );
    }

    /// The server id on first boot over an adopted Jellyfin install is
    /// Jellyfin's own (`DeviceId`: `{DataPath}/device.txt`), so clients keep
    /// recognising the server; Ferrofin's `system_id`, once written, wins; and
    /// with neither (or an unreadable `device.txt`) a new N-format id is minted.
    #[tokio::test]
    async fn the_server_id_adopts_jellyfins_device_id() {
        let tmp = tempfile::tempdir().expect("tmp");
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        std::fs::write(
            data.join("device.txt"),
            "0f3c2a7e9b8d4c1aa5e6f7081928374a\n",
        ) // trailing newline: trimmed
        .expect("device.txt");

        let adopted = super::load_server_id(&config, &data).await.expect("id");
        assert_eq!(adopted, "0f3c2a7e9b8d4c1aa5e6f7081928374a");
        assert_eq!(
            std::fs::read_to_string(config.join("system_id")).expect("persisted"),
            adopted
        );

        // Ferrofin's own id wins once it exists, whatever device.txt says.
        std::fs::write(data.join("device.txt"), "11111111111111111111111111111111")
            .expect("device.txt");
        assert_eq!(
            super::load_server_id(&config, &data).await.expect("id"),
            adopted
        );

        // Neither a Ferrofin id nor a valid device.txt: a fresh N-format id.
        let fresh_config = tmp.path().join("fresh");
        std::fs::write(data.join("device.txt"), "not a guid").expect("device.txt");
        let minted = super::load_server_id(&fresh_config, &data)
            .await
            .expect("id");
        assert_ne!(minted, "not a guid");
        assert_eq!(minted.len(), 32);
        assert!(uuid::Uuid::try_parse(&minted).is_ok());
        assert!(
            !fresh_config.join("system_id.tmp").exists(),
            "the staged file is renamed into place"
        );

        // A device.txt that cannot be read (here a directory) also mints.
        let other_data = tmp.path().join("other-data");
        std::fs::create_dir_all(other_data.join("device.txt")).expect("dir");
        let unread = super::load_server_id(&tmp.path().join("unread"), &other_data)
            .await
            .expect("id");
        assert_eq!(unread.len(), 32);

        // But a system_id that exists and cannot be read fails the boot rather
        // than replacing the id clients know.
        let broken_config = tmp.path().join("broken");
        std::fs::create_dir_all(broken_config.join("system_id")).expect("dir");
        assert!(super::load_server_id(&broken_config, &data).await.is_err());
    }

    /// What the Intro Skipper was told, through the bus, by the payloads the
    /// publishers really write.
    #[derive(Default)]
    struct HeardAnalysis(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl ferrofin_traits::intro_skipper::IntroSkipperAnalysis for HeardAnalysis {
        fn is_running(&self) -> bool {
            false
        }
        async fn rescan(
            &self,
            _season_id: uuid::Uuid,
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            Ok(())
        }
        async fn erase_cache(
            &self,
            _items: Option<&[uuid::Uuid]>,
            _mode: Option<ferrofin_model::intro_skipper::AnalysisMode>,
        ) -> Result<u64, ferrofin_traits::error::ServiceError> {
            Ok(0)
        }
        async fn clear_excluded(
            &self,
            _erase_tombstones: bool,
        ) -> Result<
            ferrofin_traits::intro_skipper::ExcludedClear,
            ferrofin_traits::error::ServiceError,
        > {
            Ok(ferrofin_traits::intro_skipper::ExcludedClear::default())
        }
        async fn items_changed(
            &self,
            added: &[uuid::Uuid],
            updated: &[uuid::Uuid],
            removed: &[uuid::Uuid],
        ) {
            self.0
                .lock()
                .expect("lock")
                .push(format!("items {added:?} {updated:?} {removed:?}"));
        }
        async fn plugin_configuration_changed(&self, plugin_id: uuid::Uuid) {
            self.0
                .lock()
                .expect("lock")
                .push(format!("settings {plugin_id}"));
        }
        async fn hides_intros(&self, _item_id: uuid::Uuid) -> bool {
            false
        }
    }

    /// The bus events reach the Intro Skipper's automatic analysis parsed.
    #[tokio::test]
    async fn intro_skipper_hears_the_bus() {
        use ferrofin_traits::events::EventManager as _;
        let bus = FerrofinEventManager::new();
        let heard = Arc::new(HeardAnalysis::default());
        subscribe_intro_skipper(
            &bus,
            &(Arc::clone(&heard) as Arc<dyn ferrofin_traits::intro_skipper::IntroSkipperAnalysis>),
        );
        let id = uuid::Uuid::from_u128(0xA1);
        let info = ferrofin_model::entities_media::LibraryUpdateInfo {
            items_added: vec![id.simple().to_string()],
            ..ferrofin_model::entities_media::LibraryUpdateInfo::default()
        };
        bus.publish(
            ferrofin_core::library_changed_notifier::ITEMS_CHANGED,
            &serde_json::to_string(&info).expect("json"),
        )
        .await
        .expect("items");
        bus.publish(
            ferrofin_core::plugin_manager::PLUGIN_CONFIGURATION_CHANGED,
            &format!(r#"{{"Id":"{}"}}"#, id.simple()),
        )
        .await
        .expect("settings");
        for _ in 0..50 {
            if heard.0.lock().expect("lock").len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let mut heard = heard.0.lock().expect("lock").clone();
        heard.sort();
        assert_eq!(
            heard,
            [format!("items [{id}] [] []"), format!("settings {id}")]
        );
    }

    use super::*;
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::events::EventManager as _;
    use ferrofin_traits::media_encoding::{
        HlsStreamManager, HlsStreamRequest, ServedFile, TranscodingJobHandle,
    };
    use std::path::PathBuf;

    /// A stream manager that records which transcodes it is told to keep.
    #[derive(Default)]
    struct PingedHls(std::sync::Mutex<Vec<(String, Option<bool>)>>);

    #[async_trait::async_trait]
    impl HlsStreamManager for PingedHls {
        async fn master_playlist(
            &self,
            _: &HlsStreamRequest,
            _: bool,
        ) -> Result<String, ServiceError> {
            unimplemented!()
        }
        async fn variant_playlist(
            &self,
            _: &HlsStreamRequest,
            _: bool,
        ) -> Result<String, ServiceError> {
            unimplemented!()
        }
        async fn live_playlist(&self, _: &HlsStreamRequest) -> Result<String, ServiceError> {
            unimplemented!()
        }
        async fn dynamic_segment(
            &self,
            _: &HlsStreamRequest,
            _: i32,
            _: bool,
        ) -> Result<ServedFile, ServiceError> {
            unimplemented!()
        }
        async fn resolve_transcode_file(
            &self,
            _: &str,
            _: bool,
            _: Option<&str>,
        ) -> Result<ServedFile, ServiceError> {
            unimplemented!()
        }
        async fn transcode_stream(
            &self,
            _: &HlsStreamRequest,
            _: bool,
        ) -> Result<ServedFile, ServiceError> {
            unimplemented!()
        }
        async fn stop_encoding(&self, _: &HlsStreamRequest) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn ping_transcoding_job(
            &self,
            play_session_id: &str,
            is_user_paused: Option<bool>,
        ) -> Result<(), ServiceError> {
            let mut pinged = self.0.lock().unwrap();
            pinged.push((play_session_id.to_owned(), is_user_paused));
            Ok(())
        }
        async fn get_transcoding_job(
            &self,
            _: &str,
        ) -> Result<Option<TranscodingJobHandle>, ServiceError> {
            unimplemented!()
        }
    }

    /// An automated progress that names a play session keeps its transcode
    /// alive; a client's report did so before it was announced. The bus does
    /// not keep the stream manager itself alive.
    #[tokio::test]
    async fn only_an_automated_progress_keeps_its_transcode_alive() {
        let bus = FerrofinEventManager::new();
        let pinged = Arc::new(PingedHls::default());
        let hls: Arc<dyn HlsStreamManager> = pinged.clone();
        subscribe_transcode_keep_alive(&bus, &hls);
        for payload in [
            r#"{"PlaySessionId":"reported","IsAutomated":false}"#,
            r#"{"PlaySessionId":" ","IsAutomated":true}"#,
            r#"{"PlaySessionId":null,"IsAutomated":true}"#,
            r#"{"PlaySessionId":"automated","IsAutomated":true}"#,
        ] {
            bus.publish("PlaybackProgress", payload).await.unwrap();
        }
        assert_eq!(
            *pinged.0.lock().unwrap(),
            [("automated".to_owned(), Some(false))]
        );

        let gone = Arc::downgrade(&pinged);
        drop((pinged, hls));
        assert!(gone.upgrade().is_none());
    }

    #[test]
    fn dashboard_image_limit_matches_upstream_constructor_defaults() {
        for (setting, cores, expected) in [(-1, 8, 8), (0, 4, 4), (0, 1, 1), (1, 8, 1), (20, 2, 20)]
        {
            assert_eq!(parallel_image_encoding_limit(setting, cores), expected);
        }
    }

    #[test]
    fn trickplay_concurrency_falls_back_to_the_image_encoding_limit() {
        for (configured, auto, expected) in [
            (None, 8, 8),
            (Some(1), 8, 1),
            (Some(8), 8, 8),
            (Some(20), 8, 8),
        ] {
            assert_eq!(trickplay_concurrency(configured, auto), expected);
        }
    }

    /// A bootstrap [`Config`] pointing every path at a fresh temp dir.
    fn test_config(root: &std::path::Path) -> Config {
        Config {
            port: 8096,
            https_port: 8920,
            ..Config::test_stub(root)
        }
    }

    /// `/health` and `/health/ready` run a real database check (upstream
    /// `DbContextFactoryHealthCheck`): healthy while the database answers,
    /// 503 once it cannot.
    #[tokio::test]
    async fn health_probes_check_the_database() {
        use tower::ServiceExt as _;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        let config = test_config(tmp.path());
        let db = ferrofin_db::test_support::test_db().await;
        let ffmpeg = FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let wired = build_app_state(&db, &config, &ffmpeg, None, tx)
            .await
            .expect("app state wires");
        // The role the server reaches once its listeners answer.
        wired.lifecycle.set_serving();
        let router = ferrofin_api::create_router(wired.state.clone());
        let status = |path: &'static str| {
            let router = router.clone();
            async move {
                router
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(path)
                            .body(axum::body::Body::empty())
                            .expect("request"),
                    )
                    .await
                    .expect("infallible router")
                    .status()
            }
        };

        assert_eq!(status("/health").await, axum::http::StatusCode::OK);
        assert_eq!(status("/health/ready").await, axum::http::StatusCode::OK);

        db.close().await;
        assert_eq!(
            status("/health").await,
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status("/health/ready").await,
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    /// `HA-10`: readiness reflects the database, the schema compatibility
    /// level and the instance role; liveness stays 200 through all of it.
    #[tokio::test]
    async fn ha_10_readiness_reflects_database_schema_and_role() {
        use ferrofin_db::schema_compat;
        use tower::ServiceExt as _;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        let config = test_config(tmp.path());
        let db = ferrofin_db::test_support::test_db().await;
        let ffmpeg = FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let wired = build_app_state(&db, &config, &ffmpeg, None, tx)
            .await
            .expect("app state wires");
        let router = ferrofin_api::create_router(wired.state.clone());
        let status = |path: &'static str| {
            let router = router.clone();
            async move {
                router
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(path)
                            .body(axum::body::Body::empty())
                            .expect("request"),
                    )
                    .await
                    .expect("infallible router")
                    .status()
            }
        };

        // Booting is not ready; serving is; draining is not again.
        assert_eq!(
            status("/health/ready").await,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "a starting pod is not ready"
        );
        wired.lifecycle.set_serving();
        assert_eq!(status("/health/ready").await, axum::http::StatusCode::OK);
        wired.lifecycle.mark_draining();
        assert_eq!(
            status("/health/ready").await,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "a draining pod is not ready"
        );
        assert_eq!(
            status("/health/live").await,
            axum::http::StatusCode::OK,
            "liveness never checks anything"
        );

        // A schema this binary cannot serve is not ready; the seeded level is.
        wired.lifecycle.set_serving();
        db.meta_set(
            schema_compat::SCHEMA_COMPAT_KEY,
            &(schema_compat::MAX_SCHEMA_COMPAT + 1).to_string(),
        )
        .await
        .expect("level");
        assert_eq!(
            status("/health/ready").await,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "a schema past the binary's maximum is refused"
        );
        db.meta_set(
            schema_compat::SCHEMA_COMPAT_KEY,
            &schema_compat::MIN_SCHEMA_COMPAT.to_string(),
        )
        .await
        .expect("level");
        assert_eq!(status("/health/ready").await, axum::http::StatusCode::OK);

        // A dead database is live but unready, and recovery needs no restart
        // in the real server: the pool reconnects (HA-19).
        db.close().await;
        assert_eq!(status("/health/live").await, axum::http::StatusCode::OK);
        assert_eq!(
            status("/health/ready").await,
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn build_app_state_wires_over_in_memory_db() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        let config = test_config(tmp.path());
        let db = ferrofin_db::test_support::test_db().await;

        let ffmpeg = FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let (tx, _rx) = tokio::sync::oneshot::channel();

        let wired = build_app_state(&db, &config, &ffmpeg, None, tx)
            .await
            .expect("app state wires");

        // The router builds over the wired state without panicking (every
        // manager slot is populated).
        let _router = ferrofin_api::create_router(wired.state.clone());
        // The host starts un-flagged; the composition root flips it after mount.
        wired.app_host.mark_core_startup_complete();
        // The start recorded its build once the boot repairs ran, which the
        // export requires of the build exporting the directory (gl-1910).
        assert_eq!(
            db.meta_get(ferrofin_db::STARTED_KEY)
                .await
                .unwrap()
                .as_deref(),
            Some(ferrofin_health::build_version())
        );
    }

    /// A stop signals the drain and records the restart decision, and leaves
    /// `HasPendingRestart` alone, as `ShutdownInternal` does (gl-1792).
    #[tokio::test]
    async fn lifecycle_controller_signals_shutdown_and_leaves_the_pending_restart() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let lifecycle = FerrofinLifecycleController::new(tx);
        assert!(!lifecycle.is_shutting_down());
        assert!(!lifecycle.has_pending_restart());

        lifecycle.stop(true).await.unwrap();
        assert!(lifecycle.is_shutting_down());
        assert!(lifecycle.restart_requested());
        assert!(
            !lifecycle.has_pending_restart(),
            "a restart request is not pending"
        );
        // The graceful-shutdown trigger fired.
        assert!(rx.await.is_ok());

        // A shutdown does not clear a restart a change flagged; a second stop
        // is a no-op for the trigger (already taken).
        lifecycle.mark_restart_required();
        lifecycle.stop(false).await.unwrap();
        assert!(!lifecycle.restart_requested());
        assert!(lifecycle.has_pending_restart());
    }

    /// A SIGTERM or SIGINT marks the server as shutting down without asking for
    /// a restart (`ApplicationStopping`, gl-1792).
    #[test]
    fn a_signal_marks_the_lifecycle_shutting_down() {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let lifecycle = FerrofinLifecycleController::new(tx);
        lifecycle.mark_shutting_down();
        assert!(lifecycle.is_shutting_down());
        assert!(!lifecycle.restart_requested());
        assert!(!lifecycle.has_pending_restart());
    }
}
