//! The analysis engine — port of the plugin's `BaseItemAnalyzerTask`,
//! `QueueManager.VerifyQueueAsync`, `ChromaprintAnalyzer.AnalyzeMediaFiles`
//! and `TimeAdjustmentHelper` (intro-skipper `db09359`, with the 12.0 hash
//! model and the failure handling of PR 948).
//!
//! Per queued season: each item's per-mode state is read back from its stored
//! segments and the season state (so an analysed episode is not analysed
//! again until the settings that shaped it change, and only that change
//! decides); a settled season can be reset and analysed afresh; then every
//! scanned mode runs its analyzer chain (credits their credits pass,
//! [`super::credits_pass`]), records the episodes it analysed
//! under the configuration hash (not those whose analysis failed: the next
//! pass analyses them again), and the season's segments are published. A
//! scan that times out where upstream lets it escape the analyzer ends the
//! season's pass, retried on the next one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Utc};
use ferrofin_chromaprint::{
    AnalysisMode as PrintMode, CompareConfig, SAMPLE_DURATION, TimeRange, compare_episodes,
    search_inverted_index,
};
use ferrofin_model::entities_media::ChapterInfo;
use ferrofin_model::intro_skipper::{AnalysisMode as Mode, AnalyzerAction};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::{self as intro_store, SeasonState, StoredSegment};
use ferrofin_traits::tasks::TaskProgress;
use ferrofin_util::change_watch::Watch;
use futures_util::StreamExt as _;
use uuid::Uuid;

use super::queue::{Category, Queue, QueuedEpisode};
use super::{
    DetectSegmentsTask, IntroSkipperConfig, chapter_analyzer, config_hash, credits_combiner,
};
use crate::ffmpeg::ProcessError;
use crate::fingerprint::Fingerprinter;

/// One millisecond, the helpers' float tolerance (`TimeAdjustmentHelper.Epsilon`).
const EPSILON: f64 = 1e-3;
/// A recap card's minimum match length (`ChromaprintAnalyzer.RecapCardMinimumDuration`).
const RECAP_CARD_MINIMUM: f64 = 3.0;
/// How close an anime preview must already be to be left alone
/// (`AnimePreviewStartTolerance`).
const ANIME_PREVIEW_TOLERANCE: f64 = 0.5;
/// A settled-season reanalysis needs at least this many episodes
/// (`SeasonReanalysisPlanner.MinimumEpisodes`).
const SETTLED_MINIMUM_EPISODES: usize = 3;
/// `PluginConfiguration.MaximumSettledSeasonDelayHours`.
const MAXIMUM_SETTLED_DELAY_HOURS: i32 = 87_600;

/// Where an item stands for one mode (`EpisodeState`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum EpisodeState {
    /// Needs analysis.
    #[default]
    NotAnalyzed,
    /// Has a stored result under the current settings.
    Analyzed,
    /// Was analysed under the current settings without a result.
    NoSegments,
    /// Has a user-provided segment (never re-analysed).
    UserProvided,
    /// The analysis failed (a scan that failed or timed out): not recorded,
    /// so the next pass analyses it again (PR 948).
    AnalysisFailed,
}

/// A queue entry from `verify_queue`, with its per-mode states
/// (`QueuedEpisode.IsAnalyzed`).
#[derive(Debug, Clone)]
pub(super) struct Item {
    /// The queue entry.
    pub entry: QueuedEpisode,
    states: [EpisodeState; 5],
    /// The hash the current mode is analysed under (`AnalysisConfigHash`).
    config_hash: String,
}

impl Item {
    fn new(entry: QueuedEpisode) -> Self {
        Self {
            entry,
            states: [EpisodeState::NotAnalyzed; 5],
            config_hash: String::new(),
        }
    }

    pub(super) fn get(&self, mode: Mode) -> EpisodeState {
        slot(mode).map_or(EpisodeState::NotAnalyzed, |i| self.states[i])
    }

    pub(super) fn set(&mut self, mode: Mode, state: EpisodeState) {
        if let Some(i) = slot(mode) {
            self.states[i] = state;
        }
    }

    /// An analyzer could not analyse the item for `mode`
    /// (`EpisodeState.AnalysisFailed`): a later analyzer of the chain may
    /// still, else it is left out of the mode's analysed list.
    pub(super) fn failed(&mut self, mode: Mode, err: &ProcessError) {
        tracing::debug!(%err, item = self.entry.name, ?mode, "intro skipper: analysis failed; retried next pass");
        self.set(mode, EpisodeState::AnalysisFailed);
    }

    /// The hash the current mode is analysed under.
    pub(super) fn config_hash(&self) -> &str {
        &self.config_hash
    }

    /// `NeedsAnalysis`: neither analysed nor user-provided.
    pub(super) fn needs_analysis(&self, mode: Mode) -> bool {
        !matches!(
            self.get(mode),
            EpisodeState::Analyzed | EpisodeState::UserProvided
        )
    }

    /// `GetFingerprintRange`: the intro window for intros and recaps, the
    /// credits window for credits.
    fn fingerprint_range(&self, mode: Mode) -> Option<(f64, f64)> {
        let e = &self.entry;
        match mode {
            Mode::Introduction | Mode::Recap => Some((0.0, e.intro_fingerprint_end)),
            Mode::Credits => Some((
                e.credits_fingerprint_start,
                if e.credits_fingerprint_end > 0.0 {
                    e.credits_fingerprint_end
                } else {
                    e.duration
                },
            )),
            _ => None,
        }
    }
}

/// The mode's slot in an item's state array.
fn slot(mode: Mode) -> Option<usize> {
    usize::try_from(mode.value()).ok().filter(|i| *i < 5)
}

/// The modes the configuration scans, in upstream's order.
pub(super) fn modes(c: &IntroSkipperConfig) -> Vec<Mode> {
    [
        (c.scan_introduction, Mode::Introduction),
        (c.scan_credits, Mode::Credits),
        (c.scan_recap, Mode::Recap),
        (c.scan_preview, Mode::Preview),
        (c.scan_commercial, Mode::Commercial),
    ]
    .into_iter()
    .filter_map(|(on, mode)| on.then_some(mode))
    .collect()
}

/// An analyzer of the chain (`IMediaFileAnalyzer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Analyzer {
    Chapter,
    Chromaprint,
}

/// `AnalyzeItemsAsync`'s first-wins chain for `mode`, every mode but
/// credits (the credits pass, `a3428a9` PR 958): the chapter analyzer first,
/// then the mode's own, with the season's action (or `PreferChromaprint`)
/// promoting one to the front.
fn analyzer_chain(
    mode: Mode,
    category: Category,
    ffmpeg_valid: bool,
    action: AnalyzerAction,
    prefer_chromaprint: bool,
) -> Vec<Analyzer> {
    let mut chain = vec![Analyzer::Chapter];
    if matches!(mode, Mode::Introduction | Mode::Recap)
        && category != Category::Movie
        && ffmpeg_valid
    {
        chain.push(Analyzer::Chromaprint);
    }
    let promote = match action {
        AnalyzerAction::Chapter => Some(Analyzer::Chapter),
        AnalyzerAction::Chromaprint => Some(Analyzer::Chromaprint),
        _ if prefer_chromaprint && ffmpeg_valid => Some(Analyzer::Chromaprint),
        _ => None,
    };
    if let Some(first) = promote
        && let Some(index) = chain.iter().position(|a| *a == first)
        && index > 0
    {
        let analyzer = chain.remove(index);
        chain.insert(0, analyzer);
    }
    chain
}

/// `AnalysisEligibility.IsSeasonZeroOptedOut`: specials, while
/// `AnalyzeSeasonZero` is off. A movie also has season number 0 and stays
/// eligible.
fn season_zero_opted_out(entry: &QueuedEpisode, c: &IntroSkipperConfig) -> bool {
    entry.category != Category::Movie && entry.season_number == 0 && !c.analyze_season_zero
}

/// `SeasonReanalysisPlanner.IsSettledForReanalysis`.
fn is_settled(items: &[Item], c: &IntroSkipperConfig, now: DateTime<Utc>) -> bool {
    let Some(first) = items.first() else {
        return false;
    };
    if !c.reanalyze_settled_seasons
        || items.len() < SETTLED_MINIMUM_EPISODES
        || first.entry.category == Category::Movie
        || season_zero_opted_out(&first.entry, c)
    {
        return false;
    }
    // An unknown date is C#'s `default(DateTime)`: long settled.
    let newest = items.iter().filter_map(|i| i.entry.date_added).max();
    let delay = chrono::Duration::hours(i64::from(
        c.settled_season_delay_hours
            .clamp(0, MAXIMUM_SETTLED_DELAY_HOURS),
    ));
    newest.is_none_or(|newest| now - newest >= delay)
}

/// `GetSettleReanalysisModesAsync`: the modes whose action allows it and
/// whose last settled run did not cover exactly these episodes.
fn settle_modes(
    states: &HashMap<Mode, SeasonState>,
    episode_ids: &[Uuid],
    modes: &[Mode],
    ffmpeg_valid: bool,
) -> Vec<Mode> {
    modes
        .iter()
        .copied()
        .filter(|mode| {
            let state = states.get(mode);
            let action = state.map_or(AnalyzerAction::Default, |s| s.action);
            action != AnalyzerAction::None
                && can_settle_run(*mode, action, ffmpeg_valid)
                && state.is_none_or(|s| {
                    s.settled_episode_ids.len() != episode_ids.len()
                        || episode_ids
                            .iter()
                            .any(|id| !s.settled_episode_ids.contains(id))
                })
        })
        .collect()
}

/// `CanSettleReanalysisRun`: an intro can only be settled through Chromaprint
/// or chapters; the other modes always can.
fn can_settle_run(mode: Mode, action: AnalyzerAction, ffmpeg_valid: bool) -> bool {
    mode != Mode::Introduction || ffmpeg_valid || action == AnalyzerAction::Chapter
}

/// `HasUncachedAnalysisWork`: some item still needs the mode analysed.
fn has_uncached_work(items: &[Item], mode: Mode) -> bool {
    items
        .iter()
        .any(|i| i.get(mode) == EpisodeState::NotAnalyzed)
}

/// Why a mode's items stay queued instead of being restored from the stored
/// state (`AnalysisReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    /// The stored hash matches the current configuration.
    None,
    /// The stored hash differs from the current one.
    ConfigHashChanged,
    /// No hash is stored for the season and mode.
    NoStoredState,
    /// The hash matches, but the items are not in the mode's analysed list.
    /// Only the log reports it, for a matching mode with work left.
    NotRecorded,
}

/// One mode's stored season hash against the current one (`ModeCacheState`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModeCheck {
    reason: Reason,
    action: AnalyzerAction,
    stored: String,
    expected: String,
}

impl ModeCheck {
    fn matches(&self) -> bool {
        self.reason == Reason::None
    }
}

/// `VerifyQueueAsync`'s comparison for one mode (PR 947/948). A state row
/// the analyzer-action editor created carries an empty hash: never analysed,
/// not analysed under other settings. Chromaprint availability invalidates
/// upward only: gaining it reopens what settled without it, losing it does
/// not discard what it produced.
fn check_mode(
    c: &IntroSkipperConfig,
    mode: Mode,
    state: Option<&SeasonState>,
    ffmpeg_valid: bool,
) -> ModeCheck {
    let action = state.map_or(AnalyzerAction::Default, |s| s.action);
    let stored = state
        .map(|s| s.config_hash.as_str())
        .filter(|hash| !hash.is_empty());
    let mut expected = config_hash::analysis(c, mode, action, ffmpeg_valid);
    let mut matches = stored == Some(expected.as_str());
    if !matches
        && !ffmpeg_valid
        && let Some(stored) = stored
    {
        let with_chromaprint = config_hash::analysis(c, mode, action, true);
        if stored == with_chromaprint {
            matches = true;
            expected = with_chromaprint;
        }
    }
    let reason = match (stored, matches) {
        (None, _) => Reason::NoStoredState,
        (Some(_), false) => Reason::ConfigHashChanged,
        (Some(_), true) => Reason::None,
    };
    ModeCheck {
        reason,
        action,
        stored: stored.unwrap_or_default().to_owned(),
        expected,
    }
}

/// `LogAnalysisReasons` (PR 925): why each mode of a verified season still
/// has episodes to analyse. Only a hash change means something moved under
/// the user, so only it is logged at info, with both hashes; a first scan or
/// new episodes stay at debug. Opted-out specials and a mode whose action is
/// None are left out: their analysis is skipped, so the reason never comes
/// true.
fn log_reasons(
    items: &[Item],
    modes: &[Mode],
    checks: &HashMap<Mode, ModeCheck>,
    ffmpeg_valid: bool,
    c: &IntroSkipperConfig,
) {
    let Some(first) = items.first().map(|i| &i.entry) else {
        return;
    };
    if season_zero_opted_out(first, c) {
        return;
    }
    let (series_name, season_number, total) =
        (first.series_name.as_str(), first.season_number, items.len());
    let season_id = first.season_id;
    for &mode in modes {
        let Some(check) = checks.get(&mode) else {
            continue;
        };
        if check.action == AnalyzerAction::None {
            continue;
        }
        // What the analyzer chain will process: every item it admits.
        let pending = items.iter().filter(|i| i.needs_analysis(mode)).count();
        if pending == 0
            || !items
                .iter()
                .any(|i| i.get(mode) == EpisodeState::NotAnalyzed)
        {
            continue;
        }
        match check.reason {
            Reason::ConfigHashChanged => tracing::info!(
                ?mode,
                pending,
                total,
                series_name,
                season_number,
                %season_id,
                stored_hash = check.stored,
                expected_hash = check.expected,
                chromaprint_available =
                    if matches!(mode, Mode::Introduction | Mode::Credits | Mode::Recap) {
                        if ffmpeg_valid { "true" } else { "false" }
                    } else {
                        "n/a"
                    },
                "intro skipper: queuing a season for analysis: its analysis configuration hash changed"
            ),
            reason => tracing::debug!(
                ?mode,
                pending,
                total,
                series_name,
                season_number,
                %season_id,
                reason = ?if reason == Reason::None { Reason::NotRecorded } else { reason },
                "intro skipper: queuing a season for analysis"
            ),
        }
    }
}

/// `VerifyQueueAsync`'s per-item states: a user-provided segment of a mode
/// always counts; an automatic one only under the current hash; an analysis
/// without a result (the item is in the mode's analysed list) only under the
/// current hash too.
fn derive_states(
    item: &mut Item,
    segments: &[StoredSegment],
    modes: &[Mode],
    states: &HashMap<Mode, SeasonState>,
    checks: &HashMap<Mode, ModeCheck>,
) {
    for &mode in modes {
        let matches = checks.get(&mode).is_some_and(ModeCheck::matches);
        let of_mode: Vec<&StoredSegment> = segments.iter().filter(|s| s.mode == mode).collect();
        if !of_mode.is_empty() {
            if of_mode.iter().any(|s| s.is_user_provided) {
                item.set(mode, EpisodeState::UserProvided);
            } else if matches {
                item.set(mode, EpisodeState::Analyzed);
            }
        } else if matches
            && states
                .get(&mode)
                .is_some_and(|s| s.episode_ids.contains(&item.entry.episode_id))
        {
            item.set(mode, EpisodeState::NoSegments);
        }
    }
}

/// `ExpandSettledResetModesForDerivedSegments`: an anime preview derived from
/// the credits is reset with them. `12.0` dropped it (`c0ce71d`, PR 1096),
/// as its derive clears a derived preview the new credits no longer give,
/// which needs the `CreditsDerived` provenance not ported yet; until then the
/// reset clears it, and [`DetectSegmentsTask::refresh_derived_previews`]
/// derives it again.
fn expand_settled(mut modes: Vec<Mode>, anime_preview_from_credits_end: bool) -> Vec<Mode> {
    if anime_preview_from_credits_end
        && modes.contains(&Mode::Credits)
        && !modes.contains(&Mode::Preview)
    {
        modes.push(Mode::Preview);
    }
    modes
}

/// `ComputeAnimePreviewFromCredits`: from the end of valid credits to the end
/// of the episode, unless such a preview is already there.
fn anime_preview(duration: f64, timestamps: &HashMap<Mode, StoredSegment>) -> Option<(f64, f64)> {
    let credits = timestamps.get(&Mode::Credits).filter(|c| c.end > 0.0)?;
    if credits.end >= duration {
        return None;
    }
    if timestamps.get(&Mode::Preview).is_some_and(|p| {
        p.end > 0.0
            && (p.start - credits.end).abs() <= ANIME_PREVIEW_TOLERANCE
            && (p.end - duration).abs() <= ANIME_PREVIEW_TOLERANCE
    }) {
        return None;
    }
    Some((credits.end, duration))
}

/// `GetMaximumSegmentDuration` (C# `int` truncation kept).
#[allow(clippy::cast_possible_truncation)]
fn maximum_duration(entry: &QueuedEpisode, mode: Mode, c: &IntroSkipperConfig) -> f64 {
    match mode {
        Mode::Introduction => f64::from(c.maximum_intro_duration),
        Mode::Recap => f64::from(c.maximum_recap_detection_duration),
        // No perfect matches, to avoid false positives from duplicates.
        Mode::Credits => f64::from((entry.duration - entry.credits_fingerprint_start - 1.0) as i32),
        _ => f64::from(entry.duration as i32),
    }
}

/// The comparison settings (`GetMinimumRegionDuration`: a recap card's 3 s,
/// otherwise `MinimumIntroDuration` — for credits too, as upstream). `None`
/// when nothing can match: upstream rejects a point whose differing bits
/// exceed `MaximumFingerprintPointDifferences`, so a negative one rejects all.
fn compare_config(c: &IntroSkipperConfig, mode: Mode) -> Option<CompareConfig> {
    Some(CompareConfig {
        inverted_index_shift: c.inverted_index_shift,
        max_bit_diff: u32::try_from(c.maximum_fingerprint_point_differences).ok()?,
        max_time_skip: c.maximum_time_skip,
        min_region_duration: if mode == Mode::Recap {
            RECAP_CARD_MINIMUM
        } else {
            f64::from(c.minimum_intro_duration)
        },
    })
}

/// `FindCandidatesAsync`'s neighbours (`76e0241`, PR 1179): every open
/// episode is compared with all the episodes numbered next to it, cached or
/// not. Settled siblings without a cached print are otherwise left out, so
/// two open episodes far apart (one without a credits chapter, a finale whose
/// credits chapter story follows) would meet only each other. No cap: which
/// prints succeed is known only later, and unnumbered episodes all count as
/// 0. They join `queue` in season order, without duplicates.
fn add_neighbours(items: &[Item], queue: &mut Vec<usize>, mode: Mode) {
    let open: Vec<i64> = queue
        .iter()
        .filter(|&&i| items[i].needs_analysis(mode))
        .map(|&i| items[i].entry.episode_number)
        .collect();
    let compared: HashSet<usize> = queue.iter().copied().collect();
    queue.extend((0..items.len()).filter(|i| {
        !compared.contains(i)
            && open
                .iter()
                .any(|number| (items[*i].entry.episode_number - number).abs() <= 1)
    }));
}

/// `ChromaprintAnalyzer.StartSnapSeconds`: a shared region starting this
/// close to its fingerprint's start starts at it.
const START_SNAP_SECONDS: f64 = 5.0;

/// `CompareEpisodes` for credits: the shared regions of every alignment
/// ([`search_inverted_index`]) and the pair [`credits_shared_region`] makes
/// of them, within `MaximumRegionDuration` (the shorter print's length less
/// 1 s, the bound the comparison later applies).
#[allow(clippy::cast_precision_loss)] // a print is far shorter than 2^52 points
fn compare_credits(
    lhs: &[u32],
    rhs: &[u32],
    cmp: &CompareConfig,
    boundaries: (&[f64], &[f64]),
) -> (Option<TimeRange>, Option<TimeRange>) {
    let (lhs_ranges, rhs_ranges) = search_inverted_index(lhs, rhs, cmp);
    let maximum = lhs.len().min(rhs.len()) as f64 * SAMPLE_DURATION - 1.0;
    credits_shared_region(&lhs_ranges, &rhs_ranges, maximum, boundaries)
        .map_or((None, None), |(l, r)| (Some(l), Some(r)))
}

/// `SelectSharedRegion` for credits (`4985fa6` PR 1150, `54d4aa1` PR 1154):
/// the longest pair, picked by its left range, the first on a tie; `None`
/// when there is none. An end-title sequence whose styled part runs a few
/// seconds longer in one episode matches on one alignment and the roll after
/// it on another, so a region of another alignment joins it when it lies past
/// the same edge of the longest region in both episodes, before its start or
/// after its end, and lies within the combiner's merge gap of the region
/// joined so far: the combiner would merge the two were both its candidates.
/// The side is read against the longest region and the reach against the
/// joined one, so the order of the alignments does not matter; longer regions
/// are tried first, which decides only between two joins that fit `maximum`
/// apart but not together. A join that would pass `maximum` (measured from
/// the snapped start), or change the hard boundary the combiner caps the
/// region's start at on either side, is refused. A start within 5 s of the
/// fingerprint's start then snaps to it.
///
/// The ranges are index-aligned pairs from the same shift, on each print's
/// clock, as are the `boundaries`.
fn credits_shared_region(
    lhs: &[TimeRange],
    rhs: &[TimeRange],
    maximum: f64,
    (lhs_bounds, rhs_bounds): (&[f64], &[f64]),
) -> Option<(TimeRange, TimeRange)> {
    let count = lhs.len().min(rhs.len());
    let selected = (0..count).reduce(|selected, i| {
        if lhs[i].duration() > lhs[selected].duration() {
            i
        } else {
            selected
        }
    })?;
    let (seed_lhs, seed_rhs) = (lhs[selected], rhs[selected]);
    let (mut joined_lhs, mut joined_rhs) = (seed_lhs, seed_rhs);
    let mut others: Vec<usize> = (0..count).filter(|&i| i != selected).collect();
    others.sort_by(|&a, &b| {
        lhs[b]
            .duration()
            .total_cmp(&lhs[a].duration())
            .then(lhs[a].start.total_cmp(&lhs[b].start))
    });
    let snapped = |range: TimeRange| {
        range.end
            - if range.start <= START_SNAP_SECONDS {
                0.0
            } else {
                range.start
            }
    };
    // A region joins once, so the passes end.
    let mut joined = true;
    while joined {
        joined = false;
        for i in others.clone() {
            let (other_lhs, other_rhs) = (lhs[i], rhs[i]);
            let before = other_lhs.start < seed_lhs.start
                && other_rhs.start < seed_rhs.start
                && credits_combiner::within_merge_gap(other_lhs.end, joined_lhs.start)
                && credits_combiner::within_merge_gap(other_rhs.end, joined_rhs.start);
            let after = other_lhs.end > seed_lhs.end
                && other_rhs.end > seed_rhs.end
                && credits_combiner::within_merge_gap(joined_lhs.end, other_lhs.start)
                && credits_combiner::within_merge_gap(joined_rhs.end, other_rhs.start);
            if !before && !after {
                continue;
            }
            let union =
                |a: TimeRange, b: TimeRange| TimeRange::new(a.start.min(b.start), a.end.max(b.end));
            let (l, r) = (union(joined_lhs, other_lhs), union(joined_rhs, other_rhs));
            if snapped(l).max(snapped(r)) <= maximum
                && credits_combiner::same_cap(lhs_bounds, l.start, joined_lhs.start)
                && credits_combiner::same_cap(rhs_bounds, r.start, joined_rhs.start)
            {
                (joined_lhs, joined_rhs) = (l, r);
                others.retain(|&o| o != i);
                joined = true;
            }
        }
    }
    for range in [&mut joined_lhs, &mut joined_rhs] {
        if range.start <= START_SNAP_SECONDS {
            range.start = 0.0;
        }
    }
    Some((joined_lhs, joined_rhs))
}

/// `TimeAdjustmentHelper`'s nearest-candidate pick.
fn nearest(candidates: impl Iterator<Item = f64>, reference: f64) -> f64 {
    let mut best = (f64::MAX, reference);
    for value in candidates {
        let distance = (value - reference).abs();
        if distance < best.0 {
            best = (distance, value);
        }
    }
    best.1
}

/// `GetSearchRange`.
fn search_range(time: f64, duration: f64, before: f64, after: f64) -> (f64, f64) {
    ((time - before).max(0.0), (time + after).min(duration))
}

/// `GetChapterBoundary`: the chapter start nearest `reference` inside the
/// range, else `reference`.
fn chapter_boundary(chapters: &[f64], reference: f64, (start, end): (f64, f64)) -> f64 {
    nearest(
        chapters
            .iter()
            .copied()
            .filter(|t| t + EPSILON >= start && t - EPSILON <= end),
        reference,
    )
}

/// `TimeAdjustmentHelper.AdjustIntroTimesAsync`'s pure part: snap a start
/// near the episode start to 0 (no start offset then), else move it to the
/// nearest chapter and apply `IntroStartOffset`; snap an end near the episode
/// end to it, else move it to the nearest chapter and apply `IntroEndOffset`.
/// An end not snapped comes with the window silence and keyframe snapping
/// then search (see [`DetectSegmentsTask::adjust_intro_times`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Adjusted {
    start: f64,
    end: f64,
    window: Option<(f64, f64)>,
}

fn adjust_times(
    c: &IntroSkipperConfig,
    duration: f64,
    chapters: &[f64],
    (start, end): (f64, f64),
) -> Adjusted {
    if c.end_snap_threshold < 0.0 || c.adjust_window_inward < 0.0 || c.adjust_window_outward < 0.0 {
        // Once per run of the server, not per segment (upstream logs each).
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            tracing::error!(
                "intro skipper: EndSnapThreshold, AdjustWindowInward or AdjustWindowOutward is negative; times are left unadjusted"
            );
        }
        return Adjusted {
            start,
            end,
            window: None,
        };
    }
    let adjusted_start = if start < 0.0 || start <= c.end_snap_threshold + EPSILON {
        0.0
    } else {
        let moved = if chapters.is_empty() {
            start
        } else {
            let range = search_range(
                start,
                duration,
                c.adjust_window_outward,
                c.adjust_window_inward,
            );
            chapter_boundary(chapters, start, range)
        };
        (moved + f64::from(c.intro_start_offset)).clamp(0.0, duration.max(0.0))
    };
    if end >= duration - c.end_snap_threshold - EPSILON {
        return Adjusted {
            start: adjusted_start,
            end: duration,
            window: None,
        };
    }
    let moved = if chapters.is_empty() {
        end
    } else {
        let range = search_range(
            end,
            duration,
            c.adjust_window_inward,
            c.adjust_window_outward,
        );
        chapter_boundary(chapters, end, range)
    };
    let adjusted_end = (moved - f64::from(c.intro_end_offset)).clamp(0.0, duration.max(0.0));
    Adjusted {
        start: adjusted_start,
        end: adjusted_end,
        window: Some(search_range(
            adjusted_end,
            duration,
            c.adjust_window_inward,
            c.adjust_window_outward,
        )),
    }
}

/// The adjusted times, unless the start is not before the end: the original.
fn settle_times(original: (f64, f64), start: f64, end: f64) -> (f64, f64) {
    if start >= end { original } else { (start, end) }
}

/// `AdjustIntroEndBasedOnSilenceAsync`'s pick: the start of the first
/// silence long enough that overlaps the window and starts inside it.
fn silence_end(silences: &[(f64, f64)], window: (f64, f64), minimum: f64, end: f64) -> f64 {
    silences
        .iter()
        .find(|(start, stop)| {
            window.0 < *stop && *start < window.1 && stop - start >= minimum && *start >= window.0
        })
        .map_or(end, |(start, _)| *start)
}

/// Whether a season's pass ended on a scan that timed out (upstream's
/// `TimeoutException` caught by `AnalyzeItemsAsync`).
fn timed_out(err: &ServiceError) -> bool {
    matches!(
        err,
        ServiceError::BackendSource(source)
            if matches!(source.downcast_ref::<ProcessError>(), Some(ProcessError::TimedOut(_)))
    )
}

/// The Chromaprint mode a plugin mode fingerprints as.
fn print_mode(mode: Mode) -> Option<PrintMode> {
    match mode {
        Mode::Introduction => Some(PrintMode::Introduction),
        Mode::Credits => Some(PrintMode::Credits),
        Mode::Recap => Some(PrintMode::Recap),
        _ => None,
    }
}

impl DetectSegmentsTask {
    /// `AnalyzeItemsAsync(progress, seasonsToAnalyze)`: the non-excluded items
    /// of each season in the queue (`seasons`), `MaxParallelism` seasons at a
    /// time; how many items were newly analysed.
    ///
    /// The queue is taken whole and filtered in place, so the pass holds one
    /// copy of it, which shrinks as each season's task ends.
    pub(super) async fn analyze_queue(
        &self,
        mut seasons: Queue,
        config: &IntroSkipperConfig,
        progress: &TaskProgress,
    ) -> usize {
        let modes = modes(config);
        seasons.retain_mut(|(_, entries)| {
            entries.retain(|e| !e.is_excluded);
            !entries.is_empty()
        });
        let total = seasons.iter().map(|(_, e)| e.len()).sum::<usize>() * modes.len();
        if total == 0 {
            tracing::info!(
                "intro skipper: no libraries selected for analysis (library options › media segment providers)"
            );
            return 0;
        }
        let count = seasons.len();
        tracing::info!(seasons = count, "intro skipper: analysis started");
        let processed = AtomicUsize::new(0);
        let parallelism = usize::try_from(config.max_parallelism.max(1)).unwrap_or(1);
        futures_util::stream::iter(seasons.into_iter().enumerate())
            .map(|(index, (season, entries))| {
                // Logged before the season's fingerprinting (the slow part),
                // so a stall shows as the last such line.
                tracing::info!(
                    season = index + 1,
                    of = count,
                    episodes = entries.len(),
                    "intro skipper: analyzing season"
                );
                self.analyze_season_queue(
                    season,
                    entries,
                    config,
                    &modes,
                    (progress, &processed, total),
                )
            })
            .buffer_unordered(parallelism)
            .fold(0, |sum, n| async move { sum + n })
            .await
    }

    /// One season of `AnalyzeItemsAsync`. The season's whole share of the
    /// progress is reported however it ends.
    async fn analyze_season_queue(
        &self,
        season_id: Uuid,
        entries: Vec<QueuedEpisode>,
        config: &IntroSkipperConfig,
        modes: &[Mode],
        (progress, processed, total): (&TaskProgress, &AtomicUsize, usize),
    ) -> usize {
        let share = entries.len() * modes.len();
        // Before the season's state is read: a changed file's prune while
        // this runs is applied again after, or the old file's analysis this
        // stores would stand for the new file (gl-1694).
        let mut watches = Vec::with_capacity(entries.len());
        for entry in &entries {
            watches.push(self.runtime.analyses.watch(entry.episode_id).await);
        }
        let analyzed = self
            .analyze_season_items(season_id, entries, config, modes)
            .await;
        // shortcut: a pass dropped here (a stop it did not answer, shutdown)
        // keeps what it stored after a prune; run this from a drop guard if
        // that shows up.
        self.forget_changed(watches).await;
        let done = processed.fetch_add(share, Ordering::Relaxed) + share;
        #[allow(clippy::cast_precision_loss)]
        progress.report(100.0 * done as f64 / total.max(1) as f64);
        analyzed
    }

    /// Forgets again each watched episode whose file changed while its season
    /// was analysed ([`Self::forget_item`]), with the segments this pass
    /// published for it: its prune came before what this pass stored.
    async fn forget_changed(&self, watches: Vec<Watch<Uuid>>) {
        for watch in watches {
            if !self.runtime.analyses.changed(&watch).await {
                continue;
            }
            let item_id = *watch.key();
            drop(watch);
            if let Err(err) = self.forget_item(item_id).await {
                tracing::warn!(%err, %item_id, "intro skipper: could not forget a changed file's analysis");
            }
            if let Err(err) =
                intro_store::remove_published(self.media_segments.as_ref(), item_id).await
            {
                tracing::warn!(%err, %item_id, "intro skipper: could not unpublish a changed file's segments");
            }
        }
    }

    async fn analyze_season_items(
        &self,
        season_id: Uuid,
        entries: Vec<QueuedEpisode>,
        config: &IntroSkipperConfig,
        modes: &[Mode],
    ) -> usize {
        let fingerprinter = self.fingerprinter.as_deref();
        let ffmpeg_valid = fingerprinter.is_some();
        let states = match self.actions.season_states(season_id).await {
            Ok(states) => states,
            Err(err) => {
                tracing::error!(%err, %season_id, "intro skipper: could not read the season state");
                return 0;
            }
        };
        let mut items = match self
            .verify_queue(entries, modes, &states, config, ffmpeg_valid)
            .await
        {
            Ok(items) => items,
            Err(err) => {
                tracing::error!(%err, %season_id, "intro skipper: could not read the season's segments");
                return 0;
            }
        };
        if items.is_empty() {
            return 0;
        }
        let ids: Vec<Uuid> = items.iter().map(|i| i.entry.episode_id).collect();
        let mut update = false;
        // A settled season is analysed again from scratch, so segments first
        // derived from part of it are recomputed against all of it (from the
        // cached fingerprints: only the comparison re-runs).
        let mut settled = Vec::new();
        if is_settled(&items, config, Utc::now()) {
            settled = settle_modes(&states, &ids, modes, ffmpeg_valid);
            if !settled.is_empty() {
                let reset = expand_settled(settled.clone(), config.anime_preview_from_credits_end);
                tracing::info!(%season_id, episodes = items.len(), "intro skipper: reanalysing a settled season");
                if let Err(err) = self.reset_settled(season_id, &ids, &reset).await {
                    tracing::error!(%err, %season_id, "intro skipper: could not reset the settled season");
                    return 0;
                }
                for item in &mut items {
                    for mode in &reset {
                        if item.get(*mode) != EpisodeState::UserProvided {
                            item.set(*mode, EpisodeState::NotAnalyzed);
                        }
                    }
                }
                // Publish even when the recompute finds nothing.
                update = true;
            }
        }
        let mut analyzed_total = 0;
        let mut completed = Vec::new();
        for &mode in modes {
            match self
                .analyze_mode(season_id, &mut items, mode, &states, config, fingerprinter)
                .await
            {
                Ok(analyzed) => {
                    analyzed_total += analyzed;
                    update |= analyzed > 0;
                    if settled.contains(&mode) {
                        completed.push(mode);
                    }
                }
                // Upstream's exception ends the season's pass: nothing more is
                // recorded, so the season is retried on the next one.
                Err(err) if timed_out(&err) => {
                    tracing::warn!(%err, %season_id, ?mode, "intro skipper: an ffmpeg scan timed out during analysis; skipping this season. Raise ScanTimeoutSeconds in the plugin settings if this repeats");
                    break;
                }
                Err(err) => {
                    tracing::error!(%err, %season_id, ?mode, "intro skipper: analysis failed; the season is retried next pass");
                    break;
                }
            }
        }
        if completed.contains(&Mode::Credits) {
            self.refresh_derived_previews(&mut items, &states, config, ffmpeg_valid)
                .await;
        }
        if update && config.update_media_segments {
            for &item_id in &ids {
                if let Err(err) = intro_store::refresh(
                    self.actions.as_ref(),
                    self.media_segments.as_ref(),
                    item_id,
                )
                .await
                {
                    tracing::error!(%err, %item_id, "intro skipper: publishing media segments failed");
                }
            }
        }
        if !completed.is_empty()
            && let Err(err) = self
                .actions
                .record_settled(season_id, &completed, &ids)
                .await
        {
            tracing::warn!(%err, %season_id, "intro skipper: could not record the settled reanalysis");
        }
        analyzed_total
    }

    /// The settled-season reset: the automatic credits rows stay as
    /// fallbacks until the credits pass settles each episode, so a failed
    /// scan does not blank them, and only the mode's analysed list is
    /// emptied (`c0ce71d`, PR 1096); every other mode loses its automatic
    /// rows with its list.
    pub(super) async fn reset_settled(
        &self,
        season_id: Uuid,
        ids: &[Uuid],
        modes: &[Mode],
    ) -> Result<(), ServiceError> {
        let others: Vec<Mode> = modes
            .iter()
            .copied()
            .filter(|m| *m != Mode::Credits)
            .collect();
        if !others.is_empty() {
            self.actions.reset_season(season_id, ids, &others).await?;
        }
        if modes.contains(&Mode::Credits) {
            self.actions
                .clear_episode_ids(season_id, Some(&[Mode::Credits]))
                .await?;
        }
        Ok(())
    }

    /// After a settled Credits reset, the previews derived from the credits
    /// are derived again (`c0ce71d`, PR 1096): with every credits result the
    /// user's, the Credits mode runs no analyzer and derives nothing, and the
    /// reset cleared them ([`expand_settled`]).
    async fn refresh_derived_previews(
        &self,
        items: &mut [Item],
        states: &HashMap<Mode, SeasonState>,
        config: &IntroSkipperConfig,
        ffmpeg_valid: bool,
    ) {
        if !config.anime_preview_from_credits_end
            || items
                .first()
                .is_none_or(|i| i.entry.category != Category::AnimeEpisode)
        {
            return;
        }
        let action = states
            .get(&Mode::Preview)
            .map_or(AnalyzerAction::Default, |s| s.action);
        let preview_hash = config_hash::analysis(config, Mode::Preview, action, ffmpeg_valid);
        if let Err(err) = self.anime_previews(items, &preview_hash).await {
            tracing::warn!(%err, "intro skipper: could not derive the previews of a settled season");
        }
    }

    /// `VerifyQueueAsync`: each item's per-mode state is read back from one
    /// snapshot of the season, and items whose file is gone are dropped when
    /// the pass can act on them: a mode still to analyse, or settled
    /// reanalysis on.
    async fn verify_queue(
        &self,
        entries: Vec<QueuedEpisode>,
        modes: &[Mode],
        states: &HashMap<Mode, SeasonState>,
        config: &IntroSkipperConfig,
        ffmpeg_valid: bool,
    ) -> Result<Vec<Item>, ServiceError> {
        // The hash depends on the season's action and the mode, not on the
        // episode: compared once per mode.
        let checks: HashMap<Mode, ModeCheck> = modes
            .iter()
            .map(|&mode| {
                (
                    mode,
                    check_mode(config, mode, states.get(&mode), ffmpeg_valid),
                )
            })
            .collect();
        let ids: Vec<Uuid> = entries.iter().map(|e| e.episode_id).collect();
        let segments = self.actions.segments_of(&ids).await?;
        let items: Vec<Item> = entries
            .into_iter()
            .map(|entry| {
                let of_item = segments
                    .get(&entry.episode_id)
                    .map_or(&[][..], Vec::as_slice);
                let mut item = Item::new(entry);
                derive_states(&mut item, of_item, modes, states, &checks);
                item
            })
            .collect();
        // gl-1326: with no mode left to analyse and no settled reanalysis,
        // the season's pass uses no item, so which files exist changes
        // nothing; skip the `stat` per file a network library pays for.
        if !config.reanalyze_settled_seasons
            && !modes.iter().any(|&mode| has_uncached_work(&items, mode))
        {
            return Ok(items);
        }
        let mut verified = Vec::with_capacity(items.len());
        for item in items {
            if !tokio::fs::try_exists(&item.entry.path)
                .await
                .unwrap_or(false)
            {
                tracing::debug!(
                    item = item.entry.name,
                    "intro skipper: skipping, the file is gone"
                );
                continue;
            }
            verified.push(item);
        }
        log_reasons(&verified, modes, &checks, ffmpeg_valid, config);
        Ok(verified)
    }

    /// One mode of a season (`AnalyzeItemsAsync(plugin, items, mode)`): how
    /// many items it newly analysed. A store failure is an error, so the
    /// mode's analysed list is not recorded and the items are retried.
    async fn analyze_mode(
        &self,
        season_id: Uuid,
        items: &mut [Item],
        mode: Mode,
        states: &HashMap<Mode, SeasonState>,
        config: &IntroSkipperConfig,
        fingerprinter: Option<&dyn Fingerprinter>,
    ) -> Result<usize, ServiceError> {
        if !has_uncached_work(items, mode) {
            return Ok(0);
        }
        let first = &items[0].entry;
        let category = first.category;
        if season_zero_opted_out(first, config) {
            return Ok(0);
        }
        let total = items
            .iter()
            .filter(|i| i.get(mode) != EpisodeState::Analyzed)
            .count();
        let action_of = |m: Mode| states.get(&m).map_or(AnalyzerAction::Default, |s| s.action);
        let action = action_of(mode);
        let ffmpeg_valid = fingerprinter.is_some();
        let hash = config_hash::analysis(config, mode, action, ffmpeg_valid);
        if action == AnalyzerAction::None {
            tracing::debug!(?mode, %season_id, "intro skipper: mode skipped by the season's analyzer action");
            // The action is part of the hash: record it, or the season
            // mismatches on every pass, queued and skipped forever (PR 948).
            // Existing segments stay; another action re-analyses them.
            let ids: Vec<Uuid> = items.iter().map(|i| i.entry.episode_id).collect();
            self.actions
                .set_episode_ids(season_id, mode, &ids, &hash)
                .await?;
            return Ok(0);
        }
        tracing::debug!(?mode, %season_id, items = items.len(), "intro skipper: analyzing files");
        for item in items.iter_mut() {
            hash.clone_into(&mut item.config_hash);
        }
        if mode == Mode::Credits {
            // The season derives its previews from the credits end, so
            // credits keep the tail a short preview needs.
            let derives_preview =
                category == Category::AnimeEpisode && config.anime_preview_from_credits_end;
            self.credits_pass(
                items,
                (action, &hash),
                config,
                fingerprinter,
                derives_preview,
            )
            .await?;
        } else {
            let automatic: Vec<Uuid> = items
                .iter()
                .filter(|i| i.get(mode) != EpisodeState::UserProvided)
                .map(|i| i.entry.episode_id)
                .collect();
            self.actions
                .clean_stale_automatic(&automatic, mode, &hash)
                .await?;
            for analyzer in analyzer_chain(
                mode,
                category,
                ffmpeg_valid,
                action,
                config.prefer_chromaprint,
            ) {
                match analyzer {
                    Analyzer::Chromaprint => {
                        if let Some(fingerprinter) = fingerprinter {
                            self.chromaprint(items, mode, config, fingerprinter).await?;
                        }
                    }
                    Analyzer::Chapter => self.chapter_analyzer(items, mode, config).await?,
                }
            }
        }
        if mode == Mode::Credits
            && category == Category::AnimeEpisode
            && config.anime_preview_from_credits_end
        {
            // Stored under the Preview mode's hash, not the Credits one
            // upstream uses: Preview's own stale-segment cleanup (it runs
            // next, `ScanPreview` being on by default) deletes a preview
            // under any other hash, after which the analysed credits never
            // recreate it — an upstream bug not ported.
            let preview_hash = config_hash::analysis(
                config,
                Mode::Preview,
                action_of(Mode::Preview),
                ffmpeg_valid,
            );
            self.anime_previews(items, &preview_hash).await?;
        }
        // `GetPersistableEpisodeIds`: a failed item stays unrecorded, so the
        // next pass analyses it again instead of taking it for "no segments".
        let ids: Vec<Uuid> = items
            .iter()
            .filter(|i| i.get(mode) != EpisodeState::AnalysisFailed)
            .map(|i| i.entry.episode_id)
            .collect();
        let failed = items.len() - ids.len();
        if failed > 0 {
            tracing::warn!(?mode, %season_id, failed, "intro skipper: analysis failed for some episodes; they are analysed again on the next pass");
        }
        self.actions
            .set_episode_ids(season_id, mode, &ids, &hash)
            .await?;
        Ok(total
            - items
                .iter()
                .filter(|i| i.get(mode) != EpisodeState::Analyzed)
                .count())
    }

    /// `ChromaprintAnalyzer.AnalyzeMediaFiles`: the shared regions
    /// ([`Self::chromaprint_matches`]) adjusted and stored, and the items
    /// whose print failed left failed.
    async fn chromaprint(
        &self,
        items: &mut [Item],
        mode: Mode,
        config: &IntroSkipperConfig,
        fingerprinter: &dyn Fingerprinter,
    ) -> Result<(), ServiceError> {
        let (found, failures) = self
            .chromaprint_matches(items, mode, config, fingerprinter, &HashMap::new())
            .await?;
        for index in failures {
            items[index].set(mode, EpisodeState::AnalysisFailed);
        }
        let snap_to_chapters = config.adjust_intro_based_on_chapters;
        for (index, range) in found {
            self.store_found(
                &mut items[index],
                mode,
                (range.start, range.end),
                config,
                snap_to_chapters,
            )
            .await?;
        }
        Ok(())
    }

    /// `ChromaprintAnalyzer.FindCandidatesAsync` (`a3428a9`, PR 958):
    /// fingerprint the items still needing analysis (and analysed ones whose
    /// prints are cached), with every episode numbered next to one of those
    /// still needing it (`76e0241`, PR 1179), then walk them as a queue —
    /// each compared with the rest until its first valid match — keeping each
    /// episode's longest shared region (in file seconds), in the order the
    /// items leave the queue, without adjusting or storing. Also the items
    /// still needing analysis whose print failed; their state is left to the
    /// caller. A credits region joins the regions of other alignments
    /// ([`credits_shared_region`]) without moving its start back across one of
    /// the item's `boundaries` (by item index, on its fingerprint's clock).
    pub(super) async fn chromaprint_matches(
        &self,
        items: &[Item],
        mode: Mode,
        config: &IntroSkipperConfig,
        fingerprinter: &dyn Fingerprinter,
        boundaries: &HashMap<usize, Vec<f64>>,
    ) -> Result<(Vec<(usize, TimeRange)>, HashSet<usize>), ServiceError> {
        let none = || Ok((Vec::new(), HashSet::new()));
        let Some(print) = print_mode(mode) else {
            return none();
        };
        let mut queue: Vec<usize> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if item.needs_analysis(mode)
                || (item.get(mode) == EpisodeState::Analyzed
                    && self.has_cached_print(item, mode, config).await)
            {
                queue.push(index);
            }
        }
        if items.len() <= 1
            || queue
                .iter()
                .all(|&i| items[i].get(mode) == EpisodeState::Analyzed)
        {
            return none();
        }
        let Some(cmp) = compare_config(config, mode) else {
            return none();
        };
        add_neighbours(items, &mut queue, mode);
        let (prints, failures) = self
            .prints(items, &queue, (mode, print), fingerprinter, config)
            .await;
        let mut found: HashMap<usize, TimeRange> = HashMap::new();
        let mut departed = Vec::new();
        let mut recap_frames = HashMap::new();
        while !queue.is_empty() {
            let current = queue.remove(0);
            for &remaining in &queue {
                // CPU-bound: off the async workers, so parallel seasons
                // compare in parallel.
                let (lhs, rhs) = (
                    Arc::clone(&prints[&current]),
                    Arc::clone(&prints[&remaining]),
                );
                let bounds = (
                    boundaries.get(&current).cloned().unwrap_or_default(),
                    boundaries.get(&remaining).cloned().unwrap_or_default(),
                );
                let (lhs, rhs) = tokio::task::spawn_blocking(move || {
                    if mode == Mode::Credits {
                        compare_credits(&lhs, &rhs, &cmp, (&bounds.0, &bounds.1))
                    } else {
                        compare_episodes(&lhs, &rhs, print, &cmp)
                    }
                })
                .await
                .map_err(|e| ServiceError::backend(e.to_string()))?;
                let (Some(mut lhs), Some(mut rhs)) = (lhs, rhs) else {
                    continue;
                };
                let maximum = maximum_duration(&items[remaining].entry, mode, config);
                if rhs.end <= 0.0 || rhs.duration() > maximum {
                    continue;
                }
                // A shared recap card is the recap's start; its end is the
                // last black frame after the card.
                if mode == Mode::Recap {
                    let pair = self
                        .recap_pair(
                            (&items[current].entry, &items[remaining].entry),
                            ((lhs.start, lhs.end), (rhs.start, rhs.end)),
                            (maximum, config),
                            &mut recap_frames,
                        )
                        .await?;
                    let Some((l, r)) = pair else {
                        continue;
                    };
                    (lhs, rhs) = (TimeRange::new(l.0, l.1), TimeRange::new(r.0, r.1));
                }
                // The prints start at the credits window, not at 0.
                if mode == Mode::Credits {
                    let (l, r) = (
                        items[current].entry.credits_fingerprint_start,
                        items[remaining].entry.credits_fingerprint_start,
                    );
                    lhs = TimeRange::new(lhs.start + l, lhs.end + l);
                    rhs = TimeRange::new(rhs.start + r, rhs.end + r);
                }
                for (index, range) in [(current, lhs), (remaining, rhs)] {
                    if found
                        .get(&index)
                        .is_none_or(|kept| range.duration() > kept.duration())
                    {
                        found.insert(index, range);
                    }
                }
                break;
            }
            // An item's region is final once it leaves the queue.
            if let Some(range) = found.get(&current).copied() {
                departed.push((current, range));
            }
        }
        Ok((departed, failures))
    }

    /// The queued items' prints for `mode` (cached on disk); a failed one is
    /// empty, as upstream falls back to `[]`, and an item it was to analyse
    /// is reported failed. A completed neighbour, queued only to be compared
    /// with, keeps its result.
    async fn prints(
        &self,
        items: &[Item],
        queue: &[usize],
        (mode, print): (Mode, PrintMode),
        fingerprinter: &dyn Fingerprinter,
        config: &IntroSkipperConfig,
    ) -> (HashMap<usize, Arc<Vec<u32>>>, HashSet<usize>) {
        let mut prints = HashMap::new();
        let mut failures = HashSet::new();
        for &index in queue {
            let item = &items[index];
            let fingerprint = match item.fingerprint_range(mode) {
                Some((start, end)) => match self
                    .fingerprint_cached(&item.entry, (start, end), print, fingerprinter, config)
                    .await
                {
                    Ok(fingerprint) => fingerprint,
                    Err(err) => {
                        // Upstream's FingerprintException message, never
                        // ffmpeg's words, which name the file. A failure to
                        // start it, which upstream lets fail the season,
                        // reads "malformed" too.
                        let what = match err {
                            ProcessError::TimedOut(_) => "chromaprint fingerprinting timed out",
                            ProcessError::Failed(_) => "chromaprint output was malformed",
                        };
                        self.runtime.record_fingerprint_failure(format!(
                            "{}: {what}",
                            item.entry.episode_id.simple()
                        ));
                        tracing::debug!(%err, path = %ferrofin_util::source_url::redact_url(&item.entry.path), ?mode, "intro skipper: fingerprint failed — no segment for this window");
                        if item.needs_analysis(mode) {
                            failures.insert(index);
                        }
                        Vec::new()
                    }
                },
                None => Vec::new(),
            };
            prints.insert(index, Arc::new(fingerprint));
        }
        (prints, failures)
    }

    /// `CreateAnimePreviewFromCreditsAsync` (under the Preview hash, see the
    /// caller).
    async fn anime_previews(
        &self,
        items: &mut [Item],
        preview_hash: &str,
    ) -> Result<(), ServiceError> {
        for item in items.iter_mut() {
            let id = item.entry.episode_id;
            let segments = self.actions.segments(id).await?;
            if segments
                .iter()
                .any(|s| s.mode == Mode::Preview && s.is_user_provided)
            {
                continue;
            }
            let Some((start, end)) =
                anime_preview(item.entry.duration, &intro_store::timestamps(&segments))
            else {
                continue;
            };
            self.actions
                .update_timestamp(StoredSegment {
                    item_id: id,
                    mode: Mode::Preview,
                    start,
                    end,
                    is_user_provided: false,
                    config_hash: preview_hash.to_owned(),
                })
                .await?;
            item.set(Mode::Preview, EpisodeState::Analyzed);
        }
        Ok(())
    }

    /// An analyzer's find for the item: adjusted (`AdjustIntroTimesAsync`),
    /// stored under the mode's hash, and the item marked analysed.
    ///
    /// A keyframe scan that timed out is an error, which ends the season's
    /// pass as upstream's escaping `TimeoutException` does.
    pub(super) async fn store_found(
        &self,
        item: &mut Item,
        mode: Mode,
        found: (f64, f64),
        config: &IntroSkipperConfig,
        snap_to_chapters: bool,
    ) -> Result<(), ServiceError> {
        let adjusted = self
            .adjust_intro_times(&item.entry, mode, found, config, snap_to_chapters)
            .await
            .map_err(ServiceError::backend_source)?;
        self.store_segment(item, mode, adjusted).await
    }

    /// A find stored as it is, under the mode's hash, and the item marked
    /// analysed.
    pub(super) async fn store_segment(
        &self,
        item: &mut Item,
        mode: Mode,
        (start, end): (f64, f64),
    ) -> Result<(), ServiceError> {
        self.actions
            .update_timestamp(StoredSegment {
                item_id: item.entry.episode_id,
                mode,
                start,
                end,
                is_user_provided: false,
                config_hash: item.config_hash.clone(),
            })
            .await?;
        item.set(mode, EpisodeState::Analyzed);
        Ok(())
    }

    /// `AdjustIntroTimesAsync`: the pure adjustment, then an end not snapped
    /// to the episode end moved to the next silence (`AdjustIntroBasedOnSilence`)
    /// and to the nearest keyframe (`SnapToKeyframe`) within the window. A
    /// failed detection leaves the end where it is — for keyframes a
    /// deliberate divergence: upstream's spawn failure there escapes the
    /// analyzer and fails the season, over a refinement. A keyframe scan that
    /// timed out is the error, as upstream's `TimeoutException`.
    pub(super) async fn adjust_intro_times(
        &self,
        entry: &QueuedEpisode,
        mode: Mode,
        original: (f64, f64),
        config: &IntroSkipperConfig,
        use_chapters: bool,
    ) -> Result<(f64, f64), ProcessError> {
        let chapters = if use_chapters {
            self.chapter_starts(entry.episode_id).await
        } else {
            Vec::new()
        };
        let adjusted = adjust_times(config, entry.duration, &chapters, original);
        let Some(window) = adjusted.window else {
            return Ok(settle_times(original, adjusted.start, adjusted.end));
        };
        let options = config.process_options();
        let mut end = adjusted.end;
        if config.adjust_intro_based_on_silence {
            match self.silences(entry, mode, window, config, options).await {
                Ok(silences) => {
                    end = silence_end(
                        &silences,
                        window,
                        config.silence_detection_minimum_duration,
                        end,
                    );
                }
                Err(err) => {
                    tracing::debug!(%err, item = entry.name, "intro skipper: silence detection failed");
                }
            }
        }
        if config.snap_to_keyframe {
            match self.keyframes(entry, mode, window, config, options).await {
                Ok(keyframes) => end = nearest(keyframes.into_iter(), end),
                Err(err @ ProcessError::TimedOut(_)) => return Err(err),
                Err(err) => {
                    tracing::debug!(%err, item = entry.name, "intro skipper: keyframe detection failed");
                }
            }
        }
        Ok(settle_times(original, adjusted.start, end))
    }

    /// The item's chapter starts (seconds).
    async fn chapter_starts(&self, item_id: Uuid) -> Vec<f64> {
        self.item_chapters(item_id)
            .await
            .iter()
            .map(|c| chapter_analyzer::seconds(c.start_position_ticks))
            .collect()
    }

    /// The item's chapters; none when they cannot be read.
    pub(super) async fn item_chapters(&self, item_id: Uuid) -> Vec<ChapterInfo> {
        self.chapters
            .get_chapters(item_id)
            .await
            .inspect_err(
                |err| tracing::debug!(%err, %item_id, "intro skipper: chapters unreadable"),
            )
            .unwrap_or_default()
    }

    /// `HasCachedFingerprint`: with `CacheFingerprints`, the window's print is
    /// on disk.
    async fn has_cached_print(&self, item: &Item, mode: Mode, config: &IntroSkipperConfig) -> bool {
        let (Some((start, end)), Some(print)) = (item.fingerprint_range(mode), print_mode(mode))
        else {
            return false;
        };
        if !config.cache_fingerprints {
            return false;
        }
        tokio::fs::try_exists(self.print_path(item.entry.episode_id, start, end, print))
            .await
            .unwrap_or(false)
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact arithmetic
mod tests {
    use super::*;

    fn cfg() -> IntroSkipperConfig {
        IntroSkipperConfig::default()
    }

    /// The pure adjustment settled (no silence or keyframe detection).
    fn adjusted(
        c: &IntroSkipperConfig,
        duration: f64,
        chapters: &[f64],
        original: (f64, f64),
    ) -> (f64, f64) {
        let a = adjust_times(c, duration, chapters, original);
        settle_times(original, a.start, a.end)
    }

    fn entry(episode_number: i64) -> QueuedEpisode {
        QueuedEpisode {
            series_name: String::new(),
            season_number: 1,
            series_id: Uuid::nil(),
            season_id: Uuid::nil(),
            episode_number,
            episode_id: Uuid::from_u128(episode_number.unsigned_abs().into()),
            name: String::new(),
            category: Category::Episode,
            is_excluded: false,
            path: String::new(),
            duration: 1800.7,
            date_added: None,
            intro_fingerprint_end: 450.0,
            credits_fingerprint_start: 1350.0,
            credits_fingerprint_end: 1800.0,
        }
    }

    fn seg(mode: Mode, start: f64, end: f64) -> StoredSegment {
        StoredSegment {
            item_id: Uuid::nil(),
            mode,
            start,
            end,
            is_user_provided: false,
            config_hash: String::new(),
        }
    }

    #[test]
    fn the_chain_follows_analyze_items_async() {
        use Analyzer::{Chapter as C, Chromaprint as P};
        use Category::{AnimeEpisode, Episode, Movie};
        let d = AnalyzerAction::Default;
        assert_eq!(
            analyzer_chain(Mode::Introduction, Episode, true, d, false),
            [C, P]
        );
        assert_eq!(
            analyzer_chain(Mode::Recap, AnimeEpisode, true, d, false),
            [C, P]
        );
        assert_eq!(
            analyzer_chain(Mode::Introduction, Movie, true, d, false),
            [C]
        );
        assert_eq!(analyzer_chain(Mode::Preview, Episode, true, d, false), [C]);
        // Promotion: PreferChromaprint, and the action over it.
        assert_eq!(
            analyzer_chain(Mode::Introduction, Episode, true, d, true),
            [P, C]
        );
        assert_eq!(
            analyzer_chain(
                Mode::Introduction,
                Episode,
                true,
                AnalyzerAction::Chapter,
                true
            ),
            [C, P]
        );
        assert_eq!(
            analyzer_chain(Mode::Introduction, Episode, false, d, true),
            [C]
        );
    }

    #[test]
    fn time_adjustment_follows_the_helper() {
        let c = IntroSkipperConfig {
            intro_start_offset: 2,
            intro_end_offset: 3,
            ..cfg()
        };
        // A start within EndSnapThreshold (2 s) snaps to 0 and skips the offset.
        assert_eq!(adjusted(&c, 1800.0, &[], (1.5, 60.0)), (0.0, 57.0));
        // Otherwise the offsets apply; an end near the episode end snaps to it.
        assert_eq!(adjusted(&c, 1800.0, &[], (30.0, 1799.0)), (32.0, 1800.0));
        // Chapters inside the window win: start window is [t-2, t+5].
        assert_eq!(
            adjusted(&cfg(), 1800.0, &[34.0, 120.0], (30.0, 118.0)),
            (34.0, 120.0)
        );
        // A start not before the end keeps the original.
        assert_eq!(adjusted(&c, 1800.0, &[], (30.0, 31.0)), (30.0, 31.0));
    }

    #[test]
    fn durations_follow_the_analyzer() {
        let entry = entry(1);
        assert_eq!(maximum_duration(&entry, Mode::Credits, &cfg()), 449.0);
        assert_eq!(maximum_duration(&entry, Mode::Introduction, &cfg()), 120.0);
        // Credits take MinimumIntroDuration as their minimum match, as upstream.
        let c = IntroSkipperConfig {
            minimum_intro_duration: 15,
            minimum_credits_duration: 40,
            ..cfg()
        };
        let min = |mode| {
            compare_config(&c, mode)
                .expect("comparable")
                .min_region_duration
        };
        assert_eq!(min(Mode::Credits), 15.0);
        assert_eq!(min(Mode::Recap), 3.0);
        // A negative MaximumFingerprintPointDifferences rejects every point.
        let none = IntroSkipperConfig {
            maximum_fingerprint_point_differences: -1,
            ..cfg()
        };
        assert!(compare_config(&none, Mode::Introduction).is_none());
    }

    #[test]
    fn settled_seasons_and_anime_previews() {
        let state = SeasonState {
            settled_episode_ids: [Uuid::from_u128(1), Uuid::from_u128(2)].into(),
            ..SeasonState::default()
        };
        let states = HashMap::from([(Mode::Credits, state)]);
        let ids = [Uuid::from_u128(1), Uuid::from_u128(2)];
        let modes = [Mode::Introduction, Mode::Credits];
        // Credits already covered these episodes; the intro has no state.
        assert_eq!(
            settle_modes(&states, &ids, &modes, true),
            [Mode::Introduction]
        );
        // Without Chromaprint an intro can only be settled through chapters.
        let found = settle_modes(&states, &ids, &modes, false);
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(
            expand_settled(vec![Mode::Credits], true),
            [Mode::Credits, Mode::Preview]
        );
        let credits = HashMap::from([(Mode::Credits, seg(Mode::Credits, 1300.0, 1400.0))]);
        assert_eq!(anime_preview(1440.0, &credits), Some((1400.0, 1440.0)));
        let mut both = credits.clone();
        both.insert(Mode::Preview, seg(Mode::Preview, 1400.2, 1440.0));
        assert_eq!(anime_preview(1440.0, &both), None);
        assert_eq!(anime_preview(1400.0, &credits), None);
    }

    /// `TestTimeAdjustmentHelper` (intro-skipper `db09359`), its configuration:
    /// a 2 s snap threshold and window, no chapter/silence/keyframe snapping.
    #[rstest::rstest]
    // StartOffset_IsIgnored_When_SnappingToEpisodeStart
    #[case(2, 0, 60.0, (1.2, 10.0), (0.0, 10.0))]
    // StartOffset_IsApplied_When_NotSnapping
    #[case(2, 0, 60.0, (5.0, 12.0), (7.0, 12.0))]
    // Start_And_End_Are_Clamped_To_Duration
    #[case(0, 100, 30.0, (-5.0, 200.0), (0.0, 30.0))]
    fn time_adjustment_helper_cases(
        #[case] start_offset: i32,
        #[case] end_offset: i32,
        #[case] duration: f64,
        #[case] original: (f64, f64),
        #[case] expected: (f64, f64),
    ) {
        let c = IntroSkipperConfig {
            end_snap_threshold: 2.0,
            adjust_intro_based_on_chapters: false,
            adjust_intro_based_on_silence: false,
            snap_to_keyframe: false,
            adjust_window_inward: 2.0,
            adjust_window_outward: 2.0,
            intro_start_offset: start_offset,
            intro_end_offset: end_offset,
            ..cfg()
        };
        assert_eq!(adjusted(&c, duration, &[], original), expected);
    }

    /// `TestAnimePreviewRefresh`: credits and an existing preview (`(0, 0)` is
    /// an invalid, default segment) on a 22-minute episode.
    #[rstest::rstest]
    #[case::new_preview(Some((1200.0, 1260.0)), None, 1320.0, Some((1260.0, 1320.0)))]
    #[case::credits_end_shifts(Some((1200.0, 1260.0)), Some((1080.0, 1320.0)), 1320.0, Some((1260.0, 1320.0)))]
    #[case::idempotent(Some((1200.0, 1260.0)), Some((1260.0, 1320.0)), 1320.0, None)]
    #[case::sub_second_drift(Some((1200.0, 1260.3)), Some((1260.0, 1320.0)), 1320.0, None)]
    #[case::exact_boundary_drift(Some((1200.0, 1260.5)), Some((1260.0, 1320.0)), 1320.0, None)]
    #[case::duration_changes(Some((1200.0, 1260.0)), Some((1260.0, 1320.0)), 1380.0, Some((1260.0, 1380.0)))]
    #[case::drift_beyond_tolerance(Some((1200.0, 1260.0)), Some((1259.0, 1320.0)), 1320.0, Some((1260.0, 1320.0)))]
    #[case::no_credits(None, None, 1320.0, None)]
    #[case::invalid_credits(Some((0.0, 0.0)), None, 1320.0, None)]
    #[case::credits_reach_the_end(Some((1200.0, 1320.0)), None, 1320.0, None)]
    #[case::invalid_existing_preview(Some((1200.0, 1260.0)), Some((0.0, 0.0)), 1320.0, Some((1260.0, 1320.0)))]
    fn anime_preview_refresh_cases(
        #[case] credits: Option<(f64, f64)>,
        #[case] preview: Option<(f64, f64)>,
        #[case] duration: f64,
        #[case] expected: Option<(f64, f64)>,
    ) {
        let mut timestamps = HashMap::new();
        if let Some((start, end)) = credits {
            timestamps.insert(Mode::Credits, seg(Mode::Credits, start, end));
        }
        if let Some((start, end)) = preview {
            timestamps.insert(Mode::Preview, seg(Mode::Preview, start, end));
        }
        assert_eq!(anime_preview(duration, &timestamps), expected);
    }

    /// `TestSeasonReanalysis.Season`: `count` episodes, the newest added at
    /// `newest`, each earlier one an hour before.
    fn season(
        count: usize,
        newest: DateTime<Utc>,
        category: Category,
        season_number: i64,
    ) -> Vec<Item> {
        Vec::from_fn(count, |i| {
            let hours = i64::try_from(i).expect("small");
            Item::new(QueuedEpisode {
                category,
                season_number,
                // The queue already filtered exclusions, so the flag is moot.
                is_excluded: true,
                date_added: Some(newest - chrono::Duration::hours(hours)),
                ..entry(hours + 1)
            })
        })
    }

    /// `TestSeasonReanalysis.IsSettledForReanalysis_*`: hours since the newest
    /// episode, the episode count, the category and season, and
    /// (`ReanalyzeSettledSeasons`/`SettledSeasonDelayHours`/`AnalyzeSeasonZero`).
    #[rstest::rstest]
    #[case::disabled(25, 3, Category::Episode, 1, (false, 24, false), false)]
    #[case::settled_multi_episode(25, 3, Category::Episode, 1, (true, 24, false), true)]
    #[case::still_receiving(1, 3, Category::Episode, 1, (true, 24, false), false)]
    #[case::default_delay_minus_one(23, 3, Category::Episode, 1, (true, 24, false), false)]
    #[case::default_delay(24, 3, Category::Episode, 1, (true, 24, false), true)]
    #[case::configured_delay_minus_one(47, 3, Category::Episode, 1, (true, 48, false), false)]
    #[case::configured_delay(48, 3, Category::Episode, 1, (true, 48, false), true)]
    #[case::zero_delay(0, 3, Category::Episode, 1, (true, 0, false), true)]
    #[case::below_minimum_episodes(25, 2, Category::Episode, 1, (true, 24, false), false)]
    #[case::movies(25, 3, Category::Movie, 1, (true, 24, false), false)]
    #[case::season_zero_disabled(25, 3, Category::Episode, 0, (true, 24, false), false)]
    #[case::season_zero_enabled(25, 3, Category::Episode, 0, (true, 24, true), true)]
    fn settled_for_reanalysis_cases(
        #[case] hours_ago: i64,
        #[case] count: usize,
        #[case] category: Category,
        #[case] season_number: i64,
        #[case] (reanalyze_settled_seasons, settled_season_delay_hours, analyze_season_zero): (
            bool,
            i32,
            bool,
        ),
        #[case] expected: bool,
    ) {
        let now = Utc::now();
        let c = IntroSkipperConfig {
            reanalyze_settled_seasons,
            settled_season_delay_hours,
            analyze_season_zero,
            ..cfg()
        };
        let items = season(
            count,
            now - chrono::Duration::hours(hours_ago),
            category,
            season_number,
        );
        assert_eq!(is_settled(&items, &c, now), expected);
    }

    /// `CanSettleReanalysisRun_SkipsIntroduction_WhenChromaprintUnavailable`.
    #[rstest::rstest]
    #[case(Mode::Introduction, AnalyzerAction::Default, false, false)]
    #[case(Mode::Introduction, AnalyzerAction::Chromaprint, false, false)]
    #[case(Mode::Introduction, AnalyzerAction::Chapter, false, true)]
    #[case(Mode::Introduction, AnalyzerAction::Default, true, true)]
    #[case(Mode::Credits, AnalyzerAction::Default, false, true)]
    fn can_settle_run_cases(
        #[case] mode: Mode,
        #[case] action: AnalyzerAction,
        #[case] ffmpeg_valid: bool,
        #[case] expected: bool,
    ) {
        assert_eq!(can_settle_run(mode, action, ffmpeg_valid), expected);
    }

    /// `HasUncachedAnalysisWork_*`.
    #[rstest::rstest]
    #[case::not_analyzed(&[EpisodeState::NotAnalyzed], true)]
    #[case::settled_no_segments(&[EpisodeState::NoSegments], false)]
    #[case::any_not_analyzed(&[EpisodeState::NoSegments, EpisodeState::NotAnalyzed], true)]
    #[case::all_handled(&[EpisodeState::Analyzed, EpisodeState::UserProvided], false)]
    fn has_uncached_analysis_work_cases(#[case] states: &[EpisodeState], #[case] expected: bool) {
        let items: Vec<Item> = states
            .iter()
            .map(|&state| {
                let mut item = Item::new(entry(1));
                item.set(Mode::Introduction, state);
                item
            })
            .collect();
        assert_eq!(has_uncached_work(&items, Mode::Introduction), expected);
    }

    /// `VerifyQueueAsync`'s states, including
    /// `VerifyQueueAsync_ReopensNoSegments_WhenChromaprintBecomesAvailable`
    /// (a hash mismatch reopens what the old hash recorded).
    #[test]
    fn verify_queue_derives_states_from_the_snapshot() {
        let item = entry(1);
        let id = item.episode_id;
        let states = HashMap::from([(
            Mode::Introduction,
            SeasonState {
                episode_ids: [id].into(),
                ..SeasonState::default()
            },
        )]);
        let modes = [Mode::Introduction];
        let check = |matches: bool| ModeCheck {
            reason: if matches {
                Reason::None
            } else {
                Reason::ConfigHashChanged
            },
            action: AnalyzerAction::Default,
            stored: "STORED".to_owned(),
            expected: "EXPECTED".to_owned(),
        };
        let derive = |segments: &[StoredSegment], matches: bool| {
            let mut derived = Item::new(item.clone());
            let checks = HashMap::from([(Mode::Introduction, check(matches))]);
            derive_states(&mut derived, segments, &modes, &states, &checks);
            derived.get(Mode::Introduction)
        };
        let automatic = [seg(Mode::Introduction, 0.0, 30.0)];
        let user = [StoredSegment {
            is_user_provided: true,
            ..seg(Mode::Introduction, 0.0, 30.0)
        }];
        assert_eq!(derive(&[], true), EpisodeState::NoSegments);
        assert_eq!(derive(&[], false), EpisodeState::NotAnalyzed);
        assert_eq!(derive(&automatic, true), EpisodeState::Analyzed);
        assert_eq!(derive(&automatic, false), EpisodeState::NotAnalyzed);
        assert_eq!(derive(&user, false), EpisodeState::UserProvided);
        // Not in the mode's analysed list: never analysed.
        let mut other = Item::new(entry(2));
        let checks = HashMap::from([(Mode::Introduction, check(true))]);
        derive_states(&mut other, &[], &modes, &states, &checks);
        assert_eq!(other.get(Mode::Introduction), EpisodeState::NotAnalyzed);
    }

    /// `VerifyQueueAsync`'s per-mode comparison (PR 947/948): an empty or
    /// missing stored hash is no stored state; Chromaprint availability
    /// invalidates upward only, so a hash recorded with it still matches
    /// while it is unavailable, and one recorded without it reopens once it
    /// is available.
    #[rstest::rstest]
    #[case::matches(Some(true), true, Reason::None, true)]
    #[case::changed(Some(false), true, Reason::ConfigHashChanged, true)]
    #[case::chromaprint_lost(Some(true), false, Reason::None, true)]
    #[case::still_without(Some(false), false, Reason::None, false)]
    #[case::never_analysed(None, true, Reason::NoStoredState, true)]
    #[case::editor_row(None, false, Reason::NoStoredState, false)]
    fn check_mode_cases(
        #[case] stored_with_chromaprint: Option<bool>,
        #[case] ffmpeg_valid: bool,
        #[case] reason: Reason,
        #[case] expected_with_chromaprint: bool,
    ) {
        let c = cfg();
        let hash =
            |valid| config_hash::analysis(&c, Mode::Introduction, AnalyzerAction::Default, valid);
        // `changed`: a hash of other settings.
        let stored = match stored_with_chromaprint {
            Some(true) => hash(true),
            Some(false) if ffmpeg_valid => "OTHER".to_owned(),
            Some(false) => hash(false),
            None => String::new(),
        };
        let state = SeasonState {
            config_hash: stored.clone(),
            ..SeasonState::default()
        };
        let checked = check_mode(&c, Mode::Introduction, Some(&state), ffmpeg_valid);
        assert_eq!(
            checked,
            ModeCheck {
                reason,
                action: AnalyzerAction::Default,
                stored,
                expected: hash(expected_with_chromaprint),
            }
        );
        // No state row at all reads as an empty one.
        assert_eq!(
            check_mode(&c, Mode::Introduction, None, ffmpeg_valid).reason,
            Reason::NoStoredState
        );
    }

    /// gl-1326: with nothing left to analyse and no settled reanalysis, a
    /// season's verified items are not used, so `verify_queue` checks no
    /// files. Otherwise an item whose file is gone is still dropped.
    #[rstest::rstest]
    #[case::fully_analysed("{}", false, 2)]
    #[case::settled_reanalysis(r#"{"ReanalyzeSettledSeasons":true}"#, false, 1)]
    #[case::hash_changed("{}", true, 1)]
    #[tokio::test]
    async fn verify_queue_checks_files_only_for_a_season_with_work(
        #[case] config: &str,
        #[case] change_a_setting: bool,
        #[case] verified: usize,
    ) {
        use crate::intro_skipper::tests::{TWO_EPISODES, harness};
        use ferrofin_core::ScheduledTask as _;
        let h = harness(&TWO_EPISODES, true, config, true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("analyse");
        let mut config = (*h.task.load_config().await).clone();
        let (season, entries) = h
            .task
            .queue(&config, None)
            .await
            .expect("queue")
            .pop()
            .expect("one season");
        std::fs::remove_file(&entries[1].path).expect("remove a file");
        let states = h.task.actions.season_states(season).await.expect("states");
        if change_a_setting {
            config.minimum_intro_duration += 1;
        }
        let items = h
            .task
            .verify_queue(entries, &modes(&config), &states, &config, true)
            .await
            .expect("verify");
        assert_eq!(items.len(), verified);
    }

    /// B12 (PR 948): a settings change with no analysis-relevant setting
    /// reopens no mode of an analysed season; a change to one mode's setting
    /// reopens that mode alone.
    #[rstest::rstest]
    #[case::unrelated(|c: &mut IntroSkipperConfig| c.skip_first_episode = !c.skip_first_episode, &[])]
    #[case::credits(|c: &mut IntroSkipperConfig| c.maximum_credits_duration += 1, &[Mode::Credits])]
    // The preview limits decide whether story follows a credits chapter
    // (`f9762a6`, PR 1116).
    #[case::preview(|c: &mut IntroSkipperConfig| c.maximum_preview_duration += 1, &[Mode::Credits, Mode::Preview])]
    #[case::anime_preview(
        |c: &mut IntroSkipperConfig| c.anime_preview_from_credits_end = !c.anime_preview_from_credits_end,
        &[Mode::Credits, Mode::Preview]
    )]
    #[case::minimum_intro(
        |c: &mut IntroSkipperConfig| c.minimum_intro_duration += 1,
        &[Mode::Introduction, Mode::Credits]
    )]
    #[tokio::test]
    async fn a_settings_change_reopens_only_the_modes_it_changes(
        #[case] change: fn(&mut IntroSkipperConfig),
        #[case] reopened: &[Mode],
    ) {
        use crate::intro_skipper::tests::{TWO_EPISODES, harness};
        use ferrofin_core::ScheduledTask as _;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("analyse");
        let mut config = (*h.task.load_config().await).clone();
        let (season, entries) = h
            .task
            .queue(&config, None)
            .await
            .expect("queue")
            .pop()
            .expect("one season");
        let states = h.task.actions.season_states(season).await.expect("states");
        let modes = modes(&config);
        assert_eq!(modes.len(), 5, "every mode scanned");
        change(&mut config);
        let items = h
            .task
            .verify_queue(entries, &modes, &states, &config, true)
            .await
            .expect("verify");
        let open: Vec<Mode> = modes
            .iter()
            .copied()
            .filter(|&mode| has_uncached_work(&items, mode))
            .collect();
        assert_eq!(open, reopened);
    }

    /// PR 948: a season whose action is None records the hash it was
    /// skipped under, so the next pass finds it settled instead of queuing
    /// and skipping it forever; its segments stay.
    #[tokio::test]
    async fn an_action_of_none_records_its_hash() {
        use crate::intro_skipper::tests::{EP_A, SEASON, TWO_EPISODES, harness, intros_of};
        use ferrofin_core::ScheduledTask as _;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("analyse");
        let intros = intros_of(&h.segments, EP_A).await;
        assert!(!intros.is_empty(), "{intros:?}");
        h.task
            .actions
            .set_analyzer_actions(SEASON, &[(Mode::Introduction, AnalyzerAction::None)])
            .await
            .expect("set the action");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("skip");
        let config = h.task.load_config().await;
        let states = h.task.actions.season_states(SEASON).await.expect("states");
        let intro = &states[&Mode::Introduction];
        assert_eq!(
            intro.config_hash,
            config_hash::analysis(&config, Mode::Introduction, AnalyzerAction::None, true)
        );
        assert_eq!(intro.episode_ids.len(), 2);
        assert_eq!(intros_of(&h.segments, EP_A).await, intros, "kept");
        let (_, entries) = h
            .task
            .queue(&config, None)
            .await
            .expect("queue")
            .pop()
            .expect("one season");
        let items = h
            .task
            .verify_queue(entries, &modes(&config), &states, &config, true)
            .await
            .expect("verify");
        assert!(!has_uncached_work(&items, Mode::Introduction));
    }

    /// `AdjustIntroEndBasedOnSilenceAsync`: the first silence that overlaps
    /// the window, starts inside it and lasts `SilenceDetectionMinimumDuration`.
    #[rstest::rstest]
    #[case::starts_before_the_window(&[(40.0, 45.0)], 49.5)]
    #[case::too_short(&[(46.0, 46.1)], 49.5)]
    #[case::outside(&[(52.0, 53.0)], 49.5)]
    #[case::first_fit(&[(40.0, 45.0), (46.0, 47.0), (48.0, 49.0)], 46.0)]
    fn silence_end_cases(#[case] silences: &[(f64, f64)], #[case] expected: f64) {
        assert_eq!(silence_end(silences, (44.5, 51.5), 0.33, 49.5), expected);
    }

    /// Only an end not snapped to the episode end is refined, over
    /// `GetSearchRange(end, duration, AdjustWindowInward, AdjustWindowOutward)`.
    #[test]
    fn the_refinement_window_follows_the_adjusted_end() {
        let c = IntroSkipperConfig {
            adjust_window_inward: 5.0,
            adjust_window_outward: 2.0,
            intro_end_offset: 1,
            ..cfg()
        };
        let a = adjust_times(&c, 1800.0, &[], (10.0, 50.0));
        assert_eq!((a.end, a.window), (49.0, Some((44.0, 51.0))));
        assert_eq!(adjust_times(&c, 1800.0, &[], (10.0, 1799.0)).window, None);
    }

    /// [`credits_shared_region`] over the roll at 130-290 s and 135-295 s
    /// (the longest region) and the regions of other alignments, each
    /// `(lhs start, lhs end, rhs start, rhs end)` in list order: the joined
    /// `(lhs, rhs)`.
    fn joined(
        others: &[[f64; 4]],
        maximum: f64,
        boundaries: (&[f64], &[f64]),
    ) -> ((f64, f64), (f64, f64)) {
        let lhs: Vec<TimeRange> = std::iter::once(TimeRange::new(130.0, 290.0))
            .chain(others.iter().map(|o| TimeRange::new(o[0], o[1])))
            .collect();
        let rhs: Vec<TimeRange> = std::iter::once(TimeRange::new(135.0, 295.0))
            .chain(others.iter().map(|o| TimeRange::new(o[2], o[3])))
            .collect();
        let (l, r) = credits_shared_region(&lhs, &rhs, maximum, boundaries).expect("a pair");
        ((l.start, l.end), (r.start, r.end))
    }

    /// `SelectSharedRegion_JoinsCreditsRegionsOfTwoAlignmentsWithinTheMergeGap`:
    /// a styled end-title sequence of a different length per episode matches
    /// on another alignment than the roll. (Its Introduction row has no
    /// counterpart: only credits reach the join.)
    #[rstest::rstest]
    #[case::gaps_of_5_and_15_s_before(20.0, 125.0, 15.0, 120.0, 1000.0, (20.0, 290.0), (15.0, 295.0))]
    #[case::gaps_of_10_and_15_s_after(300.0, 340.0, 310.0, 350.0, 1000.0, (130.0, 340.0), (135.0, 350.0))]
    #[case::a_25_s_gap_in_one_episode(20.0, 125.0, 5.0, 110.0, 1000.0, (130.0, 290.0), (135.0, 295.0))]
    #[case::gaps_of_25_s_after(315.0, 340.0, 320.0, 345.0, 1000.0, (130.0, 290.0), (135.0, 295.0))]
    #[case::before_in_one_after_in_the_other(20.0, 125.0, 300.0, 405.0, 1000.0, (130.0, 290.0), (135.0, 295.0))]
    #[case::past_the_maximum(20.0, 125.0, 15.0, 120.0, 250.0, (130.0, 290.0), (135.0, 295.0))]
    #[case::past_the_maximum_once_its_start_snaps(6.0, 125.0, 2.0, 120.0, 294.0, (130.0, 290.0), (135.0, 295.0))]
    fn credits_regions_of_two_alignments_join_within_the_merge_gap(
        #[case] lhs_start: f64,
        #[case] lhs_end: f64,
        #[case] rhs_start: f64,
        #[case] rhs_end: f64,
        #[case] maximum: f64,
        #[case] lhs: (f64, f64),
        #[case] rhs: (f64, f64),
    ) {
        assert_eq!(
            joined(
                &[[lhs_start, lhs_end, rhs_start, rhs_end]],
                maximum,
                (&[], &[])
            ),
            (lhs, rhs)
        );
    }

    /// `SelectSharedRegion_JoinsCreditsRegionsWhateverTheirOrder`.
    #[rstest::rstest]
    #[case::the_far_region_after_the_near_one(&[[60.0, 100.0, 55.0, 95.0], [105.0, 125.0, 100.0, 120.0]], 1000.0, (60.0, 290.0), (55.0, 295.0))]
    #[case::a_fragment_first(&[[112.0, 120.0, 117.0, 125.0], [40.0, 118.0, 45.0, 123.0]], 1000.0, (40.0, 290.0), (45.0, 295.0))]
    #[case::the_fragment_last(&[[40.0, 118.0, 45.0, 123.0], [112.0, 120.0, 117.0, 125.0]], 1000.0, (40.0, 290.0), (45.0, 295.0))]
    #[case::starts_that_cross(&[[110.0, 180.0, 120.0, 190.0], [120.0, 190.0, 110.0, 180.0]], 1000.0, (110.0, 290.0), (110.0, 295.0))]
    #[case::starts_that_cross_the_other_way(&[[120.0, 190.0, 110.0, 180.0], [110.0, 180.0, 120.0, 190.0]], 1000.0, (110.0, 290.0), (110.0, 295.0))]
    #[case::the_longer_of_two_joins_that_fit_apart(&[[295.0, 320.0, 300.0, 325.0], [60.0, 125.0, 65.0, 130.0]], 240.0, (60.0, 290.0), (65.0, 295.0))]
    #[case::the_same_the_other_way_round(&[[60.0, 125.0, 65.0, 130.0], [295.0, 320.0, 300.0, 325.0]], 240.0, (60.0, 290.0), (65.0, 295.0))]
    fn credits_regions_join_whatever_their_order(
        #[case] others: &[[f64; 4]],
        #[case] maximum: f64,
        #[case] lhs: (f64, f64),
        #[case] rhs: (f64, f64),
    ) {
        assert_eq!(joined(others, maximum, (&[], &[])), (lhs, rhs));
    }

    /// `SelectSharedRegion_NeverMovesACreditsStartBackAcrossAHardBoundary`:
    /// a start moved back across a boundary would lose what lies after it; a
    /// region after the roll may still reach past one.
    #[rstest::rstest]
    #[case::a_boundary_in_the_first_episode([20.0, 125.0, 15.0, 120.0], &[127.0], &[], (130.0, 290.0), (135.0, 295.0))]
    #[case::a_boundary_in_the_second([20.0, 125.0, 15.0, 120.0], &[], &[128.0], (130.0, 290.0), (135.0, 295.0))]
    #[case::a_boundary_before_the_joined_start([20.0, 125.0, 15.0, 120.0], &[10.0], &[], (20.0, 290.0), (15.0, 295.0))]
    #[case::a_region_after_the_roll([300.0, 340.0, 310.0, 350.0], &[295.0], &[297.0], (130.0, 340.0), (135.0, 350.0))]
    fn a_credits_start_never_moves_back_across_a_hard_boundary(
        #[case] other: [f64; 4],
        #[case] lhs_bounds: &[f64],
        #[case] rhs_bounds: &[f64],
        #[case] lhs: (f64, f64),
        #[case] rhs: (f64, f64),
    ) {
        assert_eq!(
            joined(&[other], 1000.0, (lhs_bounds, rhs_bounds)),
            (lhs, rhs)
        );
    }

    /// `SelectSharedRegion_PrefersTheLongerOfTwoJoinsThatOnlyFitApart`: the
    /// leading titles, the longer region, join whichever order the
    /// alignments came in.
    #[rstest::rstest]
    #[case::leading_first(true)]
    #[case::trailing_first(false)]
    fn the_longer_of_two_joins_that_only_fit_apart(#[case] leading_first: bool) {
        let leading = (TimeRange::new(0.0, 125.0), TimeRange::new(0.0, 125.0));
        let trailing = (TimeRange::new(265.0, 299.8), TimeRange::new(264.5, 299.3));
        let others = if leading_first {
            [leading, trailing]
        } else {
            [trailing, leading]
        };
        let lhs: Vec<TimeRange> = std::iter::once(TimeRange::new(130.0, 260.0))
            .chain(others.iter().map(|o| o.0))
            .collect();
        let rhs: Vec<TimeRange> = std::iter::once(TimeRange::new(131.0, 261.0))
            .chain(others.iter().map(|o| o.1))
            .collect();
        let (l, r) = credits_shared_region(&lhs, &rhs, 299.0, (&[], &[])).expect("a pair");
        assert_eq!(
            ((l.start, l.end), (r.start, r.end)),
            ((0.0, 260.0), (0.0, 261.0))
        );
    }

    /// No pair, no region.
    #[test]
    fn no_shared_region_without_a_pair() {
        assert_eq!(credits_shared_region(&[], &[], 1000.0, (&[], &[])), None);
    }
}
