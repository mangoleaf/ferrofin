//! The `ferrofin-server` binary as a person or a service manager runs it, for the
//! tests that need a process of its own: one that can be killed.

#![allow(dead_code)] // Each test binary uses its own subset.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use ferrofin_db::postgres::PostgresSettings;
use ferrofin_db::test_support::postgres::TestServer;
use sqlx::PgConnection;

use super::boot::{STARTUP_DEADLINE, free_port};

/// The binary without the settings of the environment the tests run in.
pub fn ferrofin(data_dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ferrofin-server"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("FERROFIN_") {
            command.env_remove(key);
        }
    }
    command.arg("--data-dir").arg(data_dir).stdin(Stdio::null());
    command
}

/// The binary on `data_dir` and the PostgreSQL database `database` names.
pub fn on_postgres(data_dir: &Path, database: &PostgresSettings) -> Command {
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

/// What `command` wrote and whether it succeeded.
pub fn run(command: &mut Command) -> (bool, String) {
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
pub fn succeed(command: &mut Command) -> String {
    let (success, text) = run(command);
    assert!(success, "{text}");
    text
}

/// Runs `command`, which has to fail.
pub fn fail(command: &mut Command) -> String {
    let (success, text) = run(command);
    assert!(!success, "{text}");
    text
}

/// A child process, killed when a test fails before it ended it.
pub struct Child(pub std::process::Child);

/// The variable that names the port a server listens on.
pub const PORT: &str = "FERROFIN_PORT";

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A server on `data_dir`, once it answers.
pub fn start(data_dir: &Path) -> Child {
    start_on(ferrofin(data_dir), free_port())
}

/// The server `command` starts, listening on `port`, once it answers.
pub fn start_on(mut command: Command, port: u16) -> Child {
    let mut server = Child(
        command
            .args(["--bind", "127.0.0.1"])
            .env(PORT, port.to_string())
            .stdout(Stdio::null())
            .spawn()
            .expect("start ferrofin-server"),
    );
    let deadline = Instant::now() + STARTUP_DEADLINE;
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
pub fn answers(port: u16) -> bool {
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
pub fn stop(mut server: Child) {
    let pid = i32::try_from(server.0.id()).expect("a pid");
    // SAFETY: a signal to the child, which `server` keeps from being reaped.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert!(server.0.wait().expect("wait").success());
}

/// A session on the database `target` names, called nothing.
pub async fn session(target: &PostgresSettings) -> PgConnection {
    TestServer {
        settings: target.clone(),
    }
    .admin()
    .await
}

/// The number `query` returns in `conn`.
pub async fn number(conn: &mut PgConnection, query: &'static str) -> i64 {
    sqlx::query_scalar(query)
        .fetch_one(conn)
        .await
        .expect(query)
}

/// Waits until `query` returns `expected`.
pub async fn until(conn: &mut PgConnection, query: &'static str, expected: i64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while number(conn, query).await != expected {
        assert!(Instant::now() < deadline, "never {expected}: {query}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
