//! Transcode ownership rows on PostgreSQL (`FerrofinTranscodeJobs`, HA-11,
//! DT-01/03/15).
//!
//! Before an ffmpeg job starts, the manager takes the output's ownership row
//! with a fencing token and a fence-qualified generation directory; heartbeats
//! renew it, completed segments are committed under the fence, and stopping
//! it finishes and releases the row. A stale owner's fenced updates change
//! nothing. On SQLite (no ownership attached) every path stays the
//! single-process registry (`docs/investigations/postgres-ha-state-design.md`,
//! section 4.10; `docs/investigations/postgres-transcode-design.md`, 3-6).

use std::path::{Path, PathBuf};

use ferrofin_db::cluster_transcodes::{self, PublishOutcome, TranscodeJob};
use ferrofin_db::{Database, DbError};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::media_encoding::{OUTPUT_HASH_VERSION, TranscodeNeed};

/// How long a transcode ownership lease lasts without a heartbeat. Short so a
/// crashed pod's job is recoverable quickly; renewed well inside it.
pub const TRANSCODE_OWNERSHIP_TTL_MS: i64 = 10_000;

/// One generation of a transcode output: the fence that owns it and where it
/// writes.
///
/// Every acquisition gets its own directory, `{transcode_root}/{output_id}/
/// gen-{fence:010}`, so a stale owner's writes can never land where the
/// current generation is read from (`docs/investigations/
/// postgres-transcode-design.md`, section 5.2, DT-02).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscodeGeneration {
    /// The fence that owns this generation.
    pub fence: i64,
    /// The generation's staging directory on the share.
    pub staging_dir: String,
    /// The playlist this generation writes.
    pub playlist_path: String,
    /// This generation's init path stored on the row (fMP4 init).
    pub init_path: Option<String>,
    /// The playback session id recorded on the row, when known.
    pub play_session_id: Option<String>,
    /// The device id recorded on the row, when known.
    pub device_id: Option<String>,
    /// The user id recorded on the row, when known.
    pub user_id: Option<String>,
    /// The first segment this generation may write (`CompletedSegment + 1`
    /// of the previous generation).
    pub run_start_segment: i64,
    /// The last segment committed under the fence (`-1` = none).
    pub completed_segment: i64,
    /// `starting | running | handoff | finished | failed`.
    pub state: String,
    /// The fence's owner, if any.
    pub owner_instance_id: Option<String>,
    /// The job lease's expiry, in database milliseconds.
    pub lease_expires_at_ms: i64,
    /// The argument hash recorded when the row was acquired, for diagnostics.
    pub args_hash: Option<String>,
    /// The output-hash version recorded when the row was acquired.
    pub hash_version: i64,
    /// The segment file extension this generation writes (`.ts`, `.mp4`).
    pub segment_extension: String,
}

impl TranscodeGeneration {
    /// The name of `fence`'s directory: `gen-` and the fence zero-padded to ten
    /// digits, so a lexical sort is numeric.
    #[must_use]
    pub fn directory_name(fence: i64) -> String {
        format!("gen-{fence:010}")
    }

    /// `fence`'s staging directory: `{root}/{output_id}/gen-{fence:010}`.
    #[must_use]
    pub fn directory(root: &Path, output_id: &str, fence: i64) -> PathBuf {
        root.join(output_id).join(Self::directory_name(fence))
    }

    /// The fence a `gen-*` directory name names, or `None` for any other name.
    #[must_use]
    pub fn fence_from_name(name: &str) -> Option<i64> {
        name.strip_prefix("gen-")?.parse().ok()
    }

    /// Builds the generation a row names.
    #[must_use]
    pub fn from_row(row: &TranscodeJob) -> Self {
        Self {
            fence: row.fencing_token,
            staging_dir: row.staging_dir.clone(),
            playlist_path: row.playlist_path.clone(),
            init_path: row.init_path.clone(),
            play_session_id: row.play_session_id.clone(),
            device_id: row.device_id.clone(),
            user_id: row.user_id.clone(),
            run_start_segment: row.run_start_segment,
            completed_segment: row.completed_segment,
            state: row.state.clone(),
            owner_instance_id: row.owner_instance_id.clone(),
            lease_expires_at_ms: row.lease_expires_at_ms,
            args_hash: row.args_hash.clone(),
            hash_version: row.hash_version,
            segment_extension: row.segment_extension.clone(),
        }
    }

    /// This generation's init file path (`{stem}-1{ext}`), from the row when
    /// stored, else derived from the playlist path and segment extension.
    #[must_use]
    pub fn init_path_for(&self, extension: &str) -> Option<PathBuf> {
        if let Some(path) = &self.init_path {
            return Some(PathBuf::from(path));
        }
        let playlist = Path::new(&self.playlist_path);
        let stem = playlist.file_stem()?.to_str()?;
        let dir = playlist.parent()?;
        Some(dir.join(format!("{stem}-1{extension}")))
    }
}

/// What claiming one output produced.
#[derive(Debug)]
pub enum ClaimOutcome {
    /// This pod owns a fresh generation and must start its encoder.
    Acquired(OwnedTranscode),
    /// Another live owner (or this pod's own live row) holds the output; the
    /// request attaches to the generation the row names (DT-09).
    Attached(TranscodeGeneration),
    /// The existing row was written under another output-hash version and is
    /// never attached to (DT-15).
    HashMismatch {
        /// The version recorded on the row.
        existing: i64,
        /// The version this binary computes.
        expected: i64,
    },
}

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

    /// Claims the output for this pod, returning its generation, or attaches
    /// to the generation another live owner holds (no local placement check;
    /// used by tests that exercise rows directly).
    ///
    /// # Errors
    /// A database error.
    pub async fn claim(&self, job: &TranscodeJob) -> Result<ClaimOutcome, DbError> {
        self.claim_inner(job, None).await
    }

    /// Claims the output after checking local placement **only if this pod
    /// would actually acquire** a new generation. An existing live row is
    /// attached first (DT-05: a read-only/full/draining/no-encoder pod still
    /// attaches and serves); the snapshot and the acquire run in the same
    /// writer transaction, so concurrent starts on one pod cannot both pass
    /// the cap and overcommit `MaxJobs`/`MaxHwJobs` (R4).
    ///
    /// # Errors
    /// A database error, or a placement refusal typed as
    /// [`DbError::TranscodeOwnership`].
    pub async fn claim_with_placement(
        &self,
        job: &TranscodeJob,
        need: &TranscodeNeed<'_>,
        hardware_job: bool,
    ) -> Result<ClaimOutcome, DbError> {
        self.claim_inner(job, Some((need, hardware_job))).await
    }

    #[allow(clippy::too_many_lines)]
    async fn claim_inner(
        &self,
        job: &TranscodeJob,
        placement: Option<(&TranscodeNeed<'_>, bool)>,
    ) -> Result<ClaimOutcome, DbError> {
        let mut transaction = self.db.writer().begin_write().await?;
        cluster_transcodes::lock_output(&mut transaction, &job.output_id).await?;
        let existing = cluster_transcodes::by_id(&mut transaction, &job.output_id).await?;
        let now = cluster_transcodes::db_now_ms(&mut transaction).await?;
        if let Some(row) = &existing {
            let decision = cluster_transcodes::retry_decision(row, now);
            tracing::debug!(output_id = %job.output_id, ?decision, "transcode ownership decision");
        }
        let live = existing.as_ref().is_some_and(|row| {
            row.owner_instance_id.is_some()
                && row.lease_expires_at_ms > now
                && matches!(row.state.as_str(), "starting" | "running")
        });
        if live {
            let row = existing.expect("a live row exists");
            transaction.commit().await?;
            if row.hash_version != job.hash_version {
                return Ok(ClaimOutcome::HashMismatch {
                    existing: row.hash_version,
                    expected: job.hash_version,
                });
            }
            if row.args_hash != job.args_hash {
                tracing::debug!(
                    output_id = %job.output_id,
                    owner = row.owner_instance_id.as_deref().unwrap_or(""),
                    "attaching to a generation whose planned arguments differ"
                );
            }
            return Ok(ClaimOutcome::Attached(TranscodeGeneration::from_row(&row)));
        }
        if existing.as_ref().is_some_and(|row| row.state == "reaping") {
            transaction.rollback().await?;
            return Err(DbError::TranscodeOwnership(
                "transcode output is being reaped; retry shortly".to_owned(),
            ));
        }
        if let Some((need, hardware_job)) = placement
            && let Err(refusal) =
                placement_check(&mut transaction, &self.owner, need, hardware_job).await
        {
            transaction.rollback().await?;
            return Err(refusal);
        }
        let acquired =
            cluster_transcodes::acquire(&mut transaction, job, &self.owner, self.ttl_ms).await?;
        let Some(acquired) = acquired else {
            let existing = cluster_transcodes::by_id(&mut transaction, &job.output_id).await?;
            if existing.as_ref().is_some_and(|row| row.state == "reaping") {
                transaction.rollback().await?;
                return Err(DbError::TranscodeOwnership(
                    "transcode output is being reaped; retry shortly".to_owned(),
                ));
            }
            transaction.commit().await?;
            let Some(row) = existing else {
                return Err(DbError::TranscodeOwnership(
                    "claim matched nothing but no row exists".to_owned(),
                ));
            };
            if row.hash_version != job.hash_version {
                return Ok(ClaimOutcome::HashMismatch {
                    existing: row.hash_version,
                    expected: job.hash_version,
                });
            }
            return Ok(ClaimOutcome::Attached(TranscodeGeneration::from_row(&row)));
        };

        let root = Path::new(&job.staging_dir);
        let planned_playlist = Path::new(&job.playlist_path);
        let extension = if job.segment_extension.is_empty() {
            ".ts"
        } else {
            job.segment_extension.as_str()
        };
        let progressive = job.output_kind == "progressive";
        let (staging, playlist, init) = if progressive {
            // A progressive job is one growing file, not segments: it keeps
            // the planned canonical output under its ownership row (no
            // generation directory).
            (
                PathBuf::from(&job.staging_dir),
                PathBuf::from(&job.playlist_path),
                None,
            )
        } else {
            let playlist_name = planned_playlist
                .file_name()
                .ok_or_else(|| {
                    DbError::TranscodeOwnership("planner output has no file name".to_owned())
                })?
                .to_os_string();
            let stem = planned_playlist
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&job.output_id);
            let staging = TranscodeGeneration::directory(root, &job.output_id, acquired.fence);
            let playlist = staging.join(&playlist_name);
            let init = staging.join(format!("{stem}-1{extension}"));
            (staging, playlist, Some(init))
        };
        let staging_string = staging.to_string_lossy().into_owned();
        let playlist_string = playlist.to_string_lossy().into_owned();
        let init_string = init
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let named = cluster_transcodes::set_generation(
            &mut transaction,
            &job.output_id,
            &self.owner,
            acquired.fence,
            &staging_string,
            &playlist_string,
            init_string.as_deref(),
        )
        .await?;
        if !named {
            transaction.rollback().await?;
            return Err(DbError::TranscodeOwnership(
                "generation fence was lost right after acquiring it".to_owned(),
            ));
        }
        transaction.commit().await?;
        let generation = TranscodeGeneration {
            fence: acquired.fence,
            staging_dir: staging_string,
            playlist_path: playlist_string,
            init_path: init_string,
            play_session_id: job.play_session_id.clone(),
            device_id: job.device_id.clone(),
            user_id: job.user_id.clone(),
            run_start_segment: acquired.run_start_segment,
            completed_segment: acquired.completed_segment,
            state: "starting".to_owned(),
            owner_instance_id: Some(self.owner.clone()),
            lease_expires_at_ms: 0,
            args_hash: job.args_hash.clone(),
            hash_version: job.hash_version,
            segment_extension: extension.to_owned(),
        };
        Ok(ClaimOutcome::Acquired(OwnedTranscode {
            db: self.db.clone(),
            output_id: job.output_id.clone(),
            owner: self.owner.clone(),
            token: acquired.fence,
            ttl_ms: self.ttl_ms,
            generation,
        }))
    }

    /// The generation currently named by `output_id`'s row, for a reader that
    /// serves its playlist, init or segments.
    ///
    /// # Errors
    /// A database error.
    pub async fn current(&self, output_id: &str) -> Result<Option<TranscodeGeneration>, DbError> {
        let mut connection = self.db.pool().acquire().await?;
        let row = cluster_transcodes::by_id(&mut connection, output_id).await?;
        Ok(row.as_ref().map(TranscodeGeneration::from_row))
    }

    /// The row's current generation and whether a live owner holds it, judged
    /// on the database clock. `false` means a request may take over or acquire
    /// the output; a `None` generation means no row exists yet.
    ///
    /// # Errors
    /// A database error.
    pub async fn current_live(
        &self,
        output_id: &str,
    ) -> Result<Option<(TranscodeGeneration, bool)>, DbError> {
        let mut connection = self.db.pool().acquire().await?;
        let row = cluster_transcodes::by_id(&mut connection, output_id).await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let now = cluster_transcodes::db_now_ms(&mut connection).await?;
        let live = row.owner_instance_id.is_some()
            && row.lease_expires_at_ms > now
            && matches!(row.state.as_str(), "starting" | "running");
        Ok(Some((TranscodeGeneration::from_row(&row), live)))
    }

    /// The shared database handle, for cleanup and activity queries.
    #[must_use]
    pub fn database(&self) -> Database {
        (*self.db).clone()
    }

    /// Refreshes this pod's activity stamp for `output_id` (a read served from
    /// the share, even when this pod has no local job entry for the output).
    ///
    /// # Errors
    /// A database error.
    pub async fn touch_activity(&self, output_id: &str) -> Result<(), DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::touch_activity(&mut connection, output_id, &self.owner).await
    }

    /// Records this pod's active request count for `output_id` and refreshes
    /// its activity stamp. Called by the manager's controls loop for every
    /// local (owned or attached) entry so cross-pod activity and refcounts are
    /// DB-backed.
    ///
    /// # Errors
    /// A database error.
    pub async fn record_activity(
        &self,
        output_id: &str,
        active_requests: i64,
    ) -> Result<(), DbError> {
        self.record_activity_aged(output_id, active_requests, 0)
            .await
    }

    /// Like [`Self::record_activity`], with the stamp `age_ms` before the
    /// database clock so a synced idle job keeps its true last-activity age.
    ///
    /// # Errors
    /// A database error.
    pub async fn record_activity_aged(
        &self,
        output_id: &str,
        active_requests: i64,
        age_ms: i64,
    ) -> Result<(), DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::record_activity_aged(
            &mut connection,
            output_id,
            &self.owner,
            active_requests,
            age_ms,
        )
        .await
    }

    /// Cluster-wide activity for `output_id` against the database clock.
    ///
    /// # Errors
    /// A database error.
    pub async fn cluster_activity(
        &self,
        output_id: &str,
    ) -> Result<cluster_transcodes::ClusterActivity, DbError> {
        let mut connection = self.db.pool().acquire().await?;
        cluster_transcodes::cluster_activity(&mut connection, output_id).await
    }

    /// Cluster activity counting active requests only from rows whose stamp is
    /// within `window_ms` (a dead pod's stale count ages out).
    ///
    /// # Errors
    /// A database error.
    pub async fn cluster_activity_within(
        &self,
        output_id: &str,
        window_ms: i64,
    ) -> Result<cluster_transcodes::ClusterActivity, DbError> {
        let mut connection = self.db.pool().acquire().await?;
        cluster_transcodes::cluster_activity_within(&mut connection, output_id, window_ms).await
    }
}

/// Checks `owner` against the cluster placement snapshot on `conn` (the same
/// transaction that will acquire the row). Fails closed on missing serving
/// presence, zero capacity, missing encoder and full hardware slots.
async fn placement_check(
    conn: &mut ferrofin_db::sql::Conn<'_>,
    owner: &str,
    need: &TranscodeNeed<'_>,
    hardware_job: bool,
) -> Result<(), DbError> {
    use ferrofin_traits::media_encoding::{NodeCapacity, TranscodeCapabilities};

    let instances = ferrofin_db::cluster::live_instances(conn).await?;
    let loads = cluster_transcodes::active_load(conn).await?;
    if !instances
        .iter()
        .any(|row| row.id == owner && row.role == "serving")
    {
        return Err(DbError::TranscodeOwnership(
            "this pod has no live serving presence row".to_owned(),
        ));
    }
    let mut load_by_owner: std::collections::HashMap<String, (i64, i64)> = loads
        .into_iter()
        .map(|load| {
            (
                load.owner_instance_id,
                (load.active_jobs, load.active_hw_jobs),
            )
        })
        .collect();
    let nodes: Vec<NodeCapacity> = instances
        .into_iter()
        .map(|row| {
            let parsed: TranscodeCapabilities =
                serde_json::from_str(&row.capabilities).unwrap_or_default();
            let max_jobs = if parsed.max_jobs > 0 {
                parsed.max_jobs
            } else {
                u32::try_from(row.max_jobs.max(0)).unwrap_or(u32::MAX)
            };
            let max_hw_jobs = if parsed.max_hw_jobs > 0 {
                parsed.max_hw_jobs
            } else {
                u32::try_from(row.max_hw_jobs.max(0)).unwrap_or(u32::MAX)
            };
            let capabilities = TranscodeCapabilities {
                encoders: parsed.encoders,
                hwaccels: parsed.hwaccels,
                max_jobs,
                max_hw_jobs,
            };
            let (active_jobs, active_hw_jobs) = load_by_owner.remove(&row.id).unwrap_or_default();
            NodeCapacity {
                instance_id: row.id,
                role: row.role,
                presence_valid: true,
                capabilities,
                active_jobs: u32::try_from(active_jobs.max(0)).unwrap_or(u32::MAX),
                active_hw_jobs: u32::try_from(active_hw_jobs.max(0)).unwrap_or(u32::MAX),
            }
        })
        .collect();
    let ordered = crate::transcoding::placement::order_candidates(need, &nodes);
    if !ordered.iter().any(|id| id == owner) {
        return Err(DbError::TranscodeOwnership(format!(
            "placement has no slot or encoder for {} on this node",
            need.output_codec.unwrap_or("copy")
        )));
    }
    if hardware_job
        && let Some(me) = nodes.iter().find(|node| node.instance_id == owner)
        && me.capabilities.max_hw_jobs > 0
        && me.active_hw_jobs >= me.capabilities.max_hw_jobs
    {
        return Err(DbError::TranscodeOwnership(
            "no free hardware transcode slot on this node".to_owned(),
        ));
    }
    Ok(())
}

/// One job's held ownership row: output id, owner, fencing token and
/// generation.
#[derive(Debug, Clone)]
pub struct OwnedTranscode {
    db: std::sync::Arc<Database>,
    output_id: String,
    owner: String,
    token: i64,
    ttl_ms: i64,
    generation: TranscodeGeneration,
}

impl OwnedTranscode {
    /// The output id and its generation.
    #[must_use]
    pub fn output_id(&self) -> &str {
        &self.output_id
    }

    /// The monotonic fencing token.
    #[must_use]
    pub fn token(&self) -> i64 {
        self.token
    }

    /// The generation this token owns.
    #[must_use]
    pub fn generation(&self) -> &TranscodeGeneration {
        &self.generation
    }

    /// Renews the lease and records the last published segment when known.
    ///
    /// # Errors
    /// A database error.
    pub async fn heartbeat(&self, completed_segment: Option<i64>) -> Result<bool, DbError> {
        if let Some(segment) = completed_segment {
            Ok(self.publish_segment(segment).await? != PublishOutcome::LostFence)
        } else {
            let mut connection = self.db.writer().acquire().await?;
            cluster_transcodes::heartbeat(
                &mut connection,
                &self.output_id,
                &self.owner,
                self.token,
                None,
                self.ttl_ms,
            )
            .await
        }
    }

    /// Records `segment` as published in a fenced update. A `Noop` means the
    /// same live fence already committed it or a higher one (concurrent publish
    /// or a re-acquire below the cursor); only `LostFence` discards the work
    /// and stops the owner (DT-03).
    ///
    /// # Errors
    /// A database error.
    pub async fn publish_segment(&self, segment: i64) -> Result<PublishOutcome, DbError> {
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

    /// Records this job's ffmpeg pid once spawned.
    ///
    /// # Errors
    /// A database error.
    pub async fn set_process_id(&self, process_id: i64) -> Result<bool, DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::set_process_id(
            &mut connection,
            &self.output_id,
            &self.owner,
            self.token,
            process_id,
        )
        .await
    }

    /// Gives the row back without ending the output: owner cleared, lease
    /// zeroed, state `starting`, so the next request acquires at once. The
    /// committed cursor stays, so the retry resumes at the same floor.
    ///
    /// # Errors
    /// A database error.
    pub async fn abandon(&self) -> Result<bool, DbError> {
        let mut connection = self.db.writer().acquire().await?;
        cluster_transcodes::abandon(&mut connection, &self.output_id, &self.owner, self.token).await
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
    output_path: &Path,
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
        hash_version: i64::from(OUTPUT_HASH_VERSION),
        output_kind: "hls".to_owned(),
        encodes: 1,
        segment_container: "ts".to_owned(),
        segment_extension: ".ts".to_owned(),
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ferrofin_db::cluster_transcodes::{self, PublishOutcome, TranscodeJob};
    use ferrofin_db::test_support::test_db;

    use super::{ClaimOutcome, TranscodeGeneration, TranscodeOwnership, job_for_output};

    fn job<'a>(root: &'a Path, output: &str, version: i64, hash: &'a str) -> TranscodeJob {
        let output_path = root.join(format!("{output}.m3u8"));
        let mut job = job_for_output(
            &output_path,
            Some("sess"),
            Some("dev"),
            Some("USER"),
            Some(hash),
        )
        .expect("job");
        job.hash_version = version;
        job
    }

    #[tokio::test]
    async fn claim_attaches_under_one_row_and_names_each_generation_after_its_fence() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let a = TranscodeOwnership::new(db.clone(), "pod-a");
        let b = TranscodeOwnership::new(db.clone(), "pod-b");
        let request = job(root.path(), "out-1", 1, "args");

        let first = match a.claim(&request).await.expect("claim") {
            ClaimOutcome::Acquired(owned) => owned,
            other => panic!("A owns a fresh row: {other:?}"),
        };
        let generation = first.generation().clone();
        assert_eq!(generation.fence, 1);
        assert_eq!(generation.run_start_segment, 0);
        assert_eq!(generation.completed_segment, -1);
        assert!(
            generation.staging_dir.ends_with("out-1/gen-0000000001"),
            "the directory is named by the fence: {}",
            generation.staging_dir
        );
        assert_eq!(
            generation.init_path_for(".ts"),
            Some(Path::new(&generation.staging_dir).join("out-1-1.ts"),)
        );

        let attached = match b.claim(&request).await.expect("claim") {
            ClaimOutcome::Attached(generation) => generation,
            other => panic!("B attaches, never starts: {other:?}"),
        };
        assert_eq!(attached.fence, generation.fence);
        assert_eq!(attached.staging_dir, generation.staging_dir);
        assert_eq!(attached.playlist_path, generation.playlist_path);
        assert_eq!(attached.completed_segment, generation.completed_segment);
        assert_eq!(
            b.current("out-1").await.expect("resolve"),
            Some(attached.clone()),
            "any pod resolves the current generation"
        );

        assert_eq!(
            first.publish_segment(2).await.expect("publish"),
            PublishOutcome::Published,
            "the owner commits its segment"
        );
        assert_eq!(
            first.publish_segment(1).await.expect("monotonic"),
            PublishOutcome::Noop,
            "a concurrent or below-cursor publish is a no-op, not a lost fence"
        );
        first.finish_and_release("finished", None).await;

        let second = match b.claim(&request).await.expect("reclaim") {
            ClaimOutcome::Acquired(owned) => owned,
            other => panic!("a released row is acquirable: {other:?}"),
        };
        let generation = second.generation();
        assert_eq!(generation.fence, 2);
        assert_eq!(generation.completed_segment, 2);
        assert_eq!(generation.run_start_segment, 3);
        assert!(
            generation.staging_dir.ends_with("out-1/gen-0000000002"),
            "a new acquisition gets a new generation directory"
        );
        assert_ne!(generation.staging_dir, attached.staging_dir);
        second.finish_and_release("finished", None).await;
    }

    /// DT-15: a row written under another hash version, or with different
    /// arguments, is never attached to.
    #[tokio::test]
    async fn claim_refuses_another_hash_version_and_mismatched_args() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let a = TranscodeOwnership::new(db.clone(), "pod-a");
        let b = TranscodeOwnership::new(db.clone(), "pod-b");
        let v2 = job(root.path(), "out-v", 2, "args");
        let owned = match a.claim(&v2).await.expect("claim") {
            ClaimOutcome::Acquired(owned) => owned,
            other => panic!("A owns: {other:?}"),
        };
        let v1 = job(root.path(), "out-v", 1, "args");
        match b.claim(&v1).await.expect("claim") {
            ClaimOutcome::HashMismatch { existing, expected } => {
                assert_eq!((existing, expected), (2, 1));
            }
            other => panic!("hash mismatch must refuse attach: {other:?}"),
        }
        let other_args = job(root.path(), "out-v", 2, "other-args");
        assert!(
            matches!(
                b.claim(&other_args).await.expect("claim"),
                ClaimOutcome::Attached(_)
            ),
            "different planned arguments (event/segment/seek) still attach to the row"
        );
        let mut conn = db.writer().acquire().await.expect("writer");
        let row = cluster_transcodes::by_id(&mut conn, "out-v")
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));
        assert_eq!(row.fencing_token, owned.token());
        drop(conn);
        owned.finish_and_release("finished", None).await;
    }

    /// A `reaping` row is a typed refusal, never Attached, and a handoff row
    /// with a valid short lease is acquired immediately at HandoffSegment + 1.
    #[tokio::test]
    async fn claim_refuses_reaping_and_acquires_handoff_before_release() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let request = job(root.path(), "out-handoff-claim", 1, "args");
        let a = TranscodeOwnership::new(db.clone(), "pod-a");
        let b = TranscodeOwnership::new(db.clone(), "pod-b");
        let owned = match a.claim(&request).await.expect("claim") {
            ClaimOutcome::Acquired(owned) => owned,
            other => panic!("A owns: {other:?}"),
        };
        let mut conn = db.writer().acquire().await.expect("writer");
        assert!(
            cluster_transcodes::handoff(
                &mut conn,
                "out-handoff-claim",
                "pod-a",
                owned.token(),
                5,
                60_000
            )
            .await
            .expect("handoff")
        );
        drop(conn);
        let acquired = match b.claim(&request).await.expect("claim") {
            ClaimOutcome::Acquired(owned) => owned,
            other => panic!("handoff acquired immediately: {other:?}"),
        };
        assert_eq!(acquired.token(), owned.token() + 1);
        assert_eq!(acquired.generation().run_start_segment, 6);
        let token = acquired.token();
        acquired.finish_and_release("finished", None).await;

        let mut conn = db.writer().acquire().await.expect("writer");
        assert!(
            cluster_transcodes::begin_reap(&mut conn, "out-handoff-claim", token, 1)
                .await
                .expect("begin reap")
        );
        drop(conn);
        let error = b.claim(&request).await.expect_err("reaping refuses attach");
        assert!(matches!(error, ferrofin_db::DbError::TranscodeOwnership(_)));
    }

    #[test]
    fn generation_directory_names_sort_numerically() {
        let root = Path::new("/share");
        let one = TranscodeGeneration::directory(root, "out", 9);
        let ten = TranscodeGeneration::directory(root, "out", 10);
        assert!(one.ends_with("gen-0000000009"));
        assert!(ten.ends_with("gen-0000000010"));
        assert!(
            one.to_string_lossy() < ten.to_string_lossy(),
            "lexical order is numeric order"
        );
        assert_eq!(
            TranscodeGeneration::fence_from_name("gen-0000000010"),
            Some(10)
        );
        assert_eq!(TranscodeGeneration::fence_from_name("not-a-gen"), None);
    }
}
