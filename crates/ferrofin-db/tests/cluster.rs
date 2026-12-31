//! The HA coordination SQL (`ferrofin_db::cluster`) and the invalidation sink,
//! on the test database (`test_db()` is SQLite by default, and PostgreSQL when
//! the suite names a server).

use std::sync::Arc;

use ferrofin_db::cluster;
use ferrofin_db::invalidation::{Invalidation, InvalidationSink};
use ferrofin_db::sql;
use ferrofin_db::test_support::test_db;
use ferrofin_db::{Database, dialect};

/// A sink that records what a committed write invalidated, in order.
#[derive(Debug, Default)]
struct RecordedInvalidations {
    events: std::sync::Mutex<Vec<(String, String)>>,
}

impl RecordedInvalidations {
    fn take(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.events.lock().expect("events"))
    }
}

impl InvalidationSink for RecordedInvalidations {
    fn invalidated(&self, invalidation: Invalidation<'_>) {
        self.events
            .lock()
            .expect("events")
            .push((invalidation.cache.to_owned(), invalidation.key.to_owned()));
    }
}

#[tokio::test]
async fn the_database_clock_is_epoch_milliseconds() {
    let db = test_db().await;
    let mut connection = db.pool().acquire().await.expect("acquire");
    let statement = format!("SELECT {} AS \"Now\"", dialect::now_ms());
    let database_now: i64 = sql::query_scalar(sql::AssertSqlSafe(statement))
        .fetch_one(&mut connection)
        .await
        .expect("clock");
    drop(connection);
    let process_now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    assert!(
        (database_now - process_now).abs() < 60_000,
        "database clock {database_now} vs process {process_now}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one linear scenario over the bus SQL
async fn the_bus_is_durable_monotonic_filtered_resumable_and_pruned() {
    let db = test_db().await;

    let mut transaction = db.writer().begin_write().await.expect("begin");
    let first = cluster::publish(
        &mut transaction,
        cluster::BUS_MAX_PAYLOAD_BYTES,
        "cache",
        Some("user:a"),
        r#"{"v":1,"kind":"invalidate"}"#,
        60_000,
    )
    .await
    .expect("publish");
    let second = cluster::publish(
        &mut transaction,
        cluster::BUS_MAX_PAYLOAD_BYTES,
        "session",
        None,
        r#"{"v":1,"kind":"session"}"#,
        60_000,
    )
    .await
    .expect("publish");
    let expired = cluster::publish(
        &mut transaction,
        cluster::BUS_MAX_PAYLOAD_BYTES,
        "cache",
        Some("user:b"),
        "{}",
        0,
    )
    .await
    .expect("publish");
    transaction.commit().await.expect("commit");
    assert!(first < second && second < expired, "ids are monotonic");

    let mut connection = db.pool().acquire().await.expect("acquire");
    let all = cluster::read_since(&mut connection, 0, &[], 100)
        .await
        .expect("read");
    assert_eq!(
        all.iter().map(|message| message.id).collect::<Vec<_>>(),
        vec![first, second],
        "the expired row is not delivered"
    );
    assert_eq!(all[0].topic, "cache");
    assert_eq!(all[0].key.as_deref(), Some("user:a"));
    assert_eq!(all[0].payload, r#"{"v":1,"kind":"invalidate"}"#);
    assert_eq!(all[1].key, None);

    let sessions = cluster::read_since(&mut connection, 0, &["session"], 100)
        .await
        .expect("read topic");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, second);
    let after_first = cluster::read_since(&mut connection, first, &[], 100)
        .await
        .expect("read after");
    assert_eq!(after_first.len(), 1, "the cursor skips what it saw");
    let limited = cluster::read_since(&mut connection, 0, &[], 1)
        .await
        .expect("read limit");
    assert_eq!(limited.len(), 1);
    assert_eq!(
        cluster::max_id(&mut connection).await.expect("max"),
        expired
    );
    assert_eq!(
        cluster::min_id(&mut connection).await.expect("min"),
        Some(first)
    );

    cluster::save_cursor(&mut connection, "pod-a", "cache", first)
        .await
        .expect("save cursor");
    assert_eq!(
        cluster::cursor(&mut connection, "pod-a", "cache")
            .await
            .expect("cursor"),
        Some(first)
    );
    cluster::save_cursor(&mut connection, "pod-a", "cache", second)
        .await
        .expect("save cursor");
    assert_eq!(
        cluster::cursor(&mut connection, "pod-a", "cache")
            .await
            .expect("cursor"),
        Some(second)
    );
    assert_eq!(
        cluster::cursor(&mut connection, "pod-b", "cache")
            .await
            .expect("cursor"),
        None
    );

    drop(connection);
    let mut transaction = db.writer().begin_write().await.expect("begin");
    assert_eq!(cluster::prune(&mut transaction).await.expect("prune"), 1);
    transaction.commit().await.expect("commit");
    let mut connection = db.pool().acquire().await.expect("acquire");
    assert_eq!(cluster::max_id(&mut connection).await.expect("max"), second);
    assert_eq!(
        cluster::pruned_before(&mut connection, "cache")
            .await
            .expect("watermark"),
        expired,
        "cache's watermark is its highest expired id"
    );
    assert_eq!(
        cluster::pruned_before(&mut connection, "session")
            .await
            .expect("watermark"),
        0,
        "session had no expired row"
    );
}

#[tokio::test]
async fn presence_registers_heartbeats_expires_and_sweeps() {
    let db = test_db().await;
    let mut connection = db.writer().acquire().await.expect("acquire");
    cluster::register_instance(
        &mut connection,
        "pod-a",
        Some("alpha"),
        "0.4.1",
        "starting",
        30_000,
    )
    .await
    .expect("register");
    cluster::register_instance(&mut connection, "pod-b", None, "0.4.1", "serving", 30_000)
        .await
        .expect("register");
    let live = cluster::live_instances(&mut connection)
        .await
        .expect("live");
    assert_eq!(live.len(), 2);
    let started = live[0].started_at_ms;
    cluster::heartbeat_instance(&mut connection, "pod-a", "serving", 30_000)
        .await
        .expect("heartbeat");
    let live = cluster::live_instances(&mut connection)
        .await
        .expect("live");
    assert_eq!(live[0].role, "serving");
    assert_eq!(
        live[0].started_at_ms, started,
        "a heartbeat keeps the start"
    );

    sql::query(r#"UPDATE "FerrofinInstances" SET "ExpiresAtMs" = 0 WHERE "Id" = 'pod-b'"#)
        .execute(&mut connection)
        .await
        .expect("expire pod-b");
    let live = cluster::live_instances(&mut connection)
        .await
        .expect("live");
    assert_eq!(live.len(), 1, "the expired pod is invisible");
    assert_eq!(
        cluster::prune_instances(&mut connection)
            .await
            .expect("sweep"),
        1
    );
    assert_eq!(
        cluster::remove_instance(&mut connection, "pod-a")
            .await
            .expect("remove"),
        1
    );
    assert_eq!(
        cluster::live_instances(&mut connection)
            .await
            .expect("live")
            .len(),
        0
    );
}

#[tokio::test]
async fn config_versions_ensure_lock_and_bump() {
    let db = test_db().await;
    let mut transaction = db.writer().begin_write().await.expect("begin");
    cluster::ensure_config_version(&mut transaction, "system.xml")
        .await
        .expect("ensure");
    assert_eq!(
        cluster::lock_config_version(&mut transaction, "system.xml")
            .await
            .expect("lock"),
        0
    );
    assert_eq!(
        cluster::bump_config_version(&mut transaction, "system.xml", Some("pod-a"))
            .await
            .expect("bump"),
        1
    );
    transaction.commit().await.expect("commit");
    let mut connection = db.writer().acquire().await.expect("acquire");
    assert_eq!(
        cluster::bump_config_version(&mut connection, "system.xml", None)
            .await
            .expect("bump"),
        2
    );
}

#[tokio::test]
async fn the_invalidation_sink_hears_committed_writes_until_cleared() {
    let db: Database = test_db().await;
    let sink = Arc::new(RecordedInvalidations::default());
    db.set_invalidation_sink(sink.clone());
    db.invalidate_user_policy("u1");
    db.invalidate_all_user_policies();
    db.invalidate_libraries();
    db.invalidate_live_tv_tuner_hosts();
    assert_eq!(
        sink.take(),
        vec![
            ("rows".to_owned(), "user:u1".to_owned()),
            ("rows".to_owned(), "all".to_owned()),
            ("rows".to_owned(), "libraries".to_owned()),
            ("rows".to_owned(), "tuners".to_owned()),
        ]
    );
    db.clear_invalidation_sink();
    db.invalidate_libraries();
    assert!(
        sink.take().is_empty(),
        "no invalidation after the sink was cleared"
    );
}
