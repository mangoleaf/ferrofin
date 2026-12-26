//! `ferrofin_db::sql` on PostgreSQL: the write lock between two servers, what a
//! failed statement does to its transaction, connections the server cut off, and
//! values on the way in and out.

use std::time::{Duration, Instant};

use ferrofin_db::request_time::measure;
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use ferrofin_db::test_support::sqlite_test_db;
use ferrofin_db::{Database, DbError, sql};
use futures_util::TryStreamExt as _;
use futures_util::future::{BoxFuture, FutureExt as _};

/// The statements here are written in PostgreSQL's own spelling.
fn query<'q>(text: &'static str) -> sql::Query<'q> {
    sql::query("").on_postgres(text)
}

/// As [`query`].
fn query_as<'q, T>(text: &'static str) -> sql::QueryAs<'q, T> {
    sql::query_as("").on_postgres(text)
}

/// As [`query`].
fn query_scalar<'q, T>(text: &'static str) -> sql::QueryScalar<'q, T> {
    sql::query_scalar("").on_postgres(text)
}

/// Two servers on one new database, which `schema` has set up.
async fn two_servers(
    schema: &'static [&'static str],
) -> Option<(TestDatabase, Database, Database)> {
    let server = TestServer::from_env()?;
    let database = server.create("").await;
    let (one, other) = (database.open().await, database.open().await);
    for statement in schema {
        run(&one, statement).await;
    }
    Some((database, one, other))
}

/// Runs one bare statement on the writer.
async fn run(db: &Database, statement: &'static str) -> u64 {
    query(statement)
        .execute(db.writer())
        .await
        .unwrap_or_else(|error| panic!("{statement}: {error}"))
        .rows_affected()
}

async fn number(db: &Database, query: &'static str) -> i64 {
    query_scalar::<i64>(query)
        .fetch_one(db.pool())
        .await
        .expect(query)
}

/// Waits until a connection waits for the write lock. False when none does in
/// five seconds: then nothing holds that statement off.
async fn waits_for_the_lock(db: &Database) -> bool {
    for _ in 0..500 {
        let waiting = number(
            db,
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        );
        if waiting.await > 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

const COUNTER: &[&str] = &[
    "CREATE TABLE counter (n BIGINT NOT NULL)",
    "INSERT INTO counter VALUES (0)",
];

/// For a request, the wait for the write lock is one for a connection it can use,
/// whichever way it writes.
#[tokio::test]
async fn a_wait_for_the_write_lock_is_not_a_query() {
    const PAUSE: Duration = Duration::from_millis(60);
    const WRITE: &str = "UPDATE counter SET n = n + 1";
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    let writer = other.writer();
    let ways: [(&str, BoxFuture<'_, Result<(), sqlx::Error>>); 5] = [
        (
            "a bare write",
            async { query(WRITE).execute(writer).await.map(drop) }.boxed(),
        ),
        (
            "a bare write that answers",
            async {
                let write = query_scalar::<i64>("UPDATE counter SET n = n + 1 RETURNING n");
                write.fetch_all(writer).await.map(drop)
            }
            .boxed(),
        ),
        (
            "a bare write on a connection",
            async {
                let mut conn = writer.acquire().await?;
                query(WRITE).execute(&mut conn).await.map(drop)
            }
            .boxed(),
        ),
        (
            "a transaction",
            async { writer.begin_write().await?.rollback().await }.boxed(),
        ),
        (
            "a transaction on a connection",
            async { writer.acquire().await?.begin().await?.rollback().await }.boxed(),
        ),
    ];
    for (way, work) in ways {
        let tx = one.writer().begin_write().await.expect("begin");
        let release = async {
            let waited = waits_for_the_lock(&one).await;
            tokio::time::sleep(PAUSE).await;
            tx.rollback().await.expect("rollback");
            waited
        };
        let ((done, time), waited) = tokio::join!(measure(work), release);
        done.unwrap_or_else(|error| panic!("{way}: {error}"));
        assert!(waited, "{way} did not wait");
        // The two never overlap, so none of the wait is in `query`.
        assert!(time.connection_wait >= PAUSE, "{way}: {time:?}");
    }
}

/// Two servers read a row and write what they made of it, many times at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_update_is_lost_between_two_servers() {
    const EACH: i64 = 100;
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    let count = async |db: Database| {
        for _ in 0..EACH {
            let mut tx = db.writer().begin_write().await.expect("begin");
            let n: i64 = query_scalar("SELECT n FROM counter")
                .fetch_one(&mut *tx)
                .await
                .expect("read");
            query("UPDATE counter SET n = $1")
                .bind(n + 1)
                .execute(&mut *tx)
                .await
                .expect("write");
            tx.commit().await.expect("commit");
        }
    };
    tokio::join!(count(one.clone()), count(other));
    assert_eq!(number(&one, "SELECT n FROM counter").await, 2 * EACH);
}

/// A single statement in no transaction, sent between another server's read and
/// write of the row, is not undone by that write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bare_write_waits_for_another_servers_transaction() {
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    let mut tx = one.writer().begin_write().await.expect("begin");
    let n: i64 = query_scalar("SELECT n FROM counter")
        .fetch_one(&mut *tx)
        .await
        .expect("read");
    let bare = tokio::spawn(async move { run(&other, "UPDATE counter SET n = n + 5").await });
    let waited = waits_for_the_lock(&one).await;
    query("UPDATE counter SET n = $1")
        .bind(n + 1)
        .execute(&mut *tx)
        .await
        .expect("write");
    tx.commit().await.expect("commit");
    assert_eq!(bare.await.expect("the bare write"), 1);
    assert_eq!(number(&one, "SELECT n FROM counter").await, 6);
    assert!(waited, "the bare write did not wait");
}

/// The writer's other ways to write wait too: a statement or a transaction on a
/// connection taken from it, and a transaction begun as one that reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whatever_writes_on_the_writer_waits() {
    async fn add_one(conn: &mut sql::Conn<'_>) {
        query("UPDATE counter SET n = n + 1")
            .execute(conn)
            .await
            .expect("write");
    }
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    for way in ["a statement", "a transaction", "the pool's transaction"] {
        let held = one.writer().begin_write().await.expect("begin");
        let db = other.clone();
        let write = tokio::spawn(async move {
            if way == "the pool's transaction" {
                let mut tx = db.writer().begin().await.expect("begin");
                add_one(&mut tx).await;
                return tx.commit().await;
            }
            let mut conn = db.writer().acquire().await.expect("connection");
            if way == "a statement" {
                add_one(&mut conn).await;
                return Ok(());
            }
            let mut tx = conn.begin().await.expect("begin");
            add_one(&mut tx).await;
            tx.commit().await
        });
        let waited = waits_for_the_lock(&one).await;
        held.commit().await.expect("commit");
        write.await.expect("the write").expect("commit");
        assert!(waited, "{way} did not wait");
    }
    assert_eq!(number(&one, "SELECT n FROM counter").await, 3);
}

/// A bare statement decides on what it reads elsewhere, so it has to wait before
/// it reads: a lock taken once it runs (a trigger's) comes too late.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bare_delete_sees_what_another_server_was_writing() {
    let Some((_database, one, other)) = two_servers(&[
        "CREATE TABLE parents (id BIGINT PRIMARY KEY)",
        "CREATE TABLE children (parent BIGINT NOT NULL)",
        "INSERT INTO parents VALUES (1)",
    ])
    .await
    else {
        return;
    };
    let mut tx = one.writer().begin_write().await.expect("begin");
    query("INSERT INTO children VALUES (1)")
        .execute(&mut *tx)
        .await
        .expect("write");
    let bare = tokio::spawn(async move {
        run(
            &other,
            "DELETE FROM parents WHERE NOT EXISTS (SELECT 1 FROM children WHERE parent = id)",
        )
        .await
    });
    let waited = waits_for_the_lock(&one).await;
    tx.commit().await.expect("commit");
    assert_eq!(bare.await.expect("the bare delete"), 0);
    assert_eq!(number(&one, "SELECT count(*) FROM parents").await, 1);
    assert!(waited, "the bare delete did not wait");
}

/// However a write transaction ends, the next server gets the lock: dropped, as
/// by a `?` before its commit, after a statement that failed too, or given up
/// while it still waited, as when a client hangs up.
#[tokio::test]
async fn an_abandoned_transaction_gives_the_lock_back() {
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    let write = async |db: &Database| {
        let tx = tokio::time::timeout(Duration::from_secs(5), db.writer().begin_write()).await;
        tx.expect("the lock is free").expect("begin")
    };
    for (statement, fails) in [("SELECT 1", false), ("SELECT 1 / 0", true)] {
        let mut tx = write(&one).await;
        let ran = query(statement).execute(&mut *tx).await;
        assert_eq!(ran.is_err(), fails);
        drop(tx);
        write(&other).await.commit().await.expect("commit");
    }
    let held = write(&one).await;
    let waiting = other.writer().begin_write();
    let given_up = tokio::time::timeout(Duration::from_millis(100), waiting).await;
    assert!(given_up.is_err(), "it did not wait");
    held.commit().await.expect("commit");
    write(&one).await.commit().await.expect("commit");
    write(&other).await.commit().await.expect("commit");
}

/// The reads of one transaction see the same rows, whatever is committed between
/// them, and it does not write.
#[tokio::test]
async fn a_read_transaction_sees_one_state() {
    const READ: &str = "SELECT n FROM counter";
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    let mut conn = one.pool().acquire().await.expect("connection");
    let on_conn = conn.begin().await.expect("begin");
    let on_pool = one.pool().begin().await.expect("begin");
    for mut tx in [on_conn, on_pool] {
        let mut seen = Vec::new();
        for _ in 0..2 {
            let n: i64 = query_scalar(READ).fetch_one(&mut *tx).await.expect("read");
            seen.push(n);
            run(&other, "UPDATE counter SET n = n + 1").await;
        }
        assert_eq!(seen[0], seen[1]);
        let write = query("UPDATE counter SET n = 0").execute(&mut *tx).await;
        assert!(write.is_err(), "it holds no lock");
    }
    assert_eq!(number(&one, READ).await, 4);
}

/// The session of `pool`'s only connection, once that is back in the pool.
async fn session(pool: &sql::Pool) -> i32 {
    let pid = query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pool)
        .await
        .expect("read");
    let back = async {
        while pool.num_idle() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let back = tokio::time::timeout(Duration::from_secs(5), back).await;
    back.expect("the connection is back in the pool");
    assert_eq!(pool.size(), 1);
    pid
}

/// Ends the session `pid`, as a restart of the database server does.
async fn terminate(db: &Database, pid: i32) {
    // Every integer is bound as 64 bits, which this function does not take.
    let ended: bool = query_scalar("SELECT pg_terminate_backend($1::integer, 5000)")
        .bind(pid)
        .fetch_one(db.pool())
        .await
        .expect("terminate");
    assert!(ended, "session {pid} is still there");
}

/// A pooled connection cut off while it was idle is replaced, and nothing fails.
#[tokio::test]
async fn a_connection_that_died_idle_is_replaced() {
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    let mut waited = false;
    for pool in [one.pool(), one.writer()] {
        let died = session(pool).await;
        terminate(&other, died).await;
        // Longer than `PING_AFTER_IDLE`.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let (replaced, time) = measure(session(pool)).await;
        assert_ne!(replaced, died);
        waited |= time.connection_wait > time.query;
    }
    // For a request, the ping and the new connection are a wait. They take longer than
    // the one read, but a busy machine can stop either: one of the two times will do.
    assert!(waited);
}

/// The writer's connection cut off in use fails that write, and the next one
/// works.
#[tokio::test]
async fn a_writer_that_died_in_use_fails_one_write() {
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    let add = "UPDATE counter SET n = n + 1";
    let mut tx = one.writer().begin_write().await.expect("begin");
    let pid: i32 = query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .expect("read");
    terminate(&other, pid).await;
    let failed = query(add).execute(&mut *tx).await;
    failed.expect_err("the session is gone");
    drop(tx);
    assert_eq!(run(&one, add).await, 1);
    // The same for a bare write, unless a slow host sends it so late that the
    // connection is pinged first.
    let idle_at_most = Instant::now();
    terminate(&other, session(one.writer()).await).await;
    let failed = query(add).execute(one.writer()).await;
    assert!(failed.is_err() || idle_at_most.elapsed() >= Duration::from_secs(1));
    assert_eq!(run(&one, add).await, 1);
}

/// Reads never wait for the lock, on the writer included.
#[tokio::test]
async fn reads_do_not_wait_for_the_write_lock() {
    let Some((_database, one, other)) = two_servers(COUNTER).await else {
        return;
    };
    let tx = one.writer().begin_write().await.expect("begin");
    let read = async {
        let sql = "\n  select n FROM counter";
        let on_pool: i64 = query_scalar(sql)
            .fetch_one(other.writer())
            .await
            .expect("read");
        let mut conn = other.writer().acquire().await.expect("connection");
        let on_conn: Vec<i64> = query_scalar(sql).fetch_all(&mut conn).await.expect("read");
        (on_pool, on_conn)
    };
    let read = tokio::time::timeout(Duration::from_secs(5), read).await;
    assert_eq!(read.expect("no wait"), (0, vec![0]));
    tx.rollback().await.expect("rollback");
    // `VACUUM` refuses to run in a transaction, so it gets none.
    run(&one, "VACUUM counter").await;
}

/// A statement that failed takes the whole transaction with it, so a commit
/// after it must not look like success.
#[tokio::test]
async fn a_commit_after_an_ignored_error_is_an_error() {
    let Some((_database, db, _)) = two_servers(COUNTER).await else {
        return;
    };
    for fails in [
        "SELECT n / 0 FROM counter",
        "INSERT INTO counter VALUES (NULL)",
    ] {
        let mut tx = db.writer().begin_write().await.expect("begin");
        query("UPDATE counter SET n = 7")
            .execute(&mut *tx)
            .await
            .expect("write");
        assert!(query(fails).execute(&mut *tx).await.is_err());
        let error = tx.commit().await.expect_err("nothing was kept");
        assert!(error.to_string().contains("nothing of it was kept"));
        assert_eq!(number(&db, "SELECT n FROM counter").await, 0, "{fails}");
    }
    // As rows are read, too.
    let mut tx = db.writer().begin_write().await.expect("begin");
    let read: Result<Vec<sql::Row>, _> = query("SELECT n / 0 FROM counter")
        .fetch(&mut *tx)
        .try_collect()
        .await;
    assert!(read.is_err());
    let one = query("SELECT 1").fetch_optional(&mut *tx).await;
    assert!(one.is_err(), "the transaction is over");
    assert!(tx.commit().await.is_err());
    // An error of this side's making is none of the server's.
    let mut tx = db.writer().begin_write().await.expect("begin");
    let none = query("SELECT n FROM counter WHERE n < 0")
        .fetch_one(&mut *tx)
        .await;
    assert!(matches!(none, Err(sqlx::Error::RowNotFound)));
    tx.commit().await.expect("commit");
}

/// The same inside a savepoint that is rolled back leaves the rest to commit;
/// a savepoint's own commit is refused like the transaction's.
#[tokio::test]
async fn a_failure_undone_with_its_savepoint_does_not_count() {
    let Some((_database, db, _)) = two_servers(COUNTER).await else {
        return;
    };
    let mut tx = db.writer().begin_write().await.expect("begin");
    query("UPDATE counter SET n = 7")
        .execute(&mut *tx)
        .await
        .expect("write");
    for commits in [false, true] {
        let mut savepoint = tx.begin().await.expect("savepoint");
        let failed = query("INSERT INTO counter VALUES (NULL)")
            .execute(&mut *savepoint)
            .await;
        assert!(failed.is_err());
        if commits {
            savepoint.commit().await.expect_err("nothing was kept");
        } else {
            savepoint.rollback().await.expect("rollback");
        }
    }
    let mut savepoint = tx.begin().await.expect("savepoint");
    query("UPDATE counter SET n = n + 1")
        .execute(&mut *savepoint)
        .await
        .expect("write");
    savepoint.commit().await.expect("release");
    tx.commit().await.expect("commit");
    assert_eq!(number(&db, "SELECT n FROM counter").await, 8);
    // No savepoint can begin in a transaction that is over.
    let mut tx = db.writer().begin_write().await.expect("begin");
    assert!(query("SELECT 1 / 0").execute(&mut *tx).await.is_err());
    assert!(tx.begin().await.is_err());
    assert!(tx.commit().await.is_err());
}

/// Every kind of value goes in and comes out, NULL among them, through every way
/// to read, and a bare write on the writer returns its rows.
#[tokio::test]
async fn values_round_trip() {
    type Values = (bool, i32, i64, f64, String, Vec<u8>);
    type Nulls = (
        Option<bool>,
        Option<i32>,
        Option<i64>,
        Option<f64>,
        Option<String>,
        Option<Vec<u8>>,
    );
    const INSERT: &str = "INSERT INTO v VALUES ($1, $2, $3, $4, $5, $6) RETURNING *";
    const READ: &str = "SELECT * FROM v";
    let Some((_database, db, _)) = two_servers(&[
        "CREATE TABLE v (a BOOLEAN, b INTEGER, c BIGINT, d DOUBLE PRECISION, e TEXT, f BYTEA)",
    ])
    .await
    else {
        return;
    };
    let values: Values = (true, 7, 1 << 40, 0.5, "é".to_owned(), vec![0, 255]);
    let insert = || {
        query_as::<Values>(INSERT)
            .bind(true)
            .bind(7)
            .bind(1_i64 << 40)
            .bind(0.5)
            .bind("é")
            .bind(vec![0_u8, 255])
    };
    assert_eq!(insert().fetch_one(db.writer()).await.expect("one"), values);
    let all = insert().fetch_all(db.writer()).await.expect("all");
    assert_eq!(all, std::slice::from_ref(&values));
    let mut conn = db.writer().acquire().await.expect("connection");
    assert_eq!(
        insert().fetch_optional(&mut conn).await.expect("optional"),
        Some(values.clone())
    );
    let streamed: Vec<Values> = insert()
        .fetch(&mut conn)
        .try_collect()
        .await
        .expect("stream");
    assert_eq!(streamed, std::slice::from_ref(&values));
    drop(conn);
    let nulls: Nulls = query_as(INSERT)
        .bind(None::<bool>)
        .bind(None::<i32>)
        .bind(None::<i64>)
        .bind(None::<f64>)
        .bind(None::<&str>)
        .bind(None::<Vec<u8>>)
        .fetch_one(db.writer())
        .await
        .expect("nulls");
    assert_eq!(nulls, (None, None, None, None, None, None));
    let nan: Option<f64> = query_scalar("SELECT $1")
        .bind(f64::NAN)
        .fetch_one(db.pool())
        .await
        .expect("NaN");
    assert_eq!(nan, None, "as SQLite stores it");
    assert_eq!(run(&db, "DELETE FROM v WHERE a IS NULL").await, 1);

    // The reader pool, its connections and its transactions.
    let mut tx = db.pool().begin().await.expect("begin");
    let in_tx: Vec<Values> = query_as(READ).fetch_all(&mut *tx).await.expect("tx");
    tx.rollback().await.expect("rollback");
    let mut conn = db.pool().acquire().await.expect("connection");
    let on_conn: Vec<Values> = query_as(READ)
        .fetch_all(&mut conn)
        .await
        .expect("connection");
    assert!(conn.cached_statements_size() > 0);
    let mut tx = conn.begin().await.expect("begin");
    let row = query(READ).fetch_one(&mut *tx).await.expect("row");
    tx.commit().await.expect("commit");
    assert_eq!((in_tx, on_conn), (vec![values.clone(); 4], vec![values; 4]));
    assert_eq!(row.get::<i64, _>("c"), 1 << 40);
    assert_eq!(row.try_get::<String, _>(4).expect("text"), "é");
    assert!(row.try_get::<i64, _>("e").is_err(), "text is no number");
}

/// One text binds an `i32` here and an `i64` there on one connection, whichever
/// comes first, the `i32` NULL too.
#[tokio::test]
async fn one_text_takes_either_integer() {
    type Bound = fn(&'static str) -> sql::Query<'static>;
    let Some((_database, db, _)) =
        two_servers(&["CREATE TABLE n (a INTEGER, b BIGINT, c INTEGER)"]).await
    else {
        return;
    };
    let narrow: Bound = |text| query(text).bind(-7_i32).bind(i32::MAX).bind(None::<i32>);
    let wide: Bound = |text| {
        query(text)
            .bind(-7_i64)
            .bind(i64::from(i32::MAX))
            .bind(3_i64)
    };
    let mut conn = db.writer().acquire().await.expect("connection");
    for (text, binds) in [
        ("INSERT INTO n VALUES ($1, $2, $3)", [narrow, wide]),
        (
            "INSERT INTO n (a, b, c) VALUES ($1, $2, $3)",
            [wide, narrow],
        ),
    ] {
        for bind in binds {
            bind(text).execute(&mut conn).await.expect(text);
        }
    }
    drop(conn);
    for stored in [
        "SELECT count(*) FROM n WHERE a = -7 AND b = 2147483647 AND c IS NULL",
        "SELECT count(*) FROM n WHERE a = -7 AND b = 2147483647 AND c = 3",
    ] {
        assert_eq!(number(&db, stored).await, 2, "{stored}");
    }
}

/// PostgreSQL's text holds no NUL, and U+FFFD stands for it. As on SQLite, a value
/// with one finds itself, as text and in a JSON list, and never the one without it.
#[tokio::test]
async fn a_nul_character_makes_another_value() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    for (db, stands_for_nul) in [
        (sqlite_test_db().await, "\0"),
        (database.open().await, "\u{FFFD}"),
    ] {
        let keys = ["a-b", "\0a-b", "a\0-b", "a-b\0"];
        for key in keys {
            sql::query(r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, ?2)"#)
                .bind(key)
                .bind(key.to_owned())
                .execute(db.writer())
                .await
                .expect("stored");
        }
        for key in keys {
            let as_text: Vec<(String, String)> =
                sql::query_as(r#"SELECT "Key", "Value" FROM "FerrofinMeta" WHERE "Key" = ?1"#)
                    .bind(key)
                    .fetch_all(db.pool())
                    .await
                    .expect("as text");
            let in_a_list: Vec<(String, String)> = sql::query_as(
                r#"SELECT "Key", "Value" FROM "FerrofinMeta"
                   WHERE "Key" IN (SELECT value FROM json_each(?1))"#,
            )
            .bind(serde_json::to_string(&[key]).expect("list"))
            .fetch_all(db.pool())
            .await
            .expect("in a list");
            let stored = key.replace('\0', stands_for_nul);
            let itself = vec![(stored.clone(), stored)];
            assert_eq!(
                (as_text, in_a_list),
                (itself.clone(), itself),
                "{key:?}, stored with {stands_for_nul:?}"
            );
        }
    }
}

/// What the metrics sampler and the health check ask of the handle, and what
/// only SQLite can do: an error, never a panic.
#[tokio::test]
async fn the_handle_answers_on_postgresql() {
    let Some((_database, db, _)) = two_servers(COUNTER).await else {
        return;
    };
    db.can_connect().await.expect("answers");
    assert_eq!(db.backend(), sql::Backend::Postgres);
    // Jellyfin has no PostgreSQL database to adopt.
    assert_eq!(db.adoption_state().await.expect("answers"), None);
    let applied = db.jellyfin_migration_applied("20260915120000_MigrateRatingLevels");
    assert!(!applied.await.expect("answers"));
    let held = db.pool().acquire().await.expect("connection");
    let size = db.pool().size();
    assert!(size >= 1);
    assert!(db.pool().num_idle() < usize::try_from(size).expect("small"));
    drop(held);

    let file = std::path::Path::new("never-written.db");
    for refused in [
        db.snapshot_to(file).await.err(),
        db.snapshot_once("db.pre-test").await.err(),
        db.truncate_wal().await.err(),
        db.sqlite_pool().err(),
        db.sqlite_writer().err(),
    ] {
        assert!(matches!(refused, Some(DbError::SqliteOnly)), "{refused:?}");
    }
    assert!(!file.exists());
    let foreign = db
        .run_migrations()
        .await
        .expect_err("a table of the test's");
    assert!(foreign.to_string().contains("`counter`"), "{foreign}");

    db.close().await;
    assert!(db.is_closed() && db.writer().is_closed());
}

/// A statement with a text of its own for PostgreSQL runs that one there, whichever
/// way it is made, and the writer takes it for the write it is.
#[tokio::test]
async fn a_text_written_for_postgres_runs_in_place_of_the_other() {
    const SQLITE: &str = "PRAGMA nothing";
    const ADD: &str = "UPDATE counter SET n = n + $1 RETURNING n";
    let Some((_database, db, _other)) = two_servers(COUNTER).await else {
        return;
    };
    let added = sql::query(SQLITE).on_postgres(ADD).bind(1_i64);
    let added = added.execute(db.writer()).await.expect("add");
    assert_eq!(added.rows_affected(), 1);
    let read = sql::query_as::<(i64,)>(SQLITE).on_postgres(ADD).bind(2_i64);
    assert_eq!(read.fetch_one(db.writer()).await.expect("a row"), (3,));
    let read = sql::query_scalar::<i64>(SQLITE)
        .on_postgres(ADD)
        .bind(4_i64);
    assert_eq!(read.fetch_all(db.writer()).await.expect("rows"), [7]);
}

/// A statement in SQLite's spelling runs as PostgreSQL's text, whatever it runs on
/// and however it is read, and one that is built too.
#[tokio::test]
async fn a_statement_written_for_sqlite_runs() {
    const INSERT: &str = "INSERT OR IGNORE INTO names (name) VALUES (?1), (?2), (?1)";
    const FIND: &str = "SELECT name FROM names WHERE name = ?1 COLLATE NOCASE AND ?2 IS NOT ?3";
    let names = &["CREATE TABLE names (name TEXT COLLATE \"C\" PRIMARY KEY)"];
    let Some((_database, db, _other)) = two_servers(names).await else {
        return;
    };
    let mut tx = db.writer().begin_write().await.expect("begin");
    let insert = sql::query(INSERT).bind("Ab").bind("c%");
    let added = insert.execute(&mut *tx).await.expect("insert");
    assert_eq!(added.rows_affected(), 2);
    tx.commit().await.expect("commit");

    let find = || {
        sql::query_scalar::<String>(FIND)
            .bind("aB")
            .bind(1_i64)
            .bind(None::<i64>)
    };
    assert_eq!(find().fetch_one(db.pool()).await.expect("a name"), "Ab");
    let found = find().fetch_all(db.pool()).await.expect("the names");
    assert_eq!(found, ["Ab"]);

    let mut built = sql::QueryBuilder::new("SELECT name FROM names WHERE name IN (");
    let mut list = built.separated(", ");
    for name in ["Ab", "c%", "d"] {
        list.push_bind(name);
    }
    built
        .push(") AND name LIKE ")
        .push_bind("C%")
        .push(" LIMIT -1");
    let found: Vec<String> = built
        .build_query_scalar()
        .fetch_all(db.pool())
        .await
        .expect("the names");
    assert_eq!(found, ["c%"]);
}

/// A statement no rule renders fails with the reason and sends nothing: the
/// transaction it is in goes on.
#[tokio::test]
async fn a_statement_that_does_not_render_fails_alone() {
    const UNKNOWN: &str = "UPDATE counter SET n = nothing_known(n)";
    let Some((_database, db, _other)) = two_servers(COUNTER).await else {
        return;
    };
    let mut tx = db.writer().begin_write().await.expect("begin");
    let executed = sql::query(UNKNOWN).execute(&mut *tx).await.map(|_| ());
    let read = sql::query(UNKNOWN)
        .fetch_optional(&mut *tx)
        .await
        .map(|_| ());
    let streamed = sql::query(UNKNOWN).fetch_all(&mut *tx).await.map(|_| ());
    for failed in [executed, read, streamed] {
        let error = failed.expect_err("no rule").to_string();
        assert!(error.contains("the function nothing_known"), "{error}");
    }
    let added = sql::query("UPDATE counter SET n = n + 1");
    added.execute(&mut *tx).await.expect("the next one");
    tx.commit().await.expect("commit");
    assert_eq!(number(&db, "SELECT n FROM counter").await, 1);
}
