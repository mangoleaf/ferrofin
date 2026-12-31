//! The HA scan queue's SQL: coalescing requests, claiming one, and recovering a
//! crashed worker's row.
//!
//! The table is created by migration `0070_cluster_leases.sql`; the runtime
//! that drives it lives in `ferrofin-core`'s library manager
//! (`docs/investigations/postgres-ha-state-design.md`, section 4.8). Everything
//! here runs through [`crate::sql`], and every deadline is the database clock
//! ([`crate::dialect::now_ms`]).
//!
//! On SQLite the table exists and the functions work, but the single process
//! keeps its in-memory queue; only the PostgreSQL worker claims rows.

use crate::dialect::now_ms_sql;
use crate::sql::{self, Conn};
use crate::{DbError, Result};

/// One row of `FerrofinScanRequests`.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct ScanRequestRecord {
    /// The queue id.
    pub id: i64,
    /// The coalescing key (target kind + id).
    pub request_key: String,
    /// `all | library | paths | changed | items | artist`.
    pub target_kind: String,
    /// The library, path set, item or artist the key names.
    pub target_id: Option<String>,
    /// 0 = priority lane, 1 = pending.
    pub priority: i64,
    /// `pending | running | completed | failed | cancelled`.
    pub status: String,
    /// Who asked (a user id, `scheduler`, `monitor`, ...).
    pub requested_by: Option<String>,
    /// The serialized request a worker needs to run this row after a crash.
    pub payload: Option<String>,
    /// When it was queued, in database milliseconds.
    pub requested_at_ms: i64,
    /// The pod running it.
    pub claimed_by: Option<String>,
    /// When it was claimed, in database milliseconds.
    pub claimed_at_ms: Option<i64>,
    /// The fence a claimant takes and a write must still hold.
    pub fencing_token: i64,
    /// How many times it has been claimed.
    pub attempt: i64,
    /// The worker's last heartbeat, in database milliseconds.
    pub heartbeat_at_ms: Option<i64>,
    /// When the claim lapses, in database milliseconds.
    pub expires_at_ms: Option<i64>,
    /// When it ended, in database milliseconds.
    pub finished_at_ms: Option<i64>,
    /// The outcome JSON.
    pub result: Option<String>,
}

/// Every column, in table order.
macro_rules! columns {
    () => {
        r#""Id", "RequestKey", "TargetKind", "TargetId", "Priority", "Status",
    "RequestedBy", "Payload", "RequestedAtMs", "ClaimedBy", "ClaimedAtMs", "FencingToken",
    "Attempt", "HeartbeatAtMs", "ExpiresAtMs", "FinishedAtMs", "Result""#
    };
}

/// Queues `request`, coalescing onto an active row with the same key: returns
/// the new row's id, or `None` when one is already pending or running.
///
/// # Errors
/// A database error.
pub async fn enqueue(conn: &mut Conn<'_>, request: &ScanRequestRecord) -> Result<Option<i64>> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinScanRequests"
               ("RequestKey", "TargetKind", "TargetId", "Priority", "Status", "RequestedBy",
                "Payload", "RequestedAtMs", "FencingToken", "Attempt")
           VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, "#,
        now_ms_sql!(),
        r#", 0, 0)
           ON CONFLICT DO NOTHING
           RETURNING "Id""#
    );
    sql::query_scalar::<i64>(SQL)
        .bind(request.request_key.as_str())
        .bind(request.target_kind.as_str())
        .bind(request.target_id.as_deref())
        .bind(request.priority)
        .bind(request.requested_by.as_deref())
        .bind(request.payload.as_deref())
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Claims the next pending request for `owner` for `ttl_ms`, bumping its fence
/// and attempt. `None` when the queue is empty.
///
/// PostgreSQL uses `FOR UPDATE SKIP LOCKED` so two workers never pick the same
/// row; SQLite has one writer connection, so its plain sub-select is already
/// exclusive (the gated path the design describes).
///
/// # Errors
/// A database error.
pub async fn claim(
    conn: &mut Conn<'_>,
    owner: &str,
    ttl_ms: i64,
) -> Result<Option<ScanRequestRecord>> {
    const SQLITE: &str = concat!(
        r#"UPDATE "FerrofinScanRequests"
              SET "Status" = 'running', "ClaimedBy" = ?1, "ClaimedAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "FencingToken" = "FencingToken" + 1, "Attempt" = "Attempt" + 1,
                  "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?2
            WHERE "Id" = (SELECT "Id" FROM "FerrofinScanRequests"
                           WHERE "Status" = 'pending'
                           ORDER BY "Priority", "Id" LIMIT 1)
           RETURNING "#,
        columns!()
    );
    const POSTGRES: &str = concat!(
        r#"UPDATE "FerrofinScanRequests"
              SET "Status" = 'running', "ClaimedBy" = $1, "ClaimedAtMs" = (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint,
                  "FencingToken" = "FencingToken" + 1, "Attempt" = "Attempt" + 1,
                  "HeartbeatAtMs" = (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint,
                  "ExpiresAtMs" = (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint + $2
            WHERE "Id" = (SELECT "Id" FROM "FerrofinScanRequests"
                           WHERE "Status" = 'pending'
                           ORDER BY "Priority", "Id" LIMIT 1 FOR UPDATE SKIP LOCKED)
           RETURNING "#,
        columns!()
    );
    sql::query_as::<ScanRequestRecord>(SQLITE)
        .on_postgres(POSTGRES)
        .bind(owner)
        .bind(ttl_ms)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Claims one specific pending request for `owner` for `ttl_ms`, bumping its
/// fence and attempt; `None` when another worker claimed it first (or it is no
/// longer pending).
///
/// # Errors
/// A database error.
pub async fn claim_by_id(
    conn: &mut Conn<'_>,
    id: i64,
    owner: &str,
    ttl_ms: i64,
) -> Result<Option<ScanRequestRecord>> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinScanRequests"
              SET "Status" = 'running', "ClaimedBy" = ?1, "ClaimedAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "FencingToken" = "FencingToken" + 1, "Attempt" = "Attempt" + 1,
                  "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?2
            WHERE "Id" = ?3 AND "Status" = 'pending'
           RETURNING "#,
        columns!()
    );
    sql::query_as::<ScanRequestRecord>(SQL)
        .bind(owner)
        .bind(ttl_ms)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Pushes a running claim's expiry out; `false` means the claim was lost.
///
/// # Errors
/// A database error.
pub async fn heartbeat(
    conn: &mut Conn<'_>,
    id: i64,
    owner: &str,
    token: i64,
    ttl_ms: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinScanRequests"
              SET "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1
            WHERE "Id" = ?2 AND "Status" = 'running' AND "ClaimedBy" = ?3
              AND "FencingToken" = ?4 AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(ttl_ms)
        .bind(id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Ends a claim with `status` and `result`; `false` means the claim was lost
/// and the outcome is discarded.
///
/// # Errors
/// A database error.
pub async fn finish(
    conn: &mut Conn<'_>,
    id: i64,
    owner: &str,
    token: i64,
    status: &str,
    result: Option<&str>,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinScanRequests"
              SET "Status" = ?1, "FinishedAtMs" = "#,
        now_ms_sql!(),
        r#", "Result" = ?2,
                  "ExpiresAtMs" = NULL
            WHERE "Id" = ?3 AND "Status" = 'running' AND "ClaimedBy" = ?4
              AND "FencingToken" = ?5"#
    );
    Ok(sql::query(SQL)
        .bind(status)
        .bind(result)
        .bind(id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Returns a crashed worker's running rows to `pending` (attempt and fence
/// preserved, so the re-claim bumps both); returns how many.
///
/// # Errors
/// A database error.
pub async fn reset_expired(conn: &mut Conn<'_>) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinScanRequests"
              SET "Status" = 'pending', "ClaimedBy" = NULL, "ClaimedAtMs" = NULL,
                  "HeartbeatAtMs" = NULL, "ExpiresAtMs" = NULL
            WHERE "Status" = 'running' AND "ExpiresAtMs" <= "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// The retention of finished scan rows, in milliseconds (24 h).
pub const FINISHED_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// Deletes finished rows older than [`FINISHED_RETENTION_MS`]; returns how
/// many.
///
/// # Errors
/// A database error.
pub async fn prune_finished(conn: &mut Conn<'_>) -> Result<u64> {
    const SQL: &str = concat!(
        r#"DELETE FROM "FerrofinScanRequests"
            WHERE "Status" IN ('completed', 'failed', 'cancelled')
              AND "FinishedAtMs" IS NOT NULL
              AND "FinishedAtMs" <= "#,
        now_ms_sql!(),
        r#" - "#,
        r#"86400000"#
    );
    Ok(sql::query(SQL)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Cancels every active request with `request_key`; returns how many.
///
/// # Errors
/// A database error.
pub async fn cancel(conn: &mut Conn<'_>, request_key: &str) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinScanRequests"
              SET "Status" = 'cancelled', "FinishedAtMs" = "#,
        now_ms_sql!(),
        r#", "ExpiresAtMs" = NULL
            WHERE "RequestKey" = ?1 AND "Status" IN ('pending', 'running')"#
    );
    Ok(sql::query(SQL)
        .bind(request_key)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// The active request for `request_key`, if any.
///
/// # Errors
/// A database error.
pub async fn active(conn: &mut Conn<'_>, request_key: &str) -> Result<Option<ScanRequestRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinScanRequests"
            WHERE "RequestKey" = ?1 AND "Status" IN ('pending', 'running')"#
    );
    sql::query_as::<ScanRequestRecord>(SQL)
        .bind(request_key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// How many rows are active.
///
/// # Errors
/// A database error.
pub async fn active_count(conn: &mut Conn<'_>) -> Result<i64> {
    sql::query_scalar::<i64>(
        r#"SELECT COUNT(*) FROM "FerrofinScanRequests"
            WHERE "Status" IN ('pending', 'running')"#,
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(DbError::from)
}

/// The newest row for `request_key`, in any status.
///
/// # Errors
/// A database error.
pub async fn latest_for_key(
    conn: &mut Conn<'_>,
    request_key: &str,
) -> Result<Option<ScanRequestRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinScanRequests" WHERE "RequestKey" = ?1
            ORDER BY "Id" DESC LIMIT 1"#
    );
    sql::query_as::<ScanRequestRecord>(SQL)
        .bind(request_key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// One row by id.
///
/// # Errors
/// A database error.
pub async fn by_id(conn: &mut Conn<'_>, id: i64) -> Result<Option<ScanRequestRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinScanRequests" WHERE "Id" = ?1"#
    );
    sql::query_as::<ScanRequestRecord>(SQL)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Expires one scan request's claim (test/admin helper).
///
/// # Errors
/// A database error.
pub async fn expire(conn: &mut Conn<'_>, id: i64) -> Result<u64> {
    Ok(
        sql::query(r#"UPDATE "FerrofinScanRequests" SET "ExpiresAtMs" = 0 WHERE "Id" = ?1"#)
            .bind(id)
            .execute(&mut *conn)
            .await
            .map_err(DbError::from)?
            .rows_affected(),
    )
}

/// Test helper for the HA-14 stale-fence probe: sets `result` on a scan
/// request only while the named lease is held by `(owner, token)`.
///
/// # Errors
/// A database error.
pub async fn set_result_if_lease_owned(
    conn: &mut Conn<'_>,
    request_key: &str,
    lease_name: &str,
    owner: &str,
    token: i64,
    result: &str,
) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinScanRequests" SET "Result" = ?1
            WHERE "RequestKey" = ?2
              AND EXISTS (SELECT 1 FROM "FerrofinLeases"
                           WHERE "Name" = ?3 AND "OwnerInstanceId" = ?4
                             AND "FencingToken" = ?5
                             AND "ExpiresAtMs" > "#,
        now_ms_sql!(),
        r#")"#
    );
    Ok(sql::query(SQL)
        .bind(result)
        .bind(request_key)
        .bind(lease_name)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}
