//! The bus and the configuration lock against a real PostgreSQL.
//!
//! Gated on `FERROFIN_TEST_DATABASE_URL`, which must name a disposable server
//! (the same variable the rest of the workspace uses): without it every test
//! returns early with a message. Each test owns a migrated database, so they
//! can run in parallel.

use std::time::Duration;

use ferrofin_cluster::config::KeyWrite;
use ferrofin_cluster::messaging::{Bus, DEFAULT_RETENTION_MS, Envelope, Error};
use ferrofin_db::cluster::Listener;
use ferrofin_db::sql;
use ferrofin_db::test_support::postgres::TestServer;

/// A notification is only a wake-up carrying the id: the table is the truth,
/// so a dropped listener loses nothing, and a large body is not limited by
/// `NOTIFY`'s 8000 bytes.
#[tokio::test]
async fn ha_02_bus_survives_a_dropped_listener_and_an_oversized_payload() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db = test.open().await;
    let bus_a = Bus::new(db.clone(), "pod-a");
    let bus_b = Bus::new(db.clone(), "pod-b");
    bus_a.save_cursor("cache", 0).await.expect("cursor");
    bus_b.save_cursor("cache", 0).await.expect("cursor");

    // The notification carries the id only.
    let mut listener = Listener::connect(&db)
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

    // A 64 KiB body arrives intact through the table.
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
    let capped = Bus::new(db.clone(), "pod-c").with_limits(16, DEFAULT_RETENTION_MS);
    let error = capped
        .publish("cache", None, "0123456789abcdefg")
        .await
        .expect_err("over the cap");
    assert!(
        matches!(error, Error::PayloadTooLarge { bytes: 17, max: 16 }),
        "{error}"
    );
    assert_eq!(bus_a.max_id().await.expect("max"), large_id);

    // The listener is dropped; the readers still get the message by polling.
    drop(listener);
    let last = bus_a
        .publish("cache", None, "after")
        .await
        .expect("publish");
    let read = bus_b.read(large_id, &["cache"], 100).await.expect("read");
    assert_eq!(read.iter().map(|m| m.id).collect::<Vec<_>>(), vec![last]);
}

/// Writes a configuration document through the key's transaction.
async fn write_document(write: &mut KeyWrite, document: &str) {
    sql::query(
        r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES ('document', ?1)
           ON CONFLICT ("Key") DO UPDATE SET "Value" = excluded."Value""#,
    )
    .bind(document)
    .execute(write.connection())
    .await
    .expect("write document");
}

/// One key's writes wait for each other, another key's do not, and the final
/// document and version are what the other pod reads.
#[tokio::test]
async fn ha_09_config_writes_serialise_per_key_and_not_across_keys() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let db_c = test.open().await;

    let mut first = KeyWrite::begin(&db_a, "system.xml").await.expect("begin");
    assert_eq!(first.version(), 0);
    write_document(&mut first, "from A").await;

    // The same key waits behind the held row lock, on another server's pool.
    let (acquired, mut waiting) = tokio::sync::oneshot::channel();
    let second_db = db_b.clone();
    let second = tokio::spawn(async move {
        let mut write = KeyWrite::begin(&second_db, "system.xml")
            .await
            .expect("second begin");
        write_document(&mut write, "from B").await;
        acquired.send(write.version()).expect("receiver");
        write.commit(Some("pod-b")).await.expect("second commit")
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut waiting)
            .await
            .is_err(),
        "the same key must wait"
    );

    // A different key is a different row and does not wait.
    let other = tokio::time::timeout(
        Duration::from_secs(5),
        KeyWrite::begin(&db_c, "encoding.xml"),
    )
    .await
    .expect("a different key must not wait")
    .expect("begin");
    other.rollback().await.expect("rollback");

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

    // The other pod reads the final document and version.
    let mut reader = KeyWrite::begin(&db_c, "system.xml").await.expect("read");
    assert_eq!(reader.version(), 2);
    let document: Option<String> =
        sql::query_scalar(r#"SELECT "Value" FROM "FerrofinMeta" WHERE "Key" = 'document'"#)
            .fetch_optional(reader.connection())
            .await
            .expect("read document");
    assert_eq!(document.as_deref(), Some("from B"));
    reader.rollback().await.expect("rollback");

    // And the write published one config invalidation per commit on the bus.
    let bus = Bus::new(db_c.clone(), "pod-reader");
    let messages = bus.read(0, &["config"], 100).await.expect("read bus");
    assert_eq!(messages.len(), 2);
    let envelope = Envelope::parse(&messages[1].payload).expect("envelope");
    assert_eq!(envelope.kind, "invalidate");
    assert_eq!(envelope.body["key"], "system.xml");
    assert_eq!(envelope.body["generation"], 2);
}
