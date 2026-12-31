//! Makes the writes a test names fail, or records them, and changes the schema
//! under a test, on either database.
//!
//! `event` names the writes as both databases' `CREATE TRIGGER` does:
//! `INSERT ON "BaseItems"`, `UPDATE OF "Name" ON "BaseItems"`,
//! `DELETE ON "BaseItems"`. `when` and `value` are SQL over the row, `OLD`
//! before the write and `NEW` after it. They reach the database as they are, so
//! they use only what SQLite and PostgreSQL share.
//!
//! A refused write undoes its statement on SQLite, and on PostgreSQL the whole
//! transaction it is in.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};

use sqlx::AssertSqlSafe;

use crate::Database;
use crate::sql::{self, Pool};

/// From here on, every write `event` names fails for a row `when` is true for
/// (`"TRUE"` is every row), until [`allow_writes`].
///
/// # Panics
/// When the trigger cannot be created.
pub async fn refuse_writes(db: &Database, event: &str, when: &str) {
    let name = next_name("TestRefuse");
    let row = if event.starts_with("DELETE") {
        "OLD"
    } else {
        "NEW"
    };
    run(
        db,
        format!(
            r#"CREATE TRIGGER "{name}" BEFORE {event} FOR EACH ROW WHEN {when}
               BEGIN SELECT RAISE(ABORT, 'refused by the test'); END"#
        ),
        // PostgreSQL's own `WHEN` takes no subquery.
        format!(
            r#"CREATE FUNCTION "{name}"() RETURNS trigger LANGUAGE plpgsql AS $refuse$
               BEGIN
                 IF {when} THEN RAISE EXCEPTION 'refused by the test'; END IF;
                 RETURN {row};
               END $refuse$;
               CREATE TRIGGER "{name}" BEFORE {event} FOR EACH ROW EXECUTE FUNCTION "{name}"()"#
        ),
    )
    .await;
}

/// Lifts every [`refuse_writes`] of this database.
///
/// # Panics
/// When no write is refused, or a trigger cannot be dropped.
pub async fn allow_writes(db: &Database) {
    let names = names(
        db,
        r#"SELECT "name" FROM sqlite_master
           WHERE "type" = 'trigger' AND "name" LIKE 'TestRefuse%'"#,
        r"SELECT proname::text FROM pg_proc WHERE proname LIKE 'TestRefuse%'",
    )
    .await;
    assert!(!names.is_empty(), "no write is refused");
    for name in names {
        run(
            db,
            format!(r#"DROP TRIGGER "{name}""#),
            format!(r#"DROP FUNCTION "{name}" CASCADE"#),
        )
        .await;
    }
}

/// From here on, records every write `event` names of a row `when` is true for
/// (`"TRUE"` is every row), with the row's `value` as text, for
/// [`take_writes`].
///
/// # Panics
/// When the log or the trigger cannot be created.
pub async fn record_writes(db: &Database, event: &str, when: &str, value: &str) {
    let name = next_name("TestRecord");
    let insert = format!(
        r#"INSERT INTO "TestWrites" ("Event", "Value") VALUES ('{event}', CAST(({value}) AS TEXT))"#
    );
    run(
        db,
        format!(
            r#"CREATE TABLE IF NOT EXISTS "TestWrites"
                 ("Seq" INTEGER PRIMARY KEY, "Event" TEXT NOT NULL, "Value" TEXT);
               CREATE TRIGGER "{name}" AFTER {event} FOR EACH ROW WHEN {when}
               BEGIN {insert}; END"#
        ),
        format!(
            r#"CREATE TABLE IF NOT EXISTS "TestWrites"
                 ("Seq" BIGINT GENERATED ALWAYS AS IDENTITY, "Event" TEXT NOT NULL, "Value" TEXT);
               CREATE FUNCTION "{name}"() RETURNS trigger LANGUAGE plpgsql AS $record$
               BEGIN
                 IF {when} THEN {insert}; END IF;
                 RETURN NULL;
               END $record$;
               CREATE TRIGGER "{name}" AFTER {event} FOR EACH ROW EXECUTE FUNCTION "{name}"()"#
        ),
    )
    .await;
}

/// [`record_writes`] for every insert, update and delete of `table`. `ROW` in
/// `value` is the row as the write leaves it, or the one it deletes.
///
/// # Panics
/// As [`record_writes`].
pub async fn record_table_writes(db: &Database, table: &str, value: &str) {
    for (event, row) in [("INSERT", "NEW"), ("UPDATE", "NEW"), ("DELETE", "OLD")] {
        let event = format!(r#"{event} ON "{table}""#);
        record_writes(db, &event, "TRUE", &value.replace("ROW", row)).await;
    }
}

/// The writes [`record_writes`] has recorded since the last call, in order:
/// each its `event`, as it was given there, and the row's `value`. The rows of
/// one statement can come in another order on PostgreSQL than on SQLite.
///
/// # Panics
/// When nothing is being recorded, or the log cannot be read.
pub async fn take_writes(db: &Database) -> Vec<(String, Option<String>)> {
    let mut writes: Vec<(i64, String, Option<String>)> =
        sql::query_as(r#"DELETE FROM "TestWrites" RETURNING "Seq", "Event", "Value""#)
            .fetch_all(db.writer())
            .await
            .expect("take the recorded writes");
    writes.sort_unstable_by_key(|(seq, ..)| *seq);
    writes
        .into_iter()
        .map(|(_, event, value)| (event, value))
        .collect()
}

/// Whether the writer checks foreign keys from here on. Off, it can store what
/// an adopted database may hold: a key that leads nowhere. On PostgreSQL
/// the triggers of [`refuse_writes`] and [`record_writes`] do not run either
/// while it is off.
///
/// # Panics
/// When the setting cannot be changed.
pub async fn check_foreign_keys(db: &Database, on: bool) {
    let (sqlite, postgres) = if on {
        ("ON", "origin")
    } else {
        ("OFF", "replica")
    };
    run(
        db,
        format!("PRAGMA foreign_keys = {sqlite}"),
        format!("SET session_replication_role = {postgres}"),
    )
    .await;
}

/// Asserts that every foreign key leads to a row. Nothing is looked at on
/// PostgreSQL, which checks each key itself as it is written: one stored while
/// [`check_foreign_keys`] had the checks off is not found there.
///
/// # Panics
/// When a key leads nowhere, or the keys cannot be checked.
pub async fn assert_foreign_keys(db: &Database) {
    let Ok(pool) = db.sqlite_pool() else { return };
    // The second column is the rowid, NULL for a table without one.
    let broken: Vec<(String, Option<i64>, String, i64)> =
        sqlx::query_as("PRAGMA foreign_key_check")
            .fetch_all(pool)
            .await
            .expect("check the foreign keys");
    assert!(broken.is_empty(), "{broken:?}");
}

/// Runs `ddl`, one or more statements. Both databases get the text unchanged,
/// so it has to be SQL that both accept.
///
/// # Panics
/// When it fails.
pub async fn run_ddl(db: &Database, ddl: &str) {
    run(db, ddl.to_owned(), ddl.to_owned()).await;
}

/// Stores a copy of the `BaseItems` row `from` under the id `to`.
///
/// # Panics
/// When it cannot be written.
pub async fn copy_item(db: &Database, from: &str, to: &str) {
    let copied: Vec<String> = columns(db, "BaseItems")
        .await
        .into_iter()
        // `FerrofinSeq` is PostgreSQL's alone, and unique.
        .filter(|column| column != "Id" && column != "FerrofinSeq")
        .map(|column| format!(r#""{column}""#))
        .collect();
    let copied = copied.join(", ");
    let sql = format!(
        r#"INSERT INTO "BaseItems" ("Id", {copied})
           SELECT '{to}', {copied} FROM "BaseItems" WHERE "Id" = '{from}'"#
    );
    run(db, sql.clone(), sql).await;
}

/// Every table of the database, without the log of [`record_writes`].
///
/// # Panics
/// When the tables cannot be read.
pub async fn tables(db: &Database) -> Vec<String> {
    names(
        db,
        r#"SELECT "name" FROM sqlite_master WHERE "type" = 'table'
             AND "name" NOT LIKE 'sqlite_%' AND "name" <> 'TestWrites'"#,
        r"SELECT tablename::text FROM pg_tables
          WHERE schemaname = 'public' AND tablename <> 'TestWrites'",
    )
    .await
}

/// The columns of `table`, in order.
///
/// # Panics
/// When the columns cannot be read.
pub async fn columns(db: &Database, table: &str) -> Vec<String> {
    names(
        db,
        &format!(r#"SELECT "name" FROM pragma_table_info('{table}')"#),
        &format!(
            r"SELECT column_name::text FROM information_schema.columns
              WHERE table_schema = 'public' AND table_name = '{table}' ORDER BY ordinal_position"
        ),
    )
    .await
}

/// Every column of the one `table` row that `condition` is true for, as the
/// database's own text of it (`NULL` for none).
///
/// # Panics
/// When there is not one such row.
pub async fn row_text(db: &Database, table: &str, condition: &str) -> BTreeMap<String, String> {
    const END: char = '\u{1f}';
    let columns = columns(db, table).await;
    let values: Vec<String> = columns
        .iter()
        .map(|column| format!(r#"COALESCE(CAST("{column}" AS TEXT), 'NULL')"#))
        .collect();
    let sql = format!(
        r#"SELECT {} FROM "{table}" WHERE {condition}"#,
        values.join(&*format!(" || '{END}' || "))
    );
    let rows = names(db, &sql, &sql).await;
    let [row] = rows.as_slice() else {
        panic!("{} rows of {table} where {condition}", rows.len());
    };
    let texts = row.split(END).map(str::to_owned);
    columns.into_iter().zip(texts).collect()
}

/// A trigger name no other call has had.
fn next_name(prefix: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!("{prefix}{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Runs `sqlite` or `postgres`, whichever `db` is, as it is written.
async fn run(db: &Database, sqlite: String, postgres: String) {
    let (sql, done) = match db.writer() {
        Pool::Sqlite(pool) => {
            let done = sqlx::raw_sql(AssertSqlSafe(sqlite.clone())).execute(pool);
            (sqlite, done.await.map(drop))
        }
        Pool::Postgres(pool) | Pool::PostgresWriter(pool) => {
            let done = sqlx::raw_sql(AssertSqlSafe(postgres.clone())).execute(pool);
            (postgres, done.await.map(drop))
        }
    };
    done.unwrap_or_else(|error| panic!("{error}: {sql}"));
}

/// Reads one text column with `sqlite` or `postgres`, whichever `db` is.
async fn names(db: &Database, sqlite: &str, postgres: &str) -> Vec<String> {
    let (sql, names) = match db.writer() {
        Pool::Sqlite(pool) => {
            let names = sqlx::query_scalar(AssertSqlSafe(sqlite.to_owned())).fetch_all(pool);
            (sqlite, names.await)
        }
        Pool::Postgres(pool) | Pool::PostgresWriter(pool) => {
            let names = sqlx::query_scalar(AssertSqlSafe(postgres.to_owned())).fetch_all(pool);
            (postgres, names.await)
        }
    };
    names.unwrap_or_else(|error| panic!("{error}: {sql}"))
}

/// Sets `BaseItems.ParentId` for a test fixture (database GUID spellings).
///
/// # Panics
/// When the write fails.
pub async fn set_base_item_parent(db: &Database, id: &str, parent_id: &str) {
    sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "Id" = ?1"#)
        .bind(id)
        .bind(parent_id)
        .execute(db.writer())
        .await
        .expect("set parent");
}

/// Inserts a backdrop image row for a test fixture (database GUID spellings).
///
/// # Panics
/// When the write fails.
pub async fn insert_backdrop_image(db: &Database, id: &str, item_id: &str, path: &str) {
    sql::query(
        r#"INSERT INTO "BaseItemImageInfos"
            ("Id", "Blurhash", "DateModified", "Height", "ImageType", "ItemId", "Path", "Width")
            VALUES (?1, NULL, NULL, 0, 2, ?2, ?3, 0)"#,
    )
    .bind(id)
    .bind(item_id)
    .bind(path)
    .execute(db.writer())
    .await
    .expect("insert backdrop");
}

/// Inserts one media-stream language row for a test fixture.
///
/// # Panics
/// When the write fails.
pub async fn insert_media_stream_language(
    db: &Database,
    item_id: &str,
    stream_index: i64,
    language: Option<&str>,
) {
    sql::query(
        r#"INSERT INTO "MediaStreamInfos"
           ("ItemId", "StreamIndex", "IsDefault", "IsExternal", "IsForced",
            "StreamType", "Language")
           VALUES (?1, ?2, 0, 0, 0, 0, ?3)"#,
    )
    .bind(item_id)
    .bind(stream_index)
    .bind(language)
    .execute(db.writer())
    .await
    .expect("insert stream");
}

/// Inserts an album-artist value, its item-value map and its by-name item row
/// for a test fixture (database GUID spellings).
///
/// # Panics
/// When a write fails.
pub async fn insert_album_artist(
    db: &Database,
    value_id: &str,
    item_id: &str,
    name: &str,
    clean_name: &str,
) {
    sql::query(
        r#"INSERT INTO "ItemValues" ("ItemValueId","Type","Value","CleanValue")
           VALUES (?1, 1, ?2, ?3)"#,
    )
    .bind(value_id)
    .bind(name)
    .bind(clean_name)
    .execute(db.writer())
    .await
    .expect("value");
    sql::query(r#"INSERT INTO "ItemValuesMap" ("ItemId","ItemValueId") VALUES (?1,?2)"#)
        .bind(item_id)
        .bind(value_id)
        .execute(db.writer())
        .await
        .expect("map");
    sql::query(
        r#"INSERT INTO "BaseItems"
           ("Id","Type","Name","CleanName","IsFolder","IsInMixedFolder",
            "IsLocked","IsMovie","IsRepeat","IsSeries","IsVirtualItem")
           VALUES (?1,'MediaBrowser.Controller.Entities.Audio.MusicArtist',
                   ?2,?3,0,0,0,0,0,0,0)"#,
    )
    .bind(value_id)
    .bind(name)
    .bind(clean_name)
    .execute(db.writer())
    .await
    .expect("by-name row");
}

/// Sets `BaseItems.Width` for a test fixture.
///
/// # Panics
/// When the write fails.
pub async fn set_base_item_width(db: &Database, id: &str, width: i64) {
    sql::query(r#"UPDATE "BaseItems" SET "Width" = ?1 WHERE "Id" = ?2"#)
        .bind(width)
        .bind(id)
        .execute(db.writer())
        .await
        .expect("set width");
}
