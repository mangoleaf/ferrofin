//! The credits pass — port of the plugin's `Analyzers/Credits/CreditsPass`
//! (intro-skipper `12.0` `e29a760`: `a3428a9` PR 958, `bd9ef27` PR 976,
//! the `CreditsPass` side of `ff17746` PR 969 and `751d620` PR 1036,
//! `d99ae2e` PR 1080, `c0ce71d` PR 1096, `f9762a6` PR 1116, `b3dd810`
//! PR 1153, `54d4aa1` PR 1154, the credits side of `5a44fcc` PR 1180).
//!
//! Credits do not run the first-wins chain the other modes run: they come in
//! parts that different evidence finds (a styled section only shared audio
//! catches, a roll on black, a card run, a dubbing card after an epilogue),
//! so the pass combines every analyzer's candidates per episode
//! ([`credits_combiner::combine`]). By default a recognized credits chapter
//! that no story follows settles its episode first; with
//! `EnhanceChapterCredits`, or when story follows it, the chapter is one
//! candidate among the keyframe analyzer's (or the legacy analyzer's) and the
//! season-wide Chromaprint comparison's. A failed analyzer costs its episode
//! its candidate, not the pass; a failed keyframe scan never replaces
//! standing credits.
//!
//! Not here yet, each with the phase that ports it: storing every part (the
//! store keeps one automatic credits segment per episode, so the earliest
//! valid part the store admits is stored; a store that keeps several is the
//! owner's open question), the Chromaprint start moved onto the
//! black it opens on and the comparison told the hard boundaries (`4985fa6`,
//! gl-2118). A chapter part sits on its marks (`8b861eb`): no chapter,
//! silence or keyframe snap moves it. A keyframe card is cut at a preview
//! chapter, and in a season that derives previews the credits leave a short
//! tail for the preview (`5a44fcc`, PR 1180).

use std::collections::{HashMap, HashSet};

use ferrofin_model::entities_media::ChapterInfo;
use ferrofin_model::intro_skipper::{AnalysisMode as Mode, AnalyzerAction};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::{self as intro_store, StoredSegment};
use uuid::Uuid;

use super::chapter_analyzer::CreditsChapters;
use super::credits_combiner::{self, Candidate, Source};
use super::engine::{EpisodeState, Item};
use super::keyframe_analyzer::credits_window_end;
use super::preview_deriver;
use super::queue::QueuedEpisode;
use super::{DetectSegmentsTask, IntroSkipperConfig};
use crate::ffmpeg::ProcessError;
use crate::fingerprint::Fingerprinter;

const MODE: Mode = Mode::Credits;

/// `ChapterCredits`: an episode's credits chapter matches, its preview
/// chapter matches, and whether the credits settle it without combined
/// detection.
#[derive(Debug, Clone, Default)]
struct ChapterCredits {
    matches: Vec<(f64, f64)>,
    previews: Vec<(f64, f64)>,
    settles: bool,
}

/// The keyframe detector of a season (`CreateKeyframeDetector`): the
/// keyframe analyzer, or the legacy black-frame analyzer under its toggle,
/// which carries its search start between the season's episodes.
enum KeyframeDetector {
    Keyframe,
    Legacy { search_start: f64 },
}

/// The sentence a failure log adds when an ffmpeg scan timed out
/// (`TimeoutHint`).
fn timeout_hint(err: &ProcessError) -> &'static str {
    if matches!(err, ProcessError::TimedOut(_)) {
        "; raise ScanTimeoutSeconds in the plugin settings if this repeats"
    } else {
        ""
    }
}

/// `FindChapterCredits`: whether the matches settle the episode — enhancement
/// is off, a chapter matched and no story follows it. Story follows when at
/// least the minimum credits duration runs from the end of the matches to
/// the first preview chapter after them or the credits window end, whichever
/// comes first. The window ends before the file only under
/// `ProbeAudioDuration`, which is for runtimes padded past the audio, so
/// room past it is not counted as story.
fn chapter_credits(
    chapters: &CreditsChapters<'_>,
    entry: &QueuedEpisode,
    of_item: &[ChapterInfo],
    config: &IntroSkipperConfig,
) -> ChapterCredits {
    let matches = chapters.matches(entry, of_item);
    let previews = chapters.preview_matches(entry, of_item);
    let end = matches.iter().map(|(_, end)| *end).max_by(f64::total_cmp);
    let settles = end
        .filter(|_| !config.enhance_chapter_credits)
        .is_some_and(|end| {
            let window_end = credits_window_end(entry);
            let story_end = chapters
                .first_preview_start(entry, of_item, end)
                .unwrap_or(window_end)
                .min(window_end);
            story_end - end < f64::from(config.minimum_credits_duration)
        });
    ChapterCredits {
        matches,
        previews,
        settles,
    }
}

/// `KeepCardCreditsBeforePreview` (PR 1180): a keyframe card candidate is
/// cut at the first preview chapter it reaches into, keeping the card
/// credits before it; none when it starts inside one or what is left is
/// under `minimum_credits`. Every other candidate passes unchanged.
fn keep_card_credits_before_preview(
    candidate: Candidate,
    previews: &[(f64, f64)],
    minimum_credits: i32,
) -> Option<Candidate> {
    let ((start, end), source) = candidate;
    if source != Source::KeyframeVisuals {
        return Some(candidate);
    }
    let mut previews = previews.to_vec();
    previews.sort_by(|a, b| a.0.total_cmp(&b.0));
    let Some(&(preview_start, _)) = previews
        .iter()
        .find(|(p_start, p_end)| start < *p_end && *p_start < end)
    else {
        return Some(candidate);
    };
    if start >= preview_start {
        return None;
    }
    (preview_start - start >= f64::from(minimum_credits))
        .then_some(((start, preview_start), source))
}

/// `CandidateIsCoveredByStoredCredits`: whether a standing credits row
/// already contains the candidate, allowing for the boundary movement time
/// adjustment applies before storing.
fn covered(standing: &[StoredSegment], (start, end): (f64, f64), c: &IntroSkipperConfig) -> bool {
    let tolerance = c.adjust_window_inward.max(c.adjust_window_outward);
    standing
        .iter()
        .any(|row| row.start <= start + tolerance && row.end >= end - tolerance)
}

/// The episode's [`ChapterCredits`] from the chapters the season pass read,
/// found once per pass.
fn chapter_credits_of(
    found: &mut HashMap<Uuid, ChapterCredits>,
    chapters: &CreditsChapters<'_>,
    item: &Item,
    config: &IntroSkipperConfig,
) -> ChapterCredits {
    found
        .entry(item.entry.episode_id)
        .or_insert_with(|| chapter_credits(chapters, &item.entry, &item.chapters, config))
        .clone()
}

impl DetectSegmentsTask {
    /// `CreditsPass.RunAsync`: the season's credits, analysed under `hash`.
    /// A BlackFrame action restricts the pass to the keyframe detector, and
    /// an available Chromaprint one to the comparison, both bypassing
    /// chapters; a Chapter or unavailable Chromaprint action follows the
    /// default policy (`PreferChromaprint` plays no part). An episode the
    /// chapter pre-pass decided keeps its result whatever the outcome; an
    /// already analysed one is reconsidered only when its re-derived
    /// Chromaprint candidate reaches outside its stored credits, and never
    /// over an authoritative chapter. Every episode the pass touches ends
    /// with its state set; one whose analysis failed is left
    /// `AnalysisFailed`, so the next pass retries it.
    ///
    /// Then the stale automatic credits rows of the episodes the pass
    /// settled go: the pass reads standing rows when a keyframe scan fails,
    /// whatever hash wrote them, so a failed episode keeps them for the next
    /// pass (`c0ce71d`, `AnalyzeItemsAsync`). Whether it deleted any, so
    /// the season's published segments follow. `consensus` is a
    /// settled-season re-analysis (`useLocalConsensus`): the comparison then
    /// keeps only the regions an episode's neighbours share.
    ///
    /// # Errors
    /// The stale-row cleanup failed.
    #[allow(clippy::too_many_lines)] // upstream's `RunAsync`, step by step
    pub(super) async fn credits_pass(
        &self,
        items: &mut [Item],
        (action, hash): (AnalyzerAction, &str),
        config: &IntroSkipperConfig,
        fingerprinter: Option<&dyn Fingerprinter>,
        (derives_preview, consensus): (bool, bool),
    ) -> Result<bool, ServiceError> {
        let chromaprint_available = fingerprinter.is_some() && items.len() > 1;
        let restriction = match action {
            AnalyzerAction::BlackFrame => AnalyzerAction::BlackFrame,
            AnalyzerAction::Chromaprint if chromaprint_available => AnalyzerAction::Chromaprint,
            _ => AnalyzerAction::Default,
        };
        let chapters =
            (restriction == AnalyzerAction::Default).then(|| CreditsChapters::new(config));
        let mut detector = matches!(
            restriction,
            AnalyzerAction::Default | AnalyzerAction::BlackFrame
        )
        .then(|| {
            if config.use_legacy_black_frame_analyzer {
                KeyframeDetector::Legacy { search_start: 0.0 }
            } else {
                KeyframeDetector::Keyframe
            }
        });
        let fingerprinter = fingerprinter.filter(|_| {
            chromaprint_available
                && matches!(
                    restriction,
                    AnalyzerAction::Default | AnalyzerAction::Chromaprint
                )
        });
        let pending: Vec<usize> = (0..items.len())
            .filter(|&i| items[i].needs_analysis(MODE))
            .collect();

        // Found the first time a step needs them, then reused (`b3dd810`).
        let mut found_chapters: HashMap<Uuid, ChapterCredits> = HashMap::new();
        let mut first_error = None;
        let chapter_handled = match &chapters {
            Some(chapters) => {
                self.settle_by_chapters(
                    items,
                    (&pending, &mut first_error),
                    chapters,
                    &mut found_chapters,
                    config,
                )
                .await
            }
            None => HashSet::new(),
        };

        // Only when an episode is pending without a chapter decision: the
        // whole season then takes part, a chapter-settled episode as a
        // reference for its siblings.
        let (shared, print_failures, preview_boundaries) = match fingerprinter {
            Some(fingerprinter) if pending.iter().any(|i| !chapter_handled.contains(i)) => {
                let of = (consensus, derives_preview);
                self.shared_credits(items, of, config, fingerprinter).await
            }
            _ => Default::default(),
        };

        let reach = derives_preview.then(|| {
            f64::from(preview_deriver::credits_window_end_reach(
                config.minimum_credits_duration,
                config.minimum_preview_duration,
            ))
        });
        for (i, item) in items.iter_mut().enumerate() {
            // The comparison may pad with a user-provided neighbour; its
            // candidate is only there for the siblings.
            let candidate = shared.get(&i).copied();
            if chapter_handled.contains(&i)
                || item.get(MODE) == EpisodeState::UserProvided
                || (!item.needs_analysis(MODE) && candidate.is_none())
            {
                continue;
            }
            let episode = EpisodeCredits {
                chapters: chapters.as_ref(),
                shared: candidate,
                analyzer_failed: print_failures.contains(&i),
                boundary_moved: preview_boundaries.contains(&i),
                reach,
            };
            let result = self
                .episode_credits(
                    item,
                    episode,
                    &mut found_chapters,
                    detector.as_mut(),
                    config,
                )
                .await;
            if let Err(err) = result {
                tracing::debug!(%err, item = item.entry.name, "intro skipper: credits analysis failed; retried next pass");
                item.set(MODE, EpisodeState::AnalysisFailed);
                first_error.get_or_insert(err);
            }
        }
        // One warning per pass with its first cause: a store that fails for
        // every episode is not left at debug.
        if let Some(err) = first_error {
            tracing::warn!(%err, season = items[0].entry.season_number, series = items[0].entry.series_name, "intro skipper: credits analysis failed on an adjustment or a write; the episodes are retried next pass");
        }

        let settled: Vec<Uuid> = pending
            .iter()
            .filter(|&&i| items[i].get(MODE) != EpisodeState::AnalysisFailed)
            .map(|&i| items[i].entry.episode_id)
            .collect();
        Ok(self
            .actions
            .clean_stale_automatic(&settled, MODE, hash)
            .await?
            > 0)
    }

    /// The chapter pre-pass: each pending episode whose credits chapter
    /// settles it is stored from the chapter; the episodes it decided. A
    /// chapter match owns its episode whatever its write does: falling
    /// through to an empty combined result could clear standing credits.
    async fn settle_by_chapters(
        &self,
        items: &mut [Item],
        (pending, first_error): (&[usize], &mut Option<ServiceError>),
        chapters: &CreditsChapters<'_>,
        found_chapters: &mut HashMap<Uuid, ChapterCredits>,
        config: &IntroSkipperConfig,
    ) -> HashSet<usize> {
        let mut handled = HashSet::new();
        for &i in pending {
            let item = &mut items[i];
            let credits = chapter_credits_of(found_chapters, chapters, item, config);
            if !credits.settles {
                continue;
            }
            handled.insert(i);
            let parts: Vec<Candidate> = credits
                .matches
                .iter()
                .map(|range| (*range, Source::Chapter))
                .collect();
            if let Err(err) = self.store_credits(item, &parts, false, config).await {
                tracing::debug!(%err, item = item.entry.name, "intro skipper: storing the credits chapter failed; retried next pass");
                item.set(MODE, EpisodeState::AnalysisFailed);
                first_error.get_or_insert(err);
            }
        }
        handled
    }

    /// The season-wide Chromaprint comparison's candidate per episode
    /// (`FindCandidatesAsync`), the episodes it was to analyse whose print
    /// failed, and those whose candidate the shared-preview vote shortened
    /// (`PreviewBoundaryChanges`). When the comparison fails as a whole,
    /// every episode still needing credits counts as failed: the other
    /// analyzers still write what they find, and one they find nothing for
    /// stays retriable.
    async fn shared_credits(
        &self,
        items: &[Item],
        (consensus, derives_preview): (bool, bool),
        config: &IntroSkipperConfig,
        fingerprinter: &dyn Fingerprinter,
    ) -> (HashMap<usize, (f64, f64)>, HashSet<usize>, HashSet<usize>) {
        let of = (MODE, consensus, derives_preview);
        match self
            .chromaprint_matches(items, of, config, fingerprinter)
            .await
        {
            Ok(matches) => (
                matches
                    .found
                    .into_iter()
                    .map(|(i, range)| (i, (range.start, range.end)))
                    .collect(),
                matches.failures,
                matches.preview_boundaries,
            ),
            Err(err) => {
                tracing::warn!(%err, season = items[0].entry.season_number, series = items[0].entry.series_name, "intro skipper: the Chromaprint credits comparison failed; continuing with the other analyzers");
                (
                    HashMap::new(),
                    (0..items.len())
                        .filter(|&i| items[i].needs_analysis(MODE))
                        .collect(),
                    HashSet::new(),
                )
            }
        }
    }

    /// One episode of the pass's main loop: its candidates combined and
    /// stored, or the episode left as it was (a covered or chapter-settled
    /// sibling, standing credits over a failed keyframe scan).
    async fn episode_credits(
        &self,
        item: &mut Item,
        episode: EpisodeCredits<'_>,
        found_chapters: &mut HashMap<Uuid, ChapterCredits>,
        detector: Option<&mut KeyframeDetector>,
        config: &IntroSkipperConfig,
    ) -> Result<(), ServiceError> {
        let needs = item.needs_analysis(MODE);
        let id = item.entry.episode_id;
        // A re-derived candidate the stored credits already hold cannot
        // change them, so the episode is not scanned; a vote-shortened end
        // moves the old boundary even inside them.
        if !needs
            && !episode.boundary_moved
            && let Some(shared) = episode.shared
            && covered(&self.standing_credits(id).await?, shared, config)
        {
            return Ok(());
        }
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut previews = Vec::new();
        if let Some(chapters) = episode.chapters {
            let credits = chapter_credits_of(found_chapters, chapters, item, config);
            // A settled sibling's authoritative chapter stays over the
            // re-derived candidate.
            if !needs && credits.settles {
                return Ok(());
            }
            candidates.extend(
                credits
                    .matches
                    .iter()
                    .map(|range| (*range, Source::Chapter)),
            );
            previews = credits.previews;
        }
        let mut analyzer_failed = episode.analyzer_failed;
        // The whole credits window, every time: black and card credits can
        // sit anywhere in it, and the keyframe scan is cached.
        if let Some(detector) = detector {
            match self.keyframe_candidates(detector, item, config).await {
                Ok(found) => candidates.extend(found.into_iter().filter_map(|candidate| {
                    let minimum = config.minimum_credits_duration;
                    keep_card_credits_before_preview(candidate, &previews, minimum)
                })),
                Err(err) => {
                    tracing::debug!(%err, item = item.entry.name, "intro skipper: keyframe credits analysis failed{}", timeout_hint(&err));
                    // Without the keyframe result the other candidates alone
                    // could lose the roll the standing credits hold, so they
                    // never replace them: a settled sibling stays settled,
                    // a pending episode is retried next pass.
                    if !self.standing_credits(id).await?.is_empty() {
                        if needs {
                            item.set(MODE, EpisodeState::AnalysisFailed);
                        }
                        return Ok(());
                    }
                    analyzer_failed = true;
                }
            }
        }
        if let Some(shared) = episode.shared {
            candidates.push((shared, Source::Chromaprint));
        }
        let parts = credits_combiner::combine(
            &candidates,
            credits_window_end(&item.entry),
            config.minimum_credits_duration,
            episode.reach,
        );
        self.store_credits(item, &parts, analyzer_failed, config)
            .await
    }

    /// The keyframe detector's candidates for one episode.
    async fn keyframe_candidates(
        &self,
        detector: &mut KeyframeDetector,
        item: &Item,
        config: &IntroSkipperConfig,
    ) -> Result<Vec<Candidate>, ProcessError> {
        let entry = &item.entry;
        match detector {
            KeyframeDetector::Keyframe => self.detect_keyframe_credits(entry, config).await,
            KeyframeDetector::Legacy { search_start } => Ok(self
                .legacy_black_frame_credits((entry, &item.chapters), search_start, config)
                .await?
                .map(|credits| (credits, Source::BlackFrame))
                .into_iter()
                .collect()),
        }
    }

    /// `StandingCreditsAsync`: the episode's credits rows, whoever wrote them.
    async fn standing_credits(&self, item_id: Uuid) -> Result<Vec<StoredSegment>, ServiceError> {
        Ok(self
            .actions
            .segments(item_id)
            .await?
            .into_iter()
            .filter(|s| s.mode == MODE)
            .collect())
    }

    /// `StoreCandidatesAsync` (and the chapter analyzer's
    /// `StoreMatchesAsync`): each part adjusted (a chapter range is not
    /// snapped to another chapter) and, in order, offered to the store until
    /// it keeps one. A valid part settles the episode even when the store
    /// refuses every one (credits over the stored intro are refused on every
    /// retry), and the standing rows stay. With none valid, the episode's
    /// automatic credits go and it has no segments, unless an analyzer
    /// failed: then it is left failed, its rows kept, and retried.
    ///
    /// shortcut: the store keeps one credits segment per episode, so the
    /// earliest part it keeps stands for upstream's every part (each admitted
    /// or refused on its own); store them all when the store keeps several
    /// automatic rows per mode.
    async fn store_credits(
        &self,
        item: &mut Item,
        parts: &[Candidate],
        analyzer_failed: bool,
        config: &IntroSkipperConfig,
    ) -> Result<(), ServiceError> {
        let mut valid = false;
        for &(range, source) in parts {
            // A chapter range sits on authored marks (`8b861eb` PR 1118).
            let chapter_sourced = source == Source::Chapter;
            let (start, end) = self
                .adjust_intro_times(item, MODE, range, config, chapter_sourced)
                .await
                .map_err(ServiceError::backend_source)?;
            if !credits_combiner::is_valid((start, end)) {
                continue;
            }
            valid = true;
            let kept = self
                .actions
                .update_timestamp(StoredSegment {
                    item_id: item.entry.episode_id,
                    mode: MODE,
                    start,
                    end,
                    is_user_provided: false,
                    source: source.into(),
                    config_hash: item.config_hash().to_owned(),
                })
                .await?;
            tracing::debug!(
                item = item.entry.name,
                start,
                end,
                ?source,
                kept,
                "intro skipper: found credits"
            );
            if kept {
                break;
            }
        }
        if !valid && analyzer_failed {
            item.set(MODE, EpisodeState::AnalysisFailed);
            return Ok(());
        }
        // `ReplaceAutoSegmentsAsync` with no part clears the standing rows; a
        // write the store refused whole keeps them (stale ones go with the
        // pass's cleanup).
        if !valid {
            tracing::debug!(item = item.entry.name, "intro skipper: no credits found");
            self.clear_automatic_credits(item.entry.episode_id, config)
                .await?;
        }
        item.set(
            MODE,
            if valid {
                EpisodeState::Analyzed
            } else {
                EpisodeState::NoSegments
            },
        );
        Ok(())
    }

    /// Deletes the episode's automatic credits rows, whatever hash wrote them
    /// (every analysis records a non-empty one), and publishes the change; a
    /// user's credits stay.
    async fn clear_automatic_credits(
        &self,
        id: Uuid,
        config: &IntroSkipperConfig,
    ) -> Result<(), ServiceError> {
        if self.actions.clean_stale_automatic(&[id], MODE, "").await? > 0
            && config.update_media_segments
        {
            intro_store::refresh(self.actions.as_ref(), self.media_segments.as_ref(), id).await?;
        }
        Ok(())
    }
}

/// What the pass hands one episode of its main loop.
struct EpisodeCredits<'a> {
    chapters: Option<&'a CreditsChapters<'a>>,
    shared: Option<(f64, f64)>,
    analyzer_failed: bool,
    boundary_moved: bool,
    reach: Option<f64>,
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact fixture times
mod tests {
    use std::sync::Arc;

    use ferrofin_core::{ScheduledTask as _, TaskProgress};
    use uuid::Uuid;

    use super::*;
    use crate::ffmpeg::{FakeFfmpeg, FfmpegService};
    use crate::intro_skipper::config_hash;
    use crate::intro_skipper::keyframe_scan::tests::keyframes;
    use crate::intro_skipper::keyframe_scan::tests::visuals::BLACK;
    use crate::intro_skipper::queue::Category;
    use crate::intro_skipper::tests::{EP_A, EP_B, FakeChapters, SEASON, TWO_EPISODES, harness};

    /// `ShortCardRemnantBeforePreviewChapter_IsNotStoredAsCredits` and the
    /// rest of `KeepCardCreditsBeforePreview`: a card run is cut at the
    /// first preview chapter it reaches into; one starting inside it, or
    /// leaving less than the 15 s minimum, is none; other sources and a
    /// card clear of every preview pass unchanged.
    #[rstest::rstest]
    #[case::remnant_too_short(((970.0, 1000.0), Source::KeyframeVisuals), Some((975.0, 1000.0)), None)]
    #[case::clipped(((940.0, 1000.0), Source::KeyframeVisuals), Some((975.0, 1000.0)), Some(((940.0, 975.0), Source::KeyframeVisuals)))]
    #[case::starts_inside(((980.0, 1000.0), Source::KeyframeVisuals), Some((975.0, 1000.0)), None)]
    #[case::before_the_preview(((900.0, 960.0), Source::KeyframeVisuals), Some((975.0, 1000.0)), Some(((900.0, 960.0), Source::KeyframeVisuals)))]
    #[case::black_roll(((940.0, 1000.0), Source::BlackFrame), Some((975.0, 1000.0)), Some(((940.0, 1000.0), Source::BlackFrame)))]
    #[case::no_preview(((940.0, 1000.0), Source::KeyframeVisuals), None, Some(((940.0, 1000.0), Source::KeyframeVisuals)))]
    fn card_credits_stop_at_a_preview_chapter(
        #[case] candidate: Candidate,
        #[case] preview: Option<(f64, f64)>,
        #[case] expected: Option<Candidate>,
    ) {
        let previews: Vec<(f64, f64)> = preview.into_iter().collect();
        assert_eq!(
            keep_card_credits_before_preview(candidate, &previews, 15),
            expected
        );
    }

    /// `TestCreditsPass`'s episode: 1000 s, its credits window the last 450.
    fn episode(window_end: f64) -> QueuedEpisode {
        QueuedEpisode {
            series_name: String::new(),
            season_number: 1,
            series_id: Uuid::nil(),
            season_id: Uuid::nil(),
            episode_number: 1,
            episode_id: Uuid::nil(),
            name: String::new(),
            category: Category::Episode,
            is_excluded: false,
            path: String::new(),
            duration: 1000.0,
            date_added: None,
            intro_fingerprint_end: 0.0,
            credits_fingerprint_start: 550.0,
            credits_fingerprint_end: window_end,
        }
    }

    fn chapter(name: &str, seconds: i64) -> ChapterInfo {
        ChapterInfo {
            start_position_ticks: seconds * 10_000_000,
            name: Some(name.to_owned()),
            image_path: None,
            image_date_modified: chrono::Utc::now(),
            image_tag: None,
        }
    }

    fn found(
        chapters: &[(&str, i64)],
        window_end: f64,
        configure: impl FnOnce(&mut IntroSkipperConfig),
    ) -> (Vec<(f64, f64)>, bool) {
        let mut config = IntroSkipperConfig::default();
        configure(&mut config);
        let chapters: Vec<ChapterInfo> = chapters.iter().map(|(n, s)| chapter(n, *s)).collect();
        let credits = chapter_credits(
            &CreditsChapters::new(&config),
            &episode(window_end),
            &chapters,
            &config,
        );
        (credits.matches, credits.settles)
    }

    /// `FindChapterCredits` over `TestCreditsPass`'s layouts: a recognized
    /// credits chapter settles its episode (`RecognizedCreditsChapter_IsAuthoritativeByDefault`)
    /// unless story follows it (`StoryAfterTheCreditsChapter_*`: to the end
    /// of the file, or through an epilogue to a preview chapter;
    /// `MinimumCreditsDurationBeforeThePreviewChapter_IsStory`), and no
    /// story fits after it in `NoStoryAfterTheCreditsChapter_KeepsItAuthoritative`'s
    /// four layouts (a tail under the minimum, the first of two preview
    /// chapters right after it, padding past the audio's end with or without
    /// a preview chapter in it).
    #[rstest::rstest]
    #[case::authoritative_by_default(&[("Main", 0), ("Ending", 900), ("Preview", 950)], 1000.0, Some((900.0, 950.0)), true)]
    #[case::story_to_the_end_of_the_file(&[("Main", 0), ("Ending", 700), ("Epilogue", 760)], 1000.0, Some((700.0, 760.0)), false)]
    #[case::story_through_an_epilogue_to_a_preview(&[("Main", 0), ("Ending", 700), ("Epilogue", 760), ("Preview", 960)], 1000.0, Some((700.0, 760.0)), false)]
    #[case::the_minimum_before_the_preview_is_story(&[("Main", 0), ("Ending", 900), ("Epilogue", 950), ("Preview", 965)], 1000.0, Some((900.0, 950.0)), false)]
    #[case::a_tail_under_the_minimum(&[("Main", 0), ("Ending", 900), ("Logo", 990)], 1000.0, Some((900.0, 990.0)), true)]
    #[case::the_first_of_two_previews(&[("Main", 0), ("Ending", 700), ("Preview", 760), ("Omake", 780), ("Extra", 960)], 1000.0, Some((700.0, 760.0)), true)]
    #[case::padding_past_the_audio(&[("Main", 0), ("Ending", 900), ("Padding", 960)], 970.0, Some((900.0, 960.0)), true)]
    #[case::a_preview_in_the_padding(&[("Main", 0), ("Ending", 900), ("Padding", 960), ("Preview", 980)], 970.0, Some((900.0, 960.0)), true)]
    #[case::an_unmatched_chapter(&[("Main", 0), ("Chapter 02", 900)], 1000.0, None, false)]
    #[case::a_chapter_under_the_minimum(&[("Main", 0), ("Ending", 995)], 1000.0, None, false)]
    fn chapter_credits_settle_unless_story_follows(
        #[case] chapters: &[(&str, i64)],
        #[case] window_end: f64,
        #[case] matched: Option<(f64, f64)>,
        #[case] settles: bool,
    ) {
        let (matches, settled) = found(chapters, window_end, |_| ());
        assert_eq!(matches, matched.into_iter().collect::<Vec<_>>());
        assert_eq!(settled, settles);
    }

    /// `PreviewChapterOutsideItsDurationLimits_DoesNotEndTheStory`: the 50 s
    /// preview chapter is shorter than the preview minimum or longer than the
    /// maximum; `AuthoritativeChapter_RespectsFullLengthChaptersBelowTheCreditsMinimum`;
    /// and under `EnhanceChapterCredits` a chapter never settles.
    #[rstest::rstest]
    #[case::under_the_preview_minimum(|c: &mut IntroSkipperConfig| { c.minimum_preview_duration = 60; c.maximum_preview_duration = 120; }, &[("Main", 0), ("Ending", 900), ("Preview", 950)], Some((900.0, 950.0)), false)]
    #[case::over_the_preview_maximum(|c: &mut IntroSkipperConfig| { c.minimum_preview_duration = 15; c.maximum_preview_duration = 30; }, &[("Main", 0), ("Ending", 900), ("Preview", 950)], Some((900.0, 950.0)), false)]
    #[case::full_length_chapters(|c: &mut IntroSkipperConfig| c.full_length_chapters = true, &[("Main", 0), ("Ending", 970), ("Preview", 975)], Some((970.0, 975.0)), true)]
    #[case::enhanced(|c: &mut IntroSkipperConfig| c.enhance_chapter_credits = true, &[("Main", 0), ("Ending", 900), ("Preview", 950)], Some((900.0, 950.0)), false)]
    fn chapter_settings_decide_authority(
        #[case] configure: fn(&mut IntroSkipperConfig),
        #[case] chapters: &[(&str, i64)],
        #[case] matched: Option<(f64, f64)>,
        #[case] settles: bool,
    ) {
        let (matches, settled) = found(chapters, 1000.0, configure);
        assert_eq!(matches, matched.into_iter().collect::<Vec<_>>());
        assert_eq!(settled, settles);
    }

    /// `CandidateIsCoveredByStoredCredits`: within the larger adjustment
    /// window (5 s inward by default) of a standing row.
    #[rstest::rstest]
    #[case::inside((710.0, 750.0), true)]
    #[case::within_the_tolerance((696.0, 764.0), true)]
    #[case::reaching_outside((690.0, 760.0), false)]
    fn a_candidate_inside_the_stored_credits_is_covered(
        #[case] candidate: (f64, f64),
        #[case] expected: bool,
    ) {
        let row = StoredSegment {
            item_id: Uuid::nil(),
            mode: MODE,
            start: 700.0,
            end: 760.0,
            is_user_provided: false,
            source: ferrofin_model::intro_skipper::SegmentSource::BlackFrame,
            config_hash: String::new(),
        };
        assert_eq!(
            covered(&[row], candidate, &IntroSkipperConfig::default()),
            expected
        );
    }

    /// Only the credits mode, with the fingerprints not cached.
    const CREDITS_ONLY: &str = r#"{"ScanIntroduction":false,"ScanRecap":false,"ScanPreview":false,"ScanCommercial":false,"CacheFingerprints":false}"#;

    /// The pass through the task over [`harness`]'s two 1800 s episodes
    /// (credits window from 1350): `chapters` for each, a keyframe scan of
    /// `pages`, and Chromaprint when `chromaprint`.
    struct Season {
        task: DetectSegmentsTask,
        ffmpeg: Arc<FakeFfmpeg>,
        h: crate::intro_skipper::tests::Harness,
    }

    impl Season {
        async fn new(
            config: &str,
            chromaprint: bool,
            chapters: Vec<(&'static str, i64)>,
            ffmpeg: FakeFfmpeg,
        ) -> Self {
            let h = harness(&TWO_EPISODES, true, config, chromaprint).await;
            let ffmpeg = Arc::new(FakeFfmpeg {
                chromaprint,
                ..ffmpeg
            });
            let task = DetectSegmentsTask {
                ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn FfmpegService>,
                chapters: Arc::new(FakeChapters(chapters)),
                ..h.task.clone()
            };
            Self { task, ffmpeg, h }
        }

        async fn run(&self) {
            self.task
                .execute(&TaskProgress::default())
                .await
                .expect("run");
        }

        async fn credits(&self, id: Uuid) -> Vec<(f64, f64, bool)> {
            self.task
                .actions
                .segments(id)
                .await
                .expect("tier")
                .into_iter()
                .filter(|s| s.mode == MODE)
                .map(|s| (s.start, s.end, s.is_user_provided))
                .collect()
        }

        fn page_scans(&self) -> usize {
            self.ffmpeg
                .log
                .lock()
                .expect("log")
                .iter()
                .filter(|c| c.0 == "pages")
                .count()
        }

        async fn recorded(&self) -> HashSet<Uuid> {
            self.task
                .actions
                .season_states(SEASON)
                .await
                .expect("states")
                .remove(&MODE)
                .map_or_else(HashSet::new, |s| s.episode_ids)
        }
    }

    /// A black roll from `from` seconds into the credits window to its end.
    fn roll(from: f64) -> FakeFfmpeg {
        FakeFfmpeg {
            pages: keyframes(0.0, 448.0, 0.5, &[(from, 448.0, 95, Some(BLACK))]),
            ..FakeFfmpeg::default()
        }
    }

    /// `RecognizedCreditsChapter_IsAuthoritativeByDefault`: a credits chapter
    /// no story follows settles both episodes before any scan, whatever
    /// `PreferChromaprint` says, under the default and a Chapter action.
    #[rstest::rstest]
    #[case::default(AnalyzerAction::Default)]
    #[case::chapter_action(AnalyzerAction::Chapter)]
    #[tokio::test]
    async fn a_credits_chapter_is_authoritative_by_default(#[case] action: AnalyzerAction) {
        let config = r#"{"ScanIntroduction":false,"ScanRecap":false,"ScanPreview":false,"ScanCommercial":false,"CacheFingerprints":false,"PreferChromaprint":true}"#;
        let season = Season::new(
            config,
            true,
            vec![("Main", 0), ("Ending", 1600), ("Preview", 1700)],
            roll(300.0),
        )
        .await;
        season
            .task
            .actions
            .set_analyzer_actions(SEASON, &[(MODE, action)])
            .await
            .expect("action");
        season.run().await;
        for id in [EP_A, EP_B] {
            assert_eq!(season.credits(id).await, [(1600.0, 1700.0, false)]);
        }
        assert_eq!(season.page_scans(), 0);
        assert_eq!(season.h.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(season.recorded().await, HashSet::from([EP_A, EP_B]));
    }

    /// `EnhancedChapter`/`ChapteredPreviewAfterTheCredits`: a credits chapter
    /// with a 12 s fade to black before it. Off, the chapter settles the
    /// episode as authored; on, the black from the fade's start joins it.
    #[rstest::rstest]
    #[case::off(false, 1700.0, 0)]
    #[case::on(true, 1688.0, 2)]
    #[tokio::test]
    async fn enhanced_chapter_credits_take_in_the_fade(
        #[case] enhance: bool,
        #[case] start: f64,
        #[case] scans: usize,
    ) {
        let config = format!(
            r#"{{"ScanIntroduction":false,"ScanRecap":false,"ScanPreview":false,"ScanCommercial":false,"CacheFingerprints":false,"EnhanceChapterCredits":{enhance}}}"#
        );
        let season = Season::new(
            &config,
            false,
            vec![("Main", 0), ("Ending", 1700)],
            roll(338.0),
        )
        .await;
        season.run().await;
        for id in [EP_A, EP_B] {
            assert_eq!(season.credits(id).await, [(start, 1800.0, false)]);
        }
        assert_eq!(season.page_scans(), scans);
    }

    /// `StoryAfterTheCreditsChapter_CombinesItWithTheClosingRoll`: an
    /// "Ending" chapter, an epilogue, then a roll on black. The chapter is
    /// combined with the roll instead of settling the episode, so the roll is
    /// scanned; the store keeps the earliest part, the chapter.
    #[tokio::test]
    async fn a_chapter_story_follows_is_combined_with_the_roll() {
        let season = Season::new(
            CREDITS_ONLY,
            false,
            vec![("Main", 0), ("Ending", 1400), ("Epilogue", 1460)],
            roll(400.0),
        )
        .await;
        season.run().await;
        for id in [EP_A, EP_B] {
            assert_eq!(season.credits(id).await, [(1400.0, 1460.0, false)]);
        }
        assert_eq!(season.page_scans(), 2);
    }

    /// `ExplicitAnalyzerOverride_IgnoresAuthoritativeChapters`: a BlackFrame
    /// action restricts the pass to the keyframe analyzer.
    #[tokio::test]
    async fn a_black_frame_action_ignores_the_chapter() {
        let season = Season::new(
            CREDITS_ONLY,
            false,
            vec![("Main", 0), ("Ending", 1600), ("Preview", 1700)],
            roll(350.0),
        )
        .await;
        season
            .task
            .actions
            .set_analyzer_actions(SEASON, &[(MODE, AnalyzerAction::BlackFrame)])
            .await
            .expect("action");
        season.run().await;
        assert_eq!(season.credits(EP_A).await, [(1700.0, 1800.0, false)]);
    }

    /// `KeyframeScanFailure_NeverReplacesStandingCredits` and
    /// `KeyframeScanFailure_WithNoOtherCandidate_FailsThatEpisodeAndContinues`:
    /// a failed keyframe scan leaves an episode's standing credits as they
    /// are, and both episodes unrecorded, so the next pass retries them.
    #[tokio::test]
    async fn a_failed_keyframe_scan_keeps_the_standing_credits() {
        let season = Season::new(
            CREDITS_ONLY,
            false,
            Vec::new(),
            FakeFfmpeg {
                fail_keyframe_scan: true,
                ..FakeFfmpeg::default()
            },
        )
        .await;
        let standing = StoredSegment {
            item_id: EP_A,
            mode: MODE,
            start: 1500.0,
            end: 1800.0,
            is_user_provided: false,
            source: ferrofin_model::intro_skipper::SegmentSource::BlackFrame,
            config_hash: "OLD".to_owned(),
        };
        season
            .task
            .actions
            .update_timestamp(standing)
            .await
            .expect("standing");
        season.run().await;
        assert_eq!(season.credits(EP_A).await, [(1500.0, 1800.0, false)]);
        assert_eq!(season.credits(EP_B).await, []);
        assert_eq!(season.recorded().await, HashSet::new());
    }

    /// `KeyframeScanFailure_SettlesTheEpisodeOnItsOtherCandidates`: with no
    /// standing credits, the Chromaprint candidate settles the episode.
    #[tokio::test]
    async fn a_failed_keyframe_scan_settles_on_the_other_candidates() {
        let season = Season::new(
            CREDITS_ONLY,
            true,
            Vec::new(),
            FakeFfmpeg {
                fail_keyframe_scan: true,
                ..FakeFfmpeg::default()
            },
        )
        .await;
        season.run().await;
        for id in [EP_A, EP_B] {
            let credits = season.credits(id).await;
            assert_eq!(credits.len(), 1, "{credits:?}");
            assert_eq!(credits[0].0, 1350.0, "{credits:?}");
        }
        assert_eq!(season.recorded().await, HashSet::from([EP_A, EP_B]));
    }

    /// A fingerprinter whose every print fails.
    struct FailingPrints;

    #[async_trait::async_trait]
    impl Fingerprinter for FailingPrints {
        async fn fingerprint(
            &self,
            _path: &str,
            _start: f64,
            _end: f64,
            _stream: Option<u32>,
            _options: crate::ffmpeg::ProcessOptions,
        ) -> Result<Vec<u32>, ProcessError> {
            Err(ProcessError::Failed("no print".to_owned()))
        }
    }

    fn user_credits(id: Uuid) -> StoredSegment {
        StoredSegment {
            item_id: id,
            mode: MODE,
            start: 1500.0,
            end: 1520.0,
            is_user_provided: true,
            source: ferrofin_model::intro_skipper::SegmentSource::User,
            config_hash: String::new(),
        }
    }

    /// `AuthoritativeChapters_DoNotReplaceUserProvidedCredits` and
    /// `UserProvidedNeighbour_IsOnlyUsedForComparison`: a user's credits stay
    /// whatever the chapters or the comparison find, and the user's episode
    /// still serves its neighbour as a Chromaprint reference.
    #[rstest::rstest]
    #[case::authoritative_chapters(vec![("Main", 0), ("Ending", 1600), ("Preview", 1700)], (1600.0, 1700.0))]
    #[case::a_comparison_reference(Vec::new(), (1350.0, 1399.5))]
    #[tokio::test]
    async fn a_users_credits_stay(
        #[case] chapters: Vec<(&'static str, i64)>,
        #[case] neighbour: (f64, f64),
    ) {
        let season = Season::new(CREDITS_ONLY, true, chapters, FakeFfmpeg::default()).await;
        season
            .task
            .actions
            .update_timestamp(user_credits(EP_A))
            .await
            .expect("user credits");
        season.run().await;
        assert_eq!(season.credits(EP_A).await, [(1500.0, 1520.0, true)]);
        let credits = season.credits(EP_B).await;
        assert_eq!(credits.len(), 1, "{credits:?}");
        assert_eq!(credits[0].0, neighbour.0, "{credits:?}");
        assert!((credits[0].1 - neighbour.1).abs() < 0.5, "{credits:?}");
    }

    /// `UnmatchedOrInvalidChapter_StillUsesCombinedDetection` and
    /// `ChapterAction_DoesNotRestrictThePass`: a chapter the credits pattern
    /// does not match, or one under the credits minimum, settles nothing, so
    /// the keyframe analyzer runs, under a Chapter action too.
    #[rstest::rstest]
    #[case::unmatched(vec![("Main", 0), ("Chapter 02", 1600)], AnalyzerAction::Default)]
    #[case::under_the_minimum(vec![("Main", 0), ("Ending", 1795)], AnalyzerAction::Default)]
    #[case::a_chapter_action(vec![("Main", 0), ("Chapter 02", 1600)], AnalyzerAction::Chapter)]
    #[tokio::test]
    async fn a_chapter_that_settles_nothing_leaves_combined_detection(
        #[case] chapters: Vec<(&'static str, i64)>,
        #[case] action: AnalyzerAction,
    ) {
        let season = Season::new(CREDITS_ONLY, false, chapters, roll(350.0)).await;
        season
            .task
            .actions
            .set_analyzer_actions(SEASON, &[(MODE, action)])
            .await
            .expect("action");
        season.run().await;
        assert_eq!(season.page_scans(), 2);
        for id in [EP_A, EP_B] {
            assert_eq!(season.credits(id).await, [(1700.0, 1800.0, false)]);
        }
    }

    /// `FingerprintFailure_WritesTheOtherCandidatesAndSettlesTheEpisode` and
    /// `ChromaprintOnlyFailure_LeavesTheEpisodesRetriable`: a failed print
    /// costs the episode its Chromaprint candidate; the roll settles it, and
    /// with no other candidate it is left unrecorded for the next pass.
    #[rstest::rstest]
    #[case::a_roll_settles(roll(350.0), Some((1700.0, 1800.0)))]
    #[case::nothing_else_retries(FakeFfmpeg::default(), None)]
    #[tokio::test]
    async fn a_failed_print_costs_only_its_candidate(
        #[case] ffmpeg: FakeFfmpeg,
        #[case] expected: Option<(f64, f64)>,
    ) {
        let mut season = Season::new(CREDITS_ONLY, true, Vec::new(), ffmpeg).await;
        season.task.fingerprinter = Some(Arc::new(FailingPrints));
        season.run().await;
        for id in [EP_A, EP_B] {
            let credits: Vec<(f64, f64)> = season
                .credits(id)
                .await
                .into_iter()
                .map(|(start, end, _)| (start, end))
                .collect();
            assert_eq!(credits, expected.into_iter().collect::<Vec<_>>());
        }
        let recorded = if expected.is_some() {
            HashSet::from([EP_A, EP_B])
        } else {
            HashSet::new()
        };
        assert_eq!(season.recorded().await, recorded);
    }

    /// `SettledSibling_WhoseCandidateIsAlreadyStored_IsNotRescanned` and
    /// `SettledSibling_WhoseCandidateReachesOutsideStoredCredits_IsRecombined`:
    /// a new episode reruns the comparison over an analysed sibling's cached
    /// print; the sibling keeps credits that hold its re-derived candidate,
    /// and is recombined when the candidate reaches outside them.
    #[rstest::rstest]
    #[case::covered((1340.0, 1410.0), (1340.0, 1410.0))]
    #[case::reaching_outside((1360.0, 1380.0), (1350.0, 1399.5))]
    #[tokio::test]
    async fn a_settled_sibling_is_recombined_only_past_its_credits(
        #[case] stored: (f64, f64),
        #[case] expected: (f64, f64),
    ) {
        let config = r#"{"ScanIntroduction":false,"ScanRecap":false,"ScanPreview":false,"ScanCommercial":false}"#;
        let season = Season::new(config, true, Vec::new(), FakeFfmpeg::default()).await;
        season.run().await;
        let row = season
            .task
            .actions
            .segments(EP_A)
            .await
            .expect("rows")
            .into_iter()
            .find(|s| s.mode == MODE)
            .expect("credits");
        season
            .task
            .actions
            .update_timestamp(StoredSegment {
                start: stored.0,
                end: stored.1,
                ..row
            })
            .await
            .expect("stored");
        // As a new episode: its analysis forgotten, its credits pending.
        season
            .task
            .actions
            .forget_items(&[EP_B], true)
            .await
            .expect("reopen");
        season.run().await;
        let credits = season.credits(EP_A).await;
        assert_eq!(credits.len(), 1, "{credits:?}");
        assert_eq!(credits[0].0, expected.0, "{credits:?}");
        assert!((credits[0].1 - expected.1).abs() < 0.5, "{credits:?}");
    }

    /// `PreviouslyFailedEpisodes_NoCandidates_ClearStaleSegmentsAndSettle`,
    /// and a result the store refuses whole (credits over the stored intro):
    /// upstream's replace keeps the standing rows then, so a row under the
    /// current hash stays and only a stale one goes, with the pass's cleanup.
    #[rstest::rstest]
    #[case::no_candidates(false, false, false, false)]
    #[case::no_candidates_over_current_credits(false, false, true, false)]
    #[case::every_part_refused(true, true, false, false)]
    #[case::every_part_refused_over_current_credits(true, true, true, true)]
    #[tokio::test]
    async fn a_settled_episode_without_credits_kept(
        #[case] chromaprint: bool,
        #[case] overlapping_intro: bool,
        #[case] current: bool,
        #[case] stays: bool,
    ) {
        let season =
            Season::new(CREDITS_ONLY, chromaprint, Vec::new(), FakeFfmpeg::default()).await;
        let config: IntroSkipperConfig = serde_json::from_str(CREDITS_ONLY).expect("config");
        let hash = if current {
            config_hash::analysis(
                &config,
                MODE,
                AnalyzerAction::Default,
                chromaprint,
                &config_hash::SeasonInputs::default(),
            )
        } else {
            "OLD".to_owned()
        };
        let actions = &season.task.actions;
        actions
            .update_timestamp(StoredSegment {
                item_id: EP_A,
                mode: MODE,
                start: 1600.0,
                end: 1700.0,
                is_user_provided: false,
                source: ferrofin_model::intro_skipper::SegmentSource::BlackFrame,
                config_hash: hash,
            })
            .await
            .expect("standing");
        if overlapping_intro {
            for id in [EP_A, EP_B] {
                actions
                    .update_timestamp(StoredSegment {
                        mode: Mode::Introduction,
                        start: 1340.0,
                        end: 1410.0,
                        ..user_credits(id)
                    })
                    .await
                    .expect("intro");
            }
        }
        season.run().await;
        let expected: &[(f64, f64, bool)] = if stays {
            &[(1600.0, 1700.0, false)]
        } else {
            &[]
        };
        assert_eq!(season.credits(EP_A).await, expected);
        assert_eq!(season.recorded().await, HashSet::from([EP_A, EP_B]));
    }

    /// The single-slot store keeps the earliest part it admits: a part over
    /// the stored intro is refused, as `12.0`'s admission refuses it, and the
    /// roll after it is kept instead of being lost with it.
    #[tokio::test]
    async fn a_refused_part_leaves_the_slot_to_the_next() {
        let season = Season::new(CREDITS_ONLY, true, Vec::new(), roll(400.0)).await;
        for id in [EP_A, EP_B] {
            season
                .task
                .actions
                .update_timestamp(StoredSegment {
                    item_id: id,
                    mode: Mode::Introduction,
                    start: 1340.0,
                    end: 1410.0,
                    is_user_provided: true,
                    source: ferrofin_model::intro_skipper::SegmentSource::User,
                    config_hash: String::new(),
                })
                .await
                .expect("intro");
        }
        season.run().await;
        for id in [EP_A, EP_B] {
            assert_eq!(season.credits(id).await, [(1750.0, 1800.0, false)]);
        }
        assert_eq!(season.recorded().await, HashSet::from([EP_A, EP_B]));
    }

    /// `c0ce71d` (PR 1096): a settled-season reset empties the Credits list
    /// but keeps the automatic credits rows as fallbacks until the pass
    /// settles each episode, while the other modes it resets lose theirs.
    #[tokio::test]
    async fn a_settled_reset_keeps_the_credits_rows() {
        let h = harness(&TWO_EPISODES, true, CREDITS_ONLY, false).await;
        let row = |mode| StoredSegment {
            item_id: EP_A,
            mode,
            start: 1500.0,
            end: 1800.0,
            is_user_provided: false,
            source: ferrofin_model::intro_skipper::SegmentSource::Chromaprint,
            config_hash: "HASH".to_owned(),
        };
        for mode in [MODE, Mode::Recap] {
            h.task
                .actions
                .update_timestamp(row(mode))
                .await
                .expect("row");
            h.task
                .actions
                .set_episode_ids(SEASON, mode, &[EP_A], "HASH", "K")
                .await
                .expect("recorded");
        }
        h.task
            .reset_settled(SEASON, &[EP_A], &[MODE, Mode::Recap])
            .await
            .expect("reset");
        let rows = h.task.actions.segments(EP_A).await.expect("rows");
        assert_eq!(rows, [row(MODE)]);
        let states = h.task.actions.season_states(SEASON).await.expect("states");
        assert!(states[&MODE].episode_ids.is_empty());
        assert!(states[&Mode::Recap].episode_ids.is_empty());
    }
}
