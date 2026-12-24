//! The databases other crates' tests open.
//!
//! Gated behind the `test-util` feature, which only `[dev-dependencies]` turn
//! on: no production build contains it.

use std::path::Path;

use sqlx::ConnectOptions as _;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

use crate::Database;
use crate::sql::Pool;

pub mod postgres;
pub mod rows;
pub mod writes;

/// Opens a fresh database with the head schema applied: in memory, or on the
/// PostgreSQL server [`postgres::TEST_DATABASE_URL`] names when it is set.
///
/// # Panics
/// When the database cannot be opened or migrated.
pub async fn test_db() -> Database {
    if let Some(server) = postgres::TestServer::configured() {
        return server.migrated().await.open().await;
    }
    sqlite_test_db().await
}

/// [`test_db`] on SQLite, whatever the environment says. Only for a test that
/// compares the two databases; any other takes [`test_db`], so that it runs on
/// both.
///
/// # Panics
/// When the database cannot be opened or migrated.
pub async fn sqlite_test_db() -> Database {
    let db = Database::connect_in_memory()
        .await
        .expect("in-memory connect");
    db.run_migrations().await.expect("migrations apply");
    db
}

/// Opens the database whose SQLite file is `path`, with the head schema
/// applied: for a test that needs a file on disk, opens the database twice, or
/// opens it again. The first call creates it. On PostgreSQL it is the database
/// that takes the file's place ([`postgres::TestServer::at`]).
///
/// # Panics
/// When the database cannot be opened or migrated, and on PostgreSQL when `path`
/// is an SQLite file.
pub async fn file_db(path: &Path) -> Database {
    if let Some(server) = postgres::TestServer::configured() {
        return Database::on_postgres(postgres::connect(&server.at(path).await).await);
    }
    let db = Database::connect(&format!("sqlite://{}", path.display()))
        .await
        .expect("open the database file");
    db.run_migrations().await.expect("migrations apply");
    db
}

/// Whether `db` is SQLite, for the part of a test that reads SQLite's query
/// plan or matches its statement text. Only that part goes in the `if`, never
/// behind an early return: a check of rows runs on both databases.
#[must_use]
pub fn is_sqlite(db: &Database) -> bool {
    db.sqlite_pool().is_ok()
}

/// Creates the SQLite file `path` and runs `sql`, any number of statements, in
/// it: a database this server did not make.
///
/// # Panics
/// When the file cannot be created or a statement fails.
pub async fn create_sqlite_file(path: &Path, sql: &'static str) {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .connect()
        .await
        .expect("create");
    sqlx::raw_sql(sql).execute(&mut conn).await.expect("sql");
    sqlx::Connection::close(conn).await.expect("close");
}

/// Opens the SQLite file `path` read-only and as it is, a snapshot for
/// instance: [`Database::connect`] would migrate it.
///
/// # Panics
/// When the file cannot be opened.
pub async fn open_sqlite_file(path: &Path) -> Pool {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    Pool::Sqlite(SqlitePool::connect_with(options).await.expect("open"))
}
