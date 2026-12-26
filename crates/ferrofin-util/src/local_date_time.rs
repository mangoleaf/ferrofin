//! .NET's `DateTime.ToUniversalTime()` for a value that names no zone.
//!
//! A date read without an offset is `DateTimeKind.Unspecified`. Jellyfin's EF
//! converter (`DateTimeKindValueConverter`) calls `ToUniversalTime` on every
//! date it compares or stores, which takes such a value as the server's local
//! time. The API's query binder and the JSON body fields that reach the
//! database read their offset-less dates through [`to_universal_time`].

use chrono::{DateTime, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};

/// `DateTime.MinValue` and `DateTime.MaxValue`; always `Some`.
#[must_use]
pub fn date_limits() -> Option<(NaiveDateTime, NaiveDateTime)> {
    let min = NaiveDate::from_ymd_opt(1, 1, 1)?.and_hms_opt(0, 0, 0)?;
    let max = NaiveDate::from_ymd_opt(9999, 12, 31)?.and_hms_nano_opt(23, 59, 59, 999_999_900)?;
    Some((min, max))
}

/// The instant the server's clock shows `local` at, or `None` when the
/// platform cannot say. A time the clock skips or shows twice at a
/// daylight-saving change takes the zone's standard offset, and a result past
/// [`date_limits`] is the limit, both as .NET does.
#[must_use]
pub fn to_universal_time(local: NaiveDateTime) -> Option<DateTime<Utc>> {
    let (min, max) = date_limits()?;
    let raw_offset = match Local.from_local_datetime(&local) {
        LocalResult::Single(value) => i64::from(value.offset().local_minus_utc()),
        // TimeZoneInfoOptions.NoThrowOnInvalidTime uses the standard offset
        // for both folds and gaps, including negative and half-hour DST.
        LocalResult::Ambiguous(_, _) | LocalResult::None => standard_local_offset(local)?,
    };
    // TimeZoneInfo's TZif adjustment deltas have minute granularity. Round
    // relative to its current standard base, not the historical raw offset.
    let base = standard_local_offset(Utc::now().naive_utc())? / 60 * 60;
    let offset = base + (raw_offset - base) / 60 * 60;
    let utc = local
        .checked_sub_signed(Duration::seconds(offset))?
        .clamp(min, max);
    Some(utc.and_utc())
}

#[cfg(unix)]
fn standard_local_offset(local: NaiveDateTime) -> Option<i64> {
    use chrono::{Datelike, Timelike};

    // SAFETY: zero is valid for every libc::tm field (including its optional
    // zone pointer); all input fields are initialized before mktime.
    let mut submitted: libc::tm = unsafe { std::mem::zeroed() };
    submitted.tm_year = local.year() - 1900;
    submitted.tm_mon = i32::try_from(local.month0()).ok()?;
    submitted.tm_mday = i32::try_from(local.day()).ok()?;
    submitted.tm_hour = i32::try_from(local.hour()).ok()?;
    submitted.tm_min = i32::try_from(local.minute()).ok()?;
    submitted.tm_sec = i32::try_from(local.second()).ok()?;
    submitted.tm_isdst = 0;
    // SAFETY: mktime owns neither pointer and accepts an initialized writable
    // tm. Its normalization during a gap must not replace the submitted wall
    // time when computing the offset.
    let timestamp = unsafe { libc::mktime(&raw mut submitted) };
    // -1 is also a valid timestamp. Verify the normalized tm against a
    // reentrant reverse conversion instead of treating -1 as an error.
    // SAFETY: both objects are fully initialized and the pointers remain valid
    // for localtime_r; it returns null when time_t cannot represent the time.
    let mut normalized: libc::tm = unsafe { std::mem::zeroed() };
    let valid = unsafe { libc::localtime_r(&raw const timestamp, &raw mut normalized) };
    if valid.is_null()
        || (
            normalized.tm_year,
            normalized.tm_mon,
            normalized.tm_mday,
            normalized.tm_hour,
            normalized.tm_min,
            normalized.tm_sec,
        ) != (
            submitted.tm_year,
            submitted.tm_mon,
            submitted.tm_mday,
            submitted.tm_hour,
            submitted.tm_min,
            submitted.tm_sec,
        )
    {
        return None;
    }
    // time_t is i32 on some Unix targets and i64 on the supported Linux targets.
    #[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
    let timestamp = timestamp as i64;
    Some(local.and_utc().timestamp() - timestamp)
}

#[cfg(windows)]
fn standard_local_offset(_local: NaiveDateTime) -> Option<i64> {
    let mut seconds = 0;
    // SAFETY: the CRT writes one initialized c_long. tzset initializes the
    // process-local CRT timezone; no environment variable is modified.
    unsafe {
        libc::tzset();
        (libc::get_timezone(&raw mut seconds) == 0).then_some(-i64::from(seconds))
    }
}

#[cfg(not(any(unix, windows)))]
fn standard_local_offset(_local: NaiveDateTime) -> Option<i64> {
    Some(i64::from(Local::now().offset().local_minus_utc()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Values Jellyfin 12.4 stored in this zone, and the upper limit. The zone
    /// is the process's, so unless it is already this one the test runs again
    /// in a process of its own.
    #[test]
    fn a_local_time_is_the_instant_the_clock_shows_it_at() {
        const NAME: &str =
            "local_date_time::tests::a_local_time_is_the_instant_the_clock_shows_it_at";
        const ZONE: &str = "America/New_York";
        if std::env::var_os("TZ").is_none_or(|zone| zone != ZONE) {
            let run = std::process::Command::new(std::env::current_exe().expect("path"))
                .args(["--exact", NAME])
                .env("TZ", ZONE)
                .output()
                .expect("runs");
            let printed = String::from_utf8_lossy(&run.stdout);
            assert!(
                run.status.success() && printed.contains("1 passed"),
                "{printed}"
            );
            return;
        }
        for (local, utc) in [
            ("2026-01-02T03:04:05", "2026-01-02T08:04:05"),
            ("2026-07-02T03:04:05.1234567", "2026-07-02T07:04:05.1234567"),
            // Skipped, and shown twice: standard time.
            ("2026-03-08T02:30:00", "2026-03-08T07:30:00"),
            ("2026-11-01T01:30:00", "2026-11-01T06:30:00"),
            ("9999-12-31T23:59:59", "9999-12-31T23:59:59.9999999"),
        ] {
            let parse = |text: &str| text.parse::<NaiveDateTime>().expect("valid");
            assert_eq!(
                to_universal_time(parse(local)).map(|instant| instant.naive_utc()),
                Some(parse(utc)),
                "{local}"
            );
        }
    }
}
