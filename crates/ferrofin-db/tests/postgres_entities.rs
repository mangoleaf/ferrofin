//! Every table with an entity struct gives the same struct back on PostgreSQL
//! as on SQLite, for the same row.
//!
//! Two rows a table, written from the table's own columns: one with every column
//! filled, one with NULL wherever the column takes it. sqlx decodes an `i64`
//! from BIGINT only, an `i32` from INTEGER only and a `bool` from BOOLEAN only,
//! so a column of another type than its field fails here.

use std::fmt::Debug;

use chrono::{DateTime, Timelike as _, Utc};
use ferrofin_db::entities::{
    activity, base_items as items, display_preferences as display, playback, security, users,
};
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use sqlx::postgres::{PgPool, PgRow};
use sqlx::sqlite::SqliteRow;
use sqlx::{AssertSqlSafe, FromRow, SqlitePool};

/// A stored date, to the 100 ns Jellyfin keeps.
const MOMENT: &str = "2026-08-11 17:46:47.7539647";

struct Both {
    postgres: PgPool,
    sqlite: SqlitePool,
    /// The tables compared so far.
    done: Vec<&'static str>,
    _database: TestDatabase,
}

/// A value to write, by the column's type on PostgreSQL.
enum Value {
    Null(&'static str),
    Bigint(i64),
    Integer(i32),
    Boolean(bool),
    Double(f64),
    Bytes(Vec<u8>),
    Text(String),
}

macro_rules! bind {
    ($query:expr, $value:expr) => {
        match $value {
            Value::Null("bigint") => $query.bind(None::<i64>),
            Value::Null("integer") => $query.bind(None::<i32>),
            Value::Null("boolean") => $query.bind(None::<bool>),
            Value::Null("double precision") => $query.bind(None::<f64>),
            Value::Null("bytea") => $query.bind(None::<Vec<u8>>),
            Value::Null(_) => $query.bind(None::<String>),
            Value::Bigint(value) => $query.bind(*value),
            Value::Integer(value) => $query.bind(*value),
            Value::Boolean(value) => $query.bind(*value),
            Value::Double(value) => $query.bind(*value),
            Value::Bytes(value) => $query.bind(value.clone()),
            Value::Text(value) => $query.bind(value.clone()),
        }
    };
}

impl Both {
    /// The columns of `table` with a value for each, no two alike.
    async fn row(&self, table: &str, sparse: bool) -> Vec<(String, Value)> {
        let columns: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT attname::text, format_type(atttypid, atttypmod), attnotnull
             FROM pg_attribute
             WHERE attrelid = $1::regclass AND attnum > 0 AND attname <> 'FerrofinSeq'
             ORDER BY attnum",
        )
        .bind(format!("\"{table}\""))
        .fetch_all(&self.postgres)
        .await
        .expect("columns");
        (1_i32..)
            .zip(columns)
            .map(|(n, (name, kind, not_null))| {
                let kind = match kind.as_str() {
                    "bigint" => "bigint",
                    "integer" => "integer",
                    "boolean" => "boolean",
                    "double precision" => "double precision",
                    "bytea" => "bytea",
                    "text" => "text",
                    other => panic!("{table}.{name} is {other}"),
                };
                let value = match kind {
                    _ if sparse && !not_null => Value::Null(kind),
                    "bigint" => Value::Bigint(5_000_000_000 + i64::from(n)),
                    "integer" => Value::Integer(-n),
                    "boolean" => Value::Boolean(!sparse),
                    "double precision" => Value::Double(f64::from(n) + 0.1),
                    "bytea" => Value::Bytes(vec![0, 0xff, u8::try_from(n).expect("a byte")]),
                    _ if name.contains("Date") || name == "LastModified" => {
                        Value::Text(MOMENT.to_owned())
                    }
                    _ => Value::Text(format!("Zoë – 東京 {n}")),
                };
                (name, value)
            })
            .collect()
    }

    /// Writes both rows of `table` to both databases and compares what each
    /// reads through `T`. Returns the struct of the filled row.
    async fn compare<T>(&mut self, table: &'static str) -> T
    where
        T: for<'r> FromRow<'r, PgRow> + for<'r> FromRow<'r, SqliteRow>,
        T: PartialEq + Debug + Send + Unpin,
    {
        self.done.push(table);
        let select = format!("SELECT * FROM \"{table}\"");
        let clear = format!("DELETE FROM \"{table}\"");
        let mut filled = None;
        for sparse in [true, false] {
            let row = self.row(table, sparse).await;
            let names: Vec<String> = row.iter().map(|(name, _)| format!("\"{name}\"")).collect();
            let places: Vec<String> = (1..=row.len()).map(|n| format!("${n}")).collect();
            let insert = format!(
                "INSERT INTO \"{table}\" ({}) VALUES ({})",
                names.join(", "),
                places.join(", ")
            );

            // Rolled back with the rows it refers to still missing.
            let mut tx = self.postgres.begin().await.expect("begin");
            for sql in ["SET CONSTRAINTS ALL DEFERRED", &clear] {
                sqlx::query(AssertSqlSafe(sql))
                    .execute(&mut *tx)
                    .await
                    .expect(table);
            }
            let mut query = sqlx::query(AssertSqlSafe(insert.as_str()));
            for (_, value) in &row {
                query = bind!(query, value);
            }
            query.execute(&mut *tx).await.expect(table);
            let ours: T = sqlx::query_as(AssertSqlSafe(select.as_str()))
                .fetch_one(&mut *tx)
                .await
                .expect(table);
            tx.rollback().await.expect("roll back");

            let mut tx = self.sqlite.begin().await.expect("begin");
            for sql in ["PRAGMA defer_foreign_keys = ON", &clear] {
                sqlx::query(AssertSqlSafe(sql))
                    .execute(&mut *tx)
                    .await
                    .expect(table);
            }
            let mut query = sqlx::query(AssertSqlSafe(insert.as_str()));
            for (_, value) in &row {
                query = bind!(query, value);
            }
            query.execute(&mut *tx).await.expect(table);
            let theirs: T = sqlx::query_as(AssertSqlSafe(select.as_str()))
                .fetch_one(&mut *tx)
                .await
                .expect(table);
            tx.rollback().await.expect("roll back");

            assert_eq!(ours, theirs, "{table}: PostgreSQL, SQLite");
            filled = Some(ours);
        }
        filled.expect("two rows")
    }
}

#[tokio::test]
async fn every_entity_reads_the_same_row_on_both_databases() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let sqlite = ferrofin_db::test_support::sqlite_test_db().await;
    let mut both = Both {
        postgres: database.connect().await.read,
        sqlite: sqlite.sqlite_writer().expect("SQLite").clone(),
        done: Vec::new(),
        _database: database,
    };

    let item: items::BaseItemEntity = both.compare("BaseItems").await;
    assert!(item.name.is_some_and(|name| name.starts_with("Zoë – 東京")));
    assert_eq!(
        item.date_created.map(|date| date.nanosecond()),
        Some(753_964_700)
    );
    both.compare::<items::AncestorIdEntity>("AncestorIds").await;
    both.compare::<items::AttachmentStreamInfoEntity>("AttachmentStreamInfos")
        .await;
    both.compare::<items::BaseItemImageInfoEntity>("BaseItemImageInfos")
        .await;
    both.compare::<items::BaseItemMetadataFieldEntity>("BaseItemMetadataFields")
        .await;
    both.compare::<items::BaseItemProviderEntity>("BaseItemProviders")
        .await;
    both.compare::<items::BaseItemTrailerTypeEntity>("BaseItemTrailerTypes")
        .await;
    both.compare::<items::ChapterEntity>("Chapters").await;
    both.compare::<items::ItemValueEntity>("ItemValues").await;
    both.compare::<items::ItemValueMapEntity>("ItemValuesMap")
        .await;
    both.compare::<items::KeyframeDataEntity>("KeyframeData")
        .await;
    both.compare::<items::LinkedChildEntity>("LinkedChildren")
        .await;
    both.compare::<items::MediaStreamInfoEntity>("MediaStreamInfos")
        .await;
    both.compare::<items::PeopleBaseItemMapEntity>("PeopleBaseItemMap")
        .await;
    both.compare::<items::PeopleEntity>("Peoples").await;
    both.compare::<display::CustomItemDisplayPreferencesEntity>("CustomItemDisplayPreferences")
        .await;
    both.compare::<display::DisplayPreferencesEntity>("DisplayPreferences")
        .await;
    both.compare::<display::HomeSectionEntity>("HomeSection")
        .await;
    both.compare::<display::ItemDisplayPreferencesEntity>("ItemDisplayPreferences")
        .await;
    both.compare::<playback::MediaSegmentEntity>("MediaSegments")
        .await;
    both.compare::<playback::TrickplayInfoEntity>("TrickplayInfos")
        .await;
    both.compare::<playback::UserDataEntity>("UserData").await;
    let key: security::ApiKeyEntity = both.compare("ApiKeys").await;
    assert_eq!(key.date_created, moment());
    both.compare::<security::DeviceOptionsEntity>("DeviceOptions")
        .await;
    both.compare::<security::DeviceEntity>("Devices").await;
    both.compare::<users::AccessScheduleEntity>("AccessSchedules")
        .await;
    both.compare::<activity::ActivityLogEntity>("ActivityLogs")
        .await;
    both.compare::<users::ActivityLogEntity>("ActivityLogs")
        .await;
    both.compare::<users::ImageInfoEntity>("ImageInfos").await;
    both.compare::<users::PermissionEntity>("Permissions").await;
    both.compare::<users::PreferenceEntity>("Preferences").await;
    both.compare::<users::UserEntity>("Users").await;

    // Ferrofin's own tables have no struct in this crate.
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables WHERE schemaname = current_schema()
         AND NOT starts_with(tablename, 'Ferrofin') AND tablename <> '_sqlx_migrations'",
    )
    .fetch_all(&both.postgres)
    .await
    .expect("tables");
    let missing: Vec<&String> = tables
        .iter()
        .filter(|table| !both.done.contains(&table.as_str()))
        .collect();
    assert!(missing.is_empty(), "no struct compared for {missing:?}");
}

/// [`MOMENT`], as chrono reads it.
fn moment() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-08-11T17:46:47.7539647Z")
        .expect("a date")
        .to_utc()
}
