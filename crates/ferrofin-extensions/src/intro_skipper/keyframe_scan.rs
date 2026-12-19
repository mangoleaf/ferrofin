//! One episode's keyframe scan as the credits rules read it — port of the
//! plugin's `Analyzers/Credits` `KeyframeScan`, `KeyframeVisualTraits`,
//! `CardPage`, `CardRunFinder` and `CutStart`, and of
//! `BlackFrameThresholdHelper` (intro-skipper `12.0` `e29a760`).
//!
//! Every time is relative to the credits window's start, as the pages' are.
//! A scene's indices are scan positions. Nothing here runs ffmpeg: the rules
//! that probe are the keyframe analyzer's (`keyframe_analyzer.rs`).

use crate::ffmpeg::{BlackInterval, CutFrame, KeyframePage, KeyframeVisual};

/// The longest gap, in seconds, between two pages of one run: two black
/// pages of a black run, or two card pages of a card run
/// (`MaximumRunGapSeconds`).
pub(super) const MAXIMUM_RUN_GAP_SECONDS: f64 = 20.0;

const DEFAULT_MINIMUM_BLACK_FRAME_DENSITY: f64 = 0.50;
const MAXIMUM_INTERVAL_TO_KEYFRAME_GAP_SECONDS: f64 = 2.0;
const SPARSE_AVERAGE_BLACK_FRAME_GAP_FACTOR: f64 = 0.5;

/// A page within this many seconds of a scene's bounds belongs to the scene:
/// an interval-supported scene starts on `blackdetect`'s clock, and its cut
/// keyframe can sit just before that start on the scan's clock.
const SCENE_PAD: f64 = 0.01;

/// `BlackFrameThresholdHelper.NormalizeThreshold` (PR 819, shared with the
/// recap black frames): the black and scene-change percentages, lifted by
/// the scan's floor (its 1st-percentile percentage, at most 30) for dark
/// shows. C#'s integer arithmetic.
pub(super) fn normalize_threshold(
    percentages: impl Iterator<Item = i32>,
    minimum_percentage: i32,
) -> (i32, i32) {
    let mut ordered: Vec<i32> = percentages.collect();
    ordered.sort_unstable();
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let index = ((ordered.len() as f64 * 0.01) as usize).min(ordered.len().saturating_sub(1));
    let floor = ordered.get(index).copied().unwrap_or(0).clamp(0, 30);
    (
        minimum_percentage * (100 - floor) / 100 + floor,
        95 * (100 - floor) / 100 + floor,
    )
}

/// A scene of black keyframes, located by position in the scan
/// (`CreditScene`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct CreditScene {
    /// The scan position of the first black keyframe.
    pub start_index: usize,
    /// The scan position of the last black keyframe.
    pub end_index: usize,
    /// The first black keyframe's time.
    pub start_time: f64,
    /// The last black keyframe's time.
    pub end_time: f64,
}

/// `KeyframeScan`: the pages in scan order and the black thresholds
/// normalized over them.
pub(super) struct KeyframeScan<'a> {
    pub pages: &'a [KeyframePage],
    /// The black percentage at or above which a page is black.
    pub black_minimum: i32,
    /// The black percentage that marks the transition into credits.
    scene_change: i32,
}

impl<'a> KeyframeScan<'a> {
    /// A scan with the given thresholds.
    pub fn new(pages: &'a [KeyframePage], black_minimum: i32, scene_change: i32) -> Self {
        Self {
            pages,
            black_minimum,
            scene_change,
        }
    }

    /// `Normalize`: the thresholds normalized over the pages against the
    /// configured minimum.
    pub fn normalize(pages: &'a [KeyframePage], minimum_percentage: i32) -> Self {
        let (minimum, transition) = normalize_threshold(
            pages.iter().map(|page| page.black_percentage),
            minimum_percentage,
        );
        Self::new(pages, minimum, transition)
    }

    /// `InScene`: whether a page at `time` belongs to `[start, end]`, padded
    /// by [`SCENE_PAD`] on both sides.
    pub fn in_scene(start: f64, end: f64, time: f64) -> bool {
        time >= start - SCENE_PAD && time <= end + SCENE_PAD
    }

    /// `IsBlack`: the page's raw percentage at or above the black minimum.
    pub fn is_black(&self, index: usize) -> bool {
        self.pages[index].black_percentage >= self.black_minimum
    }

    /// `BlackPages`: every black page in the whole scan within the scene's
    /// bounds, so a page just before an interval start counts; pages without
    /// a visual included.
    pub fn black_pages(
        &self,
        scene: &CreditScene,
    ) -> impl Iterator<Item = (usize, &'a KeyframePage)> + '_ {
        let (start, end) = (scene.start_time, scene.end_time);
        self.pages
            .iter()
            .enumerate()
            .filter(move |(i, page)| self.is_black(*i) && Self::in_scene(start, end, page.time))
    }

    /// `ScenesAsync` (scene rule 1): runs of black pages that pass the
    /// density gate, start on their transition page and meet the minimum
    /// duration. When none does, `probe` is asked to confirm the raw runs, and
    /// the scenes are the ones its intervals make. When any scene is sparse,
    /// `probe` is asked about every scene; if its intervals make a scene of
    /// any run, the dense scenes stay and the runs outside them become the
    /// scenes their intervals make. `probe` runs `blackdetect` over the
    /// scenes it is given and returns the intervals found, relative to the
    /// window, or none; it is called at most once.
    pub async fn scenes(
        &self,
        minimum_duration: i32,
        probe: impl AsyncFnOnce(&[CreditScene]) -> Vec<BlackInterval>,
    ) -> Vec<CreditScene> {
        let scenes = self.detect_credit_scenes(minimum_duration);
        if scenes.is_empty() {
            let runs = self.find_raw_scenes();
            if runs.is_empty() {
                return Vec::new();
            }
            let intervals = probe(&runs).await;
            return self.detect_interval_supported_credit_scenes(
                &runs,
                &intervals,
                minimum_duration,
            );
        }
        if !scenes.iter().any(|s| self.is_sparse(s, minimum_duration)) {
            return scenes;
        }
        let intervals = probe(&scenes).await;
        let all_runs = self.find_raw_scenes();
        if self
            .detect_interval_supported_credit_scenes(&all_runs, &intervals, minimum_duration)
            .is_empty()
        {
            return scenes;
        }
        let dense: Vec<CreditScene> = scenes
            .into_iter()
            .filter(|s| !self.is_sparse(s, minimum_duration))
            .collect();
        let outside: Vec<CreditScene> = all_runs
            .into_iter()
            .filter(|run| {
                !dense
                    .iter()
                    .any(|d| run.start_index <= d.end_index && run.end_index >= d.start_index)
            })
            .collect();
        let mut merged = dense;
        merged.extend(self.detect_interval_supported_credit_scenes(
            &outside,
            &intervals,
            minimum_duration,
        ));
        merged.sort_by_key(|scene| scene.start_index);
        merged
    }

    fn detect_credit_scenes(&self, minimum_duration: i32) -> Vec<CreditScene> {
        self.find_raw_scenes()
            .into_iter()
            .filter(|scene| self.is_dense(scene))
            .map(|scene| self.shift_start_to_transition_frame(scene))
            .filter(|scene| {
                has_minimum_duration(scene.start_time, scene.end_time, minimum_duration)
            })
            .collect()
    }

    /// `DetectIntervalSupportedCreditScenes`: one scene per interval that
    /// supports a run and meets the minimum duration, from the interval start
    /// to the later of its end and the last run's end. `blackdetect` found the
    /// interval black throughout, so every run it supports is one scene.
    fn detect_interval_supported_credit_scenes(
        &self,
        runs: &[CreditScene],
        intervals: &[BlackInterval],
        minimum_duration: i32,
    ) -> Vec<CreditScene> {
        if intervals.is_empty() {
            return Vec::new();
        }
        // Grouped by interval, in order of first appearance.
        let mut groups: Vec<(BlackInterval, Vec<CreditScene>)> = Vec::new();
        for run in runs {
            let Some(interval) = find_supporting_interval(run.start_time, run.end_time, intervals)
            else {
                continue;
            };
            match groups.iter_mut().find(|(key, _)| *key == interval) {
                Some((_, members)) => members.push(*run),
                None => groups.push((interval, vec![*run])),
            }
        }
        let mut scenes = Vec::new();
        for (interval, members) in groups {
            let (first, last) = (members[0], members[members.len() - 1]);
            let start_time = interval.start;
            let end_time = last.end_time.max(interval.end);
            if !has_minimum_duration(start_time, end_time, minimum_duration) {
                continue;
            }
            let span = CreditScene {
                start_index: first.start_index,
                end_index: last.end_index,
                start_time: first.start_time,
                end_time: last.end_time,
            };
            scenes.push(CreditScene {
                start_index: self.find_start_index(&span, start_time),
                end_index: self.find_end_index(&span, end_time),
                start_time,
                end_time,
            });
        }
        scenes
    }

    /// `FindRawScenes`: runs of black pages before density and duration
    /// filtering; pages that are not black between two black pages do not
    /// break a run.
    fn find_raw_scenes(&self) -> Vec<CreditScene> {
        let mut scenes = Vec::new();
        let mut run: Option<(usize, usize)> = None;
        for i in 0..self.pages.len() {
            if !self.is_black(i) {
                continue;
            }
            run = Some(match run {
                Some((start, last))
                    if self.pages[i].time - self.pages[last].time > MAXIMUM_RUN_GAP_SECONDS =>
                {
                    scenes.push(self.scene(start, last));
                    (i, i)
                }
                Some((start, _)) => (start, i),
                None => (i, i),
            });
        }
        if let Some((start, last)) = run {
            scenes.push(self.scene(start, last));
        }
        scenes
    }

    fn scene(&self, start: usize, end: usize) -> CreditScene {
        CreditScene {
            start_index: start,
            end_index: end,
            start_time: self.pages[start].time,
            end_time: self.pages[end].time,
        }
    }

    /// `ShiftStartsToTransitionFrames`: a scene starts on its first page at
    /// the scene-change percentage, when it has one.
    fn shift_start_to_transition_frame(&self, scene: CreditScene) -> CreditScene {
        (scene.start_index..=scene.end_index)
            .find(|&i| self.pages[i].black_percentage >= self.scene_change)
            .map_or(scene, |i| CreditScene {
                start_index: i,
                start_time: self.pages[i].time,
                ..scene
            })
    }

    fn find_start_index(&self, scene: &CreditScene, start_time: f64) -> usize {
        (scene.start_index..=scene.end_index)
            .find(|&i| self.pages[i].time >= start_time && self.is_black(i))
            .unwrap_or(scene.end_index)
    }

    fn find_end_index(&self, scene: &CreditScene, end_time: f64) -> usize {
        (scene.start_index..=scene.end_index)
            .rev()
            .find(|&i| self.pages[i].time <= end_time && self.is_black(i))
            .unwrap_or(scene.start_index)
    }

    #[allow(clippy::cast_precision_loss)]
    fn is_dense(&self, scene: &CreditScene) -> bool {
        let (total, black) = self.count(scene);
        total > 0 && black as f64 / total as f64 >= DEFAULT_MINIMUM_BLACK_FRAME_DENSITY
    }

    #[allow(clippy::cast_precision_loss)]
    fn is_sparse(&self, scene: &CreditScene, minimum_duration: i32) -> bool {
        let (_, black) = self.count(scene);
        black <= 1
            || (scene.end_time - scene.start_time) / (black - 1) as f64
                > f64::from(minimum_duration) * SPARSE_AVERAGE_BLACK_FRAME_GAP_FACTOR
    }

    /// The pages from the scene's start time to its end time, and how many
    /// of them are black.
    fn count(&self, scene: &CreditScene) -> (usize, usize) {
        let first = self
            .pages
            .partition_point(|page| page.time < scene.start_time);
        let mut total = 0;
        let mut black = 0;
        for i in first..self.pages.len() {
            if self.pages[i].time > scene.end_time {
                break;
            }
            total += 1;
            if self.is_black(i) {
                black += 1;
            }
        }
        (total, black)
    }
}

fn has_minimum_duration(start_time: f64, end_time: f64, minimum_duration: i32) -> bool {
    end_time - start_time >= f64::from(minimum_duration)
}

/// `FindSupportingInterval`: the interval that overlaps the run (ending at
/// most 2 s before its first black page) and makes the longest scene, so an
/// early short interval does not mask a later one that meets the minimum.
fn find_supporting_interval(
    first_black_time: f64,
    last_black_time: f64,
    intervals: &[BlackInterval],
) -> Option<BlackInterval> {
    let mut best = None;
    let mut best_span = f64::NEG_INFINITY;
    for interval in intervals {
        if interval.start <= last_black_time
            && interval.end >= first_black_time - MAXIMUM_INTERVAL_TO_KEYFRAME_GAP_SECONDS
        {
            let span = last_black_time.max(interval.end) - interval.start;
            if span > best_span {
                best_span = span;
                best = Some(*interval);
            }
        }
    }
    best
}

/// `KeyframeVisualTraits.TextContrastMinimum`: something is drawn on the
/// background, text usually, at least this far from it in luma.
pub(super) const TEXT_CONTRAST_MINIMUM: f64 = 60.0;

/// A card's background holds at least 80 percent of the pixels within a few
/// luma levels.
const BACKGROUND_SPREAD_MAXIMUM: f64 = 8.0;

/// A saturated uniform frame is never a card: cards are muted or neutral.
const SATURATION_CREDIT_MAXIMUM: f64 = 96.0;

const LIMITED_RANGE_WHITE: f64 = 235.0;

/// `IsLettered`: something far above the keyframe's darkest tenth, at any
/// density and colour. A blank page fails on contrast.
pub(super) fn is_lettered(visual: &KeyframeVisual) -> bool {
    visual.luma_max - visual.luma_low >= TEXT_CONTRAST_MINIMUM
}

/// `IsCardLike`: a dominant near-uniform background, something drawn on it
/// far from the background in luma, and low saturation.
pub(super) fn is_card_like(visual: &KeyframeVisual) -> bool {
    !is_solid_white(visual)
        && visual.luma_high - visual.luma_low <= BACKGROUND_SPREAD_MAXIMUM
        && (visual.luma_max - visual.luma_high).max(visual.luma_low - visual.luma_min)
            >= TEXT_CONTRAST_MINIMUM
        && visual.saturation < SATURATION_CREDIT_MAXIMUM
}

/// `IsSolidWhite`: every luma percentile at limited-range white.
pub(super) fn is_solid_white(visual: &KeyframeVisual) -> bool {
    visual.luma_min >= LIMITED_RANGE_WHITE
        && visual.luma_low >= LIMITED_RANGE_WHITE
        && visual.luma_high >= LIMITED_RANGE_WHITE
        && visual.luma_max >= LIMITED_RANGE_WHITE
}

/// What a page is to the card run (`CardKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CardKind {
    /// Not a card: counts against a run's density.
    Content,
    /// A credit card: extends a run and counts toward its density.
    Card,
    /// A black or card-like page inside an accepted black scene: extends a
    /// run and counts toward its duration, never its density.
    BlackCard,
}

/// A page as the card run finder reads it (`CardPage`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct CardPage {
    pub time: f64,
    pub kind: CardKind,
}

const MINIMUM_CARD_FRACTION: f64 = 0.5;

/// `CardRunFinder.FindCreditRange`: the latest sustained run of card pages
/// that meets the minimum duration and holds cards on at least half of its
/// non-black pages, relative to the window.
pub(super) fn find_card_run(pages: &[CardPage], minimum_duration: i32) -> Option<(f64, f64)> {
    let mut best = None;
    let mut run: Vec<CardPage> = Vec::new();
    for page in pages.iter().filter(|page| page.kind != CardKind::Content) {
        if run
            .last()
            .is_some_and(|last| page.time - last.time > MAXIMUM_RUN_GAP_SECONDS)
        {
            best = latest_qualifying_run(best, &run, pages, minimum_duration);
            run.clear();
        }
        run.push(*page);
    }
    latest_qualifying_run(best, &run, pages, minimum_duration)
}

fn latest_qualifying_run(
    best: Option<(f64, f64)>,
    run: &[CardPage],
    pages: &[CardPage],
    minimum_duration: i32,
) -> Option<(f64, f64)> {
    let (Some(first), Some(last)) = (run.first(), run.last()) else {
        return best;
    };
    if last.time - first.time < f64::from(minimum_duration)
        || !has_sufficient_card_density(pages, first.time, last.time)
    {
        return best;
    }
    Some((first.time, last.time))
}

/// The share of the run's pages that are not black cards that look like
/// credit cards: the only place content skipped while grouping re-enters
/// the decision. A roll alone has no density, and is left to the black-frame
/// candidate.
#[allow(clippy::cast_precision_loss)]
fn has_sufficient_card_density(pages: &[CardPage], start: f64, end: f64) -> bool {
    let counted = pages
        .iter()
        .filter(|p| p.time >= start && p.time <= end && p.kind != CardKind::BlackCard);
    let (total, cards) = counted.fold((0usize, 0usize), |(total, cards), page| {
        (total + 1, cards + usize::from(page.kind == CardKind::Card))
    });
    total > 0 && cards as f64 / total as f64 >= MINIMUM_CARD_FRACTION
}

/// `CutStart.PageDifferenceMinimum`: the frame difference to the page before
/// above which a page follows a cut.
const PAGE_DIFFERENCE_MINIMUM: f64 = 2.0;

/// `CutStart.CutShare`: the share of the page's frame difference the cut
/// frame must carry.
const CUT_SHARE: f64 = 0.5;

/// Absorbs the rounding of the times two ffmpeg runs print.
const TIME_TOLERANCE: f64 = 0.002;

/// `CutStart.Window`: the keyframe gap to decode before a part whose first
/// page is at `index`, from the page before to the page; `None` when the
/// page is the first, has no visual, or does not follow a cut.
pub(super) fn cut_window(pages: &[KeyframePage], index: usize) -> Option<(f64, f64)> {
    let page = pages.get(index)?;
    let before = pages.get(index.checked_sub(1)?)?;
    (page
        .visual
        .is_some_and(|v| v.frame_difference > PAGE_DIFFERENCE_MINIMUM)
        && before.time < page.time)
        .then_some((before.time, page.time))
}

/// `CutStart.Locate`: the time of the gap frame with the largest difference,
/// the earliest on a tie, when it carries at least [`CUT_SHARE`] of the
/// page's difference; `None` keeps the start on the page. The gap's first
/// frame is the page before, whose difference is to a frame outside the
/// gap, so it never counts; a decode that does not begin on the page before
/// keeps the page too.
pub(super) fn locate_cut(
    frames: &[CutFrame],
    (start, end): (f64, f64),
    page_difference: f64,
) -> Option<f64> {
    let gap: Vec<&CutFrame> = frames
        .iter()
        .filter(|f| f.time >= start - TIME_TOLERANCE && f.time < end - TIME_TOLERANCE)
        .collect();
    if gap.first()?.time > start + TIME_TOLERANCE {
        return None;
    }
    let mut cut: Option<&CutFrame> = None;
    for frame in gap.iter().skip(1) {
        if cut.is_none_or(|c| frame.visual.frame_difference > c.visual.frame_difference) {
            cut = Some(frame);
        }
    }
    cut.filter(|c| c.visual.frame_difference >= CUT_SHARE * page_difference)
        .map(|c| c.time)
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact fixture times
pub(super) mod tests {
    use super::*;
    use crate::ffmpeg::{BlackFrame, FilterInstance, parse_black_frames};

    /// `KeyframeVisuals`: the visuals upstream's fixtures name, `(YMIN, YLOW,
    /// YHIGH, YMAX, SATAVG, YDIF)`.
    pub(in crate::intro_skipper) mod visuals {
        use crate::ffmpeg::KeyframeVisual;

        pub const fn visual(
            luma_min: f64,
            luma_low: f64,
            luma_high: f64,
            luma_max: f64,
            saturation: f64,
            frame_difference: f64,
        ) -> KeyframeVisual {
            KeyframeVisual {
                luma_min,
                luma_low,
                luma_high,
                luma_max,
                saturation,
                frame_difference,
            }
        }

        /// A grey credit card with white text.
        pub const CARD: KeyframeVisual = visual(16.0, 128.0, 128.0, 235.0, 30.0, 0.0);
        /// A white card with black text.
        pub const WHITE_CARD: KeyframeVisual = visual(0.0, 235.0, 235.0, 235.0, 0.0, 0.0);
        /// A completely white screen with no text.
        pub const WHITE_SCREEN: KeyframeVisual = visual(235.0, 235.0, 235.0, 235.0, 0.0, 0.0);
        /// A black roll page with white text.
        pub const BLACK: KeyframeVisual = visual(16.0, 16.0, 16.0, 235.0, 0.0, 0.0);
        /// A black roll page that follows a cut.
        pub const BLACK_AFTER_CUT: KeyframeVisual = visual(16.0, 16.0, 16.0, 235.0, 0.0, 40.0);
        /// A black page with nothing on it.
        pub const BLANK_BLACK: KeyframeVisual = visual(16.0, 16.0, 16.0, 16.0, 0.0, 0.0);
        /// Busy content.
        pub const CONTENT: KeyframeVisual = visual(16.0, 60.0, 200.0, 235.0, 108.0, 0.0);
        /// A dark detailed scene.
        pub const DARK: KeyframeVisual = visual(0.0, 10.0, 50.0, 120.0, 2.0, 0.0);
        /// A dark tinted scene, a bright subject in front.
        pub const TINTED: KeyframeVisual = visual(0.0, 10.0, 19.0, 198.0, 30.0, 0.0);
        /// A dark grey scene before the cut to the roll.
        pub const DARK_GREY: KeyframeVisual = visual(15.0, 21.0, 26.0, 131.0, 0.0, 0.0);
        /// A black roll page on a source with lifted blacks.
        pub const LIFTED_BLACK: KeyframeVisual = visual(18.0, 20.0, 20.0, 235.0, 0.0, 0.0);
        /// A dark scene behind letterbox bars.
        pub const LETTERBOXED_DARK: KeyframeVisual = visual(16.0, 16.0, 32.0, 200.0, 3.0, 0.0);
        /// A black roll page with large lettering.
        pub const BIG_TEXT: KeyframeVisual = visual(16.0, 16.0, 100.0, 240.0, 0.0, 0.0);
        /// Dense white lettering on black.
        pub const DENSE_TEXT: KeyframeVisual = visual(16.0, 16.0, 74.0, 244.0, 0.0, 0.0);
        /// Red lettering on black.
        pub const RED_TEXT: KeyframeVisual = visual(16.0, 16.0, 17.0, 86.0, 11.0, 0.0);
        /// Dense red lettering on black.
        pub const DENSE_RED_TEXT: KeyframeVisual = visual(16.0, 16.0, 81.0, 81.0, 11.0, 0.0);
        /// The first keyframe of a dark scene after a cut.
        pub const DARK_HIGHLIGHT: KeyframeVisual = visual(9.0, 9.0, 19.0, 104.0, 2.0, 0.0);
        /// A dim room at night without bars.
        pub const DARK_ROOM: KeyframeVisual = visual(19.0, 20.0, 28.0, 141.0, 2.5, 0.0);
        /// A flat colour background with a subject in front.
        pub const FLAT_WITH_SUBJECT: KeyframeVisual = visual(54.0, 126.0, 226.0, 231.0, 45.0, 0.0);
    }

    use visuals::{BLACK, CARD, CONTENT, WHITE_CARD, WHITE_SCREEN};

    /// `BlackFrameFixtures.Keyframes`: pages every `step` seconds from
    /// `from` to `to`; one inside a span, the first that holds it, takes its
    /// black percentage and visual, any other is busy content.
    pub(in crate::intro_skipper) fn keyframes(
        from: f64,
        to: f64,
        step: f64,
        spans: &[(f64, f64, i32, Option<KeyframeVisual>)],
    ) -> Vec<KeyframePage> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let count = ((to - from) / step).round() as usize + 1;
        #[allow(clippy::cast_precision_loss)]
        (0..count)
            .map(|i| {
                let time = from + i as f64 * step;
                spans
                    .iter()
                    .find(|(a, b, _, _)| time >= a - 1e-9 && time <= b + 1e-9)
                    .map_or(
                        KeyframePage {
                            time,
                            black_percentage: 0,
                            visual: Some(CONTENT),
                        },
                        |&(_, _, black_percentage, visual)| KeyframePage {
                            time,
                            black_percentage,
                            visual,
                        },
                    )
            })
            .collect()
    }

    fn scan_of(frames: &[BlackFrame]) -> Vec<KeyframePage> {
        frames
            .iter()
            .map(|f| KeyframePage {
                time: f.time,
                black_percentage: f.percentage,
                visual: None,
            })
            .collect()
    }

    fn scenes_of(
        pages: &[KeyframePage],
        (minimum, scene_change): (i32, i32),
        minimum_duration: i32,
    ) -> Vec<(f64, f64)> {
        let scan = KeyframeScan::new(pages, minimum, scene_change);
        futures_util::FutureExt::now_or_never(
            scan.scenes(minimum_duration, async |_: &[CreditScene]| Vec::new()),
        )
        .expect("no probe awaits")
        .iter()
        .map(|s| (s.start_time, s.end_time))
        .collect()
    }

    /// `CreateDenseFrames`: two frames a second, inclusive.
    fn dense(start: f64, end: f64, percentage: i32) -> Vec<BlackFrame> {
        let mut frames = Vec::new();
        let mut time = start;
        while time <= end {
            frames.push(BlackFrame {
                percentage,
                time,
                frame: 0,
            });
            time += 0.5;
        }
        frames
    }

    /// `TestMergeScenesAcross20SecondGap`: black keyframes exactly 20 s
    /// apart are one run; ten widely spaced frames keep its density at 80 %.
    #[test]
    fn scenes_merge_across_a_twenty_second_gap() {
        let mut frames = dense(0.0, 9.5, 95);
        frames.extend((0..10).map(|i| BlackFrame {
            percentage: 10,
            time: 10.0 + f64::from(i) * 2.0,
            frame: 20 + i64::from(i),
        }));
        frames.extend(dense(29.5, 39.0, 95));
        assert_eq!(scenes_of(&scan_of(&frames), (85, 96), 15), [(0.0, 39.0)]);
    }

    /// `TestDoesNotMergeScenesAcross20Point5SecondGap` and
    /// `TestRunAcrossSparseGap_IsGatedOnDensityAsAWhole`: black parts, the
    /// frames between them 10 % black.
    #[rstest::rstest]
    #[case::a_20_5_s_gap_is_two_runs([(0.0, 9.5), (10.0, 29.5), (30.0, 39.5)], 2)]
    #[case::a_19_5_s_gap_is_one_run_gated_as_a_whole([(0.0, 7.5), (8.0, 26.5), (27.0, 34.5)], 0)]
    fn black_keyframes_far_apart(#[case] parts: [(f64, f64); 3], #[case] scenes: usize) {
        let frames = [
            dense(parts[0].0, parts[0].1, 95),
            dense(parts[1].0, parts[1].1, 10),
            dense(parts[2].0, parts[2].1, 95),
        ]
        .concat();
        assert_eq!(scenes_of(&scan_of(&frames), (85, 96), 5).len(), scenes);
    }

    /// `TestNormalizeThreshold`.
    #[rstest::rstest]
    #[case::uniform_90_capped_at_30(90, 90, 89, 96)]
    #[case::a_1st_percentile_of_5(5, 80, 85, 95)]
    fn thresholds_normalize(
        #[case] first_two: i32,
        #[case] other: i32,
        #[case] minimum: i32,
        #[case] scene_change: i32,
    ) {
        let percentages = (0..100).map(|i| if i < 2 { first_two } else { other });
        assert_eq!(
            normalize_threshold(percentages, 85),
            (minimum, scene_change)
        );
    }

    fn fingerprint(name: &str) -> Vec<BlackFrame> {
        let raw = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/intro_skipper/testdata")
                .join(name),
        )
        .expect("fixture");
        parse_black_frames(&raw, &FilterInstance::new("blackframe@TOKEN".to_owned()))
    }

    /// `TestFingerprint_Alt3/4/5`: the scenes of three recorded scans.
    #[rstest::rstest]
    #[case::clean_credits("blackframe-alt-3", vec![(516.012, 584.33)])]
    #[case::dark_show_transition_frame_shift("blackframe-alt-4", vec![(463.425, 558.479)])]
    #[case::mid_credit_scene("blackframe-alt-5", vec![(609.328, 637.12), (725.12, 853.12)])]
    fn recorded_scans_give_upstreams_scenes(
        #[case] file: &str,
        #[case] expected_tail: Vec<(f64, f64)>,
    ) {
        let frames = fingerprint(file);
        let (minimum, scene_change) = normalize_threshold(frames.iter().map(|f| f.percentage), 85);
        let scenes = scenes_of(&scan_of(&frames), (minimum, scene_change), 15);
        if file == "blackframe-alt-4" {
            assert!(scenes.len() >= 4, "{scenes:?}");
            assert_eq!(scenes[scenes.len() - 1..], expected_tail);
        } else {
            assert_eq!(scenes, expected_tail);
        }
    }

    /// `TestIsLettered_AnyDensityAndBrightness`.
    #[rstest::rstest]
    #[case(1.0, 81.0, true)]
    #[case(9.0, 81.0, true)]
    #[case(17.0, 81.0, true)]
    #[case(29.0, 81.0, true)]
    #[case(58.0, 81.0, true)]
    #[case(65.0, 81.0, true)]
    #[case(0.0, 244.0, true)]
    #[case(0.0, 75.0, false)]
    #[case(0.0, 16.0, false)]
    fn lettering_is_any_density_and_brightness(
        #[case] spread: f64,
        #[case] max: f64,
        #[case] expected: bool,
    ) {
        let page = visuals::visual(16.0, 16.0, 16.0 + spread, max, 0.0, 0.0);
        assert_eq!(is_lettered(&page), expected);
    }

    /// `TestIsCardLike`'s `CardLikeCases`.
    #[rstest::rstest]
    #[case::grey_card(CARD, true)]
    #[case::white_card(WHITE_CARD, true)]
    #[case::spread_9_the_background_is_not_dominant(
        visuals::visual(16.0, 128.0, 137.0, 235.0, 30.0, 0.0),
        false
    )]
    #[case::spread_8_contrast_60_both_inclusive(
        visuals::visual(68.0, 128.0, 136.0, 196.0, 30.0, 0.0),
        true
    )]
    #[case::contrast_59(visuals::visual(69.0, 128.0, 128.0, 187.0, 30.0, 0.0), false)]
    #[case::blank_black(visuals::BLANK_BLACK, false)]
    #[case::dark(visuals::DARK, false)]
    #[case::flat_with_a_subject(visuals::FLAT_WITH_SUBJECT, false)]
    #[case::saturation_at_the_maximum(KeyframeVisual { saturation: 96.0, ..CARD }, false)]
    fn card_likeness(#[case] visual: KeyframeVisual, #[case] expected: bool) {
        assert_eq!(is_card_like(&visual), expected);
    }

    #[test]
    fn solid_white_is_neither_card_like_nor_lettered() {
        assert!(is_solid_white(&WHITE_SCREEN));
        assert!(!is_card_like(&WHITE_SCREEN) && !is_lettered(&WHITE_SCREEN));
    }

    /// `TestCutStart`: a keyframe gap from 10 to 12 s decoded at 24 fps, and
    /// the frame difference of the page at 12.
    const PAGE_BEFORE: f64 = 10.0;
    const PAGE: f64 = 12.0;
    const PAGE_DIFFERENCE: f64 = 40.0;

    fn pages(pages: &[(f64, f64)]) -> Vec<KeyframePage> {
        pages
            .iter()
            .map(|&(time, frame_difference)| KeyframePage {
                time,
                black_percentage: 100,
                visual: Some(KeyframeVisual {
                    frame_difference,
                    ..BLACK
                }),
            })
            .collect()
    }

    /// The 48 frames of the gap, each with the difference `difference`
    /// gives its index.
    fn gap(difference: impl Fn(usize) -> f64) -> Vec<CutFrame> {
        #[allow(clippy::cast_precision_loss)]
        (0..48)
            .map(|frame| CutFrame {
                time: PAGE_BEFORE + frame as f64 / 24.0,
                visual: KeyframeVisual {
                    frame_difference: difference(frame),
                    ..BLACK
                },
            })
            .collect()
    }

    /// `Window_PageAfterACut_IsTheGapFromThePageBefore`.
    #[test]
    fn a_page_after_a_cut_has_the_gap_from_the_page_before() {
        assert_eq!(
            cut_window(&pages(&[(PAGE_BEFORE, 0.0), (PAGE, 2.5)]), 1),
            Some((PAGE_BEFORE, PAGE))
        );
    }

    /// `Window_PageAfterNoCut_IsNull`.
    #[rstest::rstest]
    #[case::first_page(pages(&[(PAGE, PAGE_DIFFERENCE)]))]
    #[case::difference_at_the_minimum(pages(&[(PAGE_BEFORE, 0.0), (PAGE, PAGE_DIFFERENCE_MINIMUM)]))]
    #[case::no_visual({
        let mut p = pages(&[(PAGE_BEFORE, 0.0)]);
        p.push(KeyframePage { time: PAGE, black_percentage: 100, visual: None });
        p
    })]
    #[case::page_before_is_later(pages(&[(PAGE + 1.0, 0.0), (PAGE, PAGE_DIFFERENCE)]))]
    fn a_page_after_no_cut_has_no_window(#[case] pages: Vec<KeyframePage>) {
        assert_eq!(cut_window(&pages, pages.len() - 1), None);
    }

    /// `Locate_FrameCarryingHalfThePagesDifferenceOrMore_IsTheCut`.
    #[rstest::rstest]
    #[case(PAGE_DIFFERENCE / 2.0)]
    #[case(PAGE_DIFFERENCE)]
    fn a_frame_carrying_half_the_pages_difference_or_more_is_the_cut(#[case] cut: f64) {
        let frames = gap(|frame| if frame == 36 { cut } else { 1.0 });
        assert_eq!(
            locate_cut(&frames, (PAGE_BEFORE, PAGE), PAGE_DIFFERENCE),
            Some(PAGE_BEFORE + 1.5)
        );
    }

    /// `Locate_ChangeSpreadOverTheGap_KeepsThePage`: a fade.
    #[test]
    fn a_change_spread_over_the_gap_keeps_the_page() {
        let frames = gap(|frame| {
            if frame == 36 {
                PAGE_DIFFERENCE / 2.0 - 0.1
            } else {
                2.0
            }
        });
        assert_eq!(
            locate_cut(&frames, (PAGE_BEFORE, PAGE), PAGE_DIFFERENCE),
            None
        );
    }

    /// `Locate_LargeDifferenceOnTheGapsFirstFrameOrOnThePage_KeepsThePage`.
    #[test]
    fn a_large_difference_on_the_gaps_first_frame_or_on_the_page_keeps_the_page() {
        let mut frames = gap(|frame| if frame == 0 { 100.0 } else { 1.0 });
        frames.push(CutFrame {
            time: PAGE,
            visual: visuals::visual(16.0, 16.0, 16.0, 16.0, 0.0, 100.0),
        });
        assert_eq!(
            locate_cut(&frames, (PAGE_BEFORE, PAGE), PAGE_DIFFERENCE),
            None
        );
    }

    /// `Locate_DecodeNotStartingOnThePageBefore_KeepsThePage`.
    #[test]
    fn a_decode_not_starting_on_the_page_before_keeps_the_page() {
        let frames: Vec<CutFrame> = gap(|frame| if frame == 36 { PAGE_DIFFERENCE } else { 1.0 })
            .into_iter()
            .filter(|frame| frame.time > PAGE_BEFORE + 0.1)
            .collect();
        assert_eq!(
            locate_cut(&frames, (PAGE_BEFORE, PAGE), PAGE_DIFFERENCE),
            None
        );
    }
}
