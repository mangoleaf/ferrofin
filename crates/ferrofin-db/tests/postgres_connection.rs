//! Connecting to a PostgreSQL database: what each connection is set to, and what
//! the error says when the database cannot be used. Runs on the server
//! `FERROFIN_TEST_DATABASE_URL` names (`test_support::postgres`).

use ferrofin_db::DbError;
use ferrofin_db::postgres::{PostgresPools, PostgresSettings};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_model::secret::Secret;
use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::{AssertSqlSafe, PgPool, SqlSafeStr as _};

/// What a connection of `pool` has `name` set to.
async fn show(pool: &PgPool, name: &str) -> String {
    sqlx::query_scalar("SELECT current_setting($1)")
        .bind(name)
        .fetch_one(pool)
        .await
        .expect(name)
}

/// The message of the error that opening `settings` ends in.
async fn refusal(settings: &PostgresSettings) -> String {
    let error = PostgresPools::connect(settings, 1, 10)
        .await
        .expect_err("refused");
    assert!(matches!(error, DbError::Postgres { .. }), "{error:?}");
    let message = error.to_string();
    for value in [&settings.user, &settings.name] {
        assert!(!message.contains(value), "{value} is in: {message}");
    }
    let password = settings.password.as_ref().map(Secret::expose);
    assert!(
        password.is_none_or(|password| !message.contains(password)),
        "the password is in: {message}"
    );
    message
}

#[tokio::test]
async fn every_connection_has_ferrofins_session_settings() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let pools = server.migrated().await.connect().await;
    for pool in [&pools.read, &pools.write] {
        assert_eq!(show(pool, "jit").await, "off");
        assert_eq!(show(pool, "synchronous_commit").await, "off");
        assert_eq!(show(pool, "application_name").await, "Ferrofin");
        assert_eq!(show(pool, "transaction_isolation").await, "read committed");
    }
    assert_eq!(show(&pools.read, "lock_timeout").await, "0");
    assert_eq!(show(&pools.write, "lock_timeout").await, "30s");
    assert_eq!(pools.write.options().get_max_connections(), 1);
}

/// A migration's own `SET LOCAL lock_timeout` ends with its transaction.
#[tokio::test]
async fn the_writers_lock_timeout_survives_a_migration() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let pools = server.create("").await.connect().await;
    let sql = "SET LOCAL lock_timeout = '5s';
               CREATE TABLE seen AS SELECT current_setting('lock_timeout') AS value;";
    Migrator::with_migrations(vec![Migration::new(
        1,
        "seen".into(),
        MigrationType::Simple,
        sql.into_sql_str(),
        false,
    )])
    .run(&pools.write)
    .await
    .expect("migrate");
    let seen: String = sqlx::query_scalar("SELECT value FROM seen")
        .fetch_one(&pools.write)
        .await
        .expect("what the migration saw");
    assert_eq!(seen, "5s");
    assert_eq!(show(&pools.write, "lock_timeout").await, "30s");
}

#[tokio::test]
async fn a_server_that_does_not_answer_names_the_host_and_the_port() {
    // Nothing listens on port 1, and `.invalid` never resolves.
    for host in ["127.0.0.1", "ferrofin.invalid"] {
        let message = refusal(&PostgresSettings {
            host: host.to_owned(),
            port: Some(1),
            user: "some-user".to_owned(),
            name: "some-name".to_owned(),
            password: Some(Secret::new("some-password")),
            ssl_mode: None,
            ssl_root_cert: None,
        })
        .await;
        assert!(message.contains("FERROFIN_DATABASE_HOST"), "{message}");
        assert!(message.contains("FERROFIN_DATABASE_PORT"), "{message}");
        assert!(!message.contains(host), "{message}");
    }
}

#[tokio::test]
async fn a_refused_login_names_the_setting() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let wrong_password = refusal(&PostgresSettings {
        password: Some(Secret::new("not-the-password")),
        ..server.settings.clone()
    })
    .await;
    assert!(
        wrong_password.contains("FERROFIN_DATABASE_PASSWORD"),
        "{wrong_password}"
    );
    let no_such_user = refusal(&PostgresSettings {
        user: "ferrofin-nobody".to_owned(),
        ..server.settings.clone()
    })
    .await;
    assert!(
        no_such_user.contains("FERROFIN_DATABASE_USER"),
        "{no_such_user}"
    );
    let no_such_database = refusal(&PostgresSettings {
        name: "ferrofin-nowhere".to_owned(),
        ..server.settings.clone()
    })
    .await;
    assert!(
        no_such_database.contains("FERROFIN_DATABASE_NAME"),
        "{no_such_database}"
    );
}

/// A role that owns nothing may connect to a database, but not create tables
/// in its `public` schema (PostgreSQL 15 took that right away).
#[tokio::test]
async fn a_user_that_may_not_create_tables_is_refused() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let db = server.create("").await;
    let role = format!("{}_guest", db.settings.name);
    let mut admin = server.admin().await;
    let create = format!("CREATE ROLE \"{role}\" LOGIN PASSWORD 'guest-password'");
    sqlx::query(AssertSqlSafe(create))
        .execute(&mut admin)
        .await
        .expect("create the role");
    let message = refusal(&PostgresSettings {
        user: role.clone(),
        password: Some(Secret::new("guest-password")),
        ..db.settings.clone()
    })
    .await;
    assert!(message.contains("may not create tables"), "{message}");
    assert!(message.contains("FERROFIN_DATABASE_USER"), "{message}");
    sqlx::query(AssertSqlSafe(format!("DROP ROLE \"{role}\"")))
        .execute(&mut admin)
        .await
        .expect("drop the role");
}

#[tokio::test]
async fn a_database_that_is_not_utf8_is_refused() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let db = server
        .create("TEMPLATE template0 ENCODING 'SQL_ASCII' LOCALE 'C'")
        .await;
    let message = refusal(&db.settings).await;
    assert!(message.contains("SQL_ASCII"), "{message}");
    assert!(message.contains("FERROFIN_DATABASE_NAME"), "{message}");
}

#[tokio::test]
async fn a_root_certificate_that_is_none_is_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let key = dir.path().join("key.pem");
    std::fs::write(&key, "-----BEGIN PRIVATE KEY-----").expect("write");
    for path in [dir.path().join("missing.pem"), key] {
        let message = refusal(&PostgresSettings {
            host: "127.0.0.1".to_owned(),
            port: Some(1),
            user: "some-user".to_owned(),
            name: "some-name".to_owned(),
            password: None,
            ssl_mode: Some("verify-full"),
            ssl_root_cert: Some(path),
        })
        .await;
        assert!(
            message.contains("FERROFIN_DATABASE_SSL_ROOT_CERT"),
            "{message}"
        );
    }
}

/// Every test's database is its own, though all are copies of one template.
#[tokio::test]
async fn test_databases_are_separate() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let one = server.migrated().await.connect().await;
    let other = server.migrated().await.connect().await;
    sqlx::query("CREATE TABLE only_here (id bigint)")
        .execute(&one.write)
        .await
        .expect("create");
    let found: bool = sqlx::query_scalar("SELECT to_regclass('only_here') IS NOT NULL")
        .fetch_one(&other.read)
        .await
        .expect("look");
    assert!(!found);
}
