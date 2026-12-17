//! Pure Chromaprint fingerprint comparison for intro/credits detection.
//!
//! A faithful port of the Intro Skipper plugin's comparison math
//! (`IntroSkipper/Analyzers/ChromaprintAnalyzer.cs` and
//! `Data/ChromaprintConstants.cs` of its `12.0` line, GPL-3.0-only,
//! github.com/intro-skipper/intro-skipper). Given two episodes' Chromaprint
//! fingerprints (arrays of `u32` points, one per ~0.124 s of audio), it finds
//! the shared region — the intro or the credits.
//!
//! This crate is pure: no I/O, no ffmpeg. Producing the fingerprints (via
//! `fpcalc`/ffmpeg) and turning the result into media segments lives in the
//! `ferrofin-extensions` intro-skipper module; keeping the math here makes it
//! unit-testable against the C# constants as the oracle.
//!
//! ## Algorithm
//!
//! 1. Build an inverted index (`point → last index`) for each fingerprint.
//! 2. For every left point, look for a right point within `±inverted_index_shift`
//!    of its value; each hit yields a candidate index *shift* (`rhs_i − lhs_i`),
//!    kept in the order upstream's .NET collections enumerate them.
//! 3. For each candidate shift, XOR the two fingerprints over their whole
//!    overlap at that alignment and keep the positions whose bitwise
//!    difference is `≤ max_bit_diff` bits.
//! 4. Runs of kept positions continue across gaps of `≤ max_time_skip`
//!    seconds; outside recaps, two neighbouring runs of at least 8 s also join
//!    across a gap of at most half the shorter one, while the joined run stays
//!    within the mode's maximum. The longest run is that shift's shared region.
//! 5. Across all shifts, select the longest region (intro/credits) or the
//!    earliest (recap) by its left side, the first candidate on a tie; snap a
//!    start within 5 s to 0.

use indexmap::{IndexMap, IndexSet};

/// Seconds of audio each Chromaprint point represents (the hop duration).
///
/// Chromaprint's hop is `4096 / 3` samples in integer division at 11025 Hz,
/// so this is `1365 / 11025 ≈ 0.12381 s` (`ChromaprintConstants`, `1380a65`).
pub const SAMPLE_DURATION: f64 = 1365.0 / 11025.0;

/// A shared region starting this close to the start of its fingerprint starts
/// at 0 (`StartSnapSeconds`).
const START_SNAP_SECONDS: f64 = 5.0;

/// Two runs on one shift join across a gap longer than `max_time_skip` only
/// when both last at least this long, in seconds (`BridgeMinimumRunDuration`):
/// they sit on the same timeline in both episodes, so the gap is shared
/// material with something laid over it, or a gag that changes every episode
/// inside a fixed title sequence.
const BRIDGE_MINIMUM_RUN_DURATION: f64 = 8.0;

/// The longest gap two such runs join across, as a share of the shorter one
/// (`BridgeMaximumGapShare`).
const BRIDGE_MAXIMUM_GAP_SHARE: f64 = 0.5;

/// Which kind of shared region is being detected (drives region selection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalysisMode {
    /// An episode's opening titles — the longest shared region.
    Introduction,
    /// End credits — the longest shared region (of the tail audio).
    Credits,
    /// A "previously on" recap — the earliest shared region.
    Recap,
}

/// A half-open time span in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeRange {
    /// Start time (seconds).
    pub start: f64,
    /// End time (seconds).
    pub end: f64,
}

impl TimeRange {
    /// A range covering `[start, end]`.
    #[must_use]
    pub fn new(start: f64, end: f64) -> Self {
        Self { start, end }
    }

    /// The span in seconds (`end − start`).
    #[must_use]
    pub fn duration(&self) -> f64 {
        self.end - self.start
    }
}

/// The tunable comparison parameters (Intro Skipper's `PluginConfiguration`
/// analysis knobs). Defaults mirror the C# defaults.
#[derive(Debug, Clone, Copy)]
pub struct CompareConfig {
    /// Fuzzy point-value tolerance when matching points across episodes
    /// (`InvertedIndexShift`, default 2).
    pub inverted_index_shift: i32,
    /// Maximum Hamming distance (set bits, out of 32) two points may differ and
    /// still be "similar" (`MaximumFingerprintPointDifferences`, default 6).
    pub max_bit_diff: u32,
    /// Maximum gap (seconds) between similar points before the run breaks
    /// (`MaximumTimeSkip`, default 3.5).
    pub max_time_skip: f64,
    /// Minimum duration (seconds) a shared region must span to count
    /// (`GetMinimumRegionDuration`: `MinimumIntroDuration`, default 15, for
    /// intros; `MinimumCreditsDuration` for credits; 3 for a recap card).
    pub min_region_duration: f64,
    /// The longest (seconds) an introduction's joined run may grow to
    /// (`MaximumIntroDuration`, default 120): a longer one would be discarded
    /// as a whole, so the join is refused.
    pub max_intro_duration: f64,
}

impl Default for CompareConfig {
    fn default() -> Self {
        Self {
            inverted_index_shift: 2,
            max_bit_diff: 6,
            max_time_skip: 3.5,
            min_region_duration: 15.0,
            max_intro_duration: 120.0,
        }
    }
}

/// Builds the inverted index `point value → last index it appears at`, in
/// the order the points first appear (a .NET `Dictionary` with no removals
/// enumerates in insertion order, and an update keeps a key in place).
///
/// Port of `CreateInvertedIndex`.
#[must_use]
pub fn create_inverted_index(fingerprint: &[u32]) -> IndexMap<u32, usize> {
    let mut index = IndexMap::with_capacity(fingerprint.len());
    for (i, &point) in fingerprint.iter().enumerate() {
        index.insert(point, i);
    }
    index
}

/// Finds every shared time-range candidate between two fingerprints, as parallel
/// `(lhs, rhs)` range lists (one pair per productive index shift), in
/// upstream's candidate order.
///
/// Port of `SearchInvertedIndex`.
#[must_use]
pub fn search_inverted_index(
    lhs: &[u32],
    rhs: &[u32],
    mode: AnalysisMode,
    cfg: &CompareConfig,
) -> (Vec<TimeRange>, Vec<TimeRange>) {
    let lhs_index = create_inverted_index(lhs);
    let rhs_index = create_inverted_index(rhs);

    // Candidate index shifts: for each left point, if the right episode has a
    // point within ±inverted_index_shift of its value, the two align at
    // `rhs_i − lhs_i`. Kept in insertion order, as upstream's `HashSet`
    // enumerates them: the order decides which of two equal regions wins.
    let mut shifts = IndexSet::new();
    for (&point, &lhs_i) in &lhs_index {
        for delta in -cfg.inverted_index_shift..=cfg.inverted_index_shift {
            let modified = point.wrapping_add_signed(delta);
            if let Some(&rhs_i) = rhs_index.get(&modified) {
                // Through i64 so a large index difference can't overflow / wrap.
                let shift = i64::try_from(rhs_i).unwrap_or(i64::MAX)
                    - i64::try_from(lhs_i).unwrap_or(i64::MAX);
                shifts.insert(shift);
            }
        }
    }

    let mut lhs_ranges = Vec::new();
    let mut rhs_ranges = Vec::new();
    for shift in shifts {
        if let Some((l, r)) = find_contiguous(lhs, rhs, shift, mode, cfg)
            && l.end > 0.0
            && r.end > 0.0
        {
            lhs_ranges.push(l);
            rhs_ranges.push(r);
        }
    }
    (lhs_ranges, rhs_ranges)
}

/// The time (seconds) of a fingerprint position or a span of positions,
/// through `i64` so a right position (left plus shift) and a gap are the same
/// arithmetic as upstream's `position * SampleDuration`.
#[allow(clippy::cast_precision_loss)] // positions are far below 2^52
fn position_time(position: i64) -> f64 {
    position as f64 * SAMPLE_DURATION
}

/// A region's length once [`select_region`] snaps its start, in seconds
/// (`SnappedDuration`).
fn snapped_duration(start: f64, end: f64) -> f64 {
    end - if start <= START_SNAP_SECONDS {
        0.0
    } else {
        start
    }
}

/// Whether two neighbouring runs `(start, end)` join across the gap between
/// them (`Bridges`).
fn bridges(left: (i64, i64), right: (i64, i64)) -> bool {
    let shorter = position_time((left.1 - left.0).min(right.1 - right.0));
    shorter >= BRIDGE_MINIMUM_RUN_DURATION
        && position_time(right.0 - left.1) <= shorter * BRIDGE_MAXIMUM_GAP_SHARE
}

/// The bound `GetMaximumSegmentDuration` later applies to a match, which a
/// join must stay within (`MaximumRegionDuration`). A credits fingerprint
/// covers the credits window, whose length stands in for the episode's window
/// minus 1 s. Recaps never join.
#[allow(clippy::cast_possible_wrap)] // a fingerprint is far shorter than i64::MAX
fn maximum_region_duration(
    mode: AnalysisMode,
    fingerprint_length: usize,
    cfg: &CompareConfig,
) -> f64 {
    match mode {
        AnalysisMode::Introduction => cfg.max_intro_duration,
        AnalysisMode::Credits => position_time(fingerprint_length as i64) - 1.0,
        AnalysisMode::Recap => f64::MAX,
    }
}

/// Finds the longest contiguous region of similar audio between two
/// fingerprints at the given index `shift`, as `(lhs, rhs)` ranges, when it
/// meets `min_region_duration`.
///
/// A run-length pass over the sample positions of the whole overlap: a run
/// continues while the gap between two similar samples is at most
/// `max_time_skip`. Outside recaps, a longer gap still joins two neighbouring
/// runs when both last at least 8 s, the gap is at most half of the shorter
/// one and the joined run stays within the mode's maximum duration; a joined
/// run can join again, against its own length. The longest run wins, the
/// earlier one on a tie.
///
/// Port of the private `FindContiguous(uint[], uint[], int)` (`680feadb`,
/// `4b0a17f`, `577bcc1`, `3614650`).
fn find_contiguous(
    lhs: &[u32],
    rhs: &[u32],
    shift: i64,
    mode: AnalysisMode,
    cfg: &CompareConfig,
) -> Option<(TimeRange, TimeRange)> {
    // Align: a negative shift advances the left side, a positive one the right.
    let left_offset = usize::try_from((-shift).max(0)).ok()?;
    let right_offset = usize::try_from(shift.max(0)).ok()?;
    // The whole overlap: the side being offset into may be the longer one.
    let upper = lhs
        .len()
        .saturating_sub(left_offset)
        .min(rhs.len().saturating_sub(right_offset));

    // Runs of positions on the left side, `(start, end)` inclusive.
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for i in 0..upper {
        let (lv, rv) = (lhs[i + left_offset], rhs[i + right_offset]);
        if (lv ^ rv).count_ones() > cfg.max_bit_diff {
            continue;
        }
        let position = i64::try_from(i + left_offset).ok()?;
        match runs.last_mut() {
            Some(run) if position_time(position - run.1) <= cfg.max_time_skip => run.1 = position,
            _ => runs.push((position, position)),
        }
    }

    // A join only lengthens runs, so passes repeat until none joins. A join
    // past the mode maximum would get the whole comparison discarded, so it is
    // refused, measured from where `select_region` will start it on each side.
    // A recap needs only where its sting starts, and a join can carry the
    // sting's end past the closing black run its rebuild reads, so a recap
    // never joins.
    let maximum = maximum_region_duration(mode, lhs.len().min(rhs.len()), cfg);
    let mut joined = mode != AnalysisMode::Recap;
    while joined {
        joined = false;
        let mut i = 0;
        while i + 1 < runs.len() {
            let (start, end) = (runs[i].0, runs[i + 1].1);
            if bridges(runs[i], runs[i + 1])
                && snapped_duration(position_time(start), position_time(end)).max(snapped_duration(
                    position_time(start + shift),
                    position_time(end + shift),
                )) <= maximum
            {
                runs[i].1 = end;
                runs.remove(i + 1);
                joined = true;
            }
            i += 1;
        }
    }

    let (start, end) = runs.into_iter().reduce(|best, run| {
        if run.1 - run.0 > best.1 - best.0 {
            run
        } else {
            best
        }
    })?;
    if position_time(end - start) < cfg.min_region_duration {
        return None;
    }
    // Every right position is its left position plus the shift.
    Some((
        TimeRange::new(position_time(start), position_time(end)),
        TimeRange::new(position_time(start + shift), position_time(end + shift)),
    ))
}

/// Compares two episodes' fingerprints and returns the selected shared region for
/// each (`None` when no region is found).
///
/// Port of `CompareEpisodes` + `SelectSharedRegion`: the longest region for
/// intro/credits, the earliest for recap. A region starting within 5 s of 0 is
/// snapped to 0 (the C# start-of-episode adjustment).
#[must_use]
pub fn compare_episodes(
    lhs: &[u32],
    rhs: &[u32],
    mode: AnalysisMode,
    cfg: &CompareConfig,
) -> (Option<TimeRange>, Option<TimeRange>) {
    let (lhs_ranges, rhs_ranges) = search_inverted_index(lhs, rhs, mode, cfg);
    let Some((mut l, mut r)) = select_region(&lhs_ranges, &rhs_ranges, mode) else {
        return (None, None);
    };
    snap_start(&mut l);
    snap_start(&mut r);
    (Some(l), Some(r))
}

/// Picks the winning `(lhs, rhs)` pair (`SelectSharedRegion`), `None` when
/// there is no candidate. The lists are index-aligned pairs from the same
/// shift, so the pair is picked by its left range alone (`680feadb`): the
/// earliest for a recap, the longest otherwise, the first candidate on a tie.
fn select_region(
    lhs: &[TimeRange],
    rhs: &[TimeRange],
    mode: AnalysisMode,
) -> Option<(TimeRange, TimeRange)> {
    (0..lhs.len().min(rhs.len()))
        .reduce(|selected, i| {
            let better = match mode {
                AnalysisMode::Recap => lhs[i].start < lhs[selected].start,
                AnalysisMode::Introduction | AnalysisMode::Credits => {
                    lhs[i].duration() > lhs[selected].duration()
                }
            };
            if better { i } else { selected }
        })
        .map(|i| (lhs[i], rhs[i]))
}

/// Snaps a region starting within 5 s of the episode start to exactly 0.
fn snap_start(range: &mut TimeRange) {
    if range.start <= START_SNAP_SECONDS {
        range.start = 0.0;
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // snapping produces exactly 0.0; exact compare is intended
mod tests {
    use super::*;

    /// A fingerprint whose first `intro_len` points are a fixed pattern (the
    /// shared "intro"), followed by `body_len` points that differ per episode.
    fn synth(intro_len: u32, body_len: u32, seed: u32) -> Vec<u32> {
        let mut fp = Vec::with_capacity((intro_len + body_len) as usize);
        for i in 0..intro_len {
            fp.push(0xA5A5_0000 | i); // identical intro across episodes
        }
        for i in 0..body_len {
            fp.push(seed.wrapping_mul(2_654_435_761).wrapping_add(i));
        }
        fp
    }

    /// `1380a65`/`f011738`: Chromaprint's real hop, 4096 / 3 samples in
    /// integer division.
    #[test]
    fn sample_duration_is_chromaprints_hop() {
        assert_eq!(SAMPLE_DURATION, 1365.0 / 11025.0);
        assert!((SAMPLE_DURATION - 0.123_809_524).abs() < 1e-9);
    }

    #[test]
    fn count_bits_is_popcount() {
        assert_eq!((0b0101u32 ^ 0b0110u32).count_ones(), 2);
        assert_eq!((0xFFFF_FFFFu32 ^ 0xFFFF_FFFFu32).count_ones(), 0);
    }

    #[test]
    fn inverted_index_keeps_last_occurrence() {
        let idx = create_inverted_index(&[7, 7, 9]);
        assert_eq!(idx[&7], 1); // last index of value 7
        assert_eq!(idx[&9], 2);
    }

    /// `TestIndexGeneration`'s fingerprint, in the order a .NET `Dictionary`
    /// enumerates it: each point where it first appears, with its last index.
    #[test]
    fn inverted_index_enumerates_in_first_appearance_order() {
        let idx = create_inverted_index(&[1, 2, 3, 1, 5, 77, 42, 2]);
        let entries: Vec<(u32, usize)> = idx.into_iter().collect();
        assert_eq!(entries, [(1, 3), (2, 7), (3, 2), (5, 4), (77, 5), (42, 6)]);
    }

    /// `TestChromaprintAnalyzer`'s fingerprint: `len` distinct points with a
    /// zero low byte, so a gap's points (`point ^ 0xFF`) match none of them.
    fn ramp(len: u32) -> Vec<u32> {
        (0..len).map(|i| 0x1000 + i * 0x100).collect()
    }

    /// `ramp` with the points of each `[start, end)` in `gaps` changed in
    /// eight bits, after `shift` unrelated points.
    fn ramp_with_gaps(len: u32, gaps: &[u32], shift: u32) -> Vec<u32> {
        let differs = |i: u32| gaps.chunks(2).any(|gap| i >= gap[0] && i < gap[1]);
        (0..shift)
            .map(|i| 0xF000_0000 + i)
            .chain(
                ramp(len).into_iter().zip(0..).map(
                    |(point, i)| {
                        if differs(i) { point ^ 0xFF } else { point }
                    },
                ),
            )
            .collect()
    }

    /// `TestChromaprintAnalyzer`'s comparison settings: exact points, one
    /// alignment, a 1 s minimum.
    fn exact(max_time_skip: f64, max_intro_duration: f64) -> CompareConfig {
        CompareConfig {
            inverted_index_shift: 0,
            max_bit_diff: 0,
            max_time_skip,
            min_region_duration: 1.0,
            max_intro_duration,
        }
    }

    /// The time of a sample, as upstream's `sample * SampleDuration`.
    fn at(sample: i64) -> f64 {
        position_time(sample)
    }

    /// `CompareEpisodes_SelectsTheLongestContiguousRun`: two fingerprints of
    /// 200 samples (25 s) that differ over `[gap_start, gap_end)` (shift 0).
    /// Runs under 8 s never join across a gap longer than `MaximumTimeSkip`.
    #[rstest::rstest]
    #[case::the_later_longer_run_wins(50, 52, 0.2, 52, 199)]
    #[case::the_earlier_longer_run_wins(150, 152, 0.2, 0, 149)]
    #[case::equal_length_runs_the_earlier_wins(60, 140, 0.2, 0, 59)]
    #[case::a_gap_within_maximum_time_skip_does_not_split_the_run(100, 101, 0.3, 0, 199)]
    fn compare_episodes_selects_the_longest_contiguous_run(
        #[case] gap_start: u32,
        #[case] gap_end: u32,
        #[case] max_time_skip: f64,
        #[case] start: i64,
        #[case] end: i64,
    ) {
        let lhs = ramp(200);
        let rhs = ramp_with_gaps(200, &[gap_start, gap_end], 0);
        let (left, right) = compare_episodes(
            &lhs,
            &rhs,
            AnalysisMode::Introduction,
            &exact(max_time_skip, 120.0),
        );
        // A start within 5 s snaps to 0, which the first run's 0 is.
        let expected = TimeRange::new(at(start), at(end));
        assert_eq!(left, Some(expected));
        assert_eq!(right, Some(expected));
    }

    /// `CompareEpisodes_JoinsALongGapOnlyBetweenTwoLongRuns` (`4b0a17f`,
    /// `3614650`): two fingerprints of 600 samples (74 s) that differ over
    /// each `[start, end)` pair of `gaps`, the second after `shift` unrelated
    /// samples. 8 s is about 65 samples, and a gap runs from the last similar
    /// sample before it to the first after it. The comparison with the
    /// episodes swapped, a negative shift, mirrors it.
    #[rstest::rstest]
    #[case::a_5_1_s_gap_after_a_12_3_s_run_joins(&[100, 140], 120.0, 0, 0, 599)]
    #[case::a_7_6_s_gap_over_half_the_run_the_longer_run_wins(&[100, 160], 120.0, 0, 160, 599)]
    #[case::a_1_4_s_gap_after_a_6_1_s_run_is_too_short_to_join(&[50, 60], 120.0, 0, 60, 599)]
    #[case::the_shorter_run_sets_the_limit(&[480, 520], 120.0, 0, 0, 479)]
    #[case::joined_runs_join_again(&[70, 100, 170, 220], 120.0, 0, 0, 599)]
    #[case::the_same_runs_in_reverse_order_join_the_same_way(&[380, 430, 500, 530], 120.0, 0, 0, 599)]
    #[case::a_join_past_maximum_intro_duration_is_refused(&[100, 140], 60.0, 0, 140, 599)]
    #[case::the_cap_measures_from_the_snapped_start(&[0, 30, 130, 170], 72.0, 0, 170, 599)]
    #[case::a_shifted_alignment_compares_the_whole_overlap(&[0, 50, 150, 190], 120.0, 7, 50, 599)]
    fn compare_episodes_joins_a_long_gap_only_between_two_long_runs(
        #[case] gaps: &[u32],
        #[case] max_intro_duration: f64,
        #[case] shift: u32,
        #[case] start: i64,
        #[case] end: i64,
    ) {
        let lhs = ramp(600);
        let rhs = ramp_with_gaps(600, gaps, shift);
        let cfg = exact(0.2, max_intro_duration);
        let (left, right) = compare_episodes(&lhs, &rhs, AnalysisMode::Introduction, &cfg);
        let shift = i64::from(shift);
        // Upstream's segments snap a start within 5 s to 0 too.
        let snapped = |s: i64, e: i64| {
            let mut range = TimeRange::new(at(s), at(e));
            snap_start(&mut range);
            range
        };
        assert_eq!(left, Some(snapped(start, end)));
        assert_eq!(right, Some(snapped(start + shift, end + shift)));

        let (swapped_left, swapped_right) =
            compare_episodes(&rhs, &lhs, AnalysisMode::Introduction, &cfg);
        assert_eq!(swapped_left, right);
        assert_eq!(swapped_right, left);
    }

    /// `CompareEpisodes_ShiftedAlignmentOfEqualLengths_StopsAtTheEndOfTheOverlap`:
    /// the shift costs the offset side its last samples, so the comparison
    /// stops at the end of the shorter overlap rather than read past it.
    #[test]
    fn a_shifted_alignment_of_equal_lengths_stops_at_the_end_of_the_overlap() {
        const SHIFT: u32 = 7;
        let lhs = ramp(600);
        let rhs: Vec<u32> = (0..SHIFT)
            .map(|i| 0xF000_0000 + i)
            .chain(ramp(600 - SHIFT))
            .collect();
        let (left, right) =
            compare_episodes(&lhs, &rhs, AnalysisMode::Introduction, &exact(3.5, 120.0));
        assert_eq!(left.expect("lhs").end, at(600 - 7 - 1));
        assert_eq!(right.expect("rhs").end, at(600 - 1));
    }

    /// `577bcc1`: a recap's runs never join, so its sting keeps its own end.
    #[test]
    fn recap_runs_never_join() {
        let lhs = ramp(600);
        let rhs = ramp_with_gaps(600, &[100, 140], 0);
        let cfg = CompareConfig {
            min_region_duration: 3.0,
            ..exact(0.2, 120.0)
        };
        let (left, _) = compare_episodes(&lhs, &rhs, AnalysisMode::Recap, &cfg);
        // The alignment's longest run, unjoined.
        assert_eq!(left, Some(TimeRange::new(at(140), at(599))));
        let (intro, _) = compare_episodes(&lhs, &rhs, AnalysisMode::Introduction, &cfg);
        assert_eq!(intro, Some(TimeRange::new(0.0, at(599))));
    }

    /// A credits run joins only while it stays within the credits window
    /// less 1 s, which the shorter fingerprint's length stands in for:
    /// 600 samples, 73.3 s. The runs are 0–99 and 140 to the tail's start.
    #[rstest::rstest]
    #[case::the_joined_run_fits_the_window(590, 0, 589)]
    #[case::a_joined_run_past_the_window_is_refused(595, 140, 594)]
    fn credits_runs_join_within_the_window(
        #[case] tail: u32,
        #[case] start: i64,
        #[case] end: i64,
    ) {
        let lhs = ramp(600);
        let rhs = ramp_with_gaps(600, &[100, 140, tail, 600], 0);
        // Credits never read the intro maximum.
        let cfg = exact(0.2, 0.0);
        let (left, _) = compare_episodes(&lhs, &rhs, AnalysisMode::Credits, &cfg);
        assert_eq!(left, Some(TimeRange::new(at(start), at(end))));
    }

    #[test]
    fn detects_a_shared_intro_at_the_same_offset() {
        // Both episodes share a ~200-point (~24.7 s) identical intro at index 0.
        let a = synth(200, 300, 1);
        let b = synth(200, 300, 2);
        let (la, lb) = compare_episodes(
            &a,
            &b,
            AnalysisMode::Introduction,
            &CompareConfig::default(),
        );
        let (la, lb) = (la.expect("lhs intro"), lb.expect("rhs intro"));
        // Starts snap to 0; the region spans roughly the intro length.
        assert_eq!(la.start, 0.0);
        assert_eq!(lb.start, 0.0);
        let expected_end = 200.0 * SAMPLE_DURATION;
        assert!(
            (la.end - expected_end).abs() < 1.0,
            "end ~ {expected_end}, got {}",
            la.end
        );
    }

    #[test]
    fn shared_intro_survives_a_time_shift_between_episodes() {
        // Episode B's intro starts 30 points later than A's — the inverted-index
        // shift search must still align them.
        let a = synth(200, 300, 1);
        let mut b = vec![0u32; 30];
        b.extend(synth(200, 300, 2));
        let (la, lb) = compare_episodes(
            &a,
            &b,
            AnalysisMode::Introduction,
            &CompareConfig::default(),
        );
        let la = la.expect("lhs intro");
        let lb = lb.expect("rhs intro");
        assert_eq!(la.start, 0.0); // A's intro at 0
        // B's intro starts 30 points in (~3.7 s) — within the snap threshold? 30 *
        // 0.1238 ≈ 3.7 s ≤ 5 → snapped to 0.
        assert_eq!(lb.start, 0.0);
        assert!(la.duration() > 15.0);
    }

    #[test]
    fn no_shared_region_when_episodes_differ() {
        let a = synth(0, 500, 1);
        let b = synth(0, 500, 2);
        let (la, _) = compare_episodes(
            &a,
            &b,
            AnalysisMode::Introduction,
            &CompareConfig::default(),
        );
        assert!(la.is_none());
    }

    /// Eight 40-point blocks of distinct pseudo-random points, laid out in
    /// order in `lhs` and reversed in `rhs`, so block `k` aligns at shift
    /// `(7 − 2k) · 40`: one candidate shift per block.
    fn reversed_blocks() -> (Vec<u32>, Vec<u32>) {
        let block = |k: u32| -> Vec<u32> {
            (0..40u32)
                .map(|i| (k * 40 + i + 1).wrapping_mul(0x9E37_79B9).rotate_left(13))
                .collect()
        };
        let lhs = (0..8).flat_map(block).collect();
        let rhs = (0..8).rev().flat_map(block).collect();
        (lhs, rhs)
    }

    /// The candidates come back in upstream's order, whatever the hash seeds:
    /// .NET's `Dictionary` and `HashSet` enumerate in insertion order, so the
    /// shifts follow the left points' first appearance (here block 0 first),
    /// not their value.
    #[test]
    fn candidate_regions_come_in_the_left_points_order() {
        let (lhs, rhs) = reversed_blocks();
        let cfg = CompareConfig {
            min_region_duration: 3.0,
            ..CompareConfig::default()
        };
        for _ in 0..20 {
            let (ranges, _) = search_inverted_index(&lhs, &rhs, AnalysisMode::Introduction, &cfg);
            let starts: Vec<f64> = ranges.iter().map(|r| r.start).collect();
            let expected: Vec<f64> = (0..8).map(|k| at(k * 40)).collect();
            assert_eq!(starts, expected);
        }
    }

    /// `SelectSharedRegion_Introduction_PicksLongestRegion`.
    #[test]
    fn introduction_picks_the_longest_region() {
        let (lhs, rhs) = two_shared_regions();
        let (l, _) = select_region(&lhs, &rhs, AnalysisMode::Introduction).expect("a region");
        assert_eq!(l, TimeRange::new(40.0, 65.0));
    }

    /// `SelectSharedRegion_Recap_PicksEarliestRegion`.
    #[test]
    fn recap_picks_the_earliest_region() {
        let (lhs, rhs) = two_shared_regions();
        let picked = select_region(&lhs, &rhs, AnalysisMode::Recap);
        assert_eq!(
            picked,
            Some((TimeRange::new(10.0, 16.0), TimeRange::new(11.0, 17.0)))
        );
    }

    /// `SelectSharedRegion_Recap_ReturnsInvalidSegments_WhenRangesAreEmpty`,
    /// for every mode.
    #[rstest::rstest]
    fn no_candidate_selects_no_region(
        #[values(AnalysisMode::Recap, AnalysisMode::Introduction, AnalysisMode::Credits)]
        mode: AnalysisMode,
    ) {
        assert_eq!(select_region(&[], &[], mode), None);
    }

    /// Upstream's `TwoSharedRegions` fixture.
    fn two_shared_regions() -> (Vec<TimeRange>, Vec<TimeRange>) {
        (
            vec![TimeRange::new(10.0, 16.0), TimeRange::new(40.0, 65.0)],
            vec![TimeRange::new(11.0, 17.0), TimeRange::new(41.0, 66.0)],
        )
    }

    /// Equal candidates resolve to the first, as `GetEarliestTimeRange`'s
    /// strict `<` and `GetLongestTimeRange`'s sort keep it.
    #[rstest::rstest]
    #[case::recap_earliest(AnalysisMode::Recap, (10.0, 16.0), (11.0, 17.0))]
    #[case::introduction_longest(AnalysisMode::Introduction, (20.0, 40.0), (21.0, 41.0))]
    #[case::credits_longest(AnalysisMode::Credits, (20.0, 40.0), (21.0, 41.0))]
    fn a_tie_goes_to_the_first_candidate(
        #[case] mode: AnalysisMode,
        #[case] lhs: (f64, f64),
        #[case] rhs: (f64, f64),
    ) {
        let lhs_ranges = [
            TimeRange::new(20.0, 40.0),
            TimeRange::new(10.0, 16.0),
            TimeRange::new(50.0, 70.0),
            TimeRange::new(10.0, 20.0),
        ];
        let rhs_ranges = [
            TimeRange::new(21.0, 41.0),
            TimeRange::new(11.0, 17.0),
            TimeRange::new(51.0, 71.0),
            TimeRange::new(11.0, 21.0),
        ];
        let picked = select_region(&lhs_ranges, &rhs_ranges, mode);
        assert_eq!(
            picked,
            Some((TimeRange::new(lhs.0, lhs.1), TimeRange::new(rhs.0, rhs.1)))
        );
    }

    /// The pair is picked by its left range alone (`680feadb`): the right
    /// range of the same shift comes with it.
    #[test]
    fn the_pair_is_picked_by_its_left_range() {
        let lhs = [TimeRange::new(20.0, 40.0), TimeRange::new(50.0, 69.0)];
        let rhs = [TimeRange::new(21.0, 40.0), TimeRange::new(51.0, 71.0)];
        let picked = select_region(&lhs, &rhs, AnalysisMode::Introduction);
        assert_eq!(
            picked,
            Some((TimeRange::new(20.0, 40.0), TimeRange::new(21.0, 40.0)))
        );
    }

    #[test]
    fn too_short_a_shared_region_is_rejected() {
        // Only ~50 points (~6 s) shared — below the 15 s minimum.
        let a = synth(50, 500, 1);
        let b = synth(50, 500, 2);
        let (la, _) = compare_episodes(
            &a,
            &b,
            AnalysisMode::Introduction,
            &CompareConfig::default(),
        );
        assert!(la.is_none());
    }
}
