//! Recap and preview detection from subtitles — port of the plugin's
//! `SubtitleAnalyzer`, `SubtitleSidecarFiles` (`FindTextSources`,
//! `FileVersion`, `FolderListings`), the subtitle half of
//! `BaseItemAnalyzerTask.RunAnalyzerChainAsync` and its
//! `RunSubtitleOnlyAnalysisAsync` (intro-skipper `12.0` at `e29a760`:
//! `e5f447b` PR 1072, `7a9b3b7` PR 1075, `67c224a` PR 1076, `a83b385` PR
//! 1078).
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

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use fancy_regex::Regex;
use ferrofin_model::intro_skipper::AnalyzerAction;
use ferrofin_model::intro_skipper::{AnalysisMode as Mode, SegmentSource};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::{ItemRows, SegmentChange, StoredSegment};
use sha2::{Digest as _, Sha256};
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

/// A file with a subtitle extension, as a folder listing reports it
/// (`SidecarFile`): its path, length and last write time in .NET ticks.
#[derive(Debug, Clone)]
struct SidecarFile {
    path: String,
    length: u64,
    write_ticks: i64,
}

/// `SubtitleSidecarFiles.FolderListings`: the folder listings one
/// verification pass shares. A season's episodes usually share a folder,
/// which is then listed once rather than once per episode (round trips on a
/// network share); a file written after its folder was listed counts from
/// the next pass. A listing that failed is listed again when next asked for.
#[derive(Debug, Default)]
pub(super) struct FolderListings(HashMap<std::path::PathBuf, Vec<SidecarFile>>);

impl FolderListings {
    /// `List`: the subtitle files in `folder`, listed on first use: files
    /// (hidden ones too) with a subtitle extension, with one `stat` each;
    /// none when the folder does not exist.
    async fn list(&mut self, folder: &Path) -> std::io::Result<&[SidecarFile]> {
        if !self.0.contains_key(folder) {
            let files = subtitle_files(folder).await?;
            self.0.insert(folder.to_path_buf(), files);
        }
        Ok(self.0.get(folder).map_or(&[], Vec::as_slice))
    }
}

async fn subtitle_files(folder: &Path) -> std::io::Result<Vec<SidecarFile>> {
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
        if !subtitle {
            continue;
        }
        let metadata = entry.metadata().await?;
        if !metadata.is_dir() {
            files.push(SidecarFile {
                path: path.to_string_lossy().into_owned(),
                length: metadata.len(),
                write_ticks: metadata
                    .modified()
                    .map_or(0, ferrofin_util::ticks::from_system_time),
            });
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
    let mut listings = FolderListings::default();
    let files = find_text_files(path, metadata_folder, languages, &mut listings).await?;
    Ok(files.into_iter().map(|file| file.path).collect())
}

/// `SubtitleSidecarFiles.FileVersion`: the item's `media` version combined
/// with the names, lengths and write times of the sidecars
/// [`find_text_sources`] reads (the SHA-256 of their signature, its first
/// eight bytes as a little-endian integer), so adding, rewriting or removing
/// a sidecar subtitle detection reads changes it, and so does a replaced
/// media file; one in an unselected language or a `VobSub` pair never does.
/// The media version unchanged when it reads none. The folders are listed
/// through `listings`.
pub(super) async fn file_version(
    (path, metadata_folder): (&str, Option<&str>),
    media: Option<i64>,
    languages: &Languages,
    listings: &mut FolderListings,
) -> std::io::Result<Option<i64>> {
    let files = find_text_files(path, metadata_folder, languages, listings).await?;
    if files.is_empty() {
        return Ok(media);
    }
    let mut signature = media.map_or_else(String::new, |v| v.to_string());
    signature.push('\n');
    for file in &files {
        let name = Path::new(&file.path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let _ = writeln!(signature, "{name}|{}|{}", file.length, file.write_ticks);
    }
    let digest = Sha256::digest(signature.as_bytes());
    let mut first = [0; 8];
    first.copy_from_slice(&digest[..8]);
    Ok(Some(i64::from_le_bytes(first)))
}

/// `FindTextFiles`: [`find_text_sources`] with each file's length and write
/// time.
async fn find_text_files(
    path: &str,
    metadata_folder: Option<&str>,
    languages: &Languages,
    listings: &mut FolderListings,
) -> std::io::Result<Vec<SidecarFile>> {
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
        for file in listings.list(folder).await? {
            let Some(name) = Path::new(&file.path).file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if sidecar_rest(name, stem).is_some() && !file.path.eq_ignore_ascii_case(path) {
                found.push(file.clone());
            }
        }
    }
    // `OrdinalIgnoreCase`, which compares upper-cased characters, then
    // `Ordinal`.
    found.sort_by(|a, b| {
        a.path
            .to_uppercase()
            .cmp(&b.path.to_uppercase())
            .then_with(|| a.path.cmp(&b.path))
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
        .filter(|f| extension(&f.path) == "idx")
        .map(|f| without_extension(&f.path))
        .collect();
    Ok(found
        .into_iter()
        .filter(|f| {
            let ext = extension(&f.path);
            ext != "idx" && !(ext == "sub" && vob_sub.contains(&without_extension(&f.path)))
        })
        .filter(|f| {
            // The segments between the media file's name and the extension.
            let name = Path::new(&f.path)
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            languages.includes_sidecar(sidecar_rest(name, stem).unwrap_or_default())
        })
        .collect())
}

impl DetectSegmentsTask {
    /// `SubtitleAnalyzer.AnalyzeMediaFiles`: each item of `selected` still
    /// needing `mode` gets its cues read around the mode's window, and a
    /// recap or preview from the first match, stored as found under the
    /// mode's hash; a complete scan without one deletes the item's subtitle
    /// rows of the mode (`ClearSubtitleSegmentsAsync`); the outcome the rest
    /// of the chain settles is set on the item. Whether a row was deleted, so
    /// the season is published. A black scan that timed out ends the
    /// season's pass, as upstream's escaping `TimeoutException`.
    pub(super) async fn subtitle_analyzer(
        &self,
        (items, selected): (&mut [Item], &[usize]),
        mode: Mode,
        expression: &str,
        config: &IntroSkipperConfig,
    ) -> Result<bool, ServiceError> {
        let pending: Vec<usize> = selected
            .iter()
            .copied()
            .filter(|&i| items[i].needs_analysis(mode))
            .collect();
        if pending.is_empty() {
            return Ok(false);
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
                return Ok(false);
            }
        };
        let mut cleared = false;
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
                } else {
                    // Before the rest of the chain: a subtitle row standing
                    // under the current hash (one a settled reset kept)
                    // would outrank what it finds.
                    let id = item.entry.episode_id;
                    cleared |= self.clear_subtitle_segments(id, mode).await?;
                }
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
        Ok(cleared)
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
                    self.restamp_standing(item.entry.episode_id, mode, hash)
                        .await?;
                }
                _ => {}
            }
        }
        Ok(cleaned)
    }

    /// Re-stamps the item's standing automatic rows of `mode` with `hash`,
    /// Ferrofin's record of a settled item (the module docs). A restored row
    /// keeps no hash, so the stale cleanup keeps it.
    async fn restamp_standing(&self, id: Uuid, mode: Mode, hash: &str) -> Result<(), ServiceError> {
        let stale: HashSet<String> = self
            .actions
            .segments(id)
            .await?
            .into_iter()
            .filter(|s| {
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
        Ok(())
    }

    /// Deletes the item's subtitle rows of `mode`, every other analyzer's
    /// and the tombstones kept (`ClearSubtitleSegmentsAsync`); whether any
    /// went, so the item is published again.
    async fn clear_subtitle_segments(&self, id: Uuid, mode: Mode) -> Result<bool, ServiceError> {
        let plan = |rows: &ItemRows| -> SegmentChange {
            let remove: Vec<StoredSegment> = rows
                .segments
                .iter()
                .filter(|s| {
                    s.mode == mode && !s.is_user_provided && s.source == SegmentSource::Subtitle
                })
                .cloned()
                .collect();
            SegmentChange {
                republish: !remove.is_empty(),
                remove,
                ..SegmentChange::default()
            }
        };
        let seen = self.actions.change_segments(id, &plan).await?;
        Ok(!plan(&seen).remove.is_empty())
    }

    /// `RunSubtitleOnlyAnalysisAsync` (`7a9b3b7` PR 1075, `a83b385` PR 1078):
    /// the `marked` items, whose result stands while only what subtitle
    /// detection reads changed ([`Item::subtitle_only`]), rerun subtitle
    /// detection alone. A chapter result, or a Chromaprint one the season
    /// prefers (its action, or `PreferChromaprint` under the default),
    /// outranks any subtitle match, so the item keeps it and loses its
    /// subtitle rows without a scan; so does an item whose subtitle detection
    /// is off now (`expression` is `None`). An item whose standing result
    /// came from subtitles never ran the analyzers ranked below them, so it
    /// is unmarked and runs the full chain. The rest get the subtitle
    /// analyzer, settled as the chain settles it. The rows a settled item
    /// keeps are re-stamped with `hash` (upstream keeps them under their old
    /// hash, its per-episode record moving on). Whether a row went, and the
    /// items the analyzer took.
    pub(super) async fn subtitle_only(
        &self,
        (items, marked): (&mut [Item], &[usize]),
        (mode, action, hash): (Mode, AnalyzerAction, &str),
        expression: Option<&str>,
        config: &IntroSkipperConfig,
    ) -> Result<(bool, Vec<usize>), ServiceError> {
        let chromaprint_first = mode == Mode::Recap
            && (action == AnalyzerAction::Chromaprint
                || (action == AnalyzerAction::Default && config.prefer_chromaprint));
        let mut changed = false;
        let mut candidates = Vec::new();
        for &i in marked {
            let id = items[i].entry.episode_id;
            let rows: Vec<StoredSegment> = self
                .actions
                .segments(id)
                .await?
                .into_iter()
                .filter(|s| s.mode == mode && !s.is_user_provided)
                .collect();
            let outranks = rows.iter().any(|s| {
                s.source == SegmentSource::Chapter
                    || (chromaprint_first && s.source == SegmentSource::Chromaprint)
            });
            let from_subtitles = rows.iter().any(|s| s.source == SegmentSource::Subtitle);
            if !outranks && from_subtitles {
                items[i].clear_subtitle_only(mode);
            } else if outranks || expression.is_none() {
                if from_subtitles {
                    changed |= self.clear_subtitle_segments(id, mode).await?;
                }
                self.restamp_standing(id, mode, hash).await?;
                let kept = rows.iter().any(|s| s.source != SegmentSource::Subtitle);
                items[i].set(
                    mode,
                    if kept {
                        EpisodeState::Analyzed
                    } else {
                        EpisodeState::NoSegments
                    },
                );
            } else {
                candidates.push(i);
            }
        }
        let Some(expression) = expression.filter(|_| !candidates.is_empty()) else {
            return Ok((changed, candidates));
        };
        changed |= self
            .subtitle_analyzer((items, &candidates), mode, expression, config)
            .await?;
        for &i in &candidates {
            if items[i].subtitle_outcome(mode) == SubtitleOutcome::Unresolved {
                items[i].set(mode, EpisodeState::AnalysisFailed);
            } else if items[i].get(mode) == EpisodeState::NotAnalyzed {
                let id = items[i].entry.episode_id;
                self.restamp_standing(id, mode, hash).await?;
                let standing = self
                    .actions
                    .segments(id)
                    .await?
                    .iter()
                    .any(|s| s.mode == mode);
                items[i].set(
                    mode,
                    if standing {
                        EpisodeState::Analyzed
                    } else {
                        EpisodeState::NoSegments
                    },
                );
            }
        }
        Ok((changed, candidates))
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
    ) -> Result<bool, ServiceError> {
        match config.active_subtitle_pattern(mode, None) {
            Some(expression) => {
                let all: Vec<usize> = (0..items.len()).collect();
                task.subtitle_analyzer((items, &all), mode, expression, config)
                    .await
            }
            None => Ok(false),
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

    /// `ClearSubtitleSegmentsAsync`: a complete scan without a match deletes
    /// the item's subtitle rows of the mode, whatever their hash, before the
    /// rest of the chain runs; another analyzer's row stays, and the item is
    /// left to the rest of the chain.
    #[tokio::test]
    async fn a_complete_scan_without_a_match_clears_the_subtitle_rows() {
        let (task, _, _h) =
            analyzer(complete(vec![cue(100.0, 103.0, "Ordinary dialogue")]), None).await;
        stand(
            &task,
            vec![
                row(
                    Mode::Preview,
                    (100.0, 180.0),
                    SegmentSource::Subtitle,
                    "subtitle",
                ),
                row(
                    Mode::Preview,
                    (150.0, 180.0),
                    SegmentSource::Chromaprint,
                    "subtitle",
                ),
            ],
        )
        .await;
        let config = IntroSkipperConfig {
            enable_subtitle_preview_detection: true,
            ..IntroSkipperConfig::default()
        };
        let mut items = [item(180.0, 45.0, &[])];
        let cleared = analyze(&task, &mut items, Mode::Preview, &config)
            .await
            .expect("analyse");
        assert!(cleared);
        let rows = task.actions.segments(ID).await.expect("rows");
        assert_eq!(
            sources(&rows, Mode::Preview),
            [(SegmentSource::Chromaprint, "subtitle".to_owned())]
        );
        assert_eq!(
            items[0].subtitle_outcome(Mode::Preview),
            SubtitleOutcome::None
        );
        assert_eq!(items[0].get(Mode::Preview), EpisodeState::NotAnalyzed);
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
        expected.sort_by_key(|p| p.to_uppercase());
        assert_eq!(found, expected);
    }

    /// `SubtitleSidecarFiles.FileVersion` for an item without a media
    /// version: pinned from 12.0's signature, computed apart from this code
    /// (two sidecars, by path; their names, lengths and write times).
    #[tokio::test]
    async fn the_sidecar_version_is_pinned() {
        let dir = tempfile::tempdir().expect("dir");
        let y2k = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_hours(10_957 * 24);
        for (name, text, written) in [
            (
                "episode.en.srt",
                "hello",
                y2k + std::time::Duration::from_secs(1),
            ),
            ("episode.de.srt", "hey", y2k),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, text).expect("file");
            std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(written))
                .expect("write time");
        }
        std::fs::write(dir.path().join("episode.mkv"), b"").expect("media");
        let media = dir
            .path()
            .join("episode.mkv")
            .to_string_lossy()
            .into_owned();
        let version = |languages: &str, version: Option<i64>| {
            let media = media.clone();
            let languages = Languages::parse(languages);
            async move {
                let mut listings = FolderListings::default();
                file_version((&media, None), version, &languages, &mut listings)
                    .await
                    .expect("version")
            }
        };
        assert_eq!(version("", None).await, Some(7_723_059_758_386_385_824));
        // The media version is the signature's first line.
        let y2k_ticks = Some(630_822_816_000_000_000);
        assert_eq!(
            version("", y2k_ticks).await,
            Some(-8_937_246_754_753_562_380)
        );
        // A sidecar in an unselected language is never read; with none, the
        // media version stands.
        assert_eq!(version("eng", None).await, Some(-1_929_302_643_914_833_071));
        assert_eq!(version("fra", None).await, None);
        assert_eq!(version("fra", y2k_ticks).await, y2k_ticks);
    }

    /// `SubtitleSidecarFiles_ListEachFolderOncePerPass`: a pass lists each
    /// folder once for every episode in it, so a sidecar written after the
    /// folder was listed changes an episode's version from the next pass;
    /// and one in the item's metadata folder counts.
    #[tokio::test]
    async fn each_folder_is_listed_once_per_pass() {
        let dir = tempfile::tempdir().expect("dir");
        let metadata = tempfile::tempdir().expect("metadata");
        let media = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"").expect("media");
            path.to_string_lossy().into_owned()
        };
        let (first, second) = (media("episode1.mkv"), media("episode2.mkv"));
        let languages = Languages::parse("");
        let mut pass = FolderListings::default();
        let version = async |path: &str, media: i64, pass: &mut FolderListings| {
            file_version((path, None), Some(media), &languages, pass)
                .await
                .expect("version")
        };
        assert_eq!(version(&first, 1, &mut pass).await, Some(1));
        std::fs::write(dir.path().join("episode2.en.srt"), "1\n").expect("sidecar");
        assert_eq!(version(&second, 2, &mut pass).await, Some(2));
        let next = version(&second, 2, &mut FolderListings::default()).await;
        assert_ne!(next, Some(2));
        // Downloaded into the metadata folder.
        std::fs::write(metadata.path().join("episode1.de.srt"), "1\n").expect("sidecar");
        let downloaded = file_version(
            (&first, Some(&metadata.path().to_string_lossy())),
            Some(1),
            &languages,
            &mut FolderListings::default(),
        )
        .await
        .expect("version");
        assert_ne!(downloaded, Some(1));
    }

    /// A Recap or Preview row standing for an item, as an analyzer stored it.
    fn row(
        mode: Mode,
        (start, end): (f64, f64),
        source: SegmentSource,
        hash: &str,
    ) -> StoredSegment {
        StoredSegment {
            item_id: ID,
            mode,
            start,
            end,
            is_user_provided: false,
            source,
            config_hash: hash.to_owned(),
        }
    }

    /// Stores `rows` as they are, beside each other.
    async fn stand(task: &DetectSegmentsTask, rows: Vec<StoredSegment>) {
        let plan = move |_: &ItemRows| SegmentChange {
            insert: rows.clone(),
            ..SegmentChange::default()
        };
        task.actions.change_segments(ID, &plan).await.expect("rows");
    }

    /// The subtitle-only rerun of `mode` for one marked item, under the
    /// helper item's hash (`subtitle`).
    async fn rerun(
        task: &DetectSegmentsTask,
        mode: Mode,
        action: AnalyzerAction,
        config: &IntroSkipperConfig,
    ) -> (Item, bool, Vec<usize>) {
        let mut items = [item(180.0, 45.0, &[])];
        items[0].mark_subtitle_only(mode);
        let (changed, alone) = task
            .subtitle_only(
                (&mut items, &[0]),
                (mode, action, "subtitle"),
                config.active_subtitle_pattern(mode, None),
                config,
            )
            .await
            .expect("rerun");
        let [item] = items;
        (item, changed, alone)
    }

    fn sources(rows: &[StoredSegment], mode: Mode) -> Vec<(SegmentSource, String)> {
        rows.iter()
            .filter(|s| s.mode == mode)
            .map(|s| (s.source, s.config_hash.clone()))
            .collect()
    }

    /// `SubtitleOnlyRecapRefresh_PreservesPreferredChromaprintResult`: a
    /// Chromaprint recap the season prefers (its action, or
    /// `PreferChromaprint` under the default) outranks any subtitle match, so
    /// the rerun keeps it without reading a subtitle; here under the new
    /// hash, Ferrofin's record of it.
    #[rstest]
    #[case(AnalyzerAction::Chromaprint, false)]
    #[case(AnalyzerAction::Default, true)]
    #[tokio::test]
    async fn a_preferred_chromaprint_recap_outranks_a_subtitle_only_rerun(
        #[case] action: AnalyzerAction,
        #[case] prefer_chromaprint: bool,
    ) {
        let (task, ffmpeg, _h) = analyzer(complete(vec![]), None).await;
        stand(
            &task,
            vec![row(
                Mode::Recap,
                (20.0, 40.0),
                SegmentSource::Chromaprint,
                "old",
            )],
        )
        .await;
        let config = IntroSkipperConfig {
            prefer_chromaprint,
            ..recap_config()
        };
        let (item, changed, alone) = rerun(&task, Mode::Recap, action, &config).await;
        assert_eq!(ffmpeg.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(item.get(Mode::Recap), EpisodeState::Analyzed);
        assert!(!changed);
        assert_eq!(alone, Vec::<usize>::new());
        assert_eq!(
            stored(&task, Mode::Recap).await,
            [(20.0, 40.0, "subtitle".to_owned())]
        );
    }

    /// A chapter result outranks any subtitle match: the item keeps it and
    /// its subtitle rows go without a scan (`ClearSubtitleSegmentsAsync`).
    /// An item whose subtitle detection is off now settles by what stands,
    /// without one (`SubtitleOnlyPassSettledEarlier_KeepsItsRowsWhenTheSeasonReopens`'s
    /// first pass). A derived preview is the Credits pass's and keeps its
    /// hash.
    #[rstest]
    #[case::chapter(true, Some(SegmentSource::Chapter), EpisodeState::Analyzed)]
    #[case::detection_off(false, Some(SegmentSource::Chromaprint), EpisodeState::Analyzed)]
    #[case::detection_off_derived(
        false,
        Some(SegmentSource::CreditsDerived),
        EpisodeState::Analyzed
    )]
    #[case::detection_off_nothing(false, None, EpisodeState::NoSegments)]
    #[tokio::test]
    async fn an_outranked_or_switched_off_subtitle_rerun_keeps_the_rest(
        #[case] detection: bool,
        #[case] kept: Option<SegmentSource>,
        #[case] state: EpisodeState,
    ) {
        let (task, ffmpeg, _h) = analyzer(complete(vec![]), None).await;
        let mut rows: Vec<StoredSegment> = kept
            .iter()
            .map(|&source| row(Mode::Preview, (150.0, 180.0), source, "old"))
            .collect();
        if detection {
            rows.push(row(
                Mode::Preview,
                (100.0, 180.0),
                SegmentSource::Subtitle,
                "old",
            ));
        }
        stand(&task, rows).await;
        let config = IntroSkipperConfig {
            enable_subtitle_preview_detection: detection,
            ..IntroSkipperConfig::default()
        };
        let (item, changed, alone) =
            rerun(&task, Mode::Preview, AnalyzerAction::Default, &config).await;
        assert_eq!(ffmpeg.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(changed, detection);
        assert_eq!(alone, Vec::<usize>::new());
        assert_eq!(item.get(Mode::Preview), state);
        let rows = task.actions.segments(ID).await.expect("rows");
        let expected: Vec<(SegmentSource, String)> = kept
            .iter()
            .map(|&source| {
                let hash = if source == SegmentSource::CreditsDerived {
                    "old"
                } else {
                    "subtitle"
                };
                (source, hash.to_owned())
            })
            .collect();
        assert_eq!(sources(&rows, Mode::Preview), expected);
    }

    /// An item whose standing result came from subtitles never ran the
    /// analyzers ranked below them: it is unmarked and left to the full
    /// chain, untouched (`AnalyzeItemsAsync_SidecarRewriteBehindASubtitleRecap_RunsTheFullChain`).
    #[tokio::test]
    async fn a_subtitle_result_goes_to_the_full_chain() {
        let (task, ffmpeg, _h) = analyzer(complete(vec![]), None).await;
        stand(
            &task,
            vec![row(
                Mode::Recap,
                (10.0, 40.0),
                SegmentSource::Subtitle,
                "old",
            )],
        )
        .await;
        let (item, changed, alone) =
            rerun(&task, Mode::Recap, AnalyzerAction::Default, &recap_config()).await;
        assert_eq!(ffmpeg.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!item.subtitle_only(Mode::Recap) && !changed);
        assert_eq!(alone, Vec::<usize>::new());
        assert_eq!(item.get(Mode::Recap), EpisodeState::NotAnalyzed);
        assert_eq!(
            stored(&task, Mode::Recap).await,
            [(10.0, 40.0, "old".to_owned())]
        );
    }

    /// The rest get the subtitle analyzer alone: a match replaces what
    /// stands; without one the item settles with its rows (re-stamped) or
    /// without; an unreadable pattern leaves it failed, its row under the old
    /// hash (`SubtitleOnlyRecapRefresh_InvalidPatternDoesNotSettleNewHash`).
    #[rstest]
    #[case::found("Here's the preview", "", Some((150.0, 180.0, SegmentSource::Subtitle, "subtitle")), EpisodeState::Analyzed)]
    #[case::kept("Dialogue", "", Some((120.0, 180.0, SegmentSource::Chromaprint, "subtitle")), EpisodeState::Analyzed)]
    #[case::invalid("Here's the preview", "[", Some((120.0, 180.0, SegmentSource::Chromaprint, "old")), EpisodeState::AnalysisFailed)]
    #[tokio::test]
    async fn the_rest_rerun_the_subtitle_analyzer_alone(
        #[case] text: &str,
        #[case] pattern: &str,
        #[case] expected: Option<(f64, f64, SegmentSource, &str)>,
        #[case] state: EpisodeState,
    ) {
        let (task, ffmpeg, _h) = analyzer(complete(vec![cue(150.0, 153.0, text)]), None).await;
        stand(
            &task,
            vec![row(
                Mode::Preview,
                (120.0, 180.0),
                SegmentSource::Chromaprint,
                "old",
            )],
        )
        .await;
        let mut config = IntroSkipperConfig {
            enable_subtitle_preview_detection: true,
            minimum_preview_duration: 5,
            ..IntroSkipperConfig::default()
        };
        if !pattern.is_empty() {
            pattern.clone_into(&mut config.subtitle_preview_pattern);
        }
        let (item, _, alone) = rerun(&task, Mode::Preview, AnalyzerAction::Default, &config).await;
        assert_eq!(alone, [0]);
        assert_eq!(item.get(Mode::Preview), state);
        let read = ffmpeg.calls.load(std::sync::atomic::Ordering::SeqCst) > 0;
        assert_eq!(read, pattern.is_empty());
        let rows: Vec<_> = task
            .actions
            .segments(ID)
            .await
            .expect("rows")
            .into_iter()
            .map(|s| (s.start, s.end, s.source, s.config_hash))
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(start, end, source, hash)| (start, end, source, hash.to_owned()))
            .collect();
        assert_eq!(rows, expected);
    }

    /// Without a row or a match, the item settles with none.
    #[tokio::test]
    async fn a_rerun_that_finds_nothing_settles_without_segments() {
        let (task, _, _h) = analyzer(complete(vec![]), None).await;
        let (item, changed, alone) =
            rerun(&task, Mode::Recap, AnalyzerAction::Default, &recap_config()).await;
        assert_eq!(item.get(Mode::Recap), EpisodeState::NoSegments);
        assert!(!changed);
        assert_eq!(alone, [0]);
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
