//! The HA transcode-ownership table's SQL: owner, lease, fence, heartbeat,
//! generation and handoff cursor.
//!
//! The table is created by migration `0071_cluster_transcode_jobs.sql` and
//! expanded by `0073_transcode_generations.sql`; the runtime that drives it
//! lives in `ferrofin-mediaencoding` and `ferrofin-core`
//! (`docs/investigations/postgres-transcode-design.md`, sections 4-6).
//! Everything here runs through [`crate::sql`], so the same statements run on
//! SQLite and PostgreSQL, and every deadline is the database clock
//! ([`crate::dialect::now_ms`]).
//!
//! Every publish is fenced: an update matches `(OwnerInstanceId, FencingToken)`
//! and an unexpired lease, so a stale owner's segment marker updates nothing and
//! its staged segment is discarded (I3, HA-11, DT-03). A new acquisition is a
//! new generation: its fence grows by one and its `RunStartSegment` is the
//! previous `CompletedSegment + 1` (D4).

use crate::dialect::now_ms_sql;
use crate::sql::{self, Conn};
use crate::{DbError, Result};

/// One row of `FerrofinTranscodeJobs`.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct TranscodeJob {
    /// The deterministic planner output id.
    pub output_id: String,
    /// The planner output-hash version this row was written under (DT-15).
    pub hash_version: i64,
    /// `hls | hls-audio | progressive`.
    pub output_kind: String,
    /// Whether the job re-encodes (counts against a placement slot).
    pub encodes: i64,
    /// Whether the job holds a hardware-encoding slot (0 = software/copy).
    pub hardware: i64,
    /// The segment container (`ts`, `mp4`, ...).
    pub segment_container: String,
    /// The segment file extension (`.ts`, `.mp4`, ...).
    pub segment_extension: String,
    /// The session the transcode plays for.
    pub play_session_id: Option<String>,
    /// The device it plays on.
    pub device_id: Option<String>,
    /// The user it plays for, in Jellyfin's stored GUID form.
    pub user_id: Option<String>,
    /// The item being played, when known.
    pub item_id: Option<String>,
    /// The media source being played, when known.
    pub media_source_id: Option<String>,
    /// The live stream being played, when known.
    pub live_stream_id: Option<String>,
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
    /// The owner's ffmpeg pid, for diagnostics.
    pub process_id: Option<i64>,
    /// When the last segment was published, in database milliseconds.
    pub last_segment_at_ms: Option<i64>,
    /// The first segment of this generation.
    pub run_start_segment: i64,
    /// The last segment the owner published (-1 = none).
    pub completed_segment: i64,
    /// The resume boundary committed by a handoff.
    pub handoff_segment: Option<i64>,
    /// The generation's staging directory.
    pub staging_dir: String,
    /// Where the live playlist is published for this generation.
    pub playlist_path: String,
    /// This generation's fMP4 init path, when applicable.
    pub init_path: Option<String>,
    /// A hash of the ffmpeg arguments, so an identical request attaches.
    pub args_hash: Option<String>,
    /// The job that replaced it, if any.
    pub superseded_by: Option<String>,
    /// Why it failed, if it did.
    pub error: Option<String>,
    /// How many acquisitions this output has had.
    pub attempt: i64,
    /// When the row was first created, in database milliseconds.
    pub created_at_ms: i64,
    /// When the row was last updated, in database milliseconds.
    pub updated_at_ms: i64,
}

/// What a fenced segment publish did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The cursor advanced to the published segment.
    Published,
    /// The same live owner already committed this segment (or a higher one):
    /// a concurrent publish or a re-acquire below the cursor, not fence loss.
    Noop,
    /// The fence is gone (owner/token/state/lease): the caller must stop.
    LostFence,
}

/// The fence and resume cursor returned by [`acquire`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcquiredJob {
    /// The monotonic fence of the new generation.
    pub fence: i64,
    /// The first segment this generation may write (`CompletedSegment + 1`).
    pub run_start_segment: i64,
    /// The committed segment cursor inherited from the previous generation.
    pub completed_segment: i64,
}

/// Every column of `FerrofinTranscodeJobs`, in projection order.
macro_rules! columns {
    () => {
        r#""OutputId", "HashVersion", "OutputKind", "Encodes", "Hardware", "SegmentContainer",
    "SegmentExtension", "PlaySessionId", "DeviceId", "UserId", "ItemId", "MediaSourceId",
    "LiveStreamId", "OwnerInstanceId", "FencingToken", "State", "LeaseExpiresAtMs",
    "HeartbeatAtMs", "StartedAtMs", "ProcessId", "LastSegmentAtMs", "RunStartSegment",
    "CompletedSegment", "HandoffSegment", "StagingDir", "PlaylistPath", "InitPath",
    "ArgsHash", "SupersededBy", "Error", "Attempt", "CreatedAtMs", "UpdatedAtMs""#
    };
}

/// Claims `job.output_id` for `owner`, returning the new generation's fence
/// and resume cursor, or `None` when another owner's unexpired lease holds it
/// (or this owner already holds it).
///
/// A takeover keeps the previous `CompletedSegment` as its cursor and sets
/// `RunStartSegment = CompletedSegment + 1`: a successor never rewrites an
/// already published segment number. Every acquire bumps the fence.
///
/// # Errors
/// A database error.
pub async fn acquire(
    conn: &mut Conn<'_>,
    job: &TranscodeJob,
    owner: &str,
    ttl_ms: i64,
) -> Result<Option<AcquiredJob>> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinTranscodeJobs"
               ("OutputId", "HashVersion", "OutputKind", "Encodes", "Hardware", "SegmentContainer",
                "SegmentExtension", "PlaySessionId", "DeviceId", "UserId", "ItemId",
                "MediaSourceId", "LiveStreamId", "OwnerInstanceId", "FencingToken", "State",
                "LeaseExpiresAtMs", "HeartbeatAtMs", "StartedAtMs", "ProcessId",
                "LastSegmentAtMs", "RunStartSegment", "CompletedSegment", "HandoffSegment",
                "StagingDir", "PlaylistPath", "InitPath", "ArgsHash", "SupersededBy", "Error",
                "Attempt", "CreatedAtMs", "UpdatedAtMs")
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 1, 'starting',
                   "#,
        now_ms_sql!(),
        r#" + ?15, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#", NULL, NULL, 0, -1, NULL, ?16, ?17, ?18, ?19, NULL, NULL, 0, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#")
           ON CONFLICT ("OutputId") DO UPDATE SET
               "HashVersion"      = excluded."HashVersion",
               "OutputKind"       = excluded."OutputKind",
               "Encodes"          = excluded."Encodes",
               "Hardware"         = excluded."Hardware",
               "SegmentContainer" = excluded."SegmentContainer",
               "SegmentExtension" = excluded."SegmentExtension",
               "PlaySessionId"    = excluded."PlaySessionId",
               "DeviceId"         = excluded."DeviceId",
               "UserId"           = excluded."UserId",
               "ItemId"           = excluded."ItemId",
               "MediaSourceId"    = excluded."MediaSourceId",
               "LiveStreamId"     = excluded."LiveStreamId",
               "OwnerInstanceId"  = excluded."OwnerInstanceId",
               "FencingToken"     = "FerrofinTranscodeJobs"."FencingToken" + 1,
               "State"            = 'starting',
               "LeaseExpiresAtMs" = excluded."LeaseExpiresAtMs",
               "HeartbeatAtMs"    = excluded."HeartbeatAtMs",
               "StartedAtMs"      = excluded."StartedAtMs",
               "ProcessId"        = NULL,
               "RunStartSegment"  = "FerrofinTranscodeJobs"."CompletedSegment" + 1,
               "HandoffSegment"   = NULL,
               "StagingDir"       = excluded."StagingDir",
               "PlaylistPath"     = excluded."PlaylistPath",
               "InitPath"         = excluded."InitPath",
               "ArgsHash"         = excluded."ArgsHash",
               "SupersededBy"     = NULL,
               "Error"            = NULL,
               "Attempt"          = "FerrofinTranscodeJobs"."Attempt" + 1,
               "UpdatedAtMs"      = excluded."UpdatedAtMs"
            WHERE "FerrofinTranscodeJobs"."OwnerInstanceId" IS NULL
               OR "FerrofinTranscodeJobs"."LeaseExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#"
               OR "FerrofinTranscodeJobs"."State" IN ('finished', 'failed')
           RETURNING "FencingToken", "RunStartSegment", "CompletedSegment""#
    );
    sql::query_as::<AcquiredJobRow>(SQL)
        .bind(&job.output_id)
        .bind(job.hash_version)
        .bind(&job.output_kind)
        .bind(job.encodes)
        .bind(job.hardware)
        .bind(&job.segment_container)
        .bind(&job.segment_extension)
        .bind(job.play_session_id.as_deref())
        .bind(job.device_id.as_deref())
        .bind(job.user_id.as_deref())
        .bind(job.item_id.as_deref())
        .bind(job.media_source_id.as_deref())
        .bind(job.live_stream_id.as_deref())
        .bind(owner)
        .bind(ttl_ms)
        .bind(&job.staging_dir)
        .bind(&job.playlist_path)
        .bind(job.init_path.as_deref())
        .bind(job.args_hash.as_deref())
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
        .map(|row| row.map(AcquiredJob::from))
}

/// The `RETURNING` row of [`acquire`].
#[derive(sqlx::FromRow)]
struct AcquiredJobRow {
    #[sqlx(rename = "FencingToken")]
    fence: i64,
    #[sqlx(rename = "RunStartSegment")]
    run_start_segment: i64,
    #[sqlx(rename = "CompletedSegment")]
    completed_segment: i64,
}

impl From<AcquiredJobRow> for AcquiredJob {
    fn from(row: AcquiredJobRow) -> Self {
        Self {
            fence: row.fence,
            run_start_segment: row.run_start_segment,
            completed_segment: row.completed_segment,
        }
    }
}

/// Names `token`'s generation for `output_id`: its staging directory, playlist
/// and init path. Fenced, so a stale owner cannot retarget a successor's
/// generation. `false` means the fence was lost.
///
/// # Errors
/// A database error.
pub async fn set_generation(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    staging_dir: &str,
    playlist_path: &str,
    init_path: Option<&str>,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "StagingDir" = ?1, "PlaylistPath" = ?2, "InitPath" = ?3, "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?4 AND "OwnerInstanceId" = ?5 AND "FencingToken" = ?6"#
    );
    Ok(sql::query(SQL)
        .bind(staging_dir)
        .bind(playlist_path)
        .bind(init_path)
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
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
        r#" + ?1, "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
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
/// `(owner, token)`, an unexpired lease and a monotonic cursor. A zero-row
/// update is a stale owner whose staged segment must be discarded.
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
) -> Result<PublishOutcome> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = 'running', "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "LeaseExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1, "CompletedSegment" = ?2, "LastSegmentAtMs" = "#,
        now_ms_sql!(),
        r#", "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?3 AND "OwnerInstanceId" = ?4 AND "FencingToken" = ?5
              AND "State" IN ('starting', 'running')
              AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!(),
        r#"
              AND "CompletedSegment" < ?2"#
    );
    let updated = sql::query(SQL)
        .bind(ttl_ms)
        .bind(segment)
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected();
    if updated == 1 {
        return Ok(PublishOutcome::Published);
    }
    // Zero rows has two very different causes: a concurrent publish or a
    // re-acquire below the cursor (same live fence, cursor already >= segment),
    // or a genuinely lost fence. Only the latter is a lost fence.
    let row = by_id(conn, output_id).await?;
    let now: i64 = sql::query_scalar::<i64>(concat!("SELECT ", now_ms_sql!()))
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)?;
    match row {
        Some(row)
            if row.owner_instance_id.as_deref() == Some(owner)
                && row.fencing_token == token
                && matches!(row.state.as_str(), "starting" | "running")
                && row.lease_expires_at_ms > now
                && row.completed_segment >= segment =>
        {
            Ok(PublishOutcome::Noop)
        }
        _ => Ok(PublishOutcome::LostFence),
    }
}

/// Records the owner's ffmpeg pid once it has spawned, fenced like every
/// ownership write.
///
/// # Errors
/// A database error.
pub async fn set_process_id(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    process_id: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "ProcessId" = ?1, "State" = 'running', "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?2 AND "OwnerInstanceId" = ?3 AND "FencingToken" = ?4
              AND "State" IN ('starting', 'running')
              AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(process_id)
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
        Some(segment) => Ok(
            publish_segment(conn, output_id, owner, token, segment, ttl_ms).await?
                != PublishOutcome::LostFence,
        ),
        None => renew(conn, output_id, owner, token, ttl_ms).await,
    }
}

/// Commits the handoff cursor: `State = 'handoff'`, the last completed segment
/// as both `CompletedSegment` and `HandoffSegment`, and a renewed lease so the
/// row survives until the successor reads it. `false` means the fence was
/// lost.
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
              SET "State" = 'handoff', "CompletedSegment" = ?1, "HandoffSegment" = ?1,
                  "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "LeaseExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?2, "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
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
              SET "State" = ?1, "Error" = ?2, "ProcessId" = NULL,
                  "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "UpdatedAtMs" = "#,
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
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "OwnerInstanceId" = NULL, "LeaseExpiresAtMs" = 0, "ProcessId" = NULL,
                  "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?1 AND "OwnerInstanceId" = ?2 AND "FencingToken" = ?3"#
    );
    Ok(sql::query(SQL)
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// The database clock in milliseconds, for SQL in the same transaction
/// (`acquire`'s WHERE clause reads entries at the same instant).
///
/// # Errors
/// A database error.
pub async fn db_now_ms(conn: &mut Conn<'_>) -> Result<i64> {
    sql::query_scalar::<i64>(concat!("SELECT ", now_ms_sql!()))
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)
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

/// One owner's active transcode load: rows in `starting`, `running` or
/// `handoff` with an unexpired lease that re-encode (hold a slot).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct OwnerLoad {
    /// `OwnerInstanceId`.
    pub owner_instance_id: String,
    /// Encode jobs holding a slot.
    pub active_jobs: i64,
    /// Hardware-encoding jobs holding a hardware slot.
    pub active_hw_jobs: i64,
}

/// Every owner's active encode-slot load, for placement (section 6.3).
///
/// # Errors
/// A database error.
pub async fn active_load(conn: &mut Conn<'_>) -> Result<Vec<OwnerLoad>> {
    const SQL: &str = concat!(
        r#"SELECT "OwnerInstanceId",
                  SUM(CASE WHEN "Encodes" = 1 THEN 1 ELSE 0 END) AS "ActiveJobs",
                  SUM(CASE WHEN "Encodes" = 1 AND "Hardware" = 1 THEN 1 ELSE 0 END) AS "ActiveHwJobs"
           FROM "FerrofinTranscodeJobs"
           WHERE "OwnerInstanceId" IS NOT NULL
             AND "State" IN ('starting', 'running', 'handoff')
             AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!(),
        r#"
           GROUP BY "OwnerInstanceId""#
    );
    sql::query_as::<OwnerLoad>(SQL)
        .fetch_all(&mut *conn)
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
              SET "State" = 'failed', "Error" = 'lease expired', "OwnerInstanceId" = NULL,
                  "ProcessId" = NULL, "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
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
