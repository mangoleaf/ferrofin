//! Migration 0061 adds Intro Skipper's projection journal,
//! `FerrofinIntroSkipperProjectionQueue` and
//! `FerrofinIntroSkipperProjectionOperations`. It only adds them: a populated
//! tier keeps its rows, the journal starts empty, and the previous version's
//! writes, which never name the journal, keep working beside it. The store
//! over these tables is `ferrofin-core`'s `intro_skipper_repository`.

use std::borrow::Cow;

use sqlx::migrate::Migrator;

const ITEM: &str = "0000000a-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

#[tokio::test]
async fn the_journal_is_added_empty_beside_a_populated_tier() {
    // `Database` registers the SQL functions earlier migrations call.
    let db = ferrofin_db::Database::connect_in_memory()
        .await
        .expect("database");
    let pool = db.sqlite_pool().expect("SQLite").clone();
    let full = sqlx::migrate!("./migrations");
    let before = Migrator {
        migrations: Cow::Owned(
            full.migrations
                .iter()
                .filter(|m| m.version < 61)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate!("./migrations")
    };
    before.run(&pool).await.expect("migrations before 0061");
    // The previous version's segment insert.
    let previous_insert = r#"INSERT INTO "FerrofinIntroSkipperSegments"
        ("ItemId", "Type", "Start", "End", "IsUserProvided", "Source", "ConfigHash")
        VALUES (?1, 0, 0.0, 30.0, 1, 5, '')"#;
    sqlx::query(previous_insert)
        .bind(ITEM)
        .execute(&pool)
        .await
        .expect("seed segment");

    full.run(&pool).await.expect("migration 0061");

    let segments: i64 =
        sqlx::query_scalar(r#"SELECT count(*) FROM "FerrofinIntroSkipperSegments""#)
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(segments, 1);
    for (table, columns, index) in [
        (
            "FerrofinIntroSkipperProjectionQueue",
            vec![
                ("ItemId", "TEXT", 1, 1),
                ("Version", "INTEGER", 1, 0),
                ("AttemptCount", "INTEGER", 1, 0),
                ("NextAttemptAt", "INTEGER", 0, 0),
                ("Failure", "TEXT", 0, 0),
            ],
            "FerrofinIX_IntroSkipperProjectionQueue_NextAttemptAt",
        ),
        (
            "FerrofinIntroSkipperProjectionOperations",
            vec![
                ("Id", "INTEGER", 0, 1),
                ("ItemId", "TEXT", 1, 0),
                ("SegmentId", "TEXT", 1, 0),
                ("Type", "INTEGER", 1, 0),
                ("StartTicks", "INTEGER", 1, 0),
                ("EndTicks", "INTEGER", 1, 0),
            ],
            "FerrofinIX_IntroSkipperProjectionOperations_ItemId",
        ),
    ] {
        let shape: Vec<(String, String, i32, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            r#"SELECT "name", "type", "notnull", "pk" FROM pragma_table_info('{table}') ORDER BY "cid""#
        )))
        .fetch_all(&pool)
        .await
        .expect("table info");
        let want: Vec<(String, String, i32, i32)> = columns
            .into_iter()
            .map(|(name, kind, not_null, pk)| (name.to_owned(), kind.to_owned(), not_null, pk))
            .collect();
        assert_eq!(shape, want, "{table}");
        let indexes: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            r#"SELECT "name" FROM pragma_index_list('{table}') WHERE "origin" = 'c'"#
        )))
        .fetch_all(&pool)
        .await
        .expect("indexes");
        assert_eq!(indexes, [index], "{table}");
        let rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            r#"SELECT count(*) FROM "{table}""#
        )))
        .fetch_one(&pool)
        .await
        .expect("count");
        assert_eq!(rows, 0, "{table}");
    }

    // The previous version keeps writing beside it, and journals nothing.
    sqlx::query(previous_insert)
        .bind("0000000b-bbbb-bbbb-bbbb-bbbbbbbbbbbb")
        .execute(&pool)
        .await
        .expect("previous version's insert");
    let queued: i64 =
        sqlx::query_scalar(r#"SELECT count(*) FROM "FerrofinIntroSkipperProjectionQueue""#)
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(queued, 0);
}
