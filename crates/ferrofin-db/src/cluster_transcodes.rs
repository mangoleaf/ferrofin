//! The HA transcode-ownership table's SQL: owner, lease, fence, heartbeat and
//! handoff cursor.
//!
//! The table is created by migration `0071_cluster_transcode_jobs.sql`; the
//! runtime that drives it lives in `ferrofin-mediaencoding` and `ferrofin-core`
//! (`docs/investigations/postgres-ha-state-design.md`, section 4.10).
//! Everything here runs through [`crate::sql`], so the same statements run on
//! SQLite and PostgreSQL, and every deadline is the database clock
//! ([`crate::dialect::now_ms`]).
//!
//! Every publish is fenced: an update matches `(OwnerInstanceId, FencingToken)`
//! and an unexpired lease, so a stale owner's segment marker updates nothing and
//! its staged segment is discarded (I3, HA-11).

use crate::dialect::now_ms_sql;
use crate::sql::{self, Conn};
use crate::{DbError, Result};

/// One row of `FerrofinTranscodeJobs`.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct TranscodeJob {
    /// The deterministic planner output id.
    pub output_id: String,
    /// The session the transcode plays for.
    pub play_session_id: Option<String>,
    /// The device it plays on.
    pub device_id: Option<String>,
    /// The user it plays for, in Jellyfin's stored GUID form.
    pub user_id: Option<String>,
    /// The pod running it (`None` = free or handed off).
    pub owner_instance_id: Option<String>,
    /// The monotonic fence.
    pub fencing_token: i64,
    /// `starting | running | handoff | finished | failed`.
    pub state: String,
    /// When the owner's lease lapses, in database milliseconds.
    pub lease_expires_at_ms: i64,
    /// The owner's last heartbeat, in database milliseconds.
    pub heartbeat_at_ms: i64,
    /// When it started, in database milliseconds.
    pub started_at_ms: i64,
    /// When the last segment was published, in database milliseconds.
    pub last_segment_at_ms: Option<i64>,
    /// The last segment the owner published (-1 = none).
    pub completed_segment: i64,
    /// The owner's staging directory.
    pub staging_dir: String,
    /// Where the live playlist is published.
    pub playlist_path: String,
    /// A hash of the ffmpeg arguments, so an identical request attaches.
    pub args_hash: Option<String>,
    /// The job that replaced it, if any.
    pub superseded_by: Option<String>,
    /// Why it failed, if it did.
    pub error: Option<String>,
}

/// Every column of `FerrofinTranscodeJobs`, in table order.
macro_rules! columns {
    () => {
        r#""OutputId", "PlaySessionId", "DeviceId", "UserId",
    "OwnerInstanceId", "FencingToken", "State", "LeaseExpiresAtMs", "HeartbeatAtMs",
    "StartedAtMs", "LastSegmentAtMs", "CompletedSegment", "StagingDir", "PlaylistPath",
    "ArgsHash", "SupersededBy", "Error""#
    };
}

/// Claims `job.output_id` for `owner`, returning the new fence, or `None` when
/// another owner's unexpired lease holds it.
///
/// A takeover keeps the previous `CompletedSegment` and `StartedAtMs`: a
/// successor resumes at the handoff cursor and never rewrites an already
/// published segment number. Every acquire bumps the fence.
///
/// # Errors
/// A database error.
pub async fn acquire(
    conn: &mut Conn<'_>,
    job: &TranscodeJob,
    owner: &str,
    ttl_ms: i64,
) -> Result<Option<i64>> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinTranscodeJobs"
               ("OutputId", "PlaySessionId", "DeviceId", "UserId", "OwnerInstanceId",
                "FencingToken", "State", "LeaseExpiresAtMs", "HeartbeatAtMs", "StartedAtMs",
                "LastSegmentAtMs", "CompletedSegment", "StagingDir", "PlaylistPath",
                "ArgsHash", "SupersededBy", "Error")
           VALUES (?1, ?2, ?3, ?4, ?5, 1, 'starting', "#,
        now_ms_sql!(),
        r#" + ?6, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#", NULL, -1, ?7, ?8, ?9, NULL, NULL)
           ON CONFLICT ("OutputId") DO UPDATE SET
               "PlaySessionId"    = excluded."PlaySessionId",
               "DeviceId"         = excluded."DeviceId",
               "UserId"           = excluded."UserId",
               "OwnerInstanceId"  = excluded."OwnerInstanceId",
               "FencingToken"     = "FerrofinTranscodeJobs"."FencingToken" + 1,
               "State"            = excluded."State",
               "LeaseExpiresAtMs" = excluded."LeaseExpiresAtMs",
               "HeartbeatAtMs"    = excluded."HeartbeatAtMs",
               "StagingDir"       = excluded."StagingDir",
               "PlaylistPath"     = excluded."PlaylistPath",
               "ArgsHash"         = excluded."ArgsHash",
               "SupersededBy"     = NULL,
               "Error"            = NULL
            WHERE "FerrofinTranscodeJobs"."OwnerInstanceId" IS NULL
               OR "FerrofinTranscodeJobs"."LeaseExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#"
           RETURNING "FencingToken""#
    );
    sql::query_scalar::<i64>(SQL)
        .bind(&job.output_id)
        .bind(job.play_session_id.as_deref())
        .bind(job.device_id.as_deref())
        .bind(job.user_id.as_deref())
        .bind(owner)
        .bind(ttl_ms)
        .bind(&job.staging_dir)
        .bind(&job.playlist_path)
        .bind(job.args_hash.as_deref())
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Renews the lease and heartbeat for the current `(owner, token)` while the
/// job is starting or running; `false` means the fence was lost and the owner
/// must stop.
///
/// # Errors
/// A database error.
pub async fn renew(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    ttl_ms: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "LeaseExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1
            WHERE "OutputId" = ?2 AND "OwnerInstanceId" = ?3 AND "FencingToken" = ?4
              AND "State" IN ('starting', 'running')
              AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(ttl_ms)
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Records `segment` as published and renews the lease, fenced on
/// `(owner, token)` and an unexpired lease. A zero-row update is a stale owner
/// whose staged segment must be discarded.
///
/// # Errors
/// A database error.
pub async fn publish_segment(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    segment: i64,
    ttl_ms: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = 'running', "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "LeaseExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1, "CompletedSegment" = ?2, "LastSegmentAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?3 AND "OwnerInstanceId" = ?4 AND "FencingToken" = ?5
              AND "State" IN ('starting', 'running')
              AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(ttl_ms)
        .bind(segment)
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Renews the lease and, when `completed_segment` is set, records it as the
/// last published segment in the same fenced update.
///
/// # Errors
/// A database error.
pub async fn heartbeat(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    completed_segment: Option<i64>,
    ttl_ms: i64,
) -> Result<bool> {
    match completed_segment {
        Some(segment) => publish_segment(conn, output_id, owner, token, segment, ttl_ms).await,
        None => renew(conn, output_id, owner, token, ttl_ms).await,
    }
}

/// Commits the handoff cursor: `State = 'handoff'`, the last completed segment,
/// and a renewed lease so the row survives until the successor reads it.
/// `false` means the fence was lost.
///
/// # Errors
/// A database error.
pub async fn handoff(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    completed_segment: i64,
    ttl_ms: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = 'handoff', "CompletedSegment" = ?1, "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "LeaseExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?2
            WHERE "OutputId" = ?3 AND "OwnerInstanceId" = ?4 AND "FencingToken" = ?5
              AND "State" IN ('starting', 'running', 'handoff')
              AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(completed_segment)
        .bind(ttl_ms)
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Ends a job with `state` (`finished`/`failed`) and `error`; `false` means
/// the fence was lost.
///
/// # Errors
/// A database error.
pub async fn finish(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    state: &str,
    error: Option<&str>,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = ?1, "Error" = ?2, "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?3 AND "OwnerInstanceId" = ?4 AND "FencingToken" = ?5
              AND "State" IN ('starting', 'running')
              AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(state)
        .bind(error)
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Releases a job's lease; the row (and its handoff cursor) stays for the
/// successor. `false` means the fence was lost.
///
/// Deliberately fences on `(owner, token)` only, not lease expiry: a draining
/// owner may release its own expired row so a successor sees it free without
/// waiting for a sweep. A stale owner after takeover has a different token, so
/// it still matches nothing.
///
/// # Errors
/// A database error.
pub async fn release(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
) -> Result<bool> {
    Ok(sql::query(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "OwnerInstanceId" = NULL, "LeaseExpiresAtMs" = 0
            WHERE "OutputId" = ?1 AND "OwnerInstanceId" = ?2 AND "FencingToken" = ?3"#,
    )
    .bind(output_id)
    .bind(owner)
    .bind(token)
    .execute(&mut *conn)
    .await
    .map_err(DbError::from)?
    .rows_affected()
        == 1)
}

/// The job row, if any.
///
/// # Errors
/// A database error.
pub async fn by_id(conn: &mut Conn<'_>, output_id: &str) -> Result<Option<TranscodeJob>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinTranscodeJobs" WHERE "OutputId" = ?1"#
    );
    sql::query_as::<TranscodeJob>(SQL)
        .bind(output_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Every job currently owned by `owner`, ordered by output id.
///
/// # Errors
/// A database error.
pub async fn owned(conn: &mut Conn<'_>, owner: &str) -> Result<Vec<TranscodeJob>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinTranscodeJobs"
            WHERE "OwnerInstanceId" = ?1 ORDER BY "OutputId""#
    );
    sql::query_as::<TranscodeJob>(SQL)
        .bind(owner)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Marks the expired running jobs failed (their owner is gone); the row stays,
/// and a new owner can still acquire it because its lease is expired. Returns
/// how many.
///
/// # Errors
/// A database error.
pub async fn reap_expired(conn: &mut Conn<'_>) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = 'failed', "Error" = 'lease expired', "OwnerInstanceId" = NULL
            WHERE "LeaseExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#" AND "State" IN ('starting', 'running')"#
    );
    Ok(sql::query(SQL)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Expires one job's lease on the database clock (test/admin helper).
///
/// # Errors
/// A database error.
pub async fn expire_lease(conn: &mut Conn<'_>, output_id: &str) -> Result<u64> {
    Ok(sql::query(
        r#"UPDATE "FerrofinTranscodeJobs" SET "LeaseExpiresAtMs" = 0
            WHERE "OutputId" = ?1"#,
    )
    .bind(output_id)
    .execute(&mut *conn)
    .await
    .map_err(DbError::from)?
    .rows_affected())
}
