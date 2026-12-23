//! Rolling HLS cleanup from Jellyfin's `TranscodingSegmentCleaner`.
//!
//! Retention follows finalized segment responses, independently of the final
//! job teardown. A job owns its timer, which reads live encoding settings.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ferrofin_model::configuration::EncodingOptions;
use ferrofin_model::entities::HardwareAccelerationType;
use ferrofin_model::media_info::MediaProtocol;
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::media_encoding::TranscodingJobType;

use crate::encoder::FfmpegVersion;
use crate::encoding_helper::EncodingJobInfo;
use crate::encoding_helper::hw::versions::{
    MIN_FFMPEG_FPS_MODE_OPTION, MIN_FFMPEG_READRATE_CATCHUP_OPTION, MIN_FFMPEG_READRATE_OPTION,
};

use super::segment_transcoder::TranscodeChild;
use super::throttler::effective_input_protocol;

const CLEAN_INTERVAL: Duration = Duration::from_secs(20);
const DELETE_DELAY: Duration = Duration::from_millis(1500);
const MIN_RUNTIME_TICKS: i64 = 300 * ferrofin_util::ticks::TICKS_PER_SECOND;

/// The input timestamp-sync options `EncodingHelper.AttachMediaSourceInfo`
/// selects and `GetInputModifier` emits ahead of the pacing: a native-rate
/// source that is not a segmented live stream (and a local `wtv` file) syncs
/// audio with `-async 1` and, below ffmpeg 5.1 or on a version that cannot be
/// read (`-fps_mode` cannot be an input option), video with `-vsync -1`; a
/// `wma` or `asf` container adds the audio sync without the video sync. The
/// container is the job's input container, the probed one upstream's
/// `mediaSource.Container` is, not the file's extension.
#[must_use]
pub fn input_sync_arguments(
    state: &EncodingJobInfo,
    version: Option<FfmpegVersion>,
) -> Vec<String> {
    let source = &state.media_source;
    let container_is = |name: &str| {
        state
            .input_container
            .as_deref()
            .is_some_and(|container| container.eq_ignore_ascii_case(name))
    };
    let video_sync = (source.read_at_native_framerate && !state.is_segmented_live_stream())
        || (source.protocol == MediaProtocol::File && container_is("wtv"));
    let mut arguments = Vec::new();
    // Upstream: "Seeing some stuttering when transcoding wma to audio-only HLS".
    if video_sync || container_is("wma") || container_is("asf") {
        arguments.extend(["-async".to_owned(), "1".to_owned()]);
    }
    if video_sync && version.is_none_or(|version| version < MIN_FFMPEG_FPS_MODE_OPTION) {
        arguments.extend(["-vsync".to_owned(), "-1".to_owned()]);
    }
    arguments
}

/// The input options `GetInputModifier` emits that the source itself drives:
/// an RTSP input's transport options (preferring TCP, as the probe does), one
/// `-fflags` joining `+igndts` (`IgnoreInputDts`), `+ignidx`
/// (`IgnoreInputIndex`, an in-progress recording) and `+genpts`
/// (`GenPtsInput`, or a copied video stream), the input format (`-f`,
/// `GetInputFormat`) of a video request's container while any hardware
/// acceleration is configured, then the looping reconnect options for a
/// source that `RequiresLooping` (an M3U tuner with stream looping).
#[must_use]
pub fn input_source_arguments(state: &EncodingJobInfo, options: &EncodingOptions) -> Vec<String> {
    let source = &state.media_source;
    let mut arguments = Vec::new();
    if effective_input_protocol(state) == MediaProtocol::Rtsp {
        arguments
            .extend(["-rtsp_transport", "tcp+udp", "-rtsp_flags", "prefer_tcp"].map(str::to_owned));
    }
    let flags: String = [
        (source.ignore_dts, "+igndts"),
        (source.ignore_index, "+ignidx"),
        (
            source.gen_pts_input
                || EncodingJobInfo::is_copy_codec(state.output_video_codec.as_deref()),
            "+genpts",
        ),
    ]
    .into_iter()
    .filter_map(|(set, flag)| set.then_some(flag))
    .collect();
    if !flags.is_empty() {
        arguments.extend(["-fflags".to_owned(), flags]);
    }
    // Upstream also requires `state.VideoType == VideoFile`, a property it
    // never assigns, so its default passes for every job (as in
    // `throttler::eligible`); a disc rip's later `-f concat` wins.
    if state.is_input_video
        && options.hardware_acceleration_type != HardwareAccelerationType::none
        && let Some(format) = state
            .input_container
            .as_deref()
            .and_then(crate::encoding_helper::helper::input_format)
    {
        arguments.extend(["-f".to_owned(), format]);
    }
    if source.requires_looping {
        arguments.extend(
            [
                "-stream_loop",
                "-1",
                "-reconnect_at_eof",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_delay_max",
                "2",
            ]
            .map(str::to_owned),
        );
    }
    arguments
}

/// Input pacing required by `EncodingHelper.GetInputModifier`.
///
/// Native-frame-rate sources use `-re`, except RTSP. With rolling deletion
/// enabled, copied video HLS instead reads at 10 times playback speed, keeping
/// ffmpeg alive long enough for retention to follow the consumer. FFmpeg 8 adds
/// the pinned upstream catch-up option; older versions must not receive it.
#[must_use]
pub fn input_rate_arguments(
    state: &EncodingJobInfo,
    options: &EncodingOptions,
    version: Option<FfmpegVersion>,
) -> Vec<String> {
    let mut arguments = Vec::new();
    let rate = if state.media_source.read_at_native_framerate
        && effective_input_protocol(state) != MediaProtocol::Rtsp
    {
        arguments.push("-re".to_owned());
        1
    } else if options.enable_segment_deletion
        && state.video_stream.is_some()
        && state.transcoding_type == TranscodingJobType::Hls
        && EncodingJobInfo::is_copy_codec(state.output_video_codec.as_deref())
        && version.is_some_and(|version| version >= MIN_FFMPEG_READRATE_OPTION)
    {
        arguments.extend(["-readrate".to_owned(), "10".to_owned()]);
        10
    } else {
        0
    };
    if rate > 0 && version.is_some_and(|version| version >= MIN_FFMPEG_READRATE_CATCHUP_OPTION) {
        arguments.extend(["-readrate_catchup".to_owned(), (rate * 100).to_string()]);
    }
    arguments
}

pub(crate) fn eligible(state: &EncodingJobInfo) -> bool {
    matches!(
        effective_input_protocol(state),
        MediaProtocol::File | MediaProtocol::Http
    ) && state.is_input_video
        && state.transcoding_type == TranscodingJobType::Hls
        && state
            .run_time_ticks
            .is_some_and(|runtime| runtime >= MIN_RUNTIME_TICKS)
}

/// Map of `segment_index → end_position_ticks` reported when a client
/// finishes downloading each HLS segment.
type ServedSegments = std::sync::Mutex<std::collections::HashMap<i64, i64>>;

/// Returns the highest segment index whose end position is at or before
/// `position_ticks`. Init segments (index < 0) are ignored.
fn highest_served_segment_ending_at_or_before(
    served: &ServedSegments,
    position_ticks: i64,
) -> Option<i64> {
    served
        .lock()
        .expect("served_segments lock poisoned")
        .iter()
        .filter(|(index, end_ticks)| **index >= 0 && **end_ticks <= position_ticks)
        .map(|(index, _)| *index)
        .max()
}

fn maximum_deleted_index(
    options: &EncodingOptions,
    download_position_ticks: Option<i64>,
    served: &ServedSegments,
) -> Option<i64> {
    if !options.enable_segment_deletion {
        return None;
    }
    let keep_ticks = i64::from(options.segment_keep_seconds.max(20)) * 10_000_000;
    let download_ticks = download_position_ticks.unwrap_or(0);
    if download_ticks <= keep_ticks {
        return None;
    }
    let boundary = download_ticks - keep_ticks;
    let index = highest_served_segment_ending_at_or_before(served, boundary)?;
    (index > 0).then_some(index)
}

fn segment_index(path: &Path, playlist_stem: &str) -> Option<i64> {
    // The source removes ALL ordinal occurrences of the playlist stem, then
    // parses the basename as Int64. It does not filter by segment extension.
    path.file_stem()?
        .to_str()?
        .replace(playlist_stem, "")
        .trim_matches(|character| matches!(character, '\u{0009}'..='\u{000d}' | ' '))
        .parse()
        .ok()
}

#[cfg(test)]
fn delete_segments(playlist: &Path, maximum: i64) -> std::io::Result<()> {
    delete_segments_with(
        playlist,
        maximum,
        &|path| std::fs::remove_file(path),
        &|| false,
    )
}

fn delete_segments_with(
    playlist: &Path,
    maximum: i64,
    remove_file: &dyn Fn(&Path) -> std::io::Result<()>,
    stopped: &dyn Fn() -> bool,
) -> std::io::Result<()> {
    let directory = playlist.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "playlist has no parent")
    })?;
    let stem = playlist
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "playlist has no stem")
        })?;
    let mut first_error = None;
    for entry in std::fs::read_dir(directory)? {
        if stopped() {
            break;
        }
        let entry = entry?;
        let path = entry.path();
        if !segment_index(&path, stem).is_some_and(|index| index >= 0 && index <= maximum) {
            continue;
        }
        // GetFilePaths selects files; a directory with a numeric name is not
        // an HLS segment file and must not be recursively removed.
        if entry.file_type()?.is_dir() {
            continue;
        }
        tracing::debug!(path = %path.display(), "deleting expired HLS segment");
        if let Err(error) = remove_file(&path) {
            tracing::debug!(path = %path.display(), %error, "deleting HLS segment failed");
            // Like the source aggregate, one failed removal does not prevent
            // attempts to remove the other matching files.
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

type DownloadPosition = dyn Fn() -> Option<i64> + Send + Sync;

/// Dropping the owned task cancels its next tick or pending deletion delay.
/// A removal batch stops between files; an already running unlink may finish.
/// Normal process exit stops at the next tick.
pub(crate) struct SegmentCleanerTask {
    task: tokio::task::JoinHandle<()>,
    stopped: Arc<AtomicBool>,
}

impl SegmentCleanerTask {
    pub(crate) fn start(
        child: Arc<dyn TranscodeChild>,
        config: Arc<dyn ServerConfigurationManager>,
        playlist: PathBuf,
        download_position: Arc<DownloadPosition>,
        served_segments: Arc<ServedSegments>,
    ) -> Self {
        Self::start_with_timing(
            child,
            config,
            playlist,
            download_position,
            served_segments,
            CLEAN_INTERVAL,
            DELETE_DELAY,
        )
    }

    fn start_with_timing(
        child: Arc<dyn TranscodeChild>,
        config: Arc<dyn ServerConfigurationManager>,
        playlist: PathBuf,
        download_position: Arc<DownloadPosition>,
        served_segments: Arc<ServedSegments>,
        interval: Duration,
        delete_delay: Duration,
    ) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = Arc::clone(&stopped);
        let first_tick = tokio::time::Instant::now() + interval;
        let task = tokio::spawn(async move {
            let mut timer = tokio::time::interval_at(first_tick, interval);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                timer.tick().await;
                if child.has_exited() {
                    return;
                }
                let options = match config.get_encoding_options().await {
                    Ok(options) => options,
                    Err(error) => {
                        tracing::debug!(%error, "reading HLS retention settings failed");
                        continue;
                    }
                };
                let Some(maximum) =
                    maximum_deleted_index(&options, download_position(), &served_segments)
                else {
                    continue;
                };
                tracing::debug!(
                    path = %playlist.display(),
                    maximum,
                    "scheduling expired HLS segment deletion"
                );
                tokio::time::sleep(delete_delay).await;
                // Directory enumeration and unlink are blocking operations.
                // Keep at most one batch per job off the HTTP executor. A
                // started blocking batch observes teardown between removals.
                let deleting_playlist = playlist.clone();
                let deleting_stopped = Arc::clone(&worker_stopped);
                let removal = tokio::task::spawn_blocking(move || {
                    if deleting_stopped.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    delete_segments_with(
                        &deleting_playlist,
                        maximum,
                        &|path| std::fs::remove_file(path),
                        &|| deleting_stopped.load(Ordering::Acquire),
                    )
                })
                .await;
                match removal {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::debug!(path = %playlist.display(), %error, "rolling HLS cleanup failed");
                    }
                    Err(error) => {
                        tracing::debug!(path = %playlist.display(), %error, "rolling HLS cleanup worker failed");
                    }
                }
            }
        });
        Self { task, stopped }
    }
}

impl Drop for SegmentCleanerTask {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use crate::transcoding::segment_transcoder::{
        FakeScript, FakeSegmentTranscoder, SegmentTranscoder, SpawnRequest,
    };

    fn state() -> EncodingJobInfo {
        EncodingJobInfo {
            display: crate::encoding_helper::TranscodeDisplayNames::default(),
            base_request: crate::encoding_helper::BaseEncodingJobOptions::default(),
            video_stream: Some(ferrofin_model::entities_media::MediaStream::default()),
            audio_stream: None,
            subtitle_stream: None,
            media_source: ferrofin_model::dto::MediaSourceInfo::default(),
            output_video_codec: Some("copy".to_owned()),
            output_audio_codec: None,
            output_video_bitrate: None,
            output_audio_bitrate: None,
            output_audio_channels: None,
            output_container: None,
            output_file_path: String::new(),
            input_container: None,
            is_input_video: true,
            subtitle_delivery_method: ferrofin_model::dlna::SubtitleDeliveryMethod::Encode,
            trimmed_subtitle_path: None,
            transcode_reasons: ferrofin_model::session::TranscodeReasons::empty(),
            run_time_ticks: Some(MIN_RUNTIME_TICKS),
            transcoding_type: TranscodingJobType::Hls,
            supported_video_codecs: Vec::new(),
            supported_audio_codecs: Vec::new(),
            supported_subtitle_codecs: Vec::new(),
            segment_length_secs: 6,
            wait_for_path: None,
            segment_container: Some("ts".to_owned()),
            play_session_id: None,
            device_id: None,
        }
    }

    #[test]
    fn cleaner_only_enrolls_the_pinned_eligible_job_families() {
        for protocol in [
            MediaProtocol::File,
            MediaProtocol::Http,
            MediaProtocol::Rtsp,
            MediaProtocol::Ftp,
        ] {
            for kind in [
                TranscodingJobType::Hls,
                TranscodingJobType::Dash,
                TranscodingJobType::Progressive,
            ] {
                for runtime in [None, Some(MIN_RUNTIME_TICKS - 1), Some(MIN_RUNTIME_TICKS)] {
                    for video in [false, true] {
                        let mut state = state();
                        state.media_source.protocol = protocol;
                        state.transcoding_type = kind;
                        state.run_time_ticks = runtime;
                        state.is_input_video = video;
                        assert_eq!(
                            eligible(&state),
                            matches!(protocol, MediaProtocol::File | MediaProtocol::Http)
                                && kind == TranscodingJobType::Hls
                                && runtime == Some(MIN_RUNTIME_TICKS)
                                && video
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cleaner_uses_input_video_identity_even_for_an_audio_only_output() {
        let mut state = state();
        state.video_stream = None;
        state.audio_stream = Some(ferrofin_model::entities_media::MediaStream::default());
        state.output_video_codec = None;
        assert!(
            eligible(&state),
            "input MediaType=Video remains eligible after audio-only output selection"
        );
        let options = EncodingOptions {
            enable_segment_deletion: true,
            ..EncodingOptions::default()
        };
        assert!(
            input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0))).is_empty(),
            "copy pacing independently requires a selected video stream"
        );
        state.is_input_video = false;
        assert!(!eligible(&state), "an actual audio input does not enroll");
    }

    #[test]
    fn encoder_protocol_only_overrides_when_an_encoder_path_exists() {
        let mut state = state();
        state.media_source.protocol = MediaProtocol::Rtsp;
        state.media_source.encoder_protocol = Some(MediaProtocol::File);
        assert!(!eligible(&state));
        state.media_source.encoder_path = Some(String::new());
        assert!(!eligible(&state));
        state.media_source.encoder_path = Some("/owned/buffer.ts".to_owned());
        assert!(eligible(&state));
        state.media_source.encoder_protocol = None;
        assert!(!eligible(&state));
        state.media_source.protocol = MediaProtocol::File;
        state.media_source.encoder_protocol = Some(MediaProtocol::Rtsp);
        assert!(!eligible(&state));
    }

    fn served_map(entries: &[(i64, i64)]) -> Arc<ServedSegments> {
        let map: std::collections::HashMap<i64, i64> = entries.iter().copied().collect();
        Arc::new(Mutex::new(map))
    }

    #[test]
    fn no_segments_returns_none() {
        let served = served_map(&[]);
        assert_eq!(
            highest_served_segment_ending_at_or_before(&served, i64::MAX),
            None
        );
    }

    #[test]
    fn init_segment_is_ignored() {
        let served = served_map(&[(-1, 0), (0, 60_000_000)]);
        assert_eq!(
            highest_served_segment_ending_at_or_before(&served, 0),
            None,
            "init segment (index -1) must not be returned"
        );
    }

    #[test]
    fn exact_position_is_included() {
        let served = served_map(&[(0, 60_000_000), (1, 120_000_000), (2, 180_000_000)]);
        assert_eq!(
            highest_served_segment_ending_at_or_before(&served, 120_000_000),
            Some(1),
            "a segment whose end ticks == the boundary is included"
        );
    }

    #[test]
    fn longer_than_desired_segments_work() {
        let served = served_map(&[(0, 80_000_000), (1, 200_000_000), (2, 250_000_000)]);
        assert_eq!(
            highest_served_segment_ending_at_or_before(&served, 150_000_000),
            Some(0),
            "variable-length segments: only the ones fully within boundary"
        );
        assert_eq!(
            highest_served_segment_ending_at_or_before(&served, 200_000_000),
            Some(1),
        );
    }

    #[test]
    fn deletion_uses_served_segments_not_arithmetic() {
        let options = EncodingOptions {
            enable_segment_deletion: true,
            segment_keep_seconds: 0,
            ..EncodingOptions::default()
        };
        let served = served_map(&[
            (0, 60_000_000),
            (1, 120_000_000),
            (2, 180_000_000),
            (3, 300_000_000),
        ]);
        assert_eq!(
            maximum_deleted_index(&options, None, &served),
            None,
            "no download position"
        );
        assert_eq!(
            maximum_deleted_index(&options, Some(-1), &served),
            None,
            "negative download position"
        );
        assert_eq!(
            maximum_deleted_index(&options, Some(200_000_000), &served),
            None,
            "download position equals the keep floor — no room"
        );
        assert_eq!(
            maximum_deleted_index(&options, Some(320_000_000), &served),
            Some(1),
            "120M ticks of served data ends at or before (320M - 200M)"
        );

        let mut opts2 = options;
        opts2.enable_segment_deletion = false;
        assert_eq!(
            maximum_deleted_index(&opts2, Some(3_600_000_000), &served),
            None,
            "deletion disabled"
        );
    }

    #[test]
    fn deletion_preserves_init_playlist_future_partial_and_other_job_files() {
        let dir = tempfile::tempdir().unwrap();
        let deleted = [
            "out0.ts",
            "out1.mp4",
            "out2.ts",
            "outout2.txt",
            "out+1.ts",
            "out 1 .ts",
            "0.ts",
        ];
        let kept = [
            "out-1.mp4",
            "out3.ts",
            "out2.ts.tmp",
            "out.m3u8",
            "out.log",
            "OTHER0.ts",
            "out9223372036854775808.ts",
            "out\u{00a0}1.ts",
        ];
        for name in deleted.iter().chain(&kept) {
            std::fs::write(dir.path().join(name), b"segment").unwrap();
        }
        std::fs::create_dir(dir.path().join("out1.dir")).unwrap();
        delete_segments(&dir.path().join("out.m3u8"), 2).unwrap();
        for name in deleted {
            assert!(!dir.path().join(name).exists(), "{name}");
        }
        for name in kept {
            assert!(dir.path().join(name).exists(), "{name}");
        }
        assert!(dir.path().join("out1.dir").is_dir());
        // The stem is matched ordinally, so `OUT0.ts` is another job's. It has
        // a directory of its own: a case-insensitive filesystem (APFS, macOS's
        // default) cannot hold it beside `out0.ts`.
        let other_case = tempfile::tempdir().unwrap();
        std::fs::write(other_case.path().join("OUT0.ts"), b"segment").unwrap();
        delete_segments(&other_case.path().join("out.m3u8"), 2).unwrap();
        assert!(other_case.path().join("OUT0.ts").exists());
        assert!(delete_segments(&dir.path().join("missing/out.m3u8"), 2).is_err());
        assert!(delete_segments(Path::new("/"), 2).is_err());
        assert!(delete_segments(Path::new("."), 2).is_err());
    }

    #[test]
    fn a_failed_removal_does_not_skip_other_matching_segments() {
        let dir = tempfile::tempdir().unwrap();
        let failed = dir.path().join("out0.ts");
        let removed = dir.path().join("out1.ts");
        std::fs::write(&failed, b"segment").unwrap();
        std::fs::write(&removed, b"segment").unwrap();
        let attempted = Mutex::new(Vec::new());
        let result = delete_segments_with(
            &dir.path().join("out.m3u8"),
            1,
            &|path| {
                attempted.lock().unwrap().push(path.to_owned());
                if path == failed {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "controlled removal failure",
                    ))
                } else {
                    std::fs::remove_file(path)
                }
            },
            &|| false,
        );
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(failed.exists());
        assert!(!removed.exists());
        let attempted = attempted.lock().unwrap();
        assert_eq!(attempted.len(), 2);
        assert!(attempted.contains(&failed));
        assert!(attempted.contains(&removed));
    }

    #[test]
    fn teardown_stops_a_removal_batch_between_files() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["out0.ts", "out1.ts"] {
            std::fs::write(dir.path().join(name), b"segment").unwrap();
        }
        let stopped = AtomicBool::new(false);
        let removed = Mutex::new(Vec::new());
        delete_segments_with(
            &dir.path().join("out.m3u8"),
            1,
            &|path| {
                std::fs::remove_file(path)?;
                removed.lock().unwrap().push(path.to_owned());
                stopped.store(true, Ordering::Release);
                Ok(())
            },
            &|| stopped.load(Ordering::Acquire),
        )
        .unwrap();
        assert_eq!(removed.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// `AttachMediaSourceInfo` + `GetInputModifier`: a native-rate source that
    /// is not a segmented live stream (or a local `wtv` file) syncs audio with
    /// `-async 1`, and video with `-vsync -1` only below ffmpeg 5.1, which an
    /// unreadable version counts as (C#'s `null < version` is true).
    #[test]
    fn native_rate_sources_sync_their_input_timestamps() {
        let mut state = state();
        // Nothing to sync for an ordinary file.
        let found = input_sync_arguments(&state, None);
        assert!(found.is_empty(), "{found:?}");

        state.media_source.read_at_native_framerate = true;
        state.run_time_ticks = Some(600 * 10_000_000);
        assert_eq!(
            input_sync_arguments(&state, None),
            ["-async", "1", "-vsync", "-1"]
        );
        assert_eq!(
            input_sync_arguments(&state, Some(FfmpegVersion::new(5, 0))),
            ["-async", "1", "-vsync", "-1"]
        );
        assert_eq!(
            input_sync_arguments(&state, Some(FfmpegVersion::new(5, 1))),
            ["-async", "1"]
        );
        // A segmented live stream (HLS, no runtime) is excluded.
        state.transcoding_type = TranscodingJobType::Hls;
        state.run_time_ticks = None;
        let found = input_sync_arguments(&state, None);
        assert!(found.is_empty(), "{found:?}");

        // A local wtv recording syncs whatever its rate flag.
        state.media_source.read_at_native_framerate = false;
        state.media_source.protocol = MediaProtocol::File;
        state.input_container = Some("WTV".to_owned());
        assert_eq!(
            input_sync_arguments(&state, None),
            ["-async", "1", "-vsync", "-1"]
        );
        state.media_source.protocol = MediaProtocol::Http;
        let found = input_sync_arguments(&state, None);
        assert!(found.is_empty(), "{found:?}");
    }

    /// `AttachMediaSourceInfo`: a `wma` or `asf` container ("Seeing some
    /// stuttering when transcoding wma to audio-only HLS") syncs its audio
    /// with `-async 1` whatever its protocol, but not its video, even on a
    /// version that cannot be read. The container is the probed one
    /// (`mediaSource.Container` upstream), so a `.wmv` file probed as ASF
    /// syncs too (gl-1861).
    #[rstest::rstest]
    #[case::wma("wma")]
    #[case::asf("ASF")]
    fn wma_and_asf_sources_sync_their_audio(#[case] container: &str) {
        let mut state = state();
        state.media_source.container = Some("wmv".to_owned());
        state.input_container = Some(container.to_owned());
        for protocol in [MediaProtocol::File, MediaProtocol::Http] {
            state.media_source.protocol = protocol;
            for version in [None, Some(FfmpegVersion::new(5, 0))] {
                assert_eq!(input_sync_arguments(&state, version), ["-async", "1"]);
            }
        }
    }

    /// `GetInputModifier`'s `-fflags`, one option joining every flag that
    /// applies: `IgnoreInputDts`, `IgnoreInputIndex`, then `GenPtsInput` or a
    /// copied video stream.
    #[rstest::rstest]
    #[case::none(false, false, false, "libx264", None)]
    #[case::ignore_dts(true, false, false, "libx264", Some("+igndts"))]
    #[case::ignore_index(false, true, false, "libx264", Some("+ignidx"))]
    #[case::gen_pts_input(false, false, true, "libx264", Some("+genpts"))]
    #[case::copied_video(false, false, false, "COPY", Some("+genpts"))]
    #[case::recording(true, true, false, "copy", Some("+igndts+ignidx+genpts"))]
    fn input_fflags_join_every_source_flag(
        #[case] ignore_dts: bool,
        #[case] ignore_index: bool,
        #[case] gen_pts_input: bool,
        #[case] output_video_codec: &str,
        #[case] expected: Option<&str>,
    ) {
        let mut state = state();
        state.media_source.ignore_dts = ignore_dts;
        state.media_source.ignore_index = ignore_index;
        state.media_source.gen_pts_input = gen_pts_input;
        state.output_video_codec = Some(output_video_codec.to_owned());
        let found = input_source_arguments(&state, &EncodingOptions::default());
        match expected {
            Some(flags) => assert_eq!(found, ["-fflags", flags]),
            None => assert!(found.is_empty(), "{found:?}"),
        }
    }

    /// An audio-only output has no video codec, so nothing is copied.
    #[test]
    fn audio_only_output_generates_no_input_pts() {
        let mut state = state();
        state.output_video_codec = None;
        let found = input_source_arguments(&state, &EncodingOptions::default());
        assert!(found.is_empty(), "{found:?}");
    }

    /// `GetInputModifier`: an RTSP input (after the encoder-path override)
    /// prefers TCP, as the probe does.
    #[test]
    fn rtsp_input_prefers_tcp() {
        let mut state = state();
        state.output_video_codec = None;
        state.media_source.protocol = MediaProtocol::Rtsp;
        assert_eq!(
            input_source_arguments(&state, &EncodingOptions::default()),
            ["-rtsp_transport", "tcp+udp", "-rtsp_flags", "prefer_tcp"]
        );
        // A buffered copy the encoder reads from a file is not RTSP.
        state.media_source.encoder_path = Some("/owned/buffer.ts".to_owned());
        state.media_source.encoder_protocol = Some(MediaProtocol::File);
        let found = input_source_arguments(&state, &EncodingOptions::default());
        assert!(found.is_empty(), "{found:?}");
    }

    /// `GetInputModifier`'s `-f`: a video request names its container's
    /// input format (`GetInputFormat`) whenever any accelerator is configured,
    /// AMF included, which Ferrofin transcodes in software. A disc rip passes
    /// too: upstream's `VideoType` is never assigned.
    #[rstest::rstest]
    #[case::matroska(HardwareAccelerationType::nvenc, true, Some("mkv"), Some("matroska"))]
    #[case::mpegts(HardwareAccelerationType::vaapi, true, Some("ts"), Some("mpegts"))]
    #[case::whole_name(
        HardwareAccelerationType::qsv,
        true,
        Some("mov,mp4,m4a,3gp,3g2,mj2"),
        Some("mov,mp4,m4a,3gp,3g2,mj2")
    )]
    #[case::any_accelerator(HardwareAccelerationType::amf, true, Some("mkv"), Some("matroska"))]
    #[case::software(HardwareAccelerationType::none, true, Some("mkv"), None)]
    #[case::unnamed_accelerator(
        HardwareAccelerationType::Unrecognized(99),
        true,
        Some("mkv"),
        Some("matroska")
    )]
    #[case::audio_item(HardwareAccelerationType::nvenc, false, Some("mkv"), None)]
    #[case::left_to_the_probe(HardwareAccelerationType::nvenc, true, Some("mpeg"), None)]
    #[case::invalid_container(HardwareAccelerationType::nvenc, true, Some("mkv;x"), None)]
    #[case::no_container(HardwareAccelerationType::nvenc, true, None, None)]
    #[case::empty_container(HardwareAccelerationType::nvenc, true, Some(""), None)]
    fn a_hardware_job_names_its_input_format(
        #[case] accelerator: HardwareAccelerationType,
        #[case] is_input_video: bool,
        #[case] container: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        let mut state = state();
        state.output_video_codec = None;
        state.is_input_video = is_input_video;
        state.input_container = container.map(str::to_owned);
        let options = EncodingOptions {
            hardware_acceleration_type: accelerator,
            ..EncodingOptions::default()
        };
        let found = input_source_arguments(&state, &options);
        match expected {
            Some(format) => assert_eq!(found, ["-f", format]),
            None => assert!(found.is_empty(), "{found:?}"),
        }
        state.media_source.video_type = Some(ferrofin_model::entities::VideoType::Dvd);
        assert_eq!(input_source_arguments(&state, &options), found);
    }

    /// The `-f` sits where `GetInputModifier` puts it: after `-fflags`,
    /// before the looping options.
    #[test]
    fn the_input_format_follows_the_fflags() {
        let mut state = state();
        state.media_source.ignore_dts = true;
        state.media_source.requires_looping = true;
        state.input_container = Some("ts".to_owned());
        let options = EncodingOptions {
            hardware_acceleration_type: HardwareAccelerationType::nvenc,
            ..EncodingOptions::default()
        };
        assert_eq!(
            input_source_arguments(&state, &options)[..6],
            [
                "-fflags",
                "+igndts+genpts",
                "-f",
                "mpegts",
                "-stream_loop",
                "-1"
            ]
        );
    }

    /// `IgnoreInputDts` → `-fflags +igndts`; `RequiresLooping` → the loop and
    /// reconnect options, in that order.
    #[test]
    fn ignore_dts_and_stream_looping_reach_the_input_options() {
        let mut state = state();
        state.output_video_codec = None;
        let found = input_source_arguments(&state, &EncodingOptions::default());
        assert!(found.is_empty(), "{found:?}");
        state.media_source.ignore_dts = true;
        assert_eq!(
            input_source_arguments(&state, &EncodingOptions::default()),
            ["-fflags", "+igndts"]
        );
        state.media_source.requires_looping = true;
        assert_eq!(
            input_source_arguments(&state, &EncodingOptions::default()),
            [
                "-fflags",
                "+igndts",
                "-stream_loop",
                "-1",
                "-reconnect_at_eof",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_delay_max",
                "2",
            ]
        );
        state.media_source.ignore_dts = false;
        assert_eq!(
            input_source_arguments(&state, &EncodingOptions::default())[0],
            "-stream_loop"
        );
    }

    #[test]
    fn copy_input_pacing_has_version_and_native_rate_precedence() {
        let mut state = state();
        let mut options = EncodingOptions {
            enable_segment_deletion: true,
            ..EncodingOptions::default()
        };
        assert_eq!(
            input_rate_arguments(&state, &options, Some(FfmpegVersion::new(4, 4))),
            Vec::<String>::new()
        );
        assert_eq!(
            input_rate_arguments(&state, &options, None),
            Vec::<String>::new()
        );
        assert_eq!(
            input_rate_arguments(&state, &options, Some(FfmpegVersion::new(5, 0))),
            ["-readrate", "10"]
        );
        assert_eq!(
            input_rate_arguments(&state, &options, Some(FfmpegVersion::new(7, 1))),
            ["-readrate", "10"]
        );
        assert_eq!(
            input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0))),
            ["-readrate", "10", "-readrate_catchup", "1000"]
        );
        state.media_source.read_at_native_framerate = true;
        assert_eq!(
            input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0))),
            ["-re", "-readrate_catchup", "100"]
        );
        state.media_source.protocol = MediaProtocol::Rtsp;
        assert_eq!(
            input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0))),
            ["-readrate", "10", "-readrate_catchup", "1000"]
        );
        options.enable_segment_deletion = false;
        let found = input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0)));
        assert!(found.is_empty(), "{found:?}");
        state.media_source.read_at_native_framerate = false;
        options.enable_segment_deletion = true;
        state.output_video_codec = Some("libx264".to_owned());
        let found = input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0)));
        assert!(found.is_empty(), "{found:?}");
        state.output_video_codec = Some("copy".to_owned());
        state.video_stream = None;
        let found = input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0)));
        assert!(found.is_empty(), "{found:?}");
        state.video_stream = Some(ferrofin_model::entities_media::MediaStream::default());
        state.transcoding_type = TranscodingJobType::Progressive;
        let found = input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0)));
        assert!(found.is_empty(), "{found:?}");
        state.media_source.protocol = MediaProtocol::File;
        state.media_source.read_at_native_framerate = true;
        options.enable_segment_deletion = false;
        assert_eq!(
            input_rate_arguments(&state, &options, Some(FfmpegVersion::new(8, 0))),
            ["-re", "-readrate_catchup", "100"]
        );
    }

    struct LiveConfig {
        options: Mutex<EncodingOptions>,
        fail: AtomicBool,
        reads: AtomicUsize,
    }

    #[async_trait]
    impl ServerConfigurationManager for LiveConfig {
        async fn get_encoding_options(
            &self,
        ) -> Result<EncodingOptions, ferrofin_traits::error::ServiceError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err(ferrofin_traits::error::ServiceError::backend(
                    "test config failure",
                ));
            }
            Ok(self.options.lock().unwrap().clone())
        }
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unimplemented!("cleaner reads only encoding options")
        }
        async fn configuration(
            &self,
        ) -> Result<
            Arc<ferrofin_model::configuration::ServerConfiguration>,
            ferrofin_traits::error::ServiceError,
        > {
            unimplemented!("cleaner reads only encoding options")
        }
        async fn update_configuration(
            &self,
            _: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            unimplemented!("cleaner reads only encoding options")
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ferrofin_traits::error::ServiceError>
        {
            unimplemented!("cleaner reads only encoding options")
        }
        async fn update_branding(
            &self,
            _: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            unimplemented!("cleaner reads only encoding options")
        }
    }

    async fn child(dir: &Path) -> Arc<dyn TranscodeChild> {
        let fake = FakeSegmentTranscoder::new(FakeScript::default());
        Arc::from(
            fake.start_transcode(&SpawnRequest {
                program: "fake".to_owned(),
                arguments: Vec::new(),
                working_dir: None,
                output_dir: dir.to_owned(),
                log_path: dir.join("stderr.log"),
                env: Vec::new(),
            })
            .await
            .unwrap(),
        )
    }

    async fn wait_until_deleted(path: &Path) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn wait_for_config_reads(config: &LiveConfig, minimum: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while config.reads.load(Ordering::SeqCst) < minimum {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dropping_a_timer_cancels_a_pending_deletion_delay() {
        let dir = tempfile::tempdir().unwrap();
        let segment = dir.path().join("out0.ts");
        std::fs::write(&segment, b"segment").unwrap();
        let config = Arc::new(LiveConfig {
            options: Mutex::new(EncodingOptions {
                enable_segment_deletion: true,
                segment_keep_seconds: 20,
                ..EncodingOptions::default()
            }),
            fail: AtomicBool::new(false),
            reads: AtomicUsize::new(0),
        });
        let process = child(dir.path()).await;
        let selected = Arc::new(AtomicBool::new(false));
        let selected_by_worker = Arc::clone(&selected);
        let served = served_map(&[
            (0, 60_000_000),
            (1, 120_000_000),
            (2, 180_000_000),
            (3, 240_000_000),
            (4, 300_000_000),
            (5, 360_000_000),
            (6, 400_000_000),
        ]);
        let timer = SegmentCleanerTask::start_with_timing(
            process,
            config,
            dir.path().join("out.m3u8"),
            Arc::new(move || {
                selected_by_worker.store(true, Ordering::Release);
                Some(400_000_000)
            }),
            served,
            Duration::from_millis(10),
            Duration::from_secs(3600),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while !selected.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            segment.is_file(),
            "the selected batch is still awaiting its deletion delay"
        );
        let cancellation = timer.task.abort_handle();
        let stopped = Arc::clone(&timer.stopped);
        drop(timer);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !cancellation.is_finished() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        assert!(stopped.load(Ordering::Acquire));
        assert!(
            segment.is_file(),
            "teardown cancels the batch before its first removal"
        );
    }

    #[tokio::test]
    async fn owned_timer_reloads_live_options_and_stops_on_drop_or_process_exit() {
        let dir = tempfile::tempdir().unwrap();
        let segment = dir.path().join("out0.ts");
        std::fs::write(&segment, b"segment").unwrap();
        let config = Arc::new(LiveConfig {
            options: Mutex::new(EncodingOptions {
                segment_keep_seconds: 20,
                ..EncodingOptions::default()
            }),
            fail: AtomicBool::new(true),
            reads: AtomicUsize::new(0),
        });
        let process = child(dir.path()).await;
        let served = served_map(&[
            (0, 60_000_000),
            (1, 120_000_000),
            (2, 180_000_000),
            (3, 240_000_000),
            (4, 300_000_000),
            (5, 360_000_000),
            (6, 400_000_000),
        ]);
        let timer = SegmentCleanerTask::start_with_timing(
            Arc::clone(&process),
            config.clone(),
            dir.path().join("out.m3u8"),
            Arc::new(|| Some(400_000_000)),
            Arc::clone(&served),
            Duration::from_millis(10),
            Duration::from_millis(2),
        );
        wait_for_config_reads(&config, 2).await;
        assert!(
            segment.exists(),
            "failed option reads cannot schedule deletion"
        );
        config.fail.store(false, Ordering::SeqCst);
        let disabled_read = config.reads.load(Ordering::SeqCst) + 1;
        wait_for_config_reads(&config, disabled_read).await;
        assert!(
            segment.exists(),
            "disabled setting retains finalized segments"
        );
        config.options.lock().unwrap().enable_segment_deletion = true;
        wait_until_deleted(&segment).await;
        let cancellation = timer.task.abort_handle();
        drop(timer);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !cancellation.is_finished() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        std::fs::write(&segment, b"segment").unwrap();
        assert!(segment.exists(), "dropped timer must stop deleting");
        process.kill().await.unwrap();
        let reads_before_exit = config.reads.load(Ordering::SeqCst);
        let timer = SegmentCleanerTask::start_with_timing(
            process,
            config.clone(),
            dir.path().join("out.m3u8"),
            Arc::new(|| Some(400_000_000)),
            served,
            Duration::from_millis(10),
            Duration::from_millis(2),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while !timer.task.is_finished() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        assert!(segment.exists(), "an exited job must not delete");
        assert_eq!(
            config.reads.load(Ordering::SeqCst),
            reads_before_exit,
            "an exited worker must stop before reading options"
        );
    }
}
