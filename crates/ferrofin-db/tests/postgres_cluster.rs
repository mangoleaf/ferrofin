//! PostgreSQL-only checks of the HA cluster foundation's connection lifecycle.

use std::time::Duration;

use ferrofin_db::test_support::postgres::TestServer;
use sqlx::postgres::PgConnection;

async fn ferrofin_connections(admin: &mut PgConnection, database: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = $1 AND application_name = 'Ferrofin'",
    )
    .bind(database)
    .fetch_one(&mut *admin)
    .await
    .expect("count Ferrofin connections")
}

/// Closing the handle releases the dedicated configuration and coordination
/// pools too, not only the reader and writer pools.
#[tokio::test]
async fn close_closes_every_pool_including_the_configuration_pool() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let database = test.settings.name.clone();
    let db = test.open().await;
    let transaction = db.begin_key_write().await.expect("begin key write");
    transaction.rollback().await.expect("rollback");
    let transaction = db
        .begin_coordination_write()
        .await
        .expect("begin coordination write");
    transaction.rollback().await.expect("rollback");
    db.can_connect().await.expect("read pool");
    db.meta_set("close_probe", "1").await.expect("writer pool");

    let mut admin = server.admin().await;
    let before = ferrofin_connections(&mut admin, &database).await;
    assert!(
        before >= 4,
        "expected the read, writer, config and coordination pools to hold connections, got {before}"
    );

    db.close().await;
    let mut closed = false;
    for _ in 0..50 {
        if ferrofin_connections(&mut admin, &database).await == 0 {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        closed,
        "a Ferrofin connection was left open after Database::close"
    );
    sqlx::Connection::close(admin).await.expect("close admin");
}
