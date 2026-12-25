//! Backup, restore and health of a server on PostgreSQL, with the binary and over
//! real HTTP: the dashboard's restore, one that is killed, `database restore`, and
//! a database that goes away and comes back. What a restore does to the rows of
//! each table is tested in ferrofin-db (`copy/tests/postgres/archive.rs`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ferrofin_db::postgres::PostgresSettings;
use ferrofin_db::test_support::open_sqlite_file;
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[path = "support/binary.rs"]
mod binary;
#[path = "support/boot.rs"]
mod boot;

use binary::{Child, PORT, fail, ferrofin, on_postgres, session, start_on, stop, succeed};
use boot::free_port;

const CLIENT: &str =
    r#"MediaBrowser Client="pg-backup", Device="test", DeviceId="pg-backup", Version="1""#;
const OWNER: (&str, &str) = ("owner", "owner-pw");
const GUEST: (&str, &str) = ("guest", "guest-pw");

/// Every wait here ends long before this unless something is wrong: a sign-in
/// hashes a password in an unoptimized build, on a host that runs other tests.
const DEADLINE: Duration = Duration::from_mins(2);

/// A running server and the client that talks to it, on kept connections.
struct Server {
    child: Child,
    client: reqwest::Client,
    base: String,
    port: u16,
}

impl Server {
    /// Starts `command`, whose first boot makes [`OWNER`] the administrator.
    fn start(mut command: Command) -> Self {
        command
            .env("FERROFIN_ADMIN_USER", OWNER.0)
            .env("FERROFIN_ADMIN_PASSWORD", OWNER.1);
        let port = free_port();
        Self::over(start_on(command, port), port)
    }

    fn over(child: Child, port: u16) -> Self {
        Self {
            child,
            client: reqwest::Client::builder()
                .timeout(DEADLINE)
                .build()
                .expect("client"),
            base: format!("http://127.0.0.1:{port}"),
            port,
        }
    }

    /// The status of `GET path`; `None` when nobody listens.
    async fn status(&self, path: &str) -> Option<StatusCode> {
        let request = self.client.get(format!("{}{path}", self.base));
        request.send().await.ok().map(|answer| answer.status())
    }

    /// The token of a sign-in, or what the server answered instead.
    async fn sign_in(&self, (name, password): (&str, &str)) -> Result<String, String> {
        let answer = self
            .client
            .post(format!("{}/Users/AuthenticateByName", self.base))
            .header("Authorization", CLIENT)
            .json(&json!({"Username": name, "Pw": password}))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = answer.status();
        let body: Value = answer.json().await.unwrap_or_default();
        body["AccessToken"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| status.to_string())
    }

    /// [`sign_in`](Self::sign_in), as soon as the server lets `user` in.
    async fn sign_in_soon(&mut self, user: (&str, &str)) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            match self.sign_in(user).await {
                Ok(token) => return token,
                Err(answer) => assert!(Instant::now() < deadline, "{}: {answer}", user.0),
            }
            assert!(
                self.child.0.try_wait().expect("status").is_none(),
                "it stopped"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Sends `method path` as the owner; it has to succeed.
    async fn send(&self, method: reqwest::Method, path: &str, body: Value) -> Value {
        let token = self.sign_in(OWNER).await.expect("the owner signs in");
        let answer = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("Authorization", format!("{CLIENT}, Token=\"{token}\""))
            .json(&body)
            .send()
            .await
            .expect("an answer");
        let status = answer.status();
        let text = answer.text().await.expect("a body");
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or_default()
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        self.send(reqwest::Method::POST, path, body).await
    }

    /// Adds [`GUEST`] and returns the id.
    async fn add_guest(&self) -> String {
        let guest = json!({"Name": GUEST.0, "Password": GUEST.1});
        let guest = self.post("/Users/New", guest).await;
        guest["Id"].as_str().expect("an id").to_owned()
    }

    async fn delete_user(&self, id: &str) {
        let path = format!("/Users/{id}");
        self.send(reqwest::Method::DELETE, &path, Value::Null).await;
        self.sign_in(GUEST).await.expect_err("the guest is gone");
    }

    async fn back_up(&self) -> PathBuf {
        let manifest = self.post("/Backup/Create", json!({})).await;
        PathBuf::from(manifest["Path"].as_str().expect("the archive"))
    }

    /// Schedules the restore of `archive`, which restarts the server.
    async fn restore(&self, archive: &Path) {
        let name = archive.file_name().expect("a name").to_str();
        self.post("/Backup/Restore", json!({"ArchiveFileName": name}))
            .await;
    }

    /// The activity log once it holds `entry`, which a server that is still
    /// restarting writes.
    async fn activity(&mut self, entry: &str) -> String {
        let deadline = Instant::now() + DEADLINE;
        let url = format!("{}/System/ActivityLog/Entries", self.base);
        loop {
            let token = self.sign_in_soon(OWNER).await;
            let request = self.client.get(&url);
            let request = request.header("Authorization", format!("{CLIENT}, Token=\"{token}\""));
            let log = match request.send().await {
                Ok(answer) => answer.text().await.unwrap_or_default(),
                Err(error) => error.to_string(),
            };
            if log.contains(entry) {
                return log;
            }
            assert!(Instant::now() < deadline, "{log}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Puts a small library with what the owner watched into the database.
async fn add_library(settings: &PostgresSettings) {
    let statement = r#"
        INSERT INTO "BaseItems" ("Id", "Type", "Name", "SortName", "Path", "IsFolder",
            "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem",
            "DateCreated")
        SELECT 'AAAAAAAA-0000-4000-8000-' || lpad(i::text, 12, '0'),
            'MediaBrowser.Controller.Entities.Movies.Movie', 'Movie ’' || i,
            'movie ' || lpad(i::text, 10, '0'), '/nowhere/' || i,
            false, false, false, true, false, false, false, '2026-01-01 00:00:00'
        FROM generate_series(1, 50) AS i;
        INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount",
            "PlaybackPositionTicks", "Played")
        SELECT i."Id", u."Id", i."Id", true, 3, 9007199254740993, true
        FROM "BaseItems" AS i, "Users" AS u WHERE i."Path" LIKE '/nowhere/%'"#;
    sqlx::raw_sql(statement)
        .execute(&mut session(settings).await)
        .await
        .expect("a library");
}

/// The tables whose rows a running server changes by itself: a sign-in and its
/// device, the log of both, and when tasks ran.
const LIVE: [&str; 3] = ["ActivityLogs", "Devices", "Users"];

/// Each table that `before` and `after` hold differently, the [`LIVE`] ones apart.
fn changed(
    before: &std::collections::BTreeMap<String, String>,
    after: &std::collections::BTreeMap<String, String>,
) -> Vec<String> {
    let tables = before.keys().chain(after.keys());
    let mut changed: Vec<String> = tables
        .filter(|table| !LIVE.contains(&table.as_str()) && before.get(*table) != after.get(*table))
        .cloned()
        .collect();
    changed.sort();
    changed.dedup();
    changed
}

/// Stops the first row of a restore that goes into `Users` while a session holds
/// the lock 42.
const PAUSE: &str = r#"
    CREATE FUNCTION pause() RETURNS trigger LANGUAGE plpgsql SET lock_timeout = 0 AS $$
    BEGIN PERFORM pg_advisory_xact_lock(42); RETURN NEW; END $$;
    CREATE TRIGGER pause BEFORE INSERT ON "Users" FOR EACH ROW EXECUTE FUNCTION pause()"#;

/// The restores that wait for that lock, and those that are connected.
const PAUSED: &str = "SELECT COUNT(*) FROM pg_stat_activity
    WHERE datname = current_database() AND application_name = 'Ferrofin database copy'
    AND wait_event_type = 'Lock'";
const RESTORING: &str = "SELECT COUNT(*) FROM pg_stat_activity
    WHERE datname = current_database() AND application_name = 'Ferrofin database copy'";

/// The dashboard's backup and restore on a server that never ran on SQLite: what
/// was deleted since is back, on the same port, and the server answers its probes
/// for as long as the restore takes. One that is killed changes nothing, and the
/// next start serves what was there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dashboard_restores_a_backup_and_a_killed_restore_changes_nothing() {
    let Some(postgres) = TestServer::from_env() else {
        return;
    };
    let database = postgres.create("").await;
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    std::fs::create_dir(&data_dir).expect("create");
    let command = || on_postgres(&data_dir, &database.settings);
    let mut server = Server::start(command());
    let guest = server.add_guest().await;
    add_library(&database.settings).await;
    let branding = |text| json!({"LoginDisclaimer": text, "SplashscreenEnabled": false});
    let branded = "/System/Configuration/Branding";
    server.post(branded, branding("before")).await;
    let archive = server.back_up().await;
    let before = database.table_hashes().await;

    server.delete_user(&guest).await;
    server.post(branded, branding("after")).await;
    let mut held = session(&database.settings).await;
    for statement in [
        r#"DELETE FROM "BaseItems" WHERE "Path" = '/nowhere/7'"#,
        r#"UPDATE "UserData" SET "PlayCount" = 0"#,
        PAUSE,
        "SELECT pg_advisory_lock(42)",
    ] {
        sqlx::raw_sql(statement)
            .execute(&mut held)
            .await
            .expect(statement);
    }
    let mut watch = session(&database.settings).await;
    server.restore(&archive).await;
    binary::until(&mut watch, PAUSED, 1).await;
    for (path, status) in [
        ("/health/live", StatusCode::OK),
        ("/health/ready", StatusCode::SERVICE_UNAVAILABLE),
        ("/Branding/Configuration", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        assert_eq!(server.status(path).await, Some(status), "{path}");
    }
    sqlx::raw_sql("SELECT pg_advisory_unlock(42)")
        .execute(&mut held)
        .await
        .expect("release");
    server.sign_in_soon(GUEST).await;
    assert_eq!(
        changed(&before, &database.table_hashes().await),
        Vec::<String>::new()
    );
    let disclaimer: Value = server
        .client
        .get(format!("{}/Branding/Configuration", server.base))
        .send()
        .await
        .expect("an answer")
        .json()
        .await
        .expect("JSON");
    assert_eq!(disclaimer["LoginDisclaimer"], "before");

    // Again, and killed while the rows go in.
    server.delete_user(&guest).await;
    sqlx::raw_sql("SELECT pg_advisory_lock(42)")
        .execute(&mut held)
        .await
        .expect("hold");
    let before = database.table_hashes().await;
    server.restore(&archive).await;
    binary::until(&mut watch, PAUSED, 1).await;
    drop(server);
    sqlx::raw_sql("SELECT pg_advisory_unlock(42)")
        .execute(&mut held)
        .await
        .expect("release");
    binary::until(&mut watch, RESTORING, 0).await;
    assert_eq!(
        changed(&before, &database.table_hashes().await),
        Vec::<String>::new()
    );

    let mut server = Server::start(command());
    server
        .sign_in(GUEST)
        .await
        .expect_err("the guest stays deleted");
    server.activity("it was stopped before it was done").await;
    // Rows go on where they were: one number behind would fail here.
    server.add_guest().await;
    server.sign_in(GUEST).await.expect("the new guest");
    stop(server.child);
    assert!(!archive.with_file_name("restore-pending").exists());
}

/// A restore that a second server on the database stops leaves everything as it
/// is, and the activity log says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restore_beside_another_server_is_refused_in_the_activity_log() {
    let Some(postgres) = TestServer::from_env() else {
        return;
    };
    let database = postgres.create("").await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut server = Server::start(on_postgres(dir.path(), &database.settings));
    let archive = server.back_up().await;
    server.add_guest().await;
    let other = database.open().await;
    server.restore(&archive).await;
    let log = server.activity("Restoring the backup failed").await;
    assert!(log.contains("a Ferrofin server is running on"), "{log}");
    server
        .sign_in(GUEST)
        .await
        .expect("the guest is still there");
    other.close().await;
    stop(server.child);
}

/// `database restore` brings a server back whose PostgreSQL database is gone, from
/// a backup made on SQLite or on PostgreSQL, and a backup made on PostgreSQL
/// restores on a server on SQLite.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_restores_into_an_empty_database_and_into_sqlite() {
    let Some(postgres) = TestServer::from_env() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    std::fs::create_dir(&data_dir).expect("create");
    let server = Server::start(ferrofin(&data_dir));
    server.add_guest().await;
    let archive = server.back_up().await;
    stop(server.child);
    let restore = |database: &PostgresSettings, archive: &Path| {
        let mut command = on_postgres(&data_dir, database);
        command.args(["database", "restore"]).arg(archive);
        command
    };

    // From SQLite. The server itself does not start on a database without its users.
    let database = postgres.create("").await;
    let refused =
        fail(on_postgres(&data_dir, &database.settings).env(PORT, free_port().to_string()));
    assert!(
        refused.contains("`ferrofin-server database restore <archive>`"),
        "{refused}"
    );
    let text = succeed(&mut restore(&database.settings, &archive));
    assert!(
        text.contains("each table read back and equal to its source")
            && text.contains("The settings and other files in the backup were not restored."),
        "{text}"
    );
    let text = fail(&mut restore(&database.settings, &archive));
    assert!(text.contains("the target database is not empty"), "{text}");
    let server = Server::start(on_postgres(&data_dir, &database.settings));
    server.sign_in(GUEST).await.expect("the guest is back");
    let text = fail(restore(&database.settings, &archive).env(PORT, server.port.to_string()));
    assert!(text.contains("server is running at http://"), "{text}");
    let archive = server.back_up().await;
    let before = database.table_hashes().await;
    stop(server.child);

    // From PostgreSQL, after the database was dropped.
    let TestDatabase { settings, .. } = &database;
    let mut admin = session(&postgres.settings).await;
    let drop = format!(r#"DROP DATABASE "{}""#, settings.name);
    sqlx::raw_sql(sqlx::AssertSqlSafe(drop))
        .execute(&mut admin)
        .await
        .expect("drop");
    let text = fail(&mut restore(settings, &archive));
    assert!(
        text.contains("database.name (FERROFIN_DATABASE_NAME)"),
        "{text}"
    );
    let new = postgres.create("").await;
    succeed(&mut restore(&new.settings, &archive));
    let after = new.table_hashes().await;
    assert_eq!(changed(&before, &after), ["_sqlx_migrations"]);
    let server = Server::start(on_postgres(&data_dir, &new.settings));
    server.sign_in(GUEST).await.expect("the guest is back");
    stop(server.child);

    // Into another server, on SQLite, from its dashboard.
    let sqlite_dir = dir.path().join("sqlite");
    std::fs::create_dir(&sqlite_dir).expect("create");
    let mut server = Server::start(ferrofin(&sqlite_dir));
    let own = server.back_up().await;
    let copied = own.with_file_name(archive.file_name().expect("a name"));
    std::fs::copy(&archive, &copied).expect("copy");
    server.restore(&copied).await;
    server.sign_in_soon(GUEST).await;
    stop(server.child);

    // The command is for PostgreSQL, and for a backup that is there.
    let text = fail(
        ferrofin(&sqlite_dir)
            .args(["database", "restore"])
            .arg(&copied),
    );
    assert!(
        text.contains("restore a backup of a server on SQLite from its dashboard"),
        "{text}"
    );
    let text = fail(&mut restore(&new.settings, &dir.path().join("none.zip")));
    assert!(text.contains("there is no backup at"), "{text}");
}

/// A start-time conversion that failed is not lost in a backup: the archive can be
/// restored, on either database, and the first start there does the conversion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_conversion_is_still_to_do_after_a_restore() {
    const CONVERSION: &str = "has_subtitles_stored_v160";
    async fn keys(settings: &PostgresSettings) -> Vec<String> {
        sqlx::query_scalar(r#"SELECT "Key" FROM "FerrofinMeta""#)
            .fetch_all(&mut session(settings).await)
            .await
            .expect("the markers")
    }
    let holds = |keys: &[String], key: &str| keys.iter().any(|held| held == key);
    let Some(postgres) = TestServer::from_env() else {
        return;
    };
    let database = postgres.migrated().await;
    let refuse = format!(
        r#"CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'not now'; END $$;
           CREATE TRIGGER refuse BEFORE INSERT ON "FerrofinMeta" FOR EACH ROW
           WHEN (NEW."Key" = '{CONVERSION}') EXECUTE FUNCTION refuse()"#
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(refuse))
        .execute(&mut session(&database.settings).await)
        .await
        .expect("refuse");
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    std::fs::create_dir(&data_dir).expect("create");
    let server = Server::start(on_postgres(&data_dir, &database.settings));
    let held = keys(&database.settings).await;
    assert!(!holds(&held, CONVERSION) && !holds(&held, ferrofin_db::STARTED_KEY));
    server.add_guest().await;
    let archive = server.back_up().await;
    stop(server.child);

    let new = postgres.create("").await;
    succeed(
        on_postgres(&data_dir, &new.settings)
            .args(["database", "restore"])
            .arg(&archive),
    );
    assert!(!holds(&keys(&new.settings).await, CONVERSION));
    stop(Server::start(on_postgres(&data_dir, &new.settings)).child);
    assert!(holds(&keys(&new.settings).await, CONVERSION));

    let sqlite_dir = dir.path().join("sqlite");
    std::fs::create_dir(&sqlite_dir).expect("create");
    let mut server = Server::start(ferrofin(&sqlite_dir));
    let own = server.back_up().await;
    let copied = own.with_file_name(archive.file_name().expect("a name"));
    std::fs::copy(&archive, &copied).expect("copy");
    // Written by the conversion: the archive lacks it, as the check above shows.
    server.restore(&copied).await;
    server.sign_in_soon(GUEST).await;
    stop(server.child);
    let file = open_sqlite_file(&sqlite_dir.join("ferrofin.db")).await;
    let done: i64 =
        ferrofin_db::sql::query_scalar(r#"SELECT COUNT(*) FROM "FerrofinMeta" WHERE "Key" = ?1"#)
            .bind(CONVERSION)
            .fetch_one(&file)
            .await
            .expect("the marker");
    assert_eq!(done, 1);
}

/// What stands between a server and its database.
struct Proxy {
    port: u16,
    upstream: String,
    running: Option<tokio::task::JoinHandle<()>>,
    hangs: Arc<AtomicBool>,
}

impl Proxy {
    /// One that takes connections, and the settings that lead through it.
    async fn before(database: &PostgresSettings) -> (Self, PostgresSettings) {
        let mut proxy = Self {
            port: free_port(),
            upstream: format!("{}:{}", database.host, database.port.expect("set")),
            running: None,
            hangs: Arc::default(),
        };
        proxy.up().await;
        let settings = PostgresSettings {
            host: "127.0.0.1".to_owned(),
            port: Some(proxy.port),
            ..database.clone()
        };
        (proxy, settings)
    }

    async fn up(&mut self) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", self.port))
            .await
            .expect("bind");
        let (upstream, hangs) = (self.upstream.clone(), Arc::clone(&self.hangs));
        self.running = Some(tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                let server = tokio::net::TcpStream::connect(&upstream).await;
                let (mut from_client, mut to_client) = client.into_split();
                let (mut from_server, mut to_server) = server.expect("the database").into_split();
                let (hangs, hangs_too) = (Arc::clone(&hangs), Arc::clone(&hangs));
                connections.spawn(async move {
                    tokio::select! {
                        () = pass(&mut from_client, &mut to_server, &hangs) => {}
                        () = pass(&mut from_server, &mut to_client, &hangs_too) => {}
                    }
                });
            }
        }));
    }

    /// Ends every connection and takes no more, as a stopped server does.
    async fn down(&mut self) {
        let running = self.running.take().expect("up");
        running.abort();
        let _ = running.await;
    }
}

/// Copies `from` to `to` until one of them ends, and nothing while it `hangs`.
async fn pass(
    from: &mut tokio::net::tcp::OwnedReadHalf,
    to: &mut tokio::net::tcp::OwnedWriteHalf,
    hangs: &AtomicBool,
) {
    let mut buffer = vec![0; 1 << 16];
    while let Ok(read @ 1..) = from.read(&mut buffer).await {
        while hangs.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if to.write_all(&buffer[..read]).await.is_err() {
            return;
        }
    }
}

/// Waits for the readiness `expected`; no answer takes longer than the probe of
/// the chart waits.
async fn ready(server: &Server, expected: StatusCode) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let asked = Instant::now();
        let status = server.status("/health/ready").await.expect("an answer");
        assert!(asked.elapsed() < Duration::from_secs(5), "too late");
        assert_eq!(server.status("/health/live").await, Some(StatusCode::OK));
        if status == expected {
            return;
        }
        assert!(Instant::now() < deadline, "never {expected}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A restore that finds no database replaces nothing, and is in the activity log
/// once, whatever number of starts it takes until the database is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restore_without_the_database_is_reported_when_it_is_back() {
    let Some(postgres) = TestServer::from_env() else {
        return;
    };
    let database = postgres.create("").await;
    let (mut proxy, settings) = Proxy::before(&database.settings).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let command = || on_postgres(dir.path(), &settings);
    let mut server = Server::start(command());
    let archive = server.back_up().await;
    server.add_guest().await;

    server.restore(&archive).await;
    proxy.down().await;
    let deadline = Instant::now() + DEADLINE;
    while server.child.0.try_wait().expect("status").is_none() {
        assert!(Instant::now() < deadline, "it goes on without a database");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let port = free_port().to_string();
    fail(command().args(["--bind", "127.0.0.1", "--port", &port]));

    proxy.up().await;
    for _ in 0..2 {
        let mut server = Server::start(command());
        let log = server.activity("it was stopped before it was done").await;
        assert_eq!(log.matches("BackupRestoreFailed").count(), 1, "{log}");
        server
            .sign_in(GUEST)
            .await
            .expect("the guest is still there");
        stop(server.child);
    }
}

/// Without its database the server lives and is not ready, whether the database
/// refuses connections or never answers, and it is ready again without a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readiness_follows_the_database() {
    let Some(postgres) = TestServer::from_env() else {
        return;
    };
    let database = postgres.create("").await;
    let (mut proxy, settings) = Proxy::before(&database.settings).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let server = Server::start(on_postgres(dir.path(), &settings));

    ready(&server, StatusCode::OK).await;
    proxy.down().await;
    ready(&server, StatusCode::SERVICE_UNAVAILABLE).await;
    proxy.up().await;
    ready(&server, StatusCode::OK).await;
    proxy.hangs.store(true, Ordering::Relaxed);
    ready(&server, StatusCode::SERVICE_UNAVAILABLE).await;
    proxy.hangs.store(false, Ordering::Relaxed);
    ready(&server, StatusCode::OK).await;
    // It reads and writes again, too.
    server.add_guest().await;
    server.sign_in(GUEST).await.expect("the guest");
    stop(server.child);
}
