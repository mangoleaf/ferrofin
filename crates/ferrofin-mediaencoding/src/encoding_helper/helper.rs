//! Core software-transcode argument building and the direct-play decision.
//!
//! Ports the *software path* of `MediaBrowser.Controller.MediaEncoding.
//! EncodingHelper`: encoder selection (`libx264`/`aac`), stream mapping, the
//! bitrate/quality/thread params, and the `CanStreamCopy{Video,Audio}`
//! direct-play-vs-transcode decision.
//!
//! It also holds the hardware encoders' bitrate and encoder-parameter arms.
//! The rest of the hardware-acceleration half (device setup, decoder and
//! encoder selection, the NVENC, QSV, VAAPI and Apple filter chains, and
//! tonemapping) lives in [`hw`](super::hw). `CanStreamCopyVideo`'s check that
//! ffmpeg can strip a copy's dynamic HDR metadata asks this helper's
//! `EncoderCapabilities` (see `can_stream_copy_video`).
//!
//! There is **no parity oracle in this test project** — the upstream
//! `EncodingHelper` xUnit tests live in the out-of-scope `Jellyfin.Controller`
//! test project. The tests below transliterate hand-derived expectations from
//! the C# logic; they are *not* an upstream oracle. (Flagged at PORT.)

use std::cmp::min;
use std::fmt::Write as _;

use ferrofin_model::configuration::{EncodingOptions, HlsAudioSeekStrategy};
use ferrofin_model::data::VideoRangeType;
use ferrofin_model::dlna::SubtitleDeliveryMethod;
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities::{EncoderPreset, MediaStreamType, VideoType};
use ferrofin_model::entities_media::MediaStream;
use ferrofin_model::media_info::MediaProtocol;
use ferrofin_model::session::TranscodeReasons;
use ferrofin_traits::media_encoding::TranscodingJobType;
use ferrofin_util::invariant_float;

use crate::encoder::FfmpegVersion;
use crate::encoder::media_encoder::InputAnalysis;

use super::bitstream;
use super::transcode_state::{BaseEncodingJobOptions, EncoderCapabilities, EncodingJobInfo};

/// The container/codec-name validation pattern.
///
/// Port of `EncodingHelper.ContainerValidationRegexStr` (`^[a-zA-Z0-9\-\._,|]
/// {0,40}$`), transliterated as a byte-for-byte character check to avoid a
/// runtime regex dependency for such a simple predicate.
///
/// Shared with [`super::hw::encoder`], which validates a passthrough codec name
/// against the same pattern before it reaches an ffmpeg command line.
pub(crate) fn is_valid_container(value: &str) -> bool {
    ferrofin_model::media_info::is_valid_stream_identifier(value)
}

/// The containers [`input_format`] forces no format for: upstream's "need to
/// find out the ffmpeg names" list, `m4v` (reported failures), `strm` and
/// `iso` (no ffmpeg format).
const NO_INPUT_FORMAT: [&str; 16] = [
    "m2ts", "wmv", "mts", "vob", "mpg", "mpeg", "rec", "dvr-ms", "ogm", "divx", "tp", "rmvb",
    "rtp", "m4v", "strm", "iso",
];

/// The ffmpeg input format (`-f`) to force for an item's container, or `None`
/// to let ffmpeg probe it.
///
/// Port of `EncodingHelper.GetInputFormat`: `None` for an empty container or
/// one failing the validation pattern; `mkv` renamed `matroska` wherever it
/// appears (`mkv,webm` is `matroska,webm`); `ts` is `mpegts`; `None` for
/// [`NO_INPUT_FORMAT`]; any other container unchanged, since ffmpeg finds a
/// demuxer by its whole comma-separated name too (`mov,mp4,m4a,3gp,3g2,mj2`).
#[must_use]
pub fn input_format(container: &str) -> Option<String> {
    if container.is_empty() || !is_valid_container(container) {
        return None;
    }
    let container =
        ferrofin_util::string_extensions::replace_ignore_ascii_case(container, "mkv", "matroska");
    if container.eq_ignore_ascii_case("ts") {
        return Some("mpegts".to_owned());
    }
    (!NO_INPUT_FORMAT
        .iter()
        .any(|skipped| container.eq_ignore_ascii_case(skipped)))
    .then_some(container)
}

/// Whether an HLS `segmentContainer` asks for fMP4 segments: `mp4` in any
/// case, surrounding whitespace ignored. Every site that turns the container
/// into a segment file extension, an `-hls_segment_type` or an fMP4 decision
/// reads this one rule, so the segments ffmpeg is told to write are the ones
/// the playlist, the stream manager and the transcode manager look for.
#[must_use]
pub fn is_mp4_segment_container(segment_container: &str) -> bool {
    segment_container.trim().eq_ignore_ascii_case("mp4")
}

/// The extension of the HLS segment files for `segment_container`: `.mp4`
/// for fMP4 ([`is_mp4_segment_container`]), else `.ts`.
///
/// ACCEPTED DIVERGENCE, deliberately: upstream's `GetSegmentFileExtension`
/// (`EncodingHelper.cs:1625`) is `"." + segmentContainer`, the client's raw
/// string. ffmpeg only ever writes mpegts or fMP4 segments
/// (`DynamicHlsController` maps any other container to mpegts), so echoing
/// `segmentContainer=TS` or an unknown container would have the segment routes
/// look for `out0.TS` while ffmpeg wrote `out0.ts`: a permanent miss on a
/// case-sensitive filesystem, which a client sees as a dead transcode. The
/// playlist's segment URIs keep upstream's echo; the routes ignore that
/// extension.
#[must_use]
pub fn segment_file_extension(segment_container: &str) -> &'static str {
    if is_mp4_segment_container(segment_container) {
        ".mp4"
    } else {
        ".ts"
    }
}

/// Infers an audio codec from the actual URL suffix.
/// Port of EncodingHelper.InferAudioCodec; a bare URL retains its odd native
/// whole-path fallback, while an empty/whitespace suffix uses AAC.
#[must_use]
pub fn infer_audio_codec(container: &str) -> String {
    if container.trim().is_empty() {
        return "aac".to_owned();
    }
    let lower = container.to_ascii_lowercase();
    #[allow(clippy::match_same_arms)]
    match lower.as_str() {
        "ogg" | "oga" | "ogv" | "webm" | "webma" => "opus".to_owned(),
        "m4a" | "m4b" | "mp4" | "mov" | "mkv" | "mka" => "aac".to_owned(),
        "ts" | "avi" | "flv" | "f4v" | "swf" => "mp3".to_owned(),
        // Containers whose name IS the codec they carry.
        "aac" | "ac3" | "alac" | "dts" | "eac3" | "flac" | "mp2" | "mp3" | "opus" | "truehd"
        | "vorbis" => lower,
        // Anything else (manifests like m3u8/mpd in particular) is not an
        // audio codec — never hand it to ffmpeg as an encoder.
        _ => "aac".to_owned(),
    }
}

/// The H264 profiles the transcoder recognises, in ascending-quality order.
///
/// Port of `_videoProfilesH264`; the index is the profile "score".
const VIDEO_PROFILES_H264: [&str; 8] = [
    "ConstrainedBaseline",
    "Baseline",
    "Extended",
    "Main",
    "High",
    "ProgressiveHigh",
    "ConstrainedHigh",
    "High10",
];

/// The HEVC profiles the transcoder recognises. Port of `_videoProfilesH265`.
const VIDEO_PROFILES_H265: [&str; 2] = ["Main", "Main10"];

/// The AV1 profiles the transcoder recognises. Port of `_videoProfilesAv1`.
const VIDEO_PROFILES_AV1: [&str; 3] = ["Main", "High", "Professional"];

/// Cap on the target video bitrate — 400 Mbps. Port of the `MaxSaneBitrate`
/// constant guarding against bogus plugin-stream metadata.
const MAX_SANE_BITRATE: i32 = 400_000_000;

/// The default number of logical CPUs assumed when the host count is unknown.
///
/// Port of `Environment.ProcessorCount`, read at construction so the ported
/// [`EncodingHelper::number_of_threads`] stays a pure function of its inputs.
const DEFAULT_PROCESSOR_COUNT: i32 = 1;

/// Builds ffmpeg software-transcode arguments and decides direct-play.
///
/// Port of the core software slice of `EncodingHelper`, generic over the
/// [`EncoderCapabilities`] seam (real ffmpeg probe vs. a test fake). Holds the
/// host processor count so [`number_of_threads`](Self::number_of_threads) is a
/// pure function.
pub struct EncodingHelper<C: EncoderCapabilities> {
    capabilities: C,
    processor_count: i32,
}

impl<C: EncoderCapabilities> EncodingHelper<C> {
    /// Creates a helper using `capabilities` to probe optional encoders,
    /// defaulting the host processor count to the number of available CPUs.
    #[must_use]
    pub fn new(capabilities: C) -> Self {
        let processor_count = std::thread::available_parallelism()
            .map_or(DEFAULT_PROCESSOR_COUNT, |n| {
                i32::try_from(n.get()).unwrap_or(i32::MAX)
            });
        Self {
            capabilities,
            processor_count,
        }
    }

    /// The capability probe this helper was built with.
    ///
    /// The hardware filter chains take it directly, so the composition root can
    /// reach it without holding a second copy alongside the helper.
    #[must_use]
    pub fn capabilities(&self) -> &C {
        &self.capabilities
    }

    /// Creates a helper with an explicit host `processor_count`.
    ///
    /// Lets tests pin `Environment.ProcessorCount` so the thread-count port is
    /// deterministic across machines.
    #[must_use]
    pub fn with_processor_count(capabilities: C, processor_count: i32) -> Self {
        Self {
            capabilities,
            processor_count,
        }
    }

    // ----- encoder selection -------------------------------------------------

    /// Whether the running ffmpeg has an encoder for the audio `codec`.
    ///
    /// Port of `MediaEncoder.CanEncodeToAudioCodec`.
    #[must_use]
    pub fn can_encode_to_audio_codec(&self, codec: &str) -> bool {
        let encoder = if codec.eq_ignore_ascii_case("opus") {
            "libopus"
        } else if codec.eq_ignore_ascii_case("mp3") {
            "libmp3lame"
        } else {
            codec
        };
        self.capabilities.supports_encoder(encoder)
    }

    /// Selects the ffmpeg audio encoder for `state`.
    ///
    /// Port of `GetAudioEncoder`. Prefers Apple `aac_at` then `libfdk_aac` (when
    /// [`EncoderCapabilities`] reports them) for AAC output, mapping the other
    /// codecs to their ffmpeg encoder names.
    #[must_use]
    pub fn audio_encoder(&self, state: &EncodingJobInfo) -> String {
        let raw = state.output_audio_codec.as_deref().unwrap_or_default();
        let codec = if is_valid_container(raw) { raw } else { "aac" };

        if codec.eq_ignore_ascii_case("aac") {
            if self.capabilities.supports_encoder("aac_at") {
                return "aac_at".to_owned();
            }
            if self.capabilities.supports_encoder("libfdk_aac") {
                return "libfdk_aac".to_owned();
            }
            return "aac".to_owned();
        }

        match codec.to_ascii_lowercase().as_str() {
            "mp3" => "libmp3lame".to_owned(),
            "vorbis" => "libvorbis".to_owned(),
            "opus" => "libopus".to_owned(),
            "flac" => "flac".to_owned(),
            "dts" => "dca".to_owned(),
            "alac" => "alac".to_owned(),
            other => other.to_owned(),
        }
    }

    // ----- stream mapping ----------------------------------------------------

    /// Builds the ffmpeg `-map` arguments for `state`.
    ///
    /// Port of `GetMapArgs`: maps the selected video/audio/subtitle streams (or
    /// negatively maps missing tracks), honouring external streams and the
    /// subtitle delivery method.
    ///
    /// `hardware_graph` says the ported hardware filter chain built the video
    /// graph. It changes only the burned-in-graphical-subtitle case, where
    /// Ferrofin's own software graph labels its output and the ported ones do
    /// not — see the comment there.
    #[must_use]
    pub fn map_args(&self, state: &EncodingJobInfo, hardware_graph: bool) -> String {
        if state.video_stream.is_none() && state.audio_stream.is_none() {
            return if state.is_input_video {
                "-sn".to_owned()
            } else {
                String::new()
            };
        }

        if state.video_stream.as_ref().is_some_and(|s| s.index == -1) {
            return "-sn".to_owned();
        }

        if state.audio_stream.as_ref().is_some_and(|s| s.index == -1) {
            return if state.is_input_video {
                "-sn".to_owned()
            } else {
                String::new()
            };
        }

        let mut args = String::new();

        if let Some(video) = state.video_stream.as_ref() {
            if burns_graphical_subtitle(state) && !hardware_graph {
                // Ferrofin's own software overlay graph labels its output `[v]`;
                // map that, not the raw input video, so the burned-in subtitle
                // reaches the output. The ported hardware chains label nothing
                // — upstream leaves the graph output unlabeled for ffmpeg to add
                // automatically, and cancels the raw video with
                // `negative_map_args_by_filters` instead — so asking for `[v]`
                // there names a pad that does not exist and ffmpeg aborts.
                args.push_str("-map [v]");
            } else {
                let idx = find_index(&state.media_source.media_streams, video);
                let _ = write!(args, "-map 0:{idx}");
            }
        } else {
            args.push_str("-vn");
        }

        if let Some(audio) = state.audio_stream.as_ref() {
            let idx = find_index(&state.media_source.media_streams, audio);
            if audio.is_external {
                let external_audio_map_index = if needs_external_subtitle_muxing(state) {
                    2
                } else {
                    1
                };
                let _ = write!(args, " -map {external_audio_map_index}:{idx}");
            } else {
                let _ = write!(args, " -map 0:{idx}");
            }
        } else {
            args.push_str(" -map -0:a");
        }

        args.push_str(&subtitle_map_args(state));
        args
    }

    // ----- bitrate / quality / thread params ---------------------------------

    /// Builds the `-maxrate`/`-bufsize`/`-b:v` bitrate argument for
    /// `video_codec`.
    ///
    /// Port of `GetVideoBitrateParam`: the `libx264`/`libx265` (`-maxrate`/
    /// `-bufsize`) and `libsvtav1` (`-b:v`/`-bufsize`) arms, plus the generic
    /// fallback every encoder with no arm of its own takes — NVENC among them —
    /// and the QSV, VAAPI and VideoToolbox arms. `-mbbrc` is not here: v12.2
    /// moved it into `GetEncoderParam`. AMF is not supported. The VAAPI arm
    /// reads the driver from `capabilities`, which must be the planner's
    /// per-job probe (see
    /// [`Self::video_quality_param_with`]): this helper's own capabilities
    /// never carry the driver, so they always read as VBR.
    /// Returns empty when no output bitrate is set.
    #[must_use]
    pub fn video_bitrate_param(
        &self,
        capabilities: &C,
        state: &EncodingJobInfo,
        video_codec: &str,
    ) -> String {
        let Some(mut bitrate) = state.output_video_bitrate else {
            return String::new();
        };
        // Below 1 Mbps `h264_qsv` refuses the encode outright.
        if video_codec.eq_ignore_ascii_case("h264_qsv") {
            bitrate = bitrate.max(1000);
        }

        // Use i64 arithmetic then clamp to i32, matching the C# overflow guard.
        let bufsize =
            i32::try_from(min(i64::from(bitrate) * 2, i64::from(i32::MAX))).unwrap_or(i32::MAX);

        if video_codec.eq_ignore_ascii_case("libsvtav1") {
            return format!(" -b:v {bitrate} -bufsize {bufsize}");
        }

        if video_codec.eq_ignore_ascii_case("libx264")
            || video_codec.eq_ignore_ascii_case("libx265")
        {
            return format!(" -maxrate {bitrate} -bufsize {bufsize}");
        }

        if eq_any(video_codec, &["h264_qsv", "hevc_qsv", "av1_qsv"]) {
            // Some weaker H.264 hardware decoders need a strict CPB, so the
            // buffer optimisation is withheld below level 5.1.
            let factor = if state
                .actual_output_video_codec()
                .is_some_and(|c| c.eq_ignore_ascii_case("h264"))
                && state
                    .requested_level("h264")
                    .and_then(|l| invariant_float::parse::<f64>(&l))
                    .is_some_and(|l| l < 51.0)
            {
                1
            } else {
                2
            };
            // `maxrate = bitrate + 1` is what puts QSV into VBR rather than
            // CBR; the occupancy and buffer sizes are what let it ride out a
            // scene change without starving.
            let clamp = |v: i64| i32::try_from(min(v, i64::from(i32::MAX))).unwrap_or(i32::MAX);
            let maxrate = clamp(i64::from(bitrate) + 1);
            let init_occupancy = clamp(i64::from(bitrate) * i64::from(factor));
            let bufsize = clamp(i64::from(bitrate) * 2 * i64::from(factor));
            return format!(
                " -b:v {bitrate} -maxrate {maxrate} \
                 -rc_init_occupancy {init_occupancy} -bufsize {bufsize}"
            );
        }

        if eq_any(video_codec, &["h264_vaapi", "hevc_vaapi", "av1_vaapi"]) {
            // VBR in the i965 driver may result in pixelated output.
            let rc_mode = if capabilities.is_vaapi_device_intel_i965() {
                "CBR"
            } else {
                "VBR"
            };
            return format!(
                " -rc_mode {rc_mode} -b:v {bitrate} -maxrate {bitrate} -bufsize {bufsize}"
            );
        }

        if eq_any(video_codec, &["h264_videotoolbox", "hevc_videotoolbox"]) {
            // `-maxrate` and `-bufsize` can slow the encoder down, or hang it
            // when the value is very high.
            return format!(" -b:v {bitrate} -qmin -1 -qmax -1");
        }

        // The generic fallback every encoder with no arm of its own takes —
        // NVENC among them, which is why it lands here rather than in a vendor
        // branch. Unlike the libx264 shape this sets `-b:v` as well, so the
        // encoder targets the bitrate instead of merely capping it.
        format!(" -b:v {bitrate} -maxrate {bitrate} -bufsize {bufsize}")
    }

    /// Computes the target video bitrate value.
    ///
    /// Port of `GetVideoBitrateParamValue`: caps a requested bitrate to the
    /// source bitrate unless upscaling, applies the codec-efficiency scale
    /// factor, and clamps to `MAX_SANE_BITRATE`.
    #[must_use]
    pub fn video_bitrate_param_value(
        &self,
        request: &BaseEncodingJobOptions,
        video_stream: Option<&MediaStream>,
        output_video_codec: &str,
    ) -> i32 {
        let mut bitrate = request.video_bit_rate;

        if let Some(stream) = video_stream {
            let is_upscaling = matches!((request.height, stream.height), (Some(rh), Some(sh)) if rh > sh)
                && matches!((request.width, stream.width), (Some(rw), Some(sw)) if rw > sw);

            if !is_upscaling && let (Some(b), Some(sb)) = (bitrate, stream.bit_rate) {
                bitrate = Some(get_min_bitrate(sb, b));
            }

            if let Some(b) = bitrate {
                let compensated = bit_depth_compensated_bitrate(b, stream, 8);
                let input_codec = stream.codec.as_deref().unwrap_or_default();
                let mut scaled = scale_bitrate(compensated, input_codec, output_video_codec);
                if let Some(req) = request.video_bit_rate {
                    scaled = min(scaled, req);
                }
                bitrate = Some(scaled);
            }
        }

        min(bitrate.unwrap_or(0), MAX_SANE_BITRATE)
    }

    /// Computes the target audio bitrate.
    ///
    /// Port of `GetAudioBitrateParam(audioBitRate, audioCodec, audioStream,
    /// outputAudioChannels)`.
    #[must_use]
    pub fn audio_bitrate_param(
        &self,
        audio_bit_rate: Option<i32>,
        audio_codec: Option<&str>,
        audio_stream: Option<&MediaStream>,
        output_audio_channels: Option<i32>,
    ) -> Option<i32> {
        let stream = audio_stream?;

        let input_channels = stream.channels.unwrap_or(0);
        let output_channels = output_audio_channels.unwrap_or(0);
        let bitrate = audio_bit_rate.unwrap_or(i32::MAX);
        let codec = audio_codec.unwrap_or_default();

        let is_lossy_family = codec.is_empty()
            || ["aac", "mp3", "opus", "vorbis", "ac3", "eac3"]
                .iter()
                .any(|c| codec.eq_ignore_ascii_case(c));

        if is_lossy_family {
            return Some(match (input_channels, output_channels) {
                (i, o) if i >= 6 && (o >= 6 || o == 0) => min(640_000, bitrate),
                (i, o) if i > 0 && o > 0 => min(o * 128_000, bitrate),
                (i, _) if i > 0 => min(input_channels * 128_000, bitrate),
                _ => min(384_000, bitrate),
            });
        }

        if codec.eq_ignore_ascii_case("dts") || codec.eq_ignore_ascii_case("dca") {
            return Some(match (input_channels, output_channels) {
                (i, o) if i >= 6 && (o >= 6 || o == 0) => min(768_000, bitrate),
                (i, o) if i > 0 && o > 0 => min(o * 136_000, bitrate),
                (i, _) if i > 0 => min(input_channels * 136_000, bitrate),
                _ => min(672_000, bitrate),
            });
        }

        // Default: 128K per channel.
        Some(128_000 * output_audio_channels.or(stream.channels).unwrap_or(2))
    }

    /// Computes the ffmpeg `-threads` value.
    ///
    /// Port of `GetNumberOfThreads`: a per-request `CpuCoreLimit` (else the
    /// configured `EncodingThreadCount`) clamped to the host processor count;
    /// `<= 0` means "let ffmpeg decide" (`0`).
    #[must_use]
    pub fn number_of_threads(
        &self,
        state: Option<&EncodingJobInfo>,
        encoding_options: &EncodingOptions,
    ) -> i32 {
        let threads = state
            .and_then(|s| s.base_request.cpu_core_limit)
            .unwrap_or(encoding_options.encoding_thread_count);

        if threads <= 0 {
            return 0;
        }

        min(threads, self.processor_count)
    }

    // ----- quality param (software path) -------------------------------------

    /// Builds the encoder's quality argument for `video_encoder`: preset,
    /// CRF or bitrate, `-r`, profile, level and the codec-specific options.
    ///
    /// Port of `GetVideoQualityParam` minus its hardware low-power and i915
    /// preamble, which the planner emits from the concrete capabilities
    /// (`hw::quality::hardware_quality_preamble`). It reads the capabilities
    /// this helper was built with; see [`Self::video_quality_param_with`] for
    /// a job whose VAAPI driver was probed later.
    #[must_use]
    pub fn video_quality_param(
        &self,
        state: &EncodingJobInfo,
        video_encoder: &str,
        encoding_options: &EncodingOptions,
        default_preset: EncoderPreset,
    ) -> String {
        self.video_quality_param_with(
            &self.capabilities,
            state,
            video_encoder,
            encoding_options,
            default_preset,
        )
    }

    /// [`Self::video_quality_param`] against `capabilities` instead of the
    /// ones this helper was built with.
    ///
    /// `GetEncoderParam`'s VAAPI arm keys on `IsVaapiDeviceInteliHD`,
    /// `GetVideoBitrateParam`'s on `IsVaapiDeviceInteli965`, and
    /// `GetVideoQualityParam`'s VAAPI level on either, and the
    /// driver behind the configured render node is only known once the
    /// planner has probed it for the job. The boot capabilities never carry
    /// it, so the planner passes its per-job probe here.
    #[must_use]
    pub fn video_quality_param_with(
        &self,
        capabilities: &C,
        state: &EncodingJobInfo,
        video_encoder: &str,
        encoding_options: &EncodingOptions,
        default_preset: EncoderPreset,
    ) -> String {
        let mut param = String::new();

        let is_libx265 = video_encoder.eq_ignore_ascii_case("libx265");
        param.push_str(&encoder_param(
            encoding_options.encoder_preset,
            default_preset,
            encoding_options,
            video_encoder,
            is_libx265,
            capabilities.is_vaapi_device_intel_ihd(),
        ));
        param.push_str(&self.video_bitrate_param(capabilities, state, video_encoder));

        if let Some(framerate) = self.framerate_param(state) {
            let _ = write!(param, " -r {framerate}");
        }

        // Normalise the target codec name (h265/hevc collapse to hevc).
        let actual = state.actual_output_video_codec().unwrap_or_default();
        let target_video_codec =
            if actual.eq_ignore_ascii_case("h265") || actual.eq_ignore_ascii_case("hevc") {
                "hevc".to_owned()
            } else {
                actual.to_owned()
            };

        let profile = normalize_output_profile(state, &target_video_codec, video_encoder);
        // Two encoders have no profile option at all, so naming one is an
        // ffmpeg error rather than a no-op.
        if !profile.is_empty() && !eq_any(video_encoder, &["av1_nvenc", "h264_v4l2m2m"]) {
            let _ = write!(param, " -profile:v:0 {profile}");
        }

        param.push_str(&codec_specific_quality_args(
            state,
            video_encoder,
            &target_video_codec,
            encoding_options,
            capabilities.is_vaapi_device_intel_ihd() || capabilities.is_vaapi_device_intel_i965(),
        ));

        // Jellyfin's rate-control and film-grain settings for software AV1,
        // which libsvtav1 takes from ffmpeg 5.1 on (`GetVideoQualityParam`,
        // :2409-2413).
        if video_encoder.eq_ignore_ascii_case("libsvtav1")
            && capabilities.ffmpeg_at_least(super::hw::versions::MIN_FFMPEG_SVT_AV1_PARAMS)
        {
            param.push_str(
                " -svtav1-params:0 rc=1:tune=0:film-grain=0:enable-overlays=1:enable-tf=0",
            );
        }

        // From ffmpeg 6.0 the VAAPI H.26x encoders embed A/53 closed-caption
        // SEI, which can overflow the driver's packed-header limit ("Access
        // unit too large: 8192 < 20880"); `-sei -a53_cc` clears that flag
        // (`GetVideoQualityParam`, :2415-2421).
        if eq_any(video_encoder, &["h264_vaapi", "hevc_vaapi"])
            && capabilities
                .ffmpeg_at_least(super::hw::versions::MIN_FFMPEG_VAAPI_H26X_ENC_A53_CC_SEI)
        {
            param.push_str(" -sei -a53_cc");
        }

        param
    }

    /// The framerate `-r` value, if the request constrains it.
    ///
    /// Port of `GetFramerateParam`.
    #[must_use]
    pub fn framerate_param(&self, state: &EncodingJobInfo) -> Option<f32> {
        let request = &state.base_request;
        if let Some(framerate) = request.framerate {
            return Some(framerate);
        }

        let maxrate = request.max_framerate?;
        let content_rate = state.video_stream.as_ref()?.reference_frame_rate()?;
        (content_rate > maxrate).then_some(maxrate)
    }

    // ----- direct-play decision ----------------------------------------------

    /// Decides whether `video_stream` can be stream-copied (direct-play video).
    ///
    /// Port of `CanStreamCopyVideo`, whose range block asks this helper's
    /// [`EncoderCapabilities`] whether ffmpeg can strip the dynamic HDR
    /// metadata a copy needs removed. One divergence there: a Dolby Vision copy
    /// to a client that did not list `DOVI` needs its RPU stripped (see
    /// `range_type_copy_ok`).
    #[must_use]
    #[allow(
        clippy::needless_bool,
        reason = "the last of a chain of `return false` guards ported from CanStreamCopyVideo; folding only that one into the return hides the chain"
    )]
    pub fn can_stream_copy_video(
        &self,
        state: &EncodingJobInfo,
        video_stream: &MediaStream,
    ) -> bool {
        let request = &state.base_request;

        if !request.allow_video_stream_copy {
            return false;
        }

        let codec = video_stream.codec.as_deref().unwrap_or_default();

        if video_stream.is_interlaced && state.deinterlace(Some(codec), false) {
            return false;
        }

        if video_stream.is_anamorphic.unwrap_or(false) && request.require_non_anamorphic {
            return false;
        }

        // Can't stream copy if we're burning in subtitles.
        if request.subtitle_stream_index.is_some_and(|i| i >= 0)
            && state.subtitle_delivery_method == SubtitleDeliveryMethod::Encode
        {
            return false;
        }

        if codec.eq_ignore_ascii_case("h264")
            && video_stream.is_avc == Some(false)
            && request.require_avc
        {
            return false;
        }

        // Source and target codecs must match.
        if codec.is_empty()
            || (!state.supported_video_codecs.is_empty()
                && !state
                    .supported_video_codecs
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(codec)))
        {
            return false;
        }

        if !profile_range_rotation_copy_ok(&self.capabilities, state, video_stream, codec) {
            return false;
        }

        if let Some(max_width) = request.max_width
            && video_stream.width.is_none_or(|w| w > max_width)
        {
            return false;
        }

        if let Some(max_height) = request.max_height
            && video_stream.height.is_none_or(|h| h > max_height)
        {
            return false;
        }

        let requested_framerate = request.max_framerate.or(request.framerate);
        if let Some(req_fps) = requested_framerate {
            // 0.05 fps tolerance — some files record slightly above the intended rate.
            match video_stream.reference_frame_rate() {
                Some(fps) if fps <= req_fps + 0.05 => {}
                _ => return false,
            }
        }

        if let Some(req_bitrate) = request.video_bit_rate
            && video_stream.bit_rate.is_none_or(|b| b > req_bitrate)
        {
            // For LiveTV with no bitrate, try copy if other conditions are met.
            let is_live_without_bitrate = !request
                .live_stream_id
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty()
                && video_stream.bit_rate.is_none();
            if !is_live_without_bitrate {
                return false;
            }
        }

        if let Some(max_bit_depth) = state.requested_video_bit_depth(codec)
            && video_stream.bit_depth.is_some_and(|b| b > max_bit_depth)
        {
            return false;
        }

        if let Some(max_ref) = state.requested_max_ref_frames(codec)
            && video_stream.ref_frames.is_some_and(|r| r > max_ref)
        {
            return false;
        }

        if let Some(request_level) = state
            .requested_level(codec)
            .and_then(|l| invariant_float::parse::<f64>(&l))
            && video_stream.level.is_some_and(|l| l > request_level)
        {
            return false;
        }

        if state
            .input_container
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("avi"))
            && codec.eq_ignore_ascii_case("h264")
            && !video_stream.is_avc.unwrap_or(false)
        {
            return false;
        }

        true
    }

    /// The video-range portion of the copy decision.
    /// Decides whether `audio_stream` can be stream-copied, and reports the
    /// incompatibilities that would force a re-encode.
    ///
    /// Port of `CanStreamCopyAudio(..., out failureReasons)`.
    #[must_use]
    pub fn can_stream_copy_audio(
        &self,
        state: &EncodingJobInfo,
        audio_stream: &MediaStream,
        supported_audio_codecs: &[String],
    ) -> (bool, TranscodeReasons) {
        let request = &state.base_request;
        let failure_reasons =
            audio_stream_copy_failure_reasons(state, audio_stream, supported_audio_codecs);

        let ok = request.allow_audio_stream_copy
            && request.enable_auto_stream_copy
            && failure_reasons.is_empty();

        (ok, failure_reasons)
    }
}

/// Increases a low source bitrate before capping to the request. Port of
/// `GetMinBitrate`.
fn get_min_bitrate(source_bitrate: i32, requested_bitrate: i32) -> i32 {
    // Testing-derived multipliers to improve low-bitrate streams.
    let source = if source_bitrate <= 2_000_000 {
        // 2.5x, matching C# Convert.ToInt32(source * 2.5).
        f64_to_i32_round(f64::from(source_bitrate) * 2.5)
    } else if source_bitrate <= 3_000_000 {
        source_bitrate.saturating_mul(2)
    } else {
        source_bitrate
    };

    min(source, requested_bitrate)
}

/// The codec-efficiency scale factor. Port of `GetVideoBitrateScaleFactor`.
fn video_bitrate_scale_factor(codec: &str) -> f64 {
    if codec.eq_ignore_ascii_case("h265")
        || codec.eq_ignore_ascii_case("hevc")
        || codec.eq_ignore_ascii_case("vp9")
    {
        return 0.6;
    }
    if codec.eq_ignore_ascii_case("av1") {
        return 0.5;
    }
    1.0
}

/// Compensates the bitrate when reducing bit depth from 10-bit to a lower target.
///
/// 10-bit encoded video is more efficient; reducing depth without compensation
/// degrades quality at low bitrates. Port of `GetBitDepthCompensatedBitrate`.
fn bit_depth_compensated_bitrate(bitrate: i32, stream: &MediaStream, target_bit_depth: i32) -> i32 {
    if target_bit_depth >= 10 || stream.bit_depth.is_some_and(|d| d <= target_bit_depth) {
        return bitrate;
    }
    let Some(source_bitrate) = stream.bit_rate else {
        return bitrate;
    };
    let factor: f64 = match source_bitrate {
        ..=4_000_000 => 1.5,
        4_000_001..=8_000_000 => 1.2,
        8_000_001..=12_000_000 => 1.1,
        _ => 1.05,
    };
    f64_to_i32_round(f64::from(bitrate) * factor)
}

/// Scales a bitrate for a codec transition. Port of `ScaleBitrate` (public so
/// the planner can compute the h264-equivalent bitrate the resolution
/// normalizer keys on).
#[must_use]
pub fn scale_bitrate(bitrate: i32, input_video_codec: &str, output_video_codec: &str) -> i32 {
    let input_factor = video_bitrate_scale_factor(input_video_codec);
    let output_factor = video_bitrate_scale_factor(output_video_codec);

    // Never scale the real bitrate below the requested bitrate.
    let mut scale_factor = f64::max(output_factor / input_factor, 1.0);

    if bitrate <= 500_000 {
        scale_factor = f64::max(scale_factor, 4.0);
    } else if bitrate <= 1_000_000 {
        scale_factor = f64::max(scale_factor, 3.0);
    } else if bitrate <= 2_000_000 {
        scale_factor = f64::max(scale_factor, 2.5);
    } else if bitrate <= 3_000_000 {
        scale_factor = f64::max(scale_factor, 2.0);
    } else if bitrate >= 30_000_000 {
        // Don't scale beyond 30 Mbps — hardly noticeable and would overload
        // clients/encoders for av1->h264.
        scale_factor = 1.0;
    }

    f64_to_i32_round(scale_factor * f64::from(bitrate))
}

/// Rounds to `i32` with .NET `Convert.ToInt32` semantics (round-half-to-even),
/// saturating out-of-range results.
fn f64_to_i32_round(value: f64) -> i32 {
    let rounded = value.round_ties_even();
    // The clamp bounds the value to the i32 range before the cast, so the cast
    // cannot truncate; `f64 as i32` also saturates and maps NaN to 0.
    #[allow(clippy::cast_possible_truncation)]
    {
        rounded.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    }
}

/// Resolves the `-profile:v:0` value for the software path.
///
/// Port of the profile block of `GetVideoQualityParam`: pick the requested
/// profile, validate it against the target codec's known profiles, then apply
/// the codec/encoder-specific coercions (Main10→Main, Extended→Main, etc.).
fn normalize_output_profile(
    state: &EncodingJobInfo,
    target_video_codec: &str,
    video_encoder: &str,
) -> String {
    let mut profile = state
        .requested_profiles(target_video_codec)
        .into_iter()
        .next()
        .unwrap_or_default();
    // Strip whitespace (WhiteSpaceRegex `\s+`) then lowercase.
    profile.retain(|c| !c.is_whitespace());
    profile.make_ascii_lowercase();

    let video_profiles: &[&str] = if target_video_codec.eq_ignore_ascii_case("h264") {
        &VIDEO_PROFILES_H264
    } else if target_video_codec.eq_ignore_ascii_case("hevc") {
        &VIDEO_PROFILES_H265
    } else if target_video_codec.eq_ignore_ascii_case("av1") {
        &VIDEO_PROFILES_AV1
    } else {
        &[]
    };

    if !video_profiles
        .iter()
        .any(|p| p.eq_ignore_ascii_case(&profile))
    {
        profile.clear();
    }

    // We only transcode to HEVC 8-bit for now — force Main.
    if profile.contains("main10") || profile.contains("mainstill") {
        "main".clone_into(&mut profile);
    }
    // Extended is unsupported by known H.264 encoders — force Main.
    if profile.contains("extended") {
        "main".clone_into(&mut profile);
    }
    // Only libx264 supports H.264 High 10 — otherwise force High.
    if !video_encoder.eq_ignore_ascii_case("libx264") && profile.contains("high10") {
        "high".clone_into(&mut profile);
    }
    // AV1 encoders only need Main.
    if video_encoder.to_ascii_lowercase().contains("av1")
        && (profile.contains("high") || profile.contains("professional"))
    {
        "main".clone_into(&mut profile);
    }
    // `h264_vaapi` has no plain Baseline, so it gets the compatible
    // Constrained Baseline instead.
    if video_encoder.eq_ignore_ascii_case("h264_vaapi") && profile.contains("baseline") {
        "constrained_baseline".clone_into(&mut profile);
    }
    // Neither libx264 nor the other h264 hardware encoders support Constrained
    // Baseline — force plain Baseline.
    if eq_any(
        video_encoder,
        &["libx264", "h264_qsv", "h264_nvenc", "h264_rkmpp"],
    ) && profile.contains("baseline")
    {
        "baseline".clone_into(&mut profile);
    }
    // Likewise Constrained High — force plain High. Without this a client
    // asking for `constrainedhigh` reaches ffmpeg verbatim, which answers
    // `Unable to parse "profile" option value "constrainedhigh"` and never
    // starts the transcode.
    if eq_any(
        video_encoder,
        &[
            "libx264",
            "h264_qsv",
            "h264_nvenc",
            "h264_vaapi",
            "h264_rkmpp",
        ],
    ) && profile.contains("high")
    {
        "high".clone_into(&mut profile);
    }
    // `h264_videotoolbox` takes both constrained profiles, under ffmpeg's names.
    if video_encoder.eq_ignore_ascii_case("h264_videotoolbox") {
        if profile.contains("constrainedbaseline") {
            "constrained_baseline".clone_into(&mut profile);
        }
        if profile.contains("constrainedhigh") {
            "constrained_high".clone_into(&mut profile);
        }
    }

    profile
}

/// Whether `encoder` equals any of `names`, case-insensitively.
fn eq_any(encoder: &str, names: &[&str]) -> bool {
    names.iter().any(|n| encoder.eq_ignore_ascii_case(n))
}

/// The `-level` and codec-specific option strings for every encoder. Port of
/// the level + `-x264opts`/`-x265-params` tail of `GetVideoQualityParam`; split
/// out so `video_quality_param` stays within a readable length.
///
/// `vaapi_intel` is `IsVaapiDeviceInteliHD || IsVaapiDeviceInteli965`, which
/// gates the VAAPI encoders' level.
fn codec_specific_quality_args(
    state: &EncodingJobInfo,
    video_encoder: &str,
    target_video_codec: &str,
    encoding_options: &EncodingOptions,
    vaapi_intel: bool,
) -> String {
    let mut param = String::new();

    if let Some(level) =
        normalize_transcoding_level(state, state.requested_level(target_video_codec).as_deref())
    {
        if eq_any(video_encoder, &["av1_qsv", "libsvtav1"]) {
            // libsvtav1 and av1_qsv do NOT take the AV1 level number as
            // written: the spec's `major.minor` is packed two-bits-minor, so
            // level 16 must be spelled `60`, and a raw `-level 16` aborts a
            // libsvtav1 encode with "Invalid or undefined level specified".
            // Port of the shared `av1_qsv`/`libsvtav1` remap in
            // `GetVideoQualityParam`.
            // A zero fraction is still an integer to `NumberStyles.Any`
            // ("5.0" is 5); a real fraction fails the int parse in both, and
            // then neither side emits a level. Done on the string so no float
            // cast is involved. (`NumberStyles.Any` also allows exponent
            // notation, which this does not — no client sends "1e1" as a
            // level, and treating it as unparseable is the safe direction.)
            let integral = match level.trim().split_once('.') {
                Some((int, frac)) if frac.bytes().all(|b| b == b'0') => int,
                _ => level.trim(),
            };
            if let Ok(av1_level) = integral.parse::<i32>() {
                let x = 2 + (av1_level >> 2);
                let y = av1_level & 3;
                // Wrapping rather than checked: C# computes this unchecked, and
                // this is `pub`, so a caller pairing `libsvtav1` with an
                // uncapped level must not panic a debug build.
                let level = x.wrapping_mul(10).wrapping_add(y);
                let _ = write!(param, " -level {level}");
            }
        } else if video_encoder.eq_ignore_ascii_case("hevc_qsv") {
            // hevc_qsv takes the MFX level, HEVC's `general_level_idc` divided
            // by 3: the clamped 150 is `-level 50`. A raw 150 or 120 fails the
            // encoder at open with "some encoding parameters are not supported
            // by the QSV runtime" (exit 218). Port of upstream's `hevc_qsv use
            // -level 51 instead of -level 153`, which divides the double with
            // no rounding or range check. For every value an HEVC level can
            // be, `{}` prints what .NET's `double.ToString()` does (150 / 3 is
            // "50"); .NET switches to `E` notation only below 1e-5.
            if let Some(hevc_level) = invariant_float::parse::<f64>(&level) {
                let _ = write!(param, " -level {}", hevc_level / 3.0);
            }
        } else if is_nvenc_encoder(video_encoder) {
            // NVENC gets NO level. It cannot adjust one, so an unreachable
            // level is a hard failure rather than a clamp: real ffmpeg answers
            // `-c:v h264_nvenc -level 30` on 1080p with "InitializeEncoder
            // failed: invalid param (8): Invalid Level." Upstream's arm here is
            // deliberately empty for the same reason.
        } else if eq_any(video_encoder, &["h264_vaapi", "hevc_vaapi", "av1_vaapi"]) {
            // Upstream: "level option may cause corrupted frames on AMD VAAPI",
            // so only the Intel drivers get one.
            if vaapi_intel {
                let _ = write!(param, " -level {level}");
            }
        } else if !video_encoder.eq_ignore_ascii_case("libx265") {
            // libx264, h264_qsv and any other encoder reaching here accept the
            // level as written. libx265 takes its level through `-x265-params`
            // only. Upstream's AMF and RKMPP arms are not ported: those
            // encoders are out of scope (CLAUDE.md) and fall back to software.
            let _ = write!(param, " -level {level}");
        }
    }

    if video_encoder.eq_ignore_ascii_case("libx264") {
        param.push_str(" -x264opts:0 subme=0:me_range=16:rc_lookahead=10:me=hex:open_gop=0");
    }

    if video_encoder.eq_ignore_ascii_case("libx265") {
        param.push_str(" -x265-params:0 no-scenecut=1:no-open-gop=1:no-info=1");
        if preset_ordinal(encoding_options.encoder_preset)
            < preset_ordinal(EncoderPreset::ultrafast)
        {
            param.push_str(":subme=3:merange=25:rc-lookahead=10:me=star:ctu=32:max-tu-size=32:min-cu-size=16:rskip=2:rskip-edge-threshold=2:no-sao=1:no-strong-intra-smoothing=1");
        }
    }

    param
}

/// Builds the encoder's preset/quality argument. Port of `GetEncoderParam`:
/// the libx264/libx265, libsvtav1, VAAPI, QSV, NVENC and VideoToolbox arms.
/// AMF has no arm, as it is out of scope (CLAUDE.md, "Current scope").
///
/// `vaapi_intel_ihd` is `IMediaEncoder.IsVaapiDeviceInteliHD`, which gates
/// the VAAPI arm.
fn encoder_param(
    preset: EncoderPreset,
    _default_preset: EncoderPreset,
    encoding_options: &EncodingOptions,
    video_encoder: &str,
    is_libx265: bool,
    vaapi_intel_ihd: bool,
) -> String {
    let mut param = String::new();
    // EncodingOptions.EncoderPreset is non-nullable and defaults to auto.
    // It reaches the native helper as a present value, including explicit auto.
    let encoder_preset = preset;

    if video_encoder.eq_ignore_ascii_case("libx264") || is_libx265 {
        // The explicit auto arm always chooses veryfast.
        let preset_string = if encoder_preset == EncoderPreset::auto {
            preset_name(EncoderPreset::veryfast)
        } else {
            preset_name(encoder_preset)
        };
        let _ = write!(param, " -preset {preset_string}");

        let encode_crf = if is_libx265 {
            encoding_options.h265_crf
        } else {
            encoding_options.h264_crf
        };

        if (0..=51).contains(&encode_crf) {
            let _ = write!(param, " -crf {encode_crf}");
        } else {
            let default_crf = if is_libx265 { "28" } else { "23" };
            let _ = write!(param, " -crf {default_crf}");
        }
    } else if video_encoder.eq_ignore_ascii_case("libsvtav1") {
        // Recommended preset 10; presets < 5 are too slow for on-the-fly encode.
        // Arms kept verbatim from the C# switch (auto/placebo/faster all map to
        // preset 10) even though some bodies coincide.
        #[allow(clippy::match_same_arms)]
        let preset = match encoder_preset {
            EncoderPreset::veryslow => " -preset 5",
            EncoderPreset::slower => " -preset 6",
            EncoderPreset::slow => " -preset 7",
            EncoderPreset::medium => " -preset 8",
            EncoderPreset::fast => " -preset 9",
            EncoderPreset::faster => " -preset 10",
            EncoderPreset::veryfast => " -preset 11",
            EncoderPreset::superfast => " -preset 12",
            EncoderPreset::ultrafast => " -preset 13",
            _ => " -preset 10",
        };
        param.push_str(preset);
    } else if eq_any(video_encoder, &["h264_vaapi", "hevc_vaapi", "av1_vaapi"]) {
        // "-compression_level is not reliable on AMD." `auto` and `placebo`
        // get nothing.
        if vaapi_intel_ihd {
            #[allow(clippy::match_same_arms)]
            let level = match encoder_preset {
                EncoderPreset::veryslow => " -compression_level 1",
                EncoderPreset::slower => " -compression_level 2",
                EncoderPreset::slow => " -compression_level 3",
                EncoderPreset::medium => " -compression_level 4",
                EncoderPreset::fast => " -compression_level 5",
                EncoderPreset::faster => " -compression_level 6",
                EncoderPreset::veryfast | EncoderPreset::superfast | EncoderPreset::ultrafast => {
                    " -compression_level 7"
                }
                _ => "",
            };
            param.push_str(level);
        }
    } else if eq_any(video_encoder, &["h264_qsv", "hevc_qsv", "av1_qsv"]) {
        // QSV names seven of x264's presets; anything else, `auto` included,
        // runs at veryfast.
        let preset = if matches!(
            encoder_preset,
            EncoderPreset::veryslow
                | EncoderPreset::slower
                | EncoderPreset::slow
                | EncoderPreset::medium
                | EncoderPreset::fast
                | EncoderPreset::faster
                | EncoderPreset::veryfast
        ) {
            encoder_preset
        } else {
            EncoderPreset::veryfast
        };
        let _ = write!(param, " -preset {}", preset_name(preset));
        // MacroBlock-level rate control, for subjective quality. AV1 QSV
        // does not take it.
        if eq_any(video_encoder, &["h264_qsv", "hevc_qsv"]) {
            param.push_str(" -mbbrc 1");
        }
    } else if is_nvenc_encoder(video_encoder) {
        // NVENC's presets run p1 (fastest) to p7 (best quality), the opposite
        // direction to x264's names. The mapping is not monotonic in x264's
        // ordering: upstream's catch-all takes `auto`, the three fastest
        // presets AND `placebo` — the slowest — all to p1.
        let preset = match encoder_preset {
            EncoderPreset::veryslow => " -preset p7",
            EncoderPreset::slower => " -preset p6",
            EncoderPreset::slow => " -preset p5",
            EncoderPreset::medium => " -preset p4",
            EncoderPreset::fast => " -preset p3",
            EncoderPreset::faster => " -preset p2",
            _ => " -preset p1",
        };
        param.push_str(preset);
        // Spatial adaptive quantisation, for subjective quality (12.2). H.264
        // is left out because Maxwell 1 does not support it.
        if !video_encoder.eq_ignore_ascii_case("h264_nvenc") {
            param.push_str(" -spatial-aq 1 -aq-strength 15");
        }
    } else if eq_any(video_encoder, &["h264_videotoolbox", "hevc_videotoolbox"]) {
        // The four slowest presets favour quality, every other one speed.
        let prio_speed = match encoder_preset {
            EncoderPreset::veryslow
            | EncoderPreset::slower
            | EncoderPreset::slow
            | EncoderPreset::medium => " -prio_speed 0",
            _ => " -prio_speed 1",
        };
        param.push_str(prio_speed);
    }

    param
}

/// Whether `encoder` is one of the three NVENC encoders.
fn is_nvenc_encoder(encoder: &str) -> bool {
    encoder.eq_ignore_ascii_case("h264_nvenc")
        || encoder.eq_ignore_ascii_case("hevc_nvenc")
        || encoder.eq_ignore_ascii_case("av1_nvenc")
}

/// The integer ordinal of a preset (its C# enum value).
///
/// [`EncoderPreset`] does not derive `Ord`, so speed comparisons (`preset <
/// ultrafast`) that the C# does on the backing `int` go through the discriminant
/// mirrored from `MediaBrowser.Model.Entities.EncoderPreset`.
fn preset_ordinal(preset: EncoderPreset) -> i32 {
    preset.json_value()
}

/// The ffmpeg preset token for a preset. Port of
/// `EncoderPreset.ToString().ToLowerInvariant()`.
fn preset_name(preset: EncoderPreset) -> std::borrow::Cow<'static, str> {
    preset.json_name()
}

/// Clamps a requested level to a codec-safe maximum. Port of
/// `NormalizeTranscodingLevel`. Returns `None` for a non-numeric level.
///
/// Public because the HLS master playlist's `GetOutputVideoCodecLevel` runs the
/// requested level through the same clamp before formatting the `CODECS` entry.
#[must_use]
pub fn normalize_transcoding_level(state: &EncodingJobInfo, level: Option<&str>) -> Option<String> {
    // `double.TryParse(level, CultureInfo.InvariantCulture, …)` takes trailing
    // NULs, which .NET's argv then cuts off; a NUL in an argument fails the spawn.
    let level = level.map(|l| l.trim_end_matches('\0'));
    let request_level = invariant_float::parse::<f64>(level?)?;
    let codec = state.actual_output_video_codec().unwrap_or_default();

    if codec.eq_ignore_ascii_case("av1") {
        // Cap to AV1 level 5.3 (15) for compatibility.
        if !(0.0..15.0).contains(&request_level) {
            return Some("15".to_owned());
        }
    } else if codec.eq_ignore_ascii_case("hevc") || codec.eq_ignore_ascii_case("h265") {
        // Cap to HEVC level 5.0 (150).
        if !(0.0..150.0).contains(&request_level) {
            return Some("150".to_owned());
        }
    } else if codec.eq_ignore_ascii_case("h264") {
        // Cap to H.264 level 5.1 (51).
        if !(0.0..51.0).contains(&request_level) {
            return Some("51".to_owned());
        }
    }

    level.map(str::to_owned)
}

/// Port of `NormalizeSubtitleEmbed`: an `Embed` of a `DVBSUB` stream becomes
/// `Encode` (burn-in), because a remuxed DVB subtitle is mispositioned after
/// conversion. Every other stream and method is returned unchanged.
///
/// Upstream runs it in `AttachMediaSourceInfo`, once the subtitle stream and
/// its delivery method are known and before anything reads the method.
#[must_use]
pub fn normalize_subtitle_embed(
    subtitle_stream: Option<&MediaStream>,
    method: SubtitleDeliveryMethod,
) -> SubtitleDeliveryMethod {
    let is_dvb = subtitle_stream
        .and_then(|sub| sub.codec.as_deref())
        .is_some_and(|codec| codec.eq_ignore_ascii_case(super::hw::input_args::DVBSUB_CODEC));
    if method == SubtitleDeliveryMethod::Embed && is_dvb {
        SubtitleDeliveryMethod::Encode
    } else {
        method
    }
}

/// Port of `GetSubtitleEmbedArguments`: for an `Embed` subtitle, the codec the
/// embedded track is written as and its default flag,
/// ` -codec:s:0 {codec} -disposition:s:0 default`; otherwise empty.
///
/// The codec is the first of [`EncodingJobInfo::supported_subtitle_codecs`],
/// or `copy` when there is none or it names the source codec (ignoring case).
/// `GetProgressiveVideoFullCommandLine` appends it after the audio arguments.
///
/// The stream routes reject a `subtitleCodec` outside the container pattern
/// before a job exists (`stream_pattern_failures` in the API crate, upstream's
/// `[RegularExpression(ContainerValidationRegexStr)]`). Because the value is
/// written into the command line, a name outside that pattern is also treated
/// as no name here, so a caller that skipped the route check cannot add
/// arguments.
#[must_use]
pub fn subtitle_embed_arguments(state: &EncodingJobInfo) -> String {
    let Some(sub) = state
        .subtitle_stream
        .as_ref()
        .filter(|_| state.subtitle_delivery_method == SubtitleDeliveryMethod::Embed)
    else {
        return String::new();
    };
    let format = state
        .supported_subtitle_codecs
        .first()
        .map(String::as_str)
        .filter(|format| ferrofin_model::media_info::is_valid_stream_identifier(format))
        .unwrap_or_default();
    let codec = if format.is_empty()
        || sub
            .codec
            .as_deref()
            .is_some_and(|source| source.eq_ignore_ascii_case(format))
    {
        "copy"
    } else {
        format
    };
    format!(" -codec:s:0 {codec} -disposition:s:0 default")
}

/// The subtitle portion of [`EncodingHelper::map_args`]. Port of the
/// subtitle-delivery-method branch of `GetMapArgs`; split out so `map_args`
/// stays within a readable length.
fn subtitle_map_args(state: &EncodingJobInfo) -> String {
    let method = state.subtitle_delivery_method;
    let Some(sub) = state.subtitle_stream.as_ref() else {
        return " -map -0:s".to_owned();
    };

    if method == SubtitleDeliveryMethod::Hls {
        return " -map -0:s".to_owned();
    }

    if method == SubtitleDeliveryMethod::Embed {
        if sub.is_external {
            // External subtitle is FFmpeg input 1. For single-stream files the
            // in-file index is 0; for multi-stream containers count the same-file
            // streams preceding the selected one. The copy cut to the start
            // (gl-1199) holds the one track, whatever file it came from.
            if state.trimmed_subtitle_path.is_some() {
                return " -map 1:0".to_owned();
            }
            let in_file_index = state
                .media_source
                .media_streams
                .iter()
                .filter(|s| s.path == sub.path)
                .take_while(|s| s.index != sub.index)
                .count();
            return format!(" -map 1:{in_file_index}");
        }
        let idx = find_index(&state.media_source.media_streams, sub);
        return format!(" -map 0:{idx}");
    }

    if sub.is_external && !sub.is_text_subtitle_stream() {
        let idx = find_index(&state.media_source.media_streams, sub);
        return format!(" -map 1:{idx} -sn");
    }

    String::new()
}

/// The `-map -0:{video}` that cancels the positively-mapped video stream.
/// Port of `GetNegativeMapArgsByFilters`.
///
/// A `-filter_complex` whose output carries no label is added to the output
/// automatically by ffmpeg. The video is therefore mapped twice — once by
/// `GetMapArgs` and once as the graph's result — unless the raw one is
/// cancelled here, which produces two video streams in the output rather
/// than an error. Only `-filter_complex` needs it: a `-vf` filters the
/// mapped stream in place.
#[must_use]
pub fn negative_map_args_by_filters(
    state: &EncodingJobInfo,
    video_process_filters: &str,
) -> String {
    let Some(video) = state.video_stream.as_ref() else {
        return String::new();
    };
    if !video_process_filters.contains("-filter_complex") {
        return String::new();
    }
    let idx = find_index(&state.media_source.media_streams, video);
    format!("-map -0:{idx} ")
}

/// The 0-based ffmpeg stream index of `stream_to_find` among same-path streams.
/// Port of `EncodingHelper.FindIndex`.
///
/// This is the number ffmpeg wants in a `-map` or a filter pad, and it is NOT
/// the stream's own `Index` — the two diverge as soon as a source's streams are
/// not contiguously indexed.
#[must_use]
pub fn find_index(media_streams: &[MediaStream], stream_to_find: &MediaStream) -> i32 {
    let mut index = 0i32;
    for current in media_streams {
        if current == stream_to_find {
            return index;
        }
        if current.path == stream_to_find.path {
            index += 1;
        }
    }
    -1
}

/// The ffmpeg stream index of a subtitle track: [`find_index`], plus, for an
/// embedded track of a Blu-ray source, the TrueHD and Atmos audio streams
/// before it, which ffprobe does not list but ffmpeg counts. Port of
/// `EncodingHelper.GetSubtitleStreamIndexForFfmpeg`; `-1` when the track is
/// not among the source's streams.
#[must_use]
pub fn get_subtitle_stream_index_for_ffmpeg(
    media_source: &MediaSourceInfo,
    subtitle_stream: &MediaStream,
) -> i32 {
    let index = find_index(&media_source.media_streams, subtitle_stream);
    if index == -1
        || subtitle_stream.is_external
        || media_source.video_type != Some(VideoType::BluRay)
    {
        return index;
    }
    let hidden_before = media_source
        .media_streams
        .iter()
        .filter(|stream| {
            stream.stream_type == MediaStreamType::Audio
                && !stream.is_external
                && stream.codec.as_deref().is_some_and(|codec| {
                    codec.eq_ignore_ascii_case("truehd") || codec.eq_ignore_ascii_case("atmos")
                })
                && stream.index < subtitle_stream.index
        })
        .count();
    index.saturating_add(i32::try_from(hidden_before).unwrap_or(i32::MAX))
}

/// The VBR arguments for `encoder` at `bitrate` over `channels`, or `None`
/// when the encoder has no VBR mode here and is encoded at `-b:a`. Port of
/// `EncodingHelper.GetAudioVbrModeParam`, thresholds verbatim, chosen by the
/// bitrate per channel.
#[must_use]
pub fn audio_vbr_mode_param(encoder: &str, bitrate: i32, channels: i32) -> Option<String> {
    let per_channel = bitrate / channels.max(1);
    if encoder.eq_ignore_ascii_case("libfdk_aac") {
        let mode = match per_channel {
            ..32_000 => 1,
            32_000..48_000 => 2,
            48_000..64_000 => 3,
            64_000..96_000 => 4,
            _ => 5,
        };
        return Some(format!("-vbr:a {mode}"));
    }
    if encoder.eq_ignore_ascii_case("libmp3lame") {
        // lame's VBR is only good for a certain bitrate range; below and
        // above it, ABR.
        if per_channel > 48_000 && per_channel < 122_500 {
            let quality = match per_channel {
                ..64_000 => 6,
                64_000..88_000 => 4,
                88_000..112_000 => 2,
                _ => 0,
            };
            return Some(format!("-qscale:a {quality}"));
        }
        return Some(format!("-abr:a 1 -b:a {bitrate}"));
    }
    if encoder.eq_ignore_ascii_case("aac_at") {
        // aac_at's CVBR mode.
        return Some(format!("-aac_at_mode:a 2 -b:a {bitrate}"));
    }
    if encoder.eq_ignore_ascii_case("libvorbis") {
        let quality = match per_channel {
            ..40_000 => 0,
            40_000..56_000 => 2,
            56_000..80_000 => 4,
            80_000..112_000 => 6,
            _ => 8,
        };
        return Some(format!("-qscale:a {quality}"));
    }
    None
}

/// Whether the encoded output would embed a burnt-in subtitle. Port of
/// `ShouldEncodeSubtitle`.
#[must_use]
pub fn should_encode_subtitle(state: &EncodingJobInfo) -> bool {
    state.subtitle_delivery_method == SubtitleDeliveryMethod::Encode
        || (state.base_request.always_burn_in_subtitle_when_transcoding
            && !EncodingJobInfo::is_copy_codec(state.output_video_codec.as_deref()))
}

/// Whether the transcode burns a **graphical** (image-based, e.g. DVDSUB/PGS)
/// subtitle into the video. Those must be composited with an `overlay` filter
/// (producing a `[v]` label the muxer maps), unlike text subtitles which are
/// delivered externally. Shared by [`map_args`](EncodingHelper::map_args) and the
/// segment planner so the filter, the `-map [v]`, and the decode path agree.
#[must_use]
pub fn burns_graphical_subtitle(state: &EncodingJobInfo) -> bool {
    should_encode_subtitle(state)
        && state.video_stream.is_some()
        && state
            .subtitle_stream
            .as_ref()
            .is_some_and(|s| !s.is_text_subtitle_stream())
}

/// The software HDR→SDR tonemap filter chain, ending in 8-bit `yuv420p`.
///
/// A Ferrofin addition with no upstream counterpart: the transcode planner puts
/// it in `tonemapx`'s place on an ffmpeg without that filter (a vanilla build),
/// where upstream's `GetSwVidFilterChain` does not tonemap at all. It
/// linearizes at 100-nit nominal peak, converts to BT.709 primaries, tone-maps
/// with the Hable operator (no desaturation), then re-encodes
/// transfer/matrix/range for SDR and hands the encoder 8-bit 4:2:0. Requires an
/// ffmpeg built with `--enable-libzimg` (every mainstream distro build).
pub const SOFTWARE_TONEMAP_FILTER: &str = "zscale=t=linear:npl=100,format=gbrpf32le,\
                                           zscale=p=bt709,tonemap=tonemap=hable:desat=0,\
                                           zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

/// The frame-rate handling option for an ffmpeg run, `-fps_mode` or `-vsync`.
///
/// Port of `EncodingHelper.GetVideoSyncOption`. `-vsync` was deprecated in
/// ffmpeg 5.1 in favour of `-fps_mode`, which takes a word where `-vsync` took
/// a number; below 5.1 the number is passed through unchanged. An unrecognised
/// number yields nothing at all rather than a flag ffmpeg would reject.
///
/// Returns the option **with a leading space**, or the empty string — the same
/// shape as the rest of the argument fragments, so callers concatenate and
/// `trim()` once at the end.
#[must_use]
pub fn video_sync_option(video_sync: &str, ffmpeg_version: Option<FfmpegVersion>) -> String {
    if video_sync.is_empty() {
        return String::new();
    }

    if ffmpeg_version.is_some_and(|v| v >= super::hw::versions::MIN_FFMPEG_FPS_MODE_OPTION) {
        // Anything unparseable or outside the table is dropped, matching
        // upstream: it would rather emit no option than an invalid one.
        return match video_sync.parse::<i32>() {
            Ok(-1) => " -fps_mode auto".to_owned(),
            Ok(0) => " -fps_mode passthrough".to_owned(),
            Ok(1) => " -fps_mode cfr".to_owned(),
            Ok(2) => " -fps_mode vfr".to_owned(),
            _ => String::new(),
        };
    }

    format!(" -vsync {video_sync}")
}

/// The GOP-only encoders that can force keyframes after all, once a forced
/// I-frame is made an IDR frame, and the option that does it.
const FORCED_IDR_ENCODERS: [(&str, &str); 6] = [
    ("h264_nvenc", "-forced-idr:v:0"),
    ("hevc_nvenc", "-forced-idr:v:0"),
    ("av1_nvenc", "-forced-idr:v:0"),
    ("h264_qsv", "-forced_idr:v:0"),
    ("hevc_qsv", "-forced_idr:v:0"),
    ("av1_qsv", "-forced_idr:v:0"),
];

/// Upstream's encoders that cannot force a keyframe, so only a pinned GOP
/// cuts segments. Upstream's list but for `libsvtav1`, which forces keyframes
/// (see [`hls_video_key_frame_arguments`]); [`FORCED_IDR_ENCODERS`] is checked
/// first and takes its NVENC and QSV entries.
const GOP_ONLY_KEYFRAME_ENCODERS: [&str; 10] = [
    "h264_qsv",
    "h264_nvenc",
    "h264_amf",
    "h264_rkmpp",
    "hevc_qsv",
    "hevc_nvenc",
    "hevc_rkmpp",
    "av1_qsv",
    "av1_nvenc",
    "av1_amf",
];

/// Encoders that honour `-force_key_frames` and need no pinned GOP.
const FORCED_KEYFRAME_ENCODERS: [&str; 5] = [
    "libx264",
    "libx265",
    "h264_vaapi",
    "hevc_vaapi",
    "av1_vaapi",
];

/// The arguments that put a keyframe at every HLS segment boundary, so the
/// muxer cuts on `-hls_time` and segment N holds the time range the playlist
/// says it does.
///
/// Port of `EncodingHelper.GetHlsVideoKeyFrameArguments`. Some encoders
/// cannot force a keyframe, so they get a GOP of one segment instead; the
/// rest get the forced-keyframe expression, and an unknown encoder gets both.
/// `frame_rate` sizes the GOP in output frames; `None` pins no GOP, as
/// upstream does without a frame rate. A zero, negative or non-finite rate (a
/// probed `0/1`) counts as none here, where upstream would emit an all-intra
/// `-g 0` or an unparseable `NaN`.
///
/// Divergence: upstream gives NVENC and QSV the GOP alone, because their
/// forced I-frames are not IDR frames. Their `forced-idr` (NVENC) or
/// `forced_idr` (QSV) option makes them so, and a keyframe forced on time
/// then cuts every segment, where a GOP needs the rate ffmpeg encodes at,
/// which ffprobe's rates misstate on VFR, doubled-`tbr` and millisecond-grid
/// sources. NVENC is verified on real hardware; the QSV half rests on
/// qsvenc's source (`forced_idr` marks a forced frame IDR) and has not yet
/// been run on an Intel GPU.
///
/// Divergence: upstream gives `libsvtav1` the GOP alone too, which on a
/// doubled-`tbr` source (`25 fps, 50 tbr`) spans two segments. libsvtav1
/// honours `-force_key_frames` (ffmpeg n9.0.1 with SVT-AV1 4.2 cuts every
/// segment on time), so it takes the unknown encoder's arm: the forced
/// keyframes, and the GOP, which still cuts segments on an older ffmpeg
/// whose libsvtav1 wrapper ignores a forced keyframe.
///
/// The expression is unquoted because the result is split on whitespace into
/// argv, not handed to a shell. Returns the arguments **with a leading
/// space**, or the empty string.
#[must_use]
pub fn hls_video_key_frame_arguments(
    caps: &super::hw::capabilities::FfmpegCapabilities,
    codec: &str,
    segment_length: i32,
    frame_rate: Option<f32>,
) -> String {
    let key_frame_arg = format!(" -force_key_frames:0 expr:gte(t,n_forced*{segment_length})");
    // Forcing keyframes is not enough on its own: a scene cut can put a
    // keyframe mid-segment and push the next forced one past the boundary.
    let gop_arg = frame_rate
        .filter(|rate| rate.is_finite() && *rate > 0.0)
        .map_or_else(String::new, |rate| {
            let gop = (f64::from(segment_length) * f64::from(rate)).ceil();
            format!(" -g:v:0 {gop} -keyint_min:v:0 {gop}")
        });
    let is_one_of = |encoders: &[&str]| encoders.iter().any(|e| e.eq_ignore_ascii_case(codec));

    let forced_idr = FORCED_IDR_ENCODERS
        .iter()
        .find(|(encoder, _)| encoder.eq_ignore_ascii_case(codec));

    let mut args = if let Some((_, option)) = forced_idr {
        format!(" {option} 1{key_frame_arg}")
    } else if is_one_of(&GOP_ONLY_KEYFRAME_ENCODERS) {
        gop_arg
    } else if is_one_of(&FORCED_KEYFRAME_ENCODERS) {
        if codec.eq_ignore_ascii_case("libx264") {
            // Stops libx264's scene-cut detection from breaking the forced keyframes.
            key_frame_arg + " -sc_threshold:v:0 0"
        } else {
            key_frame_arg
        }
    } else {
        key_frame_arg + &gop_arg
    };

    // The AMD HEVC VA-API encoder's in-band parameter sets disagree with the
    // extradata ffmpeg writes, which breaks decoding as `hvc1`; extracting the
    // extradata from the in-band sets works around it.
    if codec.eq_ignore_ascii_case("hevc_vaapi") && caps.is_vaapi_device_amd() {
        args.push_str(" -flags:v -global_header -bsf:v extract_extradata=remove=0");
    }
    args
}

/// Whether a re-encoded video stream needs the HDR→SDR tonemap chain.
///
/// True when the source stream carries an HDR transfer (HDR10/HLG/Dolby
/// Vision, via [`MediaStream::video_range`]) — the software encode targets are
/// SDR (`libx264`), so an untonemapped encode renders washed out. The planner
/// reads it to choose [`SOFTWARE_TONEMAP_FILTER`] on an ffmpeg without
/// `tonemapx`, on the re-encode path only (a stream copy passes HDR through).
#[must_use]
pub fn requires_software_tonemap(video_stream: Option<&MediaStream>) -> bool {
    video_stream.is_some_and(|s| s.video_range() == ferrofin_model::data::VideoRange::Hdr)
}

/// Whether an HLS job must re-encode audio it could otherwise stream-copy.
///
/// Port of `preventHlsAudioCopy` in `EncodingHelper.TryStreamCopy`: when an
/// HLS job (`TranscodingJobType.Hls`) re-encodes its video stream and the
/// administrator chose [`HlsAudioSeekStrategy::TranscodeAudio`], copied audio
/// is refused. A re-encoded video is trimmed to the exact seek point, but
/// copied audio starts at the preceding keyframe, so the two drift apart after
/// a seek; re-encoding the audio keeps the timestamps accurate at the cost of
/// the audio encode. `state.output_video_codec` must already hold the video
/// copy decision (`"copy"` when the video is remuxed), as it does upstream.
///
/// This only vetoes the compatibility-based copy: a user without the
/// audio-transcoding permission is still forced to copy, exactly as upstream's
/// `else` branch does.
#[must_use]
pub fn prevent_hls_audio_copy(state: &EncodingJobInfo, encoding_options: &EncodingOptions) -> bool {
    state.transcoding_type == TranscodingJobType::Hls
        && state.video_stream.is_some()
        && !EncodingJobInfo::is_copy_codec(state.output_video_codec.as_deref())
        && encoding_options.hls_audio_seek_strategy == HlsAudioSeekStrategy::TranscodeAudio
}

/// The `-af` audio filter value for a re-encoded audio stream, if any.
///
/// Port of `GetAudioFilterParam`: when downmixing a more-than-stereo source to
/// 2 channels, first applies the configured `DownMixStereoAlgorithm` filter
/// (a `pan=stereo|…` expression from the upstream filter table), then boosts
/// the volume by `DownMixAudioBoost` (default `2` — a plain downmix roughly
/// halves perceived loudness, so Jellyfin doubles it back). The `asetpts`
/// branch is skipped: it fires only beside a text subtitle burned into a
/// progressive video that does *not* copy timestamps, with the `setpts` that
/// breaks that video (gl-2270).
///
/// Returns the comma-separated filter chain (e.g.
/// `"pan=stereo|…,volume=2"`), or `None` when no filters are needed.
#[must_use]
pub fn audio_filter_param(
    state: &EncodingJobInfo,
    encoding_options: &EncodingOptions,
) -> Option<String> {
    let downmixing_to_stereo = state.output_audio_channels == Some(2)
        && state
            .audio_stream
            .as_ref()
            .is_some_and(|s| s.channels.is_some_and(|c| c > 2));
    if !downmixing_to_stereo {
        return None;
    }

    let mut filters: Vec<&str> = Vec::new();
    let mut volume_buf = String::new();

    // Algorithm filter (pan=stereo|…) comes first — it sets the output layout.
    if let Some(audio) = state.audio_stream.as_ref() {
        let layout = super::downmix::infer_channel_layout(audio);
        if let Some(f) = super::downmix::algorithm_filter_string(
            encoding_options.down_mix_stereo_algorithm,
            layout,
        ) {
            filters.push(f);
        }
    }

    // Volume boost after the downmix (skip when exactly 1.0).
    if (encoding_options.down_mix_audio_boost - 1.0).abs() > f64::EPSILON {
        use std::fmt::Write;
        let _ = write!(
            volume_buf,
            "volume={}",
            encoding_options.down_mix_audio_boost
        );
        filters.push(&volume_buf);
    }

    if filters.is_empty() {
        return None;
    }
    Some(filters.join(","))
}

/// Whether an external subtitle must be muxed as a second FFmpeg input. Port of
/// `NeedsExternalSubtitleMuxing`: an embedded external track, or a burned-in
/// graphical one (a burned-in text file is read by the `subtitles` filter).
#[must_use]
pub fn needs_external_subtitle_muxing(state: &EncodingJobInfo) -> bool {
    state.subtitle_stream.as_ref().is_some_and(|sub| {
        sub.is_external
            && (state.subtitle_delivery_method == SubtitleDeliveryMethod::Embed
                || (should_encode_subtitle(state) && !sub.is_text_subtitle_stream()))
    })
}

/// The first ffmpeg with the `-isync` input option, which offsets an input's
/// timestamps onto another input's clock. Introduced in FFmpeg 5.1.
const MIN_FFMPEG_INPUT_SYNC: FfmpegVersion = FfmpegVersion::new(5, 1);

/// Whether a job that copies timestamps counts them from the media file's start
/// (`-start_at_zero`) rather than keep the file's absolute ones.
///
/// Port of `GetProgressiveVideoArguments`: always for a copied video, and for a
/// re-encoded one unless its subtitle is an external graphical one, whatever
/// its delivery. `-start_at_zero` moves each input back by its own start time,
/// and a bitmap file's is its first cue.
///
/// Divergence: a copied video that embeds such a file keeps absolute timestamps
/// too on an ffmpeg without `-isync` (before 5.1), where the subtitle would
/// come early by its first cue's time, as upstream's does on every version
/// (9.0.2, cues at 3.5, 10.5 and 20.5 s came out at 0, 7 and 17 s).
#[must_use]
pub fn starts_at_zero(state: &EncodingJobInfo, ffmpeg_version: Option<FfmpegVersion>) -> bool {
    let bitmap_file = state
        .subtitle_stream
        .as_ref()
        .is_some_and(|sub| sub.is_external && !sub.is_text_subtitle_stream());
    !bitmap_file
        || (EncodingJobInfo::is_copy_codec(state.output_video_codec.as_deref())
            && (ffmpeg_version.is_some_and(|version| version >= MIN_FFMPEG_INPUT_SYNC)
                || !needs_external_subtitle_muxing(state)))
}

/// The inputs that follow the media file on the command line, as argv tokens:
/// the external subtitle [`needs_external_subtitle_muxing`] names (input 1),
/// then an external audio track (input 1, or 2 after a subtitle). Port of the
/// tail of `GetInputArgument`, which [`EncodingHelper::map_args`] and the
/// overlay pads count on.
///
/// `fast_seek` is the media file's own `-ss` value, if it seeks: the inputs
/// are seeked alike, so the tracks stay in step with the video, except the
/// bitmap sidecars the divergences below read from their start. A subtitle
/// input reads with the media file's `-analyzeduration` and `-probesize`
/// (`input_analysis`: the configured `FFmpeg:analyzeduration` and
/// `FFmpeg:probesize`), and a burned-in graphical one with its canvas size. A
/// VobSub `.sub` is read through its `.idx` when one lies beside it, since the
/// `.idx` names the `.sub` and carries the palette and timing.
///
/// Divergence: each external input is also synced to the media file's clock
/// (`-isync 0`, from ffmpeg 5.1, `ffmpeg_version`). Without `-copyts` ffmpeg
/// starts every input's timeline at that input's own first packet, and a
/// bitmap subtitle file's first packet is its first cue, so a `.sup` whose
/// first subtitle is at 60 s would show it at once. Upstream's HLS copies
/// timestamps, which keeps the files on one clock; Ferrofin restarts ffmpeg
/// per segment without `-copyts`, so it syncs the inputs instead (which also
/// times an embedded sidecar right, where upstream's progressive command,
/// without `-copyts`, shifts it).
///
/// Second divergence (gl-1200): a bitmap sidecar (`.sup`, VobSub), embedded or
/// burned in, is not seeked but read from its start, on every ffmpeg. Its
/// start time is its first cue. Seeked with the media file's `-ss`, ffmpeg
/// adds that start time to the target without `-copyts`, and the `.sup`
/// demuxer's seek lands inside a display set; seeked to the media file's seek
/// point with no start time added (`-ss` with `-seek_timestamp`), a seek
/// before the first cue fails and loses that display set (gl-929). Seeked
/// like the media file and synced, an embed from 1, 3 or 9 s kept only the
/// end segment of the first display set after the start, so that subtitle
/// never showed (ffmpeg 5.1.9, 6.1.1, 8.1.3-Jellyfin and 9.0.2, a `.sup` with
/// cues at 3.5-8 s and 10.5-14 s), and a burned-in one was decoded but never
/// drawn (9.0.1). Read from its start, a burned-in sidecar's overlay draws
/// each bitmap at its own time, the one on screen at the seek point too, and
/// drops those already over. Embedded, the display sets before the start, the
/// one on screen included (gl-1215), are cut on the output side
/// ([`embedded_sidecar_trim_arguments`](super::bitstream::embedded_sidecar_trim_arguments)).
/// Reading a large sidecar from its start does not overflow ffmpeg's muxing
/// queue: a 61 MB `.sup` embedded and burned in from 590 s completed on those
/// four builds, the first box after the start whole. The measurements used
/// `.sup` files; a VobSub, whose start time is its first cue too, takes the
/// same form.
///
/// Third divergence (gl-929): an ffmpeg older than 5.1 has no `-isync`, and
/// one whose version cannot be read counts as the oldest supported, as for
/// every version gate (a git build's `ffmpeg version N-…` is read from its
/// libraries instead).
/// Upstream's unsynced form, which Ferrofin kept there until then, moved a
/// bitmap sidecar earlier by its first cue's time and seeked it that much too
/// far: embedded, its cues came 3.5 s early; burned into a segment seeked to
/// 9 s, the box was never drawn (a `.sup` with cues at 3.5-8 s and 10.5-14 s).
/// A bitmap sidecar there, read from its start, takes `-seek_timestamp 1`,
/// which keeps ffmpeg from offsetting its timeline by its start time, and is
/// moved back by the media file's seek (`-itsoffset -<ss>`). Measured on
/// ffmpeg 4.4.2 and 9.0.2 from 1, 3 and 9 s, embedded and burned in. A text
/// sidecar reports no start time and keeps upstream's seeked form, and so
/// does an external audio track.
///
/// The clock: where `-isync` exists, a bitmap sidecar follows the media file's
/// absolute timestamps, as upstream keeps it wherever it copies timestamps
/// (`-copyts` without `-start_at_zero` for an external graphical subtitle);
/// without it, the time since the media file's start. The two agree for a
/// movie whose timeline starts at 0 (Matroska, MP4) and differ by its start
/// time otherwise (an MPEG-TS). TODO(gl-1214): one clock on every ffmpeg,
/// the owner's choice. The absolute clock needs the media file's container
/// start time, which the server does not store, for
/// `-itsoffset -(<ss> + start)` before 5.1; the since-start clock means the
/// pre-5.1 form on every version.
///
/// A job that copies timestamps (`-copyts`) takes neither option beside a
/// bitmap sidecar on absolute timestamps ([`starts_at_zero`]): every file then
/// keeps its own, which is the same clock, and ffmpeg refuses to start with
/// `-isync` there ("requires that start_at_zero be set if copyts is set"). With
/// `-start_at_zero` the inputs are synced as without `-copyts` (a text sidecar,
/// an external audio track, and a bitmap one beside a copied video).
///
/// A seeked text sidecar can still bring a cue from before the seek. From
/// ffmpeg 5.1 the embed drops it on the output side
/// ([`embedded_sidecar_trim_arguments`](super::bitstream::embedded_sidecar_trim_arguments)).
/// Fourth divergence (gl-1199): before 5.1, where that trim cannot cut the
/// sidecar as upstream's `FilterEvents` would, an embed reads a copy the
/// server cut to the start instead
/// ([`EncodingJobInfo::trimmed_subtitle_path`]), neither seeked nor synced,
/// since its cues already start at the start. Beside copied timestamps they are
/// moved on to it (`-itsoffset <ss>`).
///
/// Fifth divergence (gl-1722): a sidecar whose path is a URL (`://`) is read
/// from the URL, the way upstream's `GetExternalSubtitleInputArgument` and the
/// media file's input write it. Upstream's muxing writes `-i file:"<path>"`
/// whatever the path, so ffmpeg looks for a local file named after the URL
/// and the stream fails: a Jellyfin bug, deliberately not ported.
#[must_use]
pub fn external_stream_input_arguments(
    state: &EncodingJobInfo,
    fast_seek: Option<&str>,
    ffmpeg_version: Option<FfmpegVersion>,
    input_analysis: &InputAnalysis,
) -> Vec<String> {
    let mut args = Vec::new();
    let can_sync = ffmpeg_version.is_some_and(|version| version >= MIN_FFMPEG_INPUT_SYNC);
    let copies_timestamps = state.copies_timestamps();
    // Every file on its own absolute timestamps: nothing to line up.
    let absolute = copies_timestamps && !starts_at_zero(state, ffmpeg_version);
    let seek = |args: &mut Vec<String>| {
        if let Some(time) = fast_seek {
            args.extend(["-ss".to_owned(), time.to_owned()]);
        }
    };
    let sync = |args: &mut Vec<String>| {
        if can_sync && !absolute {
            args.extend(["-isync".to_owned(), "0".to_owned()]);
        }
    };
    if let Some(sub) = state
        .subtitle_stream
        .as_ref()
        .filter(|_| needs_external_subtitle_muxing(state))
    {
        // The copy the server cut to the start is read in the sidecar's place.
        let trimmed = state.trimmed_subtitle_path.as_deref();
        // An external stream always has a path. Were one missing, the input
        // still has to be there: the maps and pads number the inputs after
        // it, and ffmpeg then names the empty path in its error.
        let mut path = trimmed.map_or_else(
            || sub.path.clone().unwrap_or_default(),
            |copy| copy.to_string_lossy().into_owned(),
        );
        let as_path = std::path::Path::new(&path);
        if trimmed.is_none()
            && as_path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("sub"))
        {
            let idx = as_path.with_extension("idx");
            if idx.is_file() {
                path = idx.to_string_lossy().into_owned();
            }
        }
        args.extend(input_analysis.input_args(state.media_source.analyze_duration_ms));
        let bitmap = !sub.is_text_subtitle_stream();
        let burned_in = should_encode_subtitle(state) && bitmap;
        // A bitmap sidecar is read from its start, embedded or burned in, on
        // every ffmpeg, and the copy cut to the start is already on the
        // output's clock (see the divergences).
        if !bitmap && trimmed.is_none() {
            seek(&mut args);
        }
        if burned_in {
            args.extend(
                super::hw::input_args::graphical_sub_canvas_size(Some(sub), true)
                    .split_whitespace()
                    .map(str::to_owned),
            );
        }
        if bitmap && !can_sync && !absolute {
            // Its own timestamps, moved back by the media file's seek.
            args.extend(["-seek_timestamp".to_owned(), "1".to_owned()]);
            if let Some(time) = fast_seek {
                args.extend(["-itsoffset".to_owned(), format!("-{time}")]);
            }
        } else if trimmed.is_none() {
            sync(&mut args);
        } else if let Some(time) = fast_seek.filter(|_| copies_timestamps) {
            args.extend(["-itsoffset".to_owned(), time.to_owned()]);
        }
        // Written as the media file's input is: a URL bare, a file `file:`.
        let input = crate::encoder::get_input_argument("file", &path, MediaProtocol::File);
        args.push("-i".to_owned());
        // `quote` always balances; the fallback is one token, which cannot add an option.
        args.extend(crate::encoder::split_args(&input).unwrap_or_else(|_| vec![input]));
    }
    if let Some(audio) = state
        .audio_stream
        .as_ref()
        .filter(|audio| audio.is_external)
    {
        seek(&mut args);
        sync(&mut args);
        args.extend(["-i".to_owned(), audio.path.clone().unwrap_or_default()]);
    }
    args
}

/// The score (ascending-quality index) of a profile for a codec. Port of
/// `GetVideoProfileScore`; `-1` for an unknown profile.
fn video_profile_score(codec: &str, profile: &str) -> i32 {
    let table: &[&str] = if codec.eq_ignore_ascii_case("h264") {
        &VIDEO_PROFILES_H264
    } else if codec.eq_ignore_ascii_case("hevc") || codec.eq_ignore_ascii_case("h265") {
        &VIDEO_PROFILES_H265
    } else if codec.eq_ignore_ascii_case("av1") {
        &VIDEO_PROFILES_AV1
    } else {
        &[]
    };

    table
        .iter()
        .position(|p| p.eq_ignore_ascii_case(profile))
        .map_or(-1, |i| i32::try_from(i).unwrap_or(-1))
}

/// The profile/range/rotation portion of the copy decision.
///
/// Port of the profile-score, range-type, and rotation blocks of
/// `CanStreamCopyVideo`; split out so `can_stream_copy_video` stays readable.
/// Returns `false` if any of the three would force a re-encode.
fn profile_range_rotation_copy_ok<C: EncoderCapabilities>(
    caps: &C,
    state: &EncodingJobInfo,
    video_stream: &MediaStream,
    codec: &str,
) -> bool {
    let requested_profiles = state.requested_profiles(codec);
    if let Some(requested_profile) = requested_profiles.first()
        && let Some(stream_profile) = video_stream.profile.as_deref()
    {
        let stripped: String = stream_profile.chars().filter(|c| *c != ' ').collect();
        if !requested_profiles
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&stripped))
        {
            let current_score = video_profile_score(codec, stream_profile);
            let requested_score = video_profile_score(codec, requested_profile);
            if current_score == -1 || current_score > requested_score {
                return false;
            }
        }
    }

    let requested_range_types = state.requested_range_types(codec);
    if !requested_range_types.is_empty()
        && !range_type_copy_ok(caps, state, video_stream, &requested_range_types)
    {
        return false;
    }

    let requested_rotations = state.requested_rotations(codec);
    if !requested_rotations.is_empty() {
        let rotation = video_stream.rotation.unwrap_or(0);
        if rotation != 0
            && !requested_rotations
                .iter()
                .any(|r| r == &rotation.to_string())
        {
            return false;
        }
    }

    true
}

/// The video-range portion of the copy decision.
///
/// Port of the range-type block of `CanStreamCopyVideo`, for a client that
/// declared range types (`requested`). A stream whose range type the client
/// lists copies. So does one the client plays as a fallback: a Dolby Vision
/// profile 8 stream on the HDR10, HLG or SDR base layer it lists
/// (`DOVIWithHDR10`, `DOVIWithHLG`, `DOVIWithSDR`), and HDR10+ as HDR10.
/// Otherwise static HDR is refused, and a stream with dynamic metadata copies
/// when this ffmpeg can strip what the client needs removed
/// (`CanEncoderRemoveDynamicHdrMetadata(ShouldRemoveDynamicHdrMetadata(state),
/// videoStream)`).
///
/// Divergence (owner decision 2026-10-31, gl-737): a Dolby Vision stream with a
/// base layer, copied to a client that listed neither `DOVI` nor the stream's
/// own range type, has its RPU stripped where upstream copies it through
/// ([`bitstream::strips_dovi_for_a_client_without_dovi`]): a Dolby Vision
/// profile 8.1 AV1 title copied to jellyfin-web with its RPU did not render.
/// Such a copy is refused, and the video transcoded, when this ffmpeg cannot
/// strip the RPU from the stream's codec or
/// the job's output takes no bitstream filter
/// ([`bitstream::video_bit_stream_filters_apply`]).
fn range_type_copy_ok<C: EncoderCapabilities>(
    caps: &C,
    state: &EncodingJobInfo,
    video_stream: &MediaStream,
    requested: &[String],
) -> bool {
    let range = video_stream.video_range_type();
    if range == VideoRangeType::Unknown {
        return false;
    }

    let has = |name: &str| requested.iter().any(|r| r.eq_ignore_ascii_case(name));
    let request_hdr10 = has("HDR10");
    let request_hlg = has("HLG");
    let request_sdr = has("SDR");
    let request_dovi = has("DOVI");

    // If SDR is the only supported range, refuse any HDR stream.
    if requested.len() == 1 && request_sdr && range != VideoRangeType::Sdr {
        return false;
    }

    // DOVI without fallback needs a DOVI-capable client.
    if !request_dovi && range == VideoRangeType::Dovi {
        return false;
    }

    if has(&range.json_name()) {
        return true;
    }

    let fallback = (request_hdr10 && range == VideoRangeType::DoviWithHdr10)
        || (request_hlg && range == VideoRangeType::DoviWithHlg)
        || (request_sdr && range == VideoRangeType::DoviWithSdr)
        || (request_hdr10 && range == VideoRangeType::Hdr10Plus);
    if !fallback {
        // Static HDR the client did not list.
        if matches!(
            range,
            VideoRangeType::Hdr10Plus | VideoRangeType::Hdr10 | VideoRangeType::Hlg
        ) {
            return false;
        }
        // Refuse when a removal is required for compatibility and this
        // ffmpeg cannot perform it.
        if !bitstream::can_remove_dynamic_hdr_metadata(
            caps,
            bitstream::should_remove_dynamic_hdr_metadata(state),
            Some(video_stream),
        ) {
            return false;
        }
    }

    !bitstream::strips_dovi_for_a_client_without_dovi(state)
        || (bitstream::can_remove_dynamic_hdr_metadata(
            caps,
            bitstream::HdrMetadataRemoval::RemoveDovi,
            Some(video_stream),
        ) && bitstream::video_bit_stream_filters_apply(state))
}

/// The codec/parameter incompatibilities that prevent an audio copy. Port of
/// `GetAudioStreamCopyFailureReasons`.
fn audio_stream_copy_failure_reasons(
    state: &EncodingJobInfo,
    audio_stream: &MediaStream,
    supported_audio_codecs: &[String],
) -> TranscodeReasons {
    let request = &state.base_request;
    let mut reasons = TranscodeReasons::empty();

    let codec = audio_stream.codec.as_deref().unwrap_or_default();

    if let Some(max_bit_depth) = state.requested_audio_bit_depth(codec)
        && audio_stream.bit_depth.is_some_and(|b| b > max_bit_depth)
    {
        reasons |= TranscodeReasons::AUDIO_BIT_DEPTH_NOT_SUPPORTED;
    }

    // Source and target codecs must match.
    if codec.is_empty()
        || !supported_audio_codecs
            .iter()
            .any(|c| c.eq_ignore_ascii_case(codec))
    {
        reasons |= TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED;
    }

    // Channels must fall within the requested value.
    if let Some(channels) = state.requested_audio_channels(codec)
        && audio_stream.channels.is_none_or(|c| c <= 0 || c > channels)
    {
        reasons |= TranscodeReasons::AUDIO_CHANNELS_NOT_SUPPORTED;
    }

    // Sample rate must fall within the requested value.
    if let Some(sample_rate) = request.audio_sample_rate
        && audio_stream
            .sample_rate
            .is_none_or(|s| s <= 0 || s > sample_rate)
    {
        reasons |= TranscodeReasons::AUDIO_SAMPLE_RATE_NOT_SUPPORTED;
    }

    // Audio bitrate must fall within the requested value.
    if let Some(bit_rate) = request.audio_bit_rate
        && audio_stream.bit_rate.is_some_and(|b| b > bit_rate)
    {
        reasons |= TranscodeReasons::AUDIO_BITRATE_NOT_SUPPORTED;
    }

    reasons
}

/// Moves audio codecs that transcode badly for `audio_stream` to the end of the
/// client's preference list.
///
/// Port of `EncodingHelper.ShiftAudioCodecsIfNeeded`: DTS and TrueHD are not
/// HLS-playable from a 6+ channel source, and 2-channel AC-3/E-AC-3 almost
/// always fails playback. A missing stream counts as 6 channels.
pub fn shift_audio_codecs_if_needed(codecs: &mut [String], audio_stream: Option<&MediaStream>) {
    if codecs.len() < 2 {
        return;
    }
    let input_channels = audio_stream.map_or(6, |s| s.channels.unwrap_or(6));
    let shift: &[&str] = if input_channels >= 6 {
        &["dts", "truehd"]
    } else {
        &["ac3", "eac3"]
    };
    shift_codecs_to_end(codecs, |c| shift.iter().any(|s| c.eq_ignore_ascii_case(s)));
}

/// Whether `options` forbid encoding to the video `codec`: HEVC (`hevc`/`h265`)
/// unless `AllowHevcEncoding`, AV1 unless `AllowAv1Encoding`.
#[must_use]
pub fn is_video_encoding_disallowed(codec: &str, options: &EncodingOptions) -> bool {
    (!options.allow_hevc_encoding
        && (codec.eq_ignore_ascii_case("hevc") || codec.eq_ignore_ascii_case("h265")))
        || (!options.allow_av1_encoding && codec.eq_ignore_ascii_case("av1"))
}

/// Moves video codecs the server is not allowed to encode to the end of the
/// client's preference list.
///
/// Port of `EncodingHelper.ShiftVideoCodecsIfNeeded`; see
/// [`is_video_encoding_disallowed`].
pub fn shift_video_codecs_if_needed(codecs: &mut [String], options: &EncodingOptions) {
    if codecs.len() < 2 {
        return;
    }
    shift_codecs_to_end(codecs, |c| is_video_encoding_disallowed(c, options));
}

/// Rotates leading codecs matching `shifted` to the end, unless every codec does.
fn shift_codecs_to_end(codecs: &mut [String], shifted: impl Fn(&str) -> bool) {
    let shifted = |c: &String| shifted(c);
    if codecs.iter().all(shifted) {
        return;
    }
    let leading = codecs.iter().take_while(|c| shifted(c)).count();
    codecs.rotate_left(leading);
}

#[cfg(test)]
mod tests {
    //! Hand-derived expectations from the C# `EncodingHelper` software logic.
    //!
    //! There is **no upstream parity oracle** for this unit (the C# tests live
    //! in the out-of-scope `Jellyfin.Controller` test project), so these values
    //! were derived by hand from the ported source, not transliterated from an
    //! xUnit fixture. Each asserts a single, self-evident branch outcome.

    use rstest::rstest;

    use ferrofin_model::dto::MediaSourceInfo;
    use ferrofin_model::entities::MediaStreamType;

    use super::super::hw::capabilities::FfmpegCapabilities;
    use super::super::test_streams::{invalid_dovi, with_range};
    use super::super::transcode_state::{NoOptionalEncoders, TranscodeDisplayNames};
    use super::*;

    /// A test [`EncoderCapabilities`] with a fixed set of "available" encoders.
    struct FakeCapabilities {
        available: Vec<&'static str>,
    }

    impl EncoderCapabilities for FakeCapabilities {
        fn supports_encoder(&self, encoder: &str) -> bool {
            self.available.contains(&encoder)
        }
    }

    fn helper(available: Vec<&'static str>) -> EncodingHelper<FakeCapabilities> {
        // Pin the host processor count so number_of_threads is deterministic.
        EncodingHelper::with_processor_count(FakeCapabilities { available }, 8)
    }

    /// `video_bitrate_param` against capabilities that probed no VAAPI driver.
    fn bitrate_param(state: &EncodingJobInfo, video_codec: &str) -> String {
        let helper = helper(vec![]);
        helper.video_bitrate_param(helper.capabilities(), state, video_codec)
    }

    fn video_stream(codec: &str, index: i32) -> MediaStream {
        MediaStream {
            codec: Some(codec.to_owned()),
            index,
            stream_type: MediaStreamType::Video,
            ..MediaStream::default()
        }
    }

    fn audio_stream(codec: &str, index: i32) -> MediaStream {
        MediaStream {
            codec: Some(codec.to_owned()),
            index,
            stream_type: MediaStreamType::Audio,
            ..MediaStream::default()
        }
    }

    fn job(streams: &[MediaStream]) -> EncodingJobInfo {
        let source = MediaSourceInfo {
            media_streams: streams.to_vec(),
            ..MediaSourceInfo::default()
        };
        EncodingJobInfo {
            display: TranscodeDisplayNames::default(),
            base_request: BaseEncodingJobOptions::default(),
            video_stream: streams
                .iter()
                .find(|s| s.stream_type == MediaStreamType::Video)
                .cloned(),
            audio_stream: streams
                .iter()
                .find(|s| s.stream_type == MediaStreamType::Audio)
                .cloned(),
            subtitle_stream: None,
            media_source: source,
            output_video_codec: None,
            output_audio_codec: None,
            output_video_bitrate: None,
            output_audio_bitrate: None,
            output_audio_channels: None,
            output_container: None,
            output_file_path: "/tmp/out.mp4".to_owned(),
            input_container: None,
            is_input_video: true,
            subtitle_delivery_method: SubtitleDeliveryMethod::Encode,
            trimmed_subtitle_path: None,
            transcode_reasons: ferrofin_model::session::TranscodeReasons::empty(),
            run_time_ticks: Some(1),
            transcoding_type: ferrofin_traits::media_encoding::TranscodingJobType::Progressive,
            supported_video_codecs: Vec::new(),
            supported_audio_codecs: Vec::new(),
            supported_subtitle_codecs: Vec::new(),
            segment_length_secs: 0,
            wait_for_path: None,
            segment_container: None,
            play_session_id: None,
            device_id: None,
        }
    }

    // ----- is_copy_codec -----------------------------------------------------

    /// `GetAudioVbrModeParam`'s modes, at each threshold's edges, by the
    /// bitrate per channel. An encoder without one (libopus, the native aac
    /// encoder) has none, and is encoded at `-b:a`.
    #[rstest]
    #[case::fdk_lowest("libfdk_aac", 62_000, 2, Some("-vbr:a 1"))]
    #[case::fdk_32k("libfdk_aac", 64_000, 2, Some("-vbr:a 2"))]
    #[case::fdk_48k("libfdk_aac", 96_000, 2, Some("-vbr:a 3"))]
    #[case::fdk_64k("libfdk_aac", 128_000, 2, Some("-vbr:a 4"))]
    #[case::fdk_96k("libfdk_aac", 192_000, 2, Some("-vbr:a 5"))]
    #[case::lame_abr_low("libmp3lame", 96_000, 2, Some("-abr:a 1 -b:a 96000"))]
    #[case::lame_q6("libmp3lame", 98_000, 2, Some("-qscale:a 6"))]
    #[case::lame_q4("libmp3lame", 128_000, 2, Some("-qscale:a 4"))]
    #[case::lame_q2("libmp3lame", 176_000, 2, Some("-qscale:a 2"))]
    #[case::lame_q0("libmp3lame", 224_000, 2, Some("-qscale:a 0"))]
    #[case::lame_abr_high("libmp3lame", 245_000, 2, Some("-abr:a 1 -b:a 245000"))]
    #[case::lame_mono("libmp3lame", 64_000, 1, Some("-qscale:a 4"))]
    #[case::aac_at("aac_at", 128_000, 2, Some("-aac_at_mode:a 2 -b:a 128000"))]
    #[case::vorbis_q0("libvorbis", 78_000, 2, Some("-qscale:a 0"))]
    #[case::vorbis_q2("libvorbis", 80_000, 2, Some("-qscale:a 2"))]
    #[case::vorbis_q4("libvorbis", 112_000, 2, Some("-qscale:a 4"))]
    #[case::vorbis_q6("libvorbis", 160_000, 2, Some("-qscale:a 6"))]
    #[case::vorbis_q8("libvorbis", 224_000, 2, Some("-qscale:a 8"))]
    #[case::case_insensitive("LIBMP3LAME", 128_000, 2, Some("-qscale:a 4"))]
    #[case::zero_channels("libfdk_aac", 128_000, 0, Some("-vbr:a 5"))]
    #[case::opus("libopus", 128_000, 2, None)]
    #[case::native_aac("aac", 128_000, 2, None)]
    fn audio_vbr_mode_param_picks_the_encoders_mode(
        #[case] encoder: &str,
        #[case] bitrate: i32,
        #[case] channels: i32,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            audio_vbr_mode_param(encoder, bitrate, channels).as_deref(),
            expected
        );
    }

    #[test]
    fn is_copy_codec_matches_copy_case_insensitively() {
        assert!(EncodingJobInfo::is_copy_codec(Some("copy")));
        assert!(EncodingJobInfo::is_copy_codec(Some("COPY")));
        assert!(!EncodingJobInfo::is_copy_codec(Some("libx264")));
        assert!(!EncodingJobInfo::is_copy_codec(None));
    }

    // ----- video_encoder (software path) -------------------------------------

    // ----- audio_encoder -----------------------------------------------------

    #[test]
    fn audio_encoder_prefers_aac_at_when_available() {
        let mut state = job(&[audio_stream("aac", 0)]);
        state.output_audio_codec = Some("aac".to_owned());
        assert_eq!(helper(vec!["aac_at"]).audio_encoder(&state), "aac_at");
    }

    #[test]
    fn audio_encoder_prefers_libfdk_when_no_aac_at() {
        let mut state = job(&[audio_stream("aac", 0)]);
        state.output_audio_codec = Some("aac".to_owned());
        assert_eq!(
            helper(vec!["libfdk_aac"]).audio_encoder(&state),
            "libfdk_aac"
        );
    }

    #[test]
    fn audio_encoder_falls_back_to_native_aac() {
        let mut state = job(&[audio_stream("aac", 0)]);
        state.output_audio_codec = Some("aac".to_owned());
        assert_eq!(helper(vec![]).audio_encoder(&state), "aac");
    }

    #[test]
    fn audio_encoder_maps_named_codecs() {
        let cases = [
            ("mp3", "libmp3lame"),
            ("vorbis", "libvorbis"),
            ("opus", "libopus"),
            ("flac", "flac"),
            ("dts", "dca"),
            ("alac", "alac"),
        ];
        for (input, expected) in cases {
            let mut state = job(&[audio_stream(input, 0)]);
            state.output_audio_codec = Some(input.to_owned());
            assert_eq!(helper(vec![]).audio_encoder(&state), expected, "{input}");
        }
    }

    // ----- map_args ----------------------------------------------------------

    #[test]
    fn map_args_maps_video_and_audio() {
        let v = video_stream("h264", 0);
        let a = audio_stream("aac", 1);
        let mut state = job(&[v, a]);
        state.subtitle_delivery_method = SubtitleDeliveryMethod::Hls;
        assert_eq!(state.subtitle_stream, None);
        // No subtitle → " -map -0:s"; both streams at file indices 0 and 1.
        assert_eq!(state.map_args_for_test(), "-map 0:0 -map 0:1 -map -0:s");
    }

    #[test]
    fn a_burned_external_text_file_is_neither_an_input_nor_an_overlay() {
        // SAMI is text (`MediaStream.IsTextSubtitleStream`): the `subtitles`
        // filter reads the file, so it is no second input, no graphical burn
        // and no `[v]` map.
        let sami = MediaStream {
            codec: Some("sami".to_owned()),
            index: 2,
            stream_type: MediaStreamType::Subtitle,
            is_external: true,
            path: Some("/media/movie.smi".to_owned()),
            ..MediaStream::default()
        };
        let mut state = job(&[
            video_stream("h264", 0),
            audio_stream("aac", 1),
            sami.clone(),
        ]);
        state.subtitle_stream = Some(sami);
        state.subtitle_delivery_method = SubtitleDeliveryMethod::Encode;
        assert!(!burns_graphical_subtitle(&state));
        assert!(!needs_external_subtitle_muxing(&state));
        let args = state.map_args_for_test();
        assert!(!args.contains("[v]") && !args.contains("-map 1:"), "{args}");
    }

    #[test]
    fn map_args_no_streams_video_input_drops_subtitles() {
        let mut state = job(&[]);
        state.is_input_video = true;
        assert_eq!(state.map_args_for_test(), "-sn");
    }

    #[test]
    fn map_args_unknown_video_index_drops_subtitles() {
        let mut state = job(&[video_stream("h264", -1)]);
        // VideoStream present but index == -1 → "-sn".
        state.video_stream = Some(video_stream("h264", -1));
        assert_eq!(state.map_args_for_test(), "-sn");
    }

    // ----- bit_depth_compensated_bitrate ---------------------------------------

    #[test]
    fn bit_depth_compensation_at_low_source_bitrate() {
        let stream = MediaStream {
            bit_depth: Some(10),
            bit_rate: Some(3_000_000),
            ..MediaStream::default()
        };
        assert_eq!(
            bit_depth_compensated_bitrate(2_000_000, &stream, 8),
            3_000_000
        );
    }

    #[test]
    fn bit_depth_compensation_mid_source_bitrate() {
        let stream = MediaStream {
            bit_depth: Some(10),
            bit_rate: Some(6_000_000),
            ..MediaStream::default()
        };
        assert_eq!(
            bit_depth_compensated_bitrate(5_000_000, &stream, 8),
            6_000_000
        );
    }

    #[test]
    fn bit_depth_compensation_high_source_bitrate() {
        let stream = MediaStream {
            bit_depth: Some(10),
            bit_rate: Some(10_000_000),
            ..MediaStream::default()
        };
        assert_eq!(
            bit_depth_compensated_bitrate(8_000_000, &stream, 8),
            8_800_000
        );
    }

    #[test]
    fn bit_depth_compensation_very_high_source_bitrate() {
        let stream = MediaStream {
            bit_depth: Some(10),
            bit_rate: Some(20_000_000),
            ..MediaStream::default()
        };
        assert_eq!(
            bit_depth_compensated_bitrate(15_000_000, &stream, 8),
            15_750_000
        );
    }

    #[test]
    fn bit_depth_compensation_skipped_when_target_is_10() {
        let stream = MediaStream {
            bit_depth: Some(10),
            bit_rate: Some(3_000_000),
            ..MediaStream::default()
        };
        assert_eq!(
            bit_depth_compensated_bitrate(2_000_000, &stream, 10),
            2_000_000
        );
    }

    #[test]
    fn bit_depth_compensation_skipped_when_source_is_8bit() {
        let stream = MediaStream {
            bit_depth: Some(8),
            bit_rate: Some(3_000_000),
            ..MediaStream::default()
        };
        assert_eq!(
            bit_depth_compensated_bitrate(2_000_000, &stream, 8),
            2_000_000
        );
    }

    #[test]
    fn bit_depth_compensation_skipped_when_no_source_bitrate() {
        let stream = MediaStream {
            bit_depth: Some(10),
            bit_rate: None,
            ..MediaStream::default()
        };
        assert_eq!(
            bit_depth_compensated_bitrate(2_000_000, &stream, 8),
            2_000_000
        );
    }

    #[test]
    fn bit_depth_compensation_applies_when_bit_depth_unknown() {
        let stream = MediaStream {
            bit_depth: None,
            bit_rate: Some(3_000_000),
            ..MediaStream::default()
        };
        assert_eq!(
            bit_depth_compensated_bitrate(2_000_000, &stream, 8),
            3_000_000
        );
    }

    // ----- video_bitrate_param (software) ------------------------------------

    #[test]
    fn video_bitrate_param_libx264_uses_maxrate_bufsize() {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_bitrate = Some(3_000_000);
        assert_eq!(
            bitrate_param(&state, "libx264"),
            " -maxrate 3000000 -bufsize 6000000"
        );
    }

    #[test]
    fn video_bitrate_param_libsvtav1_uses_b_v() {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_bitrate = Some(2_000_000);
        assert_eq!(
            bitrate_param(&state, "libsvtav1"),
            " -b:v 2000000 -bufsize 4000000"
        );
    }

    #[test]
    fn video_bitrate_param_none_is_empty() {
        let state = job(&[video_stream("h264", 0)]);
        assert_eq!(bitrate_param(&state, "libx264"), "");
        assert_eq!(
            bitrate_param(&state, "h264_vaapi"),
            "",
            "no -rc_mode either"
        );
    }

    // ----- video_bitrate_param_value / scale_bitrate -------------------------

    #[test]
    fn scale_bitrate_low_bitrate_uses_min_factor_4() {
        // 400k, same codec → scale factor max(1, 4) = 4 → 1_600_000.
        assert_eq!(scale_bitrate(400_000, "h264", "h264"), 1_600_000);
    }

    #[test]
    fn scale_bitrate_hevc_to_h264_scales_up() {
        // input hevc (0.6), output h264 (1.0): 1.0/0.6 ≈ 1.667; at 5 Mbps no
        // low-bitrate floor applies → round(1.667 * 5_000_000) = 8_333_333.
        assert_eq!(scale_bitrate(5_000_000, "hevc", "h264"), 8_333_333);
    }

    #[test]
    fn scale_bitrate_caps_above_30mbps() {
        // >= 30 Mbps forces scale factor 1.
        assert_eq!(scale_bitrate(30_000_000, "hevc", "h264"), 30_000_000);
    }

    #[test]
    fn video_bitrate_param_value_caps_to_source_when_not_upscaling() {
        let request = BaseEncodingJobOptions {
            video_bit_rate: Some(10_000_000),
            ..BaseEncodingJobOptions::default()
        };
        let stream = MediaStream {
            codec: Some("h264".to_owned()),
            bit_rate: Some(4_000_000),
            width: Some(1920),
            height: Some(1080),
            stream_type: MediaStreamType::Video,
            ..MediaStream::default()
        };
        // min(source 4M, requested 10M) = 4M; same codec, > 3M → factor 1;
        // bit_depth is None → compensation factor 1.5 (source ≤ 4M);
        // 4M × 1.5 = 6M, capped to request 10M → 6_000_000.
        let value = helper(vec![]).video_bitrate_param_value(&request, Some(&stream), "h264");
        assert_eq!(value, 6_000_000);
    }

    // ----- audio_bitrate_param -----------------------------------------------

    #[test]
    fn audio_bitrate_param_stereo_aac() {
        let stream = MediaStream {
            channels: Some(2),
            stream_type: MediaStreamType::Audio,
            ..MediaStream::default()
        };
        // input 2, output 2 → min(2 * 128000, MAX) = 256000.
        assert_eq!(
            helper(vec![]).audio_bitrate_param(None, Some("aac"), Some(&stream), Some(2)),
            Some(256_000)
        );
    }

    #[test]
    fn audio_bitrate_param_surround_aac_caps_640k() {
        let stream = MediaStream {
            channels: Some(6),
            stream_type: MediaStreamType::Audio,
            ..MediaStream::default()
        };
        assert_eq!(
            helper(vec![]).audio_bitrate_param(None, Some("aac"), Some(&stream), Some(6)),
            Some(640_000)
        );
    }

    #[test]
    fn audio_bitrate_param_none_stream_is_none() {
        assert_eq!(
            helper(vec![]).audio_bitrate_param(Some(128_000), Some("aac"), None, Some(2)),
            None
        );
    }

    // ----- number_of_threads -------------------------------------------------

    #[test]
    fn number_of_threads_zero_when_unset() {
        let opts = default_encoding_options(0);
        assert_eq!(helper(vec![]).number_of_threads(None, &opts), 0);
    }

    #[test]
    fn number_of_threads_clamps_to_processor_count() {
        let opts = default_encoding_options(16);
        // processor_count is pinned to 8.
        assert_eq!(helper(vec![]).number_of_threads(None, &opts), 8);
    }

    #[test]
    fn number_of_threads_cpu_core_limit_overrides_options() {
        let opts = default_encoding_options(16);
        let mut state = job(&[video_stream("h264", 0)]);
        state.base_request.cpu_core_limit = Some(4);
        assert_eq!(helper(vec![]).number_of_threads(Some(&state), &opts), 4);
    }

    // ----- negative_map_args_by_filters --------------------------------------

    #[rstest]
    // Only a `-filter_complex` needs the cancel: its unlabeled output is added
    // to the muxer by ffmpeg itself, so the positively-mapped video would reach
    // the output a second time. Verified against real ffmpeg — omitting it
    // really does produce two video streams rather than an error, which is why
    // nothing catches it without looking at the output.
    #[case("-filter_complex", "-map -0:0 ")]
    // A `-vf` filters the mapped stream in place, so there is nothing to cancel.
    #[case("-vf", "")]
    #[case("", "")]
    fn negative_map_args_only_apply_to_a_filter_complex(
        #[case] filters: &str,
        #[case] expected: &str,
    ) {
        let state = job(&[video_stream("h264", 0)]);
        assert_eq!(negative_map_args_by_filters(&state, filters), expected);
    }

    #[test]
    fn negative_map_args_need_a_video_stream_to_cancel() {
        let state = job(&[]);
        assert_eq!(negative_map_args_by_filters(&state, "-filter_complex"), "");
    }

    // ----- video_bitrate_param (QSV) -----------------------------------------

    #[rstest]
    // `factor` keys on the output CODEC name. `-mbbrc 1` is not part of the
    // bitrate any more: v12.2 moved it into `GetEncoderParam` (see
    // `video_quality_param_gives_qsv_its_preset_and_mbbrc`).
    #[case(
        "h264_qsv",
        "h264",
        None,
        " -b:v 3000000 -maxrate 3000001 -rc_init_occupancy 6000000 -bufsize 12000000"
    )]
    // Below level 5.1 some weaker H.264 decoders need a strict CPB, so the
    // buffer optimisation is withheld — halving both derived sizes.
    #[case(
        "h264_qsv",
        "h264",
        Some("40"),
        " -b:v 3000000 -maxrate 3000001 -rc_init_occupancy 3000000 -bufsize 6000000"
    )]
    // The boundary is strict: 51 itself does NOT get the tighter factor.
    #[case(
        "h264_qsv",
        "h264",
        Some("51"),
        " -b:v 3000000 -maxrate 3000001 -rc_init_occupancy 6000000 -bufsize 12000000"
    )]
    // Parsed as a double, so the dotted spelling works too — and 4.0 < 51.
    #[case(
        "h264_qsv",
        "h264",
        Some("4.0"),
        " -b:v 3000000 -maxrate 3000001 -rc_init_occupancy 3000000 -bufsize 6000000"
    )]
    #[case(
        "hevc_qsv",
        "hevc",
        None,
        " -b:v 3000000 -maxrate 3000001 -rc_init_occupancy 6000000 -bufsize 12000000"
    )]
    #[case(
        "av1_qsv",
        "av1",
        None,
        " -b:v 3000000 -maxrate 3000001 -rc_init_occupancy 6000000 -bufsize 12000000"
    )]
    fn video_bitrate_param_qsv_targets_vbr_with_a_generous_buffer(
        #[case] encoder: &str,
        #[case] codec: &str,
        #[case] level: Option<&str>,
        #[case] expected: &str,
    ) {
        // `maxrate = bitrate + 1` is what puts QSV into VBR rather than CBR.
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some(codec.to_owned());
        state.output_video_bitrate = Some(3_000_000);
        state.base_request.level = level.map(str::to_owned);
        assert_eq!(
            bitrate_param(&state, encoder),
            expected,
            "{encoder}/{codec}/{level:?}"
        );
    }

    /// v12.4 `GetVideoBitrateParam`'s VAAPI arm: VBR, except CBR on the Intel
    /// i965 driver ("VBR in i965 driver may result in pixelated output"). An
    /// AMD device, an iHD one and an unprobed one all take VBR.
    #[rstest]
    #[case::ihd("h264_vaapi", (false, true, false), "VBR")]
    #[case::ihd_hevc("hevc_vaapi", (false, true, false), "VBR")]
    #[case::ihd_av1("av1_vaapi", (false, true, false), "VBR")]
    #[case::amd("hevc_vaapi", (true, false, false), "VBR")]
    #[case::unprobed("h264_vaapi", (false, false, false), "VBR")]
    #[case::i965("h264_vaapi", (false, false, true), "CBR")]
    #[case::i965_hevc("hevc_vaapi", (false, false, true), "CBR")]
    #[case::i965_av1("av1_vaapi", (false, false, true), "CBR")]
    fn video_bitrate_param_vaapi_sets_the_rate_control_mode(
        #[case] encoder: &str,
        #[case] (amd, intel_ihd, intel_i965): (bool, bool, bool),
        #[case] rc_mode: &str,
    ) {
        let caps = crate::encoding_helper::hw::FfmpegCapabilities::builder()
            .vaapi_driver(amd, intel_ihd, intel_i965)
            .build();
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_bitrate = Some(3_000_000);
        assert_eq!(
            EncodingHelper::with_processor_count(caps.clone(), 8)
                .video_bitrate_param(&caps, &state, encoder),
            format!(" -rc_mode {rc_mode} -b:v 3000000 -maxrate 3000000 -bufsize 6000000"),
        );
    }

    /// `GetVideoBitrateParam`'s VideoToolbox arm: the target bitrate with the
    /// quantiser bounds lifted, and no `-maxrate`/`-bufsize`, which upstream
    /// found can slow the encoder down or hang it at high values.
    #[rstest]
    #[case::h264("h264_videotoolbox")]
    #[case::hevc("hevc_videotoolbox")]
    fn video_bitrate_param_videotoolbox_sets_the_bitrate_and_no_buffer(#[case] encoder: &str) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_bitrate = Some(3_000_000);
        assert_eq!(
            bitrate_param(&state, encoder),
            " -b:v 3000000 -qmin -1 -qmax -1"
        );
    }

    #[test]
    fn the_h264_qsv_bitrate_floor_is_in_bits_not_kilobits() {
        // Upstream's comment says "Bit rate under 1000k is not allowed in
        // h264_qsv", but the clamp is `Math.Max(bitrate, 1000)` against a value
        // in BITS per second -- so it is a no-op for any real request and only
        // bites below 1000 bps. Ported as written, comment and all: correcting
        // the units here would diverge from every Jellyfin server.
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        state.output_video_bitrate = Some(500_000);
        assert!(bitrate_param(&state, "h264_qsv").contains(" -b:v 500000"));

        // Below 1000 bps it does fire...
        state.output_video_bitrate = Some(800);
        assert!(bitrate_param(&state, "h264_qsv").contains(" -b:v 1000"));
        // ...and only for h264_qsv.
        state.output_video_codec = Some("hevc".to_owned());
        assert!(bitrate_param(&state, "hevc_qsv").contains(" -b:v 800"));
    }

    /// A helper over the real capability probe, reporting `version` (`None`:
    /// unprobed) — what the composition root builds.
    fn probed_helper(
        version: Option<(i32, i32)>,
    ) -> EncodingHelper<crate::encoding_helper::hw::FfmpegCapabilities> {
        let mut caps = crate::encoding_helper::hw::FfmpegCapabilities::builder();
        if let Some((major, minor)) = version {
            caps = caps.ffmpeg_version(crate::encoder::FfmpegVersion::new(major, minor));
        }
        EncodingHelper::with_processor_count(caps.build(), 8)
    }

    /// v12.2 `GetVideoQualityParam` (:2409-2413): software AV1 through
    /// `libsvtav1` gets Jellyfin's rate-control and film-grain parameters on
    /// ffmpeg 5.1 or newer (`_minFFmpegSvtAv1Params`). An unknown version
    /// compares below it, as C#'s null `EncoderVersion` does.
    #[rstest]
    #[case::ffmpeg_7_1("libsvtav1", Some((7, 1)), true)]
    #[case::ffmpeg_5_1("libsvtav1", Some((5, 1)), true)]
    #[case::ffmpeg_5_0("libsvtav1", Some((5, 0)), false)]
    #[case::unknown_version("libsvtav1", None, false)]
    #[case::other_encoder("libx264", Some((7, 1)), false)]
    fn video_quality_param_tunes_libsvtav1_on_ffmpeg_5_1(
        #[case] encoder: &str,
        #[case] version: Option<(i32, i32)>,
        #[case] expected: bool,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("av1".to_owned());
        let opts = default_encoding_options(0);

        let param = probed_helper(version).video_quality_param(
            &state,
            encoder,
            &opts,
            EncoderPreset::veryfast,
        );

        assert_eq!(
            param.contains(
                " -svtav1-params:0 rc=1:tune=0:film-grain=0:enable-overlays=1:enable-tf=0"
            ),
            expected,
            "{param}"
        );
    }

    /// v12.2 `GetVideoQualityParam` (:2415-2421): from ffmpeg 6.0
    /// (`_minFFmpegVaapiH26xEncA53CcSei`) the VAAPI H.264/HEVC encoders get
    /// `-sei -a53_cc`, which clears the A/53 caption SEI that can overflow the
    /// driver ("Access unit too large"). AV1 VAAPI and an unknown version get
    /// nothing.
    #[rstest]
    #[case::h264_on_7_1("h264_vaapi", Some((7, 1)), true)]
    #[case::hevc_on_6_0("hevc_vaapi", Some((6, 0)), true)]
    #[case::h264_on_5_1("h264_vaapi", Some((5, 1)), false)]
    #[case::unknown_version("h264_vaapi", None, false)]
    #[case::av1("av1_vaapi", Some((7, 1)), false)]
    fn video_quality_param_clears_vaapi_caption_sei_on_ffmpeg_6(
        #[case] encoder: &str,
        #[case] version: Option<(i32, i32)>,
        #[case] expected: bool,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        let opts = default_encoding_options(0);

        let param = probed_helper(version).video_quality_param(
            &state,
            encoder,
            &opts,
            EncoderPreset::veryfast,
        );

        assert_eq!(param.contains(" -sei -a53_cc"), expected, "{param}");
    }

    // ----- video_quality_param (NVENC) ---------------------------------------

    // Transliterated from the C# `GetEncoderParam` nvenc switch (10.11.z
    // 1753-1770). NVENC's scale runs the opposite way to x264's names — p1 is
    // fastest, p7 is best quality — so this is not a rename of the x264 preset
    // but a different ladder, and the four presets upstream does not name all
    // collapse to p1.
    #[rstest]
    #[case(EncoderPreset::veryslow, " -preset p7")]
    #[case(EncoderPreset::slower, " -preset p6")]
    #[case(EncoderPreset::slow, " -preset p5")]
    #[case(EncoderPreset::medium, " -preset p4")]
    #[case(EncoderPreset::fast, " -preset p3")]
    #[case(EncoderPreset::faster, " -preset p2")]
    #[case(EncoderPreset::veryfast, " -preset p1")]
    #[case(EncoderPreset::superfast, " -preset p1")]
    #[case(EncoderPreset::ultrafast, " -preset p1")]
    #[case(EncoderPreset::placebo, " -preset p1")]
    fn video_quality_param_maps_the_nvenc_preset_ladder(
        #[case] preset: EncoderPreset,
        #[case] expected: &str,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        let mut opts = default_encoding_options(0);
        opts.encoder_preset = preset;
        for encoder in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"] {
            let param =
                helper(vec![]).video_quality_param(&state, encoder, &opts, EncoderPreset::veryfast);
            assert!(param.contains(expected), "{encoder}: {param}");
            // No `-crf`: that is a libx264/libx265 argument and NVENC rejects it.
            assert!(!param.contains("-crf"), "{encoder}: {param}");
        }
    }

    /// `GetEncoderParam`'s VideoToolbox arm: the four slowest presets favour
    /// quality (`-prio_speed 0`); every other one, `auto` included, speed.
    #[rstest]
    #[case(EncoderPreset::veryslow, "0")]
    #[case(EncoderPreset::slower, "0")]
    #[case(EncoderPreset::slow, "0")]
    #[case(EncoderPreset::medium, "0")]
    #[case(EncoderPreset::fast, "1")]
    #[case(EncoderPreset::faster, "1")]
    #[case(EncoderPreset::veryfast, "1")]
    #[case(EncoderPreset::superfast, "1")]
    #[case(EncoderPreset::ultrafast, "1")]
    #[case(EncoderPreset::placebo, "1")]
    #[case(EncoderPreset::auto, "1")]
    fn video_quality_param_maps_the_preset_to_videotoolbox_prio_speed(
        #[case] preset: EncoderPreset,
        #[case] prio_speed: &str,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        let mut opts = default_encoding_options(0);
        opts.encoder_preset = preset;
        for encoder in ["h264_videotoolbox", "hevc_videotoolbox"] {
            let param =
                helper(vec![]).video_quality_param(&state, encoder, &opts, EncoderPreset::veryfast);
            assert_eq!(
                argument_value(&param, "-prio_speed"),
                Some(prio_speed),
                "{encoder}: {param}"
            );
            // Neither libx264's preset and CRF nor any other encoder's knobs.
            assert!(
                !param.contains("-crf") && !param.contains("-preset"),
                "{encoder}: {param}"
            );
        }
    }

    /// v12.2 `GetEncoderParam` (PR 18261): HEVC and AV1 NVENC encodes get
    /// spatial adaptive quantisation after the preset. H.264 is left out
    /// because Maxwell 1 does not support it.
    #[rstest]
    #[case::h264("h264_nvenc", false)]
    #[case::hevc("hevc_nvenc", true)]
    #[case::av1("av1_nvenc", true)]
    fn video_quality_param_gives_hevc_and_av1_nvenc_spatial_aq(
        #[case] encoder: &str,
        #[case] spatial_aq: bool,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("hevc".to_owned());
        let opts = default_encoding_options(0);

        let param =
            helper(vec![]).video_quality_param(&state, encoder, &opts, EncoderPreset::veryfast);

        assert_eq!(
            param.contains(" -preset p1 -spatial-aq 1 -aq-strength 15"),
            spatial_aq,
            "{param}"
        );
    }

    /// v12.2 `GetEncoderParam`'s QSV arm: `-preset` with the configured preset
    /// when it is one of veryslow…veryfast and `veryfast` otherwise (`auto`
    /// and the three fastest included), then `-mbbrc 1` for H.264/HEVC, moved
    /// here from `GetVideoBitrateParam` by PR 18261.
    #[rstest]
    #[case::auto_h264("h264_qsv", EncoderPreset::auto, " -preset veryfast -mbbrc 1 -b:v")]
    #[case::slow_hevc("hevc_qsv", EncoderPreset::slow, " -preset slow -mbbrc 1 -b:v")]
    #[case::ultrafast_h264(
        "h264_qsv",
        EncoderPreset::ultrafast,
        " -preset veryfast -mbbrc 1 -b:v"
    )]
    #[case::placebo_hevc("hevc_qsv", EncoderPreset::placebo, " -preset veryfast -mbbrc 1 -b:v")]
    #[case::medium_av1("av1_qsv", EncoderPreset::medium, " -preset medium -b:v")]
    fn video_quality_param_gives_qsv_its_preset_and_mbbrc(
        #[case] encoder: &str,
        #[case] preset: EncoderPreset,
        #[case] expected: &str,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        state.output_video_bitrate = Some(3_000_000);
        let mut opts = default_encoding_options(0);
        opts.encoder_preset = preset;

        let param =
            helper(vec![]).video_quality_param(&state, encoder, &opts, EncoderPreset::veryfast);

        assert!(param.contains(expected), "{param}");
        assert_eq!(
            param.matches("-mbbrc").count(),
            usize::from(encoder != "av1_qsv"),
            "{param}"
        );
    }

    /// v12.2 `GetEncoderParam`'s VAAPI arm: an explicit preset becomes
    /// `-compression_level 1..7` on an Intel iHD device only ("-compression_level
    /// is not reliable on AMD"); `auto` gets nothing.
    #[rstest]
    #[case::ihd_slow(true, EncoderPreset::slow, Some(" -compression_level 3"))]
    #[case::ihd_veryslow(true, EncoderPreset::veryslow, Some(" -compression_level 1"))]
    #[case::ihd_ultrafast(true, EncoderPreset::ultrafast, Some(" -compression_level 7"))]
    #[case::ihd_auto(true, EncoderPreset::auto, None)]
    #[case::amd_slow(false, EncoderPreset::slow, None)]
    fn video_quality_param_maps_the_preset_to_compression_level_on_intel_vaapi(
        #[case] intel_ihd: bool,
        #[case] preset: EncoderPreset,
        #[case] expected: Option<&str>,
    ) {
        let caps = crate::encoding_helper::hw::FfmpegCapabilities::builder()
            .vaapi_driver(!intel_ihd, intel_ihd, false)
            .build();
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        let mut opts = default_encoding_options(0);
        opts.encoder_preset = preset;

        for encoder in ["h264_vaapi", "hevc_vaapi", "av1_vaapi"] {
            let param = EncodingHelper::with_processor_count(caps.clone(), 8).video_quality_param(
                &state,
                encoder,
                &opts,
                EncoderPreset::veryfast,
            );
            match expected {
                Some(level) => assert!(param.contains(level), "{encoder}: {param}"),
                None => assert!(!param.contains("-compression_level"), "{encoder}: {param}"),
            }
        }
    }

    #[test]
    fn video_quality_param_nvenc_auto_reaches_the_native_auto_arm() {
        // The configuration property is non-nullable; auto is a real value
        // and reaches the p1 switch arm regardless of the caller's default.
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        let mut opts = default_encoding_options(0);
        opts.encoder_preset = EncoderPreset::auto;
        let param =
            helper(vec![]).video_quality_param(&state, "h264_nvenc", &opts, EncoderPreset::slow);
        assert!(param.contains(" -preset p1"), "{param}");
    }

    #[test]
    fn video_bitrate_param_nvenc_targets_the_bitrate_rather_than_capping_it() {
        // NVENC has no arm of its own in `GetVideoBitrateParam`, so it takes the
        // generic fallback — which sets `-b:v` as well as the cap, unlike the
        // libx264 shape.
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_bitrate = Some(3_000_000);
        assert_eq!(
            bitrate_param(&state, "h264_nvenc"),
            " -b:v 3000000 -maxrate 3000000 -bufsize 6000000"
        );
        // ...where libx264 only caps.
        assert_eq!(
            bitrate_param(&state, "libx264"),
            " -maxrate 3000000 -bufsize 6000000"
        );
    }

    #[rstest]
    // NVENC cannot adjust a level it cannot reach — it errors instead of
    // clamping — so upstream's arm is deliberately empty. Verified against
    // ffmpeg n9.0.1: `-c:v h264_nvenc -level 30` on 1080p aborts with
    // "InitializeEncoder failed: invalid param (8): Invalid Level."
    #[case("h264_nvenc")]
    #[case("hevc_nvenc")]
    #[case("av1_nvenc")]
    fn video_quality_param_never_gives_nvenc_a_level(#[case] encoder: &str) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        state.base_request.level = Some("41".to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, encoder, &opts, EncoderPreset::veryfast);
        assert!(!param.contains("-level"), "{encoder}: {param}");
        // libx264 in the same job does take one, so the level really is set.
        let param =
            helper(vec![]).video_quality_param(&state, "libx264", &opts, EncoderPreset::veryfast);
        assert!(param.contains(" -level 41"), "{param}");
    }

    /// v12.4 `GetVideoQualityParam`: the VAAPI encoders get a level only on
    /// the Intel iHD or i965 driver ("level option may cause corrupted frames
    /// on AMD VAAPI").
    #[rstest]
    #[case::intel_ihd(false, true, false, Some("41"))]
    #[case::intel_i965(false, false, true, Some("41"))]
    #[case::amd(true, false, false, None)]
    #[case::unprobed(false, false, false, None)]
    fn video_quality_param_gives_vaapi_a_level_on_intel_only(
        #[case] amd: bool,
        #[case] intel_ihd: bool,
        #[case] intel_i965: bool,
        #[case] expected: Option<&str>,
        #[values("h264_vaapi", "hevc_vaapi", "av1_vaapi")] encoder: &str,
    ) {
        let caps = crate::encoding_helper::hw::FfmpegCapabilities::builder()
            .vaapi_driver(amd, intel_ihd, intel_i965)
            .build();
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        state.base_request.level = Some("41".to_owned());
        let opts = default_encoding_options(0);
        let param = EncodingHelper::with_processor_count(caps, 8).video_quality_param(
            &state,
            encoder,
            &opts,
            EncoderPreset::veryfast,
        );
        assert_eq!(level_arg(&param), expected, "{encoder}: {param}");
    }

    #[rstest]
    // The h264 hardware encoders reject the "constrained" spellings the same
    // way libx264 does, so upstream collapses them for all of them. Left
    // through, `constrainedhigh` reaches ffmpeg verbatim and it refuses to
    // start: `Unable to parse "profile" option value "constrainedhigh"`.
    #[case("h264_nvenc", "constrainedhigh", " -profile:v:0 high")]
    #[case("h264_qsv", "constrainedhigh", " -profile:v:0 high")]
    #[case("h264_rkmpp", "constrainedhigh", " -profile:v:0 high")]
    #[case("h264_vaapi", "constrainedhigh", " -profile:v:0 high")]
    #[case("h264_nvenc", "constrainedbaseline", " -profile:v:0 baseline")]
    #[case("h264_qsv", "constrainedbaseline", " -profile:v:0 baseline")]
    #[case("libx264", "constrainedhigh", " -profile:v:0 high")]
    fn video_quality_param_collapses_the_constrained_h264_profiles(
        #[case] encoder: &str,
        #[case] requested: &str,
        #[case] expected: &str,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        state.base_request.profile = Some(requested.to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, encoder, &opts, EncoderPreset::veryfast);
        assert!(param.contains(expected), "{encoder}/{requested}: {param}");
    }

    /// `h264_vaapi` has no plain Baseline profile, so upstream asks it for the
    /// compatible Constrained Baseline instead, whichever of the two was
    /// requested.
    #[rstest]
    #[case("baseline")]
    #[case("constrainedbaseline")]
    fn video_quality_param_gives_h264_vaapi_constrained_baseline(#[case] requested: &str) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        state.base_request.profile = Some(requested.to_owned());
        let opts = default_encoding_options(0);
        let param = helper(vec![]).video_quality_param(
            &state,
            "h264_vaapi",
            &opts,
            EncoderPreset::veryfast,
        );
        assert_eq!(
            argument_value(&param, "-profile:v:0"),
            Some("constrained_baseline"),
            "{requested}: {param}"
        );
    }

    /// `h264_videotoolbox` takes the constrained profiles under ffmpeg's own
    /// names, so upstream renames them for it instead of collapsing them.
    #[rstest]
    #[case("constrainedbaseline", "constrained_baseline")]
    #[case("constrainedhigh", "constrained_high")]
    #[case("baseline", "baseline")]
    #[case("high", "high")]
    fn video_quality_param_names_the_constrained_h264_profiles_for_videotoolbox(
        #[case] requested: &str,
        #[case] expected: &str,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        state.base_request.profile = Some(requested.to_owned());
        let opts = default_encoding_options(0);
        let param = helper(vec![]).video_quality_param(
            &state,
            "h264_videotoolbox",
            &opts,
            EncoderPreset::veryfast,
        );
        assert_eq!(
            argument_value(&param, "-profile:v:0"),
            Some(expected),
            "{requested}: {param}"
        );
    }

    #[test]
    fn video_quality_param_gives_av1_nvenc_no_profile_at_all() {
        // `av1_nvenc` has no profile option, so naming one is an ffmpeg error
        // rather than something it ignores.
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("av1".to_owned());
        state.base_request.profile = Some("main".to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, "av1_nvenc", &opts, EncoderPreset::veryfast);
        assert!(!param.contains("-profile"), "{param}");
        // libsvtav1 in the same job does take one.
        let param =
            helper(vec![]).video_quality_param(&state, "libsvtav1", &opts, EncoderPreset::veryfast);
        assert!(param.contains(" -profile:v:0 main"), "{param}");
    }

    // ----- video_quality_param (software) ------------------------------------

    #[test]
    fn video_quality_param_libx264_preset_crf_and_x264opts() {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, "libx264", &opts, EncoderPreset::veryfast);
        assert!(param.contains(" -preset veryfast"), "{param}");
        // Default H264 CRF from default_encoding_options is out of [0,51] → 23.
        assert!(param.contains(" -crf 23"), "{param}");
        assert!(
            param.contains(" -x264opts:0 subme=0:me_range=16:rc_lookahead=10:me=hex:open_gop=0"),
            "{param}"
        );
    }

    #[rstest]
    // AV1 levels are packed two-bits-minor, so the number a client asks for is
    // NOT the number libsvtav1 takes. Verified against ffmpeg n9.0.1: a raw
    // `-level 15` aborts with "Invalid or undefined level specified: 1.5",
    // while the remapped `-level 53` encodes.
    //
    // Note the cap runs BEFORE the remap: `normalize_transcoding_level` clamps
    // AV1 to 15, so 53 is the highest level this path can ever emit and
    // upstream's illustrative "level 16 -> 60" is unreachable through it.
    #[case("15", "53")]
    #[case("16", "53")]
    #[case("99", "53")]
    #[case("12", "50")]
    #[case("9", "41")]
    #[case("0", "20")]
    // `NumberStyles.Any` accepts a zero fraction, so "5.0" IS the integer 5 and
    // remaps like one. Rust's plain `parse::<i32>` would have rejected it and
    // silently emitted no level at all.
    #[case("5.0", "31")]
    // Upstream's arm is shared: `av1_qsv` takes the same packed level.
    fn video_quality_param_remaps_the_av1_level_for_libsvtav1_and_av1_qsv(
        #[case] requested: &str,
        #[case] expected: &str,
        #[values("libsvtav1", "av1_qsv")] encoder: &str,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("av1".to_owned());
        state.base_request.level = Some(requested.to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, encoder, &opts, EncoderPreset::veryfast);
        assert_eq!(level_arg(&param), Some(expected), "{encoder}: {param}");
    }

    #[rstest]
    // Jellyfin's `GetVideoQualityParam` divides the (already clamped) HEVC
    // level by 3 for hevc_qsv, which takes the MFX level: `general_level_idc`
    // 150 is MFX 50. Emitting 150 (or 120) fails the encoder at open on an
    // Intel iGPU with "some encoding parameters are not supported by the QSV
    // runtime" (exit 218), reported against ffmpeg 8.1.3-Jellyfin on iHD.
    #[case("30", "10")]
    #[case("63", "21")]
    #[case("93", "31")]
    #[case("120", "40")]
    #[case("123", "41")]
    #[case("150", "50")]
    #[case("153", "50")]
    // Upstream divides the double with no rounding and no range check, so a
    // value that is not an HEVC level reaches ffmpeg as the bare quotient.
    #[case("51", "17")]
    #[case("100", "33.333333333333336")]
    fn video_quality_param_remaps_the_hevc_level_for_hevc_qsv(
        #[case] requested: &str,
        #[case] expected: &str,
    ) {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("hevc".to_owned());
        state.base_request.level = Some(requested.to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, "hevc_qsv", &opts, EncoderPreset::veryfast);
        assert_eq!(level_arg(&param), Some(expected), "{param}");
    }

    /// The value of `param`'s `-level`, asserting there is at most one: an
    /// encoder's own arm must not also fall through to the generic one.
    fn level_arg(param: &str) -> Option<&str> {
        argument_value(param, "-level")
    }

    /// The value after `flag` in `param`, asserting `flag` appears at most once.
    fn argument_value<'a>(param: &'a str, flag: &str) -> Option<&'a str> {
        let separator = format!(" {flag} ");
        let mut parts = param.split(separator.as_str());
        let value = parts.nth(1).and_then(|rest| rest.split_whitespace().next());
        assert!(parts.next().is_none(), "more than one {flag}: {param}");
        value
    }

    #[test]
    fn video_quality_param_omits_the_av1_level_it_cannot_parse() {
        // A level with a real fraction fails an integer parse in C# too, and
        // then neither side emits `-level`. This is the branch the six remap
        // cases do not reach.
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("av1".to_owned());
        state.base_request.level = Some("5.1".to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, "libsvtav1", &opts, EncoderPreset::veryfast);
        assert!(!param.contains(" -level "), "{param}");
    }

    /// `NormalizeTranscodingLevel` reads the requested level with
    /// `double.TryParse(…, CultureInfo.InvariantCulture, …)`: Rust's `inf` is
    /// no level there (null, so no `-level`), where it was clamped to 15.
    #[test]
    fn video_quality_param_omits_a_level_double_parse_refuses() {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("av1".to_owned());
        state.base_request.level = Some("inf".to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, "libsvtav1", &opts, EncoderPreset::veryfast);
        assert!(!param.contains(" -level "), "{param}");
    }

    #[test]
    fn video_quality_param_passes_the_level_through_for_libx264() {
        // libx264 takes H.264's level as written (only the AV1 encoders and
        // hevc_qsv remap theirs); libx265 takes its level through
        // `-x265-params` instead.
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        state.base_request.level = Some("41".to_owned());
        let opts = default_encoding_options(0);
        let param =
            helper(vec![]).video_quality_param(&state, "libx264", &opts, EncoderPreset::veryfast);
        assert!(param.contains(" -level 41"), "{param}");
        // `double.TryParse` reads `41\0` as 41; the NUL never reaches ffmpeg.
        state.base_request.level = Some("41\0".to_owned());
        let param =
            helper(vec![]).video_quality_param(&state, "libx264", &opts, EncoderPreset::veryfast);
        assert!(
            param.contains(" -level 41") && !param.contains('\0'),
            "{param:?}"
        );

        let mut state = job(&[video_stream("hevc", 0)]);
        state.output_video_codec = Some("hevc".to_owned());
        state.base_request.level = Some("120".to_owned());
        let param =
            helper(vec![]).video_quality_param(&state, "libx265", &opts, EncoderPreset::veryfast);
        assert!(!param.contains(" -level "), "{param}");
    }

    #[test]
    fn video_quality_param_libx264_auto_reaches_the_native_auto_arm() {
        let mut state = job(&[video_stream("h264", 0)]);
        state.output_video_codec = Some("h264".to_owned());
        let mut opts = default_encoding_options(0);
        opts.encoder_preset = EncoderPreset::auto;
        let param =
            helper(vec![]).video_quality_param(&state, "libx264", &opts, EncoderPreset::medium);
        assert!(param.contains(" -preset veryfast"), "{param}");
    }

    #[test]
    fn configured_auto_uses_each_native_encoder_arm_independent_of_default() {
        let mut state = job(&[video_stream("h264", 0)]);
        let options = EncodingOptions::default();
        for default in [
            EncoderPreset::medium,
            EncoderPreset::veryfast,
            EncoderPreset::superfast,
        ] {
            for (encoder, expected) in [
                ("libx264", "veryfast"),
                ("libx265", "veryfast"),
                ("libsvtav1", "10"),
                ("h264_nvenc", "p1"),
                ("hevc_nvenc", "p1"),
                ("av1_nvenc", "p1"),
            ] {
                state.output_video_codec = Some(
                    if encoder.contains("265") || encoder.contains("hevc") {
                        "hevc"
                    } else if encoder.contains("av1") {
                        "av1"
                    } else {
                        "h264"
                    }
                    .into(),
                );
                let quality =
                    helper(vec![]).video_quality_param(&state, encoder, &options, default);
                assert!(
                    quality.contains(&format!(" -preset {expected}")),
                    "{encoder} default={default:?}: {quality}"
                );
            }
        }
    }

    #[test]
    fn software_crf_bounds_match_native_codec_specific_defaults() {
        for crf in [-1, 0, 51, 52] {
            let options = EncodingOptions {
                h264_crf: crf,
                h265_crf: crf,
                ..EncodingOptions::default()
            };
            for (encoder, codec, fallback) in [("libx264", "h264", 23), ("libx265", "hevc", 28)] {
                let mut state = job(&[video_stream(codec, 0)]);
                state.output_video_codec = Some(codec.into());
                let quality = helper(vec![]).video_quality_param(
                    &state,
                    encoder,
                    &options,
                    EncoderPreset::superfast,
                );
                let expected = if (0..=51).contains(&crf) {
                    crf
                } else {
                    fallback
                };
                assert!(
                    quality.contains(&format!(" -crf {expected}")),
                    "{encoder} CRF={crf}: {quality}"
                );
            }
        }
    }

    // ----- can_stream_copy_video ---------------------------------------------

    #[test]
    fn can_stream_copy_video_true_for_matching_codec() {
        let stream = video_stream("h264", 0);
        let mut state = job(std::slice::from_ref(&stream));
        state.subtitle_delivery_method = SubtitleDeliveryMethod::Hls;
        state.supported_video_codecs = vec!["h264".to_owned()];
        assert!(helper(vec![]).can_stream_copy_video(&state, &stream));
    }

    #[test]
    fn can_stream_copy_video_false_when_copy_disallowed() {
        let stream = video_stream("h264", 0);
        let mut state = job(std::slice::from_ref(&stream));
        state.base_request.allow_video_stream_copy = false;
        assert!(!helper(vec![]).can_stream_copy_video(&state, &stream));
    }

    #[test]
    fn can_stream_copy_video_false_when_codec_unsupported() {
        let stream = video_stream("h264", 0);
        let mut state = job(std::slice::from_ref(&stream));
        state.subtitle_delivery_method = SubtitleDeliveryMethod::Hls;
        state.supported_video_codecs = vec!["hevc".to_owned()];
        assert!(!helper(vec![]).can_stream_copy_video(&state, &stream));
    }

    #[test]
    fn can_stream_copy_video_false_when_exceeds_max_width() {
        let stream = MediaStream {
            codec: Some("h264".to_owned()),
            width: Some(3840),
            index: 0,
            stream_type: MediaStreamType::Video,
            ..MediaStream::default()
        };
        let mut state = job(std::slice::from_ref(&stream));
        state.subtitle_delivery_method = SubtitleDeliveryMethod::Hls;
        state.supported_video_codecs = vec!["h264".to_owned()];
        state.base_request.max_width = Some(1920);
        assert!(!helper(vec![]).can_stream_copy_video(&state, &stream));
    }

    // ----- the range block of CanStreamCopyVideo ------------------------------

    /// A helper whose ffmpeg answers every bitstream-filter option
    /// `supports_removal`: upstream's `EncodingHelperDoviTests.CreateHelper`,
    /// which mocks `SupportsBitStreamFilterWithOption` that way.
    fn removal_helper(supports_removal: bool) -> EncodingHelper<FfmpegCapabilities> {
        let caps = FfmpegCapabilities::builder()
            .all_bsf_options(supports_removal)
            .build();
        EncodingHelper::with_processor_count(caps, 8)
    }

    /// An HLS stream copy of `stream` for a client declaring `ranges`:
    /// upstream's `EncodingHelperDoviTests.CreateState` job.
    fn copy_job(stream: &MediaStream, ranges: Option<&str>) -> EncodingJobInfo {
        let mut state = job(std::slice::from_ref(stream));
        state.transcoding_type = TranscodingJobType::Hls;
        state.output_video_codec = Some("copy".to_owned());
        state.media_source.container = Some("mkv".to_owned());
        state.base_request.video_range_type = ranges.map(str::to_owned);
        state
    }

    /// `(with removal support, without it)`: whether `stream` copies for a
    /// client declaring `ranges`, once with an ffmpeg that can strip dynamic
    /// HDR metadata and once with one that cannot.
    fn copies(stream: &MediaStream, ranges: Option<&str>) -> (bool, bool) {
        let state = copy_job(stream, ranges);
        (
            removal_helper(true).can_stream_copy_video(&state, stream),
            removal_helper(false).can_stream_copy_video(&state, stream),
        )
    }

    /// Port of `EncodingHelperDoviTests.CanStreamCopyVideo_InvalidDovi_RequiresRemovalSupportOnlyForDoviClients`
    /// (v12.4), with one row changed by a divergence. Upstream copies an
    /// invalid Dolby Vision stream to an `HDR10` client with its RPU, so it
    /// copies there without removal support (`true`). Ferrofin strips the RPU
    /// for every client that did not list `DOVI` (owner decision 2026-10-31,
    /// gl-737), so without removal support that copy is refused.
    #[rstest]
    #[case(None, true)]
    #[case(Some("HDR10"), false)]
    #[case(Some("DOVI"), false)]
    #[case(Some("SDR,DOVI"), false)]
    fn an_invalid_dovi_copy_needs_removal_support_once_the_client_declares_ranges(
        #[case] requested: Option<&str>,
        #[case] copy_without_removal_support: bool,
    ) {
        for codec in ["hevc", "av1"] {
            for transfer in ["bt709", "smpte2084"] {
                let stream = invalid_dovi(codec, Some(transfer));
                assert_eq!(
                    copies(&stream, requested),
                    (true, copy_without_removal_support),
                    "{codec}/{transfer}/{requested:?}"
                );
            }
        }
    }

    /// The range block for every range type a fallback or the removal check
    /// reaches, as `(with removal support, without it)`. Upstream's answers,
    /// except where a client that did not list `DOVI` would get a Dolby Vision
    /// stream with its RPU: Ferrofin strips it there (owner decision
    /// 2026-10-31, gl-737), so the copy needs an ffmpeg that can.
    #[rstest]
    // The three base-layer fallbacks. Upstream: `(true, true)`, no removal.
    #[case::p8_1_to_hdr10("hevc", VideoRangeType::DoviWithHdr10, "SDR,HDR10,HLG", (true, false))]
    #[case::p8_1_av1_to_hdr10("av1", VideoRangeType::DoviWithHdr10, "SDR,HDR10,HDR10Plus,HLG", (true, false))]
    #[case::p8_4_to_hlg("hevc", VideoRangeType::DoviWithHlg, "SDR,HLG", (true, false))]
    #[case::p8_2_to_sdr("hevc", VideoRangeType::DoviWithSdr, "SDR,HDR10", (true, false))]
    // A Dolby Vision player takes the RPU: nothing is removed, as upstream.
    #[case::p8_1_to_a_dovi_player("hevc", VideoRangeType::DoviWithHdr10, "SDR,HDR10,DOVI", (true, true))]
    #[case::p8_4_to_a_dovi_player("hevc", VideoRangeType::DoviWithHlg, "HLG,DOVI", (true, true))]
    // The stream's own range type listed: a direct copy.
    #[case::p8_1_listed("hevc", VideoRangeType::DoviWithHdr10, "SDR,HDR10,DOVIWithHDR10", (true, true))]
    #[case::p8_2_listed("hevc", VideoRangeType::DoviWithSdr, "SDR,DOVIWithSDR", (true, true))]
    // HDR10+ plays as HDR10, with no Dolby Vision to strip.
    #[case::hdr10_plus_to_hdr10("hevc", VideoRangeType::Hdr10Plus, "SDR,HDR10", (true, true))]
    // SDR the only range: no HDR stream copies, whatever its base layer.
    #[case::p8_2_to_sdr_only("hevc", VideoRangeType::DoviWithSdr, "SDR", (false, false))]
    // Profile 5 has no base layer to fall back to.
    #[case::p5_to_hdr10("hevc", VideoRangeType::Dovi, "SDR,HDR10", (false, false))]
    // Static HDR the client did not list.
    #[case::hdr10_to_hlg("hevc", VideoRangeType::Hdr10, "SDR,HLG", (false, false))]
    #[case::hlg_to_hdr10("hevc", VideoRangeType::Hlg, "SDR,HDR10", (false, false))]
    #[case::hdr10_plus_to_hlg("hevc", VideoRangeType::Hdr10Plus, "SDR,HLG", (false, false))]
    // The removal check. Upstream plans these removals itself.
    #[case::p7_to_hdr10("hevc", VideoRangeType::DoviWithEl, "SDR,HDR10", (true, false))]
    #[case::p7_hdr10_plus_to_hdr10("hevc", VideoRangeType::DoviWithElhdr10Plus, "SDR,HDR10", (true, false))]
    #[case::p8_1_hdr10_plus_to_a_dovi_player("hevc", VideoRangeType::DoviWithHdr10Plus, "SDR,HDR10,DOVI", (true, false))]
    #[case::p7_hdr10_plus_to_an_el_player("hevc", VideoRangeType::DoviWithElhdr10Plus, "HDR10,DOVIWithEL", (true, false))]
    // The removal check where upstream plans none and copies the RPU through.
    // Upstream: `(true, true)`.
    #[case::p8_1_hdr10_plus_to_hdr10("hevc", VideoRangeType::DoviWithHdr10Plus, "SDR,HDR10,HDR10Plus", (true, false))]
    #[case::p7_to_hlg("hevc", VideoRangeType::DoviWithEl, "SDR,HLG", (true, false))]
    #[case::p8_1_to_hlg("hevc", VideoRangeType::DoviWithHdr10, "SDR,HLG", (true, false))]
    #[case::invalid_to_an_el_client("hevc", VideoRangeType::DoviInvalid, "HDR10,DOVIWithEL", (true, false))]
    fn the_range_block_copies_a_fallback_and_strips_what_the_client_did_not_list(
        #[case] codec: &str,
        #[case] range_type: VideoRangeType,
        #[case] requested: &str,
        #[case] expected: (bool, bool),
    ) {
        let stream = with_range(
            MediaStream {
                codec: Some(codec.to_owned()),
                ..MediaStream::default()
            },
            range_type,
        );
        assert_eq!(
            copies(&stream, Some(requested)),
            expected,
            "{codec}/{range_type:?}/{requested}"
        );
    }

    /// The RPU strip for a client that did not list `DOVI` has to reach the
    /// command line, so the copy needs an output that takes a bitstream filter
    /// (upstream's gates on the copy's `-bsf:v`): every HLS job, a progressive
    /// one only into MPEG-TS, and only from a source not already in Annex B
    /// form. Elsewhere it transcodes. A Dolby Vision player is not affected:
    /// it copies there, as upstream.
    #[rstest]
    #[case::hls(TranscodingJobType::Hls, None, Some("4"), (true, true))]
    #[case::hls_unknown_nal_length(TranscodingJobType::Hls, None, None, (true, true))]
    #[case::progressive_ts(TranscodingJobType::Progressive, Some("ts"), Some("4"), (true, true))]
    #[case::progressive_mkv(TranscodingJobType::Progressive, Some("mkv"), Some("4"), (false, true))]
    #[case::progressive_mp4(TranscodingJobType::Progressive, Some("mp4"), Some("4"), (false, true))]
    #[case::annex_b(TranscodingJobType::Hls, None, Some("0"), (false, true))]
    fn a_stripped_copy_needs_an_output_the_strip_reaches(
        #[case] job_type: TranscodingJobType,
        #[case] container: Option<&str>,
        #[case] nal_length_size: Option<&str>,
        #[case] expected: (bool, bool),
    ) {
        let stream = MediaStream {
            nal_length_size: nal_length_size.map(str::to_owned),
            ..with_range(
                MediaStream {
                    codec: Some("hevc".to_owned()),
                    ..MediaStream::default()
                },
                VideoRangeType::DoviWithHdr10,
            )
        };
        let helper = removal_helper(true);
        let copies_for = |ranges: &str| {
            let mut state = copy_job(&stream, Some(ranges));
            state.transcoding_type = job_type;
            state.output_container = container.map(str::to_owned);
            helper.can_stream_copy_video(&state, &stream)
        };
        assert_eq!(
            (copies_for("SDR,HDR10"), copies_for("SDR,HDR10,DOVI")),
            expected,
            "{job_type:?}/{container:?}/{nal_length_size:?}"
        );
    }

    // ----- can_stream_copy_audio ---------------------------------------------

    #[test]
    fn can_stream_copy_audio_true_for_supported_codec() {
        let stream = audio_stream("aac", 1);
        let state = job(std::slice::from_ref(&stream));
        let (ok, reasons) =
            helper(vec![]).can_stream_copy_audio(&state, &stream, &["aac".to_owned()]);
        assert!(ok);
        assert!(reasons.is_empty());
    }

    #[test]
    fn can_stream_copy_audio_reports_codec_mismatch() {
        let stream = audio_stream("ac3", 1);
        let state = job(std::slice::from_ref(&stream));
        let (ok, reasons) =
            helper(vec![]).can_stream_copy_audio(&state, &stream, &["aac".to_owned()]);
        assert!(!ok);
        assert!(reasons.contains(TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED));
    }

    #[test]
    fn can_stream_copy_audio_false_when_channels_exceed() {
        let stream = MediaStream {
            codec: Some("aac".to_owned()),
            channels: Some(6),
            index: 1,
            stream_type: MediaStreamType::Audio,
            ..MediaStream::default()
        };
        let mut state = job(std::slice::from_ref(&stream));
        state.base_request.max_audio_channels = Some(2);
        let (ok, reasons) =
            helper(vec![]).can_stream_copy_audio(&state, &stream, &["aac".to_owned()]);
        assert!(!ok);
        assert!(reasons.contains(TranscodeReasons::AUDIO_CHANNELS_NOT_SUPPORTED));
    }

    // ----- prevent_hls_audio_copy --------------------------------------------

    /// Every arm of upstream's `preventHlsAudioCopy` conjunction: only an HLS
    /// job with a video stream that is being re-encoded, under the
    /// `TranscodeAudio` strategy, refuses copied audio.
    #[rstest]
    #[case::hls_video_transcode_transcode_audio(
        TranscodingJobType::Hls,
        true,
        Some("libx264"),
        HlsAudioSeekStrategy::TranscodeAudio,
        true
    )]
    #[case::default_strategy_keeps_copy(
        TranscodingJobType::Hls,
        true,
        Some("libx264"),
        HlsAudioSeekStrategy::TrimCopiedAudio,
        false
    )]
    #[case::video_remux_keeps_copy(
        TranscodingJobType::Hls,
        true,
        Some("copy"),
        HlsAudioSeekStrategy::TranscodeAudio,
        false
    )]
    #[case::video_remux_any_case_keeps_copy(
        TranscodingJobType::Hls,
        true,
        Some("COPY"),
        HlsAudioSeekStrategy::TranscodeAudio,
        false
    )]
    #[case::progressive_keeps_copy(
        TranscodingJobType::Progressive,
        true,
        Some("libx264"),
        HlsAudioSeekStrategy::TranscodeAudio,
        false
    )]
    #[case::no_video_stream_keeps_copy(
        TranscodingJobType::Hls,
        false,
        Some("libx264"),
        HlsAudioSeekStrategy::TranscodeAudio,
        false
    )]
    #[case::unset_video_codec_is_not_copy(
        TranscodingJobType::Hls,
        true,
        None,
        HlsAudioSeekStrategy::TranscodeAudio,
        true
    )]
    #[case::unknown_strategy_keeps_copy(
        TranscodingJobType::Hls,
        true,
        Some("libx264"),
        HlsAudioSeekStrategy::Unrecognized(2),
        false
    )]
    fn prevent_hls_audio_copy_matches_upstream_condition(
        #[case] transcoding_type: TranscodingJobType,
        #[case] has_video: bool,
        #[case] output_video_codec: Option<&str>,
        #[case] strategy: HlsAudioSeekStrategy,
        #[case] expected: bool,
    ) {
        let streams = if has_video {
            vec![video_stream("hevc", 0), audio_stream("aac", 1)]
        } else {
            vec![audio_stream("aac", 1)]
        };
        let mut state = job(&streams);
        state.transcoding_type = transcoding_type;
        state.output_video_codec = output_video_codec.map(str::to_owned);
        let options = EncodingOptions {
            hls_audio_seek_strategy: strategy,
            ..EncodingOptions::default()
        };
        assert_eq!(prevent_hls_audio_copy(&state, &options), expected);
    }

    /// Builds a minimal [`EncodingOptions`] with the given thread count and
    /// out-of-range CRFs (so the default-CRF branch is exercised).
    fn default_encoding_options(thread_count: i32) -> EncodingOptions {
        let mut opts = base_encoding_options();
        opts.encoding_thread_count = thread_count;
        opts
    }

    fn base_encoding_options() -> EncodingOptions {
        // Force out-of-[0,51] CRFs so video_quality_param uses the -crf 23/28
        // default branch deterministically.
        EncodingOptions {
            h264_crf: -1,
            h265_crf: -1,
            encoder_preset: EncoderPreset::veryfast,
            ..EncodingOptions::default()
        }
    }

    impl EncodingJobInfo {
        /// Test shim so map-args tests read naturally without threading a helper.
        fn map_args_for_test(&self) -> String {
            let h = EncodingHelper::with_processor_count(NoOptionalEncoders, 8);
            h.map_args(self, false)
        }
    }

    // -- the software tonemap predicate -------------------------------------

    #[test]
    fn software_tonemap_predicate() {
        // HDR10 (smpte2084) → tonemap; SDR of any depth, or no stream → not.
        let mut hdr = video_stream("hevc", 0);
        hdr.bit_depth = Some(10);
        hdr.color_transfer = Some("smpte2084".to_owned());
        assert!(super::requires_software_tonemap(Some(&hdr)));
        let mut sdr10 = video_stream("hevc", 0);
        sdr10.bit_depth = Some(10);
        assert!(!super::requires_software_tonemap(Some(&sdr10)));
        let sdr8 = video_stream("h264", 0);
        assert!(!super::requires_software_tonemap(Some(&sdr8)));
        assert!(!super::requires_software_tonemap(None));
    }

    #[test]
    fn audio_filter_param_boosts_stereo_downmix() {
        // 5.1 → stereo downmix gets the default volume=2 boost (GetAudioFilterParam).
        let mut surround = audio_stream("ac3", 0);
        surround.channels = Some(6);
        let mut state = job(&[surround]);
        state.output_audio_channels = Some(2);
        let opts = EncodingOptions::default();
        assert_eq!(
            super::audio_filter_param(&state, &opts).as_deref(),
            Some("volume=2")
        );
        // A boost of exactly 1 emits nothing.
        let mut unity = opts.clone();
        unity.down_mix_audio_boost = 1.0;
        assert_eq!(super::audio_filter_param(&state, &unity), None);
        // Stereo source or non-stereo output: no downmix, no boost.
        state.output_audio_channels = Some(6);
        assert_eq!(super::audio_filter_param(&state, &opts), None);
        let mut stereo_state = job(&[audio_stream("aac", 0)]);
        stereo_state.output_audio_channels = Some(2);
        assert_eq!(super::audio_filter_param(&stereo_state, &opts), None);
    }

    #[test]
    fn audio_filter_param_with_algorithm_prepends_pan_filter() {
        use ferrofin_model::entities::DownMixStereoAlgorithms;

        // 5.1 → stereo with Dave750: pan filter + volume boost.
        let mut surround = audio_stream("ac3", 0);
        surround.channels = Some(6);
        surround.channel_layout = Some("5.1".to_owned());
        let mut state = job(&[surround]);
        state.output_audio_channels = Some(2);

        let opts = EncodingOptions {
            down_mix_stereo_algorithm: DownMixStereoAlgorithms::Dave750,
            ..EncodingOptions::default()
        };
        let result = super::audio_filter_param(&state, &opts).unwrap();
        // Algorithm filter comes first, then volume boost.
        assert!(result.starts_with("pan=stereo|"), "{result}");
        assert!(result.ends_with(",volume=2"), "{result}");

        // With boost=1, only the algorithm filter.
        let opts_no_boost = EncodingOptions {
            down_mix_stereo_algorithm: DownMixStereoAlgorithms::Dave750,
            down_mix_audio_boost: 1.0,
            ..EncodingOptions::default()
        };
        let result = super::audio_filter_param(&state, &opts_no_boost).unwrap();
        assert!(result.starts_with("pan=stereo|"), "{result}");
        assert!(!result.contains("volume="), "{result}");
    }

    #[test]
    fn audio_filter_param_algorithm_no_match_still_boosts() {
        use ferrofin_model::entities::DownMixStereoAlgorithms;

        // Dave750 with a layout it doesn't cover (e.g. "3.0") → no pan filter,
        // but volume boost still fires.
        let mut surround = audio_stream("ac3", 0);
        surround.channels = Some(3);
        surround.channel_layout = Some("3.0".to_owned());
        let mut state = job(&[surround]);
        state.output_audio_channels = Some(2);

        let opts = EncodingOptions {
            down_mix_stereo_algorithm: DownMixStereoAlgorithms::Dave750,
            ..EncodingOptions::default()
        };
        assert_eq!(
            super::audio_filter_param(&state, &opts).as_deref(),
            Some("volume=2")
        );
    }

    #[test]
    fn the_frame_sync_option_follows_the_ffmpeg_version() {
        // `-vsync` was deprecated in 5.1 in favour of a word-valued option.
        let v = |maj, min| Some(crate::encoder::FfmpegVersion::new(maj, min));
        assert_eq!(video_sync_option("0", v(7, 0)), " -fps_mode passthrough");
        assert_eq!(video_sync_option("0", v(5, 1)), " -fps_mode passthrough");
        assert_eq!(video_sync_option("0", v(5, 0)), " -vsync 0");
        // Unprobed counts as the oldest, as upstream's null version does.
        assert_eq!(video_sync_option("0", None), " -vsync 0");
        // The rest of the table.
        assert_eq!(video_sync_option("-1", v(7, 0)), " -fps_mode auto");
        assert_eq!(video_sync_option("1", v(7, 0)), " -fps_mode cfr");
        assert_eq!(video_sync_option("2", v(7, 0)), " -fps_mode vfr");
        // Nothing at all beats an option ffmpeg would reject.
        assert_eq!(video_sync_option("9", v(7, 0)), "");
        assert_eq!(video_sync_option("passthrough", v(7, 0)), "");
        assert_eq!(video_sync_option("", v(7, 0)), "");
        // Below the gate the number is passed through unexamined.
        assert_eq!(video_sync_option("9", v(4, 4)), " -vsync 9");
    }

    /// `GetInputFormat`, case by case: the probe's normalised containers
    /// (`mkv`, `mkv,webm`, `ts`, `mpeg`, mp4's full ffmpeg name) among them.
    #[rstest]
    #[case::empty("", None)]
    #[case::fails_validation("mkv webm", None)]
    #[case::too_long(&"a".repeat(41), None)]
    #[case::mkv("mkv", Some("matroska"))]
    #[case::mkv_any_case("MKV", Some("matroska"))]
    #[case::mkv_in_a_list("mkv,webm", Some("matroska,webm"))]
    #[case::ts("ts", Some("mpegts"))]
    #[case::ts_any_case("TS", Some("mpegts"))]
    #[case::m2ts("m2ts", None)]
    #[case::wmv("wmv", None)]
    #[case::mts("mts", None)]
    #[case::vob("vob", None)]
    #[case::mpg("mpg", None)]
    #[case::mpeg("mpeg", None)]
    #[case::mpeg_any_case("MPEG", None)]
    #[case::rec("rec", None)]
    #[case::dvr_ms("dvr-ms", None)]
    #[case::ogm("ogm", None)]
    #[case::divx("divx", None)]
    #[case::tp("tp", None)]
    #[case::rmvb("rmvb", None)]
    #[case::rtp("rtp", None)]
    #[case::m4v("m4v", None)]
    #[case::strm("strm", None)]
    #[case::iso("iso", None)]
    #[case::passed_through("avi", Some("avi"))]
    #[case::passed_through_unchanged("AVI", Some("AVI"))]
    #[case::mpegts_itself("mpegts", Some("mpegts"))]
    #[case::mp4_family("mov,mp4,m4a,3gp,3g2,mj2", Some("mov,mp4,m4a,3gp,3g2,mj2"))]
    fn the_input_format_follows_get_input_format(
        #[case] container: &str,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(input_format(container).as_deref(), expected);
    }

    const FORCED_3S: &str = " -force_key_frames:0 expr:gte(t,n_forced*3)";

    #[rstest]
    // NVENC and QSV force their keyframes as IDR frames, whatever the rate.
    #[case(
        "h264_qsv",
        Some(23.976),
        false,
        " -forced_idr:v:0 1 -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    #[case(
        "HEVC_QSV",
        None,
        false,
        " -forced_idr:v:0 1 -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    #[case(
        "av1_qsv",
        Some(25.0),
        false,
        " -forced_idr:v:0 1 -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    #[case(
        "h264_nvenc",
        Some(25.0),
        false,
        " -forced-idr:v:0 1 -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    #[case(
        "hevc_nvenc",
        Some(25.0),
        false,
        " -forced-idr:v:0 1 -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    #[case(
        "av1_nvenc",
        None,
        false,
        " -forced-idr:v:0 1 -force_key_frames:0 expr:gte(t,n_forced*3)"
    )]
    // Unable to force keyframes: the GOP alone, ceil(3 × 30) = 90.
    #[case("h264_amf", Some(30.0), false, " -g:v:0 90 -keyint_min:v:0 90")]
    // No frame rate, no GOP: nothing at all for these encoders.
    #[case("h264_amf", None, false, "")]
    // Nor from a rate that is no rate: never `-g:v:0 0` or `NaN`.
    #[case("h264_amf", Some(0.0), false, "")]
    #[case("h264_amf", Some(f32::NAN), false, "")]
    // libsvtav1 forces keyframes, which cut on time whatever the rate, and
    // keeps upstream's GOP, ceil(3 × 23.976) = 72, for a build that ignores them.
    #[case(
        "libsvtav1",
        Some(23.976),
        false,
        " -force_key_frames:0 expr:gte(t,n_forced*3) -g:v:0 72 -keyint_min:v:0 72"
    )]
    #[case("libsvtav1", None, false, FORCED_3S)]
    #[case("libsvtav1", Some(0.0), false, FORCED_3S)]
    #[case("mpeg4", Some(f32::INFINITY), false, FORCED_3S)]
    // Forced keyframes, and libx264 also loses its scene-cut detection.
    #[case(
        "libx264",
        Some(25.0),
        false,
        " -force_key_frames:0 expr:gte(t,n_forced*3) -sc_threshold:v:0 0"
    )]
    #[case("libx265", Some(25.0), false, FORCED_3S)]
    #[case("h264_vaapi", Some(25.0), true, FORCED_3S)]
    #[case("hevc_vaapi", Some(25.0), false, FORCED_3S)]
    // The AMD HEVC VA-API parameter-set workaround.
    #[case(
        "hevc_vaapi",
        Some(25.0),
        true,
        " -force_key_frames:0 expr:gte(t,n_forced*3) -flags:v -global_header -bsf:v extract_extradata=remove=0"
    )]
    // Any other encoder gets both.
    #[case(
        "mpeg4",
        Some(25.0),
        false,
        " -force_key_frames:0 expr:gte(t,n_forced*3) -g:v:0 75 -keyint_min:v:0 75"
    )]
    // VideoToolbox's encoders are in neither list, so they get both too.
    #[case(
        "h264_videotoolbox",
        Some(25.0),
        false,
        " -force_key_frames:0 expr:gte(t,n_forced*3) -g:v:0 75 -keyint_min:v:0 75"
    )]
    #[case(
        "hevc_videotoolbox",
        Some(25.0),
        false,
        " -force_key_frames:0 expr:gte(t,n_forced*3) -g:v:0 75 -keyint_min:v:0 75"
    )]
    #[case("mpeg4", None, false, FORCED_3S)]
    fn hls_keyframe_arguments_follow_the_encoder(
        #[case] codec: &str,
        #[case] frame_rate: Option<f32>,
        #[case] amd: bool,
        #[case] expected: &str,
    ) {
        // Not AMD means an Intel iHD device, the other common VA-API driver.
        let caps = super::super::hw::capabilities::FfmpegCapabilities::builder()
            .vaapi_driver(amd, !amd, false)
            .build();
        assert_eq!(
            hls_video_key_frame_arguments(&caps, codec, 3, frame_rate),
            expected
        );
    }

    fn codecs(list: &str) -> Vec<String> {
        list.split(',').map(str::to_owned).collect()
    }

    #[rstest]
    #[case("av1,hevc,h264", false, false, "h264,av1,hevc")]
    #[case("av1,hevc,h264", false, true, "hevc,h264,av1")]
    #[case("av1,hevc,h264", true, true, "av1,hevc,h264")]
    #[case("h265,av1,vp9", false, false, "vp9,h265,av1")]
    #[case("AV1,h264", false, false, "h264,AV1")]
    #[case("h264,av1", false, false, "h264,av1")]
    #[case("av1,hevc", false, false, "av1,hevc")]
    #[case("av1", false, false, "av1")]
    fn shift_video_codecs_moves_disallowed_codecs_to_the_end(
        #[case] input: &str,
        #[case] allow_av1: bool,
        #[case] allow_hevc: bool,
        #[case] expected: &str,
    ) {
        let options = EncodingOptions {
            allow_av1_encoding: allow_av1,
            allow_hevc_encoding: allow_hevc,
            ..EncodingOptions::default()
        };
        let mut list = codecs(input);
        shift_video_codecs_if_needed(&mut list, &options);
        assert_eq!(list, codecs(expected));
    }

    #[rstest]
    #[case("dts,truehd,aac", Some(6), "aac,dts,truehd")]
    #[case("dts,aac", None, "aac,dts")]
    #[case("dts,aac", Some(2), "dts,aac")]
    #[case("ac3,eac3,aac", Some(2), "aac,ac3,eac3")]
    #[case("ac3,aac", Some(6), "ac3,aac")]
    #[case("ac3,eac3", Some(2), "ac3,eac3")]
    fn shift_audio_codecs_moves_unplayable_codecs_to_the_end(
        #[case] input: &str,
        #[case] channels: Option<i32>,
        #[case] expected: &str,
    ) {
        let stream = channels.map(|c| MediaStream {
            channels: Some(c),
            ..audio_stream("dts", 1)
        });
        let mut list = codecs(input);
        shift_audio_codecs_if_needed(&mut list, stream.as_ref());
        assert_eq!(list, codecs(expected));
    }

    #[rstest]
    #[case("opus", "libopus", true)]
    #[case("MP3", "libmp3lame", true)]
    #[case("aac", "aac", true)]
    #[case("opus", "opus", false)]
    fn can_encode_to_audio_codec_maps_codec_to_encoder(
        #[case] codec: &str,
        #[case] available: &'static str,
        #[case] expected: bool,
    ) {
        assert_eq!(
            helper(vec![available]).can_encode_to_audio_codec(codec),
            expected
        );
    }

    #[rstest]
    #[case("ogg", "opus")]
    #[case("webm", "opus")]
    #[case("mp4", "aac")]
    #[case("mkv", "aac")]
    #[case("ts", "mp3")]
    #[case("flac", "flac")]
    #[case("ac3", "ac3")]
    #[case("aac", "aac")]
    #[case("m3u8", "aac")]
    #[case("mpd", "aac")]
    #[case("hls", "aac")]
    #[case("wtv", "aac")]
    #[case("", "aac")]
    fn infer_audio_codec_maps_containers(#[case] container: &str, #[case] expected: &str) {
        assert_eq!(infer_audio_codec(container), expected);
    }

    #[rstest]
    #[case("mp4", ".mp4")]
    #[case("MP4", ".mp4")]
    #[case(" mp4 ", ".mp4")]
    #[case("ts", ".ts")]
    #[case("TS", ".ts")]
    #[case("webm", ".ts")]
    #[case("", ".ts")]
    #[case("   ", ".ts")]
    fn segment_containers_map_to_the_files_ffmpeg_writes(
        #[case] container: &str,
        #[case] extension: &str,
    ) {
        assert_eq!(segment_file_extension(container), extension);
        assert_eq!(is_mp4_segment_container(container), extension == ".mp4");
    }

    fn subtitle(codec: Option<&str>) -> MediaStream {
        MediaStream {
            codec: codec.map(str::to_owned),
            index: 2,
            stream_type: MediaStreamType::Subtitle,
            ..MediaStream::default()
        }
    }

    /// `NormalizeSubtitleEmbed`: only an `Embed` of a `DVBSUB` stream (any
    /// case) turns into `Encode`.
    #[rstest]
    #[case(
        Some("DVBSUB"),
        SubtitleDeliveryMethod::Embed,
        SubtitleDeliveryMethod::Encode
    )]
    #[case(
        Some("dvbsub"),
        SubtitleDeliveryMethod::Embed,
        SubtitleDeliveryMethod::Encode
    )]
    #[case(
        Some("DVBSUB"),
        SubtitleDeliveryMethod::External,
        SubtitleDeliveryMethod::External
    )]
    #[case(
        Some("PGSSUB"),
        SubtitleDeliveryMethod::Embed,
        SubtitleDeliveryMethod::Embed
    )]
    #[case(None, SubtitleDeliveryMethod::Embed, SubtitleDeliveryMethod::Embed)]
    fn normalize_subtitle_embed_burns_in_only_dvb(
        #[case] codec: Option<&str>,
        #[case] method: SubtitleDeliveryMethod,
        #[case] expected: SubtitleDeliveryMethod,
    ) {
        let stream = subtitle(codec);
        assert_eq!(normalize_subtitle_embed(Some(&stream), method), expected);
        assert_eq!(normalize_subtitle_embed(None, method), method);
    }

    /// `GetSubtitleEmbedArguments` is empty unless an `Embed` subtitle is
    /// selected; a stream without a codec takes the first requested one.
    #[test]
    fn subtitle_embed_arguments_need_an_embedded_stream() {
        let mut state = job(&[]);
        state.subtitle_delivery_method = SubtitleDeliveryMethod::Embed;
        assert_eq!(subtitle_embed_arguments(&state), "");
        state.subtitle_stream = Some(subtitle(None));
        state.subtitle_delivery_method = SubtitleDeliveryMethod::Encode;
        assert_eq!(subtitle_embed_arguments(&state), "");
        state.subtitle_delivery_method = SubtitleDeliveryMethod::Embed;
        assert_eq!(
            subtitle_embed_arguments(&state),
            " -codec:s:0 copy -disposition:s:0 default"
        );
        state.supported_subtitle_codecs = vec!["ass".to_owned()];
        assert_eq!(
            subtitle_embed_arguments(&state),
            " -codec:s:0 ass -disposition:s:0 default"
        );
        // A name the routes would have refused never reaches the command line.
        state.supported_subtitle_codecs = vec!["ass -f null /tmp/x".to_owned()];
        assert_eq!(
            subtitle_embed_arguments(&state),
            " -codec:s:0 copy -disposition:s:0 default"
        );
    }
}
