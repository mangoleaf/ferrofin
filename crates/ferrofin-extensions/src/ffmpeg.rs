//! The intro skipper's ffmpeg processes — port of the plugin's
//! `FFmpegService` (intro-skipper `db09359`): how every analysis process runs
//! (`GetOutputAsync`/`GetProcessOutputAsync`: `-threads` from
//! `ProcessThreads`, the OS priority from `ProcessPriority`), and the
//! detections besides Chromaprint (silence, keyframes, the audio-stream
//! duration). Each filter scan names its filter instance and reads only that
//! instance's lines, from upstream's `12.0` (`d920687`, `abca8ef`), the
//! video scans can decode on hardware ([`hardware`], `3050644`), and every
//! run is bounded: a scan by `ScanTimeoutSeconds`, a probe by its own limit,
//! killed when it is past it (`2c676a2`, `6e0cb17`). The keyframe scan reads
//! raw pages down a pipe (`pages`, `d77a08d` PR 1171), and a cut decode
//! measures every frame of one keyframe gap (`4669212` PR 1127). The keyframe
//! scans follow the codec of the stream they decode: VP9 selects packet
//! keyframes, HEVC decodes with slice threads (`c5ed86d`, `159001d`,
//! `b9347eb`, `be185e5`). The chapters embedded in a file are read with
//! ffprobe ([`chapters`]), and its text subtitles and sidecars with ffprobe
//! and ffmpeg ([`subtitles`]).

pub mod chapters;
pub mod hardware;
mod pages;
pub mod subtitles;

use std::cell::RefCell;
use std::collections::HashMap;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use rand::RngExt as _;
use rand::distr::Alphanumeric;
use regex::Regex;

use pages::PipeFailure;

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
    /// The scan may decode on hardware (`UseHardwareDecoding`, for a scan
    /// upstream decodes there); only the video scans read it.
    pub hardware_decoding: bool,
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
            hardware_decoding: false,
        }
    }

    /// These options with [`Self::hardware_decoding`] set to `on`.
    #[must_use]
    pub fn with_hardware_decoding(self, on: bool) -> Self {
        Self {
            hardware_decoding: on,
            ..self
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
    tracing::debug!(program, args = %shown_args(args), "intro skipper: starting process");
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
    let out = out.map_err(|e| ProcessError::Failed(format!("{program}: {e}")))?;
    // Observed only, as upstream (`02be00a`): callers parse whatever was
    // written, and a nonzero exit does not say the output is unusable.
    if !out.status.success() {
        tracing::debug!(program, args = %shown_args(args), status = %out.status, "intro skipper: process exited nonzero");
    }
    Ok(out)
}

/// A command line as the log shows it: a `.strm` item's path is its target
/// URL, whose credentials stay out (`docs/conventions/LOGGING.md`). The
/// analysis passes no `-user_agent`, `-referer` or `-headers`, the values the
/// transcode's `shown_argument_line` also hides.
fn shown_args(args: &[&str]) -> String {
    ferrofin_util::source_url::redact_urls_in(&args.join(" ")).into_owned()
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
    process_args(args, threads, if info { "info" } else { "warning" })
}

/// `ProcessArgs`: `-hide_banner -threads N -loglevel level args…`.
fn process_args<'a>(args: &[&'a str], threads: &'a str, level: &'a str) -> Vec<&'a str> {
    let mut out = vec!["-hide_banner"];
    // `IsInfoQuery`: ffmpeg takes a `-threads` before `-version`, `-muxers`
    // or `-h` as a trailing option, and warns about it. The whole argument,
    // not `db09359`'s prefix: a hardware scan starts with `-hwaccel` (`12.0`
    // passes the query flag instead of reading it from the arguments).
    if !args
        .first()
        .is_some_and(|a| matches!(*a, "-version" | "-muxers" | "-h"))
    {
        out.extend(["-threads", threads]);
    }
    out.push("-loglevel");
    out.push(level);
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

    /// `FindAudioStreamSelectionAsync`'s probe: the audio streams of `path`,
    /// or `None` when ffprobe failed or listed none.
    async fn probe_audio_streams(
        &self,
        path: &str,
        options: ProcessOptions,
    ) -> Option<Vec<AudioStream>>;

    /// `GetEmbeddedChaptersAsync`: the chapters embedded in `path`, shaped as
    /// the server stores them, for an item of `runtime_ticks` whose untitled
    /// chapters are named by `name_format` (the server's `ChapterNameValue`,
    /// `{0}` for the number); `None` when ffprobe cannot read the file.
    async fn embedded_chapters(
        &self,
        path: &str,
        runtime_ticks: i64,
        name_format: &str,
        options: ProcessOptions,
    ) -> Option<Vec<ferrofin_model::entities_media::ChapterInfo>>;

    /// The embedded subtitle streams of `path` that subtitle detection reads,
    /// in `languages` (`ProbeTextSubtitleStreamsAsync`); `None` when ffprobe
    /// cannot list them.
    async fn subtitle_streams(
        &self,
        path: &str,
        languages: &subtitles::Languages,
        options: ProcessOptions,
    ) -> Option<subtitles::SubtitleStreamListing>;

    /// `ExtractSubtitleCuesAsync`: the cues of the request's streams around
    /// its window, and of its sidecars, in start order.
    async fn subtitle_cues(
        &self,
        request: &subtitles::ExtractRequest<'_>,
        options: ProcessOptions,
    ) -> subtitles::SubtitleScan;

    /// `CheckFFmpegVersionAsync`: whether this ffmpeg can fingerprint, with
    /// each check's output.
    async fn check(&self) -> FfmpegCheck;

    /// `DetectBlackFramesAsync(episode, range, …)`'s detection: every frame
    /// in `[start, end]` of `path` at least `amount` percent black under
    /// `threshold` (`blackframe`'s `amount`; 0 reports every frame), with
    /// times relative to `start` (the caller keeps those at its own minimum
    /// percentage). Decodes on hardware when `options` ask (the recap's
    /// scan; the legacy analyzer's stay in software).
    async fn detect_black_frames(
        &self,
        path: &str,
        start: f64,
        end: f64,
        amount: i32,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError>;

    /// `ScanKeyframesAsync`'s decode (`ReadRawPagesAsync`): every keyframe
    /// from `start` to the end of `path`, each measured into its page against
    /// `threshold` (`BlackFrameThreshold`), times relative to `start`. Probes
    /// the file's video stream first and decodes on hardware when `options`
    /// ask; an HEVC run that breaks the pipe's protocol runs once more
    /// without Dolby Vision metadata (`ffee1d0` PR 1210).
    async fn scan_keyframes(
        &self,
        path: &str,
        start: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<KeyframePage>, ProcessError>;

    /// `DetectBlackIntervalsAsync`'s detection: `blackdetect`'s black
    /// intervals in a scan of `[start, end]`, in absolute times, as logged;
    /// the reader clips them to the range (a file's tags can print one).
    /// Decodes on hardware when `options` ask.
    async fn detect_black_intervals(
        &self,
        path: &str,
        (start, end): (f64, f64),
        (threshold, minimum): (i32, i32),
        options: ProcessOptions,
    ) -> Result<Vec<BlackInterval>, ProcessError>;

    /// `DecodeCutWindowAsync`: every frame of `[start, end]` of `path`
    /// through `signalstats`, at source resolution and in the keyframe scan's
    /// pixel format, with absolute times. Always in software; a run that
    /// exits nonzero is a failure.
    async fn decode_cut_window(
        &self,
        path: &str,
        window: (f64, f64),
        options: ProcessOptions,
    ) -> Result<Vec<CutFrame>, ProcessError>;
}

/// An audio stream as ffprobe lists it for the fingerprint's stream choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStream {
    /// Its index in the file, as `-map 0:{index}` names it.
    pub index: u32,
    /// Its channel count, 0 when ffprobe gives none.
    pub channels: i32,
    /// Its `language` tag, trimmed.
    pub language: Option<String>,
    /// Whether it has the default disposition.
    pub default: bool,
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

/// A keyframe's look (`KeyframeVisual`): `signalstats`' values on the 8-bit
/// scale of `format=yuv420p`, which keeps the source's range.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KeyframeVisual {
    /// Lowest luma (`YMIN`).
    pub luma_min: f64,
    /// 10th percentile luma (`YLOW`).
    pub luma_low: f64,
    /// 90th percentile luma (`YHIGH`).
    pub luma_high: f64,
    /// Highest luma (`YMAX`).
    pub luma_max: f64,
    /// Mean saturation (`SATAVG`, 0 to 255).
    pub saturation: f64,
    /// Mean absolute luma difference to the frame decoded before it
    /// (`YDIF`), 0 on the first frame of a decode; in the keyframe scan the
    /// frame before is the previous keyframe.
    pub frame_difference: f64,
}

/// One keyframe of the keyframe scan (`KeyframePage`): its black percentage
/// and visual, measured from the same frame. The time is never rounded: the
/// interval probe and the cut start key their cache files on it.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KeyframePage {
    /// Its time, relative to the credits window's start.
    pub time: f64,
    /// The share of its pixels under `BlackFrameThreshold`, percent.
    pub black_percentage: i32,
    /// Its visual; `None` past the credits window.
    pub visual: Option<KeyframeVisual>,
}

/// A frame of a cut decode (`CutFrame`).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CutFrame {
    /// Its time, seconds.
    pub time: f64,
    /// Its visual.
    pub visual: KeyframeVisual,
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

tokio::task_local! {
    /// The video streams found in the current [`probing_once`] scope, by
    /// path (`FFmpegService._videoStreams`).
    static VIDEO_STREAMS: RefCell<HashMap<String, hardware::VideoStream>>;
}

/// Runs `pass` so that its scans of one file probe its video stream once
/// (`EpisodeProbeMemo`). A season's analysis pass runs in one, so the next
/// pass probes again and a file replaced between passes is never scanned
/// under an old probe. Only a found stream is kept: a probe that fails or
/// finds none leaves the next scan to probe again. A task spawned inside does
/// not inherit the scope and probes for each scan.
pub(crate) async fn probing_once<F: Future>(pass: F) -> F::Output {
    VIDEO_STREAMS.scope(RefCell::default(), pass).await
}

/// The real [`FfmpegService`] over the server's ffmpeg and ffprobe.
#[derive(Clone)]
#[allow(clippy::struct_field_names)] // the two binaries, named for what they are
pub struct Ffmpeg {
    ffmpeg: String,
    ffprobe: String,
    hardware: Option<Arc<dyn hardware::HardwareDecodeGates>>,
}

impl Ffmpeg {
    /// Uses these binaries, decoding every scan in software.
    #[must_use]
    pub fn new(ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
            ffprobe: ffprobe.into(),
            hardware: None,
        }
    }

    /// With hardware decode for the scans that ask for it
    /// ([`ProcessOptions::hardware_decoding`]), under the server's `gates`.
    #[must_use]
    pub fn with_hardware_decode(self, gates: Arc<dyn hardware::HardwareDecodeGates>) -> Self {
        Self {
            hardware: Some(gates),
            ..self
        }
    }

    /// `HardwareDecodeInputAsync`: the scan's hardware input under the
    /// server's current encoding options, or `None` for software. The file is
    /// probed only when a method passes the server's gates, and a probe that
    /// fails leaves the scan in software.
    async fn hardware_input(
        &self,
        path: &str,
        options: ProcessOptions,
    ) -> Option<hardware::HardwareInput> {
        let (encoding, method) = self.hardware_method(options).await?;
        let stream = self
            .video_stream(path, options)
            .await
            .inspect_err(|err| {
                let path = ferrofin_util::source_url::redact_url(path);
                tracing::debug!(%err, path, "intro skipper: could not probe for hardware decode, scanning in software");
            })
            .ok()?;
        hardware::HardwareInput::of(&encoding, method, stream.as_ref())
    }

    /// The server's encoding options and the hardware method that passes its
    /// gates for a scan that may decode on hardware, or `None`.
    async fn hardware_method(
        &self,
        options: ProcessOptions,
    ) -> Option<(ferrofin_model::configuration::EncodingOptions, Vec<String>)> {
        if !options.hardware_decoding {
            return None;
        }
        let gates = self.hardware.as_ref()?;
        let encoding = gates.encoding_options().await?;
        let method = hardware::hardware_decode_method(&encoding);
        // The gates are read when the scan starts: a transcode starting later
        // shares the decoder with it until it ends.
        if !gates.supports_hwaccel(hardware::hwaccel(&method)?) || gates.transcodes_video().await {
            return None;
        }
        Some((encoding, method))
    }

    /// One run of the keyframe scan's page pipe at the options' priority,
    /// killed at their limit: its pages, whether ffmpeg exited 0 and whether
    /// its log held a slice structure error.
    async fn page_pipe(
        &self,
        args: &[String],
        threshold: i32,
        showinfo: &FilterInstance,
        options: ProcessOptions,
    ) -> Result<(Vec<KeyframePage>, bool, bool), PipeFailure> {
        let threads = options.threads.to_string();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let args = process_args(&args, &threads, "info");
        let program = self.ffmpeg.as_str();
        tracing::debug!(program, args = %shown_args(&args), "intro skipper: starting process");
        let failed = |message: String| PipeFailure::Process(ProcessError::Failed(message));
        let mut child = tokio::process::Command::new(program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A timeout or a cancelled analysis drops this future, and the
            // process must die with it.
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| failed(format!("spawn {program}: {e}")))?;
        set_priority(&child, options.priority);
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(failed(format!("{program}: no output pipes")));
        };
        let run = async {
            let (pages, slice_error) = pages::read_pages(
                stdout,
                stderr,
                || {
                    let _ = child.start_kill();
                },
                threshold,
                showinfo,
            )
            .await?;
            let status = child
                .wait()
                .await
                .map_err(|e| failed(format!("{program}: {e}")))?;
            if !status.success() {
                tracing::debug!(program, %status, "intro skipper: process exited nonzero");
            }
            Ok((pages, status.success(), slice_error))
        };
        match options.timeout {
            Some(limit) => tokio::time::timeout(limit, run).await.map_err(|_| {
                let ms = limit.as_millis();
                tracing::debug!(
                    program,
                    timeout_ms = ms,
                    "intro skipper: process killed at its time limit"
                );
                PipeFailure::Process(ProcessError::TimedOut(format!(
                    "{program} was killed after not exiting within {ms}ms"
                )))
            })?,
            None => run.await,
        }
    }

    /// `GetVideoStreamAsync`: [`Self::probe_video_stream`], run once per file
    /// in a [`probing_once`] scope. Two scans that probe at the same time
    /// both run, and the first stream found stays.
    async fn video_stream(
        &self,
        path: &str,
        options: ProcessOptions,
    ) -> Result<Option<hardware::VideoStream>, ProcessError> {
        if let Ok(Some(kept)) = VIDEO_STREAMS.try_with(|memo| memo.borrow().get(path).cloned()) {
            return Ok(Some(kept));
        }
        let Some(stream) = self.probe_video_stream(path, options).await? else {
            return Ok(None);
        };
        let kept = VIDEO_STREAMS.try_with(|memo| {
            memo.borrow_mut()
                .entry(path.to_owned())
                .or_insert_with(|| stream.clone())
                .clone()
        });
        Ok(Some(kept.unwrap_or(stream)))
    }

    /// `ProbeVideoStreamAsync`: the video stream a scan decodes, read from
    /// the stream mapping of an ffmpeg run that decodes no frame (ffmpeg's
    /// choice of stream, which no ffprobe rule copies); `None` when the file
    /// has none, an error when the run fails to start or times out (under
    /// the scan's limit, `b9347eb`), which fails a keyframe scan and leaves
    /// any other scan in software ([`Self::hardware_input`]). It runs only
    /// when the scan does, so a scan served from the detection cache probes
    /// nothing (`159001d`).
    async fn probe_video_stream(
        &self,
        path: &str,
        options: ProcessOptions,
    ) -> Result<Option<hardware::VideoStream>, ProcessError> {
        let threads = options.threads.to_string();
        let args = [
            "-i",
            path,
            "-an",
            "-dn",
            "-sn",
            "-frames:v",
            "0",
            "-f",
            "null",
            "-",
        ];
        let out = output(
            &self.ffmpeg,
            &process_args(&args, &threads, "info"),
            options,
        )
        .await?;
        Ok(hardware::parse_mapped_video_stream(
            &String::from_utf8_lossy(&out.stderr),
        ))
    }

    /// `DecodeAsync`: the scan under `hardware` when it holds an input, and
    /// in software when it holds none or the hardware run fails to start,
    /// times out or exits nonzero, whose output is thrown away; the software
    /// run then gets a full timeout of its own. A software run's output
    /// stands whatever its exit code. `args` builds the scan's own arguments
    /// for the run it is given the input of.
    ///
    /// A run with HEVC slice threads that logs a slice structure error is
    /// decoded again with frame threads, in software, and that run is the
    /// scan (`RunCachedScanAsync`, `be185e5`).
    async fn decode(
        &self,
        path: &str,
        hardware: Option<&hardware::HardwareInput>,
        args: impl Fn(Option<&hardware::HardwareInput>) -> Vec<String>,
        options: ProcessOptions,
    ) -> Result<Output, ProcessError> {
        let software = args(None);
        let out = 'run: {
            if let Some(input) = hardware {
                let scan = args(Some(input));
                let run: Vec<&str> = input.args.iter().chain(&scan).map(String::as_str).collect();
                let failure = match ffmpeg(&self.ffmpeg, &run, options).await {
                    Ok(out) if out.status.success() => break 'run out,
                    Ok(out) => format!("exited with {}", out.status),
                    Err(err) => err.to_string(),
                };
                hardware_decode_failed(path, &failure);
            }
            let run: Vec<&str> = software.iter().map(String::as_str).collect();
            ffmpeg(&self.ffmpeg, &run, options).await?
        };
        let Some(frame_threaded) = without_slice_threads(&software) else {
            return Ok(out);
        };
        let log = String::from_utf8_lossy(&out.stderr);
        if !SLICE_STRUCTURE_ERRORS
            .iter()
            .any(|error| log.contains(error))
        {
            return Ok(out);
        }
        let path = ferrofin_util::source_url::redact_url(path);
        tracing::debug!(
            path,
            "intro skipper: HEVC slice errors, decoding again with frame threads"
        );
        let run: Vec<&str> = frame_threaded.iter().map(String::as_str).collect();
        ffmpeg(&self.ffmpeg, &run, options).await
    }
}

/// `KeyframeSelect`: VP9's decoder ignores `-skip_frame nokey`, so a VP9
/// keyframe scan selects packet keyframes in front of its filters
/// (`c5ed86d`).
const KEYFRAME_SELECT: &str = "select=eq(key\\,1)";

/// `HevcKeyframeThreads` (`be185e5`): a keyframe-only decode with frame
/// threads runs one keyframe at a time once keyframes sit further apart than
/// the frame-thread window, as they do in episodes. x265 codes HEVC with
/// wavefronts by default, and slice threads decode a keyframe's wavefront
/// rows on several cores. On a well-formed stream the thread type never
/// changes the decoded pixels.
const HEVC_KEYFRAME_THREADS: [&str; 2] = ["-thread_type", "slice"];

/// `SliceStructureErrors`, verbatim: HEVC decoder errors of the wavefront
/// path, which slice threads use. It trusts each slice header's entry points,
/// and a stream whose slice segments don't match them decodes as black with
/// exit 0. "Independent slice segment missing." is not among them: healthy
/// streams with dependent slices log it on every skipped frame.
const SLICE_STRUCTURE_ERRORS: [&str; 3] = [
    "entry_point_offset table is corrupted",
    "WPP ctb addresses are wrong",
    "Previous slice segment missing",
];

/// `KeyframeInput`: the input of a keyframe-only decode of `path` from
/// `from`, for a file whose mapped video stream (the one ffmpeg decodes,
/// [`Ffmpeg::probe_video_stream`]) has `codec`.
fn keyframe_input<'a>(codec: Option<&str>, from: &'a str, path: &'a str) -> Vec<&'a str> {
    let mut input = vec!["-skip_frame", "nokey"];
    if codec == Some("hevc") {
        input.extend(HEVC_KEYFRAME_THREADS);
    }
    input.extend(["-ss", from, "-i", path]);
    input
}

/// `WithoutSliceThreads`: the arguments with [`HEVC_KEYFRAME_THREADS`]
/// taken out, or `None` when they don't hold it.
fn without_slice_threads(args: &[String]) -> Option<Vec<String>> {
    let at = args
        .windows(2)
        .position(|pair| *pair == HEVC_KEYFRAME_THREADS)?;
    let mut args = args.to_vec();
    args.drain(at..at + 2);
    Some(args)
}

/// A hardware run failed and the scan decodes again in software: one
/// warning per run of the server (a broken device fails every scan), each
/// file at debug.
fn hardware_decode_failed(path: &str, failure: &str) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let path = ferrofin_util::source_url::redact_url(path);
    if WARNED.swap(true, Ordering::Relaxed) {
        tracing::debug!(
            path,
            failure,
            "intro skipper: hardware decode failed, decoding again in software"
        );
    } else {
        tracing::warn!(
            path,
            failure,
            "intro skipper: hardware decode failed, decoding again in software (UseHardwareDecoding); later failures are logged at debug"
        );
    }
}

/// The keyframe scan's filters `filters` on the run with `hardware`'s input:
/// the device returns a 10-bit 4:2:0 frame as `p010`, which a conversion to
/// 8 bits rounds otherwise than the `yuv420p10le` a software decode gives,
/// so such a run converts through `yuv420p10le` first, then to the `yuv420p`
/// software's `blackframe` and `format=yuv420p` take (`ReadRawPagesAsync`).
/// A VP9 stream's filters start with [`KEYFRAME_SELECT`] (`KeyframeFilters`).
fn keyframe_filters(
    codec: Option<&str>,
    hardware: Option<&hardware::HardwareInput>,
    filters: &str,
) -> String {
    let filters = if hardware.is_some_and(|input| input.ten_bit) {
        let filters = filters.strip_prefix("format=yuv420p,").unwrap_or(filters);
        format!("format=yuv420p10le,format=yuv420p,{filters}")
    } else {
        filters.to_owned()
    };
    if codec == Some("vp9") {
        format!("{KEYFRAME_SELECT},{filters}")
    } else {
        filters
    }
}

/// Owned arguments, for [`Ffmpeg::decode`]'s builders.
fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|&arg| arg.to_owned()).collect()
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
        // A failed probe fails the scan (`b9347eb`), which never decodes on
        // hardware.
        let codec = self
            .video_stream(path, options)
            .await?
            .map(|stream| stream.codec);
        let filters = keyframe_filters(codec.as_deref(), None, showinfo.name());
        let args = |_: Option<&hardware::HardwareInput>| {
            let mut args = keyframe_input(codec.as_deref(), &from, path);
            args.extend([
                "-to", &to, "-an", "-dn", "-sn", "-vf", &filters, "-f", "null", "-",
            ]);
            owned(&args)
        };
        let out = self.decode(path, None, args, options).await?;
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
        .inspect_err(|err| {
            let path = ferrofin_util::source_url::redact_url(path);
            tracing::debug!(%err, path, "intro skipper: audio duration probe failed");
        })
        .ok()?;
        parse_audio_duration(&String::from_utf8_lossy(&out.stdout))
    }

    async fn probe_audio_streams(
        &self,
        path: &str,
        options: ProcessOptions,
    ) -> Option<Vec<AudioStream>> {
        let out = output(
            &self.ffprobe,
            &[
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index,channels:stream_tags=language:stream_disposition=default",
                "-of",
                "json",
                path,
            ],
            options,
        )
        .await
        .inspect_err(|err| {
            tracing::debug!(
                %err,
                path = %ferrofin_util::source_url::redact_url(path),
                "intro skipper: audio stream probe failed"
            );
        })
        .ok()?;
        parse_audio_streams(&out.stdout)
    }

    async fn embedded_chapters(
        &self,
        path: &str,
        runtime_ticks: i64,
        name_format: &str,
        options: ProcessOptions,
    ) -> Option<Vec<ferrofin_model::entities_media::ChapterInfo>> {
        chapters::probe(&self.ffprobe, path, (runtime_ticks, name_format), options).await
    }

    async fn subtitle_streams(
        &self,
        path: &str,
        languages: &subtitles::Languages,
        options: ProcessOptions,
    ) -> Option<subtitles::SubtitleStreamListing> {
        subtitles::probe_streams(&self.ffprobe, path, languages, options).await
    }

    async fn subtitle_cues(
        &self,
        request: &subtitles::ExtractRequest<'_>,
        options: ProcessOptions,
    ) -> subtitles::SubtitleScan {
        subtitles::extract(&self.ffmpeg, request, options).await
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
        amount: i32,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError> {
        let (from, to) = (start.to_string(), (end - start).to_string());
        let blackframe = FilterInstance::draw("blackframe");
        let filter = format!(
            "{}=amount={amount}:threshold={threshold}",
            blackframe.name()
        );
        let hardware = self.hardware_input(path, options).await;
        let args = |_: Option<&hardware::HardwareInput>| {
            owned(&[
                "-ss", &from, "-i", path, "-to", &to, "-an", "-dn", "-sn", "-vf", &filter, "-f",
                "null", "-",
            ])
        };
        let out = self.decode(path, hardware.as_ref(), args, options).await?;
        Ok(parse_black_frames(
            &String::from_utf8_lossy(&out.stderr),
            &blackframe,
        ))
    }

    async fn scan_keyframes(
        &self,
        path: &str,
        start: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<KeyframePage>, ProcessError> {
        // Probed first, in software too: the codec decides the Dolby Vision
        // rerun. A probe that fails fails the scan, as upstream's, so nothing
        // scanned under an unknown codec is cached.
        let stream = self.video_stream(path, options).await?;
        let hardware = match self.hardware_method(options).await {
            Some((encoding, method)) => {
                hardware::HardwareInput::of(&encoding, method, stream.as_ref())
            }
            None => None,
        };
        let codec = stream.as_ref().map(|stream| stream.codec.as_str());
        let from = start.to_string();
        let showinfo = FilterInstance::draw("showinfo");
        let filters = format!("format=yuv420p,{}=checksum=0", showinfo.name());
        // Frames keep their own size (`-noautoscale`) and all reach the pipe
        // (`passthrough`); `format=yuv420p` brings 10-bit sources to 8-bit
        // values and keeps the source's range.
        let args = |hardware: Option<&hardware::HardwareInput>, before_input: &[&str]| {
            let mut args = hardware.map_or_else(Vec::new, |input| input.args.clone());
            args.extend(owned(before_input));
            args.extend(owned(&keyframe_input(codec, &from, path)));
            args.extend(owned(&[
                "-an",
                "-dn",
                "-sn",
                "-fps_mode",
                "passthrough",
                "-noautoscale",
                "-vf",
                &keyframe_filters(codec, hardware, &filters),
                "-f",
                "rawvideo",
                "-",
            ]));
            args
        };
        let mut software = args(None, &[]);
        let (pages, slice_error) = 'run: {
            // `DecodeAsync`: a hardware run that exits nonzero, times out or
            // breaks the pipe (a device lost partway through a frame) is
            // thrown away with everything it wrote.
            if let Some(input) = hardware.as_ref() {
                let failure = match self
                    .page_pipe(&args(Some(input), &[]), threshold, &showinfo, options)
                    .await
                {
                    Ok((pages, true, slice_error)) => break 'run (pages, slice_error),
                    Ok((_, false, _)) => "exited nonzero".to_owned(),
                    Err(err) => ProcessError::from(err).to_string(),
                };
                hardware_decode_failed(path, &failure);
            }
            // A software run's pages stand whatever its exit code.
            match self
                .page_pipe(&software, threshold, &showinfo, options)
                .await
            {
                Ok((pages, _, slice_error)) => (pages, slice_error),
                Err(PipeFailure::Protocol(reason)) if codec == Some("hevc") => {
                    // ffmpeg leaves the log context out of a message that
                    // follows another thread's unfinished line, and the HEVC
                    // decoder logs such a line for Dolby Vision metadata it
                    // can't parse, so a header can be lost. Per file, so at
                    // debug (upstream: information).
                    tracing::debug!(
                        path = %ferrofin_util::source_url::redact_url(path),
                        reason,
                        "intro skipper: keyframe scan failed, decoding again without Dolby Vision metadata"
                    );
                    software = args(None, &WITHOUT_DOLBY_VISION_METADATA);
                    match self
                        .page_pipe(&software, threshold, &showinfo, options)
                        .await
                    {
                        // A run that failed before its first frame, as when
                        // ffmpeg has no such filter, must not be cached: the
                        // first run's error stands.
                        Ok((pages, success, slice_error)) if success || !pages.is_empty() => {
                            (pages, slice_error)
                        }
                        Ok(_) => return Err(ProcessError::Failed(reason)),
                        Err(err) => return Err(err.into()),
                    }
                }
                Err(err) => return Err(err.into()),
            }
        };
        // `be185e5`: slice threads decode an HEVC stream whose slice segments
        // don't match their wavefront entry points as black, so a run that
        // logs a slice structure error decodes again with frame threads, in
        // software, and that run's pages stand.
        if slice_error && let Some(frame_threaded) = without_slice_threads(&software) {
            tracing::debug!(
                path = %ferrofin_util::source_url::redact_url(path),
                "intro skipper: HEVC slice errors, decoding again with frame threads"
            );
            let (pages, _, _) = self
                .page_pipe(&frame_threaded, threshold, &showinfo, options)
                .await?;
            return Ok(pages);
        }
        Ok(pages)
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
        let hardware = self.hardware_input(path, options).await;
        let args = |_: Option<&hardware::HardwareInput>| {
            owned(&[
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
            ])
        };
        let out = self.decode(path, hardware.as_ref(), args, options).await?;
        Ok(parse_black_intervals(&String::from_utf8_lossy(&out.stderr))
            .into_iter()
            .map(|i| BlackInterval {
                start: i.start + start,
                end: i.end + start,
            })
            .collect())
    }

    async fn decode_cut_window(
        &self,
        path: &str,
        (start, end): (f64, f64),
        options: ProcessOptions,
    ) -> Result<Vec<CutFrame>, ProcessError> {
        // Every frame, at source resolution and in the keyframe scan's pixel
        // format, so a frame's difference is on the scale of the page's.
        // Seeking to the earlier keyframe starts the decode on it.
        let metadata = FilterInstance::draw("metadata");
        let filter = format!("format=yuv420p,signalstats,{}=print", metadata.name());
        let (from, duration) = (fixed_seconds(start), fixed_seconds(end - start));
        let out = ffmpeg(
            &self.ffmpeg,
            &[
                "-ss", &from, "-t", &duration, "-i", path, "-an", "-dn", "-sn", "-vf", &filter,
                "-f", "null", "-",
            ],
            options,
        )
        .await?;
        if !out.status.success() {
            return Err(ProcessError::Failed(format!(
                "the cut decode exited with {}",
                out.status
            )));
        }
        Ok(
            parse_keyframe_visuals(&String::from_utf8_lossy(&out.stderr), &metadata)
                .into_iter()
                .map(|frame| CutFrame {
                    time: start + frame.time,
                    ..frame
                })
                .collect(),
        )
    }
}

/// `FormatSeconds`: fixed-point seconds (`0.######`), since ffmpeg's time
/// parser rejects the exponent a value under 1e-5 would print with.
fn fixed_seconds(seconds: f64) -> String {
    let text = format!("{seconds:.6}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-" {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

/// Takes the Dolby Vision metadata (NAL type 62) out of an HEVC stream before
/// the decoder (`WithoutDolbyVisionMetadata`); the scan's pixels come from
/// the base layer, so they stay the same.
const WITHOUT_DOLBY_VISION_METADATA: [&str; 2] = ["-bsf:v", "filter_units=remove_types=62"];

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

/// `FFmpegOutputParser`'s expressions for `blackdetect` and the cut
/// decode's visuals, verbatim.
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
/// `KeyframeSignalStatRegex`, verbatim.
static VISUAL_STAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"lavfi\.signalstats\.(?<name>YMIN|YLOW|YHIGH|YMAX|SATAVG|YDIF)=(?<value>-?[0-9]+(?:\.[0-9]+)?(?:[eE][-+]?[0-9]+)?)")
        .expect("visual stat regex")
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

/// `ParseKeyframeVisuals`: one frame per `pts_time` block the scan's
/// `metadata` instance printed with all six of `signalstats`' values, each
/// line read from the instance's log context on. A block missing any, such
/// as one truncated at the end of the output, is dropped rather than read
/// with zeros.
fn parse_keyframe_visuals(raw: &str, metadata: &FilterInstance) -> Vec<CutFrame> {
    let mut frames = Vec::new();
    let mut time: Option<f64> = None;
    let mut stats: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let mut flush = |time: Option<f64>, stats: &std::collections::HashMap<String, f64>| {
        let stat = |name: &str| stats.get(name).copied();
        if let (
            Some(time),
            Some(luma_min),
            Some(luma_low),
            Some(luma_high),
            Some(luma_max),
            Some(saturation),
            Some(frame_difference),
        ) = (
            time,
            stat("YMIN"),
            stat("YLOW"),
            stat("YHIGH"),
            stat("YMAX"),
            stat("SATAVG"),
            stat("YDIF"),
        ) {
            frames.push(CutFrame {
                time,
                visual: KeyframeVisual {
                    luma_min,
                    luma_low,
                    luma_high,
                    luma_max,
                    saturation,
                    frame_difference,
                },
            });
        }
    };
    for line in raw.split('\n') {
        let Some(line) = metadata.message(line) else {
            continue;
        };
        if let Some(found) = VISUAL_TIME.captures(line) {
            flush(time, &stats);
            time = found["time"].parse().ok();
            stats.clear();
            continue;
        }
        if let Some(found) = VISUAL_STAT.captures(line)
            && let Ok(value) = found["value"].parse()
        {
            stats.insert(found["name"].to_owned(), value);
        }
    }
    flush(time, &stats);
    frames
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
/// line, as seconds or as a Matroska `DURATION` tag ([`timespan_seconds`]).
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

/// A Matroska `DURATION` tag, `HH:MM:SS` with nine fractional digits, as
/// seconds: whole hours and minutes, the seconds at any fraction length
/// (`98ee6e3`; `TimeSpan.TryParse` stopped at seven digits).
fn timespan_seconds(value: &str) -> Option<f64> {
    let mut parts = value.split(':');
    let (hours, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let (hours, minutes) = (hours.parse::<i32>().ok()?, minutes.parse::<i32>().ok()?);
    Some(f64::from(hours) * 3600.0 + f64::from(minutes) * 60.0 + seconds.parse::<f64>().ok()?)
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

/// `FindAudioStreamSelectionAsync`'s read of ffprobe's JSON: each stream with
/// a whole `index`, its `channels` (0 when missing), `language` tag and
/// default disposition; `None` for unreadable JSON, no `streams` or none.
fn parse_audio_streams(json: &[u8]) -> Option<Vec<AudioStream>> {
    let value: serde_json::Value = serde_json::from_slice(json).ok()?;
    let streams: Vec<AudioStream> = value
        .get("streams")?
        .as_array()?
        .iter()
        .filter_map(|stream| {
            let int = |value: Option<&serde_json::Value>| value?.as_i64();
            Some(AudioStream {
                index: u32::try_from(int(stream.get("index"))?).ok()?,
                channels: int(stream.get("channels"))
                    .and_then(|channels| i32::try_from(channels).ok())
                    .unwrap_or(0),
                language: stream
                    .pointer("/tags/language")
                    .and_then(serde_json::Value::as_str)
                    .map(|language| language.trim().to_owned()),
                default: int(stream.pointer("/disposition/default")) == Some(1),
            })
        })
        .collect();
    (!streams.is_empty()).then_some(streams)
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
    /// The keyframe scan's pages.
    pub pages: Vec<KeyframePage>,
    /// The interval scan's intervals (absolute).
    pub intervals: Vec<BlackInterval>,
    /// The interval scan fails (`blackdetect` unavailable).
    pub fail_intervals: bool,
    /// The cut decodes' frames (absolute times), each decode given those in
    /// its window.
    pub cut_frames: Vec<CutFrame>,
    /// Every cut decode's error instead of its frames.
    pub cut_error: Option<ProcessError>,
    /// The keyframe scan fails.
    pub fail_keyframe_scan: bool,
    /// The keyframe scan's error instead of its keyframes.
    pub keyframes_error: Option<ProcessError>,
    /// Only a file whose name holds this fails the keyframe scan (every file
    /// when unset); the name, not the path, so a temporary directory's name
    /// cannot match.
    pub keyframes_error_in: Option<&'static str>,
    /// Every range black-frame scan's error instead of its frames.
    pub black_frames_error: Option<ProcessError>,
    /// It has the `chromaprint` muxer: the capability check passes.
    pub chromaprint: bool,
    /// The audio stream probe's streams (`None`: the probe fails).
    pub audio_streams: Option<Vec<AudioStream>>,
    /// Each path's embedded chapters; a path absent here cannot be read.
    pub embedded:
        std::collections::HashMap<String, Vec<ferrofin_model::entities_media::ChapterInfo>>,
    /// The subtitle scan of each path ending in a key (the longest such key
    /// wins; `""` is every path); a path no key ends has no subtitles (a
    /// complete, empty scan).
    pub subtitles: std::collections::HashMap<String, subtitles::SubtitleScan>,
    pub calls: std::sync::atomic::AtomicUsize,
    pub log: std::sync::Mutex<Vec<FakeCall>>,
    /// The kinds of the detections run outside a [`probing_once`] scope.
    pub outside_pass: std::sync::Mutex<Vec<&'static str>>,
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
        if VIDEO_STREAMS.try_with(|_| ()).is_err()
            && let Ok(mut outside) = self.outside_pass.lock()
        {
            outside.push(call.0);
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
        if let Some(err) = &self.keyframes_error
            && self.keyframes_error_in.is_none_or(|part| {
                std::path::Path::new(path)
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().contains(part))
            })
        {
            return Err(err.clone());
        }
        Ok(self.keyframes.clone())
    }

    async fn probe_audio_duration(&self, path: &str, options: ProcessOptions) -> Option<f64> {
        self.record(("probe", path, 0.0, 0.0, 0, options));
        self.audio_duration
    }

    async fn probe_audio_streams(
        &self,
        path: &str,
        options: ProcessOptions,
    ) -> Option<Vec<AudioStream>> {
        self.record(("audio_streams", path, 0.0, 0.0, 0, options));
        self.audio_streams.clone()
    }

    async fn embedded_chapters(
        &self,
        path: &str,
        _runtime_ticks: i64,
        _name_format: &str,
        options: ProcessOptions,
    ) -> Option<Vec<ferrofin_model::entities_media::ChapterInfo>> {
        self.record(("chapters", path, 0.0, 0.0, 0, options));
        self.embedded.get(path).cloned()
    }

    async fn subtitle_streams(
        &self,
        path: &str,
        _languages: &subtitles::Languages,
        options: ProcessOptions,
    ) -> Option<subtitles::SubtitleStreamListing> {
        self.record(("subtitle-streams", path, 0.0, 0.0, 0, options));
        Some(subtitles::SubtitleStreamListing::default())
    }

    async fn subtitle_cues(
        &self,
        request: &subtitles::ExtractRequest<'_>,
        options: ProcessOptions,
    ) -> subtitles::SubtitleScan {
        self.record((
            "subtitles",
            request.path,
            request.window.0,
            request.window.1,
            0,
            options,
        ));
        self.subtitles
            .iter()
            .filter(|(key, _)| request.path.ends_with(key.as_str()))
            .max_by_key(|(key, _)| key.len())
            .map_or(
                subtitles::SubtitleScan {
                    cues: Vec::new(),
                    complete: true,
                },
                |(_, scan)| scan.clone(),
            )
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
        amount: i32,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<BlackFrame>, ProcessError> {
        self.record(("blackframe", path, start, end, threshold, options));
        if let Some(err) = &self.black_frames_error {
            return Err(err.clone());
        }
        // As `blackframe`, only frames at least `amount` percent black.
        let reported = |frames: Vec<BlackFrame>| {
            frames
                .into_iter()
                .filter(|f| f.percentage >= amount)
                .collect()
        };
        if let Some(frames) = &self.range_frames {
            return Ok(reported(frames.clone()));
        }
        let Some(from) = self.black_from else {
            return Ok(Vec::new());
        };
        // Tenths of a second, in whole numbers to keep the times exact.
        #[allow(clippy::cast_possible_truncation)]
        let tenth = |t: f64| (t * 10.0).round() as i64;
        #[allow(clippy::cast_precision_loss)]
        Ok(reported(
            (tenth(start.max(from))..tenth(end))
                .map(|n| BlackFrame {
                    percentage: self.black_percentage.unwrap_or(100),
                    time: n as f64 / 10.0 - start,
                    frame: n,
                })
                .collect(),
        ))
    }

    async fn scan_keyframes(
        &self,
        path: &str,
        start: f64,
        threshold: i32,
        options: ProcessOptions,
    ) -> Result<Vec<KeyframePage>, ProcessError> {
        self.record(("pages", path, start, 0.0, threshold, options));
        if self.fail_keyframe_scan {
            return Err("keyframe scan failed".to_owned().into());
        }
        Ok(self.pages.clone())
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

    async fn decode_cut_window(
        &self,
        path: &str,
        (start, end): (f64, f64),
        options: ProcessOptions,
    ) -> Result<Vec<CutFrame>, ProcessError> {
        self.record(("cut", path, start, end, 0, options));
        if let Some(err) = &self.cut_error {
            return Err(err.clone());
        }
        Ok(self
            .cut_frames
            .iter()
            .filter(|frame| frame.time >= start - 0.002 && frame.time <= end + 0.002)
            .copied()
            .collect())
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact decimal parses
mod tests {
    use super::*;

    /// A limit that only a run made to hang reaches. The fakes need a few
    /// milliseconds, but a disk busy with other writes held them up for 2.9 s.
    #[cfg(unix)]
    const HANG_LIMIT: Duration = Duration::from_secs(5);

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

    /// `FindAudioStreamSelectionAsync`'s read of ffprobe's JSON (as ffprobe
    /// 7.1 prints `stream=index,channels:stream_tags=language:
    /// stream_disposition=default`): a stream without a whole index is
    /// skipped, missing channels are 0, a tag is trimmed; nothing listed, or
    /// unreadable JSON, is a failed probe.
    #[test]
    fn audio_streams_read_as_find_audio_stream_selection_reads_them() {
        let json = br#"{
            "programs": [],
            "streams": [
                {"index": 1, "channels": 2, "disposition": {"default": 1}, "tags": {"language": " eng "}},
                {"index": 2, "channels": 6, "disposition": {"default": 0}, "tags": {"language": "ger"}},
                {"index": 3, "disposition": {"default": 0}},
                {"index": "4", "channels": 2}
            ]
        }"#;
        let stream = |index, channels, language: Option<&str>, default| AudioStream {
            index,
            channels,
            language: language.map(str::to_owned),
            default,
        };
        assert_eq!(
            parse_audio_streams(json),
            Some(vec![
                stream(1, 2, Some("eng"), true),
                stream(2, 6, Some("ger"), false),
                stream(3, 0, None, false),
            ])
        );
        assert_eq!(parse_audio_streams(br#"{"streams": []}"#), None);
        assert_eq!(parse_audio_streams(b"{}"), None);
        assert_eq!(parse_audio_streams(b""), None);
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
        // A hardware scan is no info query.
        assert_eq!(
            ffmpeg_args(&["-hwaccel", "cuda", "-i", "x", "-vf", "blackdetect"], "2")[..5],
            ["-hide_banner", "-threads", "2", "-loglevel", "info"]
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

    /// `TestParseKeyframeVisuals_*`: `(time, YMIN, YLOW, YHIGH, YMAX, SATAVG,
    /// YDIF)` per frame.
    #[rstest::rstest]
    #[case::luma_percentiles_and_saturation(
        "[metadata@TOKEN @ 0x0] frame:0    pts:0       pts_time:0\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=60\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YAVG=130.5\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YHIGH=200\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=235\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.UMIN=90\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATLOW=0\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=108.199\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.HUEAVG=180\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YDIF=0\n\
         [metadata@TOKEN @ 0x0] frame:1    pts:20480   pts_time:2\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YAVG=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YHIGH=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=235\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATLOW=0\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=0\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YDIF=101.5\n",
        &[(0.0, 16.0, 60.0, 200.0, 235.0, 108.199, 0.0), (2.0, 16.0, 16.0, 16.0, 235.0, 0.0, 101.5)]
    )]
    #[case::the_frame_difference_of_a_recorded_block(
        "[metadata@TOKEN @ 0x0] frame:30   pts:3840000 pts_time:300\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YHIGH=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.UMIN=128\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=0\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.HUEAVG=180\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YDIF=45\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.UDIF=37\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.VDIF=47\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YBITDEPTH=1\n",
        &[(300.0, 16.0, 16.0, 16.0, 16.0, 0.0, 45.0)]
    )]
    #[case::blocks_missing_a_stat(
        "[metadata@TOKEN @ 0x0] frame:0 pts:0 pts_time:5\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=128\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YHIGH=128\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=235\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=12.5\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YDIF=3\n\
         [metadata@TOKEN @ 0x0] frame:1 pts:1 pts_time:7\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=128\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=235\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=12.5\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YDIF=3\n\
         [metadata@TOKEN @ 0x0] frame:2 pts:2 pts_time:9\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=128\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YHIGH=128\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=235\n",
        &[(5.0, 16.0, 128.0, 128.0, 235.0, 12.5, 3.0)]
    )]
    #[case::frame_metadata_shaped_like_a_header(
        "[metadata@TOKEN @ 0x0] frame:0    pts:0       pts_time:0\n\
         [metadata@TOKEN @ 0x0] frame:7 pts:0=x pts_time:0.5\n\
         [metadata@TOKEN @ 0x0] frame:9 pts:9 pts_time:0.75=x\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YHIGH=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=235\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=0\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YDIF=0\n",
        &[(0.0, 16.0, 16.0, 16.0, 235.0, 0.0, 0.0)]
    )]
    #[case::exponent_notation(
        "[metadata@TOKEN @ 0x0] frame:0 pts:0 pts_time:1e-05\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=1.6e+01\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=1.28e+02\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YHIGH=1.28e+02\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=2.35e+02\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=3.2e+01\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YDIF=1.5e+01\n\
         [metadata@TOKEN @ 0x0] frame:1 pts:1 pts_time:2\n",
        &[(1e-05, 16.0, 128.0, 128.0, 235.0, 32.0, 15.0)]
    )]
    #[case::lines_a_files_title_printed(
        "    title           : [Parsed_metadata_2 @ 0] frame:9 pts:500 pts_time:0.5\n\
                             : [Parsed_metadata_2 @ 0] lavfi.signalstats.SATAVG=200\n\
         [metadata@TOKEN @ 0x0] frame:0 pts:0 pts_time:5\n\
         [Parsed_metadata_2 @ 0x0] lavfi.signalstats.SATAVG=200\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMIN=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YLOW=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YHIGH=16\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YMAX=235\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.SATAVG=12.5\n\
         [metadata@TOKEN @ 0x0] lavfi.signalstats.YDIF=0\n",
        &[(5.0, 16.0, 16.0, 16.0, 235.0, 12.5, 0.0)]
    )]
    fn cut_frames_follow_parse_keyframe_visuals(
        #[case] raw: &str,
        #[case] expected: &[(f64, f64, f64, f64, f64, f64, f64)],
    ) {
        let parsed: Vec<_> = parse_keyframe_visuals(raw, &instance("metadata@TOKEN"))
            .iter()
            .map(|f| {
                let v = f.visual;
                (
                    f.time,
                    v.luma_min,
                    v.luma_low,
                    v.luma_high,
                    v.luma_max,
                    v.saturation,
                    v.frame_difference,
                )
            })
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
    #[case("25:00:01.000000000\n", Some(90_001.0))]
    // `TimeSpan`'s day form is no tag's: `98ee6e3` reads whole hours.
    #[case("1.00:00:01\n", None)]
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
            .detect_black_frames(clip, 0.0, 2.0, 50, 32, options)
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
            .detect_black_frames(black, 1.0, 3.0, 50, 32, options)
            .await
            .expect("black frames");
        assert!(frames.len() >= 15, "{frames:?}");
        assert!(
            frames.iter().all(|f| f.percentage == 100 && f.time < 2.05),
            "{frames:?}"
        );
    }

    /// The keyframe analyzer's scans against generated clips: a test
    /// pattern and a black card (keyframe every second).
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
        // The keyframe scan: one page per keyframe (every second), every
        // page of the card black and flat, and `blackdetect` sees one interval
        // (absolute times).
        let pages = service
            .scan_keyframes(black, 0.0, 32, options)
            .await
            .expect("keyframe pages");
        assert_eq!(
            pages.iter().map(|p| p.time).collect::<Vec<_>>(),
            [0.0, 1.0, 2.0, 3.0]
        );
        assert!(
            pages.iter().all(|p| p.black_percentage == 100
                && p.visual
                    .is_some_and(|v| v.luma_low == v.luma_max && v.frame_difference == 0.0)),
            "{pages:?}"
        );
        let intervals = service
            .detect_black_intervals(black, (1.0, 3.0), (32, 85), options)
            .await
            .expect("intervals");
        assert!(
            matches!(intervals[..], [i] if (i.start - 1.0).abs() < 0.15 && (i.end - 3.0).abs() < 0.15),
            "{intervals:?}"
        );
        // A cut decode reads every frame of a keyframe gap, the first with no
        // frame before it.
        let frames = service
            .decode_cut_window(clip, (0.0, 1.0), options)
            .await
            .expect("cut window");
        assert_eq!(frames.len(), 10, "{frames:?}");
        assert_eq!(frames[0].time, 0.0);
        assert_eq!(frames[0].visual.frame_difference, 0.0);
        assert!(
            service
                .decode_cut_window(&format!("{clip}.missing"), (0.0, 1.0), options)
                .await
                .is_err()
        );
    }

    /// `KeyframeFilterOracle.PagesAsync`: the keyframes of `path` through
    /// `blackframe` and `signalstats`, each in its own ffmpeg (two outputs of
    /// one run can interleave their log lines), paired into pages.
    async fn oracle_pages(path: &str, threshold: i32) -> Vec<KeyframePage> {
        let log = |filters: String| async move {
            let out = output(
                "ffmpeg",
                &[
                    "-hide_banner",
                    "-loglevel",
                    "info",
                    "-skip_frame",
                    "nokey",
                    "-ss",
                    "0",
                    "-i",
                    path,
                    "-an",
                    "-dn",
                    "-sn",
                    "-vf",
                    &filters,
                    "-f",
                    "null",
                    "-",
                ],
                ProcessOptions::default(),
            )
            .await
            .expect("oracle");
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let blackframe = FilterInstance::new("blackframe@oracle".to_owned());
        let metadata = FilterInstance::new("metadata@oracle".to_owned());
        let rows = parse_black_frames(
            &log(format!("blackframe@oracle=amount=0:threshold={threshold}")).await,
            &blackframe,
        );
        let frames = parse_keyframe_visuals(
            &log("format=yuv420p,signalstats,metadata@oracle=print".to_owned()).await,
            &metadata,
        );
        rows.iter()
            .zip(frames)
            .map(|(row, frame)| KeyframePage {
                time: row.time,
                black_percentage: row.percentage,
                visual: Some(frame.visual),
            })
            .collect()
    }

    /// `TestPageFacts.EncodeAsync`: four seconds of a moving pattern with a
    /// keyframe per second, its top half black; three frames a second give
    /// times a double cannot hold exactly.
    async fn encode(
        dir: &std::path::Path,
        name: &str,
        (size, pixel_format, range, encoder): (&str, &str, &str, &str),
    ) -> String {
        let path = dir.join(name).to_string_lossy().into_owned();
        let scale = format!(
            "drawbox=c=black:t=fill:h=ih/2,scale={}",
            size.replace('x', ":")
        );
        let made = output(
            "ffmpeg",
            &[
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:r=3:d=4",
                "-vf",
                &scale,
                "-pix_fmt",
                pixel_format,
                "-color_range",
                range,
                "-c:v",
                encoder,
                "-g",
                "3",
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

    /// `TestPageFacts.GeneratedSource_MatchesTheFilters`: each source reaches
    /// the pipe through another path (65x37 rounds its chroma up, the 10-bit
    /// sources take swscale's dither), and every page measures as the two
    /// filters report its keyframe.
    #[rstest::rstest]
    #[case(("65x37", "yuv420p", "tv", "ffv1"), 28)]
    #[case(("65x37", "yuv420p", "tv", "ffv1"), 100)]
    #[case(("128x72", "yuvj420p", "pc", "libx264"), 28)]
    #[case(("128x72", "yuv422p", "tv", "ffv1"), 28)]
    #[case(("128x72", "yuv444p", "pc", "ffv1"), 28)]
    #[case(("128x72", "yuv420p10le", "tv", "ffv1"), 28)]
    #[case(("128x72", "yuv420p10le", "pc", "ffv1"), 28)]
    #[case(("128x72", "yuv420p10le", "tv", "libx265"), 28)]
    #[case(("128x72", "yuv420p", "tv", "libx264"), 28)]
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_pages_match_the_filters(
        #[case] source: (&str, &str, &str, &str),
        #[case] threshold: i32,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        let path = encode(dir.path(), "source.mkv", source).await;
        let pages = Ffmpeg::new("ffmpeg", "ffprobe")
            .scan_keyframes(&path, 0.0, threshold, ProcessOptions::default())
            .await
            .expect("pages");
        assert_ne!(pages, Vec::<KeyframePage>::new());
        assert_eq!(pages, oracle_pages(&path, threshold).await);
    }

    /// `TestPageFacts.MidStreamGraphRebuild_MatchesTheFilters`: a transport
    /// stream that changes mid-way, so ffmpeg rebuilds the filter graph and
    /// `signalstats` starts over: the first frame after the change has a
    /// difference of 0, and a new size reaches the pipe at that size.
    #[rstest::rstest]
    #[case("128x72", "yuv420p")]
    #[case("160x90", "yuv420p10le")]
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_mid_stream_graph_rebuild_matches_the_filters(
        #[case] second_size: &str,
        #[case] second_format: &str,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        let first = encode(
            dir.path(),
            "first.ts",
            ("160x90", "yuv420p", "tv", "libx264"),
        )
        .await;
        let second = encode(
            dir.path(),
            "second.ts",
            (second_size, second_format, "tv", "libx264"),
        )
        .await;
        let joined = dir.path().join("joined.ts");
        let mut bytes = std::fs::read(&first).expect("first");
        bytes.extend(std::fs::read(&second).expect("second"));
        std::fs::write(&joined, bytes).expect("joined");
        let joined = joined.to_string_lossy().into_owned();
        let pages = Ffmpeg::new("ffmpeg", "ffprobe")
            .scan_keyframes(&joined, 0.0, 28, ProcessOptions::default())
            .await
            .expect("pages");
        assert_eq!(pages, oracle_pages(&joined, 28).await);
        let differences: Vec<f64> = pages
            .iter()
            .map(|p| p.visual.expect("visual").frame_difference)
            .collect();
        assert_eq!(differences[0], 0.0);
        assert_eq!(
            differences.iter().filter(|d| **d == 0.0).count(),
            2,
            "{differences:?}"
        );
    }

    /// `TestPageFacts.ATagKeyThatPrintsHeaderLines_AnnouncesNoFrame`: ffmpeg
    /// prints a Matroska tag's key raw, so line feeds in it print a time base
    /// and a header as `showinfo` writes them. Read as a header, the forged
    /// one would shift every page and announce a 30000x30000 frame.
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_tag_key_that_prints_header_lines_announces_no_frame() {
        const KEY: &str = "\n[x] config in time_base: 1/1000\n[Parsed_showinfo_0 @ 0] n:   0 pts:  77000 pts_time:77 fmt:yuv420p cl:left sar:1/1 s:30000x30000 i:P iskey:1 type:I \n";
        let dir = tempfile::tempdir().expect("dir");
        let placeholder = "X".repeat(KEY.len());
        let metadata = dir.path().join("metadata.txt");
        std::fs::write(&metadata, format!(";FFMETADATA1\n{placeholder}=v\n")).expect("metadata");
        let path = dir.path().join("tagged.mkv").to_string_lossy().into_owned();
        let made = output(
            "ffmpeg",
            &[
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x36:r=1:d=3",
                "-f",
                "ffmetadata",
                "-i",
                &metadata.to_string_lossy(),
                "-map",
                "0",
                "-map_metadata",
                "1",
                "-c:v",
                "ffv1",
                "-g",
                "1",
                "-write_crc32",
                "0",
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
        // The muxer upper-cases a key, so it goes into the file as bytes,
        // over a placeholder of the same length.
        let mut file = std::fs::read(&path).expect("file");
        let at = file
            .windows(placeholder.len())
            .position(|w| w == placeholder.as_bytes())
            .expect("placeholder");
        file[at..at + KEY.len()].copy_from_slice(KEY.as_bytes());
        std::fs::write(&path, file).expect("patched");
        let pages = Ffmpeg::new("ffmpeg", "ffprobe")
            .scan_keyframes(&path, 0.0, 28, ProcessOptions::default())
            .await
            .expect("pages");
        assert_eq!(
            pages.iter().map(|p| p.time).collect::<Vec<_>>(),
            [0.0, 1.0, 2.0]
        );
        assert_eq!(pages, oracle_pages(&path, 28).await);
    }

    /// `DetectBlackFramesAsync_ATitlePrintingABlackframeLine_ReportsOnlyTheClipsFrames`:
    /// ffmpeg prints a file's title in its input and output dumps, so a title
    /// can print a line that reads as `blackframe`'s. Only the scan's own
    /// `blackframe` reports frames: a forged line adds no frame, and one whose
    /// time does not parse cannot fail the scan. The keyframe scan sees every
    /// frame of an all-keyframe clip; the range scan sees every frame at
    /// `amount=0` (the recap scan) and keeps those at least half black at
    /// `amount=50`.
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
        let pages = service
            .scan_keyframes(&clip, 0.0, 32, options)
            .await
            .expect("keyframe pages");
        // Four black frames, then four white ones.
        let frame = |percentage, time, frame| BlackFrame {
            percentage,
            time,
            frame,
        };
        let every: Vec<BlackFrame> = pages
            .iter()
            .zip(0..)
            .map(|(page, n)| frame(page.black_percentage, page.time, n))
            .collect();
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
        let all = service
            .detect_black_frames(&clip, 0.0, 2.0, 0, 32, options)
            .await
            .expect("black frames");
        assert_eq!(all, every);
        let black = service
            .detect_black_frames(&clip, 0.0, 2.0, 50, 32, options)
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

    /// `DecodeCutWindowAsync_ATitlePrintingAMetadataBlock_ReportsOnlyTheClipsFrames`:
    /// a title holding line feeds prints whole lines, here a block as
    /// `metadata=print` writes it for a busy, saturated frame. Only the
    /// decode's own `metadata` instance reports a frame, so the block adds
    /// none.
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_title_cannot_forge_cut_frames() {
        let dir = tempfile::tempdir().expect("dir");
        let block = [
            "frame:9 pts:500 pts_time:0.5",
            "lavfi.signalstats.YMIN=0",
            "lavfi.signalstats.YLOW=10",
            "lavfi.signalstats.YHIGH=240",
            "lavfi.signalstats.YMAX=255",
            "lavfi.signalstats.SATAVG=200",
            "lavfi.signalstats.YDIF=90",
        ]
        .map(|line| format!("[Parsed_metadata_3 @ 0] {line}"))
        .join("\n");
        let clip = black_then_white_clip(dir.path(), &block, &["-c:v", "ffv1"]).await;
        let frames = Ffmpeg::new("ffmpeg", "ffprobe")
            .decode_cut_window(
                &clip,
                (0.0, 2.0),
                ProcessOptions::new("Idle", 1, DEFAULT_SCAN_TIMEOUT_SECONDS),
            )
            .await
            .expect("cut window");
        // Every frame is flat and colourless: four black, then four white.
        assert_eq!(
            frames.iter().map(|f| f.time).collect::<Vec<_>>(),
            (0..8).map(|i| f64::from(i) / 4.0).collect::<Vec<_>>()
        );
        assert!(
            frames
                .iter()
                .all(|f| f.visual.saturation == 0.0 && f.visual.luma_min == f.visual.luma_max),
            "{frames:?}"
        );
    }

    /// `DetectKeyFramesAsync_ListsOnlyKeyframesOfVp9Sources` (`c5ed86d`):
    /// VP9 ignores `-skip_frame nokey`, so the keyframe scans must select
    /// packet keyframes. The default VP9 stream is smaller than the
    /// non-default FFV1 stream before it, so a probe that picks the largest
    /// stream reads FFV1; ffmpeg decodes the VP9 stream, so the probe must
    /// name VP9. Needs libvpx-vp9.
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_vp9_keyframe_scans_list_only_keyframes() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("vp9.mkv").to_string_lossy().into_owned();
        let made = output(
            "ffmpeg",
            &[
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x64:r=25:d=6",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=32x32:r=25:d=6",
                "-map",
                "0",
                "-map",
                "1",
                "-c:v:0",
                "ffv1",
                "-disposition:v:0",
                "0",
                "-c:v:1",
                "libvpx-vp9",
                "-g:v:1",
                "50",
                "-keyint_min:v:1",
                "50",
                "-deadline:v:1",
                "realtime",
                "-disposition:v:1",
                "default",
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
        let service = Ffmpeg::new("ffmpeg", "ffprobe");
        let options = ProcessOptions::new("Idle", 1, DEFAULT_SCAN_TIMEOUT_SECONDS);
        let keyframes = service
            .detect_keyframes(&path, 0.0, 6.0, options)
            .await
            .expect("keyframes");
        assert_eq!(keyframes, [0.0, 2.0, 4.0]);
        let pages = service
            .scan_keyframes(&path, 0.0, 32, options)
            .await
            .expect("pages");
        let times: Vec<f64> = pages.iter().map(|page| page.time).collect();
        assert_eq!(times, [0.0, 2.0, 4.0]);
    }

    /// `KeyframeScan_DecodesBrokenHevcWavefrontsAgainWithFrameThreads`
    /// (`be185e5`): slice threads decode an HEVC stream whose slice segments
    /// don't match their wavefront entry points as black, with exit 0. ffmpeg
    /// logs the bad slices, so the scan decodes again with frame threads and
    /// reads the picture. Upstream's fixture (`testdata/`).
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_broken_hevc_wavefronts_decode_again_with_frame_threads() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/intro_skipper/testdata/hevc-broken-wavefronts.mkv"
        );
        // Slice threads take the wavefront path only with more than one
        // thread.
        let options = ProcessOptions::new("Idle", 2, DEFAULT_SCAN_TIMEOUT_SECONDS);
        let pages = Ffmpeg::new("ffmpeg", "ffprobe")
            .scan_keyframes(path, 0.0, 32, options)
            .await
            .expect("pages");
        assert_ne!(pages, []);
        assert!(pages.iter().all(|p| p.black_percentage == 0), "{pages:?}");
    }

    /// `RecapBlackFrameScan_FallsBackToSoftwareWhenTheDeviceIsMissing`: a
    /// hardware decode whose device cannot be opened exits before the first
    /// frame, and the scan runs again in software and finds what a software
    /// scan finds. Linux only: no other platform takes the VAAPI method.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_hardware_run_without_its_device_falls_back_to_software() {
        let dir = tempfile::tempdir().expect("dir");
        let clip = black_then_white_clip(dir.path(), "x", &["-c:v", "libx264"]).await;
        let options = ProcessOptions::new("Idle", 1, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        let software = Ffmpeg::new("ffmpeg", "ffprobe")
            .detect_black_frames(&clip, 0.0, 2.0, 0, 32, options)
            .await
            .expect("software");
        let gates = Gates {
            encoding: Some(ferrofin_model::configuration::EncodingOptions {
                hardware_acceleration_type:
                    ferrofin_model::entities::HardwareAccelerationType::vaapi,
                vaapi_device: Some("/dev/dri/renderD199".to_owned()),
                hardware_decoding_codecs: vec!["h264".to_owned()],
                ..ferrofin_model::configuration::EncodingOptions::default()
            }),
            hwaccels: &["vaapi"],
            transcoding: false,
        };
        let hardware = Ffmpeg::new("ffmpeg", "ffprobe")
            .with_hardware_decode(Arc::new(gates))
            .detect_black_frames(&clip, 0.0, 2.0, 0, 32, options)
            .await
            .expect("hardware");
        assert_ne!(software, [] as [BlackFrame; 0]);
        let times = |frames: &[BlackFrame]| {
            frames
                .iter()
                .map(|f| (f.time, f.percentage))
                .collect::<Vec<_>>()
        };
        assert_eq!(times(&hardware), times(&software));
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
            timeout: Some(HANG_LIMIT),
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

    /// The server's answers for hardware decode, as given.
    struct Gates {
        encoding: Option<ferrofin_model::configuration::EncodingOptions>,
        hwaccels: &'static [&'static str],
        transcoding: bool,
    }

    #[async_trait]
    impl hardware::HardwareDecodeGates for Gates {
        async fn encoding_options(&self) -> Option<ferrofin_model::configuration::EncodingOptions> {
            self.encoding.clone()
        }
        fn supports_hwaccel(&self, hwaccel: &str) -> bool {
            self.hwaccels.contains(&hwaccel)
        }
        async fn transcodes_video(&self) -> bool {
            self.transcoding
        }
    }

    /// NVENC with H.264 and HEVC decoded on hardware, 10-bit HEVC too, and
    /// every gate open.
    fn nvenc() -> Gates {
        Gates {
            encoding: Some(ferrofin_model::configuration::EncodingOptions {
                hardware_acceleration_type:
                    ferrofin_model::entities::HardwareAccelerationType::nvenc,
                hardware_decoding_codecs: vec!["h264".to_owned(), "hevc".to_owned()],
                enable_decoding_color_depth10_hevc: true,
                ..ferrofin_model::configuration::EncodingOptions::default()
            }),
            hwaccels: &["cuda", "vaapi"],
            transcoding: false,
        }
    }

    /// A zero-frame run's log for a file whose video stream has `codec` at
    /// `pixel_format`.
    fn probe_log(codec: &str, pixel_format: &str) -> String {
        format!(
            "  Stream #0:0: Video: {codec}, {pixel_format}(tv, progressive), 64x64, 25 fps\n\
             Stream mapping:\n  Stream #0:0 -> #0:0 ({codec} (native) -> wrapped_avframe (native))\n"
        )
    }

    /// `blackdetect`'s line for an interval.
    fn interval_log(start: f64, end: f64) -> String {
        format!(
            "[blackdetect @ 0x1] black_start:{start} black_end:{end} black_duration:{}\n",
            end - start
        )
    }

    /// `FakeFfmpegScript`: an ffmpeg that logs each command line, prints
    /// `probe` for a zero-frame run, and for a scan `hardware` and exits
    /// `hardware_exit` when it holds `-hwaccel`, and prints `software`
    /// otherwise, all on standard error.
    struct FakeScript {
        dir: tempfile::TempDir,
        ffmpeg: Ffmpeg,
    }

    impl FakeScript {
        #[cfg(unix)]
        fn new(
            gates: Gates,
            probe: &str,
            (hardware, hardware_exit): (&str, i32),
            software: &str,
        ) -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = tempfile::tempdir().expect("dir");
            let file = |name: &str, text: &str| {
                let path = dir.path().join(name);
                std::fs::write(&path, text).expect("write");
                path.to_string_lossy().into_owned()
            };
            let (probe, hardware, software) = (
                file("probe", probe),
                file("hardware", hardware),
                file("software", software),
            );
            let log = dir.path().join("log").to_string_lossy().into_owned();
            let script = file(
                "ffmpeg",
                &format!(
                    "#!/bin/sh\necho \"$*\" >> '{log}'\ncase \"$*\" in\n\
                     *'-frames:v 0'*) cat '{probe}' >&2 ;;\n\
                     *-hwaccel*) cat '{hardware}' >&2; exit {hardware_exit} ;;\n\
                     *) cat '{software}' >&2 ;;\nesac\n"
                ),
            );
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
            let ffmpeg = Ffmpeg::new(script, "ffprobe").with_hardware_decode(Arc::new(gates));
            Self { dir, ffmpeg }
        }

        /// The command lines run, in order.
        fn runs(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        /// The scans run, without the probes.
        fn scans(&self) -> Vec<String> {
            self.runs()
                .into_iter()
                .filter(|run| !run.contains("-frames:v 0"))
                .collect()
        }

        /// The probes run, without the scans.
        fn probes(&self) -> Vec<String> {
            self.runs()
                .into_iter()
                .filter(|run| run.contains("-frames:v 0"))
                .collect()
        }

        /// Whether each scan run decoded on NVENC's hardware.
        fn on_hardware(&self) -> Vec<bool> {
            self.scans()
                .iter()
                .map(|run| run.contains("-hwaccel cuda -xerror "))
                .collect()
        }
    }

    /// The scans `Scans_DecodeOnHardwareOnlyWhereItApplies` names.
    async fn scan(ffmpeg: &Ffmpeg, which: &str, options: ProcessOptions) {
        let _ = run_scan(ffmpeg, which, options).await;
    }

    /// [`scan`], with its result.
    async fn run_scan(
        ffmpeg: &Ffmpeg,
        which: &str,
        options: ProcessOptions,
    ) -> Result<(), ProcessError> {
        match which {
            "intervals" => ffmpeg
                .detect_black_intervals("e.mkv", (5.0, 35.0), (32, 85), options)
                .await
                .map(drop),
            "black frames" => ffmpeg
                .detect_black_frames("e.mkv", 0.0, 30.0, 0, 32, options)
                .await
                .map(drop),
            "keyframe pages" => ffmpeg
                .scan_keyframes("e.mkv", 5.0, 32, options)
                .await
                .map(drop),
            "keyframe times" => ffmpeg
                .detect_keyframes("e.mkv", 5.0, 35.0, options)
                .await
                .map(drop),
            "silence" => ffmpeg
                .detect_silence("e.mkv", 5.0, 35.0, -50, options)
                .await
                .map(drop),
            _ => unreachable!("{which}"),
        }
    }

    /// `Scans_DecodeOnHardwareOnlyWhereItApplies`: the keyframe scan, the
    /// black interval probe and a black-frame scan that asks (the recap's)
    /// start on hardware, each after one probe; the keyframe time scan and the
    /// silence scan stay in software, and with the setting off every scan
    /// does. Only a keyframe scan probes in software, for its codec.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case("intervals", true, true)]
    #[case("black frames", true, true)]
    #[case("keyframe pages", true, true)]
    #[case("keyframe times", true, false)]
    #[case("silence", true, false)]
    #[case("intervals", false, false)]
    #[case("black frames", false, false)]
    #[case("keyframe pages", false, false)]
    #[tokio::test]
    async fn scans_decode_on_hardware_only_where_it_applies(
        #[case] which: &str,
        #[case] enabled: bool,
        #[case] hardware: bool,
    ) {
        let fake = FakeScript::new(nvenc(), &probe_log("h264", "yuv420p"), ("", 0), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(enabled);
        scan(&fake.ffmpeg, which, options).await;
        let scans = fake.scans();
        assert_eq!(scans.len(), 1, "{scans:?}");
        assert_eq!(
            scans[0].contains("-hwaccel cuda -xerror "),
            hardware,
            "{scans:?}"
        );
        // The keyframe scans probe in software too: the codec decides their
        // input and filters, and the page scan's Dolby Vision rerun.
        let probes = fake.runs().len() - scans.len();
        let keyframes = which.starts_with("keyframe");
        assert_eq!(
            probes,
            usize::from(hardware || keyframes),
            "{:?}",
            fake.runs()
        );
    }

    /// `Scans_FollowJellyfinsHardwareGates` and B20: with the setting on and
    /// VAAPI configured, the interval probe's arguments carry the hwaccel
    /// options on the configured device. A closed gate (the hwaccel missing
    /// from the server's ffmpeg, a session transcoding video, the encoding
    /// options unreadable, a stream not decoded on hardware) keeps it in
    /// software, and the first three decide before the file is probed.
    #[cfg(target_os = "linux")]
    #[rstest::rstest]
    #[case::open("open", true, 1)]
    #[case::unsupported("unsupported", false, 0)]
    #[case::video_transcode("video transcode", false, 0)]
    #[case::no_options("no options", false, 0)]
    #[case::not_ticked("not ticked", false, 1)]
    #[tokio::test]
    async fn vaapi_scans_follow_the_servers_gates(
        #[case] situation: &str,
        #[case] hardware: bool,
        #[case] probes: usize,
    ) {
        let encoding = ferrofin_model::configuration::EncodingOptions {
            hardware_acceleration_type: ferrofin_model::entities::HardwareAccelerationType::vaapi,
            vaapi_device: Some("/dev/dri/renderD128".to_owned()),
            hardware_decoding_codecs: if situation == "not ticked" {
                vec!["hevc".to_owned()]
            } else {
                vec!["h264".to_owned()]
            },
            ..ferrofin_model::configuration::EncodingOptions::default()
        };
        let gates = Gates {
            encoding: (situation != "no options").then_some(encoding),
            hwaccels: if situation == "unsupported" {
                &["cuda"]
            } else {
                &["vaapi"]
            },
            transcoding: situation == "video transcode",
        };
        let fake = FakeScript::new(gates, &probe_log("h264", "yuv420p"), ("", 0), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        scan(&fake.ffmpeg, "intervals", options).await;
        let scans = fake.scans();
        assert_eq!(scans.len(), 1, "{scans:?}");
        assert_eq!(
            scans[0].starts_with(
                "-hide_banner -threads 0 -loglevel info -hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -xerror -ss 5 "
            ),
            hardware,
            "{scans:?}"
        );
        assert!(hardware || !scans[0].contains("-hwaccel"), "{scans:?}");
        assert_eq!(fake.runs().len() - scans.len(), probes, "{:?}", fake.runs());
    }

    /// VideoToolbox configured on macOS, the interval probe decodes with
    /// `-hwaccel videotoolbox`, while the server's ffmpeg lists that hwaccel
    /// (`HardwareGate_AsksForTheHwaccelTheMethodUses`); without it the probe
    /// stays in software, decided before the file is probed.
    #[cfg(target_os = "macos")]
    #[rstest::rstest]
    #[case::supported(&["videotoolbox"], true, 1)]
    #[case::unsupported(&["cuda", "vaapi", "d3d11va", "qsv", "amf"], false, 0)]
    #[tokio::test]
    async fn videotoolbox_scans_follow_the_servers_hwaccel(
        #[case] hwaccels: &'static [&'static str],
        #[case] hardware: bool,
        #[case] probes: usize,
    ) {
        let gates = Gates {
            encoding: Some(ferrofin_model::configuration::EncodingOptions {
                hardware_acceleration_type:
                    ferrofin_model::entities::HardwareAccelerationType::videotoolbox,
                hardware_decoding_codecs: vec!["h264".to_owned()],
                ..ferrofin_model::configuration::EncodingOptions::default()
            }),
            hwaccels,
            transcoding: false,
        };
        let fake = FakeScript::new(gates, &probe_log("h264", "yuv420p"), ("", 0), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        scan(&fake.ffmpeg, "intervals", options).await;
        let scans = fake.scans();
        assert_eq!(scans.len(), 1, "{scans:?}");
        assert_eq!(
            scans[0].starts_with(
                "-hide_banner -threads 0 -loglevel info -hwaccel videotoolbox -xerror -ss 5 "
            ),
            hardware,
            "{scans:?}"
        );
        assert!(hardware || !scans[0].contains("-hwaccel"), "{scans:?}");
        assert_eq!(fake.runs().len() - scans.len(), probes, "{:?}", fake.runs());
    }

    /// Every scan `Scans_DecodeOnHardwareOnlyWhereItApplies` names that reads
    /// the video stream, of `path`: two interval probes, a recap black-frame
    /// scan, the keyframe page scan and the keyframe time scan.
    async fn scan_all(ffmpeg: &Ffmpeg, path: &str, options: ProcessOptions) {
        for _ in 0..2 {
            let _ = ffmpeg
                .detect_black_intervals(path, (5.0, 35.0), (32, 85), options)
                .await;
        }
        let _ = ffmpeg
            .detect_black_frames(path, 0.0, 30.0, 0, 32, options)
            .await;
        let _ = ffmpeg.scan_keyframes(path, 5.0, 32, options).await;
        let _ = ffmpeg.detect_keyframes(path, 5.0, 35.0, options).await;
    }

    /// `EpisodeProbeMemo_ProbesOncePerEpisodeAndInputs` (`GetVideoStreamAsync`):
    /// in one pass, every scan of a file reads one probe of its video stream,
    /// the hardware scans and the keyframe scans alike, and another file gets
    /// one probe of its own. The scans still decode where they did.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pass_probes_each_file_once() {
        let fake = FakeScript::new(nvenc(), &probe_log("h264", "yuv420p"), ("", 0), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        probing_once(async {
            scan_all(&fake.ffmpeg, "e.mkv", options).await;
            scan_all(&fake.ffmpeg, "f.mkv", options).await;
        })
        .await;
        let probes = fake.probes();
        assert_eq!(probes.len(), 2, "{probes:?}");
        assert!(probes[0].contains(" -i e.mkv "), "{probes:?}");
        assert!(probes[1].contains(" -i f.mkv "), "{probes:?}");
        let file = [true, true, true, true, false];
        assert_eq!(fake.on_hardware(), [file, file].concat());
    }

    /// The memo lasts one pass: the next pass probes the file again, so a
    /// file replaced between passes (here an H.264 file by a VP9 one, which
    /// NVENC's options leave in software) is never scanned under the old
    /// probe.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_next_pass_probes_again() {
        let fake = FakeScript::new(nvenc(), &probe_log("h264", "yuv420p"), ("", 0), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        probing_once(scan(&fake.ffmpeg, "intervals", options)).await;
        std::fs::write(fake.dir.path().join("probe"), probe_log("vp9", "yuv420p")).expect("write");
        probing_once(async {
            scan(&fake.ffmpeg, "intervals", options).await;
            scan(&fake.ffmpeg, "intervals", options).await;
        })
        .await;
        assert_eq!(fake.probes().len(), 2, "{:?}", fake.runs());
        assert_eq!(fake.on_hardware(), [true, false, false]);
    }

    /// With hardware decoding off, a pass's black scans never probe, and its
    /// keyframe scans, which read the codec in software too, share one probe.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_hardware_decoding_only_the_keyframe_scans_probe() {
        let fake = FakeScript::new(nvenc(), &probe_log("h264", "yuv420p"), ("", 0), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS);
        probing_once(async {
            for which in ["intervals", "black frames", "intervals", "black frames"] {
                scan(&fake.ffmpeg, which, options).await;
            }
            assert!(fake.probes().is_empty(), "{:?}", fake.runs());
            scan(&fake.ffmpeg, "keyframe pages", options).await;
            scan(&fake.ffmpeg, "keyframe times", options).await;
        })
        .await;
        assert_eq!(fake.probes().len(), 1, "{:?}", fake.runs());
        assert_eq!(fake.on_hardware(), [false; 6]);
    }

    /// `EpisodeProbeMemo_KeepsNothingFromAFailedProbe`: a probe that finds no
    /// video stream keeps nothing, so the pass's next scan probes again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_probe_without_a_stream_keeps_nothing() {
        let fake = FakeScript::new(nvenc(), "", ("", 0), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        probing_once(async {
            scan(&fake.ffmpeg, "intervals", options).await;
            scan(&fake.ffmpeg, "intervals", options).await;
        })
        .await;
        assert_eq!(fake.probes().len(), 2, "{:?}", fake.runs());
        assert_eq!(fake.on_hardware(), [false, false]);
    }

    /// `RecapBlackFrameScan_DecodesInSoftwareAfterAFailedHardwareRun` and
    /// `KeyframeScan_UsesAndCachesASuccessfulHardwareRun`: a hardware run that
    /// exits nonzero is thrown away with what it found, and the scan decodes
    /// once more in software, whose result stands; one that exits 0 is the
    /// scan.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case::fails(1, 10.0)]
    #[case::succeeds(0, 20.0)]
    #[tokio::test]
    async fn a_failed_hardware_run_decodes_again_in_software(
        #[case] hardware_exit: i32,
        #[case] found: f64,
    ) {
        let fake = FakeScript::new(
            nvenc(),
            &probe_log("hevc", "yuv420p"),
            (&interval_log(15.0, 16.0), hardware_exit),
            &interval_log(5.0, 6.0),
        );
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        let intervals = fake
            .ffmpeg
            .detect_black_intervals("e.mkv", (5.0, 35.0), (32, 85), options)
            .await
            .expect("intervals");
        assert_eq!(
            intervals,
            [BlackInterval {
                start: found,
                end: found + 1.0
            }]
        );
        let scans = fake.scans();
        let hardware: Vec<bool> = scans
            .iter()
            .map(|run| run.contains("-hwaccel cuda -xerror "))
            .collect();
        let expected: &[bool] = if hardware_exit == 0 {
            &[true]
        } else {
            &[true, false]
        };
        assert_eq!(hardware, expected, "{scans:?}");
    }

    /// `DecodeAsync`: a hardware run that hangs is killed at the scan's limit
    /// and the scan decodes again in software, with a full limit of its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hardware_run_past_its_limit_decodes_again_in_software() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("dir");
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).expect("write");
            path.to_string_lossy().into_owned()
        };
        let probe = file("probe", &probe_log("h264", "yuv420p"));
        let software = file("software", &interval_log(5.0, 6.0));
        let log = dir.path().join("log").to_string_lossy().into_owned();
        let script = file(
            "ffmpeg",
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{log}'\ncase \"$*\" in\n\
                 *'-frames:v 0'*) cat '{probe}' >&2 ;;\n\
                 *-hwaccel*) exec sleep 30 ;;\n\
                 *) cat '{software}' >&2 ;;\nesac\n"
            ),
        );
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        warm_up(std::path::Path::new(&script), std::path::Path::new(&log));
        let ffmpeg = Ffmpeg::new(script, "ffprobe").with_hardware_decode(Arc::new(nvenc()));
        let options = ProcessOptions {
            timeout: Some(HANG_LIMIT),
            ..ProcessOptions::default().with_hardware_decoding(true)
        };
        let intervals = ffmpeg
            .detect_black_intervals("e.mkv", (5.0, 35.0), (32, 85), options)
            .await
            .expect("intervals");
        // The software run's interval, offset by the probe's start.
        assert_eq!(
            intervals,
            [BlackInterval {
                start: 10.0,
                end: 11.0
            }]
        );
        let runs = std::fs::read_to_string(&log).expect("log");
        let scans: Vec<bool> = runs
            .lines()
            .filter(|run| !run.contains("-frames:v 0"))
            .map(|run| run.contains("-hwaccel"))
            .collect();
        assert_eq!(scans, [true, false], "{runs}");
    }

    /// `Scans_RunInSoftwareWhenTheHardwareGatesCodecProbeFails`: a probe that
    /// reads no stream leaves the scan in software, after that one probe.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_probe_leaves_the_scan_in_software() {
        let fake = FakeScript::new(
            nvenc(),
            "Output file does not contain any stream\n",
            ("", 0),
            "",
        );
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        scan(&fake.ffmpeg, "black frames", options).await;
        let runs = fake.runs();
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert!(
            runs[0].contains("-loglevel info -i e.mkv -an -dn -sn -frames:v 0 -f null -"),
            "{runs:?}"
        );
        assert!(!runs[1].contains("-hwaccel"), "{runs:?}");
    }

    /// A page's log as `showinfo` writes it for one 4x2 frame at `pts`
    /// milliseconds, `TOKEN` standing for the scan's instance token
    /// (`PageLog`).
    fn page_log(pts: i64) -> String {
        format!(
            "[showinfo@TOKEN @ 0x1] config in time_base: 1/1000, frame_rate: 25/1\n\
             [showinfo@TOKEN @ 0x1] n:   0 pts:{pts:>7} pts_time:0 duration: 40 fmt:yuv420p cl:left sar:1/1 s:4x2 i:P iskey:1 type:I \n"
        )
    }

    /// One 4x2 `yuv420p` frame.
    const FRAME: [u8; 12] = [16; 12];

    /// `FakeFfmpegScript` for the page pipe: the codec probe prints `probe`;
    /// a run with `-bsf:v` prints `filtered` (log and frames) and exits 0,
    /// or 8 without frames; any other run prints `log` and `FRAME`, then
    /// exits 3. Returns the service and the command lines run.
    #[cfg(unix)]
    fn page_script(
        dir: &std::path::Path,
        probe: &str,
        log: &str,
        filtered: Option<(&str, bool)>,
    ) -> (Ffmpeg, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).expect("write");
            path.to_string_lossy().into_owned()
        };
        let probe = file("probe", probe.as_bytes());
        let log_file = file("log", log.as_bytes());
        let frames = file("frames", &FRAME);
        let (filtered_log, filtered_frames, filtered_exit) = match filtered {
            Some((log, with_frames)) => (
                file("filtered-log", log.as_bytes()),
                file(
                    "filtered-frames",
                    if with_frames { &FRAME[..] } else { &[] },
                ),
                if with_frames { 0 } else { 8 },
            ),
            None => (log_file.clone(), frames.clone(), 3),
        };
        let runs = dir.join("runs");
        let script = file(
            "ffmpeg",
            format!(
                "#!/bin/sh\necho \"$*\" >> '{runs}'\n\
                 token=$(printf '%s' \"$*\" | sed -n 's/.*showinfo@\\([A-Za-z0-9]*\\).*/\\1/p')\n\
                 case \"$*\" in *'-frames:v 0'*) cat '{probe}' >&2; exit 0 ;; esac\n\
                 case \"$*\" in *-bsf:v*) sed \"s/TOKEN/$token/g\" '{filtered_log}' >&2; cat '{filtered_frames}'; exit {filtered_exit} ;; esac\n\
                 sed \"s/TOKEN/$token/g\" '{log_file}' >&2\ncat '{frames}'\nexit 3\n",
                runs = runs.display()
            )
            .as_bytes(),
        );
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        (Ffmpeg::new(script, "ffprobe"), runs)
    }

    /// The pipe runs a fake ffmpeg logged.
    fn pipe_runs(runs: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(runs)
            .unwrap_or_default()
            .lines()
            .filter(|run| run.contains("rawvideo"))
            .map(str::to_owned)
            .collect()
    }

    /// `KeyframeScan_RunsHevcAgainWithoutDolbyVisionMetadataWhenAHeaderIsLost`
    /// (PR 1210): ffmpeg leaves `showinfo`'s context off a header that follows
    /// the HEVC decoder's unfinished line about Dolby Vision metadata, so its
    /// frame arrives unannounced. The scan runs again with that metadata taken
    /// out; other codecs never carry it, so their scan fails at once.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case("hevc", 2)]
    #[case("h264", 1)]
    #[tokio::test]
    async fn an_hevc_scan_that_loses_a_header_runs_again_without_dolby_vision_metadata(
        #[case] codec: &str,
        #[case] expected_runs: usize,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        let lost = page_log(0).replace(
            "[showinfo@TOKEN @ 0x1] n:",
            "[hevc @ 0x1] Unexpected RPU formatn:",
        );
        let (ffmpeg, runs) = page_script(
            dir.path(),
            &probe_log(codec, "yuv420p10le"),
            &lost,
            Some(("", false)),
        );
        let scan = ffmpeg
            .scan_keyframes("episode.mkv", 5.0, 28, ProcessOptions::default())
            .await;
        assert!(scan.is_err(), "{scan:?}");
        let runs = pipe_runs(&runs);
        assert_eq!(runs.len(), expected_runs, "{runs:?}");
        assert!(!runs[0].contains("-bsf:v"));
        assert!(
            runs[1..]
                .iter()
                .all(|run| run.contains("-bsf:v filter_units=remove_types=62"))
        );
    }

    /// `KeyframeScan_CachesThePagesOfTheRunWithoutDolbyVisionMetadata`: the
    /// pages of the run without Dolby Vision metadata are the scan's result.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_run_without_dolby_vision_metadata_gives_the_pages() {
        let dir = tempfile::tempdir().expect("dir");
        let lost = page_log(1000).replace(
            "[showinfo@TOKEN @ 0x1] n:",
            "[hevc @ 0x1] Unexpected RPU formatn:",
        );
        let (ffmpeg, runs) = page_script(
            dir.path(),
            &probe_log("hevc", "yuv420p10le"),
            &lost,
            Some((&page_log(2000), true)),
        );
        let pages = ffmpeg
            .scan_keyframes("episode.mkv", 5.0, 28, ProcessOptions::default())
            .await
            .expect("pages");
        assert_eq!(pages.iter().map(|p| p.time).collect::<Vec<_>>(), [2.0]);
        assert_eq!(pipe_runs(&runs).len(), 2);
    }

    /// The keyframe scan probes its video stream first, and a probe that
    /// fails (here one killed at the scan's limit) fails the scan before any
    /// page run, as upstream's `ReadRawPagesAsync` does, so nothing scanned
    /// under an unknown codec is cached.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_probe_fails_the_keyframe_scan() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("dir");
        let runs = dir.path().join("runs");
        let script = dir.path().join("ffmpeg");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in *'-frames:v 0'*) exec sleep 30 ;; esac\nexit 0\n",
                runs.display()
            ),
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        warm_up(&script, &runs);
        let options = ProcessOptions {
            // Short: the test passes whatever the fake wrote before it was killed.
            timeout: Some(Duration::from_millis(500)),
            ..ProcessOptions::default()
        };
        let err = Ffmpeg::new(script.to_string_lossy(), "ffprobe")
            .scan_keyframes("episode.mkv", 5.0, 28, options)
            .await
            .expect_err("a failed probe");
        assert!(matches!(err, ProcessError::TimedOut(_)), "{err:?}");
        assert_eq!(pipe_runs(&runs), Vec::<String>::new());
    }

    /// A software run that exits nonzero keeps the pages it read: no
    /// protocol error, no rerun.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_software_runs_pages_stand_whatever_its_exit() {
        let dir = tempfile::tempdir().expect("dir");
        let (ffmpeg, runs) = page_script(
            dir.path(),
            &probe_log("hevc", "yuv420p"),
            &page_log(1000),
            None,
        );
        let pages = ffmpeg
            .scan_keyframes("episode.mkv", 5.0, 28, ProcessOptions::default())
            .await
            .expect("pages");
        assert_eq!(pages.iter().map(|p| p.time).collect::<Vec<_>>(), [1.0]);
        assert_eq!(pipe_runs(&runs).len(), 1);
    }

    /// Runs the fake ffmpeg `script` once with no arguments, outside any time
    /// limit, then deletes the `log` its run wrote. macOS checks an executable
    /// file the first time it runs, which took 110 to 460 ms for a new script
    /// on an M2 Pro, and more with the suite running beside it: a short limit
    /// could run out before the script had logged its arguments. Later runs of
    /// the same file take a few milliseconds, so the timed runs time the
    /// script alone.
    #[cfg(unix)]
    fn warm_up(script: &std::path::Path, log: &std::path::Path) {
        let status = std::process::Command::new(script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run the script");
        assert!(status.success(), "{status}");
        std::fs::remove_file(log).expect("delete the warm-up's log");
    }

    /// An ffmpeg in `dir` that logs each command line to `dir/log`, then runs
    /// the `case "$*" in` arms `arms`, under [`nvenc`]'s gates. It has run
    /// once ([`warm_up`]) and logged nothing.
    #[cfg(unix)]
    fn ffmpeg_script(dir: &std::path::Path, arms: &str) -> Ffmpeg {
        use std::os::unix::fs::PermissionsExt as _;
        let script = dir.join("ffmpeg");
        let log = dir.join("log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in\n{arms}\nesac\n",
                log.display()
            ),
        )
        .expect("write");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        warm_up(&script, &log);
        Ffmpeg::new(script.to_string_lossy(), "ffprobe").with_hardware_decode(Arc::new(nvenc()))
    }

    /// `KeyframeScan_UsesSliceThreadsOnlyForHevc` and the VP9 select
    /// (`c5ed86d`, `be185e5`): each keyframe scan reads the codec of the
    /// stream ffmpeg maps, decodes HEVC with slice threads and puts a
    /// keyframe select in front of VP9's filters; other codecs, and a file
    /// whose probe maps no video stream, keep ffmpeg's defaults. A scan that
    /// logs no slice error runs once.
    #[cfg(unix)]
    #[rstest::rstest]
    #[tokio::test]
    async fn keyframe_scans_follow_the_mapped_codec(
        #[values("keyframe times", "keyframe pages")] which: &str,
        #[values("h264", "hevc", "vp9", "none")] codec: &str,
    ) {
        let probe = if codec == "none" {
            "Output file does not contain any stream\n".to_owned()
        } else {
            probe_log(codec, "yuv420p")
        };
        let fake = FakeScript::new(nvenc(), &probe, ("", 0), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS);
        scan(&fake.ffmpeg, which, options).await;
        let runs = fake.runs();
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert!(runs[0].contains("-frames:v 0"), "{runs:?}");
        let scan = &runs[1];
        assert_eq!(
            scan.contains("-skip_frame nokey -thread_type slice -ss 5 -i e.mkv "),
            codec == "hevc",
            "{scan}"
        );
        assert!(
            codec == "hevc" || scan.contains("-skip_frame nokey -ss 5 -i e.mkv "),
            "{scan}"
        );
        // The select's `\,` is left out: some shells' `echo` reads it.
        assert_eq!(scan.contains("-vf select=eq(key"), codec == "vp9", "{scan}");
    }

    /// `KeyframeFilters`: VP9's select goes in front of everything, the
    /// hardware conversion included; `WithoutSliceThreads` takes the slice
    /// threads out wherever they are.
    #[test]
    fn keyframe_filters_and_slice_threads() {
        let ten_bit = hardware::HardwareInput {
            args: Vec::new(),
            ten_bit: true,
        };
        assert_eq!(
            keyframe_filters(Some("vp9"), Some(&ten_bit), "format=yuv420p,entropy"),
            "select=eq(key\\,1),format=yuv420p10le,format=yuv420p,entropy"
        );
        assert_eq!(keyframe_filters(Some("hevc"), None, "showinfo"), "showinfo");
        assert_eq!(keyframe_filters(None, None, "showinfo"), "showinfo");
        let args = owned(&keyframe_input(Some("hevc"), "5", "e.mkv"));
        assert_eq!(
            without_slice_threads(&args),
            Some(owned(&["-skip_frame", "nokey", "-ss", "5", "-i", "e.mkv"]))
        );
        assert_eq!(
            without_slice_threads(&owned(&keyframe_input(Some("h264"), "5", "e.mkv"))),
            None
        );
    }

    /// `KeyframeScan_StillFailsWhenTheCodecProbeFailsUnderHardwareDecode`
    /// (`b9347eb`): a keyframe scan whose codec probe times out fails with
    /// it, hardware decode on or off, and decodes nothing. Other scans run
    /// in software after such a probe.
    #[cfg(unix)]
    #[rstest::rstest]
    #[tokio::test]
    async fn a_keyframe_scan_fails_with_its_codec_probe(
        #[values("keyframe times", "keyframe pages")] which: &str,
        #[values(true, false)] hardware: bool,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        let ffmpeg = ffmpeg_script(dir.path(), "*'-frames:v 0'*) exec sleep 30 ;;");
        let options = ProcessOptions {
            timeout: Some(HANG_LIMIT),
            ..ProcessOptions::default().with_hardware_decoding(hardware)
        };
        let err = run_scan(&ffmpeg, which, options)
            .await
            .expect_err("the probe timed out");
        assert!(matches!(err, ProcessError::TimedOut(_)), "{err:?}");
        let runs = std::fs::read_to_string(dir.path().join("log")).expect("log");
        assert_eq!(runs.lines().count(), 1, "{runs}");
    }

    /// `KeyframeScan_DecodesBrokenHevcWavefrontsAgainWithFrameThreads`
    /// (`be185e5`): a slice-threaded HEVC scan that logs a slice structure
    /// error decodes again with frame threads, in software, after a
    /// hardware run too.
    #[cfg(unix)]
    #[rstest::rstest]
    #[tokio::test]
    async fn a_slice_error_decodes_again_with_frame_threads(
        #[values("keyframe times", "keyframe pages")] which: &str,
        #[values(
            "entry_point_offset table is corrupted",
            "WPP ctb addresses are wrong",
            "Previous slice segment missing"
        )]
        error: &str,
        #[values(true, false)] hardware: bool,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("probe"), probe_log("hevc", "yuv420p")).expect("probe");
        let ffmpeg = ffmpeg_script(
            dir.path(),
            &format!(
                "*'-frames:v 0'*) cat '{}' >&2 ;;\n\
                 *-thread_type*) echo '[hevc @ 0x1] {error}' >&2 ;;",
                dir.path().join("probe").display()
            ),
        );
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(hardware);
        run_scan(&ffmpeg, which, options).await.expect("scan");
        let runs = std::fs::read_to_string(dir.path().join("log")).expect("log");
        let scans: Vec<(bool, bool)> = runs
            .lines()
            .skip(1)
            .map(|run| (run.contains("-hwaccel"), run.contains("-thread_type slice")))
            .collect();
        let hardware_run = which != "keyframe times" && hardware;
        let expected: &[(bool, bool)] = if hardware_run {
            &[(true, true), (false, false)]
        } else {
            &[(false, true), (false, false)]
        };
        assert_eq!(scans, expected, "{runs}");
    }

    /// A slice structure error in a scan without slice threads (here H.264)
    /// changes nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_slice_error_without_slice_threads_decodes_once() {
        let fake = FakeScript::new(
            nvenc(),
            &probe_log("h264", "yuv420p"),
            ("", 0),
            "[hevc @ 0x1] entry_point_offset table is corrupted\n",
        );
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS);
        scan(&fake.ffmpeg, "keyframe pages", options).await;
        assert_eq!(fake.scans().len(), 1, "{:?}", fake.runs());
    }

    /// `KeyframeScan_ConvertsA10BitHardwareFrameThrough10BitFirst`: the
    /// device returns a 10-bit 4:2:0 frame as `p010`, so a hardware run of the
    /// keyframe scan on such a source converts through `yuv420p10le` first.
    /// Other sources, and every software run, keep their filters.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case(
        "keyframe pages",
        "yuv420p10le",
        "-vf format=yuv420p10le,format=yuv420p,showinfo@",
        "-vf format=yuv420p,showinfo@"
    )]
    #[case(
        "keyframe pages",
        "yuv420p",
        "-vf format=yuv420p,showinfo@",
        "-vf format=yuv420p,showinfo@"
    )]
    #[tokio::test]
    async fn a_10_bit_hardware_keyframe_scan_converts_through_10_bit_first(
        #[case] which: &str,
        #[case] pixel_format: &str,
        #[case] hardware_filters: &str,
        #[case] software_filters: &str,
    ) {
        // The hardware run fails, so the software run follows it.
        let fake = FakeScript::new(nvenc(), &probe_log("hevc", pixel_format), ("", 1), "");
        let options = ProcessOptions::new("Idle", 0, DEFAULT_SCAN_TIMEOUT_SECONDS)
            .with_hardware_decoding(true);
        scan(&fake.ffmpeg, which, options).await;
        let scans = fake.scans();
        assert_eq!(scans.len(), 2, "{scans:?}");
        assert!(
            scans[0].contains("-hwaccel cuda -xerror ") && scans[0].contains(hardware_filters),
            "{scans:?}"
        );
        assert!(
            !scans[1].contains("-hwaccel") && scans[1].contains(software_filters),
            "{scans:?}"
        );
    }
}
