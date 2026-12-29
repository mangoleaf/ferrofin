//! The chapter analyzer — port of the plugin's `ChapterAnalyzer`
//! (intro-skipper `db09359`, with `12.0`'s chapter patterns, `14929a7` PR
//! 1132, `6a5bb66` PR 1133 and `fc9580b` PR 1134, the chapters the season
//! pass reads, `fe9e4dc` PR 1093, and chapter-sourced ends, `8b861eb` PR
//! 1118): a segment is a chapter whose name matches the mode's pattern (or
//! SponsorBlock label), whose length is within the mode's bounds, and whose
//! neighbour (the next one; the previous one for credits and previews, which
//! are searched from the end) does not match too.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Mutex;

use fancy_regex::{Regex, RegexBuilder};
use ferrofin_model::entities_media::ChapterInfo;
use ferrofin_model::intro_skipper::{AnalysisMode as Mode, SegmentSource};
use ferrofin_traits::error::ServiceError;

use super::engine::Item;
use super::queue::{Category, QueuedEpisode};
use super::{DetectSegmentsTask, IntroSkipperConfig};

/// SponsorBlock labels that are ambiguous for any one mode: Commercial's.
const AMBIGUOUS_SPONSOR_BLOCK_LABELS: [&str; 5] = [
    "intermission/intro animation",
    "preview/recap",
    "preview/recap/hook",
    "hook",
    "hook/greetings",
];

/// `_sponsorBlockChapterLabels`: the SponsorBlock labels of each mode.
fn sponsor_block_labels(mode: Mode) -> &'static [&'static str] {
    match mode {
        Mode::Introduction => &["intro"],
        Mode::Credits => &["outro", "endcards/credits"],
        Mode::Preview => &["preview"],
        Mode::Recap => &["recap"],
        Mode::Commercial => &[
            "sponsor",
            "selfpromo",
            "self promotion",
            "unpaid/self promotion",
            "interaction",
            "interaction reminder",
            "interaction reminder (subscribe)",
            "intermission",
            "filler",
            "tangents/jokes",
            "music_offtopic",
            "music: non-music section",
            "non-music section",
        ],
        Mode::Unrecognized(_) => &[],
    }
}

/// The mode's chapter-name pattern.
fn pattern(c: &IntroSkipperConfig, mode: Mode) -> &str {
    match mode {
        Mode::Introduction => &c.chapter_analyzer_introduction_pattern,
        Mode::Credits => &c.chapter_analyzer_end_credits_pattern,
        Mode::Recap => &c.chapter_analyzer_recap_pattern,
        Mode::Preview => &c.chapter_analyzer_preview_pattern,
        Mode::Commercial => &c.chapter_analyzer_commercial_pattern,
        Mode::Unrecognized(_) => "",
    }
}

/// The mode's pattern compiled as .NET's `RegexOptions.IgnoreCase |
/// RegexOptions.CultureInvariant` (`ChapterPatternOptions`, PR 1133: under a
/// Turkish server culture, `IgnoreCase` alone does not fold I to i; Rust's
/// case folding never follows a culture), through [`dotnet_pattern`]; `None`
/// when blank. An invalid one matches nothing (SponsorBlock labels still
/// do), as upstream skips it (`LogInvalidChapterPattern`); the pattern is part
/// of the configuration hash, so fixing it re-analyses.
fn compile(expression: &str) -> Option<Regex> {
    if expression.trim().is_empty() {
        return None;
    }
    match dotnet_regex(expression) {
        Ok(regex) => Some(regex),
        Err(err) => {
            if first_report(&format!("invalid {expression}")) {
                tracing::warn!(%err, expression, "intro skipper: invalid chapter pattern; skipping its chapter matches");
            }
            None
        }
    }
}

/// A .NET pattern compiled as the plugin compiles its chapter and subtitle
/// patterns, `RegexOptions.IgnoreCase | RegexOptions.CultureInvariant`,
/// through [`dotnet_pattern`]; the error when it is not a valid pattern.
pub(super) fn dotnet_regex(expression: &str) -> Result<Regex, fancy_regex::Error> {
    RegexBuilder::new(&dotnet_pattern(expression))
        .case_insensitive(true)
        .build()
}

/// Whether this is the first report of `what` in this run of the server: a
/// pattern's problem is logged once, not once per chapter or pass.
pub(super) fn first_report(what: &str) -> bool {
    static REPORTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    REPORTED.lock().map_or(true, |mut reported| {
        reported.get_or_insert_default().insert(what.to_owned())
    })
}

/// A .NET pattern as fancy-regex reads it. Outside a character class, .NET's
/// `$` and `\Z` also match before a final `\n` (without
/// `RegexOptions.Multiline`); fancy-regex's `$` does not, and its `\Z` skips
/// any number of them. Both become `(?=\n?\z)`. A pattern that turns on
/// multiline mode inline (`(?m)`) is left as it is, `$` then meaning a line
/// end in both. .NET's `\w` is `[\p{L}\p{Mn}\p{Nd}\p{Pc}]`, Rust's also holds
/// letter numbers (`Ⅷ`) and the other marks, so `\w` and `\W` are spelled
/// out. .NET's `\b` and `\B` (outside a class) look for its own word
/// characters, which for a boundary also take the zero-width joiner and
/// non-joiner (`IsBoundaryWordChar`), so they are spelled out as lookarounds.
/// Inside a class, .NET reads `[`, `&&` and `~~` as characters, the regex
/// crate as a nested class and set operations, so they are escaped.
/// shortcut: .NET's class subtraction (`[a-z-[aeiou]]`) is not translated;
/// no default uses it, so translate it if a pattern ever needs it.
pub(crate) fn dotnet_pattern(expression: &str) -> Cow<'_, str> {
    const END: &str = r"(?=\n?\z)";
    const WORD: &str = r"\p{L}\p{Mn}\p{Nd}\p{Pc}";
    const BOUNDARY: &str = r"(?:(?<=[\p{L}\p{Mn}\p{Nd}\p{Pc}\x{200C}\x{200D}])(?![\p{L}\p{Mn}\p{Nd}\p{Pc}\x{200C}\x{200D}])|(?<![\p{L}\p{Mn}\p{Nd}\p{Pc}\x{200C}\x{200D}])(?=[\p{L}\p{Mn}\p{Nd}\p{Pc}\x{200C}\x{200D}]))";
    const NOT_BOUNDARY: &str = r"(?:(?<=[\p{L}\p{Mn}\p{Nd}\p{Pc}\x{200C}\x{200D}])(?=[\p{L}\p{Mn}\p{Nd}\p{Pc}\x{200C}\x{200D}])|(?<![\p{L}\p{Mn}\p{Nd}\p{Pc}\x{200C}\x{200D}])(?![\p{L}\p{Mn}\p{Nd}\p{Pc}\x{200C}\x{200D}]))";
    let mut out = String::with_capacity(expression.len() + 8);
    let mut chars = expression.chars().peekable();
    // Inside `[…]`, and whether a `]` there would be the class's first
    // character (a literal in .NET).
    let (mut in_class, mut class_start) = (false, false);
    while let Some(c) = chars.next() {
        let first = std::mem::take(&mut class_start);
        match c {
            '\\' => match chars.next() {
                Some('Z') if !in_class => out.push_str(END),
                Some('b') if !in_class => out.push_str(BOUNDARY),
                Some('B') if !in_class => out.push_str(NOT_BOUNDARY),
                Some('w') if in_class => out.push_str(WORD),
                Some('w') => out.extend(["[", WORD, "]"]),
                // Inside a class, a nested one: the regex crate's union.
                Some('W') => out.extend(["[^", WORD, "]"]),
                Some(escaped) => {
                    out.push(c);
                    out.push(escaped);
                }
                None => out.push(c),
            },
            '[' if !in_class => {
                in_class = true;
                out.push(c);
                if chars.peek() == Some(&'^') {
                    out.push('^');
                    chars.next();
                }
                class_start = true;
            }
            ']' if in_class && !first => {
                in_class = false;
                out.push(c);
            }
            '[' | '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            '(' if !in_class && chars.peek() == Some(&'?') => {
                out.push(c);
                out.push('?');
                chars.next();
                let options: String = chars
                    .clone()
                    .take_while(|o| o.is_ascii_alphabetic() || *o == '-')
                    .collect();
                if options.split('-').next().is_some_and(|on| on.contains('m')) {
                    return Cow::Borrowed(expression);
                }
            }
            '$' if !in_class => out.push_str(END),
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// `TryGetSponsorBlockChapterLabel`: the label after `[SponsorBlock]:`.
fn sponsor_block_label(name: &str) -> Option<&str> {
    const PREFIX: &str = "[SponsorBlock]:";
    let head = name.get(..PREFIX.len())?;
    head.eq_ignore_ascii_case(PREFIX)
        .then(|| name[PREFIX.len()..].trim())
}

/// `ChapterMatches`: a SponsorBlock label of the mode, else the pattern. A
/// match that exhausts fancy-regex's backtracking budget is no match, as one
/// past upstream's 1 s match timeout is (`LogChapterPatternTimedOut`, PR
/// 1093), warned about once per pattern.
fn chapter_matches(name: &str, regex: Option<&Regex>, mode: Mode, sponsor_block: bool) -> bool {
    if sponsor_block && let Some(label) = sponsor_block_label(name) {
        let ambiguous = mode == Mode::Commercial
            && AMBIGUOUS_SPONSOR_BLOCK_LABELS
                .iter()
                .any(|l| l.eq_ignore_ascii_case(label));
        if ambiguous
            || sponsor_block_labels(mode)
                .iter()
                .any(|l| l.eq_ignore_ascii_case(label))
        {
            return true;
        }
    }
    regex.is_some_and(|r| {
        r.is_match(name).unwrap_or_else(|err| {
            if first_report(&format!("runaway {}", r.as_str())) {
                tracing::warn!(%err, ?mode, name, "intro skipper: the chapter pattern gave up on a chapter, which counts as no match; simplify the pattern in the plugin settings");
            } else {
                tracing::debug!(%err, ?mode, name, "intro skipper: chapter pattern gave up; no match");
            }
            false
        })
    })
}

/// `GetBounds`: the chapter lengths the mode accepts.
fn bounds(c: &IntroSkipperConfig, mode: Mode, entry: &QueuedEpisode) -> (f64, f64) {
    if c.full_length_chapters {
        // A second's margin at either end.
        return (1.0, entry.duration - 1.0);
    }
    let (min, max) = match mode {
        Mode::Introduction => (c.minimum_intro_duration, c.maximum_intro_duration),
        Mode::Credits => (
            c.minimum_credits_duration,
            if entry.category == Category::Movie {
                c.maximum_movie_credits_duration
            } else {
                c.maximum_credits_duration
            },
        ),
        Mode::Recap => (c.minimum_recap_duration, c.maximum_recap_duration),
        Mode::Preview => (c.minimum_preview_duration, c.maximum_preview_duration),
        Mode::Commercial | Mode::Unrecognized(_) => {
            (c.minimum_commercial_duration, c.maximum_commercial_duration)
        }
    };
    (f64::from(min), f64::from(max))
}

/// Ticks as seconds.
#[allow(clippy::cast_precision_loss)]
pub(super) fn seconds(ticks: i64) -> f64 {
    ticks as f64 / 10_000_000.0
}

/// `AllowsMultipleMatches` (`1390a29`): commercials come several to an
/// episode, and a run of matching chapters (Sponsor, then Self Promotion) is
/// the normal shape of an ad break; for the other modes a second match is
/// more likely noise.
fn allows_multiple_matches(mode: Mode) -> bool {
    mode == Mode::Commercial
}

/// `FindMatchingChapters`: the acceptable chapters, searched from the end for
/// credits and previews; the first only, unless the mode
/// [allows several](allows_multiple_matches). The last chapter runs to the
/// end of the item.
fn find_matching_chapters(
    entry: &QueuedEpisode,
    chapters: &[ChapterInfo],
    regex: Option<&Regex>,
    mode: Mode,
    (c, sponsor_block): (&IntroSkipperConfig, bool),
) -> Vec<(f64, f64)> {
    let reversed = matches!(mode, Mode::Credits | Mode::Preview);
    let (min, max) = bounds(c, mode, entry);
    let named = |i: usize| {
        chapters
            .get(i)
            .and_then(|ch| ch.name.as_deref())
            .filter(|n| !n.trim().is_empty())
    };
    let mut matches = Vec::new();
    let order: Box<dyn Iterator<Item = usize>> = if reversed {
        Box::new((0..chapters.len()).rev())
    } else {
        Box::new(0..chapters.len())
    };
    for i in order {
        let Some(name) = named(i) else {
            continue;
        };
        let start = seconds(chapters[i].start_position_ticks);
        let end = chapters
            .get(i + 1)
            .map_or(entry.duration, |next| seconds(next.start_position_ticks));
        let length = end - start;
        if length < min || length > max {
            tracing::trace!(
                item = entry.name,
                name,
                start,
                end,
                "intro skipper: chapter ignored (invalid duration)"
            );
            continue;
        }
        if !chapter_matches(name, regex, mode, sponsor_block) {
            continue;
        }
        if allows_multiple_matches(mode) {
            matches.push((start, end));
            continue;
        }
        // A matching neighbour makes a single match's boundary ambiguous.
        let adjacent = if reversed {
            i.checked_sub(1).and_then(named)
        } else {
            named(i + 1)
        };
        if adjacent.is_some_and(|n| chapter_matches(n, regex, mode, sponsor_block)) {
            tracing::trace!(
                item = entry.name,
                name,
                "intro skipper: chapter ignored (adjacent chapter also matches)"
            );
            continue;
        }
        matches.push((start, end));
        break;
    }
    matches
}

/// `FindFirstMatchStart`: where the first chapter matching the mode starts
/// at or after `from`, by the mode's pattern and duration limits but without
/// [`find_matching_chapters`]' single-match rules (`f9762a6`, PR 1116). The
/// credits pass reads it for the preview chapter that ends the story after a
/// credits chapter.
fn first_match_start(
    entry: &QueuedEpisode,
    chapters: &[ChapterInfo],
    regex: Option<&Regex>,
    mode: Mode,
    (c, sponsor_block): (&IntroSkipperConfig, bool),
    from: f64,
) -> Option<f64> {
    let (min, max) = bounds(c, mode, entry);
    chapters.iter().enumerate().find_map(|(i, chapter)| {
        let name = chapter.name.as_deref().filter(|n| !n.trim().is_empty())?;
        let start = seconds(chapter.start_position_ticks);
        let end = chapters
            .get(i + 1)
            .map_or(entry.duration, |next| seconds(next.start_position_ticks));
        (start >= from
            && end - start >= min
            && end - start <= max
            && chapter_matches(name, regex, mode, sponsor_block))
        .then_some(start)
    })
}

/// The credits pass's chapter reads, with the credits and preview patterns
/// compiled once per pass (`ChapterAnalyzer.GetExpression`).
pub(super) struct CreditsChapters<'a> {
    config: &'a IntroSkipperConfig,
    credits: Option<Regex>,
    preview: Option<Regex>,
}

impl<'a> CreditsChapters<'a> {
    pub(super) fn new(config: &'a IntroSkipperConfig) -> Self {
        Self {
            config,
            credits: compile(pattern(config, Mode::Credits)),
            preview: compile(pattern(config, Mode::Preview)),
        }
    }

    /// `FindChapterCandidates(episode, Credits)`: the credits chapter match,
    /// if any (one at most: credits allow a single match).
    pub(super) fn matches(
        &self,
        entry: &QueuedEpisode,
        chapters: &[ChapterInfo],
    ) -> Vec<(f64, f64)> {
        let sponsor_block = self.config.enable_sponsor_block_chapter_detection;
        find_matching_chapters(
            entry,
            chapters,
            self.credits.as_ref(),
            Mode::Credits,
            (self.config, sponsor_block),
        )
    }

    /// `FindChapterCandidates(episode, Preview)`: the preview chapter match,
    /// if any, whose range keeps card credits out of a preview (PR 1180).
    pub(super) fn preview_matches(
        &self,
        entry: &QueuedEpisode,
        chapters: &[ChapterInfo],
    ) -> Vec<(f64, f64)> {
        let sponsor_block = self.config.enable_sponsor_block_chapter_detection;
        find_matching_chapters(
            entry,
            chapters,
            self.preview.as_ref(),
            Mode::Preview,
            (self.config, sponsor_block),
        )
    }

    /// `FindFirstMatchStart(episode, Preview, from)`.
    pub(super) fn first_preview_start(
        &self,
        entry: &QueuedEpisode,
        chapters: &[ChapterInfo],
        from: f64,
    ) -> Option<f64> {
        let sponsor_block = self.config.enable_sponsor_block_chapter_detection;
        first_match_start(
            entry,
            chapters,
            self.preview.as_ref(),
            Mode::Preview,
            (self.config, sponsor_block),
            from,
        )
    }
}

impl DetectSegmentsTask {
    /// `ChapterAnalyzer.AnalyzeMediaFiles` with chapter detection only
    /// (`enableRecapBlackFrameFallback: false`, `7a9b3b7` PR 1075): each item
    /// still needing the mode gets its matching chapters (a commercial's
    /// several), adjusted (offsets and episode start and end snaps only) and
    /// stored together.
    pub(super) async fn chapter_analyzer(
        &self,
        items: &mut [Item],
        mode: Mode,
        config: &IntroSkipperConfig,
    ) -> Result<(), ServiceError> {
        let sponsor_block = config.enable_sponsor_block_chapter_detection;
        let expression = pattern(config, mode);
        if expression.trim().is_empty() && !sponsor_block {
            return Ok(());
        }
        let regex = compile(expression);
        for item in items.iter_mut().filter(|i| i.needs_analysis(mode)) {
            let found: Vec<(f64, f64)> = find_matching_chapters(
                &item.entry,
                &item.chapters,
                regex.as_ref(),
                mode,
                (config, sponsor_block),
            )
            .into_iter()
            .filter(|(_, end)| *end > 0.0)
            .collect();
            if found.is_empty() {
                continue;
            }
            // A chapter range sits on authored marks: no chapter, silence or
            // keyframe snap (8b861eb PR 1118).
            self.store_found(item, mode, &found, config, true, SegmentSource::Chapter)
                .await?;
        }
        Ok(())
    }

    /// `ChapterAnalyzer.AnalyzeMediaFiles` with the recap black-frame
    /// fallback only (`enableChapterDetection: false`, `7a9b3b7` PR 1075),
    /// the analyzer after the chapter one (and the subtitle one, when it
    /// runs): each item still needing a recap gets one from black frames
    /// (`DetectRecapUsingBlackFrames`), adjusted like any detected range. A
    /// fallback that fails or times out leaves the item failed (PR 948).
    pub(super) async fn recap_black_frame_analyzer(
        &self,
        items: &mut [Item],
        config: &IntroSkipperConfig,
    ) -> Result<(), ServiceError> {
        for item in items.iter_mut().filter(|i| i.needs_analysis(Mode::Recap)) {
            let boundary = self.recap_boundary(&item.entry, config).await?;
            let range = match self
                .recap_from_black_frames(&item.entry, boundary, config)
                .await
            {
                Ok(Some(range)) if range.1 > 0.0 => range,
                Ok(_) => continue,
                Err(err) => {
                    item.failed(Mode::Recap, &err);
                    continue;
                }
            };
            let source = SegmentSource::BlackFrame;
            self.store_found(item, Mode::Recap, &[range], config, false, source)
                .await?;
        }
        Ok(())
    }
}

/// `TestChapterAnalyzer` (intro-skipper `db09359`).
#[cfg(test)]
#[allow(clippy::float_cmp)] // whole seconds
mod tests {
    use chrono::Utc;
    use uuid::Uuid;

    use super::*;

    /// `FindChapter`: "Cold Open" at 0, the early chapter at 60, "Main
    /// Episode" at 90 and the late chapter at 1890, in a 2000 s episode; the
    /// name under test is the early chapter for introductions, recaps and
    /// commercials, the late one for credits and previews.
    fn find_chapter(
        name: &str,
        mode: Mode,
        expression: Option<&str>,
        sponsor_block: bool,
    ) -> Option<(f64, f64)> {
        let early = matches!(mode, Mode::Introduction | Mode::Recap | Mode::Commercial);
        let chapter = |name: &str, seconds: i64| ChapterInfo {
            start_position_ticks: seconds * 10_000_000,
            name: Some(name.to_owned()),
            image_path: None,
            image_date_modified: Utc::now(),
            image_tag: None,
        };
        let chapters = [
            chapter("Cold Open", 0),
            chapter(if early { name } else { "Introduction" }, 60),
            chapter("Main Episode", 90),
            chapter(if early { "Credits" } else { name }, 1890),
        ];
        let entry = QueuedEpisode {
            series_name: String::new(),
            season_number: 1,
            series_id: Uuid::nil(),
            season_id: Uuid::nil(),
            episode_number: 1,
            episode_id: Uuid::nil(),
            name: String::new(),
            category: Category::Episode,
            is_excluded: false,
            path: String::new(),
            duration: 2000.0,
            date_added: None,
            intro_fingerprint_end: 0.0,
            credits_fingerprint_start: 0.0,
            credits_fingerprint_end: 0.0,
        };
        let c = IntroSkipperConfig::default();
        let regex = compile(expression.unwrap_or_else(|| pattern(&c, mode)));
        let found =
            find_matching_chapters(&entry, &chapters, regex.as_ref(), mode, (&c, sponsor_block));
        assert!(found.len() <= 1, "{found:?}");
        found.first().copied()
    }

    #[rstest::rstest]
    // ChapterExpression_MatchesExpectedLabels (12.0)
    #[case("Opening", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("OP", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Intro", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Intro:", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Intro Start", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Introduction", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("01 Intro", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("\u{266A} OP", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("OP1", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Opening Theme", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Opening Credits", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Opening - Koi Kaze", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Main Titles", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("1. Main Titles", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Logos/Main Title", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Opening Credits/Skyfall", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Opening (Song)", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Opening Sequence", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Abertura", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("\u{30AA}\u{30FC}\u{30D7}\u{30CB}\u{30F3}\u{30B0}", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("End Credits", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Ending", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Credit start", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Closing Credits", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Credits", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Credits:", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("The Credits", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("End Titles", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("ED1", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("ED - Song", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Ending Theme", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Closing", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Main Episode; Credits", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Abspann", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Encerramento", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("\u{266A} ED", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Final Credits", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Epilogue/End Credits", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("Preview", Mode::Preview, Some((1890.0, 2000.0)))]
    #[case("Trailer", Mode::Preview, Some((1890.0, 2000.0)))]
    #[case("Recap", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Previously", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Previously...", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Previously on Lost", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Previously, on Lost", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Last season on Lost", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Catch up on the story so far", Mode::Recap, Some((60.0, 90.0)))]
    #[case("The Road So Far", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Show - Recap", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Show \u{2013} Recap", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Show | Recap", Mode::Recap, Some((60.0, 90.0)))]
    #[case("(Recap)", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Chapter 01: Recap", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Lost: Previously On", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Previously in Show", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Previous Episode", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Last Time", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Last time\u{2026}", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Last time on Dragon Ball Z", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Earlier", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Summary", Mode::Recap, Some((60.0, 90.0)))]
    #[case("The Story So Far", Mode::Recap, Some((60.0, 90.0)))]
    #[case("Ad", Mode::Commercial, Some((60.0, 90.0)))]
    #[case("Advertisement", Mode::Commercial, Some((60.0, 90.0)))]
    #[case("Commercial", Mode::Commercial, Some((60.0, 90.0)))]
    #[case("Intermission", Mode::Commercial, Some((60.0, 90.0)))]
    // TestChapterExpressionIgnoresColonDelimitedEndLabels
    #[case("Intro: End", Mode::Introduction, None)]
    #[case("Opening: End", Mode::Introduction, None)]
    #[case("Credits: End", Mode::Credits, None)]
    #[case("Ending: End", Mode::Credits, None)]
    #[case("Preview: End", Mode::Preview, None)]
    #[case("Recap: End", Mode::Recap, None)]
    #[case("Previously: End", Mode::Recap, None)]
    #[case("Commercial: End", Mode::Commercial, None)]
    #[case("Intermission: End", Mode::Commercial, None)]
    // ChapterExpression_IgnoresTitlesThatOnlyContainAModeWord
    #[case("Opening Night", Mode::Introduction, None)]
    #[case("Grand Opening", Mode::Introduction, None)]
    #[case("Introduction to Tosca", Mode::Introduction, None)]
    #[case("Intro - What is THE DRAMA about?", Mode::Introduction, None)]
    #[case("Tokyo OP", Mode::Introduction, None)]
    #[case("Photo Op", Mode::Introduction, None)]
    #[case("Opening Credits", Mode::Credits, None)]
    #[case("Happy Ending", Mode::Credits, None)]
    #[case("Alternate Ending", Mode::Credits, None)]
    #[case("Ed Gein", Mode::Credits, None)]
    #[case("Meet Ed", Mode::Credits, None)]
    #[case("Credit Card", Mode::Credits, None)]
    #[case("ED-209", Mode::Credits, None)]
    // RecapExpression_IgnoresTitlesThatOnlyContainARecapWord
    #[case("The Last Supper", Mode::Recap, None)]
    #[case("Earlier That Day", Mode::Recap, None)]
    #[case("Executive Summary", Mode::Recap, None)]
    #[case("2023 Recap", Mode::Recap, None)]
    #[case("Last Time in New York", Mode::Recap, None)]
    #[case("Previously Unreleased", Mode::Recap, None)]
    #[case("Previously Onward", Mode::Recap, None)]
    #[case("Recapture", Mode::Recap, None)]
    #[case("Recap End", Mode::Recap, None)]
    #[case("Preview/Recap", Mode::Recap, None)]
    // TestCommercialExpressionIgnoresSponsorBlockOnlyAndEndLabels
    #[case("Intermission/Intro", Mode::Commercial, None)]
    #[case("Intermission/Intro Animation", Mode::Commercial, None)]
    #[case("Commercial End", Mode::Commercial, None)]
    #[case("Intermission End", Mode::Commercial, None)]
    #[case("Intermission/Intro End", Mode::Commercial, None)]
    #[case("Intermission/Intro Animation End", Mode::Commercial, None)]
    // ChapterExpression_IgnoresCaseUnderATurkishCulture (PR 1133), and
    // `RegexOptions.IgnoreCase`.
    #[case("END CREDITS", Mode::Credits, Some((1890.0, 2000.0)))]
    #[case("OPENING", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("opening", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("INTRO: end", Mode::Introduction, None)]
    #[case("Intro: END", Mode::Introduction, None)]
    // B16: a scene title is not an intro.
    #[case("The Intro Scene", Mode::Introduction, None)]
    // .NET's `$` also matches before one final newline ([`dotnet_pattern`]).
    #[case("Intro\n", Mode::Introduction, Some((60.0, 90.0)))]
    #[case("Intro\n\n", Mode::Introduction, None)]
    fn chapter_expressions(
        #[case] name: &str,
        #[case] mode: Mode,
        #[case] expected: Option<(f64, f64)>,
    ) {
        assert_eq!(find_chapter(name, mode, None, true), expected);
    }

    /// `TestSponsorBlockChapterLabelsMapToExpectedMode`: with no pattern, a
    /// SponsorBlock label matches its mode and no other.
    #[rstest::rstest]
    #[case("[SponsorBlock]: Intro", Mode::Introduction)]
    #[case("[SponsorBlock]: intro", Mode::Introduction)]
    #[case("[SponsorBlock]: Endcards/Credits", Mode::Credits)]
    #[case("[SponsorBlock]: Outro", Mode::Credits)]
    #[case("[SponsorBlock]: outro", Mode::Credits)]
    #[case("[SponsorBlock]: Preview", Mode::Preview)]
    #[case("[SponsorBlock]: preview", Mode::Preview)]
    #[case("[SponsorBlock]: Recap", Mode::Recap)]
    #[case("[SponsorBlock]: Sponsor", Mode::Commercial)]
    #[case("[SponsorBlock]: sponsor", Mode::Commercial)]
    #[case("[SponsorBlock]: Unpaid/Self Promotion", Mode::Commercial)]
    #[case("[SponsorBlock]: Self Promotion", Mode::Commercial)]
    #[case("[SponsorBlock]: selfpromo", Mode::Commercial)]
    #[case("[SponsorBlock]: Interaction Reminder (Subscribe)", Mode::Commercial)]
    #[case("[SponsorBlock]: interaction", Mode::Commercial)]
    #[case("[SponsorBlock]: Tangents/Jokes", Mode::Commercial)]
    #[case("[SponsorBlock]: Filler", Mode::Commercial)]
    #[case("[SponsorBlock]: filler", Mode::Commercial)]
    #[case("[SponsorBlock]: Music: Non-Music Section", Mode::Commercial)]
    #[case("[SponsorBlock]: Non-Music Section", Mode::Commercial)]
    #[case("[SponsorBlock]: music_offtopic", Mode::Commercial)]
    #[case("[SponsorBlock]: Intermission", Mode::Commercial)]
    #[case("[SponsorBlock]: Intermission/Intro Animation", Mode::Commercial)]
    #[case("[SponsorBlock]: Preview/Recap", Mode::Commercial)]
    #[case("[SponsorBlock]: Preview/Recap/Hook", Mode::Commercial)]
    #[case("[SponsorBlock]: Hook/Greetings", Mode::Commercial)]
    #[case("[SponsorBlock]: hook", Mode::Commercial)]
    fn sponsor_block_labels_map_to_their_mode(#[case] name: &str, #[case] expected: Mode) {
        for mode in [
            Mode::Introduction,
            Mode::Credits,
            Mode::Recap,
            Mode::Preview,
            Mode::Commercial,
        ] {
            let found = find_chapter(name, mode, Some(""), true);
            assert_eq!(found.is_some(), mode == expected, "{name} as {mode:?}");
        }
    }

    #[test]
    fn sponsor_block_detection_can_be_disabled() {
        let name = "[SponsorBlock]: Intermission/Intro Animation";
        assert_eq!(find_chapter(name, Mode::Commercial, Some(""), false), None);
    }

    #[test]
    fn an_unmapped_sponsor_block_chapter_falls_back_to_the_pattern() {
        let found = find_chapter(
            "[SponsorBlock]: Custom Intro",
            Mode::Introduction,
            Some("Custom Intro"),
            true,
        );
        assert_eq!(found, Some((60.0, 90.0)));
    }

    /// fancy-regex 0.19 rejected a variable-length lookbehind holding a
    /// backreference or an atomic group ("Variable length lookbehinds with fancy
    /// features"), so such an admin pattern matched nothing; 0.20 compiles it, as
    /// .NET does. For this atomic-group pattern the matches are .NET's too: each
    /// alternative is a fixed literal, so the direction a lookbehind is read in
    /// cannot change them.
    #[test]
    fn a_variable_length_lookbehind_with_an_atomic_group_compiles_and_matches() {
        let expression = Some(r"(?<=(?>the|my) )intro");
        for name in ["The Intro", "My Intro"] {
            assert_eq!(
                find_chapter(name, Mode::Introduction, expression, true),
                Some((60.0, 90.0)),
                "{name}"
            );
        }
        assert_eq!(
            find_chapter("Intro", Mode::Introduction, expression, true),
            None
        );
    }

    /// `$` and `\Z` outside a class become .NET's end (before one final
    /// newline); inside a class, escaped, or under an inline `(?m)` they stay.
    #[rstest::rstest]
    #[case(r"Intro$", r"Intro(?=\n?\z)")]
    #[case(r"Intro\Z", r"Intro(?=\n?\z)")]
    #[case(r"a\z", r"a\z")]
    #[case(r"[$]\$", r"[$]\$")]
    #[case(r"[]$]x$", r"[]$]x(?=\n?\z)")]
    #[case(r"[^]$]$", r"[^]$](?=\n?\z)")]
    #[case(r"[\]$]$", r"[\]$](?=\n?\z)")]
    #[case(r"(?i)a$", r"(?i)a(?=\n?\z)")]
    #[case(r"(?=x)a$", r"(?=x)a(?=\n?\z)")]
    #[case(r"(?-m)a$", r"(?-m)a(?=\n?\z)")]
    #[case(r"(?m)a$", r"(?m)a$")]
    #[case(r"\w+\W", r"[\p{L}\p{Mn}\p{Nd}\p{Pc}]+[^\p{L}\p{Mn}\p{Nd}\p{Pc}]")]
    #[case(r"[\w-]", r"[\p{L}\p{Mn}\p{Nd}\p{Pc}-]")]
    #[case(r"[x\W]", r"[x[^\p{L}\p{Mn}\p{Nd}\p{Pc}]]")]
    #[case(r"[[]", r"[\[]")]
    #[case(r"[a&&b~~c]", r"[a\&\&b\~\~c]")]
    #[case(r"a&&b~~", r"a&&b~~")]
    #[case(r"(?im:a$)", r"(?im:a$)")]
    #[case(r"[\b]", r"[\b]")]
    fn dotnet_ends_are_translated(#[case] expression: &str, #[case] translated: &str) {
        assert_eq!(dotnet_pattern(expression), translated);
    }

    /// The translated `$` matches where .NET's does.
    #[test]
    fn a_dollar_matches_before_one_final_newline() {
        let re = compile("^Intro$").expect("valid");
        let matches = |name: &str| re.is_match(name).expect("no backtrack limit");
        // `[x\W]`'s nested class compiles and means what .NET's does.
        let word = compile(r"^[x\W]$").expect("valid");
        for (name, matched) in [("x", true), (" ", true), ("\u{2167}", true), ("a", false)] {
            assert_eq!(word.is_match(name).expect("match"), matched, "{name}");
        }
        // Characters in a class, as .NET reads them.
        let class = compile(r"^[[a&&b]+$").expect("valid");
        for (name, matched) in [("[&", true), ("ab", true), ("c", false)] {
            assert_eq!(class.is_match(name).expect("match"), matched, "{name}");
        }
        assert!(matches("Intro"));
        assert!(matches("Intro\n"));
        assert!(!matches("Intro\n\n"));
        assert!(!matches("Intro\r\n"));
        assert!(!matches("Intro x"));
    }

    /// The patterns against .NET 10's `Regex.IsMatch` with upstream's options
    /// (`testdata/chapter_pattern_oracle.json`): the defaults, older defaults
    /// and patterns over the translated anchors and `\w`, on upstream's chapter
    /// names and case, culture, space and newline edges. The one difference is
    /// the long s (U+017F): .NET's case equivalence leaves it alone, Rust's
    /// Unicode case folding makes it an `s`.
    #[test]
    fn the_patterns_match_as_dotnet_does() {
        #[derive(serde::Deserialize)]
        struct Oracle {
            patterns: std::collections::HashMap<String, String>,
            names: Vec<String>,
            matches: std::collections::HashMap<String, Vec<usize>>,
        }
        let oracle: Oracle =
            serde_json::from_str(include_str!("testdata/chapter_pattern_oracle.json"))
                .expect("oracle");
        assert!(oracle.names.len() > 200 && oracle.patterns.len() > 10);
        let mut differ = Vec::new();
        for (key, expression) in &oracle.patterns {
            let regex = compile(expression).expect("valid");
            for (index, name) in oracle.names.iter().enumerate() {
                let dotnet = oracle.matches[key].contains(&index);
                if regex.is_match(name).expect("no backtrack limit") != dotnet {
                    differ.push((key.as_str(), name.as_str()));
                }
            }
        }
        assert!(
            differ.iter().all(|(_, name)| name.contains('\u{17F}')),
            "{differ:?}"
        );
    }

    /// An invalid pattern matches nothing (SponsorBlock labels still do).
    #[test]
    fn an_invalid_pattern_matches_nothing() {
        assert_eq!(
            find_chapter("Intro", Mode::Introduction, Some("(unclosed"), true),
            None
        );
        assert_eq!(
            find_chapter(
                "[SponsorBlock]: Intro",
                Mode::Introduction,
                Some("(unclosed"),
                true
            ),
            Some((60.0, 90.0))
        );
    }

    /// `TestCommercialKeepsEveryChapterOfConsecutiveMatchingRun`: an ad break
    /// of adjacent matching chapters keeps every one of them, where a single
    /// match's ambiguity rule would drop the front of the run.
    #[test]
    fn commercials_keep_every_chapter_of_a_run() {
        let chapter = |name: &str, seconds: i64| ChapterInfo {
            start_position_ticks: seconds * 10_000_000,
            name: Some(name.to_owned()),
            image_path: None,
            image_date_modified: Utc::now(),
            image_tag: None,
        };
        let chapters = [
            chapter("[SponsorBlock]: Sponsor", 0),
            chapter("[SponsorBlock]: Self Promotion", 30),
            chapter("Main Episode", 60),
        ];
        let entry = QueuedEpisode {
            series_name: String::new(),
            season_number: 1,
            series_id: Uuid::nil(),
            season_id: Uuid::nil(),
            episode_number: 1,
            episode_id: Uuid::nil(),
            name: String::new(),
            category: Category::Episode,
            is_excluded: false,
            path: String::new(),
            duration: 2000.0,
            date_added: None,
            intro_fingerprint_end: 0.0,
            credits_fingerprint_start: 0.0,
            credits_fingerprint_end: 0.0,
        };
        let c = IntroSkipperConfig::default();
        let regex = compile(pattern(&c, Mode::Commercial));
        let found = find_matching_chapters(
            &entry,
            &chapters,
            regex.as_ref(),
            Mode::Commercial,
            (&c, true),
        );
        assert_eq!(found, [(0.0, 30.0), (30.0, 60.0)]);
    }

    /// `GetBounds`: a chapter outside the mode's lengths is ignored, unless
    /// `FullLengthChapters`.
    #[test]
    fn chapter_lengths_follow_the_bounds() {
        let entry = |category| QueuedEpisode {
            series_name: String::new(),
            season_number: 1,
            series_id: Uuid::nil(),
            season_id: Uuid::nil(),
            episode_number: 1,
            episode_id: Uuid::nil(),
            name: String::new(),
            category,
            is_excluded: false,
            path: String::new(),
            duration: 7200.0,
            date_added: None,
            intro_fingerprint_end: 0.0,
            credits_fingerprint_start: 0.0,
            credits_fingerprint_end: 0.0,
        };
        let c = IntroSkipperConfig::default();
        assert_eq!(
            bounds(&c, Mode::Credits, &entry(Category::Episode)),
            (15.0, 450.0)
        );
        assert_eq!(
            bounds(&c, Mode::Credits, &entry(Category::Movie)),
            (15.0, 900.0)
        );
        let full = IntroSkipperConfig {
            full_length_chapters: true,
            ..c
        };
        assert_eq!(
            bounds(&full, Mode::Preview, &entry(Category::Episode)),
            (1.0, 7199.0)
        );
    }
}
