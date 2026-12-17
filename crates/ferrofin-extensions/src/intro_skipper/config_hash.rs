//! The analysis configuration hash — port of the plugin's
//! `ConfigHasher.Analysis` (intro-skipper `db09359`, with the 12.0 hash model
//! of `2c676a2` (PR 948), the detection-cache keys of `9080fbc` (PR 1163) and
//! the chapter source token of `fe9e4dc` (PR 1093)).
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

/// A season's hash inputs (`SeasonHashInputs`, PR 994, PR 995, PR 1180):
/// its overrides of `AnalysisPercent` and `AnalysisLengthLimit` (`None`
/// inherits the setting), and whether it derives previews from the credits
/// end (`ShouldDerivePreview`). The default is a season with no overrides
/// that derives none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SeasonInputs {
    /// The season's `AnalysisPercent`.
    pub analysis_percent: Option<i32>,
    /// The season's `AnalysisLengthLimit`, minutes.
    pub analysis_length_limit: Option<i32>,
    /// Whether the season derives previews from the credits end.
    pub preview_from_credits_end: bool,
}

/// `ConfigHasher.Analysis(config, mode, action, ffmpegValid, season)`.
#[must_use]
pub(super) fn analysis(
    c: &IntroSkipperConfig,
    mode: AnalysisMode,
    action: AnalyzerAction,
    ffmpeg_valid: bool,
    season: &SeasonInputs,
) -> String {
    let (m, a) = (mode_name(mode), action_name(action));
    let percent = season.analysis_percent.unwrap_or(c.analysis_percent);
    let limit = season
        .analysis_length_limit
        .unwrap_or(c.analysis_length_limit);
    let derive = b(season.preview_from_credits_end);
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
            percent,
            limit,
            c.minimum_intro_duration,
            c.maximum_intro_duration,
            adjustment(c),
        ),
        // v3 with `minRegion` (PR 948). The credits pass reads neither
        // `AnalysisPercent` (its window is the last `MaximumCreditsDuration`
        // seconds, PR 885) nor `MinimumIntroDuration` (Chromaprint's credits
        // minimum is `MinimumCreditsDuration`), so their tokens keep the
        // defaults' literals (PR 1102 `9696ff5`): the default configuration
        // keeps its hash.
        AnalysisMode::Credits => format!(
            "analysis|v3|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}\
             |pct=25|maxCredits={}|maxMovie={}|probe={}\
             |minRegion=15\
             |min={}|bfmin={}|bfthr={}|bfchap={}\
             |bfalt={}|bfrefine={}|bfaltVersion=2{}{fingerprint}\
             |animePreview={}{}",
            b(c.prefer_chromaprint),
            c.chapter_analyzer_end_credits_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.maximum_credits_duration,
            c.maximum_movie_credits_duration,
            b(c.probe_audio_duration),
            c.minimum_credits_duration,
            c.black_frame_minimum_percentage,
            c.black_frame_threshold,
            b(c.use_chapter_markers_black_frame),
            b(c.use_alternative_black_frame_analyzer),
            b(c.refine_credits_boundary),
            // Only the alternative analyzer reads DetectNonBlackCredits.
            if c.use_alternative_black_frame_analyzer {
                format!("|nonblack={}", b(c.detect_non_black_credits))
            } else {
                String::new()
            },
            derive,
            adjustment(c),
        ),
        AnalysisMode::Recap => format!(
            "analysis|v1|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}|min={}|max={}\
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
            percent,
            limit,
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
            derive,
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
    let source = chapter_source(c);
    hash(&format!("{input}{source}|ferrofin-analyzers={ANALYZERS}"))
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
    KeyframeVisual,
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
        Detection::BlackFrame(mode) => format!(
            "cache|v1|BlackFrame|{}|threshold={}",
            mode_name(mode),
            c.black_frame_threshold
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
        Detection::KeyframeVisual => "cache|v1|KeyframeVisual|Credits".to_owned(),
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
        // Only the alternative analyzer reads DetectNonBlackCredits.
        let alternative = |non_black| IntroSkipperConfig {
            use_alternative_black_frame_analyzer: true,
            detect_non_black_credits: non_black,
            ..IntroSkipperConfig::default()
        };
        let default_analyzer = |non_black| IntroSkipperConfig {
            detect_non_black_credits: non_black,
            ..IntroSkipperConfig::default()
        };
        assert_ne!(
            default_action(&alternative(true), AnalysisMode::Credits),
            default_action(&alternative(false), AnalysisMode::Credits)
        );
        assert_eq!(
            default_action(&default_analyzer(true), AnalysisMode::Credits),
            default_action(&default_analyzer(false), AnalysisMode::Credits)
        );
    }

    /// Pinned, as `6dd8c2e` (PR 965) pins upstream's: a refactor must not
    /// change what a stored hash means. The defaults' hashes of the strings
    /// this phase changed, computed apart from this code from the strings
    /// (12.0's inputs plus the analyzer-set token). Credits was
    /// `58A153124FEB51D9` under the credits chapter pattern before `fc9580b`,
    /// which reruns Credits once in every season, as upstream's new default
    /// does.
    #[test]
    fn the_changed_default_hashes_are_pinned() {
        let c = IntroSkipperConfig::default();
        assert_eq!(
            default_action(&c, AnalysisMode::Credits),
            "548DDF8B74610A9B"
        );
        assert_eq!(
            default_action(&c, AnalysisMode::Preview),
            "0161674400ACE74F"
        );
        assert_eq!(detection_cache(&c, Detection::Silence), "DDD7BD820C39FC7B");
        assert_eq!(
            detection_cache(&c, Detection::BlackInterval),
            "9AD6DBC1FE4C9C39"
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
            "96196C1A6C5A5EAB"
        );
        assert_eq!(
            default_action(&embedded, AnalysisMode::Preview),
            "CF0D08830EEB13DD"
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
}
