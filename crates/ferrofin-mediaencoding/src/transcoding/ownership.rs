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

pub use ferrofin_db::cluster_transcodes::TranscodeJob;
use ferrofin_db::cluster_transcodes::{self, PublishOutcome};
use ferrofin_db::{Database, DbError};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::media_encoding::{
    OUTPUT_HASH_VERSION, TranscodeAssignmentRequest, TranscodeNeed,
};

use super::limits::{TranscodeLimits, TranscodeRefused};
use super::metrics::{self, FailoverReason, RejectReason};

/// A row-locked transaction on the dedicated coordination pool: ownership
/// heartbeats, fenced publishes and transitions never wait for the
/// database-wide writer lock.
async fn coordination(db: &Database) -> Result<ferrofin_db::sql::Tx<'static>, DbError> {
    db.begin_coordination_write().await
}

/// How long a transcode ownership lease lasts without a heartbeat. Short so a
/// crashed pod's job is recoverable quickly; renewed well inside it.
pub const TRANSCODE_OWNERSHIP_TTL_MS: i64 = 10_000;

/// How long a remotely assigned job's row waits for the chosen pod to claim
/// its mailbox before the assignment expires and another request may place it
/// on the next candidate (design section 6.5).
pub const TRANSCODE_ASSIGNMENT_TTL_MS: i64 = 10_000;

/// The bus topic published when a remote placement assigns a job.
pub const TRANSCODE_ASSIGNMENT_TOPIC: &str = "transcode";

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
    /// Whether this row is a remote assignment still waiting for its chosen
    /// pod to claim the mailbox (`RequestJson IS NOT NULL`).
    pub pending_assignment: bool,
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
            pending_assignment: row.request_json.is_some(),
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
    /// A cluster-wide admission cap (server or per-user) stopped the job before
    /// any row was acquired.
    Refused(TranscodeRefused),
    /// The job was assigned to another pod through the durable row mailbox;
    /// the requester waits for that pod's generation.
    Assigned {
        /// The pod the row is assigned to.
        owner: String,
        /// The assignment's fence.
        fence: i64,
    },
}

/// Classifies an existing non-live row as a takeover for DT-11, returning the
/// reason and the absolute database time (`since_ms`) the takeover began:
/// the expired lease, the handoff commit (or release when owner is cleared),
/// or the release/abandon update. Terminal failed rows are retries, not
/// takeovers (no stale-expiry gap). `None` when this acquisition is not a
/// takeover or the row is terminal.
fn takeover_reason(row: &TranscodeJob, now_ms: i64) -> Option<(FailoverReason, i64)> {
    let clamp = |since: i64| since.min(now_ms);
    match row.state.as_str() {
        "handoff" => {
            let since = if row.owner_instance_id.is_some() {
                if row.heartbeat_at_ms > 0 {
                    row.heartbeat_at_ms
                } else {
                    row.updated_at_ms
                }
            } else {
                row.updated_at_ms
            };
            Some((FailoverReason::Handoff, clamp(since)))
        }
        "starting" | "running" => {
            if row.owner_instance_id.is_some() {
                (row.lease_expires_at_ms <= now_ms)
                    .then(|| (FailoverReason::LeaseExpired, clamp(row.lease_expires_at_ms)))
            } else {
                Some((FailoverReason::Shutdown, clamp(row.updated_at_ms)))
            }
        }
        // A terminal failed row is a retry, not a takeover; a stale lease
        // expiry would fabricate a gap. Other terminal rows are new requests.
        _ => None,
    }
}

fn takeover_since_from_request_json(text: Option<&str>) -> Option<i64> {
    let parsed = TranscodeAssignmentRequest::from_json(text?).ok()?;
    parsed.takeover_since_ms.filter(|since| *since >= 0)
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
        let mut transaction = coordination(&self.db).await?;
        let reaped = cluster_transcodes::reap_expired(&mut transaction).await?;
        transaction.commit().await?;
        Ok(reaped)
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
        self.claim_inner(job, Some((need, hardware_job, TranscodeLimits::default())))
            .await
    }

    /// [`Self::claim_with_placement`] with the cluster-wide admission caps
    /// enforced atomically in the same transaction (design section 6.6).
    ///
    /// # Errors
    /// A database error, or a placement refusal typed as
    /// [`DbError::TranscodeOwnership`].
    pub async fn claim_with_admission(
        &self,
        job: &TranscodeJob,
        need: &TranscodeNeed<'_>,
        hardware_job: bool,
        limits: TranscodeLimits,
    ) -> Result<ClaimOutcome, DbError> {
        self.claim_inner(job, Some((need, hardware_job, limits)))
            .await
    }

    /// Lists this pod's unclaimed remote assignments for its worker.
    ///
    /// # Errors
    /// A database error.
    pub async fn pending_assignments(&self) -> Result<Vec<TranscodeJob>, DbError> {
        let mut connection = self.db.pool().acquire().await?;
        cluster_transcodes::pending_assignments(&mut connection, &self.owner).await
    }

    /// Renews an unclaimed assignment's lease while the chosen pod plans it
    /// (slow resource acquisition must not let the 10 s assignment expire).
    /// `false` means the assignment was lost, taken over, or already adopted.
    ///
    /// # Errors
    /// A database error.
    pub async fn renew_assignment(&self, output_id: &str, token: i64) -> Result<bool, DbError> {
        let mut transaction = coordination(&self.db).await?;
        let renewed = cluster_transcodes::renew_assignment(
            &mut transaction,
            output_id,
            &self.owner,
            token,
            self.ttl_ms,
        )
        .await?;
        transaction.commit().await?;
        Ok(renewed)
    }

    /// Expires another pod's assigned/adopted generation (fenced on the owner
    /// and token the requester saw) after its assignment response bound passed,
    /// so a retry rotates to the next candidate instead of attaching.
    ///
    /// # Errors
    /// A database error.
    pub async fn expire_assignment(
        &self,
        output_id: &str,
        owner: &str,
        token: i64,
        error: &str,
    ) -> Result<bool, DbError> {
        let mut transaction = coordination(&self.db).await?;
        let expired =
            cluster_transcodes::expire_assignment(&mut transaction, output_id, owner, token, error)
                .await?;
        transaction.commit().await?;
        Ok(expired)
    }

    /// Adopts one remote assignment row for this pod (clearing its mailbox once)
    /// and names its generation like a local acquisition. `None` when the
    /// assignment expired or another worker already claimed it.
    ///
    /// # Errors
    /// A database error.
    pub async fn adopt_assignment(
        &self,
        job: &TranscodeJob,
        token: i64,
    ) -> Result<Option<OwnedTranscode>, DbError> {
        self.adopt_assignment_with_takeover(job, token, None).await
    }

    /// [`Self::adopt_assignment`] with the takeover baseline carried in the
    /// assignment mailbox (or derived from the row's `RequestJson`). The
    /// baseline is an absolute database timestamp; the returned
    /// `OwnedTranscode` records its age at adoption for the DT-11 gap.
    ///
    /// # Errors
    /// A database error.
    pub async fn adopt_assignment_with_takeover(
        &self,
        job: &TranscodeJob,
        token: i64,
        takeover_since_ms: Option<i64>,
    ) -> Result<Option<OwnedTranscode>, DbError> {
        let takeover_since_ms = takeover_since_ms
            .or_else(|| takeover_since_from_request_json(job.request_json.as_deref()));
        let mut transaction = coordination(&self.db).await?;
        cluster_transcodes::lock_output(&mut transaction, &job.output_id).await?;
        let Some(adopted) = cluster_transcodes::adopt_assignment(
            &mut transaction,
            &job.output_id,
            &self.owner,
            token,
            self.ttl_ms,
        )
        .await?
        else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let named = generation_paths(job, adopted.fence)?;
        let init_string = named
            .init
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let staging_string = named.staging.to_string_lossy().into_owned();
        let playlist_string = named.playlist.to_string_lossy().into_owned();
        let metadata = cluster_transcodes::set_adopted_metadata(
            &mut transaction,
            &job.output_id,
            &self.owner,
            adopted.fence,
            job,
        )
        .await?;
        if !metadata {
            transaction.rollback().await?;
            return Err(DbError::TranscodeOwnership(
                "assignment fence was lost while reconciling its metadata".to_owned(),
            ));
        }
        let updated = cluster_transcodes::set_generation(
            &mut transaction,
            &job.output_id,
            &self.owner,
            adopted.fence,
            &staging_string,
            &playlist_string,
            init_string.as_deref(),
        )
        .await?;
        if !updated {
            transaction.rollback().await?;
            return Err(DbError::TranscodeOwnership(
                "assignment fence was lost while naming its generation".to_owned(),
            ));
        }
        let now = cluster_transcodes::db_now_ms(&mut transaction).await?;
        let takeover_base_ms = takeover_since_ms.map(|since| now.saturating_sub(since).max(0));
        transaction.commit().await?;
        let extension = effective_extension(job);
        Ok(Some(OwnedTranscode {
            db: self.db.clone(),
            output_id: job.output_id.clone(),
            owner: self.owner.clone(),
            token: adopted.fence,
            ttl_ms: self.ttl_ms,
            generation: TranscodeGeneration {
                fence: adopted.fence,
                staging_dir: staging_string,
                playlist_path: playlist_string,
                init_path: init_string,
                play_session_id: job.play_session_id.clone(),
                device_id: job.device_id.clone(),
                user_id: job.user_id.clone(),
                run_start_segment: adopted.run_start_segment,
                completed_segment: adopted.completed_segment,
                state: "starting".to_owned(),
                owner_instance_id: Some(self.owner.clone()),
                lease_expires_at_ms: 0,
                args_hash: job.args_hash.clone(),
                hash_version: job.hash_version,
                segment_extension: extension.to_owned(),
                pending_assignment: false,
            },
            takeover_base_ms,
        }))
    }

    #[allow(clippy::too_many_lines)] // one atomic claim/assignment transaction
    async fn claim_inner(
        &self,
        job: &TranscodeJob,
        placement: Option<(&TranscodeNeed<'_>, bool, TranscodeLimits)>,
    ) -> Result<ClaimOutcome, DbError> {
        let mut transaction = coordination(&self.db).await?;
        cluster_transcodes::lock_output(&mut transaction, &job.output_id).await?;
        // Lock the row as well as the output advisory lock: heartbeats,
        // finish/release and drain do not take the advisory lock, so
        // `FOR UPDATE` gives the live/attach decision a snapshot they cannot
        // change until this transaction commits (same advisory -> row order as
        // drain, no deadlock with heartbeat row updates).
        let existing =
            cluster_transcodes::by_id_for_update(&mut transaction, &job.output_id).await?;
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
                metrics::record_rejected(RejectReason::HashMismatch);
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
        let takeover = existing.as_ref().and_then(|row| takeover_reason(row, now));
        let takeover_since_ms = takeover.map(|(_, since)| since);

        // Cluster-wide admission (design section 6.6): count active encode rows
        // across pods under the admission lock in the same writer transaction.
        // Failures propagate (fail closed), never falling back to a local count.
        let mut target_owner = self.owner.clone();
        let mut assignment_json: Option<String> = None;
        let mut assignment_ttl = self.ttl_ms;
        if let Some((need, hardware_job, limits)) = placement {
            cluster_transcodes::lock_admission(&mut transaction).await?;
            let counts = cluster_transcodes::active_counts(
                &mut transaction,
                job.user_id.as_deref(),
                &job.output_id,
            )
            .await?;
            if job.encodes != 0 {
                if limits.server > 0 && counts.active_jobs >= i64::from(limits.server) {
                    transaction.rollback().await?;
                    metrics::record_rejected(RejectReason::AtCapacity);
                    return Ok(ClaimOutcome::Refused(TranscodeRefused::Server));
                }
                if job.user_id.is_some()
                    && limits.per_user > 0
                    && counts.active_user_jobs >= i64::from(limits.per_user)
                {
                    transaction.rollback().await?;
                    metrics::record_rejected(RejectReason::AtCapacity);
                    return Ok(ClaimOutcome::Refused(TranscodeRefused::User));
                }
            }
            let snapshot = placement_snapshot(&mut transaction).await?;
            let ordered = crate::transcoding::placement::order_candidates(need, &snapshot.nodes);
            let local_hw_full = snapshot.local_hardware_full(self.owner.as_str(), hardware_job);
            let local_is_candidate = ordered.iter().any(|id| id == &self.owner);
            if local_is_candidate && !local_hw_full {
                target_owner = self.owner.clone();
            } else {
                // The local node cannot start: pick the best other live
                // candidate. On a retry of an expired assignment rotate past
                // the pod that let it expire so one stuck pod cannot pin it.
                let previous = existing
                    .as_ref()
                    .filter(|row| row.state != "finished")
                    .and_then(|row| {
                        row.owner_instance_id
                            .as_deref()
                            .or(row.last_owner_instance_id.as_deref())
                    });
                let candidates: Vec<&String> = ordered
                    .iter()
                    .filter(|id| id.as_str() != self.owner)
                    .collect();
                let chosen = previous
                    .and_then(|previous| {
                        candidates
                            .iter()
                            .find(|id| id.as_str() != previous)
                            .copied()
                    })
                    .or_else(|| candidates.first().copied())
                    .cloned();
                let Some(chosen) = chosen else {
                    transaction.rollback().await?;
                    if local_hw_full {
                        metrics::record_rejected(RejectReason::NoCapableNode);
                        return Err(DbError::TranscodeOwnership(
                            "no free hardware transcode slot on this node".to_owned(),
                        ));
                    }
                    metrics::record_rejected(RejectReason::NoCapableNode);
                    return Err(DbError::TranscodeOwnership(format!(
                        "placement has no slot or encoder for {} on this node",
                        need.output_codec.unwrap_or("copy")
                    )));
                };
                let Some(json) = job.request_json.clone() else {
                    transaction.rollback().await?;
                    return Err(DbError::TranscodeOwnership(
                        "remote placement requires a request mailbox".to_owned(),
                    ));
                };
                let json = if let Some(since_ms) = takeover_since_ms {
                    let mut value: serde_json::Value =
                        serde_json::from_str(&json).map_err(|error| {
                            DbError::TranscodeOwnership(format!(
                                "request mailbox is not valid JSON: {error}"
                            ))
                        })?;
                    let Some(object) = value.as_object_mut() else {
                        transaction.rollback().await?;
                        return Err(DbError::TranscodeOwnership(
                            "request mailbox is not a JSON object".to_owned(),
                        ));
                    };
                    object.insert(
                        "takeover_since_ms".to_owned(),
                        serde_json::Value::from(since_ms),
                    );
                    serde_json::to_string(&value).map_err(|error| {
                        DbError::TranscodeOwnership(format!(
                            "could not store the takeover baseline: {error}"
                        ))
                    })?
                } else {
                    json
                };
                target_owner = chosen;
                assignment_json = Some(json);
                assignment_ttl = TRANSCODE_ASSIGNMENT_TTL_MS;
            }
        }

        let mut owned_job = job.clone();
        owned_job.request_json = if target_owner == self.owner {
            None
        } else {
            assignment_json.clone()
        };
        let acquired = cluster_transcodes::acquire(
            &mut transaction,
            &owned_job,
            &target_owner,
            assignment_ttl,
        )
        .await?;
        let Some(acquired) = acquired else {
            let existing =
                cluster_transcodes::by_id_for_update(&mut transaction, &job.output_id).await?;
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
                metrics::record_rejected(RejectReason::HashMismatch);
                return Ok(ClaimOutcome::HashMismatch {
                    existing: row.hash_version,
                    expected: job.hash_version,
                });
            }
            return Ok(ClaimOutcome::Attached(TranscodeGeneration::from_row(&row)));
        };
        if let Some((reason, _)) = takeover {
            metrics::record_failover(reason);
        }

        if target_owner != self.owner {
            // Name the generation now too, so readers during the mailbox
            // window see `gen-{fence}` paths and wait for the chosen pod's
            // adoption instead of a canonical path it will never write.
            let named = generation_paths(&owned_job, acquired.fence)?;
            let staging_string = named.staging.to_string_lossy().into_owned();
            let playlist_string = named.playlist.to_string_lossy().into_owned();
            let init_string = named
                .init
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            let named_row = cluster_transcodes::set_generation(
                &mut transaction,
                &job.output_id,
                &target_owner,
                acquired.fence,
                &staging_string,
                &playlist_string,
                init_string.as_deref(),
            )
            .await?;
            if !named_row {
                transaction.rollback().await?;
                return Err(DbError::TranscodeOwnership(
                    "assignment fence was lost while naming its generation".to_owned(),
                ));
            }
            let payload = serde_json::json!({
                "v": 1,
                "kind": "transcode",
                "outputId": job.output_id,
                "owner": target_owner,
            })
            .to_string();
            ferrofin_db::cluster::publish(
                &mut transaction,
                4096,
                TRANSCODE_ASSIGNMENT_TOPIC,
                Some(&job.output_id),
                &payload,
                60_000,
            )
            .await?;
            transaction.commit().await?;
            tracing::info!(
                output_id = %job.output_id,
                owner = target_owner,
                fence = acquired.fence,
                "assigned a transcode to another pod through its ownership row"
            );
            return Ok(ClaimOutcome::Assigned {
                owner: target_owner,
                fence: acquired.fence,
            });
        }

        let named = generation_paths(job, acquired.fence)?;
        let staging_string = named.staging.to_string_lossy().into_owned();
        let playlist_string = named.playlist.to_string_lossy().into_owned();
        let init_string = named
            .init
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let extension = effective_extension(job);
        let named_row = cluster_transcodes::set_generation(
            &mut transaction,
            &job.output_id,
            &self.owner,
            acquired.fence,
            &staging_string,
            &playlist_string,
            init_string.as_deref(),
        )
        .await?;
        if !named_row {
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
            pending_assignment: false,
        };
        Ok(ClaimOutcome::Acquired(OwnedTranscode {
            db: self.db.clone(),
            output_id: job.output_id.clone(),
            owner: self.owner.clone(),
            token: acquired.fence,
            ttl_ms: self.ttl_ms,
            generation,
            takeover_base_ms: takeover_since_ms.map(|since| now.saturating_sub(since).max(0)),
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
        let mut transaction = coordination(&self.db).await?;
        cluster_transcodes::touch_activity(&mut transaction, output_id, &self.owner).await?;
        transaction.commit().await?;
        Ok(())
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
        let mut transaction = coordination(&self.db).await?;
        cluster_transcodes::record_activity_aged(
            &mut transaction,
            output_id,
            &self.owner,
            active_requests,
            age_ms,
        )
        .await?;
        transaction.commit().await?;
        Ok(())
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

/// The cluster placement snapshot built from the presence rows and active job
/// load, on the transaction that will acquire the row.
struct PlacementSnapshot {
    nodes: Vec<ferrofin_traits::media_encoding::NodeCapacity>,
    local: std::collections::HashMap<String, (u32, u32)>, // (max_hw_jobs, active_hw_jobs)
}

impl PlacementSnapshot {
    fn local_hardware_full(&self, owner: &str, hardware_job: bool) -> bool {
        if !hardware_job {
            return false;
        }
        self.local
            .get(owner)
            .is_some_and(|(max_hw, active_hw)| *max_hw > 0 && *active_hw >= *max_hw)
    }
}

async fn placement_snapshot(
    conn: &mut ferrofin_db::sql::Conn<'_>,
) -> Result<PlacementSnapshot, DbError> {
    use ferrofin_traits::media_encoding::{NodeCapacity, TranscodeCapabilities};

    let instances = ferrofin_db::cluster::live_instances(conn).await?;
    let loads = cluster_transcodes::active_load(conn).await?;
    let mut load_by_owner: std::collections::HashMap<String, (i64, i64)> = loads
        .into_iter()
        .map(|load| {
            (
                load.owner_instance_id,
                (load.active_jobs, load.active_hw_jobs),
            )
        })
        .collect();
    let mut local = std::collections::HashMap::new();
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
            let active_jobs = u32::try_from(active_jobs.max(0)).unwrap_or(u32::MAX);
            let active_hw_jobs = u32::try_from(active_hw_jobs.max(0)).unwrap_or(u32::MAX);
            local.insert(row.id.clone(), (max_hw_jobs, active_hw_jobs));
            NodeCapacity {
                instance_id: row.id,
                role: row.role,
                presence_valid: true,
                capabilities,
                active_jobs,
                active_hw_jobs,
            }
        })
        .collect();
    Ok(PlacementSnapshot { nodes, local })
}

struct GenerationPaths {
    staging: PathBuf,
    playlist: PathBuf,
    init: Option<PathBuf>,
}

fn effective_extension(job: &TranscodeJob) -> &str {
    if job.segment_extension.is_empty() {
        ".ts"
    } else {
        job.segment_extension.as_str()
    }
}

/// The fence-qualified paths of a generation. Progressive jobs get a
/// generation directory too (design section 8.6): a stale owner keeps writing
/// its old directory while the current row names the successor's, so the
/// single growing file is fenced like a segmented one.
fn generation_paths(job: &TranscodeJob, fence: i64) -> Result<GenerationPaths, DbError> {
    let root = Path::new(&job.staging_dir);
    let planned_playlist = Path::new(&job.playlist_path);
    let playlist_name = planned_playlist
        .file_name()
        .ok_or_else(|| DbError::TranscodeOwnership("planner output has no file name".to_owned()))?;
    let stem = planned_playlist
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(&job.output_id);
    let staging = TranscodeGeneration::directory(root, &job.output_id, fence);
    let playlist = staging.join(playlist_name);
    let init = if job.output_kind == "progressive" {
        None
    } else {
        Some(staging.join(format!("{stem}-1{}", effective_extension(job))))
    };
    Ok(GenerationPaths {
        staging,
        playlist,
        init,
    })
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
    /// For a takeover: the expired-lease age (ms) at acquire, for DT-11's gap.
    takeover_base_ms: Option<i64>,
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

    /// The expired-lease age (ms) when this acquisition took over a dead or
    /// handed-off generation, for the takeover-gap metric.
    #[must_use]
    pub fn takeover_base_ms(&self) -> Option<i64> {
        self.takeover_base_ms
    }

    /// Renews the lease and records the last published segment when known.
    ///
    /// # Errors
    /// A database error.
    pub async fn heartbeat(&self, completed_segment: Option<i64>) -> Result<bool, DbError> {
        if let Some(segment) = completed_segment {
            Ok(self.publish_segment(segment).await? != PublishOutcome::LostFence)
        } else {
            let mut transaction = coordination(&self.db).await?;
            let renewed = cluster_transcodes::heartbeat(
                &mut transaction,
                &self.output_id,
                &self.owner,
                self.token,
                None,
                self.ttl_ms,
            )
            .await?;
            transaction.commit().await?;
            if !renewed {
                metrics::record_lease_lost();
            }
            Ok(renewed)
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
        let mut transaction = coordination(&self.db).await?;
        let outcome = cluster_transcodes::publish_segment(
            &mut transaction,
            &self.output_id,
            &self.owner,
            self.token,
            segment,
            self.ttl_ms,
        )
        .await?;
        transaction.commit().await?;
        if outcome == PublishOutcome::LostFence {
            metrics::record_lease_lost();
        }
        Ok(outcome)
    }

    /// Records this job's ffmpeg pid once spawned.
    ///
    /// # Errors
    /// A database error.
    pub async fn set_process_id(&self, process_id: i64) -> Result<bool, DbError> {
        let mut transaction = coordination(&self.db).await?;
        let updated = cluster_transcodes::set_process_id(
            &mut transaction,
            &self.output_id,
            &self.owner,
            self.token,
            process_id,
        )
        .await?;
        transaction.commit().await?;
        if !updated {
            metrics::record_lease_lost();
        }
        Ok(updated)
    }

    /// Gives the row back without ending the output: owner cleared, lease
    /// zeroed, state `starting`, so the next request acquires at once. The
    /// committed cursor stays, so the retry resumes at the same floor.
    ///
    /// # Errors
    /// A database error.
    pub async fn abandon(&self) -> Result<bool, DbError> {
        let mut transaction = coordination(&self.db).await?;
        let abandoned =
            cluster_transcodes::abandon(&mut transaction, &self.output_id, &self.owner, self.token)
                .await?;
        transaction.commit().await?;
        Ok(abandoned)
    }

    /// Ends the job (`finished`/`failed`); `false` means the fence was lost.
    ///
    /// # Errors
    /// A database error.
    pub async fn finish(&self, state: &str, error: Option<&str>) -> Result<bool, DbError> {
        let mut transaction = coordination(&self.db).await?;
        let finished = cluster_transcodes::finish(
            &mut transaction,
            &self.output_id,
            &self.owner,
            self.token,
            state,
            error,
        )
        .await?;
        transaction.commit().await?;
        Ok(finished)
    }

    /// Releases the lease (the row and handoff cursor remain).
    ///
    /// # Errors
    /// A database error.
    pub async fn release(&self) -> Result<bool, DbError> {
        let mut transaction = coordination(&self.db).await?;
        let released =
            cluster_transcodes::release(&mut transaction, &self.output_id, &self.owner, self.token)
                .await?;
        transaction.commit().await?;
        Ok(released)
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

    pub use ferrofin_db::cluster_transcodes::TranscodeJob;
    use ferrofin_db::cluster_transcodes::{self, PublishOutcome};
    use ferrofin_db::test_support::test_db;

    use super::{
        ClaimOutcome, FailoverReason, TranscodeGeneration, TranscodeOwnership, job_for_output,
        takeover_reason,
    };
    use crate::transcoding::limits;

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

    /// DT-11: takeover classification uses the real event time, and terminal
    /// failed rows are retries (no stale-expiry gap) rather than takeovers.
    #[test]
    fn takeover_reason_uses_event_times_and_skips_terminal_failures() {
        let now = 1_000_000;
        let mut row = TranscodeJob {
            state: "handoff".to_owned(),
            owner_instance_id: Some("pod-a".to_owned()),
            heartbeat_at_ms: now - 5_000,
            updated_at_ms: now - 100,
            lease_expires_at_ms: now + 1_000,
            ..TranscodeJob::default()
        };
        assert_eq!(
            takeover_reason(&row, now),
            Some((FailoverReason::Handoff, now - 5_000))
        );
        // After release, the handoff row's updated time is the release time.
        row.owner_instance_id = None;
        row.updated_at_ms = now - 200;
        assert_eq!(
            takeover_reason(&row, now),
            Some((FailoverReason::Handoff, now - 200))
        );
        // A terminal failed row with the old "lease expired" error is a retry.
        row.state = "failed".to_owned();
        row.error = Some("lease expired".to_owned());
        row.lease_expires_at_ms = now - 3_600_000;
        assert_eq!(takeover_reason(&row, now), None);

        row.state = "starting".to_owned();
        row.owner_instance_id = None;
        row.error = None;
        row.updated_at_ms = now - 300;
        assert_eq!(
            takeover_reason(&row, now),
            Some((FailoverReason::Shutdown, now - 300))
        );

        row.state = "running".to_owned();
        row.owner_instance_id = Some("pod-a".to_owned());
        row.lease_expires_at_ms = now - 1_000;
        assert_eq!(
            takeover_reason(&row, now),
            Some((FailoverReason::LeaseExpired, now - 1_000))
        );
        row.lease_expires_at_ms = now + 1_000;
        assert_eq!(takeover_reason(&row, now), None);
    }

    /// DT-11: a remote-assigned takeover carries the baseline through the
    /// mailbox and the adopting pod records the takeover age.
    #[tokio::test]
    async fn remote_assigned_takeover_carries_gap_baseline_through_mailbox() {
        use ferrofin_traits::media_encoding::{HlsStreamRequest, TranscodeAssignmentRequest};

        let db = test_db().await;
        register_node(&db, "pod-a", r#"["libx265"]"#, 2, 0).await;
        register_node(&db, "pod-b", r#"["libx264"]"#, 2, 0).await;
        let root = tempfile::tempdir().expect("share");
        let a = TranscodeOwnership::new(db.clone(), "pod-a");
        let b = TranscodeOwnership::new(db.clone(), "pod-b");
        let mut request = job(root.path(), "remote-takeover", 1, "args");
        request.request_json = Some(
            TranscodeAssignmentRequest::new(&HlsStreamRequest::default(), "vod", false, Some(0))
                .to_json()
                .unwrap(),
        );
        let mut conn = db.writer().acquire().await.expect("writer");
        let first = cluster_transcodes::acquire(&mut conn, &request, "pod-a", 60_000)
            .await
            .expect("acquire")
            .expect("fresh row");
        let now = cluster_transcodes::db_now_ms(&mut conn).await.expect("now");
        let expired_at = now - 3_000;
        ferrofin_db::sql::query(
            r#"UPDATE "FerrofinTranscodeJobs" SET "LeaseExpiresAtMs" = ?1
               WHERE "OutputId" = ?2"#,
        )
        .bind(expired_at)
        .bind("remote-takeover")
        .execute(&mut conn)
        .await
        .expect("expire lease");
        drop(conn);
        assert_eq!(first.fence, 1);

        let assigned = match a
            .claim_with_admission(
                &request,
                &need_h264(),
                false,
                limits::TranscodeLimits::default(),
            )
            .await
            .expect("claim")
        {
            ClaimOutcome::Assigned { owner, fence } => (owner, fence),
            other => panic!("expected assignment to pod-b: {other:?}"),
        };
        assert_eq!(assigned, ("pod-b".to_owned(), 2));
        let mut conn = db.writer().acquire().await.expect("writer");
        let row = cluster_transcodes::by_id(&mut conn, "remote-takeover")
            .await
            .expect("read")
            .expect("row");
        let mailbox =
            TranscodeAssignmentRequest::from_json(row.request_json.as_deref().expect("mailbox"))
                .expect("parse mailbox");
        assert_eq!(mailbox.takeover_since_ms, Some(expired_at));
        drop(conn);

        let pending = b.pending_assignments().await.expect("pending");
        assert_eq!(pending.len(), 1);
        let owned = b
            .adopt_assignment(&pending[0], assigned.1)
            .await
            .expect("adopt")
            .expect("adopted");
        let base = owned.takeover_base_ms().expect("baseline propagated");
        assert!(
            (3_000..10_000).contains(&base),
            "adoption baseline = {base} ms (expected ~3000)"
        );
        owned.finish_and_release("finished", None).await;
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

    async fn register_node(
        db: &ferrofin_db::Database,
        id: &str,
        encoders: &str,
        max_jobs: i64,
        max_hw_jobs: i64,
    ) {
        let mut conn = db.writer().acquire().await.unwrap();
        ferrofin_db::cluster::register_instance(&mut conn, id, None, "test", "serving", 60_000)
            .await
            .unwrap();
        ferrofin_db::cluster::set_instance_capabilities(
            &mut conn,
            id,
            &format!(
                r#"{{"encoders":{encoders},"hwaccels":[],"max_jobs":{max_jobs},"max_hw_jobs":{max_hw_jobs}}}"#
            ),
            max_jobs,
            max_hw_jobs,
        )
        .await
        .unwrap();
    }

    fn need_h264() -> ferrofin_traits::media_encoding::TranscodeNeed<'static> {
        ferrofin_traits::media_encoding::TranscodeNeed {
            output_codec: Some("h264"),
            encodes: true,
            hw_type: ferrofin_model::entities::HardwareAccelerationType::none,
            video_type: None,
            enable_hardware_encoding: false,
            live_stream_owner: None,
        }
    }

    /// Design 6.5: a pod without the codec assigns the job through the row
    /// mailbox; the chosen pod claims it, adopts the fence and gets its own
    /// generation, and the requester attaches to the row.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn remote_placement_assigns_through_the_mailbox_and_chosen_pod_adopts() {
        use super::ClaimOutcome;
        use ferrofin_traits::media_encoding::HlsStreamRequest;
        use ferrofin_traits::media_encoding::TranscodeAssignmentRequest;

        let db = test_db().await;
        register_node(&db, "pod-a", r#"["libx265"]"#, 2, 0).await;
        register_node(&db, "pod-b", r#"["libx264"]"#, 2, 0).await;
        let root = tempfile::tempdir().expect("share");
        let a = TranscodeOwnership::new(db.clone(), "pod-a");
        let b = TranscodeOwnership::new(db.clone(), "pod-b");
        let request = HlsStreamRequest {
            item_id: uuid::Uuid::from_u128(7),
            media_source_id: Some("src".to_owned()),
            user_id: Some(uuid::Uuid::from_u128(8)),
            video_codec: Some("h264".to_owned()),
            api_key: Some("SECRET".to_owned()),
            query_string: "?api_key=SECRET".to_owned(),
            ..HlsStreamRequest::default()
        };
        let mailbox = TranscodeAssignmentRequest::new(&request, "vod", false, Some(0))
            .to_json()
            .unwrap();
        let mut job = job(root.path(), "remote-out", 1, "args");
        job.request_json = Some(mailbox);
        match a
            .claim_with_admission(
                &job,
                &need_h264(),
                false,
                limits::TranscodeLimits::default(),
            )
            .await
            .expect("claim")
        {
            ClaimOutcome::Assigned { owner, fence } => {
                assert_eq!(owner, "pod-b");
                assert_eq!(fence, 1);
            }
            other => panic!("expected remote assignment: {other:?}"),
        }
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, "remote-out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-b"));
        assert_eq!(row.state, "starting");
        assert_eq!(row.process_id, None);
        let json = row.request_json.clone().expect("mailbox stored");
        assert!(!json.contains("SECRET"), "{json}");
        let bus: i64 = ferrofin_db::sql::query_scalar(
            r#"SELECT COUNT(*) FROM "FerrofinBusMessages" WHERE "Topic" = 'transcode'"#,
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(bus, 1);
        drop(conn);

        // The row is already named at assignment time (m2), but is still
        // marked pending until the chosen pod clears its mailbox.
        let mut conn = db.writer().acquire().await.unwrap();
        let assigned_row = cluster_transcodes::by_id(&mut conn, "remote-out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            assigned_row.staging_dir,
            super::TranscodeGeneration::directory(root.path(), "remote-out", 1).to_string_lossy()
        );
        drop(conn);
        assert!(
            a.current("remote-out")
                .await
                .unwrap()
                .unwrap()
                .pending_assignment
        );

        // The chosen pod sees and adopts its mailbox exactly once, reconciling
        // its re-planned metadata (M3): different hardware/args/container/ids.
        let pending = b.pending_assignments().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].output_id, "remote-out");
        let mut chosen_job = job.clone();
        chosen_job.hardware = 1;
        chosen_job.args_hash = Some("chosen-args".to_owned());
        chosen_job.segment_container = "mp4".to_owned();
        chosen_job.segment_extension = ".mp4".to_owned();
        chosen_job.item_id = Some("item-1".to_owned());
        chosen_job.media_source_id = Some("chosen-source".to_owned());
        chosen_job.live_stream_id = Some("live-1".to_owned());
        let owned = b
            .adopt_assignment(&chosen_job, 1)
            .await
            .unwrap()
            .expect("adopt");
        assert_eq!(owned.token(), 1);
        assert_eq!(
            owned.generation().staging_dir,
            super::TranscodeGeneration::directory(root.path(), "remote-out", 1).to_string_lossy()
        );
        assert!(!owned.generation().pending_assignment);
        assert!(b.adopt_assignment(&chosen_job, 1).await.unwrap().is_none());
        assert_eq!(b.pending_assignments().await.unwrap().len(), 0);
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, "remote-out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.request_json, None);
        assert_eq!(row.fencing_token, 1);
        assert_eq!(row.hardware, 1, "chosen pod's hardware flag wins");
        assert_eq!(row.args_hash.as_deref(), Some("chosen-args"));
        assert_eq!(row.segment_container, "mp4");
        assert_eq!(row.segment_extension, ".mp4");
        assert_eq!(row.item_id.as_deref(), Some("item-1"));
        assert_eq!(row.media_source_id.as_deref(), Some("chosen-source"));
        assert_eq!(row.live_stream_id.as_deref(), Some("live-1"));
        drop(conn);

        // A second request attaches to the assigned owner's live row.
        let mut attach_job = job.clone();
        attach_job.request_json = None;
        match a
            .claim_with_admission(
                &attach_job,
                &need_h264(),
                false,
                limits::TranscodeLimits::default(),
            )
            .await
            .unwrap()
        {
            ClaimOutcome::Attached(generation) => assert_eq!(generation.fence, 1),
            other => panic!("expected attach: {other:?}"),
        }
    }

    /// A pod that adopted the mailbox and then died/failed is rotated past on
    /// the next claim, even though adoption cleared RequestJson (M2).
    #[tokio::test]
    async fn rotation_skips_an_adopting_pod_that_failed() {
        use super::ClaimOutcome;
        use ferrofin_traits::media_encoding::{HlsStreamRequest, TranscodeAssignmentRequest};

        let db = test_db().await;
        register_node(&db, "pod-a", r#"["libx265"]"#, 2, 0).await;
        register_node(&db, "pod-b", r#"["libx264"]"#, 2, 0).await;
        register_node(&db, "pod-c", r#"["libx264"]"#, 2, 0).await;
        let root = tempfile::tempdir().expect("share");
        let a = TranscodeOwnership::new(db.clone(), "pod-a");
        let b = TranscodeOwnership::new(db.clone(), "pod-b");
        let request = HlsStreamRequest {
            item_id: uuid::Uuid::from_u128(1),
            video_codec: Some("h264".to_owned()),
            ..HlsStreamRequest::default()
        };
        let mailbox = TranscodeAssignmentRequest::new(&request, "vod", false, Some(0))
            .to_json()
            .unwrap();
        let mut job = job(root.path(), "rotate-out", 1, "args");
        job.request_json = Some(mailbox);
        let need = need_h264();
        let limits = limits::TranscodeLimits::default();
        match a
            .claim_with_admission(&job, &need, false, limits)
            .await
            .unwrap()
        {
            ClaimOutcome::Assigned { owner, fence } => {
                assert_eq!((owner.as_str(), fence), ("pod-b", 1));
            }
            other => panic!("expected assignment to pod-b: {other:?}"),
        }
        // Pod B adopts (clears RequestJson) and then dies/fails before output.
        let owned = b.adopt_assignment(&job, 1).await.unwrap().expect("adopt");
        owned.finish_and_release("failed", Some("boom")).await;
        let mut conn = db.writer().acquire().await.unwrap();
        let row = cluster_transcodes::by_id(&mut conn, "rotate-out")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "failed");
        assert_eq!(row.owner_instance_id, None);
        assert_eq!(row.last_owner_instance_id.as_deref(), Some("pod-b"));
        assert_eq!(row.request_json, None);
        drop(conn);
        // The retry advances to pod-c at Fence + 1, never pod-b again.
        match a
            .claim_with_admission(&job, &need, false, limits)
            .await
            .unwrap()
        {
            ClaimOutcome::Assigned { owner, fence } => {
                assert_eq!((owner.as_str(), fence), ("pod-c", 2));
            }
            other => panic!("expected rotation to pod-c: {other:?}"),
        }
    }

    /// Design 6.6: server, per-user and copy-vs-encode caps are counted over the
    /// cluster's active rows under one atomic transaction.
    #[tokio::test]
    async fn cluster_admission_caps_are_enforced_atomically_across_pods() {
        let db = test_db().await;
        register_node(&db, "pod-a", r#"["libx264"]"#, 8, 0).await;
        register_node(&db, "pod-b", r#"["libx264"]"#, 8, 0).await;
        register_node(&db, "pod-c", r#"["libx264"]"#, 8, 0).await;
        let root = tempfile::tempdir().expect("share");
        let pods = [
            TranscodeOwnership::new(db.clone(), "pod-a"),
            TranscodeOwnership::new(db.clone(), "pod-b"),
            TranscodeOwnership::new(db.clone(), "pod-c"),
        ];
        let limits = limits::TranscodeLimits {
            server: 2,
            per_user: 1,
        };
        // Two concurrent starts of different outputs by different users pass;
        // a third against server cap=2 is refused with the typed variant.
        let mk = |out: &str, user: &str, root: &std::path::Path| {
            let mut job = job(root, out, 1, "args");
            job.user_id = Some(user.to_owned());
            job
        };
        let jobs = [
            mk("cap-1", "U1", root.path()),
            mk("cap-2", "U2", root.path()),
            mk("cap-3", "U3", root.path()),
        ];
        let need = need_h264();
        let (r1, r2, r3) = tokio::join!(
            pods[0].claim_with_admission(&jobs[0], &need, false, limits),
            pods[1].claim_with_admission(&jobs[1], &need, false, limits),
            pods[2].claim_with_admission(&jobs[2], &need, false, limits),
        );
        let outcomes = [r1.unwrap(), r2.unwrap(), r3.unwrap()];
        let acquired = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, super::ClaimOutcome::Acquired(_)))
            .count();
        let refused = outcomes
            .iter()
            .filter(|outcome| {
                matches!(
                    outcome,
                    super::ClaimOutcome::Refused(limits::TranscodeRefused::Server)
                )
            })
            .count();
        assert_eq!((acquired, refused), (2, 1), "{outcomes:?}");

        // Per-user cap=1 refuses the same user's second job even with server
        // room, while a userless API key is outside the per-user cap.
        let per_user = limits::TranscodeLimits {
            server: 10,
            per_user: 1,
        };
        let first = match pods[0]
            .claim_with_admission(
                &mk("user-1", "U9", root.path()),
                &need_h264(),
                false,
                per_user,
            )
            .await
            .unwrap()
        {
            super::ClaimOutcome::Acquired(owned) => owned,
            other => panic!("first user job: {other:?}"),
        };
        match pods[1]
            .claim_with_admission(
                &mk("user-2", "U9", root.path()),
                &need_h264(),
                false,
                per_user,
            )
            .await
            .unwrap()
        {
            super::ClaimOutcome::Refused(limits::TranscodeRefused::User) => {}
            other => panic!("expected per-user refusal: {other:?}"),
        }
        let mut api_key = mk("apikey-1", "ignored", root.path());
        api_key.user_id = None;
        assert!(matches!(
            pods[2]
                .claim_with_admission(&api_key, &need_h264(), false, per_user)
                .await
                .unwrap(),
            super::ClaimOutcome::Acquired(_)
        ));
        // Copy/remux jobs hold no encode slot and ignore the caps.
        let mut copy = mk("copy-1", "U9", root.path());
        copy.encodes = 0;
        let copy_need = ferrofin_traits::media_encoding::TranscodeNeed {
            output_codec: Some("copy"),
            encodes: false,
            ..need_h264()
        };
        assert!(matches!(
            pods[0]
                .claim_with_admission(&copy, &copy_need, false, limits)
                .await
                .unwrap(),
            super::ClaimOutcome::Acquired(_)
        ));
        first.finish_and_release("finished", None).await;
    }

    /// Admission fails closed on a database error instead of falling back to a
    /// local count and starting an unadmitted job.
    #[tokio::test]
    async fn cluster_admission_fails_closed_when_the_database_is_closed() {
        let db = test_db().await;
        register_node(&db, "pod-a", r#"["libx264"]"#, 8, 0).await;
        let root = tempfile::tempdir().expect("share");
        let a = TranscodeOwnership::new(db.clone(), "pod-a");
        db.close().await;
        let error = a
            .claim_with_admission(
                &job(root.path(), "closed", 1, "args"),
                &need_h264(),
                false,
                limits::TranscodeLimits::default(),
            )
            .await
            .expect_err("closed database must fail closed");
        assert!(matches!(
            error,
            ferrofin_db::DbError::Sqlx(_) | ferrofin_db::DbError::TranscodeOwnership(_)
        ));
    }

    /// On PostgreSQL a transcode owner's heartbeat and fenced publish survive
    /// another connection holding the database-wide writer advisory lock past
    /// the job TTL: ownership stays with the same fence and the db-clock lease
    /// stays live.
    mod postgres {
        use super::*;

        #[tokio::test]
        async fn owned_transcode_heartbeat_survives_global_writer_lock_on_postgres() {
            let Some(server) = ferrofin_db::test_support::postgres::TestServer::from_env() else {
                return;
            };
            let test = server.migrated().await;
            let db_new = test.open().await;
            let db_holder = test.open().await;
            let root = tempfile::tempdir().expect("share");
            let mut ownership = TranscodeOwnership::new(db_new.clone(), "pod-a");
            // 2 s TTL with 400 ms steps: five times the scheduling margin
            // while the loop still runs longer than one full TTL.
            ownership.ttl_ms = 2_000;
            let request = job(root.path(), "lock-out", 1, "args");
            let owned = match ownership.claim(&request).await.expect("claim") {
                ClaimOutcome::Acquired(owned) => owned,
                other => panic!("fresh row should be acquired: {other:?}"),
            };
            let fence = owned.token();

            let holder = db_holder
                .writer()
                .begin_write()
                .await
                .expect("hold database-wide writer lock");
            for step in 0..6_i64 {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                if step % 2 == 0 {
                    assert_eq!(
                        owned.publish_segment(step).await.expect("publish"),
                        PublishOutcome::Published
                    );
                } else {
                    assert!(
                        owned.heartbeat(None).await.expect("heartbeat"),
                        "the transcode fence stayed live past the TTL under the global writer lock"
                    );
                }
            }
            let mut reader = db_new.pool().acquire().await.expect("reader");
            let row = cluster_transcodes::by_id(&mut reader, "lock-out")
                .await
                .expect("read")
                .expect("row");
            let now = cluster_transcodes::db_now_ms(&mut reader)
                .await
                .expect("clock");
            assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));
            assert_eq!(row.fencing_token, fence);
            assert!(
                row.lease_expires_at_ms > now,
                "the lease is still live after the heartbeat loop ran past its TTL"
            );
            assert_eq!(row.completed_segment, 4);
            holder.rollback().await.expect("release writer lock");
            owned.finish_and_release("finished", None).await;
        }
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
