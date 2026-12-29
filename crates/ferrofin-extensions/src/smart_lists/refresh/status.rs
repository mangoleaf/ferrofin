// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The refresh status (`Services/Shared/RefreshStatusService.cs`): the
//! operations under way, the last outcome of each list, and the statistics
//! the `Status` routes report.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::super::model::{RefreshTriggerType, SmartListType};

/// One refresh under way (`RefreshOperation`).
#[derive(Debug, Clone)]
pub struct OngoingOperation {
    /// The list.
    pub list_id: String,
    /// Its name.
    pub list_name: String,
    /// Its kind.
    pub list_type: SmartListType,
    /// What started it.
    pub trigger_type: RefreshTriggerType,
    /// When it started.
    pub start_time: DateTime<Utc>,
    /// The items the list's pool holds.
    pub total_items: i32,
    /// The items evaluated so far.
    pub processed_items: i32,
    /// The time the rest should take.
    pub estimated_time_remaining: Option<Duration>,
    /// An error recorded before it ended (`FailOperation`).
    pub error_message: Option<String>,
    /// The operation's stopwatch.
    started: Instant,
    /// The elapsed time a snapshot keeps (`SetPreservedElapsedTime`).
    preserved_elapsed: Option<Duration>,
}

impl OngoingOperation {
    fn new(
        list_id: &str,
        list_name: &str,
        list_type: SmartListType,
        trigger_type: RefreshTriggerType,
        total_items: i32,
    ) -> Self {
        Self {
            list_id: list_id.to_owned(),
            list_name: list_name.to_owned(),
            list_type,
            trigger_type,
            start_time: Utc::now(),
            total_items,
            processed_items: 0,
            estimated_time_remaining: None,
            error_message: None,
            started: Instant::now(),
            preserved_elapsed: None,
        }
    }

    /// `ElapsedTime`: the preserved time of a snapshot, else the stopwatch.
    #[must_use]
    pub fn elapsed_time(&self) -> Duration {
        self.preserved_elapsed
            .unwrap_or_else(|| self.started.elapsed())
    }

    /// `RefreshOperation.UpdateProgress`: the counts, and the estimate from
    /// the rate so far (whole milliseconds, as `ElapsedMilliseconds`).
    fn update_progress(&mut self, processed_items: i32, total_items: i32) {
        self.processed_items = processed_items;
        self.total_items = total_items;
        if processed_items > 0 && total_items > 0 {
            let elapsed_ms = self.started.elapsed().as_millis();
            if elapsed_ms == 0 {
                self.estimated_time_remaining = None;
                return;
            }
            #[allow(clippy::cast_precision_loss)]
            let items_per_ms = f64::from(processed_items) / elapsed_ms as f64;
            let remaining = total_items - processed_items;
            self.estimated_time_remaining = if remaining <= 0 || items_per_ms <= 0.0 {
                None
            } else {
                Some(Duration::from_secs_f64(
                    f64::from(remaining) / items_per_ms / 1000.0,
                ))
            };
        }
    }
}

/// The last refresh of one list (`RefreshHistoryEntry`).
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshHistoryEntry {
    /// The list.
    pub list_id: String,
    /// Its name.
    pub list_name: String,
    /// Its kind.
    pub list_type: SmartListType,
    /// What started it.
    pub trigger_type: RefreshTriggerType,
    /// When it started.
    pub start_time: DateTime<Utc>,
    /// When it ended.
    pub end_time: Option<DateTime<Utc>>,
    /// How long it took.
    pub duration: Duration,
    /// Whether it succeeded.
    pub success: bool,
    /// Why it failed, or a warning.
    pub error_message: Option<String>,
}

/// `RefreshStatistics`.
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshStatistics {
    /// The lists with a history entry.
    pub total_lists: usize,
    /// The operations under way.
    pub ongoing_operations_count: usize,
    /// The queue's waiting entries.
    pub queued_operations_count: usize,
    /// The end of the latest refresh.
    pub last_refresh_time: Option<DateTime<Utc>>,
    /// The mean duration over the history.
    pub average_refresh_duration: Option<Duration>,
    /// The successful entries.
    pub successful_refreshes: usize,
    /// The failed entries.
    pub failed_refreshes: usize,
}

#[derive(Default)]
struct State {
    ongoing: HashMap<String, OngoingOperation>,
    history: HashMap<String, RefreshHistoryEntry>,
}

/// `RefreshStatusService`. The queue's count comes from the caller of
/// [`Self::statistics`], upstream's `SetRefreshQueueService` back-reference.
#[derive(Default)]
pub struct RefreshStatusService {
    state: Mutex<State>,
}

impl RefreshStatusService {
    /// An empty status.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `StartOperation`: tracks a new operation, replacing one the list
    /// already had.
    pub fn start_operation(
        &self,
        list_id: &str,
        list_name: &str,
        list_type: SmartListType,
        trigger_type: RefreshTriggerType,
        total_items: i32,
    ) {
        let operation =
            OngoingOperation::new(list_id, list_name, list_type, trigger_type, total_items);
        if let Some(existing) = self.lock().ongoing.insert(list_id.to_owned(), operation) {
            tracing::warn!(
                list_id,
                list_name,
                existing_start = %existing.start_time,
                existing_processed = existing.processed_items,
                existing_total = existing.total_items,
                "SmartLists: starting a new operation for a list that already has one; replacing it"
            );
        }
        tracing::debug!(
            list_id,
            list_name,
            "SmartLists: started tracking refresh operation"
        );
    }

    /// `UpdateProgress`: a positive `total_items` replaces the total.
    pub fn update_progress(&self, list_id: &str, processed_items: i32, total_items: i32) {
        if let Some(operation) = self.lock().ongoing.get_mut(list_id) {
            if total_items > 0 {
                operation.total_items = total_items;
            }
            let total = operation.total_items;
            operation.update_progress(processed_items, total);
        }
    }

    /// `CompleteOperation`: the operation becomes the list's history entry.
    pub fn complete_operation(
        &self,
        list_id: &str,
        success: bool,
        duration: Duration,
        error_message: Option<String>,
    ) {
        let mut state = self.lock();
        let Some(operation) = state.ongoing.remove(list_id) else {
            tracing::warn!(
                list_id,
                "SmartLists: attempted to complete an operation that was not being tracked"
            );
            return;
        };
        tracing::debug!(
            list_id,
            list_name = %operation.list_name,
            success,
            duration_ms = duration.as_millis(),
            "SmartLists: completed refresh operation"
        );
        state.history.insert(
            list_id.to_owned(),
            RefreshHistoryEntry {
                list_id: operation.list_id,
                list_name: operation.list_name,
                list_type: operation.list_type,
                trigger_type: operation.trigger_type,
                start_time: operation.start_time,
                end_time: Some(Utc::now()),
                duration,
                success,
                error_message: error_message.or(operation.error_message),
            },
        );
    }

    /// `FailOperation`: records an error on the operation under way.
    pub fn fail_operation(&self, list_id: &str, error_message: &str) {
        if let Some(operation) = self.lock().ongoing.get_mut(list_id) {
            operation.error_message = Some(error_message.to_owned());
        }
    }

    /// `GetOngoingOperations`: snapshots, each keeping its elapsed time and
    /// re-estimating from it.
    #[must_use]
    pub fn ongoing_operations(&self) -> Vec<OngoingOperation> {
        self.lock()
            .ongoing
            .values()
            .map(|op| {
                let elapsed = op.elapsed_time();
                let mut copy = op.clone();
                copy.preserved_elapsed = Some(elapsed);
                let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
                if op.processed_items > 0 && op.total_items > 0 && elapsed_ms > 0.0 {
                    let items_per_ms = f64::from(op.processed_items) / elapsed_ms;
                    let remaining = op.total_items - op.processed_items;
                    copy.estimated_time_remaining =
                        (remaining > 0 && items_per_ms > 0.0).then(|| {
                            Duration::from_secs_f64(f64::from(remaining) / items_per_ms / 1000.0)
                        });
                }
                copy
            })
            .collect()
    }

    /// `GetRefreshHistory`: the last entry of each list.
    #[must_use]
    pub fn refresh_history(&self) -> Vec<RefreshHistoryEntry> {
        self.lock().history.values().cloned().collect()
    }

    /// `GetListHistory`.
    #[must_use]
    pub fn list_history(&self, list_id: &str) -> Option<RefreshHistoryEntry> {
        self.lock().history.get(list_id).cloned()
    }

    /// `GetStatistics`, with the queue's waiting entries.
    #[must_use]
    pub fn statistics(&self, queued: usize) -> RefreshStatistics {
        let state = self.lock();
        let history: Vec<&RefreshHistoryEntry> = state.history.values().collect();
        // `OrderByDescending(h => h.EndTime ?? h.StartTime).FirstOrDefault()?.EndTime`
        let last_refresh_time = history
            .iter()
            .max_by_key(|h| h.end_time.unwrap_or(h.start_time))
            .and_then(|h| h.end_time);
        let average_refresh_duration = (!history.is_empty()).then(|| {
            let total_ms: f64 = history
                .iter()
                .map(|h| h.duration.as_secs_f64() * 1000.0)
                .sum();
            #[allow(clippy::cast_precision_loss)]
            Duration::from_secs_f64(total_ms / history.len() as f64 / 1000.0)
        });
        RefreshStatistics {
            total_lists: history.len(),
            ongoing_operations_count: state.ongoing.len(),
            queued_operations_count: queued,
            last_refresh_time,
            average_refresh_duration,
            successful_refreshes: history.iter().filter(|h| h.success).count(),
            failed_refreshes: history.iter().filter(|h| !h.success).count(),
        }
    }

    /// `HasOngoingOperation`.
    #[must_use]
    pub fn has_ongoing_operation(&self, list_id: &str) -> bool {
        self.lock().ongoing.contains_key(list_id)
    }

    /// `GetElapsedTime`.
    #[must_use]
    pub fn elapsed_time(&self, list_id: &str) -> Option<Duration> {
        self.lock()
            .ongoing
            .get(list_id)
            .map(OngoingOperation::elapsed_time)
    }

    /// What the controller does with a refresh it refuses before queuing it:
    /// a manual operation started and completed as a failure.
    pub fn record_refused(
        &self,
        list_id: &str,
        list_name: &str,
        list_type: SmartListType,
        error_message: &str,
    ) {
        self.start_operation(list_id, list_name, list_type, RefreshTriggerType::Manual, 0);
        let duration = self.elapsed_time(list_id).unwrap_or_default();
        self.complete_operation(list_id, false, duration, Some(error_message.to_owned()));
    }
}

// ---- The `Status` routes' bodies ----

/// `DateTime.ToString("o")` of a UTC time: seven fraction digits and `Z`.
#[must_use]
pub fn round_trip_utc(when: DateTime<Utc>) -> String {
    format!(
        "{}.{:07}Z",
        when.format("%Y-%m-%dT%H:%M:%S"),
        when.timestamp_subsec_nanos() / 100
    )
}

/// `DateTime.ToString("o")` of a local time: seven fraction digits and the
/// offset.
#[must_use]
pub fn round_trip_local(when: DateTime<chrono::Local>) -> String {
    format!(
        "{}.{:07}{}",
        when.format("%Y-%m-%dT%H:%M:%S"),
        when.timestamp_subsec_nanos() / 100,
        when.format("%:z")
    )
}

/// An anonymous object as Jellyfin writes it: null members left out
/// (`JsonIgnoreCondition.WhenWritingNull`).
fn without_nulls(mut value: Value) -> Value {
    if let Value::Object(map) = &mut value {
        map.retain(|_, v| !v.is_null());
    }
    value
}

/// One `ongoingOperations` row of the `Status` routes.
#[must_use]
pub fn operation_json(op: &OngoingOperation) -> Value {
    without_nulls(json!({
        "listId": op.list_id,
        "listName": op.list_name,
        "listType": op.list_type.name(),
        "triggerType": op.trigger_type.name(),
        "startTime": round_trip_utc(op.start_time),
        "totalItems": op.total_items,
        "processedItems": op.processed_items,
        "estimatedTimeRemaining": op.estimated_time_remaining.map(|d| d.as_secs_f64()),
        "elapsedTime": op.elapsed_time().as_secs_f64(),
        "errorMessage": op.error_message,
    }))
}

/// One `history` row of the `Status` routes.
#[must_use]
pub fn history_json(entry: &RefreshHistoryEntry) -> Value {
    without_nulls(json!({
        "listId": entry.list_id,
        "listName": entry.list_name,
        "listType": entry.list_type.name(),
        "triggerType": entry.trigger_type.name(),
        "startTime": round_trip_utc(entry.start_time),
        "endTime": entry.end_time.map(round_trip_utc),
        "duration": entry.duration.as_secs_f64(),
        "success": entry.success,
        "errorMessage": entry.error_message,
    }))
}

/// The `statistics` member of `GET Status`.
#[must_use]
pub fn statistics_json(statistics: &RefreshStatistics) -> Value {
    without_nulls(json!({
        "totalLists": statistics.total_lists,
        "ongoingOperationsCount": statistics.ongoing_operations_count,
        "queuedOperationsCount": statistics.queued_operations_count,
        "lastRefreshTime": statistics.last_refresh_time.map(round_trip_utc),
        "averageRefreshDuration": statistics.average_refresh_duration.map(|d| d.as_secs_f64()),
        "successfulRefreshes": statistics.successful_refreshes,
        "failedRefreshes": statistics.failed_refreshes,
    }))
}

#[cfg(test)]
mod tests;
