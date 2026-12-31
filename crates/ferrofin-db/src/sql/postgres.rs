//! Statements on PostgreSQL: their text, the write lock, what a failed one does to
//! its transaction, and the binds.

use std::borrow::Cow;
use std::ops::Range;

use futures_util::stream::{self, BoxStream, StreamExt as _, TryStreamExt as _};
use serde_json::Value;
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgArguments, PgConnection, PgPool, PgRow, PgStatement, Postgres};
use sqlx::{
    Arguments as _, Connection as _, Either, Error, Execute, Executor as _, SqlStr, Transaction,
};

use super::rendered::rendered;
use super::{BindKind, BindValue, Binds, Param, Query, Row};
use crate::request_time;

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

/// Begins a transaction serialised by its own row locks rather than the
/// database-wide writer lock. `READ COMMITTED` is explicit: a transaction that
/// waits for another pod's row lock must see the version that pod committed.
pub(super) const BEGIN_ROW_LOCKED: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";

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

/// A statement as sqlx's PostgreSQL driver takes it.
pub(crate) struct Statement {
    /// PostgreSQL's text.
    pub(crate) sql: SqlStr,
    /// The binds as that text has them.
    pub(crate) arguments: PgArguments,
    /// Whether the connection keeps it, and with it a plan for any binds.
    kept: bool,
    /// The [`Query`]'s. It ends when the driver takes `arguments`.
    waiting: Option<request_time::Waiting>,
}

impl Query<'_> {
    /// The statement with PostgreSQL's text: the one it says, or SQLite's rendered.
    pub(crate) fn into_postgres(self) -> Result<Statement, Error> {
        let (sql, arrays) = if let Some(text) = self.on_postgres {
            (SqlStr::from_static(text), None)
        } else {
            let text = rendered(&self.sql, !self.without_arrays)?;
            if text.params.is_empty() {
                (text.sql, None)
            } else if let Some(arguments) = self.binds.with_arrays(&text.params) {
                (text.sql, Some(arguments))
            } else {
                (rendered(&self.sql, false)?.sql, None)
            }
        };
        let arguments = match arrays {
            Some(arguments) => arguments,
            None => self.binds.one_by_one().map_err(Error::Encode)?,
        };
        Ok(Statement {
            sql,
            arguments,
            kept: !self.plan_each_time,
            waiting: self.waiting,
        })
    }
}

impl Execute<'_, Postgres> for Statement {
    fn sql(self) -> SqlStr {
        self.sql
    }

    fn statement(&self) -> Option<&PgStatement> {
        None
    }

    fn take_arguments(&mut self) -> Result<Option<PgArguments>, BoxDynError> {
        self.waiting = None;
        Ok(Some(std::mem::take(&mut self.arguments)))
    }

    fn persistent(&self) -> bool {
        self.kept
    }
}

impl On<'_> {
    /// Where a statement runs: on the writer a read needs no lock, and `VACUUM`
    /// runs in no transaction, so they run as on any other connection. A read
    /// that does not start with `SELECT` takes the lock, which costs only time;
    /// any other statement that runs in no transaction (`CREATE INDEX
    /// CONCURRENTLY`) fails until it is named here.
    fn of(self, statement: &Statement) -> Self {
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

/// Begins a transaction serialised by row locks, on its own pool.
pub(super) async fn begin_row_locked(
    pool: &PgPool,
) -> Result<Transaction<'static, Postgres>, Error> {
    pool.begin_with(BEGIN_ROW_LOCKED).await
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
async fn locked(conn: &mut PgConnection, statement: Statement) -> Result<(u64, Vec<PgRow>), Error> {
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
    let statement = statement.into_postgres()?;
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
    let statement = statement.into_postgres()?;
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
    let statement = match statement.into_postgres() {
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

/// Whether a value was encoded.
type Added = Result<(), BoxDynError>;

impl Binds<'_> {
    /// The binds of a text that has a parameter for each.
    fn one_by_one(&self) -> Result<PgArguments, BoxDynError> {
        let mut arguments = PgArguments::default();
        arguments.reserve(self.len(), 0);
        let mut binds = self.inline.iter().flatten().chain(&self.rest);
        binds.try_for_each(|value| add(&mut arguments, value))?;
        Ok(arguments)
    }

    /// The binds of a text whose parameters are `params`. `None` when one is a list that no
    /// array holds, for which there is the text without arrays.
    fn with_arrays(&self, params: &[Param]) -> Option<PgArguments> {
        let mut arguments = PgArguments::default();
        arguments.reserve(params.len(), 0);
        for param in params {
            let added = match param {
                Param::Value(at) => add(&mut arguments, self.get(*at)?),
                Param::Json(at) => arguments.add(json_texts(self.get(*at)?)?),
                Param::Values(list) => {
                    let mut end = list.end;
                    self.get(end - 1)?;
                    // `padded_in_list` and `padded_in_chunks` repeat the last value.
                    while end - 1 > list.start && self.get(end - 1) == self.get(end - 2) {
                        end -= 1;
                    }
                    self.array(&mut arguments, list.start..end)?
                }
            };
            added.ok()?;
        }
        Some(arguments)
    }

    /// Adds the binds `list` as one array, of texts or of whole numbers. `None` when they
    /// are of another type, or of several.
    fn array(&self, arguments: &mut PgArguments, list: Range<usize>) -> Option<Added> {
        use BindValue::{I32, I64, Null, Text};
        let is_text = |value: &BindValue<'_>| matches!(value, Text(_) | Null(BindKind::Text));
        let is_whole = |value: &BindValue<'_>| {
            matches!(value, I32(_) | I64(_) | Null(BindKind::I32 | BindKind::I64))
        };
        let values = || list.clone().filter_map(|at| self.get(at));
        if values().all(is_text) {
            let texts = values().map(|value| match value {
                Text(text) => Some(without_nul(text.as_ref().into())),
                _ => None,
            });
            return Some(arguments.add(texts.collect::<Vec<_>>()));
        }
        if !values().all(is_whole) {
            return None;
        }
        let numbers = values().map(|value| match value {
            I32(number) => Some(i64::from(*number)),
            I64(number) => Some(*number),
            _ => None,
        });
        Some(arguments.add(numbers.collect::<Vec<_>>()))
    }
}

/// Adds one value.
///
/// A connection keeps the types a text first ran with, so every integer has one width: an
/// `i32` would be too short where the text first bound an `i64`.
fn add(arguments: &mut PgArguments, value: &BindValue<'_>) -> Added {
    match value {
        BindValue::Null(BindKind::Bool) => arguments.add(None::<bool>),
        BindValue::Null(BindKind::I32 | BindKind::I64) => arguments.add(None::<i64>),
        BindValue::Null(BindKind::F64) => arguments.add(None::<f64>),
        BindValue::Null(BindKind::Text) => arguments.add(None::<&str>),
        BindValue::Null(BindKind::Bytes) => arguments.add(None::<&[u8]>),
        BindValue::Bool(value) => arguments.add(value),
        BindValue::I32(value) => arguments.add(i64::from(*value)),
        BindValue::I64(value) => arguments.add(value),
        // SQLite stores NaN as NULL. PostgreSQL would keep it, above every number.
        BindValue::F64(value) => arguments.add((!value.is_nan()).then_some(value)),
        BindValue::Text(value) => arguments.add(without_nul(value.as_ref().into())),
        BindValue::Bytes(value) => arguments.add(&**value),
    }
}

/// The values of a JSON list as the texts `ferrofin_json_each` gives. `None` when the bind
/// is no list, or has a value in it that may read otherwise.
fn json_texts<'v>(value: &'v BindValue<'_>) -> Option<Vec<Option<Cow<'v, str>>>> {
    let list = match value {
        // SQLite's `json_each(NULL)` has no rows.
        BindValue::Null(BindKind::Text) => return Some(Vec::new()),
        BindValue::Text(list) => list,
        _ => return None,
    };
    // Ids, nearly always, which need no copy. A text with an escape in it does.
    if let Ok(texts) = serde_json::from_str::<Vec<Option<&str>>>(list) {
        return Some(texts.into_iter().map(|text| text.map(Cow::from)).collect());
    }
    let values: Vec<Value> = serde_json::from_str(list).ok()?;
    let text = |value| match value {
        Value::Null => Some(None),
        Value::Bool(value) => Some(Some(if value { "1" } else { "0" }.into())),
        Value::Number(number) if number.is_i64() => Some(Some(number.to_string().into())),
        Value::String(text) => Some(Some(without_nul(text.into()))),
        _ => None,
    };
    values.into_iter().map(text).collect()
}

/// PostgreSQL's text holds no NUL, which SQLite stores: U+FFFD stands for it. Never leave
/// it out: a token or a name with a NUL must not find the row of the one without. Every
/// bind does this, alone or in a list, and `ferrofin_json_text` for a JSON list, so a
/// value finds the row stored from it. A NUL and a U+FFFD in the same place find each
/// other.
fn without_nul(text: Cow<'_, str>) -> Cow<'_, str> {
    if text.contains('\0') {
        return text.replace('\0', "\u{FFFD}").into();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::super::{AssertSqlSafe, QueryBuilder, query};
    use super::*;

    /// PostgreSQL's text, and how many parameters go with it.
    fn sent(statement: Query<'_>) -> (String, usize) {
        let Statement { sql, arguments, .. } = statement.into_postgres().expect("rendered");
        (sql.as_str().to_owned(), arguments.len())
    }

    #[test]
    fn a_list_of_any_length_is_one_parameter() {
        const ARRAY: &str = "SELECT a FROM t WHERE a = ANY ($1)";
        for count in [2, 256, 5_000] {
            let places = vec!["?"; count].join(", ");
            let text = format!("SELECT a FROM t WHERE a IN ({places})");
            let list = || query(AssertSqlSafe(text.clone()));
            let of_texts = (0..count).fold(list(), |list, n| list.bind(n.to_string()));
            assert_eq!(sent(of_texts), (ARRAY.to_owned(), 1));
            let of_numbers = (0..count).fold(list(), |list, _| list.bind(7_i64));
            assert_eq!(sent(of_numbers), (ARRAY.to_owned(), 1));
            // No array is made of these.
            let of_floats = (0..count).fold(list(), |list, _| list.bind(0.5));
            let (text, parameters) = sent(of_floats);
            assert!(text.starts_with("SELECT a FROM t WHERE a IN ($1, $2"));
            assert_eq!(parameters, count);
        }
    }

    #[test]
    fn a_statement_can_say_that_its_lists_are_no_arrays() {
        let mut list = QueryBuilder::new("SELECT a FROM t WHERE a IN (");
        list.push_bind("x").push(", ").push_bind("y").push(")");
        let as_array = "SELECT a FROM t WHERE a = ANY ($1)".to_owned();
        assert_eq!(sent(list.clone().build()), (as_array, 1));
        list.lists_without_arrays();
        let one_by_one = "SELECT a FROM t WHERE a IN ($1, $2)".to_owned();
        assert_eq!(sent(list.build()), (one_by_one, 2));
    }

    #[test]
    fn a_json_list_is_an_array_when_one_holds_it() {
        let sent = |list| sent(query("SELECT value FROM json_each(?)").bind(list)).0;
        for list in ["[]", r#"["a", "\u0000"]"#, "[1, null, -7]", "[true]"] {
            assert!(sent(list).contains("unnest($1::text[]"), "{list}");
        }
        for list in [
            "{}",
            "[1.5]",
            "[[1]]",
            r#"["a", {}]"#,
            "[9223372036854775808]",
            "[1",
        ] {
            assert!(sent(list).contains("ferrofin_json_each($1)"), "{list}");
        }
    }
}
