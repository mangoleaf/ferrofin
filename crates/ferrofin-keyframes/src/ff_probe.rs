//! `FfProbe` based keyframe extractor.
//!
//! Port of `Jellyfin.MediaEncoding.Keyframes.FfProbe.FfProbeKeyframeExtractor`.

use ferrofin_util::invariant_float::parse_decimal_point;
use ferrofin_util::ticks::{TICKS_PER_MS, TICKS_PER_SECOND};
use std::io::{BufRead, Read};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::KeyframesError;
use crate::keyframe_data::KeyframeData;

/// Extracts the keyframes using the ffprobe executable at the specified path.
///
/// # Arguments
///
/// * `ff_probe_path` - The path to the ffprobe executable.
/// * `file_path` - The file path.
/// * `stop` - Once set, ffprobe is killed at its next output read and the
///   call fails: its caller has given up on the result.
///
/// # Errors
///
/// Returns [`KeyframesError`] if the ffprobe process cannot be spawned or its
/// standard output cannot be read, or if `stop` ended it.
pub fn get_keyframe_data(
    ff_probe_path: &str,
    file_path: &str,
    stop: &AtomicBool,
) -> Result<KeyframeData, KeyframesError> {
    let mut process = Command::new(ff_probe_path)
        .args([
            "-fflags",
            "+genpts",
            "-v",
            "error",
            "-skip_frame",
            "nokey",
            "-show_entries",
            "format=duration",
            "-show_entries",
            "stream=duration",
            "-show_entries",
            "packet=pts_time,flags",
            "-select_streams",
            "v",
            "-of",
            "csv",
            file_path,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Upstream lowers the probe to `BelowNormal` and ignores a failure: it
    // has no logger here, and the probe runs either way.
    let _ = ferrofin_util::process_priority::set_process_priority(
        &process,
        ferrofin_util::process_priority::ProcessPriority::BelowNormal,
    );

    let stdout = process
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("failed to capture ffprobe stdout"))?;

    let result = parse_stream(UntilStopped {
        inner: stdout,
        stop,
    });

    let stopped = stop.load(Ordering::Relaxed);
    if stopped {
        let _ = process.kill();
    }
    // Reap the child regardless of parse outcome.
    let _ = process.wait();

    if stopped {
        return Err(std::io::Error::other("ffprobe was stopped").into());
    }
    Ok(result)
}

/// A reader that ends (reads nothing more) once `stop` is set.
struct UntilStopped<'a, R> {
    inner: R,
    stop: &'a AtomicBool,
}

impl<R: Read> Read for UntilStopped<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Ok(0);
        }
        self.inner.read(buf)
    }
}

/// Parses the CSV stream produced by ffprobe into [`KeyframeData`].
///
/// This is the core, process-free logic and the sole parity test target.
#[must_use]
pub fn parse_stream<R: Read>(reader: R) -> KeyframeData {
    let mut keyframes: Vec<i64> = Vec::new();
    let mut stream_duration: f64 = 0.0;
    let mut format_duration: f64 = 0.0;

    let buf = std::io::BufReader::new(reader);
    for line in buf.lines() {
        // Skip lines that cannot be read (mirrors treating them as unusable).
        let Ok(line) = line else { continue };
        if line.is_empty() {
            continue;
        }

        let Some(first_comma) = line.find(',') else {
            continue;
        };
        let line_type = &line[..first_comma];
        let rest = &line[first_comma + 1..];

        if line_type.eq_ignore_ascii_case("packet") {
            // Split time and flags from the packet line. Example line: packet,7169.079000,K_
            let Some(second_comma) = rest.find(',') else {
                continue;
            };
            let pts_time = &rest[..second_comma];
            let flags = &rest[second_comma + 1..];
            if flags.starts_with("K_")
                && let Some(keyframe) = parse_decimal_point::<f64>(pts_time)
            {
                // Have to manually convert to ticks to avoid rounding errors as
                // TimeSpan is only precise down to 1 ms when converting double.
                // The `i64 as f64` mirrors C# promoting `TimeSpan.TicksPerSecond`
                // (a long) to double for the multiplication.
                #[allow(clippy::cast_precision_loss)]
                let ticks = keyframe * TICKS_PER_SECOND as f64;
                keyframes.push(convert_to_i64(ticks));
            }
        } else if line_type.eq_ignore_ascii_case("stream") {
            if let Some(stream_duration_result) = parse_decimal_point::<f64>(rest) {
                stream_duration = stream_duration_result;
            }
        } else if line_type.eq_ignore_ascii_case("format")
            && let Some(format_duration_result) = parse_decimal_point::<f64>(rest)
        {
            format_duration = format_duration_result;
        }
    }

    // Prefer the stream duration as it should be more accurate.
    let duration = if stream_duration > 0.0 {
        stream_duration
    } else {
        format_duration
    };

    KeyframeData::new(time_span_from_seconds_ticks(duration), keyframes)
}

/// Mirrors C# `Convert.ToInt64(double)`: round-half-to-even (banker's rounding).
fn convert_to_i64(value: f64) -> i64 {
    // `f64::round_ties_even` rounds halves to the nearest even integer, matching
    // .NET's `Convert.ToInt64` rounding behaviour. The truncating cast is the
    // intended semantics (parity with `Convert.ToInt64(double)`).
    #[allow(clippy::cast_possible_truncation)]
    let ticks = value.round_ties_even() as i64;
    ticks
}

/// Mirrors C# `TimeSpan.FromSeconds(value).Ticks`.
///
/// `TimeSpan.FromSeconds` rounds the value to the nearest millisecond, then the
/// resulting whole-millisecond span is expressed in 100ns ticks.
fn time_span_from_seconds_ticks(value: f64) -> i64 {
    let millis = value * 1000.0;
    let rounded_millis = convert_to_i64(millis);
    rounded_millis * TICKS_PER_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- parse_stream branch coverage -------------------------------------

    #[test]
    fn parse_stream_skips_empty_and_malformed_lines() {
        // Line 1: empty (skipped, line 83).
        // Line 2: no comma at all (skipped, line 87).
        // Line 3: a packet line missing the flags field, i.e. no second comma
        //         (skipped, line 95).
        // Line 4: a valid keyframe so we can assert the good path still runs.
        let input = "\n\
             nocommahere\n\
             packet,1.0\n\
             packet,1.000000,K_\n";
        let data = parse_stream(input.as_bytes());
        // Only the last line yields a keyframe: 1.0s * 10_000_000 = 10_000_000 ticks.
        assert_eq!(data.keyframe_ticks, vec![10_000_000]);
        // No stream/format duration lines → duration 0 → total_duration 0.
        assert_eq!(data.total_duration, 0);
    }

    #[test]
    fn parse_stream_ignores_non_keyframe_and_unparseable_numbers() {
        // Non-K_ flag packet is ignored; unparseable pts_time is ignored, and
        // a negative one is unparseable (`NumberStyles.AllowDecimalPoint`);
        // stream/format durations parse and stream wins.
        let input = "packet,1.0,__\n\
             packet,notanumber,K_\n\
             packet,-0.083000,K_\n\
             stream,12.5\n\
             format,99.0\n";
        let data = parse_stream(input.as_bytes());
        assert!(data.keyframe_ticks.is_empty(), "{:?}", data.keyframe_ticks);
        // stream_duration 12.5s > 0 → used over format. 12.5s → 12500 ms → 125_000_000 ticks.
        assert_eq!(data.total_duration, 125_000_000);
    }

    #[test]
    fn parse_stream_falls_back_to_format_duration() {
        // No stream line (or non-positive) → format duration is used.
        let input = "format,2.0\n";
        let data = parse_stream(input.as_bytes());
        // 2.0s → 2000 ms → 20_000_000 ticks.
        assert_eq!(data.total_duration, 20_000_000);
    }

    /// `NumberStyles.AllowDecimalPoint` takes no exponent, in either duration.
    #[test]
    fn parse_stream_refuses_a_duration_with_an_exponent() {
        let data = parse_stream(&b"stream,1e1\nformat,2.0\n"[..]);
        assert_eq!(data.total_duration, 20_000_000);
        let data = parse_stream(&b"format,1e1\n"[..]);
        assert_eq!(data.total_duration, 0);
    }

    #[test]
    fn parse_stream_case_insensitive_line_types() {
        // OrdinalIgnoreCase match on the line type (mirrors upstream).
        let input = "PACKET,1.0,K_\nSTREAM,1.0\n";
        let data = parse_stream(input.as_bytes());
        assert_eq!(data.keyframe_ticks, vec![10_000_000]);
        assert_eq!(data.total_duration, 10_000_000);
    }

    // --- helper unit tests ------------------------------------------------

    #[test]
    fn convert_to_i64_uses_bankers_rounding() {
        // Round-half-to-even: 0.5 → 0, 1.5 → 2, 2.5 → 2, 3.5 → 4.
        assert_eq!(convert_to_i64(0.5), 0);
        assert_eq!(convert_to_i64(1.5), 2);
        assert_eq!(convert_to_i64(2.5), 2);
        assert_eq!(convert_to_i64(3.5), 4);
        assert_eq!(convert_to_i64(-1.5), -2);
    }

    #[test]
    fn time_span_from_seconds_rounds_to_millisecond() {
        // 1.2345s → 1234.5 ms → banker's round to 1234 ms → 12_340_000 ticks.
        assert_eq!(time_span_from_seconds_ticks(1.2345), 12_340_000);
        // 0 → 0.
        assert_eq!(time_span_from_seconds_ticks(0.0), 0);
    }

    // --- get_keyframe_data process path -----------------------------------

    #[cfg(unix)]
    #[test]
    fn get_keyframe_data_spawns_and_parses() {
        // Do not write an executable while other test threads can fork: a
        // child can inherit its writable fd and cause ETXTBSY on our exec,
        // even after our writer closes. The checked-in executable is never
        // opened for writing and still exercises the real spawn/read/wait path.
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/fake_ffprobe.sh");

        let data = get_keyframe_data(script, "/does/not/matter.mkv", &AtomicBool::new(false))
            .expect("fake ffprobe should succeed");
        assert_eq!(data.keyframe_ticks, vec![10_000_000]);
        assert_eq!(data.total_duration, 10_000_000);
    }

    /// The probe runs at `BelowNormal` (nice 10), as upstream's extractor
    /// sets it, unless this host refuses that (raising a priority past
    /// `RLIMIT_NICE`), when it keeps the one it started with. The fake
    /// reports its niceness as the duration.
    #[cfg(target_os = "linux")]
    #[test]
    fn get_keyframe_data_runs_the_probe_below_normal_priority() {
        use ferrofin_util::process_priority::{ProcessPriority, set_process_priority};
        let own: i64 = String::from_utf8_lossy(
            &std::process::Command::new("nice")
                .output()
                .expect("run nice")
                .stdout,
        )
        .trim()
        .parse()
        .expect("a number");
        let mut probe = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        let expected = match set_process_priority(&probe, ProcessPriority::BelowNormal) {
            Ok(()) => i64::from(ProcessPriority::BelowNormal.nice()),
            Err(_) => own,
        };
        probe.kill().ok();
        probe.wait().ok();
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/fake_ffprobe_nice.sh"
        );

        let data = get_keyframe_data(script, "/does/not/matter.mkv", &AtomicBool::new(false))
            .expect("fake ffprobe");
        assert_eq!(data.total_duration, expected * TICKS_PER_SECOND);
    }

    #[test]
    fn get_keyframe_data_errors_when_binary_missing() {
        let err = get_keyframe_data(
            "/nonexistent/path/to/ffprobe-should-not-exist",
            "/tmp/whatever.mkv",
            &AtomicBool::new(false),
        )
        .expect_err("spawning a missing binary must fail");
        // The spawn IO error is surfaced as a KeyframesError.
        assert!(matches!(err, KeyframesError::Process(_)));
    }

    /// A stop set while the probe still writes ends it and fails the call.
    /// The checked-in fake writes packets until it is killed.
    #[cfg(unix)]
    #[test]
    fn get_keyframe_data_ends_the_probe_once_stopped() {
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/fake_ffprobe_endless.sh"
        );
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (done, finished) = std::sync::mpsc::channel();
        let probe_stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            let _ =
                done.send(get_keyframe_data(script, "/does/not/matter.mkv", &probe_stop).is_ok());
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        stop.store(true, Ordering::Relaxed);
        let succeeded = finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the probe ends once stopped");
        assert!(!succeeded, "a stopped probe is no result");
    }
}
