//! `ferrofin-server export-jellyfin` on an install whose database is on
//! PostgreSQL. What the export does to the rows is tested in ferrofin-db
//! (`copy/tests/postgres/export.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::CommandExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sqlx::PgConnection;

use super::*;

/// What a server on PostgreSQL leaves in its data directory.
const MARKER: &str = "ferrofin-on-postgresql";

/// Enough rows that each step of the export takes a while, in a table whose shape
/// it changes.
const MANY_ROWS: &str = r#"
    INSERT INTO "ActivityLogs" ("DateCreated", "LogSeverity", "Name", "RowVersion", "Type", "UserId")
    SELECT '2026-01-01 00:00:00', 2, 'Entry ' || n || repeat('.', 200), 0, 'Test',
        '00000000-0000-0000-0000-000000000000'
    FROM generate_series(1, 100000) AS n"#;

/// Makes `command` an export into `out`, by a program that is allowed to let
/// everybody read what it writes.
fn into(mut command: Command, out: &Path) -> Command {
    command.arg("export-jellyfin").arg("--out").arg(out);
    command.env(PORT, free_port().to_string());
    // SAFETY: it sets a number of the new process, and is safe to call there.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0);
            Ok(())
        });
    }
    command
}

/// Where an export into `out` writes before it is done.
fn partial(out: &Path) -> PathBuf {
    out.with_file_name(format!("{}.partial", out.file_name().unwrap().display()))
}

/// A digest of every row of every table in `conn`'s database.
async fn digest(conn: &mut PgConnection) -> Vec<(String, String)> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables WHERE schemaname = 'public' ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("tables");
    let mut digests = Vec::new();
    for table in tables {
        let digest: String = sqlx::query_scalar(AssertSqlSafe(format!(
            r#"SELECT COALESCE(md5(string_agg(t::text, ',' ORDER BY t::text)), '') FROM "{table}" AS t"#
        )))
        .fetch_one(&mut *conn)
        .await
        .expect("digest");
        digests.push((table, digest));
    }
    digests
}

/// Runs `statements` in `conn`.
async fn alter_postgres(conn: &mut PgConnection, statements: &'static str) {
    sqlx::raw_sql(statements)
        .execute(conn)
        .await
        .expect(statements);
}

/// An install that has run on the PostgreSQL database `target` names, and the
/// SQLite file it came from, still in its data directory but by now another's.
async fn on_postgresql(dir: &Path, target: &PostgresSettings) -> PathBuf {
    let data_dir = install(dir).await;
    succeed(&mut to_postgres(&data_dir, target));
    stop(start_on(on_postgres(&data_dir, target), free_port()));
    alter(
        &data_dir.join("ferrofin.db"),
        r#"UPDATE "Users" SET "Username" = 'stale'"#,
    )
    .await;
    data_dir
}

/// Every file under `dir`, with what is in it, but the database.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).expect("list") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if !path.ends_with("data/jellyfin.db") {
                let bytes = std::fs::read(&path).expect("read");
                found.insert(path.strip_prefix(dir).expect("inside").to_owned(), bytes);
            }
        }
    }
    found
}

/// The mode of each database file in `dir`, by name.
fn modes(dir: &Path) -> BTreeMap<String, u32> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeMap::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let mode = entry.metadata().ok()?.permissions().mode() & 0o777;
            name.starts_with("jellyfin.db").then_some((name, mode))
        })
        .collect()
}

/// One command exports an install on PostgreSQL, and what it writes is what the
/// copy back to SQLite, a start on it and an export write. It only reads
/// PostgreSQL, takes no other database for the install's, and lets nobody else read
/// a file with the rows at any moment.
#[tokio::test]
async fn an_install_on_postgresql_is_exported() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let target = server.create("").await;
    let data_dir = on_postgresql(dir.path(), &target.settings).await;
    std::fs::write(data_dir.join("jellyfin.db"), "from before Ferrofin").expect("write");
    let bootstrap = data_dir.join("config.toml");
    let password = "[database]\nbackend = \"postgres\"\npassword = \"hunter2\"\n";
    std::fs::write(&bootstrap, password).expect("write");
    let mut watch = session(&target.settings).await;
    alter_postgres(&mut watch, MANY_ROWS).await;
    let before = digest(&mut watch).await;

    let out = dir.path().join("out");
    let done = Arc::new(AtomicBool::new(false));
    let watching = std::thread::spawn({
        let (dir, done) = (partial(&out).join("data"), Arc::clone(&done));
        move || {
            let mut seen: BTreeSet<(String, u32)> = BTreeSet::new();
            while !done.load(Ordering::Relaxed) {
                seen.extend(modes(&dir));
            }
            seen
        }
    });
    let text = succeed(&mut into(on_postgres(&data_dir, &target.settings), &out));
    done.store(true, Ordering::Relaxed);
    let seen = watching.join().expect("the watch");
    assert!(seen.iter().all(|(_, mode)| *mode == 0o600), "{seen:?}");
    for file in [
        "jellyfin.db.export-source.partial",
        "jellyfin.db.export-source",
        "jellyfin.db.export-source-journal",
        "jellyfin.db.partial",
    ] {
        assert!(
            seen.iter().any(|(name, _)| name == file),
            "{file}: {seen:?}"
        );
    }

    let name = &target.settings.name;
    for line in [
        format!("It reads the PostgreSQL database {name} on "),
        format!(
            "It leaves out {}, a",
            data_dir.join("ferrofin.db").display()
        ),
        format!(
            "It leaves out {}, a",
            data_dir.join("jellyfin.db").display()
        ),
        format!(
            "Exported {} and its PostgreSQL database into",
            data_dir.display()
        ),
    ] {
        assert!(text.contains(&line), "{line}\n{text}");
    }
    assert_eq!(digest(&mut watch).await, before, "PostgreSQL is only read");
    assert!(!partial(&out).exists());
    assert_eq!(
        modes(&out.join("data")).get("jellyfin.db"),
        Some(&0o600),
        "the exported database is its owner's"
    );
    for file in ["ferrofin.db", "jellyfin.db", MARKER, "config.toml"] {
        assert!(data_dir.join(file).exists() && !out.join(file).exists());
    }

    // The way in steps, whose start on SQLite is the last word on what the server
    // runs on.
    move_away(&data_dir);
    std::fs::remove_file(data_dir.join("jellyfin.db")).expect("remove");
    std::fs::remove_file(bootstrap).expect("remove");
    succeed(&mut to_sqlite(&data_dir, &target.settings));
    stop(start(&data_dir));
    assert!(!data_dir.join(MARKER).exists());
    let steps = dir.path().join("steps");
    let text = succeed(&mut into(ferrofin(&data_dir), &steps));
    assert!(
        text.contains(&format!(
            "It reads the database {}.",
            data_dir.join("ferrofin.db").display()
        )),
        "{text}"
    );
    assert_eq!(files(&out), files(&steps));
    assert_eq!(
        differing(
            &out.join("data/jellyfin.db"),
            &steps.join("data/jellyfin.db")
        )
        .await,
        Vec::<String>::new()
    );
}

/// What makes an export unsafe or impossible is found before anything is written.
#[tokio::test]
async fn an_export_from_postgresql_is_refused_before_it_writes() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let target = server.create("").await;
    let data_dir = on_postgresql(dir.path(), &target.settings).await;
    let out = dir.path().join("out");
    let refused = |command: Command, reason: &str| {
        let text = fail(&mut into(command, &out));
        assert!(text.contains(reason), "{reason}\n{text}");
        assert!(text.contains("nothing was written"), "{text}");
        assert!(!out.exists() && !partial(&out).exists());
    };
    let postgres = || on_postgres(&data_dir, &target.settings);

    // Without the settings, which only the service has: not the old SQLite file.
    refused(
        ferrofin(&data_dir),
        "the export is refused: this data directory's server last ran on a PostgreSQL database",
    );

    // From another data directory too, and on a port the command is not told.
    let running = start_on(postgres(), free_port());
    refused(
        postgres(),
        "the export is refused: a Ferrofin server is running on the PostgreSQL database",
    );
    stop(running);

    let huge = data_dir.join("huge");
    let file = std::fs::File::create(&huge).expect("create");
    file.set_len(1 << 50)
        .or_else(|_| file.set_len(1 << 43))
        .expect("a sparse file");
    refused(
        postgres(),
        "its PostgreSQL database and a second copy of that database), and",
    );
    std::fs::remove_file(huge).expect("remove");

    let secret = "hunter2-secret";
    let mut wrong = postgres();
    wrong.env("FERROFIN_DATABASE_PASSWORD", secret);
    let text = fail(&mut into(wrong, &out));
    assert!(
        text.contains("database.password (FERROFIN_DATABASE_PASSWORD)")
            && text.contains("nothing was written")
            && !text.contains(secret),
        "{text}"
    );
    assert!(!out.exists() && !partial(&out).exists());

    let mut conn = session(&target.settings).await;
    alter_postgres(
        &mut conn,
        r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'started_by'"#,
    )
    .await;
    refused(
        postgres(),
        "the database records no start of this Ferrofin release",
    );
}

/// Whoever goes back to the old SQLite file on purpose starts the server on it, and
/// then exports that file.
#[tokio::test]
async fn an_install_back_on_its_old_sqlite_file_is_exported() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let target = server.create("").await;
    let data_dir = on_postgresql(dir.path(), &target.settings).await;
    assert!(data_dir.join(MARKER).exists());
    stop(start(&data_dir));
    assert!(!data_dir.join(MARKER).exists());
    let text = succeed(&mut into(ferrofin(&data_dir), &dir.path().join("out")));
    let database = data_dir.join("ferrofin.db");
    assert!(
        text.contains(&format!("It reads the database {}.", database.display())),
        "{text}"
    );
}

/// An export that fails half way leaves PostgreSQL as it was and nothing on the
/// disk: a value SQLite cannot hold, and a disk that is full.
#[tokio::test]
async fn a_failed_export_from_postgresql_leaves_nothing() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let target = server.create("").await;
    let data_dir = on_postgresql(dir.path(), &target.settings).await;
    let out = dir.path().join("out");
    let mut conn = session(&target.settings).await;
    for (change, limited, reason) in [
        ("SELECT 1", true, "disk I/O error"),
        (
            r#"UPDATE "BaseItems" SET "CommunityRating" = 'NaN' WHERE "Path" = '/nowhere/3'"#,
            false,
            "table BaseItems, column CommunityRating: NaN",
        ),
    ] {
        alter_postgres(&mut conn, change).await;
        let before = digest(&mut conn).await;
        let mut command = into(on_postgres(&data_dir, &target.settings), &out);
        if limited {
            command = on_a_full_disk(&command);
        }
        let text = fail(&mut command);
        assert!(
            text.contains(reason) && text.contains("its partial output was removed"),
            "{text}"
        );
        assert!(!out.exists() && !partial(&out).exists());
        assert_eq!(digest(&mut conn).await, before);
    }
}

/// Runs `command` and kills it as soon as `file` is there.
fn kill_at(command: &mut Command, file: &Path) {
    let mut child = Child(
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start"),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while !file.exists() {
        assert!(Instant::now() < deadline, "never saw {}", file.display());
        assert!(
            child.0.try_wait().expect("status").is_none(),
            "it ended before {} was seen",
            file.display()
        );
    }
    child.0.kill().expect("kill");
    child.0.wait().expect("wait");
}

/// An export killed while it copies the rows, or while it edits them, leaves files
/// that nobody else can read, and the next one says what it found and what to do.
#[tokio::test]
async fn a_killed_export_from_postgresql_is_explained() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let target = server.create("").await;
    let data_dir = on_postgresql(dir.path(), &target.settings).await;
    let mut conn = session(&target.settings).await;
    alter_postgres(&mut conn, MANY_ROWS).await;
    let before = digest(&mut conn).await;
    let out = dir.path().join("out");
    let export = || into(on_postgres(&data_dir, &target.settings), &out);
    for file in [
        "jellyfin.db.export-source.partial",
        "jellyfin.db.export-source-journal",
    ] {
        kill_at(&mut export(), &partial(&out).join("data").join(file));
        let left = modes(&partial(&out).join("data"));
        assert!(left.contains_key(file), "{left:?}");
        assert!(left.values().all(|mode| *mode == 0o600), "{left:?}");
        assert!(!out.exists());
        let text = fail(&mut export());
        assert!(
            text.contains("did not finish")
                && text.contains(&partial(&out).display().to_string())
                && text.contains("nothing was written"),
            "{text}"
        );
        std::fs::remove_dir_all(partial(&out)).expect("as the message says");
        // PostgreSQL drops the session once it finds the other end gone.
        until(
            &mut conn,
            "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database()
             AND application_name = 'Ferrofin database copy'",
            0,
        )
        .await;
        assert_eq!(digest(&mut conn).await, before);
    }
    succeed(&mut export());
}
