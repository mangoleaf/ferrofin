# Intro Skipper test data

`blackframe-alt-3`, `blackframe-alt-4` and `blackframe-alt-5` are ffmpeg
`blackframe` keyframe scans of real episodes' credits, copied verbatim from the
Intro Skipper plugin's test suite (`IntroSkipper.Tests/fingerprints/`,
github.com/intro-skipper/intro-skipper at `d920687`, GPL-3.0-only like
Ferrofin), where each line is logged by the scan's `blackframe@TOKEN`
instance. They are the oracle for `TestBlackFrames.TestFingerprint_Alt*`,
transliterated in `../credit_scenes.rs`.

`hevc-broken-wavefronts.mkv` is a one-second HEVC clip whose slice segments
don't match their wavefront entry points, copied verbatim from the same suite
(`IntroSkipper.Tests/video/`, at `be185e5`): decoded with slice threads it is
black, with frame threads it is not. It is the fixture of
`KeyframeScan_DecodesBrokenHevcWavefrontsAgainWithFrameThreads`, in
`../../ffmpeg.rs`.
