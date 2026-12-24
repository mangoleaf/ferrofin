//! Migration 0057 adds the Intro Skipper's segment provenance (`Source`) and
//! `FerrofinIntroSkipperTombstones`, the analysed segments a user deleted. On
//! a populated tier it keeps every segment as it was, with `Source` 0
//! (`Unknown`; `IsUserProvided` still says a user entered one), and the
//! previous version's reads and writes, which name no `Source`, keep working
//! beside it. The store over these tables is `ferrofin-core`'s
//! `intro_skipper_repository`.

use std::borrow::Cow;

use sqlx::migrate::Migrator;

const ITEM: &str = "0000000a-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

#[tokio::test]
async fn a_populated_tier_keeps_its_segments_and_the_previous_versions_queries() {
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
                .filter(|m| m.version < 57)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate!("./migrations")
    };
    before.run(&pool).await.expect("migrations before 0057");

    // The previous version's insert, as `update_timestamp` wrote it: a
    // user's intro and analysed credits.
    let previous_insert = r#"INSERT INTO "FerrofinIntroSkipperSegments"
        ("ItemId", "Type", "Start", "End", "IsUserProvided", "ConfigHash")
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)"#;
    for (mode, start, end, user, hash) in
        [(0, 0.0, 30.0, true, ""), (1, 1200.0, 1260.0, false, "h1")]
    {
        sqlx::query(previous_insert)
            .bind(ITEM)
            .bind(mode)
            .bind(start)
            .bind(end)
            .bind(user)
            .bind(hash)
            .execute(&pool)
            .await
            .expect("seed segment");
    }

    full.run(&pool).await.expect("migration 0057");

    let rows: Vec<(i64, i32, f64, f64, bool, i32, String)> = sqlx::query_as(
        r#"SELECT "Id", "Type", "Start", "End", "IsUserProvided", "Source", "ConfigHash"
           FROM "FerrofinIntroSkipperSegments" ORDER BY "Id""#,
    )
    .fetch_all(&pool)
    .await
    .expect("segments");
    assert_eq!(
        rows,
        [
            (1, 0, 0.0, 30.0, true, 0, String::new()),
            (2, 1, 1200.0, 1260.0, false, 0, "h1".to_owned()),
        ]
    );

    // The previous version, still running beside this one, writes and reads
    // without naming `Source`; its rows read as `Unknown`.
    sqlx::query(previous_insert)
        .bind(ITEM)
        .bind(3)
        .bind(0.0)
        .bind(20.0)
        .bind(false)
        .bind("h1")
        .execute(&pool)
        .await
        .expect("the previous version's insert");
    let previous_read: Vec<(String, i32, f64, f64, bool, String)> = sqlx::query_as(
        r#"SELECT "ItemId", "Type", "Start", "End", "IsUserProvided", "ConfigHash"
           FROM "FerrofinIntroSkipperSegments" WHERE "ItemId" = ?1"#,
    )
    .bind(ITEM)
    .fetch_all(&pool)
    .await
    .expect("the previous version's read");
    assert_eq!(previous_read.len(), 3);
    let source: i32 =
        sqlx::query_scalar(r#"SELECT "Source" FROM "FerrofinIntroSkipperSegments" WHERE "Id" = 3"#)
            .fetch_one(&pool)
            .await
            .expect("source");
    assert_eq!(source, 0);
}

/// The tombstone table: a segment's columns but `IsUserProvided`, keyed by
/// the segment's id, indexed by item and mode, and empty.
#[tokio::test]
async fn the_tombstone_table_has_its_shape() {
    let db = ferrofin_db::Database::connect_in_memory()
        .await
        .expect("database");
    db.run_migrations().await.expect("migrations");
    let columns: Vec<(String, String, bool, Option<String>, i64)> = sqlx::query_as(
        r#"SELECT "name", "type", "notnull", "dflt_value", "pk"
           FROM pragma_table_info('FerrofinIntroSkipperTombstones') ORDER BY "cid""#,
    )
    .fetch_all(db.sqlite_pool().expect("SQLite"))
    .await
    .expect("table info");
    let column = |name: &str, type_: &str, notnull: bool, default: Option<&str>, pk: i64| {
        (
            name.to_owned(),
            type_.to_owned(),
            notnull,
            default.map(str::to_owned),
            pk,
        )
    };
    assert_eq!(
        columns,
        [
            column("Id", "INTEGER", false, None, 1),
            column("ItemId", "TEXT", true, None, 0),
            column("Type", "INTEGER", true, None, 0),
            column("Start", "REAL", true, None, 0),
            column("End", "REAL", true, None, 0),
            column("Source", "INTEGER", true, Some("0"), 0),
            column("ConfigHash", "TEXT", true, Some("''"), 0),
        ]
    );
    let indexes: Vec<String> = sqlx::query_scalar(
        r#"SELECT "name" FROM pragma_index_list('FerrofinIntroSkipperTombstones')"#,
    )
    .fetch_all(db.sqlite_pool().expect("SQLite"))
    .await
    .expect("index list");
    assert_eq!(indexes, ["FerrofinIX_IntroSkipperTombstones_ItemId_Type"]);
    let tombstones: i64 =
        sqlx::query_scalar(r#"SELECT count(*) FROM "FerrofinIntroSkipperTombstones""#)
            .fetch_one(db.sqlite_pool().expect("SQLite"))
            .await
            .expect("count");
    assert_eq!(tombstones, 0);
}
