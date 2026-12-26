//! A server on a PostgreSQL database of its own, over real HTTP: the first boot
//! on an empty one, the wizard, and the boot after it; a boot whose user may not
//! create an extension; and a boot with a wrong password.
//!
//! Every test creates its database itself, so none of them starts on the
//! migrated one the other server tests get.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use ferrofin_db::postgres::PostgresSettings;
use ferrofin_db::sql;
use ferrofin_db::test_support::open_sqlite_file;
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_model::secret::Secret;
use ferrofin_server::config::{Config, DatabaseBackend, DatabaseSettings};
use serde_json::{Value, json};

#[path = "support/boot.rs"]
mod boot;

const CLIENT: &str =
    r#"MediaBrowser Client="postgres-boot", Device="test", DeviceId="postgres-boot", Version="1""#;
/// The administrator a new server starts with, and the one the wizard makes of it.
const SEEDED: (&str, &str) = ("admin", "");
const OWNER: (&str, &str) = ("owner", "wizard-pw");

/// Ceiling for one request, only to turn a hang into a failure: a sign-in runs
/// Jellyfin's PBKDF2 in an unoptimized build (see `restart.rs`).
const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);

/// One run of the server on the database that `database` names.
struct Server {
    client: reqwest::Client,
    base: String,
    thread: std::thread::JoinHandle<anyhow::Result<()>>,
}

impl Server {
    async fn boot(root: &Path, database: DatabaseSettings) -> Self {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("client");
        let (thread, base, _) = boot::spawn_server_with(
            &client,
            |port| Config {
                port,
                ..Config::test_stub(root)
            },
            move |mut config| {
                config.database = database.clone();
                ferrofin_server::run(config)
            },
        )
        .await;
        Self {
            client,
            base,
            thread,
        }
    }

    /// Sends the request, which has to succeed, and returns its JSON.
    async fn call(&self, request: reqwest::RequestBuilder) -> Value {
        let response = request.send().await.expect("an answer");
        let (url, status) = (response.url().clone(), response.status());
        let text = response.text().await.expect("a body");
        assert!(status.is_success(), "{url}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    async fn get(&self, path: &str) -> Value {
        self.call(self.client.get(format!("{}{path}", self.base)))
            .await
    }

    async fn post(&self, path: &str, authorization: &str, body: Value) -> Value {
        let request = self.client.post(format!("{}{path}", self.base));
        self.call(request.header("Authorization", authorization).json(&body))
            .await
    }

    /// The wizard's steps, without a library.
    async fn finish_wizard(&self) {
        let mut configuration = self.get("/Startup/Configuration").await;
        // A name saved here would stay, and `boot` knows each server by its own.
        configuration["ServerName"] = json!("");
        self.post("/Startup/Configuration", CLIENT, configuration)
            .await;
        self.get("/Startup/User").await;
        let owner = json!({"Name": OWNER.0, "Password": OWNER.1});
        self.post("/Startup/User", CLIENT, owner).await;
        let access = json!({"EnableRemoteAccess": true});
        self.post("/Startup/RemoteAccess", CLIENT, access).await;
        self.post("/Startup/Complete", CLIENT, json!({})).await;
    }

    /// Signs an administrator in and returns the header of the session.
    async fn sign_in(&self, (name, password): (&str, &str)) -> String {
        let login = json!({"Username": name, "Pw": password});
        let session = self.post("/Users/AuthenticateByName", CLIENT, login).await;
        assert_eq!(session["User"]["Policy"]["IsAdministrator"], json!(true));
        let token = session["AccessToken"].as_str().expect("a token");
        format!("{CLIENT}, Token=\"{token}\"")
    }

    async fn stop(self, session: &str) {
        self.post("/System/Shutdown", session, json!({})).await;
        tokio::task::spawn_blocking(move || self.thread.join())
            .await
            .expect("join task")
            .expect("server thread did not panic")
            .expect("run exits cleanly");
    }
}

fn settings_of(database: &PostgresSettings) -> DatabaseSettings {
    DatabaseSettings {
        backend: DatabaseBackend::Postgres,
        host: Some(database.host.clone()),
        port: database.port,
        user: Some(database.user.clone()),
        name: Some(database.name.clone()),
        password: database.password.clone(),
        ..DatabaseSettings::default()
    }
}

/// The markers and records in `FerrofinMeta`.
async fn markers(db: &sql::Pool) -> BTreeMap<String, String> {
    let rows: Vec<(String, String)> = sql::query_as(r#"SELECT "Key", "Value" FROM "FerrofinMeta""#)
        .fetch_all(db)
        .await
        .expect("the markers");
    rows.into_iter().collect()
}

/// The first boot on an empty database, a boot with the wizard still open, the
/// wizard, and the boot after it, where the owner signs in and nothing is left to
/// repair. The markers in `FerrofinMeta` are those of a new SQLite install, so a
/// database copied to SQLite is not repaired there either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_database_is_set_up_and_serves_again() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.create("").await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let start = || Server::boot(tmp.path(), settings_of(&database.settings));
    let server = start().await;
    server.get("/health/ready").await;
    let session = server.sign_in(SEEDED).await;
    server.stop(&session).await;

    let server = start().await;
    server.finish_wizard().await;
    let session = server.sign_in(OWNER).await;
    server.stop(&session).await;
    assert!(
        !Config::test_stub(tmp.path()).database_path().exists(),
        "a server on PostgreSQL made a SQLite file"
    );

    let on_postgres = markers(database.open().await.pool()).await;
    assert_eq!(
        on_postgres
            .get(ferrofin_db::STARTED_KEY)
            .map(String::as_str),
        Some(ferrofin_health::build_version())
    );
    let before = database.table_hashes().await;

    let server = start().await;
    server.get("/health/ready").await;
    // Before the sign-in, which writes to the user's row.
    let after = database.table_hashes().await;
    let session = server.sign_in(OWNER).await;
    server.stop(&session).await;
    let changed: Vec<_> = before
        .iter()
        .filter(|(table, hash)| after.get(*table) != Some(hash))
        .map(|(table, _)| table)
        .collect();
    assert!(changed.is_empty(), "the second boot wrote to {changed:?}");

    let tmp = tempfile::tempdir().expect("tempdir");
    let server = Server::boot(tmp.path(), DatabaseSettings::default()).await;
    server.finish_wizard().await;
    let session = server.sign_in(OWNER).await;
    server.stop(&session).await;
    let file = open_sqlite_file(&Config::test_stub(tmp.path()).database_path()).await;
    let on_sqlite = markers(&file).await;
    assert_eq!(
        on_postgres.keys().collect::<Vec<_>>(),
        on_sqlite.keys().collect::<Vec<_>>()
    );
}

/// What the server of `config` has logged.
fn logged(config: &Config) -> String {
    std::fs::read_dir(config.data_dir.join("log"))
        .expect("the log folder")
        .map(|file| std::fs::read_to_string(file.expect("a file").path()).expect("a log"))
        .collect()
}

/// A user with rights on the schema alone may not create the extension that the index of
/// a search needs: the server starts, says once what to run, and a search answers. Once
/// an administrator ran it, a start makes the index.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_makes_the_index_of_a_search_once_it_may() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.create("").await;
    let role = format!("{}_role", database.settings.name);
    database
        .execute(&format!(
            "CREATE ROLE \"{role}\" LOGIN PASSWORD 'role-password';
             GRANT ALL ON SCHEMA public TO \"{role}\""
        ))
        .await;
    let settings = settings_of(&PostgresSettings {
        user: role.clone(),
        password: Some(Secret::new("role-password")),
        ..database.settings.clone()
    });
    let tmp = tempfile::tempdir().expect("tempdir");
    let config = Config::test_stub(tmp.path());

    let server = Server::boot(tmp.path(), settings.clone()).await;
    let session = server.sign_in(SEEDED).await;
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        while !logged(&config).contains("search works without its index") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the log says that there is no index");
    let search = format!("{}/Items?searchTerm=nothing&recursive=true", server.base);
    let search = server.client.get(search).header("Authorization", &session);
    assert_eq!(server.call(search).await["TotalRecordCount"], json!(0));
    server.stop(&session).await;
    let log = logged(&config);
    let lines: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("pg_trgm"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("INFO") && lines[0].contains("CREATE EXTENSION IF NOT EXISTS pg_trgm"),
        "{lines:?}"
    );

    database.execute("CREATE EXTENSION pg_trgm").await;
    let server = Server::boot(tmp.path(), settings).await;
    let session = server.sign_in(SEEDED).await;
    // It commits before each look, because the build waits for older transactions.
    database
        .execute(
            "DO $$ BEGIN
                 FOR try IN 1..400 LOOP
                     IF EXISTS (SELECT 1 FROM pg_index WHERE indisvalid
                         AND indexrelid = to_regclass('\"FerrofinIX_BaseItems_Search_Trigram\"')) THEN
                         RETURN;
                     END IF;
                     PERFORM pg_sleep(0.05);
                     COMMIT;
                 END LOOP;
                 RAISE 'the start made no index';
             END $$",
        )
        .await;
    server.stop(&session).await;
    database
        .execute(&format!("DROP OWNED BY \"{role}\"; DROP ROLE \"{role}\""))
        .await;
}

/// A wrong password stops the start. Neither the error nor the log, at its most
/// verbose, holds the password or a connection URL, which would hold it too.
#[tokio::test]
async fn a_wrong_password_is_in_no_error_and_no_log_line() {
    const WRONG: &str = "not-the-password";
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        port: boot::free_port(),
        log_level: "trace".to_owned(),
        database: settings_of(&server.settings),
        ..Config::test_stub(tmp.path())
    };
    config.database.password = Some(Secret::new(WRONG));
    let start = Box::pin(ferrofin_server::run(config.clone()));
    let error = tokio::time::timeout(REQUEST_TIMEOUT, start)
        .await
        .expect("a start without its database stops")
        .expect_err("the server refuses the password");
    let error = format!("{error:#}\n{error:?}");
    assert!(error.contains("refused the password"), "{error}");
    let logged = logged(&config);
    assert!(logged.contains("refused the password"), "{logged}");
    for text in [&error, &logged] {
        assert!(!text.contains(WRONG), "{text}");
        assert!(!text.contains("postgres://"), "{text}");
        assert!(!text.contains("postgresql://"), "{text}");
    }
}
