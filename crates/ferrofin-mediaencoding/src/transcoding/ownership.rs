//! Transcode ownership rows on PostgreSQL (`FerrofinTranscodeJobs`, HA-11).
//!
//! Before an ffmpeg job starts, the manager takes the output's ownership row
//! with a fencing token; heartbeats renew it and record the last segment the
//! job published; stopping it finishes and releases the row. A stale owner's
//! fenced updates change nothing. On SQLite (no ownership attached) every path
//! stays the single-process registry (`docs/investigations/
//! postgres-ha-state-design.md`, section 4.10).

use ferrofin_db::cluster_transcodes::{self, TranscodeJob};
use ferrofin_db::{Database, DbError};
use ferrofin_traits::error::ServiceError;

/// How long a transcode ownership lease lasts without a heartbeat. Short so a
/// crashed pod's job is recoverable quickly; renewed well inside it.
pub const TRANSCODE_OWNERSHIP_TTL_MS: i64 = 10_000;

/// The pod's handle on the transcode ownership table.
#[derive(Debug, Clone)]
pub struct TranscodeOwnership {
    db: std::sync::Arc<Database>,
    owner: String,
    ttl_ms: i64,
}

impl TranscodeOwnership {
    /// Ownership rows owned by `owner` (the same instance id the pod's leases
    /// and presence use).
    #[must_use]
    pub fn new(db: Database, owner: impl Into<String>) -> Self {
        Self {
            db: std::sync::Arc::new(db),
            owner: owner.into(),
            ttl_ms: TRANSCODE_OWNERSHIP_TTL_MS,
        }
    }

    /// The pod id written into `OwnerInstanceId`.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Marks expired `starting`/`running` rows failed and frees them for
    /// takeover.
    ///
    /// # Errors
    /// A database error.
    pub async fn reap_expired(&self) -> Result<u64, DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::reap_expired(&mut connection).await
    }

    /// Claims the output for this pod, returning its fencing token, or `None`
    /// when another pod's unexpired lease holds it.
    ///
    /// # Errors
    /// A database error.
    pub async fn acquire(&self, job: &TranscodeJob) -> Result<Option<OwnedTranscode>, DbError> {
        let mut connection = self.db.writer().acquire().await?;
        let token =
            cluster_transcodes::acquire(&mut connection, job, &self.owner, self.ttl_ms).await?;
        Ok(token.map(|token| OwnedTranscode {
            db: self.db.clone(),
            output_id: job.output_id.clone(),
            owner: self.owner.clone(),
            token,
            ttl_ms: self.ttl_ms,
        }))
    }
}

/// One job's held ownership row: output id, owner and fencing token.
#[derive(Debug, Clone)]
pub struct OwnedTranscode {
    db: std::sync::Arc<Database>,
    output_id: String,
    owner: String,
    token: i64,
    ttl_ms: i64,
}

impl OwnedTranscode {
    /// The output id and fence for logs and tests.
    #[must_use]
    pub fn output_id(&self) -> &str {
        &self.output_id
    }

    /// The monotonic fencing token.
    #[must_use]
    pub fn token(&self) -> i64 {
        self.token
    }

    /// Renews the lease and records the last published segment when known.
    ///
    /// # Errors
    /// A database error.
    pub async fn heartbeat(&self, completed_segment: Option<i64>) -> Result<bool, DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::heartbeat(
            &mut connection,
            &self.output_id,
            &self.owner,
            self.token,
            completed_segment,
            self.ttl_ms,
        )
        .await
    }

    /// Records `segment` as published in a fenced update; `false` means the
    /// fence was lost and the segment must be discarded.
    ///
    /// # Errors
    /// A database error.
    pub async fn publish_segment(&self, segment: i64) -> Result<bool, DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::publish_segment(
            &mut connection,
            &self.output_id,
            &self.owner,
            self.token,
            segment,
            self.ttl_ms,
        )
        .await
    }

    /// Ends the job (`finished`/`failed`); `false` means the fence was lost.
    ///
    /// # Errors
    /// A database error.
    pub async fn finish(&self, state: &str, error: Option<&str>) -> Result<bool, DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::finish(
            &mut connection,
            &self.output_id,
            &self.owner,
            self.token,
            state,
            error,
        )
        .await
    }

    /// Releases the lease (the row and handoff cursor remain).
    ///
    /// # Errors
    /// A database error.
    pub async fn release(&self) -> Result<bool, DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::release(&mut connection, &self.output_id, &self.owner, self.token).await
    }

    /// Ends the job and releases its lease, logging any database failure
    /// without masking the caller's teardown.
    pub async fn finish_and_release(self, state: &str, error: Option<&str>) {
        if let Err(err) = self.finish(state, error).await {
            tracing::warn!(%err, output_id = %self.output_id, "transcode ownership finish failed");
        }
        if let Err(err) = self.release().await {
            tracing::warn!(%err, output_id = %self.output_id, "transcode ownership release failed");
        }
    }
}

/// Builds the ownership row for a transcode output path and its request facts.
#[must_use]
pub fn job_for_output(
    output_path: &std::path::Path,
    play_session_id: Option<&str>,
    device_id: Option<&str>,
    user_id: Option<&str>,
    args_hash: Option<&str>,
) -> Option<TranscodeJob> {
    let output_id = output_path.file_stem()?.to_str()?.to_owned();
    let staging_dir = output_path
        .parent()
        .map_or_default(|parent| parent.to_string_lossy().into_owned());
    Some(TranscodeJob {
        output_id,
        play_session_id: play_session_id
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        device_id: device_id.filter(|s| !s.is_empty()).map(ToOwned::to_owned),
        user_id: user_id.map(ToOwned::to_owned),
        staging_dir,
        playlist_path: output_path.to_string_lossy().into_owned(),
        args_hash: args_hash.map(ToOwned::to_owned),
        ..TranscodeJob::default()
    })
}

/// A stable hash of one job's ffmpeg arguments, so an identical request can
/// attach to the same ownership row.
#[must_use]
pub fn args_hash(arguments: &[String]) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let mut hasher = Sha256::new();
    for arg in arguments {
        hasher.update(arg.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// A failed ownership operation as a typed service error.
#[must_use]
pub fn ownership_error(action: &str, error: &DbError) -> ServiceError {
    ServiceError::backend(format!("transcode ownership {action}: {error}"))
}
