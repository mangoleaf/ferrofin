//! The analysis configuration hash — port of the plugin's
//! `ConfigHasher.Analysis` (intro-skipper `db09359`, with the 12.0 hash model
//! of `2c676a2` (PR 948), the detection-cache keys of `9080fbc` (PR 1163)
//! and `c5ed86d` (PR 1049), the per-mode playback offsets of `e1c9d80` and
//! `148e6f6`, the recap black-frame scan of `0ad3fc5`/`9d2cee0` (PR 819, PR
//! 873), the chapter source token of `fe9e4dc` (PR 1093), and the subtitle
//! and recap end tokens of `7a9b3b7` (PR 1075) and `67c224a` (PR 1076)), and
//! of `ConfigHasher.Keep` (PR 1197).
//!
//! Every setting that changes a mode's result goes into a fixed string; its
//! hash is stored with each analysed segment and with the season state, so a
//! settings change re-analyses exactly what it affects, and nothing else
//! does: the hash alone decides (PR 948 removed `AnalyzeAgain`). The string
//! follows upstream's (C# `FormattableString.Invariant`: `True`/`False`,
//! shortest round-trip numbers); the hash is the first 8 bytes of its
//! SHA-256, upper-case hex.

use std::fmt::Write as _;

use ferrofin_model::intro_skipper::{AnalysisMode, AnalyzerAction};
use sha2::{Digest, Sha256};

use super::{IntroSkipperConfig, preview_deriver};

/// Which analyzers and adjustments this build runs, folded into every hash.
/// Bumped as each landed (silence/keyframe snapping, the chapter, black-frame
/// and credit-scene analyzers, recaps) — and to be bumped by any later one —
/// so what earlier passes recorded is analysed again with it, rather than
/// stranded under an unchanged hash. Ferrofin's hashes are its own (the
/// plugin's database is not imported), so the token costs no compatibility.
const ANALYZERS: &str = "chromaprint,silence,keyframes,chapters,blackframes,recap,creditscenes";

/// `ChapterBeforeSubtitlePrecedenceToken`: with subtitle detection active, a
/// chapter match outranks a subtitle one.
const CHAPTER_BEFORE_SUBTITLE: &str = "|chapterBeforeSubtitle=v1";
/// `SubtitleHashPrefix`: a hash with subtitle detection active carries the
/// hash without it, `subtitle-v1:{conventional}:{full}`, so a change of the
/// subtitle settings alone can be told from any other.
const SUBTITLE_HASH_PREFIX: &str = "subtitle-v1:";
/// `SubtitleRecapEndToken`: a subtitle recap ends at a chapter or a black run
/// of at least 2 s ([`super::black_frame::MINIMUM_ENDING_BLACK_RUN`]). Bump
/// it when that rule changes.
const SUBTITLE_RECAP_END: &str = "|subtitleRecapEnd=black2";
/// `RecapStingEndToken`: a Chromaprint recap ends at the first black run of
/// at least 2 s after its sting, no longer at the latest black frame before
/// the boundary. In every Recap hash, so each season re-analyses Recap once.
/// Bump it when that rule changes.
const RECAP_STING_END: &str = "|stingEnd=black2";

/// C#'s `bool.ToString()`.
fn b(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

/// The mode's name as C# writes the enum (`Unrecognized` as its number).
fn mode_name(mode: AnalysisMode) -> String {
    match mode {
        AnalysisMode::Introduction => "Introduction".to_owned(),
        AnalysisMode::Credits => "Credits".to_owned(),
        AnalysisMode::Preview => "Preview".to_owned(),
        AnalysisMode::Recap => "Recap".to_owned(),
        AnalysisMode::Commercial => "Commercial".to_owned(),
        AnalysisMode::Unrecognized(value) => value.to_string(),
    }
}

/// The action's name as C# writes the enum.
fn action_name(action: AnalyzerAction) -> String {
    match action {
        AnalyzerAction::Default => "Default".to_owned(),
        AnalyzerAction::Chapter => "Chapter".to_owned(),
        AnalyzerAction::Chromaprint => "Chromaprint".to_owned(),
        AnalyzerAction::BlackFrame => "BlackFrame".to_owned(),
        AnalyzerAction::None => "None".to_owned(),
        AnalyzerAction::Unrecognized(value) => value.to_string(),
    }
}

/// A season's hash inputs (`SeasonHashInputs`, PR 994, PR 995, PR 1180):
/// its overrides of `AnalysisPercent`, `AnalysisLengthLimit` and the subtitle
/// detection settings (`None` inherits the setting), and whether it derives
/// previews from the credits end (`ShouldDerivePreview`). The default is a
/// season with no overrides that derives none. The re-check request, which
/// upstream carries here too, is passed beside it ([`keep`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SeasonInputs {
    /// The season's `AnalysisPercent`.
    pub analysis_percent: Option<i32>,
    /// The season's `AnalysisLengthLimit`, minutes.
    pub analysis_length_limit: Option<i32>,
    /// Whether the season derives previews from the credits end.
    pub preview_from_credits_end: bool,
    /// The season's `EnableSubtitleRecapDetection`.
    pub subtitle_recap_detection: Option<bool>,
    /// The season's `EnableSubtitlePreviewDetection`.
    pub subtitle_preview_detection: Option<bool>,
}

impl SeasonInputs {
    /// The season's subtitle detection override for `mode`
    /// (`ActiveSubtitlePattern(item, mode)`'s): Recap's or Preview's, `None`
    /// for the other modes and while it inherits the setting.
    pub(super) fn subtitle_detection(&self, mode: AnalysisMode) -> Option<bool> {
        match mode {
            AnalysisMode::Recap => self.subtitle_recap_detection,
            AnalysisMode::Preview => self.subtitle_preview_detection,
            _ => None,
        }
    }
}

/// `ConfigHasher.Analysis(config, mode, action, ffmpegValid, season)`. With
/// subtitle detection active for the mode in the season, the compound
/// `subtitle-v1:{conventional}:{full}` form, the conventional hash leaving
/// the subtitle settings out; otherwise the conventional hash alone, so the
/// subtitle settings change no hash while their detection is off.
#[must_use]
pub(super) fn analysis(
    c: &IntroSkipperConfig,
    mode: AnalysisMode,
    action: AnalyzerAction,
    ffmpeg_valid: bool,
    season: &SeasonInputs,
) -> String {
    let conventional = conventional(c, mode, action, ffmpeg_valid, season);
    if c.active_subtitle_pattern(mode, season.subtitle_detection(mode))
        .is_none()
    {
        return conventional;
    }
    format!(
        "{SUBTITLE_HASH_PREFIX}{conventional}:{}",
        mode_hash(c, (mode, action), ffmpeg_valid, season, true)
    )
}

/// `ConfigHasher.Analysis(…, includeSubtitleSettings: false)`: the hash
/// without the subtitle settings, which a compound hash carries first.
#[must_use]
pub(super) fn conventional(
    c: &IntroSkipperConfig,
    mode: AnalysisMode,
    action: AnalyzerAction,
    ffmpeg_valid: bool,
    season: &SeasonInputs,
) -> String {
    mode_hash(c, (mode, action), ffmpeg_valid, season, false)
}

/// `ConfigHasher.IsSubtitleOnlyHashChange`: whether a `stored` Recap or
/// Preview hash has the `conventional` analyzer inputs of the current
/// configuration, so only the subtitle settings changed: it is that hash
/// itself (subtitle detection was off), or a compound hash whose first part
/// it is.
#[must_use]
pub(super) fn is_subtitle_only_hash_change(stored: &str, conventional: &str) -> bool {
    stored == conventional
        || stored
            .strip_prefix(SUBTITLE_HASH_PREFIX)
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(first, _)| !first.is_empty() && first == conventional)
}

/// One `ConfigHasher.Analysis` input string's hash, with the subtitle
/// settings (`includeSubtitleSettings`) or without.
#[allow(clippy::too_many_lines)] // upstream's input strings, mode by mode
fn mode_hash(
    c: &IntroSkipperConfig,
    (mode, action): (AnalysisMode, AnalyzerAction),
    ffmpeg_valid: bool,
    season: &SeasonInputs,
    subtitles: bool,
) -> String {
    let (m, a) = (mode_name(mode), action_name(action));
    let percent = season.analysis_percent.unwrap_or(c.analysis_percent);
    let limit = season
        .analysis_length_limit
        .unwrap_or(c.analysis_length_limit);
    let derive = b(season.preview_from_credits_end);
    // `ChapterBeforeSubtitlePrecedenceToken` and the subtitle part, for Recap
    // and Preview only.
    let (precedence, subtitle) = if subtitles {
        let (pattern, end) = match mode {
            AnalysisMode::Recap => (&c.subtitle_recap_pattern, SUBTITLE_RECAP_END),
            _ => (&c.subtitle_preview_pattern, ""),
        };
        (
            CHAPTER_BEFORE_SUBTITLE,
            format!(
                "|subtitle=True|subtitlePattern={pattern}|subtitleLanguages={}{end}",
                crate::ffmpeg::subtitles::Languages::parse(&c.subtitle_languages).normalized()
            ),
        )
    } else {
        ("", String::new())
    };
    let fingerprint = format!(
        "|fpbits={}|skip={}|shift={}|chromaprint={}{}",
        c.maximum_fingerprint_point_differences,
        c.maximum_time_skip,
        c.inverted_index_shift,
        b(ffmpeg_valid),
        chromaprint_stream(c),
    );
    let settled = settled_consensus(c, mode, action, ffmpeg_valid);
    let input = match mode {
        AnalysisMode::Introduction => format!(
            "analysis|v1|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}\
             |pct={}|limit={}|min={}|max={}{fingerprint}{settled}{}",
            b(c.prefer_chromaprint),
            c.chapter_analyzer_introduction_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            percent,
            limit,
            c.minimum_intro_duration,
            c.maximum_intro_duration,
            adjustment(c, mode),
        ),
        // v3 with `minRegion` (PR 948). The credits pass reads neither
        // `AnalysisPercent` (its window is the last `MaximumCreditsDuration`
        // seconds, PR 885) nor `MinimumIntroDuration` (Chromaprint's credits
        // minimum is `MinimumCreditsDuration`), so their tokens keep the
        // defaults' literals (PR 1102 `9696ff5`): the default configuration
        // keeps its hash.
        // `bflegacy`/`bfVersion=3` (PR 907): the keyframe analyzer is the
        // default, so every season's credits are analysed again with it.
        // Kept at v3, and `ANALYZERS` unchanged, when the credits pass
        // replaced the chain, as upstream did: `bfVersion=3` already
        // re-analyses every season's credits once, with the pass. The pass
        // does not read `PreferChromaprint` either, so its token keeps the
        // default's literal, and the chapter-marker toggle counts only for
        // the legacy analyzer that reads it.
        AnalysisMode::Credits => format!(
            "analysis|v3|mode={m}|action={a}|prefer=False|chap={}|fullchap={}|sbchap={}\
             |pct=25|maxCredits={}|maxMovie={}|probe={}\
             |minRegion=15\
             |min={}|bfmin={}|bfthr={}|bfchap={}\
             |bflegacy={}|bfrefine={}|bfVersion=3{}{fingerprint}{settled}\
             |animePreview={}{}{}{}{}",
            c.chapter_analyzer_end_credits_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.maximum_credits_duration,
            c.maximum_movie_credits_duration,
            b(c.probe_audio_duration),
            c.minimum_credits_duration,
            c.black_frame_minimum_percentage,
            c.black_frame_threshold,
            b(!c.use_legacy_black_frame_analyzer || c.use_chapter_markers_black_frame),
            b(c.use_legacy_black_frame_analyzer),
            b(c.refine_credits_boundary),
            // Only the keyframe analyzer reads DetectNonBlackCredits.
            if c.use_legacy_black_frame_analyzer {
                String::new()
            } else {
                format!("|nonblack={}", b(c.detect_non_black_credits))
            },
            derive,
            preview_credits(c, season),
            chapter_enhancement(c, action),
            preview_chapters(c, action),
            adjustment(c, mode),
        ),
        // v3 (PR 819 v2, PR 873 v3): recap black frames are normalized
        // against the window's darkness, so earlier recaps are found again.
        // Every Recap hash carries `|stingEnd=black2` (`67c224a`), and the
        // subtitle part only while subtitle recap detection is active.
        AnalysisMode::Recap => format!(
            "analysis|v3|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}|min={}|max={}{precedence}\
             |detMin={}|detMax={}\
             |recapBlackFrames={}|bfmin={}|bfthr={}{}{RECAP_STING_END}\
             {subtitle}\
             |pct={}|limit={}{fingerprint}{}",
            b(c.prefer_chromaprint),
            c.chapter_analyzer_recap_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.minimum_recap_duration,
            c.maximum_recap_duration,
            c.minimum_recap_detection_duration,
            c.maximum_recap_detection_duration,
            b(c.detect_recap_using_black_frames),
            c.black_frame_minimum_percentage,
            c.black_frame_threshold,
            recap_cold_open(c),
            percent,
            limit,
            adjustment(c, mode),
        ),
        // v2 with `animePreview` (PR 948): the season's choice writes
        // Preview segments, so turning it off retires them. A season that
        // derives previews also carries the derive's rule (from the last
        // credits run, the capped minimum), so it derives again once.
        AnalysisMode::Preview => format!(
            "analysis|v2|mode={m}|action={a}|chap={}|fullchap={}|sbchap={}|min={}|max={}{precedence}\
             |animePreview={}{}{subtitle}{}",
            c.chapter_analyzer_preview_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.minimum_preview_duration,
            c.maximum_preview_duration,
            derive,
            if season.preview_from_credits_end {
                PREVIEW_ANCHOR
            } else {
                ""
            },
            adjustment(c, mode),
        ),
        AnalysisMode::Commercial | AnalysisMode::Unrecognized(_) => format!(
            "analysis|v1|mode={m}|action={a}|chap={}|fullchap={}|sbchap={}|min={}|max={}{}",
            c.chapter_analyzer_commercial_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.minimum_commercial_duration,
            c.maximum_commercial_duration,
            adjustment(c, mode),
        ),
    };
    let source = chapter_source(c);
    hash(&format!("{input}{source}|ferrofin-analyzers={ANALYZERS}"))
}

/// `ConfigHasher.Keep` (PR 1197): what still reopens a result while
/// `KeepExistingAnalysis` is on — the season's action for the mode, its
/// overrides (each empty while it inherits the setting), its preview choice,
/// Chromaprint availability for the modes whose analysis hash carries it, and
/// the re-check request the pass read.
#[must_use]
pub(super) fn keep(
    mode: AnalysisMode,
    action: AnalyzerAction,
    ffmpeg_valid: bool,
    season: &SeasonInputs,
    recheck: &str,
) -> String {
    let chromaprint = if carries_chromaprint_availability(mode) {
        format!("|chromaprint={}", b(ffmpeg_valid))
    } else {
        String::new()
    };
    let number = |value: Option<i32>| value.map_or_default(|v| v.to_string());
    hash(&format!(
        "keep|v1|action={}|pct={}|limit={}|derive={}|subRecap={}|subPreview={}{chromaprint}|recheck={recheck}",
        action_name(action),
        number(season.analysis_percent),
        number(season.analysis_length_limit),
        b(season.preview_from_credits_end),
        season.subtitle_recap_detection.map_or("", b),
        season.subtitle_preview_detection.map_or("", b),
    ))
}

/// `ConfigHasher.CarriesChromaprintAvailability`: Introduction, Credits and
/// Recap, whose analysis hash carries Chromaprint availability.
#[must_use]
pub(super) fn carries_chromaprint_availability(mode: AnalysisMode) -> bool {
    matches!(
        mode,
        AnalysisMode::Introduction | AnalysisMode::Credits | AnalysisMode::Recap
    )
}

/// `PreviewAnchorToken` and `PreviewDerivedMinimumToken` (PR 1180): a
/// derived preview runs from the end of the last credits run, and its
/// minimum is capped at [`preview_deriver::SHORTEST_TAIL_SECONDS`]. Bump it
/// when that rule changes.
const PREVIEW_ANCHOR: &str = "|previewAnchor=lastCredits|previewDerivedMin=cap5";

/// `PreviewCreditsToken` (PR 1180): in a season that derives previews the
/// credits pass extends credits to the window end only from within the
/// reach, and the Chromaprint vote reads the derived minimum and
/// `MaximumPreviewDuration`; present only there.
fn preview_credits(c: &IntroSkipperConfig, season: &SeasonInputs) -> String {
    if !season.preview_from_credits_end {
        return String::new();
    }
    format!(
        "|previewTail={}|previewVote=majority:min={}:max={}",
        preview_deriver::credits_window_end_reach(
            c.minimum_credits_duration,
            c.minimum_preview_duration
        ),
        preview_deriver::minimum_duration(c.minimum_preview_duration),
        c.maximum_preview_duration,
    )
}

/// `ChapterSourceToken`: with `UseEmbeddedChaptersForAnalysis` on, every
/// mode's result comes from the chapters embedded in the file (the chapter
/// analyzer serves all five modes, and chapter snapping and the black-frame
/// chapter markers read chapters too). Present only while the setting is on,
/// so the default configuration keeps its hashes; the season pass settles a
/// switch by comparing the two sources' chapters first
/// ([`super::engine`]'s chapter source check).
fn chapter_source(c: &IntroSkipperConfig) -> &'static str {
    if c.use_embedded_chapters_for_analysis {
        "|chapterSource=embedded"
    } else {
        ""
    }
}

/// `ConfigHasher.NormalizeAudioLanguage`: trimmed and lower-cased, so the
/// stream choice and the hash read a language the same way.
pub(super) fn normalize_audio_language(language: &str) -> String {
    language.trim().to_lowercase()
}

/// `ConfigHasher.ChromaprintStreamToken` (PR 879, PR 1109): the settings that
/// choose the audio stream the Chromaprint modes fingerprint. With a language
/// under the most-channels policy, the stream is ranked as ffmpeg ranks it and
/// mapped (`|audioRank=ffmpeg`).
fn chromaprint_stream(c: &IntroSkipperConfig) -> String {
    let language = normalize_audio_language(&c.preferred_audio_language);
    let rank = if !language.is_empty() && c.prefer_audio_stream_with_most_channels {
        "|audioRank=ffmpeg"
    } else {
        ""
    };
    format!(
        "|audioLanguage={language}|audioMostChannels={}{rank}",
        b(c.prefer_audio_stream_with_most_channels)
    )
}

/// `ConfigHasher.RecapColdOpenToken` (PR 955): only when on, so the default
/// keeps its hash.
fn recap_cold_open(c: &IntroSkipperConfig) -> &'static str {
    if c.anchor_recap_to_cold_open {
        "|coldOpen=True"
    } else {
        ""
    }
}

/// `ConfigHasher.SettledConsensusToken` (PR 1099, `local-v2` since PR 1113):
/// the consensus changes what a settled-season reanalysis stores, so it is
/// hashed only while one can use it, and a default install keeps its hash.
fn settled_consensus(
    c: &IntroSkipperConfig,
    mode: AnalysisMode,
    action: AnalyzerAction,
    ffmpeg_valid: bool,
) -> String {
    if !ffmpeg_valid
        || !c.reanalyze_settled_seasons
        || (mode == AnalysisMode::Credits && action == AnalyzerAction::BlackFrame)
        || !c.use_settled_season_chromaprint_consensus
    {
        return String::new();
    }
    format!(
        "|settledChromaprintConsensus=local-v2:{}",
        c.settled_consensus_episodes()
    )
}

/// `ChapterEnhancementToken` (`bd9ef27`, PR 976): present only while
/// `EnhanceChapterCredits` is on, so the default keeps its hash, and not under
/// a BlackFrame action, whose credits pass never consults chapters.
fn chapter_enhancement(c: &IntroSkipperConfig, action: AnalyzerAction) -> &'static str {
    if c.enhance_chapter_credits && action != AnalyzerAction::BlackFrame {
        "|enhanceChapterCredits=True"
    } else {
        ""
    }
}

/// The default preview chapter pattern before 10.11.22, which installs from
/// then still carry (`LegacyDefaultPreviewPattern`).
const LEGACY_DEFAULT_PREVIEW_PATTERN: &str = r"(^|\s)(Preview|PV|Sneak\s?Peek|Coming\s?(Up|Soon)|Next\s+(time|on|episode)|Extra|Teaser|Trailer)(?!\sEnd)(\s|:|$)";

/// `PreviewChapterToken` (`f9762a6`, PR 1116, as `e29a760` has it): the
/// preview chapter pattern and duration limits decide whether story follows
/// a credits chapter, so they join the credits hash, present only when one
/// differs from its default (the pre-10.11.22 pattern counts as default) and
/// not under a BlackFrame action. Under `FullLengthChapters` the limits are
/// inert and count as their defaults.
fn preview_chapters(c: &IntroSkipperConfig, action: AnalyzerAction) -> String {
    if action == AnalyzerAction::BlackFrame {
        return String::new();
    }
    let defaults = IntroSkipperConfig::default();
    let (minimum, maximum) = if c.full_length_chapters {
        (
            defaults.minimum_preview_duration,
            defaults.maximum_preview_duration,
        )
    } else {
        (c.minimum_preview_duration, c.maximum_preview_duration)
    };
    let custom = c.chapter_analyzer_preview_pattern != defaults.chapter_analyzer_preview_pattern
        && c.chapter_analyzer_preview_pattern != LEGACY_DEFAULT_PREVIEW_PATTERN;
    if custom
        || minimum != defaults.minimum_preview_duration
        || maximum != defaults.maximum_preview_duration
    {
        format!(
            "|previewChap={}|previewMin={minimum}|previewMax={maximum}",
            c.chapter_analyzer_preview_pattern
        )
    } else {
        String::new()
    }
}

/// `ConfigHasher.AdjustmentHash(config, mode)` (intro-skipper `e29a760`): the
/// time-adjustment settings every mode shares, and the mode's own playback
/// offsets, so an intro offset re-analyses only Introduction and a credits
/// one only Credits.
fn adjustment(c: &IntroSkipperConfig, mode: AnalysisMode) -> String {
    let (start_offset, end_offset) = super::engine::playback_offsets(c, mode);
    let credits = mode == AnalysisMode::Credits;
    format!(
        "|chapAdjust={}|silence={}|keyframe={}\
         |endSnap={}|winIn={}|winOut={}\
         |noise={}|silDur={}\
         |startOffset={start_offset}|includeStartOffsetWhenSnapping={}|endOffset={end_offset}{}{}",
        b(c.adjust_intro_based_on_chapters),
        b(c.adjust_intro_based_on_silence),
        b(c.snap_to_keyframe),
        c.end_snap_threshold,
        c.adjust_window_inward,
        c.adjust_window_outward,
        c.silence_detection_maximum_noise,
        c.silence_detection_minimum_duration,
        b(mode == AnalysisMode::Introduction && c.include_intro_start_offset_when_snapping),
        if credits && start_offset != 0.0 {
            "|creditsStartOnSnap=always-v1"
        } else {
            ""
        },
        if credits && end_offset != 0.0 && c.include_credits_end_offset_when_snapping {
            "|includeEndOffsetWhenSnapping=true"
        } else {
            ""
        },
    )
}

/// The detections cached beside the prints (`CacheEntryType`).
#[derive(Debug, Clone, Copy)]
pub(super) enum Detection {
    Silence,
    Keyframe,
    BlackFrame(AnalysisMode),
    BlackInterval,
    KeyframePage,
    Cut,
}

/// `ConfigHasher.DetectionCache(config, type, mode)`: the settings a cached
/// detection was made under.
#[must_use]
pub(super) fn detection_cache(c: &IntroSkipperConfig, detection: Detection) -> String {
    hash(&match detection {
        // silencedetect always runs at duration=0.1 and the minimum duration
        // filters its output afterwards, so only the noise floor is baked into
        // the row (PR 1163).
        Detection::Silence => format!(
            "cache|v1|Silence|noise={}",
            c.silence_detection_maximum_noise
        ),
        // v2 (`c5ed86d`): VP9 keyframe listings select packet keyframes.
        Detection::Keyframe => "cache|v2|Keyframe".to_owned(),
        // Credits v2 (`c5ed86d`): its keyframe scan selected VP9's packet
        // keyframes. A recap scan reports every frame (`amount=0`, PR 873);
        // the token retires the `amount=50` recap rows without touching other
        // modes'.
        Detection::BlackFrame(mode) => format!(
            "cache|v{}|BlackFrame|{}|threshold={}{}",
            if mode == AnalysisMode::Credits { 2 } else { 1 },
            mode_name(mode),
            c.black_frame_threshold,
            if mode == AnalysisMode::Recap {
                "|amount=0"
            } else {
                ""
            }
        ),
        // Both are Credits-only scans. v3 (PR 1163): the rows hold absolute
        // media times; v1 rows held times relative to the credits window
        // start, which the key does not carry.
        Detection::BlackInterval => format!(
            "cache|v3|BlackInterval|Credits|blackdetect=v1|threshold={}|bfmin={}|duration={}",
            c.black_frame_threshold,
            c.black_frame_minimum_percentage,
            crate::ffmpeg::BLACK_INTERVAL_MINIMUM_DURATION
        ),
        // Every fact of a page is cached, and the threshold decides its black
        // percentage (`d77a08d` PR 1171's v2). No release scanned pages
        // without VP9's keyframe select (`c5ed86d`), so it takes no bump.
        Detection::KeyframePage => format!(
            "cache|v2|KeyframePage|Credits|threshold={}",
            c.black_frame_threshold
        ),
        // The cut rule's thresholds are constants: bump the token when they
        // change.
        Detection::Cut => "cache|v1|Cut".to_owned(),
    })
}

/// `Convert.ToHexString(SHA256(input), 0, 8)`.
fn hash(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(out, "{byte:02X}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_is_eight_upper_hex_bytes_of_sha256() {
        // SHA-256("abc") = BA7816BF8F01CFEA…
        assert_eq!(hash("abc"), "BA7816BF8F01CFEA");
    }

    #[test]
    fn a_setting_changes_only_the_modes_that_read_it() {
        let base = IntroSkipperConfig::default();
        let tweak = IntroSkipperConfig {
            maximum_credits_duration: base.maximum_credits_duration + 1,
            ..IntroSkipperConfig::default()
        };
        let season = SeasonInputs::default();
        let intro = |c| {
            analysis(
                c,
                AnalysisMode::Introduction,
                AnalyzerAction::Default,
                true,
                &season,
            )
        };
        let credits = |c| {
            analysis(
                c,
                AnalysisMode::Credits,
                AnalyzerAction::Default,
                true,
                &season,
            )
        };
        assert_eq!(intro(&base), intro(&tweak));
        assert_ne!(credits(&base), credits(&tweak));
        // The action and the Chromaprint availability are part of it too.
        assert_ne!(
            intro(&base),
            analysis(
                &base,
                AnalysisMode::Introduction,
                AnalyzerAction::Chapter,
                true,
                &season
            )
        );
        assert_ne!(
            intro(&base),
            analysis(
                &base,
                AnalysisMode::Introduction,
                AnalyzerAction::Default,
                false,
                &season
            )
        );
        assert_eq!(intro(&base).len(), 16);
    }

    /// `PlaybackOffsets_InvalidateOnlyTheirAnalysisMode` (intro-skipper
    /// `148e6f6`).
    #[test]
    fn playback_offsets_invalidate_only_their_analysis_mode() {
        let hash = |c: &IntroSkipperConfig, mode| default_action(c, mode);
        let defaults = IntroSkipperConfig::default();
        let with = |f: fn(&mut IntroSkipperConfig)| {
            let mut c = IntroSkipperConfig::default();
            f(&mut c);
            c
        };
        let intro = with(|c| c.intro_start_offset = 1);
        let credits = with(|c| c.credits_start_offset = 1.0);
        let credits_with_intro_snap_enabled = with(|c| {
            c.credits_start_offset = 1.0;
            c.include_intro_start_offset_when_snapping = true;
        });
        let credits_end = with(|c| c.credits_end_offset = 1.5);
        let credits_end_snap = with(|c| {
            c.credits_end_offset = 1.5;
            c.include_credits_end_offset_when_snapping = true;
        });
        let (introduction, credits_mode) = (AnalysisMode::Introduction, AnalysisMode::Credits);
        let intro_hash = hash(&defaults, introduction);
        let credits_hash = hash(&defaults, credits_mode);

        assert_ne!(intro_hash, hash(&intro, introduction));
        assert_eq!(credits_hash, hash(&intro, credits_mode));
        assert_ne!(credits_hash, hash(&credits, credits_mode));
        assert_eq!(
            hash(&credits, credits_mode),
            hash(&credits_with_intro_snap_enabled, credits_mode)
        );
        assert_ne!(hash(&intro, credits_mode), hash(&credits, credits_mode));
        assert_eq!(intro_hash, hash(&credits, introduction));
        assert_ne!(
            hash(&credits_end, credits_mode),
            hash(&credits_end_snap, credits_mode)
        );
        assert_eq!(intro_hash, hash(&credits_end_snap, introduction));
        // The snap option counts only with an end offset (`Cases`).
        let snap_alone = with(|c| c.include_credits_end_offset_when_snapping = true);
        assert_eq!(credits_hash, hash(&snap_alone, credits_mode));
        // IncludeIntroStartOffsetWhenSnapping is Introduction's alone.
        let intro_snap = with(|c| c.include_intro_start_offset_when_snapping = true);
        assert_ne!(intro_hash, hash(&intro_snap, introduction));
        for mode in [
            AnalysisMode::Credits,
            AnalysisMode::Recap,
            AnalysisMode::Preview,
            AnalysisMode::Commercial,
        ] {
            assert_eq!(hash(&defaults, mode), hash(&intro_snap, mode), "{mode:?}");
        }
    }

    fn default_action(c: &IntroSkipperConfig, mode: AnalysisMode) -> String {
        analysis(
            c,
            mode,
            AnalyzerAction::Default,
            true,
            &SeasonInputs::default(),
        )
    }

    /// `TestAnalysisConfigHash` (PR 947/948, with PR 1102): the settings
    /// named for one mode that change another's result.
    /// `MinimumIntroDuration` changes only Introduction (recaps use a card's
    /// fixed 3 s, credits `MinimumCreditsDuration`), and
    /// `AnimePreviewFromCreditsEnd` writes Preview segments while credits are
    /// analysed.
    #[rstest::rstest]
    #[case::intro_minimum_intro(AnalysisMode::Introduction, true)]
    #[case::intro_minimum_credits(AnalysisMode::Credits, false)]
    #[case::intro_minimum_recap(AnalysisMode::Recap, false)]
    fn minimum_intro_duration_changes_the_modes_chromaprint_applies_it_to(
        #[case] mode: AnalysisMode,
        #[case] changes: bool,
    ) {
        let before = IntroSkipperConfig {
            minimum_intro_duration: 15,
            ..IntroSkipperConfig::default()
        };
        let after = IntroSkipperConfig {
            minimum_intro_duration: 30,
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&before, mode) != default_action(&after, mode),
            changes
        );
    }

    /// `AnimePreviewFromCreditsEnd_ChangesHash_ForBothModesItProduces`, the
    /// choice now the season's (PR 995, PR 1180): it changes the two modes it
    /// produces, and the removed plugin-wide switch no longer changes any.
    #[rstest::rstest]
    #[case(AnalysisMode::Credits)]
    #[case(AnalysisMode::Preview)]
    fn a_seasons_preview_choice_changes_both_modes_it_produces(#[case] mode: AnalysisMode) {
        let c = IntroSkipperConfig::default();
        let derives = SeasonInputs {
            preview_from_credits_end: true,
            ..SeasonInputs::default()
        };
        let hash =
            |season: &SeasonInputs| analysis(&c, mode, AnalyzerAction::Default, true, season);
        assert_ne!(hash(&derives), hash(&SeasonInputs::default()));
        let switch = IntroSkipperConfig {
            anime_preview_from_credits_end: true,
            ..IntroSkipperConfig::default()
        };
        assert_eq!(default_action(&switch, mode), default_action(&c, mode));
    }

    /// PR 994: a season's `AnalysisPercent` and `AnalysisLengthLimit` stand
    /// for the settings in the modes that read them (Introduction and Recap),
    /// so an override equal to the setting keeps the hash, and no other mode
    /// follows them.
    #[rstest::rstest]
    #[case::introduction(AnalysisMode::Introduction, true)]
    #[case::recap(AnalysisMode::Recap, true)]
    #[case::credits(AnalysisMode::Credits, false)]
    #[case::preview(AnalysisMode::Preview, false)]
    #[case::commercial(AnalysisMode::Commercial, false)]
    fn a_seasons_window_overrides_change_the_modes_that_read_them(
        #[case] mode: AnalysisMode,
        #[case] changes: bool,
    ) {
        let c = IntroSkipperConfig::default();
        let hash =
            |season: SeasonInputs| analysis(&c, mode, AnalyzerAction::Default, true, &season);
        let inherited = hash(SeasonInputs::default());
        let same = hash(SeasonInputs {
            analysis_percent: Some(c.analysis_percent),
            analysis_length_limit: Some(c.analysis_length_limit),
            ..SeasonInputs::default()
        });
        assert_eq!(same, inherited);
        for season in [
            SeasonInputs {
                analysis_percent: Some(40),
                ..SeasonInputs::default()
            },
            SeasonInputs {
                analysis_length_limit: Some(20),
                ..SeasonInputs::default()
            },
        ] {
            assert_eq!(hash(season) != inherited, changes, "{season:?}");
        }
    }

    /// `TestConfigHasher` cases of the 12.0 hash model (`2c676a2`, `6dd8c2e`,
    /// `9080fbc`) whose settings exist here: which settings a hash follows.
    #[test]
    fn hashes_follow_only_the_settings_that_change_their_data() {
        let defaults = IntroSkipperConfig::default();
        let with = |change: fn(&mut IntroSkipperConfig)| {
            let mut c = IntroSkipperConfig::default();
            change(&mut c);
            c
        };
        let cache = |c: &IntroSkipperConfig| detection_cache(c, Detection::Silence);
        // silencedetect runs at a fixed duration and the minimum filters its
        // output afterwards, so only the noise floor is baked into a row.
        assert_ne!(
            cache(&defaults),
            cache(&with(|c| c.silence_detection_maximum_noise = -40))
        );
        assert_eq!(
            cache(&defaults),
            cache(&with(|c| c.silence_detection_minimum_duration = 1.0))
        );
        assert_ne!(
            default_action(&defaults, AnalysisMode::Introduction),
            default_action(
                &with(|c| c.silence_detection_minimum_duration = 1.0),
                AnalysisMode::Introduction
            )
        );
        // BlackFrameMinimumPercentage is blackdetect's pic_th, baked into the
        // cached intervals.
        assert_ne!(
            detection_cache(
                &with(|c| c.black_frame_minimum_percentage = 85),
                Detection::BlackInterval
            ),
            detection_cache(
                &with(|c| c.black_frame_minimum_percentage = 95),
                Detection::BlackInterval
            )
        );
        assert_ne!(
            default_action(&defaults, AnalysisMode::Credits),
            analysis(
                &defaults,
                AnalysisMode::Credits,
                AnalyzerAction::BlackFrame,
                true,
                &SeasonInputs::default()
            )
        );
        // PR 1102: the credits pass reads neither the analysis percentage nor
        // the intro minimum, so changing one does not rerun Credits.
        assert_eq!(
            default_action(&defaults, AnalysisMode::Credits),
            default_action(&with(|c| c.analysis_percent = 40), AnalysisMode::Credits)
        );
        assert_eq!(
            default_action(&defaults, AnalysisMode::Credits),
            default_action(
                &with(|c| c.minimum_intro_duration = 30),
                AnalysisMode::Credits
            )
        );
        // The Preview hash carries the preview minimum.
        let preview_minimum = with(|c| c.minimum_preview_duration = 30);
        assert_ne!(
            default_action(&defaults, AnalysisMode::Preview),
            default_action(&preview_minimum, AnalysisMode::Preview)
        );
        // Only the keyframe analyzer, the default, reads
        // DetectNonBlackCredits; the legacy one cannot observe it.
        let legacy = |non_black| IntroSkipperConfig {
            use_legacy_black_frame_analyzer: true,
            detect_non_black_credits: non_black,
            ..IntroSkipperConfig::default()
        };
        let default_analyzer = |non_black| IntroSkipperConfig {
            detect_non_black_credits: non_black,
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&legacy(true), AnalysisMode::Credits),
            default_action(&legacy(false), AnalysisMode::Credits)
        );
        assert_ne!(
            default_action(&default_analyzer(true), AnalysisMode::Credits),
            default_action(&default_analyzer(false), AnalysisMode::Credits)
        );
        assert_ne!(
            default_action(&legacy(true), AnalysisMode::Credits),
            default_action(&default_analyzer(true), AnalysisMode::Credits)
        );
    }

    /// `TestConfigHasher`'s credits pass cases (`bd9ef27` PR 976, `f9762a6`
    /// PR 1116, `9696ff5` PR 1102): `(setting changed, action, whether the
    /// Credits hash stays)`.
    #[rstest::rstest]
    #[case::prefer_chromaprint(|c: &mut IntroSkipperConfig| c.prefer_chromaprint = true, AnalyzerAction::Default, true)]
    #[case::chapter_markers_outside_the_legacy_analyzer(|c: &mut IntroSkipperConfig| c.use_chapter_markers_black_frame = false, AnalyzerAction::Default, true)]
    #[case::chapter_enhancement(|c: &mut IntroSkipperConfig| c.enhance_chapter_credits = true, AnalyzerAction::Default, false)]
    #[case::chapter_enhancement_under_a_black_frame_action(|c: &mut IntroSkipperConfig| c.enhance_chapter_credits = true, AnalyzerAction::BlackFrame, true)]
    #[case::the_preview_chapter_pattern(|c: &mut IntroSkipperConfig| c.chapter_analyzer_preview_pattern = "Next".to_owned(), AnalyzerAction::Default, false)]
    #[case::the_preview_minimum(|c: &mut IntroSkipperConfig| c.minimum_preview_duration = 30, AnalyzerAction::Default, false)]
    #[case::the_preview_maximum(|c: &mut IntroSkipperConfig| c.maximum_preview_duration = 60, AnalyzerAction::Default, false)]
    #[case::the_preview_pattern_under_a_black_frame_action(|c: &mut IntroSkipperConfig| c.chapter_analyzer_preview_pattern = "Next".to_owned(), AnalyzerAction::BlackFrame, true)]
    #[case::the_pre_10_11_22_default_preview_pattern(|c: &mut IntroSkipperConfig| c.chapter_analyzer_preview_pattern = LEGACY_DEFAULT_PREVIEW_PATTERN.to_owned(), AnalyzerAction::Default, true)]
    fn the_credits_hash_follows_what_the_credits_pass_reads(
        #[case] change: fn(&mut IntroSkipperConfig),
        #[case] action: AnalyzerAction,
        #[case] stays: bool,
    ) {
        let defaults = IntroSkipperConfig::default();
        let mut changed = IntroSkipperConfig::default();
        change(&mut changed);
        let credits = |c| {
            analysis(
                c,
                AnalysisMode::Credits,
                action,
                true,
                &SeasonInputs::default(),
            )
        };
        assert_eq!(credits(&defaults) == credits(&changed), stays);
    }

    /// The preview limits are inert under `FullLengthChapters` (they count
    /// as their defaults), and the chapter-marker toggle counts under the
    /// legacy analyzer, its one reader.
    #[test]
    fn inert_chapter_settings_keep_the_credits_hash() {
        let credits = |change: fn(&mut IntroSkipperConfig)| {
            let mut c = IntroSkipperConfig::default();
            change(&mut c);
            default_action(&c, AnalysisMode::Credits)
        };
        assert_eq!(
            credits(|c| c.full_length_chapters = true),
            credits(|c| {
                c.full_length_chapters = true;
                c.minimum_preview_duration = 30;
                c.maximum_preview_duration = 60;
            })
        );
        assert_ne!(
            credits(|c| c.use_legacy_black_frame_analyzer = true),
            credits(|c| {
                c.use_legacy_black_frame_analyzer = true;
                c.use_chapter_markers_black_frame = false;
            })
        );
    }

    /// `ChapterEnhancement_OnlyInvalidatesCreditsAnalysis`.
    #[rstest::rstest]
    #[case(AnalysisMode::Introduction)]
    #[case(AnalysisMode::Credits)]
    #[case(AnalysisMode::Recap)]
    #[case(AnalysisMode::Preview)]
    #[case(AnalysisMode::Commercial)]
    fn chapter_enhancement_only_invalidates_credits(#[case] mode: AnalysisMode) {
        let enhanced = IntroSkipperConfig {
            enhance_chapter_credits: true,
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&IntroSkipperConfig::default(), mode) == default_action(&enhanced, mode),
            mode != AnalysisMode::Credits
        );
    }

    /// `TestConfigHasher`'s cases of a season that derives previews (PR
    /// 1180): its Credits hash follows the tail and the vote limits, under
    /// chapter enhancement and full-length chapters too, and its Credits and
    /// Preview hashes carry the derive's tokens, pinned (computed apart from
    /// this code from 12.0's strings); a season that derives none carries
    /// none of them.
    #[test]
    fn a_deriving_season_hashes_the_preview_tail_and_vote() {
        let derives = SeasonInputs {
            preview_from_credits_end: true,
            ..SeasonInputs::default()
        };
        let hash = |c: &IntroSkipperConfig, mode| {
            analysis(c, mode, AnalyzerAction::Default, true, &derives)
        };
        let with = |f: fn(&mut IntroSkipperConfig)| {
            let mut c = IntroSkipperConfig::default();
            f(&mut c);
            c
        };
        let defaults = IntroSkipperConfig::default();
        assert_ne!(
            hash(&defaults, AnalysisMode::Credits),
            hash(
                &with(|c| c.maximum_preview_duration = 60),
                AnalysisMode::Credits
            )
        );
        let enhanced = with(|c| c.enhance_chapter_credits = true);
        let enhanced_minimum = with(|c| {
            c.enhance_chapter_credits = true;
            c.minimum_preview_duration = 30;
        });
        assert_ne!(
            hash(&enhanced, AnalysisMode::Credits),
            hash(&enhanced_minimum, AnalysisMode::Credits)
        );
        let full = with(|c| c.full_length_chapters = true);
        let full_limits = with(|c| {
            c.full_length_chapters = true;
            c.minimum_preview_duration = 30;
            c.maximum_preview_duration = 60;
        });
        assert_ne!(
            hash(&full, AnalysisMode::Credits),
            hash(&full_limits, AnalysisMode::Credits)
        );
        assert_eq!(
            preview_credits(&defaults, &derives),
            "|previewTail=5|previewVote=majority:min=5:max=120"
        );
        assert_eq!(preview_credits(&defaults, &SeasonInputs::default()), "");
        assert_eq!(hash(&defaults, AnalysisMode::Credits), "B6FC1DCBE78B3A14");
        assert_eq!(hash(&defaults, AnalysisMode::Preview), "ACA781C0722B4D74");
        assert_eq!(
            hash(&defaults, AnalysisMode::Recap),
            default_action(&defaults, AnalysisMode::Recap)
        );
    }

    /// Pinned, as `6dd8c2e` (PR 965) pins upstream's: a refactor must not
    /// change what a stored hash means. The defaults' hashes of the strings
    /// the 12.0 ports changed, computed apart from this code from the strings
    /// (12.0's inputs, its per-mode `AdjustmentHash` included, plus the
    /// analyzer-set token). Credits also carries the credits chapter pattern
    /// of `fc9580b`, which reruns Credits once in every season, as upstream's
    /// new default does.
    #[test]
    fn the_changed_default_hashes_are_pinned() {
        let c = IntroSkipperConfig::default();
        // The Chromaprint modes carry the audio stream choice (PR 879).
        assert_eq!(
            default_action(&c, AnalysisMode::Introduction),
            "3A740AF308F6683E"
        );
        // `bflegacy=False|bfVersion=3|nonblack=True` (PR 907).
        assert_eq!(
            default_action(&c, AnalysisMode::Credits),
            "6DC9FCF674438499"
        );
        // A preferred language adds the ffmpeg ranking token (PR 1109).
        let english = IntroSkipperConfig {
            preferred_audio_language: "eng".to_owned(),
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&english, AnalysisMode::Introduction),
            "23E63203B85B5FA5"
        );
        // The token's text, as 12.0 writes it.
        assert_eq!(
            chromaprint_stream(&c),
            "|audioLanguage=|audioMostChannels=True"
        );
        assert_eq!(
            chromaprint_stream(&english),
            "|audioLanguage=eng|audioMostChannels=True|audioRank=ffmpeg"
        );
        assert_eq!(
            default_action(&c, AnalysisMode::Preview),
            "67A1CC243071C31B"
        );
        // Recap `v3` (PR 873), with `|stingEnd=black2` (`67c224a`).
        assert_eq!(default_action(&c, AnalysisMode::Recap), "08433AEBD32EA7D7");
        assert_eq!(detection_cache(&c, Detection::Silence), "DDD7BD820C39FC7B");
        assert_eq!(
            detection_cache(&c, Detection::BlackInterval),
            "9AD6DBC1FE4C9C39"
        );
        // Only the recap scan's key carries `|amount=0` (PR 873); the
        // keyframe scans' keys are `c5ed86d`'s v2, and the recap scan's stays
        // v1.
        assert_eq!(
            detection_cache(&c, Detection::BlackFrame(AnalysisMode::Recap)),
            "4DD7033963B1713A"
        );
        assert_eq!(
            detection_cache(&c, Detection::BlackFrame(AnalysisMode::Credits)),
            "FAB428BD610F7942"
        );
        assert_eq!(detection_cache(&c, Detection::Keyframe), "D3911E416274BAE9");
        // The keyframe scan's pages and the cut starts (PR 1171, PR 1127).
        assert_eq!(
            detection_cache(&c, Detection::KeyframePage),
            "96373D9751D88252"
        );
        assert_eq!(detection_cache(&c, Detection::Cut), "CA19B0A702910BF4");
    }

    /// `TestConfigHasher`'s stream selection cases (PR 879, PR 1109): the
    /// language and the policy change every Chromaprint mode's hash, a
    /// language is read trimmed and in any case, and the chapter-only modes
    /// never read either.
    #[rstest::rstest]
    #[case::introduction(AnalysisMode::Introduction, true)]
    #[case::credits(AnalysisMode::Credits, true)]
    #[case::recap(AnalysisMode::Recap, true)]
    #[case::preview(AnalysisMode::Preview, false)]
    #[case::commercial(AnalysisMode::Commercial, false)]
    fn the_audio_stream_choice_changes_the_chromaprint_modes(
        #[case] mode: AnalysisMode,
        #[case] changes: bool,
    ) {
        let config = |language: &str, most_channels| IntroSkipperConfig {
            preferred_audio_language: language.to_owned(),
            prefer_audio_stream_with_most_channels: most_channels,
            ..IntroSkipperConfig::default()
        };
        let hash = |c: &IntroSkipperConfig| default_action(c, mode);
        let defaults = hash(&config("", true));
        assert_eq!(defaults != hash(&config("eng", true)), changes);
        assert_eq!(defaults != hash(&config("", false)), changes);
        assert_eq!(hash(&config("eng", true)), hash(&config(" ENG ", true)));
        // The ranking token joins only a language under the most-channels
        // policy, so a language under the lowest-index policy hashes apart.
        assert_eq!(
            hash(&config("eng", false)) != hash(&config("", false)),
            changes
        );
    }

    /// `TestConfigHasher.SettledConsensusHash_PreservesDisabledHashAndTracksEnabledAlgorithm`
    /// (PR 1113): the consensus enters the hash only with settled-season
    /// reanalysis on, and then follows its episode target.
    #[test]
    fn the_settled_consensus_is_hashed_only_while_it_can_run() {
        let hash = |c: &IntroSkipperConfig| default_action(c, AnalysisMode::Introduction);
        let config = |reanalyze, consensus, episodes| IntroSkipperConfig {
            reanalyze_settled_seasons: reanalyze,
            use_settled_season_chromaprint_consensus: consensus,
            settled_season_chromaprint_consensus_episodes: episodes,
            ..IntroSkipperConfig::default()
        };
        let disabled = config(true, false, 10);
        let enabled = config(true, true, 10);
        let changed_minimum = config(true, true, 11);
        let reanalysis_off = config(false, true, 10);
        assert_eq!(hash(&IntroSkipperConfig::default()), hash(&disabled));
        assert_eq!(hash(&reanalysis_off), hash(&config(false, false, 10)));
        assert_ne!(hash(&disabled), hash(&enabled));
        assert_ne!(hash(&enabled), hash(&changed_minimum));
        // The token as 12.0 writes it, with the target as its setter clamps
        // it; Credits carry it unless black frames find them, and Recap,
        // which no consensus confirms, never.
        assert_eq!(
            settled_consensus(
                &enabled,
                AnalysisMode::Credits,
                AnalyzerAction::Default,
                true
            ),
            "|settledChromaprintConsensus=local-v2:10"
        );
        assert_eq!(
            settled_consensus(
                &config(true, true, 0),
                AnalysisMode::Introduction,
                AnalyzerAction::Default,
                true
            ),
            "|settledChromaprintConsensus=local-v2:2"
        );
        assert_eq!(
            settled_consensus(
                &enabled,
                AnalysisMode::Credits,
                AnalyzerAction::BlackFrame,
                true
            ),
            ""
        );
        assert_eq!(
            settled_consensus(
                &enabled,
                AnalysisMode::Introduction,
                AnalyzerAction::Default,
                false
            ),
            ""
        );
        assert_eq!(
            default_action(&disabled, AnalysisMode::Recap),
            default_action(&enabled, AnalysisMode::Recap)
        );
    }

    /// `TestAnalysisConfigHash`'s `AnchorRecapToColdOpen` case (PR 955): it
    /// changes the Recap hash only, and only when on.
    #[rstest::rstest]
    #[case(AnalysisMode::Recap, true)]
    #[case(AnalysisMode::Introduction, false)]
    #[case(AnalysisMode::Credits, false)]
    fn the_cold_open_anchor_changes_only_the_recap_hash(
        #[case] mode: AnalysisMode,
        #[case] changes: bool,
    ) {
        let anchored = IntroSkipperConfig {
            anchor_recap_to_cold_open: true,
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&IntroSkipperConfig::default(), mode) != default_action(&anchored, mode),
            changes
        );
    }

    /// `fe9e4dc` (PR 1093): with `UseEmbeddedChaptersForAnalysis` on, every
    /// mode's hash carries the chapter source under every action; off, the
    /// token is absent, so the default hashes stay as pinned.
    #[test]
    fn the_chapter_source_changes_every_modes_hash_only_while_embedded() {
        let table = IntroSkipperConfig::default();
        let embedded = IntroSkipperConfig {
            use_embedded_chapters_for_analysis: true,
            ..IntroSkipperConfig::default()
        };
        for mode in [
            AnalysisMode::Introduction,
            AnalysisMode::Credits,
            AnalysisMode::Recap,
            AnalysisMode::Preview,
            AnalysisMode::Commercial,
        ] {
            for action in [
                AnalyzerAction::Default,
                AnalyzerAction::BlackFrame,
                AnalyzerAction::None,
            ] {
                assert_ne!(
                    analysis(&table, mode, action, true, &SeasonInputs::default()),
                    analysis(&embedded, mode, action, true, &SeasonInputs::default()),
                    "{mode:?} {action:?}"
                );
            }
        }
        assert_eq!(
            default_action(&embedded, AnalysisMode::Credits),
            "4AA81781B982E1DF"
        );
        assert_eq!(
            default_action(&embedded, AnalysisMode::Preview),
            "D3FABF52774A3FEB"
        );
    }

    /// "Keep hash format is pinned: a change re-checks every kept result
    /// once" (PR 1197). Upstream pins a season with no input set, its
    /// preview choice null, which a pass never hashes (`ShouldDerivePreview`
    /// is a `bool`): its string gives upstream's value, and the season inputs
    /// a pass hashes give the values of the same string with them filled in,
    /// computed apart from this code.
    #[test]
    fn the_keep_hash_format_is_pinned() {
        assert_eq!(
            hash(
                "keep|v1|action=Default|pct=|limit=|derive=|subRecap=|subPreview=|chromaprint=True|recheck="
            ),
            "C161A6AB74AB7C3E"
        );
        let keep_of = |mode, season: &SeasonInputs, recheck| {
            keep(mode, AnalyzerAction::Default, true, season, recheck)
        };
        let unset = SeasonInputs::default();
        // `…|derive=False|subRecap=|subPreview=|chromaprint=True|recheck=`
        assert_eq!(
            keep_of(AnalysisMode::Introduction, &unset, ""),
            "EC1736FF7C87EB5D"
        );
        // Preview carries no availability: `…|subPreview=|recheck=`.
        assert_eq!(
            keep_of(AnalysisMode::Preview, &unset, ""),
            "2056E4C6A67C6817"
        );
        // `keep|v1|action=Default|pct=30|limit=12|derive=True|subRecap=False
        // |subPreview=True|chromaprint=True|recheck=r1`
        let overridden = SeasonInputs {
            analysis_percent: Some(30),
            analysis_length_limit: Some(12),
            preview_from_credits_end: true,
            subtitle_recap_detection: Some(false),
            subtitle_preview_detection: Some(true),
        };
        assert_eq!(
            keep_of(AnalysisMode::Recap, &overridden, "r1"),
            "A4E485031CB5521E"
        );
    }

    /// `Keep_ChangesWithEachSeasonInputAndTheRequest`.
    #[test]
    fn the_keep_hash_changes_with_each_season_input_and_the_request() {
        let keep = |action, change: fn(&mut SeasonInputs), request| {
            let mut season = SeasonInputs::default();
            change(&mut season);
            keep(AnalysisMode::Recap, action, true, &season, request)
        };
        let hashes = [
            keep(AnalyzerAction::Default, |_| {}, ""),
            keep(AnalyzerAction::Chapter, |_| {}, ""),
            keep(
                AnalyzerAction::Default,
                |s| s.analysis_percent = Some(30),
                "",
            ),
            keep(
                AnalyzerAction::Default,
                |s| s.analysis_length_limit = Some(12),
                "",
            ),
            keep(
                AnalyzerAction::Default,
                |s| s.preview_from_credits_end = true,
                "",
            ),
            keep(
                AnalyzerAction::Default,
                |s| s.subtitle_recap_detection = Some(true),
                "",
            ),
            keep(
                AnalyzerAction::Default,
                |s| s.subtitle_preview_detection = Some(false),
                "",
            ),
            keep(AnalyzerAction::Default, |_| {}, "r1"),
        ];
        let distinct: std::collections::HashSet<&String> = hashes.iter().collect();
        assert_eq!(distinct.len(), hashes.len());
    }

    /// `Keep_CarriesAvailabilityExactlyWhereAnalysisDoes`.
    #[rstest::rstest]
    #[case(AnalysisMode::Introduction)]
    #[case(AnalysisMode::Credits)]
    #[case(AnalysisMode::Recap)]
    #[case(AnalysisMode::Preview)]
    #[case(AnalysisMode::Commercial)]
    fn the_keep_hash_carries_availability_exactly_where_analysis_does(#[case] mode: AnalysisMode) {
        let c = IntroSkipperConfig::default();
        let season = SeasonInputs::default();
        let keep = |available| keep(mode, AnalyzerAction::Default, available, &season, "");
        assert_eq!(
            analysis(&c, mode, AnalyzerAction::Default, true, &season)
                != analysis(&c, mode, AnalyzerAction::Default, false, &season),
            keep(true) != keep(false)
        );
    }

    /// `67c224a` (PR 1076): every Recap hash carries `|stingEnd=black2`, so
    /// each season re-analyses Recap once; with subtitle detection active,
    /// Recap and Preview take 12.0's compound form, whose first part is the
    /// hash without it. Pinned, computed apart from this code from the
    /// strings.
    #[test]
    fn the_recap_and_subtitle_hashes_are_pinned() {
        let c = IntroSkipperConfig::default();
        assert_eq!(default_action(&c, AnalysisMode::Recap), "08433AEBD32EA7D7");
        let recap = IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&recap, AnalysisMode::Recap),
            "subtitle-v1:08433AEBD32EA7D7:5CC5D34653F82097"
        );
        let preview = IntroSkipperConfig {
            enable_subtitle_preview_detection: true,
            subtitle_languages: "ger, EN".to_owned(),
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&preview, AnalysisMode::Preview),
            "subtitle-v1:67A1CC243071C31B:BCAF367FAB61BD68"
        );
    }

    /// `ActiveSubtitlePattern(mode, detectionOverride)`: a season's override
    /// decides whether its Recap and Preview hashes carry the subtitle
    /// settings, either way; the other modes' hashes never do.
    #[test]
    fn a_seasons_subtitle_override_decides_its_hash() {
        let off = IntroSkipperConfig::default();
        let on = IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            enable_subtitle_preview_detection: true,
            ..IntroSkipperConfig::default()
        };
        let season = |detection| SeasonInputs {
            subtitle_recap_detection: detection,
            subtitle_preview_detection: detection,
            ..SeasonInputs::default()
        };
        let recap = |c, s| analysis(c, AnalysisMode::Recap, AnalyzerAction::Default, true, &s);
        let preview = |c, s| analysis(c, AnalysisMode::Preview, AnalyzerAction::Default, true, &s);
        assert_eq!(
            recap(&off, season(Some(true))),
            "subtitle-v1:08433AEBD32EA7D7:5CC5D34653F82097"
        );
        assert_eq!(recap(&on, season(Some(false))), "08433AEBD32EA7D7");
        assert_eq!(recap(&on, season(None)), recap(&off, season(Some(true))));
        assert!(
            preview(&off, season(Some(true))).starts_with("subtitle-v1:67A1CC243071C31B:"),
            "{}",
            preview(&off, season(Some(true)))
        );
        assert_eq!(preview(&on, season(Some(false))), "67A1CC243071C31B");
        // The other modes have no subtitle detection to turn on.
        for mode in [
            AnalysisMode::Introduction,
            AnalysisMode::Credits,
            AnalysisMode::Commercial,
        ] {
            assert_eq!(
                analysis(
                    &off,
                    mode,
                    AnalyzerAction::Default,
                    true,
                    &season(Some(true))
                ),
                default_action(&off, mode)
            );
        }
    }

    /// `TestAnalysisConfigHash`'s subtitle cases (`7a9b3b7`, `67c224a`): the
    /// subtitle settings enter only the Recap and Preview hashes, and only
    /// while their detection is active (a blank pattern is detection off);
    /// then they change only the subtitle part of the compound hash.
    #[test]
    fn subtitle_settings_change_only_active_subtitle_modes() {
        let off = IntroSkipperConfig::default();
        let tweaked = IntroSkipperConfig {
            subtitle_recap_pattern: "recap".to_owned(),
            subtitle_preview_pattern: "preview".to_owned(),
            subtitle_languages: "deu".to_owned(),
            ..IntroSkipperConfig::default()
        };
        for mode in [
            AnalysisMode::Introduction,
            AnalysisMode::Credits,
            AnalysisMode::Recap,
            AnalysisMode::Preview,
            AnalysisMode::Commercial,
        ] {
            assert_eq!(default_action(&off, mode), default_action(&tweaked, mode));
        }
        let on = |c: IntroSkipperConfig| IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            enable_subtitle_preview_detection: true,
            ..c
        };
        let (on_default, on_tweaked) = (on(off.clone()), on(tweaked));
        for mode in [AnalysisMode::Recap, AnalysisMode::Preview] {
            let (a, b) = (
                default_action(&on_default, mode),
                default_action(&on_tweaked, mode),
            );
            assert_ne!(a, b);
            let conventional = default_action(&off, mode);
            assert!(
                a.starts_with(&format!("subtitle-v1:{conventional}:")),
                "{a}"
            );
            assert!(
                b.starts_with(&format!("subtitle-v1:{conventional}:")),
                "{b}"
            );
        }
        for mode in [
            AnalysisMode::Introduction,
            AnalysisMode::Credits,
            AnalysisMode::Commercial,
        ] {
            assert_eq!(
                default_action(&off, mode),
                default_action(&on_default, mode)
            );
        }
        let blank = IntroSkipperConfig {
            subtitle_recap_pattern: "  ".to_owned(),
            ..on(IntroSkipperConfig::default())
        };
        assert_eq!(
            default_action(&blank, AnalysisMode::Recap),
            default_action(&off, AnalysisMode::Recap)
        );
    }

    /// `AnalysisHash_ChangesWithChromaprintAvailability_ForChromaprintModes`
    /// and `AnalysisHash_IgnoresChromaprintAvailability_ForChapterOnlyModes`.
    #[rstest::rstest]
    #[case(AnalysisMode::Introduction, true)]
    #[case(AnalysisMode::Credits, true)]
    #[case(AnalysisMode::Recap, true)]
    #[case(AnalysisMode::Preview, false)]
    #[case(AnalysisMode::Commercial, false)]
    fn chromaprint_availability_changes_only_chromaprint_modes(
        #[case] mode: AnalysisMode,
        #[case] changes: bool,
    ) {
        let c = IntroSkipperConfig::default();
        let season = SeasonInputs::default();
        let with = analysis(&c, mode, AnalyzerAction::Default, true, &season);
        let without = analysis(&c, mode, AnalyzerAction::Default, false, &season);
        assert_eq!(with != without, changes);
    }

    /// `TestAnalysisConfigHash`'s `IsSubtitleOnlyHashChange` asserts (`7a9b3b7`):
    /// a season's detection override turned on changes only the subtitle
    /// part, so its compound hash still names the default conventional one
    /// (pinned above); and the hash itself, stored while detection was off.
    #[test]
    fn a_subtitle_settings_change_is_told_from_any_other() {
        let c = IntroSkipperConfig::default();
        let on = SeasonInputs {
            subtitle_recap_detection: Some(true),
            subtitle_preview_detection: Some(true),
            ..SeasonInputs::default()
        };
        for (mode, conventional_pin) in [
            (AnalysisMode::Recap, "08433AEBD32EA7D7"),
            (AnalysisMode::Preview, "67A1CC243071C31B"),
        ] {
            let current = conventional(&c, mode, AnalyzerAction::Default, true, &on);
            assert_eq!(current, conventional_pin);
            let enabled = analysis(&c, mode, AnalyzerAction::Default, true, &on);
            assert!(
                is_subtitle_only_hash_change(&enabled, &current),
                "{enabled}"
            );
            assert!(is_subtitle_only_hash_change(&current, &current));
            // Another conventional setting.
            let other = IntroSkipperConfig {
                full_length_chapters: true,
                ..IntroSkipperConfig::default()
            };
            let other = conventional(&other, mode, AnalyzerAction::Default, true, &on);
            assert!(!is_subtitle_only_hash_change(&enabled, &other));
            assert!(!is_subtitle_only_hash_change(&current, &other));
        }
        // Not a compound hash, or one without its first part.
        assert!(!is_subtitle_only_hash_change(
            "08433AEBD32EA7D7X",
            "08433AEBD32EA7D7"
        ));
        assert!(!is_subtitle_only_hash_change(
            "subtitle-v1::5CC5D34653F82097",
            ""
        ));
        assert!(!is_subtitle_only_hash_change(
            "subtitle-v1:08433AEBD32EA7D7",
            "08433AEBD32EA7D7"
        ));
    }

    /// `ChapterSourceSwitch_IsNotASubtitleOnlyChange`: the chapter source
    /// sits in the conventional part of a compound hash, and a switch reruns
    /// the chapter analyzer first, which a subtitle-only rerun would skip.
    #[rstest::rstest]
    #[case(AnalysisMode::Recap, false)]
    #[case(AnalysisMode::Recap, true)]
    #[case(AnalysisMode::Preview, false)]
    #[case(AnalysisMode::Preview, true)]
    fn a_chapter_source_switch_is_not_a_subtitle_only_change(
        #[case] mode: AnalysisMode,
        #[case] embedded_before: bool,
    ) {
        let config = |embedded| IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            enable_subtitle_preview_detection: true,
            use_embedded_chapters_for_analysis: embedded,
            ..IntroSkipperConfig::default()
        };
        let season = SeasonInputs::default();
        let stored = analysis(
            &config(embedded_before),
            mode,
            AnalyzerAction::Default,
            true,
            &season,
        );
        let current = conventional(
            &config(!embedded_before),
            mode,
            AnalyzerAction::Default,
            true,
            &season,
        );
        assert!(!is_subtitle_only_hash_change(&stored, &current));
    }
}
