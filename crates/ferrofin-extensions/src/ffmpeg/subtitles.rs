//! The text subtitles of a media file and its sidecars, read for subtitle
//! recap and preview detection — port of the plugin's
//! `FFmpegService.ExtractSubtitleCuesAsync`, `FFmpegOutputParser.ParseWebVtt`
//! and `ParseSubtitleStreamListing`, and `SubtitleLanguageSelection`
//! (intro-skipper `12.0` at `e29a760`: `e5f447b` PR 1072, `67c224a` PR 1076,
//! `a83b385` PR 1078).
//!
//! ffprobe lists the file's subtitle streams; those ffmpeg decodes to text, in
//! a selected language, are decoded to WebVTT in one ffmpeg run together with
//! the sidecars, one capped file per stream, and only around the window the
//! mode needs. A scan that could not read everything says so
//! ([`SubtitleScan::complete`]), so the episode is retried instead of being
//! taken for one without a match.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{ProcessOptions, output, process_args};

/// `SubtitleEpisodeMaximumBytes`: the WebVTT an episode's streams and
/// sidecars may decode to, shared out equally between them.
const EPISODE_MAXIMUM_BYTES: u64 = 16 * 1024 * 1024;
/// `SubtitleProbeMaximumBytes`: ffprobe's stream listing past this is
/// unusable.
const PROBE_MAXIMUM_BYTES: usize = 1024 * 1024;
/// `SubtitleLogMaximumBytes`: an extraction run that logs more is unusable.
const LOG_MAXIMUM_BYTES: usize = 1024 * 1024;
/// The stream probe's timeout (`timeout: 10 * 1000`).
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// `SubtitleSeekMargin`: seconds the embedded run seeks before a window.
const SEEK_MARGIN: f64 = 10.0;
/// `SubtitleStopMargin`: seconds the embedded run reads past a window.
const STOP_MARGIN: f64 = 5.0;
/// `SubtitleHeadListMargin`: seconds a head list reads past the window. Its
/// outpoint stops the file at the first packet of any stream past it, and a
/// muxer holds a sparse stream back by up to 10 s.
const HEAD_LIST_MARGIN: f64 = 15.0;

/// `_textSubtitleCodecs`: the subtitle codecs jellyfin-ffmpeg 7.1.3 and 8.1.2
/// both decode to text, which `-c:s webvtt` can re-encode. The image codecs
/// (which would need OCR) and those neither build decodes are left out.
const TEXT_CODECS: [&str; 18] = [
    "ass",
    "eia_608",
    "jacosub",
    "microdvd",
    "mov_text",
    "mpl2",
    "pjs",
    "realtext",
    "sami",
    "srt",
    "ssa",
    "stl",
    "subrip",
    "subviewer",
    "subviewer1",
    "text",
    "vplayer",
    "webvtt",
];

/// A timed text cue (`SubtitleCue`), markup still in its text.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCue {
    /// Its start, seconds.
    pub start: f64,
    /// Its end, seconds.
    pub end: f64,
    /// Its text, lines joined by a space.
    pub text: String,
}

/// What an episode's subtitles held (`SubtitleScan`): its cues in start
/// order, and whether every source could be read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubtitleScan {
    /// The cues read, in start order.
    pub cues: Vec<SubtitleCue>,
    /// Every stream and sidecar was read whole.
    pub complete: bool,
}

/// `SubtitleStreamListing`: the subtitle streams to read from a media file,
/// by stream index, and its start time when it is Matroska.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubtitleStreamListing {
    /// The selected text subtitle streams, in listing order.
    pub streams: Vec<u32>,
    /// The file's start time, seconds, when it is Matroska.
    pub matroska_start_time: Option<f64>,
}

/// `SubtitleLanguageSelection`: the subtitle languages subtitle detection
/// reads (`SubtitleLanguages`). The ISO 639-1, 639-2/B and 639-2/T codes of a
/// language name the same language, whichever form the setting or the file
/// uses, and Norwegian Bokmål and Nynorsk count as Norwegian. An empty
/// selection reads every language.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Languages {
    languages: BTreeSet<String>,
    normalized: String,
}

/// `_aliases`: the 639-2/B codes that differ from the 639-2/T code .NET
/// reports, and Bokmål and Nynorsk, which files usually tag Norwegian.
const ALIASES: [(&str, &str); 24] = [
    ("alb", "sqi"),
    ("arm", "hye"),
    ("baq", "eus"),
    ("bur", "mya"),
    ("chi", "zho"),
    ("cze", "ces"),
    ("dut", "nld"),
    ("fre", "fra"),
    ("geo", "kat"),
    ("ger", "deu"),
    ("gre", "ell"),
    ("ice", "isl"),
    ("mac", "mkd"),
    ("mao", "mri"),
    ("may", "msa"),
    ("per", "fas"),
    ("rum", "ron"),
    ("slo", "slk"),
    ("tib", "bod"),
    ("wel", "cym"),
    ("nb", "nor"),
    ("nob", "nor"),
    ("nn", "nor"),
    ("nno", "nor"),
];

/// .NET's neutral cultures: two-letter code, three-letter code, English and
/// native name.
static CULTURES: LazyLock<Vec<[&'static str; 4]>> = LazyLock::new(|| {
    include_str!("neutral_cultures.tsv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .filter_map(|line| {
            let mut fields = line.split('\t');
            Some([
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            ])
        })
        .collect()
});

/// `_terminologyCodes`: the aliases, then every language code .NET knows and
/// its 639-2/T code, each to the 639-2/T code; keys lower-cased (.NET's
/// `OrdinalIgnoreCase`), the first entry for a code winning.
static TERMINOLOGY: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    let pairs = ALIASES.iter().map(|(k, v)| (*k, *v)).chain(
        CULTURES
            .iter()
            .flat_map(|[two, three, ..]| [(*two, *three), (*three, *three)]),
    );
    for (code, terminology) in pairs {
        map.entry(code.to_lowercase())
            .or_insert_with(|| terminology.to_owned());
    }
    map
});

/// `_sidecarLanguageNames`: each language's English and native name to the
/// code it compares as.
static NAMES: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for [_, three, english, native] in CULTURES.iter() {
        let Some(code) = TERMINOLOGY.get(*three) else {
            continue;
        };
        for name in [english, native] {
            map.entry(name.to_lowercase())
                .or_insert_with(|| code.clone());
        }
    }
    map
});

/// `KnownLanguage`: the 639-2/T code of a code's language part (`pt` in
/// `pt-BR`), or `None` when .NET does not know the language.
fn known_language(code: &str) -> Option<&'static str> {
    let language = code.split(['-', '_']).next().unwrap_or_default();
    TERMINOLOGY
        .get(&language.to_lowercase())
        .map(String::as_str)
}

/// `Canonical`: the 639-2/T code of a code's language part; a language .NET
/// does not know keeps its code, lower-cased.
fn canonical(code: &str) -> String {
    known_language(code).map_or_else(
        || {
            code.split(['-', '_'])
                .next()
                .unwrap_or_default()
                .to_lowercase()
        },
        str::to_owned,
    )
}

impl Languages {
    /// `Parse`: the comma-separated codes of the setting; a code may carry a
    /// region (`pt-BR`), of which only the language part counts.
    #[must_use]
    pub fn parse(setting: &str) -> Self {
        let languages: BTreeSet<String> = setting
            .split(',')
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .map(canonical)
            .collect();
        let normalized = languages
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(",");
        Self {
            languages,
            normalized,
        }
    }

    /// `Normalized`: the selected languages as sorted, comma-separated
    /// 639-2/T codes; empty when every language is read.
    #[must_use]
    pub fn normalized(&self) -> &str {
        &self.normalized
    }

    /// `Includes`: an embedded stream with this language tag is read: every
    /// one with an empty selection, an untagged or `und` one, or one tagged
    /// with a selected language.
    #[must_use]
    pub fn includes(&self, tag: Option<&str>) -> bool {
        self.languages.is_empty()
            || tag.is_none_or(|t| t.trim().is_empty() || t.eq_ignore_ascii_case("und"))
            || tag.is_some_and(|t| self.languages.contains(&canonical(t)))
    }

    /// `IncludesSidecar`: a sidecar is read, judged by the dot-separated
    /// segments of its name between the media file's name and the extension
    /// (`de.forced` for `Episode.de.forced.srt`): every one with an empty
    /// selection, one where no segment names a known language (by any code,
    /// or its English or native name), or one where a segment names a
    /// selected language. `hi` is Hindi and the hearing-impaired flag alike.
    #[must_use]
    pub fn includes_sidecar(&self, segments: &str) -> bool {
        if self.languages.is_empty() {
            return true;
        }
        let named: Vec<&str> = segments
            .split('.')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| {
                known_language(s).or_else(|| NAMES.get(&s.to_lowercase()).map(String::as_str))
            })
            .collect();
        named.is_empty() || named.iter().any(|code| self.languages.contains(*code))
    }
}

/// `ParseSubtitleStreamListing`: ffprobe's `-show_entries
/// stream=index,codec_name:stream_tags=language:format=format_name,start_time
/// -of compact=p=1:nk=1` listing, one `stream|index|codec|language` line per
/// subtitle stream (an untagged one ends after the codec) and one
/// `format|format_name|start_time` line.
#[must_use]
pub fn parse_stream_listing(raw: &str, languages: &Languages) -> SubtitleStreamListing {
    let mut listing = SubtitleStreamListing::default();
    for line in raw.split('\n').map(str::trim).filter(|l| !l.is_empty()) {
        let fields: Vec<&str> = line.split('|').collect();
        match fields.as_slice() {
            ["stream", index, codec, language @ ..]
                if TEXT_CODECS.contains(codec)
                    && languages.includes(language.first().copied())
                    // `NumberStyles.None`: digits only.
                    && !index.is_empty()
                    && index.bytes().all(|b| b.is_ascii_digit()) =>
            {
                if let Ok(index) = index.parse() {
                    listing.streams.push(index);
                }
            }
            ["format", formats, start] if formats.split(',').any(|f| f == "matroska") => {
                listing.matroska_start_time = dotnet_float(start);
            }
            _ => {}
        }
    }
    listing
}

/// `double.TryParse(value, NumberStyles.Float, InvariantCulture)` for the
/// numbers ffmpeg writes: surrounding whitespace allowed, a finite number.
fn dotnet_float(value: &str) -> Option<f64> {
    let value = value.trim();
    if value
        .bytes()
        .any(|b| b.is_ascii_alphabetic() && !matches!(b, b'e' | b'E'))
    {
        return None;
    }
    value.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// `ParseWebVtt`: ffmpeg's WebVTT output. Cue settings after the end time are
/// dropped, the lines of a cue joined by a space, and markup kept: the
/// analyzer strips it.
#[must_use]
pub fn parse_web_vtt(raw: &str) -> Vec<SubtitleCue> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut cues = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(timing) = lines[i].find("-->") else {
            i += 1;
            continue;
        };
        let start = vtt_time(lines[i][..timing].trim());
        let end = vtt_time(
            lines[i][timing + 3..]
                .trim()
                .split(' ')
                .next()
                .unwrap_or_default(),
        );
        let (Some(start), Some(end)) = (start, end) else {
            i += 1;
            continue;
        };
        if end <= start {
            i += 1;
            continue;
        }
        let mut cue = String::new();
        i += 1;
        while i < lines.len() && !lines[i].trim().is_empty() {
            if !cue.is_empty() {
                cue.push(' ');
            }
            cue.push_str(lines[i].trim());
            i += 1;
        }
        if !cue.is_empty() {
            cues.push(SubtitleCue {
                start,
                end,
                text: cue,
            });
        }
    }
    cues
}

/// `TryParseVttTime`: `MM:SS.mmm` or `HH:MM:SS.mmm`, not negative.
fn vtt_time(value: &str) -> Option<f64> {
    let parts: Vec<&str> = value.split(':').collect();
    if !matches!(parts.len(), 2 | 3) {
        return None;
    }
    let second = dotnet_float(parts[parts.len() - 1])?;
    let minute = dotnet_float(parts[parts.len() - 2])?;
    let hour = if parts.len() == 3 {
        dotnet_float(parts[0])?
    } else {
        0.0
    };
    let seconds = hour * 3600.0 + minute * 60.0 + second;
    (seconds >= 0.0).then_some(seconds)
}

/// `FormatSeconds`: `0.######`, invariant.
fn format_seconds(seconds: f64) -> String {
    let fixed = format!("{seconds:.6}");
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `ProbeTextSubtitleStreamsAsync`: the embedded streams to read, and the
/// file's start time when it is Matroska. `None` when ffprobe failed (it
/// failed, timed out, or printed too much), which leaves the scan incomplete.
pub(super) async fn probe_streams(
    ffprobe: &str,
    path: &str,
    languages: &Languages,
    options: ProcessOptions,
) -> Option<SubtitleStreamListing> {
    let args = [
        "-v",
        "error",
        "-select_streams",
        "s",
        "-show_entries",
        "stream=index,codec_name:stream_tags=language:format=format_name,start_time",
        "-of",
        "compact=p=1:nk=1",
        path,
    ];
    let redacted = || ferrofin_util::source_url::redact_url(path);
    let options = ProcessOptions {
        timeout: Some(PROBE_TIMEOUT),
        ..options
    };
    let out = match output(ffprobe, &args, options).await {
        Ok(out) => out,
        Err(err) => {
            tracing::debug!(%err, path = redacted(), "intro skipper: could not list the subtitle streams");
            return None;
        }
    };
    let truncated = out.stdout.len() > PROBE_MAXIMUM_BYTES;
    if !out.status.success() || truncated {
        tracing::debug!(
            path = redacted(),
            exit_code = out.status.code(),
            truncated,
            "intro skipper: subtitle stream list unusable"
        );
        return None;
    }
    Some(parse_stream_listing(
        &String::from_utf8_lossy(&out.stdout),
        languages,
    ))
}

/// An input of the extraction run (`SubtitleInput`).
struct Input {
    /// The file ffmpeg reads.
    path: String,
    /// The media second it seeks to.
    seek: Option<f64>,
    /// The media second each of its outputs stops at.
    stop: Option<f64>,
    /// The streams it decodes.
    streams: Vec<u32>,
    /// Where they go: `{prefix}-{stream}.vtt`.
    prefix: PathBuf,
    /// An ffconcat head list.
    concat: bool,
}

impl Input {
    /// `OutputPath`: the WebVTT file a stream decodes to.
    fn output(&self, stream: u32) -> PathBuf {
        let mut name = self.prefix.as_os_str().to_owned();
        name.push(format!("-{stream}.vtt"));
        PathBuf::from(name)
    }
}

/// What [`extract`] reads: the media file and its runtime, the cue window,
/// the embedded streams ([`probe_streams`]; `None` when they could not be
/// listed) and the sidecars.
pub struct ExtractRequest<'a> {
    /// The media file.
    pub path: &'a str,
    /// Its runtime, seconds (0 when unknown).
    pub duration: f64,
    /// The media seconds whose cues the caller keeps.
    pub window: (f64, f64),
    /// The embedded streams to read.
    pub listing: Option<&'a SubtitleStreamListing>,
    /// The sidecars to read, as found.
    pub sidecars: &'a [String],
}

/// `ExtractSubtitleCuesAsync`: the cues of the selected embedded streams,
/// read around `window`, and of every sidecar, in start order. The scan is
/// incomplete when the streams could not be listed, a sidecar or stream could
/// not be read, or an output reached its cap; a file operation that fails
/// ends it incomplete with the cues read so far, rather than failing the
/// season.
pub(super) async fn extract(
    ffmpeg: &str,
    request: &ExtractRequest<'_>,
    options: ProcessOptions,
) -> SubtitleScan {
    let mut scan = SubtitleScan {
        cues: Vec::new(),
        complete: request.listing.is_some(),
    };
    let streams = request.listing.map_or(0, |l| l.streams.len());
    let outputs = streams + request.sidecars.len();
    if outputs == 0 {
        return scan;
    }
    let limit = EPISODE_MAXIMUM_BYTES / outputs as u64;
    let directory = match tempfile::Builder::new()
        .prefix("introskipper-subtitles-")
        .tempdir()
    {
        Ok(directory) => directory,
        Err(err) => {
            tracing::debug!(%err, path = ferrofin_util::source_url::redact_url(request.path), "intro skipper: subtitle scan incomplete: a file operation failed");
            scan.complete = false;
            return scan;
        }
    };
    let mut inputs = Vec::new();
    if let Some(listing) = request.listing.filter(|l| !l.streams.is_empty()) {
        match embedded_input(request, listing, directory.path()).await {
            Ok(input) => inputs.push(input),
            Err(err) => {
                tracing::debug!(%err, path = ferrofin_util::source_url::redact_url(request.path), "intro skipper: subtitle scan incomplete: a file operation failed");
                scan.complete = false;
            }
        }
    }
    for (i, sidecar) in request.sidecars.iter().enumerate() {
        // A sidecar that cannot be read fails only itself: the scan goes on
        // without it and ends incomplete.
        let prefix = directory.path().join(i.to_string());
        match readable_sidecar(sidecar, &prefix).await {
            Ok(path) => inputs.push(Input {
                path,
                seek: None,
                stop: None,
                streams: vec![0],
                prefix,
                concat: false,
            }),
            Err(err) => {
                tracing::debug!(%err, sidecar, "intro skipper: subtitle scan incomplete: a file operation failed");
                scan.complete = false;
            }
        }
    }
    if !inputs.is_empty() {
        let refs: Vec<&Input> = inputs.iter().collect();
        scan.complete &= extract_web_vtt(ffmpeg, &refs, limit, &mut scan.cues, options).await;
    }
    // `DeleteSubtitleOutputs`: a leftover directory must not fail the scan.
    if let Err(err) = directory.close() {
        // Once per run of the server: it would repeat for every episode.
        static WARNED: AtomicBool = AtomicBool::new(false);
        if WARNED.swap(true, Ordering::Relaxed) {
            tracing::debug!(%err, "intro skipper: could not delete the subtitle extraction directory");
        } else {
            tracing::warn!(%err, "intro skipper: could not delete the subtitle extraction directory");
        }
    }
    scan.cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    scan
}

/// The embedded streams' input: a head list for a Matroska file read from
/// its start to before its end (the concat demuxer stops every stream at the
/// outpoint, while an output `-t` waits for each stream's next cue), else the
/// file itself with a seek and a stop around the window, which keep every
/// cue that starts inside it clear of both.
async fn embedded_input(
    request: &ExtractRequest<'_>,
    listing: &SubtitleStreamListing,
    directory: &Path,
) -> std::io::Result<Input> {
    let prefix = directory.join("embedded");
    let (path, seek, stop, concat) = match embedded_read(request, listing) {
        EmbeddedRead::Head { outpoint } => (
            head_list(request.path, outpoint, &prefix).await?,
            None,
            None,
            true,
        ),
        EmbeddedRead::File { seek, stop } => (request.path.to_owned(), seek, stop, false),
    };
    Ok(Input {
        path,
        seek,
        stop,
        streams: listing.streams.clone(),
        prefix,
        concat,
    })
}

/// How the embedded streams are read around the window.
#[derive(Debug, Clone, Copy, PartialEq)]
enum EmbeddedRead {
    /// A head list stopping at this second of the file's own clock.
    Head { outpoint: f64 },
    /// The file itself, seeking and stopping at these media seconds.
    File {
        seek: Option<f64>,
        stop: Option<f64>,
    },
}

/// The read [`embedded_input`] makes: a head list for a Matroska file read
/// from its start to before its end whose path can be listed (no line
/// break), else the file with a seek and a stop where they cut anything.
fn embedded_read(request: &ExtractRequest<'_>, listing: &SubtitleStreamListing) -> EmbeddedRead {
    let seek = request.window.0 - SEEK_MARGIN;
    let stop = request.window.1 + STOP_MARGIN;
    if seek <= 0.0
        && stop < request.duration
        && let Some(start_time) = listing.matroska_start_time
        && !request.path.contains(['\r', '\n'])
    {
        return EmbeddedRead::Head {
            outpoint: start_time + request.window.1 + HEAD_LIST_MARGIN,
        };
    }
    EmbeddedRead::File {
        seek: (seek > 0.0).then_some(seek),
        stop: (stop < request.duration).then_some(stop),
    }
}

/// `WriteHeadListAsync`: an ffconcat list at `{prefix}.ffconcat` that reads
/// the Matroska file at `path` up to `outpoint`, a second on the file's own
/// clock. A quote in the path is written as `'\''`.
async fn head_list(path: &str, outpoint: f64, prefix: &Path) -> std::io::Result<String> {
    let mut list = prefix.as_os_str().to_owned();
    list.push(".ffconcat");
    let list = PathBuf::from(list);
    tokio::fs::write(&list, head_list_text(path, outpoint)).await?;
    Ok(list.to_string_lossy().into_owned())
}

/// The ffconcat list [`head_list`] writes.
fn head_list_text(path: &str, outpoint: f64) -> String {
    let quoted = path.replace('\'', r"'\''");
    format!(
        "ffconcat version 1.0\nfile '{quoted}'\noutpoint {}\n",
        format_seconds(outpoint)
    )
}

/// `ReadableSidecarAsync`: the file ffmpeg should read for a sidecar. ffmpeg
/// reads text subtitles as UTF-8 and drops every cue that is not, while the
/// run still succeeds. A sidecar with a UTF-16 byte order mark, or valid
/// UTF-8, is read as it is; any other is decoded with the charset the
/// server's detector guesses (`chardetng`, as the subtitle encoder's; upstream
/// uses Jellyfin's `UtfUnknown`), Windows-1252 for ISO-8859-1 or nothing, and
/// written as a UTF-8 copy at `prefix` with the sidecar's extension. A
/// sidecar larger than the episode's cap is read as it is.
async fn readable_sidecar(path: &str, prefix: &Path) -> std::io::Result<String> {
    if tokio::fs::metadata(path).await?.len() > EPISODE_MAXIMUM_BYTES {
        return Ok(path.to_owned());
    }
    let bytes = tokio::fs::read(path).await?;
    if bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
        || std::str::from_utf8(&bytes).is_ok()
    {
        return Ok(path.to_owned());
    }
    let mut detector = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Allow);
    detector.feed(&bytes, true);
    // encoding_rs reads ISO-8859-1 as its superset Windows-1252 already.
    let encoding = detector.guess(None, chardetng::Utf8Detection::Allow);
    let (text, _, _) = encoding.decode(&bytes);
    let mut copy = prefix.as_os_str().to_owned();
    if let Some(extension) = Path::new(path).extension() {
        copy.push(".");
        copy.push(extension);
    }
    let copy = PathBuf::from(copy);
    tokio::fs::write(&copy, text.as_bytes()).await?;
    tracing::debug!(
        sidecar = path,
        charset = encoding.name(),
        "intro skipper: subtitle sidecar is not UTF-8; reading it decoded"
    );
    Ok(copy.to_string_lossy().into_owned())
}

/// The extraction run's arguments over `inputs`, each stream to its capped
/// WebVTT file. A seek keeps the cue times on the file's clock (`-copyts`)
/// and starts it at zero (`-start_at_zero`); a head list counts from the
/// file's start time already and takes `-copyts` alone.
fn run_args(inputs: &[&Input], limit: u64) -> Vec<String> {
    let mut args: Vec<String> = if inputs.iter().any(|i| i.seek.is_some()) {
        vec!["-copyts".into(), "-start_at_zero".into()]
    } else if inputs.iter().any(|i| i.concat) {
        vec!["-copyts".into()]
    } else {
        Vec::new()
    };
    for input in inputs {
        if let Some(seek) = input.seek {
            args.extend(["-ss".into(), format_seconds(seek)]);
        }
        if input.concat {
            args.extend(["-f", "concat", "-safe", "0", "-auto_convert", "0"].map(str::to_owned));
        }
        args.extend(["-i".into(), input.path.clone()]);
    }
    for (i, input) in inputs.iter().enumerate() {
        for &stream in &input.streams {
            args.extend(["-map".into(), format!("{i}:{stream}")]);
            if let Some(stop) = input.stop {
                args.extend(["-t".into(), format_seconds(stop)]);
            }
            args.extend([
                "-c:s".to_owned(),
                "webvtt".to_owned(),
                "-fs".to_owned(),
                limit.to_string(),
                "-f".to_owned(),
                "webvtt".to_owned(),
                input.output(stream).to_string_lossy().into_owned(),
            ]);
        }
    }
    args
}

/// `ExtractWebVttAsync`: decodes every stream of every input to WebVTT in one
/// ffmpeg run, one file per stream capped at `limit` bytes (`-fs`), and adds
/// their cues to `cues`, unsorted, including those of a run that failed or
/// was killed. Whether the run succeeded and every output was read under its
/// cap.
///
/// ffmpeg opens every input before it creates an output, and exits when it
/// cannot open one (an empty or garbled sidecar): a failed run that left no
/// output therefore runs each input alone, so such an input fails only
/// itself. A seek keeps the cue times on the file's clock with `-copyts` and
/// starts it at zero with `-start_at_zero`, as a read from the start does; a
/// head list counts from the file's start time already, so takes `-copyts`
/// alone, and `-auto_convert 0` keeps the concat demuxer from filtering the
/// video packets the run never decodes. A stop is an output `-t`.
async fn extract_web_vtt(
    ffmpeg: &str,
    inputs: &[&Input],
    limit: u64,
    cues: &mut Vec<SubtitleCue>,
    options: ProcessOptions,
) -> bool {
    let args = run_args(inputs, limit);
    let outputs: Vec<(&Input, u32)> = inputs
        .iter()
        .flat_map(|input| input.streams.iter().map(move |&stream| (*input, stream)))
        .collect();
    let files = inputs
        .iter()
        .map(|i| ferrofin_util::source_url::redact_url(&i.path))
        .collect::<Vec<_>>()
        .join(", ");
    let threads = options.threads.to_string();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let ran = match output(ffmpeg, &process_args(&args, &threads, "warning"), options).await {
        Ok(out) => {
            let truncated = out.stderr.len() > LOG_MAXIMUM_BYTES;
            if truncated || !out.status.success() {
                tracing::debug!(
                    files,
                    exit_code = out.status.code(),
                    truncated,
                    "intro skipper: subtitle extraction incomplete"
                );
            }
            !truncated && out.status.success()
        }
        Err(err) => {
            tracing::debug!(%err, files, "intro skipper: could not extract the subtitle streams");
            false
        }
    };
    let mut any_output = false;
    for (input, stream) in &outputs {
        any_output |= tokio::fs::try_exists(input.output(*stream))
            .await
            .unwrap_or(false);
    }
    if !ran && inputs.len() > 1 && !any_output {
        let mut every_input_complete = true;
        for input in inputs {
            every_input_complete &=
                Box::pin(extract_web_vtt(ffmpeg, &[*input], limit, cues, options)).await;
        }
        return every_input_complete;
    }
    let mut complete = ran;
    for (input, stream) in outputs {
        let path = input.output(stream);
        match tokio::fs::metadata(&path).await {
            Err(_) => complete = false,
            Ok(meta) if meta.len() >= limit => {
                tracing::debug!(
                    file = %ferrofin_util::source_url::redact_url(&input.path),
                    stream,
                    limit,
                    "intro skipper: subtitle stream reached its byte cap"
                );
                complete = false;
            }
            Ok(_) => match tokio::fs::read(&path).await {
                Ok(raw) => cues.extend(parse_web_vtt(&String::from_utf8_lossy(&raw))),
                Err(_) => complete = false,
            },
        }
    }
    complete
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact decimal parses
mod tests {
    use std::fmt::Write as _;

    use rstest::rstest;

    use super::*;

    fn cue(start: f64, end: f64, text: &str) -> SubtitleCue {
        SubtitleCue {
            start,
            end,
            text: text.to_owned(),
        }
    }

    /// `ParseWebVtt_ReadsMinuteAndHourCueTimesAndCombinesLines`: jellyfin-ffmpeg
    /// writes `MM:SS.mmm` below an hour and `HH:MM:SS.mmm` from an hour on.
    #[test]
    fn web_vtt_reads_minute_and_hour_cue_times_and_combines_lines() {
        let cues = parse_web_vtt(
            "WEBVTT\n\n00:10.500 --> 00:12.000\nPreviously on <i>the show</i>\n\n01:00:01.000 --> 01:00:02.250\nHere's the preview\nsecond line\n",
        );
        assert_eq!(
            cues,
            [
                cue(10.5, 12.0, "Previously on <i>the show</i>"),
                cue(3601.0, 3602.25, "Here's the preview second line"),
            ]
        );
    }

    /// Cue settings are dropped, an empty or backward cue is skipped, CR line
    /// ends read as LF.
    #[test]
    fn web_vtt_drops_settings_and_unusable_cues() {
        let cues = parse_web_vtt(
            "WEBVTT\r\n\r\n00:01.000 --> 00:02.000 align:start position:10%\r\nA\r\n\r\n00:05.000 --> 00:04.000\r\nBackward\r\n\r\n00:06.000 --> 00:07.000\r\n\r\nx --> 00:09.000\r\nBad\r\n",
        );
        assert_eq!(cues, [cue(1.0, 2.0, "A")]);
    }

    /// `ParseSubtitleStreamListing_KeepsTextCodecsFfmpegCanDecode`.
    #[test]
    fn listing_keeps_text_codecs_ffmpeg_can_decode() {
        let listing = "stream|2|subrip\r\nstream|3|hdmv_pgs_subtitle\nstream|4|arib_caption\nstream|5|ass\nstream|6|srt\nstream|7|ssa\nformat|matroska,webm|0.000000\n";
        assert_eq!(
            parse_stream_listing(listing, &Languages::parse("")).streams,
            [2, 5, 6, 7]
        );
    }

    /// `ParseSubtitleStreamListing_KeepsStreamsInTheSelectedLanguage`.
    #[rstest]
    #[case("de")]
    #[case("ger")]
    #[case("deu")]
    fn listing_keeps_streams_in_the_selected_language(#[case] setting: &str) {
        let listing = "stream|0|subrip\nstream|1|subrip|ger\nstream|2|subrip|deu\nstream|3|subrip|de\nstream|4|subrip|eng\nstream|5|subrip|und\n";
        assert_eq!(
            parse_stream_listing(listing, &Languages::parse(setting)).streams,
            [0, 1, 2, 3, 5]
        );
    }

    /// `ParseSubtitleStreamListing_ReadsBokmalAndNynorskAsNorwegian`.
    #[rstest]
    #[case("nb")]
    #[case("nob")]
    #[case("no")]
    fn listing_reads_bokmal_and_nynorsk_as_norwegian(#[case] setting: &str) {
        let listing =
            "stream|0|subrip|nor\nstream|1|subrip|nob\nstream|2|subrip|nn\nstream|3|subrip|swe\n";
        assert_eq!(
            parse_stream_listing(listing, &Languages::parse(setting)).streams,
            [0, 1, 2]
        );
    }

    /// `ParseSubtitleStreamListing_ReadsTheStartTimeOfMatroskaOnly`.
    #[rstest]
    #[case("format|matroska,webm|7.500000", Some(7.5))]
    #[case("format|matroska,webm|-0.023000", Some(-0.023))]
    #[case("format|matroska,webm|N/A", None)]
    #[case("format|mov,mp4,m4a,3gp,3g2,mj2|0.000000", None)]
    fn listing_reads_the_start_time_of_matroska_only(
        #[case] format: &str,
        #[case] start_time: Option<f64>,
    ) {
        let listing = parse_stream_listing(
            &format!("stream|2|subrip|eng\n{format}\n"),
            &Languages::parse(""),
        );
        assert_eq!(listing.streams, [2]);
        assert_eq!(listing.matroska_start_time, start_time);
    }

    /// The hash's `subtitleLanguages`: sorted 639-2/T codes, a region and
    /// case dropped, an unknown code kept lower-cased.
    #[rstest]
    #[case("", "")]
    #[case("ger, eng", "deu,eng")]
    #[case(" pt-BR ,EN,,de", "deu,eng,por")]
    #[case("nb,nn,no", "nor")]
    #[case("xx-YY", "xx")]
    fn languages_normalize(#[case] setting: &str, #[case] normalized: &str) {
        assert_eq!(Languages::parse(setting).normalized(), normalized);
    }

    /// `SubtitleSidecarFiles_ReadOnlySidecarsInSelectedLanguages`'s
    /// language half: codes in any ISO 639 form, with a region, English or
    /// native names, next to flags; no language segment always reads.
    #[rstest]
    #[case("de", true)]
    #[case("Deutsch", true)]
    #[case("en.hi", false)]
    #[case("en", false)]
    #[case("forced", true)]
    #[case("français", false)]
    #[case("French", false)]
    #[case("ger.forced", true)]
    #[case("German.sdh", true)]
    #[case("pt-BR", true)]
    #[case("", true)]
    fn sidecar_languages(#[case] segments: &str, #[case] read: bool) {
        assert_eq!(Languages::parse("deu, pt").includes_sidecar(segments), read);
    }

    fn request(path: &str, duration: f64, window: (f64, f64)) -> ExtractRequest<'_> {
        ExtractRequest {
            path,
            duration,
            window,
            listing: None,
            sidecars: &[],
        }
    }

    fn listing(matroska_start_time: Option<f64>) -> SubtitleStreamListing {
        SubtitleStreamListing {
            streams: vec![2],
            matroska_start_time,
        }
    }

    /// The embedded read around a window: a Matroska head (no seek, a stop
    /// before the end, a path a list can name) stops at the window's end plus
    /// 15 s on the file's clock; otherwise the file is read with a seek 10 s
    /// before and a stop 5 s after the window, where they cut anything.
    #[rstest]
    #[case::head("/m/e.mkv", (0.0, 60.0), Some(20.0), EmbeddedRead::Head { outpoint: 95.0 })]
    #[case::not_matroska("/m/e.mp4", (0.0, 60.0), None, EmbeddedRead::File { seek: None, stop: Some(65.0) })]
    #[case::line_break("/m/e\n.mkv", (0.0, 60.0), Some(20.0), EmbeddedRead::File { seek: None, stop: Some(65.0) })]
    #[case::tail("/m/e.mkv", (180.0, 300.0), Some(20.0), EmbeddedRead::File { seek: Some(170.0), stop: None })]
    #[case::middle("/m/e.mkv", (100.0, 200.0), Some(0.0), EmbeddedRead::File { seek: Some(90.0), stop: Some(205.0) })]
    #[case::whole("/m/e.mkv", (0.0, 300.0), Some(0.0), EmbeddedRead::File { seek: None, stop: None })]
    fn the_embedded_read_follows_the_window(
        #[case] path: &str,
        #[case] window: (f64, f64),
        #[case] start_time: Option<f64>,
        #[case] expected: EmbeddedRead,
    ) {
        assert_eq!(
            embedded_read(&request(path, 300.0, window), &listing(start_time)),
            expected
        );
    }

    /// An unknown duration (0) neither seeks nor stops a window from 0.
    #[test]
    fn an_unknown_duration_reads_everything() {
        assert_eq!(
            embedded_read(&request("/m/e.mkv", 0.0, (0.0, 0.0)), &listing(Some(0.0))),
            EmbeddedRead::File {
                seek: None,
                stop: None
            }
        );
    }

    /// `WriteHeadListAsync`'s list, a quote written as `'\''`.
    #[test]
    fn a_head_list_quotes_the_path() {
        assert_eq!(
            head_list_text("/m/it's.mkv", 95.5),
            "ffconcat version 1.0\nfile '/m/it'\\''s.mkv'\noutpoint 95.5\n"
        );
    }

    fn input(
        path: &str,
        seek: Option<f64>,
        stop: Option<f64>,
        streams: &[u32],
        concat: bool,
    ) -> Input {
        Input {
            path: path.to_owned(),
            seek,
            stop,
            streams: streams.to_vec(),
            prefix: PathBuf::from(format!("/t/{}", path.len())),
            concat,
        }
    }

    /// `ExtractWebVttAsync`'s command line: a seek brings `-copyts
    /// -start_at_zero` for the whole run, a head list `-copyts` and the
    /// concat demuxer's flags; each stream maps to its own capped WebVTT file,
    /// a stop an output `-t`.
    #[rstest]
    #[case::seek_and_sidecar(
        vec![input("/m/e.mkv", Some(170.0), None, &[2, 3], false), input("/m/e.fr.srt", None, None, &[0], false)],
        "-copyts -start_at_zero -ss 170 -i /m/e.mkv -i /m/e.fr.srt \
         -map 0:2 -c:s webvtt -fs 100 -f webvtt /t/8-2.vtt -map 0:3 -c:s webvtt -fs 100 -f webvtt /t/8-3.vtt \
         -map 1:0 -c:s webvtt -fs 100 -f webvtt /t/11-0.vtt"
    )]
    #[case::head_list(
        vec![input("/t/embedded.ffconcat", None, None, &[2], true)],
        "-copyts -f concat -safe 0 -auto_convert 0 -i /t/embedded.ffconcat \
         -map 0:2 -c:s webvtt -fs 100 -f webvtt /t/20-2.vtt"
    )]
    #[case::stop(
        vec![input("/m/e.mp4", None, Some(65.0), &[2], false)],
        "-i /m/e.mp4 -map 0:2 -t 65 -c:s webvtt -fs 100 -f webvtt /t/8-2.vtt"
    )]
    #[case::sidecar_only(
        vec![input("/m/e.srt", None, None, &[0], false)],
        "-i /m/e.srt -map 0:0 -c:s webvtt -fs 100 -f webvtt /t/8-0.vtt"
    )]
    fn the_run_follows_extract_web_vtt(#[case] inputs: Vec<Input>, #[case] expected: &str) {
        let refs: Vec<&Input> = inputs.iter().collect();
        assert_eq!(
            run_args(&refs, 100).join(" "),
            expected.split_whitespace().collect::<Vec<_>>().join(" ")
        );
    }

    // ---- Real ffmpeg (`TestSubtitleAnalyzer`'s `ExtractSubtitleCuesAsync`
    // cases; `#[ignore]`d, run with `--include-ignored`) ----

    const ASS_SIDECAR: &str = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,16,&Hffffff,&Hffffff,&H0,&H0,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,0\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:10.50,0:00:12.00,Default,,0,0,0,,{\\i1}Here's{\\i0} the preview\n";

    async fn ffmpeg(args: &[&str]) {
        let made = tokio::process::Command::new("ffmpeg")
            .args(["-y", "-v", "error"])
            .args(args)
            .status()
            .await
            .expect("ffmpeg");
        assert!(made.success(), "{args:?}");
    }

    /// A 2 s video, as the fixture `video/rainbow.mp4` stands in upstream.
    async fn video(path: &Path) {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=32x32:r=10:d=2",
            "-c:v",
            "mpeg4",
            &path.to_string_lossy(),
        ])
        .await;
    }

    /// `MuxEpisodeAsync`: `episode.mkv` with an English stream holding a cue
    /// at 5 s and a German one holding a cue at 2 s.
    async fn mux_episode(dir: &Path) -> String {
        let (english, german) = (dir.join("english.srt"), dir.join("german.srt"));
        std::fs::write(
            &english,
            "1\n00:00:05,000 --> 00:00:06,500\nPreviously on the show\n",
        )
        .unwrap();
        std::fs::write(
            &german,
            "1\n00:00:02,000 --> 00:00:03,000\nZuvor bei der Serie\n",
        )
        .unwrap();
        let media = dir.join("episode.mkv");
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=32x32:r=10:d=8",
            "-i",
            &english.to_string_lossy(),
            "-i",
            &german.to_string_lossy(),
            "-map",
            "0:v",
            "-map",
            "1",
            "-map",
            "2",
            "-c:v",
            "mpeg4",
            "-c:s",
            "srt",
            "-metadata:s:s:0",
            "language=eng",
            "-metadata:s:s:1",
            "language=ger",
            &media.to_string_lossy(),
        ])
        .await;
        media.to_string_lossy().into_owned()
    }

    /// `MuxLongEpisodeAsync`: `long.mkv`, 300 s whose clock starts at 20 s,
    /// with an English stream holding cues at 20 s, 58 to 62 s, 150 s and
    /// 250 s.
    async fn mux_long_episode(dir: &Path) -> String {
        let subtitles = dir.join("english.srt");
        std::fs::write(
            &subtitles,
            "1\n00:00:20,000 --> 00:00:22,000\nPreviously on the show\n\n2\n00:00:58,000 --> 00:01:02,000\nAcross the end\n\n3\n00:02:30,000 --> 00:02:32,000\nMiddle\n\n4\n00:04:10,000 --> 00:04:12,000\nNext time on the show\n\n",
        )
        .unwrap();
        let media = dir.join("long.mkv");
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=32x32:r=5:d=300",
            "-i",
            &subtitles.to_string_lossy(),
            "-map",
            "0:v",
            "-map",
            "1",
            "-c:v",
            "mpeg4",
            "-c:s",
            "srt",
            "-metadata:s:s:0",
            "language=eng",
            "-output_ts_offset",
            "20",
            &media.to_string_lossy(),
        ])
        .await;
        media.to_string_lossy().into_owned()
    }

    /// The cues of `path` and `sidecars` in `window`, read as the analyzer
    /// reads them.
    async fn read(
        path: &str,
        duration: f64,
        window: (f64, f64),
        sidecars: &[String],
        languages: &str,
    ) -> SubtitleScan {
        let options = ProcessOptions::default();
        let listing = probe_streams("ffprobe", path, &Languages::parse(languages), options).await;
        extract(
            "ffmpeg",
            &ExtractRequest {
                path,
                duration,
                window,
                listing: listing.as_ref(),
                sidecars,
            },
            options,
        )
        .await
    }

    fn texts(scan: &SubtitleScan) -> Vec<&str> {
        scan.cues.iter().map(|c| c.text.as_str()).collect()
    }

    /// `ExtractSubtitleCuesAsync_ReadsTextSidecarsInStartOrder`: an `.ass`,
    /// an `.srt` and a SAMI sidecar (whose blank clearing cue ffmpeg logs as
    /// an error without failing), in start order.
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_reads_text_sidecars_in_start_order() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("episode.mp4");
        video(&media).await;
        let ass = dir.path().join("episode.ass");
        let srt = dir.path().join("episode.en.srt");
        let smi = dir.path().join("episode.en.smi");
        std::fs::write(&ass, ASS_SIDECAR).unwrap();
        std::fs::write(
            &srt,
            "1\n00:00:05,000 --> 00:00:06,500\nPreviously on the show\n",
        )
        .unwrap();
        std::fs::write(&smi, "<SAMI>\n<BODY>\n<SYNC Start=8000><P Class=ENCC>Last time</P>\n<SYNC Start=9500><P Class=ENCC>&nbsp;</P>\n</BODY>\n</SAMI>\n").unwrap();
        let sidecars: Vec<String> = [ass, srt, smi]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let scan = read(&media.to_string_lossy(), 0.0, (0.0, 0.0), &sidecars, "").await;
        assert_eq!(
            scan.cues,
            [
                SubtitleCue {
                    start: 5.0,
                    end: 6.5,
                    text: "Previously on the show".to_owned()
                },
                SubtitleCue {
                    start: 8.0,
                    end: 9.5,
                    text: "Last time".to_owned()
                },
                SubtitleCue {
                    start: 10.5,
                    end: 12.0,
                    text: "<i>Here's</i> the preview".to_owned()
                },
            ]
        );
        assert!(scan.complete);
    }

    /// `ExtractSubtitleCuesAsync_Window_ReadsWhatAFullReadFindsInsideIt`: the
    /// embedded run reads only around the window (a Matroska head list for
    /// the head, a seek for the tail), and inside it every cue a full read
    /// finds, at the same times, on a file whose clock starts at 20 s.
    #[rstest]
    #[case((0.0, 60.0), &["Previously on the show", "Across the end"])]
    #[case((180.0, 300.0), &["Next time on the show"])]
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_reads_what_a_full_read_finds_inside_the_window(
        #[case] window: (f64, f64),
        #[case] inside: &[&str],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let media = mux_long_episode(dir.path()).await;
        let full = read(&media, 300.0, (0.0, 300.0), &[], "").await;
        let windowed = read(&media, 300.0, window, &[], "").await;
        let in_window = |scan: &SubtitleScan| {
            scan.cues
                .iter()
                .filter(|c| c.start >= window.0 && c.start < window.1)
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            in_window(&full)
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            inside
        );
        assert_eq!(in_window(&full), in_window(&windowed));
        assert!(!texts(&windowed).contains(&"Middle"), "{windowed:?}");
        assert!(windowed.complete);
    }

    /// `ExtractSubtitleCuesAsync_SeekingWindow_ReadsTheSidecarInTheSameRun`:
    /// a seek on a file whose clock starts at 20 s leaves a sidecar's times
    /// as they are.
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_reads_a_sidecar_beside_a_seeking_window() {
        let dir = tempfile::tempdir().unwrap();
        let media = mux_long_episode(dir.path()).await;
        let sidecar = dir.path().join("long.fr.srt");
        std::fs::write(
            &sidecar,
            "1\n00:04:15,000 --> 00:04:16,000\nLa prochaine fois\n",
        )
        .unwrap();
        let scan = read(
            &media,
            300.0,
            (180.0, 300.0),
            &[sidecar.to_string_lossy().into_owned()],
            "",
        )
        .await;
        assert_eq!(
            scan.cues,
            [
                SubtitleCue {
                    start: 250.0,
                    end: 252.0,
                    text: "Next time on the show".to_owned()
                },
                SubtitleCue {
                    start: 255.0,
                    end: 256.0,
                    text: "La prochaine fois".to_owned()
                },
            ]
        );
        assert!(scan.complete);
    }

    /// `ExtractSubtitleCuesAsync_LegacyCharsetSidecar_ReadsEveryCue`.
    #[rstest]
    #[case("windows-1252", ["Was bisher geschah – Größe…", "Wir sehen uns nächste Woche. Tschüß!", "Das Mädchen über der Brücke"])]
    #[case("shift_jis", ["前回までは", "東京の天気は晴れです。", "また来週お会いしましょう。"])]
    #[case("gbk", ["前情提要", "今天的天气很好。", "我们下周再见。"])]
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_reads_a_legacy_charset_sidecar(
        #[case] charset: &str,
        #[case] lines: [&str; 3],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("episode.mp4");
        video(&media).await;
        let mut srt = String::new();
        for (i, line) in lines.iter().enumerate() {
            let _ = write!(
                srt,
                "{}\r\n00:00:0{},000 --> 00:00:0{},000\r\n{line}\r\n\r\n",
                i + 1,
                2 * i + 1,
                2 * i + 2
            );
        }
        let encoding = encoding_rs::Encoding::for_label(charset.as_bytes()).expect("charset");
        let sidecar = dir.path().join("episode.srt");
        std::fs::write(&sidecar, encoding.encode(&srt).0).unwrap();
        let scan = read(
            &media.to_string_lossy(),
            0.0,
            (0.0, 0.0),
            &[sidecar.to_string_lossy().into_owned()],
            "",
        )
        .await;
        assert_eq!(texts(&scan), lines);
        assert!(scan.complete);
    }

    /// `ExtractSubtitleCuesAsync_ReadsEmbeddedStreamsInSelectedLanguages`.
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_reads_embedded_streams_in_the_selected_languages() {
        let dir = tempfile::tempdir().unwrap();
        let media = mux_episode(dir.path()).await;
        let every = read(&media, 0.0, (0.0, 0.0), &[], "").await;
        let german = read(&media, 0.0, (0.0, 0.0), &[], "de").await;
        let german_cue = SubtitleCue {
            start: 2.0,
            end: 3.0,
            text: "Zuvor bei der Serie".to_owned(),
        };
        assert_eq!(
            every.cues,
            [
                german_cue.clone(),
                SubtitleCue {
                    start: 5.0,
                    end: 6.5,
                    text: "Previously on the show".to_owned()
                },
            ]
        );
        assert!(every.complete);
        assert_eq!(german.cues, [german_cue]);
        assert!(german.complete);
    }

    /// `ExtractSubtitleCuesAsync_BrokenSidecar_KeepsTheOtherCues`: a sidecar
    /// ffmpeg cannot open, or that cannot be read at all, fails only itself,
    /// and the scan is incomplete.
    #[rstest]
    #[case::garbage("garbage")]
    #[case::empty("empty")]
    #[case::unreadable("unreadable")]
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_keeps_the_other_cues_beside_a_broken_sidecar(#[case] broken: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let media = mux_episode(dir.path()).await;
        let broken_path = dir.path().join("episode.de.srt");
        let garbage: Vec<u8> = (0..4096u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13).to_le_bytes()[0])
            .collect();
        std::fs::write(
            &broken_path,
            if broken == "empty" {
                Vec::new()
            } else {
                garbage
            },
        )
        .unwrap();
        if broken == "unreadable" {
            std::fs::set_permissions(&broken_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let good = dir.path().join("episode.fr.srt");
        std::fs::write(&good, "1\n00:00:08,000 --> 00:00:09,000\nPrecedemment\n").unwrap();
        let sidecars = [broken_path, good].map(|p| p.to_string_lossy().into_owned());
        let scan = read(&media, 0.0, (0.0, 0.0), &sidecars, "").await;
        assert_eq!(
            texts(&scan),
            [
                "Zuvor bei der Serie",
                "Previously on the show",
                "Precedemment"
            ]
        );
        assert!(!scan.complete);
    }

    /// `ExtractSubtitleCuesAsync_UnreadableMediaFile_ReturnsAnIncompleteScan`.
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_an_unreadable_media_file_gives_an_incomplete_scan() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("episode.mkv");
        std::fs::write(&media, "not a media file").unwrap();
        let scan = read(&media.to_string_lossy(), 0.0, (0.0, 0.0), &[], "").await;
        assert_eq!(scan.cues, []);
        assert!(!scan.complete);
    }

    #[rstest]
    #[case(0.0, "0")]
    #[case(10.0, "10")]
    #[case(75.5, "75.5")]
    #[case(1.234_567_89, "1.234568")]
    #[case(27.025, "27.025")]
    fn seconds_format_as_dotnet(#[case] seconds: f64, #[case] text: &str) {
        assert_eq!(format_seconds(seconds), text);
    }
}
