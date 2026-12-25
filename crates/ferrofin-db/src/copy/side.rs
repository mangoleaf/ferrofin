//! One of the two databases of a copy: its tables, read and written as rows of
//! the same values on either backend.

use std::collections::BTreeMap;

use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use sqlx::postgres::{PgConnection, PgDatabaseError, PgRow};
use sqlx::sqlite::{SqliteConnection, SqliteRow};
use sqlx::{AssertSqlSafe, Row as _, TypeInfo as _, ValueRef as _};

use super::refused;
use super::tables::{Column, SEQ, Table};
use super::value::{Row, size};
use crate::export::drop_objects::quoted;
use crate::sql::{BindKind, BindValue};
use crate::{BATCH_BIND_CHUNK, DbError, Result, live_tv_clean, values_rows};

/// How many bytes of rows go to PostgreSQL at a time. It bounds the memory a
/// copy takes, however long the rows are; a row longer than it goes alone. For
/// 100,000 items, sizes from 64 KiB to 16 MiB took the same time, and the memory
/// grew from 31 to 351 MiB (44 MiB with this one).
const BATCH_BYTES: usize = 1024 * 1024;

/// The columns of each table, by name, without `_sqlx_migrations` (each
/// database keeps its own) and without those only PostgreSQL has: [`SEQ`] and
/// [`live_tv_clean::COLUMNS`].
pub(super) type Shape = BTreeMap<String, Vec<String>>;

/// What a statement gives.
type Sqlx<T> = std::result::Result<T, sqlx::Error>;

/// A database of a copy: a connection to it, in the transaction the copy reads
/// or writes in.
#[derive(Debug)]
pub(crate) enum Side<'c> {
    /// A SQLite file.
    Sqlite(&'c mut SqliteConnection),
    /// A PostgreSQL database, in the schema its connections work in.
    Postgres(&'c mut PgConnection),
}

impl Side<'_> {
    /// Runs `statement`.
    pub(super) async fn execute(&mut self, statement: String) -> Result<()> {
        let statement = sqlx::raw_sql(AssertSqlSafe(statement));
        match self {
            Self::Sqlite(conn) => {
                statement.execute(&mut **conn).await?;
            }
            Self::Postgres(conn) => {
                statement.execute(&mut **conn).await?;
            }
        }
        Ok(())
    }

    /// The number `query` returns.
    pub(crate) async fn number(&mut self, query: String) -> Result<i64> {
        let query = AssertSqlSafe(query);
        Ok(match self {
            Self::Sqlite(conn) => sqlx::query_scalar(query).fetch_one(&mut **conn).await?,
            Self::Postgres(conn) => sqlx::query_scalar(query).fetch_one(&mut **conn).await?,
        })
    }

    /// The rows of `query`, which selects two texts.
    pub(crate) async fn pairs(&mut self, query: String) -> Result<Vec<(String, String)>> {
        let query = AssertSqlSafe(query);
        Ok(match self {
            Self::Sqlite(conn) => sqlx::query_as(query).fetch_all(&mut **conn).await?,
            Self::Postgres(conn) => sqlx::query_as(query).fetch_all(&mut **conn).await?,
        })
    }

    /// Whether the database has the table `name`, which is one of Ferrofin's.
    pub(crate) async fn has_table(&mut self, name: &'static str) -> Result<bool> {
        let query = match self {
            Self::Sqlite(_) => {
                format!(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '{name}'"
                )
            }
            Self::Postgres(_) => format!(
                "SELECT COUNT(*) FROM pg_tables
                 WHERE schemaname = current_schema() AND tablename = '{name}'"
            ),
        };
        Ok(self.number(query).await? > 0)
    }

    /// The database's tables and their columns.
    pub(super) async fn shape(&mut self) -> Result<Shape> {
        let columns = match self {
            Self::Sqlite(_) => {
                "SELECT t.name, c.name FROM sqlite_master AS t JOIN pragma_table_info(t.name) AS c
                 WHERE t.type = 'table' AND t.name NOT GLOB 'sqlite_*' AND t.name <> '_sqlx_migrations'
                 ORDER BY t.name, c.cid"
            }
            Self::Postgres(_) => {
                "SELECT t.relname::text, a.attname::text
                 FROM pg_class AS t
                 JOIN pg_namespace AS n ON n.oid = t.relnamespace AND n.nspname = current_schema()
                 JOIN pg_attribute AS a ON a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped
                 WHERE t.relkind IN ('r', 'p') AND t.relname <> '_sqlx_migrations'
                   AND a.attname NOT IN ('FerrofinSeq', 'CleanTitle', 'CleanGenres')
                 ORDER BY t.relname, a.attnum"
            }
        };
        let mut shape = Shape::new();
        for (table, column) in self.pairs(columns.to_owned()).await? {
            shape.entry(table).or_default().push(column);
        }
        Ok(shape)
    }

    /// `column`'s name in a statement on this side.
    fn column(&self, column: &Column) -> String {
        match self {
            Self::Sqlite(_) if column.name == SEQ => "rowid".to_owned(),
            _ => quoted(&column.name),
        }
    }

    /// Every row of `table`, in insertion order where that matters.
    pub(super) fn rows<'a>(&'a mut self, table: &'a Table) -> BoxStream<'a, Result<Row>> {
        let order = if table.ordered() {
            let seq = match self {
                Self::Sqlite(_) => "rowid".to_owned(),
                Self::Postgres(_) => quoted(SEQ),
            };
            format!(" ORDER BY {seq}")
        } else {
            String::new()
        };
        let select = format!(
            "SELECT {} FROM {}{order}",
            table.list(|column| self.column(column)),
            quoted(&table.name)
        );
        let select = AssertSqlSafe(select);
        match self {
            Self::Sqlite(conn) => sqlx::query(select)
                .fetch(&mut **conn)
                .map(|row| read(table, &row?, from_sqlite))
                .boxed(),
            Self::Postgres(conn) => sqlx::query(select)
                .fetch(&mut **conn)
                .map(|row| read(table, &row?, from_postgres))
                .boxed(),
        }
    }

    /// Whether `batch` is as much as this side is sent at a time.
    pub(super) fn is_full(&self, table: &Table, batch: &Batch) -> bool {
        batch.bytes >= BATCH_BYTES
            || matches!(self, Self::Sqlite(_))
                && (batch.rows.len() + 1) * table.columns.len() > BATCH_BIND_CHUNK
    }

    /// Adds the rows of `batch` to `table`.
    pub(super) async fn insert(&mut self, table: &Table, batch: &Batch) -> Result<()> {
        let mut columns = table.list(|column| self.column(column));
        if table.has_clean_columns() && matches!(self, Self::Postgres(_)) {
            for column in live_tv_clean::COLUMNS {
                columns = format!("{columns}, {}", quoted(column));
            }
        }
        let into = format!("{} ({columns})", quoted(&table.name));
        let inserted = match self {
            Self::Sqlite(conn) => insert_sqlite(conn, &into, table, batch).await,
            Self::Postgres(conn) => insert_postgres(conn, &into, batch).await,
        };
        inserted.map_err(|source| DbError::CopyFailed {
            place: place(table, batch, &source),
            source,
        })
    }

    /// Removes every row of `tables`, each of which comes after the ones it
    /// references. On PostgreSQL that gives the space back once it is
    /// committed, and a rollback brings the rows back.
    pub(super) async fn empty(&mut self, tables: &[Table]) -> Result<()> {
        let names: Vec<String> = tables.iter().map(|table| quoted(&table.name)).collect();
        if matches!(self, Self::Postgres(_)) {
            return self.execute(format!("TRUNCATE {}", names.join(", "))).await;
        }
        for name in names.iter().rev() {
            self.execute(format!("DELETE FROM {name}")).await?;
        }
        Ok(())
    }

    /// The highest number each identity column of `table` was ever given: that
    /// of its rows, or of the counter that remembers deleted ones.
    pub(super) async fn last_ids(&mut self, table: &Table) -> Result<Vec<(Column, i64)>> {
        let name = quoted(&table.name);
        let mut last = Vec::new();
        for column in table.columns.iter().filter(|column| column.identity) {
            let highest = format!("(SELECT MAX({}) FROM {name})", self.column(column));
            let query = match self {
                Self::Sqlite(_) => format!(
                    "SELECT MAX(COALESCE({highest}, 0),
                                COALESCE((SELECT seq FROM sqlite_sequence WHERE name = {}), 0))",
                    literal(&table.name)
                ),
                Self::Postgres(conn) => {
                    let counter: String =
                        sqlx::query_scalar("SELECT pg_get_serial_sequence($1, $2)")
                            .bind(&name)
                            .bind(&column.name)
                            .fetch_one(&mut **conn)
                            .await?;
                    format!(
                        "SELECT GREATEST(COALESCE({highest}, 0), 0,
                            (SELECT CASE WHEN is_called THEN last_value ELSE last_value - 1 END
                             FROM {counter}))::bigint"
                    )
                }
            };
            last.push((column.clone(), self.number(query).await?));
        }
        Ok(last)
    }

    /// Has `table` number its next row in each column after the number given. A
    /// rollback undoes it, which it would not with PostgreSQL's `setval`.
    pub(super) async fn continue_ids(
        &mut self,
        table: &Table,
        last: &[(Column, i64)],
    ) -> Result<()> {
        for (column, last) in last {
            let statement = match self {
                // Only an `AUTOINCREMENT` table keeps a counter; every other
                // one goes on from its highest row.
                Self::Sqlite(_) => {
                    let name = literal(&table.name);
                    format!(
                        "DELETE FROM sqlite_sequence WHERE name = {name};
                         INSERT INTO sqlite_sequence (name, seq)
                         SELECT name, {last} FROM sqlite_master
                         WHERE type = 'table' AND name = {name} AND {last} > 0
                           AND sql LIKE '%AUTOINCREMENT%'"
                    )
                }
                Self::Postgres(_) => {
                    let next = last.checked_add(1).ok_or_else(|| {
                        refused(format!(
                            "{}.{} has used its last number",
                            quoted(&table.name),
                            quoted(&column.name)
                        ))
                    })?;
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} RESTART WITH {next}",
                        quoted(&table.name),
                        quoted(&column.name)
                    )
                }
            };
            self.execute(statement).await?;
        }
        Ok(())
    }
}

/// Rows on their way to a target.
#[derive(Debug, Default)]
pub(super) struct Batch {
    pub(super) rows: Vec<Row>,
    bytes: usize,
}

impl Batch {
    pub(super) fn push(&mut self, row: Row) {
        self.bytes += row.iter().map(size).sum::<usize>();
        self.rows.push(row);
    }

    pub(super) fn clear(&mut self) {
        self.rows.clear();
        self.bytes = 0;
    }
}

/// `text` as an SQL string.
pub(super) fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The values of `row`, each read by `value`.
fn read<R>(
    table: &Table,
    row: &R,
    value: impl Fn(&R, usize, BindKind) -> Sqlx<BindValue<'static>>,
) -> Result<Row> {
    let columns = table.columns.iter().enumerate();
    Ok(columns
        .map(|(at, column)| value(row, at, column.kind))
        .collect::<Sqlx<_>>()?)
}

/// The value at `at`, as SQLite stores it, whatever the column is for. Text
/// that is not UTF-8 is read as the bytes it is.
fn from_sqlite(row: &SqliteRow, at: usize, kind: BindKind) -> Sqlx<BindValue<'static>> {
    let stored = row.try_get_raw(at)?;
    if stored.is_null() {
        return Ok(BindValue::Null(kind));
    }
    let class = stored.type_info().into_owned();
    Ok(match class.name() {
        "INTEGER" => BindValue::I64(row.try_get_unchecked(at)?),
        "REAL" => BindValue::F64(row.try_get_unchecked(at)?),
        "TEXT" => match row.try_get_unchecked::<String, _>(at) {
            Ok(text) => BindValue::Text(text.into()),
            Err(_) => BindValue::Bytes(row.try_get_unchecked::<Vec<u8>, _>(at)?.into()),
        },
        _ => BindValue::Bytes(row.try_get_unchecked::<Vec<u8>, _>(at)?.into()),
    })
}

/// The value at `at`, of a column that stores `kind`.
fn from_postgres(row: &PgRow, at: usize, kind: BindKind) -> Sqlx<BindValue<'static>> {
    let null = BindValue::Null(kind);
    Ok(match kind {
        BindKind::Bool => row
            .try_get::<Option<_>, _>(at)?
            .map_or(null, BindValue::Bool),
        BindKind::I32 => row
            .try_get::<Option<_>, _>(at)?
            .map_or(null, BindValue::I32),
        BindKind::I64 => row
            .try_get::<Option<_>, _>(at)?
            .map_or(null, BindValue::I64),
        BindKind::F64 => row
            .try_get::<Option<_>, _>(at)?
            .map_or(null, BindValue::F64),
        BindKind::Text => row
            .try_get::<Option<String>, _>(at)?
            .map_or(null, |text| BindValue::Text(text.into())),
        BindKind::Bytes => row
            .try_get::<Option<Vec<u8>>, _>(at)?
            .map_or(null, |bytes| BindValue::Bytes(bytes.into())),
    })
}

/// Adds `batch` with one statement.
async fn insert_sqlite(
    conn: &mut SqliteConnection,
    into: &str,
    table: &Table,
    batch: &Batch,
) -> Sqlx<()> {
    let values = values_rows(batch.rows.len(), table.columns.len());
    let mut insert = sqlx::query(AssertSqlSafe(format!("INSERT INTO {into} VALUES {values}")));
    for value in batch.rows.iter().flatten() {
        insert = match value {
            BindValue::Null(_) => insert.bind(None::<i64>),
            BindValue::Bool(value) => insert.bind(*value),
            BindValue::I32(value) => insert.bind(*value),
            BindValue::I64(value) => insert.bind(*value),
            BindValue::F64(value) => insert.bind(*value),
            BindValue::Text(value) => insert.bind(&**value),
            BindValue::Bytes(value) => insert.bind(&**value),
        };
    }
    insert.execute(conn).await?;
    Ok(())
}

/// Adds `batch` with one `COPY`, whose binary format takes every value as it is.
async fn insert_postgres(conn: &mut PgConnection, into: &str, batch: &Batch) -> Sqlx<()> {
    // The signature, no flags, no header extension.
    let mut data = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0".to_vec();
    for row in &batch.rows {
        let columns = i16::try_from(row.len())
            .map_err(|_| sqlx::Error::Encode("a row of more than 32,767 columns".into()))?;
        data.extend(columns.to_be_bytes());
        for value in row {
            match value {
                BindValue::Null(_) => data.extend((-1_i32).to_be_bytes()),
                BindValue::Bool(value) => field(&mut data, &[u8::from(*value)])?,
                BindValue::I32(value) => field(&mut data, &value.to_be_bytes())?,
                BindValue::I64(value) => field(&mut data, &value.to_be_bytes())?,
                BindValue::F64(value) => field(&mut data, &value.to_be_bytes())?,
                BindValue::Text(value) => field(&mut data, value.as_bytes())?,
                BindValue::Bytes(value) => field(&mut data, value)?,
            }
        }
    }
    data.extend((-1_i16).to_be_bytes());
    let mut copy = conn
        .copy_in_raw(&format!("COPY {into} FROM STDIN (FORMAT binary)"))
        .await?;
    copy.send(data).await?;
    copy.finish().await?;
    Ok(())
}

/// Appends one value of a binary `COPY`: its length, then its bytes.
fn field(data: &mut Vec<u8>, value: &[u8]) -> Sqlx<()> {
    let length = i32::try_from(value.len())
        .map_err(|_| sqlx::Error::Encode("a value longer than 2 GiB".into()))?;
    data.extend(length.to_be_bytes());
    data.extend(value);
    Ok(())
}

/// Where in `batch` the insert into `table` failed: the row and the columns, as
/// far as `error` says.
fn place(table: &Table, batch: &Batch, error: &sqlx::Error) -> String {
    let error = error
        .as_database_error()
        .and_then(|error| error.try_downcast_ref::<PgDatabaseError>());
    // `COPY "Table", line 3` or `COPY Table, line 3, column Name`.
    let context = error.and_then(PgDatabaseError::r#where).unwrap_or_default();
    let after = |word: &str| {
        let (_, rest) = context.split_once(word)?;
        Some(rest.split([',', ':', '\n']).next().unwrap_or(rest))
    };
    let row = after(", line ")
        .and_then(|line| line.parse::<usize>().ok())
        .and_then(|line| batch.rows.get(line.checked_sub(1)?));
    let columns = after(", column ").map(str::to_owned).or_else(|| {
        let index = error.and_then(PgDatabaseError::constraint)?;
        let (_, places) = table.indexes.iter().find(|(name, _)| name == index)?;
        Some(table.named(places))
    });
    let mut place = format!("table {}", table.name);
    if let Some(columns) = columns {
        place = format!("{place}, column {columns}");
    }
    match (row, batch.rows.as_slice()) {
        (Some(row), _) | (None, [row]) => format!("{place}, {}", table.row(row)),
        (None, [first, ..]) => format!(
            "{place}, one of {} rows from {}",
            batch.rows.len(),
            table.row(first)
        ),
        (None, []) => place,
    }
}
