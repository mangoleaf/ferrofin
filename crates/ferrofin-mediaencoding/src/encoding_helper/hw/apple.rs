//! The VideoToolbox filter chain.
//!
//! Port of C# `EncodingHelper.GetAppleVidFilterChain` and
//! `GetAppleVidFiltersPreferred` (`v12.4`).
//!
//! VideoToolbox scales, rotates, deinterlaces, tone-maps and composites
//! subtitles on the GPU (`scale_vt`, `transpose_vt`, `yadif_videotoolbox`,
//! `tonemap_videotoolbox`, `overlay_videotoolbox`). Where the frames come from
//! decides the head of the chain and where they go decides its tail:
//!
//! | decode | frames arrive as | head |
//! |---|---|---|
//! | VideoToolbox, ffmpeg ≥ 7.0.1 | `videotoolbox_vld` surfaces | nothing |
//! | VideoToolbox, older ffmpeg, or software | system memory | `format=…,hwupload` |
//!
//! and a software encoder takes them back with `hwdownload,format=nv12`, behind
//! the subtitle overlay when there is one (a departure from upstream, see
//! `download_for_software_encoder`).

use ferrofin_model::entities::HardwareAccelerationType;

use super::capabilities::FfmpegCapabilities;
use super::contains;
use super::filters::{
    alpha_src_filter, graphical_sub_preprocess_filters, hw_deinterlace_filter, hw_scale_filter,
    video_transpose_direction,
};
use super::nvidia::{MAX_ASS_SUBTITLE_FRAMERATE, STATIC_SUBTITLE_FRAMERATE};
use super::support::is_videotoolbox_full_supported;
use super::sw_chain::{ChainInput, FilterChain, SubtitleOverlay, sw_vid_filter_chain};
use super::tonemap::hw_tonemap_filter;
use super::versions::MIN_FFMPEG_WORKING_VT_HW_SURFACE;

/// The colour arguments that make `scale_vt` tone-map to SDR BT.709 while it
/// scales. Port of C#'s `VtTonemapArgs`.
pub const VT_TONEMAP_ARGS: &str = "color_matrix=bt709:color_primaries=bt709:color_transfer=bt709";

/// The VideoToolbox filter chain, falling back to software when the pipeline
/// cannot run. Port of `GetAppleVidFilterChain`.
///
/// Upstream calls the fallback the "legacy videotoolbox pipeline": a job that
/// neither decodes nor encodes on VideoToolbox, an ffmpeg without the
/// VideoToolbox filters, or one without `alphasrc` gets the software chain,
/// still behind the VideoToolbox decoder when there is one.
#[must_use]
pub fn apple_vid_filter_chain(input: &ChainInput<'_>) -> FilterChain {
    if input.options.hardware_acceleration_type != HardwareAccelerationType::videotoolbox {
        return FilterChain::default();
    }

    let is_vt_decoder = contains(input.video_decoder, "videotoolbox");
    let is_vt_encoder = contains(input.video_encoder, "videotoolbox");

    if !(is_vt_encoder || is_vt_decoder) || !is_preferred_chain_available(input.caps) {
        return sw_vid_filter_chain(input);
    }

    apple_vid_filters_preferred(input)
}

/// Whether [`apple_vid_filter_chain`] runs the VideoToolbox pipeline proper
/// for a job that decodes or encodes on VideoToolbox: on macOS, with an ffmpeg
/// that has the VideoToolbox filters and `alphasrc`. Otherwise it falls back
/// to the software chain, whose frames are in system memory.
#[must_use]
pub fn is_preferred_chain_available(caps: &FfmpegCapabilities) -> bool {
    caps.platform().is_macos()
        && is_videotoolbox_full_supported(caps)
        && caps.supports_filter("alphasrc")
}

/// The VideoToolbox and Metal pipeline proper. Port of
/// `GetAppleVidFiltersPreferred`.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "one linear pipeline in ffmpeg's own filter order, as upstream \
              writes it; splitting it would scatter the frame-location state"
)]
pub fn apple_vid_filters_preferred(input: &ChainInput<'_>) -> FilterChain {
    let caps = input.caps;
    let options = input.options;

    let is_vt_encoder = contains(input.video_encoder, "videotoolbox");
    let is_vt_decoder = contains(input.video_decoder, "videotoolbox");
    let is_mjpeg_encoder = contains(input.video_encoder, "mjpeg");

    let do_vt_tonemap = input.vt_tonemap_available;
    let do_metal_tonemap = !do_vt_tonemap && input.do_hw_tonemap;
    let using_hw_surface = is_vt_decoder && caps.ffmpeg_at_least(MIN_FFMPEG_WORKING_VT_HW_SURFACE);

    let rotation = input.rotation.unwrap_or(0);
    let transpose_dir = if rotation == 0 {
        ""
    } else {
        video_transpose_direction(input.rotation)
    };
    let do_vt_transpose = !transpose_dir.is_empty() && caps.supports_filter("transpose_vt");
    let swap = rotation.abs() == 90 && do_vt_transpose;
    let (in_w, in_h) = if swap {
        (input.video_height, input.video_width)
    } else {
        (input.video_width, input.video_height)
    };

    // P010 for the Metal tonemap, otherwise an 8-bit output. A source whose
    // pixel format is unknown counts as not yuv420p, as `string.Equals(null,
    // …)` does.
    let is_pixel_format = |format: &str| {
        input
            .pixel_format
            .is_some_and(|f| f.eq_ignore_ascii_case(format))
    };
    let scale_format = if is_pixel_format("yuv420p") {
        ""
    } else if do_metal_tonemap {
        if is_pixel_format("yuv420p10le") {
            ""
        } else {
            "p010le"
        }
    } else {
        "nv12"
    };

    let mut hw_scale = hw_scale_filter(
        "scale",
        "vt",
        Some(scale_format),
        false,
        in_w,
        in_h,
        input.requested,
    );

    let mut chain = FilterChain::default();

    if input.deinterlace {
        chain.main.push(hw_deinterlace_filter(
            caps,
            options,
            input.reference_frame_rate,
            "videotoolbox",
        ));
    }

    if do_vt_transpose {
        chain.main.push(format!("transpose_vt=dir={transpose_dir}"));
    }

    if do_vt_tonemap {
        // scale_vt scales and tone-maps in one pass, as vpp_qsv does.
        hw_scale = if hw_scale.is_empty() {
            format!("scale_vt={VT_TONEMAP_ARGS}")
        } else {
            format!("{hw_scale}:{VT_TONEMAP_ARGS}")
        };
    }

    chain.main.push(hw_scale);

    if do_metal_tonemap {
        chain.main.push(hw_tonemap_filter(
            caps,
            options,
            "videotoolbox",
            Some("nv12"),
            is_mjpeg_encoder,
        ));
    }

    match input.subtitle {
        SubtitleOverlay::Graphical { width, height } => {
            chain.sub.push(graphical_sub_preprocess_filters(
                in_w,
                in_h,
                width,
                height,
                input.requested,
            ));
            chain.sub.push("format=bgra".to_owned());
        }
        SubtitleOverlay::Text {
            alpha_sub2video,
            is_ass,
            ..
        } => {
            let sub_framerate = if is_ass {
                input
                    .real_frame_rate
                    .unwrap_or(25.0)
                    .min(MAX_ASS_SUBTITLE_FRAMERATE)
            } else {
                STATIC_SUBTITLE_FRAMERATE
            };
            chain.sub.push(alpha_src_filter(
                in_w,
                in_h,
                input.requested,
                Some(sub_framerate),
                input.start_time_ticks,
            ));
            chain.sub.push("format=bgra".to_owned());
            chain.sub.push(alpha_sub2video.to_owned());
        }
        SubtitleOverlay::None => {}
    }
    let has_subtitle = input.subtitle.is_some();
    if has_subtitle {
        chain.sub.push("hwupload".to_owned());
        chain
            .overlay
            .push("overlay_videotoolbox=eof_action=pass:repeatlast=0".to_owned());
    }

    if using_hw_surface {
        if !is_vt_encoder {
            download_for_software_encoder(&mut chain, has_subtitle);
        }
        return chain;
    }

    // An ffmpeg older than 7.0.1 has broken VideoToolbox surfaces, so the
    // frames arrive in memory and are uploaded first. Upstream's comment: "this
    // will pass-through automatically if in/out format matches".
    let need_filtering = [&chain.main, &chain.sub, &chain.overlay]
        .iter()
        .any(|list| list.iter().any(|f| !f.is_empty()));
    if need_filtering {
        chain.main.insert(0, "hwupload".to_owned());
        chain
            .main
            .insert(0, "format=nv12|p010le|videotoolbox_vld".to_owned());
        if !is_vt_encoder {
            download_for_software_encoder(&mut chain, has_subtitle);
        }
    }

    chain
}

/// Brings the frames back to system memory for a software encoder.
///
/// Departs from upstream, which always appends the download to the main
/// chain, so with a burned-in subtitle the overlay is handed system-memory
/// frames. `overlay_videotoolbox` takes VideoToolbox frames only, and
/// jellyfin-ffmpeg refuses that graph ("Impossible to convert between the
/// formats supported by the filter 'Parsed_format_6' and the filter
/// 'auto_scale_0'"; jellyfin-ffmpeg 8.1.3 on an M2 Pro, macOS 15.7.7,
/// 2026-12-21). So with a subtitle the download follows the overlay, as the
/// VAAPI chain's does behind its own overlay. On that Mac the ASS and PGS
/// tracks then burn in where they belong, in their own colours.
fn download_for_software_encoder(chain: &mut FilterChain, has_subtitle: bool) {
    let tail = if has_subtitle {
        &mut chain.overlay
    } else {
        &mut chain.main
    };
    tail.push("hwdownload".to_owned());
    tail.push("format=nv12".to_owned());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{FfmpegVersion, REQUIRED_FILTERS};
    use crate::encoding_helper::hw::capabilities::{FfmpegCapabilities, Platform};
    use crate::encoding_helper::hw::decoder::RequestedSize;
    use ferrofin_model::configuration::EncodingOptions;
    use rstest::rstest;

    // Hand-derived from the C# (`GetAppleVidFilterChain`,
    // `GetAppleVidFiltersPreferred`, v12.4). Upstream ships no tests.

    const VT_DECODER: &str =
        " -hwaccel videotoolbox -hwaccel_output_format videotoolbox_vld -noautorotate";

    fn caps_with(version: FfmpegVersion, filters: &[&str]) -> FfmpegCapabilities {
        FfmpegCapabilities::builder()
            .platform(Platform::MacOs)
            .arm64(true)
            .hwaccels(["videotoolbox"])
            .filters(
                REQUIRED_FILTERS
                    .into_iter()
                    .filter(|f| !filters.contains(f)),
            )
            .all_filter_options(true)
            .ffmpeg_version(version)
            .build()
    }

    fn caps() -> FfmpegCapabilities {
        caps_with(FfmpegVersion::with_build(7, 0, 1), &[])
    }

    fn options() -> EncodingOptions {
        EncodingOptions {
            hardware_acceleration_type: HardwareAccelerationType::videotoolbox,
            ..EncodingOptions::default()
        }
    }

    fn input<'a>(
        caps: &'a FfmpegCapabilities,
        options: &'a EncodingOptions,
        decoder: &'a str,
        encoder: &'a str,
    ) -> ChainInput<'a> {
        ChainInput {
            caps,
            options,
            video_encoder: encoder,
            video_decoder: decoder,
            video_width: Some(1920),
            video_height: Some(1080),
            requested: RequestedSize {
                max_width: Some(1280),
                ..RequestedSize::default()
            },
            three_d_format: None,
            rotation: None,
            color_transfer: None,
            reference_frame_rate: Some(25.0),
            real_frame_rate: Some(25.0),
            start_time_ticks: 0,
            deinterlace: false,
            do_sw_tonemap: false,
            do_hw_tonemap: false,
            vpp_tonemap_available: false,
            vulkan_tonemap_available: false,
            vt_tonemap_available: false,
            pixel_format: Some("yuv420p"),
            source_codec: Some("h264"),
            requires_dovi_reshaping: false,
            is_hevc_rext: false,
            subtitle: SubtitleOverlay::None,
        }
    }

    fn chain(input: &ChainInput<'_>) -> FilterChain {
        let mut chain = apple_vid_filter_chain(input);
        chain.main.retain(|f| !f.is_empty());
        chain
    }

    #[test]
    fn an_sdr_decode_scales_on_the_gpu_and_downloads_for_a_software_encoder() {
        let (caps, options) = (caps(), options());
        let chain = chain(&input(&caps, &options, VT_DECODER, "libx264"));
        assert_eq!(
            chain.main,
            ["scale_vt=w=1280:h=720", "hwdownload", "format=nv12"]
        );
        assert!(chain.sub.is_empty() && chain.overlay.is_empty());
    }

    #[test]
    fn a_videotoolbox_encoder_keeps_the_frames_on_the_gpu() {
        let (caps, options) = (caps(), options());
        let chain = chain(&input(&caps, &options, VT_DECODER, "h264_videotoolbox"));
        assert_eq!(chain.main, ["scale_vt=w=1280:h=720"]);
    }

    #[test]
    fn a_10_bit_source_is_scaled_to_8_bit_nv12() {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.pixel_format = Some("yuv420p10le");
        assert_eq!(
            chain(&job).main,
            [
                "scale_vt=w=1280:h=720:format=nv12",
                "hwdownload",
                "format=nv12"
            ]
        );
        // An unknown format counts as not yuv420p.
        job.pixel_format = None;
        assert_eq!(chain(&job).main[0], "scale_vt=w=1280:h=720:format=nv12");
    }

    #[test]
    fn the_videotoolbox_tonemap_rides_on_scale_vt() {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.pixel_format = Some("yuv420p10le");
        job.vt_tonemap_available = true;
        // Wins over the Metal tonemap when both apply.
        job.do_hw_tonemap = true;
        assert_eq!(
            chain(&job).main,
            [
                format!("scale_vt=w=1280:h=720:format=nv12:{VT_TONEMAP_ARGS}"),
                "hwdownload".to_owned(),
                "format=nv12".to_owned()
            ]
        );
        // Without a size change, scale_vt still runs for the tonemap alone.
        job.requested = RequestedSize::default();
        job.pixel_format = Some("yuv420p");
        assert_eq!(chain(&job).main[0], format!("scale_vt={VT_TONEMAP_ARGS}"));
    }

    #[rstest]
    #[case::ten_bit_source("yuv420p10le", "scale_vt=w=1280:h=720")]
    #[case::other_hdr_format("p010le", "scale_vt=w=1280:h=720:format=p010le")]
    fn the_metal_tonemap_reads_p010(#[case] format: &str, #[case] scale: &str) {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.pixel_format = Some(format);
        job.do_hw_tonemap = true;
        let main = chain(&job).main;
        assert_eq!(main[0], scale);
        assert!(main[1].starts_with("tonemap_videotoolbox="), "{main:?}");
        assert!(main[1].contains("format=nv12"), "{main:?}");
        assert_eq!(main[2..], ["hwdownload", "format=nv12"]);
    }

    #[test]
    fn a_rotation_transposes_on_the_gpu_and_scales_the_rotated_shape() {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.rotation = Some(90);
        // The scaler sees the rotated 1080x1920 frame: under a 720 cap that is
        // 720x1280.
        job.requested.max_width = Some(720);
        assert_eq!(
            chain(&job).main,
            [
                "transpose_vt=dir=cclock",
                "scale_vt=w=720:h=1280",
                "hwdownload",
                "format=nv12"
            ]
        );
    }

    #[test]
    fn without_transpose_vt_the_rotation_is_not_applied_on_the_gpu() {
        let caps = caps_with(FfmpegVersion::with_build(7, 0, 1), &["transpose_vt"]);
        let options = options();
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.rotation = Some(90);
        let main = chain(&job).main;
        assert!(!main.iter().any(|f| f.contains("transpose")), "{main:?}");
        assert_eq!(main[0], "scale_vt=w=1280:h=720");
    }

    #[test]
    fn deinterlacing_runs_first_on_the_gpu() {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.deinterlace = true;
        let main = chain(&job).main;
        assert_eq!(main[0], "yadif_videotoolbox=0:-1:0", "{main:?}");
        assert_eq!(main[1], "scale_vt=w=1280:h=720");
    }

    #[test]
    fn a_text_subtitle_is_drawn_on_alphasrc_and_overlaid_on_the_gpu() {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.subtitle = SubtitleOverlay::Text {
            plain: "subtitles=f=plain",
            alpha_sub2video: "subtitles=f=alpha:alpha=1:sub2video=1",
            is_ass: false,
        };
        let chain = chain(&job);
        assert_eq!(chain.sub.len(), 4, "{:?}", chain.sub);
        assert!(chain.sub[0].starts_with("alphasrc="), "{:?}", chain.sub);
        assert!(chain.sub[0].contains(":r=10"), "{:?}", chain.sub);
        assert_eq!(
            chain.sub[1..],
            [
                "format=bgra",
                "subtitles=f=alpha:alpha=1:sub2video=1",
                "hwupload"
            ]
        );
        // The software encoder's download follows the overlay, which takes
        // VideoToolbox frames only (see `download_for_software_encoder`).
        assert_eq!(
            chain.overlay,
            [
                "overlay_videotoolbox=eof_action=pass:repeatlast=0",
                "hwdownload",
                "format=nv12"
            ]
        );
        assert_eq!(chain.main, ["scale_vt=w=1280:h=720"]);
    }

    #[test]
    fn a_videotoolbox_encoder_takes_the_overlay_on_the_gpu() {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "h264_videotoolbox");
        job.subtitle = SubtitleOverlay::Text {
            plain: "",
            alpha_sub2video: "subtitles=f=a",
            is_ass: true,
        };
        let chain = chain(&job);
        assert_eq!(
            chain.overlay,
            ["overlay_videotoolbox=eof_action=pass:repeatlast=0"]
        );
        assert_eq!(chain.main, ["scale_vt=w=1280:h=720"]);
    }

    #[test]
    fn an_ffmpeg_before_7_0_1_downloads_after_the_overlay_too() {
        let caps = caps_with(FfmpegVersion::new(7, 0), &[]);
        let options = options();
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.subtitle = SubtitleOverlay::Graphical {
            width: Some(1920),
            height: Some(1080),
        };
        let chain = chain(&job);
        assert_eq!(
            chain.main,
            [
                "format=nv12|p010le|videotoolbox_vld",
                "hwupload",
                "scale_vt=w=1280:h=720"
            ]
        );
        assert_eq!(
            chain.overlay,
            [
                "overlay_videotoolbox=eof_action=pass:repeatlast=0",
                "hwdownload",
                "format=nv12"
            ]
        );
    }

    #[test]
    fn an_ass_subtitle_follows_the_video_frame_rate() {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.real_frame_rate = Some(23.976);
        job.subtitle = SubtitleOverlay::Text {
            plain: "",
            alpha_sub2video: "subtitles=f=a",
            is_ass: true,
        };
        let sub = chain(&job).sub;
        assert!(sub[0].contains(":r=23.976"), "{sub:?}");
    }

    #[test]
    fn a_graphical_subtitle_is_fitted_uploaded_and_overlaid() {
        let (caps, options) = (caps(), options());
        let mut job = input(&caps, &options, VT_DECODER, "libx264");
        job.subtitle = SubtitleOverlay::Graphical {
            width: Some(1920),
            height: Some(1080),
        };
        let chain = chain(&job);
        assert_eq!(chain.sub.len(), 3, "{:?}", chain.sub);
        assert!(chain.sub[0].starts_with("scale"), "{:?}", chain.sub);
        assert_eq!(chain.sub[1..], ["format=bgra", "hwupload"]);
        assert_eq!(
            chain.overlay,
            [
                "overlay_videotoolbox=eof_action=pass:repeatlast=0",
                "hwdownload",
                "format=nv12"
            ]
        );
    }

    #[test]
    fn an_ffmpeg_before_7_0_1_uploads_the_frames_first() {
        let caps = caps_with(FfmpegVersion::new(7, 0), &[]);
        let options = options();
        let chain = chain(&input(&caps, &options, VT_DECODER, "libx264"));
        assert_eq!(
            chain.main,
            [
                "format=nv12|p010le|videotoolbox_vld",
                "hwupload",
                "scale_vt=w=1280:h=720",
                "hwdownload",
                "format=nv12"
            ]
        );
    }

    #[test]
    fn an_old_ffmpeg_with_nothing_to_filter_adds_nothing() {
        let caps = caps_with(FfmpegVersion::new(7, 0), &[]);
        let options = options();
        let mut job = input(&caps, &options, VT_DECODER, "h264_videotoolbox");
        job.requested = RequestedSize::default();
        assert_eq!(chain(&job).main, Vec::<String>::new());
    }

    #[rstest]
    #[case::no_videotoolbox_filters(&["overlay_videotoolbox"])]
    #[case::no_alphasrc(&["alphasrc"])]
    #[case::no_scale_vt(&["scale_vt"])]
    fn a_build_without_the_filters_takes_the_legacy_software_chain(#[case] missing: &[&str]) {
        let caps = caps_with(FfmpegVersion::with_build(7, 0, 1), missing);
        let options = options();
        let main = chain(&input(&caps, &options, VT_DECODER, "libx264")).main;
        assert!(
            !main
                .iter()
                .any(|f| f.contains("_vt") || f.contains("videotoolbox")),
            "{main:?}"
        );
        // The software chain behind a hardware decoder outputs nv12.
        assert!(main.iter().any(|f| f == "format=nv12"), "{main:?}");
    }

    #[test]
    fn a_job_touching_no_videotoolbox_takes_the_software_chain() {
        let (caps, options) = (caps(), options());
        let main = chain(&input(&caps, &options, "", "libx264")).main;
        assert!(main.iter().any(|f| f == "format=yuv420p"), "{main:?}");
        assert!(!main.iter().any(|f| f.contains("_vt")), "{main:?}");
    }

    #[test]
    fn off_macos_the_preferred_chain_never_runs() {
        let caps = FfmpegCapabilities::builder()
            .platform(Platform::Linux)
            .hwaccels(["videotoolbox"])
            .filters(REQUIRED_FILTERS)
            .ffmpeg_version(FfmpegVersion::with_build(7, 0, 1))
            .build();
        let options = options();
        let main = chain(&input(&caps, &options, VT_DECODER, "libx264")).main;
        assert!(!main.iter().any(|f| f.contains("_vt")), "{main:?}");
    }

    #[test]
    fn another_accelerator_gets_no_chain_here() {
        let caps = caps();
        let options = EncodingOptions {
            hardware_acceleration_type: HardwareAccelerationType::nvenc,
            ..EncodingOptions::default()
        };
        assert_eq!(
            apple_vid_filter_chain(&input(&caps, &options, VT_DECODER, "libx264")),
            FilterChain::default()
        );
    }
}
