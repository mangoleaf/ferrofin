//! Ferrofin server — the composition root (port of `Jellyfin.Server`).
//!
//! Loads bootstrap [`config`], opens + migrates the SQLite DB, discovers ffmpeg,
//! constructs the concrete `ferrofin-core` managers and injects them as the
//! `Arc<dyn Trait>` fields of `ferrofin-api`'s `AppState`, seeds a default
//! administrator (and the `library_roots` libraries) on a fresh install, mounts
//! the router, and serves with graceful shutdown.
//!
//! The bring-up is split into small, independently-callable pieces so the binary
//! (`main.rs`) and the First-Light integration test can each sequence them:
//!
//! - [`config`] — bootstrap configuration resolution (CLI > env > file > default).
//! - [`bootstrap`] — startup side-effects (logging, database, ffmpeg discovery).
//! - [`state::build_app_state`] — the manager-wiring composition root.
//! - [`seed::seed_default_admin`] — fresh-install administrator seeding, and
//!   [`seed::seed_library_roots`], the libraries `library_roots` names.
//! - [`media_encoding`] — the ffmpeg-backed transcode/HLS + attachment pair.
//! - [`run`] — the end-to-end boot-and-serve entry point the binary calls.
//!
//! Port bootstrap semantics from `Jellyfin.Server`'s `Program.Main` + `Startup`.

mod base_url;
pub mod bootstrap;
pub mod config;
mod connection_limits;
pub mod database_cmd;
mod encoding_options;
mod existing_database;
pub mod export_cmd;
mod last_backend;
pub mod listen;
mod log_file;
mod log_lines;
pub mod media_encoding;
pub mod metrics_wiring;
pub mod planner;
mod recording_library;
pub mod seed;
pub mod settings;
mod startup;
pub mod state;
#[cfg(test)]
mod test_exec;
#[cfg(test)]
mod test_logs;
pub mod tls;
pub mod vaapi_probe;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use axum::Router;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::serve::Listener as _;
use tower::Layer as _;
use tower_http::services::ServeDir;

use crate::bootstrap::{
    FfmpegPaths, discover_ffmpeg, init_tracing, open_database, shutdown_tracing,
};
use crate::config::{Config, DatabaseBackend};
use crate::seed::{SeedOutcome, seed_default_admin, seed_library_roots};
use crate::state::{WiredApp, build_app_state};

/// The version Ferrofin reports for itself (startup log line and the session
/// app-version fallback in the authorization context).
///
/// Prefers the `SERVICE_VERSION` environment variable — stamped into the release
/// image from the git tag by CI. When unset (local/dev builds), it falls back to
/// [`ferrofin_health::build_version`], the `git describe` value baked in at
/// compile time (latest tag + commits-since + HEAD sha, or the
/// `FERROFIN_GIT_DESCRIBE` build-time override for `.git`-less Docker builds),
/// so the reported version is derived from git rather than a hardcoded number
/// that goes stale. The same value is served on `GET /health/live` as `build`.
pub(crate) fn service_version() -> String {
    std::env::var("SERVICE_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| ferrofin_health::build_version().to_owned())
}

/// Logs the resolved configuration at startup, grouped into a few `INFO` lines
/// (server/version, paths, network, library & admin).
fn log_startup_banner(config: &Config) {
    tracing::info!(
        server_name = %config.server_name,
        version = service_version(),
        "ferrofin-server starting"
    );
    tracing::info!(
        data_dir = %config.data_dir.display(),
        config_file = %config.config_file.display(),
        config_file_found = config.config_file_found,
        config_dir = %config.config_dir.display(),
        cache_dir = %config.cache_dir.display(),
        web_dir = %config.web_dir.display(),
        "paths"
    );
    tracing::info!(
        bind = %config.bind_addr,
        // Before the saved network configuration is read: the ports and the
        // base URL served are on the "ferrofin-server ready" line.
        bootstrap_port = config.port,
        bootstrap_https_port = config.https_port,
        bootstrap_base_url = %config.base_url,
        published_url = config.published_url.as_deref().unwrap_or("<auto>"),
        "network"
    );
    tracing::info!(
        library_roots = config.library_roots.len(),
        admin_user = %config.admin_user,
        admin_password_set = !config.admin_password.trim().is_empty(),
        "library & admin"
    );
}

/// Reports the discovered encoder, or a disabled-encoder placeholder.
///
/// ffmpeg is required for playback but not for the server to boot: on a failed
/// discovery this warns and returns bare `ffmpeg`/`ffprobe` names, so the API
/// still comes up on a host without ffmpeg installed and playback 500s (rather
/// than the process failing to start) until a working ffmpeg is configured.
///
/// `?e` prints the full anyhow context chain — which candidate was tried and how
/// it was resolved (`--ffmpeg` flag vs `$PATH`) — so "why no transcode" is
/// answerable from that one log line.
fn encoder_or_disabled(discovered: anyhow::Result<FfmpegPaths>) -> FfmpegPaths {
    match discovered {
        Ok(paths) => {
            tracing::info!(
                ffmpeg = %paths.ffmpeg.display(),
                ffprobe = %paths.ffprobe.display(),
                "ffmpeg discovered",
            );
            paths
        }
        Err(e) => {
            tracing::warn!(
                error = ?e,
                "ffmpeg unavailable — transcoding/playback will be disabled until configured",
            );
            FfmpegPaths {
                encoder_app_path_display: e
                    .downcast_ref::<bootstrap::ValidatedFfmpegPath>()
                    .map(|validated| validated.path.clone()),
                ffmpeg: "ffmpeg".into(),
                ffprobe: "ffprobe".into(),
                capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
                chromaprint_muxer: false,
            }
        }
    }
}

/// Logs how far into the boot each stage of [`run`] finished.
///
/// Cold start is a sequence of a handful of coarse stages (bind, database +
/// encoder probe, manager wiring, seeding, router, ready), and without a
/// per-stage timestamp the only observable is the total — which says nothing
/// about which stage to attack. At `info`: a handful of lines per boot, and
/// while a long migration runs they are what tells an operator how far the
/// server has got.
fn boot_stage(started: std::time::Instant, stage: &'static str) {
    tracing::info!(
        stage,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "boot stage"
    );
}

/// Waits for the first shutdown trigger and reports why, for the shutdown log.
///
/// `"api"` — an API-initiated shutdown/restart (`POST /System/Shutdown|Restart`
/// fires `shutdown_tx`); `"sigint"` — ctrl-c; `"sigterm"` — `docker stop`,
/// `systemctl stop`, a Kubernetes pod eviction. Before this the process
/// hard-killed on ctrl-c (no drain, no log/trace flush); now all three drain
/// cleanly.
///
/// SIGTERM matters more than SIGINT in production and was previously unhandled.
/// A container's server process is **PID 1**, and the kernel does not apply
/// default signal dispositions to PID 1 — an unhandled SIGTERM is *ignored*, so
/// `docker stop`/`docker compose stop -t N` sat out its whole grace period and
/// then SIGKILLed (observed: the benchmark's cold-leg containers all exited
/// `137`, and each restart cost the full 60 s grace). Every Kubernetes rolling
/// update hit the same path. Handling it turns that into a real drain.
async fn shutdown_signal(
    shutdown_rx: tokio::sync::oneshot::Receiver<()>,
    signals: &Signals,
) -> &'static str {
    #[cfg_attr(not(unix), allow(unused_mut, unused_variables))]
    let mut streams = signals.streams.lock().await;
    // `None` (install failed) must never resolve, or the select would treat it
    // as an immediate shutdown; a never-ready future is the neutral element.
    #[cfg(unix)]
    let SignalStreams { sigterm, sigint } = &mut *streams;
    #[cfg(unix)]
    let (sigterm, sigint) = (sigterm.as_mut(), sigint.as_mut());
    #[cfg(unix)]
    let terminate = async move {
        match sigterm {
            Some(stream) => {
                stream.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    #[cfg(unix)]
    let interrupt = async move {
        match sigint {
            Some(stream) => {
                stream.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    #[cfg(not(unix))]
    let interrupt = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %e, "ctrl-c listener failed");
        }
    };

    let reason = tokio::select! {
        _ = shutdown_rx => "api",
        () = terminate => "sigterm",
        () = interrupt => "sigint",
    };
    if reason != "api" {
        signals
            .fired
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    reason
}

/// The graceful-shutdown future handed to axum: waits for the first shutdown
/// trigger, then tells connected clients before the socket drains, so they
/// show "server unavailable" instead of silently hanging, and closes every
/// WebSocket: an upgraded connection is outside axum's drain, and a socket that
/// survived would stay bound to the OLD host's session manager after an
/// in-process restart (Kestrel closes them on stop; clients reconnect).
///
/// The push is `SessionManager.OnApplicationStopping`'s: `ServerRestarting` when
/// the host comes back ([`restarts_host`], upstream's `ShouldRestart`),
/// `ServerShuttingDown` otherwise.
async fn announce_shutdown(
    shutdown_rx: tokio::sync::oneshot::Receiver<()>,
    sessions: Arc<dyn ferrofin_traits::session::SessionManager>,
    lifecycle: Arc<state::FerrofinLifecycleController>,
    signals: Signals,
    discovery: Option<tokio::task::AbortHandle>,
    close_sockets: bool,
) -> std::time::Instant {
    use ferrofin_model::session::SessionMessageType;
    let reason = shutdown_signal(shutdown_rx, &signals).await;
    let started = std::time::Instant::now();
    // `IsShuttingDown` is `ApplicationStopping`, which a signal cancels too.
    lifecycle.mark_shutting_down();
    // Step 1 of the HA drain: write the Draining role, best effort and short:
    // a dead database must not hold the drain before axum even stops.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        lifecycle.write_presence(),
    )
    .await;
    if let Some(discovery) = discovery {
        discovery.abort();
    }
    // `stop` stores the restart flag before it fires the trigger.
    let restart = restarts_host(&lifecycle, signals.fired());
    tracing::info!(reason, restart, "graceful shutdown requested");
    let message = if restart {
        SessionMessageType::ServerRestarting
    } else {
        SessionMessageType::ServerShuttingDown
    };
    // A PostgreSQL session broadcast reads the session table; bound it so an
    // outage cannot stall the drain before local work stops (M3).
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        sessions.send_message_to_all_sessions(message, ""),
    )
    .await;
    if close_sockets {
        ferrofin_api::handlers::websocket::close_all_sockets();
    }
    started
}

/// Whether the stop that drained this lifetime restarts the host: an API
/// restart (`stop(true)`: `POST /System/Restart` or a backup restore) that no
/// signal raced. A signal exits the process whatever was asked.
fn restarts_host(lifecycle: &state::FerrofinLifecycleController, signal_fired: bool) -> bool {
    lifecycle.restart_requested() && !signal_fired
}

/// Steps 2-4 of the HA drain (`docs/investigations/postgres-ha-state-design.md`,
/// section 7.5), run inside the graceful-shutdown future: before axum drains
/// in-flight requests, refuse new sessions and transcodes, stop starting new
/// background work, and hand this pod's transcode ownership off.
///
/// Step 1 (role `Draining`, which fails readiness) already ran in
/// [`announce_shutdown`]; step 5 is axum's drain, and step 6 closes the sockets
/// after it. Every piece here is idempotent with the later
/// [`tear_down_host`], which stops whatever the timeout cut short.
struct DrainWork {
    sessions: Arc<dyn ferrofin_traits::session::SessionManager>,
    hls: Arc<dyn ferrofin_traits::media_encoding::HlsStreamManager>,
    attachments: Arc<dyn ferrofin_traits::media_encoding::AttachmentExtractor>,
    library: Arc<dyn ferrofin_traits::library::LibraryManager>,
    live_tv: Option<Arc<dyn ferrofin_traits::stubs::LiveTvManager>>,
    tasks: ferrofin_core::scheduled_tasks::FerrofinTaskManager,
    coordinator: ferrofin_core::ha_drain::DrainCoordinator,
    timeout: std::time::Duration,
}

impl DrainWork {
    /// Runs the steps within one overall deadline anchored at `started` (the
    /// signal): local ffmpeg stops first, then the final cursor is flushed and
    /// ownership handed off, then the remaining background services. A timeout
    /// still guarantees the local kill before returning (C1, M3).
    async fn run(self, started: std::time::Instant) {
        use tokio::time::Instant as TokioInstant;
        // Step 2: readiness already answers 503 (the role is Draining); refuse
        // the work a client could otherwise still start on this pod.
        // Existing sessions and already-produced segments keep being served.
        self.sessions.begin_draining();
        self.hls.begin_draining();
        let deadline = TokioInstant::from_std(started) + self.timeout;
        let timeout_secs = self.timeout.as_secs();

        // Step 3a: stop local ffmpeg before any ownership release (C1).
        if tokio::time::timeout_at(deadline, self.hls.stop_local_transcodes_for_drain())
            .await
            .is_err()
        {
            tracing::warn!(
                timeout_secs,
                "stopping local transcodes passed the drain deadline; finishing the local kill first"
            );
            self.hls.stop_local_transcodes_for_drain().await;
        }

        // Step 4: flush the last served segment and commit handoff+release in
        // one transaction while the local runtime is quiesced.
        let transcode = async {
            self.hls.flush_transcode_ownership().await;
            match self
                .coordinator
                .hand_off_transcodes(ferrofin_core::ha_drain::TRANSCODE_HANDOFF_TTL_MS)
                .await
            {
                Ok(summary) if summary != ferrofin_core::ha_drain::HandoffSummary::default() => {
                    tracing::info!(
                        handed_off = summary.handed_off,
                        released = summary.released,
                        lost = summary.lost,
                        unreleased = summary.unreleased,
                        "handed off this pod's transcode ownership"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "could not hand off the transcode ownership; leases will expire");
                }
            }
            self.hls.finish_drain().await;
        };
        if tokio::time::timeout_at(deadline, transcode).await.is_err() {
            tracing::warn!(
                timeout_secs,
                "the transcode handoff did not finish before the drain deadline; dropping local entries"
            );
            self.hls.finish_drain().await;
        }

        // Step 3b: remaining background shutdowns only use what budget is left;
        // the teardown after axum stops whatever did not fit.
        let remaining = deadline.saturating_duration_since(TokioInstant::now());
        if remaining.is_zero() {
            tracing::warn!(
                timeout_secs,
                "the drain deadline elapsed before background services could stop"
            );
            return;
        }
        let background = async {
            self.tasks.shutdown().await;
            self.library.shutdown_scans().await;
            if let Some(live_tv) = &self.live_tv {
                live_tv.shutdown().await;
            }
            self.attachments.shutdown().await;
        };
        if tokio::time::timeout(remaining, background).await.is_err() {
            tracing::warn!(
                timeout_secs,
                "background services did not stop in the remaining drain budget"
            );
        }
    }
}

/// Boots the server from a resolved [`Config`] and serves until shutdown.
///
/// This is the whole composition root, in order: initialise logging, check the
/// server directories (Jellyfin's `MakeSanityCheckOrThrow`), open + migrate the
/// database, discover ffmpeg (non-fatal — the API still boots without
/// it, playback just 500s until configured), wire every concrete manager into the
/// shared `AppState`, seed a default administrator when the install is fresh, mount
/// the `ferrofin-api` router, and `axum::serve` on the configured bind address with
/// graceful shutdown.
///
/// The binary calls this after parsing CLI flags; it is the single entry point so
/// the boot sequence has exactly one implementation.
///
/// `POST /System/Restart` (and a scheduled backup restore) re-create the host
/// IN-PROCESS: the server drains, the state is dropped, and `serve_once` runs
/// again — Jellyfin's `Program.Main` `do { … } while (_restartOnShutdown)`. A
/// container therefore survives a restart without a supervisor, exactly as a
/// Jellyfin container does. Shutdown and signals return from here and the
/// process exits. Every lifetime here runs on `config`; the binary runs
/// [`run_reloading`] instead, which loads `config.toml` again for each one.
///
/// # Errors
///
/// Returns an error if a server directory cannot be created or marked, or holds
/// another kind's marker, if the database cannot be opened/migrated, manager wiring
/// fails, seeding fails, the listener cannot bind the configured address, or the
/// server loop errors.
pub async fn run(config: Config) -> anyhow::Result<()> {
    run_lifetimes(config, None).await
}

/// [`run`], with `reload` called for the configuration of each in-process
/// restart, as Jellyfin's restart loop builds a new host that reads its XML
/// configuration again. The binary passes a [`Config::load`] of its command
/// line, so a changed `config.toml` applies on `POST /System/Restart`.
///
/// What the process holds for its whole life (the directories, the log
/// filter and format, the scan-duration histogram buckets) keeps its running
/// value, with a warning naming each such setting that changed
/// ([`Config::for_restart`]). A reload that fails (a `config.toml` that no
/// longer parses or validates, or one that takes a server on PostgreSQL back to
/// SQLite) is logged as an error naming the file, and the next lifetime runs on
/// the configuration this one ran on: a server with no supervisor must not stop
/// over an edit. A cold boot still fails fast, in
/// `main`, before this is called.
///
/// # Errors
///
/// As [`run`].
pub async fn run_reloading(
    config: Config,
    mut reload: impl FnMut() -> anyhow::Result<Config> + Send,
) -> anyhow::Result<()> {
    run_lifetimes(config, Some(&mut reload)).await
}

/// The restart loop behind [`run`] and [`run_reloading`].
async fn run_lifetimes(
    mut config: Config,
    mut reload: Option<&mut (dyn FnMut() -> anyhow::Result<Config> + Send)>,
) -> anyhow::Result<()> {
    // Hold the log-writer guard until after the server drains so the last
    // buffered file-log lines flush rather than being discarded on exit.
    let _log_guard = init_tracing(&config);
    log_startup_banner(&config);
    log_load_warnings(&config);
    // After tracing so a failure is logged, and once: the flag holds for the process.
    #[cfg(target_os = "linux")]
    if let Err(error) = bootstrap::disable_transparent_huge_pages() {
        tracing::warn!(
            %error,
            "could not opt out of transparent huge pages; on a host whose mode is `always`, \
             memory the server frees stays resident"
        );
    }
    // The Prometheus pipeline is process-global (OTel meter provider + the
    // set-once HTTP instruments), so it lives across in-process restarts.
    let mut metrics = None;
    // The OS signal streams are created ONCE: a signal delivered while no
    // stream exists is dropped, so per-lifetime streams would lose a
    // `docker stop` that lands during the rebuild window of a restart.
    let signals = Signals::install();
    loop {
        let started = std::time::Instant::now();
        match serve_once(&config, started, &mut metrics, &signals).await {
            Ok(true) => {
                tracing::info!("restart requested — re-creating the host in-process");
                if let Some(reload) = reload.as_deref_mut() {
                    // A small file read on the loop's own task, once per restart.
                    config = next_lifetime_config(&config, reload());
                }
            }
            Ok(false) => break,
            // The one place a failed boot or serve is logged, so it reaches the
            // log file as well as the exit status `main` reports.
            Err(error) => {
                tracing::error!(
                    error = format!("{error:#}"),
                    "ferrofin-server stopped on an error"
                );
                shutdown_tracing();
                return Err(error);
            }
        }
    }
    // Flush the OTLP batch queue now that the server has drained; a restart that
    // loses the last spans is a bug. No-op when trace export is disabled.
    shutdown_tracing();
    Ok(())
}

/// The configuration the next in-process lifetime runs on: `reloaded`, with
/// what the process holds for its life kept at its running value
/// ([`Config::for_restart`]); or `running` again when the reload failed, or would
/// take a server off PostgreSQL that [`last_backend`] keeps there.
fn next_lifetime_config(running: &Config, reloaded: anyhow::Result<Config>) -> Config {
    let usable = reloaded.and_then(|reloaded| {
        let (next, kept) = running.for_restart(reloaded);
        last_backend::refuse_sqlite(&next)?;
        Ok((next, kept))
    });
    match usable {
        Ok((next, kept)) => {
            tracing::info!(
                path = %next.config_file.display(),
                config_file_found = next.config_file_found,
                "configuration loaded again for the restart"
            );
            log_load_warnings(&next);
            if !kept.is_empty() {
                tracing::warn!(
                    settings = ?kept,
                    "these settings changed but apply only when the server process restarts; \
                     the in-process restart keeps their running values"
                );
            }
            next
        }
        Err(error) => {
            tracing::error!(
                path = %running.config_file.display(),
                error = format!("{error:#}"),
                "the new configuration cannot be used; restarting on the one already running"
            );
            running.clone()
        }
    }
}

/// Logs what loading `config` set aside ([`Config::load_warnings`]): loading
/// runs before tracing is installed, so its findings are logged here instead.
/// Each names its key or variable; `config_file` is the file in use, as
/// context (a warning about a variable is not about that file).
fn log_load_warnings(config: &Config) {
    for warning in &config.load_warnings {
        tracing::warn!(config_file = %config.config_file.display(), "{warning}");
    }
}

/// Marks setup complete when the wizard flag says it is not but a configured
/// administrator already exists.
///
/// Port of `ApplicationHost.EnsureStartupWizardIntegrity`
/// (ApplicationHost.cs:443-459), and it is a security fix, not cosmetics: the
/// `FirstTimeSetupOrAuth`/`FirstTimeSetupOrElevated` policies open the
/// `/Startup/*` endpoints to ANONYMOUS callers while the flag is false, so a
/// headless install that seeded its administrator from
/// `FERROFIN_ADMIN_PASSWORD` — never touching the web wizard — served its setup
/// endpoints unauthenticated for the rest of its life. It also feeds
/// `/System/Info/Public`'s `StartupWizardCompleted`, which is how a client
/// decides whether to route the user into the wizard.
///
/// A passwordless seed (no configured administrator yet) deliberately leaves the
/// flag false, so the browser wizard still works on a fresh install.
async fn ensure_startup_wizard_integrity(
    users: &dyn ferrofin_traits::library::UserManager,
    config: &dyn ferrofin_traits::configuration::ServerConfigurationManager,
) -> anyhow::Result<()> {
    let current = config.configuration().await?;
    if current.is_startup_wizard_completed {
        return Ok(());
    }
    let mut has_configured_administrator = false;
    for user in users.get_users().await? {
        // C# `!string.IsNullOrEmpty(user.Password)` — a row with an empty
        // password hash is not a configured administrator.
        if user.password.as_deref().is_none_or(str::is_empty) {
            continue;
        }
        if users
            .get_user_dto(&user, None)
            .await?
            .policy
            .is_some_and(|p| p.is_administrator)
        {
            has_configured_administrator = true;
            break;
        }
    }
    if !has_configured_administrator {
        return Ok(());
    }
    tracing::warn!(
        "the startup wizard is marked incomplete but a configured administrator already exists; \
         marking setup as completed to prevent the unauthenticated setup endpoints from being reachable"
    );
    let mut updated = (*current).clone();
    updated.is_startup_wizard_completed = true;
    config.update_configuration(&updated).await?;
    Ok(())
}

/// Calls `queue_scan` whenever a server configuration save changes the
/// startup-wizard flag.
///
/// Port of `LibraryManager.ConfigurationUpdated` and `RecordConfigurationValues`
/// (LibraryManager.cs:301-323): the flag is recorded, and a save whose flag
/// differs records the new value and runs `QueueLibraryScan`. That scan is what
/// indexes the libraries the web wizard adds (it adds them without a refresh)
/// once `POST /Startup/Complete` sets the flag. `completed` is the flag when the
/// listener is registered, which [`serve_once`] does after
/// [`ensure_startup_wizard_integrity`], so the boot check's own change queues
/// nothing. Upstream's queued handler for that change races
/// `TaskManager.AddTasks` (ApplicationHost.cs:422-424): it logs that
/// `QueueScheduledTask` found no task when it runs first, and scans when it
/// runs after.
fn wizard_change_scan_listener(
    completed: bool,
    queue_scan: impl Fn() + Send + Sync + 'static,
) -> Arc<ferrofin_traits::configuration::ConfigurationListener> {
    let recorded = std::sync::atomic::AtomicBool::new(completed);
    Arc::new(move |update| {
        if let ferrofin_traits::configuration::ConfigurationUpdate::Server(config) = update {
            let saved = config.is_startup_wizard_completed;
            if recorded.swap(saved, std::sync::atomic::Ordering::SeqCst) != saved {
                queue_scan();
            }
        }
    })
}

/// The process-lifetime half of the metrics wiring (see [`run`]).
struct ProcessMetrics {
    handle: ferrofin_metrics::MetricsHandle,
    gauges: metrics_wiring::SamplerGauges,
}

/// `StorageHelper.TestCommonPathsForStorageCapacity`: Jellyfin will not start,
/// nor apply a restore, without 2 GiB free on the data, cache and
/// program-data paths. It runs after the directory check
/// (`bootstrap::check_application_paths`, upstream's order), so all three
/// already exist. A failure stops the boot before the database is opened or a
/// restore is applied. A path whose free space cannot be read is logged and
/// passed, where Jellyfin's `DriveInfo` throws (the deliberate difference
/// `test_common_paths_for_storage_capacity` records).
fn check_storage_capacity(config: &Config) -> anyhow::Result<()> {
    ferrofin_core::system_manager::test_common_paths_for_storage_capacity(
        &ferrofin_core::system_manager::FsStorageProbe,
        &config.data_dir.join("data"),
        &config.cache_dir,
        &config.data_dir,
    )
    .context("the storage capacity check failed")
}

/// [`apply_scheduled_restore`] on a blocking-pool thread. Synchronous on
/// purpose (nothing may touch the tree meanwhile, and the boot waits for it),
/// but a restore copies whole trees, which on the runtime's workers would
/// leave the startup server unable to answer.
async fn apply_scheduled_restore_off_runtime(
    config: &Config,
) -> anyhow::Result<Option<ferrofin_core::backup::RestoreFailure>> {
    let config = config.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || apply_scheduled_restore(&config, &runtime))
        .await
        .context("the scheduled restore task failed")?
}

/// Answers on the HTTP port, as a starting server does, while a scheduled restore
/// fills a PostgreSQL database: for a large library that takes minutes, after
/// which Kubernetes would have killed a server that answers no liveness probe.
/// `None` on SQLite, where a restore only moves files, and when the port cannot be
/// bound, which the bind after the restore reports.
async fn answer_during_restore(config: &Config) -> Option<Serving> {
    if config.database.backend == DatabaseBackend::Sqlite {
        return None;
    }
    match bind_http_listeners(config).await {
        Ok((listeners, addresses, _)) => {
            tracing::info!(addresses = ?addresses, "answering probes while the backup is restored");
            Some(Serving::start(
                listeners.into_iter().map(listen::ServedListener::Plain),
                &startup::dispatcher(startup::Ready::default()),
            ))
        }
        Err(error) => {
            tracing::warn!(error = %error, "no probe is answered while the backup is restored");
            None
        }
    }
}

/// Applies a restore scheduled by `POST /Backup/Restore`, before the database
/// is opened. Returns the failure of a restore that replaced nothing (to be
/// recorded once the activity log exists); a restore that failed part-way
/// through moving its files into place aborts the boot.
///
/// First it runs [`check_storage_capacity`], whose failure aborts the boot, as
/// Jellyfin does: once per process (`Program.cs:138`), and again when a restore
/// is pending (`BackupService.RestoreBackupAsync`). An API restart with nothing
/// to restore is not re-checked, as Jellyfin's restart loop is not.
///
/// On PostgreSQL the archive's rows go into the database on `runtime`, so the
/// caller must not be one of its workers.
fn apply_scheduled_restore(
    config: &Config,
    runtime: &tokio::runtime::Handle,
) -> anyhow::Result<Option<ferrofin_core::backup::RestoreFailure>> {
    static STORAGE_CHECKED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    let roots = boot_tree_roots(config);
    if !STORAGE_CHECKED.swap(true, std::sync::atomic::Ordering::Relaxed)
        || ferrofin_core::backup::restore_pending(&roots)
    {
        check_storage_capacity(config)?;
    }
    let applied = match config.database.backend {
        DatabaseBackend::Sqlite => ferrofin_core::backup::apply_pending_restore(&roots, None),
        DatabaseBackend::Postgres => {
            let settings = config.database.postgres()?;
            let load = |file: &std::path::Path| {
                tracing::info!("restoring the backup into PostgreSQL: minutes for a large library");
                let report = runtime.block_on(ferrofin_db::copy::archive::restore(
                    file,
                    &settings,
                    ferrofin_db::copy::Existing::Replace,
                    ferrofin_health::build_version(),
                ))?;
                tracing::info!(rows = report.rows(), "the database is restored");
                Ok(report)
            };
            ferrofin_core::backup::apply_pending_restore(&roots, Some(&load))
        }
    };
    Ok(match applied {
        Ok(Some(archive)) => {
            tracing::warn!(archive = %archive.display(), "restored backup");
            None
        }
        Ok(None) => None,
        // Moving the extracted files into place began and failed: the trees are
        // partly replaced. Jellyfin throws out of startup here; booting on them
        // would let the web client (which reads "the server answers again" as
        // success) announce a restore that did not happen. The marker is gone, so
        // the next boot starts on them, as a restarted Jellyfin does.
        Err(failure) if failure.partially_applied => {
            return Err(anyhow::anyhow!(
                "the scheduled backup restore failed part-way and the data directory may be \
                 partly restored: {failure}"
            ));
        }
        // Nothing was replaced (a missing or foreign archive, a marker that could
        // not be removed, or an extraction that failed and removed what it
        // wrote): the server boots on its untouched data and records the failure
        // in the activity log, where an administrator will see it.
        Err(failure) => {
            tracing::error!(error = %failure, "scheduled backup restore failed and replaced nothing");
            Some(failure)
        }
    })
}

/// Records a restore that replaced nothing in the activity log: the only durable,
/// administrator-visible trace of it. Until it is there, the next start on
/// PostgreSQL finds the restore again.
async fn record_restore_failure(
    activity: &dyn ferrofin_traits::activity::ActivityManager,
    failure: &ferrofin_core::backup::RestoreFailure,
    config: &Config,
) {
    let entry = ferrofin_traits::activity::ActivityLogCreate {
        name: "Restoring the backup failed".to_owned(),
        type_: "BackupRestoreFailed".to_owned(),
        overview: Some(failure.to_string()),
        severity: ferrofin_model::activity::LogLevel::Error,
        ..Default::default()
    };
    match activity.create_entry(entry).await {
        Ok(()) => ferrofin_core::backup::forget_failed_restore(&boot_tree_roots(config)),
        Err(error) => {
            tracing::warn!(%error, "could not record the failed restore in the activity log");
        }
    }
}

/// One server lifetime: boot, serve until drained, tear the host down, and
/// report whether an API restart was requested (`true` → the caller runs it
/// again). A signal-initiated drain always reports `false`.
// The boot is one ordered sequence (directories, restore, database, wiring,
// serve, drain), each step depending on the one before; split into helpers it
// would only re-thread the same state, as `build_app_state` notes.
#[allow(clippy::too_many_lines)]
async fn serve_once(
    config: &Config,
    started: std::time::Instant,
    metrics: &mut Option<ProcessMetrics>,
    signals: &Signals,
) -> anyhow::Result<bool> {
    // Before anything is changed: a scheduled restore would replace the SQLite database.
    last_backend::refuse_sqlite(config)?;
    // Process-wide SQLite setup must precede every open, the restore and the
    // existing-database check below included.
    ferrofin_db::init_sqlite();
    // Directories first (`Program.StartApp`), before a restore or an adopted database.
    bootstrap::check_application_paths(config)?;
    // A restore scheduled by `POST /Backup/Restore` (then restart) is applied
    // before the database file is opened — Jellyfin's `RestoreBackupPath`
    // sequence. It may bring back another `network.xml`, which decides the
    // addresses below and stays bound for the whole lifetime, so a pending
    // one runs before the bind; with nothing pending the storage check runs
    // after it.
    let restore_pending = ferrofin_core::backup::restore_pending(&boot_tree_roots(config));
    let early_restore = if restore_pending {
        let answering = answer_during_restore(config).await;
        let failure = apply_scheduled_restore_off_runtime(config).await?;
        if let Some(answering) = answering {
            answering.close().await;
        }
        Some(failure)
    } else {
        None
    };
    // The startup server (`SetupServer`, which upstream starts before its
    // migrations): bind the HTTP port now and answer while the database is
    // adopted and migrated, so clients and probes get a 503 and a live
    // process, not a closed port. Leaving this function early drops
    // `serving`, which closes the port again. HTTPS waits for the wiring, as
    // upstream's setup server binds the HTTP port only.
    let (listeners, addresses, bound_port) = bind_http_listeners(config).await?;
    let ready = startup::Ready::default();
    let mut serving = Serving::start(
        listeners.into_iter().map(listen::ServedListener::Plain),
        &startup::dispatcher(Arc::clone(&ready)),
    );
    tracing::info!(addresses = ?addresses, "ferrofin-server listening, starting up");
    boot_stage(started, "listener bound");
    let restore_failure = match early_restore {
        Some(failure) => failure,
        None => apply_scheduled_restore_off_runtime(config).await?,
    };
    // A server that has been set up must not come up on a missing or empty
    // database: opening it would create and migrate a new one, and the seeding
    // below would give it a passwordless administrator. Checked after the
    // restore, which may have just brought the database back.
    existing_database::ensure_existing_database(config).await?;
    // Before anything but the listeners reads them, and after the restore,
    // which may bring an earlier release's back (gl-319).
    let named_links = ferrofin_core::named_configuration_files::move_legacy(&config.config_dir)
        .context("could not move the named configurations out of config/users/named")?;
    // Opening/migrating the database, probing ffmpeg and probing `fpcalc` share
    // no state, and all three are dominated by waiting (SQLite I/O; five
    // `ffmpeg`/`ffprobe` spawns; one `fpcalc` spawn). Run them CONCURRENTLY —
    // measured, this hides the whole database open AND the `fpcalc` probe behind
    // the encoder probe (six concurrent spawns finish in 27.4 ms against 27.9 ms
    // for five, so the `fpcalc` leg is free). Nothing is skipped or reordered
    // relative to what depends on it: `build_app_state` still needs all three.
    // `fpcalc` is probed unconditionally rather than only when the `chromaprint`
    // muxer turns out to be missing, because waiting to learn whether it IS
    // missing is exactly the 15 ms serial spawn this removes; the answer is
    // simply discarded when the muxer is present.
    // `MediaEncoder.SetFFmpegPath`'s middle rung: the encoding configuration's
    // saved `EncoderAppPath`, between the command line and `$PATH`.
    let saved_encoder_path = bootstrap::persisted_encoder_app_path(&config.config_dir);
    // On a blocking-pool thread: adoption and the table-rebuilding migrations
    // copy the database file with blocking I/O, which on the runtime's workers
    // (one, on a one-CPU container) would leave the startup server unable to
    // answer `/health/live` for as long as the copy takes.
    let open = {
        let config = config.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || runtime.block_on(open_database(&config)))
    };
    let (db, ffmpeg, fpcalc) = tokio::join!(
        async {
            open.await
                .context("the database open task failed")
                .and_then(|opened| opened)
        },
        discover_ffmpeg(config, saved_encoder_path.as_deref()),
        ferrofin_extensions::fingerprint::discover_fpcalc_async(),
    );
    boot_stage(started, "db+encoder probe");
    let db = db?;

    // ffmpeg is required for playback but not for the server to boot: warn and
    // continue so the API comes up even on a host without ffmpeg installed
    // (a documented difference from Jellyfin, which aborts startup).
    let ffmpeg = encoder_or_disabled(ffmpeg);

    // Wire every concrete manager into the shared AppState (the composition root).
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, config, &ffmpeg, fpcalc, shutdown_tx)
        .await
        .context("failed to assemble application state")?;
    boot_stage(started, "app state wired");
    if let Some(failure) = &restore_failure {
        record_restore_failure(wired.state.activity.as_ref(), failure, config).await;
    }

    // Fresh-install seeding: on a database with no users, create the configured
    // default administrator (port of `UserManager.InitializeAsync` +
    // startup-wizard `UpdateStartupUser`). A no-op once any user exists.
    let seeded = seed_default_admin(wired.state.users.as_ref(), config)
        .await
        .context("failed to seed the default administrator")?;
    let fresh_install = seeded.is_fresh_install();
    match seeded {
        SeedOutcome::AlreadyInitialized => {
            tracing::info!("existing users found — skipping fresh-install seeding");
        }
        SeedOutcome::SeededWithConfiguredPassword { username } => {
            tracing::info!(
                %username,
                "seeded default administrator with the configured password"
            );
        }
        SeedOutcome::SeededPasswordless { username } => {
            // Matches Jellyfin's fresh-install default: the admin has no password
            // yet. Complete setup in the browser (the web wizard sets it) or set
            // FERROFIN_ADMIN_PASSWORD for a headless, ready-to-use admin.
            tracing::warn!(
                %username,
                "seeded a PASSWORDLESS default administrator — complete setup via the web \
                 wizard at /web, or set FERROFIN_ADMIN_PASSWORD for a headless install"
            );
        }
    }
    // `library_roots` seeds the libraries of that same fresh install, and never
    // a later one: a library its administrator removed must stay removed.
    if fresh_install {
        seed_library_roots(
            wired.state.virtual_folders.as_ref(),
            wired.state.library_monitor.as_ref(),
            wired.state.library.as_ref(),
            &config.library_roots,
        )
        .await;
    } else if !config.library_roots.is_empty() {
        tracing::info!(
            library_roots = config.library_roots.len(),
            "library_roots is ignored: it only seeds a fresh install, and this server already has users"
        );
    }

    ensure_startup_wizard_integrity(wired.state.users.as_ref(), wired.state.config.as_ref())
        .await
        .context("failed to verify the startup-wizard flag")?;
    let completed = wired
        .state
        .config
        .configuration()
        .await
        .context("failed to read the startup-wizard flag")?
        .is_startup_wizard_completed;
    let library = Arc::downgrade(&wired.state.library);
    wired
        .configuration
        .add_configuration_listener(wizard_change_scan_listener(completed, move || {
            let Some(library) = library.upgrade() else {
                return;
            };
            // A listener may not wait, so the scan is queued on its own task.
            tokio::spawn(tracing::Instrument::instrument(
                async move {
                    if let Err(error) = library.queue_library_scan().await {
                        tracing::warn!(%error, "could not queue the library scan for the startup wizard's change");
                    }
                },
                tracing::info_span!(parent: None, "wizard_library_scan", trigger = "api"),
            ));
        }));

    boot_stage(started, "admin seeded");
    let mut router = mount_web(
        ferrofin_api::create_router(wired.state.clone()),
        &config.web_dir,
        Arc::clone(&wired.file_transformations),
        &wired.state,
    );

    // Optional Prometheus `/metrics` (gated on `EnableMetrics`, restart required —
    // Jellyfin semantics). Disabled ⇒ the route is never mounted (404), the global
    // meter stays the built-in noop, and no sampler task runs. The handle owns the
    // observable callbacks and is process-global, so it lives in `metrics` across
    // restarts; only the sampler is per server lifetime.
    //
    // The bootstrap `FERROFIN_ENABLE_METRICS` env / `config.toml` override wins when
    // set (declarative/GitOps deploys); otherwise defer to the persisted
    // `ServerConfiguration.EnableMetrics` (dashboard/API toggle).
    let enable_metrics = match config.enable_metrics {
        Some(forced) => forced,
        None => wired
            .state
            .config
            .configuration()
            .await
            .is_ok_and(|c| c.enable_metrics),
    };
    let sampler = enable_metrics
        .then(|| {
            // Sampler cadence is a bootstrap knob (env / config.toml), kept out of
            // the API `ServerConfiguration` so `/System/Configuration` stays
            // byte-identical to Jellyfin. `None`/0 → the sampler's 15 s default.
            let interval = config.metrics_sample_interval.unwrap_or(0);
            let buckets = config.metrics_scan_duration_buckets.as_deref();
            enable_metrics_endpoint(&mut router, &wired.state, &db, interval, buckets, metrics)
        })
        .flatten();

    // Post-startup: flip the host's core-startup flag (mirrors `CoreAppHost`
    // marking itself ready once services are registered).
    wired.app_host.mark_core_startup_complete();

    // Case-insensitive routing: Jellyfin's API is case-insensitive but axum's
    // router is not, and clients (jellyfin-web included) call some paths in
    // non-canonical case. Rewrite each request's path to its registered case
    // BEFORE routing. This must wrap the whole router as an outer layer (not
    // `Router::layer`, which runs per-matched-route, too late to re-route).

    boot_stage(started, "router mounted");
    wired.app_host.set_bound_http_port(bound_port);
    let (https_listeners, https_addresses) = bind_https_listeners(config, &wired)?;
    if let Some(listen::ServedListener::Tls(listener)) = https_listeners.first() {
        wired
            .app_host
            .set_bound_https_port(listener.local_addr().port());
    }
    let discovery = start_discovery(&wired, config.discovery_bind_addr).await;
    let discovery_abort = discovery
        .as_ref()
        .map(tokio::task::JoinHandle::abort_handle);
    // The handover: the listeners serving the startup answers serve the
    // lifetime's router from the next request on, and HTTPS starts with it.
    let app = lifetime_app(router, &wired.base_url, https_redirect(&wired));
    // The links an earlier lifetime left for a previous release serving
    // beside it, gone now that this one takes over; this lifetime's stay
    // until the next.
    ferrofin_core::named_configuration_files::remove_links(&config.config_dir, &named_links);
    // The listeners are about to answer the lifetime's router: the role is
    // Serving from here (readiness refuses anything else, HA-10).
    wired.lifecycle.set_serving();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wired.lifecycle.write_presence(),
    )
    .await;
    serving.serve(https_listeners, &app);
    // `ready` is this lifetime's own, so this is its only `set`.
    let _ = ready.set(app);
    boot_stage(started, "ready");
    tracing::info!(
        addresses = ?addresses,
        https_addresses = ?https_addresses,
        base_url = %wired.base_url,
        "ferrofin-server ready"
    );

    // On PostgreSQL (HA) the sockets stay open for the whole drain, so SyncPlay
    // and remote control keep working; they are closed only after it (design
    // section 7.5, step 6). On SQLite the drain keeps its old behaviour.
    let ha_mode = db.backend() != ferrofin_db::sql::Backend::Sqlite;
    let announce_sessions = Arc::clone(&wired.state.sessions);
    let announce_lifecycle = Arc::clone(&wired.lifecycle);
    let announce_signals = signals.clone();
    // Steps 2-4 of the drain, handed to the graceful-shutdown future so they run
    // before axum drains in-flight requests (step 5).
    let drain_work = DrainWork {
        sessions: Arc::clone(&wired.state.sessions),
        hls: Arc::clone(&wired.state.hls),
        attachments: Arc::clone(&wired.state.attachments),
        library: Arc::clone(&wired.state.library),
        live_tv: wired.state.live_tv.clone(),
        tasks: wired.task_manager.clone(),
        coordinator: ferrofin_core::ha_drain::DrainCoordinator::new(
            db.clone(),
            ferrofin_core::ha_leases::instance_id(),
        ),
        timeout: std::time::Duration::from_secs(u64::from(config.shutdown_timeout_secs)),
    };
    let serve_result = serving
        .drain(
            async move {
                // Step 1: role Draining, readiness fails, clients are told.
                let started = announce_shutdown(
                    shutdown_rx,
                    announce_sessions,
                    announce_lifecycle,
                    announce_signals,
                    discovery_abort,
                    !ha_mode,
                )
                .await;
                drain_work.run(started).await;
                started
            },
            config.shutdown_timeout_secs,
        )
        .await;
    if ha_mode {
        ferrofin_api::handlers::websocket::close_all_sockets();
    }

    // Tear the host down (Jellyfin: `using CoreAppHost` per iteration): stop
    // every background task, then close the pools so nothing from this lifetime
    // still holds the database file when the next one opens — or restores — it.
    let restart = restarts_host(&wired.lifecycle, signals.fired());
    tear_down_host(wired, discovery, sampler, config.shutdown_timeout_secs).await;
    db.close().await;
    serve_result?;
    tracing::info!(
        uptime_s = started.elapsed().as_secs(),
        "ferrofin-server stopped"
    );
    Ok(restart)
}

/// Stops lifetime-owned services and scheduled runs before closing their database.
///
/// The library scan runs on its own worker, detached from every task: it is
/// stopped explicitly — the running scan cancelled, the queued ones dropped,
/// new ones refused — and awaited (at most one item's writes), so a restart
/// never cuts a scan mid-item with the pool closing under it, and a backup
/// restore (applied by the next lifetime, after this one's teardown) never
/// races a scan writing into the tree it replaces.
///
/// The attachment extractions and the transcodes are killed and the DVR stopped
/// the same way (gl-141), so no ffmpeg keeps writing into a cache the next
/// lifetime purges or extracts into, and every capture in flight has settled
/// before its database closes: otherwise the next lifetime would re-arm its
/// timer and record the showing twice. They get `shutdown_timeout_secs`
/// between them, as upstream's hosted services get the host's
/// `ShutdownTimeout` to stop in, so a stuck tuner cannot hold a restart.
async fn tear_down_host(
    wired: WiredApp,
    discovery: Option<tokio::task::JoinHandle<()>>,
    sampler: Option<tokio::task::JoinHandle<()>>,
    timeout_secs: u32,
) {
    stop_background_tasks(discovery.into_iter().chain(sampler).collect()).await;
    wired.task_manager.shutdown().await;
    wired.state.library.shutdown_scans().await;
    // Transcodes first: a live one holds a tuner stream that Live TV then closes.
    // Before them the attachment extractions, which are quick to stop and come
    // before the transcode that burns their fonts in.
    let playback = async {
        wired.state.attachments.shutdown().await;
        wired.state.hls.shutdown().await;
        if let Some(live_tv) = &wired.state.live_tv {
            live_tv.shutdown().await;
        }
    };
    let timeout = std::time::Duration::from_secs(u64::from(timeout_secs));
    if tokio::time::timeout(timeout, playback).await.is_err() {
        tracing::warn!(
            timeout_secs,
            "attachment extractions, transcodes or recordings were still stopping when the shutdown timeout ran out; going on without them"
        );
    }
    stop_background_tasks(wired.background).await;
    // The pod left the cluster cleanly: remove its presence row (best effort,
    // bounded so a dead database cannot hold the shutdown).
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wired.lifecycle.deregister_presence(),
    )
    .await;
}

/// Binds discovery only for an enabled server lifetime. Failure leaves HTTP up.
async fn start_discovery(
    wired: &WiredApp,
    bind_addr: Option<SocketAddr>,
) -> Option<tokio::task::JoinHandle<()>> {
    let bind_addr = bind_addr.filter(|_| wired.discovery_enabled)?;
    let host: Arc<dyn ferrofin_traits::system::ServerApplicationHost> = wired.app_host.clone();
    match ferrofin_core::ServerDiscovery::bind(bind_addr, host, wired.server_id.clone()).await {
        Ok(discovery) => {
            tracing::info!(%bind_addr, "server discovery listening");
            Some(tokio::spawn(discovery.run()))
        }
        Err(error) => {
            tracing::error!(%error, %bind_addr, "unable to bind server discovery socket");
            None
        }
    }
}

/// Aborting requests cancellation; awaiting ensures sockets and other resources
/// have actually been dropped before the next in-process lifetime starts.
async fn stop_background_tasks(tasks: Vec<tokio::task::JoinHandle<()>>) {
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        if let Err(error) = task.await
            && !error.is_cancelled()
        {
            tracing::error!(%error, "background task failed during shutdown");
        }
    }
}

/// Serves `router` on `listeners` until `shutdown` resolves, then drains for
/// at most `timeout_secs`.
#[cfg(test)]
async fn serve_until_drained(
    listeners: Vec<listen::ServedListener>,
    router: axum::Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    timeout_secs: u32,
    base: &str,
    https_redirect: Option<Arc<tls::HttpsRedirect>>,
) -> anyhow::Result<()> {
    Serving::start(listeners, &lifetime_app(router, base, https_redirect))
        .drain(
            async move {
                shutdown.await;
                std::time::Instant::now()
            },
            timeout_secs,
        )
        .await
}

/// The lifetime's router behind the path- and method-case, HTTPS-redirect and
/// base-URL rewrites, which run before routing, and the panic boundary.
fn lifetime_app(
    router: axum::Router,
    base: &str,
    https_redirect: Option<Arc<tls::HttpsRedirect>>,
) -> axum::Router {
    let app = axum::middleware::from_fn(canonicalize_path_case).layer(router);
    // Inside the base URL mount, as Jellyfin's `UseHttpsRedirection` is.
    let app =
        axum::middleware::from_fn_with_state(https_redirect, tls::redirect_to_https).layer(app);
    // Jellyfin's `ExceptionMiddleware` comes first inside the base URL mount.
    // The API router, the web client and `/metrics` answer their own panics,
    // so this one is the backstop for the rewrites above them and anything
    // mounted without one.
    let app =
        axum::middleware::from_fn(ferrofin_api::panic_boundary::panic_boundary_layer).layer(app);
    let app = axum::middleware::from_fn_with_state(base_url::normalize(base), base_url::rewrite)
        .layer(app);
    axum::Router::new().fallback_service(app)
}

/// Kestrel refuses these requests before any middleware runs, with an empty
/// `400` that closes the connection (measured on Jellyfin 12.4), on the
/// startup server too:
/// - a path holding a NUL (`%00`), so no decoded path segment a handler sees
///   holds a NUL; the query still may;
/// - a request target whose path or query holds a byte outside ASCII, which
///   `http` takes when it is UTF-8;
/// - a header value that is not UTF-8: Kestrel reads a value as ASCII, then as
///   strict UTF-8 (its default header encoding, which Jellyfin keeps), and
///   fails one that is neither, where hyper takes bytes 0x80-0xFF as
///   `obs-text`;
/// - a target form or a `Host` Kestrel refuses ([`target_and_host_refusal`]),
///   which hyper never checks.
///
/// hyper itself refuses, with the same answer, the rest of what was measured
/// refused on both: a NUL or a lone CR in a value, a header name outside the
/// token characters or with whitespace before its colon, a folded header
/// line, a target that is not UTF-8, a request line with a doubled space and
/// two different `Content-Length`s. Where Ferrofin's answer departs from
/// Kestrel's once hyper or `http` has parsed the request is in
/// [`KESTREL_REFUSAL_DIVERGENCES`].
async fn kestrel_refusals(request: Request, next: Next) -> Response {
    let uri = request.uri();
    let reason = if uri.path().contains("%00") {
        "a NUL in the path"
    } else if !uri
        .path_and_query()
        .is_none_or(|target| target.as_str().is_ascii())
    {
        "a request target outside ASCII"
    } else if request
        .headers()
        .values()
        .any(|value| std::str::from_utf8(value.as_bytes()).is_err())
    {
        "a header value that is not UTF-8"
    } else if let Some(reason) = target_and_host_refusal(&request) {
        reason
    } else {
        return next.run(request).await;
    };
    tracing::debug!(reason, "request rejected");
    (
        axum::http::StatusCode::BAD_REQUEST,
        [(axum::http::header::CONNECTION, "close")],
    )
        .into_response()
}

/// Why Kestrel refuses a request's target form or its `Host`, if it does
/// (ASP.NET Core 10.0.14, the runtime Jellyfin 12.4 ships, which keeps
/// `AllowHostHeaderOverride` off).
///
/// `Http1Connection.OnStartLine` reads a target with a scheme other than
/// `http` or `https` as authority-form, whose bytes `OnAuthorityFormTarget`
/// holds to `:.-[]@` and alphanumerics. `EnsureHostHeaderExists` then wants
/// one `Host` on HTTP/1.1 and at most one on HTTP/1.0, a host Kestrel takes
/// ([`host_is_valid`]) that names an absolute- or authority-form target's
/// authority.
fn target_and_host_refusal(request: &Request) -> Option<&'static str> {
    use axum::http::Version;
    // Ported for HTTP/1 only: HTTP/2 (gl-814) carries `:authority` instead.
    if !matches!(request.version(), Version::HTTP_10 | Version::HTTP_11) {
        return None;
    }
    let uri = request.uri();
    match (uri.scheme_str(), uri.authority()) {
        (Some("http" | "https"), _) | (None, None) => {}
        (None, Some(authority))
            if authority
                .as_str()
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":.-[]@".contains(&byte)) => {}
        _ => return Some("a request target Kestrel cannot read"),
    }
    let mut hosts = request.headers().get_all(axum::http::header::HOST).iter();
    let Some(host) = hosts.next() else {
        return (request.version() == Version::HTTP_11).then_some("a missing Host header");
    };
    if hosts.next().is_some() {
        return Some("more than one Host header");
    }
    let host = host.as_bytes();
    let names_target = match (uri.scheme_str(), uri.authority()) {
        // Absolute-form: `System.Uri.Authority`, the host canonical and a
        // default port left out, or that with the default port written.
        (Some(scheme), Some(authority)) => {
            let default = if scheme == "http" { 80 } else { 443 };
            let name = uri_host(authority.host());
            match authority.port_u16().filter(|&port| port != default) {
                Some(port) => host == format!("{name}:{port}").as_bytes(),
                None => host == name.as_bytes() || host == format!("{name}:{default}").as_bytes(),
            }
        }
        // Authority-form: the target as sent.
        (None, Some(authority)) => host == authority.as_str().as_bytes(),
        _ => true,
    };
    (!names_target || !host_is_valid(host)).then_some("an invalid Host header")
}

/// A host as `System.Uri` writes it: an IPv4 address in dotted decimal
/// ([`uri_ipv4`]), an IPv6 literal in its canonical form, a name lower-cased.
fn uri_host(host: &str) -> String {
    if let Some(address) = uri_ipv4(host) {
        return address.to_string();
    }
    match host
        .strip_prefix('[')
        .and_then(|literal| literal.strip_suffix(']'))
        .and_then(|literal| literal.parse::<std::net::Ipv6Addr>().ok())
    {
        Some(address) => format!("[{address}]"),
        None => host.to_ascii_lowercase(),
    }
}

/// `System.Uri`'s reading of an IPv4 host (`IPv4AddressHelper`, measured on
/// Jellyfin 12.4): one to four dot-separated numbers, each decimal, octal
/// after a leading `0` or hexadecimal after `0x`, the last one filling the
/// bytes the others leave (`127.1` is `127.0.0.1`, `0x7f.1` too). Anything
/// else (`256.1.1.1`, `08.1.1.1`, a trailing dot) is a name.
fn uri_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    let mut values = Vec::with_capacity(4);
    for part in host.split('.') {
        let (digits, radix) = match part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            Some(hex) => (hex, 16),
            None if part.len() > 1 && part.starts_with('0') => (&part[1..], 8),
            None => (part, 10),
        };
        if digits.is_empty() || !digits.chars().all(|digit| digit.is_digit(radix)) {
            return None;
        }
        values.push(u64::from_str_radix(digits, radix).ok()?);
    }
    let (last, leading) = values.split_last()?;
    // The bytes the last number fills: four for one number, one for four.
    let last_bytes = 4_usize
        .checked_sub(leading.len())
        .filter(|&bytes| bytes > 0)?;
    if leading.iter().any(|&value| value > 255) || *last >> (8 * last_bytes) != 0 {
        return None;
    }
    let leading = leading
        .iter()
        .fold(0, |address, &value| (address << 8) | value);
    let address = (leading << (8 * last_bytes)) | last;
    u32::try_from(address).ok().map(std::net::Ipv4Addr::from)
}

/// Kestrel's `HttpUtilities.IsHostHeaderValid`: empty, or a name of
/// `HttpCharacters`' host characters or a bracketed IPv6 address, then
/// optionally `:` and a port of at least one digit.
fn host_is_valid(host: &[u8]) -> bool {
    // RFC 3986's reg-name without "*+,;=" and percent-encoding, as Http.Sys.
    let in_name = |byte: &u8| byte.is_ascii_alphanumeric() || b"!$&'()-._~".contains(byte);
    let port_is_valid = |rest: &[u8]| match rest {
        [b':', digits @ ..] => !digits.is_empty() && digits.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    match host {
        [] => true,
        [b'[', rest @ ..] => rest
            .iter()
            .position(|&byte| byte == b']')
            .is_some_and(|end| {
                // `[::1]` is the shortest.
                end >= 3
                    && rest[..end]
                        .iter()
                        .all(|byte| byte.is_ascii_hexdigit() || b":.".contains(byte))
                    && (end + 1 == rest.len() || port_is_valid(&rest[end + 1..]))
            }),
        [b':', ..] => false,
        _ => host
            .iter()
            .position(|byte| !in_name(byte))
            .is_none_or(|end| port_is_valid(&host[end..])),
    }
}

/// Where the requests refused before routing depart from Kestrel's, each with
/// its fix path.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "a record for readers; a test checks its form")
)]
const KESTREL_REFUSAL_DIVERGENCES: &[&str] = &[
    "hyper refuses a header value holding a \
     control byte other than a tab (0x01-0x08, 0x0B, 0x0C, 0x0E-0x1F and 0x7F, each \
     measured on Jellyfin 12.4) with an empty 400 before any of Ferrofin's code runs; \
     Kestrel takes them and Jellyfin serves the request. Fix path: gl-1848; httparse, \
     hyper's HTTP/1 parser, has no option to take them, so one proposed upstream, or a \
     patched httparse until it lands.",
    "hyper answers a request line naming an HTTP version other than 1.0 and 1.1 \
     (HTTP/1.2, HTTP/2.0, http/1.1) with 400; Kestrel answers 505. Fix path: gl-1848; \
     the version token is gone once hyper has refused the request, so the answer has \
     to come from below it, at the socket, where the connection limits already see \
     the request's bytes.",
    "hyper takes a Content-Length sent twice with the same value, keeping one; Kestrel \
     refuses it (400). Fix path: gl-1848; hyper drops the second line before any of \
     Ferrofin's code runs (proto/h1/role.rs), so the refusal has to come from hyper or \
     from below it.",
    "hyper refuses a Content-Length with a sign (+1) with 400; Kestrel takes it. Fix \
     path: gl-1848; the refusal is hyper's own Content-Length reading \
     (hyper::headers::from_digits), not httparse's.",
    "http drops a request target's fragment (#...) before any of Ferrofin's code runs, \
     so the request is served on the path before it; Kestrel keeps the fragment in the \
     path (404) and refuses one holding a byte outside ASCII (400). Fix path: gl-1848; \
     only the raw request line still holds the fragment.",
    "http reads a target's scheme ignoring case, so HTTP://a/... is served as an \
     absolute-form target; Kestrel takes only a lower-case http:// or https:// as \
     one and refuses HTTP://a/... (400) as an authority-form target holding a '/'. \
     Fix path: gl-1850; the scheme's case is gone before any of Ferrofin's code runs.",
    "An asterisk-form target with a method other than OPTIONS, and an authority-form \
     one with a method other than CONNECT, are routed (404) where Kestrel answers 405 \
     with Allow; OPTIONS * and CONNECT reach Jellyfin's pipeline with an empty path \
     (302 to web/), where Ferrofin answers them 404. Fix path: gl-1850.",
    "An absolute-form IPv6 host embedding an IPv4 address other than ::ffff:a.b.c.d \
     (::1.2.3.4, ::ffff:0:1.2.3.4, ISATAP) is compared in Rust's hexadecimal form; \
     System.Uri writes it dotted, so Host must name it dotted on Jellyfin. Fix path: \
     gl-1850.",
];

/// A lifetime's serve loops, one per listening address, all stopped by the
/// same trigger. Dropping it aborts them and closes the listeners.
struct Serving {
    servers: tokio::task::JoinSet<std::io::Result<()>>,
    stop: tokio::sync::watch::Sender<bool>,
    limits: connection_limits::ConnectionLimits,
}

impl Serving {
    /// Starts serving `app` on every listener.
    fn start(
        listeners: impl IntoIterator<Item = listen::ServedListener>,
        app: &axum::Router,
    ) -> Self {
        Self::start_with_limits(listeners, app, connection_limits::KESTREL_LIMITS)
    }

    /// Starts serving `app` on every listener, under `limits`.
    fn start_with_limits(
        listeners: impl IntoIterator<Item = listen::ServedListener>,
        app: &axum::Router,
        limits: connection_limits::ConnectionLimits,
    ) -> Self {
        let (stop, _) = tokio::sync::watch::channel(false);
        let mut serving = Self {
            servers: tokio::task::JoinSet::new(),
            stop,
            limits,
        };
        serving.serve(listeners, app);
        serving
    }

    /// Serves `app` on more listeners, stopped by the same trigger, behind
    /// Kestrel's own refusals ([`kestrel_refusals`]).
    fn serve(
        &mut self,
        listeners: impl IntoIterator<Item = listen::ServedListener>,
        app: &axum::Router,
    ) {
        let app = axum::Router::new()
            .fallback_service(axum::middleware::from_fn(kestrel_refusals).layer(app.clone()));
        for listener in listeners {
            let mut stop = self.stop.subscribe();
            let app = app.clone();
            let listener = connection_limits::LimitedListener::new(listener, self.limits);
            self.servers.spawn(async move {
                // Each connection's peer (`ConnectInfo`, which handlers read, e.g.
                // `GET /System/Endpoint`) and the address it was accepted on, which
                // the IP gate compares with it (C# `IsLocal()`).
                let make_service = tower::service_fn(
                    move |stream: axum::serve::IncomingStream<
                        '_,
                        connection_limits::LimitedListener<listen::ServedListener>,
                    >| {
                        let peer = *stream.remote_addr();
                        let local = stream.io().inner().local_addr().ok();
                        let transport = stream.io().inner().transport();
                        let requests = stream.io().requests();
                        let app = app.clone();
                        async move {
                            let service = tower::ServiceBuilder::new()
                                .map_request(move |mut request: axum::extract::Request| {
                                    let extensions = request.extensions_mut();
                                    extensions.insert(axum::extract::ConnectInfo(peer));
                                    extensions.insert(transport);
                                    if let Some(local) = local {
                                        extensions.insert(
                                            ferrofin_api::ip_access::ConnectionLocalAddr(local),
                                        );
                                    }
                                    request
                                })
                                .service(app);
                            Ok::<_, !>(connection_limits::track_requests(requests, service))
                        }
                    },
                );
                axum::serve(listener, make_service)
                    .with_graceful_shutdown(async move {
                        let _ = stop.wait_for(|stopped| *stopped).await;
                    })
                    .await
            });
        }
    }

    /// Closes the listeners, so that their addresses can be bound again, and each
    /// connection after the request it is on.
    async fn close(mut self) {
        self.servers.shutdown().await;
    }

    /// Serves until the shutdown trigger fires and the drain completes — or
    /// `timeout_secs` after the trigger, whichever comes first (Kestrel's
    /// `HostOptions.ShutdownTimeout`). Unbounded, a client mid-stream would keep
    /// the old host alive — listener already closed — for as long as it kept
    /// reading, so a restart during playback never came back. Dropping the serve
    /// future past the deadline aborts the remaining connections.
    async fn drain(
        self,
        shutdown: impl std::future::Future<Output = std::time::Instant> + Send + 'static,
        timeout_secs: u32,
    ) -> anyhow::Result<()> {
        let Self {
            mut servers, stop, ..
        } = self;
        let (drain_started_tx, drain_started_rx) =
            tokio::sync::oneshot::channel::<std::time::Instant>();
        tokio::spawn(async move {
            let started = shutdown.await;
            let _ = stop.send(true);
            let _ = drain_started_tx.send(started);
        });
        let deadline = async move {
            let started = drain_started_rx
                .await
                .unwrap_or_else(|_| std::time::Instant::now());
            let target = tokio::time::Instant::from_std(started)
                + std::time::Duration::from_secs(u64::from(timeout_secs));
            tokio::time::sleep_until(target).await;
        };
        let serve = async {
            while let Some(finished) = servers.join_next().await {
                finished
                    .context("a listener task failed")?
                    .context("server error")?;
            }
            Ok(())
        };
        tokio::select! {
            result = serve => result,
            () = deadline => {
                tracing::warn!(
                    timeout_s = timeout_secs,
                    "shutdown timeout elapsed — aborting the remaining connections"
                );
                Ok(())
            }
        }
    }
}

/// Plans and binds this lifetime's HTTP listeners, returning them with the
/// addresses they were planned on and the port clients are told about (the
/// first listener's; every address shares it).
async fn bind_http_listeners(
    config: &Config,
) -> anyhow::Result<(Vec<listen::Listener>, Vec<SocketAddr>, u16)> {
    // The same saved network settings `build_app_state` gives the shared
    // network manager, read before it exists.
    let paths = bootstrap::application_paths(config);
    let saved = state::load_network_configuration(&paths).await;
    let (port, _) = listen::ports(config, &saved);
    // Quiet: the shared manager logs the settings it ignores, once.
    let network =
        ferrofin_networking::NetworkManager::live(saved, Arc::new(ferrofin_networking::NullLogger));
    let addresses = listen_addresses(config, Some(&network), port);
    anyhow::ensure!(
        !addresses.is_empty(),
        "the network settings leave no address to listen on (IPv4 and IPv6 are both disabled)"
    );
    let listeners = listen::bind_all(&addresses)?;
    let port = listeners
        .first()
        .context("no listener was bound")?
        .local_addr()?
        .port();
    Ok((listeners, addresses, port))
}

/// The HTTPS redirect this lifetime serves: Jellyfin adds
/// `UseHttpsRedirection` when `RequireHttps` is set and it listens with HTTPS.
/// It points at the bound HTTPS port, so it follows the listeners.
fn https_redirect(wired: &WiredApp) -> Option<Arc<tls::HttpsRedirect>> {
    use ferrofin_traits::system::ServerApplicationHost as _;
    wired.https.as_ref().filter(|https| https.require).map(|_| {
        Arc::new(tls::HttpsRedirect {
            port: wired.app_host.https_port(),
            base: wired.base_url.clone(),
            network: wired.state.network.clone(),
            config: Arc::clone(&wired.state.config),
        })
    })
}

/// Binds this lifetime's HTTPS listeners, when the server listens with HTTPS:
/// Kestrel's `UseHttps` listener on the HTTPS port of every address the HTTP
/// port is bound on (`SetupJellyfinWebServer`). Returns them with the
/// addresses they were planned on.
fn bind_https_listeners(
    config: &Config,
    wired: &WiredApp,
) -> anyhow::Result<(Vec<listen::ServedListener>, Vec<SocketAddr>)> {
    use ferrofin_traits::system::ServerApplicationHost as _;
    let Some(https) = wired.https.as_ref() else {
        return Ok((Vec::new(), Vec::new()));
    };
    // The lifetime's HTTPS port (`listen::ports`): the host holds it until
    // the bound one replaces it.
    let port = wired.app_host.https_port();
    let network = wired
        .state
        .network
        .as_ref()
        .and_then(|network| network.read().ok());
    let addresses = listen_addresses(config, network.as_deref(), port);
    drop(network);
    let listeners = listen::bind_all(&addresses)
        .with_context(|| format!("failed to bind the HTTPS listeners on port {port}"))?
        .into_iter()
        .map(|listener| {
            tls::TlsListener::new(listener, Arc::clone(&https.config))
                .map(listen::ServedListener::Tls)
                .context("failed to start an HTTPS listener")
        })
        .collect::<anyhow::Result<_>>()?;
    Ok((listeners, addresses))
}

/// The addresses this lifetime listens on, on `port`: the operator's startup
/// bind when they pinned one, otherwise Jellyfin's `GetAllBindInterfaces` over
/// the saved network settings (`LocalNetworkAddresses`, `EnableIPv4`/`EnableIPv6`).
fn listen_addresses(
    config: &Config,
    network: Option<&ferrofin_networking::NetworkManager>,
    port: u16,
) -> Vec<SocketAddr> {
    let interfaces: Vec<listen::BindInterface> = network.map_or_default(|network| {
        network
            .get_all_bind_interfaces(false)
            .into_iter()
            .map(|interface| listen::BindInterface {
                address: interface.address,
                index: u32::try_from(interface.index).unwrap_or(0),
            })
            .collect()
    });
    listen::plan_addresses(
        config.bind_addr_explicit.then_some(config.bind_addr),
        port,
        &interfaces,
    )
}

/// The on-disk roots a scheduled backup restore writes to, resolved before the
/// configuration manager exists: the configured data/config dirs and database
/// file, plus `MetadataPath` read straight from `system.json` so a relocated
/// metadata tree is restored where the server will look for it.
fn boot_tree_roots(config: &Config) -> ferrofin_core::backup::TreeRoots {
    let mut roots = ferrofin_core::backup::TreeRoots::defaults(
        &config.data_dir,
        &config.config_dir,
        &config.database_path(),
    );
    if let Some(metadata) = ferrofin_core::backup::restored_metadata_root(&config.config_dir) {
        roots.metadata = metadata;
    }
    roots
}

/// The process's OS signal streams (SIGTERM + SIGINT on unix), created once
/// per process and shared by every server lifetime (the graceful-shutdown
/// future must be `'static`, hence the shared handle).
#[derive(Clone)]
struct Signals {
    streams: Arc<tokio::sync::Mutex<SignalStreams>>,
    /// Set once any signal has been observed: the loop must exit even if an
    /// API restart was requested in the same drain.
    fired: Arc<std::sync::atomic::AtomicBool>,
}

struct SignalStreams {
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
}

impl Signals {
    fn install() -> Self {
        #[cfg(unix)]
        let stream = |kind: tokio::signal::unix::SignalKind, name: &str| {
            match tokio::signal::unix::signal(kind) {
                Ok(stream) => Some(stream),
                Err(e) => {
                    tracing::warn!(error = %e, signal = name, "signal listener could not be installed");
                    None
                }
            }
        };
        Self {
            streams: Arc::new(tokio::sync::Mutex::new(SignalStreams {
                #[cfg(unix)]
                sigterm: stream(tokio::signal::unix::SignalKind::terminate(), "SIGTERM"),
                #[cfg(unix)]
                sigint: stream(tokio::signal::unix::SignalKind::interrupt(), "SIGINT"),
            })),
            fired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn fired(&self) -> bool {
        self.fired.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Sets the socket options of an accepted connection.
pub(crate) fn configure_accepted(stream: &mut tokio::net::TcpStream) {
    disable_nagle(stream);
    enable_keepalive(stream);
}

/// Turns TCP keep-alive on (`SO_KEEPALIVE`), so the kernel ends a connection
/// whose peer vanished without a FIN or RST. Nothing else would end one that is
/// running a request with no data to send, such as a stalled upload. Probe
/// timing stays the host's (`net.ipv4.tcp_keepalive_*`).
///
/// Kestrel sets no such option. A failure is logged and ignored, as
/// [`disable_nagle`]'s is.
fn enable_keepalive(stream: &tokio::net::TcpStream) {
    if let Err(error) = socket2::SockRef::from(stream).set_keepalive(true) {
        tracing::debug!(%error, "failed to set SO_KEEPALIVE on an accepted connection");
    }
}

/// Turns Nagle's algorithm off on every accepted connection (`TCP_NODELAY`).
///
/// Kestrel — the server Jellyfin runs on — sets `NoDelay` on accepted sockets by
/// default; `axum::serve` does not, so without this tap Ferrofin diverges from
/// Jellyfin by up to a delayed-ACK interval per response.
///
/// It matters because of how hyper writes a *streamed* response: the header
/// block goes out in one write, the body in the next. With Nagle on, the body's
/// trailing sub-MSS segment is held back until the peer acknowledges the header
/// segment — and on a reused keep-alive connection the peer has already left TCP
/// quick-ack mode, so that acknowledgement is the 40 ms delayed-ACK timer. Every
/// `ServeFile` response (posters and every other image, HLS segments,
/// subtitles, downloads) therefore paid a ~40 ms stall on a warm connection
/// while burning under 1 ms of CPU. JSON responses are unaffected — hyper emits
/// a known-length body in the same vectored write as the headers.
///
/// A failure to set the option is logged and ignored: it is an optimisation, not
/// a correctness requirement, and a connection that cannot take the sockopt must
/// still be served.
fn disable_nagle(stream: &tokio::net::TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        tracing::debug!(%error, "failed to set TCP_NODELAY on an accepted connection");
    }
}

/// The vendored Jellyfin OpenAPI spec, embedded so the metrics layer can label
/// requests with their Jellyfin `controller`/`action` (from each operation's
/// first tag + `operationId`) — prometheus-net parity. Only read when metrics
/// are enabled.
const OPENAPI_SPEC: &str = include_str!("../../../contracts/jellyfin-openapi-10.11.8.json");

/// Initialises the metrics pipeline, mounts `/metrics` + the HTTP tracking layer
/// onto `router`, and spawns the background gauge sampler. Returns the
/// sampler task to abort when the server drains, or `None` if
/// init fails (logged; the server continues without metrics).
fn enable_metrics_endpoint(
    router: &mut Router,
    state: &ferrofin_api::AppState,
    db: &ferrofin_db::Database,
    sample_interval_seconds: u32,
    scan_duration_buckets: Option<&[f64]>,
    process: &mut Option<ProcessMetrics>,
) -> Option<tokio::task::JoinHandle<()>> {
    if process.is_none() {
        // `endpoint` labels are the axum route templates (`MatchedPath`), so key
        // the controller/action lookup by the same normalization the router applies.
        let route_labels = ferrofin_metrics::RouteLabels::from_openapi_spec(OPENAPI_SPEC, |p| {
            ferrofin_api::routes::normalize_contract_path(p)
        });
        match ferrofin_metrics::init(route_labels, tokio::runtime::Handle::current()) {
            Ok(handle) => {
                let gauges = metrics_wiring::register_gauges(&handle);
                metrics_wiring::install_subsystem_instruments(scan_duration_buckets);
                *process = Some(ProcessMetrics { handle, gauges });
                tracing::info!("prometheus metrics enabled at /metrics");
            }
            Err(e) => {
                tracing::warn!(error = %e, "metrics init failed — continuing without");
                return None;
            }
        }
    }
    let process = process.as_ref()?;
    *router = metrics_wiring::mount(std::mem::take(router), &process.handle, state);
    Some(metrics_wiring::spawn_sampler(
        process.gauges.clone(),
        Arc::clone(&state.sessions),
        db.clone(),
        sample_interval_seconds,
    ))
}

/// Rewrites a request's path to its canonical Jellyfin case before routing
/// (the query string is passed through unchanged), and its method to upper
/// case: ASP.NET routing matches a method ignoring case, so Jellyfin answers
/// `get` as it answers `GET` (measured on Jellyfin 12.4), where axum's router
/// compares methods exactly. A lower-case `head` reaches the HEAD routes and
/// keeps its body, as on Jellyfin, where Kestrel drops the body only for a
/// method it parsed as `HEAD` (hyper does the same). On a route with no HEAD
/// action it meets the GET handler, as `HEAD` does (gl-1840).
///
/// Jellyfin's API is case-insensitive (ASP.NET); axum's router is case-sensitive,
/// and clients call some paths in non-canonical case (e.g. `/Localization/countries`).
/// [`ferrofin_api::routes::canonicalize_path`] re-cases route literals to the
/// registered form while preserving parameter values, returning `None` for paths
/// that match no API route (`/web/*` assets, health) so their case stays significant.
/// Applied as an OUTER layer so `next.run` re-enters routing with the rewritten path.
async fn canonicalize_path_case(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = request.method().as_str();
    if method.bytes().any(|byte| byte.is_ascii_lowercase())
        && let Ok(upper) = axum::http::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
    {
        *request.method_mut() = upper;
    }
    // Path: re-case to the registered route where recognized (asset/unknown paths
    // return `None` and keep their significant case). Query keys are left as
    // sent: `ferrofin_api::extract::Query` binds them to each handler's members
    // ignoring case, as ASP.NET does. Preserve the original query for
    // authentication, streaming URLs and plugin forwarding.
    // Jellyfin's `/health` is an ASP.NET route too, so its case is not
    // significant either, unlike Ferrofin's own `/health/live` and `/health/ready`.
    let path = request.uri().path();
    let canonical = if path.eq_ignore_ascii_case("/health") || path.eq_ignore_ascii_case("/health/")
    {
        Some(path.to_ascii_lowercase())
    } else {
        ferrofin_api::routes::canonicalize_path(path)
    };
    if let Some(new_path) = canonical
        && new_path != path
    {
        let target = match request.uri().query() {
            Some(q) => format!("{new_path}?{q}"),
            None => new_path,
        };
        // Origin-form request URI (path + query, no scheme/authority), so
        // rebuilding it from the parts is lossless.
        if let Ok(uri) = target.parse() {
            *request.uri_mut() = uri;
        }
    }
    next.run(request).await
}

/// Mounts a static web client at `/web` (with an SPA `index.html` fallback) and
/// redirects `/` → `/web/`, when `web_dir` contains an `index.html`.
///
/// Ferrofin serves whatever static bundle the operator places in `web_dir` — e.g.
/// a built [`jellyfin-web`](https://github.com/jellyfin/jellyfin-web) `dist/`.
/// The web client talks to Ferrofin over the same-origin HTTP API, exactly as it
/// would against upstream Jellyfin. If the directory has no `index.html` the
/// server runs API-only and `/` returns `404`. The API is unaffected either
/// way: its routes under `/web` (`/web/ConfigurationPages`,
/// `/web/ConfigurationPage`) match before the static mount.
fn mount_web(
    router: Router,
    web_dir: &Path,
    transformations: Arc<dyn ferrofin_traits::plugins::FileTransformationService>,
    state: &ferrofin_api::AppState,
) -> Router {
    let index = web_dir.join("index.html");
    if !index.is_file() {
        tracing::info!(
            web_dir = %web_dir.display(),
            "no web client bundle (index.html) found — serving API only"
        );
        return router;
    }
    tracing::info!(web_dir = %web_dir.display(), "serving static web client at /web");
    // NOTE: no SPA/history fallback. jellyfin-web uses hash routing (`/web/#!/…`)
    // and lazy webpack chunks, so a missing file MUST return 404 — falling back to
    // `index.html` (text/html) would feed HTML to a chunk load and crash the app
    // (black screen). `ServeDir` serves `index.html` for the `/web/` directory
    // request on its own (append-index-on-directories is on by default).
    //
    // `index.html` references its assets **relatively** (`src="runtime.bundle.js"`),
    // so they only resolve when the document is loaded from the trailing-slash
    // `/web/` (base `…/web/`); loaded from a bare `/web`, the browser resolves them
    // against the server root and every asset 404s. `nest_service("/web", …)` serves
    // both `/web` and `/web/*`, so a bare `/web` would wrongly serve `index.html`
    // in-place. We can't add a `route("/web", …)` redirect (axum rejects the
    // duplicate `/web` and panics), so a thin middleware layer redirects the exact
    // `/web` path to `/web/` **before** it reaches the nested `ServeDir`.
    // The File Transformation pipeline runs as a layer in front of `ServeDir`:
    // a matching file is read, transformed, and served directly; everything
    // else falls through to the plain static serving. The pipeline self-gates
    // on the File Transformation plugin's enabled flag, so with it disabled
    // every request takes the `needs_transformation → false` fast path.
    let web_root = web_dir.to_path_buf();
    let transform_layer = axum::middleware::from_fn(move |req: Request, next: Next| {
        let transformations = Arc::clone(&transformations);
        let web_root = web_root.clone();
        async move { transform_web_file(&transformations, &web_root, req, next).await }
    });
    // The JavaScript Injector's loader goes in outside the File Transformation
    // pipeline, so it lands in the page any transformation produced, and inside
    // compression, so it reads the page uncompressed.
    let injector = state.javascript_injector.clone();
    let inject_layer = axum::middleware::from_fn(move |req: Request, next: Next| {
        let injector = injector.clone();
        async move {
            match injector {
                Some(injector) => inject_web_index(&injector, req, next).await,
                None => next.run(req).await,
            }
        }
    });
    // Ferrofin's name goes into the manifest and the translation files at the
    // same place, for the same reasons.
    let injector = state.javascript_injector.clone();
    let brand_layer = axum::middleware::from_fn(move |req: Request, next: Next| {
        let injector = injector.clone();
        async move {
            match injector {
                Some(injector) => brand_web_file(&injector, req, next).await,
                None => next.run(req).await,
            }
        }
    });
    let injector = state.javascript_injector.clone();
    let web_root = web_dir.to_path_buf();
    let logo_layer = axum::middleware::from_fn(move |req: Request, next: Next| {
        let injector = injector.clone();
        let web_root = web_root.clone();
        async move {
            match injector {
                Some(injector) => replace_web_logo(&injector, &web_root, req, next).await,
                None => next.run(req).await,
            }
        }
    });
    let web = Router::new()
        .nest_service("/web", ServeDir::new(web_dir))
        .layer(axum::middleware::from_fn(redirect_bare_web))
        .layer(transform_layer)
        .layer(inject_layer)
        .layer(brand_layer)
        .layer(logo_layer)
        .layer(axum::middleware::from_fn(no_cache_web_index))
        // `ExceptionMiddleware`, inside the layers below as in `create_router`.
        .layer(axum::middleware::from_fn(
            ferrofin_api::panic_boundary::panic_boundary_layer,
        ));
    // Startup's response-time, compression and CORS middleware sit above
    // `UseStaticFiles` (and so above the File Transformation answer too), and
    // the API router's layers never see a route added after them. `/` is
    // redirected outside the base-URL `Map` upstream, so it stays bare.
    ferrofin_api::startup_layers(web, state)
        .merge(router)
        .route("/", get(|| async { Redirect::permanent("/web/") }))
}

/// Serves a `/web` file through the File Transformation pipeline when a
/// registered transformation matches it and would change it; a matched file
/// no step would change now goes to the static `ServeDir` with `no-cache`, and
/// all other requests pass through to it untouched.
///
/// Port of the File Transformation plugin's `FileTransformationMiddleware`: it
/// reads the matched file, runs the pipeline over its text, and responds with
/// the transformed contents (binary files fall through untouched). A matched
/// path the static server answers `404` is made from nothing: the pipeline
/// runs over an empty file, and what it makes is served as that file, typed
/// by its extension; when it makes nothing, the `404` stands.
async fn transform_web_file(
    transformations: &Arc<dyn ferrofin_traits::plugins::FileTransformationService>,
    web_root: &Path,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if req.method() == axum::http::Method::GET
        // A directory request IS the index request: jellyfin-web is an SPA
        // that browsers always enter at `/web/` (deep links are hash
        // fragments), so the bare directory must run the index.html
        // transforms — falling through to ServeDir's own index handling
        // would serve it untransformed and no client would ever see an
        // index-targeted transform (e.g. an injected plugin script tag).
        && let Some(rel) = path
            .strip_prefix("/web/")
            .map(|r| if r.is_empty() { "index.html" } else { r })
        // Reject any path that could escape the web root (`..`, absolute).
        && !Path::new(rel).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
        && transformations.needs_transformation(rel).await
    {
        if !transformations.would_transform(rel).await {
            // No matching step would change the file now (Intro Skipper's
            // patch while its opt-in is off, the default), so the static
            // server sends it, with its validators and `Range`, instead of
            // the pipeline copying and hashing it. The plugin's middleware
            // runs such a step; the bytes are the same. `no-cache`, as the
            // pipeline's answer has: a step that turns on reaches a browser
            // holding the file at its next load.
            let mut response = next.run(req).await;
            response.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-cache"),
            );
            return response;
        }
        let if_none_match = req
            .headers()
            .get(axum::http::header::IF_NONE_MATCH)
            .cloned();
        let rel = rel.to_owned();
        let Ok(bytes) = tokio::fs::read(web_root.join(&rel)).await else {
            // Not a file this process can read: the static server answers,
            // and only its `404` is made from nothing.
            let response = next.run(req).await;
            if response.status() != axum::http::StatusCode::NOT_FOUND {
                return response;
            }
            let made = transformations
                .run_transformation(&rel, String::new())
                .await;
            if made.is_empty() {
                tracing::debug!(
                    path = rel,
                    "file transformations made nothing for a missing web file"
                );
                return response;
            }
            return transformed_web_file(&rel, made, if_none_match.as_ref());
        };
        if let Ok(text) = String::from_utf8(bytes) {
            let transformed = transformations.run_transformation(&rel, text).await;
            return transformed_web_file(&rel, transformed, if_none_match.as_ref());
        }
    }
    next.run(req).await
}

/// The pipeline's answer for `/web` file `rel`: `contents`, typed by the
/// file's extension, with the plugin's validators: an `ETag` over the
/// transformed bytes and `no-cache`, and no `Last-Modified` (so no
/// `If-Modified-Since` to answer); an equal `If-None-Match` gets a `304`. A
/// changed transform revalidates to a `200`, never stale.
fn transformed_web_file(
    rel: &str,
    contents: String,
    if_none_match: Option<&axum::http::HeaderValue>,
) -> Response {
    let etag = content_etag(contents.as_bytes());
    let validators = [
        (axum::http::header::ETAG, etag.as_str()),
        (axum::http::header::CACHE_CONTROL, "no-cache"),
    ];
    if if_none_match.is_some_and(|v| v.as_bytes() == etag.as_bytes()) {
        return (axum::http::StatusCode::NOT_MODIFIED, validators).into_response();
    }
    (
        [(axum::http::header::CONTENT_TYPE, web_file_mime(rel))],
        validators,
        contents,
    )
        .into_response()
}

/// Adds the JavaScript Injector's loader to `/web`'s `index.html`, and removes
/// a loader block an earlier version of the plugin left in the file, in the
/// response only: the web directory is never written (D1).
///
/// Port of the plugin's `ScriptInjectionStartupFilter.InvokeAsync`: a `GET` of
/// `…/web/` or `…/web/index.html` is passed on without `Range` or `If-Range`,
/// so the page comes back whole, and a `200` HTML answer is handed to the
/// plugin. A page it changed goes out as `text/html;charset=utf-8` with its new
/// length and without `ETag`, `Last-Modified` or `Accept-Ranges`, since it
/// differs on every request; one it left alone goes out as it came. Unlike
/// upstream, `If-None-Match` and `If-Modified-Since` are dropped too: a browser
/// holding the page from before the plugin was enabled would otherwise be
/// answered `304` and never run the loader. They are dropped while the plugin
/// is disabled too, so the page is then always a whole `200`. A page that is
/// not UTF-8 goes out as it came, without the loader; a page that cannot be
/// read answers `500` with upstream's error text, as its exception handler
/// would.
async fn inject_web_index(
    injector: &Arc<dyn ferrofin_traits::javascript_injector::JavaScriptInjectorManager>,
    mut req: Request,
    next: Next,
) -> Response {
    use axum::http::header;
    let ends_with = |path: &str, tail: &str| {
        path.len() >= tail.len()
            && path.as_bytes()[path.len() - tail.len()..].eq_ignore_ascii_case(tail.as_bytes())
    };
    let path = req.uri().path();
    if req.method() != axum::http::Method::GET
        || !(ends_with(path, "/web/") || ends_with(path, "/web/index.html"))
    {
        return next.run(req).await;
    }
    for name in [
        header::RANGE,
        header::IF_RANGE,
        header::IF_NONE_MATCH,
        header::IF_MODIFIED_SINCE,
    ] {
        req.headers_mut().remove(name);
    }
    let response = next.run(req).await;
    let is_html = response.status() == axum::http::StatusCode::OK
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/html"));
    if !is_html {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            // The body is spent, so there is no page left to send as it came:
            // the answer of upstream's `ExceptionMiddleware` instead.
            tracing::error!(%error, "could not read the web client's index.html");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain")],
                ferrofin_api::panic_boundary::ERROR_BODY,
            )
                .into_response();
        }
    };
    let rewritten = if let Ok(html) = std::str::from_utf8(&bytes) {
        injector.rewrite_index(html).await
    } else {
        tracing::debug!("the web client's index.html is not UTF-8; sent without the loader");
        None
    };
    let Some(page) = rewritten else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    parts.headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/html;charset=utf-8"),
    );
    parts.headers.insert(
        header::CONTENT_LENGTH,
        axum::http::HeaderValue::from(page.len()),
    );
    for name in [header::ETAG, header::LAST_MODIFIED, header::ACCEPT_RANGES] {
        parts.headers.remove(name);
    }
    Response::from_parts(parts, axum::body::Body::from(page))
}

/// Answers a `GET` or `HEAD` of a `/web` file the JavaScript Injector may give
/// Ferrofin's name (`manifest.json`, a translation file) with the whole file
/// as the inner layers send it, rewritten by the plugin while its branding is
/// on (D1 of the "Ferrofin branding in the web client" plan), in the response
/// only. It goes out `no-cache`, with an `ETag` of what was sent and a `304`
/// for an equal `If-None-Match`, as [`transform_web_file`] answers, and
/// without `Last-Modified` or `Accept-Ranges`: so a change of the switch or
/// of the plugin's enabled flag reaches a browser at its next load, whichever
/// version it holds. `Range` and the other conditions are not passed on, so
/// the inner layers always send the whole file. A file that cannot be read
/// whole answers `500`, as [`inject_web_index`] does; any other status goes
/// out as it came. Every other request passes through, among them a path
/// spelled as no browser sends one for jellyfin-web (`%6D`, `//`): the name
/// is matched as sent, not decoded, as with [`replace_web_logo`].
async fn brand_web_file(
    injector: &Arc<dyn ferrofin_traits::javascript_injector::JavaScriptInjectorManager>,
    mut req: Request,
    next: Next,
) -> Response {
    use axum::http::{HeaderValue, Method, StatusCode, header};
    let rel = match req.uri().path().strip_prefix("/web/") {
        Some(rel)
            if matches!(*req.method(), Method::GET | Method::HEAD)
                && injector.brands_web_file(rel) =>
        {
            rel.to_owned()
        }
        _ => return next.run(req).await,
    };
    let if_none_match = req.headers_mut().remove(header::IF_NONE_MATCH);
    for name in [header::IF_MODIFIED_SINCE, header::RANGE, header::IF_RANGE] {
        req.headers_mut().remove(name);
    }
    // A `HEAD` answer has no body to rewrite: its headers come from the `GET`.
    *req.method_mut() = Method::GET;
    let response = next.run(req).await;
    if response.status() != StatusCode::OK {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!(%error, path = %rel, "could not read a web client file");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain")],
                ferrofin_api::panic_boundary::ERROR_BODY,
            )
                .into_response();
        }
    };
    let rebranded = match std::str::from_utf8(&bytes) {
        Ok(text) => injector.rebrand_web_file(&rel, text).await,
        Err(_) => None,
    };
    let body = rebranded.map_or(bytes, axum::body::Bytes::from);
    let etag = content_etag(&body);
    let validators = [
        (header::ETAG, etag.as_str()),
        (header::CACHE_CONTROL, "no-cache"),
    ];
    if if_none_match.is_some_and(|v| v.as_bytes() == etag.as_bytes()) {
        return (StatusCode::NOT_MODIFIED, validators).into_response();
    }
    // `parts` is applied last, over `validators`: drop what they replace.
    for name in [
        header::ETAG,
        header::CACHE_CONTROL,
        header::LAST_MODIFIED,
        header::ACCEPT_RANGES,
    ] {
        parts.headers.remove(name);
    }
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
    (parts, validators, body).into_response()
}

/// Answers a `GET` or `HEAD` of a `/web` file jellyfin-web keeps a square
/// Jellyfin logo in with what the JavaScript Injector says: Ferrofin's image,
/// with an `ETag` of it and a `304` for an equal `If-None-Match`, as
/// [`transform_web_file`] answers; or the file on disk. Either goes out
/// `no-cache`, so a change of the plugin's switch reaches a browser at its
/// next load. A logo file the web directory does not hold is not made up: it
/// answers as without the plugin. Every other request passes through.
async fn replace_web_logo(
    injector: &Arc<dyn ferrofin_traits::javascript_injector::JavaScriptInjectorManager>,
    web_root: &Path,
    req: Request,
    next: Next,
) -> Response {
    use axum::http::{HeaderValue, Method, StatusCode, header};
    use ferrofin_traits::javascript_injector::WebLogo;
    let logo = match req.uri().path().strip_prefix("/web/") {
        Some(rel) if matches!(*req.method(), Method::GET | Method::HEAD) => {
            injector.logo_override(rel).await.map(|logo| (rel, logo))
        }
        _ => None,
    };
    let Some((rel, logo)) = logo else {
        return next.run(req).await;
    };
    // `rel` matched a logo file name: no `..`, no root. It is the path as
    // sent, not decoded: a spelling no browser sends for jellyfin-web
    // (`%2E`, `//`) goes to `ServeDir` unreplaced, as with `transform_web_file`.
    let on_disk = tokio::fs::metadata(web_root.join(rel))
        .await
        .is_ok_and(|meta| meta.is_file());
    let image = match logo {
        WebLogo::Replaced(image) if on_disk => image,
        WebLogo::Replaced(_) | WebLogo::Kept => {
            let mut response = next.run(req).await;
            if on_disk {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            }
            return response;
        }
    };
    let etag = content_etag(image.bytes);
    let validators = [
        (header::ETAG, etag.as_str()),
        (header::CACHE_CONTROL, image.cache_control),
    ];
    if req
        .headers()
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v.as_bytes() == etag.as_bytes())
    {
        return (StatusCode::NOT_MODIFIED, validators).into_response();
    }
    (
        [(header::CONTENT_TYPE, image.content_type)],
        validators,
        image.bytes,
    )
        .into_response()
}

/// The `ETag` of a body the server makes up (a transformed file, as the File
/// Transformation plugin computes it, a replaced logo, or a branded web client
/// file): the first 8 bytes of the SHA-256 of its contents, as quoted lowercase
/// hex.
fn content_etag(contents: &[u8]) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(contents);
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    format!("\"{:016x}\"", u64::from_be_bytes(first))
}

/// The MIME type for a transformed web file, from its extension, as ASP.NET's
/// `FileExtensionContentTypeProvider` maps the web client's text types, which
/// the static server (`ServeDir`) gives them too; `application/octet-stream`
/// for any other, as the plugin types a file it makes. HTML says it is UTF-8,
/// which the pipeline's output always is.
fn web_file_mime(path: &str) -> &'static str {
    let extension = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("htm" | "html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("map" | "txt") => "text/plain",
        Some("xml") => "text/xml",
        Some("csv") => "text/csv",
        Some("md") => "text/markdown",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

/// Sends `/web`'s `index.html` with `Cache-Control: no-cache`, as Jellyfin's
/// static-file `OnPrepareResponse` does (`Jellyfin.Server/Startup.cs`), so a
/// browser revalidates the page instead of running a heuristically cached copy
/// after an upgrade. A directory request is an `index.html` request.
///
/// Upstream sets it on every status its static-file middleware answers with
/// (`200`, `206`, `304`, `412`, `416`), never on a miss that falls through.
async fn no_cache_web_index(req: Request, next: Next) -> Response {
    let index = req
        .uri()
        .path()
        .strip_prefix("/web/")
        .is_some_and(|rel| matches!(rel.rsplit('/').next(), Some("" | "index.html")));
    let mut response = next.run(req).await;
    let status = response.status();
    if index
        && (status.is_success()
            || matches!(
                status,
                axum::http::StatusCode::NOT_MODIFIED
                    | axum::http::StatusCode::PRECONDITION_FAILED
                    | axum::http::StatusCode::RANGE_NOT_SATISFIABLE
            ))
    {
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-cache"),
        );
    }
    response
}

/// Redirects the exact path `/web` (no trailing slash) to `/web/`, so
/// jellyfin-web's relative asset URLs resolve under `/web/` rather than the
/// server root. All other requests (including `/web/` and `/web/*`) pass through
/// untouched.
async fn redirect_bare_web(req: Request, next: Next) -> Response {
    if req.uri().path() == "/web" {
        return Redirect::permanent("/web/").into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::mount_web;
    use axum::Router;

    use axum::body::Body;
    use axum::http::{Request, StatusCode, Version};
    use ferrofin_traits::plugins::FileTransformationService;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    /// gl-2053: a save that changes the startup-wizard flag queues a library
    /// scan, in either direction as upstream's handler does; a save that leaves
    /// it as recorded, and a named configuration save, queue none.
    #[test]
    fn the_wizard_listener_queues_a_scan_only_when_the_flag_changes() {
        use ferrofin_model::configuration::ServerConfiguration;
        use ferrofin_traits::configuration::ConfigurationUpdate;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let scans = Arc::new(AtomicUsize::new(0));
        let listener = {
            let scans = Arc::clone(&scans);
            super::wizard_change_scan_listener(false, move || {
                scans.fetch_add(1, Ordering::SeqCst);
            })
        };
        let save = |completed| {
            ConfigurationUpdate::Server(Arc::new(ServerConfiguration {
                is_startup_wizard_completed: completed,
                ..ServerConfiguration::default()
            }))
        };
        listener(&save(false));
        assert_eq!(scans.load(Ordering::SeqCst), 0, "unchanged: no scan");
        listener(&save(true));
        assert_eq!(scans.load(Ordering::SeqCst), 1, "completed: one scan");
        listener(&save(true));
        listener(&ConfigurationUpdate::Named {
            key: "network".to_owned(),
            json: "{}".into(),
        });
        assert_eq!(scans.load(Ordering::SeqCst), 1, "no change since");
        listener(&save(false));
        assert_eq!(scans.load(Ordering::SeqCst), 2, "cleared: one more scan");
    }

    /// gl-1123: only an API restart that no signal raced restarts the host and
    /// is announced as `ServerRestarting` (upstream's `ShouldRestart`); a
    /// shutdown or a signal exits the process.
    #[tokio::test]
    async fn only_an_api_restart_no_signal_raced_restarts_the_host() {
        use ferrofin_core::system_manager::LifecycleController as _;
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let lifecycle = crate::state::FerrofinLifecycleController::new(tx);
        assert!(
            !super::restarts_host(&lifecycle, false),
            "nothing was asked"
        );
        lifecycle.stop(true).await.expect("restart");
        assert!(
            super::restarts_host(&lifecycle, false),
            "POST /System/Restart or a backup restore"
        );
        assert!(
            !super::restarts_host(&lifecycle, true),
            "a signal exits whatever was asked"
        );
        lifecycle.stop(false).await.expect("shutdown");
        assert!(
            !super::restarts_host(&lifecycle, false),
            "POST /System/Shutdown"
        );
    }

    /// Every connection carries its peer (`ConnectInfo`, which handlers read)
    /// and the address it was accepted on (`ConnectionLocalAddr`, which the IP
    /// gate compares with it — C# `IsLocal()`).
    #[tokio::test]
    async fn each_connection_carries_its_peer_and_local_address() {
        use axum::extract::ConnectInfo;
        use ferrofin_api::ip_access::ConnectionLocalAddr;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = super::listen::bind("127.0.0.1:0".parse().expect("address")).expect("bind");
        let address = axum::serve::Listener::local_addr(&listener).expect("local address");
        let router = Router::new().route(
            "/probe",
            axum::routing::get(
                |ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
                 axum::Extension(ConnectionLocalAddr(local)): axum::Extension<
                    ConnectionLocalAddr,
                >| async move { format!("peer={} local={local}", peer.ip()) },
            ),
        );
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(super::serve_until_drained(
            vec![crate::listen::ServedListener::Plain(listener)],
            router,
            async move {
                let _ = stopped.await;
            },
            1,
            "",
            None,
        ));

        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(b"GET /probe HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .expect("request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("response");
        let _ = stop.send(());
        server.await.expect("join").expect("serve");

        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            response.ends_with(&format!("peer=127.0.0.1 local={address}")),
            "{response}"
        );
    }

    /// A path holding a NUL, a request target outside ASCII (its path or its
    /// query) and a header value that is not UTF-8 are Kestrel's empty `400`,
    /// and the connection closes after it, on the startup server and the
    /// lifetime's router alike, as are a `Host` Kestrel refuses and the heads
    /// hyper refuses itself; a NUL in the query, a percent-encoded target, a
    /// UTF-8 header value and a `Host` Kestrel takes reach the route (measured
    /// on Jellyfin 12.4).
    #[rstest::rstest]
    #[case::starting(true)]
    #[case::ready(false)]
    #[tokio::test]
    async fn what_kestrel_refuses_is_refused_on_every_listener(#[case] starting: bool) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = super::listen::bind("127.0.0.1:0".parse().expect("address")).expect("bind");
        let address = axum::serve::Listener::local_addr(&listener).expect("local address");
        let app = if starting {
            crate::startup::dispatcher(crate::startup::Ready::default())
        } else {
            let router =
                Router::new().route("/echo/{value}", axum::routing::get(|| async { "ok" }));
            super::lifetime_app(router, "/jellyfin", None)
        };
        let _serving =
            super::Serving::start(vec![crate::listen::ServedListener::Plain(listener)], &app);
        // Each a request line and its headers.
        let refused: [&[u8]; 25] = [
            b"GET /jellyfin/echo/1%00 HTTP/1.1\r\nHost: x\r\n",
            b"GET /System/Info/Public%00 HTTP/1.1\r\nHost: x\r\n",
            b"GET /x%00 HTTP/1.1\r\nHost: x\r\n",
            b"GET /jellyfin/echo/caf\xC3\xA9 HTTP/1.1\r\nHost: x\r\n",
            b"GET /jellyfin/echo/1?q=caf\xC3\xA9 HTTP/1.1\r\nHost: x\r\n",
            b"GET /x HTTP/1.1\r\nHost: x\r\nX-Test: caf\xE9\r\n",
            b"GET /x HTTP/1.1\r\nHost: x\r\nUser-Agent: \xC0\xAF\r\n",
            b"GET /x HTTP/1.1\r\nHost: x\r\nX-Forwarded-For: \xED\xA0\x80\r\n",
            b"GET /x HTTP/1.1\r\nHost: x\r\nX-Test: ok\r\nX-Test: caf\xC3\r\n",
            // Refused by hyper itself, with the same answer.
            b"GET /x HTTP/1.1\r\nHost: x\r\nX-Test: a\x00b\r\n",
            b"GET /x HTTP/1.1\r\nHost: x\r\nX-Test : a\r\n",
            b"GET /x HTTP/1.1\r\nHost: x\r\nX-Test: a\r\n b\r\n",
            // `Host`: missing, sent twice, invalid, not naming the target.
            b"GET /x HTTP/1.1\r\n",
            b"GET /x HTTP/1.1\r\nHost: x\r\nHost: y\r\n",
            b"GET /x HTTP/1.0\r\nHost: a\r\nHost: b\r\n",
            b"GET /x HTTP/1.1\r\nHost: a b\r\n",
            b"GET /x HTTP/1.0\r\nHost: u@x\r\n",
            b"GET http://a:8096/jellyfin/echo/1 HTTP/1.1\r\nHost: a\r\n",
            b"GET http://A/jellyfin/echo/1 HTTP/1.1\r\nHost: A\r\n",
            b"GET http://[0:0::1]/jellyfin/echo/1 HTTP/1.1\r\nHost: [0:0::1]\r\n",
            b"GET ftp://a/jellyfin/echo/1 HTTP/1.1\r\nHost: a\r\n",
            b"CONNECT x:80 HTTP/1.1\r\nHost: y:80\r\n",
            b"CONNECT a_b:80 HTTP/1.1\r\nHost: a_b:80\r\n",
            b"GET http://0x7f.1/jellyfin/echo/1 HTTP/1.1\r\nHost: 0x7f.1\r\n",
            b"GET http://1.2.3.4./jellyfin/echo/1 HTTP/1.1\r\nHost: 1.2.3.4\r\n",
        ];
        let served: [&[u8]; 15] = [
            b"GET /jellyfin/echo/1?limit=1%00 HTTP/1.1\r\nHost: x\r\n",
            b"GET /jellyfin/echo/1%2500 HTTP/1.1\r\nHost: x\r\n",
            b"GET /jellyfin/echo/caf%C3%A9?q=caf%C3%A9 HTTP/1.1\r\nHost: x\r\nX-Test: caf\xC3\xA9\r\n",
            b"GET /jellyfin/echo/1 HTTP/1.0\r\n",
            b"GET /jellyfin/echo/1 HTTP/1.1\r\nHost:\r\n",
            b"GET /jellyfin/echo/1 HTTP/1.1\r\nHost: [::1]:8096\r\n",
            b"GET http://A:80/jellyfin/echo/1 HTTP/1.1\r\nHost: a\r\n",
            b"GET http://a/jellyfin/echo/1 HTTP/1.1\r\nHost: a:80\r\n",
            b"GET https://u@a/jellyfin/echo/1 HTTP/1.1\r\nHost: a:443\r\n",
            b"GET http://[0:0::1]/jellyfin/echo/1 HTTP/1.1\r\nHost: [::1]\r\n",
            b"GET http://a:8096/jellyfin/echo/1 HTTP/1.1\r\nHost: a:8096\r\n",
            b"GET http://[::1]:8096/jellyfin/echo/1 HTTP/1.1\r\nHost: [::1]:8096\r\n",
            b"GET http://0x7f.1/jellyfin/echo/1 HTTP/1.1\r\nHost: 127.0.0.1\r\n",
            b"GET http://010.1.1.1/jellyfin/echo/1 HTTP/1.1\r\nHost: 8.1.1.1\r\n",
            b"GET http://256.1.1.1/jellyfin/echo/1 HTTP/1.1\r\nHost: 256.1.1.1\r\n",
        ];
        let cases = refused.iter().map(|head| (head, true)).chain(
            served
                .iter()
                .filter(|_| !starting)
                .map(|head| (head, false)),
        );
        for (head, expect_refusal) in cases {
            let label = head.escape_ascii().to_string();
            let mut stream = tokio::net::TcpStream::connect(address)
                .await
                .expect("connect");
            stream
                .write_all(&[head, &b"\r\n"[..]].concat())
                .await
                .expect("request");
            let mut response = Vec::new();
            if expect_refusal {
                // Read to the end: only a closed connection ends it.
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    stream.read_to_end(&mut response),
                )
                .await
                .unwrap_or_else(|_| panic!("{label}: the connection stays open"))
                .expect("response");
            } else {
                let mut chunk = [0_u8; 1024];
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    stream.read(&mut chunk),
                )
                .await
                .expect("answered in time")
                .expect("response");
                response.extend_from_slice(&chunk[..read]);
            }
            let response = String::from_utf8_lossy(&response).to_ascii_lowercase();
            let status = if expect_refusal { "400" } else { "200" };
            assert_eq!(
                response.split(' ').nth(1),
                Some(status),
                "{label}: {response}"
            );
            if expect_refusal {
                assert!(
                    response.contains("content-length: 0"),
                    "{label}: {response}"
                );
                assert!(
                    response.ends_with("\r\n\r\n"),
                    "{label}: no body: {response}"
                );
            }
        }
    }

    /// Kestrel's own valid hosts (`HttpUtilitiesTest.HostHeaderData`, ASP.NET
    /// Core v10.0.14), then the ones measured served on Jellyfin 12.4.
    #[rstest::rstest]
    #[case("z")]
    #[case("1")]
    #[case("y:1")]
    #[case("1:1")]
    #[case("[ABCdef]")]
    #[case("[abcDEF]:0")]
    #[case("[abcdef:127.2355.1246.114]:0")]
    #[case("[::1]:80")]
    #[case("127.0.0.1:80")]
    #[case("900.900.900.900:9523547852")]
    #[case("foo")]
    #[case("foo:234")]
    #[case("foo.bar.baz")]
    #[case("foo.BAR.baz:46245")]
    #[case("foo.ba-ar.baz:46245")]
    #[case("-foo:1234")]
    #[case("xn--asdfaf:134")]
    #[case("-")]
    #[case("_")]
    #[case("~")]
    #[case("!")]
    #[case("$")]
    #[case("'")]
    #[case("(")]
    #[case(")")]
    #[case("")]
    #[case("[::1]:8096")]
    #[case("a!$&'()-._~")]
    fn kestrel_takes_the_host(#[case] host: &str) {
        assert!(super::host_is_valid(host.as_bytes()));
    }

    /// Kestrel's own invalid hosts (`HttpUtilitiesTest.HostHeaderInvalidData`),
    /// then the ones measured refused on Jellyfin 12.4.
    #[rstest::rstest]
    #[case("[]")]
    #[case("[::]")]
    #[case("[ghijkl]")]
    #[case("[afd:adf:123")]
    #[case("[afd:adf]123")]
    #[case("[afd:adf]:")]
    #[case("[afd adf]")]
    #[case("[ad-314]")]
    #[case(":1234")]
    #[case("a:b:c")]
    #[case("::1")]
    #[case("::")]
    #[case("abcd:1abcd")]
    #[case("abcd:1.2")]
    #[case("1.2.3.4:")]
    #[case("1.2 .4")]
    #[case("a b")]
    #[case("café")]
    #[case("[bad")]
    #[case("u@x")]
    #[case("[fe80::1%25eth0]")]
    #[case("a:")]
    #[case(":80")]
    #[case("a*b")]
    #[case("a%41")]
    fn kestrel_refuses_the_host(#[case] host: &str) {
        assert!(!super::host_is_valid(host.as_bytes()));
    }

    /// The rest of `HostHeaderInvalidData`: each character it lists, alone,
    /// inside brackets and as a port.
    #[test]
    fn kestrel_refuses_the_characters_it_lists() {
        let alone = "\"#%*+,/;<=>?@[]\\^`{}|".chars().map(String::from);
        let bracketed = "!\"#$%&'()*+,/;<=>?@[]\\^_`{}|~-"
            .chars()
            .map(|ch| format!("[abd{ch}]:1234"));
        let ports = "!\"#$%&'()*+,/;<=>?@[]\\^_`{}|~:abcABC-."
            .chars()
            .map(|ch| format!("a.b.c:{ch}"));
        for host in alone.chain(bracketed).chain(ports) {
            assert!(!super::host_is_valid(host.as_bytes()), "{host}");
        }
    }

    /// What the end-to-end test cannot show, as these requests reach no
    /// route: an authority-form target its `Host` names passes, and HTTP/2
    /// carries no `Host` to check.
    #[rstest::rstest]
    #[case("CONNECT", "x:80", Version::HTTP_11, Some("x:80"), None)]
    #[case(
        "CONNECT",
        "x:80",
        Version::HTTP_11,
        Some("y:80"),
        Some("an invalid Host header")
    )]
    #[case(
        "GET",
        "a_b:80",
        Version::HTTP_10,
        None,
        Some("a request target Kestrel cannot read")
    )]
    #[case("GET", "/x", Version::HTTP_11, None, Some("a missing Host header"))]
    #[case("GET", "/x", Version::HTTP_2, None, None)]
    fn target_and_host_refusal_reads_the_target_forms(
        #[case] method: &str,
        #[case] target: &str,
        #[case] version: Version,
        #[case] host: Option<&str>,
        #[case] refusal: Option<&str>,
    ) {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(target)
            .version(version);
        if let Some(host) = host {
            request = request.header(axum::http::header::HOST, host);
        }
        let request = request.body(axum::body::Body::empty()).expect("request");
        assert_eq!(super::target_and_host_refusal(&request), refusal);
    }

    /// An absolute-form target's host as `System.Uri` writes it before Kestrel
    /// compares `Host` with it (each measured on Jellyfin 12.4).
    #[rstest::rstest]
    #[case("010.1.1.1", "8.1.1.1")]
    #[case("0177.0.0.1", "127.0.0.1")]
    #[case("127.1", "127.0.0.1")]
    #[case("0x7f.1", "127.0.0.1")]
    #[case("2130706433", "127.0.0.1")]
    #[case("1.256", "1.0.1.0")]
    #[case("256.1.1.1", "256.1.1.1")]
    #[case("1.2.3.4.5", "1.2.3.4.5")]
    #[case("1.2.3.4.", "1.2.3.4.")]
    #[case("08.1.1.1", "08.1.1.1")]
    #[case("0x", "0x")]
    #[case("cafe.de", "cafe.de")]
    #[case("A", "a")]
    #[case("[0:0::1]", "[::1]")]
    #[case("[::FFFF:1.2.3.4]", "[::ffff:1.2.3.4]")]
    fn uri_host_is_the_host_system_uri_writes(#[case] host: &str, #[case] written: &str) {
        assert_eq!(super::uri_host(host), written);
    }

    /// A method in any case reaches the route its upper-case spelling does,
    /// as ASP.NET routing matches it (measured on Jellyfin 12.4: `get` and
    /// `Get` answer as `GET`, `post` as `POST`, `head` as `HEAD` on a HEAD
    /// route); one no route takes stays 405.
    #[rstest::rstest]
    #[case("get", "/echo", StatusCode::OK)]
    #[case("Get", "/echo", StatusCode::OK)]
    #[case("GET", "/echo", StatusCode::OK)]
    #[case("post", "/posted", StatusCode::OK)]
    #[case("get", "/posted", StatusCode::METHOD_NOT_ALLOWED)]
    #[case("foo", "/echo", StatusCode::METHOD_NOT_ALLOWED)]
    #[case("head", "/headed", StatusCode::NOT_FOUND)]
    #[tokio::test]
    async fn a_method_routes_whatever_its_case(
        #[case] method: &str,
        #[case] path: &str,
        #[case] status: StatusCode,
    ) {
        let router = Router::new()
            .route("/echo", axum::routing::get(|| async { "ok" }))
            .route("/posted", axum::routing::post(|| async { "ok" }))
            .route(
                "/headed",
                axum::routing::head(|| async { StatusCode::NOT_FOUND }),
            );
        let response = super::lifetime_app(router, "", None)
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), status);
    }

    #[test]
    fn every_kestrel_refusal_divergence_names_its_fix_path() {
        for divergence in super::KESTREL_REFUSAL_DIVERGENCES {
            assert!(divergence.contains("Fix path: gl-"), "{divergence}");
        }
    }

    /// A panic in a route mounted with no boundary of its own, here a
    /// test-local one, gets the same `500` the router's own boundary answers,
    /// inside the base URL mount. A panic the router's boundary answered
    /// reaches this one as an ordinary `500`, so either way it is logged once.
    #[rstest::rstest]
    #[case::beside_the_router(false)]
    #[case::inside_the_router(true)]
    #[tokio::test]
    async fn lifetime_app_answers_a_panic_with_500(#[case] router_boundary: bool) {
        use axum::http::header::CONTENT_TYPE;

        const ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
        async fn exploding() -> &'static str {
            panic!("the mounted route exploded")
        }
        let logs = crate::test_logs::CapturedLogs::default();
        let _guard = logs.install();
        let mut router = Router::new().route("/boom", axum::routing::get(exploding));
        if router_boundary {
            router = router.layer(axum::middleware::from_fn(
                ferrofin_api::panic_boundary::panic_boundary_layer,
            ));
        }
        let app = super::lifetime_app(router, "/jellyfin", None);
        let response = tokio::time::timeout(
            ANSWER_TIMEOUT,
            app.oneshot(
                Request::builder()
                    .uri("/jellyfin/boom")
                    .body(Body::empty())
                    .unwrap(),
            ),
        )
        .await
        .expect("answered in time")
        .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response.headers()[CONTENT_TYPE], "text/plain");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"Error processing request.");
        let logged: Vec<String> = logs
            .lines_at("ERROR")
            .into_iter()
            .filter(|line| line.contains("Error processing request"))
            .collect();
        assert_eq!(logged.len(), 1, "logged once: {}", logs.text());
        assert!(logged[0].contains("url.path=/boom "), "{}", logged[0]);
    }

    /// Over a real connection the panic is answered and the connection lives
    /// on: the next request on it is served, where the panic used to reset it.
    #[tokio::test]
    async fn a_panic_leaves_its_connection_serving() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        const ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
        async fn exploding() -> &'static str {
            panic!("the mounted route exploded")
        }
        let listener = super::listen::bind("127.0.0.1:0".parse().expect("address")).expect("bind");
        let address = axum::serve::Listener::local_addr(&listener).expect("local address");
        let router = Router::new()
            .route("/boom", axum::routing::get(exploding))
            .route("/after", axum::routing::get(|| async { "still serving" }));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(super::serve_until_drained(
            vec![crate::listen::ServedListener::Plain(listener)],
            router,
            async move {
                let _ = stopped.await;
            },
            1,
            "",
            None,
        ));

        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(
                b"GET /boom HTTP/1.1\r\nHost: x\r\n\r\n\
                  GET /after HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("requests");
        let mut response = String::new();
        tokio::time::timeout(ANSWER_TIMEOUT, stream.read_to_string(&mut response))
            .await
            .expect("answered in time")
            .expect("responses");
        let _ = stop.send(());
        server.await.expect("join").expect("serve");

        assert!(response.starts_with("HTTP/1.1 500"), "{response}");
        assert!(response.contains("Error processing request."), "{response}");
        assert!(response.ends_with("still serving"), "{response}");
    }

    #[test]
    fn disabled_encoder_retains_only_a_successfully_validated_ffmpeg_display() {
        let validated = std::path::PathBuf::from("/owned/ffmpeg");
        let partial = anyhow::anyhow!("ffprobe validation failed").context(
            super::bootstrap::ValidatedFfmpegPath {
                path: validated.clone(),
            },
        );
        let disabled = super::encoder_or_disabled(Err(partial));
        assert_eq!(disabled.encoder_app_path_display, Some(validated));
        assert_eq!(disabled.ffmpeg, std::path::PathBuf::from("ffmpeg"));
        assert_eq!(disabled.ffprobe, std::path::PathBuf::from("ffprobe"));
        assert!(!disabled.chromaprint_muxer);
        let invalid = super::encoder_or_disabled(Err(anyhow::anyhow!("ffmpeg validation failed")));
        assert_eq!(invalid.encoder_app_path_display, None);
    }

    #[tokio::test]
    async fn background_teardown_releases_sockets_before_returning() {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = socket.local_addr().expect("address");
        let task = tokio::spawn(async move {
            std::future::pending::<()>().await;
            drop(socket);
        });
        super::stop_background_tasks(vec![task]).await;
        // A child another test forks at this moment holds a copy of every
        // open socket until it execs, so the port may stay taken for a few
        // milliseconds after this process closed it; one never released
        // stays taken.
        let mut rebound = tokio::net::UdpSocket::bind(address).await;
        for _ in 0..100 {
            if rebound.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            rebound = tokio::net::UdpSocket::bind(address).await;
        }
        drop(rebound.expect("released before return"));
    }

    /// An upper-casing test transformer.
    struct Upper;
    #[async_trait::async_trait]
    impl ferrofin_traits::plugins::FileTransformer for Upper {
        async fn transform(&self, _path: &str, contents: &str) -> Option<String> {
            Some(contents.to_uppercase())
        }
    }

    /// A test transformer that replaces one text with another.
    struct Replace(&'static str, &'static str);
    #[async_trait::async_trait]
    impl ferrofin_traits::plugins::FileTransformer for Replace {
        async fn transform(&self, _path: &str, contents: &str) -> Option<String> {
            Some(contents.replace(self.0, self.1))
        }
    }

    /// A test transformer that panics, as a faulty plugin's might.
    struct Panics;
    #[async_trait::async_trait]
    impl ferrofin_traits::plugins::FileTransformer for Panics {
        async fn transform(&self, _path: &str, _contents: &str) -> Option<String> {
            panic!("a faulty transformation")
        }
    }

    /// An identity test transformer (registration presence is what matters).
    struct Identity;
    #[async_trait::async_trait]
    impl ferrofin_traits::plugins::FileTransformer for Identity {
        async fn transform(&self, _path: &str, _contents: &str) -> Option<String> {
            None
        }
    }

    /// A host reached locally at an address nothing listens on: these tests
    /// register no relative endpoint.
    struct NoLocalApi;
    #[async_trait::async_trait]
    impl ferrofin_traits::system::LocalApiAccess for NoLocalApi {
        async fn get_api_url_for_local_access(
            &self,
        ) -> Result<String, ferrofin_traits::error::ServiceError> {
            Ok("http://127.0.0.1:0".to_owned())
        }
    }

    /// A transformation service over the extension registry with the File
    /// Transformation plugin registered (and thus enabled by default).
    fn transformations(plugins_dir: &std::path::Path) -> Arc<dyn FileTransformationService> {
        let plugins: Arc<dyn ferrofin_traits::plugins::PluginManager> =
            Arc::new(ferrofin_core::FerrofinPluginManager::new(
                ferrofin_extensions::registered_plugins(&ferrofin_extensions::builtin_extensions()),
                plugins_dir.to_path_buf(),
            ));
        Arc::new(
            ferrofin_extensions::file_transformation::WebFileTransformationService::new(
                plugins,
                Arc::new(NoLocalApi),
            ),
        )
    }

    /// A web directory, and the File Transformation and JavaScript Injector
    /// services over one plugin manager (every compiled-in extension
    /// registered, in a directory of its own), mounted with a state carrying
    /// the injector.
    struct Injecting {
        web: tempfile::TempDir,
        _plugins_dir: tempfile::TempDir,
        plugins: Arc<ferrofin_core::FerrofinPluginManager>,
        transformations: Arc<dyn FileTransformationService>,
        app: Router,
    }

    const INDEX: &str =
        "<!doctype html><html><head></head><body><div id=\"app\"></div></body></html>";
    const BEGIN: &str = "<!-- BEGIN JavaScript Injector Plugin -->";
    /// A PNG signature and a byte that is not UTF-8.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\xff";
    const OLD_BLOCK: &str = "<!-- BEGIN JavaScript Injector Plugin -->\n<script src=\"old.js\"></script>\n<!-- END JavaScript Injector Plugin -->\n";

    fn injecting(index: &str) -> Injecting {
        let web = tempfile::tempdir().unwrap();
        std::fs::write(web.path().join("index.html"), index).unwrap();
        std::fs::write(
            web.path().join("bundle.js"),
            "function chunk(){return 'ferrofin';}\n".repeat(200),
        )
        .unwrap();
        std::fs::write(web.path().join("logo.png"), PNG).unwrap();
        let plugins_dir = tempfile::tempdir().unwrap();
        let events = ferrofin_core::event_manager::FerrofinEventManager::new();
        let plugins = Arc::new(
            ferrofin_core::FerrofinPluginManager::new(
                ferrofin_extensions::registered_plugins(&ferrofin_extensions::builtin_extensions()),
                plugins_dir.path().to_path_buf(),
            )
            .with_events(Arc::new(events.clone())),
        );
        let manager = || Arc::clone(&plugins) as Arc<dyn ferrofin_traits::plugins::PluginManager>;
        let transformations: Arc<dyn FileTransformationService> = Arc::new(
            ferrofin_extensions::file_transformation::WebFileTransformationService::new(
                manager(),
                Arc::new(NoLocalApi),
            ),
        );
        let injector = Arc::new(
            ferrofin_extensions::javascript_injector::JavaScriptInjectorService::new(manager()),
        );
        ferrofin_extensions::javascript_injector::subscribe(&events, &injector);
        let state = ferrofin_api::test_support::fake_state().with_javascript_injector(injector);
        let app = mount_web(
            Router::new(),
            web.path(),
            Arc::clone(&transformations),
            &state,
        );
        Injecting {
            web,
            _plugins_dir: plugins_dir,
            plugins,
            transformations,
            app,
        }
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (
            parts.status,
            parts.headers,
            String::from_utf8_lossy(&body).into_owned(),
        )
    }

    /// `DateTime.UtcNow.Ticks`.
    fn dotnet_ticks() -> i64 {
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        ferrofin_util::ticks::UNIX_EPOCH_TICKS
            + i64::try_from(since_epoch.as_nanos() / 100).unwrap()
    }

    /// The `v` of the page's `public.js`.
    fn public_ticks(page: &str) -> i64 {
        let v = page.split("public.js?v=").nth(1).expect("public.js");
        v[..v.find('"').unwrap()].parse().unwrap()
    }

    /// B4: the page carries the loader before `</body>`, with the request's
    /// ticks, as a whole `200` without validators; a `Range` or a
    /// revalidation still gets the whole page.
    #[tokio::test]
    async fn web_index_carries_the_javascript_injector_loader() {
        let injecting = injecting(INDEX);
        for uri in ["/web/", "/web/index.html"] {
            let before = dotnet_ticks();
            let (status, headers, page) = send(&injecting.app, "GET", uri, &[]).await;
            let after = dotnet_ticks();
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(
                page.starts_with(&format!(
                    "<!doctype html><html><head></head><body><div id=\"app\"></div>{BEGIN}"
                )),
                "{page}"
            );
            assert!(page.ends_with("<!-- END JavaScript Injector Plugin -->\n</body></html>"));
            assert!((before..=after).contains(&public_ticks(&page)), "{uri}");
            assert_eq!(headers["content-type"], "text/html;charset=utf-8");
            assert_eq!(headers["content-length"], page.len().to_string().as_str());
            assert_eq!(headers["cache-control"], "no-cache");
            for validator in ["etag", "last-modified", "accept-ranges"] {
                assert!(!headers.contains_key(validator), "{uri}: {validator}");
            }
        }
        let far_future = "Fri, 01 Jan 2100 00:00:00 GMT";
        for headers in [
            &[("range", "bytes=0-9")][..],
            &[("range", "bytes=0-9"), ("if-range", far_future)],
            &[("if-none-match", "*")],
            &[("if-modified-since", far_future)],
        ] {
            let (status, _, page) = send(&injecting.app, "GET", "/web/", headers).await;
            assert_eq!(status, StatusCode::OK, "{headers:?}");
            assert!(page.contains(BEGIN), "{headers:?}");
        }
    }

    /// B9: a disabled plugin leaves the page as the file has it, validators
    /// included; enabling it brings the loader back with no restart.
    #[tokio::test]
    async fn a_disabled_javascript_injector_leaves_the_page_alone() {
        use ferrofin_traits::plugins::PluginManager as _;
        let injecting = injecting(INDEX);
        let id = ferrofin_extensions::javascript_injector::EXTENSION_ID;
        injecting.plugins.disable_plugin(id).await.unwrap();
        let (status, headers, page) = send(&injecting.app, "GET", "/web/", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page, INDEX);
        assert!(headers.contains_key("etag"));
        assert!(headers.contains_key("last-modified"));
        assert_eq!(headers["accept-ranges"], "bytes");
        injecting.plugins.enable_plugin(id).await.unwrap();
        let (_, _, page) = send(&injecting.app, "GET", "/web/", &[]).await;
        assert!(page.contains(BEGIN));
    }

    /// jellyfin-web 12.4's square logo files, as `(path, content type)`, and
    /// a wide banner, written into the web directory with Jellyfin's bytes.
    const LOGOS: [(&str, &str); 6] = [
        ("icon-transparent.baba78f2a106d9baee83.png", "image/png"),
        ("notificationicon.d6ecf2254db85ff3b545.png", "image/png"),
        ("favicon.bc8d51405ec040305a87.ico", "image/x-icon"),
        ("touchicon.f5bbb798cb2c65908633.png", "image/png"),
        ("favicons/touchicon72.png", "image/png"),
        ("favicons/touchicon512.png", "image/png"),
    ];
    const BANNERS: [&str; 2] = [
        "banner-light.b113d4d1c6c07fcb73f0.png",
        "banner-dark.31011bc0c5e6acb07879.png",
    ];
    const JELLYFIN_LOGO: &str = "jellyfin's logo";

    fn with_logos(injecting: &Injecting) {
        std::fs::create_dir_all(injecting.web.path().join("favicons")).unwrap();
        for path in LOGOS.iter().map(|(path, _)| *path).chain(BANNERS) {
            std::fs::write(injecting.web.path().join(path), JELLYFIN_LOGO).unwrap();
        }
    }

    /// B14: each logo file answers with Ferrofin's image, `no-cache` and an
    /// `ETag`, and an equal `If-None-Match` with a `304`, with or without the
    /// `?ferrofin=` query the page links the icons with; a banner, and a logo
    /// name the directory does not hold, answer as without the plugin.
    #[tokio::test]
    async fn web_logo_files_answer_with_ferrofins_image() {
        let injecting = injecting(INDEX);
        with_logos(&injecting);
        for (path, content_type) in LOGOS {
            let uri = format!("/web/{path}");
            let (status, headers, body) = send(&injecting.app, "GET", &uri, &[]).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers["content-type"], content_type, "{path}");
            assert_eq!(headers["cache-control"], "no-cache", "{path}");
            assert!(body.len() > 1000 && body != JELLYFIN_LOGO, "{path}");
            let queried = format!("{uri}?ferrofin=0123456789abcdef");
            let (status, linked_headers, linked) = send(&injecting.app, "GET", &queried, &[]).await;
            assert_eq!((status, &linked), (StatusCode::OK, &body), "{queried}");
            for name in ["etag", "cache-control"] {
                assert_eq!(linked_headers[name], headers[name], "{queried}: {name}");
            }
            let etag = headers["etag"].to_str().unwrap().to_owned();
            let (status, headers, body) =
                send(&injecting.app, "GET", &uri, &[("if-none-match", &etag)]).await;
            assert_eq!(status, StatusCode::NOT_MODIFIED, "{path}");
            assert_eq!(headers["etag"], etag.as_str());
            assert_eq!(body, "");
            let (status, _, _) =
                send(&injecting.app, "GET", &queried, &[("if-none-match", &etag)]).await;
            assert_eq!(status, StatusCode::NOT_MODIFIED, "{queried}");
            let (status, headers, _) = send(&injecting.app, "HEAD", &uri, &[]).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers["etag"], etag.as_str());
        }
        for banner in BANNERS {
            let (status, headers, body) =
                send(&injecting.app, "GET", &format!("/web/{banner}"), &[]).await;
            assert_eq!((status, body.as_str()), (StatusCode::OK, JELLYFIN_LOGO));
            assert!(!headers.contains_key("cache-control"), "{banner}");
        }
        let (status, _, _) = send(&injecting.app, "GET", "/web/touchicon.png", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "not in the web directory");
    }

    /// B15: with the switch off, and with the plugin disabled, every logo file
    /// answers with the file on disk, revalidated at each load; each change
    /// applies at the next request, and the file on disk is never changed.
    #[tokio::test]
    async fn web_logo_files_follow_the_switch_and_the_plugin() {
        use ferrofin_traits::plugins::PluginManager as _;
        let injecting = injecting(INDEX);
        with_logos(&injecting);
        let id = ferrofin_extensions::javascript_injector::EXTENSION_ID;
        // Asserts that every logo file answers with Jellyfin's file (`false`)
        // or with Ferrofin's image (`true`), revalidated at each load.
        let app = &injecting.app;
        let logos = |replaced: bool| async move {
            for (path, _) in LOGOS {
                let (status, headers, body) = send(app, "GET", &format!("/web/{path}"), &[]).await;
                assert_eq!(status, StatusCode::OK, "{path}");
                assert_eq!(headers["cache-control"], "no-cache", "{path}");
                assert_eq!(body != JELLYFIN_LOGO, replaced, "{path}");
            }
        };
        let plugins = &injecting.plugins;
        let switch = |replace: bool| async move {
            let config = serde_json::json!({ "ReplaceJellyfinLogo": replace });
            plugins
                .set_plugin_configuration(id, serde_json::to_vec(&config).unwrap())
                .await
                .unwrap();
        };
        let uri = format!("/web/{}", LOGOS[0].0);
        let (_, headers, _) = send(&injecting.app, "GET", &uri, &[]).await;
        let replaced_etag = headers["etag"].to_str().unwrap().to_owned();
        logos(true).await;
        switch(false).await;
        logos(false).await;
        // A browser holding Ferrofin's image gets Jellyfin's file back.
        let (status, _, body) = send(
            &injecting.app,
            "GET",
            &uri,
            &[("if-none-match", &replaced_etag)],
        )
        .await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, JELLYFIN_LOGO));
        switch(true).await;
        logos(true).await;
        injecting.plugins.disable_plugin(id).await.unwrap();
        logos(false).await;
        injecting.plugins.enable_plugin(id).await.unwrap();
        logos(true).await;
        for (path, _) in LOGOS {
            let on_disk = std::fs::read_to_string(injecting.web.path().join(path)).unwrap();
            assert_eq!(on_disk, JELLYFIN_LOGO, "{path}");
        }
    }

    /// jellyfin-web 12.4's page shell, the start of its `manifest.json`, and
    /// an English translation file holding two of its members, one of the 19
    /// keys branded and one not.
    const SHELL: &str = "<!doctype html><html><head><meta name=\"application-name\" content=\"Jellyfin\"><title>Jellyfin</title></head><body><div id=\"app\"></div></body></html>";
    const MANIFEST: &str = "{\n    \"name\": \"Jellyfin\",\n    \"description\": \"The Free Software Media System\",\n    \"lang\": \"en-US\",\n    \"short_name\": \"Jellyfin\",\n    \"start_url\": \"index.html#/home\"\n}\n";
    const TRANSLATIONS: &str = "en-us-json.45f09214281c189457b1.chunk.js";
    const TRANSLATION_FILE: &str = r#""use strict";(self.webpackChunk=self.webpackChunk||[]).push([[79754],{20233:function(e){e.exports=JSON.parse('{"LabelDisplayLanguageHelp":"Translating Jellyfin is an ongoing project.","MessageConfirmRestart":"Are you sure you wish to restart Jellyfin?"}')}}]);"#;

    /// The branded files, as `(path below /web/, as on disk, as branded)`.
    fn branded_files() -> [(&'static str, &'static str, String); 2] {
        [
            (
                "manifest.json",
                MANIFEST,
                MANIFEST.replace("\"Jellyfin\"", "\"Ferrofin\""),
            ),
            (
                TRANSLATIONS,
                TRANSLATION_FILE,
                TRANSLATION_FILE.replace("restart Jellyfin", "restart Ferrofin"),
            ),
        ]
    }

    fn with_branded_files(injecting: &Injecting) {
        for (path, on_disk, _) in branded_files() {
            std::fs::write(injecting.web.path().join(path), on_disk).unwrap();
        }
    }

    /// B1 to B3 and B7: the page shell, the manifest and a translation file
    /// say Ferrofin where they name this server; a rewritten file goes out
    /// whole, `no-cache`, with an `ETag` of what was sent that a `304` answers;
    /// a `HEAD` gets the same validators.
    #[tokio::test]
    async fn web_files_name_ferrofin_where_jellyfin_names_the_server() {
        let injecting = injecting(SHELL);
        with_branded_files(&injecting);
        let (status, _, page) = send(&injecting.app, "GET", "/web/", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            page.starts_with("<!doctype html><html><head><meta name=\"application-name\" content=\"Ferrofin\"><title>Ferrofin</title></head><body><div id=\"app\"></div>"),
            "{page}"
        );
        assert!(page.contains(BEGIN), "{page}");

        let far_future = "Fri, 01 Jan 2100 00:00:00 GMT";
        for (path, _, branded) in branded_files() {
            let uri = format!("/web/{path}");
            let (status, headers, body) = send(&injecting.app, "GET", &uri, &[]).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(body, branded, "{path}");
            assert_eq!(headers["cache-control"], "no-cache", "{path}");
            assert_eq!(headers["content-length"], body.len().to_string().as_str());
            let content_type = if path == "manifest.json" {
                "application/json"
            } else {
                "text/javascript"
            };
            assert_eq!(headers["content-type"], content_type, "{path}");
            for validator in ["last-modified", "accept-ranges"] {
                assert!(!headers.contains_key(validator), "{path}: {validator}");
            }
            let etag = headers["etag"].to_str().unwrap().to_owned();
            let (status, headers, body) =
                send(&injecting.app, "GET", &uri, &[("if-none-match", &etag)]).await;
            assert_eq!(
                (status, body.as_str()),
                (StatusCode::NOT_MODIFIED, ""),
                "{path}"
            );
            assert_eq!(headers["etag"], etag.as_str());
            assert_eq!(headers["cache-control"], "no-cache", "{path}");
            let (status, headers, _) = send(&injecting.app, "HEAD", &uri, &[]).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers["etag"], etag.as_str());
            // The file on disk is older than these: still the branded whole.
            for conditional in [
                &[("if-modified-since", far_future)][..],
                &[("range", "bytes=0-9")],
                &[("if-none-match", "\"jellyfin\"")],
            ] {
                let (status, _, body) = send(&injecting.app, "GET", &uri, conditional).await;
                assert_eq!(
                    (status, &body),
                    (StatusCode::OK, &branded),
                    "{conditional:?}"
                );
            }
        }
    }

    /// B6 and B9: with the switch off, and with the plugin disabled, each
    /// file goes out as on disk, still `no-cache` and validated, so a browser
    /// holding the branded file gets the file back at its next load; each
    /// change applies at the next request, and the files on disk never change.
    #[tokio::test]
    async fn web_files_follow_the_branding_switch_and_the_plugin() {
        use ferrofin_traits::plugins::PluginManager as _;
        let injecting = injecting(SHELL);
        with_branded_files(&injecting);
        let id = ferrofin_extensions::javascript_injector::EXTENSION_ID;
        let app = &injecting.app;
        // Asserts that every file goes out branded (`true`) or as on disk.
        let files = |branded: bool| async move {
            let (_, _, page) = send(app, "GET", "/web/", &[]).await;
            assert_eq!(page.contains("<title>Ferrofin</title>"), branded, "{page}");
            assert_eq!(page.contains("<title>Jellyfin</title>"), !branded, "{page}");
            for (path, on_disk, rebranded) in branded_files() {
                let (status, headers, body) = send(app, "GET", &format!("/web/{path}"), &[]).await;
                assert_eq!(status, StatusCode::OK, "{path}");
                assert_eq!(headers["cache-control"], "no-cache", "{path}");
                assert!(headers.contains_key("etag"), "{path}");
                assert_eq!(
                    body,
                    if branded {
                        rebranded
                    } else {
                        on_disk.to_owned()
                    }
                );
            }
        };
        let plugins = &injecting.plugins;
        let switch = |on: bool| async move {
            let config = serde_json::json!({ "ReplaceJellyfinLogo": on });
            plugins
                .set_plugin_configuration(id, serde_json::to_vec(&config).unwrap())
                .await
                .unwrap();
        };
        let uri = format!("/web/{TRANSLATIONS}");
        let (_, headers, _) = send(app, "GET", &uri, &[]).await;
        let branded_etag = headers["etag"].to_str().unwrap().to_owned();
        files(true).await;
        switch(false).await;
        files(false).await;
        let (status, _, body) = send(app, "GET", &uri, &[("if-none-match", &branded_etag)]).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, TRANSLATION_FILE));
        switch(true).await;
        files(true).await;
        injecting.plugins.disable_plugin(id).await.unwrap();
        files(false).await;
        injecting.plugins.enable_plugin(id).await.unwrap();
        files(true).await;
        for (path, on_disk, _) in branded_files() {
            let file = std::fs::read_to_string(injecting.web.path().join(path)).unwrap();
            assert_eq!(file, on_disk, "{path}");
        }
        let index = std::fs::read_to_string(injecting.web.path().join("index.html")).unwrap();
        assert_eq!(index, SHELL);
    }

    /// A branded file that is missing (and that no transformation makes) stays
    /// a bare `404`; one that is not UTF-8 goes out as on disk, still
    /// `no-cache` and validated.
    #[tokio::test]
    async fn web_files_the_branding_cannot_rewrite_go_out_as_they_came() {
        let injecting = injecting(SHELL);
        let (status, headers, _) = send(&injecting.app, "GET", "/web/manifest.json", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!headers.contains_key("etag"));
        let file = b"e.exports=JSON.parse('{\"WelcomeToProject\":\"Welcome to Jellyfin! \xff\"}')";
        std::fs::write(injecting.web.path().join(TRANSLATIONS), file).unwrap();
        let response = injecting
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/web/{TRANSLATIONS}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-cache");
        assert!(response.headers().contains_key("etag"));
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], &file[..]);
    }

    /// A branded file is rewritten after a File Transformation step changed
    /// it, and a compressed answer decodes to the rewritten file.
    #[tokio::test]
    async fn the_branding_composes_with_file_transformation_and_compression() {
        use std::io::Read as _;
        let injecting = injecting(SHELL);
        // Past the 1,400 bytes below which nothing is compressed.
        let on_disk = TRANSLATION_FILE.replace(
            "{\"LabelDisplayLanguageHelp\"",
            &format!(
                "{{\"Filler\":\"{}\",\"LabelDisplayLanguageHelp\"",
                "x".repeat(1500)
            ),
        );
        std::fs::write(injecting.web.path().join(TRANSLATIONS), &on_disk).unwrap();
        injecting
            .transformations
            .add_transformation(
                uuid::Uuid::from_u128(22),
                TRANSLATIONS,
                Arc::new(Replace("Are you sure", "Do you really")),
            )
            .await;
        let response = injecting
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/web/{TRANSLATIONS}"))
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-encoding"], "gzip");
        let gz = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut file = String::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_string(&mut file)
            .unwrap();
        assert_eq!(
            file,
            on_disk.replace(
                "Are you sure you wish to restart Jellyfin",
                "Do you really you wish to restart Ferrofin"
            )
        );
    }

    /// B10: the loader goes in whatever File Transformation's enabled flag
    /// and `DisableScriptInjectionMiddleware` say.
    #[tokio::test]
    async fn the_loader_needs_neither_file_transformation_nor_the_middleware_flag() {
        use ferrofin_traits::plugins::PluginManager as _;
        let injecting = injecting(INDEX);
        injecting
            .plugins
            .disable_plugin(ferrofin_extensions::file_transformation::EXTENSION_ID)
            .await
            .unwrap();
        let (_, _, page) = send(&injecting.app, "GET", "/web/", &[]).await;
        assert!(page.contains(BEGIN));
        injecting
            .plugins
            .set_plugin_configuration(
                ferrofin_extensions::javascript_injector::EXTENSION_ID,
                br#"{"DisableScriptInjectionMiddleware":true}"#.to_vec(),
            )
            .await
            .unwrap();
        let (_, _, page) = send(&injecting.app, "GET", "/web/index.html", &[]).await;
        assert!(page.contains(BEGIN));
    }

    /// B11: every other `/web` answer goes out as before, and the web
    /// directory is never written.
    #[tokio::test]
    async fn the_loader_touches_nothing_but_the_index_response() {
        let injecting = injecting(INDEX);
        let files = |dir: &std::path::Path| {
            let mut files: Vec<(std::ffi::OsString, Vec<u8>)> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    (e.file_name(), std::fs::read(e.path()).unwrap())
                })
                .collect();
            files.sort();
            files
        };
        let before = files(injecting.web.path());

        let js = std::fs::read_to_string(injecting.web.path().join("bundle.js")).unwrap();
        let (status, headers, body) = send(&injecting.app, "GET", "/web/bundle.js", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, js);
        assert!(headers.contains_key("etag"));
        assert!(headers.contains_key("last-modified"));
        assert_eq!(headers["accept-ranges"], "bytes");
        let (status, _, body) = send(
            &injecting.app,
            "GET",
            "/web/bundle.js",
            &[("range", "bytes=0-7")],
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, "function");

        let png = injecting
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/web/logo.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(png.status(), StatusCode::OK);
        assert_eq!(png.headers()["content-type"], "image/png");
        assert!(png.headers().contains_key("last-modified"));
        let bytes = axum::body::to_bytes(png.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], PNG);

        let (status, headers, body) = send(&injecting.app, "HEAD", "/web/", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "");
        assert_eq!(headers["content-length"], INDEX.len().to_string().as_str());
        // Only a `GET` loses its conditional headers: a `HEAD` is still
        // answered `304`.
        let (status, _, _) = send(&injecting.app, "HEAD", "/web/", &[("if-none-match", "*")]).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        let (status, _, body) = send(&injecting.app, "POST", "/web/", &[]).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert!(!body.contains(BEGIN));
        let (_, _, page) = send(&injecting.app, "GET", "/web/", &[]).await;
        assert!(page.contains(BEGIN));

        assert_eq!(files(injecting.web.path()), before);
    }

    /// B16: a block an earlier version of the plugin wrote into the file is
    /// replaced by the current one while the plugin is enabled, and removed
    /// while it is disabled, in the response only.
    #[tokio::test]
    async fn a_block_left_in_the_file_is_replaced_or_removed() {
        use ferrofin_traits::plugins::PluginManager as _;
        let index = INDEX.replace("</body>", &format!("{OLD_BLOCK}</body>"));
        let injecting = injecting(&index);
        let (_, _, page) = send(&injecting.app, "GET", "/web/", &[]).await;
        assert_eq!(page.matches(BEGIN).count(), 1, "{page}");
        assert!(!page.contains("old.js"));
        assert!(page.contains("public.js?v="));

        injecting
            .plugins
            .disable_plugin(ferrofin_extensions::javascript_injector::EXTENSION_ID)
            .await
            .unwrap();
        let (status, headers, page) = send(&injecting.app, "GET", "/web/", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page, INDEX);
        assert!(!headers.contains_key("last-modified"));
        assert_eq!(
            std::fs::read_to_string(injecting.web.path().join("index.html")).unwrap(),
            index
        );
    }

    /// A page that is not UTF-8 goes out as the file has it, validators
    /// included.
    #[tokio::test]
    async fn an_index_that_is_not_utf8_goes_out_unchanged() {
        let injecting = injecting(INDEX);
        let page = b"<html><body>\xff</body></html>";
        std::fs::write(injecting.web.path().join("index.html"), page).unwrap();
        let response = injecting
            .app
            .clone()
            .oneshot(Request::builder().uri("/web/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("last-modified"));
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], page);
    }

    /// A manifest File Transformation makes from nothing (gl-2105) is branded
    /// as one on disk is, typed, `no-cache`, and revalidated against what was
    /// sent; a `HEAD` gets the same `ETag`.
    #[tokio::test]
    async fn a_web_file_made_from_nothing_is_branded_too() {
        let injecting = injecting(SHELL);
        injecting
            .transformations
            .add_transformation(
                uuid::Uuid::from_u128(23),
                "manifest.json",
                Arc::new(Makes(MANIFEST)),
            )
            .await;
        assert!(!injecting.web.path().join("manifest.json").exists());
        let uri = "/web/manifest.json";
        let branded = MANIFEST.replace("\"Jellyfin\"", "\"Ferrofin\"");
        let (status, headers, body) = send(&injecting.app, "GET", uri, &[]).await;
        assert_eq!((status, &body), (StatusCode::OK, &branded));
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(headers["cache-control"], "no-cache");
        let etag = headers["etag"].to_str().unwrap().to_owned();
        let (status, _, _) = send(&injecting.app, "GET", uri, &[("if-none-match", &etag)]).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        let (status, headers, _) = send(&injecting.app, "HEAD", uri, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["etag"], etag.as_str());
    }

    /// A page or a branded file whose body fails to read answers `500` with
    /// upstream's error text, since there is nothing left to send as it came.
    #[tokio::test]
    async fn a_web_file_that_cannot_be_read_answers_500() {
        let injecting = injecting(INDEX);
        let injector: Arc<dyn ferrofin_traits::javascript_injector::JavaScriptInjectorManager> =
            Arc::new(
                ferrofin_extensions::javascript_injector::JavaScriptInjectorService::new(
                    Arc::clone(&injecting.plugins)
                        as Arc<dyn ferrofin_traits::plugins::PluginManager>,
                ),
            );
        let broken_page = || async {
            let stream = futures_util::stream::once(async {
                Err::<axum::body::Bytes, std::io::Error>(std::io::Error::other("read failed"))
            });
            ([("content-type", "text/html")], Body::from_stream(stream))
        };
        let brander = Arc::clone(&injector);
        let app = Router::new()
            .route("/web/", axum::routing::get(broken_page))
            .route("/web/manifest.json", axum::routing::get(broken_page))
            .layer(axum::middleware::from_fn(move |req, next| {
                let injector = Arc::clone(&injector);
                async move { super::inject_web_index(&injector, req, next).await }
            }))
            .layer(axum::middleware::from_fn(move |req, next| {
                let injector = Arc::clone(&brander);
                async move { super::brand_web_file(&injector, req, next).await }
            }));
        for uri in ["/web/", "/web/manifest.json"] {
            let (status, headers, body) = send(&app, "GET", uri, &[]).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}");
            assert_eq!(headers["content-type"], "text/plain");
            assert_eq!(body, ferrofin_api::panic_boundary::ERROR_BODY);
        }
    }

    /// The loader goes into the page a File Transformation step produced, and
    /// a compressed answer decodes to the injected page.
    #[tokio::test]
    async fn the_loader_composes_with_file_transformation_and_compression() {
        use std::io::Read as _;
        let injecting = injecting(INDEX);
        injecting
            .transformations
            .add_transformation(uuid::Uuid::from_u128(21), "index.html", Arc::new(Upper))
            .await;
        let response = injecting
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/web/")
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-encoding"], "gzip");
        assert!(!response.headers().contains_key("etag"));
        let gz = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut page = String::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_string(&mut page)
            .unwrap();
        assert!(
            page.starts_with("<!DOCTYPE HTML><HTML><HEAD></HEAD><BODY><DIV ID=\"APP\"></DIV><!-- BEGIN JavaScript Injector Plugin -->"),
            "{page}"
        );
        assert!(page.ends_with("<!-- END JavaScript Injector Plugin -->\n</BODY></HTML>"));
    }

    /// gl-903: Startup runs `ResponseTimeMiddleware`, `UseResponseCompression`
    /// and `UseCors` inside the base-URL `Map`, above `UseStaticFiles`, so a
    /// `/web` answer carries `X-Response-Time-ms` and the CORS headers as an
    /// API one does; `/` is redirected outside the `Map` and carries neither.
    /// An API answer carries them too, and mounting the web client keeps the
    /// API router's layered fallback.
    #[tokio::test]
    async fn web_answers_carry_the_response_time_and_cors_headers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();
        std::fs::write(dir.path().join("bundle.js"), "//js").unwrap();
        let state = ferrofin_api::test_support::fake_state();
        let app = mount_web(
            ferrofin_api::create_router(state.clone()),
            dir.path(),
            transformations(dir.path()),
            &state,
        );
        let get = |uri: &str| {
            Request::builder()
                .uri(uri)
                .header("origin", "http://client.example")
                .body(Body::empty())
                .unwrap()
        };
        for (uri, status, stamped) in [
            ("/web/index.html", StatusCode::OK, true),
            ("/web/bundle.js", StatusCode::OK, true),
            ("/web/missing.js", StatusCode::NOT_FOUND, true),
            ("/web", StatusCode::PERMANENT_REDIRECT, true),
            // An API route under `/web` is the API's, not a missing file.
            ("/web/ConfigurationPages", StatusCode::UNAUTHORIZED, true),
            ("/no/such/path", StatusCode::NOT_FOUND, true),
            ("/", StatusCode::PERMANENT_REDIRECT, false),
        ] {
            let response = app.clone().oneshot(get(uri)).await.unwrap();
            assert_eq!(response.status(), status, "{uri}");
            let count = |name: &str| response.headers().get_all(name).iter().count();
            let expected = usize::from(stamped);
            assert_eq!(count("x-response-time-ms"), expected, "{uri}");
            assert_eq!(count("access-control-allow-origin"), expected, "{uri}");
        }

        // `UseCors` answers a `/web` preflight as it does an API one.
        let preflight = Request::builder()
            .method("OPTIONS")
            .uri("/web/bundle.js")
            .header("origin", "http://client.example")
            .header("access-control-request-method", "GET")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(preflight).await.unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        assert!(
            response
                .headers()
                .contains_key("access-control-allow-origin")
        );

        // An unmatched path still gets the API router's own (layered) fallback.
        let marked = Router::new().layer(axum::middleware::from_fn(
            |request: Request<Body>, next: axum::middleware::Next| async move {
                let mut response = next.run(request).await;
                response
                    .headers_mut()
                    .insert("x-api-router", axum::http::HeaderValue::from_static("1"));
                response
            },
        ));
        let app = mount_web(marked, dir.path(), transformations(dir.path()), &state);
        let response = app.oneshot(get("/no/such/path")).await.unwrap();
        assert!(response.headers().contains_key("x-api-router"));

        // A panic under `/web` is answered `500` inside those layers, as
        // `ExceptionMiddleware` sits outside `ResponseTimeMiddleware` upstream.
        let service = transformations(dir.path());
        service
            .add_transformation(uuid::Uuid::from_u128(15), "bundle.js", Arc::new(Panics))
            .await;
        let app = mount_web(Router::new(), dir.path(), service, &state);
        let response = app.oneshot(get("/web/bundle.js")).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.headers().contains_key("x-response-time-ms"));
        assert!(
            response
                .headers()
                .contains_key("access-control-allow-origin")
        );
    }

    #[tokio::test]
    async fn serves_web_bundle_and_redirects_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();

        let app = mount_web(
            Router::new(),
            dir.path(),
            transformations(dir.path()),
            &ferrofin_api::test_support::fake_state(),
        );

        // `/` redirects to the web client.
        let root = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(root.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(root.headers()["location"], "/web/");

        // `/web/` serves the bundle's index.html.
        let web = app
            .clone()
            .oneshot(Request::builder().uri("/web/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(web.status(), StatusCode::OK);

        // A bare `/web` (no trailing slash) redirects to `/web/` so the bundle's
        // relative asset URLs resolve under `/web/` rather than the server root.
        let bare = app
            .clone()
            .oneshot(Request::builder().uri("/web").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(bare.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(bare.headers()["location"], "/web/");

        // A relative asset resolves under `/web/` and is served from the bundle.
        std::fs::write(dir.path().join("runtime.bundle.js"), "//js").unwrap();
        let asset = app
            .oneshot(
                Request::builder()
                    .uri("/web/runtime.bundle.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(asset.status(), StatusCode::OK);
    }

    /// The static bundle is served compressed when the client negotiates it —
    /// Jellyfin gzips/brotlis jellyfin-web's assets, and `nest_service` puts
    /// `ServeDir` outside the API router's own compression layer.
    #[tokio::test]
    async fn web_assets_are_compressed_and_decode_identically() {
        use std::io::Read as _;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();
        // Repetitive, comfortably above the minimum compressible size.
        let js = "function chunk(){return 'ferrofin';}\n".repeat(200);
        std::fs::write(dir.path().join("bundle.js"), &js).unwrap();

        let app = mount_web(
            Router::new(),
            dir.path(),
            transformations(dir.path()),
            &ferrofin_api::test_support::fake_state(),
        );

        let plain = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/web/bundle.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(plain.status(), StatusCode::OK);
        assert!(plain.headers().get("content-encoding").is_none());
        let plain_body = axum::body::to_bytes(plain.into_body(), usize::MAX)
            .await
            .unwrap();

        let gz = app
            .oneshot(
                Request::builder()
                    .uri("/web/bundle.js")
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gz.status(), StatusCode::OK);
        assert_eq!(gz.headers()["content-encoding"], "gzip");
        let gz_body = axum::body::to_bytes(gz.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            gz_body.len() < plain_body.len(),
            "compressed asset should be smaller: {} vs {}",
            gz_body.len(),
            plain_body.len()
        );
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&gz_body[..])
            .read_to_end(&mut decoded)
            .expect("valid gzip stream");
        assert_eq!(
            decoded,
            plain_body.to_vec(),
            "decoded asset must be identical"
        );
        assert_eq!(String::from_utf8(decoded).unwrap(), js);
    }

    /// A file rewritten by the File Transformation pipeline is answered by the
    /// middleware rather than `ServeDir`, so it needs the compression layer to
    /// sit outside that middleware too.
    #[tokio::test]
    async fn transformed_web_files_are_compressed_too() {
        use std::io::Read as _;

        // Over the one-MTU compression floor (see `compression::MIN_COMPRESSIBLE_BYTES`);
        // this test is about the transformed body being encoded, not the size gate.
        // Derived, not hardcoded, so the two cannot drift apart again.
        const LINES: usize = 200;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();
        std::fs::write(dir.path().join("a.js"), "hello world\n".repeat(LINES)).unwrap();

        let service = transformations(dir.path());
        service
            .add_transformation(uuid::Uuid::from_u128(11), "a.js", Arc::new(Upper))
            .await;
        let app = mount_web(
            Router::new(),
            dir.path(),
            Arc::clone(&service),
            &ferrofin_api::test_support::fake_state(),
        );

        let gz = app
            .oneshot(
                Request::builder()
                    .uri("/web/a.js")
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gz.status(), StatusCode::OK);
        assert_eq!(gz.headers()["content-encoding"], "gzip");
        // The compression layer keeps the transformed file's strong `ETag`.
        assert!(gz.headers()["etag"].to_str().unwrap().starts_with('"'));
        let gz_body = axum::body::to_bytes(gz.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&gz_body[..])
            .read_to_end(&mut decoded)
            .expect("valid gzip stream");
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "HELLO WORLD\n".repeat(LINES),
            "the transformed text must survive compression unchanged"
        );
    }

    /// `index.html` goes out with `Cache-Control: no-cache` on every status
    /// Jellyfin's static-file middleware answers it with (measured on 12.4), so
    /// a browser revalidates the page after an upgrade instead of running a
    /// cached one that names chunks the new bundle no longer has. Other files
    /// and misses carry no `Cache-Control`, as upstream.
    #[rstest::rstest]
    #[case::directory("/web/", None, StatusCode::OK, true)]
    #[case::file("/web/index.html", None, StatusCode::OK, true)]
    #[case::range("/web/index.html", Some(("range", "bytes=0-3")), StatusCode::PARTIAL_CONTENT, true)]
    #[case::bad_range(
        "/web/index.html",
        Some(("range", "bytes=9999-")),
        StatusCode::RANGE_NOT_SATISFIABLE,
        true
    )]
    #[case::precondition(
        "/web/index.html",
        Some(("if-match", "\"other\"")),
        StatusCode::PRECONDITION_FAILED,
        true
    )]
    #[case::asset("/web/bundle.js", None, StatusCode::OK, false)]
    #[case::nested("/web/sub/index.html", None, StatusCode::OK, true)]
    #[case::missing("/web/nope/index.html", None, StatusCode::NOT_FOUND, false)]
    #[tokio::test]
    async fn web_index_is_sent_no_cache(
        #[case] uri: &str,
        #[case] header: Option<(&str, &str)>,
        #[case] status: StatusCode,
        #[case] no_cache: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();
        std::fs::write(dir.path().join("bundle.js"), "//js").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/index.html"), "<!doctype html>").unwrap();
        let app = mount_web(
            Router::new(),
            dir.path(),
            transformations(dir.path()),
            &ferrofin_api::test_support::fake_state(),
        );

        let mut request = Request::builder().uri(uri);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .map(axum::http::HeaderValue::as_bytes),
            no_cache.then_some(&b"no-cache"[..]),
        );
    }

    /// The `no-cache` page survives revalidation (a `304`) and the File
    /// Transformation pipeline, which upstream also serves through
    /// `OnPrepareResponse`.
    #[tokio::test]
    async fn web_index_stays_no_cache_when_revalidated_or_transformed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<body></body>").unwrap();
        let service = transformations(dir.path());
        let app = mount_web(
            Router::new(),
            dir.path(),
            Arc::clone(&service),
            &ferrofin_api::test_support::fake_state(),
        );
        let get = |headers: &[(&str, &str)]| {
            let mut request = Request::builder().uri("/web/");
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };

        let first = get(&[]).await.unwrap();
        let etag = first.headers()["etag"].to_str().unwrap().to_owned();
        let revalidated = get(&[("if-none-match", etag.as_str())]).await.unwrap();
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(revalidated.headers()["cache-control"], "no-cache");

        service
            .add_transformation(uuid::Uuid::from_u128(12), "index.html", Arc::new(Upper))
            .await;
        let transformed = get(&[]).await.unwrap();
        assert_eq!(transformed.status(), StatusCode::OK);
        assert_eq!(transformed.headers()["cache-control"], "no-cache");
        let body = axum::body::to_bytes(transformed.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"<BODY></BODY>");
    }

    #[tokio::test]
    async fn api_only_when_no_bundle() {
        let dir = tempfile::tempdir().unwrap();
        // No index.html written → router is returned unchanged (no `/` route).
        let app = mount_web(
            Router::new(),
            dir.path(),
            transformations(dir.path()),
            &ferrofin_api::test_support::fake_state(),
        );
        let root = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(root.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn web_file_is_served_through_the_transformation_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();
        std::fs::write(dir.path().join("a.js"), "hello world").unwrap();

        let service = transformations(dir.path());
        // Register an in-process transformer for `a.js` only.
        service
            .add_transformation(uuid::Uuid::from_u128(9), "a.js", Arc::new(Upper))
            .await;

        let app = mount_web(
            Router::new(),
            dir.path(),
            Arc::clone(&service),
            &ferrofin_api::test_support::fake_state(),
        );

        // The matching file is transformed and typed by extension.
        let hit = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/web/a.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);
        assert_eq!(hit.headers()["content-type"], "text/javascript");
        let body = axum::body::to_bytes(hit.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"HELLO WORLD");

        // A non-matching file falls through to plain static serving.
        let miss = app
            .oneshot(
                Request::builder()
                    .uri("/web/index.html")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(miss.status(), StatusCode::OK);
        let body = axum::body::to_bytes(miss.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"<!doctype html>ferrofin");
    }

    /// A transformed file carries an `ETag` over its transformed bytes and
    /// `Cache-Control: no-cache`, revalidates to a `304`, and gets a new
    /// `ETag` (a `200`, never a stale `304`) once the transform set changes
    /// its output, as the File Transformation plugin's middleware does.
    #[tokio::test]
    async fn transformed_web_file_revalidates_until_its_output_changes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();
        std::fs::write(dir.path().join("a.js"), "hello world").unwrap();
        let service = transformations(dir.path());
        service
            .add_transformation(uuid::Uuid::from_u128(13), "a.js", Arc::new(Identity))
            .await;
        let app = mount_web(
            Router::new(),
            dir.path(),
            Arc::clone(&service),
            &ferrofin_api::test_support::fake_state(),
        );
        let get = |if_none_match: Option<&str>| {
            let mut request = Request::builder().uri("/web/a.js");
            if let Some(etag) = if_none_match {
                request = request.header("if-none-match", etag);
            }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };

        let first = get(None).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(first.headers()["cache-control"], "no-cache");
        assert!(first.headers().get("last-modified").is_none());
        let etag = first.headers()["etag"].to_str().unwrap().to_owned();
        // The plugin's format: SHA-256("hello world") starts b94d27b9934d3e08.
        assert_eq!(etag, "\"b94d27b9934d3e08\"");

        let revalidated = get(Some(&etag)).await.unwrap();
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(revalidated.headers()["etag"], etag.as_str());
        assert_eq!(revalidated.headers()["cache-control"], "no-cache");
        let body = axum::body::to_bytes(revalidated.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body.is_empty());

        service
            .add_transformation(uuid::Uuid::from_u128(14), "a.js", Arc::new(Upper))
            .await;
        let changed = get(Some(&etag)).await.unwrap();
        assert_eq!(changed.status(), StatusCode::OK);
        assert_ne!(changed.headers()["etag"], etag.as_str());
        let body = axum::body::to_bytes(changed.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"HELLO WORLD");
    }

    /// gl-1536: while Intro Skipper's opt-in is off (the default), the bundle
    /// its skip-button step is registered on is sent by the static server,
    /// with `Range`, instead of through the pipeline; still `no-cache`, so the
    /// opt-in, once on, reaches the browser at its next load.
    #[tokio::test]
    async fn a_web_file_no_step_would_change_is_served_statically_and_revalidated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();
        std::fs::write(
            dir.path().join("main.jellyfin.bundle.js"),
            "(t.hideTimeout=setTimeout(t.hideSkipButton.bind(t),8e3))",
        )
        .unwrap();
        let plugins: Arc<dyn ferrofin_traits::plugins::PluginManager> =
            Arc::new(ferrofin_core::FerrofinPluginManager::new(
                ferrofin_extensions::registered_plugins(&ferrofin_extensions::builtin_extensions()),
                dir.path().join("plugins"),
            ));
        let service: Arc<dyn FileTransformationService> = Arc::new(
            ferrofin_extensions::file_transformation::WebFileTransformationService::new(
                Arc::clone(&plugins),
                Arc::new(NoLocalApi),
            ),
        );
        ferrofin_extensions::file_transformation::register_skip_button_transformer(
            service.as_ref(),
            Arc::clone(&plugins),
        )
        .await;
        let app = mount_web(
            Router::new(),
            dir.path(),
            service,
            &ferrofin_api::test_support::fake_state(),
        );
        let get = |header: Option<(&str, &str)>| {
            let mut request = Request::builder().uri("/web/main.jellyfin.bundle.js");
            if let Some((name, value)) = header {
                request = request.header(name, value);
            }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };

        let full = get(None).await.unwrap();
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.headers()["accept-ranges"], "bytes");
        assert_eq!(full.headers()["cache-control"], "no-cache");
        let etag = full.headers()["etag"].to_str().unwrap().to_owned();
        let part = get(Some(("range", "bytes=0-2"))).await.unwrap();
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.headers()["cache-control"], "no-cache");
        let body = axum::body::to_bytes(part.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"(t.");
        let revalidated = get(Some(("if-none-match", &etag))).await.unwrap();
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(revalidated.headers()["cache-control"], "no-cache");

        // Opted in, the browser's next revalidation gets the patched bundle.
        plugins
            .set_plugin_configuration(
                // The Intro Skipper's plugin id.
                uuid::Uuid::from_u128(0xc83d_86bb_a1e0_4c35_a113_e210_1cf4_ee6b),
                br#"{"UseFileTransformationPlugin":true,"SkipbuttonHideDelay":5}"#.to_vec(),
            )
            .await
            .unwrap();
        let patched = get(Some(("if-none-match", &etag))).await.unwrap();
        assert_eq!(patched.status(), StatusCode::OK);
        assert_eq!(patched.headers()["cache-control"], "no-cache");
        let body = axum::body::to_bytes(patched.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            &body[..],
            b"(t.hideTimeout=setTimeout(t.hideSkipButton.bind(t),5000))"
        );
    }

    #[tokio::test]
    async fn directory_request_runs_the_index_transforms() {
        // Browsers enter the SPA at `/web/` — never `/web/index.html` — so
        // the bare directory request MUST carry index-targeted transforms
        // (the home-sections plugin's injected script tag regressed here).
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<body></body>").unwrap();
        let service = transformations(dir.path());
        service
            .add_transformation(uuid::Uuid::from_u128(7), "index.html", Arc::new(Upper))
            .await;
        let app = mount_web(
            Router::new(),
            dir.path(),
            service,
            &ferrofin_api::test_support::fake_state(),
        );
        let out = app
            .oneshot(Request::builder().uri("/web/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(out.status(), StatusCode::OK);
        assert_eq!(out.headers()["content-type"], "text/html; charset=utf-8");
        let body = axum::body::to_bytes(out.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"<BODY></BODY>", "index transform ran on /web/");
    }

    /// A test transformer that makes its text whatever it is given.
    struct Makes(&'static str);
    #[async_trait::async_trait]
    impl ferrofin_traits::plugins::FileTransformer for Makes {
        async fn transform(&self, _path: &str, _contents: &str) -> Option<String> {
            Some(self.0.to_owned())
        }
    }

    /// B5 (gl-2105): a matched `/web` path with no file on disk is made from
    /// nothing, as the plugin's `FileTransformationMiddleware` synthesizes a
    /// `404`: what the transforms make is served `200`, typed by its
    /// extension, with the pipeline's validators; when they make nothing, the
    /// `404` stands.
    #[tokio::test]
    async fn a_missing_web_file_is_made_by_its_transforms() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>ferrofin").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/index.html"), "sub").unwrap();
        let service = transformations(dir.path());
        service
            .add_transformation(
                uuid::Uuid::from_u128(21),
                "virtual.html",
                Arc::new(Makes("<p>x</p>")),
            )
            .await;
        service
            .add_transformation(uuid::Uuid::from_u128(22), "empty.html", Arc::new(Makes("")))
            .await;
        service
            .add_transformation(
                uuid::Uuid::from_u128(23),
                "untouched.js",
                Arc::new(Identity),
            )
            .await;
        service
            .add_transformation(
                uuid::Uuid::from_u128(24),
                "LICENSE",
                Arc::new(Makes("text")),
            )
            .await;
        // A regex registration over missing files, and one over a directory,
        // which the static server answers with a redirect, not a `404`.
        service
            .add_transformation(
                uuid::Uuid::from_u128(25),
                r"^made/.*\.js$",
                Arc::new(Makes("let x;")),
            )
            .await;
        service
            .add_transformation(uuid::Uuid::from_u128(26), "^sub$", Arc::new(Makes("dir")))
            .await;
        let app = mount_web(
            Router::new(),
            dir.path(),
            Arc::clone(&service),
            &ferrofin_api::test_support::fake_state(),
        );
        let get = |uri: &str, if_none_match: Option<&str>| {
            let mut request = Request::builder().uri(uri);
            if let Some(etag) = if_none_match {
                request = request.header("if-none-match", etag);
            }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };

        let made = get("/web/virtual.html", None).await.unwrap();
        assert_eq!(made.status(), StatusCode::OK);
        assert_eq!(made.headers()["content-type"], "text/html; charset=utf-8");
        assert_eq!(made.headers()["cache-control"], "no-cache");
        let etag = made.headers()["etag"].to_str().unwrap().to_owned();
        let body = axum::body::to_bytes(made.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"<p>x</p>");

        let revalidated = get("/web/virtual.html", Some(&etag)).await.unwrap();
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(revalidated.headers()["etag"], etag.as_str());

        let regex = get("/web/made/a.js", None).await.unwrap();
        assert_eq!(regex.status(), StatusCode::OK);
        assert_eq!(regex.headers()["content-type"], "text/javascript");
        let body = axum::body::to_bytes(regex.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"let x;");

        let directory = get("/web/sub", None).await.unwrap();
        assert!(
            directory.status().is_redirection(),
            "{}",
            directory.status()
        );

        let unknown = get("/web/LICENSE", None).await.unwrap();
        assert_eq!(unknown.status(), StatusCode::OK);
        assert_eq!(
            unknown.headers()["content-type"],
            "application/octet-stream"
        );

        for nothing in [
            "/web/empty.html",
            "/web/untouched.js",
            "/web/unmatched.html",
        ] {
            let missing = get(nothing, None).await.unwrap();
            assert_eq!(missing.status(), StatusCode::NOT_FOUND, "{nothing}");
            let body = axum::body::to_bytes(missing.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(body.is_empty(), "{nothing}");
        }
    }

    /// A transformed or made web file is typed as ASP.NET's
    /// `FileExtensionContentTypeProvider` types the web client's text files,
    /// whatever the extension's case, and `application/octet-stream` without a
    /// known extension.
    #[rstest::rstest]
    #[case::html("virtual.html", "text/html; charset=utf-8")]
    #[case::htm("plugins/page.HTM", "text/html; charset=utf-8")]
    #[case::js("main.jellyfin.bundle.js", "text/javascript")]
    #[case::mjs("a.Mjs", "text/javascript")]
    #[case::css("themes/dark/theme.css", "text/css")]
    #[case::json("config.json", "application/json")]
    #[case::manifest("manifest.webmanifest", "application/manifest+json")]
    #[case::map("main.js.map", "text/plain")]
    #[case::txt("robots.txt", "text/plain")]
    #[case::xml("a.xml", "text/xml")]
    #[case::csv("a.csv", "text/csv")]
    #[case::markdown("README.md", "text/markdown")]
    #[case::svg("assets/img/icon.svg", "image/svg+xml")]
    #[case::no_extension("LICENSE", "application/octet-stream")]
    #[case::dot_in_directory("dir.v2/file", "application/octet-stream")]
    #[case::unknown("a.unknownext", "application/octet-stream")]
    fn web_files_are_typed_by_extension(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(super::web_file_mime(path), expected);
    }

    #[tokio::test]
    async fn traversal_paths_never_reach_the_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "x").unwrap();
        let service = transformations(dir.path());
        // A greedy pattern that would match anything, including `..` paths.
        service
            .add_transformation(uuid::Uuid::from_u128(9), ".*", Arc::new(Identity))
            .await;
        let app = mount_web(
            Router::new(),
            dir.path(),
            service,
            &ferrofin_api::test_support::fake_state(),
        );
        // `..` components must not be read+served by the transform branch.
        let out = app
            .oneshot(
                Request::builder()
                    .uri("/web/../secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(out.status(), StatusCode::OK);
    }

    /// The listener `run` binds really clears Nagle on the sockets it serves.
    ///
    /// Discriminating: a plain `TcpListener` accepts with `TCP_NODELAY` **off**
    /// (asserted first, so the test fails loudly if the platform ever changes
    /// that premise and makes the assertion below vacuous), and `axum::serve`
    /// adds nothing of its own. Drop the `.tap_io(configure_accepted)` from
    /// [`listen::bind`] — or stub `disable_nagle` out — and the second
    /// assertion fails.
    #[tokio::test]
    async fn accepted_connections_have_nagle_disabled() {
        use axum::serve::Listener as _;

        // Premise: a raw accepted socket has Nagle ON.
        let plain = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let plain_addr = plain.local_addr().expect("addr");
        let client = tokio::net::TcpStream::connect(plain_addr)
            .await
            .expect("connect");
        let (raw, _) = plain.accept().await.expect("accept");
        assert!(
            !raw.nodelay().expect("nodelay"),
            "a raw accepted socket is expected to have TCP_NODELAY off; if it is on by \
             default this test can no longer discriminate"
        );
        drop((raw, client, plain));

        // The real thing: whatever `run` binds must hand out no-delay sockets.
        let mut listener = super::listen::bind("127.0.0.1:0".parse().expect("addr")).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (served, _) = listener.accept().await;
        assert!(
            served.nodelay().expect("nodelay"),
            "accepted connections must have TCP_NODELAY set"
        );
        drop((served, client));
    }

    /// The listener `run` binds turns TCP keep-alive on, which a raw accepted
    /// socket has off.
    #[tokio::test]
    async fn accepted_connections_have_tcp_keepalive_enabled() {
        use axum::serve::Listener as _;

        let plain = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let client = tokio::net::TcpStream::connect(plain.local_addr().expect("addr"))
            .await
            .expect("connect");
        let (raw, _) = plain.accept().await.expect("accept");
        assert!(
            !socket2::SockRef::from(&raw).keepalive().expect("keepalive"),
            "a raw accepted socket is expected to have SO_KEEPALIVE off; if it is on by \
             default this test can no longer discriminate"
        );
        drop((raw, client, plain));

        let mut listener = super::listen::bind("127.0.0.1:0".parse().expect("addr")).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (served, _) = listener.accept().await;
        assert!(
            socket2::SockRef::from(&served)
                .keepalive()
                .expect("keepalive"),
            "accepted connections must have SO_KEEPALIVE set"
        );
        drop((served, client));
    }
}
