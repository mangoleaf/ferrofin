//! The support bundle and the settings reset — port of the plugin's
//! `TroubleshootingController` (`BuildSupportBundle`, `ResetConfiguration`)
//! and `Helper/ConfigurationReport`, intro-skipper `12.0` `e29a760` (PR 919
//! `be82dbd`, PR 1003 `6b2fd72`, PR 1105 `4a26cbb`).
//!
//! The bundle is pasted into public issues, so it names no media path and no
//! exclusion list: a list setting shows only its size, and a fingerprint
//! failure names the item by id.

use std::sync::atomic::Ordering;

use ferrofin_model::intro_skipper::{SupportBundle, SupportBundleEntry, SupportBundleSection};
use ferrofin_model::tasks::{TaskInfo, TaskState};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::SupportBundleHost;
use indexmap::IndexMap;
use serde_json::Value;

use super::{DetectSegmentsTask, EXTENSION_ID, IntroSkipperConfig, automatic, platform};

impl DetectSegmentsTask {
    /// `BuildSupportBundle`: the overview, the changed and all settings, the
    /// fingerprint failures since the last full pass and each ffmpeg check's
    /// output.
    pub(super) async fn support_bundle(&self, host: SupportBundleHost) -> SupportBundle {
        let config = self.load_config().await;
        // An automatic run or a season rescan queued only its seasons: count
        // the whole queue now, without ffprobe (it moves windows, not counts).
        // The whole build clears the flag, so a failed or dropped one leaves it.
        if self.runtime.counts_stale.load(Ordering::Relaxed)
            && let Err(err) = self.queue_unprobed(&config).await
        {
            tracing::warn!(%err, "intro skipper: could not count the queue for the support bundle");
        }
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
            SupportBundleEntry::new(
                "Scan running",
                describe_scan_state(self.running.is_busy(), detect_task),
            ),
            SupportBundleEntry::new(
                "Queue contents",
                format!(
                    "{} episodes, {} seasons",
                    self.runtime.queued.load(Ordering::Relaxed),
                    self.runtime.seasons.load(Ordering::Relaxed)
                ),
            ),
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
    /// are kept (the legacy `ExcludeSeries` list too, while it exists), as is
    /// the File Transformation flag, which is runtime state.
    pub(super) async fn reset_configuration(&self) -> Result<(), ServiceError> {
        let current = self.load_config().await;
        let reset = IntroSkipperConfig {
            exclude_series: current.exclude_series.clone(),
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
                .map_or_else(|| "null".to_owned(), |default| format(&name, default));
            let value = format(&name, &value);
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
fn format(name: &str, value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        // The legacy comma-separated series list (upstream drops it in PR
        // 967): its size, as the lists.
        Value::String(names) if name == "ExcludeSeries" => names
            .split(',')
            .filter(|name| !name.trim().is_empty())
            .count()
            .to_string(),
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

/// `DescribeScanState` (before upstream's one scheduler): whether a pass
/// holds the one-pass latch, with the detection task's progress.
fn describe_scan_state(busy: bool, task: Option<&TaskInfo>) -> String {
    let state = task.map(|task| task.state);
    if state == Some(TaskState::Cancelling) {
        return "cancelling".to_owned();
    }
    if !busy && state != Some(TaskState::Running) {
        return "no".to_owned();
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
        assert_eq!(value("ExcludeSeries"), Some("0"));
        // Declaration order: the first setting first.
        assert_eq!(settings[0].0, "AutoDetectIntros");
    }

    /// `FingerprintFailuresAndSettingsReport_LeaveOutMediaNamesAndPaths`
    /// (the settings half): no exclusion list, the legacy one included.
    #[test]
    fn the_settings_report_leaves_out_media_names_and_paths() {
        const MARKER: &str = "PrivateShowMarker";
        let config = IntroSkipperConfig {
            exclude_series: format!("{MARKER}, Other"),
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
                ("ExcludeSeries".to_owned(), "2".to_owned()),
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

    #[rstest]
    #[case(false, None, "no")]
    #[case(true, None, "yes")]
    #[case(false, Some(task(TaskState::Idle, None, None)), "no")]
    #[case(true, Some(task(TaskState::Idle, None, None)), "yes")]
    #[case(false, Some(task(TaskState::Running, Some(45.5), None)), "yes (46%)")]
    #[case(true, Some(task(TaskState::Running, None, None)), "yes")]
    #[case(
        true,
        Some(task(TaskState::Cancelling, Some(10.0), None)),
        "cancelling"
    )]
    fn the_scan_state_is_described_as_upstream(
        #[case] busy: bool,
        #[case] task: Option<TaskInfo>,
        #[case] expected: &str,
    ) {
        assert_eq!(describe_scan_state(busy, task.as_ref()), expected);
    }
}
