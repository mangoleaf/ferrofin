//! The intro skipper's ffmpeg processes — port of the plugin's
//! `FFmpegService` (intro-skipper `db09359`): how every analysis process runs
//! (`GetOutputAsync`/`GetProcessOutputAsync`: `-threads` from
//! `ProcessThreads`, the OS priority from `ProcessPriority`), and the
//! detections besides Chromaprint (silence, keyframes, the audio-stream
//! duration). Each filter scan names its filter instance and reads only that
//! instance's lines, from upstream's `12.0` (`d920687`, `abca8ef`), and every
//! run is bounded: a scan by `ScanTimeoutSeconds`, a probe by its own limit,
//! killed when it is past it (`2c676a2`, `6e0cb17`).

use std::process::{Output, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rand::RngExt as _;
use rand::distr::Alphanumeric;
use regex::Regex;

/// A .NET `ProcessPriorityClass` (`ProcessPriority`).
pub use ferrofin_util::process_priority::ProcessPriority as Priority;

/// How analysis processes run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessOptions {
    /// The OS priority (`ProcessPriority`).
    pub priority: Priority,
    /// `-threads` for ffmpeg (`ProcessThreads`; 0 lets ffmpeg decide).
    pub threads: i32,
    /// How long a run may take before it is killed (`ScanTimeoutSeconds`);
    /// `None` sets no limit.
    pub timeout: Option<Duration>,
}

impl Default for ProcessOptions {
    /// Upstream's defaults: `BelowNormal`, 0 threads, 300 s.
    fn default() -> Self {
        Self::new("BelowNormal", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
    }
}

/// `ScanTimeoutSeconds`' default.
pub const DEFAULT_SCAN_TIMEOUT_SECONDS: i32 = 300;

/// How long an ffprobe run may take (`ProbeAudioDurationAsync`'s `10 * 1000`).
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long each capability probe may take (`ProbeFFmpegVersionAsync`'s
/// `15000`).
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// `ScanTimeoutMilliseconds`: the limit of `ScanTimeoutSeconds`, none for 0 or
/// less, and at most `int.MaxValue` milliseconds, as upstream's.
fn scan_timeout(seconds: i32) -> Option<Duration> {
    let seconds = u64::try_from(seconds).ok().filter(|s| *s > 0)?;
    Some(Duration::from_millis(
        (seconds * 1000).min(u64::from(i32::MAX.unsigned_abs())),
    ))
}

/// Why an analysis process gave no result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProcessError {
    /// It did not exit within its limit and was killed (`TimeoutException`).
    #[error("{0}")]
    TimedOut(String),
    /// It could not run, or what it wrote could not be used.
    #[error("{0}")]
    Failed(String),
}

impl From<String> for ProcessError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl ProcessOptions {
    /// From the plugin's `ProcessPriority` (a .NET `ProcessPriorityClass`, by
    /// name or number; an unknown one is the default, `BelowNormal`),
    /// `ProcessThreads` and `ScanTimeoutSeconds`.
    #[must_use]
    pub fn new(priority: &str, threads: i32, scan_timeout_seconds: i32) -> Self {
        let priority = match priority.trim() {
            p if p.eq_ignore_ascii_case("Idle") || p == "64" => Priority::Idle,
            p if p.eq_ignore_ascii_case("Normal") || p == "32" => Priority::Normal,
            p if p.eq_ignore_ascii_case("AboveNormal") || p == "32768" => Priority::AboveNormal,
            p if p.eq_ignore_ascii_case("High") || p == "128" => Priority::High,
            p if p.eq_ignore_ascii_case("RealTime") || p == "256" => Priority::RealTime,
            _ => Priority::BelowNormal,
        };
        Self {
            priority,
            threads,
            timeout: scan_timeout(scan_timeout_seconds),
        }
    }
}

/// Runs `program args…` at the options' priority, capturing its output; an
/// error when it could not be spawned, or when it outlived the options'
/// limit and was killed. The exit status is the caller's to judge (upstream
/// reads whatever the process wrote).
pub(crate) async fn output(
    program: &str,
    args: &[&str],
    options: ProcessOptions,
) -> Result<Output, ProcessError> {
    tracing::debug!(program, ?args, "intro skipper: starting process");
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // The analysis cancels by dropping this future, and a timeout drops
        // it too; the process (minutes of CPU per file) must die with it.
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| ProcessError::Failed(format!("spawn {program}: {e}")))?;
    set_priority(&child, options.priority);
    // The output drains while the limit runs, so a process blocked on a full
    // pipe cannot outlive it.
    let run = child.wait_with_output();
    let out = match options.timeout {
        Some(limit) => tokio::time::timeout(limit, run).await.map_err(|_| {
            let ms = limit.as_millis();
            tracing::debug!(
                program,
                timeout_ms = ms,
                "intro skipper: process killed at its time limit"
            );
            ProcessError::TimedOut(format!(
                "{program} was killed after not exiting within {ms}ms"
            ))
        })?,
        None => run.await,
    };
    out.map_err(|e| ProcessError::Failed(format!("{program}: {e}")))
}

/// `process.PriorityClass = …`, right after the start as upstream: a
/// failure (raising the priority needs privileges) leaves the process as it
/// is, with one warning per run of the server rather than one per process.
fn set_priority(child: &tokio::process::Child, priority: Priority) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if let Err(error) = ferrofin_util::process_priority::set_process_priority(child, priority)
        && !WARNED.swap(true, Ordering::Relaxed)
    {
        tracing::warn!(
            ?priority,
            %error,
            "intro skipper: ffmpeg priority could not be modified (ProcessPriority)"
        );
    }
}

/// `GetOutputAsync`'s ffmpeg command line: `-hide_banner -threads N
/// -loglevel L args…`, at `info` for the filters that report at that level.
fn ffmpeg_args<'a>(args: &[&'a str], threads: &'a str) -> Vec<&'a str> {
    let info = args.iter().any(|a| {
        let a = a.to_ascii_lowercase();
        [
            "silencedetect",
            "blackframe",
            "blackdetect",
            // `metadata=print` as the visual scan names it, `metadata@token=print`.
            "metadata@",
            "showinfo",
        ]
        .iter()
        .any(|filter| a.contains(filter))
    });
    let mut out = vec!["-hide_banner"];
    // `IsInfoQuery`: ffmpeg takes a `-threads` before `-version`, `-muxers`
    // or `-h` as a trailing option, and warns about it.
    if !args.first().is_some_and(|a| {
        a.starts_with("-version") || a.starts_with("-muxers") || a.starts_with("-h")
    }) {
        out.extend(["-threads", threads]);
    }
    out.push("-loglevel");
    out.push(if info { "info" } else { "warning" });
    out.extend_from_slice(args);
    out
}

/// Runs ffmpeg as `GetOutputAsync` does, returning its output.
pub(crate) async fn ffmpeg(
    ffmpeg: &str,
    args: &[&str],
    options: ProcessOptions,
) -> Result<Output, ProcessError> {
    let threads = options.threads.to_string();
    output(ffmpeg, &ffmpeg_args(args, &threads), options).await
}

/// `FilterInstance`: a filter instance a scan names for itself, as in
/// `showinfo@Ab3dE5gH`, and the reader of the lines it logs.
///
/// ffmpeg logs an instance's messages under its log context,
/// `[name @ address] `. Its input and output dumps print a file's name and
/// tags raw, line feeds included, so a file can print a line that reads like
/// a filter's, but not under a name drawn for the scan. The context counts
/// anywhere in a line, so a message from another thread that lands in front
/// of it changes nothing. Only a filter that logs through its own instance can
/// be named this way: jellyfin-ffmpeg 7.1.3 logs `blackdetect` and
/// `silencedetect` under their class names.
#[derive(Debug, Clone)]
pub(crate) struct FilterInstance {
    name: String,
    context: String,
}

impl FilterInstance {
    /// The instance named `name`, `filter@token`. A scan draws its own with
    /// [`Self::draw`].
    pub(crate) fn new(name: String) -> Self {
        let context = format!("[{name} @ ");
        Self { name, context }
    }

    /// `Draw`: an instance of `filter` named with a token drawn for one scan,
    /// eight of upstream's `TokenCharacters` (`A`–`Z`, `a`–`z`, `0`–`9`, the
    /// set [`Alphanumeric`] draws from) from the thread's cryptographically
    /// secure generator.
    pub(crate) fn draw(filter: &str) -> Self {
        let token: String = rand::rng()
            .sample_iter(Alphanumeric)
            .take(8)
            .map(char::from)
            .collect();
        Self::new(format!("{filter}@{token}"))
    }

    /// The instance name, which goes in front of the filter's options in a
    /// filter graph, as in `showinfo@Ab3dE5gH=checksum=0`.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// `Message`: the text after this instance's log context, the instance's
    /// address and the `] ` that ends it, or `None` when the line is not this
    /// instance's.
    pub(crate) fn message<'a>(&self, line: &'a str) -> Option<&'a str> {
        const END: &str = "] ";
        let address = line.find(&self.context)? + self.context.len();
        let close = line[address..].find(END)?;
        Some(&line[address + close + END.len()..])
    }
}

/// The detections the analysis runs through ffmpeg besides Chromaprint
/// (`IFFmpegService`), behind a seam for tests.
#[async_trait]
pub trait FfmpegService: Send + Sync {
    /// `DetectSilenceAsync`: the silences in `[start, end]` of `path` quieter
    /// than `noise` dB, as absolute `(start, end)` seconds.
    async fn detect_silence(
        &self,
        path: &str,
        start: f64,
        end: f64,
        noise: i32,
        options: ProcessOptions,
    ) -> Result<Vec<(f64, f64)>, ProcessError>;

    /// `DetectKeyFramesAsync`: the keyframe times in `[start, end]` of `path`.
    async fn detect_keyframes(
        &self,
        path: &str,
        start: f64,
        end: f64,
        options: ProcessOptions,
    ) -> Result<Vec<f64>, ProcessError>;

    /// `ProbeAudioDurationAsync`: the first audio stream's duration, seconds.
    async fn probe_audio_duration(&self, path: &str, options: ProcessOptions) -> Option<f64>;

    /// `CheckFFmpegVersionAsync`: whether this ffmpeg can fingerprint, with
    /// each check's output.
    async fn check(&self) -> FfmpegCheck;

    /// `DetectBlackFramesAsync(episode, range, …)`'s detection: every frame
    /// in `[start, end]` of `path` at least half black under `threshold`,
    /// with times relative to `start` (the caller keeps those at its own
    /// minimum percentage).
    async fn detect_black_frames(
        &self,
        path: &str,
        start: f64,
        end: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError>;

    /// `DetectBlackFramesAsync(episode, threshold)`: the black percentage of
    /// every keyframe from `start` to the end of `path`, times relative to
    /// `start`.
    async fn detect_keyframe_black_frames(
        &self,
        path: &str,
        start: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError>;

    /// `DetectBlackIntervalsAsync`'s detection: `blackdetect`'s black
    /// intervals in a scan of `[start, end]`, in absolute times, as logged;
    /// the reader clips them to the range (a file's tags can print one).
    async fn detect_black_intervals(
        &self,
        path: &str,
        (start, end): (f64, f64),
        (threshold, minimum): (i32, i32),
        options: ProcessOptions,
    ) -> Result<Vec<BlackInterval>, ProcessError>;

    /// `DetectKeyframeVisualsAsync`'s detection: each keyframe's luma entropy
    /// and mean saturation in `[start, end]`, times relative to `start` (not
    /// clipped: ffmpeg may report keyframes past `end`).
    async fn detect_keyframe_visuals(
        &self,
        path: &str,
        start: f64,
        end: f64,
        options: ProcessOptions,
    ) -> Result<Vec<KeyframeVisual>, ProcessError>;
}

/// A black stretch `blackdetect` reported (`BlackInterval`), seconds.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BlackInterval {
    /// Its start.
    pub start: f64,
    /// Its end.
    pub end: f64,
}

/// `BlackInterval.MinimumDetectionDuration`: `blackdetect`'s `d`.
pub const BLACK_INTERVAL_MINIMUM_DURATION: f64 = 0.1;

/// A keyframe's look (`KeyframeVisual`).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KeyframeVisual {
    /// Its time, seconds.
    pub time: f64,
    /// The normalised entropy of its luma histogram.
    pub entropy: f64,
    /// Its mean saturation (`SATAVG`, 8-bit scale).
    pub saturation: f64,
}

/// `CheckFFmpegVersionAsync`'s result: the status the support bundle shows
/// (`okay`, or what is missing) and each check's output (`_chromaprintLogs`),
/// in the order they ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegCheck {
    /// `okay`, `unknown_error`, `chromaprint_not_supported`,
    /// `fp_format_not_supported` or `silencedetect_not_supported`.
    pub status: &'static str,
    /// `(name, output)` per check run.
    pub logs: Vec<(&'static str, String)>,
}

/// `CheckFFmpegVersionAsync`'s requirements, in order: the arguments, what
/// the output must contain, its name in the bundle, and the status a miss
/// reports.
const REQUIREMENTS: [(&str, &str, &str, &str); 4] = [
    ("-version", "ffmpeg", "version", "unknown_error"),
    (
        "-muxers",
        "chromaprint",
        "muxer list",
        "chromaprint_not_supported",
    ),
    (
        "-h muxer=chromaprint",
        "binary raw fingerprint",
        "chromaprint options",
        "fp_format_not_supported",
    ),
    (
        "-h filter=silencedetect",
        "noise tolerance",
        "silencedetect options",
        "silencedetect_not_supported",
    ),
];

/// A frame the `blackframe` filter reported (`BlackFrame`).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BlackFrame {
    /// How much of the frame is black, percent.
    pub percentage: i32,
    /// Its time, seconds.
    pub time: f64,
    /// Its frame number.
    pub frame: i64,
}

/// The real [`FfmpegService`] over the server's ffmpeg and ffprobe.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    ffmpeg: String,
    ffprobe: String,
}

impl Ffmpeg {
    /// Uses these binaries.
    #[must_use]
    pub fn new(ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
            ffprobe: ffprobe.into(),
        }
    }
}

#[async_trait]
impl FfmpegService for Ffmpeg {
    async fn detect_silence(
        &self,
        path: &str,
        start: f64,
        end: f64,
        noise: i32,
        options: ProcessOptions,
    ) -> Result<Vec<(f64, f64)>, ProcessError> {
        let (from, to) = (start.to_string(), (end - start).to_string());
        let filter = format!("silencedetect=noise={noise}dB:duration=0.1");
        let out = ffmpeg(
            &self.ffmpeg,
            &[
                "-vn", "-sn", "-dn", "-ss", &from, "-i", path, "-to", &to, "-af", &filter, "-f",
                "null", "-",
            ],
            options,
        )
        .await?;
        Ok(parse_silence(&String::from_utf8_lossy(&out.stderr), start))
    }

    async fn detect_keyframes(
        &self,
        path: &str,
        start: f64,
        end: f64,
        options: ProcessOptions,
    ) -> Result<Vec<f64>, ProcessError> {
        let (from, to) = (start.to_string(), (end - start).to_string());
        let showinfo = FilterInstance::draw("showinfo");
        let out = ffmpeg(
            &self.ffmpeg,
            &[
                "-skip_frame",
                "nokey",
                "-ss",
                &from,
                "-i",
                path,
                "-to",
                &to,
                "-an",
                "-dn",
                "-sn",
                "-vf",
                showinfo.name(),
                "-f",
                "null",
                "-",
            ],
            options,
        )
        .await?;
        Ok(parse_keyframes(
            &String::from_utf8_lossy(&out.stderr),
            &showinfo,
            start,
        ))
    }

    async fn probe_audio_duration(&self, path: &str, options: ProcessOptions) -> Option<f64> {
        let out = output(
            &self.ffprobe,
            &[
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=duration:stream_tags=DURATION",
                "-of",
                "csv=p=0",
                path,
            ],
            ProcessOptions {
                timeout: Some(PROBE_TIMEOUT),
                ..options
            },
        )
        .await
        .inspect_err(
            |err| tracing::debug!(%err, path, "intro skipper: audio duration probe failed"),
        )
        .ok()?;
        parse_audio_duration(&String::from_utf8_lossy(&out.stdout))
    }

    async fn check(&self) -> FfmpegCheck {
        let mut logs = Vec::new();
        for (arguments, must_contain, name, missing) in REQUIREMENTS {
            let args: Vec<&str> = arguments.split(' ').collect();
            let options = ProcessOptions {
                timeout: Some(CHECK_TIMEOUT),
                ..ProcessOptions::default()
            };
            let output = match ffmpeg(&self.ffmpeg, &args, options).await {
                Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
                // Upstream keeps no output for a probe that threw (the
                // bundle has no section for it); the error says more.
                Err(err) => {
                    logs.push((name, err.to_string()));
                    return FfmpegCheck {
                        status: "unknown_error",
                        logs,
                    };
                }
            };
            let met = output.to_lowercase().contains(must_contain);
            logs.push((name, output));
            if !met {
                return FfmpegCheck {
                    status: missing,
                    logs,
                };
            }
        }
        FfmpegCheck {
            status: "okay",
            logs,
        }
    }

    async fn detect_black_frames(
        &self,
        path: &str,
        start: f64,
        end: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError> {
        let (from, to) = (start.to_string(), (end - start).to_string());
        let blackframe = FilterInstance::draw("blackframe");
        let filter = format!("{}=amount=50:threshold={threshold}", blackframe.name());
        let out = ffmpeg(
            &self.ffmpeg,
            &[
                "-ss", &from, "-i", path, "-to", &to, "-an", "-dn", "-sn", "-vf", &filter, "-f",
                "null", "-",
            ],
            options,
        )
        .await?;
        Ok(parse_black_frames(
            &String::from_utf8_lossy(&out.stderr),
            &blackframe,
        ))
    }

    async fn detect_keyframe_black_frames(
        &self,
        path: &str,
        start: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError> {
        let from = start.to_string();
        let blackframe = FilterInstance::draw("blackframe");
        let filter = format!("{}=amount=0:threshold={threshold}", blackframe.name());
        let out = ffmpeg(
            &self.ffmpeg,
            &[
                "-skip_frame",
                "nokey",
                "-ss",
                &from,
                "-i",
                path,
                "-an",
                "-dn",
                "-sn",
                "-vf",
                &filter,
                "-f",
                "null",
                "-",
            ],
            options,
        )
        .await?;
        Ok(parse_black_frames(
            &String::from_utf8_lossy(&out.stderr),
            &blackframe,
        ))
    }

    async fn detect_black_intervals(
        &self,
        path: &str,
        (start, end): (f64, f64),
        (threshold, minimum): (i32, i32),
        options: ProcessOptions,
    ) -> Result<Vec<BlackInterval>, ProcessError> {
        let (from, to) = (start.to_string(), (end - start).to_string());
        let filter = format!(
            "blackdetect=d={BLACK_INTERVAL_MINIMUM_DURATION}:pix_th={}:pic_th={}",
            pixel_threshold(threshold),
            picture_threshold(minimum)
        );
        let out = ffmpeg(
            &self.ffmpeg,
            &[
                "-ss",
                &from,
                "-skip_frame",
                "noref",
                "-i",
                path,
                "-to",
                &to,
                "-an",
                "-dn",
                "-sn",
                "-vf",
                &filter,
                "-f",
                "null",
                "-",
            ],
            options,
        )
        .await?;
        Ok(parse_black_intervals(&String::from_utf8_lossy(&out.stderr))
            .into_iter()
            .map(|i| BlackInterval {
                start: i.start + start,
                end: i.end + start,
            })
            .collect())
    }

    async fn detect_keyframe_visuals(
        &self,
        path: &str,
        start: f64,
        end: f64,
        options: ProcessOptions,
    ) -> Result<Vec<KeyframeVisual>, ProcessError> {
        let (from, to) = (start.to_string(), (end - start).to_string());
        // `format=yuv420p` keeps both measures on the 8-bit scale their
        // thresholds are tuned for, 10-bit and HDR sources included.
        let metadata = FilterInstance::draw("metadata");
        let filter = format!(
            "format=yuv420p,entropy,signalstats,{}=print",
            metadata.name()
        );
        let out = ffmpeg(
            &self.ffmpeg,
            &[
                "-skip_frame",
                "nokey",
                "-ss",
                &from,
                "-i",
                path,
                "-to",
                &to,
                "-an",
                "-dn",
                "-sn",
                "-vf",
                &filter,
                "-f",
                "null",
                "-",
            ],
            options,
        )
        .await?;
        Ok(parse_keyframe_visuals(
            &String::from_utf8_lossy(&out.stderr),
            &metadata,
        ))
    }
}

/// The `blackframe` filter's cutoff as `blackdetect`'s `pix_th`: a fraction
/// of the limited (16–235) luma range, so both filters agree on a black pixel
/// (`FormatBlackDetectPixelThreshold`).
fn pixel_threshold(threshold: i32) -> String {
    invariant_4((f64::from(threshold) - 16.0) / 219.0)
}

/// The black-frame minimum percentage as `blackdetect`'s `pic_th`
/// (`FormatBlackDetectPictureRatioThreshold`).
fn picture_threshold(minimum: i32) -> String {
    invariant_4(f64::from(minimum) / 100.0)
}

/// .NET's `ToString("0.####")` of a value clamped to `[0, 1]`.
fn invariant_4(value: f64) -> String {
    let text = format!("{:.4}", value.clamp(0.0, 1.0));
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

/// `FFmpegOutputParser`'s expressions for `blackdetect` and the keyframe
/// visuals, verbatim.
static BLACK_INTERVAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"black_start:(?<start>[-+]?(?:\d+(?:\.\d*)?|\.\d+))\s+black_end:(?<end>[-+]?(?:\d+(?:\.\d*)?|\.\d+))\s+black_duration:(?<duration>[-+]?(?:\d+(?:\.\d*)?|\.\d+))")
        .expect("black interval regex")
});
/// `metadata=print`'s frame header must be the whole message: the frame
/// metadata a decoder attached prints under the same context as `key=value`,
/// and no `=` fits here (`12.0`).
static VISUAL_TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^frame:\s*\d+\s+pts:\s*(?:-?\d+|NOPTS)\s+pts_time:(?<time>-?[0-9]+(?:\.[0-9]+)?(?:[eE][-+]?[0-9]+)?)\s*$")
        .expect("visual time regex")
});
static VISUAL_ENTROPY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"lavfi\.entropy\.normalized_entropy\.normal\.Y=(?<value>-?[0-9]+(?:\.[0-9]+)?(?:[eE][-+]?[0-9]+)?)")
        .expect("visual entropy regex")
});
static VISUAL_SATURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"lavfi\.signalstats\.SATAVG=(?<value>-?[0-9]+(?:\.[0-9]+)?(?:[eE][-+]?[0-9]+)?)")
        .expect("visual saturation regex")
});

/// `ParseBlackIntervals`: complete intervals of positive length.
fn parse_black_intervals(raw: &str) -> Vec<BlackInterval> {
    raw.split('\n')
        .filter_map(|line| {
            let found = BLACK_INTERVAL.captures(line)?;
            let start: f64 = found["start"].parse().ok()?;
            let end: f64 = found["end"].parse().ok()?;
            let duration: f64 = found["duration"].parse().ok()?;
            (end > start && duration > 0.0).then_some(BlackInterval { start, end })
        })
        .collect()
}

/// `ParseKeyframeVisuals`: one visual per `pts_time` block the scan's
/// `metadata` instance printed that reported both the luma entropy and the
/// saturation, each line read from the instance's log context on.
fn parse_keyframe_visuals(raw: &str, metadata: &FilterInstance) -> Vec<KeyframeVisual> {
    let mut visuals = Vec::new();
    let mut current: Option<(f64, Option<f64>, Option<f64>)> = None;
    let mut flush = |current: Option<(f64, Option<f64>, Option<f64>)>| {
        if let Some((time, Some(entropy), Some(saturation))) = current {
            visuals.push(KeyframeVisual {
                time,
                entropy,
                saturation,
            });
        }
    };
    for line in raw.split('\n') {
        let Some(line) = metadata.message(line) else {
            continue;
        };
        if let Some(found) = VISUAL_TIME.captures(line) {
            flush(current.take());
            current = found["time"].parse().ok().map(|time| (time, None, None));
            continue;
        }
        if let Some(found) = VISUAL_ENTROPY.captures(line) {
            if let Some(block) = current.as_mut() {
                block.1 = found["value"].parse().ok();
            }
            continue;
        }
        if let Some(found) = VISUAL_SATURATION.captures(line)
            && let Some(block) = current.as_mut()
        {
            block.2 = found["value"].parse().ok();
        }
    }
    flush(current);
    visuals
}

/// `FFmpegOutputParser`'s black-frame expression, verbatim (`12.0`): a
/// message of the scan's `blackframe` instance.
static BLACK_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^frame:(\d+) pblack:(\d+) .*? t:([\d.]+)").expect("black frame regex")
});

/// `ParseBlackFrames`: the frames a `blackframe@token` instance reports, each
/// line read from its log context on. A number that does not parse skips its
/// line (upstream's `int.Parse` would throw the result away).
pub(crate) fn parse_black_frames(raw: &str, blackframe: &FilterInstance) -> Vec<BlackFrame> {
    raw.split('\n')
        .filter_map(|line| {
            let found = BLACK_FRAME.captures(blackframe.message(line)?)?;
            Some(BlackFrame {
                frame: found[1].parse().ok()?,
                percentage: found[2].parse().ok()?,
                time: found[3].parse().ok()?,
            })
        })
        .collect()
}

/// `FFmpegOutputParser`'s silence expression, verbatim.
static SILENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"silence_(?<type>start|end): (?<time>[0-9\.]+)").expect("silence regex")
});

/// `ParseSilence`: each `silence_end` closes the last `silence_start`; times
/// are relative to the window start.
fn parse_silence(raw: &str, range_start: f64) -> Vec<(f64, f64)> {
    let mut current = (0.0, 0.0);
    let mut ranges = Vec::new();
    for found in SILENCE.captures_iter(raw) {
        // Upstream's `Convert.ToDouble` would throw on a malformed number
        // (the regex admits "1.2.3") and drop the whole result; only that
        // match is skipped here.
        let Ok(time) = found["time"].parse::<f64>() else {
            continue;
        };
        if &found["type"] == "start" {
            current.0 = time + range_start;
        } else {
            current.1 = time + range_start;
            ranges.push(current);
        }
    }
    ranges
}

/// `ParseKeyFrames`: the `pts_time:` of each line a `showinfo@token`
/// instance logged, read from its log context on.
fn parse_keyframes(raw: &str, showinfo: &FilterInstance, range_start: f64) -> Vec<f64> {
    raw.split('\n')
        .filter_map(|line| {
            let line = showinfo.message(line)?;
            let index = line.to_ascii_lowercase().find("pts_time:")?;
            let value = line[index + 9..].split(' ').next()?;
            if let Ok(time) = value.parse::<f64>() {
                Some(time + range_start)
            } else {
                tracing::debug!(value, line, "intro skipper: unparsable keyframe time");
                None
            }
        })
        .collect()
}

/// `ProbeAudioDurationAsync`'s parse: the first positive field of the first
/// line, as seconds or as a `[d.]hh:mm:ss[.f]` duration (Matroska's
/// `DURATION` tag; parsed whatever its fraction length — .NET's
/// `TimeSpan.TryParse` stops at seven digits, which would reject the nine
/// Matroska writes).
fn parse_audio_duration(output: &str) -> Option<f64> {
    output
        .trim()
        .lines()
        .next()?
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("N/A"))
        .find_map(|v| {
            v.parse::<f64>()
                .ok()
                .or_else(|| timespan_seconds(v))
                .filter(|s| *s > 0.0)
        })
}

/// `[d.]hh:mm:ss[.f]` as seconds.
fn timespan_seconds(value: &str) -> Option<f64> {
    let mut parts = value.split(':');
    let (head, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let (days, hours) = match head.split_once('.') {
        Some((d, h)) => (d.parse::<f64>().ok()?, h.parse::<f64>().ok()?),
        None => (0.0, head.parse::<f64>().ok()?),
    };
    let (minutes, seconds) = (minutes.parse::<f64>().ok()?, seconds.parse::<f64>().ok()?);
    Some(((days * 24.0 + hours) * 60.0 + minutes) * 60.0 + seconds)
}

/// `BlackThenWhiteClipAsync`: a 2 s clip at 4 fps in `dir`, black for its
/// first second and white for its second, with the given title, in the given
/// codec.
#[cfg(test)]
pub(crate) async fn black_then_white_clip(
    dir: &std::path::Path,
    title: &str,
    codec: &[&str],
) -> String {
    let path = dir.join("titled.mkv").to_string_lossy().into_owned();
    let title = format!("title={title}");
    let mut args = vec![
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x36:r=4:d=1",
        "-f",
        "lavfi",
        "-i",
        "color=c=white:s=64x36:r=4:d=1",
        "-filter_complex",
        "[0][1]concat",
        "-metadata",
        &title,
    ];
    args.extend_from_slice(codec);
    args.push(&path);
    let made = output("ffmpeg", &args, ProcessOptions::default())
        .await
        .expect("ffmpeg");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    path
}

/// A canned [`FfmpegService`] for tests, counting its detections.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct FakeFfmpeg {
    pub silences: Vec<(f64, f64)>,
    pub keyframes: Vec<f64>,
    pub audio_duration: Option<f64>,
    /// Frames are wholly black from this time on (a black credits card),
    /// one every tenth of a second.
    pub black_from: Option<f64>,
    /// How black those frames are (100 when unset).
    pub black_percentage: Option<i32>,
    /// Every range scan's frames instead, as given (upstream's fake probe
    /// frames).
    pub range_frames: Option<Vec<BlackFrame>>,
    /// The keyframe black-frame scan's frames.
    pub keyframe_frames: Vec<BlackFrame>,
    /// The interval scan's intervals (absolute).
    pub intervals: Vec<BlackInterval>,
    /// The interval scan fails (`blackdetect` unavailable).
    pub fail_intervals: bool,
    /// The keyframe visual scan's visuals.
    pub visuals: Vec<KeyframeVisual>,
    /// The keyframe black-frame scan fails.
    pub fail_keyframe_scan: bool,
    /// The keyframe scan's error instead of its keyframes.
    pub keyframes_error: Option<ProcessError>,
    /// Every range black-frame scan's error instead of its frames.
    pub black_frames_error: Option<ProcessError>,
    /// It has the `chromaprint` muxer: the capability check passes.
    pub chromaprint: bool,
    pub calls: std::sync::atomic::AtomicUsize,
    pub log: std::sync::Mutex<Vec<FakeCall>>,
}

/// A [`FakeFfmpeg`] detection: `(kind, path, start, end, noise, options)`.
#[cfg(test)]
pub(crate) type FakeCall = (&'static str, String, f64, f64, i32, ProcessOptions);

#[cfg(test)]
impl FakeFfmpeg {
    fn record(&self, call: (&'static str, &str, f64, f64, i32, ProcessOptions)) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut log) = self.log.lock() {
            log.push((call.0, call.1.to_owned(), call.2, call.3, call.4, call.5));
        }
    }

    /// The paths probed for their audio duration since the last call, in
    /// order; the log is cleared.
    pub fn take_probes(&self) -> Vec<String> {
        let Ok(mut log) = self.log.lock() else {
            return Vec::new();
        };
        let probes = log
            .iter()
            .filter(|call| call.0 == "probe")
            .map(|call| call.1.clone())
            .collect();
        log.clear();
        probes
    }
}

#[cfg(test)]
#[async_trait]
impl FfmpegService for FakeFfmpeg {
    async fn detect_silence(
        &self,
        path: &str,
        start: f64,
        end: f64,
        noise: i32,
        options: ProcessOptions,
    ) -> Result<Vec<(f64, f64)>, ProcessError> {
        self.record(("silence", path, start, end, noise, options));
        Ok(self.silences.clone())
    }

    async fn detect_keyframes(
        &self,
        path: &str,
        start: f64,
        end: f64,
        options: ProcessOptions,
    ) -> Result<Vec<f64>, ProcessError> {
        self.record(("keyframes", path, start, end, 0, options));
        if let Some(err) = &self.keyframes_error {
            return Err(err.clone());
        }
        Ok(self.keyframes.clone())
    }

    async fn probe_audio_duration(&self, path: &str, options: ProcessOptions) -> Option<f64> {
        self.record(("probe", path, 0.0, 0.0, 0, options));
        self.audio_duration
    }

    async fn check(&self) -> FfmpegCheck {
        FfmpegCheck {
            status: if self.chromaprint {
                "okay"
            } else {
                "chromaprint_not_supported"
            },
            logs: vec![("version", "ffmpeg version test".to_owned())],
        }
    }

    async fn detect_black_frames(
        &self,
        path: &str,
        start: f64,
        end: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError> {
        self.record(("blackframe", path, start, end, threshold, options));
        if let Some(err) = &self.black_frames_error {
            return Err(err.clone());
        }
        if let Some(frames) = &self.range_frames {
            return Ok(frames.clone());
        }
        let Some(from) = self.black_from else {
            return Ok(Vec::new());
        };
        // Tenths of a second, in whole numbers to keep the times exact.
        #[allow(clippy::cast_possible_truncation)]
        let tenth = |t: f64| (t * 10.0).round() as i64;
        #[allow(clippy::cast_precision_loss)]
        Ok((tenth(start.max(from))..tenth(end))
            .map(|n| BlackFrame {
                percentage: self.black_percentage.unwrap_or(100),
                time: n as f64 / 10.0 - start,
                frame: n,
            })
            .collect())
    }

    async fn detect_keyframe_black_frames(
        &self,
        path: &str,
        start: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError> {
        self.record(("keyframe-blackframes", path, start, 0.0, threshold, options));
        if self.fail_keyframe_scan {
            return Err("keyframe scan failed".to_owned().into());
        }
        Ok(self.keyframe_frames.clone())
    }

    async fn detect_black_intervals(
        &self,
        path: &str,
        (start, end): (f64, f64),
        (threshold, _minimum): (i32, i32),
        options: ProcessOptions,
    ) -> Result<Vec<BlackInterval>, ProcessError> {
        self.record(("intervals", path, start, end, threshold, options));
        if self.fail_intervals {
            return Err("blackdetect unavailable".to_owned().into());
        }
        Ok(self.intervals.clone())
    }

    async fn detect_keyframe_visuals(
        &self,
        path: &str,
        start: f64,
        end: f64,
        options: ProcessOptions,
    ) -> Result<Vec<KeyframeVisual>, ProcessError> {
        self.record(("visuals", path, start, end, 0, options));
        Ok(self.visuals.clone())
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact decimal parses
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("BelowNormal", 10)]
    #[case("idle", 19)]
    #[case("Normal", 0)]
    #[case("AboveNormal", -6)]
    #[case("High", -11)]
    #[case("RealTime", -19)]
    #[case("16384", 10)]
    #[case("64", 19)]
    #[case("bogus", 10)]
    fn priority_classes_map_to_dotnet_nice_values(#[case] priority: &str, #[case] nice: i32) {
        assert_eq!(
            ProcessOptions::new(priority, 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
                .priority
                .nice(),
            nice
        );
    }

    #[test]
    fn ffmpeg_args_follow_get_output_async() {
        // `IsInfoQuery`: no `-threads` before an info query.
        assert_eq!(
            ffmpeg_args(&["-h", "muxer=chromaprint"], "4"),
            [
                "-hide_banner",
                "-loglevel",
                "warning",
                "-h",
                "muxer=chromaprint"
            ]
        );
        assert_eq!(
            ffmpeg_args(&["-i", "x", "-af", "silencedetect=noise=-50dB"], "4"),
            [
                "-hide_banner",
                "-threads",
                "4",
                "-loglevel",
                "info",
                "-i",
                "x",
                "-af",
                "silencedetect=noise=-50dB"
            ]
        );
        assert_eq!(
            ffmpeg_args(&["-i", "x", "-f", "chromaprint"], "0")[..5],
            ["-hide_banner", "-threads", "0", "-loglevel", "warning"]
        );
        // The visual scan's named `metadata` instance prints at `info`.
        assert_eq!(
            ffmpeg_args(&["-vf", "signalstats,metadata@Ab3dE5gH=print"], "0")[..5],
            ["-hide_banner", "-threads", "0", "-loglevel", "info"]
        );
    }

    fn instance(name: &str) -> FilterInstance {
        FilterInstance::new(name.to_owned())
    }

    /// `FilterInstance.Message`: the text after the instance's own log
    /// context, wherever in the line it starts; nothing from a line another
    /// instance, or a file's tags, printed.
    #[rstest::rstest]
    #[case::own_line("[showinfo@TOKEN @ 0x55d1] n:0 pts:0", Some("n:0 pts:0"))]
    #[case::after_another_threads_message(
        "[h264 @ 0x1] error while decoding[showinfo@TOKEN @ 0x55d1] n:0",
        Some("n:0")
    )]
    #[case::another_token("[showinfo@OTHER @ 0x1] n:0", None)]
    #[case::a_longer_token("[showinfo@TOKENX @ 0x1] n:0", None)]
    #[case::the_default_name("[Parsed_showinfo_0 @ 0x1] n:0", None)]
    #[case::a_tag_in_the_input_dump("    title           : [Parsed_showinfo_0 @ 0] n:0", None)]
    #[case::an_unclosed_context("[showinfo@TOKEN @ 0x1 n:0", None)]
    fn filter_instances_read_only_their_own_lines(
        #[case] line: &str,
        #[case] message: Option<&str>,
    ) {
        assert_eq!(instance("showinfo@TOKEN").message(line), message);
    }

    /// `FilterInstance.Draw`: the filter, then eight alphanumerics drawn per
    /// scan.
    #[test]
    fn filter_instances_are_drawn_per_scan() {
        let (one, two) = (
            FilterInstance::draw("blackframe"),
            FilterInstance::draw("blackframe"),
        );
        let token = one.name().strip_prefix("blackframe@").expect("filter");
        assert!(
            token.len() == 8 && token.bytes().all(|b| b.is_ascii_alphanumeric()),
            "{token}"
        );
        assert_ne!(one.name(), two.name());
        assert_eq!(
            one.message(&format!("[{} @ 0x1] frame:0", one.name())),
            Some("frame:0")
        );
    }

    #[test]
    fn silence_pairs_follow_parse_silence() {
        let raw = "[silencedetect @ 0x0] silence_start: 12.34\n\
                   [silencedetect @ 0x0] silence_end: 56.123 | silence_duration: 43.783\n\
                   [silencedetect @ 0x0] silence_start: 60\n";
        assert_eq!(parse_silence(raw, 100.0), [(112.34, 156.123)]);
    }

    /// `ParseKeyFrames`: only the scan's own `showinfo` lists a keyframe; a
    /// line the input dump printed from a file's title lists none.
    #[test]
    fn keyframes_follow_parse_key_frames() {
        let raw = "    title           : [Parsed_showinfo_0 @ 0] n:   9 pts:    500 pts_time:0.5\n\
                   [showinfo@TOKEN @ 0x0] n:   0 pts:  0 pts_time:0 duration: 1\n\
                   noise\n\
                   [showinfo@TOKEN @ 0x0] n:   1 pts:  1 pts_time:2.5 duration: 1\n\
                   [Parsed_showinfo_0 @ 0x0] n:   2 pts:  2 pts_time:3 duration: 1\n\
                   [showinfo@TOKEN @ 0x0] n:   2 pts:  1 PTS_TIME:bad x\n";
        assert_eq!(
            parse_keyframes(raw, &instance("showinfo@TOKEN"), 10.0),
            [10.0, 12.5]
        );
    }

    /// The real checks against the system ffmpeg (`#[ignore]`d).
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_check() {
        let check = Ffmpeg::new("ffmpeg", "ffprobe").check().await;
        assert!(check.logs[0].1.contains("ffmpeg version"), "{check:?}");
        assert!(!check.logs[0].1.contains("Trailing option"), "{check:?}");
        let has_muxer = check
            .logs
            .get(1)
            .is_some_and(|(_, out)| out.contains("chromaprint"));
        assert_eq!(
            check.status == "chromaprint_not_supported",
            !has_muxer,
            "{check:?}"
        );
    }

    /// .NET's `ToString("0.####")` of `blackdetect`'s thresholds; 32 is the
    /// `pix_th=0.0731` upstream's `TestNoTrailingOptionsWithBlackIntervalDetection`
    /// runs.
    #[rstest::rstest]
    #[case(32, "0.0731")]
    #[case(28, "0.0548")]
    #[case(16, "0")]
    #[case(0, "0")]
    #[case(300, "1")]
    fn blackdetect_pixel_thresholds(#[case] threshold: i32, #[case] expected: &str) {
        assert_eq!(pixel_threshold(threshold), expected);
    }

    #[test]
    fn blackdetect_picture_thresholds() {
        assert_eq!(picture_threshold(85), "0.85");
        assert_eq!(picture_threshold(100), "1");
    }

    /// `TestParseBlackIntervals_*`.
    #[test]
    fn black_intervals_follow_parse_black_intervals() {
        let raw = "[blackdetect @ 0000000000000000] black_start:3.04 black_end:9.96 black_duration:6.92\n\
                   [blackdetect @ 0000000000000000] black_start:15 black_end:20.5 black_duration:5.5\n";
        assert_eq!(
            parse_black_intervals(raw),
            [
                BlackInterval {
                    start: 3.04,
                    end: 9.96
                },
                BlackInterval {
                    start: 15.0,
                    end: 20.5
                }
            ]
        );
        let invalid = "[blackdetect @ 0000000000000000] black_start:3.04\n\
                       [blackdetect @ 0000000000000000] black_start:9 black_end:8 black_duration:1\n";
        let found = parse_black_intervals(invalid);
        assert!(found.is_empty(), "{found:?}");
    }

    /// `TestParseKeyframeVisuals_*`.
    #[rstest::rstest]
    #[case::entropy_and_saturation(
        "[metadata@TOKEN @ 0x0] frame:0    pts:0       pts_time:0\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.Y=0.531285\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=108.199\n\
         [metadata@TOKEN @ 0x0] frame:1    pts:20480   pts_time:2\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.Y=0.000000\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=33\n",
        &[(0.0, 0.531_285, 108.199), (2.0, 0.0, 33.0)]
    )]
    #[case::luma_plane_only_and_blocks_without_entropy(
        "[metadata@TOKEN @ 0x0] frame:0 pts:0 pts_time:5\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.Y=0.120000\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.U=0.400000\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.V=0.410000\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=12.5\n\
         [metadata@TOKEN @ 0x0] frame:1 pts:1 pts_time:7\n",
        &[(5.0, 0.12, 12.5)]
    )]
    #[case::blocks_without_saturation(
        "[metadata@TOKEN @ 0x0] frame:0 pts:0 pts_time:5\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.Y=0.120000\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=12.5\n\
         [metadata@TOKEN @ 0x0] frame:1 pts:1 pts_time:7\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.Y=0.050000\n",
        &[(5.0, 0.12, 12.5)]
    )]
    #[case::exponent_notation(
        "[metadata@TOKEN @ 0x0] frame:0 pts:0 pts_time:1e-05\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.Y=1.5e-06\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=3.2e+01\n\
         [metadata@TOKEN @ 0x0] frame:1 pts:1 pts_time:2\n",
        &[(1e-05, 1.5e-06, 32.0)]
    )]
    #[case::frame_metadata_shaped_like_a_header(
        "[metadata@TOKEN @ 0x0] frame:0    pts:0       pts_time:0\n\
         [metadata@TOKEN @ 0x0] frame:7 pts:0=x pts_time:0.5\n\
         [metadata@TOKEN @ 0x0] frame:9 pts:9 pts_time:0.75=x\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.Y=0.120000\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=0\n",
        &[(0.0, 0.12, 0.0)]
    )]
    #[case::lines_a_files_title_printed(
        "    title           : [Parsed_metadata_2 @ 0] frame:9 pts:500 pts_time:0.5\n\
                             : [Parsed_metadata_2 @ 0] lavfi.entropy.normalized_entropy.normal.Y=0.9\n\
                             : [Parsed_metadata_2 @ 0] lavfi.signalstats.SATAVG=200\n\
         [metadata@TOKEN @ 0x0] frame:0 pts:0 pts_time:5\n\
         [Parsed_metadata_2 @ 0x0] lavfi.signalstats.SATAVG=200\n\
         [metadata@TOKEN @ 0x0] lavfi.entropy.normalized_entropy.normal.Y=0.120000\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=12.5\n",
        &[(5.0, 0.12, 12.5)]
    )]
    fn keyframe_visuals_follow_parse_keyframe_visuals(
        #[case] raw: &str,
        #[case] expected: &[(f64, f64, f64)],
    ) {
        let parsed: Vec<(f64, f64, f64)> = parse_keyframe_visuals(raw, &instance("metadata@TOKEN"))
            .iter()
            .map(|v| (v.time, v.entropy, v.saturation))
            .collect();
        assert_eq!(parsed, expected);
    }

    /// `ParseBlackFrames`: only the scan's own `blackframe` reports a frame,
    /// so neither a title's line nor the filter's default name adds one.
    #[test]
    fn black_frames_follow_parse_black_frames() {
        let raw = "    title           : [Parsed_blackframe_0 @ 0] frame:9 pblack:100 pts:1 t:42.000000 type:I last_keyframe:0\n\
                   [blackframe@TOKEN @ 0x0000000] frame:1 pblack:99 pts:43 t:0.043000 type:B last_keyframe:0\n\
                   [blackframe@TOKEN @ 0x0000000] frame:2 pblack:85 pts:85 t:0.085000 type:B last_keyframe:0\n\
                   [Parsed_blackframe_0 @ 0x0000000] frame:3 pblack:99 pts:1 t:1.000000 type:B last_keyframe:0\n\
                   [blackframe@TOKEN @ 0x0000000] frame:4 pblack:99 pts:1 t:1.2.3 type:B last_keyframe:0\n\
                   [showinfo@TOKEN @ 0x0] frame:3 pblack:99 t:1\n";
        assert_eq!(
            parse_black_frames(raw, &instance("blackframe@TOKEN")),
            [
                BlackFrame {
                    percentage: 99,
                    time: 0.043,
                    frame: 1
                },
                BlackFrame {
                    percentage: 85,
                    time: 0.085,
                    frame: 2
                },
            ]
        );
    }

    #[rstest::rstest]
    #[case("1402.5\n", Some(1402.5))]
    #[case("N/A,00:23:22.500000000\n", Some(1402.5))]
    #[case("1.00:00:01\n", Some(86_401.0))]
    #[case("N/A,N/A\n", None)]
    #[case("0,\n", None)]
    #[case("", None)]
    fn audio_durations_follow_the_probe(#[case] output: &str, #[case] seconds: Option<f64>) {
        assert_eq!(parse_audio_duration(output), seconds);
    }

    /// The real processes against a generated clip: 3 s of tone, 2 s of
    /// silence, 3 s of tone, with a keyframe every second. `#[ignore]`d like
    /// the other ffmpeg integration tests.
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_detections() {
        let dir = tempfile::tempdir().expect("dir");
        let clip = dir.path().join("clip.mkv");
        let clip = clip.to_str().expect("utf-8");
        let made = output(
            "ffmpeg",
            &[
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=8,volume=enable='between(t,3,5)':volume=0",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x64:rate=10:duration=8",
                "-c:v",
                "libx264",
                "-g",
                "10",
                "-c:a",
                "aac",
                "-shortest",
                clip,
            ],
            ProcessOptions::default(),
        )
        .await
        .expect("ffmpeg");
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        let service = Ffmpeg::new("ffmpeg", "ffprobe");
        let options = ProcessOptions::new("Idle", 1, DEFAULT_SCAN_TIMEOUT_SECONDS);
        let silences = service
            .detect_silence(clip, 1.0, 7.0, -50, options)
            .await
            .expect("silence");
        // Absolute times, within the window (`-to` is its duration).
        assert!(
            matches!(silences[..], [(s, e)] if (s - 3.0).abs() < 0.2 && (e - 5.0).abs() < 0.2),
            "{silences:?}"
        );
        let keyframes = service
            .detect_keyframes(clip, 2.0, 6.0, options)
            .await
            .expect("keyframes");
        let (first, last) = (keyframes[0], keyframes[keyframes.len() - 1]);
        assert!((first - 2.0).abs() < 0.05 && last <= 6.05, "{keyframes:?}");
        let audio = service
            .probe_audio_duration(clip, options)
            .await
            .expect("duration");
        assert!((audio - 8.0).abs() < 0.2, "{audio}");
        // A test pattern has no black frame; a black card is all black, with
        // times relative to the window.
        let none = service
            .detect_black_frames(clip, 0.0, 2.0, 32, options)
            .await
            .expect("black frames");
        assert!(none.is_empty(), "{none:?}");
        let black = dir.path().join("black.mkv");
        let black = black.to_str().expect("utf-8");
        let made = output(
            "ffmpeg",
            &[
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:r=10:d=4",
                "-c:v",
                "libx264",
                black,
            ],
            ProcessOptions::default(),
        )
        .await
        .expect("ffmpeg");
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        let frames = service
            .detect_black_frames(black, 1.0, 3.0, 32, options)
            .await
            .expect("black frames");
        assert!(frames.len() >= 15, "{frames:?}");
        assert!(
            frames.iter().all(|f| f.percentage == 100 && f.time < 2.05),
            "{frames:?}"
        );
    }

    /// The alternative credits analyzer's scans against generated clips: a
    /// test pattern and a black card (keyframe every second).
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_credit_scans() {
        let dir = tempfile::tempdir().expect("dir");
        let make = |name: &str, source: &str| {
            let path = dir.path().join(name).to_string_lossy().into_owned();
            let source = source.to_owned();
            async move {
                let made = output(
                    "ffmpeg",
                    &[
                        "-v", "error", "-f", "lavfi", "-i", &source, "-c:v", "libx264", "-g", "10",
                        &path,
                    ],
                    ProcessOptions::default(),
                )
                .await
                .expect("ffmpeg");
                assert!(
                    made.status.success(),
                    "{}",
                    String::from_utf8_lossy(&made.stderr)
                );
                path
            }
        };
        let clip = make("clip.mkv", "testsrc=size=64x64:rate=10:duration=4").await;
        let black = make("black.mkv", "color=c=black:s=64x64:r=10:d=4").await;
        let (clip, black) = (clip.as_str(), black.as_str());
        let service = Ffmpeg::new("ffmpeg", "ffprobe");
        let options = ProcessOptions::new("Idle", 1, DEFAULT_SCAN_TIMEOUT_SECONDS);
        // The credit scans: every keyframe of the card is black, and
        // `blackdetect` sees one interval (absolute times).
        let keyframes = service
            .detect_keyframe_black_frames(black, 0.0, 32, options)
            .await
            .expect("keyframe black frames");
        assert!(
            !keyframes.is_empty() && keyframes.iter().all(|f| f.percentage == 100),
            "{keyframes:?}"
        );
        let intervals = service
            .detect_black_intervals(black, (1.0, 3.0), (32, 85), options)
            .await
            .expect("intervals");
        assert!(
            matches!(intervals[..], [i] if (i.start - 1.0).abs() < 0.15 && (i.end - 3.0).abs() < 0.15),
            "{intervals:?}"
        );
        // A test pattern is busy; a black card is uniform and unsaturated.
        let busy = service
            .detect_keyframe_visuals(clip, 0.0, 4.0, options)
            .await
            .expect("visuals");
        let card = service
            .detect_keyframe_visuals(black, 0.0, 4.0, options)
            .await
            .expect("visuals");
        assert!(
            !busy.is_empty() && busy.iter().all(|v| v.entropy > 0.35),
            "{busy:?}"
        );
        assert!(
            !card.is_empty() && card.iter().all(|v| v.entropy < 0.35 && v.saturation < 96.0),
            "{card:?}"
        );
    }

    /// `DetectBlackFramesAsync_ATitlePrintingABlackframeLine_ReportsOnlyTheClipsFrames`:
    /// ffmpeg prints a file's title in its input and output dumps, so a title
    /// can print a line that reads as `blackframe`'s. Only the scan's own
    /// `blackframe` reports frames: a forged line adds no frame, and one whose
    /// time does not parse cannot fail the scan. Upstream's recap scan
    /// (`amount=0`) is the keyframe scan here, which sees every frame of an
    /// all-keyframe clip; the range scan keeps those at least half black.
    #[rstest::rstest]
    #[case("42.000000")]
    #[case("1.2.3")]
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_title_cannot_forge_black_frames(#[case] forged_time: &str) {
        let dir = tempfile::tempdir().expect("dir");
        let title = format!(
            "[Parsed_blackframe_0 @ 0] frame:9 pblack:100 pts:1 t:{forged_time} type:I last_keyframe:0"
        );
        let clip = black_then_white_clip(dir.path(), &title, &["-c:v", "ffv1"]).await;
        let service = Ffmpeg::new("ffmpeg", "ffprobe");
        let options = ProcessOptions::new("Idle", 1, DEFAULT_SCAN_TIMEOUT_SECONDS);
        let every = service
            .detect_keyframe_black_frames(&clip, 0.0, 32, options)
            .await
            .expect("keyframe black frames");
        // Four black frames, then four white ones.
        let frame = |percentage, time, frame| BlackFrame {
            percentage,
            time,
            frame,
        };
        assert_eq!(
            every,
            [
                frame(100, 0.0, 0),
                frame(100, 0.25, 1),
                frame(100, 0.5, 2),
                frame(100, 0.75, 3),
                frame(0, 1.0, 4),
                frame(0, 1.25, 5),
                frame(0, 1.5, 6),
                frame(0, 1.75, 7),
            ]
        );
        let black = service
            .detect_black_frames(&clip, 0.0, 2.0, 32, options)
            .await
            .expect("black frames");
        assert_eq!(black, every[..4]);
    }

    /// `DetectKeyFramesAsync_ATitlePrintingAShowinfoLine_ListsOnlyTheClipsKeyframes`:
    /// only the listing's own `showinfo` lists a keyframe, so a forged line
    /// inside the range adds none.
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_title_cannot_forge_keyframes() {
        let dir = tempfile::tempdir().expect("dir");
        let clip = black_then_white_clip(
            dir.path(),
            "[Parsed_showinfo_0 @ 0] n:   9 pts:    500 pts_time:0.5     fmt:yuv420p s:64x36 iskey:1 type:I",
            &["-c:v", "libx264", "-g", "4", "-bf", "0"],
        )
        .await;
        let keyframes = Ffmpeg::new("ffmpeg", "ffprobe")
            .detect_keyframes(
                &clip,
                0.0,
                2.0,
                ProcessOptions::new("Idle", 1, DEFAULT_SCAN_TIMEOUT_SECONDS),
            )
            .await
            .expect("keyframes");
        // A keyframe every four frames.
        assert_eq!(keyframes, [0.0, 1.0]);
    }

    /// `DecodeCutWindowAsync_ATitlePrintingAMetadataBlock_ReportsOnlyTheClipsFrames`,
    /// on the scan that runs `metadata=print` here, the keyframe visuals: a
    /// title holding line feeds prints whole lines, here a block as
    /// `metadata=print` writes it for a busy, saturated frame. Only the scan's
    /// own `metadata` instance reports a frame, so the block adds none.
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_title_cannot_forge_keyframe_visuals() {
        let dir = tempfile::tempdir().expect("dir");
        let block = [
            "frame:9 pts:500 pts_time:0.5",
            "lavfi.entropy.normalized_entropy.normal.Y=0.9",
            "lavfi.signalstats.SATAVG=200",
        ]
        .map(|line| format!("[Parsed_metadata_3 @ 0] {line}"))
        .join("\n");
        let clip = black_then_white_clip(dir.path(), &block, &["-c:v", "ffv1"]).await;
        let visuals = Ffmpeg::new("ffmpeg", "ffprobe")
            .detect_keyframe_visuals(
                &clip,
                0.0,
                2.0,
                ProcessOptions::new("Idle", 1, DEFAULT_SCAN_TIMEOUT_SECONDS),
            )
            .await
            .expect("visuals");
        // Every frame is flat and colourless: four black, then four white.
        let expected: Vec<KeyframeVisual> = (0..8)
            .map(|i| KeyframeVisual {
                time: f64::from(i) / 4.0,
                entropy: 0.0,
                saturation: 0.0,
            })
            .collect();
        assert_eq!(visuals, expected);
    }

    /// The process runs at the priority's nice value (lowering it needs no
    /// privileges). Read back from `/proc` once the priority is set.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn processes_run_at_the_configured_priority() {
        let out = output(
            "sh",
            &["-c", "sleep 0.3; cut -d' ' -f19 /proc/$$/stat"],
            ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS),
        )
        .await
        .expect("sh");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "19");
    }

    /// `TestFFmpegService.ScanTimeoutMilliseconds_ZeroDisablesTheLimit`.
    #[rstest::rstest]
    #[case(0, None)]
    #[case(-5, None)]
    #[case(300, Some(300_000))]
    #[case(i32::MAX, Some(2_147_483_647))]
    fn zero_disables_the_scan_timeout(#[case] seconds: i32, #[case] milliseconds: Option<u64>) {
        assert_eq!(
            scan_timeout(seconds),
            milliseconds.map(Duration::from_millis)
        );
    }

    /// `TestFFmpegService.ProcessTimeout_KillsProcessWhileDrainingOutput`: a
    /// process past its limit is killed and reported as timed out.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_past_its_limit_is_killed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("pid");
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
        let options = ProcessOptions {
            timeout: Some(Duration::from_millis(500)),
            ..ProcessOptions::default()
        };
        let started = std::time::Instant::now();
        let err = output("sh", &["-c", &script], options)
            .await
            .expect_err("killed");
        assert!(matches!(err, ProcessError::TimedOut(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(15));
        let pid = std::fs::read_to_string(&pid_file).expect("pid");
        let stat = format!("/proc/{}/stat", pid.trim());
        // Gone, or a zombie until the runtime reaps it.
        for _ in 0..50 {
            match std::fs::read_to_string(&stat) {
                Err(_) => return,
                Ok(line) if line.rsplit(") ").next().is_some_and(|s| s.starts_with('Z')) => {
                    return;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        panic!("the timed-out process {} is still running", pid.trim());
    }
}
