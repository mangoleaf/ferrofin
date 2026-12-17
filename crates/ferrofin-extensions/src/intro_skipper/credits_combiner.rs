//! Combining an episode's credits candidates into the parts to store — port
//! of the plugin's `CreditsCandidateCombiner` (intro-skipper `12.0`
//! `e29a760`: `a3428a9` PR 958, `4787fc6` PR 1151, `54d4aa1` PR 1154).
//!
//! A candidate that ends within the minimum credits duration of the window
//! end is extended to it: nothing that short after credits can be a credits
//! scene of its own, and shared audio stops a few seconds early at the
//! fade-out. Candidates that then overlap or lie within
//! [`MERGE_GAP_SECONDS`] of each other merge into one part from the earliest
//! start to the latest end; farther apart they stay separate under their own
//! source, and a part made only of keyframe candidates with more than
//! [`MAXIMUM_STORY_BETWEEN_PARTS_SECONDS`] of story before the next part that
//! stays is dropped: a lettered black scene inside the episode, such as a
//! text screen, reads as credits to the keyframe analyzer. A part that merged
//! with a chapter or Chromaprint candidate stays, and so does the latest.
//! A credits chapter's end is an authored credits-to-content boundary (a
//! hard boundary): no candidate extends or merges across it, and a keyframe
//! or Chromaprint candidate reaching past it is capped there. A producer
//! that grows or moves a candidate before it is combined asks
//! [`within_merge_gap`] and [`same_cap`], the tests `combine` runs.

/// Where a credits candidate came from (`SegmentSource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    /// A credits chapter match.
    Chapter,
    /// The season-wide Chromaprint comparison.
    Chromaprint,
    /// A black scene of the keyframe analyzer, or the legacy analyzer's
    /// credits.
    BlackFrame,
    /// The keyframe analyzer's card run.
    KeyframeVisuals,
    /// Candidates merged into one part.
    Combined,
}

/// A candidate or a part: `(start, end)` seconds and its source.
pub(super) type Candidate = ((f64, f64), Source);

/// Chapter starts are rounded to ticks; half a second absorbs that and
/// keyframe jitter (`BoundaryTolerance`).
const BOUNDARY_TOLERANCE: f64 = 0.5;

/// `MergeGapSeconds`.
const MERGE_GAP_SECONDS: f64 = 20.0;

/// The most story a mid-credits or post-credits scene leaves between two
/// credits parts; the widest in upstream's measured corpus is 132 s.
const MAXIMUM_STORY_BETWEEN_PARTS_SECONDS: f64 = 180.0;

/// `Segment.Valid`: an end past 0 and past the start.
pub(super) fn is_valid((start, end): (f64, f64)) -> bool {
    end > 0.0 && end > start
}

/// `Combine`: the parts to store, ordered by start; empty when no candidate
/// is valid. `window_end_reach` is how close to the window end a candidate
/// must end to be extended to it; `None` for the minimum duration. A season
/// that derives its previews passes [`preview_window_end_reach`], so a short
/// preview after the credits is not swallowed by them.
pub(super) fn combine(
    candidates: &[Candidate],
    window_end: f64,
    minimum_duration: i32,
    window_end_reach: Option<f64>,
) -> Vec<Candidate> {
    let chapters: Vec<(f64, f64)> = candidates
        .iter()
        .filter(|(_, source)| *source == Source::Chapter)
        .map(|(range, _)| *range)
        .collect();
    let boundaries = hard_boundaries(&chapters, window_end);
    let reach = window_end_reach.unwrap_or_else(|| f64::from(minimum_duration));
    let mut ordered: Vec<Candidate> = candidates
        .iter()
        .filter(|(range, _)| is_valid(*range))
        .filter_map(|&candidate| bound(candidate, &boundaries, window_end, minimum_duration, reach))
        .collect();
    ordered.sort_by(|a, b| a.0.0.total_cmp(&b.0.0));

    // Each part remembers whether it holds only keyframe candidates.
    let mut parts: Vec<(Candidate, bool)> = Vec::with_capacity(ordered.len());
    for candidate in ordered {
        if let Some((((_, end), source), keyframe_only)) = parts.last_mut()
            && within_merge_gap(*end, candidate.0.0)
            && !boundaries.iter().any(|b| {
                *b >= *end - BOUNDARY_TOLERANCE && *b <= candidate.0.0 + BOUNDARY_TOLERANCE
            })
        {
            *end = end.max(candidate.0.1);
            *source = Source::Combined;
            *keyframe_only &= is_keyframe(candidate.1);
            continue;
        }
        parts.push((candidate, is_keyframe(candidate.1)));
    }

    // Latest first, so each part is measured against the nearest part that
    // stays.
    let mut kept = Vec::with_capacity(parts.len());
    let mut next_start: Option<f64> = None;
    for &(part, keyframe_only) in parts.iter().rev() {
        if keyframe_only
            && next_start.is_some_and(|next| next - part.0.1 > MAXIMUM_STORY_BETWEEN_PARTS_SECONDS)
        {
            continue;
        }
        kept.push(part);
        next_start = Some(part.0.0);
    }
    kept.reverse();
    kept
}

/// `WithinMergeGap`: whether a candidate starting at `start` lies within the
/// merge gap of one ending at `end`, overlap included, so that [`combine`]
/// merges the two unless a hard boundary lies between them.
pub(super) fn within_merge_gap(end: f64, start: f64) -> bool {
    start <= end + MERGE_GAP_SECONDS
}

/// `SameCap`: whether [`combine`] caps a non-chapter candidate at the same
/// hard boundary, or at none, whether it starts at `start` or at
/// `other_start`. A producer that moves a start back asks it: a different
/// cap is a boundary between the two starts, and the moved candidate would
/// be capped there and lose what lies after it.
pub(super) fn same_cap(boundaries: &[f64], start: f64, other_start: f64) -> bool {
    cap(boundaries, start) == cap(boundaries, other_start)
}

/// `HardBoundaries`: the authored credits-to-content boundaries `combine`
/// caps at, ascending: each credits chapter's end that is not inside another
/// credits chapter (two adjacent credits chapters share a boundary that is
/// not a boundary to content) and not the window end. Invalid chapters are
/// ignored.
pub(super) fn hard_boundaries(chapters: &[(f64, f64)], window_end: f64) -> Vec<f64> {
    let valid: Vec<(f64, f64)> = chapters.iter().copied().filter(|c| is_valid(*c)).collect();
    let mut boundaries: Vec<f64> = valid
        .iter()
        .map(|(_, end)| *end)
        .filter(|b| {
            *b < window_end - BOUNDARY_TOLERANCE
                && !valid.iter().any(|(start, end)| {
                    *b >= start - BOUNDARY_TOLERANCE && *b < end - BOUNDARY_TOLERANCE
                })
        })
        .collect();
    boundaries.sort_by(f64::total_cmp);
    boundaries
}

/// `Cap`: the first hard boundary after `start`.
fn cap(boundaries: &[f64], start: f64) -> Option<f64> {
    boundaries
        .iter()
        .copied()
        .filter(|b| *b > start + BOUNDARY_TOLERANCE)
        .min_by(f64::total_cmp)
}

/// `Bound`: a non-chapter candidate capped at the first hard boundary after
/// its start (`None` when that leaves less than the minimum), and any
/// candidate that reaches the window end extended to it, unless a hard
/// boundary stands in the way.
fn bound(
    ((start, end), source): Candidate,
    boundaries: &[f64],
    window_end: f64,
    minimum_duration: i32,
    reach: f64,
) -> Option<Candidate> {
    let mut end = end;
    if source != Source::Chapter
        && let Some(cap) = cap(boundaries, start)
        && end > cap
    {
        end = cap;
        if end - start < f64::from(minimum_duration) {
            return None;
        }
    }
    // `ReachesWindowEnd`.
    if end > window_end - reach
        && end < window_end
        && !boundaries.iter().any(|b| *b >= end - BOUNDARY_TOLERANCE)
    {
        end = window_end;
    }
    Some(((start, end), source))
}

/// Whether a candidate is the keyframe analyzer's.
fn is_keyframe(source: Source) -> bool {
    matches!(source, Source::BlackFrame | Source::KeyframeVisuals)
}

/// `AnimePreviewDeriver.ShortestTailSeconds`.
const SHORTEST_TAIL_SECONDS: i32 = 5;

/// `AnimePreviewDeriver.CreditsWindowEndReach`: how close to the window end
/// a credits candidate may end before it is extended to the end instead of
/// leaving the tail for a derived preview.
pub(super) fn preview_window_end_reach(
    minimum_credits_duration: i32,
    minimum_preview_duration: i32,
) -> f64 {
    let minimum_preview = minimum_preview_duration.min(SHORTEST_TAIL_SECONDS);
    f64::from(SHORTEST_TAIL_SECONDS.min(minimum_credits_duration.max(minimum_preview)))
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact fixture times
mod tests {
    use super::*;

    /// `TestCreditsCandidateCombiner`: seconds into a 450 second credits
    /// window with a 15 second minimum credits duration.
    const WINDOW_END: f64 = 450.0;
    const MINIMUM_DURATION: i32 = 15;

    fn parse(text: &str) -> Candidate {
        let (range, source) = text.trim().split_once(' ').expect("range and source");
        let (start, end) = range.split_once('-').expect("start-end");
        let source = match source {
            "Chapter" => Source::Chapter,
            "Chromaprint" => Source::Chromaprint,
            "BlackFrame" => Source::BlackFrame,
            "KeyframeVisuals" => Source::KeyframeVisuals,
            _ => Source::Combined,
        };
        (
            (start.parse().expect("start"), end.parse().expect("end")),
            source,
        )
    }

    fn combine_all(candidates: &[Candidate]) -> Vec<Candidate> {
        combine(candidates, WINDOW_END, MINIMUM_DURATION, None)
    }

    /// `ChromaprintContainsBlackFrame_MergesIntoOneCombinedSegment`: styled
    /// credits on dark art, then the black roll; the shared audio spans both
    /// and both stop a few seconds before the end.
    #[test]
    fn chromaprint_containing_black_frames_merges_into_one_part() {
        assert_eq!(
            combine_all(&[
                ((351.0, 448.0), Source::BlackFrame),
                ((227.0, 446.0), Source::Chromaprint),
            ]),
            [((227.0, 450.0), Source::Combined)]
        );
    }

    /// `CandidatesWithinMergeGap_MergeRegardlessOfOrder`.
    #[rstest::rstest]
    #[case(3.0)]
    #[case(20.0)]
    fn candidates_within_the_merge_gap_merge(#[case] gap: f64) {
        let shared_audio_first = combine_all(&[
            ((200.0, 340.0), Source::Chromaprint),
            ((340.0 + gap, 450.0), Source::BlackFrame),
        ]);
        let black_first = combine_all(&[
            ((200.0, 300.0), Source::BlackFrame),
            ((300.0 + gap, 450.0), Source::Chromaprint),
        ]);
        assert_eq!(shared_audio_first, [((200.0, 450.0), Source::Combined)]);
        assert_eq!(black_first, [((200.0, 450.0), Source::Combined)]);
    }

    /// `PartFarBeforeTheNext_GoesUnlessSomethingVouchesForIt`: a part made
    /// only of keyframe candidates with more than 180 s of story before the
    /// next part that stays goes, however many pieces it arrived in; a part
    /// that merged with a chapter or shared audio stays, and the latest part
    /// always does. A chapter's end caps the black after it.
    #[rstest::rstest]
    #[case::a_mid_credits_scene("10-30 BlackFrame; 200-240 BlackFrame", "10-30 BlackFrame")]
    #[case::a_text_screen_inside_the_episode(
        "10-30 BlackFrame; 220-260 BlackFrame",
        "220-260 BlackFrame"
    )]
    #[case::a_card_run_goes_the_same_way(
        "10-30 KeyframeVisuals; 220-260 BlackFrame",
        "220-260 BlackFrame"
    )]
    #[case::a_screen_in_two_pieces_goes_whole(
        "6-30 KeyframeVisuals; 10-30 BlackFrame; 220-260 BlackFrame",
        "220-260 BlackFrame"
    )]
    #[case::two_screens_before_a_far_roll(
        "10-30 BlackFrame; 100-120 BlackFrame; 310-350 BlackFrame",
        "310-350 BlackFrame"
    )]
    #[case::a_chapter_vouches_for_the_black(
        "5-25 Chapter; 10-30 BlackFrame; 220-260 BlackFrame",
        "5-25 Combined"
    )]
    #[case::so_does_shared_audio_over_it(
        "5-25 Chromaprint; 10-30 BlackFrame; 220-260 BlackFrame",
        "5-30 Combined"
    )]
    #[case::or_just_before_it(
        "0-5 Chromaprint; 10-30 BlackFrame; 220-260 BlackFrame",
        "0-30 Combined"
    )]
    #[case::shared_audio_70_s_later_is_the_next_part(
        "10-30 BlackFrame; 100-150 Chromaprint; 400-440 BlackFrame",
        "10-30 BlackFrame"
    )]
    #[case::only_keyframe_parts_go("10-30 Chromaprint; 220-260 BlackFrame", "10-30 Chromaprint")]
    fn a_part_far_before_the_next_goes_unless_something_vouches_for_it(
        #[case] candidates: &str,
        #[case] first: &str,
    ) {
        let parsed: Vec<Candidate> = candidates.split(';').map(parse).collect();
        let result = combine_all(&parsed);
        assert_eq!(result[0], parse(first));
        assert_eq!(result[result.len() - 1].0.0, parsed[parsed.len() - 1].0.0);
    }

    /// `CandidatesSeparatedByContent_StayApartUnderTheirOwnSources`: an
    /// ending song, an epilogue scene, then black dubbing cards.
    #[test]
    fn candidates_separated_by_content_stay_apart_under_their_own_sources() {
        assert_eq!(
            combine_all(&[
                ((401.0, 450.0), Source::BlackFrame),
                ((90.0, 179.0), Source::Chapter),
            ]),
            [
                ((90.0, 179.0), Source::Chapter),
                ((401.0, 450.0), Source::BlackFrame)
            ]
        );
    }

    /// `GapJustPastMergeGap_StaysApart`.
    #[test]
    fn a_gap_just_past_the_merge_gap_stays_apart() {
        let result = combine_all(&[
            ((100.0, 200.0), Source::Chromaprint),
            ((220.5, 450.0), Source::BlackFrame),
        ]);
        assert_eq!(result.len(), 2);
    }

    /// `ChapterCandidate_IsNeverShortenedByOtherCandidates`: a chaptered
    /// ending song with shared audio inside it, black dubbing cards one
    /// second after the chapter ends. The chapter keeps its full range and
    /// the cards beyond its authored end stay a part of their own.
    #[test]
    fn a_chapter_candidate_is_never_shortened() {
        assert_eq!(
            combine_all(&[
                ((320.0, 398.0), Source::Chromaprint),
                ((309.0, 398.0), Source::Chapter),
                ((399.0, 450.0), Source::BlackFrame),
            ]),
            [
                ((309.0, 398.0), Source::Combined),
                ((399.0, 450.0), Source::BlackFrame)
            ]
        );
    }

    /// `SingleCandidate_KeepsItsSource`.
    #[test]
    fn a_single_candidate_keeps_its_source() {
        assert_eq!(
            combine_all(&[((351.0, 420.0), Source::BlackFrame)]),
            [((351.0, 420.0), Source::BlackFrame)]
        );
    }

    /// `CandidateNearTheWindowEnd_IsExtendedToIt`.
    #[rstest::rstest]
    #[case::shared_audio_stops_7_s_before_the_end(443.0, 450.0)]
    #[case::just_inside_the_minimum_duration(435.5, 450.0)]
    #[case::a_credits_scene_still_fits(435.0, 435.0)]
    #[case::a_chapter_past_the_audio_end_keeps_its_end(452.0, 452.0)]
    fn a_candidate_near_the_window_end_is_extended_to_it(#[case] end: f64, #[case] expected: f64) {
        assert_eq!(
            combine_all(&[((326.0, end), Source::Chromaprint)]),
            [((326.0, expected), Source::Chromaprint)]
        );
    }

    /// `CandidateNearTheWindowEnd_InAPreviewSeason_IsExtendedOnlyOverTheShortReach`.
    #[rstest::rstest]
    #[case(441.0, 441.0)]
    #[case(445.0, 445.0)]
    #[case(446.0, 450.0)]
    fn a_preview_season_extends_only_over_the_short_reach(#[case] end: f64, #[case] expected: f64) {
        let reach = preview_window_end_reach(MINIMUM_DURATION, 15);
        assert_eq!(reach, 5.0);
        assert_eq!(
            combine(
                &[((326.0, end), Source::Chromaprint)],
                WINDOW_END,
                MINIMUM_DURATION,
                Some(reach)
            ),
            [((326.0, expected), Source::Chromaprint)]
        );
    }

    /// `CreditsChapterEnd_CapsAndBlocksOtherCandidates`: "Ending" 350 to 438
    /// followed by a named "Preview" chapter at 438: black frames that run
    /// into the preview are capped at it, and nothing extends across it.
    #[test]
    fn a_credits_chapter_end_caps_and_blocks_other_candidates() {
        assert_eq!(
            combine_all(&[
                ((350.0, 438.0), Source::Chapter),
                ((400.0, 449.5), Source::BlackFrame),
                ((300.0, 436.0), Source::Chromaprint),
            ]),
            [((300.0, 438.0), Source::Combined)]
        );
    }

    /// `CreditsChapterEnd_SeparatesACandidateBeyondIt`: the dubbing cards
    /// after the ending chapter stay a part of their own instead of merging
    /// across the boundary.
    #[test]
    fn a_credits_chapter_end_separates_a_candidate_beyond_it() {
        assert_eq!(
            combine_all(&[
                ((309.0, 398.0), Source::Chapter),
                ((399.0, 450.0), Source::BlackFrame),
            ]),
            [
                ((309.0, 398.0), Source::Chapter),
                ((399.0, 450.0), Source::BlackFrame)
            ]
        );
    }

    /// `CappedCandidateBelowMinimumDuration_IsDropped`.
    #[test]
    fn a_capped_candidate_below_the_minimum_is_dropped() {
        assert_eq!(
            combine_all(&[
                ((350.0, 438.0), Source::Chapter),
                ((430.0, 450.0), Source::BlackFrame),
            ]),
            [((350.0, 438.0), Source::Chapter)]
        );
    }

    /// `ATrailingRollAfterTheCreditsChapterEnd_IsNotCappedByIt`: "Ending"
    /// 150 to 210, content, then a black roll from 350: the roll is its own
    /// part and keeps its full length.
    #[test]
    fn a_trailing_roll_after_the_chapter_end_is_not_capped_by_it() {
        assert_eq!(
            combine_all(&[
                ((150.0, 210.0), Source::Chapter),
                ((350.0, 449.5), Source::BlackFrame),
            ]),
            [
                ((150.0, 210.0), Source::Chapter),
                ((350.0, 450.0), Source::BlackFrame)
            ]
        );
    }

    /// `AdjacentCreditsChapters_ShareNoHardBoundary`.
    #[test]
    fn adjacent_credits_chapters_share_no_hard_boundary() {
        assert_eq!(
            combine_all(&[
                ((300.0, 350.0), Source::Chapter),
                ((350.0, 450.0), Source::Chapter),
            ]),
            [((300.0, 450.0), Source::Combined)]
        );
        assert_eq!(
            hard_boundaries(&[(300.0, 350.0), (350.0, 400.0)], WINDOW_END),
            [400.0]
        );
    }

    /// `InvalidCandidates_AreIgnored`.
    #[test]
    fn invalid_candidates_are_ignored() {
        let result = combine_all(&[
            ((0.0, 0.0), Source::Chromaprint),
            ((351.0, 420.0), Source::BlackFrame),
        ]);
        assert_eq!(result, [((351.0, 420.0), Source::BlackFrame)]);
        assert_eq!(combine_all(&[]), Vec::<Candidate>::new());
    }

    /// `SameCap`: two starts are capped alike unless a boundary lies more
    /// than the tolerance after the earlier one and not more after the later.
    #[rstest::rstest]
    #[case::no_boundary(&[], 100.0, 140.0, true)]
    #[case::a_boundary_after_both(&[200.0], 100.0, 140.0, true)]
    #[case::a_boundary_before_both(&[90.0], 100.0, 140.0, true)]
    #[case::a_boundary_between(&[120.0], 100.0, 140.0, false)]
    #[case::within_the_tolerance_of_the_later(&[140.4], 100.0, 140.0, false)]
    #[case::within_the_tolerance_of_the_earlier(&[100.4], 100.0, 140.0, true)]
    fn same_cap_compares_the_caps_combine_applies(
        #[case] boundaries: &[f64],
        #[case] start: f64,
        #[case] other_start: f64,
        #[case] expected: bool,
    ) {
        assert_eq!(same_cap(boundaries, start, other_start), expected);
        assert_eq!(same_cap(boundaries, other_start, start), expected);
    }
}
