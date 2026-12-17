# Intro Skipper test data

`blackframe-alt-3`, `blackframe-alt-4` and `blackframe-alt-5` are ffmpeg
`blackframe` keyframe scans of real episodes' credits, copied verbatim from the
Intro Skipper plugin's test suite (`IntroSkipper.Tests/fingerprints/`,
github.com/intro-skipper/intro-skipper at `d920687`, GPL-3.0-only like
Ferrofin), where each line is logged by the scan's `blackframe@TOKEN`
instance. They are the oracle for `TestBlackFrames.TestFingerprint_Alt*`,
transliterated in `../keyframe_scan.rs`.

`chapter_pattern_oracle.json` is what .NET 10.0.14's
`Regex.IsMatch(name, pattern, RegexOptions.IgnoreCase | RegexOptions.CultureInvariant)`
(the plugin's `ChapterPatternOptions`) answers for each pattern and chapter
name in it: `matches` lists, per pattern, the indexes of the names it
matches. The patterns are Intro Skipper `12.0`'s defaults, three older
defaults and three patterns over `$`, `\Z` and `\w`; the names are every
chapter name of the plugin's `TestChapterAnalyzer` at `e29a760` and edge cases
of case, culture, whitespace and trailing newlines. It is the oracle for
`the_patterns_match_as_dotnet_does` in `../chapter_analyzer.rs`.

`hevc-broken-wavefronts.mkv` is a one-second HEVC clip whose slice segments
don't match their wavefront entry points, copied verbatim from the same suite
(`IntroSkipper.Tests/video/`, at `be185e5`): decoded with slice threads it is
black, with frame threads it is not. It is the fixture of
`KeyframeScan_DecodesBrokenHevcWavefrontsAgainWithFrameThreads`, in
`../../ffmpeg.rs`.

`subtitle_pattern_oracle.json` is what .NET 10.0.14's
`Regex.IsMatch(SubtitleText(cue), pattern, RegexOptions.IgnoreCase | RegexOptions.CultureInvariant)`
answers for each pattern and cue in it, `SubtitleText` being the plugin's
`SubtitleAnalyzer.SubtitleText` (markup removed, whitespace collapsed). The
patterns are Intro Skipper `12.0`'s default `SubtitleRecapPattern` and
`SubtitlePreviewPattern` and four patterns over `\b` and `\B`; the cues are
every cue of the plugin's `TestSubtitleAnalyzer` pattern cases at `e29a760`
and edge cases of word boundaries (letter numbers, spacing and enclosing marks,
the zero-width joiners, other numbers), case, culture and whitespace. It is
the oracle for `the_patterns_match_as_dotnet_does` in `../subtitle_analyzer.rs`.
