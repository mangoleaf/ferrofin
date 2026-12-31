//! Media-encoding composition — assembles the ffmpeg-backed transcode/HLS pair
//! and the attachment extractor that the composition root injects via
//! [`AppState::with_media_encoding`](ferrofin_api::AppState::with_media_encoding).
//!
//! Port of the Autofac registration of `ITranscodeManager` +
//! `IDynamicHlsPlaylistGenerator` (→ the HLS stream manager) and
//! `IAttachmentExtractor` in `Jellyfin.Server`'s `Startup`. Everything below the
//! [`StreamStatePlanner`](ferrofin_hls::StreamStatePlanner) seam
//! (`TokioSegmentTranscoder` → `TranscodeManagerImpl` → `HlsStreamManagerImpl`)
//! is already ported in `ferrofin-mediaencoding`/`ferrofin-hls`; this unit builds the
//! concrete [`FerrofinStreamStatePlanner`]
//! that feeds it and the two small server-local adapters the attachment extractor
//! needs (a [`MediaSourceResolver`] over the [`MediaSourceManager`] and a real
//! ffmpeg/filesystem [`AttachmentIo`]).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ferrofin_core::FerrofinServerApplicationPaths;
use ferrofin_db::Database;
use ferrofin_hls::{DynamicHlsPlaylistGenerator, EncodingOptionsProvider, HlsStreamManagerImpl};
use ferrofin_mediaencoding::attachments::{AttachmentIo, MediaSourceResolver};
use ferrofin_mediaencoding::encoder::media_encoder::InputAnalysis;
use ferrofin_mediaencoding::subtitles::{
    SubtitleEditParser, SubtitleEncoder as PureSubtitleEncoder, SubtitleEncoderImpl, SubtitleIo,
    subtitle_extraction_timeout,
};
use ferrofin_mediaencoding::transcoding::TranscodeLimits;
use ferrofin_mediaencoding::{
    AttachmentExtractorImpl, EncodingHelper, NoopSessionReporter, TokioSegmentTranscoder,
    TranscodeManagerImpl,
};
use ferrofin_model::configuration::EncodingOptions;
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities::Video3DFormat;
use ferrofin_model::entities_media::MediaStream;
use ferrofin_model::media_info::MediaProtocol;
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::filesystem::OpenedFile;
use ferrofin_traits::library::MediaSourceManager;
use ferrofin_traits::media_encoding::SubtitleEncoder;
use ferrofin_traits::media_encoding::{
    AttachmentExtractor, HlsStreamManager, MediaEncoder, MediaInfoRequest,
};
use ferrofin_traits::persistence::KeyframeRepository;
use ferrofin_traits::system::{PathManager, ServerApplicationPaths as _};
use ferrofin_util::http_client::HTTP_CLIENT_DEFAULT_TIMEOUT;
use ferrofin_util::source_url::{is_remote_url, redact_url, redact_urls_in};
use uuid::Uuid;

use crate::bootstrap::FfmpegPaths;
use crate::encoding_options::EncodingOptionsReader;
use crate::planner::FerrofinStreamStatePlanner;

/// How often the transcode idle reaper sweeps for consumerless jobs.
///
/// A job dies within (its ping timeout + one sweep); 10s adds at most a sixth
/// of the 60s HLS timeout as latency while keeping the scan negligible.
const IDLE_REAPER_SWEEP_SECS: u64 = 10;
/// The managers the media-encoding chain only decorates itself with: absent in
/// the unit tests that build the chain without a database behind it.
pub struct MediaEncodingExtras {
    /// Resolves item/series/library display names for the transcode logs.
    pub library: Option<Arc<dyn ferrofin_traits::library::LibraryManager>>,
    /// The configured libraries, which name the library an item's location
    /// belongs to in those logs.
    pub virtual_folders: Option<Arc<dyn ferrofin_traits::library::VirtualFolderManager>>,
    /// Supplies the item's trickplay tile resolutions for the master playlist.
    pub trickplay: Option<Arc<dyn ferrofin_traits::trickplay::TrickplayManager>>,
    /// Releases the live stream a killed job was reading.
    pub sessions: Option<Arc<dyn ferrofin_traits::session::SessionManager>>,
    /// Stores the keyframes remux playlists are cut on. Without it the
    /// playlist generator has no keyframe extractor, and every playlist uses
    /// equal-length segments.
    pub keyframes: Option<Arc<dyn KeyframeRepository>>,
    /// The caps on concurrent re-encoding jobs; see
    /// [`crate::config::Config::max_transcodes`].
    pub transcode_limits: TranscodeLimits,
    /// The `-analyzeduration` / `-probesize` transcode inputs read with; see
    /// [`crate::config::Config::ffmpeg_probe_size`].
    pub input_analysis: InputAnalysis,
    /// The VAAPI device probe the trickplay extractor shares, so a render node
    /// is probed once. Without it the planner builds its own.
    pub vaapi_prober: Option<Arc<crate::vaapi_probe::VaapiProber>>,
    /// The database whose `FerrofinTranscodeJobs` rows track transcode
    /// ownership on PostgreSQL; `None` on SQLite.
    pub cluster_db: Option<Database>,
}

/// The playlist generator's encoding options: the live configuration, as
/// upstream reads `GetEncodingOptions()` on every playlist request.
struct GeneratorEncodingOptions {
    config: Arc<dyn ServerConfigurationManager>,
    reader: EncodingOptionsReader,
}

#[async_trait]
impl EncodingOptionsProvider for GeneratorEncodingOptions {
    async fn get_encoding_options(&self) -> EncodingOptions {
        self.reader.read(self.config.as_ref()).await
    }
}

/// Port of `AddHlsPlaylistGenerator`: the HLS playlist generator over the live
/// encoding options and the cached ffprobe and Matroska keyframe extractors,
/// of which it keeps the metadata-based (Matroska) one. Without a keyframe
/// repository it has no extractor.
fn playlist_generator(
    config: &Arc<dyn ServerConfigurationManager>,
    encoder: &Arc<dyn MediaEncoder>,
    keyframes: Option<Arc<dyn KeyframeRepository>>,
) -> Arc<DynamicHlsPlaylistGenerator<GeneratorEncodingOptions>> {
    let extractors = keyframes.map_or_default(|repository| {
        ferrofin_core::keyframe_extractors::keyframe_extractors(repository, Arc::clone(encoder))
    });
    Arc::new(DynamicHlsPlaylistGenerator::new(
        GeneratorEncodingOptions {
            config: Arc::clone(config),
            reader: EncodingOptionsReader::new("playlist generator"),
        },
        extractors,
    ))
}

/// The one thing job teardown needs from the session layer: release a live
/// stream no session still wants (`ISessionManager.CloseLiveStreamIfNeededAsync`).
#[async_trait]
trait LiveStreamReleaser: Send + Sync {
    /// Releases `session_id`'s hold on `live_stream_id`, closing the stream
    /// once no session holds it, or at once when no session registered it.
    async fn release(&self, live_stream_id: &str, session_id: &str) -> Result<(), ServiceError>;

    /// Publishes a starting job's details against `device_id`.
    async fn publish_transcoding_info(
        &self,
        device_id: &str,
        info: &ferrofin_model::session::TranscodingInfo,
    ) -> Result<(), ServiceError>;

    /// Withdraws what [`Self::publish_transcoding_info`] published for
    /// `device_id` (`ISessionManager.ClearTranscodingInfo`).
    async fn clear_transcoding_info(&self, device_id: &str) -> Result<(), ServiceError>;
}

#[async_trait]
impl LiveStreamReleaser for Arc<dyn ferrofin_traits::session::SessionManager> {
    async fn publish_transcoding_info(
        &self,
        device_id: &str,
        info: &ferrofin_model::session::TranscodingInfo,
    ) -> Result<(), ServiceError> {
        self.report_transcoding_info(device_id, info).await
    }

    async fn clear_transcoding_info(&self, device_id: &str) -> Result<(), ServiceError> {
        ferrofin_traits::session::SessionManager::clear_transcoding_info(self.as_ref(), device_id)
            .await
    }

    async fn release(&self, live_stream_id: &str, session_id: &str) -> Result<(), ServiceError> {
        self.close_live_stream_if_needed(live_stream_id, session_id)
            .await
    }
}

/// The [`SessionReporter`] the server runs with: on teardown it releases the
/// live stream the job was reading.
///
/// Port of `TranscodeManager`'s
/// `CloseLiveStreamIfNeededAsync(job.LiveStreamId, job.PlaySessionId)`. Without
/// it a client that disappears without a `PlaybackStopped` — a killed browser
/// tab, a cast receiver that drops off the network — leaves its tuner open
/// until the process exits, and the next tune fails on a busy tuner.
///
/// `report_started` publishes what the job is — codecs, container, size,
/// accelerator — the moment it spawns, which is what puts a transcode on the
/// dashboard at all. The runtime calls it again with framerate, completion and
/// bitrate from changed stderr statistics; `report_progress` remains the
/// separate diagnostics hook and is not required by this adapter.
struct LiveStreamReleasingReporter<R: LiveStreamReleaser> {
    releaser: R,
}

#[async_trait]
impl<R: LiveStreamReleaser> ferrofin_mediaencoding::SessionReporter
    for LiveStreamReleasingReporter<R>
{
    async fn report_progress(
        &self,
        _job: &ferrofin_traits::media_encoding::TranscodingJobHandle,
        _progress: ferrofin_traits::media_encoding::TranscodingProgress,
    ) {
    }

    async fn report_started(
        &self,
        job: &ferrofin_traits::media_encoding::TranscodingJobHandle,
        info: ferrofin_model::session::TranscodingInfo,
    ) {
        let Some(device_id) = job.device_id.as_deref().filter(|d| !d.is_empty()) else {
            return;
        };
        if let Err(error) = self
            .releaser
            .publish_transcoding_info(device_id, &info)
            .await
        {
            // Best effort: a dashboard panel is not worth failing a transcode.
            tracing::warn!(%device_id, %error, "reporting the transcode to the session failed");
        }
    }

    /// `OnTranscodeFailedToStart`: `if (!string.IsNullOrWhiteSpace(
    /// state.Request.DeviceId)) ClearTranscodingInfo(state.Request.DeviceId)`.
    async fn on_job_failed_to_start(
        &self,
        job: &ferrofin_traits::media_encoding::TranscodingJobHandle,
    ) {
        let Some(device_id) = job.device_id.as_deref().filter(|d| !d.trim().is_empty()) else {
            return;
        };
        if let Err(error) = self.releaser.clear_transcoding_info(device_id).await {
            // Best effort, as publishing it was: the transcode already failed.
            tracing::warn!(%device_id, %error, "clearing the failed transcode from the session failed");
        }
    }

    async fn on_job_killed(
        &self,
        job: &ferrofin_traits::media_encoding::TranscodingJobHandle,
        _delete_files: bool,
        close_live_stream: bool,
    ) {
        if !close_live_stream {
            return;
        }
        // `!string.IsNullOrWhiteSpace(job.LiveStreamId)`; the session id upstream
        // passes is the play-session id the job was registered under.
        let Some(live_stream_id) = job
            .live_stream_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let session = job.play_session_id.as_deref().unwrap_or_default();
        if let Err(error) = self.releaser.release(live_stream_id, session).await {
            // Best effort, exactly as upstream's fire-and-forget teardown: a
            // failure here must not stop the rest of the kill path.
            tracing::warn!(%live_stream_id, %error, "releasing the job's live stream failed");
        }
    }
}

/// Starts the pause-key probe in the background, publishing into `slot`.
///
/// The probe is a real-time ffmpeg job, so it must not delay boot; a transcode
/// that starts before it finishes picks the keys up on a later throttle tick.
/// Nothing runs for the placeholder a failed discovery leaves (its capabilities
/// are not [`validated`](ferrofin_mediaencoding::FfmpegCapabilities::validated)):
/// that is a binary the server just declared unavailable.
fn spawn_pause_key_probe(
    handle: &tokio::runtime::Handle,
    ffmpeg: &FfmpegPaths,
    slot: ferrofin_mediaencoding::transcoding::throttler::PauseKeySlot,
) {
    if !ffmpeg.capabilities.validated() {
        return;
    }
    handle.spawn(tracing::Instrument::instrument(
        crate::bootstrap::probe_pause_keys(
            ffmpeg.ffmpeg.clone(),
            ffmpeg.capabilities.ffmpeg_version(),
            slot,
        ),
        tracing::info_span!(
            "ffmpeg_pause_probe",
            task = "ffmpeg_pause_probe",
            trigger = "startup"
        ),
    ));
}

/// Spawns the periodic fence-aware transcode sweep on PostgreSQL, threading
/// the configured segment retention into the sweep (design 8.5).
fn spawn_transcode_sweep(
    handle: &tokio::runtime::Handle,
    db: Database,
    root: std::path::PathBuf,
    config: Arc<dyn ServerConfigurationManager>,
) {
    handle.spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let retention = sweep_retention(&config).await;
            match ferrofin_core::ha_transcodes::sweep_transcodes_with_retention(
                &db, &root, retention,
            )
            .await
            {
                Ok(Some(swept)) => tracing::debug!(
                    generations_pruned = swept.generations_pruned,
                    segments_pruned = swept.segments_pruned,
                    outputs_reaped = swept.outputs_reaped,
                    rows_deleted = swept.rows_deleted,
                    temp_files_removed = swept.temp_files_removed,
                    "swept expired transcode generations"
                ),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "transcode generation sweep failed; nothing deleted");
                }
            }
        }
    });
}

/// The configured client segment window plus a margin, and terminal retention
/// at least 24 h or the segment window when longer.
async fn sweep_retention(
    config: &Arc<dyn ServerConfigurationManager>,
) -> ferrofin_core::ha_transcodes::SweepRetention {
    let options = config.get_encoding_options().await.unwrap_or_default();
    let keep_ms = i64::from(options.segment_keep_seconds.max(20)) * 1000
        + ferrofin_core::ha_transcodes::SEGMENT_RETENTION_MARGIN_MS;
    ferrofin_core::ha_transcodes::SweepRetention {
        terminal_ms: ferrofin_core::ha_transcodes::GENERATION_RETENTION_MS.max(keep_ms),
        segment_ms: keep_ms,
        deletion_enabled: options.enable_segment_deletion,
    }
}

/// Builds the concrete media-encoding pair injected via
/// [`AppState::with_media_encoding`](ferrofin_api::AppState::with_media_encoding).
///
/// Returns `(hls, attachments)`:
/// - `hls` — the [`HlsStreamManagerImpl`] wiring the
///   [`FerrofinStreamStatePlanner`] →
///   [`TokioSegmentTranscoder`] → [`TranscodeManagerImpl`] →
///   [`DynamicHlsPlaylistGenerator`] chain (the real transcode runtime, not the
///   `DisabledHlsStreamManager` stub);
/// - `attachments` — the [`AttachmentExtractorImpl`] over the real ffmpeg/
///   filesystem [`AttachmentIo`] and a [`MediaSourceResolver`] adapting the
///   [`MediaSourceManager`] (not the `DisabledAttachmentExtractor` stub).
///
/// The `NoopSessionReporter` stands in only when no session manager was
/// injected. With one, `LiveStreamReleasingReporter` publishes a starting
/// job to the session layer and releases its live stream on teardown;
/// killed-job partial-file cleanup is the manager's `FsFileCleaner`.
///
/// `ffmpeg` carries the startup capability probes, which the planner reads for
/// every encoding decision: the `-filters` list gates the jellyfin-ffmpeg-only
/// `tonemapx` software tonemap (the planner falls back to the vanilla zscale
/// chain without it), the `-encoders` list lets the audio path prefer
/// `aac_at`/`libfdk_aac` over native `aac`, and the hardware lists and version
/// gates drive the whole hardware-acceleration matrix.
#[must_use]
#[allow(clippy::too_many_lines)] // one ordered composition root wiring
pub fn build_media_encoding(
    media_sources: Arc<dyn MediaSourceManager>,
    encoder: Arc<dyn MediaEncoder>,
    config: Arc<dyn ServerConfigurationManager>,
    paths: Arc<FerrofinServerApplicationPaths>,
    path_manager: Arc<dyn PathManager>,
    ffmpeg: &FfmpegPaths,
    extras: MediaEncodingExtras,
) -> (
    Arc<dyn HlsStreamManager>,
    Arc<dyn AttachmentExtractor>,
    Arc<dyn SubtitleEncoder>,
) {
    let library = extras.library;
    let generator = playlist_generator(&config, &encoder, extras.keyframes);
    // ---- subtitle encoder (real ffmpeg extraction + charset/format conv) ---
    // Built first: the planner also consumes it, resolving a burned text
    // subtitle to its cached extracted file so the `subtitles` filter doesn't
    // re-demux the whole source on every ffmpeg start.
    let sub_resolver = Arc::new(MediaSourceManagerResolver {
        media_sources: Arc::clone(&media_sources),
    });
    let sub_io = FfmpegSubtitleIo {
        path_manager: Arc::clone(&path_manager),
        ffmpeg_path: encoder.encoder_path(),
        config: Arc::clone(&config),
        encoding_reader: EncodingOptionsReader::new("subtitle extraction"),
    };
    let pure_encoder = Arc::new(PureSubtitleEncoder::new(SubtitleEditParser::new(), sub_io));
    let subtitles: Arc<dyn SubtitleEncoder> =
        Arc::new(SubtitleEncoderImpl::new(pure_encoder, sub_resolver));

    // ---- attachment extractor (real ffmpeg + filesystem) ------------------
    // Built before the planner, which extracts a file's fonts before a
    // subtitle burn-in that may need them (`TranscodeManager.StartFfMpeg`).
    let resolver = Arc::new(MediaSourceManagerResolver {
        media_sources: Arc::clone(&media_sources),
    });
    let io = Arc::new(FfmpegAttachmentIo {
        path_manager: Arc::clone(&path_manager),
    });
    // `AttachmentExtractorImpl<E, …>` holds an `Arc<E>` with `E: Sized`, so the
    // trait-object encoder is wrapped in the sized [`DynMediaEncoder`] newtype.
    let attachments: Arc<dyn AttachmentExtractor> = Arc::new(AttachmentExtractorImpl::new(
        Arc::new(DynMediaEncoder(Arc::clone(&encoder))),
        resolver,
        io,
    ));

    // ---- HLS transcode chain (below the planner seam) ---------------------
    let ffmpeg_path = encoder.encoder_path();
    let planner = FerrofinStreamStatePlanner::new(
        media_sources,
        encoder,
        EncodingHelper::new(ffmpeg.capabilities.clone()),
        Arc::clone(&config),
        Arc::clone(&paths),
        Arc::clone(&subtitles),
    )
    .with_attachments(Arc::clone(&attachments), path_manager)
    .with_input_analysis(extras.input_analysis);
    let planner = match library {
        Some(library) => planner.with_library(library),
        None => planner,
    };
    let planner = match extras.virtual_folders.clone() {
        Some(folders) => planner.with_virtual_folders(folders),
        None => planner,
    };
    let planner = match extras.vaapi_prober {
        Some(prober) => planner.with_vaapi_prober(prober),
        None => planner,
    };
    let transcoder = TokioSegmentTranscoder::new();
    // A live transcode holds a tuner: the reporter releases it when the job dies.
    let reporter: Arc<dyn ferrofin_mediaencoding::SessionReporter> = match extras.sessions {
        Some(sessions) => Arc::new(LiveStreamReleasingReporter { releaser: sessions }),
        None => Arc::new(NoopSessionReporter),
    };
    // `TranscodeManager`'s constructor clears the transcode cache before any
    // job can start (`DeleteEncodedMediaCache`, `TranscodeManager.cs:94`).
    // That is the single-process behaviour only: on shared PostgreSQL / cluster
    // ownership the transcode root is an RWX volume another pod's live
    // generation may be writing to. Its cleanup is the DB-fenced, lease-held
    // sweep (`ha_transcodes`), which prunes only owned/sealed/terminal/tmp/
    // orphan entries.
    let sweep_config = Arc::clone(&config);
    let mut manager = TranscodeManagerImpl::new(reporter)
        .with_encoding_configuration(config)
        .with_transcode_limits(extras.transcode_limits);
    let sweep_db = extras.cluster_db.clone();
    if extras.cluster_db.is_some() {
        tracing::info!(
            "shared transcode volume: keeping existing generations; the fenced sweep prunes them"
        );
    } else {
        let cleared =
            ferrofin_core::scheduled_tasks::maintenance::delete_encoded_media_cache(&*paths);
        if cleared > 0 {
            tracing::info!(deleted = cleared, "cleared the transcode cache");
        }
    }
    if let Some(db) = extras.cluster_db {
        manager = manager.with_transcode_ownership(Arc::new(
            ferrofin_mediaencoding::transcoding::ownership::TranscodeOwnership::new(
                db,
                ferrofin_core::ha_leases::instance_id(),
            ),
        ));
    }
    let manager = Arc::new(manager);
    // The idle reaper kills any transcode whose consumers vanished without a
    // stop report (a disconnected cast receiver, a killed browser tab): no
    // active segment request and no session ping within the job's ping timeout
    // → the job dies and its partial files are cleaned up. Spawned only when a
    // runtime exists so the sync composition unit test can still call this.
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        spawn_pause_key_probe(&handle, ffmpeg, manager.pause_key_slot());
        handle.spawn(TranscodeManagerImpl::run_transcode_controls(
            Arc::downgrade(&manager),
        ));
        handle.spawn(TranscodeManagerImpl::run_idle_reaper(
            Arc::downgrade(&manager),
            std::time::Duration::from_secs(IDLE_REAPER_SWEEP_SECS),
        ));
        if let Some(db) = sweep_db {
            let root = std::path::PathBuf::from(paths.transcode_path());
            spawn_transcode_sweep(&handle, db, root, sweep_config);
        }
    }
    let has_transcode_ownership = manager.has_transcode_ownership();
    // A request naming a running job's play session reads that job's source.
    let jobs: Arc<dyn ferrofin_traits::media_encoding::TranscodeManager> = manager.clone();
    let mut hls_impl = HlsStreamManagerImpl::new(
        planner.with_jobs(jobs),
        transcoder,
        manager,
        generator,
        paths as Arc<dyn ferrofin_traits::system::ServerApplicationPaths>,
        ffmpeg_path,
    );
    // Without this the master playlist lists no `#EXT-X-IMAGE-STREAM-INF`, so a
    // client sees no trickplay tiles however many the library holds.
    if let Some(trickplay) = extras.trickplay {
        hls_impl = hls_impl.with_trickplay(trickplay);
    }
    let hls_impl = Arc::new(hls_impl);
    if has_transcode_ownership && let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(HlsStreamManagerImpl::run_assignment_worker(Arc::downgrade(
            &hls_impl,
        )));
    }
    let hls: Arc<dyn HlsStreamManager> = hls_impl;

    (hls, attachments, subtitles)
}

/// `GET url`, its body or what went wrong, which names only the URL's host.
///
/// The body is read under `image_download_max_mb`, as a provider's is: the
/// host is someone else's, and a compressed body is decoded, so a few KB
/// could otherwise expand without bound (gl-1708). Upstream reads it whole.
/// The response headers must come within `headers_timeout`, as
/// `HttpClient.Timeout` bounds upstream's `GetStreamAsync`; the body has no
/// time limit there either.
async fn http_get_bytes(url: &str, headers_timeout: Duration) -> Result<Vec<u8>, String> {
    use ferrofin_providers::rate_limit::{BodyError, read_capped, request_limits};
    // One client, so the reads share a connection pool; `reqwest::get` builds one per call.
    // `NamedClient.Default`'s defaults, as upstream reads through it.
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let source = ferrofin_util::source_url::redact_url(url);
    let client = CLIENT.get_or_init(|| {
        ferrofin_util::http_client::builder(ferrofin_health::USER_AGENT)
            .build()
            .unwrap_or_default()
    });
    let request = client.get(url).send();
    let resp = tokio::time::timeout(headers_timeout, request)
        .await
        .map_err(|_| format!("GET {source}: no response headers within {headers_timeout:?}"))?
        .map_err(|e| format!("GET {source}: {}", e.without_url()))?;
    if !resp.status().is_success() {
        return Err(format!("GET {source}: HTTP {}", resp.status()));
    }
    read_capped(resp).await.map_err(|error| match error {
        BodyError::TooLarge => format!(
            "GET {source}: the subtitle is over image_download_max_mb ({} MiB); not read",
            request_limits().download_max_bytes / (1024 * 1024)
        ),
        BodyError::Read(e) => format!("GET {source} body: {e}"),
        BodyError::Decode(e) => format!("GET {source} body: {e}"),
    })
}

/// The real ffmpeg + filesystem [`SubtitleIo`] for the subtitle encoder.
///
/// Mirrors [`FfmpegAttachmentIo`]: cache paths come from the [`PathManager`],
/// file/HTTP reads use `tokio::fs`/`reqwest`, and extraction runs the injected
/// ffmpeg binary through `tokio::process`, bounded by the persisted
/// `SubtitleExtractionTimeoutMinutes` read from `config` on every run, and
/// hands back the end of what ffmpeg wrote to stderr.
struct FfmpegSubtitleIo {
    path_manager: Arc<dyn PathManager>,
    ffmpeg_path: String,
    config: Arc<dyn ServerConfigurationManager>,
    /// Reads `encoding.json` on each extraction and reports a broken file once.
    encoding_reader: EncodingOptionsReader,
}

#[async_trait]
impl SubtitleIo for FfmpegSubtitleIo {
    async fn read_file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        tokio::fs::read(path).await
    }

    async fn http_get(&self, url: &str) -> Result<Vec<u8>, String> {
        http_get_bytes(url, HTTP_CLIENT_DEFAULT_TIMEOUT).await
    }

    fn path_protocol(&self, path: &str) -> MediaProtocol {
        ferrofin_model::media_info::path_protocol(path)
    }

    fn subtitle_cache_path(
        &self,
        media_source_id: &str,
        subtitle_stream_index: i32,
        output_extension: &str,
    ) -> Option<String> {
        self.path_manager
            .subtitle_path(media_source_id, subtitle_stream_index, output_extension)
    }

    async fn extract(&self, args: &str, output_paths: &[String]) -> Result<String, String> {
        // ffmpeg won't create missing output directories; the per-source subtitle
        // cache folder may not exist yet on first extraction, so ensure each
        // output's parent exists (C# creates it before spawning ffmpeg).
        for path in output_paths {
            if let Some(parent) = std::path::Path::new(path).parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
        }
        // `RunSubtitleExtractionProcess` reads the timeout on every run.
        let minutes = self
            .encoding_reader
            .read(self.config.as_ref())
            .await
            .subtitle_extraction_timeout_minutes;
        let Some(timeout) = subtitle_extraction_timeout(minutes) else {
            return Err(format!(
                "invalid SubtitleExtractionTimeoutMinutes {minutes}: negative or longer than \
                 the longest supported wait"
            ));
        };
        let parts = ferrofin_mediaencoding::encoder::split_args(args)?;
        // Upstream's `-nostdin`, and stderr drained while ffmpeg runs, so a full
        // pipe cannot stall it (jellyfin#17297); what it wrote explains a failure.
        let mut child = tokio::process::Command::new(&self.ffmpeg_path)
            .arg("-nostdin")
            .args(&parts)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("spawn ffmpeg {}: {e}", self.ffmpeg_path))?;
        let stderr = child.stderr.take();
        // From here until ffmpeg exits on its own, any way out — the timeout
        // below, or the request future being dropped (a client disconnecting
        // mid-seek) — kills ffmpeg and deletes its outputs.
        let mut running = RunningExtraction {
            child,
            output_paths,
            finished: false,
        };
        let mut tail = Vec::new();
        let waited = tokio::time::timeout(timeout, async {
            tokio::join!(running.child.wait(), read_stderr_tail(stderr, &mut tail)).0
        })
        .await;
        let stderr = stderr_text(&tail, &parts);
        let failed = |message: String| {
            if stderr.is_empty() {
                message
            } else {
                format!("{message}: {stderr}")
            }
        };
        let Ok(waited) = waited else {
            tracing::warn!(
                timeout_minutes = minutes,
                "ffmpeg subtitle extraction timed out; killing it and deleting its outputs"
            );
            return Err(failed(format!(
                "ffmpeg subtitle extraction timed out after {minutes} minute(s)"
            )));
        };
        let status = waited.map_err(|e| format!("wait for ffmpeg {}: {e}", self.ffmpeg_path))?;
        running.finished = true;
        if !status.success() {
            return Err(failed(format!(
                "ffmpeg subtitle extraction exited with {}",
                status.code().unwrap_or(-1)
            )));
        }
        // The encoder checks each output: one that is missing fails that track alone.
        Ok(stderr)
    }
}

/// How much of ffmpeg's stderr an extraction keeps: its end, where ffmpeg names
/// the cause after the banner and stream list it starts with. Upstream keeps
/// all of it; this is the transcode manager's stderr window
/// (`STDERR_TAIL_BYTES`), and a candidate setting.
const EXTRACTION_STDERR_BYTES: usize = 16 * 1024;

/// Reads ffmpeg's stderr `pipe` to its end into `tail`, keeping its last
/// [`EXTRACTION_STDERR_BYTES`].
async fn read_stderr_tail(pipe: Option<tokio::process::ChildStderr>, tail: &mut Vec<u8>) {
    use tokio::io::AsyncReadExt as _;

    let Some(mut pipe) = pipe else {
        return;
    };
    let mut chunk = [0; 4096];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) => return,
            Ok(read) => {
                tail.extend_from_slice(&chunk[..read]);
                tail.drain(..tail.len().saturating_sub(EXTRACTION_STDERR_BYTES));
            }
            Err(error) => {
                tracing::debug!(%error, "reading ffmpeg's stderr failed; keeping what was read");
                return;
            }
        }
    }
}

/// ffmpeg's stderr `tail` as an error or a log line may quote it.
///
/// A full window may open mid-line, even mid-URL, so its text up to the first
/// line break goes, or up to the first space when nothing follows that break.
/// A line ffmpeg rewrote with `\r` (its progress statistics) shows its last
/// state, as a terminal would, and blank lines go. Each URL (a `.strm` source's
/// can carry an account) is cut to its scheme and host (`LOGGING.md`, rule 5):
/// first each remote URL among ffmpeg's `arguments`, which ffmpeg prints
/// unquoted where a space in it would end the URL [`redact_urls_in`] finds,
/// then any other, line by line as [`redact_urls_in`] reads stderr.
fn stderr_text(tail: &[u8], arguments: &[String]) -> String {
    let text = String::from_utf8_lossy(tail);
    let mut text = text.as_ref();
    if tail.len() >= EXTRACTION_STDERR_BYTES {
        let start = text
            .find(['\n', '\r'])
            .map(|at| at + 1)
            .filter(|&at| !text[at..].trim().is_empty())
            .or_else(|| {
                text.find(|c: char| c.is_ascii_whitespace())
                    .map(|at| at + 1)
            })
            .unwrap_or(text.len());
        text = &text[start..];
    }
    let lines: Vec<_> = text
        .lines()
        .filter_map(|line| line.rsplit('\r').find(|state| !state.trim().is_empty()))
        .map(|line| {
            let mut line = line.trim_end().to_owned();
            for url in arguments.iter().filter(|argument| is_remote_url(argument)) {
                line = line.replace(url.as_str(), &redact_url(url));
            }
            redact_urls_in(&line).into_owned()
        })
        .collect();
    lines.join("\n")
}

/// A subtitle or attachment extraction ffmpeg that has not exited on its own
/// yet.
///
/// Port of upstream's cancellation path: the request's cancellation token (and,
/// for a subtitle, the timeout linked to it) kills the process (`Kill(true)`,
/// exit code `-1`) and deletes every output it was writing
/// (`ExtractSubtitlesForFile`, `AttachmentExtractor`'s failure path). Here both
/// cases are a drop before `finished` is set — the timeout returns early, and a
/// cancelled request drops the future awaiting it. An attachment extraction
/// runs on a task its request only awaits (upstream's token there is one
/// nothing cancels), so for it only the host's teardown does (a shutdown or a
/// restart, `AttachmentExtractor::shutdown`). Without the deletion, a file
/// cut off mid-write would stay in the cache and be served on every later
/// request, because extraction skips any output that already exists.
struct RunningExtraction<'a> {
    child: tokio::process::Child,
    output_paths: &'a [String],
    finished: bool,
}

impl Drop for RunningExtraction<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // Kill first, so ffmpeg can't keep writing once its outputs are gone.
        if let Err(error) = self.child.start_kill() {
            tracing::debug!(%error, "the interrupted ffmpeg extraction had already exited");
        }
        for path in self.output_paths {
            match std::fs::remove_file(path) {
                Ok(()) => tracing::debug!(path, "deleted an interrupted extraction output"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::error!(%error, path, "deleting an interrupted ffmpeg extraction's output failed");
                }
            }
        }
    }
}

/// A `Sized` newtype wrapping an `Arc<dyn MediaEncoder>`, delegating every
/// method to the inner trait object.
///
/// [`AttachmentExtractorImpl`] is generic over a `Sized` `E: MediaEncoder`
/// (it stores an `Arc<E>`), so the composition root — which only has the
/// erased `Arc<dyn MediaEncoder>` — wraps it here to satisfy the bound without
/// re-plumbing the extractor to take a trait object.
struct DynMediaEncoder(Arc<dyn MediaEncoder>);

#[async_trait]
impl MediaEncoder for DynMediaEncoder {
    fn encoder_path(&self) -> String {
        self.0.encoder_path()
    }
    fn probe_path(&self) -> String {
        self.0.probe_path()
    }
    async fn set_ffmpeg_path(&self) -> Result<bool, ServiceError> {
        self.0.set_ffmpeg_path().await
    }
    async fn get_media_info(
        &self,
        request: &MediaInfoRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        self.0.get_media_info(request).await
    }
    async fn extract_audio_image(
        &self,
        path: &str,
        image_stream_index: Option<i32>,
    ) -> Result<String, ServiceError> {
        self.0.extract_audio_image(path, image_stream_index).await
    }
    async fn extract_video_image(
        &self,
        input_file: &str,
        container: &str,
        media_source: &MediaSourceInfo,
        video_stream: &MediaStream,
        threed_format: Option<Video3DFormat>,
        offset_ticks: Option<i64>,
    ) -> Result<String, ServiceError> {
        self.0
            .extract_video_image(
                input_file,
                container,
                media_source,
                video_stream,
                threed_format,
                offset_ticks,
            )
            .await
    }
    fn get_input_argument(&self, input_file: &str, media_source: &MediaSourceInfo) -> String {
        self.0.get_input_argument(input_file, media_source)
    }
    fn get_time_parameter(&self, ticks: i64) -> String {
        self.0.get_time_parameter(ticks)
    }
    async fn convert_image(&self, input_path: &str, output_path: &str) -> Result<(), ServiceError> {
        self.0.convert_image(input_path, output_path).await
    }
}

/// Adapts the [`MediaSourceManager`] to the [`MediaSourceResolver`] seam of the
/// subtitle encoder and the attachment extractor.
///
/// Port of the `GetPlaybackMediaSources(item, null, true, false)` call inside
/// `SubtitleEncoder.GetSubtitles` and `AttachmentExtractor.GetAttachment`, so
/// the subtitle and attachment routes only: a `.strm` item, or one whose first
/// source lacks its main stream, is refreshed with the remote probe before its
/// sources are read. The transcode planner never comes here: it hands the
/// encoder and the extractor the source it holds, as `EncodingHelper` and
/// `TranscodeManager` do. Each source carries its own attachment rows, so a
/// merged alternate version resolves to ITS attachments.
struct MediaSourceManagerResolver {
    media_sources: Arc<dyn MediaSourceManager>,
}

#[async_trait]
impl MediaSourceResolver for MediaSourceManagerResolver {
    async fn resolve(
        &self,
        item_id: Uuid,
        media_source_id: &str,
    ) -> Result<Option<MediaSourceInfo>, ServiceError> {
        // The nil id is upstream's `null` user.
        let sources = self
            .media_sources
            .get_playback_media_sources(item_id, Uuid::nil(), true, false)
            .await?;
        Ok(sources.into_iter().find(|s| s.id_matches(media_source_id)))
    }
}

/// The real ffmpeg + filesystem [`AttachmentIo`] for the attachment extractor.
///
/// Port of the `Process`/`File`/`Directory` calls in the C# extractor: the cache
/// folder/file paths come from the injected [`PathManager`]
/// (`IPathManager.GetAttachmentFolderPath`/`GetAttachmentPath`), the file checks/
/// opens use `tokio::fs`, and `-dump_attachment` runs through `tokio::process`.
struct FfmpegAttachmentIo {
    path_manager: Arc<dyn PathManager>,
}

#[async_trait]
impl AttachmentIo for FfmpegAttachmentIo {
    fn attachment_folder_path(&self, media_source_id: &str) -> Option<String> {
        self.path_manager.attachment_folder_path(media_source_id)
    }

    fn attachment_path(&self, media_source_id: &str, file_name: &str) -> Option<String> {
        // The path manager keeps a name's leaf and refuses a name with none
        // (`..`, a trailing separator); the extractor then falls back to the
        // attachment's index, as upstream does.
        self.path_manager
            .attachment_path(media_source_id, file_name)
    }

    fn file_exists(&self, path: &str) -> bool {
        std::path::Path::new(path).is_file()
    }

    async fn remove_file(&self, path: &str) -> Result<(), String> {
        match tokio::fs::remove_file(path).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("delete {path}: {error}"))
            }
            _ => Ok(()),
        }
    }

    async fn create_directory(&self, path: &str) -> Result<(), String> {
        tokio::fs::create_dir_all(path)
            .await
            .map_err(|e| format!("create {path}: {e}"))
    }

    async fn open_file(&self, path: &str) -> std::io::Result<OpenedFile> {
        let file = tokio::fs::File::open(path).await?;
        let meta = file.metadata().await?;
        // A directory opens fine and fails on the first read, after the headers.
        if meta.is_dir() {
            return Err(std::io::ErrorKind::IsADirectory.into());
        }
        Ok(OpenedFile {
            path: path.to_owned(),
            length: meta.len(),
            reader: Box::new(file.into_std().await),
        })
    }

    async fn run_ffmpeg(
        &self,
        ffmpeg_path: &str,
        args: &str,
        working_dir: Option<&str>,
        outputs: &[String],
    ) -> Result<i32, String> {
        // `args` is a pre-built ffmpeg command line (a single space-joined
        // string, matching the C# `arguments` string), split with the same
        // splitter every other string-built ffmpeg run uses.
        let parts = ferrofin_mediaencoding::encoder::split_args(args)?;
        let mut command = tokio::process::Command::new(ffmpeg_path);
        if let Some(dir) = working_dir {
            command.current_dir(dir);
        }
        let child = command
            .args(&parts)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("spawn ffmpeg {ffmpeg_path}: {e}"))?;
        // Until ffmpeg exits on its own, dropping this future kills it and
        // deletes `outputs`. The extractor awaits it on a task of its own, so
        // only the host's teardown (a shutdown or a restart) does that, never a
        // request that stops waiting. No timeout, as upstream (owner decision
        // 2026-10-25).
        let mut running = RunningExtraction {
            child,
            output_paths: outputs,
            finished: false,
        };
        let status = running
            .child
            .wait()
            .await
            .map_err(|e| format!("wait for ffmpeg {ffmpeg_path}: {e}"))?;
        running.finished = true;
        Ok(status.code().unwrap_or(-1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrofin_model::entities::MediaStreamType;
    use ferrofin_model::entities_media::MediaAttachment;
    use ferrofin_model::media_info::LiveStreamRequest;

    /// The text ends up in a log, and the URL can carry an account.
    #[tokio::test]
    async fn a_failed_remote_subtitle_names_only_the_host() {
        let error = http_get_bytes(
            "http://acct-user:info-secret@127.0.0.1:0/path-secret/en.srt?token=query-secret",
            HTTP_CLIENT_DEFAULT_TIMEOUT,
        )
        .await
        .expect_err("nothing listens there");

        assert_eq!(error, "GET http://127.0.0.1:0: error sending request");
    }

    /// A subtitle URL on another scheme is read over HTTP, as upstream reads
    /// it, and fails there without naming its account or path either.
    #[tokio::test]
    async fn a_subtitle_url_on_another_scheme_names_only_the_host() {
        let error = http_get_bytes(
            "smb://acct-user:info-secret@nas/path-secret/en.srt",
            HTTP_CLIENT_DEFAULT_TIMEOUT,
        )
        .await
        .expect_err("no smb client");

        assert!(error.starts_with("GET smb://nas"), "{error}");
        assert!(
            !error.contains("secret") && !error.contains("acct"),
            "{error}"
        );
    }

    /// A loopback server answering every request with `decoded`, gzipped and
    /// sent as `Content-Encoding: gzip`; its `/path-secret/en.srt` URL.
    async fn gzip_subtitle_url(decoded: &[u8]) -> String {
        use std::io::Write as _;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(decoded).unwrap();
        let body = gzip.finish().unwrap();
        let app = axum::Router::new().fallback(move || {
            let body = body.clone();
            async move { ([(axum::http::header::CONTENT_ENCODING, "gzip")], body) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}/path-secret/en.srt")
    }

    /// A remote subtitle is decoded and read whole.
    #[tokio::test]
    async fn a_remote_subtitle_is_decoded_and_read_whole() {
        let srt = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";

        let body = http_get_bytes(&gzip_subtitle_url(srt).await, HTTP_CLIENT_DEFAULT_TIMEOUT).await;

        assert_eq!(body.as_deref(), Ok(&srt[..]));
    }

    /// `SubtitleEncoder.GetSubtitleStream` reads through `NamedClient.Default`:
    /// the server's `User-Agent` and the `Accept` list. The origin echoes them.
    #[tokio::test]
    async fn a_remote_subtitle_is_asked_for_with_the_default_client_headers() {
        let app = axum::Router::new().fallback(|headers: axum::http::HeaderMap| async move {
            let header = |name| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            format!("{:?}|{:?}", header("user-agent"), header("accept"))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let body = http_get_bytes(
            &format!("http://{addr}/en.srt"),
            HTTP_CLIENT_DEFAULT_TIMEOUT,
        )
        .await
        .unwrap();

        let expected = format!(
            "{:?}|{:?}",
            Some(ferrofin_health::USER_AGENT),
            Some("application/json; q=1.0, application/xml; q=0.9, */*; q=0.8")
        );
        assert_eq!(String::from_utf8(body).unwrap(), expected);
    }

    /// A redirect the client does not follow (https to http, or past the
    /// limit) fails the read, as `GetStreamAsync`'s
    /// `EnsureSuccessStatusCode` does.
    #[tokio::test]
    async fn a_redirect_the_client_does_not_follow_fails_the_subtitle_read() {
        let app = axum::Router::new().fallback(|| async {
            (
                axum::http::StatusCode::FOUND,
                [(axum::http::header::LOCATION, "/en.srt")],
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let error = http_get_bytes(
            &format!("http://{addr}/en.srt"),
            HTTP_CLIENT_DEFAULT_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert!(error.contains("HTTP 302"), "{error}");
    }

    /// A small compressed body that decodes past the download limit is
    /// refused at the limit, not held whole (gl-1708).
    #[tokio::test]
    async fn a_remote_subtitle_that_decodes_past_the_limit_is_refused() {
        let limit = ferrofin_providers::rate_limit::request_limits().download_max_bytes;
        let url = gzip_subtitle_url(&vec![0; usize::try_from(limit).unwrap() + 1]).await;

        // The length only: a failure must not print the body.
        let error = http_get_bytes(&url, HTTP_CLIENT_DEFAULT_TIMEOUT)
            .await
            .map(|body| body.len())
            .expect_err("over the limit");

        let host = url.trim_end_matches("/path-secret/en.srt");
        let mib = limit / (1024 * 1024);
        assert_eq!(
            error,
            format!("GET {host}: the subtitle is over image_download_max_mb ({mib} MiB); not read")
        );
    }

    /// How long the tests below give the response headers.
    const SHORT_TIMEOUT: Duration = Duration::from_millis(200);
    /// How long a test waits before it calls a hang a failure.
    const GUARD: Duration = Duration::from_secs(5);

    /// A subtitle host that accepts one connection, reads the request, then
    /// sends `head` (nothing when it is empty) and each of `chunks`
    /// [`SHORT_TIMEOUT`] apart, holding the connection open afterwards.
    async fn slow_subtitle_host(
        head: &'static str,
        chunks: &'static [&'static str],
    ) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 4096]).await;
            let _ = stream.write_all(head.as_bytes()).await;
            for chunk in chunks {
                tokio::time::sleep(SHORT_TIMEOUT).await;
                let _ = stream.write_all(chunk.as_bytes()).await;
            }
            std::future::pending::<()>().await;
        });
        addr
    }

    /// A host that never answers is given up on once the response headers are
    /// late, as `HttpClient.Timeout` gives up on `GetStreamAsync`, and the
    /// error names only the host.
    #[tokio::test]
    async fn a_remote_subtitle_host_that_never_answers_is_given_up_on() {
        let addr = slow_subtitle_host("", &[]).await;
        let url =
            format!("http://acct-user:info-secret@{addr}/path-secret/en.srt?token=query-secret");

        let outcome = tokio::time::timeout(GUARD, http_get_bytes(&url, SHORT_TIMEOUT))
            .await
            .expect("gave up");

        assert_eq!(
            outcome,
            Err(format!(
                "GET http://{addr}: no response headers within {SHORT_TIMEOUT:?}"
            ))
        );
    }

    /// Only the headers are timed: `GetStreamAsync` returns at the headers, so
    /// a body slower than the timeout is still read whole.
    #[tokio::test]
    async fn a_remote_subtitle_body_slower_than_the_timeout_is_read_whole() {
        let addr = slow_subtitle_host(
            "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n",
            &["abc", "def", "ghi", "jkl"],
        )
        .await;

        let body = tokio::time::timeout(
            GUARD,
            http_get_bytes(&format!("http://{addr}/en.srt"), SHORT_TIMEOUT),
        )
        .await
        .expect("read");

        assert_eq!(body.as_deref(), Ok(&b"abcdefghijkl"[..]));
    }

    /// A fake [`MediaSourceManager`] returning fixed sources + attachments,
    /// recording each playback lookup's `(user, allow probe, path substitution)`.
    #[derive(Default)]
    struct FakeSources {
        sources: Vec<MediaSourceInfo>,
        attachments: Vec<MediaAttachment>,
        playback_calls: std::sync::Mutex<Vec<(Uuid, bool, bool)>>,
    }

    #[async_trait]
    impl MediaSourceManager for FakeSources {
        async fn get_media_streams(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<MediaStream>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_media_attachments(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<MediaAttachment>, ServiceError> {
            Ok(self.attachments.clone())
        }
        async fn get_playback_media_sources(
            &self,
            _item_id: Uuid,
            user_id: Uuid,
            allow_media_probe: bool,
            enable_path_substitution: bool,
        ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
            self.playback_calls.lock().unwrap().push((
                user_id,
                allow_media_probe,
                enable_path_substitution,
            ));
            Ok(self.sources.clone())
        }
        async fn get_static_media_sources(
            &self,
            _item_id: Uuid,
            _enable_path_substitution: bool,
            _user_id: Option<Uuid>,
        ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
            Ok(self.sources.clone())
        }
        async fn open_live_stream(
            &self,
            _request: &LiveStreamRequest,
        ) -> Result<MediaSourceInfo, ServiceError> {
            Err(ServiceError::backend("no"))
        }
        async fn get_live_stream(&self, _id: &str) -> Result<MediaSourceInfo, ServiceError> {
            Err(ServiceError::backend("no"))
        }
        async fn close_live_stream(&self, _id: &str) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A fake [`MediaEncoder`] recording the delegated calls it received.
    struct RecordingEncoder;

    #[async_trait]
    impl MediaEncoder for RecordingEncoder {
        fn encoder_path(&self) -> String {
            "ffmpeg".to_owned()
        }
        fn probe_path(&self) -> String {
            "ffprobe".to_owned()
        }
        async fn set_ffmpeg_path(&self) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn get_media_info(
            &self,
            _request: &MediaInfoRequest,
        ) -> Result<MediaSourceInfo, ServiceError> {
            Ok(MediaSourceInfo::default())
        }
        async fn extract_audio_image(
            &self,
            _path: &str,
            _image_stream_index: Option<i32>,
        ) -> Result<String, ServiceError> {
            Ok("audio.jpg".to_owned())
        }
        async fn extract_video_image(
            &self,
            _input_file: &str,
            _container: &str,
            _media_source: &MediaSourceInfo,
            _video_stream: &MediaStream,
            _threed_format: Option<Video3DFormat>,
            _offset_ticks: Option<i64>,
        ) -> Result<String, ServiceError> {
            Ok("video.jpg".to_owned())
        }
        fn get_input_argument(&self, input_file: &str, _media_source: &MediaSourceInfo) -> String {
            format!("file:{input_file}")
        }
        fn get_time_parameter(&self, ticks: i64) -> String {
            format!("-ss {ticks}")
        }
        async fn convert_image(
            &self,
            _input_path: &str,
            _output_path: &str,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A fake [`PathManager`] with a fixed attachment folder root.
    struct FakePathManager {
        root: String,
    }

    impl PathManager for FakePathManager {
        fn trickplay_directory(
            &self,
            _item_id: Uuid,
            _media: ferrofin_traits::system::MediaLocation<'_>,
            _save_with_media: bool,
        ) -> String {
            String::new()
        }
        fn subtitle_path(
            &self,
            media_source_id: &str,
            stream_index: i32,
            extension: &str,
        ) -> Option<String> {
            Some(format!(
                "{}/{media_source_id}/{stream_index}{extension}",
                self.root
            ))
        }
        fn subtitle_folder_path(&self, _media_source_id: &str) -> Option<String> {
            None
        }
        fn attachment_path(&self, media_source_id: &str, file_name: &str) -> Option<String> {
            Some(format!("{}/{media_source_id}/{file_name}", self.root))
        }
        fn attachment_folder_path(&self, media_source_id: &str) -> Option<String> {
            Some(format!("{}/{media_source_id}", self.root))
        }
        fn chapter_image_folder_path(&self, _item_id: Uuid, _media_path: &str) -> String {
            String::new()
        }
        fn chapter_image_path(
            &self,
            _item_id: Uuid,
            _media_path: &str,
            _chapter_position_ticks: i64,
            _date_modified_ticks: i64,
        ) -> String {
            String::new()
        }
        fn extracted_data_paths(
            &self,
            _item_id: Uuid,
            _media_path: ferrofin_traits::system::MediaLocation<'_>,
        ) -> Vec<String> {
            Vec::new()
        }
    }

    fn config_and_paths() -> (
        Arc<dyn ServerConfigurationManager>,
        Arc<FerrofinServerApplicationPaths>,
    ) {
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            "/data",
            std::path::PathBuf::from("/data/log"),
            "/config",
            "/cache",
            "/web",
        ));
        let config: Arc<dyn ServerConfigurationManager> =
            Arc::new(FakeConfig(Arc::clone(&paths), EncodingOptions::default()));
        (config, paths)
    }

    /// [`config_and_paths`] rooted at `root`. The composition clears the
    /// transcode directory, so a test that builds it must own its paths.
    fn config_and_paths_in(
        root: &std::path::Path,
    ) -> (
        Arc<dyn ServerConfigurationManager>,
        Arc<FerrofinServerApplicationPaths>,
    ) {
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            root.join("data"),
            root.join("log"),
            root.join("config"),
            root.join("cache"),
            root.join("web"),
        ));
        let config: Arc<dyn ServerConfigurationManager> =
            Arc::new(FakeConfig(Arc::clone(&paths), EncodingOptions::default()));
        (config, paths)
    }

    /// A fake [`ServerConfigurationManager`] exposing the paths and fixed
    /// encoding options.
    struct FakeConfig(Arc<FerrofinServerApplicationPaths>, EncodingOptions);

    #[async_trait]
    impl ServerConfigurationManager for FakeConfig {
        async fn get_encoding_options(&self) -> Result<EncodingOptions, ServiceError> {
            Ok(self.1.clone())
        }
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            Arc::clone(&self.0) as Arc<_>
        }
        async fn configuration(
            &self,
        ) -> Result<std::sync::Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError>
        {
            Ok(std::sync::Arc::new(
                ferrofin_model::configuration::ServerConfiguration::default(),
            ))
        }
        async fn update_configuration(
            &self,
            _configuration: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
            Ok(ferrofin_model::branding::BrandingOptions::default())
        }
        async fn update_branding(
            &self,
            _branding: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    fn source(id: &str) -> MediaSourceInfo {
        MediaSourceInfo {
            id: Some(id.to_owned()),
            path: Some("/media/x.mkv".to_owned()),
            container: Some("mkv".to_owned()),
            media_streams: vec![MediaStream {
                index: 0,
                stream_type: MediaStreamType::Video,
                codec: Some("h264".to_owned()),
                ..MediaStream::default()
            }],
            ..MediaSourceInfo::default()
        }
    }

    #[test]
    fn build_media_encoding_produces_real_pair() {
        let media_sources: Arc<dyn MediaSourceManager> = Arc::new(FakeSources {
            sources: vec![source("abc")],
            ..FakeSources::default()
        });
        let encoder: Arc<dyn MediaEncoder> = Arc::new(RecordingEncoder);
        let tmp = tempfile::tempdir().unwrap();
        let (config, paths) = config_and_paths_in(tmp.path());
        let path_manager: Arc<dyn PathManager> = Arc::new(FakePathManager {
            root: tmp.path().join("att").to_string_lossy().into_owned(),
        });
        // The trio builds without panicking; every slot is a real trait object.
        let ffmpeg = FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let (_hls, _attachments, _subtitles) = build_media_encoding(
            media_sources,
            encoder,
            config,
            paths,
            path_manager,
            &ffmpeg,
            MediaEncodingExtras {
                library: None,
                virtual_folders: None,
                trickplay: None,
                sessions: None,
                keyframes: None,
                transcode_limits: TranscodeLimits::default(),
                input_analysis: InputAnalysis::default(),
                vaapi_prober: None,
                cluster_db: None,
            },
        );
    }

    /// The composition runs upstream's `DeleteEncodedMediaCache`
    /// (`TranscodeManager.cs:94,718`): every file a crash left under the
    /// transcode directory is gone before any job starts, whatever its age;
    /// the directories stay.
    #[test]
    fn build_media_encoding_clears_the_transcode_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, paths) = config_and_paths_in(tmp.path());
        let job = tmp.path().join("cache/transcodes/0123abcd");
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(job.join("0123abcd0.mp4"), b"segment").unwrap();
        std::fs::write(
            tmp.path().join("cache/transcodes/0123abcd.m3u8"),
            b"#EXTM3U",
        )
        .unwrap();
        let ffmpeg = FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let _ = build_media_encoding(
            Arc::new(FakeSources {
                sources: Vec::new(),
                ..FakeSources::default()
            }),
            Arc::new(RecordingEncoder),
            config,
            paths,
            Arc::new(FakePathManager {
                root: tmp.path().join("att").to_string_lossy().into_owned(),
            }),
            &ffmpeg,
            MediaEncodingExtras {
                library: None,
                virtual_folders: None,
                trickplay: None,
                sessions: None,
                keyframes: None,
                transcode_limits: TranscodeLimits::default(),
                input_analysis: InputAnalysis::default(),
                vaapi_prober: None,
                cluster_db: None,
            },
        );
        assert!(!job.join("0123abcd0.mp4").exists());
        assert!(!tmp.path().join("cache/transcodes/0123abcd.m3u8").exists());
        assert!(job.is_dir(), "directories stay");
    }

    /// On shared PostgreSQL/cluster ownership a second server's boot must not
    /// clear the shared transcode root: another pod's active generation
    /// (playlist + segments) stays where its ownership row points, and only
    /// the lease-held fenced sweep may prune it.
    #[tokio::test]
    async fn build_media_encoding_with_cluster_ownership_keeps_another_pods_generation() {
        use ferrofin_mediaencoding::transcoding::ownership::{
            ClaimOutcome, TranscodeOwnership, job_for_output,
        };

        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let (config, paths) = config_and_paths_in(tmp.path());
        let output_path = std::path::PathBuf::from(paths.transcode_path()).join("shared-out.m3u8");
        let job = job_for_output(
            &output_path,
            Some("sess-1"),
            Some("dev-1"),
            Some("user-1"),
            None,
        )
        .expect("job");
        let ownership = TranscodeOwnership::new(db.clone(), "pod-a");
        let owned = match ownership.claim(&job).await.expect("claim by pod A") {
            ClaimOutcome::Acquired(owned) => owned,
            other => panic!("pod A should acquire the fresh row: {other:?}"),
        };
        let generation = owned.generation();
        let staging = std::path::PathBuf::from(&generation.staging_dir);
        std::fs::create_dir_all(&staging).unwrap();
        let playlist = std::path::PathBuf::from(&generation.playlist_path);
        let segment = staging.join("shared-out0.ts");
        std::fs::write(&playlist, b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n").unwrap();
        std::fs::write(&segment, b"segment-bytes").unwrap();
        let init = staging.join("shared-out-1.ts");
        std::fs::write(&init, b"init-bytes").unwrap();
        // A foreign root-level temp file is also left untouched: boot has no
        // ownership over it, and the sweep only prunes inside known output
        // generation directories, never unknown files at the shared root.
        let root_tmp = std::path::PathBuf::from(paths.transcode_path()).join("other-pod.tmp");
        std::fs::write(&root_tmp, b"x").unwrap();

        // Boot a second server (pod B) against the same shared transcode root
        // and the cluster database: it must leave pod A's generation intact.
        let ffmpeg = FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let _ = build_media_encoding(
            Arc::new(FakeSources {
                sources: Vec::new(),
                ..FakeSources::default()
            }),
            Arc::new(RecordingEncoder),
            config,
            paths,
            Arc::new(FakePathManager {
                root: tmp.path().join("att").to_string_lossy().into_owned(),
            }),
            &ffmpeg,
            MediaEncodingExtras {
                library: None,
                virtual_folders: None,
                trickplay: None,
                sessions: None,
                keyframes: None,
                transcode_limits: TranscodeLimits::default(),
                input_analysis: InputAnalysis::default(),
                vaapi_prober: None,
                cluster_db: Some(db.clone()),
            },
        );
        assert!(playlist.is_file(), "pod A's live playlist is untouched");
        assert_eq!(
            std::fs::read(&segment).unwrap(),
            b"segment-bytes",
            "pod A's live segments are untouched"
        );
        assert_eq!(std::fs::read(&init).unwrap(), b"init-bytes");
        assert!(
            root_tmp.is_file(),
            "a foreign root-level file is left untouched by boot"
        );

        // The ownership row still names pod A's generation and fence.
        let current = ownership
            .current("shared-out")
            .await
            .unwrap()
            .expect("row still present");
        assert_eq!(current.fence, generation.fence);
        assert_eq!(current.staging_dir, generation.staging_dir);
        assert_eq!(current.playlist_path, generation.playlist_path);
        assert_eq!(current.owner_instance_id.as_deref(), Some("pod-a"));
        owned.finish_and_release("finished", None).await;
    }

    /// Records what job teardown asked the session layer to release.
    #[derive(Default)]
    struct RecordingReleaser {
        released: std::sync::Mutex<Vec<(String, String)>>,
        /// Every transcode reported to the session layer, as
        /// `(device_id, hardware_acceleration_type)`.
        reported:
            std::sync::Mutex<Vec<(String, ferrofin_model::entities::HardwareAccelerationType)>>,
        /// Every device whose transcoding info was cleared.
        cleared: std::sync::Mutex<Vec<String>>,
        fail: bool,
    }

    #[async_trait]
    impl LiveStreamReleaser for RecordingReleaser {
        async fn publish_transcoding_info(
            &self,
            device_id: &str,
            info: &ferrofin_model::session::TranscodingInfo,
        ) -> Result<(), ServiceError> {
            self.reported.lock().expect("lock").push((
                device_id.to_owned(),
                info.hardware_acceleration_type
                    .unwrap_or(ferrofin_model::entities::HardwareAccelerationType::none),
            ));
            Ok(())
        }

        async fn clear_transcoding_info(&self, device_id: &str) -> Result<(), ServiceError> {
            self.cleared
                .lock()
                .expect("lock")
                .push(device_id.to_owned());
            Ok(())
        }

        async fn release(
            &self,
            live_stream_id: &str,
            session_id: &str,
        ) -> Result<(), ServiceError> {
            self.released
                .lock()
                .expect("lock")
                .push((live_stream_id.to_owned(), session_id.to_owned()));
            if self.fail {
                return Err(ServiceError::backend("closing failed"));
            }
            Ok(())
        }
    }

    fn killed_job(
        live_stream_id: Option<&str>,
        play_session_id: Option<&str>,
    ) -> ferrofin_traits::media_encoding::TranscodingJobHandle {
        ferrofin_traits::media_encoding::TranscodingJobHandle {
            play_session_id: play_session_id.map(str::to_owned),
            path: "/cache/out.m3u8".to_owned(),
            job_type: ferrofin_traits::media_encoding::TranscodingJobType::Hls,
            device_id: Some("dev".to_owned()),
            live_stream_id: live_stream_id.map(str::to_owned),
            media_source: None,
            user_id: None,
        }
    }

    #[tokio::test]
    async fn killing_a_live_job_releases_its_stream() {
        use ferrofin_mediaencoding::SessionReporter as _;
        // The whole point: the idle reaper kills a job whose client vanished
        // without a Stop report, and that must hand the tuner back.
        let reporter = LiveStreamReleasingReporter {
            releaser: RecordingReleaser::default(),
        };
        reporter
            .on_job_killed(&killed_job(Some("live-1"), Some("sess-1")), true, true)
            .await;
        assert_eq!(
            *reporter.releaser.released.lock().expect("lock"),
            vec![("live-1".to_owned(), "sess-1".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_job_with_no_live_stream_releases_nothing() {
        use ferrofin_mediaencoding::SessionReporter as _;
        // `!string.IsNullOrWhiteSpace(job.LiveStreamId)` — an ordinary file
        // transcode, and a blank id, both skip the call entirely.
        let reporter = LiveStreamReleasingReporter {
            releaser: RecordingReleaser::default(),
        };
        for job in [
            killed_job(None, Some("sess-1")),
            killed_job(Some("   "), Some("sess-1")),
        ] {
            reporter.on_job_killed(&job, true, true).await;
        }
        assert!(reporter.releaser.released.lock().expect("lock").is_empty());
        // A job with no play session still releases: upstream passes the empty
        // string through to `CloseLiveStreamIfNeededAsync`.
        reporter
            .on_job_killed(&killed_job(Some("live-2"), None), false, true)
            .await;
        assert_eq!(
            reporter.releaser.released.lock().expect("lock")[0],
            ("live-2".to_owned(), String::new())
        );
    }

    #[tokio::test]
    async fn a_seek_restart_or_explicit_stop_keeps_the_live_stream() {
        use ferrofin_mediaencoding::SessionReporter as _;
        // Upstream's `closeLiveStream: false` callers: the seek restart is about
        // to re-open ffmpeg on this very stream, and an explicit stop releases
        // through the session layer instead. Releasing here would tear the tuner
        // out from under the restart.
        let reporter = LiveStreamReleasingReporter {
            releaser: RecordingReleaser::default(),
        };
        reporter
            .on_job_killed(&killed_job(Some("live-4"), Some("sess")), false, false)
            .await;
        assert!(reporter.releaser.released.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn a_failed_release_does_not_escape_teardown() {
        use ferrofin_mediaencoding::SessionReporter as _;
        let reporter = LiveStreamReleasingReporter {
            releaser: RecordingReleaser {
                fail: true,
                ..RecordingReleaser::default()
            },
        };
        // Returns normally (the kill path must finish); the attempt was made.
        reporter
            .on_job_killed(&killed_job(Some("live-3"), Some("sess")), true, true)
            .await;
        assert_eq!(reporter.releaser.released.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn a_starting_transcode_tells_the_session_what_hardware_it_uses() {
        use ferrofin_mediaencoding::SessionReporter as _;
        use ferrofin_model::entities::HardwareAccelerationType;
        let reporter = LiveStreamReleasingReporter {
            releaser: RecordingReleaser::default(),
        };
        let info = ferrofin_model::session::TranscodingInfo {
            hardware_acceleration_type: Some(HardwareAccelerationType::nvenc),
            ..ferrofin_model::session::TranscodingInfo::default()
        };
        reporter
            .report_started(&killed_job(None, Some("sess")), info)
            .await;
        assert_eq!(
            *reporter.releaser.reported.lock().expect("lock"),
            vec![("dev".to_owned(), HardwareAccelerationType::nvenc)]
        );
    }

    #[tokio::test]
    async fn a_job_with_no_device_reports_nothing() {
        // There is nothing to attach the panel to.
        use ferrofin_mediaencoding::SessionReporter as _;
        let reporter = LiveStreamReleasingReporter {
            releaser: RecordingReleaser::default(),
        };
        let mut job = killed_job(None, Some("sess"));
        job.device_id = None;
        reporter
            .report_started(&job, ferrofin_model::session::TranscodingInfo::default())
            .await;
        assert!(reporter.releaser.reported.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn a_transcode_that_fails_to_start_is_cleared_from_its_device() {
        use ferrofin_mediaencoding::SessionReporter as _;
        let reporter = LiveStreamReleasingReporter {
            releaser: RecordingReleaser::default(),
        };
        let mut job = killed_job(None, Some("sess"));
        reporter.on_job_failed_to_start(&job).await;
        // `IsNullOrWhiteSpace`: a blank device has nothing to clear.
        job.device_id = Some("  ".to_owned());
        reporter.on_job_failed_to_start(&job).await;
        job.device_id = None;
        reporter.on_job_failed_to_start(&job).await;
        assert_eq!(
            *reporter.releaser.cleared.lock().expect("lock"),
            vec!["dev".to_owned()]
        );
    }

    /// A [`TrickplayManager`](ferrofin_traits::trickplay::TrickplayManager) with
    /// one canned resolution for every item, so a master playlist that reached
    /// it says so. Every other method is unused by this test.
    struct FakeTrickplay;

    #[async_trait]
    impl ferrofin_traits::trickplay::TrickplayManager for FakeTrickplay {
        async fn get_trickplay_resolutions(
            &self,
            _item_id: uuid::Uuid,
        ) -> Result<
            std::collections::HashMap<i32, ferrofin_db::entities::playback::TrickplayInfoEntity>,
            ServiceError,
        > {
            Ok(std::collections::HashMap::from([(
                320,
                ferrofin_db::entities::playback::TrickplayInfoEntity {
                    item_id: String::new(),
                    width: 320,
                    height: 180,
                    tile_width: 10,
                    tile_height: 10,
                    thumbnail_count: 100,
                    interval: 10_000,
                    bandwidth: 12_345,
                },
            )]))
        }
        async fn refresh_trickplay_data(
            &self,
            _item_id: uuid::Uuid,
            _replace: bool,
            _library_options: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_trickplay_items(
            &self,
            _limit: i32,
            _offset: i32,
        ) -> Result<Vec<ferrofin_db::entities::playback::TrickplayInfoEntity>, ServiceError>
        {
            unimplemented!("fake")
        }
        async fn save_trickplay_info(
            &self,
            _info: &ferrofin_db::entities::playback::TrickplayInfoEntity,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn delete_trickplay_data(&self, _item_id: uuid::Uuid) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_hls_playlist(
            &self,
            _item_id: uuid::Uuid,
            _width: i32,
            _api_key: Option<&str>,
        ) -> Result<Option<String>, ServiceError> {
            unimplemented!("fake")
        }
        async fn get_trickplay_tile_path(
            &self,
            _item_id: uuid::Uuid,
            _width: i32,
            _index: i32,
        ) -> Result<Option<String>, ServiceError> {
            unimplemented!("fake")
        }
    }

    #[tokio::test]
    async fn the_built_chain_carries_the_extras_it_was_given() {
        // The trickplay bug this guards against was exactly "collaborator built,
        // unit-tested, never attached": the master playlist listed no
        // `#EXT-X-IMAGE-STREAM-INF` in production while every unit test passed.
        // Assert through the BUILT chain, not the builder.
        // A finite source with a guid id: a live stream lists no trickplay
        // upstream either, and the tile lookup parses the media-source id.
        let source_id = uuid::Uuid::from_u128(0xABC).simple().to_string();
        let mut vod = source(&source_id);
        vod.run_time_ticks = Some(90 * 60 * 10_000_000);
        let media_sources: Arc<dyn MediaSourceManager> = Arc::new(FakeSources {
            sources: vec![vod],
            ..FakeSources::default()
        });
        let encoder: Arc<dyn MediaEncoder> = Arc::new(RecordingEncoder);
        let directory = tempfile::tempdir().expect("owned composition paths");
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            directory.path().join("data"),
            directory.path().join("log"),
            directory.path().join("config"),
            directory.path().join("cache"),
            directory.path().join("web"),
        ));
        let config: Arc<dyn ServerConfigurationManager> =
            Arc::new(FakeConfig(Arc::clone(&paths), EncodingOptions::default()));
        let path_manager: Arc<dyn PathManager> = Arc::new(FakePathManager {
            root: "/cache/att".to_owned(),
        });
        let ffmpeg = FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let (hls, _attachments, _subtitles) = build_media_encoding(
            Arc::clone(&media_sources),
            encoder,
            config,
            paths,
            path_manager,
            &ffmpeg,
            MediaEncodingExtras {
                library: None,
                virtual_folders: None,
                trickplay: Some(Arc::new(FakeTrickplay)),
                sessions: None,
                keyframes: None,
                transcode_limits: TranscodeLimits::default(),
                input_analysis: InputAnalysis::default(),
                vaapi_prober: None,
                cluster_db: None,
            },
        );

        let request = ferrofin_traits::media_encoding::HlsStreamRequest {
            item_id: uuid::Uuid::from_u128(1),
            media_source_id: Some(source_id.clone()),
            play_session_id: Some("sess".to_owned()),
            device_id: Some("dev".to_owned()),
            segment_container: Some("ts".to_owned()),
            query_string: "?x=1".to_owned(),
            enable_trickplay: true,
            ..ferrofin_traits::media_encoding::HlsStreamRequest::default()
        };
        let playlist = hls
            .master_playlist(&request, false)
            .await
            .expect("master playlist");
        assert!(
            playlist.contains("#EXT-X-IMAGE-STREAM-INF"),
            "the trickplay manager the chain was given must reach the playlist: {playlist}"
        );
    }

    /// A keyframe repository holding rows in memory.
    #[derive(Default)]
    struct StoredKeyframes(
        std::sync::Mutex<
            std::collections::HashMap<Uuid, ferrofin_db::entities::base_items::KeyframeDataEntity>,
        >,
    );

    #[async_trait]
    impl KeyframeRepository for StoredKeyframes {
        async fn get_keyframe_data(
            &self,
            item_id: Uuid,
        ) -> Result<Vec<ferrofin_db::entities::base_items::KeyframeDataEntity>, ServiceError>
        {
            Ok(self
                .0
                .lock()
                .expect("rows")
                .get(&item_id)
                .cloned()
                .into_iter()
                .collect())
        }
        async fn save_keyframe_data(
            &self,
            item_id: Uuid,
            data: &ferrofin_db::entities::base_items::KeyframeDataEntity,
        ) -> Result<(), ServiceError> {
            self.0.lock().expect("rows").insert(item_id, data.clone());
            Ok(())
        }
        async fn delete_keyframe_data(&self, item_id: Uuid) -> Result<(), ServiceError> {
            self.0.lock().expect("rows").remove(&item_id);
            Ok(())
        }
    }

    /// The `#EXTINF` lengths of a playlist.
    fn segment_lengths(playlist: &str) -> Vec<&str> {
        playlist
            .lines()
            .filter_map(|line| line.strip_prefix("#EXTINF:"))
            .filter_map(|rest| rest.strip_suffix(", nodesc"))
            .collect()
    }

    /// The playlist for a 12 s `file` whose stored keyframes are at 0, 4.2,
    /// 6.5 and 11 s, cut into 6 s segments.
    async fn playlist_for(file: &str, remux: bool, options: EncodingOptions) -> String {
        let item = Uuid::from_u128(0x4B);
        let repository = Arc::new(StoredKeyframes::default());
        repository
            .save_keyframe_data(
                item,
                &ferrofin_db::entities::base_items::KeyframeDataEntity {
                    item_id: ferrofin_db::store::guid_to_db(item),
                    keyframe_ticks: Some("[0,42000000,65000000,110000000]".to_owned()),
                    total_duration: 120_000_000,
                },
            )
            .await
            .expect("seed");
        let (_, paths) = config_and_paths();
        let config: Arc<dyn ServerConfigurationManager> = Arc::new(FakeConfig(paths, options));
        let encoder: Arc<dyn MediaEncoder> = Arc::new(RecordingEncoder);
        let generator = playlist_generator(
            &config,
            &encoder,
            Some(repository as Arc<dyn KeyframeRepository>),
        );
        let request = ferrofin_hls::CreateMainPlaylistRequest::new(
            Some(item),
            file,
            6000,
            120_000_000,
            "ts",
            "hls1/main/",
            "?static=true",
            remux,
        );
        generator
            .create_main_playlist(&request)
            .await
            .expect("playlist")
    }

    #[tokio::test]
    async fn a_remuxed_mkv_is_cut_on_its_keyframes() {
        let playlist = playlist_for("/media/movie.mkv", true, EncodingOptions::default()).await;

        // The first keyframe at or after 6 s is at 6.5 s; the rest runs to 12 s.
        assert_eq!(
            segment_lengths(&playlist),
            ["6.500000", "5.500000"],
            "{playlist}"
        );
    }

    #[rstest::rstest]
    #[case::a_transcode_makes_its_own_keyframes("/media/movie.mkv", true, false)]
    #[case::the_extension_is_not_allowed("/media/movie.mp4", true, true)]
    #[case::extraction_is_switched_off("/media/movie.mkv", false, true)]
    #[tokio::test]
    async fn other_playlists_use_equal_length_segments(
        #[case] file: &str,
        #[case] allow_mkv: bool,
        #[case] remux: bool,
    ) {
        let options = EncodingOptions {
            allow_on_demand_metadata_based_keyframe_extraction_for_extensions: if allow_mkv {
                vec!["mkv".to_owned()]
            } else {
                Vec::new()
            },
            ..EncodingOptions::default()
        };

        let playlist = playlist_for(file, remux, options).await;

        assert_eq!(
            segment_lengths(&playlist),
            ["6.000000", "6.000000"],
            "{playlist}"
        );
    }

    #[test]
    fn attachment_path_never_lets_a_traversal_file_name_leave_the_cache_folder() {
        // The name comes from the file's own `filename` tag; the path manager
        // keeps only its leaf, and a name with no leaf has no path at all (the
        // extractor falls back to the attachment's index).
        let (_, paths) = config_and_paths();
        let io = FfmpegAttachmentIo {
            path_manager: Arc::new(ferrofin_core::path_manager::FerrofinPathManager::new(paths)),
        };
        let id = "d37ecb9d75b0c0a8e9ecb0a864ec670e";
        let folder = io.attachment_folder_path(id).expect("guid folder");
        for evil in ["../../etc/passwd", "a/b.ttf", "..\\x.ttf"] {
            let path = io.attachment_path(id, evil).expect("a leaf");
            assert!(path.starts_with(&folder), "{evil} -> {path}");
            // A plain leaf: no separator after the folder, so `..` is inert.
            assert!(
                !path[folder.len() + 1..].contains(std::path::is_separator),
                "{evil} -> {path}"
            );
        }
        for leafless in ["a/..", "a/", "..", ""] {
            assert_eq!(io.attachment_path(id, leafless), None, "{leafless}");
        }
        assert_eq!(
            io.attachment_path(id, "font.ttf"),
            Some(format!("{folder}/font.ttf"))
        );
    }

    #[tokio::test]
    async fn resolver_finds_the_source_with_its_own_attachments() {
        let attachment = MediaAttachment {
            index: 1,
            file_name: Some("font.ttf".to_owned()),
            ..MediaAttachment::default()
        };
        let mut primary = source("abc");
        primary.media_attachments = vec![attachment];
        let alternate = source("alt");
        let resolver = MediaSourceManagerResolver {
            media_sources: Arc::new(FakeSources {
                sources: vec![primary, alternate],
                ..FakeSources::default()
            }),
        };
        let outcome = resolver
            .resolve(Uuid::from_u128(1), "abc")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.id.as_deref(), Some("abc"));
        assert_eq!(outcome.media_attachments.len(), 1);
        // A merged alternate version resolves to ITS (empty) attachment list, never
        // the primary's.
        let alt = resolver
            .resolve(Uuid::from_u128(1), "ALT")
            .await
            .unwrap()
            .unwrap();
        assert!(
            alt.media_attachments.is_empty(),
            "{:?}",
            alt.media_attachments
        );
    }

    #[tokio::test]
    async fn resolver_missing_source_is_none() {
        let resolver = MediaSourceManagerResolver {
            media_sources: Arc::new(FakeSources {
                sources: vec![source("abc")],
                ..FakeSources::default()
            }),
        };
        let outcome = resolver.resolve(Uuid::from_u128(1), "nope").await.unwrap();
        assert!(outcome.is_none());
    }

    /// `GetSubtitles` and `GetAttachment` read `GetPlaybackMediaSources(item,
    /// null, true, false)`: no user, the probe a `.strm` (or an item with no
    /// main stream) gets first, no path substitution.
    #[tokio::test]
    async fn resolver_reads_playback_sources_with_the_probe_allowed() {
        let sources = Arc::new(FakeSources {
            sources: vec![source("abc")],
            ..FakeSources::default()
        });
        let resolver = MediaSourceManagerResolver {
            media_sources: Arc::clone(&sources) as Arc<dyn MediaSourceManager>,
        };
        resolver.resolve(Uuid::from_u128(1), "abc").await.unwrap();
        assert_eq!(
            *sources.playback_calls.lock().unwrap(),
            [(Uuid::nil(), true, false)]
        );
    }

    #[tokio::test]
    async fn dyn_media_encoder_delegates_every_method() {
        let inner: Arc<dyn MediaEncoder> = Arc::new(RecordingEncoder);
        let wrapped = DynMediaEncoder(inner);
        assert_eq!(wrapped.encoder_path(), "ffmpeg");
        assert_eq!(wrapped.probe_path(), "ffprobe");
        assert!(wrapped.set_ffmpeg_path().await.unwrap());
        let info_request = MediaInfoRequest {
            media_source: MediaSourceInfo::default(),
            extract_chapters: false,
            media_is_audio: false,
        };
        assert!(wrapped.get_media_info(&info_request).await.is_ok());
        assert_eq!(
            wrapped
                .extract_audio_image("/x.flac", Some(0))
                .await
                .unwrap(),
            "audio.jpg"
        );
        assert_eq!(
            wrapped
                .extract_video_image(
                    "/x.mkv",
                    "mkv",
                    &MediaSourceInfo::default(),
                    &MediaStream::default(),
                    None,
                    Some(0),
                )
                .await
                .unwrap(),
            "video.jpg"
        );
        assert_eq!(
            wrapped.get_input_argument("/x.mkv", &MediaSourceInfo::default()),
            "file:/x.mkv"
        );
        assert_eq!(wrapped.get_time_parameter(10), "-ss 10");
        assert!(wrapped.convert_image("a", "b").await.is_ok());
    }

    /// A stand-in ffmpeg: an executable shell script running `body`.
    #[cfg(unix)]
    fn fake_ffmpeg(dir: &std::path::Path, body: &str) -> String {
        let path = dir.join("ffmpeg");
        crate::test_exec::stub_script(&path, body);
        path.to_string_lossy().into_owned()
    }

    /// The real subtitle I/O over `ffmpeg_path`, with the given persisted
    /// `SubtitleExtractionTimeoutMinutes`.
    #[cfg(unix)]
    fn subtitle_io(dir: &std::path::Path, ffmpeg_path: String, minutes: i32) -> FfmpegSubtitleIo {
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            dir.join("data"),
            dir.join("log"),
            dir.join("config"),
            dir.join("cache"),
            dir.join("web"),
        ));
        let options = EncodingOptions {
            subtitle_extraction_timeout_minutes: minutes,
            ..EncodingOptions::default()
        };
        FfmpegSubtitleIo {
            path_manager: Arc::new(FakePathManager {
                root: dir.to_string_lossy().into_owned(),
            }),
            ffmpeg_path,
            config: Arc::new(FakeConfig(paths, options)),
            encoding_reader: EncodingOptionsReader::new("subtitle extraction"),
        }
    }

    /// The real subtitle I/O reads a path over the protocol
    /// `GetPathProtocol` gives it: a non-HTTP URL is no local file.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case("/media/Movie.en.srt", MediaProtocol::File)]
    #[case("https://subs.example/a.srt", MediaProtocol::Http)]
    #[case("ftp://subs.example/a.srt", MediaProtocol::Ftp)]
    #[case("smb://nas/share/a.srt", MediaProtocol::Http)]
    fn subtitle_paths_take_upstreams_protocol(#[case] path: &str, #[case] expected: MediaProtocol) {
        let tmp = tempfile::tempdir().unwrap();
        let io = subtitle_io(tmp.path(), "ffmpeg".to_owned(), 1);
        assert_eq!(io.path_protocol(path), expected);
    }

    /// A sidecar gone from disk keeps its I/O kind through the real read, so the
    /// encoder answers the `404` upstream's `FileNotFoundException` is, not a 500.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_sidecar_reads_as_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let io = subtitle_io(tmp.path(), "ffmpeg".to_owned(), 1);
        let mut stream = MediaStream {
            stream_type: MediaStreamType::Subtitle,
            ..MediaStream::default()
        };
        stream.is_external = true;
        stream.codec = Some("srt".to_owned());
        stream.path = Some(
            tmp.path()
                .join("gone.en.srt")
                .to_string_lossy()
                .into_owned(),
        );
        let error = PureSubtitleEncoder::new(SubtitleEditParser::new(), io)
            .get_subtitles(&MediaSourceInfo::default(), &stream, "vtt", 0, 0, false)
            .await
            .unwrap_err();
        let error = ServiceError::from(error);
        assert!(matches!(error, ServiceError::NotFound(_)), "{error:?}");
    }

    /// A PGS sidecar asked for as text is refused unread, after the real
    /// I/O opens it as `AsyncFile.OpenRead` does: a missing file is the `404`,
    /// a directory in its place the `500` .NET's open throws for one, and a
    /// file the parser has no reader for the `400`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pgs_sidecar_asked_for_as_text_is_opened_before_it_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = |name: &str| tmp.path().join(name).to_string_lossy().into_owned();
        std::fs::write(tmp.path().join("movie.en.sup"), b"PG").unwrap();
        std::fs::create_dir(tmp.path().join("folder.en.sup")).unwrap();
        let encoder = PureSubtitleEncoder::new(
            SubtitleEditParser::new(),
            subtitle_io(tmp.path(), "ffmpeg".to_owned(), 1),
        );
        for (name, expected) in [
            ("gone.en.sup", "not found"),
            ("folder.en.sup", "backend source"),
            ("movie.en.sup", "invalid input"),
        ] {
            let stream = MediaStream {
                stream_type: MediaStreamType::Subtitle,
                is_external: true,
                codec: Some("pgssub".to_owned()),
                path: Some(path(name)),
                ..MediaStream::default()
            };
            let error = encoder
                .get_subtitles(&MediaSourceInfo::default(), &stream, "vtt", 0, 0, false)
                .await
                .unwrap_err();
            let error = ServiceError::from(error);
            let kind = match &error {
                ServiceError::NotFound(_) => "not found",
                ServiceError::BackendSource(_) => "backend source",
                ServiceError::InvalidInput(_) => "invalid input",
                _ => "other",
            };
            assert_eq!(kind, expected, "{name}: {error:?}");
        }
    }

    /// A configured timeout of zero minutes expires at once: the still-running
    /// ffmpeg is killed and its half-written output deleted, as upstream's
    /// `RunSubtitleExtractionProcess` + `ExtractSubtitlesForFile` do.
    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_extraction_times_out_after_the_configured_minutes() {
        let tmp = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(tmp.path(), "exec sleep infinity");
        let output = tmp.path().join("cache/0.srt");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::write(&output, "partial").unwrap();
        let output = output.to_string_lossy().into_owned();
        let io = subtitle_io(tmp.path(), ffmpeg, 0);
        let error = io
            .extract(
                &format!("-y -i in.mkv \"{output}\""),
                std::slice::from_ref(&output),
            )
            .await
            .unwrap_err();
        assert!(error.contains("timed out after 0 minute(s)"), "{error}");
        assert!(!std::path::Path::new(&output).exists());
    }

    /// A broken `encoding.json` extracts with the default timeout, and says so
    /// once with the file's path rather than once per extraction.
    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_extraction_warns_once_about_a_broken_encoding_file() {
        let tmp = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(
            tmp.path(),
            "for arg; do out=\"$arg\"; done; printf 1 > \"$out\"",
        );
        let mut io = subtitle_io(tmp.path(), ffmpeg, 1);
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            tmp.path().join("data"),
            tmp.path().join("log"),
            tmp.path().join("config"),
            tmp.path().join("cache"),
            tmp.path().join("web"),
        ));
        io.config = Arc::new(
            ferrofin_core::FerrofinServerConfigurationManager::load(paths)
                .await
                .unwrap(),
        );
        let file = tmp.path().join("config/encoding.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"{ \"SubtitleExtractionTimeoutMinutes\": 1, }").unwrap();

        let logs = crate::test_logs::CapturedLogs::default();
        let guard = logs.install();
        for name in ["0.srt", "1.srt"] {
            let output = tmp.path().join(name).to_string_lossy().into_owned();
            io.extract(
                &format!("-y -i in.mkv \"{output}\""),
                std::slice::from_ref(&output),
            )
            .await
            .unwrap();
            assert!(std::path::Path::new(&output).is_file());
        }
        drop(guard);

        let warnings = logs.lines_at("WARN");
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            warnings[0].contains(&file.display().to_string()),
            "{warnings:#?}"
        );
    }

    /// Within the configured timeout the extraction completes normally, and
    /// hands back what ffmpeg wrote to stderr for a caller that finds an
    /// output empty.
    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_extraction_within_the_timeout_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(
            tmp.path(),
            "for arg; do out=\"$arg\"; done; printf 1 > \"$out\"; printf 'size=1\\rsize=2\\r\\nmuxing overhead \\n' >&2",
        );
        let output = tmp.path().join("0.srt").to_string_lossy().into_owned();
        let io = subtitle_io(tmp.path(), ffmpeg, 1);
        let stderr = io
            .extract(
                &format!("-y -i in.mkv \"{output}\""),
                std::slice::from_ref(&output),
            )
            .await
            .unwrap();
        assert!(std::path::Path::new(&output).is_file());
        assert_eq!(stderr, "size=2\nmuxing overhead");
    }

    /// A failed extraction's error ends with what ffmpeg wrote to stderr, as
    /// upstream logs `{FfmpegOutput}` (`ExtractSubtitlesForFile`): the end of a
    /// long one only, a URL's account taken out, and read while ffmpeg runs, since
    /// more than a pipe holds would otherwise stall ffmpeg until the timeout.
    /// ffmpeg gets upstream's `-nostdin` first.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_extraction_ends_with_the_tail_of_ffmpegs_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(
            tmp.path(),
            "[ \"$1\" = -nostdin ] || exit 3\n\
             echo 'ffmpeg version banner' >&2\n\
             head -c 200000 /dev/zero | tr '\\0' x >&2\n\
             echo >&2\n\
             echo 'http://user:secret@host.example/a.mkv: Invalid data found' >&2\n\
             exit 1",
        );
        let output = tmp.path().join("0.srt").to_string_lossy().into_owned();
        let error = subtitle_io(tmp.path(), ffmpeg, 1)
            .extract(
                &format!("-y -i in.mkv \"{output}\""),
                std::slice::from_ref(&output),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "ffmpeg subtitle extraction exited with 1: http://host.example: Invalid data found"
        );
    }

    /// A run that exits 0 without writing one of its outputs leaves the others
    /// alone: that track is refused, and the rest are served from the cache
    /// (`ExtractSubtitlesForFile` checks each output, gl-1661).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_output_does_not_take_the_others_of_its_run_with_it() {
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join("runs");
        let ffmpeg = fake_ffmpeg(
            tmp.path(),
            &format!(
                "echo run >> \"{}\"\n\
                 for arg; do case \"$arg\" in *0.srt) printf cue > \"$arg\";; esac; done",
                runs.display()
            ),
        );
        let movie = tmp.path().join("movie.mkv");
        std::fs::write(&movie, b"movie").unwrap();
        let track = |index| MediaStream {
            index,
            codec: Some("subrip".to_owned()),
            stream_type: MediaStreamType::Subtitle,
            ..MediaStream::default()
        };
        let source = MediaSourceInfo {
            id: Some("11111111111111111111111111111111".to_owned()),
            path: Some(movie.to_string_lossy().into_owned()),
            media_streams: vec![track(0), track(1)],
            ..MediaSourceInfo::default()
        };
        let encoder = PureSubtitleEncoder::new(
            SubtitleEditParser::new(),
            subtitle_io(tmp.path(), ffmpeg, 1),
        );

        let served = encoder
            .get_readable_file(&source, &source.media_streams[0])
            .await
            .unwrap();
        assert_eq!(std::fs::read(&served.path).unwrap(), b"cue");
        let refused = encoder
            .get_readable_file(&source, &source.media_streams[1])
            .await
            .unwrap_err();
        assert!(
            matches!(
                refused,
                ferrofin_mediaencoding::MediaEncodingError::NotFound(_)
            ),
            "{refused:?}"
        );

        let before = std::fs::read(&runs).unwrap();
        encoder
            .get_readable_file(&source, &source.media_streams[0])
            .await
            .unwrap();
        assert_eq!(std::fs::read(&runs).unwrap(), before, "track 0 is cached");
    }

    /// What an error quotes of ffmpeg's stderr, from the window
    /// [`read_stderr_tail`] keeps of it: a full window loses its text up to the
    /// first line break (or the first space, when nothing follows the break),
    /// part of a line or of a URL; a line rewritten with `\r` shows its last
    /// state; blank lines go; a URL keeps its scheme and host.
    #[rstest::rstest]
    #[case::short(
        b"  Stream #0:0\r\n\nError opening input\n".to_vec(),
        "  Stream #0:0\nError opening input"
    )]
    #[case::progress_then_error(
        b"size=1\rsize=2\r[srt] Invalid data\nConversion failed!\n".to_vec(),
        "[srt] Invalid data\nConversion failed!"
    )]
    #[case::progress_only(b"size=1\rsize=2\r".to_vec(), "size=2")]
    #[case::progress_fills_the_window([b"size=1\r".repeat(3_000), b"fatal\n".to_vec()].concat(), "fatal")]
    #[case::one_long_line_ends_in_a_word([b"x".repeat(20_000), b" fatal\n".to_vec()].concat(), "fatal")]
    #[case::one_long_word(b"x".repeat(20_000), "")]
    #[case::url_in_the_window(
        b"[in#0] http://user:secret@h/a.mkv: Invalid data\n".to_vec(),
        "[in#0] http://h: Invalid data"
    )]
    fn stderr_text_quotes_the_end_of_the_window(#[case] stderr: Vec<u8>, #[case] shown: &str) {
        let window = &stderr[stderr.len().saturating_sub(EXTRACTION_STDERR_BYTES)..];
        assert_eq!(stderr_text(window, &[]), shown);
    }

    /// A window that opens inside a URL drops that part of the line.
    #[test]
    fn stderr_text_drops_a_url_the_window_cut() {
        let mut window = b"ser:secret@h/a.mkv: open failed\nnext\n".to_vec();
        window.resize(EXTRACTION_STDERR_BYTES, b' ');
        assert_eq!(stderr_text(&window, &[]), "next");
        let mut window = b"ser:secret@h/a.mkv: open failed".to_vec();
        window.resize(EXTRACTION_STDERR_BYTES, b' ');
        assert_eq!(stderr_text(&window, &[]), "open failed");
    }

    /// A remote input among ffmpeg's arguments is cut to its scheme and host
    /// wherever ffmpeg prints it, a space in its path included.
    #[test]
    fn stderr_text_redacts_an_input_url_with_a_space() {
        let url = "http://user:secret@h/a b.mkv?token=x";
        let arguments = ["-y".to_owned(), "-i".to_owned(), url.to_owned()];
        let stderr = format!("{url}: Server returned 403 Forbidden\n");
        assert_eq!(
            stderr_text(stderr.as_bytes(), &arguments),
            "http://h: Server returned 403 Forbidden"
        );
    }

    /// A negative timeout, or one past the longest .NET timer delay, is refused
    /// before ffmpeg starts, instead of upstream's `CancelAfter` throw that
    /// leaves the started ffmpeg running.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case::negative(-1)]
    #[case::beyond_the_longest_wait(i32::MAX)]
    #[tokio::test]
    async fn invalid_subtitle_extraction_timeout_never_starts_ffmpeg(#[case] minutes: i32) {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("started");
        let ffmpeg = fake_ffmpeg(tmp.path(), &format!(": > \"{}\"", marker.display()));
        let output = tmp.path().join("0.srt").to_string_lossy().into_owned();
        let io = subtitle_io(tmp.path(), ffmpeg, minutes);
        let error = io
            .extract(
                &format!("-y -i in.mkv \"{output}\""),
                std::slice::from_ref(&output),
            )
            .await
            .unwrap_err();
        assert!(
            error.contains("invalid SubtitleExtractionTimeoutMinutes"),
            "{error}"
        );
        assert!(!marker.exists());
    }

    /// How often the cancellation test re-checks the stand-in ffmpeg.
    #[cfg(target_os = "linux")]
    const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(10);

    /// How many [`CANCEL_POLL`] intervals the cancellation test waits for the
    /// stand-in ffmpeg to start, and then to die, before failing.
    #[cfg(target_os = "linux")]
    const CANCEL_POLL_ATTEMPTS: u32 = 500;

    /// Whether `pid` is gone or a zombie awaiting its reaper (killed).
    #[cfg(target_os = "linux")]
    fn process_has_exited(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
            // The state follows the parenthesised command name.
            stat.rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z') || rest.starts_with('X'))
        })
    }

    /// Dropping the request future mid-extraction — a client disconnecting
    /// during a seek — kills ffmpeg and deletes its half-written output,
    /// as upstream's cancellation token does, so the truncated file is never
    /// served from the subtitle cache.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_cancelled_subtitle_extraction_kills_ffmpeg_and_deletes_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let ffmpeg = fake_ffmpeg(
            tmp.path(),
            &format!(
                "for arg; do out=\"$arg\"; done; printf partial > \"$out\"; \
                 echo $$ > \"{pid}.tmp\"; mv \"{pid}.tmp\" \"{pid}\"; exec sleep infinity",
                pid = pid_file.display()
            ),
        );
        let output = tmp.path().join("0.srt").to_string_lossy().into_owned();
        let io = subtitle_io(tmp.path(), ffmpeg, 1);
        let args = format!("-y -i in.mkv \"{output}\"");
        // Boxed, not stack-pinned: `drop` must drop the future itself.
        let mut extraction = Box::pin(io.extract(&args, std::slice::from_ref(&output)));

        // Drive the extraction until ffmpeg has written part of its output.
        let mut started = false;
        for _ in 0..CANCEL_POLL_ATTEMPTS {
            tokio::select! {
                result = &mut extraction => panic!("the extraction ended early: {result:?}"),
                () = tokio::time::sleep(CANCEL_POLL) => {}
            }
            if pid_file.is_file() {
                started = true;
                break;
            }
        }
        assert!(started, "the stand-in ffmpeg never started");
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_owned();
        assert!(std::path::Path::new(&output).is_file());

        // The request is cancelled.
        drop(extraction);

        assert!(!std::path::Path::new(&output).exists());
        let mut killed = false;
        for _ in 0..CANCEL_POLL_ATTEMPTS {
            if process_has_exited(&pid) {
                killed = true;
                break;
            }
            tokio::time::sleep(CANCEL_POLL).await;
        }
        assert!(killed, "ffmpeg {pid} kept running after the cancellation");
    }

    /// Dropping the dump mid-run (the host's teardown stopping the
    /// extraction's task) kills ffmpeg and deletes the attachment it was
    /// writing, as upstream's cancellation branch would (`Kill(true)`, then the
    /// failure path's delete), so a truncated font is never served from the
    /// attachment cache.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_cancelled_attachment_extraction_kills_ffmpeg_and_deletes_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let output = tmp.path().join("font.ttf").to_string_lossy().into_owned();
        let ffmpeg = fake_ffmpeg(
            tmp.path(),
            &format!(
                "printf partial > \"{output}\"; \
                 echo $$ > \"{pid}.tmp\"; mv \"{pid}.tmp\" \"{pid}\"; exec sleep infinity",
                pid = pid_file.display()
            ),
        );
        let io = FfmpegAttachmentIo {
            path_manager: Arc::new(FakePathManager {
                root: tmp.path().to_string_lossy().into_owned(),
            }),
        };
        let args = format!("-dump_attachment:3 \"{output}\" -i in.mkv -t 0 -f null null");
        let outputs = [output.clone()];
        // Boxed, not stack-pinned: `drop` must drop the future itself.
        let mut dump = Box::pin(io.run_ffmpeg(&ffmpeg, &args, None, &outputs));

        let mut started = false;
        for _ in 0..CANCEL_POLL_ATTEMPTS {
            tokio::select! {
                result = &mut dump => panic!("the dump ended early: {result:?}"),
                () = tokio::time::sleep(CANCEL_POLL) => {}
            }
            if pid_file.is_file() {
                started = true;
                break;
            }
        }
        assert!(started, "the stand-in ffmpeg never started");
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_owned();
        assert!(std::path::Path::new(&output).is_file());

        // The extraction's task is dropped.
        drop(dump);

        assert!(!std::path::Path::new(&output).exists());
        let mut killed = false;
        for _ in 0..CANCEL_POLL_ATTEMPTS {
            if process_has_exited(&pid) {
                killed = true;
                break;
            }
            tokio::time::sleep(CANCEL_POLL).await;
        }
        assert!(killed, "ffmpeg {pid} kept running after the cancellation");
    }

    /// A dump that runs to its end keeps what it wrote, whatever its exit code:
    /// deleting a failed run's outputs is the extractor's job.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_attachment_extraction_keeps_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("font.ttf").to_string_lossy().into_owned();
        let ffmpeg = fake_ffmpeg(tmp.path(), &format!("printf font > \"{output}\"; exit 1"));
        let io = FfmpegAttachmentIo {
            path_manager: Arc::new(FakePathManager {
                root: tmp.path().to_string_lossy().into_owned(),
            }),
        };
        let outputs = [output.clone()];
        let code = io
            .run_ffmpeg(&ffmpeg, "-i in.mkv", None, &outputs)
            .await
            .unwrap();
        assert_eq!(code, 1);
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "font");
    }

    #[tokio::test]
    async fn ffmpeg_attachment_io_paths_and_fs() {
        let tmp = tempfile::tempdir().unwrap();
        let io = FfmpegAttachmentIo {
            path_manager: Arc::new(FakePathManager {
                root: tmp.path().to_string_lossy().into_owned(),
            }),
        };
        // Folder/path derive from the PathManager.
        assert_eq!(
            io.attachment_folder_path("src"),
            Some(format!("{}/src", tmp.path().to_string_lossy()))
        );
        assert!(
            io.attachment_path("src", "font.ttf")
                .is_some_and(|path| path.ends_with("/src/font.ttf"))
        );

        // file_exists + open_file + remove_file over a real temp file.
        let file = tmp.path().join("data.bin");
        assert!(!io.file_exists(&file.to_string_lossy()));
        std::fs::write(&file, b"hello").unwrap();
        assert!(io.file_exists(&file.to_string_lossy()));
        let mut opened = io.open_file(&file.to_string_lossy()).await.unwrap();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut opened.reader, &mut data).unwrap();
        assert_eq!((opened.length, data.as_slice()), (5, &b"hello"[..]));
        // A missing file keeps its kind: the extractor answers it `404`.
        let missing = io.open_file("/no/such/file").await.unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        let folder = io
            .open_file(&tmp.path().to_string_lossy())
            .await
            .unwrap_err();
        assert_eq!(folder.kind(), std::io::ErrorKind::IsADirectory);
        io.remove_file(&file.to_string_lossy()).await.unwrap();
        assert!(!io.file_exists(&file.to_string_lossy()));
        // Already gone is not an error: the failed run may never have
        // written it.
        io.remove_file(&file.to_string_lossy()).await.unwrap();
    }

    /// The attachment dump spawns ffmpeg with exactly the argv the builder
    /// quoted. The old hand-rolled splitter here toggled on every `"` and kept
    /// the `\` escapes, so a media path containing a quote reached ffmpeg
    /// mangled and fonts were never extracted.
    #[cfg(unix)]
    #[tokio::test]
    async fn attachment_dump_gets_a_quoted_path_back_verbatim() {
        let tmp = tempfile::tempdir().unwrap();
        let record = tmp.path().join("argv");
        let ffmpeg = fake_ffmpeg(
            tmp.path(),
            &format!("printf '%s\\n' \"$@\" > \"{}\"", record.display()),
        );
        let io = FfmpegAttachmentIo {
            path_manager: Arc::new(FakePathManager {
                root: tmp.path().to_string_lossy().into_owned(),
            }),
        };
        let media = r#"/media/The "Best" \ Movie.mkv"#;
        let args = format!(
            "-dump_attachment:3 {} -i {} -t 0 -f null null",
            ferrofin_mediaencoding::encoder::quote("/cache/att/font.ttf"),
            ferrofin_mediaencoding::encoder::get_input_argument("file", media, MediaProtocol::File),
        );
        assert_eq!(io.run_ffmpeg(&ffmpeg, &args, None, &[]).await.unwrap(), 0);
        let recorded = std::fs::read_to_string(&record).unwrap();
        assert_eq!(
            recorded.lines().collect::<Vec<_>>(),
            [
                "-dump_attachment:3",
                "/cache/att/font.ttf",
                "-i",
                &format!("file:{media}"),
                "-t",
                "0",
                "-f",
                "null",
                "null",
            ]
        );
        // Unbalanced quoting is refused rather than guessed at.
        assert!(
            io.run_ffmpeg(&ffmpeg, r#"-i "unterminated"#, None, &[])
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_pause_key_probe_runs_only_for_a_validated_ffmpeg() {
        use ferrofin_mediaencoding::transcoding::throttler::{PauseKeySlot, PauseKeys};
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("ffmpeg");
        // Prints Jellyfin-ffmpeg's pause-key help once it has read `?q` on stdin.
        crate::test_exec::stub_script(
            &script,
            "keys=$(dd bs=1 count=2 2>/dev/null)\n\
             if [ \"$keys\" = '?q' ]; then echo 'p      pause transcoding' >&2; fi\n",
        );
        let paths = |validated| FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: script.clone(),
            ffprobe: "ffprobe".into(),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::builder()
                .ffmpeg_version(ferrofin_mediaencoding::FfmpegVersion::new(8, 0))
                .validated(validated)
                .build(),
            chromaprint_muxer: false,
        };
        let (skipped, probed) = (PauseKeySlot::default(), PauseKeySlot::default());
        let handle = tokio::runtime::Handle::current();
        spawn_pause_key_probe(&handle, &paths(false), skipped.clone());
        spawn_pause_key_probe(&handle, &paths(true), probed.clone());
        for _ in 0..500 {
            if probed.get().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(probed.get(), Some(PauseKeys::Patched));
        // Give a wrongly spawned probe time to land too.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(skipped.get(), None, "a placeholder ffmpeg is never run");
    }
}
