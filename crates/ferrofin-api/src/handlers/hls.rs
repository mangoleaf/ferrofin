//! `DynamicHlsController` + `HlsSegmentController` + the transcode branches of
//! `VideosController` / `UniversalAudioController` — the live HLS/transcode routes.
//!
//! These wire the now-real transcode runtime + `ferrofin-hls` playlist generator to
//! the HTTP surface, entirely through the `HlsStreamManager` seam
//! (`ferrofin-traits`). The heavyweight `StreamState`/arg-building/ffmpeg-spawn
//! machinery lives in the implementation crate (`ferrofin-mediaencoding`); every
//! handler here only:
//!
//! 1. parses the request's route + query into an [`HlsStreamRequest`], and
//! 2. calls the seam and serves the result — either a playlist string (with the
//!    HLS `application/vnd.apple.mpegurl` content type) or a [`ServedFile`] streamed from
//!    the transcode cache with its resolved MIME type.
//!
//! Routes ported:
//! - `GET|HEAD /Videos/{itemId}/master.m3u8`, `GET /Videos/{itemId}/main.m3u8`,
//!   `GET /Videos/{itemId}/live.m3u8`
//! - `GET|HEAD /Audio/{itemId}/master.m3u8`, `GET /Audio/{itemId}/main.m3u8`
//! - the dynamic segment routes `hls1/{playlistId}/{segmentId}.{container}`
//!   (video + audio)
//! - the legacy `HlsSegmentController` routes
//!   (`Videos/{id}/hls/{playlist}/{segment}.{ext}`,
//!   `Videos/{id}/hls/{playlist}/stream.m3u8`,
//!   `Audio/{id}/hls/{segment}/stream.{aac,mp3}`)
//! - `DELETE /Videos/ActiveEncodings` (stop an encoding)
//! - `GET /Videos/{videoId}/{mediaSourceId}/Attachments/{index}` (attachment serve)
//!
//! The transcode branch of `/Videos|Audio/{id}/stream[.{container}]` and
//! `/Audio/{id}/universal` is folded into the direct-play handlers
//! (`videos`/`audio`), which call `HlsStreamManager::transcode_stream` for a
//! request that is not `Static=true`, a static video request for a disc
//! folder, and a universal request with no direct-playable source.

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRequestParts, RawQuery, Request, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::media_encoding::{HlsStreamRequest, ServedFile};
use ferrofin_util::invariant_float;
use uuid::Uuid;

use crate::auth::RequireAuth;
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{
    DotnetGuid, Path, ProblemDetails, Query, RequiredRouteString, RouteParameter, StreamPattern,
    blank_route_values, pattern_complaint, route_container_complaint, validation_failure,
};
use crate::handlers::query_parse::parse_dotnet_int;
use crate::handlers::streaming::{opened_file_response, require_streamable_item};
use crate::state::AppState;

/// The MIME type for an HLS playlist (`.m3u8`), matching Jellyfin's
/// `MimeTypes.GetMimeType("playlist.m3u8")`.
// Jellyfin's own `MimeTypes` table has `.m3u8` only in its reverse (mime → extension)
// map, so `GetMimeType("playlist.m3u8")` falls through to the `MimeTypes` NuGet
// package's mime-db lookup: `application/vnd.apple.mpegurl`. (The vendored OpenAPI
// still advertises `application/x-mpegURL` — that is the attribute, not the runtime.)
const HLS_PLAYLIST_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";

/// Binds only the CPU-limit query as ASP.NET's nullable `Int32` converter does.
/// Empty/whitespace input is absent; nonempty input is trimmed before numeric
/// conversion. `BaseNumberConverter` also accepts #, 0x and &h hexadecimal forms.
fn optional_cpu_core_limit<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = <Option<String> as serde::Deserialize>::deserialize(deserializer)?;
    let Some(value) = raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let hex = value.strip_prefix('#').or_else(|| {
        value
            .get(..2)
            .filter(|prefix| prefix.eq_ignore_ascii_case("0x") || prefix.eq_ignore_ascii_case("&h"))
            .and_then(|_| value.get(2..))
    });
    if let Some(hex) = hex {
        // Convert.ToInt32(base16) permits one plus before an optional 0x, and
        // interprets the full unsigned bit pattern as a signed 32-bit value.
        let digits = hex.trim_prefix('+');
        let digits = digits
            .strip_prefix("0x")
            .or_else(|| digits.strip_prefix("0X"))
            .unwrap_or(digits);
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(serde::de::Error::custom("invalid CPU core limit"));
        }
        return u32::from_str_radix(digits, 16)
            .map(|bits| Some(i32::from_be_bytes(bits.to_be_bytes())))
            .map_err(serde::de::Error::custom);
    }
    // NumberStyles.Integer retains the framework's trailing-NUL compatibility.
    value
        .trim_end_matches('\0')
        .trim_end_matches(|character| matches!(character, ' ' | '\t'..='\r'))
        .parse()
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// Jellyfin's registered NullableEnumModelBinder uses EnumConverter, retaining
/// undefined Int32 values and comma combinations; FormatException leaves null.
///
/// Returns `value`'s number over the enum's `members` (name, value), ignoring
/// case, or [`None`] where the binder leaves the parameter null.
pub(crate) fn nullable_enum_value(value: &str, members: &[(&str, i32)]) -> Option<i32> {
    value.split(',').try_fold(0_i32, |bits, part| {
        let named = part.trim();
        let number = match members
            .iter()
            .find(|(name, _)| named.eq_ignore_ascii_case(name))
        {
            Some(&(_, number)) => number,
            None => part
                .trim_start()
                .trim_end_matches('\0')
                .trim_end_matches(|character| matches!(character, ' ' | '\t'..='\r'))
                .parse::<i32>()
                .ok()?,
        };
        Some(bits | number)
    })
}

/// Binds a nullable `EncodingContext` ([`nullable_enum_value`]).
fn optional_encoding_context<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ferrofin_model::dlna::EncodingContext>, D::Error> {
    use ferrofin_model::dlna::EncodingContext;
    use serde::Deserialize as _;
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value
        .and_then(|value| nullable_enum_value(&value, &[("Streaming", 0), ("Static", 1)]))
        .map(|number| match number {
            0 => EncodingContext::Streaming,
            1 => EncodingContext::Static,
            number => EncodingContext::Unrecognized(number),
        }))
}

/// The `?static` / segment-shaping query parameters common to every HLS route.
///
/// Only the fields the software transcode path consumes are captured; the full
/// device-profile/codec/bitrate matrix the C# DTO accepts is resolved from server
/// defaults inside the [`HlsStreamManager`] implementation. Unknown parameters are
/// ignored here but preserved verbatim in the raw query string (see
/// [`build_request`]).
///
/// Keys bind ignoring case ([`crate::extract::Query`]): the PlaybackInfo-
/// negotiated `TranscodingUrl` (built by `StreamInfo::to_url`) uses PascalCase
/// parameters and the contract spells the caps `videoBitRate`/`audioBitRate`,
/// and every spelling must reach its field or the master-playlist request
/// silently drops the negotiated limits.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct HlsQuery {
    /// The legacy `;`-separated options ([`apply_params`]).
    #[serde(default)]
    params: Option<String>,
    /// The pinned media source id, if any.
    #[serde(default)]
    media_source_id: Option<String>,
    /// The open live stream to transcode, when the client opened one.
    #[serde(default)]
    live_stream_id: Option<String>,
    /// The playback-session id this stream belongs to.
    #[serde(default)]
    play_session_id: Option<String>,
    /// The requesting device id (kill/keep-alive scope).
    #[serde(default)]
    device_id: Option<String>,
    /// The desired segment container (`ts`/`mp4`).
    #[serde(default)]
    segment_container: Option<String>,
    /// Progressive output container (stream.{container} or Container query).
    #[serde(default)]
    container: Option<String>,
    /// Explicit streaming/static muxing context.
    #[serde(default, deserialize_with = "optional_encoding_context")]
    context: Option<ferrofin_model::dlna::EncodingContext>,
    /// The desired segment length in seconds.
    #[serde(default)]
    segment_length: Option<i32>,
    /// Segment position and duration supplied by the generated playlist URL.
    #[serde(default)]
    runtime_ticks: i64,
    #[serde(default)]
    actual_segment_length_ticks: i64,
    /// The resume offset in ticks; starts the fMP4 init transcode at the resume
    /// segment so the cached init matches the seek-offset segments (avoids the
    /// resume spinner). Baked into playlist init/segment URLs on a resume.
    #[serde(default)]
    start_time_ticks: Option<i64>,
    /// The desired output audio codec.
    #[serde(default)]
    audio_codec: Option<String>,
    /// The desired output video codec.
    #[serde(default)]
    video_codec: Option<String>,
    /// The transcoding profile's max audio channels (drives the `-ac` downmix).
    #[serde(default)]
    transcoding_max_audio_channels: Option<i32>,
    /// The requested output audio channels (`audioChannels`).
    #[serde(default)]
    audio_channels: Option<i32>,
    /// The maximum output audio channels (`maxAudioChannels`).
    #[serde(default)]
    max_audio_channels: Option<i32>,
    /// The maximum output audio bit depth (`maxAudioBitDepth`).
    #[serde(default)]
    max_audio_bit_depth: Option<i32>,
    /// The maximum reference-frame count (`maxRefFrames`).
    #[serde(default)]
    max_ref_frames: Option<i32>,
    /// The maximum output video bit depth (`maxVideoBitDepth`).
    #[serde(default)]
    max_video_bit_depth: Option<i32>,
    /// Whether the input is force-deinterlaced (`deInterlace`).
    #[serde(default)]
    de_interlace: Option<bool>,
    /// The audio track to transcode (`audioStreamIndex`, a media-stream index).
    #[serde(default)]
    audio_stream_index: Option<i32>,
    /// The video track to transcode (`videoStreamIndex`, a media-stream index).
    #[serde(default)]
    video_stream_index: Option<i32>,
    /// The requested output audio sample rate (`audioSampleRate`).
    #[serde(default)]
    audio_sample_rate: Option<i32>,
    /// The negotiated video bitrate cap in bit/s (`-maxrate` + downscale).
    ///
    /// The contract (and every Jellyfin client) spells this `videoBitRate`
    /// (capital `R`, `DynamicHlsController`'s `int? videoBitRate`), while the
    /// PlaybackInfo `TranscodingUrl` emits `VideoBitrate`; both reach this field
    /// because keys bind ignoring case. Dropping the contract form once lost the
    /// negotiated cap (no `-maxrate`/`-bufsize`, and a source-bitrate BANDWIDTH
    /// in the master). Named as the contract names it, the key a 400 files its
    /// complaint under.
    #[serde(default, rename = "videoBitRate")]
    video_bitrate: Option<i32>,
    /// The negotiated audio bitrate cap in bit/s (`audioBitRate` in the
    /// contract; see [`Self::video_bitrate`] for the spellings).
    #[serde(default, rename = "audioBitRate")]
    audio_bitrate: Option<i32>,
    /// The client's overall bitrate cap; the audio routes encode to it when
    /// no `audioBitRate` is given ([`build_audio_request`]).
    #[serde(default)]
    max_streaming_bitrate: Option<i32>,
    /// The per-request encoding thread limit, overriding EncodingThreadCount.
    #[serde(default, deserialize_with = "optional_cpu_core_limit")]
    cpu_core_limit: Option<i32>,
    /// The maximum output width in pixels (bounds the scale filter).
    #[serde(default)]
    max_width: Option<i32>,
    /// The maximum output height in pixels.
    #[serde(default)]
    max_height: Option<i32>,
    /// The maximum output framerate.
    #[serde(default)]
    max_framerate: Option<f32>,
    /// Whether `-c:v copy` is permitted (PlaybackInfo appends `false` when the
    /// client forbade it).
    #[serde(default)]
    allow_video_stream_copy: Option<bool>,
    /// Whether `-c:a copy` is permitted.
    #[serde(default)]
    allow_audio_stream_copy: Option<bool>,
    /// Whether an audio stream that fits the request may be copied
    /// (`enableAutoStreamCopy`, default `true`).
    #[serde(default)]
    enable_auto_stream_copy: Option<bool>,
    /// Whether an H.264 video that is not in AVC form is re-encoded.
    #[serde(default)]
    require_avc: Option<bool>,
    /// Whether an anamorphic video is re-encoded.
    #[serde(default)]
    require_non_anamorphic: Option<bool>,
    /// Whether a progressive video keeps the source's timestamps.
    #[serde(default)]
    copy_timestamps: Option<bool>,
    /// Whether a progressive MPEG-TS video is written with M2TS packets
    /// (`enableMpegtsM2TsMode`).
    #[serde(default, rename = "enableMpegtsM2TsMode")]
    enable_mpegts_m2ts_mode: Option<bool>,
    /// Whether the audio may be encoded VBR (`enableAudioVbrEncoding`).
    #[serde(default)]
    enable_audio_vbr_encoding: Option<bool>,
    /// Whether the client asked for a static (direct) stream.
    #[serde(default, rename = "static")]
    is_static: Option<bool>,
    /// The requested video profile (the `CODECS` profile byte of a re-encode).
    #[serde(default)]
    profile: Option<String>,
    /// The requested video level (the `CODECS` level of a re-encode).
    #[serde(default)]
    level: Option<String>,
    /// The requested output framerate.
    #[serde(default)]
    framerate: Option<f32>,
    /// The requested fixed output width.
    #[serde(default)]
    width: Option<i32>,
    /// The requested fixed output height.
    #[serde(default)]
    height: Option<i32>,
    /// The minimum segment count a live playlist waits for before serving.
    #[serde(default)]
    min_segments: Option<i32>,
    /// The subtitle stream to deliver or burn in.
    #[serde(default)]
    subtitle_stream_index: Option<i32>,
    /// The negotiated subtitle delivery method name.
    #[serde(default)]
    subtitle_method: Option<String>,
    /// The subtitle codecs an embedded subtitle may be written as (`subtitleCodec`).
    #[serde(default)]
    subtitle_codec: Option<String>,
    /// Whether the subtitle is burned into any transcoded video
    /// (`alwaysBurnInSubtitleWhenTranscoding`, default `false`).
    #[serde(default)]
    always_burn_in_subtitle_when_transcoding: Option<bool>,
    /// The client's transcode reasons (forwarded into the master's variant URL).
    #[serde(default)]
    transcode_reasons: Option<String>,
    /// Whether text subtitles are listed as a group in the master playlist
    /// (route-specific default: `false` for `master.m3u8`, `true` for `live.m3u8`).
    #[serde(default)]
    enable_subtitles_in_manifest: Option<bool>,
    /// Whether the master playlist adds two lower-bitrate variants (default `false`).
    #[serde(default)]
    enable_adaptive_bitrate_streaming: Option<bool>,
    /// Whether the master playlist lists trickplay image playlists (default `true`).
    #[serde(default)]
    enable_trickplay: Option<bool>,
}

/// The per-request context the HLS seam needs beyond the query: the session
/// token (embedded as `ApiKey` in master-playlist subtitle/trickplay URIs) and
/// whether the peer is on the local network (disables adaptive variants).
///
/// Port of what `DynamicHlsHelper` reads off `HttpContext` (`User.GetToken()`,
/// `GetNormalizedRemoteIP()` → `INetworkManager.IsInLocalNetwork`).
#[derive(Debug, Default)]
struct HlsRequestContext {
    /// The access token presented by the request, if any.
    api_key: Option<String>,
    /// Trusted policy snapshot from authorization, including on segment requests.
    playback_permissions: Option<ferrofin_traits::library::PlaybackPermissions>,
    /// The authenticated user, for the transcode manager's per-user cap.
    user_id: Option<Uuid>,
    /// Whether the client is on the local network: `GetNormalizedRemoteIP()`
    /// (the client behind any known proxy) judged by
    /// `INetworkManager.IsInLocalNetwork` (the configured LAN subnets). A
    /// connection with no peer address (tests) is not local, the
    /// conservative answer.
    is_in_local_network: bool,
    /// The route's default for `enableSubtitlesInManifest` when the query omits
    /// it: `false` on the master routes, `true` on `live.m3u8` (upstream's
    /// per-DTO defaults).
    subtitles_in_manifest_default: bool,
    /// The request's `User-Agent` header (`StreamState.UserAgent`).
    user_agent: Option<String>,
}

impl HlsRequestContext {
    /// Reads the token, the client's locality and its user agent off the
    /// request parts.
    fn from_parts(
        state: &AppState,
        auth: &ferrofin_traits::options::AuthorizationInfo,
        parts: &axum::http::request::Parts,
        subtitles_in_manifest_default: bool,
    ) -> Self {
        Self {
            user_agent: parts
                .headers
                .get(header::USER_AGENT)
                .and_then(crate::auth::header_text)
                .map(str::to_owned),
            ..Self::from_extensions(
                state,
                auth,
                &parts.extensions,
                &parts.headers,
                subtitles_in_manifest_default,
            )
        }
    }

    /// Reads the token and the client's locality off the request extensions
    /// and headers.
    fn from_extensions(
        state: &AppState,
        auth: &ferrofin_traits::options::AuthorizationInfo,
        extensions: &axum::http::Extensions,
        headers: &axum::http::HeaderMap,
        subtitles_in_manifest_default: bool,
    ) -> Self {
        Self {
            api_key: auth.token.as_ref().map(|t| t.expose().to_owned()),
            playback_permissions: auth.user_policy.as_deref().map(Into::into),
            user_id: auth_user_id(auth),
            // The peer is inserted by the server's `with_connect_info`; it is
            // absent only in tests.
            is_in_local_network: extensions
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .is_some()
                && state.is_in_local_network(state.client_address_of(extensions, headers)),
            subtitles_in_manifest_default,
            user_agent: None,
        }
    }
}

/// The authenticated caller's user id; `None` for a userless API key.
fn auth_user_id(auth: &ferrofin_traits::options::AuthorizationInfo) -> Option<Uuid> {
    Some(auth.user_id()).filter(|id| !id.is_nil())
}

/// Builds an [`HlsStreamRequest`] for `item_id` from the parsed query, the raw
/// query string (forwarded verbatim into generated segment URLs), and the
/// request context (token + peer locality).
fn build_request(
    item_id: Uuid,
    query: HlsQuery,
    raw_query: Option<String>,
    ctx: HlsRequestContext,
) -> HlsStreamRequest {
    // Prefix the raw query with '?' so it slots straight into a playlist URL, as
    // the C# `Request.QueryString` does; an empty query stays empty.
    let query_string = match raw_query {
        Some(q) if !q.is_empty() => format!("?{q}"),
        _ => String::new(),
    };
    // The struct update stays even while every field is named: the request
    // DTO is still growing, and a missed field must take its DTO default
    // rather than break the build.
    #[allow(clippy::needless_update, reason = "room for the growing request DTO")]
    HlsStreamRequest {
        item_id,
        params: query.params,
        media_source_id: query.media_source_id,
        live_stream_id: query.live_stream_id,
        play_session_id: query.play_session_id,
        device_id: query.device_id,
        segment_container: query.segment_container,
        output_container: query.container,
        context: query.context,
        segment_length: query.segment_length,
        user_agent: ctx.user_agent,
        current_runtime_ticks: query.runtime_ticks,
        actual_segment_length_ticks: query.actual_segment_length_ticks,
        audio_codec: query.audio_codec,
        video_codec: query.video_codec,
        transcoding_max_audio_channels: query.transcoding_max_audio_channels,
        audio_channels: query.audio_channels,
        max_audio_channels: query.max_audio_channels,
        max_audio_bit_depth: query.max_audio_bit_depth,
        max_ref_frames: query.max_ref_frames,
        max_video_bit_depth: query.max_video_bit_depth,
        deinterlace: query.de_interlace.unwrap_or(false),
        audio_stream_index: query.audio_stream_index,
        video_stream_index: query.video_stream_index,
        audio_sample_rate: query.audio_sample_rate,
        video_bitrate: query.video_bitrate,
        audio_bitrate: query.audio_bitrate,
        cpu_core_limit: query.cpu_core_limit,
        max_width: query.max_width,
        max_height: query.max_height,
        max_framerate: query.max_framerate,
        allow_video_stream_copy: query.allow_video_stream_copy.unwrap_or(true),
        allow_audio_stream_copy: query.allow_audio_stream_copy.unwrap_or(true),
        enable_auto_stream_copy: query.enable_auto_stream_copy.unwrap_or(true),
        require_avc: query.require_avc.unwrap_or(false),
        require_non_anamorphic: query.require_non_anamorphic.unwrap_or(false),
        copy_timestamps: query.copy_timestamps.unwrap_or(false),
        enable_mpegts_m2ts_mode: query.enable_mpegts_m2ts_mode.unwrap_or(false),
        enable_audio_vbr_encoding: query.enable_audio_vbr_encoding.unwrap_or(true),
        is_static: query.is_static.unwrap_or(false),
        start_time_ticks: query.start_time_ticks,
        profile: query.profile,
        level: query.level,
        framerate: query.framerate,
        width: query.width,
        height: query.height,
        min_segments: query.min_segments,
        subtitle_stream_index: query.subtitle_stream_index,
        subtitle_method: query.subtitle_method,
        subtitle_codec: query.subtitle_codec,
        always_burn_in_subtitle_when_transcoding: query
            .always_burn_in_subtitle_when_transcoding
            .unwrap_or(false),
        transcode_reasons: query.transcode_reasons,
        enable_subtitles_in_manifest: query
            .enable_subtitles_in_manifest
            .unwrap_or(ctx.subtitles_in_manifest_default),
        enable_adaptive_bitrate_streaming: query.enable_adaptive_bitrate_streaming.unwrap_or(false),
        enable_trickplay: query.enable_trickplay.unwrap_or(true),
        api_key: ctx.api_key,
        playback_permissions: ctx.playback_permissions,
        user_id: ctx.user_id,
        is_in_local_network: ctx.is_in_local_network,
        query_string,
        // Fields this route does not read keep their DTO defaults.
        ..HlsStreamRequest::default()
    }
}

/// [`build_request`] for the audio HLS routes (`GetMasterHlsAudioPlaylist`,
/// `GetVariantHlsAudioPlaylist`, `GetHlsAudioSegment`), which encode to
/// `audioBitRate ?? maxStreamingBitrate`. The universal-audio HLS branch hands
/// its client's cap on through these routes' query string.
fn build_audio_request(
    item_id: Uuid,
    mut query: HlsQuery,
    raw_query: Option<String>,
    ctx: HlsRequestContext,
) -> HlsStreamRequest {
    query.audio_bitrate = query.audio_bitrate.or(query.max_streaming_bitrate);
    build_request(item_id, query, raw_query, ctx)
}

/// Port of `StreamingHelpers.ParseParams`: puts the values of the legacy
/// `params` key into the fields its `;`-separated positions name, over what the
/// request's own parameters set; a blank position leaves its field alone, and
/// an audio request ignores the video-only ones.
///
/// Runs after [`stream_pattern_failures`], which reads the parameters as sent,
/// and before anything uses the request: the item and version check, the source
/// lookup and the plan then read these values as they read the named ones. A
/// codec, profile or level outside its [`StreamPattern`] is dropped, and a
/// number that does not parse is a `400`.
///
/// Positions 0, 19, 21, 23 and 28 (the profile id, cabac, `api_key`, the item
/// id and the tag) select nothing upstream either.
pub(crate) fn apply_params(req: &mut HlsStreamRequest, is_audio: bool) -> Result<(), ApiError> {
    fn number<T>(value: &str, parse: fn(&str) -> Option<T>) -> Result<Option<T>, ApiError> {
        parse(value).map(Some).ok_or_else(|| {
            ServiceError::invalid_input(format!("The value '{value}' is not valid for params."))
                .into()
        })
    }
    let Some(params) = req.params.take() else {
        return Ok(());
    };
    let is_video = !is_audio;
    for (position, value) in params.split(';').enumerate() {
        if value.trim().is_empty() {
            continue;
        }
        let text = || Some(value.to_owned());
        let is_true = || value.eq_ignore_ascii_case("true");
        let is_codec = || StreamPattern::Container.matches(value);
        match position {
            1 => req.device_id = text(),
            2 => req.media_source_id = text(),
            3 => req.is_static = is_true(),
            4 if is_video && is_codec() => req.video_codec = text(),
            5 if is_codec() => req.audio_codec = text(),
            6 if is_video => req.audio_stream_index = number(value, parse_dotnet_int)?,
            7 if is_video => req.subtitle_stream_index = number(value, parse_dotnet_int)?,
            8 if is_video => req.video_bitrate = number(value, parse_dotnet_int)?,
            9 => req.audio_bitrate = number(value, parse_dotnet_int)?,
            10 => req.max_audio_channels = number(value, parse_dotnet_int)?,
            11 if is_video => req.max_framerate = number(value, invariant_float::parse)?,
            12 if is_video => req.max_width = number(value, parse_dotnet_int)?,
            13 if is_video => req.max_height = number(value, parse_dotnet_int)?,
            14 => req.start_time_ticks = number(value, parse_dotnet_int)?,
            15 if is_video && StreamPattern::Level.matches(value) => req.level = text(),
            16 if is_video => req.max_ref_frames = number(value, parse_dotnet_int)?,
            17 if is_video => req.max_video_bit_depth = number(value, parse_dotnet_int)?,
            18 if is_video && is_codec() => req.profile = text(),
            20 => req.play_session_id = text(),
            22 => req.live_stream_id = text(),
            24 if is_video => req.copy_timestamps = is_true(),
            25 if is_video => {
                if let Some(method) = subtitle_method_name(value) {
                    req.subtitle_method = Some(method.to_owned());
                }
            }
            26 => req.transcoding_max_audio_channels = number(value, parse_dotnet_int)?,
            27 if is_video => req.enable_subtitles_in_manifest = is_true(),
            29 if is_video => req.require_avc = is_true(),
            30 if is_codec() => req.subtitle_codec = text(),
            31 if is_video => req.require_non_anamorphic = is_true(),
            32 if is_video => req.deinterlace = is_true(),
            // Names alone: the master playlist writes them into a URL as they are.
            33 if value.chars().all(|c| c.is_ascii_alphanumeric() || c == ',') => {
                req.transcode_reasons = text();
            }
            _ => {}
        }
    }
    Ok(())
}

/// The `SubtitleDeliveryMethod` member `value` is, by its exact name or its
/// number, as `Enum.TryParse` reads one.
fn subtitle_method_name(value: &str) -> Option<&'static str> {
    const NAMES: [&str; 5] = ["Encode", "Embed", "External", "Hls", "Drop"];
    let name = NAMES.into_iter().find(|name| *name == value.trim());
    name.or_else(|| NAMES.get(parse_dotnet_int::<usize>(value)?).copied())
}

/// The [`pattern_complaint`]s about the `[RegularExpression]` parameters of a
/// `DynamicHlsController` action or a `/Videos|Audio/{itemId}/stream[.{container}]`
/// one: `segmentContainer`, `audioCodec`, `level`, `videoCodec` and
/// `subtitleCodec` on each, and a `container` query where the action declares
/// one (the bare stream routes, the live playlist). A route `{container}` is
/// [`route_container_failures`]'s, which passes `None` here; only
/// [`transcode_stream_fallback`]'s second check reads it again. The master and
/// variant playlists declare none, so they pass `None` and leave a `container`
/// query unread, as upstream does.
fn stream_pattern_complaints<'a>(
    request: &'a HlsStreamRequest,
    container: Option<&'a str>,
) -> impl Iterator<Item = (String, String)> + 'a {
    use StreamPattern::{Container, Level};
    [
        ("container", container, Container),
        (
            "segmentContainer",
            request.segment_container.as_deref(),
            Container,
        ),
        ("audioCodec", request.audio_codec.as_deref(), Container),
        ("level", request.level.as_deref(), Level),
        ("videoCodec", request.video_codec.as_deref(), Container),
        (
            "subtitleCodec",
            request.subtitle_codec.as_deref(),
            Container,
        ),
    ]
    .into_iter()
    .filter_map(|(name, value, pattern)| pattern_complaint(name, value, pattern))
}

/// The model-state `400` for [`stream_pattern_complaints`]; `None` when each
/// value passes. Shared with the `videos` and `audio` stream handlers.
pub(crate) fn stream_pattern_failures(
    request: &HlsStreamRequest,
    container: Option<&str>,
) -> Option<Response> {
    validation_failure(stream_pattern_complaints(request, container))
}

/// [`stream_pattern_failures`] for an action whose `container` is a route
/// value (`stream.{container}`, a segment's `{container}`): the
/// [`route_container_complaint`] about it, filed beside the other parameters'
/// in one body. Shared with the `videos` and `audio` stream handlers.
pub(crate) fn route_container_failures(
    request: &HlsStreamRequest,
    container: Option<&str>,
) -> Option<Response> {
    validation_failure(
        container
            .and_then(route_container_complaint)
            .into_iter()
            .chain(stream_pattern_complaints(request, None)),
    )
}

/// [`route_container_failures`] for an `hls1` segment, whose `{container}` is
/// the text after the last `.` of `{segmentId}.{container}`, as ASP.NET
/// splits it.
fn segment_pattern_failures(request: &HlsStreamRequest, segment_id: &str) -> Option<Response> {
    // Either half empty is no match for upstream's route (its 404), so there is
    // no container to check; the `{segmentId}` binding itself is not ported.
    let container = segment_id
        .rsplit_once('.')
        .filter(|(id, container)| !id.is_empty() && !container.is_empty())
        .map(|(_, container)| container);
    route_container_failures(request, container)
}

/// Serves the transcode branch of a direct-play stream route.
///
/// The `/Videos|Audio/{id}/stream[.{container}]` and `/Audio/{id}/universal`
/// routes serve `Static=true` requests directly; this runs their
/// progressive-transcode branch (`VideosController.GetVideoStream` /
/// `AudioHelper.GetAudioStream` / `UniversalAudioController` transcode path)
/// for everything else, via
/// [`HlsStreamManager::transcode_stream`]. Shared by `videos` and `audio` so the
/// fallback is not duplicated.
///
/// `is_audio` selects the audio transcode path. The caller passes the already
/// axum-extracted `HlsQuery` (the direct-play handlers extract it) so this needs
/// no extra query parser.
///
/// Everything that starts ffmpeg on these routes comes through here, the static
/// disc-folder request included, so a `GET` must carry a caller: a request with
/// no user and no API key is `401`, and the default policy runs as it does on
/// the HLS routes (disabled account, remote access, access schedule). This
/// diverges from upstream on purpose, whose stream actions are anonymous; a
/// `HEAD` is answered before ffmpeg starts and stays anonymous, as do static
/// reads, which never come here.
pub(crate) async fn transcode_stream_fallback(
    state: &AppState,
    item_id: Uuid,
    is_audio: bool,
    query: HlsStreamRequest,
    request: Request,
) -> Result<Response, ApiError> {
    let mut req = query;
    req.item_id = item_id;
    // The handlers refused these already; the request reaching ffmpeg is checked again.
    if let Some(rejection) = stream_pattern_failures(&req, req.output_container.as_deref()) {
        return Ok(rejection);
    }
    req.requested_url = Some(request.uri().path().to_owned());
    req.is_head_request = request.method() == axum::http::Method::HEAD;
    let request = if req.is_head_request {
        request
    } else {
        let (mut parts, body) = request.into_parts();
        RequireAuth::from_request_parts(&mut parts, state).await?;
        Request::from_parts(parts, body)
    };
    let range_start =
        crate::handlers::streaming::one_byte_range(request.headers()).and_then(|(first, _)| first);
    let file = state
        .hls
        .transcode_stream_with_range(&req, is_audio, range_start)
        .await?;
    let progressive_range = file.progressive_range;
    let mut response = if let Some(range) = progressive_range {
        let length = tokio::fs::metadata(&file.path)
            .await
            .map_or(0, |meta| meta.len());
        let available = length.saturating_sub(range.file_offset);
        if available == 0 {
            let total = if range.file_offset > 0 || length > 0 {
                length
            } else {
                range.start
            };
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            if let Ok(value) = header::HeaderValue::from_str(&format!("bytes */{total}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            response.headers_mut().insert(
                header::ACCEPT_RANGES,
                header::HeaderValue::from_static("bytes"),
            );
            response
        } else {
            let mut response = if req.is_head_request {
                Response::new(Body::empty())
            } else {
                crate::handlers::streaming::serve_growing_transcode_range(
                    &file.path,
                    request,
                    file.progress,
                    Some(range),
                )
                .await?
            };
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            let total = range.start.saturating_add(available);
            let end = total.saturating_sub(1);
            if let Ok(value) =
                header::HeaderValue::from_str(&format!("bytes {}-{end}/{total}", range.start))
            {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            response.headers_mut().insert(
                header::ACCEPT_RANGES,
                header::HeaderValue::from_static("bytes"),
            );
            response
        }
    } else if req.is_head_request {
        let mut response = Response::new(Body::empty());
        response.headers_mut().insert(
            header::ACCEPT_RANGES,
            header::HeaderValue::from_static("none"),
        );
        response
    } else {
        let mut response = crate::handlers::streaming::serve_growing_transcode_range(
            &file.path,
            request,
            file.progress,
            None,
        )
        .await?;
        response.headers_mut().insert(
            header::ACCEPT_RANGES,
            header::HeaderValue::from_static("none"),
        );
        response
    };
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_str(&file.content_type).map_err(|error| {
            ApiError::from(ferrofin_traits::error::ServiceError::backend(
                error.to_string(),
            ))
        })?,
    );
    Ok(response)
}

/// Builds an [`HlsStreamRequest`] (public to `videos`/`audio` so their direct-play
/// handlers can hand the parsed transcode query to [`transcode_stream_fallback`]).
pub(crate) fn request_from_query(
    item_id: Uuid,
    query: HlsQueryPub,
    raw_query: Option<String>,
    auth: &ferrofin_traits::options::AuthorizationInfo,
) -> HlsStreamRequest {
    build_request(
        item_id,
        query.0,
        raw_query,
        HlsRequestContext {
            playback_permissions: auth.user_policy.as_deref().map(Into::into),
            user_id: auth_user_id(auth),
            ..HlsRequestContext::default()
        },
    )
}

/// A public wrapper around the crate-private [`HlsQuery`] so `videos`/`audio` can
/// name it in their `Query<…>` extractor without exposing its fields.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct HlsQueryPub(HlsQuery);

/// The base of the requests `UniversalAudioController` builds for its HLS and
/// progressive branches: the caller's token, policy and locality and the raw
/// universal query (the master playlist forwards it into its variant URL), with
/// every streaming field at its DTO default for the caller to fill in. None is
/// read from the universal query, which binds its own parameters.
pub(crate) fn universal_request(
    state: &AppState,
    item_id: Uuid,
    auth: &ferrofin_traits::options::AuthorizationInfo,
    request: &Request,
) -> HlsStreamRequest {
    build_request(
        item_id,
        HlsQuery::default(),
        request.uri().query().map(ToOwned::to_owned),
        HlsRequestContext::from_extensions(
            state,
            auth,
            request.extensions(),
            request.headers(),
            false,
        ),
    )
}

/// Serves `playlist` as the master playlist of a `GET`/`HEAD` (see
/// [`master_playlist_response`]); the universal-audio HLS branch answers with it.
pub(crate) fn universal_master_playlist_response(
    method: &axum::http::Method,
    playlist: String,
) -> Response {
    master_playlist_response(method, playlist)
}

/// Serves a playlist string as an HLS `.m3u8` response.
fn playlist_response(playlist: String) -> Response {
    (
        [(header::CONTENT_TYPE, HLS_PLAYLIST_CONTENT_TYPE)],
        playlist,
    )
        .into_response()
}

/// Streams a [`ServedFile`] from disk with its resolved content type.
///
/// Uses the shared [`serve_static_file`](crate::handlers::streaming::serve_static_file)
/// helper (Range/`HEAD`/`404`), then overrides the `Content-Type` with the MIME
/// type the seam resolved for the file (ffmpeg's segment/playlist extensions).
async fn served_file_response(
    mut file: ServedFile,
    request: Request,
) -> Result<Response, ApiError> {
    let observer = file.progress.take();
    let mut response = if let Some(observer) = observer
        .as_ref()
        .filter(|observer| observer.is_progressive())
    {
        crate::handlers::streaming::serve_growing_transcode(
            &file.path,
            request,
            Some(std::sync::Arc::clone(observer)),
        )
        .await?
    } else {
        let mut response =
            crate::handlers::streaming::serve_static_file(&file.path, request).await?;
        if let Some(observer) = observer {
            let body = std::mem::replace(response.body_mut(), Body::empty());
            *response.body_mut() = crate::handlers::streaming::track_transcode_body(body, observer);
        }
        response
    };
    if let Ok(value) = header::HeaderValue::from_str(&file.content_type) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    Ok(response)
}

use axum::response::IntoResponse;

/// Serves a master playlist the way `DynamicHlsHelper.GetMasterPlaylistInternal`
/// does: `Expires: 0` on every response, and a `HEAD` answers with an empty
/// body under the playlist MIME type (the state is still resolved, so a missing
/// item is still a `404`).
fn master_playlist_response(method: &axum::http::Method, playlist: String) -> Response {
    let body = if method == axum::http::Method::HEAD {
        String::new()
    } else {
        playlist
    };
    let mut response = playlist_response(body);
    response
        .headers_mut()
        .insert(header::EXPIRES, header::HeaderValue::from_static("0"));
    response
}

/// [`require_streamable_item`] for the version an HLS request names.
async fn require_query_item(
    state: &AppState,
    auth: &ferrofin_traits::options::AuthorizationInfo,
    parts: &axum::http::request::Parts,
    request: &HlsStreamRequest,
) -> Result<(), ApiError> {
    require_streamable_item(
        state,
        auth,
        &parts.extensions,
        &parts.headers,
        request.item_id,
        request.media_source_id.as_deref(),
    )
    .await
}

/// `GET|HEAD /Videos/{itemId}/master.m3u8` — the video master playlist.
async fn get_video_master_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<HlsQuery>,
    RawQuery(raw): RawQuery,
    parts: axum::http::request::Parts,
) -> Result<Response, ApiError> {
    let ctx = HlsRequestContext::from_parts(&state, &auth, &parts, false);
    let mut req = build_request(item_id, query, raw, ctx);
    if let Some(rejection) = stream_pattern_failures(&req, None) {
        return Ok(rejection);
    }
    apply_params(&mut req, false)?;
    require_query_item(&state, &auth, &parts, &req).await?;
    let playlist = state.hls.master_playlist(&req, false).await?;
    Ok(master_playlist_response(&parts.method, playlist))
}

/// `GET /Videos/{itemId}/main.m3u8` — the video variant playlist.
async fn get_video_variant_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<HlsQuery>,
    RawQuery(raw): RawQuery,
    parts: axum::http::request::Parts,
) -> Result<Response, ApiError> {
    let ctx = HlsRequestContext::from_parts(&state, &auth, &parts, false);
    let mut req = build_request(item_id, query, raw, ctx);
    if let Some(rejection) = stream_pattern_failures(&req, None) {
        return Ok(rejection);
    }
    apply_params(&mut req, false)?;
    require_query_item(&state, &auth, &parts, &req).await?;
    let playlist = state.hls.variant_playlist(&req, false).await?;
    Ok(playlist_response(playlist))
}

/// `GET /Videos/{itemId}/live.m3u8` — the video live playlist.
async fn get_video_live_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<HlsQuery>,
    RawQuery(raw): RawQuery,
    parts: axum::http::request::Parts,
) -> Result<Response, ApiError> {
    // `GetLiveHlsStream` defaults `EnableSubtitlesInManifest` to true.
    let ctx = HlsRequestContext::from_parts(&state, &auth, &parts, true);
    let mut req = build_request(item_id, query, raw, ctx);
    if let Some(rejection) = stream_pattern_failures(&req, req.output_container.as_deref()) {
        return Ok(rejection);
    }
    apply_params(&mut req, false)?;
    require_query_item(&state, &auth, &parts, &req).await?;
    let playlist = state.hls.live_playlist(&req).await?;
    Ok(playlist_response(playlist))
}

/// `GET|HEAD /Audio/{itemId}/master.m3u8` — the audio master playlist.
async fn get_audio_master_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<HlsQuery>,
    RawQuery(raw): RawQuery,
    parts: axum::http::request::Parts,
) -> Result<Response, ApiError> {
    let ctx = HlsRequestContext::from_parts(&state, &auth, &parts, false);
    let mut req = build_audio_request(item_id, query, raw, ctx);
    if let Some(rejection) = stream_pattern_failures(&req, None) {
        return Ok(rejection);
    }
    apply_params(&mut req, true)?;
    require_query_item(&state, &auth, &parts, &req).await?;
    let playlist = state.hls.master_playlist(&req, true).await?;
    Ok(master_playlist_response(&parts.method, playlist))
}

/// `GET /Audio/{itemId}/main.m3u8` — the audio variant playlist.
async fn get_audio_variant_playlist(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
    Query(query): Query<HlsQuery>,
    RawQuery(raw): RawQuery,
    parts: axum::http::request::Parts,
) -> Result<Response, ApiError> {
    let ctx = HlsRequestContext::from_parts(&state, &auth, &parts, false);
    let mut req = build_audio_request(item_id, query, raw, ctx);
    if let Some(rejection) = stream_pattern_failures(&req, None) {
        return Ok(rejection);
    }
    apply_params(&mut req, true)?;
    require_query_item(&state, &auth, &parts, &req).await?;
    let playlist = state.hls.variant_playlist(&req, true).await?;
    Ok(playlist_response(playlist))
}

/// Parses the axum-captured `{segmentId}` segment into a segment index, as
/// ASP.NET binds the route value `name` ([`bind_route_number`]: trimmed, the
/// hex forms read too), `400` on a bad value. The router registers the route
/// without its `.{container}` literal, so the capture is the whole
/// `{segmentId}.{container}` path segment ([`segment_pattern_failures`] reads
/// the container from it). Shared with the trickplay tile handler
/// (`{index}.jpg`).
///
/// [`bind_route_number`]: crate::query::bind_route_number
pub(super) fn parse_segment_index(segment_id: &str, name: &str) -> Result<i32, ProblemDetails> {
    // The captured value is `<index>.<ext>`, or `<index>` alone; take the
    // leading integer either way.
    let head = segment_id.split('.').next().unwrap_or(segment_id);
    crate::query::bind_route_number(head, name)
}

/// `{playlistId}`, a `[FromRoute, Required] string` of the `hls1` segment
/// routes and the legacy playlist and video segment routes.
struct PlaylistId;

impl RouteParameter for PlaylistId {
    const NAME: &'static str = "playlistId";
}

/// `GET /Videos/{itemId}/hls1/{playlistId}/{segmentId}.{container}` — a video
/// segment. Starts (or reuses) the transcode and serves the segment file.
///
/// Authenticated: C# `DynamicHlsController` carries a class-level `[Authorize]`
/// with no `[AllowAnonymous]`, so the `hls1` segment routes are gated upstream —
/// unlike the legacy `hls` segment routes below, which upstream leaves open with
/// an explicit comment about Chrome omitting the query string. `RequireAuth`
/// accepts the `ApiKey` query parameter (`api_key` only with legacy
/// authorization), which is how players that cannot set an `Authorization`
/// header on a segment URL authenticate.
async fn get_video_hls_segment(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    _: RequiredRouteString<PlaylistId>,
    Path((DotnetGuid(item_id), _, segment_id)): Path<(DotnetGuid, String, String)>,
    Query(query): Query<HlsQuery>,
    RawQuery(raw): RawQuery,
    request: Request,
) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let ctx = HlsRequestContext::from_parts(&state, &auth, &parts, false);
    let mut req = build_request(item_id, query, raw, ctx);
    if let Some(rejection) = segment_pattern_failures(&req, &segment_id) {
        return Ok(rejection);
    }
    apply_params(&mut req, false)?;
    require_query_item(&state, &auth, &parts, &req).await?;
    let index = parse_segment_index(&segment_id, "segmentId")?;
    let request = Request::from_parts(parts, body);
    let file = state.hls.dynamic_segment(&req, index, false).await?;
    served_file_response(file, request).await
}

/// `GET /Audio/{itemId}/hls1/{playlistId}/{segmentId}.{container}` — an audio
/// segment. Authenticated for the same reason as its video sibling above.
async fn get_audio_hls_segment(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    _: RequiredRouteString<PlaylistId>,
    Path((DotnetGuid(item_id), _, segment_id)): Path<(DotnetGuid, String, String)>,
    Query(query): Query<HlsQuery>,
    RawQuery(raw): RawQuery,
    request: Request,
) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let ctx = HlsRequestContext::from_parts(&state, &auth, &parts, false);
    let mut req = build_audio_request(item_id, query, raw, ctx);
    if let Some(rejection) = segment_pattern_failures(&req, &segment_id) {
        return Ok(rejection);
    }
    apply_params(&mut req, true)?;
    require_query_item(&state, &auth, &parts, &req).await?;
    let index = parse_segment_index(&segment_id, "segmentId")?;
    let request = Request::from_parts(parts, body);
    let file = state.hls.dynamic_segment(&req, index, true).await?;
    served_file_response(file, request).await
}

/// The trailing-extension of the request path (e.g. `.ts`, `.mp3`, `.m3u8`).
///
/// The legacy `HlsSegmentController` routes reconstruct the transcode-cache file
/// name as `<captured-id><ext>`, taking `<ext>` from the request path. After path
/// normalization the extension literal is dropped from the route, so it is
/// recovered from the raw URI here.
fn path_extension(uri_path: &str) -> String {
    uri_path
        .rsplit('/')
        .next()
        .and_then(|seg| seg.rfind('.').map(|i| seg[i..].to_owned()))
        .unwrap_or_default()
}

/// A legacy route value as ASP.NET binds it: Kestrel decodes every escape of
/// the path but `%2F`, so an encoded slash stays three literal characters of
/// the file name, inside the transcode folder, where the router here has
/// decoded it.
///
/// shortcut: a lowercase `%2f` comes back uppercase; only a file named with
/// it could tell, and the transcode folder holds none.
fn kestrel_route_value(value: &str) -> String {
    value.replace('/', "%2F")
}

/// `{itemId}` of the legacy `HlsSegmentController` routes, a
/// `[FromRoute, Required] string` the actions never read: a blank one is the
/// binder's `400`, and any other value binds, GUID or not.
struct LegacyItemId;

impl RouteParameter for LegacyItemId {
    const NAME: &'static str = "itemId";
}

/// `{segmentId}` of the legacy audio segment route, a
/// `[FromRoute, Required] string`.
struct LegacySegmentId;

impl RouteParameter for LegacySegmentId {
    const NAME: &'static str = "segmentId";
}

/// `GET /Videos/{itemId}/hls/{playlistId}/{segmentId}.{segmentContainer}` — the
/// legacy video segment serve (`HlsSegmentController.GetHlsVideoSegmentLegacy`).
///
/// Serves the already-produced segment file `<segmentId>.<segmentContainer>`
/// from the transcode cache: `400` for a name that escapes it, `404` when the
/// cache holds no file of `{playlistId}` ("Hls segment not found.") or no such
/// segment. The route captures `{segmentId}.{segmentContainer}` as one segment,
/// split at its last `.` as ASP.NET splits it; each part is a required string.
/// A half that is empty is no match for ASP.NET's complex segment (an empty 404
/// on Jellyfin 12.4), not a blank value, and route matching comes before the
/// binder's 400 for a blank `{itemId}` or `{playlistId}`.
async fn get_hls_video_segment_legacy(
    State(state): State<AppState>,
    Path((item_id, playlist_id, segment_id)): Path<(String, String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let Some((id, container)) = segment_id
        .rsplit_once('.')
        .filter(|(id, container)| !id.is_empty() && !container.is_empty())
    else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if let Some(rejection) = blank_route_values([
        ("itemId", item_id.as_str()),
        ("playlistId", playlist_id.as_str()),
        ("segmentId", id),
        ("segmentContainer", container),
    ]) {
        return Ok(rejection);
    }
    // `string.Concat(segmentId, Path.GetExtension(Request.Path))`: the whole
    // captured value, dots and all.
    let file = state
        .hls
        .resolve_transcode_file(
            &kestrel_route_value(&segment_id),
            false,
            Some(&kestrel_route_value(&playlist_id)),
        )
        .await
        .map_err(|error| match error {
            ServiceError::NotFound(_) => ApiError::NotFound("Hls segment not found.".to_owned()),
            error => invalid_segment(error),
        })?;
    served_file_response(file, request).await
}

/// `BadRequest("Invalid segment.")`, the three legacy actions' answer when
/// `ValidateTranscodePath` refuses the name.
fn invalid_segment(error: ServiceError) -> ApiError {
    match error {
        ServiceError::InvalidInput(_) => ApiError::BadRequest("Invalid segment.".to_owned()),
        error => error.into(),
    }
}

/// `GET /Videos/{itemId}/hls/{playlistId}/stream.m3u8` — the legacy video
/// playlist serve (`HlsSegmentController.GetHlsPlaylistLegacy`).
///
/// Resolves `<playlistId>.m3u8` inside the transcode cache and serves it as a
/// playlist; `404` when it does not exist.
async fn get_hls_playlist_legacy(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    _item_id: RequiredRouteString<LegacyItemId>,
    RequiredRouteString(playlist_id, _): RequiredRouteString<PlaylistId>,
    request: Request,
) -> Result<Response, ApiError> {
    let file_name = format!("{}.m3u8", kestrel_route_value(&playlist_id));
    let file = state
        .hls
        .resolve_transcode_file(&file_name, true, None)
        .await
        .map_err(invalid_segment)?;
    served_file_response(file, request).await
}

/// `GET /Audio/{itemId}/hls/{segmentId}/stream.{aac,mp3}` — the legacy audio
/// segment serve (`HlsSegmentController.GetHlsAudioSegmentLegacy`): the file
/// `<segmentId>.<aac|mp3>` of the transcode cache, `404` when it does not exist.
async fn get_hls_audio_segment_legacy(
    State(state): State<AppState>,
    _item_id: RequiredRouteString<LegacyItemId>,
    RequiredRouteString(segment_id, _): RequiredRouteString<LegacySegmentId>,
    request: Request,
) -> Result<Response, ApiError> {
    let ext = path_extension(request.uri().path());
    let file_name = format!("{}{ext}", kestrel_route_value(&segment_id));
    let file = state
        .hls
        .resolve_transcode_file(&file_name, false, None)
        .await
        .map_err(invalid_segment)?;
    served_file_response(file, request).await
}

/// Query parameters for `DELETE /Videos/ActiveEncodings`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopEncodingQuery {
    /// The requesting client's device id (kill scope).
    device_id: String,
    /// The play session id whose transcode should stop.
    play_session_id: String,
}

/// `DELETE /Videos/ActiveEncodings` — stop an active encoding.
///
/// Port of `HlsSegmentController.StopEncodingProcess`: kills the transcode jobs
/// for `deviceId`/`playSessionId` (deleting their partial files) and returns
/// `204 No Content`.
async fn stop_encoding_process(
    State(state): State<AppState>,
    RequireAuth(_auth): RequireAuth,
    Query(query): Query<StopEncodingQuery>,
) -> Result<StatusCode, ApiError> {
    let req = HlsStreamRequest {
        device_id: Some(query.device_id),
        play_session_id: Some(query.play_session_id),
        ..HlsStreamRequest::default()
    };
    state.hls.stop_encoding(&req).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `{mediaSourceId}`, the `[FromRoute, Required] string` of `GetAttachment`,
/// which the router registers as `{container}`.
struct AttachmentMediaSourceId;

impl RouteParameter for AttachmentMediaSourceId {
    const NAME: &'static str = "mediaSourceId";
    const ROUTE_NAME: &'static str = "container";
}

/// `GET /Videos/{videoId}/{mediaSourceId}/Attachments/{index}` — serve an
/// embedded attachment.
///
/// Port of `VideoAttachmentsController.GetAttachment`: resolves the item, extracts
/// attachment `index` from `mediaSourceId` via the [`AttachmentExtractor`], and
/// streams the cached file with the attachment's MIME type (default
/// `application/octet-stream`), as its `FileStreamResult` does. A missing
/// item/attachment is `404`.
async fn get_video_attachment(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<ferrofin_traits::options::AuthorizationInfo>,
    RequiredRouteString(media_source_id, _): RequiredRouteString<AttachmentMediaSourceId>,
    Path((DotnetGuid(video_id), _, index)): Path<(DotnetGuid, String, String)>,
    parts: axum::http::request::Parts,
) -> Result<Response, ApiError> {
    let index: i32 = crate::query::bind_route_number(&index, "index")?;
    // No token on a font URL: anonymous, as upstream.
    let guard = |version| {
        require_streamable_item(
            &state,
            &auth,
            &parts.extensions,
            &parts.headers,
            video_id,
            version,
        )
    };
    match guard(Some(&media_source_id)).await {
        // A hidden version answers as the extractor answers one that is not there.
        Err(ApiError::Service(ServiceError::NotFound(_))) => {
            guard(None).await.map_err(ApiError::with_problem)?;
            return Err(ApiError::NotFound(format!(
                "MediaSource {media_source_id} not found"
            )));
        }
        allowed => allowed?,
    }
    if state.library.get_item_by_id(video_id).await?.is_none() {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    let extracted = state
        .attachments
        .get_attachment(video_id, &media_source_id, index)
        .await
        .map_err(|error| match error {
            // `catch (ResourceNotFoundException e) { return NotFound(e.Message); }`
            ServiceError::NotFound(reason) => ApiError::NotFound(reason),
            error => error.into(),
        })?;
    // A type no header can carry falls back as a missing one does. Upstream's
    // `FileStreamResult` parses it (`MediaTypeHeaderValue.Parse`) and answers
    // 500 for one it refuses (Jellyfin bug not ported).
    let mime = extracted
        .attachment
        .mime_type
        .filter(|m| !m.trim().is_empty() && header::HeaderValue::from_str(m).is_ok())
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    opened_file_response(extracted.file, &mime)
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/Videos/{itemId}/master.m3u8",
            get(get_video_master_playlist).head(get_video_master_playlist),
        )
        .route(
            "/Videos/{itemId}/main.m3u8",
            get(get_video_variant_playlist),
        )
        .route("/Videos/{itemId}/live.m3u8", get(get_video_live_playlist))
        .route(
            "/Audio/{itemId}/master.m3u8",
            get(get_audio_master_playlist).head(get_audio_master_playlist),
        )
        .route("/Audio/{itemId}/main.m3u8", get(get_audio_variant_playlist))
        .route(
            "/Videos/{itemId}/hls1/{playlistId}/{segmentId}",
            get(get_video_hls_segment),
        )
        .route(
            "/Audio/{itemId}/hls1/{playlistId}/{segmentId}",
            get(get_audio_hls_segment),
        )
        .route(
            "/Videos/{itemId}/hls/{playlistId}/{segmentId}",
            get(get_hls_video_segment_legacy),
        )
        .route(
            "/Videos/{itemId}/hls/{playlistId}/stream.m3u8",
            get(get_hls_playlist_legacy),
        )
        .route(
            "/Audio/{itemId}/hls/{segmentId}/stream.aac",
            get(get_hls_audio_segment_legacy),
        )
        .route(
            "/Audio/{itemId}/hls/{segmentId}/stream.mp3",
            get(get_hls_audio_segment_legacy),
        )
        .route("/Videos/ActiveEncodings", delete(stop_encoding_process))
        .route(
            "/Videos/{itemId}/{container}/Attachments/{index}",
            get(get_video_attachment),
        )
}

crate::query::query_parameters! {
    HlsQuery {} => [("get", "/Videos/{itemId}/master.m3u8"), ("get", "/Audio/{itemId}/master.m3u8"), ("get", "/Videos/{itemId}/stream")];
    StopEncodingQuery {} => [("delete", "/Videos/ActiveEncodings")];
    HlsQueryPub {} => [("get", "/Videos/{itemId}/stream"), ("get", "/Audio/{itemId}/stream")];
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A segment index binds as ASP.NET binds the `int` route value: trimmed,
    /// the hex forms read, the container after the dot left out; a value no
    /// form reads is the binder's 400, naming the parameter (gl-1664).
    #[test]
    fn a_segment_index_binds_as_the_query_binder() {
        assert_eq!(parse_segment_index("3.ts", "segmentId").ok(), Some(3));
        assert_eq!(parse_segment_index("0x10.mp4", "segmentId").ok(), Some(16));
        assert_eq!(parse_segment_index("#2", "index").ok(), Some(2));
        let problem = parse_segment_index("x.ts", "segmentId").expect_err("a word is a 400");
        assert_eq!(
            problem.errors.expect("the parameter")["segmentId"],
            ["The value 'x' is not valid."]
        );
    }

    /// The ordinary stream routes bind `Container` as a scalar: the first value.
    #[test]
    fn the_ordinary_container_is_a_scalar() {
        let uri = "/?Container=mp3&container=flac".parse().unwrap();
        let ordinary = Query::<HlsQueryPub>::try_from_uri(&uri).unwrap();
        assert_eq!(ordinary.0.0.container.as_deref(), Some("mp3"));
    }

    /// Binds `query` the way the routes do, through the shared [`Query`]
    /// extractor (keys matched ignoring case).
    fn parse(query: &str) -> Result<HlsQuery, crate::extract::QueryRejection> {
        let uri = format!("/Videos/x/master.m3u8?{query}")
            .parse()
            .expect("uri");
        Query::try_from_uri(&uri).map(|Query(query)| query)
    }

    /// The nullable CPU override follows the source Int32 query binder.
    #[test]
    fn hls_cpu_core_limit_binds_all_cases_and_reaches_the_request() {
        for spelling in ["CpuCoreLimit", "cpuCoreLimit", "CPUCORELIMIT"] {
            for value in [-1, 0, 1, i32::MAX] {
                let raw = format!("{spelling}={value}");
                let query = parse(&raw).expect("integer limit");
                let request =
                    build_request(Uuid::nil(), query, Some(raw), HlsRequestContext::default());
                assert_eq!(request.cpu_core_limit, Some(value));
            }
        }
        assert_eq!(parse("").expect("absent").cpu_core_limit, None);
        assert_eq!(
            parse("CpuCoreLimit")
                .expect("bare nullable integer")
                .cpu_core_limit,
            None
        );
        for blank in ["", "%20", "%09%0D%0A", "%C2%A0"] {
            assert_eq!(
                parse(&format!("CpuCoreLimit={blank}"))
                    .expect("blank nullable query")
                    .cpu_core_limit,
                None
            );
        }
        for (encoded, expected) in [
            ("%20%2B2%20", 2),
            ("%09-02%0A", -2),
            ("0x2", 2),
            ("0X7fffffff", i32::MAX),
            ("0x80000000", i32::MIN),
            ("0xffffffff", -1),
            ("%23%2B0x2", 2),
            ("%26H2", 2),
            ("2%00%00", 2),
            ("2%20%00", 2),
        ] {
            let query = parse(&format!("CpuCoreLimit={encoded}")).expect("native Int32 form");
            let request = build_request(Uuid::nil(), query, None, HlsRequestContext::default());
            assert_eq!(request.cpu_core_limit, Some(expected));
        }

        for value in [
            "bad",
            "2147483648",
            "-2147483649",
            "2.5",
            "0x100000000",
            "%23-1",
            "%23%2B%2B2",
            "%230x%2B2",
            "1%002",
            "2%C2%A0%00",
        ] {
            assert!(parse(&format!("CpuCoreLimit={value}")).is_err());
        }
    }

    /// The PlaybackInfo-negotiated `TranscodingUrl` uses PascalCase parameters
    /// (`StreamInfo::to_url`), and clients may send camelCase. Every spelling
    /// must reach the same request — dropping the
    /// PascalCase form silently loses the negotiated caps (the 2026-07-30
    /// benchmark's full-4K re-encode) and the psid (psid-scoped kills).
    #[test]
    fn hls_query_parses_pascal_and_camel_case() {
        let pascal: HlsQuery = parse(
            "DeviceId=d1&PlaySessionId=p1&MediaSourceId=m1&VideoCodec=h264&\
             VideoBitrate=8000000&AudioBitrate=192000&MaxWidth=1920&MaxFramerate=30&\
             TranscodingMaxAudioChannels=2&SegmentContainer=mp4&Static=false",
        )
        .expect("pascal query parses");
        assert_eq!(pascal.device_id.as_deref(), Some("d1"));
        assert_eq!(pascal.play_session_id.as_deref(), Some("p1"));
        assert_eq!(pascal.video_bitrate, Some(8_000_000));
        assert_eq!(pascal.audio_bitrate, Some(192_000));
        assert_eq!(pascal.max_width, Some(1920));
        assert_eq!(pascal.max_framerate, Some(30.0));
        assert_eq!(pascal.transcoding_max_audio_channels, Some(2));

        let camel: HlsQuery = parse(
            "deviceId=d1&playSessionId=p1&videoBitrate=8000000&maxWidth=1920&\
             allowVideoStreamCopy=false",
        )
        .expect("camel query parses");
        assert_eq!(camel.play_session_id.as_deref(), Some("p1"));
        assert_eq!(camel.video_bitrate, Some(8_000_000));
        assert_eq!(camel.allow_video_stream_copy, Some(false));

        // The OpenAPI contract spells the caps `videoBitRate`/`audioBitRate`
        // (capital R) — the form jellyfin-web and the parity harness send. They
        // used to parse as `None`: no `-maxrate`, no `-b:a`, and the master
        // playlist fell back to the source bitrate.
        let contract: HlsQuery =
            parse("videoBitRate=1000000&audioBitRate=128000").expect("contract query parses");
        assert_eq!(contract.video_bitrate, Some(1_000_000));
        assert_eq!(contract.audio_bitrate, Some(128_000));
        let contract_pascal: HlsQuery = parse("VideoBitRate=1000000&AudioBitRate=128000")
            .expect("pascal contract query parses");
        assert_eq!(contract_pascal.video_bitrate, Some(1_000_000));
        assert_eq!(contract_pascal.audio_bitrate, Some(128_000));
        let lower: HlsQuery = parse("audioBitrate=96000").expect("parses");
        assert_eq!(lower.audio_bitrate, Some(96_000));
    }

    /// `DynamicHlsController`'s typed members bind in any casing and reach the
    /// stream request (upstream reads them before any per-codec stream option).
    #[test]
    fn typed_encoding_members_reach_the_request_in_any_casing() {
        for query in [
            "AudioChannels=6&MaxAudioChannels=8&MaxAudioBitDepth=24&\
             MaxRefFrames=4&MaxVideoBitDepth=10&DeInterlace=True&\
             AudioStreamIndex=3&VideoStreamIndex=0&AudioSampleRate=44100",
            "audioChannels=6&maxAudioChannels=8&maxAudioBitDepth=24&\
             maxRefFrames=4&maxVideoBitDepth=10&deInterlace=true&\
             audioStreamIndex=3&videoStreamIndex=0&audioSampleRate=44100",
        ] {
            let req = build_request(
                uuid::Uuid::from_u128(7),
                parse(query).expect(query),
                None,
                HlsRequestContext::default(),
            );
            assert_eq!(req.audio_channels, Some(6), "{query}");
            assert_eq!(req.max_audio_channels, Some(8), "{query}");
            assert_eq!(req.max_audio_bit_depth, Some(24), "{query}");
            assert_eq!(req.max_ref_frames, Some(4), "{query}");
            assert_eq!(req.max_video_bit_depth, Some(10), "{query}");
            assert!(req.deinterlace, "{query}");
            assert_eq!(req.audio_stream_index, Some(3), "{query}");
            assert_eq!(req.video_stream_index, Some(0), "{query}");
            assert_eq!(req.audio_sample_rate, Some(44_100), "{query}");
        }
        let req = build_request(
            uuid::Uuid::from_u128(7),
            parse("").expect("empty"),
            None,
            HlsRequestContext::default(),
        );
        assert!(!req.deinterlace);
        assert_eq!(req.audio_channels, None);
    }

    /// ASP.NET's `bool.TryParse`: any case, surrounding whitespace, and an
    /// empty value as unset. `StreamInfo::to_url` emits `True`/`False`.
    #[test]
    fn hls_bools_bind_like_bool_try_parse() {
        let query =
            parse("EnableSubtitlesInManifest=True&Static=FALSE&AllowVideoStreamCopy=%20true%20")
                .expect("binds");
        assert_eq!(query.enable_subtitles_in_manifest, Some(true));
        assert_eq!(query.is_static, Some(false));
        assert_eq!(query.allow_video_stream_copy, Some(true));
        let query = parse("deInterlace=").expect("empty binds");
        assert_eq!(query.de_interlace, None);
        assert!(parse("deInterlace=yes").is_err());
    }

    #[test]
    fn build_request_carries_the_open_live_stream() {
        // A Live TV client opens the channel, then asks for a transcode of the
        // stream it opened. Without this the planner would resolve the channel's
        // static source and dial the tuner a second time.
        let query: HlsQuery =
            parse("LiveStreamId=prov_service_source&MediaSourceId=source").expect("parses");
        let req = build_request(
            uuid::Uuid::from_u128(7),
            query,
            None,
            HlsRequestContext::default(),
        );
        assert_eq!(req.live_stream_id.as_deref(), Some("prov_service_source"));
        assert_eq!(req.media_source_id.as_deref(), Some("source"));

        // The camelCase spelling parses too. It also looks like a
        // `ParseStreamOptions` key (lower-case initial), so assert it still
        // reaches the field rather than being swallowed as a stream option.
        let query: HlsQuery = parse("liveStreamId=prov_service_source").expect("parses");
        let req = build_request(
            uuid::Uuid::from_u128(7),
            query,
            None,
            HlsRequestContext::default(),
        );
        assert_eq!(req.live_stream_id.as_deref(), Some("prov_service_source"));

        // An ordinary transcode names no live stream.
        let query: HlsQuery = parse("MediaSourceId=source").expect("parses");
        let req = build_request(
            uuid::Uuid::from_u128(7),
            query,
            None,
            HlsRequestContext::default(),
        );
        assert_eq!(req.live_stream_id, None);
    }

    /// `enableAudioVbrEncoding=false` reaches the request, in either
    /// spelling a client sends.
    #[rstest::rstest]
    #[case::camel("enableAudioVbrEncoding=false")]
    #[case::pascal("EnableAudioVbrEncoding=false")]
    fn build_request_carries_a_refused_vbr_encoding(#[case] query: &str) {
        let query: HlsQuery = parse(query).expect("parses");
        let req = build_request(
            uuid::Uuid::from_u128(7),
            query,
            None,
            HlsRequestContext::default(),
        );
        assert!(!req.enable_audio_vbr_encoding);
    }

    #[test]
    fn build_request_maps_caps_and_defaults_allow_copy() {
        let query: HlsQuery = parse("MaxWidth=1280&VideoBitrate=4000000").expect("parses");
        let req = build_request(
            uuid::Uuid::from_u128(7),
            query,
            Some("MaxWidth=1280".into()),
            HlsRequestContext::default(),
        );
        assert_eq!(req.max_width, Some(1280));
        assert_eq!(req.video_bitrate, Some(4_000_000));
        assert!(req.allow_video_stream_copy, "copy allowed by default");
        assert!(req.allow_audio_stream_copy, "copy allowed by default");
        assert!(
            req.enable_audio_vbr_encoding,
            "VBR allowed by default (`enableAudioVbrEncoding = true`)"
        );
        assert_eq!(req.query_string, "?MaxWidth=1280");
        // The master-playlist DTO defaults.
        assert!(!req.enable_subtitles_in_manifest);
        assert!(!req.enable_adaptive_bitrate_streaming);
        assert!(req.enable_trickplay);
        assert_eq!(req.api_key, None);
        assert!(!req.is_in_local_network, "unknown peer is not local");

        let query: HlsQuery = parse("AllowVideoStreamCopy=false").expect("parses");
        let req = build_request(
            uuid::Uuid::from_u128(7),
            query,
            None,
            HlsRequestContext::default(),
        );
        assert!(!req.allow_video_stream_copy, "explicit veto honored");
    }

    /// The master-playlist inputs `DynamicHlsHelper` reads off the query and
    /// the HTTP context: profile/level/framerate/size, the subtitle selection,
    /// the manifest flags, the session token and the peer's locality.
    #[test]
    fn build_request_carries_master_playlist_inputs() {
        let query: HlsQuery = parse(
            "Profile=high&Level=41&Framerate=30&Width=1280&Height=720&MinSegments=2&\
             SubtitleStreamIndex=3&SubtitleMethod=Hls&TranscodeReasons=ContainerNotSupported&\
             EnableSubtitlesInManifest=true&EnableAdaptiveBitrateStreaming=true&\
             enableTrickplay=false&alwaysBurnInSubtitleWhenTranscoding=true",
        )
        .expect("parses");
        let ctx = HlsRequestContext {
            api_key: Some("tok".to_owned()),
            playback_permissions: None,
            user_id: None,
            is_in_local_network: true,
            subtitles_in_manifest_default: false,
            user_agent: Some("AppleCoreMedia/1.0 (iPhone)".to_owned()),
        };
        let req = build_request(uuid::Uuid::from_u128(7), query, None, ctx);
        assert_eq!(
            req.user_agent.as_deref(),
            Some("AppleCoreMedia/1.0 (iPhone)")
        );
        assert_eq!(req.profile.as_deref(), Some("high"));
        assert_eq!(req.level.as_deref(), Some("41"));
        assert_eq!(req.framerate, Some(30.0));
        assert_eq!((req.width, req.height), (Some(1280), Some(720)));
        assert_eq!(req.min_segments, Some(2));
        assert_eq!(req.subtitle_stream_index, Some(3));
        assert_eq!(req.subtitle_method.as_deref(), Some("Hls"));
        assert!(req.always_burn_in_subtitle_when_transcoding);
        assert_eq!(
            req.transcode_reasons.as_deref(),
            Some("ContainerNotSupported")
        );
        assert!(req.enable_subtitles_in_manifest);
        assert!(req.enable_adaptive_bitrate_streaming);
        assert!(!req.enable_trickplay);
        assert_eq!(req.api_key.as_deref(), Some("tok"));
        assert!(req.is_in_local_network, "a local client is local");

        // The route default fills an omitted `EnableSubtitlesInManifest`
        // (`live.m3u8` defaults it to true); a remote client is not local.
        let query: HlsQuery = parse("").expect("parses");
        let ctx = HlsRequestContext {
            api_key: None,
            playback_permissions: None,
            user_id: None,
            is_in_local_network: false,
            subtitles_in_manifest_default: true,
            user_agent: None,
        };
        let req = build_request(uuid::Uuid::from_u128(7), query, None, ctx);
        assert!(req.enable_subtitles_in_manifest);
        assert!(!req.is_in_local_network);
        assert!(
            !req.always_burn_in_subtitle_when_transcoding,
            "defaults false"
        );
    }
}
