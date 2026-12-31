//! [`FerrofinStreamStatePlanner`] — the concrete [`StreamStatePlanner`].
//!
//! This is the last large slice of the transcode port: turning a raw
//! [`HlsStreamRequest`] into a concrete [`TranscodePlan`] (the media-source
//! resolution, the [`EncodingJobInfo`] state, and the full ffmpeg HLS command
//! line). It is Jellyfin's `StreamingHelpers.GetStreamingState` +
//! `EncodingHelper.GetCommandLineArguments`, deliberately left behind the
//! [`StreamStatePlanner`] seam so the `HlsStreamManagerImpl` orchestration above
//! it stays testable.
//!
//! It lives in the composition-root binary (`ferrofin-server`) because it is the
//! one place that may depend on **both** `ferrofin-core`'s
//! [`MediaSourceManager`] **and**
//! `ferrofin-mediaencoding`'s [`EncodingHelper`] arg builder — the seam
//! (`HlsStreamManagerImpl`) lives in `ferrofin-hls`, which must not depend on
//! `ferrofin-core` (`RULES_CODE_REUSE`), so the concrete planner is injected from
//! above through the trait.
//!
//! # Scope
//!
//! The planner honours the target codecs the request declares (the device
//! profile was negotiated by `PlaybackInfo` before the client built the URL)
//! and **copies when it can** (the cheapest correct path):
//! [`EncodingHelper::can_stream_copy_video`] /
//! [`EncodingHelper::can_stream_copy_audio`] decide per stream, and a copyable
//! stream becomes a `-c:v copy` / `-c:a copy` remux. When it must re-encode, it
//! uses the hardware decoder, filter chain and encoder of the accelerator the
//! persisted encoding options select, **NVENC, VAAPI, QSV or VideoToolbox**
//! (`hardware_path_is_ported`), else the software encoder. AMF, RKMPP and
//! V4L2M2M are not supported (owner decision 2026-08-26): selecting one runs
//! the software path with a warning. A subtitle delivered as `Encode` is
//! burned in, on the GPU by the vendor chain on the hardware path.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_core::FerrofinServerApplicationPaths;
use ferrofin_hls::{PlaylistKind, StreamStatePlanner, TranscodePlan};
use ferrofin_mediaencoding::disc;
use ferrofin_mediaencoding::encoder::media_encoder::InputAnalysis;
use ferrofin_mediaencoding::encoder::{FfmpegVersion, split_args};
use ferrofin_mediaencoding::encoding_helper::helper::{
    shift_audio_codecs_if_needed, shift_video_codecs_if_needed, should_encode_subtitle,
};
use ferrofin_mediaencoding::encoding_helper::{bitstream, hw};
use ferrofin_mediaencoding::transcoding::HeldLiveStream;
use ferrofin_mediaencoding::{
    BaseEncodingJobOptions, EncodingHelper, EncodingJobInfo, FfmpegCapabilities,
};
use ferrofin_model::configuration::EncodingOptions;
use ferrofin_model::dlna::SubtitleDeliveryMethod;
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities::{
    EncoderPreset, HardwareAccelerationType, MediaStreamType, VideoType,
};
use ferrofin_model::entities_media::MediaStream;
use ferrofin_model::media_info::LiveStreamRequest;
use ferrofin_model::session::{TranscodeReasons, parse_transcode_reasons};
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::MediaSourceManager;
use ferrofin_traits::media_encoding::{
    AttachmentExtractor, HlsStreamRequest, MediaEncoder, SubtitleEncoder, TranscodeManager,
    TranscodingJobType,
};
use ferrofin_traits::system::{PathManager, ServerApplicationPaths};
use ferrofin_util::ticks::TICKS_PER_SECOND;

use crate::encoding_options::EncodingOptionsReader;

/// The HLS segment length, in seconds, of a re-encoded video (and of a copied
/// live stream) when the request declares no `SegmentLength`
/// (`StreamState.SegmentLength`): the first segment file can't close (and
/// playback can't begin) until this many seconds are encoded, so it directly
/// sets time-to-first-segment.
const DEFAULT_SEGMENT_LENGTH_SECS: i32 = 3;

/// The HLS segment length, in seconds, of a copied video when the request
/// declares no `SegmentLength` (`StreamState.SegmentLength`).
const COPY_SEGMENT_LENGTH_SECS: i32 = 6;

/// `StreamState.SegmentLength` for a request that declares none: a copied
/// video gets [`COPY_SEGMENT_LENGTH_SECS`] unless it is a segmented live stream
/// (`live`: no runtime) that no Apple client asked for; anything else gets
/// [`DEFAULT_SEGMENT_LENGTH_SECS`].
fn default_segment_length_secs(copied_video: bool, user_agent: Option<&str>, live: bool) -> i32 {
    const APPLE_USER_AGENTS: [&str; 5] = ["appletv", "cfnetwork", "ipad", "iphone", "ipod"];
    if !copied_video {
        return DEFAULT_SEGMENT_LENGTH_SECS;
    }
    let user_agent = user_agent.unwrap_or_default().to_ascii_lowercase();
    if live
        && !APPLE_USER_AGENTS
            .iter()
            .any(|name| user_agent.contains(name))
    {
        DEFAULT_SEGMENT_LENGTH_SECS
    } else {
        COPY_SEGMENT_LENGTH_SECS
    }
}

/// The first ffmpeg that takes `-hls_segment_options`; older ones call the
/// option `-hls_ts_options`. Port of `DynamicHlsController`'s
/// `_minFFmpegHlsSegmentOptions` (an option rename, not a tuning value).
const MIN_FFMPEG_HLS_SEGMENT_OPTIONS: FfmpegVersion = FfmpegVersion::new(5, 0);

/// The first ffmpeg whose libx265 B-frames play in fMP4 HLS on iOS; older
/// ones encode HLS libx265 with `-bf 0`. Port of `DynamicHlsController`'s
/// `_minFFmpegX265BframeInFmp4` (an ffmpeg fix, not a tuning value).
const MIN_FFMPEG_X265_BFRAME_IN_FMP4: FfmpegVersion = FfmpegVersion::with_build(7, 0, 1);

/// The default HLS segment container when the request declares none.
///
/// Port of the `DynamicHlsController` fallback: MPEG-TS (`ts`) segments.
const DEFAULT_SEGMENT_CONTAINER: &str = "ts";

/// The default output video codec when the request declares none.
///
/// Port of `StreamingHelpers`' default of `h264` for a video HLS stream — the
/// most broadly compatible target. Maps to `libx264` in [`EncodingHelper`].
const DEFAULT_VIDEO_CODEC: &str = "h264";

/// The default output audio codec when the request declares none.
///
/// Port of the `aac` default the audio HLS path uses — the most broadly
/// compatible target.
const DEFAULT_AUDIO_CODEC: &str = "aac";

/// The default encoder preset handed to [`EncodingHelper::video_quality_param`]
/// for a VOD job. A configured non-nullable preset, including auto, wins. Port of
/// `DynamicHlsController.DefaultVodEncoderPreset = EncoderPreset.veryfast`.
const DEFAULT_ENCODER_PRESET: EncoderPreset = EncoderPreset::veryfast;

/// The default encoder preset for an EVENT (`live.m3u8`) job, which must keep
/// up with real time. Port of
/// `DynamicHlsController.DefaultEventEncoderPreset = EncoderPreset.superfast`.
const DEFAULT_EVENT_ENCODER_PRESET: EncoderPreset = EncoderPreset::superfast;

/// How far past an HLS remux segment's start the input seek goes: upstream's
/// 0.5 s (`GetFastSeekCommandLineParameter`), so ffmpeg lands on the
/// keyframe the segment starts at rather than the one before it.
const HLS_REMUX_SEEK_OFFSET_TICKS: i64 = TICKS_PER_SECOND / 2;

/// The number of milliseconds per second.
const MS_PER_SECOND: i32 = 1000;

/// The concrete [`StreamStatePlanner`]: resolves a request into a transcode plan.
///
/// Holds the collaborators the resolution + arg-building needs: the
/// [`MediaSourceManager`] (item → [`MediaSourceInfo`]), the [`MediaEncoder`]
/// (input-argument + seek-time formatting), the [`EncodingHelper`] (encoder
/// selection, mapping, bitrate/quality/thread params, copy decision), the
/// [`ServerConfigurationManager`] (persisted encoding options), and the
/// application [`paths`](FerrofinServerApplicationPaths) (transcode cache root).
pub struct FerrofinStreamStatePlanner {
    media_sources: Arc<dyn MediaSourceManager>,
    encoder: Arc<dyn MediaEncoder>,
    encoding_helper: EncodingHelper<FfmpegCapabilities>,
    /// The server config manager — read for the persisted `encoding` options
    /// (hardware-acceleration type, presets) on each plan.
    config: Arc<dyn ServerConfigurationManager>,
    /// Reads `encoding.json` for each plan and reports a broken file once.
    encoding_reader: EncodingOptionsReader,
    paths: Arc<FerrofinServerApplicationPaths>,
    /// The subtitle encoder — resolves a burned **text** subtitle to its small
    /// extracted/external file (cached across requests), so the `subtitles`
    /// filter doesn't re-demux the whole media file on every ffmpeg (re)start.
    subtitles: Arc<dyn SubtitleEncoder>,
    /// Resolves the VAAPI device's driver and Vulkan interop on first use.
    ///
    /// The composition root shares one with the trickplay extractor
    /// ([`Self::with_vaapi_prober`]), so a render node is probed once; `new`
    /// builds its own from the ffmpeg path and boot capabilities it holds.
    vaapi_prober: Arc<crate::vaapi_probe::VaapiProber>,
    /// Resolves item/series/library display names for a starting job (see
    /// `display_names`) so transcode logs name what they play.
    /// Optional: `None` (the composition unit test) leaves the names empty —
    /// they are logging metadata, never load-bearing.
    library: Option<Arc<dyn ferrofin_traits::library::LibraryManager>>,
    /// The configured libraries, which name the library an item's location
    /// belongs to. `None` leaves the library name empty.
    virtual_folders: Option<Arc<dyn ferrofin_traits::library::VirtualFolderManager>>,
    /// Extracts a file's attachments (its fonts) before a subtitle burn-in
    /// that may need them, and names the folder the `subtitles` filter reads
    /// them from. `None` (unit tests that do not burn in) skips both.
    attachments: Option<(Arc<dyn AttachmentExtractor>, Arc<dyn PathManager>)>,
    /// The `-analyzeduration` / `-probesize` the media file and an external
    /// subtitle read with; Jellyfin's defaults unless configured.
    input_analysis: InputAnalysis,
    /// The running transcode jobs, whose source a request naming one's play
    /// session reads. `None` (unit tests) looks up no job.
    jobs: Option<Arc<dyn TranscodeManager>>,
}

impl FerrofinStreamStatePlanner {
    /// Assembles the planner from its collaborators.
    ///
    /// * `media_sources` — resolves an item id into its [`MediaSourceInfo`].
    /// * `encoder` — formats the ffmpeg input argument and the `-ss` seek time.
    /// * `encoding_helper` — builds the encoder/map/bitrate/quality/thread args
    ///   and the stream-copy decision (its [`FfmpegCapabilities`] carrying the
    ///   `-encoders` probe, so e.g. `libfdk_aac` is preferred when present).
    /// * `config` — the server configuration (persisted encoding options).
    /// * `paths` — the application paths (the transcode cache root).
    /// * `subtitles` — resolves a burned text subtitle to its cached file.
    #[must_use]
    pub fn new(
        media_sources: Arc<dyn MediaSourceManager>,
        encoder: Arc<dyn MediaEncoder>,
        encoding_helper: EncodingHelper<FfmpegCapabilities>,
        config: Arc<dyn ServerConfigurationManager>,
        paths: Arc<FerrofinServerApplicationPaths>,
        subtitles: Arc<dyn SubtitleEncoder>,
    ) -> Self {
        Self {
            vaapi_prober: Arc::new(crate::vaapi_probe::VaapiProber::new(
                std::path::PathBuf::from(encoder.encoder_path()),
                encoding_helper.capabilities().clone(),
            )),
            media_sources,
            encoder,
            encoding_helper,
            config,
            encoding_reader: EncodingOptionsReader::new("transcode planner"),
            paths,
            subtitles,
            library: None,
            virtual_folders: None,
            attachments: None,
            input_analysis: InputAnalysis::default(),
            jobs: None,
        }
    }

    /// Wires the running transcode jobs, so a request naming a job's play
    /// session reads that job's source (`StreamingHelpers.GetStreamingState`).
    #[must_use]
    pub fn with_jobs(mut self, jobs: Arc<dyn TranscodeManager>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// Sets the configured `FFmpeg:analyzeduration` / `FFmpeg:probesize`
    /// (`ffmpeg_analyze_duration`, `ffmpeg_probe_size`). The composition root
    /// calls this.
    #[must_use]
    pub fn with_input_analysis(mut self, input_analysis: InputAnalysis) -> Self {
        self.input_analysis = input_analysis;
        self
    }

    /// Wires attachment extraction, so a burned-in text subtitle finds the
    /// fonts its file ships (`TranscodeManager.StartFfMpeg`'s
    /// `ExtractAllAttachments`, and `GetTextSubtitlesFilter`'s `fontsdir`
    /// from `GetAttachmentFolderPath`). The composition root calls this.
    #[must_use]
    pub fn with_attachments(
        mut self,
        extractor: Arc<dyn AttachmentExtractor>,
        path_manager: Arc<dyn PathManager>,
    ) -> Self {
        self.attachments = Some((extractor, path_manager));
        self
    }

    /// Wires the library seam so transcode logs carry item/series/library
    /// display names (the composition root calls this; unit tests skip it).
    #[must_use]
    pub fn with_library(
        mut self,
        library: Arc<dyn ferrofin_traits::library::LibraryManager>,
    ) -> Self {
        self.library = Some(library);
        self
    }

    /// Uses `prober` for the VAAPI device, the one the trickplay extractor
    /// shares, instead of the planner's own.
    #[must_use]
    pub fn with_vaapi_prober(mut self, prober: Arc<crate::vaapi_probe::VaapiProber>) -> Self {
        self.vaapi_prober = prober;
        self
    }

    /// Wires the configured libraries, which the transcode logs name an
    /// item's library by.
    #[must_use]
    pub fn with_virtual_folders(
        mut self,
        folders: Arc<dyn ferrofin_traits::library::VirtualFolderManager>,
    ) -> Self {
        self.virtual_folders = Some(folders);
        self
    }

    /// The name of the library whose location holds `item` (its `TopParentId`
    /// is that location's folder; a row an older scan wrote names the
    /// library), for the transcode logs. Read from the snapshot: the full
    /// listing re-reads every library from disk.
    async fn library_name(
        &self,
        item: &ferrofin_db::entities::base_items::BaseItemEntity,
    ) -> Option<String> {
        let folders = self.virtual_folders.as_ref()?;
        let folders = folders.library_folders().await.ok()?;
        ferrofin_model::entities_media::owning_library(
            &folders,
            item.top_parent_id.as_deref(),
            item.path.as_deref(),
        )?
        .name
        .clone()
    }

    /// The effective [`EncodingOptions`] for this planner, read from the persisted
    /// named `encoding` config (falling back to [`EncodingOptions::default`] when
    /// unset or unreadable, and saying so). This is what carries the user's
    /// hardware-acceleration choice (e.g. NVENC) into the transcode arg builder.
    async fn encoding_options(&self) -> EncodingOptions {
        self.encoding_reader.read(self.config.as_ref()).await
    }

    /// Resolves the [`MediaSourceInfo`] for `request` through
    /// [`MediaSourceManager::get_stream_media_source`], the selection the
    /// direct-play routes share, with the source of the job running for the
    /// request's play session.
    async fn resolve_media_source(
        &self,
        request: &HlsStreamRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        let live_stream_id = request
            .opened_live_stream_id
            .as_deref()
            .or(request.live_stream_id.as_deref());
        let session = ferrofin_traits::media_encoding::stream_job_session(
            request.play_session_id.as_deref(),
            live_stream_id,
        );
        let job = match (&self.jobs, session) {
            (Some(jobs), Some(id)) => jobs.get_transcoding_job_by_session(id).await?,
            _ => None,
        };
        // Not a live stream opened for the job, which then names none: only a
        // start that holds that one reads it, as `opened_live_stream_id`.
        let job_source = job.as_ref().and_then(|job| {
            job.media_source_for(request.user_id)
                .filter(|source| source.live_stream_id.is_none() || job.live_stream_id.is_some())
        });
        self.media_sources
            .get_stream_media_source(
                request.item_id,
                request.media_source_id.as_deref(),
                live_stream_id,
                job_source,
            )
            .await
    }
}

/// Splits a comma-delimited codec parameter into ordered, non-empty tokens.
///
/// Jellyfin sends the client's supported codecs as a comma-separated,
/// preference-ordered list (e.g. `h264,hevc,vp9,av1`). The first token is the
/// preferred transcode target; the whole set is what the client can play.
fn split_codecs(param: Option<&str>) -> Vec<String> {
    param
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether the configured accelerator is one Ferrofin supports.
///
/// Naming a vendor encoder is not enough on its own — the filter chain and the
/// encoder-parameter arms have to exist too, or the job gets an encoder with no
/// preset, no rate control and no scaler, which is worse than the software
/// transcode it would otherwise have had.
///
/// **NVENC, VAAPI, QSV and VideoToolbox are supported. AMF, RKMPP and V4L2M2M
/// are not**, and that is a project decision rather than a gap waiting to be
/// filled: their chains cannot be verified without the hardware to run them on,
/// and shipping an unverified hardware pipeline is how you get silent green
/// frames. Owner's call, 2026-08-26 (VideoToolbox brought back 2026-12-18, the
/// owner verifying it on Macs). Un-supporting path: port the vendor's chain and
/// its `GetEncoderParam`/`GetVideoBitrateParam` arms, verify on real hardware,
/// then add it here.
///
/// Selecting an unsupported accelerator is safe — the job takes the software
/// path — but it is not silent; see [`warn_unsupported_accelerator`].
fn hardware_path_is_ported(options: &EncodingOptions) -> bool {
    matches!(
        options.hardware_acceleration_type,
        HardwareAccelerationType::nvenc
            | HardwareAccelerationType::vaapi
            | HardwareAccelerationType::qsv
            | HardwareAccelerationType::videotoolbox
    )
}

/// `GetVideoProcessingFilterParam`'s placement of the frame-rate cap in the
/// main chain: behind a deinterlacer, which needs the neighbouring frames, at
/// the end (PR 17058); otherwise at the head, so the rest of the chain filters
/// only the frames kept.
fn with_frame_rate_cap(
    mut main: Vec<String>,
    fps: Option<&str>,
    deinterlaced: bool,
) -> Vec<String> {
    if let Some(fps) = fps {
        if deinterlaced {
            main.push(fps.to_owned());
        } else {
            main.insert(0, fps.to_owned());
        }
    }
    main
}

/// Says once, loudly, that a configured accelerator will not be used.
///
/// Without this the operator picks AMF in the dashboard, gets a working but
/// software transcode, and has nothing to tell them why their GPU is idle —
/// which is indistinguishable from hardware acceleration being broken.
/// VideoToolbox is supported but only runs on macOS with an ffmpeg built with
/// it; selected anywhere else, it says so too.
fn warn_unsupported_accelerator(options: &EncodingOptions, caps: &FfmpegCapabilities) {
    use std::sync::OnceLock;
    static WARNED: OnceLock<()> = OnceLock::new();
    let Some(reason) = unusable_accelerator(options, caps) else {
        return;
    };
    if WARNED.set(()).is_ok() {
        tracing::warn!(
            accelerator = ?options.hardware_acceleration_type,
            reason,
            "the configured hardware accelerator will not be used; transcoding in software"
        );
    }
}

/// Why the configured accelerator will not be used, or `None` when it will (or
/// none is configured).
fn unusable_accelerator(
    options: &EncodingOptions,
    caps: &FfmpegCapabilities,
) -> Option<&'static str> {
    match options.hardware_acceleration_type {
        HardwareAccelerationType::none => None,
        HardwareAccelerationType::videotoolbox if !caps.platform().is_macos() => {
            Some("VideoToolbox runs on macOS only")
        }
        HardwareAccelerationType::videotoolbox if !caps.supports_hwaccel("videotoolbox") => {
            Some("this ffmpeg was built without the videotoolbox hwaccel")
        }
        _ if hardware_path_is_ported(options) => None,
        _ => Some("not supported by Ferrofin (supported: nvenc, vaapi, qsv, videotoolbox)"),
    }
}

/// The `-filter_complex` pads of a subtitle burn-in, for the hardware chains
/// and the software overlay alike.
///
/// As upstream's `GetVideoProcessingFilterParam`: the video by `find_index`
/// and the subtitle by its ffmpeg index (`GetSubtitleStreamIndexForFfmpeg`,
/// `find_index` plus a Blu-ray source's TrueHD/Atmos streams before it, which
/// ffprobe does not list but ffmpeg counts), not by the streams' own `index`:
/// the pads have to name the same numbers `map_args` does, and the two diverge
/// as soon as a source's streams are not contiguously indexed. It matters most
/// for an external subtitle, which is input 1 with a single stream at index 0
/// whatever its index in the parent source. A stream missing from the source
/// is `-1`, which ffmpeg refuses rather than reading some other stream.
fn stream_pads(
    media_source: &MediaSourceInfo,
    subtitle: Option<&MediaStream>,
    video: Option<&MediaStream>,
) -> hw::sw_chain::StreamPads {
    use ferrofin_mediaencoding::encoding_helper::helper::{
        find_index, get_subtitle_stream_index_for_ffmpeg,
    };
    hw::sw_chain::StreamPads {
        subtitle_is_external: subtitle.is_some_and(|s| s.is_external),
        subtitle_index: subtitle
            .map_or(0, |s| get_subtitle_stream_index_for_ffmpeg(media_source, s)),
        video_index: video.map_or(0, |v| find_index(&media_source.media_streams, v)),
    }
}

/// The rate ffmpeg encodes a constant-rate output at when no `-r` is set.
///
/// Port of the first rule of libavformat's `av_guess_frame_rate`, whose
/// constants these are: the source's real rate (`r_frame_rate`), not its
/// average, which would misplace every cut on a VFR source; but the average
/// when the real rate is a timestamp-grid artefact (above 210 against an
/// average below 70, e.g. `1000/1` on a millisecond grid). Divergence:
/// upstream reads `RealFrameRate` alone, which pins a GOP of 3000 frames
/// (100 s at the 30 fps ffmpeg encodes at) on such a file. ffmpeg's
/// field-coding rule is not ported: it needs the codec frame rate, which
/// ffprobe does not report, so a doubled-`tbr` source (`25 fps, 50 tbr`)
/// gets a GOP of two segments. No segment is cut by that GOP alone: libsvtav1
/// also forces keyframes on time (`hls_video_key_frame_arguments`), and the
/// encoders that take a GOP alone, AMF and RKMPP, are never selected.
fn guessed_frame_rate(video: &MediaStream) -> Option<f32> {
    match (video.real_frame_rate, video.average_frame_rate) {
        (Some(real), Some(average)) if real > 210.0 && average > 0.0 && average < 70.0 => {
            Some(average)
        }
        (real, _) => real,
    }
}

/// The first client video codec after the native allow-encoding reordering.
///
/// `AttachMediaSourceInfo` keeps a single/all-disallowed list intact, preserving
/// direct copy and explicit client choices. Software encoder dispatch remains
/// available when no supported hardware encoder is selected.
fn preferred_transcode_video_codec(codecs: &[String]) -> String {
    codecs
        .first()
        .cloned()
        .unwrap_or_else(|| DEFAULT_VIDEO_CODEC.to_owned())
}

/// The client-supported codec set that drives the stream-copy decision.
///
/// A bare `copy` request instead declares the *source* codec supported (so the
/// stream copies through); otherwise the parsed preference list is the supported
/// set, falling back to the resolved `target` when the client named none.
fn supported_codecs(codecs: &[String], source: Option<&MediaStream>, target: &str) -> Vec<String> {
    if codecs
        .iter()
        .any(|c| EncodingJobInfo::is_copy_codec(Some(c)))
    {
        source
            .and_then(|s| s.codec.clone())
            .map_or_else(|| codecs.to_vec(), |c| vec![c])
    } else if codecs.is_empty() {
        vec![target.to_owned()]
    } else {
        codecs.to_vec()
    }
}

/// The `stream_type` stream to transcode. Port of `EncodingHelper.GetMediaStream`
/// (`returnFirstIfNoIndex: true`), as `AttachMediaSourceInfo` calls it: the
/// stream at `desired_index` when the request names one that exists, else — by
/// stream index — the first audio stream with channels (then any audio), or
/// the first stream of another type. `IsDefault` plays no part: the client's
/// choice reaches the server as the index (`StreamInfo::to_url`).
fn media_stream(
    streams: &[MediaStream],
    desired_index: Option<i32>,
    stream_type: MediaStreamType,
) -> Option<MediaStream> {
    let mut of_type: Vec<&MediaStream> = streams
        .iter()
        .filter(|s| s.stream_type == stream_type)
        .collect();
    of_type.sort_by_key(|s| s.index);
    if let Some(index) = desired_index
        && let Some(stream) = of_type.iter().find(|s| s.index == index)
    {
        return Some((*stream).clone());
    }
    if stream_type == MediaStreamType::Audio
        && let Some(stream) = of_type.iter().find(|s| s.channels.is_some_and(|c| c > 0))
    {
        return Some((*stream).clone());
    }
    of_type.first().map(|s| (*s).clone())
}

/// The subtitle stream at `index` from `streams`, if present.
///
/// Port of the `SubtitleStreamIndex` selection: the request names the subtitle
/// track by its media-stream index.
fn subtitle_stream(streams: &[MediaStream], index: Option<i32>) -> Option<MediaStream> {
    let index = index?;
    streams
        .iter()
        .find(|s| s.stream_type == MediaStreamType::Subtitle && s.index == index)
        .cloned()
}

/// Reads an integer query param (case-insensitive key) from a `?a=b&c=d` string.
/// The subtitle index rides in the transcode URL's query rather than a typed
/// field on the request, so the planner parses it here.
fn query_param_i32(query_string: &str, key: &str) -> Option<i32> {
    query_param(query_string, key).and_then(|v| v.parse().ok())
}

/// Reads a raw query param value (case-insensitive key) from a `?a=b&c=d` string.
fn query_param<'a>(query_string: &'a str, key: &str) -> Option<&'a str> {
    query_string
        .trim_start_matches('?')
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// The subtitle track `request` names: its field, which the legacy `params`
/// key sets too, else the raw query's.
fn requested_subtitle_index(request: &HlsStreamRequest) -> Option<i32> {
    request
        .subtitle_stream_index
        .or_else(|| query_param_i32(&request.query_string, "SubtitleStreamIndex"))
}

/// The delivery method `request` names, read as [`requested_subtitle_index`].
fn requested_subtitle_method(request: &HlsStreamRequest) -> Option<&str> {
    request
        .subtitle_method
        .as_deref()
        .or_else(|| query_param(&request.query_string, "SubtitleMethod"))
}

/// Port of `StreamingHelpers.ParseStreamOptions`: every raw query pair whose
/// key starts with a lower-case letter is a per-codec stream option (the
/// generated transcode URL lower-cases e.g. `h264-profile`, `aac-profile`,
/// `hevc-level`), keyed and valued as decoded. A repeated key keeps its last
/// value (the dictionary indexer).
fn parse_stream_options(query_string: &str) -> Vec<(String, String)> {
    let mut options: Vec<(String, String)> = Vec::new();
    for (key, value) in ferrofin_hls::query_pairs(query_string) {
        if !key.chars().next().is_some_and(char::is_lowercase) {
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

/// Port of `EncodingHelper.LosslessAudioCodecs.Contains(codec)`: the output
/// codecs whose HLS bitrate is the source's own (`alac`, `ape`, `flac`, `mlp`,
/// `truehd`, `wavpack`).
fn is_lossless_audio_codec(codec: &str) -> bool {
    ["alac", "ape", "flac", "mlp", "truehd", "wavpack"]
        .iter()
        .any(|c| codec.eq_ignore_ascii_case(c))
}

/// Parses a `SubtitleMethod` query value (the names `StreamInfo::to_url` emits).
fn parse_subtitle_method(value: &str) -> Option<SubtitleDeliveryMethod> {
    let method = if value.eq_ignore_ascii_case("Encode") {
        SubtitleDeliveryMethod::Encode
    } else if value.eq_ignore_ascii_case("Embed") {
        SubtitleDeliveryMethod::Embed
    } else if value.eq_ignore_ascii_case("External") {
        SubtitleDeliveryMethod::External
    } else if value.eq_ignore_ascii_case("Hls") {
        SubtitleDeliveryMethod::Hls
    } else if value.eq_ignore_ascii_case("Drop") {
        SubtitleDeliveryMethod::Drop
    } else {
        return None;
    };
    Some(method)
}

/// Source StreamingHelpers.GetOutputFileExtension for the ordinary stream routes.
fn progressive_container(
    request: &HlsStreamRequest,
    is_audio: bool,
    source: &MediaSourceInfo,
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
) -> Result<String, ServiceError> {
    if let Some(container) = request.output_container.as_deref() {
        if !ferrofin_model::media_info::is_valid_stream_identifier(container) {
            return Err(ServiceError::InvalidInput(
                "invalid streaming container".to_owned(),
            ));
        }
        let container = container.trim_start_matches('.');
        if !container.is_empty() {
            return Ok(container.to_owned());
        }
    }
    if request
        .output_container
        .as_deref()
        .is_none_or(str::is_empty)
        && (request
            .live_stream_id
            .as_ref()
            .is_some_and(|value| !value.trim().is_empty())
            || source.is_infinite_stream)
    {
        return Ok("ts".to_owned());
    }
    // A file asked for as `Static` reaches the encoder only when the legacy
    // `params` key said so, and keeps its source's container. A disc folder
    // always comes here.
    let keeps_container =
        request.is_static && !matches!(source.video_type, Some(VideoType::BluRay | VideoType::Dvd));
    let codec = if is_audio { audio_codec } else { video_codec };
    let codec = codec.filter(|_| !keeps_container);
    let inferred = codec.and_then(|codec| match codec.to_ascii_lowercase().as_str() {
        "h264" if !is_audio => Some("ts"),
        "hevc" | "av1" if !is_audio => Some("mp4"),
        "theora" if !is_audio => Some("ogv"),
        "vp8" | "vp9" | "vpx" if !is_audio => Some("webm"),
        "wmv" if !is_audio => Some("asf"),
        "aac" if is_audio => Some("aac"),
        "mp3" if is_audio => Some("mp3"),
        "vorbis" if is_audio => Some("ogg"),
        "wma" if is_audio => Some("wma"),
        _ => None,
    });
    inferred
        .map(str::to_owned)
        .or_else(|| {
            source
                .container
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| {
                    value
                        .split(',')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_owned()
                })
        })
        .ok_or_else(|| ServiceError::backend("failed to find a progressive output container"))
}

/// The extension, without its dot, of the segments ffmpeg writes for
/// `segment_container`: the shared
/// [`segment_file_extension`](ferrofin_mediaencoding::encoding_helper::helper::segment_file_extension),
/// which the stream and transcode managers read too.
fn segment_extension_without_dot(segment_container: &str) -> &'static str {
    ferrofin_mediaencoding::encoding_helper::helper::segment_file_extension(segment_container)
        .trim_start_matches('.')
}

/// Whether `codec` is HEVC (H.265), which needs the `hvc1` codec tag + fMP4 to
/// decode in browser MSE. Port of `EncodingHelper.IsH265`.
fn is_hevc(codec: &str) -> bool {
    codec.eq_ignore_ascii_case("hevc") || codec.eq_ignore_ascii_case("h265")
}

/// Selects the HEVC Dolby Vision MP4 sample entry tag.
///
/// Profile 8 uses `hvc1` (what Dolby's official streams use; `dvh1` breaks
/// strict-tag players like Safari). All other profiles use `dvh1`. Port of
/// `DynamicHlsController.GetDolbyVisionHevcCodecTag`.
fn dolby_vision_hevc_codec_tag(stream: Option<&MediaStream>) -> &'static str {
    if stream.and_then(|s| s.dv_profile) == Some(8) {
        "hvc1"
    } else {
        "dvh1"
    }
}

/// The HLS `-hls_segment_type` token for `segment_container`.
///
/// Port of the `hls_segment_type` selection: `mp4` → `fmp4`, else `mpegts`.
fn hls_segment_type(segment_container: &str) -> &'static str {
    if ferrofin_mediaencoding::encoding_helper::helper::is_mp4_segment_container(segment_container)
    {
        "fmp4"
    } else {
        "mpegts"
    }
}

#[async_trait]
impl StreamStatePlanner for FerrofinStreamStatePlanner {
    /// Resolves the human-readable names for the playing item — its own title,
    /// its series (episodes), and its library — for the transcode logs.
    /// Best-effort by design: any miss leaves the field empty. Asked only when
    /// a job starts: it reads the item from the database.
    async fn display_names(
        &self,
        item_id: uuid::Uuid,
    ) -> ferrofin_mediaencoding::TranscodeDisplayNames {
        let mut names = ferrofin_mediaencoding::TranscodeDisplayNames::default();
        let Some(library) = &self.library else {
            return names;
        };
        let Ok(Some(item)) = library.get_item_by_id(item_id).await else {
            return names;
        };
        names.item_name = item.name.clone();
        names.series_name = item.series_name.clone();
        names.library_name = self.library_name(&item).await;
        names
    }

    /// `OpenLiveStream(new LiveStreamRequest { OpenToken })`.
    async fn open_live_stream(
        &self,
        open_token: Option<&str>,
    ) -> Result<HeldLiveStream, ServiceError> {
        let request = LiveStreamRequest {
            open_token: open_token.map(str::to_owned),
            ..LiveStreamRequest::default()
        };
        let (_, held) = HeldLiveStream::open(&self.media_sources, &request).await?;
        Ok(held)
    }

    async fn hls_output(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
    ) -> Result<(PathBuf, String), ServiceError> {
        // `plan`'s non-progressive branch: the output container is the
        // segment container, and the playlist is `{output_id}.m3u8`.
        let segment_container = requested_segment_container(request);
        let transcode_root = PathBuf::from(
            ferrofin_traits::system::prepare_transcode_path_off_runtime(self.paths.clone()).await?,
        );
        let playlist_path = transcode_root.join(format!(
            "{}.m3u8",
            output_id(request, &segment_container, is_audio)
        ));
        Ok((playlist_path, segment_container))
    }

    // The plan is the linear `GetStreamingState` → `GetCommandLineArguments`
    // orchestration: five clearly-labelled steps (resolve source, copy-vs-
    // transcode, populate state, build args, return). Splitting it would only
    // scatter the sequence across helpers that re-thread most of the same values.
    #[allow(clippy::too_many_lines)]
    async fn plan(
        &self,
        request: &HlsStreamRequest,
        is_audio: bool,
        segment_id: Option<i32>,
        kind: PlaylistKind,
    ) -> Result<TranscodePlan, ServiceError> {
        // ---- (1) RESOLVE MEDIA SOURCE (GetStreamingState) -------------------
        let media_source = self.resolve_media_source(request).await?;
        // `StreamingHelpers.GetStreamingState`, live branch: "cap the max
        // bitrate when it is too high. This is usually due to ffmpeg is unable
        // to probe the source liveTV streams' bitrate." A client asking for its
        // "auto" ceiling (100-140 Mbps) would otherwise put that straight into
        // `-maxrate` and suppress the downscale filter for a channel the tuner
        // itself caps far lower.
        let requested_video_bitrate = match (
            request.video_bitrate,
            media_source.fallback_max_streaming_bitrate,
        ) {
            (Some(requested), Some(fallback)) => Some(requested.min(fallback)),
            (requested, _) => requested,
        };
        let media_path = media_source
            .encoder_path
            .as_ref()
            .filter(|path| !path.is_empty() && media_source.encoder_protocol.is_some())
            .or(media_source.path.as_ref())
            .cloned()
            .ok_or_else(|| ServiceError::backend("media source has no path"))?;
        let run_time_ticks = media_source.run_time_ticks.unwrap_or(0);
        let is_input_video = if let Some(library) = &self.library {
            library
                .get_item_by_id(request.item_id)
                .await?
                .is_some_and(|item| item.media_type.as_deref() == Some("Video"))
        } else {
            !is_audio
                || media_source
                    .media_streams
                    .iter()
                    .any(|stream| stream.stream_type == MediaStreamType::Video)
        };

        // `AttachMediaSourceInfo`: a video request picks its tracks by the
        // requested indexes; an audio request takes the first audio stream.
        let streams = &media_source.media_streams;
        let (video_stream, audio_stream) = if is_audio {
            (None, media_stream(streams, None, MediaStreamType::Audio))
        } else {
            (
                media_stream(streams, request.video_stream_index, MediaStreamType::Video),
                media_stream(streams, request.audio_stream_index, MediaStreamType::Audio),
            )
        };
        // The transcode URL carries both the subtitle index and the negotiated
        // delivery (`SubtitleMethod`, written by `StreamInfo::to_url`). Honour
        // the method: only `Encode` burns the track into the video. Treating a
        // bare index as burn-in doubled subtitles — the client rendered the
        // external/embedded track the PlaybackInfo DTO promised it, on top of
        // the burn-in. An absent method with an index means Encode (the C#
        // enum default).
        let subtitle_index = requested_subtitle_index(request);
        // `AttachMediaSourceInfo` selects a subtitle in its video-request
        // branch alone: an audio request's index selects nothing. Its method is
        // still read, for the master playlist's subtitle group (upstream's
        // audio master throws on `VideoRequest!` there instead).
        let subtitle_stream = if is_audio {
            None
        } else {
            subtitle_stream(&media_source.media_streams, subtitle_index)
        };
        let requested_subtitle_method =
            requested_subtitle_method(request).and_then(parse_subtitle_method);
        let subtitle_delivery_method = if subtitle_stream.is_some() {
            requested_subtitle_method.unwrap_or(SubtitleDeliveryMethod::Encode)
        } else {
            // No selected stream: the request DTO's `SubtitleMethod` default
            // (`subtitleMethod ?? SubtitleDeliveryMethod.External` on every HLS
            // route). The master playlist keys its subtitle group off this, so
            // it must not read as `Hls` when nothing was selected.
            requested_subtitle_method.unwrap_or(SubtitleDeliveryMethod::External)
        };
        // `AttachMediaSourceInfo`'s `NormalizeSubtitleEmbed`, in its video-request
        // branch: a DVB subtitle is burned in rather than embedded, before the
        // copy decision reads the method.
        let subtitle_delivery_method = if is_audio {
            subtitle_delivery_method
        } else {
            ferrofin_mediaencoding::encoding_helper::helper::normalize_subtitle_embed(
                subtitle_stream.as_ref(),
                subtitle_delivery_method,
            )
        };

        // `StreamingHelpers.GetStreamingState`: a non-blank `subtitleCodec`
        // becomes `SupportedSubtitleCodecs`, split on commas with empty entries
        // dropped (`Split(',', RemoveEmptyEntries)`, which trims nothing). The
        // stream and HLS routes validate it (`stream_pattern_failures`), and
        // the embed arguments check it again before writing it.
        let supported_subtitle_codecs: Vec<String> = request
            .subtitle_codec
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map_or_default(|value| {
                value
                    .split(',')
                    .filter(|codec| !codec.is_empty())
                    .map(str::to_owned)
                    .collect()
            });

        let progressive = kind == PlaylistKind::Progressive;
        let options = self.encoding_options().await;
        // `StreamState.SegmentLength`: an explicit `SegmentLength` from the
        // client wins outright; without one the length depends on the output
        // video codec, so it is settled after step (2)
        // ([`default_segment_length_secs`]). The request value was
        // previously gated on `encoding_thread_count >= 0` — an unrelated knob
        // that defaults to -1 (auto), so a client's negotiated `SegmentLength`
        // (device profiles emit it, `StreamInfo::to_url` forwards it) was
        // silently dropped on every default install: a 6s-segment profile got
        // 3s segments, doubling both the playlist and the number of segment
        // requests a client makes over a film.
        let requested_segment_length = request.segment_length.filter(|&secs| secs > 0);
        let segment_container = requested_segment_container(request);

        // ---- (2) COPY-vs-TRANSCODE per stream -------------------------------
        // The client sends the video/audio codecs as a comma-delimited,
        // preference-ordered list (e.g. `h264,hevc,vp9,av1`): the whole set is
        // what it can play (drives the copy decision), and the first entry is the
        // preferred transcode target. The raw list is NOT a valid ffmpeg `-c:v`/
        // `-c:a` encoder name, so it must be resolved to a single codec here — a
        // passed-through list makes ffmpeg exit immediately and the whole
        // transcode (hence playback) fails.
        let mut video_codecs = split_codecs(request.video_codec.as_deref());
        let inferred_audio_codec =
            if progressive && request.audio_codec.as_deref().is_none_or(str::is_empty) {
                let url = request.requested_url.as_deref().unwrap_or_default();
                let suffix = url.rsplit_once('.').map_or(url, |(_, suffix)| suffix);
                Some(ferrofin_mediaencoding::encoding_helper::helper::infer_audio_codec(suffix))
            } else {
                None
            };
        let mut audio_codecs = split_codecs(
            inferred_audio_codec
                .as_deref()
                .or(request.audio_codec.as_deref()),
        );
        // `AttachMediaSourceInfo`: codecs the server may not or should not
        // produce drop to the end, so they are neither the target nor preferred.
        shift_video_codecs_if_needed(&mut video_codecs, &options);
        shift_audio_codecs_if_needed(&mut audio_codecs, audio_stream.as_ref());

        // Native AttachMediaSourceInfo selects the first codec after shifting
        // disallowed encodings, independently of the software/hardware encoder.
        let requested_video_codec = preferred_transcode_video_codec(&video_codecs);
        let requested_audio_codec = audio_codecs
            .iter()
            .find(|c| self.encoding_helper.can_encode_to_audio_codec(c))
            .or_else(|| audio_codecs.first())
            .cloned()
            .unwrap_or_else(|| DEFAULT_AUDIO_CODEC.to_owned());
        let output_container = if progressive {
            progressive_container(
                request,
                is_audio,
                &media_source,
                (!video_codecs.is_empty()).then_some(requested_video_codec.as_str()),
                (!audio_codecs.is_empty()).then_some(requested_audio_codec.as_str()),
            )?
        } else {
            segment_container.clone()
        };
        let state_output_container = if progressive {
            request
                .output_container
                .as_deref()
                .filter(|value| !value.is_empty())
                .map_or_else(
                    || output_container.clone(),
                    |value| value.trim_start_matches('.').to_owned(),
                )
        } else {
            output_container.clone()
        };
        let output_extension = match output_container.to_ascii_lowercase().as_str() {
            "mpegts" => "ts".to_owned(),
            "matroska" => "mkv".to_owned(),
            _ => output_container.to_ascii_lowercase(),
        };
        if progressive && !ferrofin_model::media_info::is_valid_stream_identifier(&output_extension)
        {
            return Err(ServiceError::InvalidInput(
                "invalid progressive output container".to_owned(),
            ));
        }

        // Build the base options from the request so the copy decision + arg
        // builder read the client's declared targets/limits. The subtitle index
        // is load-bearing: `can_stream_copy_video` must refuse `-c:v copy` when a
        // subtitle is burned in (a filter and a stream-copy can't coexist —
        // ffmpeg exits immediately and playback never starts).
        let base_request = BaseEncodingJobOptions {
            audio_codec: Some(requested_audio_codec.clone()),
            transcoding_max_audio_channels: request.transcoding_max_audio_channels,
            // The typed `DynamicHlsController` members `GetRequested*` read
            // before falling back to a per-codec stream option.
            audio_channels: request.audio_channels,
            max_audio_channels: request.max_audio_channels,
            max_audio_bit_depth: request.max_audio_bit_depth,
            max_ref_frames: request.max_ref_frames,
            max_video_bit_depth: request.max_video_bit_depth,
            deinterlace: request.deinterlace,
            audio_sample_rate: request.audio_sample_rate,
            is_static: request.is_static,
            context: request.context.unwrap_or(if progressive && is_audio {
                ferrofin_model::dlna::EncodingContext::Static
            } else {
                ferrofin_model::dlna::EncodingContext::Streaming
            }),
            // A segment's transcode starts at the playlist time its URL
            // carries (`StartTimeTicks = CurrentRuntimeTicks` in
            // `GetDynamicSegment`), which for a remux cut on keyframes is not
            // `segment_id * segment_length`.
            start_time_ticks: if progressive {
                request.start_time_ticks
            } else {
                segment_id
                    .map(|_| request.current_runtime_ticks)
                    .filter(|ticks| *ticks > 0)
            },
            subtitle_stream_index: subtitle_index,
            // The PlaybackInfo-negotiated caps: they drive the bitrate params
            // (`-maxrate`/`-b:a`), the downscale filter, the framerate cap, and
            // the copy veto.
            video_bit_rate: requested_video_bitrate,
            audio_bit_rate: request.audio_bitrate,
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
            // The profile/level/framerate/size requests feed the master
            // playlist's CODECS/RESOLUTION/FRAME-RATE fields (and the level
            // clamp) exactly as `BaseEncodingJobOptions` does upstream.
            profile: request.profile.clone(),
            level: request.level.clone(),
            framerate: request.framerate,
            width: request.width,
            height: request.height,
            // `ParseStreamOptions`: every query key starting lower-case is a
            // per-codec stream option (`h264-profile`, `aac-profile`, …) — the
            // only way a real client's requested profile/level reaches
            // `GetRequestedProfiles`/`GetRequestedLevel`.
            stream_options: parse_stream_options(&request.query_string),
            // `EncodingHelper.CanStreamCopyVideo` reads this for its "for LiveTV
            // with no bitrate, try copy if other conditions are met" branch — a
            // live MPEG-TS usually probes with no bitrate, so leaving it unset
            // software-transcodes every channel that could have been copied.
            live_stream_id: request.live_stream_id.clone(),
            // As sent, never the resolved source: the ffmpeg log name carries
            // it (`state.Request.MediaSourceId`), empty when none was sent.
            media_source_id: request.media_source_id.clone(),
            // Only the video HLS actions bind `alwaysBurnInSubtitleWhenTranscoding`
            // upstream; the audio HLS actions pin it false and the progressive
            // stream actions never read it.
            always_burn_in_subtitle_when_transcoding: request
                .always_burn_in_subtitle_when_transcoding
                && !is_audio
                && !progressive,
            ..BaseEncodingJobOptions::default()
        };

        // The declared supported codecs (the client's full set) drive the copy
        // decision; a `copy` request declares the source codec supported.
        let supported_video_codecs =
            supported_codecs(&video_codecs, video_stream.as_ref(), &requested_video_codec);
        let supported_audio_codecs =
            supported_codecs(&audio_codecs, audio_stream.as_ref(), &requested_audio_codec);

        // A probe state used only for the copy decision (the final state is
        // populated below with the resolved output codecs).
        let mut probe_state = EncodingJobInfo {
            display: ferrofin_mediaencoding::TranscodeDisplayNames::default(),
            base_request: base_request.clone(),
            video_stream: video_stream.clone(),
            audio_stream: audio_stream.clone(),
            subtitle_stream: subtitle_stream.clone(),
            media_source: media_source.clone(),
            output_video_codec: Some(requested_video_codec.clone()),
            output_audio_codec: Some(requested_audio_codec.clone()),
            output_video_bitrate: None,
            output_audio_bitrate: None,
            output_audio_channels: None,
            output_container: Some(state_output_container),
            output_file_path: String::new(),
            // `AttachMediaSourceInfo`: `InputContainer = mediaSource.Container`.
            input_container: media_source.container.clone(),
            is_input_video,
            subtitle_delivery_method,
            trimmed_subtitle_path: None,
            transcode_reasons: request
                .transcode_reasons
                .as_deref()
                .map_or_default(parse_transcode_reasons),
            run_time_ticks: media_source.run_time_ticks,
            transcoding_type: if progressive {
                TranscodingJobType::Progressive
            } else {
                TranscodingJobType::Hls
            },
            supported_video_codecs: supported_video_codecs.clone(),
            supported_audio_codecs: supported_audio_codecs.clone(),
            supported_subtitle_codecs,
            // Settled after step (2).
            segment_length_secs: 0,
            wait_for_path: None,
            segment_container: Some(segment_container.clone()),
            play_session_id: request.play_session_id.clone(),
            device_id: request.device_id.clone(),
        };

        // `GetStreamingState` order: the output audio channels and bitrate are
        // resolved against the REQUESTED audio codec before `TryStreamCopy`
        // (a later copy does not recompute them — they still drive the master
        // playlist's BANDWIDTH), and the video bitrate likewise before the
        // copy decision, regardless of its outcome.
        //
        // Channels: a focused port of `GetNumAudioChannelsParam` — the
        // requested channels (folding in `TranscodingMaxAudioChannels`),
        // clamped to the source, the encoder ceiling, and the HLS layout fix.
        let audio_encoder = self.encoding_helper.audio_encoder(&probe_state);
        probe_state.output_audio_channels = resolve_output_audio_channels(
            &probe_state,
            Some(&requested_audio_codec),
            &audio_encoder,
        );
        // `LosslessAudioCodecs.Contains(outputAudioCodec)` → the source's own
        // bitrate (or 0); else `GetAudioBitrateParam(request.AudioBitRate,
        // request.AudioCodec, AudioStream, OutputAudioChannels) ?? 0`.
        probe_state.output_audio_bitrate =
            Some(if is_lossless_audio_codec(&requested_audio_codec) {
                audio_stream.as_ref().and_then(|a| a.bit_rate).unwrap_or(0)
            } else {
                self.encoding_helper
                    .audio_bitrate_param(
                        request.audio_bitrate,
                        Some(&requested_audio_codec),
                        audio_stream.as_ref(),
                        probe_state.output_audio_channels,
                    )
                    .unwrap_or(0)
            });
        // `GetVideoBitrateParamValue(VideoRequest, VideoStream, OutputVideoCodec)`
        // for every video request — a remux carries it too (it is the
        // master playlist's BANDWIDTH); the arg builder only emits bitrate args
        // on a re-encode.
        probe_state.output_video_bitrate = if is_audio {
            None
        } else {
            let value = self.encoding_helper.video_bitrate_param_value(
                &probe_state.base_request,
                probe_state.video_stream.as_ref(),
                &requested_video_codec,
            );
            (value > 0).then_some(value)
        };

        // EncodingHelper.TryStreamCopy: a user's transcoding veto wins even
        // over incompatible codecs, bitrate caps, subtitles and client copy
        // vetoes. There is no administrator bypass or remux-permission HTTP gate.
        let copy_video = video_stream
            .as_ref()
            .is_some_and(|v| self.encoding_helper.can_stream_copy_video(&probe_state, v))
            || (!is_audio
                && request
                    .playback_permissions
                    .is_some_and(|p| !p.video_transcoding));
        // Resolve the effective output video codec from the copy decision.
        // `TryStreamCopy` writes it to the state before the audio decision,
        // which reads it (`preventHlsAudioCopy`).
        let output_video_codec = video_stream.as_ref().map(|_| {
            if copy_video {
                "copy".to_owned()
            } else {
                requested_video_codec.clone()
            }
        });
        probe_state
            .output_video_codec
            .clone_from(&output_video_codec);
        // The `HlsAudioSeekStrategy` veto: an HLS job re-encoding its video
        // re-encodes copyable audio too when the administrator chose
        // `TranscodeAudio`.
        let prevent_hls_audio_copy =
            ferrofin_mediaencoding::encoding_helper::helper::prevent_hls_audio_copy(
                &probe_state,
                &options,
            );
        // Upstream only invokes TryStreamCopy for a VideoRequest. Audio-only
        // requests retain their requested codec; negotiation enforces that flag.
        // It judges the audio before the HLS veto, so the reasons are known
        // either way.
        let audio_copy_check = audio_stream.as_ref().filter(|_| !is_audio).map(|a| {
            self.encoding_helper
                .can_stream_copy_audio(&probe_state, a, &supported_audio_codecs)
        });
        let copy_audio = !is_audio
            && ((!prevent_hls_audio_copy
                && audio_copy_check.is_some_and(|(copyable, _)| copyable))
                || request
                    .playback_permissions
                    .is_some_and(|p| !p.audio_transcoding));

        // Upstream's `OutputAudioCodec` is never null (it is the requested
        // codec, `"copy"` after `TryStreamCopy`), even for a source with no
        // audio stream — the master playlist's `AudioCodec` rewrite compares
        // against it. The arg builder only reads it under `audio_stream`.
        let output_audio_codec = Some(if copy_audio {
            "copy".to_owned()
        } else {
            requested_audio_codec.clone()
        });
        // jellyfin#17106: audio re-encoded although the playback decision may
        // have thought it copyable reports only the codec cause; the other
        // copy refusals follow from the chosen transcode target.
        if let Some((_, failures)) = audio_copy_check
            && !copy_audio
            && !EncodingJobInfo::is_copy_codec(output_audio_codec.as_deref())
        {
            probe_state.transcode_reasons |= failures & TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED;
        }
        let is_remuxing_video = EncodingJobInfo::is_copy_codec(output_video_codec.as_deref());
        // `StreamState.SegmentLength`, now that the output video codec is
        // known; every reader (`-hls_time`, the playlist, `MinSegments`) takes
        // this one value.
        let segment_length_secs = requested_segment_length.unwrap_or_else(|| {
            default_segment_length_secs(
                is_remuxing_video,
                request.user_agent.as_deref(),
                !progressive && probe_state.run_time_ticks.is_none(),
            )
        });
        probe_state.segment_length_secs = segment_length_secs;

        // ---- (3) POPULATE EncodingJobInfo -----------------------------------
        // The deterministic output id (StreamingHelpers hash): a re-request with
        // the same item/source/session/device/container reuses the same job.
        let output_id = output_id(request, &output_container, is_audio);
        // Different delivery modes must not share an output file.
        let output_id = if progressive {
            format!("{output_id}-stream")
        } else {
            output_id
        };
        let transcode_root = PathBuf::from(
            ferrofin_traits::system::prepare_transcode_path_off_runtime(self.paths.clone()).await?,
        );
        let playlist_path = transcode_root.join(if progressive {
            format!("{output_id}.{output_extension}")
        } else {
            format!("{output_id}.m3u8")
        });
        let wait_for_path = if progressive {
            playlist_path.clone()
        } else {
            segment_path(
                &playlist_path,
                segment_id.unwrap_or(0),
                segment_extension_without_dot(&segment_container),
            )
        };

        probe_state
            .output_audio_codec
            .clone_from(&output_audio_codec);
        // Bitrate-driven resolution bound — port of the `ResolutionNormalizer`
        // application in `StreamingHelpers.GetStreamingState`: a bitrate-capped
        // re-encode also bounds the output resolution (an 8 Mbps ask on a 4K
        // source downscales to 1080p, like Jellyfin), unless the requested
        // bitrate already exceeds the source's. Upstream's guard is
        // `!IsCopyCodec(OutputVideoCodec) && OutputVideoBitrate.HasValue`.
        if let Some(output_bitrate) = probe_state
            .output_video_bitrate
            .filter(|_| !is_remuxing_video)
        {
            let source_bitrate = probe_state.video_stream.as_ref().and_then(|v| v.bit_rate);
            let requested_not_reducing = probe_state
                .base_request
                .video_bit_rate
                .zip(source_bitrate)
                .is_some_and(|(requested, source)| requested >= source);
            let req = &mut probe_state.base_request;
            if req.max_width.is_none() && req.max_height.is_none() && requested_not_reducing {
                // Not reducing bitrate and no explicit bound: pin to the source
                // dimensions rather than downscaling. The software chain, and a
                // vendor chain that transposes, bound the frame already rotated,
                // so a 90-degree rotation pins the transposed size (as
                // `output_dimensions` reports it). Upstream pins the stored size,
                // and its `GetSwScaleFilter` then shrinks a portrait phone video
                // to fit the landscape box (1080x1920 to 606x1080): a Jellyfin
                // bug, deliberately not ported.
                if let Some(video) = probe_state.video_stream.as_ref()
                    && (video.width.is_some() || video.height.is_some())
                {
                    (req.max_width, req.max_height) = if video.rotation.unwrap_or(0).abs() == 90 {
                        (video.height, video.width)
                    } else {
                        (video.width, video.height)
                    };
                }
            } else {
                let output_codec = output_video_codec.as_deref().unwrap_or(DEFAULT_VIDEO_CODEC);
                let h264_equivalent =
                    ferrofin_mediaencoding::encoding_helper::helper::scale_bitrate(
                        output_bitrate,
                        output_codec,
                        "h264",
                    );
                let target_fps = req.max_framerate.or_else(|| {
                    probe_state
                        .video_stream
                        .as_ref()
                        .and_then(|v| v.average_frame_rate.or(v.real_frame_rate))
                });
                let resolution = ferrofin_model::dlna::ResolutionNormalizer::normalize(
                    source_bitrate,
                    output_bitrate,
                    h264_equivalent,
                    req.max_width,
                    req.max_height,
                    target_fps,
                    false,
                );
                req.max_width = resolution.max_width;
                req.max_height = resolution.max_height;
            }
        }
        probe_state.output_file_path = playlist_path.to_string_lossy().into_owned();
        probe_state.wait_for_path = Some(wait_for_path);
        let mut state = probe_state;

        // `TranscodeManager.StartFfMpeg`: "If subtitles get burned in fonts may
        // need to be extracted from the media file", from the media and from
        // an external `.mks` subtitle, before the ffmpeg this plan starts (a
        // segment or a progressive stream; a playlist build and a HEAD request
        // start none). The condition is upstream's, which reads the method and
        // the always-burn-in flag, not whether the video is copied.
        // A DVD or Blu-ray rip's attachments come from its concat input, as
        // its transcode does.
        let starts_ffmpeg = !request.is_head_request && (progressive || segment_id.is_some());
        let concat_path = self.concat_input(&state.media_source);
        if starts_ffmpeg && let Some(path) = &concat_path {
            disc::ensure_concat_config(self.encoder.as_ref(), &state.media_source, path).await?;
        }
        if starts_ffmpeg
            && (state.subtitle_delivery_method == SubtitleDeliveryMethod::Encode
                || state.base_request.always_burn_in_subtitle_when_transcoding)
            && let Some(sub) = state.subtitle_stream.as_ref()
            && let Some((extractor, _)) = &self.attachments
        {
            let input = concat_path
                .as_ref()
                .map_or_else(|| media_path.clone(), |p| p.to_string_lossy().into_owned());
            extractor
                .extract_all_attachments(&input, &state.media_source)
                .await?;
            if let Some(mks) = sub
                .path
                .as_deref()
                .filter(|path| sub.is_external && is_mks(path))
            {
                extractor
                    .extract_all_attachments(mks, &state.media_source)
                    .await?;
            }
        }

        // Resolve a burned *text* subtitle to its standalone file (extracting to
        // the subtitle cache once; the C# `GetSubtitleFilePath`). The `subtitles`
        // filter otherwise re-demuxes the entire source file to load cues on
        // every ffmpeg (re)start — tens of seconds added to every play/seek.
        // On resolution failure fall back to `si=` on the original input.
        let burned_text = if !request.is_head_request
            && should_encode_subtitle(&state)
            && let Some(sub) = state
                .subtitle_stream
                .as_ref()
                .filter(|s| s.is_text_subtitle_stream())
        {
            let path = self
                .subtitles
                .get_subtitle_file_path(sub, &media_source)
                .await
                .ok();
            // Read only for an ffmpeg that will run: a playlist build's
            // arguments are never started.
            let charset = if starts_ffmpeg {
                self.external_subtitle_charset(sub, path.as_deref(), &media_source)
                    .await
            } else {
                None
            };
            BurnedTextSubtitle {
                path,
                charset,
                fonts_dir: self.attachments.as_ref().and_then(|(_, paths)| {
                    paths.attachment_folder_path(media_source.id.as_deref().unwrap_or_default())
                }),
            }
        } else {
            BurnedTextSubtitle::default()
        };

        // ---- (4) BUILD FFMPEG ARGS (GetCommandLineArguments) ----------------
        // The VAAPI driver behind the configured render node, probed once per
        // device path. For every other accelerator this is the boot
        // capabilities untouched.
        let probed_caps = self.vaapi_prober.capabilities(&options).await;
        // A progressive stream that starts mid-file and embeds a text sidecar
        // reads a copy the server cut to the start where its ffmpeg cannot cut
        // the seeked sidecar itself (gl-1199). Only for an ffmpeg that will
        // run: a HEAD request starts none, and nor does one that finds the
        // job's output already there, which joins the job writing it
        // (`transcode_stream`).
        if starts_ffmpeg
            && progressive
            && let Some(start) = fast_seek_ticks(&state, 0)
            && bitstream::embedded_sidecar_needs_trimmed_copy(
                &state,
                start > 0,
                probed_caps.ffmpeg_version(),
            )
            && !tokio::fs::try_exists(&playlist_path).await.unwrap_or(false)
        {
            state.trimmed_subtitle_path = self
                .trimmed_sidecar_copy(&state, &playlist_path, start)
                .await;
        }
        let (arguments, ffmpeg_env) = self.build_arguments(
            &state,
            &media_path,
            segment_id,
            &segment_container,
            &playlist_path,
            &options,
            &burned_text,
            kind,
            &probed_caps,
        );

        // ---- (5) RETURN the TranscodePlan -----------------------------------
        // `StreamState.MinSegments`: the request's value, else 2 for segments
        // of ten seconds or longer, else 3.
        let min_segments = request
            .min_segments
            .unwrap_or(if segment_length_secs >= 10 { 2 } else { 3 });
        let is_dovi_removed = bitstream::is_dovi_removed(&probed_caps, &state);
        let is_hdr10_plus_removed = bitstream::is_hdr10_plus_removed(&probed_caps, &state);
        Ok(TranscodePlan {
            state,
            playlist_path,
            arguments,
            ffmpeg_env,
            media_path,
            run_time_ticks,
            segment_length_ms: segment_length_secs.saturating_mul(MS_PER_SECOND),
            is_remuxing_video,
            segment_container,
            encoding_options: options,
            min_segments,
            is_dovi_removed,
            is_hdr10_plus_removed,
        })
    }
}

/// What the `subtitles` filter burning a text subtitle reads: the file (when
/// the subtitle encoder resolved one), its character set (`:charenc=`) and
/// the folder of the fonts the media ships (`:fontsdir=`). Empty when no text
/// subtitle is burned in.
#[derive(Debug, Default)]
struct BurnedTextSubtitle {
    path: Option<String>,
    charset: Option<String>,
    fonts_dir: Option<String>,
}

/// Whether `path` names a Matroska subtitle container (`.mks`), ignoring case.
fn is_mks(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mks"))
}

impl FerrofinStreamStatePlanner {
    /// A DVD or Blu-ray rip's ffmpeg input, `{cache}/concat/{id}.concat`
    /// (`EncodingHelper.GetInputArgument`); `None` for any other source.
    fn concat_input(&self, source: &MediaSourceInfo) -> Option<PathBuf> {
        disc::is_disc_rip(source).then(|| disc::concat_file_path(&self.paths.cache_path(), source))
    }

    /// The character set an external text subtitle is read in, or `None`.
    ///
    /// `GetTextSubtitlesFilter` asks the subtitle encoder for an external
    /// subtitle with a language and passes a non-empty answer as `:charenc=`.
    /// Only the file the filter reads is asked about: `resolved` (the
    /// encoder's file) differs from the stream's own when the encoder
    /// converted or extracted it, already as UTF-8, and an `.mks` container is
    /// no text to detect on. A detection that fails (the file cannot be read)
    /// leaves the option out, and the filter then names the unreadable file.
    async fn external_subtitle_charset(
        &self,
        sub: &MediaStream,
        resolved: Option<&str>,
        media_source: &MediaSourceInfo,
    ) -> Option<String> {
        let own = sub.path.as_deref().filter(|_| sub.is_external)?;
        let language = sub.language.as_deref().filter(|l| !l.is_empty())?;
        if resolved.is_some_and(|path| path != own) || is_mks(own) {
            return None;
        }
        match self
            .subtitles
            .get_subtitle_file_character_set(sub, language, media_source)
            .await
        {
            Ok(charset) => Some(charset).filter(|c| !c.is_empty()),
            Err(error) => {
                tracing::debug!(%error, path = own, "subtitle character set not detected");
                None
            }
        }
    }

    /// The embedded text sidecar of `state` cut to `start_ticks` by the
    /// subtitle encoder, written beside the job's `output` for the job to read
    /// in the sidecar's place (gl-1199,
    /// [`bitstream::embedded_sidecar_needs_trimmed_copy`]). `None`, with the
    /// reason logged, when it cannot be made: the job then reads the sidecar
    /// seeked, with the output trim its ffmpeg has, as before.
    ///
    /// Its name is the output's stem, the start and the format, so it lives as
    /// long as the job: the job's teardown deletes every file in the transcode
    /// directory whose name holds that stem, the output and this copy alike. A
    /// request from another start on the same output names another file, so it
    /// never rewrites the copy a running ffmpeg reads. The copy is written
    /// under a temporary name and renamed into place, so an ffmpeg starting
    /// meanwhile never reads half of it.
    ///
    /// The teardown deletes by stem for a progressive job as for an HLS one,
    /// so it takes the copy too. A start refused after the plan (a transcode
    /// cap, a failed spawn) leaves the copy to the transcode directory's
    /// cleanup; a teardown of the same output racing the plan deletes it
    /// before ffmpeg opens it, and that start fails as a start on a vanished
    /// file does. The first request for an `.mks` sidecar reads it through
    /// the subtitle cache: one ffmpeg pass extracts its tracks, after one over
    /// the movie for its own subtitle tracks not cached yet, as a burned-in
    /// one does.
    async fn trimmed_sidecar_copy(
        &self,
        state: &EncodingJobInfo,
        output: &std::path::Path,
        start_ticks: i64,
    ) -> Option<PathBuf> {
        let sub = state.subtitle_stream.as_ref()?;
        let trimmed = match self
            .subtitles
            .get_trimmed_subtitles(sub, &state.media_source, start_ticks)
            .await
        {
            Ok(trimmed) => trimmed,
            Err(error) => {
                // A sidecar can be a URL, whose userinfo or query may hold a
                // credential.
                tracing::warn!(
                    %error,
                    path = %ferrofin_util::source_url::redact_url(
                        sub.path.as_deref().unwrap_or_default()
                    ),
                    play_session_id = state.play_session_id.as_deref().unwrap_or_default(),
                    "the embedded subtitle could not be cut to the stream's start; \
                     the sidecar is read as it is"
                );
                return None;
            }
        };
        let stem = output.file_stem()?.to_string_lossy();
        let copy = output.with_file_name(format!("{stem}.{start_ticks}.{}", trimmed.format));
        let partial = output.with_file_name(format!(
            "{stem}.{start_ticks}.{}.partial",
            uuid::Uuid::new_v4().simple()
        ));
        let written = async {
            tokio::fs::write(&partial, &trimmed.data).await?;
            tokio::fs::rename(&partial, &copy).await
        }
        .await;
        if let Err(error) = written {
            if let Err(cleanup) = tokio::fs::remove_file(&partial).await
                && cleanup.kind() != std::io::ErrorKind::NotFound
            {
                tracing::debug!(error = %cleanup, path = %partial.display(), "partial subtitle copy not removed");
            }
            tracing::warn!(
                %error,
                path = %copy.display(),
                play_session_id = state.play_session_id.as_deref().unwrap_or_default(),
                "the embedded subtitle cut to the stream's start could not be written; \
                 the sidecar is read as it is"
            );
            return None;
        }
        Some(copy)
    }

    /// The `subtitles` filter that burns a text subtitle in, in one of its two
    /// spellings. Port of `GetTextSubtitlesFilter`: the file, then
    /// `:charenc=` for an external one in a detected character set, the
    /// `alpha`/`sub2video` pair, and `:fontsdir=` naming the folder the media
    /// file's attachments are extracted to. Two divergences.
    ///
    /// Upstream always pre-extracts the track to its own file; Ferrofin keeps a
    /// fallback that reads it straight out of the media (`si=` selects among the
    /// embedded subtitle streams) for when no extraction is cached, which is
    /// correct but re-demuxes the source.
    ///
    /// The second, the `setpts` wrapper, is Ferrofin's and is why `offset_secs`
    /// exists.
    /// Upstream emits none for HLS because it seeks once, streams, and copies
    /// timestamps, so its frames carry absolute PTS throughout. Ferrofin spawns
    /// one ffmpeg per segment with its own `-ss` and no `-copyts`, so frames
    /// arrive at PTS ≈ 0 while the filter picks cues by absolute PTS. Shifting
    /// forward for the filter and back for the muxer keeps both right.
    ///
    /// Both spellings need it, for the same reason by two routes: the plain one
    /// runs on decoder frames that restart at zero, and the `alpha`/`sub2video`
    /// one runs on an `alphasrc` source started to match: at zero for a seeked
    /// segment without `-copyts`, and at the seek when the job copies timestamps
    /// and the decoded frames keep absolute PTS. A source in a time range the
    /// video never reaches would draw nothing.
    fn text_subtitle_filter(
        state: &EncodingJobInfo,
        sub: &MediaStream,
        media_path: &str,
        text: &BurnedTextSubtitle,
        alpha_sub2video: bool,
        offset_secs: Option<i64>,
    ) -> String {
        use std::fmt::Write as _;
        let mut chain = String::new();
        if let Some(off) = offset_secs {
            let _ = write!(chain, "setpts=PTS+{off}/TB,");
        }
        let external_path = text
            .path
            .as_deref()
            .or_else(|| sub.path.as_deref().filter(|_| sub.is_external));
        if let Some(path) = external_path {
            let _ = write!(chain, "subtitles=f='{}'", escape_subtitle_filter_path(path));
            if let Some(charset) = text.charset.as_deref() {
                let _ = write!(chain, ":charenc={charset}");
            }
        } else {
            let si = state
                .media_source
                .media_streams
                .iter()
                .filter(|s| s.stream_type == MediaStreamType::Subtitle && !s.is_external)
                .position(|s| s.index == sub.index)
                .unwrap_or(0);
            let _ = write!(
                chain,
                "subtitles=f='{}':si={si}",
                escape_subtitle_filter_path(media_path)
            );
        }
        if alpha_sub2video {
            chain.push_str(":alpha=1:sub2video=1");
        }
        if let Some(fonts) = text.fonts_dir.as_deref() {
            let _ = write!(chain, ":fontsdir='{}'", escape_subtitle_filter_path(fonts));
        }
        if let Some(off) = offset_secs {
            let _ = write!(chain, ",setpts=PTS-{off}/TB");
        }
        chain
    }

    /// The ffmpeg video encoder for `state`. Port of `GetVideoEncoder`.
    ///
    /// One dispatch decides software and hardware alike — it returns the
    /// vendor encoder when hardware encoding is enabled, the configured
    /// accelerator is supported ([`hardware_path_is_ported`]) with an
    /// encoder for the target codec, and the running ffmpeg was built with it,
    /// and the software encoder otherwise. A copy request short-circuits ahead
    /// of it, since `copy` is not an encoder at all.
    fn resolve_video_encoder(&self, state: &EncodingJobInfo, options: &EncodingOptions) -> String {
        let codec = state.output_video_codec.as_deref().unwrap_or("copy");
        if EncodingJobInfo::is_copy_codec(Some(codec)) {
            return "copy".to_owned();
        }
        hw::encoder::video_encoder(
            Some(codec),
            self.encoding_helper.capabilities(),
            options.hardware_acceleration_type,
            state.media_source.video_type,
            options.enable_hardware_encoding && hardware_path_is_ported(options),
        )
    }

    /// Builds the full ffmpeg HLS command line (`GetCommandLineArguments`).
    ///
    /// The NEW top-level orchestrator composing the ported piecewise
    /// [`EncodingHelper`] methods: the input (`-ss` seek for a mid-stream
    /// segment, `-i`, analyzeduration/probesize), the stream mapping, the video
    /// encoder with its bitrate/quality/framerate params, the thread count, the
    /// audio encoder with its bitrate/channels, an optional subtitle burn-in, and
    /// the HLS muxer.
    // A flat, linear ffmpeg arg-builder — one push per option, in ffmpeg's
    // command order. Splitting it would only scatter the sequence across helpers
    // that re-thread the same state/paths (same rationale as `plan`).
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn build_arguments(
        &self,
        state: &EncodingJobInfo,
        media_path: &str,
        segment_id: Option<i32>,
        segment_container: &str,
        playlist_path: &std::path::Path,
        options: &EncodingOptions,
        burned_text: &BurnedTextSubtitle,
        kind: PlaylistKind,
        probed_caps: &FfmpegCapabilities,
    ) -> (Vec<String>, Vec<(String, String)>) {
        let mut args: Vec<String> = Vec::new();
        let is_event_playlist = kind == PlaylistKind::Event;
        let progressive = kind == PlaylistKind::Progressive;

        // Resolve the video encoder up front (it decides input hwaccel too). An
        // accelerator with ported encoders (NVENC, VAAPI, QSV, VideoToolbox)
        // maps the target codec to its hardware encoder when hardware encoding
        // is on and the build has it; otherwise a software encoder (e.g.
        // libx264, libx265, libsvtav1) or `copy` is used.
        let video_encoder = self.resolve_video_encoder(state, options);
        let copying_video = EncodingJobInfo::is_copy_codec(Some(&video_encoder));
        // HLS segments of a copied video start at keyframes, but ffmpeg seeks
        // to the keyframe before an exact frame time. Upstream seeks half a
        // second later to land on the keyframe itself
        // (`GetFastSeekCommandLineParameter`).
        let remux_seek_offset = if !progressive && copying_video && state.video_stream.is_some() {
            HLS_REMUX_SEEK_OFFSET_TICKS
        } else {
            0
        };
        // Seek to the segment start (`GetFastSeekCommandLineParameter`): the
        // playlist time its URL carries.
        let input_seek_ticks = fast_seek_ticks(state, remux_seek_offset);
        // Everything the ported hardware matrix reads about the job.
        let caps = probed_caps;
        let requested = hw::decoder::RequestedSize {
            width: state.base_request.width,
            height: state.base_request.height,
            max_width: state.base_request.max_width,
            max_height: state.base_request.max_height,
        };
        let decode_ctx = hw::decoder::DecodeContext {
            caps,
            options,
            video_stream: state.video_stream.as_ref(),
            video_type: state.media_source.video_type,
            output_video_codec: state.output_video_codec.as_deref(),
            requested,
        };
        // Only an accelerator with a ported chain (NVENC, VAAPI, QSV,
        // VideoToolbox) may take the hardware path at all. This is a **scope
        // gate, not a capability gate**: `input_video_hwaccel_args` happily
        // produces a device graph for AMF and RKMPP too, and `hw::encoder::video_encoder`
        // happily names their encoders, but a server let through would get a
        // vendor encoder with no encoder parameters and no filter graph at all
        // — so the client's `MaxWidth` is silently ignored and it receives a
        // full-resolution encode — and a silently dropped subtitle burn-in.
        // That is worse than the software transcode it gets instead (with a
        // one-time warning). `resolve_video_encoder` applies the same gate, so
        // the encoder, the device graph and the filters fall back together; see
        // `hardware_path_is_ported`.
        let hw_ported = hardware_path_is_ported(options);
        warn_unsupported_accelerator(options, caps);
        // The configured render node, resolved against the filesystem. An
        // absent or unusable path falls through to vendor/kernel pinning
        // rather than emitting a device argument ffmpeg cannot open.
        let render_node = hw::device_init::RenderNode::resolve(options.vaapi_device.as_deref());
        let qsv_node = hw::device_init::RenderNode::resolve(options.qsv_device.as_deref());
        let hwaccel_input = if hw_ported {
            hw::input_args::input_video_hwaccel_args(
                &decode_ctx,
                &video_encoder,
                render_node,
                qsv_node,
                state.is_input_video,
            )
        } else {
            hw::input_args::InputHwaccelArgs::default()
        };
        let video_decoder = hw::decoder::hardware_video_decoder(&decode_ctx).unwrap_or_default();
        // Whether the ported vendor chain owns this job's filter graph.
        //
        // Keyed on the configured **accelerator**, which is what upstream
        // dispatches `GetVideoProcessingFilterParam` on — not on the encoder's
        // name and not on whether device arguments came out. Both of those are
        // wrong in a way that breaks real jobs:
        //
        // * Hardware *decoding* is selected for the accelerator, so it happens
        //   with a software encoder too (hardware encoding switched off, or a
        //   build with no vendor encoder). Handing those GPU frames to a
        //   software `-vf` makes ffmpeg refuse the graph outright — "Impossible
        //   to convert between the formats supported by the filter ... and
        //   auto_scale_0". The vendor chain handles that pairing itself, by
        //   downloading the frames back with `hwdownload,format=yuv420p`.
        // * A build too old for the vendor's filters produces no device
        //   arguments, but the chain still has a software fallback of its own,
        //   and that fallback is the ported one.
        let hw_filters = !copying_video && hw_ported;
        // A graphical subtitle (PGS/DVDSUB) is burned in with `overlay` on the
        // software path; on the hardware path the vendor chain composites it on
        // the GPU (`overlay_cuda`, `overlay_vaapi`, `overlay_qsv`), so the
        // decoded frames stay there.
        let burn_graphical =
            ferrofin_mediaencoding::encoding_helper::helper::burns_graphical_subtitle(state);
        // A *text* subtitle (the Encode delivery for srt/ass/…) is rendered by
        // the `subtitles` filter: into the frames on the software path, onto a
        // transparent plane the vendor chain overlays on the hardware path.
        let burn_text = burns_text_subtitle(state);
        let burn_sub = burn_graphical || burn_text;

        // Everything the filter chains read about the job, for the software
        // chain below and the vendor chains alike. The hardware graph sets its
        // subtitle where it is assembled; the software burn-in branches add
        // theirs to the main list.
        let video_stream = state.video_stream.as_ref();
        let chain_input = hw::sw_chain::ChainInput {
            caps,
            options,
            video_encoder: &video_encoder,
            video_decoder: &video_decoder,
            video_width: video_stream.and_then(|v| v.width),
            video_height: video_stream.and_then(|v| v.height),
            requested,
            three_d_format: state.media_source.video3d_format,
            rotation: video_stream.and_then(|v| v.rotation),
            color_transfer: video_stream.and_then(|v| v.color_transfer.as_deref()),
            reference_frame_rate: video_stream.and_then(MediaStream::reference_frame_rate),
            real_frame_rate: video_stream.and_then(|v| v.real_frame_rate),
            // Zero, NOT the seek position — see `text_subtitle_filter` —
            // unless the job copies timestamps.
            // Upstream can start `alphasrc` at the seek because its HLS
            // copies timestamps, so its decoded frames keep absolute PTS.
            // Ferrofin seeks per segment without `-copyts`, so decoded
            // frames restart at ~0 (verified: `-ss 3` gives pts_time 0,
            // and 3 only with `-copyts`). Starting the generated source at
            // the seek would put it in a time range the video never
            // reaches, and nothing would be drawn at all.
            start_time_ticks: input_seek_ticks
                .filter(|_| state.copies_timestamps())
                .unwrap_or(0),
            deinterlace: state.is_deinterlace_available(),
            // Computed, not assumed: the vendor chain falls back to the
            // software chain on a build without the vendor's tonemap
            // filter, and that fallback is the only tonemap an HDR source
            // gets there.
            do_sw_tonemap: hw::tonemap::is_sw_tonemap_available(caps, video_stream),
            do_hw_tonemap: hw::input_args::is_hw_tonemap_available(&decode_ctx, &video_decoder),
            // Read by the VAAPI chain only, which prefers Intel's VPP
            // tonemap and falls back to the OpenCL one.
            vulkan_tonemap_available: hw::tonemap::is_vulkan_hw_tonemap_available(
                options,
                video_stream,
            ),
            vpp_tonemap_available: hw::tonemap::is_intel_vpp_tonemap_available(
                caps,
                options,
                video_stream,
            ),
            vt_tonemap_available: hw::tonemap::is_videotoolbox_tonemap_available(
                options,
                video_stream,
            ),
            pixel_format: video_stream.and_then(|v| v.pixel_format.as_deref()),
            source_codec: video_stream.and_then(|v| v.codec.as_deref()),
            requires_dovi_reshaping: hw::tonemap::requires_dovi_reshaping(video_stream),
            is_hevc_rext: hw::decoder::is_video_stream_hevc_rext(video_stream),
            subtitle: hw::sw_chain::SubtitleOverlay::None,
        };

        // The software re-encode's video filters: `GetSwVidFilterChain`'s main
        // list, which `GetVideoProcessingFilterParam` builds for every
        // accelerator without a vendor chain here (none, and the AMF, RKMPP and
        // V4L2M2M jobs that transcode in software).
        // The burn-in branches below add the subtitle; a job the hardware
        // matrix claimed builds its whole graph there instead.
        let sw_deinterlace = !copying_video && !hw_filters && state.is_deinterlace_available();
        // `GetVideoProcessingFilterParam`'s frame-rate cap on the software
        // chain, placed by [`with_frame_rate_cap`] where each graph below is
        // assembled (a burned-in text subtitle goes between the two). Printed
        // as upstream does: its `float` widened to the `double?` that
        // `GetFramerateParam` returns.
        let sw_fps = (!copying_video && !hw_filters)
            .then(|| self.encoding_helper.framerate_param(state))
            .flatten()
            .map(|rate| format!("fps={}", f64::from(rate)));
        let sw_filters: Vec<String> = if !copying_video && !hw_filters {
            // Ferrofin's own addition: on an ffmpeg without `tonemapx`, where
            // upstream leaves an HDR source untonemapped (only `format=`), the
            // vanilla zscale/hable chain tonemaps it in tonemapx's place.
            let zscale_tonemap = !caps.supports_filter("tonemapx")
                && ferrofin_mediaencoding::encoding_helper::helper::requires_software_tonemap(
                    video_stream,
                );
            let mut chain = hw::sw_chain::sw_vid_filter_chain(&hw::sw_chain::ChainInput {
                // No device arguments on this path: the frames are decoded in
                // software, whatever decoder the accelerator would choose.
                video_decoder: "",
                do_sw_tonemap: chain_input.do_sw_tonemap || zscale_tonemap,
                ..chain_input
            });
            if zscale_tonemap {
                for filter in &mut chain.main {
                    if filter.starts_with("tonemapx=") {
                        ferrofin_mediaencoding::encoding_helper::helper::SOFTWARE_TONEMAP_FILTER
                            .clone_into(filter);
                    }
                }
            }
            // `RemoveAll(string.IsNullOrEmpty)`: the scale is empty when the
            // client asked for no size.
            chain.main.retain(|filter| !filter.is_empty());
            chain.main
        } else {
            Vec::new()
        };

        // ---- input ------------------------------------------------------------
        // A seek-restarted HLS segment's timestamps start at the input seek
        // (see `-output_ts_offset` below and `text_subtitle_filter`). A seek
        // clamped to the very start shifts nothing.
        let segment_seek_ticks = input_seek_ticks.filter(|ticks| !progressive && *ticks > 0);
        // The `-ss` value, which the external inputs take too.
        let fast_seek = input_seek_ticks.map(|ticks| {
            self.encoder
                .get_time_parameter(ticks)
                .trim_start_matches("-ss")
                .trim()
                .to_owned()
        });
        if let Some(ss) = fast_seek.as_deref() {
            push_split(&mut args, "-ss");
            push_split(&mut args, ss);
            // A copied video stream restarts at the keyframe *before* the seek
            // target, but ffmpeg's default accurate seek still trims re-encoded
            // audio forward to the exact target — the muxed audio then leads the
            // video by (target − keyframe), an audible desync on every seeked
            // copy-video stream (measured 0.7–1.6 s on real media). Start the
            // audio at the same keyframe instead; the segment already begins
            // there for video anyway. Never on a wtv input: every upstream
            // version that passed the flag kept it off wtv, "because it breaks
            // seeking" (as `copied_audio_trim_bsf` does for its trim).
            //
            // TS segments keep it, even though 10.11.8 left it off them ("the
            // timestamps issue on some clients") and v12 dropped it
            // altogether: the copied video starts at the earlier keyframe with
            // or without it, and only with it does the audio start there as
            // well. Measured on a seek to 18 s between keyframes at 15 and
            // 20 s, TS segments (PTS carry the TS muxer's 1.4 s start offset):
            // first video / audio PTS 16.40 / 16.39 s with the flag, 16.40 /
            // 19.38 s without (the audio a whole 3 s after the video).
            //
            // An audio-only job has no video to align with (its video
            // "encoder" is `copy` only because there is no video stream), so
            // its re-encoded audio keeps the accurate seek: untrimmed, it
            // starts where the demuxer landed, up to an Ogg page or a
            // Matroska cluster before the target (gl-1778).
            let wtv = state
                .input_container
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("wtv"));
            if copying_video && state.video_stream.is_some() && !progressive && !wtv {
                args.push("-noaccurate_seek".to_owned());
            }
        }
        // The device graph and the hardware decoder, straight from the ported
        // matrix — `-init_hw_device`, `-filter_hw_device`, `-hwaccel` and
        // `-hwaccel_output_format` in upstream's order. The string is
        // shell-quoted like every other ffmpeg command line (AMD's OpenCL
        // device is `device_vendor="Advanced Micro Devices"`), so it takes the
        // shared splitter, with the same one-token fallback as the input. The
        // device builders quote a configured render-node path, so the
        // fallback is only a safety net; if it ever fires, say why.
        args.extend(split_args(&hwaccel_input.args).unwrap_or_else(|error| {
            tracing::warn!(%error, "hardware device arguments do not split; passing them as one");
            vec![hwaccel_input.args.clone()]
        }));
        // `GetGraphicalSubCanvasSize`, next in `GetInputArgument`: a burned-in
        // bitmap subtitle is decoded onto the canvas it was authored for, not
        // one the size of the video.
        args.extend(
            hw::input_args::graphical_sub_canvas_size(
                state.subtitle_stream.as_ref(),
                ferrofin_mediaencoding::encoding_helper::helper::should_encode_subtitle(state),
            )
            .split_whitespace()
            .map(str::to_owned),
        );
        // `GetInputModifier`'s `GetFfmpegAnalyzeDurationArg` (the source's own
        // `AnalyzeDurationMs`, the 3 s a Live TV source carries, else the
        // configured `FFmpeg:analyzeduration`) and `GetFfmpegProbesizeArg`;
        // GetInputArgument then yields the full `-i file:"…"` fragment.
        args.extend(
            self.input_analysis
                .input_args(state.media_source.analyze_duration_ms),
        );
        // `GetUserAgentParam`, then `GetRefererParam`: the headers a remote
        // source (a tuner, a playlist channel) requires, as the probe sends
        // them. Each value is one argv element, never parsed as options.
        for (header, flag) in [("User-Agent", "-user_agent"), ("Referer", "-referer")] {
            if let Some(value) = state.media_source.required_http_headers.get(header) {
                args.push(flag.to_owned());
                args.push(value.clone());
            }
        }
        // `GetInputModifier`: timestamp sync, then pacing, then the options
        // the source drives (RTSP transport, `-fflags`, the input format,
        // stream looping).
        args.extend(
            ferrofin_mediaencoding::transcoding::segment_cleaner::input_sync_arguments(
                state,
                caps.ffmpeg_version(),
            ),
        );
        args.extend(
            ferrofin_mediaencoding::transcoding::segment_cleaner::input_rate_arguments(
                state,
                options,
                caps.ffmpeg_version(),
            ),
        );
        args.extend(
            ferrofin_mediaencoding::transcoding::segment_cleaner::input_source_arguments(
                state, options,
            ),
        );
        if let Some(concat) = self.concat_input(&state.media_source) {
            // `GetInputArgument`'s disc-rip branch: the primary playlist's
            // files through the concat demuxer, each path one argv element.
            args.extend(["-f", "concat", "-safe", "0", "-i"].map(str::to_owned));
            args.push(concat.to_string_lossy().into_owned());
        } else {
            push_split(&mut args, "-i");
            let mut input_source = state.media_source.clone();
            input_source.protocol =
                ferrofin_mediaencoding::transcoding::throttler::effective_input_protocol(state);
            let input = self.encoder.get_input_argument(media_path, &input_source);
            // `get_input_argument` shell-quotes the path (`file:"…"`, inner `\`
            // and `"` escaped) for the string-command probe path. The segment
            // transcoder spawns ffmpeg via argv (no shell), so those quotes
            // would become part of the filename and ffmpeg would fail to open it
            // (exit 254) for any path containing a space. Unquote it back into a
            // single argv token. `quote` always balances, and the fallback is
            // one token, which can never add an option.
            args.extend(split_args(&input).unwrap_or_else(|error| {
                tracing::debug!(%error, "input argument does not split; passing it as one");
                vec![input]
            }));
        }
        // The rest of `GetInputArgument`: an external subtitle the job embeds
        // or overlays, then an external audio track, as the inputs the maps
        // and the overlay pads below number 1 and 2, each on the media
        // file's clock.
        args.extend(
            ferrofin_mediaencoding::encoding_helper::helper::external_stream_input_arguments(
                state,
                fast_seek.as_deref(),
                caps.ffmpeg_version(),
                &self.input_analysis,
            ),
        );
        // `GetInputArgument`'s last rule: behind a hardware decoder, no software
        // scaler auto-inserted when the source's resolution changes. A job the
        // scope gate keeps in software decodes in software, whatever decoder
        // the accelerator would pick.
        if hw_ported && !video_decoder.is_empty() {
            args.push("-noautoscale".to_owned());
        }

        // ---- hardware video filters ------------------------------------------
        // The ported vendor chain owns the whole graph on the hardware path —
        // scaling, tonemapping, deinterlacing and the subtitle composite alike —
        // so the software blocks further down are skipped entirely for it.
        //
        // Built before the maps are emitted because the negative map depends on
        // its shape, which is upstream's order too
        // (`negativeMapArgs + args + videoProcessParam`).
        let mut hw_graph: Option<(&'static str, String)> = None;
        if hw_filters {
            let seek_offset = segment_seek_ticks.map(round_to_whole_seconds);
            let sub_stream = state.subtitle_stream.as_ref().filter(|_| burn_sub);
            let (plain, alpha_sub2video) = sub_stream.filter(|_| burn_text).map_or_default(|sub| {
                (
                    Self::text_subtitle_filter(
                        state,
                        sub,
                        media_path,
                        burned_text,
                        false,
                        seek_offset,
                    ),
                    Self::text_subtitle_filter(
                        state,
                        sub,
                        media_path,
                        burned_text,
                        true,
                        seek_offset,
                    ),
                )
            });
            let subtitle = if burn_text {
                hw::sw_chain::SubtitleOverlay::Text {
                    plain: &plain,
                    alpha_sub2video: &alpha_sub2video,
                    is_ass: sub_stream
                        .and_then(|s| s.codec.as_deref())
                        .is_some_and(|c| {
                            c.eq_ignore_ascii_case("ass") || c.eq_ignore_ascii_case("ssa")
                        }),
                }
            } else if let Some(sub) = sub_stream.filter(|_| burn_graphical) {
                hw::sw_chain::SubtitleOverlay::Graphical {
                    width: sub.width,
                    height: sub.height,
                }
            } else {
                hw::sw_chain::SubtitleOverlay::None
            };
            let chain_input = hw::sw_chain::ChainInput {
                subtitle,
                ..chain_input
            };
            let pads = stream_pads(&state.media_source, sub_stream, video_stream);
            // Upstream dispatches `GetVideoProcessingFilterParam` on the
            // accelerator, and each vendor chain falls back to the software one
            // itself when its own pipeline cannot run.
            let vendor_chain = match options.hardware_acceleration_type {
                HardwareAccelerationType::vaapi => hw::vaapi::vaapi_vid_filter_chain(&chain_input),
                HardwareAccelerationType::qsv => hw::qsv::intel_vid_filter_chain(&chain_input),
                HardwareAccelerationType::nvenc => {
                    hw::nvidia::nvidia_vid_filter_chain(&chain_input)
                }
                HardwareAccelerationType::videotoolbox => {
                    hw::apple::apple_vid_filter_chain(&chain_input)
                }
                _ => hw::sw_chain::sw_vid_filter_chain(&chain_input),
            };
            hw_graph = hw::sw_chain::video_processing_filter_args(
                vendor_chain,
                self.encoding_helper.framerate_param(state).map(f64::from),
                state.is_deinterlace_available(),
                pads,
                burn_sub,
                burn_text,
            );
        }

        // ---- map -------------------------------------------------------------
        // The negative map cancels the positively-mapped video whenever the
        // graph is a `-filter_complex`, because ffmpeg adds that graph's
        // unlabeled output to the muxer by itself. Without it the output
        // carries the raw video AND the filtered one.
        let hw_graph_flag = hw_graph.as_ref().map_or("", |(flag, _)| *flag);
        push_split(&mut args, &self.encoding_helper.map_args(state, hw_filters));
        // After the positive maps, which is where upstream puts it too: C#
        // prepends it to the *video arguments* fragment, and that fragment
        // lands after `GetMapArgs` in the command-line template, so both emit
        // `-map 0:v -map 0:a -map -0:v -codec:v:0 …`. The order is not
        // cosmetic — ffmpeg rejects a leading negative map outright ("Stream
        // map '' matches no streams"), since it can only subtract from a set
        // that already exists.
        push_split(
            &mut args,
            &ferrofin_mediaencoding::encoding_helper::helper::negative_map_args_by_filters(
                state,
                hw_graph_flag,
            ),
        );
        if let Some((flag, graph)) = hw_graph {
            args.push(flag.to_owned());
            args.push(graph);
        }

        // ---- video -----------------------------------------------------------
        push_split(&mut args, "-c:v");
        args.push(video_encoder.clone());
        if progressive && state.video_stream.is_some() && state.base_request.enable_mpegts_m2ts_mode
        {
            push_split(&mut args, "-mpegts_m2ts_mode 1");
        }
        // Port of `DynamicHlsController.GetVideoArguments` tag selection:
        // fMP4 HEVC/AV1 needs a codec tag so players can decode it.
        let output_codec = if copying_video {
            state.video_stream.as_ref().and_then(|s| s.codec.as_deref())
        } else {
            state.output_video_codec.as_deref()
        };
        let output_is_hevc = output_codec.is_some_and(is_hevc);
        let output_is_av1 = output_codec.is_some_and(|c| c.eq_ignore_ascii_case("av1"));
        if (output_is_hevc || output_is_av1)
            && ferrofin_mediaencoding::encoding_helper::helper::is_mp4_segment_container(
                segment_container,
            )
        {
            let video_is_dovi = hw::tonemap::is_dovi(state.video_stream.as_ref());
            let actual_codec = state.actual_output_video_codec();
            let client_supports_dovi = actual_codec
                .map(|c| state.requested_range_types(c))
                .is_some_and(|r| r.iter().any(|s| s.eq_ignore_ascii_case("DOVI")));
            if copying_video
                && video_is_dovi
                && client_supports_dovi
                && !bitstream::is_dovi_removed(caps, state)
            {
                push_split(&mut args, "-tag:v:0");
                if output_is_hevc {
                    args.push(dolby_vision_hevc_codec_tag(state.video_stream.as_ref()).to_owned());
                } else {
                    args.push("dav1".to_owned());
                }
                push_split(&mut args, "-strict -2");
            } else if output_is_hevc {
                push_split(&mut args, "-tag:v:0");
                args.push("hvc1".to_owned());
            }
        }
        // ---- bitstream filters -----------------------------------------------
        // Only on a stream copy: a re-encode produces a fresh bitstream that
        // needs neither the container fixup nor the metadata strip. This is what
        // lets a Dolby Vision file copy through to a client that cannot play it
        // — the alternative is re-encoding a 4K HDR source.
        //
        // The gates are upstream's, and the copy decision reads the same ones
        // (`video_bit_stream_filters_apply`). A progressive job takes `-bsf:v`
        // only into MPEG-TS, and the `NalLengthSize == "0"` gate suppresses the
        // metadata removal as well as the `mp4toannexb` conversion: a source
        // already in Annex B form gets no `-bsf:v` at all, so its Dolby Vision
        // RPU survives even when a Dolby Vision player asked for it gone. For a
        // client that did not list DOVI the copy decision transcodes such a
        // stream instead of shipping its RPU.
        if copying_video
            && bitstream::video_bit_stream_filters_apply(state)
            && let Some(bsf) = ferrofin_mediaencoding::encoding_helper::bitstream::bit_stream_args(
                caps,
                state,
                MediaStreamType::Video,
            )
        {
            push_split(&mut args, &bsf);
        }
        if !copying_video {
            // One quality path for every encoder. `video_quality_param` carries
            // the preset, the bitrate (`-b:v`/`-maxrate`/`-bufsize`) and `-r`
            // together, mirroring `GetVideoQualityParam` — pushing any of them
            // again here would hand ffmpeg the same flag twice.
            // Upstream computes these inside `GetVideoQualityParam`, ahead of
            // everything else it emits; they are split out because deciding
            // them needs the concrete capabilities.
            push_split(
                &mut args,
                &hw::quality::hardware_quality_preamble(&decode_ctx, options, &video_encoder),
            );
            // The probed capabilities, not the helper's boot ones: only the
            // probe knows whether the VAAPI driver is iHD or i965.
            push_split(
                &mut args,
                &self.encoding_helper.video_quality_param_with(
                    caps,
                    state,
                    &video_encoder,
                    options,
                    if is_event_playlist || progressive {
                        DEFAULT_EVENT_ENCODER_PRESET
                    } else {
                        DEFAULT_ENCODER_PRESET
                    },
                ),
            );
            let output_framerate = self.encoding_helper.framerate_param(state);
            // Put a keyframe at every segment boundary so the HLS muxer cuts
            // exactly on `-hls_time`. Without this, ffmpeg can only cut at the
            // encoder's natural GOP (libx264 keyint ≈250 frames ≈10 s), so the
            // first segment overruns its target length and time-to-first-segment
            // — the dominant startup latency — balloons.
            if progressive {
                // `GetProgressiveVideoArguments`' fixed five-second interval.
                push_split(&mut args, "-force_key_frames:0 expr:gte(t,n_forced*5)");
            } else {
                // The GOP counts output frames, and ffmpeg encodes an hls
                // output at a constant rate: the `-r` this job sets, else the
                // rate it guesses from the source. Divergence: upstream reads
                // `RealFrameRate` alone, which pins a GOP of two segments when
                // `-r` halves the rate; see `guessed_frame_rate` for the other.
                let frame_rate = output_framerate
                    .or_else(|| state.video_stream.as_ref().and_then(guessed_frame_rate));
                push_split(
                    &mut args,
                    &ferrofin_mediaencoding::encoding_helper::helper::hls_video_key_frame_arguments(
                        caps,
                        &video_encoder,
                        state.segment_length_secs,
                        frame_rate,
                    ),
                );
                // "Currently b-frames in libx265 breaks the FMP4-HLS playback
                // on iOS": every HLS libx265 job on an older ffmpeg, whatever
                // its segment container. An unknown version counts as older,
                // as C#'s `null < version` does.
                if video_encoder.eq_ignore_ascii_case("libx265")
                    && !caps.ffmpeg_at_least(MIN_FFMPEG_X265_BFRAME_IN_FMP4)
                {
                    push_split(&mut args, "-bf 0");
                }
            }
            // The plain software filter chain (downscale/tonemap/8-bit); the
            // burn-in branches below fold `sw_filters` into their own graphs
            // instead (two `-vf`s would override each other).
            let main = with_frame_rate_cap(sw_filters.clone(), sw_fps.as_deref(), sw_deinterlace);
            if !burn_sub && !main.is_empty() {
                args.push("-vf".to_owned());
                args.push(main.join(","));
            }
        }
        // `GetVideoArguments`' "TODO why was this not enabled for VOD?": an
        // event playlist in mpegts segments drops the global header (copy and
        // re-encode alike). Keyed on the NORMALISED container, as upstream's
        // `outputExtension.TrimStart('.')` is — an unknown container falls back
        // to mpegts there and must here too.
        if is_event_playlist && segment_extension_without_dot(segment_container) == "ts" {
            push_split(&mut args, "-flags -global_header");
        }

        // Every HLS job strips them (`GetCommandLineArguments`), the progressive
        // video one too; progressive audio keeps its tags.
        if !progressive || state.video_stream.is_some() {
            push_split(&mut args, "-map_metadata -1 -map_chapters -1");
        }
        if progressive && state.video_stream.is_some() {
            if copying_video && state.run_time_ticks.is_none() {
                push_split(&mut args, "-fflags +genpts");
            }
            if state.copies_timestamps() {
                push_split(&mut args, "-copyts -avoid_negative_ts disabled");
                if ferrofin_mediaencoding::encoding_helper::helper::starts_at_zero(
                    state,
                    caps.ffmpeg_version(),
                ) {
                    push_split(&mut args, "-start_at_zero");
                }
            }
        }
        // ---- threads ---------------------------------------------------------
        let threads = self.encoding_helper.number_of_threads(Some(state), options);
        push_split(&mut args, "-threads");
        args.push(threads.to_string());

        // ---- audio -----------------------------------------------------------
        if state.audio_stream.is_some() {
            let audio_encoder = self.encoding_helper.audio_encoder(state);
            push_split(&mut args, "-c:a");
            args.push(audio_encoder.clone());
            let source_container = state.input_container.as_deref().unwrap_or_default();
            // Without upstream's `-copyts` (see `-output_ts_offset` below), a
            // seeked segment's packets count from the input seek, and so must
            // the copied-audio trim.
            if let Some(bsf) =
                ferrofin_mediaencoding::encoding_helper::bitstream::audio_bit_stream_arguments(
                    state,
                    segment_container,
                    source_container,
                    segment_seek_ticks.unwrap_or(0),
                    caps.ffmpeg_version(),
                )
            {
                push_split(&mut args, &bsf);
            }
            if !EncodingJobInfo::is_copy_codec(Some(&audio_encoder)) {
                // `-ab state.OutputAudioBitrate` as planned, skipped for a
                // lossless encoder. Recomputing it from the encoder name
                // (`libmp3lame`, not `mp3`) dropped the client's bitrate cap.
                if let Some(bitrate) = state
                    .output_audio_bitrate
                    .filter(|_| !is_lossless_audio_codec(&audio_encoder))
                {
                    // `EnableAudioVbr && state.EnableAudioVbrEncoding`: the VBR
                    // quality `GetAudioVbrModeParam` picks for the encoder,
                    // else `-ab`.
                    let vbr = (options.enable_audio_vbr
                        && state.base_request.enable_audio_vbr_encoding)
                        .then(|| {
                            ferrofin_mediaencoding::encoding_helper::helper::audio_vbr_mode_param(
                                &audio_encoder,
                                bitrate,
                                state.output_audio_channels.unwrap_or(2),
                            )
                        })
                        .flatten();
                    if let Some(vbr) = vbr {
                        push_split(&mut args, &vbr);
                    } else {
                        push_split(&mut args, "-b:a");
                        args.push(bitrate.to_string());
                    }
                }
                // Suppress `-ac` when the downmix algorithm filter is active:
                // the `pan=stereo|…` filter already sets the output to stereo,
                // and an explicit `-ac 2` would conflict. Port of the
                // `useDownMixAlgorithm` guard in `GetDynamicHlsAudioArgs`.
                if let Some(channels) = state.output_audio_channels
                    && !ferrofin_mediaencoding::encoding_helper::downmix::uses_downmix_algorithm(
                        state, options,
                    )
                {
                    push_split(&mut args, "-ac");
                    args.push(channels.to_string());
                }
                // `DynamicHlsController.GetAudioArguments`: the output sample
                // rate, else (video output only) 48 kHz for ac-4, whose odd
                // native rates most encoders refuse. An opus encode snaps the
                // rate to one libopus accepts, as upstream's progressive path
                // does (`GetProgressiveAudioFullCommandLine`); upstream's HLS
                // arm passes it unsnapped and libopus then fails to start
                // ("sample rate … is not supported"), which is not ported.
                if let Some(rate) = state.output_audio_sample_rate() {
                    let rate = if audio_encoder.contains("opus") {
                        opus_sample_rate(rate)
                    } else {
                        rate
                    };
                    push_split(&mut args, "-ar");
                    args.push(rate.to_string());
                } else if state.is_input_video
                    && state
                        .audio_stream
                        .as_ref()
                        .and_then(|a| a.codec_tag.as_deref())
                        == Some("ac-4")
                {
                    push_split(&mut args, "-ar");
                    args.push("48000".to_owned());
                }
                // Downmix filters (GetAudioFilterParam): algorithm pan=
                // filter (if configured) + volume boost for >stereo → stereo.
                if let Some(af) =
                    ferrofin_mediaencoding::encoding_helper::helper::audio_filter_param(
                        state, options,
                    )
                {
                    push_split(&mut args, "-af");
                    args.push(af);
                }
            }
        }

        // ---- text subtitle burn-in -------------------------------------------
        // Render the text subtitle onto the video with the `subtitles` filter
        // (libass), preferring the small extracted/external subtitle file (the
        // cached `GetSubtitleFilePath` result — the filter loads it instantly).
        // The fallback reads the track straight from the media file (`si=`
        // selects among its embedded subtitle streams), which re-demuxes the
        // whole source to find cues — correct, but slow on every start.
        if burn_text
            && !copying_video
            && !hw_filters
            && let Some(sub) = state.subtitle_stream.as_ref()
        {
            // Downscale/tonemap ahead of the subtitle render, so the text is
            // drawn at output resolution in SDR.
            let mut chain = sw_filters.clone();
            let offset_secs = segment_seek_ticks.map(round_to_whole_seconds);
            chain.push(Self::text_subtitle_filter(
                state,
                sub,
                media_path,
                burned_text,
                false,
                offset_secs,
            ));
            args.push("-vf".to_owned());
            args.push(with_frame_rate_cap(chain, sw_fps.as_deref(), sw_deinterlace).join(","));
        }

        // ---- graphical subtitle burn-in --------------------------------------
        // `GetSwVidFilterChain`'s graphical branch, assembled as
        // `GetVideoProcessingFilterParam` does: the subtitle is first fitted to
        // the output frame (`GetGraphicalSubPreProcessFilters`), so a bitmap
        // authored for one canvas lands where it should on another (a 1080p
        // PGS on a 720p or a 2160p encode), then overlaid on the base video,
        // which is downscaled and tonemapped first. The graph ends in the
        // labelled `[v]` that `map_args` maps in place of the raw video.
        if burn_graphical
            && !hw_filters
            && let Some(sub) = state.subtitle_stream.as_ref()
        {
            let video = state.video_stream.as_ref();
            let pads = stream_pads(&state.media_source, Some(sub), video);
            // The scaler sees the transpose of a frame rotated by 90 degrees.
            let (width, height) = (video.and_then(|v| v.width), video.and_then(|v| v.height));
            let (width, height) = if video.and_then(|v| v.rotation).unwrap_or(0).abs() == 90 {
                (height, width)
            } else {
                (width, height)
            };
            let fit = hw::filters::graphical_sub_preprocess_filters(
                width, height, sub.width, sub.height, requested,
            );
            let chain = hw::sw_chain::FilterChain {
                // No hardware format conversion here: this block runs only when
                // the matrix did not claim the job, so the frames are in system
                // memory and the software chain above has already set the
                // format. The frame-rate cap is already in place.
                main: with_frame_rate_cap(sw_filters, sw_fps.as_deref(), sw_deinterlace),
                // With no output size to fit to (a video stream without
                // dimensions), `null` keeps the subtitle as authored.
                sub: vec![if fit.is_empty() {
                    "null".to_owned()
                } else {
                    fit
                }],
                overlay: vec!["overlay=eof_action=pass:repeatlast=0".to_owned()],
            };
            // Always a graph: the sub and overlay lists are never empty here.
            if let Some((flag, graph)) = hw::sw_chain::video_processing_filter_args(
                chain,
                None,
                sw_deinterlace,
                pads,
                true,
                false,
            ) {
                args.push(flag.to_owned());
                args.push(format!("{graph}[v]"));
            }
        }

        if progressive {
            // The native progressive muxer writes one growing file. MP4 needs
            // its initial movie header before the complete file is available.
            let container = state.output_container.as_deref().unwrap_or_default();
            if state.video_stream.is_none() {
                push_split(&mut args, "-vn -id3v2_version 3 -write_id3v1 1");
                let encoder = self.encoding_helper.audio_encoder(state);
                if container.eq_ignore_ascii_case("pcm")
                    && let Some(raw) = encoder.strip_prefix("pcm_")
                {
                    push_split(&mut args, "-f");
                    args.push(raw.to_owned());
                }
                if ["mp4", "m4a", "m4b", "mov"]
                    .iter()
                    .any(|candidate| container.eq_ignore_ascii_case(candidate))
                {
                    push_split(&mut args, "-movflags empty_moov+delay_moov");
                }
            } else {
                // `GetProgressiveVideoFullCommandLine`: the subtitle embed
                // arguments follow the audio's, ahead of the output format.
                push_split(
                    &mut args,
                    &ferrofin_mediaencoding::encoding_helper::helper::subtitle_embed_arguments(
                        state,
                    ),
                );
                // An embedded sidecar seeked with the movie can bring a cue
                // from before the start, which would start every stream late.
                if let Some(trim) =
                    ferrofin_mediaencoding::encoding_helper::bitstream::embedded_sidecar_trim_arguments(
                        state,
                        input_seek_ticks.unwrap_or(0),
                        caps.ffmpeg_version(),
                    )
                {
                    push_split(&mut args, &trim);
                }
                // Upstream fragments only an `.mp4`, so its `.mov` (what a
                // stream of an MP4 file is when the request names no container
                // and no codec) ends with its index and cannot be played while
                // it is written.
                if let Some(format) = playlist_path
                    .extension()
                    .and_then(std::ffi::OsStr::to_str)
                    .filter(|extension| ["mp4", "mov"].contains(extension))
                    && state.base_request.context
                        == ferrofin_model::dlna::EncodingContext::Streaming
                {
                    push_split(
                        &mut args,
                        &format!("-f {format} -movflags frag_keyframe+empty_moov+delay_moov"),
                    );
                }
            }
            push_split(&mut args, "-y");
            args.push(playlist_path.to_string_lossy().into_owned());
            return (args, hwaccel_input.env);
        }
        // ---- HLS muxer -------------------------------------------------------
        let dir = playlist_path
            .parent()
            .map_or_else(String::new, |p| p.to_string_lossy().into_owned());
        let stem = playlist_path
            .file_stem()
            .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
        let ext = segment_extension_without_dot(segment_container);
        // `GetCommandLineArguments`' `-avoid_negative_ts disabled`, kept
        // without its `-copyts` (see `-output_ts_offset` below). A job from the
        // start begins below zero (B-frame reorder delay, AAC priming), and
        // the muxer would shift every stream of it later by that much, while
        // a seek job, already past zero, is not shifted: their fMP4 segments
        // then disagree by up to a few frames (gl-1244). TS segments still
        // do, as upstream's do: ffmpeg's per-segment mpegts muxer shifts them.
        push_split(&mut args, "-avoid_negative_ts disabled");
        // DynamicHlsController floors the output muxing queue at 128. This
        // applies to both copied and encoded streams, including audio-only HLS.
        push_split(&mut args, "-max_muxing_queue_size");
        args.push(options.max_muxing_queue_size.max(128).to_string());
        push_split(&mut args, "-f hls -max_delay 5000000");
        push_split(&mut args, "-hls_time");
        args.push(state.segment_length_secs.to_string());
        push_split(&mut args, "-hls_playlist_type");
        args.push(if is_event_playlist { "event" } else { "vod" }.to_owned());
        // Write each segment to a `.tmp` and rename it into place only once fully
        // written, so a segment file appears **atomically complete**. This lets the
        // serve path wait for just segment N (not N+1) to prove completeness — it
        // roughly halves time-to-first-segment on start and on every seek, which is
        // the dominant scrub latency.
        push_split(&mut args, "-hls_flags");
        args.push("temp_file".to_owned());
        push_split(&mut args, "-hls_segment_type");
        args.push(hls_segment_type(segment_container).to_owned());
        // fMP4 (mp4) HLS writes a separate init segment carrying the codec config
        // (`#EXT-X-MAP` in the playlist). ffmpeg resolves this name relative to
        // the .m3u8 output dir, so a bare `{stem}-1.mp4` lands beside the media
        // segments where the init-segment route serves it. Port of
        // `DynamicHlsController`'s `-hls_fmp4_init_filename`.
        if ferrofin_mediaencoding::encoding_helper::helper::is_mp4_segment_container(
            segment_container,
        ) {
            push_split(&mut args, "-hls_fmp4_init_filename");
            args.push(format!("{stem}-1.{ext}"));
            // fMP4 with video (`DynamicHlsController.cs:1610-1617`, PR 17501):
            // `frag_discont` writes each track's real start DTS, the audio
            // priming delay included, into the fragments' `tfdt`; `skip_sidx`
            // stops movenc rewriting an open-GOP boundary packet's PTS for a
            // SIDX that HLS never reads. An audio request has no video stream
            // here, which is upstream's `VideoStream is not null &&
            // IsOutputVideo`.
            if state.video_stream.is_some() {
                push_split(
                    &mut args,
                    if caps.ffmpeg_at_least(MIN_FFMPEG_HLS_SEGMENT_OPTIONS) {
                        "-hls_segment_options"
                    } else {
                        "-hls_ts_options"
                    },
                );
                args.push("movflags=+frag_discont+skip_sidx".to_owned());
            }
        }
        // Number the output segments from the requested index (GetStartNumber).
        // A seek asks for segment N: we seek the input (`-ss`) to N and restart
        // ffmpeg, so its HLS muxer must write `stem{N}.ts` onward — without this
        // the restarted job re-numbers from 0, clobbering the original job's
        // `stem0.ts…` and never producing the segment the client is waiting for,
        // so scrubbing hangs/corrupts the stream.
        if let Some(id) = segment_id {
            push_split(&mut args, "-start_number");
            args.push(id.to_string());
        }
        // An event playlist is served as ffmpeg wrote it, so its segment URIs
        // must already point at the `hls/{playlistId}/{segment}` route
        // (`GetCommandLineArguments`' `-hls_base_url "hls/{0}/"`).
        if is_event_playlist {
            push_split(&mut args, "-hls_base_url");
            args.push(format!("hls/{stem}/"));
        }
        // Align a seek-restarted transcode's timestamps to this segment's place
        // in the playlist. The `-ss` input seek makes ffmpeg subtract the seek
        // time from the output PTS, so segment N would carry PTS ~0 instead of
        // its playlist time — the player then sees a discontinuity across the
        // seek boundary and stalls. Shift the output timestamps forward by that
        // same seek time (a remux's half second and the end-of-file clamp
        // included), so they keep the source's timeline and hls.js can splice
        // the segment in. (Not `-copyts`, which preserves the source's
        // arbitrary start offset and desyncs the muxer's segment numbering.)
        if let Some(ticks) = segment_seek_ticks {
            push_split(&mut args, "-output_ts_offset");
            args.push(seconds_from_ticks(ticks));
        }
        push_split(&mut args, "-hls_segment_filename");
        args.push(format!("{dir}/{stem}%d.{ext}"));
        push_split(&mut args, "-hls_list_size");
        args.push("0".to_owned());
        args.push(playlist_path.to_string_lossy().into_owned());

        (args, hwaccel_input.env)
    }
}

/// The per-encoder transcode channel ceiling. Port of Jellyfin's
/// `_audioTranscodeChannelLookup`: lossy stereo-only encoders cap at 2, the
/// surround codecs cap at 6 (5.1), and anything unlisted defaults to 8 to avoid
/// asking ffmpeg for more channels than the encoder can emit. `libfdk_aac` at 6
/// is why a 7.1 source lands at 5.1 rather than a raw `-ac 8`.
fn audio_transcode_channel_limit(encoder: &str) -> i32 {
    match encoder.to_ascii_lowercase().as_str() {
        "libmp3lame" => 2,
        "libfdk_aac" | "ac3" | "eac3" | "dca" | "mlp" | "truehd" => 6,
        _ => 8,
    }
}

/// The output audio channel count for `-ac`, a port of
/// `EncodingHelper.GetAudioChannels`.
///
/// Resolves the client-requested channels (`GetRequestedAudioChannels`, which
/// already prefers an explicit request over `TranscodingMaxAudioChannels`) and
/// clamps them to the source stream's channel count. When the audio is being
/// re-encoded it clamps again, to the encoder's ceiling
/// ([`audio_transcode_channel_limit`]) and to `TranscodingMaxAudioChannels`,
/// then moves a 3/5/7-channel HLS layout to one HLS carries. Returns `None`
/// when no cap applies, leaving the source channels untouched.
fn resolve_output_audio_channels(
    state: &EncodingJobInfo,
    output_audio_codec: Option<&str>,
    audio_encoder: &str,
) -> Option<i32> {
    let codec = output_audio_codec.unwrap_or_default();
    let mut result = state.requested_audio_channels(codec);
    if let Some(input) = state
        .audio_stream
        .as_ref()
        .and_then(|s| s.channels)
        .filter(|&c| c > 0)
    {
        result = Some(result.map_or(input, |r| r.min(input)));
    }
    if !EncodingJobInfo::is_copy_codec(Some(codec)) {
        // Encoder ceiling (e.g. libfdk_aac → 6), then the client's explicit
        // `TranscodingMaxAudioChannels` cap. Port of `GetNumAudioChannelsParam`.
        let encoder_limit = audio_transcode_channel_limit(audio_encoder);
        result = Some(result.map_or(encoder_limit, |r| r.min(encoder_limit)));
        if let Some(cap) = state.base_request.transcoding_max_audio_channels
            && cap < result.unwrap_or(i32::MAX)
        {
            result = Some(cap);
        }

        // HLS only carries 1/2/6(5.1)/8(7.1)ch layouts: ffmpeg can synthesize the
        // LFE for 5→5.1 and 7→7.1; other odd layouts downmix to stereo (Apple HLS
        // authoring spec). Progressive delivery is exempt.
        if state.transcoding_type != TranscodingJobType::Progressive
            && let Some(ch) = result
            && ((ch > 2 && ch < 6) || ch == 7)
        {
            result = Some(match ch {
                5 => 6,
                7 => 8,
                _ => 2,
            });
        }
    }
    result
}

/// Whether the transcode burns a **text** subtitle (srt/ass/…) into the video
/// via the `subtitles` filter. The graphical (PGS/DVDSUB) counterpart is
/// [`burns_graphical_subtitle`](ferrofin_mediaencoding::encoding_helper::helper::burns_graphical_subtitle);
/// text subs are normally delivered externally, so this only fires when the
/// client asks for Encode or sets `alwaysBurnInSubtitleWhenTranscoding`
/// (`ShouldEncodeSubtitle`).
fn burns_text_subtitle(state: &EncodingJobInfo) -> bool {
    should_encode_subtitle(state)
        && state.video_stream.is_some()
        && state
            .subtitle_stream
            .as_ref()
            .is_some_and(MediaStream::is_text_subtitle_stream)
}

/// Escapes a path for use inside a `subtitles=f='…'` filter option. Port of
/// `MediaEncoder.EscapeSubtitleFilterPath`: the filtergraph parser and the
/// filter's own option parser each unescape once, so quotes are double-escaped.
fn escape_subtitle_filter_path(path: &str) -> String {
    path.replace('\\', "/")
        .replace(':', "\\:")
        .replace('\'', "'\\\\\\''")
}

/// The libopus sample rate for a requested `rate` — the snapping upstream's
/// `GetProgressiveAudioFullCommandLine` applies (opus encodes only these).
fn opus_sample_rate(rate: i32) -> i32 {
    match rate {
        ..=8_000 => 8_000,
        8_001..=12_000 => 12_000,
        12_001..=16_000 => 16_000,
        16_001..=24_000 => 24_000,
        _ => 48_000,
    }
}

/// Where the input seek lands, in ticks, or `None` when the job starts at the
/// beginning. Port of `GetFastSeekCommandLineParameter`'s arithmetic.
///
/// The requested start (`start_time_ticks`: a segment's playlist time, or a
/// progressive stream's offset) plus `remux_offset` (an HLS remux's half
/// second), clamped to `[0, runtime − 5 s]` whenever the runtime is known,
/// for every job type: "seeking beyond EOF makes no sense in transcoding".
/// The 5 s is upstream's fixed `50000000L`. The request keeps the unclamped
/// value, which is what the job logs report.
fn fast_seek_ticks(state: &EncodingJobInfo, remux_offset: i64) -> Option<i64> {
    let time = state
        .base_request
        .start_time_ticks
        .filter(|ticks| *ticks > 0)?;
    let seek = time.saturating_add(remux_offset);
    Some(match state.run_time_ticks.filter(|runtime| *runtime > 0) {
        Some(runtime) => seek.clamp(0, runtime.saturating_sub(5 * TICKS_PER_SECOND).max(0)),
        None => seek,
    })
}

/// Positive `ticks` in whole seconds, rounded half to even as upstream's
/// subtitle filters round `TimeSpan.TotalSeconds` (`Math.Round`).
fn round_to_whole_seconds(ticks: i64) -> i64 {
    let (whole, rest) = (ticks / TICKS_PER_SECOND, ticks % TICKS_PER_SECOND);
    match (2 * rest).cmp(&TICKS_PER_SECOND) {
        std::cmp::Ordering::Less => whole,
        std::cmp::Ordering::Greater => whole + 1,
        std::cmp::Ordering::Equal => whole + (whole & 1),
    }
}

/// Positive `ticks` as ffmpeg seconds: `6` for a whole second, `7.12` otherwise.
fn seconds_from_ticks(ticks: i64) -> String {
    let (whole, fraction) = (ticks / TICKS_PER_SECOND, ticks % TICKS_PER_SECOND);
    if fraction == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{fraction:07}")
            .trim_end_matches('0')
            .to_owned()
    }
}

/// Pushes each whitespace-separated token of `fragment` as its own arg.
///
/// The [`EncodingHelper`] methods return space-joined fragments (e.g.
/// `-map 0:0 -map 0:1`); ffmpeg is spawned with an argv, so each token must be a
/// distinct element. Empty fragments contribute nothing.
fn push_split(args: &mut Vec<String>, fragment: &str) {
    args.extend(fragment.split_whitespace().map(str::to_owned));
}

/// The deterministic output id for `request`: a hash over the fields that
/// identify one transcode job — item, source, session, device, live stream,
/// and the output shape (codecs, playback permissions, stream-copy vetoes,
/// bitrates, tracks, subtitles, container, audio/video). A
/// re-request with the same tuple reuses the same `.m3u8`/segment files.
///
/// Diverges from upstream on purpose (owner decision 2026-11-04, gl-860):
/// `StreamingHelpers.GetOutputFilePath` names the job
/// `MD5("{MediaPath}-{UserAgent}-{DeviceId}-{PlaySessionId}")`, so a
/// same-session request of another shape reuses the old job's segments. No
/// client depends on the name; keep the shape in the key.
/// The frozen hasher behind [`output_id`] (`DT-15`): FNV-1a 64 over the hashed
/// fields, with fixed little-endian numeric encodings. It replaces the
/// unspecified `DefaultHasher` so two binaries in a rolling update agree on an
/// output id; changing it requires bumping
/// [`OUTPUT_HASH_VERSION`](ferrofin_traits::media_encoding::OUTPUT_HASH_VERSION)
/// and re-pinning the golden values.
struct StableOutputHasher(u64);

impl StableOutputHasher {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    fn new() -> Self {
        Self(Self::OFFSET)
    }

    fn mix(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }
}

impl std::hash::Hasher for StableOutputHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.mix(bytes);
    }

    fn write_u8(&mut self, value: u8) {
        self.mix(&value.to_le_bytes());
    }

    fn write_u16(&mut self, value: u16) {
        self.mix(&value.to_le_bytes());
    }

    fn write_u32(&mut self, value: u32) {
        self.mix(&value.to_le_bytes());
    }

    fn write_u64(&mut self, value: u64) {
        self.mix(&value.to_le_bytes());
    }

    fn write_u128(&mut self, value: u128) {
        self.mix(&value.to_le_bytes());
    }

    fn write_usize(&mut self, value: usize) {
        self.mix(&(value as u64).to_le_bytes());
    }

    fn write_i8(&mut self, value: i8) {
        self.mix(&value.to_le_bytes());
    }

    fn write_i16(&mut self, value: i16) {
        self.mix(&value.to_le_bytes());
    }

    fn write_i32(&mut self, value: i32) {
        self.mix(&value.to_le_bytes());
    }

    fn write_i64(&mut self, value: i64) {
        self.mix(&value.to_le_bytes());
    }

    fn write_i128(&mut self, value: i128) {
        self.mix(&value.to_le_bytes());
    }

    fn write_isize(&mut self, value: isize) {
        self.mix(&(value as i64).to_le_bytes());
    }
}

fn output_id(request: &HlsStreamRequest, segment_container: &str, is_audio: bool) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = StableOutputHasher::new();
    request.item_id.hash(&mut hasher);
    request.media_source_id.hash(&mut hasher);
    request.play_session_id.hash(&mut hasher);
    request.device_id.hash(&mut hasher);
    // Upstream keys the output path on `state.MediaPath`, which for a live
    // stream is the per-open buffer file and so differs on every tune. Without
    // this, re-tuning a channel on the same play-session/device tuple collides
    // with the previous tune and replays its segments.
    request.live_stream_id.hash(&mut hasher);
    request.audio_codec.hash(&mut hasher);
    request.video_codec.hash(&mut hasher);
    // Saved policy can change the effective codecs on an otherwise identical
    // URL. Do not serve a previous encoder job after a permission change.
    request.playback_permissions.hash(&mut hasher);
    // ForceRemoteSourceTranscoding changes these negotiated vetoes. A new
    // encoding request must not reuse a copied stream with the same session.
    request.allow_video_stream_copy.hash(&mut hasher);
    request.allow_audio_stream_copy.hash(&mut hasher);
    request.enable_auto_stream_copy.hash(&mut hasher);
    request.require_avc.hash(&mut hasher);
    request.require_non_anamorphic.hash(&mut hasher);
    request.copy_timestamps.hash(&mut hasher);
    request.enable_mpegts_m2ts_mode.hash(&mut hasher);
    // A newly negotiated internet bitrate limit changes the encoded output,
    // even when a client retains its playback session and codec selection.
    request.video_bitrate.hash(&mut hasher);
    request.audio_bitrate.hash(&mut hasher);
    // A burned-in subtitle changes the video, so it must key the cache — else a
    // subtitled and non-subtitled transcode of the same item would collide. The
    // method keys it too: the same index with `SubtitleMethod=Encode` vs `Embed`
    // produces different video.
    requested_subtitle_index(request).hash(&mut hasher);
    requested_subtitle_method(request).hash(&mut hasher);
    request
        .always_burn_in_subtitle_when_transcoding
        .hash(&mut hasher);
    // The chosen tracks and the output rate shape the output as well: a
    // re-request on the same session naming another audio track must not
    // replay the previous track's segments.
    request.audio_stream_index.hash(&mut hasher);
    request.video_stream_index.hash(&mut hasher);
    request.audio_sample_rate.hash(&mut hasher);
    segment_container.hash(&mut hasher);
    is_audio.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The request's `SegmentContainer` without surrounding whitespace, `ts` when
/// absent or blank. Every later use (the arguments, the output id, the
/// playlist, the files waited for) reads this one value.
fn requested_segment_container(request: &HlsStreamRequest) -> String {
    request
        .segment_container
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map_or_else(|| DEFAULT_SEGMENT_CONTAINER.to_owned(), str::to_owned)
}

/// The on-disk path of segment `index` for `playlist` (`GetSegmentPath`).
fn segment_path(playlist: &std::path::Path, index: i32, extension: &str) -> PathBuf {
    let folder = playlist.parent().map_or_else(PathBuf::new, PathBuf::from);
    let stem = playlist
        .file_stem()
        .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    folder.join(format!("{stem}{index}.{extension}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use ferrofin_mediaencoding::encoding_helper::downmix;
    use ferrofin_model::configuration::HlsAudioSeekStrategy;
    use ferrofin_model::entities::DownMixStereoAlgorithms;
    use ferrofin_model::entities_media::MediaAttachment;
    use rstest::rstest;
    use std::collections::HashMap;
    use uuid::Uuid;

    #[rstest]
    #[case(Some(8), "hvc1")]
    #[case(Some(5), "dvh1")]
    #[case(Some(7), "dvh1")]
    #[case(None, "dvh1")]
    fn dolby_vision_hevc_codec_tag_selects_tag_for_profile(
        #[case] profile: Option<i32>,
        #[case] expected: &str,
    ) {
        let stream = MediaStream {
            dv_profile: profile,
            ..MediaStream::default()
        };
        assert_eq!(dolby_vision_hevc_codec_tag(Some(&stream)), expected);
    }

    #[test]
    fn raw_query_params_match_keys_ignoring_case() {
        // The transcode URL reaches the planner as sent (the server no longer
        // folds query keys), and ASP.NET's `IQueryCollection` ignores case.
        for query in [
            "?SubtitleStreamIndex=3&SubtitleMethod=Encode",
            "?subtitleStreamIndex=3&subtitleMethod=Encode",
            "?SUBTITLESTREAMINDEX=3&subtitlemethod=Encode",
        ] {
            assert_eq!(
                query_param_i32(query, "SubtitleStreamIndex"),
                Some(3),
                "{query}"
            );
            assert_eq!(
                query_param(query, "SubtitleMethod"),
                Some("Encode"),
                "{query}"
            );
        }
    }

    /// A fake [`MediaSourceManager`] returning a fixed source list, plus the
    /// open live streams `get_live_stream` can hand back.
    #[derive(Default)]
    struct FakeMediaSources {
        sources: Vec<MediaSourceInfo>,
        live_streams: HashMap<String, MediaSourceInfo>,
    }

    #[async_trait]
    impl MediaSourceManager for FakeMediaSources {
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
            Ok(Vec::new())
        }
        async fn get_playback_media_sources(
            &self,
            _item_id: Uuid,
            _user_id: Uuid,
            _allow_media_probe: bool,
            _enable_path_substitution: bool,
        ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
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
            request: &LiveStreamRequest,
        ) -> Result<MediaSourceInfo, ServiceError> {
            // The open token is the id of the stream it opens.
            let id = request.open_token.as_deref().unwrap_or_default();
            self.get_live_stream(id).await
        }
        async fn get_live_stream(&self, id: &str) -> Result<MediaSourceInfo, ServiceError> {
            // The real manager 404s a closed/unknown id rather than falling
            // back to the item's static sources.
            self.live_streams
                .get(id)
                .cloned()
                .ok_or_else(|| ServiceError::not_found("live stream is not open"))
        }
        async fn close_live_stream(&self, id: &str) -> Result<(), ServiceError> {
            CLOSED_LIVE_STREAMS.with(|closed| closed.borrow_mut().push(id.to_owned()));
            Ok(())
        }
    }

    // The ffmpeg path the planner hands its VAAPI prober. Tests that need a
    // specific probe result point this at a stub script; everything else
    // leaves it as `ffmpeg`, which fails to open any render node and so leaves
    // every VAAPI flag clear.
    thread_local! {
        static FAKE_FFMPEG: std::cell::RefCell<String> =
            const { std::cell::RefCell::new(String::new()) };
    }

    // The ids `FakeMediaSources` was asked to close, by this test.
    thread_local! {
        static CLOSED_LIVE_STREAMS: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// A fake [`MediaEncoder`]: only the arg-building methods are exercised.
    struct FakeEncoder;

    #[async_trait]
    impl MediaEncoder for FakeEncoder {
        fn encoder_path(&self) -> String {
            FAKE_FFMPEG.with(|p| {
                let p = p.borrow();
                if p.is_empty() {
                    "ffmpeg".to_owned()
                } else {
                    p.clone()
                }
            })
        }
        fn probe_path(&self) -> String {
            "ffprobe".to_owned()
        }
        async fn set_ffmpeg_path(&self) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn get_media_info(
            &self,
            _request: &ferrofin_traits::media_encoding::MediaInfoRequest,
        ) -> Result<MediaSourceInfo, ServiceError> {
            // A minute per file, for a disc rip's concat durations.
            Ok(MediaSourceInfo {
                run_time_ticks: Some(60 * TICKS_PER_SECOND),
                ..MediaSourceInfo::default()
            })
        }
        async fn extract_audio_image(
            &self,
            _path: &str,
            _image_stream_index: Option<i32>,
        ) -> Result<String, ServiceError> {
            Ok(String::new())
        }
        async fn extract_video_image(
            &self,
            _input_file: &str,
            _container: &str,
            _media_source: &MediaSourceInfo,
            _video_stream: &MediaStream,
            _threed_format: Option<ferrofin_model::entities::Video3DFormat>,
            _offset_ticks: Option<i64>,
        ) -> Result<String, ServiceError> {
            Ok(String::new())
        }
        fn get_input_argument(&self, input_file: &str, _media_source: &MediaSourceInfo) -> String {
            // The real encoder's quoting, so the planner's unquoting is tested
            // against it.
            ferrofin_mediaencoding::encoder::get_input_argument(
                "file",
                input_file,
                ferrofin_model::media_info::MediaProtocol::File,
            )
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

    fn video_stream(codec: &str) -> MediaStream {
        MediaStream {
            codec: Some(codec.to_owned()),
            index: 0,
            stream_type: MediaStreamType::Video,
            is_default: true,
            ..MediaStream::default()
        }
    }

    fn audio_stream(codec: &str) -> MediaStream {
        MediaStream {
            codec: Some(codec.to_owned()),
            index: 1,
            stream_type: MediaStreamType::Audio,
            is_default: true,
            ..MediaStream::default()
        }
    }

    fn subtitle_stream(codec: &str, index: i32) -> MediaStream {
        MediaStream {
            codec: Some(codec.to_owned()),
            index,
            stream_type: MediaStreamType::Subtitle,
            ..MediaStream::default()
        }
    }

    fn source(id: &str, streams: Vec<MediaStream>) -> MediaSourceInfo {
        MediaSourceInfo {
            id: Some(id.to_owned()),
            path: Some("/media/movie.mkv".to_owned()),
            container: Some("mkv".to_owned()),
            run_time_ticks: Some(90 * 60 * TICKS_PER_SECOND),
            media_streams: streams,
            ..MediaSourceInfo::default()
        }
    }

    /// A joined argument line without the temporary directory its paths sit
    /// in. A gate run puts that directory under the checkout, so a check for
    /// a filter or flag word would also match the checkout's name.
    fn without_temp_dir(args: &str) -> String {
        args.replace(&*std::env::temp_dir().to_string_lossy(), "")
    }

    fn planner(sources: Vec<MediaSourceInfo>) -> FerrofinStreamStatePlanner {
        planner_full(sources, false, &[])
    }

    /// A planner whose fake media-source manager also has `id` open as a live
    /// stream, alongside the static `sources`.
    fn planner_with_live_stream(
        sources: Vec<MediaSourceInfo>,
        id: &str,
        live: MediaSourceInfo,
    ) -> FerrofinStreamStatePlanner {
        let mut live_streams = HashMap::new();
        live_streams.insert(id.to_owned(), live);
        planner_over(
            Arc::new(FakeMediaSources {
                sources,
                live_streams,
            }),
            false,
            &[],
        )
    }

    fn planner_with_tonemapx(
        sources: Vec<MediaSourceInfo>,
        supports_tonemapx: bool,
    ) -> FerrofinStreamStatePlanner {
        planner_full(sources, supports_tonemapx, &[])
    }

    fn planner_full(
        sources: Vec<MediaSourceInfo>,
        supports_tonemapx: bool,
        encoders: &[&str],
    ) -> FerrofinStreamStatePlanner {
        planner_over(
            Arc::new(FakeMediaSources {
                sources,
                live_streams: HashMap::new(),
            }),
            supports_tonemapx,
            encoders,
        )
    }

    /// [`planner_full`] over a caller-supplied fake, for the tests that need
    /// open live streams as well as static sources.
    fn planner_over(
        media_sources: Arc<dyn MediaSourceManager>,
        supports_tonemapx: bool,
        encoders: &[&str],
    ) -> FerrofinStreamStatePlanner {
        planner_over_with(
            media_sources,
            supports_tonemapx,
            encoders,
            EncodingOptions::default(),
        )
    }

    /// The same planner with explicit encoding options, so a test can select a
    /// hardware accelerator the way the dashboard does.
    fn planner_over_with(
        media_sources: Arc<dyn MediaSourceManager>,
        supports_tonemapx: bool,
        encoders: &[&str],
        options: EncodingOptions,
    ) -> FerrofinStreamStatePlanner {
        planner_over_caps(
            media_sources,
            FfmpegCapabilities::builder()
                .encoders(encoders.iter().copied())
                .filters(supports_tonemapx.then_some("tonemapx"))
                .build(),
            options,
        )
    }

    /// The planner over an explicit capability probe — what a test needs when
    /// the hardware path depends on more than the encoder list.
    fn planner_over_caps(
        media_sources: Arc<dyn MediaSourceManager>,
        caps: FfmpegCapabilities,
        options: EncodingOptions,
    ) -> FerrofinStreamStatePlanner {
        let encoder: Arc<dyn MediaEncoder> = Arc::new(FakeEncoder);
        let helper = EncodingHelper::with_processor_count(caps, 8);
        let temp = tempfile::tempdir().expect("owned transcode cache");
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            "/data",
            std::path::PathBuf::from("/data/log"),
            "/config",
            temp.path().join("cache"),
            "/web",
        ));
        let config: Arc<dyn ServerConfigurationManager> =
            Arc::new(FakeConfig(Arc::clone(&paths), options, temp));
        // The disabled stub always errors, exercising the `si=` burn fallback.
        let subtitles: Arc<dyn SubtitleEncoder> =
            Arc::new(ferrofin_traits::stubs::DisabledSubtitleEncoder);
        FerrofinStreamStatePlanner::new(media_sources, encoder, helper, config, paths, subtitles)
    }

    /// A fake [`ServerConfigurationManager`] exposing only the application paths.
    struct FakeConfig(
        Arc<FerrofinServerApplicationPaths>,
        EncodingOptions,
        #[allow(dead_code)] tempfile::TempDir,
    );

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

    fn request(source_id: &str) -> HlsStreamRequest {
        HlsStreamRequest {
            item_id: Uuid::from_u128(1),
            media_source_id: Some(source_id.to_owned()),
            play_session_id: Some("sess".to_owned()),
            device_id: Some("dev".to_owned()),
            segment_container: Some("ts".to_owned()),
            query_string: "?x=1".to_owned(),
            ..HlsStreamRequest::default()
        }
    }

    /// `request` as the URL of `segment` carries it in a playlist with a
    /// nominal 3 s spacing: `runtimeTicks` is where the segment starts.
    fn at_segment(request: HlsStreamRequest, segment: i64) -> HlsStreamRequest {
        HlsStreamRequest {
            current_runtime_ticks: segment * 3 * TICKS_PER_SECOND,
            ..request
        }
    }

    /// The segment and live-playlist routes find an existing file through
    /// `hls_output` without planning, so it must name the file `plan` would.
    #[rstest]
    #[case(None, false, PlaylistKind::Vod)]
    #[case(Some(""), false, PlaylistKind::Event)]
    #[case(Some("mp4"), false, PlaylistKind::Vod)]
    #[case(Some("mp4"), false, PlaylistKind::Event)]
    #[case(Some("ts"), true, PlaylistKind::Vod)]
    #[case(Some(" mp4 "), false, PlaylistKind::Vod)]
    #[case(Some("   "), true, PlaylistKind::Event)]
    #[tokio::test]
    async fn hls_output_names_the_planned_playlist(
        #[case] container: Option<&str>,
        #[case] is_audio: bool,
        #[case] kind: PlaylistKind,
    ) {
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        let mut req = request("abc");
        req.segment_container = container.map(str::to_owned);
        let plan = p.plan(&req, is_audio, Some(3), kind).await.unwrap();
        let (playlist_path, segment_container) = p.hls_output(&req, is_audio).await.unwrap();
        assert_eq!(playlist_path, plan.playlist_path);
        assert_eq!(segment_container, plan.segment_container);
    }

    /// The planner, the stream manager and the transcode manager read one
    /// segment-container rule: a padded or upper-case `mp4` still has ffmpeg
    /// write the fMP4 `.mp4` segments the other two wait for, under the
    /// container they are handed.
    #[rstest]
    #[case(" mp4")]
    #[case("MP4 ")]
    #[tokio::test]
    async fn a_padded_mp4_segment_container_is_fmp4_throughout(#[case] container: &str) {
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        let mut req = request("abc");
        req.segment_container = Some(container.to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let after = |flag: &str| {
            plan.arguments
                .windows(2)
                .find(|w| w[0] == flag)
                .map(|w| w[1].clone())
        };
        assert_eq!(
            after("-hls_segment_type").as_deref(),
            Some("fmp4"),
            "{:?}",
            plan.arguments
        );
        assert!(
            after("-hls_segment_filename").is_some_and(|name| {
                std::path::Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext == "mp4")
            }),
            "{:?}",
            plan.arguments
        );
        assert_eq!(plan.segment_container, container.trim());
        assert_eq!(
            plan.state.segment_container.as_deref(),
            Some(container.trim()),
            "the transcode manager polls for the files this names"
        );
    }

    /// A starting transcode's log label names the library from the snapshot
    /// (`library_folders`), not from the full listing, which re-reads every
    /// library from disk on each call.
    #[tokio::test]
    async fn the_library_label_reads_the_library_snapshot() {
        let folders = Arc::new(ferrofin_api::test_support::FakeVirtualFolders::seeded(
            vec![ferrofin_model::entities_media::VirtualFolderInfo {
                name: Some("Movies".to_owned()),
                locations: vec!["/media".to_owned()],
                item_id: Some(Uuid::new_v4().simple().to_string()),
                ..Default::default()
            }],
        ));
        let p = planner(Vec::new()).with_virtual_folders(folders.clone());
        let item = ferrofin_db::entities::base_items::BaseItemEntity {
            path: Some("/media/movie.mkv".to_owned()),
            ..ferrofin_api::test_support::minimal_base_item(
                Uuid::new_v4(),
                "Movie",
                "MediaBrowser.Controller.Entities.Movies.Movie",
            )
        };
        assert_eq!(p.library_name(&item).await.as_deref(), Some("Movies"));
        assert_eq!(folders.listings(), 0, "a full listing was asked for");
    }

    /// A planner with actual persisted encoding configuration and owned paths.
    async fn planner_with_persisted_encoding(
        sources: Vec<MediaSourceInfo>,
        root: &std::path::Path,
    ) -> (FerrofinStreamStatePlanner, PathBuf) {
        let mut planner = planner(sources);
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            root.join("data"),
            root.join("log"),
            root.join("config"),
            root.join("cache"),
            root.join("web"),
        ));
        let file = PathBuf::from(paths.configuration_directory_path()).join("encoding.json");
        planner.config = Arc::new(
            ferrofin_core::FerrofinServerConfigurationManager::load(Arc::clone(&paths))
                .await
                .expect("persisted configuration"),
        );
        planner.paths = paths;
        (planner, file)
    }

    /// A broken `encoding.json` plans on the defaults, as upstream's
    /// `BaseConfigurationManager.LoadConfiguration` does, which turns a
    /// configured hardware accelerator off. That must leave a trace naming the
    /// file — once, not once per job (LOGGING.md §1).
    #[tokio::test]
    async fn a_broken_encoding_file_is_warned_about_once_with_its_path() {
        let root = tempfile::tempdir().expect("owned configuration");
        let (planner, file) = planner_with_persisted_encoding(Vec::new(), root.path()).await;
        std::fs::create_dir_all(file.parent().expect("named dir")).expect("named dir");
        std::fs::write(&file, b"{ \"HardwareAccelerationType\": \"nvenc\", }")
            .expect("encoding.json");

        let logs = crate::test_logs::CapturedLogs::default();
        let guard = logs.install();
        let first = planner.encoding_options().await;
        let second = planner.encoding_options().await;
        drop(guard);

        assert_eq!(first, EncodingOptions::default());
        assert_eq!(second, EncodingOptions::default());
        let warnings = logs.lines_at("WARN");
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            warnings[0].contains(&file.display().to_string()),
            "{warnings:#?}"
        );
    }

    #[tokio::test]
    async fn saved_encoding_threads_and_request_limit_reach_new_job_arguments() {
        let root = tempfile::tempdir().expect("owned configuration");
        let (planner, file) = planner_with_persisted_encoding(
            vec![source(
                "abc",
                vec![video_stream("hevc"), audio_stream("aac")],
            )],
            root.path(),
        )
        .await;
        for (configured, limit, expected) in [
            (-1, None, 0),
            (0, None, 0),
            (3, None, 3),
            (i32::MAX, None, 8),
            (7, Some(2), 2),
            (7, Some(0), 0),
            (7, Some(-1), 0),
            (0, Some(3), 3),
        ] {
            let options = EncodingOptions {
                encoding_thread_count: configured,
                ..EncodingOptions::default()
            };
            ferrofin_util::file_helper::atomic_write(
                &file,
                &serde_json::to_vec(&options).expect("serialize"),
            )
            .expect("save encoding options");
            let mut req = request("abc");
            req.video_codec = Some("h264".into());
            req.cpu_core_limit = limit;
            let plan = planner
                .plan(&req, false, Some(0), PlaylistKind::Vod)
                .await
                .expect("plan");
            let index = plan
                .arguments
                .iter()
                .position(|argument| argument == "-threads")
                .expect("threads");
            assert_eq!(
                plan.arguments[index + 1],
                expected.to_string(),
                "configured={configured} limit={limit:?}"
            );
            assert_eq!(plan.encoding_options.encoding_thread_count, configured);
            assert_eq!(plan.state.base_request.cpu_core_limit, limit);
        }
    }

    #[tokio::test]
    async fn saved_auto_and_explicit_presets_reach_event_and_vod_jobs() {
        let root = tempfile::tempdir().expect("owned configuration");
        let (planner, file) = planner_with_persisted_encoding(
            vec![source(
                "abc",
                vec![video_stream("hevc"), audio_stream("aac")],
            )],
            root.path(),
        )
        .await;
        for (preset, expected) in [
            (EncoderPreset::auto, "veryfast"),
            (EncoderPreset::superfast, "superfast"),
            (EncoderPreset::medium, "medium"),
        ] {
            let options = EncodingOptions {
                encoder_preset: preset,
                h264_crf: 18,
                ..EncodingOptions::default()
            };
            ferrofin_util::file_helper::atomic_write(
                &file,
                &serde_json::to_vec(&options).expect("serialize"),
            )
            .expect("save encoding options");
            for kind in [PlaylistKind::Vod, PlaylistKind::Event] {
                let mut req = request("abc");
                req.video_codec = Some("h264".into());
                let plan = planner
                    .plan(&req, false, Some(0), kind)
                    .await
                    .expect("plan");
                let preset_index = plan
                    .arguments
                    .iter()
                    .position(|argument| argument == "-preset")
                    .expect("preset");
                let crf_index = plan
                    .arguments
                    .iter()
                    .position(|argument| argument == "-crf")
                    .expect("CRF");
                assert_eq!(plan.arguments[preset_index + 1], expected);
                assert_eq!(plan.arguments[crf_index + 1], "18");
                assert_eq!(plan.encoding_options.encoder_preset, preset);
            }
        }
    }

    #[tokio::test]
    async fn saved_codec_allow_flags_reorder_new_jobs_without_disabling_direct_copy() {
        for (source_codec, requested, allow_hevc, allow_av1, copy_allowed, output, encoder) in [
            ("mpeg4", "hevc,h264", false, false, false, "h264", "libx264"),
            ("mpeg4", "hevc,h264", true, false, false, "hevc", "libx265"),
            ("mpeg4", "h265,h264", true, false, false, "h265", "libx265"),
            ("mpeg4", "av1,h264", false, false, false, "h264", "libx264"),
            ("mpeg4", "av1,h264", false, true, false, "av1", "libsvtav1"),
            ("mpeg4", "av1,hevc", false, false, false, "av1", "libsvtav1"),
            ("mpeg4", "hevc", false, false, false, "hevc", "libx265"),
            ("hevc", "hevc,h264", false, false, true, "copy", "copy"),
            ("av1", "av1,h264", false, false, true, "copy", "copy"),
            ("hevc", "copy", false, false, true, "copy", "copy"),
        ] {
            let root = tempfile::tempdir().expect("owned configuration");
            let (planner, file) = planner_with_persisted_encoding(
                vec![source(
                    "abc",
                    vec![video_stream(source_codec), audio_stream("aac")],
                )],
                root.path(),
            )
            .await;
            let options = EncodingOptions {
                allow_hevc_encoding: allow_hevc,
                allow_av1_encoding: allow_av1,
                ..EncodingOptions::default()
            };
            ferrofin_util::file_helper::atomic_write(
                &file,
                &serde_json::to_vec(&options).expect("serialize"),
            )
            .expect("save encoding options");
            let mut req = request("abc");
            req.video_codec = Some(requested.into());
            req.allow_video_stream_copy = copy_allowed;
            let plan = planner
                .plan(&req, false, Some(0), PlaylistKind::Vod)
                .await
                .expect("plan");
            assert_eq!(
                plan.state.output_video_codec.as_deref(),
                Some(output),
                "{requested} source={source_codec}"
            );
            let index = plan
                .arguments
                .iter()
                .position(|argument| argument == "-c:v")
                .expect("video encoder");
            assert_eq!(
                plan.arguments[index + 1],
                encoder,
                "{requested} source={source_codec}"
            );
            assert_eq!(plan.encoding_options.allow_hevc_encoding, allow_hevc);
            assert_eq!(plan.encoding_options.allow_av1_encoding, allow_av1);
        }
    }

    #[tokio::test]
    async fn saved_codec_allow_flags_reach_hdr_master_variants_with_direct_copy_intact() {
        for codec in ["hevc", "av1"] {
            let root = tempfile::tempdir().expect("owned configuration");
            let mut video = video_stream(codec);
            video.width = Some(3840);
            video.height = Some(2160);
            video.bit_depth = Some(10);
            video.color_transfer = Some("smpte2084".into());
            video.color_primaries = Some("bt2020".into());
            video.profile = Some(if codec == "hevc" { "Main 10" } else { "Main" }.into());
            video.level = Some(if codec == "hevc" { 153.0 } else { 13.0 });
            let (planner, file) = planner_with_persisted_encoding(
                vec![source("abc", vec![video, audio_stream("aac")])],
                root.path(),
            )
            .await;
            for allowed in [false, true] {
                let options = EncodingOptions {
                    allow_hevc_encoding: allowed,
                    allow_av1_encoding: allowed,
                    ..EncodingOptions::default()
                };
                ferrofin_util::file_helper::atomic_write(
                    &file,
                    &serde_json::to_vec(&options).expect("serialize"),
                )
                .expect("save encoding options");
                let mut req = request("abc");
                req.video_codec = Some(codec.into());
                req.query_string =
                    format!("?VideoCodec={codec}&AudioCodec=aac&SegmentContainer=ts");
                let plan = planner
                    .plan(&req, false, Some(0), PlaylistKind::Vod)
                    .await
                    .expect("plan");
                assert_eq!(plan.state.output_video_codec.as_deref(), Some("copy"));
                let playlist = ferrofin_hls::build_master_playlist(
                    &plan,
                    &req,
                    &ferrofin_hls::MasterPlaylistContext::default(),
                );
                let has_sdr = playlist.lines().any(|line| {
                    line.contains(&format!("VideoCodec={codec}&"))
                        && line.contains("AllowVideoStreamCopy=false")
                });
                assert_eq!(has_sdr, allowed, "{codec} allowed={allowed}: {playlist}");
                assert!(
                    playlist
                        .lines()
                        .any(|line| line.contains("VideoCodec=h264&")
                            && line.contains("AllowVideoStreamCopy=false")),
                    "{playlist}"
                );
            }
        }
    }

    #[tokio::test]
    async fn renegotiated_bitrate_caps_change_encoding_and_cached_output() {
        let mut video = video_stream("h264");
        video.bit_rate = Some(8_000_000);
        let p = planner(vec![source("abc", vec![video, audio_stream("aac")])]);
        let mut req = request("abc");
        req.allow_video_stream_copy = false;
        req.allow_audio_stream_copy = false;
        req.video_bitrate = Some(2_000_000);
        req.audio_bitrate = Some(128_000);
        let first = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        req.video_bitrate = Some(500_000);
        let limited = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(limited.state.output_video_bitrate, Some(500_000));
        assert!(limited.arguments.join(" ").contains("-maxrate 500000"));
        assert_ne!(first.playlist_path, limited.playlist_path);
        req.audio_bitrate = Some(64_000);
        let audio_limited = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(audio_limited.state.output_audio_bitrate, Some(64_000));
        assert!(audio_limited.arguments.join(" ").contains("-b:a 64000"));
        assert_ne!(limited.playlist_path, audio_limited.playlist_path);
    }

    /// With "Enable VBR audio encoding" on (`EncodingOptions.EnableAudioVbr`)
    /// and the request allowing it (`EnableAudioVbrEncoding`, true by
    /// default), the audio is encoded at the VBR quality
    /// `GetAudioVbrModeParam` picks for the encoder and the bitrate per
    /// channel, in progressive and HLS output alike.
    #[tokio::test]
    async fn vbr_audio_encodes_at_the_encoders_quality_for_the_bitrate() {
        let mut flac = audio_stream("flac");
        flac.channels = Some(2);
        let p = planner_over_with(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", vec![flac])],
                live_streams: HashMap::new(),
            }),
            false,
            &[],
            EncodingOptions {
                enable_audio_vbr: true,
                ..EncodingOptions::default()
            },
        );
        let mut req = request("abc");
        req.output_container = Some("mp3".to_owned());
        req.audio_codec = Some("mp3".to_owned());
        req.audio_bitrate = Some(128_000);
        for kind in [PlaylistKind::Progressive, PlaylistKind::Vod] {
            let args = p
                .plan(&req, true, None, kind)
                .await
                .unwrap()
                .arguments
                .join(" ");
            assert!(args.contains("-c:a libmp3lame"), "{args}");
            // 64 kbit/s per channel.
            assert!(args.contains("-qscale:a 4"), "{args}");
            assert!(!args.contains("-b:a"), "{args}");
        }

        // The request refusing it (`enableAudioVbrEncoding=false`) keeps the
        // constant bitrate.
        req.enable_audio_vbr_encoding = false;
        let args = p
            .plan(&req, true, None, PlaylistKind::Progressive)
            .await
            .unwrap()
            .arguments
            .join(" ");
        assert!(args.contains("-b:a 128000"), "{args}");
        assert!(!args.contains("-qscale:a"), "{args}");

        // So does an encoder without a VBR mode: opus.
        req.enable_audio_vbr_encoding = true;
        req.output_container = Some("ogg".to_owned());
        req.audio_codec = Some("opus".to_owned());
        let args = p
            .plan(&req, true, None, PlaylistKind::Progressive)
            .await
            .unwrap()
            .arguments
            .join(" ");
        assert!(args.contains("-c:a libopus"), "{args}");
        assert!(args.contains("-b:a 128000"), "{args}");
    }

    /// `GetProgressiveAudioFullCommandLine` emits `-ab state.OutputAudioBitrate`:
    /// a stereo FLAC transcoded to mp3 under a 128 kbit/s cap is encoded at
    /// 128 kbit/s, not at the 128 kbit/s-per-channel default the `libmp3lame`
    /// encoder name would select.
    #[tokio::test]
    async fn progressive_audio_honours_the_requested_bitrate() {
        let mut flac = audio_stream("flac");
        flac.channels = Some(2);
        let p = planner(vec![source("abc", vec![flac])]);
        let mut req = request("abc");
        req.output_container = Some("mp3".to_owned());
        req.audio_codec = Some("mp3".to_owned());
        req.audio_bitrate = Some(128_000);
        let plan = p
            .plan(&req, true, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(plan.state.output_audio_bitrate, Some(128_000));
        let args = plan.arguments.join(" ");
        assert!(args.contains("-c:a libmp3lame"), "{args}");
        assert!(args.contains("-b:a 128000"), "{args}");
        // `GetProgressiveAudioFullCommandLine` keeps the source's tags.
        assert!(!without_temp_dir(&args).contains("-map_metadata"), "{args}");

        // The audio HLS segments of the same request encode to the same cap.
        let hls = p.plan(&req, true, None, PlaylistKind::Vod).await.unwrap();
        let args = hls.arguments.join(" ");
        assert!(args.contains("-c:a libmp3lame"), "{args}");
        assert!(args.contains("-b:a 128000"), "{args}");

        // A lossless encoder takes no bitrate.
        let mut alac = audio_stream("alac");
        alac.channels = Some(2);
        let p = planner(vec![source("abc", vec![alac])]);
        req.output_container = Some("flac".to_owned());
        req.audio_codec = Some("flac".to_owned());
        let plan = p
            .plan(&req, true, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-c:a flac"), "{args}");
        assert!(!args.contains("-b:a"), "{args}");
    }

    /// `GetInputModifier` → `GetFfmpegAnalyzeDurationArg` (v12.2
    /// `EncodingHelper.cs:7330-7348`): a source's own `AnalyzeDurationMs` (the
    /// 3 s every Live TV source carries) is passed in microseconds; any other
    /// source takes the `FFmpeg:analyzeduration` default, `200M`. `-probesize`
    /// is the `FFmpeg:probesize` default, `1G`, either way.
    #[tokio::test]
    async fn analyzeduration_prefers_the_sources_own_value() {
        let mut live = source("live", vec![video_stream("h264"), audio_stream("aac")]);
        live.analyze_duration_ms = Some(3000);
        let file = source("file", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![live, file]);
        for (id, analyze) in [("live", "3000000"), ("file", "200M")] {
            let plan = p
                .plan(&request(id), false, Some(0), PlaylistKind::Vod)
                .await
                .unwrap();
            let args = plan.arguments.join(" ");
            assert!(
                args.contains(&format!("-analyzeduration {analyze} -probesize 1G")),
                "{id}: {args}"
            );
        }
    }

    /// A configured `FFmpeg:analyzeduration` / `FFmpeg:probesize`
    /// (`ffmpeg_analyze_duration`, `ffmpeg_probe_size`) replaces the defaults
    /// on the media file's input; a source's own analyze duration still wins.
    #[tokio::test]
    async fn the_configured_input_analysis_reaches_the_media_files_input() {
        let mut live = source("live", vec![video_stream("h264"), audio_stream("aac")]);
        live.analyze_duration_ms = Some(3000);
        let file = source("file", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![live, file]).with_input_analysis(InputAnalysis {
            analyze_duration: "8M".parse().unwrap(),
            probe_size: "32M".parse().unwrap(),
        });
        for (id, analyze) in [("live", "3000000"), ("file", "8M")] {
            let plan = p
                .plan(&request(id), false, Some(0), PlaylistKind::Vod)
                .await
                .unwrap();
            let args = plan.arguments.join(" ");
            assert!(
                args.contains(&format!("-analyzeduration {analyze} -probesize 32M -")),
                "{id}: {args}"
            );
        }
    }

    #[tokio::test]
    async fn saved_transcoding_permissions_override_client_copy_vetoes() {
        use ferrofin_traits::library::PlaybackPermissions;
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        let mut paths = std::collections::HashSet::new();
        for bits in 0..8 {
            let mut req = request("abc");
            let permissions = PlaybackPermissions {
                video_transcoding: bits & 1 != 0,
                audio_transcoding: bits & 2 != 0,
                remuxing: bits & 4 != 0,
            };
            req.playback_permissions = Some(permissions);
            req.allow_video_stream_copy = false;
            req.allow_audio_stream_copy = false;
            req.video_codec = Some("h264".to_owned());
            req.audio_codec = Some("aac".to_owned());
            req.max_width = Some(160);
            req.video_bitrate = Some(100_000);
            let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
            assert_eq!(
                plan.state.output_video_codec.as_deref(),
                Some(if permissions.video_transcoding {
                    "h264"
                } else {
                    "copy"
                })
            );
            assert_eq!(
                plan.state.output_audio_codec.as_deref(),
                Some(if permissions.audio_transcoding {
                    "aac"
                } else {
                    "copy"
                })
            );
            let args = plan.arguments.join(" ");
            assert_eq!(
                args.contains("-c:v copy"),
                !permissions.video_transcoding,
                "{args}"
            );
            assert_eq!(
                args.contains("-c:a copy"),
                !permissions.audio_transcoding,
                "{args}"
            );
            assert!(
                paths.insert(output_id(&req, "ts", false)),
                "policy changes must not reuse old encoded segments"
            );
        }
        // Userless API keys still follow the client's copy vetoes.
        let mut req = request("abc");
        req.allow_video_stream_copy = false;
        req.allow_audio_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_ne!(plan.state.output_video_codec.as_deref(), Some("copy"));
        assert_ne!(plan.state.output_audio_codec.as_deref(), Some("copy"));
        // TryStreamCopy is only called for a VideoRequest upstream. Preserve
        // that exception for direct audio-only requests with a known URL.
        req.playback_permissions = Some(PlaybackPermissions {
            video_transcoding: false,
            audio_transcoding: false,
            remuxing: false,
        });
        let plan = p.plan(&req, true, None, PlaylistKind::Vod).await.unwrap();
        assert_ne!(plan.state.output_audio_codec.as_deref(), Some("copy"));
    }

    #[tokio::test]
    async fn plan_resolves_source_and_fills_runtime() {
        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let plan = p
            .plan(&request("abc"), false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(plan.media_path, "/media/movie.mkv");
        assert_eq!(plan.run_time_ticks, 90 * 60 * TICKS_PER_SECOND);
        // The H.264 source is copied: a copied video's 6 s segments.
        assert_eq!(plan.segment_length_ms, 6000);
        assert_eq!(plan.segment_container, "ts");
    }

    /// Every dynamic HLS segment and playlist request plans, and planning
    /// prepares the transcode directory, a walk of the whole tree. That walk
    /// runs on the blocking pool: with the pool's only thread held busy the
    /// plan cannot finish, which an inline walk would ignore.
    #[test]
    fn plan_prepares_the_transcode_directory_on_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
            let p = planner(vec![src]);

            let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let hog = tokio::task::spawn_blocking(move || {
                busy_tx.send(()).ok();
                release_rx.recv().ok();
            });
            busy_rx.await.unwrap();

            let starved = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                p.plan(&request("abc"), false, None, PlaylistKind::Vod),
            )
            .await;
            assert!(
                starved.is_err(),
                "the plan finished with the blocking pool starved, so the walk ran inline"
            );

            release_tx.send(()).unwrap();
            hog.await.unwrap();
            let plan = p
                .plan(&request("abc"), false, None, PlaylistKind::Vod)
                .await
                .unwrap();
            assert_eq!(plan.media_path, "/media/movie.mkv");
        });
    }

    #[tokio::test]
    async fn plan_caps_transcoded_audio_channels_to_encoder_ceiling() {
        // A 7.1 (8ch) EAC3 the client can't take is re-encoded to AAC. libfdk_aac
        // caps at 6ch (Jellyfin's `_audioTranscodeChannelLookup`), so the downmix
        // lands at 5.1 (`-ac 6`) rather than a raw `-ac 8` passthrough.
        let mut eac3 = audio_stream("eac3");
        eac3.channels = Some(8);
        let src = source("abc", vec![video_stream("h264"), eac3]);
        let p = planner_full(vec![src], false, &["libfdk_aac"]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned()); // copy video, isolate the audio path
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        assert!(
            plan.arguments.windows(2).any(|w| w == ["-ac", "6"]),
            "7.1 must cap to the libfdk_aac ceiling of 6: {:?}",
            plan.arguments
        );
        assert!(
            !plan.arguments.windows(2).any(|w| w == ["-ac", "8"]),
            "must not pass 8 channels through to a stereo-ish endpoint: {:?}",
            plan.arguments
        );
    }

    #[test]
    fn transcode_target_keeps_the_already_shifted_native_order() {
        for (codecs, expected) in [
            (vec![], "h264"),
            (vec!["copy"], "copy"),
            (vec!["hevc", "h264"], "hevc"),
            (vec!["av1"], "av1"),
            (vec!["vp9", "hevc"], "vp9"),
        ] {
            assert_eq!(
                preferred_transcode_video_codec(
                    &codecs.into_iter().map(str::to_owned).collect::<Vec<_>>()
                ),
                expected
            );
        }
    }

    #[tokio::test]
    async fn plan_transcodes_hevc_source_to_libx264_not_av1() {
        // The default AllowAv1Encoding=false shifts the leading AV1 target
        // behind H.264, while HEVC cannot copy into the client's codec set.
        let src = source("abc", vec![video_stream("hevc"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("av1,h264,vp9".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            args.contains("-c:v libx264"),
            "expected libx264, got: {args}"
        );
        assert!(!args.contains("-c:v av1"), "must not encode av1: {args}");
    }

    #[tokio::test]
    async fn plan_downmixes_audio_to_transcoding_max_channels() {
        // A 7.1 (8ch) source transcoded for a web profile that caps HLS audio at
        // 2ch must emit `-ac 2` — otherwise the browser's MSE pipeline can't
        // decode the AAC (the "HDR HEVC video plays, no sound" case).
        let mut audio = audio_stream("dts");
        audio.channels = Some(8);
        let src = source("abc", vec![video_stream("hevc"), audio]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        req.transcoding_max_audio_channels = Some(2);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let pos = plan.arguments.iter().position(|a| a == "-ac");
        assert_eq!(
            pos.map(|i| plan.arguments[i + 1].as_str()),
            Some("2"),
            "expected `-ac 2`, got: {:?}",
            plan.arguments
        );
    }

    #[test]
    fn media_stream_follows_get_media_stream() {
        let mut first = audio_stream("aac");
        first.index = 1;
        first.channels = Some(0);
        first.is_default = true;
        let mut second = audio_stream("ac3");
        second.index = 2;
        second.channels = Some(6);
        second.is_default = false;
        let mut third = audio_stream("eac3");
        third.index = 3;
        third.channels = Some(2);
        third.is_default = false;
        // Out of index order, so only the sort makes stream 2 the first with
        // channels.
        let streams = vec![video_stream("h264"), third, second, first];
        // The requested index wins.
        assert_eq!(
            media_stream(&streams, Some(2), MediaStreamType::Audio).map(|s| s.index),
            Some(2)
        );
        // Without one (or with one that does not exist): the first audio stream
        // with channels, by index — not the `IsDefault` one.
        for desired in [None, Some(9)] {
            assert_eq!(
                media_stream(&streams, desired, MediaStreamType::Audio).map(|s| s.index),
                Some(2)
            );
        }
        assert_eq!(
            media_stream(&streams, Some(5), MediaStreamType::Video).map(|s| s.index),
            Some(0)
        );
        assert!(media_stream(&streams, None, MediaStreamType::Subtitle).is_none());
    }

    #[tokio::test]
    async fn plan_transcodes_the_requested_audio_track_at_the_requested_rate() {
        let mut eng = audio_stream("aac");
        eng.index = 1;
        eng.channels = Some(2);
        let mut fra = audio_stream("ac3");
        fra.index = 2;
        fra.channels = Some(6);
        fra.is_default = false;
        let src = source("abc", vec![video_stream("hevc"), eng, fra]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        req.audio_stream_index = Some(2);
        req.audio_sample_rate = Some(44_100);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.state.audio_stream.as_ref().map(|a| a.index), Some(2));
        let args = plan.arguments.join(" ");
        assert!(args.contains("-ar 44100"), "{args}");
    }

    #[test]
    fn opus_rates_snap_to_what_libopus_encodes() {
        for (rate, snapped) in [
            (8_000, 8_000),
            (11_025, 12_000),
            (16_000, 16_000),
            (22_050, 24_000),
            (44_100, 48_000),
            (96_000, 48_000),
        ] {
            assert_eq!(opus_sample_rate(rate), snapped, "{rate}");
        }
    }

    #[tokio::test]
    async fn an_audio_request_ignores_the_requested_audio_track() {
        // `AttachMediaSourceInfo`: only a video request reads `AudioStreamIndex`.
        let mut first = audio_stream("flac");
        first.index = 0;
        first.channels = Some(2);
        let mut second = audio_stream("mp3");
        second.index = 1;
        second.channels = Some(2);
        second.is_default = false;
        let src = source("abc", vec![first, second]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        req.audio_stream_index = Some(1);
        let plan = p.plan(&req, true, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.state.audio_stream.as_ref().map(|a| a.index), Some(0));
    }

    /// `AttachMediaSourceInfo`: only a video request reads `SubtitleStreamIndex`,
    /// so an audio job neither maps an embedded subtitle into its audio-only
    /// output (ffmpeg refused to start) nor reads a sidecar as another input.
    #[rstest::rstest]
    #[case::embedded_progressive(false, PlaylistKind::Progressive, "Embed")]
    #[case::embedded_hls(false, PlaylistKind::Vod, "Embed")]
    #[case::external_progressive(true, PlaylistKind::Progressive, "Embed")]
    #[case::external_hls(true, PlaylistKind::Vod, "Embed")]
    #[case::hls_delivery(false, PlaylistKind::Vod, "Hls")]
    #[tokio::test]
    async fn an_audio_request_ignores_the_requested_subtitle(
        #[case] external: bool,
        #[case] kind: PlaylistKind,
        #[case] method: &str,
    ) {
        let subtitle = if external {
            sidecar("srt", 2, "/media/song.en.srt")
        } else {
            subtitle_stream("subrip", 2)
        };
        let p = planner(vec![source("abc", vec![audio_stream("flac"), subtitle])]);
        let mut req = request("abc");
        req.output_container = Some("mp3".to_owned());
        req.audio_codec = Some("mp3".to_owned());
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some(method.to_owned());
        let plan = p.plan(&req, true, None, kind).await.unwrap();
        // The master playlist's subtitle group still reads the requested method.
        assert_eq!(
            Some(plan.state.subtitle_delivery_method),
            parse_subtitle_method(method)
        );
        let args = &plan.arguments;
        assert_eq!(args.iter().filter(|a| *a == "-i").count(), 1, "{args:?}");
        let maps: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0] == "-map")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(maps, ["0:0", "-0:s"], "{args:?}");
        assert!(!args.iter().any(|a| a.starts_with("-codec:s")), "{args:?}");
        assert!(plan.state.subtitle_stream.is_none());
    }

    #[tokio::test]
    async fn a_different_audio_track_is_a_different_job() {
        let req = request("abc");
        let mut other = req.clone();
        other.audio_stream_index = Some(2);
        assert_ne!(output_id(&req, "ts", false), output_id(&other, "ts", false));
    }

    #[tokio::test]
    async fn plan_resamples_ac4_to_48k_without_a_requested_rate() {
        let mut audio = audio_stream("ac4");
        audio.codec_tag = Some("ac-4".to_owned());
        audio.channels = Some(2);
        let src = source("abc", vec![video_stream("hevc"), audio]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-ar 48000"), "{args}");
    }

    #[tokio::test]
    async fn plan_honours_the_typed_audio_channels_member() {
        // `audioChannels` is a typed `DynamicHlsController` member: it reaches
        // `GetRequestedAudioChannels` through the base request, not only as a
        // lower-case per-codec stream option (casing: hls.rs binding tests).
        let mut audio = audio_stream("dts");
        audio.channels = Some(8);
        let src = source("abc", vec![video_stream("hevc"), audio]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        req.audio_channels = Some(2);
        req.max_audio_channels = Some(6);
        req.max_audio_bit_depth = Some(24);
        req.max_ref_frames = Some(4);
        req.max_video_bit_depth = Some(10);
        req.deinterlace = true;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        // Every typed member lands on the base request…
        let base = &plan.state.base_request;
        assert_eq!(base.audio_channels, Some(2));
        assert_eq!(base.max_audio_channels, Some(6));
        assert_eq!(base.max_audio_bit_depth, Some(24));
        assert_eq!(base.max_ref_frames, Some(4));
        assert_eq!(base.max_video_bit_depth, Some(10));
        assert!(base.deinterlace);
        // …and `GetRequestedAudioChannels` takes MaxAudioChannels first.
        let pos = plan.arguments.iter().position(|a| a == "-ac");
        assert_eq!(
            pos.map(|i| plan.arguments[i + 1].as_str()),
            Some("6"),
            "expected `-ac 6`, got: {:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_stereo_downmix_boosts_volume_and_prefers_libfdk() {
        // A >stereo → 2ch downmix gets `-af volume=2` (GetAudioFilterParam's
        // DownMixAudioBoost default), and `aac` maps to `libfdk_aac` when the
        // probed ffmpeg has it (GetAudioEncoder's preference order).
        let mut audio = audio_stream("dts");
        audio.channels = Some(8);
        let src = source("abc", vec![video_stream("hevc"), audio]);
        let p = planner_full(vec![src], false, &["libfdk_aac"]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        req.transcoding_max_audio_channels = Some(2);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            args.contains("-c:a libfdk_aac"),
            "libfdk_aac preferred: {args}"
        );
        assert!(args.contains("-af volume=2"), "downmix boost: {args}");

        // Same request without the 2ch cap: no downmix, no boost.
        let mut audio = audio_stream("dts");
        audio.channels = Some(8);
        let src = source("abc", vec![video_stream("hevc"), audio]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            !args.contains("-af volume"),
            "no boost without downmix: {args}"
        );
    }

    /// The arguments of a progressive transcode under jellyfin#18195's oracle
    /// setup: a `channels`-channel FLAC (`5.1` when it has 6) re-encoded to
    /// AAC with `output` channels, under the `Dave750` stereo downmix and the
    /// given volume boost; audio-only, or beside a copied H.264 video.
    async fn progressive_downmix_arguments(
        is_audio: bool,
        channels: i32,
        output: i32,
        boost: f64,
    ) -> Vec<String> {
        let mut audio = audio_stream("flac");
        audio.channels = Some(channels);
        audio.channel_layout = (channels == 6).then(|| "5.1".to_owned());
        let streams = if is_audio {
            vec![audio]
        } else {
            vec![video_stream("h264"), audio]
        };
        let p = planner_over_with(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", streams)],
                live_streams: HashMap::new(),
            }),
            false,
            &[],
            EncodingOptions {
                down_mix_stereo_algorithm: DownMixStereoAlgorithms::Dave750,
                down_mix_audio_boost: boost,
                ..EncodingOptions::default()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.audio_codec = Some("aac".to_owned());
        req.audio_channels = Some(output);
        p.plan(&req, is_audio, None, PlaylistKind::Progressive)
            .await
            .unwrap()
            .arguments
    }

    /// Upstream `GetProgressiveAudioFullCommandLine_StereoDownmix_AppliesDownMixAlgorithm`
    /// (jellyfin#18195): a 5.1 source downmixed to stereo gets the algorithm's
    /// filter, which keeps the LFE that `-ac 2` alone drops (jellyfin#18194).
    #[tokio::test]
    async fn progressive_audio_stereo_downmix_applies_the_downmix_algorithm() {
        let filter = downmix::algorithm_filter_string(DownMixStereoAlgorithms::Dave750, "5.1")
            .expect("Dave750 has a 5.1 row");
        let args = progressive_downmix_arguments(true, 6, 2, 1.0).await;
        assert!(args.windows(2).any(|w| w == ["-af", filter]), "{args:?}");
    }

    /// Upstream `GetProgressiveAudioFullCommandLine_NoDownmix_EmitsNoAudioFilter`.
    #[tokio::test]
    async fn progressive_audio_without_a_downmix_emits_no_audio_filter() {
        let args = progressive_downmix_arguments(true, 2, 2, 2.0).await;
        assert!(!args.iter().any(|arg| arg == "-af"), "{args:?}");
    }

    /// Upstream `GetProgressiveVideoAudioArguments_NonStereoOutput_KeepsChannelCount`:
    /// the downmix filter is for stereo output only, so any other count keeps
    /// its `-ac`.
    #[rstest]
    #[case(1)]
    #[case(6)]
    #[tokio::test]
    async fn progressive_video_non_stereo_output_keeps_the_channel_count(#[case] output: i32) {
        let args = progressive_downmix_arguments(false, 6, output, 2.0).await;
        let channels = output.to_string();
        assert!(
            args.windows(2).any(|w| w[0] == "-ac" && w[1] == channels),
            "{args:?}"
        );
        assert!(
            !without_temp_dir(&args.join(" ")).contains("pan="),
            "{args:?}"
        );
    }

    /// Upstream `GetProgressiveVideoAudioArguments_StereoDownmix_UsesFilterInsteadOfChannelCount`.
    #[tokio::test]
    async fn progressive_video_stereo_downmix_uses_the_filter_instead_of_the_channel_count() {
        let args = progressive_downmix_arguments(false, 6, 2, 2.0).await;
        assert!(!args.iter().any(|arg| arg == "-ac"), "{args:?}");
        assert!(
            without_temp_dir(&args.join(" ")).contains("pan=stereo"),
            "{args:?}"
        );
    }

    #[tokio::test]
    async fn plan_without_cap_clamps_to_source_channel_count() {
        // No cap sent → `-ac` equals the source channel count (a passthrough,
        // never an upmix): a port of `GetAudioChannels`' `?? inputChannels`
        // clamp, which also prevents a 2ch source being upmixed when a higher
        // profile cap is present.
        let mut audio = audio_stream("dts");
        audio.channels = Some(8);
        let src = source("abc", vec![video_stream("hevc"), audio]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let pos = plan.arguments.iter().position(|a| a == "-ac");
        assert_eq!(
            pos.map(|i| plan.arguments[i + 1].as_str()),
            Some("8"),
            "expected `-ac 8` (source channels), got: {:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn input_path_with_spaces_is_one_unquoted_argv_token() {
        // The encoder shell-quotes the input path (`file:"…"`); the segment
        // transcoder spawns via argv, so it must reach ffmpeg as a single token
        // with the quotes stripped — otherwise ffmpeg can't open the file (exit 254)
        // and every transcode of a spaced path fails.
        let mut src = source("abc", vec![video_stream("h264"), audio_stream("ac3")]);
        src.path = Some("/media/My Movie (2010).mkv".to_owned());
        let p = planner(vec![src]);
        let plan = p
            .plan(&request("abc"), false, None, PlaylistKind::Vod)
            .await
            .unwrap();

        let i = plan
            .arguments
            .iter()
            .position(|a| a == "-i")
            .expect("-i present");
        assert_eq!(
            plan.arguments[i + 1],
            "file:/media/My Movie (2010).mkv",
            "input must be one token, unquoted: {:?}",
            plan.arguments
        );
        // No stray token still carries a literal quote.
        assert!(
            !plan.arguments.iter().any(|a| a.contains('"')),
            "no argv token should contain a literal quote: {:?}",
            plan.arguments
        );
    }

    /// The buffered tuner copy a live stream resolves to: an infinite MPEG-TS
    /// whose bitrate ffmpeg could not probe, carrying the tuner's fallback cap.
    fn live_source(id: &str) -> MediaSourceInfo {
        MediaSourceInfo {
            id: Some(id.to_owned()),
            path: Some("/transcodes/tuner-buffer.ts".to_owned()),
            container: Some("ts".to_owned()),
            is_infinite_stream: true,
            run_time_ticks: None,
            fallback_max_streaming_bitrate: Some(30_000_000),
            media_streams: vec![video_stream("h264"), audio_stream("aac")],
            ..MediaSourceInfo::default()
        }
    }

    #[tokio::test]
    async fn plan_prefers_the_open_live_stream_over_the_static_source() {
        // `StreamingHelpers.GetStreamingState` puts the whole media-source-id
        // resolution inside `if (string.IsNullOrWhiteSpace(LiveStreamId))`.
        // Re-resolving the channel's static source here would dial the tuner a
        // second time while one is already open.
        let stale = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner_with_live_stream(
            vec![stale],
            "prov_service_source",
            live_source("prov_service_source"),
        );

        let mut req = request("abc");
        req.live_stream_id = Some("prov_service_source".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.media_path, "/transcodes/tuner-buffer.ts");

        // Without the id the static source still wins — the very same fake, so
        // this is the branch and not a different planner.
        let plan = p
            .plan(&request("abc"), false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(plan.media_path, "/media/movie.mkv");
    }

    /// `AcquireResources`' `AttachMediaSourceInfo` and `TryStreamCopy`: a
    /// start planned over the stream opened for it reads that stream and
    /// decides the copy from what was probed there, where the channel's
    /// unprobed source had to be encoded. The output keeps its name, which
    /// goes by the request.
    #[tokio::test]
    async fn plan_over_the_stream_a_start_opened_reads_it_under_the_same_output() {
        let channel = MediaSourceInfo {
            requires_opening: true,
            is_infinite_stream: true,
            open_token: Some("live".to_owned()),
            ..source("abc", vec![video_stream("mpeg2video"), audio_stream("aac")])
        };
        let mut opened = live_source("live");
        opened.media_streams[0].bit_rate = Some(4_000_000);
        let p = planner_with_live_stream(vec![channel], "live", opened);

        let unopened = request("abc");
        let over_opened = HlsStreamRequest {
            opened_live_stream_id: Some("live".to_owned()),
            ..unopened.clone()
        };
        for kind in [
            PlaylistKind::Vod,
            PlaylistKind::Event,
            PlaylistKind::Progressive,
        ] {
            let before = p.plan(&unopened, false, Some(0), kind).await.unwrap();
            let after = p.plan(&over_opened, false, Some(0), kind).await.unwrap();
            assert_eq!(before.media_path, "/media/movie.mkv");
            assert_eq!(after.media_path, "/transcodes/tuner-buffer.ts");
            let reads = |path: &str| after.arguments.iter().any(|arg| arg.contains(path));
            assert!(reads("tuner-buffer.ts") && !reads("movie.mkv"), "{kind:?}");
            assert_eq!(after.playlist_path, before.playlist_path);
            assert_eq!(
                after.state.output_file_path, before.state.output_file_path,
                "{kind:?}"
            );
            assert!(!before.is_remuxing_video, "{kind:?}");
            assert!(after.is_remuxing_video, "{kind:?}");
        }
    }

    /// The planner's half of `AcquireResources`: the token's stream is opened,
    /// and closed when its hold goes.
    #[tokio::test]
    async fn a_start_opens_a_live_stream_and_its_hold_closes_it() {
        let sources = Arc::new(FakeMediaSources {
            live_streams: HashMap::from([(
                "live".to_owned(),
                MediaSourceInfo {
                    live_stream_id: Some("live".to_owned()),
                    ..live_source("live")
                },
            )]),
            ..FakeMediaSources::default()
        });
        let p = planner_over(sources, false, &[]);
        let closed = || CLOSED_LIVE_STREAMS.with_borrow(Clone::clone);

        assert!(p.open_live_stream(Some("unknown")).await.is_err());
        let held = p.open_live_stream(Some("live")).await.unwrap();
        assert_eq!(held.id(), "live");
        assert_eq!(closed(), Vec::<String>::new());
        held.release().await;
        assert_eq!(closed(), ["live"]);
    }

    #[tokio::test]
    async fn plan_reads_the_source_of_the_job_running_for_its_play_session() {
        use ferrofin_traits::media_encoding::TranscodeManager as _;
        // `StreamingHelpers.GetStreamingState`: with no LiveStreamId, the job
        // `GetTranscodingJob(PlaySessionId)` finds (ignoring case) supplies the
        // source, whatever mediaSourceId names. An open live stream still wins;
        // a blank or another play session, another user's job and a job ended
        // since resolve the item's sources.
        let jobs = Arc::new(ferrofin_mediaencoding::TranscodeManagerImpl::new(
            ferrofin_mediaencoding::NoopSessionReporter,
        ));
        let owner = Uuid::from_u128(0x0A);
        let running = MediaSourceInfo {
            path: Some("/media/running.mkv".to_owned()),
            ..source("other", vec![video_stream("h264"), audio_stream("aac")])
        };
        let job = |session: &str, live_stream_id: Option<&str>, source: MediaSourceInfo| {
            ferrofin_traits::media_encoding::TranscodingJobHandle {
                play_session_id: Some(session.to_owned()),
                path: format!("/transcodes/{session}.m3u8"),
                job_type: TranscodingJobType::Hls,
                device_id: Some("dev".to_owned()),
                live_stream_id: live_stream_id.map(str::to_owned),
                media_source: Some(Arc::new(source)),
                user_id: Some(owner),
            }
        };
        jobs.register_job(job("job-session", None, running));
        // One reading the stream its client named, and one a stream opened for
        // it, which a start reads only by the hold it takes on it.
        let tuner = MediaSourceInfo {
            live_stream_id: Some("open".to_owned()),
            ..live_source("open")
        };
        jobs.register_job(job("named", Some("open"), tuner.clone()));
        jobs.register_job(job("opened-for-it", None, tuner));
        let p = planner_with_live_stream(
            vec![source(
                "abc",
                vec![video_stream("h264"), audio_stream("aac")],
            )],
            "open",
            live_source("open"),
        )
        .with_jobs(Arc::clone(&jobs) as Arc<dyn TranscodeManager>);
        let plan_for = |session: &str, user: Uuid, live_stream_id: Option<&str>| {
            let mut req = request("abc");
            req.play_session_id = Some(session.to_owned());
            req.user_id = Some(user);
            req.live_stream_id = live_stream_id.map(str::to_owned);
            let p = &p;
            async move {
                p.plan(&req, false, None, PlaylistKind::Vod)
                    .await
                    .unwrap()
                    .media_path
            }
        };

        assert_eq!(
            plan_for("JOB-SESSION", owner, None).await,
            "/media/running.mkv"
        );
        assert_eq!(
            plan_for("job-session", owner, Some("open")).await,
            "/transcodes/tuner-buffer.ts"
        );
        assert_eq!(
            plan_for("named", owner, None).await,
            "/transcodes/tuner-buffer.ts"
        );
        assert_eq!(
            plan_for("opened-for-it", owner, None).await,
            "/media/movie.mkv"
        );
        assert_eq!(plan_for("  ", owner, None).await, "/media/movie.mkv");
        assert_eq!(plan_for("sess", owner, None).await, "/media/movie.mkv");
        let stranger = Uuid::from_u128(0x0B);
        assert_eq!(
            plan_for("job-session", stranger, None).await,
            "/media/movie.mkv"
        );
        jobs.kill_transcoding_jobs("dev", Some("job-session"), false)
            .await
            .unwrap();
        assert_eq!(
            plan_for("job-session", owner, None).await,
            "/media/movie.mkv"
        );
    }

    #[tokio::test]
    async fn plan_reports_a_closed_live_stream_rather_than_falling_back() {
        // A tuner that has been closed (or an id a client invented) must not
        // quietly become "transcode the item's file instead" — that would dial
        // the tuner again behind the client's back.
        let p = planner_with_live_stream(
            vec![source(
                "abc",
                vec![video_stream("h264"), audio_stream("aac")],
            )],
            "open",
            live_source("open"),
        );
        let mut req = request("abc");
        req.live_stream_id = Some("closed".to_owned());
        let result = p.plan(&req, false, None, PlaylistKind::Vod).await;
        assert!(matches!(result, Err(ServiceError::NotFound(_))));

        // Whitespace is `IsNullOrWhiteSpace` upstream: it means "no live
        // stream", not "a live stream named a space".
        let mut req = request("abc");
        req.live_stream_id = Some("   ".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.media_path, "/media/movie.mkv");
    }

    #[tokio::test]
    async fn plan_caps_the_requested_bitrate_at_the_live_source_fallback() {
        // A client's "auto" ceiling is far above what the tuner delivers.
        // Upstream caps the ask against `FallbackMaxStreamingBitrate`;
        // uncapped it flows into `-maxrate` and suppresses the downscale.
        // Give the source a probed bitrate so the copy path is out of the way
        // and the number really does reach the encoder args.
        let mut live = live_source("prov_service_source");
        live.media_streams[0].bit_rate = Some(40_000_000);
        let p = planner_with_live_stream(Vec::new(), "prov_service_source", live);

        let mut req = request("abc");
        req.live_stream_id = Some("prov_service_source".to_owned());
        req.video_bitrate = Some(140_000_000);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            !args.contains("140000000"),
            "the uncapped ask must not reach ffmpeg: {args}"
        );
        assert!(args.contains("30000000"), "capped at the fallback: {args}");

        // An ask below the fallback is left alone.
        let mut req = request("abc");
        req.live_stream_id = Some("prov_service_source".to_owned());
        req.video_bitrate = Some(3_000_000);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(
            plan.arguments.join(" ").contains("3000000"),
            "{:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_lets_an_unprobed_live_stream_stream_copy() {
        // `EncodingHelper.CanStreamCopyVideo`: "for LiveTV with no bitrate, try
        // copy if other conditions are met" — gated on `live_stream_id` being
        // set on the job options. A live MPEG-TS usually probes with no
        // bitrate, so without the field every channel a client could have
        // direct-played gets a full software transcode instead.
        let p = planner_with_live_stream(
            vec![source(
                "abc",
                vec![video_stream("h264"), audio_stream("aac")],
            )],
            "prov_service_source",
            live_source("prov_service_source"),
        );
        let mut req = request("abc");
        req.live_stream_id = Some("prov_service_source".to_owned());
        req.video_bitrate = Some(3_000_000);
        req.video_codec = Some("h264".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(
            plan.arguments.join(" ").contains("-c:v copy"),
            "{:?}",
            plan.arguments
        );

        // The same unprobed source WITHOUT an open live stream is an ordinary
        // file: the ask below the (unknown) source bitrate vetoes the copy.
        let mut unprobed = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        unprobed.container = Some("ts".to_owned());
        let p = planner(vec![unprobed]);
        let mut req = request("abc");
        req.video_bitrate = Some(3_000_000);
        req.video_codec = Some("h264".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(
            !plan.arguments.join(" ").contains("-c:v copy"),
            "{:?}",
            plan.arguments
        );
    }

    #[test]
    fn output_id_separates_two_tunes_of_the_same_channel() {
        // Upstream keys the output path on the media path, which for a live
        // stream is the per-open buffer file. Two tunes on one
        // play-session/device tuple must not share a transcode directory, or
        // the second replays the first tune's segments.
        let mut first = request("abc");
        first.live_stream_id = Some("prov_service_a".to_owned());
        let mut second = request("abc");
        second.live_stream_id = Some("prov_service_b".to_owned());
        assert_ne!(
            output_id(&first, "ts", false),
            output_id(&second, "ts", false)
        );
    }

    #[tokio::test]
    async fn plan_missing_source_is_not_found() {
        let src = source("abc", vec![video_stream("h264")]);
        let p = planner(vec![src]);
        let result = p
            .plan(&request("nope"), false, None, PlaylistKind::Vod)
            .await;
        assert!(matches!(result, Err(ServiceError::NotFound(_))));
    }

    #[tokio::test]
    async fn plan_matches_a_guid_media_source_id_in_any_spelling() {
        // The source advertises the "N" form; clients (and Jellyfin-DB adopters
        // holding the DB's upper-case hyphenated text) may echo any spelling back.
        let src = source(
            "d37ecb9d75b0c0a8e9ecb0a864ec670e",
            vec![video_stream("h264"), audio_stream("aac")],
        );
        let p = planner(vec![src]);
        for id in [
            "d37ecb9d75b0c0a8e9ecb0a864ec670e",
            "D37ECB9D-75B0-C0A8-E9EC-B0A864EC670E",
            "d37ecb9d-75b0-c0a8-e9ec-b0a864ec670e",
        ] {
            let plan = p
                .plan(&request(id), false, None, PlaylistKind::Vod)
                .await
                .unwrap();
            assert_eq!(plan.media_path, "/media/movie.mkv", "{id}");
        }
    }

    /// `GetInputModifier`'s `GetUserAgentParam` and `GetRefererParam`: the
    /// source's `RequiredHttpHeaders` reach ffmpeg after `-probesize`, each
    /// value one argv element however it is spelled (a tuner or playlist sets
    /// them).
    #[tokio::test]
    async fn plan_sends_the_sources_user_agent_and_referer_to_ffmpeg() {
        let mut src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        src.required_http_headers = [
            ("User-Agent", r#"TunerBox/1.0 (Linux; "x")"#),
            ("Referer", "http://portal.example/tv"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let p = planner(vec![src]);
        let plan = p
            .plan(&request("abc"), false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        let args = &plan.arguments;
        let at = |flag: &str| args.iter().position(|a| a == flag).expect(flag);
        assert_eq!(args[at("-user_agent") + 1], r#"TunerBox/1.0 (Linux; "x")"#);
        assert_eq!(args[at("-referer") + 1], "http://portal.example/tv");
        assert!(at("-probesize") < at("-user_agent"), "{args:?}");
        assert!(at("-user_agent") < at("-referer"), "{args:?}");
        assert!(at("-referer") < at("-i"), "{args:?}");
    }

    #[tokio::test]
    async fn plan_without_http_headers_sends_none() {
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        let plan = p
            .plan(&request("abc"), false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            !plan
                .arguments
                .iter()
                .any(|a| a == "-user_agent" || a == "-referer"),
            "{:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_falls_back_to_the_first_source_when_the_id_is_the_item_id() {
        // `StreamingHelpers`: a MediaSourceId equal to the item id selects the first source.
        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let plan = p
            .plan(
                &request(&Uuid::from_u128(1).simple().to_string()),
                false,
                None,
                PlaylistKind::Vod,
            )
            .await
            .unwrap();
        assert_eq!(plan.media_path, "/media/movie.mkv");
    }

    #[tokio::test]
    async fn plan_burns_embedded_text_subtitle_and_refuses_video_copy() {
        // An h264 source the client can play would normally stream-copy; a
        // selected text subtitle (SubtitleStreamIndex in the transcode URL)
        // must force a re-encode with a `subtitles` burn filter — `-c:v copy`
        // plus a filter makes ffmpeg exit immediately.
        let src = source(
            "abc",
            vec![
                video_stream("h264"),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.query_string = "?SubtitleStreamIndex=2".to_owned();
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            args.contains(
                "-vf setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
                 format=yuv420p,subtitles=f='/media/movie.mkv':si=0"
            ),
            "expected embedded si= burn filter, got: {args}"
        );
        assert!(!args.contains("-c:v copy"), "must not stream-copy: {args}");
    }

    #[tokio::test]
    async fn every_text_codec_burns_with_the_subtitles_filter_alone() {
        // `MediaStream.IsTextFormat` is a deny-list of the bitmap codecs, so
        // SAMI, TTML or SubViewer is text too. Its burn-in is the `-vf
        // subtitles` chain alone: an overlay graph and `-map [v]` beside it
        // make ffmpeg refuse the command.
        for codec in ["sami", "ttml", "subviewer"] {
            let p = planner(vec![source(
                "abc",
                vec![
                    video_stream("h264"),
                    audio_stream("aac"),
                    subtitle_stream(codec, 2),
                ],
            )]);
            let mut req = request("abc");
            req.video_codec = Some("h264".to_owned());
            req.allow_video_stream_copy = false;
            req.subtitle_stream_index = Some(2);
            req.subtitle_method = Some("Encode".to_owned());
            let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
            let args = plan.arguments.join(" ");
            assert!(
                args.contains("subtitles=f='/media/movie.mkv':si=0"),
                "{codec}: {args}"
            );
            assert!(
                !without_temp_dir(&args).contains("overlay"),
                "{codec}: {args}"
            );
            assert!(!args.contains("-map [v]"), "{codec}: {args}");
            assert_eq!(args.matches(" -vf ").count(), 1, "{codec}: {args}");
        }
    }

    #[tokio::test]
    async fn plan_seek_wraps_text_burn_in_setpts_shift() {
        // A seek restart input-seeks with `-ss`, resetting frame PTS to ~0; the
        // subtitles filter picks cues by PTS, so the chain must shift PTS to
        // the absolute position for the filter and back for the muxer.
        let src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.query_string = "?SubtitleStreamIndex=2".to_owned();
        // Segment 3 of a 3 s playlist starts at 9 s.
        req.current_runtime_ticks = 9 * TICKS_PER_SECOND;
        let plan = p
            .plan(&req, false, Some(3), PlaylistKind::Vod)
            .await
            .unwrap();
        let vf = plan
            .arguments
            .iter()
            .position(|a| a == "-vf")
            .map(|i| plan.arguments[i + 1].as_str())
            .expect("-vf present");
        // 3 segments * 3 s = 9 s shift.
        assert!(
            vf.starts_with(
                "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
                 format=yuv420p,setpts=PTS+9/TB,subtitles="
            ) && vf.ends_with(",setpts=PTS-9/TB"),
            "expected setpts sandwich, got: {vf}"
        );
    }

    /// An [`AttachmentExtractor`] recording the inputs it was asked to
    /// extract every attachment of, and failing when told to.
    #[derive(Default)]
    struct FakeAttachments {
        inputs: std::sync::Mutex<Vec<String>>,
        fail: bool,
    }

    #[async_trait]
    impl ferrofin_traits::media_encoding::AttachmentExtractor for FakeAttachments {
        async fn get_attachment(
            &self,
            _item_id: Uuid,
            _media_source_id: &str,
            _attachment_stream_index: i32,
        ) -> Result<ferrofin_traits::media_encoding::ExtractedAttachment, ServiceError> {
            Err(ServiceError::backend("not used"))
        }
        async fn extract_all_attachments(
            &self,
            input_file: &str,
            _media_source: &MediaSourceInfo,
        ) -> Result<(), ServiceError> {
            self.inputs.lock().unwrap().push(input_file.to_owned());
            if self.fail {
                Err(ServiceError::backend("extraction failed"))
            } else {
                Ok(())
            }
        }
    }

    /// A [`SubtitleEncoder`] resolving every burned subtitle to `path` (or
    /// failing, for the `si=` fallback) and detecting `charset` in every file,
    /// counting the detections.
    struct FakeSubtitles {
        path: Option<String>,
        charset: String,
        detections: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl SubtitleEncoder for FakeSubtitles {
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
            Err(ServiceError::backend("not used"))
        }
        async fn get_subtitle_file_character_set(
            &self,
            _subtitle_stream: &MediaStream,
            _language: &str,
            _media_source: &MediaSourceInfo,
        ) -> Result<String, ServiceError> {
            self.detections
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.charset.clone())
        }
        async fn get_subtitle_file_path(
            &self,
            _subtitle_stream: &MediaStream,
            _media_source: &MediaSourceInfo,
        ) -> Result<String, ServiceError> {
            self.path
                .clone()
                .ok_or_else(|| ServiceError::backend("not extracted"))
        }
        async fn extract_all_extractable_subtitles(
            &self,
            _media_source: &MediaSourceInfo,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_trimmed_subtitles(
            &self,
            _subtitle_stream: &MediaStream,
            _media_source: &MediaSourceInfo,
            _start_time_ticks: i64,
        ) -> Result<ferrofin_traits::media_encoding::TrimmedSubtitle, ServiceError> {
            Err(ServiceError::backend("not used"))
        }
    }

    /// A media source id that is a GUID, so it has an attachment folder.
    const GUID_SOURCE: &str = "0f2c8d1e111122223333444455556666";

    /// The attachment folder the real path manager gives [`GUID_SOURCE`]
    /// under the test planner's data directory (`/data/data`).
    const GUID_FONTS: &str = "/data/data/attachments/0f/0f2c8d1e-1111-2222-3333-444455556666";

    /// `p` extracting through `attachments`, with the real path manager over
    /// the test planner's `/data` root.
    fn with_fake_attachments(
        p: FerrofinStreamStatePlanner,
        attachments: Arc<FakeAttachments>,
    ) -> FerrofinStreamStatePlanner {
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            "/data",
            std::path::PathBuf::from("/data/log"),
            "/config",
            std::path::PathBuf::from("/data/cache"),
            "/web",
        ));
        p.with_attachments(
            attachments,
            Arc::new(ferrofin_core::path_manager::FerrofinPathManager::new(paths)),
        )
    }

    /// `planner` over one GUID-identified source with `streams`, burning
    /// through `subtitles`, extracting attachments through `attachments`.
    fn burning_planner(
        streams: Vec<MediaStream>,
        subtitles: FakeSubtitles,
        attachments: Arc<FakeAttachments>,
    ) -> (FerrofinStreamStatePlanner, Arc<FakeSubtitles>) {
        burning_planner_for(GUID_SOURCE, streams, subtitles, attachments)
    }

    /// [`burning_planner`] over a source with the id `source_id`.
    fn burning_planner_for(
        source_id: &str,
        streams: Vec<MediaStream>,
        subtitles: FakeSubtitles,
        attachments: Arc<FakeAttachments>,
    ) -> (FerrofinStreamStatePlanner, Arc<FakeSubtitles>) {
        let mut p = planner(vec![source(source_id, streams)]);
        let subtitles = Arc::new(subtitles);
        p.subtitles = Arc::clone(&subtitles) as Arc<dyn SubtitleEncoder>;
        (with_fake_attachments(p, attachments), subtitles)
    }

    fn fake_subtitles(path: Option<&str>, charset: &str) -> FakeSubtitles {
        FakeSubtitles {
            path: path.map(str::to_owned),
            charset: charset.to_owned(),
            detections: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn burn_request(index: i32) -> HlsStreamRequest {
        let mut req = request(GUID_SOURCE);
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(index);
        req.subtitle_method = Some("Encode".to_owned());
        req
    }

    /// The `-vf` (software) or `-filter_complex` (hardware) graph.
    fn video_graph(args: &[String]) -> &str {
        args.iter()
            .position(|a| a == "-vf" || a == "-filter_complex")
            .map(|i| args[i + 1].as_str())
            .expect("a video graph")
    }

    /// `GetTextSubtitlesFilter` hands the `subtitles` filter the media
    /// source's attachment folder (`:fontsdir=`, after `alpha`/`sub2video`),
    /// and `TranscodeManager.StartFfMpeg` extracts the file's attachments
    /// there first, so an ASS track's own fonts are used. The extracted
    /// track, and the `si=` fallback, both get it.
    #[rstest::rstest]
    #[case::extracted(
        Some("/data/subtitles/ab/track.ass"),
        "subtitles=f='/data/subtitles/ab/track.ass':fontsdir='"
    )]
    #[case::from_the_media(None, "subtitles=f='/media/movie.mkv':si=0:fontsdir='")]
    #[tokio::test]
    async fn a_burned_text_subtitle_reads_the_fonts_its_file_ships(
        #[case] extracted: Option<&str>,
        #[case] filter: &str,
    ) {
        let attachments = Arc::new(FakeAttachments::default());
        let (p, subtitles) = burning_planner(
            vec![
                video_stream("h264"),
                audio_stream("aac"),
                subtitle_stream("ass", 2),
            ],
            fake_subtitles(extracted, "windows-1251"),
            Arc::clone(&attachments),
        );

        let plan = p
            .plan(&burn_request(2), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        let vf = video_graph(&plan.arguments);
        assert!(vf.contains(&format!("{filter}{GUID_FONTS}'")), "{vf}");
        // An embedded track gets no character set: only an external file can
        // be in a legacy encoding.
        assert!(!vf.contains("charenc"), "{vf}");
        assert_eq!(
            subtitles
                .detections
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(*attachments.inputs.lock().unwrap(), ["/media/movie.mkv"]);
    }

    /// A DVD or Blu-ray rip is read through `{cache}/concat/{id}.concat`, as
    /// `EncodingHelper.GetInputArgument` reads it: written once its first
    /// ffmpeg starts (a playlist build starts none), one `file`/`duration`
    /// pair per file of the primary playlist (`disc` tests the playlists),
    /// and the attachments before a burn-in come from it too
    /// (`TranscodeManager.StartFfMpeg`).
    #[tokio::test]
    async fn a_disc_rip_is_read_through_its_concat_file() {
        let rip = tempfile::tempdir().unwrap();
        let video_ts = rip.path().join("VIDEO_TS");
        std::fs::create_dir_all(&video_ts).unwrap();
        // The menus are left out of the playlist.
        for vob in ["VIDEO_TS.VOB", "VTS_01_0.VOB", "VTS_01_1.VOB"] {
            std::fs::write(video_ts.join(vob), b"").unwrap();
        }
        let mut dvd = source(
            GUID_SOURCE,
            vec![
                video_stream("mpeg2video"),
                audio_stream("ac3"),
                subtitle_stream("ass", 2),
            ],
        );
        dvd.path = Some(rip.path().to_string_lossy().into_owned());
        dvd.video_type = Some(ferrofin_model::entities::VideoType::Dvd);
        let attachments = Arc::new(FakeAttachments::default());
        let mut p = planner(vec![dvd]);
        p.subtitles = Arc::new(fake_subtitles(None, ""));
        let p = with_fake_attachments(p, Arc::clone(&attachments));
        let concat = std::path::Path::new(&p.paths.cache_path())
            .join("concat")
            .join(format!("{GUID_SOURCE}.concat"));

        p.plan(&burn_request(2), false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(!concat.exists(), "a playlist build starts no ffmpeg");

        let plan = p
            .plan(&burn_request(2), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let concat_arg = concat.to_string_lossy().into_owned();
        let input = plan.arguments.iter().position(|a| a == "-f").unwrap();
        assert_eq!(
            plan.arguments[input..input + 6],
            ["-f", "concat", "-safe", "0", "-i", concat_arg.as_str()]
        );
        assert_eq!(*attachments.inputs.lock().unwrap(), [concat_arg]);
        assert_eq!(
            std::fs::read_to_string(&concat).unwrap(),
            format!(
                "file '{}'\nduration 60\n",
                video_ts.join("VTS_01_1.VOB").display()
            )
        );

        // Written once: a later segment reads the file as it is.
        std::fs::write(&concat, "kept").unwrap();
        p.plan(&burn_request(2), false, Some(1), PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&concat).unwrap(), "kept");

        // A rip with nothing to play fails its first ffmpeg start.
        std::fs::remove_file(&concat).unwrap();
        std::fs::remove_file(video_ts.join("VTS_01_1.VOB")).unwrap();
        let Err(err) = p
            .plan(&burn_request(2), false, Some(0), PlaylistKind::Vod)
            .await
        else {
            panic!("a rip with no playable file planned");
        };
        assert!(err.to_string().contains("no playable files"), "{err}");
        assert!(!concat.exists());
    }

    /// The hardware chains build both `subtitles` spellings from the same
    /// filter, so the fonts reach the `alpha`/`sub2video` one too.
    #[tokio::test]
    async fn the_hardware_text_burn_in_reads_the_fonts_too() {
        let attachments = Arc::new(FakeAttachments::default());
        let mut p = nvenc_planner(vec![source(
            GUID_SOURCE,
            vec![
                nvdec_decodable_video_stream(),
                audio_stream("aac"),
                subtitle_stream("ass", 2),
            ],
        )]);
        p.subtitles = Arc::new(fake_subtitles(Some("/data/subtitles/ab/track.ass"), ""));
        let p = with_fake_attachments(p, Arc::clone(&attachments));

        let plan = p
            .plan(&burn_request(2), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        let graph = video_graph(&plan.arguments);
        assert!(
            graph.contains(&format!(
                "subtitles=f='/data/subtitles/ab/track.ass':alpha=1:sub2video=1:fontsdir='{GUID_FONTS}'"
            )),
            "{graph}"
        );
        assert_eq!(*attachments.inputs.lock().unwrap(), ["/media/movie.mkv"]);
    }

    /// An external text file with a language is read in its own character
    /// set (`:charenc=`, after `f=`), as `GetTextSubtitlesFilter` asks the
    /// subtitle encoder. Only for the file the filter actually reads: a file
    /// the encoder converted is UTF-8 already, and one with no language is
    /// never asked about, as upstream skips it.
    #[rstest::rstest]
    #[case::read_as_is(
        Some("/media/movie.ru.srt"),
        Some("rus"),
        "windows-1251",
        Some("windows-1251")
    )]
    #[case::utf8(Some("/media/movie.ru.srt"), Some("rus"), "", None)]
    #[case::converted(
        Some("/data/subtitles/ab/track.srt"),
        Some("rus"),
        "windows-1251",
        None
    )]
    #[case::no_language(Some("/media/movie.ru.srt"), None, "windows-1251", None)]
    #[case::not_resolved(None, Some("rus"), "windows-1251", Some("windows-1251"))]
    #[tokio::test]
    async fn an_external_text_subtitle_is_read_in_its_character_set(
        #[case] resolved: Option<&str>,
        #[case] language: Option<&str>,
        #[case] detected: &str,
        #[case] charenc: Option<&str>,
    ) {
        let external = MediaStream {
            is_external: true,
            path: Some("/media/movie.ru.srt".to_owned()),
            language: language.map(str::to_owned),
            ..subtitle_stream("subrip", 2)
        };
        let (p, subtitles) = burning_planner(
            vec![video_stream("h264"), audio_stream("aac"), external],
            fake_subtitles(resolved, detected),
            Arc::new(FakeAttachments::default()),
        );

        let plan = p
            .plan(&burn_request(2), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        let vf = video_graph(&plan.arguments);
        let read = resolved.unwrap_or("/media/movie.ru.srt");
        let expected = match charenc {
            Some(charset) => format!("subtitles=f='{read}':charenc={charset}:fontsdir="),
            None => format!("subtitles=f='{read}':fontsdir="),
        };
        assert!(vf.contains(&expected), "{vf}");
        let asked = usize::from(language.is_some() && read == "/media/movie.ru.srt");
        assert_eq!(
            subtitles
                .detections
                .load(std::sync::atomic::Ordering::SeqCst),
            asked
        );
    }

    /// `StartFfMpeg` extracts before the ffmpeg it starts: the media file,
    /// then an external `.mks` subtitle (which ships its own fonts), for a
    /// selected subtitle that is burned in or under
    /// `alwaysBurnInSubtitleWhenTranscoding`. A playlist build or a HEAD
    /// request starts no ffmpeg and extracts nothing; nor does a subtitle
    /// the client renders itself.
    #[rstest::rstest]
    #[case::segment(Some(0), false, "Encode", false, &["/media/movie.mkv", "/media/movie.en.mks"])]
    #[case::always_burn_in(Some(0), false, "External", true, &["/media/movie.mkv", "/media/movie.en.mks"])]
    #[case::playlist(None, false, "Encode", false, &[])]
    #[case::head(Some(0), true, "Encode", false, &[])]
    #[case::client_renders_it(Some(0), false, "External", false, &[])]
    #[tokio::test]
    async fn attachments_are_extracted_before_a_burn_in_starts(
        #[case] segment: Option<i32>,
        #[case] head: bool,
        #[case] method: &str,
        #[case] always_burn_in: bool,
        #[case] extracted: &[&str],
    ) {
        let mks = MediaStream {
            is_external: true,
            path: Some("/media/movie.en.mks".to_owned()),
            ..subtitle_stream("ass", 2)
        };
        let attachments = Arc::new(FakeAttachments::default());
        let (p, _) = burning_planner(
            vec![video_stream("h264"), audio_stream("aac"), mks],
            fake_subtitles(Some("/data/subtitles/ab/track.ass"), ""),
            Arc::clone(&attachments),
        );
        let mut req = burn_request(2);
        req.subtitle_method = Some(method.to_owned());
        req.is_head_request = head;
        req.always_burn_in_subtitle_when_transcoding = always_burn_in;

        p.plan(&req, false, segment, PlaylistKind::Vod)
            .await
            .unwrap();

        assert_eq!(*attachments.inputs.lock().unwrap(), extracted);
    }

    /// A progressive stream starts its ffmpeg on the plan too.
    #[tokio::test]
    async fn a_progressive_burn_in_extracts_the_attachments() {
        let attachments = Arc::new(FakeAttachments::default());
        let (p, _) = burning_planner(
            vec![
                video_stream("h264"),
                audio_stream("aac"),
                subtitle_stream("ass", 2),
            ],
            fake_subtitles(Some("/data/subtitles/ab/track.ass"), ""),
            Arc::clone(&attachments),
        );
        let mut req = burn_request(2);
        req.output_container = Some("mkv".to_owned());
        p.plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(*attachments.inputs.lock().unwrap(), ["/media/movie.mkv"]);
    }

    /// Upstream's condition reads the method and the always-burn-in flag only:
    /// a burned-in bitmap extracts too, and so does an always-burn-in request
    /// whose video is copied (nothing is burned in then).
    #[rstest::rstest]
    #[case::bitmap_burn_in(subtitle_stream("PGSSUB", 2), "Encode", true, false)]
    #[case::always_burn_in_copied(subtitle_stream("ass", 2), "External", true, true)]
    #[tokio::test]
    async fn the_extraction_follows_upstreams_condition_not_the_burn_in(
        #[case] sub: MediaStream,
        #[case] method: &str,
        #[case] always_burn_in: bool,
        #[case] copy: bool,
    ) {
        let attachments = Arc::new(FakeAttachments::default());
        let (p, _) = burning_planner(
            vec![video_stream("h264"), audio_stream("aac"), sub],
            fake_subtitles(None, ""),
            Arc::clone(&attachments),
        );
        let mut req = burn_request(2);
        req.subtitle_method = Some(method.to_owned());
        req.always_burn_in_subtitle_when_transcoding = always_burn_in;
        req.allow_video_stream_copy = copy;

        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        assert_eq!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "copy"]),
            copy,
            "{:?}",
            plan.arguments
        );
        assert_eq!(*attachments.inputs.lock().unwrap(), ["/media/movie.mkv"]);
    }

    /// A source whose id is not a GUID (a Live TV stream) has no attachment
    /// folder: the filter names none, and the extractor skips it itself.
    #[tokio::test]
    async fn a_source_without_an_attachment_folder_reads_no_fonts() {
        let attachments = Arc::new(FakeAttachments::default());
        let (p, _) = burning_planner_for(
            "abc",
            vec![
                video_stream("h264"),
                audio_stream("aac"),
                subtitle_stream("ass", 2),
            ],
            fake_subtitles(Some("/data/subtitles/ab/track.ass"), ""),
            Arc::clone(&attachments),
        );
        let mut req = burn_request(2);
        req.media_source_id = Some("abc".to_owned());

        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        let vf = video_graph(&plan.arguments);
        assert!(!vf.contains("fontsdir"), "{vf}");
        assert_eq!(*attachments.inputs.lock().unwrap(), ["/media/movie.mkv"]);
    }

    /// A playlist build starts no ffmpeg, so an external file's character
    /// set is not read for it.
    #[tokio::test]
    async fn a_playlist_build_reads_no_character_set() {
        let external = MediaStream {
            is_external: true,
            path: Some("/media/movie.ru.srt".to_owned()),
            language: Some("rus".to_owned()),
            ..subtitle_stream("subrip", 2)
        };
        let (p, subtitles) = burning_planner(
            vec![video_stream("h264"), audio_stream("aac"), external],
            fake_subtitles(Some("/media/movie.ru.srt"), "windows-1251"),
            Arc::new(FakeAttachments::default()),
        );
        p.plan(&burn_request(2), false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(
            subtitles
                .detections
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    /// A failed extraction fails the plan, as an exception from
    /// `ExtractAllAttachments` fails upstream's `StartFfMpeg`.
    #[tokio::test]
    async fn a_failed_attachment_extraction_fails_the_plan() {
        let attachments = Arc::new(FakeAttachments {
            fail: true,
            ..FakeAttachments::default()
        });
        let (p, _) = burning_planner(
            vec![
                video_stream("h264"),
                audio_stream("aac"),
                subtitle_stream("ass", 2),
            ],
            fake_subtitles(Some("/data/subtitles/ab/track.ass"), ""),
            attachments,
        );
        let Err(error) = p
            .plan(&burn_request(2), false, Some(0), PlaylistKind::Vod)
            .await
        else {
            panic!("the plan must fail with the extraction");
        };
        assert!(matches!(error, ServiceError::Backend(_)), "{error:?}");
    }

    #[tokio::test]
    async fn plan_without_subtitle_index_has_no_burn_filter() {
        let src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        );
        let p = planner(vec![src]);
        let plan = p
            .plan(&request("abc"), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            !plan.arguments.iter().any(|a| a.contains("subtitles=")),
            "no subtitle selected → no burn filter: {:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_honors_non_encode_subtitle_method_no_burn() {
        // A `SubtitleMethod` other than Encode on the URL means the client
        // renders the track itself (external VTT / embedded); burning it in
        // anyway put the same subtitle on screen twice.
        for method in ["Embed", "External", "Hls", "Drop"] {
            let src = source(
                "abc",
                vec![
                    video_stream("hevc"),
                    audio_stream("aac"),
                    subtitle_stream("subrip", 2),
                ],
            );
            let p = planner(vec![src]);
            let mut req = request("abc");
            req.query_string = format!("?SubtitleStreamIndex=2&SubtitleMethod={method}");
            let plan = p
                .plan(&req, false, Some(0), PlaylistKind::Vod)
                .await
                .unwrap();
            assert!(
                !plan.arguments.iter().any(|a| a.contains("subtitles=")),
                "SubtitleMethod={method} must not burn: {:?}",
                plan.arguments
            );
        }
    }

    #[tokio::test]
    async fn plan_explicit_subtitle_method_encode_burns() {
        let src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.query_string = "?SubtitleStreamIndex=2&SubtitleMethod=Encode".to_owned();
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            args.contains("subtitles=f='/media/movie.mkv':si=0"),
            "explicit Encode must burn: {args}"
        );
    }

    /// A progressive transcode that embeds the subtitle (`SubtitleMethod=Embed`)
    /// names the track's codec and marks it default, as
    /// `GetProgressiveVideoFullCommandLine` appends `GetSubtitleEmbedArguments`
    /// after the audio arguments: `copy` when `subtitleCodec` is empty or names
    /// the source codec (ignoring case), else its first entry.
    #[rstest::rstest]
    #[case::bitmap_without_a_codec("PGSSUB", None, "copy")]
    #[case::text_into_another_codec("subrip", Some("ass,srt"), "ass")]
    #[case::the_source_codec_is_copied("subrip", Some("SUBRIP,ass"), "copy")]
    #[case::empty_entries_are_dropped("subrip", Some(",ass"), "ass")]
    #[case::a_blank_list_is_none("subrip", Some(" "), "copy")]
    #[tokio::test]
    async fn progressive_embed_names_the_subtitle_codec_and_default(
        #[case] source_codec: &str,
        #[case] subtitle_codec: Option<&str>,
        #[case] expected: &str,
    ) {
        let src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("aac"),
                subtitle_stream(source_codec, 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.output_container = Some("mkv".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Embed".to_owned());
        req.subtitle_codec = subtitle_codec.map(str::to_owned);
        let plan = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        let args = &plan.arguments;
        let position = |pair: [&str; 2]| {
            args.windows(2)
                .position(|window| window == pair)
                .unwrap_or_else(|| panic!("{pair:?} missing: {args:?}"))
        };
        let map = position(["-map", "0:2"]);
        let codec = position(["-codec:s:0", expected]);
        let disposition = position(["-disposition:s:0", "default"]);
        let audio = args
            .iter()
            .position(|arg| arg == "-c:a")
            .unwrap_or_else(|| panic!("audio args: {args:?}"));
        let output = args.len() - 1;
        assert!(
            map < audio && audio < codec && codec < disposition && disposition < output,
            "map, audio, codec, disposition, output in order: {args:?}"
        );
    }

    /// In an MP4 stream the embed arguments come before the format flags, as
    /// `GetProgressiveVideoFullCommandLine` orders them.
    #[tokio::test]
    async fn progressive_mp4_embed_arguments_precede_the_format() {
        let src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("aac"),
                subtitle_stream("mov_text", 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.output_container = Some("mp4".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.context = Some(ferrofin_model::dlna::EncodingContext::Streaming);
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Embed".to_owned());
        let plan = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        let args = &plan.arguments;
        let position = |pair: [&str; 2]| {
            args.windows(2)
                .position(|window| window == pair)
                .unwrap_or_else(|| panic!("{pair:?} missing: {args:?}"))
        };
        let disposition = position(["-disposition:s:0", "default"]);
        let format = position(["-f", "mp4"]);
        assert!(
            position(["-codec:s:0", "copy"]) < disposition && disposition < format,
            "{args:?}"
        );
        assert_eq!(args.last().map(String::as_str), plan.playlist_path.to_str());
    }

    /// `NormalizeSubtitleEmbed`: a remuxed DVB subtitle is mispositioned, so an
    /// `Embed` of one is burned in (`Encode`) before anything reads the method.
    #[tokio::test]
    async fn an_embedded_dvb_subtitle_is_burned_in() {
        let src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("aac"),
                subtitle_stream("DVBSUB", 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.output_container = Some("mkv".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Embed".to_owned());
        let plan = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(
            plan.state.subtitle_delivery_method,
            SubtitleDeliveryMethod::Encode
        );
        assert!(
            plan.arguments.iter().any(|arg| arg.contains("overlay")),
            "burned in: {:?}",
            plan.arguments
        );
        assert!(
            !plan.arguments.iter().any(|arg| arg.starts_with("-codec:s")),
            "not embedded: {:?}",
            plan.arguments
        );
    }

    /// The burn-in overlay names a Blu-ray source's embedded subtitle by its
    /// ffmpeg index (`GetSubtitleStreamIndexForFfmpeg`): the TrueHD stream
    /// before it, which ffprobe does not list but ffmpeg counts, shifts it by
    /// one.
    #[tokio::test]
    async fn a_blu_ray_subtitle_is_overlaid_by_its_ffmpeg_index() {
        let mut src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("truehd"),
                subtitle_stream("PGSSUB", 2),
            ],
        );
        src.video_type = Some(ferrofin_model::entities::VideoType::BluRay);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        // A playlist build: the source is no real rip, so a started ffmpeg
        // would fail to read its playlist for the concat file.
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("overlay"), "burned in: {args}");
        assert!(args.contains("[0:3]"), "the ffmpeg index, 2 + 1: {args}");
        assert!(!args.contains("[0:2]"), "{args}");
    }

    /// An external subtitle sidecar: `path` beside the movie.
    fn sidecar(codec: &str, index: i32, path: &str) -> MediaStream {
        MediaStream {
            is_external: true,
            supports_external_stream: true,
            path: Some(path.to_owned()),
            ..subtitle_stream(codec, index)
        }
    }

    /// The arguments between the first `-i` and the maps: the inputs that
    /// follow the media file.
    fn inputs_after_the_media(args: &[String]) -> &[String] {
        let first = args.iter().position(|a| a == "-i").expect("-i") + 2;
        let maps = args.iter().position(|a| a == "-map").expect("-map");
        &args[first..maps]
    }

    /// `GetInputArgument` adds a burned-in external bitmap as ffmpeg input 1,
    /// read from its start on the media file's clock (upstream seeks it like
    /// the media file) and decoded onto its own canvas, and the
    /// overlay reads its first stream there. Without the input, ffmpeg refused
    /// the overlay's `[1:0]` and the playback never started.
    #[rstest::rstest]
    #[case::software(false)]
    #[case::nvenc(true)]
    #[tokio::test]
    async fn a_burned_in_external_bitmap_is_input_1(#[case] hardware: bool) {
        let mut sup = sidecar("PGSSUB", 2, "/media/movie.en.sup");
        sup.width = Some(1920);
        sup.height = Some(1080);
        let (video, p): (_, fn(Vec<MediaSourceInfo>) -> FerrofinStreamStatePlanner) = if hardware {
            (nvdec_decodable_video_stream(), nvenc_planner)
        } else {
            (video_stream("h264"), planner)
        };
        let p = p(vec![source("abc", vec![video, audio_stream("aac"), sup])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        req.current_runtime_ticks = 9 * TICKS_PER_SECOND;

        let plan = p
            .plan(&req, false, Some(3), PlaylistKind::Vod)
            .await
            .unwrap();

        let args = &plan.arguments;
        // The NVENC probe reports ffmpeg 7.0.1, which takes `-isync`: the
        // sidecar is then read from its start on the movie's clock. The plain
        // probe reports no version, so no `-isync`: the bitmap is read from its
        // start on its own timestamps, moved back by the seek (gl-929).
        let timing: &[&str] = if hardware {
            &["-canvas_size", "1920x1080", "-isync", "0"]
        } else {
            &[
                "-canvas_size",
                "1920x1080",
                "-seek_timestamp",
                "1",
                "-itsoffset",
                "-90000000",
            ]
        };
        let expected: Vec<&str> = ["-analyzeduration", "200M", "-probesize", "1G"]
            .into_iter()
            .chain(timing.iter().copied())
            .chain(["-i", "file:/media/movie.en.sup"])
            // `GetInputArgument` ends behind the hardware decoder's inputs.
            .chain(hardware.then_some("-noautoscale"))
            .collect();
        assert_eq!(inputs_after_the_media(args), expected, "{args:?}");
        let joined = args.join(" ");
        assert!(joined.contains("[1:0]"), "{joined}");
        assert!(joined.contains("-map 1:0 -sn"), "{joined}");
    }

    /// An external track embedded into a progressive MKV is input 1, mapped
    /// as `1:0`, text or bitmap alike (upstream PR 16448's StreamBuilder and
    /// map halves were ported; this is the input half).
    ///
    /// With no version probed (no `-isync`), a bitmap one is read on its own
    /// timestamps (gl-929); a text one, which has no start time, as upstream.
    #[rstest::rstest]
    #[case::srt("srt", "/media/movie.en.srt", &[])]
    #[case::pgs("PGSSUB", "/media/movie.en.sup", &["-seek_timestamp", "1"])]
    #[tokio::test]
    async fn an_embedded_external_track_is_input_1(
        #[case] codec: &str,
        #[case] path: &str,
        #[case] timing: &[&str],
    ) {
        let src = source(
            "abc",
            vec![
                video_stream("h264"),
                audio_stream("aac"),
                sidecar(codec, 2, path),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.output_container = Some("mkv".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Embed".to_owned());

        let plan = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();

        let args = &plan.arguments;
        let input = format!("file:{path}");
        let expected: Vec<&str> = ["-analyzeduration", "200M", "-probesize", "1G"]
            .into_iter()
            .chain(timing.iter().copied())
            .chain(["-i", input.as_str()])
            .collect();
        assert_eq!(inputs_after_the_media(args), expected, "{args:?}");
        assert!(args.join(" ").contains("-map 1:0 "), "{args:?}");
    }

    /// A progressive stream that starts mid-file reads its embedded bitmap
    /// sidecar from the sidecar's start, on every ffmpeg (gl-1200): synced to
    /// the movie's clock where `-isync` exists (5.1), on its own timestamps
    /// moved back by the seek where it does not (gl-929). Only the movie is
    /// seeked. Seeked as well, the sidecar's seek landed past the start by its
    /// first cue's time and inside a display set, which lost that subtitle.
    #[rstest::rstest]
    #[case::from_5_1(Some((5, 1)), &["-isync", "0"])]
    #[case::release(Some((8, 1)), &["-isync", "0"])]
    #[case::on_5_0(Some((5, 0)), &["-seek_timestamp", "1", "-itsoffset", "-90000000"])]
    #[case::unknown_version(None, &["-seek_timestamp", "1", "-itsoffset", "-90000000"])]
    #[tokio::test]
    async fn a_seeked_embedded_bitmap_sidecar_is_read_from_its_start(
        #[case] version: Option<(i32, i32)>,
        #[case] timing: &[&str],
    ) {
        let mut capabilities = FfmpegCapabilities::builder();
        if let Some((major, minor)) = version {
            capabilities = capabilities.ffmpeg_version(FfmpegVersion::new(major, minor));
        }
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![
                        video_stream("h264"),
                        audio_stream("aac"),
                        sidecar("PGSSUB", 2, "/media/movie.en.sup"),
                    ],
                )],
                live_streams: HashMap::new(),
            }),
            capabilities.build(),
            EncodingOptions::default(),
        );
        let mut req = request("abc");
        req.output_container = Some("mkv".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Embed".to_owned());
        req.start_time_ticks = Some(9 * TICKS_PER_SECOND);

        let plan = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();

        let args = &plan.arguments;
        let expected: Vec<&str> = ["-analyzeduration", "200M", "-probesize", "1G"]
            .into_iter()
            .chain(timing.iter().copied())
            .chain(["-i", "file:/media/movie.en.sup"])
            .collect();
        assert_eq!(inputs_after_the_media(args), expected, "{args:?}");
        assert_eq!(
            args.iter().filter(|arg| *arg == "-ss").count(),
            1,
            "only the movie seeks: {args:?}"
        );
    }

    /// The embedded-sidecar trim from ffmpeg 5.1: elapsed cues dropped, the
    /// one on screen at the start started there.
    const FILTER_EVENTS: &[&str] = &[
        "-bsf:s:0",
        "noise=drop='lt(pts\\,0)*lte(pts+duration\\,0)',setts=pts='max(PTS\\,0)':dts='max(DTS\\,0)':duration='DURATION+min(PTS\\,0)'",
    ];
    /// The embedded-sidecar trim on ffmpeg 5.0.
    const NOISE_DROP: &[&str] = &["-bsf:s:0", "noise=drop='lt(pts\\,0)'"];
    /// The embedded-sidecar trim before ffmpeg 5.0.
    const COPY_PRIOR: &[&str] = &["-copypriorss:s:0", "0"];

    /// A progressive stream that starts mid-file drops the cues its embedded
    /// sidecar brings from before the start (gl-930): the sidecar's seek can
    /// keep a cue already over, whose negative timestamp made the muxer start
    /// every stream late. From ffmpeg 5.1 the cues are trimmed as upstream's
    /// `FilterEvents` trims them, for a copied or a converted track. Before,
    /// the job reads a copy of the sidecar the server cut to the start
    /// (gl-1199, `a_seeked_progressive_embed_reads_a_text_sidecar_cut_to_the_start`);
    /// when that copy cannot be made (this planner's subtitle encoder fails),
    /// 5.0 drops every cue before the start with the `noise` filter and an
    /// older or unread version gets `-copypriorss`, for a copied track. The
    /// options follow the embed arguments, ahead of the output. Nothing without
    /// a seek, and nothing for a track inside the media file, whose seek keeps
    /// no such cue.
    #[rstest::rstest]
    #[case::from_5_1(Some((5, 1)), Some(9), true, None, FILTER_EVENTS)]
    #[case::converted(Some((8, 1)), Some(9), true, Some("ass"), FILTER_EVENTS)]
    #[case::on_5_0_without_a_copy(Some((5, 0)), Some(9), true, None, NOISE_DROP)]
    #[case::before_5_0_without_a_copy(Some((4, 4)), Some(9), true, None, COPY_PRIOR)]
    #[case::unknown_version_without_a_copy(None, Some(9), true, None, COPY_PRIOR)]
    #[case::no_seek(Some((8, 1)), None, true, None, &[])]
    #[case::internal_track(Some((8, 1)), Some(9), false, None, &[])]
    #[tokio::test]
    async fn a_seeked_progressive_embed_drops_the_sidecar_cues_before_the_start(
        #[case] version: Option<(i32, i32)>,
        #[case] start_secs: Option<i64>,
        #[case] external: bool,
        #[case] subtitle_codec: Option<&str>,
        #[case] expected: &[&str],
    ) {
        let sub = if external {
            sidecar("subrip", 2, "/media/movie.en.srt")
        } else {
            subtitle_stream("subrip", 2)
        };
        let mut capabilities = FfmpegCapabilities::builder();
        if let Some((major, minor)) = version {
            capabilities = capabilities.ffmpeg_version(FfmpegVersion::new(major, minor));
        }
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![video_stream("hevc"), audio_stream("aac"), sub],
                )],
                live_streams: HashMap::new(),
            }),
            capabilities.build(),
            EncodingOptions::default(),
        );
        let mut req = request("abc");
        req.output_container = Some("mkv".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Embed".to_owned());
        req.subtitle_codec = subtitle_codec.map(str::to_owned);
        req.start_time_ticks = start_secs.map(|secs| secs * TICKS_PER_SECOND);

        let plan = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();

        let args = &plan.arguments;
        let disposition = args
            .windows(2)
            .position(|w| w == ["-disposition:s:0", "default"])
            .unwrap_or_else(|| panic!("embedded: {args:?}"));
        // Between the embed arguments and `-y <output>`.
        assert_eq!(&args[disposition + 2..args.len() - 2], expected, "{args:?}");
        let trims = args
            .iter()
            .filter(|arg| arg.starts_with("-bsf:s") || arg.starts_with("-copypriorss"))
            .count();
        assert_eq!(trims, expected.len() / 2, "{args:?}");
    }

    /// A [`SubtitleEncoder`] that cuts every track to its start as `format`
    /// (or fails, when `format` is `None`), recording each start it was
    /// asked for.
    struct CuttingSubtitles {
        format: Option<&'static str>,
        starts: std::sync::Mutex<Vec<i64>>,
    }

    /// The SubRip a [`CuttingSubtitles`] writes.
    const CUT_SRT: &[u8] = b"1\r\n00:00:00,000 --> 00:00:02,000\r\non screen\r\n\r\n";

    #[async_trait]
    impl SubtitleEncoder for CuttingSubtitles {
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
            Err(ServiceError::backend("not used"))
        }
        async fn get_subtitle_file_character_set(
            &self,
            _subtitle_stream: &MediaStream,
            _language: &str,
            _media_source: &MediaSourceInfo,
        ) -> Result<String, ServiceError> {
            Err(ServiceError::backend("not used"))
        }
        async fn get_subtitle_file_path(
            &self,
            _subtitle_stream: &MediaStream,
            _media_source: &MediaSourceInfo,
        ) -> Result<String, ServiceError> {
            Err(ServiceError::backend("not used"))
        }
        async fn extract_all_extractable_subtitles(
            &self,
            _media_source: &MediaSourceInfo,
        ) -> Result<(), ServiceError> {
            Err(ServiceError::backend("not used"))
        }
        async fn get_trimmed_subtitles(
            &self,
            subtitle_stream: &MediaStream,
            _media_source: &MediaSourceInfo,
            start_time_ticks: i64,
        ) -> Result<ferrofin_traits::media_encoding::TrimmedSubtitle, ServiceError> {
            assert_eq!(subtitle_stream.path.as_deref(), Some("/media/movie.en.srt"));
            self.starts.lock().unwrap().push(start_time_ticks);
            self.format
                .map(|format| ferrofin_traits::media_encoding::TrimmedSubtitle {
                    format: format.to_owned(),
                    data: CUT_SRT.to_vec(),
                })
                .ok_or_else(|| ServiceError::backend("unreadable sidecar"))
        }
    }

    /// A progressive planner over a movie with an external `.srt` (index 2)
    /// on an ffmpeg of `version`, cutting through `subtitles`.
    fn cutting_planner(
        version: Option<(i32, i32)>,
        subtitles: Arc<CuttingSubtitles>,
    ) -> FerrofinStreamStatePlanner {
        let mut capabilities = FfmpegCapabilities::builder();
        if let Some((major, minor)) = version {
            capabilities = capabilities.ffmpeg_version(FfmpegVersion::new(major, minor));
        }
        let mut p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![
                        video_stream("hevc"),
                        audio_stream("aac"),
                        sidecar("subrip", 2, "/media/movie.en.srt"),
                    ],
                )],
                live_streams: HashMap::new(),
            }),
            capabilities.build(),
            EncodingOptions::default(),
        );
        p.subtitles = subtitles as Arc<dyn SubtitleEncoder>;
        p
    }

    /// A progressive `.mkv` request from `start_secs` embedding the sidecar,
    /// converted to `subtitle_codec` when one is named.
    fn embed_request(start_secs: i64, subtitle_codec: Option<&str>) -> HlsStreamRequest {
        let mut req = request("abc");
        req.output_container = Some("mkv".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Embed".to_owned());
        req.subtitle_codec = subtitle_codec.map(str::to_owned);
        req.start_time_ticks = Some(start_secs * TICKS_PER_SECOND);
        req
    }

    /// Before ffmpeg 5.1, or with a version the server cannot read, a
    /// progressive stream that starts mid-file embeds a copy of its text
    /// sidecar the server cut to the start (gl-1199): there the output trim
    /// drops the cue on screen at the start, and before 5.0 a track converted
    /// to another codec started every stream late. The copy is written beside
    /// the output under its stem, so the job's teardown deletes it, and read
    /// in the sidecar's place, unseeked, as the only stream of input 1, with
    /// no output trim; the codec stays the embed's.
    #[rstest::rstest]
    #[case::on_5_0(Some((5, 0)), None, "copy")]
    #[case::before_5_0(Some((4, 4)), None, "copy")]
    #[case::converted_before_5_0(Some((4, 4)), Some("ass"), "ass")]
    #[case::unknown_version(None, Some("mov_text"), "mov_text")]
    #[tokio::test]
    async fn a_seeked_progressive_embed_reads_a_text_sidecar_cut_to_the_start(
        #[case] version: Option<(i32, i32)>,
        #[case] subtitle_codec: Option<&str>,
        #[case] codec: &str,
    ) {
        let subtitles = Arc::new(CuttingSubtitles {
            format: Some("srt"),
            starts: std::sync::Mutex::new(Vec::new()),
        });
        let p = cutting_planner(version, Arc::clone(&subtitles));

        let plan = p
            .plan(
                &embed_request(9, subtitle_codec),
                false,
                None,
                PlaylistKind::Progressive,
            )
            .await
            .unwrap();

        assert_eq!(*subtitles.starts.lock().unwrap(), [9 * TICKS_PER_SECOND]);
        let stem = plan.playlist_path.file_stem().unwrap().to_string_lossy();
        let copy = plan
            .playlist_path
            .with_file_name(format!("{stem}.90000000.srt"));
        assert_eq!(std::fs::read(&copy).unwrap(), CUT_SRT);
        assert_eq!(
            plan.state.trimmed_subtitle_path.as_deref(),
            Some(copy.as_path())
        );
        let args = &plan.arguments;
        assert_eq!(
            inputs_after_the_media(args),
            [
                "-analyzeduration".to_owned(),
                "200M".to_owned(),
                "-probesize".to_owned(),
                "1G".to_owned(),
                "-i".to_owned(),
                format!("file:{}", copy.display()),
            ],
            "{args:?}"
        );
        assert_eq!(
            args.iter().filter(|arg| *arg == "-ss").count(),
            1,
            "only the movie seeks: {args:?}"
        );
        assert!(args.windows(2).any(|w| w == ["-map", "1:0"]), "{args:?}");
        let disposition = args
            .windows(2)
            .position(|w| w == ["-disposition:s:0", "default"])
            .unwrap_or_else(|| panic!("embedded: {args:?}"));
        assert_eq!(args[disposition - 2..disposition], ["-codec:s:0", codec]);
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("-bsf:s") || arg.starts_with("-copypriorss")),
            "no output trim: {args:?}"
        );
    }

    /// From ffmpeg 5.1 the output trim cuts the seeked sidecar as
    /// `FilterEvents` does, a HEAD request starts no ffmpeg, and a stream from
    /// the start has nothing to cut: none of them asks for a copy.
    #[rstest::rstest]
    #[case::from_5_1(Some((5, 1)), 9, false)]
    #[case::head_request(Some((4, 4)), 9, true)]
    #[case::from_the_start(Some((4, 4)), 0, false)]
    #[tokio::test]
    async fn no_copy_is_cut_where_ffmpeg_reads_the_sidecar_itself(
        #[case] version: Option<(i32, i32)>,
        #[case] start_secs: i64,
        #[case] head: bool,
    ) {
        let subtitles = Arc::new(CuttingSubtitles {
            format: Some("srt"),
            starts: std::sync::Mutex::new(Vec::new()),
        });
        let p = cutting_planner(version, Arc::clone(&subtitles));
        let mut req = embed_request(start_secs, None);
        req.is_head_request = head;

        let plan = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();

        assert!(subtitles.starts.lock().unwrap().is_empty());
        assert_eq!(plan.state.trimmed_subtitle_path, None);
        let inputs = inputs_after_the_media(&plan.arguments);
        assert_eq!(
            inputs.last().map(String::as_str),
            Some("file:/media/movie.en.srt"),
            "{inputs:?}"
        );
    }

    /// The copy lives as long as its job: the teardown deletes every file of
    /// the transcode directory whose name holds the output's stem
    /// (`DeleteHlsPartialStreamFiles`'s rule, which a killed job runs).
    #[tokio::test]
    async fn the_job_teardown_deletes_the_copy() {
        use ferrofin_mediaencoding::FileCleaner as _;
        let subtitles = Arc::new(CuttingSubtitles {
            format: Some("srt"),
            starts: std::sync::Mutex::new(Vec::new()),
        });
        let p = cutting_planner(Some((4, 4)), subtitles);

        let plan = p
            .plan(
                &embed_request(9, None),
                false,
                None,
                PlaylistKind::Progressive,
            )
            .await
            .unwrap();

        let copy = plan.state.trimmed_subtitle_path.clone().expect("a copy");
        assert!(copy.is_file(), "{}", copy.display());
        let stem = plan.playlist_path.file_stem().unwrap().to_string_lossy();
        ferrofin_mediaencoding::FsFileCleaner
            .delete_partial_stream_files(plan.playlist_path.parent().unwrap(), &stem)
            .expect("the job's files deleted");
        assert!(!copy.exists(), "{}", copy.display());
    }

    /// A request that finds the job's output already there joins the job
    /// writing it and starts no ffmpeg, so it makes no copy (and logs no
    /// failure per request when the sidecar cannot be cut).
    #[tokio::test]
    async fn a_request_joining_a_running_job_cuts_no_copy() {
        let subtitles = Arc::new(CuttingSubtitles {
            format: Some("srt"),
            starts: std::sync::Mutex::new(Vec::new()),
        });
        let p = cutting_planner(Some((4, 4)), Arc::clone(&subtitles));
        let first = p
            .plan(
                &embed_request(9, None),
                false,
                None,
                PlaylistKind::Progressive,
            )
            .await
            .unwrap();
        std::fs::write(&first.playlist_path, b"the job's output").unwrap();

        let second = p
            .plan(
                &embed_request(9, None),
                false,
                None,
                PlaylistKind::Progressive,
            )
            .await
            .unwrap();

        assert_eq!(second.playlist_path, first.playlist_path);
        assert_eq!(subtitles.starts.lock().unwrap().len(), 1);
        assert_eq!(second.state.trimmed_subtitle_path, None);
    }

    /// A copy that cannot be written leaves no partial file behind and the
    /// sidecar is read as it is. Here a directory holds the copy's name, so
    /// the rename into place fails.
    #[tokio::test]
    async fn a_copy_that_cannot_be_written_is_read_as_the_sidecar() {
        let subtitles = Arc::new(CuttingSubtitles {
            format: Some("srt"),
            starts: std::sync::Mutex::new(Vec::new()),
        });
        let p = cutting_planner(Some((4, 4)), Arc::clone(&subtitles));
        // A HEAD request names the output without making a copy.
        let mut head = embed_request(9, None);
        head.is_head_request = true;
        let output = p
            .plan(&head, false, None, PlaylistKind::Progressive)
            .await
            .unwrap()
            .playlist_path;
        let stem = output.file_stem().unwrap().to_string_lossy().into_owned();
        let blocked = output.with_file_name(format!("{stem}.90000000.srt"));
        std::fs::create_dir(&blocked).unwrap();

        let plan = p
            .plan(
                &embed_request(9, None),
                false,
                None,
                PlaylistKind::Progressive,
            )
            .await
            .unwrap();

        assert_eq!(plan.state.trimmed_subtitle_path, None);
        assert!(
            plan.arguments
                .iter()
                .any(|arg| arg == "file:/media/movie.en.srt"),
            "{:?}",
            plan.arguments
        );
        let leftovers: Vec<_> = std::fs::read_dir(output.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".partial"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// A sidecar the encoder cannot cut (unreadable, unparsable) is read as it
    /// is, seeked, with the output trim the ffmpeg has, as before gl-1199; and
    /// with the configured `FFmpeg:analyzeduration` / `FFmpeg:probesize`
    /// (gl-734).
    #[tokio::test]
    async fn a_sidecar_that_cannot_be_cut_is_read_as_it_is() {
        let subtitles = Arc::new(CuttingSubtitles {
            format: None,
            starts: std::sync::Mutex::new(Vec::new()),
        });
        let p = cutting_planner(Some((4, 4)), Arc::clone(&subtitles)).with_input_analysis(
            InputAnalysis {
                analyze_duration: "8M".parse().unwrap(),
                probe_size: "32M".parse().unwrap(),
            },
        );

        let plan = p
            .plan(
                &embed_request(9, None),
                false,
                None,
                PlaylistKind::Progressive,
            )
            .await
            .unwrap();

        assert_eq!(*subtitles.starts.lock().unwrap(), [9 * TICKS_PER_SECOND]);
        assert_eq!(plan.state.trimmed_subtitle_path, None);
        let args = &plan.arguments;
        assert_eq!(
            inputs_after_the_media(args),
            [
                "-analyzeduration",
                "8M",
                "-probesize",
                "32M",
                "-ss",
                "90000000",
                "-i",
                "file:/media/movie.en.srt",
            ],
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["-copypriorss:s:0", "0"]),
            "{args:?}"
        );
    }

    /// An external audio track selected for a transcode is the next input.
    #[tokio::test]
    async fn a_selected_external_audio_track_is_input_1() {
        let commentary = MediaStream {
            index: 2,
            is_external: true,
            path: Some("/media/movie.commentary.mka".to_owned()),
            ..audio_stream("aac")
        };
        let src = source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac"), commentary],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.audio_stream_index = Some(2);

        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        let args = &plan.arguments;
        assert_eq!(
            inputs_after_the_media(args),
            ["-i", "/media/movie.commentary.mka"],
            "{args:?}"
        );
        assert!(args.windows(2).any(|w| w == ["-map", "1:0"]), "{args:?}");
    }

    /// Upstream appends the embed arguments to the progressive command only.
    #[tokio::test]
    async fn hls_never_gets_subtitle_embed_arguments() {
        let src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.query_string = "?SubtitleStreamIndex=2&SubtitleMethod=Embed".to_owned();
        req.subtitle_codec = Some("ass".to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(
            plan.state.subtitle_delivery_method,
            SubtitleDeliveryMethod::Embed
        );
        assert_eq!(plan.state.supported_subtitle_codecs, ["ass"]);
        assert!(
            !plan
                .arguments
                .iter()
                .any(|arg| arg.starts_with("-codec:s") || arg.starts_with("-disposition")),
            "{:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_always_burn_in_burns_a_transcoded_video_whatever_the_method() {
        // `ShouldEncodeSubtitle`: `alwaysBurnInSubtitleWhenTranscoding` burns
        // the selected track into any video that is not stream-copied, even
        // when the negotiated method is External.
        let src = source(
            "abc",
            vec![
                video_stream("hevc"),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.query_string = "?SubtitleStreamIndex=2&SubtitleMethod=External".to_owned();
        req.always_burn_in_subtitle_when_transcoding = true;
        req.allow_video_stream_copy = false;
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            args.contains("subtitles=f='/media/movie.mkv':si=0"),
            "always-burn-in must burn a transcoded video: {args}"
        );

        // A stream-copied video cannot take a filter, so the flag yields.
        req.video_codec = Some("hevc".to_owned());
        req.allow_video_stream_copy = true;
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            plan.arguments.windows(2).any(|a| a == ["-c:v", "copy"]),
            "the video is copied: {:?}",
            plan.arguments
        );
        assert!(
            !plan.arguments.iter().any(|a| a.contains("subtitles=")),
            "a copied video is never burned: {:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_ignores_always_burn_in_outside_video_hls() {
        // Upstream binds the flag on the video HLS routes only; the
        // progressive stream routes leave it false.
        let root = tempfile::tempdir().unwrap();
        let (planner, _) = planner_with_persisted_encoding(
            vec![source(
                "abc",
                vec![
                    video_stream("hevc"),
                    audio_stream("aac"),
                    subtitle_stream("subrip", 2),
                ],
            )],
            root.path(),
        )
        .await;
        let mut req = request("abc");
        req.output_container = Some("mp4".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.query_string = "?SubtitleStreamIndex=2&SubtitleMethod=External".to_owned();
        req.always_burn_in_subtitle_when_transcoding = true;
        let plan = planner
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert!(
            !plan.arguments.iter().any(|a| a.contains("subtitles=")),
            "progressive must not burn: {:?}",
            plan.arguments
        );
    }

    #[test]
    fn output_id_keys_on_always_burn_in() {
        let mut req = request("abc");
        req.query_string = "?SubtitleStreamIndex=2&SubtitleMethod=External".to_owned();
        let external = output_id(&req, "ts", false);
        req.always_burn_in_subtitle_when_transcoding = true;
        assert_ne!(
            external,
            output_id(&req, "ts", false),
            "burn vs no-burn must not share cache files"
        );
    }

    #[test]
    fn output_id_keys_on_subtitle_method() {
        let mut req = request("abc");
        req.query_string = "?SubtitleStreamIndex=2&SubtitleMethod=Encode".to_owned();
        let encode = output_id(&req, "ts", false);
        req.query_string = "?SubtitleStreamIndex=2&SubtitleMethod=Embed".to_owned();
        let embed = output_id(&req, "ts", false);
        assert_ne!(encode, embed, "burn vs no-burn must not share cache files");
    }

    /// The legacy `params` key sets the fields only, so a track or a method
    /// chosen there names another output, and one the raw query also carries
    /// names the output it always did.
    #[test]
    fn output_id_keys_on_the_subtitle_fields() {
        let mut req = request("abc");
        req.query_string = "?params=x".to_owned();
        let none = output_id(&req, "ts", false);
        req.subtitle_stream_index = Some(2);
        let track = output_id(&req, "ts", false);
        req.subtitle_method = Some("Embed".to_owned());
        let embed = output_id(&req, "ts", false);
        assert_ne!(none, track);
        assert_ne!(track, embed);

        let mut raw = request("abc");
        raw.query_string = "?SubtitleStreamIndex=2&SubtitleMethod=Embed".to_owned();
        let from_query = output_id(&raw, "ts", false);
        raw.subtitle_stream_index = Some(2);
        raw.subtitle_method = Some("Embed".to_owned());
        assert_eq!(output_id(&raw, "ts", false), from_query);
    }

    #[test]
    fn escape_subtitle_filter_path_escapes_metacharacters() {
        // Port of `MediaEncoder.EscapeSubtitleFilterPath` oracle values.
        assert_eq!(escape_subtitle_filter_path("/a/b.mkv"), "/a/b.mkv");
        assert_eq!(escape_subtitle_filter_path("C:\\a.mkv"), "C\\:/a.mkv");
        assert_eq!(escape_subtitle_filter_path("/a's.mkv"), "/a'\\\\\\''s.mkv");
    }

    #[tokio::test]
    async fn plan_fmp4_hevc_gets_hvc1_tag_and_init_segment() {
        // A hevc source delivered as fMP4 (mp4) must carry `-tag:v:0 hvc1` (so
        // browser MSE can decode HEVC) and a `-hls_fmp4_init_filename` (the
        // `#EXT-X-MAP` init segment). Its segments are `.mp4`, matching the
        // playlist — an earlier `.m4s` here made every fMP4 segment 404.
        let src = source("abc", vec![video_stream("hevc"), audio_stream("eac3")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.segment_container = Some("mp4".to_owned());
        req.video_codec = Some("hevc".to_owned()); // client supports hevc → copy
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "copy"]),
            "{:?}",
            plan.arguments
        );
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-tag:v:0", "hvc1"]),
            "hevc fMP4 needs the hvc1 tag: {:?}",
            plan.arguments
        );
        assert!(
            plan.arguments
                .windows(2)
                .any(|w| w == ["-hls_segment_type", "fmp4"]),
            "{:?}",
            plan.arguments
        );
        assert!(
            plan.arguments
                .iter()
                .any(|a| a == "-hls_fmp4_init_filename"),
            "fMP4 needs an init segment: {:?}",
            plan.arguments
        );
        assert!(
            plan.arguments.iter().any(|a| a.ends_with("%d.mp4")),
            "fMP4 segments are .mp4: {:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_ts_hevc_gets_no_hvc1_tag() {
        // The `hvc1` tag is an fMP4 concept; the TS path must not emit it (it
        // would break the mpegts mux) — h264/SDR content stays on TS unchanged.
        let src = source("abc", vec![video_stream("hevc"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc"); // segment_container defaults to "ts"
        req.video_codec = Some("hevc".to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            !plan.arguments.iter().any(|a| a == "-tag:v:0"),
            "TS must not carry the hvc1 tag: {:?}",
            plan.arguments
        );
        assert!(
            !plan
                .arguments
                .iter()
                .any(|a| a == "-hls_fmp4_init_filename")
        );
    }

    /// `DynamicHlsController.GetCommandLineArguments` (v12.2, :1610-1617; PR
    /// 17501): fMP4 HLS with video carries `movflags=+frag_discont+skip_sidx`
    /// as `-hls_segment_options`, or as `-hls_ts_options` on ffmpeg older than
    /// 5.0 (`_minFFmpegHlsSegmentOptions`) and when the version is unknown (a
    /// null `EncoderVersion` compares below 5.0). Audio-only output, a source
    /// without video and MPEG-TS segments get neither.
    #[rstest::rstest]
    #[case::fmp4_video(Some((7, 1)), "mp4", false, true, Some("-hls_segment_options"))]
    #[case::fmp4_video_on_5_0(Some((5, 0)), "mp4", false, true, Some("-hls_segment_options"))]
    #[case::fmp4_video_before_5_0(Some((4, 4)), "mp4", false, true, Some("-hls_ts_options"))]
    #[case::fmp4_video_unknown_version(None, "mp4", false, true, Some("-hls_ts_options"))]
    #[case::fmp4_audio_request(Some((7, 1)), "mp4", true, true, None)]
    #[case::fmp4_source_without_video(Some((7, 1)), "mp4", false, false, None)]
    #[case::mpegts_video(Some((7, 1)), "ts", false, true, None)]
    #[tokio::test]
    async fn fmp4_video_segments_carry_frag_discont_and_skip_sidx(
        #[case] version: Option<(i32, i32)>,
        #[case] segment_container: &str,
        #[case] is_audio: bool,
        #[case] has_video: bool,
        #[case] option: Option<&str>,
    ) {
        use ferrofin_mediaencoding::encoder::FfmpegVersion;

        let mut streams = vec![audio_stream("aac")];
        if has_video {
            streams.insert(0, video_stream("h264"));
        }
        let mut capabilities = FfmpegCapabilities::builder();
        if let Some((major, minor)) = version {
            capabilities = capabilities.ffmpeg_version(FfmpegVersion::new(major, minor));
        }
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", streams)],
                live_streams: HashMap::new(),
            }),
            capabilities.build(),
            EncodingOptions::default(),
        );
        let mut req = request("abc");
        req.segment_container = Some(segment_container.to_owned());
        let plan = p
            .plan(&req, is_audio, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        let found: Vec<_> = plan
            .arguments
            .windows(2)
            .filter(|w| w[0] == "-hls_segment_options" || w[0] == "-hls_ts_options")
            .map(|w| (w[0].as_str(), w[1].as_str()))
            .collect();
        let expected: Vec<_> = option
            .map(|name| (name, "movflags=+frag_discont+skip_sidx"))
            .into_iter()
            .collect();
        assert_eq!(found, expected, "{:?}", plan.arguments);
    }

    #[tokio::test]
    async fn plan_transcodes_h264_to_libx264_when_no_supported_codecs() {
        // Default request: video codec defaults to h264, supported list is the
        // requested target, so an h264 source can copy... unless we force a
        // transcode by requesting a codec the source doesn't have.
        let src = source("abc", vec![video_stream("mpeg4"), audio_stream("mp3")]);
        let p = planner(vec![src]);
        let plan = p
            .plan(&request("abc"), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        // Source is mpeg4, target defaults to h264 → not copyable → libx264.
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "libx264"]),
            "{:?}",
            plan.arguments
        );
        assert!(!plan.is_remuxing_video);
        // Audio target defaults to aac, source is mp3 → transcode to aac.
        assert!(plan.arguments.windows(2).any(|w| w == ["-c:a", "aac"]));
    }

    #[tokio::test]
    async fn plan_resolves_codec_preference_list_to_single_codec() {
        // The client sends comma-delimited preference lists. The source is hevc
        // (in the video list → copy) with eac3 audio (NOT in the audio list →
        // transcode to the first listed codec, aac). The raw list must never
        // reach ffmpeg's `-c:v`/`-c:a` (an invalid encoder name fails the job).
        let src = source("abc", vec![video_stream("hevc"), audio_stream("eac3")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264,hevc,vp9,av1".to_owned());
        req.audio_codec = Some("aac,mp3,mp2,opus,flac,vorbis".to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();

        // hevc is supported → copy video; eac3 unsupported → transcode to aac.
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "copy"]),
            "hevc source the client supports must copy: {:?}",
            plan.arguments
        );
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:a", "aac"]),
            "eac3 the client can't play must transcode to aac: {:?}",
            plan.arguments
        );
        // No argv token is a comma-joined codec list.
        assert!(
            !plan.arguments.iter().any(|a| a.contains(',')),
            "no codec-list token may reach ffmpeg: {:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_copies_matching_codec() {
        // Request video_codec=copy → declares the source codec supported → copy.
        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("copy".to_owned());
        req.audio_codec = Some("copy".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(plan.is_remuxing_video);
        assert!(plan.arguments.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(plan.arguments.windows(2).any(|w| w == ["-c:a", "copy"]));
    }

    #[tokio::test]
    async fn plan_honors_the_requested_segment_length() {
        // `StreamState.SegmentLength`: an explicit request value wins. This was
        // gated on `encoding_thread_count >= 0`, which defaults to -1 — so the
        // negotiated length was dropped on every default install and a 6s
        // profile silently got 3s segments (double the playlist, double the
        // segment requests). `plan()` here reads the default EncodingOptions.
        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.segment_length = Some(6);
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(plan.segment_length_ms, 6000);
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-hls_time", "6"]),
            "{:?}",
            plan.arguments
        );

        // Absent → the default, 6 s for this copied H.264 video
        // ([`plan_defaults_the_segment_length_by_the_output_video_codec`]).
        let plan = p
            .plan(&request("abc"), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(plan.segment_length_ms, 6000);

        // A degenerate 0 would make the playlist generator divide by zero
        // (`HlsError::InvalidOperation` → 500); it falls back to the default
        // instead. Deliberate divergence: upstream takes the 0 verbatim.
        let mut req = request("abc");
        req.segment_length = Some(0);
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(plan.segment_length_ms, 6000);
    }

    /// `StreamState.SegmentLength`'s defaults, its user-agent match ignoring
    /// case.
    #[rstest]
    #[case(false, None, false, 3)]
    #[case(false, Some("AppleTV/11.1"), true, 3)]
    #[case(true, None, false, 6)]
    #[case(true, None, true, 3)]
    #[case(true, Some("Mozilla/5.0 (X11; Linux x86_64)"), true, 3)]
    #[case(true, Some("AppleTV/11.1"), true, 6)]
    #[case(true, Some("AppleCoreMedia CFNetwork/1410"), true, 6)]
    #[case(true, Some("Mozilla/5.0 (iPad; CPU OS 17_0)"), true, 6)]
    #[case(true, Some("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)"), true, 6)]
    #[case(true, Some("Mozilla/5.0 (iPod touch)"), true, 6)]
    fn default_segment_length_follows_stream_state(
        #[case] copied_video: bool,
        #[case] user_agent: Option<&str>,
        #[case] live: bool,
        #[case] expected: i32,
    ) {
        assert_eq!(
            default_segment_length_secs(copied_video, user_agent, live),
            expected
        );
    }

    /// `StreamState.SegmentLength` without a requested length: a copied video
    /// gets 6 s segments, 3 s when it is a live stream without a runtime
    /// unless an Apple user agent asks; a transcoded video gets 3 s. Every
    /// reader sees that one value: `-hls_time`, the playlist and `MinSegments`.
    #[tokio::test]
    async fn plan_defaults_the_segment_length_by_the_output_video_codec() {
        let copied = |req: &mut HlsStreamRequest| {
            req.video_codec = Some("copy".to_owned());
            req.audio_codec = Some("copy".to_owned());
        };
        let hls_time = |plan: &TranscodePlan| {
            plan.arguments
                .windows(2)
                .find(|w| w[0] == "-hls_time")
                .map(|w| w[1].clone())
        };

        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        let mut req = request("abc");
        copied(&mut req);
        // Segment 2 of a 6 s playlist, whose URL carries its playlist time.
        req.current_runtime_ticks = 12 * TICKS_PER_SECOND;
        let plan = p
            .plan(&req, false, Some(2), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(plan.is_remuxing_video);
        assert_eq!(plan.segment_length_ms, 6000);
        assert_eq!(
            hls_time(&plan).as_deref(),
            Some("6"),
            "{:?}",
            plan.arguments
        );
        // Its playlist time, 12 s, plus the half second a remuxed HLS
        // segment seeks late (the fake renders `-ss` in ticks).
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-ss", "125000000"]),
            "{:?}",
            plan.arguments
        );
        assert!(
            plan.arguments
                .windows(2)
                .any(|w| w == ["-output_ts_offset", "12.5"]),
            "segment 2 of a 6 s playlist starts at its playlist time: {:?}",
            plan.arguments
        );

        // A requested length still wins.
        req.segment_length = Some(4);
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(plan.segment_length_ms, 4000);

        // A transcoded video: 3 s.
        let p = planner(vec![source(
            "abc",
            vec![video_stream("mpeg4"), audio_stream("aac")],
        )]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(!plan.is_remuxing_video);
        assert_eq!(plan.segment_length_ms, 3000);
        assert_eq!(
            hls_time(&plan).as_deref(),
            Some("3"),
            "{:?}",
            plan.arguments
        );

        // A copied live stream (no runtime): 3 s, but 6 s for an Apple client.
        let mut live = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        live.run_time_ticks = None;
        let p = planner(vec![live]);
        let mut req = request("abc");
        copied(&mut req);
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(plan.is_remuxing_video);
        assert_eq!(plan.segment_length_ms, 3000);
        req.user_agent = Some("AppleCoreMedia/1.0.0.21A329 (iPhone; U; CPU OS 17_0)".to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(plan.segment_length_ms, 6000);
    }

    /// The live-TV tuner settings reach the transcode's input options in
    /// `GetInputModifier`'s order: timestamp sync, pacing, one `-fflags`
    /// (ignore DTS, ignore the index, and generate PTS for the copied video),
    /// then the looping reconnect options — all ahead of `-i`, none after.
    #[tokio::test]
    async fn tuner_input_settings_become_ordered_input_options() {
        use ferrofin_mediaencoding::encoder::FfmpegVersion;

        let mut src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        src.read_at_native_framerate = true;
        src.ignore_dts = true;
        src.ignore_index = true;
        src.requires_looping = true;
        let capabilities = FfmpegCapabilities::builder()
            .ffmpeg_version(FfmpegVersion::new(5, 0))
            .build();
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![src],
                live_streams: HashMap::new(),
            }),
            capabilities,
            EncodingOptions::default(),
        );
        let plan = p
            .plan(&request("abc"), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        // The copied video is what adds `+genpts`.
        assert!(plan.is_remuxing_video);
        let input = plan
            .arguments
            .iter()
            .position(|argument| argument == "-i")
            .unwrap();
        let before = plan.arguments[..input].join(" ");
        // Version 5.0 has neither `-fps_mode` nor the read-rate catch-up.
        let expected = "-async 1 -vsync -1 -re -fflags +igndts+ignidx+genpts -stream_loop -1 \
            -reconnect_at_eof 1 -reconnect_streamed 1 -reconnect_delay_max 2";
        assert!(before.contains(expected), "{before}");
        let after = without_temp_dir(&plan.arguments[input + 1..].join(" "));
        assert!(
            !after.contains("fflags") && !after.contains("stream_loop"),
            "{after}"
        );
    }

    /// `DynamicHlsController.GetVideoArguments`: before ffmpeg 7.0.1,
    /// libx265's B-frames break fMP4 HLS on iOS, so an HLS libx265 encode
    /// turns them off right after its keyframe arguments. The gate reads the
    /// encoder and the version only (an unknown version is older, as C#'s
    /// `null < version` is), and the progressive path has no such arm.
    #[rstest::rstest]
    #[case::before_7_0_1(Some(FfmpegVersion::new(7, 0)), PlaylistKind::Vod, "mp4", true)]
    #[case::mpegts_segments(Some(FfmpegVersion::new(6, 1)), PlaylistKind::Vod, "ts", true)]
    #[case::event_playlist(Some(FfmpegVersion::new(6, 1)), PlaylistKind::Event, "mp4", true)]
    #[case::from_7_0_1(
        Some(FfmpegVersion::with_build(7, 0, 1)),
        PlaylistKind::Vod,
        "mp4",
        false
    )]
    #[case::unknown_version(None, PlaylistKind::Vod, "mp4", true)]
    #[case::progressive(
        Some(FfmpegVersion::new(6, 1)),
        PlaylistKind::Progressive,
        "mp4",
        false
    )]
    #[tokio::test]
    async fn libx265_hls_drops_b_frames_before_ffmpeg_7_0_1(
        #[case] version: Option<FfmpegVersion>,
        #[case] kind: PlaylistKind,
        #[case] segment_container: &str,
        #[case] no_b_frames: bool,
    ) {
        let mut capabilities = FfmpegCapabilities::builder();
        if let Some(version) = version {
            capabilities = capabilities.ffmpeg_version(version);
        }
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![video_stream("mpeg4"), audio_stream("aac")],
                )],
                live_streams: HashMap::new(),
            }),
            capabilities.build(),
            EncodingOptions::default(),
        );
        let mut req = request("abc");
        req.video_codec = Some("hevc".to_owned());
        req.segment_container = Some(segment_container.to_owned());
        req.output_container = Some("mkv".to_owned());
        let segment = (kind != PlaylistKind::Progressive).then_some(0);

        let plan = p.plan(&req, false, segment, kind).await.unwrap();

        let args = &plan.arguments;
        assert!(
            args.windows(2).any(|w| w == ["-c:v", "libx265"]),
            "{args:?}"
        );
        assert_eq!(
            args.windows(2).any(|w| w == ["-bf", "0"]),
            no_b_frames,
            "{args:?}"
        );
        if no_b_frames {
            // Right after the keyframe arguments, as upstream appends it.
            let bf = args.iter().position(|a| a == "-bf").unwrap();
            assert_eq!(args[bf - 2], "-force_key_frames:0", "{args:?}");
        }
    }

    /// The same encoder through a libx264 job never loses its B-frames.
    #[tokio::test]
    async fn libx264_hls_keeps_its_b_frames_on_old_ffmpeg() {
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![video_stream("mpeg4"), audio_stream("aac")],
                )],
                live_streams: HashMap::new(),
            }),
            FfmpegCapabilities::builder()
                .ffmpeg_version(FfmpegVersion::new(6, 1))
                .build(),
            EncodingOptions::default(),
        );
        let plan = p
            .plan(&request("abc"), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "libx264"]),
            "{:?}",
            plan.arguments
        );
        assert!(!plan.arguments.iter().any(|a| a == "-bf"));
    }

    #[tokio::test]
    async fn deletion_copy_pacing_is_a_version_gated_input_option() {
        use ferrofin_mediaencoding::encoder::FfmpegVersion;

        for (version, enabled, native, expected) in [
            (None, true, false, Vec::new()),
            (Some(FfmpegVersion::new(4, 4)), true, false, Vec::new()),
            (
                Some(FfmpegVersion::new(5, 0)),
                true,
                false,
                vec!["-readrate", "10"],
            ),
            (
                Some(FfmpegVersion::new(7, 1)),
                true,
                false,
                vec!["-readrate", "10"],
            ),
            (
                Some(FfmpegVersion::new(8, 0)),
                true,
                false,
                vec!["-readrate", "10", "-readrate_catchup", "1000"],
            ),
            (Some(FfmpegVersion::new(8, 0)), false, false, Vec::new()),
            (
                Some(FfmpegVersion::new(8, 0)),
                false,
                true,
                vec!["-re", "-readrate_catchup", "100"],
            ),
        ] {
            let mut src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
            src.read_at_native_framerate = native;
            let mut capabilities = FfmpegCapabilities::builder();
            if let Some(version) = version {
                capabilities = capabilities.ffmpeg_version(version);
            }
            let p = planner_over_caps(
                Arc::new(FakeMediaSources {
                    sources: vec![src],
                    live_streams: HashMap::new(),
                }),
                capabilities.build(),
                EncodingOptions {
                    enable_segment_deletion: enabled,
                    ..EncodingOptions::default()
                },
            );
            let plan = p
                .plan(&request("abc"), false, Some(0), PlaylistKind::Vod)
                .await
                .unwrap();
            assert!(plan.is_remuxing_video);
            let input = plan
                .arguments
                .iter()
                .position(|argument| argument == "-i")
                .unwrap();
            let actual: Vec<_> = plan.arguments[..input]
                .iter()
                .filter(|argument| {
                    matches!(
                        argument.as_str(),
                        "-re" | "-readrate" | "-readrate_catchup" | "10" | "100" | "1000"
                    )
                })
                .map(String::as_str)
                .collect();
            assert_eq!(actual, expected, "{:?}", plan.arguments);
            assert!(!plan.arguments[input + 1..].iter().any(|argument| matches!(
                argument.as_str(),
                "-re" | "-readrate" | "-readrate_catchup"
            )));
        }
    }

    #[tokio::test]
    async fn hls_muxing_queue_obeys_the_saved_value_and_upstream_floor() {
        // Pin DynamicHlsController.GetCommandLineArguments' signed boundary,
        // output-option position and every HLS playlist/container family.
        for configured in [i32::MIN, -1, 0, 127, 128, 129, 2048, i32::MAX] {
            for kind in [PlaylistKind::Vod, PlaylistKind::Event] {
                for container in ["ts", "mp4"] {
                    for is_audio in [false, true] {
                        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
                        let p = planner_over_with(
                            Arc::new(FakeMediaSources {
                                sources: vec![src],
                                live_streams: HashMap::new(),
                            }),
                            false,
                            &[],
                            EncodingOptions {
                                max_muxing_queue_size: configured,
                                ..EncodingOptions::default()
                            },
                        );
                        let mut req = request("abc");
                        req.segment_container = Some(container.to_owned());
                        let plan = p.plan(&req, is_audio, Some(0), kind).await.unwrap();
                        let queue = plan
                            .arguments
                            .iter()
                            .position(|arg| arg == "-max_muxing_queue_size")
                            .unwrap();
                        let input = plan.arguments.iter().position(|arg| arg == "-i").unwrap();
                        let muxer = plan.arguments.iter().position(|arg| arg == "-f").unwrap();
                        assert!(input < queue && queue < muxer, "{:?}", plan.arguments);
                        assert_eq!(
                            plan.arguments[queue + 1],
                            if configured > 128 {
                                configured.to_string()
                            } else {
                                "128".to_owned()
                            },
                        );
                        assert_eq!(
                            plan.arguments
                                .iter()
                                .filter(|arg| *arg == "-max_muxing_queue_size")
                                .count(),
                            1,
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn progressive_output_excludes_the_hls_muxing_queue_option() {
        for configured in [-1, 8192] {
            for is_audio in [false, true] {
                let p = planner_over_with(
                    Arc::new(FakeMediaSources {
                        sources: vec![source(
                            "abc",
                            vec![video_stream("h264"), audio_stream("aac")],
                        )],
                        live_streams: HashMap::new(),
                    }),
                    false,
                    &[],
                    EncodingOptions {
                        max_muxing_queue_size: configured,
                        ..EncodingOptions::default()
                    },
                );
                let mut request = request("abc");
                request.output_container = Some(if is_audio { "m4a" } else { "mp4" }.to_owned());
                let plan = p
                    .plan(&request, is_audio, None, PlaylistKind::Progressive)
                    .await
                    .unwrap();
                assert_eq!(plan.state.transcoding_type, TranscodingJobType::Progressive);
                assert!(
                    !plan
                        .arguments
                        .iter()
                        .any(|argument| argument == "-max_muxing_queue_size"),
                    "{:?}",
                    plan.arguments
                );
                assert!(
                    !plan
                        .arguments
                        .iter()
                        .any(|argument| argument.starts_with("-hls_")),
                    "{:?}",
                    plan.arguments
                );
            }
        }
    }

    /// `DynamicHlsController.GetCommandLineArguments` puts
    /// `-map_metadata -1 -map_chapters -1` ahead of `-threads` and
    /// `-max_delay 5000000` right after `-f hls` on every HLS job, audio and
    /// video, VOD and event alike.
    #[tokio::test]
    async fn every_hls_job_strips_metadata_and_sets_max_delay() {
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        for (is_audio, kind) in [
            (false, PlaylistKind::Vod),
            (false, PlaylistKind::Event),
            (true, PlaylistKind::Vod),
        ] {
            let args = p
                .plan(&request("abc"), is_audio, Some(0), kind)
                .await
                .unwrap()
                .arguments;
            let at = |pair: [&str; 2]| args.windows(2).position(|w| w == pair);
            let strip = at(["-map_metadata", "-1"]);
            assert!(strip.is_some(), "{args:?}");
            assert_eq!(
                at(["-map_chapters", "-1"]),
                strip.map(|i| i + 2),
                "{args:?}"
            );
            assert!(
                strip < args.iter().position(|a| a == "-threads"),
                "{args:?}"
            );
            assert!(
                args.windows(4)
                    .any(|w| w == ["-f", "hls", "-max_delay", "5000000"]),
                "{args:?}"
            );
        }
    }

    /// `GetCommandLineArguments`' `-avoid_negative_ts disabled`, ahead of
    /// `-max_muxing_queue_size`, on every HLS job: TS and fMP4, audio and
    /// video, VOD and event, from the start and seeked (gl-1244). Still
    /// without upstream's `-copyts` (see `-output_ts_offset`).
    #[tokio::test]
    async fn every_hls_job_keeps_negative_timestamps() {
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        for container in ["ts", "mp4"] {
            for (is_audio, kind) in [
                (false, PlaylistKind::Vod),
                (false, PlaylistKind::Event),
                (true, PlaylistKind::Vod),
            ] {
                for segment in [0_i32, 3] {
                    let mut req = at_segment(request("abc"), segment.into());
                    req.segment_container = Some(container.to_owned());
                    let args = p
                        .plan(&req, is_audio, Some(segment), kind)
                        .await
                        .unwrap()
                        .arguments;
                    assert!(
                        args.windows(3)
                            .any(|w| w
                                == ["-avoid_negative_ts", "disabled", "-max_muxing_queue_size"]),
                        "{container} {is_audio} {kind:?} {segment}: {args:?}"
                    );
                    assert!(!args.iter().any(|a| a == "-copyts"), "{args:?}");
                    // Nor the segment muxer's: TS keeps upstream's shift.
                    assert!(
                        !args.iter().any(|a| a.contains("avoid_negative_ts=")),
                        "{args:?}"
                    );
                    assert_eq!(
                        args.iter().any(|a| a == "-output_ts_offset"),
                        segment > 0,
                        "{args:?}"
                    );
                }
            }
        }
    }

    /// `-hls_flags temp_file` on every HLS job: TS and fMP4, audio and video,
    /// VOD and event, from the start and seeked. The serve path takes a
    /// segment file's existence as its completeness, which only the rename
    /// makes true (gl-759).
    #[tokio::test]
    async fn every_hls_job_writes_its_segments_through_temp_file() {
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        for container in ["ts", "mp4"] {
            for (is_audio, kind) in [
                (false, PlaylistKind::Vod),
                (false, PlaylistKind::Event),
                (true, PlaylistKind::Vod),
            ] {
                for segment in [0_i32, 3] {
                    let mut req = at_segment(request("abc"), segment.into());
                    req.segment_container = Some(container.to_owned());
                    let args = p
                        .plan(&req, is_audio, Some(segment), kind)
                        .await
                        .unwrap()
                        .arguments;
                    assert!(
                        args.windows(2).any(|w| w == ["-hls_flags", "temp_file"]),
                        "{container} {is_audio} {kind:?} {segment}: {args:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn plan_builds_hls_muxer_args() {
        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let plan = p
            .plan(&request("abc"), false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(plan.arguments.windows(2).any(|w| w == ["-f", "hls"]));
        // The H.264 source is copied: 6 s segments.
        assert!(plan.arguments.windows(2).any(|w| w == ["-hls_time", "6"]));
        assert!(
            plan.arguments
                .windows(2)
                .any(|w| w == ["-hls_playlist_type", "vod"])
        );
        assert!(
            plan.arguments
                .windows(2)
                .any(|w| w == ["-hls_segment_type", "mpegts"])
        );
        // The playlist path is the last argument, an .m3u8 under the transcode dir.
        let last = plan.arguments.last().unwrap();
        assert_eq!(
            std::path::Path::new(last)
                .extension()
                .and_then(|e| e.to_str()),
            Some("m3u8"),
            "{last}"
        );
        assert!(last.contains("transcodes"), "{last}");
        assert_eq!(plan.playlist_path.to_string_lossy(), last.as_str());
    }

    #[tokio::test]
    async fn plan_seeks_for_nonzero_segment() {
        let src = source("abc", vec![video_stream("mpeg4"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let plan = p
            .plan(
                &at_segment(request("abc"), 2),
                true,
                Some(2),
                PlaylistKind::Vod,
            )
            .await
            .unwrap();
        // Audio-only plan: segment 2 seeks to its playlist time, 2 * 3s = 6s.
        assert!(
            plan.arguments.iter().any(|a| a == "-ss"),
            "{:?}",
            plan.arguments
        );
        // ...and the HLS muxer must number segments from 2 so it writes stem2.ts
        // (a seek-restart re-numbering from 0 would clobber the original job and
        // never produce the requested segment — scrubbing would hang).
        assert!(
            plan.arguments
                .windows(2)
                .any(|w| w == ["-start_number", "2"]),
            "seek segment must set -start_number: {:?}",
            plan.arguments
        );
        // ...and shift output timestamps to the segment's playlist time (2 * 3s =
        // 6s) so the player can splice the seek-restarted segment (else PTS ~0
        // → discontinuity → stall).
        assert!(
            plan.arguments
                .windows(2)
                .any(|w| w == ["-output_ts_offset", "6"]),
            "seek segment must set -output_ts_offset to its playlist time: {:?}",
            plan.arguments
        );
    }

    /// gl-835: the job keeps the `MediaSourceId` the request sent, which the
    /// ffmpeg log's name carries, and none when the request named none, even
    /// though the job reads the item's first source then.
    #[tokio::test]
    async fn the_job_keeps_the_media_source_id_the_request_sent() {
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        // "ABC" names the source "abc" too: the job keeps the spelling sent.
        for sent in [Some("ABC"), None] {
            let req = HlsStreamRequest {
                media_source_id: sent.map(str::to_owned),
                video_codec: Some("h264".to_owned()),
                ..request("abc")
            };
            let plan = p
                .plan(&req, false, Some(0), PlaylistKind::Vod)
                .await
                .unwrap();
            assert_eq!(plan.state.media_source.id.as_deref(), Some("abc"));
            assert_eq!(plan.state.base_request.media_source_id.as_deref(), sent);
        }
    }

    #[tokio::test]
    async fn a_seek_starts_at_the_segments_playlist_time_not_its_index() {
        // A remux playlist is cut on keyframes, so segment 2 can start at
        // 13.32 s where 2 * 3 s would be 6 s. The URL's runtimeTicks wins
        // (`StartTimeTicks = CurrentRuntimeTicks`).
        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.current_runtime_ticks = 133_200_000;

        let plan = p
            .plan(&req, false, Some(2), PlaylistKind::Vod)
            .await
            .unwrap();

        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "copy"]),
            "{:?}",
            plan.arguments
        );
        assert_eq!(plan.state.base_request.start_time_ticks, Some(133_200_000));
        // The input seek goes half a second past the keyframe, so ffmpeg does
        // not land on the keyframe before it (the fake renders raw ticks).
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-ss", "138200000"]),
            "{:?}",
            plan.arguments
        );
        assert!(
            plan.arguments
                .windows(2)
                .any(|w| w == ["-output_ts_offset", "13.82"]),
            "{:?}",
            plan.arguments
        );
        assert!(
            plan.arguments
                .windows(2)
                .any(|w| w == ["-start_number", "2"]),
            "{:?}",
            plan.arguments
        );
    }

    /// Only a seeked HLS segment of a copied video seeks half a second late:
    /// an HLS transcode and a progressive stream seek to the exact time.
    #[rstest::rstest]
    #[case::hls_remux(PlaylistKind::Vod, true, "65000000", Some("6.5"))]
    #[case::hls_transcode(PlaylistKind::Vod, false, "60000000", Some("6"))]
    #[case::progressive_remux(PlaylistKind::Progressive, true, "60000000", None)]
    #[tokio::test]
    async fn the_half_second_seek_offset_is_for_hls_remuxes_only(
        #[case] kind: PlaylistKind,
        #[case] copy_allowed: bool,
        #[case] seek: &str,
        #[case] ts_offset: Option<&str>,
    ) {
        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = copy_allowed;
        let segment = if kind == PlaylistKind::Progressive {
            req.start_time_ticks = Some(6 * TICKS_PER_SECOND);
            None
        } else {
            req.current_runtime_ticks = 6 * TICKS_PER_SECOND;
            Some(2)
        };

        let plan = p.plan(&req, false, segment, kind).await.unwrap();

        assert_eq!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "copy"]),
            copy_allowed,
            "{:?}",
            plan.arguments
        );
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-ss", seek]),
            "{:?}",
            plan.arguments
        );
        let offset = plan
            .arguments
            .windows(2)
            .find(|w| w[0] == "-output_ts_offset")
            .map(|w| w[1].as_str());
        assert_eq!(offset, ts_offset, "{:?}", plan.arguments);
    }

    /// `GetFastSeekCommandLineParameter` clamps every seek to `[0, runtime −
    /// 5 s]`, HLS segments included, after the remux's half second. The
    /// timestamps follow the clamped seek, so the segment keeps the source's
    /// timeline: the output offset and the burned-in subtitle's clock both
    /// name where the input really starts.
    #[rstest::rstest]
    #[case::hls_remux(true, None)]
    #[case::hls_transcode(false, None)]
    #[case::hls_text_burn_in(false, Some(2))]
    #[tokio::test]
    async fn an_hls_seek_into_the_last_five_seconds_starts_five_seconds_before_the_end(
        #[case] copy_allowed: bool,
        #[case] subtitle: Option<i32>,
    ) {
        // 90 minutes: the last seekable tick is 5395 s.
        let src = source(
            "abc",
            vec![
                video_stream("h264"),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = copy_allowed;
        req.current_runtime_ticks = 5398 * TICKS_PER_SECOND;
        if let Some(index) = subtitle {
            req.subtitle_stream_index = Some(index);
            req.subtitle_method = Some("Encode".to_owned());
        }

        let plan = p
            .plan(&req, false, Some(1799), PlaylistKind::Vod)
            .await
            .unwrap();

        let args = &plan.arguments;
        assert_eq!(
            args.windows(2).any(|w| w == ["-c:v", "copy"]),
            copy_allowed,
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["-ss", "53950000000"]),
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["-output_ts_offset", "5395"]),
            "{args:?}"
        );
        // The request still names the segment's own playlist time.
        assert_eq!(
            plan.state.base_request.start_time_ticks,
            Some(5398 * TICKS_PER_SECOND)
        );
        if subtitle.is_some() {
            let vf = args
                .iter()
                .position(|a| a == "-vf")
                .map(|i| args[i + 1].as_str())
                .expect("-vf present");
            assert!(
                vf.starts_with(
                    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
                     format=yuv420p,setpts=PTS+5395/TB,"
                ) && vf.ends_with(",setpts=PTS-5395/TB"),
                "{vf}"
            );
        }
    }

    /// `GetCopiedAudioTrimBsf` cuts copied audio at the seek on the source's
    /// timeline, which upstream's `-copyts` keeps. These jobs pass no
    /// `-copyts`, so the packets the filter sees count from the input seek:
    /// the cutoff is the requested start less that seek, 0 unless the seek
    /// was clamped before the end, where upstream also cuts the audio up to
    /// the requested start (gl-1018: cut at the absolute 150 s, a seek
    /// to 2:30 dropped every audio packet and fMP4 segments came out empty).
    #[rstest::rstest]
    #[case::seek(50, 150, "150", "0.000")]
    #[case::clamped_before_the_end(1799, 5398, "5395", "3.000")]
    #[tokio::test]
    async fn the_copied_audio_trim_counts_from_the_input_seek(
        #[case] segment: i32,
        #[case] start_secs: i64,
        #[case] output_offset: &str,
        #[case] cutoff: &str,
    ) {
        let src = source("abc", vec![video_stream("hevc"), audio_stream("ac3")]);
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![src],
                live_streams: HashMap::new(),
            }),
            FfmpegCapabilities::builder()
                .ffmpeg_version(FfmpegVersion::new(5, 0))
                .build(),
            EncodingOptions::default(),
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.audio_codec = Some("ac3".to_owned());
        req.current_runtime_ticks = start_secs * TICKS_PER_SECOND;

        let plan = p
            .plan(&req, false, Some(segment), PlaylistKind::Vod)
            .await
            .unwrap();

        let args = &plan.arguments;
        assert!(args.windows(2).any(|w| w == ["-c:a", "copy"]), "{args:?}");
        assert!(
            args.windows(2)
                .any(|w| w == ["-output_ts_offset", output_offset]),
            "{args:?}"
        );
        let trim = format!("noise=drop='lt(pts*tb\\,{cutoff})'");
        assert!(
            args.windows(2).any(|w| w[0] == "-bsf:a" && w[1] == trim),
            "{args:?}"
        );
    }

    /// `GetFastSeekCommandLineParameter`'s arithmetic: the remux offset is
    /// added first, the clamp needs a known runtime, and a file shorter than
    /// the 5 s margin seeks to its start.
    #[rstest::rstest]
    #[case::no_start(None, Some(100), 0, None)]
    #[case::in_range(Some(10), Some(100), 0, Some(10 * TICKS_PER_SECOND))]
    #[case::remux_in_range(Some(10), Some(100), HLS_REMUX_SEEK_OFFSET_TICKS, Some(105_000_000))]
    #[case::remux_past_the_margin(
        Some(95),
        Some(100),
        HLS_REMUX_SEEK_OFFSET_TICKS,
        Some(95 * TICKS_PER_SECOND)
    )]
    #[case::past_the_end(Some(200), Some(100), 0, Some(95 * TICKS_PER_SECOND))]
    #[case::shorter_than_the_margin(Some(2), Some(3), 0, Some(0))]
    #[case::unknown_runtime(Some(200), None, 0, Some(200 * TICKS_PER_SECOND))]
    #[case::zero_runtime(Some(200), Some(0), 0, Some(200 * TICKS_PER_SECOND))]
    #[tokio::test]
    async fn fast_seek_ticks_clamps_the_offset_seek_before_the_end(
        #[case] start_secs: Option<i64>,
        #[case] runtime_secs: Option<i64>,
        #[case] remux_offset: i64,
        #[case] expected: Option<i64>,
    ) {
        let p = planner(vec![source("abc", vec![video_stream("h264")])]);
        let mut state = p
            .plan(&request("abc"), false, None, PlaylistKind::Vod)
            .await
            .unwrap()
            .state;
        state.base_request.start_time_ticks = start_secs.map(|s| s * TICKS_PER_SECOND);
        state.run_time_ticks = runtime_secs.map(|s| s * TICKS_PER_SECOND);
        assert_eq!(fast_seek_ticks(&state, remux_offset), expected);
    }

    #[rstest::rstest]
    #[case(60_000_000, 6)]
    #[case(64_999_999, 6)]
    #[case(65_000_000, 6)]
    #[case(75_000_000, 8)]
    #[case(133_200_000, 13)]
    fn seek_seconds_round_half_to_even(#[case] ticks: i64, #[case] seconds: i64) {
        assert_eq!(round_to_whole_seconds(ticks), seconds);
    }

    #[rstest::rstest]
    #[case(60_000_000, "6")]
    #[case(71_200_000, "7.12")]
    #[case(1, "0.0000001")]
    fn seconds_from_ticks_renders_ffmpeg_seconds(#[case] ticks: i64, #[case] seconds: &str) {
        assert_eq!(seconds_from_ticks(ticks), seconds);
    }

    #[tokio::test]
    async fn plan_seek_with_video_copy_disables_accurate_seek() {
        // A seeked copy-video stream: ffmpeg's accurate seek would trim the
        // re-encoded audio forward to the seek target while the copied video
        // restarts at the previous keyframe — audio then leads video by
        // (target − keyframe) in every segment after a seek. `-noaccurate_seek`
        // starts both streams at the keyframe.
        let src = source("abc", vec![video_stream("hevc"), audio_stream("eac3")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.segment_container = Some("mp4".to_owned());
        req.video_codec = Some("hevc".to_owned()); // client supports hevc → copy
        let plan = p
            .plan(&at_segment(req, 2), false, Some(2), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "copy"]),
            "{:?}",
            plan.arguments
        );
        assert!(
            plan.arguments.iter().any(|a| a == "-noaccurate_seek"),
            "seek + video copy must disable accurate seek: {:?}",
            plan.arguments
        );

        // A seeked re-encode discards up to the target on BOTH streams — accurate
        // seek is correct there, and the flag must not appear.
        let src = source("abc", vec![video_stream("hevc"), audio_stream("eac3")]);
        let p = planner(vec![src]);
        let plan = p
            .plan(
                &at_segment(request("abc"), 2),
                false,
                Some(2),
                PlaylistKind::Vod,
            )
            .await
            .unwrap();
        assert!(
            !plan.arguments.iter().any(|a| a == "-noaccurate_seek"),
            "re-encode seek keeps accurate seek: {:?}",
            plan.arguments
        );

        // No seek (segment 0): no flag either way.
        let src = source("abc", vec![video_stream("hevc"), audio_stream("eac3")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.segment_container = Some("mp4".to_owned());
        req.video_codec = Some("hevc".to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            !plan.arguments.iter().any(|a| a == "-noaccurate_seek"),
            "no seek, no flag: {:?}",
            plan.arguments
        );

        // TS segments take it as fMP4 ones do: the copied video starts at the
        // keyframe either way, and the flag starts the audio there too.
        let src = source("abc", vec![video_stream("hevc"), audio_stream("eac3")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.segment_container = Some("ts".to_owned());
        req.video_codec = Some("hevc".to_owned());
        let plan = p
            .plan(&at_segment(req, 2), false, Some(2), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            plan.arguments.iter().any(|a| a == "-noaccurate_seek"),
            "TS segments keep the flag: {:?}",
            plan.arguments
        );

        // A wtv input never takes it: every upstream version that passed the
        // flag kept it off wtv, "because it breaks seeking".
        let mut src = source("abc", vec![video_stream("hevc"), audio_stream("eac3")]);
        src.container = Some("wtv".to_owned());
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.segment_container = Some("mp4".to_owned());
        req.video_codec = Some("hevc".to_owned());
        let plan = p
            .plan(&at_segment(req, 2), false, Some(2), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:v", "copy"]),
            "{:?}",
            plan.arguments
        );
        // It still seeks, half a second past the segment start as any HLS
        // remux does.
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-ss", "65000000"]),
            "{:?}",
            plan.arguments
        );
        assert!(
            !plan.arguments.iter().any(|a| a == "-noaccurate_seek"),
            "wtv input keeps accurate seek: {:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_seeked_audio_only_job_keeps_accurate_seek() {
        // An audio request has no video stream, so its video "encoder" is
        // `copy`, yet there is no keyframe to align with: the re-encoded audio
        // must be trimmed to the target, or it starts where the demuxer
        // landed, up to an Ogg page or a Matroska cluster early (gl-1778).
        let p = planner(vec![source("abc", vec![audio_stream("opus")])]);
        let mut req = request("abc");
        req.segment_container = Some("mp4".to_owned());
        req.audio_codec = Some("aac".to_owned());
        let plan = p
            .plan(&at_segment(req, 2), true, Some(2), PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:a", "aac"]),
            "{:?}",
            plan.arguments
        );
        // It seeks to the segment start, with no remux half second.
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-ss", "60000000"]),
            "{:?}",
            plan.arguments
        );
        assert!(
            !plan.arguments.iter().any(|a| a == "-noaccurate_seek"),
            "audio-only seek keeps accurate seek: {:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn plan_omits_start_number_for_the_playlist_build() {
        // The variant-playlist build passes segment_id=None; there is no seek, so
        // no -start_number (segments number from 0 as usual).
        let src = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let plan = p
            .plan(&request("abc"), false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            !plan.arguments.iter().any(|a| a == "-start_number"),
            "{:?}",
            plan.arguments
        );
        // Segment 0 (initial play) also needs no timestamp shift — it starts at 0.
        assert!(
            !plan.arguments.iter().any(|a| a == "-output_ts_offset"),
            "{:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn output_id_is_deterministic_and_shape_sensitive() {
        let req = request("abc");
        let a = output_id(&req, "ts", false);
        let b = output_id(&req, "ts", false);
        let c = output_id(&req, "mp4", false);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    /// DT-15: the output-id hash is pinned with golden values and a version, so
    /// two binaries in a rolling update agree on the row they rendezvous on.
    #[test]
    fn dt_15_output_hash_is_versioned_and_stable() {
        assert_eq!(
            ferrofin_traits::media_encoding::OUTPUT_HASH_VERSION,
            1,
            "bump only with new golden values"
        );
        let req = request("abc");
        let video = output_id(&req, "ts", false);
        let mp4 = output_id(&req, "mp4", false);
        let audio = output_id(&req, "ts", true);
        assert_eq!(video, "fcef1536c39087e2");
        assert_eq!(mp4, "8a098c1ff70ed88c");
        assert_eq!(audio, "fcef1636c3908995");
        // The query string is not part of the key: attachments survive a
        // different token ordering in the URL.
        let mut reordered = req;
        reordered.query_string = "?other=2".to_owned();
        assert_eq!(output_id(&reordered, "ts", false), video);
    }

    #[test]
    fn segment_helpers_map_containers() {
        assert_eq!(segment_extension_without_dot("ts"), "ts");
        assert_eq!(segment_extension_without_dot("mp4"), "mp4");
        assert_eq!(hls_segment_type("ts"), "mpegts");
        assert_eq!(hls_segment_type("mp4"), "fmp4");
        assert_eq!(hls_segment_type("MP4"), "fmp4");
        assert_eq!(hls_segment_type("webm"), "mpegts");
    }

    /// Gives `video` the metadata of an out-of-spec Dolby Vision stream on a
    /// PQ base layer (profile 8 with compatibility id 6): `DOVIInvalid`, HDR.
    fn invalid_dovi(video: &mut MediaStream) {
        video.color_transfer = Some("smpte2084".to_owned());
        video.dv_profile = Some(8);
        video.dv_bl_signal_compatibility_id = Some(6);
        video.rpu_present_flag = Some(1);
        video.bl_present_flag = Some(1);
        assert_eq!(
            video.video_range_type(),
            ferrofin_model::data::VideoRangeType::DoviInvalid
        );
    }

    /// A 4K HDR10 HEVC video stream (the heavy-transcode benchmark shape).
    fn hdr_4k_video_stream(codec: &str) -> MediaStream {
        MediaStream {
            width: Some(3840),
            height: Some(2160),
            bit_depth: Some(10),
            bit_rate: Some(60_000_000),
            color_transfer: Some("smpte2084".to_owned()),
            ..video_stream(codec)
        }
    }

    #[tokio::test]
    async fn plan_with_caps_downscales_tonemaps_and_caps_bitrate() {
        // The negotiated 8 Mbps / 1920-wide re-encode of a 4K HDR source must
        // scale to 1080p, tonemap to SDR, and cap the encoder bitrate — the
        // parity gaps the 2026-07-30 benchmark surfaced (Jellyfin: 3.7 s TTFS;
        // Ferrofin encoding full 4K HDR: 47 s).
        let src = source(
            "abc",
            vec![hdr_4k_video_stream("hevc"), audio_stream("aac")],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.video_bitrate = Some(8_000_000);
        req.max_width = Some(1920);
        req.max_height = Some(1080);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-c:v libx264"), "re-encode expected: {args}");
        // Force a keyframe on every 3 s segment boundary so the HLS muxer cuts on
        // `-hls_time` instead of libx264's ~10 s natural GOP — halving TTFS.
        assert!(
            args.contains("-force_key_frames:0 expr:gte(t,n_forced*3) -sc_threshold:v:0 0"),
            "segment-boundary keyframes expected: {args}"
        );
        assert!(
            args.contains(
                "scale=trunc(min(max(iw\\,ih*a)\\,min(1920\\,1080*a))/2)*2:\
                 trunc(min(max(iw/a\\,ih)\\,min(1920/a\\,1080))/2)*2"
            ),
            "bounded downscale expected: {args}"
        );
        assert!(
            args.contains("tonemap=tonemap=hable") && args.contains("format=yuv420p"),
            "HDR→SDR tonemap chain expected: {args}"
        );
        assert!(
            args.contains("-maxrate 8000000") && args.contains("-bufsize 16000000"),
            "bitrate cap expected: {args}"
        );
        // Exactly once: `video_quality_param` already carries the bitrate pair,
        // and a second `video_bitrate_param` push used to duplicate it.
        assert_eq!(
            without_temp_dir(&args).matches("-maxrate").count(),
            1,
            "bitrate cap emitted exactly once: {args}"
        );
    }

    #[tokio::test]
    async fn plan_with_tonemapx_support_uses_single_pass_tonemap() {
        // When the discovered ffmpeg reports `tonemapx` (jellyfin-ffmpeg), the
        // HDR re-encode must use it — `setparams` (input HDR tag) → downscale →
        // `tonemapx`, upstream's filter order — instead of the zscale chain.
        let src = source(
            "abc",
            vec![hdr_4k_video_stream("hevc"), audio_stream("aac")],
        );
        let p = planner_with_tonemapx(vec![src], true);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.video_bitrate = Some(8_000_000);
        req.max_width = Some(1920);
        req.max_height = Some(1080);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let vf = plan
            .arguments
            .iter()
            .position(|a| a == "-vf")
            .map(|i| plan.arguments[i + 1].as_str())
            .expect("-vf expected");
        assert_eq!(
            vf,
            "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc,\
             scale=trunc(min(max(iw\\,ih*a)\\,min(1920\\,1080*a))/2)*2:\
             trunc(min(max(iw/a\\,ih)\\,min(1920/a\\,1080))/2)*2,\
             tonemapx=tonemap=bt2390:desat=0:peak=100:t=bt709:m=bt709:p=bt709:format=yuv420p",
        );
        let args = without_temp_dir(&plan.arguments.join(" "));
        assert!(!args.contains("zscale"), "no zscale fallback: {args}");
    }

    /// A software HDR transcode tonemaps with the Dashboard's settings, as
    /// upstream's `GetSwVidFilterChain` does, on the default install (no
    /// accelerator) and on an accelerator Ferrofin transcodes in software.
    #[rstest]
    #[case::no_accelerator(HardwareAccelerationType::none)]
    #[case::unsupported_accelerator(HardwareAccelerationType::amf)]
    #[tokio::test]
    async fn a_software_hdr_transcode_reads_the_tonemapping_settings(
        #[case] accelerator: HardwareAccelerationType,
    ) {
        let options = EncodingOptions {
            hardware_acceleration_type: accelerator,
            tonemapping_algorithm: ferrofin_model::entities::TonemappingAlgorithm::hable,
            tonemapping_desat: 0.5,
            tonemapping_peak: 400.0,
            tonemapping_param: 0.3,
            tonemapping_range: ferrofin_model::entities::TonemappingRange::tv,
            ..EncodingOptions::default()
        };
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![hdr_4k_video_stream("hevc"), audio_stream("aac")],
                )],
                live_streams: HashMap::new(),
            }),
            FfmpegCapabilities::builder().filters(["tonemapx"]).build(),
            options,
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let vf = plan
            .arguments
            .iter()
            .position(|a| a == "-vf")
            .map(|i| plan.arguments[i + 1].as_str());
        assert_eq!(
            vf,
            Some(
                "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc,\
                 tonemapx=tonemap=hable:desat=0.5:peak=400:t=bt709:m=bt709:p=bt709:\
                 format=yuv420p:param=0.3:range=tv"
            ),
        );
    }

    #[tokio::test]
    async fn plan_without_caps_keeps_source_resolution_but_still_tonemaps() {
        // No negotiated caps: no scale filter and no -maxrate, but an HDR
        // source re-encoded to (SDR) h264 still needs the tonemap chain. This
        // ffmpeg has no `tonemapx`, so the zscale chain takes its place, behind
        // the same HDR `setparams` tag: zscale reads the transfer it linearizes
        // from the frames, and the SDR tag would make it read BT.709.
        let src = source(
            "abc",
            vec![hdr_4k_video_stream("hevc"), audio_stream("aac")],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        let vf = plan
            .arguments
            .iter()
            .position(|a| a == "-vf")
            .map(|i| plan.arguments[i + 1].as_str())
            .expect("-vf expected");
        assert_eq!(
            vf,
            format!(
                "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc,{}",
                ferrofin_mediaencoding::encoding_helper::helper::SOFTWARE_TONEMAP_FILTER
            ),
            "no downscale without caps, and the zscale tonemap"
        );
        assert!(
            !without_temp_dir(&args).contains("-maxrate"),
            "no bitrate cap: {args}"
        );
    }

    #[tokio::test]
    async fn plan_sdr_10bit_source_gets_8bit_downconvert_only() {
        // A 10-bit SDR source re-encoded to h264 needs `format=yuv420p` (else
        // libx264 emits High10, undecodable in browser MSE) but no tonemap.
        let mut stream = video_stream("hevc");
        stream.bit_depth = Some(10);
        stream.width = Some(1920);
        stream.height = Some(1080);
        let src = source("abc", vec![stream, audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        // The filter argument alone: the whole line holds the transcode paths,
        // and a checkout named after a tone-mapping change puts "tonemap" there.
        let vf = plan
            .arguments
            .iter()
            .position(|a| a == "-vf")
            .map(|i| plan.arguments[i + 1].as_str())
            .expect("-vf expected");
        assert_eq!(
            vf, "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,format=yuv420p",
            "SDR tag and 8-bit down-convert, no tonemap"
        );
    }

    #[tokio::test]
    async fn plan_honors_allow_video_stream_copy_false() {
        // A copy-eligible source (client supports hevc) must re-encode when the
        // request forbade video stream copy (PlaybackInfo appends
        // `allowVideoStreamCopy=false`).
        let src = source("abc", vec![video_stream("hevc"), audio_stream("aac")]);
        let p = planner(vec![src.clone()]);
        let mut req = request("abc");
        req.video_codec = Some("hevc,h264".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(
            plan.arguments.join(" ").contains("-c:v copy"),
            "control: copy expected when allowed"
        );

        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("hevc,h264".to_owned());
        req.allow_video_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            !args.contains("-c:v copy"),
            "copy forbidden by the request: {args}"
        );
    }

    #[tokio::test]
    async fn plan_bitrate_only_request_still_downscales() {
        // Jellyfin derives the resolution bound from the bitrate alone
        // (ResolutionNormalizer): an 8 Mbps ask on a 4K source must downscale
        // to 1920-wide even when the URL carries no MaxWidth.
        let src = source(
            "abc",
            vec![hdr_4k_video_stream("hevc"), audio_stream("aac")],
        );
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.video_bitrate = Some(8_000_000);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(
            args.contains("scale=trunc(min(max(iw\\,ih*a)\\,1920)/2)*2:trunc(ow/a/2)*2"),
            "bitrate-driven downscale expected: {args}"
        );
        assert!(args.contains("-maxrate 8000000"), "cap expected: {args}");
    }

    /// A bitrate at or above the source's, with no size asked for, pins the
    /// bounds to the source, transposed for a 90-degree rotation: ffmpeg
    /// scales the rotated frame, and the stored landscape size would shrink a
    /// portrait video to fit it.
    #[rstest]
    #[case::landscape(None, (Some(1920), Some(1080)))]
    #[case::rotated(Some(90), (Some(1080), Some(1920)))]
    #[case::rotated_the_other_way(Some(-90), (Some(1080), Some(1920)))]
    #[case::upside_down(Some(180), (Some(1920), Some(1080)))]
    #[tokio::test]
    async fn a_bitrate_above_the_sources_pins_the_displayed_size(
        #[case] rotation: Option<i32>,
        #[case] bounds: (Option<i32>, Option<i32>),
    ) {
        let mut video = video_stream("hevc");
        video.width = Some(1920);
        video.height = Some(1080);
        video.bit_rate = Some(8_000_000);
        video.rotation = rotation;
        let p = planner(vec![source("abc", vec![video, audio_stream("aac")])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.video_bitrate = Some(20_000_000);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let request = &plan.state.base_request;
        assert_eq!((request.max_width, request.max_height), bounds);
    }

    /// An 8-bit 1080p H.264 source. The pixel format is load-bearing: NVDEC is
    /// selected per format, and upstream declines hardware decoding outright
    /// when the probe reported none.
    fn nvdec_decodable_video_stream() -> MediaStream {
        MediaStream {
            pixel_format: Some("yuv420p".to_owned()),
            width: Some(1920),
            height: Some(1080),
            ..video_stream("h264")
        }
    }

    /// A real CUDA build: the encoders alone are not enough, the chain also
    /// needs the hwaccel and the CUDA filters to be present.
    fn nvenc_caps_full() -> FfmpegCapabilities {
        FfmpegCapabilities::builder()
            .platform(ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux)
            .encoders(["h264_nvenc", "hevc_nvenc", "av1_nvenc", "libx264"])
            .hwaccels(["cuda"])
            .filters(ferrofin_mediaencoding::encoder::REQUIRED_FILTERS)
            .all_filter_options(true)
            .ffmpeg_version(ferrofin_mediaencoding::encoder::FfmpegVersion::with_build(
                7, 0, 1,
            ))
            .build()
    }

    /// A planner with NVENC selected and an ffmpeg that has the encoders.
    fn nvenc_planner(sources: Vec<MediaSourceInfo>) -> FerrofinStreamStatePlanner {
        planner_over_caps(
            Arc::new(FakeMediaSources {
                sources,
                live_streams: HashMap::new(),
            }),
            nvenc_caps_full(),
            EncodingOptions {
                enable_hardware_encoding: true,
                hardware_acceleration_type: HardwareAccelerationType::nvenc,
                encoder_preset: EncoderPreset::medium,
                ..EncodingOptions::default()
            },
        )
    }

    #[tokio::test]
    async fn nvenc_now_takes_jellyfins_argument_shapes() {
        // These replace Ferrofin's former bespoke NVENC arguments, which had no
        // device initialisation and a hand-rolled `-vf scale_cuda`. Everything
        // here now comes from the ported matrix.
        let src = source(
            "abc",
            vec![nvdec_decodable_video_stream(), audio_stream("aac")],
        );
        let p = nvenc_planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.video_bitrate = Some(7_616_000);
        req.allow_video_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");

        assert!(args.contains("-c:v h264_nvenc"), "{args}");
        // The whole pipeline stays on the card: a device is created, the
        // decoder writes into it, and the frames never come back to memory.
        // Ferrofin previously passed a bare `-hwaccel cuda` with no device at
        // all, and no `-hwaccel_flags`.
        assert!(
            args.contains(
                "-init_hw_device cuda=cu:0 -filter_hw_device cu -hwaccel cuda -hwaccel_output_format cuda"
            ),
            "{args}"
        );
        assert!(args.contains("-hwaccel_flags +unsafe_output"), "{args}");
        // The CUDA scaler, not the software one.
        assert!(args.contains("-vf setparams="), "{args}");
        assert!(args.contains("scale_cuda=format=yuv420p"), "{args}");
        assert!(!without_temp_dir(&args).contains("hwdownload"), "{args}");
        // NVENC's own preset ladder: p4 for `medium`, not an x264 name.
        assert!(args.contains("-preset p4"), "{args}");
        // The generic bitrate shape — targeted, not merely capped.
        assert!(
            args.contains("-b:v 7616000 -maxrate 7616000 -bufsize 15232000"),
            "{args}"
        );
        // Gone with the bolt-on: the fixed constant-quality target and `-crf`.
        assert!(!without_temp_dir(&args).contains("-cq"), "{args}");
        assert!(!without_temp_dir(&args).contains("-crf"), "{args}");
        // NVENC's forced keyframes cut segments once they are IDR frames, and
        // need no frame rate: this source has none.
        assert!(
            args.contains("-forced-idr:v:0 1 -force_key_frames:0 expr:gte(t,n_forced*3)"),
            "{args}"
        );
        assert!(!args.contains("-g:v:0"), "{args}");
    }

    /// A Mac's jellyfin-ffmpeg 7.0.1, with the VideoToolbox filters except
    /// `missing`, on Apple Silicon running macOS `os`.
    fn videotoolbox_caps(missing: &[&str], os: (i32, i32)) -> FfmpegCapabilities {
        use ferrofin_mediaencoding::encoder::{FfmpegVersion, REQUIRED_FILTERS};
        FfmpegCapabilities::builder()
            .platform(ferrofin_mediaencoding::encoding_helper::hw::Platform::MacOs)
            .arm64(true)
            .os_version(FfmpegVersion::new(os.0, os.1))
            .encoders(["libx264", "h264_videotoolbox", "hevc_videotoolbox"])
            .hwaccels(["videotoolbox"])
            .filters(
                REQUIRED_FILTERS
                    .into_iter()
                    .filter(|f| !missing.contains(f)),
            )
            .all_filter_options(true)
            .ffmpeg_version(FfmpegVersion::with_build(7, 0, 1))
            .build()
    }

    /// VideoToolbox selected with hardware encoding off: decoded and filtered on
    /// it, encoded in software.
    fn videotoolbox_options() -> EncodingOptions {
        EncodingOptions {
            enable_hardware_encoding: false,
            hardware_acceleration_type: HardwareAccelerationType::videotoolbox,
            ..EncodingOptions::default()
        }
    }

    /// A 1280-wide H.264 transcode of the source `abc`.
    fn videotoolbox_request() -> HlsStreamRequest {
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_width = Some(1280);
        req
    }

    /// The arguments of `req` on the source `abc` holding `streams`.
    async fn videotoolbox_plan(
        caps: FfmpegCapabilities,
        options: EncodingOptions,
        streams: Vec<MediaStream>,
        req: &HlsStreamRequest,
    ) -> TranscodePlan {
        planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", streams)],
                live_streams: HashMap::new(),
            }),
            caps,
            options,
        )
        .plan(req, false, None, PlaylistKind::Vod)
        .await
        .unwrap()
    }

    /// The arguments of [`videotoolbox_request`] on `stream` with
    /// [`videotoolbox_options`].
    async fn videotoolbox_arguments(caps: FfmpegCapabilities, stream: MediaStream) -> Vec<String> {
        videotoolbox_plan(
            caps,
            videotoolbox_options(),
            vec![stream, audio_stream("aac")],
            &videotoolbox_request(),
        )
        .await
        .arguments
    }

    /// The value after `flag`, which must be present.
    fn argument_after<'a>(arguments: &'a [String], flag: &str) -> &'a str {
        let at = arguments.iter().position(|a| a == flag).unwrap();
        &arguments[at + 1]
    }

    #[tokio::test]
    async fn videotoolbox_decodes_scales_and_downloads_for_the_software_encoder() {
        let arguments = videotoolbox_arguments(
            videotoolbox_caps(&[], (15, 0)),
            nvdec_decodable_video_stream(),
        )
        .await;
        let args = arguments.join(" ");
        assert!(
            args.contains(
                "-init_hw_device videotoolbox=vt -hwaccel videotoolbox \
                 -hwaccel_output_format videotoolbox_vld -noautorotate"
            ),
            "{args}"
        );
        assert!(noautoscale_position(&arguments).is_some(), "{args}");
        // The Apple chain has no `setparams`: scaled on the GPU, then downloaded.
        assert_eq!(
            argument_after(&arguments, "-vf"),
            "scale_vt=w=1280:h=720,hwdownload,format=nv12",
            "{args}"
        );
        assert!(args.contains("-c:v libx264"), "{args}");
    }

    /// With hardware encoding on, H.264 and HEVC encode on VideoToolbox with
    /// upstream's arguments, and the frames stay on the GPU: no `hwdownload`.
    /// AV1 has no VideoToolbox encoder, so it downloads them for `libsvtav1`.
    #[rstest]
    #[case::h264(
        "h264",
        "ts",
        "scale_vt=w=1280:h=720",
        "-c:v h264_videotoolbox -prio_speed 1 -b:v 4000000 -qmin -1 -qmax -1 \
         -profile:v:0 constrained_high -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    #[case::hevc(
        "hevc",
        "mp4",
        "scale_vt=w=1280:h=720",
        "-c:v hevc_videotoolbox -tag:v:0 hvc1 -prio_speed 1 -b:v 4000000 -qmin -1 -qmax -1 \
         -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    #[case::av1(
        "av1",
        "mp4",
        "scale_vt=w=1280:h=720,hwdownload,format=nv12",
        "-c:v libsvtav1 -preset 10 -b:v 4000000 -bufsize 8000000 \
         -svtav1-params:0 rc=1:tune=0:film-grain=0:enable-overlays=1:enable-tf=0 \
         -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    #[tokio::test]
    async fn videotoolbox_encodes_on_the_gpu_where_it_has_an_encoder(
        #[case] codec: &str,
        #[case] segment_container: &str,
        #[case] vf: &str,
        #[case] encoding: &str,
    ) {
        let mut req = videotoolbox_request();
        req.video_codec = Some(codec.to_owned());
        req.segment_container = Some(segment_container.to_owned());
        req.video_bitrate = Some(4_000_000);
        // An H.264 name, so HEVC and AV1 drop it as they drop any profile they
        // lack.
        req.profile = Some("constrainedhigh".to_owned());
        let arguments = videotoolbox_plan(
            videotoolbox_caps(&[], (15, 0)),
            EncodingOptions {
                enable_hardware_encoding: true,
                ..videotoolbox_options()
            },
            vec![nvdec_decodable_video_stream(), audio_stream("aac")],
            &req,
        )
        .await
        .arguments;
        let args = arguments.join(" ");
        assert_eq!(argument_after(&arguments, "-vf"), vf, "{args}");
        // The encoder and its arguments, whole: the default `auto` preset
        // favours speed, and the bitrate sets no buffer.
        assert!(args.contains(encoding), "{args}");
    }

    #[tokio::test]
    async fn videotoolbox_without_its_filters_takes_the_legacy_pipeline() {
        let arguments = videotoolbox_arguments(
            videotoolbox_caps(&["scale_vt"], (15, 0)),
            nvdec_decodable_video_stream(),
        )
        .await;
        let args = arguments.join(" ");
        // No hardware surfaces: the frames come back to memory for the
        // software chain.
        assert!(
            args.contains("-init_hw_device videotoolbox=vt -hwaccel videotoolbox -noautorotate"),
            "{args}"
        );
        // `GetSwVidFilterChain` behind a hardware decoder outputs nv12.
        assert_eq!(
            argument_after(&arguments, "-vf"),
            "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
             scale=trunc(min(max(iw\\,ih*a)\\,1280)/2)*2:trunc(ow/a/2)*2,format=nv12",
            "{args}"
        );
    }

    /// An ASS track burned in on the GPU, for the software encoder, which
    /// takes the frames back behind the overlay, and for VideoToolbox's own,
    /// which takes the overlay's output where it is.
    #[rstest]
    #[case::software_encoder(false, ",hwdownload,format=nv12")]
    #[case::videotoolbox_encoder(true, "")]
    #[tokio::test]
    async fn videotoolbox_burns_a_text_subtitle_in_on_the_gpu(
        #[case] hardware_encoding: bool,
        #[case] download: &str,
    ) {
        let mut req = videotoolbox_request();
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        let arguments = videotoolbox_plan(
            videotoolbox_caps(&[], (15, 0)),
            EncodingOptions {
                enable_hardware_encoding: hardware_encoding,
                ..videotoolbox_options()
            },
            vec![
                nvdec_decodable_video_stream(),
                audio_stream("aac"),
                subtitle_stream("ass", 2),
            ],
            &req,
        )
        .await
        .arguments;
        // Upstream downloads ahead of the overlay with a software encoder,
        // which jellyfin-ffmpeg refuses on a Mac: `overlay_videotoolbox` takes
        // VideoToolbox frames only. The download follows it here.
        assert_eq!(
            without_temp_dir(argument_after(&arguments, "-filter_complex")),
            format!(
                "alphasrc=s=1280x720:r=25:start='0',format=bgra,\
                 subtitles=f='/media/movie.mkv':si=0:alpha=1:sub2video=1,hwupload[sub];\
                 [0:0]scale_vt=w=1280:h=720[main];\
                 [main][sub]overlay_videotoolbox=eof_action=pass:repeatlast=0{download}"
            ),
            "{arguments:?}"
        );
    }

    #[rstest]
    #[case::videotoolbox(
        true,
        "scale_vt=w=1280:h=720:format=nv12:\
         color_matrix=bt709:color_primaries=bt709:color_transfer=bt709,hwdownload,format=nv12"
    )]
    #[case::metal(
        false,
        "scale_vt=w=1280:h=720,tonemap_videotoolbox=format=nv12:p=bt709:t=bt709:m=bt709:\
         tonemap=bt2390:peak=100:desat=0,hwdownload,format=nv12"
    )]
    #[tokio::test]
    async fn videotoolbox_tonemaps_hdr10_on_the_gpu(#[case] vt_tonemap: bool, #[case] vf: &str) {
        let options = EncodingOptions {
            hardware_decoding_codecs: vec!["hevc".to_owned()],
            enable_tonemapping: true,
            enable_video_toolbox_tonemapping: vt_tonemap,
            ..videotoolbox_options()
        };
        let stream = MediaStream {
            pixel_format: Some("yuv420p10le".to_owned()),
            ..hdr_4k_video_stream("hevc")
        };
        let arguments = videotoolbox_plan(
            videotoolbox_caps(&[], (15, 0)),
            options,
            vec![stream, audio_stream("aac")],
            &videotoolbox_request(),
        )
        .await
        .arguments;
        assert_eq!(argument_after(&arguments, "-vf"), vf, "{arguments:?}");
    }

    #[tokio::test]
    async fn videotoolbox_leaves_an_opted_out_codec_and_a_copy_in_software() {
        // H.264 is not among the codecs to decode on the GPU: neither the
        // decoder nor the encoder is VideoToolbox, so upstream's legacy
        // pipeline (the software chain) runs, with no device.
        let options = EncodingOptions {
            hardware_decoding_codecs: Vec::new(),
            ..videotoolbox_options()
        };
        let arguments = videotoolbox_plan(
            videotoolbox_caps(&[], (15, 0)),
            options,
            vec![nvdec_decodable_video_stream(), audio_stream("aac")],
            &videotoolbox_request(),
        )
        .await
        .arguments;
        let args = without_temp_dir(&arguments.join(" "));
        assert!(
            !args.contains("-hwaccel") && !args.contains("-init_hw_device"),
            "{args}"
        );
        assert_eq!(noautoscale_position(&arguments), None, "{args}");
        assert_eq!(
            argument_after(&arguments, "-vf"),
            "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
             scale=trunc(min(max(iw\\,ih*a)\\,1280)/2)*2:trunc(ow/a/2)*2,format=yuv420p",
            "{args}"
        );

        // A copy decodes nothing.
        let mut copy = request("abc");
        copy.video_codec = Some("copy".to_owned());
        copy.audio_codec = Some("copy".to_owned());
        let plan = videotoolbox_plan(
            videotoolbox_caps(&[], (15, 0)),
            videotoolbox_options(),
            vec![nvdec_decodable_video_stream(), audio_stream("aac")],
            &copy,
        )
        .await;
        assert!(plan.is_remuxing_video);
        assert!(!plan.arguments.iter().any(|arg| arg == "-hwaccel"));
    }

    #[rstest]
    #[case::before_14_6((14, 5), false)]
    #[case::from_14_6((14, 6), true)]
    #[tokio::test]
    async fn videotoolbox_decodes_h264_hi10p_from_macos_14_6(
        #[case] os: (i32, i32),
        #[case] on_the_gpu: bool,
    ) {
        let stream = MediaStream {
            pixel_format: Some("yuv420p10le".to_owned()),
            bit_depth: Some(10),
            profile: Some("High 10".to_owned()),
            ..nvdec_decodable_video_stream()
        };
        let args = videotoolbox_arguments(videotoolbox_caps(&[], os), stream)
            .await
            .join(" ");
        assert_eq!(
            without_temp_dir(&args).contains("-hwaccel videotoolbox"),
            on_the_gpu,
            "{args}"
        );
    }

    #[rstest]
    #[case::none(HardwareAccelerationType::none, ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux, &[], false)]
    #[case::nvenc(HardwareAccelerationType::nvenc, ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux, &[], false)]
    #[case::amf(HardwareAccelerationType::amf, ferrofin_mediaencoding::encoding_helper::hw::Platform::Windows, &[], true)]
    #[case::vt_on_a_mac(HardwareAccelerationType::videotoolbox, ferrofin_mediaencoding::encoding_helper::hw::Platform::MacOs, &["videotoolbox"], false)]
    #[case::vt_on_linux(HardwareAccelerationType::videotoolbox, ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux, &["videotoolbox"], true)]
    #[case::vt_without_the_hwaccel(HardwareAccelerationType::videotoolbox, ferrofin_mediaencoding::encoding_helper::hw::Platform::MacOs, &[], true)]
    fn an_accelerator_that_will_not_run_is_named(
        #[case] accel: HardwareAccelerationType,
        #[case] platform: ferrofin_mediaencoding::encoding_helper::hw::Platform,
        #[case] hwaccels: &[&str],
        #[case] warned: bool,
    ) {
        let caps = FfmpegCapabilities::builder()
            .platform(platform)
            .hwaccels(hwaccels.iter().copied())
            .build();
        let options = EncodingOptions {
            hardware_acceleration_type: accel,
            ..EncodingOptions::default()
        };
        assert_eq!(unusable_accelerator(&options, &caps).is_some(), warned);
    }

    /// Where `-noautoscale` sits in `arguments`: once, after the last input
    /// (`GetInputArgument` ends with it) and ahead of the first map. `None`
    /// when it is absent.
    fn noautoscale_position(arguments: &[String]) -> Option<usize> {
        let at = arguments.iter().position(|a| a == "-noautoscale")?;
        assert_eq!(
            arguments.iter().filter(|a| *a == "-noautoscale").count(),
            1,
            "{arguments:?}"
        );
        let last_input = arguments.iter().rposition(|a| a == "-i").unwrap();
        let first_map = arguments.iter().position(|a| a == "-map").unwrap();
        // Past the last input's path, not only its `-i`.
        assert!(last_input + 1 < at && at < first_map, "{arguments:?}");
        Some(at)
    }

    /// `GetInputArgument`'s last rule: a job behind a hardware decoder passes
    /// `-noautoscale`, for NVENC, VAAPI and QSV alike (and a hardware decode
    /// feeding a software encoder, `nvenc_falls_back_when_ffmpeg_lacks_the_encoder`).
    #[tokio::test]
    async fn a_hardware_decoder_disables_the_auto_inserted_scaler() {
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        let sources = || {
            vec![source(
                "abc",
                vec![nvdec_decodable_video_stream(), audio_stream("aac")],
            )]
        };

        let nvenc = nvenc_planner(sources())
            .plan(&req, false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(nvenc.arguments.join(" ").contains("-hwaccel cuda"));
        assert!(noautoscale_position(&nvenc.arguments).is_some());

        let dir = tempfile::tempdir().unwrap();
        stub_vaapi_ffmpeg(dir.path(), "Intel iHD driver");
        let vaapi = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: sources(),
                live_streams: HashMap::new(),
            }),
            vaapi_caps(),
            vaapi_options(),
        )
        .plan(&req, false, None, PlaylistKind::Vod)
        .await
        .unwrap();
        assert!(vaapi.arguments.join(" ").contains("-hwaccel vaapi"));
        assert!(noautoscale_position(&vaapi.arguments).is_some());

        let qsv = qsv_plan(
            ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux,
            false,
        )
        .await;
        assert!(qsv.contains("-hwaccel"), "{qsv}");
        assert!(qsv.contains(" -noautoscale -map "), "{qsv}");
    }

    /// No hardware decoder, no `-noautoscale`: a software server, and an
    /// NVENC server copying the video (`GetHardwareVideoDecoder` names no
    /// decoder for a copy).
    #[tokio::test]
    async fn a_software_decode_keeps_the_auto_inserted_scaler() {
        let sources = || {
            vec![source(
                "abc",
                vec![nvdec_decodable_video_stream(), audio_stream("aac")],
            )]
        };
        let mut transcode = request("abc");
        transcode.video_codec = Some("h264".to_owned());
        transcode.allow_video_stream_copy = false;
        let software = planner(sources())
            .plan(&transcode, false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(software.arguments.join(" ").contains("-c:v libx264"));
        assert_eq!(noautoscale_position(&software.arguments), None);

        let mut copy = request("abc");
        copy.video_codec = Some("h264".to_owned());
        let remux = nvenc_planner(sources())
            .plan(&copy, false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(remux.is_remuxing_video);
        assert_eq!(noautoscale_position(&remux.arguments), None);
    }

    /// `GetInputModifier` names the media file's demuxer once any accelerator
    /// is configured, whether the job decodes, encodes or copies on the card,
    /// right ahead of its `-i`; a software server leaves it to the probe.
    #[tokio::test]
    async fn a_hardware_server_names_the_input_format() {
        let sources = || {
            vec![source(
                "abc",
                vec![nvdec_decodable_video_stream(), audio_stream("aac")],
            )]
        };
        let ahead_of_the_input = |arguments: &[String]| {
            let input = arguments.iter().position(|a| a == "-i").unwrap();
            arguments[..input + 2].join(" ")
        };
        let mut transcode = request("abc");
        transcode.video_codec = Some("h264".to_owned());
        transcode.allow_video_stream_copy = false;
        let hardware = nvenc_planner(sources())
            .plan(&transcode, false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            ahead_of_the_input(&hardware.arguments)
                .ends_with(" -f matroska -i file:/media/movie.mkv"),
            "{:?}",
            hardware.arguments
        );

        let mut copy = request("abc");
        copy.video_codec = Some("h264".to_owned());
        let remux = nvenc_planner(sources())
            .plan(&copy, false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            ahead_of_the_input(&remux.arguments)
                .ends_with(" -fflags +genpts -f matroska -i file:/media/movie.mkv"),
            "{:?}",
            remux.arguments
        );

        let software = planner(sources())
            .plan(&transcode, false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert!(
            !ahead_of_the_input(&software.arguments).contains("-f "),
            "{:?}",
            software.arguments
        );
    }

    /// The input format names the container the probe found
    /// (`InputContainer = mediaSource.Container`, the probed one upstream),
    /// not the file's extension: an `.ogv` file is read as Ogg, where `-f ogv`
    /// names no demuxer and ffmpeg refuses the input (gl-1861).
    #[tokio::test]
    async fn a_hardware_job_names_the_probed_input_format() {
        let mut ogv = source(
            "abc",
            vec![nvdec_decodable_video_stream(), audio_stream("aac")],
        );
        ogv.path = Some("/media/clip.ogv".to_owned());
        ogv.container = Some("ogg".to_owned());
        let mut transcode = request("abc");
        transcode.video_codec = Some("h264".to_owned());
        transcode.allow_video_stream_copy = false;
        let plan = nvenc_planner(vec![ogv])
            .plan(&transcode, false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains(" -f ogg -i file:/media/clip.ogv"), "{args}");
    }

    /// This machine's actual ffmpeg n9.0.1: the CUDA filters are present but
    /// `tonemap_cuda` and `alphasrc` are not — they are jellyfin-ffmpeg
    /// additions. `IsCudaFullSupported` therefore fails and upstream degrades
    /// to GPU encode only, which is why Jellyfin ships its own ffmpeg build.
    #[tokio::test]
    async fn a_stock_ffmpeg_degrades_to_gpu_encode_only() {
        let stock = FfmpegCapabilities::builder()
            .platform(ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux)
            .encoders(["h264_nvenc", "hevc_nvenc", "av1_nvenc", "libx264"])
            .hwaccels(["cuda", "vaapi", "qsv", "vulkan", "opencl"])
            .filters(
                ferrofin_mediaencoding::encoder::REQUIRED_FILTERS
                    .into_iter()
                    .filter(|f| *f != "tonemap_cuda" && *f != "alphasrc"),
            )
            .all_filter_options(true)
            // The option probe is separate from the filter list, so an absent
            // filter has to be said twice to be modelled honestly.
            .filter_option(
                ferrofin_mediaencoding::encoding_helper::hw::FilterOption::TonemapCudaName,
                false,
            )
            .ffmpeg_version(ferrofin_mediaencoding::encoder::FfmpegVersion::with_build(
                9, 0, 1,
            ))
            .build();
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![nvdec_decodable_video_stream(), audio_stream("aac")],
                )],
                live_streams: HashMap::new(),
            }),
            stock,
            EncodingOptions {
                enable_hardware_encoding: true,
                hardware_acceleration_type: HardwareAccelerationType::nvenc,
                encoder_preset: EncoderPreset::medium,
                ..EncodingOptions::default()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_width = Some(1280);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        // GPU encode is kept...
        assert!(args.contains("-c:v h264_nvenc -preset p4"), "{args}");
        // ...but nothing is asked of a device that cannot do the filtering:
        // no device graph, no hardware decode, no CUDA filter.
        assert!(
            !without_temp_dir(&args).contains("-init_hw_device"),
            "{args}"
        );
        assert!(!without_temp_dir(&args).contains("-hwaccel"), "{args}");
        assert!(!without_temp_dir(&args).contains("_cuda"), "{args}");
        assert!(args.contains("-vf setparams="), "{args}");
        assert!(args.contains("format=yuv420p"), "{args}");
    }

    #[tokio::test]
    async fn the_software_graphical_burn_still_maps_its_own_labelled_output() {
        // The other direction of `map_args`'s switch. Ferrofin's software
        // overlay graph DOES label its output, so this path must keep asking
        // for `[v]` — dropping it here fails live with "Output with label 'v'
        // does not exist in any defined filter graph".
        let p = planner(vec![source(
            "abc",
            vec![
                nvdec_decodable_video_stream(),
                audio_stream("aac"),
                subtitle_stream("pgssub", 2),
            ],
        )]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-map [v]"), "{args}");
        assert!(args.contains("[0:2]scale,"), "{args}");
        assert!(
            args.contains(
                "[sub];[0:0]setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
                 format=yuv420p[main];[main][sub]overlay=eof_action=pass:repeatlast=0[v]"
            ),
            "{args}"
        );
        // ...and no negative map, because this graph's output IS labelled.
        assert!(!args.contains("-map -0:0"), "{args}");
    }

    #[tokio::test]
    async fn filter_pads_use_the_mapped_index_not_the_streams_own() {
        // ffmpeg numbers streams by position, so a source whose stream indices
        // are not contiguous makes the two disagree. Every other fixture here
        // is contiguous, which hides it.
        // Every stream's own index differs from its position, including the
        // video's — a fixture where the video sits at 0 makes the two spellings
        // agree for it and hides half the question.
        let mut video = nvdec_decodable_video_stream();
        video.index = 2;
        let mut audio = audio_stream("aac");
        audio.index = 5;
        let mut sub = subtitle_stream("pgssub", 9);
        sub.index = 9;
        let p = nvenc_planner(vec![source("abc", vec![video, audio, sub])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(9);
        req.subtitle_method = Some("Encode".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        // The subtitle is the third stream, so its pad is 2 — not 9.
        assert!(args.contains("[0:2]scale,scale="), "{args}");
        assert!(!args.contains("[0:9]"), "{args}");
        // The video pad and the negative map agree with each other, and both
        // use the position (0) rather than the video's own index (2).
        assert!(args.contains("[0:0]setparams="), "{args}");
        assert!(args.contains("-map -0:0"), "{args}");
        assert!(!args.contains("-map -0:2"), "{args}");
    }

    #[tokio::test]
    async fn an_unsupported_accelerator_keeps_the_software_transcode() {
        use ferrofin_mediaencoding::encoding_helper::hw::Platform;
        // The accelerators Ferrofin does not support. Naming a vendor encoder
        // without its chain gives no preset, no rate control, no scaler and a
        // silently dropped subtitle — strictly worse than the software
        // transcode these servers get instead. Unsupported by decision, not by
        // omission: without the hardware to verify them on, an unverified
        // hardware pipeline is how you ship silent green frames. VideoToolbox
        // is supported, but only on macOS: on Linux it runs in software too.
        //
        // AMF on Windows would also pick a d3d11va decoder for the source; with
        // no device arguments the frames still decode in software, so the
        // software chain ends in `yuv420p`, never a hardware decoder's `nv12`.
        for (accel, platform) in [
            (HardwareAccelerationType::amf, Platform::Linux),
            (HardwareAccelerationType::amf, Platform::Windows),
            (HardwareAccelerationType::videotoolbox, Platform::Linux),
            (HardwareAccelerationType::rkmpp, Platform::Linux),
            (HardwareAccelerationType::v4l2m2m, Platform::Linux),
        ] {
            let caps = FfmpegCapabilities::builder()
                .platform(platform)
                .encoders([
                    "libx264",
                    "h264_vaapi",
                    "h264_qsv",
                    "h264_amf",
                    "h264_rkmpp",
                ])
                .hwaccels(["cuda", "vaapi", "qsv", "d3d11va", "opencl", "vulkan"])
                .filters(ferrofin_mediaencoding::encoder::REQUIRED_FILTERS)
                .all_filter_options(true)
                .ffmpeg_version(ferrofin_mediaencoding::encoder::FfmpegVersion::with_build(
                    7, 0, 1,
                ))
                .build();
            let p = planner_over_caps(
                Arc::new(FakeMediaSources {
                    sources: vec![source(
                        "abc",
                        vec![nvdec_decodable_video_stream(), audio_stream("aac")],
                    )],
                    live_streams: HashMap::new(),
                }),
                caps,
                EncodingOptions {
                    enable_hardware_encoding: true,
                    hardware_acceleration_type: accel,
                    ..EncodingOptions::default()
                },
            );
            let mut req = request("abc");
            req.video_codec = Some("h264".to_owned());
            req.allow_video_stream_copy = false;
            req.max_width = Some(1280);
            let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
            let args = plan.arguments.join(" ");
            assert!(args.contains("-c:v libx264"), "{accel:?}: {args}");
            // The bound the client asked for still reaches the scaler...
            assert!(args.contains("scale="), "{accel:?}: {args}");
            assert!(
                args.contains(",format=yuv420p ") && !args.contains("nv12"),
                "{accel:?} {platform:?}: {args}"
            );
            // ...and no half-wired device pipeline is emitted.
            assert!(
                !without_temp_dir(&args).contains("-init_hw_device"),
                "{accel:?}: {args}"
            );
            assert!(
                !without_temp_dir(&args).contains("-hwaccel"),
                "{accel:?}: {args}"
            );
            // Decoded in software, so ffmpeg may still scale a changed size.
            assert_eq!(
                noautoscale_position(&plan.arguments),
                None,
                "{accel:?}: {args}"
            );
        }
    }

    /// Writes an ffmpeg stub that reports `driver` on stderr and points the
    /// planner's VAAPI prober at it.
    fn stub_vaapi_ffmpeg(dir: &std::path::Path, driver: &str) {
        let path = dir.join("stub-ffmpeg");
        crate::test_exec::stub_script(&path, &format!("echo 'VAAPI driver: {driver}' >&2\n"));
        FAKE_FFMPEG.with(|p| *p.borrow_mut() = path.to_string_lossy().into_owned());
    }

    fn vaapi_caps() -> FfmpegCapabilities {
        FfmpegCapabilities::builder()
            .platform(ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux)
            .encoders(["h264_vaapi", "hevc_vaapi", "libx264"])
            .hwaccels(["vaapi", "drm", "opencl", "vulkan"])
            .filters(ferrofin_mediaencoding::encoder::REQUIRED_FILTERS)
            .all_filter_options(true)
            .os_version(ferrofin_mediaencoding::encoder::FfmpegVersion::new(6, 1))
            .ffmpeg_version(ferrofin_mediaencoding::encoder::FfmpegVersion::with_build(
                7, 0, 1,
            ))
            .build()
    }

    fn vaapi_options() -> EncodingOptions {
        EncodingOptions {
            enable_hardware_encoding: true,
            hardware_acceleration_type: HardwareAccelerationType::vaapi,
            // `/dev/null` rather than a real `/dev/dri/renderD*`: the node is
            // resolved with `fs::metadata`, so naming a real render node makes
            // the expected argument depend on whether the machine running the
            // tests has a GPU. It does not on CI. `/dev/null` is a character
            // device, the same class of node, and exists everywhere.
            vaapi_device: Some("/dev/null".to_owned()),
            enable_intel_low_power_h264_hw_encoder: true,
            hardware_decoding_codecs: vec!["h264".to_owned(), "hevc".to_owned()],
            ..EncodingOptions::default()
        }
    }

    /// The `-c:v` a VAAPI server with `av1_vaapi` in its ffmpeg picks for a
    /// client's `video_codec` request against an XviD source.
    async fn vaapi_encoder_for_request(
        video_codec: &str,
        allow_av1: bool,
        allow_hevc: bool,
    ) -> String {
        let dir = tempfile::tempdir().unwrap();
        stub_vaapi_ffmpeg(dir.path(), "Intel iHD driver");
        let caps = FfmpegCapabilities::builder()
            .platform(ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux)
            .encoders(["h264_vaapi", "hevc_vaapi", "av1_vaapi", "libx264"])
            .hwaccels(["vaapi", "drm", "opencl", "vulkan"])
            .filters(ferrofin_mediaencoding::encoder::REQUIRED_FILTERS)
            .all_filter_options(true)
            .os_version(ferrofin_mediaencoding::encoder::FfmpegVersion::new(6, 1))
            .ffmpeg_version(ferrofin_mediaencoding::encoder::FfmpegVersion::with_build(
                7, 0, 1,
            ))
            .build();
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![video_stream("mpeg4"), audio_stream("mp3")],
                )],
                live_streams: HashMap::new(),
            }),
            caps,
            EncodingOptions {
                allow_av1_encoding: allow_av1,
                allow_hevc_encoding: allow_hevc,
                ..vaapi_options()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some(video_codec.to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let pos = plan.arguments.iter().position(|a| a == "-c:v").unwrap();
        plan.arguments[pos + 1].clone()
    }

    #[tokio::test]
    async fn disallowed_encodings_are_not_the_transcode_target() {
        for (codecs, allow_av1, allow_hevc, expected) in [
            ("av1,hevc,h264", false, true, "hevc_vaapi"),
            ("av1,hevc,h264", false, false, "h264_vaapi"),
            ("av1,hevc,h264", true, true, "av1_vaapi"),
            ("vp9,av1,h264", false, false, "vp9"),
            ("vp9,av1,h264", true, false, "vp9"),
            ("vp9,hevc,h264", false, false, "vp9"),
            ("vp9,hevc,h264", false, true, "vp9"),
            ("vp9,h265,h264", false, false, "vp9"),
            ("av1,hevc", false, false, "av1_vaapi"),
        ] {
            assert_eq!(
                vaapi_encoder_for_request(codecs, allow_av1, allow_hevc).await,
                expected,
                "{codecs} with AllowAv1Encoding={allow_av1}, AllowHevcEncoding={allow_hevc}"
            );
        }
    }

    /// `GetEncoderParam`'s VAAPI arm keys on `IsVaapiDeviceInteliHD`, which
    /// only the per-job probe learns: an explicit preset on a probed iHD device
    /// becomes `-compression_level`. The boot capabilities the encoding helper
    /// was built with never carry the driver, so reading those would leave the
    /// arm dead on every Intel server.
    #[tokio::test]
    async fn a_probed_ihd_device_maps_the_preset_to_compression_level() {
        let dir = tempfile::tempdir().unwrap();
        stub_vaapi_ffmpeg(dir.path(), "Intel iHD driver");
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![nvdec_decodable_video_stream(), audio_stream("aac")],
                )],
                live_streams: HashMap::new(),
            }),
            vaapi_caps(),
            EncodingOptions {
                encoder_preset: EncoderPreset::slow,
                ..vaapi_options()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");

        assert!(args.contains("-c:v h264_vaapi"), "{args}");
        assert!(args.contains(" -compression_level 3"), "{args}");
    }

    /// `GetVideoBitrateParam`'s VAAPI arm keys on `IsVaapiDeviceInteli965`,
    /// which only the per-job probe learns: VBR, but CBR on an i965 device.
    #[tokio::test]
    async fn a_probed_vaapi_driver_picks_the_rate_control_mode() {
        for (driver, rc_mode) in [
            ("Intel iHD driver", "VBR"),
            ("Intel i965 driver", "CBR"),
            ("Mesa Gallium driver 24.0.0 for AMD Radeon", "VBR"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            stub_vaapi_ffmpeg(dir.path(), driver);
            let p = planner_over_caps(
                Arc::new(FakeMediaSources {
                    sources: vec![source(
                        "abc",
                        vec![nvdec_decodable_video_stream(), audio_stream("aac")],
                    )],
                    live_streams: HashMap::new(),
                }),
                vaapi_caps(),
                vaapi_options(),
            );
            let mut req = request("abc");
            req.video_codec = Some("h264".to_owned());
            req.allow_video_stream_copy = false;
            req.video_bitrate = Some(3_000_000);
            let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
            let args = plan.arguments.join(" ");

            assert!(args.contains("-c:v h264_vaapi"), "{driver}: {args}");
            assert!(
                args.contains(&format!(
                    " -rc_mode {rc_mode} -b:v 3000000 -maxrate 3000000 -bufsize 6000000"
                )),
                "{driver}: {args}"
            );
        }
    }

    #[tokio::test]
    async fn a_probed_ihd_device_reaches_the_command_line() {
        // The probe is the ONLY source of the driver, and this is what
        // connects it: without the prober wired in, the planner reads boot
        // capabilities where every VAAPI flag is false, and every Intel server
        // silently takes the unknown-vendor branch.
        let dir = tempfile::tempdir().unwrap();
        stub_vaapi_ffmpeg(dir.path(), "Intel iHD driver");
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![nvdec_decodable_video_stream(), audio_stream("aac")],
                )],
                live_streams: HashMap::new(),
            }),
            vaapi_caps(),
            vaapi_options(),
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_width = Some(1280);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");

        // The configured render node reaches the device argument -- it was
        // empty until the node was resolved from the options.
        assert!(
            args.contains("-init_hw_device vaapi=va:/dev/null,driver=iHD"),
            "{args}"
        );
        assert!(args.contains("-c:v h264_vaapi"), "{args}");
        assert!(
            args.contains("scale_vaapi=w=1280:h=720:format=nv12"),
            "{args}"
        );
        // Intel's low-power encoder block, which only iHD/i965 have.
        assert!(args.contains("-low_power 1"), "{args}");
    }

    #[tokio::test]
    async fn the_amd_opencl_vendor_reaches_ffmpeg_as_one_argument() {
        // The device graph is one string, and AMD's OpenCL tonemap names its
        // vendor with spaces in it. A whitespace split handed ffmpeg
        // `device_vendor="Advanced`, `Micro` and `Devices"` as three arguments.
        let dir = tempfile::tempdir().unwrap();
        stub_vaapi_ffmpeg(dir.path(), "Mesa Gallium driver 24.0.0 for AMD Radeon");
        let mut video = hdr_4k_video_stream("hevc");
        video.pixel_format = Some("yuv420p10le".to_owned());
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", vec![video, audio_stream("aac")])],
                live_streams: HashMap::new(),
            }),
            vaapi_caps(),
            EncodingOptions {
                enable_tonemapping: true,
                ..vaapi_options()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(
            plan.arguments
                .iter()
                .any(|a| a == "opencl=ocl:.0,device_vendor=Advanced Micro Devices"),
            "{:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn an_unrecognised_vaapi_driver_gets_no_device_and_no_low_power() {
        // Real hardware lands here: NVIDIA's VAAPI shim reports a driver name
        // none of the three match. The chain still runs, but nothing Intel-only
        // is asked for.
        let dir = tempfile::tempdir().unwrap();
        stub_vaapi_ffmpeg(dir.path(), "VA-API NVDEC driver");
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![nvdec_decodable_video_stream(), audio_stream("aac")],
                )],
                live_streams: HashMap::new(),
            }),
            vaapi_caps(),
            vaapi_options(),
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(!args.contains("driver=iHD"), "{args}");
        assert!(!without_temp_dir(&args).contains("-low_power"), "{args}");
        // ...but the VAAPI pipeline itself still runs.
        assert!(args.contains("-c:v h264_vaapi"), "{args}");
        assert!(args.contains("scale_vaapi="), "{args}");
    }

    #[tokio::test]
    async fn only_an_amd_hevc_vaapi_hls_encode_extracts_the_extradata() {
        // AMD's HEVC encoder writes in-band parameter sets that disagree with
        // the extradata, which breaks `hvc1` decoding. The probed driver is the
        // only source of the AMD flag, so this goes through the prober.
        const AMD: &str = "Mesa Gallium driver 24.0.0 for AMD Radeon";
        const EXTRACT: &str = "-flags:v -global_header -bsf:v extract_extradata=remove=0";
        for (driver, codec, kind, expected) in [
            (AMD, "hevc", PlaylistKind::Vod, true),
            (AMD, "h264", PlaylistKind::Vod, false),
            ("Intel iHD driver", "hevc", PlaylistKind::Vod, false),
            (AMD, "hevc", PlaylistKind::Progressive, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            stub_vaapi_ffmpeg(dir.path(), driver);
            let p = planner_over_caps(
                Arc::new(FakeMediaSources {
                    sources: vec![source(
                        "abc",
                        vec![nvdec_decodable_video_stream(), audio_stream("aac")],
                    )],
                    live_streams: HashMap::new(),
                }),
                vaapi_caps(),
                EncodingOptions {
                    allow_hevc_encoding: true,
                    ..vaapi_options()
                },
            );
            let mut req = request("abc");
            req.video_codec = Some(codec.to_owned());
            req.allow_video_stream_copy = false;
            let plan = p.plan(&req, false, None, kind).await.unwrap();
            let args = plan.arguments.join(" ");
            assert!(args.contains(&format!("-c:v {codec}_vaapi")), "{args}");
            assert_eq!(
                args.contains(EXTRACT),
                expected,
                "{driver} {codec} {kind:?}: {args}"
            );
        }
    }

    /// A QSV-capable ffmpeg on `platform`.
    fn qsv_caps(
        platform: ferrofin_mediaencoding::encoding_helper::hw::Platform,
    ) -> FfmpegCapabilities {
        FfmpegCapabilities::builder()
            .platform(platform)
            .encoders(["h264_qsv", "hevc_qsv", "libx264"])
            .hwaccels(["qsv", "vaapi", "d3d11va", "opencl", "drm"])
            .filters(ferrofin_mediaencoding::encoder::REQUIRED_FILTERS)
            .all_filter_options(true)
            // Inside the i915 hang range (5.18 - 6.1.3), which the workaround
            // below depends on.
            .os_version(ferrofin_mediaencoding::encoder::FfmpegVersion::new(6, 1))
            .ffmpeg_version(ferrofin_mediaencoding::encoder::FfmpegVersion::with_build(
                7, 0, 1,
            ))
            .build()
    }

    async fn qsv_plan(
        platform: ferrofin_mediaencoding::encoding_helper::hw::Platform,
        tonemap: bool,
    ) -> String {
        let mut video = nvdec_decodable_video_stream();
        if tonemap {
            video.pixel_format = Some("yuv420p10le".to_owned());
            video.bit_depth = Some(10);
            video.color_transfer = Some("smpte2084".to_owned());
            video.codec = Some("hevc".to_owned());
        }
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", vec![video, audio_stream("aac")])],
                live_streams: HashMap::new(),
            }),
            qsv_caps(platform),
            EncodingOptions {
                enable_hardware_encoding: true,
                hardware_acceleration_type: HardwareAccelerationType::qsv,
                // See the note in `vaapi_options`: a real render node would
                // make this assertion depend on the test machine having a GPU.
                qsv_device: Some("/dev/null".to_owned()),
                enable_tonemapping: tonemap,
                enable_intel_low_power_h264_hw_encoder: true,
                hardware_decoding_codecs: vec!["h264".to_owned(), "hevc".to_owned()],
                ..EncodingOptions::default()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_width = Some(1280);
        req.video_bitrate = Some(3_000_000);
        p.plan(&req, false, None, PlaylistKind::Vod)
            .await
            .unwrap()
            .arguments
            .join(" ")
    }

    #[tokio::test]
    async fn linux_qsv_derives_its_device_from_the_vaapi_one() {
        use ferrofin_mediaencoding::encoding_helper::hw::Platform;
        let args = qsv_plan(Platform::Linux, false).await;
        // QSV is a layer over VAAPI here, and the device graph says so — the
        // configured render node reaches the VAAPI device, and QSV derives.
        assert!(
            args.contains(
                "-init_hw_device vaapi=va:/dev/null,driver=iHD -init_hw_device qsv=qs@va -filter_hw_device qs"
            ),
            "{args}"
        );
        assert!(
            args.contains("scale_vaapi=w=1280:h=720:format=nv12:extra_hw_frames=24"),
            "{args}"
        );
        assert!(
            args.contains("hwmap=derive_device=qsv,format=qsv"),
            "{args}"
        );
        assert!(args.contains("-c:v h264_qsv -low_power 1"), "{args}");
        // The QSV rate-control shape, VBR via maxrate = bitrate + 1.
        assert!(
            args.contains(
                "-mbbrc 1 -b:v 3000000 -maxrate 3000001 -rc_init_occupancy 6000000 -bufsize 12000000"
            ),
            "{args}"
        );
        // QSV's forced I-frames are not IDR frames until `forced_idr` says so,
        // and only IDR frames can cut a segment (not yet run on an Intel GPU).
        assert!(
            args.contains("-forced_idr:v:0 1 -force_key_frames:0 expr:gte(t,n_forced*3)"),
            "{args}"
        );
    }

    #[tokio::test]
    async fn the_libsvtav1_gop_is_one_segment_of_output_frames() {
        // libsvtav1 forces a keyframe at every segment boundary, and keeps
        // upstream's GOP, sized in output frames: the `-r` a `MaxFramerate`
        // sets, else the rate ffmpeg guesses and encodes at.
        for (average, real, max_framerate, gop) in [
            (None, Some(23.976), None, Some(72)),
            (Some(59.94), Some(59.94), Some(30.0), Some(90)),
            // A VFR phone clip: its average (24.04) would give 73 and cut
            // 4.9 s / 2.4 s segments.
            (Some(24.04), Some(30.0), None, Some(90)),
            // A millisecond timestamp grid: ffmpeg encodes at the average, not
            // at the real 1000 that upstream sizes a 100 s GOP by.
            (Some(30.0), Some(1000.0), None, Some(90)),
            // ffmpeg's bounds: a real 240 fps source, a real rate of 210 or
            // less, an average of 70 or more, and no usable average all keep
            // the real rate.
            (Some(240.0), Some(240.0), None, Some(720)),
            (Some(30.0), Some(210.0), None, Some(630)),
            (Some(70.0), Some(1000.0), None, Some(3000)),
            (Some(120.0), Some(1000.0), None, Some(3000)),
            (Some(0.0), Some(1000.0), None, Some(3000)),
            (None, Some(1000.0), None, Some(3000)),
            // No real rate, no GOP, as upstream.
            (Some(23.976), None, None, None),
        ] {
            let video = MediaStream {
                average_frame_rate: average,
                real_frame_rate: real,
                ..video_stream("mpeg4")
            };
            let p = planner_over_caps(
                Arc::new(FakeMediaSources {
                    sources: vec![source("abc", vec![video, audio_stream("aac")])],
                    live_streams: HashMap::new(),
                }),
                FfmpegCapabilities::builder()
                    .encoders(["libx264", "libsvtav1"])
                    .build(),
                EncodingOptions {
                    allow_av1_encoding: true,
                    ..EncodingOptions::default()
                },
            );
            let mut req = request("abc");
            req.video_codec = Some("av1".to_owned());
            req.allow_video_stream_copy = false;
            req.max_framerate = max_framerate;
            let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
            let args = plan.arguments.join(" ");
            assert!(args.contains("-c:v libsvtav1"), "{args}");
            let case = format!("{average:?}/{real:?}/{max_framerate:?}: {args}");
            match gop {
                Some(gop) => assert!(
                    args.contains(&format!("-g:v:0 {gop} -keyint_min:v:0 {gop}")),
                    "{case}"
                ),
                None => assert!(!args.contains("-g:v:0"), "{case}"),
            }
            assert!(
                args.contains("-force_key_frames:0 expr:gte(t,n_forced*3)"),
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn the_i915_workaround_reaches_the_command_line_at_last() {
        use ferrofin_mediaencoding::encoding_helper::hw::Platform;
        // Ported in phase 4c but unreachable until QSV was wired: the hang
        // needs an Intel decode feeding an OpenCL tonemap on kernel 5.18-6.1.3.
        let args = qsv_plan(Platform::Linux, true).await;
        assert!(args.contains("-async_depth 1"), "{args}");
        assert!(args.contains("tonemap_opencl="), "{args}");
        assert!(
            args.contains("hwmap=derive_device=qsv:mode=write:reverse=1:extra_hw_frames=16"),
            "{args}"
        );

        // Without the tonemap there is nothing to work around.
        let plain = qsv_plan(Platform::Linux, false).await;
        assert!(
            !without_temp_dir(&plain).contains("-async_depth"),
            "{plain}"
        );
    }

    #[tokio::test]
    async fn windows_qsv_sits_on_d3d11_instead() {
        use ferrofin_mediaencoding::encoding_helper::hw::Platform;
        let args = qsv_plan(Platform::Windows, false).await;
        assert!(
            args.contains(
                "-init_hw_device d3d11va=dx11:,vendor=0x8086 -init_hw_device qsv=qs@dx11 -filter_hw_device qs"
            ),
            "{args}"
        );
        // The relay into QSV, and the pool-forcing option d3d11va needs.
        assert!(
            args.contains("hwmap=derive_device=qsv,vpp_qsv=w=1280:h=720:format=nv12:passthrough=0"),
            "{args}"
        );
        // No VAAPI anywhere on this platform.
        assert!(!without_temp_dir(&args).contains("vaapi"), "{args}");
    }

    #[tokio::test]
    async fn a_dolby_vision_copy_strips_the_metadata_the_client_cannot_play() {
        // The whole point of the bitstream filters: this file copies through to
        // an HDR10 client instead of being re-encoded.
        let mut video = video_stream("hevc");
        invalid_dovi(&mut video);
        video.nal_length_size = Some("4".to_owned());
        let p = planner(vec![source("abc", vec![video, audio_stream("aac")])]);
        let mut req = request("abc");
        req.video_codec = Some("copy".to_owned());
        // The client declares its range support per codec in the query string,
        // which is how a real player says "I can play DOVI".
        req.query_string = "hevc-rangetype=DOVI".to_owned();
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-c:v copy"), "{args}");
        // The generic stripper, because this ffmpeg was probed without
        // `hevc_metadata=remove_dovi`. Both spellings are pinned in
        // `bitstream.rs`; what matters here is that the removal reaches the
        // command line at all, appended to the same `-bsf:v` as a filter chain.
        assert!(
            args.contains("-bsf:v hevc_mp4toannexb,dovi_rpu=strip=1"),
            "{args}"
        );
    }

    /// `IsDoviRemoved` reaches the plan for the master playlist: true when the
    /// client needs the Dolby Vision metadata gone and this ffmpeg can remove
    /// it, false when the build has no filter that can (upstream's
    /// `CanEncoderRemoveDynamicHdrMetadata`, the test capabilities' default).
    #[tokio::test]
    async fn the_plan_records_whether_dolby_vision_is_stripped() {
        use ferrofin_mediaencoding::BsfOption;
        let mut video = video_stream("hevc");
        invalid_dovi(&mut video);
        video.nal_length_size = Some("4".to_owned());
        let mut req = request("abc");
        req.video_codec = Some("copy".to_owned());
        req.query_string = "hevc-rangetype=DOVI".to_owned();
        for (supports_strip, expected) in [(true, true), (false, false)] {
            let p = planner_over_caps(
                Arc::new(FakeMediaSources {
                    sources: vec![source("abc", vec![video.clone(), audio_stream("aac")])],
                    live_streams: HashMap::new(),
                }),
                FfmpegCapabilities::builder()
                    .bsf_option(BsfOption::DoviRpuStrip, supports_strip)
                    .build(),
                EncodingOptions::default(),
            );
            let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
            assert_eq!(
                plan.is_dovi_removed, expected,
                "strip filter: {supports_strip}"
            );
            assert!(!plan.is_hdr10_plus_removed);
        }

        // `IsHdr10PlusRemoved`: a Dolby Vision client is confused by HDR10+
        // beside a valid profile 8.1 layer, and this build can strip it.
        let mut both = video_stream("hevc");
        both.color_transfer = Some("smpte2084".to_owned());
        both.color_primaries = Some("bt2020".to_owned());
        both.color_space = Some("bt2020nc".to_owned());
        both.dv_profile = Some(8);
        both.dv_bl_signal_compatibility_id = Some(1);
        both.rpu_present_flag = Some(1);
        both.bl_present_flag = Some(1);
        both.hdr10_plus_present_flag = Some(true);
        both.nal_length_size = Some("4".to_owned());
        assert_eq!(
            both.video_range_type(),
            ferrofin_model::data::VideoRangeType::DoviWithHdr10Plus
        );
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", vec![both, audio_stream("aac")])],
                live_streams: HashMap::new(),
            }),
            FfmpegCapabilities::builder()
                .bsf_option(BsfOption::HevcMetadataRemoveHdr10Plus, true)
                .build(),
            EncodingOptions::default(),
        );
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(plan.is_hdr10_plus_removed);
        assert!(!plan.is_dovi_removed);
    }

    #[tokio::test]
    async fn a_stream_already_in_annex_b_gets_no_bitstream_filter() {
        // Upstream's `NalLengthSize == "0"` gate, which suppresses the metadata
        // removal as well as the container fixup — so the Dolby Vision RPU
        // survives here even though the client asked for it gone.
        let mut video = video_stream("hevc");
        invalid_dovi(&mut video);
        video.nal_length_size = Some("0".to_owned());
        let p = planner(vec![source("abc", vec![video, audio_stream("aac")])]);
        let mut req = request("abc");
        req.video_codec = Some("copy".to_owned());
        // The client declares its range support per codec in the query string,
        // which is how a real player says "I can play DOVI".
        req.query_string = "hevc-rangetype=DOVI".to_owned();
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(!plan.arguments.join(" ").contains("-bsf:v"));
    }

    /// A Dolby Vision profile 8.1 video on an HDR10 base layer
    /// (`DOVIWithHDR10`), in MP4 framing.
    fn dovi_p8_1(codec: &str) -> MediaStream {
        let video = MediaStream {
            color_transfer: Some("smpte2084".to_owned()),
            color_primaries: Some("bt2020".to_owned()),
            color_space: Some("bt2020nc".to_owned()),
            dv_profile: Some(8),
            dv_level: Some(6),
            dv_bl_signal_compatibility_id: Some(1),
            rpu_present_flag: Some(1),
            bl_present_flag: Some(1),
            nal_length_size: (codec == "hevc").then(|| "4".to_owned()),
            ..video_stream(codec)
        };
        assert_eq!(
            video.video_range_type(),
            ferrofin_model::data::VideoRangeType::DoviWithHdr10
        );
        video
    }

    /// The plan for [`dovi_p8_1`] from a client playing `codec` or H.264 with
    /// the range types `ranges`, on an ffmpeg with or without the Dolby Vision
    /// strip filters.
    async fn dovi_fallback_plan(
        codec: &str,
        ranges: &str,
        strip: bool,
        kind: PlaylistKind,
        container: Option<&str>,
    ) -> TranscodePlan {
        use ferrofin_mediaencoding::BsfOption;
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", vec![dovi_p8_1(codec), audio_stream("aac")])],
                live_streams: HashMap::new(),
            }),
            FfmpegCapabilities::builder()
                .bsf_option(BsfOption::HevcMetadataRemoveDovi, strip)
                .bsf_option(BsfOption::Av1MetadataRemoveDovi, strip)
                .bsf_option(BsfOption::DoviRpuStrip, strip)
                .build(),
            EncodingOptions::default(),
        );
        let mut req = request("abc");
        req.segment_container = Some("mp4".to_owned());
        req.video_codec = Some(format!("{codec},h264"));
        req.output_container = container.map(str::to_owned);
        req.query_string = format!("{codec}-rangetype={ranges}");
        p.plan(&req, false, None, kind).await.unwrap()
    }

    /// Owner decision 2026-10-31 (gl-737): a Dolby Vision profile 8.1 stream
    /// copies to a client that plays HDR10 but did not list DOVI, as jellyfin-web
    /// on an HDR display declares it, with its RPU stripped in the copy's own
    /// `-bsf:v` chain. The plan records the strip, so the master playlist
    /// advertises no Dolby Vision, and fMP4 takes the plain HEVC tag, not the
    /// Dolby Vision branch (`-strict -2`). Upstream copies this stream with its
    /// RPU.
    #[tokio::test]
    async fn a_dolby_vision_fallback_copy_strips_the_rpu_for_a_client_without_dovi() {
        let hdr10 = "SDR,HDR10,HDR10Plus,HLG";
        for (codec, strip) in [
            (
                "hevc",
                "-bsf:v hevc_mp4toannexb,hevc_metadata=remove_dovi=1",
            ),
            ("av1", "-bsf:v av1_metadata=remove_dovi=1"),
        ] {
            let plan = dovi_fallback_plan(codec, hdr10, true, PlaylistKind::Vod, None).await;
            let args = plan.arguments.join(" ");
            assert!(args.contains("-c:v copy"), "{codec}: {args}");
            assert!(args.contains(strip), "{codec}: {args}");
            assert_eq!(args.matches("-bsf:v").count(), 1, "{codec}: {args}");
            assert!(plan.is_dovi_removed, "{codec}");
            assert!(!args.contains("-strict -2"), "{codec}: {args}");
            assert!(!args.contains("-tag:v:0 dav1"), "{codec}: {args}");
            if codec == "hevc" {
                assert!(args.contains("-tag:v:0 hvc1"), "{args}");
            }
        }
    }

    /// Where the RPU cannot be stripped the stream transcodes instead of going
    /// out with it: an ffmpeg without the filters, and a progressive copy into
    /// a container that takes no bitstream filter. A progressive MPEG-TS copy
    /// takes the strip.
    #[tokio::test]
    async fn a_dolby_vision_fallback_transcodes_where_the_rpu_cannot_be_stripped() {
        let hdr10 = "SDR,HDR10,HLG";
        let plan = dovi_fallback_plan("hevc", hdr10, false, PlaylistKind::Vod, None).await;
        let args = plan.arguments.join(" ");
        assert!(!args.contains("-c:v copy"), "{args}");
        assert!(!plan.is_dovi_removed);

        let plan =
            dovi_fallback_plan("hevc", hdr10, true, PlaylistKind::Progressive, Some("mkv")).await;
        let args = plan.arguments.join(" ");
        assert!(!args.contains("-c:v copy"), "{args}");

        let plan =
            dovi_fallback_plan("hevc", hdr10, true, PlaylistKind::Progressive, Some("ts")).await;
        let args = plan.arguments.join(" ");
        assert!(args.contains("-c:v copy"), "{args}");
        assert!(
            args.contains("-bsf:v hevc_mp4toannexb,hevc_metadata=remove_dovi=1"),
            "{args}"
        );
    }

    /// A Dolby Vision player copies the same stream with its RPU, on any
    /// ffmpeg, as upstream: nothing is stripped, and fMP4 takes the Dolby
    /// Vision branch (profile 8 keeps the `hvc1` tag, with `-strict -2`).
    #[tokio::test]
    async fn a_dolby_vision_player_copies_the_fallback_untouched() {
        for ranges in ["SDR,HDR10,DOVI", "SDR,HDR10,DOVIWithHDR10"] {
            let plan = dovi_fallback_plan("hevc", ranges, false, PlaylistKind::Vod, None).await;
            let args = plan.arguments.join(" ");
            assert!(args.contains("-c:v copy"), "{ranges}: {args}");
            assert!(
                args.contains("-bsf:v hevc_mp4toannexb "),
                "{ranges}: {args}"
            );
            assert!(
                !without_temp_dir(&args).contains("remove_dovi"),
                "{ranges}: {args}"
            );
            assert!(
                !without_temp_dir(&args).contains("dovi_rpu"),
                "{ranges}: {args}"
            );
            assert!(!plan.is_dovi_removed, "{ranges}");
        }
        // The fMP4 Dolby Vision branch follows upstream's `DOVI` check.
        let plan =
            dovi_fallback_plan("hevc", "SDR,HDR10,DOVI", true, PlaylistKind::Vod, None).await;
        let args = plan.arguments.join(" ");
        assert!(args.contains("-tag:v:0 hvc1 -strict -2"), "{args}");
    }

    #[tokio::test]
    async fn a_re_encode_never_gets_a_bitstream_filter() {
        // A fresh bitstream needs neither the fixup nor the strip.
        let mut video = nvdec_decodable_video_stream();
        video.codec = Some("hevc".to_owned());
        invalid_dovi(&mut video);
        video.nal_length_size = Some("4".to_owned());
        let p = planner(vec![source("abc", vec![video, audio_stream("aac")])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        // The client declares its range support per codec in the query string,
        // which is how a real player says "I can play DOVI".
        req.query_string = "hevc-rangetype=DOVI".to_owned();
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(!plan.arguments.join(" ").contains("-bsf:v"));
    }

    #[tokio::test]
    async fn a_graphical_subtitle_maps_the_graph_output_not_the_video() {
        // The `[v]` pad belongs to Ferrofin's own software overlay graph. The
        // ported chains leave their output unlabeled for ffmpeg to pick up, so
        // naming `[v]` here would abort with "Output with label 'v' does not
        // exist in any defined filter graph".
        let p = nvenc_planner(vec![source(
            "abc",
            vec![
                nvdec_decodable_video_stream(),
                audio_stream("aac"),
                subtitle_stream("pgssub", 2),
            ],
        )]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(!args.contains("-map [v]"), "{args}");
        assert!(args.contains("-map 0:0 -map 0:1 -map -0:0"), "{args}");
        // The bitmap is pre-processed and uploaded, then composited on the GPU.
        assert!(args.contains("[0:2]scale,scale="), "{args}");
        assert!(args.contains("hwupload=derive_device=cuda[sub]"), "{args}");
        assert!(
            args.contains("overlay_cuda=eof_action=pass:repeatlast=0"),
            "{args}"
        );
        // ...and NOT with the premultiplied option, which is text-only.
        assert!(!without_temp_dir(&args).contains("alpha_format"), "{args}");
    }

    /// The hardware chains' subtitle pad is the ffmpeg index too: a Blu-ray
    /// source's TrueHD stream before the subtitle shifts it by one.
    #[tokio::test]
    async fn a_blu_ray_subtitle_pad_on_the_gpu_is_its_ffmpeg_index() {
        let mut src = source(
            "abc",
            vec![
                nvdec_decodable_video_stream(),
                audio_stream("truehd"),
                subtitle_stream("pgssub", 2),
            ],
        );
        src.video_type = Some(ferrofin_model::entities::VideoType::BluRay);
        let p = nvenc_planner(vec![src]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("[0:3]scale,scale="), "{args}");
    }

    #[tokio::test]
    async fn an_exact_requested_size_reaches_the_hardware_scaler() {
        // `Width`/`Height` are a different request from `MaxWidth`/`MaxHeight`:
        // one pins the output, the other bounds it. Dropping the exact pair
        // silently gives the client a different resolution than it asked for.
        let p = nvenc_planner(vec![source(
            "abc",
            vec![nvdec_decodable_video_stream(), audio_stream("aac")],
        )]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.width = Some(1280);
        req.height = Some(720);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("scale_cuda=w=1280:h=720"), "{args}");
    }

    #[tokio::test]
    async fn a_seek_shifts_the_subtitle_clock_on_the_hardware_path_too() {
        // The one that bit: a per-segment `-ss` restarts decoded frames at
        // PTS 0 (Ferrofin passes no `-copyts`), so the generated subtitle
        // source must start at zero and the `subtitles` filter be shifted
        // around instead. Starting the source at the seek would put it in a
        // time range the video never reaches and nothing would be drawn.
        // Verified against real ffmpeg: with the shift the burned frame is
        // byte-identical to the same moment rendered without a seek; without
        // it, it is not.
        let p = nvenc_planner(vec![source(
            "abc",
            vec![
                nvdec_decodable_video_stream(),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        )]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        let plan = p
            .plan(
                &at_segment(req.clone(), 10),
                false,
                Some(10),
                PlaylistKind::Vod,
            )
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        // Segment 10 of 3 s segments = 30 s in.
        assert!(args.contains("setpts=PTS+30/TB,subtitles="), "{args}");
        assert!(args.contains(",setpts=PTS-30/TB,hwupload"), "{args}");
        assert!(
            args.contains("alphasrc=s=1920x1080:r=10:start='0'"),
            "{args}"
        );

        // Segment 0 needs no shift at all.
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert!(!without_temp_dir(&plan.arguments.join(" ")).contains("setpts"));
    }

    /// A 1080i H.264 source at `rate` fps, re-encoded under `options` with a
    /// 1280-wide bound (so the software chain also scales) and, when given, a
    /// frame-rate cap: the joined ffmpeg arguments.
    async fn software_args(
        interlaced: bool,
        rate: f32,
        options: EncodingOptions,
        max_framerate: Option<f32>,
    ) -> String {
        let mut video = video_stream("h264");
        video.is_interlaced = interlaced;
        video.width = Some(1920);
        video.height = Some(1080);
        video.average_frame_rate = Some(rate);
        video.real_frame_rate = Some(rate);
        let p = planner_over_with(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", vec![video, audio_stream("aac")])],
                live_streams: HashMap::new(),
            }),
            false,
            &[],
            options,
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_width = Some(1280);
        req.max_framerate = max_framerate;
        p.plan(&req, false, None, PlaylistKind::Vod)
            .await
            .unwrap()
            .arguments
            .join(" ")
    }

    /// With no accelerator (the default) an interlaced source is deinterlaced
    /// in software, as upstream's `GetSwVidFilterChain` does whenever
    /// `IsDeinterlaceAvailable`: `yadif` or `bwdif` per "Deinterlacing
    /// method", at field rate (`=1`) with "Double the frame rate when
    /// deinterlacing" on and a source of 30 fps or less, behind the SDR
    /// `setparams` tag and ahead of the scale.
    #[rstest]
    #[case::yadif(
        ferrofin_model::entities::DeinterlaceMethod::yadif,
        false,
        25.0,
        "colorspace=bt709,yadif=0:-1:0,scale="
    )]
    #[case::bwdif(
        ferrofin_model::entities::DeinterlaceMethod::bwdif,
        false,
        25.0,
        "colorspace=bt709,bwdif=0:-1:0,scale="
    )]
    #[case::double_rate(
        ferrofin_model::entities::DeinterlaceMethod::yadif,
        true,
        25.0,
        "colorspace=bt709,yadif=1:-1:0,scale="
    )]
    #[case::double_rate_above_30_fps(
        ferrofin_model::entities::DeinterlaceMethod::yadif,
        true,
        59.94,
        "colorspace=bt709,yadif=0:-1:0,scale="
    )]
    #[tokio::test]
    async fn an_interlaced_source_deinterlaces_in_software(
        #[case] method: ferrofin_model::entities::DeinterlaceMethod,
        #[case] double_rate: bool,
        #[case] rate: f32,
        #[case] expected: &str,
    ) {
        let options = EncodingOptions {
            deinterlace_method: method,
            deinterlace_double_rate: double_rate,
            ..EncodingOptions::default()
        };
        let args = software_args(true, rate, options, None).await;
        assert!(args.contains(expected), "{args}");
    }

    /// A progressive source is not deinterlaced.
    #[tokio::test]
    async fn a_progressive_source_is_not_deinterlaced_in_software() {
        let args =
            without_temp_dir(&software_args(false, 25.0, EncodingOptions::default(), None).await);
        assert!(!args.contains("yadif") && !args.contains("bwdif"), "{args}");
    }

    /// `GetVideoProcessingFilterParam` adds the requested frame rate to the
    /// software chain too: at the end behind a deinterlacer, which needs the
    /// neighbouring frames (PR 17058), else at the head, so the rest of the
    /// chain filters only the frames kept. The rate prints as upstream's: the
    /// request's `float` widened to the `double?` `GetFramerateParam` returns.
    #[rstest]
    #[case::interlaced(
        true,
        24.0,
        concat!(
            "-vf setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,",
            "yadif=0:-1:0,",
            r"scale=trunc(min(max(iw\,ih*a)\,1280)/2)*2:trunc(ow/a/2)*2,",
            "format=yuv420p,fps=24 ",
        )
    )]
    #[case::progressive(
        false,
        24.0,
        concat!(
            "-vf fps=24,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,",
            r"scale=trunc(min(max(iw\,ih*a)\,1280)/2)*2:trunc(ow/a/2)*2,",
            "format=yuv420p ",
        )
    )]
    #[case::fractional(false, 23.976, "-vf fps=23.97599983215332,setparams=")]
    #[tokio::test]
    async fn a_frame_rate_cap_joins_the_software_chain(
        #[case] interlaced: bool,
        #[case] cap: f32,
        #[case] expected: &str,
    ) {
        let args = software_args(interlaced, 50.0, EncodingOptions::default(), Some(cap)).await;
        assert!(args.contains(expected), "{args}");
        assert_eq!(args.matches("fps=").count(), 1, "{args}");
    }

    /// `GetSwVidFilterChain` fits a burned-in bitmap subtitle to the output
    /// frame before the overlay (`GetGraphicalSubPreProcessFilters`): a plain
    /// rescale when the shapes match, a pad onto a transparent canvas when
    /// they do not. Overlaid at its authored size instead, a 1080p PGS on a
    /// 720p encode is drawn below the frame, and on 2160p video in its top-left
    /// quarter.
    ///
    /// A video rotated by 90 degrees is fitted as the scaler sees it,
    /// transposed (`swpInW`/`swpInH`); a video with no size has no frame to
    /// fit to, and its subtitle is overlaid as authored (`null`).
    #[rstest]
    #[case::downscaled(
        Some((1920, 1080)),
        None,
        Some(1280),
        (1920, 1080),
        "scale,scale=1280:720:fast_bilinear"
    )]
    #[case::larger_video(
        Some((3840, 2160)),
        None,
        None,
        (1920, 1080),
        "scale,scale=3840:2160:fast_bilinear"
    )]
    #[case::another_shape(
        Some((1920, 1080)),
        None,
        None,
        (720, 480),
        "scale,scale=-1:1080:fast_bilinear,crop,pad=max(1920\\,iw):max(1080\\,ih):\
         (ow-iw)/2:(oh-ih)/2:black@0,crop=1920:1080"
    )]
    #[case::rotated(
        Some((1080, 1920)),
        Some(90),
        None,
        (1920, 1080),
        "scale,scale=1920:1080:fast_bilinear"
    )]
    #[case::no_video_size(None, None, None, (1920, 1080), "null")]
    #[tokio::test]
    async fn a_software_bitmap_burn_in_fits_the_subtitle_to_the_output_frame(
        #[case] video_size: Option<(i32, i32)>,
        #[case] rotation: Option<i32>,
        #[case] max_width: Option<i32>,
        #[case] subtitle_size: (i32, i32),
        #[case] fit: &str,
    ) {
        let mut video = video_stream("h264");
        video.width = video_size.map(|(width, _)| width);
        video.height = video_size.map(|(_, height)| height);
        video.rotation = rotation;
        let mut sub = subtitle_stream("pgssub", 2);
        sub.width = Some(subtitle_size.0);
        sub.height = Some(subtitle_size.1);
        let p = planner(vec![source("abc", vec![video, audio_stream("aac"), sub])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_width = max_width;
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        let arguments = p
            .plan(&req, false, None, PlaylistKind::Vod)
            .await
            .unwrap()
            .arguments;
        let graph = arguments
            .iter()
            .position(|arg| arg == "-filter_complex")
            .and_then(|at| arguments.get(at + 1))
            .unwrap_or_else(|| panic!("no -filter_complex: {arguments:?}"));
        assert!(
            graph.starts_with(&format!("[0:2]{fit}[sub];[0:0]")),
            "{graph}"
        );
        assert!(
            graph.ends_with("[sub]overlay=eof_action=pass:repeatlast=0[v]"),
            "{graph}"
        );
    }

    /// `GetInputArgument` appends `GetGraphicalSubCanvasSize` after the input
    /// hardware arguments: a burned-in bitmap subtitle is decoded onto the
    /// canvas it was authored for (`-canvas_size WxH`, an input option), not
    /// one the size of the video. Never for a text subtitle, DVBSUB (a fixed
    /// 720x576), a subtitle that is not burned in, or one with no size.
    #[rstest]
    #[case::bitmap("pgssub", Some((1920, 1080)), "Encode", Some("1920x1080"))]
    #[case::bitmap_not_burned_in("pgssub", Some((1920, 1080)), "External", None)]
    #[case::bitmap_without_a_size("pgssub", None, "Encode", None)]
    #[case::dvbsub("dvbsub", Some((720, 576)), "Encode", None)]
    #[case::text("subrip", Some((1920, 1080)), "Encode", None)]
    #[tokio::test]
    async fn a_burned_in_bitmap_subtitle_is_decoded_on_its_own_canvas(
        #[case] codec: &str,
        #[case] size: Option<(i32, i32)>,
        #[case] method: &str,
        #[case] canvas: Option<&str>,
    ) {
        let mut video = video_stream("h264");
        video.width = Some(3840);
        video.height = Some(2160);
        let mut sub = subtitle_stream(codec, 2);
        sub.width = size.map(|(width, _)| width);
        sub.height = size.map(|(_, height)| height);
        sub.populate_computed_fields();
        let p = planner(vec![source("abc", vec![video, audio_stream("aac"), sub])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some(method.to_owned());
        let arguments = p
            .plan(&req, false, None, PlaylistKind::Vod)
            .await
            .unwrap()
            .arguments;
        let at = |flag: &str| arguments.iter().position(|arg| arg == flag);
        let given = at("-canvas_size").map(|flag| arguments[flag + 1].as_str());
        assert_eq!(given, canvas, "{arguments:?}");
        if given.is_some() {
            assert!(
                at("-canvas_size") < at("-i"),
                "an input option: {arguments:?}"
            );
        }
    }

    /// The burn-in graphs keep upstream's main-chain order: a text subtitle is
    /// drawn before the cap that ends a deinterlaced chain
    /// (`…,subtitles=…,fps=`), and a graphical one is overlaid on the base
    /// chain that carries it.
    #[rstest]
    #[case::text("subrip", "-vf")]
    #[case::graphical("pgssub", "-filter_complex")]
    #[tokio::test]
    async fn a_deinterlaced_burn_in_keeps_the_frame_rate_cap_last(
        #[case] codec: &str,
        #[case] flag: &str,
    ) {
        let mut video = video_stream("h264");
        video.is_interlaced = true;
        video.width = Some(1920);
        video.height = Some(1080);
        video.average_frame_rate = Some(50.0);
        let p = planner(vec![source(
            "abc",
            vec![video, audio_stream("aac"), subtitle_stream(codec, 2)],
        )]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_width = Some(1280);
        req.max_framerate = Some(24.0);
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        let arguments = p
            .plan(&req, false, None, PlaylistKind::Vod)
            .await
            .unwrap()
            .arguments;
        let graph = arguments
            .iter()
            .position(|arg| arg == flag)
            .and_then(|at| arguments.get(at + 1))
            .unwrap_or_else(|| panic!("no {flag}: {arguments:?}"));
        if flag == "-vf" {
            assert!(
                graph.starts_with(
                    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
                     yadif=0:-1:0,scale=trunc(min(max(iw\\,ih*a)\\,1280)/2)*2:trunc(ow/a/2)*2,\
                     format=yuv420p,subtitles="
                ) && graph.ends_with(",fps=24"),
                "{graph}"
            );
        } else {
            assert_eq!(
                graph,
                "[0:2]scale,scale=-1:720:fast_bilinear,crop,pad=max(1280\\,iw):max(720\\,ih):\
                 (ow-iw)/2:(oh-ih)/2:black@0,crop=1280:720[sub];\
                 [0:0]setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
                 yadif=0:-1:0,scale=trunc(min(max(iw\\,ih*a)\\,1280)/2)*2:trunc(ow/a/2)*2,\
                 format=yuv420p,fps=24[main];\
                 [main][sub]overlay=eof_action=pass:repeatlast=0[v]"
            );
        }
    }

    /// A frame-rate cap on a deinterlaced GPU chain goes behind the
    /// deinterlacer, which needs the neighbouring frames
    /// (`GetVideoProcessingFilterParam`, PR 17058); before it, a field-rate
    /// deinterlacer would also double the capped rate.
    #[tokio::test]
    async fn a_capped_interlaced_gpu_transcode_deinterlaces_before_the_cap() {
        let mut video = nvdec_decodable_video_stream();
        video.is_interlaced = true;
        video.average_frame_rate = Some(50.0);
        let p = nvenc_planner(vec![source("abc", vec![video, audio_stream("aac")])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_framerate = Some(24.0);
        let args = p
            .plan(&req, false, None, PlaylistKind::Vod)
            .await
            .unwrap()
            .arguments
            .join(" ");
        let deinterlace = args.find("yadif_cuda=").expect("deinterlaced");
        let cap = args.find("fps=24").expect("capped");
        assert!(deinterlace < cap, "{args}");
    }

    #[tokio::test]
    async fn an_interlaced_source_deinterlaces_on_the_gpu() {
        let mut video = nvdec_decodable_video_stream();
        video.is_interlaced = true;
        let p = nvenc_planner(vec![source("abc", vec![video, audio_stream("aac")])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("yadif_cuda="), "{args}");
    }

    #[tokio::test]
    async fn an_hdr_source_tonemaps_on_the_gpu() {
        let mut video = hdr_4k_video_stream("hevc");
        video.pixel_format = Some("yuv420p10le".to_owned());
        // Both switches are off by default and both are load-bearing here:
        // HEVC is not in the default hardware-decode list, and tonemapping is
        // opt-in.
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", vec![video, audio_stream("aac")])],
                live_streams: HashMap::new(),
            }),
            nvenc_caps_full(),
            EncodingOptions {
                enable_hardware_encoding: true,
                hardware_acceleration_type: HardwareAccelerationType::nvenc,
                encoder_preset: EncoderPreset::medium,
                enable_tonemapping: true,
                hardware_decoding_codecs: vec!["h264".to_owned(), "hevc".to_owned()],
                ..EncodingOptions::default()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("tonemap_cuda="), "{args}");
        // The colour properties describe the HDR source entering the graph.
        assert!(
            args.contains("setparams=color_primaries=bt2020:color_trc=smpte2084"),
            "{args}"
        );
    }

    #[tokio::test]
    async fn a_burned_in_subtitle_becomes_a_cuda_overlay() {
        // Verified live against ffmpeg n9.0.1 + an RTX 5090 in the shape below,
        // modulo `alphasrc`, which is a jellyfin-ffmpeg filter that stock
        // ffmpeg does not carry (and which the gate above declines without).
        let p = nvenc_planner(vec![source(
            "abc",
            vec![
                nvdec_decodable_video_stream(),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        )]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.max_width = Some(1280);
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");

        // The raw video is mapped and then cancelled: ffmpeg adds the graph's
        // unlabeled output by itself, so without the negative map the output
        // carries two video streams — verified against real ffmpeg, as was the
        // ordering (a leading negative map is an error).
        assert!(args.contains("-map 0:0 -map 0:1 -map -0:0"), "{args}");
        // ...and no `[v]` pad, which the ported graph never defines.
        assert!(!args.contains("-map [v]"), "{args}");

        // The text is drawn onto a generated transparent source sized to the
        // OUTPUT, uploaded, and composited by the CUDA overlay — the frames
        // never come back to system memory.
        let graph = args
            .split("-filter_complex ")
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        assert_eq!(
            graph.split(" -c:v").next().unwrap(),
            "alphasrc=s=1280x720:r=10:start='0',format=yuva420p,\
             subtitles=f='/media/movie.mkv':si=0:alpha=1:sub2video=1,\
             hwupload=derive_device=cuda[sub];\
             [0:0]setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,\
             scale_cuda=w=1280:h=720:format=yuv420p[main];\
             [main][sub]overlay_cuda=eof_action=pass:repeatlast=0:\
             alpha_format=premultiplied"
        );
        assert!(!without_temp_dir(&args).contains("hwdownload"), "{args}");
        // The old bolt-on emitted a separate `-vf` here; the two cannot coexist.
        assert!(!args.contains("-vf "), "{args}");
    }

    #[tokio::test]
    async fn nvenc_falls_back_when_ffmpeg_lacks_the_encoder() {
        // Selection is a probe result, not a table: an ffmpeg built without
        // `av1_nvenc` must not be handed one just because NVENC is configured.
        let src = source(
            "abc",
            vec![nvdec_decodable_video_stream(), audio_stream("aac")],
        );
        // A *complete* CUDA build that simply has no NVENC encoder — the
        // interesting case. Building caps with no hwaccel at all would make
        // this pass for the wrong reason, since nothing hardware would be
        // emitted regardless of the encoder.
        let caps = FfmpegCapabilities::builder()
            .platform(ferrofin_mediaencoding::encoding_helper::hw::Platform::Linux)
            .encoders(["libx264"])
            .hwaccels(["cuda"])
            .filters(ferrofin_mediaencoding::encoder::REQUIRED_FILTERS)
            .all_filter_options(true)
            .ffmpeg_version(ferrofin_mediaencoding::encoder::FfmpegVersion::with_build(
                7, 0, 1,
            ))
            .build();
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![src],
                live_streams: HashMap::new(),
            }),
            caps,
            EncodingOptions {
                enable_hardware_encoding: true,
                hardware_acceleration_type: HardwareAccelerationType::nvenc,
                ..EncodingOptions::default()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-c:v libx264"), "{args}");
        // Hardware DECODE still happens — it is selected for the accelerator,
        // not the encoder — so the graph must bring the frames back down rather
        // than hand GPU surfaces to a software encoder, which ffmpeg rejects
        // with "Impossible to convert between the formats supported by the
        // filter ... and auto_scale_0".
        assert!(args.contains("-hwaccel cuda"), "{args}");
        assert!(args.contains("hwdownload,format=yuv420p"), "{args}");
        // `GetInputArgument` reads the decoder alone, not the encoder.
        assert!(noautoscale_position(&plan.arguments).is_some(), "{args}");
    }

    /// The parity fixture (320x240 8-bit h264 @ ~6 Mbps container bitrate, mono
    /// aac) under the harness query. The bit depth matters: an unknown or 10-bit
    /// source gets `GetBitDepthCompensatedBitrate`'s factor (×1.2 here).
    /// `GetStreamingState` yields
    /// `OutputAudioBitrate = min(1 × 128000, 128000)` and `OutputVideoBitrate =
    /// min(ScaleBitrate(GetMinBitrate(6M, 1M)), 1M) = 1_000_000` — the
    /// 1_128_000 BANDWIDTH Jellyfin advertises. A remux carries the video
    /// bitrate too (it only gates the bitrate *args*), and the audio bitrate is
    /// computed against the requested codec even when the audio is copied.
    #[tokio::test]
    async fn plan_output_bitrates_follow_get_streaming_state() {
        let mut video = video_stream("h264");
        video.width = Some(320);
        video.height = Some(240);
        video.bit_rate = Some(6_000_000);
        video.bit_depth = Some(8);
        let mut audio = audio_stream("aac");
        audio.channels = Some(1);
        let src = source("abc", vec![video, audio]);

        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.audio_codec = Some("aac".to_owned());
        req.audio_bitrate = Some(128_000);
        req.video_bitrate = Some(1_000_000);
        req.max_width = Some(320);
        req.transcoding_max_audio_channels = Some(2);
        req.allow_video_stream_copy = false;
        req.allow_audio_stream_copy = false;
        let p = planner(vec![src.clone()]);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.state.output_audio_channels, Some(1));
        assert_eq!(plan.state.output_audio_bitrate, Some(128_000));
        assert_eq!(plan.state.output_video_bitrate, Some(1_000_000));
        assert_eq!(plan.state.output_video_codec.as_deref(), Some("h264"));
        let args = plan.arguments.join(" ");
        assert!(args.contains("-maxrate 1000000"), "re-encode caps: {args}");
        assert!(args.contains("-b:a 128000"), "audio bitrate: {args}");
        let encoded_playlist = plan.playlist_path.clone();

        // A copy-eligible request (8 Mbps cap above the 6 Mbps source): both
        // streams copy, the bitrates are still the GetStreamingState values
        // (video: min(ScaleBitrate(GetMinBitrate(6M, 8M)), 8M) = 6M), and no
        // bitrate args are emitted.
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.audio_codec = Some("aac".to_owned());
        req.audio_bitrate = Some(128_000);
        req.video_bitrate = Some(8_000_000);
        req.max_width = Some(320);
        let p = planner(vec![src]);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.state.output_video_codec.as_deref(), Some("copy"));
        assert_eq!(plan.state.output_audio_codec.as_deref(), Some("copy"));
        assert_eq!(plan.state.output_video_bitrate, Some(6_000_000));
        assert_eq!(plan.state.output_audio_bitrate, Some(128_000));
        let args = plan.arguments.join(" ");
        assert!(
            !without_temp_dir(&args).contains("-maxrate"),
            "copy has no bitrate args: {args}"
        );
        assert!(!args.contains("-b:a"), "copy has no audio bitrate: {args}");
        assert_ne!(
            plan.playlist_path, encoded_playlist,
            "copy vetoes must separate encoded and copied output"
        );
        assert_eq!(
            plan.min_segments, 3,
            "3s segments → 3 (StreamState.MinSegments)"
        );
    }

    /// A lossless target reports the source's own bitrate; an absent request
    /// bitrate still yields the per-channel default (`GetAudioBitrateParam`
    /// never returns null with an audio stream).
    #[tokio::test]
    async fn plan_audio_bitrate_defaults_and_lossless() {
        let mut audio = audio_stream("dts");
        audio.channels = Some(6);
        audio.bit_rate = Some(1_536_000);
        let src = source("abc", vec![video_stream("h264"), audio]);
        let p = planner(vec![src.clone()]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        // 6 in, 6 out → min(640000, MAX).
        assert_eq!(plan.state.output_audio_bitrate, Some(640_000));

        let p = planner(vec![src]);
        let mut req = request("abc");
        req.audio_codec = Some("flac".to_owned());
        req.audio_bitrate = Some(128_000);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.state.output_audio_bitrate, Some(1_536_000));
        assert_eq!(plan.min_segments, 3);
        // An explicit MinSegments wins; 10s+ segments default to 2.
        let p = planner(vec![source("abc", vec![video_stream("h264")])]);
        let mut req = request("abc");
        req.segment_length = Some(10);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.min_segments, 2);
        req.min_segments = Some(1);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.min_segments, 1);
    }

    /// `ParseStreamOptions`: lower-case-initial query keys reach the
    /// per-codec option lookups (`h264-profile`/`h264-level`/`aac-profile`);
    /// the typed `Profile`/`Level`/`Framerate`/`Width`/`Height` land on the
    /// base request.
    #[tokio::test]
    async fn plan_parses_lowercase_stream_options_and_typed_fields() {
        let src = source("abc", vec![video_stream("hevc"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.query_string =
            "?MediaSourceId=abc&h264-profile=high&h264-level=51&aac-profile=HE&VideoCodec=h264"
                .to_owned();
        req.video_codec = Some("h264".to_owned());
        req.framerate = Some(24.0);
        req.width = Some(640);
        req.height = Some(360);
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(
            plan.state.requested_profiles("h264"),
            vec!["high".to_owned()]
        );
        assert_eq!(plan.state.requested_level("h264").as_deref(), Some("51"));
        assert_eq!(plan.state.requested_profiles("aac"), vec!["HE".to_owned()]);
        // …and they reach the encoder args, as jellyfin-web's TranscodingUrl
        // (`h264-profile=high&h264-level=51`) does on Jellyfin.
        let args = plan.arguments.join(" ");
        assert!(args.contains("-profile:v:0 high"), "{args}");
        assert!(args.contains("-level 51"), "{args}");
        // PascalCase keys are NOT stream options.
        assert!(
            !plan
                .state
                .base_request
                .stream_options
                .iter()
                .any(|(k, _)| k == "MediaSourceId" || k == "VideoCodec"),
            "{:?}",
            plan.state.base_request.stream_options
        );
        assert_eq!(plan.state.base_request.framerate, Some(24.0));
        assert_eq!(plan.state.base_request.width, Some(640));
        assert_eq!(plan.state.base_request.height, Some(360));

        // The typed `Profile`/`Level` take precedence over the per-codec option.
        let src = source("abc", vec![video_stream("hevc"), audio_stream("aac")]);
        let p = planner(vec![src]);
        let mut req = request("abc");
        req.query_string = "?h264-profile=high&h264-level=51".to_owned();
        req.profile = Some("main".to_owned());
        req.level = Some("40".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(
            plan.state.requested_profiles("h264"),
            vec!["main".to_owned()]
        );
        assert_eq!(plan.state.requested_level("h264").as_deref(), Some("40"));
    }

    /// `TryStreamCopy` runs only for video requests: an audio-only HLS request
    /// with a matching source codec still re-encodes (the variant URL keeps
    /// `audioCodec=aac`, as Jellyfin's does).
    #[tokio::test]
    async fn plan_audio_request_never_stream_copies() {
        let src = source("abc", vec![audio_stream("aac")]);
        let p = planner(vec![src.clone()]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        let plan = p.plan(&req, true, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.state.output_audio_codec.as_deref(), Some("aac"));
        assert!(
            !plan.arguments.join(" ").contains("-c:a copy"),
            "{:?}",
            plan.arguments
        );

        // The same source on the video route copies the matching audio.
        let p = planner(vec![source(
            "abc",
            vec![video_stream("h264"), audio_stream("aac")],
        )]);
        let mut req = request("abc");
        req.audio_codec = Some("aac".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(plan.state.output_audio_codec.as_deref(), Some("copy"));
    }

    /// What the transcode caps count, read off real plans: only a job copying
    /// every stream is free.
    #[tokio::test]
    async fn only_a_plan_copying_every_stream_escapes_the_transcode_caps() {
        let both = || vec![video_stream("h264"), audio_stream("aac")];
        let codecs = |video: &str, audio: &str| {
            let mut req = request("abc");
            req.video_codec = Some(video.to_owned());
            req.audio_codec = Some(audio.to_owned());
            req
        };
        let encodes = async |streams: Vec<MediaStream>, req: HlsStreamRequest, is_audio: bool| {
            planner(vec![source("abc", streams)])
                .plan(&req, is_audio, None, PlaylistKind::Vod)
                .await
                .unwrap()
                .state
                .encodes_any_stream()
        };

        assert!(
            !encodes(both(), codecs("h264", "aac"), false).await,
            "a remux"
        );
        assert!(
            encodes(both(), codecs("h264", "mp3"), false).await,
            "copied video, re-encoded audio"
        );
        assert!(
            encodes(both(), codecs("hevc", "aac"), false).await,
            "re-encoded video, copied audio"
        );
        assert!(
            encodes(vec![audio_stream("aac")], codecs("h264", "aac"), true).await,
            "a music transcode"
        );
        assert!(
            !encodes(vec![video_stream("h264")], codecs("h264", "aac"), false).await,
            "a silent video copied, whatever audio codec the plan names"
        );
    }

    /// An EVENT plan (`live.m3u8`) writes an event playlist with routed
    /// segment URIs and, for mpegts, no global header. The configured auto
    /// preset is veryfast on both EVENT and VOD jobs.
    #[tokio::test]
    async fn plan_event_playlist_args_follow_get_live_hls_stream() {
        let src = source("abc", vec![video_stream("hevc"), audio_stream("aac")]);
        let p = planner(vec![src.clone()]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Event)
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-hls_playlist_type event"), "{args}");
        let stem = plan.playlist_path.file_stem().unwrap().to_string_lossy();
        assert!(
            args.contains(&format!("-hls_base_url hls/{stem}/")),
            "{args}"
        );
        assert!(args.contains("-flags -global_header"), "{args}");
        assert!(args.contains("-preset veryfast"), "{args}");
        assert!(!args.contains("-preset superfast"), "{args}");

        let p = planner(vec![src.clone()]);
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-hls_playlist_type vod"), "{args}");
        assert!(!without_temp_dir(&args).contains("-hls_base_url"), "{args}");
        assert!(
            !without_temp_dir(&args).contains("-global_header"),
            "{args}"
        );
        assert!(args.contains("-preset veryfast"), "{args}");

        // fMP4 event segments keep the global header (the flag is mpegts-only).
        let p = planner(vec![src]);
        req.segment_container = Some("mp4".to_owned());
        let plan = p
            .plan(&req, false, Some(0), PlaylistKind::Event)
            .await
            .unwrap();
        let args = plan.arguments.join(" ");
        assert!(args.contains("-hls_playlist_type event"), "{args}");
        assert!(
            !without_temp_dir(&args).contains("-global_header"),
            "{args}"
        );
    }

    /// No selected subtitle: the delivery method is the DTO default
    /// (`External`), never `Hls` — the master playlist keys its subtitle group
    /// off it. The typed request fields select and deliver like the query.
    #[tokio::test]
    async fn plan_subtitle_method_defaults_to_external_without_a_selection() {
        let src = source(
            "abc",
            vec![
                video_stream("h264"),
                audio_stream("aac"),
                subtitle_stream("subrip", 2),
            ],
        );
        let p = planner(vec![src.clone()]);
        let plan = p
            .plan(&request("abc"), false, None, PlaylistKind::Vod)
            .await
            .unwrap();
        assert_eq!(
            plan.state.subtitle_delivery_method,
            SubtitleDeliveryMethod::External
        );
        assert!(plan.state.subtitle_stream.is_none());

        let p = planner(vec![src]);
        let mut req = request("abc");
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Hls".to_owned());
        let plan = p.plan(&req, false, None, PlaylistKind::Vod).await.unwrap();
        assert_eq!(
            plan.state.subtitle_delivery_method,
            SubtitleDeliveryMethod::Hls
        );
        assert_eq!(
            plan.state.subtitle_stream.as_ref().map(|s| s.index),
            Some(2)
        );
    }

    #[test]
    fn progressive_container_matches_native_request_and_codec_inference() {
        let source = source("abc", vec![video_stream("h264")]);
        for (audio, codec, container) in [
            (false, "h264", "ts"),
            (false, "hevc", "mp4"),
            (false, "av1", "mp4"),
            (false, "vp9", "webm"),
            (true, "aac", "aac"),
            (true, "mp3", "mp3"),
            (true, "vorbis", "ogg"),
        ] {
            let mut request = request("abc");
            if audio {
                request.audio_codec = Some(codec.to_owned());
            } else {
                request.video_codec = Some(codec.to_owned());
            }
            assert_eq!(
                progressive_container(&request, audio, &source, Some(codec), Some(codec)).unwrap(),
                container
            );
            request.output_container = Some(".MKV".to_owned());
            assert_eq!(
                progressive_container(&request, audio, &source, Some(codec), Some(codec)).unwrap(),
                "MKV"
            );
        }
        let bare = request("abc");
        assert_eq!(
            progressive_container(&bare, false, &source, None, None).unwrap(),
            "mkv"
        );
        let mut source = source;
        let mut fixed = request("abc");
        fixed.is_static = true;
        for (video_type, container) in [
            (Some(VideoType::VideoFile), "mkv"),
            (Some(VideoType::BluRay), "ts"),
        ] {
            source.video_type = video_type;
            assert_eq!(
                progressive_container(&fixed, false, &source, Some("h264"), None).unwrap(),
                container
            );
        }
        source.is_infinite_stream = true;
        let mut request = request("abc");
        request.output_container = Some("..".to_owned());
        assert_eq!(
            progressive_container(&request, false, &source, Some("hevc"), None).unwrap(),
            "mp4"
        );
    }

    /// Every kind of job carries the request's `DeviceId`: past a transcode cap
    /// only a job of the same device gives up its slot, so a plan that dropped
    /// it would leave "next episode" refused.
    #[tokio::test]
    async fn every_plan_carries_the_requests_device() {
        let root = tempfile::tempdir().unwrap();
        let (planner, _) = planner_with_persisted_encoding(
            vec![source(
                "abc",
                vec![video_stream("hevc"), audio_stream("aac")],
            )],
            root.path(),
        )
        .await;
        let mut request = request("abc");
        request.device_id = Some("living-room-tv".to_owned());
        request.output_container = Some("mp4".to_owned());
        for (segment, kind) in [
            (Some(0), PlaylistKind::Vod),
            (Some(0), PlaylistKind::Event),
            (None, PlaylistKind::Progressive),
        ] {
            let plan = planner.plan(&request, false, segment, kind).await.unwrap();
            assert_eq!(
                plan.state.device_id.as_deref(),
                Some("living-room-tv"),
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn progressive_video_uses_single_file_seek_and_native_muxing() {
        let root = tempfile::tempdir().unwrap();
        let (planner, _) = planner_with_persisted_encoding(
            vec![source(
                "abc",
                vec![video_stream("hevc"), audio_stream("aac")],
            )],
            root.path(),
        )
        .await;
        let mut request = request("abc");
        request.output_container = Some("mp4".to_owned());
        request.video_codec = Some("h264".to_owned());
        request.allow_video_stream_copy = false;
        request.start_time_ticks = Some(90 * TICKS_PER_SECOND);
        request.context = Some(ferrofin_model::dlna::EncodingContext::Streaming);
        let plan = planner
            .plan(&request, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(plan.state.transcoding_type, TranscodingJobType::Progressive);
        assert_eq!(plan.playlist_path.extension().unwrap(), "mp4");
        assert_eq!(
            plan.state.wait_for_path.as_ref().unwrap(),
            &plan.playlist_path
        );
        assert_eq!(
            plan.state.base_request.start_time_ticks,
            Some(90 * TICKS_PER_SECOND)
        );
        for pair in [
            ["-f", "mp4"],
            ["-movflags", "frag_keyframe+empty_moov+delay_moov"],
            ["-preset", "veryfast"],
            ["-force_key_frames:0", "expr:gte(t,n_forced*5)"],
            ["-map_metadata", "-1"],
            ["-map_chapters", "-1"],
            ["-ss", "900000000"],
        ] {
            assert!(
                plan.arguments.windows(2).any(|args| args == pair),
                "{pair:?}: {:?}",
                plan.arguments
            );
        }
        assert!(!plan.arguments.iter().any(|arg| arg.starts_with("-hls_")));
        request.context = Some(ferrofin_model::dlna::EncodingContext::Static);
        let static_context = planner
            .plan(&request, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(
            static_context.state.base_request.context,
            ferrofin_model::dlna::EncodingContext::Static
        );
        assert!(
            !static_context
                .arguments
                .iter()
                .any(|arg| arg == "frag_keyframe+empty_moov+delay_moov")
        );
        assert!(
            !static_context
                .arguments
                .windows(2)
                .any(|args| args == ["-f", "mp4"])
        );
        request.current_runtime_ticks = 3 * TICKS_PER_SECOND;
        let hls = planner
            .plan(&request, false, Some(1), PlaylistKind::Vod)
            .await
            .unwrap();
        assert_ne!(hls.playlist_path, plan.playlist_path);
        assert_eq!(
            hls.state.base_request.start_time_ticks,
            Some(3 * TICKS_PER_SECOND)
        );
    }

    /// Every `-copyts`, `-avoid_negative_ts`, `-start_at_zero`, `setpts` and
    /// `-mpegts_m2ts_mode` on `args`, in order: what decides a job's clock.
    fn clock_arguments(args: &[String]) -> Vec<&str> {
        const FLAGS: [&str; 2] = ["-copyts", "-start_at_zero"];
        const VALUED: [&str; 2] = ["-avoid_negative_ts", "-mpegts_m2ts_mode"];
        args.iter()
            .enumerate()
            .filter(|(at, arg)| {
                FLAGS.contains(&arg.as_str())
                    || VALUED.contains(&arg.as_str())
                    || (*at > 0 && VALUED.contains(&args[at - 1].as_str()))
                    || without_temp_dir(arg).contains("setpts=")
            })
            .map(|(_, arg)| arg.as_str())
            .collect()
    }

    /// The clock of a stream that copies timestamps from the source's own zero.
    const FROM_ZERO: &[&str] = &[
        "-copyts",
        "-avoid_negative_ts",
        "disabled",
        "-start_at_zero",
    ];
    /// The clock of one that keeps the source's absolute timestamps.
    const ABSOLUTE: &[&str] = &["-copyts", "-avoid_negative_ts", "disabled"];

    /// `GetProgressiveVideoArguments` with `CopyTimestamps`: a copied and a
    /// re-encoded video keep the source's timestamps from its own zero, and the
    /// text subtitle filter needs no `setpts`; a re-encoded one beside an
    /// external bitmap subtitle keeps them absolute, whatever its delivery. A
    /// copied video embedding one does so only before ffmpeg 5.1, where nothing
    /// else lines the two files up. A source of unknown length copies none, nor
    /// does a segment, whose clock upstream's HLS command decides itself.
    #[rstest]
    #[case::copied(true, None, (8, 1), FROM_ZERO)]
    #[case::encoded(false, None, (8, 1), FROM_ZERO)]
    #[case::burned_text(false, Some(("srt", true, "Encode")), (8, 1), FROM_ZERO)]
    #[case::internal_bitmap(false, Some(("PGSSUB", false, "Encode")), (8, 1), FROM_ZERO)]
    #[case::burned_bitmap_file(false, Some(("PGSSUB", true, "Encode")), (8, 1), ABSOLUTE)]
    #[case::embedded_bitmap_file(false, Some(("PGSSUB", true, "Embed")), (8, 1), ABSOLUTE)]
    #[case::fetched_bitmap_file(false, Some(("PGSSUB", true, "External")), (8, 1), ABSOLUTE)]
    #[case::embedded_text_file(false, Some(("srt", true, "Embed")), (8, 1), FROM_ZERO)]
    #[case::copied_beside_a_bitmap_file(true, Some(("PGSSUB", true, "Embed")), (5, 1), FROM_ZERO)]
    #[case::copied_beside_a_bitmap_file_5_0(true, Some(("PGSSUB", true, "Embed")), (5, 0), ABSOLUTE)]
    #[case::copied_with_a_fetched_file_5_0(true, Some(("PGSSUB", true, "External")), (5, 0), FROM_ZERO)]
    #[tokio::test]
    async fn a_progressive_video_copies_timestamps_when_asked(
        #[case] copied: bool,
        #[case] subtitle: Option<(&str, bool, &str)>,
        #[case] version: (i32, i32),
        #[case] clock: &[&str],
    ) {
        let mut streams = vec![video_stream("h264"), audio_stream("aac")];
        streams.extend(
            subtitle.map(|(codec, external, _)| match (external, codec) {
                (false, _) => subtitle_stream(codec, 2),
                (true, "srt") => sidecar(codec, 2, "/media/movie.en.srt"),
                (true, _) => sidecar(codec, 2, "/media/movie.en.sup"),
            }),
        );
        let mut movie = source("abc", streams);
        let plan = async |movie: &MediaSourceInfo, copy_timestamps: bool, segment: Option<i32>| {
            let p = planner_over_caps(
                Arc::new(FakeMediaSources {
                    sources: vec![movie.clone()],
                    live_streams: HashMap::new(),
                }),
                FfmpegCapabilities::builder()
                    .ffmpeg_version(FfmpegVersion::new(version.0, version.1))
                    .build(),
                EncodingOptions::default(),
            );
            let mut req = request("abc");
            req.output_container = Some("mkv".to_owned());
            req.video_codec = Some("h264".to_owned());
            req.allow_video_stream_copy = copied;
            req.start_time_ticks = Some(9 * TICKS_PER_SECOND);
            req.current_runtime_ticks = 9 * TICKS_PER_SECOND;
            req.subtitle_stream_index = subtitle.map(|_| 2);
            req.subtitle_method = subtitle.map(|(_, _, method)| method.to_owned());
            req.copy_timestamps = copy_timestamps;
            let kind = if segment.is_some() {
                PlaylistKind::Vod
            } else {
                PlaylistKind::Progressive
            };
            p.plan(&req, false, segment, kind).await.unwrap().arguments
        };

        let args = plan(&movie, true, None).await;
        assert_eq!(clock_arguments(&args), clock, "{args:?}");
        assert!(args.windows(2).any(|w| w[0] == "-ss"), "{args:?}");
        // ffmpeg refuses to start with `-isync` on absolute timestamps.
        assert!(
            clock.contains(&"-start_at_zero") || !args.iter().any(|arg| arg == "-isync"),
            "{args:?}"
        );
        assert_eq!(clock_arguments(&plan(&movie, false, None).await), [""; 0]);
        let (segment, without) = (
            plan(&movie, true, Some(3)).await,
            plan(&movie, false, Some(3)).await,
        );
        assert_eq!(clock_arguments(&segment), clock_arguments(&without));
        assert_eq!(
            inputs_after_the_media(&segment),
            inputs_after_the_media(&without)
        );

        movie.run_time_ticks = None;
        assert_eq!(clock_arguments(&plan(&movie, true, None).await), [""; 0]);
    }

    /// The same on every hardware path, burning a text subtitle in from 9 s:
    /// the generated plane the text is drawn on starts where the copied
    /// timestamps do, the filter picks cues by them with no `setpts`, and the
    /// M2TS switch follows the encoder. Without the switches the plane starts
    /// at 0, as the decoded frames then do.
    #[rstest]
    #[case::nvenc(HardwareAccelerationType::nvenc, "", "h264_nvenc", "overlay_cuda")]
    #[case::vaapi_intel(
        HardwareAccelerationType::vaapi,
        "Intel iHD driver",
        "h264_vaapi",
        "overlay_vaapi"
    )]
    #[case::vaapi_amd(
        HardwareAccelerationType::vaapi,
        "Mesa Gallium driver 24.0.0 for AMD Radeon VK_EXT_image_drm_format_modifier \
         VK_KHR_external_memory_fd VK_EXT_external_memory_dma_buf VK_KHR_external_semaphore_fd \
         VK_EXT_external_memory_host",
        "h264_vaapi",
        "overlay_vulkan"
    )]
    #[case::qsv(HardwareAccelerationType::qsv, "", "h264_qsv", "overlay_qsv")]
    #[case::videotoolbox(
        HardwareAccelerationType::videotoolbox,
        "",
        "h264_videotoolbox",
        "overlay_videotoolbox"
    )]
    #[tokio::test]
    async fn a_hardware_job_copies_timestamps_when_asked(
        #[case] accelerator: HardwareAccelerationType,
        #[case] vaapi_driver: &str,
        #[case] encoder: &str,
        #[case] overlay: &str,
    ) {
        use ferrofin_mediaencoding::encoding_helper::hw::Platform;
        let dir = tempfile::tempdir().unwrap();
        stub_vaapi_ffmpeg(dir.path(), vaapi_driver);
        let (caps, options) = match accelerator {
            HardwareAccelerationType::nvenc => (nvenc_caps_full(), EncodingOptions::default()),
            HardwareAccelerationType::vaapi => (vaapi_caps(), vaapi_options()),
            HardwareAccelerationType::qsv => (
                qsv_caps(Platform::Linux),
                EncodingOptions {
                    qsv_device: Some("/dev/null".to_owned()),
                    ..EncodingOptions::default()
                },
            ),
            _ => (videotoolbox_caps(&[], (15, 0)), videotoolbox_options()),
        };
        let p = planner_over_caps(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![
                        nvdec_decodable_video_stream(),
                        audio_stream("aac"),
                        subtitle_stream("ass", 2),
                    ],
                )],
                live_streams: HashMap::new(),
            }),
            caps,
            EncodingOptions {
                enable_hardware_encoding: true,
                hardware_acceleration_type: accelerator,
                ..options
            },
        );
        let mut req = request("abc");
        req.output_container = Some("ts".to_owned());
        req.video_codec = Some("h264".to_owned());
        req.allow_video_stream_copy = false;
        req.subtitle_stream_index = Some(2);
        req.subtitle_method = Some("Encode".to_owned());
        req.start_time_ticks = Some(9 * TICKS_PER_SECOND);
        let plain = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap()
            .arguments;
        req.copy_timestamps = true;
        req.enable_mpegts_m2ts_mode = true;
        let copied = p
            .plan(&req, false, None, PlaylistKind::Progressive)
            .await
            .unwrap()
            .arguments;

        assert_eq!(clock_arguments(&plain), [""; 0], "{plain:?}");
        let mut clock = vec!["-mpegts_m2ts_mode", "1"];
        clock.extend(FROM_ZERO);
        assert_eq!(clock_arguments(&copied), clock, "{copied:?}");
        let at = copied.iter().position(|arg| arg == "-c:v").unwrap();
        assert_eq!(
            copied[at + 1..at + 4],
            [encoder, "-mpegts_m2ts_mode", "1"],
            "{copied:?}"
        );
        let graph = |args: &[String]| without_temp_dir(argument_after(args, "-filter_complex"));
        assert!(graph(&copied).contains(overlay), "{copied:?}");
        assert!(graph(&plain).contains(":start='0'"), "{plain:?}");
        assert_eq!(
            graph(&copied),
            graph(&plain).replace(":start='0'", r":start='00\:00\:09\.000'"),
        );
    }

    /// `CanStreamCopyVideo` and `CanStreamCopyAudio`: `RequireAvc` re-encodes
    /// an H.264 video that is not in AVC form, `RequireNonAnamorphic` an
    /// anamorphic one, and `EnableAutoStreamCopy=false` the audio alone, on the
    /// progressive route and in HLS.
    #[rstest]
    #[case::none(|_: &mut HlsStreamRequest| (), "copy", "copy")]
    #[case::avc(|req: &mut HlsStreamRequest| req.require_avc = true, "libx264", "copy")]
    #[case::square(
        |req: &mut HlsStreamRequest| req.require_non_anamorphic = true,
        "libx264",
        "copy"
    )]
    #[case::audio(|req: &mut HlsStreamRequest| req.enable_auto_stream_copy = false, "copy", "aac")]
    #[tokio::test]
    async fn a_copy_veto_re_encodes_the_stream_it_names(
        #[case] veto: fn(&mut HlsStreamRequest),
        #[case] video: &str,
        #[case] audio: &str,
        #[values(PlaylistKind::Progressive, PlaylistKind::Vod)] kind: PlaylistKind,
    ) {
        let mut stream = video_stream("h264");
        stream.is_avc = Some(false);
        stream.is_anamorphic = Some(true);
        let p = planner(vec![source("abc", vec![stream, audio_stream("aac")])]);
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.audio_codec = Some("aac".to_owned());
        let before = output_id(&req, "ts", false);
        veto(&mut req);
        let args = p.plan(&req, false, None, kind).await.unwrap().arguments;
        assert_eq!(argument_after(&args, "-c:v"), video, "{args:?}");
        assert_eq!(
            argument_after(&args, "-c:a").replace("libfdk_aac", "aac"),
            audio,
            "{args:?}"
        );
        // Another shape is another output file.
        assert_eq!(
            output_id(&req, "ts", false) == before,
            (video, audio) == ("copy", "copy")
        );
    }

    /// `GetOutputFileExtension`'s last fallback: a stream naming no container
    /// and no codec is written in the first of its source's probed containers.
    /// The QuickTime one an MP4 file gets is fragmented, so it plays while it
    /// is written, as the `.mp4` a request names is.
    #[rstest::rstest]
    #[case::mp4("mov,mp4,m4a,3gp,3g2,mj2", "mov", true)]
    #[case::webm_codecs("mkv,webm", "mkv", false)]
    #[case::m2ts("ts", "ts", false)]
    #[case::unprobed("MKV", "mkv", false)]
    #[tokio::test]
    async fn a_stream_naming_no_container_is_written_in_its_sources(
        #[case] probed: &str,
        #[case] extension: &str,
        #[case] fragmented: bool,
    ) {
        let root = tempfile::tempdir().unwrap();
        let mut movie = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        movie.container = Some(probed.to_owned());
        let (planner, _) = planner_with_persisted_encoding(vec![movie], root.path()).await;
        let plan = planner
            .plan(&request("abc"), false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(plan.playlist_path.extension().unwrap(), extension);
        assert_eq!(plan.state.input_container.as_deref(), Some(probed));
        assert_eq!(
            plan.arguments.windows(4).any(|args| args
                == [
                    "-f",
                    extension,
                    "-movflags",
                    "frag_keyframe+empty_moov+delay_moov"
                ]),
            fragmented,
            "{:?}",
            plan.arguments
        );
    }

    #[tokio::test]
    async fn progressive_audio_from_video_is_eligible_input_but_emits_only_audio() {
        let root = tempfile::tempdir().unwrap();
        let (planner, _) = planner_with_persisted_encoding(
            vec![source(
                "abc",
                vec![video_stream("h264"), audio_stream("aac")],
            )],
            root.path(),
        )
        .await;
        let mut request = request("abc");
        request.output_container = Some("m4a".to_owned());
        request.audio_codec = Some("aac".to_owned());
        let plan = planner
            .plan(&request, true, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert!(plan.state.is_input_video);
        assert_eq!(
            plan.state.base_request.context,
            ferrofin_model::dlna::EncodingContext::Static
        );
        assert!(plan.state.video_stream.is_none());
        assert!(plan.arguments.iter().any(|arg| arg == "-vn"));
        assert!(
            plan.arguments
                .windows(2)
                .any(|args| args == ["-movflags", "empty_moov+delay_moov"])
        );
        assert!(!plan.arguments.iter().any(|arg| arg.starts_with("-hls_")));
    }

    #[tokio::test]
    async fn progressive_output_inference_follows_saved_codec_order_and_aliases() {
        let root = tempfile::tempdir().unwrap();
        let (planner, file) = planner_with_persisted_encoding(
            vec![source(
                "abc",
                vec![video_stream("h264"), audio_stream("aac")],
            )],
            root.path(),
        )
        .await;
        for (allowed, expected_codec, expected_extension) in
            [(false, "h264", "ts"), (true, "hevc", "mp4")]
        {
            let mut options = planner.config.get_encoding_options().await.unwrap();
            options.allow_hevc_encoding = allowed;
            options.encoding_thread_count = 7;
            options.encoder_preset = EncoderPreset::medium;
            ferrofin_util::file_helper::atomic_write(&file, &serde_json::to_vec(&options).unwrap())
                .unwrap();
            let mut request = request("abc");
            request.video_codec = Some("hevc,h264".to_owned());
            request.cpu_core_limit = Some(2);
            request.allow_video_stream_copy = false;
            let plan = planner
                .plan(&request, false, None, PlaylistKind::Progressive)
                .await
                .unwrap();
            assert_eq!(
                plan.state.output_video_codec.as_deref(),
                Some(expected_codec)
            );
            assert_eq!(plan.playlist_path.extension().unwrap(), expected_extension);
            assert!(
                plan.arguments
                    .windows(2)
                    .any(|args| args == ["-threads", "2"])
            );
            assert!(
                plan.arguments
                    .windows(2)
                    .any(|args| args == ["-preset", "medium"])
            );
        }
        for (container, extension) in [("mpegts", "ts"), ("matroska", "mkv"), ("..", "mkv")] {
            let mut request = request("abc");
            request.output_container = Some(container.to_owned());
            let plan = planner
                .plan(&request, false, None, PlaylistKind::Progressive)
                .await
                .unwrap();
            assert_eq!(plan.playlist_path.extension().unwrap(), extension);
            assert_eq!(
                plan.state.output_container.as_deref(),
                Some(if container == ".." { "" } else { container })
            );
        }
        for container in ["ts/../../outside", "../", "%2f", "a;b", &"a".repeat(41)] {
            let mut request = request("abc");
            request.output_container = Some(container.to_owned());
            assert!(matches!(
                planner
                    .plan(&request, false, None, PlaylistKind::Progressive)
                    .await,
                Err(ServiceError::InvalidInput(_))
            ));
        }
    }
    #[tokio::test]
    async fn progressive_plan_keeps_committed_output_root_when_settings_change() {
        let root = tempfile::tempdir().unwrap();
        let (planner, file) = planner_with_persisted_encoding(
            vec![source(
                "abc",
                vec![video_stream("h264"), audio_stream("aac")],
            )],
            root.path(),
        )
        .await;
        let first = root.path().join("first");
        let second = root.path().join("second");
        let publish = |path: &std::path::Path| {
            let options = EncodingOptions {
                transcoding_temp_path: Some(path.to_string_lossy().into_owned()),
                ..EncodingOptions::default()
            };
            let json = serde_json::to_string(&options).unwrap();
            ferrofin_util::file_helper::atomic_write(&file, json.as_bytes()).unwrap();
            planner
                .config
                .named_configuration_updated("encoding", json.into());
        };
        publish(&first);
        let mut request = request("abc");
        request.output_container = Some("mkv".to_owned());
        let existing = planner
            .plan(&request, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        publish(&second);
        request.play_session_id = Some("fresh-session".to_owned());
        let fresh = planner
            .plan(&request, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert!(existing.playlist_path.starts_with(&first));
        assert!(
            existing
                .state
                .wait_for_path
                .as_ref()
                .unwrap()
                .starts_with(&first)
        );
        assert!(std::path::Path::new(&existing.state.output_file_path).starts_with(&first));
        assert_eq!(
            existing.arguments.last().unwrap(),
            &existing.state.output_file_path
        );
        assert!(fresh.playlist_path.starts_with(&second));
        assert!(
            fresh
                .state
                .wait_for_path
                .as_ref()
                .unwrap()
                .starts_with(&second)
        );
        assert_eq!(
            fresh.arguments.last().unwrap(),
            &fresh.state.output_file_path
        );
        assert!(first.join(".jellyfin-transcode").is_file());
        assert!(second.join(".jellyfin-transcode").is_file());
    }

    #[tokio::test]
    async fn progressive_audio_codec_infers_the_actual_url_before_selection() {
        let root = tempfile::tempdir().unwrap();
        let (planner, file) = planner_with_persisted_encoding(
            vec![source("abc", vec![audio_stream("aac")])],
            root.path(),
        )
        .await;
        let options = EncodingOptions {
            encoding_thread_count: 7,
            encoder_preset: EncoderPreset::medium,
            ..EncodingOptions::default()
        };
        ferrofin_util::file_helper::atomic_write(&file, &serde_json::to_vec(&options).unwrap())
            .unwrap();
        for (extension, codec) in [
            ("mp3", "mp3"),
            ("MP3", "mp3"),
            ("webm", "opus"),
            ("m4a", "aac"),
            ("mkv", "aac"),
            ("ts", "mp3"),
            ("flac", "flac"),
        ] {
            let mut request = request("abc");
            request.output_container = Some(extension.to_owned());
            request.requested_url = Some(format!("/Audio/{}/stream.{extension}", request.item_id));
            request.cpu_core_limit = Some(2);
            let plan = planner
                .plan(&request, true, None, PlaylistKind::Progressive)
                .await
                .unwrap();
            assert_eq!(plan.state.output_audio_codec.as_deref(), Some(codec));
            assert!(
                plan.arguments
                    .windows(2)
                    .any(|args| args == ["-threads", "2"])
            );
        }
        let mut request = request("abc");
        request.output_container = Some("mp3".to_owned());
        request.requested_url = Some(format!("/Audio/{}/stream", request.item_id));
        let plan = planner
            .plan(&request, true, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(
            plan.state.output_audio_codec.as_deref(),
            Some("aac"),
            "extensionless URL falls back to aac rather than passing the URL as a codec"
        );
        request.audio_codec = Some("mp3".to_owned());
        let plan = planner
            .plan(&request, true, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(plan.state.output_audio_codec.as_deref(), Some("mp3"));
    }

    #[tokio::test]
    async fn progressive_seek_clamps_before_eof_but_preserves_reported_offset() {
        let root = tempfile::tempdir().unwrap();
        let mut source = source("abc", vec![video_stream("h264"), audio_stream("aac")]);
        source.run_time_ticks = Some(300 * TICKS_PER_SECOND);
        let (planner, _) = planner_with_persisted_encoding(vec![source], root.path()).await;
        let mut request = request("abc");
        request.output_container = Some("mkv".to_owned());
        request.video_codec = Some("copy".to_owned());
        request.start_time_ticks = Some(400 * TICKS_PER_SECOND);
        let plan = planner
            .plan(&request, false, None, PlaylistKind::Progressive)
            .await
            .unwrap();
        assert_eq!(
            plan.state.base_request.start_time_ticks,
            Some(400 * TICKS_PER_SECOND)
        );
        assert!(
            plan.arguments
                .windows(2)
                .any(|args| args == ["-ss", "2950000000"]),
            "{:?}",
            plan.arguments
        );
        assert!(!plan.arguments.iter().any(|arg| arg == "-noaccurate_seek"));
    }

    /// `HlsAudioSeekStrategy` (`EncodingHelper.TryStreamCopy`'s
    /// `preventHlsAudioCopy`): with `TranscodeAudio`, an HLS job that
    /// re-encodes its video re-encodes copyable audio too; a remux (compatible,
    /// or forced because the user may not transcode video), a progressive
    /// stream, the default strategy and a user without the audio-transcoding
    /// permission all keep the copy.
    #[rstest::rstest]
    #[case::hls_transcode_audio(
        "hevc",
        HlsAudioSeekStrategy::TranscodeAudio,
        PlaylistKind::Vod,
        true,
        true,
        false
    )]
    #[case::event_transcode_audio(
        "hevc",
        HlsAudioSeekStrategy::TranscodeAudio,
        PlaylistKind::Event,
        true,
        true,
        false
    )]
    #[case::hls_default_strategy(
        "hevc",
        HlsAudioSeekStrategy::TrimCopiedAudio,
        PlaylistKind::Vod,
        true,
        true,
        true
    )]
    #[case::hls_video_remux(
        "h264",
        HlsAudioSeekStrategy::TranscodeAudio,
        PlaylistKind::Vod,
        true,
        true,
        true
    )]
    #[case::forced_video_remux(
        "hevc",
        HlsAudioSeekStrategy::TranscodeAudio,
        PlaylistKind::Vod,
        false,
        true,
        true
    )]
    #[case::progressive(
        "hevc",
        HlsAudioSeekStrategy::TranscodeAudio,
        PlaylistKind::Progressive,
        true,
        true,
        true
    )]
    #[case::no_audio_transcoding_permission(
        "hevc",
        HlsAudioSeekStrategy::TranscodeAudio,
        PlaylistKind::Vod,
        true,
        false,
        true
    )]
    #[tokio::test]
    async fn hls_audio_seek_strategy_decides_the_audio_copy(
        #[case] source_video_codec: &str,
        #[case] strategy: HlsAudioSeekStrategy,
        #[case] kind: PlaylistKind,
        #[case] video_transcoding: bool,
        #[case] audio_transcoding: bool,
        #[case] expect_copy: bool,
    ) {
        use ferrofin_traits::library::PlaybackPermissions;
        let p = planner_over_with(
            Arc::new(FakeMediaSources {
                sources: vec![source(
                    "abc",
                    vec![video_stream(source_video_codec), audio_stream("aac")],
                )],
                live_streams: HashMap::new(),
            }),
            false,
            &[],
            EncodingOptions {
                hls_audio_seek_strategy: strategy,
                ..EncodingOptions::default()
            },
        );
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.audio_codec = Some("aac".to_owned());
        req.playback_permissions = Some(PlaybackPermissions {
            video_transcoding,
            audio_transcoding,
            remuxing: true,
        });
        if kind == PlaylistKind::Progressive {
            req.output_container = Some("mkv".to_owned());
        }
        let plan = p.plan(&req, false, Some(0), kind).await.unwrap();
        assert_eq!(
            plan.is_remuxing_video,
            source_video_codec == "h264" || !video_transcoding,
            "{:?}",
            plan.arguments
        );
        let expected = if expect_copy { "copy" } else { "aac" };
        assert_eq!(plan.state.output_audio_codec.as_deref(), Some(expected));
        assert!(
            plan.arguments.windows(2).any(|w| w == ["-c:a", expected]),
            "{:?}",
            plan.arguments
        );
    }

    /// Plans `req` over an H.264 video beside `audio` under `options`, and
    /// returns the job's output audio codec and transcode reasons.
    async fn planned_audio_and_reasons(
        req: &HlsStreamRequest,
        is_audio: bool,
        audio: MediaStream,
        options: EncodingOptions,
    ) -> (Option<String>, TranscodeReasons) {
        let p = planner_over_with(
            Arc::new(FakeMediaSources {
                sources: vec![source("abc", vec![video_stream("h264"), audio])],
                live_streams: HashMap::new(),
            }),
            false,
            &[],
            options,
        );
        let plan = p
            .plan(req, is_audio, Some(0), PlaylistKind::Vod)
            .await
            .unwrap();
        (plan.state.output_audio_codec, plan.state.transcode_reasons)
    }

    /// `EncodingJobInfo.TranscodeReasons`: the job keeps the request's
    /// `TranscodeReasons`, all or nothing as `Enum.TryParse` reads them, and
    /// (jellyfin#17106's `TryStreamCopy`) a video job re-encoding audio whose
    /// codec the client lacks adds `AudioCodecNotSupported`. An audio request
    /// runs no `TryStreamCopy`.
    #[rstest::rstest]
    #[case::codec_re_encode(
        false,
        "ContainerNotSupported",
        "ac3",
        "aac",
        TranscodeReasons::CONTAINER_NOT_SUPPORTED | TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED
    )]
    #[case::unreadable_request_value(
        false,
        "ContainerNotSupported,Bogus",
        "ac3",
        "aac",
        TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED
    )]
    #[case::copied_audio(
        false,
        "ContainerNotSupported",
        "aac",
        "copy",
        TranscodeReasons::CONTAINER_NOT_SUPPORTED
    )]
    #[case::audio_request(
        true,
        "ContainerNotSupported",
        "ac3",
        "aac",
        TranscodeReasons::CONTAINER_NOT_SUPPORTED
    )]
    #[tokio::test]
    async fn the_job_carries_why_it_transcodes(
        #[case] is_audio: bool,
        #[case] requested_reasons: &str,
        #[case] source_audio_codec: &str,
        #[case] expected_audio_codec: &str,
        #[case] expected: TranscodeReasons,
    ) {
        let mut req = request("abc");
        req.video_codec = Some("h264".to_owned());
        req.audio_codec = Some("aac".to_owned());
        req.transcode_reasons = Some(requested_reasons.to_owned());
        let mut audio = audio_stream(source_audio_codec);
        audio.channels = Some(2);
        let (audio_codec, reasons) =
            planned_audio_and_reasons(&req, is_audio, audio, EncodingOptions::default()).await;
        assert_eq!(audio_codec.as_deref(), Some(expected_audio_codec));
        assert_eq!(reasons, expected);
    }

    /// jellyfin#17106 adds only the codec cause, and only to audio actually
    /// re-encoded: a channel-count refusal follows from the chosen target, an
    /// HLS seek-strategy veto of copyable audio has no codec cause (but one of
    /// another codec does, as `CanStreamCopyAudio` runs first), and a copy
    /// forced by the user's audio-transcoding permission adds nothing.
    #[rstest::rstest]
    #[case::channel_re_encode("aac", Some(2), false, true, "aac", TranscodeReasons::empty())]
    #[case::hls_veto_of_copyable_audio("aac", None, true, true, "aac", TranscodeReasons::empty())]
    #[case::hls_veto_of_another_codec(
        "ac3",
        None,
        true,
        true,
        "aac",
        TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED
    )]
    #[case::forced_copy("ac3", None, false, false, "copy", TranscodeReasons::empty())]
    #[tokio::test]
    async fn only_the_codec_reason_follows_an_audio_re_encode(
        #[case] source_audio_codec: &str,
        #[case] audio_channels: Option<i32>,
        #[case] hls_audio_veto: bool,
        #[case] audio_transcoding: bool,
        #[case] expected_audio_codec: &str,
        #[case] expected: TranscodeReasons,
    ) {
        use ferrofin_traits::library::PlaybackPermissions;
        let mut req = request("abc");
        // Re-encoding the video is what lets `TranscodeAudio` veto the audio copy.
        req.video_codec = Some(if hls_audio_veto { "hevc" } else { "h264" }.to_owned());
        req.audio_codec = Some("aac".to_owned());
        req.audio_channels = audio_channels;
        req.playback_permissions = Some(PlaybackPermissions {
            video_transcoding: true,
            audio_transcoding,
            remuxing: true,
        });
        let mut audio = audio_stream(source_audio_codec);
        audio.channels = Some(6);
        let options = EncodingOptions {
            hls_audio_seek_strategy: if hls_audio_veto {
                HlsAudioSeekStrategy::TranscodeAudio
            } else {
                HlsAudioSeekStrategy::default()
            },
            ..EncodingOptions::default()
        };
        let (audio_codec, reasons) = planned_audio_and_reasons(&req, false, audio, options).await;
        assert_eq!(audio_codec.as_deref(), Some(expected_audio_codec));
        assert_eq!(reasons, expected);
    }
}
