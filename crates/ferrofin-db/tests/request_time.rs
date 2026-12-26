//! How long a request used the database ([`ferrofin_db::request_time`]): what counts
//! as a query, what as a wait for a connection, and what as neither.
//!
//! Where the wait ends rests on the order in which sqlx's drivers work: they take a
//! statement's binds once they have its connection. An sqlx that does it earlier
//! fails [`a_statement_waits_until_it_has_its_connection`], one that does it later
//! fails [`a_statement_that_runs_is_not_waiting`].

use std::time::{Duration, Instant};

use ferrofin_db::request_time::{RequestTime, inherited, measure};
use ferrofin_db::test_support::{file_db, test_db};
use ferrofin_db::{Database, sql};
use futures_util::future::{BoxFuture, FutureExt as _};
use futures_util::stream::{BoxStream, StreamExt as _, TryStreamExt as _};

/// How long a test waits or runs, far longer than any statement of it takes.
const PAUSE: Duration = Duration::from_millis(60);

const NO_BINDS: &str = "SELECT 1";
const TWO_BINDS: &str = "SELECT 1 WHERE ?1 < ?2";
/// PostgreSQL gets the list as one array, so its binds are not one by one.
const A_LIST: &str = "SELECT 1 WHERE 1 IN (?1, ?2)";
const A_WRITE: &str = r#"DELETE FROM "ActivityLogs" WHERE "Id" = ?1"#;

type Work<'a> = BoxFuture<'a, Result<(), sqlx::Error>>;

/// A statement that takes far longer than getting a free connection does.
fn slow() -> sql::Query<'static> {
    sql::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500000)
         SELECT COUNT(*) FROM n",
    )
    .on_postgres("SELECT pg_sleep(0.06)")
}

/// Three rows, so that the read is not over with the first.
fn rows(pool: &sql::Pool) -> BoxStream<'_, Result<i64, sqlx::Error>> {
    sql::query_scalar("SELECT CAST(1 AS BIGINT) UNION ALL SELECT 2 UNION ALL SELECT 3").fetch(pool)
}

/// A read that takes [`PAUSE`], most of it spent by its caller.
async fn read_for_a_pause(db: Database) {
    let mut rows = rows(db.pool());
    rows.next().await.expect("a row").expect("a number");
    tokio::time::sleep(PAUSE).await;
}

/// How long `work` took as a request, and how long it used the database.
async fn timed(work: impl Future<Output = ()>) -> (Duration, RequestTime) {
    let start = Instant::now();
    let ((), time) = measure(work).await;
    (start.elapsed(), time)
}

/// The writer has one connection, on both databases. While that is out, whatever
/// needs it waits, with binds and without, and is not running.
#[tokio::test]
async fn a_statement_waits_until_it_has_its_connection() {
    let db = test_db().await;
    let writer = db.writer();
    let ways: [(&str, Work<'_>); 11] = [
        (
            "execute",
            async { sql::query(NO_BINDS).execute(writer).await.map(drop) }.boxed(),
        ),
        (
            "fetch_optional",
            async { sql::query(NO_BINDS).fetch_optional(writer).await.map(drop) }.boxed(),
        ),
        (
            "fetch_all",
            async { sql::query(NO_BINDS).fetch_all(writer).await.map(drop) }.boxed(),
        ),
        (
            "fetch",
            async {
                sql::query(NO_BINDS)
                    .fetch(writer)
                    .try_next()
                    .await
                    .map(drop)
            }
            .boxed(),
        ),
        (
            "fetch_all with binds",
            async {
                let read = sql::query(TWO_BINDS).bind(1_i64).bind(2_i64);
                read.fetch_all(writer).await.map(drop)
            }
            .boxed(),
        ),
        (
            "fetch_all with a list",
            async {
                let read = sql::query(A_LIST).bind(1_i64).bind(2_i64);
                read.fetch_all(writer).await.map(drop)
            }
            .boxed(),
        ),
        (
            "fetch_all planned each time",
            async {
                let mut read = sql::QueryBuilder::new("SELECT 1 WHERE 1 = ");
                read.push_bind(1_i64).plan_each_time();
                read.build().fetch_all(writer).await.map(drop)
            }
            .boxed(),
        ),
        (
            "a write with a bind",
            async {
                sql::query(A_WRITE)
                    .bind(1_i64)
                    .execute(writer)
                    .await
                    .map(drop)
            }
            .boxed(),
        ),
        (
            "acquire",
            async { writer.acquire().await.map(drop) }.boxed(),
        ),
        ("begin", async { writer.begin().await.map(drop) }.boxed()),
        (
            "begin_write",
            async { writer.begin_write().await.map(drop) }.boxed(),
        ),
    ];
    for (way, work) in ways {
        let held = writer.acquire().await.expect("the one connection");
        let release = async {
            tokio::time::sleep(PAUSE).await;
            drop(held);
        };
        let ((done, ()), time) = measure(async { tokio::join!(work, release) }).await;
        done.unwrap_or_else(|error| panic!("{way}: {error}"));
        // The two never overlap, so none of the wait is in `query`.
        assert!(time.connection_wait >= PAUSE, "{way}: {time:?}");
    }
}

/// With a connection free, the time of a statement is its own, however it is run.
#[tokio::test]
async fn a_statement_that_runs_is_not_waiting() {
    let db = test_db().await;
    // The writer has one connection, already open. sqlx gives a connection back in a task
    // of its own, so the readers' pool has none right after a statement and opens another,
    // which can take longer than the statement.
    let writer = db.writer();
    let ways: [(&str, Work<'_>); 3] = [
        (
            "execute",
            async { slow().execute(writer).await.map(drop) }.boxed(),
        ),
        (
            "fetch_optional",
            async { slow().fetch_optional(writer).await.map(drop) }.boxed(),
        ),
        (
            "fetch_all",
            async { slow().fetch_all(writer).await.map(drop) }.boxed(),
        ),
    ];
    for (way, work) in ways {
        let (done, time) = measure(work).await;
        done.unwrap_or_else(|error| panic!("{way}: {error}"));
        assert!(time.query > time.connection_wait, "{way}: {time:?}");
    }
    let (_, time) = timed(read_for_a_pause(db.clone())).await;
    assert!(time.query >= PAUSE, "a stream: {time:?}");
}

/// What runs on a connection the request already has waits for none, a
/// transaction's `COMMIT` and savepoint among it.
#[tokio::test]
async fn a_statement_on_a_held_connection_never_waits() {
    let db = test_db().await;
    let mut conn = db.pool().acquire().await.expect("a connection");
    let (done, time) = measure(async {
        sql::query(NO_BINDS).execute(&mut conn).await?;
        let read = sql::query(TWO_BINDS).bind(1_i64).bind(2_i64);
        read.fetch_all(&mut conn).await?;
        conn.begin().await?.commit().await
    })
    .await;
    done.expect("on a connection");
    assert_eq!(time.connection_wait, Duration::ZERO, "on a connection");
    assert!(time.query > Duration::ZERO, "on a connection");
    drop(conn);

    let mut tx = db.writer().begin_write().await.expect("begin");
    let (done, time) = measure(async {
        sql::query(NO_BINDS).fetch_optional(&mut *tx).await?;
        sql::query(A_WRITE).bind(1_i64).execute(&mut *tx).await?;
        tx.begin().await?.rollback().await?;
        tx.commit().await
    })
    .await;
    done.expect("in a transaction");
    assert_eq!(time.connection_wait, Duration::ZERO, "in a transaction");
    assert!(time.query > Duration::ZERO, "in a transaction");
}

/// The time is the request's: statements side by side do not add up.
#[tokio::test]
async fn overlapping_statements_count_once() {
    let folder = tempfile::tempdir().expect("a folder");
    let db = file_db(&folder.path().join("jellyfin.db")).await;
    let (elapsed, time) = timed(async {
        let mut one = rows(db.pool());
        one.next().await.expect("a row").expect("a number");
        // Of the other pool: this one may have a single connection.
        let mut other = rows(db.writer());
        other.next().await.expect("a row").expect("a number");
        tokio::time::sleep(PAUSE).await;
        drop(one);
        tokio::time::sleep(PAUSE).await;
        drop(other);
    })
    .await;
    assert!(time.query >= 2 * PAUSE, "{time:?}");
    assert!(
        time.query + time.connection_wait <= elapsed,
        "{time:?} of {elapsed:?}"
    );
}

/// Nothing is counted once a statement is over, whichever way it ended. What each
/// way leaves is kept through the pause.
#[tokio::test]
async fn a_statement_that_is_over_counts_no_longer() {
    /// How long the request used the database without `work`'s pause after it.
    async fn paused<T>(way: &str, work: impl Future<Output = T>) -> RequestTime {
        let (elapsed, time) = timed(async {
            let left = work.await;
            tokio::time::sleep(PAUSE).await;
            drop(left);
        })
        .await;
        let used = time.query + time.connection_wait;
        assert!(used > Duration::ZERO, "{way} was not counted");
        assert!(used + PAUSE <= elapsed, "{way}: {time:?} of {elapsed:?}");
        time
    }

    let db = test_db().await;
    paused("a stream read to its end", async {
        let mut rows = rows(db.pool());
        while rows.next().await.is_some() {}
        rows
    })
    .await;
    paused("a stream dropped early", async {
        rows(db.pool())
            .next()
            .await
            .expect("a row")
            .expect("a number")
    })
    .await;
    let idle = Box::pin(async { db.writer().begin_write().await.expect("begin") });
    paused("a transaction with nothing to do", idle).await;
    paused("a statement that fails", async {
        let missing = "SELECT 1 FROM missing_table";
        let failed = sql::query(missing).execute(db.pool()).await;
        failed.expect_err("execute");
        let failed = sql::query(missing).fetch_optional(db.pool()).await;
        failed.expect_err("fetch_optional");
        let failed = sql::query(missing).fetch_all(db.pool()).await;
        failed.expect_err("fetch_all");
    })
    .await;

    let held = db.writer().acquire().await.expect("the one connection");
    let time = paused("a wait given up", async {
        let waiting = sql::query(NO_BINDS).execute(db.writer());
        let given_up = tokio::time::timeout(PAUSE, waiting).await;
        given_up.expect_err("the connection was free");
    })
    .await;
    assert!(time.connection_wait >= PAUSE, "a wait given up: {time:?}");
    drop(held);
    paused("a statement given up", async {
        let running = slow().execute(db.pool());
        assert!(running.now_or_never().is_none(), "the statement was done");
    })
    .await;
}

/// A task that the request starts is not the request, unless it gets the clock.
#[tokio::test]
async fn only_a_task_with_the_clock_counts() {
    let db = test_db().await;
    let (_, time) = timed(async {
        let task = tokio::spawn(inherited(read_for_a_pause(db.clone())));
        task.await.expect("the task");
    })
    .await;
    assert!(time.query >= PAUSE, "{time:?}");

    let (_, time) = timed(async {
        let task = tokio::spawn(read_for_a_pause(db.clone()));
        task.await.expect("the task");
    })
    .await;
    assert_eq!(time, RequestTime::default());

    // Outside a request there is none to hand on.
    inherited(read_for_a_pause(db)).await;
}
