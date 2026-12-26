//! Statements on PostgreSQL: their text, the write lock, what a failed one does to
//! its transaction, and the binds.

use futures_util::stream::{self, BoxStream, StreamExt as _, TryStreamExt as _};
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgArguments, PgConnection, PgPool, PgRow, PgStatement, Postgres};
use sqlx::{
    Arguments as _, Connection as _, Either, Error, Execute, Executor as _, SqlStr, Transaction,
};

use super::rendered::rendered;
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
    /// A pool that is read.
    Pool(&'c PgPool),
    /// The pool of the writer: a bare statement on it takes the write lock.
    Writer(&'c PgPool),
    /// A connection of a pool that is read.
    Conn(&'c mut PgConnection),
    /// A connection of the writer pool.
    WriterConn(&'c mut PgConnection),
    /// A transaction, and whether a statement in it has failed.
    Tx(&'c mut PgConnection, &'c mut bool),
}

impl Query<'_> {
    /// The statement with PostgreSQL's text: the one it says, or SQLite's rendered.
    fn in_postgres(mut self) -> Result<Self, Error> {
        self.sql = match self.on_postgres {
            Some(text) => SqlStr::from_static(text),
            None => rendered(self.sql)?,
        };
        Ok(self)
    }
}

impl On<'_> {
    /// Where a statement runs: on the writer a read needs no lock, and `VACUUM`
    /// runs in no transaction, so they run as on any other connection. A read
    /// that does not start with `SELECT` takes the lock, which costs only time;
    /// any other statement that runs in no transaction (`CREATE INDEX
    /// CONCURRENTLY`) fails until it is named here.
    fn of(self, statement: &Query<'_>) -> Self {
        let word = statement.sql.as_str().trim_start().get(..6);
        let bare = word.is_some_and(|word| {
            word.eq_ignore_ascii_case("SELECT") || word.eq_ignore_ascii_case("VACUUM")
        });
        match self {
            Self::Writer(pool) if bare => Self::Pool(pool),
            Self::WriterConn(conn) if bare => Self::Conn(conn),
            on => on,
        }
    }
}

/// Begins a transaction that writes, on a pool.
pub(super) async fn begin_write(pool: &PgPool) -> Result<Transaction<'static, Postgres>, Error> {
    pool.begin_with(BEGIN_WRITE).await
}

/// Begins a transaction that writes, on a connection that is in none.
pub(super) async fn begin_write_on(
    conn: &mut PgConnection,
) -> Result<Transaction<'_, Postgres>, Error> {
    conn.begin_with(BEGIN_WRITE).await
}

/// Runs one writing statement that is in no transaction, under the write lock.
/// Without it the statement can commit between another server's read and write
/// of the same row, and that write then undoes it.
async fn locked(conn: &mut PgConnection, statement: Query<'_>) -> Result<(u64, Vec<PgRow>), Error> {
    let mut tx = begin_write_on(conn).await?;
    let (mut changed, mut rows) = (0, Vec::new());
    let mut results = tx.fetch_many(statement);
    while let Some(result) = results.try_next().await? {
        match result {
            Either::Left(done) => changed += done.rows_affected(),
            Either::Right(row) => rows.push(row),
        }
    }
    drop(results);
    tx.commit().await?;
    Ok((changed, rows))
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
    let statement = statement.in_postgres()?;
    match on.of(&statement) {
        On::Pool(pool) => pool.execute(statement).await,
        On::Conn(conn) => conn.execute(statement).await,
        On::Tx(conn, failed) => noted(conn.execute(statement).await, failed),
        On::Writer(pool) => {
            let (changed, _) = locked(&mut *pool.acquire().await?, statement).await?;
            return Ok(changed);
        }
        On::WriterConn(conn) => {
            let (changed, _) = locked(conn, statement).await?;
            return Ok(changed);
        }
    }
    .map(|done| done.rows_affected())
}

/// Reads the first row, if there is one.
pub(super) async fn fetch_optional(
    on: On<'_>,
    statement: Query<'_>,
) -> Result<Option<PgRow>, Error> {
    let statement = statement.in_postgres()?;
    let rows = match on.of(&statement) {
        On::Pool(pool) => return pool.fetch_optional(statement).await,
        On::Conn(conn) => return conn.fetch_optional(statement).await,
        On::Tx(conn, failed) => return noted(conn.fetch_optional(statement).await, failed),
        On::Writer(pool) => locked(&mut *pool.acquire().await?, statement).await?.1,
        On::WriterConn(conn) => locked(conn, statement).await?.1,
    };
    Ok(rows.into_iter().next())
}

/// The rows, each through `read`. Those of a bare write come once it is
/// committed.
pub(super) fn stream<'e, 'c: 'e, 'q: 'e, T: Send + 'e>(
    on: On<'c>,
    statement: Query<'q>,
    read: impl Fn(Row) -> Result<T, Error> + Send + 'e,
) -> BoxStream<'e, Result<T, Error>> {
    let statement = match statement.in_postgres() {
        Ok(statement) => statement,
        Err(error) => return stream::once(async { Err(error) }).boxed(),
    };
    let read = move |row: Result<PgRow, Error>| read(Row::Postgres(row?));
    match on.of(&statement) {
        On::Pool(pool) => pool.fetch(statement).map(read).boxed(),
        On::Conn(conn) => conn.fetch(statement).map(read).boxed(),
        On::Tx(conn, failed) => conn
            .fetch(statement)
            .map(move |row| read(noted(row, failed)))
            .boxed(),
        On::Writer(pool) => {
            after_commit(async move { locked(&mut *pool.acquire().await?, statement).await })
                .map(read)
                .boxed()
        }
        On::WriterConn(conn) => after_commit(locked(conn, statement)).map(read).boxed(),
    }
}

/// The rows of a bare write.
fn after_commit<'e>(
    write: impl Future<Output = Result<(u64, Vec<PgRow>), Error>> + Send + 'e,
) -> BoxStream<'e, Result<PgRow, Error>> {
    stream::once(write)
        .map_ok(|(_, rows)| stream::iter(rows.into_iter().map(Ok)))
        .try_flatten()
        .boxed()
}

/// How sqlx's PostgreSQL driver takes the statement, once it has PostgreSQL's text
/// (`Query::in_postgres`): with the binds encoded for PostgreSQL.
impl<'q> Execute<'q, Postgres> for Query<'q> {
    fn sql(self) -> SqlStr {
        self.sql
    }

    fn statement(&self) -> Option<&PgStatement> {
        None
    }

    fn take_arguments(&mut self) -> Result<Option<PgArguments>, BoxDynError> {
        self.waiting = None;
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
        // A connection keeps the types a text first ran with, so every integer
        // has one width: an `i32` would be too short where the text first bound
        // an `i64`.
        for value in self.inline.into_iter().flatten().chain(self.rest) {
            match value {
                BindValue::Null(BindKind::Bool) => arguments.add(None::<bool>),
                BindValue::Null(BindKind::I32 | BindKind::I64) => arguments.add(None::<i64>),
                BindValue::Null(BindKind::F64) => arguments.add(None::<f64>),
                BindValue::Null(BindKind::Text) => arguments.add(None::<&str>),
                BindValue::Null(BindKind::Bytes) => arguments.add(None::<&[u8]>),
                BindValue::Bool(value) => arguments.add(value),
                BindValue::I32(value) => arguments.add(i64::from(value)),
                BindValue::I64(value) => arguments.add(value),
                // SQLite stores NaN as NULL. PostgreSQL would keep it, above
                // every number.
                BindValue::F64(value) => arguments.add((!value.is_nan()).then_some(value)),
                // PostgreSQL's text holds no NUL, which SQLite stores: U+FFFD stands for
                // it. Never leave it out: a token or a name with a NUL must not find the
                // row of the one without. Every bind does this, and `ferrofin_json_text`
                // for a JSON list, so a value finds the row stored from it. A NUL and a
                // U+FFFD in the same place find each other.
                BindValue::Text(value) if value.contains('\0') => {
                    arguments.add(value.replace('\0', "\u{FFFD}"))
                }
                BindValue::Text(value) => arguments.add(value),
                BindValue::Bytes(value) => arguments.add(&*value),
            }?;
        }
        Ok(arguments)
    }
}
