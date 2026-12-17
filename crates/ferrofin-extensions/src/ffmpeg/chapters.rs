//! The chapters embedded in a media file — port of the plugin's
//! `FFmpegService.GetEmbeddedChaptersAsync` and
//! `FFmpegOutputParser.ParseChapters` (intro-skipper `12.0`, `e167e74`
//! PR 1082 and `fe9e4dc` PR 1093), read when `UseEmbeddedChaptersForAnalysis`
//! is on.

use std::time::Duration;

use ferrofin_model::entities_media::ChapterInfo;
use ferrofin_providers::chapter_names::is_time_span;

use super::{ProcessOptions, output};

/// `ChapterProbeMaximumBytes`: ffprobe output past this is unusable.
const MAXIMUM_BYTES: usize = 4 * 1024 * 1024;
/// The probe's timeout (`timeout: 10 * 1000`).
const TIMEOUT: Duration = Duration::from_secs(10);

/// `GetEmbeddedChaptersAsync`: `ffprobe -v error -show_chapters -of json`
/// over `path`, parsed by [`parse_chapters`]. `None` when ffprobe cannot read
/// the file (it fails, times out, prints too much or prints no chapter list),
/// so a file it cannot open is never taken for one without chapters.
pub(super) async fn probe(
    ffprobe: &str,
    path: &str,
    (runtime_ticks, name_format): (i64, &str),
    options: ProcessOptions,
) -> Option<Vec<ChapterInfo>> {
    let args = ["-v", "error", "-show_chapters", "-of", "json", path];
    let redacted = || ferrofin_util::source_url::redact_url(path);
    // A timeout drops the run, whose process dies with it (`kill_on_drop`).
    let out = match tokio::time::timeout(TIMEOUT, output(ffprobe, &args, options)).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            tracing::debug!(%err, path = redacted(), "intro skipper: embedded chapters could not be read");
            return None;
        }
        Err(_) => {
            tracing::debug!(
                path = redacted(),
                "intro skipper: embedded chapter probe timed out"
            );
            return None;
        }
    };
    let truncated = out.stdout.len() > MAXIMUM_BYTES;
    if !out.status.success() || truncated {
        tracing::debug!(
            path = redacted(),
            exit_code = out.status.code(),
            truncated,
            "intro skipper: embedded chapter probe output is unusable"
        );
        return None;
    }
    parse_chapters(&String::from_utf8_lossy(&out.stdout), runtime_ticks, name_format)
        .inspect_err(|err| tracing::debug!(%err, path = redacted(), "intro skipper: embedded chapters could not be read"))
        .ok()
}

/// `ParseChapters`: ffprobe's JSON chapter listing shaped as the server
/// stores a file's chapters, so for a file nothing else changed both chapter
/// sources hold the same list: the start rounded to the millisecond as
/// Jellyfin's `ProbeResultNormalizer.GetChapterInfo` rounds it (to even), a
/// blank title or one `TimeSpan.TryParse` accepts named with `name_format`
/// and the chapter's number in ffprobe's order (`NormalizeChapterNames`),
/// and chapters at or past the runtime dropped (`ChapterManager.SaveChapters`).
/// A chapter whose start is missing, not a string of seconds, negative or not
/// a tick count is dropped too. Sorted by start.
///
/// An error when the output is not JSON or has no top-level `chapters` array:
/// a chapterless file still prints an empty one.
pub(crate) fn parse_chapters(
    raw: &str,
    runtime_ticks: i64,
    name_format: &str,
) -> Result<Vec<ChapterInfo>, String> {
    let document: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let chapters = document
        .get("chapters")
        .and_then(serde_json::Value::as_array)
        .ok_or("ffprobe printed no chapters array")?;
    let mut result = Vec::with_capacity(chapters.len());
    for (index, chapter) in chapters.iter().enumerate() {
        let Some(seconds) = chapter
            .get("start_time")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|s| representable(*s))
        else {
            continue;
        };
        let start_position_ticks = jellyfin_ticks(seconds);
        if start_position_ticks >= runtime_ticks {
            continue;
        }
        let title = chapter
            .get("tags")
            .and_then(|tags| tags.get("title"))
            .and_then(serde_json::Value::as_str);
        let name = match title {
            Some(title) if !title.trim().is_empty() && !is_time_span(title) => title.to_owned(),
            _ => name_format.replace("{0}", &(index + 1).to_string()),
        };
        result.push(ChapterInfo {
            start_position_ticks,
            name: Some(name),
            ..ChapterInfo::default()
        });
    }
    result.sort_by_key(|c| c.start_position_ticks);
    Ok(result)
}

/// `TickConversions.TryFromSeconds`: a finite, non-negative number of seconds
/// whose ticks fit below `long.MaxValue`.
#[allow(clippy::cast_precision_loss)]
fn representable(seconds: f64) -> bool {
    seconds.is_finite() && seconds >= 0.0 && (seconds * 1e7).round() < i64::MAX as f64
}

/// `TimeSpan.FromMilliseconds(Math.Round(TimeSpan.FromSeconds(s).TotalMilliseconds)).Ticks`:
/// the ticks truncated, then rounded to the millisecond, half to even.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn jellyfin_ticks(seconds: f64) -> i64 {
    let ticks = (seconds * 1e7) as i64;
    let milliseconds = (ticks as f64 / 1e4).round_ties_even();
    (milliseconds * 1e4) as i64
}

/// `TestEmbeddedChapters` (intro-skipper `12.0`).
#[cfg(test)]
mod tests {
    use super::*;

    const FORMAT: &str = "Chapter {0}";
    /// 120 s.
    const RUNTIME: i64 = 1_200_000_000;

    fn parsed(raw: &str) -> Vec<(i64, String)> {
        parse_chapters(raw, RUNTIME, FORMAT)
            .unwrap()
            .into_iter()
            .map(|c| (c.start_position_ticks, c.name.unwrap_or_default()))
            .collect()
    }

    /// `ParseChapters_ShapesChaptersAsJellyfinStoresThem`.
    #[test]
    fn chapters_are_shaped_as_jellyfin_stores_them() {
        let raw = r#"{ "chapters": [
            { "start_time": "98.250000", "tags": { "title": "Main" } },
            { "start_time": "90.048625", "tags": { "title": "Opening" } },
            { "start_time": "0.000000" } ] }"#;
        assert_eq!(
            parsed(raw),
            [
                (0, "Chapter 3".to_owned()),
                (900_490_000, "Opening".to_owned()),
                (982_500_000, "Main".to_owned())
            ]
        );
    }

    /// `ParseChapters_RoundsAndNamesAsJellyfinDoes`.
    #[rstest::rstest]
    #[case("1.000500", "Opening", 10_000_000, "Opening")]
    #[case("1.001500", "Opening", 10_020_000, "Opening")]
    #[case("5.000000", "1:23", 50_000_000, "Chapter 1")]
    #[case("5.000000", "12", 50_000_000, "Chapter 1")]
    #[case("5.000000", "  ", 50_000_000, "Chapter 1")]
    fn starts_round_and_titles_name_as_jellyfin_does(
        #[case] start: &str,
        #[case] title: &str,
        #[case] ticks: i64,
        #[case] name: &str,
    ) {
        let raw = format!(
            r#"{{ "chapters": [ {{ "start_time": "{start}", "tags": {{ "title": "{title}" }} }} ] }}"#
        );
        assert_eq!(parsed(&raw), [(ticks, name.to_owned())]);
    }

    /// `ParseChapters_DropsChaptersAtOrPastTheRuntime`.
    #[test]
    fn chapters_at_or_past_the_runtime_are_dropped() {
        let raw = r#"{ "chapters": [
            { "start_time": "0.000000", "tags": { "title": "Episode" } },
            { "start_time": "119.999700", "tags": { "title": "End" } },
            { "start_time": "120.000000", "tags": { "title": "Past" } } ] }"#;
        assert_eq!(parsed(raw), [(0, "Episode".to_owned())]);
    }

    /// `ParseChapters_DropsStartsThatAreNotTickCounts`: the dropped chapters
    /// still count in the numbering.
    #[test]
    fn starts_that_are_not_tick_counts_are_dropped() {
        let raw = r#"{ "chapters": [
            { "start_time": "NaN", "tags": { "title": "NaN" } },
            { "start_time": "1e100", "tags": { "title": "Too late" } },
            { "start_time": "-1.000000", "tags": { "title": "Before start" } },
            { "start_time": 2.0, "tags": { "title": "Not a string" } },
            { "start_time": "15.000000" } ] }"#;
        assert_eq!(parsed(raw), [(150_000_000, "Chapter 5".to_owned())]);
    }

    /// `ParseChapters_RejectsOutputWithoutAChaptersArray` and
    /// `ParseChapters_ReadsAnEmptyChaptersArrayAsNoChapters`.
    #[rstest::rstest]
    #[case("{}")]
    #[case("[]")]
    #[case(r#"{ "chapters": {} }"#)]
    #[case("not json")]
    fn output_without_a_chapters_array_is_unreadable(#[case] raw: &str) {
        assert!(parse_chapters(raw, RUNTIME, FORMAT).is_err());
        assert_eq!(parsed(r#"{ "chapters": [] }"#), []);
    }

    /// `GetEmbeddedChaptersAsync_ReadsTheContainerChapters` and
    /// `…_TellsAFileWithoutChaptersFromAnUnreadableOne`: the JSON the installed
    /// ffprobe prints for a Matroska file's chapters.
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_reads_the_container_chapters() {
        let dir = tempfile::tempdir().unwrap();
        let metadata = dir.path().join("chapters.txt");
        let file = dir.path().join("chapters.mkv");
        std::fs::write(
            &metadata,
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000000\nSTART=0\nEND=1048625\ntitle=Opening\n\
             [CHAPTER]\nTIMEBASE=1/1000000\nSTART=1048625\nEND=1500000\ntitle=Main\n\
             [CHAPTER]\nTIMEBASE=1/1000000\nSTART=1500000\nEND=2000000\n",
        )
        .unwrap();
        let chapterless = dir.path().join("chapterless.mkv");
        for (output, chapters) in [(&file, true), (&chapterless, false)] {
            let mut ffmpeg = tokio::process::Command::new("ffmpeg");
            ffmpeg.args(["-y", "-v", "error", "-f", "lavfi"]);
            ffmpeg.args(["-i", "testsrc2=s=32x32:r=25:d=2"]);
            if chapters {
                ffmpeg.args(["-f", "ffmetadata", "-i"]).arg(&metadata);
                ffmpeg.args(["-map", "0", "-map_chapters", "1"]);
            }
            let made = ffmpeg.args(["-c:v", "ffv1"]).arg(output).status().await;
            assert!(made.unwrap().success());
        }
        let read = |path: std::path::PathBuf| async move {
            probe(
                "ffprobe",
                path.to_str().unwrap(),
                (20_000_000, FORMAT),
                ProcessOptions::default(),
            )
            .await
        };
        let chapters = read(file).await.expect("readable");
        assert_eq!(
            chapters
                .iter()
                .map(|c| (
                    c.start_position_ticks,
                    c.name.as_deref().unwrap_or_default()
                ))
                .collect::<Vec<_>>(),
            [
                (0, "Opening"),
                (10_490_000, "Main"),
                (15_000_000, "Chapter 3")
            ]
        );
        assert_eq!(read(chapterless).await, Some(Vec::new()));
        assert_eq!(read(dir.path().join("missing.mkv")).await, None);
    }
}
