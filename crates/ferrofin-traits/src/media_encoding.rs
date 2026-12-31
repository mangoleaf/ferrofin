//! Media-encoding **service** traits — the ffmpeg seam.
//!
//! Ports of `IMediaEncoder`, `ITranscodeManager`, `ISubtitleEncoder`, and
//! `IAttachmentExtractor` in `MediaBrowser.Controller.MediaEncoding`. These wrap
//! the ffmpeg/ffprobe subprocess: probing media, extracting frames and
//! subtitles and attachments, and managing live transcode jobs.
//!
//! Port rules applied:
//! - Item **identity** arguments become [`uuid::Uuid`]; the domain `BaseItem`
//!   receivers of `GetSubtitles`/`GetAttachment` become an [`item_id`](Uuid).
//! - `MediaSource` / `MediaStream` / `MediaAttachment` value types are reused
//!   from `ferrofin-model` ([`MediaSourceInfo`]/[`MediaStream`]/[`MediaAttachment`]).
//! - `Task<T>` becomes `async fn -> Result<T, ServiceError>`; `Task` becomes
//!   `Result<(), ServiceError>`; `CancellationToken`/`IProgress`/`ProcessPriorityClass`
//!   are dropped for v1.
//! - Streams (`Task<Stream>`) become `Result<Vec<u8>, ServiceError>` — the trait
//!   returns the produced bytes rather than leaking `std::io::Stream` shapes.
//! - The deeply ffmpeg-internal hardware-capability probes (`IsVaapiDevice*`/…)
//!   and the `EncodingJobInfo`/`StreamState` coupled command-building methods
//!   live with the encoder implementation, not on this seam. `SupportsEncoder`
//!   is the exception the playback negotiation needs: [`EncoderSupport`].
//!
//! Every trait is object-safe and carries a `_assert_object_safe_*` assertion.
//!
//! Port note: `IMediaEncoder.GetMediaInfo` returns a rich `MediaInfo` probe
//! result. [`MediaEncoder::get_media_info`] returns the narrower
//! [`MediaSourceInfo`] (streams/container) most callers need;
//! [`MediaEncoder::get_media_info_full`] returns the full
//! [`MediaInfo`] including the embedded
//! metadata the library scan reads from audio tags.

use async_trait::async_trait;
use ferrofin_model::drawing::ImageFormat;
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities::Video3DFormat;
use ferrofin_model::entities_media::{MediaAttachment, MediaStream};
use ferrofin_model::media_info::MediaInfo;
use uuid::Uuid;

use crate::error::ServiceError;
use crate::filesystem::OpenedFile;

/// A parked media-probe request: which file to probe and how.
///
/// Port of `MediaEncoding/MediaInfoRequest.cs` reduced to the fields the seam
/// needs: the media source and whether the item is audio-only (the C# type also
/// carries an `ExtractChapters` flag, kept here).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfoRequest {
    /// The media source to probe.
    pub media_source: MediaSourceInfo,
    /// Whether chapter markers should be extracted during the probe.
    pub extract_chapters: bool,
    /// Whether the item is known to be audio-only (skips video-stream probing).
    pub media_is_audio: bool,
}

/// Distinguishes the kind of transcode a job is performing.
///
/// Port of `MediaEncoding/TranscodingJobType.cs`. Not a wire type — it is
/// service-internal state, so it lives here rather than in `ferrofin-model`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TranscodingJobType {
    /// A progressive (single-file) transcode.
    Progressive,
    /// An HLS (segmented) transcode.
    Hls,
    /// A DASH (segmented) transcode.
    Dash,
}

/// A handle to a running transcode job.
///
/// Port of the identity/reporting subset of `MediaEncoding/TranscodingJob.cs`.
/// The full C# type owns the ffmpeg `Process` and mutable progress counters;
/// the seam only needs to *name* a job (by play-session id, path, and type) and
/// report its current progress, so this carries that identifying surface, plus
/// the source the job reads and the user it was started for, which a later
/// stream request of the same play session reads
/// ([`Self::media_source_for`]).
#[derive(Debug, Clone, PartialEq)]
pub struct TranscodingJobHandle {
    /// The playback-session id this job serves, if any.
    pub play_session_id: Option<String>,
    /// The output path of the transcoded file.
    pub path: String,
    /// The kind of transcode.
    pub job_type: TranscodingJobType,
    /// The id of the device the job is streaming to, if known.
    pub device_id: Option<String>,
    /// The live stream the job's client opened and named, if any (C#
    /// `TranscodingJob.LiveStreamId`). `None` for one the server opened for the
    /// job, which the job closes itself.
    ///
    /// Teardown closes it when no session still needs it, so a client that
    /// vanishes without a `PlaybackStopped` does not hold a tuner open.
    pub live_stream_id: Option<String>,
    /// The source the job reads (C# `TranscodingJob.MediaSource`), which a
    /// stream request naming the job's play session reads too
    /// ([`MediaSourceManager::get_stream_media_source`](crate::library::MediaSourceManager::get_stream_media_source)).
    /// `None` for a job registered without one.
    pub media_source: Option<std::sync::Arc<MediaSourceInfo>>,
    /// The authenticated user the job was started for; `None` for a userless
    /// API key and for a job registered without one.
    pub user_id: Option<Uuid>,
}

impl TranscodingJobHandle {
    /// The job's source as a stream request for `user_id` reads it
    /// (`StreamingHelpers.GetStreamingState`'s `currentJob.MediaSource`).
    ///
    /// A request naming a user reads only a job started for that user: the
    /// stream routes hold such a request to what the user may open, which the
    /// job's own request passed. A request naming none (no credential, an API
    /// key) reads any job's, as upstream.
    #[must_use]
    pub fn media_source_for(&self, user_id: Option<Uuid>) -> Option<&MediaSourceInfo> {
        self.media_source
            .as_deref()
            .filter(|_| user_id.is_none() || self.user_id == user_id)
    }
}

/// The version of the deterministic output-id hash (`DT-15`).
///
/// The algorithm is frozen in `output_id` in the server planner; a row written
/// under another version never attaches to a request with this one.
pub const OUTPUT_HASH_VERSION: u32 = 1;

/// What one node can transcode with, as `FerrofinInstances` records it.
///
/// Probed once at boot from the running ffmpeg ([`CapabilityProbe`]) and stored
/// as JSON in the instance row, so placement on any pod sees the same set. The
/// lists are bounded by ffmpeg's own encoder and hwaccel names, never by
/// request data.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct TranscodeCapabilities {
    /// The ffmpeg encoder names the node has (`libx264`, `h264_qsv`, …).
    pub encoders: Vec<String>,
    /// The `-hwaccels` names it has (`qsv`, `vaapi`, `cuda`, …).
    pub hwaccels: Vec<String>,
    /// How many transcodes it runs at once.
    pub max_jobs: u32,
    /// How many of those may use a hardware encoder (`0` = no separate cap).
    pub max_hw_jobs: u32,
}

impl TranscodeCapabilities {
    /// Whether the node carries `encoder`, ignoring ASCII case as ffmpeg's
    /// capability lists do.
    #[must_use]
    pub fn supports_encoder(&self, encoder: &str) -> bool {
        self.encoders
            .iter()
            .any(|own| own.eq_ignore_ascii_case(encoder))
    }
}

/// What a node can transcode with, injectable so CI without a GPU can test
/// placement with scripted sets (`DT-10`).
///
/// The real implementation reads the probed ffmpeg; tests return a fake.
pub trait CapabilityProbe: Send + Sync {
    /// The capabilities of the node this probe runs on. Pure data: no ffmpeg
    /// runs here.
    fn probe(&self) -> TranscodeCapabilities;
}

/// One node as placement sees it: what it can run and how loaded it is.
///
/// The load counts come from the transcode jobs table, never from a pod's
/// self-report: a pod is stale about itself exactly when it is dying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeCapacity {
    /// `FerrofinInstances.Id`.
    pub instance_id: String,
    /// `starting`, `serving` or `draining`.
    pub role: String,
    /// Whether its presence row has not expired. A hint for placement only:
    /// the job lease is what decides who may publish.
    pub presence_valid: bool,
    /// What it can transcode with.
    pub capabilities: TranscodeCapabilities,
    /// Jobs it owns that hold a slot.
    pub active_jobs: u32,
    /// Hardware-encoding jobs among them.
    pub active_hw_jobs: u32,
}

/// What one transcode needs from a node, for placement (`DT-04`).
#[derive(Debug, Clone, Copy)]
pub struct TranscodeNeed<'a> {
    /// The requested output video codec (`h264`, `hevc`, …), or `copy`/`None`
    /// when the video is not re-encoded.
    pub output_codec: Option<&'a str>,
    /// Whether the job re-encodes any stream (a copy/remux holds no slot and
    /// needs no encoder).
    pub encodes: bool,
    /// The accelerator the server is configured for.
    pub hw_type: ferrofin_model::entities::HardwareAccelerationType,
    /// The media's video type, as the encoder matrix takes it.
    pub video_type: Option<ferrofin_model::entities::VideoType>,
    /// Whether hardware encoding is enabled at all.
    pub enable_hardware_encoding: bool,
    /// The pod that already owns a live stream (Live TV), if any: a hard
    /// affinity.
    pub live_stream_owner: Option<&'a str>,
}

/// The play session whose running job a stream request reads its source from
/// (`StreamingHelpers.GetStreamingState`): its `PlaySessionId` when that is not
/// blank and no live stream is named, else `None`.
#[must_use]
pub fn stream_job_session<'a>(
    play_session_id: Option<&'a str>,
    live_stream_id: Option<&str>,
) -> Option<&'a str> {
    let named = |id: &str| !id.trim().is_empty();
    play_session_id.filter(|id| named(id) && !live_stream_id.is_some_and(named))
}

/// A snapshot of a transcode's progress, reported to the session layer.
///
/// Port of the `ReportTranscodingProgress` argument bundle; grouped into one
/// struct so the session reporter's progress call takes one argument.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TranscodingProgress {
    /// The current transcoding position, in ticks (100 ns units).
    pub position_ticks: Option<i64>,
    /// The current output framerate.
    pub framerate: Option<f32>,
    /// The completion percentage (0.0–100.0).
    pub percent_complete: Option<f64>,
    /// The number of bytes transcoded so far.
    pub bytes_transcoded: Option<i64>,
    /// The current output bitrate, in bits per second.
    pub bit_rate: Option<i32>,
}

/// Wraps the ffmpeg/ffprobe subprocess: probing, frame and image extraction.
///
/// Port of the object-safe, domain-tree-free subset of `IMediaEncoder`. The
/// hardware-capability probes and `EncodingJobInfo`-coupled command builders
/// live with the encoder implementation in `ferrofin-mediaencoding`, not on
/// this seam (see the module docs).
#[async_trait]
pub trait MediaEncoder: Send + Sync {
    /// The resolved path to the `ffmpeg` binary. Port of the `EncoderPath`
    /// property.
    fn encoder_path(&self) -> String;

    /// The resolved path to the `ffprobe` binary. Port of the `ProbePath`
    /// property.
    fn probe_path(&self) -> String;

    /// Locates and validates the ffmpeg binary, returning whether a valid one
    /// was found. Port of `SetFFmpegPath()`.
    async fn set_ffmpeg_path(&self) -> Result<bool, ServiceError>;

    /// Probes a media source, returning its container/stream information. Port
    /// of `GetMediaInfo(MediaInfoRequest, …)`; returns the narrower
    /// [`MediaSourceInfo`], and [`Self::get_media_info_full`] the full
    /// [`MediaInfo`] (see the module docs).
    async fn get_media_info(
        &self,
        request: &MediaInfoRequest,
    ) -> Result<MediaSourceInfo, ServiceError>;

    /// Probes a media source and returns the **full** [`MediaInfo`] — the
    /// container/streams *plus* the embedded metadata the normalizer extracts
    /// (album/artists/album-artists/genres/track/disc/year + MusicBrainz ids for
    /// audio). The scanner uses this to enrich music items from their tags.
    ///
    /// The default wraps [`get_media_info`](Self::get_media_info) with no
    /// embedded metadata (so fakes keep working); the ffmpeg-backed encoder
    /// overrides it to return the normalizer's full result.
    async fn get_media_info_full(
        &self,
        request: &MediaInfoRequest,
    ) -> Result<MediaInfo, ServiceError> {
        Ok(MediaInfo {
            media_source: self.get_media_info(request).await?,
            ..MediaInfo::default()
        })
    }

    /// Extracts an embedded cover image from an audio file, returning the path
    /// to the written image. Port of `ExtractAudioImage(path, imageStreamIndex,
    /// …)`.
    async fn extract_audio_image(
        &self,
        path: &str,
        image_stream_index: Option<i32>,
    ) -> Result<String, ServiceError>;

    /// Extracts a single frame from a video as an image, returning the written
    /// path. Port of `ExtractVideoImage(inputFile, container, mediaSource,
    /// videoStream, threedFormat, offset, …)`; `offset` is in ticks.
    async fn extract_video_image(
        &self,
        input_file: &str,
        container: &str,
        media_source: &MediaSourceInfo,
        video_stream: &MediaStream,
        threed_format: Option<Video3DFormat>,
        offset_ticks: Option<i64>,
    ) -> Result<String, ServiceError>;

    /// Extracts one embedded image stream (a still picture or an attachment
    /// ffmpeg exposes as a stream) of a video file to a temporary file in
    /// `format`, returning its path. Port of the `ExtractVideoImage(inputFile,
    /// container, mediaSource, imageStream, imageStreamIndex, targetFormat, …)`
    /// overload `EmbeddedImageProvider` calls. `image_stream` is the picked
    /// embedded-image stream, which the extraction takes as its video stream
    /// (deinterlaced when ffprobe calls it interlaced); an attachment passes
    /// `None`.
    ///
    /// The default reports the operation as unsupported, for encoders (and
    /// test doubles) that only extract frames.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] when the encoder cannot extract images or
    /// ffmpeg produces no picture.
    async fn extract_image_stream(
        &self,
        input_file: &str,
        container: &str,
        media_source: &MediaSourceInfo,
        image_stream: Option<&MediaStream>,
        stream_index: i32,
        format: ImageFormat,
    ) -> Result<String, ServiceError> {
        let _ = (
            input_file,
            container,
            media_source,
            image_stream,
            stream_index,
            format,
        );
        Err(ServiceError::backend(
            "this media encoder cannot extract embedded image streams",
        ))
    }

    /// Builds the ffmpeg input argument for a single file. Port of
    /// `GetInputArgument(string inputFile, MediaSourceInfo)`.
    fn get_input_argument(&self, input_file: &str, media_source: &MediaSourceInfo) -> String;

    /// Formats a tick count as an ffmpeg `-ss`-style time parameter. Port of
    /// `GetTimeParameter(long ticks)`.
    fn get_time_parameter(&self, ticks: i64) -> String;

    /// Converts an image from one file/format to another. Port of
    /// `ConvertImage(inputPath, outputPath)`.
    async fn convert_image(&self, input_path: &str, output_path: &str) -> Result<(), ServiceError>;
}

/// Compile-time assertion that [`MediaEncoder`] is object-safe.
fn _assert_object_safe_media_encoder(_: &dyn MediaEncoder) {}

/// The encoders the probed ffmpeg build has, as the playback negotiation
/// reads them (`IMediaEncoder.SupportsEncoder`), and its hwaccels, as the
/// Intro Skipper's hardware decode reads them (`IMediaEncoder.SupportsHwaccel`).
pub trait EncoderSupport: Send + Sync {
    /// Whether the encoder named `encoder` (an ffmpeg encoder name such as
    /// `libopus`) is available, compared ignoring case.
    fn supports_encoder(&self, encoder: &str) -> bool;

    /// Whether `-hwaccels` lists `hwaccel` (such as `vaapi`), compared
    /// ignoring case. The default lists none.
    fn supports_hwaccel(&self, _hwaccel: &str) -> bool {
        false
    }
}

/// Compile-time assertion that [`EncoderSupport`] is object-safe.
fn _assert_object_safe_encoder_support(_: &dyn EncoderSupport) {}

/// No encoders: what a server without a usable ffmpeg has.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoEncoders;

impl EncoderSupport for NoEncoders {
    fn supports_encoder(&self, _encoder: &str) -> bool {
        false
    }
}

/// Extracts evenly spaced trickplay thumbnail frames from a video file.
///
/// Port of `IMediaEncoder.ExtractVideoImagesOnIntervalAccelerated`: one ffmpeg
/// run with an `fps=1/interval` + width-bounded `scale` filter chain writing
/// numbered JPEG thumbnails into a directory. The [`TrickplayExtraction`]
/// request carries the trickplay options `EnableHwAcceleration` (the hardware
/// path), `EnableHwEncoding` (a hardware MJPEG encoder) and
/// `EnableKeyFrameOnlyExtraction` (decode keyframes only).
///
/// This is a separate small trait (rather than a `MediaEncoder` method) so the
/// trickplay manager in `ferrofin-core` can depend on exactly this capability.
#[async_trait]
pub trait TrickplayFrameExtractor: Send + Sync {
    /// Extracts one thumbnail every `interval_ms` milliseconds, scaled to at
    /// most `max_width` (forced even) pixels wide with the display aspect
    /// ratio preserved, writing numbered JPEGs into the request's output
    /// directory and returning their paths sorted by file name.
    ///
    /// Takes the hardware path when the request allows it, the configured
    /// accelerator has a ported filter chain, and a video stream is available
    /// to size it from; otherwise the software path.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when ffmpeg cannot be run or produces no
    /// frames, or when `interval_ms`/`max_width` are not positive.
    async fn extract_trickplay_frames(
        &self,
        request: &TrickplayExtraction<'_>,
    ) -> Result<Vec<String>, ServiceError>;

    /// Extracts the frames of several widths of one video: `request` with its
    /// `max_width` and `output_dir` taken from each of `outputs` in turn,
    /// returning each output's frames (or its error) in the order given.
    ///
    /// Upstream makes each width with a run of its own, which decodes the
    /// video once per width. An extractor may make them all from one decode
    /// instead, as the ffmpeg one does, provided each width's frames are the
    /// ones its own run would make. This default runs
    /// [`Self::extract_trickplay_frames`] once per output.
    async fn extract_trickplay_frame_sets(
        &self,
        request: &TrickplayExtraction<'_>,
        outputs: &[TrickplayOutput<'_>],
    ) -> Vec<Result<Vec<String>, ServiceError>> {
        let mut sets = Vec::with_capacity(outputs.len());
        for output in outputs {
            sets.push(self.extract_trickplay_frames(&output.of(request)).await);
        }
        sets
    }
}

/// One width of a [`TrickplayFrameExtractor::extract_trickplay_frame_sets`]
/// call: the width bound and the directory its frames are written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrickplayOutput<'a> {
    /// The thumbnail width bound in pixels, as
    /// [`TrickplayExtraction::max_width`].
    pub max_width: i32,
    /// Where this width's numbered JPEGs are written, as
    /// [`TrickplayExtraction::output_dir`]: a directory of its own, which no
    /// other output of the call shares.
    pub output_dir: &'a str,
}

impl<'a> TrickplayOutput<'a> {
    /// `request` with this output's width and directory: the single-width
    /// extraction that makes this output's frames on its own.
    #[must_use]
    pub fn of(&self, request: &TrickplayExtraction<'a>) -> TrickplayExtraction<'a> {
        TrickplayExtraction {
            max_width: self.max_width,
            output_dir: self.output_dir,
            ..*request
        }
    }
}

/// One trickplay extraction run, as the extractor reads it.
///
/// Mirrors the parameter list of `MediaEncoder.ExtractVideoImagesOnInterval\
/// Accelerated`. The `video_stream` is what makes hardware possible: choosing
/// a decoder needs the codec, and a hardware scaler takes fixed pixel sizes,
/// so an anamorphic source has to be un-stretched from its aspect ratio first.
/// Without it the extractor can only take the software path.
#[derive(Debug, Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent switches, each a setting of its own"
)]
pub struct TrickplayExtraction<'a> {
    /// The source media path.
    pub input_path: &'a str,
    /// The source video stream, or `None` when the item has none recorded —
    /// which forces the software path.
    pub video_stream: Option<&'a MediaStream>,
    /// Every stream of the source, in stream order (`mediaSource.MediaStreams`).
    /// The extractor finds `video_stream`'s ffmpeg index among them
    /// (`EncodingHelper.FindIndex`) and maps it explicitly, so ffmpeg cannot
    /// pick a cover image or another video track instead.
    pub media_streams: &'a [MediaStream],
    /// Milliseconds between thumbnails.
    pub interval_ms: i32,
    /// The thumbnail width bound in pixels, forced even, aspect preserved.
    pub max_width: i32,
    /// The ffmpeg `-qscale:v` quality, 1 (best) to 31 (worst), clamped.
    pub qscale: i32,
    /// The ffmpeg thread count; `0` lets ffmpeg decide.
    pub threads: i32,
    /// `TrickplayOptions.ProcessPriority`: the priority the extraction's
    /// ffmpeg runs at.
    pub priority: ferrofin_model::configuration::ProcessPriorityClass,
    /// Where the numbered JPEGs are written; created if absent.
    pub output_dir: &'a str,
    /// `TrickplayOptions.EnableHwAcceleration` — the trickplay-specific
    /// hardware switch, separate from the playback encoding options.
    pub allow_hw_accel: bool,
    /// `TrickplayOptions.EnableHwEncoding` — whether the MJPEG encoder may be
    /// a hardware one. Independent of `allow_hw_accel`.
    pub enable_hw_encoding: bool,
    /// `TrickplayOptions.EnableKeyFrameOnlyExtraction` — decode keyframes
    /// only. Most of the speedup, and the one thing that can fail on a file
    /// with a broken keyframe index; the extractor retries without it.
    pub keyframe_only: bool,
    /// `TrickplayOptions::full_chroma`: write 4:4:4 frames on the software
    /// path (`build_trickplay_args`), which a job with nothing on the GPU
    /// takes too. A job on the hardware path keeps 4:2:0: its frames go
    /// through a hardware decoder, scaler or encoder.
    pub full_chroma: bool,
}

/// Compile-time assertion that [`TrickplayFrameExtractor`] is object-safe.
fn _assert_object_safe_trickplay_frame_extractor(_: &dyn TrickplayFrameExtractor) {}

/// Extracts a video file's keyframe times.
///
/// Port of `Jellyfin.MediaEncoding.Hls.Extractors.IKeyframeExtractor`. Upstream
/// registers two, each wrapped in a cache over the keyframe repository: one
/// reading a Matroska file's cue index (metadata-based) and one running
/// ffprobe. The HLS playlist generator keeps only the metadata-based ones; the
/// "Keyframe Extractor" task tries them first and ffprobe after.
#[async_trait]
pub trait KeyframeExtractor: Send + Sync {
    /// `IsMetadataBased`: whether the extractor reads container metadata
    /// rather than the stream itself, which makes it cheap enough to run while
    /// a client waits for a playlist.
    fn is_metadata_based(&self) -> bool;

    /// `TryExtractKeyframes`: the keyframes of `item_id`'s file at
    /// `file_path`, or `None` when this extractor cannot produce any (the file
    /// is not one it reads, extraction failed, or it found no keyframes).
    async fn try_extract_keyframes(
        &self,
        item_id: Uuid,
        file_path: &str,
    ) -> Option<ferrofin_keyframes::keyframe_data::KeyframeData>;
}

/// Compile-time assertion that [`KeyframeExtractor`] is object-safe.
fn _assert_object_safe_keyframe_extractor(_: &dyn KeyframeExtractor) {}

/// Manages live transcode jobs: lookup, keep-alive pings, teardown.
///
/// Port of the object-safe subset of `ITranscodeManager`. `StartFfMpeg` and
/// `LockAsync` are not on this seam: `ferrofin-mediaencoding`'s
/// `TranscodeManagerImpl::start_ffmpeg` starts a job from a
/// `StartFfMpegRequest`, and the HLS stream manager holds the per-playlist lock
/// `LockAsync` takes upstream. Nor are the request and progress hooks, which
/// live only on `TranscodeManagerImpl`. `OnTranscodeBeginRequest` /
/// `OnTranscodeEndRequest` are its `begin_request_guard` and the
/// `stream_progress` / `segment_progress` observers of a progressive stream,
/// each ending the request when dropped (a disconnect included).
/// `ReportTranscodingProgress` is its `update_transcoding_jobs` pass over each
/// job's ffmpeg progress.
#[async_trait]
pub trait TranscodeManager: Send + Sync {
    /// Looks up a running job by its playback-session id. Port of the
    /// `GetTranscodingJob(string playSessionId)` overload, which
    /// `StreamingHelpers.GetStreamingState` asks for the source a transcode
    /// reads.
    async fn get_transcoding_job_by_session(
        &self,
        play_session_id: &str,
    ) -> Result<Option<TranscodingJobHandle>, ServiceError>;

    /// Looks up a running job by its output path and type. Port of the
    /// `GetTranscodingJob(string path, TranscodingJobType)` overload.
    async fn get_transcoding_job_by_path(
        &self,
        path: &str,
        job_type: TranscodingJobType,
    ) -> Result<Option<TranscodingJobHandle>, ServiceError>;

    /// Keeps a job alive (resetting its idle timer), optionally recording that
    /// the user paused it. Port of `PingTranscodingJob(playSessionId,
    /// isUserPaused)`.
    async fn ping_transcoding_job(
        &self,
        play_session_id: &str,
        is_user_paused: Option<bool>,
    ) -> Result<(), ServiceError>;

    /// Kills the transcode jobs for a device (optionally scoped to one play
    /// session). Port of `KillTranscodingJobs(deviceId, playSessionId,
    /// deleteFiles)`; the `deleteFiles` predicate is replaced by a flag.
    ///
    /// Returns once the jobs are stopped and their partial files deleted,
    /// which `DeletePartialStreamFiles` first waits 1.5 s for and retries for
    /// up to about 6 s. The deletions run on tasks of their own, so a caller
    /// that stops waiting does not cut them off. Files a job started on the
    /// same output meanwhile owns are left to it (gl-1876).
    async fn kill_transcoding_jobs(
        &self,
        device_id: &str,
        play_session_id: Option<&str>,
        delete_files: bool,
    ) -> Result<(), ServiceError>;
}

/// Compile-time assertion that [`TranscodeManager`] is object-safe.
fn _assert_object_safe_transcode_manager(_: &dyn TranscodeManager) {}

/// Extracts and converts subtitle tracks via ffmpeg.
///
/// Port of `ISubtitleEncoder`. The domain `BaseItem` receiver of `GetSubtitles`
/// becomes an [`item_id`](Uuid); the produced `Stream` becomes the subtitle
/// bytes.
#[async_trait]
pub trait SubtitleEncoder: Send + Sync {
    /// Gets a subtitle track converted to `output_format`, as bytes, for the
    /// given time window. Port of `GetSubtitles(item, mediaSourceId,
    /// subtitleStreamIndex, outputFormat, startTimeTicks, endTimeTicks,
    /// preserveOriginalTimestamps, …)`.
    #[allow(clippy::too_many_arguments)]
    async fn get_subtitles(
        &self,
        item_id: Uuid,
        media_source_id: &str,
        subtitle_stream_index: i32,
        output_format: &str,
        start_time_ticks: i64,
        end_time_ticks: i64,
        preserve_original_timestamps: bool,
    ) -> Result<Vec<u8>, ServiceError>;

    /// Detects the character set of an external subtitle stream. Port of
    /// `GetSubtitleFileCharacterSet(subtitleStream, language, mediaSource, …)`.
    async fn get_subtitle_file_character_set(
        &self,
        subtitle_stream: &MediaStream,
        language: &str,
        media_source: &MediaSourceInfo,
    ) -> Result<String, ServiceError>;

    /// Resolves (extracting if needed) the on-disk path of a subtitle track.
    /// Port of `GetSubtitleFilePath(subtitleStream, mediaSource, …)`.
    async fn get_subtitle_file_path(
        &self,
        subtitle_stream: &MediaStream,
        media_source: &MediaSourceInfo,
    ) -> Result<String, ServiceError>;

    /// Extracts every extractable (text and PGS) subtitle from a source. Port
    /// of `ExtractAllExtractableSubtitles(mediaSource, …)`.
    async fn extract_all_extractable_subtitles(
        &self,
        media_source: &MediaSourceInfo,
    ) -> Result<(), ServiceError>;

    /// A text subtitle track cut to `start_time_ticks`, for a stream that
    /// starts there and embeds it, in the format of the file the track is
    /// read from (`GetReadableFile`).
    ///
    /// Ferrofin's own: what a seeked progressive stream embeds where ffmpeg
    /// cannot cut the sidecar itself (gl-1199). The cues are `FilterEvents`'s
    /// from the start position, moved to start there, less one that ended
    /// exactly at it. [`get_subtitles`](Self::get_subtitles) serves a track
    /// already in the requested format as it is, uncut, so it cannot give
    /// this.
    async fn get_trimmed_subtitles(
        &self,
        subtitle_stream: &MediaStream,
        media_source: &MediaSourceInfo,
        start_time_ticks: i64,
    ) -> Result<TrimmedSubtitle, ServiceError>;
}

/// Compile-time assertion that [`SubtitleEncoder`] is object-safe.
fn _assert_object_safe_subtitle_encoder(_: &dyn SubtitleEncoder) {}

/// A text subtitle track cut to a start position
/// ([`SubtitleEncoder::get_trimmed_subtitles`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimmedSubtitle {
    /// The format it is written in, as a file extension: `srt`, `ass`, `ssa`
    /// or `vtt`.
    pub format: String,
    /// The subtitle file, in UTF-8.
    pub data: Vec<u8>,
}

/// An extracted attachment: its metadata plus the extracted file, opened.
///
/// Port of the C# `(MediaAttachment Attachment, Stream Stream)` tuple returned
/// by `IAttachmentExtractor.GetAttachment`; the `Stream` (`AsyncFile.OpenRead`
/// of the cached file) becomes an [`OpenedFile`], streamed, never read whole.
#[derive(Debug)]
pub struct ExtractedAttachment {
    /// The attachment's stream metadata.
    pub attachment: MediaAttachment,
    /// The extracted attachment file, open from its start.
    pub file: OpenedFile,
}

/// Extracts embedded font/cover attachments from media containers.
///
/// Port of `IAttachmentExtractor`. The domain `BaseItem` receiver of
/// `GetAttachment` becomes an [`item_id`](Uuid).
#[async_trait]
pub trait AttachmentExtractor: Send + Sync {
    /// Extracts one attachment (by index) from an item's media source into the
    /// cache and opens the cached file. Port of
    /// `GetAttachment(item, mediaSourceId, attachmentStreamIndex, …)`.
    async fn get_attachment(
        &self,
        item_id: Uuid,
        media_source_id: &str,
        attachment_stream_index: i32,
    ) -> Result<ExtractedAttachment, ServiceError>;

    /// Extracts every attachment from a media source to the on-disk cache. Port
    /// of `ExtractAllAttachments(inputFile, mediaSource, …)`.
    async fn extract_all_attachments(
        &self,
        input_file: &str,
        media_source: &MediaSourceInfo,
    ) -> Result<(), ServiceError>;

    /// Stops the extractions still running as the host tears down (a shutdown
    /// or a restart), killing their ffmpeg and deleting the outputs each one
    /// names, refuses new ones, and returns once they are gone, so no ffmpeg outlives
    /// the server lifetime that started it.
    ///
    /// An extractor that runs no extraction of its own has nothing to stop, so
    /// the default does nothing.
    async fn shutdown(&self) {}
}

/// Compile-time assertion that [`AttachmentExtractor`] is object-safe.
fn _assert_object_safe_attachment_extractor(_: &dyn AttachmentExtractor) {}

/// A parked HLS/transcode streaming request — the query-string surface the
/// `DynamicHls`/`Videos`/`UniversalAudio` controllers accept, reduced to the
/// fields the software transcode path needs.
///
/// Port of the shared `StreamingRequestDto`/`VideoRequestDto` fields consumed by
/// `StreamingHelpers.GetStreamingState`. The full C# DTO carries the entire
/// device-profile/codec/bitrate matrix; the fields that drive **which file to
/// transcode, into what container, at what segment length, for which
/// session/device** are carried here, and the rest of the matrix is resolved
/// from server defaults by the implementation (see `ferrofin-mediaencoding`). The
/// raw `query_string` is preserved verbatim so the generated playlist's segment
/// URLs carry the client's parameters forward (the C# `Request.QueryString`).
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "faithful field-for-field port of the C# StreamingRequestDto flags"
)]
pub struct HlsStreamRequest {
    /// The item being streamed (`itemId`).
    pub item_id: Uuid,
    /// The legacy `params` key as sent, until the handler has put its values
    /// in the fields they name; `None` on every request the managers receive.
    pub params: Option<String>,
    /// The chosen media source id (`mediaSourceId`), if the client pinned one.
    pub media_source_id: Option<String>,
    /// The open live stream this transcode reads (`liveStreamId`).
    ///
    /// Port of the `LiveStreamId` branch of
    /// `StreamingHelpers.GetStreamingState`: a Live TV client opens the channel
    /// first and then asks for a transcode of THAT stream, so the source is the
    /// buffered copy the tuner is filling — not the tuner URL, which would open
    /// a second connection to it.
    pub live_stream_id: Option<String>,
    /// The live stream the server opened for this start, whose source it reads
    /// (`TranscodeManager.AcquireResources`). Never the client's: upstream puts
    /// it on `StreamState.MediaSource` and leaves `Request.LiveStreamId` blank,
    /// so neither the output's name nor the copy decision goes by it.
    pub opened_live_stream_id: Option<String>,
    /// The playback-session id this stream belongs to (`playSessionId`).
    pub play_session_id: Option<String>,
    /// The requesting device id (`deviceId`) — the kill/keep-alive scope.
    pub device_id: Option<String>,
    /// The desired segment container, e.g. `"ts"` or `"mp4"` (`segmentContainer`).
    pub segment_container: Option<String>,
    /// Container requested by the progressive stream route or its query.
    pub output_container: Option<String>,
    /// Original request path used by native progressive audio-codec inference.
    pub requested_url: Option<String>,
    /// HEAD resolves the output format without starting a transcode.
    pub is_head_request: bool,
    /// Explicit context; ordinary video defaults to Streaming and audio to Static.
    pub context: Option<ferrofin_model::dlna::EncodingContext>,
    /// The desired segment length in seconds (`segmentLength`).
    pub segment_length: Option<i32>,
    /// The request's `User-Agent` header (`StreamState.UserAgent`): without a
    /// `segment_length`, it picks a copied video's segment length.
    pub user_agent: Option<String>,
    /// This segment's starting position from the playlist's runtimeTicks query.
    pub current_runtime_ticks: i64,
    /// This segment's exact duration from actualSegmentLengthTicks.
    pub actual_segment_length_ticks: i64,
    /// The desired output audio codec (`audioCodec`).
    pub audio_codec: Option<String>,
    /// The desired output video codec (`videoCodec`).
    pub video_codec: Option<String>,
    /// The transcoding profile's audio-channel cap (`transcodingMaxAudioChannels`).
    ///
    /// Forwarded from the PlaybackInfo-negotiated transcode URL; drives the
    /// ffmpeg `-ac` downmix so a >2ch source doesn't produce AAC the browser's
    /// MSE pipeline can't decode.
    pub transcoding_max_audio_channels: Option<i32>,
    /// The negotiated video bitrate cap in bit/s (`videoBitRate`) — drives the
    /// encoder's `-maxrate`/`-bufsize` and the bitrate-driven downscale.
    pub video_bitrate: Option<i32>,
    /// The negotiated audio bitrate cap in bit/s (`audioBitRate`).
    pub audio_bitrate: Option<i32>,
    /// The per-request encoding thread limit (`cpuCoreLimit`), overriding the server setting.
    pub cpu_core_limit: Option<i32>,
    /// The maximum output width in pixels (`maxWidth`) — bounds the scale
    /// filter on re-encode.
    pub max_width: Option<i32>,
    /// The maximum output height in pixels (`maxHeight`).
    pub max_height: Option<i32>,
    /// The maximum output framerate (`maxFramerate`), applied on re-encode when
    /// the source exceeds it.
    pub max_framerate: Option<f32>,
    /// Whether `-c:v copy` is permitted (`allowVideoStreamCopy`; default true).
    /// PlaybackInfo appends `allowVideoStreamCopy=false` to the transcode URL
    /// when the client forbade it.
    pub allow_video_stream_copy: bool,
    /// Whether `-c:a copy` is permitted (`allowAudioStreamCopy`; default true).
    pub allow_audio_stream_copy: bool,
    /// Whether a video request may copy an audio stream that fits it
    /// (`enableAutoStreamCopy`; default true).
    pub enable_auto_stream_copy: bool,
    /// Whether an H.264 video that is not in AVC form is re-encoded
    /// (`requireAvc`; default false).
    pub require_avc: bool,
    /// Whether an anamorphic video is re-encoded (`requireNonAnamorphic`;
    /// default false).
    pub require_non_anamorphic: bool,
    /// Whether a progressive video keeps the source's timestamps
    /// (`copyTimestamps`; default false).
    pub copy_timestamps: bool,
    /// Whether a progressive MPEG-TS video is written with the 192-byte
    /// packets of a Blu-ray (`enableMpegtsM2TsMode`; default false).
    pub enable_mpegts_m2ts_mode: bool,
    /// Whether the audio may be encoded VBR when the server's encoding options
    /// enable it (`enableAudioVbrEncoding`; default true).
    pub enable_audio_vbr_encoding: bool,
    /// Whether the client asked for a static (direct) stream (`static`).
    pub is_static: bool,
    /// The resume offset in ticks (`startTimeTicks`), when the client is resuming.
    ///
    /// Threaded from the PlaybackInfo transcode URL through the playlist into its
    /// baked-in init/segment URLs. Only the fMP4 init serve consults it: it starts
    /// the transcode at the segment containing this offset so the init header the
    /// client caches carries the same moov edit list as the seek-offset segments
    /// it then plays. Without this, a from-segment-0 init pairs with seek-offset
    /// segments and the player maps the media back to t≈0 and stalls on a resume.
    pub start_time_ticks: Option<i64>,
    /// The requested video profile (`profile`), e.g. `high` — the
    /// `CODECS` profile byte of a re-encode.
    pub profile: Option<String>,
    /// The requested video level (`level`), e.g. `41` — the `CODECS` level of
    /// a re-encode (clamped by `NormalizeTranscodingLevel`).
    pub level: Option<String>,
    /// The requested output framerate (`framerate`); `maxFramerate` wins when
    /// both are set (`TargetFramerate`).
    pub framerate: Option<f32>,
    /// The requested fixed output width (`width`).
    pub width: Option<i32>,
    /// The requested fixed output height (`height`).
    pub height: Option<i32>,
    /// The minimum segment count a live (`live.m3u8`) playlist waits for before
    /// it is served (`minSegments`); `None` derives it from the segment length
    /// (`StreamState.MinSegments`).
    pub min_segments: Option<i32>,
    /// The subtitle stream to deliver or burn in (`subtitleStreamIndex`).
    pub subtitle_stream_index: Option<i32>,
    /// The negotiated subtitle delivery method name (`subtitleMethod`:
    /// `Encode`/`Embed`/`External`/`Hls`/`Drop`).
    pub subtitle_method: Option<String>,
    /// The subtitle codecs an `Embed` delivery may write (`subtitleCodec`), a
    /// comma list. `StreamingHelpers` splits it into `SupportedSubtitleCodecs`,
    /// whose first entry names the embedded track's codec.
    pub subtitle_codec: Option<String>,
    /// Burn the selected subtitle into any video that is not stream-copied,
    /// whatever its delivery method (`alwaysBurnInSubtitleWhenTranscoding`,
    /// default `false`). Only the video HLS routes bind it upstream.
    pub always_burn_in_subtitle_when_transcoding: bool,
    /// The client's transcode reasons (`transcodeReasons`), forwarded into the
    /// master playlist's variant URL when the query lacks it.
    pub transcode_reasons: Option<String>,
    /// Whether text subtitle tracks are listed as a `#EXT-X-MEDIA` subtitle group
    /// in the master playlist (`enableSubtitlesInManifest`). The master route's
    /// DTO defaults this to `false` (`VideoRequestDto`); the live route defaults
    /// it to `true`.
    pub enable_subtitles_in_manifest: bool,
    /// Whether the master playlist adds two lower-bitrate variants
    /// (`enableAdaptiveBitrateStreaming`, default `false`). Ignored for
    /// requests from the local network.
    pub enable_adaptive_bitrate_streaming: bool,
    /// Whether the master playlist lists trickplay image playlists
    /// (`enableTrickplay`, default `true`).
    pub enable_trickplay: bool,
    /// The access token of the requesting session, embedded as `ApiKey` in the
    /// master playlist's subtitle/trickplay URIs (`ClaimsPrincipal.GetToken()`).
    pub api_key: Option<String>,
    /// Saved permissions of the authenticated user, never populated from query
    /// parameters. `None` represents a userless API key. Video requests force
    /// copying a stream when its transcoding permission is disabled, matching
    /// `EncodingHelper.TryStreamCopy`; remuxing controls playback negotiation.
    pub playback_permissions: Option<crate::library::PlaybackPermissions>,
    /// The authenticated user the stream is for, never populated from query
    /// parameters; `None` for a userless API key. The transcode manager counts
    /// a user's running transcodes against its per-user cap by it.
    pub user_id: Option<Uuid>,
    /// Whether the request came from the local network
    /// (`INetworkManager.IsInLocalNetwork(remoteIp)`): disables the adaptive
    /// bitrate variants, which "within the local network will likely do more
    /// harm than good".
    pub is_in_local_network: bool,
    /// The raw request query string (including the leading `?`), forwarded into
    /// the generated playlist's segment URLs (`Request.QueryString`).
    pub query_string: String,
    /// The requested output audio channels (`audioChannels`).
    pub audio_channels: Option<i32>,
    /// The maximum output audio channels (`maxAudioChannels`).
    pub max_audio_channels: Option<i32>,
    /// The maximum output audio bit depth (`maxAudioBitDepth`).
    pub max_audio_bit_depth: Option<i32>,
    /// The maximum reference-frame count (`maxRefFrames`).
    pub max_ref_frames: Option<i32>,
    /// The maximum output video bit depth (`maxVideoBitDepth`).
    pub max_video_bit_depth: Option<i32>,
    /// Whether the input is force-deinterlaced (`deInterlace`).
    pub deinterlace: bool,
    /// The audio track to transcode (`audioStreamIndex`); a video request only.
    pub audio_stream_index: Option<i32>,
    /// The video track to transcode (`videoStreamIndex`).
    pub video_stream_index: Option<i32>,
    /// The requested output audio sample rate (`audioSampleRate`).
    pub audio_sample_rate: Option<i32>,
}

impl Default for HlsStreamRequest {
    fn default() -> Self {
        Self {
            item_id: Uuid::nil(),
            params: None,
            user_id: None,
            media_source_id: None,
            live_stream_id: None,
            opened_live_stream_id: None,
            play_session_id: None,
            device_id: None,
            segment_container: None,
            output_container: None,
            requested_url: None,
            is_head_request: false,
            context: None,
            segment_length: None,
            user_agent: None,
            current_runtime_ticks: 0,
            actual_segment_length_ticks: 0,
            audio_codec: None,
            video_codec: None,
            transcoding_max_audio_channels: None,
            video_bitrate: None,
            audio_bitrate: None,
            cpu_core_limit: None,
            max_width: None,
            max_height: None,
            max_framerate: None,
            // Stream copy is permitted unless the client explicitly forbade it
            // (the C# request DTO defaults both to true).
            allow_video_stream_copy: true,
            allow_audio_stream_copy: true,
            enable_auto_stream_copy: true,
            require_avc: false,
            require_non_anamorphic: false,
            copy_timestamps: false,
            enable_mpegts_m2ts_mode: false,
            enable_audio_vbr_encoding: true,
            is_static: false,
            start_time_ticks: None,
            profile: None,
            level: None,
            framerate: None,
            width: None,
            height: None,
            min_segments: None,
            subtitle_stream_index: None,
            subtitle_method: None,
            subtitle_codec: None,
            always_burn_in_subtitle_when_transcoding: false,
            transcode_reasons: None,
            // The master-playlist DTO defaults (`GetMasterHlsVideoPlaylist`):
            // no subtitle group, no adaptive variants, trickplay listed.
            enable_subtitles_in_manifest: false,
            enable_adaptive_bitrate_streaming: false,
            enable_trickplay: true,
            api_key: None,
            playback_permissions: None,
            is_in_local_network: false,
            query_string: String::new(),
            audio_channels: None,
            max_audio_channels: None,
            max_audio_bit_depth: None,
            max_ref_frames: None,
            max_video_bit_depth: None,
            deinterlace: false,
            audio_stream_index: None,
            video_stream_index: None,
            audio_sample_rate: None,
        }
    }
}

/// Splits a query string into raw `(key, value)` pairs, decoding `+` and
/// percent escapes like the HLS query reader does.
fn query_pairs_decoded(query: &str) -> Vec<(String, String)> {
    fn decode(part: &str) -> String {
        let bytes = part.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'+' => {
                    out.push(b' ');
                    index += 1;
                }
                b'%' if index + 2 < bytes.len() => {
                    let hex = |b: u8| -> Option<u8> {
                        match b {
                            b'0'..=b'9' => Some(b - b'0'),
                            b'a'..=b'f' => Some(b - b'a' + 10),
                            b'A'..=b'F' => Some(b - b'A' + 10),
                            _ => None,
                        }
                    };
                    if let (Some(hi), Some(lo)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                        out.push((hi << 4) | lo);
                        index += 3;
                    } else {
                        out.push(b'%');
                        index += 1;
                    }
                }
                byte => {
                    out.push(byte);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    query
        .trim_start_matches('?')
        .split('&')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let (key, value) = segment.split_once('=').unwrap_or((segment, ""));
            (decode(key), decode(value))
        })
        .collect()
}

/// Percent-encodes one query component, leaving the RFC 3986 unreserved set.
fn query_encode(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// The codec qualifiers whose lowercase query keys are per-codec stream
/// options (`h264-profile`, `hevc-rangetype`, `aac-profile`, …). Any other
/// lowercase key (a token or a client bookkeeping key) is dropped from the
/// allowlist.
const STREAM_OPTION_QUALIFIERS: &[&str] = &[
    "h264",
    "hevc",
    "h265",
    "av1",
    "vp8",
    "vp9",
    "mpeg1video",
    "mpeg2video",
    "mpeg4",
    "vc1",
    "wmv3",
    "aac",
    "ac3",
    "eac3",
    "opus",
    "flac",
    "mp3",
    "dts",
    "truehd",
    "vorbis",
    "alac",
    "wmapro",
    "wmav2",
    "pcm",
    "srt",
    "subrip",
    "ass",
    "webvtt",
];

/// The allowlisted per-codec stream options parsed from the raw query string.
/// Only lowercase `<known-qualifier>-<option>` keys with a bounded, controlled
/// value are kept; anything token-shaped (including `api_key`/`token`) is not.
#[must_use]
pub fn allowlisted_stream_options(query_string: &str) -> Vec<(String, String)> {
    let mut options: Vec<(String, String)> = Vec::new();
    for (key, value) in query_pairs_decoded(query_string) {
        let Some((qualifier, rest)) = key.split_once('-') else {
            continue;
        };
        if !key.chars().next().is_some_and(char::is_lowercase)
            || rest.is_empty()
            || !rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            || !STREAM_OPTION_QUALIFIERS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(qualifier))
            || value.len() > 256
            || value.chars().any(char::is_control)
        {
            continue;
        }
        if let Some((_, existing)) = options.iter_mut().find(|(k, _)| *k == key) {
            *existing = value;
        } else {
            options.push((key, value));
        }
    }
    options
}

/// Keeps only the path part of a requested URL (`/Audio/<id>/stream.mp3`):
/// no query string, fragment or control bytes can enter the mailbox.
fn allowlisted_requested_url(url: Option<&str>) -> Option<String> {
    let url = url?;
    let path = url.split(['?', '#']).next()?.trim();
    (path.starts_with('/')
        && path.len() <= 2048
        && !path.chars().any(|c| c.is_control() || c.is_whitespace()))
    .then(|| path.to_owned())
}

/// The safe, durable projection of an [`HlsStreamRequest`] stored in a job
/// row's `RequestJson` for remote placement (design section 6.5).
///
/// It is an explicit allowlist: every field the planner needs to rebuild the
/// same plan on another pod is copied, while client secrets and verbatim input
/// (`api_key`, the raw `query_string`, `params`, the requesting URL and an
/// already-opened live stream handle) are deliberately absent. The raw query
/// string can carry an access token, so it never reaches a database row
/// (Q-04).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "allowlist projection of the request's flags"
)]
pub struct RemoteHlsRequest {
    /// The only format version this build writes and reads.
    pub version: u32,
    /// The item being streamed.
    pub item_id: Uuid,
    /// The chosen media source id, if any.
    pub media_source_id: Option<String>,
    /// The open live stream the request reads, if any.
    pub live_stream_id: Option<String>,
    /// The playback-session id.
    pub play_session_id: Option<String>,
    /// The requesting device id.
    pub device_id: Option<String>,
    /// The desired segment container.
    pub segment_container: Option<String>,
    /// The progressive output container.
    pub output_container: Option<String>,
    /// Explicit encoding context.
    pub context: Option<ferrofin_model::dlna::EncodingContext>,
    /// Desired segment length in seconds.
    pub segment_length: Option<i32>,
    /// Request user agent (affects copied segment length).
    pub user_agent: Option<String>,
    /// Requested segment start position in ticks.
    pub current_runtime_ticks: i64,
    /// Requested segment exact duration in ticks.
    pub actual_segment_length_ticks: i64,
    /// Desired output audio codec.
    pub audio_codec: Option<String>,
    /// Desired output video codec.
    pub video_codec: Option<String>,
    /// Output audio channel cap.
    pub transcoding_max_audio_channels: Option<i32>,
    /// Output video bitrate cap.
    pub video_bitrate: Option<i32>,
    /// Output audio bitrate cap.
    pub audio_bitrate: Option<i32>,
    /// Per-request encoding thread limit.
    pub cpu_core_limit: Option<i32>,
    /// Maximum output width.
    pub max_width: Option<i32>,
    /// Maximum output height.
    pub max_height: Option<i32>,
    /// Maximum output framerate.
    pub max_framerate: Option<f32>,
    /// Whether video stream copy is permitted.
    pub allow_video_stream_copy: bool,
    /// Whether audio stream copy is permitted.
    pub allow_audio_stream_copy: bool,
    /// Whether automatic stream copy is enabled.
    pub enable_auto_stream_copy: bool,
    /// Whether non-avc H.264 must be re-encoded.
    pub require_avc: bool,
    /// Whether anamorphic video must be re-encoded.
    pub require_non_anamorphic: bool,
    /// Whether progressive video keeps timestamps.
    pub copy_timestamps: bool,
    /// Whether progressive MPEG-TS uses M2TS packet mode.
    pub enable_mpegts_m2ts_mode: bool,
    /// Whether VBR audio encoding is enabled.
    pub enable_audio_vbr_encoding: bool,
    /// Whether the client asked for a static stream.
    pub is_static: bool,
    /// Resume offset in ticks.
    pub start_time_ticks: Option<i64>,
    /// Requested video profile.
    pub profile: Option<String>,
    /// Requested video level.
    pub level: Option<String>,
    /// Requested output framerate.
    pub framerate: Option<f32>,
    /// Requested fixed output width.
    pub width: Option<i32>,
    /// Requested fixed output height.
    pub height: Option<i32>,
    /// Minimum segment count for live playlists.
    pub min_segments: Option<i32>,
    /// Subtitle stream index.
    pub subtitle_stream_index: Option<i32>,
    /// Subtitle delivery method name.
    pub subtitle_method: Option<String>,
    /// Subtitle codecs for embedded delivery.
    pub subtitle_codec: Option<String>,
    /// Whether text subtitles are always burned in.
    pub always_burn_in_subtitle_when_transcoding: bool,
    /// Client transcode reasons.
    pub transcode_reasons: Option<String>,
    /// Whether subtitles are listed in the manifest.
    pub enable_subtitles_in_manifest: bool,
    /// Whether adaptive bitrate variants are listed.
    pub enable_adaptive_bitrate_streaming: bool,
    /// Whether trickplay playlists are listed.
    pub enable_trickplay: bool,
    /// The requesting URL path only (no query string), for progressive
    /// native-audio codec inference.
    pub requested_url: Option<String>,
    /// Allowlisted per-codec stream options parsed from the original query
    /// string (`h264-profile`, `aac-profile`, …), never the raw query.
    pub stream_options: Vec<(String, String)>,
    /// Saved playback permissions (server-side authorization facts, not secrets).
    pub playback_permissions: Option<crate::library::PlaybackPermissions>,
    /// Authenticated user the stream is for.
    pub user_id: Option<Uuid>,
    /// Whether the request came from the local network.
    pub is_in_local_network: bool,
    /// Requested output audio channels.
    pub audio_channels: Option<i32>,
    /// Maximum output audio channels.
    pub max_audio_channels: Option<i32>,
    /// Maximum output audio bit depth.
    pub max_audio_bit_depth: Option<i32>,
    /// Maximum reference frame count.
    pub max_ref_frames: Option<i32>,
    /// Maximum output video bit depth.
    pub max_video_bit_depth: Option<i32>,
    /// Whether the input is deinterlaced.
    pub deinterlace: bool,
    /// Audio stream index to transcode.
    pub audio_stream_index: Option<i32>,
    /// Video stream index to transcode.
    pub video_stream_index: Option<i32>,
    /// Requested output audio sample rate.
    pub audio_sample_rate: Option<i32>,
}

impl RemoteHlsRequest {
    /// The projection version this build writes.
    pub const VERSION: u32 = 1;

    /// Projects `request` into the allowlist form stored on a job row.
    #[must_use]
    pub fn from_request(request: &HlsStreamRequest) -> Self {
        Self {
            version: Self::VERSION,
            item_id: request.item_id,
            media_source_id: request.media_source_id.clone(),
            live_stream_id: request.live_stream_id.clone(),
            play_session_id: request.play_session_id.clone(),
            device_id: request.device_id.clone(),
            segment_container: request.segment_container.clone(),
            output_container: request.output_container.clone(),
            context: request.context,
            segment_length: request.segment_length,
            user_agent: request.user_agent.clone(),
            current_runtime_ticks: request.current_runtime_ticks,
            actual_segment_length_ticks: request.actual_segment_length_ticks,
            audio_codec: request.audio_codec.clone(),
            video_codec: request.video_codec.clone(),
            transcoding_max_audio_channels: request.transcoding_max_audio_channels,
            video_bitrate: request.video_bitrate,
            audio_bitrate: request.audio_bitrate,
            cpu_core_limit: request.cpu_core_limit,
            max_width: request.max_width,
            max_height: request.max_height,
            max_framerate: request.max_framerate,
            allow_video_stream_copy: request.allow_video_stream_copy,
            allow_audio_stream_copy: request.allow_audio_stream_copy,
            enable_auto_stream_copy: request.enable_auto_stream_copy,
            require_avc: request.require_avc,
            require_non_anamorphic: request.require_non_anamorphic,
            copy_timestamps: request.copy_timestamps,
            enable_mpegts_m2ts_mode: request.enable_mpegts_m2ts_mode,
            enable_audio_vbr_encoding: request.enable_audio_vbr_encoding,
            is_static: request.is_static,
            start_time_ticks: request.start_time_ticks,
            profile: request.profile.clone(),
            level: request.level.clone(),
            framerate: request.framerate,
            width: request.width,
            height: request.height,
            min_segments: request.min_segments,
            subtitle_stream_index: request.subtitle_stream_index,
            subtitle_method: request.subtitle_method.clone(),
            subtitle_codec: request.subtitle_codec.clone(),
            always_burn_in_subtitle_when_transcoding: request
                .always_burn_in_subtitle_when_transcoding,
            transcode_reasons: request.transcode_reasons.clone(),
            enable_subtitles_in_manifest: request.enable_subtitles_in_manifest,
            enable_adaptive_bitrate_streaming: request.enable_adaptive_bitrate_streaming,
            enable_trickplay: request.enable_trickplay,
            requested_url: allowlisted_requested_url(request.requested_url.as_deref()),
            stream_options: allowlisted_stream_options(&request.query_string),
            playback_permissions: request.playback_permissions,
            user_id: request.user_id,
            is_in_local_network: request.is_in_local_network,
            audio_channels: request.audio_channels,
            max_audio_channels: request.max_audio_channels,
            max_audio_bit_depth: request.max_audio_bit_depth,
            max_ref_frames: request.max_ref_frames,
            max_video_bit_depth: request.max_video_bit_depth,
            deinterlace: request.deinterlace,
            audio_stream_index: request.audio_stream_index,
            video_stream_index: request.video_stream_index,
            audio_sample_rate: request.audio_sample_rate,
        }
    }

    /// Rebuilds an [`HlsStreamRequest`] from this projection. Fields that are
    /// never stored (client token, raw query string, legacy params, requesting
    /// URL, already-opened stream handle) come back cleared; the chosen pod
    /// plans afresh and opens any live stream itself.
    #[must_use]
    pub fn into_request(self) -> HlsStreamRequest {
        HlsStreamRequest {
            item_id: self.item_id,
            params: None,
            user_id: self.user_id,
            media_source_id: self.media_source_id,
            live_stream_id: self.live_stream_id,
            opened_live_stream_id: None,
            play_session_id: self.play_session_id,
            device_id: self.device_id,
            segment_container: self.segment_container,
            output_container: self.output_container,
            requested_url: self.requested_url,
            is_head_request: false,
            context: self.context,
            segment_length: self.segment_length,
            user_agent: self.user_agent,
            current_runtime_ticks: self.current_runtime_ticks,
            actual_segment_length_ticks: self.actual_segment_length_ticks,
            audio_codec: self.audio_codec,
            video_codec: self.video_codec,
            transcoding_max_audio_channels: self.transcoding_max_audio_channels,
            video_bitrate: self.video_bitrate,
            audio_bitrate: self.audio_bitrate,
            cpu_core_limit: self.cpu_core_limit,
            max_width: self.max_width,
            max_height: self.max_height,
            max_framerate: self.max_framerate,
            allow_video_stream_copy: self.allow_video_stream_copy,
            allow_audio_stream_copy: self.allow_audio_stream_copy,
            enable_auto_stream_copy: self.enable_auto_stream_copy,
            require_avc: self.require_avc,
            require_non_anamorphic: self.require_non_anamorphic,
            copy_timestamps: self.copy_timestamps,
            enable_mpegts_m2ts_mode: self.enable_mpegts_m2ts_mode,
            enable_audio_vbr_encoding: self.enable_audio_vbr_encoding,
            is_static: self.is_static,
            start_time_ticks: self.start_time_ticks,
            profile: self.profile,
            level: self.level,
            framerate: self.framerate,
            width: self.width,
            height: self.height,
            min_segments: self.min_segments,
            subtitle_stream_index: self.subtitle_stream_index,
            subtitle_method: self.subtitle_method,
            subtitle_codec: self.subtitle_codec,
            always_burn_in_subtitle_when_transcoding: self.always_burn_in_subtitle_when_transcoding,
            transcode_reasons: self.transcode_reasons,
            enable_subtitles_in_manifest: self.enable_subtitles_in_manifest,
            enable_adaptive_bitrate_streaming: self.enable_adaptive_bitrate_streaming,
            enable_trickplay: self.enable_trickplay,
            api_key: None,
            playback_permissions: self.playback_permissions,
            is_in_local_network: self.is_in_local_network,
            query_string: if self.stream_options.is_empty() {
                String::new()
            } else {
                let pairs: Vec<String> = self
                    .stream_options
                    .iter()
                    .map(|(key, value)| format!("{}={}", query_encode(key), query_encode(value)))
                    .collect();
                format!("?{}", pairs.join("&"))
            },
            audio_channels: self.audio_channels,
            max_audio_channels: self.max_audio_channels,
            max_audio_bit_depth: self.max_audio_bit_depth,
            max_ref_frames: self.max_ref_frames,
            max_video_bit_depth: self.max_video_bit_depth,
            deinterlace: self.deinterlace,
            audio_stream_index: self.audio_stream_index,
            video_stream_index: self.video_stream_index,
            audio_sample_rate: self.audio_sample_rate,
        }
    }
}

/// The durable body of a job row's `RequestJson`: the allowlist projection of
/// the request plus how the chosen pod must plan and start it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TranscodeAssignmentRequest {
    /// Format version.
    pub version: u32,
    /// `vod` (segment/init), `event` (live playlist) or `progressive`.
    pub kind: String,
    /// Whether the request is the audio variant.
    pub is_audio: bool,
    /// The requested segment (or `-1` for an fMP4 init, `0` for live/init).
    pub segment_id: Option<i32>,
    /// The request projection.
    pub request: RemoteHlsRequest,
    /// Absolute database time (ms) when this assignment took over an expired,
    /// handed-off or released generation, carried for the DT-11 takeover-gap
    /// histogram; `None` for a fresh start. Metrics-only, bounded, never a
    /// secret or request field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover_since_ms: Option<i64>,
}

impl TranscodeAssignmentRequest {
    /// The only version this build writes and reads.
    pub const VERSION: u32 = 1;

    /// Builds an assignment request for `request`.
    #[must_use]
    pub fn new(
        request: &HlsStreamRequest,
        kind: &str,
        is_audio: bool,
        segment_id: Option<i32>,
    ) -> Self {
        Self {
            version: Self::VERSION,
            kind: kind.to_owned(),
            is_audio,
            segment_id,
            request: RemoteHlsRequest::from_request(request),
            takeover_since_ms: None,
        }
    }

    /// Serialises this mailbox body for storage.
    ///
    /// # Errors
    /// A serialisation failure (not possible for this plain data).
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Parses a stored mailbox body, refusing an unsupported version.
    ///
    /// # Errors
    /// Invalid JSON, or a version this build does not read.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let parsed: Self = serde_json::from_str(text).map_err(|error| error.to_string())?;
        if parsed.version != Self::VERSION {
            return Err(format!(
                "unsupported transcode assignment version {}",
                parsed.version
            ));
        }
        if parsed.request.version != RemoteHlsRequest::VERSION {
            return Err(format!(
                "unsupported remote transcode request version {}",
                parsed.request.version
            ));
        }
        Ok(parsed)
    }

    /// Rebuilds the projected request on the chosen pod.
    #[must_use]
    pub fn into_request(self) -> HlsStreamRequest {
        self.request.into_request()
    }
}

/// A resolved on-disk artifact to serve, with the MIME type to serve it as.
///
/// Port of the `(path, MimeTypes.GetMimeType(path))` pair the streaming
/// controllers hand to `FileStreamResponseHelpers.GetStaticFileResult`. The
/// caller (a `ferrofin-api` handler) streams the file at [`path`](Self::path) with
/// [`content_type`](Self::content_type), and keeps [`progress`](Self::progress)
/// for as long as the response body lives.
#[derive(Clone)]
pub struct ServedFile {
    /// The absolute path of the file to serve.
    pub path: String,
    /// The MIME type to serve it as (e.g. `video/mp2t`, `application/x-mpegURL`).
    pub content_type: String,
    /// Bound to the producing job at resolution, before any seek replacement:
    /// the job's active request, released when the response body ends or is
    /// dropped.
    pub progress: Option<std::sync::Arc<dyn TranscodeStreamProgress>>,
    /// For a progressive response answering an HTTP Range: which byte of the
    /// original progressive stream the response starts at, and which byte of
    /// `path` to read first.
    pub progressive_range: Option<ProgressiveRange>,
}

/// A progressive Range answer: the client-visible starting byte and the offset
/// inside `ServedFile::path` the body starts reading from (0 for a successor
/// generation that began at that offset, `start` for an existing file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressiveRange {
    /// The first byte position of the original progressive stream.
    pub start: u64,
    /// The first byte to read from the file at `ServedFile::path`.
    pub file_offset: u64,
}

impl std::fmt::Debug for ServedFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServedFile")
            .field("path", &self.path)
            .field("content_type", &self.content_type)
            .field("has_progress", &self.progress.is_some())
            .field("progressive_range", &self.progressive_range)
            .finish()
    }
}

/// Records the actual lifetime and reads of a transcode HTTP response.
///
/// Implementations bind to the producing job, so an older response cannot
/// update the replacement job after a seek. Dropping an observer releases its
/// active-consumer mark and completes the callback, including cancellation.
pub trait TranscodeStreamProgress: Send + Sync {
    /// Records bytes read from a progressive output file.
    fn add_bytes(&self, bytes: usize);
    /// Records response termination (the HLS segment's ending time).
    fn complete(&self);
    /// Whether the producing process has exited, terminating a growing body.
    fn has_exited(&self) -> bool;
    /// Whether this response reads a growing progressive output file.
    fn is_progressive(&self) -> bool;
}

fn _assert_object_safe_transcode_stream_progress(_: &dyn TranscodeStreamProgress) {}

/// Serves the dynamic-HLS + transcode-stream flow behind one seam.
///
/// Port of the request→response essence of `DynamicHlsController` +
/// `HlsSegmentController` + the transcode branch of `VideosController` /
/// `UniversalAudioController`. Everything a handler needs — build a playlist
/// string, start-or-reuse a segment transcode and resolve the produced segment
/// file, resolve a legacy transcode-folder file, and run the progressive
/// transcode branch — lives here, so `ferrofin-api` handlers stay trait-only and
/// the `StreamState`/arg-building/ffmpeg-spawn machinery stays in the
/// implementation crate.
///
/// Implementations own the `TranscodeManager` job registry, the ffmpeg spawn
/// (via the segment-transcoder seam), and the `DynamicHlsPlaylistGenerator`; a
/// disabled implementation ([`crate::stubs::DisabledHlsStreamManager`]) returns
/// [`ServiceError::NotFound`] so hosts without a transcode runtime still route.
#[async_trait]
pub trait HlsStreamManager: Send + Sync {
    /// Builds the **master** HLS playlist (`master.m3u8`) for `request`.
    ///
    /// Port of `DynamicHlsController.GetMasterHls{Video,Audio}Playlist` →
    /// `DynamicHlsHelper.GetMasterHlsPlaylist`. `is_audio` selects the audio
    /// controller's master playlist.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the item/source cannot be resolved or the
    /// playlist cannot be produced.
    async fn master_playlist(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<String, ServiceError>;

    /// Builds the **variant** HLS playlist (`main.m3u8`) for `request`.
    ///
    /// Port of `GetVariantHls{Video,Audio}Playlist` → `GetVariantPlaylistInternal`
    /// → `DynamicHlsPlaylistGenerator.CreateMainPlaylist`.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the item/source cannot be resolved or the
    /// playlist cannot be produced.
    async fn variant_playlist(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<String, ServiceError>;

    /// Builds the **live** HLS playlist (`live.m3u8`) for `request`.
    ///
    /// Port of `DynamicHlsController.GetLiveHlsStream`.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the live stream cannot be resolved.
    async fn live_playlist(&self, request: &HlsStreamRequest) -> Result<String, ServiceError>;

    /// Starts (or reuses) the transcode for `request` and resolves segment
    /// `segment_id` on disk, ready to serve.
    ///
    /// Port of `GetHlsVideoSegment`/`GetHlsAudioSegment` → `GetDynamicSegment`
    /// (+ `StartFfMpeg` / `GetSegmentResult`). Waits until the segment exists or
    /// the transcode ends; a segment that never materialises is
    /// [`ServiceError::NotFound`].
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the transcode cannot be started or the
    /// segment does not appear.
    async fn dynamic_segment(
        &self,
        request: &HlsStreamRequest,
        segment_id: i32,
        is_audio: bool,
    ) -> Result<ServedFile, ServiceError>;

    /// Resolves a file inside the transcode cache directory by name, guarding
    /// against path traversal.
    ///
    /// Port of `HlsSegmentController.ValidateTranscodePath` + the
    /// `GetHlsVideoSegmentLegacy`/`GetHlsPlaylistLegacy`/`GetHlsAudioSegmentLegacy`
    /// serve path: `file_name` (`<segmentId><ext>`) must resolve *inside* the
    /// transcode folder. `require_m3u8` rejects a non-playlist match (the
    /// playlist-legacy route). `playlist_id` is the legacy video segment's
    /// `{playlistId}`: the folder must hold a file with the segment's extension
    /// or `.m3u8` whose path contains it. The served file's
    /// [`ServedFile::progress`] keeps that playlist's job (the served file's
    /// own without `playlist_id`) active until the response completes.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InvalidInput`] when `file_name` escapes the
    /// transcode folder (or is not a playlist under `require_m3u8`), and
    /// [`ServiceError::NotFound`] when no file matches `playlist_id` or the
    /// file does not exist, and [`ServiceError::Backend`] when the transcode
    /// folder cannot be prepared or listed.
    async fn resolve_transcode_file(
        &self,
        file_name: &str,
        require_m3u8: bool,
        playlist_id: Option<&str>,
    ) -> Result<ServedFile, ServiceError>;

    /// Runs the **progressive transcode** branch of `/Videos/{id}/stream` (and
    /// the audio equivalent), returning the produced file to serve.
    ///
    /// Port of the transcoding branch of `VideosController.GetVideoStream` /
    /// `UniversalAudioController` (when the source is not direct-playable).
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the transcode cannot be produced.
    async fn transcode_stream(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<ServedFile, ServiceError>;

    /// [`Self::transcode_stream`], told the first byte of an HTTP `Range`
    /// request (`None` for a whole response). A successor generation starts
    /// ffmpeg at the time that offset corresponds to; an existing growing file
    /// seeks to the offset.
    ///
    /// # Errors
    /// As [`Self::transcode_stream`].
    async fn transcode_stream_with_range(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
        _range_start: Option<u64>,
    ) -> Result<ServedFile, ServiceError> {
        self.transcode_stream(request, is_audio).await
    }

    /// Stops the active encoding(s) for `request`'s device / play session,
    /// deleting their partial files once it has returned (unless a job takes
    /// the output meanwhile, gl-1876): upstream does not await
    /// `KillTranscodingJobs` here.
    ///
    /// Port of `HlsSegmentController.StopEncodingProcess` → `KillTranscodingJobs`.
    /// Only [`device_id`](HlsStreamRequest::device_id) and
    /// [`play_session_id`](HlsStreamRequest::play_session_id) are read.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the kill cannot be dispatched.
    async fn stop_encoding(&self, request: &HlsStreamRequest) -> Result<(), ServiceError>;

    /// [`Self::stop_encoding`], returning only once the partial files are
    /// deleted too (unless a job takes the output meanwhile, gl-1876), as the
    /// playback-stop reports await `KillTranscodingJobs`
    /// (see [`TranscodeManager::kill_transcoding_jobs`]).
    ///
    /// The default is [`Self::stop_encoding`], for a manager whose stop leaves
    /// nothing to wait for.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the kill cannot be dispatched.
    async fn stop_encoding_awaiting_deletion(
        &self,
        request: &HlsStreamRequest,
    ) -> Result<(), ServiceError> {
        self.stop_encoding(request).await
    }

    /// Refreshes the keep-alive timer for the transcoding job(s) of a play
    /// session so an active-but-paused transcode is not reaped.
    ///
    /// Port of `PlaystateController.PingPlaybackSession` →
    /// `TranscodeManager.PingTranscodingJob`. `is_user_paused`, when set, records
    /// whether the client paused playback. A ping for a session with no live job
    /// is a successful no-op (the client pings on a fixed interval regardless).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InvalidInput`] if `play_session_id` is empty.
    async fn ping_transcoding_job(
        &self,
        play_session_id: &str,
        is_user_paused: Option<bool>,
    ) -> Result<(), ServiceError>;

    /// The transcoding job running for `play_session_id`, if any, matched
    /// without regard to case.
    ///
    /// Port of `TranscodeManager.GetTranscodingJob(playSessionId)`, which
    /// `PlaystateController.ValidatePlayMethod` asks before it keeps a
    /// reported `Transcode`, and `StreamingHelpers.GetStreamingState` for the
    /// source a direct-play request reads.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the job registry cannot be read.
    async fn get_transcoding_job(
        &self,
        play_session_id: &str,
    ) -> Result<Option<TranscodingJobHandle>, ServiceError>;

    /// Refuses to start new transcodes from here on (the HA drain's step 2):
    /// segments an existing job already produced keep being served, and a
    /// request that would (re)start one answers `503` with `Retry-After`.
    ///
    /// A manager with no transcode runtime starts nothing, so the default
    /// does nothing.
    fn begin_draining(&self) {}

    /// Stops local ffmpeg processes and quiesces heartbeats before a drain
    /// hands ownership off (C1). Idempotent: a timeout path calls it again to
    /// guarantee no local ffmpeg keeps writing the shared output.
    async fn stop_local_transcodes_for_drain(&self) {}

    /// Flushes every owned transcode's heartbeat and latest segment to its
    /// ownership row before the drain hands it off (HA-11). A manager without
    /// ownership rows has nothing to flush.
    async fn flush_transcode_ownership(&self) {}

    /// Drops the drained local jobs after the ownership handoff, keeping their
    /// files for the successor.
    async fn finish_drain(&self) {}

    /// Kills every transcode job as the host tears down, so no ffmpeg
    /// outlives the server lifetime that started it (gl-141), and returns once
    /// they are gone.
    ///
    /// A manager with no transcode runtime runs no job, so the default has
    /// nothing to stop.
    async fn shutdown(&self) {}
}

/// Compile-time assertion that [`HlsStreamManager`] is object-safe.
fn _assert_object_safe_hls_stream_manager(_: &dyn HlsStreamManager) {}

#[cfg(test)]
mod tests {
    use super::{TranscodingJobHandle, TranscodingJobType, TranscodingProgress};
    use ferrofin_model::dto::MediaSourceInfo;
    use uuid::Uuid;

    /// A request naming a user reads only that user's job's source; one naming
    /// none reads any job's; a job registered without a source has none.
    #[test]
    fn a_jobs_source_is_read_by_its_own_user_or_a_request_naming_none() {
        let (owner, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let job = |user_id, source: bool| TranscodingJobHandle {
            play_session_id: Some("session".to_owned()),
            path: "/transcodes/out.m3u8".to_owned(),
            job_type: TranscodingJobType::Hls,
            device_id: None,
            live_stream_id: None,
            media_source: source.then(|| std::sync::Arc::new(MediaSourceInfo::default())),
            user_id,
        };
        for (job_user, source, request_user, read) in [
            (Some(owner), true, Some(owner), true),
            (Some(owner), true, None, true),
            (None, true, None, true),
            (Some(owner), true, Some(other), false),
            (None, true, Some(owner), false),
            (Some(owner), false, Some(owner), false),
            (Some(owner), false, None, false),
        ] {
            assert_eq!(
                job(job_user, source)
                    .media_source_for(request_user)
                    .is_some(),
                read,
                "job {job_user:?} with a source {source}, request {request_user:?}"
            );
        }
    }

    /// `GetStreamingState` asks for the job only with a `PlaySessionId` that is
    /// not blank and no live stream named.
    #[test]
    fn a_stream_reads_a_job_only_for_a_named_session_without_a_live_stream() {
        for (session, live, expected) in [
            (Some("s1"), None, Some("s1")),
            (Some("s1"), Some(" "), Some("s1")),
            (Some("s1"), Some("live"), None),
            (Some(" \t"), None, None),
            (None, None, None),
        ] {
            assert_eq!(
                super::stream_job_session(session, live),
                expected,
                "{session:?} {live:?}"
            );
        }
    }

    /// Q-04 canary: the durable RequestJson projection never carries the raw
    /// query string or an access token, and rebuilds the planning inputs.
    #[test]
    fn assignment_mailbox_projection_drops_tokens_and_round_trips_safe_fields() {
        let request = super::HlsStreamRequest {
            item_id: Uuid::from_u128(0x1234),
            media_source_id: Some("source-1".to_owned()),
            play_session_id: Some("session-1".to_owned()),
            device_id: Some("device-1".to_owned()),
            user_id: Some(Uuid::from_u128(0x5678)),
            video_codec: Some("h264".to_owned()),
            audio_codec: Some("aac".to_owned()),
            current_runtime_ticks: 30_000_000,
            max_width: Some(1920),
            allow_video_stream_copy: false,
            requested_url: Some("/Videos/abc/stream.mp4?api_key=SECRET-TOKEN-CANARY".to_owned()),
            api_key: Some("SECRET-TOKEN-CANARY".to_owned()),
            query_string:
                "?api_key=SECRET-TOKEN-CANARY&videoCodec=h264&h264-profile=high&h264-level=51"
                    .to_owned(),
            ..super::HlsStreamRequest::default()
        };
        let mut assignment =
            super::TranscodeAssignmentRequest::new(&request, "vod", false, Some(2));
        assignment.takeover_since_ms = Some(1_700_000_000_000);
        let json = assignment.to_json().expect("serialize");
        assert!(!json.contains("SECRET-TOKEN-CANARY"), "{json}");
        assert!(!json.contains("api_key"), "{json}");
        assert!(!json.contains("query_string"), "{json}");
        let parsed = super::TranscodeAssignmentRequest::from_json(&json).expect("parse");
        assert_eq!(parsed.kind, "vod");
        assert!(!parsed.is_audio);
        assert_eq!(parsed.segment_id, Some(2));
        assert_eq!(parsed.takeover_since_ms, Some(1_700_000_000_000));
        let rebuilt = parsed.into_request();
        assert_eq!(rebuilt.item_id, request.item_id);
        assert_eq!(rebuilt.media_source_id, request.media_source_id);
        assert_eq!(rebuilt.user_id, request.user_id);
        assert_eq!(rebuilt.current_runtime_ticks, 30_000_000);
        assert_eq!(rebuilt.max_width, Some(1920));
        assert!(!rebuilt.allow_video_stream_copy);
        assert_eq!(rebuilt.api_key, None);
        assert_eq!(
            rebuilt.requested_url.as_deref(),
            Some("/Videos/abc/stream.mp4")
        );
        assert_eq!(
            rebuilt.query_string, "?h264-profile=high&h264-level=51",
            "only allowlisted codec options are reconstructed"
        );
    }

    #[test]
    fn transcoding_progress_default_is_all_none() {
        let p = TranscodingProgress::default();
        assert!(p.position_ticks.is_none());
        assert!(p.framerate.is_none());
        assert!(p.percent_complete.is_none());
        assert!(p.bytes_transcoded.is_none());
        assert!(p.bit_rate.is_none());
    }

    #[test]
    fn transcoding_job_type_is_copy_and_eq() {
        let a = TranscodingJobType::Hls;
        let b = a;
        assert_eq!(a, b);
        assert_ne!(TranscodingJobType::Progressive, TranscodingJobType::Dash);
    }
}
