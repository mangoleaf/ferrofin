//! Statements on PostgreSQL: the write lock, what a failed one does to its
//! transaction, and the binds.

use futures_util::stream::{BoxStream, StreamExt as _};
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgArguments, PgConnection, PgPool, PgRow, PgStatement, Postgres};
use sqlx::{Arguments as _, Error, Execute, Executor as _, SqlStr, Transaction};

use super::{BindKind, BindValue, Binds, Query, Row};

/// Begins a transaction that holds Ferrofin's write lock until it ends, in one
/// round trip. During a rolling update two servers write to one database, and
/// the lock is what SQLite's `BEGIN IMMEDIATE` is between two processes.
///
/// The isolation level is part of it: the lock call takes the first snapshot,
/// so under a stricter one the transaction would read what was there before the
/// lock was granted. The number is `ferrofin` in ASCII; sqlx's migrator takes a
/// lock of its own, on another.
const BEGIN_WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED; \
                           SELECT pg_advisory_xact_lock(7378429400337246574)";

/// Begins a transaction whose reads all see the same rows, as SQLite's do. It
/// refuses to write, since it does not hold the lock.
pub(super) const BEGIN_READ: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// What a statement on PostgreSQL runs on.
#[derive(Debug)]
pub enum On<'c> {
    /// Any connection of a pool.
    Pool(&'c PgPool),
    /// One connection, in no transaction.
    Conn(&'c mut PgConnection),
    /// A transaction, and whether a statement in it has failed.
    Tx(&'c mut PgConnection, &'c mut bool),
}

/// Begins a transaction that writes.
pub(super) async fn begin_write(pool: &PgPool) -> Result<Transaction<'static, Postgres>, Error> {
    pool.begin_with(BEGIN_WRITE).await
}

/// Notes in `failed` that the server refused a statement of a transaction: it
/// keeps nothing of that transaction, whatever follows.
pub(super) fn noted<T>(result: Result<T, Error>, failed: &mut bool) -> Result<T, Error> {
    if let Err(Error::Database(_)) = &result {
        *failed = true;
    }
    result
}

/// Commits `tx`, unless a statement in it has failed: PostgreSQL answers that
/// commit with a rollback and no error, and sqlx reports success.
pub(super) async fn commit(tx: Transaction<'_, Postgres>, failed: bool) -> Result<(), Error> {
    if !failed {
        return tx.commit().await;
    }
    tx.rollback().await?;
    Err(Error::Protocol(
        "a statement of the transaction failed, so nothing of it was kept".to_owned(),
    ))
}

/// Runs the statement; how many rows it changed.
pub(super) async fn execute(on: On<'_>, statement: Query<'_>) -> Result<u64, Error> {
    match on {
        On::Pool(pool) => pool.execute(statement).await,
        On::Conn(conn) => conn.execute(statement).await,
        On::Tx(conn, failed) => noted(conn.execute(statement).await, failed),
    }
    .map(|done| done.rows_affected())
}

/// Reads the first row, if there is one.
pub(super) async fn fetch_optional(
    on: On<'_>,
    statement: Query<'_>,
) -> Result<Option<PgRow>, Error> {
    match on {
        On::Pool(pool) => pool.fetch_optional(statement).await,
        On::Conn(conn) => conn.fetch_optional(statement).await,
        On::Tx(conn, failed) => noted(conn.fetch_optional(statement).await, failed),
    }
}

/// The rows, each through `read`.
pub(super) fn stream<'e, 'c: 'e, 'q: 'e, T: Send + 'e>(
    on: On<'c>,
    statement: Query<'q>,
    read: impl Fn(Row) -> Result<T, Error> + Send + 'e,
) -> BoxStream<'e, Result<T, Error>> {
    let read = move |row: Result<PgRow, Error>| read(Row::Postgres(row?));
    match on {
        On::Pool(pool) => pool.fetch(statement).map(read).boxed(),
        On::Conn(conn) => conn.fetch(statement).map(read).boxed(),
        On::Tx(conn, failed) => conn
            .fetch(statement)
            .map(move |row| read(noted(row, failed)))
            .boxed(),
    }
}

/// How sqlx's PostgreSQL driver takes the statement: its text as written, which
/// so far has to be PostgreSQL's, and the binds encoded for PostgreSQL.
impl<'q> Execute<'q, Postgres> for Query<'q> {
    fn sql(self) -> SqlStr {
        // gl-1533: SQLite's text is rendered as PostgreSQL's here.
        self.sql
    }

    fn statement(&self) -> Option<&PgStatement> {
        None
    }

    fn take_arguments(&mut self) -> Result<Option<PgArguments>, BoxDynError> {
        std::mem::take(&mut self.binds).into_postgres().map(Some)
    }

    fn persistent(&self) -> bool {
        true
    }
}

impl Binds<'_> {
    fn into_postgres(self) -> Result<PgArguments, BoxDynError> {
        let mut arguments = PgArguments::default();
        arguments.reserve(self.len(), 0);
        for value in self.inline.into_iter().flatten().chain(self.rest) {
            match value {
                BindValue::Null(BindKind::Bool) => arguments.add(None::<bool>),
                BindValue::Null(BindKind::I32) => arguments.add(None::<i32>),
                BindValue::Null(BindKind::I64) => arguments.add(None::<i64>),
                BindValue::Null(BindKind::F64) => arguments.add(None::<f64>),
                BindValue::Null(BindKind::Text) => arguments.add(None::<&str>),
                BindValue::Null(BindKind::Bytes) => arguments.add(None::<&[u8]>),
                BindValue::Bool(value) => arguments.add(value),
                BindValue::I32(value) => arguments.add(value),
                BindValue::I64(value) => arguments.add(value),
                // SQLite stores NaN as NULL. PostgreSQL would keep it, above
                // every number.
                BindValue::F64(value) => arguments.add((!value.is_nan()).then_some(value)),
                // PostgreSQL's text holds no NUL, which SQLite stores. Left out of
                // every bind, a value is still found by what it was stored from.
                BindValue::Text(value) if value.contains('\0') => {
                    arguments.add(value.replace('\0', ""))
                }
                BindValue::Text(value) => arguments.add(value),
                BindValue::Bytes(value) => arguments.add(&*value),
            }?;
        }
        Ok(arguments)
    }
}
