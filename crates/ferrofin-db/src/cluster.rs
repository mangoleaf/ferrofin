//! The HA coordination tables' SQL: pod presence, the cross-pod bus and the
//! per-key configuration lock.
//!
//! The tables are created by migration `0066_cluster_bus.sql`; the cluster
//! runtime that drives them lives in `ferrofin-cluster`
//! (`docs/investigations/postgres-ha-state-design.md`, sections 3, 4.1, 4.4,
//! 4.11). Every statement goes through [`crate::sql`], so the same text runs on
//! SQLite and PostgreSQL, and every time value is the database clock
//! ([`crate::dialect::now_ms`]), never a process clock: a deadline written by
//! one pod is valid on every pod.
//!
//! On SQLite the tables exist and the functions work, but the cluster runtime is
//! not started; the single process keeps its in-process behaviour.

use crate::sql::{self, Backend, Conn, Pool};
use crate::{Database, Result};

/// The PostgreSQL notification channel the bus wakes its listeners on. The
/// notification carries only a message id; the payload is the table row
/// (section 3.1 of the design), so the 8000-byte `NOTIFY` limit never applies.
pub const BUS_CHANNEL: &str = "ferrofin_bus";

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

/// Writes one bus message and returns its id.
///
/// On PostgreSQL it also raises [`BUS_CHANNEL`] with the id in the same
/// transaction, so the notification is delivered on commit and never before.
/// The caller owns the transaction when it needs the insert to be atomic with
/// something else (a config write, a session update).
///
/// # Errors
/// A database error.
pub async fn publish(
    conn: &mut Conn<'_>,
    topic: &str,
    key: Option<&str>,
    payload: &str,
    ttl_ms: i64,
) -> Result<i64> {
    let id: i64 = sql::query_scalar(
        r#"INSERT INTO "FerrofinBusMessages"
               ("Topic", "Key", "Payload", "CreatedAtMs", "ExpiresAtMs")
           VALUES (?1, ?2, ?3, ferrofin_now_ms(), ferrofin_now_ms() + ?4)
           RETURNING "Id""#,
    )
    .bind(topic)
    .bind(key)
    .bind(payload)
    .bind(ttl_ms)
    .fetch_one(&mut *conn)
    .await?;
    if conn.backend() == Backend::Postgres {
        sql::query("SELECT pg_notify('ferrofin_bus', ?1)")
            .bind(id.to_string())
            .execute(&mut *conn)
            .await?;
    }
    Ok(id)
}

/// The messages after `after_id` that have not expired, oldest first.
///
/// `topics` empty means every topic. `limit` bounds one read; the consumer
/// comes back for more.
///
/// # Errors
/// A database error.
pub async fn read_since(
    conn: &mut Conn<'_>,
    after_id: i64,
    topics: &[&str],
    limit: i64,
) -> Result<Vec<BusMessage>> {
    let rows = if topics.is_empty() {
        sql::query_as::<BusMessage>(
            r#"SELECT "Id", "Topic", "Key", "Payload", "CreatedAtMs", "ExpiresAtMs"
               FROM "FerrofinBusMessages"
               WHERE "Id" > ?1 AND "ExpiresAtMs" > ferrofin_now_ms()
               ORDER BY "Id"
               LIMIT ?2"#,
        )
        .bind(after_id)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?
    } else {
        let topics = serde_json::to_string(topics)
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        sql::query_as::<BusMessage>(
            r#"SELECT "Id", "Topic", "Key", "Payload", "CreatedAtMs", "ExpiresAtMs"
               FROM "FerrofinBusMessages"
               WHERE "Id" > ?1 AND "ExpiresAtMs" > ferrofin_now_ms()
                 AND "Topic" IN (SELECT value FROM json_each(?2))
               ORDER BY "Id"
               LIMIT ?3"#,
        )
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
    sql::query(
        r#"INSERT INTO "FerrofinBusCursors" ("InstanceId", "Topic", "LastSeenId", "UpdatedAtMs")
           VALUES (?1, ?2, ?3, ferrofin_now_ms())
           ON CONFLICT ("InstanceId", "Topic") DO UPDATE SET
               "LastSeenId" = excluded."LastSeenId",
               "UpdatedAtMs" = excluded."UpdatedAtMs""#,
    )
    .bind(instance_id)
    .bind(topic)
    .bind(last_seen_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Deletes the bus rows that have expired. Idempotent, so every pod may do it.
///
/// # Errors
/// A database error.
pub async fn prune(conn: &mut Conn<'_>) -> Result<u64> {
    Ok(
        sql::query(r#"DELETE FROM "FerrofinBusMessages" WHERE "ExpiresAtMs" <= ferrofin_now_ms()"#)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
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
    sql::query(
        r#"INSERT INTO "FerrofinInstances"
               ("Id", "PodName", "Version", "Role", "StartedAtMs", "HeartbeatAtMs", "ExpiresAtMs")
           VALUES (?1, ?2, ?3, ?4, ferrofin_now_ms(), ferrofin_now_ms(), ferrofin_now_ms() + ?5)
           ON CONFLICT ("Id") DO UPDATE SET
               "PodName" = excluded."PodName",
               "Version" = excluded."Version",
               "Role" = excluded."Role",
               "HeartbeatAtMs" = excluded."HeartbeatAtMs",
               "ExpiresAtMs" = excluded."ExpiresAtMs""#,
    )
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
    Ok(sql::query(
        r#"UPDATE "FerrofinInstances"
              SET "Role" = ?1, "HeartbeatAtMs" = ferrofin_now_ms(),
                  "ExpiresAtMs" = ferrofin_now_ms() + ?2
            WHERE "Id" = ?3"#,
    )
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
    Ok(sql::query_as::<InstanceRow>(
        r#"SELECT "Id", "PodName", "Version", "Role", "StartedAtMs", "HeartbeatAtMs", "ExpiresAtMs"
           FROM "FerrofinInstances"
           WHERE "ExpiresAtMs" > ferrofin_now_ms()
           ORDER BY "StartedAtMs", "Id""#,
    )
    .fetch_all(&mut *conn)
    .await?)
}

/// Deletes the pods whose presence has expired.
///
/// # Errors
/// A database error.
pub async fn prune_instances(conn: &mut Conn<'_>) -> Result<u64> {
    Ok(
        sql::query(r#"DELETE FROM "FerrofinInstances" WHERE "ExpiresAtMs" <= ferrofin_now_ms()"#)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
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
    sql::query(
        r#"INSERT INTO "FerrofinConfigVersions" ("Key", "Version", "UpdatedAtMs", "UpdatedBy")
           VALUES (?1, 0, ferrofin_now_ms(), NULL)
           ON CONFLICT ("Key") DO NOTHING"#,
    )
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
    Ok(sql::query_scalar(
        r#"UPDATE "FerrofinConfigVersions"
              SET "Version" = "Version" + 1, "UpdatedAtMs" = ferrofin_now_ms(),
                  "UpdatedBy" = ?1
            WHERE "Key" = ?2
        RETURNING "Version""#,
    )
    .bind(updated_by)
    .bind(key)
    .fetch_one(&mut *conn)
    .await?)
}
