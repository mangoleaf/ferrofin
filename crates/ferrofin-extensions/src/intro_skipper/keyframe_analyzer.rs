//! The keyframe credits analyzer, the default — port of the plugin's
//! `Analyzers/Credits/KeyframeAnalyzer` (intro-skipper `12.0` `e29a760`;
//! PR 907 made it the default, `UseLegacyBlackFrameAnalyzer` opts back).
//!
//! One keyframe scan of the credits window gives every page its black
//! percentage and visual. Black rolls come from black-frame evidence:
//! scenes of black keyframes ([`KeyframeScan::scenes`]), started after their
//! dark grey lead-in, kept only when lettered on more than half their pages,
//! ended at their roll end and started on the cut before their first page.
//! At most one card run comes from the visuals. The candidates are combined
//! ([`credits_combiner::combine`]) into the parts to store. Times are
//! relative to the credits window's start until a candidate is made.

use ferrofin_model::intro_skipper::AnalysisMode as Mode;
use ferrofin_traits::error::ServiceError;

use super::credits_combiner::{self, Candidate, Source};
use super::engine::Item;
use super::keyframe_scan::{
    self, CardKind, CardPage, CreditScene, KeyframeScan, TEXT_CONTRAST_MINIMUM, is_card_like,
    is_lettered, is_solid_white,
};
use super::queue::QueuedEpisode;
use super::{DetectSegmentsTask, IntroSkipperConfig};
use crate::ffmpeg::{BlackInterval, KeyframePage, KeyframeVisual, ProcessError};

/// Black sits at 16 on a limited-range source and lower on a full-range
/// one, so 16 is the floor; a scene whose black keyframes typically sit
/// higher has lifted blacks and sets its own level.
const LIMITED_RANGE_BLACK: f64 = 16.0;

/// A couple of levels over the black level is encoder noise, more is a dark
/// grey scene.
const BLACK_LEVEL_TOLERANCE: f64 = 2.0;

/// Mean saturation under which a dark lettered page is a roll page.
const ROLL_SATURATION_MAXIMUM: f64 = 0.25;

/// A dim keyframe with a mean saturation in this band and nothing at or over
/// [`DARK_PICTURE_LUMA_MAXIMUM`] is a dark picture rather than lettering.
const DARK_PICTURE_SATURATION_MINIMUM: f64 = 1.0;
const DARK_PICTURE_SATURATION_MAXIMUM: f64 = 8.0;
const DARK_PICTURE_LUMA_MAXIMUM: f64 = 200.0;

/// `DetectBlackFrameCreditsAsync`'s result: the black-frame candidates
/// (absolute), every probed scene from its refined start to its roll end
/// (relative; empty when none met the minimum), and the lead-ins and
/// lettering-gate rejections (relative).
type BlackFrameCredits = (Vec<(f64, f64)>, Vec<(f64, f64)>, Vec<(f64, f64)>);

impl DetectSegmentsTask {
    /// The keyframe analyzer in the chain's black-frame slot: each item still
    /// needing credits gets its candidates combined, adjusted and stored. A
    /// failed keyframe scan or adjustment leaves the item failed (PR 948).
    /// `derives_preview` is a season that derives its previews from the
    /// credits end, whose credits leave the tail a short preview needs.
    pub(super) async fn keyframe_analyzer(
        &self,
        items: &mut [Item],
        config: &IntroSkipperConfig,
        derives_preview: bool,
    ) -> Result<(), ServiceError> {
        let reach = derives_preview.then(|| {
            credits_combiner::preview_window_end_reach(
                config.minimum_credits_duration,
                config.minimum_preview_duration,
            )
        });
        for item in items.iter_mut().filter(|i| i.needs_analysis(Mode::Credits)) {
            let candidates = match self.detect_keyframe_credits(&item.entry, config).await {
                Ok(candidates) => candidates,
                Err(err) => {
                    item.failed(Mode::Credits, &err);
                    continue;
                }
            };
            let window_end = credits_window_end(&item.entry);
            let parts = credits_combiner::combine(
                &candidates,
                window_end,
                config.minimum_credits_duration,
                reach,
            );
            // shortcut: the store keeps one credits segment per episode, so
            // the earliest part that stays valid once adjusted stands for
            // upstream's several; store every part when the store keeps more.
            let mut found = None;
            for ((start, end), _) in parts {
                let snap = config.adjust_intro_based_on_chapters;
                match self
                    .adjust_intro_times(&item.entry, Mode::Credits, (start, end), config, snap)
                    .await
                {
                    Ok((start, end)) if end > 0.0 && end > start => {
                        found = Some(Ok((start, end)));
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        found = Some(Err(err));
                        break;
                    }
                }
            }
            match found {
                Some(Ok(credits)) => self.store_segment(item, Mode::Credits, credits).await?,
                Some(Err(err)) => item.failed(Mode::Credits, &err),
                None => {
                    tracing::debug!(item = item.entry.name, "intro skipper: no keyframe credits");
                }
            }
        }
        Ok(())
    }

    /// `DetectCreditsAsync`: one episode's credits candidates, absolute:
    /// black-frame candidates and at most one card run (with
    /// `DetectNonBlackCredits`). A failed keyframe scan fails the detection;
    /// a failed interval probe or cut decode falls back.
    pub(super) async fn detect_keyframe_credits(
        &self,
        entry: &QueuedEpisode,
        config: &IntroSkipperConfig,
    ) -> Result<Vec<Candidate>, ProcessError> {
        let pages = self.keyframe_pages(entry, config).await?;
        if pages.is_empty() {
            return Ok(Vec::new());
        }
        let scan = KeyframeScan::normalize(&pages, config.black_frame_minimum_percentage);
        let (credits, scenes, rejected) = self
            .keyframe_black_frame_credits(entry, &scan, config)
            .await;
        let mut candidates: Vec<Candidate> = credits
            .into_iter()
            .map(|credits| (credits, Source::BlackFrame))
            .collect();
        if config.detect_non_black_credits
            && let Some((start, end)) = keyframe_scan::find_card_run(
                &stamp_card_kinds(&scan, &scenes, &rejected),
                config.minimum_credits_duration,
            )
        {
            // The run starts on one of the pages, so its first page is found
            // by time, exactly.
            let start = match pages
                .iter()
                .position(|page| page.time.total_cmp(&start).is_eq())
            {
                Some(index) if config.refine_credits_boundary => {
                    self.cut_start(entry, &pages, index, config).await
                }
                _ => start,
            };
            let offset = entry.credits_fingerprint_start;
            candidates.push(((start + offset, end + offset), Source::KeyframeVisuals));
        }
        Ok(candidates)
    }

    /// `DetectBlackFrameCreditsAsync`: scenes (rule 1), trimmed after their
    /// lead-in (rule 2), gated on lettering (rule 3); every verified scene
    /// and every scene after the last of them whose range from its start to
    /// its roll end (rule 6) meets the minimum is a candidate (rule 5), from
    /// its cut start (rule 4). With no verified scene, the scenes are walked
    /// latest first and only the first that meets the minimum is one.
    async fn keyframe_black_frame_credits(
        &self,
        entry: &QueuedEpisode,
        scan: &KeyframeScan<'_>,
        config: &IntroSkipperConfig,
    ) -> BlackFrameCredits {
        let minimum_duration = config.minimum_credits_duration;
        let mut scenes = scan
            .scenes(minimum_duration, async |candidates: &[CreditScene]| {
                self.candidate_intervals(entry, candidates, scan.black_minimum, config)
                    .await
            })
            .await;

        // A dim last shot before the cut to the roll is black to the
        // blackframe filter: the scene starts after such a lead-in, which is
        // a rejected range to the card kinds. A scene that is lead-in to its
        // end, or mostly a tinted dark picture after it, goes whole.
        let mut rejected = Vec::new();
        for i in (0..scenes.len()).rev() {
            let (trimmed, lead_in) = start_after_dark_grey_lead_in(&scenes[i], scan);
            let Some(range) = lead_in else {
                continue;
            };
            rejected.push(range);
            match trimmed {
                Some(scene) => scenes[i] = scene,
                None => {
                    scenes.remove(i);
                }
            }
        }

        // A scene lettered on no more than half its pages is a gap between
        // acts, such as a cut to a commercial break.
        let scenes: Vec<(CreditScene, Option<bool>)> = scenes
            .into_iter()
            .map(|scene| {
                let lettered = is_mostly_lettered(&scene, scan);
                (scene, lettered)
            })
            .collect();
        rejected.extend(
            scenes
                .iter()
                .filter(|(_, lettered)| *lettered == Some(false))
                .map(|(scene, _)| (scene.start_time, scene.end_time)),
        );
        let scenes: Vec<(CreditScene, Option<bool>)> = scenes
            .into_iter()
            .filter(|(_, lettered)| *lettered != Some(false))
            .collect();
        if scenes.is_empty() {
            return (Vec::new(), Vec::new(), rejected);
        }

        let last_verified = scenes
            .iter()
            .rposition(|(_, lettered)| *lettered == Some(true));
        let after_last = last_verified.map_or(0, |i| i + 1);
        let to_probe: Vec<CreditScene> = scenes
            .iter()
            .filter(|(_, lettered)| *lettered == Some(true))
            .chain(scenes[after_last..].iter().rev())
            .map(|(scene, _)| *scene)
            .collect();
        let offset = entry.credits_fingerprint_start;
        let mut credits = Vec::new();
        let mut accepted = Vec::new();
        for scene in to_probe {
            let end_time = roll_end(&scene, scan);
            // The minimum reads the range before the cut start, so the frames
            // the cut start adds never lift a short scene over it, and a short
            // scene is not decoded.
            if end_time - scene.start_time < f64::from(minimum_duration) {
                accepted.push((scene.start_time, end_time));
                continue;
            }
            // An interval-supported scene starts on blackdetect's clock and
            // keeps that start when it is earlier than the cut.
            let start = if config.refine_credits_boundary {
                scene.start_time.min(
                    self.cut_start(entry, scan.pages, scene.start_index, config)
                        .await,
                )
            } else {
                scene.start_time
            };
            accepted.push((start, end_time));
            tracing::trace!(
                item = entry.name,
                start = start + offset,
                end = end_time + offset,
                "intro skipper: found valid credits segment"
            );
            credits.push((start + offset, end_time + offset));
            if last_verified.is_none() {
                break;
            }
        }
        // With no candidate no scene is accepted, and the card kinds fall back
        // to the visuals.
        if credits.is_empty() {
            accepted.clear();
        }
        (credits, accepted, rejected)
    }

    /// `CutStartAsync`: where a part whose first page is at `index` starts,
    /// relative: on the cut frame of the keyframe gap before it, or on the
    /// page when it follows no cut, no frame carries the cut, or the gap
    /// cannot be decoded.
    async fn cut_start(
        &self,
        entry: &QueuedEpisode,
        pages: &[KeyframePage],
        index: usize,
        config: &IntroSkipperConfig,
    ) -> f64 {
        let page = &pages[index];
        let (Some((before, after)), Some(visual)) =
            (keyframe_scan::cut_window(pages, index), page.visual)
        else {
            return page.time;
        };
        let offset = entry.credits_fingerprint_start;
        let window = (before + offset, after + offset);
        let cut = self
            .cut_start_between(entry, window, visual.frame_difference, config)
            .await;
        tracing::debug!(
            item = entry.name,
            page_before = window.0,
            page = window.1,
            start = cut.unwrap_or(window.1),
            "intro skipper: cut start between two keyframes"
        );
        cut.map_or(page.time, |cut| cut - offset)
    }

    /// `DetectBlackIntervalsForCandidatesOrEmptyAsync`: `blackdetect` over the
    /// candidates' padded ranges at the scan's black minimum, relative to the
    /// window; none when a probe fails.
    async fn candidate_intervals(
        &self,
        entry: &QueuedEpisode,
        candidates: &[CreditScene],
        minimum: i32,
        config: &IntroSkipperConfig,
    ) -> Vec<BlackInterval> {
        let ranges = interval_probe_ranges(
            candidates,
            config.minimum_credits_duration,
            (entry.credits_fingerprint_start, credits_window_end(entry)),
        );
        let mut intervals = Vec::new();
        for range in ranges {
            match self
                .black_intervals(
                    entry,
                    range,
                    (config.black_frame_threshold, minimum),
                    config,
                )
                .await
            {
                Ok(found) => intervals.extend(found),
                Err(err) => {
                    tracing::debug!(%err, item = entry.name, "intro skipper: black interval detection unavailable");
                    return Vec::new();
                }
            }
        }
        intervals
    }
}

/// `GetFingerprintRange(Credits).End`.
pub(super) fn credits_window_end(entry: &QueuedEpisode) -> f64 {
    if entry.credits_fingerprint_end > 0.0 {
        entry.credits_fingerprint_end
    } else {
        entry.duration
    }
}

/// `BuildIntervalProbeRanges`: each candidate padded by the minimum duration
/// on both sides, clamped to the window (absolute), merged where they
/// overlap.
fn interval_probe_ranges(
    candidates: &[CreditScene],
    minimum_duration: i32,
    (window_start, window_end): (f64, f64),
) -> Vec<(f64, f64)> {
    let padding = f64::from(minimum_duration);
    let mut ranges: Vec<(f64, f64)> = candidates
        .iter()
        .map(|c| {
            (
                window_start.max(window_start + c.start_time - padding),
                window_end.min(window_start + c.end_time + padding),
            )
        })
        .filter(|(start, end)| end - start > 0.0)
        .collect();
    ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(current) if range.0 <= current.1 => current.1 = current.1.max(range.1),
            _ => merged.push(range),
        }
    }
    merged
}

/// `StampCardKinds`: each page that has a visual, with its card kind from
/// the black scenes the black-frame rules accepted and rejected (relative).
/// In order: a solid white page is content; a black page in a rejected range
/// is content; with no accepted scene a card-like page is a card and any
/// other content; a black or card-like page in an accepted scene is a black
/// card; a card-like page that is not black is a card; any other is content.
pub(super) fn stamp_card_kinds(
    scan: &KeyframeScan<'_>,
    accepted: &[(f64, f64)],
    rejected: &[(f64, f64)],
) -> Vec<CardPage> {
    let inside = |ranges: &[(f64, f64)], time: f64| {
        ranges
            .iter()
            .any(|&(start, end)| KeyframeScan::in_scene(start, end, time))
    };
    scan.pages
        .iter()
        .enumerate()
        .filter_map(|(i, page)| {
            let visual = page.visual?;
            let black = scan.is_black(i);
            let card_like = is_card_like(&visual);
            let kind = if is_solid_white(&visual) || (black && inside(rejected, page.time)) {
                CardKind::Content
            } else if accepted.is_empty() {
                if card_like {
                    CardKind::Card
                } else {
                    CardKind::Content
                }
            } else if (black || card_like) && inside(accepted, page.time) {
                CardKind::BlackCard
            } else if card_like && !black {
                CardKind::Card
            } else {
                CardKind::Content
            };
            Some(CardPage {
                time: page.time,
                kind,
            })
        })
        .collect()
}

/// `StartAfterDarkGreyLeadIn`: the scene with its start moved past the
/// leading black keyframes that show dim content, and the lead-in from the
/// earlier of the old start and the first keyframe read to its last
/// keyframe; no scene, and the lead-in to the last keyframe read, when every
/// keyframe read is dim or most of those after the lead-in are a dark
/// picture; the scene unchanged and no lead-in when there is none. The black
/// level is the median darkest tenth of the scene's black keyframes, never
/// below [`LIMITED_RANGE_BLACK`]. A keyframe without a visual ends the
/// lead-in.
fn start_after_dark_grey_lead_in(
    scene: &CreditScene,
    scan: &KeyframeScan<'_>,
) -> (Option<CreditScene>, Option<(f64, f64)>) {
    let pages: Vec<(usize, &KeyframePage)> = scan.black_pages(scene).collect();
    let mut levels: Vec<f64> = pages
        .iter()
        .filter_map(|(_, page)| page.visual.map(|v| v.luma_low))
        .collect();
    if levels.is_empty() {
        return (Some(*scene), None);
    }
    levels.sort_by(f64::total_cmp);
    let black_level = LIMITED_RANGE_BLACK.max(levels[levels.len() / 2]);
    let first_time = pages[0].1.time;
    let lead_in_from = first_time.min(scene.start_time);
    let mut last_lead_in = scene.start_time;
    for (k, &(index, page)) in pages.iter().enumerate() {
        if page
            .visual
            .is_none_or(|visual| !is_dim_content(&visual, black_level))
        {
            let rest: Vec<KeyframeVisual> =
                pages[k..].iter().filter_map(|(_, p)| p.visual).collect();
            let dark = rest
                .iter()
                .filter(|v| is_dark_picture(v, black_level))
                .count();
            if dark * 2 > rest.len() {
                return (None, Some((lead_in_from, pages[pages.len() - 1].1.time)));
            }
            return if k == 0 {
                (Some(*scene), None)
            } else {
                (
                    Some(CreditScene {
                        start_index: index,
                        start_time: page.time,
                        ..*scene
                    }),
                    Some((lead_in_from, last_lead_in)),
                )
            };
        }
        last_lead_in = page.time;
    }
    (None, Some((lead_in_from, last_lead_in)))
}

/// `IsDimContent`: dim content on a black keyframe, a background above the
/// scene's black level, or a 90th percentile above it yet under the
/// lettering contrast (a dim picture behind letterbox bars).
fn is_dim_content(visual: &KeyframeVisual, black_level: f64) -> bool {
    let dim_floor = black_level + BLACK_LEVEL_TOLERANCE;
    visual.luma_low > dim_floor
        || (visual.luma_high > dim_floor && visual.luma_high < black_level + TEXT_CONTRAST_MINIMUM)
}

/// `IsDarkPicture`: dim content with a faint tint and nothing near white.
/// Dense small lettering is dim by the same test, but near white, colourless
/// or strongly coloured.
fn is_dark_picture(visual: &KeyframeVisual, black_level: f64) -> bool {
    is_dim_content(visual, black_level)
        && visual.saturation >= DARK_PICTURE_SATURATION_MINIMUM
        && visual.saturation < DARK_PICTURE_SATURATION_MAXIMUM
        && visual.luma_max < DARK_PICTURE_LUMA_MAXIMUM
}

/// `IsRollPage`: black at the darkest tenth, colourless and lettered. Dense
/// lettering takes roll pages under the black minimum, so black pages can
/// lie more than the run gap apart.
fn is_roll_page(visual: &KeyframeVisual) -> bool {
    visual.luma_low <= LIMITED_RANGE_BLACK + BLACK_LEVEL_TOLERANCE
        && visual.saturation < ROLL_SATURATION_MAXIMUM
        && is_lettered(visual)
}

/// `RollEnd`: the last of the pages after the scene's last black keyframe
/// that are black or roll pages, walked from its end index; a page without a
/// visual stops it, so it never leaves the credits window.
fn roll_end(scene: &CreditScene, scan: &KeyframeScan<'_>) -> f64 {
    let mut last = scene.end_index;
    while let Some(visual) = scan.pages.get(last + 1).and_then(|page| page.visual)
        && (scan.is_black(last + 1) || is_roll_page(&visual))
    {
        last += 1;
    }
    scene.end_time.max(scan.pages[last].time)
}

/// `IsMostlyLettered`: whether most of the scene's black keyframes that have
/// a visual are lettered; `None` when none has one.
fn is_mostly_lettered(scene: &CreditScene, scan: &KeyframeScan<'_>) -> Option<bool> {
    let visuals: Vec<KeyframeVisual> = scan
        .black_pages(scene)
        .filter_map(|(_, page)| page.visual)
        .collect();
    (!visuals.is_empty())
        .then(|| visuals.iter().filter(|v| is_lettered(v)).count() * 2 > visuals.len())
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact fixture times
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ffmpeg::{CutFrame, FakeFfmpeg};
    use crate::intro_skipper::keyframe_scan::tests::keyframes;
    use crate::intro_skipper::keyframe_scan::tests::visuals::{
        self, BIG_TEXT, BLACK, BLACK_AFTER_CUT, BLANK_BLACK, CARD, CONTENT, DARK, DARK_GREY,
        DARK_HIGHLIGHT, DARK_ROOM, DENSE_RED_TEXT, DENSE_TEXT, FLAT_WITH_SUBJECT, LETTERBOXED_DARK,
        LIFTED_BLACK, RED_TEXT, TINTED, WHITE_SCREEN, visual,
    };
    use crate::intro_skipper::tests::{Harness, TWO_EPISODES, harness};

    type Span = (f64, f64, i32, Option<KeyframeVisual>);

    /// `CreateKeyframeAnalyzer` over `KeyframeScan`'s stub: the keyframe
    /// scan reports `pages`, `blackdetect` the `intervals` (relative to the
    /// window, as upstream's stub takes them), and the cut decodes the
    /// `cut_frames` (absolute) in their window.
    struct Fixture {
        task: DetectSegmentsTask,
        fake: Arc<FakeFfmpeg>,
        entry: QueuedEpisode,
        config: IntroSkipperConfig,
        _harness: Harness,
    }

    impl Fixture {
        async fn new(
            fake: FakeFfmpeg,
            credits_start: f64,
            configure: impl FnOnce(&mut IntroSkipperConfig),
        ) -> Self {
            Self::with_window(fake, credits_start, credits_start + 1800.0, configure).await
        }

        async fn with_window(
            fake: FakeFfmpeg,
            credits_start: f64,
            credits_end: f64,
            configure: impl FnOnce(&mut IntroSkipperConfig),
        ) -> Self {
            let h = harness(&TWO_EPISODES, true, "{}", false).await;
            let fake = Arc::new(FakeFfmpeg {
                intervals: fake
                    .intervals
                    .iter()
                    .map(|i| BlackInterval {
                        start: i.start + credits_start,
                        end: i.end + credits_start,
                    })
                    .collect(),
                ..fake
            });
            let task = DetectSegmentsTask {
                ffmpeg: Arc::clone(&fake) as Arc<dyn crate::ffmpeg::FfmpegService>,
                ..h.task.clone()
            };
            let mut config = IntroSkipperConfig {
                cache_fingerprints: false,
                ..IntroSkipperConfig::default()
            };
            configure(&mut config);
            let queued = task.queue(&config, None).await.expect("queue");
            let entry = QueuedEpisode {
                duration: credits_end.max(credits_start + 1800.0),
                credits_fingerprint_start: credits_start,
                credits_fingerprint_end: credits_end,
                ..queued[0].1[0].clone()
            };
            Self {
                task,
                fake,
                entry,
                config,
                _harness: h,
            }
        }

        /// `KeyframeCandidates`: every candidate, as `(source, start, end)`.
        async fn candidates(&self) -> Vec<(Source, f64, f64)> {
            self.task
                .detect_keyframe_credits(&self.entry, &self.config)
                .await
                .expect("detect")
                .into_iter()
                .map(|((start, end), source)| (source, round(start), round(end)))
                .collect()
        }

        /// The interval scans and cut decodes, as `(kind, start, end)`.
        fn calls(&self) -> Vec<(&'static str, f64, f64)> {
            self.fake
                .log
                .lock()
                .expect("log")
                .iter()
                .filter(|call| call.0 == "intervals" || call.0 == "cut")
                .map(|call| (call.0, round(call.2), round(call.3)))
                .collect()
        }

        fn page_scans(&self) -> usize {
            self.fake
                .log
                .lock()
                .expect("log")
                .iter()
                .filter(|call| call.0 == "pages")
                .count()
        }
    }

    fn round(value: f64) -> f64 {
        (value * 1e6).round() / 1e6
    }

    fn scan(pages: Vec<KeyframePage>) -> FakeFfmpeg {
        FakeFfmpeg {
            pages,
            ..FakeFfmpeg::default()
        }
    }

    fn scan_with_intervals(pages: Vec<KeyframePage>, intervals: &[(f64, f64)]) -> FakeFfmpeg {
        FakeFfmpeg {
            pages,
            intervals: intervals
                .iter()
                .map(|&(start, end)| BlackInterval { start, end })
                .collect(),
            ..FakeFfmpeg::default()
        }
    }

    /// `CutFrames`: 24 frames a second over `window` (absolute), each 1 from
    /// the frame before, the first 0 and the frame `cut` after the start 40.
    fn cut_frames(window: (f64, f64), cut: usize) -> Vec<CutFrame> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let count = ((window.1 - window.0) * 24.0).round() as usize;
        #[allow(clippy::cast_precision_loss)]
        (0..count)
            .map(|i| CutFrame {
                time: window.0 + i as f64 / 24.0,
                visual: KeyframeVisual {
                    frame_difference: if i == 0 {
                        0.0
                    } else if i == cut {
                        40.0
                    } else {
                        1.0
                    },
                    ..BLACK
                },
            })
            .collect()
    }

    fn page(time: f64, black_percentage: i32, visual: Option<KeyframeVisual>) -> KeyframePage {
        KeyframePage {
            time,
            black_percentage,
            visual,
        }
    }

    /// `Times`: `from` to `to` inclusive by `step`.
    fn times(from: f64, to: f64, step: f64) -> Vec<f64> {
        let mut out = Vec::new();
        let mut t = from;
        while t <= to + 1e-9 {
            out.push(t);
            t += step;
        }
        out
    }

    fn no_refine(config: &mut IntroSkipperConfig) {
        config.refine_credits_boundary = false;
    }

    /// `CutAfterDarkGreyLeadIn`: a dark grey lead-in to 28, then a roll whose
    /// first page, at 30, follows a cut.
    fn cut_after_dark_grey_lead_in() -> Vec<KeyframePage> {
        keyframes(
            20.0,
            54.0,
            2.0,
            &[
                (20.0, 28.0, 95, Some(DARK_GREY)),
                (30.0, 30.0, 95, Some(BLACK_AFTER_CUT)),
                (32.0, 54.0, 95, Some(BLACK)),
            ],
        )
    }

    fn roll(spans: &[Span]) -> Vec<KeyframePage> {
        keyframes(20.0, 54.0, 0.5, spans)
    }

    fn every(from: f64, to: f64, pick: impl Fn(f64) -> KeyframeVisual) -> Vec<KeyframePage> {
        times(from, to, 0.5)
            .into_iter()
            .map(|t| page(t, 95, Some(pick(t))))
            .collect()
    }

    /// `DetectCreditsAsync_GatesBlackScenesOnTheirVisuals`: a dense black
    /// roll at 20 to 54 whose visuals decide.
    #[rstest::rstest]
    #[case::black(roll(&[(20.0, 54.0, 95, Some(BLACK))]), Some(120.0))]
    #[case::tinted(roll(&[(20.0, 54.0, 95, Some(TINTED))]), None)]
    #[case::saturated_background(roll(&[(20.0, 54.0, 95, Some(visual(16.0, 16.0, 16.0, 235.0, 30.0, 0.0)))]), Some(120.0))]
    #[case::blank(roll(&[(20.0, 54.0, 95, Some(BLANK_BLACK))]), None)]
    #[case::one_page(roll(&[(30.0, 30.0, 95, Some(BLACK)), (20.0, 54.0, 95, Some(BLANK_BLACK))]), None)]
    #[case::most_pages(every(20.0, 54.0, |t| if (t - 20.0) % 1.5 == 0.0 { BLANK_BLACK } else { BLACK }), Some(120.0))]
    #[case::half_the_pages(every(20.0, 54.0, |t| if (t - 20.0) % 1.0 == 0.0 { BLANK_BLACK } else { BLACK }), None)]
    #[case::none(roll(&[(20.0, 54.0, 95, None)]), Some(120.0))]
    #[case::dense_text(roll(&[(20.0, 54.0, 89, Some(DENSE_TEXT))]), None)]
    #[case::red_text(roll(&[(20.0, 54.0, 95, Some(RED_TEXT))]), Some(120.0))]
    #[case::dense_red_text(roll(&[(20.0, 54.0, 89, Some(DENSE_RED_TEXT))]), Some(120.0))]
    #[case::dark_highlight(roll(&[(20.0, 54.0, 95, Some(DARK_HIGHLIGHT))]), None)]
    #[case::cut_then_highlight(roll(&[(20.0, 37.0, 95, Some(BLANK_BLACK)), (37.5, 54.0, 95, Some(DARK_HIGHLIGHT))]), None)]
    #[case::dark_grey_lead_in(roll(&[(20.0, 29.5, 95, Some(DARK_GREY)), (30.0, 54.0, 95, Some(BLACK))]), Some(130.0))]
    #[case::lifted_blacks(roll(&[(20.0, 54.0, 95, Some(LIFTED_BLACK))]), Some(120.0))]
    #[case::mixed_black_levels(roll(&[(20.0, 33.5, 95, Some(LIFTED_BLACK)), (34.0, 54.0, 95, Some(BLACK))]), Some(134.0))]
    #[case::letterboxed_dark_lead_in(roll(&[(20.0, 29.5, 89, Some(LETTERBOXED_DARK)), (30.0, 54.0, 95, Some(BLACK))]), Some(130.0))]
    #[case::letterboxed_dark_majority(roll(&[(20.0, 37.5, 89, Some(LETTERBOXED_DARK)), (38.0, 54.0, 95, Some(BLACK))]), Some(138.0))]
    #[case::big_text(roll(&[(20.0, 54.0, 89, Some(BIG_TEXT))]), Some(120.0))]
    #[case::dense_first_pages(roll(&[(20.0, 23.5, 89, Some(DENSE_TEXT)), (24.0, 54.0, 95, Some(BLACK))]), Some(124.0))]
    #[case::dark_picture_after_a_black_head(roll(&[(20.0, 20.0, 95, Some(visual(15.0, 17.0, 19.0, 179.0, 1.1, 0.0))), (20.5, 54.0, 95, Some(visual(15.0, 17.0, 26.0, 100.0, 2.0, 0.0)))]), None)]
    #[case::dense_white_text_on_a_tint(roll(&[(20.0, 20.0, 95, Some(BLACK)), (20.5, 54.0, 95, Some(visual(10.0, 16.0, 37.0, 241.0, 1.2, 0.0)))]), Some(120.0))]
    #[case::dense_warm_grey_text(roll(&[(20.0, 20.0, 95, Some(BLACK)), (20.5, 54.0, 95, Some(visual(16.0, 16.0, 30.0, 150.0, 0.9, 0.0)))]), Some(120.0))]
    #[case::dense_coloured_text(roll(&[(20.0, 20.0, 95, Some(BLACK)), (20.5, 54.0, 95, Some(visual(16.0, 16.0, 60.0, 177.0, 12.0, 0.0)))]), Some(120.0))]
    #[case::tinted_dark_lead_in_majority(roll(&[(20.0, 37.5, 95, Some(visual(16.0, 16.0, 32.0, 150.0, 3.0, 0.0))), (38.0, 54.0, 95, Some(BLACK))]), Some(138.0))]
    #[case::an_eighth_dark_picture(every(20.0, 54.0, |t| if (t - 20.0) % 4.0 == 0.5 { visual(16.0, 16.0, 26.0, 100.0, 2.0, 0.0) } else { BLACK }), Some(120.0))]
    #[tokio::test]
    async fn black_scenes_are_gated_on_their_visuals(
        #[case] pages: Vec<KeyframePage>,
        #[case] expected_start: Option<f64>,
    ) {
        let fixture = Fixture::new(scan(pages), 100.0, no_refine).await;
        let expected: Vec<(Source, f64, f64)> = expected_start
            .map(|start| (Source::BlackFrame, start, 154.0))
            .into_iter()
            .collect();
        assert_eq!(fixture.candidates().await, expected);
    }

    /// `DetectCreditsAsync_TrimmedScene_StartsOnTheCut`.
    #[tokio::test]
    async fn a_trimmed_scene_starts_on_the_cut() {
        let fake = FakeFfmpeg {
            cut_frames: cut_frames((128.0, 130.0), 24),
            ..scan(cut_after_dark_grey_lead_in())
        };
        let fixture = Fixture::new(fake, 100.0, |_| ()).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::BlackFrame, 129.0, 154.0)]
        );
        assert_eq!(fixture.calls(), [("cut", 128.0, 130.0)]);
    }

    /// `DetectCreditsAsync_MinimumReadsTheSceneBeforeTheCutStart`.
    #[rstest::rstest]
    #[case(44.0, None)]
    #[case(46.0, Some(128.5))]
    #[tokio::test]
    async fn the_minimum_reads_the_scene_before_the_cut_start(
        #[case] last_roll_page: f64,
        #[case] expected_start: Option<f64>,
    ) {
        let fake = FakeFfmpeg {
            cut_frames: cut_frames((128.0, 130.0), 12),
            ..scan(keyframes(
                20.0,
                56.0,
                2.0,
                &[
                    (20.0, 28.0, 95, Some(DARK_GREY)),
                    (30.0, 30.0, 95, Some(BLACK_AFTER_CUT)),
                    (32.0, last_roll_page, 95, Some(BLACK)),
                ],
            ))
        };
        let fixture = Fixture::new(fake, 100.0, |_| ()).await;
        let expected: Vec<(Source, f64, f64)> = expected_start
            .map(|start| (Source::BlackFrame, start, last_roll_page + 100.0))
            .into_iter()
            .collect();
        assert_eq!(fixture.candidates().await, expected);
        let decodes: Vec<(&str, f64, f64)> = expected_start
            .map(|_| ("cut", 128.0, 130.0))
            .into_iter()
            .collect();
        assert_eq!(fixture.calls(), decodes);
    }

    /// `DetectCreditsAsync_CutStartDecodesEachProbedScene`.
    #[tokio::test]
    async fn the_cut_start_decodes_each_probed_scene() {
        let mut frames = cut_frames((120.0, 122.0), 24);
        frames.extend(cut_frames((164.0, 166.0), 24));
        let fake = FakeFfmpeg {
            cut_frames: frames,
            ..scan(keyframes(
                20.0,
                94.0,
                2.0,
                &[
                    (20.0, 20.0, 95, Some(DARK_GREY)),
                    (22.0, 22.0, 95, Some(BLACK_AFTER_CUT)),
                    (24.0, 40.0, 95, Some(BLACK)),
                    (64.0, 64.0, 95, Some(DARK_GREY)),
                    (66.0, 66.0, 95, Some(BLACK_AFTER_CUT)),
                    (68.0, 94.0, 95, Some(BLACK)),
                ],
            ))
        };
        let fixture = Fixture::new(fake, 100.0, |_| ()).await;
        assert_eq!(
            fixture.candidates().await,
            [
                (Source::BlackFrame, 121.0, 140.0),
                (Source::BlackFrame, 165.0, 194.0)
            ]
        );
        assert_eq!(
            fixture.calls(),
            [("cut", 120.0, 122.0), ("cut", 164.0, 166.0)]
        );
    }

    /// `DetectCreditsAsync_CutStartIsCached` and
    /// `DetectCreditsAsync_FailedCutDecode_KeepsTheKeyframeStartUncached`.
    #[rstest::rstest]
    #[case::decoded(false, 129.0, 1)]
    #[case::failed(true, 130.0, 2)]
    #[tokio::test]
    async fn the_cut_start_is_cached_and_a_failed_decode_is_not(
        #[case] fail_cut: bool,
        #[case] start: f64,
        #[case] decodes: usize,
    ) {
        let fake = FakeFfmpeg {
            cut_frames: cut_frames((128.0, 130.0), 24),
            cut_error: fail_cut.then(|| ProcessError::Failed("cut decode failed".to_owned())),
            ..scan(cut_after_dark_grey_lead_in())
        };
        let fixture = Fixture::new(fake, 100.0, |c| c.cache_fingerprints = true).await;
        let first = fixture.candidates().await;
        let second = fixture.candidates().await;
        assert_eq!(first, [(Source::BlackFrame, start, 154.0)]);
        assert_eq!(first, second);
        assert_eq!(fixture.calls(), vec![("cut", 128.0, 130.0); decodes]);
    }

    /// `DetectCreditsAsync_WithoutBoundaryRefinement_DecodesNoCut`.
    #[tokio::test]
    async fn without_boundary_refinement_no_cut_is_decoded() {
        let fake = FakeFfmpeg {
            cut_frames: cut_frames((128.0, 130.0), 24),
            ..scan(cut_after_dark_grey_lead_in())
        };
        let fixture = Fixture::new(fake, 100.0, no_refine).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::BlackFrame, 130.0, 154.0)]
        );
        assert_eq!(fixture.calls(), Vec::<(&str, f64, f64)>::new());
    }

    /// `DetectCreditsAsync_TrimmedLeadInDoesNotComeBackAsCards`.
    #[tokio::test]
    async fn a_trimmed_lead_in_does_not_come_back_as_cards() {
        let pages = keyframes(
            20.0,
            45.0,
            0.5,
            &[
                (20.0, 31.5, 95, Some(DARK_GREY)),
                (32.0, 45.0, 95, Some(BLACK)),
            ],
        );
        let fixture = Fixture::new(scan(pages), 100.0, no_refine).await;
        assert_eq!(fixture.candidates().await, Vec::<(Source, f64, f64)>::new());
    }

    /// `DetectCreditsAsync_RollPagesUnderTheMinimum_ExtendTheScene`,
    /// `DetectCreditsAsync_PagesThatAreNotRollPages_DoNotExtendTheScene`.
    #[rstest::rstest]
    #[case::roll_pages(DENSE_TEXT, 180.0)]
    #[case::coloured(visual(16.0, 16.0, 74.0, 244.0, 0.5, 0.0), 140.0)]
    #[case::darkest_tenth_three_levels_above_black(
        visual(16.0, 19.0, 74.0, 244.0, 0.0, 0.0),
        140.0
    )]
    #[case::not_lettered(visual(16.0, 16.0, 20.0, 60.0, 0.0, 0.0), 140.0)]
    #[tokio::test]
    async fn roll_pages_under_the_minimum_extend_the_scene(
        #[case] after: KeyframeVisual,
        #[case] end: f64,
    ) {
        let pages = keyframes(
            0.0,
            90.0,
            2.0,
            &[
                (0.0, 18.0, 0, Some(CONTENT)),
                (20.0, 40.0, 95, Some(BLACK)),
                (42.0, 80.0, 80, Some(after)),
                (82.0, 90.0, 0, Some(CONTENT)),
            ],
        );
        let fixture = Fixture::new(scan(pages), 100.0, no_refine).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::BlackFrame, 120.0, end)]
        );
    }

    /// `DetectCreditsAsync_RollEnd_CountsTowardTheMinimum`.
    #[tokio::test]
    async fn the_roll_end_counts_toward_the_minimum() {
        let pages = keyframes(
            0.0,
            90.0,
            2.0,
            &[
                (0.0, 18.0, 0, Some(CONTENT)),
                (20.0, 28.0, 95, Some(DARK_GREY)),
                (30.0, 40.0, 95, Some(BLACK)),
                (42.0, 60.0, 80, Some(DENSE_TEXT)),
                (62.0, 90.0, 0, Some(CONTENT)),
            ],
        );
        let fixture = Fixture::new(scan(pages), 100.0, no_refine).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::BlackFrame, 130.0, 160.0)]
        );
    }

    /// `DetectCreditsAsync_LighterTailStaysInTheScene` and
    /// `DetectCreditsAsync_SceneWithoutVisualEvidenceIsKept`.
    #[rstest::rstest]
    #[case::a_lighter_tail(keyframes(20.0, 54.0, 0.5, &[(20.0, 39.5, 95, Some(BLACK)), (40.0, 54.0, 95, Some(LIFTED_BLACK))]))]
    #[case::no_visual_evidence(keyframes(0.0, 54.0, 0.5, &[(20.0, 54.0, 95, None)]))]
    #[tokio::test]
    async fn the_scene_is_kept_whole(#[case] pages: Vec<KeyframePage>) {
        let fixture = Fixture::new(scan(pages), 100.0, no_refine).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::BlackFrame, 120.0, 154.0)]
        );
    }

    /// `DetectCreditsAsync_RejectedGapDoesNotComeBackAsCards`.
    #[rstest::rstest]
    #[case::one_page(keyframes(20.0, 54.0, 0.5, &[(30.0, 30.0, 95, Some(BLACK)), (20.0, 54.0, 95, Some(BLANK_BLACK))]))]
    #[case::half_the_pages(every(20.0, 54.0, |t| if (t - 20.0) % 1.0 == 0.0 { BLANK_BLACK } else { BLACK }))]
    #[case::cut_then_highlight(keyframes(20.0, 54.0, 0.5, &[(20.0, 37.0, 95, Some(BLANK_BLACK)), (37.5, 54.0, 95, Some(DARK_HIGHLIGHT))]))]
    #[case::dark_room(keyframes(20.0, 54.0, 0.5, &[(20.0, 54.0, 95, Some(DARK_ROOM))]))]
    #[tokio::test]
    async fn a_rejected_gap_does_not_come_back_as_cards(#[case] pages: Vec<KeyframePage>) {
        let fixture = Fixture::new(scan(pages), 100.0, no_refine).await;
        assert_eq!(fixture.candidates().await, Vec::<(Source, f64, f64)>::new());
    }

    /// `DetectCreditsAsync_MultipleSparseScenesRequireBlackIntervalSupport`,
    /// `DetectCreditsAsync_UnconfirmedProbePreservesKeyframeScenes` and
    /// `DetectCreditsAsync_SparseProbePreservesDenseSceneAndItsCardRun`.
    #[rstest::rstest]
    #[case::multiple_sparse_scenes_require_support(
        [vec![page(0.0, 10, Some(CONTENT))], keyframes(10.0, 30.0, 10.0, &[(10.0, 30.0, 96, Some(BLACK))]), vec![page(100.0, 10, Some(CONTENT))], keyframes(110.0, 130.0, 10.0, &[(110.0, 130.0, 96, Some(BLACK))])].concat(),
        vec![(10.0, 30.0)],
        vec![(Source::BlackFrame, 10.0, 30.0)],
        vec![(0.0, 45.0), (95.0, 145.0)]
    )]
    #[case::an_unconfirmed_probe_preserves_the_scenes(
        [vec![page(0.0, 10, Some(CONTENT))], keyframes(10.0, 30.0, 10.0, &[(10.0, 30.0, 96, Some(BLACK))]), vec![page(45.0, 10, Some(CONTENT))], keyframes(55.0, 75.0, 10.0, &[(55.0, 75.0, 96, Some(BLACK))])].concat(),
        vec![(0.0, 1.0)],
        vec![(Source::BlackFrame, 10.0, 30.0), (Source::BlackFrame, 55.0, 75.0)],
        vec![(0.0, 90.0)]
    )]
    #[case::a_sparse_probe_preserves_a_dense_scene_and_its_card_run(
        [vec![page(0.0, 0, Some(CONTENT))], keyframes(10.0, 30.0, 10.0, &[(10.0, 30.0, 96, Some(BLACK))]), vec![page(60.0, 0, Some(CONTENT))], keyframes(90.0, 98.0, 2.0, &[(90.0, 98.0, 0, Some(CARD))]), keyframes(100.0, 130.0, 2.0, &[(100.0, 130.0, 96, Some(BLACK))])].concat(),
        vec![(10.0, 30.0)],
        vec![(Source::BlackFrame, 10.0, 30.0), (Source::BlackFrame, 100.0, 130.0), (Source::KeyframeVisuals, 90.0, 130.0)],
        vec![(0.0, 45.0), (85.0, 145.0)]
    )]
    #[case::sparse_single_scene_without_support_is_still_returned(
        keyframes(0.0, 50.0, 10.0, &[(0.0, 0.0, 10, Some(CONTENT)), (50.0, 50.0, 10, Some(CONTENT)), (10.0, 40.0, 96, Some(BLACK))]),
        vec![],
        vec![(Source::BlackFrame, 10.0, 40.0)],
        vec![(0.0, 55.0)]
    )]
    #[case::runs_one_interval_confirms_are_one_scene(
        keyframes(0.0, 200.0, 10.0, &[(40.0, 70.0, 100, Some(LIFTED_BLACK)), (100.0, 150.0, 100, Some(BLACK))]),
        vec![(40.0, 110.0)],
        vec![(Source::BlackFrame, 100.0, 150.0)],
        vec![(25.0, 165.0)]
    )]
    #[case::an_interval_supported_blank_scene_is_a_rejected_gap(
        keyframes(0.0, 120.0, 10.0, &[(50.0, 50.0, 100, Some(BLACK)), (70.0, 70.0, 100, Some(BLACK)), (40.0, 80.0, 100, Some(BLANK_BLACK))]),
        vec![(35.0, 80.0)],
        vec![],
        vec![(25.0, 95.0)]
    )]
    #[tokio::test]
    async fn sparse_scenes_are_probed_with_blackdetect(
        #[case] pages: Vec<KeyframePage>,
        #[case] intervals: Vec<(f64, f64)>,
        #[case] expected: Vec<(Source, f64, f64)>,
        #[case] probes: Vec<(f64, f64)>,
    ) {
        let fixture = Fixture::new(scan_with_intervals(pages, &intervals), 0.0, no_refine).await;
        assert_eq!(fixture.candidates().await, expected);
        let probes: Vec<(&str, f64, f64)> = probes
            .into_iter()
            .map(|(a, b)| ("intervals", a, b))
            .collect();
        assert_eq!(fixture.calls(), probes);
    }

    /// `DetectCreditsAsync_DenseSceneUnderAnInterval_KeepsItsRuns`.
    #[rstest::rstest]
    #[case::one_interval(vec![(19.0, 90.0)], (19.0, 90.0))]
    #[case::an_interval_each(vec![(19.0, 40.0), (65.0, 90.0)], (65.0, 90.0))]
    #[tokio::test]
    async fn a_dense_scene_under_an_interval_keeps_its_runs(
        #[case] intervals: Vec<(f64, f64)>,
        #[case] second: (f64, f64),
    ) {
        let mut at = times(0.0, 62.0, 2.0);
        at.extend([70.0, 80.0, 90.0]);
        at.extend(times(92.0, 120.0, 2.0));
        let pages = at
            .into_iter()
            .map(|t| {
                if (20.0..=40.0).contains(&t) || (70.0..=90.0).contains(&t) {
                    page(t, 100, Some(BLACK))
                } else {
                    page(t, 0, Some(CONTENT))
                }
            })
            .collect();
        let fixture = Fixture::new(scan_with_intervals(pages, &intervals), 0.0, |_| ()).await;
        assert_eq!(
            fixture.candidates().await,
            [
                (Source::BlackFrame, 20.0, 40.0),
                (Source::BlackFrame, second.0, second.1)
            ]
        );
        assert_eq!(fixture.calls(), [("intervals", 5.0, 105.0)]);
    }

    /// `TestDetectCreditsAsync_EmptyScan_ReturnsNull`,
    /// `TestDetectCreditsAsync_SingleCleanScene_ReturnsOffsetSegment`,
    /// `DetectCreditsAsync_ReturnsBlackFrameAndCardCandidates`,
    /// `TestDetectCreditsAsync_TooShortScene_ReturnsNull`,
    /// `TestDetectCreditsAsync_StingerSplit_ReturnsBothParts`.
    #[rstest::rstest]
    #[case::an_empty_scan(vec![], 0.0, vec![], vec![])]
    #[case::a_single_clean_scene(keyframes(0.0, 20.0, 0.5, &[(0.0, 20.0, 95, Some(BLACK))]), 100.0, vec![(Source::BlackFrame, 100.0, 120.0)], vec![])]
    #[case::black_frame_and_card_candidates(keyframes(0.0, 54.0, 2.0, &[(0.0, 18.0, 0, Some(CARD)), (20.0, 54.0, 95, Some(BLACK))]), 100.0, vec![(Source::BlackFrame, 120.0, 154.0), (Source::KeyframeVisuals, 100.0, 154.0)], vec![])]
    #[case::a_too_short_scene(keyframes(0.0, 10.0, 0.5, &[(0.0, 10.0, 95, Some(BLACK))]), 0.0, vec![], vec![("intervals", 0.0, 25.0)])]
    #[case::a_stinger_split(keyframes(0.0, 120.0, 0.5, &[(0.0, 20.0, 95, Some(BLACK)), (20.5, 89.5, 30, Some(DARK)), (90.0, 120.0, 95, Some(BLACK))]), 1000.0, vec![(Source::BlackFrame, 1000.0, 1020.0), (Source::BlackFrame, 1090.0, 1120.0)], vec![])]
    #[tokio::test]
    async fn detection_cases(
        #[case] pages: Vec<KeyframePage>,
        #[case] credits_start: f64,
        #[case] expected: Vec<(Source, f64, f64)>,
        #[case] calls: Vec<(&str, f64, f64)>,
    ) {
        let fixture = Fixture::new(scan(pages), credits_start, |_| ()).await;
        assert_eq!(fixture.candidates().await, expected);
        assert_eq!(fixture.calls(), calls);
        assert_eq!(fixture.page_scans(), 1);
    }

    /// `TestDetectCreditsAsync_BlackIntervalsRecoverSparseKeyframeCredits`.
    #[rstest::rstest]
    #[case::the_cut_lies_after_the_interval_start(72, 367.827)]
    #[case::the_cut_lies_before_it(24, 367.45)]
    #[tokio::test]
    async fn black_intervals_recover_sparse_keyframe_credits(
        #[case] cut: usize,
        #[case] expected_start: f64,
    ) {
        let offset = 2356.27;
        let pages = vec![
            page(366.45, 15, Some(DARK)),
            page(376.46, 96, Some(BLACK_AFTER_CUT)),
            page(386.47, 96, Some(BLACK)),
            page(396.48, 98, Some(BLACK)),
            page(406.49, 99, Some(BLACK)),
            page(416.5, 20, Some(DARK)),
        ];
        let fake = FakeFfmpeg {
            cut_frames: cut_frames((offset + 366.45, offset + 376.46), cut),
            ..scan_with_intervals(pages, &[(367.827, 376.002)])
        };
        let fixture = Fixture::new(fake, offset, |_| ()).await;
        assert_eq!(
            fixture.candidates().await,
            [(
                Source::BlackFrame,
                round(offset + expected_start),
                round(offset + 406.49)
            )]
        );
        assert_eq!(
            fixture.calls(),
            [
                (
                    "intervals",
                    round(offset + 376.46 - 15.0),
                    round(offset + 406.49 + 15.0)
                ),
                ("cut", round(offset + 366.45), round(offset + 376.46)),
            ]
        );
    }

    /// `TestDetectCreditsAsync_RefinesBoundaryByDefault`,
    /// `DetectCreditsAsync_EarlierSceneUnderTheMinimum_IsNotProbed`.
    #[rstest::rstest]
    #[case::refines_by_default(
        [keyframes(0.0, 8.0, 0.5, &[(0.0, 8.0, 30, Some(DARK))]), keyframes(10.0, 30.0, 0.5, &[(10.0, 10.0, 95, Some(BLACK_AFTER_CUT)), (10.5, 30.0, 95, Some(BLACK))])].concat(),
        cut_frames((108.0, 110.0), 30),
        (109.25, 130.0),
        (108.0, 110.0)
    )]
    #[case::an_earlier_scene_under_the_minimum_is_not_probed(
        [keyframes(0.0, 8.0, 0.5, &[(0.0, 8.0, 30, Some(DARK))]), keyframes(10.0, 58.0, 0.5, &[(10.0, 10.0, 95, Some(BLACK_AFTER_CUT)), (10.5, 23.0, 95, Some(BLACK)), (23.5, 58.0, 30, Some(DARK))]), keyframes(60.0, 80.0, 0.5, &[(60.0, 60.0, 95, Some(BLACK_AFTER_CUT)), (60.5, 80.0, 95, Some(BLACK))])].concat(),
        vec![],
        (160.0, 180.0),
        (158.0, 160.0)
    )]
    #[tokio::test]
    async fn only_a_candidates_cut_is_decoded(
        #[case] pages: Vec<KeyframePage>,
        #[case] frames: Vec<CutFrame>,
        #[case] expected: (f64, f64),
        #[case] decode: (f64, f64),
    ) {
        let fake = FakeFfmpeg {
            cut_frames: frames,
            ..scan(pages)
        };
        let fixture = Fixture::new(fake, 100.0, |_| ()).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::BlackFrame, expected.0, expected.1)]
        );
        assert_eq!(fixture.calls(), [("cut", decode.0, decode.1)]);
    }

    /// `DetectCreditsAsync_SceneUnderTheMinimum_GoesToIntervalRecovery`,
    /// `DetectCreditsAsync_DimFirstPageBeforeAPageWithoutAVisual_IsTheLeadIn`,
    /// `DetectCreditsAsync_DenseTextWithoutAnAcceptedScene_IsContent`,
    /// `DetectCreditsAsync_CardBelowTheBlackMinimumInARejectedGap_StaysACard`,
    /// `DetectCreditsAsync_SceneTrimmedUnderTheMinimumBesideARoll_KeepsItsBlackCards`.
    #[rstest::rstest]
    #[case::a_scene_under_the_minimum_goes_to_interval_recovery(
        [keyframes(0.0, 8.0, 0.5, &[(0.0, 8.0, 30, Some(DARK))]), keyframes(14.0, 24.0, 0.5, &[(14.0, 24.0, 95, Some(BLACK))])].concat(),
        vec![(8.0, 24.0)],
        vec![(Source::BlackFrame, 108.0, 124.0)],
        vec![("intervals", 100.0, 139.0)]
    )]
    #[case::a_dim_first_page_before_a_page_without_a_visual(
        keyframes(0.0, 70.0, 2.0, &[(20.0, 20.0, 95, Some(DARK_GREY)), (22.0, 22.0, 95, None), (24.0, 54.0, 95, Some(BLACK))]),
        vec![],
        vec![(Source::BlackFrame, 122.0, 154.0)],
        vec![]
    )]
    #[case::dense_text_without_an_accepted_scene(
        keyframes(0.0, 70.0, 2.0, &[(30.0, 40.0, 0, Some(CARD)), (42.0, 54.0, 88, Some(DENSE_TEXT))]),
        vec![],
        vec![],
        vec![("intervals", 127.0, 169.0)]
    )]
    #[case::a_card_below_the_black_minimum_in_a_rejected_gap(
        keyframes(0.0, 70.0, 2.0, &[(38.0, 38.0, 0, Some(CARD)), (20.0, 40.0, 100, Some(BLANK_BLACK)), (42.0, 54.0, 0, Some(CARD))]),
        vec![],
        vec![(Source::KeyframeVisuals, 138.0, 154.0)],
        vec![]
    )]
    #[case::a_scene_trimmed_under_the_minimum_beside_a_roll(
        keyframes(0.0, 120.0, 2.0, &[(20.0, 24.0, 95, Some(DARK_GREY)), (26.0, 36.0, 100, Some(BLACK)), (38.0, 48.0, 0, Some(CARD)), (80.0, 110.0, 100, Some(BLACK))]),
        vec![],
        vec![(Source::BlackFrame, 180.0, 210.0), (Source::KeyframeVisuals, 126.0, 148.0)],
        vec![]
    )]
    #[tokio::test]
    async fn scene_and_card_rules(
        #[case] pages: Vec<KeyframePage>,
        #[case] intervals: Vec<(f64, f64)>,
        #[case] expected: Vec<(Source, f64, f64)>,
        #[case] calls: Vec<(&str, f64, f64)>,
    ) {
        let fixture = Fixture::new(scan_with_intervals(pages, &intervals), 100.0, |_| ()).await;
        assert_eq!(fixture.candidates().await, expected);
        assert_eq!(fixture.calls(), calls);
    }

    /// `DetectCreditsAsync_SceneOnlyPastTheWindowEnd_LeavesNoCardFallback`:
    /// the window ends 60 s in; the scan's pages past it have no visual.
    #[tokio::test]
    async fn a_scene_only_past_the_window_end_leaves_no_card_fallback() {
        let pages = keyframes(
            0.0,
            120.0,
            2.0,
            &[
                (32.0, 40.0, 0, Some(CARD)),
                (42.0, 54.0, 100, Some(BLACK)),
                (82.0, 110.0, 100, None),
                (62.0, 120.0, 0, None),
            ],
        );
        let fixture = Fixture::with_window(scan(pages), 100.0, 160.0, |_| ()).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::BlackFrame, 182.0, 210.0)]
        );
        assert_eq!(fixture.calls(), Vec::<(&str, f64, f64)>::new());
    }

    /// `ScanKeyframesAsync`'s clip: visuals past the credits window are read
    /// as none, so no card run reaches past it.
    #[tokio::test]
    async fn visuals_past_the_window_are_dropped() {
        let pages = keyframes(
            0.0,
            120.0,
            2.0,
            &[(30.0, 54.0, 0, Some(CARD)), (62.0, 120.0, 0, Some(CARD))],
        );
        let fixture = Fixture::with_window(scan(pages), 100.0, 160.0, |_| ()).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::KeyframeVisuals, 130.0, 154.0)]
        );
    }

    /// `DetectCreditsAsync_CardRun_StartsOnTheCut` and
    /// `DetectCreditsAsync_CardRunWithoutBoundaryRefinement_DecodesNoCut`.
    #[rstest::rstest]
    #[case::refined(true, 129.5, 1)]
    #[case::keyframe_only(false, 130.0, 0)]
    #[tokio::test]
    async fn a_card_run_starts_on_the_cut(
        #[case] refine: bool,
        #[case] start: f64,
        #[case] decodes: usize,
    ) {
        let fake = FakeFfmpeg {
            cut_frames: cut_frames((128.0, 130.0), 36),
            ..scan(keyframes(
                0.0,
                70.0,
                2.0,
                &[
                    (
                        30.0,
                        30.0,
                        0,
                        Some(KeyframeVisual {
                            frame_difference: 40.0,
                            ..CARD
                        }),
                    ),
                    (32.0, 60.0, 0, Some(CARD)),
                ],
            ))
        };
        let fixture = Fixture::new(fake, 100.0, |c| c.refine_credits_boundary = refine).await;
        assert_eq!(
            fixture.candidates().await,
            [(Source::KeyframeVisuals, start, 160.0)]
        );
        assert_eq!(fixture.calls().len(), decodes);
    }

    fn kinds_run(
        pages: &[KeyframePage],
        accepted: &[(f64, f64)],
        rejected: &[(f64, f64)],
        minimum: i32,
    ) -> Option<(f64, f64)> {
        let scan = KeyframeScan::new(pages, 85, 96);
        keyframe_scan::find_card_run(&stamp_card_kinds(&scan, accepted, rejected), minimum)
    }

    /// `Seq`: pages every `step` seconds from 0 to `end`, none black; those
    /// inside a span are cards, the rest busy content.
    fn seq(end: f64, step: f64, cards: &[(f64, f64)]) -> Vec<KeyframePage> {
        times(0.0, end, step)
            .into_iter()
            .map(|t| {
                let card = cards.iter().any(|&(a, b)| t >= a - 1e-9 && t <= b + 1e-9);
                page(t, 0, Some(if card { CARD } else { CONTENT }))
            })
            .collect()
    }

    fn not_black(from: f64, to: f64, step: f64, visual: KeyframeVisual) -> Vec<KeyframePage> {
        times(from, to, step)
            .into_iter()
            .map(|t| page(t, 0, Some(visual)))
            .collect()
    }

    /// `TestCardRunFinder_FindCreditRange`'s `CardCreditsCases`.
    #[rstest::rstest]
    #[case::clean_dense_run(seq(54.0, 2.0, &[(30.0, 54.0)]), 15, Some((30.0, 54.0)))]
    #[case::mid_body_ident_interlude(seq(60.0, 2.0, &[(0.0, 28.0), (36.0, 60.0)]), 15, Some((0.0, 60.0)))]
    #[case::interlude_near_the_end(seq(60.0, 2.0, &[(0.0, 48.0), (56.0, 60.0)]), 15, Some((0.0, 60.0)))]
    #[case::sparse_all_card_credits(seq(40.0, 8.0, &[(0.0, 40.0)]), 15, Some((0.0, 40.0)))]
    #[case::uniform_sparse_long_gop(seq(48.0, 12.0, &[(0.0, 48.0)]), 15, Some((0.0, 48.0)))]
    #[case::a_21_s_cadence_breaks(seq(63.0, 21.0, &[(0.0, 63.0)]), 60, None)]
    #[case::a_20_s_cadence_holds(seq(60.0, 20.0, &[(0.0, 60.0)]), 60, Some((0.0, 60.0)))]
    #[case::the_latest_of_two(seq(80.0, 2.0, &[(0.0, 20.0), (60.0, 80.0)]), 15, Some((60.0, 80.0)))]
    #[case::an_earlier_dense_run_does_not_capture_a_later_sparse_one([not_black(0.0, 20.0, 2.0, CARD), not_black(22.0, 58.0, 2.0, CONTENT), not_black(60.0, 96.0, 12.0, CARD)].concat(), 15, Some((60.0, 96.0)))]
    #[case::cards_after_dense_content([not_black(0.0, 58.0, 2.0, CONTENT), not_black(60.0, 96.0, 12.0, CARD)].concat(), 15, Some((60.0, 96.0)))]
    #[case::sparse_isolated_cards(seq(54.0, 2.0, &[(0.0, 6.0), (14.0, 14.0), (22.0, 22.0), (30.0, 30.0), (38.0, 38.0), (46.0, 46.0), (54.0, 54.0)]), 15, None)]
    #[case::two_cards_18_s_apart(seq(18.0, 2.0, &[(0.0, 0.0), (18.0, 18.0)]), 15, None)]
    #[case::a_final_card_after_the_body(seq(44.0, 2.0, &[(0.0, 40.0), (44.0, 44.0)]), 15, Some((0.0, 44.0)))]
    #[case::ten_seconds_of_card(seq(40.0, 2.0, &[(30.0, 40.0)]), 15, None)]
    #[case::dark_detailed_content(times(0.0, 58.0, 2.0).into_iter().map(|t| page(t, 50, Some(DARK))).collect(), 15, None)]
    #[case::vividly_saturated(not_black(0.0, 20.0, 2.0, KeyframeVisual { saturation: 200.0, ..CARD }), 15, None)]
    #[case::all_busy(seq(60.0, 2.0, &[]), 15, None)]
    fn card_credits(
        #[case] pages: Vec<KeyframePage>,
        #[case] minimum: i32,
        #[case] expected: Option<(f64, f64)>,
    ) {
        assert_eq!(kinds_run(&pages, &[], &[], minimum), expected);
    }

    fn concat(parts: &[Vec<KeyframePage>]) -> Vec<KeyframePage> {
        parts.concat()
    }

    /// `TestCardRunFinder_BlackKeyframes`' `BlackKeyframeCases`.
    #[rstest::rstest]
    #[case::scattered_flat_shots_before_a_roll(keyframes(0.0, 118.0, 2.0, &[(22.0, 24.0, 0, Some(FLAT_WITH_SUBJECT)), (34.0, 36.0, 0, Some(FLAT_WITH_SUBJECT)), (54.0, 56.0, 0, Some(FLAT_WITH_SUBJECT)), (62.0, 64.0, 0, Some(FLAT_WITH_SUBJECT)), (68.0, 118.0, 100, Some(BLACK))]), vec![(68.0, 118.0)], vec![], None)]
    #[case::grey_cards_then_a_roll(keyframes(0.0, 80.0, 2.0, &[(0.0, 40.0, 0, Some(CARD)), (42.0, 80.0, 100, Some(BLACK))]), vec![(42.0, 79.9996)], vec![], Some((0.0, 80.0)))]
    #[case::pages_without_a_visual_are_invisible(concat(&[keyframes(0.0, 20.0, 2.0, &[(0.0, 20.0, 0, Some(CARD))]), keyframes(22.0, 42.0, 2.0, &[(22.0, 42.0, 0, None)]), keyframes(44.0, 64.0, 2.0, &[(44.0, 64.0, 0, Some(CARD))])]), vec![], vec![], Some((44.0, 64.0)))]
    #[case::grey_black_grey(keyframes(0.0, 80.0, 2.0, &[(0.0, 20.0, 0, Some(CARD)), (22.0, 60.0, 100, Some(BLACK)), (62.0, 80.0, 0, Some(CARD))]), vec![(22.0, 60.0)], vec![], Some((0.0, 80.0)))]
    #[case::a_blank_page_in_a_roll(keyframes(0.0, 40.0, 2.0, &[(10.0, 10.0, 100, Some(BLANK_BLACK)), (0.0, 18.0, 100, Some(BLACK)), (20.0, 40.0, 0, Some(CARD))]), vec![(0.0, 18.0)], vec![], Some((0.0, 40.0)))]
    #[case::a_vanity_card_in_a_roll(keyframes(0.0, 60.0, 2.0, &[(28.0, 32.0, 0, Some(CARD)), (0.0, 60.0, 100, Some(BLACK))]), vec![(0.0, 60.0)], vec![], None)]
    #[case::an_accepted_roll_only(keyframes(0.0, 60.0, 2.0, &[(0.0, 60.0, 100, Some(BLACK))]), vec![(0.0, 60.0)], vec![], None)]
    #[case::a_roll_only_without_a_candidate(keyframes(0.0, 60.0, 2.0, &[(0.0, 60.0, 100, Some(BLACK))]), vec![], vec![], Some((0.0, 60.0)))]
    #[case::a_white_screen_on_a_black_row(keyframes(0.0, 60.0, 2.0, &[(0.0, 30.0, 0, Some(CARD)), (32.0, 58.0, 100, Some(BLACK)), (60.0, 60.0, 100, Some(WHITE_SCREEN))]), vec![(32.0, 60.0)], vec![], Some((0.0, 58.0)))]
    #[case::short_cards_and_a_short_roll(keyframes(0.0, 24.0, 2.0, &[(0.0, 10.0, 0, Some(CARD)), (12.0, 24.0, 100, Some(BLACK))]), vec![], vec![], Some((0.0, 24.0)))]
    #[case::sparse_black_cards(keyframes(0.0, 63.0, 21.0, &[(0.0, 63.0, 100, Some(BLACK))]), vec![], vec![], None)]
    #[case::a_dark_grey_lead_in_before_a_roll(keyframes(0.0, 100.0, 2.0, &[(0.0, 40.0, 90, Some(DARK_GREY)), (42.0, 78.0, 100, Some(BLACK)), (80.0, 100.0, 0, Some(CARD))]), vec![(42.0, 78.0)], vec![], Some((42.0, 100.0)))]
    #[case::a_trimmed_lead_in_before_a_short_roll(keyframes(0.0, 50.0, 2.0, &[(0.0, 20.0, 90, Some(DARK_GREY)), (22.0, 34.0, 100, Some(BLACK)), (36.0, 50.0, 0, Some(CARD))]), vec![], vec![(0.0, 20.0)], Some((22.0, 50.0)))]
    #[case::a_tail_in_a_rejected_range(keyframes(0.0, 60.0, 2.0, &[(0.0, 30.0, 0, Some(CARD)), (32.0, 50.0, 100, Some(BLACK)), (52.0, 52.0, 0, Some(CARD)), (54.0, 60.0, 100, Some(BLACK))]), vec![(32.0, 60.0)], vec![(52.0, 60.0)], Some((0.0, 52.0)))]
    #[case::the_same_roll_without_grey_cards(keyframes(32.0, 60.0, 2.0, &[(32.0, 50.0, 100, Some(BLACK)), (52.0, 52.0, 0, Some(CARD)), (54.0, 60.0, 100, Some(BLACK))]), vec![(32.0, 60.0)], vec![(52.0, 60.0)], None)]
    #[case::sparse_grey_cards_then_a_dense_roll(concat(&[keyframes(0.0, 24.0, 12.0, &[(0.0, 24.0, 0, Some(CARD))]), keyframes(36.0, 80.0, 2.0, &[(36.0, 80.0, 100, Some(BLACK))])]), vec![(36.0, 80.0)], vec![], Some((0.0, 80.0)))]
    #[case::dark_detailed_keyframes(times(0.0, 60.0, 2.0).into_iter().map(|t| if t % 10.0 == 0.0 || t % 10.0 == 4.0 { page(t, 0, Some(CARD)) } else { page(t, 89, Some(DARK)) }).collect(), vec![], vec![], None)]
    #[case::black_flashes_before_a_roll(keyframes(0.0, 80.0, 2.0, &[(0.0, 0.0, 100, Some(BLACK)), (10.0, 10.0, 100, Some(BLACK)), (20.0, 20.0, 100, Some(BLACK)), (30.0, 50.0, 100, Some(BLACK)), (52.0, 80.0, 0, Some(CARD))]), vec![(30.0, 50.0)], vec![], Some((30.0, 80.0)))]
    #[case::black_grey_busy_repeating(times(0.0, 60.0, 2.0).into_iter().map(|t| if t % 6.0 == 0.0 { page(t, 100, Some(BLACK)) } else { page(t, 0, Some(if t % 6.0 == 2.0 { CARD } else { CONTENT })) }).collect(), vec![], vec![], Some((0.0, 60.0)))]
    #[case::red_lettering_on_black(keyframes(0.0, 60.0, 2.0, &[(0.0, 60.0, 100, Some(RED_TEXT))]), vec![], vec![], Some((0.0, 60.0)))]
    #[case::grey_cards_a_short_roll_and_a_longer_roll(keyframes(0.0, 140.0, 2.0, &[(0.0, 10.0, 0, Some(CARD)), (12.0, 30.0, 100, Some(BLACK)), (100.0, 140.0, 100, Some(BLACK))]), vec![(12.0, 30.0), (100.0, 140.0)], vec![], Some((0.0, 30.0)))]
    fn black_keyframes_in_card_runs(
        #[case] pages: Vec<KeyframePage>,
        #[case] accepted: Vec<(f64, f64)>,
        #[case] rejected: Vec<(f64, f64)>,
        #[case] expected: Option<(f64, f64)>,
    ) {
        assert_eq!(kinds_run(&pages, &accepted, &rejected, 15), expected);
    }

    /// The analyzer through the task: the keyframe analyzer by default
    /// (PR 907), the legacy one under `UseLegacyBlackFrameAnalyzer`. It
    /// stores each item's credits (adjusted), skips one whose credits are the
    /// user's, and goes on past a failed scan, whose episode is left
    /// unrecorded (PR 948).
    #[rstest::rstest]
    #[case::keyframe(r#"{"CacheFingerprints":false}"#, false, 1)]
    #[case::keyframe_scan_failed(r#"{"CacheFingerprints":false}"#, true, 1)]
    #[case::legacy(
        r#"{"UseLegacyBlackFrameAnalyzer":true,"CacheFingerprints":false}"#,
        false,
        0
    )]
    #[tokio::test]
    async fn the_analyzer_runs_in_the_chain(
        #[case] config: &str,
        #[case] fail: bool,
        #[case] page_scans: usize,
    ) {
        use ferrofin_core::ScheduledTask as _;
        let (ep_a, ep_b) = (TWO_EPISODES[0].0, TWO_EPISODES[1].0);
        let h = harness(&TWO_EPISODES, true, config, false).await;
        h.task
            .actions
            .update_timestamp(ferrofin_traits::intro_skipper::StoredSegment {
                item_id: ep_a,
                mode: Mode::Credits,
                start: 1500.0,
                end: 1600.0,
                is_user_provided: true,
                config_hash: String::new(),
            })
            .await
            .expect("user credits");
        // Black from 350 s into the credits window.
        let fake = Arc::new(FakeFfmpeg {
            fail_keyframe_scan: fail,
            ..scan(keyframes(
                0.0,
                448.0,
                0.5,
                &[(350.0, 448.0, 95, Some(BLACK))],
            ))
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&fake) as Arc<dyn crate::ffmpeg::FfmpegService>,
            ..h.task.clone()
        };
        task.execute(&ferrofin_core::TaskProgress::default())
            .await
            .expect("run");
        let scanned: Vec<String> = fake
            .log
            .lock()
            .expect("log")
            .iter()
            .filter(|c| c.0 == "pages")
            .map(|c| c.1.clone())
            .collect();
        // The user's credits are not scanned for.
        assert_eq!(scanned.len(), page_scans, "{scanned:?}");
        assert!(scanned.iter().all(|path| path.ends_with("s01e02.mkv")));
        let credits = task
            .actions
            .segments(ep_b)
            .await
            .expect("tier")
            .into_iter()
            .find(|s| s.mode == Mode::Credits)
            .map(|s| (s.start, s.end));
        let parsed: IntroSkipperConfig = serde_json::from_str(config).expect("config");
        let window_start =
            task.queue(&parsed, None).await.expect("queue")[0].1[1].credits_fingerprint_start;
        let recorded = task
            .actions
            .season_states(crate::intro_skipper::tests::SEASON)
            .await
            .expect("states")
            .remove(&Mode::Credits)
            .expect("credits state")
            .episode_ids;
        if page_scans == 0 {
            // The legacy analyzer's bisection finds no black here.
            assert_eq!(credits, None);
        } else if fail {
            assert_eq!(credits, None);
            assert_eq!(recorded, std::collections::HashSet::from([ep_a]));
        } else {
            // The roll ends within the minimum of the window end, so it runs
            // to it, the episode's end.
            assert_eq!(credits, Some((window_start + 350.0, 1800.0)));
            assert_eq!(recorded.len(), 2);
        }
    }

    #[test]
    fn interval_probe_ranges_merge_overlapping_padded_ranges() {
        let scene = |start_time, end_time| CreditScene {
            start_index: 0,
            end_index: 0,
            start_time,
            end_time,
        };
        let ranges = interval_probe_ranges(
            &[
                scene(100.0, 120.0),
                scene(130.0, 150.0),
                scene(300.0, 330.0),
            ],
            15,
            (1000.0, 1400.0),
        );
        assert_eq!(ranges, [(1085.0, 1165.0), (1285.0, 1345.0)]);
    }

    #[test]
    fn a_dark_picture_is_dim_tinted_content_without_white() {
        assert!(is_dark_picture(
            &visual(16.0, 16.0, 26.0, 100.0, 2.0, 0.0),
            16.0
        ));
        assert!(!is_dark_picture(&visuals::DENSE_TEXT, 16.0));
        assert!(!is_dark_picture(
            &visual(16.0, 16.0, 26.0, 210.0, 2.0, 0.0),
            16.0
        ));
    }
}
