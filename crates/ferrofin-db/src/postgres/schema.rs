//! The PostgreSQL schema: its migration chain, and how the chain is applied.
//!
//! `migrations-postgres/` starts with one file that creates what SQLite
//! migrations `0001` to `0064` leave, and has a file of the same number for
//! every SQLite migration since (`tests/migration_versions.rs`,
//! `tests/postgres_schema.rs`).

use std::time::Duration;

use sqlx::migrate::{Migrate as _, MigrateError, Migrator};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool};
use sqlx::{ConnectOptions as _, Connection as _};

use crate::error::{DbError, Result};

pub(crate) static MIGRATOR: Migrator = sqlx::migrate!("./migrations-postgres");

/// How long a statement of a migration waits for a lock before the migration is
/// rolled back. PostgreSQL queues every later query on the table behind the
/// waiting statement, plain reads too, so this is how long a previous version that
/// is still serving stands still per try, for each lock the migration has to wait
/// for. The wait for another server's migrations to end counts as well.
pub(super) const LOCK_TIMEOUT: Duration = Duration::from_secs(3);

/// How often a boot tries, all its pending migrations together. With the other two,
/// a boot gives up after about 75 seconds of waiting for one lock.
const LOCK_TRIES: u32 = 10;

/// The pause between two tries, in which the queries that queued run.
pub(super) const LOCK_PAUSE: Duration = Duration::from_secs(5);

/// Shows an operator which sessions may hold the lock a migration waits for.
const OPEN_TRANSACTIONS: &str = "SELECT pid, application_name, client_addr, state, xact_start, \
                                 query FROM pg_stat_activity WHERE xact_start IS NOT NULL \
                                 ORDER BY xact_start";

/// A row the migrations insert, in a new database of either backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SeededRow {
    /// Its table.
    pub table: &'static str,
    /// The table's key column.
    pub key_column: &'static str,
    /// The row's key.
    pub key: &'static str,
}

/// Every row the migrations insert. A database that holds these and no other row
/// is empty: a server that starts on it has nothing to serve, and a copy or a
/// restore may fill it.
pub const SEEDED_ROWS: [SeededRow; 3] = [
    SeededRow {
        table: "BaseItems",
        key_column: "Id",
        key: crate::PLACEHOLDER_ITEM_ID,
    },
    SeededRow {
        table: "FerrofinMeta",
        key_column: "Key",
        key: "item_id_derivation",
    },
    SeededRow {
        table: "FerrofinMeta",
        key_column: "Key",
        key: "SchemaCompatLevel",
    },
];

/// Applies every pending migration to the database behind `pool`, each in a
/// transaction of its own. A database that is up to date is left as it is.
///
/// A migration that has to wait for a lock gives up after a few seconds and is
/// tried again, so that it never blocks the previous version's queries for long.
///
/// # Errors
/// Returns [`DbError::Postgres`] when the database holds tables Ferrofin did not
/// create, or when the lock stayed taken for every try (the migrations before
/// the one it names are applied), and [`DbError::Migrate`] when a migration fails.
pub async fn migrate(pool: &PgPool) -> Result<()> {
    run(pool, &MIGRATOR, LOCK_TIMEOUT, LOCK_PAUSE).await?;
    tracing::info!(
        migrations = MIGRATOR.iter().count(),
        head = MIGRATOR.iter().last().map(|m| m.version),
        "database migrations applied"
    );
    Ok(())
}

async fn run(pool: &PgPool, migrator: &Migrator, timeout: Duration, pause: Duration) -> Result<()> {
    // A connection of its own for each try: the timeout stays off the pool's, and
    // closing it frees the advisory lock that sqlx keeps after a failure.
    // sqlx logs a statement that takes a second, and one here is the whole schema.
    let options = with_lock_timeout(&pool.connect_options(), timeout).disable_statement_logging();
    for attempt in 1.. {
        let mut conn = options.connect().await?;
        let result = match refuse_foreign_tables(&mut conn).await {
            Ok(()) => migrator.run(&mut conn).await,
            // It reads sqlx's own table, whose lock is waited for like the others.
            Err(DbError::Sqlx(error)) => Err(MigrateError::Execute(error)),
            Err(refused) => return Err(refused),
        };
        // The server ends the session either way.
        conn.close().await.ok();
        let Err(error) = result else {
            break;
        };
        before_next_try(error, migrator, attempt, timeout, pause).await?;
    }
    Ok(())
}

/// A connection that holds the lock [`migrate`] takes, until it closes: no server
/// migrates the database meanwhile, and no copy fills it. It is tried as often as
/// [`migrate`] tries, and ends in the same error.
///
/// # Errors
/// As [`migrate`], for the lock.
pub(super) async fn lock(
    options: &PgConnectOptions,
    timeout: Duration,
    pause: Duration,
) -> Result<PgConnection> {
    let options = with_lock_timeout(options, timeout);
    let mut attempt = 1;
    loop {
        let mut conn = super::open(&options).await?;
        let Err(error) = conn.lock().await else {
            return Ok(conn);
        };
        conn.close().await.ok();
        before_next_try(error, &MIGRATOR, attempt, timeout, pause).await?;
        attempt += 1;
    }
}

/// `options`, with a statement waiting for a lock no longer than `timeout`.
fn with_lock_timeout(options: &PgConnectOptions, timeout: Duration) -> PgConnectOptions {
    options
        .clone()
        .options([("lock_timeout", format!("{}ms", timeout.as_millis()))])
}

/// Pauses after try number `attempt`, which ended in `error`. Fails when that was
/// the last one, or when `error` is not about a lock that another session holds.
async fn before_next_try(
    error: MigrateError,
    migrator: &Migrator,
    attempt: u32,
    timeout: Duration,
    pause: Duration,
) -> Result<()> {
    let Some(waiting) = waiting_for_a_lock(&error, migrator) else {
        return Err(error.into());
    };
    if attempt == LOCK_TRIES {
        return Err(DbError::Postgres {
            reason: format!(
                "{waiting} waited for a lock {LOCK_TRIES} times, {timeout:?} each, and another \
                 session still holds it. Start the server again once it is free: it goes on \
                 from there. To see the sessions with an open transaction, the oldest first: \
                 {OPEN_TRANSACTIONS}"
            ),
        });
    }
    tracing::warn!(
        migration = waiting,
        attempt,
        tries = LOCK_TRIES,
        "a migration waits for a lock that another session holds; trying again"
    );
    tokio::time::sleep(pause).await;
    Ok(())
}

/// What `error` says had to wait for a lock, `None` for any other error. Two
/// sessions that wait for each other count too: PostgreSQL ends one of them.
fn waiting_for_a_lock(error: &MigrateError, migrator: &Migrator) -> Option<String> {
    let (cause, version) = match error {
        MigrateError::Execute(cause) => (cause, None),
        MigrateError::ExecuteMigration(cause, version) => (cause, Some(*version)),
        _ => return None,
    };
    let code = cause.as_database_error()?.code()?;
    if code != "55P03" && code != "40P01" {
        return None;
    }
    Some(
        version
            .and_then(|version| migrator.iter().find(|m| m.version == version))
            .map_or_else(
                || "the start of the migrations".to_owned(),
                |m| format!("migration {:04} ({})", m.version, m.description),
            ),
    )
}

/// Refuses a database that something else put tables in before Ferrofin's first
/// migration: the settings name the wrong one.
pub(crate) async fn refuse_foreign_tables(conn: &mut PgConnection) -> Result<()> {
    const MIGRATIONS_TABLE: &str = "_sqlx_migrations";
    let mut tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables WHERE schemaname = current_schema() ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await?;
    if let Some(at) = tables.iter().position(|table| table == MIGRATIONS_TABLE) {
        // Another program may keep its migrations in a table of this name too.
        let first = MIGRATOR.iter().next().expect("the chain has a baseline");
        let ours: Option<bool> = sqlx::query_scalar(
            "SELECT version = $1 AND description = $2 FROM _sqlx_migrations
             ORDER BY version LIMIT 1",
        )
        .bind(first.version)
        .bind(&*first.description)
        .fetch_optional(conn)
        .await?;
        match ours {
            Some(true) => return Ok(()),
            Some(false) => {}
            // sqlx makes it before the baseline runs, so a baseline that failed
            // leaves it empty.
            None => {
                tables.remove(at);
            }
        }
    }
    let Some(first) = tables.first() else {
        return Ok(());
    };
    Err(DbError::Postgres {
        reason: format!(
            "it holds {} table(s) that Ferrofin did not create, `{first}` among them: name an \
             empty database in {}",
            tables.len(),
            super::setting("name")
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::Instant;

    use sqlx::SqlSafeStr as _;
    use sqlx::migrate::{Migration, MigrationType};

    use super::*;
    use crate::test_support::postgres::TestServer;

    /// A later migration, after the ones a migrated database holds.
    fn later(sql: &'static str) -> Migrator {
        let migration = Migration::new(
            9001,
            "later".into(),
            MigrationType::Simple,
            sql.into_sql_str(),
            false,
        );
        let mut migrator = Migrator::with_migrations(vec![migration]);
        migrator.set_ignore_missing(true);
        migrator
    }

    /// Whether [`later`] was applied to the database behind `pool`.
    async fn applied(pool: &PgPool) -> bool {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 9001)")
            .fetch_one(pool)
            .await
            .expect("applied migrations")
    }

    /// Another session holds sqlx's own table, which is read before the
    /// migrations start, for longer than one try.
    #[tokio::test]
    async fn a_lock_on_the_migrations_table_is_waited_for_too() {
        const WAIT: Duration = Duration::from_millis(100);
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let database = server.migrated().await;
        let pools = database.connect().await;
        let mut holder = pools.write.acquire().await.expect("connection");
        sqlx::raw_sql("BEGIN; LOCK TABLE _sqlx_migrations")
            .execute(&mut *holder)
            .await
            .expect("lock");

        let migrator = later("SELECT 1");
        let ending = async {
            tokio::time::sleep(WAIT * 3).await;
            sqlx::query("ROLLBACK")
                .execute(&mut *holder)
                .await
                .expect("free the lock");
        };
        let (result, ()) = tokio::join!(run(&pools.write, &migrator, WAIT, WAIT), ending);
        result.expect("applied on a later try");
        assert!(applied(&pools.read).await);
    }

    /// The previous version reads a table in a transaction for longer than one
    /// try. The migration gets the lock once that ends, and until then lets the
    /// previous version's other queries through between the tries.
    #[tokio::test]
    async fn a_migration_tries_again_and_lets_readers_through() {
        const TIMEOUT: Duration = Duration::from_secs(1);
        const PAUSE: Duration = Duration::from_millis(200);
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let database = server.migrated().await;
        let pools = database.connect().await;
        let mut long_read = pools.read.acquire().await.expect("connection");
        sqlx::raw_sql(r#"BEGIN; SELECT count(*) FROM "Users""#)
            .execute(&mut *long_read)
            .await
            .expect("read");

        let migrator = later(r#"ALTER TABLE "Users" ADD COLUMN "Later" BIGINT"#);
        let done = Cell::new(false);
        let migrating = async {
            let result = run(&pools.write, &migrator, TIMEOUT, PAUSE).await;
            done.set(true);
            result
        };
        let ending = async {
            tokio::time::sleep(TIMEOUT * 3).await;
            assert!(!done.get(), "the migration did not wait");
            sqlx::query("ROLLBACK")
                .execute(&mut *long_read)
                .await
                .expect("end the long read");
        };
        let reading = async {
            let mut longest = Duration::ZERO;
            while !done.get() {
                let start = Instant::now();
                sqlx::query(r#"SELECT count(*) FROM "Users""#)
                    .execute(&pools.read)
                    .await
                    .expect("read");
                longest = longest.max(start.elapsed());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            longest
        };
        let (result, (), longest) = tokio::join!(migrating, ending, reading);
        result.expect("applied on a later try");
        assert!(applied(&pools.read).await);
        assert!(
            (TIMEOUT / 2..TIMEOUT * 2).contains(&longest),
            "a reader queued behind the migration for one try, not {longest:?}"
        );
    }

    #[tokio::test]
    async fn a_lock_that_is_never_freed_fails_the_boot_with_nothing_applied() {
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let database = server.migrated().await;
        let pools = database.connect().await;
        let mut stuck = pools.read.acquire().await.expect("connection");
        sqlx::query("BEGIN")
            .execute(&mut *stuck)
            .await
            .expect("begin");
        let pid: i32 = sqlx::query_scalar(r#"SELECT pg_backend_pid() FROM "BaseItems""#)
            .fetch_one(&mut *stuck)
            .await
            .expect("read");

        // Without sqlx's own lock: the server frees that of a failed try a little
        // after its connection closes, which can be too late for these short waits.
        let later = |sql| {
            let mut migrator = later(sql);
            migrator.set_locking(false);
            migrator
        };
        let migrator =
            later(r#"CREATE TABLE "Before" (); ALTER TABLE "BaseItems" ADD COLUMN "Later" BIGINT"#);
        let short = Duration::from_millis(20);
        let error = run(&pools.write, &migrator, short, short)
            .await
            .expect_err("the lock is held")
            .to_string();
        assert!(
            error.contains(&format!(
                "migration 9001 (later) waited for a lock {LOCK_TRIES} times"
            )) && error.ends_with(OPEN_TRANSACTIONS),
            "{error}"
        );
        assert!(!applied(&pools.read).await);
        let before: Option<String> = sqlx::query_scalar(r#"SELECT to_regclass('"Before"')::text"#)
            .fetch_one(&pools.read)
            .await
            .expect("look for the table");
        assert_eq!(before, None, "the statement before the wait is rolled back");
        let open: Vec<i32> = sqlx::query_scalar(OPEN_TRANSACTIONS)
            .fetch_all(&pools.read)
            .await
            .expect("the query the error gives");
        assert!(
            open.contains(&pid),
            "it lists the session that holds the lock"
        );

        // The same for the lock alone.
        let mut holder = pools.write.acquire().await.expect("connection").detach();
        holder.lock().await.expect("the migrations' lock");
        let error = lock(&pools.read.connect_options(), short, short)
            .await
            .expect_err("the lock is held")
            .to_string();
        assert!(
            error.contains("the start of the migrations waited for a lock"),
            "{error}"
        );
        holder.close().await.expect("release");

        // Any other failure is no reason to try again.
        let error = run(&pools.write, &later("SELECT nothing"), short, short)
            .await
            .expect_err("no such column");
        assert!(matches!(error, DbError::Migrate(_)), "{error}");
    }
}
