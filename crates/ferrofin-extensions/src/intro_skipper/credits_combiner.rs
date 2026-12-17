//! Combining an episode's credits candidates into the parts to store — port
//! of the plugin's `CreditsCandidateCombiner.Combine` (intro-skipper `12.0`
//! `e29a760`, with `4787fc6` PR 1151), over the keyframe analyzer's
//! candidates.
//!
//! A candidate that ends within the minimum credits duration of the window
//! end is extended to it: nothing that short after credits can be a credits
//! scene of its own. Candidates that then overlap or lie within
//! [`MERGE_GAP_SECONDS`] of each other merge into one part from the earliest
//! start to the latest end; farther apart they stay separate, and a part
//! with more than [`MAXIMUM_STORY_BETWEEN_PARTS_SECONDS`] of story before the
//! next part that stays is dropped: a lettered black scene inside the
//! episode, such as a text screen, reads as credits to the keyframe analyzer.
//! The latest part always stays. Upstream's chapter and Chromaprint
//! candidates, their hard boundaries and the parts they vouch for are not
//! here: the credits pass that produces them is not ported yet.

/// Where a credits candidate came from (`SegmentSource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    /// A black scene of the keyframe analyzer.
    BlackFrame,
    /// The keyframe analyzer's card run.
    KeyframeVisuals,
    /// Candidates merged into one part.
    Combined,
}

/// A candidate or a part: `(start, end)` seconds and its source.
pub(super) type Candidate = ((f64, f64), Source);

/// `MergeGapSeconds`.
const MERGE_GAP_SECONDS: f64 = 20.0;

/// The most story a mid-credits or post-credits scene leaves between two
/// credits parts; the widest in upstream's measured corpus is 132 s.
const MAXIMUM_STORY_BETWEEN_PARTS_SECONDS: f64 = 180.0;

/// `Combine`: the parts to store, ordered by start; empty when no candidate
/// is valid (`Segment.Valid`: an end past 0 and past the start).
/// `window_end_reach` is how close to the window end a candidate must end to
/// be extended to it; `None` for the minimum duration. A season that derives
/// its previews passes [`preview_window_end_reach`], so a short preview after
/// the credits is not swallowed by them.
pub(super) fn combine(
    candidates: &[Candidate],
    window_end: f64,
    minimum_duration: i32,
    window_end_reach: Option<f64>,
) -> Vec<Candidate> {
    let reach = window_end_reach.unwrap_or_else(|| f64::from(minimum_duration));
    let mut ordered: Vec<Candidate> = candidates
        .iter()
        .filter(|((start, end), _)| *end > 0.0 && end > start)
        .map(|&((start, end), source)| {
            // `Bound`: no hard boundary can stand in the way here.
            let end = if end > window_end - reach && end < window_end {
                window_end
            } else {
                end
            };
            ((start, end), source)
        })
        .collect();
    ordered.sort_by(|a, b| a.0.0.total_cmp(&b.0.0));

    // Each part remembers whether it holds only keyframe candidates.
    let mut parts: Vec<(Candidate, bool)> = Vec::with_capacity(ordered.len());
    for candidate in ordered {
        if let Some((((_, end), source), keyframe_only)) = parts.last_mut()
            && candidate.0.0 <= *end + MERGE_GAP_SECONDS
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

    /// `PartFarBeforeTheNext_GoesUnlessSomethingVouchesForIt`, its rows with
    /// keyframe candidates only: a part with more than 180 s of story before
    /// the next part that stays goes, however many pieces it arrived in, and
    /// the latest part always stays.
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
    fn a_part_far_before_the_next_goes(#[case] candidates: &str, #[case] first: &str) {
        let parsed: Vec<Candidate> = candidates.split(';').map(parse).collect();
        let result = combine_all(&parsed);
        assert_eq!(result[0], parse(first));
        assert_eq!(result[result.len() - 1].0.0, parsed[parsed.len() - 1].0.0);
    }

    /// `CandidatesWithinMergeGap_MergeRegardlessOfOrder`, on keyframe
    /// candidates.
    #[rstest::rstest]
    #[case(3.0)]
    #[case(20.0)]
    fn candidates_within_the_merge_gap_merge(#[case] gap: f64) {
        let result = combine_all(&[
            ((340.0 + gap, 450.0), Source::BlackFrame),
            ((200.0, 340.0), Source::KeyframeVisuals),
        ]);
        assert_eq!(result, [((200.0, 450.0), Source::Combined)]);
    }

    /// `GapJustPastMergeGap_StaysApart`.
    #[test]
    fn a_gap_just_past_the_merge_gap_stays_apart() {
        let result = combine_all(&[
            ((100.0, 200.0), Source::KeyframeVisuals),
            ((220.5, 450.0), Source::BlackFrame),
        ]);
        assert_eq!(result.len(), 2);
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
    #[case(443.0, 450.0)]
    #[case(435.5, 450.0)]
    #[case(435.0, 435.0)]
    #[case(452.0, 452.0)]
    fn a_candidate_near_the_window_end_is_extended_to_it(#[case] end: f64, #[case] expected: f64) {
        assert_eq!(
            combine_all(&[((326.0, end), Source::BlackFrame)]),
            [((326.0, expected), Source::BlackFrame)]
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
                &[((326.0, end), Source::BlackFrame)],
                WINDOW_END,
                MINIMUM_DURATION,
                Some(reach)
            ),
            [((326.0, expected), Source::BlackFrame)]
        );
    }

    /// `InvalidCandidates_AreIgnored`.
    #[test]
    fn invalid_candidates_are_ignored() {
        let result = combine_all(&[
            ((0.0, 0.0), Source::KeyframeVisuals),
            ((351.0, 420.0), Source::BlackFrame),
        ]);
        assert_eq!(result, [((351.0, 420.0), Source::BlackFrame)]);
        assert_eq!(combine_all(&[]), Vec::<Candidate>::new());
    }
}
