//! Date columns, stored as text.
//!
//! Jellyfin and Ferrofin write a `DateTime` as `TEXT` in one layout,
//! `YYYY-MM-DD HH:MM:SS` with up to seven digits of fraction
//! ([`datetime_to_db`](crate::store::datetime_to_db)). [`DateTimeText`] (and
//! [`NotNullDateTimeText`]) is the only way to read one: sqlx's `chrono`
//! feature is off, so a statement or a row struct that asks for a plain
//! `DateTime<Utc>` does not compile. sqlx would read this text on SQLite, by
//! trying a list of patterns that takes three parses for the usual layout, and
//! refuse it on PostgreSQL, where it takes a `DateTime` from `TIMESTAMPTZ`
//! alone.
//!
//! The usual layout is read directly, as the pattern that accepts it does
//! (`NaiveDateTime::parse_from_str(text, "%F %T%.f")`, taken as UTC). A column
//! can still hold other text: migration `0050` rewrote the forms older Ferrofin
//! releases wrote, and left any other as it was. That goes through
//! `sqlx_text_fallback`, a copy of sqlx's search, and SQLite's numbers are read
//! as sqlx read them. `decodes_as_sqlx_did` holds all of it to what sqlx's
//! decoder returned.

use chrono::{
    DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Offset as _, TimeZone as _, Utc,
};
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgTypeInfo, PgValueRef, Postgres};
use sqlx::sqlite::{Sqlite, SqliteTypeInfo, SqliteValueRef};
use sqlx::{Database, Decode, Type, TypeInfo as _, Value as _, ValueRef as _};

/// A nullable date column: NULL reads as `None`. Converts into the field's
/// `Option<DateTime<Utc>>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTimeText(Option<DateTime<Utc>>);

impl Type<Sqlite> for DateTimeText {
    fn type_info() -> SqliteTypeInfo {
        <str as Type<Sqlite>>::type_info()
    }

    fn compatible(ty: &SqliteTypeInfo) -> bool {
        <str as Type<Sqlite>>::compatible(ty)
            || <i64 as Type<Sqlite>>::compatible(ty)
            || <f64 as Type<Sqlite>>::compatible(ty)
    }
}

impl<'r> Decode<'r, Sqlite> for DateTimeText {
    fn decode(value: SqliteValueRef<'r>) -> Result<Self, BoxDynError> {
        if value.is_null() {
            return Ok(Self(None));
        }
        let parsed = if value.type_info().name() == "TEXT" {
            parse(<&str as Decode<'r, Sqlite>>::decode(value)?)?
        } else {
            // A copy, to read it as a number and, for the error, as SQLite's text.
            let number = value.try_to_owned()?;
            let parsed = if number.type_info().name() == "INTEGER" {
                DateTime::from_timestamp(<i64 as Decode<Sqlite>>::decode(number.as_ref())?, 0)
            } else {
                from_julian_day(<f64 as Decode<Sqlite>>::decode(number.as_ref())?)
            };
            match parsed {
                Some(parsed) => parsed,
                None => Err(invalid(<&str as Decode<Sqlite>>::decode(number.as_ref())?))?,
            }
        };
        Ok(Self(Some(parsed)))
    }
}

impl Type<Postgres> for DateTimeText {
    fn type_info() -> PgTypeInfo {
        <str as Type<Postgres>>::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        <str as Type<Postgres>>::compatible(ty)
    }
}

impl<'r> Decode<'r, Postgres> for DateTimeText {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        <Option<&str> as Decode<'r, Postgres>>::decode(value)?
            .map(parse)
            .transpose()
            .map(Self)
    }
}

impl From<DateTimeText> for Option<DateTime<Utc>> {
    fn from(value: DateTimeText) -> Self {
        value.0
    }
}

/// A `NOT NULL` date column: [`DateTimeText`] with NULL as an error. Converts
/// into the field's `DateTime<Utc>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotNullDateTimeText(DateTime<Utc>);

impl<DB: Database> Type<DB> for NotNullDateTimeText
where
    DateTimeText: Type<DB>,
{
    fn type_info() -> DB::TypeInfo {
        DateTimeText::type_info()
    }

    fn compatible(ty: &DB::TypeInfo) -> bool {
        DateTimeText::compatible(ty)
    }
}

impl<'r, DB: Database> Decode<'r, DB> for NotNullDateTimeText
where
    DateTimeText: Decode<'r, DB>,
{
    fn decode(value: DB::ValueRef<'r>) -> Result<Self, BoxDynError> {
        let DateTimeText(moment) = DateTimeText::decode(value)?;
        moment
            .map(Self)
            // sqlx read a NULL as empty text.
            .ok_or_else(|| "invalid datetime: ".into())
    }
}

impl From<NotNullDateTimeText> for DateTime<Utc> {
    fn from(value: NotNullDateTimeText) -> Self {
        value.0
    }
}

/// Stored text as the instant it names.
fn parse(text: &str) -> Result<DateTime<Utc>, BoxDynError> {
    match parse_stored(text) {
        Some(parsed) => Ok(parsed),
        None => Ok(sqlx_text_fallback(text)
            .ok_or_else(|| invalid(text))?
            .with_timezone(&Utc)),
    }
}

fn invalid(text: &str) -> BoxDynError {
    format!("invalid datetime: {text}").into()
}

/// `YYYY-MM-DD HH:MM:SS`, then optionally `.` and one to nine digits, as UTC:
/// the values `"%F %T%.f"` accepts in that exact shape, read as it reads them
/// (a fraction of `n` digits is that many tenths, hundredths, …). `None` for
/// anything else, including a leap second (`from_hms_nano_opt` refuses second
/// 60), which the fallback then reads.
fn parse_stored(text: &str) -> Option<DateTime<Utc>> {
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b' '
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        bytes[range].iter().try_fold(0_u32, |acc, &b| {
            b.is_ascii_digit().then(|| acc * 10 + u32::from(b - b'0'))
        })
    };
    let year = i32::try_from(number(0..4)?).ok()?;
    let (month, day) = (number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let nanos = match &bytes[19..] {
        [] => 0,
        [b'.', digits @ ..] if (1..=9).contains(&digits.len()) => {
            let value = number(20..bytes.len())?;
            let scale = 9 - u32::try_from(digits.len()).ok()?;
            value * 10_u32.pow(scale)
        }
        _ => return None,
    };
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = NaiveTime::from_hms_nano_opt(hour, minute, second, nanos)?;
    Some(NaiveDateTime::new(date, time).and_utc())
}

/// A `REAL`: a Julian day, as sqlx-sqlite 0.9.1 reads one.
fn from_julian_day(value: f64) -> Option<DateTime<Utc>> {
    const UNIX_EPOCH_JULIAN_DAY: f64 = 2_440_587.5;
    let seconds = (value - UNIX_EPOCH_JULIAN_DAY) * 86400.0;
    if !seconds.is_finite() {
        return None;
    }
    // Both casts saturate, and `from_timestamp` refuses what is out of range.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    DateTime::from_timestamp(
        seconds.floor() as i64,
        ((seconds - seconds.floor()) * 1E9) as u32,
    )
}

/// sqlx-sqlite 0.9.1's `decode_datetime_from_text` (MIT OR Apache-2.0,
/// copyright SQLx Contributors and LaunchBadge, LLC), verbatim but for its
/// comments (one credits Diesel's pattern list as its model): RFC 3339, then
/// SQLite's date layouts in the order its documentation lists them, each with
/// an offset and then as UTC. sqlx's `DateTime<Utc>` decoder read a text
/// value through it and failed with `invalid datetime: <text>` on `None`.
fn sqlx_text_fallback(value: &str) -> Option<DateTime<FixedOffset>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt);
    }

    let sqlite_datetime_formats = &[
        "%F %T%.f",
        "%F %R",
        "%F %RZ",
        "%F %R%:z",
        "%F %T%.fZ",
        "%F %T%.f%:z",
        "%FT%R",
        "%FT%RZ",
        "%FT%R%:z",
        "%FT%T%.f",
        "%FT%T%.fZ",
        "%FT%T%.f%:z",
    ];

    for format in sqlite_datetime_formats {
        if let Ok(dt) = DateTime::parse_from_str(value, format) {
            return Some(dt);
        }

        if let Ok(dt) = NaiveDateTime::parse_from_str(value, format) {
            return Some(Utc.fix().from_utc_datetime(&dt));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compiles only while sqlx cannot read a plain `DateTime<Utc>`: with its
    /// `chrono` feature on, both impls fit and `_` is ambiguous.
    const _: () = {
        trait NotReadable<A> {
            const CHECK: () = ();
        }
        impl<T> NotReadable<()> for T {}
        impl<T: Type<Sqlite>> NotReadable<u8> for T {}
        const _: () = <DateTime<Utc> as NotReadable<_>>::CHECK;
    };

    /// A nullable and a `NOT NULL` date field, read as the entity structs read them.
    #[derive(Debug, sqlx::FromRow)]
    struct Row {
        #[sqlx(try_from = "DateTimeText")]
        nullable: Option<DateTime<Utc>>,
        #[sqlx(try_from = "NotNullDateTimeText")]
        not_null: DateTime<Utc>,
    }

    /// Reads `value`, an SQL expression over the text `?1`, as both fields.
    async fn read(pool: &sqlx::SqlitePool, value: &str, text: &str) -> Result<Row, sqlx::Error> {
        let sql = format!("SELECT {value} AS nullable, {value} AS not_null WHERE ?1 IS NOT NULL");
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(text)
            .fetch_one(pool)
            .await
    }

    /// What sqlx 0.9.1's own decoder made of the same values, recorded from it
    /// before its `chrono` feature was turned off: the stored layout with every
    /// fraction length, the other layouts it knows (with `T`, offsets, `Z`, no
    /// seconds), numbers, and values it refuses (`None`).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // One row per value, as recorded.
    async fn decodes_as_sqlx_did() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let texts = [
            ("2026-12-20 19:44:26", Some("2026-12-20T19:44:26Z")),
            ("2026-12-20 19:44:26.9", Some("2026-12-20T19:44:26.900Z")),
            ("2026-12-20 19:44:26.93", Some("2026-12-20T19:44:26.930Z")),
            ("2026-12-20 19:44:26.933", Some("2026-12-20T19:44:26.933Z")),
            (
                "2026-12-20 19:44:26.9334",
                Some("2026-12-20T19:44:26.933400Z"),
            ),
            (
                "2026-12-20 19:44:26.93343",
                Some("2026-12-20T19:44:26.933430Z"),
            ),
            (
                "2026-12-20 19:44:26.933437",
                Some("2026-12-20T19:44:26.933437Z"),
            ),
            (
                "2026-12-20 19:44:26.9334372",
                Some("2026-12-20T19:44:26.933437200Z"),
            ),
            (
                "2026-12-20 19:44:26.93343721",
                Some("2026-12-20T19:44:26.933437210Z"),
            ),
            (
                "2026-12-20 19:44:26.933437215",
                Some("2026-12-20T19:44:26.933437215Z"),
            ),
            (
                "2026-12-20 19:44:26.9334372159",
                Some("2026-12-20T19:44:26.933437215Z"),
            ),
            ("2026-12-20 19:44:26.", None),
            ("0001-01-01 00:00:00", Some("0001-01-01T00:00:00Z")),
            (
                "9999-12-31 23:59:59.9999999",
                Some("9999-12-31T23:59:59.999999900Z"),
            ),
            ("2024-02-29 12:00:00", Some("2024-02-29T12:00:00Z")),
            ("2023-02-29 12:00:00", None),
            ("2026-13-01 00:00:00", None),
            ("2026-12-32 00:00:00", None),
            ("2026-12-20 24:00:00", None),
            ("2026-12-20 23:60:00", None),
            ("2016-12-31 23:59:60", Some("2016-12-31T23:59:60Z")),
            ("2016-12-31 23:59:60.5", Some("2016-12-31T23:59:60.500Z")),
            (
                "2026-12-20T19:44:26.9334372",
                Some("2026-12-20T19:44:26.933437200Z"),
            ),
            ("2026-12-20T19:44:26Z", Some("2026-12-20T19:44:26Z")),
            ("2026-12-20 19:44:26Z", Some("2026-12-20T19:44:26Z")),
            (
                "2026-12-20 19:44:26.123+02:00",
                Some("2026-12-20T17:44:26.123Z"),
            ),
            ("2026-12-20T19:44:26-05:30", Some("2026-12-21T01:14:26Z")),
            ("2026-12-20 19:44", Some("2026-12-20T19:44:00Z")),
            ("2026-12-20 19:44Z", Some("2026-12-20T19:44:00Z")),
            ("2026-12-20 19:44+02:00", Some("2026-12-20T17:44:00Z")),
            ("2026-12-20 19:44:26.5Z", Some("2026-12-20T19:44:26.500Z")),
            (
                "2026-12-20 19:44:26.5-01:00",
                Some("2026-12-20T20:44:26.500Z"),
            ),
            ("2026-12-20T19:44", Some("2026-12-20T19:44:00Z")),
            ("2026-12-20T19:44Z", Some("2026-12-20T19:44:00Z")),
            ("2026-12-20T19:44+02:00", Some("2026-12-20T17:44:00Z")),
            ("2026-12-20T19:44:26.5", Some("2026-12-20T19:44:26.500Z")),
            ("2026-12-20T19:44:26.5Z", Some("2026-12-20T19:44:26.500Z")),
            (
                "2026-12-20T19:44:26.5+02:00",
                Some("2026-12-20T17:44:26.500Z"),
            ),
            ("2026-1-2 3:4:5", Some("2026-01-02T03:04:05Z")),
            ("+2026-12-20 19:44:26", Some("2026-12-20T19:44:26Z")),
            ("2026-12-20 19:44:26 ", None),
            (" 2026-12-20 19:44:26", Some("2026-12-20T19:44:26Z")),
            ("2026-12-20  19:44:26", Some("2026-12-20T19:44:26Z")),
            ("２０２６-12-20 19:44:26", None),
            ("2026-12-20", None),
            ("", None),
            ("yesterday", None),
        ];
        // Integers are Unix seconds and reals Julian days.
        let numbers = [
            ("1766259866", Some("2025-12-20T19:44:26Z")),
            ("0", Some("1970-01-01T00:00:00Z")),
            ("-1", Some("1969-12-31T23:59:59Z")),
            ("9223372036854775807", None),
            ("2461030.25", Some("2025-12-20T18:00:00Z")),
            ("2440587.5", Some("1970-01-01T00:00:00Z")),
            ("2440587.499", Some("1969-12-31T23:58:33.599985837Z")),
            ("2461030.2512345", Some("2025-12-20T18:01:46.660817623Z")),
            ("0.0", Some("-4713-11-24T12:00:00Z")),
            ("1766259866.25", None),
            ("9e999", None),
        ];
        let cases = texts
            .map(|(text, expected)| ("CAST(?1 AS TEXT)", text, expected))
            .into_iter()
            .chain(numbers.map(|(number, expected)| (number, number, expected)));
        for (value, text, expected) in cases {
            match (read(&pool, value, text).await, expected) {
                (Ok(row), Some(expected)) => {
                    assert_eq!(row.nullable, Some(row.not_null), "{text:?}");
                    assert_eq!(format!("{:?}", row.not_null), expected, "{text:?}");
                }
                (Err(sqlx::Error::ColumnDecode { source, .. }), None) => {
                    let quoted = text.replace("9e999", "Inf");
                    assert_eq!(source.to_string(), format!("invalid datetime: {quoted}"));
                }
                (row, expected) => panic!("{text:?}: {row:?}, not {expected:?}"),
            }
        }
        // Text that is not UTF-8, and a blob.
        for (value, expected) in [
            (
                "CAST(x'323032362d31322d3230ff' AS TEXT)",
                "invalid utf-8 sequence",
            ),
            ("x'00'", "mismatched types"),
        ] {
            match read(&pool, value, "").await {
                Err(sqlx::Error::ColumnDecode { source, .. }) => {
                    assert!(
                        source.to_string().starts_with(expected),
                        "{value}: {source}"
                    );
                }
                other => panic!("{value}: {other:?}"),
            }
        }
        // A NULL where none is allowed, and where one is.
        let error = read(&pool, "NULL", "").await.expect_err("NULL").to_string();
        assert!(error.ends_with(": invalid datetime: "), "{error}");
        let null: DateTimeText = sqlx::query_scalar("SELECT NULL")
            .fetch_one(&pool)
            .await
            .expect("null");
        assert_eq!(Option::<DateTime<Utc>>::from(null), None);
    }

    #[test]
    fn the_stored_layout_is_read_directly() {
        let parsed = parse_stored("2026-12-20 19:44:26.9334372").expect("stored layout");
        assert_eq!(parsed.to_rfc3339(), "2026-12-20T19:44:26.933437200+00:00");
        assert_eq!(
            parse_stored("2026-12-20 19:44:26").map(|d| d.to_rfc3339()),
            Some("2026-12-20T19:44:26+00:00".to_owned())
        );
        for other in [
            "2026-12-20T19:44:26",
            "2016-12-31 23:59:60",
            "2026-12-20 19:44:26Z",
        ] {
            assert_eq!(parse_stored(other), None, "{other:?}");
        }
    }

    /// What `datetime_to_db` writes takes the fast path, whatever its fraction
    /// length once trailing zeros are cut, and reads back as the instant to the
    /// 100 ns it keeps. A writer change that left the layout would fail here
    /// instead of silently sending every read to the fallback.
    #[test]
    fn what_the_writer_stores_is_read_directly() {
        for rfc3339 in [
            "2026-12-20T19:44:26Z",
            "2026-12-20T19:44:26.1Z",
            "2026-12-20T19:44:26.12Z",
            "2026-12-20T19:44:26.123Z",
            "2026-12-20T19:44:26.1234Z",
            "2026-12-20T19:44:26.12345Z",
            "2026-12-20T19:44:26.123456Z",
            "2026-12-20T19:44:26.1234567Z",
            "2026-12-20T19:44:26.123456789Z",
            "2026-12-20T19:44:26.05Z",
            "2026-12-20T19:44:26.0000001Z",
            "2026-12-20T19:44:26.00000005Z",
            "0001-01-01T00:00:00Z",
            "9999-12-31T23:59:59.9999999Z",
        ] {
            let instant = DateTime::parse_from_rfc3339(rfc3339)
                .expect("instant")
                .with_timezone(&Utc);
            let stored = crate::store::datetime_to_db(instant);
            let kept = instant
                - chrono::Duration::nanoseconds(i64::from(instant.timestamp_subsec_nanos() % 100));
            assert_eq!(parse_stored(&stored), Some(kept), "{stored:?}");
        }
    }
}
