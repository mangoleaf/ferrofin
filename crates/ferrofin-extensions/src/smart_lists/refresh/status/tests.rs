// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

use std::time::Duration;

use chrono::{FixedOffset, TimeZone, Utc};
use serde_json::json;

use super::*;

fn started(status: &RefreshStatusService, id: &str, total: i32) {
    status.start_operation(
        id,
        &format!("List {id}"),
        SmartListType::Playlist,
        RefreshTriggerType::Auto,
        total,
    );
}

/// An operation runs, reports progress, and becomes the list's history.
#[test]
fn an_operation_becomes_the_lists_history_entry() {
    let status = RefreshStatusService::new();
    started(&status, "a", 0);
    assert!(status.has_ongoing_operation("a"));
    status.update_progress("a", 5, 10);
    let ongoing = status.ongoing_operations();
    assert_eq!(ongoing.len(), 1);
    assert_eq!(
        (ongoing[0].processed_items, ongoing[0].total_items),
        (5, 10)
    );
    // A total of zero keeps the one known.
    status.update_progress("a", 6, 0);
    assert_eq!(status.ongoing_operations()[0].total_items, 10);
    status.fail_operation("a", "a warning");
    status.complete_operation("a", true, Duration::from_millis(1500), None);
    assert!(!status.has_ongoing_operation("a"));
    let entry = status.list_history("a").expect("history");
    assert!(entry.success);
    assert_eq!(entry.duration, Duration::from_millis(1500));
    assert_eq!(entry.trigger_type, RefreshTriggerType::Auto);
    // The error recorded on the way is kept when the completion names none.
    assert_eq!(entry.error_message.as_deref(), Some("a warning"));
    assert!(entry.end_time.is_some());
}

/// Each list keeps only its last refresh.
#[test]
fn a_second_refresh_replaces_the_first() {
    let status = RefreshStatusService::new();
    started(&status, "a", 1);
    status.complete_operation("a", false, Duration::from_secs(1), Some("boom".into()));
    started(&status, "a", 1);
    status.complete_operation("a", true, Duration::from_secs(3), None);
    let history = status.refresh_history();
    assert_eq!(history.len(), 1);
    assert!(history[0].success);
    assert_eq!(history[0].error_message, None);
}

/// Completing an operation that is not tracked changes nothing.
#[test]
fn completing_an_untracked_operation_is_ignored() {
    let status = RefreshStatusService::new();
    status.complete_operation("ghost", true, Duration::ZERO, None);
    assert_eq!(status.refresh_history(), Vec::new());
}

/// The statistics count the history and take the queue's count.
#[test]
fn the_statistics_summarize_the_history() {
    let status = RefreshStatusService::new();
    let empty = status.statistics(0);
    assert_eq!(empty.total_lists, 0);
    assert_eq!(empty.average_refresh_duration, None);
    assert_eq!(empty.last_refresh_time, None);
    started(&status, "a", 1);
    status.complete_operation("a", true, Duration::from_secs(1), None);
    started(&status, "b", 1);
    status.complete_operation("b", false, Duration::from_secs(3), Some("x".into()));
    started(&status, "c", 1);
    let counts = status.statistics(4);
    assert_eq!(counts.total_lists, 2);
    assert_eq!(counts.ongoing_operations_count, 1);
    assert_eq!(counts.queued_operations_count, 4);
    assert_eq!(counts.successful_refreshes, 1);
    assert_eq!(counts.failed_refreshes, 1);
    assert_eq!(
        counts.average_refresh_duration,
        Some(Duration::from_secs(2))
    );
    assert_eq!(
        counts.last_refresh_time,
        status.list_history("b").and_then(|h| h.end_time)
    );
}

/// A refused refresh is a failed manual entry with its reason.
#[test]
fn a_refused_refresh_is_a_failed_manual_entry() {
    let status = RefreshStatusService::new();
    status.record_refused(
        "x",
        "List (x)",
        SmartListType::Collection,
        "Smart list not found",
    );
    let entry = status.list_history("x").expect("entry");
    assert!(!entry.success);
    assert_eq!(entry.trigger_type, RefreshTriggerType::Manual);
    assert_eq!(entry.list_type, SmartListType::Collection);
    assert_eq!(entry.error_message.as_deref(), Some("Smart list not found"));
    assert!(!status.has_ongoing_operation("x"));
}

/// `ToString("o")`: seven fraction digits, `Z` for UTC and the offset for
/// local time.
#[test]
fn round_trip_times_have_seven_fraction_digits() {
    let utc = Utc
        .with_ymd_and_hms(2026, 3, 4, 5, 6, 7)
        .single()
        .expect("time")
        + chrono::TimeDelta::nanoseconds(123_456_789);
    assert_eq!(round_trip_utc(utc), "2026-03-04T05:06:07.1234567Z");
    let offset = FixedOffset::east_opt(2 * 3600).expect("offset");
    let local = utc.with_timezone(&offset);
    let formatted = format!(
        "{}.{:07}{}",
        local.format("%Y-%m-%dT%H:%M:%S"),
        local.timestamp_subsec_nanos() / 100,
        local.format("%:z")
    );
    assert_eq!(formatted, "2026-03-04T07:06:07.1234567+02:00");
    assert!(round_trip_local(chrono::Local::now()).len() >= 33);
}

/// The route bodies name their members in camel case and leave nulls out.
#[test]
fn the_bodies_leave_out_null_members() {
    let status = RefreshStatusService::new();
    started(&status, "a", 0);
    let ongoing = operation_json(&status.ongoing_operations()[0]);
    assert_eq!(ongoing["listId"], "a");
    assert_eq!(ongoing["listType"], "Playlist");
    assert_eq!(ongoing["triggerType"], "Auto");
    assert_eq!(ongoing["processedItems"], 0);
    assert!(ongoing.get("estimatedTimeRemaining").is_none());
    assert!(ongoing.get("errorMessage").is_none());
    assert!(ongoing["elapsedTime"].is_f64());
    status.complete_operation("a", true, Duration::from_millis(250), None);
    let history = history_json(&status.list_history("a").expect("entry"));
    assert_eq!(history["duration"], json!(0.25));
    assert_eq!(history["success"], true);
    assert!(
        history["endTime"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z'))
    );
    assert!(history.get("errorMessage").is_none());
    let summary = statistics_json(&RefreshStatusService::new().statistics(2));
    assert_eq!(
        summary,
        json!({
            "totalLists": 0,
            "ongoingOperationsCount": 0,
            "queuedOperationsCount": 2,
            "successfulRefreshes": 0,
            "failedRefreshes": 0,
        })
    );
}
