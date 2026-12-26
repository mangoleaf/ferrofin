//! The SQL functions of the PostgreSQL schema answer as SQLite does.
//!
//! The expected values come from SQLite itself, or from the Rust function that
//! SQLite calls. Every comparison runs on two databases: one with the server's
//! own locale, and one that sorts by a language, as an operator's may.

use std::fmt::Write as _;

use ferrofin_db::postgres::schema;
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use ferrofin_util::string_extensions::{lower_invariant, upper_invariant};
use sqlx::postgres::PgPool;
use sqlx::{AssertSqlSafe, SqlitePool};

/// JSON documents: nested ones, `null`, empty text, text outside ASCII, lists,
/// numbers, escapes and white space.
const DOCUMENTS: &[&str] = &[
    "{}",
    "[]",
    "null",
    "true",
    "false",
    "1",
    r#""x""#,
    r#"{"a":null}"#,
    r#"{"a":"","b":"x"}"#,
    r#"{"a":"x","b":[1, 2.50, "é", null, true, {"k" : "v w"}]}"#,
    r#"{"a":{"b":{"c":1},"d":[ ]}, "e":""}"#,
    r#"{"a":"tab\t \u00e9 \" \\ /"}"#,
    r#"{"é":"ü","İ":1}"#,
    r#"{"a":"x\\u0000y","b":2}"#,
    r#"{"a":1.0,"b":0,"c":-5,"d":123456789012345678,"f":false}"#,
    r#"["A","b","_","é",null,"",5,5.5,true,[1,"x y"],{"a": 1}]"#,
    r#"["0","1","2","3","4","5","6","7","8","9","10","11"]"#,
    " { \"a\" : [ 1 , 2 ],\n\t\"b\" : \" two  spaces \" } ",
    r#"{"a.b":1,"a":{"b":2}}"#,
    r#"{"b":"a","k2":{"a":"b","n":{"x":1,"y":2}}}"#,
    r#"{"a":"\ud83d\ude00","b":"😀"}"#,
];

/// Paths that are there in some of [`DOCUMENTS`] and missing in others.
const PATHS: &[&str] = &[
    "$.a",
    "$.b",
    "$.c",
    "$.f",
    "$.é",
    r#"$."a.b""#,
    r#"$."a""#,
    "$.k2",
    "$.missing",
    "$[0]",
    "$[1]",
    "$[10]",
    "$[99]",
];

/// Text that is no JSON.
const NOT_JSON: &[&str] = &["", "{", "{a:1}", "{'a':1}", "[1,]", "01", "nan", "abc"];

/// SQLite, and the two PostgreSQL databases.
struct Both {
    sqlite: SqlitePool,
    postgres: [PgPool; 2],
    _databases: [TestDatabase; 2],
}

impl Both {
    /// `None` when there is no PostgreSQL server to test on.
    async fn open() -> Option<Self> {
        let server = TestServer::from_env()?;
        let by_language = server.migrated().await;
        let own_locale = server.create("").await;
        let pools = own_locale.connect().await;
        schema::migrate(&pools.write).await.expect("migrate");
        Some(Self {
            sqlite: SqlitePool::connect("sqlite::memory:")
                .await
                .expect("SQLite"),
            postgres: [pools.read, by_language.connect().await.read],
            _databases: [own_locale, by_language],
        })
    }

    /// SQLite's answer to `SELECT <sql>`, `Err` for any error.
    async fn sqlite(&self, sql: &str, args: &[&str]) -> Result<Option<String>, ()> {
        let mut query = sqlx::query_scalar(AssertSqlSafe(format!("SELECT CAST({sql} AS TEXT)")));
        for arg in args {
            query = query.bind(*arg);
        }
        query.fetch_one(&self.sqlite).await.map_err(|_| ())
    }

    /// Asserts that PostgreSQL's `SELECT <postgres>` gives `expected`.
    async fn answers(&self, expected: &Result<Option<String>, ()>, postgres: &str, args: &[&str]) {
        for pool in &self.postgres {
            let mut query = sqlx::query_scalar(AssertSqlSafe(format!("SELECT ({postgres})::text")));
            for arg in args {
                query = query.bind(*arg);
            }
            let answer: Result<Option<String>, sqlx::Error> = query.fetch_one(pool).await;
            match (&answer, expected) {
                (Ok(answer), Ok(expected)) => assert_eq!(answer, expected, "{postgres} {args:?}"),
                // Refused, not unknown.
                (Err(sqlx::Error::Database(error)), Err(()))
                    if error.code().as_deref() != Some("42883") => {}
                _ => panic!("{postgres} {args:?}: {answer:?}, SQLite {expected:?}"),
            }
        }
    }

    /// Asserts that the two calls give the same answer.
    async fn agree(&self, sqlite: &str, postgres: &str, args: &[&str]) {
        let expected = self.sqlite(sqlite, args).await;
        self.answers(&expected, postgres, args).await;
    }
}

#[tokio::test]
async fn json_and_json_valid_read_the_same_documents() {
    let Some(both) = Both::open().await else {
        return;
    };
    let valid = "ferrofin_json_valid($1)::int";
    for doc in DOCUMENTS {
        both.agree("json_valid(?1)", valid, &[doc]).await;
        both.agree("json(?1)", "ferrofin_json($1::text)", &[doc])
            .await;
        both.agree("json_type(?1)", "ferrofin_json_type($1::text)", &[doc])
            .await;
    }
    // SQLite's `json` also reads JSON5 (`{a:1}`), which its `json_valid` refuses:
    // the statements ask that first.
    for doc in NOT_JSON {
        both.agree("json_valid(?1)", valid, &[doc]).await;
        for refused in ["ferrofin_json($1::text)", "ferrofin_json_type($1::text)"] {
            both.answers(&Err(()), refused, &[doc]).await;
        }
    }
}

#[tokio::test]
async fn a_path_finds_the_same_value() {
    let Some(both) = Both::open().await else {
        return;
    };
    for doc in DOCUMENTS {
        for path in PATHS {
            for (sqlite, postgres) in [
                ("json_extract(?1, ?2)", "ferrofin_json_extract($1, $2)"),
                ("json_type(?1, ?2)", "ferrofin_json_type($1, $2)"),
                ("?1 -> ?2", "$1::text -> $2"),
            ] {
                both.agree(sqlite, postgres, &[doc, path]).await;
            }
        }
    }
    // A path no statement uses is refused rather than answered differently.
    for path in ["$", "$.a.b", "$.a[0]", "$[#-1]", "a"] {
        both.answers(&Err(()), "ferrofin_json_extract($1, $2)", &["{}", path])
            .await;
    }
}

/// PostgreSQL text cannot hold U+0000, so a string that has it reads with U+FFFD in
/// its place. A list or an object read as JSON text keeps the escape.
#[tokio::test]
async fn an_escaped_nul_reads_as_the_replacement_character() {
    let Some(both) = Both::open().await else {
        return;
    };
    let doc = r#"{"a":"no","b":"has \u0000 nul","c":{"d":"\u0000"}}"#;
    for path in ["$.a", "$.missing", "$.c"] {
        both.agree(
            "json_extract(?1, ?2)",
            "ferrofin_json_extract($1, $2)",
            &[doc, path],
        )
        .await;
    }
    // One to five backslashes: an odd number ends in the escape of the NUL.
    let list = r#"["a","a\u0000","\u0000a","\u0000\u0000","a\\u0000","a\\\u0000","a\\\\u0000","a\\\\\u0000",["\u0000"]]"#;
    for (sqlite, postgres, doc) in [
        (
            "json_extract(?1, '$.b')",
            "ferrofin_json_extract($1, '$.b')",
            doc,
        ),
        (
            "(SELECT group_concat(value, '|') FROM json_each(?1))",
            "SELECT string_agg(value, '|' ORDER BY key) FROM ferrofin_json_each($1::text)",
            list,
        ),
    ] {
        let answer = both.sqlite(sqlite, &[doc]).await.expect("SQLite reads it");
        let expected = answer.map(|text| text.replace('\0', "\u{FFFD}"));
        both.answers(&Ok(expected), postgres, &[doc]).await;
    }
    // Taken apart, an object with one is refused.
    both.answers(
        &Err(()),
        "SELECT count(*) FROM ferrofin_json_each($1::text)",
        &[doc],
    )
    .await;
    both.agree(
        "json_patch(?1, ?2)",
        "ferrofin_json_patch($1, $2::json)",
        &[doc, r#"{"a":"x\u0000","c":{"e":1}}"#],
    )
    .await;
    both.agree(
        "json_set(?1, '$.a', ?2)",
        "ferrofin_json_set($1, '$.a', $2)",
        &[doc, "x"],
    )
    .await;
}

/// The rows in the order of their value: by its bytes, whatever the database's
/// language sorts first. A list's `key` is padded, so it sorts as its number.
#[tokio::test]
async fn json_each_lists_the_same_rows() {
    let Some(both) = Both::open().await else {
        return;
    };
    let lists = DOCUMENTS
        .iter()
        .filter(|doc| doc.trim_start().starts_with(['[', '{']));
    for doc in lists {
        for order in ["value, key", "key"] {
            both.agree(
                &format!(
                    "(SELECT group_concat(key || '=' || coalesce(value, 'NULL'), '|') FROM (
                        SELECT CASE typeof(key) WHEN 'integer' THEN printf('%010d', key)
                               ELSE key END AS key, CAST(value AS TEXT) AS value
                        FROM json_each(?1) ORDER BY {order}))"
                ),
                &format!(
                    "SELECT string_agg(key || '=' || coalesce(value, 'NULL'), '|') FROM (
                        SELECT key, value FROM ferrofin_json_each($1::text)
                        ORDER BY {}) AS e",
                    order.replace("value", "value NULLS FIRST")
                ),
                &[doc],
            )
            .await;
        }
    }
    both.answers(
        &Err(()),
        "SELECT count(*) FROM ferrofin_json_each($1::text)",
        &["{"],
    )
    .await;
}

#[tokio::test]
async fn json_patch_and_json_set_write_the_same_document() {
    let Some(both) = Both::open().await else {
        return;
    };
    for doc in DOCUMENTS {
        for patch in DOCUMENTS {
            both.agree(
                "json_patch(?1, ?2)",
                "ferrofin_json_patch($1, $2::json)",
                &[doc, patch],
            )
            .await;
        }
        for path in ["$.a", "$.new", "$.é"] {
            for (sqlite, postgres) in [
                ("json(?3)", "$3::json"),
                ("?3", "$3::text"),
                ("length(?3)", "length($3)"),
                ("nullif(?3, ?3)", "nullif($3, $3)"),
            ] {
                both.agree(
                    &format!("json_set(?1, ?2, {sqlite})"),
                    &format!("ferrofin_json_set($1, $2, {postgres})"),
                    &[doc, path, r#"{"z" : [1, "é \" "]}"#],
                )
                .await;
            }
        }
    }
}

#[tokio::test]
async fn json_group_array_builds_the_same_list() {
    let Some(both) = Both::open().await else {
        return;
    };
    for (doc, distinct) in [
        ("[]", ""),
        (r#"["b","a","b","é \" ","",null]"#, ""),
        (r#"["b","a","b","B",""]"#, "DISTINCT "),
    ] {
        both.agree(
            &format!(
                "(SELECT json_group_array({distinct}value) FROM (
                    SELECT value FROM json_each(?1) ORDER BY value))"
            ),
            &format!(
                "SELECT ferrofin_json_group_array({distinct}value) FROM (
                    SELECT value FROM ferrofin_json_each($1::text) ORDER BY value NULLS FIRST)"
            ),
            &[doc],
        )
        .await;
    }
}

/// To the last bit, because the statements compare two of them.
#[tokio::test]
async fn julianday_gives_the_same_number() {
    let Some(both) = Both::open().await else {
        return;
    };
    let mut moments: Vec<String> = [
        "2026-08-11 17:46:47.7539647",
        "2026-08-11 17:46:47",
        "2026-08-11 17:46:47.9996",
        "2026-08-11 17:46:47.9999999",
        "2026-08-11 17:46:47.0004999",
        "2026-08-11 17:46:47.0005",
        "2026-08-11T17:46:47Z",
        "2026-08-11 17:46:47+02:00",
        "2026-08-11 17:46:47.5-07:30",
        "2026-08-11 17:46",
        "2026-08-11",
        "0001-01-01 00:00:00",
        "9999-12-31 23:59:59.9999999",
        "2024-02-29 00:00:00",
        "2023-02-29 00:00:00",
        "2026-13-01",
        "2026-01-00",
        "2026-08-11 24:01:00",
        "2026-08-11 17:60:00",
        "2026-08-11 17:46:47.",
        "",
        "yesterday",
    ]
    .map(str::to_owned)
    .to_vec();
    // Days and fractions spread over the calendar.
    for i in 0..500_u32 {
        moments.push(format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:07}",
            1 + i * 19 % 9999,
            1 + i % 12,
            1 + i % 28,
            i % 24,
            i * 7 % 60,
            i * 11 % 60,
            i * 1_234_567 % 10_000_000
        ));
    }
    for moment in &moments {
        let expected: Option<f64> = sqlx::query_scalar("SELECT julianday(?1)")
            .bind(moment)
            .fetch_one(&both.sqlite)
            .await
            .expect("SQLite's julianday");
        for pool in &both.postgres {
            let day: Option<f64> = sqlx::query_scalar("SELECT ferrofin_julianday($1)")
                .bind(moment)
                .fetch_one(pool)
                .await
                .expect("ferrofin_julianday");
            assert_eq!(
                day.map(f64::to_bits),
                expected.map(f64::to_bits),
                "{moment:?}: {day:?}, SQLite {expected:?}"
            );
        }
    }
}

#[tokio::test]
async fn printf_and_typeof_give_the_same_text() {
    let Some(both) = Both::open().await else {
        return;
    };
    for number in ["0", "7", "1999", "12345", "NULL"] {
        both.agree(
            &format!("printf('%04d-01-01 00:00:00', {number})"),
            &format!("ferrofin_printf('%04d-01-01 00:00:00', {number})"),
            &[],
        )
        .await;
    }
    for format in ["%d", "%5d", "%04d %04d", "none"] {
        both.answers(&Err(()), "ferrofin_printf($1, 1)", &[format])
            .await;
    }
    for (sqlite, postgres) in [
        ("1", "1::bigint"),
        ("1", "1::int"),
        ("1", "true"),
        ("1.5", "1.5::double precision"),
        ("'x'", "'x'::text"),
        ("x'00'", r"'\x00'::bytea"),
        ("NULL", "NULL::text"),
    ] {
        both.agree(
            &format!("typeof({sqlite})"),
            &format!("ferrofin_typeof({postgres})"),
            &[],
        )
        .await;
    }
}

#[tokio::test]
async fn random_draws_from_the_whole_range() {
    let Some(both) = Both::open().await else {
        return;
    };
    let (distinct, least, greatest): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT r), min(r), max(r)
         FROM (SELECT ferrofin_random() AS r FROM generate_series(1, 1000)) AS draws",
    )
    .fetch_one(&both.postgres[0])
    .await
    .expect("ferrofin_random");
    // A draw outside the outer eighths a thousand times over does not happen.
    assert!(distinct == 1000 && least < i64::MIN / 4 * 3 && greatest > i64::MAX / 4 * 3);
}

/// The characters PostgreSQL 17 (Unicode 15.1) leaves alone and Rust maps,
/// because a later Unicode version gave them a case pair. PostgreSQL 19 maps
/// them all. No name in a library is known to use one.
const CASE_PAIRS_AFTER_UNICODE_15: [std::ops::RangeInclusive<u32>; 10] = [
    0x19B..=0x19B,
    0x264..=0x264,
    0x1C89..=0x1C8A,
    0xA7CB..=0xA7CF,
    0xA7D2..=0xA7D5,
    0xA7DA..=0xA7DC,
    0x10D50..=0x10D65,
    0x10D70..=0x10D85,
    0x16EA0..=0x16EB8,
    0x16EBB..=0x16ED3,
];

#[tokio::test]
async fn every_character_has_rusts_case() {
    let Some(both) = Both::open().await else {
        return;
    };
    // PostgreSQL text cannot hold U+0000.
    let scalars: Vec<char> = ('\u{1}'..=char::MAX).collect();
    for (function, rust) in [
        (
            "ferrofin_lower_invariant",
            lower_invariant as fn(&str) -> String,
        ),
        ("ferrofin_upper_invariant", upper_invariant),
    ] {
        for pool in &both.postgres {
            // One character at a time, joined for the way back.
            let cased: String = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT string_agg({function}(chr(c)), '' ORDER BY c)
                 FROM generate_series(1, 1114111) AS c WHERE c NOT BETWEEN 55296 AND 57343"
            )))
            .fetch_one(pool)
            .await
            .expect("case every character");
            let mut answers = cased.chars();
            let mut other = String::new();
            for scalar in &scalars {
                let answer = answers.next().expect("one character for each");
                let expected = rust(scalar.encode_utf8(&mut [0; 4]));
                let known = CASE_PAIRS_AFTER_UNICODE_15
                    .iter()
                    .any(|range| range.contains(&u32::from(*scalar)));
                if !known && !expected.chars().eq([answer]) {
                    let _ = write!(other, " U+{:04X}", u32::from(*scalar));
                }
            }
            assert_eq!(answers.next(), None, "one character for each");
            assert!(other.is_empty(), "{function} differs from Rust for{other}");
        }
    }
    // The two that `pg_c_utf8` alone would turn into an ASCII letter, and words.
    for text in ["İ", "ı", "İstanbul IĞDIR ıiİI", "ΟΔΟΣ", "Straße ŉ", ""] {
        both.answers(
            &Ok(Some(lower_invariant(text))),
            "ferrofin_lower_invariant($1)",
            &[text],
        )
        .await;
        both.answers(
            &Ok(Some(upper_invariant(text))),
            "ferrofin_upper_invariant($1)",
            &[text],
        )
        .await;
    }
    for text in ["İ", "ı"] {
        assert_eq!(lower_invariant(text), text);
        assert_eq!(upper_invariant(text), text);
    }
}
