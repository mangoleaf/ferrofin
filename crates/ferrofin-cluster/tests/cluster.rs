//! The cluster runtime over `ferrofin-db`: the bus, presence and the per-key
//! configuration write on the test database (`test_db()` is SQLite by default,
//! and PostgreSQL when the suite names a server).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ferrofin_cluster::cache::Generation;
use ferrofin_cluster::config::KeyWrite;
use ferrofin_cluster::messaging::{Bus, Consumer, DEFAULT_RETENTION_MS, Error, Handler, publish};
use ferrofin_cluster::presence::{InstanceIdentity, InstanceRegistry, InstanceRole};
use ferrofin_db::Database;
use ferrofin_db::cluster::BusMessage;
use ferrofin_db::invalidation::{Invalidation, InvalidationSink};
use ferrofin_db::sql;
use ferrofin_db::test_support::test_db;
use tokio::sync::mpsc;

async fn set_expired_message(db: &Database, id: i64) {
    let mut connection = db.writer().acquire().await.expect("acquire");
    sql::query(r#"UPDATE "FerrofinBusMessages" SET "ExpiresAtMs" = 0 WHERE "Id" = ?1"#)
        .bind(id)
        .execute(&mut connection)
        .await
        .expect("expire");
}

#[tokio::test]
async fn an_oversized_payload_is_a_typed_error_and_writes_nothing() {
    let db = test_db().await;
    let bus = Bus::new(db, "pod-a").with_limits(16, DEFAULT_RETENTION_MS);
    let error = bus
        .publish("cache", None, "0123456789abcdefg")
        .await
        .expect_err("over the cap");
    assert!(
        matches!(error, Error::PayloadTooLarge { bytes: 17, max: 16 }),
        "{error}"
    );
    assert_eq!(bus.max_id().await.expect("max"), 0, "nothing was written");
    bus.publish("cache", None, "0123456789abcdef")
        .await
        .expect("at the cap");
    assert_eq!(bus.max_id().await.expect("max"), 1);
}

#[tokio::test]
async fn messages_are_durable_filtered_and_pruned() {
    let db = test_db().await;
    let bus = Bus::new(db.clone(), "pod-a");
    let first = bus
        .publish("cache", Some("user:a"), "{}")
        .await
        .expect("publish");
    let second = bus.publish("session", None, "{}").await.expect("publish");
    let expired = bus.publish("cache", None, "{}").await.expect("publish");
    set_expired_message(&db, expired).await;

    let all = bus.read(0, &[], 100).await.expect("read");
    assert_eq!(
        all.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![first, second]
    );
    assert_eq!(all[0].key.as_deref(), Some("user:a"));
    let sessions = bus.read(0, &["session"], 100).await.expect("read");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, second);
    assert_eq!(bus.read(first, &[], 1).await.expect("read").len(), 1);
    assert_eq!(bus.min_id().await.expect("min"), Some(first));

    bus.save_cursor("cache", first).await.expect("cursor");
    assert_eq!(bus.cursor("cache").await.expect("cursor"), Some(first));
    bus.save_cursor("cache", second).await.expect("cursor");
    assert_eq!(bus.cursor("cache").await.expect("cursor"), Some(second));
    assert_eq!(bus.cursor("session").await.expect("cursor"), None);

    assert_eq!(bus.prune().await.expect("prune"), 1);
    assert_eq!(bus.max_id().await.expect("max"), second);
    assert_eq!(bus.min_id().await.expect("min"), Some(first));
}

#[tokio::test]
async fn publish_through_a_transaction_rolls_back_with_it() {
    let db = test_db().await;
    let mut transaction = db.writer().begin_write().await.expect("begin");
    publish(&mut transaction, "cache", None, "{}", DEFAULT_RETENTION_MS)
        .await
        .expect("publish");
    transaction.rollback().await.expect("rollback");
    let bus = Bus::new(db, "pod-a");
    assert_eq!(bus.max_id().await.expect("max"), 0);
}

#[derive(Debug)]
struct Recorder {
    messages: mpsc::UnboundedSender<BusMessage>,
    flushes: AtomicUsize,
}

#[async_trait::async_trait]
impl Handler for Recorder {
    async fn handle(&self, message: &BusMessage) -> Result<(), Error> {
        self.messages.send(message.clone()).expect("receiver");
        Ok(())
    }

    async fn flush(&self) -> Result<(), Error> {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn a_consumer_resumes_from_its_cursor_and_flushes_a_backlog() {
    let db = test_db().await;
    let bus = Bus::new(db.clone(), "pod-a");
    let gone = bus.publish("cache", None, "{}").await.expect("publish");
    let kept = bus
        .publish("cache", None, "{\"kept\":true}")
        .await
        .expect("publish");
    // Retention already removed the first message: the cursor is behind it.
    set_expired_message(&db, gone).await;
    assert_eq!(bus.prune().await.expect("prune"), 1);
    bus.save_cursor("cache", 0).await.expect("cursor");

    let (sender, mut receiver) = mpsc::unbounded_channel();
    let recorder = Arc::new(Recorder {
        messages: sender,
        flushes: AtomicUsize::new(0),
    });
    let consumer =
        Consumer::new(bus, "cache", recorder.clone()).with_poll_interval(Duration::from_millis(10));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(consumer.run(async move {
        let _ = stopped.await;
    }));

    let message = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("delivered")
        .expect("a message");
    assert_eq!(message.id, kept);
    assert_eq!(message.payload, "{\"kept\":true}");
    assert_eq!(
        recorder.flushes.load(Ordering::SeqCst),
        1,
        "the backlog flushed"
    );
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}

#[tokio::test]
async fn a_cold_consumer_starts_at_the_head() {
    let db = test_db().await;
    let bus = Bus::new(db, "pod-a");
    bus.publish("cache", None, "{}").await.expect("publish");
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let recorder = Arc::new(Recorder {
        messages: sender,
        flushes: AtomicUsize::new(0),
    });
    let consumer =
        Consumer::new(bus.clone(), "cache", recorder).with_poll_interval(Duration::from_millis(10));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(consumer.run(async move {
        let _ = stopped.await;
    }));
    // The cold start saved the head as the cursor before reading.
    let cursor = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(cursor) = bus.cursor("cache").await.expect("cursor") {
                break cursor;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cursor saved");
    assert_eq!(cursor, 1);
    let fresh = bus.publish("cache", None, "{}").await.expect("publish");
    let message = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("delivered")
        .expect("a message");
    assert_eq!(message.id, fresh, "history was not replayed");
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}

#[tokio::test]
async fn presence_is_a_row_that_expires_on_the_database_clock() {
    let db = test_db().await;
    let registry = InstanceRegistry::new(
        db.clone(),
        InstanceIdentity {
            id: "pod-a".to_owned(),
            pod_name: Some("alpha".to_owned()),
            version: "0.4.1".to_owned(),
        },
    );
    assert_eq!(registry.role(), InstanceRole::Starting);
    registry.register().await.expect("register");
    registry.set_role(InstanceRole::Serving);
    assert_eq!(registry.heartbeat().await.expect("heartbeat"), 1);

    let live = registry.live().await.expect("live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].id, "pod-a");
    assert_eq!(live[0].pod_name.as_deref(), Some("alpha"));
    assert_eq!(live[0].role, "serving");
    let started = live[0].started_at_ms;

    // A heartbeat keeps the start and refreshes the deadline.
    registry.heartbeat().await.expect("heartbeat");
    let live = registry.live().await.expect("live");
    assert_eq!(live[0].started_at_ms, started);

    // Expiry is a column, so a test injects it instead of sleeping.
    let mut connection = db.writer().acquire().await.expect("acquire");
    sql::query(r#"UPDATE "FerrofinInstances" SET "ExpiresAtMs" = 0"#)
        .execute(&mut connection)
        .await
        .expect("expire");
    drop(connection);
    assert!(
        registry.live().await.expect("live").is_empty(),
        "the expired row is invisible"
    );
    assert_eq!(registry.prune().await.expect("prune"), 1);

    // Deregister removes a clean shutdown's row.
    registry.register().await.expect("register");
    assert_eq!(registry.deregister().await.expect("deregister"), 1);
    assert!(
        registry.live().await.expect("live").is_empty(),
        "the expired row is invisible"
    );
    // A TTL is milliseconds.
    let short = InstanceRegistry::new(
        db,
        InstanceIdentity {
            id: "pod-b".to_owned(),
            pod_name: None,
            version: "0.4.1".to_owned(),
        },
    )
    .with_ttl(Duration::from_millis(1));
    short.register().await.expect("register");
    short.deregister().await.expect("deregister");
}

/// DT-10/DT-04: the capabilities probe result is stored once in the pod's
/// presence row and a heartbeat keeps it; placement reads the same row.
#[tokio::test]
async fn capabilities_are_recorded_once_and_survive_heartbeats() {
    let db = test_db().await;
    let registry = InstanceRegistry::new(
        db,
        InstanceIdentity {
            id: "pod-qsv".to_owned(),
            pod_name: None,
            version: "0.4.1".to_owned(),
        },
    )
    .with_capabilities(
        r#"{"encoders":["h264_qsv","hevc_qsv"],"hwaccels":["qsv"],"max_jobs":3,"max_hw_jobs":1}"#
            .to_owned(),
        3,
        1,
    );
    registry.register().await.expect("register");
    registry.set_role(InstanceRole::Serving);
    registry.heartbeat().await.expect("heartbeat");

    let live = registry.live().await.expect("live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].max_jobs, 3);
    assert_eq!(live[0].max_hw_jobs, 1);
    assert!(
        live[0].capabilities.contains("hevc_qsv"),
        "the probe's set is the row's: {}",
        live[0].capabilities
    );
}

#[tokio::test]
async fn a_heartbeat_loop_runs_until_shutdown() {
    let db = test_db().await;
    let registry = InstanceRegistry::new(
        db,
        InstanceIdentity {
            id: "pod-a".to_owned(),
            pod_name: None,
            version: "0.4.1".to_owned(),
        },
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        registry
            .run_heartbeat(Duration::from_millis(5), async move {
                let _ = stopped.await;
            })
            .await
    });
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}

#[tokio::test]
async fn a_key_write_holds_its_key_until_it_commits() {
    let db = test_db().await;
    let first = KeyWrite::begin(&db, "system.xml").await.expect("begin");
    assert_eq!(first.version(), 0);
    let (acquired, mut waiting) = tokio::sync::oneshot::channel();
    let waiter_db = db.clone();
    let waiter = tokio::spawn(async move {
        let write = KeyWrite::begin(&waiter_db, "system.xml")
            .await
            .expect("second begin");
        let version = write.version();
        acquired.send(version).expect("receiver");
        write.rollback().await.expect("rollback");
    });
    // The second write cannot pass the held transaction; the timeout is
    // what proves it waited.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut waiting)
            .await
            .is_err(),
        "the key was not held"
    );
    assert_eq!(first.commit(None).await.expect("commit"), 1);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("released")
            .expect("version"),
        1
    );
    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("waiter")
        .expect("task");
}

#[tokio::test]
async fn an_expired_middle_row_flushes_before_the_next_message() {
    let db = test_db().await;
    let bus = Bus::new(db.clone(), "pod-a");
    let first = bus.publish("cache", None, "one").await.expect("publish");
    let expired = bus.publish("cache", None, "two").await.expect("publish");
    let third = bus.publish("cache", None, "three").await.expect("publish");
    let mut connection = db.writer().acquire().await.expect("acquire");
    sql::query(r#"UPDATE "FerrofinBusMessages" SET "ExpiresAtMs" = 0 WHERE "Id" = ?1"#)
        .bind(expired)
        .execute(&mut connection)
        .await
        .expect("expire");
    drop(connection);
    bus.save_cursor("cache", 0).await.expect("cursor");

    let (sender, mut receiver) = mpsc::unbounded_channel();
    let recorder = Arc::new(Recorder {
        messages: sender,
        flushes: AtomicUsize::new(0),
    });
    let consumer = Consumer::new(bus.clone(), "cache", recorder.clone())
        .with_poll_interval(Duration::from_millis(10))
        .with_prune_interval(Duration::from_secs(60));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(consumer.run(async move {
        let _ = stopped.await;
    }));

    let one = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("first delivered")
        .expect("message");
    let three = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("third delivered")
        .expect("message");
    assert_eq!((one.id, one.payload.as_str()), (first, "one"));
    assert_eq!((three.id, three.payload.as_str()), (third, "three"));
    assert!(
        recorder.flushes.load(Ordering::SeqCst) >= 1,
        "the expired middle row flushed the caches"
    );
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}

#[tokio::test]
async fn a_topic_behind_pruned_rows_flushes_even_with_other_topic_rows() {
    let db = test_db().await;
    let bus = Bus::new(db.clone(), "pod-a");
    // An old live row of another topic keeps the global minimum low.
    let _session = bus
        .publish("session", None, "session-live")
        .await
        .expect("publish session");
    let expired = bus
        .publish("cache", None, "cache-expired")
        .await
        .expect("publish cache");
    let mut connection = db.writer().acquire().await.expect("acquire");
    sql::query(r#"UPDATE "FerrofinBusMessages" SET "ExpiresAtMs" = 0 WHERE "Id" = ?1"#)
        .bind(expired)
        .execute(&mut connection)
        .await
        .expect("expire");
    drop(connection);
    assert_eq!(bus.prune().await.expect("prune"), 1);
    bus.save_cursor("cache", 0).await.expect("cursor");

    let (sender, _receiver) = mpsc::unbounded_channel();
    let recorder = Arc::new(Recorder {
        messages: sender,
        flushes: AtomicUsize::new(0),
    });
    let consumer = Consumer::new(bus.clone(), "cache", recorder.clone())
        .with_poll_interval(Duration::from_millis(10))
        .with_prune_interval(Duration::from_secs(60));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(consumer.run(async move {
        let _ = stopped.await;
    }));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if bus.cursor("cache").await.expect("cursor") == Some(expired) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cursor advanced to the topic watermark");
    assert_eq!(
        recorder.flushes.load(Ordering::SeqCst),
        1,
        "the pruned topic gap flushed"
    );
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}

#[tokio::test]
async fn pruned_rows_on_an_empty_bus_still_flush() {
    let db = test_db().await;
    let bus = Bus::new(db.clone(), "pod-a");
    let expired = bus.publish("cache", None, "gone").await.expect("publish");
    let mut connection = db.writer().acquire().await.expect("acquire");
    sql::query(r#"UPDATE "FerrofinBusMessages" SET "ExpiresAtMs" = 0 WHERE "Id" = ?1"#)
        .bind(expired)
        .execute(&mut connection)
        .await
        .expect("expire");
    drop(connection);
    assert_eq!(bus.prune().await.expect("prune"), 1);
    assert_eq!(bus.max_id().await.expect("max"), 0, "the bus is empty");
    bus.save_cursor("cache", 0).await.expect("cursor");

    let (sender, _receiver) = mpsc::unbounded_channel();
    let recorder = Arc::new(Recorder {
        messages: sender,
        flushes: AtomicUsize::new(0),
    });
    let consumer = Consumer::new(bus.clone(), "cache", recorder.clone())
        .with_poll_interval(Duration::from_millis(10))
        .with_prune_interval(Duration::from_secs(60));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(consumer.run(async move {
        let _ = stopped.await;
    }));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if bus.cursor("cache").await.expect("cursor") == Some(expired) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cursor advanced to the watermark");
    assert_eq!(recorder.flushes.load(Ordering::SeqCst), 1);
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}

#[tokio::test]
async fn a_cold_consumer_after_a_pruned_backlog_flushes_nothing() {
    let db = test_db().await;
    let bus = Bus::new(db.clone(), "pod-a");
    let expired = bus.publish("cache", None, "old").await.expect("publish");
    let mut connection = db.writer().acquire().await.expect("acquire");
    sql::query(r#"UPDATE "FerrofinBusMessages" SET "ExpiresAtMs" = 0 WHERE "Id" = ?1"#)
        .bind(expired)
        .execute(&mut connection)
        .await
        .expect("expire");
    drop(connection);
    assert_eq!(bus.prune().await.expect("prune"), 1);

    let (sender, mut receiver) = mpsc::unbounded_channel();
    let recorder = Arc::new(Recorder {
        messages: sender,
        flushes: AtomicUsize::new(0),
    });
    let consumer = Consumer::new(bus.clone(), "cache", recorder.clone())
        .with_poll_interval(Duration::from_millis(10))
        .with_prune_interval(Duration::from_secs(60));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(consumer.run(async move {
        let _ = stopped.await;
    }));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if bus.cursor("cache").await.expect("cursor") == Some(expired) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cold start saved the head");
    let fresh = bus.publish("cache", None, "new").await.expect("publish");
    let message = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("delivered")
        .expect("message");
    assert_eq!(message.id, fresh);
    assert_eq!(
        recorder.flushes.load(Ordering::SeqCst),
        0,
        "a cold pod has no warm caches to flush"
    );
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}

#[tokio::test]
async fn invalid_bus_limits_are_typed_errors() {
    let db = test_db().await;
    let bus = Bus::new(db.clone(), "pod-a").with_limits(0, 60_000);
    let error = bus.publish("cache", None, "").await.expect_err("zero cap");
    assert!(matches!(error, Error::InvalidLimit(_)), "{error}");
    let bus = Bus::new(db, "pod-a").with_limits(16, -1);
    let error = bus
        .publish("cache", None, "")
        .await
        .expect_err("negative retention");
    assert!(matches!(error, Error::InvalidLimit(_)), "{error}");
    let bus = Bus::new(test_db().await, "pod-a");
    let error = bus.read(0, &[], 0).await.expect_err("zero limit");
    assert!(matches!(error, Error::Database(_)), "{error}");
}

#[derive(Debug)]
struct GenerationSink {
    generation: Arc<Generation>,
}

impl InvalidationSink for GenerationSink {
    fn invalidated(&self, _invalidation: Invalidation<'_>) {
        self.generation.bump();
    }
}

#[tokio::test]
async fn ha_18_an_invalidation_sink_bumps_the_cache_generation() {
    let db = test_db().await;
    let generation = Arc::new(Generation::new());
    let read_at = generation.current();
    assert!(generation.is_current(read_at));
    db.set_invalidation_sink(Arc::new(GenerationSink {
        generation: Arc::clone(&generation),
    }));
    db.invalidate_libraries();
    assert!(
        !generation.is_current(read_at),
        "the committed invalidation bumped the generation and made the entry a miss"
    );
    db.clear_invalidation_sink();
}

#[tokio::test]
async fn ha_15_presence_expiry_is_compared_on_the_database_clock() {
    let db = test_db().await;
    let registry = InstanceRegistry::new(
        db.clone(),
        InstanceIdentity {
            id: "pod-a".to_owned(),
            pod_name: None,
            version: "0.4.1".to_owned(),
        },
    );
    registry.register().await.expect("register");
    assert_eq!(registry.live().await.expect("live").len(), 1);
    let mut connection = db.writer().acquire().await.expect("acquire");
    sql::query(r#"UPDATE "FerrofinInstances" SET "ExpiresAtMs" = ferrofin_now_ms() - 1"#)
        .execute(&mut connection)
        .await
        .expect("expire by the database clock");
    drop(connection);
    assert!(
        registry.live().await.expect("live").is_empty(),
        "the row expired before the database clock"
    );
    assert_eq!(registry.prune().await.expect("prune"), 1);
}

#[tokio::test]
async fn a_watermark_does_not_skip_a_surviving_live_row_below_it() {
    let db = test_db().await;
    let bus = Bus::new(db.clone(), "pod-a");
    let live = bus
        .publish("cache", None, "live-low")
        .await
        .expect("live publish");
    let expired_a = bus
        .publish("cache", None, "expired-two")
        .await
        .expect("publish expired");
    let expired_b = bus
        .publish("cache", None, "expired-three")
        .await
        .expect("publish expired");
    set_expired_message(&db, expired_a).await;
    set_expired_message(&db, expired_b).await;
    assert_eq!(bus.prune().await.expect("prune"), 2);
    assert_eq!(
        bus.pruned_before("cache").await.expect("watermark"),
        expired_b,
        "the watermark covers every pruned row"
    );
    bus.save_cursor("cache", 0).await.expect("cursor");

    let (sender, mut receiver) = mpsc::unbounded_channel();
    let recorder = Arc::new(Recorder {
        messages: sender,
        flushes: AtomicUsize::new(0),
    });
    let consumer = Consumer::new(bus.clone(), "cache", recorder.clone())
        .with_poll_interval(Duration::from_millis(10))
        .with_prune_interval(Duration::from_secs(60));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(consumer.run(async move {
        let _ = stopped.await;
    }));

    let message = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("live row delivered")
        .expect("message");
    assert_eq!(
        (message.id, message.payload.as_str()),
        (live, "live-low"),
        "a surviving live row under the watermark is still handled"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if bus.cursor("cache").await.expect("cursor") == Some(expired_b) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cursor moved onto the watermark after the live row");
    assert!(recorder.flushes.load(Ordering::SeqCst) >= 1);

    let later = bus.publish("cache", None, "after").await.expect("publish");
    let message = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("later row delivered")
        .expect("message");
    assert_eq!(message.id, later);
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}
