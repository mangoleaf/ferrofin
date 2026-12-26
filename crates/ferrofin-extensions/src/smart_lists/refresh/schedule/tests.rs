// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Upstream ships no tests of the schedule checks; these tables follow
//! `AutoRefreshService`'s code.

use chrono::FixedOffset;
use rstest::rstest;

use super::*;
use crate::smart_lists::model::DayOfWeek;

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("time")
        .with_timezone(&Utc)
}

fn offset(hours: i32) -> FixedOffset {
    FixedOffset::east_opt(hours * 3600).expect("offset")
}

fn at_time(trigger: ScheduleTrigger, hours: i64, minutes: i64) -> Schedule {
    Schedule {
        trigger,
        time: Some(TimeSpan::from_hms(hours, minutes, 0)),
        ..Schedule::default()
    }
}

fn due(schedule: &Schedule, now: &str, local_hours: i32) -> Result<bool, ScheduleError> {
    is_schedule_due(schedule, utc(now), &offset(local_hours), "List")
}

#[rstest]
#[case::mid_quarter("2026-05-01T10:07:30Z", "2026-05-01T10:15:00Z")]
#[case::just_after_a_boundary("2026-05-01T10:15:03Z", "2026-05-01T10:30:05Z")]
#[case::past_the_grace("2026-05-01T10:15:06Z", "2026-05-01T10:30:00Z")]
#[case::into_the_next_day("2026-05-01T23:50:00Z", "2026-05-02T00:00:00Z")]
#[case::fraction_dropped("2026-05-01T10:44:59.900Z", "2026-05-01T10:45:00Z")]
fn the_next_check_is_the_next_quarter_hour(#[case] now: &str, #[case] next: &str) {
    assert_eq!(next_quarter_hour(utc(now)), utc(next));
}

#[rstest]
#[case::on_a_boundary("2026-05-01T00:00:00Z", 15, true)]
#[case::two_minutes_after("2026-05-01T10:02:00Z", 15, true)]
#[case::three_minutes_after("2026-05-01T10:03:00Z", 15, false)]
#[case::two_minutes_before("2026-05-01T10:13:00Z", 15, true)]
#[case::hourly_boundary("2026-05-01T07:59:00Z", 60, true)]
#[case::mid_hour("2026-05-01T07:30:00Z", 60, false)]
fn the_interval_buffer_is_two_minutes_either_side(
    #[case] now: &str,
    #[case] minutes: i64,
    #[case] expected: bool,
) {
    assert_eq!(is_within_interval_buffer(utc(now), minutes), Ok(expected));
}

/// Upstream throws for an interval below one minute.
#[test]
fn an_interval_of_no_minutes_is_an_error() {
    assert_eq!(
        is_within_interval_buffer(utc("2026-05-01T10:00:00Z"), 0),
        Err(ScheduleError::IntervalMinutes(0))
    );
}

/// A daily schedule reads the local time, within two minutes, tomorrow's
/// time included near midnight.
#[rstest]
#[case::on_time("2026-05-01T06:00:00Z", 2, 8, 0, true)]
#[case::ninety_seconds_late("2026-05-01T06:01:30Z", 2, 8, 0, true)]
#[case::three_minutes_late("2026-05-01T06:03:00Z", 2, 8, 0, false)]
#[case::utc_is_not_local("2026-05-01T08:00:00Z", 2, 8, 0, false)]
#[case::tomorrows_time("2026-05-01T21:59:00Z", 2, 0, 1, true)]
fn daily_schedules_read_the_local_time(
    #[case] now: &str,
    #[case] local: i32,
    #[case] hours: i64,
    #[case] minutes: i64,
    #[case] expected: bool,
) {
    let schedule = at_time(ScheduleTrigger::Daily, hours, minutes);
    assert_eq!(due(&schedule, now, local), Ok(expected));
}

/// A weekly schedule is due on its local day only.
#[test]
fn weekly_schedules_need_their_local_day() {
    let mut schedule = at_time(ScheduleTrigger::Weekly, 0, 30);
    schedule.day_of_week = Some(DayOfWeek::Saturday);
    // 2026-05-01 is a Friday; 23:30 UTC is Saturday 00:30 at +1.
    assert_eq!(due(&schedule, "2026-05-01T23:30:00Z", 1), Ok(true));
    assert_eq!(due(&schedule, "2026-05-01T23:30:00Z", 0), Ok(false));
    schedule.day_of_week = None;
    assert_eq!(due(&schedule, "2026-05-01T23:30:00Z", 1), Ok(false));
}

/// A monthly schedule past the month's end runs on its last day.
#[rstest]
#[case::the_31st_in_february(31, "2026-02-28T09:00:00Z", true)]
#[case::the_30th_in_february(30, "2026-02-28T09:00:00Z", true)]
#[case::its_own_day(15, "2026-03-15T09:01:00Z", true)]
#[case::another_day(15, "2026-03-16T09:00:00Z", false)]
fn monthly_schedules_clamp_to_the_months_end(
    #[case] day: i32,
    #[case] now: &str,
    #[case] expected: bool,
) {
    let mut schedule = at_time(ScheduleTrigger::Monthly, 9, 0);
    schedule.day_of_month = Some(day);
    assert_eq!(due(&schedule, now, 0), Ok(expected));
}

/// A yearly schedule needs its month and day, clamped as upstream clamps.
#[rstest]
#[case::its_day(Some(12), Some(25), "2026-12-25T09:00:00Z", true)]
#[case::another_month(Some(11), Some(25), "2026-12-25T09:00:00Z", false)]
#[case::the_30th_of_february(Some(2), Some(30), "2026-02-28T09:00:00Z", true)]
#[case::month_clamped_up(Some(13), Some(25), "2026-12-25T09:00:00Z", true)]
#[case::day_clamped_to_the_first(Some(12), Some(0), "2026-12-01T09:00:00Z", true)]
#[case::no_month(None, Some(25), "2026-12-25T09:00:00Z", false)]
#[case::no_day(Some(12), None, "2026-12-25T09:00:00Z", false)]
fn yearly_schedules_need_month_and_day(
    #[case] month: Option<i32>,
    #[case] day: Option<i32>,
    #[case] now: &str,
    #[case] expected: bool,
) {
    let mut schedule = at_time(ScheduleTrigger::Yearly, 9, 0);
    schedule.month = month;
    schedule.day_of_month = day;
    assert_eq!(due(&schedule, now, 0), Ok(expected));
}

/// Interval schedules read UTC: two hours or more at the hours they divide,
/// shorter ones at their multiples since midnight.
#[rstest]
#[case::four_hours_on_time(240, "2026-05-01T08:01:00Z", true)]
#[case::four_hours_off_hour(240, "2026-05-01T09:01:00Z", false)]
#[case::four_hours_before_the_hour(240, "2026-05-01T07:59:00Z", false)]
#[case::half_hourly(30, "2026-05-01T10:31:00Z", true)]
#[case::half_hourly_between(30, "2026-05-01T10:15:00Z", false)]
#[case::ninety_minutes(90, "2026-05-01T01:30:00Z", true)]
fn interval_schedules_read_utc(#[case] minutes: i64, #[case] now: &str, #[case] expected: bool) {
    let schedule = Schedule {
        trigger: ScheduleTrigger::Interval,
        interval: Some(TimeSpan::from_minutes(minutes)),
        ..Schedule::default()
    };
    // The local zone is ignored.
    assert_eq!(due(&schedule, now, 5), Ok(expected));
}

/// An empty interval is skipped; one under a minute throws upstream.
#[test]
fn intervals_below_a_minute() {
    let mut schedule = Schedule {
        trigger: ScheduleTrigger::Interval,
        interval: Some(TimeSpan(0)),
        ..Schedule::default()
    };
    assert_eq!(due(&schedule, "2026-05-01T10:00:00Z", 0), Ok(false));
    schedule.interval = Some(TimeSpan::from_hms(0, 0, 30));
    assert_eq!(
        due(&schedule, "2026-05-01T10:00:00Z", 0),
        Err(ScheduleError::IntervalMinutes(0))
    );
    schedule.interval = None;
    assert_eq!(due(&schedule, "2026-05-01T10:00:00Z", 0), Ok(false));
}

/// A negative time of day throws upstream (`new DateTime`).
#[test]
fn a_negative_time_is_an_error() {
    let mut schedule = at_time(ScheduleTrigger::Daily, 0, 0);
    schedule.time = Some(TimeSpan::from_hms(0, -5, 0));
    assert!(matches!(
        due(&schedule, "2026-05-01T10:00:00Z", 0),
        Err(ScheduleError::TimeOfDay { .. })
    ));
}

/// A time past a day keeps its components (`TimeSpan.Hours`), as upstream
/// reads them.
#[test]
fn a_time_past_a_day_uses_its_hour_component() {
    let mut schedule = at_time(ScheduleTrigger::Daily, 0, 0);
    schedule.time = Some(TimeSpan::from_hms(26, 0, 0));
    assert_eq!(due(&schedule, "2026-05-01T02:00:00Z", 0), Ok(true));
}

/// Any due schedule makes the list due; none (or no trigger) does not.
#[test]
fn any_due_schedule_counts() {
    let schedules = vec![
        Schedule::default(),
        at_time(ScheduleTrigger::Daily, 3, 0),
        at_time(ScheduleTrigger::Daily, 9, 0),
    ];
    let local = offset(0);
    assert_eq!(
        is_any_due(&schedules, utc("2026-05-01T09:00:00Z"), &local, "List"),
        Ok(true)
    );
    assert_eq!(
        is_any_due(&schedules, utc("2026-05-01T12:00:00Z"), &local, "List"),
        Ok(false)
    );
}
