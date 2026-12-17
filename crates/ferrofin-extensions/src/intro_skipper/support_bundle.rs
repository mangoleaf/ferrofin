//! The support bundle and the settings reset — port of the plugin's
//! `TroubleshootingController` (`BuildSupportBundle`, `ResetConfiguration`)
//! and `Helper/ConfigurationReport`, intro-skipper `12.0` `e29a760` (PR 919
//! `be82dbd`, PR 1003 `6b2fd72`, PR 1105 `4a26cbb`).
//!
//! The bundle is pasted into public issues, so it names no media path and no
//! exclusion list: a list setting shows only its size, and a fingerprint
//! failure names the item by id.

use ferrofin_model::intro_skipper::{SupportBundle, SupportBundleEntry, SupportBundleSection};
use ferrofin_model::tasks::{TaskInfo, TaskState};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::SupportBundleHost;
use indexmap::IndexMap;
use serde_json::Value;

use super::scheduler::Status;
use super::{DetectSegmentsTask, EXTENSION_ID, IntroSkipperConfig, automatic, platform};

impl DetectSegmentsTask {
    /// `BuildSupportBundle`: the overview, the changed and all settings, the
    /// fingerprint failures since the last full pass and each ffmpeg check's
    /// output.
    pub(super) async fn support_bundle(&self, host: SupportBundleHost) -> SupportBundle {
        let config = self.load_config().await;
        let queue = self.runtime.scheduler.status();
        // `CheckFFmpegVersionAsync` (run at start upstream; here when asked).
        let check = self.ffmpeg.check().await;
        // Upstream's ffmpeg is its only fingerprinter; here `fpcalc` stands in
        // for a muxer-less ffmpeg, so only no fingerprinter at all is a
        // problem worth the warning.
        if check.status != "okay" && self.fingerprinter.is_none() {
            self.runtime.warn(automatic::INCOMPATIBLE_FFMPEG_BUILD);
        }
        let backend = self
            .fingerprinter
            .as_ref()
            .map_or("none", |fingerprinter| fingerprinter.backend());
        // `FileTransformationPluginEnabled`: whether the plugin is installed.
        let file_transformation = matches!(
            self.plugins
                .get_plugin(crate::file_transformation::EXTENSION_ID)
                .await,
            Ok(Some(_))
        );
        let detect_task = host.detect_task.as_ref();
        let overview = vec![
            SupportBundleEntry::new("Jellyfin version", host.jellyfin_version),
            SupportBundleEntry::new("Plugin version", host.plugin_version),
            SupportBundleEntry::new("Runs on", platform::operating_system()),
            SupportBundleEntry::new(
                "Runtime",
                format!(
                    "Rust, {}-{}, {} CPUs",
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    ferrofin_db::database::usable_cores()
                ),
            ),
            SupportBundleEntry::new("FFmpeg", check.status),
            SupportBundleEntry::new(
                "FFmpeg path",
                host.ffmpeg_path
                    .filter(|path| !path.is_empty())
                    .unwrap_or_else(|| "unknown".to_owned()),
            ),
            SupportBundleEntry::new("Chromaprint backend", backend),
            SupportBundleEntry::new(
                "Debug logging",
                if tracing::enabled!(tracing::Level::DEBUG) {
                    "on"
                } else {
                    "off"
                },
            ),
            SupportBundleEntry::new(
                "Last scan",
                detect_task.map_or_else(|| "unknown".to_owned(), describe_last_run),
            ),
            SupportBundleEntry::new("Scan running", describe_scan_state(queue, detect_task)),
            SupportBundleEntry::new("Queue", describe_queue(queue)),
            SupportBundleEntry::new("Warnings", self.runtime.warnings()),
            SupportBundleEntry::new(
                "File Transformation plugin",
                format!(
                    "{}{}",
                    if file_transformation {
                        "installed"
                    } else {
                        "not installed"
                    },
                    if config.use_file_transformation_plugin {
                        ", enabled in settings"
                    } else {
                        ", disabled in settings"
                    }
                ),
            ),
        ];
        let [changed, all] = settings_sections(&config);
        let mut sections = vec![
            SupportBundleSection::entries("Overview", overview),
            changed,
            all,
            SupportBundleSection::collapsed_text(
                "Fingerprint failures since the last full scan",
                describe_fingerprint_failures(&self.runtime),
            ),
        ];
        sections.extend(check.logs.into_iter().map(|(name, output)| {
            SupportBundleSection::collapsed_text(&format!("FFmpeg {name}"), Some(output))
        }));
        SupportBundle::new(sections)
    }

    /// `ResetConfiguration`: every setting back to its default, saved as a
    /// dashboard save is (its `PluginConfigurationChanged` follows). The
    /// series, movie and path exclusion lists are user data, not tuning, and
    /// are kept, as is the File Transformation flag, which is runtime state.
    pub(super) async fn reset_configuration(&self) -> Result<(), ServiceError> {
        let current = self.load_config().await;
        let reset = IntroSkipperConfig {
            series_exclusions: current.series_exclusions.clone(),
            movie_exclusions: current.movie_exclusions.clone(),
            path_exclusions: current.path_exclusions.clone(),
            file_transformation_plugin_enabled: current.file_transformation_plugin_enabled,
            ..IntroSkipperConfig::default()
        };
        let bytes = serde_json::to_vec(&reset)
            .map_err(|err| ServiceError::backend(format!("intro skipper settings: {err}")))?;
        self.plugins
            .set_plugin_configuration(EXTENSION_ID, bytes)
            .await
    }
}

/// `DescribeFingerprintFailures`: one failure per line, or `None`, which
/// renders as "None".
fn describe_fingerprint_failures(runtime: &automatic::Runtime) -> Option<String> {
    let (failures, dropped) = runtime.fingerprint_failures();
    if failures.is_empty() {
        return None;
    }
    let text = failures.join("\n");
    Some(if dropped > 0 {
        format!("{text}\nand {dropped} more")
    } else {
        text
    })
}

/// The "Changed settings" (each with its default) and the collapsed "All
/// settings" sections.
fn settings_sections(config: &IntroSkipperConfig) -> [SupportBundleSection; 2] {
    let settings = settings(config);
    let changed = settings
        .iter()
        .filter(|(_, value, default)| value != default)
        .map(|(name, value, default)| {
            SupportBundleEntry::new(name, format!("{value} (default {default})"))
        })
        .collect();
    let all = settings
        .iter()
        .map(|(name, value, _)| format!("{name}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    [
        SupportBundleSection::entries("Changed settings", changed),
        SupportBundleSection::collapsed_text("All settings", Some(all)),
    ]
}

/// `ConfigurationReport.Enumerate`: every setting in declaration order, as
/// `(name, value, default)`, formatted for display. The File Transformation
/// flag is runtime state, not a setting.
fn settings(config: &IntroSkipperConfig) -> Vec<(String, String, String)> {
    let defaults = members(&IntroSkipperConfig::default());
    members(config)
        .into_iter()
        .filter(|(name, _)| name != "FileTransformationPluginEnabled")
        .map(|(name, value)| {
            let default = defaults
                .get(&name)
                .map_or_else(|| "null".to_owned(), format);
            let value = format(&value);
            (name, value, default)
        })
        .collect()
}

/// The configuration's members in declaration order (as serialized).
fn members(config: &IntroSkipperConfig) -> IndexMap<String, Value> {
    serde_json::to_string(config)
        .and_then(|json| serde_json::from_str(&json))
        .unwrap_or_default()
}

/// `ConfigurationReport.Format`. Lists hold media names and paths, and the
/// bundle is pasted into public issues, so only their size is shown.
fn format(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::String(text) if text.is_empty() => "(empty)".to_owned(),
        Value::String(text) => text.clone(),
        Value::Array(list) => list.len().to_string(),
        // .NET's invariant `double` format, the shortest round trip ("5", "0.33").
        Value::Number(number) => match number.as_f64() {
            Some(float) if number.is_f64() => float.to_string(),
            _ => number.to_string(),
        },
        Value::Object(_) => value.to_string(),
    }
}

/// `DescribeLastRun`: "2026-08-22 03:00 UTC, Completed in 14 min", with the
/// error message of a failed run after it.
fn describe_last_run(task: &TaskInfo) -> String {
    let Some(result) = &task.last_execution_result else {
        return "never".to_owned();
    };
    let mut summary = format!(
        "{} UTC, {:?}",
        result.start_time_utc.format("%Y-%m-%d %H:%M"),
        result.status
    );
    if result.end_time_utc >= result.start_time_utc {
        summary.push_str(" in ");
        summary.push_str(&format_duration(
            (result.end_time_utc - result.start_time_utc).num_seconds(),
        ));
    }
    match result.error_message.as_deref().map(str::trim) {
        // Entries are single-line; an error message can span several.
        Some(error) if !error.is_empty() => {
            let error = error
                .replace("\r\n", " ")
                .replace(['\r', '\n', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'], " ");
            format!("{summary}: {}", error.trim())
        }
        _ => summary,
    }
}

/// `DescribeScanState`: "no", "pending" (a manual scan or library pass
/// waits), or "yes" while a pass runs, with the detection task's progress
/// while it is the one running.
fn describe_scan_state(queue: Status, task: Option<&TaskInfo>) -> String {
    if !queue.pass_running {
        return if queue.is_running() { "pending" } else { "no" }.to_owned();
    }
    match task {
        Some(TaskInfo {
            state: TaskState::Running,
            current_progress_percentage: Some(progress),
            ..
        }) => format!("yes ({}%)", progress.round()),
        _ => "yes".to_owned(),
    }
}

/// `DescribeQueue`: "2 changed items, 1 manual scan, library pass pending",
/// or "empty".
fn describe_queue(queue: Status) -> String {
    let plural =
        |count: usize, what: &str| format!("{count} {what}{}", if count == 1 { "" } else { "s" });
    let mut parts = Vec::new();
    if queue.changed_items > 0 {
        parts.push(plural(queue.changed_items, "changed item"));
    }
    if queue.manual_scans > 0 {
        parts.push(plural(queue.manual_scans, "manual scan"));
    }
    if queue.library_pending {
        parts.push("library pass pending".to_owned());
    }
    if parts.is_empty() {
        "empty".to_owned()
    } else {
        parts.join(", ")
    }
}

/// `FormatDuration`, from whole seconds.
fn format_duration(seconds: i64) -> String {
    if seconds >= 3600 {
        format!("{} h {} min", seconds / 3600, seconds % 3600 / 60)
    } else if seconds >= 60 {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone as _, Utc};
    use ferrofin_model::tasks::{TaskCompletionStatus, TaskResult};
    use rstest::rstest;

    /// `ConfigurationReport_DefaultConfigurationHasNoChangedSettings`.
    #[test]
    fn the_default_configuration_has_no_changed_settings() {
        let settings = settings(&IntroSkipperConfig::default());
        assert_ne!(settings, []);
        for (name, value, default) in &settings {
            assert_eq!(value, default, "{name}");
        }
    }

    /// `ConfigurationReport_ReportsChangedValuesWithDefaults`, with
    /// Ferrofin's flag for the analyzer (`UseLegacyBlackFrameAnalyzer` arrives
    /// with the settings page).
    #[test]
    fn changed_values_are_reported_with_their_defaults() {
        let config = IntroSkipperConfig {
            use_alternative_black_frame_analyzer: true,
            maximum_time_skip: 4.25,
            series_exclusions: vec!["Some Show".to_owned()],
            ..IntroSkipperConfig::default()
        };
        let changed: Vec<_> = settings(&config)
            .into_iter()
            .filter(|(_, value, default)| value != default)
            .collect();
        assert_eq!(
            changed,
            [
                (
                    "SeriesExclusions".to_owned(),
                    "1".to_owned(),
                    "0".to_owned()
                ),
                (
                    "UseAlternativeBlackFrameAnalyzer".to_owned(),
                    "true".to_owned(),
                    "false".to_owned()
                ),
                (
                    "MaximumTimeSkip".to_owned(),
                    "4.25".to_owned(),
                    "3.5".to_owned()
                ),
            ]
        );
    }

    /// `ConfigurationReport_SkipsRuntimeStateAndFormatsEnumsByName`, and
    /// numbers as .NET formats them.
    #[test]
    fn runtime_state_is_skipped_and_values_format_as_upstream() {
        let settings = settings(&IntroSkipperConfig::default());
        let value = |wanted: &str| {
            settings
                .iter()
                .find(|(name, _, _)| name == wanted)
                .map(|(_, value, _)| value.as_str())
        };
        assert_eq!(value("FileTransformationPluginEnabled"), None);
        assert_eq!(value("ProcessPriority"), Some("BelowNormal"));
        assert_eq!(value("AdjustWindowInward"), Some("5"));
        assert_eq!(value("SilenceDetectionMinimumDuration"), Some("0.33"));
        assert_eq!(value("SilenceDetectionMaximumNoise"), Some("-50"));
        // PR 967 dropped the legacy series string.
        assert_eq!(value("ExcludeSeries"), None);
        // Declaration order: the first setting first.
        assert_eq!(settings[0].0, "AutoDetectIntros");
    }

    /// `FingerprintFailuresAndSettingsReport_LeaveOutMediaNamesAndPaths`
    /// (the settings half): no exclusion list.
    #[test]
    fn the_settings_report_leaves_out_media_names_and_paths() {
        const MARKER: &str = "PrivateShowMarker";
        let config = IntroSkipperConfig {
            series_exclusions: vec![MARKER.to_owned()],
            movie_exclusions: vec![MARKER.to_owned()],
            path_exclusions: vec![format!("/media/{MARKER}")],
            ..IntroSkipperConfig::default()
        };
        for (name, value, _) in settings(&config) {
            assert!(!value.contains(MARKER), "{name}: {value}");
        }
        let counts: Vec<_> = settings(&config)
            .into_iter()
            .filter(|(name, _, _)| name.contains("Exclu"))
            .map(|(name, value, _)| (name, value))
            .collect();
        assert_eq!(
            counts,
            [
                ("SeriesExclusions".to_owned(), "1".to_owned()),
                ("MovieExclusions".to_owned(), "1".to_owned()),
                ("PathExclusions".to_owned(), "1".to_owned()),
            ]
        );
    }

    /// `WarningManager_KeepsFingerprintFailuresUntilFullScanReset`.
    #[test]
    fn fingerprint_failures_are_kept_until_a_full_pass_resets_them() {
        let runtime = automatic::Runtime::default();
        assert_eq!(describe_fingerprint_failures(&runtime), None);
        runtime.record_fingerprint_failure("0a1b: chromaprint output was malformed".to_owned());
        runtime.record_fingerprint_failure("2c3d: chromaprint fingerprinting timed out".to_owned());
        assert_eq!(
            runtime.fingerprint_failures(),
            (
                vec![
                    "0a1b: chromaprint output was malformed".to_owned(),
                    "2c3d: chromaprint fingerprinting timed out".to_owned()
                ],
                0
            )
        );
        assert!(runtime.warnings().contains("InvalidChromaprintFingerprint"));
        runtime.warn(automatic::INCOMPATIBLE_FFMPEG_BUILD);

        runtime.reset_fingerprint_failures();
        assert_eq!(runtime.fingerprint_failures(), (Vec::new(), 0));
        // Only the fingerprint warning goes.
        assert_eq!(runtime.warnings(), "IncompatibleFFmpegBuild");
    }

    /// `WarningManager_CountsFingerprintFailuresPastTheCap`.
    #[test]
    fn fingerprint_failures_past_the_cap_are_counted() {
        let runtime = automatic::Runtime::default();
        for i in 0..automatic::MAX_FINGERPRINT_FAILURES + 3 {
            runtime.record_fingerprint_failure(format!("file {i}"));
        }
        let (failures, dropped) = runtime.fingerprint_failures();
        assert_eq!(failures.len(), automatic::MAX_FINGERPRINT_FAILURES);
        assert_eq!(dropped, 3);
        let text = describe_fingerprint_failures(&runtime).expect("failures");
        assert!(text.starts_with("file 0\nfile 1\n"), "{text}");
        assert!(text.ends_with("\nfile 49\nand 3 more"), "{text}");
    }

    fn task(state: TaskState, progress: Option<f64>, result: Option<TaskResult>) -> TaskInfo {
        TaskInfo {
            state,
            current_progress_percentage: progress,
            last_execution_result: result,
            ..TaskInfo::default()
        }
    }

    fn run(start: (u32, u32, u32), end: (u32, u32, u32), error: Option<&str>) -> TaskResult {
        let at = |(h, m, s)| Utc.with_ymd_and_hms(2026, 8, 22, h, m, s).unwrap();
        TaskResult {
            start_time_utc: at(start),
            end_time_utc: at(end),
            status: if error.is_some() {
                TaskCompletionStatus::Failed
            } else {
                TaskCompletionStatus::Completed
            },
            error_message: error.map(str::to_owned),
            ..TaskResult::default()
        }
    }

    #[rstest]
    #[case(None, "never")]
    #[case(Some(run((3, 0, 0), (3, 14, 30), None)), "2026-08-22 03:00 UTC, Completed in 14 min")]
    #[case(Some(run((3, 0, 0), (4, 5, 0), None)), "2026-08-22 03:00 UTC, Completed in 1 h 5 min")]
    #[case(Some(run((3, 0, 0), (3, 0, 9), None)), "2026-08-22 03:00 UTC, Completed in 9 s")]
    #[case(Some(run((3, 0, 0), (2, 0, 0), None)), "2026-08-22 03:00 UTC, Completed")]
    #[case(
        Some(run((3, 0, 0), (3, 0, 1), Some(" disk full\r\nretry\n"))),
        "2026-08-22 03:00 UTC, Failed in 1 s: disk full retry"
    )]
    #[case(Some(run((3, 0, 0), (3, 0, 1), Some("  "))), "2026-08-22 03:00 UTC, Failed in 1 s")]
    fn the_last_run_is_described_as_upstream(
        #[case] result: Option<TaskResult>,
        #[case] expected: &str,
    ) {
        assert_eq!(
            describe_last_run(&task(TaskState::Idle, None, result)),
            expected
        );
    }

    fn queue(pass_running: bool, manual_scans: usize, library_pending: bool) -> Status {
        Status {
            pass_running,
            changed_items: 0,
            manual_scans,
            library_pending,
        }
    }

    /// `DescribeScanState` over the queue's status (PR 983).
    #[rstest]
    #[case(queue(false, 0, false), None, "no")]
    #[case(queue(false, 1, false), None, "pending")]
    #[case(
        queue(false, 0, true),
        Some(task(TaskState::Idle, None, None)),
        "pending"
    )]
    #[case(queue(true, 0, false), None, "yes")]
    #[case(queue(true, 0, false), Some(task(TaskState::Idle, None, None)), "yes")]
    #[case(
        queue(true, 0, false),
        Some(task(TaskState::Running, Some(45.5), None)),
        "yes (46%)"
    )]
    #[case(
        queue(true, 0, false),
        Some(task(TaskState::Running, None, None)),
        "yes"
    )]
    fn the_scan_state_is_described_as_upstream(
        #[case] queue: Status,
        #[case] task: Option<TaskInfo>,
        #[case] expected: &str,
    ) {
        assert_eq!(describe_scan_state(queue, task.as_ref()), expected);
    }

    /// `DescribeQueue`.
    #[rstest]
    #[case(Status::default(), "empty")]
    #[case(Status { changed_items: 1, ..Status::default() }, "1 changed item")]
    #[case(
        Status { changed_items: 2, manual_scans: 1, library_pending: true, pass_running: true },
        "2 changed items, 1 manual scan, library pass pending"
    )]
    #[case(Status { manual_scans: 3, ..Status::default() }, "3 manual scans")]
    fn the_queue_is_described_as_upstream(#[case] queue: Status, #[case] expected: &str) {
        assert_eq!(describe_queue(queue), expected);
    }
}
