//! Startup side-effects for the Ferrofin server — port of the `Program.Main` /
//! `Startup` bring-up in `Jellyfin.Server`: initialise logging, open + migrate
//! the SQLite database, and discover + validate the ffmpeg / ffprobe binaries.
//!
//! Each helper is independently callable so the composition root (and tests)
//! can sequence them explicitly. The functions here own the *effects*; the
//! pure parsing they rely on lives in
//! [`ferrofin_mediaencoding::encoder::encoder_validator::EncoderValidator`].

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};

use anyhow::Context as _;
use ferrofin_db::postgres::DEFAULT_PORT;
use ferrofin_db::{Database, SqliteTuning};
use ferrofin_mediaencoding::encoder::{
    EncoderValidator, FfmpegVersion, bsf_option_probe, filter_option_probe,
};
use ferrofin_mediaencoding::{
    BsfOption, EncoderCapabilities as _, FfmpegCapabilities, FilterOption, Platform,
    parse_os_release,
};
use ferrofin_util::program_path::which_on_path;
use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::tonic_types::transport::ClientTlsConfig;
use opentelemetry_otlp::{ExporterBuildError, WithExportConfig as _, WithTonicConfig as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

use crate::config::{Config, DatabaseBackend};
use crate::log_lines::RecordLines;

/// The OTLP tracer provider, kept alive for its background batch exporter and so
/// [`shutdown_tracing`] can flush it on graceful shutdown. `None` (unset) unless
/// `OTEL_EXPORTER_OTLP_ENDPOINT` was present at startup.
static TRACER_PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();

/// The resolved, validated media-encoding tool paths.
///
/// Returned by [`discover_ffmpeg`] once both binaries pass a `-version` smoke
/// check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegPaths {
    /// The validated startup ffmpeg path to persist in the dashboard display.
    ///
    /// Independent of ffprobe/runtime availability: native SetFFmpegPath saves
    /// this value as soon as ffmpeg validates, before later probing.
    pub encoder_app_path_display: Option<PathBuf>,
    /// The `ffmpeg` executable path (a bare fallback when discovery failed).
    pub ffmpeg: PathBuf,
    /// The validated `ffprobe` executable path.
    pub ffprobe: PathBuf,
    /// Everything the startup probe round learned about this ffmpeg and the
    /// machine under it: the encoder/decoder/filter/hwaccel lists, the
    /// filter and bitstream-filter option probes, the detected ffmpeg version,
    /// the OS, and the kernel version.
    ///
    /// This is what the whole hardware-acceleration matrix reads. A probe that
    /// failed contributes "absent", so a broken or minimal ffmpeg degrades to
    /// software rather than producing arguments it cannot honour.
    pub capabilities: FfmpegCapabilities,
    /// Whether the validated ffmpeg reports a `chromaprint` muxer (`-muxers`).
    ///
    /// Probed here, in the same concurrent round as `-filters`/`-encoders`, so
    /// the intro skipper can pick its fingerprint backend without spawning
    /// `ffmpeg -muxers` again while the composition root is on the critical
    /// path — that second spawn was 34 ms of an 88 ms cold start. The test is
    /// the same substring match the extension performed itself.
    pub chromaprint_muxer: bool,
}

/// Context retained when ffmpeg validates but the later ffprobe validation fails.
#[derive(Debug)]
pub(crate) struct ValidatedFfmpegPath {
    pub(crate) path: PathBuf,
}

impl std::fmt::Display for ValidatedFfmpegPath {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "validated ffmpeg executable `{}`",
            self.path.display()
        )
    }
}

impl FfmpegPaths {
    /// Whether the validated ffmpeg reports the filter `name`. Port of
    /// `IMediaEncoder.SupportsFilter`.
    #[must_use]
    pub fn supports_filter(&self, name: &str) -> bool {
        self.capabilities.supports_filter(name)
    }

    /// Whether the validated ffmpeg reports the encoder `name`. Port of
    /// `IMediaEncoder.SupportsEncoder`.
    #[must_use]
    pub fn supports_encoder(&self, name: &str) -> bool {
        self.capabilities.supports_encoder(name)
    }
}

/// Initialises the global `tracing` subscriber from the configured log filter.
///
/// The `FERROFIN_LOG` value (already resolved into [`Config::log_level`]) is used
/// as the default `EnvFilter` directive; an explicit `RUST_LOG` in the
/// environment still takes precedence, matching the standard `tracing`
/// convention. Safe to call once at startup; a second call is a no-op because
/// the global subscriber can only be set once.
///
/// Output is written to **both** stdout (for `kubectl logs` / journald) and a
/// daily file `log_yyyyMMdd.log` (the local date) under `{data_dir}/log` — the
/// same directory `GET /System/Logs` serves, so server logs appear in the
/// Jellyfin dashboard log viewer under the names Jellyfin's Serilog file sink
/// gives them. If the log directory can't be prepared, logging falls back to
/// stdout only.
///
/// Old daily files are pruned to `LogFileRetentionDays` files (read
/// best-effort from `{config_dir}/system.json`; `0`/negative keeps only the
/// current day's), and the file writer is non-blocking so slow disk I/O never
/// stalls a request thread: while the disk stalls, it queues
/// `FILE_LOG_QUEUE_LINES` lines and drops the ones after them.
///
/// Returns the [`WorkerGuard`] for the non-blocking file writer (`None` when no
/// file sink was created). **The caller must hold it until after the server
/// drains** — dropping it flushes the queue; dropping it early silently discards
/// the last buffered log lines. Also installs a panic hook so panics reach the
/// log stream instead of vanishing.
#[must_use]
pub fn init_tracing(config: &Config) -> Option<WorkerGuard> {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    install_panic_hook();

    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(&config.log_level))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    // Log dir mirrors the composition root's `{data_dir}/log` (state.rs). The
    // daily file needs it to exist up front, and prunes the old `log_*.log`
    // files itself at each new day; a retention of 0 or less keeps only the
    // current day's file.
    let keep = usize::try_from(read_retention_days(&config.config_dir)).unwrap_or(0);
    let log_dir = config.data_dir.join("log");
    let file_appender = std::fs::create_dir_all(&log_dir)
        .ok()
        .and_then(|()| crate::log_file::DailyLogFile::open(&log_dir, keep).ok());

    // Non-blocking file writer: a background thread owns the disk I/O so a slow or
    // full disk never blocks a logging call site. The returned guard flushes the
    // queue on drop — the caller holds it until after `axum::serve` drains.
    let (file_writer, guard) = file_appender.map(file_log_writer).unzip();

    // JSON stdout by default (Alloy pod-log scrape → Loki, carrying the request
    // span's `trace_id` on every in-span line); `FERROFIN_LOG_FORMAT=text` (or
    // `log_format = "text"`) restores the legacy tee'd human-readable output for
    // interactive dev. The rotating FILE is ALWAYS plain text regardless —
    // `GET /System/Logs` feeds the Jellyfin dashboard log viewer, which renders
    // raw lines (a parity surface).
    let text_mode = config.log_format == crate::config::LogFormat::Text;
    let mut layers = build_fmt_layers(text_mode, file_writer);

    // Compose the OTLP layer in only when export is configured and its exporter
    // built, so tracing stays local-only otherwise.
    let otlp = build_tracer_provider();
    if let Some(Ok(provider)) = otlp.as_ref().map(|export| &export.provider) {
        let tracer = provider.tracer("ferrofin");
        // Stash the provider so `shutdown_tracing` can flush the batch queue.
        let _ = TRACER_PROVIDER.set(provider.clone());
        layers.push(tracing_opentelemetry::layer().with_tracer(tracer).boxed());
    }

    // `try_init` returns Err if a subscriber is already set (e.g. in tests); that
    // is fine — we only need one. The filter is applied as the outermost layer so
    // it gates every sink at once.
    let _ = tracing_subscriber::registry()
        .with(layers)
        .with(filter)
        .try_init();
    if let Some(export) = &otlp {
        export.log();
    }

    guard
}

/// Opts the whole process out of transparent huge pages (`PR_SET_THP_DISABLE`).
///
/// On a host whose THP mode is `always`, the kernel backs any 2 MiB stretch of
/// heap with a whole huge page however little of it is in use, and khugepaged
/// refills the small pages jemalloc hands back, so memory the server frees
/// raises its resident memory instead of lowering it. On the benchmark library,
/// after a scan, three minutes of browsing and a quarter hour idle, the server
/// held 269 MiB of anonymous memory with huge pages and 47 MiB without. On a host whose mode is `madvise` or `never` this changes nothing
/// by default; it also overrides an operator's `MALLOC_CONF=thp:always`. Child
/// processes (ffmpeg, ffprobe) inherit the setting.
///
/// # Errors
/// The `prctl` error: a kernel older than 3.15, or a seccomp policy that
/// refuses the call.
#[cfg(target_os = "linux")]
pub(crate) fn disable_transparent_huge_pages() -> std::io::Result<()> {
    // The kernel reads each argument as an unsigned long; flags 0 disables THP everywhere, and
    // the remaining arguments must be 0.
    let (disable, zero): (libc::c_ulong, libc::c_ulong) = (1, 0);
    // SAFETY: PR_SET_THP_DISABLE takes integers only and reads or writes no memory of ours.
    if unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, disable, zero, zero, zero) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Lines the file log queues for its writer thread. Once the queue is full (the
/// disk stalls), a new line is dropped, never waited for: Jellyfin's file sink
/// sits behind Serilog's `Async` sink, whose default queue holds 10,000 events
/// and drops the newest when full (`bufferSize = 10000`, `blockWhenFull =
/// false`). tracing-appender's own default, 128,000, keeps about 4 MB resident
/// from boot.
const FILE_LOG_QUEUE_LINES: usize = 10_000;

/// The non-blocking writer in front of the server's log file, queueing at most
/// [`FILE_LOG_QUEUE_LINES`] lines and dropping the rest.
fn file_log_writer<W: std::io::Write + Send + 'static>(
    file: W,
) -> (tracing_appender::non_blocking::NonBlocking, WorkerGuard) {
    tracing_appender::non_blocking::NonBlockingBuilder::default()
        .buffered_lines_limit(FILE_LOG_QUEUE_LINES)
        .lossy(true)
        .finish(file)
}

/// Type alias for the boxed, subscriber-erased log layers `init_tracing` composes.
type BoxedLayer = Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync>;

/// Builds the fmt sink layers for the chosen format + file writer.
///
/// Default (`text_mode = false`): JSON to stdout + plain text to the file. Text
/// mode: a single human-readable layer tee'd to stdout + file. The file sink is
/// always plain text (dashboard parity); when no file writer exists, only stdout
/// is written. Every text sink writes through [`RecordLines`], so a line break
/// inside a logged value cannot forge a record of its own.
fn build_fmt_layers(
    text_mode: bool,
    file_writer: Option<tracing_appender::non_blocking::NonBlocking>,
) -> Vec<BoxedLayer> {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::fmt::writer::MakeWriterExt as _;

    let mut layers: Vec<BoxedLayer> = Vec::new();
    match (text_mode, file_writer) {
        // Legacy path: one text layer tee'd to stdout + file. ANSI off so neither
        // sink carries colour escapes (the dashboard renders raw text).
        (true, Some(writer)) => layers.push(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(false)
                .with_writer(RecordLines(std::io::stdout.and(writer)))
                .boxed(),
        ),
        // Legacy fallback when the log dir can't be prepared: stdout-only text,
        // ANSI left at its auto default (matches the pre-refactor behaviour).
        (true, None) => layers.push(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_writer(RecordLines(std::io::stdout))
                .boxed(),
        ),
        // Default: JSON to stdout (structured, `trace_id`-carrying) + plain text
        // to the file only.
        (false, Some(writer)) => {
            layers.push(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_target(true)
                    .with_writer(std::io::stdout)
                    .boxed(),
            );
            layers.push(
                tracing_subscriber::fmt::layer()
                    .with_target(true)
                    .with_ansi(false)
                    .with_writer(RecordLines(writer))
                    .boxed(),
            );
        }
        (false, None) => layers.push(
            tracing_subscriber::fmt::layer()
                .json()
                .with_target(true)
                .with_writer(std::io::stdout)
                .boxed(),
        ),
    }
    layers
}

/// Reads `LogFileRetentionDays` from `{config_dir}/system.json`, best-effort.
///
/// The config manager isn't constructed this early, so this is a raw
/// `serde_json::Value` read. A missing file, parse error, absent field, or
/// out-of-range number all fall back to the Jellyfin default of `3`. A present
/// value (including `0` or negative) is used verbatim; the caller keeps only
/// the current day's file for `<= 0`.
fn read_retention_days(config_dir: &Path) -> i32 {
    const DEFAULT_RETENTION_DAYS: i32 = 3;
    std::fs::read_to_string(config_dir.join("system.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|cfg| {
            cfg.get("LogFileRetentionDays")
                .and_then(serde_json::Value::as_i64)
        })
        .and_then(|n| i32::try_from(n).ok())
        .unwrap_or(DEFAULT_RETENTION_DAYS)
}

/// Installs a panic hook (once) that logs the panic through `tracing` before
/// delegating to the previous hook.
///
/// Without this, a panic bypasses tracing entirely — it never reaches the JSON
/// stdout stream, the log file, or (with export on) the active span in Tempo.
/// The previous hook is preserved so abort/backtrace behaviour is unchanged.
/// It also records where the panic happened, for a scheduled task's result
/// (`ferrofin_util::panic::record_location`).
fn install_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            ferrofin_util::panic::record_location(info);
            let location = info
                .location()
                .map_or_else(String::new, ToString::to_string);
            tracing::error!(panic = %info, location = %location, "panicked");
            previous(info);
        }));
    });
}

/// The OTLP trace export the environment asks for, built but not yet logged.
struct OtlpExport {
    endpoint: String,
    ratio: f64,
    /// The tracer provider, or why the exporter could not be built.
    provider: Result<SdkTracerProvider, ExporterBuildError>,
}

impl OtlpExport {
    /// Logs whether spans are exported. `init_tracing` calls it once the
    /// subscriber is installed: a line logged while it is still being built
    /// reaches no sink, which left a failed exporter without a word.
    fn log(&self) {
        let endpoint = endpoint_for_log(&self.endpoint);
        match &self.provider {
            Ok(_) => tracing::info!(
                %endpoint,
                ratio = self.ratio,
                "OTLP trace export enabled"
            ),
            Err(e) => tracing::warn!(
                error = %e.to_string().replace(&self.endpoint, &endpoint),
                %endpoint,
                "OTLP exporter init failed; traces disabled"
            ),
        }
    }
}

/// `endpoint` without the `user:password@` an operator may have put in it: the
/// exporter ignores it, and a log line must not carry it.
fn endpoint_for_log(endpoint: &str) -> String {
    let (scheme, rest) = match endpoint.split_once("://") {
        Some((scheme, rest)) if !scheme.contains(['/', '?', '#']) => (Some(scheme), rest),
        _ => (None, endpoint),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let rest = match rest[..authority_end].rfind('@') {
        Some(at) => &rest[at + 1..],
        None => rest,
    };
    match scheme {
        Some(scheme) => format!("{scheme}://{rest}"),
        None => rest.to_owned(),
    }
}

/// Builds the OTLP tracer provider when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
///
/// Returns `None` when the endpoint env var is unset or empty. An exporter-init
/// error is carried in the result, not raised: the server must start regardless
/// (tracing then stays local-only), the same posture as metrics init. Traces are
/// the ONLY signal carried on OTLP; metrics stay on the Prometheus scrape and logs
/// on stdout/file.
fn build_tracer_provider() -> Option<OtlpExport> {
    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let ratio = sample_ratio(std::env::var("OTEL_TRACES_SAMPLER_ARG").ok().as_deref());
    let insecure = std::env::var("OTEL_EXPORTER_OTLP_TRACES_INSECURE")
        .or_else(|_| std::env::var("OTEL_EXPORTER_OTLP_INSECURE"))
        .ok();
    Some(otlp_export(endpoint, ratio, insecure.as_deref()))
}

/// [`build_tracer_provider`] once the environment is read: exports to
/// `endpoint`, sampling `ratio` of new roots.
fn otlp_export(endpoint: String, ratio: f64, insecure: Option<&str>) -> OtlpExport {
    let provider = tracer_provider_for(&endpoint, ratio, insecure);
    OtlpExport {
        endpoint,
        ratio,
        provider,
    }
}

/// The provider behind [`otlp_export`]: spans batch-exported over gRPC to
/// `endpoint`.
fn tracer_provider_for(
    endpoint: &str,
    ratio: f64,
    insecure: Option<&str>,
) -> Result<SdkTracerProvider, ExporterBuildError> {
    let mut builder = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint);
    if let Some(tls) = otlp_tls_config(endpoint, insecure) {
        builder = builder.with_tls_config(tls);
    }

    let exporter = builder.build()?;

    let resource = Resource::builder()
        .with_service_name("ferrofin")
        .with_attribute(KeyValue::new("service.version", crate::service_version()))
        .build();

    // ParentBased(TraceIdRatioBased): honour an upstream sampling decision when
    // one arrives, else sample `ratio` of new roots. Batch (never simple) exporter
    // so span export never blocks a request thread.
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            ratio,
        ))))
        .with_resource(resource)
        .build();
    Ok(provider)
}

/// The TLS config the OTLP exporter gets for `endpoint`: the system's roots when
/// it speaks TLS, else none (tonic loads the roots even for a plain endpoint).
/// The exporter's own config for an https endpoint trusts no root at all, so
/// every handshake would fail. The system store is the one reqwest verifies
/// against, and it carries a self-hosted collector's private CA.
fn otlp_tls_config(endpoint: &str, insecure: Option<&str>) -> Option<ClientTlsConfig> {
    otlp_uses_tls(endpoint, insecure).then(|| ClientTlsConfig::new().with_native_roots())
}

/// Whether the OTLP exporter speaks TLS to `endpoint`, by opentelemetry-otlp's
/// own rule: an explicit scheme decides (in any case, as `http::Uri` reads it),
/// and a bare `host:port` is https unless `insecure`
/// (`OTEL_EXPORTER_OTLP_TRACES_INSECURE`, else `OTEL_EXPORTER_OTLP_INSECURE`) is
/// `true`.
fn otlp_uses_tls(endpoint: &str, insecure: Option<&str>) -> bool {
    match endpoint.split_once("://") {
        Some((scheme, _)) if !scheme.contains(['/', '?', '#']) => {
            scheme.eq_ignore_ascii_case("https")
        }
        _ => !insecure.is_some_and(|v| v.eq_ignore_ascii_case("true")),
    }
}

/// Parses `OTEL_TRACES_SAMPLER_ARG` into a sampling ratio in `0.0..=1.0`.
///
/// Unset, unparseable, non-finite, or out-of-range input falls back to the fleet
/// default of `0.25`; in-range values are used as-is and anything outside is
/// clamped. Sampling is the storage lever, so the default is conservative.
fn sample_ratio(env_val: Option<&str>) -> f64 {
    const DEFAULT_RATIO: f64 = 0.25;
    env_val
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|r| r.is_finite())
        .map_or(DEFAULT_RATIO, |r| r.clamp(0.0, 1.0))
}

/// Flushes and shuts down the OTLP tracer provider, if one was started.
///
/// Called after `axum::serve` drains so the last batch of spans is exported
/// rather than silently dropped. A no-op when trace export is disabled.
pub fn shutdown_tracing() {
    if let Some(provider) = TRACER_PROVIDER.get()
        && let Err(e) = provider.shutdown()
    {
        tracing::warn!(error = %e, "tracer provider shutdown failed");
    }
}

/// The directory layout under the program-data root, ported from
/// `ServerApplicationPaths`: {data}/log, {config}, {cache}, {web}.
#[must_use]
pub fn application_paths(config: &Config) -> ferrofin_core::FerrofinServerApplicationPaths {
    ferrofin_core::FerrofinServerApplicationPaths::new(
        &config.data_dir,
        config.data_dir.join("log"),
        &config.config_dir,
        &config.cache_dir,
        &config.web_dir,
    )
}

/// Port of `ServerApplicationPaths.MakeSanityCheckOrThrow`, which
/// `Program.StartApp` runs before anything else touches the paths (Ferrofin runs
/// it once logging has started): every
/// server directory exists and carries its `.jellyfin-<kind>` marker.
///
/// # Errors
///
/// Returns the first directory that cannot be created or marked, or the
/// conflict when a directory carries another kind's marker (two server paths
/// point at one directory).
pub fn check_application_paths(config: &Config) -> anyhow::Result<()> {
    application_paths(config)
        .make_sanity_check()
        .context("the server's directories failed their startup check")
}

/// Opens the database and applies migrations: the SQLite file
/// `{data_dir}/ferrofin.db`, or the PostgreSQL one the `[database]` settings
/// name.
///
/// Creates the data directory (and SQLite's file) if missing, then runs all
/// pending migrations to bring the schema to head. Mirrors the
/// `JellyfinDbContext` migrate-on-startup step.
///
/// # Errors
///
/// Returns an error if the data directory cannot be created, the database cannot
/// be opened, or a migration fails.
pub async fn open_database(config: &Config) -> anyhow::Result<Database> {
    std::fs::create_dir_all(&config.data_dir).with_context(|| {
        format!(
            "failed to create data directory `{}`",
            config.data_dir.display()
        )
    })?;

    let (pool, cache) = (config.db_pool, config.db_statement_cache);
    let db = match config.database.backend {
        DatabaseBackend::Sqlite => {
            let url = config.database_url();
            let tuning = SqliteTuning {
                journal_size_limit_mib: config.db_journal_size_limit_mib,
                busy_timeout_secs: config.db_busy_timeout_secs,
            };
            Database::connect_tuned(&url, pool, cache, tuning)
                .await
                .with_context(|| format!("failed to open database `{url}`"))?
        }
        DatabaseBackend::Postgres => {
            Database::connect_postgres(&config.database.postgres()?, pool, cache).await?
        }
    };
    // Also writes the `{Type}-{Name}` key onto every keyless by-name row
    // (`ferrofin_db::presentation_key::backfill_by_name_presentation_keys`).
    db.run_migrations()
        .await
        .context("failed to apply database migrations")?;
    // Import the owner/open-access/shares of each playlist that has no
    // permission row yet from its BaseItems.Data JSON (12.0 serialises them), on
    // every boot, before anything is served — a playlist without its permission
    // row is owner-accessible to everyone. A playlist with a row keeps it: the
    // tables are the source of truth once imported.
    ferrofin_core::item_data::reconcile_playlist_permissions(&db)
        .await
        .context("failed to import playlist permissions from Data JSON")?;
    // The one-shot ports of 12.0's data routines: membership from Data JSON
    // for a database newly adopted from 10.11.8 (never from a 12.0 one, whose
    // JSON is frozen), orphaned extras, OwnerId relationships, version links.
    // The membership import expands a container's `%AppDataPath%` path; the
    // configured metadata path is not loaded yet and not needed, as 10.11
    // keeps playlists and box sets under the data path.
    let paths = ferrofin_core::virtual_paths::VirtualPathExpander::from_paths(Arc::new(
        application_paths(config),
    ));
    ferrofin_core::adoption_repairs::run_all(&db, &paths)
        .await
        .context("failed to run the adoption repairs")?;
    // Rows written before the persistence service derived `SortName` still
    // carry NULL, which makes them unsortable AND unreachable by the A-Z
    // `nameStartsWith` filter. A no-op once repaired, and on an adopted
    // Jellyfin database (which already populates the column).
    let repaired = ferrofin_core::item_persistence_service::backfill_missing_sort_names(&db)
        .await
        .context("failed to backfill missing sort names")?;
    if repaired > 0 {
        tracing::info!(items = repaired, "backfilled missing sort names");
    }
    match config.database.backend {
        DatabaseBackend::Sqlite => {
            tracing::info!(database = %config.database_path().display(), "database ready");
        }
        // The server answered to them, so none is a connection URL pasted into
        // the wrong setting, which would hold the password.
        DatabaseBackend::Postgres => tracing::info!(
            host = config.database.host,
            port = config.database.port.unwrap_or(DEFAULT_PORT),
            database = config.database.name,
            "database ready"
        ),
    }
    crate::last_backend::record(config);
    spawn_pool_sampler(&db);
    if db.backend() == ferrofin_db::sql::Backend::Postgres {
        spawn_search_index(&db);
    }
    Ok(db)
}

/// Makes the index that search reads on PostgreSQL ([`Database::build_search_index`]) while
/// the start goes on. The task ends with the pools of its server lifetime.
fn spawn_search_index(db: &Database) {
    let db = db.clone();
    let build = async move {
        if let Err(error) = db.build_search_index().await {
            tracing::warn!(
                %error,
                "could not make the index that search reads on PostgreSQL; search works without \
                 it, and the next start tries again"
            );
        }
    };
    let span = tracing::info_span!(parent: None, "search_index", trigger = "startup");
    tokio::spawn(tracing::Instrument::instrument(build, span));
}

/// Samples the connection pool every 5 s at `debug` level (`RUST_LOG=
/// ferrofin_server=debug`): total connections, idle connections, and — the
/// contention signal — how many are checked out. Under load, `in_use` pinned at
/// the pool cap means requests are queueing on connection acquisition, not on
/// query work (the diagnosis behind the pool-size default; see
/// `suite/perf/pool-sweep.sh`).
fn spawn_pool_sampler(db: &Database) {
    let pool = db.pool().clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tick.tick().await;
            // The pool is closed when its server lifetime ends (in-process
            // restart): stop sampling rather than keep it alive forever.
            if pool.is_closed() {
                break;
            }
            let size = pool.size();
            let idle = pool.num_idle();
            tracing::debug!(
                size,
                idle,
                in_use = size.saturating_sub(u32::try_from(idle).unwrap_or(u32::MAX)),
                "db_pool"
            );
        }
    });
}

/// Discovers and validates the ffmpeg / ffprobe executables. Port of
/// `MediaEncoder.SetFFmpegPath`.
///
/// Resolution order for the ffmpeg path:
/// 1. `config.ffmpeg_path` (`--ffmpeg` / `FERROFIN_FFMPEG_PATH`);
/// 2. `system_encoder_path` — the encoding configuration's saved
///    `EncoderAppPath` ([`persisted_encoder_app_path`]), if the caller has one;
/// 3. `ffmpeg` resolved on `$PATH`.
///
/// The chosen candidate is validated by running `<candidate> -version` and
/// requiring exit `0` plus output beginning `ffmpeg version`. The ffprobe path
/// is `config.ffprobe_path` if set, else `derive_ffprobe_path`'s port of
/// `FfprobePathRegex`; it is `-version`-validated the same way.
///
/// Alongside validation this runs the whole capability probe round — the
/// enumerations (`-encoders`, `-decoders`, `-filters`, `-hwaccels`, `-muxers`),
/// the per-filter and per-bitstream-filter option help pages, and the
/// `-hwaccel_flags +low_priority` acceptance check — and folds them, the
/// detected ffmpeg version, the OS, and the OS version into one
/// [`FfmpegCapabilities`]. Port of the *enumeration* half of
/// `MediaEncoder.SetFFmpegPath`.
///
/// Two probes `SetFFmpegPath` also runs are **not** here, for a stated reason
/// rather than for want of doing: the VAAPI driver-name and Vulkan
/// DRM-extension probes need the configured render node,
/// `EncodingOptions.vaapi_device`. That lives in the encoding
/// configuration store (`{config_dir}/encoding.json`), which no one has read
/// at this point in boot — `discover_ffmpeg` sees only [`Config`], and the
/// configuration manager is not built until `build_app_state` — and it is
/// mutable at runtime from the dashboard, so a value captured here could go
/// stale. [`crate::vaapi_probe`] therefore probes them lazily, once per device
/// path, at the point of first VAAPI use, and the playback planner and the
/// trickplay extractor share one prober and read its result for each VAAPI job
/// (`VaapiProber::capabilities`), so `is_vaapi_device_*` and `vaapi_vulkan_*`
/// describe the configured device there.
///
/// The VideoToolbox AV1-decode probe is here but spawns nothing: it reads the
/// CPU brand string (`has_av1_hardware_accel`).
///
/// `SetFFmpegPath`'s `CheckSupportedRuntimeKey` (the transcode-throttle pause
/// key) is [`probe_pause_keys`], run in the background after boot because the
/// upstream probe is a real-time job. Its `CheckSupportedProberOption` call is
/// outside the hardware matrix and is recorded as a numbered work item in the
/// hardware-transcoding roadmap.
///
/// # Errors
///
/// Returns an error if no candidate can be found, or if a found candidate fails
/// the version smoke check. The caller decides whether that aborts startup
/// (transcoding will 500 without a working ffmpeg) or merely disables playback.
pub async fn discover_ffmpeg(
    config: &Config,
    system_encoder_path: Option<&str>,
) -> anyhow::Result<FfmpegPaths> {
    let (ffmpeg, method) = resolve_ffmpeg_candidate(config, system_encoder_path)?;
    let ffprobe = match &config.ffprobe_path {
        Some(p) => p.clone(),
        None => derive_ffprobe_path(&ffmpeg),
    };

    // Every probe is an independent read of an already resolved path, so they
    // run CONCURRENTLY: each ffmpeg spawn costs 30-60 ms and running them in
    // series was 108 ms of a 188 ms cold start (58%), measured on a 9862-item
    // library. Nothing is skipped — the same two validations still gate boot,
    // and their errors are still reported ffmpeg-first, which is the order a
    // sequential run produced.
    let (
        ffmpeg_version,
        ffprobe_ok,
        filters,
        encoders,
        decoders,
        hwaccels,
        chromaprint_muxer,
        filter_options,
        bsf_options,
        low_priority_hwaccel_flag,
        prober_first_video_frame,
        os_version,
    ) = Box::pin(probe_round(&ffmpeg, &ffprobe)).await;
    let ffmpeg_version = ffmpeg_version
        .with_context(|| format!("ffmpeg validation failed (resolved via {method})"))?;
    ffprobe_ok
        .with_context(|| {
            format!(
                "ffprobe validation failed (derived from `{}`)",
                ffmpeg.display()
            )
        })
        .context(ValidatedFfmpegPath {
            path: ffmpeg.clone(),
        })?;

    // `MediaEncoder.SetFFmpegPath` asks only on macOS, of an ffmpeg with the
    // VideoToolbox hwaccel.
    let videotoolbox_av1_decode = Platform::current().is_macos()
        && hwaccels
            .iter()
            .any(|hwaccel| hwaccel.eq_ignore_ascii_case("videotoolbox"))
        && has_av1_hardware_accel();
    let mut builder = FfmpegCapabilities::builder()
        .filters(filters)
        .encoders(encoders)
        .decoders(decoders)
        .hwaccels(hwaccels)
        .platform(Platform::current())
        // `RuntimeInformation.OSArchitecture == Arm64`; only the Apple Silicon
        // VideoToolbox decode branches read it.
        .arm64(std::env::consts::ARCH == "aarch64")
        .low_priority_hwaccel_flag(low_priority_hwaccel_flag)
        .prober_first_video_frame(prober_first_video_frame)
        .videotoolbox_av1_decode(videotoolbox_av1_decode)
        .validated(true);
    if let Some(version) = ffmpeg_version {
        builder = builder.ffmpeg_version(version);
    }
    if let Some(version) = os_version {
        builder = builder.os_version(version);
    }
    for (option, supported) in FilterOption::ALL.into_iter().zip(filter_options) {
        builder = builder.filter_option(option, supported);
    }
    for (option, supported) in BsfOption::ALL.into_iter().zip(bsf_options) {
        builder = builder.bsf_option(option, supported);
    }
    let capabilities = builder.build();

    tracing::info!(
        ffmpeg = %ffmpeg.display(),
        ffprobe = %ffprobe.display(),
        version = ?capabilities.ffmpeg_version(),
        os_version = ?capabilities.os_version(),
        platform = ?capabilities.platform(),
        tonemapx = capabilities.supports_filter("tonemapx"),
        libfdk_aac = capabilities.supports_encoder("libfdk_aac"),
        videotoolbox_av1_decode = capabilities.is_videotoolbox_av1_decode(),
        chromaprint_muxer,
        "media encoder ready"
    );
    // The full capability set is a debug-level detail: it is fixed for the
    // lifetime of the process and only matters when diagnosing why a hardware
    // path was not taken.
    tracing::debug!(capabilities = ?capabilities, "media encoder capabilities");
    Ok(FfmpegPaths {
        encoder_app_path_display: Some(ffmpeg.clone()),
        ffmpeg,
        ffprobe,
        capabilities,
        chromaprint_muxer,
    })
}

/// The arguments of `EncoderValidator.CheckSupportedRuntimeKey`'s dummy encode
/// (Jellyfin 12.1, unchanged in 12.2): a 1x1 source at 1 fps, paced in real time
/// and capped at 5 s, so it cannot finish before ffmpeg first polls stdin. The
/// earlier form (`nullsrc=s=1x1:d=10000`, no `-re`) finished in about 0.3 s on a
/// fast CPU, before the `?` was read, and never printed the help.
const PAUSE_PROBE_ARGS: [&str; 9] = [
    "-hide_banner",
    "-re",
    "-f",
    "lavfi",
    "-i",
    "nullsrc=s=1x1:r=1:d=5",
    "-f",
    "null",
    "-",
];

/// Probes the ffmpeg at `ffmpeg` for its keyboard pause controls and publishes
/// them to `slot`, which the transcode manager reads on every throttle tick.
///
/// The probe is a real-time ffmpeg job (about a second or more), so it runs in
/// the background after boot, never on the path to the listening socket.
pub async fn probe_pause_keys(
    ffmpeg: PathBuf,
    version: Option<FfmpegVersion>,
    slot: ferrofin_mediaencoding::transcoding::throttler::PauseKeySlot,
) {
    use ferrofin_mediaencoding::transcoding::throttler::PauseKeys;
    let pkey_pause_supported = probe_runtime_pause(&ffmpeg).await;
    let keys = PauseKeys::select(pkey_pause_supported, version);
    slot.set(keys);
    tracing::info!(pkey_pause_supported, ?keys, "ffmpeg pause key probed");
}

/// Detects Jellyfin-ffmpeg's explicit pause key from its interactive help.
///
/// Matches EncoderValidator.CheckSupportedRuntimeKey's arguments, stdin (`?q`)
/// and exact, case-sensitive help description. An absent key or failed probe
/// does not grant keyboard support; [`probe_pause_keys`] applies the legacy
/// version gate through `PauseKeys::select`.
async fn probe_runtime_pause(ffmpeg: &Path) -> bool {
    use tokio::io::AsyncWriteExt as _;
    let probe = async {
        let mut child = tokio::process::Command::new(ffmpeg)
            .args(PAUSE_PROBE_ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // `?` prints the key help; `q` then stops the job at once.
            stdin.write_all(b"?q").await?;
            // Closing stdin matches disposing EncoderValidator's test writer.
            stdin.shutdown().await?;
        }
        let output = child.wait_with_output().await?;
        Ok::<_, std::io::Error>(
            String::from_utf8_lossy(&output.stderr).contains("p      pause transcoding"),
        )
    };
    match tokio::time::timeout(std::time::Duration::from_secs(15), probe).await {
        Ok(Ok(supported)) => supported,
        Ok(Err(error)) => {
            tracing::warn!(%error,"ffmpeg runtime pause probe failed");
            false
        }
        Err(_) => {
            tracing::warn!("ffmpeg runtime pause probe timed out");
            false
        }
    }
}

/// Runs the whole startup probe round against an already-resolved pair of
/// binaries, concurrently.
///
/// Split out and awaited behind a `Box::pin` so the eleven concurrent probe
/// futures live on the heap for the moment they run, rather than inflating the
/// state machine of every enclosing future up to `run()`. The probes are
/// boot-only; one allocation is cheaper than carrying their combined size in
/// the server's top-level future for the whole process lifetime.
#[allow(
    clippy::type_complexity,
    reason = "a one-shot boot tuple destructured immediately at its single call \
              site; naming a struct for it would add no clarity"
)]
async fn probe_round(
    ffmpeg: &Path,
    ffprobe: &Path,
) -> (
    anyhow::Result<Option<FfmpegVersion>>,
    anyhow::Result<Option<FfmpegVersion>>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    bool,
    [bool; FilterOption::ALL.len()],
    [bool; BsfOption::ALL.len()],
    bool,
    bool,
    Option<FfmpegVersion>,
) {
    tokio::join!(
        validate_binary(ffmpeg, "ffmpeg"),
        validate_binary(ffprobe, "ffprobe"),
        probe_list(ffmpeg, "-filters", EncoderValidator::get_filters_internal),
        probe_list(ffmpeg, "-encoders", EncoderValidator::get_encoders_internal),
        probe_list(ffmpeg, "-decoders", EncoderValidator::get_decoders_internal),
        probe_list(ffmpeg, "-hwaccels", EncoderValidator::get_hwaccels_internal),
        probe_has(ffmpeg, "-muxers", "chromaprint"),
        probe_filter_options(ffmpeg),
        probe_bsf_options(ffmpeg),
        probe_hwaccel_flag(ffmpeg, "low_priority"),
        probe_prober_option(ffprobe, "only_first_vframe"),
        read_os_version(),
    )
}

/// Runs the `-h filter=<name>` help page for every filter a [`FilterOption`]
/// asks about, concurrently, and resolves each option from its page.
///
/// Port of `EncoderValidator.GetFiltersWithOption`. Upstream spawns ffmpeg once
/// per *option*; several options share a filter (`overlay_opencl` and
/// `overlay_cuda` are each asked two questions), so this spawns once per
/// distinct *filter* and answers every question from that one page. Same
/// answers, fewer processes on the startup path.
async fn probe_filter_options(ffmpeg: &Path) -> [bool; FilterOption::ALL.len()] {
    let pages = probe_help_pages(
        ffmpeg,
        "filter",
        FilterOption::ALL.map(|option| filter_option_probe(option).0),
    )
    .await;
    FilterOption::ALL.map(|option| {
        let (filter, want) = filter_option_probe(option);
        pages.get(filter).is_some_and(|page| {
            EncoderValidator::check_filter_with_option_internal(page, filter, want)
        })
    })
}

/// Runs the `-h bsf=<name>` help page for every bitstream filter a
/// [`BsfOption`] asks about, concurrently, and resolves each option from its
/// page. Port of `EncoderValidator.GetBitStreamFiltersWithOption`.
async fn probe_bsf_options(ffmpeg: &Path) -> [bool; BsfOption::ALL.len()] {
    let pages = probe_help_pages(
        ffmpeg,
        "bsf",
        BsfOption::ALL.map(|option| bsf_option_probe(option).0),
    )
    .await;
    BsfOption::ALL.map(|option| {
        let (filter, want) = bsf_option_probe(option);
        pages.get(filter).is_some_and(|page| {
            EncoderValidator::check_bsf_with_option_internal(page, filter, want)
        })
    })
}

/// Captures `ffmpeg -h <kind>=<name>` for each distinct `name`, concurrently.
///
/// A name whose probe fails is simply absent from the map, which reads as
/// "option not supported" — the same catch-and-assume-none contract the other
/// capability probes use.
async fn probe_help_pages(
    ffmpeg: &Path,
    kind: &'static str,
    names: impl IntoIterator<Item = &'static str>,
) -> std::collections::HashMap<&'static str, String> {
    let mut distinct: Vec<&'static str> = Vec::new();
    for name in names {
        if !distinct.contains(&name) {
            distinct.push(name);
        }
    }

    let mut set = tokio::task::JoinSet::new();
    for name in distinct {
        let ffmpeg = ffmpeg.to_path_buf();
        set.spawn(async move {
            let output = tokio::process::Command::new(&ffmpeg)
                .args(["-hide_banner", "-h", &format!("{kind}={name}")])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await;
            // `-h` exits 0 even for an unknown filter (it prints generic help),
            // so the status is not the signal here — the page content is, and
            // the pure check requires the page to name what was asked about.
            let page = match output {
                Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
                Err(e) => {
                    tracing::debug!(error = %e, kind, name, "error running ffmpeg help probe");
                    return None;
                }
            };
            Some((name, page))
        });
    }

    let mut pages = std::collections::HashMap::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Some((name, page))) => {
                pages.insert(name, page);
            }
            Ok(None) => {}
            Err(e) => tracing::debug!(error = %e, kind, "ffmpeg help probe task failed"),
        }
    }
    pages
}

/// Whether `ffprobe` accepts `-<option>`, decided by its exit status on a 1x1
/// one-second null source. Port of `EncoderValidator.CheckSupportedProberOption`
/// (`-loglevel quiet -f lavfi -i nullsrc=s=1x1:d=1 -{option}`).
async fn probe_prober_option(ffprobe: &Path, option: &str) -> bool {
    let status = tokio::process::Command::new(ffprobe)
        .args([
            "-loglevel",
            "quiet",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=1x1:d=1",
            &format!("-{option}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    match status {
        Ok(status) => status.success(),
        Err(e) => {
            tracing::debug!(error = %e, option, "error probing ffprobe option");
            false
        }
    }
}

/// Whether ffmpeg accepts `-hwaccel_flags +<flag>`, decided by exit status on a
/// one-pixel null encode. Port of `EncoderValidator.CheckSupportedHwaccelFlag`.
async fn probe_hwaccel_flag(ffmpeg: &Path, flag: &str) -> bool {
    let status = tokio::process::Command::new(ffmpeg)
        .args([
            "-loglevel",
            "quiet",
            "-hwaccel_flags",
            &format!("+{flag}"),
            "-hide_banner",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=1x1:d=100",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    match status {
        Ok(status) => status.success(),
        Err(e) => {
            tracing::debug!(error = %e, flag, "error probing ffmpeg hwaccel flag");
            false
        }
    }
}

/// Reads the operating system's version. Port of `Environment.OSVersion.Version`.
///
/// Linux driver workarounds read the kernel version. Apple Silicon's
/// H.264 Hi10P decode gate needs the macOS product version, not Darwin.
/// `None` when it cannot be read, or on any other platform, which fails every
/// gate — the same outcome .NET reaches from its unparseable-release `0.0.0.0`.
async fn read_os_version() -> Option<FfmpegVersion> {
    if Platform::current().is_macos() {
        let output = tokio::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .await
            .ok()?;
        return output
            .status
            .success()
            .then(|| parse_os_release(String::from_utf8_lossy(&output.stdout).trim()));
    }
    if !Platform::current().is_linux() {
        return None;
    }
    let release = tokio::fs::read_to_string("/proc/sys/kernel/osrelease")
        .await
        .ok()?;
    Some(parse_os_release(release.trim()))
}

/// The CPU classes whose VideoToolbox cannot decode AV1. Port of
/// `ApplePlatformHelper._av1DecodeBlacklistedCpuClass`.
const AV1_DECODE_BLOCKED_CPU_CLASSES: [&str; 2] = ["M1", "M2"];

/// Whether this Mac decodes AV1 on VideoToolbox. Port of
/// `ApplePlatformHelper.HasAv1HardwareAccel`: Apple Silicon only, and not an
/// M1 or M2 by the CPU brand string. A brand that cannot be read is logged and
/// reads as no, so AV1 decodes in software.
fn has_av1_hardware_accel() -> bool {
    if std::env::consts::ARCH != "aarch64" {
        return false;
    }
    match read_cpu_brand() {
        Ok(brand) => brand_decodes_av1(&brand),
        Err(error) => {
            tracing::error!(%error, "could not read the CPU brand string; AV1 decodes in software");
            false
        }
    }
}

/// Whether a CPU brand string names neither M1 nor M2, ignoring case.
fn brand_decodes_av1(brand: &str) -> bool {
    let brand = brand.to_ascii_uppercase();
    !AV1_DECODE_BLOCKED_CPU_CLASSES
        .iter()
        .any(|class| brand.contains(class))
}

/// The CPU brand string, `machdep.cpu.brand_string`. Port of
/// `ApplePlatformHelper.GetSysctlValue`: the value's length first, then the
/// value, without its trailing NUL.
#[cfg(target_os = "macos")]
fn read_cpu_brand() -> std::io::Result<String> {
    const NAME: &std::ffi::CStr = c"machdep.cpu.brand_string";
    let failed = |status: libc::c_int| {
        std::io::Error::other(format!(
            "failed to get sysctl value for {} with error {status}",
            NAME.to_string_lossy()
        ))
    };
    let mut length: libc::size_t = 0;
    // SAFETY: NAME is NUL-terminated, and a null buffer asks only for the
    // value's length, which is written to `length`.
    let status = unsafe {
        libc::sysctlbyname(
            NAME.as_ptr(),
            std::ptr::null_mut(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || length == 0 {
        return Err(failed(status));
    }
    let mut buffer = vec![0_u8; length];
    // SAFETY: `buffer` holds `length` writable bytes; sysctlbyname writes at
    // most that many and sets `length` to the number written.
    let status = unsafe {
        libc::sysctlbyname(
            NAME.as_ptr(),
            buffer.as_mut_ptr().cast(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return Err(failed(status));
    }
    Ok(sysctl_string(buffer, length))
}

/// A sysctl string value as `GetSysctlValue` returns it: the `length` bytes the
/// call wrote, without the trailing NUL, invalid UTF-8 replaced.
#[cfg(any(target_os = "macos", test))]
fn sysctl_string(mut value: Vec<u8>, length: usize) -> String {
    value.truncate(length.saturating_sub(1));
    String::from_utf8_lossy(&value).into_owned()
}

/// No CPU brand string to read off macOS.
#[cfg(not(target_os = "macos"))]
fn read_cpu_brand() -> std::io::Result<String> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Whether `ffmpeg <flag>` output contains `needle`.
///
/// The capability probes that need a whole parsed list go through
/// [`probe_list`]; this is the substring form, for a capability whose only
/// question is presence (the `chromaprint` muxer). A probe failure reports
/// `false` — same catch-and-assume-none contract as [`probe_list`].
async fn probe_has(ffmpeg: &Path, flag: &str, needle: &str) -> bool {
    let output = tokio::process::Command::new(ffmpeg)
        .args(["-hide_banner", flag])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).contains(needle),
        Ok(out) => {
            tracing::debug!(status = %out.status, flag, "ffmpeg capability probe failed; assuming none");
            false
        }
        Err(e) => {
            tracing::debug!(error = %e, flag, "error running ffmpeg capability probe");
            false
        }
    }
}

/// Captures `ffmpeg <flag>` and parses the names it lists.
///
/// Every probe here uses `Command::output()` / `status()`, which drain stdout
/// and stderr concurrently. This is a deliberate mechanism divergence from C#
/// `EncoderValidator.GetProcessOutput`, which reads only one of the two pipes
/// and can therefore deadlock if a probe fills the other pipe's buffer. The
/// decisions taken from the captured text are identical; only the way it is
/// captured differs.
///
/// Drives all four enumerations — `-filters`, `-encoders`, `-decoders`,
/// `-hwaccels` — with the matching `EncoderValidator::get_*_internal` parser.
/// Port of the process half of `EncoderValidator.GetFFmpegFilters` /
/// `GetCodecs` / `GetHwaccelTypes`. A probe failure is not fatal —
/// capability-gated arguments are simply skipped — so errors log and return an
/// empty list, matching the C# catch-and-return-empty.
async fn probe_list(ffmpeg: &Path, flag: &str, parse: fn(&str) -> Vec<String>) -> Vec<String> {
    let output = tokio::process::Command::new(ffmpeg)
        .args(["-hide_banner", flag])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;
    match output {
        Ok(out) if out.status.success() => parse(&String::from_utf8_lossy(&out.stdout)),
        Ok(out) => {
            tracing::debug!(status = %out.status, flag, "ffmpeg capability probe failed; assuming none");
            Vec::new()
        }
        Err(e) => {
            tracing::debug!(error = %e, flag, "error running ffmpeg capability probe");
            Vec::new()
        }
    }
}

/// Picks the ffmpeg candidate path and a human label for how it was found,
/// without touching the filesystem beyond a `$PATH` lookup.
fn resolve_ffmpeg_candidate(
    config: &Config,
    system_encoder_path: Option<&str>,
) -> anyhow::Result<(PathBuf, &'static str)> {
    if let Some(explicit) = &config.ffmpeg_path {
        return Ok((explicit.clone(), "config (--ffmpeg / FERROFIN_FFMPEG_PATH)"));
    }
    if let Some(system) = system_encoder_path.filter(|s| !s.is_empty()) {
        return Ok((
            PathBuf::from(system),
            "encoding configuration EncoderAppPath",
        ));
    }
    if let Some(found) = which_on_path("ffmpeg") {
        return Ok((found, "$PATH"));
    }
    anyhow::bail!(
        "no ffmpeg found: set --ffmpeg / FERROFIN_FFMPEG_PATH, configure the encoding \
         EncoderAppPath, or install ffmpeg on $PATH"
    )
}

/// Derives the ffprobe path from a resolved ffmpeg path.
///
/// Port of `MediaEncoder.FfprobePathRegex`
/// (`[^\/\\]+?(\.[^\/\\\n.]+)?$` replaced with `ffprobe$1`): the whole final
/// path component is replaced by `ffprobe`, keeping only a trailing `.ext`.
/// `jellyfin-ffmpeg` and `ffmpeg-static` both become `ffprobe`; `ffmpeg.exe`
/// becomes `ffprobe.exe`; `ffmpeg-6.1` becomes `ffprobe.1`. Both `/` and `\` end a
/// directory component, whatever the platform.
fn derive_ffprobe_path(ffmpeg: &Path) -> PathBuf {
    let path = ffmpeg.to_string_lossy();
    let split = path.rfind(['/', '\\']).map_or(0, |at| at + 1);
    let (directory, name) = path.split_at(split);
    // `(\.[^.]+)?` after at least one character: the last dot-suffix, when the
    // dot is not the name's first character.
    let extension = name
        .rfind('.')
        .filter(|dot| *dot > 0 && *dot + 1 < name.len() && !name.contains('\n'))
        .map_or("", |dot| &name[dot..]);
    PathBuf::from(format!("{directory}ffprobe{extension}"))
}

/// The ffmpeg path an administrator saved in the named encoding configuration
/// (`EncoderAppPath`), which `MediaEncoder.SetFFmpegPath` prefers over `$PATH`
/// when no command-line/environment path is given.
///
/// Reads `{config}/encoding.json` (the live store, which the boot has moved
/// out of an earlier release's `users/named/` by then); a server whose
/// configuration has not been saved by Ferrofin yet falls back to the adopted
/// Jellyfin `{config}/encoding.xml`. A missing, unreadable or blank value is
/// "not configured" — startup must not fail on it.
#[must_use]
pub fn persisted_encoder_app_path(config_dir: &Path) -> Option<String> {
    let json = config_dir.join("encoding.json");
    if let Ok(raw) = std::fs::read_to_string(&json) {
        return serde_json::from_str::<serde_json::Value>(&raw)
            .ok()?
            .get("EncoderAppPath")?
            .as_str()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_owned);
    }
    let xml = std::fs::read_to_string(config_dir.join("encoding.xml")).ok()?;
    let start = xml.find("<EncoderAppPath>")? + "<EncoderAppPath>".len();
    let end = xml[start..].find("</EncoderAppPath>")? + start;
    let value = xml[start..end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    Some(value.trim().to_owned()).filter(|path| !path.is_empty())
}

/// Runs `<binary> -version`, asserts it is a genuine ffmpeg-family tool, and
/// returns the version it reported.
///
/// Requires exit status `0` and stdout beginning with `<expected_prefix> version`
/// (e.g. `ffmpeg version` / `ffprobe version`), matching the `EncoderValidator`
/// smoke-check contract. The captured output is additionally run through
/// [`EncoderValidator::validate_version_internal`] so an out-of-range or avconv
/// build is rejected the same way the runtime validator would.
///
/// The parsed version comes from the same captured output, so learning it costs
/// no extra spawn. A build that names no release (a git build's
/// `ffmpeg version N-…`) reads as the release its libavutil names; one whose
/// version cannot be read at all fails validation.
///
/// # Errors
///
/// Returns an error if the process cannot be spawned, exits non-zero, or its
/// output is not recognised as a supported ffmpeg-family version.
async fn validate_binary(
    binary: &Path,
    expected_prefix: &str,
) -> anyhow::Result<Option<FfmpegVersion>> {
    let output = tokio::process::Command::new(binary)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .with_context(|| format!("failed to spawn `{} -version`", binary.display()))?;

    anyhow::ensure!(
        output.status.success(),
        "`{} -version` exited with {}",
        binary.display(),
        output.status
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let banner = format!("{expected_prefix} version");
    anyhow::ensure!(
        stdout.trim_start().starts_with(&banner),
        "`{} -version` output did not start with `{banner}`",
        binary.display()
    );

    // ffprobe shares ffmpeg's version banner, so validate both against the
    // ffmpeg version range using the shared pure validator.
    let validator = EncoderValidator::new(binary.to_string_lossy().into_owned());
    anyhow::ensure!(
        validator.validate_version_internal(&stdout),
        "`{}` reported an unsupported ffmpeg version (need >= {})",
        binary.display(),
        ferrofin_mediaencoding::encoder::MIN_VERSION
    );
    Ok(validator.get_ffmpeg_version_internal(&stdout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_logs::CapturedLogs;

    /// `ApplePlatformHelper.HasAv1HardwareAccel`'s brand decision: a brand
    /// naming M1 or M2, in any case, keeps AV1 in software. An Intel brand
    /// passes it, but an Intel Mac never reaches it: the probe is Apple Silicon
    /// only. An empty brand passes too, as upstream's does.
    #[rstest::rstest]
    #[case::m1("Apple M1", false)]
    #[case::m1_pro("Apple M1 Pro", false)]
    #[case::m2_max("Apple M2 Max", false)]
    #[case::lowercase_m2("apple m2", false)]
    #[case::m3("Apple M3", true)]
    #[case::m4("Apple M4", true)]
    #[case::intel("Intel(R) Core(TM) i9-9980HK CPU @ 2.40GHz", true)]
    #[case::empty("", true)]
    fn the_cpu_brand_decides_videotoolbox_av1_decode(#[case] brand: &str, #[case] decodes: bool) {
        assert_eq!(brand_decodes_av1(brand), decodes);
    }

    /// `GetSysctlValue`'s decoding: the bytes written, less the NUL. A value
    /// that is only its NUL is empty, and a value that shrank between the
    /// length read and the value read keeps only what was written.
    #[rstest::rstest]
    #[case::brand(b"Apple M3\0".to_vec(), 9, "Apple M3")]
    #[case::nul_only(b"\0".to_vec(), 1, "")]
    #[case::shrunk(b"Apple M3\0\0\0\0".to_vec(), 9, "Apple M3")]
    #[case::nothing_written(b"Apple M3\0".to_vec(), 0, "")]
    #[case::invalid_utf8(b"Apple \xffM4\0".to_vec(), 10, "Apple \u{fffd}M4")]
    fn a_sysctl_string_drops_its_nul(
        #[case] value: Vec<u8>,
        #[case] length: usize,
        #[case] expected: &str,
    ) {
        assert_eq!(sysctl_string(value, length), expected);
    }

    /// Port of `ApplePlatformHelperTests.GetSysctlValue_CpuBrand_NotEmpty`.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_cpu_brand_reads_without_its_nul() {
        let brand = read_cpu_brand().expect("the CPU brand string reads on macOS");
        assert_ne!(brand, "");
        assert!(!brand.contains('\0'));
    }

    /// Off macOS there is no brand to read, so the probe says no whatever the
    /// architecture.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn there_is_no_videotoolbox_av1_decode_off_macos() {
        assert_eq!(
            read_cpu_brand().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert!(!has_av1_hardware_accel());
    }

    /// After the opt-out the kernel reports huge pages off for the process.
    #[cfg(target_os = "linux")]
    #[test]
    fn transparent_huge_pages_are_off_after_the_opt_out() {
        disable_transparent_huge_pages().expect("prctl");

        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        assert!(
            status
                .lines()
                .any(|line| line.split_whitespace().eq(["THP_enabled:", "0"])),
            "{status}"
        );
    }

    /// Startup runs `MakeSanityCheckOrThrow` (`Program.StartApp`): every
    /// server directory exists and carries its `.jellyfin-<kind>` marker, and
    /// the cache its `CACHEDIR.TAG`.
    #[test]
    fn the_startup_check_creates_and_marks_the_server_directories() {
        let tmp = tempfile::tempdir().unwrap();

        check_application_paths(&Config::test_stub(tmp.path())).expect("checked");

        // `test_stub`'s data directory is `data/`, beside `config/` and `cache/`.
        for (dir, marker) in [
            ("config", "config"),
            ("data/log", "log"),
            ("data/plugins", "plugin"),
            ("data", "data"),
            ("cache", "cache"),
            ("data/data", "data"),
            ("data/root", "root"),
        ] {
            let path = tmp.path().join(dir).join(format!(".jellyfin-{marker}"));
            assert!(path.is_file(), "missing {}", path.display());
        }
        assert!(tmp.path().join("cache/CACHEDIR.TAG").is_file());
    }

    /// A server directory carrying another kind's marker means two server
    /// paths point at one directory: startup refuses it, as upstream's
    /// `CheckOrCreateMarker` throws.
    #[test]
    fn the_startup_check_refuses_a_directory_marked_for_another_path() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("data/root")).unwrap();
        std::fs::write(tmp.path().join("data/root/.jellyfin-config"), "").unwrap();

        let error = check_application_paths(&Config::test_stub(tmp.path()))
            .expect_err("startup refuses the directory");

        let message = format!("{error:#}");
        assert!(
            message.contains("Expected to find only .jellyfin-root but found marker for")
                && message.contains(".jellyfin-config"),
            "{message}"
        );
    }

    /// The likeliest clash: the cache directory set to the data directory.
    #[test]
    fn the_startup_check_refuses_a_cache_in_the_data_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::test_stub(tmp.path());
        config.cache_dir = config.data_dir.clone();

        let error = check_application_paths(&config).expect_err("startup refuses the layout");

        let message = format!("{error:#}");
        assert!(
            message.contains("Expected to find only .jellyfin-cache but found marker for")
                && message.contains(".jellyfin-data"),
            "{message}"
        );
    }

    #[test]
    fn derive_ffprobe_replaces_basename_in_dir() {
        let probe = derive_ffprobe_path(Path::new("/usr/bin/ffmpeg"));
        assert_eq!(probe, PathBuf::from("/usr/bin/ffprobe"));
    }

    #[test]
    fn derive_ffprobe_handles_suffixed_basename() {
        // `FfprobePathRegex` replaces the whole name and keeps only `.ext`.
        let probe = derive_ffprobe_path(Path::new("/opt/ffmpeg/bin/ffmpeg-6.1"));
        assert_eq!(probe, PathBuf::from("/opt/ffmpeg/bin/ffprobe.1"));
    }

    /// `FfprobePathRegex` over names the old substring rule got wrong: the whole
    /// final component becomes `ffprobe`, only `.ext` survives, and either
    /// separator ends the directory.
    #[test]
    fn derive_ffprobe_follows_the_upstream_regex() {
        for (ffmpeg, expected) in [
            (
                "/usr/lib/jellyfin-ffmpeg/jellyfin-ffmpeg",
                "/usr/lib/jellyfin-ffmpeg/ffprobe",
            ),
            ("/opt/bin/ffmpeg-static", "/opt/bin/ffprobe"),
            ("/opt/bin/ffmpeg.exe", "/opt/bin/ffprobe.exe"),
            (r"C:\tools\ffmpeg.exe", r"C:\tools\ffprobe.exe"),
            ("/opt/bin/ffmpeg.v2.sh", "/opt/bin/ffprobe.sh"),
            ("/opt/bin/.ffmpeg", "/opt/bin/ffprobe"),
            ("/opt/bin/ffmpeg.", "/opt/bin/ffprobe"),
            ("/opt/bin/", "/opt/bin/ffprobe"),
            ("ffmpeg.exe", "ffprobe.exe"),
        ] {
            assert_eq!(
                derive_ffprobe_path(Path::new(ffmpeg)),
                PathBuf::from(expected),
                "{ffmpeg}"
            );
        }
    }

    /// `SetFFmpegPath`'s middle rung: the saved encoding configuration's
    /// `EncoderAppPath`, from the live JSON store or the adopted XML, and
    /// "not configured" for every unusable shape.
    #[test]
    fn the_saved_encoder_path_comes_from_json_then_adopted_xml() {
        let write = |dir: &Path, relative: &str, body: &str| {
            let path = dir.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            persisted_encoder_app_path(tmp.path()),
            None,
            "nothing saved"
        );

        // Adopted Jellyfin XML (before Ferrofin has saved its own store).
        write(
            tmp.path(),
            "encoding.xml",
            "<EncodingOptions><EncoderAppPathDisplay>/shown</EncoderAppPathDisplay>\
             <EncoderAppPath>/opt/a&amp;b/ffmpeg</EncoderAppPath></EncodingOptions>",
        );
        assert_eq!(
            persisted_encoder_app_path(tmp.path()).as_deref(),
            Some("/opt/a&b/ffmpeg"),
            "the display field is not the selector"
        );
        write(
            tmp.path(),
            "encoding.xml",
            "<EncodingOptions><EncoderAppPath /></EncodingOptions>",
        );
        assert_eq!(
            persisted_encoder_app_path(tmp.path()),
            None,
            "self-closing is blank"
        );
        write(
            tmp.path(),
            "encoding.xml",
            "<EncodingOptions><EncoderAppPath>  </EncoderAppPath></EncodingOptions>",
        );
        assert_eq!(persisted_encoder_app_path(tmp.path()), None, "blank");

        // The live store wins once it exists, even over an XML that names another.
        write(
            tmp.path(),
            "encoding.xml",
            "<EncodingOptions><EncoderAppPath>/from/xml</EncoderAppPath></EncodingOptions>",
        );
        write(
            tmp.path(),
            "encoding.json",
            r#"{"EncoderAppPath":" /from/json/ffmpeg ","EncoderAppPathDisplay":"/shown"}"#,
        );
        assert_eq!(
            persisted_encoder_app_path(tmp.path()).as_deref(),
            Some("/from/json/ffmpeg")
        );
        for unusable in [
            r#"{"EncoderAppPath":""}"#,
            r#"{"EncoderAppPath":null}"#,
            "{}",
            "not json",
        ] {
            write(tmp.path(), "encoding.json", unusable);
            assert_eq!(persisted_encoder_app_path(tmp.path()), None, "{unusable}");
        }
    }

    #[test]
    fn derive_ffprobe_bare_name_has_no_dir() {
        let probe = derive_ffprobe_path(Path::new("ffmpeg"));
        assert_eq!(probe, PathBuf::from("ffprobe"));
    }

    #[test]
    fn derive_ffprobe_unusual_name_falls_back_to_sibling() {
        let probe = derive_ffprobe_path(Path::new("/usr/local/bin/avc"));
        assert_eq!(probe, PathBuf::from("/usr/local/bin/ffprobe"));
    }

    #[test]
    fn explicit_config_ffmpeg_path_is_preferred() {
        let cfg = config_with_ffmpeg(Some("/custom/ffmpeg"));
        let (path, method) = resolve_ffmpeg_candidate(&cfg, Some("/sys/ffmpeg")).unwrap();
        assert_eq!(path, PathBuf::from("/custom/ffmpeg"));
        assert!(method.contains("config"));
    }

    #[test]
    fn system_encoder_path_used_when_no_explicit() {
        let cfg = config_with_ffmpeg(None);
        let (path, method) = resolve_ffmpeg_candidate(&cfg, Some("/sys/ffmpeg")).unwrap();
        assert_eq!(path, PathBuf::from("/sys/ffmpeg"));
        assert!(method.contains("encoding configuration"));
    }

    #[test]
    fn empty_system_encoder_path_is_ignored() {
        // With no explicit path, no system path, and (in the test sandbox) no
        // ffmpeg on PATH, resolution should fail loudly.
        let cfg = config_with_ffmpeg(None);
        let result = resolve_ffmpeg_candidate(&cfg, Some(""));
        // Either PATH has ffmpeg (found) or it errors — but it must not pick "".
        if let Ok((path, _)) = result {
            assert_ne!(path, PathBuf::from(""));
        }
    }

    #[tokio::test]
    async fn validate_binary_rejects_nonexistent() {
        let err = validate_binary(Path::new("/nonexistent/ffmpeg-xyz"), "ffmpeg")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("failed to spawn"));
    }

    #[tokio::test]
    async fn validate_binary_rejects_non_ffmpeg_tool() {
        // `true` exits 0 but prints no ffmpeg banner.
        if let Some(true_bin) = which_on_path("true") {
            let err = validate_binary(&true_bin, "ffmpeg").await.unwrap_err();
            assert!(err.to_string().contains("did not start with"));
        }
    }

    /// An https collector gets an exporter. Without a TLS feature the exporter
    /// refused the endpoint, and the server ran with no traces.
    #[tokio::test]
    async fn https_otlp_endpoint_builds_an_exporter() {
        let export = otlp_export("https://127.0.0.1:4317".to_owned(), 1.0, None);
        assert!(
            export.provider.is_ok(),
            "an https endpoint must not disable traces: {:?}",
            export.provider.err()
        );
        let logs = CapturedLogs::default();
        let _guard = logs.install();
        export.log();
        let infos = logs.lines_at("INFO");
        assert_eq!(infos.len(), 1, "{}", logs.text());
        assert!(
            infos[0].contains("OTLP trace export enabled") && infos[0].contains("127.0.0.1:4317")
        );
    }

    /// The exporter trusts no root on its own, so a TLS endpoint gets the
    /// system's; a plain one gets no TLS config at all.
    #[test]
    fn a_tls_otlp_endpoint_gets_the_system_roots() {
        for endpoint in [
            "https://collector:4317",
            "HTTPS://collector:4317",
            "collector:4317",
        ] {
            let tls = otlp_tls_config(endpoint, None);
            let tls = tls.unwrap_or_else(|| panic!("{endpoint}: no TLS config"));
            assert!(
                format!("{tls:?}").contains("with_native_roots: true"),
                "{endpoint}: {tls:?}"
            );
        }
        assert!(otlp_tls_config("http://collector:4317", None).is_none());
        assert!(otlp_tls_config("collector:4317", Some("true")).is_none());
    }

    /// A failed exporter is reported, with the endpoint and the reason.
    #[tokio::test]
    async fn a_failed_otlp_exporter_is_logged() {
        let export = otlp_export("http://[::1".to_owned(), 1.0, None);
        assert!(export.provider.is_err());
        let logs = CapturedLogs::default();
        let _guard = logs.install();
        export.log();
        let warns = logs.lines_at("WARN");
        assert_eq!(warns.len(), 1, "{}", logs.text());
        assert!(warns[0].contains("OTLP exporter init failed") && warns[0].contains("[::1"));
    }

    #[tokio::test]
    async fn otlp_endpoint_is_logged_without_credentials() {
        for (endpoint, logged) in [
            ("https://collector:4317", "https://collector:4317"),
            (
                "https://id:token@collector:4317/v1",
                "https://collector:4317/v1",
            ),
            ("id:token@collector:4317", "collector:4317"),
            ("http://collector:4317/a@b", "http://collector:4317/a@b"),
            ("https://[::1]:4317", "https://[::1]:4317"),
            ("https://id:token@[::1]:4317", "https://[::1]:4317"),
            ("https://@collector:4317", "https://collector:4317"),
            ("id:token@collector:4317/p://q", "collector:4317/p://q"),
        ] {
            assert_eq!(endpoint_for_log(endpoint), logged, "{endpoint}");
        }
        // Both log paths: an export that builds, and one whose error text
        // echoes the endpoint (a bare host:port with the scheme prepended).
        for (endpoint, level, shown) in [
            (
                "https://id:token@127.0.0.1:4317",
                "INFO",
                "https://127.0.0.1:4317",
            ),
            ("http://id:token@[::1", "WARN", "http://[::1"),
            ("id:token@[::1", "WARN", "https://[::1"),
        ] {
            let export = otlp_export(endpoint.to_owned(), 1.0, None);
            let logs = CapturedLogs::default();
            let _guard = logs.install();
            export.log();
            let lines = logs.lines_at(level);
            assert_eq!(lines.len(), 1, "{endpoint}: {}", logs.text());
            assert!(lines[0].contains(shown), "{endpoint}: {}", lines[0]);
            assert!(
                !logs.text().contains("token"),
                "{endpoint}: {}",
                logs.text()
            );
        }
    }

    #[test]
    fn otlp_uses_tls_follows_the_exporters_scheme_rule() {
        for (endpoint, insecure, tls) in [
            ("https://collector:4317", None, true),
            ("https://collector:4317", Some("true"), true),
            ("HTTPS://collector:4317", None, true),
            ("http://collector:4317", None, false),
            ("collector:4317", None, true),
            ("collector:4317", Some("false"), true),
            ("collector:4317", Some("TRUE"), false),
            ("collector:4317/v1?a=b://c", Some("true"), false),
        ] {
            assert_eq!(
                otlp_uses_tls(endpoint, insecure),
                tls,
                "{endpoint} insecure={insecure:?}"
            );
        }
    }

    #[test]
    fn sample_ratio_parses_clamps_and_defaults() {
        assert!(
            (sample_ratio(None) - 0.25).abs() < f64::EPSILON,
            "unset → default"
        );
        assert!(
            (sample_ratio(Some("garbage")) - 0.25).abs() < f64::EPSILON,
            "junk → default"
        );
        assert!(
            (sample_ratio(Some("")) - 0.25).abs() < f64::EPSILON,
            "empty → default"
        );
        assert!(
            (sample_ratio(Some("nan")) - 0.25).abs() < f64::EPSILON,
            "nan → default"
        );
        assert!(
            (sample_ratio(Some(" 0.5 ")) - 0.5).abs() < f64::EPSILON,
            "trimmed + parsed"
        );
        assert!(
            (sample_ratio(Some("1.0")) - 1.0).abs() < f64::EPSILON,
            "in range"
        );
        assert!(
            sample_ratio(Some("-3")).abs() < f64::EPSILON,
            "negative clamps to 0"
        );
        assert!(
            (sample_ratio(Some("9")) - 1.0).abs() < f64::EPSILON,
            ">1 clamps to 1"
        );
    }

    #[test]
    fn json_stdout_line_carries_trace_id_for_in_span_events() {
        // The headline correlation requirement: with the OTel layer active and the
        // request span's trace_id recorded, every JSON log line emitted inside the
        // span must carry a 32-hex trace_id (what the Grafana Loki→Tempo derived
        // field keys on). Scoped subscriber + in-memory writer, never the global.
        use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
        use opentelemetry_sdk::trace::{InMemorySpanExporter, Sampler, SdkTracerProvider};
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        use tracing_subscriber::layer::SubscriberExt as _;

        let buf = CapturedLogs::default();
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .with_simple_exporter(InMemorySpanExporter::default())
            .build();
        let otel = tracing_opentelemetry::layer().with_tracer(provider.tracer("ferrofin"));
        let json = tracing_subscriber::fmt::layer()
            .json()
            .with_writer(buf.clone());
        let subscriber = tracing_subscriber::registry().with(json).with(otel);

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("http_request", trace_id = tracing::field::Empty);
            let _entered = span.enter();
            let span_ctx = span.context().span().span_context().clone();
            assert!(span_ctx.is_sampled(), "AlwaysOn → sampled");
            span.record("trace_id", span_ctx.trace_id().to_string());
            tracing::info!("inside the request");
        });

        let out = buf.text();
        let line = out
            .lines()
            .find(|l| l.contains("inside the request"))
            .expect("event line present in JSON output");
        let _: serde_json::Value =
            serde_json::from_str(line).expect("stdout line is valid single-line JSON");
        assert!(line.contains("trace_id"), "line carries the field: {line}");
        let has_32_hex = line
            .split(|c: char| !c.is_ascii_hexdigit())
            .any(|tok| tok.len() == 32 && tok.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(has_32_hex, "line carries a 32-hex trace id: {line}");
    }

    #[test]
    fn tracing_to_otel_bridge_exports_a_named_span() {
        // Proves the tracing→OTel version pairing actually bridges: compose the
        // OTel layer on a SCOPED subscriber (never the global set-once one), emit
        // an instrumented span, flush, and assert the in-memory exporter saw it.
        // This is the one runnable check that the feature works without a live
        // collector.
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
        use tracing_subscriber::layer::SubscriberExt as _;

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("ferrofin"));
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("bridge_probe");
            let _entered = span.enter();
        });
        provider.force_flush().unwrap();

        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1, "exactly one span exported");
        assert_eq!(spans[0].name, "bridge_probe");
    }

    #[test]
    fn init_tracing_creates_log_dir_and_is_idempotent() {
        // Point data_dir at a tempdir so init_tracing prepares `{data_dir}/log`
        // — the directory `GET /System/Logs` serves. Creating it is the
        // deterministic side effect (the global subscriber is set-once, so a
        // second call is swallowed and file writes can't be asserted through it).
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = config_with_ffmpeg(None);
        cfg.data_dir = tmp.path().to_path_buf();
        // Hold the returned WorkerGuard(s) — dropping early would tear down the
        // file writer's background thread. The second call is the idempotent no-op.
        let _guard = init_tracing(&cfg);
        let _guard2 = init_tracing(&cfg);
        assert!(tmp.path().join("log").is_dir(), "log directory created");
    }

    /// gl-847: the day's server log is named as Jellyfin's Serilog sink names
    /// it, `log_yyyyMMdd.log` by the local date, so `GET /System/Logs/Log`
    /// finds it under Jellyfin's name.
    #[test]
    fn init_tracing_names_the_log_file_as_jellyfin_does() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = config_with_ffmpeg(None);
        cfg.data_dir = tmp.path().to_path_buf();
        let before = chrono::Local::now().format("log_%Y%m%d.log").to_string();
        let _guard = init_tracing(&cfg);
        let after = chrono::Local::now().format("log_%Y%m%d.log").to_string();
        let names: Vec<String> = std::fs::read_dir(tmp.path().join("log"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.contains(&before) || names.contains(&after),
            "{names:?}"
        );
    }

    #[test]
    fn read_retention_days_defaults_missing_garbage_and_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("system.json");
        // Missing file → Jellyfin default 3.
        assert_eq!(read_retention_days(tmp.path()), 3);
        // Unparseable → default.
        std::fs::write(&sys, b"not json at all").unwrap();
        assert_eq!(read_retention_days(tmp.path()), 3);
        // Field absent → default.
        std::fs::write(&sys, br#"{"EnableMetrics":true}"#).unwrap();
        assert_eq!(read_retention_days(tmp.path()), 3);
    }

    #[test]
    fn read_retention_days_uses_present_value_including_zero_and_negative() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("system.json");
        std::fs::write(&sys, br#"{"LogFileRetentionDays":7}"#).unwrap();
        assert_eq!(read_retention_days(tmp.path()), 7, "positive used verbatim");
        std::fs::write(&sys, br#"{"LogFileRetentionDays":0}"#).unwrap();
        assert_eq!(read_retention_days(tmp.path()), 0, "0 used verbatim");
        std::fs::write(&sys, br#"{"LogFileRetentionDays":-1}"#).unwrap();
        assert_eq!(
            read_retention_days(tmp.path()),
            -1,
            "negative used verbatim"
        );
    }

    #[test]
    fn non_blocking_file_writer_flushes_buffered_lines_on_guard_drop() {
        // The Step-4 guarantee: a line logged through the non-blocking file writer
        // lands on disk once the WorkerGuard is dropped (dropping early loses it).
        use tracing_subscriber::layer::SubscriberExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let appender = crate::log_file::DailyLogFile::open(tmp.path(), 3).unwrap();
        let (writer, guard) = file_log_writer(appender);
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("flush_probe_line");
        });
        drop(guard); // flushes the background queue

        let contents: String = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
            .collect();
        assert!(
            contents.contains("flush_probe_line"),
            "buffered line flushed to file: {contents:?}"
        );
    }

    /// gl-1478: while the log disk stalls, the file log queues
    /// `FILE_LOG_QUEUE_LINES` lines and drops the next one instead of making
    /// the caller wait, as Jellyfin's `Async` file sink does.
    #[test]
    fn the_file_log_queue_drops_lines_past_its_limit_while_the_disk_stalls() {
        use std::io::Write as _;
        use std::sync::mpsc;

        /// A log file whose writes block until `release` is dropped.
        struct StalledDisk {
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }
        impl std::io::Write for StalledDisk {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let _ = self.entered.send(());
                let _ = self.release.recv();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let (mut writer, guard) = file_log_writer(StalledDisk {
            entered: entered_tx,
            release: release_rx,
        });
        let dropped = writer.error_counter();
        writer.write_all(b"first\n").unwrap();
        // The writer thread has taken `first` and is stuck writing it, so the
        // queue is empty.
        entered
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        for _ in 0..FILE_LOG_QUEUE_LINES {
            writer.write_all(b"queued\n").unwrap();
        }
        assert_eq!(dropped.dropped_lines(), 0, "the queue holds its limit");
        writer.write_all(b"overflow\n").unwrap();
        assert_eq!(
            dropped.dropped_lines(),
            1,
            "the line past the limit is dropped"
        );
        drop(release);
        drop(guard);
    }

    /// gl-154: the plain-text file sink `/System/Logs` serves keeps every event
    /// on lines of its own record, in both formats: a line break inside a
    /// logged value continues the record indented and never starts a forged
    /// one at the left margin.
    #[rstest::rstest]
    #[case::json_with_text_file(false)]
    #[case::text_tee(true)]
    fn the_text_file_sink_cannot_be_forged_by_a_logged_line_break(#[case] text_mode: bool) {
        use tracing_subscriber::layer::SubscriberExt as _;
        let file = CapturedLogs::default();
        let (writer, guard) = file_log_writer(file.clone());
        let layers = build_fmt_layers(text_mode, Some(writer));
        let subscriber = tracing_subscriber::registry().with(layers);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                device = %"phone\n2026-10-24T00:00:00.000000Z ERROR ferrofin: forged",
                "playback started"
            );
        });
        drop(guard); // flushes the background queue

        let text = file.text();
        let forged = text
            .lines()
            .find(|line| line.contains("forged"))
            .unwrap_or_else(|| panic!("logged: {text:?}"));
        assert!(
            forged.starts_with("    2026-10-24T00:00:00.000000Z ERROR"),
            "{text:?}"
        );
    }

    #[test]
    fn panic_hook_logs_the_panic() {
        // The hook must route panics through tracing (they otherwise bypass every
        // sink). catch_unwind still fires the hook on this thread, where the scoped
        // subscriber captures it.
        use tracing_subscriber::layer::SubscriberExt as _;
        let buf = CapturedLogs::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(buf.clone()),
        );
        install_panic_hook();
        tracing::subscriber::with_default(subscriber, || {
            let _ = std::panic::catch_unwind(|| panic!("kaboom"));
        });
        let out = buf.text();
        assert!(
            out.contains("panicked"),
            "hook emitted the error line: {out}"
        );
        assert!(out.contains("kaboom"), "panic message captured: {out}");
        // …and record where it happened for a scheduled task's result.
        let at = ferrofin_util::panic::take_location();
        assert!(
            at.as_deref().is_some_and(|at| at.starts_with(file!())),
            "{at:?}"
        );
    }

    #[tokio::test]
    async fn open_database_creates_data_dir_and_migrates() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("nested").join("data");
        let mut cfg = config_with_ffmpeg(None);
        cfg.data_dir = data_dir.clone();
        // The nested data dir does not exist yet; open_database must create it.
        assert!(!data_dir.exists());
        let _db = open_database(&cfg)
            .await
            .expect("database opens and migrates");
        assert!(data_dir.exists(), "data dir created");
        assert!(cfg.database_path().exists(), "sqlite file created");
    }

    /// With `postgres` the server looks there, and creates no SQLite file when it
    /// finds none.
    #[tokio::test]
    async fn open_database_does_not_fall_back_to_sqlite() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = config_with_ffmpeg(None);
        cfg.data_dir = tmp.path().to_owned();
        cfg.database.backend = DatabaseBackend::Postgres;
        cfg.database.host = Some("127.0.0.1".to_owned());
        cfg.database.port = Some(1); // nobody listens
        let error = open_database(&cfg).await.expect_err("no server");
        let message = format!("{error:#}");
        assert!(
            message.contains("cannot use the PostgreSQL database"),
            "{message}"
        );
        assert!(!cfg.database_path().exists());
        assert!(
            !crate::last_backend::marker(&cfg).exists(),
            "it did not run there"
        );
    }

    /// Writes an executable fake `ffmpeg`-family shell script at `dir/name` that
    /// prints a version banner keyed to `banner_tool` (`ffmpeg` / `ffprobe`) plus
    /// the library-version lines the pure validator cross-checks. Lets the
    /// discovery happy path run without a real ffmpeg install.
    #[cfg(unix)]
    fn write_fake_ffmpeg(dir: &Path, name: &str, banner_tool: &str) -> PathBuf {
        let path = dir.join(name);
        // First line satisfies our `<tool> version` prefix check; the `libav*`
        // lines satisfy `EncoderValidator`'s library-version cross-check for the
        // `ffprobe` banner (whose first line the `^ffmpeg version` regex skips).
        // The capability flags instead answer with tiny tables so each probe in
        // the startup round has something real to parse. Anything not matched
        // falls through to the version banner, which is what an ffmpeg without
        // that capability effectively produces for our purposes.
        let script = format!(
            "if [ \"$2\" = -filters ]; then cat <<'EOF'\nFilters:\n\
             \x20 T.. = Timeline support\n\
             \x20T.C scale             V->V       Scale the input video size.\n\
             \x20... tonemapx          V->V       HDR to SDR tonemapping (SIMD).\n\
             \x20... alphasrc          |->V       Provide an alpha channel source.\n\
             \x20..C overlay_cuda      VV->V      Overlay one video on top of another using CUDA.\n\
             EOF\nexit 0; fi\n\
             if [ \"$2\" = -encoders ]; then cat <<'EOF'\nEncoders:\n\
             \x20A..... = Audio\n\
             \x20------\n\
             \x20A....D aac                  AAC (Advanced Audio Coding)\n\
             \x20A....D libfdk_aac           Fraunhofer FDK AAC (codec aac)\n\
             \x20V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)\n\
             EOF\nexit 0; fi\n\
             if [ \"$2\" = -decoders ]; then cat <<'EOF'\nDecoders:\n\
             \x20V..... = Video\n\
             \x20------\n\
             \x20V....D h264_cuvid           Nvidia CUVID H264 decoder (codec h264)\n\
             EOF\nexit 0; fi\n\
             if [ \"$2\" = -hwaccels ]; then cat <<'EOF'\nHardware acceleration methods:\ncuda\nvaapi\n\
             EOF\nexit 0; fi\n\
             if [ \"$2\" = quiet ]; then\n\
             \x20 if [ \"$4\" = +low_priority ]; then exit 1; else exit 0; fi\n\
             fi\n\
             if [ \"$3\" = filter=overlay_cuda ]; then cat <<'EOF'\nFilter overlay_cuda\n\
             \x20 alpha_format <int> ..FV..... alpha format (default straight)\n\
             EOF\nexit 0; fi\n\
             if [ \"$3\" = bsf=hevc_metadata ]; then cat <<'EOF'\nBit stream filter hevc_metadata\n\
             \x20 remove_dovi <boolean> ....... Remove Dolby Vision metadata\n\
             EOF\nexit 0; fi\n\
             cat <<'EOF'\n{banner_tool} version 6.1.1 Copyright (c) 2000-2023\n\
             libavutil      58. 29.100\nlibavcodec     60. 31.102\nlibavformat    60. 16.100\n\
             libavdevice    60.  3.100\nlibavfilter     9. 12.100\nlibswscale      7.  5.100\n\
             libswresample   4. 12.100\nEOF\n"
        );
        crate::test_exec::stub_script(&path, &script);
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discover_ffmpeg_happy_path_with_fake_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        let ffmpeg = write_fake_ffmpeg(tmp.path(), "ffmpeg", "ffmpeg");
        // The derived ffprobe binary prints an ffprobe-keyed banner.
        let _ffprobe = write_fake_ffmpeg(tmp.path(), "ffprobe", "ffprobe");

        let mut cfg = config_with_ffmpeg(Some(ffmpeg.to_str().unwrap()));
        cfg.ffprobe_path = None; // force derivation from the ffmpeg basename
        let paths = discover_ffmpeg(&cfg, None)
            .await
            .expect("discovery succeeds");
        assert_eq!(paths.ffmpeg, ffmpeg);
        assert_eq!(paths.encoder_app_path_display.as_ref(), Some(&ffmpeg));
        assert_eq!(paths.ffprobe, tmp.path().join("ffprobe"));
        // Every leg of the capability round parsed the fake's tables.
        let caps = &paths.capabilities;
        assert!(paths.supports_filter("tonemapx"));
        assert!(paths.supports_filter("alphasrc"));
        // `scale` parses but is not on the allowlist, so it reads as absent —
        // the same intersection C# applies.
        assert!(!paths.supports_filter("scale"));
        assert!(!paths.supports_filter("tonemap_cuda"));
        assert!(paths.supports_encoder("libfdk_aac"));
        assert!(paths.supports_encoder("h264_nvenc"));
        assert!(!paths.supports_encoder("aac_at"));
        // Decoders come from `-decoders`, not `-encoders`: an encoder-only name
        // must not leak into the decoder list or the reverse.
        assert!(caps.supports_decoder("h264_cuvid"));
        assert!(!caps.supports_decoder("h264_nvenc"));
        assert!(!paths.supports_encoder("h264_cuvid"));
        assert!(caps.supports_hwaccel("cuda"));
        assert!(caps.supports_hwaccel("vaapi"));
        assert!(!caps.supports_hwaccel("qsv"));
        // The `-h filter=`/`-h bsf=` help pages resolved their options, and an
        // option whose page was never produced stays false.
        assert!(caps.supports_filter_with_option(FilterOption::OverlayCudaAlphaFormat));
        assert!(!caps.supports_filter_with_option(FilterOption::ScaleCudaFormat));
        assert!(caps.supports_bsf_with_option(BsfOption::HevcMetadataRemoveDovi));
        assert!(!caps.supports_bsf_with_option(BsfOption::HevcMetadataRemoveHdr10Plus));
        assert!(!caps.supports_bsf_with_option(BsfOption::DoviRpuStrip));
        // The version came off the same `-version` output that gated boot.
        assert_eq!(
            caps.ffmpeg_version(),
            Some(ferrofin_mediaencoding::encoder::FfmpegVersion::with_build(
                6, 1, 1
            ))
        );
        // `-hwaccel_flags +low_priority` is decided by exit status, not output.
        // The fake refuses exactly that flag and accepts anything else, so a
        // false reading here is the ONLY way to pass: an inverted status check,
        // a mistyped flag, or a probe that stopped running (and so fell through
        // to the version banner's exit 0) all report true and fail this.
        assert!(!caps.low_priority_hwaccel_flag());
        // `CheckSupportedProberOption("only_first_vframe")`, by exit status too:
        // the fake accepts it, so an unwired or inverted probe reads false.
        assert!(caps.prober_supports_first_video_frame());
        // Populated from the host rather than left at the "nothing probed"
        // default. Both Linux and macOS supply an OS version.
        assert_eq!(caps.platform(), Platform::current());
        assert_eq!(
            caps.os_version().is_some(),
            cfg!(any(target_os = "linux", target_os = "macos")),
            "the OS version is read on Linux and macOS"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovered_ffmpeg_display_survives_missing_or_failing_ffprobe() {
        for missing in [true, false] {
            let tmp = tempfile::tempdir().expect("owned binaries");
            let ffmpeg = write_fake_ffmpeg(tmp.path(), "ffmpeg", "ffmpeg");
            if !missing {
                // Validating this executable as ffprobe rejects its ffmpeg banner.
                write_fake_ffmpeg(tmp.path(), "ffprobe", "ffmpeg");
            }
            let mut cfg = config_with_ffmpeg(Some(ffmpeg.to_str().expect("path")));
            cfg.ffprobe_path = None;
            let error = discover_ffmpeg(&cfg, None)
                .await
                .expect_err("probe validation fails");
            assert_eq!(
                error
                    .downcast_ref::<ValidatedFfmpegPath>()
                    .map(|validated| &validated.path),
                Some(&ffmpeg)
            );
            assert!(
                format!("{error:#}").contains("ffprobe validation failed"),
                "{error:#}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_ffmpeg_never_attaches_a_display_even_when_ffprobe_also_fails() {
        let tmp = tempfile::tempdir().expect("owned binaries");
        let invalid_ffmpeg = write_fake_ffmpeg(tmp.path(), "ffmpeg", "ffprobe");
        let mut cfg = config_with_ffmpeg(Some(invalid_ffmpeg.to_str().expect("path")));
        cfg.ffprobe_path = None;
        let error = discover_ffmpeg(&cfg, None)
            .await
            .expect_err("ffmpeg validation fails first");
        assert!(error.downcast_ref::<ValidatedFfmpegPath>().is_none());
        assert!(
            format!("{error:#}").contains("ffmpeg validation failed"),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains("ffprobe validation failed"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discover_ffmpeg_uses_explicit_ffprobe_path() {
        let tmp = tempfile::tempdir().unwrap();
        let ffmpeg = write_fake_ffmpeg(tmp.path(), "ffmpeg", "ffmpeg");
        let ffprobe = write_fake_ffmpeg(tmp.path(), "custom-probe", "ffprobe");

        let mut cfg = config_with_ffmpeg(Some(ffmpeg.to_str().unwrap()));
        cfg.ffprobe_path = Some(ffprobe.clone());
        let paths = discover_ffmpeg(&cfg, None)
            .await
            .expect("discovery succeeds");
        assert_eq!(paths.ffprobe, ffprobe);
    }

    /// A fake ffmpeg that records its arguments and, like Jellyfin's build, prints
    /// the pause key's help only after reading `?` and then `q` on stdin.
    #[cfg(unix)]
    fn write_fake_pause_ffmpeg(dir: &Path, prints_help: bool) -> PathBuf {
        let path = dir.join("ffmpeg");
        let help = if prints_help {
            "p      pause transcoding"
        } else {
            "Press [q] to stop"
        };
        crate::test_exec::stub_script(
            &path,
            &format!(
                "echo \"$*\" > '{}/args'\nkeys=$(dd bs=1 count=2 2>/dev/null)\n\
                 if [ \"$keys\" = '?q' ]; then echo '{help}' >&2; fi\n",
                dir.display()
            ),
        );
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pause_probe_runs_upstreams_realtime_form_and_reads_the_help() {
        let tmp = tempfile::tempdir().unwrap();
        let ffmpeg = write_fake_pause_ffmpeg(tmp.path(), true);
        assert!(probe_runtime_pause(&ffmpeg).await);
        // EncoderValidator.CheckSupportedRuntimeKey at v12.2: real-time and 5 s at most,
        // so it cannot finish before ffmpeg first polls stdin; `q` stops it at once.
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("args"))
                .unwrap()
                .trim(),
            "-hide_banner -re -f lavfi -i nullsrc=s=1x1:r=1:d=5 -f null -"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pause_probe_is_false_without_the_exact_help_line() {
        let tmp = tempfile::tempdir().unwrap();
        let ffmpeg = write_fake_pause_ffmpeg(tmp.path(), false);
        assert!(!probe_runtime_pause(&ffmpeg).await);
        assert!(!probe_runtime_pause(&tmp.path().join("missing")).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probed_pause_keys_follow_upstreams_version_gate() {
        use ferrofin_mediaencoding::transcoding::throttler::{PauseKeySlot, PauseKeys};
        let with_dir = tempfile::tempdir().unwrap();
        let without_dir = tempfile::tempdir().unwrap();
        let with_key = write_fake_pause_ffmpeg(with_dir.path(), true);
        let without_key = write_fake_pause_ffmpeg(without_dir.path(), false);
        for (ffmpeg, version, expected) in [
            (
                &with_key,
                FfmpegVersion::new(8, 0),
                Some(PauseKeys::Patched),
            ),
            (
                &without_key,
                FfmpegVersion::new(6, 1),
                Some(PauseKeys::Legacy),
            ),
            (&without_key, FfmpegVersion::new(7, 0), None),
        ] {
            let slot = PauseKeySlot::default();
            probe_pause_keys(ffmpeg.clone(), Some(version), slot.clone()).await;
            assert_eq!(slot.get(), expected, "{version:?} via {ffmpeg:?}");
        }
    }

    #[test]
    fn resolve_ffmpeg_candidate_errors_when_nothing_found() {
        // No explicit path, no system path, and an empty `$PATH` for the lookup
        // (exercised via the pure `ferrofin_util::program_path::which_in`) → resolution must bail. Here
        // we assert the message shape when even `$PATH` yields nothing by way of
        // a config with no ffmpeg and no system path; if the host happens to have
        // ffmpeg installed this is a no-op, so we only assert the error text when
        // it does error.
        let cfg = config_with_ffmpeg(None);
        if let Err(e) = resolve_ffmpeg_candidate(&cfg, None) {
            assert!(e.to_string().contains("no ffmpeg found"));
        }
    }

    fn config_with_ffmpeg(ffmpeg: Option<&str>) -> Config {
        Config {
            ffmpeg_path: ffmpeg.map(PathBuf::from),
            ..Config::test_stub(Path::new("/tmp/ferrofin"))
        }
    }
}
