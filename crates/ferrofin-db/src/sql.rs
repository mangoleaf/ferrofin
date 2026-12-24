//! SQL statements that run on whichever database backend is open. SQLite is the
//! only one so far; PostgreSQL is to be the second.
//!
//! [`query`], [`query_as`] and [`query_scalar`] have sqlx's names and call
//! shape, so a call site moves from `sqlx::query(…)` to `sql::query(…)` and
//! keeps its SQL text, which is SQLite's and which SQLite executes unchanged.
//! Four things differ from sqlx:
//!
//! - [`query_as`] and [`query_scalar`] take one type argument, the result
//!   (`query_as::<Row>`, not `query_as::<_, Row>`): the backend is not known
//!   until the statement runs.
//! - A statement keeps its binds as typed values ([`BindValue`]) and encodes
//!   them for the backend it runs on, so what it binds by reference has to
//!   outlive it. Bind a temporary by value.
//! - Only the types that have a [`BindValue`] bind ([`Bind`]). Others, a GUID
//!   or a datetime, are bound as the text [`crate::store`] formats.
//! - It runs on an [`Executor`], and its rows are [`Row`]s, whichever the
//!   backend.
//!
//! SQL put together at run time goes through a [`QueryBuilder`], which has
//! sqlx's names too and ends in one of these statements.
//!
//! Call the constructors by path (`sql::query`), not through a `use` of the
//! function: `tests/sql_boundary.rs` counts them by that path.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use futures_util::stream::{BoxStream, StreamExt as _, TryStreamExt as _};
use sqlx::error::BoxDynError;
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{Sqlite, SqliteArguments, SqliteConnection, SqlitePool, SqliteRow};
use sqlx::{
    Arguments as _, ColumnIndex, Connection as _, Decode, Error, Execute, FromRow, Row as _,
    SqlStr, Transaction, Type,
};

pub use sqlx::{AssertSqlSafe, SqlSafeStr};

mod query_builder;
mod render;

pub use query_builder::{QueryBuilder, Separated};
pub use render::{RenderError, render};

/// A database a statement can run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// SQLite.
    Sqlite,
}

/// How many binds a statement keeps without allocating: as many as the first
/// allocation of the argument list sqlx builds holds (a `Vec`'s smallest), so
/// a point lookup allocates no more here than through sqlx. The binds past
/// these are kept in a list of their own, which can cost a long statement one
/// allocation more than sqlx makes. A [`QueryBuilder`] saves that one: it hands
/// its text over, where sqlx's shares it.
const INLINE_BINDS: usize = 4;

/// The type of a bound value. A NULL carries it too ([`BindValue::Null`]):
/// PostgreSQL needs the type of a null, SQLite ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindKind {
    /// A boolean (`0`/`1` in SQLite).
    Bool,
    /// A 32-bit integer.
    I32,
    /// A 64-bit integer.
    I64,
    /// A double.
    F64,
    /// Text, GUIDs and datetimes among it ([`crate::store`] formats them).
    Text,
    /// Bytes.
    Bytes,
}

/// One bound value, typed, before it is encoded for a backend.
#[derive(Debug, Clone, PartialEq)]
pub enum BindValue<'q> {
    /// NULL, in a place that takes this kind.
    Null(BindKind),
    /// [`BindKind::Bool`].
    Bool(bool),
    /// [`BindKind::I32`].
    I32(i32),
    /// [`BindKind::I64`].
    I64(i64),
    /// [`BindKind::F64`].
    F64(f64),
    /// [`BindKind::Text`].
    Text(Cow<'q, str>),
    /// [`BindKind::Bytes`].
    Bytes(Cow<'q, [u8]>),
}

/// A value a statement can bind.
pub trait Bind<'q> {
    /// The kind it binds as, which an absent one (`None`) binds a NULL of.
    fn kind() -> BindKind
    where
        Self: Sized;

    /// The value as the statement records it, borrowed where it can be.
    fn into_bind(self) -> BindValue<'q>;
}

/// Compile-time proof that [`Bind`] is object-safe.
fn _assert_object_safe_bind(_: &dyn Bind<'_>) {}

/// Implements [`Bind`] for a type, converting it to its [`BindValue`] variant's
/// payload.
macro_rules! binds {
    ($($ty:ty => $kind:ident($convert:expr);)*) => {$(
        impl<'q> Bind<'q> for $ty {
            fn kind() -> BindKind {
                BindKind::$kind
            }

            fn into_bind(self) -> BindValue<'q> {
                let convert: fn($ty) -> _ = $convert;
                BindValue::$kind(convert(self))
            }
        }
    )*};
}

binds! {
    bool => Bool(|v| v);
    &'q bool => Bool(|v| *v);
    i32 => I32(|v| v);
    &'q i32 => I32(|v| *v);
    i64 => I64(|v| v);
    &'q i64 => I64(|v| *v);
    f64 => F64(|v| v);
    &'q f64 => F64(|v| *v);
    &'q str => Text(Cow::Borrowed);
    String => Text(Cow::Owned);
    &'q String => Text(|v| Cow::Borrowed(v.as_str()));
    Cow<'q, str> => Text(|v| v);
    &'q [u8] => Bytes(Cow::Borrowed);
    Vec<u8> => Bytes(Cow::Owned);
    &'q Vec<u8> => Bytes(|v| Cow::Borrowed(v.as_slice()));
}

impl<'q, T: Bind<'q>> Bind<'q> for Option<T> {
    fn kind() -> BindKind {
        T::kind()
    }

    fn into_bind(self) -> BindValue<'q> {
        self.map_or_else(|| BindValue::Null(T::kind()), T::into_bind)
    }
}

impl<'q, T> Bind<'q> for &'q Option<T>
where
    &'q T: Bind<'q>,
{
    fn kind() -> BindKind {
        <&'q T>::kind()
    }

    fn into_bind(self) -> BindValue<'q> {
        self.as_ref().into_bind()
    }
}

/// A reference to a reference: what iterating a `Vec<&T>` gives.
impl<'q, T: ?Sized> Bind<'q> for &'q &T
where
    &'q T: Bind<'q>,
{
    fn kind() -> BindKind {
        <&'q T>::kind()
    }

    fn into_bind(self) -> BindValue<'q> {
        <&'q T>::into_bind(self)
    }
}

/// A statement's binds in order, taken out of one by [`Query::into_parts`].
#[derive(Default)]
pub struct Binds<'q> {
    /// The first [`INLINE_BINDS`].
    inline: [Option<BindValue<'q>>; INLINE_BINDS],
    rest: Vec<BindValue<'q>>,
}

impl<'q> Binds<'q> {
    fn push(&mut self, value: BindValue<'q>) {
        match self.inline.iter_mut().find(|slot| slot.is_none()) {
            Some(slot) => *slot = Some(value),
            None => self.rest.push(value),
        }
    }

    fn len(&self) -> usize {
        self.inline.iter().flatten().count() + self.rest.len()
    }

    fn into_sqlite(self) -> Result<SqliteArguments, BoxDynError> {
        let mut arguments = SqliteArguments::default();
        arguments.reserve(self.len(), 0);
        for value in self.inline.into_iter().flatten().chain(self.rest) {
            match value {
                BindValue::Null(_) => arguments.add(None::<bool>),
                BindValue::Bool(value) => arguments.add(value),
                BindValue::I32(value) => arguments.add(value),
                BindValue::I64(value) => arguments.add(value),
                BindValue::F64(value) => arguments.add(value),
                // One allocation; sqlx makes two of a `&str`.
                BindValue::Text(Cow::Borrowed(value)) => arguments.add(Arc::<str>::from(value)),
                BindValue::Text(Cow::Owned(value)) => arguments.add(value),
                BindValue::Bytes(value) => arguments.add(value),
            }?;
        }
        Ok(arguments)
    }
}

/// Something a statement runs on: a [`Pool`], a [`Conn`] or a [`Tx`] (`&pool`,
/// `&mut conn`, `&mut *tx`). A function that takes any of them is generic over
/// it, as sqlx's are over `SqliteExecutor`. sqlx's own handles do not implement
/// it: what runs on one of those is written for SQLite.
pub trait Executor<'c>: Send {
    /// The backend's own handle.
    fn handle(self) -> Handle<'c>;
}

/// Compile-time proof that [`Executor`] is object-safe.
fn _assert_object_safe_executor(_: &dyn Executor<'_>) {}

/// The native handle an [`Executor`] stands for.
#[derive(Debug)]
pub enum Handle<'c> {
    /// A pool of SQLite connections.
    SqlitePool(&'c SqlitePool),
    /// One SQLite connection, in a transaction or not.
    SqliteConn(&'c mut SqliteConnection),
}

/// A connection pool, of whichever backend is open.
#[derive(Debug, Clone)]
pub enum Pool {
    /// SQLite.
    Sqlite(SqlitePool),
}

impl Pool {
    /// Takes a connection from the pool, waiting for one to be free.
    ///
    /// # Errors
    /// Returns sqlx's error when none can be had: the pool is closed, its
    /// acquire timeout passed, or connecting failed.
    pub async fn acquire(&self) -> Result<Conn<'static>, Error> {
        match self {
            Self::Sqlite(pool) => pool.acquire().await.map(Conn::SqlitePooled),
        }
    }

    /// Begins a transaction on a connection of the pool. One that writes begins
    /// with [`Pool::begin_write`].
    ///
    /// # Errors
    /// As [`Pool::acquire`], or when `BEGIN` fails.
    pub async fn begin(&self) -> Result<Tx<'static>, Error> {
        match self {
            Self::Sqlite(pool) => pool.begin().await.map(Conn::SqliteTx).map(Tx),
        }
    }

    /// Begins a transaction that writes, on [`Database::writer`]. It holds the
    /// database's write lock from the start (`BEGIN IMMEDIATE`), so what it
    /// reads is still so when it writes.
    ///
    /// [`Database::writer`]: crate::Database::writer
    ///
    /// # Errors
    /// As [`Pool::begin`], and `SQLITE_BUSY` when another process kept the lock
    /// for longer than the busy timeout.
    pub async fn begin_write(&self) -> Result<Tx<'static>, Error> {
        match self {
            Self::Sqlite(pool) => pool.begin_with("BEGIN IMMEDIATE").await,
        }
        .map(Conn::SqliteTx)
        .map(Tx)
    }

    /// How many connections it holds, idle ones included.
    #[must_use]
    pub fn size(&self) -> u32 {
        match self {
            Self::Sqlite(pool) => pool.size(),
        }
    }

    /// How many of them are idle.
    #[must_use]
    pub fn num_idle(&self) -> usize {
        match self {
            Self::Sqlite(pool) => pool.num_idle(),
        }
    }

    /// Closes the pool, waiting for checked-out connections to be returned.
    pub async fn close(&self) {
        match self {
            Self::Sqlite(pool) => pool.close().await,
        }
    }

    /// Whether [`Pool::close`] was called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        match self {
            Self::Sqlite(pool) => pool.is_closed(),
        }
    }
}

impl<'c> Executor<'c> for &'c Pool {
    fn handle(self) -> Handle<'c> {
        match self {
            Pool::Sqlite(pool) => Handle::SqlitePool(pool),
        }
    }
}

/// One connection to the backend: from a pool, or in a transaction (what a
/// [`Tx`] dereferences to).
#[derive(Debug)]
pub enum Conn<'c> {
    /// A SQLite pool's connection.
    SqlitePooled(PoolConnection<Sqlite>),
    /// A SQLite transaction.
    SqliteTx(Transaction<'c, Sqlite>),
}

impl Conn<'_> {
    /// Begins a transaction, or a savepoint when this is one already.
    ///
    /// # Errors
    /// Returns sqlx's error when the statement that begins it fails.
    pub async fn begin(&mut self) -> Result<Tx<'_>, Error> {
        match self {
            Self::SqlitePooled(conn) => conn.begin().await,
            Self::SqliteTx(tx) => tx.begin().await,
        }
        .map(Conn::SqliteTx)
        .map(Tx)
    }

    /// How many prepared statements it keeps, for the tests that count them.
    #[must_use]
    pub fn cached_statements_size(&self) -> usize {
        match self {
            Self::SqlitePooled(conn) => conn.cached_statements_size(),
            Self::SqliteTx(tx) => tx.cached_statements_size(),
        }
    }
}

impl<'c> Executor<'c> for &'c mut Conn<'_> {
    fn handle(self) -> Handle<'c> {
        Handle::SqliteConn(match self {
            Conn::SqlitePooled(conn) => conn,
            Conn::SqliteTx(tx) => tx,
        })
    }
}

/// A transaction, or a savepoint in one, rolled back unless [`Tx::commit`] is
/// called. It dereferences to its [`Conn`], so a statement runs on `&mut *tx`
/// and a helper that takes a connection takes `&mut tx`.
#[derive(Debug)]
pub struct Tx<'c>(Conn<'c>);

impl Tx<'_> {
    /// Keeps what the transaction did.
    ///
    /// # Errors
    /// Returns sqlx's error when `COMMIT` fails, and [`Error::Protocol`] when
    /// the connection was swapped for one in no transaction.
    pub async fn commit(self) -> Result<(), Error> {
        match self.0 {
            Conn::SqliteTx(tx) => tx.commit().await,
            Conn::SqlitePooled(_) => Err(not_a_transaction()),
        }
    }

    /// Undoes what the transaction did.
    ///
    /// # Errors
    /// Returns sqlx's error when `ROLLBACK` fails, and [`Error::Protocol`] when
    /// the connection was swapped for one in no transaction.
    pub async fn rollback(self) -> Result<(), Error> {
        match self.0 {
            Conn::SqliteTx(tx) => tx.rollback().await,
            Conn::SqlitePooled(_) => Err(not_a_transaction()),
        }
    }
}

/// The error of a [`Tx`] whose connection was swapped, through its `DerefMut`,
/// for one that is in no transaction.
fn not_a_transaction() -> Error {
    Error::Protocol("the connection is not in a transaction".to_owned())
}

impl<'c> Deref for Tx<'c> {
    type Target = Conn<'c>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Tx<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// A row a statement read, of whichever backend it ran on.
#[derive(Debug)]
pub enum Row {
    /// SQLite's.
    Sqlite(SqliteRow),
}

impl Row {
    /// The value of a column, by name or position.
    ///
    /// # Panics
    /// When there is no such column or its value is not a `T`. [`Row::try_get`]
    /// returns the error.
    #[must_use]
    #[track_caller]
    pub fn get<'r, T, I>(&'r self, index: I) -> T
    where
        T: Decode<'r, Sqlite> + Type<Sqlite>,
        I: ColumnIndex<SqliteRow>,
    {
        match self {
            Self::Sqlite(row) => row.get(index),
        }
    }

    /// The value of a column, by name or position.
    ///
    /// # Errors
    /// Returns sqlx's error, naming the column, when there is no such column or
    /// its value is not a `T`.
    pub fn try_get<'r, T, I>(&'r self, index: I) -> Result<T, Error>
    where
        T: Decode<'r, Sqlite> + Type<Sqlite>,
        I: ColumnIndex<SqliteRow>,
    {
        match self {
            Self::Sqlite(row) => row.try_get(index),
        }
    }

    /// The whole row as a `T`, as [`query_as`] reads it: what `T::from_row(&row)`
    /// is for sqlx's rows.
    ///
    /// # Errors
    /// Returns sqlx's error when the row is not a `T`.
    pub fn decode<T: for<'r> FromRow<'r, SqliteRow>>(&self) -> Result<T, Error> {
        match self {
            Self::Sqlite(row) => T::from_row(row),
        }
    }
}

/// What a statement that returns no rows did.
#[derive(Debug)]
pub struct QueryResult {
    rows_affected: u64,
}

impl QueryResult {
    /// How many rows it inserted, changed or deleted.
    #[must_use]
    pub fn rows_affected(&self) -> u64 {
        self.rows_affected
    }
}

/// A statement whose rows are read as [`Row`]s, made by [`query`].
#[must_use = "a statement does nothing until it is executed or fetched"]
pub struct Query<'q> {
    sql: SqlStr,
    binds: Binds<'q>,
}

/// A statement whose rows are read as `T`s, made by [`query_as`].
#[must_use = "a statement does nothing until it is fetched"]
pub struct QueryAs<'q, T> {
    inner: Query<'q>,
    output: PhantomData<fn() -> T>,
}

/// A statement whose rows are read as their first column, made by
/// [`query_scalar`].
#[must_use = "a statement does nothing until it is fetched"]
pub struct QueryScalar<'q, T> {
    inner: QueryAs<'q, (T,)>,
}

/// A statement whose rows, if any, are read as [`Row`]s.
///
/// The SQL is a `&'static str`; SQL built at run time says so with
/// [`AssertSqlSafe`].
pub fn query<'q>(sql: impl SqlSafeStr) -> Query<'q> {
    Query {
        sql: sql.into_sql_str(),
        binds: Binds::default(),
    }
}

/// A statement whose rows are read as `T`s: a struct that derives
/// `sqlx::FromRow`, or a tuple of the columns.
pub fn query_as<'q, T>(sql: impl SqlSafeStr) -> QueryAs<'q, T> {
    QueryAs {
        inner: query(sql),
        output: PhantomData,
    }
}

/// A statement whose rows are read as their first column.
pub fn query_scalar<'q, T>(sql: impl SqlSafeStr) -> QueryScalar<'q, T> {
    QueryScalar {
        inner: query_as(sql),
    }
}

/// How sqlx's SQLite driver takes the statement: its text as written, and the
/// binds encoded for SQLite.
impl<'q> Execute<'q, Sqlite> for Query<'q> {
    fn sql(self) -> SqlStr {
        self.sql
    }

    fn statement(&self) -> Option<&sqlx::sqlite::SqliteStatement> {
        None
    }

    fn take_arguments(&mut self) -> Result<Option<SqliteArguments>, BoxDynError> {
        std::mem::take(&mut self.binds).into_sqlite().map(Some)
    }

    fn persistent(&self) -> bool {
        true
    }
}

impl<'q> Query<'q> {
    /// Binds the next value.
    pub fn bind(mut self, value: impl Bind<'q>) -> Self {
        self.binds.push(value.into_bind());
        self
    }

    /// The statement's text and its binds, for a [`QueryBuilder`] that goes on
    /// from them ([`QueryBuilder::with_arguments`]).
    #[must_use]
    pub fn into_parts(self) -> (SqlStr, Binds<'q>) {
        (self.sql, self.binds)
    }

    /// Runs the statement and says how many rows it changed.
    ///
    /// # Errors
    /// Returns sqlx's error when no connection can be had or the statement
    /// fails.
    pub async fn execute<'c>(self, executor: impl Executor<'c>) -> Result<QueryResult, Error> {
        let done = match executor.handle() {
            Handle::SqlitePool(pool) => sqlx::Executor::execute(pool, self).await,
            Handle::SqliteConn(conn) => sqlx::Executor::execute(conn, self).await,
        }?;
        Ok(QueryResult {
            rows_affected: done.rows_affected(),
        })
    }

    /// Streams the rows. The statement runs once the stream is polled.
    pub fn fetch<'e, 'c: 'e>(self, executor: impl Executor<'c>) -> BoxStream<'e, Result<Row, Error>>
    where
        'q: 'e,
    {
        self.stream(executor, Ok)
    }

    /// Reads every row.
    ///
    /// # Errors
    /// As [`Query::execute`].
    pub async fn fetch_all<'c>(self, executor: impl Executor<'c>) -> Result<Vec<Row>, Error> {
        self.fetch(executor).try_collect().await
    }

    /// Reads the first row.
    ///
    /// # Errors
    /// [`Error::RowNotFound`] when there is none, else as [`Query::execute`].
    pub async fn fetch_one<'c>(self, executor: impl Executor<'c>) -> Result<Row, Error> {
        self.fetch_optional(executor)
            .await?
            .ok_or(Error::RowNotFound)
    }

    /// Reads the first row, if there is one.
    ///
    /// # Errors
    /// As [`Query::execute`].
    pub async fn fetch_optional<'c>(
        self,
        executor: impl Executor<'c>,
    ) -> Result<Option<Row>, Error> {
        let row = match executor.handle() {
            Handle::SqlitePool(pool) => sqlx::Executor::fetch_optional(pool, self).await,
            Handle::SqliteConn(conn) => sqlx::Executor::fetch_optional(conn, self).await,
        }?;
        Ok(row.map(Row::Sqlite))
    }

    /// The rows, each through `read`, in the one stream every `fetch` and
    /// `fetch_all` is.
    fn stream<'e, 'c: 'e, T: 'e>(
        self,
        executor: impl Executor<'c>,
        read: impl Fn(Row) -> Result<T, Error> + Send + 'e,
    ) -> BoxStream<'e, Result<T, Error>>
    where
        'q: 'e,
    {
        let rows = match executor.handle() {
            Handle::SqlitePool(pool) => sqlx::Executor::fetch(pool, self),
            Handle::SqliteConn(conn) => sqlx::Executor::fetch(conn, self),
        };
        rows.map(move |row| read(Row::Sqlite(row?))).boxed()
    }
}

impl<'q, T> QueryAs<'q, T> {
    /// Binds the next value.
    pub fn bind(mut self, value: impl Bind<'q>) -> Self {
        self.inner = self.inner.bind(value);
        self
    }
}

impl<'q, T> QueryAs<'q, T>
where
    T: Send + Unpin + for<'r> FromRow<'r, SqliteRow>,
{
    /// Streams the rows. The statement runs once the stream is polled.
    pub fn fetch<'e, 'c: 'e>(self, executor: impl Executor<'c>) -> BoxStream<'e, Result<T, Error>>
    where
        'q: 'e,
        T: 'e,
    {
        self.inner.stream(executor, |row| row.decode())
    }

    /// Reads every row.
    ///
    /// # Errors
    /// As [`Query::execute`], or when a row is not a `T`.
    pub async fn fetch_all<'c>(self, executor: impl Executor<'c>) -> Result<Vec<T>, Error> {
        self.fetch(executor).try_collect().await
    }

    /// Reads the first row.
    ///
    /// # Errors
    /// [`Error::RowNotFound`] when there is none, else as
    /// [`QueryAs::fetch_all`].
    pub async fn fetch_one<'c>(self, executor: impl Executor<'c>) -> Result<T, Error> {
        self.inner.fetch_one(executor).await?.decode()
    }

    /// Reads the first row, if there is one.
    ///
    /// # Errors
    /// As [`QueryAs::fetch_all`].
    pub async fn fetch_optional<'c>(self, executor: impl Executor<'c>) -> Result<Option<T>, Error> {
        let row = self.inner.fetch_optional(executor).await?;
        row.map(|row| row.decode()).transpose()
    }
}

impl<'q, T> QueryScalar<'q, T> {
    /// Binds the next value.
    pub fn bind(mut self, value: impl Bind<'q>) -> Self {
        self.inner = self.inner.bind(value);
        self
    }
}

impl<'q, T> QueryScalar<'q, T>
where
    T: Send + Unpin,
    (T,): for<'r> FromRow<'r, SqliteRow>,
{
    /// Streams the values. The statement runs once the stream is polled.
    pub fn fetch<'e, 'c: 'e>(self, executor: impl Executor<'c>) -> BoxStream<'e, Result<T, Error>>
    where
        'q: 'e,
        T: 'e,
    {
        self.inner
            .inner
            .stream(executor, |row| row.decode().map(|(value,)| value))
    }

    /// Reads every value.
    ///
    /// # Errors
    /// As [`Query::execute`], or when a value is not a `T`.
    pub async fn fetch_all<'c>(self, executor: impl Executor<'c>) -> Result<Vec<T>, Error> {
        self.fetch(executor).try_collect().await
    }

    /// Reads the first row's value.
    ///
    /// # Errors
    /// [`Error::RowNotFound`] when there is no row, else as
    /// [`QueryScalar::fetch_all`].
    pub async fn fetch_one<'c>(self, executor: impl Executor<'c>) -> Result<T, Error> {
        self.inner.fetch_one(executor).await.map(|(value,)| value)
    }

    /// Reads the first row's value, if there is a row.
    ///
    /// # Errors
    /// As [`QueryScalar::fetch_all`].
    pub async fn fetch_optional<'c>(self, executor: impl Executor<'c>) -> Result<Option<T>, Error> {
        let row = self.inner.fetch_optional(executor).await?;
        Ok(row.map(|(value,)| value))
    }
}
