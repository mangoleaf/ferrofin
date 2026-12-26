//! Boots [`ferrofin_server::run`] on a free port for the real-HTTP tests, and
//! the setup those tests share.

#![allow(dead_code)] // Each test binary uses its own subset.

use std::time::Duration;

use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_server::config::{Config, DatabaseBackend, DatabaseSettings};

/// How long a server gets to bind and finish booting: the admin seed hashes a
/// password before the server is ready, so "booting" is seconds of CPU, and a
/// poll budget sized for a quiet laptop is exactly what fails on a loaded
/// runner.
pub const STARTUP_DEADLINE: Duration = Duration::from_mins(2);

/// How many ports a boot tries before giving up: each retry follows a port
/// another test took between the probe and the bind, which is already rare.
pub const BOOT_ATTEMPTS: usize = 5;

/// A port nobody is listening on right now (bind 0, read, release).
///
/// A probe, not a reservation: the listener closes before the server binds, so
/// a test starting at the same moment can be handed the same port.
/// [`spawn_server`] is what makes that survivable.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral")
        .local_addr()
        .expect("local addr")
        .port()
}

/// A server name no other test's server reports.
///
/// Every test server shares an admin user and password, so a sibling that won
/// the race for the port would answer every request happily and the run would
/// only fall over later, somewhere unrelated; the name is how a test tells its
/// own server apart.
pub fn unique_name(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

/// The `ServerName` whoever is listening on `base` reports, if anyone is.
pub async fn server_name_at(client: &reqwest::Client, base: &str) -> Option<String> {
    let body: serde_json::Value = client
        .get(format!("{base}/System/Info/Public"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    body["ServerName"].as_str().map(str::to_owned)
}

/// Whether *this* test's server — not merely *a* server — answers on `base`.
pub async fn is_up(client: &reqwest::Client, base: &str, name: &str) -> bool {
    server_name_at(client, base).await.as_deref() == Some(name)
}

/// `config`, with the settings of the PostgreSQL database that takes the place
/// of its SQLite file when `FERROFIN_TEST_DATABASE_URL` is set: the one
/// `test_support::file_db` opens for the same path. It stays the test's while a
/// server is down.
pub async fn on_test_database(mut config: Config) -> Config {
    if let Some(server) = TestServer::configured() {
        let path = config.database_path();
        std::fs::create_dir_all(path.parent().expect("a file's path")).expect("data folder");
        let database = server.at(&path).await;
        config.database = DatabaseSettings {
            backend: DatabaseBackend::Postgres,
            host: Some(database.host),
            port: database.port,
            user: Some(database.user),
            name: Some(database.name),
            password: database.password,
            ..DatabaseSettings::default()
        };
    }
    config
}

/// [`ferrofin_server::run_reloading`]. When the suite runs on PostgreSQL, every
/// configuration it loads again gets the database of the first one:
/// `config.toml` does not name it, so a restart would go on with SQLite.
pub async fn run_reloading(
    config: Config,
    mut reload: impl FnMut() -> anyhow::Result<Config> + Send,
) -> anyhow::Result<()> {
    let postgres = TestServer::configured().map(|_| config.database.clone());
    ferrofin_server::run_reloading(config, move || {
        let mut config = reload()?;
        if let Some(database) = &postgres {
            config.database = database.clone();
        }
        Ok(config)
    })
    .await
}

/// Start `run` on a free port and wait until this server answers there.
///
/// The config's `server_name` gets a [`unique_name`] suffix, and the returned
/// config carries it. If the port went to somebody else between the probe and
/// the bind, `run` returns an address-in-use error once it reaches the bind;
/// take another port rather than poll one that now belongs to another test.
pub async fn spawn_server(
    client: &reqwest::Client,
    make_config: impl Fn(u16) -> Config,
) -> (std::thread::JoinHandle<anyhow::Result<()>>, String, Config) {
    spawn_server_with(client, make_config, ferrofin_server::run).await
}

/// [`spawn_server`], starting the server with `start` (handed the config)
/// instead of [`ferrofin_server::run`]: a test of
/// [`ferrofin_server::run_reloading`] passes a closure calling
/// [`run_reloading`].
pub async fn spawn_server_with<F>(
    client: &reqwest::Client,
    make_config: impl Fn(u16) -> Config,
    start: impl Fn(Config) -> F + Clone + Send + 'static,
) -> (std::thread::JoinHandle<anyhow::Result<()>>, String, Config)
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    for _ in 0..BOOT_ATTEMPTS {
        let mut config = on_test_database(make_config(free_port())).await;
        config.server_name = unique_name(&config.server_name);
        let base = format!("http://127.0.0.1:{}", config.port);
        let run_config = config.clone();
        let start = start.clone();
        // `run`'s future trips rustc's higher-ranked `Send` inference under
        // `tokio::spawn`; the binary drives it from `main`, so give it its own
        // thread and runtime here too.
        let server = std::thread::spawn(move || {
            tokio::runtime::Runtime::new()
                .expect("server runtime")
                .block_on(start(run_config))
        });
        let deadline = std::time::Instant::now() + STARTUP_DEADLINE;
        let mut lost_the_port = false;
        while std::time::Instant::now() < deadline {
            if is_up(client, &base, &config.server_name).await {
                return (server, base, config);
            }
            if server.is_finished() {
                // Only a lost port is worth another try; any other exit (a
                // refused boot, a panic) is the failure to report.
                let outcome = server.join();
                let port_taken = matches!(&outcome, Ok(Err(error)) if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
                }));
                assert!(port_taken, "the server exited before serving: {outcome:?}");
                lost_the_port = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(lost_the_port, "server never became reachable on {base}");
    }
    panic!("no free port survived long enough to bind");
}

/// Removes every scheduled task's daily and weekly triggers on the server at
/// `base`, keeping its startup and interval ones.
///
/// Those fire at a local time of day (Intro Skipper's analysis at midnight,
/// chapter images at 02:00, trickplay at 03:00), so a run that crosses one
/// gets a task's writes and ffmpeg runs inside whatever it is measuring. The
/// server keeps the change across a restart.
pub async fn drop_wall_clock_triggers(client: &reqwest::Client, base: &str, auth: &str) {
    let tasks: serde_json::Value = client
        .get(format!("{base}/ScheduledTasks"))
        .header("Authorization", auth)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .expect("GET /ScheduledTasks")
        .json()
        .await
        .expect("tasks json");
    for task in tasks.as_array().expect("task list") {
        let triggers = task["Triggers"].as_array().expect("task triggers");
        let kept: Vec<&serde_json::Value> = triggers
            .iter()
            .filter(|t| !matches!(t["Type"].as_str(), Some("DailyTrigger" | "WeeklyTrigger")))
            .collect();
        if kept.len() == triggers.len() {
            continue;
        }
        let id = task["Id"].as_str().expect("task id");
        client
            .post(format!("{base}/ScheduledTasks/{id}/Triggers"))
            .header("Authorization", auth)
            .json(&kept)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .unwrap_or_else(|e| panic!("POST /ScheduledTasks/{id}/Triggers: {e}"));
    }
}
