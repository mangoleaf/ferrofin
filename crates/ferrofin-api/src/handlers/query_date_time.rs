//! ASP.NET's `[FromQuery] DateTime?` binding, as every controller's value
//! reaches the database.
//!
//! ASP.NET uses AdjustToUniversal | AllowWhiteSpaces, without AssumeUniversal:
//! an offsetless value remains Unspecified until ItemsController's
//! ToUniversalTime, or EF's DateTimeKindValueConverter (ToUniversalTime on
//! every parameter) for LiveTv, ActivityLog, NextUp and datePlayed, converts it
//! using the server's local time zone (`ferrofin_util::local_date_time`).

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, Timelike, Utc};
use ferrofin_util::local_date_time::{date_limits, to_universal_time};
use serde::{Deserialize, Deserializer};

/// Binds an optional `DateTime` query parameter (a malformed value is a 400).
pub(super) fn deserialize_optional_date_time<'de, D>(
    deserializer: D,
) -> Result<Option<DateTime<Utc>>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    let Some(raw) = raw.as_deref().map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    parse_date_time(raw)
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("invalid date-time"))
}

/// `LegacyDateTimeModelBinder` (PlaystateController's `datePlayed`): exactly
/// `yyyyMMddHHmmss` read as UTC, else [`deserialize_optional_date_time`].
pub(super) fn deserialize_optional_legacy_date_time<'de, D>(
    deserializer: D,
) -> Result<Option<DateTime<Utc>>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    let Some(raw) = raw.as_deref().filter(|raw| !raw.trim().is_empty()) else {
        return Ok(None);
    };
    parse_legacy_date_time(raw)
        .or_else(|| parse_date_time(raw.trim()))
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("invalid date-time"))
}

/// TryParseExact with "yyyyMMddHHmmss" and no AllowWhiteSpaces: fourteen
/// digits, nothing else.
fn parse_legacy_date_time(raw: &str) -> Option<DateTime<Utc>> {
    if raw.len() != 14 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // chrono reads second 60 as a leap second; .NET's `ss` stops at 59.
    NaiveDateTime::parse_from_str(raw, "%Y%m%d%H%M%S")
        .ok()
        .filter(|value| value.year() >= 1 && value.nanosecond() < 1_000_000_000)
        .map(|value| value.and_utc())
}

fn parse_date_time(raw: &str) -> Option<DateTime<Utc>> {
    let (whole, ticks) = split_fraction(raw)?;
    let (min, max) = date_limits()?;
    if let Ok(aware) = DateTime::parse_from_rfc3339(&whole) {
        if aware.offset().local_minus_utc().unsigned_abs() > 14 * 3600
            || aware.nanosecond() >= 1_000_000_000
        {
            return None;
        }
        let local = aware
            .naive_local()
            .checked_add_signed(Duration::nanoseconds(ticks * 100))?;
        if !(min..=max).contains(&local) {
            return None;
        }
        let mut utc = local.checked_sub_signed(Duration::seconds(i64::from(
            aware.offset().local_minus_utc(),
        )))?;
        // DateTimeParse.AdjustTimeZoneToUniversal rolls a lower-bound offset
        // underflow forward one day; it rejects upper-bound overflow. Local
        // ToUniversalTime below instead clamps at either boundary.
        if utc < min {
            utc = utc.checked_add_signed(Duration::days(1))?;
        }
        return (min..=max).contains(&utc).then(|| utc.and_utc());
    }
    let local = ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(&whole, format).ok())
        .or_else(|| {
            NaiveDate::parse_from_str(&whole, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
        })?;
    if local.nanosecond() >= 1_000_000_000 {
        return None;
    }
    let local = local.checked_add_signed(Duration::nanoseconds(ticks * 100))?;
    if !(min..=max).contains(&local) {
        return None;
    }
    to_universal_time(local)
}

/// DateTimeParse.ParseFraction accumulates each decimal digit as a double and
/// rounds to 100ns with Math.Round (ties to even); the floating accumulation
/// matters, e.g. .00000025 becomes three ticks rather than two.
#[allow(clippy::cast_possible_truncation)] // Rounded finite fraction is bounded to 0..=10_000_000 ticks.
fn split_fraction(raw: &str) -> Option<(String, i64)> {
    let Some(index) = raw.find('.') else {
        return Some((raw.to_owned(), 0));
    };
    let digits = raw[index + 1..]
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    if digits == 0 {
        return None;
    }
    let mut fraction = 0.0_f64;
    let mut place = 0.1_f64;
    for digit in raw[index + 1..index + 1 + digits].bytes() {
        fraction += f64::from(digit - b'0') * place;
        place *= 0.1;
    }
    let ticks = (fraction * 10_000_000.0).round_ties_even() as i64;
    Some((
        format!("{}{}", &raw[..index], &raw[index + 1 + digits..]),
        ticks,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_times_explicit_offsets_keep_source_fraction_and_boundaries() {
        for (raw, expected) in [
            (
                "2026-01-02T03:04:05.0000001+02:00",
                "2026-01-02T01:04:05.0000001Z",
            ),
            (
                "2026-01-02T03:04:05.00000015Z",
                "2026-01-02T03:04:05.0000002Z",
            ),
            (
                "2026-01-02T03:04:05.00000025Z",
                "2026-01-02T03:04:05.0000003Z",
            ),
            ("2026-01-02T23:59:59.99999995Z", "2026-01-03T00:00:00Z"),
            ("0001-01-01T00:00:00+02:00", "0001-01-01T22:00:00Z"),
        ] {
            assert_eq!(
                parse_date_time(raw),
                Some(expected.parse().unwrap()),
                "{raw}"
            );
        }
        for raw in [
            "0000-01-01T00:00:00Z",
            "9999-12-31T23:59:59.99999995Z",
            "9999-12-31T23:59:59-02:00",
            "2026-02-30",
            "2026-01-02T03:04:05+14:01",
            "2016-12-31T23:59:60Z",
            "2026-01-02T03:04:05.Z",
        ] {
            assert!(parse_date_time(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn legacy_date_times_are_exactly_fourteen_digits_read_as_utc() {
        assert_eq!(
            parse_legacy_date_time("20261028123456"),
            Some("2026-10-28T12:34:56Z".parse().unwrap())
        );
        for raw in [
            "00001028123456",
            "20261328123456",
            "20261028123460",
            " 20261028123456",
            "2026102812345",
            "202610281234567",
        ] {
            assert!(parse_legacy_date_time(raw).is_none(), "{raw}");
        }
    }
}
