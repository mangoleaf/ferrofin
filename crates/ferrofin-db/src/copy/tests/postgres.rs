//! The copy against a real PostgreSQL server
//! ([`crate::test_support::postgres`]), on synthetic databases that hold rows
//! in every table.

use std::path::{Path, PathBuf};

use rstest::rstest;
use sqlx::AssertSqlSafe;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::super::*;
use crate::postgres::PostgresPools;
use crate::sql::{BindKind, BindValue};
use crate::test_support::postgres::{TestDatabase, TestServer};
use crate::{Database, JELLYFIN_GENERATIONS, repair_markers};

mod archive;
mod export;

const BUILD: &str = "v0.0.0-test";

/// How many rows [`fill`] adds to each table.
const ROWS: usize = 7;

/// A connection that writes to the file `path`, foreign keys off.
async fn write(path: &Path) -> SqliteConnection {
    crate::init_sqlite();
    SqliteConnectOptions::new()
        .filename(path)
        .foreign_keys(false)
        .connect()
        .await
        .expect("open")
}

/// Runs `statements` on the file `path`.
async fn alter(path: &Path, statements: &str) {
    let mut conn = write(path).await;
    sqlx::raw_sql(AssertSqlSafe(statements.to_owned()))
        .execute(&mut conn)
        .await
        .expect(statements);
    conn.close().await.expect("close");
}

/// Runs `statements` on the PostgreSQL database `settings` names.
async fn alter_postgres(settings: &PostgresSettings, statements: &str) {
    let mut conn = crate::postgres::connect_one(settings, "a test")
        .await
        .expect("connect");
    sqlx::raw_sql(AssertSqlSafe(statements.to_owned()))
        .execute(&mut conn)
        .await
        .expect(statements);
    conn.close().await.expect("close");
}

/// The number `query` returns on the PostgreSQL database `settings` names.
async fn number(settings: &PostgresSettings, query: &str) -> i64 {
    let mut conn = crate::postgres::connect_one(settings, "a test")
        .await
        .expect("connect");
    let number = Side::Postgres(&mut conn)
        .number(query.to_owned())
        .await
        .expect(query);
    conn.close().await.expect("close");
    number
}

/// How many tables the PostgreSQL database `settings` names has.
async fn tables_in(settings: &PostgresSettings) -> i64 {
    number(
        settings,
        "SELECT COUNT(*) FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public'",
    )
    .await
}

/// Every table of this build, as the copy sees them.
async fn all_tables(server: &TestServer) -> Vec<Table> {
    let db = server.migrated().await;
    let mut conn = crate::postgres::connect_one(&db.settings, "a test")
        .await
        .expect("connect");
    let shape = Side::Postgres(&mut conn).shape().await.expect("shape");
    let names = shape.into_keys().filter(|name| name != ADOPTION).collect();
    tables::read(&mut conn, &names).await.expect("tables")
}

/// The value of the row `at` in `column`: every kind of value the column takes,
/// the awkward ones among them, and no two alike where the column is in a key.
fn sample(table: &Table, column: &tables::Column, at: usize) -> BindValue<'static> {
    let id = i64::try_from(at).expect("small");
    match (column.kind, column.name.as_str()) {
        // Rows are not in the order of their keys, and there are gaps.
        (_, tables::SEQ) => BindValue::I64(1000 - 10 * id),
        (_, "Kind") if table.name == "FerrofinUserDataRetentionKeys" => {
            BindValue::Text(["identity", "mirror"][at % 2].into())
        }
        (BindKind::Bool, _) => BindValue::Bool(at % 2 == 1),
        (BindKind::I32, _) => BindValue::I32([i32::MAX, i32::MIN, 0, 3, 4, 5, 6][at % ROWS]),
        (BindKind::I64, _) if column.identity => BindValue::I64(5 * id + 3),
        (BindKind::I64, _) => {
            BindValue::I64([i64::MAX, i64::MIN, 0, 1 << 53 | 1, 4, 5, 6][at % ROWS])
        }
        (BindKind::F64, _) => BindValue::F64(
            [
                0.1,
                f64::MAX,
                f64::MIN_POSITIVE / 8.0,
                -1.0 / 3.0,
                f64::INFINITY,
                7.0,
                0.0,
            ][at % ROWS],
        ),
        (BindKind::Text, name) => BindValue::Text(
            format!("{at} {name} ’Zoë’ \"\\' 🎬\t\u{1}\r\n{{\"a\":\"\\u0000\"}}").into(),
        ),
        (BindKind::Bytes, _) => {
            BindValue::Bytes(vec![0, 255, b'"', u8::try_from(at).expect("small")].into())
        }
    }
}

/// Adds [`ROWS`] rows to every one of `tables` in the file `path`, each
/// reference to a row that is there. A row of a table that references itself
/// names the one that follows it.
async fn fill(path: &Path, tables: &[Table]) {
    let mut conn = write(path).await;
    for table in tables {
        let references: Vec<(String, String, String)> =
            sqlx::query_as(r#"SELECT "from", "table", "to" FROM pragma_foreign_key_list(?1)"#)
                .bind(&table.name)
                .fetch_all(&mut conn)
                .await
                .expect("foreign keys");
        let nullable: Vec<String> = sqlx::query_scalar(
            r#"SELECT name FROM pragma_table_info(?1) WHERE "notnull" = 0 AND pk = 0"#,
        )
        .bind(&table.name)
        .fetch_all(&mut conn)
        .await
        .expect("columns");
        let mut batch = Batch::default();
        for at in 0..ROWS {
            let mut row = Vec::new();
            for column in &table.columns {
                let reference = references.iter().find(|(from, ..)| *from == column.name);
                row.push(match reference {
                    Some((_, parent, _)) if *parent == table.name && at + 1 == ROWS => {
                        BindValue::Null(column.kind)
                    }
                    Some((_, parent, to)) => {
                        let parent = tables
                            .iter()
                            .find(|table| table.name == *parent)
                            .expect("the parent");
                        let key = parent
                            .columns
                            .iter()
                            .find(|column| column.name == *to)
                            .expect("the parent's key");
                        let own = usize::from(parent.name == table.name);
                        sample(parent, key, at + own)
                    }
                    None if at % 3 == 2 && nullable.contains(&column.name) => {
                        BindValue::Null(column.kind)
                    }
                    None => sample(table, column, at),
                });
            }
            batch.push(row);
        }
        let side = &mut Side::Sqlite(&mut conn);
        side.insert(table, &batch).await.expect(&table.name);
    }
    // A counter past the highest row, as deleting the last ones leaves it.
    sqlx::query("UPDATE sqlite_sequence SET seq = 1000 WHERE name = 'Permissions'")
        .execute(&mut conn)
        .await
        .expect("counter");
    conn.close().await.expect("close");
}

/// Marks the file `path` as [`BUILD`]'s start leaves it.
async fn start_on(path: &Path, statements: &str) {
    let mut statements = vec![statements.to_owned()];
    for (key, value) in [
        (crate::STARTED_KEY, BUILD),
        (repair_markers::REHOME_LOCAL_VERSIONS, "1"),
        (repair_markers::REDERIVE_ADOPTED_VERSIONS, "1"),
        (repair_markers::MISSING_ITEM_SWEEPS, "1"),
        (repair_markers::OWNER_ID_RELATIONSHIPS, "1"),
        (repair_markers::RATING_LEVELS, "1"),
    ] {
        statements.push(format!(
            r#"INSERT OR REPLACE INTO "FerrofinMeta" ("Key", "Value") VALUES ('{key}', '{value}');"#
        ));
    }
    alter(path, &statements.concat()).await;
}

/// A database Ferrofin created, with rows in every table, in `dir`, or the one
/// that is there already, brought up to date.
async fn native(dir: &Path, tables: &[Table]) -> PathBuf {
    let path = dir.join("ferrofin.db");
    let db = Database::connect(&format!("sqlite://{}", path.display()))
        .await
        .expect("create");
    db.run_migrations().await.expect("migrate");
    db.pool().close().await;
    db.writer().close().await;
    fill(&path, tables).await;
    start_on(&path, "").await;
    path
}

/// A database Ferrofin adopted from Jellyfin's `generation`, with rows in every
/// table, in `dir`.
async fn adopted(dir: &Path, tables: &[Table], generation: &str) -> PathBuf {
    let schema = match generation {
        "10.11.8" => include_str!("../../../tests/data/jellyfin-10.11.8-schema.sql"),
        "12.2.0" => include_str!("../../../tests/data/jellyfin-12.2-schema.sql"),
        other => panic!("no schema of {other}"),
    };
    let generation = JELLYFIN_GENERATIONS
        .iter()
        .find(|known| known.name == generation)
        .expect("a known generation");
    let ids = generation
        .migration_ids
        .iter()
        .chain(generation.additional_ids);
    let history: Vec<String> = ids
        .map(|id| format!(r#"INSERT INTO "__EFMigrationsHistory" VALUES ('{id}', '10.0.0');"#))
        .collect();
    let path = dir.join("jellyfin.db");
    let mut conn = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .connect()
        .await
        .expect("create");
    for statements in [schema, &history.concat(), "ANALYZE"] {
        sqlx::raw_sql(AssertSqlSafe(statements.to_owned()))
            .execute(&mut conn)
            .await
            .expect("Jellyfin's database");
    }
    conn.close().await.expect("close");
    let db = Database::connect(&format!("sqlite://{}", path.display()))
        .await
        .expect("adopt");
    db.run_migrations().await.expect("migrate");
    db.pool().close().await;
    db.writer().close().await;
    fill(&path, tables).await;
    start_on(
        &path,
        r#"UPDATE "FerrofinAdoption" SET "MembershipImportDone" = 1;"#,
    )
    .await;
    path
}

/// What the files `one` and `two` differ in, found by SQLite itself: tables,
/// and rows with their `rowid` and each value's storage class.
async fn differences(one: &Path, two: &Path, tables: &[Table]) -> Vec<String> {
    let mut conn = write(one).await;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "ATTACH '{}' AS other",
        two.display()
    )))
    .execute(&mut conn)
    .await
    .expect("attach");
    let mut side = Side::Sqlite(&mut conn);
    let mut differ = Vec::new();
    let names = |schema: &str| {
        format!(
            "SELECT name, 'table' FROM {schema}.sqlite_master
             WHERE type = 'table' AND name NOT GLOB 'sqlite_*' ORDER BY name"
        )
    };
    let (here, there) = (
        side.pairs(names("main")).await.expect("tables"),
        side.pairs(names("other")).await.expect("tables"),
    );
    if here != there {
        differ.push(format!("tables: {here:?} {there:?}"));
    }
    let bookkeeping = [ADOPTION, JELLYFIN_TABLES[0].0, JELLYFIN_TABLES[1].0];
    let extra = bookkeeping
        .into_iter()
        .filter(|name| here.iter().any(|(here, _)| here == name))
        .map(|name| (name.to_owned(), "*".to_owned()));
    let listed = tables.iter().map(|table| {
        let columns = table.list(|column| match column.name.as_str() {
            tables::SEQ => "rowid".to_owned(),
            name => format!(r#""{name}", typeof("{name}")"#),
        });
        (table.name.clone(), columns)
    });
    for (table, columns) in listed.chain(extra) {
        for (a, b) in [("main", "other"), ("other", "main")] {
            let rows = side
                .number(format!(
                    r#"SELECT COUNT(*) FROM (SELECT {columns} FROM {a}."{table}"
                       EXCEPT SELECT {columns} FROM {b}."{table}")"#
                ))
                .await
                .expect(&table);
            if rows > 0 {
                differ.push(format!("{table}: {rows} rows of {a} are not in {b}"));
            }
        }
    }
    differ
}

/// The whole message of the error `result` holds.
fn message<T: std::fmt::Debug>(result: Result<T>) -> String {
    result.expect_err("an error").to_string()
}

/// A scratch directory, all tables, and an empty database on the server; `None`
/// without a server.
async fn setup() -> Option<(TestServer, tempfile::TempDir, Vec<Table>, TestDatabase)> {
    let server = TestServer::from_env()?;
    let tables = all_tables(&server).await;
    let target = server.create("").await;
    Some((
        server,
        tempfile::tempdir().expect("tempdir"),
        tables,
        target,
    ))
}

// ---------------------------------------------------------------- the copy

/// Both ways, for a database Ferrofin made, for one that it made when it still
/// wrote ids in lower case, and for those it adopted: what comes
/// back is what went, row order and storage classes included, by SQLite's own
/// comparison.
#[rstest]
#[case::native(None, false)]
#[case::lower_case_ids(None, true)]
#[case::adopted_from_10_11(Some("10.11.8"), false)]
#[case::adopted_from_12(Some("12.2.0"), false)]
#[tokio::test]
async fn a_round_trip_gives_back_every_row(
    #[case] generation: Option<&str>,
    #[case] lower_case_ids: bool,
) {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    if lower_case_ids {
        let path = dir.path().join("ferrofin.db");
        database::tests::seed_pre_0007_database(&path).await;
    }
    let source = match generation {
        None => native(dir.path(), &tables).await,
        Some(generation) => adopted(dir.path(), &tables, generation).await,
    };
    if lower_case_ids {
        // Not what the migrations write into a new database: the next scan
        // would give every item another id.
        alter(
            &source,
            r#"UPDATE "FerrofinMeta" SET "Value" = 'legacy-lowercase' WHERE "Key" = 'item_id_derivation'"#,
        )
        .await;
    }
    let there = sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    let derived = r#"SELECT COUNT(*) FROM "FerrofinMeta" WHERE "Value" = 'legacy-lowercase'"#;
    assert_eq!(
        number(&target.settings, derived).await,
        i64::from(lower_case_ids),
        "the source's version of a seeded row wins"
    );
    make_search_index(&target).await;
    let empty: Vec<&String> = there
        .tables
        .iter()
        .filter(|(name, rows)| *rows == 0 && name != "__EFMigrationsLock")
        .map(|(name, _)| name)
        .collect();
    assert!(empty.is_empty(), "copied without rows: {empty:?}");
    assert_eq!(
        there.tables.len(),
        tables.len() + if generation.is_some() { 3 } else { 0 }
    );
    assert_eq!(
        (there.left_out.as_slice(), there.negative_zeros),
        (&[][..], 0)
    );
    assert_eq!(
        number(
            &target.settings,
            "SELECT COUNT(*) FROM pg_tables WHERE tablename LIKE '\\_\\_EF%'"
        )
        .await,
        if generation.is_some() { 2 } else { 0 },
        "Jellyfin's bookkeeping exists only where it did"
    );

    let returned = dir.path().join("returned.db");
    let back = postgres_to_sqlite(&target.settings, &returned, BUILD)
        .await
        .expect("to SQLite");
    assert_eq!(back, there, "the same tables and rows both ways");
    assert_eq!(
        differences(&source, &returned, &tables).await,
        Vec::<String>::new()
    );
    assert!(!with_suffix(&returned, ".partial").exists());

    // The result is a database this build opens as its own.
    let db = Database::connect(&format!("sqlite://{}", returned.display()))
        .await
        .expect("open the result");
    db.run_migrations().await.expect("nothing to migrate");
    db.pool().close().await;
    db.writer().close().await;
    assert_eq!(
        differences(&source, &returned, &tables).await,
        Vec::<String>::new()
    );
}

/// The guide's clean titles and genres, which only PostgreSQL has, are computed on
/// the way there and left out on the way back.
#[tokio::test]
async fn the_guides_clean_columns_are_computed() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    alter(
        &source,
        r#"UPDATE "FerrofinLiveTvPrograms" SET "Title" = 'Élan: Vital',
             "Genres" = CASE WHEN rowid % 2 = 0 THEN '["Sci-Fi","Émission"]' END"#,
    )
    .await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    let clean = r#"SELECT COUNT(*) FROM "FerrofinLiveTvPrograms"
                   WHERE "CleanTitle" = 'elan vital' AND "CleanGenres" "#;
    let with_genres = format!(r#"{clean} = '["sci fi","emission"]'"#);
    let without = format!("{clean} IS NULL");
    let counts = [
        number(&target.settings, &with_genres).await,
        number(&target.settings, &without).await,
    ];
    assert_eq!(counts, [3, 4], "of {ROWS} rows");

    let returned = dir.path().join("returned.db");
    postgres_to_sqlite(&target.settings, &returned, BUILD)
        .await
        .expect("to SQLite");
    assert_eq!(
        differences(&source, &returned, &tables).await,
        Vec::<String>::new()
    );
}

/// New rows continue after the copied ones on both databases, past a counter
/// that is ahead of its rows too.
#[tokio::test]
async fn new_rows_come_after_the_copied_ones() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    let permission = r#"INSERT INTO "Permissions" ("Kind", "RowVersion", "UserId", "Value")
                        SELECT 77, 0, "Id", true FROM "Users" WHERE "Id" LIKE '0 %' RETURNING "Id""#;
    let item = r#"INSERT INTO "BaseItems"
        ("Id", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries",
         "IsVirtualItem", "Type")
        VALUES ('new', false, false, false, false, false, false, false, 'T') RETURNING "#;
    assert_eq!(number(&target.settings, permission).await, 1001);
    let last = number(
        &target.settings,
        r#"SELECT MAX("FerrofinSeq") FROM "BaseItems""#,
    )
    .await;
    assert_eq!(last, 1000);
    assert_eq!(
        number(&target.settings, &format!(r#"{item} "FerrofinSeq""#)).await,
        1001
    );

    let returned = dir.path().join("returned.db");
    postgres_to_sqlite(&target.settings, &returned, BUILD)
        .await
        .expect("to SQLite");
    let mut conn = write(&returned).await;
    let mut side = Side::Sqlite(&mut conn);
    let permission = permission.replace("77", "78");
    assert_eq!(side.number(permission).await.expect("insert"), 1002);
    let item = format!("{item} rowid").replace("'new'", "'newer'");
    assert_eq!(side.number(item).await.expect("insert"), 1002);
}

/// What the write-ahead log of a stopped server still holds is copied.
#[tokio::test]
async fn the_write_ahead_log_is_copied() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    // As a killed server leaves it: the files copied while the log is open.
    let mut conn = write(&source).await;
    for statement in [
        "PRAGMA wal_autocheckpoint = 0",
        r#"INSERT INTO "FerrofinMeta" VALUES ('in the log', 'yes')"#,
    ] {
        sqlx::query(statement)
            .execute(&mut conn)
            .await
            .expect(statement);
    }
    let killed = dir.path().join("killed.db");
    for suffix in ["", "-wal"] {
        std::fs::copy(with_suffix(&source, suffix), with_suffix(&killed, suffix)).expect("copy");
    }
    conn.close().await.expect("close");
    let bytes = std::fs::read(&killed).expect("read");
    sqlite_to_postgres(&killed, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    assert_eq!(
        number(
            &target.settings,
            r#"SELECT COUNT(*) FROM "FerrofinMeta" WHERE "Key" = 'in the log'"#
        )
        .await,
        1
    );
    assert_eq!(std::fs::read(&killed).expect("read"), bytes, "the source");
}

/// SQLite has no -0.0, so it becomes 0.0 and is counted; NaN is refused.
#[tokio::test]
async fn negative_zero_is_counted_and_nan_is_refused() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    alter_postgres(
        &target.settings,
        r#"UPDATE "BaseItems" SET "LUFS" = '-0' WHERE "FerrofinSeq" IN (980, 970)"#,
    )
    .await;
    let returned = dir.path().join("returned.db");
    let report = postgres_to_sqlite(&target.settings, &returned, BUILD)
        .await
        .expect("to SQLite");
    assert_eq!(report.negative_zeros, 2);

    alter_postgres(
        &target.settings,
        r#"UPDATE "BaseItems" SET "LUFS" = 'NaN' WHERE "FerrofinSeq" = 970"#,
    )
    .await;
    let refused = dir.path().join("refused.db");
    let error = message(postgres_to_sqlite(&target.settings, &refused, BUILD).await);
    assert!(
        error.contains(
            "table BaseItems, column LUFS: NaN, which SQLite cannot store, 1 row, the first is \
             the row with Id \"3 Id "
        ),
        "{error}"
    );
    assert!(!refused.exists() && !with_suffix(&refused, ".partial").exists());
}

// ---------------------------------------------------------------- refusals

/// Every source the copy refuses, by what is wrong with it and what the message
/// says. The target stays without a single table, and a file that is refused is
/// not changed.
#[rstest]
#[case::earlier_release(
    None,
    "DELETE FROM _sqlx_migrations WHERE version = (SELECT MAX(version) FROM _sqlx_migrations)",
    "an earlier Ferrofin release last started on the database"
)]
#[case::newer_release(
    None,
    "UPDATE _sqlx_migrations SET version = 9999 WHERE version = (SELECT MAX(version) FROM _sqlx_migrations)",
    "the database was migrated by a newer Ferrofin release (migration 9999"
)]
#[case::other_build(
    None,
    r#"UPDATE "FerrofinMeta" SET "Value" = 'v9' WHERE "Key" = 'started_by'"#,
    "another Ferrofin build (v9) last started on the database"
)]
#[case::never_started(
    None,
    r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'started_by'"#,
    "records no start of this Ferrofin release (v0.0.0-test) that got through its start-time \
     conversions (one that fails warns in the server's log): start this release on the data \
     directory once"
)]
#[case::not_ferrofins(
    None,
    "DROP TABLE _sqlx_migrations",
    "the database is not a Ferrofin database (it has no _sqlx_migrations). If it is Jellyfin's, \
     start this release on the data directory once"
)]
#[case::without_a_repair_marker(
    Some("10.11.8"),
    r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'rating_levels_v122'"#,
    "lacks the proof that it did: MigrateRatingLevels (rating_levels_v122). A Ferrofin release \
     older than the repair doing it last started on it: start this release on the data directory once"
)]
#[case::membership_not_imported(
    Some("10.11.8"),
    r#"UPDATE "FerrofinAdoption" SET "MembershipImportDone" = 0"#,
    "MigrateLinkedChildren (the adoption's membership import)"
)]
#[case::dangling_reference(
    None,
    r#"UPDATE "UserData" SET "UserId" = 'nobody' WHERE rowid = 1"#,
    "the database fails its foreign-key check: 1 rows in UserData"
)]
#[case::nul_character(
    None,
    r#"UPDATE "BaseItems" SET "Name" = 'a' || char(0) || 'b' WHERE rowid IN (1000, 990)"#,
    "table BaseItems, column Name: text with a NUL character, which PostgreSQL cannot store, \
     2 rows, the first is the row with Id \"1 Id "
)]
#[case::no_boolean(
    None,
    r#"UPDATE "Users" SET "EnableAutoLogin" = 2 WHERE rowid = 1"#,
    "table Users, column EnableAutoLogin: a number other than 0 and 1, where a boolean belongs"
)]
#[case::past_32_bits(
    None,
    r#"UPDATE "UserData" SET "PlayCount" = 2147483648 WHERE rowid = 1"#,
    "table UserData, column PlayCount: a number outside the range of a 32-bit integer"
)]
#[case::text_as_number(
    None,
    r#"UPDATE "Users" SET "InternalId" = 'many' WHERE rowid = 1"#,
    "table Users, column InternalId: a value that is no whole number, where one belongs"
)]
#[case::bytes_as_text(
    None,
    r#"UPDATE "Users" SET "Password" = CAST(x'ff' AS TEXT) WHERE rowid = 1"#,
    "table Users, column Password: a value that is no UTF-8 text, where text belongs"
)]
#[case::a_table_of_a_plugin(
    None,
    r#"CREATE TABLE "Plugin" (a); INSERT INTO "Plugin" VALUES (1), (2)"#,
    r#"the copy would lose: the table "Plugin" (2 rows)"#
)]
#[case::a_column_of_a_plugin(
    None,
    r#"ALTER TABLE "Users" ADD COLUMN "Plugin" TEXT; UPDATE "Users" SET "Plugin" = 'x' WHERE rowid = 1"#,
    r#"the copy would lose: the column "Users"."Plugin" (1 row)"#
)]
#[case::a_missing_table(
    None,
    r#"DROP TABLE "FerrofinPluginOfferedItems""#,
    r#"the source lacks tables or columns of this release: "FerrofinPluginOfferedItems""#
)]
#[case::a_missing_column(
    None,
    r#"ALTER TABLE "FerrofinLiveTvPrograms" DROP COLUMN "Genres""#,
    r#"the source lacks tables or columns of this release: "FerrofinLiveTvPrograms"."Genres""#
)]
#[tokio::test]
async fn a_source_that_cannot_be_copied_is_refused(
    #[case] generation: Option<&str>,
    #[case] damage: &str,
    #[case] reason: &str,
) {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = match generation {
        None => native(dir.path(), &tables).await,
        Some(generation) => adopted(dir.path(), &tables, generation).await,
    };
    alter(&source, damage).await;
    let bytes = std::fs::read(&source).expect("read");
    let error = message(sqlite_to_postgres(&source, &target.settings, BUILD).await);
    assert!(
        error.starts_with("the copy is refused: ") && error.contains(reason),
        "{error}"
    );
    assert_eq!(tables_in(&target.settings).await, 0);
    assert_eq!(std::fs::read(&source).expect("read"), bytes, "the source");
}

/// The same checks hold for a PostgreSQL source, and no file is left.
#[rstest]
#[case::other_build(
    r#"UPDATE "FerrofinMeta" SET "Value" = 'v9' WHERE "Key" = 'started_by'"#,
    "another Ferrofin build (v9) last started on the database"
)]
#[case::without_a_repair_marker(
    r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'owner_id_relationships_v12'"#,
    "lacks the proof that it did: FixIncorrectOwnerIdRelationships (owner_id_relationships_v12)"
)]
#[case::a_table_of_someone_else(
    r#"CREATE TABLE "Other" (a xml); INSERT INTO "Other" VALUES (NULL)"#,
    r#"the copy would lose: the table "Other" (1 row)"#
)]
#[tokio::test]
async fn a_postgresql_source_that_cannot_be_copied_is_refused(
    #[case] damage: &str,
    #[case] reason: &str,
) {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = adopted(dir.path(), &tables, "10.11.8").await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    alter_postgres(&target.settings, damage).await;
    let returned = dir.path().join("returned.db");
    let error = message(postgres_to_sqlite(&target.settings, &returned, BUILD).await);
    assert!(
        error.starts_with("the copy is refused: ") && error.contains(reason),
        "{error}"
    );
    assert!(!returned.exists() && !with_suffix(&returned, ".partial").exists());
}

/// An unknown table or column that holds nothing is left out and named.
#[tokio::test]
async fn an_empty_table_of_a_plugin_is_named_and_left_out() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    alter(
        &source,
        r#"CREATE TABLE "Plugin" (a); ALTER TABLE "Users" ADD COLUMN "Plugin" TEXT"#,
    )
    .await;
    let report = sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    assert_eq!(
        report.left_out,
        [r#"the table "Plugin""#, r#"the column "Users"."Plugin""#]
    );
}

/// A target that holds anything keeps it: a table that is not Ferrofin's, or a
/// row in a migrated database.
#[tokio::test]
async fn a_target_that_is_not_empty_is_refused_and_kept() {
    let Some((server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    alter_postgres(&target.settings, "CREATE TABLE theirs (a int)").await;
    let error = message(sqlite_to_postgres(&source, &target.settings, BUILD).await);
    assert_eq!(
        error,
        "cannot use the PostgreSQL database: it holds 1 table(s) that Ferrofin did not create, `theirs` among them: name an \
         empty database in database.name (FERROFIN_DATABASE_NAME)"
    );
    assert_eq!(tables_in(&target.settings).await, 1);

    let used = server.migrated().await;
    alter_postgres(
        &used.settings,
        r#"INSERT INTO "FerrofinMeta" VALUES ('mine', 'kept')"#,
    )
    .await;
    let error = message(sqlite_to_postgres(&source, &used.settings, BUILD).await);
    assert_eq!(
        error,
        "the copy is refused: the target database is not empty: \"FerrofinMeta\" has 1 row; name \
         a new, empty database"
    );
    let rows = r#"SELECT COUNT(*) FROM "FerrofinMeta""#;
    assert_eq!(
        number(&used.settings, rows).await,
        2,
        "the seed and the row"
    );
    assert_eq!(
        number(&used.settings, r#"SELECT COUNT(*) FROM "Users""#).await,
        0
    );
}

/// A migrated database without rows of its own is empty, and a second copy into
/// it is refused.
#[tokio::test]
async fn a_migrated_database_is_a_target_once() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let target = server.migrated().await;
    make_search_index(&target).await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    assert_search_index(&target.settings).await;
    let error = message(sqlite_to_postgres(&source, &target.settings, BUILD).await);
    assert!(
        error.contains("the target database is not empty"),
        "{error}"
    );
}

/// Nothing that is at the target's place, or belongs to a file that was, is
/// replaced; what a killed copy left is.
#[tokio::test]
async fn a_database_file_is_never_replaced() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    let returned = dir.path().join("returned.db");
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let there = with_suffix(&returned, suffix);
        std::fs::write(&there, b"mine").expect("write");
        let error = message(postgres_to_sqlite(&target.settings, &returned, BUILD).await);
        assert!(
            error.contains("there is already a database at") && error.contains("Move it away"),
            "{error}"
        );
        assert_eq!(std::fs::read(&there).expect("read"), b"mine");
        std::fs::remove_file(&there).expect("remove");
    }
    let partial = with_suffix(&returned, ".partial");
    std::fs::write(&partial, b"half a database").expect("write");
    postgres_to_sqlite(&target.settings, &returned, BUILD)
        .await
        .expect("a killed copy is no obstacle");
    assert!(returned.exists() && !partial.exists());
}

// ---------------------------------------------------------------- in use

/// Stops `server`, and waits until PostgreSQL has ended its sessions.
async fn stop(server: PostgresPools, settings: &PostgresSettings) {
    server.close().await;
    let sessions = format!(
        "SELECT COUNT(*) FROM pg_stat_activity
         WHERE datname = current_database() AND application_name = '{SERVER_NAME}'"
    );
    while number(settings, &sessions).await > 0 {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Makes the index that no migration makes and a server's start does.
async fn make_search_index(database: &TestDatabase) {
    let server = database.connect().await;
    crate::postgres::search_index::build(&server.read.connect_options())
        .await
        .expect("the index");
    stop(server, &database.settings).await;
    assert_search_index(&database.settings).await;
}

async fn assert_search_index(settings: &PostgresSettings) {
    let whole = "SELECT COUNT(*) FROM pg_index AS i JOIN pg_opclass AS o ON o.oid = i.indclass[0]
                 WHERE i.indisvalid AND o.opcname = 'gin_trgm_ops'";
    assert_eq!(number(settings, whole).await, 1, "the index of a search");
}

/// A server on the PostgreSQL database, either side of the copy, or any program
/// that holds one of its tables, stops the copy.
#[tokio::test]
async fn a_database_in_use_is_refused() {
    let Some((server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let running = target.connect().await;
    let error = message(sqlite_to_postgres(&source, &target.settings, BUILD).await);
    assert!(error.contains("a Ferrofin server is running on"), "{error}");
    stop(running, &target.settings).await;
    assert_eq!(tables_in(&target.settings).await, 0);

    // A program that has a table open without calling itself Ferrofin.
    let target = server.migrated().await;
    let mut other = crate::postgres::connect_one(&target.settings, "psql")
        .await
        .expect("connect");
    sqlx::raw_sql(r#"BEGIN; UPDATE "FerrofinMeta" SET "Value" = 'x'"#)
        .execute(&mut other)
        .await
        .expect("write");
    let error = message(sqlite_to_postgres(&source, &target.settings, BUILD).await);
    assert!(
        error.contains("another program is using the PostgreSQL database"),
        "{error}"
    );
    sqlx::raw_sql("ROLLBACK")
        .execute(&mut other)
        .await
        .expect("end");

    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    let returned = dir.path().join("returned.db");
    let running = target.connect().await;
    let error = message(postgres_to_sqlite(&target.settings, &returned, BUILD).await);
    assert!(error.contains("a Ferrofin server is running on"), "{error}");
    stop(running, &target.settings).await;
    sqlx::raw_sql(r#"BEGIN; UPDATE "Users" SET "Username" = "Username""#)
        .execute(&mut other)
        .await
        .expect("write");
    let error = message(postgres_to_sqlite(&target.settings, &returned, BUILD).await);
    assert!(
        error.contains("another program is using the PostgreSQL database"),
        "{error}"
    );
    assert!(!returned.exists());
}

/// The way to the database `settings` name on which PostgreSQL never learns that a
/// client has gone, so that the session stays. Otherwise it stays for a moment.
async fn lingering(settings: &PostgresSettings) -> PostgresSettings {
    /// The last message of a client.
    const TERMINATE: &[u8] = b"X\0\0\0\x04";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let there = PostgresSettings {
        host: "127.0.0.1".to_owned(),
        port: Some(listener.local_addr().expect("address").port()),
        // The proxy reads the client's messages.
        ssl_mode: Some("disable"),
        ..settings.clone()
    };
    let upstream = (settings.host.clone(), settings.port.expect("set"));
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let server = tokio::net::TcpStream::connect(&upstream).await;
            let (mut from_server, mut to_server) = server.expect("connect").into_split();
            let (mut from_client, mut to_client) = client.into_split();
            tokio::spawn(async move { tokio::io::copy(&mut from_server, &mut to_client).await });
            tokio::spawn(async move {
                let mut buffer = vec![0; 1 << 16];
                while let Ok(read @ 1..) = from_client.read(&mut buffer).await {
                    if buffer[..read] == *TERMINATE {
                        break;
                    }
                    to_server.write_all(&buffer[..read]).await.expect("pass on");
                }
                std::future::pending::<()>().await;
                drop(to_server);
            });
        }
    });
    there
}

/// A refused copy is over when it says so, and the next one can start at once,
/// though PostgreSQL may not have ended the session of the first.
#[tokio::test]
async fn a_refused_copy_does_not_stop_the_next() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let target = server.migrated().await;
    let there = lingering(&target.settings).await;

    let running = target.connect().await;
    let error = message(sqlite_to_postgres(&source, &there, BUILD).await);
    assert!(error.contains("a Ferrofin server is running on"), "{error}");
    stop(running, &target.settings).await;
    // Refused once more, now in the middle of the transaction.
    let row = r#"INSERT INTO "FerrofinMeta" VALUES ('mine', 'kept')"#;
    alter_postgres(&target.settings, row).await;
    let error = message(sqlite_to_postgres(&source, &there, BUILD).await);
    assert!(error.contains("is not empty"), "{error}");
    let row = r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'mine'"#;
    alter_postgres(&target.settings, row).await;
    sqlite_to_postgres(&source, &there, BUILD)
        .await
        .expect("the next copy");

    let returned = dir.path().join("returned.db");
    let running = target.connect().await;
    let error = message(postgres_to_sqlite(&there, &returned, BUILD).await);
    assert!(error.contains("a Ferrofin server is running on"), "{error}");
    stop(running, &target.settings).await;
    postgres_to_sqlite(&there, &returned, BUILD)
        .await
        .expect("the next copy back");
}

/// Of two copies started at once on one empty database, one is whole and the
/// other is refused.
#[tokio::test]
async fn two_copies_at_once_do_not_mix() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let one = native(dir.path(), &tables).await;
    let two = dir.path().join("two.db");
    std::fs::copy(&one, &two).expect("copy");
    let (first, second) = tokio::join!(
        sqlite_to_postgres(&one, &target.settings, BUILD),
        sqlite_to_postgres(&two, &target.settings, BUILD)
    );
    let (won, lost) = match (first, second) {
        (Ok(won), Err(lost)) | (Err(lost), Ok(won)) => (won, lost.to_string()),
        both => panic!("one of them wins: {both:?}"),
    };
    assert!(
        lost.contains("another copy is using the PostgreSQL database"),
        "{lost}"
    );
    let users = number(&target.settings, r#"SELECT COUNT(*) FROM "Users""#).await;
    let copied = won.tables.iter().find(|(name, _)| name == "Users");
    assert_eq!(copied.map(|(_, rows)| *rows), Some(users.unsigned_abs()));
}

// ---------------------------------------------------------------- failures

/// Stops the copy into `target`, which has the tables already, in the middle
/// of `Users`, until the lock 42 is free, however long that takes.
const PAUSE: &str = r#"
    CREATE FUNCTION pause() RETURNS trigger LANGUAGE plpgsql SET lock_timeout = 0 AS $$
    BEGIN PERFORM pg_advisory_xact_lock(42); RETURN NEW; END $$;
    CREATE TRIGGER pause BEFORE INSERT ON "Users" FOR EACH ROW EXECUTE FUNCTION pause();"#;

/// A connection that holds the lock 42, once it has it.
async fn hold(settings: &PostgresSettings) -> PgConnection {
    let mut conn = crate::postgres::connect_one(settings, "a test")
        .await
        .expect("connect");
    sqlx::raw_sql("SELECT pg_advisory_lock(42)")
        .execute(&mut conn)
        .await
        .expect("lock");
    conn
}

/// Waits until a copy stands at [`PAUSE`].
async fn paused(conn: &mut PgConnection) {
    let mut waiting = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while waiting == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the copy never reached the pause"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
        waiting = Side::Postgres(conn)
            .number(
                "SELECT COUNT(*) FROM pg_locks
                 WHERE locktype = 'advisory' AND objid = 42 AND NOT granted
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())"
                    .to_owned(),
            )
            .await
            .expect("locks");
    }
}

/// The source is written to while it is copied, by something the copy could not
/// see before: the copy is not kept.
#[tokio::test]
async fn a_write_to_the_source_during_the_copy_is_noticed() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let target = server.migrated().await;
    alter_postgres(&target.settings, PAUSE).await;
    let mut pause = hold(&target.settings).await;
    let (copied, ()) = tokio::join!(
        sqlite_to_postgres(&source, &target.settings, BUILD),
        async {
            paused(&mut pause).await;
            alter(
                &source,
                r#"INSERT INTO "FerrofinMeta" VALUES ('late', 'x')"#,
            )
            .await;
            pause.close().await.expect("release");
        }
    );
    assert_eq!(
        message(copied),
        "the copy is refused: another program wrote to the source while it was copied; stop it, \
         then try again"
    );
    assert_eq!(
        number(&target.settings, r#"SELECT COUNT(*) FROM "Users""#).await,
        0
    );
}

/// The connection to the target is cut in the middle: the target is as empty as
/// before, and the next copy succeeds.
#[tokio::test]
async fn a_lost_connection_leaves_the_target_empty() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let target = server.migrated().await;
    alter_postgres(&target.settings, PAUSE).await;
    let mut pause = hold(&target.settings).await;
    let (copied, ()) = tokio::join!(
        sqlite_to_postgres(&source, &target.settings, BUILD),
        async {
            paused(&mut pause).await;
            let ended = Side::Postgres(&mut pause)
                .number(format!(
                    "SELECT COUNT(pg_terminate_backend(pid)) FROM pg_stat_activity
                     WHERE datname = current_database() AND application_name = '{APPLICATION}'"
                ))
                .await
                .expect("terminate");
            assert_eq!(ended, 1);
        }
    );
    let error = message(copied);
    assert!(
        error.starts_with("the copy failed at table Users"),
        "{error}"
    );
    let rows = r#"SELECT (SELECT COUNT(*) FROM "Users") + (SELECT COUNT(*) FROM "FerrofinMeta")"#;
    assert_eq!(number(&target.settings, rows).await, 1, "only the seed");
    pause.close().await.expect("release");
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("the next copy");
}

/// A server that starts while a copy fills its database waits at the migrations,
/// past the end of one try, and goes on with the whole copy.
#[tokio::test]
async fn a_server_that_starts_during_the_copy_waits_for_it() {
    // Longer than a server's migrations wait for a lock at a time.
    const HELD: Duration = Duration::from_secs(5);
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let target = server.migrated().await;
    alter_postgres(&target.settings, PAUSE).await;
    let mut pause = hold(&target.settings).await;
    let started = std::cell::Cell::new(false);
    let copying = sqlite_to_postgres(&source, &target.settings, BUILD);
    let starting = async {
        paused(&mut pause).await;
        let pools = target.connect().await;
        let releasing = async {
            tokio::time::sleep(HELD).await;
            assert!(!started.get(), "the server did not wait");
            pause.close().await.expect("release");
        };
        let migrating = async {
            let migrated = crate::postgres::schema::migrate(&pools.write).await;
            started.set(true);
            migrated
        };
        let ((), migrated) = tokio::join!(releasing, migrating);
        let users: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM "Users""#)
            .fetch_one(&pools.read)
            .await
            .expect("count");
        pools.close().await;
        migrated.map(|()| users)
    };
    let (copied, users) = tokio::join!(copying, starting);
    copied.expect("the copy");
    assert_eq!(
        users.expect("the server"),
        i64::try_from(ROWS).expect("small")
    );
}

/// A value too long for an index of PostgreSQL's: found before the copy, tried
/// all the same, and named by table, column and row when it is refused. An item's
/// path is of any length.
#[tokio::test(flavor = "current_thread")]
async fn a_value_too_long_for_an_index_is_named() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    // Random, so that it cannot be compressed to less.
    alter(
        &source,
        r#"UPDATE "ItemValues" SET "Value" = hex(randomblob(4000)) WHERE rowid = 2;
           UPDATE "BaseItems" SET "Path" = hex(randomblob(4000))
           WHERE "Id" = (SELECT MIN("Id") FROM "BaseItems")"#,
    )
    .await;
    let log = Log::default();
    let written = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || written.clone())
        .with_ansi(false)
        .finish();
    let error = {
        let _guard = tracing::subscriber::set_default(subscriber);
        message(sqlite_to_postgres(&source, &target.settings, BUILD).await)
    };
    let row = "the row with ItemValueId \"1 ItemValueId ";
    let warned = String::from_utf8(log.0.lock().expect("log").clone()).expect("UTF-8");
    assert!(
        warned.contains("a value may be too long for a PostgreSQL index")
            && warned.contains(&format!(
                "table=ItemValues column=Type, Value index=IX_ItemValues_Type_Value \
                 limit_bytes=2704 rows=1 first={row}"
            ))
            && !warned.contains("index=IX_BaseItems_Path"),
        "{warned}"
    );
    assert!(
        error.starts_with(&format!(
            "the copy failed at table ItemValues, column Type, Value, {row}"
        )) && error.contains("index row size"),
        "{error}"
    );
    assert_eq!(tables_in(&target.settings).await, 0);

    // One that compresses is warned about, and copied.
    alter(
        &source,
        r#"UPDATE "ItemValues" SET "Value" = replace(hex(zeroblob(4000)), '0', 'a') WHERE rowid = 2"#,
    )
    .await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("a long value that compresses");
}

/// A table larger than what goes to PostgreSQL at a time: every row arrives,
/// and the message for a row that does not still names the right one.
#[tokio::test]
async fn a_table_goes_in_more_than_one_batch() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    // One row fills most of a batch, so each batch has two; the last row but one
    // cannot be stored.
    alter(
        &source,
        r#"UPDATE "BaseItems" SET "Overview" = "Id" || replace(hex(zeroblob(350000)), '0', 'a');
           UPDATE "BaseItems" SET "Name" = hex(randomblob(4000)) WHERE rowid = 990"#,
    )
    .await;
    let error = message(sqlite_to_postgres(&source, &target.settings, BUILD).await);
    assert!(
        error.starts_with("the copy failed at table BaseItems, column ")
            && error.contains("the row with Id \"1 Id "),
        "{error}"
    );
    assert_eq!(tables_in(&target.settings).await, 0);

    alter(
        &source,
        r#"UPDATE "BaseItems" SET "Name" = 'short' WHERE rowid = 990"#,
    )
    .await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    let returned = dir.path().join("returned.db");
    postgres_to_sqlite(&target.settings, &returned, BUILD)
        .await
        .expect("to SQLite");
    assert_eq!(
        differences(&source, &returned, &tables).await,
        Vec::<String>::new()
    );
}

/// What a subscriber wrote.
#[derive(Debug, Clone, Default)]
struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------- the proof

/// A target that does not store what it is given: the copy says which table,
/// and keeps nothing.
#[tokio::test]
async fn a_target_that_changes_a_row_is_found_and_not_kept() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let target = server.migrated().await;
    alter_postgres(
        &target.settings,
        r#"CREATE FUNCTION change() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN NEW."Username" := lower(NEW."Username"); RETURN NEW; END $$;
           CREATE TRIGGER change BEFORE INSERT ON "Users" FOR EACH ROW EXECUTE FUNCTION change();"#,
    )
    .await;
    assert_eq!(
        message(sqlite_to_postgres(&source, &target.settings, BUILD).await),
        "the copy does not equal its source and was not kept: Users: 7 rows in the source, 7 in \
         the copy, with other content"
    );
    assert_eq!(
        number(&target.settings, r#"SELECT COUNT(*) FROM "Users""#).await,
        0
    );
}

/// The error for a copy in which `table`, and no other, holds other rows.
fn other_rows_in(table: &str) -> String {
    // The migrations add one item.
    let rows = ROWS + usize::from(table == "BaseItems");
    format!(
        "the copy does not equal its source and was not kept: {table}: {rows} rows in the source, \
         {rows} in the copy, with other content"
    )
}

/// The smallest changes to a finished copy, on either database, are each
/// reported for their table, and for no other.
#[tokio::test]
async fn the_proof_finds_every_kind_of_change() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    let mut file = open(&source).await.expect("open");
    let digests = survey(&mut Side::Sqlite(&mut file), &tables)
        .await
        .expect("survey")
        .digests;

    let changes = [
        (
            r#"UPDATE "Users" SET "Username" = 'x' WHERE "Id" LIKE '0 %'"#,
            "Users",
        ),
        // NULL to text that is empty, and back.
        (
            r#"UPDATE "Users" SET "Password" = '' WHERE "Password" IS NULL"#,
            "Users",
        ),
        (
            r#"UPDATE "Users" SET "Password" = NULL WHERE "Id" LIKE '0 %'"#,
            "Users",
        ),
        // The order of two rows, whose values stay.
        (
            r#"UPDATE "FerrofinPlaylistShares" SET "SEQ" = CASE "SEQ" WHEN 1000 THEN -1 ELSE -2 END
            WHERE "SEQ" IN (1000, 990);
            UPDATE "FerrofinPlaylistShares" SET "SEQ" = CASE "SEQ" WHEN -1 THEN 990 ELSE 1000 END
            WHERE "SEQ" < 0"#,
            "FerrofinPlaylistShares",
        ),
        // The last bit of a float.
        (
            r#"UPDATE "BaseItems" SET "LUFS" = 0.10000000000000002 WHERE "LUFS" = 0.1"#,
            "BaseItems",
        ),
    ];
    for (change, table) in changes {
        let mut conn = crate::postgres::connect_one(&target.settings, "a test")
            .await
            .expect("connect");
        let mut changing = conn.begin_with("BEGIN").await.expect("begin");
        let mut side = Side::Postgres(&mut changing);
        prove(&mut side, &tables, &digests).await.expect("equal");
        side.execute(change.replace("SEQ", "FerrofinSeq"))
            .await
            .expect(change);
        assert_eq!(
            message(prove(&mut side, &tables, &digests).await),
            other_rows_in(table),
            "{change}"
        );
        drop(changing);
    }

    let returned = dir.path().join("returned.db");
    postgres_to_sqlite(&target.settings, &returned, BUILD)
        .await
        .expect("to SQLite");
    // A number stored as text of the same digits, which SQLite allows in a
    // column without a numeric type.
    let as_text = r#"
        PRAGMA writable_schema = ON;
        UPDATE sqlite_master SET sql = replace(sql, '"InternalId" INTEGER', '"InternalId" TEXT')
        WHERE name = 'Users';
        PRAGMA writable_schema = RESET;
        UPDATE "Users" SET "InternalId" = "InternalId" WHERE "Id" LIKE '3 %'"#;
    for (change, table) in changes.into_iter().chain([(as_text, "Users")]) {
        let copy = dir.path().join("copy.db");
        std::fs::copy(&returned, &copy).expect("copy");
        let mut conn = write(&copy).await;
        let mut side = Side::Sqlite(&mut conn);
        prove(&mut side, &tables, &digests).await.expect("equal");
        side.execute(change.replace("\"SEQ\"", "rowid"))
            .await
            .expect(change);
        assert_eq!(
            message(prove(&mut side, &tables, &digests).await),
            other_rows_in(table),
            "{change}"
        );
        conn.close().await.expect("close");
        std::fs::remove_file(&copy).expect("remove");
    }

    // A row less.
    alter(&returned, r#"DELETE FROM "UserData" WHERE rowid = 1"#).await;
    let mut conn = open(&returned).await.expect("open");
    assert_eq!(
        message(prove(&mut Side::Sqlite(&mut conn), &tables, &digests).await),
        "the copy does not equal its source and was not kept: UserData: 7 rows in the source, 6 in \
         the copy"
    );
}
