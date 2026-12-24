//! The databases `test_support` opens: on the PostgreSQL server that
//! `FERROFIN_TEST_DATABASE_URL` names when it is set, and on SQLite when not.

use std::panic::AssertUnwindSafe;
use std::path::Path;

use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::{file_db, test_db};
use ferrofin_db::{Database, sql};
use futures_util::FutureExt as _;

/// Tells the second process of [`every_process_finds_the_database_of_a_path`]
/// what to open.
const PATH: &str = "FERROFIN_TEST_SECOND_PROCESS_PATH";

async fn run(db: &Database, statement: &'static str) {
    sql::query(statement)
        .execute(db.writer())
        .await
        .expect(statement);
}

/// A database at `path` with a table of this file's own.
async fn with_table(path: &Path) -> Database {
    let db = file_db(path).await;
    run(&db, r#"CREATE TABLE "Probe" ("Id" TEXT)"#).await;
    db
}

async fn rows(db: &Database) -> i64 {
    sql::query_scalar(r#"SELECT COUNT(*) FROM "Probe""#)
        .fetch_one(db.pool())
        .await
        .expect("count")
}

/// A helper that opened SQLite all the same would make every test that uses it
/// pass without having tested PostgreSQL.
#[tokio::test]
async fn both_helpers_open_the_server_the_variable_names() {
    let on_sqlite = TestServer::configured().is_none();
    let dir = tempfile::tempdir().expect("tempdir");
    let file = file_db(&dir.path().join("file.db")).await;
    for db in [&test_db().await, &file] {
        assert_eq!(db.sqlite_pool().is_ok(), on_sqlite);
    }
}

#[tokio::test]
async fn a_path_is_one_database_for_as_long_as_its_file_is_there() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("a.db");
    let first = with_table(&path).await;
    run(&first, r#"INSERT INTO "Probe" VALUES ('a')"#).await;
    let second = file_db(&path).await;
    assert_eq!(rows(&second).await, 1, "open twice");
    assert_eq!(rows(&with_table(&dir.path().join("b.db")).await).await, 0);

    first.close().await;
    second.close().await;
    assert_eq!(rows(&file_db(&path).await).await, 1, "opened again");
}

/// A later run may be given the path of an earlier one, whose database can still
/// be there.
#[tokio::test]
async fn a_path_without_its_file_gets_a_new_database() {
    if TestServer::from_env().is_none() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("a.db");
    with_table(&path).await.close().await;
    std::fs::remove_file(dir.path().join("a.db.postgres")).expect("remove");
    with_table(&path).await;
}

/// A file that is there holds what the test put in it, which no PostgreSQL
/// database does.
#[tokio::test]
async fn an_sqlite_file_has_no_postgresql_database() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let file = tempfile::NamedTempFile::new().expect("file");
    let at = AssertUnwindSafe(server.at(file.path())).catch_unwind();
    let Err(panic) = at.await else {
        panic!("took the place of an SQLite file");
    };
    let message = panic.downcast_ref::<String>().expect("a message");
    assert!(message.contains("this test opened SQLite"), "{message}");
}

/// Unclaimed, it would be dropped by whichever test runs beside this one while
/// the server under test is down.
#[tokio::test]
async fn the_database_of_a_path_stays_claimed_with_nobody_connected() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("a.db");
    file_db(&path).await.close().await;
    let name = server.at(&path).await.name;
    let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtext($1))")
        .bind(&name)
        .fetch_one(&mut server.admin().await)
        .await
        .expect("try the claim");
    assert!(!free, "nobody claims {name}");
}

/// For a test that starts the server's binary and looks into its database.
#[tokio::test]
async fn every_process_finds_the_database_of_a_path() {
    if let Some(path) = std::env::var_os(PATH) {
        run(
            &file_db(Path::new(&path)).await,
            r#"INSERT INTO "Probe" VALUES ('second')"#,
        )
        .await;
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("a.db");
    let db = with_table(&path).await;
    let second = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args(["--exact", "every_process_finds_the_database_of_a_path"])
        .env(PATH, &path)
        .status()
        .expect("run");
    assert!(second.success(), "{second}");
    assert_eq!(rows(&db).await, 1);
}
