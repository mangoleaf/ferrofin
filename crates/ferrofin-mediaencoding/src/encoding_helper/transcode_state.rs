//! Minimal encoding job-state structs — the prerequisite for the software
//! transcode arg builder.
//!
//! Ports the *subset* of `MediaBrowser.Controller.MediaEncoding`'s
//! `EncodingJobInfo` / `BaseEncodingJobOptions` (and the `StreamState` derived
//! type) that the ported software-path [`EncodingHelper`](super::EncodingHelper)
//! methods actually read. The full C# types carry ~150 members spanning the
//! hardware-acceleration matrix, HDR/tonemap plumbing, and session wiring; only
//! the fields the *core software transcode + direct-play decision* touches are
//! ported here. The rest arrive with the phases of
//! the hardware-transcoding roadmap that need them.
//!
//! Value types (`MediaStream`, `MediaSourceInfo`, codec/range/context enums) are
//! **reused from `ferrofin-model`** rather than re-declared, per
//! `RULES_CODE_REUSE`.

use std::path::PathBuf;

use ferrofin_model::dlna::{EncodingContext, SubtitleDeliveryMethod};
use ferrofin_model::drawing::ImageDimensions;
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities_media::MediaStream;
use ferrofin_model::session::TranscodeReasons;
use ferrofin_traits::media_encoding::TranscodingJobType;

/// The character(s) profile/range/rotation option lists are split on.
///
/// Port of `EncodingJobInfo._separators = ['|', ',']`.
const OPTION_SEPARATORS: [char; 2] = ['|', ','];

/// Whether the encoder can re-encode a given codec.
///
/// Port of the single `IMediaEncoder.SupportsEncoder(string)` call the software
/// audio-encoder selection makes (`aac_at` / `libfdk_aac` probing). Kept behind
/// a trait so the arg builder is unit-testable with a fake — the real capability
/// probe (spawning `ffmpeg -encoders`) is un-mockable I/O and lives in the
/// [`MediaEncoderImpl`](crate::MediaEncoderImpl) seam, out of these numbers.
pub trait EncoderCapabilities: Send + Sync {
    /// Returns whether `encoder` (an ffmpeg encoder name, e.g. `"aac_at"`) is
    /// available. Port of `IMediaEncoder.SupportsEncoder`.
    fn supports_encoder(&self, encoder: &str) -> bool;

    /// The probed ffmpeg version, which gates version-dependent arguments.
    /// Port of `IMediaEncoder.EncoderVersion`.
    ///
    /// `None` (the default) when unprobed. That passes no `>=` gate, as C#'s
    /// null `Version` compares below every minimum.
    fn ffmpeg_version(&self) -> Option<crate::encoder::FfmpegVersion> {
        None
    }

    /// Whether the probed ffmpeg is at least `min`: the shape every
    /// `_minFFmpeg*` gate in C# takes. False when the version is unknown.
    fn ffmpeg_at_least(&self, min: crate::encoder::FfmpegVersion) -> bool {
        self.ffmpeg_version().is_some_and(|version| version >= min)
    }

    /// Whether the VAAPI device runs Intel's iHD driver, the one VAAPI driver
    /// whose `-compression_level` upstream trusts. Port of
    /// `IMediaEncoder.IsVaapiDeviceInteliHD`; `false` (the default) when
    /// nothing was probed.
    fn is_vaapi_device_intel_ihd(&self) -> bool {
        false
    }

    /// Whether the VAAPI device runs Intel's legacy i965 driver, whose VBR can
    /// pixelate, so upstream encodes CBR on it. Port of
    /// `IMediaEncoder.IsVaapiDeviceInteli965`; `false` (the default) when
    /// nothing was probed.
    fn is_vaapi_device_intel_i965(&self) -> bool {
        false
    }

    /// Whether a bitstream filter accepts `option`, the Dolby Vision and HDR10+
    /// removals the stream-copy decision depends on. Port of
    /// `IMediaEncoder.SupportsBitStreamFilterWithOption`; `false` (the default)
    /// when nothing was probed, so such a copy transcodes.
    fn supports_bsf_with_option(&self, _option: super::hw::capabilities::BsfOption) -> bool {
        false
    }
}

/// [`EncoderCapabilities`] that reports no optional encoders available.
///
/// Mirrors a stock ffmpeg build with neither Apple AudioToolbox (`aac_at`) nor
/// `libfdk_aac`; the software audio path then falls back to native `aac`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoOptionalEncoders;

impl EncoderCapabilities for NoOptionalEncoders {
    fn supports_encoder(&self, _encoder: &str) -> bool {
        false
    }
}

/// The per-request encoding options — the software-relevant subset.
///
/// Port of the fields of `BaseEncodingJobOptions` the ported methods read.
/// Defaults mirror the C# constructor (`EnableAutoStreamCopy = true`,
/// `AllowVideoStreamCopy = true`, `AllowAudioStreamCopy = true`,
/// `Context = Streaming`).
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // Faithful field-for-field port of the C# options.
pub struct BaseEncodingJobOptions {
    /// Whether automatic stream copy is enabled (`EnableAutoStreamCopy`).
    pub enable_auto_stream_copy: bool,
    /// Whether video stream copy is allowed (`AllowVideoStreamCopy`).
    pub allow_video_stream_copy: bool,
    /// Whether audio stream copy is allowed (`AllowAudioStreamCopy`).
    pub allow_audio_stream_copy: bool,
    /// Whether the audio may be encoded VBR when the encoding options enable
    /// it (`EnableAudioVbrEncoding`). The stream request sets it, true unless
    /// the client says otherwise.
    pub enable_audio_vbr_encoding: bool,
    /// The requested audio codec (`AudioCodec`).
    pub audio_codec: Option<String>,
    /// The requested audio sample rate (`AudioSampleRate`).
    pub audio_sample_rate: Option<i32>,
    /// The maximum audio bit depth (`MaxAudioBitDepth`).
    pub max_audio_bit_depth: Option<i32>,
    /// The requested audio bit rate (`AudioBitRate`).
    pub audio_bit_rate: Option<i32>,
    /// The requested audio channels (`AudioChannels`).
    pub audio_channels: Option<i32>,
    /// The maximum audio channels (`MaxAudioChannels`).
    pub max_audio_channels: Option<i32>,
    /// The transcoding-max audio channels (`TranscodingMaxAudioChannels`).
    pub transcoding_max_audio_channels: Option<i32>,
    /// Whether this is a static (direct) stream (`Static`).
    pub is_static: bool,
    /// Seek offset reported by the running encoder (StartTimeTicks).
    pub start_time_ticks: Option<i64>,
    /// The requested video profile (`Profile`).
    pub profile: Option<String>,
    /// The requested video range type (`VideoRangeType`).
    pub video_range_type: Option<String>,
    /// The requested video level (`Level`).
    pub level: Option<String>,
    /// The requested rotation, in degrees (`Rotation`).
    pub rotation: Option<String>,
    /// The requested framerate (`Framerate`).
    pub framerate: Option<f32>,
    /// The maximum framerate (`MaxFramerate`).
    pub max_framerate: Option<f32>,
    /// Whether input/output timestamps are copied (`CopyTimestamps`).
    pub copy_timestamps: bool,
    /// The requested output width (`Width`).
    pub width: Option<i32>,
    /// The requested output height (`Height`).
    pub height: Option<i32>,
    /// The maximum output width (`MaxWidth`).
    pub max_width: Option<i32>,
    /// The maximum output height (`MaxHeight`).
    pub max_height: Option<i32>,
    /// The requested video bit rate (`VideoBitRate`).
    pub video_bit_rate: Option<i32>,
    /// The requested subtitle stream index (`SubtitleStreamIndex`).
    pub subtitle_stream_index: Option<i32>,
    /// The maximum reference-frame count (`MaxRefFrames`).
    pub max_ref_frames: Option<i32>,
    /// The maximum video bit depth (`MaxVideoBitDepth`).
    pub max_video_bit_depth: Option<i32>,
    /// Whether the client requires AVC (`RequireAvc`).
    pub require_avc: bool,
    /// Whether the input is force-deinterlaced (`DeInterlace`).
    pub deinterlace: bool,
    /// Whether the client requires non-anamorphic video (`RequireNonAnamorphic`).
    pub require_non_anamorphic: bool,
    /// A per-request CPU-core limit for encoding threads (`CpuCoreLimit`).
    pub cpu_core_limit: Option<i32>,
    /// The live-stream id, if this is a live source (`LiveStreamId`).
    pub live_stream_id: Option<String>,
    /// The media source id as the request sent it (`MediaSourceId`), before
    /// it is resolved; `None` when the request named none.
    pub media_source_id: Option<String>,
    /// Whether MPEG-TS M2TS mode is enabled (`EnableMpegtsM2TsMode`).
    pub enable_mpegts_m2ts_mode: bool,
    /// The encoding context (`Context`).
    pub context: EncodingContext,
    /// Per-codec stream options (`StreamOptions`), keyed by `qualifier-name`.
    pub stream_options: Vec<(String, String)>,
    /// Whether burnt-in subtitles are always used when transcoding
    /// (`AlwaysBurnInSubtitleWhenTranscoding`).
    pub always_burn_in_subtitle_when_transcoding: bool,
}

impl Default for BaseEncodingJobOptions {
    fn default() -> Self {
        Self {
            // Non-default fields mirror the C# constructor initializers.
            enable_auto_stream_copy: true,
            allow_video_stream_copy: true,
            allow_audio_stream_copy: true,
            context: EncodingContext::Streaming,
            // Not a constructor initializer: the stream controllers' query
            // default (`enableAudioVbrEncoding = true`) sets it per request.
            enable_audio_vbr_encoding: false,
            audio_codec: None,
            audio_sample_rate: None,
            max_audio_bit_depth: None,
            audio_bit_rate: None,
            audio_channels: None,
            max_audio_channels: None,
            transcoding_max_audio_channels: None,
            is_static: false,
            start_time_ticks: None,
            profile: None,
            video_range_type: None,
            level: None,
            rotation: None,
            framerate: None,
            max_framerate: None,
            copy_timestamps: false,
            width: None,
            height: None,
            max_width: None,
            max_height: None,
            video_bit_rate: None,
            subtitle_stream_index: None,
            max_ref_frames: None,
            max_video_bit_depth: None,
            require_avc: false,
            deinterlace: false,
            require_non_anamorphic: false,
            cpu_core_limit: None,
            live_stream_id: None,
            media_source_id: None,
            enable_mpegts_m2ts_mode: false,
            stream_options: Vec::new(),
            always_burn_in_subtitle_when_transcoding: false,
        }
    }
}

impl BaseEncodingJobOptions {
    /// Looks up a per-codec stream option by `qualifier` then bare `name`.
    ///
    /// Port of `GetOption(qualifier, name)`: tries `"{qualifier}-{name}"` first,
    /// falling back to the bare `name`.
    #[must_use]
    pub fn option(&self, qualifier: &str, name: &str) -> Option<&str> {
        let combined_key = format!("{qualifier}-{name}");
        self.option_by_name(&combined_key)
            .or_else(|| self.option_by_name(name))
    }

    /// Looks up a stream option by exact key. Port of `GetOption(name)`.
    #[must_use]
    pub fn option_by_name(&self, name: &str) -> Option<&str> {
        self.stream_options
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Human-readable identity of what a transcode is playing, for logs/spans.
///
/// Resolved by the planner from the item row (best-effort: empty in unit
/// tests and whenever the library seam is not wired). Operators read these on
/// every transcode event — "which library / which show / which episode" —
/// without resolving ids against the database by hand.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TranscodeDisplayNames {
    /// The playing item's display name (movie title / episode title).
    pub item_name: Option<String>,
    /// The parent series name, for episodes.
    pub series_name: Option<String>,
    /// The owning library's display name.
    pub library_name: Option<String>,
}

impl TranscodeDisplayNames {
    /// One log-friendly label: `library / series - item`, skipping absent
    /// parts; empty when nothing resolved.
    #[must_use]
    pub fn label(&self) -> String {
        let title = match (&self.series_name, &self.item_name) {
            (Some(series), Some(item)) => format!("{series} - {item}"),
            (Some(series), None) => series.clone(),
            (None, Some(item)) => item.clone(),
            (None, None) => String::new(),
        };
        match (&self.library_name, title.is_empty()) {
            (Some(lib), false) => format!("{lib} / {title}"),
            (Some(lib), true) => lib.clone(),
            (None, _) => title,
        }
    }
}

/// The state of a single transcode job — the software-path subset.
///
/// Port of the fields of `EncodingJobInfo` (the base of `StreamState`) that the
/// ported software methods read. `StreamState` in C# is a thin subclass adding
/// session/stream bookkeeping the arg builder does not consult, so it is
/// represented by this same struct.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodingJobInfo {
    /// Human-readable identity for logs — resolved item/series/library names.
    pub display: TranscodeDisplayNames,
    /// The per-request options (`BaseRequest`).
    pub base_request: BaseEncodingJobOptions,
    /// The selected video stream (`VideoStream`).
    pub video_stream: Option<MediaStream>,
    /// The selected audio stream (`AudioStream`).
    pub audio_stream: Option<MediaStream>,
    /// The selected subtitle stream (`SubtitleStream`).
    pub subtitle_stream: Option<MediaStream>,
    /// The media source (`MediaSource`) — its stream list backs `-map` indices.
    pub media_source: MediaSourceInfo,
    /// The chosen output video codec (`OutputVideoCodec`).
    pub output_video_codec: Option<String>,
    /// The chosen output audio codec (`OutputAudioCodec`).
    pub output_audio_codec: Option<String>,
    /// The output video bitrate, in bps (`OutputVideoBitrate`).
    pub output_video_bitrate: Option<i32>,
    /// The output audio bitrate, in bps (`OutputAudioBitrate`).
    pub output_audio_bitrate: Option<i32>,
    /// The output audio channel count (`OutputAudioChannels`).
    pub output_audio_channels: Option<i32>,
    /// The output container (`OutputContainer`).
    pub output_container: Option<String>,
    /// The output file path (`OutputFilePath`).
    pub output_file_path: String,
    /// The input container (`InputContainer`).
    pub input_container: Option<String>,
    /// Whether the input is video (`IsInputVideo`).
    pub is_input_video: bool,
    /// The subtitle delivery method (`SubtitleDeliveryMethod`).
    pub subtitle_delivery_method: SubtitleDeliveryMethod,
    /// A copy of the embedded external text subtitle that the server cut to
    /// the job's start, read in place of the sidecar and not seeked, since its
    /// cues already start at the start (gl-1199). Ferrofin's own: the planner
    /// writes it where ffmpeg cannot cut a seeked sidecar itself
    /// ([`embedded_sidecar_needs_trimmed_copy`](crate::encoding_helper::bitstream::embedded_sidecar_needs_trimmed_copy)).
    /// `None` reads the sidecar itself.
    pub trimmed_subtitle_path: Option<PathBuf>,
    /// The runtime, in ticks (`RunTimeTicks`); `None` marks an open-ended
    /// (segmented) live stream.
    pub run_time_ticks: Option<i64>,
    /// The kind of transcode (`TranscodingType`).
    pub transcoding_type: TranscodingJobType,
    /// The video codecs the target supports (`SupportedVideoCodecs`).
    pub supported_video_codecs: Vec<String>,
    /// The audio codecs the target supports (`SupportedAudioCodecs`).
    pub supported_audio_codecs: Vec<String>,
    /// The subtitle codecs an `Embed` delivery may write
    /// (`SupportedSubtitleCodecs`): the request's `subtitleCodec`, split on
    /// commas with empty entries dropped. The first names the embedded
    /// track's codec ([`crate::encoding_helper::helper::subtitle_embed_arguments`]).
    pub supported_subtitle_codecs: Vec<String>,
    /// The segment cut length, in seconds (`StreamState.SegmentLength`).
    ///
    /// Drives the segment cache filenames and the forward-gap heuristic. `0`
    /// marks a non-segmented (progressive) job.
    pub segment_length_secs: i32,
    /// The exact segment file `StartFfMpeg` blocks on before returning
    /// (`StreamState.WaitForPath`); `None` falls back to the output path.
    pub wait_for_path: Option<PathBuf>,
    /// The requested HLS segment container (`Request.SegmentContainer`), e.g.
    /// `"ts"` or `"mp4"`; `None` defaults to `.ts`.
    pub segment_container: Option<String>,
    /// The playback-session id this job serves (`Request.PlaySessionId`).
    pub play_session_id: Option<String>,
    /// The device id this job streams to (`Request.DeviceId`).
    pub device_id: Option<String>,
    /// Why this job transcodes (`TranscodeReasons`): the request's
    /// `TranscodeReasons` ([`parse_transcode_reasons`](ferrofin_model::session::parse_transcode_reasons))
    /// plus what the copy decision adds (`AddTranscodeReason`). The session's
    /// `TranscodingInfo` reports it.
    pub transcode_reasons: TranscodeReasons,
}

impl EncodingJobInfo {
    /// Whether `codec` is the stream-copy sentinel `"copy"`.
    ///
    /// Port of the static `EncodingHelper.IsCopyCodec`.
    #[must_use]
    pub fn is_copy_codec(codec: Option<&str>) -> bool {
        codec.is_some_and(|c| c.eq_ignore_ascii_case("copy"))
    }

    /// Whether this job keeps the source's timestamps (`-copyts`): a
    /// progressive video whose client asked for it (`CopyTimestamps`) and whose
    /// runtime is known, as upstream's progressive command requires
    /// (`state.RunTimeTicks.HasValue && state.BaseRequest.CopyTimestamps`).
    /// Never an HLS job: upstream's HLS command copies timestamps whatever the
    /// request says, and Ferrofin's offsets them instead.
    #[must_use]
    pub fn copies_timestamps(&self) -> bool {
        self.transcoding_type == TranscodingJobType::Progressive
            && self.video_stream.is_some()
            && self.base_request.copy_timestamps
            && self.run_time_ticks.is_some()
    }

    /// Whether this job re-encodes any stream, video or audio: what the
    /// [`TranscodeLimits`](crate::transcoding::TranscodeLimits) caps count.
    ///
    /// Only a job copying every stream is free, so a copied video with
    /// re-encoded audio counts and so does a music transcode. A stream the job
    /// does not carry takes no part: the audio routes leave
    /// [`video_stream`](Self::video_stream) empty, and
    /// [`output_audio_codec`](Self::output_audio_codec) names a codec even for
    /// a source with no audio. With neither stream known, ffmpeg picks the
    /// streams and their encoders itself, so the job cannot be called a copy.
    #[must_use]
    pub fn encodes_any_stream(&self) -> bool {
        let video = self.video_stream.is_some();
        let audio = self.audio_stream.is_some();
        !(video || audio)
            || (video && !Self::is_copy_codec(self.output_video_codec.as_deref()))
            || (audio && !Self::is_copy_codec(self.output_audio_codec.as_deref()))
    }

    /// The effective output video codec: the source codec when the output is a
    /// stream copy, else the requested output codec. Port of
    /// `ActualOutputVideoCodec`.
    #[must_use]
    pub fn actual_output_video_codec(&self) -> Option<&str> {
        let stream = self.video_stream.as_ref()?;
        if Self::is_copy_codec(self.output_video_codec.as_deref()) {
            stream.codec.as_deref()
        } else {
            self.output_video_codec.as_deref()
        }
    }

    /// The effective output audio codec: the source codec when the output is a
    /// stream copy, else the requested output codec; `None` without an audio
    /// stream. Port of `ActualOutputAudioCodec`.
    #[must_use]
    pub fn actual_output_audio_codec(&self) -> Option<&str> {
        let stream = self.audio_stream.as_ref()?;
        if Self::is_copy_codec(self.output_audio_codec.as_deref()) {
            stream.codec.as_deref()
        } else {
            self.output_audio_codec.as_deref()
        }
    }

    /// Whether this job is an open-ended (segmented live) stream: a
    /// non-progressive job whose source has no known runtime. Port of
    /// `IsSegmentedLiveStream`.
    #[must_use]
    pub fn is_segmented_live_stream(&self) -> bool {
        self.transcoding_type != TranscodingJobType::Progressive && self.run_time_ticks.is_none()
    }

    /// The output frame size after the request's `Width`/`Height` /
    /// `MaxWidth`/`MaxHeight` are applied to the source dimensions
    /// (`DrawingUtils.Resize`). Port of `OutputWidth`/`OutputHeight`: `None`
    /// for an audio request without a sized video stream; a video request
    /// without source dimensions falls back to the requested bound.
    ///
    /// A source rotated by 90 degrees is resized at its displayed size, the
    /// transpose of the stored one, since that is the frame ffmpeg scales and
    /// writes. Upstream resizes the stored size, so a portrait phone video's
    /// `RESOLUTION` reads landscape (720x405 for a 720x1280 encode): a
    /// Jellyfin bug, deliberately not ported.
    fn output_dimensions(&self) -> (Option<i32>, Option<i32>) {
        let request = &self.base_request;
        if let Some(stream) = self.video_stream.as_ref()
            && let (Some(width), Some(height)) = (stream.width, stream.height)
        {
            let (width, height) = if stream.rotation.unwrap_or(0).abs() == 90 {
                (height, width)
            } else {
                (width, height)
            };
            let size = ferrofin_model::drawing::drawing_utils::resize(
                ImageDimensions::new(width, height),
                request.width.unwrap_or(0),
                request.height.unwrap_or(0),
                request.max_width.unwrap_or(0),
                request.max_height.unwrap_or(0),
            );
            return (Some(size.width), Some(size.height));
        }

        if !self.is_input_video {
            return (None, None);
        }

        (
            request.max_width.or(request.width),
            request.max_height.or(request.height),
        )
    }

    /// The output width, in pixels (`OutputWidth`); see
    /// `Self::output_dimensions`.
    #[must_use]
    pub fn output_width(&self) -> Option<i32> {
        self.output_dimensions().0
    }

    /// The output height, in pixels (`OutputHeight`); see
    /// `Self::output_dimensions`.
    #[must_use]
    pub fn output_height(&self) -> Option<i32> {
        self.output_dimensions().1
    }

    /// The target output framerate. Port of `TargetFramerate`: a static or
    /// stream-copied video keeps the source's reference framerate; a re-encode
    /// targets `MaxFramerate`, else `Framerate`.
    #[must_use]
    pub fn target_framerate(&self) -> Option<f32> {
        if self.base_request.is_static || Self::is_copy_codec(self.output_video_codec.as_deref()) {
            return self
                .video_stream
                .as_ref()
                .and_then(MediaStream::reference_frame_rate);
        }
        self.base_request
            .max_framerate
            .or(self.base_request.framerate)
    }

    /// Whether the (interlaced) input should be deinterlaced for `video_codec`.
    ///
    /// Port of `DeInterlace(videoCodec, forceDeinterlaceIfSourceIsInterlaced)`.
    #[must_use]
    pub fn deinterlace(&self, video_codec: Option<&str>, force_if_interlaced: bool) -> bool {
        let is_input_interlaced = self.video_stream.as_ref().is_some_and(|s| s.is_interlaced);
        if !is_input_interlaced {
            return false;
        }

        if self.base_request.deinterlace {
            return true;
        }

        if let Some(codec) = video_codec
            && !codec.is_empty()
            && self
                .base_request
                .option(codec, "deinterlace")
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        {
            return true;
        }

        force_if_interlaced
    }

    /// Whether the video filter chain deinterlaces: `doDeintH264 ||
    /// doDeintHevc`, the source deinterlaced under either spelling of each
    /// codec with an interlaced source forcing it. Port of
    /// `EncodingHelper.IsDeinterlaceAvailable`.
    #[must_use]
    pub fn is_deinterlace_available(&self) -> bool {
        ["h264", "avc", "h265", "hevc"]
            .iter()
            .any(|codec| self.deinterlace(Some(codec), true))
    }

    /// The client-requested video profiles for `codec`. Port of
    /// `GetRequestedProfiles`.
    #[must_use]
    pub fn requested_profiles(&self, codec: &str) -> Vec<String> {
        let profile = self
            .base_request
            .profile
            .clone()
            .filter(|p| !p.is_empty())
            .or_else(|| {
                (!codec.is_empty())
                    .then(|| {
                        self.base_request
                            .option(codec, "profile")
                            .map(str::to_owned)
                    })
                    .flatten()
            });
        split_options(profile.as_deref())
    }

    /// The client-requested video range types for `codec`. Port of
    /// `GetRequestedRangeTypes`.
    #[must_use]
    pub fn requested_range_types(&self, codec: &str) -> Vec<String> {
        let range = self
            .base_request
            .video_range_type
            .clone()
            .filter(|r| !r.is_empty())
            .or_else(|| {
                (!codec.is_empty())
                    .then(|| {
                        self.base_request
                            .option(codec, "rangetype")
                            .map(str::to_owned)
                    })
                    .flatten()
            });
        split_options(range.as_deref())
    }

    /// The client-requested rotations for `codec`. Port of
    /// `GetRequestedRotations`.
    #[must_use]
    pub fn requested_rotations(&self, codec: &str) -> Vec<String> {
        let rotation = self
            .base_request
            .rotation
            .clone()
            .filter(|r| !r.is_empty())
            .or_else(|| {
                (!codec.is_empty())
                    .then(|| {
                        self.base_request
                            .option(codec, "rotation")
                            .map(str::to_owned)
                    })
                    .flatten()
            });
        split_options(rotation.as_deref())
    }

    /// The client-requested level for `codec`. Port of `GetRequestedLevel`.
    #[must_use]
    pub fn requested_level(&self, codec: &str) -> Option<String> {
        if let Some(level) = self.base_request.level.as_deref()
            && !level.is_empty()
        {
            return Some(level.to_owned());
        }
        if !codec.is_empty() {
            return self.base_request.option(codec, "level").map(str::to_owned);
        }
        None
    }

    /// The client-requested max reference frames for `codec`. Port of
    /// `GetRequestedMaxRefFrames`.
    #[must_use]
    pub fn requested_max_ref_frames(&self, codec: &str) -> Option<i32> {
        if self.base_request.max_ref_frames.is_some() {
            return self.base_request.max_ref_frames;
        }
        if !codec.is_empty() {
            return self
                .base_request
                .option(codec, "maxrefframes")
                .and_then(|v| v.parse::<i32>().ok());
        }
        None
    }

    /// The client-requested max video bit depth for `codec`. Port of
    /// `GetRequestedVideoBitDepth`.
    #[must_use]
    pub fn requested_video_bit_depth(&self, codec: &str) -> Option<i32> {
        if self.base_request.max_video_bit_depth.is_some() {
            return self.base_request.max_video_bit_depth;
        }
        if !codec.is_empty() {
            return self
                .base_request
                .option(codec, "videobitdepth")
                .and_then(|v| v.parse::<i32>().ok());
        }
        None
    }

    /// The client-requested max audio bit depth for `codec`. Port of
    /// `GetRequestedAudioBitDepth`.
    #[must_use]
    pub fn requested_audio_bit_depth(&self, codec: &str) -> Option<i32> {
        if self.base_request.max_audio_bit_depth.is_some() {
            return self.base_request.max_audio_bit_depth;
        }
        if !codec.is_empty() {
            return self
                .base_request
                .option(codec, "audiobitdepth")
                .and_then(|v| v.parse::<i32>().ok());
        }
        None
    }

    /// The output audio sample rate. Port of `EncodingJobInfo.OutputAudioSampleRate`:
    /// the source's own rate for a static or copied stream, else the requested
    /// `AudioSampleRate`, else none (the encoder keeps the source rate).
    #[must_use]
    pub fn output_audio_sample_rate(&self) -> Option<i32> {
        if self.base_request.is_static || Self::is_copy_codec(self.output_audio_codec.as_deref()) {
            self.audio_stream.as_ref().and_then(|a| a.sample_rate)
        } else {
            self.base_request.audio_sample_rate
        }
    }

    /// The client-requested audio channel count for `codec`. Port of
    /// `GetRequestedAudioChannels` (option → max → requested → transcoding-max).
    #[must_use]
    pub fn requested_audio_channels(&self, codec: &str) -> Option<i32> {
        if !codec.is_empty()
            && let Some(value) = self
                .base_request
                .option(codec, "audiochannels")
                .and_then(|v| v.parse::<i32>().ok())
        {
            return Some(value);
        }
        self.base_request
            .max_audio_channels
            .or(self.base_request.audio_channels)
            .or(self.base_request.transcoding_max_audio_channels)
    }
}

/// Splits a `|`/`,`-delimited option string, dropping empty entries.
///
/// Port of `(value ?? string.Empty).Split(_separators, RemoveEmptyEntries)`.
fn split_options(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(OPTION_SEPARATORS)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod derived_state_tests {
    use super::{BaseEncodingJobOptions, EncodingJobInfo, TranscodeDisplayNames};
    use ferrofin_model::dlna::SubtitleDeliveryMethod;
    use ferrofin_model::dto::MediaSourceInfo;
    use ferrofin_model::entities::MediaStreamType;
    use ferrofin_model::entities_media::MediaStream;
    use ferrofin_traits::media_encoding::TranscodingJobType;

    fn job() -> EncodingJobInfo {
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
            output_file_path: String::new(),
            input_container: None,
            is_input_video: true,
            subtitle_delivery_method: SubtitleDeliveryMethod::Encode,
            trimmed_subtitle_path: None,
            transcode_reasons: ferrofin_model::session::TranscodeReasons::empty(),
            run_time_ticks: Some(1),
            transcoding_type: TranscodingJobType::Hls,
            supported_video_codecs: Vec::new(),
            supported_audio_codecs: Vec::new(),
            supported_subtitle_codecs: Vec::new(),
            segment_length_secs: 3,
            wait_for_path: None,
            segment_container: None,
            play_session_id: None,
            device_id: None,
        }
    }

    fn video(width: i32, height: i32) -> MediaStream {
        MediaStream {
            codec: Some("h264".to_owned()),
            stream_type: MediaStreamType::Video,
            width: Some(width),
            height: Some(height),
            average_frame_rate: Some(23.976),
            real_frame_rate: Some(24.0),
            ..MediaStream::default()
        }
    }

    #[test]
    fn actual_output_audio_codec_follows_copy() {
        let mut j = job();
        assert_eq!(j.actual_output_audio_codec(), None);
        j.audio_stream = Some(MediaStream {
            codec: Some("flac".to_owned()),
            stream_type: MediaStreamType::Audio,
            ..MediaStream::default()
        });
        j.output_audio_codec = Some("aac".to_owned());
        assert_eq!(j.actual_output_audio_codec(), Some("aac"));
        j.output_audio_codec = Some("copy".to_owned());
        assert_eq!(j.actual_output_audio_codec(), Some("flac"));
    }

    #[test]
    fn segmented_live_stream_needs_unknown_runtime_and_non_progressive() {
        let mut j = job();
        assert!(!j.is_segmented_live_stream());
        j.run_time_ticks = None;
        assert!(j.is_segmented_live_stream());
        j.transcoding_type = TranscodingJobType::Progressive;
        assert!(!j.is_segmented_live_stream());
    }

    #[test]
    fn output_dimensions_resize_by_request_bounds() {
        let mut j = job();
        j.video_stream = Some(video(1920, 1080));
        // No bounds: the source size.
        assert_eq!(
            (j.output_width(), j.output_height()),
            (Some(1920), Some(1080))
        );
        // MaxWidth bounds preserve the aspect ratio.
        j.base_request.max_width = Some(1280);
        assert_eq!(
            (j.output_width(), j.output_height()),
            (Some(1280), Some(720))
        );
        // The fixture: 320x240 under MaxWidth=320 is unchanged.
        j.video_stream = Some(video(320, 240));
        j.base_request.max_width = Some(320);
        assert_eq!(
            (j.output_width(), j.output_height()),
            (Some(320), Some(240))
        );
        // No source dimensions on a video request: the requested bound.
        j.video_stream = Some(MediaStream {
            stream_type: MediaStreamType::Video,
            ..MediaStream::default()
        });
        j.base_request.max_width = Some(640);
        j.base_request.height = Some(360);
        assert_eq!(
            (j.output_width(), j.output_height()),
            (Some(640), Some(360))
        );
        // An audio request has no output size.
        j.is_input_video = false;
        assert_eq!((j.output_width(), j.output_height()), (None, None));
    }

    /// A portrait phone video, stored 1920x1080 and rotated by 90 degrees, is
    /// sized as it is displayed and encoded: 1080x1920, bounded as such.
    #[rstest::rstest]
    #[case::no_bounds(None, None, (1080, 1920))]
    #[case::max_width(Some(720), None, (720, 1280))]
    #[case::pinned_to_the_displayed_size(Some(1080), Some(1920), (1080, 1920))]
    fn a_rotated_source_is_sized_as_displayed(
        #[case] max_width: Option<i32>,
        #[case] max_height: Option<i32>,
        #[case] expected: (i32, i32),
    ) {
        for rotation in [90, -90] {
            let mut j = job();
            j.video_stream = Some(MediaStream {
                rotation: Some(rotation),
                ..video(1920, 1080)
            });
            j.base_request.max_width = max_width;
            j.base_request.max_height = max_height;
            assert_eq!(
                (j.output_width(), j.output_height()),
                (Some(expected.0), Some(expected.1)),
                "{rotation}"
            );
        }
    }

    #[test]
    fn target_framerate_copies_source_else_request() {
        let mut j = job();
        j.video_stream = Some(video(320, 240));
        j.output_video_codec = Some("h264".to_owned());
        // Re-encode with no requested framerate: none.
        assert_eq!(j.target_framerate(), None);
        j.base_request.framerate = Some(30.0);
        assert_eq!(j.target_framerate(), Some(30.0));
        j.base_request.max_framerate = Some(25.0);
        assert_eq!(j.target_framerate(), Some(25.0));
        // Copy (or static): the source reference framerate (average first).
        j.output_video_codec = Some("copy".to_owned());
        assert_eq!(j.target_framerate(), Some(23.976));
        j.output_video_codec = Some("h264".to_owned());
        j.base_request.is_static = true;
        assert_eq!(j.target_framerate(), Some(23.976));
    }
}

#[cfg(test)]
mod display_names_tests {
    use super::TranscodeDisplayNames;

    #[test]
    fn label_composes_library_series_and_item() {
        let full = TranscodeDisplayNames {
            item_name: Some("Pilot".to_owned()),
            series_name: Some("Archer".to_owned()),
            library_name: Some("Shows".to_owned()),
        };
        assert_eq!(full.label(), "Shows / Archer - Pilot");

        let movie = TranscodeDisplayNames {
            item_name: Some("Heat".to_owned()),
            library_name: Some("Movies".to_owned()),
            ..TranscodeDisplayNames::default()
        };
        assert_eq!(movie.label(), "Movies / Heat");

        let bare = TranscodeDisplayNames {
            item_name: Some("Heat".to_owned()),
            ..TranscodeDisplayNames::default()
        };
        assert_eq!(bare.label(), "Heat");
        assert_eq!(TranscodeDisplayNames::default().label(), "");
    }
}
