//! Recap and preview detection from subtitles — port of the plugin's
//! `SubtitleAnalyzer`, `SubtitleSidecarFiles.FindTextSources` and the
//! subtitle half of `BaseItemAnalyzerTask.RunAnalyzerChainAsync`
//! (intro-skipper `12.0` at `e29a760`: `e5f447b` PR 1072, `7a9b3b7` PR 1075,
//! `67c224a` PR 1076, `a83b385` PR 1078).
//!
//! With `EnableSubtitleRecapDetection` or `EnableSubtitlePreviewDetection`
//! on, the analyzer runs after the chapter one, so a chapter match outranks a
//! subtitle one, and before the rest of the chain. A recap starts at the
//! first cue matching `SubtitleRecapPattern` inside the recap fingerprint
//! window, and ends at a chapter start or, without one, at the start of a
//! black run of at least 2 s, within the recap duration limits and before an
//! intro that follows the cue. A preview runs from the last cue matching
//! `SubtitlePreviewPattern` in the episode's last `MaximumPreviewDuration`
//! seconds to its end. Neither is adjusted. When no cue matches, the rest of
//! the chain stays eligible. A pattern that is not a valid .NET regular
//! expression leaves every pending episode unresolved, so the mode stays open
//! until it is fixed.
//!
//! Ferrofin keeps no analysis record per episode (12.0's analysed items):
//! the hash an episode's automatic rows carry is the record. So an
//! unresolved episode's rows are kept under a hash no
//! configuration gives ([`UNRESOLVED_HASH`]), served but not taken for an
//! analysis, and a rejected one's standing rows are re-stamped with the
//! current hash, recorded as upstream records the episode.

use std::collections::HashSet;
use std::path::Path;

use fancy_regex::Regex;
use ferrofin_model::intro_skipper::{AnalysisMode as Mode, SegmentSource};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::StoredSegment;
use uuid::Uuid;

use super::black_frame::{MINIMUM_ENDING_BLACK_RUN, first_black_run_start};
use super::engine::{EpisodeState, Item};
use super::{DetectSegmentsTask, IntroSkipperConfig, chapter_analyzer};
use crate::ffmpeg::ProcessError;
use crate::ffmpeg::subtitles::{ExtractRequest, Languages, SubtitleCue, SubtitleScan};

/// The hash an unresolved episode's rows are kept under: never a
/// configuration's, so the next pass analyses the episode again while the
/// rows stay served, as upstream's unwritten per-episode record does.
pub(super) const UNRESOLVED_HASH: &str = "subtitle-unresolved";

/// `SubtitleSidecarFiles.Extensions`.
const SIDECAR_EXTENSIONS: [&str; 8] = ["ass", "idx", "sami", "smi", "ssa", "srt", "sub", "vtt"];

/// What the subtitle analyzer left for the rest of the chain to settle for
/// one mode (`SubtitleOutcome`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SubtitleOutcome {
    /// Nothing to settle: detection did not run, or it wrote or cleared.
    #[default]
    None,
    /// A source could not be read, or the pattern is invalid: the standing
    /// rows stay and the episode is retried.
    Unresolved,
    /// A complete scan matched, but the match was refused or a recap had no
    /// end: the standing rows stay and the episode settles.
    Rejected,
}

/// `SubtitleText`: a cue's text with its markup (`<i>`, `{\an8}`) replaced
/// by spaces and its whitespace collapsed.
fn subtitle_text(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let close = match c {
            '<' => '>',
            '{' => '}',
            _ => {
                plain.push(c);
                continue;
            }
        };
        // `<[^>]*>|\{[^}]*\}`: an unclosed one is text.
        let rest = chars.as_str();
        if let Some(end) = rest.find(close) {
            plain.push(' ');
            chars = rest[end + close.len_utf8()..].chars();
        } else {
            plain.push(c);
        }
    }
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `Matches`: the cue's plain text matches. A match that gives up (the
/// backtracking budget, where upstream's 1 s timeout fires) is none.
fn matches(regex: &Regex, text: &str, item: &str, mode: Mode) -> bool {
    regex.is_match(&subtitle_text(text)).unwrap_or_else(|err| {
        if chapter_analyzer::first_report(&format!("runaway subtitle {}", regex.as_str())) {
            tracing::warn!(%err, ?mode, item, "intro skipper: the subtitle pattern gave up on a cue, which counts as no match; simplify the pattern in the plugin settings");
        } else {
            tracing::debug!(%err, ?mode, item, "intro skipper: subtitle pattern gave up; no match");
        }
        false
    })
}

/// `FindPreview`: from the latest matching cue to the end of the episode,
/// the first such span within the preview duration limits.
fn find_preview(
    cues: &[&SubtitleCue],
    regex: &Regex,
    (name, duration): (&str, f64),
    c: &IntroSkipperConfig,
) -> Option<(f64, f64)> {
    let mut latest_first = cues.to_vec();
    latest_first.sort_by(|a, b| b.start.total_cmp(&a.start));
    latest_first
        .into_iter()
        .filter(|cue| matches(regex, &cue.text, name, Mode::Preview))
        .map(|cue| (cue.start, duration))
        .find(|&(start, end)| {
            // `Segment.Valid` and the duration limits.
            end > 0.0
                && end > start
                && end - start >= f64::from(c.minimum_preview_duration)
                && end - start <= f64::from(c.maximum_preview_duration)
        })
}

/// `CueWindow`: the media seconds a mode's matching cue must start in. A
/// recap starts inside the recap fingerprint window, so a line of dialogue
/// later in the episode never becomes one; a preview runs to the end and must
/// fit `MaximumPreviewDuration`. Extraction reads only this window of the
/// embedded streams, and still every cue a full read finds in it, so the
/// window needs no hash token.
/// The recap window is `GetFingerprintRange(Recap)`, the intro window.
fn cue_window(item: &Item, mode: Mode, c: &IntroSkipperConfig) -> (f64, f64) {
    if mode == Mode::Recap {
        (0.0, item.entry.intro_fingerprint_end)
    } else {
        (
            item.entry.duration - f64::from(c.maximum_preview_duration),
            item.entry.duration,
        )
    }
}

/// Whether `name` is `stem` (case-insensitively, as .NET's
/// `OrdinalIgnoreCase`) followed by a dot and more: a sidecar's name.
fn sidecar_rest<'a>(name: &'a str, stem: &str) -> Option<&'a str> {
    let mut rest = name.chars();
    for expected in stem.chars() {
        let actual = rest.next()?;
        if !actual.to_uppercase().eq(expected.to_uppercase()) {
            return None;
        }
    }
    let rest = rest.as_str();
    rest.starts_with('.').then_some(rest)
}

/// The subtitle files in `folder`, as `FolderListings.List` lists them: files
/// (hidden ones too) with a subtitle extension; none when the folder does not
/// exist.
async fn subtitle_files(folder: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut entries = match tokio::fs::read_dir(folder).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut files = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let subtitle = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            SIDECAR_EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(e))
        });
        if subtitle && !entry.file_type().await?.is_dir() {
            files.push(path);
        }
    }
    Ok(files)
}

/// `SubtitleSidecarFiles.FindTextSources`: the text sidecars in a selected
/// language, in the media file's folder or the item's metadata folder (where
/// the server saves the subtitles it downloads when the library does not save
/// them with the media), ordered by path. A sidecar is named like the media
/// file plus dot-separated segments, matched literally; a `.sub` next to an
/// `.idx` is a `VobSub` image stream. Its language comes from the segments
/// before the extension; one without a language segment is always read.
pub(super) async fn find_text_sources(
    path: &str,
    metadata_folder: Option<&str>,
    languages: &Languages,
) -> std::io::Result<Vec<String>> {
    let media = Path::new(path);
    let Some(stem) = media
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
    else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for folder in [media.parent(), metadata_folder.map(Path::new)]
        .into_iter()
        .flatten()
    {
        for file in subtitle_files(folder).await? {
            let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let full = file.to_string_lossy().into_owned();
            if sidecar_rest(name, stem).is_some() && !full.eq_ignore_ascii_case(path) {
                found.push(full);
            }
        }
    }
    found.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    let without_extension = |p: &str| {
        Path::new(p)
            .with_extension("")
            .to_string_lossy()
            .to_lowercase()
    };
    let extension = |p: &str| {
        Path::new(p)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let vob_sub: HashSet<String> = found
        .iter()
        .filter(|p| extension(p) == "idx")
        .map(|p| without_extension(p))
        .collect();
    Ok(found
        .into_iter()
        .filter(|p| {
            let ext = extension(p);
            ext != "idx" && !(ext == "sub" && vob_sub.contains(&without_extension(p)))
        })
        .filter(|p| {
            // The segments between the media file's name and the extension.
            let name = Path::new(p)
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            languages.includes_sidecar(sidecar_rest(name, stem).unwrap_or_default())
        })
        .collect())
}

impl DetectSegmentsTask {
    /// `SubtitleAnalyzer.AnalyzeMediaFiles`: each item still needing `mode`
    /// gets its cues read around the mode's window, and a recap or preview
    /// from the first match, stored as found under the mode's hash; the
    /// outcome the rest of the chain settles is set on the item. A black
    /// scan that timed out ends the season's pass, as upstream's escaping
    /// `TimeoutException`.
    pub(super) async fn subtitle_analyzer(
        &self,
        items: &mut [Item],
        mode: Mode,
        expression: &str,
        config: &IntroSkipperConfig,
    ) -> Result<(), ServiceError> {
        let pending: Vec<usize> = (0..items.len())
            .filter(|&i| items[i].needs_analysis(mode))
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let regex = match chapter_analyzer::dotnet_regex(expression) {
            Ok(regex) => regex,
            Err(err) => {
                // Unresolved keeps the standing rows and leaves the mode open
                // until the pattern is fixed.
                if chapter_analyzer::first_report(&format!("invalid subtitle {expression}")) {
                    tracing::warn!(%err, ?mode, expression, "intro skipper: invalid subtitle regular expression; subtitle detection waits until it is fixed");
                }
                for i in pending {
                    items[i].set_subtitle_outcome(mode, SubtitleOutcome::Unresolved);
                }
                return Ok(());
            }
        };
        let languages = Languages::parse(&config.subtitle_languages);
        for i in pending {
            let item = &mut items[i];
            let window = cue_window(item, mode, config);
            let scan = self.subtitle_scan(item, window, &languages, config).await;
            let cues: Vec<&SubtitleCue> = scan
                .cues
                .iter()
                .filter(|cue| cue.start >= window.0 && cue.start < window.1)
                .collect();
            let (segment, without_end) = if mode == Mode::Recap {
                self.find_recap(item, &cues, &regex, config).await?
            } else {
                let found = find_preview(
                    &cues,
                    &regex,
                    (&item.entry.name, item.entry.duration),
                    config,
                );
                (found, false)
            };
            let Some((start, end)) = segment else {
                if !scan.complete {
                    item.set_subtitle_outcome(mode, SubtitleOutcome::Unresolved);
                    tracing::debug!(
                        item = item.entry.name,
                        ?mode,
                        "intro skipper: some subtitle sources could not be read and no cue matched; the mode is retried"
                    );
                } else if without_end {
                    // Every retry would find the same cue without an end.
                    item.set_subtitle_outcome(mode, SubtitleOutcome::Rejected);
                }
                // `ClearSubtitleSegmentsAsync` has nothing to do here: a
                // subtitle row this item still holds is stale (an unresolved
                // one's included), and the cleanup after the chain removes it.
                continue;
            };
            let written = self
                .actions
                .update_timestamp(StoredSegment {
                    item_id: item.entry.episode_id,
                    mode,
                    start,
                    end,
                    is_user_provided: false,
                    source: SegmentSource::Subtitle,
                    config_hash: item.config_hash.clone(),
                })
                .await?;
            if written {
                item.set(mode, EpisodeState::Analyzed);
                tracing::trace!(
                    item = item.entry.name,
                    ?mode,
                    start,
                    end,
                    "intro skipper: subtitle segment found"
                );
            }
            // A match from an incomplete scan is kept but retried, since an
            // unread source can hold a better cue; a refused one settles.
            if !scan.complete {
                item.set_subtitle_outcome(mode, SubtitleOutcome::Unresolved);
            } else if !written {
                item.set_subtitle_outcome(mode, SubtitleOutcome::Rejected);
            }
        }
        Ok(())
    }

    /// `ExtractSubtitleCuesAsync` for an item: its embedded streams, listed
    /// once a pass, and its sidecars (the media folder's and the metadata
    /// folder's). Sidecars that cannot be listed leave the scan empty and
    /// incomplete, so the item is retried.
    async fn subtitle_scan(
        &self,
        item: &mut Item,
        window: (f64, f64),
        languages: &Languages,
        config: &IntroSkipperConfig,
    ) -> SubtitleScan {
        let options = config.process_options();
        let entry = &item.entry;
        if item.subtitle_streams.is_none() {
            item.subtitle_streams = self
                .ffmpeg
                .subtitle_streams(&entry.path, languages, options)
                .await;
        }
        let metadata_folder = self
            .paths
            .as_ref()
            .and_then(|paths| paths.item_metadata_folder(entry.episode_id));
        let sidecars = match find_text_sources(&entry.path, metadata_folder.as_deref(), languages)
            .await
        {
            Ok(sidecars) => sidecars,
            Err(err) => {
                tracing::debug!(%err, item = entry.name, "intro skipper: subtitle scan incomplete: a file operation failed");
                return SubtitleScan::default();
            }
        };
        self.ffmpeg
            .subtitle_cues(
                &ExtractRequest {
                    path: &entry.path,
                    duration: entry.duration,
                    window,
                    listing: item.subtitle_streams.as_ref(),
                    sidecars: &sidecars,
                },
                options,
            )
            .await
    }

    /// `FindRecapAsync`: the first matching cue starts the recap; one
    /// without an end settles the item (a later match is another track's
    /// copy of the title card, or dialogue). The recap, and whether a match
    /// had no end.
    async fn find_recap(
        &self,
        item: &Item,
        cues: &[&SubtitleCue],
        regex: &Regex,
        config: &IntroSkipperConfig,
    ) -> Result<(Option<(f64, f64)>, bool), ServiceError> {
        let Some(cue) = cues
            .iter()
            .find(|cue| matches(regex, &cue.text, &item.entry.name, Mode::Recap))
        else {
            return Ok((None, false));
        };
        let Some(end) = self.recap_end(item, cue.start, config).await? else {
            tracing::debug!(
                item = item.entry.name,
                start = cue.start,
                "intro skipper: subtitle recap detected, but no chapter or black run gives it a reliable end"
            );
            return Ok((None, true));
        };
        Ok((Some((cue.start, end)), false))
    }

    /// `FindRecapEndAsync`: a recap that starts at a cue ends between
    /// `MinimumRecapDuration` and `MaximumRecapDuration` after it, and no
    /// later than an intro that follows the cue (the intro start itself is no
    /// end: a cold open often plays between). Inside that range, the first
    /// chapter start, else the start of the first black run of at least 2 s,
    /// from the recap black-frame scan the Chromaprint and black-frame
    /// recaps make (up to their boundary, so the episode is scanned once).
    async fn recap_end(
        &self,
        item: &Item,
        cue_start: f64,
        config: &IntroSkipperConfig,
    ) -> Result<Option<f64>, ServiceError> {
        let entry = &item.entry;
        let intro_after_cue = self
            .actions
            .segments(entry.episode_id)
            .await?
            .iter()
            .filter(|s| s.mode == Mode::Introduction && s.start > cue_start)
            .map(|s| s.start)
            .fold(f64::MAX, f64::min);
        let earliest = cue_start + f64::from(config.minimum_recap_duration);
        let latest = (cue_start + f64::from(config.maximum_recap_duration))
            .min(intro_after_cue)
            .min(entry.duration);
        let chapter_end = item
            .chapters
            .iter()
            .map(|c| chapter_analyzer::seconds(c.start_position_ticks))
            .filter(|start| *start >= earliest && *start <= latest)
            .fold(None, |min: Option<f64>, start| {
                Some(min.map_or(start, |m| m.min(start)))
            });
        if chapter_end.is_some() {
            return Ok(chapter_end);
        }
        let scan_end = self.recap_boundary(entry, config).await?;
        let latest_run = latest.min(scan_end);
        if latest_run < earliest {
            return Ok(None);
        }
        let frames = match self
            .black_frames(entry, Mode::Recap, (0.0, scan_end), config)
            .await
        {
            Ok(frames) => frames,
            Err(err @ ProcessError::TimedOut(_)) => return Err(ServiceError::backend_source(err)),
            Err(err) => {
                tracing::debug!(%err, item = entry.name, "intro skipper: recap black frames failed");
                Vec::new()
            }
        };
        Ok(first_black_run_start(
            &frames,
            MINIMUM_ENDING_BLACK_RUN,
            earliest,
            latest_run,
        ))
    }

    /// The subtitle half of `RunAnalyzerChainAsync` after the chain, over the
    /// items subtitle detection took (`subtitle_items`): those it left
    /// nothing to settle lose their stale rows; an unresolved one fails, so
    /// it is retried; a rejected one nothing else analysed settles with its
    /// standing rows, re-stamped with `hash` (Ferrofin's record of it).
    /// Whether the cleanup deleted any row, so the season republishes (12.0's
    /// store mirrors it into the published segments).
    pub(super) async fn settle_subtitle_outcomes(
        &self,
        items: &mut [Item],
        subtitle_items: &[usize],
        mode: Mode,
        hash: &str,
    ) -> Result<bool, ServiceError> {
        let clean: Vec<Uuid> = subtitle_items
            .iter()
            .map(|&i| &items[i])
            .filter(|i| {
                i.get(mode) != EpisodeState::AnalysisFailed
                    && i.subtitle_outcome(mode) == SubtitleOutcome::None
            })
            .map(|i| i.entry.episode_id)
            .collect();
        let cleaned = self
            .actions
            .clean_stale_automatic(&clean, mode, hash)
            .await?
            > 0;
        for &i in subtitle_items {
            let item = &mut items[i];
            match item.subtitle_outcome(mode) {
                SubtitleOutcome::Unresolved => item.set(mode, EpisodeState::AnalysisFailed),
                SubtitleOutcome::Rejected if item.get(mode) == EpisodeState::NotAnalyzed => {
                    item.set(mode, EpisodeState::Analyzed);
                    let id = item.entry.episode_id;
                    let stale: HashSet<String> = self
                        .actions
                        .segments(id)
                        .await?
                        .into_iter()
                        .filter(|s| {
                            // A restored row keeps no hash, so the stale cleanup keeps it.
                            s.mode == mode
                                && !s.is_user_provided
                                && !s.config_hash.is_empty()
                                && s.config_hash != hash
                        })
                        .map(|s| s.config_hash)
                        .collect();
                    for previous in stale {
                        self.actions
                            .restamp_analysis(None, mode, &[id], &previous, hash)
                            .await?;
                    }
                }
                _ => {}
            }
        }
        Ok(cleaned)
    }

    /// The rows an unresolved item still holds under `hash` (a match from an
    /// incomplete scan, or what a later analyzer or the preview derive wrote)
    /// are kept served but unrecorded ([`UNRESOLVED_HASH`]), so the next pass
    /// analyses the item again.
    pub(super) async fn unrecord_unresolved(
        &self,
        items: &[Item],
        subtitle_items: &[usize],
        mode: Mode,
        hash: &str,
    ) -> Result<(), ServiceError> {
        let unresolved: Vec<Uuid> = subtitle_items
            .iter()
            .map(|&i| &items[i])
            .filter(|i| {
                i.subtitle_outcome(mode) == SubtitleOutcome::Unresolved
                    && i.get(mode) == EpisodeState::AnalysisFailed
            })
            .map(|i| i.entry.episode_id)
            .collect();
        if unresolved.is_empty() {
            return Ok(());
        }
        self.actions
            .restamp_analysis(None, mode, &unresolved, hash, UNRESOLVED_HASH)
            .await
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // whole and recorded seconds
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use ferrofin_model::entities_media::ChapterInfo;
    use rstest::rstest;

    use super::*;
    use crate::ffmpeg::subtitles::SubtitleScan;
    use crate::ffmpeg::{BlackFrame, FakeFfmpeg};
    use crate::intro_skipper::queue::{Category, QueuedEpisode};
    use crate::intro_skipper::tests::{TWO_EPISODES, harness};

    /// The analyzer as the chain runs it: only while the mode's subtitle
    /// detection is active (`ActiveSubtitlePattern`, the setting's here).
    async fn analyze(
        task: &DetectSegmentsTask,
        items: &mut [Item],
        mode: Mode,
        config: &IntroSkipperConfig,
    ) -> Result<(), ServiceError> {
        match config.active_subtitle_pattern(mode, None) {
            Some(expression) => {
                task.subtitle_analyzer(items, mode, expression, config)
                    .await
            }
            None => Ok(()),
        }
    }

    const PATH: &str = "/nonexistent/episode.mkv";
    const ID: Uuid = Uuid::from_u128(0x5b);

    fn entry(duration: f64, intro_fingerprint_end: f64) -> QueuedEpisode {
        QueuedEpisode {
            series_name: "Show".to_owned(),
            season_number: 1,
            series_id: Uuid::nil(),
            season_id: Uuid::nil(),
            episode_number: 1,
            episode_id: ID,
            name: "episode".to_owned(),
            category: Category::Episode,
            is_excluded: false,
            path: PATH.to_owned(),
            duration,
            date_added: None,
            intro_fingerprint_end,
            credits_fingerprint_start: 0.0,
            credits_fingerprint_end: 0.0,
        }
    }

    fn cue(start: f64, end: f64, text: &str) -> SubtitleCue {
        SubtitleCue {
            start,
            end,
            text: text.to_owned(),
        }
    }

    /// The item, with chapters starting at `chapters` seconds and the hash
    /// the analysis writes under.
    fn item(duration: f64, intro_fingerprint_end: f64, chapters: &[f64]) -> Item {
        let mut item = Item::new(entry(duration, intro_fingerprint_end));
        item.chapters = chapters
            .iter()
            .map(|seconds| ChapterInfo {
                #[allow(clippy::cast_possible_truncation)]
                start_position_ticks: (seconds * 10_000_000.0).round() as i64,
                name: Some("Chapter".to_owned()),
                ..ChapterInfo::default()
            })
            .collect();
        "subtitle".clone_into(&mut item.config_hash);
        item
    }

    /// The analyzer over a fake ffmpeg whose scan of [`PATH`] is `scan`.
    async fn analyzer(
        scan: SubtitleScan,
        range_frames: Option<Vec<BlackFrame>>,
    ) -> (DetectSegmentsTask, Arc<FakeFfmpeg>, impl Sized) {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let ffmpeg = Arc::new(FakeFfmpeg {
            subtitles: HashMap::from([(PATH.to_owned(), scan)]),
            range_frames,
            ..FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as _,
            ..h.task.clone()
        };
        (task, ffmpeg, h)
    }

    async fn stored(task: &DetectSegmentsTask, mode: Mode) -> Vec<(f64, f64, String)> {
        task.actions
            .segments(ID)
            .await
            .expect("segments")
            .into_iter()
            .filter(|s| s.mode == mode)
            .map(|s| (s.start, s.end, s.config_hash))
            .collect()
    }

    fn complete(cues: Vec<SubtitleCue>) -> SubtitleScan {
        SubtitleScan {
            cues,
            complete: true,
        }
    }

    fn recap_config() -> IntroSkipperConfig {
        IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            minimum_recap_duration: 5,
            maximum_recap_duration: 120,
            ..IntroSkipperConfig::default()
        }
    }

    /// `DefaultRecapPattern_MatchesOnlyCuesThatIntroduceARecap`: a matching
    /// cue at 10 s starts a recap that ends at the chapter at 60 s. Apart from
    /// English, Italian, Chinese and Korean, a wording must open the cue; the
    /// Korean one must close it.
    #[rstest]
    #[case("[Narrator] Previously on the story", true)]
    #[case("Previously onThe Story...", true)]
    #[case("<i>ZUVOR BEI X</i>", true)]
    #[case("Zuletzt bei X:", true)]
    #[case("WAS BISHER GESCHAH", true)]
    #[case("BISHER BEI X", true)]
    #[case("ANTERIORMENTE, EN X...", true)]
    #[case("ANTERIORMENTE EN", true)]
    #[case("ANTERIORMENTE…", true)]
    #[case("PREVIAMENTE", true)]
    #[case(r"{\an8}PRÉCÉDEMMENT", true)]
    #[case("PRÉCÉDEMMENT DANS X", true)]
    #[case("ANTERIORMENTE EM X", true)]
    #[case("NELL'EPISODIO PRECEDENTE", true)]
    #[case("NEGLI EPISODI PRECEDENTI", true)]
    #[case("WAT VOORAFGING", true)]
    #[case("前回までは…", true)]
    #[case("【X】前情提要", true)]
    #[case("X 지난 이야기", true)]
    #[case("comme je l'ai dit précédemment", false)]
    #[case("Wie war's bisher bei euch?", false)]
    #[case("As I said previously, on Monday", false)]
    #[case("それは前回までは知らなかった", false)]
    #[case("지난 이야기는 그만하자", false)]
    #[tokio::test]
    async fn the_default_recap_pattern_matches_only_cues_that_introduce_a_recap(
        #[case] text: &str,
        #[case] matches: bool,
    ) {
        let (task, _, _h) = analyzer(complete(vec![cue(10.0, 13.0, text)]), None).await;
        let mut items = [item(120.0, 120.0, &[60.0])];
        analyze(&task, &mut items, Mode::Recap, &recap_config())
            .await
            .expect("analyse");
        let expected: Vec<(f64, f64, String)> = if matches {
            vec![(10.0, 60.0, "subtitle".to_owned())]
        } else {
            Vec::new()
        };
        assert_eq!(stored(&task, Mode::Recap).await, expected);
        assert_eq!(items[0].needs_analysis(Mode::Recap), !matches);
    }

    /// `RecapSubtitle_WithoutAnIntroAfterTheCue_EndsAtTheNextChapterInsideTheRecapWindow`:
    /// a chapter after the cue ends the recap whether the intro came first or
    /// there is none; a cue after the recap window is dialogue.
    #[rstest]
    #[case(true, 120.0, true)]
    #[case(false, 120.0, true)]
    #[case(true, 25.0, false)]
    #[tokio::test]
    async fn a_subtitle_recap_ends_at_the_next_chapter_inside_the_recap_window(
        #[case] intro_first: bool,
        #[case] intro_fingerprint_end: f64,
        #[case] detected: bool,
    ) {
        let (task, _, _h) = analyzer(
            complete(vec![cue(30.0, 33.0, "Previously on the story")]),
            None,
        )
        .await;
        if intro_first {
            task.actions
                .update_timestamp(StoredSegment {
                    item_id: ID,
                    mode: Mode::Introduction,
                    start: 0.0,
                    end: 20.0,
                    is_user_provided: true,
                    source: SegmentSource::User,
                    config_hash: String::new(),
                })
                .await
                .expect("intro");
        }
        let mut items = [item(120.0, intro_fingerprint_end, &[40.0])];
        analyze(&task, &mut items, Mode::Recap, &recap_config())
            .await
            .expect("analyse");
        let expected: Vec<(f64, f64, String)> = if detected {
            vec![(30.0, 40.0, "subtitle".to_owned())]
        } else {
            Vec::new()
        };
        assert_eq!(stored(&task, Mode::Recap).await, expected);
    }

    /// Upstream's `ScanFrames`: every frame of `[0, end)` at 23.976 fps,
    /// fully black inside a run (a start frame and a frame count) and not at
    /// all elsewhere.
    fn scan_frames(end: f64, runs: &[(i64, i64)]) -> Vec<BlackFrame> {
        const INTERVAL: f64 = 1001.0 / 24000.0;
        #[allow(clippy::cast_possible_truncation)]
        let count = (end / INTERVAL) as i64;
        (0..count)
            .map(|frame| BlackFrame {
                percentage: if runs.iter().any(|(s, n)| frame >= *s && frame < s + n) {
                    100
                } else {
                    0
                },
                #[allow(clippy::cast_precision_loss)]
                time: frame as f64 * INTERVAL,
                frame,
            })
            .collect()
    }

    /// `RecapSubtitle_EndsAtTheFirstChapterElseTheFirstLongBlackRun`: a
    /// recap at a cue at 10 s ends between 15 s and `MaximumRecapDuration`
    /// after it, before an intro that follows: at the first chapter start in
    /// that range, else at the first black run of at least 2 s starting in it
    /// (48 frames last 2.002 s, 47 frames 1.96 s). The black scan covers the
    /// recap scan's range, up to the intro or `MaximumRecapDetectionDuration`.
    /// With no end, the match is rejected.
    #[rstest]
    // A chapter before an earlier run; one before 25 s is too early.
    #[case(&[20.0, 45.0], &[(720, 72)], 0.0, 120, 45.0, 0.0)]
    // A run before 25 s, a 1 s run, a 3 s run.
    #[case(&[], &[(480, 72), (720, 24), (1440, 72)], 0.0, 120, 60.06, 120.0)]
    // 48 frames.
    #[case(&[], &[(960, 48)], 0.0, 120, 40.04, 120.0)]
    // 47 frames are too short.
    #[case(&[], &[(960, 47), (1680, 72)], 0.0, 120, 70.07, 120.0)]
    // The intro at 50 s comes first, and is no end itself.
    #[case(&[55.0], &[(1440, 72)], 50.0, 120, 0.0, 50.0)]
    // MaximumRecapDuration ends the range at 50 s.
    #[case(&[55.0], &[(1440, 72)], 0.0, 40, 0.0, 120.0)]
    #[tokio::test]
    async fn a_subtitle_recap_ends_at_the_first_chapter_else_the_first_long_black_run(
        #[case] chapters: &[f64],
        #[case] runs: &[(i64, i64)],
        #[case] intro_start: f64,
        #[case] maximum_recap_duration: i32,
        #[case] expected_end: f64,
        #[case] expected_scan_end: f64,
    ) {
        let scan_end = if intro_start > 0.0 {
            intro_start
        } else {
            120.0
        };
        let (task, ffmpeg, _h) = analyzer(
            complete(vec![cue(10.0, 13.0, "Previously on the story")]),
            Some(scan_frames(scan_end, runs)),
        )
        .await;
        if intro_start > 0.0 {
            task.actions
                .update_timestamp(StoredSegment {
                    item_id: ID,
                    mode: Mode::Introduction,
                    start: intro_start,
                    end: intro_start + 30.0,
                    is_user_provided: true,
                    source: SegmentSource::User,
                    config_hash: String::new(),
                })
                .await
                .expect("intro");
        }
        let config = IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            maximum_recap_duration,
            ..IntroSkipperConfig::default()
        };
        let mut items = [item(300.0, 120.0, chapters)];
        analyze(&task, &mut items, Mode::Recap, &config)
            .await
            .expect("analyse");
        let recap: Vec<(f64, f64)> = stored(&task, Mode::Recap)
            .await
            .into_iter()
            .map(|(start, end, _)| (start, (end * 100.0).round() / 100.0))
            .collect();
        if expected_end > 0.0 {
            assert_eq!(recap, [(10.0, expected_end)]);
            assert_eq!(
                items[0].subtitle_outcome(Mode::Recap),
                SubtitleOutcome::None
            );
        } else {
            assert_eq!(recap, []);
            assert_eq!(
                items[0].subtitle_outcome(Mode::Recap),
                SubtitleOutcome::Rejected
            );
        }
        let scans: Vec<(f64, f64)> = ffmpeg
            .log
            .lock()
            .expect("log")
            .iter()
            .filter(|call| call.0 == "blackframe")
            .map(|call| (call.2, call.3))
            .collect();
        let expected_scans: Vec<(f64, f64)> = if expected_scan_end > 0.0 {
            vec![(0.0, expected_scan_end)]
        } else {
            Vec::new()
        };
        assert_eq!(scans, expected_scans);
    }

    /// `DefaultPreviewPattern_MatchesOnlyCuesThatIntroduceAPreview`: "next
    /// time" only opens a cue, after at most a speaker label.
    #[rstest]
    #[case("Now the preview", true)]
    #[case("<i>Next time:</i> The Long Road", true)]
    #[case("NARRATOR: Next time on the story", true)]
    #[case("[Narrator] Next time on the story", true)]
    #[case("I'll bring the map next time.", false)]
    #[tokio::test]
    async fn the_default_preview_pattern_matches_only_cues_that_introduce_a_preview(
        #[case] text: &str,
        #[case] matches: bool,
    ) {
        let (task, _, _h) = analyzer(complete(vec![cue(100.0, 103.0, text)]), None).await;
        let config = IntroSkipperConfig {
            enable_subtitle_preview_detection: true,
            minimum_preview_duration: 5,
            ..IntroSkipperConfig::default()
        };
        let mut items = [item(180.0, 45.0, &[])];
        analyze(&task, &mut items, Mode::Preview, &config)
            .await
            .expect("analyse");
        let expected: Vec<(f64, f64, String)> = if matches {
            vec![(100.0, 180.0, "subtitle".to_owned())]
        } else {
            Vec::new()
        };
        assert_eq!(stored(&task, Mode::Preview).await, expected);
    }

    /// `IncompleteSubtitleScanWithoutMatch_PreservesSubtitleRowAndRemainsRetryable`.
    #[tokio::test]
    async fn an_incomplete_scan_without_a_match_keeps_the_row_and_stays_retryable() {
        let (task, _, _h) = analyzer(
            SubtitleScan {
                cues: vec![cue(100.0, 103.0, "Ordinary dialogue")],
                complete: false,
            },
            None,
        )
        .await;
        task.actions
            .update_timestamp(StoredSegment {
                item_id: ID,
                mode: Mode::Preview,
                start: 100.0,
                end: 180.0,
                is_user_provided: false,
                source: SegmentSource::Subtitle,
                config_hash: "previous-config".to_owned(),
            })
            .await
            .expect("row");
        let config = IntroSkipperConfig {
            enable_subtitle_preview_detection: true,
            ..IntroSkipperConfig::default()
        };
        let mut items = [item(180.0, 45.0, &[])];
        analyze(&task, &mut items, Mode::Preview, &config)
            .await
            .expect("analyse");
        assert_eq!(
            stored(&task, Mode::Preview).await,
            [(100.0, 180.0, "previous-config".to_owned())]
        );
        assert_eq!(
            items[0].subtitle_outcome(Mode::Preview),
            SubtitleOutcome::Unresolved
        );
        assert_ne!(items[0].get(Mode::Preview), EpisodeState::Analyzed);
    }

    /// `PreviewSubtitle_RejectsCandidateLongerThanMaximum`.
    #[tokio::test]
    async fn a_preview_longer_than_the_maximum_is_no_preview() {
        let (task, _, _h) = analyzer(
            complete(vec![cue(100.0, 103.0, "Here's the preview")]),
            None,
        )
        .await;
        let config = IntroSkipperConfig {
            enable_subtitle_preview_detection: true,
            minimum_preview_duration: 5,
            maximum_preview_duration: 60,
            ..IntroSkipperConfig::default()
        };
        let mut items = [item(180.0, 45.0, &[])];
        analyze(&task, &mut items, Mode::Preview, &config)
            .await
            .expect("analyse");
        assert_eq!(stored(&task, Mode::Preview).await, []);
        assert_ne!(items[0].get(Mode::Preview), EpisodeState::Analyzed);
    }

    /// `DisabledSubtitleModeDoesNotReadSubtitles`, and an invalid pattern
    /// leaves every pending item unresolved without reading.
    #[rstest]
    #[case(IntroSkipperConfig::default(), SubtitleOutcome::None)]
    #[case(
        IntroSkipperConfig {
            enable_subtitle_preview_detection: true,
            subtitle_preview_pattern: "(unclosed".to_owned(),
            ..IntroSkipperConfig::default()
        },
        SubtitleOutcome::Unresolved
    )]
    #[tokio::test]
    async fn no_subtitles_are_read_without_an_active_valid_pattern(
        #[case] config: IntroSkipperConfig,
        #[case] outcome: SubtitleOutcome,
    ) {
        let (task, ffmpeg, _h) = analyzer(
            complete(vec![cue(100.0, 103.0, "Here's the preview")]),
            None,
        )
        .await;
        let mut items = [item(180.0, 45.0, &[])];
        analyze(&task, &mut items, Mode::Preview, &config)
            .await
            .expect("analyse");
        assert!(ffmpeg.log.lock().expect("log").is_empty());
        assert_eq!(items[0].subtitle_outcome(Mode::Preview), outcome);
    }

    /// Each mode reads its own window: the recap fingerprint window, the
    /// last `MaximumPreviewDuration` seconds; a cue outside it is not one.
    #[rstest]
    #[case(Mode::Recap, (0.0, 75.0))]
    #[case(Mode::Preview, (180.0, 300.0))]
    #[tokio::test]
    async fn each_mode_reads_its_window(#[case] mode: Mode, #[case] window: (f64, f64)) {
        let (task, ffmpeg, _h) = analyzer(
            complete(vec![
                cue(20.0, 22.0, "Previously on the show"),
                cue(150.0, 152.0, "Previously on the show"),
                cue(250.0, 252.0, "Next time on the show"),
            ]),
            None,
        )
        .await;
        let config = IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            enable_subtitle_preview_detection: true,
            ..IntroSkipperConfig::default()
        };
        let mut items = [item(300.0, 75.0, &[70.0])];
        analyze(&task, &mut items, mode, &config)
            .await
            .expect("analyse");
        let reads: Vec<(f64, f64)> = ffmpeg
            .log
            .lock()
            .expect("log")
            .iter()
            .filter(|call| call.0 == "subtitles")
            .map(|call| (call.2, call.3))
            .collect();
        assert_eq!(reads, [window]);
        let expected = if mode == Mode::Recap {
            (20.0, 70.0)
        } else {
            (250.0, 300.0)
        };
        assert_eq!(
            stored(&task, mode)
                .await
                .into_iter()
                .map(|(s, e, _)| (s, e))
                .collect::<Vec<_>>(),
            [expected]
        );
    }

    /// `AnalyzeMediaFiles_EndsASubtitleRecapAtTheBlackRunFfmpegReports`: a
    /// generated episode with a recap cue at 5 s, a 1 s black run at 30 s,
    /// too short, and a 3 s run at 40 s; and
    /// `AnalyzeMediaFiles_FindsTheCueInsideTheWindowItReads` through the
    /// sidecar beside it.
    #[rstest]
    #[case::embedded(false)]
    #[case::sidecar(true)]
    #[tokio::test]
    #[ignore = "needs ffmpeg and ffprobe"]
    async fn real_ffmpeg_ends_a_subtitle_recap_at_the_black_run_ffmpeg_reports(
        #[case] sidecar: bool,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        let subtitles = dir.path().join(if sidecar {
            "black.en.srt"
        } else {
            "english.srt"
        });
        std::fs::write(
            &subtitles,
            "1\n00:00:05,000 --> 00:00:07,000\nPreviously on the show\n",
        )
        .expect("srt");
        let media = dir.path().join("black.mkv");
        let color =
            |c: &str, d: u32, label: &str| format!("color=c={c}:s=64x36:r=24:d={d}[{label}];");
        let graph = format!(
            "{}{}{}{}{}[a][b][c][d][e]concat=n=5",
            color("gray", 30, "a"),
            color("black", 1, "b"),
            color("gray", 9, "c"),
            color("black", 3, "d"),
            color("gray", 17, "e")
        );
        let mut command = tokio::process::Command::new("ffmpeg");
        command.args(["-y", "-v", "error", "-f", "lavfi", "-i", &graph]);
        if !sidecar {
            command.arg("-i").arg(&subtitles);
            command.args(["-map", "0:v", "-map", "1", "-c:s", "srt"]);
        }
        let made = command
            .args(["-c:v", "mpeg4", "-q:v", "2"])
            .arg(&media)
            .status()
            .await
            .expect("ffmpeg");
        assert!(made.success());
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let task = DetectSegmentsTask {
            ffmpeg: Arc::new(crate::ffmpeg::Ffmpeg::new("ffmpeg", "ffprobe")),
            ..h.task.clone()
        };
        let mut episode = entry(60.0, 60.0);
        episode.path = media.to_string_lossy().into_owned();
        let mut items = [Item::new(episode)];
        "subtitle".clone_into(&mut items[0].config_hash);
        let config = IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            ..IntroSkipperConfig::default()
        };
        analyze(&task, &mut items, Mode::Recap, &config)
            .await
            .expect("analyse");
        let recap: Vec<(f64, f64)> = stored(&task, Mode::Recap)
            .await
            .into_iter()
            .map(|(s, e, _)| (s, e))
            .collect();
        assert_eq!(recap, [(5.0, 40.0)]);
        drop(h);
    }

    /// `SubtitleSidecarFiles_ReadOnlySidecarsInSelectedLanguages`.
    #[tokio::test]
    async fn sidecars_are_read_in_the_selected_languages() {
        let dir = tempfile::tempdir().expect("dir");
        let names = [
            "episode.de.srt",
            "episode.Deutsch.srt",
            "episode.en.hi.srt",
            "episode.en.srt",
            "episode.forced.srt",
            "episode.français.srt",
            "episode.French.srt",
            "episode.ger.forced.ass",
            "episode.German.sdh.srt",
            "episode.pt-BR.srt",
            "episode.srt",
            "episode.mkv",
        ];
        for name in names {
            std::fs::write(dir.path().join(name), b"").expect("file");
        }
        let media = dir.path().join("episode.mkv");
        let found = find_text_sources(&media.to_string_lossy(), None, &Languages::parse("deu, pt"))
            .await
            .expect("list");
        let found: Vec<String> = found
            .iter()
            .map(|p| {
                Path::new(p)
                    .file_name()
                    .expect("name")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            found,
            [
                "episode.de.srt",
                "episode.Deutsch.srt",
                "episode.forced.srt",
                "episode.ger.forced.ass",
                "episode.German.sdh.srt",
                "episode.pt-BR.srt",
                "episode.srt",
            ]
        );
    }

    /// `SubtitleSidecarFiles_IgnoreVobSubPairs` and
    /// `SubtitleSidecarFiles_MatchTheMediaNameLiterally`, and the item's
    /// metadata folder is read too.
    #[tokio::test]
    async fn sidecars_skip_vobsub_pairs_and_match_the_name_literally() {
        let dir = tempfile::tempdir().expect("dir");
        let metadata = tempfile::tempdir().expect("metadata");
        for name in [
            "episode*.mkv",
            "episode*.en.srt",
            "episode*.ja.idx",
            "episode*.ja.sub",
            "episode.srt",
            "episode2.en.srt",
        ] {
            std::fs::write(dir.path().join(name), b"").expect("file");
        }
        std::fs::write(metadata.path().join("episode*.fr.srt"), b"").expect("file");
        let media = dir.path().join("episode*.mkv");
        let found = find_text_sources(
            &media.to_string_lossy(),
            Some(&metadata.path().to_string_lossy()),
            &Languages::parse(""),
        )
        .await
        .expect("list");
        let mut expected = vec![
            dir.path()
                .join("episode*.en.srt")
                .to_string_lossy()
                .into_owned(),
            metadata
                .path()
                .join("episode*.fr.srt")
                .to_string_lossy()
                .into_owned(),
        ];
        expected.sort_by_key(|p| p.to_lowercase());
        assert_eq!(found, expected);
    }

    /// `SubtitleText`: markup out, whitespace collapsed, an unclosed tag kept.
    #[rstest]
    #[case("<i>Next time:</i> The Long Road", "Next time: The Long Road")]
    #[case(r"{\an8}PRÉCÉDEMMENT", "PRÉCÉDEMMENT")]
    #[case("  Previously\non\t the  show ", "Previously on the show")]
    #[case("a < b", "a < b")]
    #[case("x{y", "x{y")]
    #[case("<b><i>Hi</i></b>", "Hi")]
    fn subtitle_text_strips_markup(#[case] text: &str, #[case] plain: &str) {
        assert_eq!(subtitle_text(text), plain);
    }

    /// The subtitle patterns match the plain text of a cue as .NET does:
    /// `testdata/subtitle_pattern_oracle.json` (.NET 10.0.14), through
    /// `dotnet_pattern`'s `\b` and `\B` too.
    #[test]
    fn the_patterns_match_as_dotnet_does() {
        #[derive(serde::Deserialize)]
        struct Oracle {
            patterns: HashMap<String, String>,
            texts: Vec<String>,
            matches: HashMap<String, Vec<usize>>,
        }
        let oracle: Oracle =
            serde_json::from_str(include_str!("testdata/subtitle_pattern_oracle.json"))
                .expect("oracle");
        assert!(oracle.texts.len() > 150 && oracle.patterns.len() == 6);
        let mut differ = Vec::new();
        for (key, expression) in &oracle.patterns {
            let regex = chapter_analyzer::dotnet_regex(expression).expect("valid");
            for (index, text) in oracle.texts.iter().enumerate() {
                let dotnet = oracle.matches[key].contains(&index);
                if matches(&regex, text, "oracle", Mode::Recap) != dotnet {
                    differ.push((key.as_str(), text.as_str()));
                }
            }
        }
        assert!(differ.is_empty(), "{differ:?}");
    }

    #[rstest]
    #[case("Episode.en.srt", "Episode", Some(".en.srt"))]
    #[case("episode.EN.srt", "Episode", Some(".EN.srt"))]
    #[case("Episode2.en.srt", "Episode", None)]
    #[case("Episode", "Episode", None)]
    #[case("Epi", "Episode", None)]
    fn sidecar_names_match_the_media_name_literally(
        #[case] name: &str,
        #[case] stem: &str,
        #[case] rest: Option<&str>,
    ) {
        assert_eq!(sidecar_rest(name, stem), rest);
    }
}
