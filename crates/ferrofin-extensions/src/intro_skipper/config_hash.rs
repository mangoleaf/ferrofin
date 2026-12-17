//! The analysis configuration hash — port of the plugin's
//! `ConfigHasher.Analysis` (intro-skipper `db09359`, with the 12.0 hash model
//! of `2c676a2` (PR 948), the detection-cache keys of `9080fbc` (PR 1163),
//! the chapter source token of `fe9e4dc` (PR 1093), and the subtitle and
//! recap end tokens of `7a9b3b7` (PR 1075) and `67c224a` (PR 1076)).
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

/// `ChapterBeforeSubtitlePrecedenceToken`: with subtitle detection active, a
/// chapter match outranks a subtitle one.
const CHAPTER_BEFORE_SUBTITLE: &str = "|chapterBeforeSubtitle=v1";
/// `SubtitleHashPrefix`: a hash with subtitle detection active carries the
/// hash without it, `subtitle-v1:{conventional}:{full}`, so a change of the
/// subtitle settings alone can be told from any other.
const SUBTITLE_HASH_PREFIX: &str = "subtitle-v1:";
/// `PreviewAnchorToken`: credits-derived previews run from the end of the
/// last credits run to the episode end. Present only while previews derive
/// from the credits.
const PREVIEW_ANCHOR: &str = "|previewAnchor=lastCredits";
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

/// `ConfigHasher.Analysis(config, mode, action, ffmpegValid)`. With subtitle
/// detection active for the mode, the compound
/// `subtitle-v1:{conventional}:{full}` form, the conventional hash leaving
/// the subtitle settings out; otherwise the conventional hash alone, so the
/// subtitle settings change no hash while their detection is off.
#[must_use]
pub(super) fn analysis(
    c: &IntroSkipperConfig,
    mode: AnalysisMode,
    action: AnalyzerAction,
    ffmpeg_valid: bool,
) -> String {
    let conventional = mode_hash(c, mode, action, ffmpeg_valid, false);
    if c.active_subtitle_pattern(mode).is_none() {
        return conventional;
    }
    format!(
        "{SUBTITLE_HASH_PREFIX}{conventional}:{}",
        mode_hash(c, mode, action, ffmpeg_valid, true)
    )
}

/// One `ConfigHasher.Analysis` input string's hash, with the subtitle
/// settings (`includeSubtitleSettings`) or without.
#[allow(clippy::too_many_lines)] // one format per mode, as upstream's switch
fn mode_hash(
    c: &IntroSkipperConfig,
    mode: AnalysisMode,
    action: AnalyzerAction,
    ffmpeg_valid: bool,
    subtitles: bool,
) -> String {
    let (m, a) = (mode_name(mode), action_name(action));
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
        AnalysisMode::Credits => format!(
            "analysis|v3|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}\
             |pct={}|maxCredits={}|maxMovie={}|probe={}\
             |minRegion={}\
             |min={}|bfmin={}|bfthr={}|bfchap={}\
             |bfalt={}|bfrefine={}|bfaltVersion=2{}{fingerprint}\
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
            b(c.use_alternative_black_frame_analyzer),
            b(c.refine_credits_boundary),
            // Only the alternative analyzer reads DetectNonBlackCredits.
            if c.use_alternative_black_frame_analyzer {
                format!("|nonblack={}", b(c.detect_non_black_credits))
            } else {
                String::new()
            },
            b(c.anime_preview_from_credits_end),
            adjustment(c),
        ),
        AnalysisMode::Recap => format!(
            "analysis|v1|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}|min={}|max={}{precedence}\
             |detMin={}|detMax={}\
             |recapBlackFrames={}|bfmin={}|bfthr={}{RECAP_STING_END}\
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
            c.analysis_percent,
            c.analysis_length_limit,
            adjustment(c),
        ),
        // v2 with `animePreview` (PR 948): the setting writes Preview
        // segments, so turning it off retires them.
        AnalysisMode::Preview => format!(
            "analysis|v2|mode={m}|action={a}|chap={}|fullchap={}|sbchap={}|min={}|max={}{precedence}\
             |animePreview={}{}{subtitle}{}",
            c.chapter_analyzer_preview_pattern,
            b(c.full_length_chapters),
            b(c.enable_sponsor_block_chapter_detection),
            c.minimum_preview_duration,
            c.maximum_preview_duration,
            b(c.anime_preview_from_credits_end),
            if c.anime_preview_from_credits_end {
                PREVIEW_ANCHOR
            } else {
                ""
            },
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
                    analysis(&table, mode, action, true),
                    analysis(&embedded, mode, action, true),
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

    /// `67c224a` (PR 1076): every Recap hash carries `|stingEnd=black2`, so
    /// each season re-analyses Recap once; with subtitle detection active,
    /// Recap and Preview take 12.0's compound form, whose first part is the
    /// hash without it. Pinned, computed apart from this code from the
    /// strings.
    #[test]
    fn the_recap_and_subtitle_hashes_are_pinned() {
        let c = IntroSkipperConfig::default();
        assert_eq!(default_action(&c, AnalysisMode::Recap), "C1FE277FEEB69F9B");
        let recap = IntroSkipperConfig {
            enable_subtitle_recap_detection: true,
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&recap, AnalysisMode::Recap),
            "subtitle-v1:C1FE277FEEB69F9B:8A1131E05C662D5F"
        );
        let preview = IntroSkipperConfig {
            enable_subtitle_preview_detection: true,
            subtitle_languages: "ger, EN".to_owned(),
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&preview, AnalysisMode::Preview),
            "subtitle-v1:0161674400ACE74F:F7A338CD378EDE66"
        );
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

    /// `PreviewAnchorToken`: only while anime previews derive.
    #[test]
    fn the_preview_anchor_follows_the_anime_preview_setting() {
        let off = IntroSkipperConfig::default();
        let on = IntroSkipperConfig {
            anime_preview_from_credits_end: true,
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&off, AnalysisMode::Preview),
            "0161674400ACE74F"
        );
        assert_ne!(
            default_action(&on, AnalysisMode::Preview),
            default_action(&off, AnalysisMode::Preview)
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
        let with = analysis(&c, mode, AnalyzerAction::Default, true);
        let without = analysis(&c, mode, AnalyzerAction::Default, false);
        assert_eq!(with != without, changes);
    }
}
