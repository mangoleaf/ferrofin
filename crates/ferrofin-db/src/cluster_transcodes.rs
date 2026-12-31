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
    /// The durable assignment mailbox for a remotely placed job: an allowlist
    /// projection of the request (`None` for a local job).
    pub request_json: Option<String>,
    /// The last pod that owned/adopted the row, kept across release so a retry
    /// can rotate past a pod that failed after adoption.
    pub last_owner_instance_id: Option<String>,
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

/// What a request for an output should do with its row (DT-07, design 4.4).
///
/// The rule is one line: **a retry restarts the same generation's work; a
/// takeover fences the old generation and starts a new one**. A `starting` row
/// whose process never existed may be retried; a `running` row is never retried
/// in place, because its ffmpeg may still exist and only a fenced takeover may
/// start again. A `handoff` row is acquired immediately at `HandoffSegment + 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    /// An unexpired owner holds the row: wait for its segment, never start.
    Attach,
    /// `starting`, no process, lease expired: the retry may start it.
    Retry,
    /// `running` (or a process exists), lease expired: only the takeover path
    /// may start, resuming at the committed segment + 1.
    Takeover,
    /// Drained: a successor acquires at once and resumes at the handoff
    /// boundary + 1.
    ResumeHandoff,
    /// `finished`/`failed`: serve its files until retention, then reap.
    Terminal,
}

/// Classifies `row` for a request at `now_ms` (DT-07, design section 4.4).
#[must_use]
pub fn retry_decision(row: &TranscodeJob, now_ms: i64) -> RetryDecision {
    match row.state.as_str() {
        "handoff" => return RetryDecision::ResumeHandoff,
        "finished" | "failed" => return RetryDecision::Terminal,
        _ => {}
    }
    let leased = row.owner_instance_id.is_some() && row.lease_expires_at_ms > now_ms;
    if leased {
        return RetryDecision::Attach;
    }
    if row.state == "starting" && row.process_id.is_none() {
        RetryDecision::Retry
    } else {
        RetryDecision::Takeover
    }
}

/// Every column of `FerrofinTranscodeJobs`, in projection order.
macro_rules! columns {
    () => {
        r#""OutputId", "HashVersion", "OutputKind", "Encodes", "Hardware", "SegmentContainer",
    "SegmentExtension", "PlaySessionId", "DeviceId", "UserId", "ItemId", "MediaSourceId",
    "LiveStreamId", "OwnerInstanceId", "FencingToken", "State", "LeaseExpiresAtMs",
    "HeartbeatAtMs", "StartedAtMs", "ProcessId", "LastSegmentAtMs", "RunStartSegment",
    "CompletedSegment", "HandoffSegment", "StagingDir", "PlaylistPath", "InitPath",
    "ArgsHash", "SupersededBy", "Error", "RequestJson", "LastOwnerInstanceId", "Attempt",
    "CreatedAtMs", "UpdatedAtMs""#
    };
}

/// Takes the per-output database lock for the rest of the current transaction
/// (PostgreSQL transaction advisory lock; SQLite's `BEGIN IMMEDIATE` writer
/// transaction already serialises every writer). Acquire/claim and the sweep's
/// check-and-rename transactions take it so a reap cannot race an acquisition.
///
/// # Errors
/// A database error.
pub async fn lock_output(conn: &mut Conn<'_>, output_id: &str) -> Result<()> {
    if conn.backend() == crate::sql::Backend::Postgres {
        sql::query("SELECT pg_advisory_xact_lock(?1)")
            .bind(output_lock_key(output_id))
            .execute(&mut *conn)
            .await
            .map_err(DbError::from)?;
    }
    Ok(())
}

/// A stable 64-bit key for one output's advisory lock, distinct from the
/// database-wide writer lock and the bus publish lock by its FNV-1a seed.
fn output_lock_key(output_id: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ 0x4f55_5450_5554_4c4b;
    for byte in output_id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    i64::from_ne_bytes(hash.to_ne_bytes())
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
                "RequestJson", "LastOwnerInstanceId", "Attempt", "CreatedAtMs", "UpdatedAtMs")
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 1, 'starting',
                   "#,
        now_ms_sql!(),
        r#" + ?15, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#", NULL, NULL, 0, -1, NULL, ?16, ?17, ?18, ?19, NULL, NULL, ?20, ?14, 0, "#,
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
               "RequestJson"      = excluded."RequestJson",
               "LastOwnerInstanceId" = excluded."LastOwnerInstanceId",
               "Attempt"          = "FerrofinTranscodeJobs"."Attempt" + 1,
               "UpdatedAtMs"      = excluded."UpdatedAtMs"
            WHERE ("FerrofinTranscodeJobs"."State" IN ('starting', 'running')
                   AND ("FerrofinTranscodeJobs"."OwnerInstanceId" IS NULL
                        OR "FerrofinTranscodeJobs"."LeaseExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#"))
               OR "FerrofinTranscodeJobs"."State" = 'handoff'
               OR "FerrofinTranscodeJobs"."State" IN ('finished', 'failed')
           RETURNING "FencingToken", "RunStartSegment", "CompletedSegment""#
    );
    lock_output(conn, &job.output_id).await?;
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
        .bind(job.request_json.as_deref())
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
        .map(|row| row.map(AcquiredJob::from))
}

/// Takes the cluster-wide admission lock for the rest of the transaction
/// (PostgreSQL transaction advisory lock; SQLite's `BEGIN IMMEDIATE` writer
/// transaction already serialises every writer). Admission counts and the
/// acquire of the new row share one transaction under it, so two pods cannot
/// both pass the server or per-user cap.
///
/// # Errors
/// A database error.
pub async fn lock_admission(conn: &mut Conn<'_>) -> Result<()> {
    if conn.backend() == crate::sql::Backend::Postgres {
        sql::query("SELECT pg_advisory_xact_lock(?1)")
            .bind(0x4F4C_4455_4144_4D54_i64)
            .execute(&mut *conn)
            .await
            .map_err(DbError::from)?;
    }
    Ok(())
}

/// One userless/one-user admission picture across the cluster's active rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct ActiveCounts {
    /// Active encode jobs (every owner) holding a server slot.
    pub active_jobs: i64,
    /// Active encode jobs of the requested user (`0` for a userless API key).
    pub active_user_jobs: i64,
}

/// Counts the active encode jobs (unexpired lease, re-encoding) other than
/// `exclude_output` across every pod, on the database clock. Admission checks
/// these under [`lock_admission`] before acquiring a row.
///
/// # Errors
/// A database error.
pub async fn active_counts(
    conn: &mut Conn<'_>,
    user_id: Option<&str>,
    exclude_output: &str,
) -> Result<ActiveCounts> {
    const SQL: &str = concat!(
        r#"SELECT COUNT(*) AS "ActiveJobs",
                  COALESCE(SUM(CASE WHEN ?2 IS NOT NULL AND "UserId" = ?2 THEN 1 ELSE 0 END), 0) AS "ActiveUserJobs"
           FROM "FerrofinTranscodeJobs"
           WHERE "OutputId" <> ?1
             AND "Encodes" = 1
             AND "OwnerInstanceId" IS NOT NULL
             AND "State" IN ('starting', 'running', 'handoff')
             AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!()
    );
    let counts = sql::query_as::<ActiveCounts>(SQL)
        .bind(exclude_output)
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)?;
    Ok(ActiveCounts {
        active_jobs: counts.active_jobs,
        active_user_jobs: counts.active_user_jobs.max(0),
    })
}

/// The rows assigned to `owner` whose mailbox is still unclaimed and whose
/// assignment lease has not expired, for the placement worker.
///
/// # Errors
/// A database error.
pub async fn pending_assignments(conn: &mut Conn<'_>, owner: &str) -> Result<Vec<TranscodeJob>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinTranscodeJobs"
           WHERE "OwnerInstanceId" = ?1
             AND "State" = 'starting'
             AND "ProcessId" IS NULL
             AND "RequestJson" IS NOT NULL
             AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!(),
        r#"
           ORDER BY "OutputId""#
    );
    sql::query_as::<TranscodeJob>(SQL)
        .bind(owner)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// The fence/cursor returned when a pod adopts its assigned row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdoptedAssignment {
    /// The assignment's fence.
    pub fence: i64,
    /// The first segment this generation may write.
    pub run_start_segment: i64,
    /// The committed cursor inherited from the previous generation.
    pub completed_segment: i64,
}

/// Adopts the assignment row `(output_id, owner, token)` exactly once: clears
/// its `RequestJson` mailbox, renews its lease and returns its fence/cursor.
/// `None` when the assignment expired, was taken over, or another worker
/// already claimed the mailbox.
///
/// # Errors
/// A database error.
pub async fn adopt_assignment(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    ttl_ms: i64,
) -> Result<Option<AdoptedAssignment>> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "RequestJson" = NULL, "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#", "LeaseExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1, "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?2 AND "OwnerInstanceId" = ?3 AND "FencingToken" = ?4
              AND "State" = 'starting' AND "ProcessId" IS NULL
              AND "RequestJson" IS NOT NULL
              AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!(),
        r#"
            RETURNING "FencingToken", "RunStartSegment", "CompletedSegment""#
    );
    sql::query_as::<AcquiredJobRow>(SQL)
        .bind(ttl_ms)
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
        .map(|row| {
            row.map(|row| AdoptedAssignment {
                fence: row.fence,
                run_start_segment: row.run_start_segment,
                completed_segment: row.completed_segment,
            })
        })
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

/// Reconciles the row's effective job metadata with the chosen pod's re-plan
/// during adoption: hardware/copy flags, container, ids and the planned
/// argument hash. Fenced on the assignment's `(owner, token)` while still
/// unstarted (`starting`, no process). `false` means the fence was lost.
///
/// # Errors
/// A database error.
pub async fn set_adopted_metadata(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    job: &TranscodeJob,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "HashVersion" = ?1, "OutputKind" = ?2, "Encodes" = ?3, "Hardware" = ?4,
                  "SegmentContainer" = ?5, "SegmentExtension" = ?6, "PlaySessionId" = ?7,
                  "DeviceId" = ?8, "UserId" = ?9, "ItemId" = ?10, "MediaSourceId" = ?11,
                  "LiveStreamId" = ?12, "ArgsHash" = ?13, "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?14 AND "OwnerInstanceId" = ?15 AND "FencingToken" = ?16
              AND "State" = 'starting' AND "ProcessId" IS NULL"#
    );
    Ok(sql::query(SQL)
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
        .bind(job.args_hash.as_deref())
        .bind(output_id)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Renews an **unclaimed assignment** only: the row must still carry its
/// mailbox (`RequestJson IS NOT NULL`), be `starting` with no process and an
/// unexpired lease. Once the chosen pod adopts the mailbox this matches nothing,
/// so a renewal task can never keep a pending assignment alive after adoption.
///
/// # Errors
/// A database error.
pub async fn renew_assignment(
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
              AND "State" = 'starting' AND "ProcessId" IS NULL
              AND "RequestJson" IS NOT NULL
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

/// Expires one assigned/adopted generation that did not start in time, fenced
/// on `(owner, token)`, so the requester's retry re-acquires `Fence + 1` on the
/// next candidate instead of attaching to the hung pod's row. `false` means the
/// fence was already lost/changed (nothing changed).
///
/// # Errors
/// A database error.
pub async fn expire_assignment(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
    error: &str,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = 'failed', "Error" = ?1, "LeaseExpiresAtMs" = 0,
                  "RequestJson" = NULL, "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "OutputId" = ?2 AND "OwnerInstanceId" = ?3 AND "FencingToken" = ?4
              AND "State" IN ('starting', 'running')"#
    );
    Ok(sql::query(SQL)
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
              SET "State" = ?1, "Error" = ?2, "ProcessId" = NULL, "RequestJson" = NULL,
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

/// Gives an acquired row back without ending the output: the owner is cleared,
/// the lease zeroed, the process id cleared and the state is `starting` again,
/// so the next request acquires at once. Used when a start cannot proceed under
/// the fence it got. `false` means the fence was lost.
///
/// # Errors
/// A database error.
pub async fn abandon(
    conn: &mut Conn<'_>,
    output_id: &str,
    owner: &str,
    token: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = 'starting', "OwnerInstanceId" = NULL, "LeaseExpiresAtMs" = 0,
                  "ProcessId" = NULL, "RequestJson" = NULL, "UpdatedAtMs" = "#,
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
                  "RequestJson" = NULL, "UpdatedAtMs" = "#,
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

/// The job row, if any, locked for the rest of the transaction on PostgreSQL
/// (`SELECT ... FOR UPDATE`), so a concurrent heartbeat or reclaim waits for
/// the drain's handoff to commit; on SQLite the writer transaction already
/// serialises every write.
///
/// # Errors
/// A database error.
pub async fn by_id_for_update(
    conn: &mut Conn<'_>,
    output_id: &str,
) -> Result<Option<TranscodeJob>> {
    const SQLITE: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinTranscodeJobs" WHERE "OutputId" = ?1"#
    );
    const POSTGRES: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinTranscodeJobs" WHERE "OutputId" = $1 FOR UPDATE"#
    );
    sql::query_as::<TranscodeJob>(SQLITE)
        .on_postgres(POSTGRES)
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

/// Rows assigned to a pod but not yet running (starting, no process id, an
/// unexpired lease), for the DT-11 queue-depth gauge.
///
/// # Errors
/// A database error.
pub async fn queue_depth(conn: &mut Conn<'_>) -> Result<i64> {
    const SQL: &str = concat!(
        r#"SELECT COUNT(*) FROM "FerrofinTranscodeJobs"
           WHERE "State" = 'starting'
             AND "ProcessId" IS NULL
             AND "OwnerInstanceId" IS NOT NULL
             AND "LeaseExpiresAtMs" > "#,
        now_ms_sql!()
    );
    sql::query_scalar::<i64>(SQL)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)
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

/// Every job row, ordered by output id, for the cleanup sweep.
///
/// # Errors
/// A database error.
pub async fn all(conn: &mut Conn<'_>) -> Result<Vec<TranscodeJob>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinTranscodeJobs" ORDER BY "OutputId""#
    );
    sql::query_as::<TranscodeJob>(SQL)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Deletes a terminal row whose staging is gone. Only the retention sweep calls
/// it, after removing the output's directory: a row whose files could not be
/// removed stays so the next sweep retries. Returns whether it went.
///
/// # Errors
/// A database error.
pub async fn delete_terminal(conn: &mut Conn<'_>, output_id: &str) -> Result<bool> {
    const SQL: &str = r#"DELETE FROM "FerrofinTranscodeJobs"
            WHERE "OutputId" = ?1 AND "State" IN ('finished', 'failed')
              AND "OwnerInstanceId" IS NULL"#;
    Ok(sql::query(SQL)
        .bind(output_id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Temporarily claims a terminal row for the cleanup sweep: `State = 'reaping'`
/// so no concurrent `acquire` can start a generation under a directory being
/// removed. Only matches the exact terminal `(fence, attempt)` still at or past
/// its lease and unowned; returns whether the transition happened.
///
/// # Errors
/// A database error.
pub async fn begin_reap(
    conn: &mut Conn<'_>,
    output_id: &str,
    fence: i64,
    attempt: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = 'reaping'
            WHERE "OutputId" = ?1 AND "FencingToken" = ?2 AND "Attempt" = ?3
              AND "State" IN ('finished', 'failed')
              AND "OwnerInstanceId" IS NULL
              AND "LeaseExpiresAtMs" <= "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(output_id)
        .bind(fence)
        .bind(attempt)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Deletes a row the sweep claimed with [`begin_reap`], only if it is still
/// the same reaping `(fence, attempt)`.
///
/// # Errors
/// A database error.
pub async fn finish_reap(
    conn: &mut Conn<'_>,
    output_id: &str,
    fence: i64,
    attempt: i64,
) -> Result<bool> {
    const SQL: &str = r#"DELETE FROM "FerrofinTranscodeJobs"
            WHERE "OutputId" = ?1 AND "State" = 'reaping'
              AND "FencingToken" = ?2 AND "Attempt" = ?3"#;
    Ok(sql::query(SQL)
        .bind(output_id)
        .bind(fence)
        .bind(attempt)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Restores a reaping row to its previous terminal state after the sweep could
/// not remove its directory.
///
/// # Errors
/// A database error.
pub async fn restore_reaped(
    conn: &mut Conn<'_>,
    output_id: &str,
    fence: i64,
    attempt: i64,
    state: &str,
) -> Result<bool> {
    const SQL: &str = r#"UPDATE "FerrofinTranscodeJobs"
              SET "State" = ?1
            WHERE "OutputId" = ?2 AND "State" = 'reaping'
              AND "FencingToken" = ?3 AND "Attempt" = ?4"#;
    Ok(sql::query(SQL)
        .bind(state)
        .bind(output_id)
        .bind(fence)
        .bind(attempt)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// One output's cross-pod consumer activity: active request marks summed over
/// every pod and the newest activity on the database clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterActivity {
    /// Active segment/playlist/progressive requests across all pods.
    pub active_requests: i64,
    /// Newest activity stamp across all pods, or `None` when no pod has read it.
    pub last_activity_at_ms: Option<i64>,
    /// The database clock at the read, so callers compare on one clock.
    pub now_ms: i64,
}

/// Records `instance_id`'s active request count and refreshes its activity
/// stamp for `output_id` (DT-08 cross-pod activity).
///
/// # Errors
/// A database error.
pub async fn record_activity(
    conn: &mut Conn<'_>,
    output_id: &str,
    instance_id: &str,
    active_requests: i64,
) -> Result<()> {
    record_activity_aged(conn, output_id, instance_id, active_requests, 0).await
}

/// Like [`record_activity`], with the activity stamped `age_ms` before the
/// database clock: the manager's controls loop syncs a job whose local last
/// activity may be older than its last sync, so an idle job does not look
/// freshly consumed to another pod's reaper.
///
/// # Errors
/// A database error.
pub async fn record_activity_aged(
    conn: &mut Conn<'_>,
    output_id: &str,
    instance_id: &str,
    active_requests: i64,
    age_ms: i64,
) -> Result<()> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinTranscodeActivity"
               ("OutputId", "InstanceId", "ActiveRequests", "LastActivityAtMs")
           VALUES (?1, ?2, ?3, "#,
        now_ms_sql!(),
        r#" - ?4)
           ON CONFLICT ("OutputId", "InstanceId") DO UPDATE SET
               "ActiveRequests" = excluded."ActiveRequests",
               "LastActivityAtMs" = CASE
                   WHEN "FerrofinTranscodeActivity"."LastActivityAtMs" > excluded."LastActivityAtMs"
                   THEN "FerrofinTranscodeActivity"."LastActivityAtMs"
                   ELSE excluded."LastActivityAtMs" END"#
    );
    let active = active_requests.max(0);
    // An active consumer keeps its stamp fresh on every sync: only a dead pod
    // stops syncing, so its stale count ages out with its stamp instead of
    // pinning an output for the activity retention.
    let effective_age = if active > 0 { 0 } else { age_ms.max(0) };
    sql::query(SQL)
        .bind(output_id)
        .bind(instance_id)
        .bind(active)
        .bind(effective_age)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?;
    Ok(())
}

/// Refreshes `instance_id`'s activity stamp for `output_id` without changing
/// its active count: a request served directly from the share by a pod that has
/// no local registry entry for the output still keeps the owner alive.
///
/// # Errors
/// A database error.
pub async fn touch_activity(conn: &mut Conn<'_>, output_id: &str, instance_id: &str) -> Result<()> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinTranscodeActivity"
               ("OutputId", "InstanceId", "ActiveRequests", "LastActivityAtMs")
           VALUES (?1, ?2, 0, "#,
        now_ms_sql!(),
        r#")
           ON CONFLICT ("OutputId", "InstanceId") DO UPDATE SET
               "LastActivityAtMs" = excluded."LastActivityAtMs""#
    );
    sql::query(SQL)
        .bind(output_id)
        .bind(instance_id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?;
    Ok(())
}

/// Reads `output_id`'s cluster-wide activity against the database clock.
///
/// # Errors
/// A database error.
pub async fn cluster_activity(conn: &mut Conn<'_>, output_id: &str) -> Result<ClusterActivity> {
    cluster_activity_within(conn, output_id, i64::MAX).await
}

/// Reads `output_id`'s activity against the database clock, counting an active
/// request only from a pod row whose activity stamp is no older than
/// `stale_after_ms` (a dead pod's leftover `ActiveRequests > 0` ages out with
/// its stamp instead of pinning the output).
///
/// # Errors
/// A database error.
pub async fn cluster_activity_within(
    conn: &mut Conn<'_>,
    output_id: &str,
    stale_after_ms: i64,
) -> Result<ClusterActivity> {
    const SQL: &str = r#"SELECT "ActiveRequests", "LastActivityAtMs"
           FROM "FerrofinTranscodeActivity" WHERE "OutputId" = ?1"#;
    #[derive(sqlx::FromRow)]
    struct Row {
        #[sqlx(rename = "ActiveRequests")]
        active_requests: i64,
        #[sqlx(rename = "LastActivityAtMs")]
        last_activity_at_ms: Option<i64>,
    }
    let rows = sql::query_as::<Row>(SQL)
        .bind(output_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::from)?;
    let now_ms = db_now_ms(conn).await?;
    let cutoff = now_ms.saturating_sub(stale_after_ms.max(0));
    let mut active_requests = 0_i64;
    let mut last_activity_at_ms = None;
    for row in rows {
        if let Some(last) = row.last_activity_at_ms {
            last_activity_at_ms =
                Some(last_activity_at_ms.map_or(last, |current: i64| current.max(last)));
            if last >= cutoff {
                active_requests = active_requests.saturating_add(row.active_requests);
            }
        }
    }
    Ok(ClusterActivity {
        active_requests,
        last_activity_at_ms,
        now_ms,
    })
}

/// Removes one pod's activity row for `output_id`.
///
/// # Errors
/// A database error.
pub async fn remove_activity(
    conn: &mut Conn<'_>,
    output_id: &str,
    instance_id: &str,
) -> Result<u64> {
    Ok(sql::query(
        r#"DELETE FROM "FerrofinTranscodeActivity"
            WHERE "OutputId" = ?1 AND "InstanceId" = ?2"#,
    )
    .bind(output_id)
    .bind(instance_id)
    .execute(&mut *conn)
    .await
    .map_err(DbError::from)?
    .rows_affected())
}

/// Removes every activity row of an output (its terminal row is being reaped).
///
/// # Errors
/// A database error.
pub async fn clear_activity(conn: &mut Conn<'_>, output_id: &str) -> Result<u64> {
    Ok(
        sql::query(r#"DELETE FROM "FerrofinTranscodeActivity" WHERE "OutputId" = ?1"#)
            .bind(output_id)
            .execute(&mut *conn)
            .await
            .map_err(DbError::from)?
            .rows_affected(),
    )
}

/// Deletes activity rows older than `retention_ms` on the database clock.
///
/// # Errors
/// A database error.
pub async fn prune_activity(conn: &mut Conn<'_>, retention_ms: i64) -> Result<u64> {
    Ok(sql::query(concat!(
        r#"DELETE FROM "FerrofinTranscodeActivity" WHERE "LastActivityAtMs" < "#,
        now_ms_sql!(),
        r#" - ?1"#
    ))
    .bind(retention_ms)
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
