//! The keyframe scan's raw page pipe — port of the plugin's `RawPageReader`
//! and `PageFacts` (intro-skipper `12.0` `e29a760`, `d77a08d` PR 1171).
//!
//! One ffmpeg writes every keyframe as packed 8-bit `yuv420p` down stdout,
//! and the scan's `showinfo` instance logs each frame's size and time on
//! stderr, since a stream can change size mid-way. Each frame is measured
//! here as ffmpeg's `blackframe` and `signalstats` filters would: its black
//! percentage, luma percentiles, mean saturation, and the mean luma
//! difference to the frame before it.
//!
//! A protocol error (a short frame, or bytes no header announced), or any
//! other failure to read the frames, kills ffmpeg first, because ffmpeg
//! blocks on a full pipe once nobody reads it and would never close stderr;
//! a protocol error fails the run as [`PipeFailure::Protocol`].

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::mpsc;

use super::{FilterInstance, KeyframePage, KeyframeVisual, ProcessError};

/// A longer run of log without a newline is cut into pieces. Headers are far
/// shorter.
const LOG_LINE_MAXIMUM_BYTES: usize = 64 * 1024;

/// How long a frame's bytes wait for its header: ffmpeg logs the header
/// before it writes the frame, so the wait only covers the log reader getting
/// scheduled. Past it no header is coming.
const HEADER_WAIT: Duration = Duration::from_secs(10);

/// `TimeBaseRegex`, verbatim.
static TIME_BASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"config in time_base: (?<numerator>\d+)/(?<denominator>[1-9]\d*)")
        .expect("time base regex")
});

/// `FrameRegex`, verbatim.
static FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"n:\s*\d+ pts:\s*(?<pts>\S+) pts_time:.*?fmt:\S+ .*?s:(?<width>\d+)x(?<height>\d+) ",
    )
    .expect("frame regex")
});

/// Why a pipe run gave no pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PipeFailure {
    /// ffmpeg could not run, failed to read, or timed out.
    Process(ProcessError),
    /// The two streams broke the protocol; ffmpeg has been killed
    /// (upstream's `InvalidDataException`).
    Protocol(String),
}

impl From<PipeFailure> for ProcessError {
    fn from(failure: PipeFailure) -> Self {
        match failure {
            PipeFailure::Process(err) => err,
            PipeFailure::Protocol(message) => Self::Failed(message),
        }
    }
}

/// What `showinfo` says about one frame (`FrameHeader`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct FrameHeader {
    /// The presentation timestamp, negative when ffmpeg printed `NOPTS`.
    pts: i64,
    /// Seconds per timestamp unit.
    time_base: f64,
    width: usize,
    height: usize,
    /// The filter graph was configured since the last frame, which is when
    /// `signalstats` starts over with no frame before.
    reset: bool,
}

impl FrameHeader {
    /// `blackframe`'s `%f` of `pts * av_q2d(time_base)`, parsed back: the
    /// interval probe and the cut start key cache files on these exact bits.
    #[allow(clippy::cast_precision_loss)] // as C#'s long * double
    fn time(&self) -> f64 {
        format!("{:.6}", self.pts as f64 * self.time_base)
            .parse()
            .unwrap_or(0.0)
    }
}

/// `ReadAsync`: reads both output streams of a keyframe scan to their ends,
/// measuring each frame against `threshold` (the luma under which a pixel is
/// black). Only lines `showinfo` logged count, so its name must be one the
/// file cannot know. A run that stops on a frame boundary, a nonzero exit
/// included, gives the pages read so far, with whether the log held one of
/// [`super::SLICE_STRUCTURE_ERRORS`]. When the frames cannot be read `kill`
/// runs before the error returns.
pub(crate) async fn read_pages(
    stdout: impl AsyncRead + Unpin,
    stderr: impl AsyncRead + Unpin,
    kill: impl FnOnce(),
    threshold: i32,
    showinfo: &FilterInstance,
) -> Result<(Vec<KeyframePage>, bool), PipeFailure> {
    let (headers, announced) = mpsc::unbounded_channel();
    let log = read_log(stderr, headers, showinfo);
    let frames = async {
        let read = read_frames(stdout, announced, threshold).await;
        if read.is_err() {
            // ffmpeg blocks on a full pipe once nobody reads it, so its log
            // would never end.
            kill();
        }
        read
    };
    // Both end: a fault on the frame side kills ffmpeg, which closes stderr.
    let (pages, log) = tokio::join!(frames, log);
    let slice_error =
        log.map_err(|e| PipeFailure::Process(ProcessError::Failed(format!("ffmpeg log: {e}"))))?;
    Ok((pages?, slice_error))
}

/// `ReadFrames`: the stream decides where the scan ends, not the log. A
/// header without a frame is no page, and bytes without a header are an
/// error, found here while ffmpeg may still be blocked writing them.
async fn read_frames(
    mut stdout: impl AsyncRead + Unpin,
    mut announced: mpsc::UnboundedReceiver<FrameHeader>,
    threshold: i32,
) -> Result<Vec<KeyframePage>, PipeFailure> {
    let io = |e: std::io::Error| {
        PipeFailure::Process(ProcessError::Failed(format!("ffmpeg frames: {e}")))
    };
    let mut pages = Vec::new();
    let mut frame: Vec<u8> = Vec::new();
    let mut previous: Vec<u8> = Vec::new();
    let mut first = [0u8; 1];
    while stdout.read(&mut first).await.map_err(io)? > 0 {
        let Ok(Some(header)) = tokio::time::timeout(HEADER_WAIT, announced.recv()).await else {
            return Err(PipeFailure::Protocol(
                "ffmpeg wrote bytes past the frames its log announced".to_owned(),
            ));
        };
        let (width, height) = (header.width, header.height);
        if width == 0 || height == 0 {
            return Err(PipeFailure::Protocol(format!(
                "ffmpeg announced a {width}x{height} frame"
            )));
        }
        let size = width * height + 2 * width.div_ceil(2) * height.div_ceil(2);
        frame.resize(size, 0);
        frame[0] = first[0];
        if let Err(err) = stdout.read_exact(&mut frame[1..]).await {
            return Err(if err.kind() == std::io::ErrorKind::UnexpectedEof {
                PipeFailure::Protocol(format!("ffmpeg ended a {width}x{height} frame early"))
            } else {
                io(err)
            });
        }
        // A frame with a negative or missing time is no page, as
        // `blackframe`'s row for it never parsed, but it is still the frame
        // the next one is compared with. CPU work, off the async workers.
        let measured = tokio::task::spawn_blocking(move || {
            let page = (header.pts >= 0).then(|| {
                let previous_luma = if header.reset || previous.len() < width * height {
                    &[][..]
                } else {
                    &previous[..width * height]
                };
                measure(
                    &frame,
                    previous_luma,
                    width,
                    height,
                    threshold,
                    header.time(),
                )
            });
            (page, frame, previous)
        })
        .await
        .map_err(|e| PipeFailure::Process(ProcessError::Failed(e.to_string())))?;
        let (page, measured_frame, measured_previous) = measured;
        pages.extend(page);
        (frame, previous) = (measured_previous, measured_frame);
    }
    Ok(pages)
}

/// `ReadLog`: turns log lines into frame headers. Only the scan's `showinfo`
/// instance logs a header or a time base; its context counts anywhere in a
/// line, so a message from another thread in front of it changes nothing.
/// Any line counts for a slice structure error (`be185e5`), which it returns.
async fn read_log(
    mut stderr: impl AsyncRead + Unpin,
    headers: mpsc::UnboundedSender<FrameHeader>,
    showinfo: &FilterInstance,
) -> std::io::Result<bool> {
    let mut time_base = 0.0;
    let mut reset = false;
    let mut slice_error = false;
    let mut read_line = |line: &[u8]| {
        let line = String::from_utf8_lossy(line);
        slice_error |= super::SLICE_STRUCTURE_ERRORS
            .iter()
            .any(|error| line.contains(error));
        let Some(message) = showinfo.message(&line) else {
            return;
        };
        if message.contains("config in time_base:")
            && let Some(found) = TIME_BASE.captures(message)
            && let (Ok(numerator), Ok(denominator)) = (
                found["numerator"].parse::<f64>(),
                found["denominator"].parse::<f64>(),
            )
        {
            time_base = numerator / denominator;
            reset = true;
        }
        if time_base > 0.0
            && message.contains(" pts_time:")
            && let Some(found) = FRAME.captures(message)
            && let (Ok(width), Ok(height)) = (found["width"].parse(), found["height"].parse())
        {
            // The reader may have stopped on a protocol error: nobody waits.
            let _ = headers.send(FrameHeader {
                pts: found["pts"].parse().unwrap_or(-1),
                time_base,
                width,
                height,
                reset,
            });
            reset = false;
        }
    };
    let mut buffer = vec![0u8; LOG_LINE_MAXIMUM_BYTES];
    let mut filled = 0;
    loop {
        let read = stderr.read(&mut buffer[filled..]).await?;
        if read == 0 {
            break;
        }
        let end = filled + read;
        let mut start = 0;
        while let Some(newline) = buffer[start..end].iter().position(|&b| b == b'\n') {
            read_line(&buffer[start..start + newline]);
            start += newline + 1;
        }
        if end - start == buffer.len() {
            read_line(&buffer[start..end]);
            start = end;
        }
        buffer.copy_within(start..end, 0);
        filled = end - start;
    }
    read_line(&buffer[..filled]);
    Ok(slice_error)
}

/// `floor(hypot(u - 128, v - 128))`, `signalstats`' saturation of a chroma
/// pair, indexed by `(u << 8) | v` (`BuildSaturation`).
static SATURATION: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let mut table = vec![0u8; 65536];
    for u in 0..256i32 {
        for v in 0..256i32 {
            let (du, dv) = (u - 128, v - 128);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let saturation = ((du * du + dv * dv) as f32).sqrt() as u8;
            table[usize::try_from((u << 8) | v).unwrap_or(0)] = saturation;
        }
    }
    table
});

/// `PageFacts.Measure`: one packed 8-bit `yuv420p` frame (`width` by
/// `height` luma bytes, then both chroma planes of a rounded-up half width by
/// half height) as its page. `previous_luma` is the luma of the frame
/// scanned before it, or empty when nothing precedes it in this filter graph,
/// which makes the frame difference 0.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
pub(crate) fn measure(
    frame: &[u8],
    previous_luma: &[u8],
    width: usize,
    height: usize,
    threshold: i32,
    time: f64,
) -> KeyframePage {
    let pixels = width * height;
    let chroma = width.div_ceil(2) * height.div_ceil(2);
    let luma = &frame[..pixels];
    let mut histogram = [0u32; 256];
    for &level in luma {
        histogram[usize::from(level)] += 1;
    }
    let black_levels = usize::try_from(threshold.clamp(0, 256)).unwrap_or(0);
    // `blackframe`'s unsigned 32-bit arithmetic, which wraps at 42.9 million
    // black pixels.
    let black = histogram[..black_levels]
        .iter()
        .fold(0u32, |sum, count| sum.wrapping_add(*count));
    let percentage = (black.wrapping_mul(100) / (pixels as u32).max(1)) as i32;

    // `lrint`'s ties to even of `signalstats`' `fs * 10 / 100.` and
    // `fs * 90 / 100.`; its `int fs * 90` overflows above 23,860,929 pixels
    // and prints a wrong `YHIGH`, which this one does not.
    let low_rank = ((pixels * 10) as f64 / 100.0).round_ties_even();
    let high_rank = ((pixels * 90) as f64 / 100.0).round_ties_even();
    let (mut minimum, mut low, mut high, mut maximum) = (-1i32, -1i32, -1i32, -1i32);
    let mut seen = 0u64;
    for (level, &count) in histogram.iter().enumerate() {
        let level = level as i32;
        if count > 0 {
            if minimum < 0 {
                minimum = level;
            }
            maximum = level;
        }
        seen += u64::from(count);
        if low < 0 && seen as f64 >= low_rank {
            low = level;
        }
        if high < 0 && seen as f64 >= high_rank {
            high = level;
        }
    }

    let (u, v) = (
        &frame[pixels..pixels + chroma],
        &frame[pixels + chroma..pixels + 2 * chroma],
    );
    let table = &*SATURATION;
    let saturation: u64 = u
        .iter()
        .zip(v)
        .map(|(&u, &v)| u64::from(table[(usize::from(u) << 8) | usize::from(v)]))
        .sum();
    let difference: u64 = if previous_luma.is_empty() {
        0
    } else {
        luma.iter()
            .zip(previous_luma)
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum()
    };
    KeyframePage {
        time,
        black_percentage: percentage,
        visual: Some(KeyframeVisual {
            luma_min: f64::from(minimum),
            luma_low: f64::from(low),
            luma_high: f64::from(high),
            luma_max: f64::from(maximum),
            saturation: printed_by_filter(saturation as f64 / chroma.max(1) as f64),
            frame_difference: printed_by_filter(difference as f64 / pixels.max(1) as f64),
        }),
    }
}

/// `PrintedByFilter`: `signalstats` prints with `%g`, and the analyzer's
/// thresholds were tuned on the value parsed back, so six significant
/// digits stay. Ties round to even, as `%g` does (.NET's `G6` rounds an exact
/// tie away from zero).
fn printed_by_filter(value: f64) -> f64 {
    format!("{value:.5e}").parse().unwrap_or(value)
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact values, as the filters print them
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    const TOKEN: &str = "Ab3x9Q";

    fn showinfo() -> FilterInstance {
        FilterInstance::new(format!("showinfo@{TOKEN}"))
    }

    fn time_base() -> String {
        format!("[showinfo@{TOKEN} @ 0x1] config in time_base: 1/1000, frame_rate: 25/1\n")
    }

    /// `showinfo`'s line at `checksum=0`, on jellyfin-ffmpeg 8.1.2.
    fn header(pts: &str, size: &str) -> String {
        format!(
            "[showinfo@{TOKEN} @ 0x1] n:   0 pts:{pts:>7} pts_time:0       duration:    500 duration_time:0.5     fmt:yuv420p cl:left sar:1/1 s:{size} i:P iskey:1 type:I \n"
        )
    }

    fn frame(width: usize, height: usize, luma: u8, u: u8, v: u8) -> Vec<u8> {
        let chroma = width.div_ceil(2) * height.div_ceil(2);
        let mut bytes = vec![luma; width * height];
        bytes.extend(std::iter::repeat_n(u, chroma));
        bytes.extend(std::iter::repeat_n(v, chroma));
        bytes
    }

    /// Reads `log` and `frames` as a finished run: both streams end.
    async fn read(log: &str, frames: &[u8]) -> (Result<Vec<KeyframePage>, PipeFailure>, bool) {
        let killed = AtomicBool::new(false);
        let pages = read_pages(
            frames,
            log.as_bytes(),
            || killed.store(true, Ordering::SeqCst),
            16,
            &showinfo(),
        )
        .await
        .map(|(pages, _)| pages);
        (pages, killed.load(Ordering::SeqCst))
    }

    fn times(pages: &[KeyframePage]) -> Vec<f64> {
        pages.iter().map(|page| page.time).collect()
    }

    fn visual(page: &KeyframePage) -> KeyframeVisual {
        page.visual.expect("a measured page has a visual")
    }

    /// `TestRawPageReader.IgnoresLinesOfAnotherShowinfoInstance`: only this
    /// scan's instance announces a frame.
    #[tokio::test]
    async fn lines_of_another_showinfo_instance_are_ignored() {
        let other =
            format!("{}{}", time_base(), header("77000", "30000x30000")).replace(TOKEN, "Zz9yX8");
        let log = format!("{other}{}{}", time_base(), header("1000", "4x2"));
        let (pages, killed) = read(&log, &frame(4, 2, 0, 128, 128)).await;
        assert_eq!(times(&pages.unwrap()), [1.0]);
        assert!(!killed);
    }

    /// `ReadsEachFrameAtTheSizeItsHeaderAnnounces`: worked by hand, a luma of
    /// 0 is under the threshold, and a chroma pair 3 and 4 from neutral has a
    /// saturation of 5.
    #[tokio::test]
    async fn each_frame_is_read_at_the_size_its_header_announces() {
        let log = format!(
            "{}{}[showinfo@{TOKEN} @ 0x1] config in time_base: 1/2, frame_rate: 25/1\n{}",
            time_base(),
            header("1000", "4x2"),
            header("3", "2x2")
        );
        let mut frames = frame(4, 2, 0, 128, 128);
        frames.extend(frame(2, 2, 100, 131, 132));
        let (pages, killed) = read(&log, &frames).await;
        let pages = pages.unwrap();
        assert_eq!(times(&pages), [1.0, 1.5]);
        assert_eq!(
            pages.iter().map(|p| p.black_percentage).collect::<Vec<_>>(),
            [100, 0]
        );
        assert_eq!(
            pages
                .iter()
                .map(|p| visual(p).saturation)
                .collect::<Vec<_>>(),
            [0.0, 5.0]
        );
        assert!(!killed);
    }

    /// `AFrameWithoutATimeIsNoPageButTheNextComparesWithIt`.
    #[rstest::rstest]
    #[case("NOPTS")]
    #[case("-40")]
    #[tokio::test]
    async fn a_frame_without_a_time_is_no_page_but_the_next_compares_with_it(#[case] pts: &str) {
        let log = format!(
            "{}{}{}{}",
            time_base(),
            header("0", "4x2"),
            header(pts, "4x2"),
            header("80", "4x2")
        );
        let mut frames = frame(4, 2, 10, 128, 128);
        frames.extend(frame(4, 2, 20, 128, 128));
        frames.extend(frame(4, 2, 50, 128, 128));
        let pages = read(&log, &frames).await.0.unwrap();
        assert_eq!(times(&pages), [0.0, 0.08]);
        assert_eq!(
            pages
                .iter()
                .map(|p| visual(p).frame_difference)
                .collect::<Vec<_>>(),
            [0.0, 30.0]
        );
    }

    /// `FindsAHeaderBehindAnotherMessageAndAcrossReads` and
    /// `ReadsAHeaderFromALineEndingInCrLf`: a message from another thread or
    /// a progress update can land in front of the header, and a line can end
    /// in CR LF.
    #[rstest::rstest]
    #[case::behind_other_messages(format!(
        "[hevc @ 0x1] Multiple Dolby Vision RPUs found in one AU. {}frame=    0 fps=0.0 q=0.0 size=       0KiB time=N/A bitrate=N/A speed=N/A elapsed=0:00:00.00    \r{}",
        time_base(),
        header("0", "4x2")
    ))]
    #[case::crlf(format!("{}{}", time_base(), header("0", "4x2")).replace('\n', "\r\n"))]
    #[tokio::test]
    async fn a_header_is_found_whatever_surrounds_it(#[case] log: String) {
        // Fed seven bytes at a time, as a pipe can deliver a line in pieces.
        let stderr = chunked(&log, 7);
        let killed = AtomicBool::new(false);
        let pages = read_pages(
            &frame(4, 2, 10, 128, 128)[..],
            stderr,
            || killed.store(true, Ordering::SeqCst),
            16,
            &showinfo(),
        )
        .await
        .unwrap();
        assert_eq!(pages.0.len(), 1);
    }

    /// `SliceStructureErrors` are read from any line of the log, wherever
    /// they stand in it (`be185e5`), and only those.
    #[rstest::rstest]
    #[case::corrupted_entry_points("[hevc @ 0x1] entry_point_offset table is corrupted\n", true)]
    #[case::wrong_ctb_addresses("[hevc @ 0x1] WPP ctb addresses are wrong (2 2)\n", true)]
    #[case::missing_previous_segment("[hevc @ 0x1] Previous slice segment missing\n", true)]
    #[case::missing_independent_segment("[hevc @ 0x1] Independent slice segment missing.\n", false)]
    #[case::none("", false)]
    #[tokio::test]
    async fn slice_structure_errors_are_reported(#[case] line: &str, #[case] reported: bool) {
        let log = format!("{}{line}{}", time_base(), header("0", "4x2"));
        let (pages, slice_error) = read_pages(
            &frame(4, 2, 10, 128, 128)[..],
            log.as_bytes(),
            || {},
            16,
            &showinfo(),
        )
        .await
        .unwrap();
        assert_eq!((pages.len(), slice_error), (1, reported));
    }

    /// A reader that hands out `text` at most `size` bytes per read.
    fn chunked(text: &str, size: usize) -> impl AsyncRead + Unpin {
        use tokio::io::AsyncWriteExt as _;
        let (reader, mut writer) = tokio::io::duplex(size);
        let bytes = text.as_bytes().to_vec();
        tokio::spawn(async move { writer.write_all(&bytes).await });
        reader
    }

    /// `AHeaderWithoutAFrameIsNoPage`: a run that stops on a frame boundary
    /// keeps the pages it has.
    #[tokio::test]
    async fn a_header_without_a_frame_is_no_page() {
        let log = format!(
            "{}{}{}",
            time_base(),
            header("0", "4x2"),
            header("40", "4x2")
        );
        let (pages, killed) = read(&log, &frame(4, 2, 10, 128, 128)).await;
        assert_eq!(pages.unwrap().len(), 1);
        assert!(!killed);
    }

    /// `KillsFfmpegOnBytesNoHeaderAnnounced` and `KillsFfmpegOnAShortFrame`.
    #[rstest::rstest]
    #[case::bytes_without_a_header({ let mut f = frame(4, 2, 10, 128, 128); f.push(0); f }, "4x2")]
    #[case::a_short_frame(vec![0; 5], "4x2")]
    #[case::an_empty_frame(vec![0; 5], "0x2")]
    #[tokio::test]
    async fn a_protocol_error_kills_ffmpeg(#[case] frames: Vec<u8>, #[case] size: &str) {
        let log = format!("{}{}", time_base(), header("0", size));
        let (pages, killed) = read(&log, &frames).await;
        assert!(matches!(pages, Err(PipeFailure::Protocol(_))), "{pages:?}");
        assert!(killed);
    }

    /// `ReadsOnPastALogLineLongerThanItsBuffer`.
    #[tokio::test]
    async fn a_log_line_longer_than_the_buffer_is_read_past() {
        let log = format!(
            "{}\n{}{}",
            "x".repeat(200 * 1024),
            time_base(),
            header("0", "4x2")
        );
        let (pages, _) = read(&log, &frame(4, 2, 10, 128, 128)).await;
        assert_eq!(pages.unwrap().len(), 1);
    }

    #[test]
    fn a_page_is_measured_as_the_filters_do() {
        // 4x2: luma 0,0,0,0 / 40,40,240,240; chroma (128,128) and (131,132).
        let mut bytes = vec![0, 0, 0, 0, 40, 40, 240, 240];
        bytes.extend([128, 131, 128, 132]);
        let previous = [0, 0, 0, 0, 0, 0, 0, 0];
        let page = measure(&bytes, &previous, 4, 2, 32, 1.5);
        assert_eq!(page.time, 1.5);
        assert_eq!(page.black_percentage, 50);
        let visual = visual(&page);
        // ranks: 10 % of 8 = 0.8 → 1, 90 % = 7.2 → 7.
        assert_eq!(
            (
                visual.luma_min,
                visual.luma_low,
                visual.luma_high,
                visual.luma_max
            ),
            (0.0, 0.0, 240.0, 240.0)
        );
        assert_eq!(visual.saturation, 2.5);
        assert_eq!(visual.frame_difference, 70.0);
    }

    #[rstest::rstest]
    #[case(1.0 / 3.0, 0.333_333)]
    #[case(123_456_789.0, 123_457_000.0)]
    #[case(0.0, 0.0)]
    fn values_keep_six_significant_digits(#[case] value: f64, #[case] printed: f64) {
        assert_eq!(printed_by_filter(value), printed);
    }
}
