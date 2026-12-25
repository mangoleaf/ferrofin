//! A statement of the statement type ([`ferrofin_db::sql`]) allocates no more
//! than the same one through sqlx, nor does one its builder put together.
//!
//! The statement type keeps typed binds and encodes them when it runs, where
//! sqlx encodes each as it is bound. A second list of binds, a second copy of
//! their text or a copy of the SQL would cost every point lookup of a request.
//! This binary counts the heap allocations a lookup makes on its own thread,
//! with its own global allocator, both ways, on one connection. The statement is
//! already prepared there, but for `a_release_build_renders_nothing_on_sqlite`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::future::poll_fn;
use std::pin::pin;

use ferrofin_db::sql;
use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};

thread_local! {
    /// This thread's allocations (and reallocations) while it is counting,
    /// `None` while it is not. Per thread, so tests running side by side in
    /// one process (`cargo test`) never count each other's.
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

/// The system allocator, counting what the current thread allocates while
/// it is counting. The database's worker thread is never counted.
struct Counting;

impl Counting {
    fn count() {
        // `try_with`: the slot is gone while the thread is being torn down.
        let _ = ALLOCATIONS.try_with(|count| {
            if let Some(n) = count.get() {
                count.set(Some(n + 1));
            }
        });
    }
}

// SAFETY: every call is forwarded unchanged to `System`; the counter is a
// const-initialised thread-local `Cell`, which never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Self::count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        Self::count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        Self::count();
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// How often each statement is run each way.
const RUNS: usize = 101;

/// The fewest runs whose median is trusted: now and then a run allocates one more
/// than the others that waited as often.
const ENOUGH: usize = 10;

/// What one run of a statement did on this thread.
#[derive(Clone, Copy)]
struct Run {
    /// How often it waited, for the pool or for the database's thread.
    waits: usize,
    allocations: usize,
}

/// Runs `statement`. What other tasks of this thread allocate while it waits, such
/// as the pool's when it takes a connection back, is not counted.
async fn counted(statement: impl Future<Output = ()>) -> Run {
    let mut statement = pin!(statement);
    let (mut waits, mut allocations) = (0, 0);
    poll_fn(|context| {
        ALLOCATIONS.with(|count| count.set(Some(0)));
        let poll = statement.as_mut().poll(context);
        allocations += ALLOCATIONS.with(|count| count.replace(None)).unwrap_or(0);
        waits += usize::from(poll.is_pending());
        poll
    })
    .await;
    Run { waits, allocations }
}

/// The median allocations through sqlx and through the statement type, of the runs
/// with the number of waits that both ways had most. A wait for a row allocates too,
/// and how often a run waits for one depends on how busy the machine is.
fn usual(shape: &str, through_sqlx: &[Run], through_sql: &[Run]) -> (usize, usize) {
    let with = |runs: &[Run], waits| {
        let runs = runs.iter().filter(|run| run.waits == waits);
        let mut counts: Vec<usize> = runs.map(|run| run.allocations).collect();
        counts.sort_unstable();
        counts
    };
    let pairs = through_sqlx.iter().map(|run| {
        let waits = run.waits;
        (with(through_sqlx, waits), with(through_sql, waits))
    });
    let (theirs, ours) = pairs
        .max_by_key(|(theirs, ours)| theirs.len().min(ours.len()))
        .expect("a run");
    let fewest = theirs.len().min(ours.len());
    assert!(
        fewest >= ENOUGH,
        "{shape}: only {fewest} runs of each way have the same number of waits"
    );
    let (theirs, ours) = (theirs[theirs.len() / 2], ours[ours.len() / 2]);
    assert!(theirs > 0, "{shape}: nothing was counted");
    (theirs, ours)
}

/// Puts together a lookup of `$ids` owned ids and runs it.
macro_rules! built {
    ($library:ident, $pool:expr, $ids:expr) => {
        async {
            let mut qb =
                $library::QueryBuilder::new(r#"SELECT "Name", "Id" FROM "Things" WHERE "Id" IN ("#);
            let mut ids = qb.separated(", ");
            for _ in 0..$ids {
                ids.push_bind("id".to_owned());
            }
            qb.push(")");
            let rows: Vec<(String, String)> = qb
                .build_query_as()
                .fetch_all($pool)
                .await
                .expect("built lookup");
            assert_eq!(rows.len(), 1);
        }
    };
}

/// Runs each statement shape once and gives what it did, its constructors taken
/// from `$library` (`sqlx`, or the statement type's `sql`).
macro_rules! run_shapes {
    ($library:ident, $pool:expr) => {{
        const BY_ID: &str = r#"SELECT "Name", "Id" FROM "Things" WHERE "Id" = ?1"#;
        const RENAME: &str = r#"UPDATE "Things" SET "Name" = ?2 WHERE "Id" = ?1 AND ?3 AND ?4"#;
        let pool = $pool;
        [
            counted(async {
                let name: Option<String> = $library::query_scalar(BY_ID)
                    .bind("id".to_owned())
                    .fetch_optional(pool)
                    .await
                    .expect("lookup");
                assert_eq!(name.as_deref(), Some("name"));
            })
            .await,
            counted(async {
                let name: String = $library::query_scalar(BY_ID)
                    .bind("id")
                    .fetch_one(pool)
                    .await
                    .expect("lookup");
                assert_eq!(name, "name");
            })
            .await,
            counted(async {
                let rows: Vec<(String, String)> = $library::query_as(BY_ID)
                    .bind("id".to_owned())
                    .fetch_all(pool)
                    .await
                    .expect("rows");
                assert_eq!(rows.len(), 1);
            })
            .await,
            counted(async {
                let done = $library::query(RENAME)
                    .bind("id".to_owned())
                    .bind(Some("name".to_owned()))
                    .bind(1_i64)
                    .bind(true)
                    .execute(pool)
                    .await
                    .expect("write");
                assert_eq!(done.rows_affected(), 1);
            })
            .await,
            counted(built!($library, pool, 1)).await,
            counted(built!($library, pool, 15)).await,
        ]
    }};
}

/// The shapes [`run_shapes`] runs, in its order.
const SHAPES: [&str; 6] = [
    "a value by an owned id, as `guid_to_db` gives",
    "a value by a borrowed id",
    "a list of rows",
    "a write of four binds",
    "a built lookup by one id",
    // Where the second list of binds costs one more: see `INLINE_BINDS`.
    "a built lookup by a list of ids",
];

/// One connection to a database with one thing in it, sqlx's and the statement type's.
async fn database() -> (SqlitePool, sql::Pool) {
    let raw = SqlitePoolOptions::new()
        .max_connections(1)
        // As on the server's pools. A wait for the ping allocates nothing, so runs that
        // waited equally often would not allocate equally.
        .test_before_acquire(false)
        .connect("sqlite::memory:")
        .await
        .expect("connect");
    let pool = sql::Pool::Sqlite(raw.clone());
    for setup in [
        r#"CREATE TABLE "Things" ("Id" TEXT PRIMARY KEY, "Name" TEXT)"#,
        r#"INSERT INTO "Things" VALUES ('id', 'name')"#,
    ] {
        sql::query(setup).execute(&pool).await.expect("setup");
    }
    (raw, pool)
}

/// The first run of a statement on SQLite, when a debug build makes PostgreSQL's text
/// of the server's own to check it. A release build must not: it does not compile
/// with `sql/run_time.rs`, and this finds a text made anywhere else. CI builds
/// `ferrofin-db` as for a release and runs this by its name, which fails where there
/// is no such test:
///
/// ```bash
/// cargo nextest run -p ferrofin-db --test sql_statement_allocations \
///   a_release_build_renders_nothing_on_sqlite \
///   --config profile.dev.package.ferrofin-db.debug-assertions=false
/// ```
#[cfg(not(debug_assertions))]
#[tokio::test(flavor = "current_thread")]
async fn a_release_build_renders_nothing_on_sqlite() {
    let (raw, pool) = database().await;
    let (mut through_sqlx, mut through_sql) = (Vec::new(), Vec::new());
    for run in 0..RUNS {
        // sqlx prepares each text once, so each way has its own.
        let text = |way: usize| {
            let sql = format!(r#"SELECT "Name" FROM "Things" WHERE "Id" = ?1 AND {run} > -{way}"#);
            sql::AssertSqlSafe(sql)
        };
        let (theirs, ours) = (text(1), text(2));
        // Owned ids: sqlx allocates twice for a borrowed one, which would hide a copy here.
        through_sqlx.push(
            counted(async {
                let name: String = sqlx::query_scalar(theirs)
                    .bind("id".to_owned())
                    .fetch_one(&raw)
                    .await
                    .expect("lookup");
                assert_eq!(name, "name");
            })
            .await,
        );
        through_sql.push(
            counted(async {
                let name: String = sql::query_scalar(ours)
                    .bind("id".to_owned())
                    .fetch_one(&pool)
                    .await
                    .expect("lookup");
                assert_eq!(name, "name");
            })
            .await,
        );
    }
    let (theirs, ours) = usual("a first run", &through_sqlx, &through_sql);
    assert!(ours <= theirs, "{ours} allocations, {theirs} through sqlx");
}

#[tokio::test(flavor = "current_thread")]
async fn a_statement_allocates_no_more_than_through_sqlx() {
    let (raw, pool) = database().await;

    // In turns, so that a busy host slows both alike.
    let mut through_sqlx = Vec::with_capacity(RUNS);
    let mut through_sql = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        through_sqlx.push(run_shapes!(sqlx, &raw));
        through_sql.push(run_shapes!(sql, &pool));
    }

    let of_shape = |runs: &[[Run; SHAPES.len()]], shape: usize| -> Vec<Run> {
        runs.iter().map(|run| run[shape]).collect()
    };
    for (index, shape) in SHAPES.into_iter().enumerate() {
        let (theirs, ours) = usual(
            shape,
            &of_shape(&through_sqlx, index),
            &of_shape(&through_sql, index),
        );
        assert!(
            ours <= theirs,
            "{shape}: {ours} allocations, {theirs} through sqlx"
        );
    }
}
