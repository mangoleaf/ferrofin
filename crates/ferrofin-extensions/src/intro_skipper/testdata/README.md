# Intro Skipper test data

`blackframe-alt-3`, `blackframe-alt-4` and `blackframe-alt-5` are ffmpeg
`blackframe` keyframe scans of real episodes' credits, copied verbatim from the
Intro Skipper plugin's test suite (`IntroSkipper.Tests/fingerprints/`,
github.com/intro-skipper/intro-skipper at `d920687`, GPL-3.0-only like
Ferrofin), where each line is logged by the scan's `blackframe@TOKEN`
instance. They are the oracle for `TestBlackFrames.TestFingerprint_Alt*`,
transliterated in `../keyframe_scan.rs`.
