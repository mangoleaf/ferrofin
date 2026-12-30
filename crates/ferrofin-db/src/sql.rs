//! SQL statements that run on whichever database backend is open, SQLite or
//! PostgreSQL.
//!
//! [`query`], [`query_as`] and [`query_scalar`] have sqlx's names and call
//! shape, so a call site moves from `sqlx::query(…)` to `sql::query(…)` and
//! keeps its SQL text, which is SQLite's and which SQLite executes unchanged. On
//! PostgreSQL [`render()`]'s text of it runs, or an error names what no rule knows.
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
use std::task::Poll;

use futures_util::stream::{self, BoxStream, StreamExt as _, TryStreamExt as _};
use sqlx::error::BoxDynError;
use sqlx::pool::PoolConnection;
use sqlx::postgres::{PgPool, PgRow, Postgres};
use sqlx::sqlite::{Sqlite, SqliteArguments, SqliteConnection, SqlitePool, SqliteRow};
use sqlx::{
    Arguments as _, ColumnIndex, Connection as _, Decode, Error, Execute, FromRow, Row as _,
    SqlStr, Transaction, Type,
};

use crate::request_time;

pub use sqlx::{AssertSqlSafe, SqlSafeStr};

use crate::PADDED_LIST_MAX;

mod postgres;
mod query_builder;
mod render;
mod rendered;
#[cfg(debug_assertions)]
mod run_time;

pub use postgres::On;
pub use query_builder::{QueryBuilder, Separated};
pub use render::{Param, RenderError, render, render_as};

/// A database a statement can run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// SQLite.
    Sqlite,
    /// PostgreSQL.
    Postgres,
}

/// How long an entry of a PostgreSQL btree index can be: a third of an 8 KiB page,
/// `BTMaxItemSize` there. A longer one fits only if it compresses to less.
pub(crate) const INDEX_ENTRY_LIMIT: usize = 2704;

/// How many bytes of text such an entry has room for. The others are for two ids of 36
/// bytes beside a text, a user's and an item's, and 32 for the entry's header and the
/// length and alignment of each column.
const INDEXED_TEXT_LIMIT: usize = INDEX_ENTRY_LIMIT - 104;

/// The longest list one read asks for on PostgreSQL, where a list is one array. 256 to
/// 4,096 is sensible: a longer one saves few round trips more, and the rows of all its
/// values are in memory at once.
const ARRAY_LIST_MAX: usize = 2_048;

impl Backend {
    /// How many bytes of text one entry of an index can hold, all its columns
    /// together; `None` where any fits. A row with more is refused whole.
    #[must_use]
    pub fn indexed_text_limit(self) -> Option<usize> {
        (self == Self::Postgres).then_some(INDEXED_TEXT_LIMIT)
    }

    /// How many values one `IN (…)` read of a long list asks for
    /// ([`padded_in_chunks`](crate::padded_in_chunks)): [`PADDED_LIST_MAX`] on SQLite, which
    /// binds each, more on PostgreSQL, which binds one array.
    ///
    /// A list that no array holds, one of rows (`VALUES (?), …`) or one compared under a
    /// `COLLATE`, binds each value there too and gains nothing: it takes [`PADDED_LIST_MAX`].
    #[must_use]
    pub fn list_max(self) -> usize {
        match self {
            Self::Sqlite => PADDED_LIST_MAX,
            Self::Postgres => ARRAY_LIST_MAX,
        }
    }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
#[derive(Default, Clone)]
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

    fn get(&self, at: usize) -> Option<&BindValue<'q>> {
        match self.inline.get(at) {
            Some(value) => value.as_ref(),
            None => self.rest.get(at - INLINE_BINDS),
        }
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
    /// PostgreSQL's pools and connections.
    Postgres(On<'c>),
}

/// A connection pool, of whichever backend is open.
#[derive(Debug, Clone)]
pub enum Pool {
    /// SQLite.
    Sqlite(SqlitePool),
    /// PostgreSQL's reader pool.
    Postgres(PgPool),
    /// PostgreSQL's writer pool: whatever writes through it takes the write
    /// lock, a transaction or a single statement.
    PostgresWriter(PgPool),
}

impl Pool {
    /// Takes a connection from the pool, waiting for one to be free.
    ///
    /// # Errors
    /// Returns sqlx's error when none can be had: the pool is closed, its
    /// acquire timeout passed, or connecting failed.
    pub async fn acquire(&self) -> Result<Conn<'static>, Error> {
        let _counted = request_time::count(true);
        match self {
            Self::Sqlite(pool) => pool.acquire().await.map(Conn::SqlitePooled),
            Self::Postgres(pool) => pool.acquire().await.map(Conn::PostgresPooled),
            Self::PostgresWriter(pool) => pool.acquire().await.map(Conn::PostgresWriter),
        }
    }

    /// Begins a transaction on a connection of the pool, for reads that must see
    /// the same rows: `REPEATABLE READ READ ONLY` on PostgreSQL, where a write in
    /// it is an error. One that writes begins with [`Pool::begin_write`], which
    /// this is on PostgreSQL's writer.
    ///
    /// # Errors
    /// As [`Pool::acquire`], or when `BEGIN` fails.
    pub async fn begin(&self) -> Result<Tx<'static>, Error> {
        let _counted = request_time::count(true);
        match self {
            Self::Sqlite(pool) => pool.begin().await.map(Conn::SqliteTx).map(Tx),
            Self::Postgres(pool) => pool
                .begin_with(postgres::BEGIN_READ)
                .await
                .map(Tx::on_postgres),
            Self::PostgresWriter(_) => self.begin_write().await,
        }
    }

    /// Begins a transaction that writes, on [`Database::writer`]. It holds the
    /// database's write lock from the start (`BEGIN IMMEDIATE`; on PostgreSQL an
    /// advisory lock every server takes), so what it reads is still so when it
    /// writes.
    ///
    /// [`Database::writer`]: crate::Database::writer
    ///
    /// # Errors
    /// As [`Pool::begin`], and `SQLITE_BUSY`, or PostgreSQL's
    /// `lock_not_available`, when another process kept the lock for longer than
    /// the busy timeout.
    pub async fn begin_write(&self) -> Result<Tx<'static>, Error> {
        let _counted = request_time::count(true);
        match self {
            Self::Sqlite(pool) => pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map(Conn::SqliteTx)
                .map(Tx),
            Self::Postgres(pool) | Self::PostgresWriter(pool) => {
                postgres::begin_write(pool).await.map(Tx::on_postgres)
            }
        }
    }

    /// Begins a write transaction that is serialised by the row locks it takes
    /// instead of the database-wide writer lock of [`Pool::begin_write`].
    ///
    /// Only [`Database::begin_key_write`](crate::Database::begin_key_write) uses
    /// it, on the dedicated configuration pool: it locks its
    /// `FerrofinConfigVersions` row and touches nothing a general write could
    /// tear. On PostgreSQL it is an explicit `READ COMMITTED` transaction, so a
    /// writer waiting on a row lock sees the version the other pod committed; on
    /// SQLite it is [`Pool::begin_write`], since the single writer connection
    /// already serialises every write.
    pub(crate) async fn begin_row_locked(&self) -> Result<Tx<'static>, Error> {
        let _counted = request_time::count(true);
        match self {
            Self::Sqlite(pool) => pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map(Conn::SqliteTx)
                .map(Tx),
            Self::Postgres(pool) => postgres::begin_row_locked(pool).await.map(Tx::on_postgres),
            Self::PostgresWriter(_) => Err(Error::Protocol(
                "the row-locked configuration write uses its dedicated pool".to_owned(),
            )),
        }
    }

    /// How many connections it holds, idle ones included.
    #[must_use]
    pub fn size(&self) -> u32 {
        match self {
            Self::Sqlite(pool) => pool.size(),
            Self::Postgres(pool) | Self::PostgresWriter(pool) => pool.size(),
        }
    }

    /// How many of them are idle.
    #[must_use]
    pub fn num_idle(&self) -> usize {
        match self {
            Self::Sqlite(pool) => pool.num_idle(),
            Self::Postgres(pool) | Self::PostgresWriter(pool) => pool.num_idle(),
        }
    }

    /// Closes the pool, waiting for checked-out connections to be returned.
    pub async fn close(&self) {
        match self {
            Self::Sqlite(pool) => pool.close().await,
            Self::Postgres(pool) | Self::PostgresWriter(pool) => pool.close().await,
        }
    }

    /// Whether [`Pool::close`] was called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        match self {
            Self::Sqlite(pool) => pool.is_closed(),
            Self::Postgres(pool) | Self::PostgresWriter(pool) => pool.is_closed(),
        }
    }
}

impl<'c> Executor<'c> for &'c Pool {
    fn handle(self) -> Handle<'c> {
        match self {
            Pool::Sqlite(pool) => Handle::SqlitePool(pool),
            Pool::Postgres(pool) => Handle::Postgres(On::Pool(pool)),
            Pool::PostgresWriter(pool) => Handle::Postgres(On::Writer(pool)),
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
    /// A connection of PostgreSQL's reader pool.
    PostgresPooled(PoolConnection<Postgres>),
    /// A connection of PostgreSQL's writer pool ([`Pool::PostgresWriter`]).
    PostgresWriter(PoolConnection<Postgres>),
    /// A PostgreSQL transaction.
    PostgresTx {
        /// sqlx's.
        tx: Transaction<'c, Postgres>,
        /// Whether a statement in it failed, one undone with its savepoint not
        /// counted: nothing of the transaction can be kept then.
        failed: bool,
    },
}

impl Conn<'_> {
    /// Which database it is a connection of.
    #[must_use]
    pub fn backend(&self) -> Backend {
        match self {
            Self::SqlitePooled(_) | Self::SqliteTx(_) => Backend::Sqlite,
            Self::PostgresPooled(_) | Self::PostgresWriter(_) | Self::PostgresTx { .. } => {
                Backend::Postgres
            }
        }
    }

    /// Begins a transaction as [`Pool::begin`] does, or a savepoint when this is
    /// one already.
    ///
    /// # Errors
    /// Returns sqlx's error when the statement that begins it fails.
    pub async fn begin(&mut self) -> Result<Tx<'_>, Error> {
        // On the writer it waits for the write lock.
        let _counted = request_time::count(matches!(self, Self::PostgresWriter(_)));
        match self {
            Self::SqlitePooled(conn) => conn.begin().await.map(Conn::SqliteTx).map(Tx),
            Self::SqliteTx(tx) => tx.begin().await.map(Conn::SqliteTx).map(Tx),
            Self::PostgresPooled(conn) => conn
                .begin_with(postgres::BEGIN_READ)
                .await
                .map(Tx::on_postgres),
            Self::PostgresWriter(conn) => postgres::begin_write_on(conn).await.map(Tx::on_postgres),
            Self::PostgresTx { tx, failed } => {
                postgres::noted(tx.begin().await, failed).map(Tx::on_postgres)
            }
        }
    }

    /// How many prepared statements it keeps, for the tests that count them.
    #[must_use]
    pub fn cached_statements_size(&self) -> usize {
        match self {
            Self::SqlitePooled(conn) => conn.cached_statements_size(),
            Self::SqliteTx(tx) => tx.cached_statements_size(),
            Self::PostgresPooled(conn) | Self::PostgresWriter(conn) => {
                conn.cached_statements_size()
            }
            Self::PostgresTx { tx, .. } => tx.cached_statements_size(),
        }
    }
}

impl<'c> Executor<'c> for &'c mut Conn<'_> {
    fn handle(self) -> Handle<'c> {
        match self {
            Conn::SqlitePooled(conn) => Handle::SqliteConn(conn),
            Conn::SqliteTx(tx) => Handle::SqliteConn(tx),
            Conn::PostgresPooled(conn) => Handle::Postgres(On::Conn(conn)),
            Conn::PostgresWriter(conn) => Handle::Postgres(On::WriterConn(conn)),
            Conn::PostgresTx { tx, failed } => Handle::Postgres(On::Tx(tx, failed)),
        }
    }
}

/// A transaction, or a savepoint in one, rolled back unless [`Tx::commit`] is
/// called. It dereferences to its [`Conn`], so a statement runs on `&mut *tx`
/// and a helper that takes a connection takes `&mut tx`.
#[derive(Debug)]
pub struct Tx<'c>(Conn<'c>);

impl<'c> Tx<'c> {
    fn on_postgres(tx: Transaction<'c, Postgres>) -> Self {
        Self(Conn::PostgresTx { tx, failed: false })
    }
}

impl Tx<'_> {
    /// Keeps what the transaction did.
    ///
    /// # Errors
    /// Returns sqlx's error when `COMMIT` fails, and [`Error::Protocol`] when
    /// the connection was swapped for one in no transaction. On PostgreSQL also
    /// when a statement in it failed: that undoes the whole transaction there,
    /// where SQLite undoes the statement. A savepoint keeps the rest, one that
    /// [`Conn::begin`] began: a `SAVEPOINT` sent as a statement is not seen here.
    pub async fn commit(self) -> Result<(), Error> {
        let _counted = request_time::count(false);
        match self.0 {
            Conn::SqliteTx(tx) => tx.commit().await,
            Conn::PostgresTx { tx, failed } => postgres::commit(tx, failed).await,
            Conn::SqlitePooled(_) | Conn::PostgresPooled(_) | Conn::PostgresWriter(_) => {
                Err(not_a_transaction())
            }
        }
    }

    /// Undoes what the transaction did.
    ///
    /// # Errors
    /// Returns sqlx's error when `ROLLBACK` fails, and [`Error::Protocol`] when
    /// the connection was swapped for one in no transaction.
    pub async fn rollback(self) -> Result<(), Error> {
        let _counted = request_time::count(false);
        match self.0 {
            Conn::SqliteTx(tx) => tx.rollback().await,
            Conn::PostgresTx { tx, .. } => tx.rollback().await,
            Conn::SqlitePooled(_) | Conn::PostgresPooled(_) | Conn::PostgresWriter(_) => {
                Err(not_a_transaction())
            }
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
    /// PostgreSQL's.
    Postgres(PgRow),
}

/// A type a column reads as, whichever the backend.
pub trait Column<'r>:
    Decode<'r, Sqlite> + Type<Sqlite> + Decode<'r, Postgres> + Type<Postgres>
{
}

impl<'r, T> Column<'r> for T where
    T: Decode<'r, Sqlite> + Type<Sqlite> + Decode<'r, Postgres> + Type<Postgres>
{
}

/// What names a column of a [`Row`]: its name or its position.
pub trait ColumnKey: ColumnIndex<SqliteRow> + ColumnIndex<PgRow> {}

impl<I: ColumnIndex<SqliteRow> + ColumnIndex<PgRow>> ColumnKey for I {}

/// A type a whole [`Row`] reads as: a struct that derives `sqlx::FromRow`, or a
/// tuple of its columns.
pub trait FromAnyRow: for<'r> FromRow<'r, SqliteRow> + for<'r> FromRow<'r, PgRow> {}

impl<T> FromAnyRow for T where T: for<'r> FromRow<'r, SqliteRow> + for<'r> FromRow<'r, PgRow> {}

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
        T: Column<'r>,
        I: ColumnKey,
    {
        match self {
            Self::Sqlite(row) => row.get(index),
            Self::Postgres(row) => row.get(index),
        }
    }

    /// The value of a column, by name or position.
    ///
    /// # Errors
    /// Returns sqlx's error, naming the column, when there is no such column or
    /// its value is not a `T`.
    pub fn try_get<'r, T, I>(&'r self, index: I) -> Result<T, Error>
    where
        T: Column<'r>,
        I: ColumnKey,
    {
        match self {
            Self::Sqlite(row) => row.try_get(index),
            Self::Postgres(row) => row.try_get(index),
        }
    }

    /// The whole row as a `T`, as [`query_as`] reads it: what `T::from_row(&row)`
    /// is for sqlx's rows.
    ///
    /// # Errors
    /// Returns sqlx's error when the row is not a `T`.
    pub fn decode<T: FromAnyRow>(&self) -> Result<T, Error> {
        match self {
            Self::Sqlite(row) => T::from_row(row),
            Self::Postgres(row) => T::from_row(row),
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
    /// PostgreSQL's text, for a statement that has its own there.
    on_postgres: Option<&'static str>,
    binds: Binds<'q>,
    /// [`QueryBuilder::plan_each_time`].
    plan_each_time: bool,
    /// [`QueryBuilder::lists_without_arrays`].
    without_arrays: bool,
    /// In a request, while the statement waits for its connection. Nothing says when
    /// a pool has given it one, but sqlx's drivers take the binds right after, so
    /// that ends it. sqlx promises no such order: `tests/request_time.rs` checks it.
    waiting: Option<request_time::Waiting>,
    #[cfg(debug_assertions)]
    origin: run_time::Origin,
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
#[cfg_attr(debug_assertions, track_caller)]
pub fn query<'q>(sql: impl SqlSafeStr) -> Query<'q> {
    Query {
        sql: sql.into_sql_str(),
        on_postgres: None,
        binds: Binds::default(),
        plan_each_time: false,
        without_arrays: false,
        waiting: None,
        #[cfg(debug_assertions)]
        origin: run_time::Origin::here(),
    }
}

/// A statement whose rows are read as `T`s: a struct that derives
/// `sqlx::FromRow`, or a tuple of the columns.
#[cfg_attr(debug_assertions, track_caller)]
pub fn query_as<'q, T>(sql: impl SqlSafeStr) -> QueryAs<'q, T> {
    query(sql).read_as()
}

/// A statement whose rows are read as their first column.
#[cfg_attr(debug_assertions, track_caller)]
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
        #[cfg(debug_assertions)]
        run_time::check(self);
        self.waiting = None;
        std::mem::take(&mut self.binds).into_sqlite().map(Some)
    }

    fn persistent(&self) -> bool {
        true
    }
}

impl<'q> Query<'q> {
    /// Runs `sql`, in PostgreSQL's own spelling (`$1`), when the backend is
    /// PostgreSQL. It takes the same binds and answers with the same columns.
    ///
    /// The last resort, for what no rule of [`render()`] can say, such as
    /// `sqlite_sequence`. `tests/postgres_texts.rs` lists every statement that has
    /// one, and with a server refuses it where the rendered text would run. One that
    /// writes must not start with `SELECT`, which runs without the write lock.
    pub fn on_postgres(mut self, sql: &'static str) -> Self {
        self.on_postgres = Some(sql);
        self
    }

    /// The statement with its rows read as `T`s.
    fn read_as<T>(self) -> QueryAs<'q, T> {
        QueryAs {
            #[cfg(debug_assertions)]
            inner: Query {
                origin: self.origin.read_as::<T>(),
                ..self
            },
            #[cfg(not(debug_assertions))]
            inner: self,
            output: PhantomData,
        }
    }

    /// Binds the next value.
    pub fn bind(mut self, value: impl Bind<'q>) -> Self {
        self.binds.push(value.into_bind());
        self
    }

    /// The statement's text and its binds, for a [`QueryBuilder`] that goes on
    /// from them ([`QueryBuilder::with_arguments`]). A text of
    /// [`Query::on_postgres`], a [`QueryBuilder::plan_each_time`] or a
    /// [`QueryBuilder::lists_without_arrays`] would be lost, which a debug build refuses.
    #[must_use]
    pub fn into_parts(self) -> (SqlStr, Binds<'q>) {
        debug_assert!(self.on_postgres.is_none(), "{:?}", self.on_postgres);
        debug_assert!(!self.plan_each_time, "plan_each_time would be lost");
        debug_assert!(!self.without_arrays, "lists_without_arrays would be lost");
        (self.sql, self.binds)
    }

    /// Counts the statement in the time of its request until the guard is dropped,
    /// first as waiting unless it runs on a connection that is ready for it.
    fn count(&mut self, on: &Handle<'_>) -> Option<request_time::Open> {
        let ready = matches!(
            on,
            Handle::SqliteConn(_) | Handle::Postgres(On::Conn(_) | On::Tx(..))
        );
        let (open, waiting) = request_time::count(!ready);
        self.waiting = waiting;
        open
    }

    /// Runs the statement and says how many rows it changed.
    ///
    /// # Errors
    /// Returns sqlx's error when no connection can be had or the statement
    /// fails.
    pub async fn execute<'c>(mut self, executor: impl Executor<'c>) -> Result<QueryResult, Error> {
        let on = executor.handle();
        let _open = self.count(&on);
        let done = match on {
            Handle::SqlitePool(pool) => sqlx::Executor::execute(pool, self).await,
            Handle::SqliteConn(conn) => sqlx::Executor::execute(conn, self).await,
            // Boxed here and below: the futures of the many calls on SQLite
            // would hold it otherwise.
            Handle::Postgres(on) => {
                return Box::pin(postgres::execute(on, self))
                    .await
                    .map(|rows_affected| QueryResult { rows_affected });
            }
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
        mut self,
        executor: impl Executor<'c>,
    ) -> Result<Option<Row>, Error> {
        let on = executor.handle();
        let _open = self.count(&on);
        let row = match on {
            Handle::SqlitePool(pool) => sqlx::Executor::fetch_optional(pool, self).await,
            Handle::SqliteConn(conn) => sqlx::Executor::fetch_optional(conn, self).await,
            Handle::Postgres(on) => {
                let row = Box::pin(postgres::fetch_optional(on, self)).await?;
                return Ok(row.map(Row::Postgres));
            }
        }?;
        Ok(row.map(Row::Sqlite))
    }

    /// The rows, each through `read`, in the one stream every `fetch` and
    /// `fetch_all` is.
    fn stream<'e, 'c: 'e, T: Send + 'e>(
        mut self,
        executor: impl Executor<'c>,
        read: impl Fn(Row) -> Result<T, Error> + Send + 'e,
    ) -> BoxStream<'e, Result<T, Error>>
    where
        'q: 'e,
    {
        let on = executor.handle();
        let open = self.count(&on);
        let rows = match on {
            Handle::SqlitePool(pool) => sqlx::Executor::fetch(pool, self),
            Handle::SqliteConn(conn) => sqlx::Executor::fetch(conn, self),
            Handle::Postgres(on) => return until_end(postgres::stream(on, self, read), open),
        };
        until_end(rows.map(move |row| read(Row::Sqlite(row?))).boxed(), open)
    }
}

/// `rows`, with `open` dropped once they end, or with the stream.
fn until_end<'e, T: 'e>(
    mut rows: BoxStream<'e, T>,
    mut open: Option<request_time::Open>,
) -> BoxStream<'e, T> {
    if open.is_none() {
        return rows;
    }
    stream::poll_fn(move |context| {
        let row = rows.poll_next_unpin(context);
        if let Poll::Ready(None) = row {
            drop(open.take());
        }
        row
    })
    .boxed()
}

impl<'q, T> QueryAs<'q, T> {
    /// As [`Query::on_postgres`].
    pub fn on_postgres(mut self, sql: &'static str) -> Self {
        self.inner.on_postgres = Some(sql);
        self
    }

    /// Binds the next value.
    pub fn bind(mut self, value: impl Bind<'q>) -> Self {
        self.inner = self.inner.bind(value);
        self
    }
}

impl<'q, T> QueryAs<'q, T>
where
    T: Send + Unpin + FromAnyRow,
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
    /// As [`Query::on_postgres`].
    pub fn on_postgres(mut self, sql: &'static str) -> Self {
        self.inner.inner.on_postgres = Some(sql);
        self
    }

    /// Binds the next value.
    pub fn bind(mut self, value: impl Bind<'q>) -> Self {
        self.inner = self.inner.bind(value);
        self
    }
}

impl<'q, T> QueryScalar<'q, T>
where
    T: Send + Unpin,
    (T,): FromAnyRow,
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
