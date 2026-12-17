//! The audio stream Chromaprint fingerprints — port of `FFmpegService`'s
//! `GetAudioStreamSelectionAsync`, `FindAudioStreamSelectionAsync` and
//! `SelectAudioStream` (intro-skipper `12.0`: PR 879, PR 1090, PR 1109).
//!
//! With no preferred language under the most-channels policy, a print takes
//! ffmpeg's own pick, unprobed and unmapped. Otherwise ffprobe lists the
//! audio streams once per pass, the preferred language narrows them (all of
//! them when none matches), the policy picks one, and the print maps it.

use std::sync::OnceLock;

use super::IntroSkipperConfig;
use super::config_hash::normalize_audio_language;
use crate::ffmpeg::{AudioStream, FfmpegService, ProcessOptions};

/// The audio stream a fingerprint is taken from (`AudioStreamSelection`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioStreamSelection {
    /// The stream to map, or `None` to leave ffmpeg's own pick unmapped.
    pub stream: Option<u32>,
    /// Whether the stream is ffmpeg's own pick (`SelectsDefaultStream`),
    /// which every print cached before stream selection holds: such a print
    /// is cached without a stream (see `fingerprint_cached`).
    pub ffmpeg_pick: bool,
}

impl AudioStreamSelection {
    /// ffmpeg's own pick, unprobed and unmapped: the default settings', and a
    /// failed probe's, as upstream reads the default stream then.
    pub(crate) const FFMPEG_PICK: Self = Self {
        stream: None,
        ffmpeg_pick: true,
    };

    /// The stream a cached print of this selection names: none for ffmpeg's
    /// own pick (upstream's `policy=most-channels` variant), its index
    /// otherwise (`stream-index=N`).
    pub(crate) fn cached_stream(self) -> Option<u32> {
        if self.ffmpeg_pick { None } else { self.stream }
    }
}

/// `GetAudioStreamSelectionAsync`: the stream an item's prints take this
/// pass, probed once (`memo`, which keeps the first successful probe; a pass
/// prints an item's windows one after the other).
pub(crate) async fn resolve(
    memo: &OnceLock<AudioStreamSelection>,
    ffmpeg: &dyn FfmpegService,
    path: &str,
    config: &IntroSkipperConfig,
    options: ProcessOptions,
) -> AudioStreamSelection {
    let language = normalize_audio_language(&config.preferred_audio_language);
    let most_channels = config.prefer_audio_stream_with_most_channels;
    // ffmpeg's own pick (the most-channels policy) needs no probe or map.
    if language.is_empty() && most_channels {
        return AudioStreamSelection::FFMPEG_PICK;
    }
    if let Some(selection) = memo.get() {
        return *selection;
    }
    let Some(streams) = ffmpeg.probe_audio_streams(path, options).await else {
        tracing::debug!(
            path = %ferrofin_util::source_url::redact_url(path),
            language,
            "intro skipper: the preferred audio language could not be probed; \
             fingerprinting ffmpeg's default audio stream"
        );
        return AudioStreamSelection::FFMPEG_PICK;
    };
    *memo.get_or_init(|| choose(&streams, &language, most_channels))
}

/// `FindAudioStreamSelectionAsync` over the probed (non-empty) streams: the
/// ones in `language` (all of them when none is, or no language is set),
/// picked by the policy, and always mapped.
fn choose(streams: &[AudioStream], language: &str, most_channels: bool) -> AudioStreamSelection {
    let matching: Vec<AudioStream> = streams
        .iter()
        .filter(|stream| {
            !language.is_empty()
                && stream
                    .language
                    .as_deref()
                    .is_some_and(|tag| tag.to_lowercase() == language)
        })
        .cloned()
        .collect();
    let candidates = if matching.is_empty() {
        streams
    } else {
        &matching
    };
    let selected = select(candidates, most_channels).map(|stream| stream.index);
    AudioStreamSelection {
        stream: selected,
        ffmpeg_pick: selected.is_some() && selected == select(streams, true).map(|s| s.index),
    }
}

/// `SelectAudioStream`: under the most-channels policy, ffmpeg's own pick
/// (the default-disposition stream, then the most channels, then the lowest
/// index); otherwise the lowest index.
fn select(streams: &[AudioStream], most_channels: bool) -> Option<&AudioStream> {
    if most_channels {
        streams
            .iter()
            .min_by_key(|s| (!s.default, std::cmp::Reverse(s.channels), s.index))
    } else {
        streams.iter().min_by_key(|s| s.index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffmpeg::FakeFfmpeg;

    fn stream(index: u32, channels: i32, language: &str, default: bool) -> AudioStream {
        AudioStream {
            index,
            channels,
            language: (!language.is_empty()).then(|| language.to_owned()),
            default,
        }
    }

    /// An English stereo stream, ffmpeg's pick by its default disposition,
    /// then a German 5.1 one.
    fn english_stereo_german_surround() -> Vec<AudioStream> {
        vec![stream(1, 2, "eng", true), stream(2, 6, "ger", false)]
    }

    fn picked(stream: Option<u32>, ffmpeg_pick: bool) -> AudioStreamSelection {
        AudioStreamSelection {
            stream,
            ffmpeg_pick,
        }
    }

    /// `FindAudioStreamSelectionAsync`'s choices (`PreferredLanguage_*` of
    /// `TestAudioFingerprinting`, PR 879, PR 1109).
    #[rstest::rstest]
    // The language's stream, mapped, though ffmpeg ranks the default first.
    #[case::a_language_on_a_non_default_stream(
        english_stereo_german_surround(),
        "ger",
        true,
        picked(Some(2), false)
    )]
    // A language on ffmpeg's pick still maps it, and caches as its pick.
    #[case::a_language_on_ffmpegs_pick(
        english_stereo_german_surround(),
        "eng",
        true,
        picked(Some(1), true)
    )]
    // No stream in the language: the policy picks among all of them.
    #[case::an_unmatched_language(
        english_stereo_german_surround(),
        "jpn",
        true,
        picked(Some(1), true)
    )]
    // The lowest index without the most-channels policy.
    #[case::the_lowest_index(
        vec![stream(3, 6, "", false), stream(1, 2, "", false)], "", false, picked(Some(1), false)
    )]
    // Without a default disposition, ffmpeg's pick has the most channels.
    #[case::the_most_channels(
        vec![stream(1, 2, "eng", false), stream(2, 6, "ger", false)], "jpn", true, picked(Some(2), true)
    )]
    // Two streams in the language: ffmpeg's ranking among them, the default
    // stereo over a non-default 5.1 (PR 1109).
    #[case::the_default_among_the_languages_streams(
        vec![stream(1, 6, "jpn", false), stream(2, 2, "jpn", true)], "jpn", true, picked(Some(2), true)
    )]
    // A tag is compared in any case.
    #[case::a_tag_in_another_case(
        vec![stream(1, 2, "ENG", true), stream(2, 6, "GER", false)], "ger", true, picked(Some(2), false)
    )]
    fn the_stream_follows_find_audio_stream_selection(
        #[case] streams: Vec<AudioStream>,
        #[case] language: &str,
        #[case] most_channels: bool,
        #[case] expected: AudioStreamSelection,
    ) {
        assert_eq!(choose(&streams, language, most_channels), expected);
    }

    fn config(language: &str, most_channels: bool) -> IntroSkipperConfig {
        IntroSkipperConfig {
            preferred_audio_language: language.to_owned(),
            prefer_audio_stream_with_most_channels: most_channels,
            ..IntroSkipperConfig::default()
        }
    }

    fn probes(ffmpeg: &FakeFfmpeg) -> usize {
        ffmpeg
            .log
            .lock()
            .expect("log")
            .iter()
            .filter(|call| call.0 == "audio_streams")
            .count()
    }

    /// The default settings take ffmpeg's pick without a probe.
    #[tokio::test]
    async fn the_default_settings_probe_nothing() {
        let ffmpeg = FakeFfmpeg {
            audio_streams: Some(english_stereo_german_surround()),
            ..FakeFfmpeg::default()
        };
        let memo = OnceLock::new();
        let selection = resolve(
            &memo,
            &ffmpeg,
            "/a.mkv",
            &config("", true),
            ProcessOptions::default(),
        )
        .await;
        assert_eq!(selection, AudioStreamSelection::FFMPEG_PICK);
        assert_eq!(probes(&ffmpeg), 0);
    }

    /// A pass probes an item once (`EpisodeProbeMemo`); a language is read
    /// trimmed and in any case.
    #[tokio::test]
    async fn a_pass_probes_once() {
        let ffmpeg = FakeFfmpeg {
            audio_streams: Some(english_stereo_german_surround()),
            ..FakeFfmpeg::default()
        };
        let memo = OnceLock::new();
        for _ in 0..3 {
            let selection = resolve(
                &memo,
                &ffmpeg,
                "/a.mkv",
                &config(" GER ", true),
                ProcessOptions::default(),
            )
            .await;
            assert_eq!(selection, picked(Some(2), false));
        }
        assert_eq!(probes(&ffmpeg), 1);
    }

    /// A failed probe keeps nothing, so the next print probes again, and
    /// reads ffmpeg's default stream meanwhile (PR 1090).
    #[tokio::test]
    async fn a_failed_probe_probes_again() {
        let ffmpeg = FakeFfmpeg::default();
        let memo = OnceLock::new();
        for _ in 0..2 {
            let selection = resolve(
                &memo,
                &ffmpeg,
                "/a.mkv",
                &config("", false),
                ProcessOptions::default(),
            )
            .await;
            assert_eq!(selection, AudioStreamSelection::FFMPEG_PICK);
        }
        assert_eq!(probes(&ffmpeg), 2);
        assert!(memo.get().is_none());
    }

    #[test]
    fn a_print_of_ffmpegs_pick_caches_without_a_stream() {
        assert_eq!(picked(Some(1), true).cached_stream(), None);
        assert_eq!(AudioStreamSelection::FFMPEG_PICK.cached_stream(), None);
        assert_eq!(picked(Some(2), false).cached_stream(), Some(2));
    }

    /// B15 over the real ffmpeg and ffprobe: an English stereo track (a
    /// 440 Hz tone) before a German 5.1 one (pink noise) with the default
    /// disposition. With `PreferredAudioLanguage` `eng` the print is the
    /// English track's; without it, ffmpeg's own pick, the 5.1 one (PR 1109's
    /// case). Each is compared with a print of its track alone taken the same
    /// way, mapped or not, as `fpcalc` decodes a mapped stream through a WAV.
    /// `#[ignore]`d like the other ffmpeg integration tests.
    #[tokio::test]
    #[ignore = "runs the real ffmpeg; run with --ignored"]
    async fn real_ffmpeg_a_preferred_language_fingerprints_its_track() {
        use crate::ffmpeg::{Ffmpeg, output};
        use crate::fingerprint::{ChromaprintFingerprinter, Fingerprinter as _};

        async fn run(args: &[&str]) {
            let out = output("ffmpeg", args, ProcessOptions::default())
                .await
                .expect("ffmpeg");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let dir = tempfile::tempdir().expect("dir");
        let file = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let (both, english, german) = (file("both.mkv"), file("eng.mkv"), file("ger.mkv"));
        run(&[
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=20",
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=color=pink:duration=20:seed=7",
            "-map",
            "0:a",
            "-map",
            "1:a",
            "-c:a",
            "flac",
            "-ac:a:0",
            "2",
            "-ac:a:1",
            "6",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=ger",
            "-disposition:a:0",
            "0",
            "-disposition:a:1",
            "default",
            &both,
        ])
        .await;
        for (track, single) in [("0:a:0", &english), ("0:a:1", &german)] {
            run(&[
                "-v", "error", "-y", "-i", &both, "-map", track, "-c", "copy", single,
            ])
            .await;
        }

        let ffmpeg = Ffmpeg::new("ffmpeg", "ffprobe");
        let printer = ChromaprintFingerprinter::discover("ffmpeg").expect("a chromaprint backend");
        let print = |path: String, selection: AudioStreamSelection| {
            let printer = printer.clone();
            async move {
                printer
                    .fingerprint(
                        &path,
                        0.0,
                        15.0,
                        selection.stream,
                        ProcessOptions::default(),
                    )
                    .await
                    .expect("print")
            }
        };
        let selected = |language: &str| {
            let ffmpeg = &ffmpeg;
            let both = &both;
            let config = config(language, true);
            async move {
                resolve(
                    &OnceLock::new(),
                    ffmpeg,
                    both,
                    &config,
                    ProcessOptions::default(),
                )
                .await
            }
        };

        let preferred = selected("eng").await;
        // No video: the English track is stream 0.
        assert_eq!(preferred, picked(Some(0), false));
        let ffmpeg_pick = selected("").await;
        assert_eq!(ffmpeg_pick, AudioStreamSelection::FFMPEG_PICK);

        let english = print(english, picked(Some(0), false)).await;
        let german = print(german, AudioStreamSelection::FFMPEG_PICK).await;
        assert_ne!(english, german);
        assert_eq!(print(both.clone(), preferred).await, english);
        assert_eq!(print(both.clone(), ffmpeg_pick).await, german);
    }
}
