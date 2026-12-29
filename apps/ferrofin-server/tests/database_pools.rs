//! The database pools the composition root opens from its configuration.

use ferrofin_db::sql;
use ferrofin_server::bootstrap::open_database;
use ferrofin_server::config::Config;

#[path = "support/boot.rs"]
mod boot;

/// The configured statement cache (`db_statement_cache`) reaches the reader
/// and the writer pools: past it, a connection keeps no more prepared
/// statements, however many distinct ones it runs.
#[tokio::test]
async fn the_configured_statement_cache_reaches_both_pools() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config = boot::on_test_database(Config {
        db_pool: Some(1),
        db_statement_cache: Some(120),
        ..Config::test_stub(tmp.path())
    })
    .await;
    let db = open_database(&config).await.expect("database opens");
    for pool in [db.pool(), db.writer()] {
        let mut conn = pool.acquire().await.expect("connection");
        for i in 0..300 {
            sql::query(sql::AssertSqlSafe(format!("SELECT {i}")))
                .execute(&mut conn)
                .await
                .expect("select");
        }
        assert_eq!(conn.cached_statements_size(), 120);
    }
}

/// The configured log limit and lock wait (`db_journal_size_limit_mib`,
/// `db_busy_timeout_secs`) are in force on SQLite's reader and writer pools.
#[tokio::test]
async fn the_configured_sqlite_tuning_reaches_both_pools() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config = Config {
        db_journal_size_limit_mib: 64,
        db_busy_timeout_secs: 7,
        ..Config::test_stub(tmp.path())
    };
    let db = open_database(&config).await.expect("database opens");
    for pool in [db.pool(), db.writer()] {
        for (pragma, in_force) in [("journal_size_limit", 67_108_864), ("busy_timeout", 7_000)] {
            let value: i64 = sql::query_scalar(sql::AssertSqlSafe(format!("PRAGMA {pragma}")))
                .fetch_one(pool)
                .await
                .expect("read the pragma");
            assert_eq!(value, in_force, "{pragma}");
        }
    }
}
