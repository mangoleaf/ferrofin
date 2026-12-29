// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! When a list's schedules are due (`AutoRefreshService`'s schedule
//! checks): the timer looks every quarter hour and a schedule is due within
//! two minutes of its time. Daily, weekly, monthly and yearly schedules read
//! the server's local time; interval schedules read UTC.

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};

use super::super::model::{Schedule, ScheduleTrigger, TimeSpan};

/// `IsWithinTimeBuffer`'s default and `IsWithinIntervalBuffer`'s.
const BUFFER_SECONDS: i64 = 120;

const TICKS_PER_MINUTE: i64 = 600_000_000;

/// What upstream throws mid-check, which ends that quarter hour's check.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    /// `IsWithinIntervalBuffer` with an interval below one minute.
    #[error("Interval minutes must be positive, got: {0}")]
    IntervalMinutes(i64),
    /// A time of day `new DateTime` refuses (a negative `Time`).
    #[error("the scheduled time {hours}:{minutes} is not a time of day")]
    TimeOfDay {
        /// `TimeSpan.Hours`.
        hours: i64,
        /// `TimeSpan.Minutes`.
        minutes: i64,
    },
}

/// `CalculateNextQuarterHour`: the next :00, :15, :30 or :45, five seconds
/// later when `now` is within the first five seconds of a boundary.
#[must_use]
pub fn next_quarter_hour(now: DateTime<Utc>) -> DateTime<Utc> {
    let minute = i64::from(now.minute());
    let next_quarter = (minute / 15 + 1) * 15;
    let hour_start = now
        .with_minute(0)
        .and_then(|t| t.with_second(0))
        .and_then(|t| t.with_nanosecond(0))
        .unwrap_or(now);
    let mut result = hour_start + Duration::minutes(next_quarter);
    if minute % 15 == 0 && now.second() < 5 {
        result += Duration::seconds(5);
    }
    result
}

/// `IsWithinTimeBuffer`: `now` within two minutes of `target`, either side.
fn is_within_time_buffer(now: NaiveDateTime, target: NaiveDateTime) -> bool {
    // `Math.Abs((now - targetTime).TotalSeconds) <= bufferSeconds`
    let difference = (now - target).num_microseconds().unwrap_or(i64::MAX);
    difference.abs() <= BUFFER_SECONDS * 1_000_000
}

/// `IsWithinIntervalBuffer`: `now` within two minutes after or before a
/// multiple of `interval_minutes` since midnight.
///
/// # Errors
/// [`ScheduleError::IntervalMinutes`] for an interval below one minute.
pub fn is_within_interval_buffer(
    now: DateTime<Utc>,
    interval_minutes: i64,
) -> Result<bool, ScheduleError> {
    if interval_minutes <= 0 {
        return Err(ScheduleError::IntervalMinutes(interval_minutes));
    }
    let minutes_from_midnight = i64::from(now.hour()) * 60 + i64::from(now.minute());
    let seconds_from_midnight = minutes_from_midnight * 60 + i64::from(now.second());
    let boundary = minutes_from_midnight / interval_minutes * interval_minutes;
    let next_boundary = boundary + interval_minutes;
    let from_last = seconds_from_midnight - boundary * 60;
    let to_next = next_boundary * 60 - seconds_from_midnight;
    Ok(from_last <= BUFFER_SECONDS || to_next <= BUFFER_SECONDS)
}

/// `TimeSpan.Hours` and `TimeSpan.Minutes` (the components, not totals).
fn hours_minutes(time: TimeSpan) -> (i64, i64) {
    let total_minutes = time.ticks() / TICKS_PER_MINUTE;
    ((total_minutes / 60) % 24, total_minutes % 60)
}

/// `new DateTime(year, month, day, hours, minutes, 0)`.
fn at(date: NaiveDate, time: TimeSpan) -> Result<NaiveDateTime, ScheduleError> {
    let (hours, minutes) = hours_minutes(time);
    u32::try_from(hours)
        .ok()
        .zip(u32::try_from(minutes).ok())
        .and_then(|(h, m)| date.and_hms_opt(h, m, 0))
        .ok_or(ScheduleError::TimeOfDay { hours, minutes })
}

/// `DateTime.DaysInMonth`.
fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|d| d.pred_opt())
        .map_or(31, |d| d.day())
}

/// `IsScheduleDue` at `now`, the local schedules read in `local`.
///
/// # Errors
/// What upstream throws ([`ScheduleError`]).
pub fn is_schedule_due<Tz: TimeZone>(
    schedule: &Schedule,
    now: DateTime<Utc>,
    local: &Tz,
    list_name: &str,
) -> Result<bool, ScheduleError> {
    let local_now = now.with_timezone(local).naive_local();
    match schedule.trigger {
        ScheduleTrigger::Daily => is_daily_due(schedule, local_now, list_name),
        ScheduleTrigger::Weekly => is_weekly_due(schedule, local_now, list_name),
        ScheduleTrigger::Monthly => is_monthly_due(schedule, local_now, list_name),
        ScheduleTrigger::Yearly => is_yearly_due(schedule, local_now, list_name),
        ScheduleTrigger::Interval => is_interval_due(schedule, now, list_name),
        ScheduleTrigger::None => Ok(false),
    }
}

/// `IsPlaylistDueForRefresh` / `IsCollectionDueForRefresh`: any schedule
/// due.
///
/// # Errors
/// What upstream throws ([`ScheduleError`]).
pub fn is_any_due<Tz: TimeZone>(
    schedules: &[Schedule],
    now: DateTime<Utc>,
    local: &Tz,
    list_name: &str,
) -> Result<bool, ScheduleError> {
    for schedule in schedules {
        if is_schedule_due(schedule, now, local, list_name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn missing(trigger: &str, property: &str, list_name: &str) -> bool {
    tracing::warn!(
        list = list_name,
        "SmartLists: {trigger} schedule is missing required {property} property. Schedule will be skipped."
    );
    false
}

fn is_daily_due(
    schedule: &Schedule,
    local_now: NaiveDateTime,
    list_name: &str,
) -> Result<bool, ScheduleError> {
    let Some(time) = schedule.time else {
        return Ok(missing("Daily", "Time", list_name));
    };
    let today = at(local_now.date(), time)?;
    if is_within_time_buffer(local_now, today) {
        return Ok(true);
    }
    // Just before midnight, tomorrow's 00:01 is within the buffer.
    Ok(is_within_time_buffer(local_now, today + Duration::days(1)))
}

fn is_weekly_due(
    schedule: &Schedule,
    local_now: NaiveDateTime,
    list_name: &str,
) -> Result<bool, ScheduleError> {
    let Some(day) = schedule.day_of_week else {
        return Ok(missing("Weekly", "DayOfWeek", list_name));
    };
    let Some(time) = schedule.time else {
        return Ok(missing("Weekly", "Time", list_name));
    };
    if i64::from(local_now.weekday().num_days_from_sunday()) != day.value() {
        return Ok(false);
    }
    Ok(is_within_time_buffer(
        local_now,
        at(local_now.date(), time)?,
    ))
}

fn is_monthly_due(
    schedule: &Schedule,
    local_now: NaiveDateTime,
    list_name: &str,
) -> Result<bool, ScheduleError> {
    let Some(day_of_month) = schedule.day_of_month else {
        return Ok(missing("Monthly", "DayOfMonth", list_name));
    };
    let Some(time) = schedule.time else {
        return Ok(missing("Monthly", "Time", list_name));
    };
    let days = days_in_month(local_now.year(), local_now.month());
    // `Math.Min(DayOfMonth, DaysInMonth)`: the 31st runs on a month's last day.
    let effective = i64::from(day_of_month).min(i64::from(days));
    if i64::from(local_now.day()) != effective {
        return Ok(false);
    }
    Ok(is_within_time_buffer(
        local_now,
        at(local_now.date(), time)?,
    ))
}

fn is_yearly_due(
    schedule: &Schedule,
    local_now: NaiveDateTime,
    list_name: &str,
) -> Result<bool, ScheduleError> {
    let Some(month) = schedule.month else {
        return Ok(missing("Yearly", "Month", list_name));
    };
    let Some(day_of_month) = schedule.day_of_month else {
        return Ok(missing("Yearly", "DayOfMonth", list_name));
    };
    let Some(time) = schedule.time else {
        return Ok(missing("Yearly", "Time", list_name));
    };
    let month = month.clamp(1, 12).unsigned_abs();
    if local_now.month() != month {
        return Ok(false);
    }
    let days = days_in_month(local_now.year(), month);
    let effective = day_of_month.max(1).unsigned_abs().clamp(1, days);
    if local_now.day() != effective {
        return Ok(false);
    }
    Ok(is_within_time_buffer(
        local_now,
        at(local_now.date(), time)?,
    ))
}

fn is_interval_due(
    schedule: &Schedule,
    now: DateTime<Utc>,
    list_name: &str,
) -> Result<bool, ScheduleError> {
    let Some(interval) = schedule.interval else {
        return Ok(missing("Interval", "Interval", list_name));
    };
    if interval.ticks() <= 0 {
        tracing::warn!(
            list = list_name,
            interval_ticks = interval.ticks(),
            "SmartLists: invalid interval. Schedule will be skipped."
        );
        return Ok(false);
    }
    // `(int)interval.TotalMinutes`; intervals are absolute periods, in UTC.
    let total_minutes = interval.ticks() / TICKS_PER_MINUTE;
    if total_minutes >= 120 {
        // Two hours or more: due at the hours that divide by it.
        let interval_hours = total_minutes / 60;
        Ok(i64::from(now.hour()) % interval_hours == 0 && is_within_interval_buffer(now, 60)?)
    } else {
        is_within_interval_buffer(now, total_minutes)
    }
}

#[cfg(test)]
mod tests;
