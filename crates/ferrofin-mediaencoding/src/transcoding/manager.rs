//! Port of the job-registry half of `TranscodeManager`, plus the `StartFfMpeg`
//! spawn orchestration.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ferrofin_db::DbError;
use ferrofin_db::cluster_transcodes::PublishOutcome;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::held_live_stream::HeldLiveStream;
use ferrofin_traits::media_encoding::{
    TranscodeManager, TranscodeNeed, TranscodingJobHandle, TranscodingJobType, TranscodingProgress,
};

use ferrofin_model::entities::HardwareAccelerationType;
use ferrofin_model::session::TranscodingInfo;

use crate::encoding_helper::EncodingJobInfo;
use crate::encoding_helper::helper::segment_file_extension;

use super::ffmpeg_log::shown_arguments;
use super::fs_wait::FsWaiter;
use super::limits::{StartFfmpegError, TranscodeLimits, TranscodeRefused};
use super::metrics::{self, JobResult, JobTracker, RejectReason};
use super::ownership::{
    ClaimOutcome, OwnedTranscode, TRANSCODE_OWNERSHIP_TTL_MS, TranscodeGeneration,
    TranscodeOwnership, args_hash, job_for_output, ownership_error,
};
use super::segment_transcoder::{SegmentTranscoder, SpawnRequest, TranscodeChild};

/// How long `start_ffmpeg` blocks for the first segment before erroring, in
/// milliseconds.
///
/// The C# `StartFfMpeg` loops unbounded on the cancellation token; this port
/// adds a bound so a wedged ffmpeg cannot hang the request forever. Configurable
/// candidate (default 180 s).
///
/// Sized for the worst legitimate cold start: a software 4K HEVC→H.264 encode
/// of one 6 s segment on a small CPU cap (~4 cores) takes 30–60 s — the old
/// 30 s bound killed those jobs mid-encode, and because the timeout also
/// deletes the job, client retries restarted from zero and playback never
/// began. Jellyfin waits as long as the request stays open.
pub const WAIT_FOR_FILE_TIMEOUT_MS: u64 = 180_000;

/// How long a requester waits for a remotely assigned pod to claim and start
/// the job before rotating to the next candidate (design section 6.5 bounds
/// this at 60 s). A live chosen pod keeps renewing its assignment lease while
/// it plans, so this bound is about the sender, not the node.
pub const ASSIGNMENT_RESPONSE_TIMEOUT_MS: u64 = 60_000;

/// The **fallback** tick of the "wait until the segment file exists" loops, in
/// milliseconds. The loops wake on inotify ([`FsWaiter`]) the instant ffmpeg
/// writes the file; this tick only bounds how late a process exit that produced
/// no filesystem event is noticed. Same value as upstream's `Task.Delay(100)`
/// in `StartFfMpeg` / `GetSegmentResult`, which poll unconditionally.
pub const SEGMENT_READY_POLL_INTERVAL_MS: u64 = 100;

/// How long `start_ffmpeg` waits, once a progressive video transcode's output
/// exists and while ffmpeg is still running, before it answers
/// (`StartFfMpeg`'s `Task.Delay(1000)`): ffmpeg gets a head start on the
/// stream, and one that exits non-zero meanwhile fails this start, so the
/// request gets an error response.
const PROGRESSIVE_START_DELAY: Duration = Duration::from_secs(1);

/// The further wait after [`PROGRESSIVE_START_DELAY`] when the source is read
/// at its native frame rate (`StartFfMpeg`'s `Task.Delay(1500)`).
const PROGRESSIVE_NATIVE_FRAMERATE_DELAY: Duration = Duration::from_millis(1500);

/// The inputs to [`TranscodeManagerImpl::start_ffmpeg`].
///
/// Bundles the `StartFfMpeg` arguments (`outputPath`, `commandLineArguments`,
/// `workingDirectory`, the log target) into one value so the call stays under
/// the argument-count lint and reads as a request.
#[derive(Debug, Clone)]
pub struct StartFfMpegRequest<'a> {
    /// The resolved ffmpeg binary path (`MediaEncoder::encoder_path`).
    pub program: &'a str,
    /// The job state (`StreamState`) — supplies wait-for-path, session/device
    /// ids, transcode type, and the segment container.
    pub state: &'a EncodingJobInfo,
    /// The playlist/output file path ffmpeg writes (`outputPath`).
    pub output_path: &'a Path,
    /// The fully-built ffmpeg arguments (`commandLineArguments`).
    pub arguments: Vec<String>,
    /// The server's **log directory** (`ApplicationPaths.LogDirectoryPath`).
    ///
    /// [`start_ffmpeg`](TranscodeManagerImpl::start_ffmpeg) names the file
    /// inside it exactly as `TranscodeManager.StartFfMpeg` does — see
    /// [`ffmpeg_log_file_name`]. Putting the ffmpeg stderr log *there* rather
    /// than beside the playlist is what makes it reachable from
    /// `GET /System/Logs` and downloadable from the dashboard, which is the
    /// whole point of the C# comment on that line ("let's put it in the log
    /// directory").
    pub log_dir: PathBuf,
    /// The process working directory, if any (`workingDirectory`).
    pub working_dir: Option<PathBuf>,
    /// Environment variables for the ffmpeg child, from the hardware input
    /// arguments. Empty for every path that configures itself by argument.
    pub env: Vec<(String, String)>,
    /// The accelerator this job runs on, for the dashboard's transcode panel.
    pub hardware_acceleration_type: HardwareAccelerationType,
    /// The authenticated user the job is for, from the authorization and
    /// never the query; `None` for a userless API key. The per-user cap counts
    /// by it, and only this user's idle jobs from the same device (the state's
    /// `DeviceId`) are evicted for this job.
    pub user_id: Option<uuid::Uuid>,
    /// The live stream opened for this start, which the job holds until its
    /// ffmpeg exits. `None` when the request named the stream it reads, which
    /// the session layer releases, or reads none.
    pub live_stream: Option<HeldLiveStream>,
    /// Whether the planner actually allowed hardware encoding for this job
    /// (the persisted switch plus the source's video type).
    pub enable_hardware_encoding: bool,
}

/// Records the current job's startup metadata and returns its display label.
fn trace_transcode_start(program: &str, state: &EncodingJobInfo, arguments: &[String]) -> String {
    // Identify the job on its span (inherited by every event below) and log
    // the start; the full ffmpeg arg vector is diagnostic but verbose → debug.
    let job_span = tracing::Span::current();
    job_span.record(
        "play_session_id",
        state.play_session_id.as_deref().unwrap_or(""),
    );
    job_span.record("device_id", state.device_id.as_deref().unwrap_or(""));
    // What the job is playing, in operator terms ("Library / Series -
    // Episode") — every event under this span names the media, not just ids.
    let display = state.display.label();
    if !display.is_empty() {
        job_span.record("playing", display.as_str());
    }
    tracing::info!(
        transcode_type = ?state.transcoding_type,
        program = %program,
        args = arguments.len(),
        "transcode job starting"
    );
    tracing::debug!(ffmpeg_args = ?shown_arguments(arguments), "ffmpeg arguments");
    display
}

/// What a starting job is doing, for the session layer. Port of the
/// `TranscodingInfo` literal in `TranscodeManager.ReportTranscodingProgress`.
///
/// Startup publishes the known fields immediately. The stderr statistics pump
/// fills framerate, completion and bitrate as ffmpeg reports them.
fn transcoding_info(
    state: &EncodingJobInfo,
    hardware_acceleration_type: HardwareAccelerationType,
) -> TranscodingInfo {
    let bitrate = match (state.output_video_bitrate, state.output_audio_bitrate) {
        (None, None) => None,
        (v, a) => Some(v.unwrap_or(0).saturating_add(a.unwrap_or(0))),
    };
    TranscodingInfo {
        audio_codec: state.actual_output_audio_codec().map(str::to_owned),
        video_codec: state.actual_output_video_codec().map(str::to_owned),
        container: state.output_container.clone(),
        // "Direct" is about the STREAM, not the container: a copied stream is
        // being remuxed, not transcoded, even though a job exists for it.
        is_video_direct: EncodingJobInfo::is_copy_codec(state.output_video_codec.as_deref()),
        is_audio_direct: EncodingJobInfo::is_copy_codec(state.output_audio_codec.as_deref()),
        bitrate,
        framerate: None,
        completion_percentage: None,
        width: state.output_width(),
        height: state.output_height(),
        audio_channels: state.output_audio_channels,
        hardware_acceleration_type: Some(hardware_acceleration_type),
        transcode_reasons: ferrofin_model::session::transcode_reason_list(state.transcode_reasons),
    }
}

/// The kill-timer duration for a progressive stream, in milliseconds.
///
/// Port of the `timerDuration = 10000` default in `TranscodeManager.PingTimer`.
/// Progressive streams stop reliably on their own, so this is the short window.
pub const PROGRESSIVE_PING_TIMEOUT_MS: i64 = 10_000;

/// The kill-timer duration for a segmented (HLS/DASH) stream, in milliseconds.
///
/// Port of the `timerDuration = 60000` HLS branch in `TranscodeManager.PingTimer`.
pub const HLS_PING_TIMEOUT_MS: i64 = 60_000;

/// Receives progress reports and job teardown notifications.
///
/// Port of the `ISessionManager`/`ReportTranscodingProgress` call-outs and the
/// `DeletePartialStreamFiles` file cleanup; behind a seam because the session
/// layer and the filesystem are not part of this crate. All un-mockable
/// side effects (session messaging, deleting partial files) live here so the
/// registry stays pure and testable.
#[async_trait]
pub trait SessionReporter: Send + Sync {
    /// Reports `progress` for `job` to the session layer.
    ///
    /// Port of `ReportTranscodingProgress`.
    async fn report_progress(&self, job: &TranscodingJobHandle, progress: TranscodingProgress);

    /// Publishes what a starting job is doing, so the dashboard can show it.
    ///
    /// Port of the `ReportTranscodingInfo` call inside
    /// `TranscodeManager.ReportTranscodingProgress`. Upstream only reaches that
    /// from its ffmpeg progress reader, so a job reporting no progress never
    /// appears at all. The runtime publishes startup details here and updates
    /// them when stderr statistics provide framerate and completion values.
    async fn report_started(&self, job: &TranscodingJobHandle, info: TranscodingInfo);

    /// Tells the session layer that `job`'s ffmpeg never started, so its
    /// device stops showing the transcode [`Self::report_started`] published.
    ///
    /// Port of the `ClearTranscodingInfo(state.Request.DeviceId)` in
    /// `TranscodeManager.OnTranscodeFailedToStart`.
    async fn on_job_failed_to_start(&self, job: &TranscodingJobHandle);

    /// Tears a killed `job` down, deleting its partial output when
    /// `delete_files` is set.
    ///
    /// Port of the `KillTranscodingJob` tail (`Stop` +
    /// `DeletePartialStreamFiles` + a conditional
    /// `CloseLiveStreamIfNeededAsync(job.LiveStreamId, job.PlaySessionId)`).
    ///
    /// `close_live_stream` is upstream's own parameter and is INDEPENDENT of
    /// `delete_files`: only the idle reaper passes it (the abandoned client that
    /// will never report a stop). A seek restart and an explicit stop both pass
    /// `false` — the first is about to re-open ffmpeg on the same tuner, and the
    /// second releases through the session layer instead.
    async fn on_job_killed(
        &self,
        job: &TranscodingJobHandle,
        delete_files: bool,
        close_live_stream: bool,
    );
}

/// Forwards through a shared handle, so a composition root can pick its
/// reporter at runtime (`Arc<dyn SessionReporter>`) and still satisfy the
/// manager's `S: SessionReporter` bound.
#[async_trait]
impl<S: SessionReporter + ?Sized> SessionReporter for std::sync::Arc<S> {
    async fn report_progress(&self, job: &TranscodingJobHandle, progress: TranscodingProgress) {
        (**self).report_progress(job, progress).await;
    }

    async fn report_started(&self, job: &TranscodingJobHandle, info: TranscodingInfo) {
        (**self).report_started(job, info).await;
    }

    async fn on_job_failed_to_start(&self, job: &TranscodingJobHandle) {
        (**self).on_job_failed_to_start(job).await;
    }

    async fn on_job_killed(
        &self,
        job: &TranscodingJobHandle,
        delete_files: bool,
        close_live_stream: bool,
    ) {
        (**self)
            .on_job_killed(job, delete_files, close_live_stream)
            .await;
    }
}

/// A [`SessionReporter`] that does nothing (for tests / progressive-only hosts).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopSessionReporter;

#[async_trait]
impl SessionReporter for NoopSessionReporter {
    async fn report_progress(&self, _job: &TranscodingJobHandle, _progress: TranscodingProgress) {}
    async fn report_started(
        &self,
        _job: &TranscodingJobHandle,
        _info: ferrofin_model::session::TranscodingInfo,
    ) {
    }
    async fn on_job_failed_to_start(&self, _job: &TranscodingJobHandle) {}
    async fn on_job_killed(
        &self,
        _job: &TranscodingJobHandle,
        _delete_files: bool,
        _close_live_stream: bool,
    ) {
    }
}

/// `DeletePartialStreamFiles` gives up after this many attempts (its
/// `retryCount >= 10` guard).
const PARTIAL_FILES_ATTEMPTS: u32 = 10;

/// The wait before the first attempt: `KillTranscodingJob` calls
/// `DeletePartialStreamFiles(…, 0, 1500)`.
const PARTIAL_FILES_FIRST_DELAY: Duration = Duration::from_millis(1500);

/// The wait before each retry: `DeletePartialStreamFiles` recurses with
/// `delayMs: 500`.
const PARTIAL_FILES_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Why one attempt at deleting a killed job's partial files left some behind.
#[derive(Debug, thiserror::Error)]
pub enum PartialFilesError {
    /// The job's directory could not be listed (`GetFilePaths` threw).
    #[error("listing the transcode directory failed: {0}")]
    Listing(#[source] std::io::Error),
    /// Some of the job's files could not be deleted (the `AggregateException`
    /// `DeleteHlsPartialStreamFiles` throws).
    #[error("{failed} file(s) could not be deleted, the first {}: {first}", path.display())]
    Files {
        /// How many of the job's files are left.
        failed: usize,
        /// The first of them.
        path: PathBuf,
        /// Its error.
        #[source]
        first: std::io::Error,
    },
}

/// Deletes a killed job's partial files from its cache directory, one attempt.
///
/// Port of `DeleteHlsPartialStreamFiles`, for both job types: every file in
/// `output_dir` whose name contains the playlist stem is removed, which takes
/// a progressive job's trimmed subtitle copy along with its output. Behind a
/// seam so kill/cleanup stays unit-testable against a temp dir without
/// touching a real transcode cache. The teardown runs each attempt on the
/// blocking pool (hence `'static`) and retries as `DeletePartialStreamFiles`
/// does.
pub trait FileCleaner: Send + Sync + 'static {
    /// Deletes every file in `output_dir` whose filename contains
    /// `playlist_stem` (case-insensitively), going on past a file it cannot
    /// delete. Port of `DeleteHlsPartialStreamFiles`.
    ///
    /// # Errors
    ///
    /// [`PartialFilesError::Listing`] when the directory cannot be listed, and
    /// [`PartialFilesError::Files`] when any matching file is left.
    fn delete_partial_stream_files(
        &self,
        output_dir: &Path,
        playlist_stem: &str,
    ) -> Result<(), PartialFilesError>;
}

/// The real [`FileCleaner`]: deletes files with `std::fs`.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsFileCleaner;

impl FileCleaner for FsFileCleaner {
    fn delete_partial_stream_files(
        &self,
        output_dir: &Path,
        playlist_stem: &str,
    ) -> Result<(), PartialFilesError> {
        let stem_lower = playlist_stem.to_ascii_lowercase();
        let mut failed = 0;
        let mut first = None;
        for entry in std::fs::read_dir(output_dir).map_err(PartialFilesError::Listing)? {
            let entry = entry.map_err(PartialFilesError::Listing)?;
            // `GetFilePaths` lists files only.
            if entry.file_type().is_ok_and(|kind| kind.is_dir())
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains(&stem_lower)
            {
                continue;
            }
            let path = entry.path();
            tracing::debug!(path = %path.display(), "deleting HLS file");
            match std::fs::remove_file(&path) {
                // `File.Delete` succeeds on a file already gone.
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    // Upstream logs each one at Error; one line per segment is
                    // too many, so the attempt's summary carries the count.
                    tracing::debug!(path = %path.display(), %error, "deleting HLS file failed");
                    failed += 1;
                    first.get_or_insert((path, error));
                }
                _ => {}
            }
        }
        first.map_or(Ok(()), |(path, first)| {
            Err(PartialFilesError::Files {
                failed,
                path,
                first,
            })
        })
    }
}

/// Whether `DeletePartialStreamFiles` retries after `error`: only an
/// `IOException` does. Listing the HLS directory and deleting the progressive
/// output throw one; a failed HLS file lands in an `AggregateException`, which
/// is not one, and a progressive job lists no directory (its `File.Exists`
/// throws nothing). Access denied (`EACCES`, `EPERM`) is .NET's
/// `UnauthorizedAccessException`, not an `IOException` either.
fn partial_files_retry(job_type: TranscodingJobType, error: &PartialFilesError) -> bool {
    let (PartialFilesError::Listing(io) | PartialFilesError::Files { first: io, .. }) = error;
    io.kind() != std::io::ErrorKind::PermissionDenied
        && matches!(
            (error, job_type),
            (PartialFilesError::Listing(_), TranscodingJobType::Hls)
                | (
                    PartialFilesError::Files { .. },
                    TranscodingJobType::Progressive
                )
        )
}

/// Deletes a killed job's partial files, waiting and retrying as
/// `DeletePartialStreamFiles` does: [`PARTIAL_FILES_FIRST_DELAY`] before the
/// first attempt, [`PARTIAL_FILES_RETRY_DELAY`] before each retry, at most
/// [`PARTIAL_FILES_ATTEMPTS`] attempts. Each attempt runs on the blocking pool.
///
/// Upstream logs every failed attempt at Error. Here a failure that will be
/// retried is a `warn!` and only the last one an `error!` (LOGGING.md rules 1
/// and 2).
///
/// An attempt is skipped, and the deletion ends, when a job in `jobs` has the
/// killed job's output path: a request for the same stream started it during
/// the wait, and the files are its own now. Its own deletion takes them when it
/// is stopped, else the transcode-directory cleanup does (gl-1876). Upstream
/// deletes them from under it.
async fn delete_partial_stream_files<C: FileCleaner>(
    cleaner: std::sync::Arc<C>,
    jobs: std::sync::Weak<Mutex<Vec<RegisteredJob>>>,
    handle: TranscodingJobHandle,
    output_dir: PathBuf,
    stem: String,
) {
    let play_session_id = handle.play_session_id.as_deref().unwrap_or("");
    let mut delay = PARTIAL_FILES_FIRST_DELAY;
    for attempt in 1..=PARTIAL_FILES_ATTEMPTS {
        tracing::info!(path = %handle.path, play_session_id, attempt, "deleting partial stream file(s)");
        tokio::time::sleep(delay).await;
        delay = PARTIAL_FILES_RETRY_DELAY;
        // shortcut: a job registering between this check and the listing, or the
        // subtitle copy a progressive restart cuts before it registers, can still
        // lose its files; close that only if it is seen, since holding the lock
        // across the listing would stall the registry on the filesystem.
        let taken = jobs.upgrade().is_some_and(|jobs| {
            // A poisoned registry still lists its jobs; the teardown must not
            // panic here, before the session layer hears of the kill.
            jobs.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|job| job.handle.path.eq_ignore_ascii_case(&handle.path))
        });
        if taken {
            tracing::info!(path = %handle.path, play_session_id, attempt, "a new transcode job took the output; its partial stream file(s) are left to it");
            return;
        }
        let (cleaner, dir, stem, span) = (
            std::sync::Arc::clone(&cleaner),
            output_dir.clone(),
            stem.clone(),
            tracing::Span::current(),
        );
        let error = match tokio::task::spawn_blocking(move || {
            span.in_scope(|| cleaner.delete_partial_stream_files(&dir, &stem))
        })
        .await
        {
            Ok(Ok(())) => return,
            // `DeleteProgressivePartialStreamFiles` checks `File.Exists`, which
            // is false when the directory is gone: nothing to delete.
            Ok(Err(PartialFilesError::Listing(error)))
                if handle.job_type == TranscodingJobType::Progressive
                    && error.kind() == std::io::ErrorKind::NotFound =>
            {
                return;
            }
            Ok(Err(error)) => error,
            Err(error) => {
                tracing::error!(path = %handle.path, play_session_id, %error, "deleting partial stream file(s) failed");
                return;
            }
        };
        if attempt < PARTIAL_FILES_ATTEMPTS && partial_files_retry(handle.job_type, &error) {
            tracing::warn!(path = %handle.path, play_session_id, attempt, %error, "deleting partial stream file(s) failed; retrying");
        } else {
            tracing::error!(path = %handle.path, play_session_id, attempt, %error, "deleting partial stream file(s) failed");
            return;
        }
    }
}

/// What a teardown does with the job's partial output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartialFiles {
    /// Kept (`delete_files = false`).
    Keep,
    /// Deleted before the teardown returns, as `KillTranscodingJob` awaits
    /// `DeletePartialStreamFiles`, unless a job takes the output meanwhile
    /// (gl-1876).
    Delete,
    /// Deleted on a task of its own once the job is stopped, so the
    /// teardown's caller does not wait out the deletion's delays; the session
    /// layer hears of the kill before the files go, where `KillTranscodingJob`
    /// closes the live stream after them. A job that takes the output
    /// meanwhile keeps the files (gl-1876). Carries the deletion trace's
    /// `trigger` (LOGGING.md §4).
    DeleteDetached(&'static str),
}

/// The live half of a job spawned by `start_ffmpeg`: the process handle plus the
/// cache-directory metadata kill/cleanup needs.
///
/// Owned only inside the impl (never exposed through `ferrofin-traits`). Port of
/// the ffmpeg-`Process` + output-path members of the C# `TranscodingJob`.
struct RunningJob {
    /// The live process handle.
    child: std::sync::Arc<dyn TranscodeChild>,
    /// Encoded statistics and actual HTTP download progress.
    progress: std::sync::Arc<Mutex<super::throttler::ThrottleProgress>>,
    /// Serializes timer commands with teardown.
    controller: std::sync::Arc<tokio::sync::Mutex<ThrottleController>>,
    /// Known source runtime and the current job's seek offset.
    run_time_ticks: Option<i64>,
    start_time_ticks: Option<i64>,
    /// The rolling deletion timer, canceled when this job is removed.
    segment_cleaner: Option<super::segment_cleaner::SegmentCleanerTask>,
    /// Dashboard details updated by stderr statistics.
    info: TranscodingInfo,
    /// Per-segment end-position tracking for the segment cleaner (replaces the
    /// old division-by-segment-length estimate that deleted ahead on MKV remux).
    served_segments: std::sync::Arc<Mutex<std::collections::HashMap<i64, i64>>>,
    /// The segment cache directory to purge on kill (`DeleteHlsPartialStreamFiles`).
    output_dir: PathBuf,
    /// The `.m3u8`/output path whose stem selects the files to delete.
    playlist_path: PathBuf,
    /// The segment file extension (e.g. `.ts`), which names the segment file
    /// `wait_for_segment` waits for.
    segment_extension: String,
    /// The first segment this job's ffmpeg writes: its `-start_number`, or the
    /// hls muxer's default 0. Segments below it, or past a gap in its run, are
    /// an earlier job's (gl-52).
    start_number: i32,
    /// Where this job's ffmpeg stderr is being written — inside the server's
    /// log directory, so a diagnostic can name a file the operator can actually
    /// fetch from `GET /System/Logs/Log`.
    log_path: PathBuf,
    /// The `FerrofinTranscodeJobs` ownership row this job holds on PostgreSQL;
    /// `None` on SQLite or in registry-only tests.
    ownership: Option<OwnedTranscode>,
    /// DT-11 metrics tracker for this job's gauges and start latency.
    metrics: Option<JobTracker>,
    /// When [`Self::ownership`] last renewed.
    last_heartbeat: Instant,
    /// The highest segment number this generation committed under its fence.
    published_segment: i64,
}

impl RunningJob {
    fn new(
        child: Box<dyn TranscodeChild>,
        state: &EncodingJobInfo,
        output_dir: PathBuf,
        playlist_path: PathBuf,
        segment_extension: String,
        log_path: PathBuf,
        hardware_acceleration_type: HardwareAccelerationType,
    ) -> Self {
        Self {
            child: std::sync::Arc::from(child),
            progress: std::sync::Arc::new(
                Mutex::new(super::throttler::ThrottleProgress::default()),
            ),
            controller: std::sync::Arc::new(tokio::sync::Mutex::new(ThrottleController {
                keys: None,
                timed: false,
                next_tick: Instant::now() + super::throttler::THROTTLE_INTERVAL,
                paused: false,
                stopped: false,
                last_progress: None,
                size_failure: None,
                panicked: false,
            })),
            run_time_ticks: state.run_time_ticks,
            start_time_ticks: state.base_request.start_time_ticks,
            segment_cleaner: None,
            info: transcoding_info(state, hardware_acceleration_type),
            served_segments: std::sync::Arc::new(Mutex::new(std::collections::HashMap::new())),
            output_dir,
            playlist_path,
            segment_extension,
            // `start_ffmpeg` sets it from the job's arguments.
            start_number: 0,
            log_path,
            ownership: None,
            metrics: None,
            last_heartbeat: Instant::now(),
            published_segment: -1,
        }
    }
}

/// The first segment an HLS ffmpeg writes: the value of its `-start_number`,
/// or the hls muxer's default 0.
fn hls_start_number(arguments: &[String]) -> i32 {
    arguments
        .windows(2)
        .find(|pair| pair[0] == "-start_number")
        .and_then(|pair| pair[1].parse().ok())
        .unwrap_or(0)
}

/// Points an HLS job's ffmpeg at its generation's staging directory instead of
/// the planned single-process paths.
///
/// Only the output side moves: `-hls_segment_filename` keeps its file name and
/// gains the staging directory, and the playlist (the last argument) becomes
/// the generation's. `-hls_base_url` already names the client route by stem,
/// and `-hls_fmp4_init_filename` is relative to the playlist, so both follow
/// without a rewrite. Inputs are untouched.
fn redirect_hls_output(
    arguments: &mut [String],
    canonical: &Path,
    staging: &Path,
    writer_playlist: &Path,
) {
    if let Some(index) = arguments
        .iter()
        .position(|argument| argument == "-hls_segment_filename")
        && let Some(value) = arguments.get_mut(index + 1)
        && let Some(name) = Path::new(value).file_name()
    {
        *value = staging.join(name).to_string_lossy().into_owned();
    }
    if let Some(last) = arguments.last_mut()
        && Path::new(last) == canonical
    {
        *last = writer_playlist.to_string_lossy().into_owned();
    }
}

/// Makes a re-acquired HLS generation start numbering at its resume cursor,
/// injecting `-start_number` when the plan did not emit one (or raising one
/// below the cursor). Segments below the cursor must never be rewritten (D4).
fn set_hls_start_number(arguments: &mut Vec<String>, start: i64, canonical: &Path) {
    if start <= 0 {
        return;
    }
    if let Some(index) = arguments
        .iter()
        .position(|argument| argument == "-start_number")
    {
        if let Some(value) = arguments.get_mut(index + 1) {
            let current = value.parse::<i64>().unwrap_or(0);
            if current < start {
                *value = start.to_string();
            }
        }
        return;
    }
    if arguments
        .last()
        .is_some_and(|last| Path::new(last) == canonical)
    {
        let at = arguments.len().saturating_sub(1);
        arguments.splice(at..at, ["-start_number".to_owned(), start.to_string()]);
    }
}

/// Whether the planned encoder arguments select a hardware video encoder
/// (`_qsv`, `_vaapi`, `_nvenc`) for placement's hardware-slot accounting.
fn uses_hardware_encoder(arguments: &[String]) -> bool {
    arguments
        .windows(2)
        .filter(|pair| pair[0] == "-c:v" || pair[0] == "-vcodec")
        .any(|pair| {
            ["_qsv", "_vaapi", "_nvenc"]
                .iter()
                .any(|suffix| pair[1].ends_with(suffix))
        })
}

/// The whole segments in `dir` numbered after `after`, sorted by number.
///
/// `-hls_flags temp_file` gives a segment its final `{stem}{n}{ext}` name only
/// once it is complete, so a file listed here is whole. A `.tmp` still being
/// written and the fMP4 init (`{stem}-1.{ext}`, a negative index) are skipped.
fn complete_segments(dir: &Path, stem: &str, ext: &str, after: i64) -> Vec<(i64, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut segments: Vec<(i64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let number = name.strip_prefix(stem)?.strip_suffix(ext)?;
            let index: i64 = number.parse().ok()?;
            (index > after).then(|| (index, entry.path()))
        })
        .collect();
    segments.sort_by_key(|(index, _)| *index);
    segments
}

/// Flushes `segments`, their generation init (when present) and their
/// directory `dir` to stable storage, so the fenced commit that follows never
/// names a file a crash can still truncate (D5).
fn sync_segments(
    segments: &[(i64, PathBuf)],
    init: Option<&Path>,
    dir: &Path,
) -> std::io::Result<()> {
    for (_, path) in segments {
        std::fs::File::open(path)?.sync_all()?;
    }
    if let Some(init) = init
        && init.exists()
    {
        std::fs::File::open(init)?.sync_all()?;
    }
    std::fs::File::open(dir)?.sync_all()
}

/// The private playlist path ffmpeg writes while running; the served playlist
/// is published from it atomically only after the fenced commit.
fn ffmpeg_writer_playlist(staging: &Path, stem: &str) -> PathBuf {
    staging.join(format!(".ffmpeg-{stem}.m3u8"))
}

/// Publishes a generation's playlist atomically: copies ffmpeg's writer
/// playlist to a sibling temp file, fsyncs it, renames it over `playlist`, and
/// fsyncs the directory. A reader never sees a half-written `.m3u8`.
///
/// Fake transcode tests write `playlist` directly without a writer temp; in
/// that case it is already the published file and is left as is.
fn publish_playlist_atomic(staging: &Path, stem: &str, playlist: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    let writer = ffmpeg_writer_playlist(staging, stem);
    let bytes = match std::fs::read(&writer) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let temp = staging.join(format!(".publish-{stem}.m3u8.tmp"));
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, playlist)?;
    std::fs::File::open(staging)?.sync_all()
}

/// Finds segment `index` in a generation directory older than `current_fence`
/// for `output_id`, newest fence first.
fn find_older_generation_segment(
    root: &Path,
    output_id: &str,
    current_fence: i64,
    playlist_file: &Path,
    index: i32,
    ext: &str,
) -> Option<PathBuf> {
    let mut generations: Vec<(i64, PathBuf)> = std::fs::read_dir(root.join(output_id))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let fence = TranscodeGeneration::fence_from_name(name.to_str()?)?;
            (fence < current_fence).then(|| (fence, entry.path()))
        })
        .collect();
    generations.sort_by_key(|generation| std::cmp::Reverse(generation.0));
    for (_, directory) in generations {
        let path = segment_path(&directory.join(playlist_file), index, ext);
        if path.try_exists().unwrap_or(false) {
            return Some(path);
        }
    }
    None
}

/// Per-job control state, serialized with teardown.
#[allow(clippy::struct_excessive_bools)] // independent flags, not one state machine
struct ThrottleController {
    keys: Option<super::throttler::PauseKeys>,
    /// Whether this job was eligible and live when its timer was armed. Only
    /// such a job may adopt keys the startup probe publishes later.
    timed: bool,
    next_tick: Instant,
    paused: bool,
    stopped: bool,
    last_progress: Option<super::progress::FfmpegProgress>,
    /// The progressive output-size failure last logged at `warn`; cleared by a
    /// successful read.
    size_failure: Option<String>,
    /// Whether this job's controls step has panicked before, so a repeat
    /// logs at `debug`.
    panicked: bool,
}

impl ThrottleController {
    /// The progressive output's size on disk, or `None` when it cannot be read,
    /// which stops throttling the job (a paused job resumes).
    ///
    /// Every due timer reads it, so a failure is logged at `warn` the first time
    /// it is seen and at `debug` while it repeats (LOGGING.md §1), as
    /// [`EncodingOptionsReader`](crate::configuration::reader::EncodingOptionsReader)
    /// does for the settings read. A successful read re-arms the warning. The
    /// read runs on the blocking pool, never inline on a runtime worker.
    async fn output_length(&mut self, path: &str) -> Option<i64> {
        match tokio::fs::metadata(path).await {
            Ok(metadata) => {
                self.size_failure = None;
                Some(i64::try_from(metadata.len()).unwrap_or(i64::MAX))
            }
            Err(error) => {
                let error = error.to_string();
                if self.size_failure.as_ref() == Some(&error) {
                    tracing::debug!(path, %error, "cannot read the progressive transcode's output size");
                } else {
                    tracing::warn!(path, %error, "cannot read the progressive transcode's output size; not throttling it until it can be read");
                    self.size_failure = Some(error);
                }
                None
            }
        }
    }

    /// The job's pause keys, adopting ones the startup probe published after
    /// its timer was armed. A job that never got a timer (ineligible) never
    /// adopts keys.
    fn keys_now(
        &mut self,
        slot: &super::throttler::PauseKeySlot,
    ) -> Option<super::throttler::PauseKeys> {
        if self.keys.is_none() && self.timed {
            self.keys = slot.get();
        }
        self.keys
    }
}

/// The response-body lifetime keeps the producing job alive and records reads.
struct DownloadObserver<S: SessionReporter, C: FileCleaner> {
    manager: std::sync::Weak<TranscodeManagerImpl<S, C>>,
    handle: TranscodingJobHandle,
    child: std::sync::Arc<dyn TranscodeChild>,
    progress: std::sync::Arc<Mutex<super::throttler::ThrottleProgress>>,
    ending_ticks: Option<i64>,
    segment_index: Option<i64>,
    served_segments: std::sync::Arc<Mutex<std::collections::HashMap<i64, i64>>>,
    completed: std::sync::atomic::AtomicBool,
}

impl<S: SessionReporter, C: FileCleaner> ferrofin_traits::media_encoding::TranscodeStreamProgress
    for DownloadObserver<S, C>
{
    fn add_bytes(&self, bytes: usize) {
        if self.handle.job_type == TranscodingJobType::Progressive {
            let mut progress = self.progress.lock().expect("progress lock poisoned");
            progress.bytes_downloaded = progress
                .bytes_downloaded
                .saturating_add(i64::try_from(bytes).unwrap_or(i64::MAX));
        }
    }

    fn complete(&self) {
        if !self
            .completed
            .swap(true, std::sync::atomic::Ordering::SeqCst)
            && let Some(ending_ticks) = self.ending_ticks
        {
            let mut progress = self.progress.lock().expect("progress lock poisoned");
            progress.download_position_ticks = Some(
                progress
                    .download_position_ticks
                    .unwrap_or(ending_ticks)
                    .max(ending_ticks),
            );
            if let Some(idx) = self.segment_index
                && idx >= 0
            {
                self.served_segments
                    .lock()
                    .expect("served_segments lock poisoned")
                    .insert(idx, ending_ticks);
            }
        }
    }

    fn has_exited(&self) -> bool {
        self.child.has_exited()
    }

    fn is_progressive(&self) -> bool {
        self.handle.job_type == TranscodingJobType::Progressive
    }
}

impl<S: SessionReporter, C: FileCleaner> Drop for DownloadObserver<S, C> {
    fn drop(&mut self) {
        ferrofin_traits::media_encoding::TranscodeStreamProgress::complete(self);
        let Some(manager) = self.manager.upgrade() else {
            return;
        };
        let mut jobs = manager.jobs.lock().expect("jobs lock poisoned");
        if let Some(job) = jobs.iter_mut().find(|job| {
            job.running
                .as_ref()
                .is_some_and(|running| std::sync::Arc::ptr_eq(&running.progress, &self.progress))
        }) {
            job.active_request_count = (job.active_request_count - 1).max(0);
            job.last_activity = Instant::now();
        }
    }
}

/// A registered transcode job: its identifying [`TranscodingJobHandle`] plus the
/// mutable bookkeeping the registry tracks.
#[allow(
    clippy::struct_excessive_bools,
    reason = "paused, encodes, superseded and attached are independent flags, not one state machine"
)]
struct RegisteredJob {
    handle: TranscodingJobHandle,
    /// The playing media in operator terms (`TranscodeDisplayNames::label`),
    /// so kill/reap logs name what died; empty when never resolved.
    display: String,
    is_user_paused: bool,
    ping_timeout_ms: i64,
    /// Number of active output requests (`ActiveRequestCount`); a job with zero
    /// begins its idle countdown toward kill.
    active_request_count: i32,
    /// When this job last showed signs of a consumer: registration, a
    /// begin/end request, or a session ping. The idle reaper kills a job with
    /// no active requests once this is older than [`Self::ping_timeout_ms`].
    last_activity: std::time::Instant,
    /// The live process + cache metadata when this job was spawned via
    /// `start_ffmpeg`; `None` for registry-only jobs (lookup tests).
    running: Option<RunningJob>,
    /// The user the job transcodes for (its handle's), counted against
    /// [`TranscodeLimits::per_user`]; `None` for a userless API key and for a
    /// registry-only job registered without one.
    user_id: Option<uuid::Uuid>,
    /// Whether the job re-encodes any stream, so a [`TranscodeLimits`] cap
    /// counts it ([`EncodingJobInfo::encodes_any_stream`]).
    encodes: bool,
    /// Whether its ffmpeg was stopped for a later start of its play session
    /// ([`TranscodeManagerImpl::supersede`]): it stays as the owner of the
    /// files it wrote.
    superseded: bool,
    /// The live stream opened for this job, held from its registration until
    /// its ffmpeg exits (`OnFfMpegProcessExited`'s `state.Dispose()`).
    live_stream: Option<HeldLiveStream>,
    /// Whether this entry only follows another pod's owned job (no local
    /// process): its waits watch the shared generation instead of a child.
    attached: bool,
    /// The generation an attached entry follows, when known.
    attached_generation: Option<TranscodeGeneration>,
}

impl RegisteredJob {
    /// Lets go of the live stream opened for this job, and of the source that
    /// reads it: a later request must not read a stream nobody holds for it.
    fn take_live_stream(&mut self) -> Option<HeldLiveStream> {
        let held = self.live_stream.take()?;
        self.handle.media_source = None;
        Some(held)
    }

    fn ping_timeout_for(job_type: TranscodingJobType) -> i64 {
        match job_type {
            TranscodingJobType::Progressive => PROGRESSIVE_PING_TIMEOUT_MS,
            TranscodingJobType::Hls | TranscodingJobType::Dash => HLS_PING_TIMEOUT_MS,
        }
    }

    /// Whether a [`TranscodeLimits`] cap counts this job: it re-encodes and its
    /// process has not exited. A job still starting counts.
    fn holds_transcode_slot(&self) -> bool {
        self.encodes
            && !self.attached
            && self
                .running
                .as_ref()
                .is_none_or(|running| !running.child.has_exited())
    }

    /// Whether this job may be killed to admit another of `user`'s from
    /// `device`: it is that user's, from that device (its `DeviceId`, ignoring
    /// ASCII case as the kill-by-device path does; upstream's
    /// `KillTranscodingJobs` uses `OrdinalIgnoreCase`), it holds a slot, and
    /// nobody is reading from it right now. A job still starting has its start
    /// as a consumer, unless the client hung up on that start.
    fn is_evictable_for(&self, user: uuid::Uuid, device: &str) -> bool {
        self.user_id == Some(user)
            && self
                .handle
                .device_id
                .as_deref()
                .is_some_and(|own| own.eq_ignore_ascii_case(device))
            && self.active_request_count <= 0
            && self.holds_transcode_slot()
    }
}

/// Makes room in `jobs` for one more re-encoding job of `user` from `device`,
/// the request's `DeviceId`: `Ok(None)` when there is room, the job taken out
/// to make it, or the cap that refuses it.
///
/// One job is always enough, since every job counted came through here. It is
/// the longest-idle job of the same user on the same device, so "next episode"
/// works while the last episode's job waits for its ping timeout. Another
/// device's job is never taken: an idle job is not always abandoned, since an
/// HLS player between two segment requests has no active request either, and
/// ending it would have that player's next segment restart it and end this
/// job in turn. That start is refused instead, until a job ends. A start
/// without a user or without a device has no idle job to give up.
fn take_job_to_admit(
    jobs: &mut Vec<RegisteredJob>,
    limits: TranscodeLimits,
    user: Option<uuid::Uuid>,
    device: Option<&str>,
) -> Result<Option<RegisteredJob>, TranscodeRefused> {
    let running = |user: Option<uuid::Uuid>| {
        jobs.iter()
            .filter(|job| job.holds_transcode_slot() && (user.is_none() || job.user_id == user))
            .count()
    };
    let server_full = TranscodeLimits::is_full(limits.server, running(None));
    let user_full = user.is_some() && TranscodeLimits::is_full(limits.per_user, running(user));
    if !server_full && !user_full {
        return Ok(None);
    }
    let device = device.filter(|device| !device.is_empty());
    let longest_idle = user.zip(device).and_then(|(user, device)| {
        jobs.iter()
            .enumerate()
            .filter(|(_, job)| job.is_evictable_for(user, device))
            .min_by_key(|(_, job)| job.last_activity)
            .map(|(index, _)| index)
    });
    match longest_idle {
        Some(index) => Ok(Some(jobs.remove(index))),
        None if user_full => Err(TranscodeRefused::User),
        None => Err(TranscodeRefused::Server),
    }
}

/// Whether `KillTranscodingJobs(deviceId, playSessionId, _)` selects `job`: by
/// its play session, or by its device when `play_session_id` is blank.
///
/// No `device_id` is a request without a `DeviceId`: it selects the jobs
/// without one, as upstream's `string.Equals(deviceId, j.DeviceId)` is true
/// of two nulls. Only a start passes it (owner decision 2026-11-24). The stop
/// routes name a device, as upstream's require one, and select no such job.
fn kill_selects(
    job: &TranscodingJobHandle,
    device_id: Option<&str>,
    play_session_id: Option<&str>,
) -> bool {
    match (play_session_id, device_id) {
        (Some(psid), _) if !psid.trim().is_empty() => job
            .play_session_id
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case(psid)),
        (_, Some(device)) => job
            .device_id
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case(device)),
        // A blank one is none: the binder reads an empty `DeviceId` as null.
        (_, None) => job.device_id.as_deref().is_none_or(|d| d.trim().is_empty()),
    }
}

/// One due ownership heartbeat: the job handle and its held row.
type OwnershipHeartbeat = (TranscodingJobHandle, OwnedTranscode);

/// One local job being stopped for a drain before the ownership handoff.
type LocalDrainJob = (
    TranscodingJobHandle,
    std::sync::Arc<dyn TranscodeChild>,
    std::sync::Arc<tokio::sync::Mutex<ThrottleController>>,
    Option<HeldLiveStream>,
);

/// The `ferrofin-traits` [`TranscodeManager`] implementation plus `StartFfMpeg`.
///
/// Generic over the [`SessionReporter`] and [`FileCleaner`] seams. Owns the
/// active-job list, spawns transcodes through a [`SegmentTranscoder`], and tears
/// them down on kill.
pub struct TranscodeManagerImpl<S: SessionReporter, C: FileCleaner = FsFileCleaner> {
    /// Shared, weakly, with each partial-file deletion, which leaves an output
    /// a job started since the kill alone.
    jobs: std::sync::Arc<Mutex<Vec<RegisteredJob>>>,
    reporter: S,
    file_cleaner: std::sync::Arc<C>,
    encoding_config:
        Option<std::sync::Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>>,
    /// The throttle's reads of `encoding_config`, which report a document
    /// that cannot be read once rather than on every due timer.
    throttle_options: crate::configuration::EncodingOptionsReader,
    pause_keys: super::throttler::PauseKeySlot,
    /// The caps on concurrent re-encoding jobs; off unless
    /// [`Self::with_transcode_limits`] sets them.
    limits: TranscodeLimits,
    /// The shared transcode ownership table on PostgreSQL; `None` on SQLite.
    ownership: Option<std::sync::Arc<TranscodeOwnership>>,
    /// Set when a drain begins: the controls loop stops heartbeating and no
    /// local process may publish after the handoff.
    quiesced: std::sync::atomic::AtomicBool,
    /// Serialises publish passes: two concurrent scans must not race the same
    /// cursor (one would read a monotonic no-op as a lost fence).
    publish_gate: tokio::sync::Mutex<()>,
    /// Bound on attached waits; `WAIT_FOR_FILE_TIMEOUT_MS` in production,
    /// shortened in tests.
    attached_wait_timeout_ms: u64,
}

/// An active-consumer mark on a transcode job, released on drop.
///
/// Returned by [`TranscodeManagerImpl::begin_request_guard`]; holding it keeps
/// the idle reaper away from the job. Dropping it (including when the awaiting
/// request future is cancelled by a client disconnect) decrements the count and
/// restarts the idle countdown.
pub struct TranscodeRequestGuard<'a, S: SessionReporter, C: FileCleaner> {
    manager: &'a TranscodeManagerImpl<S, C>,
    handle: TranscodingJobHandle,
}

impl<S: SessionReporter, C: FileCleaner> Drop for TranscodeRequestGuard<'_, S, C> {
    fn drop(&mut self) {
        self.manager.end_request_sync(&self.handle);
    }
}

impl<S: SessionReporter> TranscodeManagerImpl<S, FsFileCleaner> {
    /// Creates an empty registry reporting through `reporter`, deleting partial
    /// files with the real [`FsFileCleaner`].
    pub fn new(reporter: S) -> Self {
        Self::with_file_cleaner(reporter, FsFileCleaner)
    }
}

impl<S: SessionReporter, C: FileCleaner> TranscodeManagerImpl<S, C> {
    /// Creates an empty registry with an explicit `file_cleaner` seam (tests
    /// inject a recording cleaner over a temp dir).
    pub fn with_file_cleaner(reporter: S, file_cleaner: C) -> Self {
        Self {
            jobs: std::sync::Arc::new(Mutex::new(Vec::new())),
            reporter,
            file_cleaner: std::sync::Arc::new(file_cleaner),
            encoding_config: None,
            throttle_options: crate::configuration::EncodingOptionsReader::new(
                "transcode throttle",
            ),
            pause_keys: super::throttler::PauseKeySlot::default(),
            limits: TranscodeLimits::default(),
            ownership: None,
            quiesced: std::sync::atomic::AtomicBool::new(false),
            publish_gate: tokio::sync::Mutex::new(()),
            attached_wait_timeout_ms: WAIT_FOR_FILE_TIMEOUT_MS,
        }
    }

    /// Attaches the shared `FerrofinTranscodeJobs` ownership rows (HA-11): a
    /// job claims its output row before ffmpeg starts, heartbeats it while it
    /// runs, and finishes/releases it on teardown.
    #[must_use]
    pub fn with_transcode_ownership(
        mut self,
        ownership: std::sync::Arc<TranscodeOwnership>,
    ) -> Self {
        self.ownership = Some(ownership);
        self
    }

    /// Caps the concurrent re-encoding jobs, server-wide and per user. A start
    /// past a cap first evicts an idle job of the same user on the same device
    /// and is otherwise refused before anything is created or spawned.
    ///
    /// Divergence from upstream, which has no cap; see
    /// [`limits`](super::limits).
    #[must_use]
    pub fn with_transcode_limits(mut self, limits: TranscodeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Uses the persisted encoding document for each running job's timer tick.
    #[must_use]
    pub fn with_encoding_configuration(
        mut self,
        config: std::sync::Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
    ) -> Self {
        self.encoding_config = Some(config);
        self
    }

    /// Fixes the ffmpeg keyboard controls now (`None`: this ffmpeg has none).
    #[must_use]
    pub fn with_pause_keys(self, keys: Option<super::throttler::PauseKeys>) -> Self {
        self.pause_keys.set(keys);
        self
    }

    /// The slot the startup probe publishes the keyboard controls through, when
    /// they are not known at construction. Jobs read it on every throttle tick.
    #[must_use]
    pub fn pause_key_slot(&self) -> super::throttler::PauseKeySlot {
        self.pause_keys.clone()
    }

    /// Tracks reads and completion of a progressive job's output response.
    /// Dynamic HLS segments bind through [`Self::segment_progress`] instead.
    ///
    /// The observer releases its consumer mark on drop, including disconnects.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    #[must_use]
    pub fn stream_progress(
        self: &std::sync::Arc<Self>,
        file: &str,
    ) -> Option<std::sync::Arc<dyn ferrofin_traits::media_encoding::TranscodeStreamProgress>>
    where
        S: 'static,
        C: 'static,
    {
        let file = Path::new(file);
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        let job = jobs.iter_mut().find(|job| {
            job.handle.job_type == TranscodingJobType::Progressive
                && job
                    .running
                    .as_ref()
                    .is_some_and(|running| running.playlist_path == file)
        })?;
        self.observe(job, None, None)
    }

    /// Binds a dynamic segment response to its current producing job atomically.
    /// The result owns the old job's progress even after a seek replaces it.
    ///
    /// `segment_index` is the zero-based index of the segment being served
    /// (or negative for init segments, which are not tracked).
    ///
    /// # Panics
    /// Panics if the registry lock is poisoned.
    #[must_use]
    pub fn segment_progress(
        self: &std::sync::Arc<Self>,
        playlist: &str,
        ending_ticks: i64,
        segment_index: i64,
    ) -> Option<std::sync::Arc<dyn ferrofin_traits::media_encoding::TranscodeStreamProgress>>
    where
        S: 'static,
        C: 'static,
    {
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        let job = jobs.iter_mut().find(|job| {
            job.handle.job_type == TranscodingJobType::Hls
                && job.handle.path.eq_ignore_ascii_case(playlist)
        })?;
        self.observe(job, Some(ending_ticks), Some(segment_index))
    }

    /// Marks a consumer active on `job` until the returned observer drops,
    /// recording the served segment's end when it carries one. `None` for a
    /// registry-only job, which has no process to observe.
    fn observe(
        self: &std::sync::Arc<Self>,
        job: &mut RegisteredJob,
        ending_ticks: Option<i64>,
        segment_index: Option<i64>,
    ) -> Option<std::sync::Arc<dyn ferrofin_traits::media_encoding::TranscodeStreamProgress>>
    where
        S: 'static,
        C: 'static,
    {
        let running = job.running.as_ref()?;
        let observer = DownloadObserver {
            manager: std::sync::Arc::downgrade(self),
            handle: job.handle.clone(),
            child: std::sync::Arc::clone(&running.child),
            progress: std::sync::Arc::clone(&running.progress),
            ending_ticks,
            segment_index,
            served_segments: std::sync::Arc::clone(&running.served_segments),
            completed: std::sync::atomic::AtomicBool::new(false),
        };
        job.active_request_count += 1;
        job.last_activity = Instant::now();
        Some(std::sync::Arc::new(observer))
    }

    /// Pumps stderr statistics, runs due five-second throttle timers, and lets
    /// go of the live streams whose ffmpeg has exited.
    ///
    /// Configuration read failures are logged and resume a paused encoder; they
    /// cannot leave playback stalled behind an unreadable settings document.
    ///
    /// A job whose step panics is logged with its path and session, at
    /// `error` the first time and at `debug` after that; the jobs after it
    /// still get their steps, and its own is retried at the next pass.
    ///
    /// # Panics
    ///
    /// Panics if the registry mutex has been poisoned.
    pub async fn update_transcoding_jobs(&self) {
        self.release_finished_live_streams();
        self.heartbeat_ownership(false).await;
        if let Err(error) = self.sync_activity().await {
            tracing::debug!(%error, "syncing cross-pod transcode activity failed");
        }
        self.update_transcoding_jobs_with_options(None).await;
    }

    /// Writes this pod's local active-request counts and latest activity to
    /// `FerrofinTranscodeActivity` for every registered entry (owned or
    /// attached), so another pod's idle reaper sees this pod's consumers
    /// (DT-08). No-op on SQLite.
    async fn sync_activity(&self) -> Result<(), DbError> {
        let Some(ownership) = &self.ownership else {
            return Ok(());
        };
        let entries: Vec<(String, i64, i64)> = {
            let jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.iter()
                .filter_map(|job| {
                    let output_id = Path::new(&job.handle.path)
                        .file_stem()
                        .and_then(|stem| stem.to_str())?
                        .to_owned();
                    let age_ms =
                        i64::try_from(job.last_activity.elapsed().as_millis()).unwrap_or(i64::MAX);
                    Some((
                        output_id,
                        i64::from(job.active_request_count.max(0)),
                        age_ms,
                    ))
                })
                .collect()
        };
        for (output_id, active, age_ms) in entries {
            ownership
                .record_activity_aged(&output_id, active, age_ms)
                .await?;
        }
        Ok(())
    }

    /// Flushes local activity to the database now (tests and drains).
    ///
    /// # Errors
    /// A database error.
    pub async fn flush_activity(&self) -> Result<(), DbError> {
        self.sync_activity().await
    }

    /// Claims this job's `FerrofinTranscodeJobs` row before ffmpeg starts, or
    /// `None` when no ownership table is attached (SQLite, registry tests).
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)] // one ordered ownership request projection
    async fn acquire_ownership(
        &self,
        handle: &TranscodingJobHandle,
        output_path: &Path,
        arguments: &[String],
        state: &EncodingJobInfo,
        hardware_acceleration_type: HardwareAccelerationType,
        enable_hardware_encoding: bool,
        has_held_live_stream: bool,
        request_json: Option<String>,
    ) -> Result<Option<ClaimOutcome>, StartFfmpegError> {
        let Some(client) = &self.ownership else {
            return Ok(None);
        };
        let user_id = handle
            .user_id
            .map(|id| id.hyphenated().to_string().to_uppercase());
        let hash = args_hash(arguments);
        let mut job = job_for_output(
            output_path,
            handle.play_session_id.as_deref(),
            handle.device_id.as_deref(),
            user_id.as_deref(),
            Some(&hash),
        )
        .ok_or_else(|| {
            StartFfmpegError::Failed("transcode output has no deterministic id".to_owned())
        })?;
        match state.transcoding_type {
            TranscodingJobType::Progressive => "progressive",
            TranscodingJobType::Hls if state.video_stream.is_none() => "hls-audio",
            TranscodingJobType::Hls | TranscodingJobType::Dash => "hls",
        }
        .clone_into(&mut job.output_kind);
        job.encodes = i64::from(state.encodes_any_stream());
        job.hardware = i64::from(uses_hardware_encoder(arguments));
        job.segment_container = state
            .segment_container
            .clone()
            .filter(|container| !container.trim().is_empty())
            .unwrap_or_else(|| "ts".to_owned());
        job.segment_extension = segment_file_extension(&job.segment_container).to_owned();
        job.media_source_id = state.base_request.media_source_id.clone();
        job.live_stream_id = state.base_request.live_stream_id.clone();
        job.request_json = request_json;

        // Claim first: an existing live row attaches without local placement
        // (DT-05: a full/draining/no-encoder pod still serves read-only
        // attaches). Placement is evaluated inside the same writer transaction
        // only when this pod would actually acquire a new generation (R1/R4).
        let need = TranscodeNeed {
            output_codec: state.actual_output_video_codec(),
            encodes: state.encodes_any_stream(),
            hw_type: hardware_acceleration_type,
            video_type: state.media_source.video_type,
            enable_hardware_encoding,
            live_stream_owner: has_held_live_stream.then_some(client.owner()),
        };
        let hardware_job = job.hardware != 0;
        for attempt in 0..=8 {
            match client
                .claim_with_admission(&job, &need, hardware_job, self.limits)
                .await
            {
                Ok(ClaimOutcome::Assigned { owner, fence }) => {
                    let output_id = output_path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or_default()
                        .to_owned();
                    let ready = match self
                        .wait_for_assignment_generation(&output_id, &owner, fence)
                        .await
                    {
                        Ok(generation) => self
                            .wait_for_assigned_output(
                                output_path,
                                state,
                                &generation,
                                &owner,
                                fence,
                            )
                            .await
                            .map(|()| generation),
                        Err(error) => Err(error),
                    };
                    match ready {
                        Ok(generation) => {
                            return Ok(Some(ClaimOutcome::Attached(generation)));
                        }
                        Err(error) if attempt == 8 => {
                            return Err(StartFfmpegError::Busy(format!(
                                "assigned transcode pod did not start the job: {error}"
                            )));
                        }
                        Err(error) => {
                            tracing::debug!(
                                output_id = %job.output_id,
                                owner = %owner,
                                %error,
                                "remote assignment did not start; retrying the next candidate"
                            );
                            // Waiting a beat avoids a busy loop on a clock race.
                            tokio::time::sleep(Duration::from_millis(
                                SEGMENT_READY_POLL_INTERVAL_MS,
                            ))
                            .await;
                        }
                    }
                }
                Ok(outcome) => return Ok(Some(outcome)),
                Err(error @ DbError::TranscodeOwnership(_)) => {
                    return Err(StartFfmpegError::Busy(format!(
                        "placement refused: {error}"
                    )));
                }
                Err(err) => {
                    return Err(StartFfmpegError::Failed(
                        ownership_error("claim", &err).to_string(),
                    ));
                }
            }
        }
        Err(StartFfmpegError::Busy(
            "remote placement retries exhausted".to_owned(),
        ))
    }

    /// Adopts this pod's pre-assigned row for `state` under `fence`, building
    /// the same ownership job projection as [`Self::acquire_ownership`].
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    async fn adopt_ownership(
        &self,
        handle: &TranscodingJobHandle,
        output_path: &Path,
        arguments: &[String],
        state: &EncodingJobInfo,
        fence: i64,
        takeover_since_ms: Option<i64>,
    ) -> Result<Option<ClaimOutcome>, StartFfmpegError> {
        let Some(client) = &self.ownership else {
            return Ok(None);
        };
        let user_id = handle
            .user_id
            .map(|id| id.hyphenated().to_string().to_uppercase());
        let hash = args_hash(arguments);
        let mut job = job_for_output(
            output_path,
            handle.play_session_id.as_deref(),
            handle.device_id.as_deref(),
            user_id.as_deref(),
            Some(&hash),
        )
        .ok_or_else(|| {
            StartFfmpegError::Failed("transcode output has no deterministic id".to_owned())
        })?;
        match state.transcoding_type {
            TranscodingJobType::Progressive => "progressive",
            TranscodingJobType::Hls if state.video_stream.is_none() => "hls-audio",
            TranscodingJobType::Hls | TranscodingJobType::Dash => "hls",
        }
        .clone_into(&mut job.output_kind);
        job.encodes = i64::from(state.encodes_any_stream());
        job.hardware = i64::from(uses_hardware_encoder(arguments));
        job.segment_container = state
            .segment_container
            .clone()
            .filter(|container| !container.trim().is_empty())
            .unwrap_or_else(|| "ts".to_owned());
        job.segment_extension = segment_file_extension(&job.segment_container).to_owned();
        job.media_source_id = state.base_request.media_source_id.clone();
        job.live_stream_id = state.base_request.live_stream_id.clone();
        match client
            .adopt_assignment_with_takeover(&job, fence, takeover_since_ms)
            .await
        {
            Ok(Some(owned)) => Ok(Some(ClaimOutcome::Acquired(owned))),
            Ok(None) => Err(StartFfmpegError::Busy(
                "transcode assignment expired or was already claimed".to_owned(),
            )),
            Err(err) => Err(StartFfmpegError::Failed(
                ownership_error("adopt assignment", &err).to_string(),
            )),
        }
    }

    /// Waits (bounded, polled) until the assigned pod has adopted its mailbox
    /// and named a live generation. A row still carrying `RequestJson` is not
    /// adopted yet; a terminal, handed-off, expired or superseded fence is a
    /// retryable error so the caller rotates to the next candidate.
    async fn wait_for_assignment_generation(
        &self,
        output_id: &str,
        owner: &str,
        fence: i64,
    ) -> Result<TranscodeGeneration, String> {
        let Some(ownership) = &self.ownership else {
            return Err("no shared ownership table".to_owned());
        };
        let wait_ms = self
            .attached_wait_timeout_ms
            .min(ASSIGNMENT_RESPONSE_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            match ownership.current_live(output_id).await {
                Ok(Some((generation, live))) => {
                    let claimed = !generation.pending_assignment;
                    let named = Path::new(&generation.staging_dir)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("gen-"));
                    let same = generation.owner_instance_id.as_deref() == Some(owner)
                        && generation.fence == fence;
                    if same
                        && named
                        && claimed
                        && live
                        && matches!(generation.state.as_str(), "starting" | "running")
                    {
                        return Ok(generation);
                    }
                    if generation.fence > fence
                        || matches!(generation.state.as_str(), "failed" | "finished" | "handoff")
                        || !live
                    {
                        return Err(
                            "the assignment expired or ended before the chosen pod started it"
                                .to_owned(),
                        );
                    }
                }
                Ok(None) => return Err("the assignment row disappeared".to_owned()),
                Err(error) => return Err(format!("reading the assignment row failed: {error}")),
            }
            if Instant::now() >= deadline {
                let _ = ownership
                    .expire_assignment(output_id, owner, fence, "assignment response timed out")
                    .await;
                return Err("the assigned pod did not claim the job in time".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(SEGMENT_READY_POLL_INTERVAL_MS)).await;
        }
    }

    /// Waits for the assigned pod's generation to publish its first output
    /// file, failing fast (for rotation) when that generation dies first.
    async fn wait_for_assigned_output(
        &self,
        output_path: &Path,
        state: &EncodingJobInfo,
        generation: &TranscodeGeneration,
        owner: &str,
        fence: i64,
    ) -> Result<(), String> {
        let Some(ownership) = &self.ownership else {
            return Ok(());
        };
        let target = state.wait_for_path.as_deref().unwrap_or(output_path);
        let target =
            Path::new(&generation.staging_dir).join(target.file_name().unwrap_or_default());
        let wait_ms = self
            .attached_wait_timeout_ms
            .min(ASSIGNMENT_RESPONSE_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            if tokio::fs::try_exists(&target).await.unwrap_or(false) {
                return Ok(());
            }
            let output_id = output_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default();
            match ownership.current_live(output_id).await {
                Ok(Some((current, live))) => {
                    if current.fence > fence
                        || !live
                        || matches!(current.state.as_str(), "failed" | "finished" | "handoff")
                        || current.owner_instance_id.as_deref() != Some(owner)
                    {
                        return Err(format!(
                            "assigned transcode generation ended before {} appeared",
                            target.display()
                        ));
                    }
                }
                Ok(None) => return Err("the assignment row disappeared".to_owned()),
                Err(error) => {
                    return Err(format!("reading the assignment row failed: {error}"));
                }
            }
            if Instant::now() >= deadline {
                let _ = ownership
                    .expire_assignment(
                        output_id,
                        owner,
                        fence,
                        "assigned generation produced no output in time",
                    )
                    .await;
                return Err(format!(
                    "assigned generation never produced {}",
                    target.display()
                ));
            }
            tokio::time::sleep(Duration::from_millis(SEGMENT_READY_POLL_INTERVAL_MS)).await;
        }
    }

    /// Publishes every finished segment of the owned HLS jobs: fsync the file
    /// and its directory, commit the highest number under the fence, and only
    /// then is it visible to the read path (DT-02/03).
    ///
    /// `-hls_flags temp_file` gives a segment its final `{stem}{n}{ext}` name
    /// only once it is whole. The fenced commit can match nothing for a stale
    /// owner; its files stay in its generation directory, which no row names.
    #[allow(clippy::too_many_lines, clippy::items_after_statements)] // one publish pass: scan, fsync, fenced commit, record
    async fn publish_owned_segments(&self) {
        let _gate = self.publish_gate.lock().await;
        struct Pending {
            owned: OwnedTranscode,
            staging: PathBuf,
            stem: String,
            ext: String,
            after: i64,
            playlist: PathBuf,
        }
        let pending: Vec<Pending> = {
            let jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.iter()
                .filter_map(|job| {
                    if !matches!(
                        job.handle.job_type,
                        TranscodingJobType::Hls | TranscodingJobType::Dash
                    ) {
                        return None;
                    }
                    let running = job.running.as_ref()?;
                    let owned = running.ownership.clone()?;
                    Some(Pending {
                        staging: PathBuf::from(&owned.generation().staging_dir),
                        stem: owned.output_id().to_owned(),
                        ext: running.segment_extension.clone(),
                        after: running.published_segment,
                        playlist: PathBuf::from(&owned.generation().playlist_path),
                        owned,
                    })
                })
                .collect()
        };
        for job in pending {
            let (staging, stem, ext, after) = (
                job.staging.clone(),
                job.stem.clone(),
                job.ext.clone(),
                job.after,
            );
            let (scan_staging, scan_stem, scan_ext) = (staging.clone(), stem.clone(), ext.clone());
            let scan = tokio::task::spawn_blocking(move || {
                complete_segments(&scan_staging, &scan_stem, &scan_ext, after)
            })
            .await
            .unwrap_or_default();
            if !scan.is_empty() {
                let highest = scan.last().map_or(-1, |(index, _)| *index);
                let init = job
                    .owned
                    .generation()
                    .init_path_for(&ext)
                    .unwrap_or_else(|| job.staging.join(format!("{stem}-1{ext}")));
                let (segments, staging) = (scan.clone(), job.staging.clone());
                let (synced, closed_at) = tokio::task::spawn_blocking(move || {
                    let result = sync_segments(&segments, Some(&init), &staging);
                    let closed = segments
                        .last()
                        .and_then(|(_, path)| std::fs::metadata(path).ok()?.modified().ok());
                    (result, closed)
                })
                .await
                .unwrap_or_else(|error| (Err(std::io::Error::other(error.to_string())), None));
                if let Err(error) = synced {
                    tracing::warn!(
                        path = %job.staging.display(),
                        %error,
                        "could not fsync a completed segment or init; not publishing it yet"
                    );
                    continue;
                }
                let publish = job.owned.publish_segment(highest).await;
                match publish {
                    Ok(PublishOutcome::Published | PublishOutcome::Noop) => {
                        let published = matches!(publish, Ok(PublishOutcome::Published));
                        if published
                            && let Some(closed) = closed_at
                            && let Ok(delay) = std::time::SystemTime::now().duration_since(closed)
                        {
                            metrics::record_segment_publish_seconds(delay.as_secs_f64());
                        }
                        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
                        if let Some(running) = jobs
                            .iter_mut()
                            .find(|entry| {
                                entry
                                    .running
                                    .as_ref()
                                    .and_then(|running| running.ownership.as_ref())
                                    .is_some_and(|held| {
                                        held.output_id() == job.owned.output_id()
                                            && held.token() == job.owned.token()
                                    })
                            })
                            .and_then(|entry| entry.running.as_mut())
                        {
                            running.published_segment = running.published_segment.max(highest);
                            if published && let Some(tracker) = running.metrics.as_mut() {
                                tracker.record_first_publish();
                            }
                        }
                    }
                    Ok(PublishOutcome::LostFence) => {
                        tracing::warn!(
                            output_id = job.owned.output_id(),
                            token = job.owned.token(),
                            "transcode ownership fence lost before publishing; stopping the unowned ffmpeg"
                        );
                        self.kill_lost_ownership(&job.owned).await;
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(
                            output_id = job.owned.output_id(),
                            %error,
                            "publishing a completed segment failed; the next pass retries it"
                        );
                        continue;
                    }
                }
            }
            // Publish the playlist on every pass, not only after a new segment:
            // ffmpeg rewrites it just after renaming a segment, so a copy made
            // at commit time can lag by one and the next pass (or the final
            // pass before release) must catch it up.
            let (playlist_staging, playlist_stem, playlist) =
                (job.staging.clone(), job.stem.clone(), job.playlist.clone());
            let copied = tokio::task::spawn_blocking(move || {
                publish_playlist_atomic(&playlist_staging, &playlist_stem, &playlist)
            })
            .await;
            match copied {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(
                    path = %job.playlist.display(),
                    %error,
                    "publishing the transcode playlist failed; the next pass retries it"
                ),
                Err(error) => tracing::warn!(
                    path = %job.playlist.display(),
                    %error,
                    "publishing the transcode playlist panicked"
                ),
            }
        }
    }

    /// Commits any whole segments waiting in an owned generation immediately,
    /// so a just-started or just-served request does not wait for the controls
    /// loop tick.
    pub async fn publish_segments_now(&self) {
        self.publish_owned_segments().await;
    }

    /// Renews the ownership leases that are due (or all of them when `force`).
    /// Newly completed segments are published under the fence first. Exited
    /// jobs stop renewing and release their row (M1); a lost fence kills only
    /// the job that still owns that exact token (M2).
    async fn heartbeat_ownership(&self, force: bool) {
        use std::sync::atomic::Ordering;
        if !force && self.quiesced.load(Ordering::Acquire) {
            return;
        }
        self.publish_owned_segments().await;
        let every = Duration::from_millis(
            u64::try_from(TRANSCODE_OWNERSHIP_TTL_MS / 3)
                .unwrap_or(1)
                .max(1),
        );
        let (due, exited): (Vec<OwnershipHeartbeat>, Vec<OwnedTranscode>) = {
            let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
            let mut due = Vec::new();
            let mut exited = Vec::new();
            for job in jobs.iter_mut() {
                let Some(running) = job.running.as_mut() else {
                    continue;
                };
                if !force && running.child.has_exited() {
                    let exit_code = running.child.exit_code();
                    if let Some(owned) = running.ownership.take() {
                        exited.push(owned);
                    }
                    if let Some(tracker) = running.metrics.take() {
                        tracker.finish(JobResult::from_exit_code(exit_code));
                    }
                    continue;
                }
                let Some(ownership) = running.ownership.clone() else {
                    continue;
                };
                if !force && running.last_heartbeat.elapsed() < every {
                    continue;
                }
                running.last_heartbeat = Instant::now();
                due.push((job.handle.clone(), ownership));
            }
            (due, exited)
        };
        for owned in exited {
            owned
                .finish_and_release("finished", Some("ffmpeg exited"))
                .await;
        }
        let mut lost = Vec::new();
        for (_handle, owned) in due {
            match owned.heartbeat(None).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(
                        output_id = owned.output_id(),
                        token = owned.token(),
                        "transcode ownership was lost; stopping the job"
                    );
                    lost.push(owned);
                }
                Err(err) => {
                    tracing::warn!(
                        output_id = owned.output_id(),
                        %err,
                        "transcode ownership heartbeat failed"
                    );
                }
            }
        }
        for owned in lost {
            self.kill_lost_ownership(&owned).await;
        }
    }

    /// Kills the local job only if it still holds `owned`'s output id and
    /// fencing token. A newer job at the same path must survive (M2). Shared
    /// output files are kept: they belong to the successor until Stage 3 gives
    /// each owner a private staging directory.
    async fn kill_lost_ownership(&self, owned: &OwnedTranscode) {
        let job = {
            let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
            let Some(index) = jobs.iter().position(|job| {
                job.running
                    .as_ref()
                    .and_then(|running| running.ownership.as_ref())
                    .is_some_and(|held| {
                        held.output_id() == owned.output_id() && held.token() == owned.token()
                    })
            }) else {
                return;
            };
            jobs.remove(index)
        };
        let mut job = job;
        if let Some(tracker) = job
            .running
            .as_mut()
            .and_then(|running| running.metrics.take())
        {
            tracker.finish(JobResult::Failed);
        }
        self.tear_down(
            &job.handle,
            &job.display,
            job.running,
            job.live_stream,
            PartialFiles::Keep,
            true,
        )
        .await;
    }

    /// Flushes every owned transcode's heartbeat and progress before a drain
    /// hands its row off (`HA-11`): the handoff cursor committed by
    /// `DrainCoordinator` is then the latest segment this pod published.
    pub async fn flush_ownership(&self) {
        self.heartbeat_ownership(true).await;
    }

    /// Stops and quiesces every local ffmpeg before ownership is handed off
    /// (C1). The rows stay owned and their final cursor can still be flushed;
    /// the registry entries remain until [`Self::finish_drain`]. Idempotent, so
    /// a timeout path can call it again to guarantee no local writer lives.
    ///
    /// # Panics
    ///
    /// Panics if the job-registry mutex has been poisoned.
    pub async fn stop_local_transcodes_for_drain(&self) {
        use std::sync::atomic::Ordering;
        self.quiesced.store(true, Ordering::SeqCst);
        let jobs: Vec<LocalDrainJob> = {
            let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.iter_mut()
                .filter_map(|job| {
                    let running = job.running.as_mut()?;
                    if let Some(tracker) = running.metrics.as_mut() {
                        tracker.mark_handoff();
                    }
                    if running.child.has_exited() {
                        let live = job.live_stream.take()?;
                        return Some((
                            job.handle.clone(),
                            std::sync::Arc::clone(&running.child),
                            std::sync::Arc::clone(&running.controller),
                            Some(live),
                        ));
                    }
                    drop(running.segment_cleaner.take());
                    Some((
                        job.handle.clone(),
                        std::sync::Arc::clone(&running.child),
                        std::sync::Arc::clone(&running.controller),
                        job.live_stream.take(),
                    ))
                })
                .collect()
        };
        for (handle, child, controller, live_stream) in jobs {
            Self::stop_process(&handle, &child, &controller).await;
            if let Some(live_stream) = live_stream {
                live_stream.release().await;
            }
            self.reporter.on_job_killed(&handle, false, true).await;
        }
    }

    /// Drops the drained jobs from the registry without deleting their shared
    /// output or touching ownership rows (already handed off and released).
    /// Files stay for the successor to resume from.
    ///
    /// # Panics
    ///
    /// Panics if the job-registry mutex has been poisoned.
    pub async fn finish_drain(&self) {
        let jobs = std::mem::take(&mut *self.jobs.lock().expect("jobs lock poisoned"));
        for mut job in jobs {
            if let Some(running) = job.running.as_ref()
                && !running.child.has_exited()
            {
                Self::stop_process(&job.handle, &running.child, &running.controller).await;
            }
            if let Some(tracker) = job
                .running
                .as_mut()
                .and_then(|running| running.metrics.take())
            {
                tracker.finish(JobResult::Finished);
            }
            if let Some(live_stream) = job.live_stream {
                live_stream.release().await;
            }
            self.reporter.on_job_killed(&job.handle, false, true).await;
        }
    }

    async fn update_transcoding_jobs_with_options(
        &self,
        override_options: Option<&ferrofin_model::configuration::EncodingOptions>,
    ) {
        let running: Vec<_> = {
            let jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.iter()
                .filter_map(|job| {
                    job.running.as_ref().map(|running| {
                        (
                            job.handle.clone(),
                            std::sync::Arc::clone(&running.child),
                            std::sync::Arc::clone(&running.controller),
                            std::sync::Arc::clone(&running.progress),
                            running.run_time_ticks,
                            running.start_time_ticks,
                            running.info.clone(),
                        )
                    })
                })
                .collect()
        };
        for (handle, child, controller, progress, runtime, start, mut info) in running {
            let mut controller = controller.lock().await;
            // One job's panic ends its own step, not the pass: the jobs after
            // it still get theirs (gl-1412), as upstream's per-job timers do.
            let step = async {
                if controller.stopped {
                    return;
                }
                if child.has_exited() {
                    controller.stopped = true;
                    return;
                }
                if let Some(report) = child.progress()
                    && controller.last_progress != Some(report)
                {
                    controller.last_progress = Some(report);
                    if let Some(encoded) = report.for_job(runtime, start) {
                        progress.lock().expect("progress lock poisoned").encoded = encoded;
                        info.framerate = encoded.framerate;
                        info.completion_percentage = encoded.percent_complete;
                        info.bitrate = encoded.bit_rate.or(info.bitrate);
                        self.reporter.report_progress(&handle, encoded).await;
                        if handle
                            .device_id
                            .as_deref()
                            .is_some_and(|device| !device.trim().is_empty())
                        {
                            self.reporter.report_started(&handle, info).await;
                        }
                    }
                }
                let Some(keys) = controller.keys_now(&self.pause_keys) else {
                    return;
                };
                if Instant::now() < controller.next_tick {
                    return;
                }
                controller.next_tick = Instant::now() + super::throttler::THROTTLE_INTERVAL;
                // Each due timer reads the live document once. The 500ms stderr
                // pump never performs settings reads for jobs with no due timer.
                let options = if let Some(options) = override_options {
                    options.clone()
                } else if let Some(config) = &self.encoding_config {
                    self.throttle_options.read(config.as_ref()).await
                } else {
                    ferrofin_model::configuration::EncodingOptions::default()
                };
                let progress = *progress.lock().expect("progress lock poisoned");
                let output_length = if options.enable_throttling
                    && progress.download_position_ticks.unwrap_or(0) <= 0
                    && progress.encoded.bytes_transcoded.is_none()
                    && progress.bytes_downloaded > 0
                    && progress.encoded.position_ticks.unwrap_or(0) > 0
                {
                    controller.output_length(&handle.path).await
                } else {
                    None
                };
                let paused = super::throttler::should_pause(&options, progress, output_length);
                if paused != controller.paused {
                    let key = if paused { keys.pause() } else { keys.resume() };
                    match child.write_stdin(key).await {
                        Ok(()) => {
                            controller.paused = paused;
                            tracing::debug!(path = %handle.path, paused, "transcode throttle state changed");
                        }
                        Err(error) => {
                            tracing::error!(path = %handle.path, %error, paused, "controlling transcode throttle failed");
                        }
                    }
                }
            };
            let outcome =
                futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(step)).await;
            if let Err(payload) = outcome {
                let panic = ferrofin_util::panic::message(payload.as_ref());
                let play_session_id = handle.play_session_id.as_deref().unwrap_or("");
                // Once per job: a step that panics on every pass would
                // otherwise repeat it each tick, beside the panic hook's line.
                if std::mem::replace(&mut controller.panicked, true) {
                    tracing::debug!(task = "transcode_controls", path = %handle.path, play_session_id, panic, "transcode job's controls step panicked again");
                } else {
                    tracing::error!(task = "transcode_controls", path = %handle.path, play_session_id, panic, "transcode job's controls step panicked; the other jobs go on, and this one is retried each tick");
                }
            }
        }
    }

    /// Lets go of the live streams of the jobs whose ffmpeg has exited, which
    /// can stay registered until a stop or their ping timeout.
    fn release_finished_live_streams(&self) {
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        for job in jobs.iter_mut() {
            let running = job.running.as_ref();
            if running.is_some_and(|running| running.child.has_exited()) {
                // The last hold closes on a task of its own.
                drop(job.take_live_stream());
            }
        }
    }

    /// The hold a job that is `wanted` has on the live stream opened for it,
    /// for a start that reads the same stream to take along.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn held_live_stream(
        &self,
        wanted: impl Fn(&TranscodingJobHandle) -> bool,
    ) -> Option<HeldLiveStream> {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter()
            .filter(|job| wanted(&job.handle))
            .find_map(|job| job.live_stream.clone())
    }

    /// Runs the progress pump and due throttle timers until the manager drops.
    ///
    /// A weak reference prevents this composition task from retaining all jobs
    /// after server shutdown. A tick that panics is logged and ends alone
    /// (`survive_panic`): the next tick runs as usual. One job's panicking
    /// step ends only that step ([`Self::update_transcoding_jobs`]).
    // No `task` field: `survive_panic` names the loop on the lines it logs.
    #[tracing::instrument(
        parent = None,
        name = "transcode_controls",
        skip_all,
        fields(trigger = "startup")
    )]
    pub async fn run_transcode_controls(manager: std::sync::Weak<Self>) {
        let mut failing = false;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let Some(manager) = manager.upgrade() else {
                return;
            };
            Box::pin(survive_panic(
                "transcode_controls",
                &mut failing,
                manager.update_transcoding_jobs(),
            ))
            .await;
        }
    }

    /// Registers a new job and returns its handle.
    ///
    /// Port of the `_activeTranscodingJobs.Add(job)` in `OnTranscodeBeginning`;
    /// exposed so `start_ffmpeg` (and callers) can enrol jobs.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    pub fn register_job(&self, handle: TranscodingJobHandle) -> TranscodingJobHandle {
        let job = RegisteredJob {
            ping_timeout_ms: RegisteredJob::ping_timeout_for(handle.job_type),
            display: String::new(),
            is_user_paused: false,
            // Consumers are counted by begin/end request pairing (the guard);
            // `start_ffmpeg` holds one over its startup wait. A job enrolled
            // here directly has no consumer, and its idle countdown starts now.
            active_request_count: 0,
            last_activity: std::time::Instant::now(),
            handle: handle.clone(),
            running: None,
            user_id: handle.user_id,
            encodes: false,
            superseded: false,
            live_stream: None,
            attached: false,
            attached_generation: None,
        };
        self.jobs.lock().expect("jobs lock poisoned").push(job);
        handle
    }

    /// [`register_job`](Self::register_job) for a starting job of its handle's user, past
    /// the [`TranscodeLimits`] check when it `encodes`, returning the idle job
    /// of the same device (`handle.device_id`) it replaces, if any, for the
    /// caller to tear down, and the exited or superseded jobs of its output it
    /// took out.
    ///
    /// The count and the insert happen under one lock, so concurrent starts
    /// cannot both pass the check. The job enters with its start as a consumer,
    /// which the caller's [`TranscodeRequestGuard`] releases: under the same
    /// lock, so a concurrent start from the same user and device cannot take
    /// it for idle. An exited job of the same output is taken out of the
    /// registry, with no teardown: the new job writes that output, and a start
    /// whose ffmpeg never runs puts it back, the owner of that output's files.
    fn register_job_for_user(
        &self,
        handle: &TranscodingJobHandle,
        encodes: bool,
        live_stream: Option<HeldLiveStream>,
    ) -> Result<(Option<RegisteredJob>, Vec<RegisteredJob>), TranscodeRefused> {
        let user = handle.user_id;
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        let evicted = if encodes {
            take_job_to_admit(&mut jobs, self.limits, user, handle.device_id.as_deref())?
        } else {
            None
        };
        // An exited job of the same output (a failed start, one stopped for
        // this start, or one whose output is gone) gives way: every lookup is
        // by output path, so it would answer for this one. Upstream adds the
        // new job beside it. A superseded one gives way too when its ffmpeg
        // could not be stopped, as a kill removes a job whatever its stop did.
        let replaced = jobs
            .extract_if(.., |job| {
                job.handle.job_type == handle.job_type
                    && job.handle.path.eq_ignore_ascii_case(&handle.path)
                    && (job.superseded
                        || job.attached
                        || job
                            .running
                            .as_ref()
                            .is_some_and(|running| running.child.has_exited()))
            })
            .collect();
        jobs.push(RegisteredJob {
            ping_timeout_ms: RegisteredJob::ping_timeout_for(handle.job_type),
            display: String::new(),
            is_user_paused: false,
            active_request_count: 1,
            last_activity: std::time::Instant::now(),
            handle: handle.clone(),
            running: None,
            user_id: user,
            encodes,
            superseded: false,
            live_stream,
            attached: false,
            attached_generation: None,
        });
        Ok((evicted, replaced))
    }

    /// Returns the number of currently registered jobs (test/inspection helper).
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn active_job_count(&self) -> usize {
        self.jobs.lock().expect("jobs lock poisoned").len()
    }

    /// Returns the ping timeout recorded for the job serving `play_session_id`.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn ping_timeout_for_session(&self, play_session_id: &str) -> Option<i64> {
        self.jobs
            .lock()
            .expect("jobs lock poisoned")
            .iter()
            .find(|j| {
                j.handle
                    .play_session_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(play_session_id))
            })
            .map(|j| j.ping_timeout_ms)
    }

    /// Spawns an ffmpeg transcode and blocks until its first segment exists.
    ///
    /// Port of `TranscodeManager.StartFfMpeg`, past the [`TranscodeLimits`]
    /// check upstream does not have: register the job *first* (so a concurrent
    /// segment request finds it), create the output directory, spawn through
    /// the [`SegmentTranscoder`] seam, then poll until the target
    /// file exists or the process exits — surfacing a non-zero exit as an error.
    /// Runtime statistics and eligible transcode throttle timers begin after
    /// the startup target has appeared; teardown resumes a paused child.
    ///
    /// # Errors
    ///
    /// Returns [`StartFfmpegError::Refused`] when a [`TranscodeLimits`] cap stops
    /// the job, before anything is created, logged or spawned, and
    /// [`StartFfmpegError::Failed`] if the output directory cannot be created,
    /// the process cannot be spawned, ffmpeg exits non-zero, the job is killed
    /// before its first segment appears, or that segment does not appear within
    /// [`WAIT_FOR_FILE_TIMEOUT_MS`]. A job whose ffmpeg exited non-zero stays
    /// registered, as upstream's does, until it is killed or reaped. A start
    /// whose ffmpeg never runs puts back the exited job of its output it
    /// replaced, the owner of that output's files.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[tracing::instrument(
        name = "transcode_job",
        skip_all,
        fields(
            play_session_id = tracing::field::Empty,
            device_id = tracing::field::Empty,
            playing = tracing::field::Empty
        )
    )]
    pub async fn start_ffmpeg(
        &self,
        transcoder: &dyn SegmentTranscoder,
        request: StartFfMpegRequest<'_>,
    ) -> Result<TranscodingJobHandle, StartFfmpegError> {
        // Boxed: the ordered start sequence is large, and callers (including
        // the HLS orchestration and its tests) keep this future in their own
        // state machine.
        Box::pin(self.start_ffmpeg_inner(transcoder, request, None, None, None)).await
    }

    /// [`Self::start_ffmpeg`] carrying the allowlist mailbox projection the
    /// requester would store if placement assigns this job to another pod
    /// (design section 6.5). On SQLite, or when this pod is the best
    /// candidate, the mailbox is unused and behaviour is unchanged.
    ///
    /// # Errors
    /// As [`Self::start_ffmpeg`].
    pub async fn start_ffmpeg_with_mailbox(
        &self,
        transcoder: &dyn SegmentTranscoder,
        request: StartFfMpegRequest<'_>,
        request_json: Option<String>,
    ) -> Result<TranscodingJobHandle, StartFfmpegError> {
        Box::pin(self.start_ffmpeg_inner(transcoder, request, request_json, None, None)).await
    }

    /// Starts a job this pod adopted from its durable remote-assignment
    /// mailbox: the row `(output, owner, fence)` was already written and
    /// reserved by the requester, so this path skips placement admission and
    /// adopts that exact fence and generation.
    ///
    /// # Errors
    /// As [`Self::start_ffmpeg`], or Busy when the assignment expired or was
    /// already claimed.
    pub async fn start_assigned_ffmpeg(
        &self,
        transcoder: &dyn SegmentTranscoder,
        request: StartFfMpegRequest<'_>,
        fence: i64,
        takeover_since_ms: Option<i64>,
    ) -> Result<TranscodingJobHandle, StartFfmpegError> {
        Box::pin(self.start_ffmpeg_inner(transcoder, request, None, Some(fence), takeover_since_ms))
            .await
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)] // one ordered ffmpeg start sequence
    async fn start_ffmpeg_inner(
        &self,
        transcoder: &dyn SegmentTranscoder,
        request: StartFfMpegRequest<'_>,
        request_json: Option<String>,
        assigned_fence: Option<i64>,
        assigned_takeover_since_ms: Option<i64>,
    ) -> Result<TranscodingJobHandle, StartFfmpegError> {
        let StartFfMpegRequest {
            program,
            state,
            output_path,
            arguments,
            log_dir,
            working_dir,
            env,
            hardware_acceleration_type,
            user_id,
            live_stream,
            enable_hardware_encoding,
        } = request;

        let named = &state.base_request.live_stream_id;
        let has_held_live_stream = live_stream.is_some();
        let handle = TranscodingJobHandle {
            play_session_id: state.play_session_id.clone(),
            path: output_path.to_string_lossy().into_owned(),
            job_type: state.transcoding_type,
            device_id: state.device_id.clone(),
            // Not one opened for this job, which it closes itself.
            live_stream_id: named.clone().filter(|_| live_stream.is_none()),
            media_source: Some(std::sync::Arc::new(state.media_source.clone())),
            user_id,
        };

        // A live local job (owned or attached) on this output already serves
        // the request: reuse its handle rather than insert a duplicate entry
        // and re-enter the ownership claim. An attached entry whose owner's
        // lease has expired (or which was handed off/finished) is dropped so
        // this request can take the output over (DT-06).
        let existing = {
            let jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.iter()
                .find(|job| {
                    job.handle.job_type == handle.job_type
                        && job.handle.path.eq_ignore_ascii_case(&handle.path)
                        && !job.superseded
                        && (job.attached
                            || job
                                .running
                                .as_ref()
                                .is_some_and(|running| !running.child.has_exited()))
                })
                .map(|job| (job.handle.clone(), job.attached))
        };
        if let Some((existing_handle, attached)) = existing {
            if !attached || self.generation_live_for_path(output_path).await {
                return Ok(existing_handle);
            }
            let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.retain(|job| {
                !(job.attached
                    && job.handle.job_type == handle.job_type
                    && job.handle.path.eq_ignore_ascii_case(&handle.path))
            });
        }

        // 0. Admission, ahead of everything else: a refused job leaves no
        // directory, no log file and no line in the log. Register the job here
        // (OnTranscodeBeginning), so a concurrent segment request finds it. The
        // startup wait below is the job's first consumer, as upstream's
        // `OnTranscodeBeginning` starts it at `ActiveRequestCount = 1`: it can
        // outlast the ping timeout (a cold 4K software encode), and the idle
        // reaper must not kill the job this request is waiting on. A guard, not
        // a count that stays: a start cancelled by a client disconnect drops
        // it, so its job is still reaped.
        let (evicted, mut replaced) =
            match self.register_job_for_user(&handle, state.encodes_any_stream(), live_stream) {
                Ok(found) => found,
                Err(refused) => {
                    metrics::record_rejected(RejectReason::AtCapacity);
                    return Err(refused.into());
                }
            };
        let _startup = TranscodeRequestGuard {
            manager: self,
            handle: handle.clone(),
        };
        if let Some(job) = evicted {
            self.evict_job(job, &handle).await;
        }
        // A replaced exited/superseded job of this output must release its
        // ownership row before the new job acquires it (M1).
        for job in &mut replaced {
            if let Some(owned) = job
                .running
                .as_mut()
                .and_then(|running| running.ownership.take())
            {
                owned
                    .finish_and_release("finished", Some("replaced by a later start"))
                    .await;
            }
        }

        // Take the output's ownership row before anything is spawned: another
        // pod's live owner makes this request attach to its generation (DT-09),
        // never start a second encoder (HA-11). A remotely assigned worker
        // adopts the row its requester already reserved under `assigned_fence`.
        let claim_started_at = Instant::now();
        let claim = match match assigned_fence {
            Some(fence) => {
                self.adopt_ownership(
                    &handle,
                    output_path,
                    &arguments,
                    state,
                    fence,
                    assigned_takeover_since_ms,
                )
                .await
            }
            None => {
                self.acquire_ownership(
                    &handle,
                    output_path,
                    &arguments,
                    state,
                    hardware_acceleration_type,
                    enable_hardware_encoding,
                    has_held_live_stream,
                    request_json,
                )
                .await
            }
        } {
            Ok(claim) => claim,
            Err(error) => {
                self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                return Err(error);
            }
        };
        let mut ownership = None;
        match claim {
            None => {}
            Some(ClaimOutcome::Acquired(owned)) => ownership = Some(owned),
            Some(ClaimOutcome::Refused(refused)) => {
                self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                return Err(StartFfmpegError::Refused(refused));
            }
            Some(ClaimOutcome::Assigned { owner, fence }) => {
                let output_id = output_path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or_default()
                    .to_owned();
                let generation = self
                    .wait_for_assignment_generation(&output_id, &owner, fence)
                    .await;
                let Ok(generation) = generation else {
                    self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                    return Err(StartFfmpegError::Busy(
                        "assigned transcode pod did not claim the job in time".to_owned(),
                    ));
                };
                self.mark_attached(&handle, generation.clone());
                let target = state.wait_for_path.as_deref().unwrap_or(output_path);
                let target =
                    Path::new(&generation.staging_dir).join(target.file_name().unwrap_or_default());
                if let Err(error) = self.wait_for_attached_output(&handle, &target).await {
                    self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                    return Err(StartFfmpegError::Failed(error));
                }
                tracing::info!(
                    fence = generation.fence,
                    owner = %owner,
                    path = %handle.path,
                    "transcode assigned to another pod started its generation"
                );
                return Ok(handle);
            }
            Some(ClaimOutcome::Attached(generation)) => {
                if generation.pending_assignment {
                    self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                    return Err(StartFfmpegError::Busy(
                        "transcode assignment is still pending; retry shortly".to_owned(),
                    ));
                }
                self.mark_attached(&handle, generation.clone());
                let target = state.wait_for_path.as_deref().unwrap_or(output_path);
                let target =
                    Path::new(&generation.staging_dir).join(target.file_name().unwrap_or_default());
                if let Err(error) = self.wait_for_attached_output(&handle, &target).await {
                    self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                    return Err(StartFfmpegError::Failed(error));
                }
                tracing::info!(
                    fence = generation.fence,
                    path = %handle.path,
                    "attached to another owner's transcode generation"
                );
                return Ok(handle);
            }
            Some(ClaimOutcome::HashMismatch { existing, expected }) => {
                self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                return Err(StartFfmpegError::Busy(format!(
                    "transcode output was written under output hash version {existing}, this binary computes {expected}; waiting for it to end"
                )));
            }
        }

        // A takeover resumes at the row's `RunStartSegment`. If this start was
        // planned below it (the client resumed from an earlier offset, or
        // another pod moved the row between the plan and this claim), starting
        // would rewrite published segment numbers (D4): give the row back and
        // let the retry re-plan at the new floor.
        if let Some(claimed) = ownership.as_ref()
            && state.transcoding_type == TranscodingJobType::Hls
        {
            let explicit = arguments
                .windows(2)
                .find(|pair| pair[0] == "-start_number")
                .and_then(|pair| pair[1].parse::<i64>().ok());
            let run_start = claimed.generation().run_start_segment;
            if explicit.is_some_and(|planned| planned < run_start) {
                let planned = explicit.unwrap_or(0);
                if let Err(error) = claimed.abandon().await {
                    tracing::warn!(%error, "could not give back a start below its resume point");
                }
                self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                return Err(StartFfmpegError::Failed(format!(
                    "transcode generation resumed at segment {run_start} but this start was planned at {planned}; retrying from the committed segment"
                )));
            }
        }

        let accelerator = if uses_hardware_encoder(&arguments) {
            metrics::accelerator_label(hardware_acceleration_type)
        } else {
            "none"
        };
        let takeover_base_ms = ownership
            .as_ref()
            .and_then(OwnedTranscode::takeover_base_ms);
        let mut job_tracker = Some(
            JobTracker::start(
                JobTracker::placement(assigned_fence.is_some()),
                accelerator,
                takeover_base_ms,
            )
            .with_started_at(claim_started_at),
        );

        let prepared =
            prepare_transcode_output(program, state, output_path, &arguments, &log_dir).await;
        let (log_path, directory, display) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(owned) = ownership {
                    owned
                        .finish_and_release("failed", Some("failed to prepare output"))
                        .await;
                }
                self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                return Err(error.into());
            }
        };
        // Name what the job plays, so a later kill/reap log doesn't reduce to ids.
        self.set_job_display(&handle, &display);

        // 3. Build the spawn request. On PostgreSQL an HLS job writes into its
        // fence-qualified generation directory; a single-process run keeps the
        // planned paths (I7).
        let mut arguments = arguments;
        let staging = ownership
            .as_ref()
            .map(OwnedTranscode::generation)
            .filter(|_| {
                matches!(
                    state.transcoding_type,
                    TranscodingJobType::Hls
                        | TranscodingJobType::Dash
                        | TranscodingJobType::Progressive
                )
            })
            .map(|generation| PathBuf::from(&generation.staging_dir));
        if let Some(staging) = &staging {
            if let Err(error) = tokio::fs::create_dir_all(staging).await {
                if let Some(owned) = ownership {
                    owned
                        .finish_and_release("failed", Some("failed to create generation dir"))
                        .await;
                }
                self.remove_failed_start(&handle, std::mem::take(&mut replaced));
                return Err(StartFfmpegError::Failed(format!(
                    "create generation {}: {error}",
                    staging.display()
                )));
            }
            let stem = output_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default();
            if let Some(owned) = ownership.as_ref() {
                set_hls_start_number(
                    &mut arguments,
                    owned.generation().run_start_segment,
                    output_path,
                );
            }
            if state.transcoding_type == TranscodingJobType::Progressive {
                // One growing file, still generation-qualified: point the
                // planned output argument at this fence's file (design 8.6).
                if let Some(last) = arguments.last_mut()
                    && Path::new(last) == output_path
                    && let Some(owned) = ownership.as_ref()
                {
                    last.clone_from(&owned.generation().playlist_path);
                }
            } else {
                let writer = ffmpeg_writer_playlist(staging, stem);
                redirect_hls_output(&mut arguments, output_path, staging, &writer);
            }
        }
        let spawn_dir = staging.clone().unwrap_or_else(|| directory.clone());
        let running_playlist = ownership
            .as_ref()
            .filter(|_| staging.is_some())
            .map_or_else(
                || output_path.to_path_buf(),
                |owned| PathBuf::from(&owned.generation().playlist_path),
            );
        let published_segment = ownership
            .as_ref()
            .map_or(-1, |owned| owned.generation().completed_segment);
        let stderr_log = log_path.clone();
        let start_number = hls_start_number(&arguments);
        let req = SpawnRequest {
            program: program.to_owned(),
            arguments,
            working_dir,
            output_dir: spawn_dir.clone(),
            log_path,
            env,
        };

        let segment_extension =
            segment_file_extension(state.segment_container.as_deref().unwrap_or_default())
                .to_owned();

        // Tell the session layer what this job is, so the dashboard's transcode
        // panel is not blank. Only meaningful with a device to attach it to.
        if state.device_id.as_deref().is_some_and(|d| !d.is_empty()) {
            self.reporter
                .report_started(&handle, transcoding_info(state, hardware_acceleration_type))
                .await;
        }

        // 5. Spawn; on failure remove the job (OnTranscodeFailedToStart).
        let child = match transcoder.start_transcode(&req).await {
            Ok(child) => child,
            Err(e) => {
                if let Some(owned) = ownership {
                    owned
                        .finish_and_release("failed", Some("ffmpeg could not start"))
                        .await;
                }
                self.remove_failed_start(&handle, replaced);
                self.reporter.on_job_failed_to_start(&handle).await;
                return Err(e.into());
            }
        };

        // Record the spawned pid under the fence immediately: DT-07 uses
        // ProcessId to tell "starting, never spawned" from "running, owner
        // died". A lost fence here kills the new child and stops.
        if let (Some(owned), Some(pid)) = (ownership.as_ref(), child.process_id()) {
            match owned.set_process_id(i64::from(pid)).await {
                Ok(true) => {}
                Ok(false) => {
                    let _ = child.kill().await;
                    owned
                        .clone()
                        .finish_and_release("failed", Some("ownership fence lost after spawn"))
                        .await;
                    self.remove_failed_start(&handle, replaced);
                    return Err(StartFfmpegError::Busy(
                        "transcode ownership was lost right after spawn".to_owned(),
                    ));
                }
                Err(error) => {
                    let _ = child.kill().await;
                    owned
                        .clone()
                        .finish_and_release("failed", Some("could not record process id"))
                        .await;
                    self.remove_failed_start(&handle, replaced);
                    return Err(StartFfmpegError::Failed(
                        ownership_error("set process id", &error).to_string(),
                    ));
                }
            }
        }

        // 6. Store the live job so kill/cleanup can reach the child + cache dir.
        if let Some(tracker) = job_tracker.as_mut() {
            tracker.mark_running();
        }
        self.attach_running(
            &handle,
            RunningJob {
                start_number,
                ownership,
                metrics: job_tracker.take(),
                last_heartbeat: Instant::now(),
                published_segment,
                ..RunningJob::new(
                    child,
                    state,
                    spawn_dir,
                    running_playlist,
                    segment_extension,
                    stderr_log.clone(),
                    hardware_acceleration_type,
                )
            },
        );

        // 7. Wait until the target file exists OR the process exits, bounded.
        let target = state.wait_for_path.as_deref().unwrap_or(output_path);
        let target = match &staging {
            Some(staging) => staging.join(target.file_name().unwrap_or_default()),
            None => target.to_path_buf(),
        };
        self.wait_for_first_output(&handle, &target).await?;
        let start_elapsed = claim_started_at.elapsed();
        self.with_running_mut(&handle, |running| {
            if let Some(tracker) = running.metrics.as_ref() {
                tracker.record_start(start_elapsed);
            }
        });
        self.publish_segments_now().await;

        self.wait_for_progressive_buffer(&handle, state).await;

        // 8. A finished job that failed is an error (mirror the FfmpegException).
        self.fail_if_exited_nonzero(&handle, &stderr_log).await?;

        // 9. Only a live eligible process receives a timer. The option itself
        // is read on each tick, so enabling it applies to existing eligible jobs.
        if super::throttler::eligible(state)
            && self.with_running(&handle, |running| running.child.has_exited()) == Some(false)
        {
            let controller = self.with_running(&handle, |running| {
                std::sync::Arc::clone(&running.controller)
            });
            if let Some(controller) = controller {
                let mut controller = controller.lock().await;
                controller.keys = self.pause_keys.get();
                controller.timed = true;
                controller.next_tick = Instant::now() + super::throttler::THROTTLE_INTERVAL;
            }
        }
        self.start_segment_cleaner(state, &handle);
        // 10. Return the handle.
        Ok(handle)
    }

    /// `start_ffmpeg`'s wait for `target` (its first segment, or the
    /// progressive output): returns once it exists or the process has exited,
    /// and fails when the job is killed meanwhile or the wait outlasts
    /// [`WAIT_FOR_FILE_TIMEOUT_MS`], which kills it. The watch and every check
    /// run on the blocking pool, never inline on a runtime worker (gl-1804).
    async fn wait_for_first_output(
        &self,
        handle: &TranscodingJobHandle,
        target: &Path,
    ) -> Result<(), String> {
        let waiter = FsWaiter::new(target).await;
        let deadline = Instant::now() + Duration::from_millis(WAIT_FOR_FILE_TIMEOUT_MS);
        loop {
            let exited = self.with_running(handle, |r| r.child.has_exited());
            if tokio::fs::try_exists(target).await.unwrap_or(false) || exited == Some(true) {
                return Ok(());
            }
            // The job was killed while it started (a stop report, a device's
            // jobs killed): nothing will ever write the target.
            let Some(false) = exited else {
                return Err(format!(
                    "transcode job was stopped before {} appeared",
                    target.display()
                ));
            };
            if Instant::now() >= deadline {
                // Awaited: a client retrying the failed start reuses the stem.
                // A pending deletion leaves a registered retry's files alone,
                // but not files written before it registers.
                self.finish_job_metrics(handle, JobResult::Failed);
                self.kill_and_remove(handle, true, false).await;
                return Err(format!(
                    "timed out waiting for {} after {WAIT_FOR_FILE_TIMEOUT_MS}ms",
                    target.display()
                ));
            }
            waiter.wait().await;
        }
    }

    /// Waits (bounded, polled) for another pod's generation to publish its
    /// first output file. Inotify does not cross nodes, so this is a 100 ms
    /// poll loop (D6).
    async fn wait_for_attached_output(
        &self,
        handle: &TranscodingJobHandle,
        target: &Path,
    ) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_millis(self.attached_wait_timeout_ms);
        loop {
            if tokio::fs::try_exists(target).await.unwrap_or(false) {
                return Ok(());
            }
            // A stop request for this attached entry removes it: nothing left
            // to wait for.
            let still_registered = self.is_attached(handle);
            if !still_registered {
                return Err(format!(
                    "transcode job was stopped before {} appeared",
                    target.display()
                ));
            }
            // The owner died, released or handed off before producing the
            // first output: fail fast so a retry can take over instead of
            // waiting out the whole file timeout.
            if let Some((_, live)) = self.generation_status(Path::new(&handle.path)).await
                && !live
            {
                return Err(format!(
                    "transcode owner ended before {} appeared",
                    target.display()
                ));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for {} after {}ms",
                    target.display(),
                    self.attached_wait_timeout_ms
                ));
            }
            tokio::time::sleep(Duration::from_millis(SEGMENT_READY_POLL_INTERVAL_MS)).await;
        }
    }

    /// Marks the registered entry for `handle` as attached to `generation`.
    fn mark_attached(&self, handle: &TranscodingJobHandle, generation: TranscodeGeneration) {
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        // Mark the newly registered entry (no process, not yet attached), not
        // a live owned job registered under the same path.
        if let Some(job) = jobs.iter_mut().rev().find(|j| {
            j.handle.job_type == handle.job_type
                && j.handle.path.eq_ignore_ascii_case(&handle.path)
                && !j.attached
                && j.running.is_none()
        }) {
            job.attached = true;
            job.attached_generation = Some(generation);
        }
    }

    fn start_segment_cleaner(&self, state: &EncodingJobInfo, handle: &TranscodingJobHandle) {
        // On PostgreSQL consumer activity and the served frontier are shared
        // across pods; local rolling deletion cannot see another pod's readers
        // and would delete segments they still need. DT-08 replaces this with
        // DB-driven, fence-aware cleanup.
        if self.ownership.is_some() {
            return;
        }
        // Rolling retention has its own twenty-second timer. Enroll eligible
        // live jobs even when the switch is initially off; each tick rereads it.
        if super::segment_cleaner::eligible(state)
            && let Some(config) = &self.encoding_config
        {
            let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
            if let Some(running) = jobs
                .iter_mut()
                .find(|job| {
                    job.handle.job_type == handle.job_type
                        && job.handle.path.eq_ignore_ascii_case(&handle.path)
                })
                .and_then(|job| job.running.as_mut())
                && !running.child.has_exited()
            {
                let progress = std::sync::Arc::clone(&running.progress);
                running.segment_cleaner = Some(super::segment_cleaner::SegmentCleanerTask::start(
                    std::sync::Arc::clone(&running.child),
                    std::sync::Arc::clone(config),
                    running.playlist_path.clone(),
                    std::sync::Arc::new(move || {
                        progress
                            .lock()
                            .expect("progress lock poisoned")
                            .download_position_ticks
                    }),
                    std::sync::Arc::clone(&running.served_segments),
                ));
            }
        }
    }

    /// Performs the progressive-video buffer waits before controller enrollment:
    /// [`PROGRESSIVE_START_DELAY`], then [`PROGRESSIVE_NATIVE_FRAMERATE_DELAY`].
    async fn wait_for_progressive_buffer(
        &self,
        handle: &TranscodingJobHandle,
        state: &EncodingJobInfo,
    ) {
        if state.is_input_video
            && state.transcoding_type == TranscodingJobType::Progressive
            && self.with_running(handle, |running| running.child.has_exited()) == Some(false)
        {
            tokio::time::sleep(PROGRESSIVE_START_DELAY).await;
            if state.media_source.read_at_native_framerate
                && self.with_running(handle, |running| running.child.has_exited()) == Some(false)
            {
                tokio::time::sleep(PROGRESSIVE_NATIVE_FRAMERATE_DELAY).await;
            }
        }
    }

    /// After the first-segment wait, turns an already-exited-nonzero ffmpeg into
    /// an error (and logs the silent death); a clean early exit logs at debug.
    ///
    /// The failed job stays registered with its exited process, as upstream's
    /// `StartFfMpeg` throws without removing it: a retry finds its output
    /// through it and ends at the output's end, and the stop report or the
    /// idle reaper removes it with its output (gl-1373).
    async fn fail_if_exited_nonzero(
        &self,
        handle: &TranscodingJobHandle,
        stderr_log: &Path,
    ) -> Result<(), String> {
        if self.with_running(handle, |r| r.child.has_exited()) != Some(true) {
            return Ok(());
        }
        let code = self.with_running(handle, |r| r.child.exit_code()).flatten();
        if code.unwrap_or(0) != 0 {
            // The bare exit code hides the actual cause (unreadable input, bad
            // args); ffmpeg's stderr in the transcode log names it.
            let tail = stderr_log_tail(stderr_log).await;
            // A silent ffmpeg death is the #1 playback-debug pain: log the exit +
            // where the full stderr lives. `warn!` (not `error!`) — the error
            // propagates and is logged once at the request boundary.
            tracing::warn!(
                exit_code = code.unwrap_or(-1),
                log = ?stderr_log,
                "ffmpeg exited non-zero during transcode startup"
            );
            self.finish_job_metrics(handle, JobResult::Failed);
            return Err(format!(
                "FFmpeg exited with code {}{tail}",
                code.unwrap_or(-1)
            ));
        }
        tracing::debug!("ffmpeg exited 0 before the first segment appeared");
        Ok(())
    }

    /// Waits until segment `index` is ready to serve for `playlist_path`.
    ///
    /// The transcode runs with `-hls_flags temp_file`, so a segment file appears
    /// atomically complete (ffmpeg writes a `.tmp` and renames it only when the
    /// segment is fully written). So — unlike Jellyfin's `GetSegmentResult`, which
    /// waits for segment `index + 1` to prove `index` is done — the segment is
    /// ready the moment its own file exists. Dropping the `+1` wait roughly halves
    /// time-to-first-segment (~4.3s → ~2.4s here) on start and on every seek.
    ///
    /// Returns at once for a segment already on disk. Otherwise wakes on the
    /// directory's inotify events (fallback tick
    /// [`SEGMENT_READY_POLL_INTERVAL_MS`]) until the file exists or the job
    /// exits; returns `true` if the segment ends up on disk. Each check, the
    /// watch and a dead job's log tail run on the blocking pool, never inline on
    /// the runtime worker serving the request (gl-1804): a check that fails
    /// reads as absent, as `Path::exists` did.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    pub async fn wait_for_segment(
        &self,
        handle: &TranscodingJobHandle,
        playlist_path: &Path,
        index: i32,
    ) -> bool {
        let ext = self
            .with_running(handle, |r| r.segment_extension.clone())
            .or_else(|| {
                self.attached_generation(handle)
                    .map(|generation| generation.segment_extension)
            })
            .unwrap_or_else(|| ".ts".to_owned());
        if self.is_attached(handle) && self.with_running(handle, |_| ()).is_none() {
            return self
                .wait_for_attached_segment(handle, playlist_path, index, &ext)
                .await;
        }
        // A local job writes into its generation's staging playlist directory;
        // the passed playlist path is the planner's canonical one.
        let work_playlist = self
            .with_running(handle, |running| running.playlist_path.clone())
            .unwrap_or_else(|| playlist_path.to_path_buf());
        let seg = segment_path(&work_playlist, index, &ext);
        // A segment already written needs no watch; the loop checks again once
        // the watch is armed, so one written in between is not missed.
        if tokio::fs::try_exists(&seg).await.unwrap_or(false) {
            return true;
        }
        let waiter = FsWaiter::new(&seg).await;

        loop {
            if tokio::fs::try_exists(&seg).await.unwrap_or(false) {
                return true;
            }
            let exited = self
                .with_running(handle, |r| r.child.has_exited())
                .unwrap_or(true);
            if exited {
                if tokio::fs::try_exists(&seg).await.unwrap_or(false) {
                    return true;
                }
                // Stopped on purpose, short of this segment: nothing to report.
                if self.is_superseded(handle) {
                    return false;
                }
                // The job is gone and the segment never appeared. An ffmpeg
                // that exits *cleanly* without reaching the target — a
                // truncated/unreadable source on flaky network storage, or a
                // seek past the file's real end — is otherwise invisible at
                // WARN: the client just sees failed segment requests. Name it
                // here, with the stderr tail, so the operator has a trail.
                let code = self.with_running(handle, |r| r.child.exit_code()).flatten();
                let log = self
                    .with_running(handle, |r| r.log_path.clone())
                    .unwrap_or_default();
                let tail = stderr_log_tail(&log).await;
                tracing::warn!(
                    segment = index,
                    exit_code = code.unwrap_or(-1),
                    log = ?log,
                    "transcode exited before producing segment{tail}"
                );
                return false;
            }
            waiter.wait().await;
        }
    }

    /// Waits (bounded, polled every 100 ms) for another pod's committed
    /// generation to have segment `index`: `index <= CompletedSegment` is the
    /// fenced completion marker, so an uncommitted file in staging is never
    /// served (D5, D6).
    async fn wait_for_attached_segment(
        &self,
        handle: &TranscodingJobHandle,
        playlist_path: &Path,
        index: i32,
        ext: &str,
    ) -> bool {
        let Some(output_id) = playlist_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(ToOwned::to_owned)
        else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_millis(self.attached_wait_timeout_ms);
        loop {
            let current = match &self.ownership {
                Some(ownership) => ownership.current_live(&output_id).await.ok().flatten(),
                None => None,
            };
            match current {
                Some((generation, live)) => {
                    if i64::from(index) >= generation.run_start_segment
                        && i64::from(index) <= generation.completed_segment
                    {
                        let seg = segment_path(Path::new(&generation.playlist_path), index, ext);
                        if tokio::fs::try_exists(&seg).await.unwrap_or(false) {
                            return true;
                        }
                    }
                    if !live
                        || (matches!(generation.state.as_str(), "failed" | "finished")
                            && i64::from(index) > generation.completed_segment)
                    {
                        // The owner died, handed off or released: let the caller
                        // detach this stale entry and take over (DT-06).
                        return false;
                    }
                }
                None => return false,
            }
            if !self.is_attached(handle) {
                return false;
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    segment = index,
                    "the owning pod produced no committed segment before the wait timed out"
                );
                return false;
            }
            tokio::time::sleep(Duration::from_millis(SEGMENT_READY_POLL_INTERVAL_MS)).await;
        }
    }

    /// The first segment the running job behind `handle` writes (its
    /// `-start_number`), or `None` when no process is attached to it.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn segment_start_number(&self, handle: &TranscodingJobHandle) -> Option<i32> {
        self.with_running(handle, |running| running.start_number)
    }

    /// The extension of the segment files the job behind `handle` writes
    /// (`.ts`), or `None` when no process is attached to it.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn segment_extension(&self, handle: &TranscodingJobHandle) -> Option<String> {
        self.with_running(handle, |running| running.segment_extension.clone())
    }

    /// Whether the running job behind `handle` has served a segment at or past
    /// `index`, its own or one an earlier job left. Rolling deletion removes
    /// segments only up to one the job has served, so until then every segment
    /// it wrote from `index` on is still on disk. `false` when no process is
    /// attached to it.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn has_served_segment_from(&self, handle: &TranscodingJobHandle, index: i32) -> bool {
        self.with_running(handle, |running| {
            running
                .served_segments
                .lock()
                .expect("served_segments lock poisoned")
                .keys()
                .any(|&served| served >= i64::from(index))
        })
        .unwrap_or(false)
    }

    /// Kills the process behind `handle` (if any) and removes it, deleting its
    /// partial segment files before it returns when `delete_files` is set,
    /// unless a job started on the same output meanwhile owns them (gl-1876).
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    pub async fn kill_and_remove(
        &self,
        handle: &TranscodingJobHandle,
        delete_files: bool,
        close_live_stream: bool,
    ) {
        let files = if delete_files {
            PartialFiles::Delete
        } else {
            PartialFiles::Keep
        };
        self.remove_and_tear_down(handle, files, close_live_stream)
            .await;
    }

    /// Stops the transcode jobs of `play_session_id` (or, when it is blank, of
    /// `device_id`) and returns: their partial files are deleted after, each
    /// job's on a task of its own, unless a job takes the output meanwhile
    /// (gl-1876).
    ///
    /// `HlsSegmentController.StopEncodingProcess` calls `KillTranscodingJobs`
    /// without awaiting it, and each `KillTranscodingJob` runs up to its
    /// first await before that call returns: the job is stopped and out of
    /// the registry, and only `DeletePartialStreamFiles`' waits and deletes
    /// are left.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    pub async fn stop_transcoding_jobs(&self, device_id: &str, play_session_id: Option<&str>) {
        drop(self.kill_matching(device_id, play_session_id, true).await);
    }

    /// Stops the jobs `KillTranscodingJobs(deviceId, playSessionId, _)`
    /// matches, one after another, and returns the tasks deleting their
    /// partial files when `delete_files` is set.
    async fn kill_matching(
        &self,
        device_id: &str,
        play_session_id: Option<&str>,
        delete_files: bool,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let killed: Vec<TranscodingJobHandle> = {
            let jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.iter()
                .filter(|j| kill_selects(&j.handle, Some(device_id), play_session_id))
                .map(|j| j.handle.clone())
                .collect()
        };
        let files = if delete_files {
            PartialFiles::DeleteDetached("api")
        } else {
            PartialFiles::Keep
        };
        let mut deletions = Vec::new();
        for job in &killed {
            // `KillTranscodingJobs` passes `closeLiveStream: false`; the
            // session layer releases the stream on the stop report instead.
            deletions.extend(self.remove_and_tear_down(job, files, false).await);
        }
        deletions
    }

    /// The jobs `KillTranscodingJobs(deviceId, playSessionId, _)` selects,
    /// those of `play_session_id` or of `device_id` when it is blank, whose
    /// ffmpeg has not exited: running, or still starting. No `device_id`
    /// selects the jobs without one, which [`Self::stop_transcoding_jobs`]
    /// never does.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn unfinished_jobs_of(
        &self,
        device_id: Option<&str>,
        play_session_id: Option<&str>,
    ) -> Vec<TranscodingJobHandle> {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter()
            .filter(|j| kill_selects(&j.handle, device_id, play_session_id))
            .filter(|j| {
                j.running
                    .as_ref()
                    .is_none_or(|running| !running.child.has_exited())
            })
            .map(|j| j.handle.clone())
            .collect()
    }

    /// Stops the ffmpeg of the job behind `handle` for a later start of its
    /// play session and leaves the job registered, as one whose ffmpeg has
    /// exited.
    ///
    /// Upstream's `KillTranscodingJobs(.., p => false)` before a start
    /// removes the killed job and keeps its files for the job it starts on the
    /// same output, and they go when that job is killed. Here the stopped job
    /// keeps owning them. A restart on its own output leaves it registered
    /// until the new job registers ([`Self::start_ffmpeg`] replaces it), so a
    /// restart that starts no job leaves them an owner: a stop or the idle
    /// reaper, a ping timeout from now, deletes them with it, where upstream
    /// leaves them to a later job of that output or the daily cleanup. A start
    /// on another output (gl-860) leaves it the owner of its own: its segments
    /// are served from disk, and deleted when the play session's jobs are
    /// stopped or it sits idle past its ping timeout. A job with no process
    /// yet, its start still in flight, is removed instead, files kept, as
    /// [`Self::kill_and_remove`] does.
    ///
    /// Returns once ffmpeg has exited, and the live stream opened for the job
    /// is let go: it closes, unless the start that follows holds it too.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    pub async fn supersede(&self, handle: &TranscodingJobHandle) {
        let process = {
            let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.iter_mut()
                .find(|j| {
                    j.handle.job_type == handle.job_type
                        && j.handle.path.eq_ignore_ascii_case(&handle.path)
                })
                .and_then(|job| {
                    let (child, controller, ownership) = {
                        let running = job.running.as_mut()?;
                        // Stop rolling deletion with the process, as a teardown does.
                        drop(running.segment_cleaner.take());
                        (
                            std::sync::Arc::clone(&running.child),
                            std::sync::Arc::clone(&running.controller),
                            running.ownership.take(),
                        )
                    };
                    job.superseded = true;
                    // Its idle countdown starts over: the reaper must not take it,
                    // and the live stream with it, under the start it was stopped for.
                    job.last_activity = std::time::Instant::now();
                    Some((
                        child,
                        controller,
                        job.take_live_stream(),
                        job.display.clone(),
                        ownership,
                    ))
                })
        };
        let Some((child, controller, live_stream, playing_label, ownership)) = process else {
            self.kill_and_remove(handle, false, false).await;
            return;
        };
        tracing::info!(
            path = %handle.path,
            play_session_id = handle.play_session_id.as_deref().unwrap_or(""),
            device_id = handle.device_id.as_deref().unwrap_or(""),
            playing = %playing_label,
            "transcode job superseded by a later start; its files stay until a stop or its idle timeout"
        );
        Self::stop_process(handle, &child, &controller).await;
        if let Some(owned) = ownership {
            owned.finish_and_release("finished", None).await;
        }
        if let Some(live_stream) = live_stream {
            live_stream.release().await;
        }
    }

    /// Stops `child`: its timer under the same lock as control writes,
    /// resuming before the kill so ffmpeg cannot remain in its paused command
    /// loop. A panic on the way is logged, not passed on.
    async fn stop_process(
        handle: &TranscodingJobHandle,
        child: &std::sync::Arc<dyn TranscodeChild>,
        controller: &std::sync::Arc<tokio::sync::Mutex<ThrottleController>>,
    ) {
        let stop = async {
            let mut controller = controller.lock().await;
            controller.stopped = true;
            if controller.paused
                && let Some(keys) = controller.keys
            {
                match child.write_stdin(keys.resume()).await {
                    Ok(()) => controller.paused = false,
                    Err(error) => {
                        tracing::error!(path = %handle.path, %error, "resuming transcode before teardown failed");
                    }
                }
            }
            if let Err(error) = child.kill().await {
                tracing::error!(path = %handle.path, %error, "killing ffmpeg at teardown failed; it may still be running");
            }
        };
        if let Err(payload) =
            futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(stop)).await
        {
            tracing::error!(
                path = %handle.path,
                play_session_id = handle.play_session_id.as_deref().unwrap_or(""),
                panic = ferrofin_util::panic::message(payload.as_ref()),
                "stopping ffmpeg at teardown panicked; it may still be running"
            );
        }
    }

    /// [`Self::kill_and_remove`] with the teardown's [`PartialFiles`]; returns
    /// the task deleting the files when it is detached.
    async fn remove_and_tear_down(
        &self,
        handle: &TranscodingJobHandle,
        files: PartialFiles,
        close_live_stream: bool,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let (display, running, live_stream) = {
            let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
            let idx = jobs.iter().position(|j| {
                j.handle.job_type == handle.job_type
                    && j.handle.path.eq_ignore_ascii_case(&handle.path)
            });
            match idx.map(|i| jobs.remove(i)) {
                Some(job) => (job.display, job.running, job.live_stream),
                None => (String::new(), None, None),
            }
        };
        self.tear_down(
            handle,
            &display,
            running,
            live_stream,
            files,
            close_live_stream,
        )
        .await
    }

    /// Kills an idle job taken out of the registry to admit `next`, another of
    /// its user's from the same device. The same teardown as the idle reaper's,
    /// which this job would otherwise have met at its ping timeout, except for
    /// a `next` on the same live stream: as on a seek restart, that one is
    /// about to re-open ffmpeg on the same tuner, so the tuner stays open.
    async fn evict_job(&self, job: RegisteredJob, next: &TranscodingJobHandle) {
        let RegisteredJob {
            handle,
            display: playing_label,
            running,
            live_stream,
            ..
        } = job;
        tracing::info!(
            path = %handle.path,
            play_session_id = handle.play_session_id.as_deref().unwrap_or(""),
            device_id = handle.device_id.as_deref().unwrap_or(""),
            playing = %playing_label,
            "killing idle transcode job to admit the same device's next one"
        );
        let same_live_stream =
            handle.live_stream_id.is_some() && handle.live_stream_id == next.live_stream_id;
        // The start does not wait out the deletion's delays: upstream has no
        // eviction, and its ping timeout's kill holds up no request.
        self.tear_down(
            &handle,
            &playing_label,
            running,
            live_stream,
            PartialFiles::DeleteDetached("api"),
            !same_live_stream,
        )
        .await;
    }

    /// Stops a job already out of the registry: its process, its rolling
    /// deletion and, unless `files` keeps it, its partial output. Returns the
    /// task deleting that output when it is detached.
    ///
    /// Its `live_stream`, opened for the job, is let go once the process is
    /// stopped, whatever `close_live_stream` says: that one is about the stream
    /// the client named, which the session layer releases.
    ///
    /// A panic while stopping the process is logged and the file and session
    /// steps still run, as upstream's `KillTranscodingJob` goes on past a
    /// failed `Stop`: no later sweep or kill would reach this job again.
    async fn tear_down(
        &self,
        handle: &TranscodingJobHandle,
        playing_label: &str,
        mut running: Option<RunningJob>,
        live_stream: Option<HeldLiveStream>,
        files: PartialFiles,
        close_live_stream: bool,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let delete_files = files != PartialFiles::Keep;
        let mut detached = None;
        let ownership = running
            .as_mut()
            .and_then(|running| running.ownership.take());
        if let Some(mut running) = running {
            if let Some(tracker) = running.metrics.take() {
                tracker.finish(JobResult::Finished);
            }
            // Stop rolling deletion before process and partial-file teardown.
            drop(running.segment_cleaner.take());
            tracing::info!(
                play_session_id = handle.play_session_id.as_deref().unwrap_or(""),
                playing = %playing_label,
                delete_files,
                "transcode job killed"
            );
            Self::stop_process(handle, &running.child, &running.controller).await;
            if let Some(live_stream) = live_stream {
                live_stream.release().await;
            }
            if delete_files {
                let stem = running
                    .playlist_path
                    .file_stem()
                    .map_or_default(|s| s.to_string_lossy().into_owned());
                let deletion = delete_partial_stream_files(
                    std::sync::Arc::clone(&self.file_cleaner),
                    std::sync::Arc::downgrade(&self.jobs),
                    handle.clone(),
                    running.output_dir,
                    stem,
                );
                if let PartialFiles::DeleteDetached(trigger) = files {
                    // Background work starts its own trace (LOGGING.md §4),
                    // linked to what started it.
                    let span = tracing::info_span!(
                        parent: None,
                        "delete_partial_stream_files",
                        path = %handle.path,
                        play_session_id = handle.play_session_id.as_deref().unwrap_or(""),
                        trigger,
                    );
                    span.follows_from(tracing::Span::current());
                    detached = Some(tokio::spawn(tracing::Instrument::instrument(
                        deletion, span,
                    )));
                } else {
                    deletion.await;
                }
            }
        } else if let Some(live_stream) = live_stream {
            // Its start was still in flight.
            live_stream.release().await;
        }
        if let Some(owned) = ownership {
            owned.finish_and_release("finished", None).await;
        }
        self.reporter
            .on_job_killed(handle, delete_files, close_live_stream)
            .await;
        detached
    }

    /// One sweep of the idle reaper: kills every job that has **no active
    /// consumer** (`active_request_count == 0`) and no activity (request or
    /// session ping) within its ping timeout. Returns the killed handles.
    ///
    /// Port of upstream's per-job `PingTimer` → `OnTranscodeKillTimerStopped`
    /// collapsed into a periodic scan — same outcome (an HLS job dies ~60s
    /// after its last consumer vanishes, a progressive one after ~10s), one
    /// mechanism instead of a timer per job. This is what stops a cast client
    /// that disconnects without a Stop report from leaving ffmpeg running
    /// forever.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    pub async fn reap_idle_jobs(&self) -> Vec<TranscodingJobHandle> {
        if let Some(ownership) = &self.ownership {
            if let Err(err) = ownership.reap_expired().await {
                tracing::warn!(%err, "reaping expired transcode ownership rows failed");
            }
            if let Err(err) = self.sync_activity().await {
                tracing::warn!(%err, "syncing transcode activity before the idle sweep failed");
            }
        }
        // Candidate jobs whose local consumer count and local idle clock say
        // they may be idle. With shared ownership, the cluster-wide database
        // activity is the authority on top of that: a reader on another pod
        // keeps the job alive (DT-08).
        let candidates: Vec<(TranscodingJobHandle, String, i64)> = {
            let jobs = self.jobs.lock().expect("jobs lock poisoned");
            jobs.iter()
                .filter(|j| {
                    j.active_request_count <= 0
                        && i64::try_from(j.last_activity.elapsed().as_millis()).unwrap_or(i64::MAX)
                            > j.ping_timeout_ms
                })
                .map(|j| (j.handle.clone(), j.display.clone(), j.ping_timeout_ms))
                .collect()
        };
        let mut idle: Vec<(TranscodingJobHandle, String)> = Vec::new();
        for (handle, display, ping_timeout_ms) in candidates {
            if let Some(ownership) = &self.ownership {
                let output_id = Path::new(&handle.path)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or_default()
                    .to_owned();
                match ownership
                    .cluster_activity_within(&output_id, ping_timeout_ms)
                    .await
                {
                    Ok(activity)
                        if activity.active_requests > 0
                            || activity.last_activity_at_ms.is_some_and(|last| {
                                activity.now_ms.saturating_sub(last) <= ping_timeout_ms
                            }) =>
                    {
                        continue;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        // Fail closed: without cluster activity, a remote
                        // consumer could be reading this output right now.
                        tracing::warn!(%err, output_id, "not reaping a transcode without cluster activity");
                        continue;
                    }
                }
            }
            idle.push((handle, display));
        }
        for (handle, playing_label) in &idle {
            tracing::info!(
                path = %handle.path,
                play_session_id = handle.play_session_id.as_deref().unwrap_or(""),
                device_id = handle.device_id.as_deref().unwrap_or(""),
                playing = %playing_label,
                "killing idle transcode job (no consumer within the ping timeout)"
            );
            // `OnTranscodeKillTimerStopped`: `KillTranscodingJob(job, true, _)` —
            // the consumer is gone for good, so the tuner goes back. Each job
            // has its own timer upstream and nothing waits on it, so the sweep
            // does not wait out one job's deletion delays before the next. A
            // tuner another job of the play session still reads stays open
            // (a superseded job and the one that took over share it): the
            // last of them to go gives it back.
            let shared = self.live_stream_has_another_reader(handle);
            self.remove_and_tear_down(handle, PartialFiles::DeleteDetached("schedule"), !shared)
                .await;
        }
        idle.into_iter().map(|(handle, _)| handle).collect()
    }

    /// Whether another registered job of `handle`'s play session is on its
    /// live stream. Upstream has one job a play session, so its kill timer
    /// never meets one.
    fn live_stream_has_another_reader(&self, handle: &TranscodingJobHandle) -> bool {
        let Some(live_stream_id) = handle.live_stream_id.as_deref() else {
            return false;
        };
        let play_session = handle.play_session_id.as_deref().unwrap_or_default();
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter().any(|j| {
            !(j.handle.job_type == handle.job_type
                && j.handle.path.eq_ignore_ascii_case(&handle.path))
                && j.handle.live_stream_id.as_deref() == Some(live_stream_id)
                && j.handle
                    .play_session_id
                    .as_deref()
                    .unwrap_or_default()
                    .eq_ignore_ascii_case(play_session)
        })
    }

    /// Runs [`Self::reap_idle_jobs`], sweeping every `interval`, until the
    /// manager drops. The composition root spawns this once next to the manager.
    ///
    /// The weak reference lets a server lifetime's manager, and the session
    /// graph its reporter holds, go when an in-process restart drops it
    /// (gl-141), as [`Self::run_transcode_controls`] does.
    ///
    /// A sweep that panics is logged and ends alone (`survive_panic`): the
    /// jobs it had not reached are still registered, so the next sweep reaps
    /// them. The job it was tearing down is already out of the registry and
    /// is not retried; a panic while stopping its process does not reach the
    /// sweep, since `tear_down` contains it and still tells the session layer.
    // No `task` field: `survive_panic` names the loop on the lines it logs.
    #[tracing::instrument(
        parent = None,
        name = "transcode_idle_reaper",
        skip_all,
        fields(trigger = "startup")
    )]
    pub async fn run_idle_reaper(manager: std::sync::Weak<Self>, interval: Duration) {
        let mut failing = false;
        loop {
            tokio::time::sleep(interval).await;
            let Some(manager) = manager.upgrade() else {
                return;
            };
            survive_panic(
                "transcode_idle_reaper",
                &mut failing,
                manager.reap_idle_jobs(),
            )
            .await;
        }
    }

    /// Kills every job at the end of a server lifetime, deleting its partial
    /// output and releasing its tuner, whether or not a consumer is still on it.
    ///
    /// The drain has already disconnected every client, and the next lifetime
    /// clears the transcode cache before it starts a job, so nothing could
    /// read these jobs' output again. Upstream leaves them to their kill
    /// timers; killing them here stops an ffmpeg writing into a directory
    /// the next lifetime purges (gl-141). It returns once their partial files
    /// are deleted, which `DeletePartialStreamFiles` first waits 1.5 s for:
    /// a deletion left running could take the files of a job the next
    /// lifetime starts on the same path.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    pub async fn shutdown(&self) {
        let jobs = std::mem::take(&mut *self.jobs.lock().expect("jobs lock poisoned"));
        // Together, so the deletions' delays are waited out once, not per job;
        // the session layer hears of each job as its teardown ends.
        futures_util::future::join_all(jobs.into_iter().map(|job| async move {
            self.tear_down(
                &job.handle,
                &job.display,
                job.running,
                job.live_stream,
                PartialFiles::Delete,
                true,
            )
            .await;
        }))
        .await;
    }

    /// Marks a consumer active on the job registered for `path`/`job_type`,
    /// returning a guard that releases it on drop.
    ///
    /// The guard pairing is what upstream does with `OnTranscodeBeginRequest` /
    /// `Response.OnCompleted → OnTranscodeEndRequest`, made cancellation-safe:
    /// a segment wait aborted by a client disconnect still decrements, so the
    /// idle reaper's `active_request_count == 0` check stays truthful.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn begin_request_guard(
        &self,
        path: &str,
        job_type: TranscodingJobType,
    ) -> Option<TranscodeRequestGuard<'_, S, C>> {
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        let job = jobs
            .iter_mut()
            .find(|j| j.handle.job_type == job_type && j.handle.path.eq_ignore_ascii_case(path))?;
        job.active_request_count += 1;
        job.last_activity = std::time::Instant::now();
        let handle = job.handle.clone();
        drop(jobs);
        Some(TranscodeRequestGuard {
            manager: self,
            handle,
        })
    }

    /// Milliseconds since the job registered for `path`/`job_type` last saw
    /// activity — the value [`Self::reap_idle_jobs`] compares against the job's
    /// ping timeout. `None` when no such job is registered.
    ///
    /// Lets a caller (and the tests around the serve paths) verify that a
    /// keep-alive actually landed on the job it was meant for.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn millis_since_activity(&self, path: &str, job_type: TranscodingJobType) -> Option<u128> {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter()
            .find(|j| j.handle.job_type == job_type && j.handle.path.eq_ignore_ascii_case(path))
            .map(|j| j.last_activity.elapsed().as_millis())
    }

    /// Marks a consumer active on the job that *owns* `file_path` — the job
    /// whose playlist stem prefixes the file's (`{stem}.m3u8` itself, or one of
    /// its `{stem}{n}{ext}` segments) — until the returned observer drops.
    ///
    /// Port of `HlsSegmentController.GetFileResult`: `OnTranscodeBeginRequest`
    /// on the playlist, and `OnTranscodeEndRequest` once the response
    /// completes. The served body holds the observer, so a long download keeps
    /// its job active, and a body dropped by a client that hangs up releases
    /// it. Upstream finds a job only when `file_path` is its playlist; a
    /// segment of it finds the job here too.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn request_progress_for_file(
        self: &std::sync::Arc<Self>,
        file_path: &Path,
        job_type: TranscodingJobType,
    ) -> Option<std::sync::Arc<dyn ferrofin_traits::media_encoding::TranscodeStreamProgress>>
    where
        S: 'static,
        C: 'static,
    {
        // A case-insensitive prefix test on the raw bytes: it runs once per
        // live job on every legacy segment request, so the test allocates
        // nothing.
        let stem = file_path.file_stem()?.as_encoded_bytes();
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        let job = jobs
            .iter_mut()
            .filter(|j| j.handle.job_type == job_type)
            .find(|j| {
                Path::new(&j.handle.path).file_stem().is_some_and(|s| {
                    let s = s.as_encoded_bytes();
                    stem.get(..s.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(s))
                })
            })?;
        self.observe(job, None, None)
    }

    /// Synchronous end-request: decrements the job's active-consumer count and
    /// refreshes its activity stamp (the idle countdown starts *now*).
    fn end_request_sync(&self, handle: &TranscodingJobHandle) {
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        if let Some(job) = jobs.iter_mut().find(|j| {
            j.handle.job_type == handle.job_type && j.handle.path.eq_ignore_ascii_case(&handle.path)
        }) {
            job.active_request_count = (job.active_request_count - 1).max(0);
            job.last_activity = std::time::Instant::now();
        }
    }

    /// Names what the registered job for `handle` is playing (the label the
    /// kill/reap logs print). A no-op for an empty label or an unknown job.
    fn set_job_display(&self, handle: &TranscodingJobHandle, display: &str) {
        if display.is_empty() {
            return;
        }
        if let Some(job) = self
            .jobs
            .lock()
            .expect("jobs lock poisoned")
            .iter_mut()
            .find(|j| {
                j.handle.job_type == handle.job_type
                    && j.handle.path.eq_ignore_ascii_case(&handle.path)
            })
        {
            display.clone_into(&mut job.display);
        }
    }

    /// Removes the registered job for `handle`, whose ffmpeg never ran (no
    /// child teardown), and puts back the exited jobs of its output it
    /// `replaced`: they still own the files that output holds, which a stop or
    /// the idle reaper deletes with them.
    fn remove_failed_start(&self, handle: &TranscodingJobHandle, replaced: Vec<RegisteredJob>) {
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.retain(|j| {
            !(j.handle.job_type == handle.job_type
                && j.handle.path.eq_ignore_ascii_case(&handle.path))
        });
        jobs.extend(replaced);
    }

    /// Attaches the live [`RunningJob`] to the registered entry for `handle`.
    fn attach_running(&self, handle: &TranscodingJobHandle, running: RunningJob) {
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        if let Some(job) = jobs.iter_mut().find(|j| {
            j.handle.job_type == handle.job_type && j.handle.path.eq_ignore_ascii_case(&handle.path)
        }) {
            job.running = Some(running);
        }
    }

    /// Whether the job behind `handle` was stopped by [`Self::supersede`] and
    /// is still registered.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn is_superseded(&self, handle: &TranscodingJobHandle) -> bool {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter().any(|j| {
            j.superseded
                && j.handle.job_type == handle.job_type
                && j.handle.path.eq_ignore_ascii_case(&handle.path)
        })
    }

    /// The unclaimed remote-assignment mailbox rows addressed to this pod, for
    /// the HLS assignment worker.
    pub async fn pending_remote_assignments(
        &self,
    ) -> Vec<ferrofin_db::cluster_transcodes::TranscodeJob> {
        let Some(ownership) = &self.ownership else {
            return Vec::new();
        };
        match ownership.pending_assignments().await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "could not read remote transcode assignments");
                Vec::new()
            }
        }
    }

    /// Renews this pod's unclaimed remote assignment while it plans, so slow
    /// resource acquisition cannot let the assignment TTL expire.
    pub async fn renew_remote_assignment(&self, output_id: &str, fence: i64) -> bool {
        let Some(ownership) = &self.ownership else {
            return false;
        };
        ownership
            .renew_assignment(output_id, fence)
            .await
            .unwrap_or(false)
    }

    /// Marks a failed remote assignment terminal so the requester stops waiting
    /// and a later request can acquire the output.
    pub async fn fail_remote_assignment(&self, output_id: &str, fence: i64, error: &str) {
        let Some(ownership) = &self.ownership else {
            return;
        };
        let db = ownership.database();
        match db.writer().acquire().await {
            Ok(mut conn) => {
                if let Err(err) = ferrofin_db::cluster_transcodes::finish(
                    &mut conn,
                    output_id,
                    ownership.owner(),
                    fence,
                    "failed",
                    Some(error),
                )
                .await
                {
                    tracing::warn!(%err, output_id, "could not fail a remote transcode assignment");
                }
            }
            Err(err) => {
                tracing::warn!(%err, output_id, "could not open a writer for a failed assignment");
            }
        }
    }

    /// Whether this manager has shared transcode ownership configured (the
    /// PostgreSQL runtime). SQLite keeps the single-process registry.
    #[must_use]
    pub fn has_transcode_ownership(&self) -> bool {
        self.ownership.is_some()
    }

    /// This pod's id in the ownership table, when shared ownership is on.
    #[must_use]
    pub fn transcode_owner(&self) -> Option<&str> {
        self.ownership.as_ref().map(|ownership| ownership.owner())
    }

    /// Whether the entry for `handle` only follows another pod's owned output
    /// (no local process behind it).
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn is_attached(&self, handle: &TranscodingJobHandle) -> bool {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter().any(|job| {
            job.attached
                && job.handle.job_type == handle.job_type
                && job.handle.path.eq_ignore_ascii_case(&handle.path)
        })
    }

    /// The generation an attached entry follows, if any.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn attached_generation(
        &self,
        handle: &TranscodingJobHandle,
    ) -> Option<TranscodeGeneration> {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter()
            .find(|job| {
                job.handle.job_type == handle.job_type
                    && job.handle.path.eq_ignore_ascii_case(&handle.path)
            })
            .and_then(|job| job.attached_generation.clone())
    }

    /// The playlist path a job writes today: its generation's when owned (or
    /// attached), else the planner's canonical path.
    ///
    /// # Panics
    ///
    /// Panics if the internal job-registry mutex has been poisoned.
    #[must_use]
    pub fn job_playlist_path(&self, handle: &TranscodingJobHandle) -> Option<PathBuf> {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        let job = jobs.iter().find(|job| {
            job.handle.job_type == handle.job_type
                && job.handle.path.eq_ignore_ascii_case(&handle.path)
        })?;
        job.running
            .as_ref()
            .map(|running| running.playlist_path.clone())
            .or_else(|| {
                job.attached_generation
                    .as_ref()
                    .map(|generation| PathBuf::from(&generation.playlist_path))
            })
    }

    /// The current generation for `output_id`, resolved from the ownership
    /// row on every read. The database is the only authority (D1/D3): a stale
    /// local owner never serves its old generation once another pod took over.
    async fn current_generation_by_id(&self, output_id: &str) -> Option<TranscodeGeneration> {
        let ownership = self.ownership.as_ref()?;
        match ownership.current(output_id).await {
            Ok(generation) => generation,
            Err(error) => {
                tracing::debug!(%error, output_id, "resolving a transcode generation failed");
                None
            }
        }
    }

    /// The generation the row names for the planner's canonical playlist path,
    /// or `None` when no ownership row exists (SQLite single process).
    pub async fn transcode_generation(
        &self,
        canonical_playlist: &Path,
    ) -> Option<TranscodeGeneration> {
        let output_id = canonical_playlist.file_stem()?.to_str()?;
        self.current_generation_by_id(output_id).await
    }

    /// Whether `canonical_playlist`'s output has a live owner right now, judged
    /// on the database clock. `false` on SQLite (no shared ownership) or when
    /// the lease expired/was released/handed off, which is when this pod may
    /// take over (DT-06).
    pub async fn generation_live_for_path(&self, canonical_playlist: &Path) -> bool {
        let Some(output_id) = canonical_playlist.file_stem().and_then(|s| s.to_str()) else {
            return false;
        };
        let Some(ownership) = &self.ownership else {
            return false;
        };
        match ownership.current_live(output_id).await {
            Ok(Some((_, live))) => live,
            _ => false,
        }
    }

    /// The current generation and whether a live owner holds it, for the HLS
    /// request path's takeover decision.
    pub async fn generation_status(
        &self,
        canonical_playlist: &Path,
    ) -> Option<(TranscodeGeneration, bool)> {
        let output_id = canonical_playlist.file_stem()?.to_str()?;
        let ownership = self.ownership.as_ref()?;
        ownership.current_live(output_id).await.ok().flatten()
    }

    /// Records this pod's activity for the output behind `canonical_playlist`
    /// so another pod's owner sees a consumer served from the share (DT-08).
    pub async fn touch_cluster_activity(&self, canonical_playlist: &Path) {
        let Some(output_id) = canonical_playlist.file_stem().and_then(|s| s.to_str()) else {
            return;
        };
        self.touch_cluster_activity_id(output_id).await;
    }

    /// Records this pod's activity under an explicit output id (a legacy
    /// init/segment route resolves its canonical id first).
    pub async fn touch_cluster_activity_id(&self, output_id: &str) {
        let Some(ownership) = &self.ownership else {
            return;
        };
        if let Err(error) = ownership.touch_activity(output_id).await {
            tracing::debug!(%error, output_id, "touching cross-pod transcode activity failed");
        }
    }

    /// Resolves a committed segment file for `canonical_playlist` and
    /// `index`, or `None` when it is not visible.
    ///
    /// With shared ownership configured, a missing row is never bypassed by a
    /// stray canonical file: the database decides visibility (D1). Current
    /// generation segments are served only up to `CompletedSegment`; a segment
    /// below `RunStartSegment` is resolved from older generations (descending
    /// fence), with the directory scan on the blocking pool.
    pub async fn resolve_committed_segment(
        &self,
        canonical_playlist: &Path,
        index: i32,
        ext: &str,
    ) -> Option<PathBuf> {
        let canonical = segment_path(canonical_playlist, index, ext);
        if self.ownership.is_none() {
            return tokio::fs::try_exists(&canonical)
                .await
                .unwrap_or(false)
                .then_some(canonical);
        }
        let generation = self.transcode_generation(canonical_playlist).await?;
        let extension = if ext.is_empty() {
            generation.segment_extension.clone()
        } else {
            ext.to_owned()
        };
        if i64::from(index) >= generation.run_start_segment {
            if i64::from(index) > generation.completed_segment {
                return None;
            }
            let path = segment_path(Path::new(&generation.playlist_path), index, &extension);
            return tokio::fs::try_exists(&path)
                .await
                .unwrap_or(false)
                .then_some(path);
        }
        // An older generation's segment named by a playlist from before the
        // takeover: scan older generations newest-first off the runtime worker.
        let (root, output_id, current_fence, playlist_file) = (
            canonical_playlist.parent()?.to_path_buf(),
            canonical_playlist.file_stem()?.to_str()?.to_owned(),
            generation.fence,
            PathBuf::from(Path::new(&generation.playlist_path).file_name()?),
        );
        let ext_owned = extension;
        tokio::task::spawn_blocking(move || {
            find_older_generation_segment(
                &root,
                &output_id,
                current_fence,
                &playlist_file,
                index,
                &ext_owned,
            )
        })
        .await
        .ok()
        .flatten()
    }

    /// Reads the [`RunningJob`] for `handle` under the lock, mapping it with `f`.
    fn with_running<R>(
        &self,
        handle: &TranscodingJobHandle,
        f: impl FnOnce(&RunningJob) -> R,
    ) -> Option<R> {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter()
            .find(|j| {
                j.handle.job_type == handle.job_type
                    && j.handle.path.eq_ignore_ascii_case(&handle.path)
            })
            .and_then(|j| j.running.as_ref())
            .map(f)
    }

    fn with_running_mut<R>(
        &self,
        handle: &TranscodingJobHandle,
        f: impl FnOnce(&mut RunningJob) -> R,
    ) -> Option<R> {
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        jobs.iter_mut()
            .find(|j| {
                j.handle.job_type == handle.job_type
                    && j.handle.path.eq_ignore_ascii_case(&handle.path)
            })
            .and_then(|j| j.running.as_mut())
            .map(f)
    }

    /// Finishes the job's DT-11 tracker with the actual outcome before a
    /// teardown path (normal teardown still finishes `Finished` itself).
    fn finish_job_metrics(&self, handle: &TranscodingJobHandle, result: JobResult) {
        self.with_running_mut(handle, |running| {
            if let Some(tracker) = running.metrics.take() {
                tracker.finish(result);
            }
        });
    }
}

/// Runs one pass of the singleton loop `task`, so that a panic ends the pass
/// and not the loop, whose next tick is the retry (LOGGING.md §7).
///
/// `failing` carries the loop's streak: the first panic logs at `error`, the
/// ones straight after it at `debug` (a poisoned lock would otherwise repeat
/// it every tick, beside the panic hook's own line), and the first pass to
/// finish after them at `info`.
async fn survive_panic(task: &'static str, failing: &mut bool, pass: impl Future) {
    match futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(pass)).await {
        Ok(_) => {
            if std::mem::take(failing) {
                tracing::info!(task, "transcode loop recovered: a pass finished again");
            }
        }
        Err(payload) => {
            let panic = ferrofin_util::panic::message(payload.as_ref());
            if std::mem::replace(failing, true) {
                tracing::debug!(task, panic, "transcode loop pass panicked again");
            } else {
                tracing::error!(
                    task,
                    panic,
                    "transcode loop pass panicked; the loop goes on at its next tick"
                );
            }
        }
    }
}

/// Readies the disk for an admitted job and logs its start: its ffmpeg log path,
/// its output directory (`Directory.CreateDirectory(Path.GetDirectoryName(outputPath))`)
/// and its display label. Both directories are created on the blocking pool,
/// never inline on a runtime worker.
async fn prepare_transcode_output(
    program: &str,
    state: &EncodingJobInfo,
    output_path: &Path,
    arguments: &[String],
    log_dir: &Path,
) -> Result<(PathBuf, PathBuf, String), String> {
    let log_path = prepare_ffmpeg_log(log_dir, state).await?;
    let display = trace_transcode_start(program, state, arguments);
    let directory = output_path
        .parent()
        .ok_or_else(|| format!("output path {} has no parent", output_path.display()))?
        .to_path_buf();
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|e| format!("create output dir {}: {e}", directory.display()))?;
    Ok((log_path, directory, display))
}

/// Resolves this job's ffmpeg stderr log path inside `log_dir`, creating the
/// directory first.
///
/// Upstream opens the `FileStream` directly on
/// `ApplicationPaths.LogDirectoryPath`, which its Serilog sink has already
/// created at boot; here the directory may not exist yet on a fresh install, and
/// a missing one would fail the spawn.
async fn prepare_ffmpeg_log(log_dir: &Path, state: &EncodingJobInfo) -> Result<PathBuf, String> {
    tokio::fs::create_dir_all(log_dir)
        .await
        .map_err(|e| format!("create log dir {}: {e}", log_dir.display()))?;
    let path = log_dir.join(ffmpeg_log_file_name(state));
    tracing::debug!(log = ?path, "ffmpeg stderr log");
    Ok(path)
}

/// The ffmpeg stderr log file name for `state`, inside the server log directory.
///
/// Port of the naming block of `TranscodeManager.StartFfMpeg`
/// (`MediaBrowser.MediaEncoding/Transcoding/TranscodeManager.cs:451-467` at
/// `v12.4`):
///
/// ```text
/// var logFilePrefix = "FFmpeg.Transcode-";
/// if (state.VideoRequest is not null && IsCopyCodec(state.OutputVideoCodec))
///     logFilePrefix = IsCopyCodec(state.OutputAudioCodec) ? "FFmpeg.Remux-" : "FFmpeg.DirectStream-";
/// if (state.VideoRequest is null && IsCopyCodec(state.OutputAudioCodec))
///     logFilePrefix = "FFmpeg.Remux-";
/// … $"{logFilePrefix}{DateTime.Now:yyyy-MM-dd_HH-mm-ss}_{state.Request.MediaSourceId}_{Guid.NewGuid().ToString()[..8]}.log"
/// ```
///
/// `state.VideoRequest is not null` is [`EncodingJobInfo::is_input_video`]
/// (the same predicate the hardware-decode port already spells that way).
/// `Request.MediaSourceId` is the id the request sent, never the source it
/// resolved to, so a request that named none leaves the middle part empty
/// (`FFmpeg.Remux-2026-10-23_22-06-33__46340374.log`). It is not filtered, as
/// upstream's is not: an id a file name cannot hold fails the log's creation.
///
/// `DateTime.Now` is **local** time upstream, and stays local here — these names
/// are read by a human next to `log_*.log` files stamped the same way.
#[must_use]
pub fn ffmpeg_log_file_name(state: &EncodingJobInfo) -> String {
    let video_copy = EncodingJobInfo::is_copy_codec(state.output_video_codec.as_deref());
    let audio_copy = EncodingJobInfo::is_copy_codec(state.output_audio_codec.as_deref());
    let prefix = if state.is_input_video && video_copy {
        if audio_copy {
            "FFmpeg.Remux-"
        } else {
            "FFmpeg.DirectStream-"
        }
    } else if !state.is_input_video && audio_copy {
        "FFmpeg.Remux-"
    } else {
        "FFmpeg.Transcode-"
    };
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let media_source_id = state
        .base_request
        .media_source_id
        .as_deref()
        .unwrap_or_default();
    // `Guid.NewGuid().ToString()[..8]` — the first 8 chars of the dashed form,
    // i.e. 8 hex digits, purely to keep two same-second jobs apart.
    let unique: String = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
    format!("{prefix}{stamp}_{media_source_id}_{unique}.log")
}

/// How many trailing bytes of an ffmpeg stderr log [`stderr_log_tail`] reads.
///
/// Comfortably more than the four lines it keeps (ffmpeg's longest lines are a
/// couple of hundred bytes), and small enough that a multi-megabyte log from a
/// long-running job costs one 16 kB read instead of a full slurp.
///
/// ponytail: tuning knob — a candidate server setting if an operator ever wants
/// a longer diagnostic tail.
const STDERR_TAIL_BYTES: u64 = 16 * 1024;

/// Reads at most the last `max_bytes` of `path` as lossy UTF-8, dropping the
/// first (possibly partial) line when the file was longer than that. Empty on
/// any I/O error.
fn read_tail(path: &Path, max_bytes: u64) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let truncated = len > max_bytes;
    if truncated && file.seek(SeekFrom::Start(len - max_bytes)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(usize::try_from(len.min(max_bytes)).unwrap_or(0));
    if file.take(max_bytes).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        // The window opened mid-line; that fragment is not a whole log line.
        text.find('\n')
            .map_or(String::new(), |i| text[i + 1..].to_owned())
    } else {
        text
    }
}

/// The last few lines of ffmpeg's stderr log, formatted for appending to the
/// exit-code error (empty when the log is absent or empty).
///
/// A failed transcode's bare exit code says nothing; stderr names the cause
/// (unreadable input, bad arguments).
///
/// Only the last [`STDERR_TAIL_BYTES`] are read. The log is small when a
/// transcode fails to *start*, but this is also called when a long-running job
/// dies mid-stream (`wait_for_segment`), and ffmpeg's stderr
/// grows at roughly 0.4 kB per wall-clock second of encoding (measured): a
/// two-hour job leaves a multi-megabyte log. Reading it whole would put that
/// much blocking I/O — and, via the returned string, that much log line and
/// HTTP error body — on every failed segment request, exactly when a source is
/// killing ffmpeg repeatedly. The read runs on the blocking pool, never inline
/// on a runtime worker (gl-1804); a hop that fails reads as an empty log.
async fn stderr_log_tail(log_path: &Path) -> String {
    let log_path = log_path.to_path_buf();
    let contents = tokio::task::spawn_blocking(move || read_tail(&log_path, STDERR_TAIL_BYTES))
        .await
        .unwrap_or_default();
    let lines: Vec<&str> = contents.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines
        .iter()
        .rev()
        .take(4)
        .rev()
        .copied()
        .collect::<Vec<_>>();
    if tail.is_empty() {
        String::new()
    } else {
        format!("; stderr tail: {}", tail.join(" | "))
    }
}

/// The on-disk path of segment `index` for `playlist`.
///
/// Port of `GetSegmentPath`: `<folder>/<playlist-stem><index><ext>`.
fn segment_path(playlist: &Path, index: i32, extension: &str) -> PathBuf {
    let folder = playlist.parent().unwrap_or_else(|| Path::new(""));
    let stem = playlist
        .file_stem()
        .map_or_default(|s| s.to_string_lossy().into_owned());
    folder.join(format!("{stem}{index}{extension}"))
}

#[async_trait]
impl<S: SessionReporter, C: FileCleaner> TranscodeManager for TranscodeManagerImpl<S, C> {
    async fn get_transcoding_job_by_session(
        &self,
        play_session_id: &str,
    ) -> Result<Option<TranscodingJobHandle>, ServiceError> {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        Ok(jobs
            .iter()
            .find(|j| {
                j.handle
                    .play_session_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(play_session_id))
            })
            .map(|j| j.handle.clone()))
    }

    async fn get_transcoding_job_by_path(
        &self,
        path: &str,
        job_type: TranscodingJobType,
    ) -> Result<Option<TranscodingJobHandle>, ServiceError> {
        let jobs = self.jobs.lock().expect("jobs lock poisoned");
        Ok(jobs
            .iter()
            .find(|j| j.handle.job_type == job_type && j.handle.path.eq_ignore_ascii_case(path))
            .map(|j| j.handle.clone()))
    }

    async fn ping_transcoding_job(
        &self,
        play_session_id: &str,
        is_user_paused: Option<bool>,
    ) -> Result<(), ServiceError> {
        if play_session_id.trim().is_empty() {
            return Err(ServiceError::invalid_input("playSessionId is empty"));
        }
        let mut jobs = self.jobs.lock().expect("jobs lock poisoned");
        for job in jobs.iter_mut().filter(|j| {
            j.handle
                .play_session_id
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(play_session_id))
        }) {
            if let Some(paused) = is_user_paused {
                job.is_user_paused = paused;
            }
            // Refresh the kill-timer window for the job type (PingTimer): the
            // idle countdown restarts from this ping.
            job.ping_timeout_ms = RegisteredJob::ping_timeout_for(job.handle.job_type);
            job.last_activity = std::time::Instant::now();
        }
        Ok(())
    }

    async fn kill_transcoding_jobs(
        &self,
        device_id: &str,
        play_session_id: Option<&str>,
        delete_files: bool,
    ) -> Result<(), ServiceError> {
        // The jobs are stopped one after another, as each `KillTranscodingJob`
        // runs its `Stop` before `Task.WhenAll` sees it; their deletions run
        // on tasks of their own, together, and are awaited here (a caller that
        // gives up waiting leaves them running).
        for deletion in self
            .kill_matching(device_id, play_session_id, delete_files)
            .await
        {
            if let Err(error) = deletion.await {
                tracing::error!(%error, "deleting a killed transcode's partial files failed");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use ferrofin_traits::media_encoding::{
        TranscodeManager, TranscodingJobHandle, TranscodingJobType, TranscodingProgress,
    };

    use super::{
        HLS_PING_TIMEOUT_MS, NoopSessionReporter, PROGRESSIVE_PING_TIMEOUT_MS, SessionReporter,
        TranscodeManagerImpl,
    };

    fn handle(
        session: &str,
        path: &str,
        job_type: TranscodingJobType,
        device: &str,
    ) -> TranscodingJobHandle {
        TranscodingJobHandle {
            play_session_id: Some(session.to_owned()),
            path: path.to_owned(),
            job_type,
            device_id: Some(device.to_owned()),
            live_stream_id: None,
            media_source: None,
            user_id: None,
        }
    }

    fn manager() -> TranscodeManagerImpl<NoopSessionReporter> {
        TranscodeManagerImpl::new(NoopSessionReporter)
    }

    #[tokio::test]
    async fn lookup_by_session_and_path() {
        let m = manager();
        m.register_job(handle("s1", "/t/a.m3u8", TranscodingJobType::Hls, "dev1"));
        assert!(
            m.get_transcoding_job_by_session("s1")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            m.get_transcoding_job_by_session("nope")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            m.get_transcoding_job_by_path("/t/a.m3u8", TranscodingJobType::Hls)
                .await
                .unwrap()
                .is_some()
        );
        // Wrong type does not match.
        assert!(
            m.get_transcoding_job_by_path("/t/a.m3u8", TranscodingJobType::Progressive)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn ping_timeout_matches_job_type() {
        let m = manager();
        m.register_job(handle("hls", "/t/a.m3u8", TranscodingJobType::Hls, "dev1"));
        m.register_job(handle(
            "prog",
            "/t/b.mp4",
            TranscodingJobType::Progressive,
            "dev1",
        ));
        assert_eq!(m.ping_timeout_for_session("hls"), Some(HLS_PING_TIMEOUT_MS));
        assert_eq!(
            m.ping_timeout_for_session("prog"),
            Some(PROGRESSIVE_PING_TIMEOUT_MS)
        );
    }

    #[tokio::test]
    async fn ping_empty_session_is_invalid() {
        let m = manager();
        assert!(m.ping_transcoding_job("  ", None).await.is_err());
    }

    #[tokio::test]
    async fn kill_by_session_removes_only_that_job() {
        let m = manager();
        m.register_job(handle("s1", "/t/a.m3u8", TranscodingJobType::Hls, "dev1"));
        m.register_job(handle("s2", "/t/b.m3u8", TranscodingJobType::Hls, "dev1"));
        m.kill_transcoding_jobs("dev1", Some("s1"), true)
            .await
            .unwrap();
        assert_eq!(m.active_job_count(), 1);
        assert!(
            m.get_transcoding_job_by_session("s2")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn kill_by_device_removes_all_device_jobs() {
        let m = manager();
        m.register_job(handle("s1", "/t/a.m3u8", TranscodingJobType::Hls, "dev1"));
        m.register_job(handle("s2", "/t/b.m3u8", TranscodingJobType::Hls, "dev1"));
        m.register_job(handle("s3", "/t/c.m3u8", TranscodingJobType::Hls, "dev2"));
        m.kill_transcoding_jobs("dev1", None, false).await.unwrap();
        assert_eq!(m.active_job_count(), 1);
    }

    /// A reporter that records the kills it was asked to perform.
    #[derive(Default)]
    pub(super) struct RecordingReporter {
        /// `(path, delete_files, close_live_stream)` per teardown.
        pub(super) killed: Mutex<Vec<(String, bool, bool)>>,
        /// `(device_id, accelerator, video_codec)` per started job.
        pub(super) started: Mutex<Vec<(String, super::HardwareAccelerationType, Option<String>)>>,
        /// The device of each job whose ffmpeg never started.
        pub(super) failed: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SessionReporter for RecordingReporter {
        async fn report_started(
            &self,
            job: &TranscodingJobHandle,
            info: ferrofin_model::session::TranscodingInfo,
        ) {
            self.started.lock().unwrap().push((
                job.device_id.clone().unwrap_or_default(),
                info.hardware_acceleration_type
                    .unwrap_or(super::HardwareAccelerationType::none),
                info.video_codec,
            ));
        }
        async fn on_job_failed_to_start(&self, job: &TranscodingJobHandle) {
            self.failed
                .lock()
                .unwrap()
                .push(job.device_id.clone().unwrap_or_default());
        }
        async fn report_progress(
            &self,
            _job: &TranscodingJobHandle,
            _progress: TranscodingProgress,
        ) {
        }
        async fn on_job_killed(
            &self,
            job: &TranscodingJobHandle,
            delete_files: bool,
            close_live_stream: bool,
        ) {
            self.killed
                .lock()
                .unwrap()
                .push((job.path.clone(), delete_files, close_live_stream));
        }
    }

    #[tokio::test]
    async fn kill_notifies_reporter_with_delete_flag() {
        let reporter = Arc::new(RecordingReporter::default());
        let m = TranscodeManagerImpl::new(ReporterHandle(Arc::clone(&reporter)));
        m.register_job(handle("s1", "/t/a.m3u8", TranscodingJobType::Hls, "dev1"));
        m.kill_transcoding_jobs("dev1", Some("s1"), true)
            .await
            .unwrap();
        let killed = reporter.killed.lock().unwrap();
        assert_eq!(killed.len(), 1);
        // `KillTranscodingJobs` is `closeLiveStream: false`: the stop report
        // releases the live stream, not the kill.
        assert_eq!(killed[0], ("/t/a.m3u8".to_owned(), true, false));
    }

    #[tokio::test]
    async fn only_the_idle_reaper_asks_teardown_to_release_the_live_stream() {
        // Upstream's two callers differ exactly here: `OnTranscodeKillTimerStopped`
        // passes `closeLiveStream: true` (the consumer is gone for good),
        // `KillTranscodingJobs` passes `false`.
        let reporter = Arc::new(RecordingReporter::default());
        let m = TranscodeManagerImpl::new(ReporterHandle(Arc::clone(&reporter)));
        let job = handle("s2", "/t/b.m3u8", TranscodingJobType::Hls, "dev2");
        m.register_job(job);
        // No consumer, and the ping timeout already elapsed → reaped.
        {
            let mut jobs = m.jobs.lock().unwrap();
            jobs[0].ping_timeout_ms = -1;
        }
        let reaped = m.reap_idle_jobs().await;
        assert_eq!(reaped.len(), 1);
        let killed = reporter.killed.lock().unwrap();
        assert_eq!(killed[0], ("/t/b.m3u8".to_owned(), true, true));
    }

    /// Adapter so an `Arc<RecordingReporter>` satisfies the `SessionReporter`
    /// bound by value.
    pub(super) struct ReporterHandle(pub(super) Arc<RecordingReporter>);

    #[async_trait]
    impl SessionReporter for ReporterHandle {
        async fn report_started(
            &self,
            job: &TranscodingJobHandle,
            info: ferrofin_model::session::TranscodingInfo,
        ) {
            self.0.report_started(job, info).await;
        }
        async fn on_job_failed_to_start(&self, job: &TranscodingJobHandle) {
            self.0.on_job_failed_to_start(job).await;
        }
        async fn report_progress(&self, job: &TranscodingJobHandle, progress: TranscodingProgress) {
            self.0.report_progress(job, progress).await;
        }
        async fn on_job_killed(
            &self,
            job: &TranscodingJobHandle,
            delete_files: bool,
            close_live_stream: bool,
        ) {
            self.0
                .on_job_killed(job, delete_files, close_live_stream)
                .await;
        }
    }

    /// A reporter whose first `panics` teardowns panic, as a fault part-way
    /// through a sweep would, and which records the paths of the rest.
    #[derive(Default)]
    struct FaultyReporter {
        panics: std::sync::atomic::AtomicUsize,
        killed: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SessionReporter for FaultyReporter {
        async fn report_started(
            &self,
            _job: &TranscodingJobHandle,
            _info: ferrofin_model::session::TranscodingInfo,
        ) {
        }
        async fn on_job_failed_to_start(&self, _job: &TranscodingJobHandle) {}
        async fn report_progress(
            &self,
            _job: &TranscodingJobHandle,
            _progress: TranscodingProgress,
        ) {
        }
        async fn on_job_killed(
            &self,
            job: &TranscodingJobHandle,
            _delete_files: bool,
            _close_live_stream: bool,
        ) {
            use std::sync::atomic::Ordering;
            if self
                .panics
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                panic!("teardown of {} failed", job.path);
            }
            self.killed.lock().unwrap().push(job.path.clone());
        }
    }

    /// A sweep that panics ends that sweep only: the reaper logs it with its
    /// `task` and sweeps again at the next tick, reaping the jobs the panic cut
    /// it off from. A second panic in a row is not logged above `debug`, and
    /// the first sweep to finish after them says so at `info`.
    #[tokio::test(start_paused = true)]
    async fn a_panicking_sweep_is_logged_and_the_reaper_sweeps_again_next_tick() {
        use crate::configuration::reader::tests::CapturedLogs;
        let reporter = Arc::new(FaultyReporter {
            panics: 2.into(),
            ..FaultyReporter::default()
        });
        let m = Arc::new(TranscodeManagerImpl::new(Arc::clone(&reporter)));
        for (session, path) in [
            ("s1", "/t/a.m3u8"),
            ("s2", "/t/b.m3u8"),
            ("s3", "/t/c.m3u8"),
        ] {
            m.register_job(handle(session, path, TranscodingJobType::Hls, "dev1"));
        }
        for job in m.jobs.lock().unwrap().iter_mut() {
            job.ping_timeout_ms = -1;
        }

        let logs = CapturedLogs::default();
        let guard = logs.install();
        let reaper = tokio::spawn(TranscodeManagerImpl::run_idle_reaper(
            Arc::downgrade(&m),
            std::time::Duration::from_secs(10),
        ));
        // Each sweep reaches one job: the first two panic in its teardown.
        for _ in 0..60 {
            if m.active_job_count() == 0 && !reporter.killed.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        drop(guard);

        assert!(!reaper.is_finished(), "the reaper ended at its first panic");
        reaper.abort();
        assert_eq!(*reporter.killed.lock().unwrap(), ["/t/c.m3u8"]);
        assert_eq!(m.active_job_count(), 0);
        let reaper_lines = |level| -> Vec<String> {
            logs.lines_at(level)
                .into_iter()
                .filter(|line| line.contains("task=\"transcode_idle_reaper\""))
                .collect()
        };
        let errors = reaper_lines("ERROR");
        assert!(
            errors.len() == 1 && errors[0].contains("teardown of /t/a.m3u8 failed"),
            "{errors:#?}"
        );
        // In the loop's own root span (LOGGING.md, rule 4).
        assert!(
            errors[0].contains(r#" transcode_idle_reaper{trigger="startup"}: "#),
            "{errors:#?}"
        );
        let repeats = reaper_lines("DEBUG");
        assert!(
            repeats.len() == 1 && repeats[0].contains("teardown of /t/b.m3u8 failed"),
            "{repeats:#?}"
        );
        let recovered = reaper_lines("INFO");
        assert_eq!(recovered.len(), 1, "{recovered:#?}");
    }

    /// gl-141: the reaper holds its manager weakly, so dropping a server
    /// lifetime's manager ends the reaper instead of keeping the manager, and
    /// the session graph its reporter holds, alive across an in-process restart.
    #[tokio::test(start_paused = true)]
    async fn the_idle_reaper_ends_once_its_manager_is_dropped() {
        let m = Arc::new(manager());
        let reaper = tokio::spawn(TranscodeManagerImpl::run_idle_reaper(
            Arc::downgrade(&m),
            std::time::Duration::from_secs(10),
        ));
        drop(m);
        tokio::time::timeout(std::time::Duration::from_secs(60), reaper)
            .await
            .expect("the reaper outlived its manager")
            .expect("the reaper panicked");
    }

    /// gl-141: the end of a server lifetime kills every job, busy or idle,
    /// deleting its partial output and releasing its tuner, so no ffmpeg
    /// outlives the lifetime that started it.
    #[tokio::test]
    async fn shutdown_kills_and_removes_every_job() {
        let reporter = Arc::new(RecordingReporter::default());
        let m = TranscodeManagerImpl::new(ReporterHandle(Arc::clone(&reporter)));
        m.register_job(handle("s1", "/t/a.m3u8", TranscodingJobType::Hls, "dev1"));
        m.register_job(handle(
            "s2",
            "/t/b.mkv",
            TranscodingJobType::Progressive,
            "dev2",
        ));
        // A consumer mid-request keeps a job off the idle reaper's list.
        m.jobs.lock().unwrap()[0].active_request_count = 1;

        m.shutdown().await;

        assert_eq!(m.active_job_count(), 0);
        let mut killed = reporter.killed.lock().unwrap().clone();
        killed.sort();
        assert_eq!(
            killed,
            [
                ("/t/a.m3u8".to_owned(), true, true),
                ("/t/b.mkv".to_owned(), true, true)
            ]
        );
    }
}

/// Tests for the `start_ffmpeg` spawn orchestration, driven by the
/// [`FakeSegmentTranscoder`] seam so no real ffmpeg is involved.
#[cfg(test)]
mod start_ffmpeg_tests {
    use crate::encoding_helper::TranscodeDisplayNames;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::Mutex;

    use ferrofin_model::dto::MediaSourceInfo;
    use ferrofin_model::entities::HardwareAccelerationType;
    use ferrofin_traits::media_encoding::{TranscodeManager, TranscodingJobType};

    use super::{
        FileCleaner, FsFileCleaner, HLS_PING_TIMEOUT_MS, HeldLiveStream, NoopSessionReporter,
        PartialFilesError, StartFfMpegRequest, StartFfmpegError, TranscodeManagerImpl,
        ffmpeg_log_file_name,
    };
    use crate::encoding_helper::{BaseEncodingJobOptions, EncodingJobInfo};
    use crate::transcoding::ownership::{ClaimOutcome, TranscodeOwnership, job_for_output};
    use crate::transcoding::segment_transcoder::{FakeScript, FakeSegmentTranscoder};
    use ferrofin_db::cluster_transcodes;
    use ferrofin_db::test_support::test_db;

    /// Builds a `StartFfMpegRequest` for `state`/`output_path` with `args`,
    /// logging into the output directory (the real server passes its log dir).
    fn ffmpeg_req<'a>(
        state: &'a EncodingJobInfo,
        output_path: &'a Path,
        args: Vec<String>,
    ) -> StartFfMpegRequest<'a> {
        StartFfMpegRequest {
            env: Vec::new(),
            hardware_acceleration_type: ferrofin_model::entities::HardwareAccelerationType::none,
            program: "ffmpeg",
            state,
            output_path,
            arguments: args,
            log_dir: output_path
                .parent()
                .map_or_default(std::path::Path::to_path_buf),
            working_dir: None,
            user_id: None,
            live_stream: None,
            enable_hardware_encoding: false,
        }
    }

    /// Builds an HLS `EncodingJobInfo` writing its playlist at `output_path`.
    fn state(output_path: &Path, wait_for: Option<&Path>) -> EncodingJobInfo {
        EncodingJobInfo {
            display: TranscodeDisplayNames::default(),
            base_request: BaseEncodingJobOptions::default(),
            video_stream: None,
            audio_stream: None,
            subtitle_stream: None,
            media_source: MediaSourceInfo::default(),
            output_video_codec: None,
            output_audio_codec: None,
            output_video_bitrate: None,
            output_audio_bitrate: None,
            output_audio_channels: None,
            output_container: None,
            output_file_path: output_path.to_string_lossy().into_owned(),
            input_container: None,
            is_input_video: true,
            subtitle_delivery_method: ferrofin_model::dlna::SubtitleDeliveryMethod::Encode,
            trimmed_subtitle_path: None,
            transcode_reasons: ferrofin_model::session::TranscodeReasons::empty(),
            run_time_ticks: None,
            transcoding_type: TranscodingJobType::Hls,
            supported_video_codecs: Vec::new(),
            supported_audio_codecs: Vec::new(),
            supported_subtitle_codecs: Vec::new(),
            segment_length_secs: 6,
            wait_for_path: wait_for.map(Path::to_path_buf),
            segment_container: Some("ts".to_owned()),
            play_session_id: Some("sess".to_owned()),
            device_id: Some("dev".to_owned()),
        }
    }

    fn manager() -> TranscodeManagerImpl<NoopSessionReporter> {
        TranscodeManagerImpl::new(NoopSessionReporter)
    }

    /// `ReportTranscodingProgress` publishes `TranscodeReasons =
    /// state.TranscodeReasons`, as the JSON list in ascending bit order.
    #[test]
    fn the_session_info_reports_the_jobs_transcode_reasons() {
        use ferrofin_model::session::{TranscodeReason, TranscodeReasons};
        let mut st = state(Path::new("/transcodes/out.m3u8"), None);
        st.transcode_reasons =
            TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED | TranscodeReasons::CONTAINER_NOT_SUPPORTED;
        let info = super::transcoding_info(
            &st,
            ferrofin_model::entities::HardwareAccelerationType::none,
        );
        assert_eq!(
            info.transcode_reasons,
            [
                TranscodeReason::ContainerNotSupported,
                TranscodeReason::AudioCodecNotSupported
            ]
        );
    }

    #[test]
    fn the_ffmpeg_log_name_is_jellyfins_prefix_stamp_source_unique() {
        // `TranscodeManager.StartFfMpeg` (v12.4:451-467). The whole point of
        // the name is that it lands in the LOG directory and is recognisable
        // there: `GET /System/Logs` lists it and the dashboard downloads it.
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("out.m3u8");
        let mut st = state(&playlist, None);
        st.base_request.media_source_id = Some("abc123".to_owned());

        // Video job, nothing copied -> full transcode.
        st.output_video_codec = Some("libx264".to_owned());
        st.output_audio_codec = Some("aac".to_owned());
        let name = ffmpeg_log_file_name(&st);
        assert!(name.starts_with("FFmpeg.Transcode-"), "{name}");
        assert_eq!(
            std::path::Path::new(&name)
                .extension()
                .and_then(|e| e.to_str()),
            Some("log"),
            "{name}"
        );
        assert!(name.contains("_abc123_"), "{name}");
        // {prefix}{yyyy-MM-dd_HH-mm-ss}_{mediaSourceId}_{8 hex}.log
        let tail = name.trim_end_matches(".log");
        let unique = tail.rsplit('_').next().unwrap();
        assert_eq!(unique.len(), 8, "{name}");
        assert!(unique.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
        let stamp = &name["FFmpeg.Transcode-".len()..]
            ["FFmpeg.Transcode-".len() - "FFmpeg.Transcode-".len().."0000-00-00_00-00-00".len()];
        // `yyyy-MM-dd_HH-mm-ss`, local time as `DateTime.Now` is.
        assert_eq!(stamp.len(), 19, "{name}");
        assert_eq!(&stamp[4..5], "-", "{name}");
        assert_eq!(&stamp[10..11], "_", "{name}");

        // Video copied, audio transcoded -> DirectStream.
        st.output_video_codec = Some("copy".to_owned());
        assert!(ffmpeg_log_file_name(&st).starts_with("FFmpeg.DirectStream-"));

        // Both copied -> Remux.
        st.output_audio_codec = Some("copy".to_owned());
        assert!(ffmpeg_log_file_name(&st).starts_with("FFmpeg.Remux-"));

        // Audio-only job with a copied audio stream -> Remux (the second C# if).
        st.is_input_video = false;
        st.output_video_codec = None;
        assert!(ffmpeg_log_file_name(&st).starts_with("FFmpeg.Remux-"));

        // Audio-only job that re-encodes -> Transcode.
        st.output_audio_codec = Some("libmp3lame".to_owned());
        assert!(ffmpeg_log_file_name(&st).starts_with("FFmpeg.Transcode-"));

        // Two jobs in the same second do not collide.
        assert_ne!(ffmpeg_log_file_name(&st), ffmpeg_log_file_name(&st));
    }

    /// gl-835: the middle part is the `MediaSourceId` the request sent
    /// (`state.Request.MediaSourceId`), not the source it resolved to, so a
    /// request that named none leaves it empty, as Jellyfin's
    /// `FFmpeg.Remux-2026-10-23_22-06-33__46340374.log` does.
    #[rstest::rstest]
    #[case::sent(Some("4b8c8f"), "_4b8c8f_")]
    #[case::not_sent(None, "__")]
    fn the_ffmpeg_log_name_carries_the_requests_media_source_id(
        #[case] sent: Option<&str>,
        #[case] middle: &str,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = state(&tmp.path().join("out.m3u8"), None);
        st.base_request.media_source_id = sent.map(str::to_owned);
        st.media_source.id = Some("002a86e8320dd967eb3cf853deacafc4".to_owned());
        let name = ffmpeg_log_file_name(&st);
        let stamp_end = "FFmpeg.Transcode-".len() + "0000-00-00_00-00-00".len();
        assert_eq!(&name[stamp_end..stamp_end + middle.len()], middle, "{name}");
        assert!(!name.contains("002a86e8"), "{name}");
    }

    #[tokio::test]
    async fn the_stderr_log_lands_in_the_log_directory_not_beside_the_playlist() {
        // The regression this pins: Ferrofin used to write
        // `{playlist}.log` into the transcode temp dir, so `GET /System/Logs`
        // never listed a single ffmpeg log and the dashboard could not download
        // one — while Jellyfin's listing is full of `FFmpeg.Transcode-*.log`.
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("session").join("out.m3u8");
        let logs = tmp.path().join("logs");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, None);
        let mut req = ffmpeg_req(&st, &playlist, vec!["-i".to_owned()]);
        req.log_dir = logs.clone();
        m.start_ffmpeg(&fake, req).await.expect("start");

        // The log directory was created (the real spawn opens the file there,
        // the fake only records the request)…
        assert!(logs.is_dir(), "log dir created");
        // …the spawn was told to write into it, under Jellyfin's name…
        let spawned = fake.requests.lock().unwrap();
        assert_eq!(spawned.len(), 1);
        let log_path = &spawned[0].log_path;
        assert_eq!(log_path.parent(), Some(logs.as_path()), "{log_path:?}");
        let name = log_path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("FFmpeg."), "{name}");
        assert_eq!(log_path.extension().and_then(|e| e.to_str()), Some("log"));
        // …and nothing shaped like a log sits next to the playlist any more.
        assert!(!playlist.with_extension("log").exists());
    }

    /// The registry knows the first segment each job writes, from its own
    /// `-start_number` (the hls muxer's default 0 without one), so the
    /// segment path can tell its output from an earlier job's (gl-52).
    #[tokio::test]
    async fn a_job_records_the_first_segment_its_ffmpeg_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let args = |start: &[&str]| {
            ["-i", "in.mkv"]
                .iter()
                .chain(start)
                .map(|arg| (*arg).to_owned())
                .collect::<Vec<_>>()
        };
        let seek = tmp.path().join("seek").join("out.m3u8");
        let st = state(&seek, None);
        let handle = m
            .start_ffmpeg(
                &fake,
                ffmpeg_req(&st, &seek, args(&["-start_number", "15"])),
            )
            .await
            .expect("start");
        assert_eq!(m.segment_start_number(&handle), Some(15));

        let from_zero = tmp.path().join("zero").join("out.m3u8");
        let st = state(&from_zero, None);
        let handle = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &from_zero, args(&[])))
            .await
            .expect("start");
        assert_eq!(m.segment_start_number(&handle), Some(0));

        m.kill_and_remove(&handle, false, false).await;
        assert_eq!(m.segment_start_number(&handle), None, "no job, no start");
    }

    #[tokio::test]
    async fn a_starting_job_publishes_itself_to_the_session_layer() {
        // Without this the dashboard's transcode panel stays blank: the session
        // layer can store and serve the info, but nothing produced it until the
        // job start began reporting.
        use ferrofin_model::entities::HardwareAccelerationType;
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("session").join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let reporter = Arc::new(super::tests::RecordingReporter::default());
        let m = TranscodeManagerImpl::new(super::tests::ReporterHandle(Arc::clone(&reporter)));

        let mut st = state(&playlist, Some(&playlist));
        st.output_video_codec = Some("h264".to_owned());
        // `actual_output_video_codec` is None without a stream to describe,
        // exactly as upstream's is.
        st.video_stream = Some(ferrofin_model::entities_media::MediaStream {
            codec: Some("hevc".to_owned()),
            stream_type: ferrofin_model::entities::MediaStreamType::Video,
            ..ferrofin_model::entities_media::MediaStream::default()
        });
        let mut req = ffmpeg_req(&st, &playlist, vec!["-i".to_owned(), "in.mkv".to_owned()]);
        req.hardware_acceleration_type = HardwareAccelerationType::nvenc;
        m.start_ffmpeg(&fake, req).await.expect("start_ffmpeg");

        assert_eq!(
            *reporter.started.lock().unwrap(),
            vec![(
                "dev".to_owned(),
                HardwareAccelerationType::nvenc,
                // The re-encode target, not the source: a copy would report
                // `hevc` here instead.
                Some("h264".to_owned())
            )]
        );
    }

    #[tokio::test]
    async fn start_ffmpeg_creates_dir_registers_job_and_waits_for_segment() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("session");
        let playlist = out_dir.join("out.m3u8");
        // Fake writes the playlist (the wait target) synchronously on spawn.
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));

        let handle = m
            .start_ffmpeg(
                &fake,
                ffmpeg_req(&st, &playlist, vec!["-i".to_owned(), "in.mkv".to_owned()]),
            )
            .await
            .expect("start_ffmpeg");

        assert!(out_dir.exists(), "output dir created");
        assert!(playlist.exists(), "wait target created");
        assert_eq!(m.active_job_count(), 1);
        assert_eq!(handle.job_type, TranscodingJobType::Hls);
        // The seam received the fully-built args.
        let reqs = fake.requests.lock().unwrap();
        assert_eq!(
            reqs[0].arguments,
            vec!["-i".to_owned(), "in.mkv".to_owned()]
        );
        assert_eq!(reqs[0].output_dir, out_dir);
    }

    #[tokio::test]
    async fn start_ffmpeg_errors_when_seam_spawn_fails() {
        struct FailingSeam;
        #[async_trait::async_trait]
        impl crate::transcoding::segment_transcoder::SegmentTranscoder for FailingSeam {
            async fn start_transcode(
                &self,
                _req: &crate::transcoding::segment_transcoder::SpawnRequest,
            ) -> Result<Box<dyn crate::transcoding::segment_transcoder::TranscodeChild>, String>
            {
                Err("boom".to_owned())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("s").join("out.m3u8");
        let reporter = Arc::new(super::tests::RecordingReporter::default());
        let m = TranscodeManagerImpl::new(super::tests::ReporterHandle(Arc::clone(&reporter)));
        let st = state(&playlist, None);
        let err = m
            .start_ffmpeg(&FailingSeam, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "boom");
        // Failed start removes the job and clears the device's transcoding
        // info (OnTranscodeFailedToStart), after the start had published it.
        assert_eq!(m.active_job_count(), 0);
        assert_eq!(reporter.started.lock().unwrap().len(), 1);
        assert_eq!(*reporter.failed.lock().unwrap(), vec!["dev".to_owned()]);
    }

    #[tokio::test]
    async fn start_ffmpeg_surfaces_nonzero_exit_as_error() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        // Child exits immediately with a non-zero code; the wait target is
        // written so the loop breaks on exit, then the exit code is checked.
        let fake = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            exit_code: 1,
            exits_immediately: true,
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let err = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exited with code 1"), "got: {err}");
        // The job stays registered, as upstream's `StartFfMpeg` throws
        // without removing it (gl-1373).
        assert_eq!(m.active_job_count(), 1);
    }

    /// A progressive `state` writing `output`, with no buffer wait.
    fn progressive(output: &Path) -> EncodingJobInfo {
        EncodingJobInfo {
            transcoding_type: TranscodingJobType::Progressive,
            is_input_video: false,
            ..state(output, None)
        }
    }

    /// A progressive start whose ffmpeg exits non-zero after writing some
    /// output keeps its exited job, as upstream's `StartFfMpeg` does: a retry
    /// of the same request serves the output through that job, so its body
    /// ends at the output's end, and the stop report removes the job and
    /// deletes the output (gl-1373).
    #[tokio::test]
    async fn a_progressive_start_that_exits_nonzero_keeps_its_job_for_the_retry_and_the_stop() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("s").join("out.mkv");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.mkv".to_owned()],
            exit_code: 1,
            exits_immediately: true,
            ..FakeScript::default()
        });
        let m = Arc::new(manager());
        let st = progressive(&output);
        let err = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &output, vec![]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exited with code 1"), "got: {err}");

        let observer = m
            .stream_progress(&output.to_string_lossy())
            .expect("the retry is served through the exited job");
        assert!(
            observer.has_exited(),
            "the retry's body ends at the output's end"
        );
        drop(observer);

        m.kill_transcoding_jobs("dev", Some("sess"), true)
            .await
            .unwrap();
        assert_eq!(m.active_job_count(), 0);
        assert!(!output.exists(), "the stop report deletes the output");
    }

    /// With no stop report, the idle reaper takes the failed start's job and
    /// output at its ping timeout, where upstream's leaked request count keeps
    /// them (gl-1373). The reaper deletes the output on a task of its own,
    /// after `DeletePartialStreamFiles`' first wait (gl-1402).
    #[tokio::test(start_paused = true)]
    async fn the_idle_reaper_takes_a_failed_start_and_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("s").join("out.mkv");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.mkv".to_owned()],
            exit_code: 1,
            exits_immediately: true,
            ..FakeScript::default()
        });
        let m = manager();
        let st = progressive(&output);
        m.start_ffmpeg(&fake, ffmpeg_req(&st, &output, vec![]))
            .await
            .unwrap_err();
        assert!(output.exists(), "the failed start keeps its output");
        // The start's consumer mark ended with it: past the ping timeout
        // (a fake clock: any elapsed time exceeds -1), the job is idle.
        m.jobs.lock().unwrap()[0].ping_timeout_ms = -1;
        assert_eq!(m.reap_idle_jobs().await.len(), 1);
        assert_eq!(m.active_job_count(), 0);
        for _ in 0..100 {
            if !output.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!output.exists(), "the reaper deletes the output");
    }

    /// A start for the output of a job whose process has exited replaces that
    /// job: every lookup is by output path, so the exited job would answer
    /// for the new one.
    #[tokio::test]
    async fn a_start_replaces_the_exited_job_of_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("s").join("out.mkv");
        let st = progressive(&output);
        let m = Arc::new(manager());
        let failing = FakeSegmentTranscoder::new(FakeScript {
            exit_code: 1,
            exits_immediately: true,
            ..FakeScript::default()
        });
        m.start_ffmpeg(&failing, ffmpeg_req(&st, &output, vec![]))
            .await
            .unwrap_err();

        let live = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.mkv".to_owned()],
            ..FakeScript::default()
        });
        m.start_ffmpeg(&live, ffmpeg_req(&st, &output, vec![]))
            .await
            .expect("the retry starts");
        assert_eq!(m.active_job_count(), 1);
        let observer = m
            .stream_progress(&output.to_string_lossy())
            .expect("the retry's job serves the output");
        assert!(!observer.has_exited(), "the retry's own job answers");
    }

    /// `OnTranscodeBeginning`'s `MediaSource = state.MediaSource`: a started
    /// job carries the source it reads and the user it is for, which
    /// `GetTranscodingJob(playSessionId)` hands to the next stream request of
    /// that play session.
    #[tokio::test]
    async fn a_started_job_carries_the_source_it_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("s").join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let mut st = state(&playlist, Some(&playlist));
        st.media_source.id = Some("version-b".to_owned());
        let user = uuid::Uuid::from_u128(0x5E);
        m.start_ffmpeg(
            &fake,
            StartFfMpegRequest {
                user_id: Some(user),
                ..ffmpeg_req(&st, &playlist, vec![])
            },
        )
        .await
        .unwrap();
        let job = m
            .get_transcoding_job_by_session("SESS")
            .await
            .unwrap()
            .expect("the job");
        assert_eq!(job.user_id, Some(user));
        assert_eq!(
            job.media_source
                .and_then(|source| source.id.clone())
                .as_deref(),
            Some("version-b")
        );
    }

    /// A start whose ffmpeg never runs, on the output of a job stopped for it,
    /// puts that job back: it still owns the output's files, and the play
    /// session's stop deletes them with it.
    #[rstest::rstest]
    #[case::its_log_cannot_be_created(true)]
    #[case::its_ffmpeg_cannot_be_spawned(false)]
    #[tokio::test(start_paused = true)]
    async fn a_start_whose_ffmpeg_never_runs_leaves_the_job_it_replaced(#[case] blocked_log: bool) {
        struct FailingSeam;
        #[async_trait::async_trait]
        impl crate::transcoding::segment_transcoder::SegmentTranscoder for FailingSeam {
            async fn start_transcode(
                &self,
                _req: &crate::transcoding::segment_transcoder::SpawnRequest,
            ) -> Result<Box<dyn crate::transcoding::segment_transcoder::TranscodeChild>, String>
            {
                Err("boom".to_owned())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let m = manager();
        let playlist = start_in(&m, tmp.path()).await;
        let job = m
            .get_transcoding_job_by_path(&playlist.to_string_lossy(), TranscodingJobType::Hls)
            .await
            .unwrap()
            .unwrap();
        // Idle past its ping timeout, as a finished clip's job: the stop
        // starts its countdown over, so no sweep takes it under the start.
        m.jobs.lock().unwrap()[0].last_activity -= std::time::Duration::from_secs(120);
        m.supersede(&job).await;
        assert!(
            m.reap_idle_jobs().await.is_empty(),
            "reaped under its restart"
        );

        let st = state(&playlist, Some(&playlist));
        let mut request = ffmpeg_req(&st, &playlist, vec![]);
        if blocked_log {
            std::fs::write(tmp.path().join("log"), b"a file, not a directory").unwrap();
            request.log_dir = tmp.path().join("log");
        }
        m.start_ffmpeg(&FailingSeam, request).await.unwrap_err();

        assert!(m.is_superseded(&job), "its files lost their owner");
        m.kill_transcoding_jobs("dev", Some("sess"), true)
            .await
            .unwrap();
        assert!(!playlist.exists(), "the stop left its files");
    }

    #[tokio::test]
    async fn wait_for_segment_ready_when_next_segment_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        // Fake writes out0.ts, out1.ts and the playlist up front: segment 0 is
        // ready because segment 1 (next) exists.
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned(), "out1.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let handle = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();
        assert!(m.wait_for_segment(&handle, &playlist, 0).await);
    }

    #[tokio::test]
    async fn wait_for_segment_ready_when_job_has_exited() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let handle = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();
        // Only segment 0 exists (no next), but the job exited → ready.
        assert!(m.wait_for_segment(&handle, &playlist, 0).await);
    }

    #[tokio::test]
    async fn wait_for_segment_false_when_job_died_without_producing_it() {
        // The ffmpeg exits cleanly but never writes the awaited segment (a
        // truncated/unreadable source): the wait must report not-ready (and
        // logs the exit + stderr tail) instead of spinning.
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let handle = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();
        assert!(!m.wait_for_segment(&handle, &playlist, 3).await);
    }

    #[tokio::test]
    async fn wait_for_segment_arms_no_watch_for_a_segment_already_on_disk() {
        // A client reading behind ffmpeg asks for segments already written:
        // that wait must not pay for a watcher (a thread, inotify, epoll and
        // an eventfd) it never parks on.
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("s").join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let handle = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();
        let armed = crate::transcoding::fs_wait::ARMED.with(std::cell::Cell::get);
        assert!(m.wait_for_segment(&handle, &playlist, 0).await);
        assert_eq!(
            crate::transcoding::fs_wait::ARMED.with(std::cell::Cell::get),
            armed,
            "a watch was armed for a segment already on disk"
        );
    }

    #[tokio::test]
    async fn wait_for_segment_arms_a_watch_and_finds_a_segment_written_later() {
        // The job is running and segment 1 is not written yet: the wait arms
        // its watch and returns once ffmpeg writes the file.
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let handle = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();
        let armed = crate::transcoding::fs_wait::ARMED.with(std::cell::Cell::get);
        let later = out_dir.join("out1.ts");
        // The wait yields at its first check (a blocking-pool hop), so the
        // writer holds off until that check has missed and the watch is asked
        // for; the check after arming, or the watch, then finds the file.
        tokio::spawn(async move {
            while crate::transcoding::fs_wait::ARMED.with(std::cell::Cell::get) == armed {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            std::fs::write(later, b"seg").unwrap();
        });
        assert!(m.wait_for_segment(&handle, &playlist, 1).await);
        assert_eq!(
            crate::transcoding::fs_wait::ARMED.with(std::cell::Cell::get),
            armed + 1
        );
    }

    /// A segment already on disk is checked on the blocking pool, never by an
    /// inline `stat` on the runtime worker serving the request (gl-1804).
    #[test]
    fn wait_for_segment_checks_the_segment_on_the_blocking_pool() {
        use crate::transcoding::fs_wait::{needs_the_blocking_pool, one_blocking_thread};
        one_blocking_thread().block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let playlist = tmp.path().join("s").join("out.m3u8");
            let fake = FakeSegmentTranscoder::new(FakeScript {
                segment_files: vec!["out0.ts".to_owned()],
                extra_files: vec!["out.m3u8".to_owned()],
                ..FakeScript::default()
            });
            let m = manager();
            let st = state(&playlist, Some(&playlist));
            let handle = m
                .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
                .await
                .unwrap();
            assert!(needs_the_blocking_pool(m.wait_for_segment(&handle, &playlist, 0)).await);
        });
    }

    /// `start_ffmpeg`'s wait for its first output arms its watch on the
    /// blocking pool, never inline on the runtime worker (gl-1804). The target
    /// already exists, so an inline arm and check would have finished at once.
    #[test]
    fn wait_for_first_output_arms_its_watch_on_the_blocking_pool() {
        use crate::transcoding::fs_wait::{needs_the_blocking_pool, one_blocking_thread};
        one_blocking_thread().block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let playlist = tmp.path().join("s").join("out.m3u8");
            let fake = FakeSegmentTranscoder::new(FakeScript {
                segment_files: vec!["out0.ts".to_owned()],
                extra_files: vec!["out.m3u8".to_owned()],
                ..FakeScript::default()
            });
            let m = manager();
            let st = state(&playlist, Some(&playlist));
            let handle = m
                .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
                .await
                .unwrap();
            needs_the_blocking_pool(Box::pin(m.wait_for_first_output(&handle, &playlist)))
                .await
                .unwrap();
        });
    }

    /// A transcode start creates its log and output directories on the
    /// blocking pool, never inline on the runtime worker serving the request
    /// (found with gl-1804).
    #[test]
    fn a_start_creates_its_directories_on_the_blocking_pool() {
        use super::prepare_transcode_output;
        use crate::transcoding::fs_wait::{needs_the_blocking_pool, one_blocking_thread};
        one_blocking_thread().block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let playlist = tmp.path().join("s").join("out.m3u8");
            let log_dir = tmp.path().join("log");
            let st = state(&playlist, Some(&playlist));
            let (log, directory, _) = needs_the_blocking_pool(prepare_transcode_output(
                "ffmpeg",
                &st,
                &playlist,
                &[],
                &log_dir,
            ))
            .await
            .unwrap();
            assert!(log_dir.is_dir() && log.starts_with(&log_dir));
            assert!(directory.is_dir() && playlist.starts_with(&directory));
        });
    }

    /// A start whose log or output directory cannot be created (a file is in
    /// the way) fails with that cause and leaves no job registered behind it.
    #[rstest::rstest]
    #[case::log_beside_the_output(false, "create log dir")]
    #[case::log_elsewhere(true, "create output dir")]
    #[tokio::test]
    async fn a_start_whose_directories_cannot_be_created_registers_no_job(
        #[case] separate_log_dir: bool,
        #[case] cause: &str,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("s"), b"a file, not a directory").unwrap();
        let playlist = tmp.path().join("s").join("out.m3u8");
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let fake = FakeSegmentTranscoder::new(FakeScript::default());
        let mut request = ffmpeg_req(&st, &playlist, vec![]);
        if separate_log_dir {
            request.log_dir = tmp.path().join("log");
        }
        let error = m.start_ffmpeg(&fake, request).await.unwrap_err();
        assert!(error.to_string().contains(cause), "{error}");
        assert_eq!(m.active_job_count(), 0);
    }

    /// A dead job's stderr tail is read on the blocking pool, never inline on
    /// the runtime worker serving the request (gl-1804).
    #[test]
    fn stderr_log_tail_reads_on_the_blocking_pool() {
        use super::stderr_log_tail;
        use crate::transcoding::fs_wait::{needs_the_blocking_pool, one_blocking_thread};
        one_blocking_thread().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("ffmpeg.log");
            std::fs::write(&log, "boom: Input/output error\n").unwrap();
            let tail = needs_the_blocking_pool(stderr_log_tail(&log)).await;
            assert_eq!(tail, "; stderr tail: boom: Input/output error");
        });
    }

    /// A [`FileCleaner`] that records the deletions it was asked to perform (and
    /// the thread each ran on), and still performs them, so kill/cleanup is
    /// observable over a temp dir.
    #[derive(Clone)]
    struct RecordingCleaner {
        calls: Arc<Mutex<Vec<(std::path::PathBuf, String, std::thread::ThreadId)>>>,
    }

    impl FileCleaner for RecordingCleaner {
        fn delete_partial_stream_files(
            &self,
            output_dir: &Path,
            playlist_stem: &str,
        ) -> Result<(), PartialFilesError> {
            let deleted = FsFileCleaner.delete_partial_stream_files(output_dir, playlist_stem);
            // Recorded once the files are gone, so a kill that returned before
            // its deletion finished leaves no call behind.
            self.calls.lock().unwrap().push((
                output_dir.to_path_buf(),
                playlist_stem.to_owned(),
                std::thread::current().id(),
            ));
            deleted
        }
    }

    /// `KillTranscodingJobs`, awaited as the stop reports await it, returns
    /// once the partial files are gone, after `DeletePartialStreamFiles`'
    /// first wait; the deletion runs on the blocking pool.
    #[tokio::test(start_paused = true)]
    async fn kill_transcoding_jobs_kills_child_and_deletes_partial_files() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned(), "out1.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let cleaner = RecordingCleaner {
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let m = TranscodeManagerImpl::with_file_cleaner(NoopSessionReporter, cleaner.clone());
        let st = state(&playlist, Some(&playlist));
        m.start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();
        assert!(playlist.exists());

        let started = tokio::time::Instant::now();
        m.kill_transcoding_jobs("dev", Some("sess"), true)
            .await
            .unwrap();

        assert_eq!(m.active_job_count(), 0);
        let took = started.elapsed();
        assert!(
            took >= super::PARTIAL_FILES_FIRST_DELAY && took < super::PARTIAL_FILES_FIRST_DELAY * 2,
            "{took:?}"
        );
        let calls = cleaner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "out"); // playlist stem
        // The current-thread runtime's only worker is this thread: the scan and
        // unlinks ran on the blocking pool instead.
        assert_ne!(calls[0].2, std::thread::current().id());
        // The partial files (containing the stem "out") are gone.
        assert!(!out_dir.join("out0.ts").exists());
        assert!(!playlist.exists());
    }

    /// A job stopped for another of its play session keeps its files and its
    /// place in the registry, where upstream's kept files pass to the job
    /// started on the same output; the play session's stop takes both.
    #[tokio::test(start_paused = true)]
    async fn a_superseded_job_keeps_its_files_until_its_play_session_stops() {
        let tmp = tempfile::tempdir().unwrap();
        let m = manager();
        let playlist = start_in(&m, tmp.path()).await;
        let job = m.unfinished_jobs_of(Some("dev"), Some("sess")).remove(0);

        m.supersede(&job).await;

        assert!(
            m.unfinished_jobs_of(Some("dev"), Some("sess")).is_empty(),
            "its ffmpeg still runs"
        );
        assert_eq!(m.active_job_count(), 1, "the job was removed");
        // Well past the delay a stop's deletion waits out.
        tokio::time::sleep(super::PARTIAL_FILES_FIRST_DELAY * 4).await;
        assert!(playlist.exists(), "its files were deleted");

        m.kill_transcoding_jobs("dev", Some("sess"), true)
            .await
            .unwrap();
        assert_eq!(m.active_job_count(), 0);
        assert!(!playlist.exists(), "the stop left its files");
    }

    /// `KillTranscodingJobs` with no play session compares the device ids, and
    /// two nulls are equal: a start without a `DeviceId` selects the jobs
    /// without one. A stop route names a device, as upstream's require one,
    /// and a blank one selects no such job.
    #[tokio::test]
    async fn only_a_start_selects_the_jobs_without_a_device() {
        let m = manager();
        m.register_job(ferrofin_traits::media_encoding::TranscodingJobHandle {
            play_session_id: Some("sess".to_owned()),
            path: "/t/out.m3u8".to_owned(),
            job_type: TranscodingJobType::Hls,
            device_id: None,
            live_stream_id: None,
            media_source: None,
            user_id: None,
        });

        // A blank device is none, as the binder reads it.
        m.register_job(ferrofin_traits::media_encoding::TranscodingJobHandle {
            play_session_id: Some("sess".to_owned()),
            path: "/t/blank.m3u8".to_owned(),
            job_type: TranscodingJobType::Hls,
            device_id: Some(" ".to_owned()),
            live_stream_id: None,
            media_source: None,
            user_id: None,
        });
        m.register_job(ferrofin_traits::media_encoding::TranscodingJobHandle {
            play_session_id: Some("sess".to_owned()),
            path: "/t/tv.m3u8".to_owned(),
            job_type: TranscodingJobType::Hls,
            device_id: Some("tv".to_owned()),
            live_stream_id: None,
            media_source: None,
            user_id: None,
        });

        assert_eq!(m.unfinished_jobs_of(None, None).len(), 2);
        assert_eq!(m.unfinished_jobs_of(None, Some(" ")).len(), 2);
        assert_eq!(m.unfinished_jobs_of(Some(""), None).len(), 0);
        assert_eq!(m.unfinished_jobs_of(Some("dev"), None).len(), 0);
        m.kill_transcoding_jobs("", None, true).await.unwrap();
        assert_eq!(m.active_job_count(), 3, "a stop route took a job");
    }

    /// A job whose start is still in flight has no process to stop: it is
    /// removed, as a kill removes it.
    #[tokio::test]
    async fn superseding_a_job_without_a_process_removes_it() {
        let m = manager();
        let job = m.register_job(ferrofin_traits::media_encoding::TranscodingJobHandle {
            play_session_id: Some("sess".to_owned()),
            path: "/t/out.m3u8".to_owned(),
            job_type: TranscodingJobType::Hls,
            device_id: Some("dev".to_owned()),
            live_stream_id: None,
            media_source: None,
            user_id: None,
        });
        assert_eq!(m.unfinished_jobs_of(Some("dev"), Some("sess")).len(), 1);

        m.supersede(&job).await;

        assert_eq!(m.active_job_count(), 0);
    }

    /// A superseded job and the one that took over read one tuner. The reaper
    /// leaves it open while the other is registered, and the last of the two
    /// to go gives it back: also the superseded one, when the start that
    /// stopped it never got a job going.
    #[rstest::rstest]
    #[case::the_job_that_took_over_goes_last(false)]
    #[case::the_superseded_job_goes_last(true)]
    #[tokio::test]
    async fn the_idle_reaper_closes_a_live_stream_with_its_play_sessions_last_job(
        #[case] superseded_last: bool,
    ) {
        use super::tests::{RecordingReporter, ReporterHandle};

        let tmp = tempfile::tempdir().unwrap();
        let reporter = Arc::new(RecordingReporter::default());
        let m = TranscodeManagerImpl::new(ReporterHandle(Arc::clone(&reporter)));
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["a0.ts".to_owned(), "b0.ts".to_owned()],
            extra_files: vec!["a.m3u8".to_owned(), "b.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let mut jobs = Vec::new();
        for name in ["a.m3u8", "b.m3u8"] {
            let playlist = tmp.path().join(name);
            let mut st = state(&playlist, Some(&playlist));
            st.base_request.live_stream_id = Some("tuner".to_owned());
            let job = m.start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]));
            jobs.push(job.await.unwrap());
        }
        m.supersede(&jobs[0]).await;

        let (first, last) = if superseded_last { (1, 0) } else { (0, 1) };
        for index in [first, last] {
            for job in m.jobs.lock().unwrap().iter_mut() {
                if job.handle.path == jobs[index].path {
                    job.ping_timeout_ms = -1;
                }
            }
            assert_eq!(m.reap_idle_jobs().await.len(), 1);
        }

        let killed = reporter.killed.lock().unwrap();
        assert_eq!(
            *killed,
            [
                (jobs[first].path.clone(), true, false),
                (jobs[last].path.clone(), true, true)
            ]
        );
    }

    /// How a job that opened its own live stream ends.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum End {
        FfmpegExits,
        Stopped,
        ClientSilent,
        Superseded,
        ReplacedOnItsOutput,
        ServerStops,
    }

    /// However a job ends, the live stream opened for it closes then, once,
    /// and not while its ffmpeg runs. The session layer is never asked to: it
    /// would release another viewer of the channel, or nothing.
    #[rstest::rstest]
    #[tokio::test]
    async fn a_live_stream_opened_for_a_job_closes_when_its_ffmpeg_ends(
        #[values(
            End::FfmpegExits,
            End::Stopped,
            End::ClientSilent,
            End::Superseded,
            End::ReplacedOnItsOutput,
            End::ServerStops
        )]
        end: End,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let m = manager();
        let closed = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&closed);
        let live_stream = HeldLiveStream::new("live".to_owned(), async move {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let fake = |exits_immediately| {
            FakeSegmentTranscoder::new(FakeScript {
                segment_files: vec!["a0.ts".to_owned()],
                extra_files: vec!["a.m3u8".to_owned()],
                exits_immediately,
                ..FakeScript::default()
            })
        };
        let playlist = tmp.path().join("a.m3u8");
        let mut st = state(&playlist, Some(&playlist));
        st.media_source.live_stream_id = Some("live".to_owned());
        let request = StartFfMpegRequest {
            live_stream: Some(live_stream),
            enable_hardware_encoding: false,
            ..ffmpeg_req(&st, &playlist, vec![])
        };
        let job = m
            .start_ffmpeg(
                &fake(matches!(end, End::FfmpegExits | End::ReplacedOnItsOutput)),
                request,
            )
            .await
            .unwrap();
        assert_eq!(job.live_stream_id, None, "the session layer's to release");
        assert_eq!(closed.load(Ordering::SeqCst), 0);

        match end {
            End::FfmpegExits => {}
            End::Stopped => m.stop_transcoding_jobs("dev", Some("sess")).await,
            End::ClientSilent => {
                m.update_transcoding_jobs().await;
                assert_eq!(closed.load(Ordering::SeqCst), 0, "ffmpeg still runs");
                for job in m.jobs.lock().unwrap().iter_mut() {
                    job.ping_timeout_ms = -1;
                }
                assert_eq!(m.reap_idle_jobs().await.len(), 1);
            }
            End::Superseded => m.supersede(&job).await,
            End::ReplacedOnItsOutput => {
                m.start_ffmpeg(&fake(false), ffmpeg_req(&st, &playlist, vec![]))
                    .await
                    .unwrap();
            }
            End::ServerStops => m.shutdown().await,
        }
        // An exit is noticed by the progress pump, every half second. A job
        // replaced on its output, exited but not yet noticed, drops its hold,
        // which closes on a task.
        for _ in 0..1000 {
            if end == End::FfmpegExits {
                m.update_transcoding_jobs().await;
            }
            if closed.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        m.shutdown().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1, "closed twice");
    }

    /// The hold and the source that reads it go together: both are there from
    /// the job's registration, for another start of its play session, and
    /// neither once its ffmpeg has exited.
    #[rstest::rstest]
    #[case::killed_while_starting(true)]
    #[case::ffmpeg_exits(false)]
    #[tokio::test]
    async fn a_jobs_source_is_read_only_while_it_holds_its_live_stream(#[case] starting: bool) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let m = manager();
        let closed = Arc::new(AtomicBool::new(false));
        let close = Arc::clone(&closed);
        let hold = HeldLiveStream::new("live".to_owned(), async move {
            close.store(true, Ordering::SeqCst);
        });
        let playlist = tmp.path().join("a.m3u8");
        let mut st = state(&playlist, Some(&playlist));
        st.media_source.live_stream_id = Some("live".to_owned());
        let fake = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["a.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        });
        let request = StartFfMpegRequest {
            live_stream: Some(hold),
            enable_hardware_encoding: false,
            ..ffmpeg_req(&st, &playlist, vec![])
        };
        let job = m.start_ffmpeg(&fake, request).await.unwrap();
        if starting {
            m.jobs.lock().unwrap()[0].running = None;
        }
        let source = async || {
            let job = m.get_transcoding_job_by_session("sess").await.unwrap();
            job.and_then(|job| job.media_source)
        };
        let held = || m.held_live_stream(|job| job.path == playlist.to_string_lossy());
        assert!(source().await.is_some());
        assert_eq!(held().unwrap().id(), "live");
        assert!(m.held_live_stream(|_| false).is_none());

        if starting {
            m.supersede(&job).await;
        } else {
            m.update_transcoding_jobs().await;
        }
        assert!(held().is_none());
        assert_eq!(source().await, None);
        for _ in 0..1000 {
            if closed.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the live stream was left open");
    }

    /// `StopEncodingProcess` does not await `KillTranscodingJobs`: the jobs are
    /// stopped and out of the registry when it answers, and their partial files
    /// go after `DeletePartialStreamFiles`' first wait.
    #[tokio::test(start_paused = true)]
    async fn stop_transcoding_jobs_returns_before_the_deletion() {
        let tmp = tempfile::tempdir().unwrap();
        let m = manager();
        let playlist = start_in(&m, tmp.path()).await;

        let started = tokio::time::Instant::now();
        m.stop_transcoding_jobs("dev", Some("sess")).await;

        assert_eq!(m.active_job_count(), 0);
        assert!(started.elapsed() < super::PARTIAL_FILES_FIRST_DELAY);
        assert!(playlist.exists(), "deleted before the first wait");
        for _ in 0..100 {
            if !playlist.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!playlist.exists(), "the stopped job's files were kept");
    }

    /// The same stream asked for again while a stopped job's deletion waits
    /// starts a job on the same output: the deletion leaves that job's files
    /// alone (gl-1876).
    #[rstest::rstest]
    #[case::hls(TranscodingJobType::Hls)]
    #[case::progressive(TranscodingJobType::Progressive)]
    #[tokio::test(start_paused = true)]
    async fn a_job_restarted_on_a_stopped_output_keeps_its_files(#[case] kind: TranscodingJobType) {
        async fn start(
            m: &TranscodeManagerImpl<NoopSessionReporter>,
            playlist: &Path,
            kind: TranscodingJobType,
        ) {
            let fake = FakeSegmentTranscoder::new(FakeScript {
                segment_files: vec!["out0.ts".to_owned()],
                extra_files: vec!["out.m3u8".to_owned()],
                ..FakeScript::default()
            });
            let mut st = state(playlist, Some(playlist));
            st.transcoding_type = kind;
            m.start_ffmpeg(&fake, ffmpeg_req(&st, playlist, vec![]))
                .await
                .unwrap();
        }
        let tmp = tempfile::tempdir().unwrap();
        let m = manager();
        let playlist = tmp.path().join("out.m3u8");
        let logs = crate::configuration::reader::tests::CapturedLogs::default();
        let guard = logs.install();
        start(&m, &playlist, kind).await;
        m.stop_transcoding_jobs("dev", Some("sess")).await;
        // The restart lands while the deletion waits, as a client's would.
        tokio::time::sleep(super::PARTIAL_FILES_FIRST_DELAY / 2).await;

        start(&m, &playlist, kind).await;
        tokio::time::sleep(super::PARTIAL_FILES_FIRST_DELAY * 2).await;
        drop(guard);

        assert_eq!(m.active_job_count(), 1);
        // Logged before any file is touched, so it does not race the blocking
        // pool, which the paused clock does not wait for.
        let left = logs.lines_at("INFO");
        assert!(
            left.iter()
                .any(|line| line.contains("a new transcode job took the output")),
            "{left:#?}"
        );
        assert!(playlist.exists(), "the new job's playlist was deleted");
        assert!(
            tmp.path().join("out0.ts").exists(),
            "the new job's segment was deleted"
        );
    }

    #[tokio::test]
    async fn kill_without_delete_keeps_files() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let handle = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();
        m.kill_and_remove(&handle, false, false).await;
        assert_eq!(m.active_job_count(), 0);
        assert!(playlist.exists(), "files kept when delete_files=false");
    }

    #[tokio::test]
    async fn idle_reaper_kills_only_expired_consumerless_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let handle = m
            .start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();

        // Registration counts as recent activity: nothing to reap yet.
        let reaped = m.reap_idle_jobs().await;
        assert!(reaped.is_empty(), "{reaped:?}");
        assert_eq!(m.active_job_count(), 1);

        // Expire the idle window (a fake clock via ping_timeout_ms = -1, which
        // any non-negative elapsed time exceeds)...
        {
            let mut jobs = m.jobs.lock().unwrap();
            jobs[0].ping_timeout_ms = -1;
        }
        // ...but an active consumer (the guard) still protects the job.
        let guard = m
            .begin_request_guard(&handle.path, handle.job_type)
            .expect("job registered");
        let reaped = m.reap_idle_jobs().await;
        assert!(reaped.is_empty(), "{reaped:?}");
        drop(guard);

        // The guard drop restarted the countdown; re-expire and reap.
        {
            let mut jobs = m.jobs.lock().unwrap();
            jobs[0].ping_timeout_ms = -1;
        }
        let killed = m.reap_idle_jobs().await;
        assert_eq!(killed.len(), 1);
        assert_eq!(m.active_job_count(), 0, "idle reaper removed the job");
    }

    /// Starts a fake job writing `out.m3u8` and `out0.ts` into `dir`.
    async fn start_in(
        m: &TranscodeManagerImpl<NoopSessionReporter>,
        dir: &Path,
    ) -> std::path::PathBuf {
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let playlist = dir.join("out.m3u8");
        let st = state(&playlist, Some(&playlist));
        m.start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();
        playlist
    }

    /// The idle reaper stands in for upstream's per-job kill timer, which
    /// nothing waits on: the sweep does not wait out the deletion's delays,
    /// and the files go after them.
    #[tokio::test(start_paused = true)]
    async fn the_idle_reaper_leaves_the_deletion_to_a_task_of_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let m = manager();
        let playlist = start_in(&m, tmp.path()).await;
        m.jobs.lock().unwrap()[0].ping_timeout_ms = -1;

        let started = tokio::time::Instant::now();
        assert_eq!(m.reap_idle_jobs().await.len(), 1);
        assert!(started.elapsed() < super::PARTIAL_FILES_FIRST_DELAY);
        assert!(playlist.exists(), "deleted before the first wait");
        for _ in 0..100 {
            if !playlist.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!playlist.exists(), "the reaped job's files were kept");
    }

    /// The end of a lifetime returns once its jobs' files are deleted, and
    /// the jobs wait out the first delay together, not one after another.
    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_the_deletions_together() {
        let tmp = tempfile::tempdir().unwrap();
        let m = manager();
        let playlists = [
            start_in(&m, &tmp.path().join("a")).await,
            start_in(&m, &tmp.path().join("b")).await,
        ];

        let started = tokio::time::Instant::now();
        m.shutdown().await;

        let took = started.elapsed();
        assert!(
            took >= super::PARTIAL_FILES_FIRST_DELAY && took < super::PARTIAL_FILES_FIRST_DELAY * 2,
            "{took:?}"
        );
        assert!(playlists.iter().all(|playlist| !playlist.exists()));
    }

    /// Drives `start` until its job is registered with a running child, i.e.
    /// it has reached the wait for its first output.
    async fn reach_startup_wait<F: std::future::Future + Unpin>(
        m: &TranscodeManagerImpl<NoopSessionReporter>,
        start: &mut F,
    ) where
        F::Output: std::fmt::Debug,
    {
        for _ in 0..200 {
            tokio::select! {
                result = &mut *start => panic!("start_ffmpeg ended early: {result:?}"),
                () = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
            }
            if m.jobs.lock().unwrap().iter().any(|j| j.running.is_some()) {
                return;
            }
        }
        panic!("start_ffmpeg never reached its startup wait");
    }

    /// Ages every registered job past its idle window (`ping_timeout_ms = -1`
    /// is exceeded by any elapsed time).
    fn expire_idle_windows(m: &TranscodeManagerImpl<NoopSessionReporter>) {
        for job in m.jobs.lock().unwrap().iter_mut() {
            job.ping_timeout_ms = -1;
        }
    }

    /// A first segment slower than the ping timeout (a cold 4K software encode,
    /// a slow tuner) must not get its own job reaped while `start_ffmpeg`
    /// waits for it: upstream's `OnTranscodeBeginning` starts the job with
    /// `ActiveRequestCount = 1`. Once the job is handed back with no consumer,
    /// the idle countdown runs again.
    #[tokio::test]
    async fn a_startup_slower_than_the_ping_timeout_is_not_reaped() {
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("s").join("out.m3u8");
        // Writes nothing and keeps running: the first output is slow to appear.
        let fake = FakeSegmentTranscoder::new(FakeScript::default());
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let mut start = Box::pin(m.start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![])));
        reach_startup_wait(&m, &mut start).await;

        expire_idle_windows(&m);
        assert!(
            m.reap_idle_jobs().await.is_empty(),
            "the reaper killed a job during its own startup wait"
        );

        std::fs::write(&playlist, b"#EXTM3U\n").unwrap();
        start.await.expect("the first output appeared");
        expire_idle_windows(&m);
        assert_eq!(m.reap_idle_jobs().await.len(), 1);
    }

    /// A client that disconnects during the startup wait drops `start_ffmpeg`;
    /// its job must still be reaped, or ffmpeg would run with no consumer
    /// forever (the cast-disconnect leak the reaper exists for).
    #[tokio::test]
    async fn a_cancelled_startup_is_still_reaped() {
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("s").join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript::default());
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let mut start = Box::pin(m.start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![])));
        reach_startup_wait(&m, &mut start).await;

        drop(start);
        expire_idle_windows(&m);
        assert_eq!(m.reap_idle_jobs().await.len(), 1);
        assert_eq!(m.active_job_count(), 0);
    }

    /// A job killed while `start_ffmpeg` waits for its first output (a stop
    /// report, a device's jobs killed) ends the wait at once, instead of
    /// polling a job that no longer exists until the 180 s deadline.
    #[tokio::test]
    async fn a_job_killed_during_startup_ends_the_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let playlist = tmp.path().join("s").join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript::default());
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        let mut start = Box::pin(m.start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![])));
        reach_startup_wait(&m, &mut start).await;

        let handle = m.jobs.lock().unwrap()[0].handle.clone();
        m.kill_and_remove(&handle, true, false).await;
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), start)
            .await
            .expect("the startup wait ended with its job")
            .expect_err("a killed job is not a started transcode");
        assert!(error.to_string().contains("stopped"), "{error}");
    }

    #[tokio::test]
    async fn ping_refreshes_the_idle_countdown() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("out.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = manager();
        let st = state(&playlist, Some(&playlist));
        m.start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();

        // Expire the idle window (fake clock via ping_timeout_ms = -1)...
        {
            let mut jobs = m.jobs.lock().unwrap();
            jobs[0].ping_timeout_ms = -1;
        }
        // ...then a session ping (PingTimer) restores the HLS window and
        // restamps activity, so the reaper leaves the job alone.
        m.ping_transcoding_job("sess", None).await.expect("ping");
        assert_eq!(
            m.ping_timeout_for_session("sess"),
            Some(HLS_PING_TIMEOUT_MS),
            "ping restored the job-type default timeout"
        );
        let reaped = m.reap_idle_jobs().await;
        assert!(reaped.is_empty(), "{reaped:?}");
        assert_eq!(m.active_job_count(), 1);

        // Re-expire WITHOUT a ping: the countdown runs out and the job dies.
        {
            let mut jobs = m.jobs.lock().unwrap();
            jobs[0].ping_timeout_ms = -1;
        }
        let killed = m.reap_idle_jobs().await;
        assert_eq!(killed.len(), 1);
        assert_eq!(m.active_job_count(), 0);
    }

    #[test]
    fn segment_path_mirrors_get_segment_path() {
        use super::segment_path;
        let p = segment_path(Path::new("/cache/abcd.m3u8"), 3, ".ts");
        assert_eq!(p, Path::new("/cache/abcd3.ts"));
    }

    /// The debug line follows `arguments`, which the spawn still gets whole.
    #[test]
    fn the_ffmpeg_args_line_names_a_remote_source_by_its_host() {
        use crate::configuration::reader::tests::CapturedLogs;

        let source = "http://USER:SECRET@127.0.0.1:9/live/USER/SECRET/1.m3u8";
        let arguments: Vec<String> = ["-user_agent", "Box/1 SECRET", "-i", source, "-c:v", "copy"]
            .map(str::to_owned)
            .into();
        let logs = CapturedLogs::default();
        let st = state(Path::new("/t/out.m3u8"), None);
        {
            let _guard = logs.install();
            super::trace_transcode_start("ffmpeg", &st, &arguments);
        }
        let lines = logs.lines_at("DEBUG");
        let line = lines
            .iter()
            .find(|line| line.contains("ffmpeg_args"))
            .expect("the debug line");
        assert!(
            line.contains(
                r#"["-user_agent", "<redacted>", "-i", "http://127.0.0.1:9", "-c:v", "copy"]"#
            ),
            "{line}"
        );
        assert!(!line.contains("SECRET"), "{line}");
    }

    #[tokio::test]
    async fn stderr_log_tail_reports_last_lines() {
        use super::stderr_log_tail;
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("ffmpeg.log");

        // Absent or empty log → no tail appended.
        assert_eq!(stderr_log_tail(&log).await, "");
        std::fs::write(&log, "\n  \n").expect("write");
        assert_eq!(stderr_log_tail(&log).await, "");

        // Only the last (up to 4) non-empty lines survive, in order.
        std::fs::write(&log, "one\ntwo\n\nthree\nfour\nfive: Stale file handle\n").expect("write");
        assert_eq!(
            stderr_log_tail(&log).await,
            "; stderr tail: two | three | four | five: Stale file handle"
        );
    }

    #[tokio::test]
    async fn stderr_log_tail_reads_only_the_end_of_a_huge_log() {
        use super::{STDERR_TAIL_BYTES, read_tail, stderr_log_tail};
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("big.log");

        // A long-running job's log: megabytes of ffmpeg progress lines. Only
        // the last window is read, and the tail still names the real cause.
        let mut body = String::new();
        while u64::try_from(body.len()).unwrap() < 20 * STDERR_TAIL_BYTES {
            body.push_str("frame= 1234 fps= 30 q=28.0 size=  4096kB time=00:12:34.56\n");
        }
        body.push_str("boom: Input/output error\n");
        std::fs::write(&log, &body).expect("write");
        assert!(
            u64::try_from(body.len()).unwrap() > 10 * STDERR_TAIL_BYTES,
            "fixture must be far larger than the read window"
        );

        let window = read_tail(&log, STDERR_TAIL_BYTES);
        assert!(
            u64::try_from(window.len()).unwrap() <= STDERR_TAIL_BYTES,
            "read {} bytes, window is {STDERR_TAIL_BYTES}",
            window.len()
        );
        // The partial first line of the window is dropped, so every retained
        // line is a whole one.
        assert!(window.starts_with("frame="), "{:?}", &window[..40]);

        let tail = stderr_log_tail(&log).await;
        assert!(tail.ends_with("boom: Input/output error"), "{tail}");

        // ffmpeg writes its progress updates carriage-return separated, so a
        // long run can leave a single line that is itself megabytes long.
        // Slurping the file would put that whole line into the error string,
        // the warn! log and the HTTP 500 body; the bounded read cannot.
        let mut crlog = String::new();
        crlog.push_str(&"x".repeat(usize::try_from(4 * STDERR_TAIL_BYTES).unwrap()));
        crlog.push_str("\nfirst\nsecond\nboom: Input/output error\n");
        std::fs::write(&log, &crlog).expect("write");
        let tail = stderr_log_tail(&log).await;
        assert!(tail.ends_with("boom: Input/output error"), "{tail}");
        assert!(
            tail.len() < 1024,
            "tail must stay small even beside a megabyte-long line: {} bytes",
            tail.len()
        );
    }

    #[tokio::test]
    async fn request_progress_for_file_finds_the_owning_playlist() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("s");
        let playlist = out_dir.join("a1b2c3.m3u8");
        let fake = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["a1b2c30.ts".to_owned()],
            extra_files: vec!["a1b2c3.m3u8".to_owned()],
            ..FakeScript::default()
        });
        let m = std::sync::Arc::new(manager());
        let st = state(&playlist, Some(&playlist));
        m.start_ffmpeg(&fake, ffmpeg_req(&st, &playlist, vec![]))
            .await
            .unwrap();

        // Expire the idle window, then serve one of the job's segments through
        // the legacy route's helper: while the response holds the observer the
        // reaper leaves the job alone, and its release restamps activity, so
        // the job outlives the next sweep too.
        {
            let mut jobs = m.jobs.lock().unwrap();
            jobs[0].ping_timeout_ms = -1;
        }
        let held =
            m.request_progress_for_file(&out_dir.join("a1b2c37.ts"), TranscodingJobType::Hls);
        assert!(held.is_some(), "segment must resolve to its playlist job");
        let reaped = m.reap_idle_jobs().await;
        assert!(
            reaped.is_empty(),
            "reaped while a download held it: {reaped:?}"
        );
        drop(held);
        {
            let mut jobs = m.jobs.lock().unwrap();
            jobs[0].ping_timeout_ms = 60_000;
        }
        let reaped = m.reap_idle_jobs().await;
        assert!(reaped.is_empty(), "{reaped:?}");
        assert_eq!(m.active_job_count(), 1);

        // The playlist file itself resolves to the same job...
        assert!(
            m.request_progress_for_file(&playlist, TranscodingJobType::Hls)
                .is_some()
        );
        // ...so does a segment named in another case (upstream finds the
        // playlist by its id, `OrdinalIgnoreCase`)...
        assert!(
            m.request_progress_for_file(&out_dir.join("A1B2C37.ts"), TranscodingJobType::Hls)
                .is_some()
        );
        // ...an unrelated stem does not, nor one shorter than the playlist's,
        // and neither does the wrong job type.
        assert!(
            m.request_progress_for_file(&out_dir.join("deadbeef0.ts"), TranscodingJobType::Hls)
                .is_none()
        );
        assert!(
            m.request_progress_for_file(&out_dir.join("a1b2.ts"), TranscodingJobType::Hls)
                .is_none()
        );
        assert!(
            m.request_progress_for_file(&playlist, TranscodingJobType::Progressive)
                .is_none()
        );
    }
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "the source enrollment matrix includes every exclusion and child lifecycle state"
    )]
    async fn rolling_retention_enrolls_only_eligible_live_jobs_after_startup() {
        use super::throttle_tests::LiveOptions;
        use ferrofin_model::configuration::EncodingOptions;
        use ferrofin_model::media_info::MediaProtocol;

        for (runtime, protocol, kind, video, exited, configured, expected) in [
            (
                Some(300),
                MediaProtocol::File,
                TranscodingJobType::Hls,
                true,
                false,
                true,
                true,
            ),
            (
                Some(300),
                MediaProtocol::Http,
                TranscodingJobType::Hls,
                true,
                false,
                true,
                true,
            ),
            (
                Some(299),
                MediaProtocol::File,
                TranscodingJobType::Hls,
                true,
                false,
                true,
                false,
            ),
            (
                None,
                MediaProtocol::Http,
                TranscodingJobType::Hls,
                true,
                false,
                true,
                false,
            ),
            (
                Some(300),
                MediaProtocol::Rtsp,
                TranscodingJobType::Hls,
                true,
                false,
                true,
                false,
            ),
            (
                Some(300),
                MediaProtocol::File,
                TranscodingJobType::Hls,
                false,
                false,
                true,
                false,
            ),
            (
                Some(300),
                MediaProtocol::File,
                TranscodingJobType::Dash,
                true,
                false,
                true,
                false,
            ),
            (
                Some(300),
                MediaProtocol::File,
                TranscodingJobType::Progressive,
                true,
                false,
                true,
                false,
            ),
            (
                Some(300),
                MediaProtocol::File,
                TranscodingJobType::Hls,
                true,
                true,
                true,
                false,
            ),
            (
                Some(300),
                MediaProtocol::File,
                TranscodingJobType::Hls,
                true,
                false,
                false,
                false,
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let playlist = tmp.path().join("out.m3u8");
            let config = Arc::new(LiveOptions::new(EncodingOptions::default()));
            let manager = if configured {
                manager().with_encoding_configuration(config.clone())
            } else {
                manager()
            };
            let fake = FakeSegmentTranscoder::new(FakeScript {
                extra_files: vec!["out.m3u8".to_owned()],
                exits_immediately: exited,
                ..FakeScript::default()
            });
            let mut state = state(&playlist, Some(&playlist));
            state.run_time_ticks = runtime.map(|seconds| seconds * 10_000_000);
            state.media_source.protocol = protocol;
            state.transcoding_type = kind;
            state.is_input_video = video;
            let handle = manager
                .start_ffmpeg(&fake, ffmpeg_req(&state, &playlist, Vec::new()))
                .await
                .unwrap();
            assert_eq!(
                manager.with_running(&handle, |running| running.segment_cleaner.is_some()),
                Some(expected)
            );
            assert_eq!(
                config.reads.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "the first callback is twenty seconds after startup"
            );
            manager.kill_and_remove(&handle, false, false).await;
            assert_eq!(manager.active_job_count(), 0);
            assert!(
                playlist.is_file(),
                "rolling cancellation must not imply final file deletion"
            );
        }
    }

    struct RunningScript;

    impl RunningScript {
        fn script() -> FakeScript {
            FakeScript {
                segment_files: vec!["out0.ts".to_owned()],
                extra_files: vec!["out.m3u8".to_owned()],
                exits_immediately: false,
                ..FakeScript::default()
            }
        }

        fn exited_script() -> FakeScript {
            FakeScript {
                exits_immediately: true,
                exit_code: 0,
                ..Self::script()
            }
        }
    }

    fn managed(
        db: &ferrofin_db::Database,
        owner: &str,
    ) -> TranscodeManagerImpl<NoopSessionReporter> {
        TranscodeManagerImpl::new(NoopSessionReporter)
            .with_transcode_ownership(Arc::new(TranscodeOwnership::new(db.clone(), owner)))
    }

    async fn register_presence(
        db: &ferrofin_db::Database,
        owner: &str,
        capabilities: &str,
        max_jobs: i64,
        max_hw_jobs: i64,
    ) {
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster::register_instance(&mut conn, owner, None, "0.4.1", "serving", 60_000)
            .await
            .unwrap();
        ferrofin_db::cluster::set_instance_capabilities(
            &mut conn,
            owner,
            capabilities,
            max_jobs,
            max_hw_jobs,
        )
        .await
        .unwrap();
    }

    async fn ownership_manager(
        db: &ferrofin_db::Database,
        owner: &str,
    ) -> TranscodeManagerImpl<NoopSessionReporter> {
        register_presence(
            db,
            owner,
            r#"{"encoders":["libx264","libx265","h264_qsv","hevc_qsv"],"hwaccels":["qsv","vaapi"],"max_jobs":8,"max_hw_jobs":2}"#,
            8,
            2,
        )
        .await;
        managed(db, owner)
    }

    fn output_id(output: &Path) -> String {
        output.file_stem().unwrap().to_string_lossy().into_owned()
    }

    /// DT-08: another pod's active consumer keeps the owner's job alive even
    /// when the owner's local activity is stale; once the cluster refcount is
    /// zero and the last activity is past the timeout, the job is reaped.
    #[tokio::test]
    async fn dt_08_cluster_activity_keeps_a_generation_served_by_another_pod() {
        let db = test_db().await;
        let a = ownership_manager(&db, "pod-a").await;
        let b = TranscodeOwnership::new(db.clone(), "pod-b");
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let transcoder = FakeSegmentTranscoder::new(RunningScript::script());
        a.start_ffmpeg(&transcoder, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        let id = output_id(&output);

        // Pod B is actively serving this output: its sync keeps the stamp
        // fresh (even if the caller passes an old age while active).
        b.record_activity_aged(&id, 1, 60_000).await.unwrap();
        {
            let mut jobs = a.jobs.lock().unwrap();
            jobs[0].last_activity = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(600))
                .unwrap();
        }
        assert!(
            a.reap_idle_jobs().await.is_empty(),
            "another pod's live active consumer keeps the owner alive"
        );
        assert_eq!(a.active_job_count(), 1);

        // A dead pod's stale ActiveRequests > 0 with an old stamp must not pin
        // the output: the row ages out and the idle owner is reaped.
        b.record_activity_aged(&id, 2, 60_000).await.unwrap();
        {
            let mut conn = db.writer().acquire().await.unwrap();
            ferrofin_db::sql::query(
                r#"UPDATE "FerrofinTranscodeActivity" SET "ActiveRequests" = 2,
                      "LastActivityAtMs" = 0 WHERE "OutputId" = ?1"#,
            )
            .bind(&id)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        let reaped = a.reap_idle_jobs().await;
        assert_eq!(
            reaped.len(),
            1,
            "a dead pod's stale count cannot pin the owner: {reaped:?}"
        );
        assert_eq!(a.active_job_count(), 0);
    }

    #[tokio::test]
    async fn ownership_is_held_through_local_stop_and_flushed_before_handoff() {
        let db = test_db().await;
        let m = ownership_manager(&db, "pod-a").await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let transcoder = FakeSegmentTranscoder::new(RunningScript::script());
        m.start_ffmpeg(&transcoder, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        let id = output_id(&output);
        {
            let jobs = m.jobs.lock().unwrap();
            jobs[0]
                .running
                .as_ref()
                .unwrap()
                .served_segments
                .lock()
                .unwrap()
                .insert(0, 1_000);
        }
        m.flush_ownership().await;
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));
        assert_eq!(row.state, "running");
        assert_eq!(row.completed_segment, 0);
        let token = row.fencing_token;

        // Local ffmpeg stops first; ownership is still held so no successor
        // can start writing the shared output beside it.
        m.stop_local_transcodes_for_drain().await;
        let held = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(held.owner_instance_id.as_deref(), Some("pod-a"));
        assert_eq!(held.fencing_token, token);
        // The controls loop is quiesced and cannot overwrite the row.
        m.heartbeat_ownership(false).await;
        let still = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still.owner_instance_id.as_deref(), Some("pod-a"));
        assert_eq!(still.state, "running");

        // Dropping local entries keeps the shared files for the successor.
        m.finish_drain().await;
        assert_eq!(m.active_job_count(), 0);
        let kept = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            std::path::Path::new(&kept.playlist_path).exists(),
            "the generation's output stays for the successor"
        );
        assert_eq!(kept.owner_instance_id.as_deref(), Some("pod-a"));
        assert!(
            cluster_transcodes::release(&mut conn, &id, "pod-a", token)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn an_exited_job_releases_ownership_and_the_same_output_restarts() {
        let db = test_db().await;
        let m = ownership_manager(&db, "pod-a").await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let first = FakeSegmentTranscoder::new(RunningScript::exited_script());
        let first_handle = m
            .start_ffmpeg(&first, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        assert_eq!(m.active_job_count(), 1);
        let second = FakeSegmentTranscoder::new(RunningScript::exited_script());
        let second_handle = m
            .start_ffmpeg(&second, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap_or_else(|error| panic!("same-pod restart was refused: {error}"));
        assert_eq!(first_handle.path, second_handle.path);
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));
        assert!(row.fencing_token >= 2, "the restarted job bumped the fence");
        drop(conn);

        // A later controls pass sees the exited child and releases the row
        // instead of renewing it forever.
        m.heartbeat_ownership(false).await;
        let mut conn = db.writer().acquire().await.unwrap();
        let released = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(released.owner_instance_id, None);
        assert_eq!(released.state, "finished");
    }

    #[tokio::test]
    async fn another_owners_live_row_attaches_without_spawning() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let hash = super::args_hash(&[]);
        let job = job_for_output(
            &output,
            Some("sess"),
            Some("dev"),
            Some("USER"),
            Some(&hash),
        )
        .unwrap();
        let other = TranscodeOwnership::new(db.clone(), "pod-b");
        let held = match other.claim(&job).await.unwrap() {
            ClaimOutcome::Acquired(owned) => owned,
            other => panic!("expected pod-b to own the fresh row: {other:?}"),
        };
        let generation = held.generation();
        std::fs::create_dir_all(&generation.staging_dir).unwrap();
        std::fs::write(&generation.playlist_path, b"#EXTM3U\n").unwrap();
        let m = ownership_manager(&db, "pod-a").await;
        let st = state(&output, None);
        let transcoder = FakeSegmentTranscoder::new(RunningScript::script());
        let handle = m
            .start_ffmpeg(&transcoder, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .expect("attaches to the live owner");
        assert!(m.is_attached(&handle));
        assert!(
            transcoder.requests.lock().unwrap().is_empty(),
            "an attached request never spawns a second encoder"
        );
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-b"));
        assert_eq!(row.fencing_token, held.token());
        drop(conn);
        assert!(held.release().await.unwrap());
    }

    #[tokio::test]
    async fn a_stale_lost_fence_kills_only_the_job_with_that_token() {
        let db = test_db().await;
        let m = ownership_manager(&db, "pod-a").await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let first = FakeSegmentTranscoder::new(RunningScript::script());
        let first_handle = m
            .start_ffmpeg(&first, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        let old_owned = {
            let jobs = m.jobs.lock().unwrap();
            jobs.iter()
                .find(|job| job.handle.path == first_handle.path)
                .unwrap()
                .running
                .as_ref()
                .unwrap()
                .ownership
                .clone()
                .unwrap()
        };
        m.supersede(&first_handle).await;
        let second = FakeSegmentTranscoder::new(RunningScript::script());
        m.start_ffmpeg(&second, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        let newer = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(newer.owner_instance_id.as_deref(), Some("pod-a"));
        assert!(newer.fencing_token > old_owned.token());

        // A lost-fence result for the old token must not kill the newer job.
        m.kill_lost_ownership(&old_owned).await;
        assert_eq!(m.active_job_count(), 1, "the newer job survived");
        let alive = {
            let jobs = m.jobs.lock().unwrap();
            jobs[0]
                .running
                .as_ref()
                .unwrap()
                .ownership
                .as_ref()
                .unwrap()
                .token()
        };
        assert_eq!(alive, newer.fencing_token);

        // Expiring the current row and flushing makes its own fence lose,
        // which kills it and keeps the shared files (no delete on lost fence).
        cluster_transcodes::expire_lease(&mut conn, &id)
            .await
            .unwrap();
        drop(conn);
        m.flush_ownership().await;
        assert_eq!(m.active_job_count(), 0);
        let mut conn = db.writer().acquire().await.unwrap();
        let kept = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            std::path::Path::new(&kept.playlist_path).exists(),
            "lost-fence cleanup keeps the generation's shared files"
        );
    }

    /// DT-02/DT-09: two pods race to start the same output. Exactly one
    /// acquires and spawns an encoder; the other attaches to the same
    /// generation and serves it without spawning.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dt_02_dt_09_simultaneous_start_runs_one_publisher_and_attaches() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let a = ownership_manager(&db, "pod-a").await;
        let b = ownership_manager(&db, "pod-b").await;
        let ta = FakeSegmentTranscoder::new(RunningScript::script());
        let tb = FakeSegmentTranscoder::new(RunningScript::script());
        let (ra, rb) = tokio::join!(
            a.start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new())),
            b.start_ffmpeg(&tb, ffmpeg_req(&st, &output, Vec::new())),
        );
        let (ha, hb) = (ra.expect("A result"), rb.expect("B result"));
        assert_eq!(ha.path, hb.path);
        let spawned = ta.requests.lock().unwrap().len() + tb.requests.lock().unwrap().len();
        assert_eq!(spawned, 1, "one publisher, one encoder");
        assert_eq!(
            u8::from(a.is_attached(&ha)) + u8::from(b.is_attached(&hb)),
            1,
            "one pod owns the job and the other attaches"
        );
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.fencing_token, 1, "one acquisition, ever");
        assert_eq!(row.attempt, 0);
        let generation_dirs: Vec<_> = std::fs::read_dir(tmp.path().join(&id))
            .expect("output dir")
            .flatten()
            .collect();
        assert_eq!(generation_dirs.len(), 1, "one generation directory");
        assert!(
            row.staging_dir.ends_with(&format!("{id}/gen-0000000001")),
            "{}",
            row.staging_dir
        );
        drop(conn);
        // A second identical request on the other pod attaches too.
        let c = ownership_manager(&db, "pod-c").await;
        let tc = FakeSegmentTranscoder::new(RunningScript::script());
        let hc = c
            .start_ffmpeg(&tc, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .expect("second attach");
        assert!(c.is_attached(&hc));
        assert!(tc.requests.lock().unwrap().is_empty());
    }

    /// DT-02/DT-03: after a takeover a stale owner wakes up and writes another
    /// segment in its old generation; its fenced publish is rejected, the job
    /// is stopped, and the read path never serves the uncommitted file.
    #[tokio::test]
    async fn dt_03_stale_owner_publish_is_rejected_and_never_served() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let a = ownership_manager(&db, "pod-a").await;
        let ta = FakeSegmentTranscoder::new(RunningScript::script());
        let ha = a
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        assert_eq!(
            cluster_transcodes::expire_lease(&mut conn, &id)
                .await
                .expect("expire"),
            1
        );
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.completed_segment, 0);
        drop(conn);

        // Pod B takes the expired row over at the committed cursor + 1.
        let b = ownership_manager(&db, "pod-b").await;
        let tb = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out1.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        });
        let hb = b
            .start_ffmpeg(&tb, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .expect("takeover");
        let mut conn = db.writer().acquire().await.unwrap();
        let taken = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(taken.fencing_token, 2);
        assert_eq!(taken.run_start_segment, 1);
        assert_eq!(taken.completed_segment, 1);
        drop(conn);
        assert!(!b.is_attached(&hb));

        // The stale owner resumes and writes segment 2 into its dead generation.
        let old_generation = a
            .with_running(&ha, |running| running.ownership.clone())
            .flatten()
            .expect("A still holds its old ownership")
            .generation()
            .staging_dir
            .clone();
        std::fs::write(
            std::path::Path::new(&old_generation).join("out2.ts"),
            b"zombie\n",
        )
        .unwrap();
        a.publish_segments_now().await;
        assert_eq!(a.active_job_count(), 0, "the stale ffmpeg was stopped");

        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.completed_segment, 1, "the zombie's commit was rejected");
        drop(conn);
        assert!(
            b.resolve_committed_segment(&output, 2, ".ts")
                .await
                .is_none(),
            "the read path never serves an uncommitted zombie segment"
        );
        assert!(
            b.resolve_committed_segment(&output, 0, ".ts")
                .await
                .is_some(),
            "an older committed segment is still resolvable from its generation"
        );
        assert_eq!(hb.path, ha.path);
    }

    /// DT-04/DT-10: on PostgreSQL the start consults the recorded cluster
    /// capabilities/load, and refuses to place an encode on a node that lacks
    /// its encoder.
    #[tokio::test]
    async fn dt_04_placement_refuses_a_node_without_the_codec() {
        let db = test_db().await;
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster::register_instance(
            &mut conn, "pod-a", None, "0.4.1", "serving", 60_000,
        )
        .await
        .unwrap();
        ferrofin_db::cluster::set_instance_capabilities(
            &mut conn,
            "pod-a",
            r#"{"encoders":["libx265"],"hwaccels":[],"max_jobs":2,"max_hw_jobs":0}"#,
            2,
            0,
        )
        .await
        .unwrap();
        drop(conn);

        let m = managed(&db, "pod-a");
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let mut st = state(&output, None);
        st.video_stream = Some(ferrofin_model::entities_media::MediaStream {
            codec: Some("h264".to_owned()),
            ..Default::default()
        });
        st.output_video_codec = Some("h264".to_owned());
        let transcoder = FakeSegmentTranscoder::new(RunningScript::script());
        let error = m
            .start_ffmpeg(&transcoder, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(error, StartFfmpegError::Busy(_)), "{error:?}");
        assert!(
            transcoder.requests.lock().unwrap().is_empty(),
            "no encoder is spawned when placement refuses"
        );
        let mut conn = db.writer().acquire().await.unwrap();
        assert!(
            cluster_transcodes::by_id(&mut conn, &output_id(&output))
                .await
                .unwrap()
                .is_none(),
            "no ownership row is taken when placement refuses"
        );
    }

    /// DT-15: a live row written under another output-hash version is refused
    /// rather than attached, and starts no encoder.
    #[tokio::test]
    async fn dt_15_another_hash_version_is_not_attached() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let hash = super::args_hash(&[]);
        let mut job =
            job_for_output(&output, Some("sess"), Some("dev"), None, Some(&hash)).unwrap();
        job.hash_version = 2;
        let other = TranscodeOwnership::new(db.clone(), "pod-b");
        let held = match other.claim(&job).await.unwrap() {
            ClaimOutcome::Acquired(owned) => owned,
            outcome => panic!("pod-b owns: {outcome:?}"),
        };
        let m = ownership_manager(&db, "pod-a").await;
        let st = state(&output, None);
        let transcoder = FakeSegmentTranscoder::new(RunningScript::script());
        let error = m
            .start_ffmpeg(&transcoder, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(error, StartFfmpegError::Busy(_)), "{error:?}");
        assert!(transcoder.requests.lock().unwrap().is_empty());
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.fencing_token, 1);
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-b"));
        drop(conn);
        held.finish_and_release("finished", None).await;
    }

    /// ProcessId is written under the fence right after spawn, and a duplicate
    /// publish is a Noop rather than a lost fence, so a healthy owner survives
    /// concurrent publish passes.
    #[tokio::test]
    async fn process_id_and_concurrent_publish_keep_the_owner_alive() {
        let db = test_db().await;
        let m = ownership_manager(&db, "pod-a").await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            process_id: Some(4242),
            ..FakeScript::default()
        };
        let transcoder = FakeSegmentTranscoder::new(script);
        let handle = m
            .start_ffmpeg(&transcoder, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.process_id, Some(4242));
        assert_eq!(row.state, "running");
        assert_eq!(row.completed_segment, 0);
        drop(conn);

        // A concurrent/duplicate publish at the cursor is a no-op, not a kill.
        let owned = m
            .with_running(&handle, |running| running.ownership.clone())
            .flatten()
            .expect("owned");
        assert_eq!(
            owned.publish_segment(0).await.unwrap(),
            cluster_transcodes::PublishOutcome::Noop
        );
        let staging = std::path::PathBuf::from(&owned.generation().staging_dir);
        std::fs::write(staging.join("out1.ts"), b"seg1").unwrap();
        let (first, second) = tokio::join!(m.publish_segments_now(), m.publish_segments_now());
        let _ = (first, second);
        assert_eq!(
            m.active_job_count(),
            1,
            "concurrent publish passes never kill a healthy owner"
        );
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.completed_segment, 1);
        assert_eq!(row.process_id, Some(4242));
    }

    /// DT-15 companion: different planned arguments (event vs segment/seek)
    /// still attach to the same output row rather than failing Busy.
    #[tokio::test]
    async fn different_plan_attaches_to_the_live_generation() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let a = ownership_manager(&db, "pod-a").await;
        let b = ownership_manager(&db, "pod-b").await;
        let args_a = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            "-start_number".to_owned(),
            "0".to_owned(),
            output.to_string_lossy().into_owned(),
        ];
        let args_b = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            "-hls_playlist_type".to_owned(),
            "event".to_owned(),
            output.to_string_lossy().into_owned(),
        ];
        let ta = FakeSegmentTranscoder::new(RunningScript::script());
        let tb = FakeSegmentTranscoder::new(RunningScript::script());
        let ha = a
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, args_a))
            .await
            .expect("A owns");
        let hb = b
            .start_ffmpeg(&tb, ffmpeg_req(&st, &output, args_b))
            .await
            .expect("B attaches despite different plan argv");
        assert_eq!(ha.path, hb.path);
        assert!(b.is_attached(&hb));
        assert!(tb.requests.lock().unwrap().is_empty(), "B spawned nothing");
        assert_eq!(ta.requests.lock().unwrap().len(), 1);
    }

    /// A second start on the same manager reuses the live owned job rather
    /// than inserting a duplicate entry or marking the owner attached.
    #[tokio::test]
    async fn same_manager_duplicate_start_reuses_the_live_job() {
        let db = test_db().await;
        let m = ownership_manager(&db, "pod-a").await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let ta = FakeSegmentTranscoder::new(RunningScript::script());
        let tb = FakeSegmentTranscoder::new(RunningScript::script());
        let first = m
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        let second = m
            .start_ffmpeg(&tb, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        assert_eq!(first.path, second.path);
        assert_eq!(m.active_job_count(), 1, "no duplicate registered entry");
        assert_eq!(ta.requests.lock().unwrap().len(), 1);
        assert!(tb.requests.lock().unwrap().is_empty());
        let jobs = m.jobs.lock().unwrap();
        let owned = jobs
            .iter()
            .find(|job| job.running.is_some())
            .expect("owned entry");
        assert!(!owned.attached, "the live owner stays an owner");
        assert!(owned.running.as_ref().unwrap().ownership.is_some());
    }

    /// A re-acquired generation starts ffmpeg at its resume cursor even when
    /// the planner argv had no `-start_number`.
    #[tokio::test]
    async fn reacquire_injects_start_number_and_commits_past_cursor() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let arguments = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            "-hls_segment_filename".to_owned(),
            tmp.path().join("out%d.ts").to_string_lossy().into_owned(),
            output.to_string_lossy().into_owned(),
        ];
        let hash = super::args_hash(&arguments);
        let mut job =
            job_for_output(&output, Some("sess"), Some("dev"), None, Some(&hash)).unwrap();
        job.output_kind = "hls".to_owned();
        job.segment_container = "ts".to_owned();
        job.segment_extension = ".ts".to_owned();
        let mut conn = db.writer().acquire().await.unwrap();
        let first = cluster_transcodes::acquire(&mut conn, &job, "pod-old", 60_000)
            .await
            .unwrap()
            .expect("fresh");
        assert_eq!(
            cluster_transcodes::publish_segment(
                &mut conn,
                &job.output_id,
                "pod-old",
                first.fence,
                1,
                60_000
            )
            .await
            .unwrap(),
            cluster_transcodes::PublishOutcome::Published
        );
        assert_eq!(
            cluster_transcodes::publish_segment(
                &mut conn,
                &job.output_id,
                "pod-old",
                first.fence,
                2,
                60_000
            )
            .await
            .unwrap(),
            cluster_transcodes::PublishOutcome::Published
        );
        cluster_transcodes::release(&mut conn, &job.output_id, "pod-old", first.fence)
            .await
            .unwrap();
        drop(conn);

        let m = ownership_manager(&db, "pod-a").await;
        let st = state(&output, None);
        let script = FakeScript {
            segment_files: vec!["out3.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let transcoder = FakeSegmentTranscoder::new(script);
        m.start_ffmpeg(&transcoder, ffmpeg_req(&st, &output, arguments))
            .await
            .expect("re-acquired generation starts");
        let request = transcoder.requests.lock().unwrap()[0].clone();
        let after = |flag: &str| {
            request
                .arguments
                .windows(2)
                .find(|pair| pair[0] == flag)
                .map(|pair| pair[1].clone())
        };
        assert_eq!(after("-start_number").as_deref(), Some("3"));
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &job.output_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.fencing_token, 2);
        assert_eq!(row.run_start_segment, 3);
        assert_eq!(row.completed_segment, 3);
    }

    /// Progressive jobs are generation-fenced like segmented jobs (design
    /// section 8.6): each acquisition writes its own growing file, a second
    /// request attaches to the live generation, and a takeover fences the new
    /// file path so the zombie owner cannot overwrite what readers serve.
    #[tokio::test]
    async fn progressive_generation_is_fenced_on_takeover() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.ts");
        let mut st = state(&output, None);
        st.transcoding_type = TranscodingJobType::Progressive;
        let args = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            output.to_string_lossy().into_owned(),
        ];
        let a = ownership_manager(&db, "pod-a").await;
        let b = ownership_manager(&db, "pod-b").await;
        let ta = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.ts".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        });
        let tb = FakeSegmentTranscoder::new(FakeScript::default());
        let ha = a
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, args.clone()))
            .await
            .expect("progressive starts");
        let started = ta.requests.lock().unwrap()[0].clone();
        let gen1 = tmp.path().join("out").join("gen-0000000001");
        assert_eq!(
            started.arguments.last().map(String::as_str),
            Some(gen1.join("out.ts").to_string_lossy().as_ref()),
            "the growing file is written inside its generation directory"
        );
        let hb = b
            .start_ffmpeg(&tb, ffmpeg_req(&st, &output, args.clone()))
            .await
            .expect("progressive attaches to the live generation");
        assert_eq!(ha.path, hb.path);
        assert!(b.is_attached(&hb));
        assert!(tb.requests.lock().unwrap().is_empty());
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.output_kind, "progressive");
        assert_eq!(row.playlist_path, gen1.join("out.ts").to_string_lossy());
        cluster_transcodes::expire_lease(&mut conn, "out")
            .await
            .unwrap();
        drop(conn);

        // B takes over at fence 2 into a different generation path.
        let tb2 = FakeSegmentTranscoder::new(FakeScript {
            extra_files: vec!["out.ts".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        });
        let hb2 = b
            .start_ffmpeg(&tb2, ffmpeg_req(&st, &output, args.clone()))
            .await
            .expect("takeover starts a new progressive generation");
        let taken_request = tb2.requests.lock().unwrap()[0].clone();
        let gen2 = tmp.path().join("out").join("gen-0000000002");
        assert_eq!(
            taken_request.arguments.last().map(String::as_str),
            Some(gen2.join("out.ts").to_string_lossy().as_ref()),
            "the takeover writes a new generation file, never the old one"
        );
        assert!(!b.is_attached(&hb2));
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.fencing_token, 2);
        assert_eq!(row.playlist_path, gen2.join("out.ts").to_string_lossy());
        drop(conn);

        // A's next heartbeat loses the fence and stops its stale process.
        a.heartbeat_ownership(true).await;
        assert_eq!(
            a.active_job_count(),
            0,
            "the stale progressive owner stopped"
        );
        assert!(
            gen1.join("out.ts").exists(),
            "the old generation file stays isolated"
        );
        assert!(
            gen2.join("out.ts").exists(),
            "the current generation file is separate"
        );
    }

    /// A paused owner's local generation fast path must not serve its old
    /// generation after another pod acquired fence 2; reads resolve the row.
    #[tokio::test]
    async fn stale_local_owner_resolves_the_taken_over_generation() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let a = ownership_manager(&db, "pod-a").await;
        let ta = FakeSegmentTranscoder::new(RunningScript::script());
        a.start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        cluster_transcodes::expire_lease(&mut conn, &id)
            .await
            .unwrap();
        drop(conn);
        let b = ownership_manager(&db, "pod-b").await;
        let tb = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out1.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        });
        b.start_ffmpeg(&tb, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .expect("B takes over");
        let resolved = a
            .transcode_generation(&output)
            .await
            .expect("A resolves the row, not its local generation");
        assert_eq!(resolved.fence, 2);
        let segment1 = a
            .resolve_committed_segment(&output, 1, ".ts")
            .await
            .expect("B's committed segment");
        assert!(
            segment1.to_string_lossy().contains("gen-0000000002"),
            "{}",
            segment1.display()
        );
        let old = a
            .resolve_committed_segment(&output, 0, ".ts")
            .await
            .expect("older generation segment");
        assert!(old.to_string_lossy().contains("gen-0000000001"));
    }

    /// Attached waits are bounded (shortened timeout in tests) and never
    /// leave a dangling local entry.
    #[tokio::test]
    async fn attached_waits_time_out_bounded() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let hash = super::args_hash(&[]);
        let job = job_for_output(&output, Some("sess"), Some("dev"), None, Some(&hash)).unwrap();
        let other = TranscodeOwnership::new(db.clone(), "pod-b");
        let held = match other.claim(&job).await.unwrap() {
            ClaimOutcome::Acquired(owned) => owned,
            outcome => panic!("pod-b owns: {outcome:?}"),
        };
        let mut m = ownership_manager(&db, "pod-a").await;
        m.attached_wait_timeout_ms = 50;
        let st = state(&output, None);
        let ta = FakeSegmentTranscoder::new(FakeScript::default());
        let started = std::time::Instant::now();
        let error = m
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(error, StartFfmpegError::Failed(_)), "{error:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(m.active_job_count(), 0);

        // The owning row names a generation whose playlist appears, so attach
        // succeeds, but segment 0 is not committed: the segment wait is bounded.
        std::fs::create_dir_all(&held.generation().staging_dir).unwrap();
        std::fs::write(&held.generation().playlist_path, b"#EXTM3U\n").unwrap();
        let handle = m
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .expect("attaches");
        let started = std::time::Instant::now();
        assert!(
            !m.wait_for_segment(&handle, &output, 0).await,
            "uncommitted segment never becomes served"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        held.finish_and_release("finished", None).await;
    }

    /// On shared ownership the idle reaper and rolling cleaner stay off: a
    /// remote pod's readers are not visible in this pod's activity stamps.
    #[tokio::test]
    async fn reaper_and_cleaner_do_not_reap_shared_generation() {
        let db = test_db().await;
        let m = ownership_manager(&db, "pod-a").await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let ta = FakeSegmentTranscoder::new(RunningScript::script());
        let handle = m
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap();
        {
            let mut jobs = m.jobs.lock().unwrap();
            jobs[0].last_activity = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(600))
                .unwrap();
            assert!(jobs[0].running.as_ref().unwrap().segment_cleaner.is_none());
        }
        m.start_segment_cleaner(&st, &handle);
        assert!(
            m.with_running(&handle, |running| running.segment_cleaner.is_some())
                .is_none()
                || m.with_running(&handle, |running| running.segment_cleaner.is_some())
                    == Some(false),
            "no local rolling cleaner on shared ownership"
        );
        // Another pod is serving this output on the share: its DB activity
        // keeps the owner alive even though this pod's local clock is stale.
        let remote = TranscodeOwnership::new(db.clone(), "pod-b");
        remote
            .record_activity(&output_id(&output), 1)
            .await
            .unwrap();
        assert!(
            m.reap_idle_jobs().await.is_empty(),
            "idle reaper leaves the shared owner alive while another pod has a consumer"
        );
        assert_eq!(m.active_job_count(), 1);
    }

    /// M1: a chosen pod that adopted its mailbox and then failed must not look
    /// like a live generation the requester can attach to; the wait errors so
    /// acquisition rotates to the next candidate.
    #[tokio::test]
    async fn wait_for_assignment_generation_rejects_an_adopted_then_failed_row() {
        use crate::transcoding::limits::TranscodeLimits;
        use ferrofin_traits::media_encoding::{
            HlsStreamRequest, TranscodeAssignmentRequest, TranscodeNeed,
        };
        let db = test_db().await;
        register_presence(
            &db,
            "pod-a",
            r#"{"encoders":["libx265"],"hwaccels":[],"max_jobs":2,"max_hw_jobs":0}"#,
            2,
            0,
        )
        .await;
        register_presence(
            &db,
            "pod-b",
            r#"{"encoders":["libx264"],"hwaccels":[],"max_jobs":2,"max_hw_jobs":0}"#,
            2,
            0,
        )
        .await;
        register_presence(
            &db,
            "pod-c",
            r#"{"encoders":["libx264"],"hwaccels":[],"max_jobs":2,"max_hw_jobs":0}"#,
            2,
            0,
        )
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let request = HlsStreamRequest {
            item_id: uuid::Uuid::from_u128(1),
            video_codec: Some("h264".to_owned()),
            ..HlsStreamRequest::default()
        };
        let mailbox = TranscodeAssignmentRequest::new(&request, "vod", false, Some(0))
            .to_json()
            .unwrap();
        let mut job =
            job_for_output(&root.join("out.m3u8"), None, None, None, Some("args")).unwrap();
        job.request_json = Some(mailbox);
        let need = TranscodeNeed {
            output_codec: Some("h264"),
            encodes: true,
            hw_type: HardwareAccelerationType::none,
            video_type: None,
            enable_hardware_encoding: false,
            live_stream_owner: None,
        };
        let a = TranscodeOwnership::new(db.clone(), "pod-a");
        let b = TranscodeOwnership::new(db.clone(), "pod-b");
        let assigned = match a
            .claim_with_admission(&job, &need, false, TranscodeLimits::default())
            .await
            .unwrap()
        {
            ClaimOutcome::Assigned { owner, fence } => (owner, fence),
            other => panic!("expected assignment: {other:?}"),
        };
        assert_eq!(assigned.0, "pod-b");
        let owned = b
            .adopt_assignment(&job, assigned.1)
            .await
            .unwrap()
            .expect("adopt");
        owned.finish_and_release("failed", Some("boom")).await;
        let m = managed(&db, "pod-a");
        let error = m
            .wait_for_assignment_generation("out", "pod-b", assigned.1)
            .await
            .expect_err("failed adopted generation must not be reported live");
        assert!(error.contains("expired or ended"), "{error}");
    }

    /// R1: a chosen pod that hangs renewing its pending mailbox must not keep
    /// the requester attached forever. The requester expires the pending row
    /// at its bounded wait, rotates to the next candidate, and ends in a typed
    /// Busy/503 rather than a Failed/500; the hung pod's renewal then fails.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hung_pending_assignment_rotates_and_ends_busy() {
        use ferrofin_traits::media_encoding::{HlsStreamRequest, TranscodeAssignmentRequest};
        use std::time::{Duration, Instant};
        let db = test_db().await;
        register_presence(
            &db,
            "pod-a",
            r#"{"encoders":["libx265"],"hwaccels":[],"max_jobs":2,"max_hw_jobs":0}"#,
            2,
            0,
        )
        .await;
        register_presence(
            &db,
            "pod-b",
            r#"{"encoders":["libx264"],"hwaccels":[],"max_jobs":2,"max_hw_jobs":0}"#,
            2,
            0,
        )
        .await;
        register_presence(
            &db,
            "pod-c",
            r#"{"encoders":["libx264"],"hwaccels":[],"max_jobs":2,"max_hw_jobs":0}"#,
            2,
            0,
        )
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let mut st = state(&output, None);
        st.video_stream = Some(ferrofin_model::entities_media::MediaStream {
            codec: Some("h264".to_owned()),
            ..Default::default()
        });
        st.output_video_codec = Some("h264".to_owned());
        let mut m = managed(&db, "pod-a");
        m.attached_wait_timeout_ms = 100;
        let mailbox =
            TranscodeAssignmentRequest::new(&HlsStreamRequest::default(), "vod", false, Some(0))
                .to_json()
                .unwrap();
        // Pod B "hangs" planning while renewing its unclaimed mailbox.
        let hung = {
            let db = db.clone();
            tokio::spawn(async move {
                loop {
                    let mut conn = db.writer().acquire().await.expect("writer");
                    let renewed =
                        cluster_transcodes::renew_assignment(&mut conn, "out", "pod-b", 1, 10_000)
                            .await
                            .unwrap_or(false);
                    if !renewed {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };
        let transcoder = FakeSegmentTranscoder::new(RunningScript::script());
        let started = Instant::now();
        let error = m
            .start_ffmpeg_with_mailbox(
                &transcoder,
                ffmpeg_req(&st, &output, Vec::new()),
                Some(mailbox),
            )
            .await
            .expect_err("hung candidates end Busy");
        assert!(matches!(error, StartFfmpegError::Busy(_)), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(transcoder.requests.lock().unwrap().is_empty());
        hung.await.unwrap();
        // The hung pod's denied renewal and the requester's expiry leave no
        // live pending row behind; the next request can claim a fresh fence.
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "failed");
        assert_eq!(row.lease_expires_at_ms, 0);
        assert_eq!(row.request_json, None);
        assert!(
            !cluster_transcodes::renew_assignment(&mut conn, "out", "pod-b", 1, 10_000)
                .await
                .unwrap()
        );
    }

    /// Placement fails closed with no presence/channel capacity, falls back to
    /// row caps for `{}` capabilities, and counts real hardware load.
    #[tokio::test]
    async fn placement_fails_closed_and_counts_hardware_load() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);

        // No presence row at all: refuse rather than start unadmitted.
        let m = managed(&db, "pod-a");
        let ta = FakeSegmentTranscoder::new(RunningScript::script());
        let error = m
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(error, StartFfmpegError::Busy(_)), "{error:?}");

        // Row caps backstop `{}` capabilities: default MaxJobs = 1 allows a copy,
        // zero MaxJobs refuses, and an encode needs an advertised encoder.
        register_presence(&db, "pod-a", "{}", 1, 0).await;
        m.start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .expect("copy fits MaxJobs=1 fallback");
        let output2 = tmp.path().join("out2.m3u8");
        let mut st_h264 = state(&output2, None);
        st_h264.video_stream = Some(ferrofin_model::entities_media::MediaStream {
            codec: Some("h264".to_owned()),
            ..Default::default()
        });
        st_h264.output_video_codec = Some("h264".to_owned());
        let error = m
            .start_ffmpeg(&ta, ffmpeg_req(&st_h264, &output2, Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(error, StartFfmpegError::Busy(_)), "{error:?}");

        // Hardware load is counted from job rows; a second hardware job hits
        // the one hardware slot and is refused rather than overcommitting.
        let db2 = test_db().await;
        register_presence(
            &db2,
            "pod-a",
            r#"{"encoders":["h264_qsv","libx264"],"hwaccels":["qsv"],"max_jobs":4,"max_hw_jobs":1}"#,
            4,
            1,
        )
        .await;
        let hw = managed(&db2, "pod-a");
        let out3 = tmp.path().join("out3.m3u8");
        let mut st_hw = state(&out3, None);
        st_hw.video_stream = Some(ferrofin_model::entities_media::MediaStream {
            codec: Some("h264".to_owned()),
            ..Default::default()
        });
        st_hw.output_video_codec = Some("h264".to_owned());
        let args_hw = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            "-c:v".to_owned(),
            "h264_qsv".to_owned(),
            out3.to_string_lossy().into_owned(),
        ];
        let mut req = ffmpeg_req(&st_hw, &out3, args_hw.clone());
        req.hardware_acceleration_type = HardwareAccelerationType::qsv;
        req.enable_hardware_encoding = true;
        let t_hw = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out30.ts".to_owned()],
            extra_files: vec!["out3.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        });
        hw.start_ffmpeg(&t_hw, req)
            .await
            .expect("first hw job fits");
        let mut conn = db2.writer().acquire().await.unwrap();
        let load = cluster_transcodes::active_load(&mut conn).await.unwrap();
        assert_eq!(load.len(), 1);
        assert_eq!(load[0].active_jobs, 1);
        assert_eq!(load[0].active_hw_jobs, 1);
        drop(conn);

        let out4 = tmp.path().join("out4.m3u8");
        let mut st_hw2 = st_hw.clone();
        st_hw2.output_file_path = out4.to_string_lossy().into_owned();
        let args_hw2 = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            "-c:v".to_owned(),
            "h264_qsv".to_owned(),
            out4.to_string_lossy().into_owned(),
        ];
        let mut req2 = ffmpeg_req(&st_hw2, &out4, args_hw2);
        req2.hardware_acceleration_type = HardwareAccelerationType::qsv;
        req2.enable_hardware_encoding = true;
        let t_hw2 = FakeSegmentTranscoder::new(RunningScript::script());
        let error = hw.start_ffmpeg(&t_hw2, req2).await.unwrap_err();
        assert!(
            matches!(error, StartFfmpegError::Busy(_)),
            "hardware slot cap refuses a second hardware job: {error:?}"
        );
        assert!(t_hw2.requests.lock().unwrap().is_empty());
    }

    /// R1: an attaching pod with no capacity/encoder/draining still attaches
    /// and serves the owner's live generation without placement admission.
    #[tokio::test]
    async fn attach_works_on_full_draining_no_encoder_node() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let st = state(&output, None);
        let a = ownership_manager(&db, "pod-a").await;
        let ta = FakeSegmentTranscoder::new(RunningScript::script());
        a.start_ffmpeg(&ta, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .expect("owner starts");

        // B is draining, full (MaxJobs=0) and has no libx264 encoder at all.
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster::register_instance(
            &mut conn, "pod-b", None, "0.4.1", "draining", 60_000,
        )
        .await
        .unwrap();
        ferrofin_db::cluster::set_instance_capabilities(
            &mut conn,
            "pod-b",
            r#"{"encoders":["libx265"],"hwaccels":[],"max_jobs":0,"max_hw_jobs":0}"#,
            0,
            0,
        )
        .await
        .unwrap();
        drop(conn);
        let b = managed(&db, "pod-b");
        let tb = FakeSegmentTranscoder::new(RunningScript::script());
        let handle = b
            .start_ffmpeg(&tb, ffmpeg_req(&st, &output, Vec::new()))
            .await
            .expect("full/draining/no-encoder pod still attaches");
        assert!(b.is_attached(&handle));
        assert!(tb.requests.lock().unwrap().is_empty());
        // Serving a committed segment from B works too.
        let id = output_id(&output);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));
    }

    /// R4: two concurrent hardware starts on one pod serialise placement and
    /// acquire in one writer transaction, so only one takes the hardware slot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_hardware_starts_cannot_overcommit_max_hw_jobs() {
        let db = test_db().await;
        register_presence(
            &db,
            "pod-a",
            r#"{"encoders":["h264_qsv","libx264"],"hwaccels":["qsv"],"max_jobs":4,"max_hw_jobs":1}"#,
            4,
            1,
        )
        .await;
        let m = managed(&db, "pod-a");
        let tmp = tempfile::tempdir().unwrap();
        let out_a = tmp.path().join("outa.m3u8");
        let mut st_a = state(&out_a, None);
        st_a.video_stream = Some(ferrofin_model::entities_media::MediaStream {
            codec: Some("h264".to_owned()),
            ..Default::default()
        });
        st_a.output_video_codec = Some("h264".to_owned());
        let args_a = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            "-c:v".to_owned(),
            "h264_qsv".to_owned(),
            out_a.to_string_lossy().into_owned(),
        ];
        let mut req_a = ffmpeg_req(&st_a, &out_a, args_a);
        req_a.hardware_acceleration_type = HardwareAccelerationType::qsv;
        req_a.enable_hardware_encoding = true;
        let script_a = FakeScript {
            segment_files: vec!["outa0.ts".to_owned()],
            extra_files: vec!["outa.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let out_b = tmp.path().join("outb.m3u8");
        let mut st_b = state(&out_b, None);
        st_b.video_stream = Some(ferrofin_model::entities_media::MediaStream {
            codec: Some("h264".to_owned()),
            ..Default::default()
        });
        st_b.output_video_codec = Some("h264".to_owned());
        let args_b = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            "-c:v".to_owned(),
            "h264_qsv".to_owned(),
            out_b.to_string_lossy().into_owned(),
        ];
        let mut req_b = ffmpeg_req(&st_b, &out_b, args_b);
        req_b.hardware_acceleration_type = HardwareAccelerationType::qsv;
        req_b.enable_hardware_encoding = true;
        let script_b = FakeScript {
            segment_files: vec!["outb0.ts".to_owned()],
            extra_files: vec!["outb.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let ta = FakeSegmentTranscoder::new(script_a);
        let tb = FakeSegmentTranscoder::new(script_b);
        let (ra, rb) = tokio::join!(m.start_ffmpeg(&ta, req_a), m.start_ffmpeg(&tb, req_b),);
        let successes = usize::from(ra.is_ok()) + usize::from(rb.is_ok());
        assert_eq!(successes, 1, "exactly one hardware job fits: {ra:?} {rb:?}");
        let refused = if ra.is_err() { ra } else { rb };
        assert!(
            matches!(refused, Err(StartFfmpegError::Busy(_))),
            "{refused:?}"
        );
        let mut conn = db.writer().acquire().await.unwrap();
        let load = cluster_transcodes::active_load(&mut conn).await.unwrap();
        assert_eq!(load.len(), 1);
        assert_eq!(load[0].active_jobs, 1);
        assert_eq!(load[0].active_hw_jobs, 1);
    }

    /// R2: writer playlist updates after segment commit (with no new segment)
    /// and after child exit are still published atomically; no missing last
    /// playlist entry.
    #[tokio::test]
    async fn writer_playlist_is_republished_without_new_segments() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("out.m3u8");
        let segment = tmp.path().join("out0.ts");
        let arguments = vec![
            "-i".to_owned(),
            "in.mkv".to_owned(),
            "-hls_segment_filename".to_owned(),
            tmp.path().join("out%d.ts").to_string_lossy().into_owned(),
            output.to_string_lossy().into_owned(),
        ];
        let st = state(&output, Some(&segment));
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let m = ownership_manager(&db, "pod-a").await;
        let ta = FakeSegmentTranscoder::new(script);
        let handle = m
            .start_ffmpeg(&ta, ffmpeg_req(&st, &output, arguments))
            .await
            .expect("starts and commits segment 0");
        let id = output_id(&output);
        let generation = m.transcode_generation(&output).await.expect("row");
        assert_eq!(generation.completed_segment, 0);
        let staging = std::path::PathBuf::from(&generation.staging_dir);
        let writer = staging.join(".ffmpeg-out.m3u8");
        let served = std::path::PathBuf::from(&generation.playlist_path);

        // ffmpeg rewrites the playlist after the segment commit: no new segment
        // exists, yet the publish pass must copy it.
        std::fs::write(&writer, b"#EXTM3U\n#EXTINF:1.0,\nout0.ts\n").unwrap();
        m.publish_segments_now().await;
        assert_eq!(
            std::fs::read(&served).unwrap(),
            b"#EXTM3U\n#EXTINF:1.0,\nout0.ts\n"
        );

        // The child has exited; a final writer update must still reach the
        // served playlist before the ownership row is released.
        std::fs::write(
            &writer,
            b"#EXTM3U\n#EXTINF:1.0,\nout0.ts\n#EXTINF:1.0,\nout1.ts\n",
        )
        .unwrap();
        m.publish_segments_now().await;
        assert!(
            std::fs::read_to_string(&served)
                .unwrap()
                .contains("out1.ts")
        );
        m.heartbeat_ownership(false).await;
        drop(handle);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.owner_instance_id, None);
        assert!(
            std::fs::read_to_string(&served)
                .unwrap()
                .contains("out1.ts"),
            "final playlist survived release"
        );
    }

    #[test]
    fn atomic_playlist_publish_replaces_target_and_cleans_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path();
        let writer = super::ffmpeg_writer_playlist(staging, "out");
        let playlist = staging.join("out.m3u8");
        std::fs::write(&writer, b"#EXTM3U\n#EXTINF:1.0,\nout0.ts\n").unwrap();
        super::publish_playlist_atomic(staging, "out", &playlist).unwrap();
        assert_eq!(
            std::fs::read_to_string(&playlist).unwrap(),
            "#EXTM3U\n#EXTINF:1.0,\nout0.ts\n"
        );
        assert!(!staging.join(".publish-out.m3u8.tmp").exists());
    }
}

#[cfg(test)]
pub(super) mod throttle_tests {
    use super::super::progress::FfmpegProgress;
    use super::super::throttler::{PauseKeys, ThrottleProgress};
    use super::*;
    use crate::{BaseEncodingJobOptions, TranscodeDisplayNames};
    use ferrofin_model::branding::BrandingOptions;
    use ferrofin_model::configuration::{EncodingOptions, ServerConfiguration};
    use ferrofin_model::dto::MediaSourceInfo;
    use ferrofin_util::ticks::TICKS_PER_SECOND;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Shared live-config fake used by the runtime and segment-cleaner tests.
    pub(super) struct LiveOptions {
        pub(super) options: Mutex<EncodingOptions>,
        pub(super) failed: AtomicBool,
        pub(super) reads: AtomicUsize,
    }
    impl LiveOptions {
        pub(super) fn new(options: EncodingOptions) -> Self {
            Self {
                options: Mutex::new(options),
                failed: AtomicBool::new(false),
                reads: AtomicUsize::new(0),
            }
        }
    }
    #[async_trait]
    impl ferrofin_traits::configuration::ServerConfigurationManager for LiveOptions {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            panic!("this test only reads encoding options")
        }
        async fn configuration(&self) -> Result<Arc<ServerConfiguration>, ServiceError> {
            Err(ServiceError::backend("unexpected general config read"))
        }
        async fn update_configuration(
            &self,
            _configuration: &ServerConfiguration,
        ) -> Result<(), ServiceError> {
            Err(ServiceError::backend("unexpected general config write"))
        }
        async fn get_branding(&self) -> Result<BrandingOptions, ServiceError> {
            Err(ServiceError::backend("unexpected branding read"))
        }
        async fn update_branding(&self, _branding: &BrandingOptions) -> Result<(), ServiceError> {
            Err(ServiceError::backend("unexpected branding write"))
        }
        async fn get_encoding_options(&self) -> Result<EncodingOptions, ServiceError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.failed.load(Ordering::SeqCst) {
                Err(ServiceError::backend("fixture settings read failed"))
            } else {
                Ok(self.options.lock().unwrap().clone())
            }
        }
    }

    #[derive(Default)]
    struct ChildState {
        progress: Mutex<Option<FfmpegProgress>>,
        events: Mutex<Vec<Vec<u8>>>,
        fail_write: AtomicBool,
        fail_kill: AtomicBool,
        /// Whether `kill` panics.
        panic_kill: AtomicBool,
        exited: AtomicBool,
        /// How many more progress reads panic.
        panics: AtomicUsize,
    }
    struct ControlledChild(Arc<ChildState>);
    #[async_trait]
    impl TranscodeChild for ControlledChild {
        fn has_exited(&self) -> bool {
            self.0.exited.load(Ordering::SeqCst)
        }
        fn exit_code(&self) -> Option<i32> {
            self.has_exited().then_some(0)
        }
        async fn wait(&self) -> i32 {
            self.0.exited.store(true, Ordering::SeqCst);
            0
        }
        async fn kill(&self) -> Result<(), String> {
            self.0.events.lock().unwrap().push(b"kill".to_vec());
            assert!(
                !self.0.panic_kill.load(Ordering::SeqCst),
                "killing ffmpeg panicked"
            );
            if self.0.fail_kill.load(Ordering::SeqCst) {
                return Err("fixture kill failure".to_owned());
            }
            self.0.exited.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn progress(&self) -> Option<FfmpegProgress> {
            if self
                .0
                .panics
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                panic!("reading ffmpeg progress failed");
            }
            *self.0.progress.lock().unwrap()
        }
        async fn write_stdin(&self, bytes: &[u8]) -> Result<(), String> {
            self.0.events.lock().unwrap().push(bytes.to_vec());
            if self.0.fail_write.load(Ordering::SeqCst) {
                Err("fixture stdin failure".to_owned())
            } else {
                Ok(())
            }
        }
    }
    struct ControlledTranscoder(Arc<ChildState>);
    #[async_trait]
    impl SegmentTranscoder for ControlledTranscoder {
        async fn start_transcode(
            &self,
            req: &SpawnRequest,
        ) -> Result<Box<dyn TranscodeChild>, String> {
            std::fs::write(req.output_dir.join("out.m3u8"), b"#EXTM3U\n")
                .map_err(|error| error.to_string())?;
            Ok(Box::new(ControlledChild(Arc::clone(&self.0))))
        }
    }
    fn state(path: &Path) -> EncodingJobInfo {
        EncodingJobInfo {
            display: TranscodeDisplayNames::default(),
            base_request: BaseEncodingJobOptions::default(),
            video_stream: None,
            audio_stream: None,
            subtitle_stream: None,
            media_source: MediaSourceInfo::default(),
            output_video_codec: Some("copy".to_owned()),
            output_audio_codec: Some("copy".to_owned()),
            output_video_bitrate: None,
            output_audio_bitrate: None,
            output_audio_channels: None,
            output_container: Some("ts".to_owned()),
            output_file_path: path.to_string_lossy().into_owned(),
            input_container: None,
            is_input_video: true,
            subtitle_delivery_method: ferrofin_model::dlna::SubtitleDeliveryMethod::Encode,
            trimmed_subtitle_path: None,
            transcode_reasons: ferrofin_model::session::TranscodeReasons::empty(),
            run_time_ticks: Some(600 * TICKS_PER_SECOND),
            transcoding_type: TranscodingJobType::Hls,
            supported_video_codecs: Vec::new(),
            supported_audio_codecs: Vec::new(),
            supported_subtitle_codecs: Vec::new(),
            segment_length_secs: 6,
            wait_for_path: Some(path.to_path_buf()),
            segment_container: Some("ts".to_owned()),
            play_session_id: Some("throttle-session".to_owned()),
            device_id: Some("throttle-device".to_owned()),
        }
    }
    async fn fixture(
        keys: Option<PauseKeys>,
    ) -> (
        tempfile::TempDir,
        Arc<TranscodeManagerImpl<NoopSessionReporter>>,
        Arc<ChildState>,
        TranscodingJobHandle,
    ) {
        fixture_of(TranscodeManagerImpl::new(NoopSessionReporter).with_pause_keys(keys)).await
    }
    /// A started job on `manager`, whatever its pause-key state.
    async fn fixture_of(
        manager: TranscodeManagerImpl<NoopSessionReporter>,
    ) -> (
        tempfile::TempDir,
        Arc<TranscodeManagerImpl<NoopSessionReporter>>,
        Arc<ChildState>,
        TranscodingJobHandle,
    ) {
        fixture_job(manager, true).await
    }
    /// As [`fixture_of`], for a video (throttle-eligible) or audio-only job.
    async fn fixture_job<S: SessionReporter>(
        manager: TranscodeManagerImpl<S>,
        is_input_video: bool,
    ) -> (
        tempfile::TempDir,
        Arc<TranscodeManagerImpl<S>>,
        Arc<ChildState>,
        TranscodingJobHandle,
    ) {
        let manager = Arc::new(manager);
        let (directory, child, handle) = start_job(&manager, is_input_video).await;
        (directory, manager, child, handle)
    }
    /// Starts one more job on `manager`, in a directory of its own.
    async fn start_job<S: SessionReporter>(
        manager: &TranscodeManagerImpl<S>,
        is_input_video: bool,
    ) -> (tempfile::TempDir, Arc<ChildState>, TranscodingJobHandle) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("out.m3u8");
        let child = Arc::new(ChildState::default());
        let mut state = state(&path);
        state.is_input_video = is_input_video;
        let handle = manager
            .start_ffmpeg(
                &ControlledTranscoder(Arc::clone(&child)),
                StartFfMpegRequest {
                    program: "controlled-ffmpeg",
                    state: &state,
                    output_path: &path,
                    arguments: Vec::new(),
                    log_dir: directory.path().join("logs"),
                    working_dir: None,
                    user_id: None,
                    live_stream: None,
                    enable_hardware_encoding: false,
                    env: Vec::new(),
                    hardware_acceleration_type: HardwareAccelerationType::none,
                },
            )
            .await
            .unwrap();
        (directory, child, handle)
    }
    async fn due(
        manager: &TranscodeManagerImpl<NoopSessionReporter>,
        handle: &TranscodingJobHandle,
    ) {
        let controller = manager
            .with_running(handle, |running| Arc::clone(&running.controller))
            .unwrap();
        controller.lock().await.next_tick = Instant::now();
    }
    fn encoded(child: &ChildState, seconds: i64) {
        *child.progress.lock().unwrap() = Some(FfmpegProgress {
            elapsed_ticks: Some(seconds * TICKS_PER_SECOND),
            framerate: Some(25.0),
            bytes_transcoded: Some(1000),
            bit_rate: None,
        });
    }
    fn progress(
        manager: &TranscodeManagerImpl<NoopSessionReporter>,
        handle: &TranscodingJobHandle,
    ) -> Arc<Mutex<ThrottleProgress>> {
        manager
            .with_running(handle, |running| Arc::clone(&running.progress))
            .unwrap()
    }
    fn options(delay: i32) -> EncodingOptions {
        EncodingOptions {
            enable_throttling: true,
            throttle_delay_seconds: delay,
            ..EncodingOptions::default()
        }
    }

    /// Drives one due tick of a job that is eligible, fully downloaded and over
    /// its throttle delay, so whether a pause key is written depends only on the
    /// keys the manager knows by then.
    async fn tick_over_the_delay(
        manager: &TranscodeManagerImpl<NoopSessionReporter>,
        child: &ChildState,
        handle: &TranscodingJobHandle,
    ) {
        encoded(child, 200);
        progress(manager, handle)
            .lock()
            .unwrap()
            .download_position_ticks = Some(6 * TICKS_PER_SECOND);
        due(manager, handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
    }

    #[tokio::test]
    async fn keys_probed_after_the_job_started_apply_on_a_later_tick() {
        // The startup probe runs in the background, so a job can start first.
        let manager = TranscodeManagerImpl::new(NoopSessionReporter);
        let slot = manager.pause_key_slot();
        let (_directory, manager, child, handle) = fixture_of(manager).await;
        tick_over_the_delay(&manager, &child, &handle).await;
        assert!(
            child.events.lock().unwrap().is_empty(),
            "no key is known yet, so nothing is written"
        );
        slot.set(Some(PauseKeys::Patched));
        tick_over_the_delay(&manager, &child, &handle).await;
        assert_eq!(*child.events.lock().unwrap(), vec![b"p".to_vec()]);
    }

    #[tokio::test]
    async fn a_probe_that_found_no_pause_key_leaves_the_job_unthrottled() {
        let manager = TranscodeManagerImpl::new(NoopSessionReporter);
        let slot = manager.pause_key_slot();
        let (_directory, manager, child, handle) = fixture_of(manager).await;
        slot.set(None);
        tick_over_the_delay(&manager, &child, &handle).await;
        assert!(child.events.lock().unwrap().is_empty());
        slot.set(Some(PauseKeys::Patched));
        tick_over_the_delay(&manager, &child, &handle).await;
        assert!(
            child.events.lock().unwrap().is_empty(),
            "a published \"no keys\" does not turn into keys later"
        );
    }

    #[tokio::test]
    async fn a_job_that_was_never_eligible_does_not_adopt_probed_keys() {
        // An audio-only job gets no throttle timer, so published keys never reach it.
        let manager = TranscodeManagerImpl::new(NoopSessionReporter);
        let slot = manager.pause_key_slot();
        let (_directory, manager, child, handle) = fixture_job(manager, false).await;
        slot.set(Some(PauseKeys::Patched));
        tick_over_the_delay(&manager, &child, &handle).await;
        assert!(child.events.lock().unwrap().is_empty());
        // The same keys fixed up front behave the same way.
        let (_directory, manager, child, handle) = fixture_job(
            TranscodeManagerImpl::new(NoopSessionReporter)
                .with_pause_keys(Some(PauseKeys::Patched)),
            false,
        )
        .await;
        tick_over_the_delay(&manager, &child, &handle).await;
        assert!(child.events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_first_probe_result_stands() {
        let manager = TranscodeManagerImpl::new(NoopSessionReporter).with_pause_keys(None);
        manager.pause_key_slot().set(Some(PauseKeys::Patched));
        let (_directory, manager, child, handle) = fixture_of(manager).await;
        tick_over_the_delay(&manager, &child, &handle).await;
        assert!(
            child.events.lock().unwrap().is_empty(),
            "keys fixed by the composition root are not overwritten by a later probe"
        );
    }

    #[tokio::test]
    async fn first_timer_waits_and_completed_download_controls_live_pause_resume() {
        let (_directory, manager, child, handle) = fixture(Some(PauseKeys::Patched)).await;
        encoded(&child, 200);
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert!(
            child.events.lock().unwrap().is_empty(),
            "the initial five seconds have not elapsed"
        );
        let observer = manager
            .segment_progress(&handle.path, 6 * TICKS_PER_SECOND, 0)
            .unwrap();
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert!(
            child.events.lock().unwrap().is_empty(),
            "resolution/read before response termination must not invent HLS progress"
        );
        observer.complete();
        assert_eq!(
            progress(&manager, &handle)
                .lock()
                .unwrap()
                .download_position_ticks,
            Some(6 * TICKS_PER_SECOND)
        );
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert_eq!(*child.events.lock().unwrap(), vec![b"p".to_vec()]);
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert_eq!(
            child.events.lock().unwrap().len(),
            1,
            "a paused job receives no duplicate pause"
        );
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(195)))
            .await;
        assert_eq!(
            *child.events.lock().unwrap(),
            vec![b"p".to_vec(), b"u".to_vec()]
        );
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&EncodingOptions::default()))
            .await;
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert_eq!(
            *child.events.lock().unwrap(),
            vec![
                b"p".to_vec(),
                b"u".to_vec(),
                b"p".to_vec(),
                b"u".to_vec(),
                b"p".to_vec()
            ]
        );
        manager.kill_and_remove(&handle, false, false).await;
        assert_eq!(
            &child.events.lock().unwrap()[5..],
            &[b"u".to_vec(), b"kill".to_vec()]
        );
        assert_eq!(manager.active_job_count(), 0);
    }

    /// A kill that fails at teardown is logged: ffmpeg may still be running.
    #[tokio::test]
    async fn a_failed_kill_at_teardown_is_logged() {
        use crate::configuration::reader::tests::CapturedLogs;
        let (_directory, manager, child, handle) = fixture(None).await;
        child.fail_kill.store(true, Ordering::SeqCst);
        let logs = CapturedLogs::default();
        let guard = logs.install();
        manager.kill_and_remove(&handle, false, false).await;
        drop(guard);
        let errors = logs.lines_at("ERROR");
        assert!(
            errors
                .iter()
                .any(|line| line.contains("killing ffmpeg at teardown failed")
                    && line.contains("fixture kill failure")),
            "{errors:#?}"
        );
        assert_eq!(manager.active_job_count(), 0);
    }

    /// gl-1411: a teardown whose ffmpeg kill panics still deletes the job's
    /// partial files and tells the session layer, which releases its live
    /// stream: the job is already out of the registry, so nothing would retry
    /// them. The panic is logged with the job.
    #[tokio::test]
    async fn a_teardown_whose_kill_panics_still_cleans_up_and_tells_the_session() {
        use super::tests::RecordingReporter;
        use crate::configuration::reader::tests::CapturedLogs;
        let reporter = Arc::new(RecordingReporter::default());
        let (_directory, manager, child, handle) =
            fixture_job(TranscodeManagerImpl::new(Arc::clone(&reporter)), true).await;
        child.panic_kill.store(true, Ordering::SeqCst);

        let logs = CapturedLogs::default();
        let guard = logs.install();
        manager.kill_and_remove(&handle, true, true).await;
        drop(guard);

        assert_eq!(
            *reporter.killed.lock().unwrap(),
            [(handle.path.clone(), true, true)]
        );
        assert!(!Path::new(&handle.path).exists(), "partial files kept");
        assert_eq!(manager.active_job_count(), 0);
        let errors = logs.lines_at("ERROR");
        assert!(
            errors.len() == 1
                && errors[0].contains("killing ffmpeg panicked")
                && errors[0].contains(&handle.path)
                && errors[0].contains("throttle-session"),
            "{errors:#?}"
        );
    }

    #[tokio::test]
    async fn stdin_failures_keep_state_retry_and_teardown_still_kills() {
        let (_directory, manager, child, handle) = fixture(Some(PauseKeys::Legacy)).await;
        encoded(&child, 200);
        progress(&manager, &handle)
            .lock()
            .unwrap()
            .download_position_ticks = Some(6 * TICKS_PER_SECOND);
        child.fail_write.store(true, Ordering::SeqCst);
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert!(
            !manager
                .with_running(&handle, |running| Arc::clone(&running.controller))
                .unwrap()
                .lock()
                .await
                .paused
        );
        child.fail_write.store(false, Ordering::SeqCst);
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert!(
            manager
                .with_running(&handle, |running| Arc::clone(&running.controller))
                .unwrap()
                .lock()
                .await
                .paused
        );
        child.fail_write.store(true, Ordering::SeqCst);
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&EncodingOptions::default()))
            .await;
        manager.kill_and_remove(&handle, false, false).await;
        assert_eq!(
            *child.events.lock().unwrap(),
            vec![
                b"c".to_vec(),
                b"c".to_vec(),
                PauseKeys::Legacy.resume().to_vec(),
                PauseKeys::Legacy.resume().to_vec(),
                b"kill".to_vec()
            ]
        );
        assert!(child.exited.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn live_document_is_read_only_at_due_timer_and_failure_resumes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("out.m3u8");
        let config = Arc::new(LiveOptions::new(options(60)));
        let manager = Arc::new(
            TranscodeManagerImpl::new(NoopSessionReporter)
                .with_pause_keys(Some(PauseKeys::Patched))
                .with_encoding_configuration(config.clone()),
        );
        let child = Arc::new(ChildState::default());
        let state = state(&path);
        let handle = manager
            .start_ffmpeg(
                &ControlledTranscoder(Arc::clone(&child)),
                StartFfMpegRequest {
                    program: "controlled",
                    state: &state,
                    output_path: &path,
                    arguments: Vec::new(),
                    log_dir: directory.path().join("logs"),
                    working_dir: None,
                    user_id: None,
                    live_stream: None,
                    enable_hardware_encoding: false,
                    env: Vec::new(),
                    hardware_acceleration_type: HardwareAccelerationType::none,
                },
            )
            .await
            .unwrap();
        encoded(&child, 200);
        progress(&manager, &handle)
            .lock()
            .unwrap()
            .download_position_ticks = Some(6 * TICKS_PER_SECOND);
        manager.update_transcoding_jobs().await;
        assert_eq!(config.reads.load(Ordering::SeqCst), 0);
        due(&manager, &handle).await;
        manager.update_transcoding_jobs().await;
        assert_eq!(config.reads.load(Ordering::SeqCst), 1);
        *config.options.lock().unwrap() = EncodingOptions::default();
        due(&manager, &handle).await;
        manager.update_transcoding_jobs().await;
        *config.options.lock().unwrap() = options(60);
        due(&manager, &handle).await;
        manager.update_transcoding_jobs().await;
        config.failed.store(true, Ordering::SeqCst);
        due(&manager, &handle).await;
        manager.update_transcoding_jobs().await;
        assert_eq!(
            *child.events.lock().unwrap(),
            vec![b"p".to_vec(), b"u".to_vec(), b"p".to_vec(), b"u".to_vec()]
        );
    }

    /// A settings file the throttle cannot read is reported once at `warn`,
    /// then at `debug` while it stays broken. The throttle reads it on every
    /// due timer of every running job and carries on with the defaults, so an
    /// `error` per tick would flood the log (LOGGING.md §1).
    #[tokio::test]
    async fn an_unreadable_settings_file_is_warned_about_once_not_every_tick() {
        use crate::configuration::reader::tests::CapturedLogs;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("out.m3u8");
        let config = Arc::new(LiveOptions::new(options(60)));
        config.failed.store(true, Ordering::SeqCst);
        let manager = Arc::new(
            TranscodeManagerImpl::new(NoopSessionReporter)
                .with_pause_keys(Some(PauseKeys::Patched))
                .with_encoding_configuration(config.clone()),
        );
        let child = Arc::new(ChildState::default());
        let state = state(&path);
        let handle = manager
            .start_ffmpeg(
                &ControlledTranscoder(Arc::clone(&child)),
                StartFfMpegRequest {
                    program: "controlled",
                    state: &state,
                    output_path: &path,
                    arguments: Vec::new(),
                    log_dir: directory.path().join("logs"),
                    working_dir: None,
                    user_id: None,
                    live_stream: None,
                    enable_hardware_encoding: false,
                    env: Vec::new(),
                    hardware_acceleration_type: HardwareAccelerationType::none,
                },
            )
            .await
            .unwrap();

        let logs = CapturedLogs::default();
        let guard = logs.install();
        for _ in 0..3 {
            due(&manager, &handle).await;
            manager.update_transcoding_jobs().await;
        }
        drop(guard);

        assert_eq!(config.reads.load(Ordering::SeqCst), 3);
        assert!(
            logs.lines_at("ERROR").is_empty(),
            "{:#?}",
            logs.lines_at("ERROR")
        );
        let warnings = logs.lines_at("WARN");
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains("transcode throttle"), "{warnings:#?}");
        let repeats = logs
            .lines_at("DEBUG")
            .into_iter()
            .filter(|line| line.contains("cannot read the encoding configuration"))
            .count();
        assert_eq!(repeats, 2);
    }

    /// The throttle sizes a progressive output on the blocking pool, never
    /// inline on the runtime worker running the tick (found with gl-1804).
    #[test]
    fn the_output_size_is_read_on_the_blocking_pool() {
        use crate::transcoding::fs_wait::{needs_the_blocking_pool, one_blocking_thread};
        one_blocking_thread().block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let output = tmp.path().join("out.mkv");
            std::fs::write(&output, vec![0; 1000]).unwrap();
            let mut controller = ThrottleController {
                keys: None,
                timed: false,
                next_tick: Instant::now(),
                paused: false,
                stopped: false,
                last_progress: None,
                size_failure: None,
                panicked: false,
            };
            let size =
                needs_the_blocking_pool(controller.output_length(output.to_str().unwrap())).await;
            assert_eq!(size, Some(1000));
        });
    }

    /// A progressive output the throttle cannot size is reported once at
    /// `warn`, then at `debug` while it stays unreadable: the job carries on
    /// unthrottled, as upstream's does, so an `error` per due timer would flood
    /// the log (LOGGING.md §1). A successful read re-arms the warning.
    #[tokio::test]
    async fn an_unreadable_progressive_output_is_warned_about_once_not_every_tick() {
        use crate::configuration::reader::tests::CapturedLogs;
        async fn tick(
            manager: &TranscodeManagerImpl<NoopSessionReporter>,
            handle: &TranscodingJobHandle,
        ) {
            due(manager, handle).await;
            manager
                .update_transcoding_jobs_with_options(Some(&options(60)))
                .await;
        }
        let (_directory, manager, child, handle) = fixture(Some(PauseKeys::Patched)).await;
        // ffmpeg reports a position but no byte count and the client has
        // downloaded bytes, so the tick sizes the output file (the progressive
        // branch; the fixture's job type does not enter into it).
        *child.progress.lock().unwrap() = Some(FfmpegProgress {
            elapsed_ticks: Some(200 * TICKS_PER_SECOND),
            framerate: Some(25.0),
            bytes_transcoded: None,
            bit_rate: None,
        });
        progress(&manager, &handle).lock().unwrap().bytes_downloaded = 100;
        // The fixture's transcoder wrote the output; it disappears mid-job.
        std::fs::remove_file(&handle.path).unwrap();
        let warned = |logs: &CapturedLogs| {
            logs.lines_at("WARN")
                .into_iter()
                .filter(|line| line.contains("progressive transcode"))
                .count()
        };

        let logs = CapturedLogs::default();
        let guard = logs.install();
        for _ in 0..3 {
            tick(&manager, &handle).await;
        }
        assert!(
            logs.lines_at("ERROR").is_empty(),
            "{:#?}",
            logs.lines_at("ERROR")
        );
        assert_eq!(warned(&logs), 1, "{:#?}", logs.lines_at("WARN"));
        let repeats = logs
            .lines_at("DEBUG")
            .into_iter()
            .filter(|line| line.contains("progressive transcode"))
            .count();
        assert_eq!(repeats, 2);
        assert!(child.events.lock().unwrap().is_empty(), "no size, no pause");

        // 10000 bytes encoded against 100 downloaded is past the 60 s gap at
        // 200 s encoded, so a good read pauses the job; losing the file again
        // resumes it and warns again.
        std::fs::write(&handle.path, [0u8; 10_000]).unwrap();
        tick(&manager, &handle).await;
        std::fs::remove_file(&handle.path).unwrap();
        tick(&manager, &handle).await;
        drop(guard);
        assert_eq!(
            *child.events.lock().unwrap(),
            vec![b"p".to_vec(), b"u".to_vec()]
        );
        assert_eq!(
            warned(&logs),
            2,
            "a good read re-arms the warning: {:#?}",
            logs.lines_at("WARN")
        );
    }

    /// A job's step that panics ends that step only: the controls loop logs
    /// it with its `task` and pumps the job's progress at the next tick.
    #[tokio::test]
    async fn a_panicking_tick_is_logged_and_the_controls_loop_carries_on() {
        use crate::configuration::reader::tests::CapturedLogs;
        let (_directory, manager, child, handle) = fixture(None).await;
        encoded(&child, 200);
        child.panics.store(1, Ordering::SeqCst);
        tokio::time::pause();

        let logs = CapturedLogs::default();
        let guard = logs.install();
        let controls = tokio::spawn(TranscodeManagerImpl::run_transcode_controls(
            Arc::downgrade(&manager),
        ));
        for _ in 0..10 {
            if progress(&manager, &handle)
                .lock()
                .unwrap()
                .encoded
                .framerate
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        drop(guard);

        assert!(
            !controls.is_finished(),
            "the controls loop ended at its first panic"
        );
        controls.abort();
        assert_eq!(
            progress(&manager, &handle)
                .lock()
                .unwrap()
                .encoded
                .framerate,
            Some(25.0)
        );
        let errors: Vec<_> = logs
            .lines_at("ERROR")
            .into_iter()
            .filter(|line| line.contains("task=\"transcode_controls\""))
            .collect();
        assert!(
            errors.len() == 1 && errors[0].contains("reading ffmpeg progress failed"),
            "{errors:#?}"
        );
        // In the loop's own root span (LOGGING.md, rule 4).
        assert!(
            errors[0].contains(r#" transcode_controls{trigger="startup"}: "#),
            "{errors:#?}"
        );
    }

    /// gl-1412: a job whose step panics on every pass ends only its own step,
    /// so the job after it in the registry still gets its progress pumped. The
    /// panic is logged with the job, at `error` once and then at `debug`.
    #[tokio::test]
    async fn a_job_that_panics_every_pass_does_not_starve_the_jobs_after_it() {
        use crate::configuration::reader::tests::CapturedLogs;
        let (_broken_directory, manager, broken, broken_handle) = fixture(None).await;
        let (_directory, healthy, handle) = start_job(&manager, true).await;
        encoded(&broken, 200);
        encoded(&healthy, 200);
        broken.panics.store(usize::MAX, Ordering::SeqCst);
        tokio::time::pause();

        let logs = CapturedLogs::default();
        let guard = logs.install();
        let controls = tokio::spawn(TranscodeManagerImpl::run_transcode_controls(
            Arc::downgrade(&manager),
        ));
        // Three passes, each reaching the broken job first.
        tokio::time::sleep(Duration::from_millis(1600)).await;
        drop(guard);
        controls.abort();

        assert_eq!(
            progress(&manager, &handle)
                .lock()
                .unwrap()
                .encoded
                .framerate,
            Some(25.0),
            "the job after the broken one starved"
        );
        let broken_lines = |level| -> Vec<String> {
            logs.lines_at(level)
                .into_iter()
                .filter(|line| {
                    line.contains("task=\"transcode_controls\"")
                        && line.contains(&broken_handle.path)
                })
                .collect()
        };
        let errors = broken_lines("ERROR");
        assert!(
            errors.len() == 1
                && errors[0].contains("reading ffmpeg progress failed")
                && errors[0].contains("throttle-session"),
            "{errors:#?}"
        );
        assert_eq!(
            broken_lines("DEBUG").len(),
            2,
            "{:#?}",
            logs.lines_at("DEBUG")
        );
    }

    #[tokio::test]
    async fn client_ping_does_not_substitute_for_download_and_old_body_cannot_update_seek_replacement()
     {
        let (directory, manager, child, handle) = fixture(Some(PauseKeys::Patched)).await;
        encoded(&child, 200);
        manager
            .ping_transcoding_job("throttle-session", Some(true))
            .await
            .unwrap();
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert!(child.events.lock().unwrap().is_empty());
        let old_progress = progress(&manager, &handle);
        let observer = manager
            .segment_progress(&handle.path, 6 * TICKS_PER_SECOND, 0)
            .unwrap();
        assert_eq!(manager.jobs.lock().unwrap()[0].active_request_count, 1);
        manager.kill_and_remove(&handle, false, false).await;
        let state = state(Path::new(&handle.path));
        let replacement_child = Arc::new(ChildState::default());
        let replacement = manager
            .start_ffmpeg(
                &ControlledTranscoder(Arc::clone(&replacement_child)),
                StartFfMpegRequest {
                    program: "controlled",
                    state: &state,
                    output_path: Path::new(&handle.path),
                    arguments: Vec::new(),
                    log_dir: directory.path().join("logs"),
                    working_dir: None,
                    user_id: None,
                    live_stream: None,
                    enable_hardware_encoding: false,
                    env: Vec::new(),
                    hardware_acceleration_type: HardwareAccelerationType::none,
                },
            )
            .await
            .unwrap();
        let new_observer = manager
            .segment_progress(&replacement.path, 100 * TICKS_PER_SECOND, 0)
            .unwrap();
        observer.complete();
        drop(observer);
        assert_eq!(
            old_progress.lock().unwrap().download_position_ticks,
            Some(6 * TICKS_PER_SECOND)
        );
        assert_eq!(
            progress(&manager, &replacement)
                .lock()
                .unwrap()
                .download_position_ticks,
            None
        );
        assert_eq!(manager.jobs.lock().unwrap()[0].active_request_count, 1);
        drop(new_observer);
        assert_eq!(manager.jobs.lock().unwrap()[0].active_request_count, 0);
        assert_eq!(
            progress(&manager, &replacement)
                .lock()
                .unwrap()
                .download_position_ticks,
            Some(100 * TICKS_PER_SECOND)
        );
    }

    /// What the segment path reads to tell a job's first segments that rolling
    /// deletion removed from ones it has not written yet (gl-1520).
    #[tokio::test]
    async fn a_job_reports_whether_it_served_a_segment_from_an_index() {
        let (_directory, manager, _child, handle) = fixture(None).await;
        assert!(
            !manager.has_served_segment_from(&handle, 0),
            "nothing served"
        );
        drop(
            manager
                .segment_progress(&handle.path, 6 * TICKS_PER_SECOND, 3)
                .unwrap(),
        );
        assert!(manager.has_served_segment_from(&handle, 3));
        assert!(!manager.has_served_segment_from(&handle, 4));
        manager.kill_and_remove(&handle, false, false).await;
        assert!(!manager.has_served_segment_from(&handle, 0), "no job");
    }

    #[tokio::test]
    async fn repeated_and_out_of_order_completions_are_monotonic() {
        let (_directory, manager, _child, handle) = fixture(None).await;
        for (index, ending) in [(9, 62), (0, 3), (4, 30)] {
            let observer = manager
                .segment_progress(&handle.path, ending * TICKS_PER_SECOND, index)
                .unwrap();
            observer.complete();
            observer.complete();
        }
        assert_eq!(
            progress(&manager, &handle)
                .lock()
                .unwrap()
                .download_position_ticks,
            Some(62 * TICKS_PER_SECOND)
        );
        assert!(
            manager.stream_progress(handle.path.as_str()).is_none(),
            "an HLS job's files bind through segment_progress only"
        );
    }

    #[tokio::test]
    async fn missing_keyboard_support_and_exited_process_never_receive_pause() {
        for keys in [None, Some(PauseKeys::Patched)] {
            let (_directory, manager, child, handle) = fixture(keys).await;
            encoded(&child, 200);
            progress(&manager, &handle)
                .lock()
                .unwrap()
                .download_position_ticks = Some(6 * TICKS_PER_SECOND);
            if keys.is_some() {
                child.exited.store(true, Ordering::SeqCst);
            }
            due(&manager, &handle).await;
            manager
                .update_transcoding_jobs_with_options(Some(&options(60)))
                .await;
            assert!(child.events.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn progressive_reads_seek_offset_file_size_fallback_and_stat_failure_control_pause() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("out.m3u8");
        let manager = Arc::new(
            TranscodeManagerImpl::new(NoopSessionReporter)
                .with_pause_keys(Some(PauseKeys::Patched)),
        );
        let child = Arc::new(ChildState::default());
        let mut state = state(&path);
        state.transcoding_type = TranscodingJobType::Progressive;
        state.base_request.start_time_ticks = Some(60 * TICKS_PER_SECOND);
        let handle = manager
            .start_ffmpeg(
                &ControlledTranscoder(Arc::clone(&child)),
                StartFfMpegRequest {
                    program: "controlled",
                    state: &state,
                    output_path: &path,
                    arguments: Vec::new(),
                    log_dir: directory.path().join("logs"),
                    working_dir: None,
                    user_id: None,
                    live_stream: None,
                    enable_hardware_encoding: false,
                    env: Vec::new(),
                    hardware_acceleration_type: HardwareAccelerationType::none,
                },
            )
            .await
            .unwrap();
        encoded(&child, 200);
        let observer = manager.stream_progress(handle.path.as_str()).unwrap();
        assert!(observer.is_progressive());
        observer.add_bytes(730);
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert_eq!(
            progress(&manager, &handle)
                .lock()
                .unwrap()
                .encoded
                .position_ticks,
            Some(260 * TICKS_PER_SECOND)
        );
        assert_eq!(
            *child.events.lock().unwrap(),
            vec![b"p".to_vec()],
            "actual byte reads and the seek-adjusted position cross the source estimate"
        );
        *child.progress.lock().unwrap() = Some(FfmpegProgress {
            elapsed_ticks: Some(200 * TICKS_PER_SECOND),
            framerate: Some(25.0),
            bytes_transcoded: None,
            bit_rate: None,
        });
        std::fs::write(&path, vec![0; 1000]).unwrap();
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert_eq!(
            child.events.lock().unwrap().len(),
            1,
            "file size replaces missing encoded byte statistics"
        );
        std::fs::remove_file(&path).unwrap();
        due(&manager, &handle).await;
        manager
            .update_transcoding_jobs_with_options(Some(&options(60)))
            .await;
        assert_eq!(
            *child.events.lock().unwrap(),
            vec![b"p".to_vec(), b"u".to_vec()],
            "failed file metadata must not leave a producer paused"
        );
        drop(observer);
        assert_eq!(manager.jobs.lock().unwrap()[0].active_request_count, 0);
    }
}

/// Tests for the partial-file deletion that ends `KillTranscodingJob`: one
/// [`FileCleaner`] attempt and `DeletePartialStreamFiles`' waits and retries.
#[cfg(test)]
mod partial_files_tests {
    use std::io::ErrorKind;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use ferrofin_traits::media_encoding::{TranscodingJobHandle, TranscodingJobType};

    use super::{
        FileCleaner, FsFileCleaner, PARTIAL_FILES_FIRST_DELAY, PARTIAL_FILES_RETRY_DELAY,
        PartialFilesError, delete_partial_stream_files,
    };
    use crate::configuration::reader::tests::CapturedLogs;

    /// Fails its first `failures` attempts with an error of `kind`, from the
    /// listing or from the files, and counts every attempt.
    struct FailingCleaner {
        failures: usize,
        listing: bool,
        kind: ErrorKind,
        attempts: Mutex<usize>,
    }

    impl FileCleaner for FailingCleaner {
        fn delete_partial_stream_files(
            &self,
            _output_dir: &Path,
            _playlist_stem: &str,
        ) -> Result<(), PartialFilesError> {
            let mut attempts = self.attempts.lock().unwrap();
            *attempts += 1;
            if *attempts > self.failures {
                return Ok(());
            }
            let error = std::io::Error::from(self.kind);
            Err(if self.listing {
                PartialFilesError::Listing(error)
            } else {
                PartialFilesError::Files {
                    failed: 3,
                    path: "/t/out0.ts".into(),
                    first: error,
                }
            })
        }
    }

    /// `DeletePartialStreamFiles` logs each attempt, waits 1500 ms before the
    /// first and 500 ms before each retry, and makes at most ten. Only an
    /// `IOException` is retried: deleting the progressive output or listing the
    /// HLS directory, not an HLS file (an `AggregateException`) and not access
    /// denied (an `UnauthorizedAccessException`). A progressive job lists no
    /// directory upstream: one that is gone holds no output. A failure that
    /// will be retried is a warning, and only the last one an error.
    #[rstest::rstest]
    #[case::progressive_output_kept(
        TranscodingJobType::Progressive,
        false,
        ErrorKind::ResourceBusy,
        usize::MAX,
        10,
        9,
        1
    )]
    #[case::hls_files_kept(
        TranscodingJobType::Hls,
        false,
        ErrorKind::ResourceBusy,
        usize::MAX,
        1,
        0,
        1
    )]
    #[case::hls_directory_unlisted(
        TranscodingJobType::Hls,
        true,
        ErrorKind::NotFound,
        usize::MAX,
        10,
        9,
        1
    )]
    #[case::progressive_directory_gone(
        TranscodingJobType::Progressive,
        true,
        ErrorKind::NotFound,
        usize::MAX,
        1,
        0,
        0
    )]
    #[case::progressive_directory_unlisted(
        TranscodingJobType::Progressive,
        true,
        ErrorKind::ResourceBusy,
        usize::MAX,
        1,
        0,
        1
    )]
    #[case::access_denied(
        TranscodingJobType::Progressive,
        false,
        ErrorKind::PermissionDenied,
        usize::MAX,
        1,
        0,
        1
    )]
    #[case::a_failure_that_clears(
        TranscodingJobType::Progressive,
        false,
        ErrorKind::ResourceBusy,
        2,
        3,
        2,
        0
    )]
    #[case::deleted_at_once(TranscodingJobType::Hls, false, ErrorKind::ResourceBusy, 0, 1, 0, 0)]
    #[tokio::test(start_paused = true)]
    async fn the_deletion_waits_and_retries_as_delete_partial_stream_files_does(
        #[case] job_type: TranscodingJobType,
        #[case] listing: bool,
        #[case] kind: ErrorKind,
        #[case] failures: usize,
        #[case] attempts: usize,
        #[case] warnings: usize,
        #[case] errors: usize,
    ) {
        let cleaner = Arc::new(FailingCleaner {
            failures,
            listing,
            kind,
            attempts: Mutex::new(0),
        });
        let handle = TranscodingJobHandle {
            play_session_id: Some("s1".to_owned()),
            path: "/t/out.m3u8".to_owned(),
            job_type,
            device_id: Some("dev1".to_owned()),
            live_stream_id: None,
            media_source: None,
            user_id: None,
        };

        let logs = CapturedLogs::default();
        let guard = logs.install();
        let started = tokio::time::Instant::now();
        delete_partial_stream_files(
            Arc::clone(&cleaner),
            std::sync::Weak::new(),
            handle,
            "/t".into(),
            "out".to_owned(),
        )
        .await;
        drop(guard);

        assert_eq!(*cleaner.attempts.lock().unwrap(), attempts);
        let retries = u32::try_from(attempts - 1).unwrap();
        assert_eq!(
            started.elapsed(),
            PARTIAL_FILES_FIRST_DELAY + PARTIAL_FILES_RETRY_DELAY * retries
        );
        let deleting = logs.lines_at("INFO");
        assert!(
            deleting.len() == attempts
                && deleting
                    .iter()
                    .all(|line| line.contains("deleting partial stream file(s)")
                        && line.contains("/t/out.m3u8")),
            "{deleting:#?}"
        );
        let warned = logs.lines_at("WARN");
        assert_eq!(warned.len(), warnings, "{warned:#?}");
        let failed = logs.lines_at("ERROR");
        assert!(
            failed.len() == errors
                && failed
                    .iter()
                    .all(|line| line.contains("play_session_id=\"s1\"")),
            "{failed:#?}"
        );
    }

    /// A job that takes the killed job's output while a retry waits ends the
    /// deletion before that retry, whatever the path's ASCII case; a job on
    /// another path does not (gl-1876).
    #[rstest::rstest]
    #[case::same_path("/t/out.mkv", 1, 1)]
    #[case::same_path_in_another_case("/T/OUT.mkv", 1, 1)]
    #[case::another_path("/t/other.mkv", 2, 0)]
    #[tokio::test(start_paused = true)]
    async fn a_job_taking_the_output_during_a_retry_ends_the_deletion(
        #[case] taken: &str,
        #[case] attempts: usize,
        #[case] skipped: usize,
    ) {
        /// Fails its first attempt, retryably, after registering a job on
        /// `taken`: the same stream asked for again.
        struct TakingCleaner {
            manager: Arc<super::TranscodeManagerImpl<super::NoopSessionReporter>>,
            taken: TranscodingJobHandle,
            attempts: Mutex<usize>,
        }

        impl FileCleaner for TakingCleaner {
            fn delete_partial_stream_files(
                &self,
                _output_dir: &Path,
                _playlist_stem: &str,
            ) -> Result<(), PartialFilesError> {
                let mut attempts = self.attempts.lock().unwrap();
                *attempts += 1;
                if *attempts > 1 {
                    return Ok(());
                }
                self.manager.register_job(self.taken.clone());
                Err(PartialFilesError::Files {
                    failed: 1,
                    path: "/t/out.mkv".into(),
                    first: ErrorKind::ResourceBusy.into(),
                })
            }
        }

        let handle = |path: &str| TranscodingJobHandle {
            play_session_id: Some("s1".to_owned()),
            path: path.to_owned(),
            job_type: TranscodingJobType::Progressive,
            device_id: Some("dev1".to_owned()),
            live_stream_id: None,
            media_source: None,
            user_id: None,
        };
        let manager = Arc::new(super::TranscodeManagerImpl::new(super::NoopSessionReporter));
        let cleaner = Arc::new(TakingCleaner {
            manager: Arc::clone(&manager),
            taken: handle(taken),
            attempts: Mutex::new(0),
        });

        let logs = CapturedLogs::default();
        let guard = logs.install();
        delete_partial_stream_files(
            Arc::clone(&cleaner),
            Arc::downgrade(&manager.jobs),
            handle("/t/out.mkv"),
            "/t".into(),
            "out".to_owned(),
        )
        .await;
        drop(guard);

        assert_eq!(*cleaner.attempts.lock().unwrap(), attempts);
        let left = logs
            .lines_at("INFO")
            .into_iter()
            .filter(|line| line.contains("a new transcode job took the output"))
            .count();
        assert_eq!(left, skipped);
    }

    /// One attempt deletes every file whose name holds the stem, in any case,
    /// and nothing else: `GetFilePaths` lists files, not directories.
    #[test]
    fn an_attempt_deletes_the_jobs_files_only() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["out.m3u8", "out0.ts", "OUT1.ts", "other.ts"] {
            std::fs::write(tmp.path().join(name), b"").unwrap();
        }
        std::fs::create_dir(tmp.path().join("out.d")).unwrap();

        FsFileCleaner
            .delete_partial_stream_files(tmp.path(), "out")
            .expect("deleted");

        let mut left: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["other.ts", "out.d"]);
    }

    /// A file that cannot be deleted does not end the attempt: every matching
    /// file is tried, and the attempt reports how many are left and the first
    /// error. Skipped as root, which a read-only directory does not stop.
    #[cfg(unix)]
    #[test]
    fn an_attempt_goes_on_past_a_file_it_cannot_delete() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        for name in ["out0.ts", "out1.ts", "other.ts"] {
            std::fs::write(tmp.path().join(name), b"").unwrap();
        }
        let mode = |mode| {
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o555);
        if std::fs::write(tmp.path().join("probe"), b"").is_ok() {
            mode(0o755);
            return;
        }

        let error = FsFileCleaner
            .delete_partial_stream_files(tmp.path(), "out")
            .unwrap_err();
        mode(0o755);

        assert!(
            matches!(&error, PartialFilesError::Files { failed: 2, first, .. }
                if first.kind() == ErrorKind::PermissionDenied),
            "{error:?}"
        );
    }

    /// A directory that cannot be listed fails the attempt, so it is retried,
    /// rather than ending the deletion with nothing said.
    #[test]
    fn an_unlisted_directory_fails_the_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let error = FsFileCleaner
            .delete_partial_stream_files(&tmp.path().join("gone"), "out")
            .unwrap_err();
        assert!(
            matches!(&error, PartialFilesError::Listing(io) if io.kind() == ErrorKind::NotFound),
            "{error:?}"
        );
    }
}
