//! Hardware decode for the analysis scans, from upstream's `12.0`
//! (`3050644`, PR 1172, and `bccf791`'s QSV on Windows and VideoToolbox,
//! PR 1173):
//! `UseHardwareDecoding` decodes H.264 and HEVC for the keyframe scan, the
//! recap black-frame scan and the black interval probe on the hardware the
//! server's playback uses, with the frames returned to system memory. A scan
//! starts on hardware only while the server's ffmpeg has the hwaccel and no
//! session transcodes video (`FFmpegService.HardwareDecodeInputAsync`).
//!
//! The method is the plugin's own table (`HardwareDecodeMethod`), not the
//! transcode's input arguments: those keep the frames on the device for the
//! hardware filters, and the scans' filters run on the CPU. It follows
//! NVENC, VAAPI, QSV and VideoToolbox: under AMF (not supported, owner
//! decision 2026-08-26), which upstream decodes through D3D11VA, the scans
//! stay in software, as under RKMPP and V4L2M2M.

use std::sync::{Arc, LazyLock, OnceLock};

use async_trait::async_trait;
use ferrofin_model::configuration::EncodingOptions;
use ferrofin_model::dto::SessionInfoDto;
use ferrofin_model::entities::HardwareAccelerationType;
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::media_encoding::EncoderSupport;
use ferrofin_traits::session::SessionManager;
use regex::Regex;
use uuid::Uuid;

/// What hardware decode reads from the server when a scan starts: its
/// encoding options (`Plugin.EncodingOptions`), whether its ffmpeg has a
/// hwaccel (`IMediaEncoder.SupportsHwaccel`) and whether a session transcodes
/// video (`ISessionManager.Sessions`). Behind a seam for tests.
#[async_trait]
pub trait HardwareDecodeGates: Send + Sync {
    /// The server's encoding options, read at every scan so a change applies
    /// to the next one; `None` when they cannot be read.
    async fn encoding_options(&self) -> Option<EncodingOptions>;

    /// Whether the server's ffmpeg lists `hwaccel` (`-hwaccels`).
    fn supports_hwaccel(&self, hwaccel: &str) -> bool;

    /// Whether any session transcodes video.
    async fn transcodes_video(&self) -> bool;
}

/// Compile-time assertion that [`HardwareDecodeGates`] is object-safe.
fn _assert_object_safe(_: &dyn HardwareDecodeGates) {}

/// The server's [`HardwareDecodeGates`]: its configuration, its ffmpeg's
/// capabilities and its sessions.
pub struct ServerHardwareGates {
    configuration: Arc<dyn ServerConfigurationManager>,
    encoders: Arc<dyn EncoderSupport>,
    sessions: OnceLock<Arc<dyn SessionManager>>,
}

impl ServerHardwareGates {
    /// Over the server's configuration and its ffmpeg's capabilities; the
    /// sessions come later ([`Self::set_sessions`]).
    #[must_use]
    pub fn new(
        configuration: Arc<dyn ServerConfigurationManager>,
        encoders: Arc<dyn EncoderSupport>,
    ) -> Self {
        Self {
            configuration,
            encoders,
            sessions: OnceLock::new(),
        }
    }

    /// The session manager, which the composition root builds after the
    /// extensions. Until it is set every scan decodes in software; a second
    /// call changes nothing.
    pub fn set_sessions(&self, sessions: Arc<dyn SessionManager>) {
        let _ = self.sessions.set(sessions);
    }
}

#[async_trait]
impl HardwareDecodeGates for ServerHardwareGates {
    async fn encoding_options(&self) -> Option<EncodingOptions> {
        self.configuration
            .get_encoding_options()
            .await
            .inspect_err(|error| {
                tracing::debug!(%error, "intro skipper: encoding options unreadable, scanning in software");
            })
            .ok()
    }

    fn supports_hwaccel(&self, hwaccel: &str) -> bool {
        self.encoders.supports_hwaccel(hwaccel)
    }

    async fn transcodes_video(&self) -> bool {
        let Some(sessions) = self.sessions.get() else {
            return true;
        };
        // Every session, as `ISessionManager.Sessions` lists them.
        match sessions
            .get_sessions(Uuid::nil(), None, None, None, true)
            .await
        {
            Ok(sessions) => transcodes_video(&sessions),
            Err(error) => {
                tracing::debug!(%error, "intro skipper: sessions unreadable, scanning in software");
                true
            }
        }
    }
}

/// `JellyfinAllowsHardwareDecode`'s session gate: a session's
/// `TranscodingInfo` with `IsVideoDirect` false and a `VideoCodec`. An
/// audio-only transcode reports `IsVideoDirect` false too, but no video
/// codec. `NowPlayingItem` is not read, because a transcode can run before
/// its client reports playing.
pub(crate) fn transcodes_video(sessions: &[SessionInfoDto]) -> bool {
    sessions.iter().any(|session| {
        session
            .transcoding_info
            .as_ref()
            .is_some_and(|info| !info.is_video_direct && info.video_codec.is_some())
    })
}

/// A scan's hardware input, from `HardwareDecodeInputAsync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HardwareInput {
    /// The options to place in front of the scan's own: the method and
    /// `-xerror`, so a decoder error ffmpeg reports ends the run nonzero.
    pub args: Vec<String>,
    /// The stream is 10-bit 4:2:0 (`yuv420p10le`): the device returns it as
    /// `p010`, which the keyframe scan converts through `yuv420p10le` first.
    pub ten_bit: bool,
}

impl HardwareInput {
    /// The scan's hardware input under `encoding`'s `method`, for `stream`,
    /// or `None` when the stream decodes in software
    /// ([`decodes_on_hardware`]).
    pub(crate) fn of(
        encoding: &EncodingOptions,
        method: Vec<String>,
        stream: Option<&VideoStream>,
    ) -> Option<Self> {
        decodes_on_hardware(encoding, stream).then(|| {
            let mut args = method;
            args.push("-xerror".to_owned());
            Self {
                args,
                ten_bit: stream.and_then(|s| s.pixel_format.as_deref()) == Some("yuv420p10le"),
            }
        })
    }
}

/// The hwaccel a method decodes with, the value after its `-hwaccel`, which
/// the support gate asks the server's ffmpeg for.
pub(crate) fn hwaccel(method: &[String]) -> Option<&str> {
    let at = method.iter().position(|arg| arg == "-hwaccel")?;
    method.get(at + 1).map(String::as_str)
}

/// `HardwareDecodeMethod`: the hwaccel input options the server's playback
/// decodes with under its acceleration type, or none when the scans decode in
/// software. VAAPI decodes on the server's VAAPI device and only on Linux,
/// NVENC through CUDA, and QSV through VAAPI on Linux ([`linux_qsv_method`])
/// and through D3D11VA on Windows ([`windows_qsv_device`]), both only while
/// `PreferSystemNativeHwDecoder` is on, and VideoToolbox only on macOS. No
/// output format is set, so each frame comes back to system memory.
pub(crate) fn hardware_decode_method(encoding: &EncodingOptions) -> Vec<String> {
    let method: Vec<&str> = match encoding.hardware_acceleration_type {
        HardwareAccelerationType::vaapi if cfg!(target_os = "linux") => {
            match encoding.vaapi_device.as_deref() {
                Some(device) if !device.is_empty() => {
                    vec!["-hwaccel", "vaapi", "-hwaccel_device", device]
                }
                _ => vec!["-hwaccel", "vaapi"],
            }
        }
        HardwareAccelerationType::nvenc => vec!["-hwaccel", "cuda"],
        HardwareAccelerationType::qsv if cfg!(target_os = "linux") => {
            return linux_qsv_method(encoding);
        }
        HardwareAccelerationType::qsv
            if cfg!(windows) && encoding.prefer_system_native_hw_decoder =>
        {
            return vec![
                "-init_hw_device".to_owned(),
                windows_qsv_device(encoding.qsv_device.as_deref()),
                "-hwaccel".to_owned(),
                "d3d11va".to_owned(),
            ];
        }
        HardwareAccelerationType::videotoolbox if cfg!(target_os = "macos") => {
            vec!["-hwaccel", "videotoolbox"]
        }
        // AMF is not supported (owner decision 2026-08-26); RKMPP and V4L2M2M
        // decode in software upstream too.
        _ => Vec::new(),
    };
    method.into_iter().map(str::to_owned).collect()
}

/// `LinuxQsvMethod`: QSV on Linux decodes the way the server's default
/// native path does, through VAAPI on the device it derives its QSV device
/// from: the render node `QsvDevice` names when that exists, and otherwise
/// the Intel device by vendor (a form ffmpeg 7.0.1 and later take; on an
/// older one device setup fails and the scan runs again in software). None
/// while `PreferSystemNativeHwDecoder` is off.
pub(crate) fn linux_qsv_method(encoding: &EncodingOptions) -> Vec<String> {
    if !encoding.prefer_system_native_hw_decoder {
        return Vec::new();
    }
    // .NET's `File.Exists`: anything there but a directory.
    let device = encoding
        .qsv_device
        .as_deref()
        .filter(|path| std::fs::metadata(path).is_ok_and(|meta| !meta.is_dir()))
        .map_or_else(
            || "vaapi=va:,vendor_id=0x8086".to_owned(),
            |path| format!("vaapi=va:{path}"),
        );
    vec![
        "-init_hw_device".to_owned(),
        format!("{device},driver=iHD"),
        "-hwaccel".to_owned(),
        "vaapi".to_owned(),
    ]
}

/// `WindowsQsvDevice`: the D3D11VA device QSV on Windows decodes on, the
/// adapter at the index `QsvDevice` holds (a negative one read as 0), and
/// otherwise the first Intel adapter.
pub(crate) fn windows_qsv_device(qsv_device: Option<&str>) -> String {
    match qsv_device.and_then(|device| device.trim().parse::<i32>().ok()) {
        Some(index) => format!("d3d11va=dx11:{}", index.max(0)),
        None => "d3d11va=dx11:,vendor=0x8086".to_owned(),
    }
}

/// `DecodesOnHardware`: whether a scan decodes `stream` on hardware, given a
/// method. Only the formats measured under VAAPI and D3D11VA to give
/// software's frames qualify, and only while the server's playback decodes
/// the codec on hardware: H.264 and HEVC at `yuv420p` or `yuvj420p`, and
/// 10-bit 4:2:0 HEVC while 10-bit HEVC decodes on hardware. HEVC `RExt`,
/// H.264 High 4:2:2 and High 4:4:4 (refused by profile, since they can be
/// encoded at 4:2:0), Hi10P H.264 and AV1 stay in software. QSV on Windows
/// and VideoToolbox decode the same formats without having been compared with
/// software. Under VideoToolbox the server's playback decodes more on hardware
/// than the scans do: HEVC `RExt`, 10-bit HEVC with its setting off, and on
/// Apple Silicon H.264 High 4:2:2 and High 4:4:4.
///
/// Ferrofin's addition: under VideoToolbox, interlaced H.264 stays in
/// software, as the server's playback leaves it (the VideoToolbox decoder
/// selection in `ferrofin-mediaencoding`): Apple's decoder garbles it
/// without an error, which would feed the black-frame scans wrong pictures.
pub(crate) fn decodes_on_hardware(
    encoding: &EncodingOptions,
    stream: Option<&VideoStream>,
) -> bool {
    let Some(stream) = stream else {
        return false;
    };
    let codec = stream.codec.as_str();
    if codec == "h264"
        && stream.interlaced
        && encoding.hardware_acceleration_type == HardwareAccelerationType::videotoolbox
    {
        return false;
    }
    if !matches!(codec, "h264" | "hevc")
        || !encoding
            .hardware_decoding_codecs
            .iter()
            .any(|ticked| ticked.eq_ignore_ascii_case(codec))
    {
        return false;
    }
    let refused_profile = stream.profile.as_deref().is_some_and(|profile| {
        if codec == "h264" {
            profile.contains("4:2:2") || profile.contains("4:4:4")
        } else {
            profile.contains("Rext")
        }
    });
    !refused_profile
        && match stream.pixel_format.as_deref() {
            Some("yuv420p" | "yuvj420p") => true,
            Some("yuv420p10le") => codec == "hevc" && encoding.enable_decoding_color_depth10_hevc,
            _ => false,
        }
}

/// `FFmpegOutputParser.VideoStream`: the video stream a scan decodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VideoStream {
    /// The codec name, such as `hevc`.
    pub codec: String,
    /// The pixel format the input dump gives it, such as `yuv420p10le`.
    pub pixel_format: Option<String>,
    /// The parenthesized text after the codec in the input dump, the profile
    /// and any container tag, such as `(Main 10) (hvc1 / 0x31637668)`.
    pub profile: Option<String>,
    /// Whether the input dump gives the stream a field order other than
    /// `progressive` (Ferrofin's addition, for [`decodes_on_hardware`]).
    pub interlaced: bool,
}

/// `FFmpegOutputParser`'s stream expressions, verbatim but for the input
/// one's trailing `attrs` group: a stream mapping line for the first output
/// stream, such as `  Stream #0:1 -> #0:0 (hevc (native) -> ...`, and a video
/// stream of the input dump: the codec, its parenthesized profile and tag,
/// then the pixel format and its attributes.
static MAPPED_STREAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^  Stream #(?<stream>\d+:\d+) -> #0:0 \((?<codec>[^\s()]+) ")
        .expect("mapped stream regex")
});
static INPUT_VIDEO_STREAM: LazyLock<Regex> = LazyLock::new(|| {
    // Ferrofin's addition: `attrs`, the parenthesized range, colour and field
    // order after the pixel format, such as `(tv, bt709, top first)`, read up
    // to its first `)` (a swapped field order ends in a nested `(swapped)`).
    Regex::new(r"^  Stream #(?<stream>\d+:\d+)\S*: Video: [^\s,(]+ ?(?<profile>(?:\([^)]*\) ?)*), (?<format>[a-z][^\s,(]*)(?:\((?<attrs>[^)]*)\))?")
        .expect("input video stream regex")
});

/// `ParseMappedVideoStream`: the codec, pixel format and profile of the input
/// stream ffmpeg mapped to its first output stream, from the stream mapping
/// block a run prints at the info log level and the input dump before it;
/// `None` when the output has no mapping block, as for a file without a video
/// stream. The block is a line that reads exactly `Stream mapping:`, then one
/// indented line per output stream. A tag value can hold the same text, but
/// ffmpeg prints every line of a tag value after the tag's name column.
pub(crate) fn parse_mapped_video_stream(raw: &str) -> Option<VideoStream> {
    let mut inputs = std::collections::HashMap::new();
    let mut in_block = false;
    for line in raw.split('\n') {
        let text = line.trim_end_matches('\r');
        if !in_block {
            in_block = text == "Stream mapping:";
            if let Some(input) = INPUT_VIDEO_STREAM.captures(text) {
                let field = |name| input.name(name).map(|m| m.as_str().to_owned());
                // ffmpeg names every field order but `progressive` "… first".
                let interlaced = input
                    .name("attrs")
                    .is_some_and(|attrs| attrs.as_str().contains(" first"));
                inputs.insert(
                    input["stream"].to_owned(),
                    (field("format"), field("profile"), interlaced),
                );
            }
            continue;
        }
        if !text.starts_with("  Stream #") {
            return None;
        }
        if let Some(mapped) = MAPPED_STREAM.captures(text) {
            let (pixel_format, profile, interlaced) =
                inputs.remove(&mapped["stream"]).unwrap_or_default();
            return Some(VideoStream {
                codec: mapped["codec"].to_owned(),
                pixel_format,
                profile,
                interlaced,
            });
        }
    }
    None
}

/// `TestCacheOperations`' and `TestBlackFrames`' hardware decode cases
/// (intro-skipper `e29a760`).
#[cfg(test)]
mod tests {
    use super::*;

    fn stream(codec: &str, pixel_format: Option<&str>) -> VideoStream {
        VideoStream {
            codec: codec.to_owned(),
            pixel_format: pixel_format.map(str::to_owned),
            profile: None,
            interlaced: false,
        }
    }

    /// `HardwareDecodeMethod_FollowsJellyfinsAccelerationType`: each type
    /// maps to the hwaccel the server decodes with, on the device its VAAPI or
    /// QSV setting names (the row's device is in the setting its type reads,
    /// a 9 in the other), on the platforms where it decodes with it. Only the
    /// column of the OS running the tests is checked, and CI runs none on
    /// macOS. AMF adds nothing here (upstream: D3D11VA on Windows), and
    /// NVENC maps to CUDA everywhere, as upstream.
    #[rstest::rstest]
    #[case(
        HardwareAccelerationType::vaapi,
        "/dev/dri/renderD129",
        true,
        "-hwaccel vaapi -hwaccel_device /dev/dri/renderD129",
        "",
        ""
    )]
    #[case(HardwareAccelerationType::vaapi, "", true, "-hwaccel vaapi", "", "")]
    #[case(
        HardwareAccelerationType::nvenc,
        "/dev/dri/renderD129",
        true,
        "-hwaccel cuda",
        "-hwaccel cuda",
        "-hwaccel cuda"
    )]
    #[case(HardwareAccelerationType::amf, "/dev/dri/renderD129", true, "", "", "")]
    #[case(HardwareAccelerationType::none, "", true, "", "", "")]
    #[case(
        HardwareAccelerationType::qsv,
        "",
        true,
        "-init_hw_device vaapi=va:,vendor_id=0x8086,driver=iHD -hwaccel vaapi",
        "-init_hw_device d3d11va=dx11:,vendor=0x8086 -hwaccel d3d11va",
        ""
    )]
    #[case(
        HardwareAccelerationType::qsv,
        "1",
        true,
        "-init_hw_device vaapi=va:,vendor_id=0x8086,driver=iHD -hwaccel vaapi",
        "-init_hw_device d3d11va=dx11:1 -hwaccel d3d11va",
        ""
    )]
    #[case(
        HardwareAccelerationType::qsv,
        "-1",
        true,
        "-init_hw_device vaapi=va:,vendor_id=0x8086,driver=iHD -hwaccel vaapi",
        "-init_hw_device d3d11va=dx11:0 -hwaccel d3d11va",
        ""
    )]
    #[case(HardwareAccelerationType::qsv, "", false, "", "", "")]
    #[case(
        HardwareAccelerationType::videotoolbox,
        "",
        true,
        "",
        "",
        "-hwaccel videotoolbox"
    )]
    #[case(HardwareAccelerationType::rkmpp, "", true, "", "", "")]
    #[case(HardwareAccelerationType::v4l2m2m, "", true, "", "", "")]
    fn hardware_decode_methods_follow_the_acceleration_type(
        #[case] kind: HardwareAccelerationType,
        #[case] device: &str,
        #[case] prefer_native: bool,
        #[case] linux: &str,
        #[case] windows: &str,
        #[case] mac_os: &str,
    ) {
        let qsv = kind == HardwareAccelerationType::qsv;
        let encoding = EncodingOptions {
            hardware_acceleration_type: kind,
            vaapi_device: Some(if qsv { "9" } else { device }.to_owned()),
            qsv_device: Some(if qsv { device } else { "9" }.to_owned()),
            prefer_system_native_hw_decoder: prefer_native,
            ..EncodingOptions::default()
        };
        let expected = if cfg!(windows) {
            windows
        } else if cfg!(target_os = "linux") {
            linux
        } else if cfg!(target_os = "macos") {
            mac_os
        } else {
            // Upstream's theory has columns for these three only.
            return;
        };
        assert_eq!(hardware_decode_method(&encoding).join(" "), expected);
    }

    /// `LinuxQsvMethod_MirrorsJellyfinsNativeDevice`: the render node when
    /// `QsvDevice` names an existing file, otherwise the vendor; nothing with
    /// `PreferSystemNativeHwDecoder` off.
    #[rstest::rstest]
    #[case(
        true,
        true,
        "-init_hw_device vaapi=va:{device},driver=iHD -hwaccel vaapi"
    )]
    #[case(
        false,
        true,
        "-init_hw_device vaapi=va:,vendor_id=0x8086,driver=iHD -hwaccel vaapi"
    )]
    #[case(true, false, "")]
    fn linux_qsv_methods_mirror_the_native_device(
        #[case] exists: bool,
        #[case] prefer_native: bool,
        #[case] expected: &str,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("renderD128");
        if exists {
            std::fs::write(&path, b"").expect("device");
        }
        let path = path.to_string_lossy().into_owned();
        let encoding = EncodingOptions {
            qsv_device: Some(path.clone()),
            prefer_system_native_hw_decoder: prefer_native,
            ..EncodingOptions::default()
        };
        assert_eq!(
            linux_qsv_method(&encoding).join(" "),
            expected.replace("{device}", &path)
        );
    }

    /// `DecodesOnHardware_TakesOnlyTheMeasuredFormatsJellyfinDecodesOnHardware`.
    #[rstest::rstest]
    #[case(Some("h264"), Some("yuv420p"), "h264", true, true)]
    #[case(Some("h264"), Some("yuvj420p"), "h264", true, true)]
    #[case(Some("hevc"), Some("yuv420p"), "h264,hevc", true, true)]
    #[case(Some("hevc"), Some("yuv420p"), "h264", true, false)]
    #[case(Some("hevc"), Some("yuv420p10le"), "hevc", true, true)]
    #[case(Some("hevc"), Some("yuv420p10le"), "hevc", false, false)]
    #[case(Some("h264"), Some("yuv420p10le"), "h264", true, false)]
    #[case(Some("hevc"), Some("yuv420p12le"), "hevc", true, false)]
    #[case(Some("hevc"), Some("yuv422p10le"), "hevc", true, false)]
    #[case(Some("hevc"), Some("yuv444p"), "hevc", true, false)]
    #[case(Some("hevc"), None, "hevc", true, false)]
    #[case(Some("av1"), Some("yuv420p"), "h264,hevc,av1", true, false)]
    #[case(None, None, "h264,hevc", true, false)]
    fn only_the_measured_formats_decode_on_hardware(
        #[case] codec: Option<&str>,
        #[case] pixel_format: Option<&str>,
        #[case] ticked: &str,
        #[case] ten_bit_hevc: bool,
        #[case] hardware: bool,
    ) {
        let encoding = EncodingOptions {
            hardware_decoding_codecs: ticked.split(',').map(str::to_owned).collect(),
            enable_decoding_color_depth10_hevc: ten_bit_hevc,
            ..EncodingOptions::default()
        };
        let stream = codec.map(|codec| stream(codec, pixel_format));
        assert_eq!(decodes_on_hardware(&encoding, stream.as_ref()), hardware);
    }

    /// Ferrofin's addition: interlaced H.264 scans in software under
    /// VideoToolbox, whose decoder garbles it, and only there. Stream lines as
    /// jellyfin-ffmpeg 8.1.3 prints them for libx264 1080i and a PAFF
    /// conformance stream.
    #[rstest::rstest]
    #[case(
        "h264 (High), yuv420p(tv, bt709, progressive)",
        HardwareAccelerationType::videotoolbox,
        true
    )]
    #[case(
        "h264 (High), yuv420p(tv, bt709/unknown/unknown, top coded first (swapped))",
        HardwareAccelerationType::videotoolbox,
        false
    )]
    #[case(
        "h264 (High), yuv420p(tv, bottom coded first (swapped))",
        HardwareAccelerationType::videotoolbox,
        false
    )]
    #[case(
        "h264 (Main), yuv420p(top first)",
        HardwareAccelerationType::videotoolbox,
        false
    )]
    #[case(
        "h264 (Main), yuv420p(top first)",
        HardwareAccelerationType::vaapi,
        true
    )]
    #[case(
        "hevc (Main), yuv420p(tv, top first)",
        HardwareAccelerationType::videotoolbox,
        true
    )]
    #[case("h264 (High), yuv420p", HardwareAccelerationType::videotoolbox, true)]
    fn videotoolbox_scans_interlaced_h264_in_software(
        #[case] description: &str,
        #[case] accelerator: HardwareAccelerationType,
        #[case] hardware: bool,
    ) {
        let encoding = EncodingOptions {
            hardware_acceleration_type: accelerator,
            hardware_decoding_codecs: vec!["h264".to_owned(), "hevc".to_owned()],
            ..EncodingOptions::default()
        };
        let codec = &description[..4];
        let stderr = format!(
            "  Stream #0:0: Video: {description}, 1920x1080, 29.97 fps\n\
             Stream mapping:\n  Stream #0:0 -> #0:0 ({codec} (native) -> rawvideo (native))\n"
        );
        let stream = parse_mapped_video_stream(&stderr);
        assert!(stream.is_some(), "{stderr}");
        assert_eq!(decodes_on_hardware(&encoding, stream.as_ref()), hardware);
    }

    /// `DecodesOnHardware_RefusesTheProfilesJellyfinKeepsInSoftware`: these
    /// profiles stay in software whatever the pixel format, and the container
    /// tag after the profile does not hide it. Stream lines as jellyfin-ffmpeg
    /// prints them.
    #[rstest::rstest]
    #[case("h264 (High 4:2:2), yuv420p(tv, bt709, progressive)", false)]
    #[case(
        "h264 (High 4:2:2) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive)",
        false
    )]
    #[case("h264 (High 4:4:4 Predictive), yuv420p(tv, bt709, progressive)", false)]
    #[case(
        "h264 (High 4:4:4 Predictive) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive)",
        false
    )]
    #[case("hevc (Rext), yuv420p10le(tv, bt709)", false)]
    #[case("hevc (Rext) (hvc1 / 0x31637668), yuv420p10le(tv, bt709)", false)]
    #[case(
        "h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive)",
        true
    )]
    #[case("h264 (avc1 / 0x31637661), yuv420p(tv, bt709, progressive)", true)]
    #[case("hevc (Main 10) (hvc1 / 0x31637668), yuv420p10le(tv, bt709)", true)]
    fn the_profiles_kept_in_software_are_refused(
        #[case] description: &str,
        #[case] hardware: bool,
    ) {
        let encoding = EncodingOptions {
            hardware_decoding_codecs: vec!["h264".to_owned(), "hevc".to_owned()],
            enable_decoding_color_depth10_hevc: true,
            ..EncodingOptions::default()
        };
        let codec = &description[..4];
        let stderr = format!(
            "  Stream #0:0: Video: {description}, 1920x1080, 23.98 fps\n\
             Stream mapping:\n  Stream #0:0 -> #0:0 ({codec} (native) -> rawvideo (native))\n"
        );
        let stream = parse_mapped_video_stream(&stderr);
        assert_eq!(decodes_on_hardware(&encoding, stream.as_ref()), hardware);
    }

    /// `ParseMappedVideoStream_ReadsTheMappingBlockNotATagThatRepeatsIt`: a
    /// zero-frame run on an H.264 file whose title tag repeats a mapping
    /// block for a VP9 stream, as jellyfin-ffmpeg 8.1.2 prints it, with Unix
    /// and Windows line ends.
    #[rstest::rstest]
    #[case("\n")]
    #[case("\r\n")]
    fn the_mapping_block_is_read_not_a_tag_that_repeats_it(#[case] new_line: &str) {
        let stderr = [
            "Input #0, matroska,webm, from 'episode.mkv':",
            "  Metadata:",
            "    title           : x",
            "                    : Stream mapping:",
            "                    :   Stream #0:1 -> #0:0 (vp9 (native) -> wrapped_avframe (native))",
            "  Duration: 00:00:02.00, start: 0.000000, bitrate: 60 kb/s",
            "  Stream #0:0: Video: h264 (High), yuv420p(tv, progressive), 64x64 [SAR 1:1 DAR 1:1], 25 fps, 25 tbr, 1k tbn",
            "Stream mapping:",
            "  Stream #0:0 -> #0:0 (h264 (native) -> wrapped_avframe (native))",
            "Press [q] to stop, [?] for help",
            "Output #0, null, to 'pipe:':",
            "  Metadata:",
            "    title           : x",
            "                    : Stream mapping:",
            "                    :   Stream #0:1 -> #0:0 (vp9 (native) -> wrapped_avframe (native))",
        ]
        .join(new_line);
        assert_eq!(
            parse_mapped_video_stream(&stderr),
            Some(VideoStream {
                codec: "h264".to_owned(),
                pixel_format: Some("yuv420p".to_owned()),
                profile: Some("(High)".to_owned()),
                interlaced: false,
            })
        );
    }

    /// `ParseMappedVideoStream_ReturnsNullWithoutAMappingBlock`: a file
    /// without a video stream, where ffmpeg maps nothing.
    #[test]
    fn no_mapping_block_is_no_stream() {
        let stderr = "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'audio.m4a':\n  \
             Stream #0:0[0x1](und): Audio: aac (LC) (mp4a / 0x6134706D), 44100 Hz, mono, fltp, 69 kb/s (default)\n\
             Output #0, null, to 'pipe:':\n\
             [out#0/null @ 0000000000000000] Output file does not contain any stream\n\
             Error opening output file -.";
        assert_eq!(parse_mapped_video_stream(stderr), None);
    }

    /// `ParseMappedVideoStream_ReadsThePixelFormatOfTheMappedStream`: from
    /// the stream the mapping names, not the first video stream of the dump,
    /// here 8-bit cover art in front of a 10-bit episode.
    #[test]
    fn the_pixel_format_is_the_mapped_streams() {
        let stderr = "Input #0, matroska,webm, from 'episode.mkv':\n  \
             Stream #0:0: Video: mjpeg (Baseline), yuvj420p(pc, bt470bg/unknown/unknown), 600x600, 90k tbr, 90k tbn (attached pic)\n  \
             Stream #0:1(eng): Video: hevc (Main 10) (hvc1 / 0x31637668), yuv420p10le(tv, bt2020nc/bt2020/smpte2084), 3840x2160 [SAR 1:1 DAR 16:9], 23.98 fps, 23.98 tbr, 1k tbn (default)\n\
             Stream mapping:\n  \
             Stream #0:1 -> #0:0 (hevc (native) -> wrapped_avframe (native))\n";
        assert_eq!(
            parse_mapped_video_stream(stderr),
            Some(VideoStream {
                codec: "hevc".to_owned(),
                pixel_format: Some("yuv420p10le".to_owned()),
                profile: Some("(Main 10) (hvc1 / 0x31637668)".to_owned()),
                interlaced: false,
            })
        );
    }

    /// The gate's sessions: only a video transcode closes it, not a remux
    /// (video direct), an audio-only transcode (no video codec) or a session
    /// without one (`JellyfinGateCases`).
    #[rstest::rstest]
    #[case(Some((false, Some("h264"))), true)]
    #[case(Some((true, Some("h264"))), false)]
    #[case(Some((false, None)), false)]
    #[case(None, false)]
    fn only_a_video_transcode_closes_the_session_gate(
        #[case] info: Option<(bool, Option<&str>)>,
        #[case] transcodes: bool,
    ) {
        let session = SessionInfoDto {
            transcoding_info: info.map(|(is_video_direct, video_codec)| {
                ferrofin_model::session::TranscodingInfo {
                    is_video_direct,
                    video_codec: video_codec.map(str::to_owned),
                    ..Default::default()
                }
            }),
            ..SessionInfoDto::default()
        };
        assert_eq!(
            transcodes_video(&[SessionInfoDto::default(), session]),
            transcodes
        );
        assert!(!transcodes_video(&[]));
    }

    /// The server's configuration, as given: its encoding options, or an
    /// error reading them.
    struct Configuration(Option<EncodingOptions>);

    #[async_trait]
    impl ServerConfigurationManager for Configuration {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("hardware decode reads no application path")
        }
        async fn configuration(
            &self,
        ) -> Result<
            Arc<ferrofin_model::configuration::ServerConfiguration>,
            ferrofin_traits::error::ServiceError,
        > {
            unreachable!("hardware decode reads the encoding options only")
        }
        async fn update_configuration(
            &self,
            _: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            unreachable!("hardware decode saves nothing")
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ferrofin_traits::error::ServiceError>
        {
            unreachable!("hardware decode reads no branding")
        }
        async fn update_branding(
            &self,
            _: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            unreachable!("hardware decode saves nothing")
        }
        async fn get_encoding_options(
            &self,
        ) -> Result<EncodingOptions, ferrofin_traits::error::ServiceError> {
            self.0
                .clone()
                .ok_or_else(|| ferrofin_traits::error::ServiceError::backend("unreadable"))
        }
    }

    /// The server's gates: its encoding options as read (none when they
    /// cannot be), its ffmpeg's hwaccels, and every scan in software until the
    /// session manager is set.
    #[tokio::test]
    async fn the_servers_gates_stay_closed_until_they_can_be_read() {
        let gates = ServerHardwareGates::new(
            Arc::new(Configuration(Some(EncodingOptions::default()))),
            Arc::new(ferrofin_traits::media_encoding::NoEncoders),
        );
        assert_eq!(
            gates.encoding_options().await,
            Some(EncodingOptions::default())
        );
        assert!(!gates.supports_hwaccel("vaapi"));
        assert!(gates.transcodes_video().await, "no sessions yet");
        let unreadable = ServerHardwareGates::new(
            Arc::new(Configuration(None)),
            Arc::new(ferrofin_traits::media_encoding::NoEncoders),
        );
        assert_eq!(unreadable.encoding_options().await, None);
    }

    /// The input is the method, then `-xerror`; a 10-bit stream is marked for
    /// the keyframe scan's conversion.
    #[test]
    fn the_input_is_the_method_and_xerror() {
        let encoding = EncodingOptions {
            hardware_decoding_codecs: vec!["hevc".to_owned()],
            enable_decoding_color_depth10_hevc: true,
            ..EncodingOptions::default()
        };
        let method = vec!["-hwaccel".to_owned(), "cuda".to_owned()];
        assert_eq!(hwaccel(&method), Some("cuda"));
        assert_eq!(hwaccel(&[]), None);
        let input = HardwareInput::of(
            &encoding,
            method.clone(),
            Some(&stream("hevc", Some("yuv420p10le"))),
        );
        assert_eq!(
            input,
            Some(HardwareInput {
                args: vec![
                    "-hwaccel".to_owned(),
                    "cuda".to_owned(),
                    "-xerror".to_owned()
                ],
                ten_bit: true,
            })
        );
        let eight_bit = HardwareInput::of(
            &encoding,
            method.clone(),
            Some(&stream("hevc", Some("yuv420p"))),
        );
        assert!(eight_bit.is_some_and(|input| !input.ten_bit));
        assert_eq!(
            HardwareInput::of(&encoding, method, Some(&stream("h264", Some("yuv420p")))),
            None
        );
    }
}
