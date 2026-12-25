//! `ferrofin-server database copy` as a person runs it: the binary, on the data
//! directory of a server that ran and stopped, and a PostgreSQL server
//! (`FERROFIN_TEST_DATABASE_URL`, see `ferrofin_db::test_support::postgres`).
//! What the copy does to the rows is tested in ferrofin-db
//! (`copy/tests/postgres.rs`).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use ferrofin_db::postgres::PostgresSettings;
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions as _, Connection as _, PgConnection};

#[path = "support/boot.rs"]
mod boot;
#[path = "postgres_database_copy/export.rs"]
mod export;

use boot::free_port;

/// The binary without the settings of the environment the tests run in.
fn ferrofin(data_dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ferrofin-server"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("FERROFIN_") {
            command.env_remove(key);
        }
    }
    command.arg("--data-dir").arg(data_dir).stdin(Stdio::null());
    command
}

/// `database copy --to postgres` of `data_dir` into the database `target` names.
fn to_postgres(data_dir: &Path, target: &PostgresSettings) -> Command {
    let mut command = ferrofin(data_dir);
    command
        .args(["database", "copy", "--to", "postgres"])
        .args(["--to-host", &target.host])
        .args(["--to-port", &target.port.expect("set").to_string()])
        .args(["--to-user", &target.user])
        .args(["--to-name", &target.name])
        .env(
            "FERROFIN_DATABASE_TO_PASSWORD",
            target.password.as_ref().expect("a password").expose(),
        );
    command
}

/// The binary on `data_dir` and the PostgreSQL database `database` names.
fn on_postgres(data_dir: &Path, database: &PostgresSettings) -> Command {
    let mut command = ferrofin(data_dir);
    command
        .args(["--database-backend", "postgres"])
        .args(["--database-host", &database.host])
        .args(["--database-port", &database.port.expect("set").to_string()])
        .args(["--database-user", &database.user])
        .args(["--database-name", &database.name])
        .env(
            "FERROFIN_DATABASE_PASSWORD",
            database.password.as_ref().expect("a password").expose(),
        );
    command
}

/// `database copy --to sqlite` into `data_dir`, from the database `source`
/// names.
fn to_sqlite(data_dir: &Path, source: &PostgresSettings) -> Command {
    let mut command = on_postgres(data_dir, source);
    command.args(["database", "copy", "--to", "sqlite"]);
    command
}

/// What `command` wrote and whether it succeeded.
fn run(command: &mut Command) -> (bool, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().expect("run ferrofin-server");
    let text = [stdout, stderr].concat();
    (
        status.success(),
        String::from_utf8(text).expect("UTF-8 output"),
    )
}

/// Runs `command`, which has to succeed.
fn succeed(command: &mut Command) -> String {
    let (success, text) = run(command);
    assert!(success, "{text}");
    text
}

/// Runs `command`, which has to fail.
fn fail(command: &mut Command) -> String {
    let (success, text) = run(command);
    assert!(!success, "{text}");
    text
}

/// A child process, killed when a test fails before it ended it.
struct Child(std::process::Child);

/// The variable that names the port a server listens on.
const PORT: &str = "FERROFIN_PORT";

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A server on `data_dir`, once it answers.
fn start(data_dir: &Path) -> Child {
    start_on(ferrofin(data_dir), free_port())
}

/// The server `command` starts, listening on `port`, once it answers.
fn start_on(mut command: Command, port: u16) -> Child {
    let mut server = Child(
        command
            .args(["--bind", "127.0.0.1"])
            .env(PORT, port.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start ferrofin-server"),
    );
    let deadline = Instant::now() + boot::STARTUP_DEADLINE;
    while Instant::now() < deadline {
        assert!(server.0.try_wait().expect("status").is_none(), "it stopped");
        if answers(port) {
            return server;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the server never answered");
}

/// Whether a server answers `/System/Info/Public` on `port`.
fn answers(port: u16) -> bool {
    use std::io::{Read as _, Write as _};
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let mut answer = String::new();
    stream
        .write_all(b"GET /System/Info/Public HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .and_then(|()| stream.read_to_string(&mut answer))
        .is_ok()
        && answer.contains(" 200 ")
}

/// Stops `server` as a service manager does, and waits for it.
fn stop(mut server: Child) {
    let pid = i32::try_from(server.0.id()).expect("a pid");
    // SAFETY: a signal to the child, which `server` keeps from being reaped.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert!(server.0.wait().expect("wait").success());
}

/// Runs `statements` on the SQLite file `path`.
async fn alter(path: &Path, statements: &str) {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .connect()
        .await
        .expect("open");
    sqlx::raw_sql(AssertSqlSafe(statements.to_owned()))
        .execute(&mut conn)
        .await
        .expect("alter");
    conn.close().await.expect("close");
}

/// The data directory of a server that ran and stopped, with a small library
/// put into it in between.
async fn install(dir: &Path) -> PathBuf {
    let data_dir = dir.join("data");
    std::fs::create_dir(&data_dir).expect("create");
    stop(start(&data_dir));
    // Three series of four episodes, rated at the top, in the order that makes
    // a child come before its parent.
    alter(
        &data_dir.join("ferrofin.db"),
        r#"PRAGMA foreign_keys = OFF;
        WITH RECURSIVE n(i) AS (SELECT 14 UNION ALL SELECT i - 1 FROM n WHERE i > 0)
        INSERT INTO "BaseItems" ("Id", "Type", "Name", "Path", "ParentId", "SeriesId",
            "OfficialRating", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat",
            "IsSeries", "IsVirtualItem", "CommunityRating", "DateCreated")
        SELECT printf('AAAAAAAA-0000-4000-8000-%012d', i),
            CASE WHEN i < 3 THEN 'MediaBrowser.Controller.Entities.TV.Series'
                 ELSE 'MediaBrowser.Controller.Entities.TV.Episode' END,
            'Item ’' || i, '/nowhere/' || i,
            CASE WHEN i >= 3 THEN printf('AAAAAAAA-0000-4000-8000-%012d', i % 3) END,
            CASE WHEN i >= 3 THEN printf('AAAAAAAA-0000-4000-8000-%012d', i % 3) END,
            CASE i WHEN 0 THEN 'TV-MA' WHEN 1 THEN 'TV-PG' END,
            i < 3, 0, 0, 0, 0, i < 3, 0, i / 7.0, '2026-01-01 00:00:00'
        FROM n;
        INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount",
            "PlaybackPositionTicks", "Played")
        SELECT i."Id", u."Id", i."Id", 1, 3, 9007199254740993, 1
        FROM "BaseItems" AS i, "Users" AS u WHERE i."Path" LIKE '/nowhere/%'"#,
    )
    .await;
    // What a start brings up to date, it does now.
    stop(start(&data_dir));
    // Levels no rating has, which the one-shot repair of them would correct if
    // it ran again.
    alter(
        &data_dir.join("ferrofin.db"),
        r#"UPDATE "BaseItems" SET "InheritedParentalRatingValue" = 3 WHERE "Path" LIKE '/nowhere/%'"#,
    )
    .await;
    data_dir
}

/// Moves the database of `data_dir` to `before.db` beside it, as docs/CONFIG.md
/// says: with the two files SQLite left there when the copy read it.
fn move_away(data_dir: &Path) -> PathBuf {
    let before = data_dir.with_file_name("before.db");
    std::fs::rename(data_dir.join("ferrofin.db"), &before).expect("move away");
    for leftover in ["ferrofin.db-wal", "ferrofin.db-shm"] {
        let _ = std::fs::remove_file(data_dir.join(leftover));
    }
    before
}

/// Each table of which the SQLite files `one` and `two` hold other rows.
async fn differing(one: &Path, two: &Path) -> Vec<String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(one)
        .connect()
        .await
        .expect("open");
    sqlx::raw_sql(AssertSqlSafe(format!(
        "ATTACH '{}' AS other",
        two.display()
    )))
    .execute(&mut conn)
    .await
    .expect("attach");
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT GLOB 'sqlite_*'
         AND name <> '_sqlx_migrations' ORDER BY name",
    )
    .fetch_all(&mut conn)
    .await
    .expect("tables");
    let mut differing = Vec::new();
    for table in tables {
        for (a, b) in [("main", "other"), ("other", "main")] {
            let rows: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
                r#"SELECT COUNT(*) FROM (SELECT * FROM {a}."{table}" EXCEPT SELECT * FROM {b}."{table}")"#
            )))
            .fetch_one(&mut conn)
            .await
            .expect("compare");
            if rows > 0 && !differing.contains(&table) {
                differing.push(table.clone());
            }
        }
    }
    conn.close().await.expect("close");
    differing
}

/// A session on the database `target` names, called nothing.
async fn session(target: &PostgresSettings) -> PgConnection {
    TestServer {
        settings: target.clone(),
    }
    .admin()
    .await
}

/// The number `query` returns in `conn`.
async fn number(conn: &mut PgConnection, query: &'static str) -> i64 {
    sqlx::query_scalar(query)
        .fetch_one(conn)
        .await
        .expect(query)
}

/// Waits until `query` returns `expected`.
async fn until(conn: &mut PgConnection, query: &'static str, expected: i64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while number(conn, query).await != expected {
        assert!(Instant::now() < deadline, "never {expected}: {query}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// How many tables there are.
const TABLES: &str = "SELECT COUNT(*) FROM pg_tables WHERE schemaname = 'public'";

/// To PostgreSQL and back over the command line, with a server on each copy: it
/// starts, and changes nothing in the library.
#[tokio::test]
async fn an_install_moves_to_postgresql_and_back() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = install(dir.path()).await;
    let database = data_dir.join("ferrofin.db");
    let target: TestDatabase = server.create("").await;

    let text = succeed(&mut to_postgres(&data_dir, &target.settings));
    assert!(
        text.contains("each table read back and equal to its source")
            && text.contains("set database.backend (FERROFIN_DATABASE_BACKEND) to `postgres`"),
        "{text}"
    );
    // A second time, the target is not empty; back, the file is in the way.
    let text = fail(&mut to_postgres(&data_dir, &target.settings));
    assert!(text.contains("the target database is not empty"), "{text}");
    let text = fail(&mut to_sqlite(&data_dir, &target.settings));
    assert!(text.contains("there is already a database at"), "{text}");

    let before = move_away(&data_dir);
    stop(start_on(
        on_postgres(&data_dir, &target.settings),
        free_port(),
    ));
    assert!(!database.exists(), "it ran on PostgreSQL alone");
    // What a killed copy left is replaced, not taken for a database.
    std::fs::write(data_dir.join("ferrofin.db.partial"), "half").expect("write");
    let text = succeed(&mut to_sqlite(&data_dir, &target.settings));
    assert!(
        text.contains("replacing") && text.contains("ferrofin.db.partial"),
        "{text}"
    );
    assert!(!data_dir.join("ferrofin.db.partial").exists());
    let mode = std::fs::metadata(&database)
        .expect("metadata")
        .permissions();
    assert_eq!(mode.mode() & 0o777, 0o600, "its owner's alone");
    assert_eq!(
        differing(&before, &database).await,
        Vec::<String>::new(),
        "neither the copies nor the start on PostgreSQL changed a row"
    );

    stop(start(&data_dir));
    assert_eq!(
        differing(&before, &database).await,
        Vec::<String>::new(),
        "a start on the copy changes no row"
    );
}

/// A copy killed in the middle leaves the target as empty as it was, and the
/// next one succeeds.
#[tokio::test]
async fn a_killed_copy_leaves_nothing() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = install(dir.path()).await;
    let target = server.create("").await;
    let mut other = session(&target.settings).await;
    // The copy creates every table, then stops at the first statement on one
    // named as this uncommitted one is.
    sqlx::raw_sql(r#"BEGIN; CREATE TABLE "Users" (a int)"#)
        .execute(&mut other)
        .await
        .expect("hold");
    let mut copy = Child(
        to_postgres(&data_dir, &target.settings)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start"),
    );
    let mut watch = session(&target.settings).await;
    until(
        &mut watch,
        "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database()
         AND application_name = 'Ferrofin database copy' AND wait_event_type = 'Lock'",
        1,
    )
    .await;
    assert!(copy.0.try_wait().expect("status").is_none(), "it waits");
    drop(copy);
    sqlx::raw_sql("ROLLBACK")
        .execute(&mut other)
        .await
        .expect("end");
    // PostgreSQL drops the copy's session once it finds the other end gone.
    until(
        &mut watch,
        "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database()
         AND application_name = 'Ferrofin database copy'",
        0,
    )
    .await;
    assert_eq!(number(&mut watch, TABLES).await, 0);
    succeed(&mut to_postgres(&data_dir, &target.settings));
}

/// `command`, unable to write a file of the size the empty tables take.
fn on_a_full_disk(command: &Command) -> Command {
    // A write past the limit fails, once the signal that would end the process is
    // ignored.
    let mut limited = Command::new("bash");
    limited
        .args(["-c", r#"trap '' XFSZ; ulimit -f 512; exec "$0" "$@""#])
        .arg(command.get_program())
        .args(command.get_args());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => limited.env(key, value),
            None => limited.env_remove(key),
        };
    }
    limited
}

/// A SQLite file that cannot grow any further, as on a full disk: the command
/// says so and leaves neither the file nor its working copy.
#[tokio::test]
async fn a_full_disk_leaves_no_file() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = install(dir.path()).await;
    let target = server.create("").await;
    succeed(&mut to_postgres(&data_dir, &target.settings));
    move_away(&data_dir);

    let text = fail(&mut on_a_full_disk(&to_sqlite(&data_dir, &target.settings)));
    assert!(
        text.contains("could not copy the PostgreSQL database"),
        "{text}"
    );
    let left: Vec<String> = std::fs::read_dir(&data_dir)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with("ferrofin.db"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
    succeed(&mut to_sqlite(&data_dir, &target.settings));
}

/// The command refuses a data directory whose server is running, in its own
/// words, and does not touch the target.
#[tokio::test]
async fn a_running_server_stops_the_copy() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = install(dir.path()).await;
    let target = server.create("").await;
    let port = free_port();
    let running = start_on(ferrofin(&data_dir), port);
    // Where it is told to listen, it is asked; elsewhere, its lock says so.
    for command in [
        &mut to_postgres(&data_dir, &target.settings),
        &mut to_sqlite(&data_dir, &target.settings),
    ] {
        let text = fail(command.env(PORT, port.to_string()));
        assert!(text.contains("server is running at http://"), "{text}");
    }
    let text = fail(&mut to_postgres(&data_dir, &target.settings));
    assert!(
        text.contains("another process holds the database") && text.contains("the copy is refused"),
        "{text}"
    );
    stop(running);
    assert_eq!(
        number(&mut session(&target.settings).await, TABLES).await,
        0
    );
}

/// A wrong password, user or host is named by the setting to change; the
/// password is in no message.
#[tokio::test]
async fn no_message_holds_the_password() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = install(dir.path()).await;
    let database = server.create("").await;
    let target = &database.settings;
    let secret = "hunter2-secret";

    let wrong = |settings: &PostgresSettings| {
        let mut command = to_postgres(&data_dir, settings);
        command
            .env("FERROFIN_DATABASE_TO_PASSWORD", secret)
            .env("RUST_LOG", "trace")
            .env("FERROFIN_LOG", "trace");
        fail(&mut command)
    };
    let wrong_port = PostgresSettings {
        port: Some(free_port()),
        ..target.clone()
    };
    let wrong_host = PostgresSettings {
        host: "ferrofin.invalid".to_owned(),
        ..target.clone()
    };
    for (settings, named) in [
        (target, "FERROFIN_DATABASE_TO_PASSWORD"),
        (&wrong_port, "--to-port (FERROFIN_DATABASE_TO_PORT)"),
        (&wrong_host, "--to-host (FERROFIN_DATABASE_TO_HOST)"),
    ] {
        let text = wrong(settings);
        assert!(text.contains(named), "{text}");
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains("database.host"), "{text}");
    }

    let file = dir.path().join("password");
    std::fs::write(&file, format!("{secret}\n")).expect("write");
    let text = fail(
        to_postgres(&data_dir, target)
            .env_remove("FERROFIN_DATABASE_TO_PASSWORD")
            .arg("--to-password-file")
            .arg(&file),
    );
    assert!(text.contains("the server refused the password"), "{text}");
    assert!(!text.contains(secret), "{text}");

    // The source's, on the way back.
    move_away(&data_dir);
    let text = fail(to_sqlite(&data_dir, target).env("FERROFIN_DATABASE_PASSWORD", secret));
    assert!(
        text.contains("database.password (FERROFIN_DATABASE_PASSWORD)"),
        "{text}"
    );
    assert!(!text.contains(secret), "{text}");
    assert!(!data_dir.join("ferrofin.db").exists());
}
