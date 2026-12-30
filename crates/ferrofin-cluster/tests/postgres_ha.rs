//! The bus and the configuration lock against a real PostgreSQL.
//!
//! Gated on `FERROFIN_TEST_DATABASE_URL`, which must name a disposable server
//! (the same variable the rest of the workspace uses): without it every test
//! returns early with a message. Each test owns a migrated database, and uses
//! separate `Database` handles (separate pools) as separate pods, so they can
//! run in parallel.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ferrofin_cluster::config::KeyWrite;
use ferrofin_cluster::messaging::{
    Bus, Consumer, DEFAULT_RETENTION_MS, Envelope, Error, Handler, Watcher,
};
use ferrofin_db::cluster::{self, Listener};
use ferrofin_db::test_support::postgres::TestServer;
use tokio::sync::mpsc;

#[derive(Debug)]
struct Recorder {
    messages: mpsc::UnboundedSender<cluster::BusMessage>,
    flushes: AtomicUsize,
}

#[async_trait::async_trait]
impl Handler for Recorder {
    async fn handle(&self, message: &cluster::BusMessage) -> Result<(), Error> {
        self.messages.send(message.clone()).expect("receiver");
        Ok(())
    }

    async fn flush(&self) -> Result<(), Error> {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn recorder() -> (Arc<Recorder>, mpsc::UnboundedReceiver<cluster::BusMessage>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (
        Arc::new(Recorder {
            messages: sender,
            flushes: AtomicUsize::new(0),
        }),
        receiver,
    )
}

async fn wait_connected(watcher: &Watcher, expected: bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while watcher.connected() != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("watcher did not become connected={expected}"));
}

/// Concurrent publishers on row-locked transactions cannot allocate ids out of
/// commit order: the second waits for the first to commit, and a cold reader
/// never sees the second id before the first.
#[tokio::test]
async fn ha_02_bus_ids_commit_in_order_under_concurrent_publishers() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let db_c = test.open().await;

    let mut tx_a = db_a.begin_key_write().await.expect("tx a");
    let a_id = tx_a
        .publish(
            cluster::BUS_MAX_PAYLOAD_BYTES,
            "cache",
            Some("a"),
            r#"{"v":1}"#,
            60_000,
        )
        .await
        .expect("publish a");
    // The uncommitted id is not visible to a cold reader.
    assert_eq!(
        Bus::new(db_c.clone(), "reader")
            .max_id()
            .await
            .expect("max"),
        0
    );

    let (acquired, mut waiting) = tokio::sync::oneshot::channel();
    let publisher_b = tokio::spawn(async move {
        let mut tx_b = db_b.begin_key_write().await.expect("tx b");
        let id = tx_b
            .publish(
                cluster::BUS_MAX_PAYLOAD_BYTES,
                "cache",
                Some("b"),
                r#"{"v":1}"#,
                60_000,
            )
            .await
            .expect("publish b");
        acquired.send(id).expect("receiver");
        tx_b.commit().await.expect("commit b");
        id
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut waiting)
            .await
            .is_err(),
        "a second publisher must wait for the first to commit"
    );

    tx_a.commit().await.expect("commit a");
    let b_id = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("released")
        .expect("id");
    let committed_b = tokio::time::timeout(Duration::from_secs(5), publisher_b)
        .await
        .expect("task")
        .expect("join");
    assert_eq!(b_id, committed_b);
    assert_eq!(b_id, a_id + 1, "ids follow commit order");

    let bus = Bus::new(db_c, "reader");
    let read = bus.read(0, &["cache"], 10).await.expect("read");
    assert_eq!(
        read.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![a_id, b_id]
    );
}

/// A notification is only a wake-up carrying the id: the table is the truth,
/// so a dropped listener loses nothing, a rollback notifies nobody, and a large
/// body is not limited by `NOTIFY`'s 8000 bytes. The consumer receives through
/// its poll fallback.
#[tokio::test]
async fn ha_02_bus_survives_a_dropped_listener_and_an_oversized_payload() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let bus_a = Bus::new(db_a.clone(), "pod-a");
    let bus_b = Bus::new(db_b.clone(), "pod-b");

    // The notification carries the id only.
    let mut listener = Listener::connect(&db_a)
        .await
        .expect("listener")
        .expect("postgres");
    let id = bus_a
        .publish("cache", Some("k"), r#"{"v":1}"#)
        .await
        .expect("publish");
    let payload = tokio::time::timeout(Duration::from_secs(5), listener.recv())
        .await
        .expect("notification")
        .expect("recv");
    assert_eq!(payload, id.to_string());

    // A rolled-back publish allocates nothing and notifies nobody.
    let mut tx = db_a.begin_key_write().await.expect("tx");
    tx.publish(cluster::BUS_MAX_PAYLOAD_BYTES, "cache", None, "{}", 60_000)
        .await
        .expect("publish in tx");
    tx.rollback().await.expect("rollback");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.recv())
            .await
            .is_err(),
        "a rolled-back publish must not notify"
    );
    assert_eq!(bus_a.max_id().await.expect("max"), id);

    // A 64 KiB body arrives intact through the table on another pod's pool.
    let large = "x".repeat(64 * 1024);
    let large_id = bus_a
        .publish("cache", None, &large)
        .await
        .expect("large publish");
    let read = bus_b.read(0, &["cache"], 100).await.expect("read");
    assert_eq!(
        read.iter()
            .find(|m| m.id == large_id)
            .expect("large")
            .payload,
        large
    );

    // Over the cap is a typed error, and nothing is written.
    let capped = Bus::new(db_a.clone(), "pod-c").with_limits(16, DEFAULT_RETENTION_MS);
    let error = capped
        .publish("cache", None, "0123456789abcdefg")
        .await
        .expect_err("over the cap");
    assert!(
        matches!(error, Error::PayloadTooLarge { bytes: 17, max: 16 }),
        "{error}"
    );
    assert_eq!(bus_a.max_id().await.expect("max"), large_id);

    // The notification listener is dropped; the table still delivers the last
    // message, and a polling consumer on the other pod receives it too.
    drop(listener);
    let last = bus_a
        .publish("cache", None, "after")
        .await
        .expect("publish");
    let read = bus_b.read(large_id, &["cache"], 100).await.expect("read");
    assert_eq!(read.iter().map(|m| m.id).collect::<Vec<_>>(), vec![last]);

    let (recorder, mut messages) = recorder();
    bus_b.save_cursor("poll", 0).await.expect("cursor");
    let consumer = Consumer::new(bus_b.clone(), "poll", recorder.clone())
        .with_poll_interval(Duration::from_millis(20))
        .with_prune_interval(Duration::from_secs(60));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(consumer.run(async move {
        let _ = stopped.await;
    }));
    let polled = bus_a
        .publish("poll", None, "polled")
        .await
        .expect("publish polled");
    let message = tokio::time::timeout(Duration::from_secs(5), messages.recv())
        .await
        .expect("poll delivered")
        .expect("message");
    assert_eq!(message.id, polled);
    stop.send(()).expect("stop");
    task.await.expect("task").expect("run");
}

/// One watcher per pod serves every topic's consumer; a terminated listener
/// reconnects with bounded backoff and wakes consumers again, before the poll
/// interval.
#[tokio::test]
async fn ha_02_shared_watcher_wakes_all_topics_and_reconnects() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let bus_a = Bus::new(db_a.clone(), "pod-a");
    let bus_b = Bus::new(db_b.clone(), "pod-b");
    let watcher = Watcher::new(db_b);
    wait_connected(&watcher, true).await;

    bus_b.save_cursor("cache", 0).await.expect("cursor");
    bus_b.save_cursor("session", 0).await.expect("cursor");
    let (cache_recorder, mut cache_messages) = recorder();
    let (session_recorder, mut session_messages) = recorder();
    let cache_consumer = Consumer::new(bus_b.clone(), "cache", cache_recorder)
        .with_watcher(watcher.clone())
        .with_poll_interval(Duration::from_secs(60))
        .with_prune_interval(Duration::from_secs(60));
    let session_consumer = Consumer::new(bus_b.clone(), "session", session_recorder)
        .with_watcher(watcher.clone())
        .with_poll_interval(Duration::from_secs(60))
        .with_prune_interval(Duration::from_secs(60));
    let stopped = Arc::new(tokio::sync::Notify::new());
    let cache_task = tokio::spawn(cache_consumer.run({
        let stopped = stopped.clone();
        async move {
            stopped.notified().await;
        }
    }));
    let session_task = tokio::spawn(session_consumer.run({
        let stopped = stopped.clone();
        async move {
            stopped.notified().await;
        }
    }));

    let cache_id = bus_a
        .publish("cache", None, "cache-1")
        .await
        .expect("publish cache");
    let session_id = bus_a
        .publish("session", None, "session-1")
        .await
        .expect("publish session");
    let cache_message = tokio::time::timeout(Duration::from_secs(5), cache_messages.recv())
        .await
        .expect("cache notified")
        .expect("cache message");
    let session_message = tokio::time::timeout(Duration::from_secs(5), session_messages.recv())
        .await
        .expect("session notified")
        .expect("session message");
    assert_eq!(cache_message.id, cache_id);
    assert_eq!(session_message.id, session_id);

    // Kill every other backend in this test database: the watcher's LISTEN
    // connection dies and reconnects on its own.
    test.execute(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
         WHERE datname = current_database() AND pid <> pg_backend_pid()",
    )
    .await;
    wait_connected(&watcher, false).await;
    wait_connected(&watcher, true).await;
    // Let the killed test pools notice their dead idle connections (the pools
    // ping an idle connection after one second before reusing it).
    tokio::time::sleep(Duration::from_millis(1100)).await;

    // The kill also broke the first publisher handle's pooled connections; a
    // second attempt (or a fresh pool) reconnects, like any other query.
    let mut reconnected = None;
    for _ in 0..50 {
        match bus_a.publish("cache", None, "cache-2").await {
            Ok(id) => {
                reconnected = Some(id);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    let reconnected = reconnected.expect("publish after listener loss");
    let message = tokio::time::timeout(Duration::from_secs(5), cache_messages.recv())
        .await
        .expect("delivered after reconnect")
        .expect("message");
    assert_eq!(message.id, reconnected);

    stopped.notify_waiters();
    cache_task.await.expect("task").expect("run");
    session_task.await.expect("task").expect("run");
}

/// Different configuration keys write concurrently, even on one pod, while the
/// same key waits; the commits publish config invalidations in order.
#[tokio::test]
async fn ha_09_config_writes_serialise_per_key_and_not_across_keys() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;

    let first = KeyWrite::begin(&db_a, "system.xml").await.expect("begin");
    assert_eq!(first.version(), 0);

    // Another key on the same pod's configuration pool does not wait.
    let other = tokio::time::timeout(
        Duration::from_secs(5),
        KeyWrite::begin(&db_a, "encoding.xml"),
    )
    .await
    .expect("a different key must not wait")
    .expect("begin");
    other.rollback().await.expect("rollback");

    // Nor does an ordinary write on the pod's writer connection.
    tokio::time::timeout(Duration::from_secs(5), db_a.meta_set("probe", "1"))
        .await
        .expect("an unrelated write must not wait")
        .expect("meta write");

    // The same key waits behind the held row lock, on another server's pool.
    let (acquired, mut waiting) = tokio::sync::oneshot::channel();
    let second_db = db_b.clone();
    let second = tokio::spawn(async move {
        let write = KeyWrite::begin(&second_db, "system.xml")
            .await
            .expect("second begin");
        let version = write.version();
        acquired.send(version).expect("receiver");
        write.commit(Some("pod-b")).await.expect("second commit")
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut waiting)
            .await
            .is_err(),
        "the same key must wait"
    );

    // Releasing K lets the waiting write in, in order.
    assert_eq!(first.commit(Some("pod-a")).await.expect("commit"), 1);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("released")
            .expect("version"),
        1
    );
    let second_version = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("task")
        .expect("commit");
    assert_eq!(second_version, 2);

    // A rolled-back write changes no version and publishes nothing.
    let abandoned = KeyWrite::begin(&db_a, "encoding.xml").await.expect("begin");
    assert_eq!(abandoned.version(), 0);
    abandoned.rollback().await.expect("rollback");

    // The two commits published config invalidations in commit order.
    let bus = Bus::new(db_b.clone(), "pod-reader");
    let messages = bus.read(0, &["config"], 100).await.expect("read bus");
    assert_eq!(messages.len(), 2);
    let envelopes: Vec<Envelope> = messages
        .iter()
        .map(|message| Envelope::parse(&message.payload).expect("envelope"))
        .collect();
    assert_eq!(envelopes[0].kind, "invalidate");
    assert_eq!(envelopes[0].body["key"], "system.xml");
    assert_eq!(envelopes[0].body["generation"], 1);
    assert_eq!(envelopes[1].body["generation"], 2);

    // The final version is readable under a fresh lock.
    let reader = KeyWrite::begin(&db_a, "system.xml").await.expect("read");
    assert_eq!(reader.version(), 2);
    reader.rollback().await.expect("rollback");
}

/// A waiting configuration write still sees the committed version when the
/// server's default isolation is stricter than READ COMMITTED.
#[tokio::test]
async fn ha_09_config_writes_use_read_committed_under_a_stricter_default() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let name = test.settings.name.clone();
    test.execute(&format!(
        "ALTER DATABASE \"{name}\" SET default_transaction_isolation TO 'repeatable read'"
    ))
    .await;
    let db_a = test.open().await;
    let db_b = test.open().await;

    let first = KeyWrite::begin(&db_a, "system.xml").await.expect("begin");
    let (seen, mut waiting) = tokio::sync::oneshot::channel();
    let second_db = db_b.clone();
    let second = tokio::spawn(async move {
        let write = KeyWrite::begin(&second_db, "system.xml")
            .await
            .expect("second begin");
        let version = write.version();
        seen.send(version).expect("receiver");
        write.commit(Some("pod-b")).await.expect("second commit")
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut waiting)
            .await
            .is_err(),
        "the same key must wait"
    );
    assert_eq!(first.commit(Some("pod-a")).await.expect("commit"), 1);
    let second_version = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("released")
        .expect("version");
    assert_eq!(second_version, 1, "the waiter saw the committed version");
    let committed = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("task")
        .expect("join");
    assert_eq!(committed, 2);
}
