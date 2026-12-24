//! The statement type ([`ferrofin_db::sql`]) on SQLite: each kind of bind,
//! helpers over a transaction and a connection, functions generic over the
//! executor, nested transactions, composed statements, and the builder, which
//! writes the text and binds the values sqlx's does. `raw_sql` has no
//! counterpart there: without binds, `query` runs a text of several statements.

use std::borrow::Cow;

use ferrofin_db::sql::{
    self, AssertSqlSafe, Backend, Bind, BindKind, BindValue, Conn, Executor, Pool, Tx,
};
use ferrofin_db::{numbered_placeholders, padded_in_list};
use futures_util::TryStreamExt as _;
use sqlx::sqlite::{Sqlite, SqliteConnectOptions, SqlitePoolOptions};

/// A row of the `Things` table the tests write.
#[derive(Debug, PartialEq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
struct Thing {
    id: i64,
    name: Option<String>,
}

const CREATE: &str = r#"CREATE TABLE "Things" ("Id" INTEGER PRIMARY KEY, "Name" TEXT)"#;

/// One in-memory database on one connection, holding an empty `Things`.
async fn pool() -> Pool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .map(Pool::Sqlite)
        .expect("connect");
    sql::query(CREATE).execute(&pool).await.expect("create");
    pool
}

/// Generic over the executor, as `user_entity_ext::has_permission` is.
async fn insert<'e>(
    executor: impl Executor<'e>,
    id: i64,
    name: Option<&str>,
) -> Result<u64, sqlx::Error> {
    let done = sql::query(r#"INSERT INTO "Things" ("Id", "Name") VALUES (?1, ?2)"#)
        .bind(id)
        .bind(name)
        .execute(executor)
        .await?;
    Ok(done.rows_affected())
}

async fn count<'e, E>(executor: E) -> i64
where
    E: Executor<'e>,
{
    sql::query_scalar(r#"SELECT COUNT(*) FROM "Things""#)
        .fetch_one(executor)
        .await
        .expect("count")
}

/// A helper over the caller's transaction, reborrowing it both ways call
/// sites do.
async fn insert_two(tx: &mut Tx<'_>, first: i64) -> Result<(), sqlx::Error> {
    insert(&mut **tx, first, Some("tx")).await?;
    insert_nested(tx, first + 1, true).await
}

/// A helper over a connection, which may be a transaction already: its own
/// transaction nests, and is kept or undone.
async fn insert_nested(conn: &mut Conn<'_>, id: i64, keep: bool) -> Result<(), sqlx::Error> {
    let mut nested = conn.begin().await?;
    insert(&mut *nested, id, Some("nested")).await?;
    if keep {
        nested.commit().await
    } else {
        nested.rollback().await
    }
}

/// What SQLite is handed for `value`, its storage class and its text, which
/// is what sqlx hands it.
async fn stored<'q, T>(value: T) -> (String, Option<String>)
where
    T: Bind<'q> + sqlx::Encode<'q, Sqlite> + sqlx::Type<Sqlite> + Clone + 'q,
{
    const STORED: &str = "SELECT typeof(?1), CAST(?1 AS TEXT)";
    let pool = pool().await;
    let Pool::Sqlite(raw) = &pool else {
        panic!("SQLite")
    };
    let through_sqlx: (String, Option<String>) = sqlx::query_as(STORED)
        .bind(value.clone())
        .fetch_one(raw)
        .await
        .expect("typeof through sqlx");
    let stored = sql::query_as(STORED)
        .bind(value)
        .fetch_one(&pool)
        .await
        .expect("typeof");
    assert_eq!(stored, through_sqlx);
    stored
}

#[tokio::test]
async fn every_kind_binds_as_sqlx_binds_it() {
    let text = "text".to_owned();
    let bytes = b"blob".to_vec();
    let some = |s: &str| Some(s.to_owned());
    for (got, class, value) in [
        (stored(true).await, "integer", "1"),
        (stored(&false).await, "integer", "0"),
        (stored(-7_i32).await, "integer", "-7"),
        (stored(&7_i32).await, "integer", "7"),
        (stored(i64::MAX).await, "integer", "9223372036854775807"),
        (stored(&5_i64).await, "integer", "5"),
        (stored(1.5_f64).await, "real", "1.5"),
        (stored(&2.5_f64).await, "real", "2.5"),
        (stored("text").await, "text", "text"),
        (stored(&"text").await, "text", "text"),
        (stored(&text).await, "text", "text"),
        (stored(&&text).await, "text", "text"),
        (stored(text.clone()).await, "text", "text"),
        (stored(Cow::Borrowed("text")).await, "text", "text"),
        (stored(bytes.as_slice()).await, "blob", "blob"),
        (stored(&bytes).await, "blob", "blob"),
        (stored(bytes.clone()).await, "blob", "blob"),
        (stored(Some(&text)).await, "text", "text"),
        (stored(&Some(text.clone())).await, "text", "text"),
    ] {
        assert_eq!(got, (class.to_owned(), some(value)));
    }
}

/// An absent value binds NULL and keeps the kind it would have had, which
/// PostgreSQL needs and SQLite ignores.
#[tokio::test]
async fn an_absent_value_binds_a_null_of_its_kind() {
    assert_eq!(None::<bool>.into_bind(), BindValue::Null(BindKind::Bool));
    assert_eq!(None::<i32>.into_bind(), BindValue::Null(BindKind::I32));
    assert_eq!(None::<i64>.into_bind(), BindValue::Null(BindKind::I64));
    assert_eq!(None::<f64>.into_bind(), BindValue::Null(BindKind::F64));
    assert_eq!(None::<&str>.into_bind(), BindValue::Null(BindKind::Text));
    assert_eq!(
        (&None::<String>).into_bind(),
        BindValue::Null(BindKind::Text)
    );
    assert_eq!(
        None::<Vec<u8>>.into_bind(),
        BindValue::Null(BindKind::Bytes)
    );

    let null = ("null".to_owned(), None);
    assert_eq!(stored(None::<bool>).await, null);
    assert_eq!(stored(None::<i32>).await, null);
    assert_eq!(stored(None::<i64>).await, null);
    assert_eq!(stored(None::<f64>).await, null);
    assert_eq!(stored(None::<String>).await, null);
    assert_eq!(stored(&None::<String>).await, null);
    assert_eq!(stored(None::<&[u8]>).await, null);
}

/// More binds than the statement keeps inline arrive in order.
#[tokio::test]
async fn a_long_bind_list_keeps_its_order() {
    let mut query = sql::query_as::<(String, i64)>(
        "SELECT ?1 || ?2 || ?3 || ?4 || ?5 || ?6 || ?7 || ?8 || ?9 || ?10, ?10",
    );
    for n in 1..=10_i64 {
        query = query.bind(n);
    }
    let got = query.fetch_one(&pool().await).await.expect("select");
    assert_eq!(got, ("12345678910".to_owned(), 10));
}

#[tokio::test]
async fn one_function_runs_on_every_handle() {
    let pool = pool().await;
    assert_eq!(insert(&pool, 1, None).await.expect("pool"), 1);
    let mut conn = pool.acquire().await.expect("connection");
    insert(&mut conn, 2, Some("conn")).await.expect("conn");
    drop(conn);
    let mut tx = pool.begin().await.expect("begin");
    insert(&mut *tx, 3, Some("tx")).await.expect("tx");
    assert_eq!(count(&mut *tx).await, 3);
    tx.commit().await.expect("commit");
    assert_eq!(count(&pool).await, 3);
}

#[tokio::test]
async fn transactions_nest_commit_and_roll_back() {
    let pool = pool().await;
    let mut tx = pool.begin_write().await.expect("begin");
    insert_two(&mut tx, 1).await.expect("two rows");
    insert_nested(&mut tx, 3, false).await.expect("undone");
    tx.commit().await.expect("commit");
    assert_eq!(
        count(&pool).await,
        2,
        "the nested rollback undid only its row"
    );

    // Begun on a plain connection, the same helper opens a transaction.
    let mut conn = pool.acquire().await.expect("connection");
    insert_nested(&mut conn, 4, true).await.expect("kept");
    drop(conn);
    assert_eq!(count(&pool).await, 3);

    let mut tx = pool.begin().await.expect("begin");
    insert_two(&mut tx, 10).await.expect("two rows");
    tx.rollback().await.expect("rollback");
    assert_eq!(count(&pool).await, 3);

    // Dropped unfinished, it is undone too.
    let mut tx = pool.begin().await.expect("begin");
    insert_two(&mut tx, 20).await.expect("two rows");
    drop(tx);
    assert_eq!(count(&pool).await, 3);
}

/// `begin_write` holds the write lock before its first statement, so no other
/// writer gets in between what it reads and what it writes; `begin` takes the
/// lock only at its first write.
#[tokio::test]
async fn a_write_transaction_holds_the_lock_from_its_start() {
    let dir = tempfile::tempdir().expect("tempdir");
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("lock.db"))
        .create_if_missing(true)
        .busy_timeout(std::time::Duration::ZERO);
    let pool = Pool::Sqlite(SqlitePoolOptions::new().connect_lazy_with(options));
    sql::query(CREATE).execute(&pool).await.expect("create");

    let reading = pool.begin().await.expect("begin");
    insert(&pool, 1, None)
        .await
        .expect("begin alone locks nothing");
    reading.rollback().await.expect("rollback");

    let writing = pool.begin_write().await.expect("begin_write");
    for second in [
        pool.begin_write().await.map(drop),
        insert(&pool, 2, None).await.map(drop),
    ] {
        let error = second.expect_err("one writer at a time");
        assert!(error.to_string().contains("locked"), "{error}");
    }
    writing.commit().await.expect("commit");
    assert!(pool.begin_write().await.is_ok(), "released at the commit");
}

#[tokio::test]
async fn every_fetch_reads_rows() {
    const ALL: &str = r#"SELECT * FROM "Things" ORDER BY "Id""#;
    const ONE: &str = r#"SELECT * FROM "Things" WHERE "Id" = ?1"#;
    const NAME: &str = r#"SELECT "Name" FROM "Things" WHERE "Id" = ?1"#;

    let pool = pool().await;
    for (id, name) in [(1, Some("one")), (2, None), (3, Some("three"))] {
        insert(&pool, id, name).await.expect("insert");
    }
    let thing = |id, name: Option<&str>| Thing {
        id,
        name: name.map(str::to_owned),
    };
    let all = vec![
        thing(1, Some("one")),
        thing(2, None),
        thing(3, Some("three")),
    ];

    // Rows.
    let rows = sql::query(ALL).fetch_all(&pool).await.expect("rows");
    let name: Option<&str> = rows[0].get("Name");
    assert_eq!(
        (rows.len(), name),
        (3, Some("one")),
        "borrowed from the row"
    );
    assert_eq!(rows[2].get::<i64, _>(0), 3);
    let row = sql::query(ONE).bind(2_i64).fetch_one(&pool).await;
    let row = row.expect("row");
    assert_eq!(row.get::<Option<String>, _>("Name"), None);
    assert_eq!(row.decode::<Thing>().expect("the row as a struct"), all[1]);
    let row = sql::query(ONE).bind(9_i64).fetch_optional(&pool).await;
    assert!(row.expect("no row").is_none());
    let streamed: Vec<i64> = sql::query(ALL)
        .fetch(&pool)
        .map_ok(|row| row.get::<i64, _>("Id"))
        .try_collect()
        .await
        .expect("streamed");
    assert_eq!(streamed, [1, 2, 3]);

    // Structs and tuples.
    let things: Vec<Thing> = sql::query_as(ALL).fetch_all(&pool).await.expect("things");
    assert_eq!(things, all);
    let one = sql::query_as::<Thing>(ONE)
        .bind(1_i64)
        .fetch_one(&pool)
        .await;
    assert_eq!(one.expect("thing"), all[0]);
    let pair: Option<(i64, Option<String>)> = sql::query_as(ONE)
        .bind(2_i64)
        .fetch_optional(&pool)
        .await
        .expect("tuple");
    assert_eq!(pair, Some((2, None)));
    let mut streamed = sql::query_as::<Thing>(ALL).fetch(&pool);
    assert_eq!(
        streamed.try_next().await.expect("first").as_ref(),
        Some(&all[0])
    );
    drop(streamed);

    // Scalars.
    let ids = sql::query_scalar::<i64>(r#"SELECT "Id" FROM "Things" ORDER BY "Id""#);
    assert_eq!(ids.fetch_all(&pool).await.expect("ids"), [1, 2, 3]);
    let null: Option<Option<String>> = sql::query_scalar(NAME)
        .bind(2_i64)
        .fetch_optional(&pool)
        .await
        .expect("null name");
    assert_eq!(null, Some(None), "a row whose name is null");
    let names: Vec<Option<String>> = sql::query_scalar(NAME)
        .bind(3_i64)
        .fetch(&pool)
        .try_collect()
        .await
        .expect("streamed names");
    assert_eq!(names, [Some("three".to_owned())]);

    for missing in [
        sql::query(ONE).bind(9_i64).fetch_one(&pool).await.map(drop),
        sql::query_as::<Thing>(ONE)
            .bind(9_i64)
            .fetch_one(&pool)
            .await
            .map(drop),
        sql::query_scalar::<Option<String>>(NAME)
            .bind(9_i64)
            .fetch_one(&pool)
            .await
            .map(drop),
    ] {
        assert!(
            matches!(missing, Err(sqlx::Error::RowNotFound)),
            "{missing:?}"
        );
    }
}

/// A read streamed on a connection hands the connection back when dropped.
#[tokio::test]
async fn a_stream_borrows_its_connection() {
    let pool = pool().await;
    let mut tx = pool.begin().await.expect("begin");
    insert_two(&mut tx, 1).await.expect("two rows");
    let mut rows = sql::query_scalar::<i64>(r#"SELECT "Id" FROM "Things""#).fetch(&mut *tx);
    assert!(rows.try_next().await.expect("first").is_some());
    drop(rows);
    assert_eq!(count(&mut *tx).await, 2);
}

#[tokio::test]
async fn run_time_sql_takes_a_padded_in_list() {
    let pool = pool().await;
    for id in 1..=5 {
        insert(&pool, id, Some(&format!("n{id}")))
            .await
            .expect("insert");
    }
    let wanted = ["n5", "n2", "n4"].map(str::to_owned);
    let list = padded_in_list(&wanted);
    let sql = format!(
        r#"SELECT "Id" FROM "Things" WHERE "Name" IN ({}) ORDER BY "Id""#,
        numbered_placeholders(1..=list.len())
    );
    let mut query = sql::query_scalar::<i64>(AssertSqlSafe(sql));
    for name in list {
        query = query.bind(name);
    }
    assert_eq!(query.fetch_all(&pool).await.expect("in list"), [2, 4, 5]);
}

/// The text of a statement put together with every call a builder has, and the
/// rows it reads, which hold each value it binds. The builder is `$library`'s
/// (`sqlx`, or the statement type's `sql`).
macro_rules! built {
    ($library:ident, $pool:expr) => {{
        let mut qb = $library::QueryBuilder::new(r#"WITH "v"("a", "b", "c") AS ("#);
        qb.push_values(
            [(1_i64, Some("one")), (2, None), (3, Some("three"))],
            |mut row, (id, name)| {
                row.push_bind(id)
                    .push_bind(name)
                    .push("upper(")
                    .push_bind_unseparated(format!("n{id}"))
                    .push_unseparated(")");
            },
        );
        qb.push(r#") SELECT "a", "b", "c", "#)
            .push_bind(1.5_f64)
            .push(" + ")
            .push(2)
            .push(", ")
            .push_bind("borrowed")
            .push(r#" FROM "v" WHERE "a" IN ("#);
        let mut list = qb.separated(", ");
        for id in [3_i32, 1, 2] {
            list.push_bind(id);
        }
        qb.push(") AND (");
        let mut any = qb.separated(" OR ");
        any.push(r#""b" IS NULL"#).push(r#""b""#);
        any.push_unseparated(" = ").push_bind_unseparated("one");
        qb.push(r#") ORDER BY "a" LIMIT "#).push(10);
        let sql: String = AsRef::<str>::as_ref(&qb.sql()).to_owned();
        let rows: Vec<(i64, Option<String>, String, f64, String)> = qb
            .build_query_as()
            .fetch_all($pool)
            .await
            .expect("built statement");
        (sql, rows)
    }};
}

/// The builder writes the text sqlx's does, and its binds arrive in the order
/// they were pushed.
#[tokio::test]
async fn a_built_statement_is_the_one_sqlx_builds() {
    let pool = pool().await;
    let Pool::Sqlite(raw) = &pool else {
        panic!("SQLite")
    };
    let (sql, rows) = built!(sql, &pool);
    assert_eq!(
        sql,
        "WITH \"v\"(\"a\", \"b\", \"c\") AS (VALUES (?, ?, upper(?)), (?, ?, upper(?)), \
         (?, ?, upper(?))) SELECT \"a\", \"b\", \"c\", ? + 2, ? FROM \"v\" WHERE \"a\" IN \
         (?, ?, ?) AND (\"b\" IS NULL OR \"b\" = ?) ORDER BY \"a\" LIMIT 10"
    );
    let row = |id: i64, name: Option<&str>| {
        let name = name.map(str::to_owned);
        (id, name, format!("N{id}"), 3.5, "borrowed".to_owned())
    };
    assert_eq!(rows, [row(1, Some("one")), row(2, None)]);
    assert_eq!((sql, rows), built!(sqlx, raw));
}

/// A statement taken apart is gone on with: its binds stay before the ones
/// added, under other text.
#[tokio::test]
async fn a_statement_is_gone_on_with_from_its_parts() {
    let pool = pool().await;
    for (id, name) in [(1, "a"), (2, "b"), (3, "b")] {
        insert(&pool, id, Some(name)).await.expect("insert");
    }
    let (text, binds) = sql::query(r#"SELECT "Id" FROM "Things" WHERE "Name" = ?"#)
        .bind("b")
        .into_parts();
    let mut qb = sql::QueryBuilder::with_arguments(text.as_str(), binds);
    assert_eq!(qb.backend(), Backend::Sqlite);
    qb.push(r#" AND "Id" > "#).push_bind(2_i64);
    assert_eq!(
        qb.sql(),
        r#"SELECT "Id" FROM "Things" WHERE "Name" = ? AND "Id" > ?"#
    );
    let ids: Vec<i64> = qb.build_query_scalar().fetch_all(&pool).await.expect("ids");
    assert_eq!(ids, [3]);

    let mut update = sql::QueryBuilder::new(r#"UPDATE "Things" SET "Name" = "#);
    update.push_bind(None::<String>);
    let done = update.build().execute(&pool).await.expect("update");
    assert_eq!(done.rows_affected(), 3);
}

/// A value of another type fails with sqlx's error, which names the column.
#[tokio::test]
async fn a_decode_error_names_its_column() {
    let pool = pool().await;
    insert(&pool, 1, Some("not a number"))
        .await
        .expect("insert");
    let row = sql::query(r#"SELECT "Name" FROM "Things""#)
        .fetch_one(&pool)
        .await
        .expect("row");
    let by_name = row.try_get::<i64, _>("Name").expect_err("text as i64");
    let missing = row.try_get::<i64, _>("Nope").expect_err("no such column");
    let mapped = sql::query_as::<Thing>(r#"SELECT "Name" AS "Id", NULL AS "Name" FROM "Things""#)
        .fetch_all(&pool)
        .await
        .expect_err("text as the id");
    for (error, column) in [(by_name, "Name"), (mapped, "Id")] {
        let sqlx::Error::ColumnDecode { index, .. } = error else {
            panic!("not a decode error: {error:?}");
        };
        assert_eq!(index, format!("{column:?}"));
    }
    assert!(matches!(missing, sqlx::Error::ColumnNotFound(name) if name == "Nope"));
}

/// A `Tx` hands out its connection mutably, so another can take its place.
/// Ending that one is an error, and the transaction is undone when its own
/// connection is dropped. sqlx's connections to `sqlite::memory:` share one
/// database, and the last count waits for that rollback.
#[tokio::test]
async fn a_swapped_connection_does_not_commit() {
    let raw = SqlitePoolOptions::new()
        .max_connections(2)
        .connect("sqlite::memory:")
        .await
        .expect("connect");
    let pool = Pool::Sqlite(raw);
    sql::query(CREATE).execute(&pool).await.expect("create");
    for commit in [true, false] {
        let mut other = pool.acquire().await.expect("acquire");
        let mut tx = pool.begin().await.expect("begin");
        std::mem::swap(&mut *tx, &mut other);
        insert(&mut other, 1, None).await.expect("insert");
        let ended = if commit {
            tx.commit().await
        } else {
            tx.rollback().await
        };
        let error = ended.expect_err("not a transaction");
        assert!(
            error.to_string().contains("not in a transaction"),
            "{error}"
        );
        drop(other);
        assert_eq!(count(&pool).await, 0, "the transaction was undone");
    }
}

/// Why the renderer refuses a bare `?` after a numbered one: SQLite numbers the
/// last one here 6, and sqlx binds the fourth value to it, because it counts the
/// parameters that have no number of their own, `?1`, `?3` and `?4` among them.
#[tokio::test]
async fn a_bare_placeholder_after_a_numbered_one_gets_another_value() {
    let mixed = "SELECT ?5, ?2, ?";
    let mut query = sql::query_as::<(i64, i64, i64)>(mixed);
    for value in 1..=6_i64 {
        query = query.bind(value);
    }
    let row = query.fetch_one(&pool().await).await.expect("select");
    assert_eq!(row, (5, 2, 4));
    assert!(sql::render(mixed).is_err());

    // Below the numbered ones, a bare one gets the value of its own number.
    let below = "SELECT ?, ?, ?2, ?3";
    let row: (i64, i64, i64, i64) = sql::query_as(below)
        .bind(1_i64)
        .bind(2_i64)
        .bind(3_i64)
        .fetch_one(&pool().await)
        .await
        .expect("select");
    assert_eq!(row, (1, 2, 2, 3));
    assert_eq!(sql::render(below).as_deref(), Ok("SELECT $1, $2, $2, $3"));
}

/// A text written for PostgreSQL is nothing to SQLite.
#[tokio::test]
async fn a_text_written_for_postgres_does_not_run() {
    const OTHER: &str = "no SQL at all";
    let pool = pool().await;
    let added = sql::query(r#"INSERT INTO "Things" ("Id") VALUES (?1)"#).on_postgres(OTHER);
    added.bind(3_i64).execute(&pool).await.expect("insert");
    let read = sql::query_as::<Thing>(r#"SELECT "Id", "Name" FROM "Things""#).on_postgres(OTHER);
    let expected = Thing { id: 3, name: None };
    assert_eq!(read.fetch_one(&pool).await.expect("a row"), expected);
    let read = sql::query_scalar::<i64>(r#"SELECT "Id" FROM "Things""#).on_postgres(OTHER);
    assert_eq!(read.fetch_all(&pool).await.expect("rows"), [3]);
}
