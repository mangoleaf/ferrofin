//! The HA coordination tables' SQL: pod presence, the cross-pod bus and the
//! per-key configuration lock.
//!
//! The tables are created by migrations `0066_cluster_bus.sql` and
//! `0067_bus_retention.sql`; the cluster runtime that drives them lives in
//! `ferrofin-cluster` (`docs/investigations/postgres-ha-state-design.md`,
//! sections 3, 4.1, 4.4, 4.11). Every statement goes through [`crate::sql`], so
//! the same text runs on SQLite and PostgreSQL, and every time value is the
//! database clock ([`crate::dialect::now_ms`]), never a process clock: a
//! deadline written by one pod is valid on every pod.
//!
//! On SQLite the tables exist and the functions work, but the cluster runtime is
//! not started; the single process keeps its in-process behaviour.

use crate::dialect::now_ms_sql;
use crate::sql::{self, Backend, Conn, Pool, Tx};
use crate::{Database, DbError, Result};

/// The PostgreSQL notification channel the bus wakes its listeners on. The
/// notification carries only a message id; the payload is the table row
/// (section 3.1 of the design), so the 8000-byte `NOTIFY` limit never applies.
pub const BUS_CHANNEL: &str = "ferrofin_bus";

/// The transaction-scoped advisory lock every publisher takes on PostgreSQL
/// before allocating a bus id, and holds until its commit.
///
/// PostgreSQL assigns identity values before commit, so without this two
/// transactions could commit in the opposite order of their ids and a consumer
/// advancing its cursor would skip the lower id forever. The lock is narrower
/// than the database-wide writer lock: it covers only the id allocation and
/// commit of a publish, not the work before it.
const BUS_PUBLISH_LOCK_ID: i64 = 0x4645_5252_4F42_5553;

/// The default cap on one bus payload: a body over it is refused and the
/// caller publishes a "changed" hint instead.
pub const BUS_MAX_PAYLOAD_BYTES: usize = 256 * 1024;

/// The default retention of a bus message, in milliseconds.
pub const BUS_DEFAULT_RETENTION_MS: i64 = 60 * 60 * 1000;

/// One row of `FerrofinBusMessages`.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct BusMessage {
    /// The monotonic id, also the notification's payload.
    pub id: i64,
    /// The routing topic (`session`, `syncplay`, `cache`, `config`, …).
    pub topic: String,
    /// The address inside the topic (a session id, a group id, a cache key).
    pub key: Option<String>,
    /// The message body, JSON.
    pub payload: String,
    /// When it was written, in database milliseconds.
    pub created_at_ms: i64,
    /// When it stops being delivered, in database milliseconds.
    pub expires_at_ms: i64,
}

/// One row after a consumer's cursor, with whether it had already expired when
/// read. Consumers use it to notice an expired event even before retention
/// deletes it, and flush rather than silently skip it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct PendingMessage {
    /// The monotonic id.
    pub id: i64,
    /// The routing topic.
    pub topic: String,
    /// The address inside the topic.
    pub key: Option<String>,
    /// The message body, JSON.
    pub payload: String,
    /// When it was written, in database milliseconds.
    pub created_at_ms: i64,
    /// When it stops being delivered, in database milliseconds.
    pub expires_at_ms: i64,
    /// Whether the row had expired at read time.
    pub expired: bool,
}

impl PendingMessage {
    /// Whether the row had already expired when read.
    #[must_use]
    pub fn is_expired(&self) -> bool {
        self.expired
    }

    /// The message without the expiry flag.
    #[must_use]
    pub fn into_message(self) -> BusMessage {
        BusMessage {
            id: self.id,
            topic: self.topic,
            key: self.key,
            payload: self.payload,
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
        }
    }
}

/// One row of `FerrofinInstances`: a pod's presence, not ownership (leases
/// decide that).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct InstanceRow {
    /// The random id minted per process.
    pub id: String,
    /// `HOSTNAME`, when set.
    pub pod_name: Option<String>,
    /// The service version.
    pub version: String,
    /// `starting`, `serving` or `draining`.
    pub role: String,
    /// When the process registered, in database milliseconds.
    pub started_at_ms: i64,
    /// Its last heartbeat, in database milliseconds.
    pub heartbeat_at_ms: i64,
    /// When it is presumed gone, in database milliseconds.
    pub expires_at_ms: i64,
}

/// A wake-up listener on PostgreSQL's bus channel, held on a connection of its
/// own so the notification is delivered as soon as a publisher commits.
///
/// On SQLite there is no `LISTEN`, and [`Listener::connect`] returns `None`.
#[derive(Debug)]
pub struct Listener {
    inner: sqlx::postgres::PgListener,
}

impl Listener {
    /// Opens a listener on the bus channel for the database `db` is.
    ///
    /// # Errors
    /// A database error when the listener cannot connect or listen.
    pub async fn connect(db: &Database) -> Result<Option<Self>> {
        let (Pool::Postgres(pool) | Pool::PostgresWriter(pool)) = db.pool() else {
            return Ok(None);
        };
        let mut inner = sqlx::postgres::PgListener::connect_with(pool).await?;
        inner.listen(BUS_CHANNEL).await?;
        Ok(Some(Self { inner }))
    }

    /// Waits for the next notification and returns its payload (a message id).
    ///
    /// # Errors
    /// A database error when the listener connection fails.
    pub async fn recv(&mut self) -> Result<String> {
        let notification = self.inner.recv().await?;
        Ok(notification.payload().to_owned())
    }
}

/// An opaque transaction for the per-key configuration write: it can only
/// ensure, lock and bump `FerrofinConfigVersions`, publish a bus message, and
/// commit or roll back. It runs on the dedicated configuration pool with no
/// database-wide write lock, so it must not hand out a general write handle.
#[derive(Debug)]
pub struct KeyWriteTransaction {
    tx: Tx<'static>,
}

impl KeyWriteTransaction {
    pub(crate) fn new(tx: Tx<'static>) -> Self {
        Self { tx }
    }

    /// The transaction's backend.
    #[must_use]
    pub fn backend(&self) -> Backend {
        self.tx.backend()
    }

    /// Creates `key`'s version row if it does not exist yet.
    ///
    /// # Errors
    /// A database error.
    pub async fn ensure_config_version(&mut self, key: &str) -> Result<()> {
        ensure_config_version(&mut self.tx, key).await
    }

    /// Locks `key`'s version row for the rest of the transaction and returns
    /// its version.
    ///
    /// # Errors
    /// A database error, or no row for `key`.
    pub async fn lock_config_version(&mut self, key: &str) -> Result<i64> {
        lock_config_version(&mut self.tx, key).await
    }

    /// Bumps `key`'s version after its document was written.
    ///
    /// # Errors
    /// A database error, or no row for `key`.
    pub async fn bump_config_version(
        &mut self,
        key: &str,
        updated_by: Option<&str>,
    ) -> Result<i64> {
        bump_config_version(&mut self.tx, key, updated_by).await
    }

    /// Writes one bus message in this transaction, raising the notification
    /// and taking the publish ordering lock on PostgreSQL.
    ///
    /// # Errors
    /// The payload is over the cap, a value is invalid, or a database error.
    pub async fn publish(
        &mut self,
        max_payload_bytes: usize,
        topic: &str,
        key: Option<&str>,
        payload: &str,
        ttl_ms: i64,
    ) -> Result<i64> {
        publish(&mut self.tx, max_payload_bytes, topic, key, payload, ttl_ms).await
    }

    /// Commits the transaction.
    ///
    /// # Errors
    /// A database error.
    pub async fn commit(self) -> Result<()> {
        Ok(self.tx.commit().await?)
    }

    /// Rolls the transaction back.
    ///
    /// # Errors
    /// A database error.
    pub async fn rollback(self) -> Result<()> {
        Ok(self.tx.rollback().await?)
    }
}

/// Why a publish or read was refused before touching the database.
fn check_payload(payload: &str, max_payload_bytes: usize) -> Result<()> {
    if max_payload_bytes == 0 {
        return Err(DbError::InvalidBusParameter(
            "max_payload_bytes must be positive".to_owned(),
        ));
    }
    if payload.len() > max_payload_bytes {
        return Err(DbError::BusPayloadTooLarge {
            bytes: payload.len(),
            max: max_payload_bytes,
        });
    }
    Ok(())
}

/// Writes one bus message in `transaction` and returns its id.
///
/// On PostgreSQL it also raises [`BUS_CHANNEL`] with the id in the same
/// transaction, and takes the transaction-scoped publish lock before the
/// insert so ids are allocated in commit order. A bare connection is not
/// accepted: the lock, the insert and the notification only mean anything in
/// one transaction. The payload is refused over `max_payload_bytes`, and
/// `ttl_ms` must not be negative.
///
/// # Errors
/// [`DbError::BusPayloadTooLarge`] or [`DbError::InvalidBusParameter`] for a
/// value outside the contract, or a database error.
pub async fn publish(
    transaction: &mut Tx<'_>,
    max_payload_bytes: usize,
    topic: &str,
    key: Option<&str>,
    payload: &str,
    ttl_ms: i64,
) -> Result<i64> {
    check_payload(payload, max_payload_bytes)?;
    if ttl_ms < 0 {
        return Err(DbError::InvalidBusParameter(
            "ttl_ms must not be negative".to_owned(),
        ));
    }
    let backend = transaction.backend();
    if backend == Backend::Postgres {
        sql::query("SELECT pg_advisory_xact_lock(?1)")
            .bind(BUS_PUBLISH_LOCK_ID)
            .execute(&mut **transaction)
            .await?;
    }
    let id: i64 = sql::query_scalar(concat!(
        r#"INSERT INTO "FerrofinBusMessages"
               ("Topic", "Key", "Payload", "CreatedAtMs", "ExpiresAtMs")
           VALUES (?1, ?2, ?3, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#" + ?4)
           RETURNING "Id""#
    ))
    .bind(topic)
    .bind(key)
    .bind(payload)
    .bind(ttl_ms)
    .fetch_one(&mut **transaction)
    .await?;
    if backend == Backend::Postgres {
        sql::query("SELECT pg_notify(?1, ?2)")
            .bind(BUS_CHANNEL)
            .bind(id.to_string())
            .execute(&mut **transaction)
            .await?;
    }
    Ok(id)
}

/// The unexpired messages after `after_id`, oldest first.
///
/// `topics` empty means every topic. `limit` must be positive and bounds one
/// read; the consumer comes back for more.
///
/// # Errors
/// A database error, or an invalid limit.
pub async fn read_since(
    conn: &mut Conn<'_>,
    after_id: i64,
    topics: &[&str],
    limit: i64,
) -> Result<Vec<BusMessage>> {
    if limit <= 0 {
        return Err(DbError::InvalidBusParameter(
            "the bus read limit must be positive".to_owned(),
        ));
    }
    let rows = if topics.is_empty() {
        sql::query_as::<BusMessage>(concat!(
            r#"SELECT "Id", "Topic", "Key", "Payload", "CreatedAtMs", "ExpiresAtMs"
                   FROM "FerrofinBusMessages"
                   WHERE "Id" > ?1 AND "ExpiresAtMs" > "#,
            now_ms_sql!(),
            r#"
                   ORDER BY "Id"
                   LIMIT ?2"#
        ))
        .bind(after_id)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?
    } else {
        let topics = serde_json::to_string(topics)
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        sql::query_as::<BusMessage>(concat!(
            r#"SELECT "Id", "Topic", "Key", "Payload", "CreatedAtMs", "ExpiresAtMs"
                   FROM "FerrofinBusMessages"
                   WHERE "Id" > ?1 AND "ExpiresAtMs" > "#,
            now_ms_sql!(),
            r#"
                     AND "Topic" IN (SELECT value FROM json_each(?2))
                   ORDER BY "Id"
                   LIMIT ?3"#
        ))
        .bind(after_id)
        .bind(topics)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?
    };
    Ok(rows)
}

/// The messages after `after_id` whatever their expiry, with an expiry flag, so
/// the consumer sees an expired event even before retention deletes it.
///
/// # Errors
/// A database error, or an invalid limit.
pub async fn pending_after(
    conn: &mut Conn<'_>,
    after_id: i64,
    topics: &[&str],
    limit: i64,
) -> Result<Vec<PendingMessage>> {
    if limit <= 0 {
        return Err(DbError::InvalidBusParameter(
            "the bus read limit must be positive".to_owned(),
        ));
    }
    let rows = if topics.is_empty() {
        sql::query_as::<PendingMessage>(concat!(
            r#"SELECT "Id", "Topic", "Key", "Payload", "CreatedAtMs", "ExpiresAtMs",
                          CASE WHEN "ExpiresAtMs" <= "#,
            now_ms_sql!(),
            r#" THEN TRUE ELSE FALSE END AS "Expired"
                   FROM "FerrofinBusMessages"
                   WHERE "Id" > ?1
                   ORDER BY "Id"
                   LIMIT ?2"#
        ))
        .bind(after_id)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?
    } else {
        let topics = serde_json::to_string(topics)
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        sql::query_as::<PendingMessage>(concat!(
            r#"SELECT "Id", "Topic", "Key", "Payload", "CreatedAtMs", "ExpiresAtMs",
                          CASE WHEN "ExpiresAtMs" <= "#,
            now_ms_sql!(),
            r#" THEN TRUE ELSE FALSE END AS "Expired"
                   FROM "FerrofinBusMessages"
                   WHERE "Id" > ?1 AND "Topic" IN (SELECT value FROM json_each(?2))
                   ORDER BY "Id"
                   LIMIT ?3"#
        ))
        .bind(after_id)
        .bind(topics)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?
    };
    Ok(rows)
}

/// The highest id written, 0 on an empty bus.
///
/// # Errors
/// A database error.
pub async fn max_id(conn: &mut Conn<'_>) -> Result<i64> {
    Ok(
        sql::query_scalar(r#"SELECT COALESCE(MAX("Id"), 0) FROM "FerrofinBusMessages""#)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// The lowest id still on the bus, `None` when it is empty.
///
/// # Errors
/// A database error.
pub async fn min_id(conn: &mut Conn<'_>) -> Result<Option<i64>> {
    Ok(
        sql::query_scalar(r#"SELECT MIN("Id") FROM "FerrofinBusMessages""#)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// The highest id retention has removed for `topic`, 0 when none has.
///
/// A consumer whose cursor is below this watermark missed at least one event
/// of its topic and flushes its caches.
///
/// # Errors
/// A database error.
pub async fn pruned_before(conn: &mut Conn<'_>, topic: &str) -> Result<i64> {
    Ok(sql::query_scalar(
        r#"SELECT "PrunedBeforeId" FROM "FerrofinBusRetention" WHERE "Topic" = ?1"#,
    )
    .bind(topic)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(0))
}

/// A pod's saved read position for `topic`.
///
/// # Errors
/// A database error.
pub async fn cursor(conn: &mut Conn<'_>, instance_id: &str, topic: &str) -> Result<Option<i64>> {
    Ok(sql::query_scalar(
        r#"SELECT "LastSeenId" FROM "FerrofinBusCursors"
           WHERE "InstanceId" = ?1 AND "Topic" = ?2"#,
    )
    .bind(instance_id)
    .bind(topic)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Saves a pod's read position for `topic`, stamped with the database clock.
///
/// # Errors
/// A database error.
pub async fn save_cursor(
    conn: &mut Conn<'_>,
    instance_id: &str,
    topic: &str,
    last_seen_id: i64,
) -> Result<()> {
    sql::query(concat!(
        r#"INSERT INTO "FerrofinBusCursors" ("InstanceId", "Topic", "LastSeenId", "UpdatedAtMs")
           VALUES (?1, ?2, ?3, "#,
        now_ms_sql!(),
        r#")
           ON CONFLICT ("InstanceId", "Topic") DO UPDATE SET
               "LastSeenId" = excluded."LastSeenId",
               "UpdatedAtMs" = excluded."UpdatedAtMs""#
    ))
    .bind(instance_id)
    .bind(topic)
    .bind(last_seen_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Removes every saved cursor of an instance (a clean shutdown).
///
/// # Errors
/// A database error.
pub async fn remove_cursors(conn: &mut Conn<'_>, instance_id: &str) -> Result<u64> {
    Ok(
        sql::query(r#"DELETE FROM "FerrofinBusCursors" WHERE "InstanceId" = ?1"#)
            .bind(instance_id)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
}

/// Deletes the expired messages and records the per-topic watermark of what it
/// removed. Idempotent, so every pod may do it; it must run in a transaction so
/// a row is never deleted without its topic's watermark being recorded.
///
/// The watermark is derived from the rows `DELETE … RETURNING` actually
/// removed, so one database clock reading decides both what goes and what is
/// recorded, and a row committed between two statements cannot be deleted
/// without being counted.
///
/// # Errors
/// A database error.
pub async fn prune(transaction: &mut Tx<'_>) -> Result<u64> {
    let deleted: Vec<(String, i64)> = sql::query_as(concat!(
        r#"DELETE FROM "FerrofinBusMessages"
           WHERE "ExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#"
        RETURNING "Topic", "Id""#
    ))
    .fetch_all(&mut **transaction)
    .await?;
    let mut watermarks: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for (topic, id) in &deleted {
        let high = watermarks.entry(topic.clone()).or_insert(0);
        *high = (*high).max(*id);
    }
    for (topic, max_id) in watermarks {
        sql::query(concat!(
            r#"INSERT INTO "FerrofinBusRetention" ("Topic", "PrunedBeforeId", "UpdatedAtMs")
               VALUES (?1, ?2, "#,
            now_ms_sql!(),
            r#")
               ON CONFLICT ("Topic") DO UPDATE SET
                   "PrunedBeforeId" = max("FerrofinBusRetention"."PrunedBeforeId", excluded."PrunedBeforeId"),
                   "UpdatedAtMs" = excluded."UpdatedAtMs""#
        ))
        .bind(topic)
        .bind(max_id)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(u64::try_from(deleted.len()).unwrap_or(u64::MAX))
}

/// Registers a pod, or refreshes its presence row, stamped with the database
/// clock. `StartedAtMs` is kept from the first registration.
///
/// # Errors
/// A database error.
pub async fn register_instance(
    conn: &mut Conn<'_>,
    id: &str,
    pod_name: Option<&str>,
    version: &str,
    role: &str,
    ttl_ms: i64,
) -> Result<()> {
    sql::query(concat!(
        r#"INSERT INTO "FerrofinInstances"
               ("Id", "PodName", "Version", "Role", "StartedAtMs", "HeartbeatAtMs", "ExpiresAtMs")
           VALUES (?1, ?2, ?3, ?4, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#" + ?5)
           ON CONFLICT ("Id") DO UPDATE SET
               "PodName" = excluded."PodName",
               "Version" = excluded."Version",
               "Role" = excluded."Role",
               "HeartbeatAtMs" = excluded."HeartbeatAtMs",
               "ExpiresAtMs" = excluded."ExpiresAtMs""#
    ))
    .bind(id)
    .bind(pod_name)
    .bind(version)
    .bind(role)
    .bind(ttl_ms)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Refreshes one pod's heartbeat and role. Zero rows means its presence row is
/// gone.
///
/// # Errors
/// A database error.
pub async fn heartbeat_instance(
    conn: &mut Conn<'_>,
    id: &str,
    role: &str,
    ttl_ms: i64,
) -> Result<u64> {
    Ok(sql::query(concat!(
        r#"UPDATE "FerrofinInstances"
              SET "Role" = ?1, "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?2
            WHERE "Id" = ?3"#
    ))
    .bind(role)
    .bind(ttl_ms)
    .bind(id)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// The pods whose presence has not expired, in registration order.
///
/// # Errors
/// A database error.
pub async fn live_instances(conn: &mut Conn<'_>) -> Result<Vec<InstanceRow>> {
    Ok(sql::query_as::<InstanceRow>(concat!(
        r#"SELECT "Id", "PodName", "Version", "Role", "StartedAtMs", "HeartbeatAtMs", "ExpiresAtMs"
           FROM "FerrofinInstances"
           WHERE "ExpiresAtMs" > "#,
        now_ms_sql!(),
        r#"
           ORDER BY "StartedAtMs", "Id""#
    ))
    .fetch_all(&mut *conn)
    .await?)
}

/// Deletes the pods whose presence has expired.
///
/// # Errors
/// A database error.
pub async fn prune_instances(conn: &mut Conn<'_>) -> Result<u64> {
    Ok(sql::query(concat!(
        r#"DELETE FROM "FerrofinInstances" WHERE "ExpiresAtMs" <= "#,
        now_ms_sql!()
    ))
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// Removes one pod's presence row (a clean shutdown).
///
/// # Errors
/// A database error.
pub async fn remove_instance(conn: &mut Conn<'_>, id: &str) -> Result<u64> {
    Ok(
        sql::query(r#"DELETE FROM "FerrofinInstances" WHERE "Id" = ?1"#)
            .bind(id)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
}

/// Creates `key`'s version row if it does not exist yet, so it can be locked.
///
/// # Errors
/// A database error.
pub async fn ensure_config_version(conn: &mut Conn<'_>, key: &str) -> Result<()> {
    sql::query(concat!(
        r#"INSERT INTO "FerrofinConfigVersions" ("Key", "Version", "UpdatedAtMs", "UpdatedBy")
           VALUES (?1, 0, "#,
        now_ms_sql!(),
        r#", NULL)
           ON CONFLICT ("Key") DO NOTHING"#
    ))
    .bind(key)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Locks `key`'s version row for the rest of the transaction and returns its
/// version: the cross-pod critical section of a configuration write.
///
/// The update changes nothing but takes the row lock on PostgreSQL until the
/// transaction ends, even on a crash; on SQLite the writer transaction already
/// serialises writers and the process-wide configuration lock stays for the file
/// write. [`ensure_config_version`] must have run first in the same transaction.
///
/// # Errors
/// A database error, or no row for `key`.
pub async fn lock_config_version(conn: &mut Conn<'_>, key: &str) -> Result<i64> {
    Ok(sql::query_scalar(
        r#"UPDATE "FerrofinConfigVersions"
              SET "Version" = "Version"
            WHERE "Key" = ?1
        RETURNING "Version""#,
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?)
}

/// Bumps `key`'s version after its document was written, and returns the new
/// version.
///
/// # Errors
/// A database error, or no row for `key`.
pub async fn bump_config_version(
    conn: &mut Conn<'_>,
    key: &str,
    updated_by: Option<&str>,
) -> Result<i64> {
    Ok(sql::query_scalar(concat!(
        r#"UPDATE "FerrofinConfigVersions"
              SET "Version" = "Version" + 1, "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "UpdatedBy" = ?1
            WHERE "Key" = ?2
        RETURNING "Version""#
    ))
    .bind(updated_by)
    .bind(key)
    .fetch_one(&mut *conn)
    .await?)
}

/// Serialises a named piece of work across pods for the rest of the
/// transaction: the `sweep:syncplay`-style lease of the HA design (section
/// 4.7), in its advisory-lock form.
///
/// PostgreSQL takes the transaction-scoped advisory lock, released at
/// transaction end even on a crash; SQLite already has one writer connection,
/// so it needs nothing. The key is a 63-bit FNV-1a of `name`, so every pod
/// computes the same number (`hashtext` is not guaranteed stable across
/// PostgreSQL versions).
///
/// `FerrofinLeases` (the design's fencing-token lease table) arrives in a later
/// phase; this guard gives the phase-3 sweeps their single-runner property
/// without a schema of its own.
///
/// # Errors
/// A database error.
pub async fn lock_named(conn: &mut Conn<'_>, name: &str) -> Result<()> {
    if conn.backend() != Backend::Postgres {
        return Ok(());
    }
    sql::query("SELECT pg_advisory_xact_lock(?1)")
        .bind(named_lock_key(name))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The advisory-lock key of one name: a 63-bit FNV-1a, as `lock_admission`
/// does for a user id.
fn named_lock_key(name: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    i64::try_from(hash & 0x7fff_ffff_ffff_ffff).unwrap_or(i64::MAX)
}
