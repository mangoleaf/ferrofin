//! `ferrofin-server database copy` as a person runs it: the binary, on the data
//! directory of a server that ran and stopped, and a PostgreSQL server
//! (`FERROFIN_TEST_DATABASE_URL`, see `ferrofin_db::test_support::postgres`).
//! What the copy does to the rows is tested in ferrofin-db
//! (`copy/tests/postgres.rs`).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ferrofin_db::postgres::PostgresSettings;
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions as _, Connection as _};

#[path = "support/binary.rs"]
mod binary;
#[path = "support/boot.rs"]
mod boot;
#[path = "postgres_database_copy/export.rs"]
mod export;

use binary::{
    Child, PORT, fail, ferrofin, number, on_postgres, session, start, start_on, stop, succeed,
    until,
};
use boot::free_port;

/// What a server on PostgreSQL leaves in its data directory.
const MARKER: &str = "ferrofin-on-postgresql";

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

/// `database copy --to sqlite` into `data_dir`, from the database `source`
/// names.
fn to_sqlite(data_dir: &Path, source: &PostgresSettings) -> Command {
    let mut command = on_postgres(data_dir, source);
    command.args(["database", "copy", "--to", "sqlite"]);
    command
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
    // Without the settings it would make a new, empty database.
    let text = no_start(&data_dir);
    assert!(text.contains("last ran on a PostgreSQL database"), "{text}");
    assert!(!database.exists() && data_dir.join(MARKER).exists());
    // What a killed copy left is replaced, not taken for a database.
    std::fs::write(data_dir.join("ferrofin.db.partial"), "half").expect("write");
    let text = succeed(&mut to_sqlite(&data_dir, &target.settings));
    assert!(
        text.contains("replacing") && text.contains("ferrofin.db.partial"),
        "{text}"
    );
    assert!(!data_dir.join("ferrofin.db.partial").exists());
    assert!(!data_dir.join(MARKER).exists(), "the copy is the database");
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

/// `command`, run by `program` with `args` before it.
fn run_by(program: &str, args: &[&str], command: &Command) -> Command {
    let mut outer = Command::new(program);
    outer
        .args(args)
        .arg(command.get_program())
        .args(command.get_args());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => outer.env(key, value),
            None => outer.env_remove(key),
        };
    }
    outer
}

/// `command`, unable to write a file of the size the empty tables take.
fn on_a_full_disk(command: &Command) -> Command {
    // A write past the limit fails, once the signal that would end the process is
    // ignored.
    let script = r#"trap '' XFSZ; ulimit -f 512; exec "$0" "$@""#;
    run_by("bash", &["-c", script], command)
}

/// What a server on `data_dir` without its PostgreSQL settings says when it does not
/// start.
fn no_start(data_dir: &Path) -> String {
    let mut command = ferrofin(data_dir);
    command
        .args(["--bind", "127.0.0.1"])
        .env(PORT, free_port().to_string());
    // One that starts is stopped, and says nothing a test looks for.
    let limit = boot::STARTUP_DEADLINE.as_secs().to_string();
    fail(&mut run_by("timeout", &[&limit], &command))
}

/// A server that ran on PostgreSQL does not start on the old SQLite database, nor is
/// that copied: not before its file in the data directory is deleted.
#[test]
fn a_start_without_the_postgresql_settings_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    std::fs::create_dir(&data_dir).expect("create");
    stop(start(&data_dir));
    let (marker, database) = (data_dir.join(MARKER), data_dir.join("ferrofin.db"));
    // What a start on PostgreSQL leaves, and a restore scheduled there, which would
    // replace the SQLite database.
    std::fs::write(&marker, "").expect("write");
    let restore = data_dir.join("data/backups/restore-pending");
    std::fs::create_dir_all(restore.parent().expect("a parent")).expect("create");
    std::fs::write(&restore, "none.zip").expect("write");
    let before = std::fs::read(&database).expect("read");

    let mut copy = ferrofin(&data_dir);
    copy.args(["database", "copy", "--to", "postgres", "--to-host", "x"])
        .args(["--to-user", "x", "--to-name", "x"])
        .env(PORT, free_port().to_string());
    for text in [no_start(&data_dir), fail(&mut copy)] {
        for part in [
            "this data directory's server last ran on a PostgreSQL database",
            "FERROFIN_DATABASE_BACKEND=postgres",
            "`ferrofin-server database copy --to sqlite`",
            &format!("delete {}", marker.display()),
            &database.display().to_string(),
        ] {
            assert!(text.contains(part), "{part}\n{text}");
        }
    }
    assert!(marker.exists() && restore.exists());
    assert_eq!(std::fs::read(&database).expect("read"), before);

    std::fs::remove_file(&restore).expect("remove");
    std::fs::remove_file(&marker).expect("remove");
    stop(start(&data_dir));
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
    let marker = data_dir.join(MARKER);
    std::fs::write(&marker, "").expect("write");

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
    assert!(marker.exists(), "no copy to start on");
    succeed(&mut to_sqlite(&data_dir, &target.settings));
    assert!(!marker.exists());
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
