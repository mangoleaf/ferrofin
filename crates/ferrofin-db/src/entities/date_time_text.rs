//! Date columns read without sqlx's format search.
//!
//! Jellyfin and Ferrofin write a `DateTime` as `TEXT` in one layout,
//! `YYYY-MM-DD HH:MM:SS` with up to seven digits of fraction
//! ([`datetime_to_db`](crate::store::datetime_to_db)). sqlx decodes a
//! `DateTime<Utc>` from text by trying RFC 3339 and then a list of strftime
//! patterns, each first with an offset and then without, and parses each
//! pattern string again every time, so that layout, its first pattern, takes
//! three parses. A list response decodes about a dozen such columns for each
//! item it returns (the item's, its images', its user data's).
//!
//! [`DateTimeText`] reads that layout directly, as the pattern that accepts it
//! does (`NaiveDateTime::parse_from_str(text, "%F %T%.f")`, taken as UTC). Other
//! text goes through `sqlx_text_fallback` at sqlx's own cost, sqlx 0.9's search
//! copied (its function is private, and a copy of the value to hand sqlx's
//! decoder would cost two allocations a column). A column can still hold
//! such text: migration `0050` rewrote the forms older Ferrofin releases
//! wrote, and leaves any other text as it is. Values that are not text go to
//! sqlx's decoder itself. `decodes_as_sqlx_does` holds all three to what
//! sqlx's decoder returns.
//!
//! A date column is `TEXT` in the same layout on PostgreSQL, and only text is
//! read there; sqlx's own decoder takes nothing but a `TIMESTAMPTZ`.

use chrono::{
    DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Offset as _, TimeZone as _, Utc,
};
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgTypeInfo, PgValueRef, Postgres};
use sqlx::sqlite::{Sqlite, SqliteTypeInfo, SqliteValueRef};
use sqlx::{Decode, Type, TypeInfo as _, ValueRef as _};

/// A nullable date column: NULL reads as `None`, anything else as sqlx's
/// `DateTime<Utc>` reads it. Converts into the field's
/// `Option<DateTime<Utc>>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTimeText(Option<DateTime<Utc>>);

impl Type<Sqlite> for DateTimeText {
    fn type_info() -> SqliteTypeInfo {
        <DateTime<Utc> as Type<Sqlite>>::type_info()
    }

    fn compatible(ty: &SqliteTypeInfo) -> bool {
        <DateTime<Utc> as Type<Sqlite>>::compatible(ty)
    }
}

impl<'r> Decode<'r, Sqlite> for DateTimeText {
    fn decode(value: SqliteValueRef<'r>) -> Result<Self, BoxDynError> {
        if value.is_null() {
            return Ok(Self(None));
        }
        if value.type_info().name() != "TEXT" {
            return <DateTime<Utc> as Decode<'r, Sqlite>>::decode(value).map(|v| Self(Some(v)));
        }
        parse(<&str as Decode<'r, Sqlite>>::decode(value)?).map(|v| Self(Some(v)))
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

/// Stored text as the instant it names.
fn parse(text: &str) -> Result<DateTime<Utc>, BoxDynError> {
    match parse_stored(text) {
        Some(parsed) => Ok(parsed),
        None => Ok(sqlx_text_fallback(text)
            .ok_or_else(|| format!("invalid datetime: {text}"))?
            .with_timezone(&Utc)),
    }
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

/// sqlx-sqlite 0.9.1's `decode_datetime_from_text` (MIT OR Apache-2.0,
/// copyright SQLx Contributors and LaunchBadge, LLC), verbatim but for its
/// comments (one credits Diesel's pattern list as its model): RFC 3339, then
/// SQLite's date layouts in the order its documentation lists them, each with
/// an offset and then as UTC. sqlx's `DateTime<Utc>` decoder reads a text
/// value through it and fails with `invalid datetime: <text>` on `None`.
/// Re-check this copy against that function whenever sqlx is upgraded.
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

    /// What both decoders make of `text`, stored as `TEXT`: the value, or the
    /// error's message.
    async fn both(pool: &sqlx::SqlitePool, text: &str) -> (String, String) {
        let ours: Result<DateTimeText, _> = sqlx::query_scalar("SELECT CAST(?1 AS TEXT)")
            .bind(text)
            .fetch_one(pool)
            .await;
        let sqlx: Result<DateTime<Utc>, _> = sqlx::query_scalar("SELECT CAST(?1 AS TEXT)")
            .bind(text)
            .fetch_one(pool)
            .await;
        (
            format!("{:?}", ours.map(|v| v.0.expect("not null"))),
            format!("{sqlx:?}"),
        )
    }

    /// The stored layout with every fraction length, the other layouts sqlx
    /// knows (with `T`, offsets, `Z`, no seconds), and values neither reads:
    /// each decodes to sqlx's value or fails with sqlx's error.
    #[tokio::test]
    async fn decodes_as_sqlx_does() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let cases = [
            "2026-12-20 19:44:26",
            "2026-12-20 19:44:26.9",
            "2026-12-20 19:44:26.93",
            "2026-12-20 19:44:26.933",
            "2026-12-20 19:44:26.9334",
            "2026-12-20 19:44:26.93343",
            "2026-12-20 19:44:26.933437",
            "2026-12-20 19:44:26.9334372",
            "2026-12-20 19:44:26.93343721",
            "2026-12-20 19:44:26.933437215",
            "2026-12-20 19:44:26.9334372159",
            "2026-12-20 19:44:26.",
            "0001-01-01 00:00:00",
            "9999-12-31 23:59:59.9999999",
            "2024-02-29 12:00:00",
            "2023-02-29 12:00:00",
            "2026-13-01 00:00:00",
            "2026-12-32 00:00:00",
            "2026-12-20 24:00:00",
            "2026-12-20 23:60:00",
            "2016-12-31 23:59:60",
            "2016-12-31 23:59:60.5",
            "2026-12-20T19:44:26.9334372",
            "2026-12-20T19:44:26Z",
            "2026-12-20 19:44:26Z",
            "2026-12-20 19:44:26.123+02:00",
            "2026-12-20T19:44:26-05:30",
            "2026-12-20 19:44",
            "2026-12-20 19:44Z",
            "2026-12-20 19:44+02:00",
            "2026-12-20 19:44:26.5Z",
            "2026-12-20 19:44:26.5-01:00",
            "2026-12-20T19:44",
            "2026-12-20T19:44Z",
            "2026-12-20T19:44+02:00",
            "2026-12-20T19:44:26.5",
            "2026-12-20T19:44:26.5Z",
            "2026-12-20T19:44:26.5+02:00",
            "2026-1-2 3:4:5",
            "+2026-12-20 19:44:26",
            "2026-12-20 19:44:26 ",
            " 2026-12-20 19:44:26",
            "2026-12-20  19:44:26",
            "２０２６-12-20 19:44:26",
            "2026-12-20",
            "",
            "yesterday",
        ];
        for text in cases {
            let (ours, sqlx) = both(&pool, text).await;
            assert_eq!(ours, sqlx, "{text:?}");
        }
        // Integers (Unix seconds) and reals (Julian days) go to sqlx as they
        // are, valid or not; text that is not UTF-8 fails as it does in sqlx.
        for sql in [
            "SELECT 1766259866",
            "SELECT 2461030.25",
            "SELECT 1766259866.25",
            "SELECT CAST(x'323032362d31322d3230ff' AS TEXT)",
        ] {
            let ours: Result<DateTimeText, _> = sqlx::query_scalar(sql).fetch_one(&pool).await;
            let sqlx: Result<DateTime<Utc>, _> = sqlx::query_scalar(sql).fetch_one(&pool).await;
            assert_eq!(
                format!("{:?}", ours.map(|v| v.0.expect("not null"))),
                format!("{sqlx:?}"),
                "{sql}"
            );
        }
        // A blob is refused by the type check before either decoder runs (the
        // message names the Rust type).
        let ours: Result<DateTimeText, _> =
            sqlx::query_scalar("SELECT x'00'").fetch_one(&pool).await;
        let sqlx: Result<DateTime<Utc>, _> =
            sqlx::query_scalar("SELECT x'00'").fetch_one(&pool).await;
        assert!(ours.is_err() && sqlx.is_err());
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

    /// Eight columns of one type: a row of `SELECT t, t, t, t, t, t, t, t`.
    type Eight<T> = (T, T, T, T, T, T, T, T);

    /// Times both decoders over the same 50,000 stored dates. Run by hand:
    /// `cargo test --release -p ferrofin-db --lib date_decode_speed -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "timing, by hand"]
    async fn date_decode_speed() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("memory db");
        sqlx::query(
            "CREATE TABLE d AS WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n \
             WHERE i < 49999) SELECT strftime('%Y-%m-%d %H:%M:%f', 1700000000 + i * 3607, \
             'unixepoch') || '1234' AS t FROM n",
        )
        .execute(&pool)
        .await
        .expect("table");
        // Eight date columns a row, as a BaseItems row has.
        let sql = "SELECT t, t, t, t, t, t, t, t FROM d";
        for _ in 0..3 {
            let start = std::time::Instant::now();
            let text: Vec<Eight<String>> =
                sqlx::query_as(sql).fetch_all(&pool).await.expect("text");
            let text_time = start.elapsed();
            let start = std::time::Instant::now();
            let sqlx: Vec<Eight<DateTime<Utc>>> =
                sqlx::query_as(sql).fetch_all(&pool).await.expect("sqlx");
            let sqlx_time = start.elapsed();
            let start = std::time::Instant::now();
            let ours: Vec<Eight<DateTimeText>> =
                sqlx::query_as(sql).fetch_all(&pool).await.expect("ours");
            let ours_time = start.elapsed();
            assert_eq!(text.len(), 50_000);
            assert!(
                ours.iter()
                    .zip(&sqlx)
                    .all(|(a, b)| a.0.0 == Some(b.0) && a.7.0 == Some(b.7))
            );
            println!(
                "400,000 dates: as String {text_time:?}, sqlx DateTime<Utc> {sqlx_time:?}, DateTimeText {ours_time:?}"
            );
        }
    }
}
