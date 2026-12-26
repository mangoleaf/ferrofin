//! Connecting to a PostgreSQL database: what each connection is set to, and what
//! the error says when the database cannot be used. Runs on the server
//! `FERROFIN_TEST_DATABASE_URL` names (`test_support::postgres`).

use ferrofin_db::DbError;
use ferrofin_db::postgres::{PostgresPools, PostgresSettings, has_users};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_model::secret::Secret;
use sqlx::migrate::{Migrate as _, Migration, MigrationType, Migrator};
use sqlx::{AssertSqlSafe, Connection as _, PgPool, SqlSafeStr as _};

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

/// What the answer to "does it hold a user" is while a copy fills the database:
/// it waits for the lock the copy holds, then sees what the copy left.
#[tokio::test]
async fn has_users_waits_for_a_copy_that_is_running() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    for (end, held) in [("COMMIT", true), ("ROLLBACK", false)] {
        let database = server.create("").await;
        let pools = database.connect().await;
        let mut copy = pools.write.acquire().await.expect("connection").detach();
        copy.lock().await.expect("the migrations' lock");
        sqlx::raw_sql(r#"BEGIN; CREATE TABLE "Users" AS SELECT 1 AS "Id""#)
            .execute(&mut copy)
            .await
            .expect("a copy half-way");

        let ending = async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks JOIN pg_database d ON d.oid = database
                     WHERE locktype = 'advisory' AND NOT granted
                       AND d.datname = current_database())",
                )
                .fetch_one(&pools.read)
                .await
                .expect("locks");
                if waiting {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            sqlx::raw_sql(end)
                .execute(&mut copy)
                .await
                .expect("the end of the copy");
            copy.close().await.expect("release");
        };
        // Without the wait it answers at once, and `ending` never ends.
        let both = async { tokio::join!(has_users(&database.settings), ending) };
        let (answer, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), both)
            .await
            .expect("it waited for the lock");
        assert_eq!(answer.expect("an answer"), held, "after {end}");
    }
}

/// The tables that no `ANALYZE` was run on; autovacuum's own does not count.
async fn not_analyzed(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT schemaname || '.' || relname FROM pg_stat_user_tables
         WHERE last_analyze IS NULL ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .expect("statistics")
}

/// Statistics are gathered on every table in Ferrofin's schema and on no other. Gathering
/// them waits neither for the one writer nor for a table that autovacuum, or another
/// server's `ANALYZE`, is at work on: that one is skipped.
#[tokio::test]
async fn gathering_statistics_waits_for_nobody() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let db = database.open().await;
    let pools = database.connect().await;
    sqlx::raw_sql("CREATE SCHEMA other; CREATE TABLE other.notes AS SELECT 1 AS n")
        .execute(&pools.write)
        .await
        .expect("another program's table");
    let writing = db.writer().begin_write().await.expect("a write");
    // The lock that ANALYZE and VACUUM take.
    let mut other = pools.read.begin().await.expect("a transaction");
    sqlx::raw_sql(r#"LOCK TABLE "ItemValues" IN SHARE UPDATE EXCLUSIVE MODE"#)
        .execute(&mut *other)
        .await
        .expect("the lock");

    let gathering =
        tokio::time::timeout(std::time::Duration::from_secs(20), db.gather_statistics());
    gathering
        .await
        .expect("it did not wait")
        .expect("statistics");
    let left_out = not_analyzed(&pools.write).await;
    assert_eq!(left_out, ["other.notes", "public.ItemValues"]);

    other.rollback().await.expect("the lock's end");
    db.gather_statistics().await.expect("statistics");
    assert_eq!(not_analyzed(&pools.write).await, ["other.notes"]);
    writing.rollback().await.expect("rollback");
}

/// A table in Ferrofin's schema that its role may not analyze, because it owns neither
/// that table nor the database, is left out with a warning; the others are not.
#[tokio::test]
async fn gathering_statistics_skips_a_table_of_another_role() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let mut database = server.migrated().await;
    let admin = database.connect().await.write;
    let role = format!("{}_owner", database.settings.name);
    // The other table is named so that it comes first in the list.
    let setup = format!(
        r#"CREATE ROLE "{role}" LOGIN PASSWORD 'owner-password';
           GRANT CREATE ON SCHEMA public TO "{role}";
           DO $$ DECLARE t regclass; BEGIN
               FOR t IN SELECT relid FROM pg_stat_user_tables LOOP
                   EXECUTE format('ALTER TABLE %s OWNER TO "{role}"', t);
               END LOOP;
           END $$;
           CREATE TABLE "0" AS SELECT 1 AS n"#
    );
    sqlx::raw_sql(AssertSqlSafe(setup))
        .execute(&admin)
        .await
        .expect("Ferrofin's tables and another");
    database.settings.user.clone_from(&role);
    database.settings.password = Some(Secret::new("owner-password"));
    let db = database.open().await;

    let gathered = db.gather_statistics().await;
    let left_out = not_analyzed(&admin).await;

    db.close().await;
    let cleanup = format!(
        r#"REASSIGN OWNED BY "{role}" TO CURRENT_USER; DROP OWNED BY "{role}"; DROP ROLE "{role}""#
    );
    sqlx::raw_sql(AssertSqlSafe(cleanup))
        .execute(&admin)
        .await
        .expect("drop the role");
    gathered.expect("statistics");
    assert_eq!(left_out, ["public.0"]);
}

/// The maintenance task's work: every table of Ferrofin's own is vacuumed and
/// analyzed, one after the other, and a table that something else keeps in the
/// database is left alone. It does not wait for the one writer. A table that
/// cannot be done fails it. Before the library holds an item that is no folder,
/// nothing is done: the plans PostgreSQL makes for empty tables slow the first scan
/// down.
#[tokio::test]
async fn optimize_vacuums_ferrofins_tables_and_no_other() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let db = database.open().await;
    let pools = database.connect().await;
    sqlx::raw_sql("CREATE SCHEMA other; CREATE TABLE other.notes AS SELECT 1 AS n")
        .execute(&pools.write)
        .await
        .expect("another program's table");
    let add = async |id: &str, folder: bool| {
        sqlx::query(
            r#"INSERT INTO "BaseItems" ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked",
                   "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
               VALUES ($1, 'A type', $2, false, false, false, false, false, false)"#,
        )
        .bind(id)
        .bind(folder)
        .execute(&pools.write)
        .await
        .expect("an item");
    };
    add("a folder", true).await;
    db.optimize(|_| panic!("a table was vacuumed"))
        .await
        .expect("nothing to do");
    add("a film", false).await;
    let writing = db.writer().begin_write().await.expect("a write");

    let seen = std::sync::Mutex::new(Vec::new());
    db.optimize(|percent| seen.lock().expect("progress").push(percent))
        .await
        .expect("optimize");

    writing.rollback().await.expect("rollback");
    let tables: Vec<(String, bool)> = sqlx::query_as(
        "SELECT schemaname::text, last_vacuum IS NOT NULL AND last_analyze IS NOT NULL
         FROM pg_stat_user_tables",
    )
    .fetch_all(&pools.read)
    .await
    .expect("statistics");
    let (ours, others): (Vec<_>, Vec<_>) = tables
        .into_iter()
        .partition(|(schema, _)| schema == "public");
    assert!(ours.iter().all(|(_, done)| *done), "{ours:?}");
    assert_eq!(others, [("other".to_owned(), false)]);
    let seen = seen.into_inner().expect("progress");
    assert_eq!(seen.len(), ours.len());
    assert!(seen.is_sorted(), "{seen:?}");
    assert_eq!(seen.last(), Some(&100.0));

    // ANALYZE computes the expression of an index, which fails from here on.
    sqlx::raw_sql(
        r#"CREATE FUNCTION breaks(key text) RETURNS text IMMUTABLE LANGUAGE sql AS 'SELECT key';
           CREATE INDEX ON "FerrofinMeta" (breaks("Key"));
           CREATE OR REPLACE FUNCTION breaks(key text) RETURNS text IMMUTABLE LANGUAGE plpgsql
           AS $$ BEGIN RAISE EXCEPTION 'broken'; END $$"#,
    )
    .execute(&pools.write)
    .await
    .expect("an index that breaks");
    let error = db.optimize(|_| ()).await.expect_err("it fails");
    assert!(error.to_string().contains("broken"), "{error}");
}
