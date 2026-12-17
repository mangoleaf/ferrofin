//! The analysis configuration hash — port of the plugin's
//! `ConfigHasher.Analysis` (intro-skipper `db09359`, with the 12.0 hash model
//! of `2c676a2` (PR 948), the detection-cache keys of `9080fbc` (PR 1163) and
//! the recap black-frame scan of `0ad3fc5`/`9d2cee0` (PR 819, PR 873)).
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

use super::IntroSkipperConfig;

/// Which analyzers and adjustments this build runs, folded into every hash.
/// Bumped as each landed (silence/keyframe snapping, the chapter, black-frame
/// and credit-scene analyzers, recaps) — and to be bumped by any later one —
/// so what earlier passes recorded is analysed again with it, rather than
/// stranded under an unchanged hash. Ferrofin's hashes are its own (the
/// plugin's database is not imported), so the token costs no compatibility.
const ANALYZERS: &str = "chromaprint,silence,keyframes,chapters,blackframes,recap,creditscenes";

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

/// `ConfigHasher.Analysis(config, mode, action, ffmpegValid)`.
#[must_use]
pub(super) fn analysis(
    c: &IntroSkipperConfig,
    mode: AnalysisMode,
    action: AnalyzerAction,
    ffmpeg_valid: bool,
) -> String {
    let (m, a) = (mode_name(mode), action_name(action));
    let fingerprint = format!(
        "|fpbits={}|skip={}|shift={}|chromaprint={}",
        c.maximum_fingerprint_point_differences,
        c.maximum_time_skip,
        c.inverted_index_shift,
        b(ffmpeg_valid)
    );
    let input = match mode {
        AnalysisMode::Introduction => format!(
            "analysis|v1|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}\
             |pct={}|limit={}|min={}|max={}{fingerprint}{}",
            b(c.prefer_chromaprint),
            c.chapter_analyzer_introduction_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.analysis_percent,
            c.analysis_length_limit,
            c.minimum_intro_duration,
            c.maximum_intro_duration,
            adjustment(c),
        ),
        // v3 with `minRegion` (PR 948): Chromaprint's minimum shared region
        // for credits is `MinimumIntroDuration`, so it re-analyses credits.
        // `bflegacy`/`bfVersion=3` (PR 907): the keyframe analyzer is the
        // default, so every season's credits are analysed again with it.
        AnalysisMode::Credits => format!(
            "analysis|v3|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}\
             |pct={}|maxCredits={}|maxMovie={}|probe={}\
             |minRegion={}\
             |min={}|bfmin={}|bfthr={}|bfchap={}\
             |bflegacy={}|bfrefine={}|bfVersion=3{}{fingerprint}\
             |animePreview={}{}",
            b(c.prefer_chromaprint),
            c.chapter_analyzer_end_credits_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.analysis_percent,
            c.maximum_credits_duration,
            c.maximum_movie_credits_duration,
            b(c.probe_audio_duration),
            c.minimum_intro_duration,
            c.minimum_credits_duration,
            c.black_frame_minimum_percentage,
            c.black_frame_threshold,
            b(c.use_chapter_markers_black_frame),
            b(c.use_legacy_black_frame_analyzer),
            b(c.refine_credits_boundary),
            // Only the keyframe analyzer reads DetectNonBlackCredits.
            if c.use_legacy_black_frame_analyzer {
                String::new()
            } else {
                format!("|nonblack={}", b(c.detect_non_black_credits))
            },
            b(c.anime_preview_from_credits_end),
            adjustment(c),
        ),
        // v3 (PR 819 v2, PR 873 v3): recap black frames are normalized
        // against the window's darkness, so earlier recaps are found again.
        AnalysisMode::Recap => format!(
            "analysis|v3|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}|min={}|max={}\
             |detMin={}|detMax={}\
             |recapBlackFrames={}|bfmin={}|bfthr={}\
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
            c.analysis_percent,
            c.analysis_length_limit,
            adjustment(c),
        ),
        // v2 with `animePreview` (PR 948): the setting writes Preview
        // segments, so turning it off retires them.
        AnalysisMode::Preview => format!(
            "analysis|v2|mode={m}|action={a}|chap={}|fullchap={}|sbchap={}|min={}|max={}\
             |animePreview={}{}",
            c.chapter_analyzer_preview_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.minimum_preview_duration,
            c.maximum_preview_duration,
            b(c.anime_preview_from_credits_end),
            adjustment(c),
        ),
        AnalysisMode::Commercial | AnalysisMode::Unrecognized(_) => format!(
            "analysis|v1|mode={m}|action={a}|chap={}|fullchap={}|sbchap={}|min={}|max={}{}",
            c.chapter_analyzer_commercial_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.minimum_commercial_duration,
            c.maximum_commercial_duration,
            adjustment(c),
        ),
    };
    hash(&format!("{input}|ferrofin-analyzers={ANALYZERS}"))
}

/// `ConfigHasher.AdjustmentHash`: the time-adjustment settings every mode
/// shares.
fn adjustment(c: &IntroSkipperConfig) -> String {
    format!(
        "|chapAdjust={}|silence={}|keyframe={}\
         |endSnap={}|winIn={}|winOut={}\
         |noise={}|silDur={}\
         |startOffset={}|endOffset={}",
        b(c.adjust_intro_based_on_chapters),
        b(c.adjust_intro_based_on_silence),
        b(c.snap_to_keyframe),
        c.end_snap_threshold,
        c.adjust_window_inward,
        c.adjust_window_outward,
        c.silence_detection_maximum_noise,
        c.silence_detection_minimum_duration,
        c.intro_start_offset,
        c.intro_end_offset,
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
        Detection::Keyframe => "cache|v1|Keyframe".to_owned(),
        // A recap scan reports every frame (`amount=0`, PR 873); the token
        // retires the `amount=50` recap rows without touching other modes'.
        Detection::BlackFrame(mode) => format!(
            "cache|v1|BlackFrame|{}|threshold={}{}",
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
        // percentage (`d77a08d` PR 1171's v2).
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
        let intro = |c| analysis(c, AnalysisMode::Introduction, AnalyzerAction::Default, true);
        let credits = |c| analysis(c, AnalysisMode::Credits, AnalyzerAction::Default, true);
        assert_eq!(intro(&base), intro(&tweak));
        assert_ne!(credits(&base), credits(&tweak));
        // The action and the Chromaprint availability are part of it too.
        assert_ne!(
            intro(&base),
            analysis(
                &base,
                AnalysisMode::Introduction,
                AnalyzerAction::Chapter,
                true
            )
        );
        assert_ne!(
            intro(&base),
            analysis(
                &base,
                AnalysisMode::Introduction,
                AnalyzerAction::Default,
                false
            )
        );
        assert_eq!(intro(&base).len(), 16);
    }

    fn default_action(c: &IntroSkipperConfig, mode: AnalysisMode) -> String {
        analysis(c, mode, AnalyzerAction::Default, true)
    }

    /// `TestAnalysisConfigHash` (PR 947/948): the settings named for one mode
    /// that change another's result. `MinimumIntroDuration` is Chromaprint's
    /// minimum region for credits too (recaps use a card's fixed 3 s), and
    /// `AnimePreviewFromCreditsEnd` writes Preview segments while credits are
    /// analysed.
    #[rstest::rstest]
    #[case::intro_minimum_intro(AnalysisMode::Introduction, true)]
    #[case::intro_minimum_credits(AnalysisMode::Credits, true)]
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

    /// `AnimePreviewFromCreditsEnd_ChangesHash_ForBothModesItProduces`.
    #[rstest::rstest]
    #[case(AnalysisMode::Credits)]
    #[case(AnalysisMode::Preview)]
    fn anime_preview_changes_both_modes_it_produces(#[case] mode: AnalysisMode) {
        let on = IntroSkipperConfig {
            anime_preview_from_credits_end: true,
            ..IntroSkipperConfig::default()
        };
        let off = IntroSkipperConfig {
            anime_preview_from_credits_end: false,
            ..IntroSkipperConfig::default()
        };
        assert_ne!(default_action(&on, mode), default_action(&off, mode));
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
                true
            )
        );
        // The Preview hash carries the preview minimum; Credits does not.
        let preview_minimum = with(|c| c.minimum_preview_duration = 30);
        assert_eq!(
            default_action(&defaults, AnalysisMode::Credits),
            default_action(&preview_minimum, AnalysisMode::Credits)
        );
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

    /// Pinned, as `6dd8c2e` (PR 965) pins upstream's: a refactor must not
    /// change what a stored hash means. The defaults' hashes of the strings
    /// the 12.0 ports changed, computed apart from this code from the strings
    /// (12.0's inputs plus the analyzer-set token).
    #[test]
    fn the_changed_default_hashes_are_pinned() {
        let c = IntroSkipperConfig::default();
        // `bflegacy=False|bfVersion=3|nonblack=True` (PR 907).
        assert_eq!(
            default_action(&c, AnalysisMode::Credits),
            "991E16ADA3BA465F"
        );
        assert_eq!(
            default_action(&c, AnalysisMode::Preview),
            "0161674400ACE74F"
        );
        // Recap `v3` (PR 873).
        assert_eq!(default_action(&c, AnalysisMode::Recap), "4ABD2C33C3A845D2");
        assert_eq!(detection_cache(&c, Detection::Silence), "DDD7BD820C39FC7B");
        assert_eq!(
            detection_cache(&c, Detection::BlackInterval),
            "9AD6DBC1FE4C9C39"
        );
        // Only the recap scan's key carries `|amount=0` (PR 873).
        assert_eq!(
            detection_cache(&c, Detection::BlackFrame(AnalysisMode::Recap)),
            "4DD7033963B1713A"
        );
        assert_eq!(
            detection_cache(&c, Detection::BlackFrame(AnalysisMode::Credits)),
            "FBC0D4BD07E68320"
        );
        // The keyframe scan's pages and the cut starts (PR 1171, PR 1127).
        assert_eq!(
            detection_cache(&c, Detection::KeyframePage),
            "96373D9751D88252"
        );
        assert_eq!(detection_cache(&c, Detection::Cut), "CA19B0A702910BF4");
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
        let with = analysis(&c, mode, AnalyzerAction::Default, true);
        let without = analysis(&c, mode, AnalyzerAction::Default, false);
        assert_eq!(with != without, changes);
    }
}
