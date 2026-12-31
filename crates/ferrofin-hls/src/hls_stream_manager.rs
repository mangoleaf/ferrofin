//! [`HlsStreamManagerImpl`] — the concrete [`HlsStreamManager`] that ties the
//! transcode runtime (`ferrofin-mediaencoding`) to the HLS playlist generator
//! (`ferrofin-hls`).
//!
//! This is the composition point the Wave-8 server injects into `ferrofin-api`'s
//! `AppState`. It lives in `ferrofin-hls` because that crate is the only one that
//! depends on **both** the [`TranscodeManagerImpl`] (`start_ffmpeg` /
//! `wait_for_segment`, from `ferrofin-mediaencoding`) **and** the
//! [`DynamicHlsPlaylistGenerator`] (its own) — so the wiring belongs here, not in
//! either dependency (`RULES_CODE_REUSE`: the join lives above both).
//!
//! ## What lives here
//!
//! The **orchestration**, unit-tested here against a fake
//! [`SegmentTranscoder`] and a fake [`StreamStatePlanner`]:
//!
//! - playlist generation → [`DynamicHlsPlaylistGenerator::create_main_playlist`];
//! - segment start/reuse → [`TranscodeManagerImpl::start_ffmpeg`] +
//!   [`TranscodeManagerImpl::wait_for_segment`], with the segment file resolved
//!   from the cache dir;
//! - the legacy transcode-folder file resolution +
//!   `HlsSegmentController.ValidateTranscodePath` path-traversal guard;
//! - stop-encoding → `TranscodeManagerImpl::stop_transcoding_jobs` (the
//!   playback-stop reports' awaited form → `TranscodeManager::kill_transcoding_jobs`).
//!
//! Turning the raw [`HlsStreamRequest`] into a concrete transcode plan
//! (media-source resolution, `StreamState`, and the ffmpeg command line) —
//! Jellyfin's `StreamingHelpers.GetStreamingState` +
//! `EncodingHelper.GetCommandLineArguments` — sits behind the
//! [`StreamStatePlanner`] seam, so everything above it stays testable. The
//! server supplies the real planner, over `ferrofin-core`'s media-source
//! manager and the ported
//! [`EncodingHelper`](ferrofin_mediaencoding::EncodingHelper) arg builder.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_mediaencoding::encoding_helper::helper::{
    is_mp4_segment_container, segment_file_extension,
};
use ferrofin_mediaencoding::keyed_locks::KeyedLocks;
use ferrofin_mediaencoding::transcoding::manager::StartFfMpegRequest;
use ferrofin_mediaencoding::transcoding::metrics::{self, RejectReason};
use ferrofin_mediaencoding::transcoding::ownership::TranscodeGeneration;
use ferrofin_mediaencoding::transcoding::segment_transcoder::SegmentTranscoder;
use ferrofin_mediaencoding::transcoding::{
    FsFileCleaner, HeldLiveStream, SessionReporter, StartFfmpegError, WAIT_FOR_FILE_TIMEOUT_MS,
};
use ferrofin_mediaencoding::{EncodingJobInfo, TranscodeDisplayNames, TranscodeManagerImpl};
use ferrofin_model::configuration::EncodingOptions;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::media_encoding::{
    HlsStreamManager, HlsStreamRequest, ServedFile, TranscodeAssignmentRequest,
    TranscodingJobHandle, TranscodingJobType,
};
use ferrofin_traits::system::ServerApplicationPaths;
use ferrofin_traits::trickplay::TrickplayManager;
use ferrofin_util::string_extensions::ordinal_ignore_case_key;

use crate::create_main_playlist_request::CreateMainPlaylistRequest;
use crate::dynamic_hls_playlist_generator::{
    DynamicHlsPlaylistGenerator, EncodingOptionsProvider, segment_start_ticks,
};
use crate::master_playlist::{MasterPlaylistContext, TrickplayResolution, build_master_playlist};

/// A concrete transcode plan for one request: everything the runtime needs that
/// [`HlsStreamRequest`] alone does not carry.
///
/// Port of the useful output of `StreamingHelpers.GetStreamingState` +
/// `EncodingHelper.GetCommandLineArguments` — the fields the ported HLS
/// orchestration consumes. Built by a [`StreamStatePlanner`]; the `state` is
/// handed to [`TranscodeManagerImpl::start_ffmpeg`] once named by
/// [`StreamStatePlanner::display_names`].
pub struct TranscodePlan {
    /// The fully-populated job state (media path, run-time ticks, segment
    /// container, output path, session/device ids) for `start_ffmpeg`.
    pub state: EncodingJobInfo,
    /// The `.m3u8` output/playlist path ffmpeg writes (`OutputFilePath` with the
    /// extension changed to `.m3u8`).
    pub playlist_path: PathBuf,
    /// The fully-built ffmpeg command-line arguments.
    pub arguments: Vec<String>,
    /// Environment variables the ffmpeg child needs, from the hardware input
    /// arguments. Empty unless the selected accelerator configures itself that
    /// way (VAAPI's driver selection is the one that does).
    pub ffmpeg_env: Vec<(String, String)>,
    /// The absolute source media path (for the playlist generator's
    /// `CreateMainPlaylistRequest.file_path`).
    pub media_path: String,
    /// The total runtime in ticks (for the playlist generator).
    pub run_time_ticks: i64,
    /// The desired segment length in milliseconds (for the playlist generator).
    pub segment_length_ms: i32,
    /// Whether the output video codec is a stream-copy (`IsCopyCodec`) — controls
    /// the playlist generator's `is_remuxing_video` flag.
    pub is_remuxing_video: bool,
    /// The resolved segment container (e.g. `"ts"`).
    pub segment_container: String,
    /// A snapshot of the server's encoding options at plan time — the master
    /// playlist reads `AllowHevcEncoding`/`AllowAv1Encoding` for its SDR
    /// compatibility variants (`GetMasterPlaylistInternal`'s
    /// `_serverConfigurationManager.GetEncodingOptions()`).
    pub encoding_options: EncodingOptions,
    /// The minimum segment count a live (`live.m3u8`) request waits for before
    /// serving the playlist ffmpeg wrote. Port of `StreamState.MinSegments`:
    /// the request's `MinSegments`, else 2 for segments of ten seconds or
    /// longer, else 3.
    pub min_segments: i32,
    /// Whether the transcode strips a copied video's Dolby Vision metadata
    /// (`EncodingHelper.IsDoviRemoved`), so the master playlist does not
    /// advertise it. Evaluated by the planner, which has the ffmpeg build's
    /// capabilities.
    pub is_dovi_removed: bool,
    /// Whether the transcode strips a copied video's HDR10+ metadata
    /// (`EncodingHelper.IsHdr10PlusRemoved`); see [`Self::is_dovi_removed`].
    pub is_hdr10_plus_removed: bool,
}

/// Which playlist shape the transcode's HLS muxer writes — the
/// `isEventPlaylist` flag of `DynamicHlsController.GetCommandLineArguments`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistKind {
    /// `-hls_playlist_type vod`: the segment routes' on-demand job
    /// (`GetDynamicSegment`), whose playlist Ferrofin generates itself.
    Vod,
    /// A single growing output file for the video/audio stream controllers.
    Progressive,
    /// `-hls_playlist_type event` + `-hls_base_url "hls/{stem}/"` (+ the
    /// `superfast` preset and `-flags -global_header` for mpegts): the
    /// `live.m3u8` job (`GetLiveHlsStream`), whose playlist ffmpeg writes and
    /// the server serves verbatim.
    Event,
}

/// Resolves an [`HlsStreamRequest`] into a concrete [`TranscodePlan`].
///
/// The seam over Jellyfin's `GetStreamingState` + `GetCommandLineArguments`
/// (see the module docs). Real implementations resolve the media source via
/// `ferrofin-core` and build args via the ported
/// [`EncodingHelper`](ferrofin_mediaencoding::EncodingHelper); unit tests supply a
/// deterministic fake so the orchestration around it is fully covered.
#[async_trait]
pub trait StreamStatePlanner: Send + Sync {
    /// Builds the transcode plan for `request`. `is_audio` selects the audio
    /// stream shape; `segment_id` is the first segment ffmpeg should emit (the
    /// `StartTimeTicks` seek target for a mid-stream segment request), or `None`
    /// for a playlist request that only needs the media path + runtime;
    /// `kind` selects the VOD or event muxer arguments.
    async fn plan(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
        segment_id: Option<i32>,
        kind: PlaylistKind,
    ) -> Result<TranscodePlan, ServiceError>;

    /// The `playlist_path` and `segment_container` that [`plan`](Self::plan)
    /// returns for `request` with this `is_audio` and a `Vod` or `Event` kind,
    /// from the request alone: no media-source resolution, no arguments. The
    /// segment and live-playlist routes look for a file ffmpeg already wrote
    /// with these, and plan only when a transcode may have to start.
    ///
    /// # Errors
    /// The transcode directory cannot be prepared.
    async fn hls_output(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<(PathBuf, String), ServiceError>;

    /// Opens the live stream `open_token` names, for a start whose source
    /// requires it, and returns the hold on it
    /// (`TranscodeManager.AcquireResources`' `OpenLiveStream`). A caller
    /// cancelled meanwhile leaves nothing open.
    ///
    /// # Errors
    /// The tuner does not open it: at its stream limit, or unreachable.
    async fn open_live_stream(
        &self,
        open_token: Option<&str>,
    ) -> Result<HeldLiveStream, ServiceError>;

    /// The item, series and library names the transcode logs show for
    /// `item_id`. Asked only when a transcode actually starts, never by
    /// [`plan`](Self::plan): every segment request that starts a transcode plans, and resolving the
    /// names reads the item from the database. Best-effort; the default is
    /// empty.
    async fn display_names(&self, _item_id: uuid::Uuid) -> TranscodeDisplayNames {
        TranscodeDisplayNames::default()
    }
}

/// How long [`HlsStreamManagerImpl::wait_for_minimum_segment_count`] pauses
/// between re-reads of the playlist once the next segment file has landed —
/// ffmpeg rewrites the `.m3u8` just after the segment, so the first re-read
/// can still miss it. Port of `HlsHelpers.WaitForMinimumSegmentCount`'s
/// `Task.Delay(100)`.
const MIN_SEGMENT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// How long [`HlsStreamManagerImpl::wait_for_minimum_segment_count`] waits in
/// total before serving whatever the playlist holds.
///
/// Upstream's loop has no wall clock — it ends only when the job's
/// `CancellationToken` fires. A live ffmpeg that stalls without exiting (a hung
/// network read) would otherwise hold the request open forever, so the wait is
/// bounded by the same budget `TranscodeManagerImpl::start_ffmpeg` gives the
/// first output file ([`WAIT_FOR_FILE_TIMEOUT_MS`]).
const MIN_SEGMENT_WAIT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(WAIT_FOR_FILE_TIMEOUT_MS);

/// Aborts a background assignment-lease renewal task when dropped, including
/// on a cancelled worker future or panic.
struct RenewalGuard(tokio::task::JoinHandle<()>);

impl RenewalGuard {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(handle)
    }
}

impl Drop for RenewalGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The MIME type for an HLS playlist, matching Jellyfin's
/// `MimeTypes.GetMimeType("playlist.m3u8")`.
const HLS_PLAYLIST_MIME: &str = "application/vnd.apple.mpegurl";

/// How many segments ahead of a running transcode's on-disk progress a request
/// may be before it is treated as a *seek* (evict the job and restart from the
/// requested segment) rather than a *read-ahead* (wait for the running job to
/// reach it). Small so a real timeline jump restarts promptly; non-zero so
/// normal read-ahead does not thrash the encoder with kill/restart churn.
///
/// ponytail: tuning knob — a candidate server setting if scrub/read-ahead
/// behaviour needs tuning per deployment.
const SEGMENT_WAIT_GAP: i32 = 2;

/// How many consecutive (re)started transcodes may die without producing their
/// requested segment before segment requests for that playlist fail fast
/// instead of spawning yet another ffmpeg.
///
/// A source that keeps killing ffmpeg (a flaky NFS mount serving truncated
/// reads, a file shorter than its metadata claims) otherwise turns every
/// client segment request into a fresh spawn: observed in production as a
/// kill/restart storm at ~2.4 ffmpeg spawns per second while the client
/// skip-walked the playlist. Three strikes tolerates a transient blip without
/// letting the storm run.
///
/// ponytail: tuning knob — candidate server setting alongside the cooldown.
const RESTART_FAILURE_LIMIT: u32 = 3;

/// How long segment requests for a playlist fail fast after
/// [`RESTART_FAILURE_LIMIT`] consecutive dead transcodes, before one new
/// attempt is allowed through (half-open). Long enough to stop a per-request
/// spawn storm; short enough that playback recovers on its own once the
/// storage heals.
///
/// ponytail: tuning knob — candidate server setting alongside the limit.
const RESTART_FAILURE_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(10);

/// The concrete [`HlsStreamManager`]: playlist generation + segment transcode
/// orchestration + legacy file resolution, over the injected runtime.
///
/// Generic over the [`StreamStatePlanner`] (the request→plan seam), the
/// [`SegmentTranscoder`] (the ffmpeg spawn seam), the [`EncodingOptionsProvider`]
/// (the generator's config accessor), and the [`SessionReporter`] (job teardown).
pub struct HlsStreamManagerImpl<P, T, C, S>
where
    P: StreamStatePlanner,
    T: SegmentTranscoder,
    C: EncodingOptionsProvider,
    S: SessionReporter + 'static,
{
    planner: P,
    transcoder: T,
    manager: Arc<TranscodeManagerImpl<S, FsFileCleaner>>,
    generator: Arc<DynamicHlsPlaylistGenerator<C>>,
    paths: Arc<dyn ServerApplicationPaths>,
    /// The ffmpeg binary every transcode spawns — the same one the startup
    /// probe validated and whose capabilities the planner's arguments assume
    /// (`IMediaEncoder.EncoderPath`). A bare `ffmpeg` here would resolve
    /// through `PATH` to whatever the distro ships, which once meant planning
    /// `-c:a libfdk_aac` against jellyfin-ffmpeg and running it on a Debian
    /// build without it.
    ffmpeg_path: String,
    /// Per-playlist async locks serialising the "find/evict/start job" critical
    /// section of [`Self::resolve_dynamic_segment`]. Without it two concurrent
    /// seek requests for the same output could each spawn an ffmpeg writing the
    /// same `{stem}{n}.ts` files — a torn, corrupt segment. Port of Jellyfin's
    /// per-playlist `TranscodingLock`.
    /// Keyed by the playlist's output path, which carries a per-play-session
    /// id, so the key space grows with every playback — hence [`KeyedLocks`],
    /// which forgets a key once nobody holds it.
    segment_locks: Arc<KeyedLocks>,
    /// Per-playlist count of consecutive transcode (re)starts that died without
    /// producing their requested segment, plus the last failure time — the
    /// restart circuit breaker's state. Cleared the moment a started job
    /// delivers a segment.
    ///
    /// Keyed by the same per-session playlist path, so a record whose cooldown
    /// has long expired can never influence a decision again and is swept on the
    /// next write — otherwise every playback that ever failed would be
    /// remembered for the life of the process.
    restart_failures:
        Arc<std::sync::Mutex<std::collections::HashMap<String, (u32, std::time::Instant)>>>,
    /// The trickplay store the master playlist lists image playlists from
    /// (`DynamicHlsHelper`'s `ITrickplayManager.GetTrickplayResolutions`).
    /// `None` (the default, and every pre-seam test constructor) lists none.
    trickplay: Option<Arc<dyn TrickplayManager>>,
    /// Set by [`HlsStreamManager::begin_draining`]: no new transcode starts
    /// while the HA drain finishes (HA-11). Segments already produced are still
    /// served, and a running job still answers its waits.
    draining: std::sync::atomic::AtomicBool,
}

impl<P, T, C, S> HlsStreamManagerImpl<P, T, C, S>
where
    P: StreamStatePlanner,
    T: SegmentTranscoder,
    C: EncodingOptionsProvider,
    S: SessionReporter + 'static,
{
    /// The server's log directory — where every ffmpeg stderr log goes.
    ///
    /// Upstream writes them into `ApplicationPaths.LogDirectoryPath`
    /// ("FFmpeg writes debug/error info to stderr. This is useful when
    /// debugging so let's put it in the log directory",
    /// `TranscodeManager.StartFfMpeg`), which is the directory
    /// `GET /System/Logs` lists and `GET /System/Logs/Log` serves. Writing them
    /// beside the playlist instead kept them out of the dashboard entirely.
    fn log_dir(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(self.paths.log_directory_path())
    }

    /// `state` named for the transcode logs, for a job about to start.
    async fn labelled(&self, state: &EncodingJobInfo, item_id: uuid::Uuid) -> EncodingJobInfo {
        let mut state = state.clone();
        state.display = self.planner.display_names(item_id).await;
        state
    }

    /// The allowlist mailbox body for a start that placement may assign to
    /// another pod (design section 6.5). `None` on SQLite (no shared
    /// ownership) or when serialisation fails.
    fn assignment_mailbox(
        &self,
        request: &HlsStreamRequest,
        kind: &str,
        is_audio: bool,
        segment_id: Option<i32>,
    ) -> Option<String> {
        if !self.manager.has_transcode_ownership() {
            return None;
        }
        let mailbox = TranscodeAssignmentRequest::new(request, kind, is_audio, segment_id);
        match mailbox.to_json() {
            Ok(json) => Some(json),
            Err(error) => {
                tracing::warn!(%error, "could not serialise a transcode assignment mailbox");
                None
            }
        }
    }

    /// Starts one job from a remote-assignment mailbox row this pod owns,
    /// re-planning the stored projection and adopting the assigned fence.
    #[allow(clippy::too_many_lines)] // one ordered mailbox claim/renew/plan/start path
    async fn process_assignment(
        &self,
        job: &ferrofin_mediaencoding::transcoding::ownership::TranscodeJob,
    ) -> bool {
        let Some(json) = job.request_json.as_deref() else {
            return false;
        };
        let assignment = match TranscodeAssignmentRequest::from_json(json) {
            Ok(assignment) => assignment,
            Err(error) => {
                tracing::warn!(
                    output_id = %job.output_id,
                    %error,
                    "remote transcode assignment has an unreadable mailbox"
                );
                self.manager
                    .fail_remote_assignment(&job.output_id, job.fencing_token, &error)
                    .await;
                return false;
            }
        };
        if self.refuse_if_draining().is_err() {
            tracing::debug!(
                output_id = %job.output_id,
                "draining pod leaves a remote transcode assignment for another pod"
            );
            return false;
        }
        let kind = match assignment.kind.as_str() {
            "vod" => PlaylistKind::Vod,
            "event" => PlaylistKind::Event,
            "progressive" => PlaylistKind::Progressive,
            other => {
                let error = format!("unknown transcode assignment kind {other}");
                tracing::warn!(output_id = %job.output_id, %error, "bad remote assignment");
                self.manager
                    .fail_remote_assignment(&job.output_id, job.fencing_token, &error)
                    .await;
                return false;
            }
        };
        let is_audio = assignment.is_audio;
        let segment_id = assignment.segment_id;
        let takeover_since_ms = assignment.takeover_since_ms;
        let request = assignment.into_request();
        // Keep an unclaimed assignment lease alive while planning/resource
        // opening may exceed its 10 s TTL. The renewal only matches the pending
        // mailbox (`RequestJson IS NOT NULL`, no process) and is bounded by the
        // requester's response deadline; a Drop guard aborts it on cancellation
        // and a Weak manager keeps it from outliving this manager (R1).
        let renew = RenewalGuard::new(tokio::spawn({
            let manager = std::sync::Arc::downgrade(&self.manager);
            let output_id = job.output_id.clone();
            let fence = job.fencing_token;
            let bound = std::time::Duration::from_millis(
                ferrofin_mediaencoding::transcoding::manager::ASSIGNMENT_RESPONSE_TIMEOUT_MS,
            );
            async move {
                let started = tokio::time::Instant::now();
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    if started.elapsed() >= bound {
                        return;
                    }
                    let Some(manager) = manager.upgrade() else {
                        return;
                    };
                    if !manager.renew_remote_assignment(&output_id, fence).await {
                        return;
                    }
                }
            }
        }));
        let started = Box::pin(async {
            let (plan, held) = self
                .plan_with_hold(&request, is_audio, segment_id, kind)
                .await?;
            let (plan, held) = self
                .acquire_resources(plan, held, &request, is_audio, segment_id, kind)
                .await?;
            let state = self.labelled(&plan.state, request.item_id).await;
            let start = StartFfMpegRequest {
                program: &self.ffmpeg_path,
                state: &state,
                output_path: &plan.playlist_path,
                arguments: plan.arguments.clone(),
                log_dir: self.log_dir(),
                working_dir: None,
                env: plan.ffmpeg_env.clone(),
                hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
                enable_hardware_encoding: plan.encoding_options.enable_hardware_encoding,
                user_id: request.user_id,
                live_stream: held,
            };
            self.manager
                .start_assigned_ffmpeg(
                    &self.transcoder,
                    start,
                    job.fencing_token,
                    takeover_since_ms,
                )
                .await
                .map_err(ServiceError::from)
        })
        .await;
        drop(renew);
        match started {
            Ok(_) => {
                tracing::info!(
                    output_id = %job.output_id,
                    fence = job.fencing_token,
                    "started a remotely assigned transcode"
                );
                self.manager.publish_segments_now().await;
                true
            }
            Err(error) => {
                tracing::warn!(
                    output_id = %job.output_id,
                    %error,
                    "remotely assigned transcode could not start"
                );
                self.manager
                    .fail_remote_assignment(&job.output_id, job.fencing_token, &error.to_string())
                    .await;
                false
            }
        }
    }

    /// One worker pass over this pod's unclaimed remote assignments.
    pub async fn process_pending_assignments_once(&self) -> usize {
        let pending = self.manager.pending_remote_assignments().await;
        let mut started = 0;
        for job in &pending {
            if Box::pin(self.process_assignment(job)).await {
                started += 1;
            }
        }
        started
    }

    /// Progressive transcode implementation shared by the whole and Range
    /// entry points. A Range offset on a successor generation re-plans with
    /// the corresponding `start_time_ticks` so ffmpeg starts at that offset
    /// (design section 8.6); an existing live file serves the requested bytes
    /// directly.
    #[allow(clippy::too_many_lines)] // one ordered progressive resolve/start/range path
    async fn transcode_stream_inner(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
        range_start: Option<u64>,
    ) -> Result<ServedFile, ServiceError> {
        let range_start = range_start.filter(|start| *start > 0);
        let (initial_plan, initial_held) = self
            .plan_with_hold(request, is_audio, None, PlaylistKind::Progressive)
            .await?;
        let output = initial_plan.state.output_file_path.clone();
        let canonical = Path::new(&output);
        self.manager.touch_cluster_activity(canonical).await;
        let ext = canonical
            .extension()
            .map_or_default(|ext| format!(".{}", ext.to_string_lossy()));
        let owned = self.manager.has_transcode_ownership();
        // Source GetTranscodedFile answers HEAD before starting ffmpeg.
        if request.is_head_request {
            let status = self.generation_status(canonical).await;
            let served_path = if owned {
                status.as_ref().map_or_else(
                    || canonical.to_path_buf(),
                    |(generation, _)| PathBuf::from(&generation.playlist_path),
                )
            } else {
                canonical.to_path_buf()
            };
            let mut file = served(&served_path, &ext);
            let has_file = tokio::fs::try_exists(&served_path).await.unwrap_or(false);
            if let Some(start) = range_start
                && has_file
                && (!owned || status.is_some())
            {
                let length = tokio::fs::metadata(&served_path)
                    .await
                    .map_or(0, |meta| meta.len());
                file.progressive_range = Some(ferrofin_traits::media_encoding::ProgressiveRange {
                    start,
                    file_offset: start.min(length),
                });
            }
            return Ok(file);
        }
        let lock = self.playlist_lock(&output);
        let _guard = lock.lock().await;
        // Read the output through the current generation (design 8.6): a
        // takeover fences a new generation directory, so a zombie writer on an
        // old generation can never be served from the canonical path. With
        // shared ownership enabled a missing row never falls back to a stray
        // canonical file; it re-acquires instead (m1).
        let status = self.generation_status(canonical).await;
        let terminal = status.as_ref().is_some_and(|(generation, _)| {
            matches!(generation.state.as_str(), "finished" | "failed")
        });
        let live = status.as_ref().is_some_and(|(_, live)| *live);
        let mut served_path = status.as_ref().map_or_else(
            || canonical.to_path_buf(),
            |(generation, _)| PathBuf::from(&generation.playlist_path),
        );
        let exists = tokio::fs::try_exists(&served_path).await.unwrap_or(false);
        let should_start = if owned {
            status.is_none() || !exists || (!live && !terminal)
        } else {
            !exists
        };
        let mut progressive_range = None;
        if !should_start {
            if let Some(start) = range_start {
                let length = tokio::fs::metadata(&served_path)
                    .await
                    .map_or(0, |meta| meta.len());
                progressive_range = Some(ferrofin_traits::media_encoding::ProgressiveRange {
                    start,
                    file_offset: start.min(length),
                });
            }
            let mut file = served(&served_path, &ext);
            file.progress = self
                .manager
                .stream_progress(served_path.to_string_lossy().as_ref());
            file.progressive_range = progressive_range;
            return Ok(file);
        }
        // The file does not exist yet (or the generation is stale/expired),
        // so this request is refused while draining: the drain starts none.
        self.refuse_if_draining()?;
        let mut effective_request = request.clone();
        let mut plan = initial_plan;
        let held = initial_held;
        if let Some(start) = range_start {
            let old_length = tokio::fs::metadata(&served_path)
                .await
                .map_or(0, |meta| meta.len());
            let ticks = progressive_resume_ticks(&plan, old_length, start);
            effective_request.start_time_ticks = Some(ticks);
            let resumed = match &held {
                Some(held_stream) => {
                    self.plan_over(
                        held_stream,
                        &effective_request,
                        is_audio,
                        None,
                        PlaylistKind::Progressive,
                    )
                    .await?
                }
                None => {
                    self.planner
                        .plan(
                            &effective_request,
                            is_audio,
                            None,
                            PlaylistKind::Progressive,
                        )
                        .await?
                }
            };
            plan = resumed;
            progressive_range = Some(ferrofin_traits::media_encoding::ProgressiveRange {
                start,
                file_offset: 0,
            });
        }
        let (plan, held) = self
            .acquire_resources(
                plan,
                held,
                &effective_request,
                is_audio,
                None,
                PlaylistKind::Progressive,
            )
            .await?;
        let state = self.labelled(&plan.state, request.item_id).await;
        let start = StartFfMpegRequest {
            program: &self.ffmpeg_path,
            state: &state,
            output_path: canonical,
            arguments: plan.arguments.clone(),
            log_dir: self.log_dir(),
            working_dir: None,
            env: plan.ffmpeg_env.clone(),
            hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
            enable_hardware_encoding: plan.encoding_options.enable_hardware_encoding,
            user_id: request.user_id,
            live_stream: held,
        };
        let mailbox = self.assignment_mailbox(&effective_request, "progressive", is_audio, None);
        self.manager
            .start_ffmpeg_with_mailbox(&self.transcoder, start, mailbox)
            .await
            .map_err(ServiceError::from)?;
        served_path = self
            .manager
            .transcode_generation(canonical)
            .await
            .map_or_else(
                || canonical.to_path_buf(),
                |generation| PathBuf::from(generation.playlist_path),
            );
        let mut file = served(&served_path, &ext);
        file.progress = self
            .manager
            .stream_progress(served_path.to_string_lossy().as_ref());
        file.progressive_range = progressive_range;
        Ok(file)
    }

    /// The pod's remote-assignment worker: polls the durable mailbox every
    /// second (the bus notification is only a hint; the row is the truth) and
    /// stops when this manager is dropped or its drain begins.
    pub async fn run_assignment_worker(manager: std::sync::Weak<Self>) {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let Some(manager) = manager.upgrade() else {
                return;
            };
            if manager.draining.load(std::sync::atomic::Ordering::Acquire) {
                continue;
            }
            let _ = Box::pin(manager.process_pending_assignments_once()).await;
        }
    }

    /// Wires the trickplay store so master playlists advertise the
    /// `#EXT-X-IMAGE-STREAM-INF` tile playlists (the composition root calls
    /// this; without it the master lists no trickplay entries).
    #[must_use]
    pub fn with_trickplay(mut self, trickplay: Arc<dyn TrickplayManager>) -> Self {
        self.trickplay = Some(trickplay);
        self
    }

    /// The trickplay resolutions for the request's media source, for the
    /// master playlist. Port of the `Guid.Parse(state.Request.MediaSourceId)`
    /// → `GetTrickplayResolutions` lookup; an absent/unparsable id or a store
    /// error yields none (upstream would 500 on the former — not ported).
    async fn trickplay_resolutions(&self, request: &HlsStreamRequest) -> Vec<TrickplayResolution> {
        let Some(trickplay) = self.trickplay.as_ref() else {
            return Vec::new();
        };
        let Some(source_id) = request
            .media_source_id
            .as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
        else {
            return Vec::new();
        };
        match trickplay.get_trickplay_resolutions(source_id).await {
            Ok(map) => map
                .into_iter()
                .map(|(width, info)| TrickplayResolution {
                    width,
                    height: info.height,
                    bandwidth: info.bandwidth,
                })
                .collect(),
            Err(error) => {
                tracing::warn!(%error, %source_id, "failed to load trickplay resolutions for the master playlist");
                Vec::new()
            }
        }
    }
    /// Assembles the manager from its collaborators.
    ///
    /// * `planner` — resolves a request into a [`TranscodePlan`].
    /// * `transcoder` — the ffmpeg segment-spawn seam.
    /// * `manager` — the live transcode-job registry (`start_ffmpeg` / kill).
    /// * `generator` — the `.m3u8` playlist generator.
    /// * `paths` — server paths (for the transcode cache directory).
    /// * `ffmpeg_path` — the probed ffmpeg binary every transcode spawns
    ///   (`MediaEncoder::encoder_path`).
    pub fn new(
        planner: P,
        transcoder: T,
        manager: Arc<TranscodeManagerImpl<S, FsFileCleaner>>,
        generator: Arc<DynamicHlsPlaylistGenerator<C>>,
        paths: Arc<dyn ServerApplicationPaths>,
        ffmpeg_path: impl Into<String>,
    ) -> Self {
        Self {
            planner,
            transcoder,
            manager,
            generator,
            paths,
            ffmpeg_path: ffmpeg_path.into(),
            segment_locks: Arc::new(KeyedLocks::new()),
            restart_failures: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            trickplay: None,
            draining: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Refuses to start a transcode once the drain began: an existing job keeps
    /// running (and its produced segments keep being served) until the manager
    /// is shut down, but no request may start or restart one.
    fn refuse_if_draining(&self) -> Result<(), ServiceError> {
        if self.draining.load(std::sync::atomic::Ordering::Acquire) {
            metrics::record_rejected(RejectReason::Draining);
            return Err(ServiceError::busy("server is shutting down", 5));
        }
        Ok(())
    }

    /// Whether the restart circuit breaker is open for playlist `key`: at least
    /// [`RESTART_FAILURE_LIMIT`] consecutive dead transcodes, the latest less
    /// than [`RESTART_FAILURE_COOLDOWN`] ago. Once the cooldown elapses the
    /// breaker lets one attempt through (half-open); a failure re-arms it, a
    /// success clears it.
    fn restart_breaker_open(&self, key: &str) -> bool {
        let map = self
            .restart_failures
            .lock()
            .expect("restart failures poisoned");
        map.get(key).is_some_and(|(count, last)| {
            *count >= RESTART_FAILURE_LIMIT && last.elapsed() < RESTART_FAILURE_COOLDOWN
        })
    }

    /// Records a dead transcode for playlist `key`, returning the consecutive
    /// failure count. Logs a warning when the count trips the breaker open.
    fn record_restart_failure(&self, key: &str) -> u32 {
        let mut map = self
            .restart_failures
            .lock()
            .expect("restart failures poisoned");
        // A record older than the cooldown can no longer open the breaker, so it
        // is dead weight; sweeping here keeps the map to the playlists actually
        // failing rather than every playlist that ever failed.
        map.retain(|k, (_, last)| k == key || last.elapsed() < RESTART_FAILURE_COOLDOWN);
        let entry = map
            .entry(key.to_owned())
            .or_insert_with(|| (0, std::time::Instant::now()));
        entry.0 += 1;
        entry.1 = std::time::Instant::now();
        if entry.0 == RESTART_FAILURE_LIMIT {
            tracing::warn!(
                playlist = key,
                failures = entry.0,
                cooldown_secs = RESTART_FAILURE_COOLDOWN.as_secs(),
                "transcode restart breaker open: segment requests will fail fast"
            );
        }
        entry.0
    }

    /// The error for a start of playlist `key` that returned no job. A failed
    /// start feeds the restart breaker; a refusal does not, since it says
    /// nothing about the source, and the stream must play once a job ends.
    fn failed_start(&self, key: &str, error: StartFfmpegError) -> ServiceError {
        if matches!(error, StartFfmpegError::Failed(_)) {
            self.record_restart_failure(key);
        }
        error.into()
    }

    /// Clears the restart-failure record for playlist `key` (a started job
    /// delivered its segment).
    fn clear_restart_failures(&self, key: &str) {
        self.restart_failures
            .lock()
            .expect("restart failures poisoned")
            .remove(key);
    }

    /// Rewinds the breaker's last-failure time for `key` so tests can observe
    /// the half-open retry without waiting out the real cooldown.
    #[cfg(test)]
    fn force_cooldown_elapsed(&self, key: &str) {
        let mut map = self
            .restart_failures
            .lock()
            .expect("restart failures poisoned");
        if let Some((_, last)) = map.get_mut(key) {
            *last = std::time::Instant::now()
                .checked_sub(RESTART_FAILURE_COOLDOWN)
                .expect("cooldown rewind underflow");
        }
    }

    /// The per-playlist lock for `key`, creating it on first use. Held across the
    /// find/evict/start critical section so concurrent seeks serialise instead of
    /// racing two ffmpegs onto the same segment files.
    fn playlist_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.segment_locks.get(key)
    }

    /// Builds a variant/main playlist string for `request` from a plan.
    ///
    /// Port of `GetVariantPlaylistInternal`: builds a
    /// [`CreateMainPlaylistRequest`] from the plan and calls the generator. The
    /// endpoint prefix is Jellyfin's `"hls1/main/"`.
    async fn build_variant_playlist(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<String, ServiceError> {
        let (plan, _held) = self
            .plan_with_hold(request, is_audio, None, PlaylistKind::Vod)
            .await?;
        // `HlsError` converts into `ServiceError::BackendSource` (HTTP 500),
        // preserving the typed playlist-generation failure as the cause.
        self.generator
            .create_main_playlist(&main_playlist_request(request, &plan))
            .await
            .map_err(ServiceError::from)
    }

    /// The segment of the variant playlist that contains the resume offset
    /// `request.start_time_ticks`, and the playlist time it starts at: `(0, 0)`
    /// when the client is not resuming. A resume below `floor` (the current
    /// generation's first segment) moves to `floor`: the generation cannot
    /// write earlier numbers, and their files are served from the share.
    ///
    /// The segments are the playlist's own, so for a remux cut on keyframes the
    /// index and start match the segment URLs the client then requests.
    async fn resume_segment(
        &self,
        request: &HlsStreamRequest,
        plan: &TranscodePlan,
        floor: i64,
    ) -> (i32, i64) {
        let ticks = request.start_time_ticks.filter(|&ticks| ticks > 0);
        // A non-resuming client on a first generation needs no playlist.
        if ticks.is_none() && floor <= 0 {
            return (0, 0);
        }
        let segment_ms = i64::from(plan.segment_length_ms.max(1_000));
        let ticks_per_segment = segment_ms * 10_000;
        let derived = |index: i32| i64::from(index) * ticks_per_segment;
        match self
            .generator
            .segment_lengths(&main_playlist_request(request, plan))
            .await
        {
            Ok(segments) => {
                let starts = segment_start_ticks(&segments);
                let (index, start) = match ticks {
                    Some(ticks) => segment_containing(&starts, ticks),
                    None => (0, 0),
                };
                if floor > i64::from(index) {
                    let index = i32::try_from(floor).unwrap_or(index);
                    let start = usize::try_from(index)
                        .ok()
                        .and_then(|index| starts.get(index).copied())
                        .unwrap_or_else(|| derived(index));
                    return (index, start);
                }
                (index, start)
            }
            Err(error) => {
                // Live streams have an unknown (zero) runtime, so equal-length
                // segments cannot be computed. Never fall back to segment 0
                // when a takeover floor exists: derive the segment index and
                // its seek time from the configured segment length.
                tracing::debug!(error = %error, "no playlist segments to resume in; deriving from segment length");
                let requested = ticks.map_or(0, |ticks| {
                    i32::try_from(ticks / ticks_per_segment.max(1)).unwrap_or(0)
                });
                let index = requested.max(i32::try_from(floor.max(0)).unwrap_or(0));
                if index == 0 && ticks.is_none() && floor <= 0 {
                    (0, 0)
                } else {
                    (index, derived(index))
                }
            }
        }
    }

    /// Serves segment `segment_id` if its committed generation path is on disk,
    /// marking the owning playlist's transcode as actively consumed (the
    /// `OnTranscodeBeginRequest` keep-alive) so the idle reaper leaves it
    /// alone. `None` when the segment is not committed or not there yet.
    ///
    /// Both checks in [`Self::resolve_dynamic_segment`] — the pre-lock fast
    /// path and the post-lock re-check — go through here. On PostgreSQL the
    /// path is resolved from the ownership row's generation and its fenced
    /// `CompletedSegment` marker, never from a stray file (D1, D3, D5).
    async fn serve_if_present(
        &self,
        playlist_key: &str,
        canonical_playlist: &Path,
        segment_id: i32,
        ext: &str,
        ending_ticks: i64,
    ) -> Option<ServedFile> {
        self.manager
            .touch_cluster_activity(canonical_playlist)
            .await;
        let segment_path = self
            .manager
            .resolve_committed_segment(canonical_playlist, segment_id, ext)
            .await?;
        // The guard's drop restarts the idle countdown from now.
        let _guard = self
            .manager
            .begin_request_guard(playlist_key, TranscodingJobType::Hls);
        let mut file = served(&segment_path, ext);
        file.progress =
            self.manager
                .segment_progress(playlist_key, ending_ticks, i64::from(segment_id));
        Some(file)
    }

    /// The playlist a reader serves for `canonical` and the generation that
    /// names it (`None` when no row does): the current generation's playlist,
    /// else the planned path.
    async fn owned_playlist(&self, canonical: &Path) -> (PathBuf, Option<TranscodeGeneration>) {
        let generation = self.manager.transcode_generation(canonical).await;
        let playlist = generation.as_ref().map_or_else(
            || canonical.to_path_buf(),
            |generation| PathBuf::from(&generation.playlist_path),
        );
        (playlist, generation)
    }

    /// The playlist path a reader serves for the planner's canonical path: the
    /// current generation's when the row names one, else the canonical path
    /// (SQLite single process).
    async fn served_playlist(&self, canonical: &Path) -> PathBuf {
        self.owned_playlist(canonical).await.0
    }

    /// The current generation and whether a live owner holds it.
    async fn generation_status(&self, canonical: &Path) -> Option<(TranscodeGeneration, bool)> {
        self.manager.generation_status(canonical).await
    }

    /// Waits (bounded, polled) until the served playlist exists and matches
    /// ffmpeg's current writer playlist (`.ffmpeg-{stem}.m3u8`), publishing it
    /// locally when this pod owns the job. A reader on another pod may arrive
    /// before the owner's publish pass copied the latest playlist (R2).
    async fn wait_for_served_playlist(
        &self,
        planned: &Path,
        served: &Path,
    ) -> Result<(), ServiceError> {
        if !self.manager.has_transcode_ownership() {
            return Ok(());
        }
        let Some(generation) = self.manager.transcode_generation(planned).await else {
            return Err(ServiceError::not_found("transcode playlist not published"));
        };
        let stem = planned
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        let writer = Path::new(&generation.staging_dir).join(format!(".ffmpeg-{stem}.m3u8"));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            self.manager.publish_segments_now().await;
            let served_bytes = tokio::fs::read(served).await.ok();
            if let Some(served_bytes) = &served_bytes {
                let writer_bytes = tokio::fs::read(&writer).await.ok();
                if writer_bytes.is_none() || writer_bytes.as_ref() == Some(served_bytes) {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return if served_bytes.is_some() {
                    Ok(())
                } else {
                    Err(ServiceError::busy(
                        "transcode playlist is not published yet; try again shortly",
                        5,
                    ))
                };
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A seek/restart aimed at another pod's live generation is refused with
    /// typed Busy instead of attaching and waiting out the bounded timeout.
    async fn foreign_seek_guard(
        &self,
        canonical_playlist: &Path,
        segment: i32,
    ) -> Result<(), ServiceError> {
        let Some(local) = self.manager.transcode_owner() else {
            return Ok(());
        };
        let Some(generation) = self.manager.transcode_generation(canonical_playlist).await else {
            return Ok(());
        };
        let Some(owner) = generation.owner_instance_id.as_deref() else {
            return Ok(());
        };
        if owner == local
            || !self
                .manager
                .generation_live_for_path(canonical_playlist)
                .await
        {
            return Ok(());
        }
        let segment = i64::from(segment);
        if segment < generation.run_start_segment
            || segment > generation.completed_segment + i64::from(SEGMENT_WAIT_GAP)
        {
            return Err(ServiceError::busy(
                "transcode is owned by another instance; seek waits for takeover",
                5,
            ));
        }
        Ok(())
    }

    /// The committed path of segment `index` for `canonical_playlist`, if any.
    async fn committed_segment(
        &self,
        canonical_playlist: &Path,
        index: i32,
        ext: &str,
    ) -> Option<PathBuf> {
        self.manager
            .resolve_committed_segment(canonical_playlist, index, ext)
            .await
    }

    /// Whether the generation's fMP4 init is complete: the init is non-empty
    /// and its start segment exists; on PostgreSQL its start segment must also
    /// be committed under the fence.
    async fn init_ready(
        &self,
        canonical_playlist: &Path,
        init_path: &Path,
        start_segment: &Path,
        start: i32,
        ext: &str,
    ) -> bool {
        if !init_is_complete(init_path, start_segment).await {
            return false;
        }
        if self.manager.has_transcode_ownership() {
            self.committed_segment(canonical_playlist, start, ext)
                .await
                .is_some()
        } else {
            true
        }
    }

    /// The plan of `request`. When a job of its play session, or without one
    /// the job writing its HLS output, holds a live stream opened for it, the
    /// plan reads that stream and comes with a hold on it: taken before the
    /// plan and before the job is stopped, it keeps the tuner open under the
    /// start that follows.
    async fn plan_with_hold(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
        segment_id: Option<i32>,
        kind: PlaylistKind,
    ) -> Result<(TranscodePlan, Option<HeldLiveStream>), ServiceError> {
        let session = ferrofin_traits::media_encoding::stream_job_session(
            request.play_session_id.as_deref(),
            request.live_stream_id.as_deref(),
        );
        let held = if let Some(session) = session {
            self.manager.held_live_stream(|job| {
                let own = job.play_session_id.as_deref();
                own.is_some_and(|own| own.eq_ignore_ascii_case(session))
                    && job.media_source_for(request.user_id).is_some()
            })
        } else if kind == PlaylistKind::Progressive {
            // Planned for an output that no job writes yet.
            None
        } else {
            let (output, _) = self.planner.hls_output(request, is_audio).await?;
            let output = output.to_string_lossy();
            self.manager
                .held_live_stream(|job| job.path.eq_ignore_ascii_case(&output))
        };
        let plan = match &held {
            Some(held) => {
                self.plan_over(held, request, is_audio, segment_id, kind)
                    .await?
            }
            None => {
                self.planner
                    .plan(request, is_audio, segment_id, kind)
                    .await?
            }
        };
        Ok((plan, held))
    }

    /// The plan of a start of `request` that reads the live stream `held`
    /// (`AttachMediaSourceInfo` and `TryStreamCopy`).
    async fn plan_over(
        &self,
        held: &HeldLiveStream,
        request: &HlsStreamRequest,
        is_audio: bool,
        segment_id: Option<i32>,
        kind: PlaylistKind,
    ) -> Result<TranscodePlan, ServiceError> {
        let request = HlsStreamRequest {
            opened_live_stream_id: Some(held.id().to_owned()),
            ..request.clone()
        };
        self.planner
            .plan(&request, is_audio, segment_id, kind)
            .await
    }

    /// Port of `TranscodeManager.AcquireResources`, the last step before a job
    /// starts: a source that `RequiresOpening` and is not an open live stream
    /// is opened, and the start planned again over the opened stream, the copy
    /// decision included; then the source's `BufferMs` is waited out. `held` is
    /// the hold [`Self::plan_with_hold`] took. The caller gives the returned one to
    /// the job, or drops it, which closes the stream.
    ///
    /// Upstream starts ffmpeg on the command line it built before the open, so
    /// its ffmpeg reads the tuner's URL and the opened stream has no reader;
    /// here ffmpeg reads the stream that was opened.
    ///
    /// The transcode limits are checked after this, by the start itself: only
    /// the opened stream's probe tells whether it encodes at all, so a start
    /// they refuse has opened the tuner and gives it back.
    async fn acquire_resources(
        &self,
        plan: TranscodePlan,
        held: Option<HeldLiveStream>,
        request: &HlsStreamRequest,
        is_audio: bool,
        segment_id: Option<i32>,
        kind: PlaylistKind,
    ) -> Result<(TranscodePlan, Option<HeldLiveStream>), ServiceError> {
        let source = &plan.state.media_source;
        let (plan, held) = if source.requires_opening && source.live_stream_id.is_none() {
            let opened = self
                .planner
                .open_live_stream(source.open_token.as_deref())
                .await?;
            let over_opened = self
                .plan_over(&opened, request, is_audio, segment_id, kind)
                .await?;
            // The output is named by the request, not by what it reads.
            debug_assert_eq!(over_opened.playlist_path, plan.playlist_path);
            debug_assert_eq!(
                over_opened.state.output_file_path,
                plan.state.output_file_path
            );
            (over_opened, Some(opened))
        } else {
            (plan, held)
        };
        if let Some(buffer) = plan
            .state
            .media_source
            .buffer_ms
            .and_then(|ms| u64::try_from(ms).ok())
        {
            tokio::time::sleep(std::time::Duration::from_millis(buffer)).await;
        }
        Ok((plan, held))
    }

    /// Starts (or reuses) the transcode for `request` and resolves segment
    /// `segment_id` on disk. Port of `GetDynamicSegment`.
    #[allow(clippy::too_many_lines)]
    async fn resolve_dynamic_segment(
        &self,
        request: &HlsStreamRequest,
        segment_id: i32,
        is_audio: bool,
    ) -> Result<ServedFile, ServiceError> {
        use ferrofin_traits::media_encoding::TranscodeManager as _;

        // The fMP4 init segment (`#EXT-X-MAP` URI `.../-1.mp4`, negative index) is
        // written by the transcode itself via `-hls_fmp4_init_filename`, not a
        // normal segment. Serve it once a transcode has produced it.
        if segment_id < 0 {
            return Box::pin(self.resolve_init_segment(request, is_audio)).await;
        }

        // Upstream resolves the whole streaming state first; the fast path below
        // needs only where the job writes, so the plan waits for a missing
        // segment (gl-1254).
        let (playlist_path, segment_container) = self.planner.hls_output(request, is_audio).await?;
        let playlist_key = playlist_path.to_string_lossy().into_owned();
        let ext = segment_file_extension(&segment_container);
        // These are the exact durations the playlist placed in the URL, also
        // for variable keyframe-based remux segments. Missing query values stay 0.
        let ending_ticks = request
            .current_runtime_ticks
            .wrapping_add(request.actual_segment_length_ticks);

        // Fast path: the segment already exists and is committed (a live job
        // produced it) → mark the consumer active and serve it.
        if let Some(file) = self
            .serve_if_present(&playlist_key, &playlist_path, segment_id, ext, ending_ticks)
            .await
        {
            return Ok(file);
        }

        // Serialise the find/evict/start decision per playlist so two concurrent
        // requests can't each spawn an ffmpeg onto the same segment files.
        let lock = self.playlist_lock(&playlist_key);
        let _guard = lock.lock().await;

        // Another request may have produced the segment while we waited for the
        // lock — re-check before doing any work. Through the same helper: this
        // branch serves a real client just like the fast path above, and when
        // it open-coded the check without the keep-alive it left
        // `last_activity` stale and the idle reaper free to kill a job that was
        // actively being consumed.
        if let Some(file) = self
            .serve_if_present(&playlist_key, &playlist_path, segment_id, ext, ending_ticks)
            .await
        {
            return Ok(file);
        }

        // A generation never writes below where it started (a takeover resumes
        // after the previous generation's last commit, D4), so a request for an
        // older segment that is not on the share is stale, not a restart: 404,
        // never a new ffmpeg re-numbering over segments a client may still fetch
        // from an earlier generation. For a non-live row (expired, handoff,
        // free) the takeover floor is CompletedSegment + 1, not the old
        // generation's RunStartSegment.
        let status = self.generation_status(&playlist_path).await;
        let live_owner = status.as_ref().is_some_and(|(_, live)| *live);
        let generation_floor = status
            .as_ref()
            .map_or(0, |(generation, _)| segment_floor(generation));
        let takeover_floor = status
            .as_ref()
            .map_or(0, |(generation, live)| resume_floor(generation, *live));
        if i64::from(segment_id) < generation_floor {
            return Err(ServiceError::not_found("transcode segment not found"));
        }
        self.foreign_seek_guard(&playlist_path, segment_id).await?;

        // Planned only once a transcode may start: the fast paths and a wait on
        // the running job need just where it writes. Before the eviction, so a
        // plan that fails leaves the running job alone, as upstream resolves
        // the state before `KillTranscodingJobs`.
        let mut plan = None;
        // A takeover resumes at the row's next writable segment
        // (CompletedSegment + 1), unless the request is a far seek ahead of the
        // wait gap. An expired owner is taken over by the claim in
        // `start_ffmpeg`; live foreign owners were handled above.
        let plan_segment = if !live_owner
            && takeover_floor > 0
            && i64::from(segment_id) - takeover_floor <= i64::from(SEGMENT_WAIT_GAP)
        {
            i32::try_from(takeover_floor).unwrap_or(segment_id)
        } else {
            segment_id
        };
        let mut detached_stale = false;

        // A transcode may already be running for this playlist. Only ONE ffmpeg
        // may own a given `{stem}{n}.ts` set: a second one started for a seek
        // re-numbers into the same files and tears the stream. So if the request
        // is only just ahead of the running job's on-disk progress, wait for it;
        // otherwise (a real seek, or the job is gone) stop the stale job and
        // (re)start from this segment. Port of `GetDynamicSegment`'s current-index
        // restart decision.
        if let Some(handle) = self
            .manager
            .get_transcoding_job_by_path(&playlist_key, TranscodingJobType::Hls)
            .await
            .ok()
            .flatten()
        {
            // `current` is the front of this job's own run of segments, from its
            // `-start_number`: killed jobs leave theirs on disk (gl-52), and
            // until the job has finished its start segment or served one, none
            // past its start are its own (gl-1520). Listed on the blocking
            // pool: the directory holds every segment of every live transcode
            // (gl-1255).
            let start = self.manager.segment_start_number(&handle).unwrap_or(0);
            let has_served = self.manager.has_served_segment_from(&handle, start);
            let work_playlist = self
                .manager
                .job_playlist_path(&handle)
                .unwrap_or_else(|| playlist_path.clone());
            let listed = work_playlist.clone();
            let current = tokio::task::spawn_blocking(move || {
                current_transcoding_index(&listed, ext, start, has_served)
            })
            .await
            .map_err(|error| ServiceError::backend(format!("list transcode segments: {error}")))?;
            if should_wait_for_running_job(start, current, segment_id) {
                // The wait is an active consumer: the guard keeps the idle
                // reaper away and self-releases if the client disconnects.
                let _guard = self
                    .manager
                    .begin_request_guard(&playlist_key, TranscodingJobType::Hls);
                if self
                    .manager
                    .wait_for_segment(&handle, &playlist_path, segment_id)
                    .await
                {
                    self.manager.publish_segments_now().await;
                    if let Some(served_path) = self
                        .committed_segment(&playlist_path, segment_id, ext)
                        .await
                    {
                        self.clear_restart_failures(&playlist_key);
                        let mut file = served(&served_path, ext);
                        file.progress = self.manager.segment_progress(
                            &playlist_key,
                            ending_ticks,
                            i64::from(segment_id),
                        );
                        return Ok(file);
                    }
                }
            }
            // An entry that follows another pod's owner never touches the
            // remote generation's files. While that exact generation is live a
            // seek waits (typed Busy); once its lease expired, it handed off or
            // a successor generation replaced it, detach the local entry and
            // proceed (DT-06).
            if self.manager.is_attached(&handle) {
                let attached_fence = self
                    .manager
                    .attached_generation(&handle)
                    .map(|generation| generation.fence);
                let same_live_generation = match self.generation_status(&playlist_path).await {
                    Some((generation, true)) => attached_fence == Some(generation.fence),
                    _ => false,
                };
                if same_live_generation {
                    return Err(ServiceError::busy(
                        "transcode is owned by another instance; seek waits for takeover",
                        5,
                    ));
                }
                self.manager.supersede(&handle).await;
                detached_stale = true;
            }
            // A seek (or the running job died mid-wait): stop the stale job before
            // restarting so the two don't write the same files. Keep its produced
            // segments — a later backward seek serves them straight from disk
            // via the fast path — but the one its exit cut short.
            // `DynamicHlsController` kills the old job with `closeLiveStream:
            // false` — the restart below re-opens ffmpeg on the SAME live stream,
            // so releasing the tuner here would make it read a closed source.
            plan = Some(
                self.plan_with_hold(request, is_audio, Some(plan_segment), PlaylistKind::Vod)
                    .await?,
            );
            // A superseded job is stopped already, and stays the owner of the
            // files it keeps until the job started below registers on its
            // output: a start that is refused or fails leaves them one.
            // The drain refuses the restart before it kills the job the handoff
            // is about to take over (HA-11).
            self.refuse_if_draining()?;
            if !detached_stale && !self.manager.is_superseded(&handle) {
                self.kill_for_restart(&handle, &work_playlist, ext, start)
                    .await?;
            }
        }
        let (plan, held) = match plan {
            Some(planned) => planned,
            None => {
                self.plan_with_hold(request, is_audio, Some(plan_segment), PlaylistKind::Vod)
                    .await?
            }
        };
        debug_assert_eq!(plan.playlist_path, playlist_path);
        debug_assert_eq!(plan.segment_container, segment_container);

        // A source that keeps killing ffmpeg (flaky network storage, a file
        // shorter than its metadata claims) must not turn every client segment
        // request into a fresh spawn. After RESTART_FAILURE_LIMIT consecutive
        // dead transcodes, fail fast until the cooldown lets one retry through.
        if self.restart_breaker_open(&playlist_key) {
            return Err(ServiceError::backend(format!(
                "transcode for this stream died {RESTART_FAILURE_LIMIT}+ times in a row \
                 (source unreadable?); retrying after cooldown — see the \
                 FFmpeg.* logs in {}",
                self.paths.log_directory_path()
            )));
        }

        self.refuse_if_draining()?;
        let starting = self.stop_play_session_jobs(request).await?;
        let (plan, held) = self
            .acquire_resources(
                plan,
                held,
                request,
                is_audio,
                Some(plan_segment),
                PlaylistKind::Vod,
            )
            .await?;

        // (Re)start the transcode from this segment and wait for it.
        let state = self.labelled(&plan.state, request.item_id).await;
        let start = StartFfMpegRequest {
            program: &self.ffmpeg_path,
            state: &state,
            output_path: &playlist_path,
            arguments: plan.arguments.clone(),
            log_dir: self.log_dir(),
            working_dir: None,
            env: plan.ffmpeg_env.clone(),
            hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
            enable_hardware_encoding: plan.encoding_options.enable_hardware_encoding,
            user_id: request.user_id,
            live_stream: held,
        };
        let mailbox = self.assignment_mailbox(request, "vod", is_audio, Some(plan_segment));
        let handle = match self
            .manager
            .start_ffmpeg_with_mailbox(&self.transcoder, start, mailbox)
            .await
        {
            Ok(handle) => handle,
            Err(e) => return Err(self.failed_start(&playlist_key, e)),
        };
        drop(starting);

        // Consumer mark for the wait on the freshly-started job (see above).
        let _guard = self
            .manager
            .begin_request_guard(&playlist_key, TranscodingJobType::Hls);
        if self
            .manager
            .wait_for_segment(&handle, &playlist_path, segment_id)
            .await
        {
            self.manager.publish_segments_now().await;
            if let Some(served_path) = self
                .committed_segment(&playlist_path, segment_id, ext)
                .await
            {
                self.clear_restart_failures(&playlist_key);
                let mut file = served(&served_path, ext);
                file.progress = self.manager.segment_progress(
                    &playlist_key,
                    ending_ticks,
                    i64::from(segment_id),
                );
                Ok(file)
            } else {
                let failures = self.record_restart_failure(&playlist_key);
                Err(ServiceError::busy(
                    format!(
                        "transcode did not commit segment {segment_id} \
                         (consecutive failures: {failures}); see the FFmpeg.* logs in {}",
                        self.paths.log_directory_path()
                    ),
                    5,
                ))
            }
        } else {
            // A 5xx, not a 404: HLS clients skip past a 404'd segment and walk
            // the whole playlist (each request spawning another doomed ffmpeg);
            // a server error makes them retry with backoff instead.
            let failures = self.record_restart_failure(&playlist_key);
            Err(ServiceError::backend(format!(
                "transcode exited before producing segment {segment_id} \
                 (consecutive failures: {failures}); see the FFmpeg.* logs in {}",
                self.paths.log_directory_path()
            )))
        }
    }

    /// Serves the fMP4 init segment (`{stem}-1.mp4`) for `request`.
    ///
    /// ffmpeg's hls muxer *creates* the init file empty when it writes the
    /// stream header, but only fills it at the first segment boundary — in the
    /// same flush that writes segment 0's data, immediately before segment 0's
    /// `temp_file` rename (measured on a real ffmpeg: created at 38ms, 0 bytes
    /// until 2540ms, segment 0 renamed at 2543ms). So "the init exists" proves
    /// nothing, and "the start segment exists" proves the init is complete and
    /// closed when one job wrote both. This gates on the latter — upstream's
    /// `WaitForPath = segment 0` for `segmentId == -1` — and never sleeps on a
    /// size-stability poll. An earlier job's start segment can outlive an init
    /// a later job recreated empty, so the init must also be non-empty, and a
    /// fresh job's start first deletes that leftover segment (gl-1417). A
    /// running job is waited on only when it writes the start segment soon, as
    /// on the segment path; otherwise it is replaced by one at the start
    /// (gl-1395).
    #[allow(clippy::too_many_lines)]
    async fn resolve_init_segment(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<ServedFile, ServiceError> {
        use ferrofin_traits::media_encoding::TranscodeManager as _;

        let (plan, held) = self
            .plan_with_hold(request, is_audio, Some(0), PlaylistKind::Vod)
            .await?;
        let ext = segment_file_extension(&plan.segment_container);
        self.manager
            .touch_cluster_activity(&plan.playlist_path)
            .await;
        let (served_playlist, generation) = self.owned_playlist(&plan.playlist_path).await;
        let live = self
            .generation_status(&plan.playlist_path)
            .await
            .is_some_and(|(_, live)| live);
        let floor = generation
            .as_ref()
            .map_or(0, |generation| resume_floor(generation, live));
        let mut init_path = generation
            .and_then(|generation| generation.init_path)
            .map_or_else(|| init_segment_file(&served_playlist, ext), PathBuf::from);

        // Start the transcode at the RESUME segment, not segment 0. The fMP4
        // init header (its moov edit list) encodes the job's start offset, so
        // an init produced from segment 0 is incompatible with the seek-offset
        // segments a resuming client actually plays. With no resume offset this
        // is segment 0, as before.
        //
        // Only the `-ss`/`-start_number` arguments differ with the start
        // segment — the output id, playlist path and container do not — so the
        // segment-0 plan above already answers everything up to here, and a
        // non-resuming client (`start == 0`) needs no second plan at all. That
        // second plan is a full media-source resolution (3 DB round trips) plus
        // an arg rebuild, paid on every fMP4 playback start.
        let (start, start_ticks) = self.resume_segment(request, &plan, floor).await;
        // The transcode starts at the segment's playlist time, which a
        // segment request carries as `runtimeTicks`.
        let resume = (start != 0).then(|| HlsStreamRequest {
            current_runtime_ticks: start_ticks,
            ..request.clone()
        });
        let (plan, held) = match &resume {
            None => (plan, held),
            Some(resume) => {
                self.plan_with_hold(resume, is_audio, Some(start), PlaylistKind::Vod)
                    .await?
            }
        };
        let mut start_segment = segment_file(&served_playlist, start, ext);

        if self
            .init_ready(&plan.playlist_path, &init_path, &start_segment, start, ext)
            .await
        {
            // A completed/earlier job left both — complete by construction.
            let mut file = served(&init_path, ext);
            file.progress = self.manager.segment_progress(
                &plan.playlist_path.to_string_lossy(),
                request
                    .current_runtime_ticks
                    .wrapping_add(request.actual_segment_length_ticks),
                -1,
            );
            return Ok(file);
        }

        let canonical_playlist = plan.playlist_path.clone();
        let playlist_key = plan.playlist_path.to_string_lossy().into_owned();
        let lock = self.playlist_lock(&playlist_key);
        let _guard = lock.lock().await;

        // The generation may have been named while this request waited on the
        // lock; resolve the served paths again before reading or waiting.
        let served_playlist = self.served_playlist(&plan.playlist_path).await;
        init_path = self
            .manager
            .transcode_generation(&plan.playlist_path)
            .await
            .and_then(|generation| generation.init_path)
            .map_or_else(|| init_segment_file(&served_playlist, ext), PathBuf::from);
        start_segment = segment_file(&served_playlist, start, ext);

        // Only the request that starts a job counts it in the restart breaker,
        // so a job this one merely waited on is never counted twice.
        let mut started = false;
        self.foreign_seek_guard(&canonical_playlist, start).await?;

        // Not "the start segment exists": an earlier job's start segment can
        // sit beside an init that a later job recreated empty and died on, and
        // then nothing would ever start a job to fill it (gl-1417).
        if !self
            .init_ready(&plan.playlist_path, &init_path, &start_segment, start, ext)
            .await
        {
            let mut delivered = false;
            if let Some(handle) = self
                .manager
                .get_transcoding_job_by_path(&playlist_key, TranscodingJobType::Hls)
                .await
                .ok()
                .flatten()
            {
                // Waited on only when it writes the start segment soon, the
                // segment path's wait-or-restart decision: a job a seek started
                // past `start`, or one far behind it, would hold the playlist
                // lock until it ended (gl-1395).
                let first = self.manager.segment_start_number(&handle).unwrap_or(start);
                let has_served = self.manager.has_served_segment_from(&handle, first);
                let work_playlist = self
                    .manager
                    .job_playlist_path(&handle)
                    .unwrap_or_else(|| served_playlist.clone());
                let listed = work_playlist.clone();
                let current = tokio::task::spawn_blocking(move || {
                    current_transcoding_index(&listed, ext, first, has_served)
                })
                .await
                .map_err(|error| {
                    ServiceError::backend(format!("list transcode segments: {error}"))
                })?;
                if should_wait_for_running_job(first, current, start) {
                    // A live job owns the files (hls.js requests the init and
                    // the first segment concurrently, and the segment request
                    // may have spawned first); wait for its start segment — the
                    // consumer guard keeps the idle reaper away. While the init
                    // is empty, first for the job's own first segment, whose
                    // flush fills it: an earlier job's segment at `start` would
                    // answer at once while this job is still encoding towards
                    // it. Once the init is filled, rolling deletion may already
                    // have removed that first segment.
                    let _rg = self
                        .manager
                        .begin_request_guard(&playlist_key, TranscodingJobType::Hls);
                    let first_written = init_has_data(&init_path).await
                        || self
                            .manager
                            .wait_for_segment(&handle, &plan.playlist_path, first)
                            .await;
                    // The init check is defensive: ffmpeg fills the init in
                    // the flush that finishes the job's first segment.
                    if first_written
                        && self
                            .manager
                            .wait_for_segment(&handle, &plan.playlist_path, start)
                            .await
                    {
                        self.manager.publish_segments_now().await;
                        let served_playlist = self.served_playlist(&plan.playlist_path).await;
                        init_path = self
                            .manager
                            .transcode_generation(&plan.playlist_path)
                            .await
                            .and_then(|generation| generation.init_path)
                            .map_or_else(
                                || init_segment_file(&served_playlist, ext),
                                PathBuf::from,
                            );
                        start_segment = segment_file(&served_playlist, start, ext);
                        delivered = self
                            .init_ready(&plan.playlist_path, &init_path, &start_segment, start, ext)
                            .await;
                    }
                }
                if !delivered && self.manager.is_attached(&handle) {
                    return Err(ServiceError::busy(
                        "transcode is owned by another instance; init waits for takeover",
                        5,
                    ));
                }
                // A seek, or the job exited without those segments, or its
                // init is still empty: stop it and start afresh, as a
                // segment request does, or every retry waits on it. A
                // superseded job is stopped already, as on the segment path.
                if !delivered && !self.manager.is_superseded(&handle) {
                    self.kill_for_restart(&handle, &work_playlist, ext, first)
                        .await?;
                }
            }
            if !delivered {
                if self.restart_breaker_open(&playlist_key) {
                    return Err(ServiceError::backend(format!(
                        "transcode for this stream died {RESTART_FAILURE_LIMIT}+ times in a row \
                         (source unreadable?); retrying after cooldown — see the \
                         FFmpeg.* logs in {}",
                        self.paths.log_directory_path()
                    )));
                }
                // A transcode that needs starting is refused while draining: the
                // handoff is taking the running jobs over (HA-11).
                self.refuse_if_draining()?;
                // An earlier job's start segment would answer the start's
                // wait below before this job has written its init (gl-1417);
                // the job writes the segment again. If it cannot be deleted,
                // no job is started: that wait would end at once on it. On
                // PostgreSQL the new generation gets its own staging directory,
                // so no earlier generation's file can answer it.
                if !self.manager.has_transcode_ownership() {
                    let canonical_start = segment_file(&plan.playlist_path, start, ext);
                    match tokio::fs::remove_file(&canonical_start).await {
                        Ok(()) => tracing::debug!(
                            path = %canonical_start.display(),
                            "deleted an earlier transcode's start segment before restarting"
                        ),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(ServiceError::backend(format!(
                                "cannot delete an earlier transcode's start segment {}: {error}",
                                canonical_start.display()
                            )));
                        }
                    }
                }
                let _starting = self.stop_play_session_jobs(request).await?;
                let (plan, held) = self
                    .acquire_resources(
                        plan,
                        held,
                        resume.as_ref().unwrap_or(request),
                        is_audio,
                        Some(start),
                        PlaylistKind::Vod,
                    )
                    .await?;
                // NEVER a select!/cancellation over the start: a cancelled
                // spawn can orphan an unregistered ffmpeg, and the next segment
                // request then starts a second writer onto the same segment
                // files — torn, unparsable fragments (the fragParsingError
                // regression).
                let mut state = self.labelled(&plan.state, request.item_id).await;
                state.wait_for_path = Some(segment_file(&plan.playlist_path, start, ext));
                let start_request = StartFfMpegRequest {
                    program: &self.ffmpeg_path,
                    state: &state,
                    output_path: &plan.playlist_path,
                    arguments: plan.arguments.clone(),
                    log_dir: self.log_dir(),
                    working_dir: None,
                    env: plan.ffmpeg_env.clone(),
                    hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
                    enable_hardware_encoding: plan.encoding_options.enable_hardware_encoding,
                    user_id: request.user_id,
                    live_stream: held,
                };
                let mailbox = self.assignment_mailbox(request, "vod", is_audio, Some(start));
                if let Err(e) = self
                    .manager
                    .start_ffmpeg_with_mailbox(&self.transcoder, start_request, mailbox)
                    .await
                {
                    return Err(self.failed_start(&playlist_key, e));
                }
                started = true;
                // The start may have fenced a new generation; the init is read
                // from the one the row names now.
                let served_playlist = self.served_playlist(&plan.playlist_path).await;
                init_path = self
                    .manager
                    .transcode_generation(&plan.playlist_path)
                    .await
                    .and_then(|generation| generation.init_path)
                    .map_or_else(|| init_segment_file(&served_playlist, ext), PathBuf::from);
                start_segment = segment_file(&served_playlist, start, ext);
                self.manager.publish_segments_now().await;
            }
        }

        if self
            .init_ready(&canonical_playlist, &init_path, &start_segment, start, ext)
            .await
        {
            self.clear_restart_failures(&playlist_key);
            let mut file = served(&init_path, ext);
            file.progress = self.manager.segment_progress(
                &playlist_key,
                request
                    .current_runtime_ticks
                    .wrapping_add(request.actual_segment_length_ticks),
                -1,
            );
            Ok(file)
        } else {
            // A 5xx, not a 404, as for a segment: hls.js gives up on a 404'd
            // init, while a server error makes it retry with backoff.
            let failures = if started {
                let count = self.record_restart_failure(&playlist_key);
                format!(" (consecutive failures: {count})")
            } else {
                String::new()
            };
            Err(ServiceError::backend(format!(
                "transcode did not produce the fmp4 init segment{failures}; \
                 see the FFmpeg.* logs in {}",
                self.paths.log_directory_path()
            )))
        }
    }

    /// Stops the job behind `handle`, which writes `playlist_path`'s segments
    /// from `job_start`, before a restart, so the two never write the same
    /// files, or before a start on another output of its play session
    /// ([`Self::stop_play_session_jobs`]). It keeps the segments the job
    /// produced, which a later backward seek, or a return to that output,
    /// serves straight from disk, and deletes the one its exit cut short
    /// (gl-1396). The job stays registered, their owner, until a job registers
    /// on its output, so a restart that is refused, stopped by the breaker or
    /// fails to start leaves them to a stop or the idle reaper (gl-1947;
    /// [`TranscodeManagerImpl::supersede`]). The live stream stays open
    /// (`closeLiveStream: false`): the restart re-opens ffmpeg on it.
    async fn kill_for_restart(
        &self,
        handle: &TranscodingJobHandle,
        playlist_path: &Path,
        ext: &str,
        job_start: i32,
    ) -> Result<(), ServiceError> {
        // An attached entry follows another pod's generation: never list or
        // delete files there. Detach the local entry only; the remote owner
        // and its live segment stay untouched.
        if self.manager.is_attached(handle) {
            self.manager.supersede(handle).await;
            return Ok(());
        }
        // Listed just before the kill, so what its exit finalises shows.
        let (listed, extension) = (playlist_path.to_path_buf(), ext.to_owned());
        let before =
            tokio::task::spawn_blocking(move || segment_writes(&listed, &extension, job_start))
                .await
                .map_err(|error| {
                    ServiceError::backend(format!("list transcode segments: {error}"))
                })?;
        self.manager.supersede(handle).await;
        let (listed, extension) = (playlist_path.to_path_buf(), ext.to_owned());
        let cut_short = tokio::task::spawn_blocking(move || {
            cut_short_segment(&listed, &extension, job_start, before)
        })
        .await
        .map_err(|error| ServiceError::backend(format!("find a cut-short segment: {error}")))?;
        if let Some(path) = cut_short {
            delete_cut_short_segment(&path).await;
        }
        Ok(())
    }

    /// Stops the transcodes of `request`'s play session, or of its device when
    /// it names no play session, before one starts: `GetDynamicSegment` awaits
    /// `KillTranscodingJobs(DeviceId, PlaySessionId, p => false)` before
    /// `StartFfMpeg`, so a play session runs one at a time (gl-1942). The job
    /// on the request's own output is stopped by now
    /// ([`Self::kill_for_restart`]); what is left wrote another output, which
    /// upstream never has (gl-860). Its files are kept, as upstream's
    /// `p => false` keeps them, but for the segment its exit cut short, and
    /// the stopped job stays registered as their owner: they go when the play
    /// session's jobs are stopped, or with the job once it sits idle
    /// ([`TranscodeManagerImpl::supersede`]). Returns once each ffmpeg has
    /// exited.
    ///
    /// A request with neither a play session nor a `DeviceId` stops the jobs
    /// without a `DeviceId`, whoever plays them, as upstream's
    /// `string.Equals(null, null)` does (owner decision 2026-11-24). A blank
    /// one counts as none, as the binder reads it.
    ///
    /// The caller holds the guard until its start has returned, by when the
    /// segment it asked for exists or its ffmpeg has exited. Upstream's two
    /// shapes of a play session share one playlist and so its lock; here each
    /// has its own, and two starts arriving together would both find nothing
    /// to stop, or one would stop the other's job under its start. A request
    /// waiting on a job this stops restarts it, behind that start. A stop
    /// report can still stop a job under its start: that start fails and
    /// counts towards the output's restart breaker. The live-playlist and
    /// progressive starts stop nothing, as upstream's, and take no lock.
    ///
    /// shortcut: a request without a play session locks its device, or one
    /// lock for those without a device, so it is not serialised with a play
    /// session's start that selects the same job; lock both when a client is
    /// seen mixing the two.
    async fn stop_play_session_jobs(
        &self,
        request: &HlsStreamRequest,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, ServiceError> {
        fn named(id: Option<&str>) -> Option<&str> {
            id.filter(|id| !id.trim().is_empty())
        }
        let play_session = named(request.play_session_id.as_deref());
        let device = named(request.device_id.as_deref());
        // The jobs the stop selects, as a lock key no playlist path is.
        let scope = match play_session {
            Some(id) => format!("play session {id}"),
            None => format!("device {}", device.unwrap_or_default()),
        }
        .to_ascii_lowercase();
        let starting = self.segment_locks.get(&scope).lock_owned().await;
        for job in self.manager.unfinished_jobs_of(device, play_session) {
            // Only an HLS job with its ffmpeg attached has segments to look at.
            let segments = (job.job_type == TranscodingJobType::Hls)
                .then(|| {
                    self.manager
                        .segment_extension(&job)
                        .zip(self.manager.segment_start_number(&job))
                })
                .flatten();
            match segments {
                Some((ext, start)) => {
                    self.kill_for_restart(&job, Path::new(&job.path), &ext, start)
                        .await?;
                }
                None => self.manager.supersede(&job).await,
            }
        }
        Ok(starting)
    }

    /// The transcode cache directory (`GetTranscodePath`), prepared on the
    /// blocking pool: the preparation walks the whole transcode tree.
    async fn transcode_dir(&self) -> Result<PathBuf, ServiceError> {
        Ok(PathBuf::from(
            ferrofin_traits::system::prepare_transcode_path_off_runtime(Arc::clone(&self.paths))
                .await?,
        ))
    }

    /// Resolves `file_name` inside the transcode cache, guarding traversal.
    ///
    /// Port of `HlsSegmentController.ValidateTranscodePath`: the resolved path must
    /// stay inside the transcode folder. `require_m3u8` additionally requires a
    /// `.m3u8` extension (the legacy playlist route). Returns the folder and the
    /// file, so a caller walks the folder once.
    async fn resolve_in_transcode_dir(
        &self,
        file_name: &str,
        require_m3u8: bool,
    ) -> Result<(PathBuf, PathBuf), ServiceError> {
        let dir = self.transcode_dir().await?;
        let candidate = dir.join(file_name);
        // Reject any name that escapes the transcode dir (`..`, absolute, etc.).
        let escapes = Path::new(file_name).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        });
        if escapes || !candidate.starts_with(&dir) {
            return Err(ServiceError::invalid_input("invalid segment"));
        }
        // A symlink inside the transcode directory may point outside it: resolve
        // the existing path and refuse anything whose target leaves the root.
        if let Ok(canonical_dir) = tokio::fs::canonicalize(&dir).await
            && let Ok(canonical_candidate) = tokio::fs::canonicalize(&candidate).await
            && !canonical_candidate.starts_with(&canonical_dir)
        {
            return Err(ServiceError::invalid_input("invalid segment"));
        }
        if require_m3u8
            && candidate
                .extension()
                .is_none_or(|e| !e.eq_ignore_ascii_case("m3u8"))
        {
            return Err(ServiceError::invalid_input("invalid segment"));
        }
        Ok((dir, candidate))
    }

    /// The current generation's copy of `path`, for the playlist or fMP4 init
    /// a reader asks for at the planner's canonical path. `None` when `path`
    /// already exists, is not one of those names, or no row names a generation.
    async fn generation_file(&self, path: &Path) -> Option<PathBuf> {
        let name = path.file_name()?.to_str()?;
        let output_id = if let Some(stem) = name.strip_suffix(".m3u8") {
            stem.to_owned()
        } else {
            Path::new(name)
                .file_stem()?
                .to_str()?
                .strip_suffix("-1")?
                .to_owned()
        };
        let canonical = path.parent()?.join(format!("{output_id}.m3u8"));
        let generation = self.manager.transcode_generation(&canonical).await?;
        let staging = Path::new(&generation.staging_dir);
        let candidate = staging.join(name);
        // The file must be a direct child of the generation directory.
        if candidate.parent() != Some(staging)
            || !staging.ends_with(TranscodeGeneration::directory_name(generation.fence))
        {
            return None;
        }
        if self.manager.has_transcode_ownership() {
            (tokio::fs::try_exists(&candidate).await.unwrap_or(false)).then_some(candidate)
        } else if tokio::fs::try_exists(path).await.unwrap_or(false) {
            None
        } else {
            (tokio::fs::try_exists(&candidate).await.unwrap_or(false)).then_some(candidate)
        }
    }

    /// The playlist lookup of `HlsSegmentController.GetHlsVideoSegmentLegacy`:
    /// the first file at the top of the transcode folder, in the order the
    /// directory lists them, whose extension is the segment's or `.m3u8` and
    /// whose path contains `playlist_id` (`OrdinalIgnoreCase`). Read on the
    /// blocking pool; an entry that cannot be read is skipped, as
    /// `IgnoreInaccessible` skips it.
    async fn find_legacy_playlist(
        dir: PathBuf,
        playlist_id: &str,
        segment: &Path,
    ) -> Result<Option<PathBuf>, ServiceError> {
        let needle = ordinal_ignore_case_key(playlist_id);
        let container = segment.extension().map(std::ffi::OsStr::to_owned);
        tokio::task::spawn_blocking(move || {
            for entry in std::fs::read_dir(&dir)? {
                let Ok(entry) = entry else { continue };
                let path = entry.path();
                let listed = path.extension().is_some_and(|e| {
                    e.eq_ignore_ascii_case("m3u8")
                        || container
                            .as_deref()
                            .is_some_and(|c| e.eq_ignore_ascii_case(c))
                });
                if listed
                    && ordinal_ignore_case_key(&path.to_string_lossy()).contains(&needle)
                    && path.is_file()
                {
                    return Ok(Some(path));
                }
            }
            Ok(None)
        })
        .await
        .map_err(|e| ServiceError::backend(format!("transcode folder scan task failed: {e}")))?
        .map_err(|e: std::io::Error| {
            ServiceError::backend(format!("list the transcode folder: {e}"))
        })
    }
}

#[async_trait]
impl<P, T, C, S> HlsStreamManager for HlsStreamManagerImpl<P, T, C, S>
where
    P: StreamStatePlanner,
    T: SegmentTranscoder,
    C: EncodingOptionsProvider,
    S: SessionReporter + 'static,
{
    async fn master_playlist(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<String, ServiceError> {
        // `GetMasterPlaylistInternal`: resolve the state (the plan), then
        // assemble the playlist from it. The trickplay lookup is the one async
        // collaborator the pure builder cannot own; it is skipped exactly when
        // upstream skips it (a live stream, or `enableTrickplay=false`).
        let (plan, _held) = self
            .plan_with_hold(request, is_audio, None, PlaylistKind::Vod)
            .await?;
        // `state.VideoRequest?.EnableTrickplay ?? false`: only a video-route
        // request lists trickplay — the audio master's DTO has no such flag.
        let trickplay_resolutions = if !plan.state.is_segmented_live_stream()
            && plan.state.is_input_video
            && request.enable_trickplay
        {
            self.trickplay_resolutions(request).await
        } else {
            Vec::new()
        };
        let ctx = MasterPlaylistContext {
            trickplay_resolutions,
        };
        Ok(build_master_playlist(&plan, request, &ctx))
    }

    async fn variant_playlist(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<String, ServiceError> {
        self.build_variant_playlist(request, is_audio).await
    }

    #[allow(clippy::too_many_lines)] // one ordered live-playlist resolve/start/serve path
    async fn live_playlist(&self, request: &HlsStreamRequest) -> Result<String, ServiceError> {
        // Port of `DynamicHlsController.GetLiveHlsStream`: the server never
        // generates this playlist. It resolves the state, starts an EVENT
        // transcode if `{OutputFilePath}.m3u8` does not exist yet (waiting for
        // `MinSegments` to land), and then serves the file ffmpeg wrote — only
        // rewriting the fMP4 init URI. A playlist left by an earlier VOD job
        // for the same session/output is served as-is (same upstream
        // behaviour: the file exists, so nothing starts).
        // Planned only to start the job: a reload of a playlist ffmpeg is
        // writing needs just its path (gl-1254).
        let (planned_playlist, segment_container) = self.planner.hls_output(request, false).await?;
        let playlist_key = planned_playlist.to_string_lossy().into_owned();
        self.manager.touch_cluster_activity(&planned_playlist).await;
        // ffmpeg writes the event playlist into the owner's generation staging
        // directory; read the generation the row names, else the planned path.
        let (mut playlist_path, generation) = self.owned_playlist(&planned_playlist).await;
        let generation_live = self
            .generation_status(&planned_playlist)
            .await
            .is_some_and(|(_, live)| live);
        // ffmpeg's stderr goes to the server log directory (upstream's
        // `LogDirectoryPath`), so every diagnostic below points the operator at
        // the directory `GET /System/Logs` lists rather than at a temp file.
        let log_dir = self.log_dir();

        // `OnTranscodeBeginRequest` … `OnTranscodeEndRequest` (the guard's
        // drop): marks this request an active consumer of an ALREADY-RUNNING
        // job, so the idle reaper leaves it alone while we read its playlist.
        // A job this request starts itself is not registered yet, so this
        // guard resolves to nothing for it: `start_ffmpeg` guards its own
        // startup wait, and the start branch takes a guard below for the
        // waits that follow it.
        // Ferrofin's guards are symmetric — upstream calls End without a
        // matching Begin when this request started the job, driving its
        // ActiveRequestCount to -1; that bug is deliberately not ported.
        let _request_guard = self
            .manager
            .begin_request_guard(&playlist_key, TranscodingJobType::Hls);

        if !tokio::fs::try_exists(&playlist_path).await.unwrap_or(false) {
            // `_transcodeManager.LockAsync(playlistPath)`: one starter per
            // playlist; a concurrent request re-checks under the lock.
            let lock = self.playlist_lock(&playlist_key);
            let _guard = lock.lock().await;
            if !tokio::fs::try_exists(&playlist_path).await.unwrap_or(false) {
                // The generation may have appeared while this request waited
                // for the playlist lock.
                playlist_path = self.served_playlist(&planned_playlist).await;
            }
            if !tokio::fs::try_exists(&playlist_path).await.unwrap_or(false) {
                // An event playlist is reloaded by the client on a timer, so a
                // source that keeps killing ffmpeg would otherwise turn every
                // reload into a fresh spawn — the same storm the segment path
                // guards against (ffmpeg writes the `.m3u8` only at the first
                // segment boundary, so a job that dies early leaves nothing to
                // find on the next request).
                if self.restart_breaker_open(&playlist_key) {
                    return Err(ServiceError::backend(format!(
                        "transcode for this stream died {RESTART_FAILURE_LIMIT}+ times in a row \
                         (source unreadable?); retrying after cooldown — see the \
                         FFmpeg.* logs in {}",
                        log_dir.display()
                    )));
                }
                // A playlist that does not exist yet needs a new job; the drain
                // starts none (HA-11).
                self.refuse_if_draining()?;
                let (initial_plan, initial_held) = self
                    .plan_with_hold(request, false, Some(0), PlaylistKind::Event)
                    .await?;
                // A takeover generation starts after the previous one's last
                // commit (D4): the event playlist's first segment is that
                // resume point, not 0 (or the old generation's RunStartSegment
                // on a gen-1 handoff/expiry). Re-plan at its playlist time so
                // an encoder never renumbers over published segments.
                let run_start = generation
                    .as_ref()
                    .map_or(0, |generation| resume_floor(generation, generation_live));
                let (plan, held, plan_segment) = if run_start > 0 {
                    let (start, ticks) =
                        self.resume_segment(request, &initial_plan, run_start).await;
                    let start = if start > 0 {
                        start
                    } else {
                        i32::try_from(run_start).unwrap_or(0)
                    };
                    let resume = HlsStreamRequest {
                        current_runtime_ticks: ticks,
                        ..request.clone()
                    };
                    let (plan, held) = self
                        .plan_with_hold(&resume, false, Some(start), PlaylistKind::Event)
                        .await?;
                    (plan, held.or(initial_held), start)
                } else {
                    (initial_plan, initial_held, 0)
                };
                debug_assert_eq!(plan.playlist_path, planned_playlist);
                debug_assert_eq!(plan.segment_container, segment_container);
                let (plan, held) = self
                    .acquire_resources(
                        plan,
                        held,
                        request,
                        false,
                        Some(plan_segment),
                        PlaylistKind::Event,
                    )
                    .await?;
                let state = self.labelled(&plan.state, request.item_id).await;
                let start = StartFfMpegRequest {
                    program: &self.ffmpeg_path,
                    state: &state,
                    output_path: &planned_playlist,
                    arguments: plan.arguments.clone(),
                    log_dir: log_dir.clone(),
                    working_dir: None,
                    env: plan.ffmpeg_env.clone(),
                    hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
                    enable_hardware_encoding: plan.encoding_options.enable_hardware_encoding,
                    user_id: request.user_id,
                    live_stream: held,
                };
                let mailbox = self.assignment_mailbox(request, "event", false, Some(plan_segment));
                let handle = match self
                    .manager
                    .start_ffmpeg_with_mailbox(&self.transcoder, start, mailbox)
                    .await
                {
                    Ok(handle) => handle,
                    Err(e) => return Err(self.failed_start(&playlist_key, e)),
                };
                self.manager.publish_segments_now().await;
                playlist_path = self.served_playlist(&planned_playlist).await;
                // The wait for `MinSegments` IS an active consumer: without
                // this mark the idle reaper kills the job we just started (its
                // ping timeout is 60s, and a slow software transcode can need
                // longer than that to produce them). `start_ffmpeg`'s own guard
                // ended when it returned, and the guard above found no job to
                // mark before it registered this one.
                let _start_guard = self
                    .manager
                    .begin_request_guard(&playlist_key, TranscodingJobType::Hls);
                if plan.min_segments > 0 {
                    self.wait_for_minimum_segment_count(&handle, &playlist_path, plan.min_segments)
                        .await;
                }
                if tokio::fs::try_exists(&playlist_path).await.unwrap_or(false) {
                    self.clear_restart_failures(&playlist_key);
                } else {
                    // ffmpeg died before its first segment boundary, so it never
                    // wrote the playlist: count it, and fail with the log path
                    // rather than a bare ENOENT.
                    let failures = self.record_restart_failure(&playlist_key);
                    return Err(ServiceError::backend(format!(
                        "transcode exited before writing the live playlist \
                         (consecutive failures: {failures}); see the FFmpeg.* logs in {}",
                        log_dir.display()
                    )));
                }
            }
        }

        self.manager.publish_segments_now().await;
        playlist_path = self.served_playlist(&planned_playlist).await;
        // Recompute after any start above: the new generation's RunStartSegment
        // is what makes its first segment a discontinuity for the client.
        let discontinuity_at = self
            .manager
            .transcode_generation(&planned_playlist)
            .await
            .filter(|generation| generation.run_start_segment > 0)
            .map(|generation| generation.run_start_segment);
        self.wait_for_served_playlist(&planned_playlist, &playlist_path)
            .await?;
        let text = tokio::fs::read_to_string(&playlist_path)
            .await
            .map_err(|e| {
                ServiceError::backend(format!(
                    "failed to read live playlist {} (see the FFmpeg.* logs in {}): {e}",
                    playlist_path.display(),
                    log_dir.display()
                ))
            })?;
        Ok(live_playlist_text(
            &text,
            &playlist_path,
            &segment_container,
            discontinuity_at,
        ))
    }

    async fn dynamic_segment(
        &self,
        request: &HlsStreamRequest,
        segment_id: i32,
        is_audio: bool,
    ) -> Result<ServedFile, ServiceError> {
        // Boxed: the segment resolver's future grew past the large-future lint
        // once the init path stopped nesting inside it.
        Box::pin(self.resolve_dynamic_segment(request, segment_id, is_audio)).await
    }

    async fn resolve_transcode_file(
        &self,
        file_name: &str,
        require_m3u8: bool,
        playlist_id: Option<&str>,
    ) -> Result<ServedFile, ServiceError> {
        let (dir, path) = self
            .resolve_in_transcode_dir(file_name, require_m3u8)
            .await?;
        // Segments are read from the generation the ownership row names
        // through `dynamic_segment`; the legacy playlist/init routes resolve
        // their file inside that generation too. On PostgreSQL a canonical
        // file never shadows the row's generation or stands in for a missing row.
        let owned = self.manager.has_transcode_ownership();
        let path = if owned {
            if let Some(path) = self.generation_file(&path).await {
                path
            } else if let Some((stem, index, segment_ext)) = parse_segment_file_name(&path) {
                let canonical = path.parent().map(|dir| dir.join(format!("{stem}.m3u8")));
                let resolved = match canonical {
                    Some(canonical) => {
                        self.manager
                            .resolve_committed_segment(&canonical, index, &segment_ext)
                            .await
                    }
                    None => None,
                };
                resolved.ok_or_else(|| ServiceError::not_found("transcode file not found"))?
            } else {
                return Err(ServiceError::not_found("transcode file not found"));
            }
        } else {
            self.generation_file(&path).await.unwrap_or(path)
        };
        // An owned legacy init request must be non-empty and have a committed
        // start segment, the same readiness rule as the dynamic init route.
        if owned
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains("-1."))
        {
            let ext = path
                .extension()
                .map_or_default(|ext| format!(".{}", ext.to_string_lossy()));
            let output_id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.strip_suffix("-1"))
                .map(ToOwned::to_owned);
            let canonical = output_id
                .zip(path.parent())
                .map(|(output_id, dir)| dir.join(format!("{output_id}.m3u8")));
            let Some(canonical) = canonical else {
                return Err(ServiceError::not_found("transcode file not found"));
            };
            let Some(generation) = self.manager.transcode_generation(&canonical).await else {
                return Err(ServiceError::not_found("transcode file not found"));
            };
            let Ok(start_idx) = i32::try_from(generation.run_start_segment) else {
                return Err(ServiceError::not_found("transcode file not found"));
            };
            if start_idx < 0 {
                return Err(ServiceError::not_found("transcode file not found"));
            }
            let playlist = Path::new(&generation.playlist_path);
            let start_segment = segment_file(playlist, start_idx, &ext);
            if !self
                .init_ready(&canonical, &path, &start_segment, start_idx, &ext)
                .await
            {
                return Err(ServiceError::not_found("transcode file not found"));
            }
        }
        // `GetHlsVideoSegmentLegacy` serves only beside the playlist it names.
        let playlist = match playlist_id {
            Some(id) => {
                if let Some(playlist) = Self::find_legacy_playlist(dir.clone(), id, &path).await? {
                    playlist
                } else {
                    let generation_dir = path
                        .parent()
                        .map(Path::to_path_buf)
                        .ok_or_else(|| ServiceError::not_found("Hls segment not found."))?;
                    Self::find_legacy_playlist(generation_dir, id, &path)
                        .await?
                        .ok_or_else(|| ServiceError::not_found("Hls segment not found."))?
                }
            }
            None => path.clone(),
        };
        // `GetFileResult`: `OnTranscodeBeginRequest` on the playlist before the
        // file is opened, ended by `Response.OnCompleted`, so the observer rides
        // the response body, and a poll for a segment not written yet still
        // restamps the job as it drops. A client driving playback through the
        // legacy `hls` routes would otherwise never touch `last_activity`, and
        // unless it also sent playback-progress pings the idle reaper killed
        // its ffmpeg 60s in, mid-playback. The legacy *audio* route serves
        // without it upstream; sharing it here is a deliberate,
        // response-invisible superset (it can only stop a reap of a job a
        // client is actively consuming).
        let progress = self
            .manager
            .request_progress_for_file(&playlist, TranscodingJobType::Hls);
        // `Path::exists` off the runtime worker: `false` on any error, as before.
        // Upstream's `PhysicalFile` throws `FileNotFoundException`, a 404.
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Err(ServiceError::not_found("transcode file not found"));
        }
        if let Some(output_id) = output_id_for_transcode_path(&path) {
            self.manager.touch_cluster_activity_id(&output_id).await;
        }
        let ext = path
            .extension()
            .map_or_default(|e| format!(".{}", e.to_string_lossy()));
        let mut file = served(&path, &ext);
        file.progress = progress;
        Ok(file)
    }

    async fn transcode_stream(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<ServedFile, ServiceError> {
        Box::pin(self.transcode_stream_inner(request, is_audio, None)).await
    }

    async fn transcode_stream_with_range(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
        range_start: Option<u64>,
    ) -> Result<ServedFile, ServiceError> {
        Box::pin(self.transcode_stream_inner(request, is_audio, range_start)).await
    }

    async fn stop_encoding(&self, request: &HlsStreamRequest) -> Result<(), ServiceError> {
        let device = request.device_id.as_deref().unwrap_or_default();
        self.manager
            .stop_transcoding_jobs(device, request.play_session_id.as_deref())
            .await;
        Ok(())
    }

    async fn stop_encoding_awaiting_deletion(
        &self,
        request: &HlsStreamRequest,
    ) -> Result<(), ServiceError> {
        use ferrofin_traits::media_encoding::TranscodeManager as _;
        let device = request.device_id.as_deref().unwrap_or_default();
        self.manager
            .kill_transcoding_jobs(device, request.play_session_id.as_deref(), true)
            .await
    }

    async fn ping_transcoding_job(
        &self,
        play_session_id: &str,
        is_user_paused: Option<bool>,
    ) -> Result<(), ServiceError> {
        use ferrofin_traits::media_encoding::TranscodeManager as _;
        self.manager
            .ping_transcoding_job(play_session_id, is_user_paused)
            .await
    }

    async fn get_transcoding_job(
        &self,
        play_session_id: &str,
    ) -> Result<Option<TranscodingJobHandle>, ServiceError> {
        use ferrofin_traits::media_encoding::TranscodeManager as _;
        self.manager
            .get_transcoding_job_by_session(play_session_id)
            .await
    }

    fn begin_draining(&self) {
        self.draining
            .store(true, std::sync::atomic::Ordering::Release);
    }

    async fn stop_local_transcodes_for_drain(&self) {
        self.manager.stop_local_transcodes_for_drain().await;
    }

    async fn flush_transcode_ownership(&self) {
        self.manager.flush_ownership().await;
    }

    async fn finish_drain(&self) {
        self.manager.finish_drain().await;
    }

    async fn shutdown(&self) {
        self.manager.shutdown().await;
    }
}

impl<P, T, C, S> HlsStreamManagerImpl<P, T, C, S>
where
    P: StreamStatePlanner,
    T: SegmentTranscoder,
    C: EncodingOptionsProvider,
    S: SessionReporter + 'static,
{
    /// Waits until the playlist ffmpeg is writing lists at least
    /// `min_segments` `#EXTINF:` entries, or the job exits.
    ///
    /// Port of `HlsHelpers.WaitForMinimumSegmentCount`, whose loop is cancelled
    /// by the job's own token: upstream re-reads the playlist every 100 ms;
    /// here the re-read is event-driven — wait for the next segment *file*
    /// (index = the count listed so far) through the manager's inotify-backed
    /// [`TranscodeManagerImpl::wait_for_segment`], which also returns the
    /// moment the job is gone (a short clip never reaches three segments).
    async fn wait_for_minimum_segment_count(
        &self,
        handle: &ferrofin_traits::media_encoding::TranscodingJobHandle,
        playlist_path: &Path,
        min_segments: i32,
    ) {
        tracing::debug!(
            playlist = %playlist_path.display(),
            min_segments,
            "waiting for segments in live playlist"
        );
        // The segment index each wait targets. It only ever moves forward, so a
        // segment already on disk cannot satisfy the wait twice: without that,
        // a job that wrote segment 0 and then died (or one whose playlist
        // ffmpeg never rewrote) would spin here forever.
        let mut next_index = 0;
        let deadline = tokio::time::Instant::now() + MIN_SEGMENT_WAIT_TIMEOUT;
        loop {
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    playlist = %playlist_path.display(),
                    min_segments,
                    timeout_secs = MIN_SEGMENT_WAIT_TIMEOUT.as_secs(),
                    "live playlist did not reach its minimum segment count in time; \
                     serving what the transcode has written so far"
                );
                return;
            }
            let count = count_playlist_segments(playlist_path).await;
            if count >= min_segments {
                tracing::debug!(
                    playlist = %playlist_path.display(),
                    min_segments,
                    "finished waiting for segments in live playlist"
                );
                return;
            }
            let target = count.max(next_index);
            // Waiting for a segment the playlist has not caught up with yet
            // (`next_index > count`) could over-wait a whole further segment if
            // ffmpeg rewrites the `.m3u8` a moment after the rename, so that
            // one is bounded by the playlist re-read cadence — upstream polls
            // the playlist on exactly this interval. Waiting for a segment the
            // playlist is genuinely behind is unbounded, keeping the
            // event-driven path free of the per-poll watcher churn (a fresh
            // inotify watch per call).
            let wait = self.manager.wait_for_segment(handle, playlist_path, target);
            // Both branches are bounded by the overall deadline — an
            // alive-but-hung ffmpeg (a stalled network read never exits, so
            // `wait_for_segment` would never return) must not hold the request
            // open, and the un-timed branch is exactly the one it takes.
            let over_wait_risk = next_index > count;
            let until = if over_wait_risk {
                deadline.min(tokio::time::Instant::now() + MIN_SEGMENT_POLL_INTERVAL)
            } else {
                deadline
            };
            let produced = match tokio::time::timeout_at(until, wait).await {
                Ok(produced) => produced,
                // The short re-read tick elapsed: re-read the playlist and wait
                // again. The overall deadline is re-checked at the top of the
                // loop, which logs and serves what exists.
                Err(_elapsed) => continue,
            };
            if !produced {
                // The job exited without producing it — upstream's loop is
                // cancelled by the job's token at the same point. Whatever it
                // wrote is the whole playlist.
                return;
            }
            next_index = target.saturating_add(1);
            // The segment landed; ffmpeg rewrites the playlist right after.
            tokio::time::sleep(MIN_SEGMENT_POLL_INTERVAL).await;
        }
    }
}

/// The playlist tag introducing a segment, as
/// `HlsHelpers.WaitForMinimumSegmentCount` matches it (case-insensitively).
const EXTINF_TAG: &[u8] = b"#EXTINF:";

/// Whether `line` contains [`EXTINF_TAG`], ASCII-case-insensitively, without
/// allocating (the playlist is re-read on every poll).
fn contains_extinf(line: &str) -> bool {
    line.as_bytes()
        .windows(EXTINF_TAG.len())
        .any(|window| window.eq_ignore_ascii_case(EXTINF_TAG))
}

/// The number of `#EXTINF:` entries in the playlist at `path` (0 when it
/// cannot be read yet — ffmpeg may still be creating it). Port of the counting
/// half of `HlsHelpers.WaitForMinimumSegmentCount`, whose read likewise
/// tolerates a file being written concurrently.
async fn count_playlist_segments(path: &Path) -> i32 {
    let Ok(text) = tokio::fs::read_to_string(path).await else {
        return 0;
    };
    let count = text
        .lines()
        .filter(|line| line.len() >= EXTINF_TAG.len() && contains_extinf(line))
        .count();
    i32::try_from(count).unwrap_or(i32::MAX)
}

/// The live playlist text to serve. Port of `HlsHelpers.GetLivePlaylistText`:
/// the file ffmpeg wrote, with — for fMP4 — the bare init-segment URI
/// (`{stem}-1.mp4`, ffmpeg's `-hls_fmp4_init_filename`) rewritten to the
/// `hls/{stem}/{stem}-1.mp4` route the segments already use via
/// `-hls_base_url`.
///
/// When `discontinuity_at` names this generation's first segment, a
/// `#EXT-X-DISCONTINUITY` is inserted before the playlist's first segment: the
/// generation restarted the encoder after a takeover, so the client must reset
/// its decoder and re-read `#EXT-X-MAP` (design section 8.2). It is inserted on
/// every serve, never written to the file, so it appears once.
fn live_playlist_text(
    text: &str,
    playlist_path: &Path,
    segment_container: &str,
    discontinuity_at: Option<i64>,
) -> String {
    let text = if is_mp4_segment_container(segment_container) {
        let stem = playlist_path
            .file_stem()
            .map_or_default(|s| s.to_string_lossy().into_owned());
        let init_file_name = format!("{stem}-1.mp4");
        let routed_init = format!("hls/{stem}/{init_file_name}");
        text.replace(&init_file_name, &routed_init)
    } else {
        text.to_owned()
    };
    match discontinuity_at {
        Some(boundary) => with_discontinuity(&text, boundary),
        None => text,
    }
}

/// The resume floor of a generation for planning a new encoder (an init or a
/// live playlist): a non-live row is taken over at the next writable segment
/// (`max(RunStartSegment, CompletedSegment + 1)`; a handoff row has
/// `CompletedSegment == HandoffSegment`), while a live generation keeps its
/// own first segment.
fn resume_floor(generation: &TranscodeGeneration, live: bool) -> i64 {
    if live {
        generation.run_start_segment
    } else {
        generation
            .run_start_segment
            .max(generation.completed_segment + 1)
    }
}

/// The stale-segment floor: a missing segment below the generation's next
/// writable number (its last committed + 1) is a 404, never a restart that
/// rewrites published numbers (D4).
fn segment_floor(generation: &TranscodeGeneration) -> i64 {
    generation
        .run_start_segment
        .max(generation.completed_segment + 1)
}

/// The output id a legacy transcode file belongs to: a playlist stem, an init
/// `{stem}-1.{ext}`, or a `{stem}{index}.{ext}` segment.
fn output_id_for_transcode_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u8"))
    {
        return Some(stem.to_owned());
    }
    if let Some(base) = stem.strip_suffix("-1") {
        return Some(base.to_owned());
    }
    if let Some((stem, _, _)) = parse_segment_file_name(path) {
        return Some(stem);
    }
    Some(stem.to_owned())
}

/// The `#EXTINF:` tag as text (the byte constant above is for the hot poll).
const EXTINF_TAG_STR: &str = "#EXTINF:";

/// `text` with `#EXT-X-DISCONTINUITY` before its first segment, when that
/// segment is at or past `boundary` (a generation that resumed there) and the
/// tag is not already there.
fn with_discontinuity(text: &str, boundary: i64) -> String {
    let first = first_segment_index(text);
    if first.is_none_or(|index| index < boundary) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 24);
    let mut first_segment_seen = false;
    let mut previous = "";
    for line in text.lines() {
        if !first_segment_seen && line.starts_with(EXTINF_TAG_STR) {
            first_segment_seen = true;
            if !previous.eq_ignore_ascii_case("#EXT-X-DISCONTINUITY") {
                out.push_str("#EXT-X-DISCONTINUITY\n");
            }
        }
        out.push_str(line);
        out.push('\n');
        if !line.trim().is_empty() {
            previous = line;
        }
    }
    out
}

/// The index in the first segment URI of `text` (`{stem}{n}.{ext}`), if it has
/// one: an init (`{stem}-1.mp4`) or a playlist without segments has none.
fn first_segment_index(text: &str) -> Option<i64> {
    let mut after_extinf = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if after_extinf && !line.starts_with('#') {
            let uri = line.split(['?', '#']).next().unwrap_or(line);
            let stem = uri.rsplit('/').next()?;
            let stem = stem.rsplit_once('.').map_or(stem, |(stem, _)| stem);
            let digits_start = stem.trim_end_matches(|c: char| c.is_ascii_digit()).len();
            return stem[digits_start..].parse().ok();
        }
        if line.starts_with(EXTINF_TAG_STR) {
            after_extinf = true;
        }
    }
    None
}

/// The on-disk path of segment `index` for `playlist` (`GetSegmentPath`).
/// The media time (ticks) a progressive Range byte offset corresponds to on
/// takeover, from the planned output bitrate, else the runtime fraction of the
/// old file, else a conservative 5 Mbit/s fallback. Never negative; bounded by
/// the known runtime when there is one.
fn progressive_resume_ticks(plan: &TranscodePlan, old_length: u64, start: u64) -> i64 {
    let state = &plan.state;
    let bitrate = i64::from(state.output_video_bitrate.unwrap_or(0).max(0))
        + i64::from(state.output_audio_bitrate.unwrap_or(0).max(0));
    let ticks = if bitrate > 0 {
        i64::try_from(start)
            .unwrap_or(i64::MAX / 8)
            .saturating_mul(8)
            .saturating_mul(10_000_000)
            / bitrate
    } else if let Some(runtime) = state.run_time_ticks.filter(|runtime| *runtime > 0)
        && old_length > 0
    {
        runtime.saturating_mul(i64::try_from(start.min(old_length)).unwrap_or(i64::MAX))
            / i64::try_from(old_length).unwrap_or(1)
    } else {
        i64::try_from(start)
            .unwrap_or(i64::MAX / 8)
            .saturating_mul(8)
            .saturating_mul(10_000_000)
            / 5_000_000
    };
    match state.run_time_ticks.filter(|runtime| *runtime > 0) {
        Some(runtime) => ticks.clamp(0, runtime),
        None => ticks.max(0),
    }
}

fn segment_file(playlist: &Path, index: i32, extension: &str) -> PathBuf {
    let folder = playlist.parent().unwrap_or_else(|| Path::new(""));
    let stem = playlist
        .file_stem()
        .map_or_default(|s| s.to_string_lossy().into_owned());
    folder.join(format!("{stem}{index}{extension}"))
}

/// The on-disk path of the fMP4 init segment (`{stem}-1{ext}`) for `playlist` —
/// the header ffmpeg writes via `-hls_fmp4_init_filename` and the `#EXT-X-MAP`
/// URI references.
fn init_segment_file(playlist: &Path, extension: &str) -> PathBuf {
    segment_file(playlist, -1, extension)
}

/// The variant playlist's generator request for `request` under `plan`
/// (`GetVariantPlaylistInternal`'s `CreateMainPlaylistRequest`).
fn main_playlist_request(
    request: &HlsStreamRequest,
    plan: &TranscodePlan,
) -> CreateMainPlaylistRequest {
    let media_source_id = request
        .media_source_id
        .as_deref()
        .and_then(|s| uuid::Uuid::parse_str(s).ok());
    CreateMainPlaylistRequest::new(
        media_source_id,
        plan.media_path.clone(),
        plan.segment_length_ms,
        plan.run_time_ticks,
        plan.segment_container.clone(),
        "hls1/main/",
        request.query_string.clone(),
        plan.is_remuxing_video,
    )
}

/// The index and start of the segment containing `ticks`, given each
/// segment's start (see [`segment_start_ticks`]): the last segment for an
/// offset past the end, `(0, 0)` for an empty playlist. Used to start the fMP4
/// init transcode where a resuming client will actually play, so the cached
/// init matches the seek-offset segments.
fn segment_containing(starts: &[i64], ticks: i64) -> (i32, i64) {
    let index = starts
        .partition_point(|&start| start <= ticks)
        .saturating_sub(1);
    match (i32::try_from(index), starts.get(index)) {
        (Ok(index), Some(&start)) => (index, start),
        _ => (0, 0),
    }
}

/// The progress front of the running job for `playlist` that writes from
/// segment `start` (its `-start_number`): the last segment of the unbroken run
/// of `{stem}{n}{ext}` files from the lowest one at or past `start`. `None`
/// while the job is still encoding `start` (below). Used to decide whether a
/// segment or fMP4 init request is a read-ahead (wait) or a seek (evict +
/// restart).
///
/// Port of `GetCurrentTranscodingIndex`, which takes the newest file by
/// `LastWriteTimeUtc`; a deliberate divergence. Killed jobs leave their
/// segments behind, so the highest index on disk is often not the running
/// job's (gl-52), and the newest-file test is unreliable where mtimes are
/// coarse (some filesystems, NFS): a killed job's last segment and its
/// replacement's first are written within the same second. A segment below
/// `start` or past a gap in the run is an earlier job's. Leftovers that adjoin
/// the run count toward its front: the job writes over them before it reaches
/// anything past them, so a request there waits rather than restarts.
///
/// The job is still encoding `start` until its file is finished on disk: the
/// hls muxer holds a segment in memory and writes it out, as a `.tmp` it then
/// renames, only once the segment is finished (gl-1520). The run can begin past
/// `start` once rolling deletion removed the job's first segments, but it does
/// so only up to one the job has served (`served`: whether it has served a
/// segment at or past `start`), so until then anything else at or past `start`
/// is an earlier job's. Blocking: an async caller runs it on the blocking pool.
fn current_transcoding_index(playlist: &Path, ext: &str, start: i32, served: bool) -> Option<i32> {
    let entries = segment_entries(playlist, ext).ok()?;
    if !served
        && !entries
            .iter()
            .any(|&(index, being_written, _)| index == start && !being_written)
    {
        return None;
    }
    // `-hls_flags temp_file`: a `.tmp` being written out counts, as does one a
    // job killed hard left behind.
    let indices: std::collections::BTreeSet<i32> = entries
        .into_iter()
        .map(|(index, _, _)| index)
        .filter(|&index| index >= start)
        .collect();
    let mut front = *indices.first()?;
    while let Some(next) = front.checked_add(1).filter(|next| indices.contains(next)) {
        front = next;
    }
    Some(front)
}

/// Every `{stem}{n}{ext}` segment of `playlist` in its folder, finished or a
/// `{stem}{n}{ext}.tmp` being written out: its index, whether it is the `.tmp`, and
/// its entry. An error when the folder cannot be read. Blocking.
fn segment_entries(
    playlist: &Path,
    ext: &str,
) -> std::io::Result<Vec<(i32, bool, std::fs::DirEntry)>> {
    let (Some(folder), Some(stem)) = (playlist.parent(), playlist.file_stem()) else {
        return Ok(Vec::new());
    };
    let stem = stem.to_string_lossy().into_owned();
    let suffix = if ext.starts_with('.') {
        ext.to_owned()
    } else {
        format!(".{ext}")
    };
    let entries = std::fs::read_dir(folder)?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let (name, in_progress) = name
                .strip_suffix(".tmp")
                .map_or((name, false), |name| (name, true));
            let index = name
                .strip_prefix(&stem)?
                .strip_suffix(&suffix)?
                .parse::<i32>()
                .ok()?;
            Some((index, in_progress, entry))
        })
        .collect();
    Ok(entries)
}

/// What tells one write of a segment file from the next: its length and
/// modification time.
type SegmentWrite = (u64, Option<std::time::SystemTime>);

/// The segment files of the job writing from `start`, keyed by index and
/// whether the file is a `.tmp` being written out, each with its [`SegmentWrite`].
type SegmentWrites = std::collections::BTreeMap<(i32, bool), SegmentWrite>;

/// The [`SegmentWrites`] of the job writing from `start`. An error when the
/// folder cannot be read. Blocking.
fn segment_writes(playlist: &Path, ext: &str, start: i32) -> std::io::Result<SegmentWrites> {
    let writes = segment_entries(playlist, ext)?
        .into_iter()
        .filter(|&(index, _, _)| index >= start)
        .filter_map(|(index, in_progress, entry)| {
            let meta = entry.metadata().ok()?;
            Some(((index, in_progress), (meta.len(), meta.modified().ok())))
        })
        .collect();
    Ok(writes)
}

/// `DynamicHlsController.DeleteFile` gives up after this many attempts (its
/// `retryCount >= 5` guard).
const DELETE_FILE_ATTEMPTS: u32 = 5;

/// `DynamicHlsController.DeleteFile`'s `Task.Delay(100)` before each retry.
const DELETE_FILE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);

/// The segment a seek restart's killed job was encoding: the `q` exit
/// finalises it, cut short, under its normal name, and every later request
/// would serve it as complete (gl-1396). Port of `GetDynamicSegment`'s
/// `DeleteLastFile`, which takes the newest file by mtime; this takes the
/// highest segment the job finished since `before`, its [`segment_writes`]
/// just before the kill, because where mtimes are coarse the newest file can
/// be an earlier job's (gl-52). A job killed hard (no exit within the `q`
/// timeout) still has the `.tmp` after that segment, which is then whole, and
/// there is none. Blocking.
fn cut_short_segment(
    playlist: &Path,
    ext: &str,
    start: i32,
    before: std::io::Result<SegmentWrites>,
) -> Option<PathBuf> {
    let (before, after) = match (before, segment_writes(playlist, ext, start)) {
        (Ok(before), Ok(after)) => (before, after),
        (Err(error), _) | (_, Err(error)) => {
            tracing::warn!(
                path = %playlist.display(),
                %error,
                "cannot list a killed transcode's segments; one it cut short may be served short"
            );
            return None;
        }
    };
    let written: Vec<(i32, bool)> = after
        .into_iter()
        .filter(|(key, write)| before.get(key) != Some(write))
        .map(|(key, _)| key)
        .collect();
    let index = written
        .iter()
        .filter(|&&(_, in_progress)| !in_progress)
        .map(|&(index, _)| index)
        .max()?;
    (!written.contains(&(index.saturating_add(1), true)))
        .then(|| segment_file(playlist, index, ext))
}

/// Deletes a seek restart's cut-short segment at `path`, retrying as
/// `DynamicHlsController.DeleteFile` does: [`DELETE_FILE_RETRY_DELAY`] after an
/// `IOException`, at most [`DELETE_FILE_ATTEMPTS`] attempts (upstream also
/// waits once after the last, for nothing), and no retry for access denied
/// (.NET's `UnauthorizedAccessException`). Upstream logs every
/// failed attempt at Error; here one that will be retried is a `warn!` and
/// only the last an `error!` (LOGGING.md rules 1 and 2).
async fn delete_cut_short_segment(path: &Path) {
    for attempt in 1..=DELETE_FILE_ATTEMPTS {
        tracing::debug!(path = %path.display(), attempt, "deleting a killed transcode's cut-short segment");
        match tokio::fs::remove_file(path).await {
            // `File.Delete` succeeds on a file already gone.
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error)
                if attempt < DELETE_FILE_ATTEMPTS
                    && error.kind() != std::io::ErrorKind::PermissionDenied =>
            {
                tracing::warn!(
                    path = %path.display(),
                    attempt,
                    %error,
                    "deleting a killed transcode's cut-short segment failed; retrying"
                );
                tokio::time::sleep(DELETE_FILE_RETRY_DELAY).await;
            }
            Err(error) => {
                tracing::error!(
                    path = %path.display(),
                    attempt,
                    %error,
                    "deleting a killed transcode's cut-short segment failed; it is served short"
                );
                return;
            }
        }
    }
}

/// Whether the fMP4 init at `init` is complete: ffmpeg fills it in the flush
/// that finishes `start_segment`, so the start segment's (renamed, final) file
/// existing implies the init was written and closed; the size check is only a
/// guard against a stale empty file from a job that died at its header. Both
/// stats run in one hop on the blocking pool, never inline on a runtime worker
/// (gl-1378); a hop that fails reads as incomplete.
async fn init_is_complete(init: &Path, start_segment: &Path) -> bool {
    let (init, start_segment) = (init.to_path_buf(), start_segment.to_path_buf());
    tokio::task::spawn_blocking(move || start_segment.exists() && init_file_has_data(&init))
        .await
        .unwrap_or(false)
}

/// [`init_file_has_data`] on the blocking pool (gl-1378).
async fn init_has_data(init: &Path) -> bool {
    let init = init.to_path_buf();
    tokio::task::spawn_blocking(move || init_file_has_data(&init))
        .await
        .unwrap_or(false)
}

/// Whether the fMP4 init at `init` exists and is not empty. A blocking `stat`.
fn init_file_has_data(init: &Path) -> bool {
    std::fs::metadata(init).is_ok_and(|m| m.len() > 0)
}

/// Whether a segment request, or an fMP4 init request for its start segment,
/// should wait on the running job, which writes from segment `start`, rather
/// than kill and restart it (`GetDynamicSegment`'s current-index decision).
/// `current` is the job's front ([`current_transcoding_index`]).
///
/// `None` (nothing of the job's on disk yet) means it is still encoding
/// segment `start`: a client retry of that first encode must not
/// kill a healthy job (the cast-receiver kill/restart storm). Wait when the
/// request is at or at most [`SEGMENT_WAIT_GAP`] ahead of the front (upstream
/// also waits on `segment_id == current`). Behind it, which includes a segment
/// before `start` that the job never writes, or further ahead, is a real seek →
/// restart.
fn should_wait_for_running_job(start: i32, current: Option<i32>, segment_id: i32) -> bool {
    let front = current.unwrap_or(start);
    segment_id >= front && segment_id - front <= SEGMENT_WAIT_GAP
}

/// Parses `{stem}{index}{ext}` (e.g. `out12.ts`, `abc123.mp4`) into the
/// playlist stem, segment index and `.ext`.
fn parse_segment_file_name(path: &Path) -> Option<(String, i32, String)> {
    let name = path.file_name()?.to_str()?;
    let dot = name.rfind('.')?;
    let (stem_and_index, ext) = name.split_at(dot);
    let digits = stem_and_index
        .bytes()
        .rev()
        .take_while(u8::is_ascii_digit)
        .count();
    if digits == 0 || digits == stem_and_index.len() {
        return None;
    }
    let (stem, index) = stem_and_index.split_at(stem_and_index.len() - digits);
    Some((stem.to_owned(), index.parse().ok()?, ext.to_owned()))
}

/// Builds a [`ServedFile`] for `path`, choosing the MIME type from `ext`.
fn served(path: &Path, ext: &str) -> ServedFile {
    let content_type = mime_for_extension(ext).to_owned();
    ServedFile {
        path: path.to_string_lossy().into_owned(),
        content_type,
        progress: None,
        progressive_range: None,
    }
}

/// The MIME type for a served file extension.
///
/// Port of the `MimeTypes.GetMimeType` results the streaming controllers use for
/// the HLS artifacts (playlist + the common segment containers).
fn mime_for_extension(ext: &str) -> &'static str {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "m3u8" => HLS_PLAYLIST_MIME,
        "ts" => "video/mp2t",
        "mp4" | "m4s" => "video/mp4",
        "aac" => "audio/aac",
        "mp3" => "audio/mpeg",
        _ => ferrofin_model::net::mime_types::get_mime_type(&format!("file{ext}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dynamic_hls_playlist_generator::KeyframeExtractor;
    use ferrofin_mediaencoding::TranscodeDisplayNames;
    use ferrofin_mediaencoding::transcoding::{
        FakeScript, FakeSegmentTranscoder, NoopSessionReporter, TranscodeLimits,
    };
    use ferrofin_mediaencoding::{BaseEncodingJobOptions, EncodingJobInfo};
    use ferrofin_model::dto::MediaSourceInfo;
    use std::sync::Mutex;

    /// A fake [`ServerApplicationPaths`] with a fixed transcode directory.
    struct FakePaths {
        transcode: String,
    }

    impl ServerApplicationPaths for FakePaths {
        fn root_folder_path(&self) -> String {
            String::new()
        }
        fn default_user_views_path(&self) -> String {
            String::new()
        }
        fn people_path(&self) -> String {
            String::new()
        }
        fn genre_path(&self) -> String {
            String::new()
        }
        fn music_genre_path(&self) -> String {
            String::new()
        }
        fn studio_path(&self) -> String {
            String::new()
        }
        fn year_path(&self) -> String {
            String::new()
        }
        fn artists_path(&self) -> String {
            String::new()
        }
        fn user_configuration_directory_path(&self) -> String {
            String::new()
        }
        fn internal_metadata_path(&self) -> String {
            String::new()
        }
        fn program_data_path(&self) -> String {
            String::new()
        }
        fn web_path(&self) -> String {
            String::new()
        }
        fn data_path(&self) -> String {
            String::new()
        }
        fn image_cache_path(&self) -> String {
            String::new()
        }
        fn cache_path(&self) -> String {
            String::new()
        }
        fn log_directory_path(&self) -> String {
            String::new()
        }
        fn transcode_path(&self) -> String {
            self.transcode.clone()
        }
    }

    /// Records each `(is_audio, segment_id, kind)` the fake planner was asked to plan.
    type PlanCalls = Arc<Mutex<Vec<(bool, Option<i32>, PlaylistKind)>>>;

    /// A fake planner writing its playlist under `dir`, with the recorded request.
    struct FakePlanner {
        dir: PathBuf,
        segment_container: String,
        requests: PlanCalls,
        /// Whether the plan copies the video (the keyframe-playlist path).
        remux: bool,
        /// Each plan's segment and the `runtimeTicks` its request carried.
        runtime_ticks: PlanTicks,
        /// Overrides the plan's total runtime (None = 60 s; Some(0) = live).
        run_time_ticks_override: Option<i64>,
        /// How often the manager asked for display names.
        labels: std::sync::atomic::AtomicUsize,
        /// The channel's tuner, when the item is a channel.
        tuner: Option<FakeTuner>,
        /// Held by a test to park a start where it asks for display names:
        /// after it stopped its play session's jobs, before it registers its own.
        label_gate: tokio::sync::Mutex<()>,
    }

    /// A tuner of one channel. Every open of it has the same id, as the real
    /// one's, and counts one viewer.
    #[derive(Clone, Default)]
    struct FakeTuner {
        /// The streams it serves at once; 0 is no limit.
        limit: usize,
        /// The wait the opened source asks for before ffmpeg starts.
        buffer_ms: Option<i32>,
        /// Its viewers now.
        viewers: Arc<std::sync::atomic::AtomicUsize>,
        /// How often it was opened.
        opened: Arc<std::sync::atomic::AtomicUsize>,
        /// What the last plan read: the live stream's id, or the tuner itself.
        read: Arc<Mutex<Option<String>>>,
    }

    impl FakeTuner {
        /// One somebody else watches the channel on.
        fn watched() -> Self {
            let tuner = Self::default();
            tuner.viewers.store(1, std::sync::atomic::Ordering::SeqCst);
            tuner
        }

        /// `resolve_media_source`: the stream opened for the start or named by
        /// the client, else the channel's own source, which requires opening.
        fn source(&self, request: &HlsStreamRequest) -> MediaSourceInfo {
            let id =
                (request.opened_live_stream_id.clone()).or_else(|| request.live_stream_id.clone());
            assert!(id.is_none() || self.open_now() > 0, "reads a closed stream");
            self.read.lock().unwrap().clone_from(&id);
            MediaSourceInfo {
                requires_opening: true,
                open_token: id.is_none().then(|| "channel".to_owned()),
                buffer_ms: id.is_some().then_some(self.buffer_ms).flatten(),
                live_stream_id: id,
                ..MediaSourceInfo::default()
            }
        }

        fn open_now(&self) -> usize {
            self.viewers.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn opened(&self) -> usize {
            self.opened.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Waits out the closes, which run on tasks of their own, until only
        /// `viewers` are left.
        async fn left_with(&self, viewers: usize) {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while self.open_now() > viewers {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the tuner was left open");
        }
    }

    impl FakePlanner {
        /// The stem of the output `request` plans: one per `VideoCodec` list,
        /// as the real planner's output id varies with the shape (gl-860).
        fn stem(request: &HlsStreamRequest) -> String {
            request
                .video_codec
                .as_ref()
                .map_or_else(|| "out".to_owned(), |codec| format!("out-{codec}"))
        }
    }

    #[async_trait]
    impl StreamStatePlanner for FakePlanner {
        async fn plan(
            &self,
            request: &HlsStreamRequest,
            is_audio: bool,
            segment_id: Option<i32>,
            kind: PlaylistKind,
        ) -> Result<TranscodePlan, ServiceError> {
            self.requests
                .lock()
                .unwrap()
                .push((is_audio, segment_id, kind));
            self.runtime_ticks
                .lock()
                .unwrap()
                .push((segment_id, request.current_runtime_ticks));
            let extension = if kind == PlaylistKind::Progressive {
                "ts"
            } else {
                "m3u8"
            };
            let playlist = self
                .dir
                .join(format!("{}.{extension}", Self::stem(request)));
            let run_time_ticks = self.run_time_ticks_override.unwrap_or(60 * 10_000_000);
            let state = EncodingJobInfo {
                display: TranscodeDisplayNames::default(),
                base_request: BaseEncodingJobOptions {
                    live_stream_id: request.live_stream_id.clone(),
                    ..BaseEncodingJobOptions::default()
                },
                video_stream: None,
                audio_stream: None,
                subtitle_stream: None,
                media_source: self
                    .tuner
                    .as_ref()
                    .map_or_else(MediaSourceInfo::default, |tuner| tuner.source(request)),
                output_video_codec: None,
                output_audio_codec: None,
                output_video_bitrate: None,
                output_audio_bitrate: None,
                output_audio_channels: None,
                output_container: None,
                output_file_path: playlist.to_string_lossy().into_owned(),
                input_container: None,
                is_input_video: true,
                subtitle_delivery_method: ferrofin_model::dlna::SubtitleDeliveryMethod::Encode,
                trimmed_subtitle_path: None,
                transcode_reasons: ferrofin_model::session::TranscodeReasons::empty(),
                run_time_ticks: Some(run_time_ticks),
                transcoding_type: if kind == PlaylistKind::Progressive {
                    TranscodingJobType::Progressive
                } else {
                    TranscodingJobType::Hls
                },
                supported_video_codecs: Vec::new(),
                supported_audio_codecs: Vec::new(),
                supported_subtitle_codecs: Vec::new(),
                segment_length_secs: 6,
                wait_for_path: (kind == PlaylistKind::Progressive).then(|| playlist.clone()),
                segment_container: Some(self.segment_container.clone()),
                play_session_id: self.tuner.as_ref().map_or_else(
                    || Some("sess".to_owned()),
                    |_| request.play_session_id.clone(),
                ),
                // The request's, as the real planner carries it.
                device_id: request.device_id.clone(),
            };
            // The real planner's event args differ; the fake tags them so the
            // live path's choice of plan is observable.
            let mut arguments = vec!["-i".to_owned(), "in.mkv".to_owned()];
            if kind == PlaylistKind::Event {
                arguments.extend(["-hls_playlist_type".to_owned(), "event".to_owned()]);
            }
            // As the real planner numbers a job's segments from the one asked for.
            if let Some(id) = segment_id {
                arguments.extend(["-start_number".to_owned(), id.to_string()]);
            }
            Ok(TranscodePlan {
                ffmpeg_env: Vec::new(),
                state,
                playlist_path: playlist,
                arguments,
                media_path: "/media/in.mkv".to_owned(),
                run_time_ticks,
                segment_length_ms: 6000,
                is_remuxing_video: self.remux,
                segment_container: self.segment_container.clone(),
                encoding_options: EncodingOptions::default(),
                min_segments: 3,
                is_dovi_removed: false,
                is_hdr10_plus_removed: false,
            })
        }

        async fn open_live_stream(
            &self,
            open_token: Option<&str>,
        ) -> Result<HeldLiveStream, ServiceError> {
            use std::sync::atomic::Ordering::SeqCst;

            let tuner = self.tuner.clone().expect("an item needs no opening");
            assert_eq!(open_token, Some("channel"));
            if tuner.limit > 0 && tuner.open_now() >= tuner.limit {
                return Err(ServiceError::backend("the tuner is at its stream limit"));
            }
            tuner.opened.fetch_add(1, SeqCst);
            tuner.viewers.fetch_add(1, SeqCst);
            Ok(HeldLiveStream::new("live".to_owned(), async move {
                assert_ne!(tuner.viewers.fetch_sub(1, SeqCst), 0, "closed twice");
            }))
        }

        async fn hls_output(
            &self,
            request: &HlsStreamRequest,
            _is_audio: bool,
        ) -> Result<(PathBuf, String), ServiceError> {
            Ok((
                self.dir.join(format!("{}.m3u8", Self::stem(request))),
                self.segment_container.clone(),
            ))
        }

        async fn display_names(&self, _item_id: uuid::Uuid) -> TranscodeDisplayNames {
            self.labels
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(self.label_gate.lock().await);
            TranscodeDisplayNames::default()
        }
    }

    fn generator()
    -> Arc<DynamicHlsPlaylistGenerator<Box<dyn Fn() -> EncodingOptions + Send + Sync>>> {
        let cfg: Box<dyn Fn() -> EncodingOptions + Send + Sync> =
            Box::new(EncodingOptions::default);
        Arc::new(DynamicHlsPlaylistGenerator::new(cfg, Vec::new()))
    }

    type Mgr = HlsStreamManagerImpl<
        FakePlanner,
        FakeSegmentTranscoder,
        Box<dyn Fn() -> EncodingOptions + Send + Sync>,
        NoopSessionReporter,
    >;

    /// A non-`PATH` binary path: the spawn must carry exactly this, never a
    /// bare `ffmpeg` (see [`HlsStreamManagerImpl::ffmpeg_path`]).
    const TEST_FFMPEG_PATH: &str = "/opt/jellyfin-ffmpeg/ffmpeg";

    fn manager_full(
        dir: &Path,
        script: FakeScript,
        container: &str,
    ) -> (Mgr, PlanCalls, FakeSegmentTranscoder) {
        let (mgr, requests, spawns, _) = manager_remuxing(dir, script, container, None);
        (mgr, requests, spawns)
    }

    /// The runtime ticks each plan's request carried, by segment.
    type PlanTicks = Arc<Mutex<Vec<(Option<i32>, i64)>>>;

    /// [`manager_full`], copying the video when `keyframes` is given, with a
    /// generator whose extractor yields those keyframes.
    fn manager_remuxing(
        dir: &Path,
        script: FakeScript,
        container: &str,
        keyframes: Option<ferrofin_keyframes::keyframe_data::KeyframeData>,
    ) -> (Mgr, PlanCalls, FakeSegmentTranscoder, PlanTicks) {
        manager_limited(
            dir,
            script,
            container,
            keyframes,
            TranscodeLimits::default(),
        )
    }

    /// [`manager_remuxing`] under `limits`.
    fn manager_limited(
        dir: &Path,
        script: FakeScript,
        container: &str,
        keyframes: Option<ferrofin_keyframes::keyframe_data::KeyframeData>,
        limits: TranscodeLimits,
    ) -> (Mgr, PlanCalls, FakeSegmentTranscoder, PlanTicks) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let runtime_ticks = Arc::new(Mutex::new(Vec::new()));
        let planner = FakePlanner {
            dir: dir.to_path_buf(),
            segment_container: container.to_owned(),
            requests: requests.clone(),
            remux: keyframes.is_some(),
            runtime_ticks: Arc::clone(&runtime_ticks),
            run_time_ticks_override: None,
            labels: std::sync::atomic::AtomicUsize::new(0),
            tuner: None,
            label_gate: tokio::sync::Mutex::new(()),
        };
        let transcoder = FakeSegmentTranscoder::new(script);
        let spawns = transcoder.clone();
        let manager =
            Arc::new(TranscodeManagerImpl::new(NoopSessionReporter).with_transcode_limits(limits));
        let paths = Arc::new(FakePaths {
            transcode: dir.to_string_lossy().into_owned(),
        });
        let generator = match keyframes {
            Some(keyframes) => {
                let cfg: Box<dyn Fn() -> EncodingOptions + Send + Sync> =
                    Box::new(EncodingOptions::default);
                let extractor: Arc<dyn KeyframeExtractor> = Arc::new(FixedKeyframes(keyframes));
                Arc::new(DynamicHlsPlaylistGenerator::new(cfg, vec![extractor]))
            }
            None => generator(),
        };
        let mgr = HlsStreamManagerImpl::new(
            planner,
            transcoder,
            manager,
            generator,
            paths,
            TEST_FFMPEG_PATH,
        );
        (mgr, requests, spawns, runtime_ticks)
    }

    /// A metadata-based keyframe extractor answering fixed keyframes.
    struct FixedKeyframes(ferrofin_keyframes::keyframe_data::KeyframeData);

    #[async_trait]
    impl KeyframeExtractor for FixedKeyframes {
        fn is_metadata_based(&self) -> bool {
            true
        }

        async fn try_extract_keyframes(
            &self,
            _item_id: uuid::Uuid,
            _file_path: &str,
        ) -> Option<ferrofin_keyframes::keyframe_data::KeyframeData> {
            Some(self.0.clone())
        }
    }

    fn manager_with(dir: &Path, script: FakeScript, container: &str) -> (Mgr, PlanCalls) {
        let (mgr, requests, _) = manager_full(dir, script, container);
        (mgr, requests)
    }

    fn req() -> HlsStreamRequest {
        HlsStreamRequest {
            item_id: uuid::Uuid::from_u128(1),
            device_id: Some("dev".to_owned()),
            play_session_id: Some("sess".to_owned()),
            segment_container: Some("ts".to_owned()),
            query_string: "?deviceId=dev".to_owned(),
            ..HlsStreamRequest::default()
        }
    }

    #[tokio::test]
    async fn master_playlist_lists_the_variant_with_query() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let pl = mgr.master_playlist(&req(), false).await.unwrap();
        assert!(pl.starts_with("#EXTM3U\n#EXT-X-STREAM-INF:"), "got: {pl}");
        // Upstream's master never carries a version tag.
        assert!(!pl.contains("#EXT-X-VERSION"), "got: {pl}");
        // The FakePlanner supplies no output bitrates, and the faithful
        // `totalBitrate` is the plain sum — no floor, no source fallback.
        assert!(pl.contains("BANDWIDTH=0,AVERAGE-BANDWIDTH=0"), "got: {pl}");
        // `segment_container` is set on the request but absent from the query,
        // so the universal-audio `&SegmentContainer=` append fires.
        assert!(
            pl.ends_with("\nmain.m3u8?deviceId=dev&SegmentContainer=ts\n"),
            "got: {pl}"
        );
    }

    /// A trickplay store reporting one 320-wide resolution for every item.
    struct FakeTrickplay;

    #[async_trait]
    impl TrickplayManager for FakeTrickplay {
        async fn refresh_trickplay_data(
            &self,
            _item_id: uuid::Uuid,
            _replace: bool,
            _library_options: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_trickplay_resolutions(
            &self,
            item_id: uuid::Uuid,
        ) -> Result<
            std::collections::HashMap<i32, ferrofin_db::entities::playback::TrickplayInfoEntity>,
            ServiceError,
        > {
            let info = ferrofin_db::entities::playback::TrickplayInfoEntity {
                item_id: item_id.simple().to_string(),
                width: 320,
                height: 180,
                bandwidth: 99_000,
                interval: 10_000,
                thumbnail_count: 1,
                tile_height: 1,
                tile_width: 1,
            };
            Ok(std::collections::HashMap::from([(320, info)]))
        }
        async fn get_trickplay_items(
            &self,
            _limit: i32,
            _offset: i32,
        ) -> Result<Vec<ferrofin_db::entities::playback::TrickplayInfoEntity>, ServiceError>
        {
            Ok(Vec::new())
        }
        async fn save_trickplay_info(
            &self,
            _info: &ferrofin_db::entities::playback::TrickplayInfoEntity,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn delete_trickplay_data(&self, _item_id: uuid::Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_hls_playlist(
            &self,
            _item_id: uuid::Uuid,
            _width: i32,
            _api_key: Option<&str>,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
        async fn get_trickplay_tile_path(
            &self,
            _item_id: uuid::Uuid,
            _width: i32,
            _index: i32,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
    }

    /// Without a wired trickplay store the master lists no image playlists;
    /// with one, the store's resolutions for the media source appear.
    #[tokio::test]
    async fn master_playlist_lists_trickplay_when_wired() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let request = HlsStreamRequest {
            media_source_id: Some(uuid::Uuid::from_u128(9).simple().to_string()),
            api_key: Some("tok".to_owned()),
            ..req()
        };
        let pl = mgr.master_playlist(&request, false).await.unwrap();
        assert!(!pl.contains("IMAGE-STREAM"), "unwired: {pl}");

        let mgr = mgr.with_trickplay(Arc::new(FakeTrickplay));
        let pl = mgr.master_playlist(&request, false).await.unwrap();
        assert!(
            pl.contains(
                "#EXT-X-IMAGE-STREAM-INF:BANDWIDTH=99000,RESOLUTION=320x180,CODECS=\"jpeg\",URI=\"Trickplay/320/tiles.m3u8?MediaSourceId=00000000000000000000000000000009&ApiKey=tok\"\n"
            ),
            "wired: {pl}"
        );
        // `enableTrickplay=false` suppresses the lookup and the lines.
        let pl = mgr
            .master_playlist(
                &HlsStreamRequest {
                    enable_trickplay: false,
                    ..request
                },
                false,
            )
            .await
            .unwrap();
        assert!(!pl.contains("IMAGE-STREAM"), "disabled: {pl}");
    }

    #[tokio::test]
    async fn variant_playlist_is_generated() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, recorded) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let pl = mgr.variant_playlist(&req(), false).await.unwrap();
        assert!(pl.starts_with("#EXTM3U"));
        // The planner was asked for a playlist (segment_id None), video, VOD.
        assert_eq!(
            recorded.lock().unwrap()[0],
            (false, None, PlaylistKind::Vod)
        );
    }

    /// `GetLiveHlsStream` serves the playlist ffmpeg wrote — here the fake
    /// transcoder writes `out.m3u8` with a 1 s target duration on spawn — and
    /// never regenerates it. Starting it plans an EVENT job at segment 0.
    #[tokio::test]
    async fn live_playlist_starts_event_job_and_serves_ffmpeg_written_file() {
        let tmp = tempfile::tempdir().unwrap();
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n\
                        #EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n\
                        #EXTINF:1.020000,\nhls/out/out0.ts\n#EXT-X-ENDLIST\n";
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, recorded, spawns) = manager_full(tmp.path(), script, "ts");
        // The fake "ffmpeg" spawns synchronously inside `start_ffmpeg`, writes
        // its placeholder playlist, and has already exited, so the
        // minimum-segment wait returns at once (a 1 s clip never reaches 3).
        let pl = mgr.live_playlist(&req()).await.unwrap();
        assert_eq!(
            pl,
            "fake
",
            "whatever ffmpeg wrote is served"
        );
        // Now the file holds what a real ffmpeg writes for the 1 s clip; the
        // next request finds it and serves it verbatim — no regeneration, no
        // second transcode.
        std::fs::write(tmp.path().join("out.m3u8"), playlist).unwrap();
        let served = mgr.live_playlist(&req()).await.unwrap();
        assert_eq!(served, playlist, "served verbatim, TARGETDURATION 1 intact");
        // Exactly one transcode was started (the second call found the file),
        // planned as an EVENT job from segment 0.
        assert_eq!(spawns.requests.lock().unwrap().len(), 1);
        assert_eq!(
            spawns.requests.lock().unwrap()[0].program,
            TEST_FFMPEG_PATH,
            "the transcode must spawn the probed ffmpeg, not a bare `ffmpeg` off PATH"
        );
        let calls = recorded.lock().unwrap();
        assert!(
            calls
                .iter()
                .all(|c| *c == (false, Some(0), PlaylistKind::Event)),
            "got {calls:?}"
        );
        let args = spawns.requests.lock().unwrap()[0].arguments.join(" ");
        assert!(args.contains("-hls_playlist_type event"), "got: {args}");
    }

    /// An existing playlist (left by the VOD job of the same session) is
    /// served without starting anything — the harness case where `main.m3u8`
    /// segment fetches already ran.
    ///
    /// ACCEPTED DIVERGENCE (ported deliberately): that playlist is a VOD one,
    /// so it carries `#EXT-X-PLAYLIST-TYPE:VOD` and BARE segment URIs (the VOD
    /// plan has no `-hls_base_url`), which resolve against `/Videos/{id}/`
    /// rather than the `hls/{playlistId}/` route. Upstream `GetLiveHlsStream`
    /// serves the very same file the very same way — a client that asks for
    /// `live.m3u8` after driving `main.m3u8` gets Jellyfin's behaviour, warts
    /// and all, and the parity harness diffs clean.
    #[tokio::test]
    async fn live_playlist_serves_an_existing_file_without_spawning() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("out.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.020000,\nout0.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let (mgr, plans, spawns) = manager_full(tmp.path(), FakeScript::default(), "ts");
        let pl = mgr.live_playlist(&req()).await.unwrap();
        assert!(pl.contains("#EXT-X-TARGETDURATION:1\n"), "got: {pl}");
        assert!(spawns.requests.lock().unwrap().is_empty());
        // Every reload of a running live playlist lands here: no plan.
        assert!(plans.lock().unwrap().is_empty(), "planned a reload");
    }

    /// fMP4: the bare init URI ffmpeg writes is routed under `hls/{stem}/`,
    /// matching the `-hls_base_url` the segments carry.
    #[test]
    fn live_playlist_text_routes_the_fmp4_init() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"out-1.mp4\"\n#EXTINF:3.0,\nhls/out/out0.mp4\n";
        let routed = live_playlist_text(text, Path::new("/c/out.m3u8"), "mp4", None);
        assert_eq!(
            routed,
            "#EXTM3U\n#EXT-X-MAP:URI=\"hls/out/out-1.mp4\"\n#EXTINF:3.0,\nhls/out/out0.mp4\n"
        );
        // mpegts playlists pass through untouched.
        assert_eq!(
            live_playlist_text(text, Path::new("/c/out.m3u8"), "ts", None),
            text
        );
    }

    #[tokio::test]
    async fn count_playlist_segments_counts_extinf_lines() {
        let dir = tempfile::tempdir().unwrap();
        let pl = dir.path().join("x.m3u8");
        assert_eq!(count_playlist_segments(&pl).await, 0, "missing file");
        std::fs::write(&pl, "#EXTM3U\n#EXTINF:3.0,\na0.ts\n#extinf:3.0,\na1.ts\n").unwrap();
        assert_eq!(count_playlist_segments(&pl).await, 2);
        // A line shorter than the tag can never match (the window guard).
        std::fs::write(&pl, "#EXTM3U\n#EXT\n").unwrap();
        assert_eq!(count_playlist_segments(&pl).await, 0);
    }

    #[tokio::test]
    async fn dynamic_segment_starts_transcode_and_serves_segment() {
        let tmp = tempfile::tempdir().unwrap();
        // The fake writes out0.ts + the playlist synchronously on spawn.
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "ts");
        let served = mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        assert!(served.path.ends_with("out0.ts"));
        assert_eq!(served.content_type, "video/mp2t");
    }

    /// The HA drain refuses a request that would start a transcode, but a
    /// segment an earlier job already produced is still served (HA-11).
    #[tokio::test]
    async fn a_draining_manager_refuses_a_new_segment_and_serves_a_produced_one() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "ts");
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        mgr.begin_draining();
        // Existing output keeps being served to the session already watching.
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        // A segment that needs a new job is refused, not started.
        let refused = mgr.dynamic_segment(&req(), 1, false).await;
        assert!(
            matches!(refused, Err(ServiceError::Busy { .. })),
            "got {refused:?}"
        );
    }

    #[tokio::test]
    async fn dead_transcode_is_a_backend_error_not_a_404() {
        let tmp = tempfile::tempdir().unwrap();
        // ffmpeg exits 0 without writing the requested segment — a truncated or
        // unreadable source (e.g. a flaky NFS mount). The client must get a
        // 5xx it retries, not a 404 it skips past.
        let script = FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "ts");
        let err = mgr.dynamic_segment(&req(), 5, false).await.unwrap_err();
        assert!(matches!(err, ServiceError::Backend(_)), "got {err:?}");
    }

    /// The consecutive dead transcodes recorded for the test playlist.
    fn restart_failures(mgr: &Mgr, dir: &Path) -> u32 {
        let key = dir.join("out.m3u8").to_string_lossy().into_owned();
        mgr.restart_failures
            .lock()
            .unwrap()
            .get(&key)
            .map_or(0, |(count, _)| *count)
    }

    /// A segment start whose ffmpeg exits non-zero leaves its exited job
    /// registered (gl-1373); the retry replaces it with a fresh start, and
    /// the breaker counts one failure per start.
    #[tokio::test]
    async fn a_segment_retry_after_a_failed_start_restarts_once() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            exit_code: 1,
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "ts");
        for attempt in 1..=2 {
            let err = mgr.dynamic_segment(&req(), 0, false).await.unwrap_err();
            assert!(matches!(err, ServiceError::Backend(_)), "got {err:?}");
            assert_eq!(restart_failures(&mgr, tmp.path()), attempt);
            assert_eq!(mgr.manager.active_job_count(), 1, "the exited job is kept");
        }
        assert_eq!(mgr.transcoder.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_dead_init_transcode_is_a_backend_error_that_feeds_the_breaker() {
        let tmp = tempfile::tempdir().unwrap();
        // ffmpeg exits 0 without writing the init or its start segment (a cold
        // NFS read). fMP4 is every HEVC/AV1 transcode and the init is its first
        // request, so the init path must count the dead job like a segment.
        let script = FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "mp4");
        let init_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            ..req()
        };

        // Each retry replaces the dead job with a fresh transcode and counts it.
        for attempt in 1..=RESTART_FAILURE_LIMIT {
            let err = mgr.dynamic_segment(&init_req, -1, false).await.unwrap_err();
            assert_eq!(restart_failures(&mgr, tmp.path()), attempt, "{err:?}");
            assert!(matches!(err, ServiceError::Backend(_)), "got {err:?}");
        }
        let spawned = spawns.requests.lock().unwrap().len();
        assert_eq!(spawned, RESTART_FAILURE_LIMIT as usize);

        // Breaker open: the next init request fails fast with no new spawn.
        let err = mgr.dynamic_segment(&init_req, -1, false).await.unwrap_err();
        assert!(matches!(err, ServiceError::Backend(_)), "got {err:?}");
        assert_eq!(spawns.requests.lock().unwrap().len(), spawned);
    }

    #[tokio::test]
    async fn an_init_waiting_on_a_dead_job_counts_only_its_own_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "mp4");
        let init_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            ..req()
        };

        // The segment request starts the job, which dies; it counts it.
        let err = mgr.dynamic_segment(&init_req, 0, false).await.unwrap_err();
        assert!(matches!(err, ServiceError::Backend(_)), "got {err:?}");
        assert_eq!(restart_failures(&mgr, tmp.path()), 1);

        // The init request finds that dead job, which it must not count again:
        // it replaces it with a fresh transcode and counts that one.
        let err = mgr.dynamic_segment(&init_req, -1, false).await.unwrap_err();
        assert!(matches!(err, ServiceError::Backend(_)), "got {err:?}");
        assert_eq!(spawns.requests.lock().unwrap().len(), 2);
        assert_eq!(restart_failures(&mgr, tmp.path()), 2);
    }

    #[tokio::test]
    async fn an_init_that_materialises_clears_the_breaker() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.mp4".to_owned()],
            extra_files: vec!["out-1.mp4".to_owned(), "out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "mp4");
        let key = tmp.path().join("out.m3u8").to_string_lossy().into_owned();
        for _ in 1..RESTART_FAILURE_LIMIT {
            mgr.record_restart_failure(&key);
        }
        let init_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            ..req()
        };

        mgr.dynamic_segment(&init_req, -1, false).await.unwrap();

        // The failures before it are no longer consecutive.
        assert_eq!(restart_failures(&mgr, tmp.path()), 0);
    }

    /// Registers a job for the test playlist that `transcoder` runs, writing
    /// from segment `start` as a segment request's restart would. Its playlist
    /// is already on disk, so the start returns before the job writes anything.
    async fn start_job_at(mgr: &Mgr, dir: &Path, transcoder: &FakeSegmentTranscoder, start: i32) {
        let plan = mgr
            .planner
            .plan(&req(), false, Some(start), PlaylistKind::Vod)
            .await
            .unwrap();
        std::fs::write(&plan.playlist_path, b"#EXTM3U\n").unwrap();
        let mut state = plan.state;
        state.wait_for_path = None;
        mgr.manager
            .start_ffmpeg(
                transcoder,
                StartFfMpegRequest {
                    program: "ffmpeg",
                    state: &state,
                    output_path: &plan.playlist_path,
                    arguments: plan.arguments,
                    log_dir: dir.join("log"),
                    working_dir: None,
                    env: Vec::new(),
                    hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
                    enable_hardware_encoding: false,
                    user_id: None,
                    live_stream: None,
                },
            )
            .await
            .expect("the job starts");
    }

    /// A seek-restarted job that died at its header left the init empty (ffmpeg
    /// creates it empty and fills it at its first segment boundary), and the
    /// earlier job's start segment stays on disk (gl-1417). The init request
    /// replaces whatever job is left with a fresh one at the start segment,
    /// waits for that job's own start segment rather than the leftover, and
    /// serves its init.
    #[rstest::rstest]
    #[case::with_no_job_left(None)]
    #[case::with_the_dead_seek_job_registered(Some(15))]
    #[tokio::test]
    async fn an_empty_init_beside_an_earlier_jobs_start_segment_restarts_the_transcode(
        #[case] dead_job_start: Option<i32>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        // The fresh job writes its start segment and init some polls in, so a
        // wait that the leftover segment satisfies answers before the init is.
        // `start_ffmpeg` polls the child fewer than 5 times before it waits.
        let script = FakeScript {
            segment_files: vec!["out0.mp4".to_owned()],
            extra_files: vec!["out-1.mp4".to_owned(), "out.m3u8".to_owned()],
            write_after_polls: 5,
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "mp4");
        if let Some(start) = dead_job_start {
            let dies = FakeSegmentTranscoder::new(FakeScript {
                exits_immediately: true,
                ..FakeScript::default()
            });
            start_job_at(&mgr, tmp.path(), &dies, start).await;
        }
        std::fs::write(tmp.path().join("out0.mp4"), b"leftover").unwrap();
        std::fs::write(tmp.path().join("out-1.mp4"), b"").unwrap();
        let init_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            ..req()
        };

        let served = mgr
            .dynamic_segment(&init_req, -1, false)
            .await
            .expect("the init is served");

        assert!(served.path.ends_with("out-1.mp4"), "{served:?}");
        for name in ["out-1.mp4", "out0.mp4"] {
            assert_eq!(
                std::fs::read(tmp.path().join(name)).unwrap(),
                b"fake\n",
                "{name} is the fresh job's"
            );
        }
        let spawned = spawns.requests.lock().unwrap();
        assert_eq!(spawned.len(), 1, "one fresh job");
        assert!(
            spawned[0]
                .arguments
                .windows(2)
                .any(|pair| pair == ["-start_number", "0"]),
            "{:?}",
            spawned[0].arguments
        );
        assert_eq!(restart_failures(&mgr, tmp.path()), 0);
    }

    /// The same leftover beside a job still encoding towards its first segment
    /// boundary, whose init is empty until then: the request waits for that
    /// job to fill it rather than killing a healthy job when the job writes the
    /// start segment soon, within the wait gap of its own start. A leftover
    /// further on is an earlier job's, not this job's front, until the job has
    /// finished its start segment (gl-1520), so the job is replaced there.
    #[rstest::rstest]
    #[case::within_the_wait_gap_waits(2, 0)]
    #[case::past_the_wait_gap_restarts(5, 1)]
    #[tokio::test]
    async fn an_empty_init_beside_a_leftover_start_segment_and_a_live_job(
        #[case] start: i32,
        #[case] restarts: usize,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        // What a restart at the resume segment writes.
        let script = FakeScript {
            segment_files: vec![format!("out{start}.mp4")],
            extra_files: vec!["out-1.mp4".to_owned(), "out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "mp4");
        let running = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out0.mp4".to_owned()],
            extra_files: vec!["out-1.mp4".to_owned()],
            write_after_polls: 5,
            ..FakeScript::default()
        });
        start_job_at(&mgr, tmp.path(), &running, 0).await;
        // The client resumes at `start` (6 s segments), which an earlier job
        // left.
        std::fs::write(tmp.path().join(format!("out{start}.mp4")), b"leftover").unwrap();
        std::fs::write(tmp.path().join("out-1.mp4"), b"").unwrap();
        let resume_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            start_time_ticks: Some(i64::from(start) * 6 * 10_000_000),
            ..req()
        };

        let served = mgr
            .dynamic_segment(&resume_req, -1, false)
            .await
            .expect("the init is served");

        assert!(served.path.ends_with("out-1.mp4"), "{served:?}");
        assert_eq!(
            std::fs::read(tmp.path().join("out-1.mp4")).unwrap(),
            b"fake\n"
        );
        assert_eq!(spawns.requests.lock().unwrap().len(), restarts);
    }

    /// A job whose init is filled is waited on for the start segment alone:
    /// rolling deletion may already have removed the job's first segment, which
    /// a wait would then never see.
    #[tokio::test]
    async fn a_filled_init_waits_on_the_live_job_for_the_start_segment_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _, spawns) = manager_full(tmp.path(), FakeScript::default(), "mp4");
        let running = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec!["out5.mp4".to_owned()],
            write_after_polls: 5,
            ..FakeScript::default()
        });
        start_job_at(&mgr, tmp.path(), &running, 0).await;
        // The job is at segment 4; it served its segments 0 to 2, and rolling
        // deletion removed them.
        let key = tmp.path().join("out.m3u8").to_string_lossy().into_owned();
        for index in 0..3 {
            drop(
                mgr.manager
                    .segment_progress(&key, (index + 1) * 6 * 10_000_000, index),
            );
        }
        for name in ["out3.mp4", "out4.mp4", "out-1.mp4"] {
            std::fs::write(tmp.path().join(name), b"written").unwrap();
        }
        let resume_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            start_time_ticks: Some(30 * 10_000_000),
            ..req()
        };

        let served = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mgr.dynamic_segment(&resume_req, -1, false),
        )
        .await
        .expect("the init request waited for the job's deleted first segment")
        .expect("the init is served");

        assert!(served.path.ends_with("out-1.mp4"), "{served:?}");
        assert!(spawns.requests.lock().unwrap().is_empty());
    }

    /// A leftover start segment that cannot be deleted fails the request
    /// without starting a job, whose start it would answer at once.
    #[tokio::test]
    async fn a_leftover_start_segment_that_cannot_be_deleted_starts_no_job() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _, spawns) = manager_full(tmp.path(), FakeScript::default(), "mp4");
        std::fs::create_dir(tmp.path().join("out0.mp4")).unwrap();
        std::fs::write(tmp.path().join("out-1.mp4"), b"").unwrap();
        let init_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            ..req()
        };

        let err = mgr.dynamic_segment(&init_req, -1, false).await.unwrap_err();

        assert!(matches!(err, ServiceError::Backend(_)), "got {err:?}");
        assert!(spawns.requests.lock().unwrap().is_empty());
        assert_eq!(restart_failures(&mgr, tmp.path()), 0);
    }

    /// An init request waits only on a running job that writes its start
    /// segment soon: the segment path's wait-or-restart decision (gl-1395). A
    /// job a seek started past it numbers its segments from there and never
    /// writes it, and waiting on it held the playlist lock until that job
    /// ended; one far behind it (past the wait gap) is not waited on either.
    /// Such a job is replaced by one at the start. One still encoding the
    /// start segment is waited on, so a concurrent segment request's job is
    /// shared.
    #[rstest::rstest]
    #[case::not_on_one_started_past_it(15, 0, 1)]
    #[case::not_on_one_far_behind_it(0, 5, 1)]
    #[case::on_one_encoding_it(0, 0, 0)]
    #[tokio::test]
    async fn an_init_waits_only_on_a_job_that_writes_its_start_segment(
        #[case] job_start: i32,
        #[case] start: i32,
        #[case] restarts: usize,
    ) {
        use ferrofin_traits::media_encoding::TranscodeManager as _;
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec![format!("out{start}.mp4")],
            extra_files: vec!["out-1.mp4".to_owned(), "out.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "mp4");
        // A live job that writes its first segment and the init some polls in,
        // and whose kill finalises the segment after it, cut short.
        let cut_short = format!("out{}.mp4", job_start + 1);
        let running = FakeSegmentTranscoder::new(FakeScript {
            segment_files: vec![format!("out{job_start}.mp4")],
            extra_files: vec!["out-1.mp4".to_owned()],
            write_after_polls: 10,
            kill_files: vec![cut_short.clone()],
            ..FakeScript::default()
        });
        start_job_at(&mgr, tmp.path(), &running, job_start).await;
        // 6 s segments: a resume at `start` segments in.
        let init_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            start_time_ticks: (start > 0).then(|| i64::from(start) * 6 * 10_000_000),
            ..req()
        };

        let served = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mgr.dynamic_segment(&init_req, -1, false),
        )
        .await
        .expect("the init request waited on a job that never writes its start segment")
        .expect("the init is served");

        assert!(served.path.ends_with("out-1.mp4"), "{served:?}");
        assert_eq!(spawns.requests.lock().unwrap().len(), restarts);
        let key = tmp.path().join("out.m3u8").to_string_lossy().into_owned();
        let handle = mgr
            .manager
            .get_transcoding_job_by_path(&key, TranscodingJobType::Hls)
            .await
            .unwrap()
            .expect("a job is registered");
        assert_eq!(mgr.manager.segment_start_number(&handle), Some(start));
        if restarts > 0 {
            // The replaced job's kill wrote it; it is deleted, as on a seek
            // (gl-1396).
            assert!(!tmp.path().join(&cut_short).exists(), "{cut_short} kept");
        }
    }

    #[tokio::test]
    async fn restart_breaker_stops_the_spawn_storm_and_half_opens() {
        let tmp = tempfile::tempdir().unwrap();
        // Every spawned "ffmpeg" dies without producing its segment.
        let script = FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "ts");

        // Each request up to the limit spawns (and loses) one transcode.
        for _ in 0..RESTART_FAILURE_LIMIT {
            let err = mgr.dynamic_segment(&req(), 5, false).await.unwrap_err();
            assert!(matches!(err, ServiceError::Backend(_)));
        }
        let spawned = spawns.requests.lock().unwrap().len();
        assert_eq!(spawned, RESTART_FAILURE_LIMIT as usize);

        // Breaker open: the next request fails fast with NO new spawn.
        let err = mgr.dynamic_segment(&req(), 5, false).await.unwrap_err();
        assert!(matches!(err, ServiceError::Backend(_)));
        assert_eq!(spawns.requests.lock().unwrap().len(), spawned);

        // After the cooldown, exactly one retry is let through (half-open);
        // its failure re-arms the breaker.
        let playlist_key = tmp.path().join("out.m3u8").to_string_lossy().into_owned();
        mgr.force_cooldown_elapsed(&playlist_key);
        let _ = mgr.dynamic_segment(&req(), 5, false).await.unwrap_err();
        assert_eq!(spawns.requests.lock().unwrap().len(), spawned + 1);
        let _ = mgr.dynamic_segment(&req(), 5, false).await.unwrap_err();
        assert_eq!(spawns.requests.lock().unwrap().len(), spawned + 1);
    }

    #[test]
    fn restart_failure_records_do_not_accumulate_across_playback_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");

        // Each playback session has its own output path, so every failing
        // stream mints a fresh key. Rewinding each record past the cooldown is
        // what a real long-lived server sees: sessions that failed hours ago.
        for i in 0..500 {
            let key = format!("/cache/session-{i}/out.m3u8");
            mgr.record_restart_failure(&key);
            mgr.force_cooldown_elapsed(&key);
        }
        let live = mgr.restart_failures.lock().unwrap().len();
        assert_eq!(
            live, 1,
            "records past their cooldown can no longer open the breaker and must \
             not be retained; found {live} of 500"
        );
    }

    #[test]
    fn a_playlist_still_failing_keeps_its_record_while_others_are_swept() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");

        // Trip the breaker for one playlist, then churn unrelated stale keys
        // past it. The sweep must not disarm a breaker that is still live.
        for _ in 0..RESTART_FAILURE_LIMIT {
            mgr.record_restart_failure("/cache/hot/out.m3u8");
        }
        assert!(mgr.restart_breaker_open("/cache/hot/out.m3u8"));
        for i in 0..50 {
            let key = format!("/cache/cold-{i}/out.m3u8");
            mgr.record_restart_failure(&key);
            mgr.force_cooldown_elapsed(&key);
        }
        assert!(
            mgr.restart_breaker_open("/cache/hot/out.m3u8"),
            "sweeping stale records must not reset a live breaker"
        );
    }

    /// What the fake ffmpeg writes for [`manager_capped_at_one`]'s jobs.
    fn capped_script() -> FakeScript {
        FakeScript {
            segment_files: vec!["out0.ts".to_owned(), "out-1.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned(), "out.ts".to_owned()],
            ..FakeScript::default()
        }
    }

    /// A manager running at most one re-encoding job. The jobs it starts
    /// exit once written, as a short clip does: the placeholder playlist lists
    /// no segment, so a live-playlist start whose job kept running would wait
    /// out `MIN_SEGMENT_WAIT_TIMEOUT` for the planner's three.
    fn manager_capped_at_one(dir: &Path) -> Mgr {
        let script = FakeScript {
            exits_immediately: true,
            ..capped_script()
        };
        let limits = TranscodeLimits {
            server: 1,
            per_user: 0,
        };
        let (mgr, ..) = manager_limited(dir, script, "ts", None, limits);
        mgr
    }

    /// Starts a job of `user` that takes the only slot, on another playlist
    /// and of another play session than [`req`]'s.
    async fn take_the_slot(
        mgr: &Mgr,
        dir: &Path,
        user: Option<uuid::Uuid>,
    ) -> ferrofin_traits::media_encoding::TranscodingJobHandle {
        hold_the_slot(mgr, dir, user, "held", Some("dev")).await
    }

    /// Starts a job of `user`, `play_session` and `device` that takes the only
    /// slot, on another playlist. It runs through its own fake ffmpeg, not the
    /// manager's, which exits: this one keeps running, so the job keeps the
    /// slot.
    async fn hold_the_slot(
        mgr: &Mgr,
        dir: &Path,
        user: Option<uuid::Uuid>,
        play_session: &str,
        device: Option<&str>,
    ) -> ferrofin_traits::media_encoding::TranscodingJobHandle {
        hold_the_slot_with(mgr, dir, user, play_session, device, capped_script()).await
    }

    /// [`hold_the_slot`], its fake ffmpeg following `script`.
    async fn hold_the_slot_with(
        mgr: &Mgr,
        dir: &Path,
        user: Option<uuid::Uuid>,
        play_session: &str,
        device: Option<&str>,
        script: FakeScript,
    ) -> ferrofin_traits::media_encoding::TranscodingJobHandle {
        let plan = mgr
            .planner
            .plan(&req(), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let mut state = plan.state;
        state.wait_for_path = None;
        state.play_session_id = Some(play_session.to_owned());
        state.device_id = device.map(str::to_owned);
        let output_path = dir.join("held").join("out.m3u8");
        mgr.manager
            .start_ffmpeg(
                &FakeSegmentTranscoder::new(script),
                StartFfMpegRequest {
                    program: "ffmpeg",
                    state: &state,
                    output_path: &output_path,
                    arguments: Vec::new(),
                    log_dir: dir.join("log"),
                    working_dir: None,
                    env: Vec::new(),
                    hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
                    enable_hardware_encoding: false,
                    user_id: user,
                    live_stream: None,
                },
            )
            .await
            .expect("the first job fits under the cap")
    }

    /// The four places a transcode starts.
    #[derive(Debug, Clone, Copy)]
    enum StartPath {
        Segment,
        InitSegment,
        LivePlaylist,
        Progressive,
    }

    const START_PATHS: [StartPath; 4] = [
        StartPath::Segment,
        StartPath::InitSegment,
        StartPath::LivePlaylist,
        StartPath::Progressive,
    ];

    async fn start_through(
        mgr: &Mgr,
        path: StartPath,
        request: &HlsStreamRequest,
    ) -> Result<(), ServiceError> {
        match path {
            StartPath::Segment => mgr.dynamic_segment(request, 0, false).await.map(drop),
            StartPath::InitSegment => mgr.dynamic_segment(request, -1, false).await.map(drop),
            StartPath::LivePlaylist => mgr.live_playlist(request).await.map(drop),
            StartPath::Progressive => mgr.transcode_stream(request, false).await.map(drop),
        }
    }

    fn assert_refused(path: StartPath, result: &Result<(), ServiceError>) {
        assert!(
            matches!(
                result,
                Err(ServiceError::Busy {
                    retry_after_secs: 10,
                    ..
                })
            ),
            "{path:?}: {result:?}"
        );
    }

    /// Every start path answers a refusal as busy, not as a failed transcode:
    /// a client gets 503 with `Retry-After`, not 500.
    #[tokio::test]
    async fn every_start_path_answers_a_refusal_as_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_capped_at_one(tmp.path());
        let held = take_the_slot(&mgr, tmp.path(), None).await;
        let _reading = mgr.manager.begin_request_guard(&held.path, held.job_type);
        for path in START_PATHS {
            assert_refused(path, &start_through(&mgr, path, &req()).await);
        }
    }

    /// A refusal says nothing about the source, so however many there are, the
    /// breaker stays shut and the stream plays once a slot frees.
    #[tokio::test]
    async fn refusals_do_not_feed_the_restart_breaker() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_capped_at_one(tmp.path());
        let held = take_the_slot(&mgr, tmp.path(), None).await;
        let reading = mgr.manager.begin_request_guard(&held.path, held.job_type);
        for _ in 0..=RESTART_FAILURE_LIMIT {
            for path in START_PATHS {
                assert_refused(path, &start_through(&mgr, path, &req()).await);
            }
        }
        assert!(
            mgr.restart_failures.lock().unwrap().is_empty(),
            "a refusal leaves no record"
        );

        drop(reading);
        mgr.manager.kill_and_remove(&held, false, false).await;
        mgr.dynamic_segment(&req(), 0, false)
            .await
            .expect("the refused stream plays once a slot frees");
    }

    /// Another live owner of the output is a busy refusal, not a failed
    /// source: it returns 503 with Retry-After and leaves the breaker closed.
    #[tokio::test]
    async fn a_busy_start_does_not_feed_the_restart_breaker() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let key = "/cache/out.m3u8";
        let error = mgr.failed_start(key, StartFfmpegError::Busy("owned".to_owned()));
        assert!(matches!(error, ServiceError::Busy { .. }), "{error:?}");
        assert!(mgr.restart_failures.lock().unwrap().is_empty());
    }

    /// The other half of the rule: a start that really failed still counts.
    #[tokio::test]
    async fn a_failed_start_still_feeds_the_restart_breaker() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let key = "/cache/out.m3u8";
        let error = mgr.failed_start(key, StartFfmpegError::Failed("no input".to_owned()));
        assert!(matches!(error, ServiceError::Backend(_)), "{error:?}");
        assert_eq!(mgr.restart_failures.lock().unwrap()[key].0, 1);
    }

    /// Why a restart on an output starts no job.
    #[derive(Debug, Clone, Copy)]
    enum NoStart {
        /// Another playback took the only slot.
        Refused,
        /// The output's restart breaker is open.
        BreakerOpen,
        /// ffmpeg cannot be spawned.
        SpawnFails,
    }

    /// A restart stops its output's job and keeps the segments it wrote for
    /// the job it starts. When none starts, the stopped job stays registered:
    /// those segments keep the owner a stop or the idle reaper deletes them
    /// with, instead of waiting for the daily cleanup.
    #[rstest::rstest]
    #[tokio::test]
    async fn a_restart_that_starts_no_job_leaves_the_old_one_the_owner_of_its_files(
        #[values(StartPath::Segment, StartPath::InitSegment)] path: StartPath,
        #[values(NoStart::Refused, NoStart::BreakerOpen, NoStart::SpawnFails)] cause: NoStart,
    ) {
        use ferrofin_traits::media_encoding::TranscodeManager as _;

        let tmp = tempfile::tempdir().unwrap();
        // Its job ends once written, as a short clip's does.
        let mgr = manager_capped_at_one(tmp.path());
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        let playlist = tmp.path().join("out.m3u8").to_string_lossy().into_owned();
        let _reading = match cause {
            NoStart::Refused => {
                let held = take_the_slot(&mgr, tmp.path(), None).await;
                mgr.manager.begin_request_guard(&held.path, held.job_type)
            }
            NoStart::BreakerOpen => {
                for _ in 0..RESTART_FAILURE_LIMIT {
                    mgr.record_restart_failure(&playlist);
                }
                None
            }
            NoStart::SpawnFails => {
                // The fake ffmpeg cannot write a file where a directory is.
                std::fs::remove_file(tmp.path().join("out.ts")).unwrap();
                std::fs::create_dir(tmp.path().join("out.ts")).unwrap();
                None
            }
        };

        let result = if let StartPath::Segment = path {
            // A seek past what the job wrote.
            mgr.dynamic_segment(&req(), 10, false).await.map(drop)
        } else {
            // The init path restarts once the init that job wrote is gone.
            std::fs::remove_file(tmp.path().join("out-1.ts")).unwrap();
            start_through(&mgr, path, &req()).await
        };

        assert!(result.is_err(), "{path:?} {cause:?}: {result:?}");
        let owner = mgr
            .manager
            .get_transcoding_job_by_path(&playlist, TranscodingJobType::Hls)
            .await
            .unwrap();
        assert!(
            owner.is_some(),
            "{path:?} {cause:?}: its files lost their owner"
        );
    }

    /// The manager learns the user from the authorization and the device from
    /// the request's `DeviceId` on every start path: a user's idle job yields
    /// to that user on that device, and to nobody else.
    #[tokio::test]
    async fn every_start_path_passes_the_user_and_device_on() {
        let alice = Some(uuid::Uuid::from_u128(0xA11CE));
        let bob = Some(uuid::Uuid::from_u128(0xB0B));
        for path in START_PATHS {
            let tmp = tempfile::tempdir().unwrap();
            let mgr = manager_capped_at_one(tmp.path());
            take_the_slot(&mgr, tmp.path(), alice).await;

            let as_bob = HlsStreamRequest {
                user_id: bob,
                ..req()
            };
            assert_refused(path, &start_through(&mgr, path, &as_bob).await);
            let as_alice_on_another_device = HlsStreamRequest {
                user_id: alice,
                device_id: Some("other".to_owned()),
                query_string: "?deviceId=other".to_owned(),
                ..req()
            };
            assert_refused(
                path,
                &start_through(&mgr, path, &as_alice_on_another_device).await,
            );
            let as_alice = HlsStreamRequest {
                user_id: alice,
                ..req()
            };
            // Bounded well under `MIN_SEGMENT_WAIT_TIMEOUT`, so a start that
            // waited out a deadline fails here instead of passing late.
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                start_through(&mgr, path, &as_alice),
            )
            .await
            .unwrap_or_else(|_| panic!("{path:?}: the admitted start hung"))
            .unwrap_or_else(|error| panic!("{path:?}: {error}"));
        }
    }

    /// A manager playing the channel of `tuner`. Its ffmpegs write
    /// [`capped_script`]'s files, and run on unless `ffmpeg_exits`.
    fn channel_manager(dir: &Path, tuner: &FakeTuner, ffmpeg_exits: bool) -> Mgr {
        let script = FakeScript {
            exits_immediately: ffmpeg_exits,
            ..capped_script()
        };
        let (mut mgr, ..) = manager_full(dir, script, "ts");
        mgr.planner.tuner = Some(tuner.clone());
        mgr
    }

    /// Runs `start` until the manager has spawned `count` ffmpegs in all: it
    /// then waits for a file the fake one never writes.
    async fn until_spawned<T>(mgr: &Mgr, count: usize, start: impl Future<Output = T>) {
        let spawned = async {
            while mgr.transcoder.requests.lock().unwrap().len() < count {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        let started = async {
            tokio::select! {
                _ = start => {}
                () = spawned => {}
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), started)
            .await
            .expect("no ffmpeg was started");
        assert_eq!(mgr.transcoder.requests.lock().unwrap().len(), count);
    }

    /// `AcquireResources`: a request naming no live stream has its channel
    /// opened before ffmpeg starts, on every start path, and closed once its
    /// ffmpeg has ended (gl-1963). Upstream reads the tuner's own URL then.
    #[tokio::test]
    async fn every_start_path_opens_the_channel_it_reads() {
        for path in START_PATHS {
            let tmp = tempfile::tempdir().unwrap();
            let tuner = FakeTuner::default();
            let mgr = channel_manager(tmp.path(), &tuner, true);
            start_through(&mgr, path, &req()).await.unwrap();
            assert_eq!((tuner.opened(), tuner.open_now()), (1, 1), "{path:?}");
            assert_eq!(
                tuner.read.lock().unwrap().as_deref(),
                Some("live"),
                "{path:?}: ffmpeg reads the tuner instead of the opened stream"
            );
            // So do the playlists of its play session, while the job holds it.
            mgr.master_playlist(&req(), false).await.unwrap();
            assert_eq!(tuner.read.lock().unwrap().as_deref(), Some("live"));
            mgr.variant_playlist(&req(), false).await.unwrap();
            assert_eq!(tuner.read.lock().unwrap().as_deref(), Some("live"));

            mgr.manager.update_transcoding_jobs().await;
            tuner.left_with(0).await;
        }
    }

    /// A stream the client opened through `PlaybackInfo` is the session
    /// layer's: nothing is opened for it, and no job closes it.
    #[tokio::test]
    async fn a_start_naming_its_live_stream_opens_and_closes_nothing() {
        for path in START_PATHS {
            let tmp = tempfile::tempdir().unwrap();
            let tuner = FakeTuner::watched();
            let mgr = channel_manager(tmp.path(), &tuner, true);
            let request = HlsStreamRequest {
                live_stream_id: Some("playback-info".to_owned()),
                ..req()
            };
            start_through(&mgr, path, &request).await.unwrap();
            mgr.manager.shutdown().await;
            assert_eq!((tuner.opened(), tuner.open_now()), (0, 1), "{path:?}");
        }
    }

    /// A `HEAD` starts no ffmpeg, so it opens no tuner.
    #[tokio::test]
    async fn a_head_request_opens_no_channel() {
        let tmp = tempfile::tempdir().unwrap();
        let tuner = FakeTuner::default();
        let mgr = channel_manager(tmp.path(), &tuner, true);
        let request = HlsStreamRequest {
            is_head_request: true,
            ..req()
        };
        mgr.transcode_stream(&request, false).await.unwrap();
        assert_eq!(tuner.opened(), 0);
    }

    /// A seek stops the running ffmpeg and starts another over the same live
    /// stream. On a tuner with one stream a second open would be refused, and
    /// a closed one would lose its buffer.
    #[rstest::rstest]
    #[case::segment(StartPath::Segment, Some("sess"))]
    #[case::no_play_session(StartPath::Segment, None)]
    #[case::other_output(StartPath::InitSegment, Some("sess"))]
    #[tokio::test]
    async fn a_seek_restart_takes_its_live_stream_along(
        #[case] path: StartPath,
        #[case] session: Option<&str>,
    ) {
        let request = HlsStreamRequest {
            play_session_id: session.map(str::to_owned),
            ..req()
        };
        let tmp = tempfile::tempdir().unwrap();
        let tuner = FakeTuner {
            limit: 1,
            ..FakeTuner::default()
        };
        let mgr = channel_manager(tmp.path(), &tuner, false);
        mgr.dynamic_segment(&request, 0, false).await.unwrap();

        if let StartPath::Segment = path {
            until_spawned(&mgr, 2, mgr.dynamic_segment(&request, 100, false)).await;
        } else {
            // Another output of the play session, as an ABR client's.
            let other = HlsStreamRequest {
                video_codec: Some("hevc".to_owned()),
                ..request
            };
            until_spawned(&mgr, 2, start_through(&mgr, path, &other)).await;
        }
        assert_eq!((tuner.opened(), tuner.open_now()), (1, 1));
        assert_eq!(tuner.read.lock().unwrap().as_deref(), Some("live"));

        mgr.manager.stop_transcoding_jobs("dev", session).await;
        tuner.left_with(0).await;
    }

    /// A start naming a user takes along no stream opened for another user's
    /// job, as it reads no such job's source.
    #[tokio::test]
    async fn a_start_takes_no_other_users_live_stream_along() {
        let tmp = tempfile::tempdir().unwrap();
        let tuner = FakeTuner::default();
        let mgr = channel_manager(tmp.path(), &tuner, false);
        for (count, user) in [(1, 7), (2, 8)] {
            let request = HlsStreamRequest {
                user_id: Some(uuid::Uuid::from_u128(user)),
                video_codec: Some(format!("codec-{user}")),
                ..req()
            };
            until_spawned(&mgr, count, mgr.dynamic_segment(&request, 0, false)).await;
            assert_eq!(tuner.opened(), count);
        }
        mgr.manager.shutdown().await;
        tuner.left_with(0).await;
    }

    /// Two play sessions transcode one channel: stopping one leaves the
    /// other's open, whose id is the same.
    #[tokio::test]
    async fn stopping_one_viewer_leaves_the_others_live_stream_open() {
        let tmp = tempfile::tempdir().unwrap();
        let tuner = FakeTuner::default();
        let mgr = channel_manager(tmp.path(), &tuner, false);
        let viewers = [("sess", "dev", 1), ("other", "tv", 2)];
        for (session, device, count) in viewers {
            let request = HlsStreamRequest {
                play_session_id: Some(session.to_owned()),
                device_id: Some(device.to_owned()),
                video_codec: Some(format!("codec-{session}")),
                ..req()
            };
            until_spawned(&mgr, count, mgr.dynamic_segment(&request, 0, false)).await;
            assert_eq!((tuner.opened(), tuner.open_now()), (count, count));
        }
        for (session, device, count) in viewers {
            let stopping = mgr.manager.stop_transcoding_jobs(device, Some(session));
            stopping.await;
            assert_eq!(tuner.open_now(), viewers.len() - count);
        }
    }

    /// Two viewers of one channel each count for themselves, though both opens
    /// have one id: a viewer whose ffmpeg died and who starts another opens the
    /// channel again rather than read it on the other's open, and stopping one
    /// leaves the other's open.
    #[tokio::test]
    async fn each_viewer_of_a_channel_holds_an_open_of_their_own() {
        let tmp = tempfile::tempdir().unwrap();
        let tuner = FakeTuner::watched();
        let mgr = channel_manager(tmp.path(), &tuner, true);
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        assert_eq!((tuner.opened(), tuner.open_now()), (1, 2));

        mgr.manager.update_transcoding_jobs().await;
        tuner.left_with(1).await;
        until_spawned(&mgr, 2, mgr.dynamic_segment(&req(), 100, false)).await;
        assert_eq!((tuner.opened(), tuner.open_now()), (2, 2));

        mgr.manager.stop_transcoding_jobs("dev", Some("sess")).await;
        tuner.left_with(1).await;
        mgr.manager.shutdown().await;
        assert_eq!(tuner.open_now(), 1, "the other viewer's stream was closed");
    }

    /// A tuner at its stream limit refuses the open: the start answers the
    /// error, no ffmpeg runs, and it is no strike against the output, which
    /// plays once a stream frees.
    #[tokio::test]
    async fn a_refused_open_starts_no_ffmpeg_and_feeds_no_breaker() {
        for path in START_PATHS {
            let tmp = tempfile::tempdir().unwrap();
            let tuner = FakeTuner {
                limit: 1,
                ..FakeTuner::watched()
            };
            let mgr = channel_manager(tmp.path(), &tuner, true);
            for _ in 0..=RESTART_FAILURE_LIMIT {
                let error = start_through(&mgr, path, &req()).await.unwrap_err();
                assert!(
                    error.to_string().contains("stream limit"),
                    "{path:?}: {error}"
                );
            }
            assert_eq!(mgr.transcoder.requests.lock().unwrap().len(), 0, "{path:?}");
            assert_eq!(tuner.open_now(), 1, "{path:?}");

            tuner.viewers.store(0, std::sync::atomic::Ordering::SeqCst);
            start_through(&mgr, path, &req()).await.unwrap();
        }
    }

    /// A start that gets no ffmpeg going gives its tuner back: one refused by
    /// the transcode limits, and one whose ffmpeg cannot be spawned.
    #[rstest::rstest]
    #[tokio::test]
    async fn a_start_that_fails_closes_the_channel_it_opened(#[values(true, false)] refused: bool) {
        for path in START_PATHS {
            let tmp = tempfile::tempdir().unwrap();
            let tuner = FakeTuner::default();
            let mut mgr = manager_capped_at_one(tmp.path());
            mgr.planner.tuner = Some(tuner.clone());
            let _reading = if refused {
                let held = take_the_slot(&mgr, tmp.path(), None).await;
                mgr.manager.begin_request_guard(&held.path, held.job_type)
            } else {
                // The fake ffmpeg cannot write a file where a directory is.
                let taken = match path {
                    StartPath::Progressive => "out0.ts",
                    _ => "out.ts",
                };
                std::fs::create_dir(tmp.path().join(taken)).unwrap();
                None
            };
            let started = start_through(&mgr, path, &req()).await;
            assert!(started.is_err(), "{path:?}");
            assert_eq!(tuner.opened(), 1, "{path:?}");
            tuner.left_with(0).await;
        }
    }

    /// `AcquireResources` waits out the source's `BufferMs` before ffmpeg
    /// starts.
    #[tokio::test]
    async fn a_start_waits_out_its_sources_buffer() {
        let tmp = tempfile::tempdir().unwrap();
        let tuner = FakeTuner {
            buffer_ms: Some(200),
            ..FakeTuner::default()
        };
        let mgr = channel_manager(tmp.path(), &tuner, true);
        let asked = std::time::Instant::now();
        mgr.transcode_stream(&req(), false).await.unwrap();
        assert!(asked.elapsed() >= std::time::Duration::from_millis(200));
    }

    /// `GetDynamicSegment` awaits `KillTranscodingJobs(DeviceId, PlaySessionId,
    /// p => false)` before `StartFfMpeg`: a segment or init request that starts
    /// a job first stops the jobs of its play session, or of its device when
    /// it names no play session, so a play session never runs two (gl-1942).
    /// With one slot and its job being read, the start is admitted only when
    /// that job's ffmpeg was stopped first; the job stays registered, the
    /// owner of the files it keeps. A request with neither a play session nor
    /// a device stops the jobs without a device, as upstream's null `DeviceId`
    /// equals a job's null one, and no job that has one.
    #[rstest::rstest]
    #[case::its_play_sessions_on_any_device(Some("sess"), Some("dev"), "SESS", Some("tv"), true)]
    #[case::not_another_play_sessions(Some("sess"), Some("dev"), "other", Some("dev"), false)]
    #[case::its_devices_without_a_play_session(None, Some("dev"), "other", Some("DEV"), true)]
    #[case::its_devices_with_a_blank_play_session(
        Some(" "),
        Some("dev"),
        "other",
        Some("dev"),
        true
    )]
    #[case::not_another_devices_without_a_play_session(
        None,
        Some("dev"),
        "sess",
        Some("tv"),
        false
    )]
    #[case::the_device_less_without_a_play_session_or_a_device(None, None, "other", None, true)]
    #[case::the_device_less_with_a_blank_device(None, Some(" "), "other", None, true)]
    #[case::not_a_devices_without_a_play_session_or_a_device(
        None,
        None,
        "other",
        Some("dev"),
        false
    )]
    #[tokio::test]
    async fn a_segment_start_first_stops_the_jobs_of_its_play_session(
        #[case] play_session: Option<&str>,
        #[case] device: Option<&str>,
        #[case] held_play_session: &str,
        #[case] held_device: Option<&str>,
        #[case] stopped: bool,
    ) {
        for path in [StartPath::Segment, StartPath::InitSegment] {
            let tmp = tempfile::tempdir().unwrap();
            let mgr = manager_capped_at_one(tmp.path());
            let held = hold_the_slot(&mgr, tmp.path(), None, held_play_session, held_device).await;
            let _reading = mgr.manager.begin_request_guard(&held.path, held.job_type);
            let request = HlsStreamRequest {
                play_session_id: play_session.map(str::to_owned),
                device_id: device.map(str::to_owned),
                ..req()
            };

            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                start_through(&mgr, path, &request),
            )
            .await
            .unwrap_or_else(|_| panic!("{path:?}: the start hung"));

            let registered = {
                use ferrofin_traits::media_encoding::TranscodeManager as _;
                mgr.manager
                    .get_transcoding_job_by_path(&held.path, held.job_type)
                    .await
                    .unwrap()
            };
            assert!(registered.is_some(), "{path:?}: its job was removed");
            let running = running_jobs(&mgr, &held).contains(&held.path);
            if stopped {
                result.unwrap_or_else(|error| panic!("{path:?}: {error}"));
                assert!(!running, "{path:?}: its job was left running");
            } else {
                assert_refused(path, &result);
                assert!(running, "{path:?}: another playback's job stopped");
            }
        }
    }

    /// The outputs of the jobs of `job`'s play session whose ffmpeg runs.
    fn running_jobs(
        mgr: &Mgr,
        job: &ferrofin_traits::media_encoding::TranscodingJobHandle,
    ) -> Vec<String> {
        mgr.manager
            .unfinished_jobs_of(None, job.play_session_id.as_deref())
            .into_iter()
            .map(|job| job.path)
            .collect()
    }

    /// The stopped job wrote another output, which upstream never has: it
    /// keeps its files, as upstream's `p => false` does, and stays registered
    /// as their owner. They go with the play session's jobs at its stop.
    #[tokio::test(start_paused = true)]
    async fn the_job_a_segment_start_stops_keeps_its_files_until_its_play_session_stops() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), capped_script(), "ts");
        let held = hold_the_slot(&mgr, tmp.path(), None, "sess", Some("dev")).await;
        let playlist = PathBuf::from(&held.path);

        mgr.dynamic_segment(&req(), 0, false).await.unwrap();

        // Well past the delay a stop's deletion waits out.
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        assert!(playlist.exists(), "the stopped job's files were deleted");
        assert_eq!(
            running_jobs(&mgr, &held),
            [tmp.path().join("out.m3u8").to_string_lossy()]
        );

        mgr.stop_encoding_awaiting_deletion(&req()).await.unwrap();
        assert!(!playlist.exists(), "the stop left the stopped job's files");
        assert!(!tmp.path().join("out0.ts").exists());
    }

    /// The stopped job's graceful `q` exit finalises the segment it was
    /// writing, cut short; kept, it would be served from disk when the player
    /// returns to that shape. It is deleted, as on a seek restart (gl-1396).
    #[tokio::test]
    async fn the_job_a_segment_start_stops_loses_the_segment_its_exit_cut_short() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), capped_script(), "ts");
        let script = FakeScript {
            kill_files: vec!["out1.ts".to_owned()],
            ..capped_script()
        };
        let held = hold_the_slot_with(&mgr, tmp.path(), None, "sess", Some("dev"), script).await;
        let output = PathBuf::from(&held.path);
        let output = output.parent().unwrap();

        mgr.dynamic_segment(&req(), 0, false).await.unwrap();

        assert!(
            output.join("out0.ts").exists(),
            "a whole segment was deleted"
        );
        assert!(
            !output.join("out1.ts").exists(),
            "the cut-short one was kept"
        );
    }

    /// The player returns to the shape whose job was stopped. A segment that
    /// job wrote is served from disk; one past them restarts it, which stops
    /// the other shape's in turn.
    #[tokio::test]
    async fn a_return_to_the_stopped_shape_is_served_from_disk_or_restarts_it() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out-h2640.ts".to_owned(), "out-hevc0.ts".to_owned()],
            extra_files: vec!["out-h264.m3u8".to_owned(), "out-hevc.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "ts");
        let shape = |codec: &str| HlsStreamRequest {
            video_codec: Some(codec.to_owned()),
            ..req()
        };
        let (h264, hevc) = (shape("h264"), shape("hevc"));
        let running = || -> Vec<String> {
            let jobs = mgr.manager.unfinished_jobs_of(Some("dev"), Some("sess"));
            jobs.into_iter().map(|job| job.path).collect()
        };
        let playlist = |codec: &str| {
            let path = tmp.path().join(format!("out-{codec}.m3u8"));
            path.to_string_lossy().into_owned()
        };

        mgr.dynamic_segment(&h264, 0, false).await.unwrap();
        // Every fake ffmpeg writes both outputs: the other shape must start one.
        std::fs::remove_file(tmp.path().join("out-hevc0.ts")).unwrap();
        mgr.dynamic_segment(&hevc, 0, false).await.unwrap();
        assert_eq!(running(), [playlist("hevc")]);

        mgr.dynamic_segment(&h264, 0, false).await.unwrap();
        assert_eq!(spawns.requests.lock().unwrap().len(), 2, "not from disk");
        assert_eq!(running(), [playlist("hevc")]);

        // Past what the stopped job wrote: it restarts at 10, whose segment
        // never appears.
        let parked = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            mgr.dynamic_segment(&h264, 10, false),
        )
        .await;
        assert!(parked.is_err(), "segment 10 was answered: {parked:?}");
        assert_eq!(spawns.requests.lock().unwrap().len(), 3, "no restart");
        assert_eq!(running(), [playlist("h264")]);
    }

    /// A restart on a superseded job's output that is refused leaves that job
    /// registered: the files it keeps still have the owner a stop or the idle
    /// reaper deletes them with.
    #[tokio::test]
    async fn a_refused_restart_leaves_a_superseded_job_the_owner_of_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let limits = TranscodeLimits {
            server: 1,
            per_user: 0,
        };
        let (mgr, ..) = manager_limited(tmp.path(), capped_script(), "ts", None, limits);
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        let job = mgr
            .manager
            .unfinished_jobs_of(Some("dev"), Some("sess"))
            .remove(0);
        mgr.manager.supersede(&job).await;
        // Another playback takes the only slot, and is being read.
        let held = take_the_slot(&mgr, tmp.path(), None).await;
        let _reading = mgr.manager.begin_request_guard(&held.path, held.job_type);

        let refused = mgr.dynamic_segment(&req(), 10, false).await.map(drop);
        assert_refused(StartPath::Segment, &refused);
        assert!(
            mgr.manager.is_superseded(&job),
            "its files lost their owner"
        );

        // The init path starts a job once the init that job wrote is gone.
        std::fs::remove_file(tmp.path().join("out-1.ts")).unwrap();
        let refused = start_through(&mgr, StartPath::InitSegment, &req()).await;
        assert_refused(StartPath::InitSegment, &refused);
        assert!(
            mgr.manager.is_superseded(&job),
            "its files lost their owner"
        );
    }

    /// Two shapes of one play session write two outputs (gl-860), each under
    /// its own playlist lock, where upstream's share one playlist and its
    /// lock. Starts of both that arrive together still leave one job: neither
    /// misses the other's between its stop and its own registration.
    #[tokio::test(start_paused = true)]
    async fn two_shapes_of_a_play_session_starting_together_leave_one_job() {
        use std::sync::atomic::Ordering;

        let tmp = tempfile::tempdir().unwrap();
        // Every fake ffmpeg writes both outputs; each request is past its
        // "already on disk" checks before the other's job starts.
        let script = FakeScript {
            segment_files: vec!["out-h2640.ts".to_owned(), "out-hevc0.ts".to_owned()],
            extra_files: vec!["out-h264.m3u8".to_owned(), "out-hevc.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "ts");
        let shape = |codec: &str| HlsStreamRequest {
            video_codec: Some(codec.to_owned()),
            ..req()
        };
        let (h264, hevc) = (shape("h264"), shape("hevc"));

        let parked = mgr.planner.label_gate.lock().await;
        let (first, second, ()) = tokio::join!(
            mgr.dynamic_segment(&h264, 0, false),
            mgr.dynamic_segment(&hevc, 0, false),
            async {
                // Without the lock both starts park here, past their stops.
                // With it the second waits for the first's, and this gives up
                // after a second of paused time.
                for _ in 0..100 {
                    if mgr.planner.labels.load(Ordering::SeqCst) == 2 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                drop(parked);
            },
        );

        first.unwrap();
        second.unwrap();
        assert_eq!(spawns.requests.lock().unwrap().len(), 2);
        assert_eq!(
            mgr.manager
                .unfinished_jobs_of(Some("dev"), Some("sess"))
                .len(),
            1,
            "both shapes' jobs were left running"
        );
    }

    #[tokio::test]
    async fn segment_locks_do_not_accumulate_across_playback_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");

        // Each lock handle is dropped at the end of the iteration, exactly as a
        // completed segment request releases it.
        for i in 0..500 {
            let _lock = mgr.playlist_lock(&format!("/cache/session-{i}/out.m3u8"));
        }
        assert_eq!(
            mgr.segment_locks.len(),
            1,
            "a per-session playlist lock must be forgotten once nobody holds it"
        );
    }

    #[tokio::test]
    async fn display_names_are_resolved_only_when_a_transcode_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "ts");
        let labels = || mgr.planner.labels.load(std::sync::atomic::Ordering::SeqCst);

        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        assert_eq!(labels(), 1, "the start names its job");

        // The segment is on disk now: serving it again starts nothing, so it
        // must not resolve names (a database read) either.
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        mgr.variant_playlist(&req(), false).await.unwrap();
        assert_eq!(
            labels(),
            1,
            "a request that starts nothing resolves no names"
        );
    }

    #[tokio::test]
    async fn dynamic_segment_fast_path_when_file_exists() {
        let tmp = tempfile::tempdir().unwrap();
        // Pre-create the segment so the fast path (no spawn) is taken.
        std::fs::write(tmp.path().join("out0.ts"), b"seg").unwrap();
        let (mgr, plans) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let served = mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        assert!(served.path.ends_with("out0.ts"));
        // A segment on disk needs no plan: that is a media-source resolution
        // and an argument build on every segment a client fetches (gl-1254).
        assert!(plans.lock().unwrap().is_empty(), "planned on the fast path");
    }

    /// A request just ahead of a running job waits for it, and a wait starts
    /// nothing, so it plans nothing either (gl-1254).
    #[tokio::test]
    async fn waiting_on_the_running_job_plans_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, plans) = manager_with(tmp.path(), script, "ts");
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        assert_eq!(plans.lock().unwrap().len(), 1, "the start plans");

        let next = tmp.path().join("out1.ts");
        let writer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            std::fs::write(next, b"seg").unwrap();
        });
        let served = mgr.dynamic_segment(&req(), 1, false).await.unwrap();
        writer.await.unwrap();
        assert!(served.path.ends_with("out1.ts"));
        assert_eq!(plans.lock().unwrap().len(), 1, "the wait planned");
    }

    /// A missing segment waits for the running job or restarts it at that
    /// segment, by where the job's front is on disk: Ferrofin's variant of
    /// `GetDynamicSegment`'s decision (its own wait gap, and `.tmp` segments
    /// count). A seek behind the job's start or past the wait gap restarts, and
    /// a request at or just ahead of the front waits, also when the front is a
    /// `.tmp` segment being written out. Segments an earlier, killed job left
    /// on disk are not the running job's front (gl-52).
    #[rstest::rstest]
    #[case::just_ahead_waits(0, &[], 1, false)]
    #[case::at_the_wait_gap_waits(0, &[], SEGMENT_WAIT_GAP, false)]
    #[case::a_seek_past_the_wait_gap_restarts(0, &[], SEGMENT_WAIT_GAP + 1, true)]
    #[case::a_seek_behind_the_jobs_start_restarts(10, &["out11.ts"], 5, true)]
    #[case::a_segment_being_written_out_is_the_front(
        0,
        &["out1.ts", "out2.ts.tmp"],
        2 + SEGMENT_WAIT_GAP,
        false
    )]
    #[case::leftovers_past_a_gap_are_not_the_front(5, &["out15.ts", "out16.ts"], 6, false)]
    #[case::leftovers_below_the_jobs_start_are_not_the_front(
        15,
        &["out0.ts", "out1.ts", "out2.ts"],
        16,
        false
    )]
    #[tokio::test]
    async fn the_running_jobs_front_decides_between_waiting_and_restarting(
        #[case] start: i32,
        #[case] written: &[&str],
        #[case] segment: i32,
        #[case] restarts: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        // The child keeps running, so the job stays live between requests.
        let script = FakeScript {
            segment_files: vec![format!("out{start}.ts")],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "ts");
        mgr.dynamic_segment(&req(), start, false).await.unwrap();
        for name in written {
            std::fs::write(tmp.path().join(name), b"seg").unwrap();
        }

        // The requested segment never appears, so the request parks in the
        // wait on the running job or on the restarted one.
        let parked = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            mgr.dynamic_segment(&req(), segment, false),
        )
        .await;
        assert!(
            parked.is_err(),
            "segment {segment} was answered: {parked:?}"
        );
        assert_eq!(
            spawns.requests.lock().unwrap().len(),
            if restarts { 2 } else { 1 },
            "segment {segment} restarted the transcode: {restarts}"
        );
    }

    /// Until a job's start segment is finished on disk, segments an earlier
    /// job left at or past it are not the job's run: ffmpeg writes a segment's
    /// file only once the segment is finished, so the job is still encoding its
    /// start. A client's retry of that segment, after giving up on the slow
    /// first encode, waits for it instead of killing the job and encoding it
    /// again, and a request past the wait gap from the start is a seek
    /// (gl-1520). This table's job writes nothing, which the table above, whose
    /// job writes its start, cannot express.
    #[rstest::rstest]
    #[case::adjoining_leftovers_do_not_restart_a_retry(&["out6.ts", "out7.ts", "out8.ts"], 5, false)]
    #[case::leftovers_past_a_gap_do_not_restart_a_retry(&["out15.ts", "out16.ts"], 5, false)]
    #[case::nor_while_its_start_is_written_out(&["out5.ts.tmp", "out6.ts", "out7.ts"], 5, false)]
    #[case::within_the_wait_gap_of_its_start_waits(&["out20.ts"], 5 + SEGMENT_WAIT_GAP, false)]
    #[case::past_the_wait_gap_of_its_start_restarts(&["out6.ts", "out7.ts"], 6 + SEGMENT_WAIT_GAP, true)]
    #[tokio::test]
    async fn a_job_whose_start_is_not_finished_is_still_encoding_it(
        #[case] leftovers: &[&str],
        #[case] segment: i32,
        #[case] restarts: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        // The child keeps running and writes nothing, as ffmpeg encoding its
        // first segment.
        let script = FakeScript {
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "ts");
        // The client gives up on the first encode.
        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            mgr.dynamic_segment(&req(), 5, false),
        )
        .await;
        assert!(dropped.is_err(), "segment 5 was answered: {dropped:?}");
        for name in leftovers {
            std::fs::write(tmp.path().join(name), b"seg").unwrap();
        }

        let parked = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            mgr.dynamic_segment(&req(), segment, false),
        )
        .await;
        assert!(
            parked.is_err(),
            "segment {segment} was answered: {parked:?}"
        );
        assert_eq!(
            spawns.requests.lock().unwrap().len(),
            if restarts { 2 } else { 1 },
            "segment {segment} restarted the transcode: {restarts}"
        );
    }

    /// Once the job has served its first segments, rolling deletion may have
    /// removed them: a run that begins past its start is its own, and a
    /// request for a removed segment is a seek back that restarts it.
    #[tokio::test]
    async fn a_seek_back_to_a_segment_rolling_deletion_removed_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "ts");
        drop(mgr.dynamic_segment(&req(), 0, false).await.unwrap());
        for n in [1, 2] {
            std::fs::write(tmp.path().join(format!("out{n}.ts")), b"seg").unwrap();
            drop(mgr.dynamic_segment(&req(), n, false).await.unwrap());
        }
        for n in [0, 1] {
            std::fs::remove_file(tmp.path().join(format!("out{n}.ts"))).unwrap();
        }

        let parked = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            mgr.dynamic_segment(&req(), 1, false),
        )
        .await;
        assert!(parked.is_err(), "segment 1 was answered: {parked:?}");
        assert_eq!(spawns.requests.lock().unwrap().len(), 2, "no restart");
    }

    /// A seek restart deletes the segment the killed job's graceful `q` exit
    /// finalised, cut short, and nothing else: `GetDynamicSegment`'s
    /// `DeleteLastFile` after `KillTranscodingJobs`, choosing the job's own last
    /// write rather than the newest file (gl-1396). What the job finished
    /// before the kill, and an earlier job's segment it did not rewrite, stay
    /// to be served. A job killed hard leaves the `.tmp` it was writing, and
    /// every segment it finished is whole.
    #[rstest::rstest]
    #[case::the_segment_it_was_encoding(&[], &["out1.ts"], &["out1.ts"])]
    #[case::only_the_last_of_two_it_finalised(&[], &["out1.ts", "out2.ts"], &["out2.ts"])]
    #[case::an_earlier_jobs_segment_it_rewrote(&["out1.ts"], &["out1.ts"], &["out1.ts"])]
    #[case::not_an_earlier_jobs_segment_past_it(&["out2.ts"], &["out1.ts"], &["out1.ts"])]
    #[case::not_when_an_earlier_jobs_tmp_follows_it(&["out2.ts.tmp"], &["out1.ts"], &["out1.ts"])]
    #[case::the_tmp_it_had_open_at_the_kill(&["out1.ts.tmp"], &["out1.ts"], &["out1.ts"])]
    #[case::nothing_when_killed_hard_mid_segment(&[], &["out1.ts", "out2.ts.tmp"], &[])]
    #[tokio::test]
    async fn a_seek_restart_deletes_the_segment_the_killed_job_cut_short(
        #[case] leftovers: &[&str],
        #[case] finalised_on_kill: &[&str],
        #[case] deleted: &[&str],
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            kill_files: finalised_on_kill
                .iter()
                .map(|&name| name.to_owned())
                .collect(),
            ..FakeScript::default()
        };
        let (mgr, _, spawns) = manager_full(tmp.path(), script, "ts");
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        for name in leftovers {
            std::fs::write(tmp.path().join(name), b"complete segment\n").unwrap();
        }

        // A seek past the wait gap: the job is killed and one starts at 10,
        // whose segment never appears.
        let parked = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            mgr.dynamic_segment(&req(), 10, false),
        )
        .await;
        assert!(parked.is_err(), "segment 10 was answered: {parked:?}");
        assert_eq!(spawns.requests.lock().unwrap().len(), 2, "no restart");

        for name in ["out0.ts"].iter().chain(leftovers).chain(finalised_on_kill) {
            assert_eq!(
                tmp.path().join(name).exists(),
                !deleted.contains(name),
                "{name} after the restart"
            );
        }
    }

    /// `DynamicHlsController.DeleteFile`: an `IOException` is retried 100 ms
    /// later, five attempts in all; a file already gone is no failure.
    #[rstest::rstest]
    #[case::deleted_at_once("out1.ts", true, 0)]
    #[case::already_gone("out2.ts", false, 0)]
    #[case::retried_until_it_gives_up("not-a-dir/out1.ts", false, 4)]
    #[tokio::test(start_paused = true)]
    async fn the_cut_short_segment_delete_retries_as_delete_file_does(
        #[case] name: &str,
        #[case] exists: bool,
        #[case] retries: u32,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        // A path under a regular file fails with ENOTDIR, an IOException.
        std::fs::write(tmp.path().join("not-a-dir"), b"").unwrap();
        let path = tmp.path().join(name);
        if exists {
            std::fs::write(&path, b"cut short").unwrap();
        }

        let started = tokio::time::Instant::now();
        delete_cut_short_segment(&path).await;

        assert_eq!(started.elapsed(), DELETE_FILE_RETRY_DELAY * retries);
        assert!(!path.exists());
    }

    /// `StopEncodingProcess` does not await `KillTranscodingJobs`; the stop
    /// reports do. Both stop the job first; only the awaiting one returns
    /// once its partial files are gone.
    #[rstest::rstest]
    #[case::stop_encoding(false)]
    #[case::awaiting_deletion(true)]
    #[tokio::test(start_paused = true)]
    async fn only_the_awaiting_stop_waits_for_the_partial_files(#[case] awaiting: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "ts");
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        let segment = tmp.path().join("out0.ts");
        assert!(segment.exists());

        if awaiting {
            mgr.stop_encoding_awaiting_deletion(&req()).await.unwrap();
        } else {
            mgr.stop_encoding(&req()).await.unwrap();
        }

        assert_eq!(mgr.manager.active_job_count(), 0);
        assert_eq!(segment.exists(), !awaiting);
    }

    #[tokio::test]
    async fn serving_an_existing_segment_keeps_the_job_alive() {
        // Serving a segment straight off disk is an active consumer: it must
        // restamp the owning job, or the idle reaper kills the ffmpeg out from
        // under a client that is streaming along happily.
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "ts");
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        let key = tmp.path().join("out.m3u8").to_string_lossy().into_owned();

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let before = mgr
            .manager
            .millis_since_activity(&key, TranscodingJobType::Hls)
            .expect("job registered");
        assert!(before >= 50, "idle clock should have advanced: {before}ms");

        // Segment 0 is on disk now, so this re-serves it off the fast path.
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();

        let after = mgr
            .manager
            .millis_since_activity(&key, TranscodingJobType::Hls)
            .expect("job still registered");
        assert!(
            after < before,
            "serving an on-disk segment must restamp the job: {before}ms -> {after}ms"
        );
    }

    #[test]
    fn segment_containing_finds_the_segment_and_its_start() {
        let starts = [0, 71_200_000, 90_000_000, 133_200_000];
        assert_eq!(segment_containing(&starts, 0), (0, 0));
        assert_eq!(segment_containing(&starts, 71_199_999), (0, 0));
        assert_eq!(segment_containing(&starts, 71_200_000), (1, 71_200_000));
        assert_eq!(segment_containing(&starts, 100_000_000), (2, 90_000_000));
        // Past the last start: the last segment.
        assert_eq!(segment_containing(&starts, 900_000_000), (3, 133_200_000));
        assert_eq!(segment_containing(&[], 50), (0, 0));
    }

    #[tokio::test]
    async fn init_segment_starts_transcode_at_resume_offset() {
        // A resuming client fetches the fMP4 init first; it must start the
        // transcode at the resume segment (not 0) so the cached init matches the
        // seek-offset segments it then plays. 30s / 6s segments → segment 5.
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            // The fake writes the init header + the resume segment on spawn.
            segment_files: vec!["out5.mp4".to_owned()],
            extra_files: vec!["out-1.mp4".to_owned(), "out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, recorded) = manager_with(tmp.path(), script, "mp4");
        let resume_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            start_time_ticks: Some(30 * 10_000_000),
            ..req()
        };
        // Segment id -1 routes to the init serve.
        let served = mgr.dynamic_segment(&resume_req, -1, false).await.unwrap();
        assert!(served.path.ends_with("out-1.mp4"));
        // The init serve started the transcode at the resume segment (5), not 0.
        let calls = recorded.lock().unwrap();
        assert!(
            calls.contains(&(false, Some(5), PlaylistKind::Vod)),
            "expected a plan at resume segment 5, got {calls:?}"
        );
    }

    #[tokio::test]
    async fn a_resumed_remux_init_starts_at_the_keyframe_segment_holding_the_offset() {
        // A remux playlist is cut on the keyframes: with 6 s segments and
        // keyframes at 0, 7.12, 13.32, 19 and 26.5 s the segments start at 0,
        // 7.12, 13.32, 19 and 26.5 s. A resume at 21 s plays segment 3, which
        // starts at 19 s — not segment 3 of 6 s segments (18 s).
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out3.mp4".to_owned()],
            extra_files: vec!["out-1.mp4".to_owned(), "out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let keyframes = ferrofin_keyframes::keyframe_data::KeyframeData::new(
            60 * 10_000_000,
            vec![0, 71_200_000, 133_200_000, 190_000_000, 265_000_000],
        );
        let (mgr, _, _, runtime_ticks) =
            manager_remuxing(tmp.path(), script, "mp4", Some(keyframes));
        let resume_req = HlsStreamRequest {
            media_source_id: Some(uuid::Uuid::from_u128(1).to_string()),
            segment_container: Some("mp4".to_owned()),
            start_time_ticks: Some(210_000_000),
            ..req()
        };

        let served = mgr.dynamic_segment(&resume_req, -1, false).await.unwrap();

        assert!(served.path.ends_with("out-1.mp4"));
        let seen = runtime_ticks.lock().unwrap();
        assert!(
            seen.contains(&(Some(3), 190_000_000)),
            "expected segment 3 planned from 19 s, got {seen:?}"
        );
    }

    #[tokio::test]
    async fn init_segment_without_a_resume_offset_plans_once() {
        // Only `-ss`/`-start_number` vary with the start segment, so a
        // non-resuming init serve (`start == 0`) must not re-plan: the second
        // plan is a full media-source resolution (3 DB round trips) plus an arg
        // rebuild, and it produced a byte-identical plan.
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.mp4".to_owned()],
            extra_files: vec!["out-1.mp4".to_owned(), "out.m3u8".to_owned()],
            exits_immediately: true,
            ..FakeScript::default()
        };
        let (mgr, recorded) = manager_with(tmp.path(), script, "mp4");
        let init_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            ..req()
        };
        let served = mgr.dynamic_segment(&init_req, -1, false).await.unwrap();
        assert!(served.path.ends_with("out-1.mp4"));
        let calls = recorded.lock().unwrap();
        assert_eq!(
            calls.as_slice(),
            &[(false, Some(0), PlaylistKind::Vod)],
            "one plan for a non-resuming init serve"
        );
    }

    #[tokio::test]
    async fn resolve_transcode_file_serves_inside_dir() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("abc0.ts"), b"seg").unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let served = mgr
            .resolve_transcode_file("abc0.ts", false, None)
            .await
            .unwrap();
        assert!(served.path.ends_with("abc0.ts"));
        assert_eq!(served.content_type, "video/mp2t");
    }

    /// Serving a segment prepares the transcode directory, a walk of the whole
    /// tree, on the blocking pool and never inline on a runtime worker: with
    /// the pool's only thread held busy the request cannot finish, which an
    /// inline walk would ignore.
    #[test]
    fn serving_a_segment_prepares_the_directory_on_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("abc0.ts"), b"seg").unwrap();
            let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");

            let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let hog = tokio::task::spawn_blocking(move || {
                busy_tx.send(()).ok();
                release_rx.recv().ok();
            });
            busy_rx.await.unwrap();

            let starved = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                mgr.resolve_transcode_file("abc0.ts", false, None),
            )
            .await;
            assert!(
                starved.is_err(),
                "the segment was served with the blocking pool starved, so the walk ran inline"
            );

            release_tx.send(()).unwrap();
            hog.await.unwrap();
            let served = mgr
                .resolve_transcode_file("abc0.ts", false, None)
                .await
                .unwrap();
            assert!(served.path.ends_with("abc0.ts"));
        });
    }

    /// The legacy routes' existence check runs on the blocking pool too, never
    /// as an inline `stat` on a runtime worker (gl-1325): with the pool's only
    /// thread taken again as soon as the directory is prepared, the request
    /// cannot finish, which an inline check would ignore.
    #[test]
    fn serving_a_segment_checks_the_file_on_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("abc0.ts"), b"seg").unwrap();
            let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");

            // Hold the pool's only thread, so the directory preparation queues.
            let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
            let (release_first, first_rx) = std::sync::mpsc::channel::<()>();
            let first = tokio::task::spawn_blocking(move || {
                busy_tx.send(()).ok();
                first_rx.recv().ok();
            });
            busy_rx.await.unwrap();
            let serve = mgr.resolve_transcode_file("abc0.ts", false, None);
            tokio::pin!(serve);
            let queued = tokio::time::timeout(std::time::Duration::from_millis(10), &mut serve);
            assert!(queued.await.is_err(), "served before the directory was prepared");

            // A second task queued behind the preparation takes the thread next.
            let (release_second, second_rx) = std::sync::mpsc::channel::<()>();
            let second = tokio::task::spawn_blocking(move || {
                second_rx.recv().ok();
            });
            release_first.send(()).unwrap();
            let starved =
                tokio::time::timeout(std::time::Duration::from_millis(250), &mut serve).await;
            assert!(
                starved.is_err(),
                "the segment was served with the blocking pool taken, so the existence check ran inline"
            );

            release_second.send(()).unwrap();
            first.await.unwrap();
            second.await.unwrap();
            let served = serve.await.unwrap();
            assert!(served.path.ends_with("abc0.ts"));
        });
    }

    /// A runtime with a single blocking thread, for the tests that hold it.
    fn one_blocking_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
    }

    /// Polls `serve` with the blocking pool's only thread held busy and asserts
    /// it cannot finish, then frees the thread and returns its output. A check
    /// made inline on the runtime worker would have let it finish (gl-1378).
    async fn needs_the_blocking_pool<F: std::future::Future>(serve: F) -> F::Output {
        let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let hog = tokio::task::spawn_blocking(move || {
            busy_tx.send(()).ok();
            release_rx.recv().ok();
        });
        busy_rx.await.unwrap();
        tokio::pin!(serve);
        let starved = tokio::time::timeout(std::time::Duration::from_millis(250), &mut serve).await;
        assert!(
            starved.is_err(),
            "served with the blocking pool starved, so the existence check ran inline"
        );
        release_tx.send(()).unwrap();
        hog.await.unwrap();
        serve.await
    }

    /// The segment fast path, every current client's segment request, checks
    /// the file on the blocking pool (gl-1378).
    #[test]
    fn a_segment_on_disk_is_checked_on_the_blocking_pool() {
        one_blocking_thread().block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("out0.ts"), b"seg").unwrap();
            let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
            let served = needs_the_blocking_pool(mgr.dynamic_segment(&req(), 0, false))
                .await
                .unwrap();
            assert!(served.path.ends_with("out0.ts"));
        });
    }

    /// The fMP4 init's completeness check runs on the blocking pool (gl-1378).
    #[test]
    fn a_complete_init_is_checked_on_the_blocking_pool() {
        one_blocking_thread().block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("out-1.mp4"), b"moov").unwrap();
            std::fs::write(tmp.path().join("out0.mp4"), b"seg").unwrap();
            let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "mp4");
            let served = needs_the_blocking_pool(mgr.dynamic_segment(&req(), -1, false))
                .await
                .unwrap();
            assert!(served.path.ends_with("out-1.mp4"), "{served:?}");
        });
    }

    /// A progressive stream whose output exists checks it on the blocking pool
    /// (gl-1378).
    #[test]
    fn a_progressive_output_is_checked_on_the_blocking_pool() {
        one_blocking_thread().block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("out.ts"), b"seg").unwrap();
            let (mgr, _, spawns) = manager_full(tmp.path(), FakeScript::default(), "ts");
            let served = needs_the_blocking_pool(mgr.transcode_stream(&req(), false))
                .await
                .unwrap();
            assert!(served.path.ends_with("out.ts"));
            assert!(spawns.requests.lock().unwrap().is_empty(), "spawned");
        });
    }

    /// A live playlist reload checks the playlist on the blocking pool before
    /// it reads it there (gl-1378): with the thread taken again once the check
    /// is through, the reload cannot finish, which an inline check followed by
    /// the read alone would.
    #[test]
    fn a_live_playlist_is_checked_on_the_blocking_pool() {
        one_blocking_thread().block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(
                tmp.path().join("out.m3u8"),
                "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\nout0.ts\n",
            )
            .unwrap();
            let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");

            let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
            let (release_first, first_rx) = std::sync::mpsc::channel::<()>();
            let first = tokio::task::spawn_blocking(move || {
                busy_tx.send(()).ok();
                first_rx.recv().ok();
            });
            busy_rx.await.unwrap();
            let request = req();
            let reload = mgr.live_playlist(&request);
            tokio::pin!(reload);
            let queued = tokio::time::timeout(std::time::Duration::from_millis(10), &mut reload);
            assert!(queued.await.is_err(), "reloaded with the pool held");

            // Queued behind the reload's first hop, so it takes the thread next.
            let (release_second, second_rx) = std::sync::mpsc::channel::<()>();
            let second = tokio::task::spawn_blocking(move || {
                second_rx.recv().ok();
            });
            release_first.send(()).unwrap();
            let starved =
                tokio::time::timeout(std::time::Duration::from_millis(250), &mut reload).await;
            assert!(
                starved.is_err(),
                "reloaded with the pool taken, so the existence check ran inline"
            );

            release_second.send(()).unwrap();
            first.await.unwrap();
            second.await.unwrap();
            assert!(reload.await.unwrap().contains("out0.ts"));
        });
    }

    /// A segment past a running job's front lists the transcode directory for
    /// that front on the blocking pool, never inline on a runtime worker
    /// (gl-1255): the directory holds every segment of every live transcode.
    /// With the pool's only thread held busy the request cannot finish, which
    /// an inline listing would ignore.
    #[test]
    fn the_running_jobs_front_is_listed_on_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            // Whatever starts dies without the segment, so the request
            // answers at once once it is past the listing.
            let script = FakeScript {
                exits_immediately: true,
                ..FakeScript::default()
            };
            let (mgr, _) = manager_with(tmp.path(), script, "ts");
            std::fs::write(tmp.path().join("out0.ts"), b"seg").unwrap();
            mgr.manager.register_job(TranscodingJobHandle {
                play_session_id: Some("sess".to_owned()),
                path: tmp.path().join("out.m3u8").to_string_lossy().into_owned(),
                job_type: TranscodingJobType::Hls,
                device_id: Some("dev".to_owned()),
                live_stream_id: None,
                media_source: None,
                user_id: None,
            });

            let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let hog = tokio::task::spawn_blocking(move || {
                busy_tx.send(()).ok();
                release_rx.recv().ok();
            });
            busy_rx.await.unwrap();

            let starved = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                mgr.dynamic_segment(&req(), 1, false),
            )
            .await;
            assert!(
                starved.is_err(),
                "the request finished with the blocking pool starved, so the listing ran inline"
            );

            release_tx.send(()).unwrap();
            hog.await.unwrap();
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                mgr.dynamic_segment(&req(), 1, false),
            )
            .await
            .expect("the request finishes once the pool is free")
            .unwrap_err();
            assert!(matches!(err, ServiceError::Backend(_)), "got {err:?}");
        });
    }

    /// Upstream `HlsSegmentController.GetFileResult` refreshes the owning
    /// transcode's keep-alive on every legacy segment/playlist serve. Ferrofin
    /// carried the comment but not the call: a client driving playback through
    /// the legacy `hls` routes never restamped `last_activity`, so the idle
    /// reaper killed its ffmpeg 60s in — mid-playback — unless the client also
    /// happened to send playback-progress pings.
    #[tokio::test]
    async fn legacy_serve_refreshes_the_owning_jobs_keep_alive() {
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            ..FakeScript::default()
        };
        let (mgr, _) = manager_with(tmp.path(), script, "ts");
        // Start a real (fake-backed) job so the registry has one to keep alive.
        mgr.dynamic_segment(&req(), 0, false).await.unwrap();
        let key = tmp.path().join("out.m3u8").to_string_lossy().into_owned();

        // Let the idle clock run, then serve one of that job's segments the way
        // the legacy route does.
        std::fs::write(tmp.path().join("out7.ts"), b"seg").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let before = mgr
            .manager
            .millis_since_activity(&key, TranscodingJobType::Hls)
            .expect("job registered");
        assert!(before >= 50, "idle clock should have advanced: {before}ms");

        // The legacy video route names the job's playlist; the response's
        // observer is the keep-alive.
        let served = mgr
            .resolve_transcode_file("out7.ts", false, Some("OUT"))
            .await
            .unwrap();
        assert!(
            served.progress.is_some(),
            "the response holds the job active"
        );

        let after = mgr
            .manager
            .millis_since_activity(&key, TranscodingJobType::Hls)
            .expect("job still registered");
        assert!(
            after < before,
            "legacy serve must restamp the owning job: {before}ms -> {after}ms"
        );

        // Upstream begins the request before PhysicalFile finds the segment
        // missing, so a client polling for one not written yet still restamps
        // the job (its end request pings the timer).
        drop(served);
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let before = mgr
            .manager
            .millis_since_activity(&key, TranscodingJobType::Hls)
            .expect("job registered");
        let err = mgr
            .resolve_transcode_file("out99.ts", false, Some("out"))
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
        let after = mgr
            .manager
            .millis_since_activity(&key, TranscodingJobType::Hls)
            .expect("job still registered");
        assert!(
            after < before,
            "a poll for a missing segment must restamp the job: {before}ms -> {after}ms"
        );
    }

    /// A manager with shared transcode ownership attached (PostgreSQL runtime
    /// shape), over `db` as `owner`, and its fake transcoder.
    async fn manager_owned(
        dir: &Path,
        script: FakeScript,
        container: &str,
        db: &ferrofin_db::Database,
        owner: &str,
    ) -> (Mgr, FakeSegmentTranscoder) {
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster::register_instance(&mut conn, owner, None, "0.4.1", "serving", 60_000)
            .await
            .unwrap();
        ferrofin_db::cluster::set_instance_capabilities(
            &mut conn,
            owner,
            r#"{"encoders":["libx264","libx265"],"hwaccels":[],"max_jobs":4,"max_hw_jobs":0}"#,
            4,
            0,
        )
        .await
        .unwrap();
        drop(conn);
        let planner = FakePlanner {
            dir: dir.to_path_buf(),
            segment_container: container.to_owned(),
            requests: Arc::new(Mutex::new(Vec::new())),
            remux: false,
            runtime_ticks: Arc::new(Mutex::new(Vec::new())),
            run_time_ticks_override: None,
            labels: std::sync::atomic::AtomicUsize::new(0),
            tuner: None,
            label_gate: tokio::sync::Mutex::new(()),
        };
        let transcoder = FakeSegmentTranscoder::new(script);
        let spawns = transcoder.clone();
        let manager = Arc::new(
            TranscodeManagerImpl::new(NoopSessionReporter).with_transcode_ownership(Arc::new(
                ferrofin_mediaencoding::transcoding::ownership::TranscodeOwnership::new(
                    db.clone(),
                    owner,
                ),
            )),
        );
        let paths = Arc::new(FakePaths {
            transcode: dir.to_string_lossy().into_owned(),
        });
        let mgr = HlsStreamManagerImpl::new(
            planner,
            transcoder,
            manager,
            generator(),
            paths,
            TEST_FFMPEG_PATH,
        );
        (mgr, spawns)
    }

    /// DT-05: any pod serves the playlist, init and segment from the owner's
    /// generation on the share; a reader never spawns an encoder of its own.
    #[tokio::test]
    async fn dt_05_any_pod_serves_playlist_init_and_segment() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.mp4".to_owned()],
            extra_files: vec!["out-1.mp4".to_owned(), "out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _owner_spawns) = manager_owned(tmp.path(), script, "mp4", &db, "pod-a").await;
        let (reader, reader_spawns) =
            manager_owned(tmp.path(), FakeScript::default(), "mp4", &db, "pod-b").await;
        let canonical = tmp.path().join("out.m3u8");
        let mp4_req = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            ..req()
        };

        let segment = owner.dynamic_segment(&mp4_req, 0, false).await.unwrap();
        assert!(
            segment.path.contains("/out/gen-0000000001/out0.mp4"),
            "the owner serves from its generation: {}",
            segment.path
        );
        let generation = reader
            .manager
            .transcode_generation(&canonical)
            .await
            .expect("the row names a generation");
        assert_eq!(generation.fence, 1);
        assert_eq!(generation.completed_segment, 0);
        assert_eq!(generation.segment_extension, ".mp4");

        // Write recognisable fMP4 playlist/init content into the owner's still
        // live generation (the owner job has not exited).
        std::fs::write(
            &generation.playlist_path,
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"out-1.mp4\"\n#EXTINF:1.0,\nout0.mp4\n",
        )
        .unwrap();
        std::fs::write(
            Path::new(&generation.staging_dir).join("out-1.mp4"),
            b"init",
        )
        .unwrap();

        let playlist = reader.live_playlist(&mp4_req).await.unwrap();
        assert!(playlist.contains("#EXTINF:1.0"), "{playlist}");
        let init = reader.dynamic_segment(&mp4_req, -1, false).await.unwrap();
        assert_eq!(
            init.path,
            Path::new(&generation.staging_dir)
                .join("out-1.mp4")
                .to_string_lossy()
        );
        let served = reader.dynamic_segment(&mp4_req, 0, false).await.unwrap();
        assert_eq!(
            served.path,
            Path::new(&generation.staging_dir)
                .join("out0.mp4")
                .to_string_lossy()
        );
        assert!(
            reader_spawns.requests.lock().unwrap().is_empty(),
            "the reading pod spawned no encoder"
        );
    }

    async fn attach_reader_entry(
        reader: &Mgr,
        req: &HlsStreamRequest,
        output_path: &Path,
    ) -> ferrofin_traits::media_encoding::TranscodingJobHandle {
        let (plan, _held) = reader
            .plan_with_hold(req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let mut state = plan.state;
        state.wait_for_path = None;
        let request = StartFfMpegRequest {
            program: &reader.ffmpeg_path,
            state: &state,
            output_path: &plan.playlist_path,
            arguments: Vec::new(),
            log_dir: reader.log_dir(),
            working_dir: None,
            env: Vec::new(),
            hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
            enable_hardware_encoding: false,
            user_id: None,
            live_stream: None,
        };
        let handle = reader
            .manager
            .start_ffmpeg(&reader.transcoder, request)
            .await
            .unwrap();
        assert!(reader.manager.is_attached(&handle));
        let _ = output_path;
        handle
    }

    /// R3: a first seek request arriving on a pod with no local attached
    /// entry must fail fast typed Busy, not attach and wait out a timeout.
    #[tokio::test]
    async fn first_request_seek_on_foreign_generation_is_busy_immediately() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), script, "ts", &db, "pod-a").await;
        let (reader, reader_spawns) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        let started = std::time::Instant::now();
        let err = reader
            .dynamic_segment(&req(), 5, false)
            .await
            .expect_err("foreign seek is Busy without a local attach");
        assert!(matches!(err, ServiceError::Busy { .. }), "{err:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(reader_spawns.requests.lock().unwrap().is_empty());
    }

    /// R3: an attached init request whose init is not ready fails fast Busy
    /// instead of detaching, re-attaching and waiting out a timeout.
    #[tokio::test]
    async fn attached_init_without_ready_init_is_busy_fast() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), script, "ts", &db, "pod-a").await;
        let (reader, _) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        let canonical = tmp.path().join("out.m3u8");
        let _handle = attach_reader_entry(&reader, &req(), &canonical).await;
        let started = std::time::Instant::now();
        let err = reader
            .dynamic_segment(&req(), -1, false)
            .await
            .expect_err("attached init without init is Busy");
        assert!(matches!(err, ServiceError::Busy { .. }), "{err:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    /// R2: an attached live-playlist request waits for the owner's atomic
    /// playlist copy to catch up with ffmpeg's writer playlist.
    #[tokio::test]
    async fn live_playlist_waits_for_owner_playlist_copy() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), script, "ts", &db, "pod-a").await;
        let (reader, _) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        let canonical = tmp.path().join("out.m3u8");
        let generation = reader
            .manager
            .transcode_generation(&canonical)
            .await
            .expect("generation");
        let writer = Path::new(&generation.staging_dir).join(".ffmpeg-out.m3u8");
        let fresh = "#EXTM3U\n#EXTINF:1.0,\nout0.ts\n#EXTINF:1.0,\nout1.ts\n";
        std::fs::write(&writer, fresh).unwrap();
        assert_ne!(
            std::fs::read_to_string(&generation.playlist_path).unwrap(),
            fresh
        );
        let owner_manager = owner.manager.clone();
        let publish = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            owner_manager.publish_segments_now().await;
        });
        let playlist = reader.live_playlist(&req()).await.unwrap();
        publish.await.unwrap();
        assert!(playlist.contains("out1.ts"), "{playlist}");
    }

    /// R5: legacy init resolution requires a non-empty init and a committed
    /// start segment on PostgreSQL.
    #[tokio::test]
    async fn legacy_init_requires_non_empty_and_committed_start() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), script, "ts", &db, "pod-a").await;
        let (reader, _) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        let canonical = tmp.path().join("out.m3u8");
        let generation = reader
            .manager
            .transcode_generation(&canonical)
            .await
            .expect("generation");
        let init = Path::new(&generation.staging_dir).join("out-1.ts");
        std::fs::write(&init, b"").unwrap();
        let err = reader
            .resolve_transcode_file("out-1.ts", false, None)
            .await
            .expect_err("empty init is refused");
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
        std::fs::write(&init, b"init-bytes").unwrap();
        let served = reader
            .resolve_transcode_file("out-1.ts", false, None)
            .await
            .expect("non-empty init with committed start serves");
        assert_eq!(served.path, init.to_string_lossy());
        // DT-08: legacy init activity is recorded under the canonical output id.
        let mut conn = db.writer().acquire().await.unwrap();
        let right = ferrofin_db::cluster_transcodes::cluster_activity(&mut conn, "out")
            .await
            .unwrap();
        assert!(
            right.last_activity_at_ms.is_some(),
            "activity under output id"
        );
        let wrong = ferrofin_db::cluster_transcodes::cluster_activity(&mut conn, "out-1")
            .await
            .unwrap();
        assert_eq!(wrong.last_activity_at_ms, None, "no activity under out-1");
    }

    /// An attached entry's seek/kill path must never touch the remote owner's
    /// generation files, and seeking waits for takeover instead.
    #[tokio::test]
    async fn attached_seek_never_deletes_the_remote_generation_segment() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _spawns) = manager_owned(tmp.path(), script, "ts", &db, "pod-a").await;
        let (reader, _reader_spawns) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        let canonical = tmp.path().join("out.m3u8");
        let generation = reader
            .manager
            .transcode_generation(&canonical)
            .await
            .expect("generation");
        let staging = Path::new(&generation.staging_dir).to_path_buf();

        let (plan, _held) = reader
            .plan_with_hold(&req(), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let mut state = plan.state;
        state.wait_for_path = None;
        let request = StartFfMpegRequest {
            program: &reader.ffmpeg_path,
            state: &state,
            output_path: &plan.playlist_path,
            arguments: Vec::new(),
            log_dir: reader.log_dir(),
            working_dir: None,
            env: Vec::new(),
            hardware_acceleration_type: plan.encoding_options.hardware_acceleration_type,
            enable_hardware_encoding: false,
            user_id: None,
            live_stream: None,
        };
        let handle = reader
            .manager
            .start_ffmpeg(&reader.transcoder, request)
            .await
            .unwrap();
        assert!(reader.manager.is_attached(&handle));
        // Simulate the remote owner writing a new segment meanwhile.
        let remote_new = staging.join("out1.ts");
        std::fs::write(&remote_new, b"owner segment").unwrap();
        let err = reader
            .dynamic_segment(&req(), 5, false)
            .await
            .expect_err("attached seek is refused, not restarted locally");
        assert!(matches!(err, ServiceError::Busy { .. }), "{err:?}");
        assert!(remote_new.exists(), "remote owner's segment untouched");
        // Direct kill_for_restart guard also only detaches locally.
        let work = reader.manager.job_playlist_path(&handle).unwrap();
        reader
            .kill_for_restart(&handle, &work, ".ts", 0)
            .await
            .unwrap();
        assert!(remote_new.exists(), "remote owner's segment untouched");
        assert!(staging.join("out0.ts").exists());
    }

    /// Design 6.5: a pod that cannot start (draining) assigns the HLS job
    /// through the row mailbox; the chosen pod's worker re-plans and starts it,
    /// the requester serves the assigned generation, and another pod serves the
    /// committed segment without spawning. SQLite never takes this path.
    #[tokio::test]
    async fn dt_remote_assignment_worker_starts_job_and_any_pod_serves() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let (requester, requester_spawns) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-a").await;
        let script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (worker, worker_spawns) = manager_owned(tmp.path(), script, "ts", &db, "pod-b").await;
        let (reader, reader_spawns) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-c").await;
        // Pod A is draining in the cluster snapshot: it is not a candidate.
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::sql::query(
            r#"UPDATE "FerrofinInstances" SET "Role" = 'draining' WHERE "Id" = 'pod-a'"#,
        )
        .execute(&mut conn)
        .await
        .unwrap();
        drop(conn);

        let worker_loop = async {
            for _ in 0..500 {
                if Box::pin(worker.process_pending_assignments_once()).await > 0 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("worker never saw the assigned mailbox");
        };
        let request = req();
        let (served, ()) = tokio::join!(requester.dynamic_segment(&request, 0, false), worker_loop);
        let served = served.expect("requester serves the remotely started segment");
        assert!(
            served.path.contains("/out/gen-0000000001/out0.ts"),
            "{}",
            served.path
        );
        assert!(
            requester_spawns.requests.lock().unwrap().is_empty(),
            "requester never spawns on a non-candidate node"
        );
        assert_eq!(worker_spawns.requests.lock().unwrap().len(), 1);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = ferrofin_db::cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-b"));
        assert_eq!(row.request_json, None);
        assert_eq!(row.state, "running");
        drop(conn);

        // Any pod serves the committed segment from the share without spawning.
        let from_c = reader
            .dynamic_segment(&req(), 0, false)
            .await
            .expect("another pod serves the committed segment");
        assert_eq!(from_c.path, served.path);
        assert!(reader_spawns.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn progressive_resume_ticks_maps_bytes_to_media_time() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let mut plan = mgr
            .planner
            .plan(&req(), false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        // Runtime fraction: 60 s runtime, 250 of 1000 old bytes = 15 s.
        assert_eq!(progressive_resume_ticks(&plan, 1000, 250), 15 * 10_000_000);
        // Output bitrate wins when known: 1 Mbit/s, 125_000 bytes = 1 s.
        plan.state.output_video_bitrate = Some(1_000_000);
        plan.state.run_time_ticks = None;
        assert_eq!(progressive_resume_ticks(&plan, 1000, 125_000), 10_000_000);
    }

    /// Design 8.6: progressive jobs resolve the current generation's growing
    /// file on every pod and a takeover fences the successor's file path.
    #[tokio::test]
    async fn progressive_generation_is_served_and_fenced_across_pods() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let script = FakeScript {
            extra_files: vec!["out.ts".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), script.clone(), "ts", &db, "pod-a").await;
        let (reader, reader_spawns) = manager_owned(tmp.path(), script, "ts", &db, "pod-b").await;
        let first = owner
            .transcode_stream(&req(), false)
            .await
            .expect("progressive starts");
        assert!(
            first.path.contains("/out/gen-0000000001/out.ts"),
            "{}",
            first.path
        );
        let on_reader = reader
            .transcode_stream(&req(), false)
            .await
            .expect("another pod serves the live generation");
        assert_eq!(on_reader.path, first.path);
        assert!(reader_spawns.requests.lock().unwrap().is_empty());

        // A Range on the live generation reads the existing file at that offset.
        let live_range = reader
            .transcode_stream_with_range(&req(), false, Some(2))
            .await
            .expect("live generation answers a Range from the file");
        assert_eq!(live_range.path, first.path);
        assert_eq!(
            live_range.progressive_range,
            Some(ferrofin_traits::media_encoding::ProgressiveRange {
                start: 2,
                file_offset: 2,
            })
        );
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster_transcodes::expire_lease(&mut conn, "out")
            .await
            .unwrap();
        drop(conn);
        let takeover = reader
            .transcode_stream_with_range(&req(), false, Some(2))
            .await
            .expect("expired progressive generation is taken over");
        assert!(
            takeover.path.contains("/out/gen-0000000002/out.ts"),
            "{}",
            takeover.path
        );
        assert_ne!(takeover.path, first.path);
        assert_eq!(
            takeover.progressive_range,
            Some(ferrofin_traits::media_encoding::ProgressiveRange {
                start: 2,
                file_offset: 0,
            }),
            "a successor generation starts at the offset, so the body starts at byte 0"
        );
        assert_eq!(reader_spawns.requests.lock().unwrap().len(), 1);
        let row = reader
            .manager
            .transcode_generation(&tmp.path().join("out.ts"))
            .await
            .expect("row");
        assert_eq!(row.fence, 2);
        let mut conn = db.writer().acquire().await.unwrap();
        let db_row = ferrofin_db::cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(db_row.output_kind, "progressive");
    }

    /// DT-06: a segment request on another pod after the owner's lease expired
    /// takes the output over with a higher fence at CompletedSegment + 1 and
    /// serves its generation; a far seek after expiry is no longer Busy.
    #[tokio::test]
    async fn dt_06_request_takes_over_an_expired_generation_at_the_next_segment() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let owner_script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), owner_script, "ts", &db, "pod-a").await;
        let (reader, _) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        let segment = owner.dynamic_segment(&req(), 0, false).await.unwrap();
        assert!(segment.path.contains("gen-0000000001"), "{}", segment.path);
        let canonical = tmp.path().join("out.m3u8");

        // A far seek on the live foreign owner is still refused as Busy.
        let err = reader
            .dynamic_segment(&req(), 9, false)
            .await
            .expect_err("live foreign far seek is Busy");
        assert!(matches!(err, ServiceError::Busy { .. }), "{err:?}");

        let mut conn = db.writer().acquire().await.unwrap();
        assert_eq!(
            ferrofin_db::cluster_transcodes::expire_lease(&mut conn, "out")
                .await
                .unwrap(),
            1
        );
        drop(conn);

        // Pod B has no local attached entry: its next request takes over at N+1.
        let (reader, reader_spawns) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        let next_script = FakeScript {
            segment_files: vec!["out1.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let takeover = HlsStreamManagerImpl::new(
            FakePlanner {
                dir: tmp.path().to_path_buf(),
                segment_container: "ts".to_owned(),
                requests: Arc::new(Mutex::new(Vec::new())),
                remux: false,
                runtime_ticks: Arc::new(Mutex::new(Vec::new())),
                run_time_ticks_override: None,
                labels: std::sync::atomic::AtomicUsize::new(0),
                tuner: None,
                label_gate: tokio::sync::Mutex::new(()),
            },
            FakeSegmentTranscoder::new(next_script),
            reader.manager.clone(),
            generator(),
            Arc::new(FakePaths {
                transcode: tmp.path().to_string_lossy().into_owned(),
            }),
            TEST_FFMPEG_PATH,
        );
        let served = takeover.dynamic_segment(&req(), 1, false).await.unwrap();
        assert!(
            served.path.contains("gen-0000000002/out1.ts"),
            "{}",
            served.path
        );
        let _ = reader_spawns;
        let row = reader
            .manager
            .transcode_generation(&canonical)
            .await
            .expect("row");
        assert_eq!(row.fence, 2);
        assert_eq!(row.run_start_segment, 1);
        assert_eq!(row.completed_segment, 1);
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-b"));

        // A segment below the floor is still served from the old generation
        // while it is on the share; once gone it is a 404, never a restart.
        let old = tmp.path().join("out/gen-0000000001/out0.ts");
        assert_eq!(
            takeover
                .dynamic_segment(&req(), 0, false)
                .await
                .unwrap()
                .path,
            old.to_string_lossy()
        );
        std::fs::remove_file(&old).unwrap();
        let err = takeover
            .dynamic_segment(&req(), 0, false)
            .await
            .expect_err("missing old segment is stale");
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
    }

    /// DT-06: a takeover generation's live playlist gets one discontinuity
    /// before its first segment, and a resume below the floor plans at it.
    #[tokio::test]
    async fn dt_06_takeover_playlist_discontinuity_and_floor() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"out-1.ts\"\n\
                    #EXTINF:2.0,\nhls/out/out11.ts\n#EXTINF:2.0,\nhls/out/out12.ts\n";
        let served = live_playlist_text(text, Path::new("/c/out.m3u8"), "ts", Some(11));
        assert_eq!(
            served,
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"out-1.ts\"\n\
             #EXT-X-DISCONTINUITY\n#EXTINF:2.0,\nhls/out/out11.ts\n\
             #EXTINF:2.0,\nhls/out/out12.ts\n"
        );
        assert_eq!(
            live_playlist_text(&served, Path::new("/c/out.m3u8"), "ts", Some(11)),
            served,
            "the tag is never doubled"
        );
        assert_eq!(
            live_playlist_text(text, Path::new("/c/out.m3u8"), "ts", Some(20)),
            text,
            "a playlist below the boundary is untouched"
        );
        assert_eq!(
            live_playlist_text(text, Path::new("/c/out.m3u8"), "ts", None),
            text
        );

        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "mp4");
        let request = HlsStreamRequest {
            segment_container: Some("mp4".to_owned()),
            start_time_ticks: Some(30 * 10_000_000),
            ..req()
        };
        let plan = mgr
            .plan_with_hold(&request, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap()
            .0;
        assert_eq!(mgr.resume_segment(&request, &plan, 0).await.0, 5);
        let (index, start) = mgr.resume_segment(&request, &plan, 8).await;
        assert_eq!(index, 8, "moved up to the generation's first segment");
        assert_eq!(start, 8 * 6 * 10_000_000, "at that segment's playlist time");
        let no_offset = req();
        let plan = mgr
            .plan_with_hold(&no_offset, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap()
            .0;
        assert_eq!(
            mgr.resume_segment(&no_offset, &plan, 8).await,
            (8, 8 * 6 * 10_000_000)
        );
        assert_eq!(mgr.resume_segment(&no_offset, &plan, 0).await, (0, 0));
    }

    /// DT-06: after an expired gen-1 owner, the first live-playlist request
    /// plans the event transcode at CompletedSegment + 1 (not the old
    /// RunStartSegment 0), acquires gen 2 and serves the discontinuity.
    #[tokio::test]
    async fn dt_06_expired_gen1_live_playlist_takes_over_at_next_segment() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let owner_script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), owner_script, "ts", &db, "pod-a").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        // The old generation's playlist is gone (a missing playlist is when
        // the live route starts a job); its committed segment remains.
        std::fs::remove_file(tmp.path().join("out/gen-0000000001/out.m3u8")).unwrap();
        let gen2 = tmp.path().join("out/gen-0000000002");
        std::fs::create_dir_all(&gen2).unwrap();
        std::fs::write(gen2.join("out1.ts"), b"seg1").unwrap();
        std::fs::write(
            gen2.join("out.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nhls/out/out1.ts\n\
             #EXTINF:2.0,\nhls/out/out1.ts\n#EXTINF:2.0,\nhls/out/out1.ts\n",
        )
        .unwrap();
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster_transcodes::expire_lease(&mut conn, "out")
            .await
            .unwrap();
        drop(conn);
        // Register pod-b's serving presence for placement (as manager_owned does).
        let _ = manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        let plans: PlanCalls = Arc::new(Mutex::new(Vec::new()));
        let reader = HlsStreamManagerImpl::new(
            FakePlanner {
                dir: tmp.path().to_path_buf(),
                segment_container: "ts".to_owned(),
                requests: Arc::clone(&plans),
                remux: false,
                runtime_ticks: Arc::new(Mutex::new(Vec::new())),
                run_time_ticks_override: None,
                labels: std::sync::atomic::AtomicUsize::new(0),
                tuner: None,
                label_gate: tokio::sync::Mutex::new(()),
            },
            FakeSegmentTranscoder::new(FakeScript::default()),
            Arc::new(
                TranscodeManagerImpl::new(NoopSessionReporter).with_transcode_ownership(Arc::new(
                    ferrofin_mediaencoding::transcoding::ownership::TranscodeOwnership::new(
                        db.clone(),
                        "pod-b",
                    ),
                )),
            ),
            generator(),
            Arc::new(FakePaths {
                transcode: tmp.path().to_string_lossy().into_owned(),
            }),
            TEST_FFMPEG_PATH,
        );
        let _ = reader.live_playlist(&req()).await;
        assert!(
            plans
                .lock()
                .unwrap()
                .iter()
                .any(|(_, segment, kind)| *segment == Some(1) && *kind == PlaylistKind::Event),
            "event plan at CompletedSegment + 1: {:?}",
            plans.lock().unwrap()
        );
        let generation = reader
            .manager
            .transcode_generation(&tmp.path().join("out.m3u8"))
            .await
            .expect("generation");
        assert_eq!(generation.fence, 2);
        assert_eq!(generation.run_start_segment, 1);
        let text = std::fs::read_to_string(&generation.playlist_path).unwrap();
        assert!(text.contains("#EXTINF"), "{text}");
    }

    /// DT-06: live event-playlist takeover with unknown runtime (live stream
    /// `run_time_ticks == 0`): resume_segment derives the floor index/time from
    /// the configured segment length instead of falling back to 0, so the
    /// takeover succeeds once and does not bump fence/attempt in a loop.
    #[tokio::test]
    async fn dt_06_live_event_takeover_with_unknown_runtime_does_not_loop() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let owner_script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), owner_script, "ts", &db, "pod-a").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        std::fs::remove_file(tmp.path().join("out/gen-0000000001/out.m3u8")).unwrap();
        let gen2 = tmp.path().join("out/gen-0000000002");
        std::fs::create_dir_all(&gen2).unwrap();
        std::fs::write(gen2.join("out1.ts"), b"seg1").unwrap();
        std::fs::write(
            gen2.join("out.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nhls/out/out1.ts\n\
             #EXTINF:2.0,\nhls/out/out1.ts\n#EXTINF:2.0,\nhls/out/out1.ts\n",
        )
        .unwrap();
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster_transcodes::expire_lease(&mut conn, "out")
            .await
            .unwrap();
        drop(conn);
        let _ = manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        let plans: PlanCalls = Arc::new(Mutex::new(Vec::new()));
        let reader = HlsStreamManagerImpl::new(
            FakePlanner {
                dir: tmp.path().to_path_buf(),
                segment_container: "ts".to_owned(),
                requests: Arc::clone(&plans),
                remux: false,
                runtime_ticks: Arc::new(Mutex::new(Vec::new())),
                run_time_ticks_override: Some(0),
                labels: std::sync::atomic::AtomicUsize::new(0),
                tuner: None,
                label_gate: tokio::sync::Mutex::new(()),
            },
            FakeSegmentTranscoder::new(FakeScript::default()),
            Arc::new(
                TranscodeManagerImpl::new(NoopSessionReporter).with_transcode_ownership(Arc::new(
                    ferrofin_mediaencoding::transcoding::ownership::TranscodeOwnership::new(
                        db.clone(),
                        "pod-b",
                    ),
                )),
            ),
            generator(),
            Arc::new(FakePaths {
                transcode: tmp.path().to_string_lossy().into_owned(),
            }),
            TEST_FFMPEG_PATH,
        );
        assert!(reader.live_playlist(&req()).await.is_ok());
        let row = reader
            .manager
            .transcode_generation(&tmp.path().join("out.m3u8"))
            .await
            .expect("generation");
        assert_eq!(row.fence, 2);
        assert_eq!(row.run_start_segment, 1);
        assert!(
            plans
                .lock()
                .unwrap()
                .iter()
                .any(|(_, segment, kind)| *segment == Some(1) && *kind == PlaylistKind::Event),
            "event plan at floor 1: {:?}",
            plans.lock().unwrap()
        );
        // A second reload serves the published playlist without another claim.
        let _ = reader.live_playlist(&req()).await;
        let again = reader
            .manager
            .transcode_generation(&tmp.path().join("out.m3u8"))
            .await
            .expect("generation");
        assert_eq!(again.fence, 2, "no fence bump loop");
        let mut conn = db.writer().acquire().await.unwrap();
        let db_row = ferrofin_db::cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(db_row.attempt, 1, "no attempt bump loop");
    }

    /// DT-06: a handoff row with gen-1 RunStartSegment 0 and CompletedSegment
    /// 0 plans the takeover event playlist at HandoffSegment + 1.
    #[tokio::test]
    async fn dt_06_handoff_live_playlist_takes_over_at_next_segment() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let owner_script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), owner_script, "ts", &db, "pod-a").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        // The old generation's playlist is gone (a missing playlist is when
        // the live route starts a job); its committed segment remains.
        std::fs::remove_file(tmp.path().join("out/gen-0000000001/out.m3u8")).unwrap();
        let mut conn = db.writer().acquire().await.unwrap();
        let row = ferrofin_db::cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        assert!(
            ferrofin_db::cluster_transcodes::handoff(
                &mut conn,
                "out",
                "pod-a",
                row.fencing_token,
                0,
                60_000
            )
            .await
            .unwrap()
        );
        assert!(
            ferrofin_db::cluster_transcodes::release(&mut conn, "out", "pod-a", row.fencing_token)
                .await
                .unwrap()
        );
        drop(conn);
        let gen2 = tmp.path().join("out/gen-0000000002");
        std::fs::create_dir_all(&gen2).unwrap();
        std::fs::write(gen2.join("out1.ts"), b"seg1").unwrap();
        std::fs::write(
            gen2.join("out.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nhls/out/out1.ts\n\
             #EXTINF:2.0,\nhls/out/out1.ts\n#EXTINF:2.0,\nhls/out/out1.ts\n",
        )
        .unwrap();
        // Register pod-b's serving presence for placement (as manager_owned does).
        let _ = manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        let plans: PlanCalls = Arc::new(Mutex::new(Vec::new()));
        let reader = HlsStreamManagerImpl::new(
            FakePlanner {
                dir: tmp.path().to_path_buf(),
                segment_container: "ts".to_owned(),
                requests: Arc::clone(&plans),
                remux: false,
                runtime_ticks: Arc::new(Mutex::new(Vec::new())),
                run_time_ticks_override: None,
                labels: std::sync::atomic::AtomicUsize::new(0),
                tuner: None,
                label_gate: tokio::sync::Mutex::new(()),
            },
            FakeSegmentTranscoder::new(FakeScript::default()),
            Arc::new(
                TranscodeManagerImpl::new(NoopSessionReporter).with_transcode_ownership(Arc::new(
                    ferrofin_mediaencoding::transcoding::ownership::TranscodeOwnership::new(
                        db.clone(),
                        "pod-b",
                    ),
                )),
            ),
            generator(),
            Arc::new(FakePaths {
                transcode: tmp.path().to_string_lossy().into_owned(),
            }),
            TEST_FFMPEG_PATH,
        );
        let _ = reader.live_playlist(&req()).await;
        assert!(
            plans
                .lock()
                .unwrap()
                .iter()
                .any(|(_, segment, kind)| *segment == Some(1) && *kind == PlaylistKind::Event),
            "event plan at HandoffSegment + 1: {:?}",
            plans.lock().unwrap()
        );
        let generation = reader
            .manager
            .transcode_generation(&tmp.path().join("out.m3u8"))
            .await
            .expect("generation");
        assert_eq!(generation.fence, 2);
        assert_eq!(generation.run_start_segment, 1);
    }

    /// DT-06: a missing stale segment below the takeover floor before takeover
    /// is a 404 without mutating the row (no abandon/fence bump).
    #[tokio::test]
    async fn dt_06_missing_stale_segment_before_takeover_is_404_without_row_change() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let owner_script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), owner_script, "ts", &db, "pod-a").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        std::fs::remove_file(tmp.path().join("out/gen-0000000001/out0.ts")).unwrap();
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster_transcodes::expire_lease(&mut conn, "out")
            .await
            .unwrap();
        let before = ferrofin_db::cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        drop(conn);
        let (reader, reader_spawns) =
            manager_owned(tmp.path(), FakeScript::default(), "ts", &db, "pod-b").await;
        let err = reader
            .dynamic_segment(&req(), 0, false)
            .await
            .expect_err("stale missing segment is 404");
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
        assert!(reader_spawns.requests.lock().unwrap().is_empty());
        let mut conn = db.writer().acquire().await.unwrap();
        let after = ferrofin_db::cluster_transcodes::by_id(&mut conn, "out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.fencing_token, before.fencing_token);
        assert_eq!(after.attempt, before.attempt);
        assert_eq!(after.state, before.state);
    }

    /// DT-06: a stale attached entry is detached promptly on lease expiry and
    /// the same request takes over, without waiting out the attached timeout.
    #[tokio::test]
    async fn dt_06_stale_attached_entry_is_detached_and_takes_over() {
        let db = ferrofin_db::test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let owner_script = FakeScript {
            segment_files: vec!["out0.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (owner, _) = manager_owned(tmp.path(), owner_script, "ts", &db, "pod-a").await;
        owner.dynamic_segment(&req(), 0, false).await.unwrap();
        let takeover_script = FakeScript {
            segment_files: vec!["out1.ts".to_owned()],
            extra_files: vec!["out.m3u8".to_owned()],
            exits_immediately: false,
            ..FakeScript::default()
        };
        let (reader, reader_spawns) =
            manager_owned(tmp.path(), takeover_script, "ts", &db, "pod-b").await;
        let canonical = tmp.path().join("out.m3u8");
        let handle = attach_reader_entry(&reader, &req(), &canonical).await;
        assert!(reader.manager.is_attached(&handle));
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster_transcodes::expire_lease(&mut conn, "out")
            .await
            .unwrap();
        drop(conn);
        let started = std::time::Instant::now();
        let served = reader.dynamic_segment(&req(), 1, false).await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "stale attached wait must not wait out the timeout: {:?}",
            started.elapsed()
        );
        assert!(
            served.path.contains("gen-0000000002/out1.ts"),
            "{}",
            served.path
        );
        assert_eq!(reader_spawns.requests.lock().unwrap().len(), 1);
        let row = reader
            .manager
            .transcode_generation(&canonical)
            .await
            .expect("generation");
        assert_eq!(row.fence, 2);
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-b"));
        assert_eq!(row.run_start_segment, 1);
    }

    #[tokio::test]
    async fn resolve_transcode_file_rejects_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        for name in ["../etc/passwd", "/etc/passwd"] {
            let err = mgr
                .resolve_transcode_file(name, false, None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, ServiceError::InvalidInput(_)),
                "{name}: {err:?}"
            );
        }
        // A symlink that points outside the transcode root is refused too.
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.ts");
        std::fs::write(&secret, b"secret").unwrap();
        std::os::unix::fs::symlink(&secret, tmp.path().join("escape.ts")).unwrap();
        let err = mgr
            .resolve_transcode_file("escape.ts", false, None)
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidInput(_)), "{err:?}");
    }

    #[tokio::test]
    async fn resolve_transcode_file_requires_m3u8_when_asked() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("abc.ts"), b"seg").unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        // A .ts file fails the m3u8 requirement.
        let err = mgr
            .resolve_transcode_file("abc.ts", true, None)
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn resolve_transcode_playlist_serves_m3u8() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("pl.m3u8"), b"#EXTM3U").unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let served = mgr
            .resolve_transcode_file("pl.m3u8", true, None)
            .await
            .unwrap();
        assert_eq!(served.content_type, "application/vnd.apple.mpegurl");
    }

    /// A missing file is upstream's `FileNotFoundException`, a 404, not a 400.
    #[tokio::test]
    async fn missing_transcode_file_is_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        for require_m3u8 in [false, true] {
            let name = if require_m3u8 { "nope.m3u8" } else { "nope.ts" };
            let err = mgr
                .resolve_transcode_file(name, require_m3u8, None)
                .await
                .unwrap_err();
            assert!(matches!(err, ServiceError::NotFound(_)), "{name}: {err:?}");
        }
    }

    /// `GetHlsVideoSegmentLegacy` serves a segment only when the transcode
    /// folder holds a `.m3u8` or a file of the segment's extension whose path
    /// contains `{playlistId}` (`OrdinalIgnoreCase`); otherwise it is
    /// `NotFound("Hls segment not found.")`, before the file itself is looked
    /// up. The traversal check still comes first.
    #[tokio::test]
    async fn legacy_video_segment_needs_a_file_of_its_playlist() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("pl7.m3u8"), b"#EXTM3U").unwrap();
        std::fs::write(tmp.path().join("9.ts"), b"seg").unwrap();
        std::fs::write(tmp.path().join("only3.ts"), b"seg").unwrap();
        std::fs::write(tmp.path().join("wrongext.mp4"), b"seg").unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        let not_found = |err: ServiceError| match err {
            ServiceError::NotFound(message) => message,
            other => panic!("expected a 404, got {other:?}"),
        };

        std::fs::write(tmp.path().join("UP8.M3U8"), b"#EXTM3U").unwrap();
        // The folder's own path is searched too, as upstream searches it.
        let folder = tmp
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for playlist in ["pl7", "PL7", "only", "pl7.m3", "up8", folder.as_str()] {
            let served = mgr
                .resolve_transcode_file("9.ts", false, Some(playlist))
                .await
                .unwrap();
            assert!(served.path.ends_with("9.ts"), "{playlist}");
        }
        // The whole path is searched, so the misses name nothing a temporary
        // directory could hold; `wrongext.mp4` is neither a playlist nor a `.ts`.
        for playlist in ["absent-playlist", "wrongext"] {
            let err = mgr
                .resolve_transcode_file("9.ts", false, Some(playlist))
                .await
                .unwrap_err();
            assert_eq!(not_found(err), "Hls segment not found.", "{playlist}");
        }
        // The playlist lookup comes before the file's: a missing segment of a
        // playlist that exists is the plain 404.
        let err = mgr
            .resolve_transcode_file("missing.ts", false, Some("absent-playlist"))
            .await
            .unwrap_err();
        assert_eq!(not_found(err), "Hls segment not found.");
        let err = mgr
            .resolve_transcode_file("missing.ts", false, Some("pl7"))
            .await
            .unwrap_err();
        assert_ne!(not_found(err), "Hls segment not found.");
        // A name that escapes the folder is refused whatever the playlist.
        let err = mgr
            .resolve_transcode_file("../etc/passwd", false, Some("pl7"))
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidInput(_)), "{err:?}");

        // An empty folder holds no playlist.
        let empty = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(empty.path(), FakeScript::default(), "ts");
        let err = mgr
            .resolve_transcode_file("9.ts", false, Some("pl7"))
            .await
            .unwrap_err();
        assert_eq!(not_found(err), "Hls segment not found.");
    }

    #[tokio::test]
    async fn stop_encoding_is_ok() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        assert!(mgr.stop_encoding(&req()).await.is_ok());
    }

    #[tokio::test]
    async fn ping_transcoding_job_is_ok_and_validates_id() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        // Pinging a session with no live job is a successful no-op.
        assert!(mgr.ping_transcoding_job("play-1", Some(true)).await.is_ok());
        // An empty play-session id is rejected.
        assert!(matches!(
            mgr.ping_transcoding_job("", None).await,
            Err(ServiceError::InvalidInput(_))
        ));
    }

    /// `GetTranscodingJob(playSessionId)`, which `ValidatePlayMethod` asks: the
    /// registry's job for the play session, matched without regard to case.
    #[tokio::test]
    async fn get_transcoding_job_finds_the_play_sessions_job() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, _) = manager_with(tmp.path(), FakeScript::default(), "ts");
        assert!(mgr.get_transcoding_job("play-1").await.unwrap().is_none());
        mgr.manager.register_job(TranscodingJobHandle {
            play_session_id: Some("play-1".to_owned()),
            path: tmp.path().join("job.m3u8").to_string_lossy().into_owned(),
            job_type: TranscodingJobType::Hls,
            device_id: Some("dev".to_owned()),
            live_stream_id: None,
            media_source: None,
            user_id: None,
        });
        for id in ["play-1", "PLAY-1"] {
            let job = mgr.get_transcoding_job(id).await.unwrap();
            assert_eq!(
                job.and_then(|job| job.play_session_id).as_deref(),
                Some("play-1"),
                "{id}"
            );
        }
        assert!(mgr.get_transcoding_job("play-2").await.unwrap().is_none());
        assert!(mgr.get_transcoding_job("").await.unwrap().is_none());
    }

    #[test]
    fn segment_extension_and_mime_mapping() {
        assert_eq!(segment_file_extension("ts"), ".ts");
        assert_eq!(segment_file_extension("mp4"), ".mp4");
        assert_eq!(segment_file_extension(""), ".ts");
        assert_eq!(segment_file_extension("MP4"), ".mp4");
        assert_eq!(mime_for_extension(".m3u8"), "application/vnd.apple.mpegurl");
        assert_eq!(mime_for_extension("ts"), "video/mp2t");
        assert_eq!(mime_for_extension(".aac"), "audio/aac");
        assert_eq!(mime_for_extension(".mp3"), "audio/mpeg");
        assert_eq!(mime_for_extension(".zzz"), "application/octet-stream");
    }

    #[test]
    fn segment_file_mirrors_get_segment_path() {
        let p = segment_file(Path::new("/c/out.m3u8"), 4, ".ts");
        assert_eq!(p, Path::new("/c/out4.ts"));
    }

    #[test]
    fn current_transcoding_index_is_the_end_of_the_jobs_own_run() {
        let dir = tempfile::tempdir().unwrap();
        let playlist = dir.path().join("abc123.m3u8");
        let write = |name: &str| std::fs::write(dir.path().join(name), b"x").unwrap();
        // Nothing produced yet.
        assert_eq!(current_transcoding_index(&playlist, ".ts", 0, false), None);
        // A job from 0 wrote segments 0,1,2 beside its playlist and a foreign file.
        for n in [0, 1, 2] {
            write(&format!("abc123{n}.ts"));
        }
        write("abc123.m3u8");
        write("other9.ts"); // different stem
        assert_eq!(
            current_transcoding_index(&playlist, ".ts", 0, false),
            Some(2)
        );
        // A `temp_file` segment being written out counts.
        write("abc1233.ts.tmp");
        assert_eq!(
            current_transcoding_index(&playlist, ".ts", 0, false),
            Some(3)
        );
        // A killed job's 20 and 21 lie past a gap: not this job's front (gl-52).
        write("abc12320.ts");
        write("abc12321.ts");
        assert_eq!(
            current_transcoding_index(&playlist, ".ts", 0, false),
            Some(3)
        );
        // For the job that started at 20, 0 to 3 are an earlier job's.
        assert_eq!(
            current_transcoding_index(&playlist, ".ts", 20, false),
            Some(21)
        );
        // A job started at 19 whose first segment rolling deletion removed:
        // it has served one.
        assert_eq!(
            current_transcoding_index(&playlist, ".ts", 19, true),
            Some(21)
        );
        // Before it has, it is still encoding 19 and 20 and 21 are an earlier
        // job's (gl-1520).
        assert_eq!(current_transcoding_index(&playlist, ".ts", 19, false), None);
        // Nothing of a job started at 30 is on disk yet.
        assert_eq!(current_transcoding_index(&playlist, ".ts", 30, false), None);
        // The fMP4 init (`{stem}-1.mp4`) is not a segment of any job.
        write("abc123-1.mp4");
        assert_eq!(current_transcoding_index(&playlist, ".mp4", 0, false), None);
    }

    #[test]
    fn the_wait_or_restart_decision_reads_the_running_jobs_range() {
        use super::should_wait_for_running_job;
        // Job just spawned at 5, nothing on disk (not even a .tmp): wait for
        // what it is about to write, never kill — a retry in the first-segment
        // window used to kill/restart-loop the cast receiver's playback.
        assert!(should_wait_for_running_job(5, None, 5));
        assert!(should_wait_for_running_job(5, None, 5 + SEGMENT_WAIT_GAP));
        // A segment before its start is one it never writes, and one past the
        // gap is a seek.
        assert!(!should_wait_for_running_job(5, None, 4));
        assert!(!should_wait_for_running_job(5, None, 6 + SEGMENT_WAIT_GAP));
        // At the encoder's front: wait (upstream waits on ==, Ferrofin used to
        // restart here).
        assert!(should_wait_for_running_job(0, Some(3), 3));
        // Just ahead (within the read-ahead gap): wait.
        assert!(should_wait_for_running_job(0, Some(3), 5));
        // Behind the front (backward seek) or far ahead (forward seek): restart.
        assert!(!should_wait_for_running_job(0, Some(3), 2));
        assert!(!should_wait_for_running_job(0, Some(3), 6));
    }

    #[tokio::test]
    async fn progressive_head_plans_without_spawn_and_get_reuses_the_single_output() {
        use ferrofin_traits::media_encoding::TranscodeManager as _;
        let directory = tempfile::tempdir().unwrap();
        let (manager, calls, spawns) = manager_full(
            directory.path(),
            FakeScript {
                extra_files: vec!["out.ts".to_owned()],
                exits_immediately: true,
                ..FakeScript::default()
            },
            "ts",
        );
        let mut request = req();
        request.is_head_request = true;
        let head = manager.transcode_stream(&request, false).await.unwrap();
        assert!(head.path.ends_with("out.ts"));
        assert!(!Path::new(&head.path).exists());
        assert!(spawns.requests.lock().unwrap().is_empty());
        request.is_head_request = false;
        let first = manager.transcode_stream(&request, false).await.unwrap();
        let second = manager.transcode_stream(&request, false).await.unwrap();
        assert_eq!(first.path, second.path);
        assert_eq!(first.content_type, second.content_type);
        assert_eq!(spawns.requests.lock().unwrap().len(), 1);
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|call| *call == (false, None, PlaylistKind::Progressive))
        );
        assert!(
            manager
                .manager
                .get_transcoding_job_by_path(&first.path, TranscodingJobType::Progressive)
                .await
                .unwrap()
                .is_some()
        );
        let observer = first.progress.unwrap();
        assert!(observer.is_progressive());
    }
}
