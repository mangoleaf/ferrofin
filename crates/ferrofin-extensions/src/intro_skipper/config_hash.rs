//! The analysis configuration hash — port of the plugin's
//! `ConfigHasher.Analysis` (intro-skipper `db09359`, with the 12.0 hash model
//! of `2c676a2` (PR 948), the detection-cache keys of `9080fbc` (PR 1163),
//! the per-mode playback offsets of `e1c9d80` and `148e6f6`, and the recap
//! black-frame scan of `0ad3fc5`/`9d2cee0` (PR 819, PR 873)).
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
            c.analysis_percent,
            c.analysis_length_limit,
            c.minimum_intro_duration,
            c.maximum_intro_duration,
            adjustment(c, mode),
        ),
        // v3 with `minRegion` (PR 948). Chromaprint's minimum shared region
        // for credits is `MinimumCreditsDuration` (`52daa3a`), already in
        // `min`; the token still carries `MinimumIntroDuration`, as upstream's
        // did until the credits pass froze it at the default's 15 (`9696ff5`,
        // PR 1102, gl-2126).
        // `bflegacy`/`bfVersion=3` (PR 907): the keyframe analyzer is the
        // default, so every season's credits are analysed again with it.
        // Kept at v3, and `ANALYZERS` unchanged, when the credits pass
        // replaced the chain, as upstream did: `bfVersion=3` already
        // re-analyses every season's credits once, with the pass. The pass
        // does not read `PreferChromaprint`, so its token keeps the
        // default's literal, and the chapter-marker toggle counts only for
        // the legacy analyzer that reads it (PR 1102 `9696ff5`).
        AnalysisMode::Credits => format!(
            "analysis|v3|mode={m}|action={a}|prefer=False|chap={}|fullchap={}|sbchap={}\
             |pct={}|maxCredits={}|maxMovie={}|probe={}\
             |minRegion={}\
             |min={}|bfmin={}|bfthr={}|bfchap={}\
             |bflegacy={}|bfrefine={}|bfVersion=3{}{fingerprint}{settled}\
             |animePreview={}{}{}{}",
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
            b(!c.use_legacy_black_frame_analyzer || c.use_chapter_markers_black_frame),
            b(c.use_legacy_black_frame_analyzer),
            b(c.refine_credits_boundary),
            // Only the keyframe analyzer reads DetectNonBlackCredits.
            if c.use_legacy_black_frame_analyzer {
                String::new()
            } else {
                format!("|nonblack={}", b(c.detect_non_black_credits))
            },
            b(c.anime_preview_from_credits_end),
            chapter_enhancement(c, action),
            preview_chapters(c, action),
            adjustment(c, mode),
        ),
        // v3 (PR 819 v2, PR 873 v3): recap black frames are normalized
        // against the window's darkness, so earlier recaps are found again.
        AnalysisMode::Recap => format!(
            "analysis|v3|mode={m}|action={a}|prefer={}|chap={}|fullchap={}|sbchap={}|min={}|max={}\
             |detMin={}|detMax={}\
             |recapBlackFrames={}|bfmin={}|bfthr={}{}\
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
            c.analysis_percent,
            c.analysis_length_limit,
            adjustment(c, mode),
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
    hash(&format!("{input}|ferrofin-analyzers={ANALYZERS}"))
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

    /// `PlaybackOffsets_InvalidateOnlyTheirAnalysisMode` (intro-skipper
    /// `148e6f6`).
    #[test]
    fn playback_offsets_invalidate_only_their_analysis_mode() {
        let hash = |c: &IntroSkipperConfig, mode| analysis(c, mode, AnalyzerAction::Default, true);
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
        analysis(c, mode, AnalyzerAction::Default, true)
    }

    /// `TestAnalysisConfigHash` (PR 947/948): the settings named for one mode
    /// that change another's hash. The Credits hash still carries
    /// `MinimumIntroDuration` as `minRegion`, though Chromaprint's credits
    /// minimum is `MinimumCreditsDuration` since `52daa3a`: upstream's kept it
    /// until `9696ff5` froze it (gl-2126). Recaps use a card's fixed 3 s, and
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
        let credits = |c| analysis(c, AnalysisMode::Credits, action, true);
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

    /// Pinned, as `6dd8c2e` (PR 965) pins upstream's: a refactor must not
    /// change what a stored hash means. The defaults' hashes of the strings
    /// the 12.0 ports changed, computed apart from this code from the strings
    /// (12.0's inputs, its per-mode `AdjustmentHash` included, plus the
    /// analyzer-set token).
    #[test]
    fn the_changed_default_hashes_are_pinned() {
        let c = IntroSkipperConfig::default();
        // The Chromaprint modes carry the audio stream choice (PR 879).
        assert_eq!(
            default_action(&c, AnalysisMode::Introduction),
            "AC5D9B0A0B137C0D"
        );
        // `bflegacy=False|bfVersion=3|nonblack=True` (PR 907).
        assert_eq!(
            default_action(&c, AnalysisMode::Credits),
            "E5FA1C6D3F2A4532"
        );
        // A preferred language adds the ffmpeg ranking token (PR 1109).
        let english = IntroSkipperConfig {
            preferred_audio_language: "eng".to_owned(),
            ..IntroSkipperConfig::default()
        };
        assert_eq!(
            default_action(&english, AnalysisMode::Introduction),
            "BC322C8F0279469B"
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
        // Recap `v3` (PR 873).
        assert_eq!(default_action(&c, AnalysisMode::Recap), "6CE87D2A0A622C1D");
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
