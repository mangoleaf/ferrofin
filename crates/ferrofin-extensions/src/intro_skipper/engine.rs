//! The analysis engine — port of the plugin's `BaseItemAnalyzerTask`,
//! `QueueManager.VerifyQueueAsync`, `ChromaprintAnalyzer.AnalyzeMediaFiles`
//! and `TimeAdjustmentHelper` (intro-skipper `db09359`, with the 12.0 hash
//! model and the failure handling of PR 948, and `KeepExistingAnalysis` of
//! PR 1197).
//!
//! Per queued season: each item's per-mode state is read back from its stored
//! segments and its own analysis record (so an analysed episode is not
//! analysed again until the settings that shaped it change, and only that
//! change decides, or with `KeepExistingAnalysis` until the season's own
//! inputs change or a re-check is requested); a settled season can be reset
//! and analysed afresh; then every scanned mode runs its analyzer chain
//! (credits their credits pass, [`super::credits_pass`]), records the
//! episodes it analysed under the configuration and keep hashes (not those
//! whose analysis failed: the next pass analyses them again; a result it kept
//! keeps its record), and the season's segments are published. A scan that
//! times out where upstream lets it escape the analyzer ends the season's
//! pass, retried on the next one.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Utc};
use ferrofin_chromaprint::{
    AnalysisMode as PrintMode, CompareConfig, SAMPLE_DURATION, TimeRange, compare_episodes,
    search_inverted_index,
};
use ferrofin_model::entities_media::ChapterInfo;
use ferrofin_model::intro_skipper::{AnalysisMode as Mode, AnalyzerAction, SegmentSource};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::{
    self as intro_store, AnalysisRecord, KeepConfirmation, SeasonOverrides, SeasonState,
    StoredSegment,
};
use ferrofin_traits::tasks::{ScanCancel, TaskProgress};
use ferrofin_util::change_watch::Watch;
use futures_util::StreamExt as _;
use uuid::Uuid;

use super::audio_stream::AudioStreamSelection;
use super::config_hash::SeasonInputs;
use super::queue::{Category, Queue, QueuedEpisode};
use super::subtitle_analyzer::{FolderListings, SubtitleOutcome};
use super::{
    DetectSegmentsTask, IntroSkipperConfig, chapter_analyzer, config_hash, credits_combiner,
    preview_deriver, subtitle_analyzer,
};
use crate::ffmpeg::ProcessError;
use crate::ffmpeg::subtitles::{Languages, SubtitleStreamListing};
use crate::fingerprint::Fingerprinter;

/// One millisecond, the helpers' float tolerance (`TimeAdjustmentHelper.Epsilon`).
const EPSILON: f64 = 1e-3;
/// A recap card's minimum match length (`ChromaprintAnalyzer.RecapCardMinimumDuration`).
const RECAP_CARD_MINIMUM: f64 = 3.0;
/// A settled-season reanalysis needs at least this many episodes
/// (`SeasonReanalysisPlanner.MinimumEpisodes`).
const SETTLED_MINIMUM_EPISODES: usize = 3;
/// `PluginConfiguration.MaximumSettledSeasonDelayHours`.
const MAXIMUM_SETTLED_DELAY_HOURS: i32 = 87_600;
/// A consensus compares each episode with this many fingerprinted episodes
/// numbered after it (`ConsensusNeighborRadius`): a local window lets an
/// opening change mid-season without one theme ruling the season.
const CONSENSUS_NEIGHBOR_RADIUS: usize = 2;
/// Two of an episode's ranges join one group when they overlap by this share
/// of the longer (`ConsensusMinimumRangeOverlap`).
const CONSENSUS_MINIMUM_RANGE_OVERLAP: f64 = 0.8;
/// A group this share of the fingerprinted episodes holds qualifies below the
/// target (`ConsensusSupermajorityNumerator`/`Denominator`).
const CONSENSUS_SUPERMAJORITY: (usize, usize) = (3, 4);
/// The fewest episodes a consensus group has
/// (`MinimumSettledSeasonChromaprintConsensusEpisodes`, PR 1113).
const CONSENSUS_MINIMUM_EPISODES: usize = 2;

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
    pub(super) config_hash: String,
    /// The audio stream its fingerprints take, once probed this pass
    /// (`EpisodeProbeMemo`, PR 1090): every mode of the pass reads one
    /// probe, and a failed probe keeps nothing, so the next one probes again.
    pub audio_stream: OnceLock<AudioStreamSelection>,
    /// The item's chapters, read once by the season pass from the chapter
    /// source before any mode runs (`QueuedEpisode.Chapters`, fe9e4dc PR
    /// 1093); the analyzers read only these.
    pub(super) chapters: Vec<ChapterInfo>,
    /// Whether the pass has read them (`ChaptersSource` set).
    chapters_read: bool,
    /// What the subtitle analyzer left for the rest of the chain to settle,
    /// per mode (`SetSubtitleOutcome`).
    subtitle_outcomes: [SubtitleOutcome; 5],
    /// The embedded subtitle streams, listed once per pass for both modes
    /// (`EpisodeProbeMemo`); a failed listing is not kept.
    pub(super) subtitle_streams: Option<SubtitleStreamListing>,
    /// The modes where only what subtitle detection reads changed since the
    /// item was analysed (`MarkSubtitleOnlyReanalysis`): its result stands
    /// while subtitle detection alone runs again.
    subtitle_only: [bool; 5],
    /// The media file's version (`FileVersion`), read by the verification
    /// from the item's `DateModified`; `None` without one.
    pub(super) file_version: Option<i64>,
    /// [`Self::file_version`] combined with the sidecars subtitle detection
    /// reads (`SubtitleFileVersion`), read by the verification while Recap or
    /// Preview detects from subtitles; `None` otherwise.
    pub(super) subtitle_file_version: Option<i64>,
    /// A record shows the media file was replaced (`FileChanged`).
    pub(super) file_changed: bool,
    /// A record of the item carries no version, so the verification stamps
    /// it with [`Self::file_version`] (`FileVersionBackfill`).
    unversioned: bool,
    /// The settled modes the other chapter source recorded, each with its
    /// record's hash and the current one (`ChapterSourceChecks`): the season
    /// pass compares the two sources' chapters before any mode runs.
    chapter_source_checks: Vec<(Mode, String, String)>,
}

impl Item {
    pub(super) fn new(entry: QueuedEpisode) -> Self {
        Self {
            entry,
            states: [EpisodeState::NotAnalyzed; 5],
            config_hash: String::new(),
            audio_stream: OnceLock::new(),
            chapters: Vec::new(),
            chapters_read: false,
            subtitle_outcomes: [SubtitleOutcome::None; 5],
            subtitle_streams: None,
            subtitle_only: [false; 5],
            file_version: None,
            subtitle_file_version: None,
            file_changed: false,
            unversioned: false,
            chapter_source_checks: Vec::new(),
        }
    }

    /// `MarkSubtitleOnlyReanalysis`.
    pub(super) fn mark_subtitle_only(&mut self, mode: Mode) {
        if let Some(i) = slot(mode) {
            self.subtitle_only[i] = true;
        }
    }

    /// `NeedsSubtitleOnlyReanalysis`.
    pub(super) fn subtitle_only(&self, mode: Mode) -> bool {
        slot(mode).is_some_and(|i| self.subtitle_only[i])
    }

    /// `ClearSubtitleOnlyReanalysis`: the item runs the full chain.
    pub(super) fn clear_subtitle_only(&mut self, mode: Mode) {
        if let Some(i) = slot(mode) {
            self.subtitle_only[i] = false;
        }
    }

    /// `GetSubtitleOutcome`.
    pub(super) fn subtitle_outcome(&self, mode: Mode) -> SubtitleOutcome {
        slot(mode).map_or(SubtitleOutcome::None, |i| self.subtitle_outcomes[i])
    }

    /// `SetSubtitleOutcome`.
    pub(super) fn set_subtitle_outcome(&mut self, mode: Mode, outcome: SubtitleOutcome) {
        if let Some(i) = slot(mode) {
            self.subtitle_outcomes[i] = outcome;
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
    /// still, else it is left unrecorded.
    pub(super) fn failed(&mut self, mode: Mode, err: &ProcessError) {
        tracing::debug!(%err, item = self.entry.name, ?mode, "intro skipper: analysis failed; retried next pass");
        self.set(mode, EpisodeState::AnalysisFailed);
    }

    /// The hash the current mode is analysed under.
    pub(super) fn config_hash(&self) -> &str {
        &self.config_hash
    }

    /// `NeedsAnalysis`: neither analysed nor user-provided. Nor settled by
    /// the subtitle-only rerun ([`Self::subtitle_only`], `NoSegments` or
    /// failed): upstream runs the chain over the other items only
    /// (`conventionalItems`), so no analyzer of it takes this one.
    pub(super) fn needs_analysis(&self, mode: Mode) -> bool {
        let state = self.get(mode);
        let settled = matches!(state, EpisodeState::Analyzed | EpisodeState::UserProvided)
            || (self.subtitle_only(mode) && state != EpisodeState::NotAnalyzed);
        !settled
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
    /// `SubtitleAnalyzer` (`e5f447b` PR 1072).
    Subtitle,
    /// The chapter analyzer's recap black-frame fallback, on its own after
    /// the subtitle analyzer (`7a9b3b7` PR 1075).
    RecapBlackFrame,
    Chromaprint,
}

/// `RunAnalyzerChainAsync`'s first-wins chain for `mode`, every mode but
/// credits (the credits pass, `a3428a9` PR 958): the chapter analyzer first,
/// then the subtitle analyzer while it has items (`subtitles`), so a chapter
/// match outranks a subtitle one, then the recap black-frame fallback
/// (`recap_black_frames`), then the mode's own, with the season's action (or
/// `PreferChromaprint`) promoting one to the front.
fn analyzer_chain(
    mode: Mode,
    category: Category,
    ffmpeg_valid: bool,
    action: AnalyzerAction,
    (prefer_chromaprint, subtitles, recap_black_frames): (bool, bool, bool),
) -> Vec<Analyzer> {
    let mut chain = vec![Analyzer::Chapter];
    if subtitles {
        chain.push(Analyzer::Subtitle);
    }
    if mode == Mode::Recap && recap_black_frames {
        chain.push(Analyzer::RecapBlackFrame);
    }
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
                && state.is_none_or(|s| !settled_over(s, episode_ids))
        })
        .collect()
}

/// Whether the mode's last settled run covered exactly these episodes
/// (`SettledReanalysisEpisodeIds.SetEquals`).
fn settled_over(state: &SeasonState, episode_ids: &[Uuid]) -> bool {
    state.settled_episode_ids.len() == episode_ids.len()
        && episode_ids
            .iter()
            .all(|id| state.settled_episode_ids.contains(id))
}

/// Whether the mode's Chromaprint results need the local consensus
/// (`BaseItemAnalyzerTask`'s `useLocalConsensus`, PR 1099): the setting is on
/// and the mode is reanalysed for a settled season, now (`reset`) or still,
/// some episode of the season it settled over needing analysis again.
fn uses_consensus(
    c: &IntroSkipperConfig,
    mode: Mode,
    (settled_now, reset): (bool, &[Mode]),
    state: Option<&SeasonState>,
    items: &[Item],
) -> bool {
    let episode_ids: Vec<Uuid> = items.iter().map(|i| i.entry.episode_id).collect();
    c.use_settled_season_chromaprint_consensus
        && (reset.contains(&mode)
            || (settled_now
                && state.is_some_and(|s| settled_over(s, &episode_ids))
                && items.iter().any(|i| i.needs_analysis(mode))))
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
    /// No record of the mode carries a hash.
    NoStoredState,
    /// A record matches, but some items have none. Only the log reports it,
    /// for a mode with work left.
    NotRecorded,
}

/// One record's stored hashes against the season's current ones (12.0's
/// `QueueVerifier.Judge`, with `ModeCacheState`'s reason).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModeCheck {
    reason: Reason,
    action: AnalyzerAction,
    stored: String,
    expected: String,
    /// The keep hash a pass records with the mode (`ConfigHasher.Keep`).
    keep: String,
    /// Settled by `KeepExistingAnalysis` although the stored hash is not
    /// current (a kept result): the keep hash the record stands under, its
    /// own when it is current, or the one it is confirmed under when it has
    /// none yet.
    kept: Option<String>,
    /// The keep hash to confirm on the record, which settles the mode under
    /// another or none (`KeepConfirmations`).
    confirm: Option<String>,
    /// The current hash, when the stored one is what these settings give the
    /// other chapter source: the mode is settled until the season pass's
    /// chapter source check re-stamps it with this one or reopens it
    /// (`ChapterSourceCheck`, fe9e4dc PR 1093).
    source_check: Option<String>,
    /// The stored hash is the current one, or with Chromaprint available
    /// while the probe fails (`TryCurrent`).
    current: bool,
    /// A Recap or Preview hash that still has the current configuration in
    /// everything but the subtitle settings (`IsConventionalHashCurrent`).
    conventional_current: bool,
}

impl ModeCheck {
    /// Whether the record settles the mode: its hash is current (or the
    /// other chapter source's), or its result is kept.
    fn matches(&self) -> bool {
        self.reason == Reason::None
    }

    /// Only the subtitle settings changed (`RecordVerdict.SubtitleOnly`):
    /// the mode's items rerun subtitle detection alone.
    fn subtitle_only(&self) -> bool {
        !self.matches() && self.conventional_current
    }
}

/// `QueueVerifier.Judge` (PR 947/948) of one record (`None`: the episode has
/// none), with its kept results (PR 1197), under the season's `action`. A
/// record with an empty hash is no record. Chromaprint availability invalidates upward
/// only: gaining it reopens what settled without it, losing it does not
/// discard what it produced. With `KeepExistingAnalysis` on, a state whose
/// keep hash is current (or is, with Chromaprint available, while the probe
/// fails) settles too and keeps its hash, and so does one without a keep
/// hash, which is confirmed under the keep hash with Chromaprint available,
/// so it still holds once a failed probe recovers. Otherwise a hash these
/// settings give the other chapter source settles the mode too, flagged for
/// the chapter source check (`IsOtherSourceHash`, PR 1093), except under a
/// None action, which re-records at no cost; one recorded with Chromaprint
/// settles while it is unavailable, unchecked, since the chain could not
/// reproduce what a check would discard. `recheck` is the re-check request
/// the pass read.
fn check_mode(
    c: &IntroSkipperConfig,
    mode: Mode,
    (action, record): (AnalyzerAction, Option<&AnalysisRecord>),
    ffmpeg_valid: bool,
    (season, recheck): (&SeasonInputs, &str),
) -> ModeCheck {
    let stored = record
        .map(|r| r.config_hash.as_str())
        .filter(|hash| !hash.is_empty());
    let stored_keep = record.and_then(|r| r.keep_hash.as_deref());
    let keep_of = |available| config_hash::keep(mode, action, available, season, recheck);
    let keep = keep_of(ffmpeg_valid);
    let mut expected = config_hash::analysis(c, mode, action, ffmpeg_valid, season);
    // The keep hash of the hashes the stored one matched (`TryCurrent`).
    let mut matched_keep = (stored == Some(expected.as_str())).then(|| keep.clone());
    if matched_keep.is_none()
        && !ffmpeg_valid
        && let Some(stored) = stored
    {
        let with_chromaprint = config_hash::analysis(c, mode, action, true, season);
        if stored == with_chromaprint {
            matched_keep = Some(keep_of(true));
            expected = with_chromaprint;
        }
    }
    let current = matched_keep.is_some();
    let (kept, confirm) = match (stored, matched_keep) {
        (Some(_), Some(current_keep)) => (None, Some(current_keep)),
        (Some(_), None) if c.keep_existing_analysis => match stored_keep {
            None => {
                let available = keep_of(true);
                (Some(available.clone()), Some(available))
            }
            Some(stored_keep) => (
                (stored_keep == keep || (!ffmpeg_valid && stored_keep == keep_of(true)))
                    .then(|| stored_keep.to_owned()),
                None,
            ),
        },
        _ => (None, None),
    };
    let mut matches = current || kept.is_some();
    let mut source_check = None;
    if !matches
        && action != AnalyzerAction::None
        && let Some(stored) = stored
    {
        let other = IntroSkipperConfig {
            use_embedded_chapters_for_analysis: !c.use_embedded_chapters_for_analysis,
            ..c.clone()
        };
        if stored == config_hash::analysis(&other, mode, action, ffmpeg_valid, season) {
            matches = true;
            source_check = Some(expected.clone());
        } else if !ffmpeg_valid
            && stored == config_hash::analysis(&other, mode, action, true, season)
        {
            matches = true;
        }
    }
    let reason = match (stored, matches) {
        (None, _) => Reason::NoStoredState,
        (Some(_), false) => Reason::ConfigHashChanged,
        (Some(_), true) => Reason::None,
    };
    // With the same Chromaprint-availability fallback as the current hash.
    let conventional_of = |available| config_hash::conventional(c, mode, action, available, season);
    let conventional_current = matches!(mode, Mode::Recap | Mode::Preview)
        && stored.is_some_and(|stored| {
            config_hash::is_subtitle_only_hash_change(stored, &conventional_of(ffmpeg_valid))
                || (!ffmpeg_valid
                    && config_hash::is_subtitle_only_hash_change(stored, &conventional_of(true)))
        });
    ModeCheck {
        reason,
        action,
        stored: stored.unwrap_or_default().to_owned(),
        expected,
        keep,
        kept,
        confirm: confirm.filter(|confirm| stored_keep != Some(confirm.as_str())),
        source_check,
        current,
        conventional_current,
    }
}

/// `QueueVerifier`: the season's judge of its episodes' records
/// ([`check_mode`]). The hashes depend on the season's action and the mode,
/// not on the episode, so a record is judged once per mode and stored hashes.
struct Verifier<'a> {
    config: &'a IntroSkipperConfig,
    ffmpeg_valid: bool,
    season: (&'a SeasonInputs, &'a str),
    states: &'a HashMap<Mode, SeasonState>,
    judged: HashMap<Judged, ModeCheck>,
}

/// A record's mode and stored hashes (configuration, keep), as judged.
type Judged = (Mode, Option<(String, Option<String>)>);

impl Verifier<'_> {
    /// The judgement of `record`, the episode's of `mode`.
    fn judge(&mut self, mode: Mode, record: Option<&AnalysisRecord>) -> &ModeCheck {
        let (config, ffmpeg_valid, season) = (self.config, self.ffmpeg_valid, self.season);
        let action = self
            .states
            .get(&mode)
            .map_or(AnalyzerAction::Default, |s| s.action);
        let key = (
            mode,
            record.map(|r| (r.config_hash.clone(), r.keep_hash.clone())),
        );
        self.judged
            .entry(key)
            .or_insert_with(|| check_mode(config, mode, (action, record), ffmpeg_valid, season))
    }
}

/// `LogAnalysisReasons` (PR 925): why each mode of a verified season still
/// has episodes to analyse. Only a change means something moved under the
/// user, so only a replaced media file, a hash change (with both hashes) and
/// a changed sidecar (`sidecars_changed`) are logged at info; a first scan
/// or new episodes stay at debug. Opted-out specials and a mode whose action is
/// None are left out: their analysis is skipped, so the reason never comes
/// true.
fn log_reasons(
    items: &[Item],
    modes: &[Mode],
    (stored, sidecars_changed): (&HashMap<Mode, (String, bool)>, &HashSet<Mode>),
    verifier: &mut Verifier<'_>,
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
    let changed = items.iter().filter(|i| i.file_changed).count();
    if changed > 0 {
        tracing::info!(
            changed,
            total,
            series_name,
            season_number,
            %season_id,
            "intro skipper: re-analysing a season's items: media file changed since analysis"
        );
    }
    let ffmpeg_valid = verifier.ffmpeg_valid;
    for &mode in modes {
        let check = verifier.judge(mode, None);
        if check.action == AnalyzerAction::None {
            continue;
        }
        // What the analyzer chain will process: every item it admits. The
        // changed files were reported above.
        let pending = items
            .iter()
            .filter(|i| !i.file_changed && i.needs_analysis(mode))
            .count();
        if pending == 0
            || !items
                .iter()
                .any(|i| !i.file_changed && i.get(mode) == EpisodeState::NotAnalyzed)
        {
            continue;
        }
        let (reason, stored_hash) = match stored.get(&mode) {
            Some((hash, true)) => (Reason::ConfigHashChanged, hash.as_str()),
            Some((hash, false)) => (Reason::None, hash.as_str()),
            None => (Reason::NoStoredState, ""),
        };
        match reason {
            Reason::None if sidecars_changed.contains(&mode) => tracing::info!(
                ?mode,
                pending,
                total,
                series_name,
                season_number,
                %season_id,
                "intro skipper: queuing a season for analysis: subtitle files changed since analysis"
            ),
            Reason::ConfigHashChanged => tracing::info!(
                ?mode,
                pending,
                total,
                series_name,
                season_number,
                %season_id,
                stored_hash,
                expected_hash = check.expected,
                chromaprint_available =
                    if config_hash::carries_chromaprint_availability(mode) {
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

/// `QueueVerifier.Classify`'s per-mode states: a user-provided segment of a
/// mode always settles it; otherwise the episode's own record does when
/// [`Verifier::judge`] settles it (current, kept, or the other chapter
/// source's): `Analyzed` with a segment of the mode, whatever hash the
/// segment carries, `NoSegments` without. A settled record of the other
/// chapter source is flagged for the season pass's chapter source check; one
/// that changed only in its subtitle settings reruns subtitle detection alone.
fn derive_states(
    item: &mut Item,
    segments: &[StoredSegment],
    modes: &[Mode],
    records: &HashMap<(Uuid, Mode), AnalysisRecord>,
    verifier: &mut Verifier<'_>,
) {
    let id = item.entry.episode_id;
    for &mode in modes {
        let check = verifier.judge(mode, records.get(&(id, mode)));
        let of_mode: Vec<&StoredSegment> = segments.iter().filter(|s| s.mode == mode).collect();
        if of_mode.iter().any(|s| s.is_user_provided) {
            item.set(mode, EpisodeState::UserProvided);
        } else if check.matches() {
            let state = if of_mode.is_empty() {
                EpisodeState::NoSegments
            } else {
                EpisodeState::Analyzed
            };
            item.set(mode, state);
            if let Some(current) = &check.source_check {
                let checked = (mode, check.stored.clone(), current.clone());
                item.chapter_source_checks.push(checked);
            }
        }
        if check.subtitle_only() && item.get(mode) == EpisodeState::NotAnalyzed {
            item.mark_subtitle_only(mode);
        }
    }
}

/// `QueueVerifier.KeepConfirmations`: the records of the settled items
/// (`Analyzed` or `NoSegments`) judged under another keep hash, or none, by
/// mode and hashes.
fn keep_confirmations(
    items: &[Item],
    modes: &[Mode],
    records: &HashMap<(Uuid, Mode), AnalysisRecord>,
    verifier: &mut Verifier<'_>,
) -> Vec<KeepConfirmation> {
    let mut grouped: HashMap<(Mode, String, String), Vec<Uuid>> = HashMap::new();
    for item in items {
        let id = item.entry.episode_id;
        for &mode in modes {
            let settled = matches!(
                item.get(mode),
                EpisodeState::Analyzed | EpisodeState::NoSegments
            );
            let Some(record) = records.get(&(id, mode)).filter(|_| settled) else {
                continue;
            };
            if let Some(keep) = &verifier.judge(mode, Some(record)).confirm {
                let key = (mode, record.config_hash.clone(), keep.clone());
                grouped.entry(key).or_default().push(id);
            }
        }
    }
    grouped
        .into_iter()
        .map(
            |((mode, config_hash, keep_hash), item_ids)| KeepConfirmation {
                mode,
                config_hash,
                keep_hash,
                item_ids,
            },
        )
        .collect()
}

/// `QueueVerifier`'s `_storedHashByMode`, which the reason log quotes: per
/// mode, the first hash the records of the items whose file did not change
/// carry, replaced by the first one that does not settle its item, and
/// whether one did not.
fn stored_hashes(
    items: &[Item],
    modes: &[Mode],
    records: &HashMap<(Uuid, Mode), AnalysisRecord>,
    verifier: &mut Verifier<'_>,
) -> HashMap<Mode, (String, bool)> {
    let mut stored: HashMap<Mode, (String, bool)> = HashMap::new();
    for item in items.iter().filter(|i| !i.file_changed) {
        for &mode in modes {
            let Some(record) = records
                .get(&(item.entry.episode_id, mode))
                .filter(|r| !r.config_hash.is_empty())
            else {
                continue;
            };
            let mismatch = !verifier.judge(mode, Some(record)).matches();
            if stored.get(&mode).is_none_or(|(_, seen)| mismatch && !seen) {
                stored.insert(mode, (record.config_hash.clone(), mismatch));
            }
        }
    }
    stored
}

/// What `QueueVerifier.ClassifyFileVersion` found for one item.
#[derive(Debug, Default, PartialEq, Eq)]
struct FileVerdict {
    /// A record shows the media file was replaced (`FileChanged`): the item
    /// is reset, every mode analysed again.
    changed: bool,
    /// Records without a version, which take the media version
    /// (`FileVersionBackfill`).
    unversioned: bool,
    /// The Recap and Preview modes a sidecar change reopens for their full
    /// chain.
    reopened: Vec<Mode>,
    /// Those it reopens for subtitle detection alone.
    subtitle_only: Vec<Mode>,
}

/// `QueueVerifier.ClassifyFileVersion` (`d07e536` PR 977, `a83b385` PR
/// 1078): the item's file versions against every record it has, of a mode
/// the pass runs or not.
/// - A record of a mode that records the media version (every mode but a
///   Recap or Preview `detecting` from subtitles) shows a replaced file when
///   it carries another media version, except a Recap or Preview record
///   whose hash is not current: it may still carry the sidecar version a
///   subtitle-detecting pass recorded.
/// - A Recap or Preview record whose subtitle detection is active must carry
///   the item's sidecar version (`SubtitleFileVersion`, which carries the
///   media version). One that does not reopens its mode: for subtitle
///   detection alone when another record confirms the media version and the
///   record's hash has the current configuration in everything but the
///   subtitle settings, for its full chain otherwise.
/// - Neither exception can tell a sidecar change from a replaced file, so
///   without a record that confirms the media version, either one shows a
///   replaced file.
/// - A record without a version predates versioning and takes the media
///   version, unless the file changed.
///
/// Without a media version no record can show a replaced file, nothing is
/// stamped, and a sidecar mismatch only reopens its mode.
fn classify_file_versions(
    item: &Item,
    detecting: &[Mode],
    (records, verifier): (&HashMap<(Uuid, Mode), AnalysisRecord>, &mut Verifier<'_>),
) -> FileVerdict {
    let id = item.entry.episode_id;
    let media = item.file_version;
    let (mut unversioned, mut confirmed, mut ambiguous) = (false, false, false);
    let mut mismatches = Vec::new();
    for mode in Mode::ALL.into_iter().filter(|mode| slot(*mode).is_some()) {
        let Some(record) = records.get(&(id, mode)) else {
            continue;
        };
        let versioned = detecting.contains(&mode);
        match (record.file_version, media) {
            // A record without a version cannot have covered a sidecar.
            (None, _) if versioned && item.subtitle_file_version != media => {
                mismatches.push(mode);
            }
            (None, _) => unversioned = true,
            // The sidecar version carries the media version.
            (Some(recorded), _) if versioned => {
                if Some(recorded) == item.subtitle_file_version {
                    confirmed = true;
                } else {
                    mismatches.push(mode);
                }
            }
            (Some(recorded), Some(media)) if recorded == media => confirmed = true,
            (Some(_), Some(_)) => {
                if !matches!(mode, Mode::Recap | Mode::Preview)
                    || verifier.judge(mode, Some(record)).current
                {
                    return FileVerdict {
                        changed: true,
                        ..FileVerdict::default()
                    };
                }
                ambiguous = true;
            }
            (Some(_), None) => {}
        }
    }
    if media.is_some() && !confirmed && (ambiguous || !mismatches.is_empty()) {
        return FileVerdict {
            changed: true,
            ..FileVerdict::default()
        };
    }
    let (subtitle_only, reopened) = mismatches.into_iter().partition(|mode| {
        confirmed
            && verifier
                .judge(*mode, records.get(&(id, *mode)))
                .conventional_current
    });
    FileVerdict {
        changed: false,
        unversioned: unversioned && media.is_some(),
        reopened,
        subtitle_only,
    }
}

/// `Classify`'s use of the verdict for the pass's `modes`: a replaced file or
/// a reopened mode is analysed again, unless a user's segment holds the
/// mode; a subtitle-only one reruns subtitle detection alone.
fn apply_file_verdict(item: &mut Item, modes: &[Mode], verdict: &FileVerdict) {
    item.file_changed = verdict.changed;
    item.unversioned = verdict.unversioned;
    for &mode in modes {
        let reopen = verdict.changed
            || verdict.reopened.contains(&mode)
            || verdict.subtitle_only.contains(&mode);
        if !reopen || item.get(mode) == EpisodeState::UserProvided {
            continue;
        }
        item.set(mode, EpisodeState::NotAnalyzed);
        if verdict.subtitle_only.contains(&mode) {
            item.mark_subtitle_only(mode);
        } else {
            item.clear_subtitle_only(mode);
        }
    }
}

/// The season's hash inputs as `AnalyzeSeasonAsync` sets them on its
/// episodes: its overrides, and its preview choice — stored, or before the
/// preview-setting migration the removed plugin-wide switch's for a season
/// with an anime episode (`LegacyPreviewFromCreditsEnd`, PR 1180).
fn season_inputs(
    overrides: &SeasonOverrides,
    entries: &[QueuedEpisode],
    c: &IntroSkipperConfig,
) -> SeasonInputs {
    SeasonInputs {
        analysis_percent: overrides.analysis_percent,
        analysis_length_limit: overrides.analysis_length_limit,
        preview_from_credits_end: overrides.preview_from_credits_end.unwrap_or_else(|| {
            c.anime_preview_from_credits_end
                && entries.iter().any(|e| e.category == Category::AnimeEpisode)
        }),
        subtitle_recap_detection: overrides.subtitle_recap_detection,
        subtitle_preview_detection: overrides.subtitle_preview_detection,
    }
}

/// How many of the `episodes` (id, runtime) have a tail after their last
/// automatic credits segment of at least the derived preview minimum
/// (`AnimePreviewDeriver.MinimumDuration`) and at most
/// `MaximumPreviewDuration` — the count
/// `RefreshPreviewFromCreditsEndRecommendationAsync` recommends on.
fn recurring_preview_tails(
    episodes: &[(Uuid, f64)],
    segments: &HashMap<Uuid, Vec<StoredSegment>>,
    c: &IntroSkipperConfig,
) -> usize {
    let minimum = f64::from(preview_deriver::minimum_duration(
        c.minimum_preview_duration,
    ));
    let maximum = f64::from(c.maximum_preview_duration);
    episodes
        .iter()
        .filter(|(id, duration)| {
            let last_credits_end = segments
                .get(id)
                .into_iter()
                .flatten()
                .filter(|s| s.mode == Mode::Credits && !s.is_user_provided)
                .map(|s| s.end)
                .reduce(f64::max);
            *duration > 0.0
                && last_credits_end
                    .is_some_and(|end| (minimum..=maximum).contains(&(duration - end)))
        })
        .count()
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
/// `MinimumCreditsDuration` for credits (`52daa3a`), otherwise
/// `MinimumIntroDuration`). `None` when nothing can match: upstream rejects a
/// point whose differing bits exceed `MaximumFingerprintPointDifferences`, so
/// a negative one rejects all.
fn compare_config(c: &IntroSkipperConfig, mode: Mode) -> Option<CompareConfig> {
    Some(CompareConfig {
        inverted_index_shift: c.inverted_index_shift,
        max_bit_diff: u32::try_from(c.maximum_fingerprint_point_differences).ok()?,
        max_time_skip: c.maximum_time_skip,
        min_region_duration: match mode {
            Mode::Recap => RECAP_CARD_MINIMUM,
            Mode::Credits => f64::from(c.minimum_credits_duration),
            _ => f64::from(c.minimum_intro_duration),
        },
        max_intro_duration: f64::from(c.maximum_intro_duration),
    })
}

/// Whether a comparison found no region, or one longer than the mode's
/// maximum. A real region discarded for its length is logged, so an overlong
/// opening is not taken for a failed match (PR 1048).
fn rejected(
    mode: Mode,
    items: &[Item],
    (lhs, rhs): (usize, usize),
    region: TimeRange,
    maximum: f64,
) -> bool {
    if region.end <= 0.0 {
        return true;
    }
    let too_long = region.duration() > maximum;
    if too_long {
        tracing::debug!(
            ?mode,
            item_id = %items[rhs].entry.episode_id,
            compared_with = %items[lhs].entry.episode_id,
            duration = region.duration(),
            maximum,
            "intro skipper: discarding the shared region: it exceeds the maximum"
        );
    }
    too_long
}

/// `TimeAdjustmentHelper.IsWithinStartSnapThreshold`: a start this close to
/// the episode start snaps to 0.
fn snaps_to_start(start: f64, end_snap_threshold: f64) -> bool {
    start <= end_snap_threshold + EPSILON
}

/// `ChromaprintAnalyzer.IsBetterCandidate` (PR 955): whether a region found
/// in a later pair replaces the one kept for the episode. Longer wins, except
/// in an anchored recap: its candidates share their end, so one whose start
/// survives the start snap holds the sting after a cold open, and beats one
/// that snaps to 0:00 however long that is.
fn is_better(candidate: TimeRange, saved: TimeRange, mode: Mode, c: &IntroSkipperConfig) -> bool {
    if mode == Mode::Recap && c.anchor_recap_to_cold_open {
        let snaps = snaps_to_start(candidate.start, c.end_snap_threshold);
        if snaps != snaps_to_start(saved.start, c.end_snap_threshold) {
            return !snaps;
        }
    }
    candidate.duration() > saved.duration()
}

/// Keeps each found region that beats the one kept for its item.
fn keep_better(
    found: &mut HashMap<usize, TimeRange>,
    pair: [(usize, TimeRange); 2],
    mode: Mode,
    c: &IntroSkipperConfig,
) {
    for (index, range) in pair {
        if found
            .get(&index)
            .is_none_or(|kept| is_better(range, *kept, mode, c))
        {
            found.insert(index, range);
        }
    }
}

/// How many episodes, the ones numbered nearest, a credits candidate that
/// leaves no room for a derived preview is compared with again
/// (`PreviewVotePartners`), and how many of them must share its credits audio
/// for their ends to outvote it (`PreviewVoteMinimum`).
const PREVIEW_VOTE_PARTNERS: usize = 8;
const PREVIEW_VOTE_MINIMUM: usize = 3;

/// `ChromaprintCandidates`: each compared item's shared region, in file
/// seconds and in the order the items left the queue; the items still
/// needing analysis whose print failed; and the items whose credits the
/// shared-preview vote shortened (`PreviewBoundaryChanges`).
#[derive(Debug, Default)]
pub(super) struct ChromaprintMatches {
    pub found: Vec<(usize, TimeRange)>,
    pub failures: HashSet<usize>,
    pub preview_boundaries: HashSet<usize>,
}

/// One episode of the shared-preview vote: its item index and number, its
/// print, its maximum credits duration, where its print starts in the file,
/// where its credits window ends and its hard boundaries on its print's
/// clock.
struct VoteEpisode {
    index: usize,
    number: i64,
    print: Arc<Vec<u32>>,
    maximum: f64,
    offset: f64,
    window_end: f64,
    bounds: Vec<f64>,
}

/// Runs `compare` on the blocking pool, where dropping this future (a stopped
/// pass, the shutdown) does not end it but cancels the token it is given. It
/// checks that before each episode pair, as `ChromaprintAnalyzer` does. What it
/// returns then is partial, and dropped with this future.
async fn compare_on_blocking_pool<T: Send + 'static>(
    compare: impl FnOnce(&ScanCancel) -> T + Send + 'static,
) -> Result<T, ServiceError> {
    struct CancelOnDrop(ScanCancel);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let stop = CancelOnDrop(ScanCancel::new());
    let stopped = stop.0.clone();
    tokio::task::spawn_blocking(move || compare(&stopped))
        .await
        .map_err(|e| ServiceError::backend(e.to_string()))
}

/// `ChromaprintAnalyzer.EndBeforeSharedPreviews` (PR 1180): in a season that
/// derives previews from the credits end, a credits candidate whose tail is
/// under `minimum_tail` is compared again with up to
/// [`PREVIEW_VOTE_PARTNERS`] episodes numbered nearest to it. Within a story
/// arc consecutive episodes can close on the same next-episode preview
/// music, so their pair matches the ending and the preview as one region to
/// the end of the file, while the rest of the season shares only the ending.
/// Each partner whose match overlaps the candidate by at least
/// `minimum_credits` votes with its match's end; with
/// [`PREVIEW_VOTE_MINIMUM`] votes the candidate ends at the latest end a
/// strict majority reach, when that leaves a tail between `minimum_tail` and
/// `maximum_preview` and at least `minimum_credits` of credits. Only the
/// prints already made are compared, and no pair once `stop` is cancelled. The
/// items whose candidate moved.
fn end_before_shared_previews(
    episodes: &[VoteEpisode],
    candidates: &mut HashMap<usize, TimeRange>,
    (minimum_tail, minimum_credits, maximum_preview): (f64, f64, f64),
    (print, cmp): (PrintMode, &CompareConfig),
    stop: &ScanCancel,
) -> HashSet<usize> {
    let usable: Vec<&VoteEpisode> = episodes.iter().filter(|e| !e.print.is_empty()).collect();
    let mut changed = HashSet::new();
    for episode in &usable {
        let Some(candidate) = candidates.get(&episode.index).copied() else {
            continue;
        };
        if episode.window_end - candidate.end >= minimum_tail {
            continue;
        }
        let mut partners: Vec<&&VoteEpisode> =
            usable.iter().filter(|p| p.index != episode.index).collect();
        partners.sort_by_key(|p| ((p.number - episode.number).abs(), p.number));
        let mut ends: Vec<f64> = partners
            .iter()
            .take(PREVIEW_VOTE_PARTNERS)
            .take_while(|_| !stop.is_cancelled())
            .filter_map(|partner| {
                let bounds = (&episode.bounds[..], &partner.bounds[..]);
                let (shared, _) =
                    compare_prints(&episode.print, &partner.print, (print, cmp), bounds);
                let shared = shared.filter(|m| m.end - m.start <= episode.maximum)?;
                let (start, end) = (shared.start + episode.offset, shared.end + episode.offset);
                (end.min(candidate.end) - start.max(candidate.start) >= minimum_credits)
                    .then_some(end)
            })
            .collect();
        if ends.len() < PREVIEW_VOTE_MINIMUM {
            continue;
        }
        // Latest first: the end at n/2 is reached by n/2 + 1 votes.
        ends.sort_by(|a, b| b.total_cmp(a));
        let majority = ends[ends.len() / 2];
        let tail = episode.window_end - majority;
        if tail >= minimum_tail
            && tail <= maximum_preview
            && majority - candidate.start >= minimum_credits
        {
            tracing::debug!(
                shared_end = candidate.end,
                end = majority,
                votes = ends.len(),
                "intro skipper: credits end where most neighbours end their match; the rest is a preview only some share"
            );
            candidates.insert(episode.index, TimeRange::new(candidate.start, majority));
            changed.insert(episode.index);
        }
    }
    changed
}

/// [`end_before_shared_previews`] over the compared items, off the async
/// workers: the candidates, some shortened, and the items it shortened.
async fn vote_shared_previews(
    items: &[Item],
    (queue, prints, boundaries): (&[usize], &Prints, &HashMap<usize, Vec<f64>>),
    mut found: HashMap<usize, TimeRange>,
    (print, cmp): (PrintMode, CompareConfig),
    config: &IntroSkipperConfig,
) -> Result<(HashMap<usize, TimeRange>, HashSet<usize>), ServiceError> {
    let episodes: Vec<VoteEpisode> = queue
        .iter()
        .map(|&index| {
            let item = &items[index];
            VoteEpisode {
                index,
                number: item.entry.episode_number,
                print: Arc::clone(&prints[&index]),
                maximum: maximum_duration(&item.entry, Mode::Credits, config),
                offset: item.entry.credits_fingerprint_start,
                window_end: item.fingerprint_range(Mode::Credits).map_or(0.0, |r| r.1),
                bounds: boundaries.get(&index).cloned().unwrap_or_default(),
            }
        })
        .collect();
    let limits = (
        f64::from(preview_deriver::minimum_duration(
            config.minimum_preview_duration,
        )),
        f64::from(config.minimum_credits_duration),
        f64::from(config.maximum_preview_duration),
    );
    compare_on_blocking_pool(move |stop| {
        let changed =
            end_before_shared_previews(&episodes, &mut found, limits, (print, &cmp), stop);
        (found, changed)
    })
    .await
}

/// One compared episode of a consensus: its item index, number and id (the
/// order), its print, its mode's maximum, where its print starts in the file
/// (the credits window) and its hard boundaries on its print's clock.
struct ConsensusEpisode {
    index: usize,
    number: i64,
    id: Uuid,
    print: Arc<Vec<u32>>,
    maximum: f64,
    offset: f64,
    bounds: Vec<f64>,
}

/// The compared items' prints, by item index.
type Prints = HashMap<usize, Arc<Vec<u32>>>;

/// An episode's range in whole seconds (`ConsensusRangeKey`, C#'s
/// `MidpointRounding.AwayFromZero`, as `f64::round`).
type RangeKey = (usize, i64, i64);

#[allow(clippy::cast_possible_truncation)] // whole seconds of a media file
fn range_key(index: usize, range: TimeRange) -> RangeKey {
    (index, range.start.round() as i64, range.end.round() as i64)
}

/// `ConfirmLocalConsensus` (PR 1099, with PR 1113's minimum): keeps a
/// season comparison's candidate only when its range belongs to a local
/// group of matches across enough distinct episodes. Each fingerprinted
/// episode, in episode order, is compared with the next
/// [`CONSENSUS_NEIGHBOR_RADIUS`]; a pair whose two regions are valid joins
/// them, and an episode's ranges that overlap by
/// [`CONSENSUS_MINIMUM_RANGE_OVERLAP`] of the longer join too. A group needs
/// `target` episodes (at most the fingerprinted ones); comparably large
/// groups (half the largest) lower it to the smallest of them, a group of
/// three quarters of the episodes qualifies at its size, and no group of one
/// episode does. Returns the confirmed candidates and that minimum. No pair is
/// compared once `stop` is cancelled.
fn confirm_local_consensus(
    episodes: &[ConsensusEpisode],
    candidates: &HashMap<usize, TimeRange>,
    target: usize,
    print: PrintMode,
    cmp: &CompareConfig,
    stop: &ScanCancel,
) -> (HashMap<usize, TimeRange>, usize) {
    if candidates.is_empty() {
        return (HashMap::new(), 0);
    }
    let mut ordered: Vec<&ConsensusEpisode> =
        episodes.iter().filter(|e| !e.print.is_empty()).collect();
    ordered.sort_by(|a, b| a.number.cmp(&b.number).then(a.id.cmp(&b.id)));
    let maximum_group = target.min(ordered.len());

    let mut local: HashMap<RangeKey, TimeRange> = HashMap::new();
    let mut neighbours: HashMap<RangeKey, HashSet<RangeKey>> = HashMap::new();
    let keep = |local: &mut HashMap<RangeKey, TimeRange>, index: usize, range: TimeRange| {
        let kept = local.entry(range_key(index, range)).or_insert(range);
        if range.duration() > kept.duration() {
            *kept = range;
        }
    };
    let join = |neighbours: &mut HashMap<RangeKey, HashSet<RangeKey>>, a: RangeKey, b: RangeKey| {
        neighbours.entry(a).or_default().insert(b);
        neighbours.entry(b).or_default().insert(a);
    };
    for (position, left) in ordered.iter().enumerate() {
        for right in ordered
            .iter()
            .skip(position + 1)
            .take(CONSENSUS_NEIGHBOR_RADIUS)
            .take_while(|_| !stop.is_cancelled())
        {
            let bounds = (&left.bounds[..], &right.bounds[..]);
            let (l, r) = compare_prints(&left.print, &right.print, (print, cmp), bounds);
            let valid = |range: Option<TimeRange>, e: &ConsensusEpisode| {
                range
                    .filter(|x| x.end > 0.0 && x.duration() <= e.maximum)
                    .map(|x| TimeRange::new(x.start + e.offset, x.end + e.offset))
            };
            let (l, r) = (valid(l, left), valid(r, right));
            if let Some(range) = l {
                keep(&mut local, left.index, range);
            }
            if let Some(range) = r {
                keep(&mut local, right.index, range);
            }
            if let (Some(l), Some(r)) = (l, r) {
                join(
                    &mut neighbours,
                    range_key(left.index, l),
                    range_key(right.index, r),
                );
            }
        }
    }
    // The consensus confirms the season's own picks: it adds no range a
    // pair found that the season comparison did not choose.
    for (&index, &range) in candidates {
        keep(&mut local, index, range);
    }
    // Pairs find slightly different ends for one opening; an episode's
    // ranges that mostly overlap are one, so a longer cold open does not
    // borrow the support of a shorter intro that starts with it.
    let mut by_episode: HashMap<usize, Vec<(RangeKey, TimeRange)>> = HashMap::new();
    for (&key, &range) in &local {
        by_episode.entry(key.0).or_default().push((key, range));
    }
    for ranges in by_episode.values() {
        for (i, &(a, left)) in ranges.iter().enumerate() {
            for &(b, right) in &ranges[i + 1..] {
                let overlap = (left.end.min(right.end) - left.start.max(right.start)).max(0.0);
                let longer = left.duration().max(right.duration());
                if longer > 0.0 && overlap / longer >= CONSENSUS_MINIMUM_RANGE_OVERLAP {
                    join(&mut neighbours, a, b);
                }
            }
        }
    }

    let groups = connected_groups(&neighbours);
    let episodes_in = |group: &[RangeKey]| group.iter().map(|k| k.0).collect::<HashSet<_>>().len();
    let sizes: Vec<usize> = groups.iter().map(|g| episodes_in(g)).collect();
    let minimum = group_minimum(&sizes, maximum_group, ordered.len());
    let supported: HashSet<RangeKey> = groups
        .iter()
        .zip(&sizes)
        .filter(|(_, size)| **size >= minimum)
        .flat_map(|(group, _)| group.iter().copied())
        .collect();
    let confirmed = candidates
        .iter()
        .filter(|&(&index, &range)| supported.contains(&range_key(index, range)))
        .map(|(&index, &range)| (index, range))
        .collect();
    (confirmed, minimum)
}

/// The connected groups of ranges the consensus joined.
fn connected_groups(neighbours: &HashMap<RangeKey, HashSet<RangeKey>>) -> Vec<Vec<RangeKey>> {
    let mut groups = Vec::new();
    let mut visited = HashSet::new();
    for &start in neighbours.keys() {
        if !visited.insert(start) {
            continue;
        }
        let mut group = Vec::new();
        let mut pending = vec![start];
        while let Some(key) = pending.pop() {
            group.push(key);
            for &next in &neighbours[&key] {
                if visited.insert(next) {
                    pending.push(next);
                }
            }
        }
        groups.push(group);
    }
    groups
}

/// The episodes a consensus group needs, from the groups' sizes in episodes:
/// `maximum_group`, lowered to the smallest of several comparable groups
/// (half the largest or more) and to a group holding three quarters of the
/// `usable` episodes, and never under [`CONSENSUS_MINIMUM_EPISODES`].
fn group_minimum(sizes: &[usize], maximum_group: usize, usable: usize) -> usize {
    let largest = sizes.iter().copied().max().unwrap_or(0);
    let comparable: Vec<usize> = sizes
        .iter()
        .copied()
        .filter(|&n| n * 2 >= largest)
        .collect();
    let mut minimum = match comparable.iter().min() {
        Some(&smallest) if comparable.len() > 1 => maximum_group.min(smallest),
        _ => maximum_group,
    };
    let (numerator, denominator) = CONSENSUS_SUPERMAJORITY;
    if largest >= (usable * numerator).div_ceil(denominator) {
        minimum = minimum.min(largest);
    }
    minimum.max(CONSENSUS_MINIMUM_EPISODES)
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
    let (lhs_ranges, rhs_ranges) = search_inverted_index(lhs, rhs, PrintMode::Credits, cmp);
    let maximum = lhs.len().min(rhs.len()) as f64 * SAMPLE_DURATION - 1.0;
    credits_shared_region(&lhs_ranges, &rhs_ranges, maximum, boundaries)
        .map_or((None, None), |(l, r)| (Some(l), Some(r)))
}

/// `CompareEpisodes`: credits through [`compare_credits`], told the two
/// prints' hard boundaries, the other modes through the crate's
/// [`compare_episodes`]. The season comparison, the shared-preview vote and
/// the consensus all compare this way, as upstream's all call it.
fn compare_prints(
    lhs: &[u32],
    rhs: &[u32],
    (print, cmp): (PrintMode, &CompareConfig),
    boundaries: (&[f64], &[f64]),
) -> (Option<TimeRange>, Option<TimeRange>) {
    if print == PrintMode::Credits {
        compare_credits(lhs, rhs, cmp, boundaries)
    } else {
        compare_episodes(lhs, rhs, print, cmp)
    }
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
/// near the episode start to 0, else move it to the nearest chapter; then
/// apply the mode's start offset, to a snapped start only for Credits or with
/// `IncludeIntroStartOffsetWhenSnapping`; snap an end near the episode end to
/// it (less `CreditsEndOffset` with `IncludeCreditsEndOffsetWhenSnapping`),
/// else move it to the nearest chapter and apply the mode's end offset.
/// Introduction takes the intro offsets, Credits the credits ones, the other
/// modes none (intro-skipper `e1c9d80`, `148e6f6`). An end not snapped comes
/// with the window silence and keyframe snapping then search (see
/// [`DetectSegmentsTask::adjust_intro_times`]). A start not before the end
/// leaves no segment.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Adjusted {
    start: f64,
    end: f64,
    window: Option<(f64, f64)>,
}

/// The mode's playback offsets, `(start, end)`: the intro ones for
/// Introduction, the credits ones for Credits, none otherwise.
pub(super) fn playback_offsets(c: &IntroSkipperConfig, mode: Mode) -> (f64, f64) {
    match mode {
        Mode::Introduction => (
            f64::from(c.intro_start_offset),
            f64::from(c.intro_end_offset),
        ),
        Mode::Credits => (c.credits_start_offset, c.credits_end_offset),
        _ => (0.0, 0.0),
    }
}

fn adjust_times(
    c: &IntroSkipperConfig,
    mode: Mode,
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
    let (start_offset, end_offset) = playback_offsets(c, mode);
    let snap_to_start = start < 0.0 || snaps_to_start(start, c.end_snap_threshold);
    let mut adjusted_start = if snap_to_start {
        0.0
    } else if chapters.is_empty() {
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
    if !snap_to_start
        || mode == Mode::Credits
        || (mode == Mode::Introduction && c.include_intro_start_offset_when_snapping)
    {
        adjusted_start = (adjusted_start + start_offset).clamp(0.0, duration.max(0.0));
    }
    if end >= duration - c.end_snap_threshold - EPSILON {
        let end = if mode == Mode::Credits && c.include_credits_end_offset_when_snapping {
            (duration - end_offset).clamp(0.0, duration.max(0.0))
        } else {
            duration
        };
        return Adjusted {
            start: adjusted_start,
            end,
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
    let adjusted_end = (moved - end_offset).clamp(0.0, duration.max(0.0));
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

/// `SameChapters`: start and name are all the analyzers read from a chapter.
fn same_chapters(first: &[ChapterInfo], second: &[ChapterInfo]) -> bool {
    first.len() == second.len()
        && first
            .iter()
            .zip(second)
            .all(|(a, b)| a.start_position_ticks == b.start_position_ticks && a.name == b.name)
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
    /// time; how many items were newly analysed, and how many seasons failed.
    /// A season that fails is logged and skipped, and the pass goes on to the
    /// others (`TryAnalyzeSeasonAsync`, PR 1028); a scoped pass then fails
    /// itself (PR 1111).
    ///
    /// The queue is taken whole and filtered in place, so the pass holds one
    /// copy of it, which shrinks as each season's task ends. `recheck` is the
    /// re-check request, read before `config` (see [`Self::recheck_request`]).
    pub(super) async fn analyze_queue(
        &self,
        mut seasons: Queue,
        config: &IntroSkipperConfig,
        recheck: &str,
        progress: &TaskProgress,
    ) -> (usize, usize) {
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
            return (0, 0);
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
                    (config, recheck),
                    &modes,
                    (progress, &processed, total),
                )
            })
            .buffer_unordered(parallelism)
            .fold((0, 0), |(sum, failed), (n, ok)| async move {
                (sum + n, failed + usize::from(!ok))
            })
            .await
    }

    /// One season of `AnalyzeItemsAsync` (`TryAnalyzeSeasonAsync`): how many
    /// items it newly analysed, and whether it did not fail. The season's
    /// whole share of the progress is reported however it ends.
    async fn analyze_season_queue(
        &self,
        season_id: Uuid,
        entries: Vec<QueuedEpisode>,
        (config, recheck): (&IntroSkipperConfig, &str),
        modes: &[Mode],
        (progress, processed, total): (&TaskProgress, &AtomicUsize, usize),
    ) -> (usize, bool) {
        let share = entries.len() * modes.len();
        let (series, season) = entries.first().map_or_else(Default::default, |e| {
            (e.series_name.clone(), e.season_number)
        });
        // Before the season's state is read: a changed file's prune while
        // this runs is applied again after, or the old file's analysis this
        // stores would stand for the new file (gl-1694).
        let mut watches = Vec::with_capacity(entries.len());
        for entry in &entries {
            watches.push(self.runtime.analyses.watch(entry.episode_id).await);
        }
        // The season's pass probes each file's video stream once; what it
        // stores for a file that changes meanwhile is forgotten below.
        let analyzed = crate::ffmpeg::probing_once(self.analyze_season_items(
            season_id,
            entries,
            (config, recheck),
            modes,
        ))
        .await;
        // shortcut: a pass dropped here (a stop it did not answer, shutdown)
        // keeps what it stored after a prune; run this from a drop guard if
        // that shows up.
        self.forget_changed(watches).await;
        let done = processed.fetch_add(share, Ordering::Relaxed) + share;
        #[allow(clippy::cast_precision_loss)]
        progress.report(100.0 * done as f64 / total.max(1) as f64);
        match analyzed {
            Ok(analyzed) => (analyzed, true),
            Err(err) => {
                tracing::error!(%err, series, season, key = %season_id, "intro skipper: failed to analyze the season; skipping it this pass");
                (0, false)
            }
        }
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

    /// `AnalyzeSeasonAsync`: one season's verification, settled reanalysis,
    /// chapter read and modes; how many items it newly analysed. An error
    /// fails the season (after what it already stored is published); a scan
    /// that times out only ends it (upstream catches `TimeoutException`).
    #[allow(clippy::too_many_lines)] // upstream's `AnalyzeSeasonAsync`, step by step
    async fn analyze_season_items(
        &self,
        season_id: Uuid,
        entries: Vec<QueuedEpisode>,
        (config, recheck): (&IntroSkipperConfig, &str),
        modes: &[Mode],
    ) -> Result<usize, ServiceError> {
        let failed =
            |what: &str, err: ServiceError| ServiceError::backend(format!("{what}: {err}"));
        let fingerprinter = self.fingerprinter.as_deref();
        let ffmpeg_valid = fingerprinter.is_some();
        let states = self
            .actions
            .season_states(season_id)
            .await
            .map_err(|err| failed("could not read the season state", err))?;
        let overrides = self
            .actions
            .analysis_overrides(season_id)
            .await
            .map_err(|err| failed("could not read the season's overrides", err))?;
        let season = season_inputs(&overrides, &entries, config);
        // The recommendation reads every episode the season resolved to,
        // verified or not, as upstream's `season.Episodes`.
        let resolved: Vec<(Uuid, f64)> =
            entries.iter().map(|e| (e.episode_id, e.duration)).collect();
        let recommended = overrides.preview_from_credits_end_recommended;
        let zero_opted_out = entries
            .first()
            .is_some_and(|e| season_zero_opted_out(e, config));
        let (mut items, confirmations) = self
            .verify_queue(
                entries,
                modes,
                &states,
                config,
                ffmpeg_valid,
                (&season, recheck),
            )
            .await
            .map_err(|err| failed("could not verify the season's items", err))?;
        self.backfill_file_versions(&items)
            .await
            .map_err(|err| failed("could not stamp the season's file versions", err))?;
        // A replaced file's analysis goes (`DeleteForItemsAsync`,
        // `ResetItemsForReanalysisAsync`): its caches first, then its
        // automatic segments and records; a user's segments and what a user
        // deleted stay, and every mode analyses it again.
        let changed: Vec<Uuid> = (items.iter())
            .filter(|i| i.file_changed)
            .map(|i| i.entry.episode_id)
            .collect();
        if !changed.is_empty() {
            self.erase_cache_files(Some(&changed), None)
                .await
                .map_err(|err| failed("could not delete a changed file's caches", err))?;
            self.actions
                .forget_items(&changed, false, false)
                .await
                .map_err(|err| failed("could not reset a changed file's analysis", err))?;
        }
        // `ShouldCreateCreditsDerivedPreview` (PR 1112).
        let derives_previews = config.scan_preview && season.preview_from_credits_end;
        let ids: Vec<Uuid> = items.iter().map(|i| i.entry.episode_id).collect();
        // A season that creates no derived previews loses the ones it has,
        // even with nothing to analyse (`fe9ada2`), and a Preview pass of
        // this one analyses those episodes again.
        let mut update = !changed.is_empty();
        if !derives_previews {
            let cleared = self
                .actions
                .clear_derived_previews(&ids)
                .await
                .map_err(|err| failed("could not clear the season's derived previews", err))?;
            update |= !cleared.is_empty();
            if config.scan_preview && modes.contains(&Mode::Preview) {
                for item in &mut items {
                    if cleared.contains(&item.entry.episode_id)
                        && item.get(Mode::Preview) != EpisodeState::UserProvided
                    {
                        item.set(Mode::Preview, EpisodeState::NotAnalyzed);
                    }
                }
            }
        }
        if items.is_empty() {
            self.recommend_previews(season_id, (&resolved, recommended), config)
                .await;
            return Ok(0);
        }
        // `ConfirmKeepHashesAsync`: the records the verification settled
        // under another keep hash, or none, carry the current one from now
        // on. A failure fails the season, as upstream's throw does, so the
        // next pass judges it again.
        self.actions
            .confirm_keep_hashes(&confirmations)
            .await
            .map_err(|err| failed("could not confirm the season's analysis", err))?;
        for item in &mut items {
            super::queue::season_intro_window(&mut item.entry, &season, config);
        }
        // A settled season is analysed again from scratch, so segments first
        // derived from part of it are recomputed against all of it (from the
        // cached fingerprints: only the comparison re-runs).
        let mut settled = Vec::new();
        let settled_now = is_settled(&items, config, Utc::now());
        if settled_now {
            settled = settle_modes(&states, &ids, modes, ffmpeg_valid);
            if !settled.is_empty() {
                // A Credits reset never reopens Preview (`c0ce71d`): the
                // derive after the credits retires a derived preview they no
                // longer give.
                let reset = settled.clone();
                // `GetSubtitleModesToPreserve`: a reset mode detecting from
                // subtitles in the season, under an action other than None,
                // keeps its subtitle rows until the subtitle analyzer settles
                // each episode.
                let subtitle_modes: Vec<Mode> = (reset.iter().copied())
                    .filter(|&mode| {
                        config
                            .active_subtitle_pattern(mode, season.subtitle_detection(mode))
                            .is_some()
                            && states
                                .get(&mode)
                                .is_none_or(|s| s.action != AnalyzerAction::None)
                    })
                    .collect();
                tracing::info!(%season_id, episodes = items.len(), "intro skipper: reanalysing a settled season");
                self.reset_settled(&ids, (&reset, &subtitle_modes))
                    .await
                    .map_err(|err| failed("could not reset the settled season", err))?;
                for item in &mut items {
                    for mode in &reset {
                        if item.get(*mode) != EpisodeState::UserProvided {
                            item.set(*mode, EpisodeState::NotAnalyzed);
                            item.clear_subtitle_only(*mode);
                        }
                    }
                }
                // Publish even when the recompute finds nothing.
                update = true;
            }
        }
        // An item whose chapters cannot be read sits out the modes, but the
        // settled-season record keeps the full set (`ids`), so one failed read
        // does not reset the season again on the next pass.
        self.read_chapters(season_id, &mut items, modes, &states, config)
            .await
            .map_err(|err| failed("could not read the season's chapters", err))?;
        let mut analyzed_total = 0;
        let mut failure = None;
        let mut ended = false;
        let mut completed = Vec::new();
        // Read before any mode runs: a mode changes only its own states.
        let consensus: Vec<Mode> = (modes.iter().copied())
            .filter(|&m| uses_consensus(config, m, (settled_now, &settled), states.get(&m), &items))
            .collect();
        for &mode in modes {
            let of = (mode, (&season, recheck), consensus.contains(&mode));
            match self
                .analyze_mode(
                    season_id,
                    &mut items,
                    of,
                    &states,
                    config,
                    fingerprinter,
                    &mut update,
                )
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
                    ended = true;
                    break;
                }
                Err(err) => {
                    failure = Some(failed(&format!("{mode:?} analysis failed"), err));
                    break;
                }
            }
        }
        if completed.contains(&Mode::Credits) && derives_previews {
            let action = states
                .get(&Mode::Credits)
                .map_or(AnalyzerAction::Default, |s| s.action);
            let credits_hash =
                config_hash::analysis(config, Mode::Credits, action, ffmpeg_valid, &season);
            match self
                .refresh_derived_previews(&mut items, &credits_hash, config)
                .await
            {
                Ok(changed) => update |= changed,
                Err(err) => {
                    tracing::warn!(%err, %season_id, "intro skipper: could not derive the previews of a settled season");
                }
            }
        }
        if update && config.update_media_segments {
            self.publish(&ids).await;
        }
        if !completed.is_empty()
            && let Err(err) = self
                .actions
                .record_settled(season_id, &completed, &ids)
                .await
        {
            tracing::warn!(%err, %season_id, "intro skipper: could not record the settled reanalysis");
        }
        // Upstream's pass returns early for an opted-out Season 0, and a
        // failure or a timeout escapes it, before the recommendation.
        if failure.is_none() && !ended && !zero_opted_out {
            self.recommend_previews(season_id, (&resolved, recommended), config)
                .await;
        }
        failure.map_or(Ok(analyzed_total), Err)
    }

    /// `BackfillFileVersionsAsync`: every record without a version of the
    /// items the verification found carrying one ([`Item::unversioned`])
    /// takes the item's media version, so a later replacement is noticed for
    /// every mode, run or not.
    async fn backfill_file_versions(&self, items: &[Item]) -> Result<(), ServiceError> {
        let stamps: HashMap<Uuid, i64> = (items.iter())
            .filter(|i| i.unversioned)
            .filter_map(|i| Some((i.entry.episode_id, i.file_version?)))
            .collect();
        self.actions.backfill_file_versions(&stamps).await
    }

    /// `RefreshPreviewFromCreditsEndRecommendationAsync` (PR 1180): the
    /// season is recommended to derive previews when at least three of its
    /// episodes have a tail after their last automatic credits segment
    /// between the derived preview minimum and `MaximumPreviewDuration`.
    /// Advice for the dashboard only: the season's choice is never changed.
    /// Written only when it differs from the `stored` advice (upstream writes
    /// it on every pass; here that would be a write per season per pass). A
    /// failure is logged; the advice waits for the next pass.
    async fn recommend_previews(
        &self,
        season_id: Uuid,
        (episodes, stored): (&[(Uuid, f64)], bool),
        config: &IntroSkipperConfig,
    ) {
        let ids: Vec<Uuid> = episodes.iter().map(|(id, _)| *id).collect();
        let segments = match self.actions.segments_of(&ids).await {
            Ok(segments) => segments,
            Err(err) => {
                tracing::warn!(%err, %season_id, "intro skipper: could not read the season's credits for the preview recommendation");
                return;
            }
        };
        let recommended = recurring_preview_tails(episodes, &segments, config) >= 3;
        if recommended == stored {
            return;
        }
        if let Err(err) = self
            .actions
            .set_preview_recommendation(season_id, recommended)
            .await
        {
            tracing::warn!(%err, %season_id, "intro skipper: could not store the preview recommendation");
        }
    }

    /// The settled-season reset (12.0's `ResetItemsForReanalysisAsync`): the
    /// items' records of `modes` go, and their automatic rows of those modes,
    /// except the credits rows, kept as fallbacks until the credits pass
    /// settles each episode so a failed scan does not blank them (`c0ce71d`,
    /// PR 1096), the subtitle rows of `subtitle_modes`
    /// (`GetSubtitleModesToPreserve`), and the rows beside a user's of their
    /// mode.
    pub(super) async fn reset_settled(
        &self,
        ids: &[Uuid],
        (modes, subtitle_modes): (&[Mode], &[Mode]),
    ) -> Result<(), ServiceError> {
        let credits: &[Mode] = if modes.contains(&Mode::Credits) {
            &[Mode::Credits]
        } else {
            &[]
        };
        self.actions
            .reset_items(ids, modes, (subtitle_modes, credits))
            .await
    }

    /// After a settled Credits reset, once every mode ran, the previews
    /// derived from the credits are derived again (`c0ce71d`, PR 1096): with
    /// every credits result the user's, the Credits mode runs no analyzer and
    /// derives nothing. A settled episode derives under `credits_hash`; a
    /// failed or unread one from the automatic credits rows it kept, under
    /// their hash. Whether anything changed.
    async fn refresh_derived_previews(
        &self,
        items: &mut [Item],
        credits_hash: &str,
        config: &IntroSkipperConfig,
    ) -> Result<bool, ServiceError> {
        let mut selected = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let keeps_credits = match item.get(Mode::Credits) {
                EpisodeState::Analyzed | EpisodeState::NoSegments | EpisodeState::UserProvided => {
                    true
                }
                EpisodeState::NotAnalyzed | EpisodeState::AnalysisFailed => self
                    .actions
                    .segments(item.entry.episode_id)
                    .await?
                    .iter()
                    .any(|s| s.mode == Mode::Credits && !s.is_user_provided),
            };
            if keeps_credits {
                selected.push(index);
            }
        }
        let minimum = preview_deriver::minimum_duration(config.minimum_preview_duration);
        self.derive_previews((items, &selected), (credits_hash, minimum), true)
            .await
    }

    /// `VerifyQueueAsync`: each item's per-mode state is read back from one
    /// snapshot of the season (its items' segments and records), and items
    /// whose file is gone are dropped when the pass can act on them: a mode
    /// still to analyse, or settled reanalysis on. With the keep hashes the
    /// verified items' records take (`KeepConfirmations`).
    async fn verify_queue(
        &self,
        entries: Vec<QueuedEpisode>,
        modes: &[Mode],
        states: &HashMap<Mode, SeasonState>,
        config: &IntroSkipperConfig,
        ffmpeg_valid: bool,
        season: (&SeasonInputs, &str),
    ) -> Result<(Vec<Item>, Vec<KeepConfirmation>), ServiceError> {
        let mut verdicts = Verifier {
            config,
            ffmpeg_valid,
            season,
            states,
            judged: HashMap::new(),
        };
        let ids: Vec<Uuid> = entries.iter().map(|e| e.episode_id).collect();
        let segments = self.actions.segments_of(&ids).await?;
        let records = self.actions.analysis_records(&ids).await?;
        let mut items: Vec<Item> = entries
            .into_iter()
            .map(|entry| {
                let of_item = segments
                    .get(&entry.episode_id)
                    .map_or(&[][..], Vec::as_slice);
                let mut item = Item::new(entry);
                derive_states(&mut item, of_item, modes, &records, &mut verdicts);
                item
            })
            .collect();
        // Each item is read again (PR 978, PR 1162), before the `stat` skip
        // below: the media version (`FileVersion`) comes with the row.
        let rows = self.item_rows(&ids).await?;
        // The modes detecting from subtitles, whose sidecars each item's
        // verification reads (`SubtitleFileVersion`), run or not.
        let detecting: Vec<Mode> = [Mode::Recap, Mode::Preview]
            .into_iter()
            .filter(|&mode| {
                config
                    .active_subtitle_pattern(mode, season.0.subtitle_detection(mode))
                    .is_some()
            })
            .collect();
        let judge = |item: &mut Item, reopened: &mut HashSet<Mode>, verdicts: &mut Verifier| {
            let verdict = classify_file_versions(item, &detecting, (&records, verdicts));
            apply_file_verdict(item, modes, &verdict);
            let sidecars = verdict.reopened.iter().chain(&verdict.subtitle_only);
            reopened.extend(sidecars.filter(|m| modes.contains(m)));
        };
        let mut reopened = HashSet::new();
        for item in &mut items {
            item.file_version = rows
                .get(&item.entry.episode_id)
                .and_then(super::queue::media_version);
            // Without sidecars to read, the versions are judged now, before
            // the `stat` skip, so a replaced file is never skipped. An item
            // judged here whose file turns out missing or unprobed is dropped
            // below, so it is not reset (12.0 judges only the files that
            // exist); a reopened mode only takes the skip away.
            if detecting.is_empty() {
                judge(item, &mut reopened, &mut verdicts);
            }
        }
        // gl-1326: with no mode left to analyse, no chapter source check, no
        // settled reanalysis and no sidecar to compare, the season's pass
        // uses no item, so which files exist changes nothing; skip the `stat`
        // per file a network library pays for.
        if !config.reanalyze_settled_seasons
            && detecting.is_empty()
            && !items.iter().any(|i| !i.chapter_source_checks.is_empty())
            && !modes.iter().any(|&mode| has_uncached_work(&items, mode))
        {
            let confirmations = keep_confirmations(&items, modes, &records, &mut verdicts);
            return Ok((items, confirmations));
        }
        let mut verified = Vec::with_capacity(items.len());
        let languages = Languages::parse(&config.subtitle_languages);
        let mut listings = FolderListings::default();
        for mut item in items {
            let available = rows
                .get(&item.entry.episode_id)
                .is_some_and(|row| super::queue::refresh(&mut item.entry, row, config))
                && tokio::fs::try_exists(&item.entry.path)
                    .await
                    .unwrap_or(false);
            if !available {
                tracing::debug!(
                    item = item.entry.name,
                    "intro skipper: skipping, the file is not found or not probed yet"
                );
                continue;
            }
            if !detecting.is_empty() {
                if !self
                    .read_sidecar_version(&mut item, &languages, &mut listings)
                    .await
                {
                    continue;
                }
                judge(&mut item, &mut reopened, &mut verdicts);
            }
            verified.push(item);
        }
        let stored = stored_hashes(&verified, modes, &records, &mut verdicts);
        log_reasons(
            &verified,
            modes,
            (&stored, &reopened),
            &mut verdicts,
            config,
        );
        let confirmations = keep_confirmations(&verified, modes, &records, &mut verdicts);
        Ok((verified, confirmations))
    }

    /// The items' rows, read again as their season starts (PR 978, PR
    /// 1162): the season may have waited behind others since the queue was
    /// built, and an item removed, replaced or not yet probed meanwhile must
    /// not be analysed under a stale path, runtime or version.
    async fn item_rows(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, ferrofin_db::entities::base_items::BaseItemEntity>, ServiceError>
    {
        let mut rows = HashMap::new();
        for chunk in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let query = ferrofin_traits::options::InternalItemsQuery {
                item_ids: chunk.to_vec(),
                ..ferrofin_traits::options::InternalItemsQuery::default()
            };
            for row in self.library.get_item_list(&query).await? {
                if let Ok(id) = Uuid::parse_str(&row.id) {
                    rows.insert(id, row);
                }
            }
        }
        Ok(rows)
    }

    /// `SubtitleSidecarFiles.FileVersion` for the item, its folders listed
    /// through the pass's `listings`; `false` when one cannot be listed, so
    /// the item sits out the pass (upstream's per-episode catch).
    async fn read_sidecar_version(
        &self,
        item: &mut Item,
        languages: &Languages,
        listings: &mut FolderListings,
    ) -> bool {
        let metadata_folder = self
            .paths
            .as_ref()
            .and_then(|paths| paths.item_metadata_folder(item.entry.episode_id));
        match subtitle_analyzer::file_version(
            (&item.entry.path, metadata_folder.as_deref()),
            item.file_version,
            languages,
            listings,
        )
        .await
        {
            Ok(version) => {
                item.subtitle_file_version = version;
                true
            }
            Err(err) => {
                tracing::debug!(%err, item = item.entry.name, "intro skipper: skipping, its subtitle files could not be listed");
                false
            }
        }
    }

    /// `ReadChaptersAsync` (fe9e4dc PR 1093): settles the chapter source
    /// checks, then reads each item's chapters from the chapter source into
    /// [`Item::chapters`], before any mode runs. A checked item whose two
    /// sources hold the same chapters keeps its analysis, its record and rows
    /// re-stamped with the current hash; one whose sources differ, or whose
    /// other source cannot be read, is analysed again in that mode. Beyond
    /// the checks, nothing is read unless some mode will run
    /// an analyzer over the season. An item whose embedded chapters ffprobe
    /// cannot read sits out the pass: it is dropped from `items`, so no mode
    /// analyses, writes or records it, and it keeps its rows; it is retried on
    /// the next pass. A failed read of the server's chapter table is an error,
    /// which fails the season.
    async fn read_chapters(
        &self,
        season_id: Uuid,
        items: &mut Vec<Item>,
        modes: &[Mode],
        states: &HashMap<Mode, SeasonState>,
        config: &IntroSkipperConfig,
    ) -> Result<(), ServiceError> {
        let mut unreadable = HashSet::new();
        if items.iter().any(|i| !i.chapter_source_checks.is_empty()) {
            self.check_chapter_sources(season_id, items, config, &mut unreadable)
                .await?;
        }
        let opted_out = items
            .first()
            .is_some_and(|i| season_zero_opted_out(&i.entry, config));
        let analyzer_runs = !opted_out
            && modes.iter().any(|mode| {
                states
                    .get(mode)
                    .map_or(AnalyzerAction::Default, |s| s.action)
                    != AnalyzerAction::None
                    && has_uncached_work(items, *mode)
            });
        if analyzer_runs {
            for item in items.iter_mut() {
                if !item.chapters_read
                    && !unreadable.contains(&item.entry.episode_id)
                    && !self.read_item_chapters(item, config).await?
                {
                    unreadable.insert(item.entry.episode_id);
                }
            }
        }
        if !unreadable.is_empty() {
            // Once per season, not per episode (LOGGING.md); upstream warns
            // per episode.
            tracing::warn!(
                %season_id,
                episodes = unreadable.len(),
                "intro skipper: embedded chapters could not be read; those episodes are skipped until the next pass"
            );
        }
        items.retain(|i| !unreadable.contains(&i.entry.episode_id));
        Ok(())
    }

    /// The chapter source check of [`Self::read_chapters`] over the items'
    /// [`Item::chapter_source_checks`]; an item whose chapters cannot be read
    /// joins `unreadable`.
    async fn check_chapter_sources(
        &self,
        season_id: Uuid,
        items: &mut [Item],
        config: &IntroSkipperConfig,
        unreadable: &mut HashSet<Uuid>,
    ) -> Result<(), ServiceError> {
        let embedded = config.use_embedded_chapters_for_analysis;
        let (mut kept, mut reopened) = (0, 0);
        let mut restamps: HashMap<(Mode, String, String), Vec<Uuid>> = HashMap::new();
        for item in items.iter_mut() {
            // An earlier step of the pass may have reset the mode already.
            let pending: Vec<(Mode, String, String)> =
                std::mem::take(&mut item.chapter_source_checks)
                    .into_iter()
                    .filter(|(mode, ..)| {
                        matches!(
                            item.get(*mode),
                            EpisodeState::Analyzed | EpisodeState::NoSegments
                        )
                    })
                    .collect();
            if pending.is_empty() {
                continue;
            }
            let id = item.entry.episode_id;
            if !self.read_item_chapters(item, config).await? {
                unreadable.insert(id);
                continue;
            }
            let other = self.source_chapters(&item.entry, !embedded, config).await?;
            let same = other.is_some_and(|other| same_chapters(&item.chapters, &other));
            for (mode, stored, current) in pending {
                if same {
                    restamps
                        .entry((mode, stored, current))
                        .or_default()
                        .push(id);
                } else {
                    item.set(mode, EpisodeState::NotAnalyzed);
                }
            }
            if same {
                kept += 1;
            } else {
                reopened += 1;
            }
        }
        for ((mode, stored, current), ids) in restamps {
            self.actions
                .upgrade_analysis_hash(mode, &ids, &stored, &current)
                .await?;
        }
        if let Some(first) = items.first().map(|i| &i.entry) {
            tracing::info!(
                series_name = first.series_name,
                season_number = first.season_number,
                %season_id,
                kept,
                reopened,
                "intro skipper: chapter source check: episodes whose two chapter sources agree keep their analysis, the rest are analysed again"
            );
        }

        Ok(())
    }

    /// Reads the item's chapters from the chapter source in effect; false when
    /// ffprobe cannot read its embedded ones.
    async fn read_item_chapters(
        &self,
        item: &mut Item,
        config: &IntroSkipperConfig,
    ) -> Result<bool, ServiceError> {
        let embedded = config.use_embedded_chapters_for_analysis;
        let Some(chapters) = self.source_chapters(&item.entry, embedded, config).await? else {
            tracing::debug!(
                item = item.entry.name,
                item_id = %item.entry.episode_id,
                "intro skipper: the episode's embedded chapters could not be read; it is skipped until the next pass"
            );
            return Ok(false);
        };
        item.chapters = chapters;
        item.chapters_read = true;
        Ok(true)
    }

    /// One chapter source's chapters of the item: the server's chapter table,
    /// or with `embedded` the file's (`None` when ffprobe cannot read it),
    /// whose untitled chapters take the server's `ChapterNameValue`.
    async fn source_chapters(
        &self,
        entry: &QueuedEpisode,
        embedded: bool,
        config: &IntroSkipperConfig,
    ) -> Result<Option<Vec<ChapterInfo>>, ServiceError> {
        if !embedded {
            return self.chapters.get_chapters(entry.episode_id).await.map(Some);
        }
        let format = self
            .localization
            .get_server_localized_string("ChapterNameValue");
        let options = config.process_options();
        // `TickConversions.FromSeconds(episode.Duration)`.
        #[allow(clippy::cast_possible_truncation)]
        let runtime_ticks = (entry.duration * 1e7).round() as i64;
        Ok(self
            .ffmpeg
            .embedded_chapters(&entry.path, runtime_ticks, &format, options)
            .await)
    }

    /// One mode of a season (`AnalyzeItemsAsync(plugin, items, mode)`): how
    /// many items it newly analysed. It records the items not analysed when
    /// it starts, and those settled without segments when the chain reruns
    /// them, less the ones that end failed; a settled item keeps its record.
    /// A store failure is an error, so nothing is recorded and the items are
    /// retried. `republish` is set when it cleared stored segments, so the
    /// season's published ones follow even when nothing replaces them.
    #[allow(clippy::too_many_arguments)] // the season's state, threaded through
    #[allow(clippy::too_many_lines)] // upstream's `AnalyzeItemsAsync`, step by step
    async fn analyze_mode(
        &self,
        season_id: Uuid,
        items: &mut [Item],
        (mode, (season, recheck), consensus): (Mode, (&SeasonInputs, &str), bool),
        states: &HashMap<Mode, SeasonState>,
        config: &IntroSkipperConfig,
        fingerprinter: Option<&dyn Fingerprinter>,
        republish: &mut bool,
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
        // `opened` and `settledWithoutSegments`, by position.
        let at_start: Vec<EpisodeState> = items.iter().map(|i| i.get(mode)).collect();
        let action_of = |m: Mode| states.get(&m).map_or(AnalyzerAction::Default, |s| s.action);
        let action = action_of(mode);
        let ffmpeg_valid = fingerprinter.is_some();
        let hash = config_hash::analysis(config, mode, action, ffmpeg_valid, season);
        let keep = config_hash::keep(mode, action, ffmpeg_valid, season, recheck);
        if action == AnalyzerAction::None {
            tracing::debug!(?mode, %season_id, "intro skipper: mode skipped by the season's analyzer action");
            // The action is part of the hash: record it, or the season
            // mismatches on every pass, queued and skipped forever (PR 948).
            // Existing segments stay; another action re-analyses them.
            let recorded: Vec<&Item> = (items.iter().zip(&at_start))
                .filter(|(_, state)| {
                    matches!(state, EpisodeState::NotAnalyzed | EpisodeState::NoSegments)
                })
                .map(|(item, _)| item)
                .collect();
            self.record((mode, &hash, &keep), &recorded, (season, config))
                .await?;
            return Ok(0);
        }
        for item in items.iter_mut() {
            hash.clone_into(&mut item.config_hash);
        }
        // Whether the chain reran the items settled without segments
        // (`conventionalRuns`): Credits has no subtitle-only items, so it runs
        // whenever the mode is open.
        let mut reran = true;
        if mode == Mode::Credits {
            tracing::debug!(?mode, %season_id, items = items.len(), "intro skipper: analyzing files");
            // `SetCreditsWindowsAsync`: every item of the season, settled
            // ones too, since the comparison reads their cached prints under
            // the same window.
            for item in items.iter_mut() {
                super::queue::set_credits_window(self.ffmpeg.as_ref(), &mut item.entry, config)
                    .await;
            }
            // The season derives its previews from the credits end, so
            // credits keep the tail a short preview needs.
            let derives_preview = season.preview_from_credits_end;
            // 12.0's store mirrors the pass's stale-row delete into the
            // published segments.
            *republish |= self
                .credits_pass(
                    items,
                    (action, &hash),
                    config,
                    fingerprinter,
                    (derives_preview, consensus),
                )
                .await?;
        } else {
            let subtitle_pattern =
                config.active_subtitle_pattern(mode, season.subtitle_detection(mode));
            // The items where only what subtitle detection reads changed
            // rerun it alone; the ones it hands back join the chain.
            let marked: Vec<usize> = (0..items.len())
                .filter(|&i| {
                    items[i].get(mode) == EpisodeState::NotAnalyzed && items[i].subtitle_only(mode)
                })
                .collect();
            if !marked.is_empty() {
                tracing::debug!(?mode, %season_id, items = marked.len(), "intro skipper: rerunning subtitle detection alone");
                let (changed, _) = self
                    .subtitle_only((items, &marked), (mode, action), subtitle_pattern, config)
                    .await?;
                *republish |= changed;
            }
            // `conventionalRuns`: the chain reruns the items settled without
            // segments only when an open one starts it.
            let conventional_runs = items
                .iter()
                .any(|i| !i.subtitle_only(mode) && i.get(mode) == EpisodeState::NotAnalyzed);
            reran = conventional_runs;
            // Only the items this pass analyses (12.0's `cleanableItems`): one
            // an earlier pass settled keeps its rows, a kept result's too.
            // With subtitle detection active the chain cleans up after itself
            // instead ([`Self::settle_subtitle_outcomes`], `67c224a` PR 1076).
            let cleanable: Vec<Uuid> = items
                .iter()
                .filter(|i| subtitle_pattern.is_none() && i.needs_analysis(mode))
                .map(|i| i.entry.episode_id)
                .collect();
            // 12.0's store mirrors this delete into the published segments.
            *republish |= self
                .actions
                .clean_stale_automatic(&cleanable, mode, &hash)
                .await?
                > 0;
            let chained: Vec<usize> = (0..items.len())
                .filter(|&i| {
                    conventional_runs && subtitle_pattern.is_some() && items[i].needs_analysis(mode)
                })
                .collect();
            if conventional_runs {
                tracing::debug!(?mode, %season_id, items = items.len(), "intro skipper: analyzing files");
                let chain = (
                    config.prefer_chromaprint,
                    !chained.is_empty(),
                    config.detect_recap_using_black_frames,
                );
                for analyzer in analyzer_chain(mode, category, ffmpeg_valid, action, chain) {
                    match analyzer {
                        Analyzer::Chromaprint => {
                            if let Some(fingerprinter) = fingerprinter {
                                self.chromaprint(items, (mode, consensus), config, fingerprinter)
                                    .await?;
                            }
                        }
                        Analyzer::Chapter => self.chapter_analyzer(items, mode, config).await?,
                        Analyzer::Subtitle => {
                            if let Some(expression) = subtitle_pattern {
                                *republish |= self
                                    .subtitle_analyzer((items, &chained), mode, expression, config)
                                    .await?;
                            }
                        }
                        Analyzer::RecapBlackFrame => {
                            self.recap_black_frame_analyzer(items, config).await?;
                        }
                    }
                }
            }
            if !chained.is_empty() {
                *republish |= self
                    .settle_subtitle_outcomes(items, &chained, mode, &hash)
                    .await?;
            }
        }
        // `ShouldCreateCreditsDerivedPreview`: the season's choice, any
        // category (PR 995), and only while previews are scanned (PR 1112).
        // Derived after the credits settle, and in the Preview mode for the
        // episodes no preview analyzer settled: a season whose credits are
        // all the user's never runs the credits pass.
        if config.scan_preview
            && season.preview_from_credits_end
            && matches!(mode, Mode::Credits | Mode::Preview)
        {
            // The current Credits hash, a kept one's too (upstream's
            // `creditsHashes`): it stands only for a user's credits, whose
            // rows carry none.
            let credits_hash = if mode == Mode::Credits {
                hash.clone()
            } else {
                let credits = action_of(Mode::Credits);
                config_hash::analysis(config, Mode::Credits, credits, ffmpeg_valid, season)
            };
            // Subtitle detection in the Preview mode later in this pass can
            // still supersede the derived preview, so the derive after
            // Credits leaves the Preview state to it.
            let subtitle_preview = season.subtitle_detection(Mode::Preview);
            let subtitle_preview_will_run = config
                .active_subtitle_pattern(Mode::Preview, subtitle_preview)
                .is_some();
            let settle = mode != Mode::Credits || !subtitle_preview_will_run;
            *republish |= self
                .derive_after_mode(items, (mode, &credits_hash), settle, config)
                .await?;
        }
        // A failed item stays unrecorded, so the next pass analyses it again
        // (its subtitle detection alone, when only that was to rerun) instead
        // of taking it for "no segments".
        let failed = (items.iter())
            .filter(|i| i.get(mode) == EpisodeState::AnalysisFailed)
            .count();
        if failed > 0 {
            tracing::warn!(?mode, %season_id, failed, "intro skipper: analysis failed for some episodes; they are analysed again on the next pass");
        }
        let recorded: Vec<&Item> = (items.iter().zip(&at_start))
            .filter(|(item, state)| {
                let reopened = **state == EpisodeState::NotAnalyzed
                    || (reran && **state == EpisodeState::NoSegments);
                reopened && item.get(mode) != EpisodeState::AnalysisFailed
            })
            .map(|(item, _)| item)
            .collect();
        self.record((mode, &hash, &keep), &recorded, (season, config))
            .await?;
        Ok(total
            - items
                .iter()
                .filter(|i| i.get(mode) != EpisodeState::Analyzed)
                .count())
    }

    /// Records the `items` `mode` analysed under its hashes
    /// (`MarkItemsAnalyzedAsync`), each with its file version
    /// (`RecordedFileVersion`): the sidecars' while the mode detects from
    /// subtitles, the media file's otherwise.
    async fn record(
        &self,
        (mode, hash, keep): (Mode, &str, &str),
        items: &[&Item],
        (season, config): (&SeasonInputs, &IntroSkipperConfig),
    ) -> Result<(), ServiceError> {
        let detecting = config
            .active_subtitle_pattern(mode, season.subtitle_detection(mode))
            .is_some();
        let versions: Vec<(Uuid, Option<i64>)> = items
            .iter()
            .map(|i| {
                let version = if detecting {
                    i.subtitle_file_version
                } else {
                    i.file_version
                };
                (i.entry.episode_id, version)
            })
            .collect();
        self.actions
            .mark_analyzed(mode, &versions, hash, keep)
            .await
    }

    /// The derive after a mode (`AnalyzeItemsAsync`): after Credits, of the
    /// episodes whose credits settled, settling their Preview with `settle`;
    /// in the Preview mode, of those no preview analyzer settled, under the
    /// season's Credits hash. Whether anything changed.
    async fn derive_after_mode(
        &self,
        items: &mut [Item],
        (mode, credits_hash): (Mode, &str),
        settle: bool,
        config: &IntroSkipperConfig,
    ) -> Result<bool, ServiceError> {
        let states = if mode == Mode::Credits {
            [
                EpisodeState::Analyzed,
                EpisodeState::NoSegments,
                EpisodeState::UserProvided,
            ]
        } else {
            [
                EpisodeState::NotAnalyzed,
                EpisodeState::NoSegments,
                EpisodeState::AnalysisFailed,
            ]
        };
        let selected: Vec<usize> = (0..items.len())
            .filter(|&i| states.contains(&items[i].get(mode)))
            .collect();
        let minimum = preview_deriver::minimum_duration(config.minimum_preview_duration);
        self.derive_previews((items, &selected), (credits_hash, minimum), settle)
            .await
    }

    /// `ChromaprintAnalyzer.AnalyzeMediaFiles`: the shared regions
    /// ([`Self::chromaprint_matches`]) adjusted and stored, except on an
    /// analysed item holding a segment of the mode from another source (PR
    /// 1108), which keeps it; the items whose print failed left failed.
    async fn chromaprint(
        &self,
        items: &mut [Item],
        (mode, consensus): (Mode, bool),
        config: &IntroSkipperConfig,
        fingerprinter: &dyn Fingerprinter,
    ) -> Result<(), ServiceError> {
        let ChromaprintMatches {
            found, failures, ..
        } = self
            .chromaprint_matches(
                items,
                (mode, consensus, false),
                config,
                fingerprinter,
                &HashMap::new(),
            )
            .await?;
        for index in failures {
            items[index].set(mode, EpisodeState::AnalysisFailed);
        }
        for (index, range) in found {
            // A subtitle-only item is only a comparison reference
            // (`chromaprintReferences`).
            if items[index].subtitle_only(mode)
                || self.settled_by_another_source(&items[index], mode).await?
            {
                continue;
            }
            let found = [(range.start, range.end)];
            let source = SegmentSource::Chromaprint;
            self.store_found(&mut items[index], mode, &found, config, false, source)
                .await?;
        }
        Ok(())
    }

    /// `ChromaprintAnalyzer.FindCandidatesAsync` (`a3428a9`, PR 958):
    /// fingerprint the items still needing analysis (and analysed ones whose
    /// prints are cached), with every episode numbered next to one of those
    /// still needing it (`76e0241`, PR 1179), then walk them as a queue —
    /// each compared with the rest until its first valid match (an anchored
    /// recap with all of them, PR 955) — keeping each episode's best shared
    /// region ([`is_better`], in file seconds), in the order the items leave
    /// the queue, without adjusting or storing. A credits region joins the
    /// regions of other alignments ([`credits_shared_region`]) without moving
    /// its start back across one of the item's `boundaries` (by item index,
    /// on its fingerprint's clock), in every comparison here. With
    /// `consensus`, a settled season's intros and credits keep only the
    /// regions their neighbours share ([`confirm_local_consensus`], PR 1099);
    /// before it, with `derives_preview`, credits that leave no room for a
    /// derived preview are put to a vote ([`end_before_shared_previews`]).
    /// Also the items still needing analysis whose print failed, their state
    /// left to the caller, and the items the vote shortened.
    #[allow(clippy::too_many_lines)] // upstream's `FindCandidatesAsync`, step by step
    pub(super) async fn chromaprint_matches(
        &self,
        items: &[Item],
        (mode, consensus, derives_preview): (Mode, bool, bool),
        config: &IntroSkipperConfig,
        fingerprinter: &dyn Fingerprinter,
        boundaries: &HashMap<usize, Vec<f64>>,
    ) -> Result<ChromaprintMatches, ServiceError> {
        let none = || Ok(ChromaprintMatches::default());
        let Some(print) = print_mode(mode) else {
            return none();
        };
        let mut queue: Vec<usize> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if item.needs_analysis(mode)
                || (item.get(mode) == EpisodeState::Analyzed
                    && self.has_cached_print(item, mode).await)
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
        let mut recap_frames = HashMap::new();
        for (position, &current) in queue.iter().enumerate() {
            for &remaining in &queue[position + 1..] {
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
                    compare_prints(&lhs, &rhs, (print, &cmp), (&bounds.0, &bounds.1))
                })
                .await
                .map_err(|e| ServiceError::backend(e.to_string()))?;
                let (Some(mut lhs), Some(mut rhs)) = (lhs, rhs) else {
                    continue;
                };
                let maximum = maximum_duration(&items[remaining].entry, mode, config);
                if rejected(mode, items, (current, remaining), rhs, maximum) {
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
                keep_better(&mut found, [(current, lhs), (remaining, rhs)], mode, config);
                // An anchored recap keeps comparing: the first pair may share
                // an opening logo at 0:00, a later one the sting after the
                // cold open, which `is_better` prefers.
                if mode != Mode::Recap || !config.anchor_recap_to_cold_open {
                    break;
                }
            }
        }
        // Before the consensus, so it confirms the voted range.
        let mut preview_boundaries = HashSet::new();
        if derives_preview && mode == Mode::Credits {
            (found, preview_boundaries) = vote_shared_previews(
                items,
                (&queue, &prints, boundaries),
                found,
                (print, cmp),
                config,
            )
            .await?;
        }
        if consensus && matches!(mode, Mode::Introduction | Mode::Credits) {
            found = self
                .consensus(
                    items,
                    &queue,
                    (&prints, &found, boundaries),
                    (mode, print, cmp),
                    config,
                )
                .await?;
        }
        // An item's region is final once it leaves the queue.
        let found = queue
            .iter()
            .filter_map(|&index| found.get(&index).map(|range| (index, *range)))
            .collect();
        Ok(ChromaprintMatches {
            found,
            failures,
            preview_boundaries,
        })
    }

    /// Whether Chromaprint leaves an analysed item alone (`34a9647`, PR
    /// 1108): a settled sibling is re-derived only from a Chromaprint result;
    /// one holding a segment of the mode from another source keeps it, and
    /// was compared only for its print.
    async fn settled_by_another_source(
        &self,
        item: &Item,
        mode: Mode,
    ) -> Result<bool, ServiceError> {
        if item.needs_analysis(mode) {
            return Ok(false);
        }
        let segments = self.actions.segments(item.entry.episode_id).await?;
        Ok(segments
            .iter()
            .any(|s| s.mode == mode && s.source != SegmentSource::Chromaprint))
    }

    /// [`confirm_local_consensus`] over the compared items, off the async
    /// workers (it compares up to two pairs per episode); the candidates it
    /// removes are logged.
    async fn consensus(
        &self,
        items: &[Item],
        queue: &[usize],
        (prints, found, boundaries): (
            &Prints,
            &HashMap<usize, TimeRange>,
            &HashMap<usize, Vec<f64>>,
        ),
        (mode, print, cmp): (Mode, PrintMode, CompareConfig),
        config: &IntroSkipperConfig,
    ) -> Result<HashMap<usize, TimeRange>, ServiceError> {
        let episodes: Vec<ConsensusEpisode> = queue
            .iter()
            .map(|&index| {
                let entry = &items[index].entry;
                ConsensusEpisode {
                    index,
                    number: entry.episode_number,
                    id: entry.episode_id,
                    print: Arc::clone(&prints[&index]),
                    maximum: maximum_duration(entry, mode, config),
                    offset: if mode == Mode::Credits {
                        entry.credits_fingerprint_start
                    } else {
                        0.0
                    },
                    bounds: boundaries.get(&index).cloned().unwrap_or_default(),
                }
            })
            .collect();
        let candidates = found.clone();
        let target = usize::try_from(config.settled_consensus_episodes()).unwrap_or(1);
        let (confirmed, minimum) = compare_on_blocking_pool(move |stop| {
            confirm_local_consensus(&episodes, &candidates, target, print, &cmp, stop)
        })
        .await?;
        let removed = found.len() - confirmed.len();
        if removed > 0 {
            tracing::debug!(
                ?mode,
                removed,
                minimum,
                confirmed = confirmed.len(),
                "intro skipper: the Chromaprint consensus removed candidates no local group of episodes supports"
            );
        }
        Ok(confirmed)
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
                    .fingerprint_cached(item, (start, end), print, fingerprinter, config)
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

    /// An analyzer's finds for the item (`StoreMatchesAsync`, and the
    /// Chromaprint analyzer's write): each adjusted (`AdjustIntroTimesAsync`),
    /// and the ones still valid written together under the mode's hash with
    /// their `source`
    /// ([`intro_store::IntroSkipperStore::replace_automatic`]). The item is
    /// analysed when the store takes one; a write it refuses whole (within a
    /// range a user deleted, over a user's segment, under a higher-ranked
    /// segment) leaves the item to the analyzers after this one. Finds the
    /// adjustment leaves empty write nothing, which clears the analyzer's
    /// automatic segments of the mode, published ones too (intro-skipper
    /// `e1c9d80`), and the item has none. `chapter_sourced`: the ranges come
    /// from chapter marks (8b861eb PR 1118).
    ///
    /// An adjustment that fails (a keyframe scan that timed out) fails only
    /// this item, retried next pass, as the Chromaprint and chapter
    /// analyzers' catches do (`b9347eb`).
    pub(super) async fn store_found(
        &self,
        item: &mut Item,
        mode: Mode,
        found: &[(f64, f64)],
        config: &IntroSkipperConfig,
        chapter_sourced: bool,
        source: SegmentSource,
    ) -> Result<(), ServiceError> {
        let item_id = item.entry.episode_id;
        let mut segments = Vec::new();
        for &range in found {
            let (start, end) = match self
                .adjust_intro_times(item, mode, range, config, chapter_sourced)
                .await
            {
                Ok(adjusted) => adjusted,
                Err(err) => {
                    item.failed(mode, &err);
                    return Ok(());
                }
            };
            if intro_store::is_valid(start, end) {
                segments.push(StoredSegment {
                    item_id,
                    mode,
                    start,
                    end,
                    is_user_provided: false,
                    source,
                    config_hash: item.config_hash.clone(),
                });
            } else {
                tracing::debug!(
                    item = item.entry.name,
                    ?mode,
                    start,
                    end,
                    "intro skipper: the adjusted start is not before the end; no segment"
                );
            }
        }
        let written = self
            .actions
            .replace_automatic(item_id, mode, &segments, Some(source), &item.config_hash)
            .await?;
        if segments.is_empty() {
            item.set(mode, EpisodeState::NoSegments);
            if written.changed && config.update_media_segments {
                self.publish(&[item_id]).await;
            }
        } else if written.written > 0 {
            item.set(mode, EpisodeState::Analyzed);
        } else {
            tracing::debug!(
                item = item.entry.name,
                ?mode,
                ?source,
                "intro skipper: the store refused the find (a deleted range, a user's segment, credits over an intro, or a higher-ranked segment)"
            );
        }
        Ok(())
    }

    /// The items' segments published to `MediaSegments` again; a failure is
    /// logged and the rest are still published.
    async fn publish(&self, ids: &[Uuid]) {
        for &item_id in ids {
            if let Err(err) =
                intro_store::refresh(self.actions.as_ref(), self.media_segments.as_ref(), item_id)
                    .await
            {
                tracing::error!(%err, %item_id, "intro skipper: publishing media segments failed");
            }
        }
    }

    /// `AdjustIntroTimesAsync`: the pure adjustment, then an end not snapped
    /// to the episode end moved to the next silence (`AdjustIntroBasedOnSilence`)
    /// and to the nearest keyframe (`SnapToKeyframe`) within the window. A
    /// failed detection leaves the end where it is — for keyframes a
    /// deliberate divergence: upstream fails the episode there (`b9347eb`),
    /// over a refinement. A keyframe scan that timed out is the error, as
    /// upstream's `TimeoutException`.
    ///
    /// A `chapter_sourced` range sits on authored marks (8b861eb PR 1118): it
    /// takes the offsets and the snaps to the episode start and end, but no
    /// chapter, silence or keyframe snap. Otherwise chapter snapping follows
    /// `AdjustIntroBasedOnChapters`.
    pub(super) async fn adjust_intro_times(
        &self,
        item: &Item,
        mode: Mode,
        original: (f64, f64),
        config: &IntroSkipperConfig,
        chapter_sourced: bool,
    ) -> Result<(f64, f64), ProcessError> {
        let entry = &item.entry;
        let chapters: Vec<f64> = if !chapter_sourced && config.adjust_intro_based_on_chapters {
            item.chapters
                .iter()
                .map(|c| chapter_analyzer::seconds(c.start_position_ticks))
                .collect()
        } else {
            Vec::new()
        };
        let adjusted = adjust_times(config, mode, entry.duration, &chapters, original);
        let Some(window) = adjusted.window.filter(|_| !chapter_sourced) else {
            return Ok((adjusted.start, adjusted.end));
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
        Ok((adjusted.start, end))
    }

    /// `HasCachedFingerprint`: the window's print is on disk, under the key
    /// it shares (a recap's is the introduction's) or one an older version
    /// wrote under its own (PR 954). A print of any
    /// stream counts: whether it is still the item's audio is decided when it
    /// is read, and a mismatch costs one fresh print, not the item's place in
    /// the comparison (PR 971).
    async fn has_cached_print(&self, item: &Item, mode: Mode) -> bool {
        let (Some((start, end)), Some(print)) = (item.fingerprint_range(mode), print_mode(mode))
        else {
            return false;
        };
        let exists =
            |key| tokio::fs::try_exists(self.print_path(item.entry.episode_id, start, end, key));
        let shared = super::fingerprint_cache_mode(print);
        exists(shared).await.unwrap_or(false)
            || (shared != print && exists(print).await.unwrap_or(false))
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact arithmetic
mod tests {
    use super::*;

    fn cfg() -> IntroSkipperConfig {
        IntroSkipperConfig::default()
    }

    /// The pure Introduction adjustment (no silence or keyframe detection).
    fn adjusted(
        c: &IntroSkipperConfig,
        duration: f64,
        chapters: &[f64],
        original: (f64, f64),
    ) -> (f64, f64) {
        adjusted_as(c, Mode::Introduction, duration, original, chapters)
    }

    /// The pure adjustment for `mode`; `(0, 0)`, upstream's invalid
    /// `Segment`, when it leaves no range.
    fn adjusted_as(
        c: &IntroSkipperConfig,
        mode: Mode,
        duration: f64,
        original: (f64, f64),
        chapters: &[f64],
    ) -> (f64, f64) {
        let a = adjust_times(c, mode, duration, chapters, original);
        if intro_store::is_valid(a.start, a.end) {
            (a.start, a.end)
        } else {
            (0.0, 0.0)
        }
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
            source: ferrofin_model::intro_skipper::SegmentSource::Unknown,
            config_hash: String::new(),
        }
    }

    #[test]
    fn the_chain_follows_analyze_items_async() {
        use Analyzer::{Chapter as C, Chromaprint as P, RecapBlackFrame as R, Subtitle as S};
        use Category::{AnimeEpisode, Episode, Movie};
        let d = AnalyzerAction::Default;
        let plain = (false, false, false);
        assert_eq!(
            analyzer_chain(Mode::Introduction, Episode, true, d, plain),
            [C, P]
        );
        assert_eq!(
            analyzer_chain(Mode::Recap, AnimeEpisode, true, d, plain),
            [C, P]
        );
        assert_eq!(
            analyzer_chain(Mode::Introduction, Movie, true, d, plain),
            [C]
        );
        assert_eq!(analyzer_chain(Mode::Preview, Episode, true, d, plain), [C]);
        // Promotion: PreferChromaprint, and the action over it.
        assert_eq!(
            analyzer_chain(Mode::Introduction, Episode, true, d, (true, false, false)),
            [P, C]
        );
        assert_eq!(
            analyzer_chain(
                Mode::Introduction,
                Episode,
                true,
                AnalyzerAction::Chapter,
                (true, false, false)
            ),
            [C, P]
        );
        assert_eq!(
            analyzer_chain(Mode::Introduction, Episode, false, d, (true, false, false)),
            [C]
        );
        // `RunAnalyzerChainAsync` (`7a9b3b7` PR 1075): the subtitle analyzer
        // right after the chapter one, the recap black-frame fallback after
        // both, Chromaprint last unless promoted.
        assert_eq!(
            analyzer_chain(Mode::Recap, Episode, true, d, (false, true, true)),
            [C, S, R, P]
        );
        assert_eq!(
            analyzer_chain(Mode::Recap, Episode, true, d, (false, false, true)),
            [C, R, P]
        );
        assert_eq!(
            analyzer_chain(Mode::Recap, Episode, true, d, (true, true, true)),
            [P, C, S, R]
        );
        assert_eq!(
            analyzer_chain(Mode::Recap, Movie, true, d, (false, true, false)),
            [C, S]
        );
        assert_eq!(
            analyzer_chain(Mode::Preview, Episode, true, d, (false, true, true)),
            [C, S]
        );
    }

    /// `TestTimeAdjustmentHelper`'s chapter-sourced cases (8b861eb PR 1118):
    /// an intro from 60 s to a chapter mark at 90 s, with silence at 88.9 to
    /// 89.5 s and keyframes at 89.1 and 90.2 s. A chapter-sourced end stays on
    /// the mark (or takes only the end offset) and probes nothing; any other
    /// end moves to the silence, then to the keyframe nearest it.
    #[rstest::rstest]
    #[case::stays_on_the_mark(true, 0, 90.0, 0)]
    #[case::takes_the_end_offset(true, 3, 87.0, 0)]
    #[case::off_mark_end_moves(false, 0, 89.1, 2)]
    #[tokio::test]
    async fn a_chapter_sourced_end_stays_on_the_mark(
        #[case] chapter_sourced: bool,
        #[case] intro_end_offset: i32,
        #[case] end: f64,
        #[case] probes: usize,
    ) {
        use crate::intro_skipper::tests::{TWO_EPISODES, harness};
        let h = harness(&TWO_EPISODES, true, "{}", false).await;
        let ffmpeg = Arc::new(crate::ffmpeg::FakeFfmpeg {
            silences: vec![(88.9, 89.5)],
            keyframes: vec![89.1, 90.2],
            ..crate::ffmpeg::FakeFfmpeg::default()
        });
        let task = DetectSegmentsTask {
            ffmpeg: Arc::clone(&ffmpeg) as Arc<dyn crate::ffmpeg::FfmpegService>,
            ..h.task.clone()
        };
        let config = IntroSkipperConfig {
            intro_end_offset,
            ..cfg()
        };
        let mut item = Item::new(QueuedEpisode {
            duration: 1500.0,
            ..entry(1)
        });
        // A chapter at 88 s, which a snapped end moves to first.
        item.chapters = [0, 60, 88]
            .into_iter()
            .map(|seconds| ChapterInfo {
                start_position_ticks: seconds * 10_000_000,
                ..ChapterInfo::default()
            })
            .collect();
        let adjusted = task
            .adjust_intro_times(
                &item,
                Mode::Introduction,
                (60.0, 90.0),
                &config,
                chapter_sourced,
            )
            .await
            .expect("adjusted");
        assert_eq!(adjusted, (60.0, end));
        assert_eq!(ffmpeg.calls.load(Ordering::SeqCst), probes);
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
        // ...unless IncludeIntroStartOffsetWhenSnapping applies it there too.
        let snapping = IntroSkipperConfig {
            include_intro_start_offset_when_snapping: true,
            ..c.clone()
        };
        assert_eq!(adjusted(&snapping, 1800.0, &[], (1.5, 60.0)), (2.0, 57.0));
        // Otherwise the offsets apply; an end near the episode end snaps to it.
        assert_eq!(adjusted(&c, 1800.0, &[], (30.0, 1799.0)), (32.0, 1800.0));
        // Chapters inside the window win: start window is [t-2, t+5].
        assert_eq!(
            adjusted(&cfg(), 1800.0, &[34.0, 120.0], (30.0, 118.0)),
            (34.0, 120.0)
        );
        // A start not before the end leaves no segment.
        assert_eq!(adjusted(&c, 1800.0, &[], (30.0, 31.0)), (0.0, 0.0));
    }

    #[test]
    fn durations_follow_the_analyzer() {
        let entry = entry(1);
        assert_eq!(maximum_duration(&entry, Mode::Credits, &cfg()), 449.0);
        assert_eq!(maximum_duration(&entry, Mode::Introduction, &cfg()), 120.0);
        // `GetMinimumRegionDuration` (`52daa3a`): credits match at least
        // MinimumCreditsDuration, intros MinimumIntroDuration, recaps a card.
        let c = IntroSkipperConfig {
            minimum_intro_duration: 15,
            minimum_credits_duration: 40,
            maximum_intro_duration: 90,
            ..cfg()
        };
        let min = |mode| {
            compare_config(&c, mode)
                .expect("comparable")
                .min_region_duration
        };
        assert_eq!(min(Mode::Introduction), 15.0);
        assert_eq!(min(Mode::Credits), 40.0);
        assert_eq!(min(Mode::Recap), 3.0);
        // A joined intro run stays within MaximumIntroDuration (PR 1129).
        assert_eq!(
            compare_config(&c, Mode::Introduction)
                .expect("comparable")
                .max_intro_duration,
            90.0
        );
        // A negative MaximumFingerprintPointDifferences rejects every point.
        let none = IntroSkipperConfig {
            maximum_fingerprint_point_differences: -1,
            ..cfg()
        };
        assert!(compare_config(&none, Mode::Introduction).is_none());
    }

    /// `RefreshPreviewFromCreditsEndRecommendationAsync` (PR 1180): a tail
    /// after the last automatic credits segment counts when it is at least
    /// the preview minimum capped at 5 s and at most `MaximumPreviewDuration`;
    /// a user's credits, an episode without credits or a runtime count none.
    #[test]
    fn recurring_preview_tails_count_as_upstream() {
        let c = cfg();
        let id = Uuid::from_u128;
        let automatic = |end: f64| seg(Mode::Credits, end - 60.0, end);
        let user = StoredSegment {
            is_user_provided: true,
            ..automatic(1400.0)
        };
        let segments = HashMap::from([
            (id(1), vec![automatic(1300.0), automatic(1430.0)]),
            (id(2), vec![automatic(1435.0)]),
            (id(3), vec![automatic(1300.0)]),
            (id(4), vec![user]),
            (id(5), Vec::new()),
            (id(6), vec![automatic(1400.0)]),
        ]);
        let episodes: Vec<(Uuid, f64)> = (1..=6)
            .map(|n| (id(n), if n == 6 { 0.0 } else { 1440.0 }))
            .collect();
        // 1: 10 s after the last run; 2: 5 s, the cap; 3: 140 s, over the
        // default 120 s maximum.
        assert_eq!(recurring_preview_tails(&episodes, &segments, &c), 2);
        let short_minimum = IntroSkipperConfig {
            minimum_preview_duration: 2,
            maximum_preview_duration: 200,
            ..cfg()
        };
        assert_eq!(
            recurring_preview_tails(&episodes, &segments, &short_minimum),
            3
        );
    }

    /// The season's preview choice (PR 1180): stored, or before the copy of
    /// the plugin-wide switch that switch's for a season with an anime
    /// episode.
    #[test]
    fn a_seasons_preview_choice_falls_back_to_the_switch_for_anime() {
        let switch_on = IntroSkipperConfig {
            anime_preview_from_credits_end: true,
            ..cfg()
        };
        let anime = QueuedEpisode {
            category: Category::AnimeEpisode,
            ..entry(1)
        };
        let derives = |o: SeasonOverrides, e: &[QueuedEpisode], c: &IntroSkipperConfig| {
            season_inputs(&o, e, c).preview_from_credits_end
        };
        let unset = SeasonOverrides::default();
        assert!(derives(unset, &[entry(1), anime.clone()], &switch_on));
        assert!(!derives(unset, &[entry(1)], &switch_on));
        assert!(!derives(unset, std::slice::from_ref(&anime), &cfg()));
        let stored = |choice| SeasonOverrides {
            preview_from_credits_end: Some(choice),
            ..SeasonOverrides::default()
        };
        assert!(!derives(stored(false), &[anime], &switch_on));
        assert!(derives(stored(true), &[entry(1)], &cfg()));
    }

    #[test]
    fn settled_seasons() {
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
    }

    /// `TestRecapDetection.IsBetterCandidate_PrefersAnchoredRecapOnlyWhenAnchoring`:
    /// an anchored recap (start 28) and a 0:00 one share their end at 90.
    #[rstest::rstest]
    #[case(Mode::Recap, true, 28.0, 0.0, true)]
    #[case(Mode::Recap, true, 0.0, 28.0, false)]
    #[case(Mode::Recap, false, 28.0, 0.0, false)]
    #[case(Mode::Introduction, true, 28.0, 0.0, false)]
    fn an_anchored_recap_is_preferred_only_when_anchoring(
        #[case] mode: Mode,
        #[case] anchor: bool,
        #[case] candidate_start: f64,
        #[case] saved_start: f64,
        #[case] expected: bool,
    ) {
        let c = IntroSkipperConfig {
            anchor_recap_to_cold_open: anchor,
            end_snap_threshold: 2.0,
            ..cfg()
        };
        assert_eq!(
            is_better(
                TimeRange::new(candidate_start, 90.0),
                TimeRange::new(saved_start, 90.0),
                mode,
                &c
            ),
            expected
        );
    }

    /// `IsBetterCandidate_PrefersOnlyAnchorsThatSurviveStartSnapping`: the
    /// candidate preferred is the one whose start the time adjustment keeps.
    #[rstest::rstest]
    #[case(2.0, 1.0, 0.0, false, 0.0)]
    #[case(2.0, 0.0, 1.0, true, 0.0)]
    #[case(2.0, 2.0, 0.0, false, 0.0)]
    #[case(2.0, 2.001, 0.0, false, 0.0)]
    #[case(2.0, 2.002, 0.0, true, 2.002)]
    #[case(2.0, 0.0, 2.002, false, 2.002)]
    #[case(5.0, 4.0, 0.0, false, 0.0)]
    #[case(0.0, 0.001, 0.0, false, 0.0)]
    #[case(0.0, 0.002, 0.0, true, 0.002)]
    #[case(2.0, 28.0, 1.0, true, 28.0)]
    #[case(2.0, 1.0, 28.0, false, 28.0)]
    #[case(2.0, 28.0, 35.0, true, 28.0)]
    #[case(2.0, 35.0, 28.0, false, 28.0)]
    fn only_anchors_that_survive_the_start_snap_are_preferred(
        #[case] snap_threshold: f64,
        #[case] candidate_start: f64,
        #[case] saved_start: f64,
        #[case] expected_better: bool,
        #[case] expected_start: f64,
    ) {
        let c = IntroSkipperConfig {
            anchor_recap_to_cold_open: true,
            end_snap_threshold: snap_threshold,
            adjust_intro_based_on_chapters: false,
            adjust_intro_based_on_silence: false,
            snap_to_keyframe: false,
            intro_start_offset: 0,
            intro_end_offset: 0,
            ..cfg()
        };
        let (candidate, saved) = (
            TimeRange::new(candidate_start, 90.0),
            TimeRange::new(saved_start, 90.0),
        );
        let better = is_better(candidate, saved, Mode::Recap, &c);
        let kept = if better { candidate } else { saved };
        assert_eq!(better, expected_better);
        assert_eq!(
            adjusted(&c, 300.0, &[], (kept.start, kept.end)),
            (expected_start, 90.0)
        );
    }

    /// Chromaprint points at 1365/11025 s each, `count` of them from `base`.
    fn points(count: u32, base: u32, step: u32) -> Vec<u32> {
        (0..count)
            .map(|i| base.wrapping_add(i.wrapping_mul(step)))
            .collect()
    }

    fn consensus_episode(
        index: usize,
        number: i64,
        print: Vec<u32>,
        maximum: f64,
    ) -> ConsensusEpisode {
        ConsensusEpisode {
            index,
            number,
            id: Uuid::from_u128(u128::try_from(number).expect("number")),
            print: Arc::new(print),
            maximum,
            offset: 0.0,
            bounds: Vec::new(),
        }
    }

    fn consensus(
        episodes: &[ConsensusEpisode],
        candidates: &[(usize, TimeRange)],
    ) -> HashMap<usize, TimeRange> {
        consensus_until(episodes, candidates, &ScanCancel::new())
    }

    fn consensus_until(
        episodes: &[ConsensusEpisode],
        candidates: &[(usize, TimeRange)],
        stop: &ScanCancel,
    ) -> HashMap<usize, TimeRange> {
        let c = cfg();
        let cmp = compare_config(&c, Mode::Credits).expect("compare");
        confirm_local_consensus(
            episodes,
            &candidates.iter().copied().collect(),
            usize::try_from(c.settled_consensus_episodes()).expect("target"),
            PrintMode::Credits,
            &cmp,
            stop,
        )
        .0
    }

    /// `TestAudioFingerprinting.LocalConsensus_RejectsGroupsSupportedByOnlyOneEpisode`
    /// (PR 1113): episodes 1 and 2 share one pattern, 3 and 4 another, but
    /// episodes 2 and 3 are too short for credits that long, so each pattern
    /// is supported by one episode alone, and neither candidate stands.
    /// Upstream's candidates join no range; the second pair nearly repeats
    /// each episode's own pair range, so two groups of one episode each form,
    /// which only the two-episode minimum rejects.
    #[test]
    fn a_group_of_one_episode_confirms_nothing() {
        let durations = [1800.0, 15.0, 15.0, 1800.0];
        let first = points(251, 0x4000_0000 + 200 * 7919, 7919);
        let second = points(251, 0x6000_0000 + 200 * 6151, 6151);
        let episodes: Vec<ConsensusEpisode> = (1..=4u32)
            .map(|number| {
                let mut print = points(1200, 0x8000_0000 + number * 104_729, 3571);
                let pattern = if number <= 2 { &first } else { &second };
                print[200..451].copy_from_slice(pattern);
                let index = usize::try_from(number).expect("index") - 1;
                // `GetMaximumSegmentDuration` for credits.
                let maximum = (durations[index] - 1.0_f64).trunc();
                consensus_episode(index, i64::from(number), print, maximum)
            })
            .collect();
        for candidates in [
            [
                (0, TimeRange::new(0.0, 32.0)),
                (3, TimeRange::new(0.0, 32.0)),
            ],
            [
                (0, TimeRange::new(24.0, 55.0)),
                (3, TimeRange::new(24.0, 55.0)),
            ],
        ] {
            assert!(
                consensus(&episodes, &candidates).is_empty(),
                "{candidates:?}"
            );
        }
    }

    /// `TestCreditsPass`'s season for the shared-preview vote: 1000 s
    /// episodes whose 450 s credits window holds 3600 points, sharing an
    /// ending from point 1600 to `ending_last`; the `sharers` also share the
    /// preview after it from point 3330 to the end, as a story arc's
    /// episodes do (`EndingThenArcPreview`).
    fn arc_season(count: i64, ending_last: u32, sharers: &[i64]) -> Vec<VoteEpisode> {
        (1..=count)
            .map(|number| {
                let own = u32::try_from(number)
                    .expect("number")
                    .wrapping_mul(0x9E37_79B9);
                let print: Vec<u32> = (0..3600u32)
                    .map(|i| {
                        if (1600..=ending_last).contains(&i) {
                            0x4000_0000u32.wrapping_add(i.wrapping_mul(7919))
                        } else if i >= 3330 && sharers.contains(&number) {
                            0x6000_0000u32.wrapping_add(i.wrapping_mul(6151))
                        } else {
                            i.wrapping_mul(2_654_435_761) ^ own
                        }
                    })
                    .collect();
                VoteEpisode {
                    index: usize::try_from(number - 1).expect("index"),
                    number,
                    print: Arc::new(print),
                    maximum: 999.0,
                    offset: 550.0,
                    window_end: 1000.0,
                    bounds: Vec::new(),
                }
            })
            .collect()
    }

    /// Each episode's candidate as the comparison keeps it: the longest
    /// region any partner shares with it, in file seconds.
    fn longest_shared(episodes: &[VoteEpisode]) -> HashMap<usize, TimeRange> {
        let cmp = compare_config(&cfg(), Mode::Credits).expect("compare");
        let mut found: HashMap<usize, TimeRange> = HashMap::new();
        for episode in episodes {
            for partner in episodes.iter().filter(|p| p.index != episode.index) {
                let (Some(shared), _) =
                    compare_episodes(&episode.print, &partner.print, PrintMode::Credits, &cmp)
                else {
                    continue;
                };
                let shared = TimeRange::new(shared.start + 550.0, shared.end + 550.0);
                if found
                    .get(&episode.index)
                    .is_none_or(|f| shared.end - shared.start > f.end - f.start)
                {
                    found.insert(episode.index, shared);
                }
            }
        }
        found
    }

    fn vote(episodes: &[VoteEpisode], found: &mut HashMap<usize, TimeRange>) -> HashSet<usize> {
        vote_until(episodes, found, &ScanCancel::new())
    }

    fn vote_until(
        episodes: &[VoteEpisode],
        found: &mut HashMap<usize, TimeRange>,
        stop: &ScanCancel,
    ) -> HashSet<usize> {
        let cmp = compare_config(&cfg(), Mode::Credits).expect("compare");
        end_before_shared_previews(
            episodes,
            found,
            (5.0, 15.0, 120.0),
            (PrintMode::Credits, &cmp),
            stop,
        )
    }

    /// `PreviewMusicSharedByOneArc_StaysOutOfTheCreditsInAPreviewSeason`:
    /// episodes 2 and 3 share the preview music, so their pair matches the
    /// ending and the preview as one region to the end; the neighbours
    /// outvote it and their credits end where the ending does.
    #[test]
    fn a_preview_one_arc_shares_is_voted_out_of_the_credits() {
        let episodes = arc_season(5, 3300, &[2, 3]);
        let mut found = longest_shared(&episodes);
        let ending_end = 550.0 + 3300.0 * ferrofin_chromaprint::SAMPLE_DURATION;
        assert!(found[&1].end > 995.0, "{found:?}");
        // Stopped, it compares no pair, so nobody votes.
        let stop = ScanCancel::new();
        stop.cancel();
        assert_eq!(vote_until(&episodes, &mut found, &stop), HashSet::new());
        let changed = vote(&episodes, &mut found);
        assert_eq!(changed, HashSet::from([1, 2]));
        for (index, range) in &found {
            assert!((range.end - ending_end).abs() <= 0.5, "{index}: {range:?}");
        }
    }

    /// `EndingToTheEndOfEveryEpisode_InAPreviewSeason_KeepsTheCreditsToTheEnd`
    /// and `PreviewMusicSharedByOneArc_WithTooFewVotes_KeepsTheLongestMatch`:
    /// every neighbour reaching the end keeps the credits there, and two
    /// partners are under the three votes a cut needs.
    #[rstest::rstest]
    #[case::ending_to_the_end(5, 3599, &[])]
    #[case::too_few_votes(3, 3300, &[1, 2])]
    fn the_vote_keeps_credits_without_a_majority_before_the_end(
        #[case] count: i64,
        #[case] ending_last: u32,
        #[case] sharers: &[i64],
    ) {
        let episodes = arc_season(count, ending_last, sharers);
        let before = longest_shared(&episodes);
        let mut found = before.clone();
        assert!(vote(&episodes, &mut found).is_empty());
        assert_eq!(found, before);
        assert!(found[&0].end > 995.0, "{found:?}");
    }

    /// The consensus keeps what neighbouring episodes share, a mid-season
    /// theme change included (two comparable groups lower the target to the
    /// smaller), and drops a region only one neighbour shares beside a group
    /// of three quarters of the season.
    #[test]
    fn a_local_group_confirms_its_candidates() {
        let (opening, theme) = (
            points(201, 0x4000_0000, 7919),
            points(201, 0x6000_0000, 6151),
        );
        let other = points(151, 0x2000_0000, 5003);
        let season = |patterns: &[&[(usize, &Vec<u32>)]]| -> Vec<ConsensusEpisode> {
            patterns
                .iter()
                .zip(1..)
                .map(|(shared, number)| {
                    let mut print = points(1200, 0x8000_0000 + number * 104_729, 3571);
                    for (at, pattern) in *shared {
                        print[*at..*at + pattern.len()].copy_from_slice(pattern);
                    }
                    let index = usize::try_from(number).expect("index") - 1;
                    consensus_episode(index, i64::from(number), print, 600.0)
                })
                .collect()
        };
        let shared = |episodes: &[ConsensusEpisode], pairs: &[(usize, usize)]| {
            let cmp = compare_config(&cfg(), Mode::Credits).expect("compare");
            let mut found = Vec::new();
            for &(left, right) in pairs {
                let (a, b) = compare_episodes(
                    &episodes[left].print,
                    &episodes[right].print,
                    PrintMode::Credits,
                    &cmp,
                );
                found.push((left, a.expect("shared")));
                found.push((right, b.expect("shared")));
            }
            found
        };
        // A theme change after episode 2: both themes stand.
        let changed = season(&[
            &[(200, &opening)],
            &[(200, &opening)],
            &[(200, &theme)],
            &[(200, &theme)],
        ]);
        let candidates = shared(&changed, &[(0, 1), (2, 3)]);
        assert_eq!(consensus(&changed, &candidates).len(), 4);
        // Five of six share the opening; the sixth shares another region
        // only with the fifth.
        let both = [(200, &opening), (700, &other)];
        let (first, sixth) = ([(200, &opening)], [(700, &other)]);
        let lone = season(&[&first, &first, &first, &first, &both, &sixth]);
        let candidates = shared(&lone, &[(0, 1), (2, 3), (3, 4), (4, 5)]);
        let mut by_episode: HashMap<usize, TimeRange> = HashMap::new();
        for (index, range) in candidates {
            if by_episode
                .get(&index)
                .is_none_or(|kept| range.duration() > kept.duration())
            {
                by_episode.insert(index, range);
            }
        }
        let candidates: Vec<(usize, TimeRange)> = by_episode.into_iter().collect();
        let confirmed = consensus(&lone, &candidates);
        assert_eq!(confirmed.len(), 5, "{confirmed:?}");
        assert!(!confirmed.contains_key(&5));

        // Stopped, it compares no pair, so nothing is confirmed.
        let stop = ScanCancel::new();
        stop.cancel();
        let confirmed = consensus_until(&lone, &candidates, &stop);
        assert!(confirmed.is_empty(), "{confirmed:?}");
    }

    /// A comparison on the blocking pool is told to stop once the pass that
    /// awaits it is dropped, which does not end it.
    #[tokio::test]
    async fn a_dropped_comparison_is_told_to_stop() {
        let (started, running) = tokio::sync::oneshot::channel();
        let (told, stopped) = tokio::sync::oneshot::channel();
        let comparison = compare_on_blocking_pool(move |stop| {
            let _ = started.send(());
            // Gives up after 10 s or so: one never told would hang the test.
            for _ in 0..1000 {
                if stop.is_cancelled() {
                    let _ = told.send(());
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        tokio::select! {
            biased;
            _ = comparison => panic!("the comparison ended on its own"),
            _ = running => {}
        }
        stopped.await.expect("told to stop");
    }

    /// `useLocalConsensus`: on for a mode reset for a settled season, and for
    /// one the last settled run covered that still has an episode to analyse;
    /// never with the setting off.
    #[test]
    fn the_consensus_runs_for_a_settled_reanalysis() {
        let items: Vec<Item> = (1..=3).map(|n| Item::new(entry(n))).collect();
        let ids: HashSet<Uuid> = items.iter().map(|i| i.entry.episode_id).collect();
        let covered = SeasonState {
            settled_episode_ids: ids,
            ..SeasonState::default()
        };
        let on = cfg();
        let off = IntroSkipperConfig {
            use_settled_season_chromaprint_consensus: false,
            ..cfg()
        };
        let intro = Mode::Introduction;
        assert!(uses_consensus(&on, intro, (true, &[intro]), None, &items));
        assert!(!uses_consensus(&off, intro, (true, &[intro]), None, &items));
        assert!(uses_consensus(
            &on,
            intro,
            (true, &[]),
            Some(&covered),
            &items
        ));
        assert!(!uses_consensus(
            &on,
            intro,
            (false, &[]),
            Some(&covered),
            &items
        ));
        assert!(!uses_consensus(&on, intro, (true, &[]), None, &items));
        let mut analysed = items;
        for item in &mut analysed {
            item.set(intro, EpisodeState::Analyzed);
        }
        assert!(!uses_consensus(
            &on,
            intro,
            (true, &[]),
            Some(&covered),
            &analysed
        ));
    }

    /// `TestTimeAdjustmentHelper.StartAndEndOffsets` (intro-skipper
    /// `e29a760`), its configuration: a 2 s snap threshold and window, no
    /// chapter/silence/keyframe snapping.
    #[rstest::rstest]
    // start within snap threshold: snapped to 0, then offset applied
    #[case(2, true, 0, 60.0, (1.2, 10.0), (2.0, 10.0))]
    // start at 0: offset applied when opted in
    #[case(2, true, 0, 60.0, (0.0, 10.0), (2.0, 10.0))]
    // start at 0: offset not applied when snapping and option is off
    #[case(2, false, 0, 60.0, (0.0, 10.0), (0.0, 10.0))]
    // offset consumes the whole intro: invalid segment
    #[case(2, true, 0, 60.0, (1.0, 2.0), (0.0, 0.0))]
    // not snapping: offset always applied
    #[case(2, false, 0, 60.0, (5.0, 12.0), (7.0, 12.0))]
    // negative start snaps to 0; end offset cannot push end past 0 or duration
    #[case(0, false, 100, 30.0, (-5.0, 200.0), (0.0, 30.0))]
    fn time_adjustment_helper_cases(
        #[case] start_offset: i32,
        #[case] include_start_offset_when_snapping: bool,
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
            include_intro_start_offset_when_snapping: include_start_offset_when_snapping,
            intro_end_offset: end_offset,
            ..cfg()
        };
        assert_eq!(adjusted(&c, duration, &[], original), expected);
    }

    /// `TestTimeAdjustmentHelper` (intro-skipper `148e6f6`): the credits
    /// offsets, fractional, apply to Credits alone; the end one at the episode
    /// end only with `IncludeCreditsEndOffsetWhenSnapping`; Recap, Preview and
    /// Commercial take no offset.
    #[test]
    fn credits_offsets_and_the_modes_without_offsets() {
        let plain = IntroSkipperConfig {
            adjust_intro_based_on_chapters: false,
            adjust_intro_based_on_silence: false,
            snap_to_keyframe: false,
            ..cfg()
        };
        // CreditsOffsets_PreserveFractionalSeconds
        let c = IntroSkipperConfig {
            end_snap_threshold: 0.0,
            credits_start_offset: 0.5,
            credits_end_offset: 1.5,
            ..plain.clone()
        };
        assert_eq!(
            adjusted_as(&c, Mode::Credits, 200.0, (60.0, 90.0), &[]),
            (60.5, 88.5)
        );
        // CreditsEndOffsetWhenSnapping_IsOptIn
        for (include, expected_end) in [(true, 98.5), (false, 100.0)] {
            let c = IntroSkipperConfig {
                end_snap_threshold: 0.2,
                credits_end_offset: 1.5,
                include_credits_end_offset_when_snapping: include,
                ..plain.clone()
            };
            let (_, end) = adjusted_as(&c, Mode::Credits, 100.0, (60.0, 99.9), &[]);
            assert_eq!(end, expected_end, "include {include}");
        }
        // PlaybackOffsets_AreLimitedToIntroductionAndCredits
        let c = IntroSkipperConfig {
            intro_start_offset: 2,
            intro_end_offset: 3,
            credits_start_offset: 4.0,
            credits_end_offset: 5.0,
            ..plain
        };
        for mode in [Mode::Recap, Mode::Preview, Mode::Commercial] {
            assert_eq!(
                adjusted_as(&c, mode, 200.0, (60.0, 90.0), &[]),
                (60.0, 90.0),
                "{mode:?}"
            );
        }
        // The credits start offset applies to a snapped start without opting in.
        assert_eq!(
            adjusted_as(&c, Mode::Credits, 200.0, (1.0, 90.0), &[]),
            (4.0, 85.0)
        );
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

    /// A verifier over `c` whose judgements of these records are given.
    fn seeded<'a>(
        c: &'a IntroSkipperConfig,
        (states, season): (&'a HashMap<Mode, SeasonState>, &'a SeasonInputs),
        judged: Vec<(Judged, ModeCheck)>,
    ) -> Verifier<'a> {
        Verifier {
            config: c,
            ffmpeg_valid: true,
            season: (season, ""),
            states,
            judged: judged.into_iter().collect(),
        }
    }

    /// `QueueVerifier.Classify`'s states, including
    /// `VerifyQueueAsync_ReopensNoSegments_WhenChromaprintBecomesAvailable`
    /// (a hash mismatch reopens what the old hash recorded): the episode's
    /// own record decides, whatever hash its segments carry.
    #[test]
    fn verify_queue_derives_states_from_the_snapshot() {
        let item = entry(1);
        let id = item.episode_id;
        let record = AnalysisRecord {
            config_hash: "STORED".to_owned(),
            ..AnalysisRecord::default()
        };
        let records = HashMap::from([((id, Mode::Introduction), record)]);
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
            keep: "KEEP".to_owned(),
            kept: None,
            confirm: None,
            source_check: None,
            current: false,
            conventional_current: false,
        };
        let (c, states, season) = (cfg(), HashMap::new(), SeasonInputs::default());
        let derive = |segments: &[StoredSegment], matches: bool| {
            let mut derived = Item::new(item.clone());
            let key = (Mode::Introduction, Some(("STORED".to_owned(), None)));
            let mut verifier = seeded(&c, (&states, &season), vec![(key, check(matches))]);
            derive_states(&mut derived, segments, &modes, &records, &mut verifier);
            derived.get(Mode::Introduction)
        };
        let automatic = [StoredSegment {
            config_hash: "STORED".to_owned(),
            ..seg(Mode::Introduction, 0.0, 30.0)
        }];
        // A row a subtitle-only rerun or a sat-out pass kept under another
        // hash.
        let kept = [StoredSegment {
            config_hash: "BEFORE".to_owned(),
            ..seg(Mode::Introduction, 0.0, 30.0)
        }];
        let user = [StoredSegment {
            is_user_provided: true,
            source: ferrofin_model::intro_skipper::SegmentSource::User,
            ..seg(Mode::Introduction, 0.0, 30.0)
        }];
        assert_eq!(derive(&[], true), EpisodeState::NoSegments);
        assert_eq!(derive(&[], false), EpisodeState::NotAnalyzed);
        assert_eq!(derive(&automatic, true), EpisodeState::Analyzed);
        assert_eq!(derive(&automatic, false), EpisodeState::NotAnalyzed);
        assert_eq!(derive(&kept, true), EpisodeState::Analyzed);
        assert_eq!(derive(&user, false), EpisodeState::UserProvided);
        let restored = [seg(Mode::Introduction, 0.0, 30.0)];
        assert_eq!(restored[0].config_hash, "");
        assert_eq!(derive(&restored, true), EpisodeState::Analyzed);
        assert_eq!(derive(&restored, false), EpisodeState::NotAnalyzed);
        // Without a record: never analysed, whatever it holds.
        let mut other = Item::new(entry(2));
        let mut verifier = seeded(&c, (&states, &season), Vec::new());
        derive_states(&mut other, &automatic, &modes, &records, &mut verifier);
        assert_eq!(other.get(Mode::Introduction), EpisodeState::NotAnalyzed);
    }

    /// `QueueVerifier.Judge`'s `SubtitleOnly` verdict (`7a9b3b7` PR 1075):
    /// a Recap hash that changed only in its subtitle settings (the pattern,
    /// the languages, detection turned on or off) marks each item the season
    /// recorded to rerun subtitle detection alone; any other change runs the
    /// full chain, and a new item or a user's segment is never marked.
    #[rstest::rstest]
    #[case::pattern(true, |c: &mut IntroSkipperConfig| "recap".clone_into(&mut c.subtitle_recap_pattern), true)]
    #[case::languages(true, |c: &mut IntroSkipperConfig| "deu".clone_into(&mut c.subtitle_languages), true)]
    #[case::detection_off(true, |c: &mut IntroSkipperConfig| c.enable_subtitle_recap_detection = false, true)]
    #[case::detection_on(false, |c: &mut IntroSkipperConfig| c.enable_subtitle_recap_detection = true, true)]
    #[case::conventional(true, |c: &mut IntroSkipperConfig| c.minimum_recap_duration += 1, false)]
    #[case::both(true, |c: &mut IntroSkipperConfig| { "recap".clone_into(&mut c.subtitle_recap_pattern); c.full_length_chapters = true; }, false)]
    fn a_subtitle_settings_change_marks_the_recorded_items(
        #[case] detection_before: bool,
        #[case] change: fn(&mut IntroSkipperConfig),
        #[case] subtitle_only: bool,
    ) {
        let before = IntroSkipperConfig {
            enable_subtitle_recap_detection: detection_before,
            ..IntroSkipperConfig::default()
        };
        let mut after = before.clone();
        change(&mut after);
        let season = SeasonInputs::default();
        let (recorded, new, user) = (entry(1), entry(2), entry(3));
        let record = AnalysisRecord {
            config_hash: config_hash::analysis(
                &before,
                Mode::Recap,
                AnalyzerAction::Default,
                true,
                &season,
            ),
            ..AnalysisRecord::default()
        };
        let check = check_mode(
            &after,
            Mode::Recap,
            (AnalyzerAction::Default, Some(&record)),
            true,
            (&season, ""),
        );
        assert_eq!(check.reason, Reason::ConfigHashChanged);
        assert_eq!(check.subtitle_only(), subtitle_only);
        let records = HashMap::from([
            ((recorded.episode_id, Mode::Recap), record.clone()),
            ((user.episode_id, Mode::Recap), record),
        ]);
        let states = HashMap::new();
        let derive = |e: QueuedEpisode, segments: &[StoredSegment]| {
            let mut item = Item::new(e);
            let mut verifier = seeded(&after, (&states, &season), Vec::new());
            derive_states(&mut item, segments, &[Mode::Recap], &records, &mut verifier);
            (item.get(Mode::Recap), item.subtitle_only(Mode::Recap))
        };
        assert_eq!(
            derive(recorded, &[]),
            (EpisodeState::NotAnalyzed, subtitle_only)
        );
        assert_eq!(derive(new, &[]), (EpisodeState::NotAnalyzed, false));
        let users = [StoredSegment {
            is_user_provided: true,
            source: SegmentSource::User,
            ..seg(Mode::Recap, 0.0, 30.0)
        }];
        assert_eq!(derive(user, &users), (EpisodeState::UserProvided, false));
    }

    /// A season recorded under `config` in Introduction and Recap (subtitle
    /// detection as `config` has it), each record with its version; the item
    /// verified with its `media` and sidecar versions.
    fn file_verdict(
        (config, recorded_under): (&IntroSkipperConfig, &IntroSkipperConfig),
        records: &[(Mode, Option<i64>)],
        (media, sidecars): (Option<i64>, Option<i64>),
    ) -> (FileVerdict, Item) {
        let season = SeasonInputs::default();
        let mut item = Item::new(entry(1));
        let id = item.entry.episode_id;
        // Recorded while the mode detected from subtitles: the sidecars'.
        let records: HashMap<(Uuid, Mode), AnalysisRecord> = records
            .iter()
            .map(|&(mode, file_version)| {
                let record = AnalysisRecord {
                    config_hash: config_hash::analysis(
                        recorded_under,
                        mode,
                        AnalyzerAction::Default,
                        true,
                        &season,
                    ),
                    file_version,
                    keep_hash: Some(config_hash::keep(
                        mode,
                        AnalyzerAction::Default,
                        true,
                        &season,
                        "",
                    )),
                };
                ((id, mode), record)
            })
            .collect();
        let detecting: Vec<Mode> = [Mode::Recap, Mode::Preview]
            .into_iter()
            .filter(|&m| config.active_subtitle_pattern(m, None).is_some())
            .collect();
        item.file_version = media;
        item.subtitle_file_version = if detecting.is_empty() { None } else { sidecars };
        let states = HashMap::new();
        let mut verifier = seeded(config, (&states, &season), Vec::new());
        let verdict = classify_file_versions(&item, &detecting, (&records, &mut verifier));
        (verdict, item)
    }

    fn subtitle_recap() -> IntroSkipperConfig {
        IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            ..IntroSkipperConfig::default()
        }
    }

    /// `VerifyQueueAsync_ReopensItem_WhenFileVersionChanged`,
    /// `VerifyQueueAsync_FlagsChangedFile_FromRecordOfAModeNotInTheRun` and
    /// `VerifyQueueAsync_KeepsItemSettled_WhenFileVersionMatchesOrIsUnknown`:
    /// a record of another media version shows a replaced file, whatever mode
    /// it is of; a matching one confirms the file, and one without a version
    /// is stamped, unless the file changed. Without a media version nothing
    /// can show a replaced file.
    #[rstest::rstest]
    #[case::changed(&[(Mode::Introduction, Some(1))], Some(2), (true, false))]
    #[case::changed_elsewhere(&[(Mode::Introduction, None), (Mode::Credits, Some(1))], Some(2), (true, false))]
    #[case::matches(&[(Mode::Introduction, Some(2)), (Mode::Credits, Some(2))], Some(2), (false, false))]
    #[case::unversioned(&[(Mode::Introduction, None), (Mode::Credits, Some(2))], Some(2), (false, true))]
    #[case::no_media_version(&[(Mode::Introduction, Some(1))], None, (false, false))]
    #[case::no_media_version_unversioned(&[(Mode::Introduction, None)], None, (false, false))]
    fn a_record_of_another_media_version_shows_a_replaced_file(
        #[case] records: &[(Mode, Option<i64>)],
        #[case] media: Option<i64>,
        #[case] expected: (bool, bool),
    ) {
        let c = IntroSkipperConfig::default();
        let (verdict, _) = file_verdict((&c, &c), records, (media, None));
        assert_eq!((verdict.changed, verdict.unversioned), expected);
        assert!(verdict.reopened.is_empty() && verdict.subtitle_only.is_empty());
    }

    /// `VerifyQueueAsync_SubtitleDetectingRecord_ReopensOnlyItsMode`: a
    /// changed sidecar reopens only the Recap that reads it, never resetting
    /// the file, also when the last sidecar is removed. Recap reruns
    /// subtitle detection alone only while the Introduction record confirms
    /// the media version; without a media version nothing can, and it runs
    /// its full chain. With detection turned off since, the record still
    /// carries the sidecars but no longer reads as a media version, so the
    /// versions reopen nothing: the hash's subtitle-only verdict does
    /// (`a_subtitle_settings_change_marks_the_recorded_items`), and no file
    /// is reset. `Keep_SidecarChangeReopensKeptRecapForItsFullChain`: a kept
    /// result whose other settings drifted runs its full chain.
    #[rstest::rstest]
    // (detection after, recorded under drifted settings, the sidecar version now, media) → (subtitle-only, reopened)
    #[case::rewrite(true, false, Some(11), Some(2), (true, false))]
    #[case::rewrite_without_media(true, false, Some(11), None, (false, true))]
    #[case::delete_without_media(true, false, None, None, (false, true))]
    #[case::detection_off(false, false, None, Some(2), (false, false))]
    #[case::detection_off_rewrite(false, false, Some(11), Some(2), (false, false))]
    #[case::kept_drift(true, true, Some(11), Some(2), (false, true))]
    fn a_sidecar_change_reopens_only_its_mode(
        #[case] detection_after: bool,
        #[case] drifted: bool,
        #[case] sidecars: Option<i64>,
        #[case] media: Option<i64>,
        #[case] expected: (bool, bool),
    ) {
        let before = subtitle_recap();
        let recorded_under = IntroSkipperConfig {
            full_length_chapters: drifted,
            ..before.clone()
        };
        let after = IntroSkipperConfig {
            enable_subtitle_recap_detection: detection_after,
            keep_existing_analysis: drifted,
            ..before
        };
        // Recorded with a sidecar (version 10, which carries the media
        // version 2); Introduction with the media version.
        let records = [(Mode::Introduction, media), (Mode::Recap, Some(10))];
        let (verdict, mut item) =
            file_verdict((&after, &recorded_under), &records, (media, sidecars));
        assert!(!verdict.changed && !verdict.unversioned, "{verdict:?}");
        assert_eq!(
            (
                verdict.subtitle_only == [Mode::Recap],
                verdict.reopened == [Mode::Recap]
            ),
            expected
        );
        item.set(Mode::Introduction, EpisodeState::NoSegments);
        item.set(Mode::Recap, EpisodeState::NoSegments);
        apply_file_verdict(&mut item, &[Mode::Introduction, Mode::Recap], &verdict);
        assert_eq!(item.get(Mode::Introduction), EpisodeState::NoSegments);
        let reopened = expected.0 || expected.1;
        assert_eq!(
            item.get(Mode::Recap),
            if reopened {
                EpisodeState::NotAnalyzed
            } else {
                EpisodeState::NoSegments
            }
        );
        assert_eq!(item.subtitle_only(Mode::Recap), expected.0);
    }

    /// `Keep_ReplacedMediaResetsRecapOnlyItem` and
    /// `AnalyzeItemsAsync_ReplacedFileInARecapOnlyLibrary_DropsTheOldFilesRecap`:
    /// with only Recap and Preview records, nothing confirms the media
    /// version, so a mismatch they cannot tell from a sidecar change resets
    /// the file; and a record of a current hash, whose version is the media
    /// one, shows it directly. A user's segment keeps its mode.
    #[rstest::rstest]
    // (recorded under drifted settings, detection on at record time, after) and the modes recorded
    #[case::kept_records((true, false, false), &[Mode::Recap, Mode::Preview])]
    #[case::detection_stays_on((false, true, true), &[Mode::Recap])]
    #[case::detection_turned_off((false, true, false), &[Mode::Recap])]
    fn a_recap_record_alone_resets_a_replaced_file(
        #[case] (drifted, detection_before, detection): (bool, bool, bool),
        #[case] modes: &[Mode],
    ) {
        let recorded_under = IntroSkipperConfig {
            full_length_chapters: drifted,
            enable_subtitle_recap_detection: detection_before,
            ..IntroSkipperConfig::default()
        };
        let after = IntroSkipperConfig {
            keep_existing_analysis: drifted,
            enable_subtitle_recap_detection: detection,
            ..IntroSkipperConfig::default()
        };
        let records: Vec<(Mode, Option<i64>)> = modes.iter().map(|&m| (m, Some(1))).collect();
        let (verdict, mut item) =
            file_verdict((&after, &recorded_under), &records, (Some(2), Some(2)));
        assert!(verdict.changed, "{verdict:?}");
        item.set(Mode::Preview, EpisodeState::UserProvided);
        item.mark_subtitle_only(Mode::Recap);
        apply_file_verdict(&mut item, &[Mode::Recap, Mode::Preview], &verdict);
        assert!(item.file_changed);
        assert_eq!(item.get(Mode::Recap), EpisodeState::NotAnalyzed);
        assert!(!item.subtitle_only(Mode::Recap));
        assert_eq!(item.get(Mode::Preview), EpisodeState::UserProvided);
    }

    /// `QueueVerifier.Judge` (PR 947/948): an empty or missing record is no
    /// stored state; Chromaprint availability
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
        let hash = |valid| {
            config_hash::analysis(
                &c,
                Mode::Introduction,
                AnalyzerAction::Default,
                valid,
                &SeasonInputs::default(),
            )
        };
        // `changed`: a hash of other settings.
        let stored = match stored_with_chromaprint {
            Some(true) => hash(true),
            Some(false) if ffmpeg_valid => "OTHER".to_owned(),
            Some(false) => hash(false),
            None => String::new(),
        };
        let record = AnalysisRecord {
            config_hash: stored.clone(),
            ..AnalysisRecord::default()
        };
        let inputs = (&SeasonInputs::default(), "");
        let of = (AnalyzerAction::Default, Some(&record));
        let checked = check_mode(&c, Mode::Introduction, of, ffmpeg_valid, inputs);
        assert_eq!(
            (
                checked.reason,
                checked.action,
                checked.stored,
                checked.expected,
                checked.source_check
            ),
            (
                reason,
                AnalyzerAction::Default,
                stored,
                hash(expected_with_chromaprint),
                None
            )
        );
        assert_eq!(checked.kept, None, "the option is off");
        // No record at all reads as an empty one.
        let none = (AnalyzerAction::Default, None);
        assert_eq!(
            check_mode(&c, Mode::Introduction, none, ffmpeg_valid, inputs).reason,
            Reason::NoStoredState
        );
    }

    /// `VerifyQueueAsync_RecordFromTheOtherChapterSource_SettlesPendingTheCheck`
    /// and `…_NoneAction_HasNoChapterSourceCheck` (PR 1093): a hash these
    /// settings give the other chapter source settles the mode, flagged for the
    /// check with the current hash; one recorded with Chromaprint settles while
    /// it is unavailable, unchecked; a None action is not checked.
    #[rstest::rstest]
    #[case::checked(AnalyzerAction::Default, true, true, Reason::None, true)]
    #[case::chromaprint_lost(AnalyzerAction::Default, true, false, Reason::None, false)]
    #[case::still_without(AnalyzerAction::Default, false, false, Reason::None, true)]
    #[case::none_action(AnalyzerAction::None, true, true, Reason::ConfigHashChanged, false)]
    fn a_record_from_the_other_chapter_source_settles_pending_the_check(
        #[case] action: AnalyzerAction,
        #[case] stored_with_chromaprint: bool,
        #[case] ffmpeg_valid: bool,
        #[case] reason: Reason,
        #[case] checked: bool,
    ) {
        let embedded = IntroSkipperConfig {
            use_embedded_chapters_for_analysis: true,
            ..cfg()
        };
        let table_hash = config_hash::analysis(
            &cfg(),
            Mode::Introduction,
            action,
            stored_with_chromaprint,
            &SeasonInputs::default(),
        );
        let record = AnalysisRecord {
            config_hash: table_hash.clone(),
            ..AnalysisRecord::default()
        };
        let check = check_mode(
            &embedded,
            Mode::Introduction,
            (action, Some(&record)),
            ffmpeg_valid,
            (&SeasonInputs::default(), ""),
        );
        assert_eq!(check.reason, reason);
        assert_eq!(check.stored, table_hash);
        assert_eq!(
            check.source_check,
            checked.then(|| config_hash::analysis(
                &embedded,
                Mode::Introduction,
                action,
                ffmpeg_valid,
                &SeasonInputs::default()
            ))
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
        let (items, _) = h
            .task
            .verify_queue(
                entries,
                &modes(&config),
                &states,
                &config,
                true,
                (&SeasonInputs::default(), ""),
            )
            .await
            .expect("verify");
        assert_eq!(items.len(), verified);
    }

    /// intro-skipper `e1c9d80`: a find the offsets consume stores nothing,
    /// takes away the item's automatic segment of the mode an earlier pass
    /// stored and published, and leaves the item with none.
    #[tokio::test]
    async fn a_find_the_offsets_consume_leaves_no_segment() {
        use crate::intro_skipper::tests::{EP_A, TWO_EPISODES, harness, intros_of};
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let config = IntroSkipperConfig {
            intro_start_offset: 2,
            include_intro_start_offset_when_snapping: true,
            ..cfg()
        };
        let mut item = Item::new(QueuedEpisode {
            episode_id: EP_A,
            ..entry(1)
        });
        // Snapped to 0 and moved by the offset, an earlier find was stored
        // and published.
        h.task
            .store_found(
                &mut item,
                Mode::Introduction,
                &[(1.0, 30.0)],
                &config,
                false,
                SegmentSource::Chromaprint,
            )
            .await
            .expect("store");
        let stored = h.task.actions.segments(EP_A).await.expect("segments");
        assert_eq!((stored[0].start, stored[0].end), (2.0, 30.0));
        intro_store::refresh(
            h.task.actions.as_ref(),
            h.task.media_segments.as_ref(),
            EP_A,
        )
        .await
        .expect("publish");
        assert_eq!(intros_of(&h.segments, EP_A).await.len(), 1);

        h.task
            .store_found(
                &mut item,
                Mode::Introduction,
                &[(1.0, 2.0)],
                &config,
                false,
                SegmentSource::Chromaprint,
            )
            .await
            .expect("store");
        assert_eq!(item.get(Mode::Introduction), EpisodeState::NoSegments);
        let left = h.task.actions.segments(EP_A).await.expect("segments");
        assert!(left.is_empty(), "{left:?}");
        let published = intros_of(&h.segments, EP_A).await;
        assert!(published.is_empty(), "{published:?}");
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
    // PR 1180: the removed plugin-wide switch decides only an anime season's
    // previews (and only until the migration copies it); this one is not.
    #[case::anime_preview_switch(
        |c: &mut IntroSkipperConfig| c.anime_preview_from_credits_end = !c.anime_preview_from_credits_end,
        &[]
    )]
    // PR 1102: credits read `MinimumCreditsDuration`, not the intro minimum.
    #[case::minimum_intro(
        |c: &mut IntroSkipperConfig| c.minimum_intro_duration += 1,
        &[Mode::Introduction]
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
        let inputs = season_inputs(&SeasonOverrides::default(), &entries, &config);
        let (items, _) = h
            .task
            .verify_queue(entries, &modes, &states, &config, true, (&inputs, ""))
            .await
            .expect("verify");
        let open: Vec<Mode> = modes
            .iter()
            .copied()
            .filter(|&mode| has_uncached_work(&items, mode))
            .collect();
        assert_eq!(open, reopened);
    }

    /// A segment a user restored keeps no hash, so an episode analysed again
    /// for another reason (its season's settings changed) keeps it through
    /// the stale cleanup, as 12.0's `CleanStaleAutomaticSegmentsAsync` skips
    /// a hashless row.
    #[tokio::test]
    async fn a_restored_segment_survives_a_settings_change() {
        use crate::intro_skipper::tests::{EP_A, EP_B, TWO_EPISODES, harness, record_of};
        use ferrofin_core::ScheduledTask as _;
        use ferrofin_traits::intro_skipper::{ItemRows, SegmentChange};
        let config =
            r#"{"ScanRecap":false,"ScanPreview":false,"ScanCredits":false,"ScanCommercial":false}"#;
        let h = harness(&TWO_EPISODES, true, config, false).await;
        let restored = StoredSegment {
            item_id: EP_A,
            mode: Mode::Introduction,
            start: 10.0,
            end: 40.0,
            is_user_provided: false,
            source: SegmentSource::Chromaprint,
            config_hash: String::new(),
        };
        let insert = |_: &ItemRows| SegmentChange {
            insert: vec![restored.clone()],
            ..SegmentChange::default()
        };
        h.task
            .actions
            .change_segments(EP_A, &insert)
            .await
            .expect("restored");
        // Recorded under settings that have changed since.
        h.task
            .actions
            .mark_analyzed(
                Mode::Introduction,
                &[(EP_A, None), (EP_B, None)],
                "OLD",
                "K",
            )
            .await
            .expect("recorded");
        h.task
            .execute(&TaskProgress::default())
            .await
            .expect("analyse");
        let rows = h.task.actions.segments(EP_A).await.expect("rows");
        assert_eq!(rows, [restored]);
        let record = record_of(&h, EP_A, Mode::Introduction).expect("recorded");
        assert_ne!(record.config_hash, "OLD", "analysed again");
    }

    /// PR 948: a season whose action is None records the hash it was
    /// skipped under, so the next pass finds it settled instead of queuing
    /// and skipping it forever; its segments stay.
    #[tokio::test]
    async fn an_action_of_none_records_its_hash() {
        use crate::intro_skipper::tests::{
            EP_A, SEASON, TWO_EPISODES, harness, intros_of, recorded,
        };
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
        let none = config_hash::analysis(
            &config,
            Mode::Introduction,
            AnalyzerAction::None,
            true,
            &SeasonInputs::default(),
        );
        assert_eq!(recorded(&h, Mode::Introduction).len(), 2);
        let hashes: HashSet<String> = (h.actions.records().into_iter())
            .filter(|((_, mode), _)| *mode == Mode::Introduction)
            .map(|(_, r)| r.config_hash)
            .collect();
        assert_eq!(hashes, HashSet::from([none]));
        assert_eq!(intros_of(&h.segments, EP_A).await, intros, "kept");
        let (_, entries) = h
            .task
            .queue(&config, None)
            .await
            .expect("queue")
            .pop()
            .expect("one season");
        let (items, _) = h
            .task
            .verify_queue(
                entries,
                &modes(&config),
                &states,
                &config,
                true,
                (&SeasonInputs::default(), ""),
            )
            .await
            .expect("verify");
        assert!(!has_uncached_work(&items, Mode::Introduction));
    }

    /// `TestQueueVerifier.Season` (PR 1197): what a season's hashes take.
    #[derive(Debug, Clone, Copy)]
    struct KeepSeason {
        action: AnalyzerAction,
        inputs: SeasonInputs,
        request: &'static str,
        ffmpeg_valid: bool,
    }

    impl Default for KeepSeason {
        fn default() -> Self {
            Self {
                action: AnalyzerAction::Default,
                inputs: SeasonInputs::default(),
                request: "",
                ffmpeg_valid: true,
            }
        }
    }

    impl KeepSeason {
        fn with(change: fn(&mut Self)) -> Self {
            let mut season = Self::default();
            change(&mut season);
            season
        }

        fn keep(self, mode: Mode, available: bool) -> String {
            config_hash::keep(mode, self.action, available, &self.inputs, self.request)
        }

        /// The `mode` record a pass of this season writes under `c`
        /// (`Season.Record`).
        fn record(self, c: &IntroSkipperConfig, mode: Mode) -> AnalysisRecord {
            AnalysisRecord {
                config_hash: config_hash::analysis(
                    c,
                    mode,
                    self.action,
                    self.ffmpeg_valid,
                    &self.inputs,
                ),
                keep_hash: Some(self.keep(mode, self.ffmpeg_valid)),
                file_version: None,
            }
        }

        /// `Season.Verify`: the record judged under this season's action
        /// and inputs.
        fn verify(self, c: &IntroSkipperConfig, mode: Mode, record: &AnalysisRecord) -> ModeCheck {
            check_mode(
                c,
                mode,
                (self.action, Some(record)),
                self.ffmpeg_valid,
                (&self.inputs, self.request),
            )
        }
    }

    /// `OtherPluginWideSettings`: a plugin-wide change every mode's hash
    /// reads.
    fn other_plugin_wide_settings() -> IntroSkipperConfig {
        IntroSkipperConfig {
            full_length_chapters: !cfg().full_length_chapters,
            ..cfg()
        }
    }

    /// `TestQueueVerifier`'s kept-result cases (PR 1197) that a season's
    /// state has: whether `KeepExistingAnalysis` is on, the season that
    /// wrote the state (under `OtherPluginWideSettings` or not, with or
    /// without a keep hash), the season that verifies it, whether that
    /// settles it, and whether it is confirmed under the verifying season's
    /// keep hash with Chromaprint available. The settled state leaves an
    /// item with a segment `Analyzed`, one without `NoSegments`.
    #[rstest::rstest]
    #[case::keep_settles_stale_record_with_current_keep_hash(true, (KeepSeason::default(), true, true), KeepSeason::default(), true, false)]
    #[case::keep_off_reopens_the_stale_record(false, (KeepSeason::default(), true, true), KeepSeason::default(), false, false)]
    #[case::keep_reopens_when_the_action_changed_to_chapter(true, (KeepSeason::default(), true, true), KeepSeason::with(|s| s.action = AnalyzerAction::Chapter), false, false)]
    #[case::keep_reopens_when_the_action_changed_to_none(true, (KeepSeason::default(), true, true), KeepSeason::with(|s| s.action = AnalyzerAction::None), false, false)]
    #[case::keep_reopens_when_the_preview_choice_changed(true, (KeepSeason::default(), true, true), KeepSeason::with(|s| s.inputs.preview_from_credits_end = true), false, false)]
    #[case::keep_reopens_result_made_without_chromaprint_once_it_is_available(true, (KeepSeason::with(|s| s.ffmpeg_valid = false), true, true), KeepSeason::default(), false, false)]
    #[case::keep_failed_probe_keeps_result_made_with_chromaprint(true, (KeepSeason::default(), true, true), KeepSeason::with(|s| s.ffmpeg_valid = false), true, false)]
    #[case::keep_recheck_request_sends_stale_record_back(true, (KeepSeason::default(), true, true), KeepSeason::with(|s| s.request = "r1"), false, false)]
    #[case::recheck_confirms_current_record_without_reopening(false, (KeepSeason::default(), false, true), KeepSeason::with(|s| s.request = "r1"), true, true)]
    #[case::confirmation_uses_the_available_pair_while_the_probe_fails(true, (KeepSeason::default(), false, true), KeepSeason::with(|s| { s.request = "r1"; s.ffmpeg_valid = false; }), true, true)]
    #[case::keep_keeps_record_without_keep_hash_under_the_available_keep_hash(true, (KeepSeason::default(), true, false), KeepSeason::with(|s| s.ffmpeg_valid = false), true, true)]
    #[case::keep_off_record_without_keep_hash_is_judged_by_config_hash(false, (KeepSeason::default(), true, false), KeepSeason::default(), false, false)]
    fn kept_results_follow_the_queue_verifier(
        #[case] keep_existing_analysis: bool,
        #[case] (recorder, other_settings, with_keep_hash): (KeepSeason, bool, bool),
        #[case] verifier: KeepSeason,
        #[case] settled: bool,
        #[case] confirmed: bool,
    ) {
        let mode = Mode::Introduction;
        let recorded_under = if other_settings {
            other_plugin_wide_settings()
        } else {
            cfg()
        };
        let mut record = recorder.record(&recorded_under, mode);
        if !with_keep_hash {
            record.keep_hash = None;
        }
        let c = IntroSkipperConfig {
            keep_existing_analysis,
            ..cfg()
        };
        let check = verifier.verify(&c, mode, &record);
        assert_eq!(check.matches(), settled, "{check:?}");
        // A kept record stands under its own keep hash, or the one it is
        // confirmed under.
        assert_eq!(
            check.kept,
            (settled && other_settings).then(|| {
                (record.keep_hash.clone()).unwrap_or_else(|| verifier.keep(mode, true))
            }),
            "{check:?}"
        );
        assert_eq!(
            check.confirm,
            confirmed.then(|| verifier.keep(mode, true)),
            "{check:?}"
        );
        let mut automatic = seg(mode, 0.0, 30.0);
        automatic.config_hash.clone_from(&record.config_hash);
        let item_id = entry(1).episode_id;
        let key = (
            mode,
            Some((record.config_hash.clone(), record.keep_hash.clone())),
        );
        let records = HashMap::from([((item_id, mode), record)]);
        let states = HashMap::new();
        for (segments, when_settled) in [
            (vec![automatic], EpisodeState::Analyzed),
            (Vec::new(), EpisodeState::NoSegments),
        ] {
            let mut item = Item::new(entry(1));
            let judged = vec![(key.clone(), check.clone())];
            let mut verify = seeded(&c, (&states, &verifier.inputs), judged);
            derive_states(&mut item, &segments, &[mode], &records, &mut verify);
            let expected = if settled {
                when_settled
            } else {
                EpisodeState::NotAnalyzed
            };
            assert_eq!(item.get(mode), expected);
        }
    }

    /// `Keep_ReopensWhenASeasonOverrideChanged`: a Recap result kept under
    /// other plugin-wide settings reopens once the season sets an override
    /// or changes its preview choice.
    #[rstest::rstest]
    #[case::percent(KeepSeason::with(|s| s.inputs.analysis_percent = Some(30)))]
    #[case::limit(KeepSeason::with(|s| s.inputs.analysis_length_limit = Some(12)))]
    #[case::derive(KeepSeason::with(|s| s.inputs.preview_from_credits_end = true))]
    #[case::subtitle_recap(KeepSeason::with(|s| s.inputs.subtitle_recap_detection = Some(false)))]
    #[case::subtitle_preview(KeepSeason::with(|s| s.inputs.subtitle_preview_detection = Some(true)))]
    fn keep_reopens_when_a_season_override_changed(#[case] edited: KeepSeason) {
        let record = KeepSeason::default().record(&other_plugin_wide_settings(), Mode::Recap);
        let c = IntroSkipperConfig {
            keep_existing_analysis: true,
            ..cfg()
        };
        let check = edited.verify(&c, Mode::Recap, &record);
        assert_eq!(check.reason, Reason::ConfigHashChanged, "{check:?}");
    }

    /// `ChapterSourceSwitch_ChecksOnlyWithKeepOff`: a record made under
    /// the other chapter source settles either way, and gets the chapter
    /// source check only with the option off (with it on, `Judge` keeps it
    /// first); and `Confirmation_SkipsKeptOtherSourceAndUserProvidedRecords`:
    /// neither is confirmed, whatever keep hash the other-source one holds.
    #[rstest::rstest]
    #[case::keep(true)]
    #[case::keep_off(false)]
    fn a_chapter_source_switch_is_checked_only_with_keep_off(#[case] keep: bool) {
        let season = KeepSeason::default();
        let embedded = IntroSkipperConfig {
            use_embedded_chapters_for_analysis: true,
            ..cfg()
        };
        let mut record = season.record(&embedded, Mode::Introduction);
        if !keep {
            record.keep_hash = Some("old".to_owned());
        }
        let c = IntroSkipperConfig {
            keep_existing_analysis: keep,
            ..cfg()
        };
        let check = season.verify(&c, Mode::Introduction, &record);
        assert!(check.matches(), "{check:?}");
        assert_eq!(check.kept.is_some(), keep, "{check:?}");
        assert_eq!(check.source_check.is_some(), !keep, "{check:?}");
        assert_eq!(check.confirm, None, "{check:?}");
    }

    /// `AnalyzeItemsAsync_RecordsTheEpisodesItOpened_UnderTheSeasonsRequest`:
    /// a mode records the items it opened and those it reran without
    /// segments under the current hashes; a settled item keeps its record,
    /// and a user's item gets none. Under a None action too.
    #[rstest::rstest]
    #[case::none(AnalyzerAction::None)]
    #[case::default(AnalyzerAction::Default)]
    #[tokio::test]
    async fn a_mode_records_the_items_it_opened_under_the_current_hashes(
        #[case] action: AnalyzerAction,
    ) {
        use crate::intro_skipper::tests::{SEASON, harness};
        let episodes = [1, 2, 3, 4].map(|n| {
            let e = entry(n);
            (e.episode_id, "/media/s01e01.mkv", 1320.0)
        });
        let h = harness(&episodes, true, "{}", false).await;
        let c = cfg();
        let states = HashMap::from([(
            Mode::Commercial,
            SeasonState {
                action,
                ..SeasonState::default()
            },
        )]);
        let mut items: Vec<Item> = (1..=4).map(|n| Item::new(entry(n))).collect();
        for (item, state) in items.iter_mut().zip([
            EpisodeState::NotAnalyzed,
            EpisodeState::NoSegments,
            EpisodeState::Analyzed,
            EpisodeState::UserProvided,
        ]) {
            item.set(Mode::Commercial, state);
        }
        let ids: Vec<Uuid> = items.iter().map(|i| i.entry.episode_id).collect();
        h.task
            .actions
            .mark_analyzed(
                Mode::Commercial,
                &[(ids[1], None), (ids[2], None)],
                "old",
                "K",
            )
            .await
            .expect("recorded");
        let season = SeasonInputs::default();
        h.task
            .analyze_mode(
                SEASON,
                &mut items,
                (Mode::Commercial, (&season, "r0"), false),
                &states,
                &c,
                None,
                &mut false,
            )
            .await
            .expect("mode");
        let records = h.actions.records();
        let expected = (
            config_hash::analysis(&c, Mode::Commercial, action, false, &season),
            Some(config_hash::keep(
                Mode::Commercial,
                action,
                false,
                &season,
                "r0",
            )),
        );
        let hashes = |id: Uuid| {
            let r = &records[&(id, Mode::Commercial)];
            (r.config_hash.clone(), r.keep_hash.clone())
        };
        assert_eq!(hashes(ids[0]), expected);
        assert_eq!(hashes(ids[1]), expected);
        assert_eq!(records[&(ids[2], Mode::Commercial)].config_hash, "old");
        assert!(!records.contains_key(&(ids[3], Mode::Commercial)));
    }

    /// `AnalyzeItemsAsync_SubtitleOnlyReopen_KeepsTheRecordOfASiblingNoAnalyzerReran`:
    /// an item rerunning subtitle detection alone opens the mode, but no
    /// analyzer of the chain runs for a sibling settled without segments, so
    /// the sibling keeps its record; the rerun's item is recorded.
    #[tokio::test]
    async fn a_subtitle_only_reopen_keeps_the_record_of_a_sibling_no_analyzer_reran() {
        use crate::intro_skipper::tests::{EP_A, EP_B, SEASON, TWO_EPISODES, harness};
        use std::sync::atomic::Ordering::SeqCst;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let c = cfg();
        let chapter = StoredSegment {
            item_id: EP_A,
            config_hash: "old".to_owned(),
            source: SegmentSource::Chapter,
            ..seg(Mode::Recap, 20.0, 40.0)
        };
        h.task
            .actions
            .update_timestamp(chapter)
            .await
            .expect("chapter recap");
        h.task
            .actions
            .mark_analyzed(Mode::Recap, &[(EP_B, None)], "old", "K")
            .await
            .expect("recorded");
        let mut items: Vec<Item> = [EP_A, EP_B]
            .into_iter()
            .map(|id| {
                Item::new(QueuedEpisode {
                    episode_id: id,
                    ..entry(1)
                })
            })
            .collect();
        items[0].mark_subtitle_only(Mode::Recap);
        items[1].set(Mode::Recap, EpisodeState::NoSegments);
        let season = SeasonInputs::default();
        h.task
            .analyze_mode(
                SEASON,
                &mut items,
                (Mode::Recap, (&season, ""), false),
                &HashMap::new(),
                &c,
                h.task.fingerprinter.as_deref(),
                &mut false,
            )
            .await
            .expect("mode");
        assert_eq!(h.calls.load(SeqCst), 0, "no fingerprint");
        let records = h.actions.records();
        assert!(records.contains_key(&(EP_A, Mode::Recap)), "{records:?}");
        assert_eq!(records[&(EP_B, Mode::Recap)].config_hash, "old");
    }

    /// B12 (PR 1197): with `KeepExistingAnalysis` on, a settings change
    /// reruns nothing that has results, and the season keeps the hash they
    /// were made under; a re-check request then reruns the modes the change
    /// touched (here even with the fingerprint cache gone) and confirms the
    /// others under the new request.
    #[tokio::test]
    async fn kept_analysis_survives_a_settings_change_until_a_recheck() {
        use crate::intro_skipper::tests::{TWO_EPISODES, harness};
        use ferrofin_core::ScheduledTask as _;
        use std::sync::atomic::Ordering::SeqCst;
        let h = harness(
            &TWO_EPISODES,
            true,
            r#"{"KeepExistingAnalysis":true}"#,
            true,
        )
        .await;
        let progress = TaskProgress::default();
        let pass = || h.task.execute(&progress);
        pass().await.expect("analyse");
        let analysed = h.actions.records();
        let mut config = (*h.task.load_config().await).clone();
        config.minimum_intro_duration += 1;
        *h.task.runtime.config.lock().await = Some(Arc::new(config.clone()));
        std::fs::remove_dir_all(h.task.cache_dir.resolve()).expect("drop the cache");
        let first = h.calls.load(SeqCst);

        pass().await.expect("kept");
        assert_eq!(h.calls.load(SeqCst), first, "nothing analysed again");
        assert_eq!(h.actions.records(), analysed, "kept as it was");

        h.task
            .actions
            .request_analysis_recheck()
            .await
            .expect("request");
        pass().await.expect("rechecked");
        assert!(h.calls.load(SeqCst) > first, "the changed mode ran again");
        let request = h
            .task
            .actions
            .analysis_recheck_request()
            .await
            .expect("request");
        let season = SeasonInputs::default();
        let action = AnalyzerAction::Default;
        for ((id, mode), record) in h.actions.records() {
            let current = config_hash::analysis(&config, mode, action, true, &season);
            assert_eq!(record.config_hash, current, "{mode:?}");
            let keep = config_hash::keep(mode, action, true, &season, &request);
            assert_eq!(record.keep_hash, Some(keep), "{mode:?}");
            // Only Introduction reads the minimum intro: the credits pass
            // keeps its default's literal (`9696ff5`).
            assert_eq!(
                record.config_hash != analysed[&(id, mode)].config_hash,
                mode == Mode::Introduction,
                "{mode:?}"
            );
        }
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
        let a = adjust_times(&c, Mode::Introduction, 1800.0, &[], (10.0, 50.0));
        assert_eq!((a.end, a.window), (49.0, Some((44.0, 51.0))));
        assert_eq!(
            adjust_times(&c, Mode::Introduction, 1800.0, &[], (10.0, 1799.0)).window,
            None
        );
    }

    /// A print canned for every window, recording the stream each call maps.
    #[derive(Default)]
    struct Canned {
        streams: std::sync::Mutex<Vec<Option<u32>>>,
    }

    #[async_trait::async_trait]
    impl Fingerprinter for Canned {
        async fn fingerprint(
            &self,
            _path: &str,
            _start: f64,
            _end: f64,
            stream: Option<u32>,
            _options: crate::ffmpeg::ProcessOptions,
        ) -> Result<Vec<u32>, ProcessError> {
            self.streams.lock().expect("streams").push(stream);
            Ok(vec![7, 8, 9])
        }
    }

    /// `TestCacheOperations`' fingerprint cases: a print older than stream
    /// selection is ffmpeg's pick, read while that is the stream (PR 904, PR
    /// 924), also for a language on that stream; another stream's print is
    /// not reused (PR 971); a recap reads the introduction's print, and one an
    /// older version cached under the recap's own key, which it copies under
    /// the shared key (PR 954); and any print of the window keeps an item in
    /// the comparison, one of another window none.
    #[tokio::test]
    async fn cached_prints_follow_the_stream_and_share_the_opening() {
        use crate::ffmpeg::{AudioStream, FakeFfmpeg};
        use crate::intro_skipper::tests::{TWO_EPISODES, harness};
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let stream = |index, channels, language: &str, default| AudioStream {
            index,
            channels,
            language: Some(language.to_owned()),
            default,
        };
        let task = DetectSegmentsTask {
            // ffmpeg's pick is the default English stereo stream.
            ffmpeg: Arc::new(FakeFfmpeg {
                audio_streams: Some(vec![stream(1, 2, "eng", true), stream(2, 6, "ger", false)]),
                ..FakeFfmpeg::default()
            }),
            ..h.task.clone()
        };
        let canned = Canned::default();
        let calls = || std::mem::take(&mut *canned.streams.lock().expect("streams"));
        let language = |language: &str| IntroSkipperConfig {
            preferred_audio_language: language.to_owned(),
            ..cfg()
        };
        let (old, new) = (entry(1), entry(2));
        let dir = task.cache_dir.resolve();
        std::fs::create_dir_all(&dir).expect("cache dir");
        let print = |id, mode| task.print_path(id, 0.0, 450.0, mode);
        // Raw points, as every version before stream selection wrote them.
        std::fs::write(
            print(old.episode_id, PrintMode::Introduction),
            [1u8, 0, 0, 0],
        )
        .expect("seed");
        std::fs::write(print(new.episode_id, PrintMode::Recap), [2u8, 0, 0, 0]).expect("seed");

        let read = |entry: &QueuedEpisode, mode, config: IntroSkipperConfig| {
            let (task, canned) = (&task, &canned);
            let item = Item::new(entry.clone());
            async move {
                task.fingerprint_cached(&item, (0.0, 450.0), mode, canned, &config)
                    .await
                    .expect("print")
            }
        };
        assert_eq!(read(&old, PrintMode::Introduction, cfg()).await, [1]);
        assert_eq!(read(&old, PrintMode::Recap, cfg()).await, [1]);
        assert_eq!(
            read(&old, PrintMode::Introduction, language("eng")).await,
            [1]
        );
        assert_eq!(calls(), []);

        // The German stream is not ffmpeg's pick: mapped, and cached as its own.
        assert_eq!(
            read(&old, PrintMode::Introduction, language("ger")).await,
            [7, 8, 9]
        );
        assert_eq!(
            read(&old, PrintMode::Introduction, language("ger")).await,
            [7, 8, 9]
        );
        assert_eq!(calls(), [Some(2)]);
        // …so ffmpeg's pick is fingerprinted again, unmapped.
        assert_eq!(read(&old, PrintMode::Introduction, cfg()).await, [7, 8, 9]);
        assert_eq!(calls(), [None]);

        // A recap print an older version cached under its own key.
        let item = Item::new(new.clone());
        assert!(task.has_cached_print(&item, Mode::Recap).await);
        assert!(!task.has_cached_print(&item, Mode::Introduction).await);
        assert_eq!(read(&new, PrintMode::Recap, cfg()).await, [2]);
        assert_eq!(read(&new, PrintMode::Introduction, cfg()).await, [2]);
        assert_eq!(calls(), []);
        assert!(task.has_cached_print(&item, Mode::Introduction).await);

        // A print of any stream keeps an item in the comparison; one of
        // another window does not.
        let german = Item::new(old.clone());
        assert!(task.has_cached_print(&german, Mode::Recap).await);
        let longer = Item::new(QueuedEpisode {
            intro_fingerprint_end: 900.0,
            ..old.clone()
        });
        assert!(!task.has_cached_print(&longer, Mode::Introduction).await);
    }

    /// `TestCacheOperations.AnalyzeMediaFiles_KeepsChapterIntroOfSettledSibling`
    /// (`34a9647`, PR 1108): new episodes reopen the comparison, which pulls
    /// in the settled siblings through their cached prints. Episode 3 shares
    /// its intro only with episode 1, settled by its chapters, which keeps its
    /// chapter intro but still supplies the match; episode 4 shares its intro
    /// only with episode 2, settled by Chromaprint, which is re-derived.
    /// Episode 1's segment stored before provenance was (`Unknown`) stays
    /// too, as upstream's legacy-imported rows do.
    #[rstest::rstest]
    #[case::chapter(SegmentSource::Chapter)]
    #[case::stored_before_provenance(SegmentSource::Unknown)]
    #[tokio::test]
    async fn chromaprint_keeps_another_sources_intro_of_a_settled_sibling(
        #[case] first: SegmentSource,
    ) {
        use crate::intro_skipper::tests::{FakeFingerprinter, TWO_EPISODES, harness};
        use SegmentSource::Chromaprint;
        let h = harness(&TWO_EPISODES, true, "{}", true).await;
        let config = IntroSkipperConfig {
            minimum_intro_duration: 1,
            maximum_fingerprint_point_differences: 0,
            maximum_time_skip: 0.2,
            inverted_index_shift: 0,
            adjust_intro_based_on_chapters: false,
            adjust_intro_based_on_silence: false,
            snap_to_keyframe: false,
            ..cfg()
        };
        let mut items = Vec::new();
        let mut prints = HashMap::new();
        for (number, intro, unique, settled_by) in [
            (1, 0x1000, 0x2000, Some(first)),
            (2, 0x5000, 0x3000, Some(Chromaprint)),
            (3, 0x1000, 0x4000, None),
            (4, 0x5000, 0x6000, None),
        ] {
            let mut item = Item::new(QueuedEpisode {
                path: format!("/e{number}.mkv"),
                ..entry(number)
            });
            if let Some(source) = settled_by {
                item.set(Mode::Introduction, EpisodeState::Analyzed);
                let stored = h
                    .task
                    .actions
                    .update_timestamp(StoredSegment {
                        item_id: item.entry.episode_id,
                        mode: Mode::Introduction,
                        start: 30.0,
                        end: 60.0,
                        is_user_provided: false,
                        source,
                        config_hash: String::new(),
                    })
                    .await
                    .expect("seed");
                assert!(stored);
            }
            // Twenty shared intro points (about 2.5 s), then twenty points
            // unique to the episode.
            let print = (0..20)
                .map(|i| intro + i)
                .chain((0..20).map(|i| unique + i));
            prints.insert(item.entry.path.clone(), print.collect());
            items.push(item);
        }
        let fingerprinter = FakeFingerprinter {
            prints,
            calls: Arc::default(),
        };
        // The settled episodes' prints are cached, which queues them.
        for item in &items[..2] {
            let window = (0.0, item.entry.intro_fingerprint_end);
            h.task
                .fingerprint_cached(
                    item,
                    window,
                    PrintMode::Introduction,
                    &fingerprinter,
                    &config,
                )
                .await
                .expect("print");
        }

        h.task
            .chromaprint(
                &mut items,
                (Mode::Introduction, false),
                &config,
                &fingerprinter,
            )
            .await
            .expect("analysis");

        let expected = [first, Chromaprint, Chromaprint, Chromaprint];
        for (item, source) in items.iter().zip(expected) {
            let segments = h.task.actions.segments(item.entry.episode_id).await;
            let segments = segments.expect("tier");
            let [segment] = &segments[..] else {
                panic!("one segment: {segments:?}");
            };
            let start = if source == first { 30.0 } else { 0.0 };
            assert_eq!(
                (segment.source, segment.start),
                (source, start),
                "episode {}",
                item.entry.episode_number
            );
        }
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
