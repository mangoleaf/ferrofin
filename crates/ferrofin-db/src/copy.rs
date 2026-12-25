//! `ferrofin-server database copy`: every row of an install's database, from
//! the SQLite file to a PostgreSQL database or back. A backup of a server on
//! PostgreSQL and its restore copy the same way ([`archive`]).
//!
//! The source is only read. The target gets everything or nothing: PostgreSQL
//! in one transaction, SQLite as a file of another name that gets the
//! database's name once it is whole. Before anything is kept, every table is
//! read back and compared with what was read from the source ([`value::Digest`]).
//!
//! What a table is comes from the PostgreSQL side's catalog ([`tables`]), so a
//! table or column that a migration adds is copied without a change here.
//! `_sqlx_migrations` alone is not copied: each database keeps the record of
//! its own migrations, and both have to be at this build's last one. The guide's
//! clean columns, which SQLite does not have, are computed (`live_tv_clean`).

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use sqlx::error::DatabaseError;
use sqlx::migrate::{Migrate as _, MigrateError};
use sqlx::postgres::PgConnection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqliteSynchronous};
use sqlx::{ConnectOptions as _, Connection as _};

use crate::export::drop_objects::quoted;
use crate::export::history::EF_TABLES;
use crate::export::refusal::{self, Records};
use crate::export::with_suffix;
use crate::postgres::{PostgresSettings, SERVER_NAME, schema};
use crate::{DbError, Result, database};

pub(crate) use check::check;
pub(crate) use side::Side;
use side::{Batch, Shape};
use tables::Table;
use value::Digest;

pub mod archive;
mod check;
mod side;
mod tables;
mod value;

#[cfg(test)]
mod tests;

/// What the copy's own connections are called in `pg_stat_activity`. A server's
/// are called [`SERVER_NAME`], and only those say that an install is running.
const APPLICATION: &str = "Ferrofin database copy";

/// How long the copy waits for a lock that another program holds on the
/// PostgreSQL database, or on the SQLite file, before it gives up. The one
/// harmless holder is autovacuum, which gives way after PostgreSQL's
/// `deadlock_timeout`, one second.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// How long a restore waits for the connections of a server to its database to
/// end before it gives up. Those of the server that restarted for the restore
/// end within moments; those of another server do not end at all.
const SERVERS_END: Duration = Duration::from_secs(5);

/// Takes the limits off that a provider or an administrator may have set for
/// short requests: a copy is one long transaction, which waits for the other
/// database in between.
const NO_LIMITS: &str = "SET statement_timeout = 0; SET transaction_timeout = 0;
     SET idle_in_transaction_session_timeout = 0";

/// How long an index entry can be: a third of an 8 KiB page, `BTMaxItemSize` in
/// PostgreSQL. A longer value fits only if it compresses to less.
const INDEX_ENTRY_LIMIT: usize = 2704;

/// Jellyfin's two bookkeeping tables, which only a database that came from
/// Jellyfin has, in the order of [`EF_TABLES`], with their PostgreSQL form.
const JELLYFIN_TABLES: [(&str, &str); 2] = [
    (
        "__EFMigrationsHistory",
        r#"CREATE TABLE IF NOT EXISTS "__EFMigrationsHistory" (
            "MigrationId" TEXT COLLATE "C" NOT NULL PRIMARY KEY,
            "ProductVersion" TEXT COLLATE "C" NOT NULL)"#,
    ),
    (
        "__EFMigrationsLock",
        r#"CREATE TABLE IF NOT EXISTS "__EFMigrationsLock" (
            "Id" BIGINT NOT NULL PRIMARY KEY,
            "Timestamp" TEXT COLLATE "C" NOT NULL)"#,
    ),
];

/// The table that records an adoption from Jellyfin. On SQLite only an adopted
/// database has it; on PostgreSQL every one does.
const ADOPTION: &str = "FerrofinAdoption";

/// What becomes of the rows a PostgreSQL database holds before it is filled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    /// The database has to be empty: without tables, or with none but the rows
    /// the migrations insert. Any other is refused.
    Refuse,
    /// The new rows take the place of all those in Ferrofin's tables. Other
    /// tables in the schema are left alone.
    Replace,
}

/// What a copy did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyReport {
    /// Each table copied, with its number of rows.
    pub tables: Vec<(String, u64)>,
    /// The source's tables and columns this release does not know, which held
    /// nothing and were left out.
    pub left_out: Vec<String>,
    /// How many -0.0 became 0.0, which SQLite stores in its place.
    pub negative_zeros: u64,
}

impl CopyReport {
    /// How many rows were copied.
    #[must_use]
    pub fn rows(&self) -> u64 {
        self.tables.iter().map(|(_, rows)| rows).sum()
    }
}

/// Copies the database file `source`, as a start of `build` left it, into the
/// PostgreSQL database `target` names, which has to be empty: without tables,
/// or with the tables of this release or an earlier one and none but the rows
/// they start with.
///
/// Never call it from a process that has `source` open
/// ([`refusal::not_in_use`]).
///
/// # Errors
/// [`DbError::CopyRefused`] with the reason, [`DbError::CopyFailed`] with the
/// row, [`DbError::CopyDiffers`] with the tables, [`DbError::Postgres`] when
/// `target` cannot be connected to, or a database error. The target is then as
/// it was. Only after a [`DbError::CopyUnconfirmed`] nothing says whether it
/// holds the copy.
pub async fn sqlite_to_postgres(
    source: &Path,
    target: &PostgresSettings,
    build: &str,
) -> Result<CopyReport> {
    // Before anything opens the file, which would drop this process's locks.
    refusal::not_in_use(source).map_err(refused_too)?;
    refusal::wal(&with_suffix(source, "-wal")).map_err(refused_too)?;
    fill(source, target, Existing::Refuse, |records| {
        refusal::judge(records, build).map(drop)
    })
    .await
}

/// Copies the database file `source` into the PostgreSQL database `target`
/// names, in one transaction, once `judge` has accepted what the file records.
///
/// # Errors
/// As [`sqlite_to_postgres`].
async fn fill(
    source: &Path,
    target: &PostgresSettings,
    existing: Existing,
    judge: impl FnOnce(&Records) -> std::result::Result<(), String>,
) -> Result<CopyReport> {
    let mut watch = open(source).await?;
    let before = data_version(&mut watch).await?;
    let mut file = open(source).await?;
    let mut reading = file.begin_with("BEGIN").await?;
    refusal::consistent(&mut reading)
        .await
        .map_err(refused_too)?;
    let records = Records::read(&mut Side::Sqlite(&mut reading)).await?;
    judge(&records).map_err(|reason| refused_too(DbError::ExportRefused { reason }))?;
    let from = Side::Sqlite(&mut reading).shape().await?;

    let servers_end = match existing {
        Existing::Refuse => Duration::ZERO,
        Existing::Replace => SERVERS_END,
    };
    let mut conn = crate::postgres::connect_one(target, APPLICATION).await?;
    let filled = async {
        claim(&mut conn, servers_end).await?;
        let mut writing = conn.begin_with("BEGIN").await?;
        prepare(&mut writing, &from, existing)
            .await
            .map_err(waited)?;
        for (name, create) in JELLYFIN_TABLES {
            if from.contains_key(name) {
                Side::Postgres(&mut writing)
                    .execute(create.to_owned())
                    .await?;
            }
        }
        let mut to = Side::Postgres(&mut writing).shape().await?;
        if existing == Existing::Replace {
            to.retain(|table, _| is_own(table, &from));
        }
        let tables = tables::read(&mut writing, &shared(&from, &to)).await?;
        let (mut source_side, mut target_side) =
            (Side::Sqlite(&mut reading), Side::Postgres(&mut writing));
        let left_out = compare_shapes(&mut source_side, &from, &to).await?;
        let survey = transfer(&mut source_side, &mut target_side, &tables).await?;
        prove(&mut target_side, &tables, &survey.digests).await?;
        if data_version(&mut watch).await? != before {
            return Err(refused(
                "another program wrote to the source while it was copied; stop it, then try again"
                    .to_owned(),
            ));
        }
        writing.commit().await.map_err(|source| match source {
            // The server's own answer: it did not commit.
            sqlx::Error::Database(_) => DbError::CopyFailed {
                place: "the final commit".to_owned(),
                source,
            },
            source => DbError::CopyUnconfirmed { source },
        })?;
        // The copy is done, whatever becomes of the rest.
        if let Err(error) = analyze(&mut conn, &to).await {
            tracing::warn!(
                %error,
                "PostgreSQL has no statistics on the copied rows yet, so the first requests may be \
                 slow, until its autovacuum has collected them"
            );
        }
        Ok(survey.report(&tables, left_out))
    }
    .await;
    release(conn).await;
    filled
}

/// Copies the PostgreSQL database `source`, as a start of `build` left it, into
/// a new database file at `target`, where nothing may be yet.
///
/// # Errors
/// As [`sqlite_to_postgres`]. `target` then does not exist, unless what failed
/// is flushing its directory to the disk, after the finished copy got its name.
pub async fn postgres_to_sqlite(
    source: &PostgresSettings,
    target: &Path,
    build: &str,
) -> Result<CopyReport> {
    refuse_file(target)?;
    let mut conn = crate::postgres::connect_one(source, APPLICATION).await?;
    let copied = async {
        claim(&mut conn, Duration::ZERO).await?;
        // The locks come before the first query, which is when the transaction
        // starts to see one state of the database.
        let names = Side::Postgres(&mut conn).shape().await?;
        let mut reading = conn
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        lock(&mut reading, &names, "SHARE").await.map_err(waited)?;
        refuse_servers(&mut reading, Duration::ZERO).await?;
        let records = Records::read(&mut Side::Postgres(&mut reading)).await?;
        refusal::judge(&records, build).map_err(refused)?;
        let from = Side::Postgres(&mut reading).shape().await?;

        let partial = with_suffix(target, ".partial");
        if partial.exists() {
            tracing::warn!(
                path = %partial.display(),
                "replacing the file that a copy which did not finish left"
            );
        }
        let partial = database::start_snapshot(target).map_err(failed_file)?;
        let written = async {
            let mut file = create(&partial, &from, records.adoption.is_some()).await?;
            let to = Side::Sqlite(&mut file).shape().await?;
            let tables = tables::read(&mut reading, &shared(&from, &to)).await?;
            let mut source_side = Side::Postgres(&mut reading);
            let left_out = compare_shapes(&mut source_side, &from, &to).await?;
            let mut writing = file.begin_with("BEGIN").await?;
            let survey =
                transfer(&mut source_side, &mut Side::Sqlite(&mut writing), &tables).await?;
            writing.commit().await?;
            file.close().await?;

            // From the file, not from the connection that wrote it.
            let mut file = open(&partial).await?;
            refusal::database(&mut file, build)
                .await
                .map_err(refused_too)?;
            prove(&mut Side::Sqlite(&mut file), &tables, &survey.digests).await?;
            file.close().await?;
            refuse_file(target)?;
            database::publish_snapshot(&partial, target)?;
            Ok::<_, DbError>(survey.report(&tables, left_out))
        }
        .await;
        database::abandon_on_error(&partial, written).map_err(failed_file)
    }
    .await;
    release(conn).await;
    copied
}

/// A refusal naming its cause.
fn refused(reason: String) -> DbError {
    DbError::CopyRefused { reason }
}

/// The export's refusal of the same source, as the copy's.
fn refused_too(error: DbError) -> DbError {
    match error {
        // Only the copy says this: the start adopts Jellyfin's database, which
        // no one needs who wants to export to Jellyfin.
        DbError::ExportRefused { reason } if reason == refusal::NOT_FERROFINS => refused(format!(
            "{reason}. If it is Jellyfin's, {}",
            refusal::START_FIRST
        )),
        DbError::ExportRefused { reason } => refused(reason),
        DbError::Export { path, source } => refused(format!("cannot read {path}: {source}")),
        error => error,
    }
}

/// `error`, which is the copy's own when a file could not be written.
fn failed_file(error: DbError) -> DbError {
    match error {
        DbError::Backup { path, source } => DbError::CopyFailed {
            place: path,
            source: sqlx::Error::Io(source),
        },
        error => error,
    }
}

/// `error`, which is a refusal when it is a lock that did not come in
/// [`LOCK_WAIT`].
fn waited(error: DbError) -> DbError {
    /// `lock_not_available`.
    const NO_LOCK: &str = "55P03";
    let (DbError::Sqlx(cause)
    | DbError::Migrate(MigrateError::Execute(cause) | MigrateError::ExecuteMigration(cause, _))) =
        &error
    else {
        return error;
    };
    let code = cause.as_database_error().and_then(DatabaseError::code);
    if code.as_deref() != Some(NO_LOCK) {
        return error;
    }
    refused(format!(
        "another program is using the PostgreSQL database, and did not let go of it within {} \
         seconds; stop it, then try again",
        LOCK_WAIT.as_secs()
    ))
}

/// Opens `path` to read it only. In a directory the user may write to, SQLite
/// can leave an empty `-wal` and a `-shm` beside a database in WAL mode; the
/// server's next start uses them.
async fn open(path: &Path) -> Result<SqliteConnection> {
    crate::init_sqlite();
    Ok(SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .busy_timeout(LOCK_WAIT)
        .connect()
        .await?)
}

/// SQLite's count of the commits that others made, as `conn` sees it. It moves
/// only on a connection that is in no transaction.
async fn data_version(conn: &mut SqliteConnection) -> Result<i64> {
    Ok(sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(conn)
        .await?)
}

/// Refuses to write a database where one is, or a leftover of one, which SQLite
/// would apply to the new file.
fn refuse_file(target: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = with_suffix(target, suffix);
        let there = path
            .try_exists()
            .map_err(|error| refused(format!("cannot look for {}: {error}", path.display())))?;
        if there || path.is_symlink() {
            return Err(refused(format!(
                "there is already a database at {} (the file {}); the copy never replaces one. \
                 Move it away, with its `-wal` and `-shm` files if it has any, then try again",
                target.display(),
                path.display()
            )));
        }
    }
    Ok(())
}

/// Creates the database file `path` with this build's tables, and those that
/// only some databases have when `source` has them.
async fn create(path: &Path, source: &Shape, adopted: bool) -> Result<SqliteConnection> {
    crate::init_sqlite();
    // It holds password hashes and tokens, and SQLite would create it for everybody
    // to read. It opens an empty file as a new database and keeps its mode.
    ferrofin_util::file_helper::create_private(path).map_err(|error| DbError::Backup {
        path: path.display().to_string(),
        source: error,
    })?;
    // Nothing reads the file before it is whole and on the disk
    // (`publish_snapshot`), so SQLite need not protect it against a crash. The
    // foreign keys are checked at the end, over all rows.
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Off)
        .synchronous(SqliteSynchronous::Off)
        .foreign_keys(false)
        .connect()
        .await?;
    database::MIGRATOR.run(&mut conn).await?;
    let mut side = Side::Sqlite(&mut conn);
    for ((name, _), create) in JELLYFIN_TABLES.iter().zip(EF_TABLES) {
        if source.contains_key(*name) {
            side.execute(create.to_owned()).await?;
        }
    }
    if adopted {
        side.execute(database::ADOPTION_TABLE_DDL.to_owned())
            .await?;
    }
    Ok(conn)
}

/// Claims the PostgreSQL database of a copy for `conn`, until [`release`]: no other
/// copy may use it, no server may start on it, and none may be running, once those
/// that are have had `servers_end` to stop.
async fn claim(conn: &mut PgConnection, servers_end: Duration) -> Result<()> {
    let mut side = Side::Postgres(&mut *conn);
    side.execute(format!(
        "SET lock_timeout = {}; {NO_LIMITS}",
        LOCK_WAIT.as_millis()
    ))
    .await?;
    // Always this lock first, then the migrations' one. A server takes only the
    // second, so no two of them can wait for each other.
    let claimed = side
        .number(format!(
            "SELECT pg_try_advisory_lock(hashtext({}))::int::bigint",
            side::literal(APPLICATION)
        ))
        .await?;
    if claimed == 0 {
        return Err(refused(
            "another copy is using the PostgreSQL database; wait for it to end".to_owned(),
        ));
    }
    // A server that starts now waits here, before it reads or creates a table.
    conn.lock()
        .await
        .map_err(|error| waited(DbError::Migrate(error)))?;
    refuse_servers(conn, servers_end).await
}

/// Ends the connection of a copy, whatever the copy returns. PostgreSQL ends the
/// session some time later, and would refuse the next copy until then, so the claim
/// goes first. What fails here has no part in the copy: the connection is lost, and
/// the claim goes with its session. [`LOCK_WAIT`] is only a limit for a server that
/// does not answer.
async fn release(mut conn: PgConnection) {
    let mut side = Side::Postgres(&mut conn);
    let freed = side.execute("SELECT pg_advisory_unlock_all()".to_owned());
    let freed = tokio::time::timeout(LOCK_WAIT, freed)
        .await
        .unwrap_or_else(|late| Err(sqlx::Error::Io(late.into()).into()));
    if let Err(error) = freed {
        tracing::debug!(
            %error,
            "the next copy may be refused until PostgreSQL has ended this one's session"
        );
    }
    let _ = conn.close().await;
}

/// Refuses a PostgreSQL database that a server is still connected to after
/// `wait`.
async fn refuse_servers(conn: &mut PgConnection, wait: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let servers = Side::Postgres(conn)
            .number(format!(
                "SELECT COUNT(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND application_name = {}",
                side::literal(SERVER_NAME)
            ))
            .await?;
        if servers == 0 {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(refused(
                "a Ferrofin server is running on the PostgreSQL database; stop it, then try again"
                    .to_owned(),
            ));
        }
        // Often enough that a server that ends is not waited for much longer.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Takes `mode` on every table of `shape`, which holds until the transaction
/// ends.
async fn lock(conn: &mut PgConnection, shape: &Shape, mode: &str) -> Result<()> {
    if shape.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = shape.keys().map(|name| quoted(name)).collect();
    Side::Postgres(conn)
        .execute(format!("LOCK TABLE {} IN {mode} MODE", names.join(", ")))
        .await
}

/// Collects the statistics by which PostgreSQL plans its queries, on the tables of
/// `shape`. A new table has none until autovacuum comes by, a minute or more after
/// the copy, and without them a list of a large library can take longer than a
/// minute. (That Ferrofin never runs `ANALYZE` is a rule for SQLite, whose
/// statistics lead its planner to the wrong indexes.)
async fn analyze(conn: &mut PgConnection, shape: &Shape) -> Result<()> {
    let names: Vec<String> = shape.keys().map(|table| quoted(table)).collect();
    Side::Postgres(conn)
        .execute(format!("ANALYZE {}", names.join(", ")))
        .await
}

/// Whether the PostgreSQL table `table` is Ferrofin's: one that `from`, a SQLite
/// database at this build's last migration, has, or one that only some have.
fn is_own(table: &str, from: &Shape) -> bool {
    from.contains_key(table)
        || table == ADOPTION
        || JELLYFIN_TABLES.iter().any(|(name, _)| *name == table)
}

/// Brings the PostgreSQL database behind `conn` to this build's schema, in the
/// transaction that also holds the rows, and takes its tables. `existing` says
/// whether it may hold rows; those of the tables that `from`, the source, may
/// lack go here.
async fn prepare(conn: &mut PgConnection, from: &Shape, existing: Existing) -> Result<()> {
    // The server commits without waiting for the disk. The copy must not: its
    // only commit is what the user is told about.
    Side::Postgres(conn)
        .execute("SET LOCAL synchronous_commit = on".to_owned())
        .await?;
    schema::refuse_foreign_tables(conn).await?;
    schema::MIGRATOR.run(&mut *conn).await?;
    let mut shape = Side::Postgres(&mut *conn).shape().await?;
    if existing == Existing::Replace {
        shape.retain(|table, _| is_own(table, from));
    }
    lock(conn, &shape, "ACCESS EXCLUSIVE").await?;
    // One can have started before the lock.
    refuse_servers(conn, Duration::ZERO).await?;
    if existing == Existing::Replace {
        let [(history, _), (locked, _)] = JELLYFIN_TABLES;
        return Side::Postgres(conn)
            .execute(format!(
                "TRUNCATE {}; DROP TABLE IF EXISTS {}, {}",
                quoted(ADOPTION),
                quoted(history),
                quoted(locked)
            ))
            .await;
    }
    let mut side = Side::Postgres(conn);
    for table in shape.keys() {
        let seeds: Vec<String> = schema::SEEDED_ROWS
            .iter()
            .filter(|seed| seed.table == table)
            .map(|seed| format!("{} <> {}", quoted(seed.key_column), side::literal(seed.key)))
            .collect();
        let own = if seeds.is_empty() {
            "true".to_owned()
        } else {
            seeds.join(" AND ")
        };
        let rows = side
            .number(format!(
                "SELECT COUNT(*) FROM {} WHERE {own}",
                quoted(table)
            ))
            .await?;
        if rows > 0 {
            return Err(refused(format!(
                "the target database is not empty: {} has {}; name a new, empty database",
                quoted(table),
                counted(rows)
            )));
        }
    }
    Ok(())
}

/// The tables both sides have.
fn shared(from: &Shape, to: &Shape) -> BTreeSet<String> {
    from.keys()
        .filter(|name| to.contains_key(*name))
        .cloned()
        .collect()
}

/// Refuses to leave rows behind: a table or column of the source (`from`) that
/// the target (`to`) does not have, unless it is empty, and one the target has
/// that the source should have too. Returns the empty ones.
async fn compare_shapes(source: &mut Side<'_>, from: &Shape, to: &Shape) -> Result<Vec<String>> {
    let mut left_out = Vec::new();
    let mut lost = Vec::new();
    for (table, columns) in from {
        let name = quoted(table);
        let unknown: Vec<(String, String)> = match to.get(table) {
            // Its emptiness is what says that the database was not adopted.
            None if table == ADOPTION => Vec::new(),
            None => vec![(format!("the table {name}"), "true".to_owned())],
            Some(known) => columns
                .iter()
                .filter(|column| !known.contains(column))
                .map(|column| {
                    let column = quoted(column);
                    (
                        format!("the column {name}.{column}"),
                        format!("{column} IS NOT NULL"),
                    )
                })
                .collect(),
        };
        for (what, holds) in unknown {
            let rows = source
                .number(format!("SELECT COUNT(*) FROM {name} WHERE {holds}"))
                .await?;
            if rows == 0 {
                left_out.push(what);
            } else {
                lost.push(format!("{what} ({})", counted(rows)));
            }
        }
    }
    if !lost.is_empty() {
        return Err(refused(format!(
            "the source holds data that is not Ferrofin's and that the copy would lose: {}. A \
             Jellyfin plugin can have made it; Ferrofin does not read it. Back the database up, \
             remove what is listed with `DROP TABLE` or `ALTER TABLE … DROP COLUMN`, then try \
             again",
            lost.join(", ")
        )));
    }
    let mut missing = Vec::new();
    for (table, columns) in to {
        match from.get(table) {
            None if table == ADOPTION || JELLYFIN_TABLES.iter().any(|(name, _)| name == table) => {}
            None => missing.push(quoted(table)),
            Some(there) => missing.extend(
                columns
                    .iter()
                    .filter(|column| !there.contains(column))
                    .map(|column| format!("{}.{}", quoted(table), quoted(column))),
            ),
        }
    }
    if !missing.is_empty() {
        return Err(refused(format!(
            "the source lacks tables or columns of this release: {}",
            missing.join(", ")
        )));
    }
    Ok(left_out)
}

/// What the first reading of the source found.
#[derive(Debug, Default)]
struct Survey {
    /// What each table holds, in the order of the tables.
    digests: Vec<Digest>,
    /// How many -0.0 it holds.
    negative_zeros: u64,
}

impl Survey {
    fn report(&self, tables: &[Table], left_out: Vec<String>) -> CopyReport {
        CopyReport {
            tables: tables
                .iter()
                .zip(&self.digests)
                .map(|(table, digest)| (table.name.clone(), digest.rows))
                .collect(),
            left_out,
            negative_zeros: self.negative_zeros,
        }
    }
}

/// Reads every row of `source` once and refuses it for the values that the
/// other database cannot hold, naming the first row of each kind. Warns about
/// those of a SQLite database that may be too long for a PostgreSQL index.
async fn survey(source: &mut Side<'_>, tables: &[Table]) -> Result<Survey> {
    let mut survey = Survey::default();
    let mut misfits: Vec<Finding> = Vec::new();
    let to_postgres = matches!(source, Side::Sqlite(_));
    for table in tables {
        let mut digest = Digest::default();
        let mut table_misfits: Vec<Finding> = Vec::new();
        let mut long: Vec<Finding> = Vec::new();
        let mut rows = source.rows(table);
        while let Some(row) = rows.try_next().await? {
            for (name, places) in table.indexes.iter().filter(|_| to_postgres) {
                /// `IndexTupleData`, at the head of each entry.
                const HEADER: usize = 8;
                let entry = places
                    .iter()
                    .map(|&at| value::size(&row[at]))
                    .sum::<usize>();
                if entry + HEADER > INDEX_ENTRY_LIMIT {
                    count(&mut long, &table.named(places), name, || table.row(&row));
                }
            }
            let mut fitted = Vec::with_capacity(row.len());
            for (at, column) in table.columns.iter().enumerate() {
                survey.negative_zeros += u64::from(value::negative_zero(&row[at]));
                match value::fit(row[at].clone(), column) {
                    Ok(value) => fitted.push(value),
                    Err(reason) => {
                        count(&mut table_misfits, &column.name, reason, || table.row(&row));
                    }
                }
            }
            digest.add(&fitted);
        }
        drop(rows);
        for found in long {
            tracing::warn!(
                table = %table.name,
                column = %found.columns,
                index = %found.what,
                limit_bytes = INDEX_ENTRY_LIMIT,
                rows = found.rows,
                first = %found.first,
                "a value may be too long for a PostgreSQL index, which takes it only if it \
                 compresses to less than the limit; the copy tries, and names the row if it fails"
            );
        }
        misfits.extend(table_misfits.into_iter().map(|found| Finding {
            columns: format!("table {}, column {}", table.name, found.columns),
            ..found
        }));
        survey.digests.push(digest);
    }
    if misfits.is_empty() {
        return Ok(survey);
    }
    let found: Vec<String> = misfits
        .iter()
        .map(|found| {
            format!(
                "{}: {}, {}, the first is {}",
                found.columns,
                found.what,
                counted(found.rows),
                found.first
            )
        })
        .collect();
    Err(refused(format!(
        "the source holds values that the target cannot store. {}. Correct them in the source, then \
         try again",
        found.join("; ")
    )))
}

/// Rows of one table with the same thing to say about them.
#[derive(Debug)]
struct Finding {
    /// The column, or an index's columns.
    columns: String,
    /// What there is to say, or the index.
    what: String,
    /// How many rows.
    rows: u64,
    /// The first of them.
    first: String,
}

/// `rows` in words.
fn counted(rows: impl Into<i128>) -> String {
    match rows.into() {
        1 => "1 row".to_owned(),
        rows => format!("{rows} rows"),
    }
}

/// Counts one more row in the finding of `columns` and `what`.
fn count(found: &mut Vec<Finding>, columns: &str, what: &str, row: impl FnOnce() -> String) {
    if let Some(known) = found
        .iter_mut()
        .find(|known| known.columns == columns && known.what == what)
    {
        known.rows += 1;
        return;
    }
    found.push(Finding {
        columns: columns.to_owned(),
        what: what.to_owned(),
        rows: 1,
        first: row(),
    });
}

/// Replaces the rows of `tables` in `target` by those of `source`, inside the
/// transaction each side is in, and returns what `source` holds.
async fn transfer(
    source: &mut Side<'_>,
    target: &mut Side<'_>,
    tables: &[Table],
) -> Result<Survey> {
    let survey = survey(source, tables).await?;
    target.empty(tables).await?;
    for table in tables {
        load(source, target, table).await?;
        let last = source.last_ids(table).await?;
        target.continue_ids(table, &last).await?;
    }
    Ok(survey)
}

/// Copies the rows of `table`, a batch at a time.
async fn load(source: &mut Side<'_>, target: &mut Side<'_>, table: &Table) -> Result<()> {
    let late: Vec<String> = table
        .self_references
        .iter()
        .map(|name| quoted(name))
        .collect();
    let deferred = matches!(target, Side::Postgres(_)) && !late.is_empty();
    if deferred {
        target
            .execute(format!("SET CONSTRAINTS {} DEFERRED", late.join(", ")))
            .await?;
    }
    let computes_clean = matches!(target, Side::Postgres(_)) && table.has_clean_columns();
    let mut batch = Batch::default();
    let mut rows = source.rows(table);
    while let Some(row) = rows.try_next().await? {
        let mut fitted = row
            .into_iter()
            .zip(&table.columns)
            .map(|(value, column)| value::fit(value, column))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|reason| refused(format!("table {}: {reason}", table.name)))?;
        if computes_clean {
            fitted.extend(table.clean(&fitted));
        }
        batch.push(fitted);
        if target.is_full(table, &batch) {
            target.insert(table, &batch).await?;
            batch.clear();
        }
    }
    if !batch.rows.is_empty() {
        target.insert(table, &batch).await?;
    }
    if deferred {
        target
            .execute(format!("SET CONSTRAINTS {} IMMEDIATE", late.join(", ")))
            .await?;
    }
    Ok(())
}

/// Reads `tables` back from `side` and refuses the copy when one does not hold
/// what `expected`, the source's digests, say.
async fn prove(side: &mut Side<'_>, tables: &[Table], expected: &[Digest]) -> Result<()> {
    let mut differ = Vec::new();
    for (table, expected) in tables.iter().zip(expected) {
        let mut found = Digest::default();
        let mut rows = side.rows(table);
        while let Some(row) = rows.try_next().await? {
            found.add(&row);
        }
        if found != *expected {
            differ.push(format!(
                "{}: {} in the source, {} in the copy{}",
                table.name,
                counted(expected.rows),
                found.rows,
                if found.rows == expected.rows {
                    ", with other content"
                } else {
                    ""
                }
            ));
        }
    }
    if differ.is_empty() {
        return Ok(());
    }
    Err(DbError::CopyDiffers { tables: differ })
}
