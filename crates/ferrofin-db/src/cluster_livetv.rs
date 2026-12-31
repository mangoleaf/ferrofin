//! The HA Live TV ownership tables' SQL: which pod captures a recording and
//! which tuner it holds.
//!
//! The tables are created by migration `0070_cluster_leases.sql`; the runtime
//! that drives them lives in `ferrofin-livetv`
//! (`docs/investigations/postgres-ha-state-design.md`, section 4.9). Everything
//! here runs through [`crate::sql`], and every deadline is the database clock
//! ([`crate::dialect::now_ms`]).
//!
//! Two pods' timers both firing is the race the primary keys decide: one claim
//! wins per recording and per tuner, and an owner that died lets another pod
//! take over with a higher fence.

use sqlx::error::DatabaseError;

use crate::dialect::now_ms_sql;
use crate::sql::{self, Conn};
use crate::{DbError, Result};

/// One row of `FerrofinRecordingOwners`.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct RecordingOwner {
    /// The firing timer's recording id.
    pub recording_id: String,
    /// The pod capturing it.
    pub owner_instance_id: String,
    /// The monotonic fence.
    pub fencing_token: i64,
    /// The channel being recorded.
    pub channel_id: Option<String>,
    /// `starting | recording | stopping`.
    pub state: String,
    /// When the capture started, in database milliseconds.
    pub started_at_ms: i64,
    /// The owner's last heartbeat, in database milliseconds.
    pub heartbeat_at_ms: i64,
    /// When the ownership lapses, in database milliseconds.
    pub expires_at_ms: i64,
}

/// One row of `FerrofinTunerLeases`.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct TunerLease {
    /// The tuner host id plus channel/lineup key.
    pub tuner_key: String,
    /// The recording holding it.
    pub recording_id: String,
    /// The pod holding it.
    pub owner_instance_id: String,
    /// The monotonic fence.
    pub fencing_token: i64,
    /// When it lapses, in database milliseconds.
    pub expires_at_ms: i64,
}

/// Claims `recording_id` for `owner`, returning the fence, or `None` when a
/// live owner holds it.
///
/// # Errors
/// A database error.
pub async fn claim_recording(
    conn: &mut Conn<'_>,
    recording_id: &str,
    owner: &str,
    channel_id: Option<&str>,
    state: &str,
    ttl_ms: i64,
) -> Result<Option<i64>> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinRecordingOwners"
               ("RecordingId", "OwnerInstanceId", "FencingToken", "ChannelId", "State",
                "StartedAtMs", "HeartbeatAtMs", "ExpiresAtMs")
           VALUES (?1, ?2, 1, ?3, ?4, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#" + ?5)
           ON CONFLICT ("RecordingId") DO UPDATE SET
               "OwnerInstanceId" = excluded."OwnerInstanceId",
               "FencingToken"   = "FerrofinRecordingOwners"."FencingToken" + 1,
               "ChannelId"      = excluded."ChannelId",
               "State"          = excluded."State",
               "HeartbeatAtMs"  = excluded."HeartbeatAtMs",
               "ExpiresAtMs"    = excluded."ExpiresAtMs"
            WHERE "FerrofinRecordingOwners"."ExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#"
           RETURNING "FencingToken""#
    );
    sql::query_scalar::<i64>(SQL)
        .bind(recording_id)
        .bind(owner)
        .bind(channel_id)
        .bind(state)
        .bind(ttl_ms)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Locks and checks that `(owner, token)` still holds an unexpired recording
/// claim inside the caller's transaction: the fence for settlement writes.
///
/// PostgreSQL takes the ownership row lock (`FOR UPDATE`), so a takeover waits
/// for the settling transaction to commit before its conflict update runs.
///
/// # Errors
/// A database error.
pub async fn still_owned_recording(
    conn: &mut Conn<'_>,
    recording_id: &str,
    owner: &str,
    token: i64,
) -> Result<bool> {
    const SQLITE: &str = concat!(
        r#"SELECT "FencingToken" FROM "FerrofinRecordingOwners"
            WHERE "RecordingId" = ?1 AND "OwnerInstanceId" = ?2 AND "FencingToken" = ?3
              AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    const POSTGRES: &str = r#"SELECT "FencingToken" FROM "FerrofinRecordingOwners"
            WHERE "RecordingId" = $1 AND "OwnerInstanceId" = $2 AND "FencingToken" = $3
              AND "ExpiresAtMs" > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint
            FOR UPDATE"#;
    Ok(sql::query_scalar::<i64>(SQLITE)
        .on_postgres(POSTGRES)
        .bind(recording_id)
        .bind(owner)
        .bind(token)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)?
        .is_some())
}

/// Pushes a recording claim's expiry out; `false` means it was lost.
///
/// # Errors
/// A database error.
pub async fn heartbeat_recording(
    conn: &mut Conn<'_>,
    recording_id: &str,
    owner: &str,
    token: i64,
    state: &str,
    ttl_ms: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinRecordingOwners"
              SET "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1, "State" = ?2
            WHERE "RecordingId" = ?3 AND "OwnerInstanceId" = ?4 AND "FencingToken" = ?5
              AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(ttl_ms)
        .bind(state)
        .bind(recording_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Releases a recording claim if `(owner, token)` still holds it.
///
/// # Errors
/// A database error.
pub async fn release_recording(
    conn: &mut Conn<'_>,
    recording_id: &str,
    owner: &str,
    token: i64,
) -> Result<bool> {
    Ok(sql::query(
        r#"DELETE FROM "FerrofinRecordingOwners"
            WHERE "RecordingId" = ?1 AND "OwnerInstanceId" = ?2 AND "FencingToken" = ?3"#,
    )
    .bind(recording_id)
    .bind(owner)
    .bind(token)
    .execute(&mut *conn)
    .await
    .map_err(DbError::from)?
    .rows_affected()
        == 1)
}

/// The recording's owner, if any.
///
/// # Errors
/// A database error.
pub async fn recording_owner(
    conn: &mut Conn<'_>,
    recording_id: &str,
) -> Result<Option<RecordingOwner>> {
    sql::query_as::<RecordingOwner>(
        r#"SELECT "RecordingId", "OwnerInstanceId", "FencingToken", "ChannelId", "State",
                  "StartedAtMs", "HeartbeatAtMs", "ExpiresAtMs"
            FROM "FerrofinRecordingOwners" WHERE "RecordingId" = ?1"#,
    )
    .bind(recording_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::from)
}

/// Claims `tuner_key` for `recording_id`, returning its fence, or `None` while
/// a live lease holds it (or the recording already holds another tuner).
///
/// # Errors
/// A database error.
pub async fn claim_tuner(
    conn: &mut Conn<'_>,
    tuner_key: &str,
    recording_id: &str,
    owner: &str,
    ttl_ms: i64,
) -> Result<Option<i64>> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinTunerLeases"
               ("TunerKey", "RecordingId", "OwnerInstanceId", "FencingToken", "ExpiresAtMs")
           VALUES (?1, ?2, ?3, 1, "#,
        now_ms_sql!(),
        r#" + ?4)
           ON CONFLICT ("TunerKey") DO UPDATE SET
               "RecordingId"     = excluded."RecordingId",
               "OwnerInstanceId" = excluded."OwnerInstanceId",
               "FencingToken"    = "FerrofinTunerLeases"."FencingToken" + 1,
               "ExpiresAtMs"     = excluded."ExpiresAtMs"
            WHERE "FerrofinTunerLeases"."ExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#"
           RETURNING "FencingToken""#
    );
    // A stale expired row for a different tuner key must not block the new
    // attempt, and the unique RecordingId index is the conflict rule.
    const EXPIRE_ONE: &str = concat!(
        r#"DELETE FROM "FerrofinTunerLeases"
            WHERE "RecordingId" = ?1 AND "TunerKey" <> ?2 AND "ExpiresAtMs" <= "#,
        now_ms_sql!()
    );
    sql::query(EXPIRE_ONE)
        .bind(recording_id)
        .bind(tuner_key)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?;
    // The unique RecordingId index is the conflict rule for "this recording
    // already holds a tuner". Catching that error inside a caller's
    // transaction would leave PostgreSQL's transaction aborted, so wrap the
    // statement in a savepoint when the connection is already in one: the
    // violation rolls back only the attempt and leaves the caller's
    // transaction usable.
    let in_transaction = matches!(conn, Conn::PostgresTx { .. } | Conn::SqliteTx(_));
    let rows = if in_transaction {
        let mut savepoint = conn.begin().await.map_err(DbError::from)?;
        match sql::query_scalar::<i64>(SQL)
            .bind(tuner_key)
            .bind(recording_id)
            .bind(owner)
            .bind(ttl_ms)
            .fetch_optional(&mut *savepoint)
            .await
        {
            Ok(rows) => {
                savepoint.commit().await.map_err(DbError::from)?;
                rows
            }
            Err(err)
                if err
                    .as_database_error()
                    .is_some_and(DatabaseError::is_unique_violation) =>
            {
                savepoint.rollback().await.map_err(DbError::from)?;
                return Ok(None);
            }
            Err(err) => return Err(DbError::from(err)),
        }
    } else {
        match sql::query_scalar::<i64>(SQL)
            .bind(tuner_key)
            .bind(recording_id)
            .bind(owner)
            .bind(ttl_ms)
            .fetch_optional(&mut *conn)
            .await
        {
            Ok(rows) => rows,
            // The unique RecordingId index: this recording already holds a tuner.
            Err(err)
                if err
                    .as_database_error()
                    .is_some_and(DatabaseError::is_unique_violation) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(DbError::from(err)),
        }
    };
    Ok(rows)
}

/// Pushes a tuner lease's expiry out; `false` means it was lost.
///
/// # Errors
/// A database error.
pub async fn heartbeat_tuner(
    conn: &mut Conn<'_>,
    tuner_key: &str,
    recording_id: &str,
    owner: &str,
    token: i64,
    ttl_ms: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTunerLeases"
              SET "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1
            WHERE "TunerKey" = ?2 AND "RecordingId" = ?3 AND "OwnerInstanceId" = ?4
              AND "FencingToken" = ?5 AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(ttl_ms)
        .bind(tuner_key)
        .bind(recording_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Releases a tuner lease if `(owner, token)` still holds it.
///
/// # Errors
/// A database error.
pub async fn release_tuner(
    conn: &mut Conn<'_>,
    tuner_key: &str,
    owner: &str,
    token: i64,
) -> Result<bool> {
    Ok(sql::query(
        r#"DELETE FROM "FerrofinTunerLeases"
            WHERE "TunerKey" = ?1 AND "OwnerInstanceId" = ?2 AND "FencingToken" = ?3"#,
    )
    .bind(tuner_key)
    .bind(owner)
    .bind(token)
    .execute(&mut *conn)
    .await
    .map_err(DbError::from)?
    .rows_affected()
        == 1)
}

/// The tuner's lease, if any.
///
/// # Errors
/// A database error.
pub async fn tuner_lease(conn: &mut Conn<'_>, tuner_key: &str) -> Result<Option<TunerLease>> {
    sql::query_as::<TunerLease>(
        r#"SELECT "TunerKey", "RecordingId", "OwnerInstanceId", "FencingToken", "ExpiresAtMs"
            FROM "FerrofinTunerLeases" WHERE "TunerKey" = ?1"#,
    )
    .bind(tuner_key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::from)
}

/// Drops every expired ownership row; returns how many.
///
/// # Errors
/// A database error.
pub async fn expire(conn: &mut Conn<'_>) -> Result<u64> {
    const TUNERS: &str = concat!(
        r#"DELETE FROM "FerrofinTunerLeases" WHERE "ExpiresAtMs" <= "#,
        now_ms_sql!()
    );
    const RECORDINGS: &str = concat!(
        r#"DELETE FROM "FerrofinRecordingOwners"
            WHERE "ExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#"
              AND NOT EXISTS (
                  SELECT 1 FROM "FerrofinLiveTvRecordings"
                   WHERE "TimerId" = "FerrofinRecordingOwners"."RecordingId"
                     AND "Status" = 'InProgress'
              )"#
    );
    let mut dropped = sql::query(TUNERS)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected();
    dropped += sql::query(RECORDINGS)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected();
    Ok(dropped)
}

/// Expires every active recording owner row (test/admin helper).
///
/// # Errors
/// A database error.
pub async fn expire_recording_owners(conn: &mut Conn<'_>) -> Result<u64> {
    Ok(sql::query(
        r#"UPDATE "FerrofinRecordingOwners" SET "ExpiresAtMs" = 0 WHERE "ExpiresAtMs" > 0"#,
    )
    .execute(&mut *conn)
    .await
    .map_err(DbError::from)?
    .rows_affected())
}

/// Expires every active tuner lease row (test/admin helper).
///
/// # Errors
/// A database error.
pub async fn expire_tuner_leases(conn: &mut Conn<'_>) -> Result<u64> {
    Ok(
        sql::query(r#"UPDATE "FerrofinTunerLeases" SET "ExpiresAtMs" = 0 WHERE "ExpiresAtMs" > 0"#)
            .execute(&mut *conn)
            .await
            .map_err(DbError::from)?
            .rows_affected(),
    )
}
