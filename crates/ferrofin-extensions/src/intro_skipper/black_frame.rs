//! Black-frame detection — port of the plugin's `BlackFrameAnalyzer` and
//! `RecapDetectionHelper`, and the recap halves of `ChapterAnalyzer`
//! (`DetectRecapUsingBlackFramesAsync`, `BuildRecapFromBlackFrames`) and
//! `ChromaprintAnalyzer` (`BuildRecapFromChromaprintCandidateAsync`)
//! (intro-skipper `db09359`), with 12.0's adaptive recap black frames
//! (`0ad3fc5`, `9d2cee0`: PR 819, PR 873).
//!
//! The legacy credits analyzer (`UseLegacyBlackFrameAnalyzer`) finds credits
//! on a black card by bisecting the episode's tail for the first black frame,
//! or from a chapter that starts a black run; a black-frame recap runs from
//! the start to the last black frame before the intro (or the recap detection
//! limit), a frame counting as black against the recap window's own darkness,
//! and a Chromaprint recap to the first black run of at least 2 s after its
//! sting (`67c224a` PR 1076).

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use ferrofin_model::entities_media::ChapterInfo;
use ferrofin_model::intro_skipper::AnalysisMode as Mode;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper as intro_store;
use uuid::Uuid;

use super::queue::{Category, QueuedEpisode};
use super::{
    DetectSegmentsTask, IntroSkipperConfig, chapter_analyzer, credits_combiner, keyframe_scan,
};
use crate::ffmpeg::{BlackFrame, ProcessError};

/// `_maximumError`: the bisection stops when its bounds are this close.
const MAXIMUM_ERROR: f64 = 4.0;
/// A sting starting this close to 0:00 opens the episode: there is no cold
/// open to keep (`RecapDetectionHelper.ColdOpenStartThreshold`).
const COLD_OPEN_START_THRESHOLD: f64 = 5.0;
/// The fade between a cold open and the recap is looked for this many seconds
/// before the sting (`ColdOpenLeadInWindow`).
const COLD_OPEN_LEAD_IN: f64 = 10.0;

/// `MaxChapterOffsetFromBlackRunStart`: how far, in seconds, a chapter marker
/// may lie from the start of the black run holding it and still start the
/// credits.
const MAX_CHAPTER_OFFSET_FROM_BLACK_RUN_START: f64 = 15.0;

/// `RecapDetectionHelper.MinimumEndingBlackRun`: seconds of black that end a
/// Chromaprint or subtitle recap. Both recap end tokens of the analysis hash
/// name it (`|stingEnd=black2`, `|subtitleRecapEnd=black2`), so changing it
/// bumps both.
pub(super) const MINIMUM_ENDING_BLACK_RUN: f64 = 2.0;

/// `RecapDetectionHelper.FirstBlackRunStart`: the start of the first black
/// run of at least `minimum` seconds that starts in `[earliest, latest]`. A
/// run is black frames with consecutive frame numbers (the recap scan numbers
/// every decoded frame); a run of n frames lasts n frame intervals, so 48
/// frames at 23.976 fps make 2.002 s, and a single frame never counts.
#[allow(clippy::cast_precision_loss)] // frame counts
pub(super) fn first_black_run_start(
    frames: &[BlackFrame],
    minimum: f64,
    earliest: f64,
    latest: f64,
) -> Option<f64> {
    let mut first = 0;
    for next in 1..=frames.len() {
        if next < frames.len() && frames[next].frame == frames[next - 1].frame + 1 {
            continue;
        }
        let start = frames[first].time;
        let count = (next - first) as f64;
        if start >= earliest
            && start <= latest
            && count > 1.0
            && (frames[next - 1].time - start) * count / (count - 1.0) >= minimum
        {
            return Some(start);
        }
        first = next;
    }
    None
}

/// `LatestBlackFrameTime`: the latest black frame in `[minimum, maximum]`.
fn latest_black_frame(frames: &[BlackFrame], minimum: f64, maximum: f64) -> Option<f64> {
    let mut latest: Option<f64> = None;
    for frame in frames {
        if frame.time < minimum || frame.time > maximum {
            continue;
        }
        if latest.is_none_or(|t| frame.time > t) {
            latest = Some(frame.time);
        }
    }
    latest
}

/// `BuildRecapFromBlackFrames`: from the start to the latest black frame
/// between `minimum` and `maximum`.
pub(super) fn recap_from_black_frames(
    frames: &[BlackFrame],
    minimum: f64,
    maximum: f64,
) -> Option<(f64, f64)> {
    latest_black_frame(frames, minimum, maximum).map(|t| (0.0, t))
}

/// `BuildRecapFromSting` (PR 955, `67c224a` PR 1076): a recap around a
/// shared Chromaprint sting, ending at the start of the first black run of at
/// least [`MINIMUM_ENDING_BLACK_RUN`] that starts after the sting and
/// `minimum`, no later than the boundary (the latest black frame there,
/// where the black-frame fallback ends, often lies in a dark cold open). It
/// starts at 0 unless `anchor` is on and the sting starts after
/// [`COLD_OPEN_START_THRESHOLD`]: then at the latest black frame
/// [`COLD_OPEN_LEAD_IN`] before the sting, or at the sting, and an anchored
/// recap shorter than `minimum` is none. The time adjustment still snaps a
/// start near 0 to 0.
fn recap_from_sting(
    sting: (f64, f64),
    frames: &[BlackFrame],
    minimum: f64,
    boundary: f64,
    anchor: bool,
) -> Option<(f64, f64)> {
    let earliest = minimum.max(sting.1.ceil());
    let end = first_black_run_start(frames, MINIMUM_ENDING_BLACK_RUN, earliest, boundary)?;
    if !anchor || sting.0 <= COLD_OPEN_START_THRESHOLD {
        return Some((0.0, end));
    }
    let start = latest_black_frame(frames, sting.0 - COLD_OPEN_LEAD_IN, sting.0).unwrap_or(sting.0);
    (end - start >= minimum).then_some((start, end))
}

impl DetectSegmentsTask {
    /// `BlackFrameAnalyzer.DetectCreditsAsync`: one item's credits, from a
    /// chapter that starts a black run (`UseChapterMarkersBlackFrame`), else
    /// by bisection, without adjusting times or writing; the credits pass
    /// combines them with the other candidates. `search_start` (the distance
    /// from the end the bisection starts at) carries between the season's
    /// items: it is reset and found as upstream, and seeded from a valid
    /// result.
    pub(super) async fn legacy_black_frame_credits(
        &self,
        (entry, chapters): (&QueuedEpisode, &[ChapterInfo]),
        search_start: &mut f64,
        config: &IntroSkipperConfig,
    ) -> Result<Option<(f64, f64)>, ProcessError> {
        let mut credits = None;
        if config.use_chapter_markers_black_frame {
            credits = self.credits_from_chapters(entry, chapters, config).await?;
        }
        if credits.is_none() {
            // A longer previous item's start can lie beyond this one's
            // window, which would cross the bisection's bounds.
            if *search_start > entry.duration - entry.credits_fingerprint_start {
                *search_start = 0.0;
            }
            if *search_start < f64::from(config.minimum_credits_duration) {
                *search_start = self.find_search_start(entry, config).await?;
            }
            credits = self.bisect_credits(entry, *search_start, config).await?;
        }
        let Some((start, end)) = credits.filter(|c| credits_combiner::is_valid(*c)) else {
            return Ok(None);
        };
        // The next item's credits are searched for around these.
        *search_start = entry.duration - start + f64::from(config.minimum_credits_duration);
        Ok(Some((start, end)))
    }

    /// `TryAnalyzeChaptersAsync` (12.0's form of `10.11` PR 890: `aba9322`,
    /// `a04c1e3`, `891c422`): only the latest chapter in the credits window
    /// is considered, so a failed credits chapter never hands the credits to
    /// an earlier act break; it is refused when it leaves more than the
    /// maximum credits duration, and must start on black and lie within
    /// [`MAX_CHAPTER_OFFSET_FROM_BLACK_RUN_START`] of the start of its black
    /// run: walking back a second at a time, some second before it is not
    /// black. A pre-credits fade longer than the 5 s 10.11 assumed passes.
    async fn credits_from_chapters(
        &self,
        entry: &QueuedEpisode,
        chapters: &[ChapterInfo],
        config: &IntroSkipperConfig,
    ) -> Result<Option<(f64, f64)>, ProcessError> {
        let latest = entry.duration - f64::from(config.minimum_credits_duration);
        let Some(start) = chapters
            .iter()
            .map(|c| chapter_analyzer::seconds(c.start_position_ticks))
            .filter(|s| *s >= entry.credits_fingerprint_start && *s <= latest)
            .max_by(f64::total_cmp)
        else {
            return Ok(None);
        };
        let maximum = if entry.category == Category::Movie {
            config.maximum_movie_credits_duration
        } else {
            config.maximum_credits_duration
        };
        if entry.duration - start > f64::from(maximum) {
            return Ok(None);
        }
        let black = |window| self.black_frames(entry, Mode::Credits, window, config);
        if black((start, start + 1.0)).await?.is_empty() {
            return Ok(None);
        }
        let scan_start = (start - (MAX_CHAPTER_OFFSET_FROM_BLACK_RUN_START + 1.0)).max(0.0);
        let mut probe = start - 1.0;
        while probe >= scan_start {
            if black((probe, probe + 1.0)).await?.is_empty() {
                return Ok(Some((start, entry.duration)));
            }
            probe -= 1.0;
        }
        Ok(None)
    }

    /// `FindSearchStartAsync`: the first distance from the end (in steps of
    /// two minimum credits) whose last second is not mostly black.
    async fn find_search_start(
        &self,
        entry: &QueuedEpisode,
        config: &IntroSkipperConfig,
    ) -> Result<f64, ProcessError> {
        let minimum = f64::from(config.minimum_credits_duration);
        let furthest = entry.duration - entry.credits_fingerprint_start;
        let mut distance = 3.0 * minimum;
        while distance < furthest {
            let scan = entry.duration - distance;
            if self
                .black_frames(entry, Mode::Credits, (scan - 1.0, scan), config)
                .await?
                .len()
                < 3
            {
                return Ok(distance);
            }
            distance += 2.0 * minimum;
        }
        Ok(furthest)
    }

    /// `AnalyzeMediaFileAsync`: bisect the distance from the end for the
    /// earliest two-second window holding a black frame, widening a bound
    /// the search runs into.
    pub(super) async fn bisect_credits(
        &self,
        entry: &QueuedEpisode,
        initial: f64,
        config: &IntroSkipperConfig,
    ) -> Result<Option<(f64, f64)>, ProcessError> {
        let minimum = f64::from(config.minimum_credits_duration);
        let distance = 2.0 * minimum;
        let furthest = entry.duration - entry.credits_fingerprint_start;
        let mut upper = initial.min(furthest);
        let mut lower = (initial - distance).max(minimum);
        let (mut start, mut end) = (upper, lower);
        let mut first_black = None;
        while start - end > MAXIMUM_ERROR {
            let midpoint = f64::midpoint(start, end);
            let scan = entry.duration - midpoint;
            let frames = self
                .black_frames(entry, Mode::Credits, (scan, scan + 2.0), config)
                .await?;
            if let Some(frame) = frames.first() {
                end = midpoint;
                first_black = Some(frame.time + scan);
                if upper - midpoint < MAXIMUM_ERROR {
                    upper = (upper + 0.5 * distance).min(furthest);
                    start = upper;
                }
            } else {
                start = midpoint - 2.0;
                if midpoint - lower < MAXIMUM_ERROR {
                    lower = (lower - 0.5 * distance).max(minimum);
                    end = lower;
                }
            }
        }
        Ok(first_black
            .filter(|t| *t > 0.0)
            .map(|t| (t, entry.duration)))
    }

    /// `RecapDetectionHelper.GetMaximumBoundaryAsync`: a recap ends before the
    /// recap detection limit and before the item's intro.
    pub(super) async fn recap_boundary(
        &self,
        entry: &QueuedEpisode,
        config: &IntroSkipperConfig,
    ) -> Result<f64, ServiceError> {
        let mut boundary = entry
            .duration
            .min(f64::from(config.maximum_recap_detection_duration));
        let segments = self.actions.segments(entry.episode_id).await?;
        if let Some(intro) = intro_store::timestamps(&segments)
            .get(&Mode::Introduction)
            .filter(|intro| intro.end > 0.0)
        {
            boundary = boundary.min(intro.start);
        }
        Ok(boundary)
    }

    /// `RecapDetectionHelper.DetectAdaptiveBlackFramesAsync` (PR 873): every
    /// frame of `[0, boundary]`, kept when at least as black as
    /// `BlackFrameMinimumPercentage` lifted by the window's own darkness
    /// (`NormalizeThreshold`), so a fade in dark content is not a recap's
    /// end. The chapter and Chromaprint recaps share it, so they agree on
    /// which frames are black.
    pub(super) async fn adaptive_recap_black_frames(
        &self,
        entry: &QueuedEpisode,
        boundary: f64,
        config: &IntroSkipperConfig,
    ) -> Result<Vec<BlackFrame>, ProcessError> {
        let frames = self
            .black_frames_at(entry, Mode::Recap, (0.0, boundary), 0, config)
            .await?;
        if frames.is_empty() {
            return Ok(frames);
        }
        let (minimum, _) = keyframe_scan::normalize_threshold(
            frames.iter().map(|frame| frame.percentage),
            config.black_frame_minimum_percentage,
        );
        Ok(frames
            .into_iter()
            .filter(|frame| frame.percentage >= minimum)
            .collect())
    }

    /// `DetectRecapUsingBlackFramesAsync`: the chapter analyzer's recap when
    /// no chapter names one, before `boundary` ([`Self::recap_boundary`]).
    pub(super) async fn recap_from_black_frames(
        &self,
        entry: &QueuedEpisode,
        boundary: f64,
        config: &IntroSkipperConfig,
    ) -> Result<Option<(f64, f64)>, ProcessError> {
        if boundary <= 0.0 {
            return Ok(None);
        }
        let frames = self
            .adaptive_recap_black_frames(entry, boundary, config)
            .await?;
        Ok(recap_from_black_frames(
            &frames,
            f64::from(config.minimum_recap_detection_duration),
            boundary,
        ))
    }

    /// The Chromaprint analyzer's recap step: both sides' cards become
    /// recaps, or the comparison is passed over (either missing, or longer
    /// than `maximum`).
    pub(super) async fn recap_pair(
        &self,
        (current, remaining): (&QueuedEpisode, &QueuedEpisode),
        (lhs, rhs): ((f64, f64), (f64, f64)),
        (maximum, config): (f64, &IntroSkipperConfig),
        frames: &mut HashMap<Uuid, Vec<BlackFrame>>,
    ) -> Result<Option<((f64, f64), (f64, f64))>, ServiceError> {
        let current = self.recap_from_card(current, lhs, config, frames).await?;
        let remaining = self.recap_from_card(remaining, rhs, config, frames).await?;
        Ok(match (current, remaining) {
            (Some(l), Some(r)) if l.1 - l.0 <= maximum && r.1 - r.0 <= maximum => Some((l, r)),
            _ => None,
        })
    }

    /// `BuildRecapFromChromaprintCandidateAsync`: a shared recap card (`card`)
    /// becomes a recap to the first black run of at least
    /// [`MINIMUM_ENDING_BLACK_RUN`] after it, before the boundary
    /// ([`recap_from_sting`]). `frames` caches each item's black frames for
    /// the pass. A scan that timed out ends the season's pass, as upstream's
    /// escaping `TimeoutException`; one that failed finds no frames.
    pub(super) async fn recap_from_card(
        &self,
        entry: &QueuedEpisode,
        card: (f64, f64),
        config: &IntroSkipperConfig,
        frames: &mut HashMap<Uuid, Vec<BlackFrame>>,
    ) -> Result<Option<(f64, f64)>, ServiceError> {
        if card.1 <= 0.0 {
            return Ok(None);
        }
        let boundary = self.recap_boundary(entry, config).await?;
        if boundary <= card.1 {
            return Ok(None);
        }
        let frames = match frames.entry(entry.episode_id) {
            Entry::Occupied(cached) => cached.into_mut(),
            Entry::Vacant(slot) => slot.insert(
                match self
                    .adaptive_recap_black_frames(entry, boundary, config)
                    .await
                {
                    Ok(frames) => frames,
                    Err(err @ ProcessError::TimedOut(_)) => {
                        return Err(ServiceError::backend_source(err));
                    }
                    Err(err) => {
                        tracing::debug!(%err, item = entry.name, "intro skipper: recap black frames failed");
                        Vec::new()
                    }
                },
            ),
        };
        Ok(recap_from_sting(
            card,
            frames,
            f64::from(config.minimum_recap_detection_duration),
            boundary,
            config.anchor_recap_to_cold_open,
        ))
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact frame times
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ffmpeg::{FakeFfmpeg, FfmpegService};
    use crate::intro_skipper::tests::{TWO_EPISODES, harness};

    fn frame(percentage: i32, time: f64, frame: i64) -> BlackFrame {
        BlackFrame {
            percentage,
            time,
            frame,
        }
    }

    /// `TryAnalyzeChaptersAsync_*` (12.0's form of PR 890) through the
    /// legacy analyzer's chapter step: a 2444.6 s episode whose credits
    /// window starts at 2000 s (`duration` for the third case), frames black
    /// from `black_from`, and its chapters at `chapters`. Only the latest
    /// suitable chapter is considered, so the act break at 2274 s is never
    /// probed; a second from the chapter is probed, then a second at a time
    /// back to the first that is not black, at most 16 s back. The credits
    /// and the probes as `(start, end)`.
    #[rstest::rstest]
    #[case::the_black_run_starts_outside_the_scan_window(
        2444.6, 2399.0, &[2417], None,
        &[2417.0, 2416.0, 2415.0, 2414.0, 2413.0, 2412.0, 2411.0, 2410.0, 2409.0, 2408.0, 2407.0, 2406.0, 2405.0, 2404.0, 2403.0, 2402.0, 2401.0]
    )]
    #[case::a_pre_credits_fade_longer_than_five_seconds(
        2444.6, 2394.0, &[2274, 2400], Some((2400.0, 2444.6)),
        &[2400.0, 2399.0, 2398.0, 2397.0, 2396.0, 2395.0, 2394.0, 2393.0]
    )]
    #[case::chapter_credits_over_the_maximum(2900.0, 2400.0, &[2400], None, &[])]
    #[tokio::test]
    async fn credits_chapters_start_a_black_run(
        #[case] duration: f64,
        #[case] black_from: f64,
        #[case] chapters: &[i64],
        #[case] expected: Option<(f64, f64)>,
        #[case] probes: &[f64],
    ) {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let fake = Arc::new(FakeFfmpeg {
            black_from: Some(black_from),
            ..FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&fake) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        let chapters: Vec<ChapterInfo> = chapters
            .iter()
            .map(|start| ChapterInfo {
                start_position_ticks: start * 10_000_000,
                ..ChapterInfo::default()
            })
            .collect();
        let config = IntroSkipperConfig::default();
        let queued = task.queue(&config, None).await.expect("queue");
        let entry = QueuedEpisode {
            duration,
            credits_fingerprint_start: 2000.0,
            credits_fingerprint_end: duration,
            ..queued[0].1[0].clone()
        };
        assert_eq!(
            task.credits_from_chapters(&entry, &chapters, &config)
                .await
                .expect("probe"),
            expected
        );
        let probed: Vec<(f64, f64)> = fake
            .log
            .lock()
            .expect("log")
            .iter()
            .filter(|c| c.0 == "blackframe")
            .map(|c| (c.2, c.3))
            .collect();
        let expected: Vec<(f64, f64)> = probes.iter().map(|s| (*s, s + 1.0)).collect();
        assert_eq!(probed, expected);
    }

    /// `TestChapterAnalyzer.BuildRecapFromBlackFrames_*`.
    #[rstest::rstest]
    // ReturnsSegmentFromStartToLatestFrameInRange
    #[case(&[frame(95, 32.5, 123), frame(92, 18.25, 90), frame(90, 45.0, 150)], 120.0, Some((0.0, 45.0)))]
    // ReturnsLatestFrameBeforeIntroBoundary
    #[case(&[frame(95, 32.5, 123), frame(92, 72.0, 250), frame(90, 90.0, 300)], 80.0, Some((0.0, 72.0)))]
    // ReturnsNull_WhenFrameBeforeMinimumDuration
    #[case(&[frame(90, 3.5, 20)], 120.0, None)]
    fn recaps_from_black_frames(
        #[case] frames: &[BlackFrame],
        #[case] maximum: f64,
        #[case] expected: Option<(f64, f64)>,
    ) {
        assert_eq!(recap_from_black_frames(frames, 5.0, maximum), expected);
    }

    /// `TestRecapDetection.BuildRecapFromSting_StartsAtColdOpenFadeOnlyWhenAnchored`
    /// over [`recap_black_frames`] (the fade after a cold open at 28 s, the
    /// black that ends the recap at 90 s); a 5 s sting; the scan ends at
    /// 120 s.
    #[rstest::rstest]
    #[case(true, 35.0, 28.0)]
    #[case(false, 35.0, 0.0)]
    #[case(true, 4.0, 0.0)]
    #[case(true, 75.0, 75.0)]
    fn a_recap_starts_at_the_cold_open_fade_only_when_anchored(
        #[case] anchor: bool,
        #[case] sting_start: f64,
        #[case] expected_start: f64,
    ) {
        let frames = recap_black_frames();
        assert_eq!(
            recap_from_sting(
                (sting_start, sting_start + 5.0),
                &frames,
                15.0,
                120.0,
                anchor
            ),
            Some((expected_start, 90.0))
        );
    }

    /// `BuildRecapFromSting_ReturnsNull_WhenNoBlackFrameClosesTheRecap` and
    /// `…_WhenAnchoredRecapIsShorterThanMinimum` (`67c224a`'s form): a black
    /// frame at 28 s closes nothing, and with a black run from 41 s it closes
    /// a 0–41 recap, but anchoring it at 28 leaves 13 s, under the minimum.
    #[rstest::rstest]
    #[case(dense(28.0, 28.0))]
    #[case([dense(28.0, 28.0), dense(41.0, 43.5)].concat())]
    fn an_anchored_recap_needs_its_end_and_its_minimum(#[case] frames: Vec<BlackFrame>) {
        assert_eq!(
            recap_from_sting((35.0, 40.0), &frames, 15.0, 120.0, true),
            None
        );
    }

    /// `DetectAdaptiveBlackFramesAsync` over a 120 s recap window whose scan
    /// reports `scan` (upstream's `RecapScan`, the fake keeping what
    /// `blackframe`'s `amount` lets through), with the recap
    /// `BuildRecapFromBlackFrames` makes of them and the scans run as
    /// `(start, end, threshold)`.
    async fn adaptive(
        scan: Vec<BlackFrame>,
        configure: impl FnOnce(&mut IntroSkipperConfig),
    ) -> (Vec<i32>, Option<(f64, f64)>, Vec<(f64, f64, i32)>) {
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let fake = Arc::new(FakeFfmpeg {
            range_frames: Some(scan),
            ..FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&fake) as Arc<dyn FfmpegService>,
            ..h.task.clone()
        };
        let mut config = IntroSkipperConfig {
            minimum_recap_detection_duration: 5,
            ..IntroSkipperConfig::default()
        };
        configure(&mut config);
        let queued = task.queue(&config, None).await.expect("queue");
        let frames = task
            .adaptive_recap_black_frames(&queued[0].1[0], 120.0, &config)
            .await
            .expect("scan");
        let recap = recap_from_black_frames(
            &frames,
            f64::from(config.minimum_recap_detection_duration),
            120.0,
        );
        let scans = fake
            .log
            .lock()
            .expect("log")
            .iter()
            .map(|c| (c.2, c.3, c.4))
            .collect();
        (frames.iter().map(|f| f.percentage).collect(), recap, scans)
    }

    /// `DetectAdaptiveRecapBlackFrames_NormalizesThresholdFromFullDistributionScan`:
    /// the scan reports every frame (`amount=0`), so the baseline (1st
    /// percentile) is 2 and the normalized minimum stays at the configured
    /// 85. At `amount=50` the baseline would be 50, the minimum 89, and the
    /// recap would end at 40.
    #[tokio::test]
    async fn recap_black_frames_normalize_over_every_frame() {
        let scan = vec![
            frame(2, 12.0, 5),
            frame(5, 15.0, 8),
            frame(50, 20.0, 10),
            frame(95, 40.0, 20),
            frame(88, 80.0, 30),
        ];
        let (frames, recap, scans) = adaptive(scan, |c| {
            c.black_frame_minimum_percentage = 85;
            c.black_frame_threshold = 32;
        })
        .await;
        assert_eq!(frames, [95, 88]);
        assert_eq!(recap, Some((0.0, 80.0)));
        assert_eq!(scans, [(0.0, 120.0, 32)]);
    }

    /// `DetectAdaptiveRecapBlackFrames_BrightContent_KeepsConfiguredMinimum`:
    /// an 87 % fade in bright content meets the default 85 % minimum; the
    /// floor only tightens it for dark content.
    #[tokio::test]
    async fn a_fade_in_bright_content_ends_the_recap() {
        assert_eq!(
            IntroSkipperConfig::default().black_frame_minimum_percentage,
            85
        );
        let mut scan: Vec<BlackFrame> = (0..40)
            .map(|i| frame(i % 4, f64::from(i) * 0.5, i.into()))
            .collect();
        scan.push(frame(87, 42.0, 1008));
        let (frames, recap, scans) = adaptive(scan, |_| ()).await;
        assert_eq!(frames, [87]);
        assert_eq!(recap, Some((0.0, 42.0)));
        let threshold = IntroSkipperConfig::default().black_frame_threshold;
        assert_eq!(scans, [(0.0, 120.0, threshold)]);
    }

    /// `DetectAdaptiveRecapBlackFrames_DarkContent_RaisesThreshold`: the same
    /// fade in dark content (45 % black throughout) is not black enough: the
    /// floor caps at 30, lifting the minimum to 89.
    #[tokio::test]
    async fn a_fade_in_dark_content_does_not() {
        let mut scan: Vec<BlackFrame> = (0..100)
            .map(|i| frame(45, f64::from(i) * 0.5, i.into()))
            .collect();
        scan.push(frame(87, 42.0, 1008));
        let (frames, recap, scans) = adaptive(scan, |_| ()).await;
        assert!(frames.is_empty(), "{frames:?}");
        assert_eq!(recap, None);
        assert_eq!(scans.len(), 1);
    }

    /// `BlackFrameFixtures.CreateDenseFrames`: two frames a second from
    /// `start` to `end`, numbered from `start * 2`.
    #[allow(clippy::cast_possible_truncation)]
    fn dense(start: f64, end: f64) -> Vec<BlackFrame> {
        let mut frames = Vec::new();
        let (mut time, mut number) = (start, (start * 2.0) as i64);
        while time <= end {
            frames.push(frame(100, time, number));
            time += 0.5;
            number += 1;
        }
        frames
    }

    /// `BlackFrameFixtures.RecapBlackFrames`: a 3 s ident at 8 s, a fade at
    /// 28 s, a 1 s cut at 50 s, the 3 s black that ends the recap at 90 s and
    /// a dark frame at 105 s.
    fn recap_black_frames() -> Vec<BlackFrame> {
        [
            dense(8.0, 10.5),
            dense(28.0, 28.0),
            dense(50.0, 50.5),
            dense(90.0, 92.5),
            dense(105.0, 105.0),
        ]
        .concat()
    }

    /// `TestRecapDetection.BuildRecapFromSting_EndsAtTheFirstLongBlackRunAfterTheSting`:
    /// a 5 s sting and a 15 s minimum ([`DetectSegmentsTask::recap_from_card`]'s
    /// earliest end).
    #[rstest::rstest]
    #[case(0.0, 120.0, Some(90.0))]
    #[case(88.0, 120.0, None)]
    #[case(35.0, 89.0, None)]
    fn a_sting_recap_ends_at_the_first_long_black_run(
        #[case] sting_start: f64,
        #[case] boundary: f64,
        #[case] expected: Option<f64>,
    ) {
        let earliest = 15f64.max((sting_start + 5.0).ceil());
        assert_eq!(
            first_black_run_start(
                &recap_black_frames(),
                MINIMUM_ENDING_BLACK_RUN,
                earliest,
                boundary
            ),
            expected
        );
    }

    /// `FirstBlackRunStart`: a run of n frames lasts n frame intervals; a
    /// single frame never counts; a run must start inside the range.
    #[rstest::rstest]
    #[case(&[frame(100, 10.0, 20), frame(100, 10.5, 21), frame(100, 11.0, 22)], 1.5, 0.0, 60.0, Some(10.0))]
    #[case(&[frame(100, 10.0, 20), frame(100, 10.5, 21), frame(100, 11.0, 22)], 1.6, 0.0, 60.0, None)]
    #[case(&[frame(100, 10.0, 20)], 0.0, 0.0, 60.0, None)]
    #[case(&[frame(100, 10.0, 20), frame(100, 10.5, 22)], 0.5, 0.0, 60.0, None)]
    #[case(&[frame(100, 10.0, 20), frame(100, 10.5, 21)], 1.0, 10.5, 60.0, None)]
    #[case(&[frame(100, 10.0, 20), frame(100, 10.5, 21)], 1.0, 0.0, 10.0, Some(10.0))]
    #[case(&[], 0.0, 0.0, 60.0, None)]
    fn black_runs(
        #[case] frames: &[BlackFrame],
        #[case] minimum: f64,
        #[case] earliest: f64,
        #[case] latest: f64,
        #[case] expected: Option<f64>,
    ) {
        assert_eq!(
            first_black_run_start(frames, minimum, earliest, latest),
            expected
        );
    }
}
